//! The catalog worker: the only code of Folio Home that calls the Folio
//! server, and only when `HOME=1` and `CATALOG=1`.
//!
//! The page thread (home.rs) never contacts the server. It asks this module
//! for a screen and waits a little; the worker thread makes one call at a
//! time (8 s, no retries, no redirects), keeps the answers in RAM only (24
//! screens, 16 covers), and never takes the pass lock, writes a file, spawns
//! a process or logs a token, a URL or a search term. A mutation (send,
//! remove, keep, claim) has a slot of its own, served before reads, and
//! always runs to an answer once it has been accepted, even when the page
//! that asked has given up waiting.
//!
//! With reader profiles on, a screen and a mutation carry the reader who is
//! using the Kindle (`u=<id>`), and the reader is part of what a cached
//! screen is kept under: one reader's personal screen is never another's.
//! Covers are the same for everybody and carry none.
//!
//! A page in full screen has room for more rows and asks for them
//! (`rows=9`). The server pages by that number, so the two sizes of a screen
//! are kept apart in the same way.
//!
//! With `OFFLINE=1` two things outlive a network that has gone: the screens in
//! memory are kept past their time and can be shown again, with the time they
//! were seen, and a book that is sent waits in the outbox (outbox.rs), the one
//! file this module writes. The worker sends what waits when the sync loop says
//! that Folio answers again.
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

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::api::{self, CatalogAnswer, CatalogTransport, Client};
use crate::catalog_api::{self as capi, BookScreen, DeliveryState, MutKind, Problem, Screen};
use crate::catalog_page::CatNotice;
use crate::config::Config;
use crate::network;
use crate::outbox::{self, Outbox, Refused, Wanted};

/// A call is given this long (a cover: half of it).
const CALL_TIMEOUT_SECS: u64 = 8;
const COVER_TIMEOUT_SECS: u64 = 4;
const CACHE_ENTRIES: usize = 24;
/// Front, grid, list and text screens.
const TTL_BROWSE_MS: u64 = 120_000;
/// Book pages and `device`, which change under the person's finger.
const TTL_LIVE_MS: u64 = 5_000;
const TTL_ERROR_MS: u64 = 5_000;
const COVER_ENTRIES: usize = 16;
const COVER_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const CALLS_PER_MINUTE: usize = 30;
const MINUTE_MS: u64 = 60_000;
/// `Retry-After` is honoured up to this long.
const RETRY_CAP_MS: u64 = 120_000;
const SEEN_MAX: usize = 512;
const SENT_MAX: usize = 20;
const SENT_AGE_SECS: i64 = 24 * 60 * 60;
/// How long after a send the probe stays at FAST_POLL.
const EXPECT_SECS: i64 = 20 * 60;
/// A book page that shows `ready` wakes the sync loop at most this often.
const WAKE_GAP_MS: u64 = 30_000;
/// A book Folio takes later (too many today, too many waiting) is offered
/// again after this long.
const OUTBOX_REST_MS: u64 = 30 * 60 * 1000;
const REMOVALS_PER_HOUR: usize = 10;
const HOUR_SECS: i64 = 3_600;

// ---- what the sync loop reads --------------------------------------------------------

/// Unix seconds until which the probe gap is held at FAST_POLL.
static EXPECT_UNTIL: AtomicI64 = AtomicI64::new(0);
/// Books sent from this Kindle and not yet in `state.json`.
static SENT_PENDING: AtomicUsize = AtomicUsize::new(0);
/// The ids behind `SENT_PENDING`, so the sync pass (which never sees the
/// page thread's `Inner`, and the page thread never takes the pass lock) can
/// release the hold the moment a sent book is placed.
static SENT_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn sent_ids() -> MutexGuard<'static, Vec<String>> {
    SENT_IDS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Set the hold from the ids still awaited.
fn store_pending(ids: Vec<String>) {
    let mut held = sent_ids();
    *held = ids;
    SENT_PENDING.store(held.len(), Ordering::SeqCst);
}

/// Called by the sync pass where arrival is known (a download placed and
/// saved): sent books that `on_device` knows are no longer awaited, so the
/// fast-probe hold ends without any page being drawn.
pub fn arrived(on_device: &dyn Fn(&str) -> bool) {
    let mut held = sent_ids();
    held.retain(|id| !on_device(id));
    SENT_PENDING.store(held.len(), Ordering::SeqCst);
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

/// A book sent from the catalog is expected: `wait_for_work` keeps probing at
/// FAST_POLL instead of backing off, for at most 20 minutes.
pub fn expecting() -> bool {
    SENT_PENDING.load(Ordering::SeqCst) > 0 && unix_now() < EXPECT_UNTIL.load(Ordering::SeqCst)
}

// ---- the transport ---------------------------------------------------------------------

/// What the worker calls Folio through; scripted in tests.
pub trait Fetcher: Send {
    fn get(
        &mut self,
        path: &str,
        timeout_secs: u64,
        cap: usize,
    ) -> Result<CatalogAnswer, CatalogTransport>;
    fn post(&mut self, path: &str, timeout_secs: u64) -> Result<CatalogAnswer, CatalogTransport>;
}

struct HttpFetcher {
    config: Config,
}

impl Fetcher for HttpFetcher {
    fn get(
        &mut self,
        path: &str,
        timeout_secs: u64,
        cap: usize,
    ) -> Result<CatalogAnswer, CatalogTransport> {
        Client::new(&self.config).catalog_get(path, timeout_secs, cap)
    }

    fn post(&mut self, path: &str, timeout_secs: u64) -> Result<CatalogAnswer, CatalogTransport> {
        Client::new(&self.config).catalog_post(path, timeout_secs)
    }
}

// ---- the doctor's one call --------------------------------------------------------------

/// What `kindled doctor --online` learns from one read of the front screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Ok,
    Off,
    NoCatalog,
    Unauthorized,
    Unreachable,
    Unreadable,
}

/// One GET of the front screen through `fetcher`.
fn probe_with(fetcher: &mut dyn Fetcher) -> Probe {
    let path = capi::screen_path("front", 1, "", false);
    match fetcher.get(&path, CALL_TIMEOUT_SECS, capi::MAX_ANSWER) {
        Err(_) => Probe::Unreachable,
        Ok(answer) if (200..300).contains(&answer.status) => {
            match capi::parse_screen(&answer.body) {
                Ok(_) => Probe::Ok,
                Err(_) => Probe::Unreadable,
            }
        }
        Ok(answer) => match capi::classify_read_failure(answer.status, &answer.body) {
            Problem::CatalogOff => Probe::Off,
            Problem::NoCatalog => Probe::NoCatalog,
            Problem::Unauthorized => Probe::Unauthorized,
            Problem::Offline => Probe::Unreachable,
            _ => Probe::Unreadable,
        },
    }
}

/// The doctor's single call (online mode only, never from the daemon).
pub fn probe(config: &Config) -> Probe {
    probe_with(&mut HttpFetcher {
        config: config.clone(),
    })
}

// ---- requests and answers -------------------------------------------------------------

/// A screen asked for. `q` only matters to `search` and `fulltext`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Req {
    pub key: String,
    pub page: usize,
    pub q: String,
    /// The reader the screen is asked for (`u`); empty without reader
    /// profiles. Part of the request, so also of the cache's key.
    pub u: String,
    /// Asked for a page that fills the screen: more rows, so other pages.
    pub tall: bool,
}

impl Req {
    pub fn new(key: &str, page: usize, q: &str) -> Req {
        Req {
            key: key.to_string(),
            page: page.clamp(1, 999),
            q: if capi::takes_query(key) {
                q.to_string()
            } else {
                String::new()
            },
            u: String::new(),
            tall: false,
        }
    }

    /// The same screen as `reader` sees it; `None` is nobody (0.5.0's request).
    pub fn for_reader(mut self, reader: Option<&str>) -> Req {
        self.u = reader.unwrap_or_default().to_string();
        self
    }

    /// The same screen with the rows a page in full screen has room for.
    pub fn tall(mut self, tall: bool) -> Req {
        self.tall = tall;
        self
    }
}

/// What a page thread gets back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    Ready(Arc<Screen>),
    Failed(Problem),
    /// Not yet: draw the waiting page.
    Pending,
}

/// How a mutation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Folio did it (any 2xx that confirms with `ok: true`).
    Done,
    /// Refused or not answered: say this.
    Notice(CatNotice),
    /// Refused, and the book page says why (an unsendable book).
    Silent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutated {
    Answer(Outcome),
    /// The handler's wait is over; the mutation still completes.
    Waiting,
    /// Another mutation is still running.
    Busy,
}

/// The answer to a mutation, from the status and the body (section 6).
#[cfg(test)]
pub fn interpret(status: i32, body: &[u8]) -> Outcome {
    interpret_reply(status, &capi::Reply::parse(body))
}

/// `interpret` on a body that is already parsed.
fn interpret_reply(status: i32, reply: &capi::Reply) -> Outcome {
    if (200..300).contains(&status) {
        return if reply.confirms() {
            Outcome::Done
        } else {
            Outcome::Notice(CatNotice::Unsure)
        };
    }
    match reply.error_code().as_deref() {
        Some("unsendable") => Outcome::Silent,
        Some("send_cap") => Outcome::Notice(CatNotice::Cap),
        Some("queue_full") => Outcome::Notice(CatNotice::Full),
        Some("removals_off") => Outcome::Notice(CatNotice::RmLater),
        Some("not_found") | Some("not_on_device") | Some("no_reader") => {
            Outcome::Notice(CatNotice::Unknown)
        }
        Some("rate_limited") | Some("database busy") => Outcome::Notice(CatNotice::Busy),
        Some("catalog_off") | Some("unauthorized") => Outcome::Notice(CatNotice::Refused),
        _ => match status {
            429 | 500..=599 => Outcome::Notice(CatNotice::Busy),
            _ => Outcome::Notice(CatNotice::Refused),
        },
    }
}

// ---- the shared state ------------------------------------------------------------------------

struct Entry {
    req: Req,
    at: u64,
    ttl: u64,
    result: Result<Arc<Screen>, Problem>,
    /// The last screen Folio sent for this request and when, unix seconds:
    /// what is shown again without a network. `None` with `OFFLINE=0`.
    kept: Option<(Arc<Screen>, i64)>,
}

impl Entry {
    fn fresh(&self, now: u64) -> bool {
        now < self.at.saturating_add(self.ttl)
    }
}

struct CoverEntry {
    id: String,
    sha: String,
    bytes: Vec<u8>,
}

