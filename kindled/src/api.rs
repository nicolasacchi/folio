//! HTTP client for the Folio server's device API. `SERVER_URL` may be
//! `https://` (preferred — TLS via rustls with bundled webpki roots) or
//! plain `http://` for a trusted LAN segment.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Config;

#[derive(Debug)]
pub enum ApiError {
    Http(String),
    Status(i32, String),
    Io(std::io::Error),
    ChecksumMismatch { expected: String, actual: String },
    /// A server-supplied filename failed the path-containment check (see
    /// `sync::contained_join`) — absolute, empty, or escaping the intended
    /// base directory. Terminal: retrying the same manifest entry can't fix
    /// a bad filename.
    UnsafePath(String),
    /// A 2xx answer that does not confirm the request: the JSON lacks
    /// `"ok": true`, or the stored-body checksum differs from what we sent.
    Unconfirmed(String),
    /// A body (received or about to be sent) larger than its cap.
    TooLarge(String),
    /// The server's own 422 `{"error":"unknown reader"}` for a reading-state
    /// upload: the reader named in `X-Reader-Id` is not (or no longer) one
    /// of its users. Definitive like any other 4xx; told apart because a
    /// sidecar of such a reader can never be saved there, which a removal
    /// must know.
    UnknownReader(String),
    /// A stop was requested (SIGTERM/SIGINT) while downloading. Not a
    /// failure: whatever was received stays as a resumable partial.
    Interrupted,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Http(e) => write!(f, "http error: {e}"),
            ApiError::Status(code, url) => write!(f, "server returned {code} for {url}"),
            ApiError::Io(e) => write!(f, "io error: {e}"),
            ApiError::ChecksumMismatch { expected, actual } => {
                write!(f, "checksum mismatch (expected {expected}, got {actual})")
            }
            ApiError::UnsafePath(name) => {
                write!(f, "rejected unsafe server-supplied path: {name:?}")
            }
            ApiError::Unconfirmed(what) => write!(f, "server did not confirm: {what}"),
            ApiError::TooLarge(what) => write!(f, "too large: {what}"),
            ApiError::UnknownReader(url) => {
                write!(f, "server returned 422 for {url} (unknown reader)")
            }
            ApiError::Interrupted => write!(f, "interrupted by a stop request"),
        }
    }
}

impl ApiError {
    /// The server answered 404 for this request — as opposed to a transport
    /// failure or any other status.
    pub fn is_not_found(&self) -> bool {
        matches!(self, ApiError::Status(404, _))
    }
}

impl ApiError {
    /// The server refused this exact request for good: a 4xx that is not
    /// 404 (unknown book), 408 (timeout), 429 (rate limit), or 401/403 (a
    /// token or proxy problem that says nothing about these bytes and goes
    /// away once fixed). Retrying the same bytes cannot help.
    pub fn is_definitive_rejection(&self) -> bool {
        matches!(self, ApiError::UnknownReader(_))
            || matches!(self, ApiError::Status(code, _)
                if (400..500).contains(code) && ![401, 403, 404, 408, 429].contains(code))
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        ApiError::Io(error)
    }
}

/// The highest manifest `version` this daemon understands. Anything above
/// is refused outright (no actions at all): a future server may have
/// different semantics, removals included.
pub const MAX_MANIFEST_VERSION: u64 = 4;
/// The oldest manifest this daemon acts on (the one with removals and the
/// status endpoint). Older or unversioned: no action at all.
pub const MIN_MANIFEST_VERSION: u64 = 3;

/// What Folio did with the words of an upload.
#[derive(Debug, Deserialize)]
pub struct VocabularyAnswer {
    pub new: u64,
    /// Every word of this Kindle without a reader yet, the new ones included:
    /// Folio looks for the readers after it has answered.
    pub waiting: u64,
}

/// Largest Folio Home cover the daemon accepts (the server's own cap).
pub const MAX_HOME_COVER_BYTES: usize = 256 * 1024;

/// Extra JSON fields (per-item series/size details) are intentionally
/// ignored — only what the sync logic needs is kept.
/// The v3 fields (removals, status_url, clippings_url, thumbnails) default
/// to empty against older servers.
#[derive(Debug, Deserialize)]
pub struct Manifest {
    /// Must be present and between [`MIN_MANIFEST_VERSION`] and
    /// [`MAX_MANIFEST_VERSION`]: a manifest that does not say which dialect
    /// it speaks is not trusted with deletes.
    #[serde(default)]
    pub version: Option<u64>,
    /// Server clock (unix seconds) when the manifest was built; used only
    /// to report the device's clock skew.
    #[serde(default)]
    pub generated_at: Option<i64>,
    /// v4: the server asked this device to stand still.
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub items: Vec<ManifestItem>,
    #[serde(default)]
    pub removals: Vec<Removal>,
    #[serde(default)]
    pub status_url: Option<String>,
    #[serde(default)]
    pub clippings_url: Option<String>,
    /// Where the words looked up on the Kindle go (`VOCABULARY=1`). `None`: a
    /// Folio that does not take them.
    #[serde(default)]
    pub vocabulary_url: Option<String>,
    /// Reader/experiment policy for hardening.rs. `None` (absent on older
    /// servers) means "do nothing at all". That is NOT the same as
    /// `Some` with both flags false, which asks the daemon to actively
    /// revert (remove the marker, clear immutability, drop the iptables
    /// rule). Either way nothing happens unless the device itself opted in
    /// with `HARDENING=1` (see config.rs).
    #[serde(default)]
    pub device_settings: Option<DeviceSettings>,
    /// Reader profiles (an optional addition to manifest v4, like `home`):
    /// every Folio user as this Kindle sees them, at most [`MAX_READERS`].
    /// Empty from an older server, with the device's "Reader profiles" switch
    /// off, and for any shape this build cannot read.
    #[serde(default, deserialize_with = "lenient_readers")]
    pub readers: Vec<Reader>,
    /// The reader whose Home it is until somebody chooses on the Kindle.
    #[serde(default, deserialize_with = "lenient_reader_id")]
    pub default_reader: Option<String>,
    /// The digest of the code that leads from a child's profile to a
    /// grown-up's (see `home_cache::leave_code_digest`). `None` from an older
    /// server, without a code, and for anything that is no digest.
    #[serde(default, deserialize_with = "lenient_leave_code")]
    pub leave_code: Option<String>,
    /// The device's clock (unix seconds) when this manifest arrived: what
    /// `generated_at` is compared with by whoever reads it later in the pass.
    #[serde(skip)]
    pub received_at: Option<i64>,
}

impl Manifest {
    /// `Err(message)` for a manifest version this daemon does not know:
    /// missing, older than 3, or newer than 4.
    pub fn check_version(&self) -> Result<(), String> {
        match self.version {
            Some(version) if (MIN_MANIFEST_VERSION..=MAX_MANIFEST_VERSION).contains(&version) => {
                Ok(())
            }
            other => Err(format!(
                "manifest version {} is not one of the {MIN_MANIFEST_VERSION}..={MAX_MANIFEST_VERSION} \
                 this kindled understands; doing nothing",
                other.map_or("<missing>".to_string(), |version| version.to_string())
            )),
        }
    }

    /// Device clock minus server clock, in seconds (`None` when the server
    /// did not say what time it is).
    pub fn clock_skew_secs(&self, device_now: i64) -> Option<i64> {
        self.generated_at.map(|server| device_now - server)
    }
}

/// Per-device reader/experiment policy (see hardening.rs).
#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeviceSettings {
    #[serde(default)]
    pub modern_reader: bool,
    #[serde(default)]
    pub freeze_experiments: bool,
}

#[derive(Debug, Deserialize)]
pub struct ManifestItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub author: Option<String>,
    pub format: String,
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub url: String,
    #[serde(default)]
    pub thumbnail: Option<Thumbnail>,
    #[serde(default)]
    pub reading_state: Option<ReadingStateSummary>,
    /// Reader positions: the newest state of each reader who has one, by
    /// reader id (an optional addition to manifest v4, sent only while the
    /// device's reader profiles are on). It is what is applied to a book
    /// whose live sidecar has a holder; `reading_state` above stays the one
    /// of a book without.
    #[serde(default, deserialize_with = "lenient_reading_states")]
    pub reading_states: BTreeMap<String, ReadingStateSummary>,
    /// Folio Home data (an optional addition to manifest v4: the version
    /// number did not change, so a 0.3.x daemon ignores it).
    #[serde(default, deserialize_with = "lenient_home")]
    pub home: Option<HomeInfo>,
    /// Where each reader left this book on the website, by reader id (an
    /// optional addition to manifest v4, sent only to a device that reports
    /// the feature `resume`). Empty for any shape this build cannot read.
    #[serde(default, deserialize_with = "lenient_resume")]
    pub resume: BTreeMap<String, ResumeOffer>,
}

/// The page a reader left a book on at the website, as a place in the file
/// this Kindle holds: the member of `items[].resume`, the answer of
/// [`Client::resume`], and the shape `library.json` keeps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeOffer {
    /// The byte of the book's text that page begins at, and how many bytes
    /// the text has.
    pub position: u64,
    pub length: u64,
    /// The percent the website shows.
    pub percent: f64,
    /// When they were there, unix seconds.
    pub at: i64,
    /// False: the page was not found by its words, only by how far it is.
    pub exact: bool,
    /// The file all of this is about (`items[].sha256`).
    pub sha256: String,
}

/// An offer that can be used, or `None`: another shape, a page outside the
/// text, a percent that is none.
fn resume_from(value: serde_json::Value) -> Option<ResumeOffer> {
    // Only an object: serde would also read an array as the fields.
    let offer = value
        .is_object()
        .then(|| serde_json::from_value::<ResumeOffer>(value).ok())??;
    let whole = offer.position < offer.length
        && (0.0..=100.0).contains(&offer.percent)
        && offer.at > 0
        && crate::home_page::valid_sha(&offer.sha256);
    whole.then_some(offer)
}

/// Like `lenient_home`: whatever is no offer is left out, and never fails the
/// manifest.
fn lenient_resume<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, ResumeOffer>, D::Error> {
    let serde_json::Value::Object(entries) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(entries
        .into_iter()
        .filter(|(id, _)| valid_reader_id(id))
        .filter_map(|(id, value)| Some((id, resume_from(value)?)))
        .collect())
}

/// Folio Home data of one item. Every member is optional.
#[derive(Debug, Deserialize, Default, Clone, PartialEq)]
pub struct HomeInfo {
    #[serde(default)]
    pub progress_percent: Option<f64>,
    #[serde(default)]
    pub last_read_at: Option<i64>,
    #[serde(default)]
    pub cover: Option<HomeCover>,
    /// The same cover fit within 480x720, for the hero. Absent from an older
    /// server: the page then uses `cover`.
    #[serde(default)]
    pub cover_large: Option<HomeCover>,
    /// The reader this book belongs to on this Kindle (the one who sent it);
    /// `None` for a shared book, an older server and anything that is not a
    /// reader id.
    #[serde(default, deserialize_with = "lenient_reader_id")]
    pub reader: Option<String>,
    /// Reader positions: how far each reader is in this book and when they
    /// last read it, by reader id. Only the readers who have a position of
    /// their own appear, the owner among them. Empty from an older server,
    /// with the device's "Reader profiles" switch off, and for any shape
    /// this build cannot read.
    #[serde(default, deserialize_with = "lenient_reader_progress")]
    pub readers: BTreeMap<String, ReaderProgress>,
    /// The children this book suits, by reader id. Empty from an older
    /// server, for a book that is for no child, and for any shape this build
    /// cannot read: a child is then not shown the book.
    #[serde(default, deserialize_with = "lenient_reader_ids")]
    pub children: Vec<String>,
}

/// One reader's own progress in one book: the member of `home.readers` in
/// the manifest, and the shape `library.json` keeps, with what is absent
/// left out.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReaderProgress {
    /// Percent read, 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_percent: Option<f64>,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_at: Option<i64>,
}

/// The small e-ink cover of a book: fetched with the device token, verified
/// against `sha256` and `size`.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
pub struct HomeCover {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

/// Deserializes as a plain JSON value first and converts: any shape problem
/// (wrong type, `null`, a cover without its hash) yields `None` for that item
/// instead of failing the whole manifest, which would stop every download,
/// removal and report over a cosmetic field. Unknown members are ignored so
/// a later server can add to the object.
fn lenient_home<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<HomeInfo>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    // Only an object: serde would also read a JSON array as the struct's fields.
    if !value.is_object() {
        return Ok(None);
    }
    Ok(serde_json::from_value::<HomeInfo>(value).ok())
}

/// Like `lenient_home`: anything that is not an object is no entry at all,
/// and inside the object an entry is kept only when its key is a reader id
/// and its value reads as a summary. A shape this daemon does not know is
/// "no state for that reader" (nothing is applied), never a failed manifest.
fn lenient_reading_states<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, ReadingStateSummary>, D::Error> {
    let serde_json::Value::Object(entries) = serde_json::Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(entries
        .into_iter()
        .filter(|(id, _)| valid_reader_id(id))
        .filter_map(|(id, value)| {
            // Only an object: serde would also read an array as the fields.
            let summary = value
                .is_object()
                .then(|| serde_json::from_value::<ReadingStateSummary>(value).ok())??;
            Some((id, summary))
        })
        .collect())
}

