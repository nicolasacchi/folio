//! The page, the underlines and the notes of a book stay on their words when
//! its file is replaced by another version (`KEEP_PLACES=1`).
//!
//! A sidecar says where in the book by a count of bytes, which means another
//! place in another text. Folio has both texts and says where each place went
//! (`api::Client::places`); this module asks it between the verified download
//! and the placing of the new file ([`keep`]), and writes the answer into the
//! sidecar beside the book and into every one put aside for another reader:
//! the page in `<stem>.azw3f`, the rest in `<stem>.azw3r` (krds.rs).
//!
//! What moves where:
//!
//! | In the sidecar | Its words are there | They are gone |
//! |---|---|---|
//! | page, furthest page | to them | to the nearest place Folio knows |
//! | underline | to them | it leaves the file, once Folio has it |
//! | note, bookmark | to them, a note with its underline | to the nearest place |
//!
//! The reader application writes the page anew whenever it closes a book, but
//! never the offsets of an annotation, not even in another version of the book.
//! So the state says apart what the page of a sidecar counts in
//! (`BookState::texts`) and what its annotations do, by the time they were made
//! (`BookState::notes`). Each is asked for from its own version, and an
//! annotation of a version nobody knows stays as it is.
//!
//! A sidecar is either as it was before the replacement or all of it that can
//! be is moved, and the new file only comes after the last one is. The steps, under the
//! sidecar lock: a copy of every file, the plan, then each file by one rename.
//! After a cut [`recover`] looks at the book's file. Is it the new one, then
//! all was done. Is it not, then every file gets its copy back and the
//! replacement starts anew, so nothing is ever moved twice. Until then Folio
//! Home does not open the book ([`ready`]).
//!
//! A tap and a replacement keep out of each other's way by two marks. Folio
//! Home says which book it opens (`super::announce_opening`) and then looks for
//! the mark of a replacement; [`keep`] sets that one and then looks for the
//! other. One of the two sees the other in any case.
//!
//! ```text
//! <base>/positions/<book id>/places.json            the plan while it is carried
//!                                                   out, and how often Folio
//!                                                   was asked in vain
//! <base>/positions/<book id>/places.before/<whose>/ the files before the last
//!                                                   move (for a repair by hand)
//! <base>/positions/<book id>/places.kept/           the same, from a move that was
//!                                                   cut short and read in since
//! ```
//!
//! A moved file is dated one second after its sidecar was last written: so it
//! is sent to Folio, but does not look like reading of today, does not hold
//! the next replacement back as a book in use, and is not later than a page
//! read on the website since.
//!
//! See the panic-freedom note in home_http.rs.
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

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::Digest;

use super::{
    being_opened, contained_join, in_use, push_sidecar, sidecar_lock, unix_now, Halt, PushOutcome,
    Replacing, Skip, SyncReport, Whose, SDR_LOCK_WAIT,
};
use crate::api::{self, ApiError, Client, ManifestItem, Places};
use crate::config::Config;
use crate::krds::{self, Annotation, Kind, Pages};
use crate::lock::{self, PassLock, SdrLock};
use crate::positions::{self, Seen, SlotState, SwapOptions};
use crate::state::{BookState, Era, State};
use crate::{lipc, sdr};

const RECORD_FILE: &str = "places.json";
const RECORD_VERSION: u32 = 1;
/// A plan names a few files; anything larger is not ours.
const MAX_RECORD_BYTES: u64 = 256 * 1024;
/// The directory with the files from before the last move.
const BEFORE_DIR: &str = "places.before";
/// Its name after a cut in which somebody read on; there is one at most.
const KEPT_DIR: &str = "places.kept";
/// The most versions that are remembered of a sidecar's annotations. Folio
/// itself forgets old ones.
const MAX_ERAS: usize = 8;
/// A sidecar written within this many seconds may still be being written.
const REST_SECS: i64 = 2;
/// The name in there for the sidecar of a book nobody holds; a reader's has
/// their id.
const NOBODY: &str = "book";
/// After this many passes without an answer the new version comes without its
/// places: it is what the reader asked for.
const PASSES: u32 = 3;
/// How long to wait for appmgrd to say which application is in front.
const APP_WAIT: Duration = Duration::from_secs(5);

fn other(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn sha_of(bytes: &[u8]) -> String {
    api::hex(&sha2::Sha256::digest(bytes))
}

/// What `doctor` says of the switch, and whether that is a warning.
pub fn text(config: &Config) -> (bool, String) {
    if !config.keep_places {
        return (false, "off (KEEP_PLACES=0)".into());
    }
    if config.sdr_apply {
        return (
            true,
            "on, but with SDR_APPLY=1 a reading state from another Kindle may count in \
             another version of the book: keep SDR_APPLY=0"
                .into(),
        );
    }
    (
        false,
        "on: a book replaced by a new version keeps its page, highlights and notes on their \
         words (needs a Folio that knows the way)"
            .into(),
    )
}

// ---- which version a place counts in -----------------------------------------------

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

/// When the book's file came to where it is (unix milliseconds). A rename
/// leaves the date of the bytes and sets the one of the change.
pub(super) fn arrived(path: &Path) -> Option<i64> {
    let meta = fs::symlink_metadata(path).ok()?;
    let millis = |secs: i64, nanos: i64| {
        secs.saturating_mul(1000).saturating_add(nanos.checked_div(1_000_000).unwrap_or(0))
    };
    Some(millis(meta.ctime(), meta.ctime_nsec()).max(millis(meta.mtime(), meta.mtime_nsec())))
}

/// `BookState::came`, for a book of an older kindled from its file. Without
/// that nothing is known.
fn came(book: &BookState) -> i64 {
    if book.came > 0 {
        book.came
    } else {
        arrived(&book.path).unwrap_or(i64::MAX)
    }
}

/// How `BookState::notes` calls a sidecar.
fn key(reader: Option<&str>) -> &str {
    reader.unwrap_or("")
}

/// The eras of `reader`'s sidecar. The one a book had before it had readers is
/// `first`'s (`positions::Slot::first`).
fn eras<'a>(book: &'a BookState, reader: Option<&str>, first: Option<&str>) -> &'a [Era] {
    let own = book.notes.get(key(reader));
    let own = own.or_else(|| book.notes.get("").filter(|_| reader == first));
    own.map(Vec::as_slice).unwrap_or_default()
}

/// The version an annotation made at `made` counts in; empty: not known.
fn text_of_note<'a>(book: &'a BookState, eras: &'a [Era], came: i64, made: i64) -> &'a str {
    match eras.iter().find(|era| made < era.before) {
        Some(era) => &era.text,
        None if made >= came => &book.sha256,
        None => "",
    }
}

