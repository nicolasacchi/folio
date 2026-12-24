//! A book opens where its reader left it on the website (`RESUME=1`, with
//! reader positions in force).
//!
//! Folio says at which byte of the book's text that page begins, for the very
//! file this Kindle holds (`api::ResumeOffer`). It says so with every pass,
//! which is the copy for a Kindle without a network (home_cache.rs), and once
//! more when a book is tapped ([`Folio::ask`]): somebody who puts the phone
//! down and picks up the Kindle is there before the next pass.
//!
//! The rule is that a book opens at the page its button shows. [`decide`]
//! compares the reader's own page on this Kindle ([`own`]) with the website's.
//! The later of the two wins. When that is the website's, and it is further
//! on, certain, and what the button said, the book opens there; in every
//! other case the reader is asked. Whatever cannot be read, compared or
//! understood leaves the file as it is, and the book opens as without this.
//!
//! What is written is the page in the reader's own position file (krds.rs)
//! and nothing else of the sidecar: highlights and notes are in another file,
//! which is never opened. [`write`] and [`undo`] run under the conditions of a
//! swap (`positions::edit_live`), in this order: a copy of the file as it was,
//! the way back, the new file whole beside the old one (`sdr::PART_FILE`), and
//! last one rename.
//! A cut before the rename leaves the old page.
//!
//! ```text
//! <base>/positions/<book id>/<reader id>.before/  the position file before
//!                                                 the last change (for a
//!                                                 repair by hand)
//! <base>/positions/<book id>/resume.json          the way back, by reader
//! ```
//!
//! The new file is dated when the page was read on the website, not now. That
//! keeps the same offer from being applied twice, and keeps reading that did
//! not happen here out of the reading history.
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
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::api::{Client, ResumeOffer};
use crate::config::Config;
use crate::krds::{self, Pages};
use crate::lock::{self, SdrLock};
use crate::positions::{self, Live, Refusal, SwapOptions};
use crate::state::BookState;
use crate::{sdr, state};

/// Two places this many bytes of text apart are the same page.
const SAME_PAGE: u64 = 1500;
/// A sidecar this much older than the website's page is not older: the two
/// moments come from two clocks.
const CLOCK_SLACK_SECS: i64 = 2;
/// Above this percent a book counts as finished (`Book::
/// READING_FINISHED_THRESHOLD` on the website): somebody who looked at the end
/// may not want to go on there.
const SURE_UP_TO: f64 = 96.0;
/// How long a tap waits for Folio.
const ASK_WAIT: Duration = Duration::from_secs(2);
/// How long the request itself may go on after that; a late answer is there
/// for the next page.
const REQUEST_SECS: u64 = 10;
/// What Folio said is not asked for again within this time, and a Folio that
/// did not answer is not waited for again.
const FRESH_SECS: i64 = 60;
/// How long the way back is offered.
const UNDO_SECS: i64 = 24 * 60 * 60;
/// `<base>/positions/<book id>/resume.json`.
const RECORD_FILE: &str = "resume.json";
const RECORD_VERSION: u32 = 1;
const MAX_RECORD_BYTES: u64 = 64 * 1024;

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

/// Was `when` within the last minute?
fn fresh(when: i64) -> bool {
    (0..FRESH_SECS).contains(&unix_now().saturating_sub(when))
}

fn other(message: &str) -> io::Error {
    io::Error::other(message.to_string())
}

/// How far `position` is in a text of `length` bytes, in percent.
pub fn percent(position: u64, length: u64) -> f64 {
    if length == 0 {
        return 0.0;
    }
    (position as f64 / length as f64 * 100.0).min(100.0)
}

// ---- the decision ------------------------------------------------------------------

/// A reader's own page in a book on this Kindle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Own {
    /// They have no sidecar: the book would open at its beginning.
    Nothing,
    /// The byte of the text, and when their sidecar was last written.
    Left { position: u64, at: i64 },
    /// There is a sidecar, but no page can be read from it, or whose it is
    /// cannot be told right now. It is left alone.
    Unclear,
}

/// Where a book is to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Where the Kindle has it; nothing is written.
    Kindle,
    /// At the website's page.
    Website,
    /// The reader says.
    Ask,
}

/// Is `offer` about the file with this hash?
pub fn fits(offer: &ResumeOffer, sha256: &str) -> bool {
    offer.sha256.eq_ignore_ascii_case(sha256) && offer.position < offer.length
}

/// Where the book opens. `said`: the moment of the website's page the button
/// showed, when it showed one.
pub fn decide(own: Own, offer: &ResumeOffer, said: Option<i64>) -> Verdict {
    let certain = offer.exact && offer.percent <= SURE_UP_TO;
    match own {
        Own::Unclear => Verdict::Kindle,
        Own::Nothing if certain => Verdict::Website,
        Own::Nothing => Verdict::Ask,
        Own::Left { position, at }
            if position.abs_diff(offer.position) <= SAME_PAGE
                || at >= offer.at.saturating_sub(CLOCK_SLACK_SECS) =>
        {
            Verdict::Kindle
        }
        Own::Left { position, .. }
            if certain && offer.position > position && said == Some(offer.at) =>
        {
            Verdict::Website
        }
        Own::Left { .. } => Verdict::Ask,
    }
}

