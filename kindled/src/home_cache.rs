//! The offline half of Folio Home: titles, progress and small covers kept in
//! `<base>/home/` so the page renders with no network.
//!
//! ```text
//! <base>/home/library.json         metadata, replaced atomically
//! <base>/home/covers/<sha256>.jpg  content-addressed covers, verified
//! ```
//!
//! Only `refresh` writes, and only from inside a Normal pass (under the pass
//! lock) with HOME=1. A failure here is logged and never becomes a pass error:
//! a missing cover must not turn passes into retries or show up as a sync
//! error on the device page. The HTTP thread only ever calls `load` and
//! `read_cover`, and `choose_reader`, which keeps the reader chosen on the
//! People screen in memory until the next pass stores it. With `OFFLINE=1` it
//! stores the choice itself while there is no network, and so no pass
//! (`store_choice`).
//!
//! Reader profiles (0.6.0) ride in the same file: the readers the server
//! announced, the default one, the owner of each book and the stored choice.
//! All of it is left out of the file when there is nothing to say, so a
//! library without readers is byte for byte the file 0.5.0 wrote, and 0.5.0
//! (which ignores members it does not know) still reads a file with them.
//!
//! Reader positions (0.7.0) add each reader's own progress in a book to that
//! book's entry, under the same rule: left out when nobody has any, so a
//! library without it is byte for byte the file 0.6.1 wrote, and 0.6.1 still
//! reads a file with it.
//!
//! Children: which readers are children, which of them each book suits, and
//! the digest of the code to leave a child's profile ride in the file under
//! the same rule. Folio Home keeps to them without the network, so what this
//! file does not say is hidden from a child. The digest is no protection for
//! the code: four digits are found by trying them all. It only keeps the code
//! from being read at a glance by whoever opens the file over USB.
//!
//! With `RESUME=1` an entry also keeps where each reader left the book on the
//! website, so that it opens there without the network. Switched off, not a
//! byte of the file differs.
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
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::{
    ApiError, Client, HomeCover, Manifest, Reader, ReaderProgress, ResumeOffer,
    MAX_HOME_COVER_BYTES,
};
use crate::config::Config;
use crate::home_page::valid_sha;
use crate::state::{self, State};
use crate::{positions, sync};

/// Covers fetched per pass (the server's rate limit is 300 requests/min).
pub const MAX_FETCHES_PER_PASS: usize = 40;
/// Give up on the covers of this pass after this many transport failures in
/// a row: a server that does not answer would otherwise cost a timeout each.
const MAX_CONSECUTIVE_FAILURES: u32 = 3;
/// `library.json` is never read past this size.
const MAX_LIBRARY_BYTES: u64 = 2 * 1024 * 1024;
const LIBRARY_VERSION: u32 = 1;

pub fn dir(config: &Config) -> PathBuf {
    config.base_dir.join("home")
}

fn covers_dir(config: &Config) -> PathBuf {
    dir(config).join("covers")
}

fn library_file(config: &Config) -> PathBuf {
    dir(config).join("library.json")
}

/// What the cache knows about one book.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub title: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub filename: String,
    /// The server's number, as of the last pass.
    #[serde(default)]
    pub progress_percent: Option<f64>,
    #[serde(default)]
    pub last_read_at: Option<i64>,
    /// SHA-256 of the verified cover file; only set once it is on disk.
    #[serde(default)]
    pub cover: Option<String>,
    /// SHA-256 of the verified large cover (the hero's), likewise. Absent in
    /// a library written by 0.4.0, which still loads: the page falls back to
    /// `cover`.
    #[serde(default)]
    pub cover_large: Option<String>,
    /// The id of the reader this book belongs to on this Kindle (the one who
    /// sent it); `None` for a shared book. Only ever one of `readers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader: Option<String>,
    /// How far each reader is in this book and when they last read it, as of
    /// the last pass, by reader id: the readers who have a position of their
    /// own (`progress_percent` and `last_read_at` above are the owner's).
    /// Only ever ids of `readers`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub readers: BTreeMap<String, ReaderProgress>,
    /// The children this book suits, by reader id. A child's pages show no
    /// book that does not name them here. Only ever ids of `readers`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<String>,
    /// Where each reader left this book on the website, as of the last pass,
    /// by reader id. Only ever ids of `readers`, and only while
    /// [`Library::resume`] is set.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resume: BTreeMap<String, ResumeOffer>,
}

/// `library.json`. A `BTreeMap` and no timestamps, so an unchanged library
/// serializes to the same bytes and is not rewritten.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Library {
    pub version: u32,
    pub books: BTreeMap<String, Entry>,
    /// Covers whose bytes did not match what the manifest announced, as
    /// `book id -> announced sha256` (`book id.l` for the large cover). Not fetched again until the announced
    /// hash changes (a proxy that re-encodes JPEGs would otherwise cost a
    /// download per pass, and 40 such books would starve the rest).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rejected: BTreeMap<String, String>,
    /// The reader profiles the server announced, in its order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<Reader>,
    /// The server's choice of reader for a Kindle nobody has chosen on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reader: Option<String>,
    /// The reader chosen on this Kindle (`POST /who`), as of the last pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen_reader: Option<String>,
    /// The digest (see [`leave_code_digest`]) of the code that leads from a
    /// child's profile to a grown-up's; `None` without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leave_code: Option<String>,
    /// The website's pages may be compared with the Kindle's: `RESUME=1`,
    /// reader positions in force, and at the last pass the clocks of the two
    /// agreed (which of two pages is the newer is told by the clocks).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume: bool,
}

/// The digest under which the server names a code of four digits.
pub fn leave_code_digest(code: &str) -> String {
    crate::api::hex(&Sha256::digest(format!("folio leave code\0{code}")))
}

impl Default for Library {
    fn default() -> Library {
        Library {
            version: LIBRARY_VERSION,
            books: BTreeMap::new(),
            rejected: BTreeMap::new(),
            readers: Vec::new(),
            default_reader: None,
            chosen_reader: None,
            leave_code: None,
            resume: false,
        }
    }
}

/// The reader chosen on the People screen since this daemon started. RAM
/// only: the next Normal pass stores it in `library.json` (see `refresh`), or
/// `store_choice` does without a network, and from there it is read again
/// after a restart.
static CHOSEN_READER: Mutex<Option<String>> = Mutex::new(None);

fn chosen_slot() -> MutexGuard<'static, Option<String>> {
    CHOSEN_READER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Remembers the reader chosen on the People screen. The caller has checked
/// that `id` is one of the cached readers.
pub fn choose_reader(id: &str) {
    *chosen_slot() = Some(id.to_string());
}

/// The choice made since the daemon started, if any.
pub fn chosen_reader() -> Option<String> {
    chosen_slot().clone()
}

/// Forgets the choice, as a daemon start does (the tests share the slot).
#[cfg(test)]
pub fn forget_chosen_reader() {
    *chosen_slot() = None;
}

impl Library {
    fn has_reader(&self, id: &str) -> bool {
        self.readers.iter().any(|reader| reader.id == id)
    }

    /// The reader whose Home it is: `chosen` (the choice made since the
    /// daemon started), else the stored choice, else the server's default,
    /// else the first reader; each only while it is still a reader. `None`
    /// without readers.
    pub fn active_reader(&self, chosen: Option<&str>) -> Option<&Reader> {
        [
            chosen,
            self.chosen_reader.as_deref(),
            self.default_reader.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(|id| self.readers.iter().find(|reader| reader.id == id))
        .or_else(|| self.readers.first())
    }

    fn references(&self, sha: &str) -> bool {
        self.books.values().any(|entry| {
            entry.cover.as_deref() == Some(sha) || entry.cover_large.as_deref() == Some(sha)
        })
    }
}

/// Reads the cache for the HTTP thread: at most 2 MiB, any problem (missing,
/// corrupt, a version this build does not know, a symlink) is an empty
/// library, and the page then shows file-stem titles. Never logs.
pub fn load(config: &Config) -> Library {
    read_library(&library_file(config)).unwrap_or_default()
}

fn read_library(path: &Path) -> Option<Library> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_LIBRARY_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if u64::try_from(bytes.len()).ok()? > MAX_LIBRARY_BYTES {
        return None;
    }
    let library: Library = serde_json::from_slice(&bytes).ok()?;
    (library.version == LIBRARY_VERSION).then_some(library)
}

/// The bytes of a cover the page may serve: `sha` must be referenced by the
/// library, and the file a regular file (never a symlink) of at most 256 KiB.
/// The path is rebuilt from the validated hash, never from request text.
pub fn read_cover(config: &Config, library: &Library, sha: &str) -> Option<Vec<u8>> {
    if !valid_sha(sha) || !library.references(sha) {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(covers_dir(config).join(format!("{sha}.jpg")))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_HOME_COVER_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_HOME_COVER_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

/// `<sha>.jpg` or `<sha>.jpg.part` with a lower-case 64-hex stem: the only
/// names the GC may ever delete.
fn is_cover_file_name(name: &str) -> bool {
    let stem = name.strip_suffix(".part").unwrap_or(name);
    stem.strip_suffix(".jpg").is_some_and(valid_sha)
}

/// `(file name, size)` of the cover files in the covers directory. Empty when
/// the directory is missing.
fn covers_on_disk(config: &Config) -> BTreeMap<String, u64> {
    let mut found = BTreeMap::new();
    let Ok(entries) = fs::read_dir(covers_dir(config)) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_cover_file_name(&name) {
            continue;
        }
        // symlink_metadata: a link is not a cover, whatever it points at.
        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
            if meta.is_file() {
                found.insert(name, meta.len());
            }
        }
    }
    found
}