/// The most reader profiles kindled keeps; a manifest's further ones are dropped.
pub const MAX_READERS: usize = 6;
/// A reader's name is cut to this many characters.
pub const MAX_READER_NAME: usize = 24;
/// A reader's quote of the day and the title under it are cut to these.
pub const MAX_QUOTE_TEXT: usize = 280;
pub const MAX_QUOTE_TITLE: usize = 120;

/// A reader profile: a Folio user as the Kindle sees it. Parsed leniently from
/// the manifest (`readers_from`); the derived shape is the one `library.json`
/// keeps, with the stats flat and everything absent left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reader {
    /// The user's numeric id as a decimal string (see [`valid_reader_id`]).
    pub id: String,
    pub name: String,
    /// Consecutive days with reading, ending today or yesterday.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streak_days: Option<u32>,
    /// Estimated minutes read in the last seven days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub week_minutes: Option<u32>,
    /// Books finished in the current year.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_year: Option<u32>,
    /// One highlight of the day from this reader's notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
    /// A child: Folio Home and the catalog show them only the books that suit
    /// them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub child: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quote {
    pub text: String,
    /// The book it comes from; may be empty.
    #[serde(default)]
    pub title: String,
}

/// The request header that says whose sidecar a reading-state bundle is: a
/// reader id (see [`valid_reader_id`]).
const READER_HEADER: &str = "X-Reader-Id";

/// The header that says which file (its sha256) the offsets in a reading-state
/// bundle count in, on the way there and back. Without it that is not known.
const TEXT_HEADER: &str = "X-Book-Sha256";

/// A reading-state bundle of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub bytes: Vec<u8>,
    /// The file its offsets count in, when the server knows.
    pub text: Option<String>,
}

/// Where offsets of one version of a book are in another, in the order they
/// were asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Places {
    pub offsets: Vec<u64>,
    /// `None`: those words are gone.
    pub ranges: Vec<Option<(u64, u64)>>,
}

/// The most offsets, and the most ranges, Folio takes in one request.
pub const MAX_PLACES: usize = 2000;

/// A reader id as the server hands them out: 1 to 9 decimal digits.
pub fn valid_reader_id(id: &str) -> bool {
    (1..=9).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// A server string of a reader profile as it is kept: control characters
/// become spaces, the ends are trimmed, at most `max` characters stay.
pub fn clean_text(text: &str, max: usize) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let kept: String = spaced.trim().chars().take(max).collect();
    kept.trim_end().to_string()
}

fn reader_from(value: &serde_json::Value) -> Option<Reader> {
    let id = value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| valid_reader_id(id))?;
    let name = clean_text(
        value.get("name").and_then(serde_json::Value::as_str)?,
        MAX_READER_NAME,
    );
    if name.is_empty() {
        return None;
    }
    let stat = |key: &str| {
        value
            .get("stats")
            .and_then(|stats| stats.get(key))
            .and_then(serde_json::Value::as_u64)
            .and_then(|number| u32::try_from(number).ok())
    };
    let quote = value.get("quote").and_then(|quote| {
        let text = clean_text(
            quote.get("text").and_then(serde_json::Value::as_str)?,
            MAX_QUOTE_TEXT,
        );
        if text.is_empty() {
            return None;
        }
        let title = quote
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(|title| clean_text(title, MAX_QUOTE_TITLE))
            .unwrap_or_default();
        Some(Quote { text, title })
    });
    Some(Reader {
        id: id.to_string(),
        name,
        streak_days: stat("streak_days"),
        week_minutes: stat("week_minutes"),
        finished_year: stat("finished_year"),
        quote,
        child: value
            .get("child")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    })
}

/// The readers of a manifest's `readers` member, in the server's order: the
/// first [`MAX_READERS`] valid ones, each id once. An entry that is not a
/// reader (no id, a bad id, no name) is left out; anything that is not a list
/// is no readers.
pub fn readers_from(value: &serde_json::Value) -> Vec<Reader> {
    let mut readers: Vec<Reader> = Vec::new();
    for entry in value.as_array().map(Vec::as_slice).unwrap_or_default() {
        if readers.len() >= MAX_READERS {
            break;
        }
        if let Some(reader) = reader_from(entry) {
            if !readers.iter().any(|known| known.id == reader.id) {
                readers.push(reader);
            }
        }
    }
    readers
}

/// Like `lenient_home`: a shape problem in `readers` means "no readers",
/// never a failed manifest (which would stop every download and removal).
fn lenient_readers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Reader>, D::Error> {
    Ok(readers_from(&serde_json::Value::deserialize(deserializer)?))
}

/// A reader id, or `None` for `null`, a number, a malformed string.
fn lenient_reader_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .filter(|id| valid_reader_id(id))
        .map(str::to_string))
}

/// The reader ids of a list; whatever is not a reader id is left out, and
/// anything that is not a list is nobody.
fn lenient_reader_ids<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter(|id| valid_reader_id(id))
        .map(str::to_string)
        .collect())
}

/// A SHA-256 in lower-case hex, or `None` for `null` and everything else.
fn lenient_leave_code<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .filter(|digest| crate::home_page::valid_sha(digest))
        .map(str::to_string))
}

/// The per-reader progress of an item's `home.readers`: an object keyed by
/// reader id. A key that is not a reader id and an entry that is not an
/// object are left out; a percent that is not a number from 0 to 100 and a
/// time that is not a whole number are absent; anything that is not an
/// object is no readers.
pub fn reader_progress_from(value: &serde_json::Value) -> BTreeMap<String, ReaderProgress> {
    let mut readers = BTreeMap::new();
    for (id, entry) in value.as_object().into_iter().flatten() {
        if !valid_reader_id(id) || !entry.is_object() {
            continue;
        }
        readers.insert(
            id.clone(),
            ReaderProgress {
                progress_percent: entry
                    .get("progress_percent")
                    .and_then(serde_json::Value::as_f64)
                    .filter(|percent| (0.0..=100.0).contains(percent)),
                last_read_at: entry
                    .get("last_read_at")
                    .and_then(serde_json::Value::as_i64),
            },
        );
    }
    readers
}

/// Like `lenient_readers`: a shape problem in `home.readers` means that
/// nobody has a position of their own, never a lost `home` (the cover and the
/// owner ride in it) and never a failed manifest.
fn lenient_reader_progress<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, ReaderProgress>, D::Error> {
    Ok(reader_progress_from(&serde_json::Value::deserialize(
        deserializer,
    )?))
}

/// Library cover to install into the firmware's thumbnail cache
/// (fallback path for files that still carry a store identity).
#[derive(Debug, Deserialize)]
pub struct Thumbnail {
    pub url: String,
    pub filename: String,
}

/// A server-requested eviction: delete the file on-device, then ack.
#[derive(Debug, Deserialize)]
pub struct Removal {
    /// Book public id (the `items[].id` key and state map key).
    pub id: String,
    pub filename: String,
    // The server's `thumbnail_filename` is deliberately not read: a cover is
    // removed only when state says this daemon installed it.
    #[serde(default)]
    pub reason: Option<String>,
    pub ack_url: String,
}

#[derive(Debug, Deserialize)]
pub struct ReadingStateSummary {
    pub mtime: u64,
    /// SHA-256 of the bundle the server will hand out; checked before the
    /// bundle is unpacked. Absent on older servers (then nothing to check).
    #[serde(default)]
    pub sha256: Option<String>,
}

pub struct Client<'a> {
    config: &'a Config,
}

/// Total timeout of the small requests (manifest, queue version, healthz,
/// answers). Transfers of real size set their own.
const REQUEST_TIMEOUT_SECS: u64 = 20;

/// Explicit body caps (a response is buffered in memory on a device with a
/// few hundred MB of RAM). The bundle cap lives in `sdr::MAX_BUNDLE_BYTES`.
const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
const MAX_THUMBNAIL_BYTES: usize = 4 * 1024 * 1024;
/// Status/ack/clippings/queue-version answers and error bodies.
const MAX_SMALL_BYTES: usize = 1024 * 1024;

/// Sends `request` and reads the answer with a hard size cap. A 2xx body
/// over the cap is an error (checked on `Content-Length` first, so nothing
/// is read for an honest oversized answer); the body of any other status is
/// just truncated — the status is what matters there.
fn exchange(request: minreq::Request, cap: usize, what: &str) -> Result<(i32, Vec<u8>), ApiError> {
    let response = request.send_lazy().map_err(|e| ApiError::Http(e.to_string()))?;
    received(response, cap, what)
}

/// The second half of [`exchange`], for a caller that looks at the headers.
fn received(response: minreq::ResponseLazy, cap: usize, what: &str) -> Result<(i32, Vec<u8>), ApiError> {
    let status = response.status_code;
    let success = (200..300).contains(&status);
    let declared = response
        .headers
        .get("content-length")
        .and_then(|value| value.trim().parse::<u64>().ok());
    if success && declared.is_some_and(|len| len > cap as u64) {
        return Err(ApiError::TooLarge(format!("answer of {what} is over {cap} bytes")));
    }
    let mut body = Vec::new();
    Read::take(response, cap as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|e| ApiError::Http(e.to_string()))?;
    if body.len() > cap {
        if success {
            return Err(ApiError::TooLarge(format!("answer of {what} is over {cap} bytes")));
        }
        body.truncate(cap);
    }
    Ok((status, body))
}

/// The JSON object of a 2xx answer, required to carry `"ok": true`.
fn confirmed_json(body: &[u8], what: &str) -> Result<serde_json::Value, ApiError> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| ApiError::Unconfirmed(format!("{what}: answer is not JSON ({e})")))?;
    if value.get("ok") == Some(&serde_json::Value::Bool(true)) {
        Ok(value)
    } else {
        Err(ApiError::Unconfirmed(format!("{what}: answer lacks \"ok\": true")))
    }
}

/// An HTTP answer of the catalog API, whatever its status: the worker reads
/// the `error` code first and the status second (DESIGN.md section 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogAnswer {
    pub status: i32,
    /// The `Retry-After` header in seconds, when it is a number.
    pub retry_after: Option<u64>,
    /// At most `cap + 1` bytes: a body over the cap is longer than the cap,
    /// which the parsers refuse.
    pub body: Vec<u8>,
}

/// Why there is no answer at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogTransport {
    /// The connection could not be made: nothing was sent.
    Offline,
    /// The request may have been written and no answer came.
    NoAnswer,
}

/// A connect-time failure (no route, no resolver, refused) as opposed to a
/// timeout or a reset after the request went out.
fn is_offline(error: &minreq::Error) -> bool {
    match error {
        minreq::Error::AddressNotFound => true,
        minreq::Error::IoError(io) => {
            if matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::AddrNotAvailable
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::NetworkDown
            ) {
                return true;
            }
            if io.raw_os_error().is_some_and(|code| {
                [libc::ENETUNREACH, libc::EHOSTUNREACH, libc::ECONNREFUSED].contains(&code)
            }) {
                return true;
            }
            // A resolver failure has no stable kind.
            let text = io.to_string().to_ascii_lowercase();
            text.contains("lookup address") || text.contains("name or service")
        }
        _ => false,
    }
}

/// An answer of a site of the owner's that is not Folio.
pub struct SiteReply<'a> {
    pub status: i32,
    /// The `Retry-After` header in seconds, when it is a number.
    pub retry_after: Option<u64>,
    pub body: SiteBody<'a>,
}

/// The body of such an answer, read as it comes, and never past the cap of the
/// request. Reading it ends with an error soon after `stop` says so.
pub struct SiteBody<'a> {
    parts: mpsc::Receiver<std::io::Result<Vec<u8>>>,
    part: std::io::Cursor<Vec<u8>>,
    /// How much of the cap is left.
    left: u64,
    stop: &'a dyn Fn() -> bool,
}

/// What `SiteBody` holds in memory is a few of these.
const SITE_PART_BYTES: usize = 16 * 1024;
/// How often somebody who waits for a site asks whether to go on.
const SITE_STEP: Duration = Duration::from_millis(200);

/// One request to a site of the owner's: a GET, or a POST of `form`, which is
/// urlencoded already. Neither the device token nor anything else of ours goes
/// with it, a redirect is an answer like any other, and the whole exchange is
/// limited to `timeout_secs` and `cap` bytes. `None` without an answer, or
/// when `stop` ended the wait: the reason is not passed on, because an error
/// text may repeat the address, and the address of a site can be a secret.
///
/// The request runs on a thread of its own: a read that waits for the network
/// cannot be told to stop, but whoever waits for it can leave. The thread then
/// ends at the next part that comes, or with the time limit, and does nothing
/// with what it read.
pub fn ask_a_site<'a>(
    url: &str,
    form: Option<String>,
    timeout_secs: u64,
    cap: u64,
    stop: &'a dyn Fn() -> bool,
) -> Option<SiteReply<'a>> {
    let request = match form {
        None => minreq::get(url),
        Some(form) => minreq::post(url)
            .with_header("Content-Type", "application/x-www-form-urlencoded")
            .with_body(form),
    }
    .with_follow_redirects(false)
    .with_timeout(timeout_secs);
    let (say, heard) = mpsc::sync_channel(1);
    let (hand, parts) = mpsc::sync_channel(2);
    thread::Builder::new()
        .name("site".into())
        .spawn(move || {
            let Ok(mut response) = request.send_lazy() else {
                return;
            };
            // minreq makes this answer up when the line went dead before the
            // first one.
            if response.reason_phrase == "Server did not provide a status line"
                || say.send((response.status_code, retry_after(&response))).is_err()
            {
                return;
            }
            loop {
                let mut part = vec![0u8; SITE_PART_BYTES];
                let read = response.read(&mut part);
                let last = !matches!(read, Ok(1..));
                let part = read.map(|length| {
                    part.truncate(length);
                    part
                });
                if hand.send(part).is_err() || last {
                    return;
                }
            }
        })
        .ok()?;
    let (status, retry_after) = wait_for(&heard, stop).ok().flatten()?;
    let part = std::io::Cursor::new(Vec::new());
    let body = SiteBody { parts, part, left: cap, stop };
    Some(SiteReply { status, retry_after, body })
}