/// The page `reader` left the book on on this Kindle, read from their own
/// sidecar: the one beside the book when they hold it, else the one put
/// aside for them. `owner` is the book's owner as the cache knows it.
pub fn own(
    config: &Config,
    book_id: &str,
    book_path: &Path,
    reader: &str,
    owner: Option<&str>,
) -> Own {
    match positions::own_sidecar(config, book_id, book_path, reader, owner) {
        Ok(Some((dir, stem))) => own_in(&dir, &stem),
        Ok(None) => Own::Nothing,
        Err(_) => Own::Unclear,
    }
}

fn own_in(dir: &Path, stem: &str) -> Own {
    let position = read_file(&position_file(dir, stem))
        .ok()
        .and_then(|bytes| krds::position(&bytes));
    let at = sdr::latest_mtime(dir).and_then(|at| i64::try_from(at).ok());
    match (position, at) {
        (Some(position), Some(at)) => Own::Left { position, at },
        _ => Own::Unclear,
    }
}

fn position_file(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.azw3f"))
}

/// The position file's bytes: a plain file of a plausible size.
fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(other("the position file is not a plain file"));
    }
    let limit = u64::try_from(krds::MAX_BYTES).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() > krds::MAX_BYTES {
        return Err(other("the position file is too large"));
    }
    Ok(bytes)
}

// ---- asking Folio ------------------------------------------------------------------

#[derive(Default)]
struct Memory {
    /// What Folio answered, and when it was asked, by book and reader.
    answers: BTreeMap<(String, String), (i64, Option<ResumeOffer>)>,
    /// When it last did not answer.
    silent: Option<i64>,
    /// Offers whose page could not be written, by book, reader and moment.
    refused: BTreeSet<(String, String, i64)>,
}

/// What the website last said about the books, beyond the cache of the last
/// pass. In memory only.
pub struct Folio {
    memory: Arc<Mutex<Memory>>,
    /// A request is on its way.
    busy: Arc<AtomicBool>,
    /// How long [`Folio::ask`] waits.
    pub wait: Duration,
}

impl Default for Folio {
    fn default() -> Folio {
        Folio {
            memory: Arc::default(),
            busy: Arc::default(),
            wait: ASK_WAIT,
        }
    }
}

impl Folio {
    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks Folio where `reader` is in the book, unless it said so, or did not
    /// answer, within the last minute. A pass does not save the request: its
    /// manifest leaves out a page Folio has not found in the Kindle's file
    /// yet, which it does for this question. Waits [`Folio::wait`] at most, in
    /// which the request runs on a thread of its own, one at a time. Without
    /// an answer everything stays as the last pass left it. False when nobody
    /// was asked, and so no time went by.
    pub fn ask(&self, config: &Config, book_id: &str, reader: &str) -> bool {
        let now = unix_now();
        let key = (book_id.to_string(), reader.to_string());
        {
            let memory = self.memory();
            let answered = memory.answers.get(&key).is_some_and(|(when, _)| fresh(*when));
            if answered || memory.silent.is_some_and(fresh) {
                return false;
            }
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            return false;
        }
        let (memory, busy, config) = (Arc::clone(&self.memory), Arc::clone(&self.busy), config.clone());
        let (tell, told) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("resume".into())
            .stack_size(1024 * 1024)
            .spawn(move || {
                let answer = Client::new(&config).resume(&key.0, &key.1, REQUEST_SECS);
                {
                    let mut memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                    match answer {
                        Ok(offer) => {
                            memory.answers.insert(key, (now, offer));
                            memory.silent = None;
                        }
                        Err(error) => {
                            logln!("resume: Folio did not say where the book was left ({error})");
                            memory.silent = Some(now);
                        }
                    }
                }
                busy.store(false, Ordering::SeqCst);
                let _ = tell.send(());
            });
        if spawned.is_err() {
            self.busy.store(false, Ordering::SeqCst);
        } else if told.recv_timeout(self.wait) == Err(mpsc::RecvTimeoutError::Timeout) {
            self.memory().silent = Some(now);
        }
        true
    }

    /// The website's page of a book, as far as it is known: Folio's own answer
    /// when it is younger than the last good pass (`pass`: when that began, in
    /// unix seconds), else what the cache has. An answer of the last minute
    /// is not forgotten for a pass, which may not know the page yet: the later
    /// page of the two counts. `None` as well for an offer that could not be
    /// written.
    pub fn offer(
        &self,
        book_id: &str,
        reader: &str,
        cached: Option<&ResumeOffer>,
        pass: i64,
    ) -> Option<ResumeOffer> {
        let memory = self.memory();
        let key = (book_id.to_string(), reader.to_string());
        let offer = match memory.answers.get(&key) {
            Some((when, answer)) if *when >= pass => answer.clone(),
            Some((when, answer)) if fresh(*when) => {
                answer.iter().chain(cached).max_by_key(|offer| offer.at).cloned()
            }
            _ => cached.cloned(),
        }?;
        let (book_id, reader) = key;
        (!memory.refused.contains(&(book_id, reader, offer.at))).then_some(offer)
    }

    /// The page of `offer` could not be written: the next tap opens the book
    /// without it.
    pub fn refuse(&self, book_id: &str, reader: &str, offer: &ResumeOffer) {
        self.memory()
            .refused
            .insert((book_id.to_string(), reader.to_string(), offer.at));
    }
}

