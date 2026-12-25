//! The owner's kb documents on the Kindle for the time without a network, and
//! what he did with them meanwhile (`OFFLINE=1`).
//!
//! A link that `FULLSCREEN_LINKS` names is a kept link when its site answers
//! `<link>/keep` with the schema below. The answer says which documents he has
//! started; each one comes whole, as the pages the site would show, and is
//! stored as files. kept_page.rs shows them.
//!
//! ```text
//! <base>/kept/<link>/                  one folder per link, named by a hash
//! <base>/kept/<link>/list.json         the site's list, his own places
//! <base>/kept/<link>/queue.json        what waits to be sent, in order
//! <base>/kept/<link>/<copy>/           one version of one document
//! <base>/kept/<link>/<copy>/meta.json  what it is a copy of
//! <base>/kept/<link>/<copy>/3.html     its page 3; contents.html beside it
//! ```
//!
//! A new version is written into a folder of its own, and only then does
//! `list.json` name it. So a cut at any point leaves the old copy, and what
//! `list.json` does not name is a left-over, removed at the next chance.
//!
//! An action (a page turned, a mark, a comment, a reply) is in the queue
//! before he sees the next page. It carries the time it happened and a name of
//! its own, so the site can put it in its place and does nothing twice. It
//! leaves the queue only after an answer that will not change.
//!
//! The address of a link holds a secret. It is in no file here, in no log line
//! and in no error: [`Shelf`] has no `Debug`, and `api::ask_a_site` gives no
//! reason for a failure.
//!
//! This file has the files. kept_sync.rs talks to the sites. Two threads come
//! here, the sync loop ([`pass`]) and the one that serves Folio Home, so the
//! files are read and written under one lock, and never while a request runs.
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

use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{Config, HomeLink};
use crate::home_page::percent_encode_path;
use crate::{api, home, network};

#[path = "kept_sync.rs"]
mod sync;
pub use sync::{online, pass};

/// The site lists at most 15 documents.
const MAX_DOCS: usize = 20;
/// What waits for one link. A document has at most two turns and one mark in
/// the queue, so with this many comments there is still room for those.
const MAX_ACTIONS: usize = 200;
const MAX_WRITTEN: usize = 140;

const MAX_PAGE_BYTES: u64 = 12 * 1024 * 1024;
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;
/// The site's `bytes` counts the pages, not the contents page.
const CONTENTS_BYTES: u64 = 64 * 1024;

/// The text size the pages of the site come in.
pub const PLAIN_SIZE: u8 = 3;

const LIST: &str = "list.json";
const QUEUE: &str = "queue.json";
const META: &str = "meta.json";
const CONTENTS: &str = "contents.html";

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

// ---- what is in the files ------------------------------------------------------------

/// `list.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    /// The site no longer knows the link.
    pub refused: bool,
    /// The text size he chose here, 1 to 5.
    #[serde(skip_serializing_if = "Option::is_none")]
    chosen_size: Option<u8>,
    pub docs: Vec<Doc>,
}

impl Kept {
    pub fn size(&self) -> u8 {
        self.chosen_size.unwrap_or(PLAIN_SIZE)
    }

    pub fn doc(&self, kb: &str, id: &str) -> Option<&Doc> {
        self.docs.iter().find(|doc| doc.is(kb, id))
    }

    fn doc_mut(&mut self, kb: &str, id: &str) -> Option<&mut Doc> {
        self.docs.iter_mut().find(|doc| doc.is(kb, id))
    }
}

/// One document of the site's list, and what is here of it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Doc {
    pub kb: String,
    pub id: String,
    #[serde(default)]
    pub title: String,
    rev: String,
    #[serde(default)]
    page: u32,
    #[serde(default)]
    read: bool,
    #[serde(default)]
    bytes: u64,
    /// The folder of the copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copy: Option<String>,
    /// Where he is by what he did here; the site does not know it yet, or its
    /// list is older.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    own: Option<Place>,
    /// A version that cannot be kept (too large, or gone meanwhile), so that
    /// it is not asked for again and again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    passed_over: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// Counted from 1.
    pub page: u32,
    pub read: bool,
}

impl Doc {
    fn is(&self, kb: &str, id: &str) -> bool {
        self.kb == kb && self.id == id
    }

    /// Where he is, in a copy of so many pages.
    pub fn place(&self, pages: u32) -> Place {
        let place = self.own.unwrap_or(Place { page: self.page, read: self.read });
        Place { page: place.page.clamp(1, pages.max(1)), ..place }
    }

    /// Whether `read` is his own mark, which the kept pages do not know.
    pub fn own_mark(&self) -> Option<bool> {
        self.own.map(|own| own.read)
    }

    fn needs(&self) -> u64 {
        self.bytes.saturating_add(CONTENTS_BYTES)
    }
}

/// `meta.json`: what a folder is a copy of. Written last, so a folder that has
/// one is complete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edition {
    rev: String,
    /// The version the site's forms carry.
    #[serde(default)]
    pub v: String,
    pub pages: u32,
    /// Unix seconds.
    pub fetched: i64,
    bytes: u64,
}

/// One thing he did, waiting to be sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    kb: String,
    id: String,
    /// When it happened, in unix seconds.
    at: i64,
    /// Its own name: the site does nothing twice under one name.
    #[serde(rename = "ref")]
    name: String,
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum What {
    /// Page `from` has been read.
    Turn { from: u32, v: String },
    Mark { read: bool, from: u32 },
    /// `section`: the number of a heading, which means that heading only in
    /// the version `v` of the document.
    Comment { text: String, quote: String, section: Option<u32>, v: String },
    Reply { to: String, text: String },
}

impl What {
    /// Is it in his own words? Those are never merged with others.
    pub fn text(&self) -> Option<&str> {
        match self {
            What::Turn { .. } | What::Mark { .. } => None,
            What::Comment { text, .. } | What::Reply { text, .. } => Some(text),
        }
    }

    /// Of two marks of one document only the later one counts. Of its turns
    /// the last one says where he is, and the one from the `furthest` page how
    /// much of it he has read, or that he has finished it: those two wait. The
    /// pages of another version have other numbers, and the site would mark
    /// nothing for them.
    fn replaces(&self, older: &What, furthest: u32) -> bool {
        match (self, older) {
            (What::Turn { from, v }, What::Turn { from: old, v: old_v }) => {
                old != &furthest || old <= from || old_v != v
            }
            (What::Mark { .. }, What::Mark { .. }) => true,
            _ => false,
        }
    }