/// What the state has to say of a book's sidecars once the book is another
/// file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Versions {
    /// Like `BookState::texts`, those of the new file included.
    texts: BTreeMap<u64, String>,
    notes: BTreeMap<String, Vec<Era>>,
}

impl Versions {
    /// Writes them into `book`, which is the file `to` since `came`: what was
    /// made since counts in it, and what was made before in the last era.
    pub fn enter(mut self, book: &mut BookState, to: &str, came: i64) {
        self.texts.retain(|_, text| text != to);
        if came > 0 {
            for last in self.notes.values_mut().filter_map(|eras| eras.last_mut()) {
                last.before = came;
            }
        }
        book.texts = self.texts;
        book.notes = self.notes;
        book.came = came;
    }
}

/// What moves in one sidecar.
struct Moved {
    dir: PathBuf,
    page: bool,
    /// The versions whose annotations move.
    notes: BTreeSet<String>,
}

/// What the state will have to say when the book `previous` is the file `to` at
/// `destination`: what is in `moved` counts in `to`, and everything else in
/// what it counts in now. To be asked before anything of it is done.
fn versions_after(
    config: &Config,
    book_id: &str,
    previous: &BookState,
    destination: &Path,
    to: &str,
    moved: &[Moved],
) -> Versions {
    let slot = positions::read_slot(config, book_id).unwrap_or_default();
    let now = now_ms();
    let came = came(previous).min(now);
    let aside = positions::local(config, book_id).stashed.into_iter().filter_map(|(reader, _)| {
        let dir = positions::stash_dir(config, book_id, &reader)?;
        (slot.holder.as_ref() != Some(&reader)).then_some((Some(reader), dir))
    });
    // Under a new name the sidecar is beside the old file, the new one or both.
    let live = [destination, previous.path.as_path()]
        .map(|book| (slot.holder.clone(), sdr::sdr_dir_for(book)));
    let mut versions = Versions::default();
    for (reader, dir) in live.into_iter().chain(aside) {
        let Some(mtime) = sdr::latest_mtime(&dir) else {
            continue;
        };
        let reader = reader.as_deref();
        let moves = moved.iter().find(|moves| moves.dir == dir);
        let page = previous.text_of(mtime);
        let (mtime, page) = match moves {
            Some(moves) if moves.page => (mtime.saturating_add(1), to),
            Some(_) => (mtime.saturating_add(1), page),
            None => (mtime, page),
        };
        versions.texts.insert(mtime, page.to_string());
        let mut eras = eras(previous, reader, slot.first.as_deref()).to_vec();
        if eras.last().is_none_or(|era| era.before < came) {
            eras.push(Era { before: came, text: String::new() });
        }
        if eras.last().is_none_or(|era| era.before < now) {
            eras.push(Era { before: now, text: previous.sha256.clone() });
        }
        for era in &mut eras {
            if moves.is_some_and(|moves| moves.notes.contains(&era.text)) {
                era.text = to.to_string();
            }
        }
        versions.notes.insert(key(reader).to_string(), shortened(eras));
    }
    versions
}

/// Eras of one version in a row are one, and the oldest of too many are
/// forgotten.
fn shortened(eras: Vec<Era>) -> Vec<Era> {
    let mut short: Vec<Era> = Vec::with_capacity(eras.len());
    for era in eras {
        match short.last_mut() {
            Some(last) if last.text == era.text => last.before = era.before,
            _ => short.push(era),
        }
    }
    let over = short.len().saturating_sub(MAX_ERAS);
    if over > 0 {
        short.drain(..over);
        if let Some(oldest) = short.first_mut() {
            oldest.text.clear();
        }
    }
    short
}

/// All annotations in `reader`'s sidecar came from Folio just now and count in
/// `text`; empty: Folio did not say.
pub(super) fn notes_from(book: &mut BookState, reader: Option<&str>, text: &str) {
    let all = Era { before: now_ms(), text: text.to_string() };
    book.notes.insert(key(reader).to_string(), vec![all]);
}

/// The version an upload of a sidecar names: the one all of its places count
/// in. Empty, so that Folio is not told anything wrong, when the page and some
/// annotation count in two, or when that cannot be told.
pub(super) fn upload_text(
    config: &Config,
    book_id: &str,
    book: &BookState,
    dir: &Path,
    mtime: u64,
    reader: Option<&str>,
) -> String {
    let page = book.text_of(mtime);
    let slot = positions::read_slot(config, book_id).unwrap_or_default();
    let eras = eras(book, reader, slot.first.as_deref());
    let came = came(book);
    let one = || {
        for entry in fs::read_dir(dir).ok()? {
            let path = entry.ok()?.path();
            if path.extension().is_some_and(|kind| kind == "azw3r") {
                let found = krds::annotations(&read_file(&path).ok()?.0)?;
                let same = |one: &Annotation| text_of_note(book, eras, came, one.made) == page;
                found.iter().all(same).then_some(())?;
            }
        }
        Some(page.to_string())
    };
    one().unwrap_or_default()
}

// ---- the record --------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    version: u32,
    /// The new file whose places Folio did not say yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiting: Option<Waiting>,
    /// A move that began. Its replacement may not be done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    moving: Option<Plan>,
    /// Like the two of `BookState`, for a book that is not in the state yet: its
    /// sidecars came back from Folio, and its file still waits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    texts: BTreeMap<u64, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    notes: BTreeMap<String, Vec<Era>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Waiting {
    to: String,
    passes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Plan {
    /// The name of the book's file, and the sha256 it has once it is the new
    /// one.
    book: String,
    to: String,
    files: Vec<PlannedFile>,
    /// What the state has to say then.
    #[serde(default)]
    versions: Versions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PlannedFile {
    /// Whose sidecar it is in; `None` while nobody holds the book.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reader: Option<String>,
    name: String,
    /// Its sha256 before and after the move, and its date before (unix
    /// seconds).
    before: String,
    after: String,
    dated: u64,
}

fn record_file(config: &Config, book_id: &str) -> Option<PathBuf> {
    Some(positions::book_dir(config, book_id)?.join(RECORD_FILE))
}

/// The book's record; one that is not there or cannot be read is none.
fn record(config: &Config, book_id: &str) -> Option<Record> {
    let path = record_file(config, book_id)?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
        return None;
    }
    let record: Record = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    (record.version == RECORD_VERSION).then_some(record)
}

fn plan(config: &Config, book_id: &str) -> Option<Plan> {
    record(config, book_id)?.moving
}