// ---- the way back ------------------------------------------------------------------

/// The website's page a book was opened at.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WebPage {
    pub position: u64,
    pub percent: f64,
}

/// The page the Kindle had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindlePage {
    pub position: u64,
    /// The furthest page read, which is a number of its own.
    pub furthest: Option<u64>,
}

/// One change of a reader's page, as long as it can be taken back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Undo {
    /// The file both pages are in: in another one they mean nothing.
    pub sha256: String,
    /// When the reader was on the website's page.
    pub at: i64,
    /// The bytes of the book's text, to say how far the two pages are.
    pub length: u64,
    pub web: WebPage,
    /// `None`: they had not opened the book on this Kindle.
    pub kindle: Option<KindlePage>,
    /// When the change was made.
    pub applied: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Record {
    version: u32,
    #[serde(default)]
    undo: BTreeMap<String, Undo>,
}

/// The record in `kept`, a book's directory under `positions`. One that is not
/// there or cannot be read is an empty one: it only holds offers to go back.
fn record_in(kept: &Path) -> Record {
    let path = kept.join(RECORD_FILE);
    let read = || {
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
            return None;
        }
        serde_json::from_slice::<Record>(&fs::read(&path).ok()?).ok()
    };
    read()
        .filter(|record| record.version == RECORD_VERSION)
        .unwrap_or(Record {
            version: RECORD_VERSION,
            undo: BTreeMap::new(),
        })
}

fn store_record(kept: &Path, record: &Record) -> io::Result<()> {
    let bytes = serde_json::to_vec(record)?;
    replace_file(&kept.join(RECORD_FILE), &kept.join("resume.json.tmp"), &bytes, None)
}

/// Did the change happen? The record is on disk before the page is, and a cut
/// between the two leaves the reader's own sidecar older than the website's
/// page, which is what a written one is dated.
fn happened(undo: &Undo, own: Own) -> bool {
    matches!(own, Own::Left { at, .. } if at >= undo.at.saturating_sub(CLOCK_SLACK_SECS))
}

/// The change of `reader`'s page in this book that can be taken back now: it
/// was made within the last day, in the file `book` has. `owner` is the book's
/// owner as the cache knows it.
pub fn undoable(
    config: &Config,
    book_id: &str,
    book: &BookState,
    reader: &str,
    owner: Option<&str>,
) -> Option<Undo> {
    let undo = record_in(&positions::book_dir(config, book_id)?).undo.remove(reader)?;
    let there = unix_now().saturating_sub(undo.applied) < UNDO_SECS
        && undo.sha256.eq_ignore_ascii_case(&book.sha256)
        && happened(&undo, own(config, book_id, &book.path, reader, owner));
    there.then_some(undo)
}

/// Drops the record of a change that never happened, before the reader goes
/// on in the book: their sidecar is later than the website's page after that,
/// and would look like one that was changed.
pub fn forget_unmade(
    config: &Config,
    options: &SwapOptions,
    halted: &dyn Fn() -> bool,
    book_id: &str,
    book: &BookState,
    reader: &str,
    owner: Option<&str>,
) {
    let undo = positions::book_dir(config, book_id)
        .and_then(|kept| record_in(&kept).undo.remove(reader));
    let Some(undo) = undo else {
        return;
    };
    let own = own(config, book_id, &book.path, reader, owner);
    if own != Own::Unclear && !happened(&undo, own) {
        keep(config, options, halted, book_id, reader);
    }
}

// ---- writing -----------------------------------------------------------------------

/// Writes `bytes` to `part`, dates it, and renames it onto `target`, which is
/// in the same directory.
fn replace_file(target: &Path, part: &Path, bytes: &[u8], date: Option<SystemTime>) -> io::Result<()> {
    write_file(part, bytes, date)
        .and_then(|()| state::rename_beside(part, target))
        .inspect_err(|_| {
            let _ = fs::remove_file(part);
        })
}

