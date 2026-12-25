//! The part of kept.rs that talks to the sites: what waits is sent, the site's
//! list is asked for, and the documents that changed are fetched.
//!
//! Both the sync loop and a tap on a kept page send what waits. Only one of
//! them talks to a site at a time ([`Busy`]), so nothing is sent twice at once
//! and the order stays.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::de::{DeserializeSeed, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use super::{
    files, make_dir, name_of, page_file, remove, root, shelves, unix_now, write_json, write_whole,
    Doc, Edition, Kept, Shelf, CONTENTS, MAX_DOCS, META, QUEUE,
};
use crate::api::{self, SiteReply};
use crate::config::{Config, HomeLink};
use crate::home_page::valid_id;
use crate::network::{self, Network};
use crate::{device, guard, signals};

const SCHEMA: &str = "kb-reader-keep/1";

/// All copies of all links together.
const MAX_KEPT_BYTES: u64 = 20 * 1024 * 1024;
const MAX_PAGES: u32 = 5000;

const MAX_LIST_ANSWER: u64 = 256 * 1024;
/// The site sends at most 8 MB of pages; as JSON they are a little more.
const MAX_DOCUMENT_ANSWER: u64 = 12 * 1024 * 1024;
/// The answer to an action is a redirect; its body says nothing we read.
const MAX_ACTION_ANSWER: u64 = 1024;

const REQUEST_SECS: u64 = 20;
const DOCUMENT_SECS: u64 = 60;
/// How long a tap waits for the actions to go out.
const SOON: Duration = Duration::from_secs(3);

/// Between two looks at the site's list.
const REFRESH: Duration = Duration::from_secs(600);
/// The same for a site that keeps nothing: it may learn to.
const REFRESH_OTHER: Duration = Duration::from_secs(3600);
const REST_UNREACHABLE: Duration = Duration::from_secs(30);
const REST_TROUBLE: Duration = Duration::from_secs(60);
const REST_MAX: Duration = Duration::from_secs(1800);
/// The first rest of one document that did not come. Longer than `REFRESH`, so
/// the next look goes past it.
const REST_DOCUMENT: Duration = Duration::from_secs(900);
const REST_DOCUMENT_MAX: Duration = Duration::from_secs(6 * 3600);

/// The folder a copy is written into. Never in `list.json`.
const PART: &str = "part";

fn after(wait: Duration) -> Option<Instant> {
    Instant::now().checked_add(wait)
}

fn is_ahead(when: Option<Instant>) -> bool {
    when.is_some_and(|when| when > Instant::now())
}

/// What this process knows about a link's site. In memory only.
#[derive(Debug, Clone, Default)]
struct Run {
    /// Somebody is talking to the site.
    busy: bool,
    /// Nothing is asked of the site before.
    rest: Option<Instant>,
    /// The last request got no answer at all.
    unreachable: bool,
    /// How many times the site was in trouble since something went through
    /// whole. A list that comes is not enough for that.
    troubles: u32,
    /// When its list is looked at again.
    due: Option<Instant>,
    /// The documents that did not come although the site answers.
    slow: Vec<Slow>,
}

/// A version of a document that broke off, took too long, or that the site was
/// in trouble with. It rests alone: the others go on.
#[derive(Debug, Clone)]
struct Slow {
    /// As [`copy_name`] calls it.
    copy: String,
    times: u32,
    until: Option<Instant>,
}

/// `base`, twice that the next time, and so on up to `most`.
fn growing(base: Duration, times: u32, most: Duration) -> Option<Instant> {
    after(base.saturating_mul(2u32.saturating_pow(times.min(10))).min(most))
}

static RUNS: Mutex<BTreeMap<PathBuf, Run>> = Mutex::new(BTreeMap::new());

/// The right to talk to a site, until it is dropped.
struct Busy<'a>(&'a Shelf);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.run(|run| run.busy = false);
    }
}

impl Shelf {
    fn run<T>(&self, change: impl FnOnce(&mut Run) -> T) -> T {
        let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
        change(runs.entry(self.dir.clone()).or_default())
    }

    fn resting(&self) -> bool {
        self.run(|run| is_ahead(run.rest))
    }