/// The next thing from the thread that talks to the site; `None`: it has
/// ended. An error when `stop` ended the wait.
fn wait_for<T>(parts: &mpsc::Receiver<T>, stop: &dyn Fn() -> bool) -> std::io::Result<Option<T>> {
    loop {
        if stop() {
            return Err(std::io::Error::other("stopped"));
        }
        match parts.recv_timeout(SITE_STEP) {
            Ok(part) => return Ok(Some(part)),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

impl SiteBody<'_> {
    /// Was it as long as its cap, so that there may be more?
    pub fn is_full(&self) -> bool {
        self.left == 0
    }
}

impl Read for SiteBody<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let read = Read::take(&mut self.part, self.left).read(buffer)?;
            if read > 0 || buffer.is_empty() || self.is_full() {
                self.left = self.left.saturating_sub(read as u64);
                return Ok(read);
            }
            match wait_for(&self.parts, self.stop)? {
                None => return Ok(0),
                Some(part) => self.part = std::io::Cursor::new(part?),
            }
        }
    }
}

fn retry_after(response: &minreq::ResponseLazy) -> Option<u64> {
    response
        .headers
        .get("retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Download tuning. Production uses `Tuning::default()`; tests shrink it.
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    /// Bytes per ranged request.
    pub chunk: u64,
    /// Total timeout of one chunk request (a stalled connection fails
    /// after this long).
    pub chunk_timeout_secs: u64,
    /// Total timeout of the single-request fallback (big book, slow wifi).
    pub whole_timeout_secs: u64,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning { chunk: 4 * 1024 * 1024, chunk_timeout_secs: 120, whole_timeout_secs: 3600 }
    }
}

/// Suffix of the partial download of a book: `.<filename>.kindled-part`.
/// Hidden, unique per delivered filename (not per stem — `A.azw3` and
/// `A.mobi` must not share one) and recognisable, so a stale one can be
/// swept without ever touching a file the user put there.
pub const PARTIAL_SUFFIX: &str = ".kindled-part";

pub fn partial_path(destination: &Path) -> PathBuf {
    let name = destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    destination.with_file_name(format!(".{name}{PARTIAL_SUFFIX}"))
}

/// Is `name` one of our partial downloads?
pub fn is_partial_name(name: &str) -> bool {
    name.len() > 1 + PARTIAL_SUFFIX.len() && name.starts_with('.') && name.ends_with(PARTIAL_SUFFIX)
}

/// Copies a response body to the end of `file` in 64 KiB reads, at most
/// `limit` bytes. Whatever was received is flushed even when the stream
/// breaks or a stop is requested midway: those bytes are a valid prefix and
/// the next attempt resumes after them. Returns the bytes written.
fn copy_body(
    mut response: minreq::ResponseLazy,
    file: &mut fs::File,
    limit: Option<u64>,
    stop: &dyn Fn() -> bool,
    halt: &dyn Fn() -> bool,
) -> Result<u64, ApiError> {
    let mut reads: u32 = 0;
    let mut writer = std::io::BufWriter::new(file);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    let outcome = loop {
        // `stop` is a flag read; `halt` (PAUSE file, userstore guard) costs
        // syscalls, so it is asked about once per MiB.
        reads = reads.wrapping_add(1);
        if stop() || (reads.is_multiple_of(16) && halt()) {
            break Err(ApiError::Interrupted);
        }
        let want = match limit {
            Some(limit) if total >= limit => break Ok(()),
            Some(limit) => buffer.len().min((limit - total) as usize),
            None => buffer.len(),
        };
        match response.read(&mut buffer[..want]) {
            Ok(0) => break Ok(()),
            Ok(read) => {
                if let Err(error) = writer.write_all(&buffer[..read]) {
                    break Err(ApiError::Io(error));
                }
                total += read as u64;
            }
            Err(error) => break Err(ApiError::Http(error.to_string())),
        }
    };
    writer.flush()?;
    outcome.map(|()| total)
}