/// What a refresh intends to do. `library` is the new metadata with covers
/// set only where the file is already on disk with the announced size.
#[derive(Debug, Clone, PartialEq)]
pub struct CachePlan {
    pub titles: usize,
    pub fetch: Vec<Fetch>,
    /// File names in `covers/` that nothing references any more.
    pub delete: Vec<String>,
    pub library: Library,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetch {
    pub id: String,
    pub cover: HomeCover,
    /// The 480x720 rendition rather than the thumbnail.
    pub large: bool,
}

/// The key under which a rejected download is remembered.
fn rejected_key(id: &str, large: bool) -> String {
    if large {
        format!("{id}.l")
    } else {
        id.to_string()
    }
}

/// Collects the fetches and remembered rejections while the covers of every
/// book are decided.
struct Resolver<'a> {
    previous: &'a Library,
    on_disk: &'a BTreeMap<String, u64>,
    fetch: Vec<Fetch>,
    rejected: BTreeMap<String, String>,
}

impl Resolver<'_> {
    /// One cover of one book: the sha the entry keeps naming, and possibly a
    /// fetch (or a remembered rejection). `held` is the file we already have
    /// for this book; `home_known` is false when the server said nothing
    /// about the book (an older server: keep what we hold).
    fn cover(
        &mut self,
        id: &str,
        large: bool,
        held: Option<String>,
        announced: Option<&HomeCover>,
        home_known: bool,
    ) -> Option<String> {
        let mut cover = held;
        if let Some(announced) = announced.filter(|c| usable(c)) {
            let key = rejected_key(id, large);
            if self.on_disk.get(&format!("{}.jpg", announced.sha256)) == Some(&announced.size) {
                cover = Some(announced.sha256.clone());
            } else if self.previous.rejected.get(&key) == Some(&announced.sha256) {
                // Fetched before and the bytes never matched: wait for a
                // different announcement.
                self.rejected.insert(key, announced.sha256.clone());
            } else {
                self.fetch.push(Fetch {
                    id: id.to_string(),
                    cover: announced.clone(),
                    large,
                });
            }
        } else if home_known {
            // The server says this book has no such cover (any more).
            cover = None;
        }
        cover
    }
}

/// A usable cover announcement: a real hash and a believable size.
fn usable(cover: &HomeCover) -> bool {
    valid_sha(&cover.sha256)
        && cover.size >= 1
        && usize::try_from(cover.size).is_ok_and(|size| size <= MAX_HOME_COVER_BYTES)
}

/// The decision, from the manifest, the tracked books, the library that is
/// there now and the cover files on disk. Pure.
pub fn plan_with(
    manifest: &Manifest,
    state: &State,
    previous: &Library,
    on_disk: &BTreeMap<String, u64>,
) -> CachePlan {
    let mut books: BTreeMap<String, Entry> = BTreeMap::new();
    let mut resolver = Resolver {
        previous,
        on_disk,
        fetch: Vec::new(),
        rejected: BTreeMap::new(),
    };
    let readers = manifest.readers.clone();
    // An id is kept only while it names one of the readers: without readers
    // no book has an owner and the file is the one 0.5.0 wrote.
    let is_reader = |id: &str| readers.iter().any(|reader| reader.id == id);
    let known = |id: Option<&String>| -> Option<String> { id.filter(|id| is_reader(id)).cloned() };
    // The same for the readers who have a position of their own in a book.
    let known_progress = |all: &BTreeMap<String, ReaderProgress>| -> BTreeMap<String, ReaderProgress> {
        all.iter()
            .filter(|(id, _)| is_reader(id))
            .map(|(id, own)| (id.clone(), own.clone()))
            .collect()
    };
    let known_children = |all: &[String]| -> Vec<String> {
        all.iter().filter(|id| is_reader(id)).cloned().collect()
    };

    for item in &manifest.items {
        let home = item.home.as_ref();
        let before = previous.books.get(&item.id);
        // The covers we already hold for this book, if their files are still there.
        let held = |pick: fn(&Entry) -> Option<&String>| {
            before
                .and_then(pick)
                .cloned()
                .filter(|sha| on_disk.contains_key(&format!("{sha}.jpg")))
        };
        let cover = resolver.cover(
            &item.id,
            false,
            held(|entry| entry.cover.as_ref()),
            home.and_then(|info| info.cover.as_ref()),
            home.is_some(),
        );
        let cover_large = resolver.cover(
            &item.id,
            true,
            held(|entry| entry.cover_large.as_ref()),
            home.and_then(|info| info.cover_large.as_ref()),
            home.is_some(),
        );
        books.insert(
            item.id.clone(),
            Entry {
                title: item.title.clone(),
                author: item
                    .author
                    .clone()
                    .filter(|author| !author.trim().is_empty()),
                filename: item.filename.clone(),
                progress_percent: home.and_then(|info| info.progress_percent),
                last_read_at: home.and_then(|info| info.last_read_at),
                cover,
                cover_large,
                reader: known(home.and_then(|info| info.reader.as_ref())),
                readers: home
                    .map(|info| known_progress(&info.readers))
                    .unwrap_or_default(),
                children: home
                    .map(|info| known_children(&info.children))
                    .unwrap_or_default(),
                resume: item
                    .resume
                    .iter()
                    .filter(|(id, _)| is_reader(id))
                    .map(|(id, offer)| (id.clone(), offer.clone()))
                    .collect(),
            },
        );
    }
    // Books that are on the device but no longer announced keep their title.
    for (id, entry) in &previous.books {
        if !books.contains_key(id) && state.books.contains_key(id) {
            let mut kept = entry.clone();
            kept.cover = kept
                .cover
                .filter(|sha| on_disk.contains_key(&format!("{sha}.jpg")));
            kept.cover_large = kept
                .cover_large
                .filter(|sha| on_disk.contains_key(&format!("{sha}.jpg")));
            kept.reader = known(entry.reader.as_ref());
            kept.readers.retain(|id, _| is_reader(id));
            // A book whose removal is announced suits whom it suited until it
            // is gone. One the server no longer names at all may have been
            // deleted or merged into a book hidden from a child, and nothing
            // on the website could hide it any more: it is for no child.
            let removal = manifest.removals.iter().any(|removal| removal.id == *id);
            kept.children.retain(|child| removal && is_reader(child));
            // Nobody says any more where they are on the website.
            kept.resume.clear();
            books.insert(id.clone(), kept);
        }
    }

    // A book whose new cover is still to be fetched keeps naming its old one
    // (`held`), so "referenced" is simply what the new library names.
    let referenced = referenced_files(&books);
    let delete = on_disk
        .keys()
        .filter(|name| !referenced.contains(*name))
        .cloned()
        .collect();
    let Resolver {
        mut fetch,
        rejected,
        ..
    } = resolver;
    // Every thumbnail first (they fill the shelf and the Library), then the
    // large covers, the most recently read book's first (it is the hero): a
    // pass that stops at the fetch cap leaves covers missing only where the
    // page needs them least. The sort is stable, so ties keep manifest order.
    fetch.sort_by_key(|wanted| {
        let read = if wanted.large {
            books.get(&wanted.id).and_then(|entry| entry.last_read_at)
        } else {
            None
        };
        (wanted.large, std::cmp::Reverse(read))
    });
    CachePlan {
        titles: books.len(),
        fetch,
        delete,
        library: Library {
            version: LIBRARY_VERSION,
            books,
            rejected,
            default_reader: known(manifest.default_reader.as_ref()),
            chosen_reader: known(previous.chosen_reader.as_ref()),
            leave_code: manifest.leave_code.clone().filter(|_| !readers.is_empty()),
            // `plan` knows the switch and the clocks.
            resume: false,
            readers,
        },
    }
}

/// The cover file names (`<sha>.jpg`) the entries name, thumbnails and large.
fn referenced_files(books: &BTreeMap<String, Entry>) -> BTreeSet<String> {
    books
        .values()
        .flat_map(|entry| [entry.cover.as_ref(), entry.cover_large.as_ref()])
        .flatten()
        .map(|sha| format!("{sha}.jpg"))
        .collect()
}

/// `plan_with` over the real directory. Reads only.
///
/// Each reader's own progress in a book is reader positions' (`POSITIONS`):
/// with the switch off the library keeps none of it, whatever the server
/// sends and whatever the file held, so that the file written is byte for
/// byte the one 0.6.1 wrote. The website's pages are dropped the same way
/// unless [`Library::resume`] holds.
pub fn plan(config: &Config, manifest: &Manifest, state: &State) -> CachePlan {
    let mut plan = plan_with(manifest, state, &load(config), &covers_on_disk(config));
    if !config.positions {
        for entry in plan.library.books.values_mut() {
            entry.readers.clear();
        }
    }
    let skew = manifest.received_at.and_then(|now| manifest.clock_skew_secs(now));
    plan.library.resume = config.resume
        && positions::in_force(config, plan.library.readers.len())
        && sync::clock_ok(skew);
    if !plan.library.resume {
        for entry in plan.library.books.values_mut() {
            entry.resume.clear();
        }
    }
    plan
}

/// The dry-run's one line.
pub fn plan_line(plan: &CachePlan) -> String {
    if plan.fetch.is_empty() && plan.delete.is_empty() {
        return "home cache: up to date".to_string();
    }
    format!(
        "home cache: {} titles, {} covers to fetch, {} stale covers to delete",
        plan.titles,
        plan.fetch.len(),
        plan.delete.len()
    )
}

/// Creates one directory level; an existing real directory is fine, a
/// symlink or file in its place is not (a planted link must not redirect the
/// writes). Never `create_dir_all`: a missing base directory is an error, not
/// a reason to build a tree.
fn ensure_dir(path: &Path) -> Result<(), String> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() => Ok(()),
                _ => Err(format!("{} exists but is not a directory", path.display())),
            }
        }
        Err(error) => Err(format!("cannot create {}: {error}", path.display())),
    }
}