    /// The page a turn of version `v` was made on.
    fn turned(&self, v: &str) -> Option<u32> {
        match self {
            What::Turn { from, v: turned } if turned == v => Some(*from),
            _ => None,
        }
    }
}

impl Action {
    fn is_about(&self, doc: &Doc) -> bool {
        doc.is(&self.kb, &self.id)
    }

    /// The path of the site's form behind the document, and its fields.
    fn form(&self) -> (String, String) {
        let mut fields: Vec<(&str, String)> = Vec::new();
        let path = match &self.what {
            What::Turn { from, v } => {
                fields.push(("from", from.to_string()));
                fields.push(("v", v.clone()));
                "turn".to_string()
            }
            What::Mark { read, from } => {
                fields.push(("to", if *read { "read" } else { "unread" }.to_string()));
                fields.push(("from", from.to_string()));
                "mark".to_string()
            }
            What::Comment { text, quote, section, v } => {
                if let Some(section) = section {
                    fields.push(("s", section.to_string()));
                    fields.push(("v", v.clone()));
                }
                fields.push(("quote", quote.clone()));
                fields.push(("text", text.clone()));
                "comment".to_string()
            }
            What::Reply { to, text } => {
                fields.push(("text", text.clone()));
                format!("comment/{to}/reply")
            }
        };
        fields.push(("at", self.at.to_string()));
        fields.push(("ref", self.name.clone()));
        let body: Vec<String> = fields
            .iter()
            .map(|(key, value)| format!("{key}={}", percent_encode_path(value.as_bytes())))
            .collect();
        (path, body.join("&"))
    }
}

// ---- the files ---------------------------------------------------------------------------

static FILES: Mutex<()> = Mutex::new(());

/// Held while files are read or written, never while a request runs.
fn files() -> MutexGuard<'static, ()> {
    FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_text(path: &Path) -> Option<String> {
    let mut text = String::new();
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?
        .take(MAX_PAGE_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    serde_json::from_reader(BufReader::new(file.take(MAX_JSON_BYTES))).ok()
}

fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = crate::state::create_nofollow(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Written beside its place and renamed: the old file or the new one, never
/// half of one.
fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let part = path.with_extension("json.tmp");
    write_whole(&part, &serde_json::to_vec(value)?)?;
    fs::rename(&part, path)
}

fn make_dir(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}

fn remove(path: &Path) {
    let gone = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(_) => return,
    };
    if let Err(error) = gone {
        logln!("kept: a left-over could not be removed ({})", error.kind());
    }
}

/// `<base>/kept`. The base directory itself is never made here.
fn root(config: &Config) -> PathBuf {
    config.base_dir.join("kept")
}

/// 16 hex characters that name `text` in the file system without saying it.
fn name_of(text: &str) -> String {
    api::hex(&Sha256::digest(text.as_bytes())).chars().take(16).collect()
}

// ---- one link ----------------------------------------------------------------------------

/// What is kept of one link. No `Debug`: `site` is a secret.
pub struct Shelf {
    dir: PathBuf,
    /// The address of the link without a query and without a last slash.
    site: String,
    number: usize,
}

/// Why a thing he did could not be kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unkept {
    /// Too much waits already.
    Full,
    Failed,
}

/// A kept document with all a page about it needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Open {
    pub doc: Doc,
    pub edition: Edition,
    /// The text size, 1 to 5.
    pub size: u8,
    /// What waits to be sent of this document, oldest first.
    pub waiting: Vec<Action>,
}

impl Open {
    pub fn place(&self) -> Place {
        self.doc.place(self.edition.pages)
    }
}

impl Shelf {
    pub fn of(config: &Config, link: &HomeLink) -> Shelf {
        let site = link.url.split(['?', '#']).next().unwrap_or_default();
        let site = site.trim_end_matches('/').to_string();
        Shelf { dir: root(config).join(name_of(&site)), site, number: link.number }
    }

    /// The address of a page of the site; `tail` has no slash in front.
    pub fn on_site(&self, tail: &str) -> String {
        format!("{}/{tail}", self.site)
    }

    // -- the files; the caller holds the lock

    fn read_list(&self) -> Option<Kept> {
        read_json(&self.dir.join(LIST))
    }

    fn write_list(&self, kept: &Kept) -> io::Result<()> {
        write_json(&self.dir.join(LIST), kept)
    }

    fn read_queue(&self) -> Vec<Action> {
        read_json(&self.dir.join(QUEUE)).unwrap_or_default()
    }

    fn write_queue(&self, queue: &[Action]) -> io::Result<()> {
        write_json(&self.dir.join(QUEUE), &queue)
    }

    fn edition(&self, doc: &Doc) -> Option<Edition> {
        read_json(&self.copy_dir(doc)?.join(META))
    }

    /// `list.json` is a file on the userstore: a name in it that is not one of
    /// ours leads nowhere.
    fn copy_dir(&self, doc: &Doc) -> Option<PathBuf> {
        let name = doc.copy.as_deref()?;
        let ours = name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
        ours.then(|| self.dir.join(name))
    }