struct Seen {
    id: String,
    title: String,
    size: Option<u64>,
}

struct Sent {
    id: String,
    title: String,
    /// The reader who sent it; empty without reader profiles.
    u: String,
    at: i64,
}

struct MutJob {
    serial: u64,
    kind: MutKind,
    id: String,
    /// The reader the button was pressed by; empty without reader profiles.
    u: String,
}

#[derive(Default)]
struct Inner {
    closed: bool,
    read_slot: Option<Req>,
    in_flight: Option<Req>,
    cache: Vec<Entry>,
    covers: Vec<CoverEntry>,
    mutation: Option<MutJob>,
    mut_busy: bool,
    serial: u64,
    answer: Option<(u64, Outcome)>,
    calls: VecDeque<u64>,
    retry_until: u64,
    seen: VecDeque<Seen>,
    sent: Vec<Sent>,
    last_wake: Option<u64>,
    removals: VecDeque<i64>,
    outbox: Outbox,
    /// The books of the outbox are to be sent now, and not before `rest_until`.
    send_kept: bool,
    rest_until: u64,
}

impl Inner {
    /// A fresh entry for `req`, moved to the most recent end.
    fn lookup(&mut self, req: &Req, now: u64) -> Option<Result<Arc<Screen>, Problem>> {
        self.cache
            .retain(|entry| entry.fresh(now) || entry.kept.is_some());
        let index = self
            .cache
            .iter()
            .position(|entry| entry.req == *req && entry.fresh(now))?;
        let entry = self.cache.remove(index);
        let result = entry.result.clone();
        self.cache.push(entry);
        Some(result)
    }

    /// The screen that was last seen for `req`, however old, moved to the most
    /// recent end like any other that is looked at.
    fn lookup_kept(&mut self, req: &Req) -> Option<(Arc<Screen>, i64)> {
        let index = self
            .cache
            .iter()
            .position(|entry| entry.req == *req && entry.kept.is_some())?;
        let entry = self.cache.remove(index);
        let kept = entry.kept.clone();
        self.cache.push(entry);
        kept
    }

    /// Something may have changed in Folio: no screen counts as fresh any more.
    fn outdate(&mut self) {
        self.cache.retain(|entry| entry.kept.is_some());
        for entry in &mut self.cache {
            entry.ttl = 0;
        }
    }

    fn store(&mut self, mut entry: Entry) {
        // A failed read does not take away what was seen before.
        if entry.kept.is_none() {
            entry.kept = self
                .cache
                .iter_mut()
                .find(|old| old.req == entry.req)
                .and_then(|old| old.kept.take());
        }
        self.cache.retain(|old| old.req != entry.req);
        self.cache.push(entry);
        while self.cache.len() > CACHE_ENTRIES {
            self.cache.remove(0);
        }
    }

    /// The book ids a screen named become sendable.
    fn remember(&mut self, screen: &Screen) {
        for (id, title) in screen.book_ids() {
            self.note_seen(id, title);
        }
        if let Screen::Book(book) = screen {
            if let Some(seen) = self.seen.iter_mut().find(|seen| seen.id == book.id) {
                seen.size = book.size_bytes;
            }
        }
    }

    fn note_seen(&mut self, id: String, title: String) {
        match self.seen.iter_mut().find(|seen| seen.id == id) {
            Some(seen) => seen.title = title,
            None => {
                self.seen.push_back(Seen {
                    id,
                    title,
                    size: None,
                });
                while self.seen.len() > SEEN_MAX {
                    self.seen.pop_front();
                }
            }
        }
    }

    fn has_cover(&self, id: &str, sha: &str) -> bool {
        self.covers
            .iter()
            .any(|cover| cover.id == id && cover.sha == sha)
    }

    fn store_cover(&mut self, id: &str, sha: &str, bytes: Vec<u8>) {
        self.covers.retain(|cover| cover.id != id);
        self.covers.push(CoverEntry {
            id: id.to_string(),
            sha: sha.to_string(),
            bytes,
        });
        let total = |covers: &[CoverEntry]| -> usize {
            covers
                .iter()
                .fold(0usize, |sum, cover| sum.saturating_add(cover.bytes.len()))
        };
        while self.covers.len() > COVER_ENTRIES || total(&self.covers) > COVER_TOTAL_BYTES {
            if self.covers.is_empty() {
                break;
            }
            self.covers.remove(0);
        }
    }

    /// Books sent from this Kindle that are not on it yet; the old and the
    /// arrived are dropped.
    fn prune_sent(&mut self, unix: i64, arrived: &dyn Fn(&str) -> bool) {
        self.sent
            .retain(|sent| unix < sent.at.saturating_add(SENT_AGE_SECS) && !arrived(&sent.id));
        store_pending(self.sent.iter().map(|sent| sent.id.clone()).collect());
    }

    fn push_sent(&mut self, id: &str, u: &str, unix: i64) {
        let title = self
            .seen
            .iter()
            .find(|seen| seen.id == id)
            .map(|seen| seen.title.clone())
            .unwrap_or_else(|| "A book".to_string());
        self.sent.retain(|sent| sent.id != id);
        self.sent.push(Sent {
            id: id.to_string(),
            title,
            u: u.to_string(),
            at: unix,
        });
        while self.sent.len() > SENT_MAX {
            self.sent.remove(0);
        }
        store_pending(self.sent.iter().map(|sent| sent.id.clone()).collect());
        EXPECT_UNTIL.store(unix.saturating_add(EXPECT_SECS), Ordering::SeqCst);
    }
}

struct Clock {
    ms: Box<dyn Fn() -> u64 + Send + Sync>,
    unix: Box<dyn Fn() -> i64 + Send + Sync>,
}

struct Shared {
    inner: Mutex<Inner>,
    /// The worker waits here for a job.
    work: Condvar,
    /// Page threads wait here for an answer.
    done: Condvar,
    clock: Clock,
    wake: Box<dyn Fn() + Send + Sync>,
    /// The outbox's file; `None` with `OFFLINE=0`, and then no screen is kept
    /// past its time either.
    outbox: Option<PathBuf>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// May a call be made now? Records it when it may: one place for the
    /// 30-calls-a-minute budget and for `Retry-After`.
    fn gate_call(&self) -> Option<Problem> {
        let now = (self.clock.ms)();
        let mut inner = self.lock();
        while inner
            .calls
            .front()
            .is_some_and(|at| now.saturating_sub(*at) >= MINUTE_MS)
        {
            inner.calls.pop_front();
        }
        if now < inner.retry_until || inner.calls.len() >= CALLS_PER_MINUTE {
            return Some(Problem::Busy);
        }
        inner.calls.push_back(now);
        None
    }

    /// Honour `Retry-After` where it cannot freeze browsing.
    fn note_answer(&self, answer: &CatalogAnswer, reply: &capi::Reply) {
        if !reply.honours_retry_after(answer.status) {
            return;
        }
        if let Some(secs) = answer.retry_after {
            let wait = secs.saturating_mul(1000).min(RETRY_CAP_MS);
            let until = (self.clock.ms)().saturating_add(wait);
            let mut inner = self.lock();
            inner.retry_until = inner.retry_until.max(until);
        }
    }

    fn read_screen(
        &self,
        fetcher: &mut dyn Fetcher,
        req: &Req,
    ) -> Result<Arc<Screen>, Problem> {
        if let Some(problem) = self.gate_call() {
            return Err(problem);
        }
        let path = capi::screen_path_as(&req.key, req.page, &req.q, req.tall, &req.u);
        let answer = fetcher
            .get(&path, CALL_TIMEOUT_SECS, capi::MAX_ANSWER)
            .map_err(|_| Problem::Offline)?;
        self.note_answer(&answer, &capi::Reply::parse(&answer.body));
        if !(200..300).contains(&answer.status) {
            return Err(capi::classify_read_failure(answer.status, &answer.body));
        }
        let screen = capi::parse_screen(&answer.body).inspect_err(|problem| {
            if matches!(problem, Problem::Unreadable | Problem::Newer) {
                logln!(
                    "catalog: Folio sent a screen this kindled cannot read (status {})",
                    answer.status
                );
            }
        })?;
        self.lock().remember(&screen);
        if let Screen::Book(book) = &screen {
            self.fetch_cover(fetcher, book);
            self.maybe_wake(book);
        }
        Ok(Arc::new(screen))
    }

    /// The cover is fetched with the book page, so that the page that is
    /// answered is the page with its cover. A failed cover is not an error.
    fn fetch_cover(&self, fetcher: &mut dyn Fetcher, book: &BookScreen) {
        let Some(cover) = &book.cover else {
            return;
        };
        let size_ok = usize::try_from(cover.size).is_ok_and(|size| size <= capi::MAX_COVER);
        if !size_ok || self.lock().has_cover(&book.id, &cover.sha256) {
            return;
        }
        if self.gate_call().is_some() {
            return;
        }
        let Ok(answer) = fetcher.get(
            &capi::cover_path(&book.id),
            COVER_TIMEOUT_SECS,
            capi::MAX_COVER,
        ) else {
            return;
        };
        self.note_answer(&answer, &capi::Reply::parse(&answer.body));
        let whole = (200..300).contains(&answer.status)
            && u64::try_from(answer.body.len()).is_ok_and(|len| len == cover.size)
            && answer.body.starts_with(&[0xff, 0xd8, 0xff])
            && api::hex(&Sha256::digest(&answer.body)) == cover.sha256;
        if whole {
            self.lock()
                .store_cover(&book.id, &cover.sha256, answer.body);
        }
    }

    /// A book page that shows `ready` asks the sync loop to look now, at most
    /// once in 30 s; this works without `LIPC=1`.
    fn maybe_wake(&self, book: &BookScreen) {
        if book.delivery.state != DeliveryState::Ready {
            return;
        }
        let now = (self.clock.ms)();
        {
            let mut inner = self.lock();
            if inner
                .last_wake
                .is_some_and(|at| now.saturating_sub(at) < WAKE_GAP_MS)
            {
                return;
            }
            inner.last_wake = Some(now);
        }
        (self.wake)();
    }

    fn do_read(&self, fetcher: &mut dyn Fetcher, req: Req) {
        let result = self.read_screen(fetcher, &req);
        let ttl = match &result {
            Err(_) => TTL_ERROR_MS,
            Ok(_) if req.key == "device" || req.key.starts_with("book:") => TTL_LIVE_MS,
            Ok(_) => TTL_BROWSE_MS,
        };
        let now = (self.clock.ms)();
        let kept = match (&self.outbox, &result) {
            (Some(_), Ok(screen)) => Some((Arc::clone(screen), (self.clock.unix)())),
            _ => None,
        };
        {
            let mut inner = self.lock();
            if inner.in_flight.as_ref() == Some(&req) {
                inner.in_flight = None;
            }
            inner.store(Entry {
                req,
                at: now,
                ttl,
                result,
                kept,
            });
        }
        self.done.notify_all();
    }