    fn claim(&self) -> Option<Busy<'_>> {
        self.run(|run| !std::mem::replace(&mut run.busy, true)).then(|| Busy(self))
    }

    /// The answer when it is one that will not change. When there is none, or
    /// the site says "not now", the site gets a rest first.
    fn settled<'a>(&self, reply: Option<SiteReply<'a>>) -> Option<SiteReply<'a>> {
        let Some(reply) = reply else {
            self.run(|run| {
                run.unreachable = true;
                run.rest = after(REST_UNREACHABLE);
            });
            return None;
        };
        match reply.status {
            429 => {
                let secs = reply.retry_after.unwrap_or(60).clamp(1, 3600);
                self.run(|run| {
                    run.unreachable = false;
                    run.rest = after(Duration::from_secs(secs));
                });
                None
            }
            200..=407 | 409..=499 => {
                self.run(|run| {
                    run.unreachable = false;
                    run.rest = None;
                });
                Some(reply)
            }
            _ => {
                self.trouble();
                None
            }
        }
    }

    /// The site answers, but not as it should: a longer rest each time.
    fn trouble(&self) {
        self.run(|run| {
            run.unreachable = false;
            run.rest = growing(REST_TROUBLE, run.troubles, REST_MAX);
            run.troubles = run.troubles.saturating_add(1);
        });
    }

    /// Something went through whole: the next trouble is the first one.
    fn went_well(&self) {
        self.run(|run| run.troubles = 0);
    }

    fn is_slow(&self, doc: &Doc) -> bool {
        let name = copy_name(doc, &doc.rev);
        self.run(|run| run.slow.iter().any(|slow| slow.copy == name && is_ahead(slow.until)))
    }

    fn slow_down(&self, doc: &Doc) {
        let copy = copy_name(doc, &doc.rev);
        self.run(|run| {
            let known = run.slow.iter().position(|slow| slow.copy == copy);
            let times = known.map_or(0, |at| run.slow.swap_remove(at).times.saturating_add(1));
            let until = growing(REST_DOCUMENT, times, REST_DOCUMENT_MAX);
            run.slow.push(Slow { copy, times, until });
        });
    }

    /// Sends what waits, in order, until nothing does, the site wants a rest
    /// or `until` is near. True when nothing waits any more.
    fn send(&self, _busy: &Busy, until: Option<Instant>, stop: &dyn Fn() -> bool) -> bool {
        loop {
            let next = {
                let _files = files();
                self.read_queue().into_iter().next()
            };
            let Some(action) = next else {
                return true;
            };
            let secs = until.map_or(REQUEST_SECS, |until| {
                until.saturating_duration_since(Instant::now()).as_secs()
            });
            if secs == 0 || stop() {
                return false;
            }
            let (path, form) = action.form();
            let url = self.on_site(&format!("k/{}/d/{}/{path}", action.kb, action.id));
            let reply = api::ask_a_site(&url, Some(form), secs, MAX_ACTION_ANSWER, stop);
            // Left in the middle, it may have arrived; its name makes the next
            // time harmless.
            if reply.is_none() && stop() {
                return false;
            }
            let Some(reply) = self.settled(reply) else {
                return false;
            };
            if reply.status >= 400 {
                logln!(
                    "kept: link {} refused something done offline ({}); it is dropped",
                    self.number, reply.status
                );
            } else if reply.status != 303 {
                // kb answers a form it has taken with 303 and nothing else. This
                // is the page of somebody in between, a login for example.
                logln!(
                    "kept: link {} did not answer like kb ({}); what was done offline waits",
                    self.number, reply.status
                );
                self.trouble();
                return false;
            }
            self.went_well();
            let _files = files();
            let mut queue = self.read_queue();
            // A later turn may have taken its place meanwhile.
            queue.retain(|waiting| waiting.name != action.name);
            if let Err(error) = self.write_queue(&queue) {
                logln!("kept: the queue could not be stored ({})", error.kind());
                self.trouble();
                return false;
            }
        }
    }

    /// Brings the copies up to date with the site's list. `limit`: the bytes
    /// this link may use.
    fn refresh(&self, config: &Config, limit: u64, stop: &dyn Fn() -> bool) {
        self.run(|run| run.due = after(REFRESH));
        let ask_again = || self.run(|run| run.due = None);
        let url = self.on_site("keep");
        let reply = api::ask_a_site(&url, None, REQUEST_SECS, MAX_LIST_ANSWER, stop);
        if reply.is_none() && stop() {
            return ask_again();
        }
        let Some(reply) = self.settled(reply) else {
            return ask_again();
        };
        if reply.status == 404 {
            return self.refused();
        }
        let listed = (reply.status == 200).then(|| read_listed(reply.body)).flatten();
        let Some(listed) = listed else {
            if stop() {
                return ask_again();
            }
            if self.list().is_none() {
                self.run(|run| run.due = after(REFRESH_OTHER));
            }
            return;
        };
        let (wanted, mut spare) = match self.take_list(config, listed, limit) {
            Ok(plan) => plan,
            Err(error) => {
                logln!("kept: the list of link {} could not be stored ({})", self.number, error.kind());
                return;
            }
        };
        let names: Vec<String> = wanted.iter().map(|doc| copy_name(doc, &doc.rev)).collect();
        self.run(|run| run.slow.retain(|slow| names.contains(&slow.copy)));
        let (mut fetched, mut whole) = (0usize, true);
        for doc in &wanted {
            if self.is_slow(doc) {
                whole = false;
                continue;
            }
            if stop() || network::state(config) != Network::Online {
                return ask_again();
            }
            let needs = doc.needs();
            let room = needs.saturating_add(config.min_free_bytes());
            if device::free_bytes(&self.dir).is_none_or(|free| free < room) {
                logln!("kept: too little free space for new copies");
                whole = false;
                break;
            }
            match self.fetch(doc, needs.saturating_add(spare), stop) {
                Ok(bytes) => {
                    spare = spare.saturating_add(needs).saturating_sub(bytes);
                    fetched = fetched.saturating_add(1);
                }
                Err(Miss::ThisVersion) => self.change_doc(doc, |entry| {
                    entry.passed_over = Some(doc.rev.clone());
                }),
                Err(Miss::Slow) => {
                    self.slow_down(doc);
                    whole = false;
                }
                Err(Miss::Silent) => {
                    // The line may be dead, or only this document may take too
                    // long. The next look starts with another one.
                    self.slow_down(doc);
                    self.settled(None);
                    return ask_again();
                }
                Err(Miss::NotNow) => return ask_again(),
                Err(Miss::Here(kind)) => {
                    logln!("kept: a copy could not be stored ({kind})");
                    whole = false;
                    break;
                }
            }
        }
        if fetched > 0 {
            logln!("kept: {fetched} new copies of link {}", self.number);
        }
        if whole {
            self.went_well();
        }
    }

    /// The site does not know the link: it was revoked or has expired. What
    /// was kept of it goes, and it is remembered why. A site that never kept
    /// anything says the same to an address it does not know.
    fn refused(&self) {
        let _files = files();
        match self.read_list() {
            None => self.run(|run| run.due = after(REFRESH_OTHER)),
            Some(kept) if kept.refused => {}
            Some(_) => {
                let refused = Kept { refused: true, ..Kept::default() };
                if let Err(error) = self.write_list(&refused) {
                    logln!("kept: the list of link {} could not be stored ({})", self.number, error.kind());
                }
                remove(&self.dir.join(QUEUE));
                self.sweep(&refused);
                logln!("kept: link {} is no longer valid; its copies are deleted", self.number);
            }
        }
    }

    /// Stores the site's new list, drops the copies that have no place any
    /// more, and says which documents to fetch and how many bytes are spare
    /// then. A document with unsent actions stays, listed or not, and comes
    /// first; the others count from the top of the list.
    pub(super) fn take_list(&self, config: &Config, listed: Vec<Doc>, limit: u64) -> io::Result<(Vec<Doc>, u64)> {
        let _files = files();
        let queue = self.read_queue();
        let unsent = |doc: &Doc| queue.iter().any(|action| action.is_about(doc));
        let old = self.read_list().unwrap_or_default();
        let mut docs = listed;
        for doc in &mut docs {
            if let Some(was) = old.doc(&doc.kb, &doc.id) {
                doc.copy = was.copy.clone();
                doc.passed_over = was.passed_over.clone();
                // With nothing unsent the site knows it all, and he may have
                // read on elsewhere.
                doc.own = was.own.filter(|_| unsent(was));
            }
        }
        let left: Vec<Doc> = old
            .docs
            .iter()
            .filter(|was| unsent(was) && !docs.iter().any(|doc| doc.is(&was.kb, &was.id)))
            .cloned()
            .collect();
        docs.extend(left);

        let mut used = 0u64;
        let mut wanted = Vec::new();
        for first in [true, false] {
            for doc in docs.iter_mut().filter(|doc| unsent(doc) == first) {
                let edition = self.edition(doc);
                let has = edition.as_ref().map_or(0, |edition| edition.bytes);
                let stale = edition.is_none_or(|edition| edition.rev != doc.rev)
                    && doc.passed_over.as_deref() != Some(doc.rev.as_str());
                let needs = if stale { doc.needs().max(has) } else { has };
                if used.saturating_add(needs) <= limit {
                    used = used.saturating_add(needs);
                    if stale {
                        wanted.push(doc.clone());
                    }
                } else if first {
                    used = used.saturating_add(has);
                } else {
                    doc.copy = None;
                }
            }
        }
        make_dir(&root(config))?;
        make_dir(&self.dir)?;
        let kept = Kept { refused: false, chosen_size: old.chosen_size, docs };
        self.write_list(&kept)?;
        self.sweep(&kept);
        Ok((wanted, limit.saturating_sub(used)))
    }

    fn change_doc(&self, doc: &Doc, change: impl FnOnce(&mut Doc)) {
        let _files = files();
        let Some(mut kept) = self.read_list() else {
            return;
        };
        if let Some(doc) = kept.doc_mut(&doc.kb, &doc.id) {
            change(doc);
            if let Err(error) = self.write_list(&kept) {
                logln!("kept: the list of link {} could not be stored ({})", self.number, error.kind());
                return;
            }
        }
        self.sweep(&kept);
    }

    /// Fetches one document, page by page into files, and puts the copy in the
    /// place of the old one when it is complete. The bytes it takes. After
    /// `stop` nothing is written or removed any more: what is there of it is a
    /// left-over.
    fn fetch(&self, doc: &Doc, room: u64, stop: &dyn Fn() -> bool) -> Result<u64, Miss> {
        let url = self.on_site(&format!("k/{}/d/{}/keep", doc.kb, doc.id));
        let reply = match api::ask_a_site(&url, None, DOCUMENT_SECS, MAX_DOCUMENT_ANSWER, stop) {
            None if stop() => return Err(Miss::NotNow),
            None => return Err(Miss::Silent),
            Some(reply) => reply,
        };
        match reply.status {
            200 => {}
            429 => {
                self.settled(Some(reply));
                return Err(Miss::NotNow);
            }
            400..=407 | 409..=499 => return Err(Miss::ThisVersion),
            _ => return Err(Miss::Slow),
        }
        let here = |error: io::Error| Miss::Here(error.kind());
        let part = self.dir.join(PART);
        remove(&part);
        fs::create_dir(&part).map_err(here)?;
        let mut pages = PageFiles { dir: &part, room, written: 0, full: false, failed: None };
        let mut body = BufReader::new(reply.body);
        let answer = {
            let mut json = serde_json::Deserializer::from_reader(&mut body);
            Answer(&mut pages)
                .deserialize(&mut json)
                .and_then(|answer| json.end().map(|()| answer))
        };
        if stop() {
            return Err(Miss::NotNow);
        }
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                let too_long = pages.full || body.get_ref().is_full();
                let failed = pages.failed;
                remove(&part);
                return Err(match failed {
                    Some(kind) => Miss::Here(kind),
                    None if !too_long && (error.is_io() || error.is_eof()) => Miss::Slow,
                    None => Miss::ThisVersion,
                });
            }
        };
        if answer.schema != SCHEMA
            || !doc.is(&answer.kb, &answer.id)
            || answer.rev.is_empty()
            || answer.pages == 0
            || !answer.contents
        {
            remove(&part);
            return Err(Miss::ThisVersion);
        }
        let edition = Edition {
            rev: answer.rev,
            v: answer.v.unwrap_or_default(),
            pages: answer.pages,
            fetched: unix_now(),
            bytes: pages.written,
        };
        write_json(&part.join(META), &edition).map_err(here)?;
        let name = copy_name(doc, &edition.rev);
        {
            let _files = files();
            let place = self.dir.join(&name);
            remove(&place);
            fs::rename(&part, &place).map_err(here)?;
        }
        self.change_doc(doc, |entry| {
            // The document may have changed since the list was made.
            entry.rev = edition.rev.clone();
            entry.copy = Some(name);
        });
        Ok(edition.bytes)
    }
}