/// Changes the record, which is written anew in one step.
fn change(config: &Config, book_id: &str, edit: impl FnOnce(&mut Record)) -> io::Result<()> {
    let mut record = record(config, book_id).unwrap_or_default();
    record.version = RECORD_VERSION;
    edit(&mut record);
    let dir = positions::ensure_book_dir(config, book_id)?;
    sdr::replace_file(&dir.join(RECORD_FILE), &serde_json::to_vec(&record)?, None)
}

/// `reader`'s sidecar with this newest content mtime came back from Folio and
/// counts in the file `text`. Its book may have to wait for a later pass, which
/// knows it from here ([`recall`]).
pub(super) fn came_back(
    config: &Config,
    book_id: &str,
    reader: Option<&str>,
    mtime: u64,
    text: &str,
) -> io::Result<()> {
    change(config, book_id, |record| {
        record.texts.insert(mtime, text.to_string());
        let all = Era { before: now_ms(), text: text.to_string() };
        record.notes.insert(key(reader).to_string(), vec![all]);
    })
}

/// Writes into `book` what [`came_back`] took note of.
fn recall(config: &Config, book_id: &str, book: &mut BookState) {
    if let Some(record) = record(config, book_id) {
        book.texts.extend(record.texts);
        book.notes.extend(record.notes);
    }
}

/// "Already absent" is success.
fn forget(config: &Config, book_id: &str) -> io::Result<()> {
    match record_file(config, book_id).map(fs::remove_file) {
        Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

// ---- reading the sidecars ----------------------------------------------------------

/// A file of a sidecar that was understood.
struct Known<T> {
    name: String,
    bytes: Vec<u8>,
    dated: u64,
    what: T,
}

/// A sidecar with places in it that count in a known file other than the new
/// one.
struct Sidecar {
    reader: Option<String>,
    dir: PathBuf,
    /// Its newest content mtime.
    mtime: u64,
    /// `None` as well for a page that is not to be moved.
    page: Option<Known<Pages>>,
    /// The file the page counts in.
    page_from: String,
    notes: Option<Known<Vec<Annotation>>>,
    /// The same for each annotation; empty: it is not to be moved.
    notes_from: Vec<String>,
}

fn read_file(path: &Path) -> io::Result<(Vec<u8>, u64)> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(other("not a plain file"));
    }
    let dated = meta.modified()?.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let limit = u64::try_from(krds::MAX_BYTES).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((bytes, dated))
}