    fn run_mutation(&self, fetcher: &mut dyn Fetcher, job: &MutJob) -> Outcome {
        self.ask(fetcher, job).0
    }

    /// One mutation: how it ended, and whether Folio has said so itself (its
    /// own answer, not that of a proxy or of a hotel's login page).
    fn ask(&self, fetcher: &mut dyn Fetcher, job: &MutJob) -> (Outcome, bool) {
        if self.gate_call().is_some() {
            return (Outcome::Notice(CatNotice::Busy), false);
        }
        let path = capi::with_reader(capi::mutation_path(job.kind, &job.id), &job.u);
        let answer = match fetcher.post(&path, CALL_TIMEOUT_SECS) {
            Ok(answer) => answer,
            Err(CatalogTransport::Offline) => {
                return (Outcome::Notice(CatNotice::Offline), false)
            }
            Err(CatalogTransport::NoAnswer) => {
                return (Outcome::Notice(CatNotice::Unsure), false)
            }
        };
        let reply = capi::Reply::parse(&answer.body);
        self.note_answer(&answer, &reply);
        // Folio answered, so something may have changed: nothing cached stays
        // fresh.
        self.lock().outdate();
        let outcome = interpret_reply(answer.status, &reply);
        if outcome == Outcome::Done && job.kind == MutKind::Send {
            let unix = (self.clock.unix)();
            self.lock().push_sent(&job.id, &job.u, unix);
            (self.wake)();
        }
        let folios = outcome == Outcome::Done || reply.error_code().is_some();
        (outcome, folios)
    }

    /// Sends one book of the outbox. It leaves the outbox when Folio has taken
    /// it, or has refused it for good; after any other answer it stays, and
    /// nothing more is sent until the sync loop asks for it again.
    fn send_one_kept(&self, fetcher: &mut dyn Fetcher, book: Wanted) {
        // The list of the sent books takes the title from here.
        self.lock().note_seen(book.id.clone(), book.title.clone());
        let job = MutJob {
            serial: 0,
            kind: MutKind::Send,
            id: book.id.clone(),
            u: book.u.clone(),
        };
        let (outcome, folios) = self.ask(fetcher, &job);
        let why = match outcome {
            Outcome::Done => None,
            Outcome::Silent => Some(""),
            Outcome::Notice(notice) => Some(notice.code()),
        };
        let later = match outcome {
            Outcome::Notice(CatNotice::Cap | CatNotice::Full) => Some(OUTBOX_REST_MS),
            Outcome::Notice(CatNotice::Busy | CatNotice::Offline | CatNotice::Unsure) => Some(0),
            _ if !folios => Some(OUTBOX_REST_MS),
            _ => None,
        };
        let mut inner = self.lock();
        if let Some(rest) = later {
            inner.send_kept = false;
            inner.rest_until = (self.clock.ms)().saturating_add(rest);
            return;
        }
        inner.outbox.answered(&book.id, why);
        self.save_outbox(&inner.outbox);
        drop(inner);
        match why {
            None => logln!("catalog: a book sent without a network has been sent ({})", book.id),
            Some(why) => logln!(
                "catalog: Folio refused a book sent without a network ({}{}{why})",
                book.id,
                if why.is_empty() { "" } else { ": " }
            ),
        }
    }

    /// Writes the outbox's file. False: it still holds what it held.
    fn save_outbox(&self, outbox: &Outbox) -> bool {
        let Some(path) = &self.outbox else {
            return false;
        };
        match outbox.save(path) {
            Ok(()) => true,
            Err(error) => {
                logln!("catalog: the books to be sent could not be written down ({error})");
                false
            }
        }
    }

    fn do_mutation(&self, fetcher: &mut dyn Fetcher, job: MutJob) {
        let outcome = self.run_mutation(fetcher, &job);
        {
            let mut inner = self.lock();
            inner.mut_busy = false;
            inner.answer = Some((job.serial, outcome));
        }
        self.done.notify_all();
    }
}

enum Job {
    Read(Req),
    Mutate(MutJob),
    /// The first book of the outbox. After everything a person waits for.
    SendKept(Wanted),
}

