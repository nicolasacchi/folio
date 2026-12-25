//! The HTTP side of Folio Home, pure: a strict request parser with hard
//! limits, the Host / Origin / token checks, form decoding and the response
//! serializer with the security headers. No sockets and no clock here (the
//! caller hands in a `read` function and a time budget), so every limit is a
//! plain unit test.
//!
//! The server speaks the least HTTP that works: GET and POST, HTTP/1.0 or
//! 1.1, no keep-alive, no pipelining, no `Expect`, no chunked bodies. A
//! request that does not fit is not "repaired", it is refused.
//!
//! Panic-freedom: the daemon is built with `panic = "abort"`, so a panic on
//! any thread would take the sync loop down with it. The lint block below
//! forbids the constructs that can panic (see the spec, D6).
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

use std::io;
use std::time::{Duration, Instant};

/// Request line (`GET /x HTTP/1.1`), without its CRLF.
pub const MAX_REQUEST_LINE: usize = 2048;
/// All header lines together, without the request line.
pub const MAX_HEADER_BYTES: usize = 8192;
pub const MAX_HEADER_LINES: usize = 40;
pub const MAX_BODY: usize = 1024;
/// The body of a comment or a reply, the only forms with a text of the
/// reader's own (kept_page.rs).
pub const MAX_COMMENT_BODY: usize = 16 * 1024;
/// The most key=value pairs a form or query may carry.
const MAX_PAIRS: usize = 16;

/// The Content-Security-Policy of every response: nothing loads from
/// anywhere but this origin's own images, forms post back here, no framing.
/// Only [`Response::framing`] adds to it. Without a network the pages have
/// another one, which allows a script of ours (swap.rs).
pub const CSP: &str = "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; \
                       form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

/// How long the body of a POST to `path` may be. The token is not looked at:
/// the size is known before the request is.
fn max_body(path: &str) -> usize {
    let segments: Vec<&str> = path.split('/').collect();
    match segments.as_slice() {
        ["", _, "kept", _, "k", _, "d", _, "comment"]
        | ["", _, "kept", _, "k", _, "d", _, "comment", _, "reply"] => MAX_COMMENT_BODY,
        _ => MAX_BODY,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    /// The path part of the target, no query. ASCII, no `%`, no `..`.
    pub path: String,
    /// The raw query string (no `?`), possibly empty.
    pub query: String,
    /// `(lower-case name, value)` in arrival order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// The first header called `name` (lower case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Why a request was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    /// A size or count limit was exceeded.
    Limits,
    /// Not the HTTP subset this server speaks.
    Malformed,
    /// The client was too slow.
    Timeout,
    /// The client connected and said nothing. It gets no answer: a browser
    /// keeps such a connection for the next thing it asks, and would take the
    /// answer for the one to that.
    Silent,
    /// The client went away before the request was complete.
    Closed,
}

impl Reject {
    /// The fixed word the log line carries (never any request content).
    pub fn reason(self) -> &'static str {
        match self {
            Reject::Limits => "limits",
            Reject::Malformed => "parse",
            Reject::Timeout => "timeout",
            Reject::Silent => "silent",
            Reject::Closed => "closed",
        }
    }
}