/// The folder of a version of a document.
fn copy_name(doc: &Doc, rev: &str) -> String {
    name_of(&format!("{}\n{}\n{rev}", doc.kb, doc.id))
}

/// Why a document was not fetched.
enum Miss {
    /// This version of it cannot be kept.
    ThisVersion,
    /// It broke off, took too long, or the site was in trouble with it.
    Slow,
    /// No answer at all.
    Silent,
    /// The site wants a pause, or the daemon does.
    NotNow,
    /// The Kindle could not store it.
    Here(io::ErrorKind),
}

// ---- the site's answers ----------------------------------------------------------------

/// The documents of `<link>/keep`; `None` when it is not that answer. What is
/// no document is left out: the ids become addresses and must be fit for it.
fn read_listed(body: impl Read) -> Option<Vec<Doc>> {
    #[derive(Deserialize)]
    struct Listed {
        schema: String,
        docs: Vec<serde_json::Value>,
    }
    let answer: Listed = serde_json::from_reader(BufReader::new(body)).ok()?;
    if answer.schema != SCHEMA {
        return None;
    }
    let mut docs: Vec<Doc> = Vec::new();
    for value in answer.docs {
        let Ok(doc) = serde_json::from_value::<Doc>(value) else {
            continue;
        };
        if docs.len() < MAX_DOCS
            && valid_id(&doc.kb)
            && valid_id(&doc.id)
            && !docs.iter().any(|known| known.is(&doc.kb, &doc.id))
        {
            docs.push(Doc {
                title: api::clean_text(&doc.title, 200),
                copy: None,
                own: None,
                passed_over: None,
                ..doc
            });
        }
    }
    Some(docs)
}