/// Brings the cache in line with the manifest of a Normal pass that ran to the
/// end. Everything that goes wrong is logged here and swallowed.
pub fn refresh(
    config: &Config,
    client: &Client,
    halted: &dyn Fn() -> bool,
    manifest: &Manifest,
    state: &State,
) {
    if halted() {
        return;
    }
    let (home, covers) = (dir(config), covers_dir(config));
    if let Err(message) = ensure_dir(&home).and_then(|()| ensure_dir(&covers)) {
        logln!("home: cache unavailable ({message}); Folio Home keeps what it had");
        return;
    }
    let mut plan = plan(config, manifest, state);

    let mut failures: u32 = 0;
    for wanted in plan.fetch.iter().take(MAX_FETCHES_PER_PASS) {
        if halted() {
            return;
        }
        let cover = &wanted.cover;
        if !crate::sync::has_room(config, &covers, cover.size, 0) {
            logln!("home: no room for a cover; skipped");
            continue;
        }
        match fetch_cover(client, &covers, cover) {
            Ok(()) => {
                failures = 0;
                if let Some(entry) = plan.library.books.get_mut(&wanted.id) {
                    if wanted.large {
                        entry.cover_large = Some(cover.sha256.clone());
                    } else {
                        entry.cover = Some(cover.sha256.clone());
                    }
                }
            }
            Err(CoverError::Transport(message)) => {
                logln!("home: cover not fetched ({message})");
                failures = failures.saturating_add(1);
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    logln!("home: the server is not answering cover requests; the rest wait for the next pass");
                    break;
                }
            }
            Err(CoverError::Rejected(message)) => {
                logln!("home: cover not accepted ({message})");
                failures = 0;
            }
            Err(CoverError::Bad(message)) => {
                logln!("home: cover not accepted ({message}); not asked for again until the server announces a different one");
                failures = 0;
                plan.library
                    .rejected
                    .insert(rejected_key(&wanted.id, wanted.large), cover.sha256.clone());
            }
        }
    }

    // The reader chosen on the People screen since the daemon started is
    // stored here, by the pass thread under the pass lock, like the rest.
    if let Some(id) = chosen_reader().filter(|id| plan.library.has_reader(id)) {
        plan.library.chosen_reader = Some(id);
    }
    if let Err(error) = write_library_if_changed(config, &plan.library) {
        logln!("home: library.json not written ({error})");
    }
    if halted() {
        return;
    }
    // GC against the final library (a failed fetch kept its old cover).
    let referenced = referenced_files(&plan.library.books);
    for name in covers_on_disk(config).keys() {
        if !referenced.contains(name) && is_cover_file_name(name) {
            if let Err(error) = fs::remove_file(covers.join(name)) {
                logln!("home: could not delete a stale cover ({error})");
            }
        }
    }
}

enum CoverError {
    /// The request itself failed (network, status): worth counting.
    Transport(String),
    /// The bytes could not be stored (local I/O).
    Rejected(String),
    /// The bytes were wrong (size, hash, not a JPEG): remembered.
    Bad(String),
}

fn fetch_cover(client: &Client, covers: &Path, cover: &HomeCover) -> Result<(), CoverError> {
    let bytes = client
        .download_home_cover(&cover.url)
        .map_err(|error| match error {
            ApiError::TooLarge(message) => CoverError::Bad(message),
            other => CoverError::Transport(other.to_string()),
        })?;
    if u64::try_from(bytes.len()).ok() != Some(cover.size) {
        return Err(CoverError::Bad("the size differs from the manifest".into()));
    }
    if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Err(CoverError::Bad("not a JPEG".into()));
    }
    if crate::api::hex(&Sha256::digest(&bytes)) != cover.sha256 {
        return Err(CoverError::Bad(
            "the SHA-256 differs from the manifest".into(),
        ));
    }
    let target = covers.join(format!("{}.jpg", cover.sha256));
    let part = covers.join(format!("{}.jpg.part", cover.sha256));
    let stored = (|| -> std::io::Result<()> {
        let mut file = state::create_nofollow(&part)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&part, &target)
    })();
    stored.map_err(|error| {
        let _ = fs::remove_file(&part);
        CoverError::Rejected(format!("could not store it: {error}"))
    })
}

/// Writes `library.json` unless it already holds exactly these bytes.
fn write_library_if_changed(config: &Config, library: &Library) -> std::io::Result<bool> {
    let bytes = serde_json::to_vec_pretty(library)?;
    let target = library_file(config);
    if fs::read(&target).is_ok_and(|current| current == bytes) {
        return Ok(false);
    }
    let tmp = dir(config).join("library.json.tmp");
    let mut file = state::create_nofollow(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &target)?;
    Ok(true)
}

/// Writes the reader chosen on this Kindle into `library.json` right away, for
/// a choice made while no pass can store it (there is no network). Only an id
/// the file has a reader for. The caller makes sure that no pass is running:
/// that one writes the whole file anew.
pub fn store_choice(config: &Config, id: &str) {
    let Some(mut library) = read_library(&library_file(config)) else {
        return;
    };
    if !library.has_reader(id) {
        return;
    }
    library.chosen_reader = Some(id.to_string());
    if let Err(error) = write_library_if_changed(config, &library) {
        logln!("home: the chosen reader is not stored ({error}); a restart forgets the choice");
    }
}