fn write_file(path: &Path, bytes: &[u8], date: Option<SystemTime>) -> io::Result<()> {
    let mut file = state::create_nofollow(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    match date {
        // After the bytes are on disk, so that no later flush of them moves
        // the date again.
        Some(date) => state::set_file_time(&file, date),
        None => Ok(()),
    }
}

/// Puts the live position file at the website's page for `reader`, who holds
/// the book. `seen` is the page the decision was made on: a sidecar that says
/// something else by now is left alone. `Failed` means that the file is as it
/// was; the log says why.
#[allow(clippy::too_many_arguments)]
pub fn write(
    config: &Config,
    options: &SwapOptions,
    halted: &dyn Fn() -> bool,
    book_id: &str,
    book_path: &Path,
    reader: &str,
    offer: &ResumeOffer,
    seen: Own,
) -> Result<(), Refusal> {
    let edit = |live: &Live| apply(live, reader, offer, seen);
    positions::edit_live(config, options, halted, book_id, book_path, reader, &edit)
}

fn apply(live: &Live, reader: &str, offer: &ResumeOffer, seen: Own) -> io::Result<()> {
    let now = if positions::sidecar_there(&live.dir)? {
        own_in(&live.dir, &live.stem)
    } else {
        Own::Nothing
    };
    if now != seen {
        return Err(other("the sidecar changed since the page was chosen"));
    }
    let date = u64::try_from(offer.at)
        .ok()
        .and_then(|at| UNIX_EPOCH.checked_add(Duration::from_secs(at)))
        .ok_or_else(|| other("the website's date is out of range"))?;
    let (kindle, bytes) = match seen {
        Own::Unclear => return Err(other("the position file is in no known form")),
        Own::Nothing => (None, krds::first(offer.position, offer.at)),
        Own::Left { position, .. } => {
            let file = position_file(&live.dir, &live.stem);
            let before = read_file(&file)?;
            let after = krds::with_position(&before, offer.position, offer.at)
                .ok_or_else(|| other("the position file is in no known form"))?;
            let copies = live.kept.join(format!("{reader}.before"));
            positions::real_dir_or_create(&copies)?;
            replace_file(
                &position_file(&copies, &live.stem),
                &copies.join("copy.tmp"),
                &before,
                fs::metadata(&file)?.modified().ok(),
            )?;
            let furthest = krds::pages(&before).and_then(|pages| pages.furthest);
            (Some(KindlePage { position, furthest }), after)
        }
    };
    let earlier = record_in(&live.kept);
    let mut record = earlier.clone();
    let applied = unix_now();
    record
        .undo
        .retain(|_, undo| applied.saturating_sub(undo.applied) < UNDO_SECS);
    record.undo.insert(
        reader.to_string(),
        Undo {
            sha256: offer.sha256.clone(),
            at: offer.at,
            length: offer.length,
            web: WebPage {
                position: offer.position,
                percent: offer.percent,
            },
            kindle,
            applied,
        },
    );
    store_record(&live.kept, &record)?;
    place(live, &bytes, date).inspect_err(|_| {
        // Nothing was changed, so there is nothing to go back from.
        let _ = store_record(&live.kept, &earlier);
    })
}

/// The last step of [`apply`]: the position file, complete and dated, takes
/// its place by one rename. For a reader without a sidecar its directory is
/// made first, unless the indexer has; empty it still counts as none.
fn place(live: &Live, bytes: &[u8], date: SystemTime) -> io::Result<()> {
    positions::real_dir_or_create(&live.dir)?;
    let part = live.dir.join(sdr::PART_FILE);
    replace_file(&position_file(&live.dir, &live.stem), &part, bytes, Some(date))
}

/// Puts the pages the Kindle had into the live position file as it is now, so
/// highlights, notes and everything else since the change stay. A reader who
/// had not opened the book here is back at its beginning. The file is dated
/// now: this is the reader's choice of this moment, and later than the
/// website's page. A book that is another file by now is left alone.
pub fn undo(
    config: &Config,
    options: &SwapOptions,
    halted: &dyn Fn() -> bool,
    book_id: &str,
    book: &BookState,
    reader: &str,
) -> Result<(), Refusal> {
    let edit = |live: &Live| -> io::Result<()> {
        let undo = record_in(&live.kept)
            .undo
            .remove(reader)
            .filter(|undo| undo.sha256.eq_ignore_ascii_case(&book.sha256))
            .ok_or_else(|| other("there is no page to go back to"))?;
        let pages = undo.kindle.map_or(Pages { last: 0, furthest: None }, |kindle| Pages {
            last: kindle.position,
            furthest: kindle.furthest,
        });
        let file = position_file(&live.dir, &live.stem);
        let after = krds::with_pages(&read_file(&file)?, pages, unix_now())
            .ok_or_else(|| other("the position file is in no known form"))?;
        replace_file(&file, &live.dir.join(sdr::PART_FILE), &after, None)?;
        forget(&live.kept, reader);
        Ok(())
    };
    positions::edit_live(config, options, halted, book_id, &book.path, reader, &edit)
}

/// The reader stays at the website's page: the way back is no longer offered.
/// Nothing else changes, so what goes wrong here is only logged.
pub fn keep(
    config: &Config,
    options: &SwapOptions,
    halted: &dyn Fn() -> bool,
    book_id: &str,
    reader: &str,
) {
    let Some(kept) = positions::book_dir(config, book_id) else {
        return;
    };
    match lock::acquire_sdr(&options.lock_paths, options.lock_wait) {
        SdrLock::Held(_lock) if !halted() => forget(&kept, reader),
        _ => logln!("resume: the way back in {book_id} is still offered: its record is in use"),
    }
}

fn forget(kept: &Path, reader: &str) {
    let mut record = record_in(kept);
    if record.undo.remove(reader).is_none() {
        return;
    }
    if let Err(error) = store_record(kept, &record) {
        logln!("resume: could not note that a page was settled ({error})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::krds::samples;
    use crate::lipc;
    use std::os::unix::fs::PermissionsExt;

    const BOOK: &str = "6e3eb1c5bcf3cea062bb";
    const STEM: &str = "Wharf -- Serafina Saltmarshes";
    const LENGTH: u64 = 100_000;

    /// The website's page at `position`, read at `at`.
    fn offer(position: u64, at: i64) -> ResumeOffer {
        ResumeOffer {
            position,
            length: LENGTH,
            percent: percent(position, LENGTH),
            at,
            exact: true,
            sha256: "a".repeat(64),
        }
    }

    // ---- the decision ----

    const READ: i64 = 1_798_000_000;

    fn left(position: u64, at: i64) -> Own {
        Own::Left { position, at }
    }

    #[test]
    fn a_reader_who_never_opened_the_book_here_starts_at_the_websites_page() {
        assert_eq!(decide(Own::Nothing, &offer(34_000, READ), None), Verdict::Website);
        assert_eq!(decide(Own::Nothing, &offer(34_000, READ), Some(READ)), Verdict::Website);
    }

    #[test]
    fn the_same_page_on_both_changes_nothing() {
        for position in [32_500, 34_000, 35_500] {
            let own = left(position, READ - 9000);
            assert_eq!(decide(own, &offer(34_000, READ), Some(READ)), Verdict::Kindle, "{position}");
        }
        for position in [32_499, 35_501] {
            let own = left(position, READ - 9000);
            assert_ne!(decide(own, &offer(34_000, READ), Some(READ)), Verdict::Kindle, "{position}");
        }
    }

    #[test]
    fn a_page_read_later_on_the_kindle_stays() {
        for later in [-2, 0, 60, 86_400] {
            let own = left(12_000, READ + later);
            assert_eq!(decide(own, &offer(34_000, READ), Some(READ)), Verdict::Kindle, "{later}");
        }
    }

    #[test]
    fn a_page_further_on_opens_without_a_question_only_when_the_button_said_so() {
        let own = left(12_000, READ - 3);
        assert_eq!(decide(own, &offer(34_000, READ), Some(READ)), Verdict::Website);
        for said in [None, Some(READ - 1), Some(READ + 1), Some(0)] {
            assert_eq!(decide(own, &offer(34_000, READ), said), Verdict::Ask, "{said:?}");
        }
    }

    #[test]
    fn a_page_further_back_is_a_question() {
        assert_eq!(decide(left(50_000, READ - 60), &offer(34_000, READ), Some(READ)), Verdict::Ask);
    }

    #[test]
    fn an_approximate_page_and_one_near_the_end_are_a_question() {
        let about = ResumeOffer { exact: false, ..offer(34_000, READ) };
        for own in [Own::Nothing, left(12_000, READ - 60)] {
            assert_eq!(decide(own, &about, Some(READ)), Verdict::Ask);
            assert_eq!(decide(own, &offer(96_100, READ), Some(READ)), Verdict::Ask);
            assert_eq!(decide(own, &offer(96_000, READ), Some(READ)), Verdict::Website);
        }
    }

    #[test]
    fn a_position_file_nobody_can_read_is_left_alone() {
        assert_eq!(decide(Own::Unclear, &offer(34_000, READ), Some(READ)), Verdict::Kindle);
    }

    #[test]
    fn an_offer_counts_only_for_the_file_it_was_made_for() {
        assert!(fits(&offer(34_000, READ), &"a".repeat(64)));
        assert!(!fits(&offer(34_000, READ), &"b".repeat(64)));
        assert!(!fits(&offer(LENGTH, READ), &"a".repeat(64)), "beyond the end of the text");
    }

    // ---- writing ----

    /// Serena holds a book on a Kindle in a temp directory, with the browser
    /// in front.
    struct Device {
        root: PathBuf,
        config: Config,
        options: SwapOptions,
        book: PathBuf,
    }

    impl Device {
        fn new(tag: &str) -> Device {
            let root = std::env::temp_dir().join(format!("kindled-resume-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let (base, docs) = (root.join("base"), root.join("docs"));
            let config = Config::defaults("http://127.0.0.1:1", &base, &docs);
            fs::create_dir_all(positions::book_dir(&config, BOOK).unwrap()).unwrap();
            fs::create_dir_all(&docs).unwrap();
            let slot = positions::slot_file(&config, BOOK).unwrap();
            fs::write(slot, r#"{"version":1,"holder":"2","first":"2"}"#).unwrap();
            let book = docs.join(format!("{STEM}.mobi"));
            fs::write(&book, b"book").unwrap();
            let options = SwapOptions {
                lock_paths: vec![root.with_extension("lock")],
                foreground: Some(Arc::new(|| Some(lipc::APP_BROWSER.to_string()))),
                rest_wait: Duration::ZERO,
                ..SwapOptions::real()
            };
            Device { root, config, options, book }
        }

        fn live(&self) -> PathBuf {
            sdr::sdr_dir_for(&self.book)
        }

        fn kept(&self) -> PathBuf {
            positions::book_dir(&self.config, BOOK).unwrap()
        }

        /// Serena's sidecar as she left it on `page` at `at`: the position
        /// file, and her highlights five seconds older.
        fn left_on(&self, page: u64, at: i64) {
            fs::create_dir_all(self.live()).unwrap();
            for (ext, bytes, at) in [
                ("azw3f", samples::left_on(page, at), at),
                ("azw3r", b"her highlights and notes".to_vec(), at - 5),
            ] {
                let file = self.live().join(format!("{STEM}.{ext}"));
                fs::write(&file, bytes).unwrap();
                let date = UNIX_EPOCH + Duration::from_secs(at as u64);
                fs::File::options().write(true).open(&file).unwrap().set_modified(date).unwrap();
            }
        }

        fn page_file(&self) -> Vec<u8> {
            fs::read(position_file(&self.live(), STEM)).unwrap()
        }

        fn highlights(&self) -> (Vec<u8>, SystemTime) {
            let file = self.live().join(format!("{STEM}.azw3r"));
            (fs::read(&file).unwrap(), fs::metadata(&file).unwrap().modified().unwrap())
        }

        fn own(&self) -> Own {
            own(&self.config, BOOK, &self.book, "2", None)
        }

        fn write(&self, offer: &ResumeOffer) -> Result<(), Refusal> {
            let seen = self.own();
            write(&self.config, &self.options, &|| false, BOOK, &self.book, "2", offer, seen)
        }

        fn undo(&self) -> Result<(), Refusal> {
            undo(&self.config, &self.options, &|| false, BOOK, &self.state(), "2")
        }

        /// The book as kindled's state has it: the file the offers are for.
        fn state(&self) -> BookState {
            BookState { path: self.book.clone(), sha256: "a".repeat(64), ..BookState::default() }
        }

        fn undoable(&self, reader: &str) -> Option<Undo> {
            undoable(&self.config, BOOK, &self.state(), reader, None)
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.root.with_extension("lock"));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn highlights_are_byte_for_byte_the_same_after_opening_at_the_websites_page() {
        let device = Device::new("highlights");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        let (before, highlights) = (device.page_file(), device.highlights());

        device.write(&offer(34_000, at)).unwrap();
        // Dated when she read it on the website, so the same offer has nothing
        // left to say.
        assert_eq!(device.own(), left(34_000, at));
        assert_eq!(decide(device.own(), &offer(34_000, at), Some(at)), Verdict::Kindle);
        assert_eq!(Some(device.page_file()), krds::with_position(&before, 34_000, at));
        assert_eq!(device.highlights(), highlights);
        assert_eq!(fs::read_dir(device.live()).unwrap().count(), 2, "nothing else in her sidecar");
        // The file as it was, for a repair by hand.
        let copy = position_file(&device.kept().join("2.before"), STEM);
        assert_eq!(fs::read(copy).unwrap(), before);
        // No pass touches the book while it opens.
        assert!(positions::opened_at(&device.config, BOOK).unwrap() as i64 >= at + 590);
    }

    #[test]
    fn a_reader_without_a_sidecar_gets_one_with_the_page_in_it() {
        // Also when the indexer has made its empty folder beside the new book.
        for (tag, folder) in [("new", false), ("new-indexed", true)] {
            let device = Device::new(tag);
            if folder {
                fs::create_dir(device.live()).unwrap();
            }
            assert_eq!(device.own(), Own::Nothing, "{tag}");
            let at = unix_now() - 600;
            device.write(&offer(34_000, at)).unwrap();
            assert_eq!(device.page_file(), krds::first(34_000, at), "{tag}");
            assert_eq!(device.own(), left(34_000, at), "{tag}");
            assert_eq!(fs::read_dir(device.live()).unwrap().count(), 1, "{tag}");
            assert_eq!(device.undoable("2").unwrap().kindle, None, "{tag}");

            // Back is the beginning of the book.
            device.undo().unwrap();
            assert!(matches!(device.own(), Own::Left { position: 0, at: now } if now > at), "{tag}");
        }
    }

    #[test]
    fn an_empty_folder_is_no_sidecar_but_one_with_anything_in_it_is_left_alone() {
        let device = Device::new("empty");
        let aside = positions::stash_dir(&device.config, BOOK, "1").unwrap();
        for dir in [device.live(), aside.clone()] {
            fs::create_dir(dir).unwrap();
        }
        let his = || own(&device.config, BOOK, &device.book, "1", None);
        assert_eq!((device.own(), his()), (Own::Nothing, Own::Nothing));
        for dir in [device.live(), aside] {
            let long_ago = UNIX_EPOCH + Duration::from_secs(READ as u64 - 86_400 * 365);
            write_file(&dir.join(format!("{STEM}.azw3r")), b"highlights", Some(long_ago)).unwrap();
        }
        assert_eq!((device.own(), his()), (Own::Unclear, Own::Unclear));
        let written = device.write(&offer(34_000, unix_now() - 600));
        assert_eq!(written, Err(Refusal::Failed));
        assert!(!position_file(&device.live(), STEM).exists());
    }

    #[test]
    fn going_back_keeps_the_notes_made_since() {
        let device = Device::new("undo");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        device.write(&offer(34_000, at)).unwrap();
        let undo = device.undoable("2").unwrap();
        assert_eq!((undo.web.percent, undo.kindle), (34.0, Some(KindlePage { position: 12_000, furthest: Some(12_000) })));
        assert_eq!(device.undoable("1"), None, "it is hers");

        // She reads on, writes a note, and closes the book.
        device.left_on(40_000, at + 300);
        fs::write(device.live().join(format!("{STEM}.azw3r")), b"her highlights, and a new note").unwrap();
        let date = UNIX_EPOCH + Duration::from_secs(at as u64 + 300);
        let file = device.live().join(format!("{STEM}.azw3r"));
        fs::File::options().write(true).open(file).unwrap().set_modified(date).unwrap();

        device.undo().unwrap();
        assert_eq!(krds::position(&device.page_file()), Some(12_000));
        assert_eq!(device.highlights().0, b"her highlights, and a new note");
        assert_eq!(device.undoable("2"), None);
        // The website's page does not come back by itself.
        assert_eq!(decide(device.own(), &offer(34_000, at), Some(at)), Verdict::Kindle);
    }

    #[test]
    fn going_back_brings_back_the_furthest_page_as_well() {
        let device = Device::new("furthest");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        let file = position_file(&device.live(), STEM);
        // She had been at 60% and leafed back to 12%.
        write_file(
            &file,
            &samples::with_texts("60000", "12000", (at - 86_400) * 1000),
            UNIX_EPOCH.checked_add(Duration::from_secs(at as u64 - 86_400)),
        )
        .unwrap();
        device.write(&offer(34_000, at)).unwrap();
        device.undo().unwrap();
        assert_eq!(
            krds::pages(&device.page_file()),
            Some(Pages { last: 12_000, furthest: Some(60_000) })
        );
    }

    #[test]
    fn a_cut_between_the_record_and_the_page_offers_no_way_back() {
        for (tag, sidecar) in [("cut-left", true), ("cut-new", false)] {
            let device = Device::new(tag);
            let at = unix_now() - 600;
            if sidecar {
                device.left_on(12_000, at - 86_400);
            }
            let kept = device.kept().join(RECORD_FILE);
            device.write(&offer(34_000, at)).unwrap();
            let record = fs::read(&kept).unwrap();
            // The power went before the last rename.
            fs::remove_dir_all(device.live()).unwrap();
            if sidecar {
                device.left_on(12_000, at - 86_400);
            }
            assert_eq!(device.undoable("2"), None, "{tag}");
            // Nor after she went on reading where the Kindle had it.
            assert_eq!(fs::read(&kept).unwrap(), record, "{tag}: looking changes nothing");
            let book = device.state();
            forget_unmade(&device.config, &device.options, &|| false, BOOK, &book, "2", None);
            device.left_on(13_000, at + 300);
            assert_eq!(device.undoable("2"), None, "{tag}");
        }
    }

    #[test]
    fn a_change_that_was_made_is_not_forgotten_when_the_book_is_opened_again() {
        let device = Device::new("made");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        device.write(&offer(34_000, at)).unwrap();
        let book = device.state();
        forget_unmade(&device.config, &device.options, &|| false, BOOK, &book, "2", None);
        assert!(device.undoable("2").is_some());
    }

    #[test]
    fn a_book_that_is_another_file_by_now_has_no_way_back() {
        let device = Device::new("version");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        device.write(&offer(34_000, at)).unwrap();
        let replaced = BookState { sha256: "b".repeat(64), ..device.state() };
        assert_eq!(undoable(&device.config, BOOK, &replaced, "2", None), None);
        let gone = undo(&device.config, &device.options, &|| false, BOOK, &replaced, "2");
        assert_eq!(gone, Err(Refusal::Failed));
        assert_eq!(device.own(), left(34_000, at));
    }

    #[test]
    fn staying_at_the_websites_page_only_ends_the_offer_to_go_back() {
        let device = Device::new("keep");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        device.write(&offer(34_000, at)).unwrap();
        let page = device.page_file();
        keep(&device.config, &device.options, &|| false, BOOK, "2");
        assert_eq!(device.undoable("2"), None);
        assert_eq!(device.page_file(), page);
    }

    #[test]
    fn the_way_back_is_offered_for_a_day() {
        let device = Device::new("day");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        device.write(&offer(34_000, at)).unwrap();
        let mut record = record_in(&device.kept());
        record.undo.get_mut("2").unwrap().applied -= UNDO_SECS;
        store_record(&device.kept(), &record).unwrap();
        assert_eq!(device.undoable("2"), None);
    }

    #[test]
    fn a_sidecar_that_takes_no_new_file_keeps_the_old_page() {
        // Root renames whatever the mode of a directory says.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let device = Device::new("cut");
        let at = unix_now() - 600;
        device.left_on(12_000, at - 86_400);
        let before = device.page_file();
        let mode = |mode| fs::set_permissions(device.live(), fs::Permissions::from_mode(mode)).unwrap();
        // Everything but the last step works: the record is written.
        mode(0o555);
        let written = device.write(&offer(34_000, at));
        mode(0o755);
        assert_eq!(written, Err(Refusal::Failed));
        assert_eq!(device.page_file(), before);
        assert_eq!(device.own(), left(12_000, at - 86_400));
        assert_eq!(device.undoable("2"), None, "nothing happened to go back from");
        device.write(&offer(34_000, at)).unwrap();
        assert_eq!(device.own(), left(34_000, at));
    }

    #[test]
    fn a_cut_before_the_rename_leaves_the_old_page_and_nothing_that_moves_with_the_sidecar() {
        let device = Device::new("part");
        let at = unix_now() - 600;
        let part = device.live().join(sdr::PART_FILE);
        // The new page was written and the power went.
        let cut = || fs::write(&part, krds::first(34_000, at)).unwrap();
        fs::create_dir(device.live()).unwrap();
        cut();
        assert_eq!(device.own(), Own::Nothing);
        device.left_on(12_000, at - 86_400);
        assert_eq!(device.own(), left(12_000, at - 86_400));

        // Nicola opens the book: her sidecar goes aside without it.
        let hold = |reader: &str| {
            positions::hold(&device.config, &device.options, &|| false, BOOK, &device.book, reader, None)
        };
        hold("1").unwrap();
        let hers = positions::stash_dir(&device.config, BOOK, "2").unwrap();
        assert_eq!(fs::read_dir(&hers).unwrap().count(), 2);
        hold("2").unwrap();
        cut();
        device.write(&offer(34_000, at)).unwrap();
        assert_eq!(device.own(), left(34_000, at));
        assert!(!part.exists());
    }

    #[test]
    fn a_book_that_is_not_closed_or_not_hers_is_not_written_to() {
        let mut device = Device::new("refuse");
        let at = unix_now() - 600;
        let slot = positions::slot_file(&device.config, BOOK).unwrap();
        let slots = fs::read(&slot).unwrap();
        for (obstacle, refusal) in [
            ("the reader is in front", Refusal::Saving),
            ("appmgrd does not answer", Refusal::Failed),
            ("a pass replaces the file", Refusal::Saving),
            ("the lock is held", Refusal::Saving),
            ("the Kindle is paused", Refusal::Paused),
            ("Nicola holds the book", Refusal::Saving),
            ("the sidecar was written since", Refusal::Failed),
        ] {
            device.left_on(12_000, at - 86_400);
            fs::write(&slot, &slots).unwrap();
            let seen = device.own();
            let before = device.page_file();
            let mut held = None;
            let browser = || Some(lipc::APP_BROWSER.to_string());
            device.options.foreground = Some(Arc::new(browser));
            device.options.replacing = None;
            // Another test that starts a program holds a lock file open for a
            // moment longer, so only the test of the lock is impatient.
            device.options.lock_wait = Duration::from_secs(10);
            match obstacle {
                "the reader is in front" => {
                    device.options.foreground = Some(Arc::new(|| Some(lipc::APP_READER.to_string())));
                }
                "appmgrd does not answer" => device.options.foreground = Some(Arc::new(|| None)),
                "a pass replaces the file" => device.options.replacing = Some(Arc::new(|| true)),
                "the lock is held" => {
                    device.options.lock_wait = Duration::from_millis(50);
                    held = Some(lock::acquire_sdr(&device.options.lock_paths, Duration::ZERO));
                }
                "Nicola holds the book" => fs::write(&slot, r#"{"version":1,"holder":"1"}"#).unwrap(),
                "the sidecar was written since" => device.left_on(12_000, at - 30),
                _ => {}
            }
            let paused = obstacle == "the Kindle is paused";
            let expected = if obstacle == "the sidecar was written since" { device.page_file() } else { before };
            let written = write(
                &device.config,
                &device.options,
                &|| paused,
                BOOK,
                &device.book,
                "2",
                &offer(34_000, at),
                seen,
            );
            assert_eq!(written, Err(refusal), "{obstacle}");
            assert_eq!(device.page_file(), expected, "{obstacle}");
            assert_eq!(device.undoable("2"), None, "{obstacle}");
            drop(held);
        }
    }

    #[test]
    fn a_position_file_in_an_unknown_form_or_missing_from_the_sidecar_says_nothing() {
        let device = Device::new("unclear");
        device.left_on(12_000, READ);
        let file = position_file(&device.live(), STEM);
        fs::write(&file, samples::with_texts("12000", "somewhere", 0)).unwrap();
        assert_eq!(device.own(), Own::Unclear);
        fs::remove_file(&file).unwrap();
        assert_eq!(device.own(), Own::Unclear);
        // A swap that was cut short: whose the sidecar is cannot be told.
        device.left_on(12_000, READ);
        assert_eq!(device.own(), left(12_000, READ));
        let slot = positions::slot_file(&device.config, BOOK).unwrap();
        fs::write(slot, r#"{"version":1,"holder":"1","swap":{"from":"1","to":"2"}}"#).unwrap();
        assert_eq!(device.own(), Own::Unclear);
    }

    // ---- asking Folio ----

    #[test]
    fn an_answer_counts_until_the_next_pass_and_an_offer_that_failed_is_not_made_again() {
        let folio = Folio::default();
        let (cached, newer) = (offer(20_000, READ), offer(34_000, READ + 600));
        assert_eq!(folio.offer(BOOK, "2", Some(&cached), 100), Some(cached.clone()));
        let key = (BOOK.to_string(), "2".to_string());
        folio.memory().answers.insert(key.clone(), (150, Some(newer.clone())));
        assert_eq!(folio.offer(BOOK, "2", Some(&cached), 100), Some(newer.clone()));
        assert_eq!(folio.offer(BOOK, "1", Some(&cached), 100), Some(cached.clone()), "hers alone");
        assert_eq!(folio.offer(BOOK, "2", Some(&cached), 200), Some(cached.clone()));
        // A pass right after the answer may not know her page yet.
        let now = unix_now();
        folio.memory().answers.insert(key.clone(), (now - 5, Some(newer.clone())));
        assert_eq!(folio.offer(BOOK, "2", None, now), Some(newer.clone()));
        assert_eq!(folio.offer(BOOK, "2", Some(&cached), now), Some(newer.clone()));
        // "No page" is an answer too.
        folio.memory().answers.insert(key, (300, None));
        assert_eq!(folio.offer(BOOK, "2", Some(&cached), 200), None);

        folio.refuse(BOOK, "2", &cached);
        assert_eq!(folio.offer(BOOK, "2", Some(&cached), 400), None);
        assert_eq!(folio.offer(BOOK, "2", Some(&newer), 400), Some(newer));
    }
}