/// Where the pages of an answer go while it is read, so that no more than one
/// page of a document is ever in memory.
struct PageFiles<'a> {
    dir: &'a Path,
    room: u64,
    written: u64,
    /// It is larger than its room.
    full: bool,
    failed: Option<io::ErrorKind>,
}

impl PageFiles<'_> {
    fn put(&mut self, name: &str, html: &str) -> Result<(), &'static str> {
        let bytes = u64::try_from(html.len()).unwrap_or(u64::MAX);
        self.written = self.written.saturating_add(bytes);
        if self.written > self.room {
            self.full = true;
            return Err("too large");
        }
        write_whole(&self.dir.join(name), html.as_bytes()).map_err(|error| {
            self.failed = Some(error.kind());
            "not stored"
        })
    }
}

/// What `<document>/keep` says besides the pages.
#[derive(Default)]
struct Fetched {
    schema: String,
    kb: String,
    id: String,
    rev: String,
    v: Option<String>,
    pages: u32,
    contents: bool,
}

struct Answer<'a, 'b>(&'a mut PageFiles<'b>);

impl<'de> DeserializeSeed<'de> for Answer<'_, '_> {
    type Value = Fetched;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Fetched, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Answer<'_, '_> {
    type Value = Fetched;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a document")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fetched, A::Error> {
        let mut answer = Fetched::default();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "schema" => answer.schema = map.next_value()?,
                "kb" => answer.kb = map.next_value()?,
                "id" => answer.id = map.next_value()?,
                "rev" => answer.rev = map.next_value()?,
                "v" => answer.v = map.next_value()?,
                "contents" => {
                    let html: String = map.next_value()?;
                    self.0.put(CONTENTS, &html).map_err(A::Error::custom)?;
                    answer.contents = true;
                }
                "html" => answer.pages = map.next_value_seed(Pages(&mut *self.0))?,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(answer)
    }
}