    /// Removes what `kept` does not name: old versions, documents that are no
    /// longer listed, and what an interrupted write left.
    fn sweep(&self, kept: &Kept) {
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let named = name == LIST
                || name == QUEUE
                || kept.docs.iter().any(|doc| doc.copy.as_deref().is_some_and(|copy| name == copy));
            if !named {
                remove(&entry.path());
            }
        }
    }

    /// The bytes of all copies of this link.
    fn stored(&self) -> u64 {
        let docs = self.read_list().unwrap_or_default().docs;
        docs.iter()
            .filter_map(|doc| self.edition(doc))
            .fold(0u64, |sum, edition| sum.saturating_add(edition.bytes))
    }

    // -- for the pages

    pub fn list(&self) -> Option<Kept> {
        let _files = files();
        self.read_list()
    }

    /// The documents that have a copy, in the site's order.
    pub fn documents(&self) -> Vec<(Doc, Edition)> {
        let _files = files();
        let docs = self.read_list().unwrap_or_default().docs;
        docs.into_iter()
            .filter_map(|doc| self.edition(&doc).map(|edition| (doc, edition)))
            .collect()
    }

    /// Actions of this link that wait to be sent.
    pub fn waiting(&self) -> usize {
        let _files = files();
        self.read_queue().len()
    }

    /// The kept document `id` of `kb`. Both come from a request, so they are
    /// only ever compared with the list.
    pub fn open(&self, kb: &str, id: &str) -> Option<Open> {
        let _files = files();
        let kept = self.read_list()?;
        let doc = kept.doc(kb, id)?.clone();
        let edition = self.edition(&doc)?;
        let mut waiting = self.read_queue();
        waiting.retain(|action| action.is_about(&doc));
        Some(Open { doc, edition, size: kept.size(), waiting })
    }

    /// A page of the copy; `None`: the page with the contents.
    pub fn text(&self, open: &Open, page: Option<u32>) -> Option<String> {
        let _files = files();
        let name = page.map_or_else(|| CONTENTS.to_string(), page_file);
        read_text(&self.copy_dir(&open.doc)?.join(name))
    }

    pub fn set_size(&self, size: u8) {
        let _files = files();
        if let Some(mut kept) = self.read_list() {
            kept.chosen_size = Some(size);
            if let Err(error) = self.write_list(&kept) {
                logln!("kept: the text size could not be stored ({})", error.kind());
            }
        }
    }

    /// Keeps something he did, to be sent later, and moves his place here.
    pub fn record(&self, open: &Open, what: What) -> Result<(), Unkept> {
        let name = home::random_token().map_err(|_| Unkept::Failed)?.chars().take(32).collect();
        let _files = files();
        let mut kept = self.read_list().ok_or(Unkept::Failed)?;
        let doc = kept.doc_mut(&open.doc.kb, &open.doc.id).ok_or(Unkept::Failed)?;
        let mut queue = self.read_queue();
        let v = match &what {
            What::Turn { v, .. } => v.as_str(),
            _ => "",
        };
        let turns = queue.iter().filter(|older| older.is_about(doc));
        let furthest = turns.filter_map(|older| older.what.turned(v)).max().unwrap_or(0);
        queue.retain(|older| !(older.is_about(doc) && what.replaces(&older.what, furthest)));
        let limit = if what.text().is_some() { MAX_WRITTEN } else { MAX_ACTIONS };
        if queue.len() >= limit {
            return Err(Unkept::Full);
        }
        let was = doc.place(open.edition.pages);
        match &what {
            What::Turn { from, .. } if *from >= open.edition.pages => {
                doc.own = Some(Place { page: open.edition.pages, read: true });
            }
            What::Turn { from, .. } => {
                doc.own = Some(Place { page: from.saturating_add(1), ..was });
            }
            What::Mark { read, .. } => doc.own = Some(Place { read: *read, ..was }),
            What::Comment { .. } | What::Reply { .. } => {}
        }
        queue.push(Action {
            kb: doc.kb.clone(),
            id: doc.id.clone(),
            at: unix_now(),
            name,
            what,
        });
        // The queue first: a place without its action would be lost work, and
        // an action without the place is still sent.
        self.write_queue(&queue).map_err(|error| {
            logln!("kept: something he did could not be stored ({})", error.kind());
            Unkept::Failed
        })?;
        if let Err(error) = self.write_list(&kept) {
            logln!("kept: his place could not be stored ({})", error.kind());
        }
        Ok(())
    }
}

fn page_file(page: u32) -> String {
    format!("{page}.html")
}

// ---- all links -----------------------------------------------------------------------------

/// The links whose sites are shown inside a page of ours: only those can show
/// their copies there.
fn shelves(config: &Config) -> Vec<Shelf> {
    config
        .home_links
        .iter()
        .filter(|link| link.frame.is_some())
        .map(|link| Shelf::of(config, link))
        .collect()
}

/// Actions that wait to be sent, over all links.
pub fn waiting(config: &Config) -> usize {
    if !network::enabled(config) {
        return 0;
    }
    let _files = files();
    shelves(config)
        .iter()
        .fold(0usize, |sum, shelf| sum.saturating_add(shelf.read_queue().len()))
}

/// Does the site no longer know the link?
pub fn refused(config: &Config, link: &HomeLink) -> bool {
    network::enabled(config) && Shelf::of(config, link).list().is_some_and(|kept| kept.refused)
}