/// Reads one request. `read(buffer, timeout)` is one blocking read that gives
/// up after `timeout` (the caller sets the socket's read timeout from it);
/// tests feed it byte by byte. Until the first byte arrives a single read may
/// wait `first_byte`; the whole request must be complete within `total`.
pub fn read_request(
    read: &mut dyn FnMut(&mut [u8], Duration) -> io::Result<usize>,
    first_byte: Duration,
    total: Duration,
) -> Result<Request, Reject> {
    let started = Instant::now();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut parsed: Option<(Head, usize)> = None;
    loop {
        if parsed.is_none() {
            if let Some(end) = find_head_end(&buf) {
                let head_bytes = buf.get(..end).unwrap_or_default();
                let head = parse_head(head_bytes)?;
                parsed = Some((head, end.saturating_add(4)));
            } else if buf.len()
                > MAX_REQUEST_LINE
                    .saturating_add(MAX_HEADER_BYTES)
                    .saturating_add(8)
                || (!buf.windows(2).any(|pair| pair == b"\r\n")
                    && buf.len() > MAX_REQUEST_LINE.saturating_add(2))
            {
                return Err(Reject::Limits);
            }
        }
        if let Some((head, body_start)) = &parsed {
            let have = buf.len().saturating_sub(*body_start);
            if have >= head.content_length {
                if have > head.content_length {
                    return Err(Reject::Malformed); // pipelined or trailing bytes
                }
                let body = buf.get(*body_start..).unwrap_or_default().to_vec();
                return Ok(Request {
                    method: head.method,
                    path: head.path.clone(),
                    query: head.query.clone(),
                    headers: head.headers.clone(),
                    body,
                });
            }
        }
        let elapsed = started.elapsed();
        let too_slow = if buf.is_empty() { Reject::Silent } else { Reject::Timeout };
        if elapsed >= total {
            return Err(too_slow);
        }
        let remaining = total.saturating_sub(elapsed);
        let wait = if buf.is_empty() {
            first_byte.min(remaining)
        } else {
            remaining
        };
        match read(&mut chunk, wait) {
            Ok(0) => return Err(Reject::Closed),
            Ok(count) => buf.extend_from_slice(chunk.get(..count).unwrap_or_default()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(too_slow)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(Reject::Closed),
        }
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

struct Head {
    method: Method,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    content_length: usize,
}

/// Headers that must not appear twice: two values would let a proxy and this
/// server disagree about which one counts.
const SINGLE: [&str; 5] = [
    "host",
    "content-length",
    "content-type",
    "origin",
    "referer",
];

fn parse_head(head: &[u8]) -> Result<Head, Reject> {
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut rest = head;
    loop {
        match rest.windows(2).position(|pair| pair == b"\r\n") {
            Some(at) => {
                let (line, tail) = rest.split_at_checked(at).ok_or(Reject::Malformed)?;
                lines.push(line);
                rest = tail.get(2..).ok_or(Reject::Malformed)?;
            }
            None => {
                lines.push(rest);
                break;
            }
        }
    }
    let mut lines = lines.into_iter();
    let request_line = lines.next().ok_or(Reject::Malformed)?;
    if request_line.len() > MAX_REQUEST_LINE {
        return Err(Reject::Limits);
    }
    let header_lines: Vec<&[u8]> = lines.collect();
    if header_lines.len() > MAX_HEADER_LINES {
        return Err(Reject::Limits);
    }
    let header_bytes: usize = header_lines
        .iter()
        .map(|line| line.len().saturating_add(2))
        .sum();
    if header_bytes > MAX_HEADER_BYTES {
        return Err(Reject::Limits);
    }

    let (method, path, query) = parse_request_line(request_line)?;

    let mut headers: Vec<(String, String)> = Vec::new();
    for line in header_lines {
        if line.iter().any(|byte| *byte == b'\r' || *byte == b'\n') {
            return Err(Reject::Malformed); // a bare CR or LF
        }
        if matches!(line.first(), Some(b' ') | Some(b'\t')) {
            return Err(Reject::Malformed); // obs-fold
        }
        let colon = line
            .iter()
            .position(|byte| *byte == b':')
            .ok_or(Reject::Malformed)?;
        let (name, value) = line.split_at_checked(colon).ok_or(Reject::Malformed)?;
        let value = value.get(1..).ok_or(Reject::Malformed)?;
        let name_ok = !name.is_empty()
            && name
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-');
        let value_ok = value
            .iter()
            .all(|byte| (*byte >= 0x20 && *byte != 0x7f) || *byte == b'\t');
        if !name_ok || !value_ok {
            return Err(Reject::Malformed);
        }
        let name = String::from_utf8_lossy(name).to_ascii_lowercase();
        let value = String::from_utf8_lossy(value)
            .trim_matches([' ', '\t'])
            .to_string();
        if SINGLE.contains(&name.as_str()) && headers.iter().any(|(key, _)| *key == name) {
            return Err(Reject::Malformed);
        }
        headers.push((name, value));
    }

    if headers
        .iter()
        .any(|(name, _)| name == "transfer-encoding" || name == "expect")
    {
        return Err(Reject::Malformed);
    }
    let content_length = match headers.iter().find(|(name, _)| name == "content-length") {
        Some((_, value)) => {
            if value.is_empty()
                || value.len() > 6
                || !value.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(Reject::Malformed);
            }
            let length: usize = value.parse().map_err(|_| Reject::Malformed)?;
            if length > max_body(&path) {
                return Err(Reject::Limits);
            }
            Some(length)
        }
        None => None,
    };
    let content_length = match (method, content_length) {
        (Method::Post, None) => return Err(Reject::Malformed),
        (Method::Get, Some(length)) if length > 0 => return Err(Reject::Malformed),
        (_, length) => length.unwrap_or(0),
    };
    Ok(Head {
        method,
        path,
        query,
        headers,
        content_length,
    })
}

fn parse_request_line(line: &[u8]) -> Result<(Method, String, String), Reject> {
    // Printable ASCII and single spaces only: no tab, no control, no UTF-8.
    if !line.iter().all(|byte| (0x20..0x7f).contains(byte)) {
        return Err(Reject::Malformed);
    }
    let text = std::str::from_utf8(line).map_err(|_| Reject::Malformed)?;
    let mut parts = text.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Reject::Malformed);
    };
    let method = match method {
        "GET" => Method::Get,
        "POST" => Method::Post,
        _ => return Err(Reject::Malformed),
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(Reject::Malformed);
    }
    if !target.starts_with('/') {
        return Err(Reject::Malformed); // absolute-form, authority-form, `*`
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path.contains('%') || path.contains("..") || path.contains('#') || path.contains('\\') {
        return Err(Reject::Malformed);
    }
    Ok((method, path.to_string(), query.to_string()))
}

/// `Host` must be exactly `kindle:<port>`: the only name the browser can use
/// to reach this server, and the one a DNS-rebinding page cannot present.
pub fn check_host(host: Option<&str>, port: u16) -> bool {
    host.is_some_and(|value| value == format!("kindle:{port}"))
}

/// The cross-site rule for a state-changing request: an `Origin` header, when
/// present, must be this origin (so `null` is foreign); a `Referer`, when
/// present, must be a page of this origin. Neither present is accepted: the
/// path token is the authority, and `curl` stays usable on the device.
pub fn check_origin(origin: Option<&str>, referer: Option<&str>, port: u16) -> bool {
    let own = format!("http://kindle:{port}");
    if origin.is_some_and(|value| value != own) {
        return false;
    }
    referer.is_none_or(|value| value.starts_with(&format!("{own}/")))
}

/// Constant-time equality over the bytes: the OR of every XOR, no early exit.
/// The length is not a secret (the token is always 64 bytes).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// `a=1&b=2` with `+` and `%XX` decoded. `None` for a bad escape, invalid
/// UTF-8 or too many pairs. Keys may repeat; `Form::get` takes the first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Form {
    pairs: Vec<(String, String)>,
}