impl<'a> Client<'a> {
    pub fn new(config: &'a Config) -> Self {
        Client { config }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.config.server_url, path)
    }

    fn get(&self, path: &str) -> minreq::Request {
        minreq::get(self.url(path))
            .with_follow_redirects(false)
            .with_header("X-Api-Token", &self.config.api_token)
            .with_timeout(REQUEST_TIMEOUT_SECS)
    }

    pub fn healthz(&self) -> Result<(), ApiError> {
        let response = minreq::get(self.url("/healthz"))
            .with_follow_redirects(false)
            .with_timeout(REQUEST_TIMEOUT_SECS)
            .send()
            .map_err(|e| ApiError::Http(e.to_string()))?;
        expect_ok(response.status_code, "/healthz")?;
        Ok(())
    }

    pub fn manifest(&self) -> Result<Manifest, ApiError> {
        with_retry("manifest fetch", RETRY_ATTEMPTS, || {
            let (status, body) =
                exchange(self.get("/api/v1/manifest"), MAX_MANIFEST_BYTES, "/api/v1/manifest")?;
            expect_ok(status, "/api/v1/manifest")?;
            let received_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|since| i64::try_from(since.as_secs()).ok());
            serde_json::from_slice::<Manifest>(&body)
                .map(|manifest| Manifest { received_at, ..manifest })
                .map_err(|e| ApiError::Http(format!("manifest parse: {e}")))
        })
    }

    /// One GET for a book file, optionally limited to `bytes=start-[end]`.
    /// The only place a download request is built. The status is NOT
    /// checked here: the callers react differently to 200, 206 and 4xx.
    fn request(
        &self,
        url: &str,
        range: Option<(u64, Option<u64>)>,
        timeout_secs: u64,
    ) -> Result<minreq::ResponseLazy, ApiError> {
        let header = range.map(|(start, end)| match end {
            Some(end) => format!("bytes={start}-{end}"),
            None => format!("bytes={start}-"),
        });
        with_retry(url, RETRY_ATTEMPTS, || {
            let mut request = self.get(url).with_timeout(timeout_secs);
            if let Some(header) = &header {
                request = request.with_header("Range", header.clone());
            }
            request.send_lazy().map_err(|e| ApiError::Http(e.to_string()))
        })
    }

    /// Downloads and verifies into a recognisable partial file next to
    /// `destination` (see `partial_path`) WITHOUT the final rename — the
    /// sync layer decides placement (replacing an indexed file needs a
    /// delete + rescan first or the catalog keeps stale metadata; verified
    /// on firmware 5.19.2).
    ///
    /// The file is fetched in ranged chunks (`Tuning::chunk` bytes, each
    /// with its own short timeout), so a dead connection — typical after a
    /// suspend/resume — costs one chunk timeout instead of an hour, resuming
    /// after an interruption is just "ask for the next byte", and the stop
    /// flag is looked at between reads. A server that answers 200 to a
    /// Range request cannot do chunks: the file is then fetched in one
    /// streamed request, as before.
    ///
    /// Either way the FULL file is rehashed from disk before returning —
    /// there is no hasher state carried over from whatever process wrote an
    /// existing prefix. A partial that is already complete and verifies (the
    /// previous pass downloaded it but stopped before placing it) is reused
    /// with no request at all. The data is fsynced before returning, so the
    /// rename the caller does next can't outlive the bytes on a power cut.
    #[cfg(test)]
    pub fn download_book_part(
        &self,
        item: &ManifestItem,
        destination: &Path,
    ) -> Result<PathBuf, ApiError> {
        self.download_book_part_halting(item, destination, &|| false)
    }

    /// `download_book_part` that also gives way to `halt` (the local PAUSE
    /// file, the userstore guard): asked before every request and about
    /// once per MiB while a body streams, so those stop a download within
    /// a chunk instead of after the whole file. The partial stays.
    pub fn download_book_part_halting(
        &self,
        item: &ManifestItem,
        destination: &Path,
        halt: &dyn Fn() -> bool,
    ) -> Result<PathBuf, ApiError> {
        self.download_book_part_with(
            item,
            destination,
            &crate::signals::stopping,
            halt,
            Tuning::default(),
        )
    }

    pub fn download_book_part_with(
        &self,
        item: &ManifestItem,
        destination: &Path,
        stop: &dyn Fn() -> bool,
        halt: &dyn Fn() -> bool,
        tuning: Tuning,
    ) -> Result<PathBuf, ApiError> {
        // Never `create_dir_all`: with the userstore unmounted that would
        // build the whole tree on the rootfs. The userstore guard has
        // already proven DOCUMENT_DIR's nearest ancestor is a real mount;
        // at most the dedicated folder itself is created, one level deep.
        if let Some(parent) = destination.parent() {
            if !parent.is_dir() {
                fs::create_dir(parent)?;
            }
        }
        let part = partial_path(destination);

        let mut offset = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if offset > 0 && offset == item.size {
            if hash_file(&part)? == item.sha256 {
                return Ok(part);
            }
            // Full length but wrong bytes: not a prefix of anything useful.
            fs::remove_file(&part)?;
            offset = 0;
        } else if offset > item.size {
            fs::remove_file(&part)?;
            offset = 0;
        }

        // O_NOFOLLOW: a link planted at the partial's name must not get the
        // book's bytes appended to whatever it points at.
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&part)?;
        let mut restarted = false;
        while offset < item.size {
            if stop() || halt() {
                return Err(ApiError::Interrupted);
            }
            let end = (offset + tuning.chunk).min(item.size) - 1;
            // A file that fits one chunk is a plain GET: no Range needed,
            // and no second request if the server does not know Range.
            let plain = offset == 0 && item.size <= tuning.chunk;
            let range = (!plain).then_some((offset, Some(end)));
            let response = self.request(&item.url, range, tuning.chunk_timeout_secs)?;
            match response.status_code {
                200 if plain => {
                    let got = copy_body(response, &mut file, Some(item.size), stop, halt)?;
                    if got == 0 {
                        return Err(ApiError::Http("the server sent an empty body".into()));
                    }
                    offset += got;
                }
                206 => {
                    let expected = format!("bytes {offset}-");
                    let content_range = response.headers.get("content-range");
                    if !content_range.is_some_and(|value| value.trim().starts_with(&expected)) {
                        return Err(ApiError::Http(format!(
                            "Content-Range {content_range:?} does not start at byte {offset}"
                        )));
                    }
                    // A file that changed size since the manifest was built
                    // is a different file: stop before the rest of it is
                    // downloaded just to fail the checksum.
                    let total_matches = content_range
                        .and_then(|value| value.trim().rsplit_once('/'))
                        .is_some_and(|(_, total)| {
                            total == "*" || total.parse::<u64>().is_ok_and(|t| t == item.size)
                        });
                    if !total_matches {
                        return Err(ApiError::Http(format!(
                            "Content-Range {content_range:?} does not describe a {}-byte file",
                            item.size
                        )));
                    }
                    let got = copy_body(response, &mut file, Some(end - offset + 1), stop, halt)?;
                    if got == 0 {
                        return Err(ApiError::Http("the server sent an empty chunk".into()));
                    }
                    offset += got;
                }
                // The server ignores Range: no chunks possible. One
                // streamed request for the whole file, from scratch.
                200 => {
                    // A prefix is worth keeping: only a body that announces
                    // the whole file may replace it (a captive portal or
                    // proxy page answering 200 must not wipe a good 80%).
                    if offset > 0 {
                        let announced = response
                            .headers
                            .get("content-length")
                            .and_then(|value| value.trim().parse::<u64>().ok());
                        if announced != Some(item.size) {
                            return Err(ApiError::Http(format!(
                                "the server answered 200 to a Range request with a body of {announced:?} \
                                 bytes (expected {}); keeping the partial download",
                                item.size
                            )));
                        }
                    }
                    drop(response);
                    file.set_len(0)?;
                    if let Err(error) = self.stream_whole(item, &mut file, stop, halt, tuning) {
                        // Whatever was written (a body longer than the
                        // manifest says, a full disk) is not a prefix worth
                        // keeping; only a stop request leaves it.
                        if !matches!(error, ApiError::Interrupted) {
                            fs::remove_file(&part).ok();
                        }
                        return Err(error);
                    }
                    break;
                }
                416 if offset > 0 && !restarted => {
                    // The partial we hold does not correspond to what the
                    // server has any more (416 for a stale/oversized one
                    // after the file changed) — drop it and fetch afresh.
                    // Any other 4xx (a proxy's 401/403/404 mid-redeploy) says
                    // nothing about the partial and leaves it for the retry.
                    let status = 416;
                    logln!(
                        "download resume for {} rejected ({status}); restarting from scratch",
                        item.title
                    );
                    file.set_len(0)?;
                    offset = 0;
                    restarted = true;
                }
                status => {
                    expect_ok(status, &item.url)?;
                    return Err(ApiError::Http(format!(
                        "unexpected status {status} for a request to {}",
                        item.url
                    )));
                }
            }
        }
        file.sync_all()?;
        drop(file);

        // Always rehash the full file from disk (see doc comment above).
        let actual = hash_file(&part)?;
        if actual != item.sha256 {
            fs::remove_file(&part).ok();
            return Err(ApiError::ChecksumMismatch {
                expected: item.sha256.clone(),
                actual,
            });
        }

        Ok(part)
    }

    /// The fallback for servers without Range support: the whole body of one
    /// plain GET, streamed into the (emptied) partial file.
    fn stream_whole(
        &self,
        item: &ManifestItem,
        file: &mut fs::File,
        stop: &dyn Fn() -> bool,
        halt: &dyn Fn() -> bool,
        tuning: Tuning,
    ) -> Result<(), ApiError> {
        if stop() || halt() {
            return Err(ApiError::Interrupted);
        }
        logln!("{}: the server ignores Range requests; downloading in one piece", item.title);
        let response = self.request(&item.url, None, tuning.whole_timeout_secs)?;
        expect_ok(response.status_code, &item.url)?;
        // One byte more than the manifest allows is enough to know it is
        // wrong; the size is the same limit MIN_FREE_MB was checked against.
        let got = copy_body(response, file, Some(item.size.saturating_add(1)), stop, halt)?;
        if got > item.size {
            return Err(ApiError::Http(format!(
                "the server sent more than the {} bytes the manifest announces for {}",
                item.size, item.title
            )));
        }
        Ok(())
    }

    /// The tiny "did anything change?" probe backing the fast-poll loop.
    pub fn queue_version(&self) -> Result<u64, ApiError> {
        #[derive(Deserialize)]
        struct QueueVersion {
            version: u64,
        }
        let path = "/api/v1/queue_version";
        let (status, body) = exchange(self.get(path), MAX_SMALL_BYTES, path)?;
        expect_ok(status, path)?;
        let parsed: QueueVersion = serde_json::from_slice(&body)
            .map_err(|e| ApiError::Http(format!("queue_version parse: {e}")))?;
        Ok(parsed.version)
    }

    /// Small binary fetch (thumbnails).
    pub fn download_bytes(&self, path: &str) -> Result<Vec<u8>, ApiError> {
        let (status, body) =
            exchange(self.get(path).with_timeout(120), MAX_THUMBNAIL_BYTES, path)?;
        expect_ok(status, path)?;
        Ok(body)
    }

    /// A Folio Home cover (capped at `MAX_HOME_COVER_BYTES`, 60 s). No retry
    /// loop of its own: the next pass tries again.
    pub fn download_home_cover(&self, path: &str) -> Result<Vec<u8>, ApiError> {
        let (status, body) = exchange(self.get(path).with_timeout(60), MAX_HOME_COVER_BYTES, path)?;
        expect_ok(status, path)?;
        Ok(body)
    }

    /// One attempt of a catalog request: no retry loop, redirects never
    /// followed, the whole exchange limited to `timeout_secs`. Any HTTP
    /// answer is returned as it is; only the lack of one is an error.
    fn catalog_send(
        &self,
        request: minreq::Request,
        timeout_secs: u64,
        cap: usize,
    ) -> Result<CatalogAnswer, CatalogTransport> {
        let response = request
            .with_follow_redirects(false)
            .with_header("X-Api-Token", &self.config.api_token)
            .with_timeout(timeout_secs)
            .send_lazy()
            .map_err(|error| {
                if is_offline(&error) {
                    CatalogTransport::Offline
                } else {
                    CatalogTransport::NoAnswer
                }
            })?;
        let status = response.status_code;
        let retry_after = retry_after(&response);
        let mut body = Vec::new();
        Read::take(response, cap as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| CatalogTransport::NoAnswer)?;
        Ok(CatalogAnswer {
            status,
            retry_after,
            body,
        })
    }

    /// `GET` of a catalog path (screen, cover).
    pub fn catalog_get(
        &self,
        path: &str,
        timeout_secs: u64,
        cap: usize,
    ) -> Result<CatalogAnswer, CatalogTransport> {
        self.catalog_send(minreq::get(self.url(path)), timeout_secs, cap)
    }

    /// `POST` with no body (send, remove, keep).
    pub fn catalog_post(
        &self,
        path: &str,
        timeout_secs: u64,
    ) -> Result<CatalogAnswer, CatalogTransport> {
        self.catalog_send(
            minreq::post(self.url(path)).with_body(Vec::new()),
            timeout_secs,
            crate::catalog_api::MAX_ANSWER,
        )
    }

    /// POST a JSON body (device status, removal acks) and return the
    /// answer, which must be JSON containing `"ok": true` — a bare 2xx (a
    /// captive portal, a proxy page) confirms nothing. Both callers are
    /// idempotent (posting status twice, or acking an already-acked removal,
    /// is harmless), so this is safe to retry.
    pub fn post_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, ApiError> {
        with_retry(path, RETRY_ATTEMPTS, || {
            let request = minreq::post(self.url(path))
                .with_follow_redirects(false)
                .with_header("X-Api-Token", &self.config.api_token)
                .with_header("Content-Type", "application/json")
                .with_timeout(60)
                .with_body(body.to_string());
            let (status, answer) = exchange(request, MAX_SMALL_BYTES, path)?;
            expect_ok(status, path)?;
            confirmed_json(&answer, path)
        })
    }

    /// Uploads the whole My Clippings.txt.
    pub fn put_clippings(&self, path: &str, body: Vec<u8>) -> Result<(), ApiError> {
        self.put_whole(path, "text/plain", body).map(|_| ())
    }

    /// Uploads the Kindle's vocabulary file, a SQLite database, as it is.
    pub fn put_vocabulary(&self, path: &str, body: Vec<u8>) -> Result<VocabularyAnswer, ApiError> {
        let answer = self.put_whole(path, "application/octet-stream", body)?;
        serde_json::from_slice(&answer)
            .map_err(|error| ApiError::Unconfirmed(format!("{path}: {error}")))
    }

    /// Uploads one whole file and returns the answer's body. Re-uploading the
    /// same bytes on retry is harmless (it's a full replace, not an append).
    fn put_whole(&self, path: &str, content_type: &str, body: Vec<u8>) -> Result<Vec<u8>, ApiError> {
        with_retry(path, RETRY_ATTEMPTS, || {
            let request = minreq::put(self.url(path))
                .with_follow_redirects(false)
                .with_header("X-Api-Token", &self.config.api_token)
                .with_header("Content-Type", content_type)
                .with_timeout(120)
                .with_body(body.clone());
            let (status, answer) = exchange(request, MAX_SMALL_BYTES, path)?;
            expect_ok(status, path)?;
            Ok(answer)
        })
    }

    /// The newest bundle the server holds for this book: `reader`'s own
    /// (`X-Reader-Id`) when the live sidecar has a holder, otherwise the one
    /// of the delivery's owner, as before reader positions.
    pub fn fetch_reading_state(
        &self,
        book_id: &str,
        reader: Option<&str>,
    ) -> Result<Option<Bundle>, ApiError> {
        let path = format!("/api/v1/books/{book_id}/reading_state");
        // A bundle can be sizeable: its own timeout, like the other transfers.
        let mut request = self.get(&path).with_timeout(120);
        if let Some(reader) = reader {
            request = request.with_header(READER_HEADER, reader);
        }
        let response = request.send_lazy().map_err(|e| ApiError::Http(e.to_string()))?;
        let text = response
            .headers
            .get(&TEXT_HEADER.to_ascii_lowercase())
            .map(|text| text.trim().to_string())
            .filter(|text| crate::home_page::valid_sha(text));
        let (status, bytes) = received(response, crate::sdr::MAX_BUNDLE_BYTES, &path)?;
        if status == 404 {
            return Ok(None);
        }
        expect_ok(status, &path)?;
        Ok(Some(Bundle { bytes, text }))
    }

    /// Where places in the file `from` of a book are in its file `to` (both by
    /// sha256); at most [`MAX_PLACES`] of each. `Ok(None)`: Folio says it does
    /// not know the one or the other. An answer that does not fit the question
    /// is an error, like none.
    pub fn places(
        &self,
        book_id: &str,
        (from, to): (&str, &str),
        offsets: &[u64],
        ranges: &[(u64, u64)],
    ) -> Result<Option<Places>, ApiError> {
        #[derive(Deserialize)]
        struct At {
            at: u64,
        }
        #[derive(Deserialize)]
        struct Answer {
            offsets: Vec<At>,
            ranges: Vec<Option<(u64, u64)>>,
        }
        let path = format!("/api/v1/books/{book_id}/places");
        let question = serde_json::json!({
            "from": from, "to": to, "offsets": offsets, "ranges": ranges
        })
        .to_string();
        with_retry(&path, RETRY_ATTEMPTS, || {
            let request = minreq::post(self.url(&path))
                .with_follow_redirects(false)
                .with_header("X-Api-Token", &self.config.api_token)
                .with_header("Content-Type", "application/json")
                .with_timeout(60)
                .with_body(question.clone());
            let (status, body) = exchange(request, MAX_SMALL_BYTES, &path)?;
            // As for an upload: only the API's own 404 is an answer.
            if status == 404 && is_api_error_body(&body) {
                return Ok(None);
            }
            expect_ok(status, &path)?;
            let answer: Answer = serde_json::from_slice(&body)
                .map_err(|error| ApiError::Unconfirmed(format!("{path}: {error}")))?;
            let fits = answer.offsets.len() == offsets.len()
                && answer.ranges.len() == ranges.len()
                && answer.ranges.iter().flatten().all(|(start, end)| start <= end);
            if !fits {
                return Err(ApiError::Unconfirmed(format!("{path}: not an answer to the question")));
            }
            Ok(Some(Places {
                offsets: answer.offsets.iter().map(|place| place.at).collect(),
                ranges: answer.ranges,
            }))
        })
    }

    /// Where `reader` left the book on the website, asked right before it is
    /// opened: one attempt, and no longer than `timeout_secs`. `Ok(None)`:
    /// Folio has no page to offer. A server without the endpoint is a 404.
    pub fn resume(
        &self,
        book_id: &str,
        reader: &str,
        timeout_secs: u64,
    ) -> Result<Option<ResumeOffer>, ApiError> {
        let path = format!("/api/v1/books/{book_id}/resume");
        let request = self
            .get(&path)
            .with_header(READER_HEADER, reader)
            .with_timeout(timeout_secs);
        let (status, body) = exchange(request, MAX_SMALL_BYTES, &path)?;
        expect_ok(status, &path)?;
        let mut answer = confirmed_json(&body, &path)?;
        Ok(answer.get_mut("resume").map(serde_json::Value::take).and_then(resume_from))
    }

    /// Uploads the `.sdr` bundle, replacing whatever the server has for this
    /// book — safe to retry (same bytes, same mtime). A 2xx only counts when
    /// the answer says `"ok": true` and its `sha256` equals the SHA-256 of
    /// the bytes sent; anything else is an error and the caller keeps its
    /// watermark. A bundle over the server's cap is refused up front.
    /// `reader` says whose sidecar this is (`X-Reader-Id`); without it the
    /// server files the bundle under the delivery's owner, as before reader
    /// positions. A reader the server does not know is a 422. `text` is the
    /// sha256 of the file the offsets in it count in, empty when not known.
    pub fn push_reading_state(
        &self,
        book_id: &str,
        bundle: &[u8],
        mtime: u64,
        reader: Option<&str>,
        text: &str,
    ) -> Result<(), ApiError> {
        let path = format!("/api/v1/books/{book_id}/reading_state");
        if bundle.len() > crate::sdr::MAX_BUNDLE_BYTES {
            return Err(ApiError::TooLarge(format!(
                "sidecar bundle of {} bytes (cap {})",
                bundle.len(),
                crate::sdr::MAX_BUNDLE_BYTES
            )));
        }
        let expected = hex(&Sha256::digest(bundle));
        with_retry(&path, RETRY_ATTEMPTS, || {
            let mut request = minreq::put(self.url(&path))
                .with_follow_redirects(false)
                .with_header("X-Api-Token", &self.config.api_token)
                .with_header("X-Sdr-Mtime", mtime.to_string())
                .with_header("Content-Type", "application/gzip")
                .with_timeout(120)
                .with_body(bundle.to_vec());
            if let Some(reader) = reader {
                request = request.with_header(READER_HEADER, reader);
            }
            if !text.is_empty() {
                request = request.with_header(TEXT_HEADER, text);
            }
            let (status, answer) = exchange(request, MAX_SMALL_BYTES, &path)?;
            // Only the Folio API's own 404 (a JSON error body) may be read
            // as "the server no longer knows this book". A bare 404 from a
            // reverse proxy mid-redeploy must stay an ordinary, retryable
            // failure: callers discard the sidecar on a real not-found.
            if status == 404 && !is_api_error_body(&answer) {
                return Err(ApiError::Http(format!(
                    "404 without the Folio API error body from {path} (proxy?)"
                )));
            }
            // The API's own "unknown reader", by its body: any other 422
            // (a bundle it cannot read) says nothing about the reader.
            if status == 422 && is_unknown_reader_body(&answer) {
                return Err(ApiError::UnknownReader(path.clone()));
            }
            expect_ok(status, &path)?;
            let confirmation = confirmed_json(&answer, &path)?;
            match confirmation.get("sha256").and_then(|v| v.as_str()) {
                Some(stored) if stored.eq_ignore_ascii_case(&expected) => Ok(()),
                other => Err(ApiError::Unconfirmed(format!(
                    "{path}: server stored sha256 {other:?}, we sent {expected}"
                ))),
            }
        })
    }
}