/// `None` for a file that is not there, and for one that cannot be read or
/// understood, which is said in the log and left alone.
fn known<T>(dir: &Path, name: String, parse: impl Fn(&[u8]) -> Option<T>) -> Option<Known<T>> {
    let path = dir.join(&name);
    let why = match read_file(&path) {
        Ok((bytes, dated)) => match parse(&bytes) {
            Some(what) => return Some(Known { name, bytes, dated, what }),
            None => "it is in no form this kindled knows".to_string(),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => error.to_string(),
    };
    logln!("places: {} is left as it is: {why}", path.display());
    None
}

impl Sidecar {
    /// The versions its places count in.
    fn versions(&self) -> BTreeSet<String> {
        let page = self.page.iter().map(|_| &self.page_from);
        page.chain(&self.notes_from).filter(|from| !from.is_empty()).cloned().collect()
    }

    /// The annotations that count in `from`, each with its number in the file.
    fn notes_of<'a>(&'a self, from: &'a str) -> impl Iterator<Item = (usize, Annotation)> + 'a {
        let notes = self.notes.iter().flat_map(|notes| &notes.what).zip(&self.notes_from);
        notes.enumerate().filter(move |(_, (_, text))| *text == from).map(|(at, (one, _))| (at, *one))
    }

    /// Is it still what it was when it was read?
    fn unchanged(&self) -> bool {
        let same = |name: &str, bytes: &[u8]| {
            read_file(&self.dir.join(name)).is_ok_and(|(now, _)| now == bytes)
        };
        sdr::latest_mtime(&self.dir) == Some(self.mtime)
            && self.page.as_ref().is_none_or(|file| same(&file.name, &file.bytes))
            && self.notes.as_ref().is_none_or(|file| same(&file.name, &file.bytes))
    }
}

/// Every sidecar of the book with its reader: the live one, then the ones put
/// aside.
fn dirs(config: &Config, book_id: &str, book: &Path, seen: &Seen) -> Vec<(Option<String>, PathBuf)> {
    let aside = seen.aside.iter().filter_map(|(reader, _)| {
        Some((Some(reader.clone()), positions::stash_dir(config, book_id, reader)?))
    });
    std::iter::once((seen.holder.clone(), sdr::sdr_dir_for(book))).chain(aside).collect()
}

/// The sidecars that have to move before `item`'s file is at `destination`.
fn to_move(
    config: &Config,
    item: &ManifestItem,
    destination: &Path,
    book: &BookState,
    seen: &Seen,
) -> Vec<Sidecar> {
    let Some(stem) = destination.file_stem().and_then(|stem| stem.to_str()) else {
        return Vec::new();
    };
    let slot = positions::read_slot(config, &item.id).unwrap_or_default();
    let came = came(book);
    // Of a place that has to move: the version it is in.
    let old = |text: &str| -> String {
        let new = text.eq_ignore_ascii_case(&item.sha256);
        String::from(if new { "" } else { text })
    };
    let mut found = Vec::new();
    for (reader, dir) in dirs(config, &item.id, destination, seen) {
        let Some(mtime) = sdr::latest_mtime(&dir) else {
            continue;
        };
        // One put aside is named after what the book was called then.
        let stem = reader
            .as_ref()
            .filter(|reader| seen.holder.as_ref() != Some(reader))
            .and_then(|reader| slot.stems.get(reader))
            .map_or(stem, String::as_str);
        let page_from = old(book.text_of(mtime));
        let page = Some(format!("{stem}.azw3f")).filter(|_| !page_from.is_empty());
        let notes = known(&dir, format!("{stem}.azw3r"), krds::annotations);
        let eras = eras(book, reader.as_deref(), slot.first.as_deref());
        let notes_from: Vec<String> = notes
            .iter()
            .flat_map(|notes| &notes.what)
            .map(|one| old(text_of_note(book, eras, came, one.made)))
            .collect();
        let sidecar = Sidecar {
            page: page.and_then(|name| known(&dir, name, krds::pages)),
            page_from,
            notes,
            notes_from,
            reader,
            dir,
            mtime,
        };
        if !sidecar.versions().is_empty() {
            found.push(sidecar);
        }
    }
    found
}

// ---- the question and the answer ---------------------------------------------------

/// Asks Folio where places in `from` went, in as many requests as it takes.
/// `Ok(None)`: it does not know one of the two files.
fn ask(
    client: &Client,
    halt: &Halt,
    item: &ManifestItem,
    from: &str,
    offsets: &[u64],
    ranges: &[(u64, u64)],
) -> Result<Option<Places>, ApiError> {
    let mut all = Places::default();
    let mut offsets = offsets.chunks(api::MAX_PLACES);
    let mut ranges = ranges.chunks(api::MAX_PLACES);
    loop {
        let (some, more) = (offsets.next().unwrap_or_default(), ranges.next().unwrap_or_default());
        if some.is_empty() && more.is_empty() {
            return Ok(Some(all));
        }
        if halt.now() {
            return Err(ApiError::Interrupted);
        }
        let Some(places) = client.places(&item.id, (from, &item.sha256), some, more)? else {
            return Ok(None);
        };
        all.offsets.extend(places.offsets);
        all.ranges.extend(places.ranges);
    }
}

/// Where the words of an annotation are now, `None` when they are gone, and
/// the place nearest to where they were (of no use for an underline).
#[derive(Debug, Clone, Copy)]
struct Went {
    range: Option<(u64, u64)>,
    near: u64,
}

/// What Folio said about one sidecar.
struct Answers {
    page: Option<Pages>,
    /// For each annotation; `None`: it stays as it is.
    notes: Vec<Option<Went>>,
    /// The versions of those that do not.
    moving: BTreeSet<String>,
}

/// Asks about everything in a sidecar, one version after the other.
fn asked(client: &Client, halt: &Halt, item: &ManifestItem, sidecar: &Sidecar) -> Result<Answers, ApiError> {
    let mut answers =
        Answers { page: None, notes: vec![None; sidecar.notes_from.len()], moving: BTreeSet::new() };
    for from in sidecar.versions() {
        let page = sidecar.page.as_ref().filter(|_| sidecar.page_from == from).map(|page| page.what);
        let mut offsets: Vec<u64> = Vec::new();
        let mut ranges = Vec::new();
        if let Some(page) = page {
            offsets.push(page.last);
            offsets.extend(page.furthest);
        }
        for (_, one) in sidecar.notes_of(&from) {
            if one.kind != Kind::Bookmark {
                ranges.push((one.start, one.end));
            }
            if one.kind != Kind::Underline {
                offsets.push(one.start);
            }
        }
        let Some(places) = ask(client, halt, item, &from, &offsets, &ranges)? else {
            logln!(
                "places: Folio does not know both versions of {:?}; what is in {} and counts in \
                 {from} stays as it is",
                item.title,
                sidecar.dir.display()
            );
            continue;
        };
        // A passage that is no longer than nothing: Folio cannot say where it
        // ends, which does not mean that it is gone.
        let unclear = ranges
            .iter()
            .zip(&places.ranges)
            .any(|((start, end), now)| start < end && now.is_some_and(|(from, to)| from == to));
        let mut offsets = places.offsets.into_iter();
        let mut ranges = places.ranges.into_iter();
        if let Some(page) = page {
            let last = offsets.next().unwrap_or(page.last);
            let furthest = page.furthest.map(|was| {
                let now = offsets.next().unwrap_or(was);
                // It is never behind the page, unless the Kindle had it there.
                if was >= page.last { now.max(last) } else { now }
            });
            answers.page = Some(Pages { last, furthest });
        }
        if unclear {
            logln!(
                "places: Folio does not say where a highlight in {} ends in the new version; the \
                 highlights and notes in it stay as they are",
                sidecar.dir.display()
            );
            continue;
        }
        for (at, one) in sidecar.notes_of(&from) {
            let range = if one.kind == Kind::Bookmark { None } else { ranges.next().flatten() };
            let near = if one.kind == Kind::Underline { None } else { offsets.next() };
            if let Some(went) = answers.notes.get_mut(at) {
                *went = Some(Went { range, near: near.unwrap_or(one.start) });
                answers.moving.insert(from.clone());
            }
        }
    }
    Ok(answers)
}

impl Answers {
    /// How many underlines the sidecar would lose.
    fn gone(&self, sidecar: &Sidecar) -> usize {
        let notes = sidecar.notes.iter().flat_map(|notes| &notes.what).zip(&self.notes);
        notes
            .filter(|(one, went)| {
                one.kind == Kind::Underline && went.is_some_and(|went| went.range.is_none())
            })
            .count()
    }

    fn leave_notes(&mut self) {
        self.notes.fill(None);
        self.moving.clear();
    }
}

/// Where the annotations are to be; `None` for one that leaves the file.
///
/// A note belongs to the underline that ends where it does, and stays with it:
/// its own range is often one short word, which is found in many places. Notes
/// that go to the same place get starts of their own, as the file is kept by
/// start.
fn moved(found: &[Annotation], went: &[Option<Went>]) -> Vec<Option<(u64, u64)>> {
    let both = || found.iter().zip(went);
    let mut taken: BTreeSet<(bool, u64)> = both()
        .filter(|(one, went)| went.is_none() && one.kind != Kind::Underline)
        .map(|(one, _)| (one.kind == Kind::Note, one.start))
        .collect();
    let mut places = Vec::with_capacity(found.len());
    for (one, went) in both() {
        let Some(went) = went else {
            places.push(Some((one.start, one.end)));
            continue;
        };
        if one.kind == Kind::Underline {
            places.push(went.range);
            continue;
        }
        let underline = both()
            .filter(|(line, _)| {
                one.kind == Kind::Note
                    && line.kind == Kind::Underline
                    && line.end == one.end
                    && line.start <= one.start
            })
            .find_map(|(_, went)| (*went)?.range);
        let length = one.end.saturating_sub(one.start);
        let (mut start, mut end) = match (underline, went.range) {
            (Some((from, to)), own) => {
                let inside = own.map(|(start, _)| start).filter(|start| (from..to).contains(start));
                (inside.unwrap_or_else(|| to.saturating_sub(length).max(from)), to)
            }
            (None, Some(own)) => own,
            (None, None) => (went.near, went.near.saturating_add(length.min(1))),
        };
        while !taken.insert((one.kind == Kind::Note, start)) {
            start = start.saturating_add(1);
            end = end.max(start.saturating_add(length.min(1)));
        }
        places.push(Some((start, end)));
    }
    places
}

/// A file as it is to be written.
struct NewFile {
    reader: Option<String>,
    dir: PathBuf,
    name: String,
    before: Vec<u8>,
    dated: u64,
    after: Vec<u8>,
    date: u64,
}

/// A sidecar's files with Folio's answer in them. `None`: one cannot be written
/// anew.
fn rewritten(sidecar: &Sidecar, answers: &Answers) -> Option<Vec<NewFile>> {
    let mut files = Vec::new();
    let mut add = |name: &str, before: &[u8], dated: u64, after: Vec<u8>| {
        files.push(NewFile {
            reader: sidecar.reader.clone(),
            dir: sidecar.dir.clone(),
            name: name.to_string(),
            before: before.to_vec(),
            dated,
            after,
            date: sidecar.mtime.saturating_add(1),
        });
    };
    if let (Some(page), Some(pages)) = (&sidecar.page, answers.page) {
        add(&page.name, &page.bytes, page.dated, krds::with_moved_pages(&page.bytes, pages)?);
    }
    if let Some(notes) = sidecar.notes.as_ref().filter(|_| !answers.moving.is_empty()) {
        let places = moved(&notes.what, &answers.notes);
        let after = krds::with_annotations(&notes.bytes, &places)?;
        add(&notes.name, &notes.bytes, notes.dated, after);
    }
    Some(files)
}

// ---- moving ------------------------------------------------------------------------

/// What [`keep`] leaves to the rest of the replacement.
pub(super) struct Kept {
    /// For the state, once the new file is there.
    pub versions: Versions,
    /// Folio Home opens the book for nobody until this goes.
    _closed: Option<Replacing>,
}

/// A replacement that moves nothing. To be asked before the new file is there.
pub(super) fn leave(
    config: &Config,
    book_id: &str,
    previous: &BookState,
    destination: &Path,
    to: &str,
) -> Kept {
    let versions = versions_after(config, book_id, previous, destination, to, &[]);
    Kept { versions, _closed: None }
}

/// Moves the places in every sidecar of the book `item` is about to replace at
/// `destination`; `book` is what the state says of it, or will. After `Ok` the
/// new file is to be placed right away, whatever was moved. An error keeps the
/// verified download waiting: `Interrupted` while the book is in use, any other
/// one for at most [`PASSES`] passes.
#[allow(clippy::too_many_arguments)]
pub(super) fn keep(
    config: &Config,
    client: &Client,
    halt: &Halt,
    state: &mut State,
    item: &ManifestItem,
    destination: &Path,
    book: &mut BookState,
    report: &mut SyncReport,
) -> Result<Kept, ApiError> {
    recall(config, &item.id, book);
    let Some(seen) = positions::current(config, &item.id) else {
        if positions::slot_state(config, &item.id) == SlotState::Unreadable {
            logln!(
                "places: {:?} is replaced without moving anything: whose its sidecars are cannot \
                 be read",
                item.title
            );
            return unmoved(config, item, destination, book, report);
        }
        return later(config, item, destination, book, report, "its sidecars are changing hands");
    };
    // The marks looked at below are those of who holds the book now.
    let tracked = state.books.get_mut(&item.id);
    for book in tracked.into_iter().chain([&mut *book]) {
        book.follow_holder(seen.holder.as_deref(), seen.first.as_deref());
    }
    let mut files = Vec::new();
    let mut sidecars = Vec::new();
    let mut moves = Vec::new();
    let mut gone: usize = 0;
    for sidecar in to_move(config, item, destination, book, &seen) {
        let mut answers = match asked(client, halt, item, &sidecar) {
            Ok(answers) => answers,
            Err(ApiError::Interrupted) => return Err(ApiError::Interrupted),
            Err(error) => {
                return later(config, item, destination, book, report, &error.to_string())
            }
        };
        if answers.gone(&sidecar) > 0 && !folio_has(book, &seen, &sidecar) {
            // An underline is in no other place than this file until then. One
            // that Folio will never have keeps the notes of its own sidecar
            // where they are, and nobody else's.
            let never = if config.sdr_push {
                match send(config, client, halt, item, &seen, &sidecar, book) {
                    Ok(PushOutcome::Pushed) => {
                        report.pushed_states = report.pushed_states.saturating_add(1);
                        let tracked = state.books.get_mut(&item.id);
                        for book in tracked.into_iter().chain([&mut *book]) {
                            sent(book, &seen, &sidecar);
                        }
                        None
                    }
                    Ok(PushOutcome::Changed | PushOutcome::Moved) => {
                        return Err(open_now(item, report))
                    }
                    Ok(PushOutcome::TooLarge) => Some("its bundle is too large".to_string()),
                    Err(ApiError::Interrupted) => return Err(ApiError::Interrupted),
                    Err(error) if error.is_definitive_rejection() => Some(error.to_string()),
                    Err(error) => {
                        let why = format!("a highlight would go that Folio does not have ({error})");
                        return later(config, item, destination, book, report, &why);
                    }
                }
            } else {
                Some("SDR_PUSH=0".to_string())
            };
            if let Some(why) = never {
                logln!(
                    "places: the highlights and notes in {} stay as they are: the words of one are \
                     gone, and Folio does not get it ({why})",
                    sidecar.dir.display()
                );
                answers.leave_notes();
            }
        }
        let Some(new) = rewritten(&sidecar, &answers) else {
            let why = "its sidecar could not be written anew";
            return later(config, item, destination, book, report, why);
        };
        if new.is_empty() {
            continue;
        }
        files.extend(new);
        gone = gone.saturating_add(answers.gone(&sidecar));
        moves.push(Moved {
            dir: sidecar.dir.clone(),
            page: answers.page.is_some(),
            notes: answers.moving,
        });
        sidecars.push(sidecar);
    }
    if sidecars.is_empty() {
        return unmoved(config, item, destination, book, report);
    }

    // The mark first, then every look at who may have the book open.
    let closed = Replacing::of(&item.id);
    let reading = reader_in_front(config, &|bound| halt.foreground(bound));
    let versions = {
        let _lock = sidecar_lock(halt)?;
        if halt.now() {
            return Err(ApiError::Interrupted);
        }
        // The download and the question took a while.
        if reading
            || being_opened(&item.id)
            || in_use(config, &item.id, &sdr::sdr_dir_for(destination))
            || positions::current(config, &item.id).as_ref() != Some(&seen)
            || !sidecars.iter().all(Sidecar::unchanged)
        {
            return Err(open_now(item, report));
        }
        let versions =
            versions_after(config, &item.id, book, destination, &item.sha256, &moves);
        if let Err(error) = write(config, item, destination, &files, &versions) {
            // Should even this fail, the plan stays and the new file waits.
            if let Some(plan) = plan(config, &item.id) {
                take_back(config, &item.id, destination, &plan)?;
            }
            // There is one mark for all: this one going later would take the
            // one with it that `later` may set.
            drop(closed);
            return later(config, item, destination, book, report, &error.to_string());
        }
        versions
    };
    logln!(
        "places: {:?} has a new version; page, highlights and notes moved with their words in {} \
         sidecar(s){}",
        item.title,
        sidecars.len(),
        if gone == 0 {
            String::new()
        } else {
            format!(", {gone} highlight(s) left out whose words are gone")
        }
    );
    Ok(Kept { versions, _closed: Some(closed) })
}

/// The book is open or being opened: the replacement waits as long as that is
/// so.
fn open_now(item: &ManifestItem, report: &mut SyncReport) -> ApiError {
    logln!("not replacing {} yet: a book is open in the reader, or was just now", item.title);
    report.skip(&item.id, Skip::BookInUse);
    ApiError::Interrupted
}

/// Whose sidecar it is, for an upload.
fn whose<'a>(seen: &Seen, sidecar: &'a Sidecar) -> Whose<'a> {
    match sidecar.reader.as_deref() {
        Some(reader) if sidecar.reader != seen.holder => Whose::Aside(reader),
        holder => Whose::Live(holder),
    }
}