/// Counts for `kindled home status` / doctor: `(titles, covers, cover bytes)`;
/// `None` when there is no cache directory yet.
pub fn stats(config: &Config) -> Option<(usize, usize, u64)> {
    if fs::symlink_metadata(dir(config)).ok()?.is_dir() {
        let titles = load(config).books.len();
        let on_disk = covers_on_disk(config);
        let covers = on_disk.keys().filter(|name| name.ends_with(".jpg")).count();
        let bytes = on_disk
            .iter()
            .filter(|(name, _)| name.ends_with(".jpg"))
            .map(|(_, size)| *size)
            .sum();
        return Some((titles, covers, bytes));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn sha_of(bytes: &[u8]) -> String {
        crate::api::hex(&Sha256::digest(bytes))
    }

    /// A tiny, valid-looking JPEG body of `extra` filler bytes.
    fn jpeg(extra: usize, seed: u8) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0];
        bytes.extend(std::iter::repeat_n(seed, extra));
        bytes
    }

    fn manifest(items: serde_json::Value) -> Manifest {
        serde_json::from_value(serde_json::json!({"version": 4, "generated_at": 1, "items": items}))
            .unwrap()
    }

    fn item(id: &str, title: &str, home: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "id": id, "title": title, "author": "An Author", "format": "azw3",
            "filename": format!("{title}.azw3"), "size": 1, "sha256": "aa",
            "url": format!("/api/v1/books/{id}/file"), "home": home
        })
    }

    fn cover_info(id: &str, bytes: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "progress_percent": 42.5, "last_read_at": 1_766_188_800i64,
            "cover": {"url": format!("/api/v1/books/{id}/home_cover"), "sha256": sha_of(bytes), "size": bytes.len()}
        })
    }

    /// Like `cover_info`, plus the large rendition (`?size=large`).
    fn cover_info_large(id: &str, small: &[u8], large: &[u8]) -> serde_json::Value {
        let mut info = cover_info(id, small);
        info["cover_large"] = serde_json::json!({
            "url": format!("/api/v1/books/{id}/home_cover?size=large"),
            "sha256": sha_of(large), "size": large.len()
        });
        info
    }

    fn tracked(ids: &[&str]) -> State {
        let mut state = State::default();
        for id in ids {
            state
                .books
                .insert((*id).to_string(), crate::state::BookState::default());
        }
        state
    }

    fn fixture(tag: &str) -> (PathBuf, Config) {
        let root =
            std::env::temp_dir().join(format!("kindled-homecache-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("docs")).unwrap();
        let mut config = Config::defaults("http://127.0.0.1:1", &root, &root.join("docs"));
        config.api_token = "tok".into();
        config.min_free_mb = 0;
        config.home = true;
        (root, config)
    }

    /// Serves `answer(path) -> (status, body)` on a loopback port; counts requests.
    struct Server {
        url: String,
        hits: Arc<Mutex<Vec<String>>>,
    }

    fn serve(answer: impl Fn(&str) -> (u16, Vec<u8>) + Send + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 2048];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                let (status, body) = answer(&path);
                log.lock().unwrap().push(path);
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Server { url, hits }
    }

    fn client_for(config: &Config, server: &Server) -> Config {
        let mut config = config.clone();
        config.server_url = server.url.clone();
        config
    }

    fn never() -> bool {
        false
    }

    // ---- plan ----

    #[test]
    fn plan_covers_the_new_unchanged_changed_kept_and_dropped_cases() {
        let a = jpeg(100, 1);
        let b = jpeg(200, 2);
        let b2 = jpeg(300, 3);
        let m = manifest(serde_json::json!([
            item("new", "New", cover_info("new", &a)),
            item("same", "Same", cover_info("same", &b)),
            item("chg", "Changed", cover_info("chg", &b2)),
        ]));
        let mut previous = Library::default();
        for (id, bytes) in [("same", &b), ("chg", &b)] {
            previous.books.insert(
                id.into(),
                Entry {
                    title: id.into(),
                    author: None,
                    filename: String::new(),
                    progress_percent: None,
                    last_read_at: None,
                    cover: Some(sha_of(bytes)),
                    cover_large: None,
                    reader: None,
                    readers: BTreeMap::new(),
                    children: vec![],
                    resume: BTreeMap::new(),
                },
            );
        }
        // An item the server dropped but the device still holds / does not hold.
        for id in ["held", "dropped"] {
            previous.books.insert(
                id.into(),
                Entry {
                    title: id.into(),
                    author: None,
                    filename: "x".into(),
                    progress_percent: None,
                    last_read_at: None,
                    cover: None,
                    cover_large: None,
                    reader: None,
                    readers: BTreeMap::new(),
                    children: vec![],
                    resume: BTreeMap::new(),
                },
            );
        }
        let on_disk = BTreeMap::from([
            (format!("{}.jpg", sha_of(&b)), b.len() as u64),
            (format!("{}.jpg", sha_of(&b2)), 5), // wrong size: refetch
            (format!("{}.jpg.part", sha_of(&a)), 7),
            (format!("{}.jpg", "e".repeat(64)), 9), // unreferenced
        ]);
        let plan = plan_with(&m, &tracked(&["held"]), &previous, &on_disk);

        assert_eq!(plan.titles, 4); // new, same, chg, held
        assert!(plan.library.books.contains_key("held"));
        assert!(!plan.library.books.contains_key("dropped"));
        let fetched: Vec<&str> = plan.fetch.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(fetched, ["new", "chg"]);
        // "same" is referenced without a fetch; "chg" keeps the old cover until the new one lands.
        assert_eq!(
            plan.library.books["same"].cover.as_deref(),
            Some(sha_of(&b).as_str())
        );
        assert_eq!(
            plan.library.books["chg"].cover.as_deref(),
            Some(sha_of(&b).as_str())
        );
        assert_eq!(plan.library.books["new"].cover, None);
        assert_eq!(plan.library.books["same"].progress_percent, Some(42.5));
        assert_eq!(
            plan.library.books["same"].author.as_deref(),
            Some("An Author")
        );
        // GC: the stray, the .part and the wrong-size file of an announced hash
        // are not referenced; the old cover of "chg" and "same" still is.
        let mut delete = plan.delete.clone();
        delete.sort();
        let mut expected = vec![
            format!("{}.jpg", "e".repeat(64)),
            format!("{}.jpg", sha_of(&b2)),
            format!("{}.jpg.part", sha_of(&a)),
        ];
        expected.sort();
        assert_eq!(delete, expected);
        assert_eq!(
            plan_line(&plan),
            "home cache: 4 titles, 2 covers to fetch, 3 stale covers to delete"
        );
    }

    #[test]
    fn nothing_to_do_is_up_to_date_and_an_old_server_gets_titles_only() {
        let m = manifest(serde_json::json!([{
            "id": "a", "title": "Old Server", "format": "azw3", "filename": "Old Server.azw3",
            "size": 1, "sha256": "aa", "url": "/x"
        }]));
        let plan = plan_with(&m, &tracked(&[]), &Library::default(), &BTreeMap::new());
        assert_eq!(plan.titles, 1);
        assert!(plan.fetch.is_empty() && plan.delete.is_empty());
        assert_eq!(plan.library.books["a"].title, "Old Server");
        assert_eq!(plan.library.books["a"].progress_percent, None);
        assert_eq!(plan.library.books["a"].cover, None);
        assert_eq!(plan_line(&plan), "home cache: up to date");
    }

    #[test]
    fn unusable_covers_are_never_fetched() {
        let good = jpeg(10, 4);
        let sha = sha_of(&good);
        let url = "/api/v1/books/a/home_cover";
        for cover in [
            serde_json::json!({"url": url, "sha256": "short", "size": 10}),
            serde_json::json!({"url": url, "sha256": sha.to_uppercase(), "size": 10}),
            serde_json::json!({"url": url, "sha256": sha, "size": 0}),
            serde_json::json!({"url": url, "sha256": sha, "size": 262_145}),
        ] {
            let m = manifest(serde_json::json!([item(
                "a",
                "A",
                serde_json::json!({"cover": cover})
            )]));
            let plan = plan_with(&m, &tracked(&[]), &Library::default(), &BTreeMap::new());
            assert!(plan.fetch.is_empty(), "{cover}");
        }
        let at_cap = serde_json::json!({"cover": {"url": url, "sha256": sha, "size": 262_144}});
        let m = manifest(serde_json::json!([item("a", "A", at_cap)]));
        assert_eq!(
            plan_with(&m, &tracked(&[]), &Library::default(), &BTreeMap::new())
                .fetch
                .len(),
            1
        );
    }

    // ---- refresh ----

    #[test]
    fn thumbnails_are_fetched_before_large_covers_and_the_hero_s_large_one_first() {
        let covers: Vec<(Vec<u8>, Vec<u8>)> = (0..3u8)
            .map(|n| (jpeg(100, n), jpeg(400, n.saturating_add(10))))
            .collect();
        let mut items = Vec::new();
        // "b" was read last: its large cover is the hero's.
        for (index, (id, read)) in [("a", 100i64), ("b", 300), ("c", 200)].iter().enumerate() {
            let (small, large) = &covers[index];
            let mut info = cover_info_large(id, small, large);
            info["last_read_at"] = serde_json::json!(read);
            items.push(item(id, id, info));
        }
        let m = manifest(serde_json::Value::Array(items));
        let plan = plan_with(
            &m,
            &tracked(&["a", "b", "c"]),
            &Library::default(),
            &BTreeMap::new(),
        );
        let order: Vec<(String, bool)> = plan
            .fetch
            .iter()
            .map(|wanted| (wanted.id.clone(), wanted.large))
            .collect();
        let expected: Vec<(String, bool)> = [
            ("a", false),
            ("b", false),
            ("c", false),
            ("b", true),
            ("c", true),
            ("a", true),
        ]
        .iter()
        .map(|(id, large)| ((*id).to_string(), *large))
        .collect();
        assert_eq!(order, expected);
    }

    #[test]
    fn the_large_cover_is_fetched_verified_kept_and_collected_like_the_small_one() {
        let (root, config) = fixture("large");
        let (small, large) = (jpeg(100, 1), jpeg(400, 2));
        let (bytes_small, bytes_large) = (small.clone(), large.clone());
        let server = serve(move |path| match path {
            "/api/v1/books/a/home_cover" => (200, bytes_small.clone()),
            "/api/v1/books/a/home_cover?size=large" => (200, bytes_large.clone()),
            _ => (404, vec![]),
        });
        let config = client_for(&config, &server);
        let m = manifest(serde_json::json!([item(
            "a",
            "Alpha",
            cover_info_large("a", &small, &large)
        )]));
        let plan = plan_with(&m, &tracked(&["a"]), &Library::default(), &BTreeMap::new());
        assert_eq!(
            plan.fetch.iter().map(|f| f.large).collect::<Vec<_>>(),
            [false, true]
        );

        refresh(&config, &Client::new(&config), &never, &m, &tracked(&["a"]));

        let library = load(&config);
        let entry = &library.books["a"];
        assert_eq!(entry.cover.as_deref(), Some(sha_of(&small).as_str()));
        assert_eq!(entry.cover_large.as_deref(), Some(sha_of(&large).as_str()));
        // Both are served; a hash nothing references is not.
        assert_eq!(read_cover(&config, &library, &sha_of(&large)), Some(large));
        assert_eq!(read_cover(&config, &library, &sha_of(&small)), Some(small));
        assert_eq!(stats(&config).unwrap().1, 2);

        // Unchanged: nothing to fetch, nothing to delete.
        let again = plan_with(&m, &tracked(&["a"]), &library, &covers_on_disk(&config));
        assert!(again.fetch.is_empty() && again.delete.is_empty());

        // The server stops announcing the large one: it is dropped and collected.
        let m = manifest(serde_json::json!([item(
            "a",
            "Alpha",
            cover_info("a", &jpeg(100, 1))
        )]));
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&["a"]));
        let library = load(&config);
        assert_eq!(library.books["a"].cover_large, None);
        assert_eq!(stats(&config).unwrap().1, 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_library_written_by_0_4_0_still_loads() {
        let (root, config) = fixture("compat");
        fs::create_dir_all(dir(&config)).unwrap();
        fs::write(
            library_file(&config),
            br#"{"version":1,"books":{"a":{"title":"A","cover":null}}}"#,
        )
        .unwrap();
        assert_eq!(load(&config).books["a"].cover_large, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_rejected_large_cover_is_remembered_apart_from_the_small_one() {
        let small = jpeg(10, 1);
        let large = jpeg(20, 2);
        let m = manifest(serde_json::json!([item(
            "a",
            "A",
            cover_info_large("a", &small, &large)
        )]));
        let mut previous = Library::default();
        previous.rejected.insert("a.l".into(), sha_of(&large));
        let plan = plan_with(&m, &tracked(&["a"]), &previous, &BTreeMap::new());
        assert_eq!(plan.fetch.len(), 1);
        assert!(!plan.fetch[0].large);
        assert_eq!(plan.library.rejected.get("a.l"), Some(&sha_of(&large)));
    }

    #[test]
    fn refresh_writes_the_library_and_the_verified_covers() {
        let (root, config) = fixture("refresh");
        let (a, b) = (jpeg(100, 1), jpeg(150, 2));
        let (bytes_a, bytes_b) = (a.clone(), b.clone());
        let server = serve(move |path| match path {
            "/api/v1/books/a/home_cover" => (200, bytes_a.clone()),
            "/api/v1/books/b/home_cover" => (200, bytes_b.clone()),
            _ => (404, vec![]),
        });
        let config = client_for(&config, &server);
        let m = manifest(serde_json::json!([
            item("a", "Alpha", cover_info("a", &a)),
            item("b", "Beta", cover_info("b", &b))
        ]));

        refresh(&config, &Client::new(&config), &never, &m, &tracked(&["a"]));

        let library = load(&config);
        assert_eq!(library.books.len(), 2);
        assert_eq!(
            library.books["a"].cover.as_deref(),
            Some(sha_of(&a).as_str())
        );
        assert_eq!(
            fs::read(covers_dir(&config).join(format!("{}.jpg", sha_of(&a)))).unwrap(),
            a
        );
        assert_eq!(
            fs::read(covers_dir(&config).join(format!("{}.jpg", sha_of(&b)))).unwrap(),
            b
        );
        assert_eq!(read_cover(&config, &library, &sha_of(&a)), Some(a.clone()));
        let (titles, covers, bytes) = stats(&config).unwrap();
        assert_eq!((titles, covers, bytes), (2, 2, (a.len() + b.len()) as u64));

        // A second run with no change writes nothing and fetches nothing.
        let before = fs::metadata(library_file(&config))
            .unwrap()
            .modified()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let hits = server.hits.lock().unwrap().len();
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&["a"]));
        assert_eq!(
            fs::metadata(library_file(&config))
                .unwrap()
                .modified()
                .unwrap(),
            before
        );
        assert_eq!(server.hits.lock().unwrap().len(), hits);
        assert!(!dir(&config).join("library.json.tmp").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn bad_covers_leave_no_file_and_never_an_error() {
        let (root, config) = fixture("bad");
        let good = jpeg(100, 1);
        let wrong_size = jpeg(80, 2);
        let not_jpeg = vec![b'x'; 64];
        let other = jpeg(100, 9);
        let (g, w, n, o) = (
            good.clone(),
            wrong_size.clone(),
            not_jpeg.clone(),
            other.clone(),
        );
        let server = serve(move |path| match path {
            "/api/v1/books/ok/home_cover" => (200, g.clone()),
            "/api/v1/books/size/home_cover" => {
                (200, w.iter().chain([0u8; 5].iter()).copied().collect())
            }
            "/api/v1/books/magic/home_cover" => (200, n.clone()),
            "/api/v1/books/hash/home_cover" => (200, o.clone()), // not the announced bytes
            "/api/v1/books/big/home_cover" => (200, vec![0xff; 300_000]),
            _ => (404, vec![]),
        });
        let config = client_for(&config, &server);
        let announce = |id: &str, bytes: &[u8]| item(id, id, cover_info(id, bytes));
        // "hash" announces the hash of `good2`, the server returns `other`.
        let good2 = jpeg(100, 7);
        let mut hash = announce("hash", &good2);
        hash["home"]["cover"]["size"] = serde_json::json!(other.len());
        let mut big = announce("big", &good);
        big["home"]["cover"]["size"] = serde_json::json!(262_144);
        let m = manifest(serde_json::json!([
            announce("ok", &good),
            announce("size", &wrong_size),
            announce("magic", &not_jpeg),
            hash,
            big,
            announce("gone", &good2),
        ]));

        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));

        let library = load(&config);
        assert_eq!(library.books.len(), 6);
        assert_eq!(
            library.books["ok"].cover.as_deref(),
            Some(sha_of(&good).as_str())
        );
        for id in ["size", "magic", "hash", "big", "gone"] {
            assert_eq!(library.books[id].cover, None, "{id}");
        }
        let names: Vec<String> = fs::read_dir(covers_dir(&config))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![format!("{}.jpg", sha_of(&good))],
            "only the verified cover is stored"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_persistently_bad_cover_is_not_fetched_again_and_does_not_starve_the_rest() {
        let (root, config) = fixture("negative");
        let announced = jpeg(100, 1);
        let served = jpeg(100, 2); // what a re-encoding proxy would hand out
        let good = jpeg(90, 3);
        let (served_bytes, good_bytes) = (served.clone(), good.clone());
        let server = serve(move |path| {
            if path.contains("/good/") {
                (200, good_bytes.clone())
            } else {
                (200, served_bytes.clone())
            }
        });
        let config = client_for(&config, &server);
        let build = |first: &[u8]| {
            let mut items: Vec<serde_json::Value> = (0..45)
                .map(|i| {
                    let id = format!("bad{i:02}");
                    let bytes = if i == 0 { first } else { &announced };
                    item(&id, &id, cover_info(&id, bytes))
                })
                .collect();
            items.push(item("good", "good", cover_info("good", &good)));
            manifest(serde_json::Value::Array(items))
        };
        let m = build(&announced);

        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        assert_eq!(server.hits.lock().unwrap().len(), MAX_FETCHES_PER_PASS);
        assert_eq!(load(&config).rejected.len(), MAX_FETCHES_PER_PASS);
        assert_eq!(load(&config).books["good"].cover, None);

        // Second pass: the 40 known-bad are skipped; the other 5 and the
        // good one (past the old head-of-line) are tried.
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        assert_eq!(server.hits.lock().unwrap().len(), MAX_FETCHES_PER_PASS + 6);
        let library = load(&config);
        assert_eq!(
            library.books["good"].cover.as_deref(),
            Some(sha_of(&good).as_str())
        );
        assert_eq!(library.rejected.len(), 45);
        // Third pass: nothing to ask for at all, and the library is not rewritten.
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        assert_eq!(server.hits.lock().unwrap().len(), MAX_FETCHES_PER_PASS + 6);

        // A different announcement for one of them is tried again.
        let again = build(&jpeg(100, 4));
        refresh(
            &config,
            &Client::new(&config),
            &never,
            &again,
            &tracked(&[]),
        );
        assert_eq!(server.hits.lock().unwrap().len(), MAX_FETCHES_PER_PASS + 7);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_dead_server_costs_three_requests_not_forty() {
        let (root, config) = fixture("dead");
        let server = serve(|_| (500, b"boom".to_vec()));
        let config = client_for(&config, &server);
        let items: Vec<serde_json::Value> = (0..10u8)
            .map(|i| {
                let id = format!("b{i}");
                item(&id, &id, cover_info(&id, &jpeg(50, i)))
            })
            .collect();
        let m = manifest(serde_json::Value::Array(items));
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        assert_eq!(
            server.hits.lock().unwrap().len(),
            MAX_CONSECUTIVE_FAILURES as usize
        );
        // The titles are still cached.
        assert_eq!(load(&config).books.len(), 10);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_fetch_keeps_the_previous_cover() {
        let (root, config) = fixture("keep");
        let old = jpeg(100, 1);
        let new = jpeg(120, 2);
        let old_bytes = old.clone();
        let phase = Arc::new(Mutex::new(0u8));
        let seen = Arc::clone(&phase);
        let new_bytes = new.clone();
        let server = serve(move |_| {
            if *seen.lock().unwrap() == 0 {
                (200, old_bytes.clone())
            } else {
                (200, new_bytes.iter().map(|b| b ^ 1).collect()) // corrupt
            }
        });
        let config = client_for(&config, &server);
        refresh(
            &config,
            &Client::new(&config),
            &never,
            &manifest(serde_json::json!([item("a", "A", cover_info("a", &old))])),
            &tracked(&["a"]),
        );
        assert_eq!(
            load(&config).books["a"].cover.as_deref(),
            Some(sha_of(&old).as_str())
        );

        *phase.lock().unwrap() = 1;
        refresh(
            &config,
            &Client::new(&config),
            &never,
            &manifest(serde_json::json!([item("a", "A", cover_info("a", &new))])),
            &tracked(&["a"]),
        );
        assert_eq!(
            load(&config).books["a"].cover.as_deref(),
            Some(sha_of(&old).as_str())
        );
        assert!(covers_dir(&config)
            .join(format!("{}.jpg", sha_of(&old)))
            .exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn halting_stops_between_covers_and_low_space_skips() {
        let (root, config) = fixture("halt");
        let covers: Vec<Vec<u8>> = (0..4u8).map(|i| jpeg(60, i)).collect();
        let served = covers.clone();
        let server = serve(move |path| {
            let index: usize = path
                .split('/')
                .nth(4)
                .and_then(|s| s.trim_start_matches('b').parse().ok())
                .unwrap_or(99);
            served
                .get(index)
                .map_or((404, vec![]), |bytes| (200, bytes.clone()))
        });
        let config = client_for(&config, &server);
        let m = manifest(serde_json::Value::Array(
            covers
                .iter()
                .enumerate()
                .map(|(i, bytes)| item(&format!("b{i}"), "T", cover_info(&format!("b{i}"), bytes)))
                .collect(),
        ));

        // Halts after the first fetch: the first cover is stored, nothing else is.
        let calls = std::cell::Cell::new(0u32);
        let halted = || {
            calls.set(calls.get() + 1);
            calls.get() > 2 // entry check, first loop check, then stop
        };
        refresh(&config, &Client::new(&config), &halted, &m, &tracked(&[]));
        assert_eq!(server.hits.lock().unwrap().len(), 1);
        let stored = fs::read_dir(covers_dir(&config)).unwrap().count();
        assert_eq!(stored, 1);

        // Halted from the start: nothing is created at all.
        let (root2, config2) = fixture("halt-first");
        refresh(
            &config2,
            &Client::new(&config2),
            &|| true,
            &m,
            &tracked(&[]),
        );
        assert!(!dir(&config2).exists());
        fs::remove_dir_all(&root2).unwrap();

        // No room (MIN_FREE_MB above anything a disk has): nothing is fetched.
        let (root3, mut config3) = fixture("room");
        config3.server_url = server.url.clone();
        config3.min_free_mb = u64::MAX / (1024 * 1024);
        let hits = server.hits.lock().unwrap().len();
        refresh(&config3, &Client::new(&config3), &never, &m, &tracked(&[]));
        assert_eq!(server.hits.lock().unwrap().len(), hits);
        assert_eq!(load(&config3).books.len(), 4);
        fs::remove_dir_all(&root3).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_gc_deletes_only_unreferenced_cover_names() {
        let (root, config) = fixture("gc");
        let keep = jpeg(40, 1);
        let server = serve({
            let keep = keep.clone();
            move |_| (200, keep.clone())
        });
        let config = client_for(&config, &server);
        fs::create_dir_all(covers_dir(&config)).unwrap();
        let covers = covers_dir(&config);
        let stale = covers.join(format!("{}.jpg", "b".repeat(64)));
        let stale_part = covers.join(format!("{}.jpg.part", "c".repeat(64)));
        let foreign = [
            covers.join("notes.txt"),
            covers.join(format!("{}.JPG", "d".repeat(64))),
            covers.join(format!("{}.png", "d".repeat(64))),
            covers.join("short.jpg"),
        ];
        fs::write(&stale, b"x").unwrap();
        fs::write(&stale_part, b"x").unwrap();
        for path in &foreign {
            fs::write(path, b"keep me").unwrap();
        }
        let m = manifest(serde_json::json!([item("a", "A", cover_info("a", &keep))]));
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        assert!(!stale.exists() && !stale_part.exists());
        for path in &foreign {
            assert!(path.exists(), "{} was deleted", path.display());
        }
        assert!(covers.join(format!("{}.jpg", sha_of(&keep))).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nothing_is_created_when_the_base_dir_is_missing_and_a_symlinked_home_is_refused() {
        let (root, mut config) = fixture("nobase");
        config.base_dir = root.join("missing-base");
        let m = manifest(serde_json::json!([item("a", "A", serde_json::json!({}))]));
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        assert!(!root.join("missing-base").exists());

        // home/ is a symlink to somewhere else: nothing is written through it.
        let (root2, config2) = fixture("symlink");
        let elsewhere = root2.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir(&config2)).unwrap();
        refresh(&config2, &Client::new(&config2), &never, &m, &tracked(&[]));
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&root2).unwrap();
    }

    // ---- load / read_cover ----

    #[test]
    fn load_falls_back_to_an_empty_library() {
        let (root, config) = fixture("load");
        assert_eq!(load(&config), Library::default()); // missing
        fs::create_dir_all(dir(&config)).unwrap();
        let file = library_file(&config);

        fs::write(&file, b"{ not json").unwrap();
        assert_eq!(load(&config), Library::default());
        fs::write(&file, br#"{"version": 2, "books": {"a": {"title": "A"}}}"#).unwrap();
        assert_eq!(load(&config), Library::default()); // an unknown version
        fs::write(&file, vec![b' '; 2 * 1024 * 1024 + 1]).unwrap();
        assert_eq!(load(&config), Library::default()); // over the cap
        fs::write(&file, br#"{"version": 1, "books": {"a": {"title": "A"}}}"#).unwrap();
        let library = load(&config);
        assert_eq!(library.books["a"].title, "A");
        assert_eq!(library.books["a"].cover, None);

        // A symlink at the name is not followed.
        fs::remove_file(&file).unwrap();
        let target = root.join("real.json");
        fs::write(
            &target,
            br#"{"version": 1, "books": {"x": {"title": "X"}}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        assert_eq!(load(&config), Library::default());
        fs::remove_dir_all(&root).unwrap();
    }

    // ---- reader profiles ----

    fn manifest_with_readers(
        items: serde_json::Value,
        readers: serde_json::Value,
        default_reader: serde_json::Value,
    ) -> Manifest {
        serde_json::from_value(serde_json::json!({
            "version": 4, "generated_at": 1, "items": items,
            "readers": readers, "default_reader": default_reader
        }))
        .unwrap()
    }

    fn nicola_and_serena() -> serde_json::Value {
        serde_json::json!([
            {"id": "1", "name": "Nicola",
             "stats": {"streak_days": 3, "week_minutes": 95, "finished_year": 4},
             "quote": {"text": "A line worth keeping.", "title": "Stoner"}},
            {"id": "2", "name": "Serena", "stats": null, "quote": null}
        ])
    }

    fn entry_of(title: &str, reader: Option<&str>) -> Entry {
        Entry {
            title: title.into(),
            author: None,
            filename: format!("{title}.azw3"),
            progress_percent: None,
            last_read_at: None,
            cover: None,
            cover_large: None,
            reader: reader.map(str::to_string),
            readers: BTreeMap::new(),
            children: vec![],
            resume: BTreeMap::new(),
        }
    }

    #[test]
    fn the_plan_keeps_the_readers_the_default_and_whose_each_book_is() {
        let m = manifest_with_readers(
            serde_json::json!([
                item("mine", "Mine", serde_json::json!({"reader": "1"})),
                item("hers", "Hers", serde_json::json!({"reader": "2"})),
                item("shared", "Shared", serde_json::json!({"reader": null})),
                item("stranger", "Stranger", serde_json::json!({"reader": "9"})),
                item("old", "Old", serde_json::Value::Null),
            ]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        let mut previous = Library {
            chosen_reader: Some("2".into()),
            ..Library::default()
        };
        previous
            .books
            .insert("kept".into(), entry_of("Kept", Some("2")));
        let library = plan_with(&m, &tracked(&["kept"]), &previous, &BTreeMap::new()).library;

        assert_eq!(library.readers.len(), 2);
        assert_eq!(library.readers[0].name, "Nicola");
        assert_eq!(library.readers[0].week_minutes, Some(95));
        assert_eq!(
            library.readers[0].quote.as_ref().map(|quote| quote.title.as_str()),
            Some("Stoner")
        );
        assert_eq!(library.readers[1].streak_days, None);
        assert_eq!(library.default_reader.as_deref(), Some("1"));
        // The choice made on this Kindle survives a pass.
        assert_eq!(library.chosen_reader.as_deref(), Some("2"));
        let owner = |id: &str| library.books[id].reader.clone();
        assert_eq!(owner("mine").as_deref(), Some("1"));
        assert_eq!(owner("hers").as_deref(), Some("2"));
        assert_eq!(owner("shared"), None);
        // An owner the manifest does not list as a reader is nobody.
        assert_eq!(owner("stranger"), None);
        assert_eq!(owner("old"), None);
        // A book the device still holds keeps its owner with its title.
        assert_eq!(owner("kept").as_deref(), Some("2"));

        // A reader who is gone takes the choice, the default and the books along.
        let one = manifest_with_readers(
            serde_json::json!([item("hers", "Hers", serde_json::json!({"reader": "2"}))]),
            serde_json::json!([{"id": "1", "name": "Nicola"}]),
            serde_json::json!("2"),
        );
        let after = plan_with(&one, &tracked(&["kept"]), &library, &BTreeMap::new()).library;
        assert_eq!(after.readers.len(), 1);
        assert_eq!(after.chosen_reader, None);
        assert_eq!(after.default_reader, None);
        assert_eq!(after.books["hers"].reader, None);
        assert_eq!(after.books["kept"].reader, None);
    }

    /// `library.json` as kindled 0.5.0 declared it, member for member: what
    /// that binary parses after a rollback.
    #[derive(Debug, Deserialize)]
    struct Entry050 {
        title: String,
        #[serde(default)]
        author: Option<String>,
        #[serde(default)]
        filename: String,
        #[serde(default)]
        progress_percent: Option<f64>,
        #[serde(default)]
        last_read_at: Option<i64>,
        #[serde(default)]
        cover: Option<String>,
        #[serde(default)]
        cover_large: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct Library050 {
        version: u32,
        books: BTreeMap<String, Entry050>,
        #[serde(default)]
        rejected: BTreeMap<String, String>,
    }

    /// Nicola and the child Egon.
    fn nicola_and_egon() -> serde_json::Value {
        serde_json::json!([
            {"id": "1", "name": "Nicola", "child": false},
            {"id": "5", "name": "Egon", "child": true}
        ])
    }

    #[test]
    fn the_code_is_named_by_the_digest_the_server_makes_of_it() {
        // The same vector is in the server's specs.
        assert_eq!(
            leave_code_digest("4711"),
            "4fe64abaef31cef05bb2afb5c16aa3c17ea480c96ebddfdbf2f850dcce43e09f"
        );
    }

    #[test]
    fn a_pass_brings_the_children_the_books_that_suit_them_and_the_code() {
        let with_code = |items: serde_json::Value, code: serde_json::Value| -> Manifest {
            serde_json::from_value(serde_json::json!({
                "version": 4, "items": items, "readers": nicola_and_egon(),
                "default_reader": "1", "leave_code": code
            }))
            .unwrap()
        };
        let digest = leave_code_digest("4711");
        let mut previous = Library::default();
        let mut kept = entry_of("Kept", None);
        kept.children = vec!["5".into(), "8".into()];
        previous.books.insert("leaving".into(), kept.clone());
        previous.books.insert("kept".into(), kept);
        let mut m = with_code(
            serde_json::json!([
                item("his", "His", serde_json::json!({"reader": "1", "children": ["5", "9"]})),
                item("not", "Not", serde_json::json!({"reader": "1", "children": []})),
                item("silent", "Silent", serde_json::json!({"reader": "5"})),
                item("old", "Old", serde_json::Value::Null),
            ]),
            serde_json::json!(digest),
        );
        m.removals = serde_json::from_value(serde_json::json!([
            {"id": "leaving", "filename": "Leaving.azw3", "ack_url": "/api/v1/removals/7/ack"}
        ]))
        .unwrap();
        let on_kindle = tracked(&["kept", "leaving"]);
        let library = plan_with(&m, &on_kindle, &previous, &BTreeMap::new()).library;
        assert!(!library.readers[0].child && library.readers[1].child);
        assert_eq!(library.leave_code.as_deref(), Some(digest.as_str()));
        assert_eq!(library.books["his"].children, ["5"]);
        for id in ["not", "silent", "old"] {
            assert!(library.books[id].children.is_empty(), "{id}");
        }
        // A book on its way off the Kindle stays the child's until it is gone.
        assert_eq!(library.books["leaving"].children, ["5"]);
        // One Folio names nowhere any more (deleted, or merged into another)
        // keeps its title and is hidden from the child: no parent could hide it.
        assert_eq!(library.books["kept"].title, "Kept");
        assert!(library.books["kept"].children.is_empty());
        // The page reads all of it back from the file.
        let bytes = serde_json::to_vec_pretty(&library).unwrap();
        assert_eq!(serde_json::from_slice::<Library>(&bytes).unwrap(), library);

        // The website hides the book and takes the code away.
        let m = with_code(
            serde_json::json!([item("his", "His", serde_json::json!({"children": []}))]),
            serde_json::Value::Null,
        );
        let after = plan_with(&m, &tracked(&[]), &library, &BTreeMap::new()).library;
        assert!(after.books["his"].children.is_empty());
        assert_eq!(after.leave_code, None);
    }

    #[test]
    fn a_library_without_readers_is_byte_for_byte_the_file_0_5_0_wrote() {
        // The server names an owner but no readers (the switch is off, or one
        // reader went away between two answers): nothing of it is kept.
        let m = manifest(serde_json::json!([item(
            "a",
            "Alpha",
            serde_json::json!({"progress_percent": 12.5, "reader": "1"})
        )]));
        let previous = Library {
            chosen_reader: Some("1".into()),
            default_reader: Some("1".into()),
            ..Library::default()
        };
        let library = plan_with(&m, &tracked(&[]), &previous, &BTreeMap::new()).library;
        let written = String::from_utf8(serde_json::to_vec_pretty(&library).unwrap()).unwrap();
        let by_0_5_0 = [
            "{",
            "  \"version\": 1,",
            "  \"books\": {",
            "    \"a\": {",
            "      \"title\": \"Alpha\",",
            "      \"author\": \"An Author\",",
            "      \"filename\": \"Alpha.azw3\",",
            "      \"progress_percent\": 12.5,",
            "      \"last_read_at\": null,",
            "      \"cover\": null,",
            "      \"cover_large\": null",
            "    }",
            "  }",
            "}",
        ]
        .join("\n");
        assert_eq!(written, by_0_5_0);
        assert!(!written.contains("child") && !written.contains("leave_code"));
        assert!(!written.contains("reader"));
    }

    #[test]
    fn a_library_with_readers_round_trips_and_0_5_0_still_reads_it() {
        let m = manifest_with_readers(
            serde_json::json!([
                item("a", "Alpha", serde_json::json!({"progress_percent": 12.5, "last_read_at": 7, "reader": "2"})),
                item("b", "Beta", serde_json::json!({"reader": null})),
            ]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        let previous = Library {
            chosen_reader: Some("2".into()),
            rejected: BTreeMap::from([("z".to_string(), "f".repeat(64))]),
            ..Library::default()
        };
        let mut library = plan_with(&m, &tracked(&[]), &previous, &BTreeMap::new()).library;
        library.rejected = previous.rejected.clone();
        let bytes = serde_json::to_vec_pretty(&library).unwrap();
        // What this build wrote, it reads back whole.
        let again: Library = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(again, library);
        assert_eq!(again.books["a"].reader.as_deref(), Some("2"));
        assert_eq!(again.books["b"].reader, None);
        assert_eq!(again.chosen_reader.as_deref(), Some("2"));
        // A shared book has no member at all, a stat that is absent neither.
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert_eq!(text.matches("\"reader\":").count(), 1);
        assert_eq!(text.matches("\"streak_days\":").count(), 1);
        assert_eq!(text.matches("\"quote\":").count(), 1);

        // 0.5.0 ignores the members it does not know and reads the rest.
        let old: Library050 = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old.version, 1);
        assert_eq!(old.rejected.len(), 1);
        assert_eq!(old.books.len(), 2);
        let a = &old.books["a"];
        assert_eq!(
            (a.title.as_str(), a.author.as_deref(), a.filename.as_str()),
            ("Alpha", Some("An Author"), "Alpha.azw3")
        );
        assert_eq!((a.progress_percent, a.last_read_at), (Some(12.5), Some(7)));
        assert_eq!((a.cover.as_ref(), a.cover_large.as_ref()), (None, None));
    }

    // ---- reader positions ----

    /// `library.json` as kindled 0.6.1 declared it, member for member: what
    /// that binary parses after a rollback.
    #[derive(Debug, Deserialize)]
    struct Entry061 {
        title: String,
        #[serde(default)]
        progress_percent: Option<f64>,
        #[serde(default)]
        last_read_at: Option<i64>,
        #[serde(default)]
        reader: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct Library061 {
        version: u32,
        books: BTreeMap<String, Entry061>,
        #[serde(default)]
        readers: Vec<Reader>,
        #[serde(default)]
        default_reader: Option<String>,
        #[serde(default)]
        chosen_reader: Option<String>,
    }

    fn own(percent: Option<f64>, last_read: Option<i64>) -> ReaderProgress {
        ReaderProgress {
            progress_percent: percent,
            last_read_at: last_read,
        }
    }

    #[test]
    fn the_plan_keeps_the_progress_of_each_reader_of_a_book_and_of_nobody_else() {
        let m = manifest_with_readers(
            serde_json::json!([
                item("both", "Both", serde_json::json!({
                    "progress_percent": 40.0, "last_read_at": 100, "reader": "1",
                    "readers": {
                        "1": {"progress_percent": 40.0, "last_read_at": 100},
                        "2": {"progress_percent": 12.5, "last_read_at": null},
                        "9": {"progress_percent": 80.0, "last_read_at": 300}
                    }
                })),
                item("none", "None", serde_json::json!({"reader": "1", "readers": {}})),
                item("odd", "Odd", serde_json::json!({"reader": "1", "readers": [1, 2]})),
            ]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        let mut previous = Library::default();
        let mut kept = entry_of("Kept", Some("2"));
        kept.readers = BTreeMap::from([
            ("1".to_string(), own(Some(5.0), Some(50))),
            ("2".to_string(), own(Some(60.0), Some(70))),
        ]);
        previous.books.insert("kept".into(), kept);
        let library = plan_with(&m, &tracked(&["kept"]), &previous, &BTreeMap::new()).library;

        // Each reader's own, the owner's among them; a reader the manifest
        // does not list is nobody.
        assert_eq!(
            library.books["both"].readers,
            BTreeMap::from([
                ("1".to_string(), own(Some(40.0), Some(100))),
                ("2".to_string(), own(Some(12.5), None)),
            ])
        );
        // The book's one value is still the owner's.
        assert_eq!(library.books["both"].progress_percent, Some(40.0));
        assert_eq!(library.books["both"].reader.as_deref(), Some("1"));
        assert!(library.books["none"].readers.is_empty());
        // A shape this build cannot read costs the book nothing else.
        assert!(library.books["odd"].readers.is_empty());
        assert_eq!(library.books["odd"].reader.as_deref(), Some("1"));
        // A book the device still holds keeps what was known of each reader.
        assert_eq!(library.books["kept"].readers.len(), 2);

        // A reader who is gone takes their progress along, also in a book
        // that is no longer announced; the server stops saying it and it is
        // gone from the book.
        let one = manifest_with_readers(
            serde_json::json!([item("both", "Both", serde_json::json!({"reader": "1"}))]),
            serde_json::json!([{"id": "1", "name": "Nicola"}]),
            serde_json::json!("1"),
        );
        let after = plan_with(&one, &tracked(&["kept"]), &library, &BTreeMap::new()).library;
        assert!(after.books["both"].readers.is_empty());
        assert_eq!(
            after.books["kept"].readers,
            BTreeMap::from([("1".to_string(), own(Some(5.0), Some(50)))])
        );
    }

    #[test]
    fn a_library_without_reader_progress_is_byte_for_byte_the_file_0_6_1_wrote() {
        // Readers and owners, and a server that says nothing of each reader's
        // own progress (an older one), or names only readers this Kindle does
        // not have.
        let items = |readers: serde_json::Value| {
            serde_json::json!([
                item("a", "Alpha", serde_json::json!({
                    "progress_percent": 12.5, "last_read_at": 7, "reader": "2", "readers": readers
                })),
                item("b", "Beta", serde_json::json!({"reader": null})),
            ])
        };
        let previous = Library {
            chosen_reader: Some("2".into()),
            ..Library::default()
        };
        let by_0_6_1 = [
            "{",
            "  \"version\": 1,",
            "  \"books\": {",
            "    \"a\": {",
            "      \"title\": \"Alpha\",",
            "      \"author\": \"An Author\",",
            "      \"filename\": \"Alpha.azw3\",",
            "      \"progress_percent\": 12.5,",
            "      \"last_read_at\": 7,",
            "      \"cover\": null,",
            "      \"cover_large\": null,",
            "      \"reader\": \"2\"",
            "    },",
            "    \"b\": {",
            "      \"title\": \"Beta\",",
            "      \"author\": \"An Author\",",
            "      \"filename\": \"Beta.azw3\",",
            "      \"progress_percent\": null,",
            "      \"last_read_at\": null,",
            "      \"cover\": null,",
            "      \"cover_large\": null",
            "    }",
            "  },",
            "  \"readers\": [",
            "    {",
            "      \"id\": \"1\",",
            "      \"name\": \"Nicola\"",
            "    },",
            "    {",
            "      \"id\": \"2\",",
            "      \"name\": \"Serena\"",
            "    }",
            "  ],",
            "  \"default_reader\": \"1\",",
            "  \"chosen_reader\": \"2\"",
            "}",
        ]
        .join("\n");
        for readers in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({"9": {"progress_percent": 80.0, "last_read_at": 300}}),
            serde_json::json!("2"),
        ] {
            let m = manifest_with_readers(
                items(readers.clone()),
                serde_json::json!([{"id": "1", "name": "Nicola"}, {"id": "2", "name": "Serena"}]),
                serde_json::json!("1"),
            );
            let library = plan_with(&m, &tracked(&[]), &previous, &BTreeMap::new()).library;
            let written = String::from_utf8(serde_json::to_vec_pretty(&library).unwrap()).unwrap();
            assert_eq!(written, by_0_6_1, "{readers}");
        }

        // With POSITIONS=0 a pass writes that file whatever the server says
        // of each reader, also over a library that held their progress.
        let (root, mut config) = fixture("progress-off");
        assert!(!config.positions);
        let m = manifest_with_readers(
            items(serde_json::json!({
                "1": {"progress_percent": 80.0, "last_read_at": 300},
                "2": {"progress_percent": 12.5, "last_read_at": 7}
            })),
            serde_json::json!([{"id": "1", "name": "Nicola"}, {"id": "2", "name": "Serena"}]),
            serde_json::json!("1"),
        );
        let mut held = plan_with(&m, &tracked(&[]), &previous, &BTreeMap::new()).library;
        held.chosen_reader = Some("2".into());
        assert_eq!(held.books["a"].readers.len(), 2);
        fs::create_dir_all(dir(&config)).unwrap();
        fs::write(library_file(&config), serde_json::to_vec_pretty(&held).unwrap()).unwrap();
        let library = plan(&config, &m, &tracked(&[])).library;
        let written = String::from_utf8(serde_json::to_vec_pretty(&library).unwrap()).unwrap();
        assert_eq!(written, by_0_6_1);

        // Switched on, the same pass keeps them.
        config.positions = true;
        assert_eq!(plan(&config, &m, &tracked(&[])).library.books["a"].readers.len(), 2);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_library_with_reader_progress_round_trips_and_0_6_1_still_reads_it() {
        let m = manifest_with_readers(
            serde_json::json!([
                item("a", "Alpha", serde_json::json!({
                    "progress_percent": 12.5, "last_read_at": 7, "reader": "2",
                    "readers": {
                        "1": {"progress_percent": 80.0, "last_read_at": 300},
                        "2": {"progress_percent": 12.5, "last_read_at": null}
                    }
                })),
                item("b", "Beta", serde_json::json!({"reader": null})),
            ]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        let previous = Library {
            chosen_reader: Some("2".into()),
            ..Library::default()
        };
        let library = plan_with(&m, &tracked(&[]), &previous, &BTreeMap::new()).library;
        assert_eq!(library.version, 1);
        let bytes = serde_json::to_vec_pretty(&library).unwrap();
        // What this build wrote, it reads back whole.
        let again: Library = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(again, library);
        assert_eq!(again.books["a"].readers["1"], own(Some(80.0), Some(300)));
        assert_eq!(again.books["a"].readers["2"], own(Some(12.5), None));
        // A book nobody has a position of their own in has no member at all,
        // and a value that is absent neither.
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert_eq!(text.matches("\"readers\":").count(), 2, "{text}");
        assert_eq!(text.matches("\"last_read_at\": 300").count(), 1);
        assert_eq!(text.matches("\"last_read_at\":").count(), 3, "{text}");

        // 0.6.1 ignores the member it does not know and reads the rest: the
        // readers, the choice, whose each book is and the book's one value.
        let old: Library061 = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old.version, 1);
        assert_eq!(
            old.readers.iter().map(|reader| reader.name.as_str()).collect::<Vec<_>>(),
            ["Nicola", "Serena"]
        );
        assert_eq!(old.default_reader.as_deref(), Some("1"));
        assert_eq!(old.chosen_reader.as_deref(), Some("2"));
        let a = &old.books["a"];
        assert_eq!(a.title, "Alpha");
        assert_eq!(a.reader.as_deref(), Some("2"));
        assert_eq!((a.progress_percent, a.last_read_at), (Some(12.5), Some(7)));
        assert_eq!(old.books["b"].reader, None);
    }

    #[test]
    fn refresh_writes_the_progress_of_each_reader_and_the_page_reads_it_back() {
        let (root, mut config) = fixture("positions");
        config.positions = true;
        let m = manifest_with_readers(
            serde_json::json!([item("a", "Alpha", serde_json::json!({
                "reader": "1",
                "readers": {"2": {"progress_percent": 33.3, "last_read_at": 1_766_188_800i64}}
            }))]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        let library = load(&config);
        assert_eq!(
            library.books["a"].readers,
            BTreeMap::from([("2".to_string(), own(Some(33.3), Some(1_766_188_800)))])
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_websites_pages_are_kept_only_while_they_can_be_compared_with_the_kindles() {
        let (root, mut config) = fixture("resume");
        (config.home, config.lipc, config.positions, config.resume) = (true, true, true, true);
        let offer = serde_json::json!({
            "position": 34_000, "length": 100_000, "percent": 34.0, "at": 1_798_000_000,
            "exact": true, "sha256": "a".repeat(64)
        });
        let mut announced = item("a", "Alpha", serde_json::json!({"reader": "1"}));
        announced["resume"] = serde_json::json!({ "2": offer, "9": offer });
        let mut m = manifest_with_readers(
            serde_json::json!([announced]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        m.generated_at = Some(1_798_000_100);
        m.received_at = Some(1_798_000_100 + 120);
        let library = plan(&config, &m, &tracked(&[])).library;
        assert!(library.resume);
        let kept: Vec<&String> = library.books["a"].resume.keys().collect();
        assert_eq!(kept, ["2"], "only the readers of this Kindle");
        // The file brings it back: that is what a Kindle without a network
        // opens the book by.
        let bytes = serde_json::to_vec_pretty(&library).unwrap();
        assert_eq!(serde_json::from_slice::<Library>(&bytes).unwrap(), library);

        // The clocks too far apart, or never compared; reader positions not
        // in force; the switch off: nothing of it is in the file.
        let without = |config: &Config, m: &Manifest| {
            let library = plan(config, m, &tracked(&[])).library;
            let text = String::from_utf8(serde_json::to_vec_pretty(&library).unwrap()).unwrap();
            assert!(!text.contains("resume"), "{text}");
        };
        m.received_at = Some(1_798_000_100 + 121);
        without(&config, &m);
        m.received_at = None;
        without(&config, &m);
        m.received_at = m.generated_at;
        for off in 0..2 {
            let mut one_off = config.clone();
            if off == 0 {
                one_off.positions = false;
            } else {
                one_off.resume = false;
            }
            without(&one_off, &m);
        }
        // A book the server no longer lists has no page on the website.
        let gone = manifest_with_readers(
            serde_json::json!([]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        let after = plan_with(&gone, &tracked(&["a"]), &library, &BTreeMap::new()).library;
        assert!(after.books["a"].resume.is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_active_reader_is_the_choice_then_the_stored_one_the_default_the_first() {
        let m = manifest_with_readers(
            serde_json::json!([]),
            serde_json::json!([
                {"id": "1", "name": "Nicola"},
                {"id": "2", "name": "Serena"},
                {"id": "3", "name": "Marta"}
            ]),
            serde_json::json!("2"),
        );
        let mut library =
            plan_with(&m, &tracked(&[]), &Library::default(), &BTreeMap::new()).library;
        let active = |library: &Library, chosen: Option<&str>| {
            library.active_reader(chosen).map(|reader| reader.id.clone())
        };
        // Nobody has chosen: the server's default.
        assert_eq!(active(&library, None).as_deref(), Some("2"));
        // The stored choice wins over the default, the choice in RAM over both.
        library.chosen_reader = Some("3".into());
        assert_eq!(active(&library, None).as_deref(), Some("3"));
        assert_eq!(active(&library, Some("1")).as_deref(), Some("1"));
        // Whoever is not a reader any more is passed over.
        assert_eq!(active(&library, Some("9")).as_deref(), Some("3"));
        library.chosen_reader = Some("9".into());
        assert_eq!(active(&library, None).as_deref(), Some("2"));
        library.default_reader = None;
        assert_eq!(active(&library, None).as_deref(), Some("1"));
        // No readers: nobody, whatever was chosen.
        assert_eq!(active(&Library::default(), Some("1")), None);
    }

    #[test]
    fn refresh_stores_the_reader_chosen_on_the_kindle_and_a_restart_reads_it_back() {
        // The choice is one process-wide slot, shared with the tests of home.rs.
        let _serial = crate::signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        forget_chosen_reader();
        let (root, config) = fixture("readers");
        let m = manifest_with_readers(
            serde_json::json!([item("a", "Alpha", serde_json::json!({"reader": "2"}))]),
            nicola_and_serena(),
            serde_json::json!("1"),
        );
        let pass = || refresh(&config, &Client::new(&config), &never, &m, &tracked(&[]));
        pass();
        // Nobody has chosen: nothing is stored, and Home is the default reader's.
        let library = load(&config);
        assert_eq!(library.chosen_reader, None);
        assert_eq!(library.active_reader(None).map(|r| r.id.as_str()), Some("1"));
        assert_eq!(library.books["a"].reader.as_deref(), Some("2"));

        // Chosen on the People screen: in memory at once, in the file only
        // after the next pass (the HTTP thread writes nothing).
        choose_reader("2");
        assert_eq!(load(&config).chosen_reader, None);
        assert_eq!(
            library
                .active_reader(chosen_reader().as_deref())
                .map(|r| r.id.as_str()),
            Some("2")
        );
        pass();
        assert_eq!(load(&config).chosen_reader.as_deref(), Some("2"));

        // A daemon start has no choice of its own: the stored one answers,
        // and a pass without one (also `kindled sync`) leaves it alone.
        forget_chosen_reader();
        assert_eq!(
            load(&config).active_reader(None).map(|r| r.id.clone()),
            Some("2".to_string())
        );
        pass();
        assert_eq!(load(&config).chosen_reader.as_deref(), Some("2"));

        // A choice that names no reader is never stored.
        choose_reader("9");
        pass();
        assert_eq!(load(&config).chosen_reader.as_deref(), Some("2"));
        forget_chosen_reader();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_choice_made_without_a_network_survives_a_restart_and_changes_nothing_else() {
        let (root, config) = fixture("store-choice");
        // No library yet: nothing is made up.
        store_choice(&config, "2");
        assert!(!library_file(&config).exists());

        let mut library = Library {
            readers: serde_json::from_value(serde_json::json!([
                { "id": "1", "name": "Elmer" },
                { "id": "2", "name": "Serena" },
            ]))
            .unwrap(),
            ..Library::default()
        };
        library.books.insert("b".into(), entry_of("Il faro", Some("1")));
        fs::create_dir_all(dir(&config)).unwrap();
        write_library_if_changed(&config, &library).unwrap();
        store_choice(&config, "2");
        library.chosen_reader = Some("2".into());
        assert_eq!(load(&config), library);
        // Nobody Folio knows: the stored one stays.
        store_choice(&config, "9");
        assert_eq!(load(&config), library);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_cover_is_served_only_when_referenced_regular_and_small() {
        let (root, config) = fixture("serve");
        fs::create_dir_all(covers_dir(&config)).unwrap();
        let (listed, unlisted, linked, big) = (
            "a".repeat(64),
            "b".repeat(64),
            "c".repeat(64),
            "d".repeat(64),
        );
        let mut library = Library::default();
        for sha in [&listed, &linked, &big] {
            library.books.insert(
                sha.clone(),
                Entry {
                    title: "T".into(),
                    author: None,
                    filename: String::new(),
                    progress_percent: None,
                    last_read_at: None,
                    cover: Some(sha.clone()),
                    cover_large: None,
                    reader: None,
                    readers: BTreeMap::new(),
                    children: vec![],
                    resume: BTreeMap::new(),
                },
            );
        }
        let cover = |sha: &str| covers_dir(&config).join(format!("{sha}.jpg"));
        fs::write(cover(&listed), jpeg(10, 1)).unwrap();
        fs::write(cover(&unlisted), jpeg(10, 2)).unwrap();
        fs::write(root.join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), cover(&linked)).unwrap();
        fs::write(cover(&big), vec![0xff; 262_145]).unwrap();

        assert_eq!(read_cover(&config, &library, &listed), Some(jpeg(10, 1)));
        assert_eq!(read_cover(&config, &library, &unlisted), None); // on disk, not referenced
        assert_eq!(read_cover(&config, &library, &linked), None); // symlink
        assert_eq!(read_cover(&config, &library, &big), None); // over the cap
        assert_eq!(read_cover(&config, &library, &"e".repeat(64)), None); // referenced nowhere, absent
        for bad in [
            "",
            "../../etc/passwd",
            &listed.to_uppercase(),
            &listed[..63],
        ] {
            assert_eq!(read_cover(&config, &library, bad), None, "{bad}");
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