/// Is `body` the JSON error object the Folio API renders (`{"error": …}`)?
fn is_api_error_body(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .map(|value| value.get("error").is_some())
        .unwrap_or(false)
}

/// Is `body` exactly the API's `{"error":"unknown reader"}`?
fn is_unknown_reader_body(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .is_ok_and(|value| value.get("error").and_then(|error| error.as_str()) == Some("unknown reader"))
}

/// 2xx passes. Redirects are never followed (minreq would resend the
/// token to whatever host the Location names), so a 3xx is reported as a
/// transient transport-style error: a captive portal or a proxy hiccup, not
/// a verdict from the Folio API.
fn expect_ok(status: i32, url: &str) -> Result<(), ApiError> {
    if (200..300).contains(&status) {
        Ok(())
    } else if (300..400).contains(&status) {
        Err(ApiError::Http(format!("unexpected redirect ({status}) for {url}; not following")))
    } else {
        Err(ApiError::Status(status, url.to_string()))
    }
}

/// Number of attempts (not extra retries) `with_retry` makes for the small
/// set of idempotent calls it wraps. Kept low: a Kindle runs on battery and
/// flaky wifi, so we want to fail fast, not hammer a struggling server.
const RETRY_ATTEMPTS: u32 = 3;

/// Is `error` worth a retry? Reuses the classification `ApiError` already
/// encodes: `Http` is a transport-level failure (DNS, connect, timeout,
/// connection reset — minreq folds all of these into one variant, see
/// `minreq::Error`), which is exactly the kind of thing that can succeed a
/// moment later. `Status` is only retried for 429 (rate limited) and 5xx
/// (server trouble); any other 4xx (404, 400, ...) is the server telling us
/// plainly that retrying won't help. `Io` and `ChecksumMismatch` are local/
/// content problems a retry of the same request will not fix.
fn is_transient(error: &ApiError) -> bool {
    match error {
        ApiError::Http(_) => true,
        ApiError::Status(code, _) => *code == 429 || (500..600).contains(code),
        ApiError::Io(_) => false,
        ApiError::ChecksumMismatch { .. } => false,
        ApiError::UnsafePath(_) => false,
        ApiError::Unconfirmed(_) => false,
        ApiError::TooLarge(_) => false,
        ApiError::UnknownReader(_) => false,
        ApiError::Interrupted => false,
    }
}

/// Exponential backoff with a little jitter, capped low on purpose — total
/// extra wait across `RETRY_ATTEMPTS` attempts is a handful of seconds, not
/// minutes, because this can run on every sync pass on battery power.
fn backoff_delay(attempt: u32) -> Duration {
    const BASE: Duration = Duration::from_millis(750);
    const CAP: Duration = Duration::from_secs(3);
    let scaled = BASE.saturating_mul(1u32 << attempt.saturating_sub(1).min(4));
    scaled.min(CAP) + Duration::from_millis(jitter_ms(250))
}

/// A little std-only pseudo-randomness (no `rand` dependency) so retries
/// from a fresh process don't all sleep the exact same duration. Not
/// security-sensitive — this only spaces out backoff sleeps.
fn jitter_ms(cap: u64) -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    if cap == 0 {
        return 0;
    }
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    hasher.finish() % cap
}

/// Retries `f` with exponential backoff, but only for transient errors (see
/// [`is_transient`]) — a terminal error (404, malformed body, ...) returns
/// immediately on the first attempt. `label` is only used in the log line.
pub fn with_retry<T>(
    label: &str,
    max_attempts: u32,
    f: impl FnMut() -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    with_retry_delayed(label, max_attempts, backoff_delay, f)
}