/// Did what is in the sidecar go to Folio, or come from there?
fn folio_has(book: &BookState, seen: &Seen, sidecar: &Sidecar) -> bool {
    let marks = match whose(seen, sidecar) {
        Whose::Live(_) => book.marks(),
        Whose::Aside(reader) => book.slots.get(reader).copied().unwrap_or_default(),
    };
    sidecar.mtime <= marks.pushed_sdr_mtime || sidecar.mtime <= marks.applied_sdr_mtime
}

fn send(
    config: &Config,
    client: &Client,
    halt: &Halt,
    item: &ManifestItem,
    seen: &Seen,
    sidecar: &Sidecar,
    book: &BookState,
) -> Result<PushOutcome, ApiError> {
    let (dir, mtime) = (&sidecar.dir, sidecar.mtime);
    let text = upload_text(config, &item.id, book, dir, mtime, sidecar.reader.as_deref());
    push_sidecar(config, client, halt, &item.id, dir, mtime, whose(seen, sidecar), &text)
}

/// Takes note of that in the marks.
fn sent(book: &mut BookState, seen: &Seen, sidecar: &Sidecar) {
    match whose(seen, sidecar) {
        Whose::Live(_) => book.pushed_sdr_mtime = sidecar.mtime,
        Whose::Aside(reader) => {
            book.slots.entry(reader.to_string()).or_default().pushed_sdr_mtime = sidecar.mtime;
        }
    }
}