/// Where link `number` leads without a network, as a path on kindled's own
/// origin below `/<token>/`; `None` when nothing is kept for it.
pub fn start(config: &Config, number: usize) -> Option<String> {
    let link = config.home_link(number).filter(|_| network::enabled(config))?;
    (!Shelf::of(config, link).documents().is_empty()).then(|| format!("kept/{number}/"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::sync::{later, pass_with, restart};
    use super::*;
    use crate::network::{pretend, Network};
    use crate::signals;
    use std::collections::{HashMap, VecDeque};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// The part of the link's address that must never be seen anywhere.
    pub const SECRET: &str = "c0ffee5ecret0fserena";
    pub const VERSION: &str = "1a2b3c4d";

    /// A document of the site.
    #[derive(Clone)]
    pub struct Paper {
        pub id: &'static str,
        pub title: &'static str,
        pub rev: &'static str,
        pub pages: u32,
        pub page: u32,
        /// Letters more on its first page.
        pub weight: usize,
    }

    pub const FARO: Paper =
        Paper { id: "0123456789ab", title: "Il faro", rev: "r1", pages: 21, page: 3, weight: 0 };
    pub const TIDES: Paper =
        Paper { id: "ba9876543210", title: "Tides & moons", rev: "r1", pages: 2, page: 2, weight: 0 };

    impl Paper {
        /// The version its forms carry.
        fn v(&self) -> &'static str {
            if self.rev == "r1" { VERSION } else { "9f8e7d6c" }
        }

        /// A page as the site draws it, with the markup kindled looks for.
        pub fn html(&self, page: u32) -> String {
            let document = format!("../../../k/books/d/{}", self.id);
            let next = if page == self.pages { "Finished" } else { "Next" };
            let more = "x".repeat(if page == 1 { self.weight } else { 0 });
            let v = self.v();
            format!(
                r##"<!doctype html>
<html lang="en" class="f3">
<head>
<meta charset="utf-8">
<meta name="referrer" content="no-referrer">
<title>Page</title>
<style>body{{margin:0}}</style>
</head>
<body>
<nav><a href="../../../">Home</a></nav>
<p class="pl">Page {page} of {pages}</p>
<div class="doc"><p>{rev} of {id}, page {page}.{more}</p>
<p class="hc"><a href="{document}/comments?s={page}#kbr-comment-form">Comment here</a></p></div>
<div class="turn"><form class="nx" method="post" action="{document}/turn"><input type="hidden" name="from" value="{page}"><input type="hidden" name="v" value="{v}"><button type="submit">{next}</button></form></div>
<div class="mark"><form method="post" action="{document}/mark"><input type="hidden" name="to" value="read"><input type="hidden" name="from" value="{page}"><button type="submit">Mark as read</button></form></div>
<div class="vw end" id="kbr-view"><span class="cur s3" aria-current="true" aria-label="Text size 3 of 5 (current)">A</span></div>
</body>
</html>
"##,
                pages = self.pages,
                rev = self.rev,
                id = self.id,
            )
        }

        fn listed(&self) -> serde_json::Value {
            let bytes: usize = (1..=self.pages).map(|page| self.html(page).len()).sum();
            serde_json::json!({
                "kb": "books", "id": self.id, "title": self.title, "rev": self.rev,
                "pages": self.pages, "page": self.page, "read": false, "bytes": bytes
            })
        }

        fn whole(&self) -> serde_json::Value {
            let html: Vec<String> = (1..=self.pages).map(|page| self.html(page)).collect();
            serde_json::json!({
                "schema": "kb-reader-keep/1", "kb": "books", "id": self.id, "title": self.title,
                "rev": self.rev, "v": self.v(), "page": self.page,
                "contents": format!("<html lang=\"en\" class=\"f3\"><body>Contents of {}</body></html>", self.id),
                "html": html
            })
        }
    }

    #[derive(Default)]
    struct Script {
        /// The answer to `/keep`: a status other than 200, or this body.
        status: Option<&'static str>,
        list: serde_json::Value,
        documents: HashMap<String, serde_json::Value>,
        /// The answers to the next forms, then 303. Empty: the line goes dead.
        answers: VecDeque<&'static str>,
        /// The document with this id is in trouble; none: every one.
        sick: Option<&'static str>,
        /// Its answer: a status other than 200.
        trouble: Option<&'static str>,
        /// Its answer breaks off after so many bytes.
        cut: Option<usize>,
        /// Its answer stops in the middle while this holds.
        stalled: bool,
        seen: Vec<String>,
    }

    /// The site behind the link.
    #[derive(Clone)]
    pub struct Site(Arc<Mutex<Script>>);

    impl Site {
        fn start() -> (Site, u16) {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let site = Site(Arc::default());
            let serving = site.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    serving.serve(stream);
                }
            });
            (site, port)
        }

        fn serve(&self, mut stream: TcpStream) {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    return;
                }
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            // Nothing of ours is told, and no other site is named.
            let lower = head.to_ascii_lowercase();
            assert!(!lower.contains("x-api-token") && !lower.contains("\r\norigin:"), "{head}");
            let length = lower
                .split("content-length: ")
                .nth(1)
                .map_or(0, |rest| rest.split("\r\n").next().unwrap().parse().unwrap());
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).unwrap();
            let mut words = head.split(' ');
            let (method, path) = (words.next().unwrap(), words.next().unwrap());
            let path = path.strip_prefix(&format!("/r/{SECRET}/")).expect("behind the link");

            let mut script = self.0.lock().unwrap();
            let sick = path != "keep" && script.sick.is_none_or(|id| path.contains(id));
            script.seen.push(
                format!("{method} {path} {}", String::from_utf8(body).unwrap()).trim_end().to_string(),
            );
            let (line, body) = match (method, path.strip_suffix("/keep")) {
                ("POST", _) => (script.answers.pop_front().unwrap_or("303 See Other"), String::new()),
                (_, None) if path == "keep" => {
                    (script.status.unwrap_or("200 OK"), script.list.to_string())
                }
                (_, Some(document)) => match script.documents.get(document) {
                    Some(document) => {
                        (script.trouble.filter(|_| sick).unwrap_or("200 OK"), document.to_string())
                    }
                    None => ("404 Not Found", String::new()),
                },
                (_, None) => ("404 Not Found", String::new()),
            };
            if line.is_empty() {
                return;
            }
            let _ = write!(
                stream,
                "HTTP/1.1 {line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let end = script.cut.filter(|_| sick).unwrap_or(body.len()).min(body.len());
            let half = if sick && script.stalled { end / 2 } else { end };
            drop(script);
            let _ = stream.write_all(&body.as_bytes()[..half]);
            while half < end && self.0.lock().unwrap().stalled {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = stream.write_all(&body.as_bytes()[half..end]);
        }

        fn with(&self, change: impl FnOnce(&mut Script)) {
            change(&mut self.0.lock().unwrap());
        }

        pub fn offers(&self, papers: &[Paper]) {
            self.with(|script| {
                script.status = None;
                script.list = serde_json::json!({
                    "schema": "kb-reader-keep/1",
                    "docs": papers.iter().map(Paper::listed).collect::<Vec<_>>()
                });
                for paper in papers {
                    script.documents.insert(format!("k/books/d/{}", paper.id), paper.whole());
                }
            });
        }

        pub fn answers(&self, lines: &[&'static str]) {
            self.with(|script| script.answers = lines.iter().copied().collect());
        }

        pub fn says(&self, status: &'static str) {
            self.with(|script| script.status = Some(status));
        }

        /// What it was asked since the last look.
        pub fn seen(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap().seen)
        }
    }

    /// A form as the site got it, without its time and name, which are
    /// checked here.
    pub fn sent(line: &str) -> (String, String) {
        let (form, name) = line.rsplit_once("&ref=").expect("a name");
        assert_eq!(name.len(), 32, "{line}");
        assert!(name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()), "{line}");
        let (form, at) = form.rsplit_once("&at=").expect("a time");
        assert!((0..60).contains(&(unix_now() - at.parse::<i64>().unwrap())), "{line}");
        (form.to_string(), name.to_string())
    }

    /// Serena's Kindle, with one link to her documents.
    pub struct Kindle {
        root: PathBuf,
        pub config: Config,
        pub site: Site,
    }

    impl Kindle {
        pub fn new(tag: &str) -> Kindle {
            Kindle::below(&std::env::temp_dir(), tag)
        }

        fn below(dir: &Path, tag: &str) -> Kindle {
            let root = dir.join(format!("kindled-kept-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let (site, port) = Site::start();
            let mut config = Config::defaults("http://127.0.0.1:1", &root, &root.join("docs"));
            (config.home, config.lipc, config.offline) = (true, true, true);
            config.min_free_mb = 0;
            config.api_token = "folio-token".into();
            config.home_links = vec![HomeLink {
                frame: Some("https://kb.example".into()),
                ..HomeLink::plain(1, "Knowledge base", &format!("http://127.0.0.1:{port}/r/{SECRET}/"))
            }];
            pretend(Some(Network::Online));
            Kindle { root, config, site }
        }

        /// One that has fetched `papers`.
        pub fn with(tag: &str, papers: &[Paper]) -> Kindle {
            let kindle = Kindle::new(tag);
            kindle.site.offers(papers);
            kindle.pass();
            kindle.site.seen();
            kindle
        }

        pub fn link(&self) -> &HomeLink {
            &self.config.home_links[0]
        }

        pub fn shelf(&self) -> Shelf {
            Shelf::of(&self.config, self.link())
        }

        /// The sync loop comes by, with a network.
        pub fn pass(&self) {
            self.pass_within(MAX_KEPT);
        }

        fn pass_within(&self, total: u64) {
            pretend(Some(Network::Online));
            pass_with(&self.config, total, &|| false);
        }

        /// The daemon starts again, and with it the wait for the next look.
        pub fn restart(&self) {
            restart(&self.config);
        }

        fn later(&self, minutes: u64) {
            later(&self.config, Duration::from_secs(minutes * 60));
        }

        /// The titles that are kept, with their version.
        fn copies(&self) -> Vec<(String, String)> {
            let documents = self.shelf().documents();
            documents.into_iter().map(|(doc, edition)| (doc.title, edition.rev)).collect()
        }

        fn folders(&self) -> usize {
            let entries = fs::read_dir(self.shelf().dir).unwrap().flatten();
            entries.filter(|entry| entry.path().is_dir()).count()
        }

        fn does(&self, paper: &Paper, what: What) -> Result<(), Unkept> {
            let shelf = self.shelf();
            shelf.record(&shelf.open("books", paper.id).unwrap(), what)
        }

        fn writes(&self, paper: &Paper, text: &str) -> Result<(), Unkept> {
            let (text, quote) = (text.to_string(), String::new());
            self.does(paper, What::Comment { text, quote, section: None, v: String::new() })
        }
    }

    impl Drop for Kindle {
        fn drop(&mut self) {
            pretend(None);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    const MAX_KEPT: u64 = 20 * 1024 * 1024;

    fn turn(from: u32) -> What {
        What::Turn { from, v: VERSION.into() }
    }

    fn names(copies: &[(String, String)]) -> Vec<&str> {
        copies.iter().map(|(title, _)| title.as_str()).collect()
    }

    /// Puts copies of `papers` on a Kindle that has never seen a network.
    pub fn stock(config: &Config, link: &HomeLink, papers: &[Paper]) {
        let shelf = Shelf::of(config, link);
        fs::create_dir_all(&shelf.dir).unwrap();
        let mut kept = Kept::default();
        for paper in papers {
            let mut doc: Doc = serde_json::from_value(paper.listed()).unwrap();
            let name = name_of(paper.id);
            let dir = shelf.dir.join(&name);
            fs::create_dir_all(&dir).unwrap();
            for page in 1..=paper.pages {
                fs::write(dir.join(page_file(page)), paper.html(page)).unwrap();
            }
            let edition = Edition {
                rev: paper.rev.into(),
                v: VERSION.into(),
                pages: paper.pages,
                fetched: unix_now(),
                bytes: 1000,
            };
            write_json(&dir.join(META), &edition).unwrap();
            doc.copy = Some(name);
            kept.docs.push(doc);
        }
        shelf.write_list(&kept).unwrap();
    }

    // ---- what is kept ----

    #[test]
    fn what_she_has_started_is_fetched_whole_and_an_unchanged_document_only_once() {
        let kindle = Kindle::new("fetch");
        kindle.site.offers(&[FARO, TIDES]);
        kindle.pass();
        assert_eq!(names(&kindle.copies()), ["Il faro", "Tides & moons"]);
        let keep = |paper: &Paper| format!("GET k/books/d/{}/keep", paper.id);
        assert_eq!(kindle.site.seen(), ["GET keep".to_string(), keep(&FARO), keep(&TIDES)]);
        let shelf = kindle.shelf();
        let open = shelf.open("books", FARO.id).unwrap();
        assert_eq!((open.edition.pages, open.place()), (21, Place { page: 3, read: false }));
        for page in [1, 21] {
            assert_eq!(shelf.text(&open, Some(page)).unwrap(), FARO.html(page));
        }
        assert!(shelf.text(&open, None).unwrap().contains("Contents of"));

        // The next tick asks nobody; after ten minutes only the list.
        kindle.pass();
        assert!(kindle.site.seen().is_empty());
        kindle.restart();
        kindle.pass();
        assert_eq!(kindle.site.seen(), ["GET keep"]);

        // A new version takes the place of the old one, which goes.
        kindle.site.offers(&[FARO, Paper { rev: "r2", pages: 1, page: 9, ..TIDES }]);
        kindle.restart();
        kindle.pass();
        assert_eq!(kindle.site.seen(), ["GET keep".to_string(), keep(&TIDES)]);
        assert_eq!(kindle.copies()[1].1, "r2");
        let open = shelf.open("books", TIDES.id).unwrap();
        assert_eq!(open.place().page, 1, "never past the end");
        assert!(shelf.text(&open, Some(1)).unwrap().contains("r2 of"));
        assert_eq!(kindle.folders(), 2);

        // And what is no longer listed goes too.
        kindle.site.offers(&[TIDES]);
        kindle.restart();
        kindle.pass();
        assert_eq!((names(&kindle.copies()), kindle.folders()), (vec!["Tides & moons"], 1));
    }

    #[test]
    fn a_site_that_keeps_nothing_leaves_nothing_here_and_strange_answers_change_nothing() {
        let kindle = Kindle::new("strange");
        for status in [Some("404 Not Found"), Some("200 OK")] {
            kindle.site.with(|script| script.status = status);
            kindle.pass();
            kindle.restart();
        }
        assert!(!root(&kindle.config).exists());
        assert_eq!(start(&kindle.config, 1), None);

        kindle.site.offers(&[FARO]);
        kindle.pass();
        assert_eq!(start(&kindle.config, 1).as_deref(), Some("kept/1/"));
        for status in ["500 Internal Server Error", "302 Found", "403 Forbidden", "429 Too Many Requests"] {
            kindle.site.says(status);
            kindle.restart();
            kindle.pass();
            assert_eq!(names(&kindle.copies()), ["Il faro"], "{status}");
        }
        kindle.site.offers(&[]);
        kindle.site.with(|script| script.list["schema"] = "kb-reader-keep/2".into());
        kindle.restart();
        kindle.pass();
        assert_eq!(names(&kindle.copies()), ["Il faro"]);
    }

    #[test]
    fn a_link_that_was_revoked_takes_its_copies_and_what_waited_with_it() {
        let kindle = Kindle::with("revoked", &[FARO]);
        kindle.site.says("404 Not Found");
        kindle.restart();
        kindle.pass();
        assert!(refused(&kindle.config, kindle.link()));
        assert_eq!((start(&kindle.config, 1), kindle.folders()), (None, 0));
        assert!(!kindle.shelf().dir.join(QUEUE).exists());
        // Also after a restart, and until the site knows it again.
        kindle.restart();
        kindle.pass();
        assert!(refused(&kindle.config, kindle.link()));
        kindle.site.offers(&[FARO]);
        kindle.restart();
        kindle.pass();
        assert!(!refused(&kindle.config, kindle.link()));
        assert_eq!(names(&kindle.copies()), ["Il faro"]);
    }

    #[test]
    fn a_copy_that_breaks_off_leaves_the_old_one_and_no_rest() {
        let kindle = Kindle::with("cut", &[FARO]);
        kindle.site.offers(&[Paper { rev: "r2", ..FARO }]);
        kindle.site.with(|script| script.cut = Some(9000));
        kindle.restart();
        kindle.pass();
        assert_eq!(kindle.copies()[0].1, "r1");
        assert_eq!(kindle.folders(), 1);
        let shelf = kindle.shelf();
        assert_eq!(shelf.text(&shelf.open("books", FARO.id).unwrap(), Some(21)).unwrap(), FARO.html(21));

        // A cut of the power leaves more behind; the next look clears it.
        let left = shelf.dir.join("part");
        fs::create_dir(&left).unwrap();
        fs::write(left.join("1.html"), b"half").unwrap();
        fs::write(shelf.dir.join("list.json.tmp"), b"{").unwrap();
        kindle.site.with(|script| script.cut = None);
        kindle.restart();
        kindle.pass();
        assert_eq!((kindle.copies()[0].1.as_str(), kindle.folders()), ("r2", 1));
        assert!(!shelf.dir.join("list.json.tmp").exists());
    }

    #[test]
    fn a_document_that_does_not_come_rests_ever_longer_and_the_others_go_on() {
        let keep = |paper: &Paper| format!("GET k/books/d/{}/keep", paper.id);
        for (tag, trouble, cut) in [
            ("slow-cut", None, Some(9000)),
            ("slow-504", Some("504 Gateway Timeout"), None),
            ("slow-302", Some("302 Found"), None),
        ] {
            let kindle = Kindle::new(tag);
            kindle.site.offers(&[FARO, TIDES]);
            kindle.site.with(|script| {
                (script.sick, script.trouble, script.cut) = (Some(FARO.id), trouble, cut);
            });
            kindle.pass();
            assert_eq!(names(&kindle.copies()), ["Tides & moons"], "{tag}");
            assert_eq!(kindle.site.seen(), ["GET keep".to_string(), keep(&FARO), keep(&TIDES)]);
            // The list is looked at every ten minutes, and the one that did
            // not come is asked for ever more seldom.
            let mut asked = Vec::new();
            for minutes in (10..=130).step_by(10) {
                kindle.pass();
                assert!(kindle.site.seen().is_empty(), "{tag}: every half minute");
                kindle.later(10);
                kindle.pass();
                let seen = kindle.site.seen();
                assert_eq!(seen[0], "GET keep");
                if seen.len() > 1 {
                    assert_eq!(seen[1..], [keep(&FARO)]);
                    asked.push(minutes);
                }
            }
            assert_eq!(asked, [20, 50, 110], "{tag}");
            // A new version starts anew.
            kindle.site.with(|script| (script.trouble, script.cut) = (None, None));
            kindle.site.offers(&[Paper { rev: "r2", ..FARO }, TIDES]);
            kindle.later(10);
            kindle.pass();
            assert_eq!(names(&kindle.copies()), ["Il faro", "Tides & moons"], "{tag}");
        }
    }

    #[test]
    fn a_site_in_trouble_rests_longer_each_time_until_something_goes_through() {
        let kindle = Kindle::with("troubles", &[FARO]);
        let trouble = ["500 Internal Server Error"];
        let rest = || {
            for minutes in 1..100 {
                kindle.later(1);
                kindle.site.answers(&trouble);
                kindle.pass();
                if !kindle.site.seen().is_empty() {
                    return minutes;
                }
            }
            panic!("never asked again");
        };
        let fails = |text: &str| {
            kindle.writes(&FARO, text).unwrap();
            kindle.site.answers(&trouble);
            kindle.pass();
            assert_eq!(kindle.site.seen().len(), 1);
        };
        fails("One");
        assert_eq!([rest(), rest(), rest()], [1, 2, 4]);
        kindle.later(60);
        kindle.site.answers(&[]);
        kindle.pass();
        assert_eq!(waiting(&kindle.config), 0);
        kindle.site.seen();
        fails("Two");
        assert_eq!(rest(), 1);
    }

    #[test]
    fn a_stop_in_the_middle_of_a_document_is_obeyed_at_once_and_held_against_nobody() {
        let kindle = Kindle::new("stalled");
        kindle.site.offers(&[FARO]);
        kindle.site.with(|script| script.stalled = true);
        let began = Instant::now();
        let paused = || began.elapsed() > Duration::from_millis(400);
        pass_with(&kindle.config, MAX_KEPT, &paused);
        assert!(began.elapsed() < Duration::from_millis(1400), "{:?}", began.elapsed());
        assert!(kindle.copies().is_empty());
        assert_eq!(kindle.site.seen().len(), 2);
        // Nothing more is written, also when the rest arrives after all.
        let mut before = Vec::new();
        look(&root(&kindle.config), &mut before);
        kindle.site.with(|script| script.stalled = false);
        std::thread::sleep(Duration::from_millis(100));
        let mut after = Vec::new();
        look(&root(&kindle.config), &mut after);
        assert_eq!(after, before);
        // The next time it comes, without a rest.
        kindle.pass();
        assert_eq!((names(&kindle.copies()), kindle.folders()), (vec!["Il faro"], 1));
    }

    #[test]
    fn a_device_that_stands_still_sends_nothing_to_a_site_and_fetches_nothing() {
        // A real second device, so that only the pause is in the way.
        let kindle = Kindle::below(Path::new("/dev/shm"), "still");
        fs::write(&kindle.config.config_path, b"").unwrap();
        crate::guard::userstore_check(&kindle.config).unwrap();
        kindle.site.offers(&[FARO]);
        kindle.pass();
        kindle.writes(&FARO, "One").unwrap();
        kindle.site.seen();
        kindle.restart();
        // No firmware was accepted that this device could be compared with.
        crate::send_kept(&kindle.config, None, false);
        assert!(kindle.site.seen().is_empty());
        assert_eq!(waiting(&kindle.config), 1);
    }

    #[test]
    fn the_newest_documents_fill_the_room() {
        let heavy = |id, title| Paper { id, title, weight: 200_000, pages: 1, page: 1, ..FARO };
        let (first, second, third) = (heavy("a1", "One"), heavy("a2", "Two"), heavy("a3", "Three"));
        let room = 600_000;
        let kindle = Kindle::new("room");
        kindle.site.offers(&[first.clone(), second.clone(), third.clone()]);
        kindle.pass_within(room);
        assert_eq!(names(&kindle.copies()), ["One", "Two"]);

        // A newer one pushes the oldest out, once what waited of that is sent.
        kindle.writes(&second, "See page 1").unwrap();
        kindle.site.answers(&["500 Internal Server Error"]);
        kindle.site.offers(&[third.clone(), first.clone(), second.clone()]);
        kindle.restart();
        kindle.pass_within(room);
        assert_eq!(names(&kindle.copies()), ["One", "Two"], "nothing is fetched before it is sent");
        kindle.restart();
        kindle.pass_within(room);
        assert_eq!(names(&kindle.copies()), ["Three", "One"]);

        // Too large for the room even alone: not kept, and not asked for again.
        kindle.site.offers(&[Paper { rev: "r2", weight: 700_000, ..first }]);
        kindle.restart();
        kindle.pass_within(room);
        assert!(kindle.copies().is_empty() && kindle.folders() == 0);
    }

    #[test]
    fn a_document_with_something_unsent_stays_although_the_site_lists_it_no_more() {
        let kindle = Kindle::with("unsent", &[FARO, TIDES]);
        kindle.writes(&TIDES, "One").unwrap();
        let (wanted, _) = kindle.shelf().take_list(&kindle.config, Vec::new(), MAX_KEPT).unwrap();
        assert!(wanted.is_empty());
        assert_eq!(names(&kindle.copies()), ["Tides & moons"]);
    }

    #[test]
    fn without_free_space_nothing_new_is_written() {
        let mut kindle = Kindle::new("free");
        kindle.config.min_free_mb = u64::MAX / (1024 * 1024);
        kindle.site.offers(&[FARO]);
        kindle.pass();
        assert!(kindle.copies().is_empty());
        assert_eq!(kindle.site.seen(), ["GET keep"]);
    }

    #[test]
    fn a_link_that_left_the_config_leaves_nothing_here() {
        let mut kindle = Kindle::with("gone", &[FARO]);
        let dir = kindle.shelf().dir;
        kindle.config.home_links[0].url = "http://127.0.0.1:1/r/another".into();
        kindle.restart();
        kindle.pass();
        assert!(!dir.exists());
    }

    // ---- what waits ----

    #[test]
    fn of_turns_and_marks_only_the_last_waits_and_every_word_she_wrote() {
        let kindle = Kindle::with("compact", &[FARO, TIDES]);
        kindle.does(&FARO, turn(3)).unwrap();
        kindle.writes(&FARO, "First").unwrap();
        kindle.does(&FARO, What::Mark { read: true, from: 4 }).unwrap();
        kindle.does(&TIDES, turn(1)).unwrap();
        kindle.does(&FARO, turn(4)).unwrap();
        kindle.writes(&FARO, "First").unwrap();
        kindle.does(&FARO, What::Mark { read: false, from: 5 }).unwrap();
        let forms: Vec<String> = kindle.shelf().read_queue().iter().map(|a| sent(&a.form().1).0).collect();
        assert_eq!(
            forms,
            [
                "quote=&text=First".to_string(),
                format!("from=1&v={VERSION}"),
                format!("from=4&v={VERSION}"),
                "quote=&text=First".to_string(),
                "to=unread&from=5".to_string(),
            ]
        );
        assert_eq!(waiting(&kindle.config), 5);
    }

    #[test]
    fn a_page_turned_later_does_not_take_back_how_far_she_has_read() {
        let kindle = Kindle::with("furthest", &[FARO]);
        let turns = || -> Vec<u32> {
            let queue = kindle.shelf().read_queue();
            queue.iter().filter_map(|action| action.what.turned(VERSION)).collect()
        };
        let place = || kindle.shelf().open("books", FARO.id).unwrap().place();
        for (from, wait) in [
            (15, vec![15]),
            (21, vec![21]),
            // She has finished it, and looks at its beginning again.
            (1, vec![21, 1]),
            (2, vec![21, 2]),
            (7, vec![21, 7]),
            (3, vec![21, 3]),
        ] {
            kindle.does(&FARO, turn(from)).unwrap();
            assert_eq!(turns(), wait, "after page {from}");
        }
        assert_eq!(place(), Place { page: 4, read: true });
        kindle.pass();
        let forms: Vec<String> = kindle.site.seen().iter().map(|line| sent(line).0).collect();
        let document = format!("POST k/books/d/{}/turn", FARO.id);
        assert_eq!(
            forms,
            [format!("{document} from=21&v={VERSION}"), format!("{document} from=3&v={VERSION}")]
        );
        // Of another version the numbers say nothing.
        kindle.does(&FARO, What::Turn { from: 20, v: "9f8e7d6c".into() }).unwrap();
        kindle.does(&FARO, turn(2)).unwrap();
        assert_eq!((turns(), waiting(&kindle.config)), (vec![2], 1));
    }

    #[test]
    fn too_many_comments_are_refused_but_a_page_can_always_be_turned() {
        let kindle = Kindle::with("full", &[FARO]);
        kindle.writes(&FARO, "One").unwrap();
        let shelf = kindle.shelf();
        let one = shelf.read_queue().remove(0);
        shelf.write_queue(&vec![one; MAX_WRITTEN]).unwrap();
        assert_eq!(kindle.writes(&FARO, "One more"), Err(Unkept::Full));
        kindle.does(&FARO, turn(3)).unwrap();
        assert_eq!(waiting(&kindle.config), MAX_WRITTEN + 1);
    }

    #[test]
    fn what_was_done_goes_once_and_in_order_before_new_copies_are_fetched() {
        let kindle = Kindle::with("order", &[FARO]);
        kindle.does(&FARO, turn(3)).unwrap();
        kindle.writes(&FARO, "L'isola è \"bella\" & più\r\n").unwrap();
        kindle
            .does(&FARO, What::Reply { to: "c7".into(), text: "Yes".into() })
            .unwrap();
        kindle.restart();
        kindle.pass();
        let seen = kindle.site.seen();
        let document = format!("POST k/books/d/{}", FARO.id);
        assert_eq!(sent(&seen[0]).0, format!("{document}/turn from=3&v={VERSION}"));
        assert_eq!(
            sent(&seen[1]).0,
            format!("{document}/comment quote=&text=L%27isola%20%C3%A8%20%22bella%22%20%26%20pi%C3%B9%0D%0A")
        );
        assert_eq!(sent(&seen[2]).0, format!("{document}/comment/c7/reply text=Yes"));
        assert_eq!(seen[3..], ["GET keep"]);
        kindle.restart();
        kindle.pass();
        assert_eq!(kindle.site.seen(), ["GET keep"]);
    }

    #[test]
    fn an_action_stays_until_the_site_has_answered_for_good() {
        let kindle = Kindle::with("answers", &[FARO]);
        kindle.writes(&FARO, "One").unwrap();
        kindle.writes(&FARO, "Two").unwrap();
        let mut names = Vec::new();
        // No answer, trouble, a wait: each ends the attempt, and the same
        // action under the same name comes first the next time.
        for line in [
            "",
            "500 Internal Server Error",
            "408 Request Timeout",
            "503 Service Unavailable",
            // Not kb, which answers with 303: a login in between, for example.
            "200 OK",
            "302 Found",
        ] {
            kindle.site.answers(&[line]);
            kindle.pass();
            let seen = kindle.site.seen();
            assert_eq!(seen.len(), 1, "{line}: {seen:?}");
            names.push(sent(&seen[0]).1);
            kindle.pass();
            assert!(kindle.site.seen().is_empty(), "{line}: not at once again");
            assert_eq!(waiting(&kindle.config), 2, "{line}");
            kindle.restart();
        }
        names.dedup();
        assert_eq!(names.len(), 1);
        // The document is gone: that one is dropped, and the next one goes.
        kindle.site.answers(&["404 Not Found"]);
        kindle.pass();
        assert_eq!(kindle.site.seen().len(), 3);
        assert_eq!(waiting(&kindle.config), 0);
    }

    #[test]
    fn a_site_that_asks_for_a_pause_gets_it() {
        let kindle = Kindle::with("pause", &[FARO]);
        kindle.writes(&FARO, "One").unwrap();
        kindle.site.answers(&["429 Too Many Requests\r\nRetry-After: 1"]);
        for _ in 0..3 {
            kindle.pass();
        }
        assert_eq!(kindle.site.seen().len(), 1);
        std::thread::sleep(Duration::from_millis(1100));
        kindle.pass();
        assert_eq!(kindle.site.seen().len(), 1);
        assert_eq!(waiting(&kindle.config), 0);
    }

    #[test]
    fn her_own_place_holds_until_the_site_has_heard_of_it() {
        let kindle = Kindle::with("place", &[FARO]);
        let page = || kindle.shelf().open("books", FARO.id).unwrap().place().page;
        kindle.does(&FARO, turn(7)).unwrap();
        assert_eq!(page(), 8);
        kindle.site.answers(&["500 Internal Server Error"]);
        kindle.restart();
        kindle.pass();
        assert_eq!(page(), 8);
        // Meanwhile she has read on with the phone.
        kindle.site.offers(&[Paper { page: 12, ..FARO }]);
        kindle.restart();
        kindle.pass();
        assert_eq!(page(), 12);
    }

    #[test]
    fn without_a_network_or_with_the_switch_off_nobody_is_asked() {
        let mut kindle = Kindle::with("quiet", &[FARO]);
        kindle.writes(&FARO, "One").unwrap();
        kindle.restart();
        for state in [Network::Airplane, Network::Disconnected] {
            pretend(Some(state));
            pass_with(&kindle.config, MAX_KEPT, &|| false);
        }
        pass_with(&kindle.config, MAX_KEPT, &|| true);
        assert!(kindle.site.seen().is_empty());
        kindle.config.offline = false;
        pretend(Some(Network::Online));
        pass(&kindle.config);
        assert!(kindle.site.seen().is_empty());
        assert_eq!((waiting(&kindle.config), start(&kindle.config, 1)), (0, None));
    }

    #[test]
    fn the_secret_of_the_link_is_in_no_file_and_no_log_line() {
        // One log for all tests: see home.rs.
        let _alone = signals::WAKE_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        *crate::log::CAPTURE.lock().unwrap() = Some(Vec::new());
        let kindle = Kindle::with("secret", &[FARO]);
        kindle.writes(&FARO, "One").unwrap();
        let mut found = Vec::new();
        for answers in [&[""][..], &["500 Internal Server Error"], &["404 Not Found"]] {
            kindle.site.answers(answers);
            kindle.restart();
            kindle.pass();
            look(&root(&kindle.config), &mut found);
        }
        kindle.site.with(|script| script.cut = Some(100));
        kindle.site.offers(&[Paper { rev: "r2", ..FARO }]);
        kindle.restart();
        kindle.pass();
        kindle.site.says("404 Not Found");
        kindle.restart();
        kindle.pass();
        look(&root(&kindle.config), &mut found);
        let lines = crate::log::CAPTURE.lock().unwrap().take().unwrap();
        assert!(lines.iter().any(|line| line.starts_with("kept: ")), "{lines:?}");
        assert!(found.len() > 20);
        for text in found.iter().chain(&lines) {
            assert!(!text.contains(SECRET), "{text}");
        }
    }

    /// Every name and every content below `dir`.
    fn look(dir: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            found.push(entry.path().to_string_lossy().into_owned());
            if entry.path().is_dir() {
                look(&entry.path(), found);
            } else {
                found.push(fs::read_to_string(entry.path()).unwrap());
            }
        }
    }
}
