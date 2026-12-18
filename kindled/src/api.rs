//! HTTP client for the Folio server's device API. `SERVER_URL` may be
//! `https://` (preferred — TLS via rustls with bundled webpki roots) or
//! plain `http://` for a trusted LAN segment.

use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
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
        matches!(self, ApiError::Status(code, _)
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
    /// Reader/experiment policy for hardening.rs. `None` (absent on older
    /// servers) means "do nothing at all". That is NOT the same as
    /// `Some` with both flags false, which asks the daemon to actively
    /// revert (remove the marker, clear immutability, drop the iptables
    /// rule). Either way nothing happens unless the device itself opted in
    /// with `HARDENING=1` (see config.rs).
    #[serde(default)]
    pub device_settings: Option<DeviceSettings>,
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
            serde_json::from_slice(&body)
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

    /// Uploads the whole My Clippings.txt. Re-uploading the same bytes on
    /// retry is harmless (it's a full replace, not an append).
    pub fn put_clippings(&self, path: &str, body: Vec<u8>) -> Result<(), ApiError> {
        with_retry(path, RETRY_ATTEMPTS, || {
            let request = minreq::put(self.url(path))
                .with_follow_redirects(false)
                .with_header("X-Api-Token", &self.config.api_token)
                .with_header("Content-Type", "text/plain")
                .with_timeout(120)
                .with_body(body.clone());
            let (status, _) = exchange(request, MAX_SMALL_BYTES, path)?;
            expect_ok(status, path)?;
            Ok(())
        })
    }

    pub fn fetch_reading_state(&self, book_id: &str) -> Result<Option<Vec<u8>>, ApiError> {
        let path = format!("/api/v1/books/{book_id}/reading_state");
        // A bundle can be sizeable: its own timeout, like the other transfers.
        let (status, body) =
            exchange(self.get(&path).with_timeout(120), crate::sdr::MAX_BUNDLE_BYTES, &path)?;
        if status == 404 {
            return Ok(None);
        }
        expect_ok(status, &path)?;
        Ok(Some(body))
    }

    /// Uploads the `.sdr` bundle, replacing whatever the server has for this
    /// book — safe to retry (same bytes, same mtime). A 2xx only counts when
    /// the answer says `"ok": true` and its `sha256` equals the SHA-256 of
    /// the bytes sent; anything else is an error and the caller keeps its
    /// watermark. A bundle over the server's cap is refused up front.
    pub fn push_reading_state(
        &self,
        book_id: &str,
        bundle: &[u8],
        mtime: u64,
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
            let request = minreq::put(self.url(&path))
                .with_follow_redirects(false)
                .with_header("X-Api-Token", &self.config.api_token)
                .with_header("X-Sdr-Mtime", mtime.to_string())
                .with_header("Content-Type", "application/gzip")
                .with_timeout(120)
                .with_body(bundle.to_vec());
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
            "clippings_url": "/api/v1/clippings"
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