/// The new file comes and nothing is moved, unless Folio Home opens the book at
/// this moment.
fn unmoved(
    config: &Config,
    item: &ManifestItem,
    destination: &Path,
    book: &BookState,
    report: &mut SyncReport,
) -> Result<Kept, ApiError> {
    let closed = Replacing::of(&item.id);
    if being_opened(&item.id) {
        return Err(open_now(item, report));
    }
    drop_plan(config, &item.id);
    let kept = leave(config, &item.id, book, destination, &item.sha256);
    Ok(Kept { _closed: Some(closed), ..kept })
}

/// The new file waits for the next pass because of `why`, or comes without its
/// places when it waited long enough.
fn later(
    config: &Config,
    item: &ManifestItem,
    destination: &Path,
    book: &BookState,
    report: &mut SyncReport,
    why: &str,
) -> Result<Kept, ApiError> {
    let before = record(config, &item.id)
        .and_then(|record| record.waiting)
        .filter(|waiting| waiting.to == item.sha256)
        .map_or(0, |waiting| waiting.passes);
    let passes = before.saturating_add(1);
    if passes >= PASSES {
        logln!(
            "places: {:?} is replaced without moving anything, after {passes} passes: {why}",
            item.title
        );
        return unmoved(config, item, destination, book, report);
    }
    let counted = change(config, &item.id, |record| {
        record.waiting = Some(Waiting { to: item.sha256.clone(), passes });
    });
    if let Err(error) = counted {
        // Passes that cannot be counted would keep the new version away for good.
        logln!(
            "places: {:?} is replaced without moving anything: {why}, and its record could not be \
             written ({error})",
            item.title
        );
        return unmoved(config, item, destination, book, report);
    }
    Err(ApiError::Io(other(format!(
        "the new version waits, its places could not be moved yet ({passes} of {PASSES}): {why}"
    ))))
}

/// The steps of a move, under the sidecar lock. On an error the plan says what
/// may have been changed.
fn write(
    config: &Config,
    item: &ManifestItem,
    destination: &Path,
    files: &[NewFile],
    versions: &Versions,
) -> io::Result<()> {
    let before = positions::ensure_book_dir(config, &item.id)?.join(BEFORE_DIR);
    match fs::remove_dir_all(&before) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    positions::real_dir_or_create(&before)?;
    for file in files {
        let dir = before.join(file.reader.as_deref().unwrap_or(NOBODY));
        positions::real_dir_or_create(&dir)?;
        let copy = dir.join(&file.name);
        sdr::replace_file(&copy, &file.before, Some(date(file.dated)?))?;
        if fs::read(&copy)? != file.before {
            return Err(other(format!("{} does not read back as it was written", copy.display())));
        }
        #[cfg(test)]
        cut::here();
    }
    // The plan's own write makes the name of this directory last.
    sdr::sync_dir(&before);
    let plan = Plan {
        book: destination.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        to: item.sha256.clone(),
        files: files
            .iter()
            .map(|file| PlannedFile {
                reader: file.reader.clone(),
                name: file.name.clone(),
                before: sha_of(&file.before),
                after: sha_of(&file.after),
                dated: file.dated,
            })
            .collect(),
        versions: versions.clone(),
    };
    change(config, &item.id, |record| record.moving = Some(plan))?;
    #[cfg(test)]
    cut::here();
    for file in files {
        let path = file.dir.join(&file.name);
        sdr::replace_file(&path, &file.after, Some(date(file.date)?))?;
        #[cfg(test)]
        cut::spoil(&path);
        if fs::read(&path)? != file.after {
            return Err(other(format!("{} does not read back as it was written", path.display())));
        }
        #[cfg(test)]
        cut::here();
    }
    Ok(())
}

fn date(unix_secs: u64) -> io::Result<SystemTime> {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(unix_secs))
        .ok_or_else(|| other(format!("the date {unix_secs} is out of range")))
}