/// The `html` of an answer: writes the pages, gives their number.
struct Pages<'a, 'b>(&'a mut PageFiles<'b>);

impl<'de> DeserializeSeed<'de> for Pages<'_, '_> {
    type Value = u32;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<u32, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Pages<'_, '_> {
    type Value = u32;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the pages of a document")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<u32, A::Error> {
        let mut count = 0u32;
        while let Some(html) = seq.next_element::<String>()? {
            count = count.saturating_add(1);
            if count > MAX_PAGES {
                return Err(A::Error::custom("too many pages"));
            }
            self.0.put(&page_file(count), &html).map_err(A::Error::custom)?;
        }
        Ok(count)
    }
}

// ---- all links -----------------------------------------------------------------------------

/// Sends what waits, then brings the copies up to date. For the sync loop,
/// while there is a network: after a pass and every 30 seconds while the
/// Kindle is awake. When nothing waits and nothing is due it reads one small
/// file per link and asks nobody.
pub fn pass(config: &Config) {
    if !network::enabled(config) {
        return;
    }
    pass_with(config, MAX_KEPT_BYTES, &|| {
        signals::stopping()
            // "Sync now" does not wait for a document; it is fetched after.
            || signals::wake_pending()
            || guard::locally_paused(config)
            || guard::userstore_check(config).is_err()
    });
}