impl Form {
    pub fn parse(text: &str) -> Option<Form> {
        let mut pairs = Vec::new();
        for part in text.split('&').filter(|part| !part.is_empty()) {
            if pairs.len() >= MAX_PAIRS {
                return None;
            }
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            pairs.push((decode_component(key)?, decode_component(value)?));
        }
        Some(Form { pairs })
    }

    pub fn from_body(body: &[u8]) -> Option<Form> {
        Form::parse(std::str::from_utf8(body).ok()?)
    }

    /// The first value of `key`.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }
}

fn decode_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while let Some(byte) = bytes.get(index) {
        match byte {
            b'+' => {
                out.push(b' ');
                index = index.saturating_add(1);
            }
            b'%' => {
                let high = hex_value(*bytes.get(index.saturating_add(1))?)?;
                let low = hex_value(*bytes.get(index.saturating_add(2))?)?;
                out.push(high.saturating_mul(16).saturating_add(low));
                index = index.saturating_add(3);
            }
            other => {
                out.push(*other);
                index = index.saturating_add(1);
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte.saturating_sub(b'0')),
        b'a'..=b'f' => Some(byte.saturating_sub(b'a').saturating_add(10)),
        b'A'..=b'F' => Some(byte.saturating_sub(b'A').saturating_add(10)),
        _ => None,
    }
}

/// One response. `Connection: close` always; the socket is shut down after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub location: Option<String>,
    /// The one origin the page may show in a frame.
    pub frame_src: Option<String>,
    /// The whole policy of the page, when it is not [`CSP`].
    pub csp: Option<String>,
    /// The page has the script of swap.rs, which hears of it here.
    pub offline: bool,
    /// Where the script is to go: a redirect that it can read.
    pub to: Option<String>,
    /// The browser may keep it: the address names the very bytes, so they
    /// never change under it. The address has the token in it, so what is kept
    /// is found by nobody who could not ask for it, and never after a restart.
    pub keep: bool,
    pub body: Vec<u8>,
}