fn run(shared: &Shared, mut fetcher: Box<dyn Fetcher>) {
    loop {
        let job = {
            let mut inner = shared.lock();
            loop {
                if inner.closed {
                    return;
                }
                if let Some(job) = inner.mutation.take() {
                    inner.mut_busy = true;
                    break Job::Mutate(job);
                }
                if let Some(req) = inner.read_slot.take() {
                    inner.in_flight = Some(req.clone());
                    break Job::Read(req);
                }
                if let Some(book) = inner.outbox.books.first().filter(|_| inner.send_kept).cloned() {
                    break Job::SendKept(book);
                }
                inner.send_kept = false;
                inner = shared
                    .work
                    .wait(inner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        match job {
            Job::Mutate(job) => shared.do_mutation(fetcher.as_mut(), job),
            Job::Read(req) => shared.do_read(fetcher.as_mut(), req),
            Job::SendKept(book) => shared.send_one_kept(fetcher.as_mut(), book),
        }
    }
}

// ---- the handle -------------------------------------------------------------------------------

/// The page thread's handle to the worker.
pub struct Catalog {
    shared: Arc<Shared>,
}

impl Drop for Catalog {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.work.notify_all();
    }
}

impl Catalog {
    /// Starts the worker when `HOME=1` and `CATALOG=1`. `wake` asks the sync
    /// loop for a pass (and does nothing while one is running).
    pub fn start(config: &Config, wake: Box<dyn Fn() + Send + Sync>) -> Option<Arc<Catalog>> {
        if !(config.home && config.catalog) {
            return None;
        }
        let origin = Instant::now();
        let clock = Clock {
            ms: Box::new(move || u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)),
            unix: Box::new(unix_now),
        };
        let fetcher = Box::new(HttpFetcher {
            config: config.clone(),
        });
        let outbox = network::enabled(config).then(|| outbox::path(config));
        match Catalog::spawn(fetcher, clock, wake, outbox) {
            Ok(catalog) => {
                logln!("catalog: the Folio catalog is on");
                Some(Arc::new(catalog))
            }
            Err(error) => {
                logln!("catalog: cannot start the catalog thread ({error}); no catalog");
                None
            }
        }
    }

    /// A worker over a scripted transport and the real clock (tests of the
    /// routes in home.rs).
    #[cfg(test)]
    pub fn with_fetcher(fetcher: Box<dyn Fetcher>, wake: Box<dyn Fn() + Send + Sync>) -> Catalog {
        Catalog::with_outbox(fetcher, wake, None)
    }

    /// The same with `OFFLINE=1`: the outbox is this file.
    #[cfg(test)]
    pub fn with_outbox(
        fetcher: Box<dyn Fetcher>,
        wake: Box<dyn Fn() + Send + Sync>,
        outbox: Option<PathBuf>,
    ) -> Catalog {
        let origin = Instant::now();
        let clock = Clock {
            ms: Box::new(move || u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)),
            unix: Box::new(unix_now),
        };
        Catalog::spawn(fetcher, clock, wake, outbox).unwrap()
    }

    fn spawn(
        fetcher: Box<dyn Fetcher>,
        clock: Clock,
        wake: Box<dyn Fn() + Send + Sync>,
        outbox: Option<PathBuf>,
    ) -> std::io::Result<Catalog> {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                outbox: outbox.as_deref().map(Outbox::load).unwrap_or_default(),
                ..Inner::default()
            }),
            work: Condvar::new(),
            done: Condvar::new(),
            clock,
            wake,
            outbox,
        });
        let worker = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("catalog".into())
            .stack_size(1024 * 1024)
            .spawn(move || run(&worker, fetcher))?;
        Ok(Catalog { shared })
    }

    /// A screen: from the cache, else from the worker, waiting at most
    /// `wait`. A request equal to the one in flight joins it; a newer one
    /// replaces a request that has not started.
    pub fn screen(&self, req: &Req, wait: Duration) -> Fetched {
        let started = Instant::now();
        let mut inner = self.shared.lock();
        loop {
            let now = (self.shared.clock.ms)();
            if let Some(result) = inner.lookup(req, now) {
                return match result {
                    Ok(screen) => Fetched::Ready(screen),
                    Err(problem) => Fetched::Failed(problem),
                };
            }
            if inner.read_slot.as_ref() != Some(req) && inner.in_flight.as_ref() != Some(req) {
                inner.read_slot = Some(req.clone());
                self.shared.work.notify_one();
            }
            let elapsed = started.elapsed();
            if elapsed >= wait {
                return Fetched::Pending;
            }
            let (guard, _) = self
                .shared
                .done
                .wait_timeout(inner, wait.saturating_sub(elapsed))
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
        }
    }

    /// Asks for a mutation as `reader` (`None`: nobody, 0.5.0's request) and
    /// waits at most `wait` for its answer.
    pub fn mutate(
        &self,
        kind: MutKind,
        id: &str,
        reader: Option<&str>,
        wait: Duration,
    ) -> Mutated {
        let started = Instant::now();
        let mut inner = self.shared.lock();
        if inner.mutation.is_some() || inner.mut_busy {
            return Mutated::Busy;
        }
        inner.serial = inner.serial.saturating_add(1);
        let serial = inner.serial;
        inner.answer = None;
        inner.mutation = Some(MutJob {
            serial,
            kind,
            id: id.to_string(),
            u: reader.unwrap_or_default().to_string(),
        });
        self.shared.work.notify_one();
        loop {
            if let Some((answered, outcome)) = inner.answer {
                if answered == serial {
                    return Mutated::Answer(outcome);
                }
            }
            let elapsed = started.elapsed();
            if elapsed >= wait {
                return Mutated::Waiting;
            }
            let (guard, _) = self
                .shared
                .done
                .wait_timeout(inner, wait.saturating_sub(elapsed))
                .unwrap_or_else(PoisonError::into_inner);
            inner = guard;
        }
    }

    /// The screen that was last seen for this request, from memory alone, and
    /// when that was (unix seconds). Only with `OFFLINE=1`.
    pub fn seen_screen(&self, req: &Req) -> Option<(Arc<Screen>, i64)> {
        self.shared.lock().lookup_kept(req)
    }

    /// Keeps a book that `reader` wants on this Kindle until Folio can be
    /// asked for it. `Err`: what to say instead.
    pub fn keep(&self, id: &str, reader: Option<&str>) -> Result<(), CatNotice> {
        let mut inner = self.shared.lock();
        let title = inner
            .seen
            .iter()
            .find(|seen| seen.id == id)
            .map(|seen| seen.title.clone())
            .ok_or(CatNotice::Unknown)?;
        let mut outbox = inner.outbox.clone();
        let taken = outbox.add(Wanted {
            id: id.to_string(),
            title,
            u: reader.unwrap_or_default().to_string(),
        });
        if !taken {
            return Err(CatNotice::Full);
        }
        // A promise that a restart would forget is not made.
        if !self.shared.save_outbox(&outbox) {
            return Err(CatNotice::Offline);
        }
        inner.outbox = outbox;
        Ok(())
    }

    /// The books that wait to be sent, in order.
    pub fn kept(&self) -> Vec<Wanted> {
        self.shared.lock().outbox.books.clone()
    }

    /// Does this book wait to be sent? Without a network also one that was sent
    /// before it went (`sent`): neither can come now.
    pub fn is_kept(&self, id: &str, sent: bool) -> bool {
        let inner = self.shared.lock();
        inner.outbox.holds(id) || (sent && inner.sent.iter().any(|sent| sent.id == id))
    }

    /// The last book of this reader's that Folio refused when it was sent
    /// later; `None` for the reader without reader profiles.
    pub fn refused(&self, reader: Option<&str>) -> Option<Refused> {
        let reader = reader.unwrap_or_default();
        let inner = self.shared.lock();
        inner
            .outbox
            .refused
            .iter()
            .rfind(|refused| refused.book.u == reader)
            .cloned()
    }

    /// The page of this book is shown to `reader`: why Folio refused it when
    /// they had sent it without a network. Said once, then forgotten.
    pub fn tell(&self, id: &str, reader: Option<&str>) -> Option<String> {
        let reader = reader.unwrap_or_default();
        let mut inner = self.shared.lock();
        let why = inner
            .outbox
            .refused
            .iter()
            .find(|refused| refused.book.id == id && refused.book.u == reader)?
            .why
            .clone();
        inner.outbox.told(id);
        self.shared.save_outbox(&inner.outbox);
        Some(why)
    }

    /// Folio answers: the worker sends the books that wait, one after the
    /// other, whenever nobody waits for a page.
    pub fn send_kept(&self) {
        let now = (self.shared.clock.ms)();
        let mut inner = self.shared.lock();
        if !inner.outbox.books.is_empty() && now >= inner.rest_until {
            inner.send_kept = true;
            self.shared.work.notify_one();
        }
    }

    /// Did a screen of this daemon run name this book?
    pub fn is_seen(&self, id: &str) -> bool {
        self.shared.lock().seen.iter().any(|seen| seen.id == id)
    }

    /// The size of the Kindle copy, when a book page has said it.
    pub fn size_of(&self, id: &str) -> Option<u64> {
        self.shared
            .lock()
            .seen
            .iter()
            .find(|seen| seen.id == id)
            .and_then(|seen| seen.size)
    }

    /// The cover in RAM, whole and verified.
    pub fn cover_bytes(&self, id: &str) -> Option<Vec<u8>> {
        self.shared
            .lock()
            .covers
            .iter()
            .find(|cover| cover.id == id)
            .map(|cover| cover.bytes.clone())
    }

    pub fn has_cover(&self, id: &str, sha: &str) -> bool {
        self.shared.lock().has_cover(id, sha)
    }

    /// `(id, title, reader)` of books sent from this Kindle that are not on it
    /// yet; the reader is the one who sent it, empty without reader profiles.
    pub fn sent(&self, arrived: &dyn Fn(&str) -> bool) -> Vec<(String, String, String)> {
        let unix = (self.shared.clock.unix)();
        let mut inner = self.shared.lock();
        inner.prune_sent(unix, arrived);
        inner
            .sent
            .iter()
            .map(|sent| (sent.id.clone(), sent.title.clone(), sent.u.clone()))
            .collect()
    }

    /// Fewer than 10 removals in the last hour: this one is counted.
    pub fn take_removal(&self) -> bool {
        let unix = (self.shared.clock.unix)();
        let mut inner = self.shared.lock();
        while inner
            .removals
            .front()
            .is_some_and(|at| unix.saturating_sub(*at) >= HOUR_SECS)
        {
            inner.removals.pop_front();
        }
        if inner.removals.len() >= REMOVALS_PER_HOUR {
            return false;
        }
        inner.removals.push_back(unix);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../fixtures/catalog/", $name))
        };
    }

    /// The statics are process-wide; the tests that send hold this.
    static STATICS: Mutex<()> = Mutex::new(());

    fn statics() -> MutexGuard<'static, ()> {
        STATICS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    const ID: &str = "e7b5786676cad3a14fd9";

    fn ok(body: &str) -> Result<CatalogAnswer, CatalogTransport> {
        Ok(CatalogAnswer {
            status: 200,
            retry_after: None,
            body: body.as_bytes().to_vec(),
        })
    }

    fn status(code: i32, body: &str, retry_after: Option<u64>) -> Result<CatalogAnswer, CatalogTransport> {
        Ok(CatalogAnswer {
            status: code,
            retry_after,
            body: body.as_bytes().to_vec(),
        })
    }

    type Replies = Arc<Mutex<VecDeque<Result<CatalogAnswer, CatalogTransport>>>>;

    /// Answers from a queue (no answer when it is empty), noting every path.
    struct Script {
        replies: Replies,
        calls: Arc<Mutex<Vec<String>>>,
        /// When set, every call announces itself and waits to be released.
        gate: Option<(mpsc::Sender<String>, mpsc::Receiver<()>)>,
    }

    impl Script {
        fn answer(&mut self, path: &str) -> Result<CatalogAnswer, CatalogTransport> {
            self.calls.lock().unwrap().push(path.to_string());
            if let Some((entered, release)) = &self.gate {
                let _ = entered.send(path.to_string());
                let _ = release.recv_timeout(Duration::from_secs(10));
            }
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(CatalogTransport::NoAnswer))
        }
    }

    impl Fetcher for Script {
        fn get(&mut self, path: &str, _: u64, _: usize) -> Result<CatalogAnswer, CatalogTransport> {
            self.answer(path)
        }
        fn post(&mut self, path: &str, _: u64) -> Result<CatalogAnswer, CatalogTransport> {
            self.answer(path)
        }
    }

    /// A place for the outbox of a test's own.
    fn outbox_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-cat-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("outbox.json")
    }

    struct Rig {
        catalog: Catalog,
        replies: Replies,
        calls: Arc<Mutex<Vec<String>>>,
        ms: Arc<AtomicU64>,
        unix: Arc<AtomicI64>,
        woken: Arc<AtomicUsize>,
    }

    impl Rig {
        fn new() -> Rig {
            Rig::build(false, None).0
        }

        /// A rig with `OFFLINE=1` and this file, as a start of the daemon
        /// finds it.
        fn offline(outbox: &std::path::Path) -> Rig {
            Rig::build(false, Some(outbox.to_path_buf())).0
        }

        /// Waits until the worker has made this many calls and done with them.
        fn settle(&self, calls: usize) {
            for _ in 0..500 {
                let idle = !self.catalog.shared.lock().send_kept;
                if self.paths().len() >= calls && idle {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("the worker is not done: {:?}", self.paths());
        }

        /// A rig whose calls wait for the test: `(rig, entered, release)`.
        fn gated() -> (Rig, mpsc::Receiver<String>, mpsc::Sender<()>) {
            let (rig, gate) = Rig::build(true, None);
            let (entered, release) = gate.unwrap();
            (rig, entered, release)
        }

        #[allow(clippy::type_complexity)]
        fn build(
            gated: bool,
            outbox: Option<PathBuf>,
        ) -> (Rig, Option<(mpsc::Receiver<String>, mpsc::Sender<()>)>) {
            let replies: Replies = Arc::new(Mutex::new(VecDeque::new()));
            let calls = Arc::new(Mutex::new(Vec::new()));
            let ms = Arc::new(AtomicU64::new(1_000));
            let unix = Arc::new(AtomicI64::new(1_797_000_000));
            let woken = Arc::new(AtomicUsize::new(0));
            let (gate, outside) = if gated {
                let (entered_tx, entered_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                (Some((entered_tx, release_rx)), Some((entered_rx, release_tx)))
            } else {
                (None, None)
            };
            let script = Script {
                replies: Arc::clone(&replies),
                calls: Arc::clone(&calls),
                gate,
            };
            let (ms_clock, unix_clock, wake_count) =
                (Arc::clone(&ms), Arc::clone(&unix), Arc::clone(&woken));
            let clock = Clock {
                ms: Box::new(move || ms_clock.load(Ordering::SeqCst)),
                unix: Box::new(move || unix_clock.load(Ordering::SeqCst)),
            };
            let wake: Box<dyn Fn() + Send + Sync> = Box::new(move || {
                wake_count.fetch_add(1, Ordering::SeqCst);
            });
            let catalog = Catalog::spawn(Box::new(script), clock, wake, outbox).unwrap();
            (
                Rig {
                    catalog,
                    replies,
                    calls,
                    ms,
                    unix,
                    woken,
                },
                outside,
            )
        }

        fn queue(&self, reply: Result<CatalogAnswer, CatalogTransport>) {
            self.replies.lock().unwrap().push_back(reply);
        }

        fn paths(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn advance(&self, ms: u64) {
            self.ms.fetch_add(ms, Ordering::SeqCst);
        }

        fn get(&self, key: &str, page: usize) -> Fetched {
            self.catalog.screen(&Req::new(key, page, ""), Duration::from_secs(5))
        }
    }

    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn a_screen_is_fetched_once_and_then_served_from_ram() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("front.json")));
        let Fetched::Ready(front) = rig.get("front", 1) else {
            panic!("ready");
        };
        assert!(matches!(*front, Screen::Front(_)));
        assert!(matches!(rig.get("front", 1), Fetched::Ready(_)));
        assert_eq!(rig.paths(), vec!["/api/v1/catalog/screen?k=front&p=1".to_string()]);
        // Another page is another entry.
        rig.queue(ok(fixture!("list-books.json")));
        assert!(matches!(rig.get("new", 2), Fetched::Ready(_)));
        assert_eq!(rig.paths().len(), 2);
    }

    #[test]
    fn browse_screens_live_two_minutes_book_and_device_screens_five_seconds() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("front.json")));
        rig.queue(ok(fixture!("front.json")));
        rig.get("front", 1);
        rig.advance(119_000);
        rig.get("front", 1);
        assert_eq!(rig.paths().len(), 1);
        rig.advance(2_000);
        rig.get("front", 1);
        assert_eq!(rig.paths().len(), 2);

        let rig = Rig::new();
        for _ in 0..3 {
            rig.queue(ok(fixture!("list-device.json")));
        }
        rig.get("device", 1);
        rig.advance(4_000);
        rig.get("device", 1);
        assert_eq!(rig.paths().len(), 1);
        rig.advance(2_000);
        rig.get("device", 1);
        assert_eq!(rig.paths().len(), 2);

        let rig = Rig::new();
        // A book without a cover: one call per fetch.
        rig.queue(ok(fixture!("book-failed-retry.json")));
        rig.queue(ok(fixture!("book-failed-retry.json")));
        let key = format!("book:{}", book_id_of("book-failed-retry.json"));
        rig.get(&key, 1);
        rig.advance(5_001);
        rig.get(&key, 1);
        assert_eq!(rig.paths().len(), 2);
    }

    /// A book answer with `"cover": null`.
    fn without_cover(body: &str) -> String {
        let mut value: serde_json::Value = serde_json::from_str(body).unwrap();
        value["cover"] = serde_json::Value::Null;
        value.to_string()
    }

    fn book_id_of(name: &str) -> String {
        let body = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/catalog")
                .join(name),
        )
        .unwrap();
        let Screen::Book(book) = capi::parse_screen(body.as_bytes()).unwrap() else {
            panic!("book");
        };
        book.id
    }

    #[test]
    fn an_error_is_remembered_for_five_seconds_only() {
        let rig = Rig::new();
        rig.queue(status(404, fixture!("error-catalog-off.json"), None));
        rig.queue(ok(fixture!("front.json")));
        assert_eq!(rig.get("front", 1), Fetched::Failed(Problem::CatalogOff));
        assert_eq!(rig.get("front", 1), Fetched::Failed(Problem::CatalogOff));
        assert_eq!(rig.paths().len(), 1);
        rig.advance(5_001);
        assert!(matches!(rig.get("front", 1), Fetched::Ready(_)));
    }

    #[test]
    fn the_cache_keeps_24_screens_and_drops_the_least_recently_used() {
        let rig = Rig::new();
        for _ in 0..26 {
            rig.queue(ok(fixture!("list-books.json")));
        }
        for page in 1..=24 {
            rig.get("new", page);
        }
        // Touch page 1 so that page 2 is the oldest, then add a 25th.
        rig.get("new", 1);
        rig.get("new", 25);
        assert_eq!(rig.paths().len(), 25);
        rig.get("new", 1);
        assert_eq!(rig.paths().len(), 25, "page 1 was kept");
        rig.get("new", 2);
        assert_eq!(rig.paths().len(), 26, "page 2 was dropped");
    }

    #[test]
    fn with_offline_a_screen_can_be_shown_again_however_old_it_is_and_without_it_never() {
        let _held = statics();
        let path = outbox_file("seen");
        let rig = Rig::offline(&path);
        rig.queue(ok(fixture!("front.json")));
        rig.queue(Err(CatalogTransport::Offline));
        let front = Req::new("front", 1, "");
        assert_eq!(rig.catalog.seen_screen(&front), None);
        let Fetched::Ready(screen) = rig.get("front", 1) else {
            panic!("ready");
        };
        let when = rig.unix.fetch_add(5 * HOUR_SECS, Ordering::SeqCst);
        rig.advance(5 * 3_600_000);
        // A read that failed meanwhile, as with a line that is down.
        assert_eq!(rig.get("front", 1), Fetched::Failed(Problem::Offline));
        assert_eq!(rig.catalog.seen_screen(&front), Some((Arc::clone(&screen), when)));
        // Of this reader and this size only.
        assert_eq!(rig.catalog.seen_screen(&front.clone().for_reader(Some("5"))), None);
        assert_eq!(rig.catalog.seen_screen(&front.clone().tall(true)), None);
        assert_eq!(rig.paths().len(), 2, "looking at it asks nobody");
        // With a network it is asked for anew, also after a button.
        rig.queue(ok(fixture!("action-keep-cancelled.json")));
        rig.catalog.mutate(MutKind::Keep, ID, None, LONG);
        assert!(rig.catalog.seen_screen(&front).is_some());
        rig.queue(ok(fixture!("front.json")));
        assert!(matches!(rig.get("front", 1), Fetched::Ready(_)));
        assert_eq!(rig.paths().len(), 4);

        let rig = Rig::new();
        rig.queue(ok(fixture!("front.json")));
        rig.get("front", 1);
        assert_eq!(rig.catalog.seen_screen(&front), None);
        assert_eq!(rig.catalog.keep(ID, None), Err(CatNotice::Unknown));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    // ---- the outbox ----

    /// The ids of the first two books of a list, which have been seen.
    fn two_seen(rig: &Rig) -> [String; 2] {
        rig.queue(ok(fixture!("list-books.json")));
        assert!(matches!(rig.get("new", 1), Fetched::Ready(_)));
        let inner = rig.catalog.shared.lock();
        [inner.seen[0].id.clone(), inner.seen[1].id.clone()]
    }

    fn sends(rig: &Rig) -> Vec<String> {
        rig.paths().into_iter().filter(|path| path.contains("/delivery")).collect()
    }

    #[test]
    fn a_kept_book_survives_a_restart_and_is_sent_once_in_order_as_its_reader() {
        let _held = statics();
        let path = outbox_file("order");
        let rig = Rig::offline(&path);
        let [first, second] = two_seen(&rig);
        assert_eq!(rig.catalog.keep(&second, Some("5")), Ok(()));
        assert_eq!(rig.catalog.keep(&first, None), Ok(()));
        assert!(rig.catalog.is_kept(&first, false) && !rig.catalog.is_kept(ID, true));
        // Nothing goes out before the sync loop says so.
        assert!(sends(&rig).is_empty());
        drop(rig);

        // The Kindle was restarted; this run has seen no screen.
        let rig = Rig::offline(&path);
        let titles: Vec<String> = rig.catalog.kept().into_iter().map(|book| book.title).collect();
        assert_eq!(titles.len(), 2);
        rig.queue(ok(fixture!("action-send-queued.json")));
        rig.queue(ok(fixture!("action-send-already.json")));
        rig.catalog.send_kept();
        rig.settle(2);
        assert_eq!(
            sends(&rig),
            [
                format!("/api/v1/catalog/books/{second}/delivery?u=5"),
                format!("/api/v1/catalog/books/{first}/delivery"),
            ]
        );
        assert!(rig.catalog.kept().is_empty() && !path.exists());
        // They are on their way now, under their titles, and a sync was asked for.
        let sent = rig.catalog.sent(&|_| false);
        assert_eq!(sent.iter().map(|sent| sent.1.clone()).collect::<Vec<_>>(), titles);
        assert!(rig.catalog.is_kept(&first, true));
        assert!(rig.woken.load(Ordering::SeqCst) >= 1);
        rig.catalog.send_kept();
        assert_eq!(sends(&rig).len(), 2);
        store_pending(Vec::new());
        EXPECT_UNTIL.store(0, Ordering::SeqCst);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_book_that_is_gone_when_it_is_sent_later_leaves_the_list_and_is_told_about_once() {
        let _held = statics();
        let path = outbox_file("gone");
        let rig = Rig::offline(&path);
        let [first, second] = two_seen(&rig);
        rig.catalog.keep(&first, Some("5")).unwrap();
        rig.catalog.keep(&second, Some("5")).unwrap();
        rig.queue(status(404, fixture!("error-not-found.json"), None));
        rig.queue(status(422, fixture!("error-unsendable-drm.json"), None));
        rig.catalog.send_kept();
        rig.settle(3);
        assert!(rig.catalog.kept().is_empty());
        assert!(rig.catalog.sent(&|_| false).is_empty());
        drop(rig);

        // Also when the Kindle was restarted before anybody looked.
        let rig = Rig::offline(&path);
        assert_eq!(rig.catalog.refused(Some("6")), None, "it is its reader's news");
        let last = rig.catalog.refused(Some("5")).unwrap();
        assert_eq!((last.book.id.as_str(), last.why.as_str()), (second.as_str(), ""));
        assert_eq!(rig.catalog.tell(&second, Some("6")), None);
        assert_eq!(rig.catalog.tell(&second, Some("5")).as_deref(), Some(""));
        let other = rig.catalog.refused(Some("5")).unwrap();
        assert_eq!((other.book.id.as_str(), other.why.as_str()), (first.as_str(), "unknown"));
        assert_eq!(rig.catalog.tell(&first, Some("5")).as_deref(), Some("unknown"));
        assert_eq!(rig.catalog.refused(Some("5")), None);
        assert!(!path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_answer_that_can_change_keeps_the_book_and_stops_until_the_next_time() {
        let _held = statics();
        let path = outbox_file("later");
        for (reply, rest) in [
            (Err(CatalogTransport::Offline), 0),
            (Err(CatalogTransport::NoAnswer), 0),
            (status(503, fixture!("error-database-busy.json"), None), 0),
            (status(429, fixture!("error-send-cap.json"), None), OUTBOX_REST_MS),
            (status(429, fixture!("error-queue-full.json"), None), OUTBOX_REST_MS),
            // A hotel's login page is not Folio's no.
            (status(302, "", None), OUTBOX_REST_MS),
            (status(403, "<html>Log in</html>", None), OUTBOX_REST_MS),
            (ok("<html>Welcome</html>"), 0),
        ] {
            let _ = std::fs::remove_file(&path);
            let rig = Rig::offline(&path);
            let [first, second] = two_seen(&rig);
            rig.catalog.keep(&first, None).unwrap();
            rig.catalog.keep(&second, None).unwrap();
            let why = format!("{reply:?}");
            rig.queue(reply);
            rig.catalog.send_kept();
            rig.settle(2);
            assert_eq!(sends(&rig).len(), 1, "{why}: the second one was not tried");
            assert_eq!(rig.catalog.kept().len(), 2, "{why}");
            assert_eq!(Outbox::load(&path).books.len(), 2, "{why}");
            assert_eq!(rig.catalog.refused(None), None, "{why}");
            // The next time it goes on with the same one.
            if rest > 0 {
                rig.catalog.send_kept();
                assert!(!rig.catalog.shared.lock().send_kept, "{why}: too early");
                rig.advance(rest);
            }
            rig.queue(Err(CatalogTransport::Offline));
            rig.catalog.send_kept();
            rig.settle(3);
            assert_eq!(sends(&rig)[0], sends(&rig)[1], "{why}");
        }
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_book_that_cannot_be_written_down_is_not_promised() {
        let path = outbox_file("unwritable");
        let rig = Rig::offline(&path);
        let [first, _] = two_seen(&rig);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(rig.catalog.keep(&first, None), Err(CatNotice::Offline));
        assert!(rig.catalog.kept().is_empty());
        assert_eq!(rig.catalog.keep(ID, None), Err(CatNotice::Unknown), "never shown here");
    }

    #[test]
    fn a_query_matters_only_to_the_keys_that_take_one() {
        assert_eq!(Req::new("new", 1, "x"), Req::new("new", 1, "y"));
        assert_ne!(Req::new("search", 1, "x"), Req::new("search", 1, "y"));
        assert_eq!(Req::new("new", 0, ""), Req::new("new", 1, ""));
        assert_eq!(Req::new("new", 5000, "").page, 999);
    }

    #[test]
    fn the_latest_request_wins_and_an_equal_one_joins() {
        let (rig, entered, release) = Rig::gated();
        for _ in 0..3 {
            rig.queue(ok(fixture!("list-books.json")));
        }
        let (a, b, c) = (Req::new("new", 1, ""), Req::new("new", 2, ""), Req::new("new", 3, ""));
        assert_eq!(rig.catalog.screen(&a, Duration::ZERO), Fetched::Pending);
        assert!(entered.recv_timeout(LONG).unwrap().contains("p=1"));
        // The worker is inside A. B is asked for, then C replaces it; A again joins.
        assert_eq!(rig.catalog.screen(&b, Duration::ZERO), Fetched::Pending);
        assert_eq!(rig.catalog.screen(&c, Duration::ZERO), Fetched::Pending);
        assert_eq!(rig.catalog.screen(&a, Duration::ZERO), Fetched::Pending);
        release.send(()).unwrap();
        // A is done; C (the slot) is next; B was never called.
        let next = entered.recv_timeout(LONG).unwrap();
        assert!(next.contains("p=3"), "{next}");
        release.send(()).unwrap();
        assert!(matches!(
            rig.catalog.screen(&c, LONG),
            Fetched::Ready(_)
        ));
        let paths = rig.paths();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(paths.iter().all(|path| !path.contains("p=2")));
    }

    #[test]
    fn the_budget_is_thirty_calls_a_minute() {
        let rig = Rig::new();
        for _ in 0..40 {
            rig.queue(ok(fixture!("list-books.json")));
        }
        for page in 1..=30 {
            assert!(matches!(rig.get("new", page), Fetched::Ready(_)), "{page}");
        }
        assert_eq!(rig.get("new", 31), Fetched::Failed(Problem::Busy));
        assert_eq!(rig.paths().len(), 30, "the 31st call was not made");
        rig.advance(MINUTE_MS + 1);
        assert!(matches!(rig.get("new", 32), Fetched::Ready(_)));
        assert_eq!(rig.paths().len(), 31);
    }

    #[test]
    fn retry_after_is_honoured_on_rate_limited_and_503_and_capped() {
        for (code, body) in [
            (429, fixture!("error-rate-limited.json")),
            (503, fixture!("error-database-busy.json")),
            (429, "Retry later"),
        ] {
            let rig = Rig::new();
            rig.queue(status(code, body, Some(30)));
            rig.queue(ok(fixture!("list-books.json")));
            assert_eq!(rig.get("new", 1), Fetched::Failed(Problem::Busy));
            // Within 30 s: no call at all.
            rig.advance(29_000);
            assert_eq!(rig.get("new", 2), Fetched::Failed(Problem::Busy));
            assert_eq!(rig.paths().len(), 1, "{code}");
            rig.advance(2_000);
            assert!(matches!(rig.get("new", 3), Fetched::Ready(_)), "{code}");
            assert_eq!(rig.paths().len(), 2);
        }
        // An hour is capped at two minutes.
        let rig = Rig::new();
        rig.queue(status(429, fixture!("error-rate-limited.json"), Some(3600)));
        rig.queue(ok(fixture!("list-books.json")));
        rig.get("new", 1);
        rig.advance(119_000);
        assert_eq!(rig.get("new", 2), Fetched::Failed(Problem::Busy));
        rig.advance(2_000);
        assert!(matches!(rig.get("new", 3), Fetched::Ready(_)));
    }

    #[test]
    fn a_send_cap_does_not_freeze_browsing_even_with_a_header() {
        let _held = statics();
        let rig = Rig::new();
        rig.queue(status(429, fixture!("error-send-cap.json"), Some(3600)));
        rig.queue(ok(fixture!("list-books.json")));
        assert_eq!(
            rig.catalog.mutate(MutKind::Send, ID, None, LONG),
            Mutated::Answer(Outcome::Notice(CatNotice::Cap))
        );
        assert!(matches!(rig.get("new", 1), Fetched::Ready(_)));
        rig.queue(status(429, fixture!("error-queue-full.json"), Some(3600)));
        assert_eq!(
            rig.catalog.mutate(MutKind::Send, ID, None, LONG),
            Mutated::Answer(Outcome::Notice(CatNotice::Full))
        );
    }

    #[test]
    fn transport_failures_say_offline_or_unsure_and_change_nothing() {
        let _held = statics();
        let rig = Rig::new();
        rig.queue(Err(CatalogTransport::Offline));
        assert_eq!(rig.get("front", 1), Fetched::Failed(Problem::Offline));
        rig.queue(Err(CatalogTransport::Offline));
        assert_eq!(
            rig.catalog.mutate(MutKind::Send, ID, None, LONG),
            Mutated::Answer(Outcome::Notice(CatNotice::Offline))
        );
        rig.queue(Err(CatalogTransport::NoAnswer));
        assert_eq!(
            rig.catalog.mutate(MutKind::Send, ID, None, LONG),
            Mutated::Answer(Outcome::Notice(CatNotice::Unsure))
        );
        assert!(rig.catalog.sent(&|_| false).is_empty());
    }

    #[test]
    fn every_refusal_maps_to_its_notice() {
        let cases = [
            (422, fixture!("error-unsendable-drm.json"), Outcome::Silent),
            (429, fixture!("error-send-cap.json"), Outcome::Notice(CatNotice::Cap)),
            (429, fixture!("error-queue-full.json"), Outcome::Notice(CatNotice::Full)),
            (409, fixture!("error-removals-off.json"), Outcome::Notice(CatNotice::RmLater)),
            (409, fixture!("error-not-on-device.json"), Outcome::Notice(CatNotice::Unknown)),
            (422, fixture!("error-no-reader.json"), Outcome::Notice(CatNotice::Unknown)),
            (404, fixture!("error-not-found.json"), Outcome::Notice(CatNotice::Unknown)),
            (429, fixture!("error-rate-limited.json"), Outcome::Notice(CatNotice::Busy)),
            (503, fixture!("error-database-busy.json"), Outcome::Notice(CatNotice::Busy)),
            (404, fixture!("error-catalog-off.json"), Outcome::Notice(CatNotice::Refused)),
            (401, fixture!("error-unauthorized.json"), Outcome::Notice(CatNotice::Refused)),
            (500, "oops", Outcome::Notice(CatNotice::Busy)),
            (502, "", Outcome::Notice(CatNotice::Busy)),
            (429, "plain", Outcome::Notice(CatNotice::Busy)),
            (400, "plain", Outcome::Notice(CatNotice::Refused)),
            (404, "<html>", Outcome::Notice(CatNotice::Refused)),
            (200, "<html>captive portal</html>", Outcome::Notice(CatNotice::Unsure)),
        ];
        for (code, body, expected) in cases {
            assert_eq!(interpret(code, body.as_bytes()), expected, "{code} {body}");
        }
        for body in [
            fixture!("action-send-queued.json"),
            fixture!("action-send-already.json"),
            fixture!("action-remove-requested.json"),
            fixture!("action-keep-cancelled.json"),
            fixture!("action-claim-claimed.json"),
            fixture!("action-claim-already.json"),
        ] {
            assert_eq!(interpret(200, body.as_bytes()), Outcome::Done);
        }
    }

    // ---- reader profiles ----

    #[test]
    fn a_screen_is_asked_as_its_reader_and_never_served_to_another() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("front-reader.json")));
        rig.queue(ok(fixture!("front.json")));
        rig.queue(ok(fixture!("front-minimal.json")));
        let front = |reader: Option<&str>| {
            let req = Req::new("front", 1, "").for_reader(reader);
            match rig.catalog.screen(&req, LONG) {
                Fetched::Ready(screen) => screen,
                other => panic!("not ready: {other:?}"),
            }
        };
        let nicola = front(Some("1"));
        // The same reader again: from RAM.
        assert_eq!(front(Some("1")), nicola);
        assert_eq!(
            rig.paths(),
            vec!["/api/v1/catalog/screen?k=front&p=1&u=1".to_string()]
        );
        // Another reader, then nobody: a call each, never the first one's screen.
        let serena = front(Some("2"));
        let nobody = front(None);
        assert_ne!(serena, nicola);
        assert_ne!(nobody, nicola);
        assert_ne!(nobody, serena);
        let paths = rig.paths();
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[1], "/api/v1/catalog/screen?k=front&p=1&u=2");
        // Nobody's request is the one 0.5.0 made.
        assert_eq!(paths[2], "/api/v1/catalog/screen?k=front&p=1");
        // Switching back costs nothing: each is still held under its reader.
        assert_eq!(front(Some("1")), nicola);
        assert_eq!(front(None), nobody);
        assert_eq!(rig.paths().len(), 3);
    }

    #[test]
    fn a_reader_asks_for_notes_with_the_choice_of_whose_and_each_choice_is_a_screen_of_its_own() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("text-notes-choice.json")));
        rig.queue(ok(fixture!("text-notes.json")));
        rig.queue(ok(fixture!("text-notes.json")));
        let ask = |key: &str, reader: Option<&str>| {
            let req = Req::new(key, 1, "").for_reader(reader);
            assert!(matches!(rig.catalog.screen(&req, LONG), Fetched::Ready(_)));
        };
        ask("notes", Some("1"));
        ask("notes:all", Some("1"));
        ask("notes", None);
        // All three are in RAM now.
        ask("notes:all", Some("1"));
        assert_eq!(
            rig.paths(),
            vec![
                "/api/v1/catalog/screen?k=notes&p=1&u=1&choice=1".to_string(),
                "/api/v1/catalog/screen?k=notes%3Aall&p=1&u=1&choice=1".to_string(),
                "/api/v1/catalog/screen?k=notes&p=1".to_string(),
            ]
        );
    }

    #[test]
    fn a_full_screen_page_and_a_stock_one_never_share_an_answer() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("list-books.json")));
        rig.queue(ok(fixture!("list-foryou.json")));
        let list = |tall: bool| {
            match rig.catalog.screen(&Req::new("new", 2, "").tall(tall), LONG) {
                Fetched::Ready(screen) => screen,
                other => panic!("not ready: {other:?}"),
            }
        };
        let stock = list(false);
        let full = list(true);
        assert_ne!(stock, full);
        assert_eq!(
            rig.paths(),
            vec![
                "/api/v1/catalog/screen?k=new&p=2".to_string(),
                "/api/v1/catalog/screen?k=new&p=2&rows=9".to_string(),
            ]
        );
        // Each is served from RAM again under its own size.
        assert_eq!(list(false), stock);
        assert_eq!(list(true), full);
        assert_eq!(rig.paths().len(), 2);
    }

    #[test]
    fn an_answered_button_forgets_the_screens_of_both_sizes() {
        let _held = statics();
        for (kind, reply) in [
            (MutKind::Send, fixture!("action-send-queued.json")),
            (MutKind::Remove, fixture!("action-remove-requested.json")),
            (MutKind::Keep, fixture!("action-keep-cancelled.json")),
            (MutKind::Claim, fixture!("action-claim-claimed.json")),
        ] {
            let rig = Rig::new();
            let both = || {
                for tall in [false, true] {
                    let req = Req::new("new", 1, "").tall(tall);
                    assert!(matches!(rig.catalog.screen(&req, LONG), Fetched::Ready(_)));
                }
            };
            rig.queue(ok(fixture!("list-books.json")));
            rig.queue(ok(fixture!("list-books.json")));
            both();
            rig.queue(ok(reply));
            assert_eq!(rig.catalog.mutate(kind, ID, Some("1"), LONG), Mutated::Answer(Outcome::Done));
            rig.queue(ok(fixture!("list-books.json")));
            rig.queue(ok(fixture!("list-books.json")));
            both();
            assert_eq!(rig.paths().len(), 5, "{kind:?}: both were asked for again");
        }
    }

    #[test]
    fn a_book_page_carries_the_reader_and_its_cover_does_not() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("book-on-device-theirs.json")));
        rig.queue(status(404, fixture!("error-not-found.json"), None));
        let req = Req::new(&format!("book:{ID}"), 1, "").for_reader(Some("1"));
        assert!(matches!(rig.catalog.screen(&req, LONG), Fetched::Ready(_)));
        assert_eq!(
            rig.paths(),
            vec![
                format!("/api/v1/catalog/screen?k=book%3A{ID}&p=1&u=1"),
                format!("/api/v1/catalog/books/{ID}/cover"),
            ]
        );
    }

    #[test]
    fn a_mutation_goes_out_as_its_reader_and_a_claim_has_a_path_of_its_own() {
        let _held = statics();
        let rig = Rig::new();
        rig.queue(ok(fixture!("action-claim-claimed.json")));
        assert_eq!(
            rig.catalog.mutate(MutKind::Claim, ID, Some("1"), LONG),
            Mutated::Answer(Outcome::Done)
        );
        rig.queue(ok(fixture!("action-remove-requested.json")));
        rig.catalog.mutate(MutKind::Remove, ID, Some("2"), LONG);
        rig.queue(ok(fixture!("action-keep-cancelled.json")));
        rig.catalog.mutate(MutKind::Keep, ID, None, LONG);
        rig.queue(status(422, fixture!("error-no-reader.json"), None));
        assert_eq!(
            rig.catalog.mutate(MutKind::Claim, ID, None, LONG),
            Mutated::Answer(Outcome::Notice(CatNotice::Unknown))
        );
        assert_eq!(
            rig.paths(),
            vec![
                format!("/api/v1/catalog/books/{ID}/reader?u=1"),
                format!("/api/v1/catalog/books/{ID}/eviction?u=2"),
                format!("/api/v1/catalog/books/{ID}/eviction/cancel"),
                format!("/api/v1/catalog/books/{ID}/reader"),
            ]
        );
        // A claim sends nothing: no book is awaited because of it.
        assert!(rig.catalog.sent(&|_| false).is_empty());
    }

    #[test]
    fn a_mutation_that_got_an_answer_empties_the_cache() {
        let _held = statics();
        let rig = Rig::new();
        rig.queue(ok(fixture!("front.json")));
        rig.queue(ok(fixture!("action-send-queued.json")));
        rig.queue(ok(fixture!("front.json")));
        rig.get("front", 1);
        assert_eq!(
            rig.catalog.mutate(MutKind::Send, ID, None, LONG),
            Mutated::Answer(Outcome::Done)
        );
        assert_eq!(
            rig.paths().last().unwrap(),
            &format!("/api/v1/catalog/books/{ID}/delivery")
        );
        rig.get("front", 1);
        assert_eq!(rig.paths().len(), 3, "front was fetched again");
        // A refusal is an answer too.
        rig.queue(status(409, fixture!("error-not-on-device.json"), None));
        rig.catalog.mutate(MutKind::Keep, ID, None, LONG);
        rig.queue(ok(fixture!("front.json")));
        rig.get("front", 1);
        assert_eq!(rig.paths().len(), 5);
        // No answer at all changes nothing.
        rig.queue(Err(CatalogTransport::Offline));
        rig.catalog.mutate(MutKind::Remove, ID, None, LONG);
        rig.get("front", 1);
        assert_eq!(rig.paths().len(), 6);
        assert_eq!(rig.get("front", 1), rig.get("front", 1));
        assert_eq!(rig.paths().len(), 6);
    }

    #[test]
    fn the_three_mutations_call_their_own_paths() {
        let _held = statics();
        let rig = Rig::new();
        for kind in [MutKind::Send, MutKind::Remove, MutKind::Keep] {
            rig.queue(ok(fixture!("action-keep-already.json")));
            rig.catalog.mutate(kind, ID, None, LONG);
        }
        let paths = rig.paths();
        assert!(paths[0].ends_with("/delivery"));
        assert!(paths[1].ends_with("/eviction") && !paths[1].contains("cancel"));
        assert!(paths[2].ends_with("/eviction/cancel"));
    }

    #[test]
    fn a_mutation_outlives_the_handler_that_asked_for_it() {
        let _held = statics();
        let (rig, entered, release) = Rig::gated();
        rig.queue(ok(fixture!("list-books.json")));
        rig.queue(ok(fixture!("action-send-queued.json")));
        // Make the id of the first row "seen".
        let first = rig.catalog.screen(&Req::new("new", 1, ""), Duration::ZERO);
        assert_eq!(first, Fetched::Pending);
        entered.recv_timeout(LONG).unwrap();
        release.send(()).unwrap();
        assert!(matches!(rig.catalog.screen(&Req::new("new", 1, ""), LONG), Fetched::Ready(_)));
        let id = {
            let inner = rig.catalog.shared.lock();
            inner.seen.front().unwrap().id.clone()
        };
        assert!(rig.catalog.is_seen(&id));
        // The handler waits 50 ms and gives up; the mutation is still in the worker.
        assert_eq!(
            rig.catalog.mutate(MutKind::Send, &id, Some("5"), Duration::from_millis(50)),
            Mutated::Waiting
        );
        entered.recv_timeout(LONG).unwrap();
        // Another mutation meanwhile is refused as busy.
        assert_eq!(
            rig.catalog.mutate(MutKind::Send, &id, None, Duration::ZERO),
            Mutated::Busy
        );
        release.send(()).unwrap();
        // It completes without the handler: the book is on the sent list.
        let mut sent = Vec::new();
        for _ in 0..100 {
            sent = rig.catalog.sent(&|_| false);
            if !sent.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, id);
        assert!(!sent[0].1.is_empty() && sent[0].1 != "A book");
        assert_eq!(sent[0].2, "5", "the reader who sent it");
        assert!(rig.woken.load(Ordering::SeqCst) >= 1, "the sync loop was woken");
    }

    // ---- covers ----

    fn jpeg(len: usize) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0];
        bytes.extend(std::iter::repeat_n(7u8, len.saturating_sub(4)));
        bytes
    }

    /// The book fixture with the cover of `bytes`.
    fn book_with_cover(bytes: &[u8]) -> String {
        fixture!("book-on-device.json")
            .replace(
                "c9ed5e5fce39e7270bdd2029bacc91e4fb61bdb7136bdd9742bc3472d23cee38",
                &api::hex(&Sha256::digest(bytes)),
            )
            .replace("\"size\": 20121", &format!("\"size\": {}", bytes.len()))
    }

    fn cover_reply(bytes: Vec<u8>) -> Result<CatalogAnswer, CatalogTransport> {
        Ok(CatalogAnswer {
            status: 200,
            retry_after: None,
            body: bytes,
        })
    }

    #[test]
    fn a_book_job_is_the_screen_call_then_the_cover_call() {
        let rig = Rig::new();
        let bytes = jpeg(500);
        rig.queue(ok(&book_with_cover(&bytes)));
        rig.queue(cover_reply(bytes.clone()));
        let Fetched::Ready(_) = rig.get(&format!("book:{ID}"), 1) else {
            panic!("ready");
        };
        let paths = rig.paths();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(paths[1].ends_with(&format!("/books/{ID}/cover")));
        let sha = api::hex(&Sha256::digest(&bytes));
        assert!(rig.catalog.has_cover(ID, &sha));
        assert!(!rig.catalog.has_cover(ID, &"0".repeat(64)));
        assert_eq!(rig.catalog.cover_bytes(ID), Some(bytes));
        // The cover is in RAM: the next fetch of the page calls only the screen.
        rig.advance(5_001);
        rig.queue(ok(&book_with_cover(&jpeg(500))));
        rig.get(&format!("book:{ID}"), 1);
        assert_eq!(rig.paths().len(), 3);
    }

    #[test]
    fn a_book_without_a_cover_makes_no_cover_call() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("book-failed-retry.json")));
        let id = book_id_of("book-failed-retry.json");
        assert!(matches!(rig.get(&format!("book:{id}"), 1), Fetched::Ready(_)));
        assert_eq!(rig.paths().len(), 1);
        assert_eq!(rig.catalog.cover_bytes(&id), None);
    }

    #[test]
    fn a_failing_or_wrong_cover_is_not_an_error_and_is_not_kept() {
        let bytes = jpeg(500);
        let cases: Vec<Result<CatalogAnswer, CatalogTransport>> = vec![
            Err(CatalogTransport::NoAnswer),
            Err(CatalogTransport::Offline),
            status(404, fixture!("error-not-found.json"), None),
            // The wrong bytes (same size, other hash), the wrong size, not a JPEG.
            cover_reply(jpeg(500).into_iter().map(|b| b.wrapping_add(1)).collect()),
            cover_reply(jpeg(501)),
            cover_reply({
                let mut text = vec![b'x'; 500];
                text[0] = b'<';
                text
            }),
        ];
        for reply in cases {
            let rig = Rig::new();
            rig.queue(ok(&book_with_cover(&bytes)));
            rig.queue(reply);
            assert!(matches!(rig.get(&format!("book:{ID}"), 1), Fetched::Ready(_)));
            assert_eq!(rig.catalog.cover_bytes(ID), None);
        }
    }

    #[test]
    fn the_cover_cache_holds_16_covers_and_2_mib() {
        let mut inner = Inner::default();
        for n in 0..20 {
            inner.store_cover(&format!("{n:020x}"), &format!("{n:064x}"), vec![1; 1000]);
        }
        assert_eq!(inner.covers.len(), COVER_ENTRIES);
        assert!(!inner.has_cover(&format!("{:020x}", 0), &format!("{:064x}", 0)));
        assert!(inner.has_cover(&format!("{:020x}", 19), &format!("{:064x}", 19)));
        // The same book again replaces its cover.
        inner.store_cover(&format!("{:020x}", 19), &"f".repeat(64), vec![2; 1000]);
        assert_eq!(inner.covers.len(), COVER_ENTRIES);
        let mut big = Inner::default();
        for n in 0..16 {
            big.store_cover(&format!("{n:020x}"), "s", vec![1; MAX_COVER_FOR_TEST]);
        }
        let total: usize = big.covers.iter().map(|c| c.bytes.len()).sum();
        assert!(total <= COVER_TOTAL_BYTES && big.covers.len() <= 8, "{} covers", big.covers.len());
    }

    const MAX_COVER_FOR_TEST: usize = 256 * 1024;

    // ---- the seen set, the sent list, the removal budget ----

    #[test]
    fn the_seen_set_holds_512_ids_and_forgets_the_oldest() {
        let mut inner = Inner::default();
        for n in 0..600 {
            let body = format!(
                "{{\"ok\":true,\"v\":1,\"screen\":\"list\",\"key\":\"new\",\"title\":\"New\",\"meta\":null,\"up\":null,\"page\":1,\"pages\":1,\"total\":1,\"empty\":null,\"rows\":[{{\"t\":\"book\",\"id\":\"{n:020x}\",\"title\":\"T{n}\",\"sub\":\"\",\"state\":\"none\",\"snippet\":null}}]}}"
            );
            inner.remember(&capi::parse_screen(body.as_bytes()).unwrap());
        }
        assert_eq!(inner.seen.len(), SEEN_MAX);
        assert!(!inner.seen.iter().any(|s| s.id == format!("{:020x}", 0)));
        assert!(inner.seen.iter().any(|s| s.id == format!("{:020x}", 599)));
    }

    #[test]
    fn a_book_page_records_the_size_of_the_copy() {
        let rig = Rig::new();
        rig.queue(ok(fixture!("book-none.json")));
        let id = book_id_of("book-none.json");
        rig.get(&format!("book:{id}"), 1);
        assert!(rig.catalog.is_seen(&id));
        assert!(rig.catalog.size_of(&id).is_some());
        assert!(!rig.catalog.is_seen("ffffffffffffffffffff"));
        assert_eq!(rig.catalog.size_of("ffffffffffffffffffff"), None);
    }

    #[test]
    fn the_sent_list_holds_20_books_for_a_day_and_drops_those_that_arrived() {
        let _held = statics();
        let mut inner = Inner::default();
        let now = 1_797_000_000;
        for n in 0..25 {
            inner.push_sent(&format!("{n:020x}"), "", now);
        }
        assert_eq!(inner.sent.len(), SENT_MAX);
        assert_eq!(inner.sent[0].id, format!("{:020x}", 5));
        // Sending the same book again does not duplicate it.
        inner.push_sent(&format!("{:020x}", 24), "", now);
        assert_eq!(inner.sent.len(), SENT_MAX);
        // Arrived books leave; so do old ones.
        let gone = format!("{:020x}", 6);
        inner.prune_sent(now + 10, &|id| id == gone);
        assert_eq!(inner.sent.len(), SENT_MAX - 1);
        inner.prune_sent(now + SENT_AGE_SECS + 1, &|_| false);
        assert!(inner.sent.is_empty());
        assert_eq!(SENT_PENDING.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn expecting_holds_while_a_sent_book_has_not_arrived_and_for_twenty_minutes() {
        let _held = statics();
        let mut inner = Inner::default();
        let now = unix_now();
        EXPECT_UNTIL.store(0, Ordering::SeqCst);
        store_pending(Vec::new());
        assert!(!expecting());
        inner.push_sent(ID, "", now);
        assert!(expecting());
        assert_eq!(EXPECT_UNTIL.load(Ordering::SeqCst), now + EXPECT_SECS);
        // An empty sent list releases the hold.
        inner.prune_sent(now, &|id| id == ID);
        assert!(!expecting());
        // And so does the end of the twenty minutes.
        inner.push_sent(ID, "", now - EXPECT_SECS - 1);
        assert!(!expecting());
        store_pending(Vec::new());
        EXPECT_UNTIL.store(0, Ordering::SeqCst);
    }

    #[test]
    fn the_sync_pass_releases_the_hold_without_a_page_being_drawn() {
        let _held = statics();
        let mut inner = Inner::default();
        let now = unix_now();
        inner.push_sent(ID, "", now);
        assert!(expecting());
        // A pass that placed some other book changes nothing.
        arrived(&|id| id == "ffffffffffffffffffff");
        assert!(expecting());
        // The sent book is placed: the hold ends, no prune_sent involved.
        arrived(&|id| id == ID);
        assert!(!expecting());
        assert_eq!(SENT_PENDING.load(Ordering::SeqCst), 0);
        store_pending(Vec::new());
        EXPECT_UNTIL.store(0, Ordering::SeqCst);
    }

    #[test]
    fn the_removal_budget_is_ten_an_hour() {
        let rig = Rig::new();
        for _ in 0..10 {
            assert!(rig.catalog.take_removal());
        }
        assert!(!rig.catalog.take_removal());
        rig.unix.fetch_add(HOUR_SECS + 1, Ordering::SeqCst);
        assert!(rig.catalog.take_removal());
    }

    #[test]
    fn a_ready_book_page_wakes_the_sync_loop_at_most_every_thirty_seconds() {
        let rig = Rig::new();
        let id = book_id_of("book-queued.json");
        let key = format!("book:{id}");
        let ready = without_cover(fixture!("book-queued.json"));
        for _ in 0..3 {
            rig.queue(ok(&ready));
        }
        rig.get(&key, 1);
        assert_eq!(rig.woken.load(Ordering::SeqCst), 1);
        // Fetched again after its five seconds, but not woken again so soon.
        rig.advance(10_000);
        rig.get(&key, 1);
        assert_eq!(rig.paths().len(), 2);
        assert_eq!(rig.woken.load(Ordering::SeqCst), 1);
        rig.advance(25_000);
        rig.get(&key, 1);
        assert_eq!(rig.woken.load(Ordering::SeqCst), 2);
        // A book that is not `ready` never wakes it.
        let other = Rig::new();
        other.queue(ok(&without_cover(fixture!("book-converting.json"))));
        other.get(&format!("book:{}", book_id_of("book-converting.json")), 1);
        assert_eq!(other.woken.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_unreadable_answer_is_a_problem_not_a_screen() {
        let rig = Rig::new();
        rig.queue(ok("<html>captive portal</html>"));
        assert_eq!(rig.get("front", 1), Fetched::Failed(Problem::Unreadable));
        let rig = Rig::new();
        rig.queue(ok(&fixture!("front.json").replace("\"v\": 1", "\"v\": 2")));
        assert_eq!(rig.get("front", 1), Fetched::Failed(Problem::Newer));
        let rig = Rig::new();
        rig.queue(status(404, "<html>Not Found</html>", None));
        assert_eq!(rig.get("front", 1), Fetched::Failed(Problem::NoCatalog));
    }

    #[test]
    fn dropping_the_handle_ends_the_worker() {
        let rig = Rig::new();
        let shared = Arc::clone(&rig.catalog.shared);
        drop(rig);
        for _ in 0..100 {
            if Arc::strong_count(&shared) == 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the worker thread is still running");
    }
    // ---- the doctor's call ----

    struct OneAnswer(Result<CatalogAnswer, CatalogTransport>);

    impl Fetcher for OneAnswer {
        fn get(&mut self, path: &str, _t: u64, _c: usize) -> Result<CatalogAnswer, CatalogTransport> {
            assert!(path.contains("k=front"), "{path}");
            self.0.clone()
        }
        fn post(&mut self, _p: &str, _t: u64) -> Result<CatalogAnswer, CatalogTransport> {
            Err(CatalogTransport::NoAnswer)
        }
    }

    fn answered(status: i32, body: &str) -> Result<CatalogAnswer, CatalogTransport> {
        Ok(CatalogAnswer {
            status,
            retry_after: None,
            body: body.as_bytes().to_vec(),
        })
    }

    #[test]
    fn the_probe_tells_ok_off_no_catalog_refused_and_silent_apart() {
        let cases = [
            (answered(200, fixture!("front.json")), Probe::Ok),
            (answered(404, fixture!("error-catalog-off.json")), Probe::Off),
            (answered(404, "{}"), Probe::NoCatalog),
            (answered(401, fixture!("error-unauthorized.json")), Probe::Unauthorized),
            (Err(CatalogTransport::Offline), Probe::Unreachable),
            (answered(200, "not json"), Probe::Unreadable),
        ];
        for (answer, expected) in cases {
            assert_eq!(probe_with(&mut OneAnswer(answer)), expected);
        }
    }
}