/// The daemon starts again: what is only in memory is gone.
#[cfg(test)]
pub(super) fn restart(config: &Config) {
    let root = root(config);
    let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
    runs.retain(|dir, _| !dir.starts_with(&root));
}

/// So much time goes by.
#[cfg(test)]
pub(super) fn later(config: &Config, by: Duration) {
    let root = root(config);
    let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
    for (_, run) in runs.iter_mut().filter(|(dir, _)| dir.starts_with(&root)) {
        let slow = run.slow.iter_mut().map(|slow| &mut slow.until);
        for when in [&mut run.rest, &mut run.due].into_iter().chain(slow) {
            *when = when.and_then(|when| when.checked_sub(by));
        }
    }
}

pub(super) fn pass_with(config: &Config, total: u64, stop: &dyn Fn() -> bool) {
    if stop() {
        return;
    }
    let shelves = shelves(config);
    remove_unknown(config, &shelves);
    for shelf in &shelves {
        if stop() || network::state(config) != Network::Online {
            return;
        }
        let Some(busy) = shelf.claim().filter(|_| !shelf.resting()) else {
            continue;
        };
        if shelf.send(&busy, None, stop) && !shelf.run(|run| is_ahead(run.due)) {
            shelf.refresh(config, limit_of(shelf, &shelves, total), stop);
        }
    }
}

/// The bytes one link may use: the same share for each that keeps something,
/// and never more than the others leave.
fn limit_of(shelf: &Shelf, shelves: &[Shelf], total: u64) -> u64 {
    let _files = files();
    let others = shelves.iter().filter(|other| other.dir != shelf.dir);
    let (mut sharing, mut theirs) = (1u64, 0u64);
    for other in others.filter(|other| other.read_list().is_some_and(|kept| !kept.refused)) {
        sharing = sharing.saturating_add(1);
        theirs = theirs.saturating_add(other.stored());
    }
    let share = total.checked_div(sharing).unwrap_or(0);
    share.min(total.saturating_sub(theirs))
}

/// Once per daemon: a link that is no longer in the config leaves nothing here.
fn remove_unknown(config: &Config, shelves: &[Shelf]) {
    let root = root(config);
    let first = {
        let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
        runs.insert(root.clone(), Run::default()).is_none()
    };
    if !first {
        return;
    }
    let _files = files();
    for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
        if !shelves.iter().any(|shelf| shelf.dir == entry.path()) {
            logln!("kept: the copies of a link that is gone are deleted");
            remove(&entry.path());
        }
    }
}

/// Is the site itself the place to go now? What waits is sent first when that
/// is quick, so that the site shows his latest place. `halted`: the device
/// stands still. Then it is not even asked for its network, and the link leads
/// where it leads with the switch off.
pub fn online(config: &Config, link: &HomeLink, halted: bool) -> bool {
    if halted || !network::enabled(config) {
        return true;
    }
    if network::state(config) != Network::Online {
        return false;
    }
    let shelf = Shelf::of(config, link);
    let waits = || {
        let _files = files();
        !shelf.read_queue().is_empty()
    };
    if !shelf.resting() && waits() {
        shelf.send_soon();
    }
    // Wi-Fi without a line: the browser would only show its own error.
    !shelf.run(|run| run.unreachable && is_ahead(run.rest))
}

impl Shelf {
    fn send_soon(&self) {
        let until = after(SOON);
        while is_ahead(until) {
            if let Some(busy) = self.claim() {
                self.send(&busy, until, &|| false);
                return;
            }
            // The sync loop is talking to the site.
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