impl Response {
    pub fn html(page: String) -> Response {
        Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            location: None,
            frame_src: None,
            csp: None,
            offline: false,
            to: None,
            keep: false,
            body: page.into_bytes(),
        }
    }

    /// A kept copy of a document of a site, or a page of ours between them. It
    /// has no picture that is not in its own text.
    pub fn kept(page: String) -> Response {
        Response {
            csp: Some(
                "default-src 'none'; style-src 'unsafe-inline'; img-src data:; \
                 form-action 'self'; base-uri 'none'; frame-ancestors 'none'"
                    .to_string(),
            ),
            ..Response::html(page)
        }
    }

    /// A page that shows a site of the owner in a frame. `origin` is
    /// `https://host[:port]` as config.rs checked it (`HomeLink::frame`),
    /// never the link itself: its path can be a secret and stays out of the
    /// headers.
    pub fn framing(page: String, origin: &str) -> Response {
        Response {
            frame_src: Some(origin.to_string()),
            ..Response::html(page)
        }
    }

    pub fn jpeg(bytes: Vec<u8>) -> Response {
        Response {
            status: 200,
            content_type: "image/jpeg",
            location: None,
            frame_src: None,
            csp: None,
            offline: false,
            to: None,
            keep: false,
            body: bytes,
        }
    }

    /// Post/Redirect/Get: `location` is built by the caller from its own
    /// constants, never from request text.
    pub fn see_other(location: String) -> Response {
        Response {
            status: 303,
            content_type: "text/html; charset=utf-8",
            location: Some(location),
            frame_src: None,
            csp: None,
            offline: false,
            to: None,
            keep: false,
            body: Vec::new(),
        }
    }

    /// "Done, and stay on the page you have": the browser keeps what it shows.
    pub fn no_content() -> Response {
        Response {
            status: 204,
            content_type: "",
            location: None,
            frame_src: None,
            csp: None,
            offline: false,
            to: None,
            keep: false,
            body: Vec::new(),
        }
    }

    /// The one answer to everything that is not a valid, authorised request:
    /// wrong host, wrong token, unknown route, foreign origin. Identical
    /// bytes for every cause, so a probing page learns nothing.
    pub fn not_found() -> Response {
        Response {
            status: 404,
            content_type: "text/html; charset=utf-8",
            location: None,
            frame_src: None,
            csp: None,
            offline: false,
            to: None,
            keep: false,
            body: b"<!doctype html><title>404</title>Not found".to_vec(),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            204 => "No Content",
            303 => "See Other",
            _ => "Not Found",
        };
        let mut head = format!("HTTP/1.1 {} {reason}\r\n", self.status);
        if let Some(location) = &self.location {
            head.push_str(&format!("Location: {location}\r\n"));
        }
        if let Some(to) = &self.to {
            head.push_str(&format!("X-Folio-To: {to}\r\n"));
        }
        if self.offline {
            head.push_str("X-Folio-Offline: 1\r\n");
        }
        let policy = self.csp.as_deref().unwrap_or(CSP);
        head.push_str(&format!("Content-Security-Policy: {policy}"));
        if let Some(origin) = &self.frame_src {
            head.push_str(&format!("; frame-src {origin}"));
        }
        head.push_str("\r\nReferrer-Policy: same-origin\r\n");
        head.push_str("X-Content-Type-Options: nosniff\r\n");
        head.push_str(if self.keep {
            "Cache-Control: private, max-age=604800, immutable\r\n"
        } else {
            "Cache-Control: no-store\r\n"
        });
        head.push_str("Connection: close\r\n");
        // A 204 has no body, so it must not describe one.
        if self.status != 204 {
            head.push_str(&format!("Content-Type: {}\r\n", self.content_type));
            head.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `data` to the parser `step` bytes at a time.
    fn parse_steps(data: &[u8], step: usize) -> Result<Request, Reject> {
        let mut offset = 0usize;
        let mut read = |buffer: &mut [u8], _timeout: Duration| -> io::Result<usize> {
            let end = offset
                .saturating_add(step)
                .min(data.len())
                .min(offset + buffer.len());
            let piece = &data[offset..end];
            buffer[..piece.len()].copy_from_slice(piece);
            offset = end;
            Ok(piece.len())
        };
        read_request(&mut read, Duration::from_secs(2), Duration::from_secs(5))
    }

    fn parse(data: &str) -> Result<Request, Reject> {
        parse_steps(data.as_bytes(), usize::MAX)
    }

    fn get(target: &str) -> String {
        format!("GET {target} HTTP/1.1\r\nHost: kindle:8765\r\n\r\n")
    }

    fn post(target: &str, body: &str) -> String {
        format!(
            "POST {target} HTTP/1.1\r\nHost: kindle:8765\r\nContent-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn a_plain_get_and_post_parse() {
        let request = parse(&get("/a/b?x=1&y=2")).unwrap();
        assert_eq!(request.method, Method::Get);
        assert_eq!(
            (request.path.as_str(), request.query.as_str()),
            ("/a/b", "x=1&y=2")
        );
        assert_eq!(request.header("host"), Some("kindle:8765"));
        assert!(request.body.is_empty());

        let request = parse(&post("/t/open", "id=abc&p=2")).unwrap();
        assert_eq!(request.method, Method::Post);
        assert_eq!(request.body, b"id=abc&p=2");
        assert_eq!(
            request.header("content-type"),
            Some("application/x-www-form-urlencoded")
        );
        // HTTP/1.0 and header-name case are fine.
        assert!(parse("GET /a HTTP/1.0\r\nHOST: kindle:8765\r\n\r\n").is_ok());
    }

    #[test]
    fn the_request_line_is_strict() {
        let long = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(2048));
        assert_eq!(parse(&long), Err(Reject::Limits));
        // Exactly at the limit still parses.
        let edge = format!(
            "GET /{} HTTP/1.1\r\n\r\n",
            "a".repeat(2048 - "GET / HTTP/1.1".len())
        );
        assert!(parse(&edge).is_ok());
        for bad in [
            "GET /a\r\n\r\n",        // no version
            "GET /a HTTP/2\r\n\r\n", // HTTP/2
            "GET /a HTTP/1.1.\r\n\r\n",
            "GET\t/a HTTP/1.1\r\n\r\n",                  // tab
            "GET  /a HTTP/1.1\r\n\r\n",                  // double space
            "GET /a HTTP/1.1 x\r\n\r\n",                 // extra part
            "GET http://kindle:8765/a HTTP/1.1\r\n\r\n", // absolute-form
            "GET *  HTTP/1.1\r\n\r\n",
            "GET a HTTP/1.1\r\n\r\n",          // not origin-form
            "GET /a%2e%2e/b HTTP/1.1\r\n\r\n", // % in the path
            "GET /a/../b HTTP/1.1\r\n\r\n",    // ..
            "GET /a\\b HTTP/1.1\r\n\r\n",
            "GET /\u{e9} HTTP/1.1\r\n\r\n", // non-ASCII
            "HEAD /a HTTP/1.1\r\n\r\n",
            "PUT /a HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
            "OPTIONS /a HTTP/1.1\r\n\r\n",
            "DELETE /a HTTP/1.1\r\n\r\n",
            "get /a HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(parse(bad), Err(Reject::Malformed), "{bad:?}");
        }
        // A `%` in the query is fine (forms use it); only the path is refused.
        assert!(parse("GET /a?x=%20 HTTP/1.1\r\nHost: h\r\n\r\n").is_ok());
        // A request line that never ends is cut off early.
        let endless = "G".repeat(5000);
        assert_eq!(parse(&endless), Err(Reject::Limits));
    }

    #[test]
    fn header_limits_and_shapes() {
        let many: String = (0..41).map(|i| format!("X-{i}: v\r\n")).collect();
        assert_eq!(
            parse(&format!("GET /a HTTP/1.1\r\n{many}\r\n")),
            Err(Reject::Limits)
        );
        let ok: String = (0..40).map(|i| format!("X-{i}: v\r\n")).collect();
        assert!(parse(&format!("GET /a HTTP/1.1\r\n{ok}\r\n")).is_ok());

        let big = format!("GET /a HTTP/1.1\r\nX-Big: {}\r\n\r\n", "v".repeat(8200));
        assert_eq!(parse(&big), Err(Reject::Limits));
        let huge = format!("GET /a HTTP/1.1\r\nX-Big: {}\r\n\r\n", "v".repeat(20_000));
        assert_eq!(parse(&huge), Err(Reject::Limits));

        for bad in [
            "GET /a HTTP/1.1\r\nNoColonHere\r\n\r\n",
            "GET /a HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n", // duplicate Host
            "GET /a HTTP/1.1\r\nHost: a\r\n folded\r\n\r\n", // obs-fold
            "GET /a HTTP/1.1\r\nHost: a\r\n\tfolded\r\n\r\n",
            "GET /a HTTP/1.1\r\nBad Name: a\r\n\r\n",
            "GET /a HTTP/1.1\r\n: a\r\n\r\n",
            "GET /a HTTP/1.1\r\nHost: a\nX: b\r\n\r\n", // bare LF
            "GET /a HTTP/1.1\r\nHost: a\rX: b\r\n\r\n", // bare CR
            "GET /a HTTP/1.1\r\nHost: a\u{0}b\r\n\r\n", // NUL
            "GET /a HTTP/1.1\r\nOrigin: a\r\nOrigin: b\r\n\r\n",
            "GET /a HTTP/1.1\r\nExpect: 100-continue\r\n\r\n",
            "GET /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            assert_eq!(parse(bad), Err(Reject::Malformed), "{bad:?}");
        }
    }

    #[test]
    fn bodies_are_bounded_and_need_a_length() {
        let over = "a".repeat(1025);
        assert_eq!(parse(&post("/t/open", &over)), Err(Reject::Limits));
        assert!(parse(&post("/t/open", &"a".repeat(1024))).is_ok());
        for bad in [
            "POST /a HTTP/1.1\r\nHost: h\r\n\r\n",             // missing
            "POST /a HTTP/1.1\r\nContent-Length: abc\r\n\r\n", // non-numeric
            "POST /a HTTP/1.1\r\nContent-Length: -1\r\n\r\n",
            "POST /a HTTP/1.1\r\nContent-Length: +3\r\n\r\nabc",
            "POST /a HTTP/1.1\r\nContent-Length: \r\n\r\n",
            "POST /a HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc",
            "POST /a HTTP/1.1\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\nabc",
            "GET /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc", // GET with a body
            "POST /a HTTP/1.1\r\nContent-Length: 2\r\n\r\nabc", // trailing bytes
        ] {
            assert_eq!(parse(bad), Err(Reject::Malformed), "{bad:?}");
        }
        assert_eq!(
            parse("POST /a HTTP/1.1\r\nContent-Length: 99999999999999\r\n\r\n"),
            Err(Reject::Malformed)
        );
        assert!(parse("GET /a HTTP/1.1\r\nContent-Length: 0\r\n\r\n").is_ok());
    }

    #[test]
    fn byte_by_byte_equals_one_write_and_a_truncated_request_is_refused() {
        let whole = post("/t/open", "id=abc&p=2");
        let one = parse(&whole).unwrap();
        for step in [1, 2, 3, 7, 64] {
            assert_eq!(
                parse_steps(whole.as_bytes(), step).unwrap(),
                one,
                "step {step}"
            );
        }
        // Cut inside the head, and inside the body.
        assert_eq!(parse_steps(&whole.as_bytes()[..20], 1), Err(Reject::Closed));
        assert_eq!(
            parse_steps(&whole.as_bytes()[..whole.len() - 3], 1),
            Err(Reject::Closed)
        );
        assert_eq!(parse(""), Err(Reject::Closed));
    }

    #[test]
    fn a_slow_client_times_out() {
        // The reader reports the timeout it was given as a TimedOut error.
        let mut calls = Vec::new();
        let mut read = |_: &mut [u8], timeout: Duration| -> io::Result<usize> {
            calls.push(timeout);
            Err(io::ErrorKind::WouldBlock.into())
        };
        let result = read_request(&mut read, Duration::from_secs(2), Duration::from_secs(5));
        assert_eq!(result, Err(Reject::Silent));
        assert_eq!(calls, vec![Duration::from_secs(2)]);

        // A budget that is already spent never reads at all.
        let mut touched = false;
        let mut read = |_: &mut [u8], _: Duration| -> io::Result<usize> {
            touched = true;
            Ok(0)
        };
        assert_eq!(
            read_request(&mut read, Duration::from_secs(2), Duration::ZERO),
            Err(Reject::Silent)
        );
        assert!(!touched);

        // After the first byte a read may wait for the rest of the budget.
        let mut seen: Vec<Duration> = Vec::new();
        let mut sent = false;
        let mut read = |buffer: &mut [u8], timeout: Duration| -> io::Result<usize> {
            seen.push(timeout);
            if sent {
                return Err(io::ErrorKind::TimedOut.into());
            }
            sent = true;
            buffer[0] = b'G';
            Ok(1)
        };
        assert_eq!(
            read_request(&mut read, Duration::from_secs(2), Duration::from_secs(5)),
            Err(Reject::Timeout)
        );
        assert!(seen[0] <= Duration::from_secs(2));
        assert!(seen[1] > Duration::from_secs(4), "{seen:?}");
    }

    #[test]
    fn host_must_be_exactly_kindle_and_the_port() {
        assert!(check_host(Some("kindle:8765"), 8765));
        for bad in [
            None,
            Some("kindle"),
            Some("kindle:8766"),
            Some("KINDLE:8765"),
            Some("127.0.0.1:8765"),
            Some("localhost:8765"),
            Some("kindle:8765."),
            Some("kindle:8765 "),
            Some("evil.example"),
            Some(""),
        ] {
            assert!(!check_host(bad, 8765), "{bad:?}");
        }
    }

    #[test]
    fn origin_and_referer_must_be_this_origin_when_present() {
        assert!(check_origin(None, None, 8765));
        assert!(check_origin(Some("http://kindle:8765"), None, 8765));
        assert!(check_origin(
            Some("http://kindle:8765"),
            Some("http://kindle:8765/t/home?p=2"),
            8765
        ));
        assert!(check_origin(None, Some("http://kindle:8765/x"), 8765));
        for origin in [
            "null",
            "",
            "https://kindle:8765",
            "http://kindle:8765.evil.example",
            "http://kindle:87650",
            "http://evil.example",
            "http://kindle:8765/",
            "http://127.0.0.1:8765",
        ] {
            assert!(!check_origin(Some(origin), None, 8765), "{origin}");
        }
        for referer in [
            "http://kindle:87650/",
            "http://kindle:8765",
            "http://evil.example/",
            "",
            "http://kindle:8765.evil/x",
        ] {
            assert!(!check_origin(None, Some(referer), 8765), "{referer}");
        }
        // One good header does not excuse a bad one.
        assert!(!check_origin(
            Some("http://kindle:8765"),
            Some("http://evil.example/"),
            8765
        ));
        assert!(!check_origin(
            Some("null"),
            Some("http://kindle:8765/x"),
            8765
        ));
    }

    #[test]
    fn ct_eq_compares_every_byte() {
        let token = "0123456789abcdef".repeat(4);
        assert!(ct_eq(token.as_bytes(), token.as_bytes()));
        for position in 0..token.len() {
            let mut other = token.clone().into_bytes();
            other[position] ^= 1;
            assert!(!ct_eq(token.as_bytes(), &other), "byte {position}");
        }
        assert!(!ct_eq(token.as_bytes(), &token.as_bytes()[..63]));
        assert!(!ct_eq(token.as_bytes(), format!("{token}0").as_bytes()));
        assert!(!ct_eq(b"", token.as_bytes()));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn forms_decode_plus_percent_and_first_key_wins() {
        let form = Form::parse("id=abc&p=2").unwrap();
        assert_eq!(
            (form.get("id"), form.get("p"), form.get("x")),
            (Some("abc"), Some("2"), None)
        );
        let form = Form::parse("a=x+y%20z&b=%C3%A9&c=").unwrap();
        assert_eq!(form.get("a"), Some("x y z"));
        assert_eq!(form.get("b"), Some("\u{e9}"));
        assert_eq!(form.get("c"), Some(""));
        // Duplicate keys: the first wins.
        assert_eq!(
            Form::parse("id=first&id=second").unwrap().get("id"),
            Some("first")
        );
        // Bad escapes, bad UTF-8, too many pairs: refused as a whole.
        assert_eq!(Form::parse("a=%zz"), None);
        assert_eq!(Form::parse("a=%2"), None);
        assert_eq!(Form::parse("a=%"), None);
        assert_eq!(Form::parse("a=%FF"), None);
        let many: String = (0..17).map(|i| format!("k{i}=v&")).collect();
        assert_eq!(Form::parse(&many), None);
        let ok: String = (0..16).map(|i| format!("k{i}=v&")).collect();
        assert!(Form::parse(&ok).is_some());
        // Empty and separator-only input is an empty form.
        assert_eq!(Form::parse("").unwrap().get("id"), None);
        assert_eq!(Form::parse("&&").unwrap().get("id"), None);
        assert_eq!(Form::from_body(b"\xff"), None);
        assert_eq!(Form::from_body(b"id=1").unwrap().get("id"), Some("1"));
    }

    #[test]
    fn only_a_comment_on_a_kept_copy_may_be_longer() {
        let (full, over) = ("a".repeat(16 * 1024), "a".repeat(16 * 1024 + 1));
        for path in ["/t/kept/1/k/books/d/f00/comment", "/t/kept/1/k/books/d/f00/comment/c7/reply"] {
            assert_eq!(parse(&post(path, &full)).unwrap().body.len(), full.len(), "{path}");
            assert_eq!(parse(&post(path, &over)), Err(Reject::Limits), "{path}");
        }
        for path in ["/t/kept/1/k/books/d/f00/turn", "/t/kept/1/comment", "/t/home/k/books/d/f00/comment"] {
            assert_eq!(parse(&post(path, &full)), Err(Reject::Limits), "{path}");
        }
    }

    #[test]
    fn every_response_carries_the_security_headers_and_a_true_length() {
        let responses = [
            Response::html("<p>hi</p>".into()),
            Response::jpeg(vec![0xff, 0xd8, 0xff]),
            Response::see_other("/t/home?p=1&n=sync".into()),
            Response::not_found(),
        ];
        for response in responses {
            let bytes = response.to_bytes();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let (head, body) = text.split_once("\r\n\r\n").expect("a head");
            let lines: Vec<&str> = head.lines().collect();
            assert!(lines[0].starts_with("HTTP/1.1 "), "{head}");
            for wanted in [
                format!("Content-Security-Policy: {CSP}"),
                "Referrer-Policy: same-origin".to_string(),
                "X-Content-Type-Options: nosniff".to_string(),
                "Cache-Control: no-store".to_string(),
                "Connection: close".to_string(),
                format!("Content-Length: {}", response.body.len()),
            ] {
                assert!(
                    lines.contains(&wanted.as_str()),
                    "{wanted} missing from {head}"
                );
            }
            assert!(
                lines.iter().any(|line| line.starts_with("Content-Type: ")),
                "{head}"
            );
            let head_end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            assert_eq!(bytes.len() - head_end, response.body.len());
            let _ = body;
            // No Date, no Server, no cookie: nothing that varies or identifies.
            for forbidden in ["Date:", "Server:", "Set-Cookie:"] {
                assert!(!head.contains(forbidden));
            }
        }
        let redirect =
            String::from_utf8(Response::see_other("/t/home?p=1".into()).to_bytes()).unwrap();
        assert!(redirect.starts_with("HTTP/1.1 303 See Other\r\nLocation: /t/home?p=1\r\n"));
        assert!(CSP.contains("default-src 'none'") && CSP.contains("frame-ancestors 'none'"));
    }

    #[test]
    fn a_page_with_a_frame_may_show_that_one_origin_and_is_like_any_page_otherwise() {
        let page = "<iframe src='https://kb.example:8443/r/secret'></iframe>".to_string();
        let framing = String::from_utf8(
            Response::framing(page.clone(), "https://kb.example:8443").to_bytes(),
        )
        .unwrap();
        assert!(framing.contains(&format!(
            "Content-Security-Policy: {CSP}; frame-src https://kb.example:8443\r\n"
        )));
        let (head, _) = framing.split_once("\r\n\r\n").unwrap();
        assert!(!head.contains("secret"), "{head}");
        let plain = String::from_utf8(Response::html(page).to_bytes()).unwrap();
        assert_eq!(
            framing.replace("; frame-src https://kb.example:8443", ""),
            plain
        );
        assert!(!plain.contains("frame-src"));
    }

    #[test]
    fn a_204_ends_after_its_headers_and_describes_no_body() {
        let answer = String::from_utf8(Response::no_content().to_bytes()).unwrap();
        assert!(answer.starts_with("HTTP/1.1 204 No Content\r\n"), "{answer}");
        assert!(answer.ends_with("Connection: close\r\n\r\n"), "{answer}");
        assert!(answer.contains(&format!("Content-Security-Policy: {CSP}\r\n")));
        assert!(!answer.contains("Content-Length") && !answer.contains("Content-Type:"));
    }

    #[test]
    fn the_404_is_byte_identical_whatever_the_cause() {
        assert_eq!(
            Response::not_found().to_bytes(),
            Response::not_found().to_bytes()
        );
        assert!(String::from_utf8_lossy(&Response::not_found().to_bytes())
            .starts_with("HTTP/1.1 404 Not Found\r\n"));
    }
}