/// Is a book open in the reader, as far as appmgrd says? With `LIPC=0` it is
/// not asked and the dates decide alone, as everywhere; when it does not
/// answer, a book may be open.
fn reader_in_front(config: &Config, foreground: &dyn Fn(Duration) -> Option<String>) -> bool {
    config.lipc && foreground(APP_WAIT).is_none_or(|app| app == lipc::APP_READER)
}

// ---- after a cut -------------------------------------------------------------------

/// The sidecar of `reader` now, or the one beside the book while nobody holds
/// it.
fn dir_now(config: &Config, book_id: &str, book: &Path, holder: Option<&str>, reader: Option<&str>) -> Option<PathBuf> {
    match reader {
        Some(id) if reader != holder => positions::stash_dir(config, book_id, id),
        _ => Some(sdr::sdr_dir_for(book)),
    }
}

/// Gives every file of the plan its bytes and its date from before, then drops
/// the plan. One that is not as the move left it was written by the reader
/// application since, in the old version of the book: it stays, but for the
/// annotations in it that the move had moved ([`untangled`]), and the copies
/// from before are kept under a name no move writes to. The caller holds the
/// sidecar lock.
fn take_back(config: &Config, book_id: &str, book: &Path, plan: &Plan) -> io::Result<()> {
    let seen = positions::current(config, book_id)
        .ok_or_else(|| other("the book's sidecars are changing hands"))?;
    let kept = positions::ensure_book_dir(config, book_id)?;
    let before = kept.join(BEFORE_DIR);
    let mut read_in = false;
    for file in &plan.files {
        let reader = file.reader.as_deref();
        let Some(dir) = dir_now(config, book_id, book, seen.holder.as_deref(), reader) else {
            continue;
        };
        let mut path = dir.join(&file.name);
        if !positions::exists(&path) {
            // Its reader opened the book since: the files of a sidecar that
            // comes back are named after the book as it is called now.
            if let (Some(stem), Some((_, kind))) =
                (book.file_stem().and_then(|stem| stem.to_str()), file.name.rsplit_once('.'))
            {
                path = dir.join(format!("{stem}.{kind}"));
            }
        }
        let (bytes_now, dated_now) = match read_file(&path) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let now = sha_of(&bytes_now);
        if now == file.before {
            continue;
        }
        let copy = read_file(&before.join(reader.unwrap_or(NOBODY)).join(&file.name));
        let copy = copy.ok().map(|(bytes, _)| bytes).filter(|bytes| sha_of(bytes) == file.before);
        match copy {
            Some(bytes) if now == file.after || spoiled(&path) => {
                sdr::replace_file(&path, &bytes, Some(date(file.dated)?))?;
                #[cfg(test)]
                cut::here();
            }
            Some(bytes) => {
                read_in = true;
                logln!(
                    "places: {} was written since; what is new in it stays, and the files from \
                     before are kept in {}",
                    path.display(),
                    kept.join(KEPT_DIR).display()
                );
                if let Some(bytes) = untangled(&bytes_now, &bytes) {
                    sdr::replace_file(&path, &bytes, Some(date(dated_now)?))?;
                }
            }
            None => logln!("places: the copy of {} is damaged; it stays as it is", path.display()),
        }
    }
    if read_in {
        let to = kept.join(KEPT_DIR);
        let _ = fs::remove_dir_all(&to);
        if let Err(error) = fs::rename(&before, &to) {
            logln!("places: {} could not be kept: {error}", before.display());
        }
    }
    change(config, book_id, |record| record.moving = None)
}

/// The annotation file `now`, which the reader application wrote on from what a
/// move had left there, with every annotation of `before` at its place in there
/// again. `None`: there is nothing to put right.
fn untangled(now: &[u8], before: &[u8]) -> Option<Vec<u8>> {
    let was = krds::annotations(before)?;
    let places: Vec<_> = krds::annotations(now)?
        .iter()
        .map(|one| {
            let same = |old: &&Annotation| one.made != 0 && (old.kind, old.made) == (one.kind, one.made);
            let old = was.iter().find(same).unwrap_or(one);
            Some((old.start, old.end))
        })
        .collect();
    krds::with_annotations(now, &places).filter(|bytes| bytes != now)
}

/// Is it no file the Kindle could have written? Then it is what the move left.
fn spoiled(path: &Path) -> bool {
    let Ok((bytes, _)) = read_file(path) else {
        return true;
    };
    krds::pages(&bytes).is_none() && krds::annotations(&bytes).is_none()
}

/// How a replacement that may have been cut short was found.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// None was.
    Nothing,
    /// The new file was not there: every sidecar is as before it.
    TakenBack,
    /// The new file is there, and with it what the state has to say. `to`: its
    /// sha256.
    Placed { book: PathBuf, to: String, versions: Versions },
    /// A book may be open, or the disk does not do it: later.
    Waits,
}

/// What settling one needs from whoever does it.
struct Site<'a> {
    sdr_locks: &'a [PathBuf],
    halted: &'a dyn Fn() -> bool,
    foreground: &'a dyn Fn(Duration) -> Option<String>,
    /// Somebody tapped the book and waits: it is closed when the conditions of a
    /// swap are met (`positions::hold`). Otherwise a pass is in no hurry.
    tapped: bool,
}

impl Site<'_> {
    fn may_be_open(&self, config: &Config, book_id: &str, sdr_dir: &Path) -> bool {
        if reader_in_front(config, self.foreground) {
            return true;
        }
        if !self.tapped {
            return being_opened(book_id) || in_use(config, book_id, sdr_dir);
        }
        sdr::latest_mtime(sdr_dir).is_some_and(|mtime| {
            let age = unix_now().saturating_sub(i64::try_from(mtime).unwrap_or(i64::MAX));
            (0..REST_SECS).contains(&age)
        })
    }
}

/// Settles what a cut left of a replacement. See the head of this file.
fn recover(config: &Config, site: &Site, book_id: &str) -> Found {
    let Some(planned) = plan(config, book_id) else {
        return Found::Nothing;
    };
    let Some(book) = contained_join(&config.document_dir, &planned.book) else {
        return Found::Nothing;
    };
    let waits = |why: &str| {
        logln!("places: the replacement of {} that was cut short waits: {why}", planned.book);
        Found::Waits
    };
    if (site.halted)() {
        return Found::Waits;
    }
    if api::hash_file(&book).is_ok_and(|sha256| sha256.eq_ignore_ascii_case(&planned.to)) {
        return Found::Placed { book, to: planned.to.clone(), versions: planned.versions.clone() };
    }
    if site.may_be_open(config, book_id, &sdr::sdr_dir_for(&book)) {
        return waits("a book is open in the reader, or was just now");
    }
    let _lock = match lock::acquire_sdr(site.sdr_locks, SDR_LOCK_WAIT) {
        SdrLock::Held(file) => file,
        SdrLock::Busy | SdrLock::Unavailable => return waits("the sidecar lock is not to be had"),
    };
    if (site.halted)() {
        return Found::Waits;
    }
    // Somebody else may have settled it while the lock was not to be had.
    match plan(config, book_id) {
        None => return Found::Nothing,
        Some(now) if now != planned => return waits("another one has begun"),
        Some(_) => {}
    }
    match take_back(config, book_id, &book, &planned) {
        Ok(()) => {
            logln!(
                "places: the replacement of {} was cut short; its page, highlights and notes are \
                 as before",
                planned.book
            );
            Found::TakenBack
        }
        Err(error) => waits(&error.to_string()),
    }
}