/// Same as [`with_retry`], but with the backoff function injected so tests
/// can exercise the retry/attempt-counting logic without actually sleeping.
fn with_retry_delayed<T>(
    label: &str,
    max_attempts: u32,
    delay_for: impl Fn(u32) -> Duration,
    mut f: impl FnMut() -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match f() {
            Ok(value) => return Ok(value),
            Err(error) if attempt < max_attempts && is_transient(&error) => {
                let delay = delay_for(attempt);
                logln!(
                    "{label}: attempt {attempt}/{max_attempts} failed ({error}), retrying in {delay:?}"
                );
                thread::sleep(delay);
            }
            Err(error) => return Err(error),
        }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// SHA-256 of a file's full contents, read back from disk. Used to verify a
/// download regardless of whether it was written in one pass or resumed
/// across multiple process invocations.
pub fn hash_file(path: &Path) -> Result<String, ApiError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_manifest_json() {
        let json = r#"{
            "version": 2,
            "generated_at": 1,
            "items": [{
                "id": "abc", "title": "T", "author": null, "series": null,
                "format": "azw3", "filename": "T.azw3", "size": 10,
                "sha256": "aa", "url": "/api/v1/books/abc/file?fmt=azw3",
                "reading_state": {"mtime": 5, "sha256": "bb", "size": 3,
                                   "device_id": 1, "url": "/api/v1/books/abc/reading_state"}
            }]
        }"#;
        let manifest: Manifest = serde_json::from_str(json).unwrap();
        assert_eq!(manifest.items.len(), 1);
        let item = &manifest.items[0];
        assert_eq!(item.id, "abc");
        assert_eq!(item.reading_state.as_ref().unwrap().mtime, 5);
        // v2 server: the v3 fields default to empty.
        assert!(manifest.removals.is_empty());
        assert!(manifest.status_url.is_none());
        assert!(item.thumbnail.is_none());
        // No device_settings key at all -> None ("do nothing"), never a
        // defaulted all-false policy (which would mean "revert").
        assert!(manifest.device_settings.is_none());
    }

    #[test]
    fn device_settings_present_is_distinct_from_absent() {
        let manifest: Manifest = serde_json::from_str(
            r#"{"items": [], "device_settings": {"modern_reader": false, "freeze_experiments": false}}"#,
        )
        .unwrap();
        assert_eq!(manifest.device_settings, Some(DeviceSettings::default()));

        let manifest: Manifest = serde_json::from_str(
            r#"{"items": [], "device_settings": {"modern_reader": true}}"#,
        )
        .unwrap();
        let settings = manifest.device_settings.unwrap();
        assert!(settings.modern_reader);
        assert!(!settings.freeze_experiments);

        let manifest: Manifest =
            serde_json::from_str(r#"{"items": [], "device_settings": null}"#).unwrap();
        assert!(manifest.device_settings.is_none());
    }

    #[test]
    fn only_a_json_error_object_counts_as_the_apis_own_404() {
        assert!(is_api_error_body(br#"{"error":"book not found"}"#));
        assert!(!is_api_error_body(b"404 page not found\n"));
        assert!(!is_api_error_body(b""));
        assert!(!is_api_error_body(b"<html>404</html>"));
        assert!(!is_api_error_body(br#"{"message":"nope"}"#));
        assert!(!is_api_error_body(br#"["error"]"#));
    }

    #[test]
    fn only_the_apis_own_body_says_unknown_reader() {
        assert!(is_unknown_reader_body(br#"{"error":"unknown reader"}"#));
        assert!(is_unknown_reader_body(br#"{"error": "unknown reader", "more": 1}"#));
        for other in [
            &br#"{"error":"invalid bundle"}"#[..],
            br#"{"error":"Unknown reader"}"#,
            br#"{"message":"unknown reader"}"#,
            br#""unknown reader""#,
            b"unknown reader",
            b"",
        ] {
            assert!(!is_unknown_reader_body(other), "{}", String::from_utf8_lossy(other));
        }
        // It stays a refusal for good, and is never tried again as it is.
        let error = ApiError::UnknownReader("/api/v1/books/a/reading_state".into());
        assert!(error.is_definitive_rejection() && !is_transient(&error) && !error.is_not_found());
        assert!(error.to_string().contains("422"), "{error}");
    }

    #[test]
    fn is_not_found_only_matches_a_404_status() {
        assert!(ApiError::Status(404, "u".into()).is_not_found());
        assert!(!ApiError::Status(403, "u".into()).is_not_found());
        assert!(!ApiError::Status(500, "u".into()).is_not_found());
        assert!(!ApiError::Http("404".into()).is_not_found());
    }

    #[test]
    fn a_complete_verified_part_is_reused_without_any_request() {
        let dir = std::env::temp_dir().join(format!("kindled-api-part-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let destination = dir.join("T.azw3");
        let part = partial_path(&destination);
        fs::write(&part, b"book-bytes").unwrap();

        // Nothing listens here: any request would fail the call.
        let config = Config::defaults("http://127.0.0.1:1", &dir, &dir);
        let item = ManifestItem {
            id: "a".into(),
            title: "T".into(),
            author: None,
            format: "azw3".into(),
            filename: "T.azw3".into(),
            size: 10,
            sha256: hex(&Sha256::digest(b"book-bytes")),
            url: "/api/v1/books/a/file".into(),
            thumbnail: None,
            reading_state: None,
            reading_states: BTreeMap::new(),
            home: None,
            resume: BTreeMap::new(),
        };

        let got = Client::new(&config).download_book_part(&item, &destination).unwrap();
        assert_eq!(got, part);
        assert_eq!(fs::read(&part).unwrap(), b"book-bytes");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_v3_manifest_fields() {
        let json = r#"{
            "version": 3,
            "generated_at": 1,
            "items": [{
                "id": "abc", "title": "T", "author": null, "series": null,
                "format": "azw3", "filename": "T.azw3", "size": 10,
                "sha256": "aa", "url": "/api/v1/books/abc/file?fmt=azw3",
                "thumbnail": {"url": "/api/v1/books/abc/thumbnail",
                               "filename": "thumbnail_uuid_EBOK_portrait.jpg"},
                "reading_state": null
            }],
            "removals": [{
                "id": "gone", "delivery_id": 7, "filename": "Old.azw3",
                "thumbnail_filename": null, "reason": "finished",
                "ack_url": "/api/v1/removals/7/ack"
            }],
            "status_url": "/api/v1/device/status",
            "clippings_url": "/api/v1/clippings",
            "vocabulary_url": "/api/v1/vocabulary"
        }"#;
        let manifest: Manifest = serde_json::from_str(json).unwrap();
        let thumb = manifest.items[0].thumbnail.as_ref().unwrap();
        assert_eq!(thumb.filename, "thumbnail_uuid_EBOK_portrait.jpg");
        assert_eq!(manifest.removals.len(), 1);
        assert_eq!(manifest.removals[0].id, "gone");
        assert_eq!(manifest.removals[0].reason.as_deref(), Some("finished"));
        assert_eq!(manifest.removals[0].ack_url, "/api/v1/removals/7/ack");
        assert_eq!(manifest.status_url.as_deref(), Some("/api/v1/device/status"));
        assert_eq!(manifest.clippings_url.as_deref(), Some("/api/v1/clippings"));
        assert_eq!(manifest.vocabulary_url.as_deref(), Some("/api/v1/vocabulary"));
    }

    // ---- reader profiles ----

    /// A manifest with `extra` appended to its members (`, "readers": ...`).
    fn manifest_with(extra: &str) -> Manifest {
        serde_json::from_str(&format!(r#"{{"version": 4, "items": []{extra}}}"#))
            .expect("the manifest itself must always parse")
    }

    #[test]
    fn readers_are_optional_and_parsed_when_they_are_whole() {
        // An older server: no readers, no default.
        let old = manifest_with("");
        assert!(old.readers.is_empty());
        assert_eq!(old.default_reader, None);
        // The switch off: an empty list and a null default.
        let off = manifest_with(r#", "readers": [], "default_reader": null"#);
        assert!(off.readers.is_empty());
        assert_eq!(off.default_reader, None);

        let whole = manifest_with(
            r#", "readers": [
                {"id": "1", "name": "Nicola",
                 "stats": {"streak_days": 3, "week_minutes": 95, "finished_year": 4},
                 "quote": {"text": "A highlight from this reader's notes.", "title": "Stoner"}},
                {"id": "2", "name": "Serena", "stats": null, "quote": null}
            ], "default_reader": "1""#,
        );
        assert_eq!(whole.default_reader.as_deref(), Some("1"));
        assert_eq!(
            whole.readers,
            vec![
                Reader {
                    id: "1".into(),
                    name: "Nicola".into(),
                    streak_days: Some(3),
                    week_minutes: Some(95),
                    finished_year: Some(4),
                    quote: Some(Quote {
                        text: "A highlight from this reader's notes.".into(),
                        title: "Stoner".into()
                    }),
                    child: false,
                },
                Reader {
                    id: "2".into(),
                    name: "Serena".into(),
                    streak_days: None,
                    week_minutes: None,
                    finished_year: None,
                    quote: None,
                    child: false,
                },
            ]
        );
    }

    #[test]
    fn a_child_and_the_code_are_read_only_when_they_are_what_they_should_be() {
        let digest = "a".repeat(64);
        let manifest = manifest_with(&format!(
            r#", "readers": [
                {{"id": "1", "name": "Nicola", "child": false}},
                {{"id": "5", "name": "Egon", "child": true}},
                {{"id": "6", "name": "Elmer", "child": "yes"}}
            ], "leave_code": "{digest}""#
        ));
        let children: Vec<bool> = manifest.readers.iter().map(|reader| reader.child).collect();
        assert_eq!(children, [false, true, false]);
        assert_eq!(manifest.leave_code.as_deref(), Some(digest.as_str()));
        // Never the code itself, and never a digest this build cannot compare.
        for bad in ["null", "4711", r#""4711""#, "[]", &format!("\"{}\"", "A".repeat(64))] {
            let manifest = manifest_with(&format!(", \"leave_code\": {bad}, \"paused\": true"));
            assert_eq!(manifest.leave_code, None, "{bad}");
            assert!(manifest.paused, "{bad}");
        }
        assert_eq!(manifest_with("").leave_code, None);
    }

    #[test]
    fn a_book_suits_only_the_children_its_list_names() {
        let children = |list: &str| {
            manifest_with_home(&format!(
                ", \"home\": {{\"progress_percent\": 42.5, \"children\": {list}}}"
            ))
            .items[0]
                .home
                .clone()
                .expect("the rest of home is read as ever")
                .children
        };
        assert_eq!(children(r#"["5", "7"]"#), ["5", "7"]);
        assert_eq!(children(r#"["x", 5, "", null, "7"]"#), ["7"]);
        for nobody in ["[]", "null", "\"5\"", "5", r#"{"5": true}"#] {
            assert!(children(nobody).is_empty(), "{nobody}");
        }
        assert!(manifest_with_home("").items[1].home.as_ref().unwrap().children.is_empty());
    }

    #[test]
    fn a_malformed_readers_member_means_no_readers_and_never_a_failed_manifest() {
        for bad in [
            "null",
            "7",
            r#""x""#,
            "{}",
            r#"[1, "a", null, [], {}]"#,
            r#"[{"id": 1, "name": "Number"}]"#,
            r#"[{"id": "1"}]"#,
            r#"[{"name": "Nobody"}]"#,
            r#"[{"id": "x1", "name": "Letters"}]"#,
            r#"[{"id": "", "name": "Empty"}]"#,
            r#"[{"id": "1234567890", "name": "Ten digits"}]"#,
            r#"[{"id": "-1", "name": "Signed"}]"#,
            r#"[{"id": "1", "name": 5}]"#,
            r#"[{"id": "1", "name": " \u0007\t "}]"#,
        ] {
            let manifest = manifest_with(&format!(
                ", \"readers\": {bad}, \"default_reader\": 5, \"paused\": true"
            ));
            assert!(manifest.readers.is_empty(), "{bad}");
            assert_eq!(manifest.default_reader, None, "{bad}");
            // The rest of the manifest is read as ever.
            assert!(manifest.paused && manifest.check_version().is_ok(), "{bad}");
        }
        for bad in [r#""one""#, r#""""#, r#""12 ""#, "1", "[\"1\"]", "{}"] {
            let manifest = manifest_with(&format!(", \"default_reader\": {bad}"));
            assert_eq!(manifest.default_reader, None, "{bad}");
        }
    }

    #[test]
    fn readers_are_cleaned_clipped_deduplicated_and_at_most_six() {
        let many: Vec<String> = (1..=9)
            .map(|n| format!(r#"{{"id": "{n}", "name": "Reader {n}"}}"#))
            .collect();
        let manifest = manifest_with(&format!(", \"readers\": [{}]", many.join(",")));
        let ids: Vec<&str> = manifest.readers.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3", "4", "5", "6"]);
        assert_eq!(manifest.readers.len(), MAX_READERS);

        let long_quote = "q".repeat(400);
        let long_title = "t".repeat(200);
        let manifest = manifest_with(&format!(
            r#", "readers": [
                {{"id": "1", "name": "  Nico\nla  the  very long name that goes on and on  ",
                  "stats": {{"streak_days": -1, "week_minutes": "95", "finished_year": 4.5}},
                  "quote": {{"text": "", "title": "No words"}}}},
                {{"id": "1", "name": "Twin"}},
                "junk",
                {{"id": "2", "name": "<b>Ser</b>", "stats": [], "quote": {{"text": " x\u0000y ", "title": 7}}}},
                {{"id": "3", "name": "Third", "stats": {{"streak_days": 4294967296, "week_minutes": 0}},
                  "quote": "words"}},
                {{"id": "4", "name": "Fourth", "quote": {{"text": "{long_quote}", "title": "{long_title}"}}}}
            ]"#
        ));
        let names: Vec<&str> = manifest.readers.iter().map(|r| r.name.as_str()).collect();
        // The second "1" and the junk entry are gone; markup is text like any other.
        assert_eq!(names.len(), 4);
        assert_eq!(names[0], "Nico la  the  very long");
        assert!(names[0].chars().count() <= MAX_READER_NAME);
        assert_eq!(names[1], "<b>Ser</b>");
        let first = &manifest.readers[0];
        assert_eq!(
            (first.streak_days, first.week_minutes, first.finished_year),
            (None, None, None)
        );
        // A quote without words is no quote.
        assert_eq!(first.quote, None);
        assert_eq!(
            manifest.readers[1].quote,
            Some(Quote {
                text: "x y".into(),
                title: String::new()
            })
        );
        // A count that does not fit is no count; zero is a number.
        assert_eq!(manifest.readers[2].streak_days, None);
        assert_eq!(manifest.readers[2].week_minutes, Some(0));
        assert_eq!(manifest.readers[2].quote, None);
        let quote = manifest.readers[3].quote.as_ref().unwrap();
        assert_eq!(quote.text.chars().count(), MAX_QUOTE_TEXT);
        assert_eq!(quote.title.chars().count(), MAX_QUOTE_TITLE);
    }

    #[test]
    fn reader_ids_are_one_to_nine_digits() {
        for good in ["1", "42", "999999999", "007"] {
            assert!(valid_reader_id(good), "{good}");
        }
        for bad in ["", "1234567890", "1a", "a", "-1", "1 ", " 1", "1.0", "\u{661}", "1&u=2", "1/2"] {
            assert!(!valid_reader_id(bad), "{bad:?}");
        }
        assert_eq!(clean_text("  a\u{0}b\tc  ", 24), "a b c");
        assert_eq!(clean_text("abcdef", 3), "abc");
        assert_eq!(clean_text("ab   cd", 3), "ab");
        assert_eq!(clean_text("\u{7}", 24), "");
        assert_eq!(clean_text("\u{e9}\u{e9}\u{e9}", 2), "\u{e9}\u{e9}");
    }

    #[test]
    fn the_owner_of_an_item_is_read_leniently_and_never_costs_its_home_data() {
        for (reader, expected) in [
            (r#""2""#, Some("2")),
            (r#""999999999""#, Some("999999999")),
            ("null", None),
            ("2", None),
            (r#""two""#, None),
            (r#""""#, None),
            ("{}", None),
            (r#"["2"]"#, None),
        ] {
            let manifest = manifest_with_home(&format!(
                ", \"home\": {{\"progress_percent\": 42.5, \"reader\": {reader}}}"
            ));
            let home = manifest.items[0].home.as_ref().expect(reader);
            assert_eq!(home.reader.as_deref(), expected, "{reader}");
            assert_eq!(home.progress_percent, Some(42.5), "{reader}");
        }
        // An older server says nothing about it.
        assert_eq!(manifest_with_home("").items[1].home.as_ref().unwrap().reader, None);
    }

    #[test]
    fn the_states_per_reader_are_read_leniently_and_never_cost_the_manifest() {
        // Absent (an older server, or reader profiles off): no entry.
        let manifest = manifest_with_home("");
        assert!(manifest.items[0].reading_states.is_empty());

        let manifest = manifest_with_home(
            r#", "reading_state": {"mtime": 5, "sha256": "bb", "size": 3, "device_id": 1,
                                    "url": "/api/v1/books/a/reading_state"},
                 "reading_states": {
                   "1": {"mtime": 7, "sha256": "cc", "size": 3, "device_id": 1},
                   "2": {"mtime": 9, "size": 4, "device_id": 2, "later": {"member": true}},
                   "3": {"sha256": "no mtime"},
                   "4": [11, "dd"],
                   "5": null,
                   "6": 12,
                   "x": {"mtime": 13},
                   "1234567890": {"mtime": 14}
                 }"#,
        );
        let states = &manifest.items[0].reading_states;
        assert_eq!(states.keys().collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!((states["1"].mtime, states["1"].sha256.as_deref()), (7, Some("cc")));
        assert_eq!((states["2"].mtime, states["2"].sha256.as_deref()), (9, None));
        // The unnamed state beside it is untouched.
        assert_eq!(manifest.items[0].reading_state.as_ref().unwrap().mtime, 5);

        // A member of a shape this daemon does not know is no entry.
        for odd in ["null", "[]", r#"[{"mtime": 1}]"#, "7", r#""1""#, "{}"] {
            let manifest = manifest_with_home(&format!(", \"reading_states\": {odd}"));
            assert!(manifest.items[0].reading_states.is_empty(), "{odd}");
            assert_eq!(manifest.items.len(), 2, "{odd}");
        }
    }

    #[test]
    fn the_progress_of_each_reader_is_read_leniently_and_never_costs_an_item_its_home_data() {
        let manifest = manifest_with_home(
            r#", "home": {"progress_percent": 42.5, "reader": "1", "readers": {
                "1": {"progress_percent": 42.5, "last_read_at": 1766188800},
                "2": {"progress_percent": 7.0, "last_read_at": null},
                "3": {"progress_percent": null, "last_read_at": 5, "future": true},
                "4": {},
                "two": {"progress_percent": 1.0},
                "": {"progress_percent": 1.0},
                "1234567890": {"progress_percent": 1.0},
                "5": null,
                "6": 12.5,
                "7": [1.0, 2]
            }}"#,
        );
        let home = manifest.items[0].home.as_ref().unwrap();
        let of = |id: &str| home.readers.get(id).map(|own| (own.progress_percent, own.last_read_at));
        assert_eq!(of("1"), Some((Some(42.5), Some(1_766_188_800))));
        assert_eq!(of("2"), Some((Some(7.0), None)));
        assert_eq!(of("3"), Some((None, Some(5))));
        // A reader the server lists with nothing in it still has a position.
        assert_eq!(of("4"), Some((None, None)));
        // Keys that are not reader ids, and entries that are not objects.
        assert_eq!(
            home.readers.keys().map(String::as_str).collect::<Vec<_>>(),
            ["1", "2", "3", "4"]
        );

        // A percent that is no percent and a time that is no time are absent;
        // the reader stays, and so does the other member.
        for (entry, expected) in [
            (r#"{"progress_percent": 100, "last_read_at": 9}"#, (Some(100.0), Some(9))),
            (r#"{"progress_percent": 0, "last_read_at": 9}"#, (Some(0.0), Some(9))),
            (r#"{"progress_percent": 100.1, "last_read_at": 9}"#, (None, Some(9))),
            (r#"{"progress_percent": -0.5, "last_read_at": 9}"#, (None, Some(9))),
            (r#"{"progress_percent": 1e308, "last_read_at": 9}"#, (None, Some(9))),
            (r#"{"progress_percent": "42", "last_read_at": 9}"#, (None, Some(9))),
            (r#"{"progress_percent": [42], "last_read_at": 9}"#, (None, Some(9))),
            (r#"{"progress_percent": 42.5, "last_read_at": 1.5}"#, (Some(42.5), None)),
            (r#"{"progress_percent": 42.5, "last_read_at": "9"}"#, (Some(42.5), None)),
        ] {
            let manifest =
                manifest_with_home(&format!(", \"home\": {{\"readers\": {{\"2\": {entry}}}}}"));
            let home = manifest.items[0].home.as_ref().expect(entry);
            let own = &home.readers["2"];
            assert_eq!((own.progress_percent, own.last_read_at), expected, "{entry}");
        }

        // Any other shape is no readers, and the rest of `home` is intact.
        for readers in ["null", "7", r#""2""#, "[]", r#"[{"2": {"progress_percent": 1.0}}]"#, "{}"] {
            let manifest = manifest_with_home(&format!(
                ", \"home\": {{\"progress_percent\": 42.5, \"reader\": \"2\", \"readers\": {readers}}}"
            ));
            let home = manifest.items[0].home.as_ref().expect(readers);
            assert!(home.readers.is_empty(), "{readers}");
            assert_eq!(home.progress_percent, Some(42.5), "{readers}");
            assert_eq!(home.reader.as_deref(), Some("2"), "{readers}");
        }
        // An older server, and a device with reader profiles off, say nothing.
        assert!(manifest_with_home("").items[1].home.as_ref().unwrap().readers.is_empty());
    }

    fn manifest_with_home(home: &str) -> Manifest {
        let json = format!(
            r#"{{"version": 4, "generated_at": 1, "items": [
                {{"id": "a", "title": "A", "format": "azw3", "filename": "A.azw3", "size": 1,
                  "sha256": "aa", "url": "/api/v1/books/a/file"{home}}},
                {{"id": "b", "title": "B", "format": "azw3", "filename": "B.azw3", "size": 1,
                  "sha256": "bb", "url": "/api/v1/books/b/file",
                  "home": {{"progress_percent": 12.5, "last_read_at": 1766188800, "cover": null}}}}
            ]}}"#
        );
        serde_json::from_str(&json).expect("the manifest itself must always parse")
    }

    #[test]
    fn the_home_member_is_optional_and_parsed_when_it_is_whole() {
        // Absent (an older server): None, everything else as before.
        let manifest = manifest_with_home("");
        assert_eq!(manifest.items[0].home, None);
        assert_eq!(manifest.version, Some(4));
        assert_eq!(
            manifest.items[1].home,
            Some(HomeInfo {
                progress_percent: Some(12.5),
                last_read_at: Some(1_766_188_800),
                cover: None,
                cover_large: None,
                reader: None,
                readers: BTreeMap::new(),
                children: vec![]
            })
        );

        let sha = "a".repeat(64);
        let full = manifest_with_home(&format!(
            r#", "home": {{"progress_percent": 42.5, "last_read_at": 5, "cover":
                {{"url": "/api/v1/books/a/home_cover", "sha256": "{sha}", "size": 11873}},
                "cover_large":
                {{"url": "/api/v1/books/a/home_cover?size=large", "sha256": "{sha}", "size": 40000}}}}"#
        ));
        let home = full.items[0].home.clone().unwrap();
        assert_eq!(home.progress_percent, Some(42.5));
        assert_eq!(home.last_read_at, Some(5));
        assert_eq!(
            home.cover,
            Some(HomeCover {
                url: "/api/v1/books/a/home_cover".into(),
                sha256: sha,
                size: 11873
            })
        );
        assert_eq!(
            home.cover_large.as_ref().map(|c| (c.url.as_str(), c.size)),
            Some(("/api/v1/books/a/home_cover?size=large", 40000))
        );

        // All three members null: present but empty.
        let empty = manifest_with_home(
            r#", "home": {"progress_percent": null, "last_read_at": null, "cover": null}"#,
        );
        assert_eq!(empty.items[0].home, Some(HomeInfo::default()));
        // A later server may add members.
        let more = manifest_with_home(r#", "home": {"progress_percent": 1.0, "future": [1, 2]}"#);
        assert_eq!(
            more.items[0].home.as_ref().and_then(|h| h.progress_percent),
            Some(1.0)
        );
    }

    /// An offer as Folio writes it, with one member replaced.
    fn offer_with(member: &str, value: serde_json::Value) -> serde_json::Value {
        let mut offer = serde_json::json!({
            "position": 36750, "length": 108211, "percent": 34, "at": 1_798_000_000,
            "exact": true, "sha256": "a".repeat(64)
        });
        offer[member] = value;
        offer
    }

    #[test]
    fn the_websites_pages_are_read_by_reader_and_a_strange_one_is_left_out() {
        let offers = |resume: serde_json::Value| {
            manifest_with_home(&format!(", \"resume\": {resume}")).items[0].resume.clone()
        };
        assert!(manifest_with_home("").items[0].resume.is_empty(), "an older server");
        let whole = offer_with("exact", serde_json::json!(false));
        let read = offers(serde_json::json!({ "2": whole, "x": whole }));
        assert_eq!(read.len(), 1);
        assert_eq!(
            read["2"],
            ResumeOffer {
                position: 36750,
                length: 108_211,
                percent: 34.0,
                at: 1_798_000_000,
                exact: false,
                sha256: "a".repeat(64),
            }
        );
        for (member, value) in [
            ("position", serde_json::json!(-1)),
            ("position", serde_json::json!(108_211)),
            ("percent", serde_json::json!(101)),
            ("percent", serde_json::json!("34")),
            ("at", serde_json::json!(0)),
            ("exact", serde_json::json!(null)),
            ("sha256", serde_json::json!("abc")),
        ] {
            let strange = offer_with(member, value);
            let read = offers(serde_json::json!({ "1": whole, "2": strange }));
            assert!(read.contains_key("1") && !read.contains_key("2"), "{member}: {strange}");
        }
        for other in [serde_json::json!(null), serde_json::json!([1]), serde_json::json!("x")] {
            assert!(offers(other).is_empty());
        }
    }

    #[test]
    fn the_question_where_a_reader_is_names_them_and_understands_every_answer() {
        let dir = std::env::temp_dir();
        let ask = |status: &str, body: Vec<u8>| {
            let (port, head) = one_answer(status, body);
            let config = Config::defaults(&format!("http://127.0.0.1:{port}"), &dir, &dir);
            let answer = Client::new(&config).resume("a", "2", 5);
            (answer, head.recv().unwrap().to_lowercase())
        };
        let offer = offer_with("percent", serde_json::json!(34.5));
        let body = serde_json::json!({ "ok": true, "v": 1, "resume": offer }).to_string();
        let (answer, head) = ask("200 OK", body.into_bytes());
        assert_eq!(answer.unwrap().unwrap().percent, 34.5);
        assert!(head.starts_with("get /api/v1/books/a/resume "), "{head}");
        assert!(head.contains("x-reader-id: 2"), "{head}");
        let (answer, _) = ask("200 OK", br#"{"ok":true,"v":1,"resume":null}"#.to_vec());
        assert_eq!(answer.unwrap(), None);
        // An older server, a reader it does not know, a proxy's own page.
        for (status, body) in [
            ("404 Not Found", br#"{"error":"not found"}"#.as_slice()),
            ("422 Unprocessable Content", br#"{"error":"unknown reader"}"#.as_slice()),
            ("200 OK", b"<html></html>".as_slice()),
        ] {
            assert!(ask(status, body.to_vec()).0.is_err(), "{status}");
        }
    }

    #[test]
    fn a_malformed_home_member_costs_that_item_its_home_data_and_nothing_else() {
        for bad in [
            r#", "home": null"#,
            r#", "home": "x""#,
            r#", "home": 7"#,
            r#", "home": []"#,
            r#", "home": {"cover": {"url": 1}}"#,
            r#", "home": {"cover": {"url": "/c", "size": 3}}"#,
            r#", "home": {"progress_percent": "42"}"#,
            r#", "home": {"last_read_at": 1.5}"#,
            r#", "home": {"cover": {"url": "/c", "sha256": "x", "size": -1}}"#,
        ] {
            let manifest = manifest_with_home(bad);
            assert_eq!(manifest.items.len(), 2, "{bad}");
            assert_eq!(manifest.items[0].home, None, "{bad}");
            assert_eq!(manifest.items[0].id, "a", "{bad}");
            // The neighbour is untouched.
            assert_eq!(
                manifest.items[1]
                    .home
                    .as_ref()
                    .and_then(|h| h.progress_percent),
                Some(12.5),
                "{bad}"
            );
            assert!(manifest.check_version().is_ok(), "{bad}");
        }
    }

    /// One-shot server: answers the next request with `status` and `body`,
    /// and hands back the request head it saw.
    fn one_answer(status: &str, body: Vec<u8>) -> (u16, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, receiver) = std::sync::mpsc::channel();
        let status = status.to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let _ = sender.send(String::from_utf8_lossy(&head).into_owned());
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        (port, receiver)
    }

    #[test]
    fn a_home_cover_is_fetched_with_the_token_and_capped() {
        let dir = temp("home-cover");
        let mut config = Config::defaults("http://127.0.0.1:1", &dir, &dir);
        config.api_token = "tok".into();
        // Nothing listens here: the request fails, which is an error, not a panic.
        assert!(Client::new(&config)
            .download_home_cover("/api/v1/books/a/home_cover")
            .is_err());

        // The token goes out in X-Api-Token, the path is the one asked for,
        // and a body that fits comes back whole.
        let body = vec![0xff, 0xd8, 0xff, 1, 2, 3];
        let (port, head) = one_answer("200 OK", body.clone());
        config.server_url = format!("http://127.0.0.1:{port}");
        let got = Client::new(&config)
            .download_home_cover("/api/v1/books/a/home_cover")
            .unwrap();
        assert_eq!(got, body);
        let head = head.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(head.starts_with("GET /api/v1/books/a/home_cover HTTP/1.1"), "{head}");
        assert!(head.to_ascii_lowercase().contains("x-api-token: tok\r\n"), "{head}");

        // One byte over the cap is refused by the declared length.
        let (port, _) = one_answer("200 OK", vec![0xff; MAX_HOME_COVER_BYTES + 1]);
        config.server_url = format!("http://127.0.0.1:{port}");
        assert!(matches!(
            Client::new(&config).download_home_cover("/c"),
            Err(ApiError::TooLarge(_))
        ));
        // Exactly the cap is fine.
        let (port, _) = one_answer("200 OK", vec![0xff; MAX_HOME_COVER_BYTES]);
        config.server_url = format!("http://127.0.0.1:{port}");
        assert_eq!(
            Client::new(&config).download_home_cover("/c").unwrap().len(),
            MAX_HOME_COVER_BYTES
        );
        // A non-2xx is an error, not a cover.
        let (port, _) = one_answer("404 Not Found", b"nope".to_vec());
        config.server_url = format!("http://127.0.0.1:{port}");
        assert!(matches!(
            Client::new(&config).download_home_cover("/c"),
            Err(ApiError::Status(404, _))
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hex_encodes() {
        assert_eq!(hex(&[0x00, 0xff, 0x0a]), "00ff0a");
    }

    use std::cell::Cell;

    #[test]
    fn is_transient_classifies_errors() {
        assert!(is_transient(&ApiError::Http("connection reset".into())));
        assert!(is_transient(&ApiError::Status(429, "u".into())));
        assert!(is_transient(&ApiError::Status(500, "u".into())));
        assert!(is_transient(&ApiError::Status(503, "u".into())));
        assert!(!is_transient(&ApiError::Status(404, "u".into())));
        assert!(!is_transient(&ApiError::Status(400, "u".into())));
        assert!(!is_transient(&ApiError::Io(std::io::Error::other("x"))));
        assert!(!is_transient(&ApiError::ChecksumMismatch {
            expected: "a".into(),
            actual: "b".into(),
        }));
        assert!(!is_transient(&ApiError::UnsafePath("../etc/passwd".into())));
    }

    #[test]
    fn with_retry_succeeds_after_transient_failures() {
        let calls = Cell::new(0);
        let result = with_retry_delayed("t", 3, |_| Duration::ZERO, || {
            let n = calls.get() + 1;
            calls.set(n);
            if n < 3 {
                Err(ApiError::Http("timeout".into()))
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn with_retry_gives_up_after_max_attempts() {
        let calls = Cell::new(0);
        let result: Result<(), ApiError> = with_retry_delayed("t", 3, |_| Duration::ZERO, || {
            calls.set(calls.get() + 1);
            Err(ApiError::Http("still down".into()))
        });
        assert!(result.is_err());
        assert_eq!(calls.get(), 3); // exactly max_attempts, never more
    }

    #[test]
    fn with_retry_does_not_retry_terminal_errors() {
        let calls = Cell::new(0);
        let result: Result<(), ApiError> = with_retry_delayed("t", 3, |_| Duration::ZERO, || {
            calls.set(calls.get() + 1);
            Err(ApiError::Status(404, "not found".into()))
        });
        assert!(result.is_err());
        assert_eq!(calls.get(), 1); // fails fast, no retry
    }

    #[test]
    fn backoff_delay_grows_and_is_capped_in_the_seconds_range() {
        let first = backoff_delay(1);
        let second = backoff_delay(2);
        let capped = backoff_delay(10);
        assert!(first < second);
        assert!(capped <= Duration::from_secs(3) + Duration::from_millis(250));
        assert!(first <= Duration::from_secs(1));
    }

    #[test]
    fn parses_v4_fields_and_checks_the_version() {
        let manifest: Manifest = serde_json::from_str(
            r#"{"version": 4, "generated_at": 1000, "paused": true, "items": []}"#,
        )
        .unwrap();
        assert!(manifest.paused);
        assert_eq!(manifest.clock_skew_secs(1030), Some(30));
        assert_eq!(manifest.clock_skew_secs(970), Some(-30));
        assert!(manifest.check_version().is_ok());

        let older: Manifest = serde_json::from_str(r#"{"version": 3, "items": []}"#).unwrap();
        assert!(!older.paused); // absent = false
        assert!(older.check_version().is_ok());
        assert_eq!(older.clock_skew_secs(5), None);
        let unversioned: Manifest = serde_json::from_str(r#"{"items": []}"#).unwrap();
        assert!(unversioned.check_version().unwrap_err().contains("<missing>"));
        let ancient: Manifest = serde_json::from_str(r#"{"version": 2, "items": []}"#).unwrap();
        assert!(ancient.check_version().is_err());

        let future: Manifest = serde_json::from_str(r#"{"version": 5, "items": []}"#).unwrap();
        assert!(future.check_version().unwrap_err().contains("5"));
    }

    #[test]
    fn a_redirect_status_is_a_transient_error_not_a_success() {
        let error = expect_ok(302, "/x").unwrap_err();
        assert!(matches!(error, ApiError::Http(_)));
        assert!(is_transient(&error));
        assert!(expect_ok(204, "/x").is_ok());
        assert!(!is_transient(&expect_ok(404, "/x").unwrap_err()));
    }

    #[test]
    fn a_download_never_creates_missing_parent_directories() {
        let dir = std::env::temp_dir().join(format!("kindled-api-nomkdir-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // DOCUMENT_DIR two levels deep, neither existing: the userstore
        // tree must not be conjured up.
        let documents = dir.join("mnt-us").join("documents");
        let config = Config::defaults("http://127.0.0.1:1", &dir, &documents);
        let item = ManifestItem {
            id: "a".into(),
            title: "T".into(),
            author: None,
            format: "azw3".into(),
            filename: "T.azw3".into(),
            size: 1,
            sha256: "aa".into(),
            url: "/x".into(),
            thumbnail: None,
            reading_state: None,
            reading_states: BTreeMap::new(),
            home: None,
            resume: BTreeMap::new(),
        };
        let result = Client::new(&config).download_book_part(&item, &documents.join("T.azw3"));
        assert!(result.is_err());
        assert!(!dir.join("mnt-us").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- ranged downloads against a throwaway local server ----

    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, PartialEq)]
    enum RangeMode {
        /// 206 with Content-Range for every Range request.
        Honour,
        /// Always 200 with the whole body.
        Ignore,
        /// The first Range request that starts past byte 0 gets 416; the
        /// rest are honoured.
        Reject416Once,
        /// Every Range request that starts past byte 0 gets 416.
        Reject416Always,
        /// Every Range request that starts past byte 0 gets 404 (a proxy
        /// in the middle of a redeploy).
        Reject404Always,
        /// 206 answers that claim a total one byte longer than the file.
        WrongTotal,
    }

    struct FileServer {
        url: String,
        /// The Range header (if any) of every request, in order.
        ranges: Arc<Mutex<Vec<Option<String>>>>,
    }

    impl FileServer {
        fn start(body: Vec<u8>, mode: RangeMode) -> FileServer {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let ranges = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&ranges);
            let rejected = AtomicBool::new(false);
            thread::spawn(move || {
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
                    let head = String::from_utf8_lossy(&raw).into_owned();
                    let range = head
                        .lines()
                        .find_map(|line| line.strip_prefix("Range: ").or_else(|| line.strip_prefix("range: ")))
                        .map(|value| value.trim().to_string());
                    seen.lock().unwrap().push(range.clone());
                    let parsed = range.as_deref().and_then(|value| {
                        let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
                        let start: usize = start.parse().ok()?;
                        let end = end.parse::<usize>().ok().unwrap_or(body.len() - 1);
                        Some((start, end.min(body.len() - 1)))
                    });
                    let response = match (mode, parsed) {
                        (RangeMode::Ignore, _) | (_, None) => {
                            let mut out = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            out.extend_from_slice(&body);
                            out
                        }
                        (RangeMode::Reject416Once, Some((start, _)))
                            if start > 0 && !rejected.swap(true, Ordering::SeqCst) =>
                        {
                            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec()
                        }
                        (RangeMode::Reject404Always, Some((start, _))) if start > 0 => {
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec()
                        }
                        (RangeMode::WrongTotal, Some((start, end))) => {
                            let part = &body[start..=end];
                            let mut out = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len() + 1,
                                part.len()
                            )
                            .into_bytes();
                            out.extend_from_slice(part);
                            out
                        }
                        (RangeMode::Reject416Always, Some((start, _))) if start > 0 =>
                        {
                            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec()
                        }
                        (_, Some((start, end))) => {
                            let part = &body[start..=end];
                            let mut out = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len(),
                                part.len()
                            )
                            .into_bytes();
                            out.extend_from_slice(part);
                            out
                        }
                    };
                    let _ = stream.write_all(&response);
                }
            });
            FileServer { url, ranges }
        }

        fn ranges(&self) -> Vec<Option<String>> {
            self.ranges.lock().unwrap().clone()
        }
    }

    fn book_bytes() -> Vec<u8> {
        (0..10_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn book_item(body: &[u8]) -> ManifestItem {
        ManifestItem {
            id: "a".into(),
            title: "T".into(),
            author: None,
            format: "azw3".into(),
            filename: "T.azw3".into(),
            size: body.len() as u64,
            sha256: hex(&Sha256::digest(body)),
            url: "/api/v1/books/a/file".into(),
            thumbnail: None,
            reading_state: None,
            reading_states: BTreeMap::new(),
            home: None,
            resume: BTreeMap::new(),
        }
    }

    fn small_chunks() -> Tuning {
        Tuning { chunk: 4000, chunk_timeout_secs: 10, whole_timeout_secs: 10 }
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-api-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn never() -> bool {
        false
    }

    #[test]
    fn a_file_is_fetched_in_ranged_chunks() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Honour);
        let dir = temp("chunks");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");

        let part = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap();

        assert_eq!(part, dir.join(".T.azw3.kindled-part"));
        assert_eq!(fs::read(&part).unwrap(), body);
        assert_eq!(
            server.ranges(),
            vec![
                Some("bytes=0-3999".to_string()),
                Some("bytes=4000-7999".to_string()),
                Some("bytes=8000-9999".to_string())
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_book_that_fits_one_chunk_is_a_plain_get() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Ignore);
        let dir = temp("plain");
        let config = Config::defaults(&server.url, &dir, &dir);
        let part = Client::new(&config)
            .download_book_part(&book_item(&body), &dir.join("T.azw3"))
            .unwrap();
        assert_eq!(fs::read(part).unwrap(), body);
        assert_eq!(server.ranges(), vec![None]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_partial_is_resumed_with_a_206() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Honour);
        let dir = temp("resume");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        fs::write(partial_path(&destination), &body[..3000]).unwrap();

        let part = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap();

        assert_eq!(fs::read(part).unwrap(), body);
        assert_eq!(server.ranges()[0].as_deref(), Some("bytes=3000-6999"));
        assert_eq!(server.ranges().len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_server_that_answers_200_to_a_range_gets_one_streamed_download() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Ignore);
        let dir = temp("fallback");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        // A valid prefix is on disk: the fallback restarts from scratch
        // instead of appending a whole body to it.
        fs::write(partial_path(&destination), &body[..2000]).unwrap();

        let part = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap();

        assert_eq!(fs::read(part).unwrap(), body);
        assert_eq!(server.ranges(), vec![Some("bytes=2000-5999".to_string()), None]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_416_on_resume_drops_the_partial_and_starts_over() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Reject416Once);
        let dir = temp("range416");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        fs::write(partial_path(&destination), vec![7u8; 1500]).unwrap(); // stale bytes

        let part = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap();

        assert_eq!(fs::read(part).unwrap(), body);
        let ranges = server.ranges();
        assert_eq!(ranges[0].as_deref(), Some("bytes=1500-5499")); // rejected
        assert_eq!(ranges[1].as_deref(), Some("bytes=0-3999")); // from scratch
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_416_that_keeps_coming_is_an_error_not_a_loop() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Reject416Always);
        let dir = temp("range416b");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        fs::write(partial_path(&destination), vec![7u8; 1500]).unwrap();

        let error = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap_err();

        assert!(matches!(error, ApiError::Status(416, _)), "{error}");
        // One rejected resume, one restart, one more rejection: then it stops.
        assert_eq!(server.ranges().len(), 3, "{:?}", server.ranges());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_404_on_resume_keeps_the_partial() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Reject404Always);
        let dir = temp("range404");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        fs::write(partial_path(&destination), &body[..1500]).unwrap();

        let error = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap_err();

        // Only a 416 says the partial no longer matches the file.
        assert!(matches!(error, ApiError::Status(404, _)), "{error}");
        assert_eq!(fs::read(partial_path(&destination)).unwrap(), &body[..1500]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_206_describing_a_different_size_is_refused_before_the_rest_is_fetched() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::WrongTotal);
        let dir = temp("wrongtotal");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");

        let error = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap_err();

        assert!(error.to_string().contains("does not describe"), "{error}");
        assert_eq!(server.ranges().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_body_longer_than_the_manifest_size_is_cut_off_and_the_partial_dropped() {
        // A server that ignores Range and sends far more than announced
        // (file re-prepared since the manifest, wrong content from a proxy).
        let announced = book_bytes();
        let mut sent = announced.clone();
        sent.extend(vec![1u8; 3_000_000]);
        let server = FileServer::start(sent, RangeMode::Ignore);
        let dir = temp("toolong");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");

        let error = Client::new(&config)
            .download_book_part_with(&book_item(&announced), &destination, &never, &never, small_chunks())
            .unwrap_err();

        assert!(error.to_string().contains("more than"), "{error}");
        assert!(!partial_path(&destination).exists(), "an oversized partial must not stay");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_streamed_body_is_read_no_further_than_one_byte_past_the_manifest_size() {
        let announced = book_bytes();
        let mut sent = announced.clone();
        sent.extend(vec![1u8; 3_000_000]);
        let server = FileServer::start(sent, RangeMode::Ignore);
        let dir = temp("cap");
        let config = Config::defaults(&server.url, &dir, &dir);
        let path = dir.join("cap.part");
        let mut file = fs::File::create(&path).unwrap();

        let error = Client::new(&config)
            .stream_whole(&book_item(&announced), &mut file, &never, &never, small_chunks())
            .unwrap_err();

        assert!(error.to_string().contains("more than"), "{error}");
        let on_disk = fs::metadata(&path).unwrap().len();
        assert_eq!(on_disk, announced.len() as u64 + 1, "at most size + 1 byte may be written");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_halt_between_chunks_stops_the_download_and_keeps_the_partial() {
        // PAUSE / userstore guard appearing while a big book downloads: no
        // further chunk request may be started.
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Honour);
        let dir = temp("halt-chunks");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");

        let halt = || !server.ranges().is_empty();
        let error = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &halt, small_chunks())
            .unwrap_err();

        assert!(matches!(error, ApiError::Interrupted), "{error}");
        assert_eq!(server.ranges().len(), 1, "{:?}", server.ranges());
        assert_eq!(fs::read(partial_path(&destination)).unwrap(), body[..4000]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_halt_before_the_streamed_fallback_request_stops_it() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Ignore);
        let dir = temp("halt-stream");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");

        let halt = || !server.ranges().is_empty();
        let error = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &halt, small_chunks())
            .unwrap_err();

        assert!(matches!(error, ApiError::Interrupted), "{error}");
        assert_eq!(server.ranges().len(), 1, "no second (whole-file) request after the halt");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_200_page_in_answer_to_a_resume_does_not_wipe_the_partial() {
        let body = book_bytes();
        let server = FileServer::start(b"<html>log in to the wifi</html>".to_vec(), RangeMode::Ignore);
        let dir = temp("junk200");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        fs::write(partial_path(&destination), &body[..8000]).unwrap();

        let error = Client::new(&config)
            .download_book_part_with(&book_item(&body), &destination, &never, &never, small_chunks())
            .unwrap_err();

        assert!(error.to_string().contains("keeping the partial"), "{error}");
        assert_eq!(fs::read(partial_path(&destination)).unwrap(), body[..8000]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_wrong_checksum_removes_the_partial() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Honour);
        let dir = temp("badsum");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        let mut item = book_item(&body);
        item.sha256 = hex(&Sha256::digest(b"something else"));

        let error = Client::new(&config)
            .download_book_part_with(&item, &destination, &never, &never, small_chunks())
            .unwrap_err();

        assert!(matches!(error, ApiError::ChecksumMismatch { .. }), "{error}");
        assert!(!partial_path(&destination).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stop_request_mid_download_leaves_a_partial_that_resumes() {
        let body = book_bytes();
        let server = FileServer::start(body.clone(), RangeMode::Honour);
        let dir = temp("stop");
        let config = Config::defaults(&server.url, &dir, &dir);
        let destination = dir.join("T.azw3");
        let item = book_item(&body);

        // Allow the first chunk (three stop checks per chunk), then stop.
        let checks = std::cell::Cell::new(0);
        let stop = || {
            checks.set(checks.get() + 1);
            checks.get() > 4
        };
        let error = Client::new(&config)
            .download_book_part_with(&item, &destination, &stop, &never, small_chunks())
            .unwrap_err();
        assert!(matches!(error, ApiError::Interrupted), "{error}");
        let partial = fs::read(partial_path(&destination)).unwrap();
        assert!(!partial.is_empty() && partial.len() < body.len(), "{}", partial.len());
        assert_eq!(partial, body[..partial.len()]);

        // The next pass picks up exactly where it stopped.
        let part = Client::new(&config)
            .download_book_part_with(&item, &destination, &never, &never, small_chunks())
            .unwrap();
        assert_eq!(fs::read(part).unwrap(), body);
        let resumed_at = format!("bytes={}-", partial.len());
        assert!(server.ranges().iter().flatten().any(|r| r.starts_with(&resumed_at)), "{:?}", server.ranges());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn partial_names_are_hidden_unique_per_file_and_recognisable() {
        let azw3 = partial_path(Path::new("/d/Book.azw3"));
        let mobi = partial_path(Path::new("/d/Book.mobi"));
        assert_eq!(azw3, Path::new("/d/.Book.azw3.kindled-part"));
        assert_ne!(azw3, mobi);
        assert!(is_partial_name(".Book.azw3.kindled-part"));
        assert!(!is_partial_name("Book.part"));
        assert!(!is_partial_name("Book.kindled-part")); // not hidden: not ours
        assert!(!is_partial_name(".kindled-part"));
        assert!(!is_partial_name(".hidden.txt"));
    }
}