/// May Folio Home open the book, which somebody tapped? Not while its places are
/// half moved, or moved and the file is still the old one. That is put right
/// here and now, so the answer is no only while it cannot be: the reader
/// application is in front, its last write is a moment ago, or another kindled
/// is at work. `own_pass`: a pass of this process runs; it has no move under way
/// for this book, or the tap would have seen its mark (`super::being_replaced`).
pub fn ready(
    config: &Config,
    options: &SwapOptions,
    halted: &dyn Fn() -> bool,
    own_pass: bool,
    book_id: &str,
) -> bool {
    if plan(config, book_id).is_none() {
        return true;
    }
    let _pass = match lock::acquire(&options.pass_lock_paths) {
        PassLock::Held(file) => Some(file),
        PassLock::Busy if own_pass => None,
        PassLock::Busy | PassLock::Unavailable => return false,
    };
    let site = Site {
        sdr_locks: &options.lock_paths,
        halted,
        foreground: &|bound| options.foreground(config, bound),
        tapped: true,
    };
    recover(config, &site, book_id) != Found::Waits
}

/// The books with a move that was not finished: one look at each directory
/// under `positions`.
fn unfinished(config: &Config) -> Vec<String> {
    let Ok(entries) = fs::read_dir(positions::root(config)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|id| plan(config, id).is_some())
        .collect()
}

fn in_pass(config: &Config, halt: &Halt, book_id: &str) -> Found {
    let site = Site {
        sdr_locks: halt.sdr_lock,
        halted: &|| halt.now(),
        foreground: &|bound| halt.foreground(bound),
        tapped: false,
    };
    recover(config, &site, book_id)
}

/// The first thing of a pass, before Folio is asked for anything: while the
/// old file is there its reader must find the old places, also when Folio does
/// not answer. The rest is [`settle`]'s.
pub(super) fn take_back_all(config: &Config, halt: &Halt) {
    for id in unfinished(config) {
        in_pass(config, halt, &id);
    }
}

/// The same without a pass: when the daemon starts, before Folio Home opens a
/// book, and instead of a pass while there is no network. Not while a pass of
/// another process is at work: its move is not one that was cut short.
pub fn recover_now(
    config: &Config,
    pass_locks: &[PathBuf],
    sdr_locks: &[PathBuf],
    halted: &dyn Fn() -> bool,
    foreground: &dyn Fn(Duration) -> Option<String>,
) {
    let found = unfinished(config);
    if found.is_empty() {
        return;
    }
    let PassLock::Held(_pass) = lock::acquire(pass_locks) else {
        return;
    };
    let site = Site { sdr_locks, halted, foreground, tapped: false };
    for id in found {
        recover(config, &site, &id);
    }
}

/// What the rest of a pass has to know of replacements that were cut short.
#[derive(Default)]
pub(super) struct Settled {
    /// These books are left alone in this pass.
    pub waits: BTreeSet<String>,
    placed: Vec<String>,
}

/// Settles every one, and writes into `state` what it does not know yet of a
/// new file that is there: that the book is this file now, and which sidecars
/// count in another one. Once the state is saved, [`Settled::saved`] drops the
/// plans.
pub(super) fn settle(config: &Config, halt: &Halt, state: &mut State) -> Settled {
    let mut settled = Settled::default();
    for id in unfinished(config) {
        let book = state.books.get_mut(&id);
        match in_pass(config, halt, &id) {
            Found::Nothing | Found::TakenBack => {}
            Found::Waits => {
                settled.waits.insert(id);
            }
            Found::Placed { book: path, to, versions } => {
                if let Some(book) = book.filter(|book| book.sha256 != to) {
                    if book.path == path {
                        versions.enter(book, &to, arrived(&path).unwrap_or(0));
                        book.sha256 = to;
                    } else {
                        // Only the ending of its name is new: this pass still
                        // has to take the old file away.
                        book.texts = versions.texts;
                        book.notes = versions.notes;
                    }
                }
                settled.placed.push(id);
            }
        }
    }
    settled
}

impl Settled {
    pub fn saved(&self, config: &Config) {
        for id in &self.placed {
            drop_plan(config, id);
        }
    }
}

fn drop_plan(config: &Config, book_id: &str) {
    if let Err(error) = forget(config, book_id) {
        logln!("places: the finished plan of {book_id} could not be removed: {error}");
    }
}

/// The new file could not be placed: with the old one still there, so are its
/// places.
pub(super) fn not_placed(config: &Config, halt: &Halt, book_id: &str) {
    in_pass(config, halt, book_id);
}

/// The state on disk says that the book is the new file: its move is over.
pub(super) fn finished(config: &Config, state: &State, book_id: &str) {
    let sha256 = state.books.get(book_id).map(|book| book.sha256.as_str());
    if plan(config, book_id).is_some_and(|plan| Some(plan.to.as_str()) == sha256) {
        drop_plan(config, book_id);
    }
}

/// The tests end a pass at any step of a replacement as a power cut would: by
/// a panic, after which nothing of the pass runs.
#[cfg(test)]
pub(crate) mod cut {
    use std::cell::Cell;
    use std::path::Path;

    thread_local! {
        /// How many steps from now the cut comes; 0: none does.
        pub(crate) static STEPS: Cell<usize> = const { Cell::new(0) };
        /// How many files from now one is damaged on its way to the disk.
        pub(crate) static SPOIL: Cell<usize> = const { Cell::new(0) };
    }

    fn due(counter: &'static std::thread::LocalKey<Cell<usize>>) -> bool {
        let left = counter.get();
        counter.set(left.saturating_sub(1));
        left == 1
    }

    pub(crate) fn here() {
        if due(&STEPS) {
            panic!("cut");
        }
    }

    pub(crate) fn spoil(path: &Path) {
        if due(&SPOIL) {
            std::fs::write(path, b"half a fi").unwrap();
        }
    }
}
