//! The Folio catalog pages, pure: the five templates (front, grid, list,
//! book, text), the remove confirmation, the waiting page and the problem
//! pages, the state table of the book page, the notices after a button and
//! the rules for the query parameters.
//!
//! Like home_page.rs, every dynamic string goes through `escape_html`, every
//! id and key is validated before it reaches an attribute, every attribute is
//! single-quoted, and the page has no script, no external resource and no
//! double quote. The server decides what a screen holds; this file only
//! draws it, and merges it with what is really on the Kindle.
//!
//! With reader profiles on (the model carries `People`) the front and the
//! book page name the reader in their header, and the book page says whose
//! the book is, how far it was read on this Kindle, and offers `Make it
//! mine` when the server allows it. A notes page has a tab for everybody's
//! notes and one for each reader who made any. Without readers every page is
//! 0.5.0's.
//!
//! In full screen (`PageModel.frame`) a page has 108 px more to fill, a
//! header of its own above everything (home_page.rs draws it, the reader's
//! chip included) and its own rules after the others. In the stock window
//! nothing of that is sent, and no more is drawn than that window has room
//! for, whatever the server sent.
//!
//! Without a network (`PageModel.net`, `OFFLINE=1`) a page that was seen
//! before is drawn again under a band that says when Folio sent it, and of its
//! buttons only the ones that can wait are there: opening a book and sending
//! one. Every other page is one quiet page ([`render_offline`]).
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

use std::borrow::Cow;
use std::collections::HashSet;

use crate::catalog_api::{
    self as api, BookRow, BookScreen, DeliveryState, Front, Grid, List, NoteItem, NoteKind,
    Problem, Reason, Row, RowState, Screen, Text,
};
use crate::home_http::Form;
use crate::home_page::{self, escape_html, Frame, Gate, PageModel};
use crate::network::Network;

/// The catalog's own stylesheet; it follows `home.css` and `catalog_bar.css`.
pub const CSS: &str = include_str!("catalog.css");
/// What a catalog page in full screen draws differently; it follows
/// `full.css`, the last of the others.
pub const FULL_CATALOG_CSS: &str = include_str!("full_catalog.css");

/// Seconds between two refreshes of a book page that waits for a book.
pub const BOOK_REFRESH_SECS: u32 = 20;
/// A book page refreshes itself this many times, then waits for a tap.
pub const BOOK_REFRESHES: u8 = 9;
/// Seconds between two rounds of the waiting page.
pub const WAIT_REFRESH_SECS: u32 = 2;
/// Rounds of the waiting page (`w` = 1..=4).
pub const WAIT_ROUNDS: u8 = 4;

// ---- notices ------------------------------------------------------------------------

/// The answer to a button: a closed set, so the redirect never reflects
/// request text (section 5.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatNotice {
    Sent,
    Wait,
    Unsure,
    Offline,
    Busy,
    Refused,
    Cap,
    Full,
    NoSpace,
    RmOff,
    RmLater,
    Unknown,
    Empty,
}

impl CatNotice {
    pub const ALL: [CatNotice; 13] = [
        CatNotice::Sent,
        CatNotice::Wait,
        CatNotice::Unsure,
        CatNotice::Offline,
        CatNotice::Busy,
        CatNotice::Refused,
        CatNotice::Cap,
        CatNotice::Full,
        CatNotice::NoSpace,
        CatNotice::RmOff,
        CatNotice::RmLater,
        CatNotice::Unknown,
        CatNotice::Empty,
    ];

    pub fn code(self) -> &'static str {
        match self {
            CatNotice::Sent => "sent",
            CatNotice::Wait => "wait",
            CatNotice::Unsure => "unsure",
            CatNotice::Offline => "offline",
            CatNotice::Busy => "busy",
            CatNotice::Refused => "refused",
            CatNotice::Cap => "cap",
            CatNotice::Full => "full",
            CatNotice::NoSpace => "nospace",
            CatNotice::RmOff => "rmoff",
            CatNotice::RmLater => "rmlater",
            CatNotice::Unknown => "unknown",
            CatNotice::Empty => "empty",
        }
    }

    pub fn from_code(code: &str) -> Option<CatNotice> {
        CatNotice::ALL
            .into_iter()
            .find(|notice| notice.code() == code)
    }

    /// `(lead, rest, action)` of the band; `None` for `sent`, which the
    /// state line says better.
    pub fn band(self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            CatNotice::Sent => None,
            CatNotice::Wait => Some((
                "Folio has not answered yet.",
                "This page checks again by itself.",
                "OK",
            )),
            CatNotice::Unsure => Some((
                "Folio did not answer.",
                "The book may or may not be queued.",
                "Check again",
            )),
            CatNotice::Offline => Some(("Folio can't be reached.", "Nothing was changed.", "OK")),
            CatNotice::Busy => Some((
                "Folio is busy.",
                "Nothing was changed. Try again in a minute.",
                "OK",
            )),
            CatNotice::Refused => Some(("Folio refused that request.", "", "OK")),
            CatNotice::Cap => Some((
                "Too many books sent from this Kindle today.",
                "Try again tomorrow.",
                "OK",
            )),
            CatNotice::Full => Some((
                "Too many books are already waiting for this Kindle.",
                "",
                "OK",
            )),
            CatNotice::NoSpace => Some(("Not enough room on this Kindle for that book.", "", "OK")),
            CatNotice::RmOff => Some((
                "Removing books is switched off on this Kindle.",
                "",
                "OK",
            )),
            CatNotice::RmLater => Some((
                "This Kindle cannot remove books yet.",
                "Try after the next sync.",
                "OK",
            )),
            CatNotice::Unknown => Some(("Folio does not know that book on this Kindle.", "", "OK")),
            CatNotice::Empty => Some(("Type a word or two first.", "", "OK")),
        }
    }
}

// ---- the request ---------------------------------------------------------------------

/// The query of `/cat`, every part reduced to a safe value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Params {
    pub k: String,
    pub p: usize,
    pub q: String,
    pub w: u8,
    pub r: u8,
    /// `c=rm`: the remove confirmation.
    pub confirm: bool,
    /// The list a book page was opened from.
    pub b: String,
    pub bp: usize,
    pub n: Option<CatNotice>,
}

fn small(value: Option<&str>, max: u8) -> u8 {
    value
        .filter(|text| text.len() <= 2 && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<u8>().ok())
        .map_or(0, |number| number.min(max))
}

fn page_of(value: Option<&str>) -> usize {
    value
        .filter(|text| text.len() <= 4 && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<usize>().ok())
        .map_or(1, |page| page.clamp(1, 999))
}

impl Params {
    /// Anything that does not fit its rule falls back to its default, never
    /// to an error page.
    pub fn from_form(form: &Form) -> Params {
        let key = |name: &str, default: &str| {
            form.get(name)
                .filter(|value| api::valid_key(value))
                .unwrap_or(default)
                .to_string()
        };
        Params {
            k: key("k", "front"),
            p: page_of(form.get("p")),
            q: form.get("q").map(api::clean_query).unwrap_or_default(),
            w: small(form.get("w"), WAIT_ROUNDS),
            r: small(form.get("r"), BOOK_REFRESHES),
            confirm: form.get("c") == Some("rm"),
            b: key("b", ""),
            bp: page_of(form.get("bp")),
            n: form.get("n").and_then(CatNotice::from_code),
        }
    }

    pub fn with_w(&self, w: u8) -> Params {
        Params {
            w,
            ..self.clone()
        }
    }

    pub fn with_r(&self, r: u8) -> Params {
        Params {
            r,
            ..self.clone()
        }
    }

    /// This very page again, for an attribute (`&` is already `&amp;`).
    pub fn href(&self, token: &str) -> String {
        let mut extra = Vec::new();
        if self.w > 0 {
            extra.push(format!("w={}", self.w));
        }
        if self.r > 0 {
            extra.push(format!("r={}", self.r));
        }
        if self.confirm {
            extra.push("c=rm".to_string());
        }
        if !self.b.is_empty() {
            extra.push(format!("b={}", self.b));
        }
        if self.bp > 1 {
            extra.push(format!("bp={}", self.bp));
        }
        cat_href(token, &self.k, self.p, self.kept_q(), &extra)
    }

    /// The search words, where this page has a use for them: a search, the
    /// front (they stay in its field) and a page opened from a list, which
    /// may be a search.
    fn kept_q(&self) -> &str {
        if api::takes_query(&self.k) || !self.b.is_empty() || self.k == "front" {
            self.q.as_str()
        } else {
            ""
        }
    }

    /// This page again for the next waiting round: the notice that came with
    /// the request travels with it, so a slow answer does not lose it.
    pub fn href_with_notice(&self, token: &str) -> String {
        let base = self.href(token);
        match self.n {
            Some(notice) => format!(
                "{base}{}n={}",
                if base.contains('?') { "&amp;" } else { "?" },
                notice.code()
            ),
            None => base,
        }
    }

    /// The same page without the notice and without the refresh counters.
    pub fn plain_href(&self, token: &str) -> String {
        self.with_w(0).with_r(0).href(token)
    }

    /// Where `Back` and the redirect after a button lead.
    pub fn back_href(&self, token: &str) -> String {
        if self.b.is_empty() {
            return cat_href(token, "front", 1, "", &[]);
        }
        cat_href(token, &self.b, self.bp, &self.q, &[])
    }

    /// The `b`, `bp` and `q` of the list a book was opened from, as extra
    /// query parts (`&amp;`-joined by `cat_href`).
    pub fn origin(&self) -> Origin {
        Origin {
            b: self.b.clone(),
            bp: self.bp,
            q: self.q.clone(),
        }
    }
}

/// The list a book page is reached from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub b: String,
    pub bp: usize,
    pub q: String,
}

/// `/<token>/cat?k=…&amp;p=…&amp;q=…&amp;extra`; defaults are left out.
pub fn cat_href(token: &str, k: &str, p: usize, q: &str, extra: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if k != "front" {
        parts.push(format!("k={k}"));
    }
    if p > 1 {
        parts.push(format!("p={p}"));
    }
    if !q.is_empty() {
        parts.push(format!("q={}", api::encode_query(q)));
    }
    parts.extend(extra.iter().cloned());
    if parts.is_empty() {
        format!("/{token}/cat")
    } else {
        format!("/{token}/cat?{}", parts.join("&amp;"))
    }
}

/// The URL of a book page opened from `origin`.
pub fn book_href(token: &str, id: &str, origin: &Origin) -> String {
    let mut extra = Vec::new();
    if !origin.b.is_empty() {
        extra.push(format!("b={}", origin.b));
        if origin.bp > 1 {
            extra.push(format!("bp={}", origin.bp));
        }
    }
    cat_href(token, &format!("book:{id}"), 1, &origin.q, &extra)
}

/// Where a button sends the browser back to (a `Location` header, so `&` is
/// plain): the book's page, from the list it was opened from, with the notice;
/// or the front when the id was not a book.
pub fn redirect_url(
    token: &str,
    id: Option<&str>,
    origin: &Origin,
    notice: Option<CatNotice>,
) -> String {
    let mut extra = Vec::new();
    if id.is_some() && !origin.b.is_empty() {
        extra.push(format!("b={}", origin.b));
        if origin.bp > 1 {
            extra.push(format!("bp={}", origin.bp));
        }
    }
    if let Some(notice) = notice {
        extra.push(format!("n={}", notice.code()));
    }
    let (key, q) = match id {
        Some(id) => (format!("book:{id}"), origin.q.as_str()),
        None => ("front".to_string(), ""),
    };
    cat_href(token, &key, 1, q, &extra).replace("&amp;", "&")
}

// ---- what is really on the Kindle ---------------------------------------------------------

/// Local truth that the server cannot know.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// `REMOVALS=1`.
    pub removals: bool,
    /// `MIN_FREE_MB` in bytes.
    pub min_free: u64,
    /// FNV-1a 64 of the id being downloaded right now (0: none).
    pub downloading: u64,
    /// The book of this page was read in the last `BOOK_IN_USE_SECS`.
    pub book_in_use: bool,
    /// The cover of this page's book is in RAM, verified.
    pub cover_ready: bool,
    /// This page's book was sent without a network and waits for one.
    pub kept: bool,
}

/// The book ids whose file is on the Kindle.
fn here_set(model: &PageModel) -> HashSet<&str> {
    model
        .books
        .iter()
        .filter(|book| book.available)
        .map(|book| book.id.as_str())
        .collect()
}

/// The state word of a list row (section 5.4), first match wins.
pub fn row_word(here: bool, downloading: bool, state: RowState) -> Option<&'static str> {
    if downloading {
        return Some("Downloading");
    }
    if here {
        return Some(if state == RowState::Removing {
            "Removing"
        } else {
            "On this Kindle"
        });
    }
    match state {
        RowState::OnDevice | RowState::Queued => Some("On the way"),
        RowState::Removing => Some("Removing"),
        RowState::Failed => Some("Not converted"),
        RowState::Unsendable => Some("Cannot be sent"),
        RowState::None => None,
    }
}

// ---- the state table of the book page ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Open,
    Send(&'static str),
    Keep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanLink {
    Remove,
    Library,
}

/// What the book page says and offers (section 5.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The row of the table, 1 to 20 (21: a state this build does not know;
    /// 22: a send this Kindle cannot serve now; 23: a book that waits for a
    /// network to be sent; 24: one that is on its way and waits for one).
    pub row: u8,
    pub line: String,
    pub grey: Option<&'static str>,
    pub button: Option<Button>,
    pub link: Option<PlanLink>,
    /// The page refreshes itself.
    pub refresh: bool,
    /// The refreshes are used up: say so and offer `Check again`.
    pub still: bool,
}

fn fits(size: u64, free: u64, min_free: u64) -> bool {
    size.saturating_add(min_free) <= free
}

/// Does a book of `size` fit in `free` bytes, keeping the reserve?
pub fn room_for(size: Option<u64>, free: Option<u64>, min_free: u64) -> bool {
    match (size, free) {
        (Some(size), Some(free)) => fits(size, free, min_free),
        _ => true,
    }
}

pub fn plan_book(
    book: &BookScreen,
    here: bool,
    facts: &Facts,
    paused: bool,
    free: Option<u64>,
    r: u8,
) -> Plan {
    let delivery = &book.delivery;
    let plain = |row: u8, line: &str, button: Option<Button>| Plan {
        row,
        line: line.to_string(),
        grey: None,
        button,
        link: None,
        refresh: false,
        still: false,
    };
    let waiting = |row: u8, line: &str| Plan {
        refresh: true,
        ..plain(row, line, None)
    };
    let downloading = facts.downloading != 0
        && facts.downloading == crate::sync::id_hash(&book.id)
        && !here;
    let mut plan = if here && delivery.state == DeliveryState::Removing {
        if facts.book_in_use {
            plain(
                1,
                "Marked for removal. It was read in the last 5 minutes, so it is removed a little later.",
                Some(Button::Keep),
            )
        } else {
            plain(
                2,
                "Marked for removal. It is deleted at the next sync.",
                Some(Button::Keep),
            )
        }
    } else if here && facts.removals && delivery.can_remove {
        Plan {
            link: Some(PlanLink::Remove),
            ..plain(3, "On this Kindle.", Some(Button::Open))
        }
    } else if here && !facts.removals {
        Plan {
            grey: Some("Removing books is switched off on this Kindle."),
            ..plain(4, "On this Kindle.", Some(Button::Open))
        }
    } else if here && delivery.state == DeliveryState::OnDevice {
        Plan {
            grey: Some(
                "Folio has not heard yet that this Kindle can remove books. It learns at the next sync.",
            ),
            ..plain(5, "On this Kindle.", Some(Button::Open))
        }
    } else if here {
        plain(6, "On this Kindle.", Some(Button::Open))
    } else if downloading {
        let size = book
            .size_bytes
            .map(|bytes| format!(" ({})", api::size_text(bytes)))
            .unwrap_or_default();
        waiting(7, &format!("Downloading now{size}."))
    } else {
        match delivery.state {
            DeliveryState::OnDevice | DeliveryState::Ready if paused || book.device_paused => {
                plain(
                    8,
                    "Sync is paused on this Kindle. The book waits until it is resumed.",
                    None,
                )
            }
            DeliveryState::OnDevice | DeliveryState::Ready => waiting(
                9,
                "Ready in Folio. This Kindle fetches it at its next sync, usually within a minute.",
            ),
            DeliveryState::Preparing => waiting(
                10,
                "Folio is preparing the Kindle copy. Usually under a minute.",
            ),
            DeliveryState::Converting => waiting(
                11,
                "Folio is converting it for Kindle. This can take several minutes. You can leave this page.",
            ),
            DeliveryState::Failed if delivery.can_retry => plain(
                12,
                "Folio could not convert this book.",
                Some(Button::Send("Try again")),
            ),
            DeliveryState::Failed => plain(
                13,
                "Folio could not convert this book. Fix it in Folio on a computer.",
                None,
            ),
            DeliveryState::Unsendable => match delivery.reason {
                Some(Reason::Drm) => plain(
                    14,
                    "This book is copy-protected (DRM). Folio does not send protected books.",
                    None,
                ),
                Some(Reason::External) => plain(
                    15,
                    "Folio has no file for this book. It is a note of a book you own elsewhere.",
                    None,
                ),
                _ => plain(16, "Folio has no file it can turn into a Kindle book.", None),
            },
            DeliveryState::Removing => plain(
                17,
                "Marked for removal in Folio.",
                delivery.can_keep.then_some(Button::Keep),
            ),
            DeliveryState::None => {
                if !room_for(book.size_bytes, free, facts.min_free) {
                    let after = free.unwrap_or(0).saturating_sub(facts.min_free);
                    Plan {
                        link: Some(PlanLink::Library),
                        ..plain(
                            18,
                            &format!(
                                "Not enough room: needs {}, {} free after the reserve.",
                                api::size_text(book.size_bytes.unwrap_or(0)),
                                api::size_text(after)
                            ),
                            None,
                        )
                    }
                } else if delivery.needs_conversion {
                    plain(
                        19,
                        "Not on this Kindle. Folio must convert it first, which takes a few minutes.",
                        Some(Button::Send("Convert and send")),
                    )
                } else {
                    plain(
                        20,
                        "Not on this Kindle.",
                        Some(Button::Send("Send to this Kindle")),
                    )
                }
            }
            // A word of a newer server: nothing to press.
            DeliveryState::Unknown => plain(21, "Not on this Kindle.", None),
        }
    };
    if plan.refresh && r >= BOOK_REFRESHES {
        plan.refresh = false;
        plan.still = true;
    }
    plan
}

// ---- pieces of markup ---------------------------------------------------------------------

fn esc(text: &str) -> String {
    escape_html(text)
}

struct Band {
    lead: &'static str,
    rest: Cow<'static, str>,
    /// `Some(label)`: the band is a link to `href`.
    action: Option<&'static str>,
    href: String,
    grey: bool,
}

fn band_html(band: &Band) -> String {
    let rest = if band.rest.is_empty() {
        String::new()
    } else {
        format!(" {}", esc(&band.rest))
    };
    let text = format!("<span><b>{}</b>{rest}</span>", esc(band.lead));
    match band.action {
        Some(action) => format!(
            "<a class='band{}' href='{}'>{text}<i>{}</i></a>\n",
            if band.grey { " gate" } else { "" },
            band.href,
            esc(action)
        ),
        None => format!("<p class='band gate'>{text}</p>\n"),
    }
}

/// The page fills the screen, with a header of its own.
fn is_full(model: &PageModel) -> bool {
    model.frame != Frame::Stock
}

/// The reader's chip for a title line. In full screen the chip is in the
/// header above it, and only there.
fn title_chip(model: &PageModel) -> String {
    if is_full(model) {
        String::new()
    } else {
        home_page::chip(model)
    }
}

/// The fields by which the header's handle finds this very screen again:
/// what `Params::plain_href` says of it, so the list it was opened from and
/// the remove question come back too.
fn hidden_screen(params: &Params) -> String {
    let mut out = hidden("k", &params.k);
    out.push_str(&hidden("p", &params.p.to_string()));
    let q = params.kept_q();
    if !q.is_empty() {
        out.push_str(&hidden("q", q));
    }
    if !params.b.is_empty() {
        out.push_str(&hidden("b", &params.b));
    }
    if params.bp > 1 {
        out.push_str(&hidden("bp", &params.bp.to_string()));
    }
    if params.confirm {
        out.push_str(&hidden("c", "rm"));
    }
    out
}

/// The whole document around a body, with the band that applies to `params`.
/// A page under the Kindle's status bar refreshes itself with the bar still
/// there (`bar=1`): the bar stays until the person taps. Every address they
/// can tap is the plain one.
fn document(
    model: &PageModel,
    params: &Params,
    refresh: Option<(u32, &str)>,
    class: &str,
    body: &str,
) -> String {
    let band = band_for(model, params);
    let mut out = String::with_capacity(16 * 1024);
    out.push_str("<!doctype html>\n<html lang='en'>\n<head>\n<meta charset='utf-8'>\n");
    out.push_str("<meta name='viewport' content='width=device-width, initial-scale=1'>\n");
    if let Some((secs, url)) = refresh {
        let bar = match model.frame {
            Frame::Bar if url.contains('?') => "&amp;bar=1",
            Frame::Bar => "?bar=1",
            Frame::Stock | Frame::Full => "",
        };
        out.push_str(&format!(
            "<meta http-equiv='refresh' content='{secs};url={url}{bar}'>\n"
        ));
    }
    out.push_str("<title>Folio catalog</title>\n<style>");
    out.push_str(home_page::CSS);
    out.push_str(home_page::CATALOG_BAR_CSS);
    out.push_str(CSS);
    if model.people.is_some() {
        out.push_str(home_page::PEOPLE_CSS);
    }
    if is_full(model) {
        out.push_str(home_page::FULL_CSS);
        out.push_str(FULL_CATALOG_CSS);
    }
    out.push_str("</style>\n</head>\n");
    out.push_str(&format!(
        "<body class='ct {class}{}{}'>\n",
        if band.is_some() { " b" } else { "" },
        home_page::frame_class(model.frame)
    ));
    if is_full(model) {
        out.push_str(&home_page::full_header(model, &hidden_screen(params)));
    }
    if let Some(band) = &band {
        out.push_str(&band_html(band));
    }
    out.push_str(body);
    out.push_str("<div class='gap'></div>\n");
    out.push_str(&home_page::catalog_bar(model));
    if model.frame == Frame::Bar {
        out.push_str(&home_page::veil(model, &params.plain_href(&model.token)));
    }
    out.push_str("</body>\n</html>\n");
    out
}

/// At most one band, in Home's order: the storage notice, then the answer to
/// a button, then the gate (so a catalog page never hides what Home says),
/// then how old a page from memory is.
fn band_for(model: &PageModel, params: &Params) -> Option<Band> {
    let token = model.token.as_str();
    if !model.storage_ok {
        return Some(Band {
            lead: "Storage is busy.",
            rest: "Unplug USB, then tap Refresh.".into(),
            action: Some("Refresh"),
            href: params.plain_href(token),
            grey: false,
        });
    }
    if let Some((lead, rest, action)) = params.n.and_then(CatNotice::band) {
        return Some(Band {
            lead,
            rest: rest.into(),
            action: Some(action),
            href: params.plain_href(token),
            grey: false,
        });
    }
    let grey = |lead, rest| Band {
        lead,
        rest,
        action: None,
        href: String::new(),
        grey: true,
    };
    if let Some(gate) = model.gate {
        let (lead, rest) = gate.band();
        return Some(grey(lead, rest.into()));
    }
    let seen = model.net.seen?;
    let when = home_page::when_text(seen, model).unwrap_or_else(|| "earlier".to_string());
    Some(grey("Offline.", format!("This page is as you saw it {when}.").into()))
}

/// A back link, the title and the right-hand text, one 44 px line. `chip`
/// (the reader's name chip, or nothing) closes the line.
fn header(up: Option<(String, String)>, title: &str, right: &str, chip: &str) -> String {
    let up = up
        .map(|(href, label)| format!("<a class='up' href='{href}'>\u{2039} {}</a>", esc(&label)))
        .unwrap_or_default();
    let title = if title.is_empty() {
        String::new()
    } else {
        format!("<h1>{}</h1>", esc(title))
    };
    let right = if right.is_empty() {
        String::new()
    } else {
        format!("<span class='mt'>{}</span>", esc(right))
    };
    format!("<div class='hd'>{up}{title}{right}{}</div>\n", chip.trim_end())
}

/// The key a screen says it is, when it is a valid one, else the key asked for.
fn safe_key<'a>(said: &'a str, asked: &'a str) -> &'a str {
    if api::valid_key(said) {
        said
    } else {
        asked
    }
}

fn up_link(token: &str, head: &api::Head) -> Option<(String, String)> {
    head.up
        .as_ref()
        .map(|up| (cat_href(token, &up.k, 1, "", &[]), up.label.clone()))
}

/// The `b` and `bp` of the list a list page was reached from.
fn carried(params: &Params) -> Vec<String> {
    let mut extra = Vec::new();
    if !params.b.is_empty() {
        extra.push(format!("b={}", params.b));
        if params.bp > 1 {
            extra.push(format!("bp={}", params.bp));
        }
    }
    extra
}

/// The back link of a list: the list it was reached from, at the page it was
/// left on; or, from search results, the front with the words still in the
/// field; else what the server says.
fn list_up(token: &str, head: &api::Head, params: &Params, key: &str) -> Option<(String, String)> {
    let up = head.up.as_ref()?;
    let href = if !params.b.is_empty() {
        let q = if api::takes_query(&params.b) { params.q.as_str() } else { "" };
        cat_href(token, &params.b, params.bp, q, &[])
    } else if up.k == "front" && api::takes_query(key) {
        cat_href(token, "front", 1, &params.q, &[])
    } else {
        cat_href(token, &up.k, 1, "", &[])
    };
    Some((href, up.label.clone()))
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        "<input type='hidden' name='{name}' value='{}'>",
        esc(value)
    )
}

/// The fields every button of a book page carries so the answer returns to
/// the list the person came from.
fn hidden_origin(id: &str, origin: &Origin) -> String {
    let mut out = hidden("id", id);
    if !origin.b.is_empty() {
        out.push_str(&hidden("b", &origin.b));
        out.push_str(&hidden("bp", &origin.bp.to_string()));
    }
    if !origin.q.is_empty() {
        out.push_str(&hidden("q", &origin.q));
    }
    out
}

/// `Previous` and `Next`, by page number alone. The server counts pages of 9
/// rows for a page in full screen and of 8 for the stock window, so when the
/// window changes between two pages of a list (sync paused or resumed in the
/// middle of it) the next one starts a few rows further on or back: page 3
/// starts at row 19 instead of 17. That is rare, `Previous` shows the rows
/// that were passed over, and it is accepted.
fn pager(token: &str, key: &str, page: usize, pages: usize, q: &str, carry: &[String]) -> String {
    if pages <= 1 {
        return String::new();
    }
    let q = if api::takes_query(key) { q } else { "" };
    let previous = if page > 1 {
        format!(
            "<a href='{}'>\u{2039} Previous</a>",
            cat_href(token, key, page.saturating_sub(1), q, carry)
        )
    } else {
        "<span>\u{2039} Previous</span>".to_string()
    };
    let next = if page < pages {
        format!(
            "<a href='{}'>Next \u{203a}</a>",
            cat_href(token, key, page.saturating_add(1), q, carry)
        )
    } else {
        "<span>Next \u{203a}</span>".to_string()
    };
    format!("<div class='pg'>{previous}{next}</div>\n")
}

/// The words after a snippet's hits: hits are bold, everything else plain.
fn snippet_html(pairs: &[(String, bool)]) -> String {
    pairs
        .iter()
        .map(|(text, hit)| {
            if *hit {
                format!("<b>{}</b>", esc(text))
            } else {
                esc(text)
            }
        })
        .collect()
}

// ---- front ---------------------------------------------------------------------------------

/// `The Tidewater Quartet #3` as `#3 The Tidewater Quartet`: in a narrow
/// column the cut falls on the name, never on the number.
pub fn number_first(sub: &str) -> String {
    if let Some((name, number)) = sub.rsplit_once(" #") {
        let digits = number.chars().all(|c| c.is_ascii_digit() || c == '.');
        if digits && !number.is_empty() && !name.is_empty() && !name.contains(" \u{b7} ") {
            return format!("#{number} {name}");
        }
    }
    sub.to_string()
}

fn front_row(
    token: &str,
    row: &BookRow,
    here: &HashSet<&str>,
    downloading: u64,
    origin: &Origin,
) -> String {
    let word = row_word(
        here.contains(row.id.as_str()),
        downloading != 0 && downloading == crate::sync::id_hash(&row.id),
        row.state,
    )
    .map(|word| format!("<em>{word}</em>"))
    .unwrap_or_default();
    format!(
        "<a class='fr' href='{}'><b>{}</b>{word}<i>{}</i></a>\n",
        book_href(token, &row.id, origin),
        esc(&row.title),
        esc(&number_first(&row.sub))
    )
}

fn front_body(model: &PageModel, facts: &Facts, front: &Front, params: &Params) -> String {
    let token = model.token.as_str();
    let here = here_set(model);
    let origin = Origin {
        b: String::new(),
        bp: 1,
        q: String::new(),
    };
    let mut out = header(
        None,
        &front.head.title,
        front.head.meta.as_deref().unwrap_or(""),
        &title_chip(model),
    );
    let q = params.q.as_str();
    out.push_str(&format!(
        "<form class='sf' method='get' action='/{token}/cat'>\
         <input type='text' name='q' value='{}' placeholder='Titles, authors, series' maxlength='80' autocomplete='off' autocorrect='off' autocapitalize='none'>\
         <button type='submit' name='k' value='search'>Search</button>{}</form>\n",
        esc(q),
        if front.fulltext {
            "<button type='submit' name='k' value='fulltext'>In text</button>"
        } else {
            ""
        }
    ));
    let mut room = if is_full(model) {
        api::MAX_FRONT_ROWS
    } else {
        api::STOCK_FRONT_ROWS
    };
    for section in &front.sections {
        let drawn = section.rows.len().min(room);
        if drawn == 0 {
            continue;
        }
        room = room.saturating_sub(drawn);
        let more = section
            .more
            .as_ref()
            .map(|more| {
                format!(
                    "<a href='{}'>{} \u{203a}</a>",
                    cat_href(token, &more.k, 1, "", &[]),
                    esc(&more.label)
                )
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "<div class='sh'><b>{}</b>{more}</div>\n",
            esc(&section.title)
        ));
        for row in section.rows.iter().take(drawn) {
            out.push_str(&front_row(token, row, &here, facts.downloading, &origin));
        }
    }
    if !front.nav.is_empty() {
        out.push_str("<div class='sh'><b>Browse</b></div>\n<div class='bn'>");
        for link in &front.nav {
            out.push_str(&format!(
                "<a href='{}'>{}</a>",
                cat_href(token, &link.k, 1, "", &[]),
                esc(&link.label)
            ));
        }
        out.push_str("</div>\n");
    }
    out
}

// ---- grid ----------------------------------------------------------------------------------

fn grid_body(model: &PageModel, grid: &Grid) -> String {
    let token = model.token.as_str();
    let mut out = header(
        up_link(token, &grid.head),
        &grid.head.title,
        grid.head.meta.as_deref().unwrap_or(""),
        "",
    );
    out.push_str("<div class='gr'>");
    for cell in &grid.cells {
        match &cell.k {
            Some(k) => out.push_str(&format!(
                "<a class='gc' href='{}'><b>{}</b><span>{}</span></a>",
                cat_href(token, k, 1, "", &[]),
                esc(&cell.label),
                cell.count
            )),
            None => out.push_str(&format!(
                "<span class='gc off'><b>{}</b><span>{}</span></span>",
                esc(&cell.label),
                cell.count
            )),
        }
    }
    out.push_str("</div>\n");
    out
}

// ---- list ----------------------------------------------------------------------------------

fn list_row(
    token: &str,
    row: &BookRow,
    here: &HashSet<&str>,
    downloading: u64,
    origin: &Origin,
) -> String {
    let word = row_word(
        here.contains(row.id.as_str()),
        downloading != 0 && downloading == crate::sync::id_hash(&row.id),
        row.state,
    )
    .map(|word| format!("<em>{word}</em>"))
    .unwrap_or_default();
    let href = book_href(token, &row.id, origin);
    match &row.snippet {
        Some(pairs) => format!(
            "<a class='lr fx' href='{href}'><span class='tl'><b>{}</b>{word}</span><span class='sn'>{}</span></a>\n",
            esc(&row.title),
            snippet_html(pairs)
        ),
        None => format!(
            "<a class='lr' href='{href}'><b>{}</b><span class='sl'><i>{}</i>{word}</span></a>\n",
            esc(&row.title),
            esc(&row.sub)
        ),
    }
}

fn list_body(model: &PageModel, facts: &Facts, list: &List, params: &Params) -> String {
    let token = model.token.as_str();
    let here = here_set(model);
    let key = safe_key(&list.head.key, &params.k);
    let origin = Origin {
        b: key.to_string(),
        bp: list.page,
        q: if api::takes_query(key) {
            params.q.clone()
        } else {
            String::new()
        },
    };
    // The device list with a pager has no room for a line of its own below
    // it (the rows, the pager and the band fill the window): its free space
    // rides in the header, beside the page count.
    let free = (key == "device")
        .then(|| home_page::free_text(model.free_bytes))
        .flatten();
    let free_in_header = list.pages > 1 && free.is_some();
    let right = if list.pages > 1 {
        match (&free, free_in_header) {
            (Some(free), true) => format!("{free} free \u{b7} {} of {}", list.page, list.pages),
            _ => format!("{} of {}", list.page, list.pages),
        }
    } else {
        list.head.meta.clone().unwrap_or_default()
    };
    let mut out = header(list_up(token, &list.head, params, key), &list.head.title, &right, "");
    if list.rows.is_empty() {
        let sentence = list.empty.as_deref().unwrap_or("Nothing here.");
        out.push_str(&format!("<p class='em'>{}</p>\n", esc(sentence)));
        return out;
    }
    // Going into an author or a series remembers this list and its page.
    let nav_from = {
        let mut extra = vec![format!("b={key}")];
        if list.page > 1 {
            extra.push(format!("bp={}", list.page));
        }
        extra
    };
    let room = if is_full(model) {
        api::MAX_ROWS
    } else {
        api::STOCK_ROWS
    };
    for row in list.rows.iter().take(room) {
        match row {
            Row::Book(book) => {
                out.push_str(&list_row(token, book, &here, facts.downloading, &origin))
            }
            Row::Nav(nav) => out.push_str(&format!(
                "<a class='lr nr' href='{}'><b>{}</b>{}<u>\u{203a}</u></a>\n",
                cat_href(token, &nav.k, 1, "", &nav_from),
                esc(&nav.label),
                nav.meta
                    .as_deref()
                    .map(|meta| format!("<span>{}</span>", esc(meta)))
                    .unwrap_or_default()
            )),
        }
    }
    out.push_str(&pager(
        token,
        key,
        list.page,
        list.pages,
        &params.q,
        &carried(params),
    ));
    if !free_in_header {
        if let Some(free) = free {
            out.push_str(&format!("<p class='fs'>Free space {}</p>\n", esc(&free)));
        }
    }
    out
}

// ---- text (notes) ---------------------------------------------------------------------------

fn note_item(model: &PageModel, item: &NoteItem, origin: &Origin) -> String {
    let token = model.token.as_str();
    let source = item
        .source
        .as_deref()
        .map(|source| format!("<span class='src'>{}</span>", esc(source)))
        .unwrap_or_default();
    let quote = item
        .quote
        .as_deref()
        .map(|quote| format!("<span class='q'>{}</span>", esc(quote)))
        .unwrap_or_default();
    let note = item
        .note
        .as_deref()
        .map(|note| format!("<span class='n'>{}</span>", esc(note)))
        .unwrap_or_default();
    let when = item.when.and_then(|ts| home_page::date_text(ts, model));
    // Who made it comes first: the line is cut at its right edge, and the
    // name is what tells two readers' items of one passage apart.
    let line = [
        item.who.as_deref().map(|who| format!("<b>{}</b>", esc(who))),
        item.place.as_deref().map(esc),
        when.as_deref().map(esc),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" \u{b7} ");
    let wh = if line.is_empty() {
        String::new()
    } else {
        format!("<span class='wh'>{line}</span>")
    };
    let both = item.quote.is_some() && item.note.is_some() && item.kind == NoteKind::Highlight;
    // Room is shared by what is there: a note alone gets the lines a quote
    // would have had, and with no source line there is one more.
    let mut class = String::from("nt");
    if both {
        class.push_str(" hn");
    }
    if item.quote.is_none() && item.note.is_some() {
        class.push_str(" na");
    }
    if item.source.is_none() {
        class.push_str(" ns");
    }
    let inner = format!("{source}{quote}{note}{wh}");
    // The whole item is the tap target when it leads to a book.
    match (&item.source, &item.book) {
        (Some(_), Some(id)) => format!(
            "<a class='{class}' href='{}'>{inner}</a>\n",
            book_href(token, id, origin)
        ),
        _ => format!("<div class='{class}'>{inner}</div>\n"),
    }
}

/// Whose notes the page lists, as tabs like the Library's. What was chosen is
/// in the key of the page, so the pager, a book's way back and the header's
/// handle keep it like any other list. A child has nobody else's to choose.
fn choice_tabs(model: &PageModel, text: &Text) -> String {
    let child = home_page::active_reader(model).is_some_and(|reader| reader.child);
    let Some(people) = model
        .people
        .as_ref()
        .filter(|_| !child && !text.choice.is_empty())
    else {
        return String::new();
    };
    // As in the Library: narrower from the tab of a fifth reader on.
    let mut out = String::from(if text.choice.len() >= 6 {
        "<div class='lt many'>"
    } else {
        "<div class='lt'>"
    });
    for tab in &text.choice {
        let label = people
            .readers
            .iter()
            .find(|reader| reader.name == tab.label)
            .map_or_else(|| tab.label.clone(), |reader| home_page::short_name(people, reader));
        out.push_str(&format!(
            "<a{} href='{}'><span>{}</span><u>{}</u></a>",
            if tab.on { " class='on'" } else { "" },
            cat_href(&model.token, &tab.k, 1, "", &[]),
            esc(&label),
            tab.count
        ));
    }
    out.push_str("</div>\n");
    out
}

fn text_body(model: &PageModel, text: &Text, params: &Params) -> String {
    let token = model.token.as_str();
    let right = if text.pages > 1 {
        format!("{} of {}", text.page, text.pages)
    } else {
        text.head.meta.clone().unwrap_or_default()
    };
    let mut out = header(up_link(token, &text.head), &text.head.title, &right, "");
    out.push_str(&choice_tabs(model, text));
    if text.items.is_empty() {
        let sentence = text.empty.as_deref().unwrap_or("Nothing here.");
        out.push_str(&format!("<p class='em'>{}</p>\n", esc(sentence)));
        return out;
    }
    let key = safe_key(&text.head.key, &params.k);
    let origin = Origin {
        b: key.to_string(),
        bp: text.page,
        q: String::new(),
    };
    for item in &text.items {
        out.push_str(&note_item(model, item, &origin));
    }
    out.push_str(&pager(token, key, text.page, text.pages, &params.q, &[]));
    out
}

// ---- book ----------------------------------------------------------------------------------

fn form(token: &str, action: &str, fields: &str, button: &str) -> String {
    format!(
        "<form method='post' action='/{token}/{action}'>{fields}<button type='submit'>{button}</button></form>"
    )
}

fn cover_html(token: &str, book: &BookScreen, facts: &Facts) -> String {
    if book.cover.is_some() && facts.cover_ready {
        return format!(
            "<img src='/{token}/ccover/{}.jpg' alt='' width='120' height='160'>",
            book.id
        );
    }
    format!(
        "<span class='tc v{}'><u>{}</u></span>",
        home_page::variant(&book.id),
        esc(&home_page::display_title(&book.head.title))
    )
}

/// Whose the book is and what only this Kindle knows about it, for the line
/// under the book's head: `Your book`, `Serena's book` or `Shared book`,
/// then how far it was read and when (when the file is here). With reader
/// positions in force that is how far `active` has read it, whoever the book
/// belongs to. `None` when there is nothing to say: no copy for this Kindle,
/// and not here.
fn whose_line(model: &PageModel, book: &BookScreen, active: &str) -> Option<String> {
    let local = model
        .books
        .iter()
        .find(|local| local.available && local.id == book.id);
    let has_copy = matches!(
        book.delivery.state,
        DeliveryState::Converting
            | DeliveryState::Preparing
            | DeliveryState::Ready
            | DeliveryState::OnDevice
            | DeliveryState::Removing
            | DeliveryState::Failed
    );
    let whose = match &book.reader {
        Some(reader) if reader.id == active => "Your book".to_string(),
        Some(reader) => format!("{}'s book", reader.name),
        None if local.is_some() || has_copy => "Shared book".to_string(),
        None => return None,
    };
    let mut line = format!("<b>{}</b>", esc(&whose));
    if let Some(local) = local {
        let (progress, last_read) = local.read_by(Some(active));
        let progress = progress.filter(|value| value.is_finite());
        let read = match home_page::kind_of(local, Some(active)) {
            home_page::Kind::Finished => Some("finished".to_string()),
            home_page::Kind::Reading => home_page::percent_text(progress.filter(|value| *value > 0.0))
                .map(|percent| format!("{percent} read")),
            home_page::Kind::New | home_page::Kind::Missing => Some("not started".to_string()),
        };
        let when = last_read
            .and_then(|ts| home_page::last_read_text(ts, model))
            .map(|when| format!("last read {when}"));
        for part in [read, when].into_iter().flatten() {
            line.push_str(&format!(" \u{b7} {}", esc(&part)));
        }
    }
    Some(line)
}

fn book_body(
    model: &PageModel,
    facts: &Facts,
    book: &BookScreen,
    plan: &Plan,
    params: &Params,
) -> String {
    let token = model.token.as_str();
    let origin = params.origin();
    let can_open = model.gate.is_none();
    let active = home_page::active_reader(model);
    // Opened from the Library (People on): Back leads to the tab and the
    // page it was opened from.
    let library = active.and_then(|_| home_page::library_back(token, &params.b, params.bp));
    let back = match library {
        Some(href) => (href, "Library".to_string()),
        None => (params.back_href(token), "Back".to_string()),
    };
    let mut out = header(Some(back), "", "", &title_chip(model));
    let mut meta = Vec::new();
    if let Some(text) = &book.head.meta {
        meta.push(text.clone());
    }
    if let Some(bytes) = book.size_bytes {
        meta.push(api::size_text(bytes));
    }
    out.push_str(&format!(
        "<div class='bh'><span class='bc'>{}</span><span class='bm'><h1>{}</h1><span class='by'>{}</span><span class='mi'>{}</span></span></div>\n",
        cover_html(token, book, facts),
        esc(&book.head.title),
        esc(&book.by),
        esc(&meta.join(" \u{b7} "))
    ));
    let mut line = esc(&plan.line);
    if let Some(grey) = plan.grey {
        line.push_str(&format!(" <i>{}</i>", esc(grey)));
    }
    if plan.button == Some(Button::Open) && !can_open {
        line.push_str(" <i>It cannot be opened from here right now.</i>");
    }
    if plan.still {
        line.push_str(
            " <i>Still working; the book appears on Home when it arrives.</i>",
        );
    }
    if let Some(whose) = active.and_then(|reader| whose_line(model, book, &reader.id)) {
        out.push_str(&format!("<p class='wb'>{whose}</p>\n"));
    }
    out.push_str(&format!("<p class='sb'>{line}</p>\n"));
    // `Make it mine`: only with People on, and only when the server allows it.
    // It is not kept for later, so it is not there without a network.
    let claim = (active.is_some() && book.delivery.can_claim && !model.net.offline()).then(|| {
        form(
            token,
            "claim",
            &hidden_origin(&book.id, &origin),
            "<span class='cta alt'>Make it mine</span>",
        )
    });
    let check_again = plan
        .still
        .then(|| params.with_w(0).with_r(0).href(token));
    if let (Some(href), None) = (&check_again, &claim) {
        out.push_str(&format!(
            "<div class='ix'><a href='{href}'>Check again</a></div>\n"
        ));
    }
    // Which page of the website the percent above is, as on Home's buttons.
    let said = model
        .books
        .iter()
        .find(|local| local.id == book.id)
        .and_then(|local| local.web_of(active.map(|reader| reader.id.as_str())))
        .map(|at| hidden("w", &at.to_string()))
        .unwrap_or_default();
    let button = match plan.button {
        Some(Button::Open) if can_open => Some(form(
            token,
            "open",
            &format!("{}{}{}{said}", hidden("id", &book.id), hidden("v", "home"), hidden("p", "1")),
            "<span class='cta'>Open</span>",
        )),
        Some(Button::Open) | None => None,
        Some(Button::Send(label)) => Some(form(
            token,
            "send",
            &hidden_origin(&book.id, &origin),
            &format!("<span class='cta'>{}</span>", esc(label)),
        )),
        Some(Button::Keep) => Some(form(
            token,
            "keep",
            &hidden_origin(&book.id, &origin),
            "<span class='cta'>Keep it</span>",
        )),
    };
    match (button, claim, check_again) {
        (Some(button), None, _) => out.push_str(&format!("<div class='bt'>{button}</div>\n")),
        // The book's own button keeps the wide place; `Make it mine` stands
        // beside it, so the page is no taller.
        (Some(button), Some(claim), _) => {
            out.push_str(&format!("<div class='bt two'>{button}{claim}</div>\n"))
        }
        // A page that waits with nothing else to press: once the refreshes
        // are used up, `Check again` stands beside `Make it mine` instead of
        // on a line of its own.
        (None, Some(claim), Some(href)) => out.push_str(&format!(
            "<div class='bt two'>{claim}<a href='{href}'><span class='cta alt'>Check again</span></a></div>\n"
        )),
        (None, Some(claim), None) => out.push_str(&format!("<div class='bt'>{claim}</div>\n")),
        (None, None, _) => {}
    }
    if let Some(PlanLink::Library) = plan.link {
        // What fills this Kindle is everybody's books, not one reader's.
        let href = match active {
            Some(_) => home_page::lib_href(token, &home_page::Shelf::All, home_page::Sort::Recent, 1),
            None => format!("/{token}/home?v=lib"),
        };
        out.push_str(&format!(
            "<div class='ix'><a href='{href}'>See what is on this Kindle</a></div>\n"
        ));
    }
    if !book.blurb.is_empty() {
        let blurb = if is_full(model) {
            esc(&book.blurb)
        } else {
            esc(&api::clean(&book.blurb, api::STOCK_BLURB))
        };
        out.push_str(&format!("<p class='bl'>{blurb}</p>\n"));
    }
    if !book.links.is_empty() {
        out.push_str("<div class='ln'>");
        for link in &book.links {
            out.push_str(&format!(
                "<a href='{}'><span>{}</span></a>",
                cat_href(token, &link.k, 1, "", &[]),
                esc(&link.label)
            ));
        }
        out.push_str("</div>\n");
    }
    if let Some(PlanLink::Remove) = plan.link {
        let mut extra = vec!["c=rm".to_string()];
        if !params.b.is_empty() {
            extra.push(format!("b={}", params.b));
            if params.bp > 1 {
                extra.push(format!("bp={}", params.bp));
            }
        }
        out.push_str(&format!(
            "<a class='rl' href='{}'>Remove from this Kindle</a>\n",
            cat_href(token, &format!("book:{}", book.id), 1, &params.q, &extra)
        ));
    }
    out
}

fn confirm_body(model: &PageModel, book: &BookScreen, params: &Params) -> String {
    let token = model.token.as_str();
    let origin = params.origin();
    let title = home_page::display_title(&book.head.title);
    let back = cat_href(
        token,
        &format!("book:{}", book.id),
        1,
        &params.q,
        &if params.b.is_empty() {
            Vec::new()
        } else {
            vec![format!("b={}", params.b), format!("bp={}", params.bp)]
        },
    );
    format!(
        "<div class='cf'><h1>Remove \u{201c}{}\u{201d} from this Kindle?</h1>\
         <p>Your place and highlights are saved to Folio first. The book stays in the Folio catalog.</p></div>\n\
         <div class='bt two'>{}<a href='{back}'><span class='cta alt'>Keep it here</span></a></div>\n",
        esc(&title),
        form(
            token,
            "remove",
            &hidden_origin(&book.id, &origin),
            "<span class='cta'>Remove</span>"
        )
    )
}

// ---- entry points ---------------------------------------------------------------------------

/// Which book page applies: the plan and, when the person asked for the
/// confirmation and it applies, `confirm`.
pub fn book_plan(model: &PageModel, facts: &Facts, book: &BookScreen, params: &Params) -> Plan {
    let here = here_set(model).contains(book.id.as_str());
    let plan = plan_book(
        book,
        here,
        facts,
        model.paused || model.gate == Some(Gate::Paused),
        model.free_bytes,
        params.r,
    );
    let plan = if facts.kept && !here {
        kept(model, params.r)
    } else if model.net.offline() {
        offline(plan)
    } else {
        plan
    };
    unserved(plan, model)
}

/// A book that was sent without a network: there is nothing to press, it goes
/// by itself.
fn kept(model: &PageModel, r: u8) -> Plan {
    let offline = model.net.offline();
    Plan {
        row: 23,
        line: if offline {
            "It will come when the Kindle is online."
        } else {
            "The Kindle is online again. Folio is asked for the book in a moment."
        }
        .to_string(),
        grey: None,
        button: None,
        link: None,
        refresh: !offline && r < BOOK_REFRESHES,
        still: false,
    }
}

/// The plan of a page from memory. What needs Folio now is left out, and
/// nothing refreshes itself; a book can be opened, and one can be sent, which
/// is kept.
fn offline(plan: Plan) -> Plan {
    let coming = (7..=11).contains(&plan.row);
    Plan {
        row: if coming { 24 } else { plan.row },
        line: if coming {
            "On its way. It will come when the Kindle is online.".to_string()
        } else {
            plan.line
        },
        button: plan.button.filter(|button| *button != Button::Keep),
        link: plan.link.filter(|link| *link != PlanLink::Remove),
        refresh: false,
        still: false,
        ..plan
    }
}

/// The rows of the table that promise a pass or ask the server to queue a
/// book: Ready, the three send buttons.
const ROWS_NEEDING_A_PASS: [u8; 4] = [9, 12, 19, 20];

/// A page must not promise what this Kindle cannot do: with sync refused
/// nothing arrives, and with storage unreadable it cannot be told what is
/// here. The band above says why; the line says what it means for the book.
fn unserved(plan: Plan, model: &PageModel) -> Plan {
    let line = if !ROWS_NEEDING_A_PASS.contains(&plan.row) {
        return plan;
    } else if !model.storage_ok {
        "This Kindle cannot say what it holds while its storage is busy. Nothing is sent now."
    } else if model.gate == Some(Gate::Frozen) {
        "This Kindle is not syncing, so nothing is sent to it now."
    } else {
        return plan;
    };
    Plan {
        row: 22,
        line: line.to_string(),
        button: None,
        refresh: false,
        still: false,
        ..plan
    }
}

/// A fetched screen as a page.
pub fn render_screen(model: &PageModel, facts: &Facts, params: &Params, screen: &Screen) -> String {
    let token = model.token.as_str();
    let (class, body) = match screen {
        Screen::Front(front) => ("front", front_body(model, facts, front, params)),
        Screen::Grid(grid) => ("grid", grid_body(model, grid)),
        Screen::List(list) => ("list", list_body(model, facts, list, params)),
        Screen::Text(text) => ("text", text_body(model, text, params)),
        Screen::Book(book) => return render_book(model, facts, params, book),
    };
    // A notice that says "checks again by itself" does so.
    let wait_url = (params.n == Some(CatNotice::Wait)).then(|| params.plain_href(token));
    let refresh = wait_url.as_deref().map(|url| (WAIT_REFRESH_SECS, url));
    document(model, params, refresh, class, &body)
}

fn render_book(model: &PageModel, facts: &Facts, params: &Params, book: &BookScreen) -> String {
    let token = model.token.as_str();
    let plan = book_plan(model, facts, book, params);
    if params.confirm && plan.row == 3 && !model.net.offline() {
        let body = confirm_body(model, book, params);
        return document(model, params, None, "confirm", &body);
    }
    // A confirmation asked for where it does not apply: the book page, and
    // with REMOVALS=0 the band that explains it.
    let mut shown = params.clone();
    shown.confirm = false;
    if params.confirm && shown.n.is_none() && !facts.removals {
        shown.n = Some(CatNotice::RmOff);
    }
    let refresh_url = plan
        .refresh
        .then(|| shown.with_w(0).with_r(shown.r.saturating_add(1)).href(token));
    let body = book_body(model, facts, book, &plan, &shown);
    let wait_url = (shown.n == Some(CatNotice::Wait)).then(|| shown.plain_href(token));
    let refresh = match (&refresh_url, &wait_url) {
        (Some(url), _) => Some((BOOK_REFRESH_SECS, url.as_str())),
        (None, Some(url)) => Some((WAIT_REFRESH_SECS, url.as_str())),
        (None, None) => None,
    };
    document(model, &shown, refresh, "book", &body)
}

/// `Asking Folio…`, refreshing itself into the next round.
pub fn render_waiting(model: &PageModel, params: &Params) -> String {
    let token = model.token.as_str();
    let next = params
        .with_w(params.w.saturating_add(1))
        .href_with_notice(token);
    let body = "<div class='pb2'><h1>Asking Folio\u{2026}</h1></div>\n";
    document(
        model,
        params,
        Some((WAIT_REFRESH_SECS, next.as_str())),
        "wait",
        body,
    )
}

/// A page of the catalog that was not seen before, without a network. In
/// airplane mode Wi-Fi can be turned on from here; the page then refreshes
/// itself until the catalog is there.
pub fn render_offline(model: &PageModel, params: &Params) -> String {
    let token = model.token.as_str();
    if model.net.connecting {
        let next = params.with_w(1).href(token);
        let body = "<div class='pb2'><h1>Connecting\u{2026}</h1></div>\n";
        return document(
            model,
            params,
            Some((home_page::CONNECT_REFRESH_SECS, next.as_str())),
            "wait",
            body,
        );
    }
    let button = if model.net.network == Network::Airplane {
        form(token, "wifi", &hidden_screen(params), "<span class='cta'>Turn on Wi-Fi</span>")
    } else {
        String::new()
    };
    let body = format!(
        "<div class='pb2'><h1>The catalog needs a network.</h1>\
         <p>The books on this Kindle are {}.</p>{button}</div>\n",
        if home_page::has_library(model) { "in Library" } else { "on Home" }
    );
    document(model, params, None, "problem", &body)
}

/// `(heading, sentence, button)` of a problem page.
pub fn problem_words(problem: Problem) -> (&'static str, &'static str, Option<&'static str>) {
    match problem {
        Problem::Offline => (
            "Folio can't be reached.",
            "Check Wi-Fi, then try again. The books on this Kindle still open from Home.",
            Some("Try again"),
        ),
        Problem::Busy => ("Folio is busy.", "Try again in a minute.", Some("Try again")),
        Problem::Unauthorized => (
            "Folio no longer accepts this Kindle.",
            "Check this device's token in Folio on a computer.",
            None,
        ),
        Problem::CatalogOff => (
            "The catalog is switched off for this Kindle.",
            "Turn it on in Folio: Devices, this Kindle, Catalog on the Kindle.",
            None,
        ),
        Problem::NotesOff => ("Notes are switched off for this Kindle.", "", Some("Catalog")),
        Problem::NotFound => (
            "Folio does not have that page any more.",
            "",
            Some("Catalog"),
        ),
        Problem::NoCatalog => (
            "This Folio has no catalog for this Kindle.",
            "The Folio server may need an update.",
            None,
        ),
        Problem::Newer => ("This screen needs a newer kindled.", "", Some("Catalog")),
        Problem::Unreadable => (
            "Folio sent an answer this Kindle could not read.",
            "See kindled.log.",
            Some("Try again"),
        ),
    }
}

pub fn render_problem(model: &PageModel, params: &Params, problem: Problem) -> String {
    let token = model.token.as_str();
    let (heading, sentence, button) = problem_words(problem);
    let sentence = if sentence.is_empty() {
        String::new()
    } else {
        format!("<p>{}</p>", esc(sentence))
    };
    let button = button
        .map(|label| {
            let href = if label == "Catalog" {
                cat_href(token, "front", 1, "", &[])
            } else {
                params.plain_href(token)
            };
            format!("<a href='{href}'><span class='cta'>{}</span></a>", esc(label))
        })
        .unwrap_or_default();
    let body = format!("<div class='pb2'><h1>{}</h1>{sentence}{button}</div>\n", esc(heading));
    document(model, params, None, "problem", &body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog_api::parse_screen;
    use crate::api::{Quote, Reader};
    use crate::home_page::{
        BookView, Local, PassOutcome, Pending, People, Place, Shelf, Sort, SyncStatus, View,
    };

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const NOW: i64 = 1_797_000_000;
    const ID: &str = "e7b5786676cad3a14fd9";

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../fixtures/catalog/", $name))
        };
    }

    fn utc(ts: i64) -> Option<Local> {
        let days = ts.div_euclid(86_400);
        let secs = ts.rem_euclid(86_400);
        // Civil date from days since the epoch (Hinnant).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        Some(Local {
            year: year as i32,
            month: month as u32,
            day: day as u32,
            hour: (secs / 3600) as u32,
            minute: (secs % 3600 / 60) as u32,
        })
    }

    fn book_view(id: &str, title: &str) -> BookView {
        BookView {
            id: id.into(),
            title: title.into(),
            author: None,
            progress: None,
            last_read: None,
            cover: None,
            cover_large: None,
            available: true,
            owner: None,
            places: None,
            web: None,
            children: vec![],
        }
    }

    fn model_with(books: Vec<BookView>) -> PageModel {
        PageModel {
            frame: home_page::Frame::Stock,
            token: TOKEN.into(),
            books,
            pending: vec![],
            links: vec![],
            gate: None,
            storage_ok: true,
            sync: SyncStatus {
                when: Some(NOW - 600),
                outcome: PassOutcome::Ok,
                errors: 0,
                running: false,
            },
            free_bytes: Some(3_100_000_000),
            lan_address: None,
            version: "0.5.0+abc1234".into(),
            paused: false,
            view: View::Home,
            page: 1,
            notice: None,
            now: NOW,
            local: utc,
            catalog: true,
            on_way: 2,
            people: None,
            leave: home_page::Leave::Free,
            question: None,
            undone: None,
            shelf: Shelf::Mine,
            sort: Sort::Recent,
            net: home_page::Net::default(),
        }
    }

    fn params(query: &str) -> Params {
        Params::from_form(&Form::parse(query).unwrap())
    }

    fn screen(body: &str) -> Screen {
        parse_screen(body.as_bytes()).unwrap()
    }

    fn facts() -> Facts {
        Facts {
            removals: true,
            min_free: 200 * 1024 * 1024,
            downloading: 0,
            book_in_use: false,
            cover_ready: false,
            kept: false,
        }
    }

    fn book(body: &str) -> BookScreen {
        let Screen::Book(book) = screen(body) else {
            panic!("book");
        };
        *book
    }

    fn plan(body: &str, here: bool, facts: &Facts) -> Plan {
        plan_book(&book(body), here, facts, false, Some(3_100_000_000), 0)
    }

    // ---- without a network ----

    /// A model without a network; a page from memory is ten minutes old.
    fn without(network: Network, seen: bool) -> PageModel {
        let mut model = model_with((0..9).map(|n| book_view(&format!("b{n}"), "Book")).collect());
        model.net.network = network;
        model.net.seen = seen.then_some(NOW - 600);
        model
    }

    #[test]
    fn a_catalog_page_that_was_never_seen_is_one_quiet_page_that_can_turn_wi_fi_on() {
        let asked = params("k=author:0eee8d3054610f4d&p=2&b=authors:m&bp=3");
        let page = render_offline(&without(Network::Airplane, false), &asked);
        assert!(page.contains(
            "<h1>The catalog needs a network.</h1><p>The books on this Kindle are in Library.</p>"
        ));
        // The button brings this very page back.
        assert!(
            page.contains(&format!(
                "<form method='post' action='/{TOKEN}/wifi'><input type='hidden' name='k' value='author:0eee8d3054610f4d'><input type='hidden' name='p' value='2'><input type='hidden' name='b' value='authors:m'><input type='hidden' name='bp' value='3'><button type='submit'><span class='cta'>Turn on Wi-Fi</span></button></form>"
            )),
            "{page}"
        );
        assert!(!page.contains("http-equiv") && !page.contains("can&#39;t be reached"));
        assert!(!page.contains("<script") && !page.contains('"'));

        // With Wi-Fi on there is nothing to press; without a Library, Home.
        let mut few = without(Network::Disconnected, false);
        few.books.truncate(1);
        let page = render_offline(&few, &asked);
        assert!(page.contains("The books on this Kindle are on Home."));
        assert!(!page.contains("<form"), "{page}");

        // After the tap it looks again by itself.
        let mut connecting = without(Network::Disconnected, false);
        connecting.net.connecting = true;
        let page = render_offline(&connecting, &params("k=new"));
        assert!(page.contains("<h1>Connecting\u{2026}</h1>"));
        assert!(page.contains(&format!(
            "<meta http-equiv='refresh' content='10;url=/{TOKEN}/cat?k=new&amp;w=1'>"
        )));
    }

    #[test]
    fn a_page_from_memory_says_when_it_was_seen() {
        let model = without(Network::Airplane, true);
        let front = render_screen(&model, &facts(), &params(""), &screen(fixture!("front.json")));
        let when = home_page::when_text(NOW - 600, &model).unwrap();
        assert!(
            front.contains(&format!(
                "<p class='band gate'><span><b>Offline.</b> This page is as you saw it {when}.</span></p>"
            )),
            "{front}"
        );
        // The answer to a button comes first, and with a network there is no band.
        let full = render_screen(&model, &facts(), &params("n=full"), &screen(fixture!("front.json")));
        assert!(full.contains("already waiting") && !full.contains("as you saw it"));
        let online = render_screen(
            &without(Network::Online, false),
            &facts(),
            &params(""),
            &screen(fixture!("front.json")),
        );
        assert!(!online.contains("as you saw it"));
    }

    #[test]
    fn from_a_page_in_memory_a_book_can_be_sent_and_opened_and_nothing_else() {
        let render = |body: &str, facts: &Facts, here: bool, query: &str| {
            let mut model = without(Network::Disconnected, true);
            let id = book(body).id;
            if here {
                model.books.push(book_view(&id, "Here"));
            }
            render_screen(&model, facts, &params(&format!("k=book:{id}{query}")), &screen(body))
        };
        let actions = |page: &str| -> Vec<String> {
            page.split("<nav").next().unwrap()
                .split(&format!("action='/{TOKEN}/"))
                .skip(1)
                .map(|rest| rest.split('\'').next().unwrap().to_string())
                .collect()
        };
        let none = render(fixture!("book-none.json"), &facts(), false, "");
        assert_eq!(actions(&none), ["send"]);
        assert!(!none.contains("http-equiv"));

        // Kept: what becomes of it, and no second button.
        let mut waits = facts();
        waits.kept = true;
        let kept = render(fixture!("book-none.json"), &waits, false, "");
        assert!(kept.contains("<p class='sb'>It will come when the Kindle is online.</p>"));
        assert!(actions(&kept).is_empty() && !kept.contains("http-equiv"));

        // On this Kindle: it opens, and it is not removed, also not by an
        // address from before.
        for query in ["", "&c=rm"] {
            let here = render(fixture!("book-on-device.json"), &facts(), true, query);
            assert_eq!(actions(&here), ["open"], "{query}");
            assert!(!here.contains("Remove"), "{query}");
        }
        let removing = render(fixture!("book-removing.json"), &facts(), true, "");
        assert!(actions(&removing).iter().all(|action| action != "keep"));
        // On its way when the network went: no promise of a minute.
        let queued = render(fixture!("book-queued.json"), &facts(), false, "");
        assert!(queued.contains("On its way. It will come when the Kindle is online."));
        assert!(!queued.contains("within a minute") && !queued.contains("http-equiv"));
    }

    #[test]
    fn a_kept_book_says_so_until_folio_was_asked_also_with_a_network() {
        let body = fixture!("book-none.json");
        let mut waits = facts();
        waits.kept = true;
        let model = without(Network::Online, false);
        let asked = params(&format!("k=book:{}", book(body).id));
        let page = render_screen(&model, &waits, &asked, &screen(body));
        assert!(page.contains("Folio is asked for the book in a moment."));
        assert!(page.contains("http-equiv"), "it looks again");
        assert!(!page.contains(&format!("action='/{TOKEN}/send'")));
        // It has come meanwhile: the ordinary page.
        let mut arrived = model;
        arrived.books.push(book_view(&book(body).id, "Here"));
        let page = render_screen(&arrived, &waits, &asked, &screen(body));
        assert!(page.contains("On this Kindle.") && !page.contains("in a moment"));
    }

    // ---- parameters ----

    #[test]
    fn parameters_fall_back_to_their_defaults() {
        let p = params("");
        assert_eq!(p.k, "front");
        assert_eq!((p.p, p.bp, p.w, p.r), (1, 1, 0, 0));
        assert!(p.q.is_empty() && p.b.is_empty() && !p.confirm && p.n.is_none());
        for bad in [
            format!("k={}", "a".repeat(65)),
            "k=a/b".to_string(),
            "k=a%2Fb".to_string(),
            "k=A".to_string(),
            "k=a:b:c".to_string(),
            "k=".to_string(),
        ] {
            assert_eq!(params(&bad).k, "front", "{bad}");
        }
        assert_eq!(params("k=author:0eee8d3054610f4d").k, "author:0eee8d3054610f4d");
        assert_eq!(params("b=authors:m").b, "authors:m");
        assert_eq!(params("b=x/y").b, "");
        for (text, expected) in [("0", 1), ("1", 1), ("7", 7), ("999", 999), ("1000", 999), ("x", 1), ("-3", 1), ("12345", 1)] {
            assert_eq!(params(&format!("p={text}")).p, expected, "p={text}");
            assert_eq!(params(&format!("bp={text}")).bp, expected, "bp={text}");
        }
        assert_eq!(params("w=9").w, 4);
        assert_eq!(params("w=3").w, 3);
        assert_eq!(params("w=x").w, 0);
        assert_eq!(params("r=99").r, 9);
        assert_eq!(params("r=5").r, 5);
        assert!(params("c=rm").confirm);
        assert!(!params("c=x").confirm);
        assert_eq!(params("n=sent").n, Some(CatNotice::Sent));
        assert_eq!(params("n=<b>").n, None);
    }

    #[test]
    fn the_query_is_cleaned_and_cut_inside_a_multi_byte_character() {
        assert_eq!(params("q=+varga+").q, "varga");
        assert_eq!(params("q=a%00b%07c").q, "abc");
        let long = format!("q={}%C3%A9", "a".repeat(79));
        assert_eq!(params(&long).q.len(), 79);
        assert_eq!(params(&format!("q={}", "%C3%A9".repeat(60))).q.len(), 80);
    }

    #[test]
    fn a_non_utf8_query_is_the_default() {
        // Form::parse refuses it; the handler then uses an empty form.
        assert!(Form::parse("q=%FF%FE").is_none());
        assert_eq!(Params::from_form(&Form::default()).k, "front");
    }

    #[test]
    fn notices_are_a_closed_set_with_a_band_each_except_sent() {
        for notice in CatNotice::ALL {
            assert_eq!(CatNotice::from_code(notice.code()), Some(notice));
            assert_eq!(notice.band().is_none(), notice == CatNotice::Sent);
        }
        assert_eq!(CatNotice::from_code("Sent"), None);
        assert_eq!(CatNotice::from_code(""), None);
        assert_eq!(CatNotice::from_code("nospace "), None);
        let codes: HashSet<_> = CatNotice::ALL.iter().map(|n| n.code()).collect();
        assert_eq!(codes.len(), 13);
        assert_eq!(
            CatNotice::Busy.band().unwrap().0,
            "Folio is busy."
        );
        assert_eq!(CatNotice::Unsure.band().unwrap().2, "Check again");
        // `busy` here is the catalog's word; Home's `busy` is another set.
        assert_eq!(crate::home_page::Notice::Busy.code(), "busy");
    }

    #[test]
    fn a_redirect_returns_to_the_list_with_the_notice_and_never_reflects_text() {
        let origin = Origin {
            b: "search".into(),
            bp: 2,
            q: "ilse varga".into(),
        };
        assert_eq!(
            redirect_url(TOKEN, Some(ID), &origin, Some(CatNotice::Cap)),
            format!("/{TOKEN}/cat?k=book:{ID}&q=ilse%20varga&b=search&bp=2&n=cap")
        );
        let none = Origin {
            b: String::new(),
            bp: 1,
            q: String::new(),
        };
        assert_eq!(
            redirect_url(TOKEN, Some(ID), &none, None),
            format!("/{TOKEN}/cat?k=book:{ID}")
        );
        assert_eq!(
            redirect_url(TOKEN, None, &origin, Some(CatNotice::Unknown)),
            format!("/{TOKEN}/cat?n=unknown")
        );
        assert!(!redirect_url(TOKEN, Some(ID), &origin, None).contains("&amp;"));
    }

    #[test]
    fn urls_leave_out_defaults_and_encode_the_query() {
        assert_eq!(cat_href(TOKEN, "front", 1, "", &[]), format!("/{TOKEN}/cat"));
        assert_eq!(
            cat_href(TOKEN, "new", 2, "", &[]),
            format!("/{TOKEN}/cat?k=new&amp;p=2")
        );
        assert_eq!(
            cat_href(TOKEN, "search", 1, "ilse varga&x", &[]),
            format!("/{TOKEN}/cat?k=search&amp;q=ilse%20varga%26x")
        );
        let origin = Origin {
            b: "search".into(),
            bp: 2,
            q: "varga".into(),
        };
        assert_eq!(
            book_href(TOKEN, ID, &origin),
            format!("/{TOKEN}/cat?k=book:{ID}&amp;q=varga&amp;b=search&amp;bp=2")
        );
        let none = Origin {
            b: String::new(),
            bp: 1,
            q: String::new(),
        };
        assert_eq!(book_href(TOKEN, ID, &none), format!("/{TOKEN}/cat?k=book:{ID}"));
        let p = params(&format!("k=book:{ID}&b=new&bp=3&r=2"));
        assert_eq!(p.back_href(TOKEN), format!("/{TOKEN}/cat?k=new&amp;p=3"));
        assert_eq!(params("k=book:x").back_href(TOKEN), format!("/{TOKEN}/cat"));
    }

    // ---- row words ----

    #[test]
    fn the_row_words_follow_the_table() {
        use RowState::*;
        assert_eq!(row_word(true, true, None), Some("Downloading"));
        assert_eq!(row_word(false, true, Queued), Some("Downloading"));
        assert_eq!(row_word(true, false, Removing), Some("Removing"));
        for state in [None, Queued, OnDevice, Failed, Unsendable] {
            assert_eq!(row_word(true, false, state), Some("On this Kindle"), "{state:?}");
        }
        assert_eq!(row_word(false, false, OnDevice), Some("On the way"));
        assert_eq!(row_word(false, false, Queued), Some("On the way"));
        assert_eq!(row_word(false, false, Removing), Some("Removing"));
        assert_eq!(row_word(false, false, Failed), Some("Not converted"));
        assert_eq!(row_word(false, false, Unsendable), Some("Cannot be sent"));
        assert_eq!(row_word(false, false, None), Option::None);
    }

    // ---- the state table: one test per row ----

    #[test]
    fn row_1_a_removal_of_a_book_just_read_waits() {
        let mut f = facts();
        f.book_in_use = true;
        let p = plan(fixture!("book-removing.json"), true, &f);
        assert_eq!(p.row, 1);
        assert!(p.line.contains("read in the last 5 minutes"));
        assert_eq!(p.button, Some(Button::Keep));
    }

    #[test]
    fn row_2_a_removal_is_deleted_at_the_next_sync() {
        let p = plan(fixture!("book-removing.json"), true, &facts());
        assert_eq!(p.row, 2);
        assert_eq!(p.line, "Marked for removal. It is deleted at the next sync.");
        assert_eq!(p.button, Some(Button::Keep));
    }

    #[test]
    fn row_3_with_removals_on_open_and_remove() {
        let p = plan(fixture!("book-on-device.json"), true, &facts());
        assert_eq!(p.row, 3);
        assert_eq!(p.line, "On this Kindle.");
        assert_eq!(p.button, Some(Button::Open));
        assert_eq!(p.link, Some(PlanLink::Remove));
        assert!(p.grey.is_none() && !p.refresh);
    }

    #[test]
    fn rows_4_and_5_are_apart() {
        let mut off = facts();
        off.removals = false;
        let four = plan(fixture!("book-on-device-removal-off.json"), true, &off);
        assert_eq!(four.row, 4);
        assert_eq!(four.grey, Some("Removing books is switched off on this Kindle."));
        assert_eq!(four.button, Some(Button::Open));
        assert!(four.link.is_none());
        // Removal off in the config wins even when the server could remove.
        assert_eq!(plan(fixture!("book-on-device.json"), true, &off).row, 4);
        let five = plan(fixture!("book-on-device-removal-off.json"), true, &facts());
        assert_eq!(five.row, 5);
        assert!(five.grey.unwrap().contains("has not heard yet"));
        assert!(five.link.is_none());
    }

    #[test]
    fn row_6_any_other_book_that_is_here_just_opens() {
        for body in [
            fixture!("book-none.json"),
            fixture!("book-converting.json"),
            fixture!("book-queued.json"),
            fixture!("book-failed-final.json"),
            fixture!("book-unsendable-drm.json"),
        ] {
            let p = plan(body, true, &facts());
            assert_eq!(p.row, 6);
            assert_eq!(p.button, Some(Button::Open));
            assert!(p.grey.is_none() && p.link.is_none());
        }
    }

    #[test]
    fn row_7_a_download_in_progress_says_so_with_the_size() {
        let mut f = facts();
        f.downloading = crate::sync::id_hash("1d0761c5ac75212a2f5e");
        let b = book(fixture!("book-queued.json"));
        f.downloading = crate::sync::id_hash(&b.id);
        let p = plan_book(&b, false, &f, false, Some(3_100_000_000), 0);
        assert_eq!(p.row, 7);
        assert!(p.line.starts_with("Downloading now ("), "{}", p.line);
        assert!(p.button.is_none() && p.refresh);
        // Another book's download does not count.
        f.downloading = crate::sync::id_hash("ffffffffffffffffffff");
        assert_eq!(plan_book(&b, false, &f, false, None, 0).row, 9);
        // And not at all when the book is already here.
        f.downloading = crate::sync::id_hash(&b.id);
        assert_eq!(plan_book(&b, true, &f, false, None, 0).row, 6);
    }

    #[test]
    fn row_8_comes_before_row_9() {
        let paused = plan(fixture!("book-queued-paused.json"), false, &facts());
        assert_eq!(paused.row, 8);
        assert!(paused.line.starts_with("Sync is paused"));
        assert!(paused.button.is_none() && !paused.refresh);
        // The local pause counts too.
        let b = book(fixture!("book-queued.json"));
        let local = plan_book(&b, false, &facts(), true, None, 0);
        assert_eq!(local.row, 8);
        assert_eq!(plan(fixture!("book-queued.json"), false, &facts()).row, 9);
    }

    #[test]
    fn row_9_ready_waits_for_the_next_sync_and_refreshes() {
        for body in [fixture!("book-queued.json"), fixture!("book-on-device.json")] {
            let p = plan(body, false, &facts());
            assert_eq!(p.row, 9);
            assert!(p.line.starts_with("Ready in Folio."));
            assert!(p.refresh && p.button.is_none());
        }
    }

    #[test]
    fn rows_10_and_11_refresh_while_folio_works() {
        let ten = plan(fixture!("book-preparing.json"), false, &facts());
        assert_eq!(ten.row, 10);
        assert!(ten.refresh);
        let eleven = plan(fixture!("book-converting.json"), false, &facts());
        assert_eq!(eleven.row, 11);
        assert!(eleven.refresh && eleven.line.contains("several minutes"));
    }

    #[test]
    fn rows_12_and_13_offer_a_retry_only_when_it_can_work() {
        let twelve = plan(fixture!("book-failed-retry.json"), false, &facts());
        assert_eq!(twelve.row, 12);
        assert_eq!(twelve.button, Some(Button::Send("Try again")));
        let thirteen = plan(fixture!("book-failed-final.json"), false, &facts());
        assert_eq!(thirteen.row, 13);
        assert!(thirteen.button.is_none());
        assert!(thirteen.line.contains("Fix it in Folio"));
    }

    #[test]
    fn rows_14_to_16_refuse_in_words_and_offer_nothing() {
        let drm = plan(fixture!("book-unsendable-drm.json"), false, &facts());
        assert_eq!(drm.row, 14);
        assert!(drm.line.contains("copy-protected (DRM)") && drm.button.is_none());
        let external = plan(fixture!("book-unsendable-external.json"), false, &facts());
        assert_eq!(external.row, 15);
        assert!(external.line.contains("note of a book you own elsewhere"));
        let none = plan(fixture!("book-unsendable-no-source.json"), false, &facts());
        assert_eq!(none.row, 16);
        assert!(none.button.is_none() && none.line.contains("no file it can turn"));
    }

    #[test]
    fn row_17_a_removal_in_folio_can_be_kept_when_the_server_says_so() {
        let p = plan(fixture!("book-removing.json"), false, &facts());
        assert_eq!(p.row, 17);
        assert_eq!(p.button, Some(Button::Keep));
        let mut b = book(fixture!("book-removing.json"));
        b.delivery.can_keep = false;
        let p = plan_book(&b, false, &facts(), false, None, 0);
        assert_eq!(p.row, 17);
        assert!(p.button.is_none());
    }

    #[test]
    fn row_18_names_the_room_and_leads_to_the_library() {
        let b = book(fixture!("book-none.json"));
        let size = b.size_bytes.unwrap();
        let f = facts();
        // Free space just below size + reserve.
        let free = size + f.min_free - 1;
        let p = plan_book(&b, false, &f, false, Some(free), 0);
        assert_eq!(p.row, 18);
        assert!(p.line.starts_with("Not enough room: needs 1.5 MB, "), "{}", p.line);
        assert!(p.line.ends_with("free after the reserve."), "{}", p.line);
        assert_eq!(p.link, Some(PlanLink::Library));
        assert!(p.button.is_none());
        // Exactly enough fits; an unknown size or unknown space does too.
        assert_eq!(plan_book(&b, false, &f, false, Some(free + 1), 0).row, 20);
        assert_eq!(plan_book(&b, false, &f, false, None, 0).row, 20);
        let mut unknown = b.clone();
        unknown.size_bytes = None;
        assert_eq!(plan_book(&unknown, false, &f, false, Some(0), 0).row, 20);
    }

    #[test]
    fn rows_19_and_20_send_and_convert() {
        let nineteen = plan(fixture!("book-none-needs-conversion.json"), false, &facts());
        assert_eq!(nineteen.row, 19);
        assert_eq!(nineteen.button, Some(Button::Send("Convert and send")));
        let twenty = plan(fixture!("book-none.json"), false, &facts());
        assert_eq!(twenty.row, 20);
        assert_eq!(twenty.line, "Not on this Kindle.");
        assert_eq!(twenty.button, Some(Button::Send("Send to this Kindle")));
    }

    #[test]
    fn an_unknown_delivery_state_is_none_without_a_button() {
        let body = fixture!("book-none.json").replace("\"state\": \"none\"", "\"state\": \"vaulted\"");
        let p = plan(&body, false, &facts());
        assert_eq!(p.row, 21);
        assert!(p.button.is_none() && !p.refresh);
    }

    #[test]
    fn the_refreshes_run_out_after_nine_and_offer_check_again() {
        let b = book(fixture!("book-queued.json"));
        let eight = plan_book(&b, false, &facts(), false, None, 8);
        assert!(eight.refresh && !eight.still);
        let nine = plan_book(&b, false, &facts(), false, None, 9);
        assert!(!nine.refresh && nine.still);
        let mut m = model_with(vec![]);
        m.on_way = 0;
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}&r=9")), &Screen::Book(Box::new(b.clone())));
        assert!(page.contains("Still working; the book appears on Home when it arrives."));
        assert!(page.contains("Check again"));
        assert!(!page.contains("http-equiv"));
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}&r=3")), &Screen::Book(Box::new(b)));
        assert!(page.contains(&format!("content='20;url=/{TOKEN}/cat?k=book:{ID}&amp;r=4'")), "{page}");
    }

    // ---- rendering ----

    fn all_screens() -> Vec<(&'static str, Screen)> {
        vec![
            ("front", screen(fixture!("front.json"))),
            ("front-minimal", screen(fixture!("front-minimal.json"))),
            ("front-reader", screen(fixture!("front-reader.json"))),
            ("list-foryou", screen(fixture!("list-foryou.json"))),
            ("book-on-device-mine", screen(fixture!("book-on-device-mine.json"))),
            ("book-on-device-theirs", screen(fixture!("book-on-device-theirs.json"))),
            ("book-on-device-shared", screen(fixture!("book-on-device-shared.json"))),
            ("grid", screen(fixture!("grid.json"))),
            ("list-books", screen(fixture!("list-books.json"))),
            ("list-nav", screen(fixture!("list-nav.json"))),
            ("list-device", screen(fixture!("list-device.json"))),
            ("search-results", screen(fixture!("search-results.json"))),
            ("search-fulltext", screen(fixture!("search-fulltext.json"))),
            ("search-empty", screen(fixture!("search-empty.json"))),
            ("text-notes", screen(fixture!("text-notes.json"))),
            ("text-notes-book", screen(fixture!("text-notes-book.json"))),
            ("text-notes-empty", screen(fixture!("text-notes-empty.json"))),
            ("text-notes-choice", screen(fixture!("text-notes-choice.json"))),
            ("book-none", screen(fixture!("book-none.json"))),
            ("book-none-conversion", screen(fixture!("book-none-needs-conversion.json"))),
            ("book-converting", screen(fixture!("book-converting.json"))),
            ("book-preparing", screen(fixture!("book-preparing.json"))),
            ("book-queued", screen(fixture!("book-queued.json"))),
            ("book-queued-paused", screen(fixture!("book-queued-paused.json"))),
            ("book-on-device", screen(fixture!("book-on-device.json"))),
            ("book-on-device-removal-off", screen(fixture!("book-on-device-removal-off.json"))),
            ("book-removing", screen(fixture!("book-removing.json"))),
            ("book-failed-retry", screen(fixture!("book-failed-retry.json"))),
            ("book-failed-final", screen(fixture!("book-failed-final.json"))),
            ("book-unsendable-drm", screen(fixture!("book-unsendable-drm.json"))),
            ("book-unsendable-external", screen(fixture!("book-unsendable-external.json"))),
            ("book-unsendable-no-source", screen(fixture!("book-unsendable-no-source.json"))),
        ]
    }

    fn params_for(screen: &Screen) -> Params {
        let key = &screen.head().key;
        params(&format!("k={key}"))
    }

    fn fixture_model() -> PageModel {
        let mut books: Vec<BookView> = (0..8)
            .map(|n| book_view(&format!("{n:020x}"), &format!("Book {n}")))
            .collect();
        books.push(book_view("f1ca523718476ad790bc", "Nine Rooms of Quiet"));
        model_with(books)
    }

    #[test]
    fn every_fixture_renders_without_panic_into_a_clean_page() {
        let m = fixture_model();
        for (name, screen) in all_screens() {
            let page = render_screen(&m, &facts(), &params_for(&screen), &screen);
            assert!(page.starts_with("<!doctype html>\n<html lang='en'>"), "{name}");
            assert!(page.ends_with("</body>\n</html>\n"), "{name}");
            assert!(!page.contains('"'), "{name}");
            for forbidden in ["<script", "<link", "<iframe", "<base", "@import", "url(", "src='http", "javascript:", "onclick", "target="] {
                assert!(!page.contains(forbidden), "{name}: {forbidden}");
            }
            assert_eq!(page.matches("<style>").count(), 1, "{name}");
            assert!(page.contains("<nav class='bar'>"), "{name}");
        }
    }

    #[test]
    fn the_front_has_the_search_form_sections_and_six_browse_links() {
        let m = fixture_model();
        let front = screen(fixture!("front.json"));
        let page = render_screen(&m, &facts(), &params(""), &front);
        assert!(page.contains(&format!("<form class='sf' method='get' action='/{TOKEN}/cat'>")));
        assert!(page.contains("name='k' value='search'>Search</button>"));
        assert!(page.contains("name='k' value='fulltext'>In text</button>"));
        assert!(page.contains("Next in your series") && page.contains("New in Folio"));
        assert!(page.contains("All new \u{203a}"));
        for label in ["Authors", "Series", "Shelves", "All books", "Notes", "This Kindle"] {
            assert!(page.contains(&format!(">{label}</a>")), "{label}");
        }
        assert!(page.contains("<em>On the way</em>"));
        assert!(page.contains("Nine Rooms of Quiet"));
        let minimal = screen(fixture!("front-minimal.json"));
        let page = render_screen(&m, &facts(), &params(""), &minimal);
        assert!(!page.contains("In text"));
    }

    #[test]
    fn local_truth_overrides_the_server_in_rows() {
        let m = fixture_model();
        let front = screen(fixture!("front.json"));
        // "Nine Rooms of Quiet" is on this Kindle (available) whatever the server says.
        let page = render_screen(&m, &facts(), &params(""), &front);
        assert!(page.contains("<em>On this Kindle</em>"));
        let mut f = facts();
        f.downloading = crate::sync::id_hash("1d0761c5ac75212a2f5e");
        let page = render_screen(&m, &f, &params(""), &front);
        assert!(page.contains("<em>Downloading</em>"));
    }

    #[test]
    fn the_grid_has_27_cells_and_a_grey_one_that_is_not_a_link() {
        let m = fixture_model();
        let page = render_screen(&m, &facts(), &params("k=authors"), &screen(fixture!("grid.json")));
        assert_eq!(page.matches("class='gc").count(), 27);
        assert!(page.contains("<span class='gc off'><b>X</b>"));
        assert_eq!(page.matches("<a class='gc'").count(), page.matches("class='gc").count() - page.matches("class='gc off'").count());
        assert!(page.contains(&format!("href='/{TOKEN}/cat?k=authors:a'")));
        assert!(page.contains("1,204 authors"));
    }

    #[test]
    fn a_list_has_eight_rows_a_pager_and_links_that_remember_the_list() {
        let m = fixture_model();
        let list = screen(fixture!("list-books.json"));
        let page = render_screen(&m, &facts(), &params("k=new&p=2"), &list);
        assert_eq!(page.matches("<a class='lr").count(), 8);
        assert!(page.contains("class='pg'"));
        // The fixture is page 1 of 427 whatever was asked: no Previous link.
        assert!(page.contains("<span>\u{2039} Previous</span>") && page.contains("Next \u{203a}"));
        assert!(page.contains(&format!("href='/{TOKEN}/cat?k=new&amp;p=2'")));
        assert!(page.contains("&amp;b=new&amp;bp=1") || page.contains("&amp;b=new"));
        let first_page = render_screen(&m, &facts(), &params("k=new"), &list);
        assert!(first_page.contains("<span>\u{2039} Previous</span>"));
        // A single page has no pager.
        let device = screen(fixture!("list-device.json"));
        let page = render_screen(&m, &facts(), &params("k=device"), &device);
        assert!(!page.contains("class='pg'"));
        assert!(page.contains("Free space 3.1 GB"));
        assert!(page.contains("2 on the way"));
        assert!(page.contains("<em>Not converted</em>"));
    }

    #[test]
    fn the_device_list_with_a_pager_carries_its_free_space_in_the_header() {
        let m = fixture_model();
        let mut value: serde_json::Value = serde_json::from_str(fixture!("list-device.json")).unwrap();
        value["pages"] = serde_json::json!(2);
        let device = screen(&value.to_string());
        for query in ["k=device", "k=device&n=busy"] {
            let page = render_screen(&m, &facts(), &params(query), &device);
            assert!(page.contains("class='pg'"), "{query}");
            assert!(!page.contains("class='fs'"), "{query}");
            assert!(page.contains("3.1 GB free \u{b7} 1 of 2"), "{query}");
        }
    }

    #[test]
    fn nav_rows_and_the_empty_sentence() {
        let m = fixture_model();
        let page = render_screen(&m, &facts(), &params("k=authors:m"), &screen(fixture!("list-nav.json")));
        assert!(page.contains("class='lr nr'") && page.contains("\u{203a}</u>"));
        assert!(page.contains("Marguerite Oyelaran"));
        let page = render_screen(&m, &facts(), &params("k=search&q=zzyzx"), &screen(fixture!("search-empty.json")));
        assert!(page.contains("class='em'"));
        assert!(!page.contains("class='pg'") && !page.contains("class='lr"));
    }

    #[test]
    fn fulltext_rows_show_the_snippet_with_bold_hits_in_place_of_the_sub_line() {
        let m = fixture_model();
        let page = render_screen(
            &m,
            &facts(),
            &params("k=fulltext&q=lamplighter"),
            &screen(fixture!("search-fulltext.json")),
        );
        assert!(page.contains("class='lr fx'"));
        assert!(page.contains("<b>lamplighter</b>"));
        assert!(page.contains("&amp;q=lamplighter"), "the list is remembered with its term");
        assert!(page.contains("b=fulltext"));
    }

    #[test]
    fn notes_have_four_items_with_a_quote_a_note_and_a_place() {
        let m = fixture_model();
        let page = render_screen(&m, &facts(), &params("k=notes"), &screen(fixture!("text-notes.json")));
        assert_eq!(page.matches("class='nt").count(), 4);
        // Where an item leads to a book, the whole item is the one link.
        assert_eq!(page.matches("<a class='nt").count(), 3);
        assert!(!page.contains("<a class='src'"));
        assert!(page.contains("class='q'") && page.contains("class='src'"));
        assert!(page.contains("loc. 1203 \u{b7} "));
        assert!(page.contains(" Dec 2026") || page.contains(" Jan 2027"), "{page}");
        let page = render_screen(&m, &facts(), &params(&format!("k=notes:{ID}")), &screen(fixture!("text-notes-book.json")));
        assert!(!page.contains("class='src'"));
        assert!(page.contains("class='n'"));
        assert!(page.contains("nt hn ns"), "a highlight with a note has the shorter quote");
        // A typed note alone gets the room a quote would have had.
        assert_eq!(page.matches("class='nt na ns'").count(), 1);
        assert!(CSS.contains(".nt.na .n{-webkit-line-clamp:4}") && CSS.contains(".nt.na.ns .n{-webkit-line-clamp:5}"));
        let page = render_screen(&m, &facts(), &params("k=notes"), &screen(fixture!("text-notes-empty.json")));
        assert!(page.contains("class='em'"));
    }

    #[test]
    fn a_note_names_who_made_it_first_on_its_last_line_and_is_the_old_page_without_a_name() {
        let m = fixture_model();
        let Screen::Text(text) = screen(fixture!("text-notes.json")) else { panic!() };
        let named = render_screen(&m, &facts(), &params("k=notes"), &Screen::Text(text.clone()));
        assert!(named.contains("<span class='wh'><b>Nicola</b> \u{b7} loc. 1203 \u{b7} "), "{named}");
        assert!(named.contains("<span class='wh'><b>Serena</b> \u{b7} loc. 1877\u{2013}1879 \u{b7} "));
        // Nobody's item has its place alone, as before.
        assert!(named.contains("<span class='wh'>loc. 88</span>"));
        assert_eq!(named.matches("class='wh'><b>").count(), 3);

        // A name is enough for the line; nothing at all leaves none.
        let mut bare = text.clone();
        bare.items[0].place = None;
        bare.items[0].when = None;
        bare.items[3].place = None;
        let page = render_screen(&m, &facts(), &params("k=notes"), &Screen::Text(bare));
        assert!(page.contains("<span class='wh'><b>Nicola</b></span>"));
        assert_eq!(page.matches("class='wh'").count(), 3);

        // From a server that names nobody the lines are place and date only.
        let mut old = text;
        old.items.iter_mut().for_each(|item| item.who = None);
        let page = render_screen(&m, &facts(), &params("k=notes"), &Screen::Text(old));
        assert!(!page.contains("class='wh'><b>") && page.contains("<span class='wh'>loc. 1203 \u{b7} "));
        assert!(CSS.contains(".nt .wh b{color:#000}"));
    }

    #[test]
    fn the_choice_of_whose_notes_is_a_tab_each_and_holds_through_the_pages_and_a_book_and_back() {
        let m = people_model();
        let notes = screen(fixture!("text-notes-choice.json"));
        // Opened without a choice: the server started with Nicola's.
        let page = render_screen(&m, &facts(), &params("k=notes"), &notes);
        let tabs = format!(
            "<div class='lt'>\
             <a href='/{TOKEN}/cat?k=notes:all'><span>Everybody</span><u>312</u></a>\
             <a class='on' href='/{TOKEN}/cat?k=notes:1'><span>Nicola</span><u>214</u></a>\
             <a href='/{TOKEN}/cat?k=notes:2'><span>Serena</span><u>96</u></a></div>\n<a class='nt'"
        );
        assert!(page.contains(&tabs), "{page}");
        assert!(page.contains(&format!("<a href='/{TOKEN}/cat?k=notes:1&amp;p=2'>Next \u{203a}</a>")), "{page}");

        // From its second page into a book, and back to that page of it.
        let Screen::Text(mut second) = notes.clone() else { panic!() };
        second.page = 2;
        let page = render_screen(&m, &facts(), &params("k=notes:1&p=2"), &Screen::Text(second));
        let into = format!("cat?k=book:{ID}&amp;b=notes:1&amp;bp=2'");
        assert!(page.contains(&into), "{page}");
        assert!(page.contains(&format!("<a href='/{TOKEN}/cat?k=notes:1'>\u{2039} Previous</a>")), "{page}");
        let open = screen(fixture!("book-on-device.json"));
        let book = render_screen(&m, &facts(), &params(&format!("k=book:{ID}&b=notes:1&bp=2")), &open);
        assert!(book.contains(&format!("class='up' href='/{TOKEN}/cat?k=notes:1&amp;p=2'")), "{book}");
        // The header's handle brings the same notes back.
        let page = render_screen(&in_frame(&m, Frame::Bar), &facts(), &params("k=notes:2&p=3"), &notes);
        assert_eq!(handle_screen(&page), params("k=notes:2&p=3"));

        // An older server offers nothing, and neither does a Kindle without
        // readers: the page is the one without the tabs.
        let old = render_screen(&m, &facts(), &params("k=notes"), &screen(fixture!("text-notes.json")));
        assert!(!old.contains("<div class='lt"));
        assert!(!render_screen(&fixture_model(), &facts(), &params("k=notes"), &notes).contains("<div class='lt"));
    }

    #[test]
    fn six_readers_with_notes_have_narrower_tabs_with_their_first_names() {
        let mut m = people_model();
        let names = ["Nicola Bianchi", "Serena Bianchi", "Elmer Quayle", "Egon Quayle", "Ada", "Ada Moss"];
        let readers: Vec<Reader> = (1..).zip(names).map(|(id, name)| reader(&format!("{id}"), name)).collect();
        m.people = Some(People { readers, active: 0 });
        let Screen::Text(mut text) = screen(fixture!("text-notes-choice.json")) else { panic!() };
        let everybody = text.choice[0].clone();
        text.choice = std::iter::once(everybody.clone())
            .chain((1..).zip(names).map(|(id, name)| api::Choice {
                k: format!("notes:{id}"),
                label: name.into(),
                ..everybody.clone()
            }))
            .collect();
        let page = render_screen(&m, &facts(), &params("k=notes"), &Screen::Text(text));
        let tabs = page.split("<div class='lt many'>").nth(1).unwrap().split("</div>").next().unwrap();
        let labels: Vec<&str> = tabs
            .split("<span>")
            .skip(1)
            .map(|rest| rest.split("</span>").next().unwrap())
            .collect();
        // Two who would read the same keep their whole names.
        assert_eq!(labels, ["Everybody", "Nicola", "Serena", "Elmer", "Egon", "Ada", "Ada Moss"]);
    }

    #[test]
    fn the_book_page_draws_the_cover_only_when_it_is_in_ram() {
        let m = fixture_model();
        let b = screen(fixture!("book-on-device.json"));
        let p = params(&format!("k=book:{ID}"));
        let typeset = render_screen(&m, &facts(), &p, &b);
        assert!(!typeset.contains("/ccover/"));
        assert!(typeset.contains("class='tc v"));
        let mut f = facts();
        f.cover_ready = true;
        let page = render_screen(&m, &f, &p, &b);
        assert!(page.contains(&format!("<img src='/{TOKEN}/ccover/{ID}.jpg'")));
        // A book with no cover is typeset even when a cover is "ready".
        let none = screen(fixture!("book-failed-retry.json"));
        let page = render_screen(&m, &f, &params_for(&none), &none);
        assert!(!page.contains("/ccover/"));
    }

    #[test]
    fn the_book_buttons_are_post_forms_to_our_own_routes_carrying_the_list() {
        let m = fixture_model();
        let send = screen(fixture!("book-none.json"));
        let p = params(&format!("k={}&b=search&bp=2&q=varga", send.head().key));
        let page = render_screen(&m, &facts(), &p, &send);
        let Screen::Book(b) = &send else { panic!() };
        assert!(page.contains(&format!("<form method='post' action='/{TOKEN}/send'>")));
        assert!(page.contains(&format!("name='id' value='{}'", b.id)));
        assert!(page.contains("name='b' value='search'") && page.contains("name='bp' value='2'") && page.contains("name='q' value='varga'"));
        assert!(page.contains("Send to this Kindle"));
        assert!(page.contains(&format!("href='/{TOKEN}/cat?k=search&amp;q=varga'")) || page.contains("k=search&amp;p=2&amp;q=varga"));
        let keep = screen(fixture!("book-removing.json"));
        let mut here = fixture_model();
        let Screen::Book(kb) = &keep else { panic!() };
        here.books.push(book_view(&kb.id, "Here"));
        let page = render_screen(&here, &facts(), &params_for(&keep), &keep);
        assert!(page.contains(&format!("action='/{TOKEN}/keep'")) && page.contains("Keep it"));
        let open = screen(fixture!("book-on-device.json"));
        let Screen::Book(ob) = &open else { panic!() };
        here.books.push(book_view(&ob.id, "Open"));
        let page = render_screen(&here, &facts(), &params_for(&open), &open);
        assert!(page.contains(&format!("action='/{TOKEN}/open'")));
        assert!(page.contains("Remove from this Kindle"));
        assert!(page.contains("c=rm"));
        // A gated page offers no Open.
        here.gate = Some(Gate::NoLipc);
        let page = render_screen(&here, &facts(), &params_for(&open), &open);
        assert!(!page.contains("/open'"));
    }

    #[test]
    fn the_remove_confirmation_appears_only_for_row_3() {
        let mut here = fixture_model();
        let open = screen(fixture!("book-on-device.json"));
        let Screen::Book(ob) = &open else { panic!() };
        here.books.push(book_view(&ob.id, "Open"));
        let p = params(&format!("k=book:{ID}&c=rm"));
        let page = render_screen(&here, &facts(), &p, &open);
        assert!(page.contains("Remove \u{201c}A Lantern for the Drowned\u{201d} from this Kindle?"));
        assert!(page.contains("Your place and highlights are saved to Folio first."));
        assert!(page.contains(&format!("action='/{TOKEN}/remove'")));
        assert!(page.contains("Keep it here"));
        // With REMOVALS=0 the book page is drawn with the band, and nothing posts to /remove.
        let mut off = facts();
        off.removals = false;
        let page = render_screen(&here, &off, &p, &open);
        assert!(!page.contains("action='/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/remove'"));
        assert!(page.contains("Removing books is switched off on this Kindle."));
        assert!(page.contains("class='band'"));
        // Not here: the confirmation does not apply either.
        let page = render_screen(&fixture_model(), &facts(), &p, &open);
        assert!(!page.contains("Keep it here"));
    }

    #[test]
    fn every_notice_draws_its_band_and_a_band_has_one_link_out() {
        let m = fixture_model();
        let front = screen(fixture!("front.json"));
        for notice in CatNotice::ALL {
            let p = params(&format!("n={}", notice.code()));
            let page = render_screen(&m, &facts(), &p, &front);
            match notice.band() {
                Some((lead, _, action)) => {
                    assert!(page.contains("class='band'"), "{notice:?}");
                    assert!(page.contains(&escape_html(lead)), "{notice:?}");
                    assert!(page.contains(&format!("<i>{action}</i>")), "{notice:?}");
                    assert_eq!(page.matches("class='band'").count(), 1);
                }
                None => assert!(!page.contains("class='band'")),
            }
        }
        // The wait band refreshes the page by itself.
        let page = render_screen(&m, &facts(), &params("n=wait"), &front);
        assert!(page.contains("http-equiv='refresh' content='2;url="));
        let page = render_screen(&m, &facts(), &params("n=busy"), &front);
        assert!(!page.contains("http-equiv"));
    }

    #[test]
    fn the_waiting_page_refreshes_into_the_next_round() {
        let m = fixture_model();
        let page = render_waiting(&m, &params("k=new&w=1"));
        assert!(page.contains("Asking Folio\u{2026}"));
        assert!(page.contains(&format!("content='2;url=/{TOKEN}/cat?k=new&amp;w=2'")), "{page}");
        let first = render_waiting(&m, &params("k=new"));
        assert!(first.contains("w=1'"));
        assert!(page.contains("<nav class='bar'>"));
    }

    #[test]
    fn every_problem_page_says_its_words_and_keeps_the_bar() {
        let m = fixture_model();
        for problem in [
            Problem::Offline, Problem::Busy, Problem::Unauthorized, Problem::CatalogOff,
            Problem::NotesOff, Problem::NotFound, Problem::NoCatalog, Problem::Newer,
            Problem::Unreadable,
        ] {
            let page = render_problem(&m, &params("k=new"), problem);
            let (heading, sentence, button) = problem_words(problem);
            assert!(page.contains(&escape_html(heading)), "{problem:?}");
            if !sentence.is_empty() {
                assert!(page.contains(&escape_html(sentence)), "{problem:?}");
            }
            assert_eq!(page.matches("class='cta'").count(), usize::from(button.is_some()), "{problem:?}");
            assert!(page.contains("<nav class='bar'>") && page.contains(">Home</a>"));
            assert!(!page.contains("http-equiv"));
        }
        let page = render_problem(&m, &params("k=new"), Problem::Offline);
        assert!(page.contains(&format!("href='/{TOKEN}/cat?k=new'")));
        let page = render_problem(&m, &params("k=notes"), Problem::NotesOff);
        assert!(page.contains(&format!("href='/{TOKEN}/cat'><span class='cta'>Catalog")));
    }

    #[test]
    fn hostile_text_never_reaches_the_page_as_markup() {
        let evil = "<script>alert(1)</script><b onclick='x'>\"&";
        let m = fixture_model();
        let mut b = book(fixture!("book-none.json"));
        b.head.title = evil.into();
        b.by = evil.into();
        b.blurb = evil.into();
        b.head.meta = Some(evil.into());
        b.links[0].label = evil.into();
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}&q=%3Cscript%3E")), &Screen::Book(Box::new(b)));
        assert!(!page.contains("<script"), "{page}");
        assert!(!page.contains("onclick='x'"));
        assert!(!page.contains('"'));
        assert!(page.contains("&lt;script&gt;"));
        let Screen::List(mut list) = screen(fixture!("search-fulltext.json")) else { panic!() };
        list.head.title = evil.into();
        if let Row::Book(row) = &mut list.rows[0] {
            row.title = evil.into();
            row.snippet = Some(vec![(evil.into(), true), (evil.into(), false)]);
        }
        let page = render_screen(&m, &facts(), &params(&format!("k=fulltext&q={}", api::encode_query(evil))), &Screen::List(list));
        assert!(!page.contains("<script") && !page.contains("<b onclick") && !page.contains('"'));
        let Screen::Text(mut text) = screen(fixture!("text-notes.json")) else { panic!() };
        text.items[0].quote = Some(evil.into());
        text.items[0].note = Some(evil.into());
        text.items[0].source = Some(evil.into());
        text.items[0].who = Some(evil.into());
        text.choice = vec![api::Choice { k: "notes:all".into(), label: evil.into(), count: 1, on: true }];
        let page = render_screen(&people_model(), &facts(), &params("k=notes"), &Screen::Text(text));
        assert!(page.contains("<div class='lt'>"));
        assert!(!page.contains("<script") && !page.contains('"'));
        let page = render_problem(&m, &params(&format!("q={}", api::encode_query(evil))), Problem::Busy);
        assert!(!page.contains("<script"));
    }

    #[test]
    fn forms_and_links_are_only_our_own() {
        let mut here = fixture_model();
        here.links = vec![];
        let open = screen(fixture!("book-on-device.json"));
        let Screen::Book(ob) = &open else { panic!() };
        here.books.push(book_view(&ob.id, "Open"));
        let mut pages: Vec<String> = all_screens()
            .iter()
            .map(|(_, s)| render_screen(&here, &facts(), &params_for(s), s))
            .collect();
        pages.push(render_screen(&here, &facts(), &params(&format!("k=book:{ID}&c=rm")), &open));
        pages.push(render_waiting(&here, &params("")));
        pages.push(render_problem(&here, &params(""), Problem::Offline));
        for page in &pages {
            for form in page.split("<form ").skip(1) {
                let head = form.split('>').next().unwrap();
                let post = head.contains("method='post'");
                let get = head.contains("method='get'");
                assert!(post ^ get, "{head}");
                if post {
                    assert!(
                        ["open", "send", "remove", "keep"]
                            .iter()
                            .any(|route| head.contains(&format!("action='/{TOKEN}/{route}'"))),
                        "{head}"
                    );
                } else {
                    assert!(head.contains(&format!("action='/{TOKEN}/cat'")), "{head}");
                }
            }
            for anchor in page.split("<a ").skip(1) {
                let head = anchor.split('>').next().unwrap();
                let href = head.split("href='").nth(1).unwrap().split('\'').next().unwrap();
                assert!(
                    href.starts_with(&format!("/{TOKEN}/cat"))
                        || href.starts_with(&format!("/{TOKEN}/home")),
                    "{href}"
                );
            }
            assert!(!page.contains("target="));
        }
    }

    #[test]
    fn heights_fit_the_680_px_below_the_bar_with_and_without_a_band() {
        // The sums of the fixed heights in catalog.css, per template, plus the
        // 16 px body padding (no band) or the 48 px band (which has no padding).
        let list = 44 + 4 + 8 * 66 + 4 + 48;
        let front = 44 + 4 + 64 + 3 * 28 + 6 * 3 + 5 * 56 + 2 * 56;
        let grid = 44 + 4 + 5 * 96;
        let book = 44 + 4 + 168 + 8 + 64 + 70 + 8 + 132 + 8 + 56 + 44;
        let text = 44 + 4 + 4 * 128 + 4 + 48;
        // The tabs of a notes page take 44; under a band its items give
        // 6 px each and a line of the quote.
        let notes = |item: i32| 44 + 4 + 44 + 4 * item + 4 + 48;
        assert!(16 + notes(128) <= 680 && 48 + notes(122) <= 680);
        for (name, item) in [
            ("a quote", 2 + 18 + 1 + 3 * 21 + 18 + 1),
            ("a quote with a note", 2 + 18 + 1 + 2 * 21 + 2 + 2 * 19 + 18 + 1),
            ("a note alone", 2 + 18 + 2 + 4 * 19 + 18 + 1),
            ("the same without a source", 2 + 2 + 5 * 19 + 18 + 1),
        ] {
            assert!(item <= 122, "{name}: {item}");
        }
        for rule in [
            ".ct.b .lt~.nt{height:122px;padding-top:2px}",
            ".ct.b .lt~.nt .q{-webkit-line-clamp:3}",
            ".ct.b .lt~.nt.hn .q{-webkit-line-clamp:2}",
        ] {
            assert!(CSS.contains(rule), "{rule}");
        }
        // "This Kindle" with a pager: the free space is in the header, so
        // nothing below the pager (a `.fs` line would add 2 + 20 and break
        // the 680 with the band).
        let device_pager = 44 + 4 + 8 * 66 + 4 + 48;
        let device_plain = 44 + 4 + 8 * 66 + 2 + 20;
        let confirm = 56 + 40 + 60 + 24 + 70;
        let problem = 72 + 40 + 14 + 100 + 28 + 56;
        for (name, height) in [
            ("list", list),
            ("front", front),
            ("grid", grid),
            ("book", book),
            ("text", text),
            ("device with pager", device_pager),
            ("device without pager", device_plain),
            ("confirm", confirm),
            ("problem", problem),
        ] {
            assert!(16 + height <= 680, "{name} {height} without a band");
            assert!(48 + height <= 680, "{name} {height} with a band");
        }
    }

    #[test]
    fn the_stylesheet_is_generic_families_and_plain_greys() {
        for (name, css) in [
            ("catalog.css", CSS),
            ("catalog_bar.css", home_page::CATALOG_BAR_CSS),
            ("full_catalog.css", FULL_CATALOG_CSS),
        ] {
            assert!(!css.contains('"'), "{name}");
            assert!(!css.contains("url(") && !css.contains("@import") && !css.contains("@font-face"), "{name}");
            assert!(!css.contains("animation") && !css.contains("transition") && !css.contains("opacity"), "{name}");
            for rule in css.split(['{', '}']) {
                for decl in rule.split(';') {
                    let decl = decl.trim();
                    if let Some(value) = decl.strip_prefix("font:") {
                        let family = value.split_whitespace().last().unwrap();
                        assert!(family == "sans-serif" || family == "serif" || family == "inherit", "{name}: {decl}");
                    }
                    assert!(!decl.starts_with("font-family"), "{name}: {decl}");
                }
            }
            let mut rest = css;
            while let Some(at) = rest.find('#') {
                let hex: String = rest[at + 1..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
                assert!(["000", "fff", "555", "888", "ddd"].contains(&hex.as_str()), "{name}: colour #{hex}");
                rest = &rest[at + 1..];
            }
            assert!(!css.contains("rgb") && !css.contains("gray") && !css.contains("grey"), "{name}");
        }
        // Greys lighter than #777 are for rules, never for text.
        for rule in CSS.split('}') {
            if rule.contains("color:#888") {
                panic!("text colour #888 in {rule}");
            }
        }
    }

    #[test]
    fn the_catalog_bar_is_home_library_device_catalog_more() {
        let m = fixture_model();
        let bar = home_page::catalog_bar(&m);
        let cells: Vec<&str> = bar.matches("class='c ").collect();
        assert_eq!(cells.len(), 5, "{bar}");
        let order: Vec<usize> = ["tab' href='/", ">Library<", "c dv", "c ca on", "c mo"]
            .iter()
            .map(|needle| bar.find(needle).unwrap_or(usize::MAX))
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?} in {bar}");
        assert!(bar.contains("<b>2 on the way</b>"));
        assert!(!bar.contains("class='c ow'") && !bar.contains("c sy"));
    }

    /// Writes every rendered screen to `$CATALOG_PAGES_DIR`, for looking at
    /// the layout (a CI step may upload the directory): the pages of the
    /// stock window at 636 x 740, those in full screen, `full-*.html`, at
    /// 636 x 848.
    #[test]
    fn write_every_screen_for_the_screenshots() {
        let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut m = fixture_model();
        let open = screen(fixture!("book-on-device.json"));
        let Screen::Book(ob) = &open else { panic!() };
        m.books.push(book_view(&ob.id, "Open"));
        let mut f = facts();
        f.cover_ready = true;
        for (name, screen) in all_screens() {
            let page = render_screen(&m, &f, &params_for(&screen), &screen);
            std::fs::write(dir.join(format!("{name}.html")), page).unwrap();
        }
        let banded = render_screen(&m, &f, &params("n=wait"), &screen(fixture!("front.json")));
        std::fs::write(dir.join("front-band.html"), banded).unwrap();
        let banded = render_screen(&m, &f, &params("k=new&n=busy"), &screen(fixture!("list-books.json")));
        std::fs::write(dir.join("list-band.html"), banded).unwrap();
        let banded = render_screen(&m, &f, &params("k=notes&n=busy"), &screen(fixture!("text-notes.json")));
        std::fs::write(dir.join("text-band.html"), banded).unwrap();
        let banded = render_screen(&m, &f, &params(&format!("k=book:{ID}&n=rmlater")), &open);
        std::fs::write(dir.join("book-band.html"), banded).unwrap();
        let confirm = render_screen(&m, &f, &params(&format!("k=book:{ID}&c=rm")), &open);
        std::fs::write(dir.join("confirm.html"), confirm).unwrap();
        std::fs::write(dir.join("waiting.html"), render_waiting(&m, &params("k=new&w=1"))).unwrap();
        for (name, problem) in [
            ("problem-offline", Problem::Offline),
            ("problem-catalog-off", Problem::CatalogOff),
            ("problem-unreadable", Problem::Unreadable),
        ] {
            std::fs::write(dir.join(format!("{name}.html")), render_problem(&m, &params(""), problem)).unwrap();
        }
        // The states the first dump missed: rows 1, 4, 5, 7 and 18, the
        // refreshes used up, a band on the waiting page, the gates, and the
        // Home, Library and More bars with the catalog on.
        let put = |name: &str, page: String| {
            std::fs::write(dir.join(format!("{name}.html")), page).unwrap();
        };
        let removing = screen(fixture!("book-removing.json"));
        let Screen::Book(rb) = &removing else { panic!() };
        let mut here = fixture_model();
        here.books.push(book_view(&rb.id, "Beneath the Lichen Gate"));
        let mut in_use = f.clone();
        in_use.book_in_use = true;
        put("book-row-1-removing-in-use", render_screen(&here, &in_use, &params_for(&removing), &removing));
        put("book-row-2-removing", render_screen(&here, &f, &params_for(&removing), &removing));
        let mut no_removals = f.clone();
        no_removals.removals = false;
        put("book-row-4-removals-off", render_screen(&m, &no_removals, &params(&format!("k=book:{ID}")), &open));
        let not_heard = screen(fixture!("book-on-device-removal-off.json"));
        let Screen::Book(nb) = &not_heard else { panic!() };
        let mut heard = fixture_model();
        heard.books.push(book_view(&nb.id, "Not heard"));
        put("book-row-5-not-heard", render_screen(&heard, &f, &params_for(&not_heard), &not_heard));
        let queued = screen(fixture!("book-queued.json"));
        let Screen::Book(qb) = &queued else { panic!() };
        let mut loading = f.clone();
        loading.downloading = crate::sync::id_hash(&qb.id);
        put("book-row-7-downloading", render_screen(&fixture_model(), &loading, &params_for(&queued), &queued));
        let none = screen(fixture!("book-none.json"));
        let mut tight = fixture_model();
        // Free space below min_free + size: row 18, not enough room.
        let Screen::Book(none_book) = &none else { panic!() };
        let size = none_book.size_bytes.unwrap();
        tight.free_bytes = Some(f.min_free + size - 1);
        let no_room = render_screen(&tight, &f, &params_for(&none), &none);
        assert!(!no_room.contains("method='post'"), "row 18 has no Send form");
        assert!(no_room.contains("/home?v=lib'>See what is on this Kindle</a>"), "{no_room}");
        // With readers the link leads to everybody's books: the active
        // reader's own tab may be empty on a full Kindle.
        let mut shared = tight.clone();
        shared.people = Some(nicola_and_serena());
        let everyone = render_screen(&shared, &f, &params_for(&none), &none);
        assert!(
            everyone.contains("/home?v=lib&amp;t=all'>See what is on this Kindle</a>"),
            "{everyone}"
        );
        put("book-row-18-no-room", no_room);
        let mut paged: serde_json::Value = serde_json::from_str(fixture!("list-device.json")).unwrap();
        paged["pages"] = serde_json::json!(2);
        let paged = screen(&paged.to_string());
        put("list-device-pager-band", render_screen(&m, &f, &params("k=device&n=busy"), &paged));
        put("book-still", render_screen(&fixture_model(), &f, &params(&format!("k=book:{}&r=9", qb.id)), &queued));
        put("waiting-band", render_waiting(&fixture_model(), &params(&format!("k=book:{}&n=cap", qb.id))));
        let mut frozen = fixture_model();
        frozen.gate = Some(crate::home_page::Gate::Frozen);
        put("book-gate-frozen", render_screen(&frozen, &f, &params_for(&queued), &queued));
        let mut nolipc = here.clone();
        nolipc.gate = Some(crate::home_page::Gate::NoLipc);
        put("book-gate-nolipc", render_screen(&nolipc, &f, &params_for(&removing), &removing));
        let mut busy = fixture_model();
        busy.storage_ok = false;
        put("book-storage-busy", render_screen(&busy, &f, &params_for(&none), &none));
        put("search-back", render_screen(&m, &f, &params("k=search&q=varga"), &screen(fixture!("search-results.json"))));
        // The bars of Home, Library and More with the catalog on, with the
        // longest statuses: the narrowest cells.
        for (name, books, view, page) in [
            ("bar-home-9", 9usize, View::Home, 1usize),
            ("bar-home-numerals", 40, View::Home, 1),
            ("bar-library-arrows", 50, View::Library, 2),
            ("bar-more-50", 50, View::More, 1),
        ] {
            for (state, outcome, errors) in [("ok", PassOutcome::Ok, 0), ("errors", PassOutcome::Errors, 12), ("failed", PassOutcome::Failed, 0)] {
                let mut bar = model_with((0..books).map(|n| book_view(&format!("{n:020x}"), &format!("Book {n}"))).collect());
                bar.view = view;
                bar.page = page;
                bar.sync.outcome = outcome;
                bar.sync.errors = errors;
                put(&format!("{name}-{state}"), home_page::render(&bar));
            }
        }
        // In full screen: every screen, then the fullest ones with and
        // without a band, and one with the Kindle's status bar asked for.
        let full = in_frame(&m, Frame::Full);
        for (name, screen) in all_screens() {
            put(&format!("full-{name}"), render_screen(&full, &f, &params_for(&screen), &screen));
        }
        let mut long = book(fixture!("book-on-device.json"));
        long.blurb = long_blurb();
        let long = Screen::Book(Box::new(long));
        let long_key = format!("k=book:{ID}");
        for (name, query, screen) in [
            ("front-six-rows", "", six_front_rows()),
            ("list-nine-rows", "k=new", nine_rows()),
            ("text", "k=notes", screen(fixture!("text-notes.json"))),
            ("search-fulltext-nine-rows", "k=fulltext&q=lamplighter", nine_snippets()),
            ("book-long-description", long_key.as_str(), long),
        ] {
            let joiner = if query.is_empty() { "" } else { "&" };
            let banded = params(&format!("{query}{joiner}n=busy"));
            put(&format!("full-{name}"), render_screen(&full, &f, &params(query), &screen));
            put(&format!("full-{name}-band"), render_screen(&full, &f, &banded, &screen));
        }
        put("full-confirm", render_screen(&full, &f, &params(&format!("k=book:{ID}&c=rm")), &open));
        put("full-waiting", render_waiting(&full, &params("k=new&w=1")));
        put("full-problem-offline", render_problem(&full, &params(""), Problem::Offline));
        let bar = in_frame(&m, Frame::Bar);
        put("full-front-status-bar", render_screen(&bar, &f, &params(""), &six_front_rows()));
        // A notes page with its tabs, in both windows, with and without a band.
        let notes = screen(fixture!("text-notes-choice.json"));
        for (name, frame) in [("notes-tabs", Frame::Stock), ("full-notes-tabs", Frame::Full)] {
            let shared = in_frame(&people_model(), frame);
            put(name, render_screen(&shared, &f, &params("k=notes"), &notes));
            put(&format!("{name}-band"), render_screen(&shared, &f, &params("k=notes&n=busy"), &notes));
        }
    }

    // ---- the review fixes ----

    fn queued_id() -> String {
        book(fixture!("book-queued.json")).id
    }

    #[test]
    fn a_book_page_drawn_after_waiting_does_not_carry_the_waiting_rounds() {
        let id = queued_id();
        let m = model_with(vec![]);
        let queued = screen(fixture!("book-queued.json"));
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{id}&w=3&r=2")), &queued);
        assert!(
            page.contains(&format!("content='20;url=/{TOKEN}/cat?k=book:{id}&amp;r=3'")),
            "{page}"
        );
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{id}&w=3&r=9")), &queued);
        assert!(page.contains(&format!("<a href='/{TOKEN}/cat?k=book:{id}'>Check again</a>")), "{page}");
    }

    #[test]
    fn a_notice_survives_the_waiting_rounds_and_is_drawn_at_the_end() {
        let id = queued_id();
        let m = model_with(vec![]);
        // Round one: the band is already there, and so is the notice in the next URL.
        let first = render_waiting(&m, &params(&format!("k=book:{id}&n=cap")));
        assert!(first.contains(&format!("content='2;url=/{TOKEN}/cat?k=book:{id}&amp;w=1&amp;n=cap'")), "{first}");
        assert!(first.contains("Too many books sent from this Kindle today."));
        let second = render_waiting(&m, &params(&format!("k=book:{id}&w=1&n=cap")));
        assert!(second.contains("&amp;w=2&amp;n=cap'"), "{second}");
        // The answer arrives: the band is drawn on the book page, which does
        // not carry it into its own 20 s refresh.
        let queued = screen(fixture!("book-queued.json"));
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{id}&w=2&n=cap")), &queued);
        assert!(page.contains("class='band'") && page.contains("Too many books sent"));
        assert!(page.contains(&format!("content='20;url=/{TOKEN}/cat?k=book:{id}&amp;r=1'")), "{page}");
        // The empty search: the front, a word, and the notice through the rounds.
        let front = render_waiting(&m, &params("n=empty"));
        assert!(front.contains(&format!("content='2;url=/{TOKEN}/cat?w=1&amp;n=empty'")), "{front}");
        assert!(front.contains("Type a word or two first."));
        // No notice, nothing added.
        let plain = render_waiting(&m, &params("k=new"));
        assert!(plain.contains("url=/") && !plain.contains("n="));
        // When the rounds run out, the problem page still says what happened.
        let busy = render_problem(&m, &params(&format!("k=book:{id}&w=4&n=refused")), Problem::Busy);
        assert!(busy.contains("Folio refused that request."));
    }

    #[test]
    fn every_catalog_band_fits_on_one_line_with_its_action() {
        for notice in CatNotice::ALL {
            if let Some((lead, rest, action)) = notice.band() {
                let text = lead.chars().count() + 1 + rest.chars().count();
                assert!(text <= 64, "{}: {text} characters", notice.code());
                assert!(action.chars().count() <= 11, "{}", notice.code());
            }
        }
        let (lead, rest, _) = CatNotice::RmLater.band().unwrap();
        assert_eq!(format!("{lead} {rest}"), "This Kindle cannot remove books yet. Try after the next sync.");
        // And if the sentence is ever too long, the action is still reachable.
        assert!(CSS.contains("body.ct .band span{flex:1 1 0;min-width:0;"));
    }

    #[test]
    fn a_gate_or_busy_storage_is_said_on_the_catalog_pages_too() {
        let id = queued_id();
        let queued = screen(fixture!("book-queued.json"));
        let p = params(&format!("k=book:{id}"));
        // Frozen: the band, and no promise that a pass will bring the book.
        let mut m = model_with(vec![]);
        m.gate = Some(Gate::Frozen);
        let page = render_screen(&m, &facts(), &p, &queued);
        assert!(page.contains("class='band gate'") && page.contains("Browse only."), "{page}");
        assert!(!page.contains("Ready in Folio") && !page.contains("http-equiv"));
        assert!(page.contains("This Kindle is not syncing, so nothing is sent to it now."));
        let none = screen(fixture!("book-none.json"));
        let page = render_screen(&m, &facts(), &params_for(&none), &none);
        assert!(!page.contains("/send'"), "no Send button while sync is refused");
        // A gate without an action is a paragraph, never a link.
        assert!(page.contains("<p class='band gate'>"));
        // No LIPC: the book is here, but cannot be opened from the page.
        let open = screen(fixture!("book-on-device.json"));
        let mut m = model_with(vec![book_view(ID, "A Lantern for the Drowned")]);
        m.gate = Some(Gate::NoLipc);
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}")), &open);
        assert!(!page.contains("/open'") && page.contains("It cannot be opened from here right now."), "{page}");
        m.gate = None;
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}")), &open);
        assert!(page.contains("/open'") && !page.contains("cannot be opened"));
        // Storage unreadable: say so, and do not offer to send what may be here.
        let mut m = model_with(vec![]);
        m.storage_ok = false;
        let page = render_screen(&m, &facts(), &params_for(&none), &none);
        assert!(page.contains("Storage is busy.") && page.contains("Unplug USB, then tap Refresh."), "{page}");
        assert!(!page.contains("/send'"));
        assert!(page.contains("storage is busy"));
        // A notice wins over the gate, as on Home.
        let mut m = model_with(vec![]);
        m.gate = Some(Gate::Frozen);
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{id}&n=busy")), &queued);
        assert!(page.contains("Folio is busy.") && !page.contains("Browse only."));
        // Paused: the paused row, as before, from the gate too.
        let mut m = model_with(vec![]);
        m.gate = Some(Gate::Paused);
        let page = render_screen(&m, &facts(), &p, &queued);
        assert!(page.contains("Sync is paused on this Kindle."), "{page}");
    }

    #[test]
    fn a_book_without_a_pass_row_is_left_alone_by_the_gate() {
        let mut m = model_with(vec![]);
        m.gate = Some(Gate::Frozen);
        for (fixture_body, row) in [
            (fixture!("book-preparing.json"), 10),
            (fixture!("book-converting.json"), 11),
            (fixture!("book-unsendable-drm.json"), 14),
        ] {
            let b = book(fixture_body);
            assert_eq!(book_plan(&m, &facts(), &b, &params("")).row, row);
        }
        for fixture_body in [
            fixture!("book-queued.json"),
            fixture!("book-none.json"),
            fixture!("book-none-needs-conversion.json"),
            fixture!("book-failed-retry.json"),
        ] {
            let b = book(fixture_body);
            let p = book_plan(&m, &facts(), &b, &params(""));
            assert_eq!((p.row, p.button), (22, None));
        }
    }

    #[test]
    fn a_long_note_alone_and_a_highlight_with_a_note_share_the_room() {
        let m = fixture_model();
        let page = render_screen(&m, &facts(), &params(&format!("k=notes:{ID}")), &screen(fixture!("text-notes-book.json")));
        assert_eq!(page.matches("class='nt hn ns'").count(), 1);
        assert_eq!(page.matches("class='nt na ns'").count(), 1);
        assert!(CSS.contains(".nt.hn.ns .q{-webkit-line-clamp:3}"));
        // Every cover clamp fits the box (160 px, 14 px padding, 19 px lines).
        assert!(CSS.contains(".bc .tc u{-webkit-line-clamp:6;"));
        assert!(CSS.contains(".bc .tc.v1 u,.bc .tc.v2 u{-webkit-line-clamp:5}"));
    }

    #[test]
    fn the_front_has_a_placeholder_and_series_rows_lead_with_the_number() {
        let m = fixture_model();
        let page = render_screen(&m, &facts(), &params(""), &screen(fixture!("front.json")));
        assert!(page.contains("placeholder='Titles, authors, series'"));
        assert!(page.contains("<i>#3 The Tidewater Quartet</i>"));
        assert!(!page.contains("The Tidewater Quartet #3"));
        assert_eq!(number_first("Ashfall Chronicles #2"), "#2 Ashfall Chronicles");
        assert_eq!(number_first("Dune #1.5"), "#1.5 Dune");
        assert_eq!(number_first("Bram Okafor-Lind"), "Bram Okafor-Lind");
        assert_eq!(number_first("Book #x"), "Book #x");
        assert_eq!(number_first("Ilse Varga \u{b7} Quartet #4"), "Ilse Varga \u{b7} Quartet #4");
        assert_eq!(number_first(" #4"), " #4");
        assert_eq!(number_first(""), "");
        assert!(CSS.contains(".fr b{flex:1 1 0;") && CSS.contains(".fr i{flex:0 0 38%;"));
    }

    #[test]
    fn going_back_returns_to_the_list_and_the_page_it_was_left_on() {
        let m = fixture_model();
        // A letter list on page 7: its rows remember it; paging inside the
        // next list keeps it too.
        let nav = screen(fixture!("list-nav.json"));
        let page = render_screen(&m, &facts(), &params("k=authors:m"), &nav);
        assert!(page.contains("&amp;b=authors:m'") || page.contains("&amp;b=authors:m&"), "{page}");
        let list = screen(fixture!("list-books.json"));
        let page = render_screen(&m, &facts(), &params("k=new&b=authors:m&bp=7"), &list);
        assert!(page.contains(&format!("class='up' href='/{TOKEN}/cat?k=authors:m&amp;p=7'")), "{page}");
        assert!(page.contains("k=new&amp;p=2&amp;b=authors:m&amp;bp=7'"), "{page}");
        // Without it: what the server says.
        let page = render_screen(&m, &facts(), &params("k=new"), &list);
        assert!(page.contains(&format!("class='up' href='/{TOKEN}/cat'")));
        // Search results: back to the front with the words still in the field.
        let found = screen(fixture!("search-results.json"));
        let page = render_screen(&m, &facts(), &params("k=search&q=varga"), &found);
        assert!(page.contains(&format!("class='up' href='/{TOKEN}/cat?q=varga'")), "{page}");
        let front = render_screen(&m, &facts(), &params("q=varga"), &screen(fixture!("front.json")));
        assert!(front.contains("name='q' value='varga'"), "{front}");
        let front = render_screen(&m, &facts(), &params(""), &screen(fixture!("front.json")));
        assert!(front.contains("name='q' value=''"));
    }

    #[test]
    fn the_book_pages_state_lines_do_not_say_the_same_thing_twice() {
        let b = book(fixture!("book-converting.json"));
        let m = model_with(vec![]);
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{}&r=9", b.id)), &Screen::Book(Box::new(b)));
        assert_eq!(page.matches("leave this page").count(), 1, "{page}");
    }

    // ---- snapshots ----
    //
    // The pages without their stylesheet (the CSS files are checked in and
    // tested on their own), character for character. A change to the markup is
    // a conscious edit of the file; the actual page is left in the temp dir.

    fn without_css(page: &str) -> String {
        match (page.find("<style>"), page.find("</style>")) {
            (Some(start), Some(end)) if start < end => format!(
                "{}<style>...</style>{}",
                &page[..start],
                &page[end + "</style>".len()..]
            ),
            _ => page.to_string(),
        }
    }

    fn snapshot(name: &str, page: &str) {
        let page = without_css(page);
        let file = format!("catalog_page.{name}.snapshot.html");
        // The CI artifact carries what was drawn, so a conscious change is
        // checked in from there.
        if let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") {
            let dir = std::path::PathBuf::from(dir).join("snapshots");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(&file), &page).unwrap();
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join(&file);
        let expected = std::fs::read_to_string(&path).unwrap_or_default();
        if page != expected {
            let _ = std::fs::write(
                std::env::temp_dir().join(format!("catalog_page.{name}.snapshot.actual.html")),
                &page,
            );
        }
        assert_eq!(page, expected, "{name} changed; compare it with {}", path.display());
    }

    /// The Kindle of the snapshots: nine books, one of them the Open book.
    fn snapshot_model() -> PageModel {
        let mut m = fixture_model();
        m.books.push(book_view(ID, "A Lantern for the Drowned"));
        m
    }

    #[test]
    fn the_front_matches_the_checked_in_snapshot() {
        let page = render_screen(&snapshot_model(), &facts(), &params(""), &screen(fixture!("front.json")));
        snapshot("front", &page);
    }

    #[test]
    fn the_grid_matches_the_checked_in_snapshot() {
        let page = render_screen(&snapshot_model(), &facts(), &params("k=authors"), &screen(fixture!("grid.json")));
        snapshot("grid", &page);
    }

    #[test]
    fn a_list_matches_the_checked_in_snapshot() {
        let page = render_screen(&snapshot_model(), &facts(), &params("k=new&p=2"), &screen(fixture!("list-books.json")));
        snapshot("list", &page);
    }

    #[test]
    fn the_book_rows_3_9_and_20_match_the_checked_in_snapshots() {
        let m = snapshot_model();
        let open = screen(fixture!("book-on-device.json"));
        let p = params(&format!("k=book:{ID}&b=new&bp=2"));
        snapshot("book_open", &render_screen(&m, &facts(), &p, &open));
        let ready = screen(fixture!("book-queued.json"));
        snapshot("book_ready", &render_screen(&m, &facts(), &params_for(&ready), &ready));
        let send = screen(fixture!("book-none.json"));
        snapshot("book_send", &render_screen(&m, &facts(), &params_for(&send), &send));
    }

    #[test]
    fn the_personal_front_matches_the_checked_in_snapshot() {
        let m = people_model();
        snapshot("front_reader", &render_screen(&m, &facts(), &params(""), &screen(fixture!("front-reader.json"))));
    }

    #[test]
    fn a_claimable_book_opened_from_the_library_matches_the_checked_in_snapshot() {
        let m = people_model();
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let p = params(&format!("k=book:{ID}&b=lib:all.title&bp=2"));
        snapshot("book_theirs", &render_screen(&m, &facts(), &p, &theirs));
    }

    // ---- reader profiles ----

    fn reader(id: &str, name: &str) -> Reader {
        Reader {
            id: id.into(),
            name: name.into(),
            streak_days: None,
            week_minutes: None,
            finished_year: None,
            quote: None,
            child: false,
        }
    }

    fn nicola_and_serena() -> People {
        People {
            readers: vec![reader("1", "Nicola"), reader("2", "Serena")],
            active: 0,
        }
    }

    /// The Kindle of the snapshots with two readers (Nicola's Home), the Open
    /// book read to 34% yesterday.
    fn people_model() -> PageModel {
        let mut m = fixture_model();
        let mut open = book_view(ID, "A Lantern for the Drowned");
        open.progress = Some(34.0);
        open.last_read = Some((NOW - 86_400) as u64);
        m.books.push(open);
        m.people = Some(nicola_and_serena());
        m
    }

    #[test]
    fn the_book_page_says_whose_the_book_is_and_what_this_kindle_knows() {
        let m = people_model();
        let p = params(&format!("k=book:{ID}"));
        let page = |body: &str| render_screen(&m, &facts(), &p, &screen(body));
        let mine = page(fixture!("book-on-device-mine.json"));
        assert!(mine.contains(
            "<p class='wb'><b>Your book</b> \u{b7} 34% read \u{b7} last read yesterday</p>\n<p class='sb'>On this Kindle.</p>"
        ), "{mine}");
        assert!(!mine.contains("/claim'") && !mine.contains("Make it mine"));
        assert!(mine.contains(&format!("<div class='bt'><form method='post' action='/{TOKEN}/open'>")));
        // The header says who is reading, and leads to the People screen.
        assert!(mine.contains(&format!(
            "<div class='hd'><a class='up' href='/{TOKEN}/cat'>\u{2039} Back</a><a class='chip' href='/{TOKEN}/home?v=who'><b>N</b><span>Nicola</span></a></div>"
        )), "{mine}");
        assert!(mine.contains(home_page::PEOPLE_CSS));

        // Somebody else's: named, and it can be made mine beside Open.
        let theirs = page(fixture!("book-on-device-theirs.json"));
        assert!(theirs.contains(
            "<p class='wb'><b>Serena&#39;s book</b> \u{b7} 34% read \u{b7} last read yesterday</p>"
        ), "{theirs}");
        assert!(theirs.contains(&format!(
            "<div class='bt two'><form method='post' action='/{TOKEN}/open'>"
        )));
        assert!(theirs.contains(&format!(
            "</form><form method='post' action='/{TOKEN}/claim'><input type='hidden' name='id' value='{ID}'>\
             <button type='submit'><span class='cta alt'>Make it mine</span></button></form></div>\n"
        )), "{theirs}");
        // Nobody's: shared, and claimable too.
        let shared = page(fixture!("book-on-device-shared.json"));
        assert!(shared.contains("<p class='wb'><b>Shared book</b> \u{b7} 34% read"), "{shared}");
        assert!(shared.contains(&format!("action='/{TOKEN}/claim'")));
        // Serena reading: her book is hers, and the same page offers nothing to claim
        // only because the server said so for the reader it was asked for.
        let mut hers = people_model();
        hers.people = Some(People {
            active: 1,
            ..nicola_and_serena()
        });
        let page = render_screen(&hers, &facts(), &p, &screen(fixture!("book-on-device-theirs.json")));
        assert!(page.contains("<b>Your book</b>") && page.contains("<span>Serena</span>"), "{page}");
        // Not started, and finished.
        let mut fresh = people_model();
        let last = fresh.books.len() - 1;
        fresh.books[last].progress = None;
        fresh.books[last].last_read = None;
        let page = render_screen(&fresh, &facts(), &p, &screen(fixture!("book-on-device-mine.json")));
        assert!(page.contains("<p class='wb'><b>Your book</b> \u{b7} not started</p>"), "{page}");
        fresh.books[last].progress = Some(100.0);
        fresh.books[last].last_read = Some((NOW - 3 * 86_400) as u64);
        let page = render_screen(&fresh, &facts(), &p, &screen(fixture!("book-on-device-mine.json")));
        assert!(page.contains("<b>Your book</b> \u{b7} finished \u{b7} last read 3 days ago</p>"), "{page}");
    }

    #[test]
    fn a_book_that_is_not_here_says_whose_it_is_and_no_more() {
        let mut m = fixture_model();
        m.people = Some(nicola_and_serena());
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        // The server lists it, the file is not here: on its way, somebody
        // else's, and claimable while it waits.
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}")), &theirs);
        assert!(page.contains("<p class='wb'><b>Serena&#39;s book</b></p>"), "{page}");
        assert!(page.contains(&format!("<div class='bt'><form method='post' action='/{TOKEN}/claim'>")), "{page}");
        assert!(page.contains("http-equiv='refresh'"));
        // The refreshes used up: `Check again` stands beside it, not on a
        // line of its own.
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}&r=9")), &theirs);
        assert!(!page.contains("class='ix'"), "{page}");
        assert!(page.contains(&format!(
            "</form><a href='/{TOKEN}/cat?k=book:{ID}'><span class='cta alt'>Check again</span></a></div>"
        )), "{page}");
        // No copy for this Kindle at all: nothing to say, nothing to claim.
        let none = screen(fixture!("book-none.json"));
        let page = render_screen(&m, &facts(), &params_for(&none), &none);
        assert!(!page.contains("class='wb'") && !page.contains("/claim'"));
        assert!(page.contains("<span class='cta'>Send to this Kindle</span>"));
        // A queued book nobody owns is a shared one.
        let queued = screen(fixture!("book-queued.json"));
        let page = render_screen(&m, &facts(), &params_for(&queued), &queued);
        assert!(page.contains("<p class='wb'><b>Shared book</b></p>"), "{page}");
        assert!(!page.contains("/claim'"));
    }

    #[test]
    fn without_people_the_reader_members_of_an_answer_change_nothing() {
        let m = snapshot_model();
        let p = params(&format!("k=book:{ID}&b=new&bp=2"));
        let plain = render_screen(&m, &facts(), &p, &screen(fixture!("book-on-device.json")));
        for body in [
            fixture!("book-on-device-mine.json"),
            fixture!("book-on-device-theirs.json"),
            fixture!("book-on-device-shared.json"),
        ] {
            assert_eq!(render_screen(&m, &facts(), &p, &screen(body)), plain);
        }
        for people in ["class='wb'", "class='chip'", "/claim'", ".chip{", "Make it mine"] {
            assert!(!plain.contains(people), "{people}");
        }
        // The Library is no list a 0.5.0 book page was opened from: Back is Back.
        let from_library = params(&format!("k=book:{ID}&b=lib:all.title&bp=2"));
        let page = render_screen(&m, &facts(), &from_library, &screen(fixture!("book-on-device.json")));
        assert!(page.contains("\u{2039} Back</a>") && !page.contains("\u{2039} Library</a>"));
        // The personal front without People is the front it is: no chip.
        let front = render_screen(&m, &facts(), &params(""), &screen(fixture!("front-reader.json")));
        assert!(front.contains("<div class='hd'><h1>Catalog</h1><span class='mt'>3,412 books</span></div>"));
    }

    #[test]
    fn a_book_opened_from_the_library_goes_back_to_its_tab_and_page() {
        let m = people_model();
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let p = params(&format!("k=book:{ID}&b=lib:all.title&bp=2"));
        let page = render_screen(&m, &facts(), &p, &theirs);
        assert!(page.contains(&format!(
            "<a class='up' href='/{TOKEN}/home?v=lib&amp;t=all&amp;s=title&amp;p=2'>\u{2039} Library</a>"
        )), "{page}");
        // The buttons carry the Library along, so their answer returns to
        // this page and its Back still leads there.
        assert!(page.contains(
            "<input type='hidden' name='b' value='lib:all.title'><input type='hidden' name='bp' value='2'>"
        ));
        assert_eq!(
            redirect_url(TOKEN, Some(ID), &p.origin(), None),
            format!("/{TOKEN}/cat?k=book:{ID}&b=lib:all.title&bp=2")
        );
        assert!(page.contains(&format!(
            "href='/{TOKEN}/cat?k=book:{ID}&amp;c=rm&amp;b=lib:all.title&amp;bp=2'>Remove from this Kindle</a>"
        )), "{page}");
        // The plain Library, and any other list.
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}&b=lib")), &theirs);
        assert!(page.contains(&format!("<a class='up' href='/{TOKEN}/home?v=lib'>\u{2039} Library</a>")));
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}&b=new&bp=3")), &theirs);
        assert!(page.contains(&format!("<a class='up' href='/{TOKEN}/cat?k=new&amp;p=3'>\u{2039} Back</a>")));
    }

    #[test]
    fn the_personal_front_and_the_list_for_a_reader_are_drawn_like_the_others() {
        let m = people_model();
        let page = render_screen(&m, &facts(), &params(""), &screen(fixture!("front-reader.json")));
        assert!(page.contains(&format!(
            "<div class='hd'><h1>Catalog</h1><span class='mt'>3,412 books</span>\
             <a class='chip' href='/{TOKEN}/home?v=who'><b>N</b><span>Nicola</span></a></div>"
        )), "{page}");
        assert!(page.contains(&format!(
            "<div class='sh'><b>For Nicola</b><a href='/{TOKEN}/cat?k=foryou'>More for you \u{203a}</a></div>"
        )), "{page}");
        assert!(page.contains("<div class='sh'><b>New in Folio</b>"));
        assert_eq!(page.matches("<a class='fr'").count(), 5);
        assert!(page.contains("<i>#3 The Tidewater Quartet</i>") && page.contains("<i>Bram Okafor-Lind</i>"));
        assert!(page.contains("<em>On the way</em>") && page.contains("<em>On this Kindle</em>"));

        let list = render_screen(&m, &facts(), &params("k=foryou"), &screen(fixture!("list-foryou.json")));
        assert!(list.contains("<h1>For Nicola</h1><span class='mt'>4 books</span></div>"), "{list}");
        assert!(list.contains(&format!("<a class='up' href='/{TOKEN}/cat'>\u{2039} Catalog</a>")));
        assert_eq!(list.matches("<a class='lr'").count(), 4);
        // Its rows remember the list; one page has no pager; a list has no chip.
        assert!(list.contains("&amp;b=foryou'"));
        assert!(!list.contains("class='pg'") && !list.contains("class='chip'"));
    }

    // ---- full screen ----

    fn in_frame(m: &PageModel, frame: Frame) -> PageModel {
        PageModel {
            frame,
            ..m.clone()
        }
    }

    /// `front.json` as a server that is asked for `rows=9` answers it: one
    /// book more in `New in Folio`.
    fn six_front_rows() -> Screen {
        let mut value: serde_json::Value = serde_json::from_str(fixture!("front.json")).unwrap();
        value["sections"][1]["rows"].as_array_mut().unwrap().push(serde_json::json!({
            "t": "book", "id": "d00dfeedcafe0123beef", "title": "The Weir at Sallow End",
            "sub": "Elmer Quayle", "state": "none", "snippet": null,
        }));
        screen(&value.to_string())
    }

    /// `list-books.json` as that server answers it: a ninth row.
    fn nine_rows() -> Screen {
        let mut value: serde_json::Value = serde_json::from_str(fixture!("list-books.json")).unwrap();
        value["rows"].as_array_mut().unwrap().push(serde_json::json!({
            "t": "book", "id": "d00dfeedcafe0123beef", "title": "The Weir at Sallow End",
            "sub": "Elmer Quayle \u{b7} 2014", "state": "none", "snippet": null,
        }));
        screen(&value.to_string())
    }

    /// Nine full-text hits, the tallest rows there are, with a pager.
    fn nine_snippets() -> Screen {
        let mut value: serde_json::Value = serde_json::from_str(fixture!("search-fulltext.json")).unwrap();
        let rows = value["rows"].as_array().unwrap().clone();
        value["rows"] = rows.iter().cycle().take(9).cloned().collect();
        value["pages"] = serde_json::json!(4);
        screen(&value.to_string())
    }

    /// A description of 900 characters.
    fn long_blurb() -> String {
        "The harbour keeps its own hours, and the pilots who know them do not write them down. "
            .chars()
            .cycle()
            .take(900)
            .collect()
    }

    /// The screen the header's handle posts, read the way its route reads it.
    fn handle_screen(page: &str) -> Params {
        let form = page
            .split(&format!("action='/{TOKEN}/bar'"))
            .nth(1)
            .and_then(|rest| rest.split("</form>").next())
            .expect("the handle's form");
        let fields: Vec<String> = form
            .split("<input type='hidden' name='")
            .skip(1)
            .map(|input| {
                let (name, rest) = input.split_once("' value='").unwrap();
                let value = rest
                    .split('\'')
                    .next()
                    .unwrap()
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&#39;", "'")
                    .replace("&amp;", "&");
                format!("{name}={}", api::encode_query(&value))
            })
            .collect();
        params(&fields.join("&"))
    }

    #[test]
    fn a_stock_page_is_the_same_whatever_more_the_server_sends() {
        let m = snapshot_model();
        let stock = |query: &str, screen: &Screen| render_screen(&m, &facts(), &params(query), screen);
        assert_eq!(stock("k=new", &nine_rows()), stock("k=new", &screen(fixture!("list-books.json"))));
        assert_eq!(stock("", &six_front_rows()), stock("", &screen(fixture!("front.json"))));
        let blurb = |text: String| {
            let mut b = book(fixture!("book-on-device.json"));
            b.blurb = text;
            stock(&format!("k=book:{ID}"), &Screen::Book(Box::new(b)))
        };
        assert_eq!(blurb(long_blurb()), blurb(long_blurb().chars().take(600).collect()));
        // And it carries nothing of the full page.
        let page = stock("k=new", &nine_rows());
        assert!(!page.contains(FULL_CATALOG_CSS) && !page.contains(home_page::FULL_CSS));
        assert!(page.contains("<body class='ct list'>\n<div class='hd'>"));
        assert!(!page.contains("/bar'") && !page.contains("/close'"));
    }

    #[test]
    fn a_full_page_draws_nine_rows_six_front_rows_and_the_whole_description() {
        let m = in_frame(&snapshot_model(), Frame::Full);
        let list = render_screen(&m, &facts(), &params("k=new"), &nine_rows());
        assert_eq!(list.matches("<a class='lr").count(), 9);
        assert!(list.contains("The Weir at Sallow End"));
        assert!(list.contains(&format!("<a href='/{TOKEN}/cat?k=new&amp;p=2'>Next \u{203a}</a>")));
        let front = render_screen(&m, &facts(), &params("q=varga"), &six_front_rows());
        assert_eq!(front.matches("<a class='fr'").count(), 6);
        assert!(front.contains(&format!("<form class='sf' method='get' action='/{TOKEN}/cat'><input type='text' name='q' value='varga'")));
        assert!(front.contains("name='k' value='search'>Search</button>"));
        let mut b = book(fixture!("book-on-device.json"));
        b.blurb = long_blurb();
        let page = render_screen(&m, &facts(), &params(&format!("k=book:{ID}")), &Screen::Book(Box::new(b)));
        assert!(page.contains(&format!("<p class='bl'>{}</p>", long_blurb())));
    }

    #[test]
    fn a_full_page_from_an_older_server_draws_the_rows_it_got() {
        let m = in_frame(&snapshot_model(), Frame::Full);
        let list = render_screen(&m, &facts(), &params("k=new"), &screen(fixture!("list-books.json")));
        assert_eq!(list.matches("<a class='lr").count(), 8);
        assert!(list.contains("class='pg'"));
        let front = render_screen(&m, &facts(), &params(""), &screen(fixture!("front.json")));
        assert_eq!(front.matches("<a class='fr'").count(), 5);
        assert_eq!(front.matches("<div class='sh'>").count(), 3);
    }

    #[test]
    fn every_screen_in_full_is_a_clean_page_with_one_header_above_the_band() {
        for frame in [Frame::Full, Frame::Bar] {
            let m = in_frame(&fixture_model(), frame);
            let mut pages: Vec<(&str, String)> = all_screens()
                .iter()
                .map(|(name, screen)| {
                    let banded = params(&format!("k={}&n=busy", screen.head().key));
                    (*name, render_screen(&m, &facts(), &banded, screen))
                })
                .collect();
            pages.push(("waiting", render_waiting(&m, &params("k=new&n=busy"))));
            pages.push(("problem", render_problem(&m, &params("k=new&n=busy"), Problem::Offline)));
            for (name, page) in &pages {
                assert!(page.ends_with("</body>\n</html>\n"), "{name}");
                assert!(!page.contains('"') && !page.contains("<script") && !page.contains("url("), "{name}");
                assert_eq!(page.matches(&format!("action='/{TOKEN}/bar'")).count(), 1, "{name}");
                assert_eq!(page.matches(&format!("action='/{TOKEN}/close'")).count(), 1, "{name}");
                assert_eq!(page.matches("<nav class='bar'>").count(), 1, "{name}");
                assert!(page.contains(FULL_CATALOG_CSS), "{name}");
                let header = page.find("/close'").unwrap();
                assert!(header < page.find("<a class='band'").unwrap(), "{name}");
            }
        }
    }

    #[test]
    fn in_full_the_reader_is_named_once_in_the_header_on_every_screen() {
        let m = in_frame(&people_model(), Frame::Full);
        let chips = |page: &str| page.matches("<span>Nicola</span>").count();
        let front = render_screen(&m, &facts(), &params(""), &screen(fixture!("front-reader.json")));
        assert_eq!(chips(&front), 1);
        // The count stays at the right edge of the title line.
        assert!(front.contains("<div class='hd'><h1>Catalog</h1><span class='mt'>3,412 books</span></div>"), "{front}");
        let p = params(&format!("k=book:{ID}"));
        let page = render_screen(&m, &facts(), &p, &screen(fixture!("book-on-device-mine.json")));
        assert_eq!(chips(&page), 1);
        assert!(page.contains(&format!("<div class='hd'><a class='up' href='/{TOKEN}/cat'>\u{2039} Back</a></div>")), "{page}");
        // A list has no chip of its own; in full its header has one.
        let list = render_screen(&m, &facts(), &params("k=foryou"), &screen(fixture!("list-foryou.json")));
        assert_eq!(chips(&list), 1);
        assert_eq!(chips(&render_waiting(&m, &params("k=new"))), 1);
        assert_eq!(chips(&render_problem(&m, &params("k=new"), Problem::Offline)), 1);
    }

    #[test]
    fn the_handle_and_the_link_over_the_page_lead_to_the_same_screen() {
        let evil = "'><script>alert(1)</script>\"&n=x";
        let hostile = format!("k=search&p=2&q={}", api::encode_query(evil));
        let found = screen(fixture!("search-results.json"));
        let bar = in_frame(&snapshot_model(), Frame::Bar);
        let page = render_screen(&bar, &facts(), &params(&hostile), &found);
        assert!(!page.contains("<script") && !page.contains('"'), "{page}");
        // The handle posts the key, the page and the words as they were typed.
        assert_eq!(handle_screen(&page), params(&hostile));
        assert_eq!(handle_screen(&page).q, evil);
        // The last link of the page is the one over it.
        let veil = |page: &str| -> String {
            let link = page.rsplit("<a ").next().unwrap();
            link.split("href='").nth(1).unwrap().split('\'').next().unwrap().to_string()
        };
        assert_eq!(
            veil(&page),
            format!("/{TOKEN}/cat?k=search&amp;p=2&amp;q={}", api::encode_query(evil))
        );
        // The words in the front's field come back too; a list has none.
        let front = render_screen(&bar, &facts(), &params("q=varga"), &screen(fixture!("front.json")));
        assert_eq!(handle_screen(&front), params("q=varga"));
        assert_eq!(veil(&front), format!("/{TOKEN}/cat?q=varga"));
        let list = render_screen(&bar, &facts(), &params("k=new&p=3&q=varga"), &nine_rows());
        assert_eq!(handle_screen(&list), params("k=new&p=3"));
        assert_eq!(veil(&list), format!("/{TOKEN}/cat?k=new&amp;p=3"));
        // A book page comes back with the list it was opened from, so its
        // Back still leads to that page of it, search words included.
        let open = screen(fixture!("book-on-device.json"));
        let from_search = format!("k=book:{ID}&b=search&bp=2&q={}", api::encode_query(evil));
        let page = render_screen(&bar, &facts(), &params(&from_search), &open);
        assert!(!page.contains("<script") && !page.contains('"'), "{page}");
        assert_eq!(handle_screen(&page), params(&from_search));
        assert_eq!(
            veil(&page),
            format!("/{TOKEN}/cat?k=book:{ID}&amp;q={}&amp;b=search&amp;bp=2", api::encode_query(evil))
        );
        let from_library = format!("k=book:{ID}&b=lib:all.title&bp=2");
        let page = render_screen(&bar, &facts(), &params(&from_library), &open);
        assert_eq!(handle_screen(&page), params(&from_library));
        // The removal question is asked again, not answered or dropped.
        let question = format!("k=book:{ID}&c=rm&b=new&bp=2");
        let confirm = render_screen(&bar, &facts(), &params(&question), &open);
        assert!(confirm.contains("from this Kindle?</h1>"));
        assert_eq!(handle_screen(&confirm), params(&question));
        assert_eq!(veil(&confirm), format!("/{TOKEN}/cat?k=book:{ID}&amp;c=rm&amp;b=new&amp;bp=2"));
        // An answer that was read and the count of refreshes stay behind.
        let page = render_screen(&bar, &facts(), &params(&format!("k=book:{ID}&r=3&n=busy")), &open);
        assert_eq!(handle_screen(&page), params(&format!("k=book:{ID}")));
        assert_eq!(veil(&page), format!("/{TOKEN}/cat?k=book:{ID}"));
        // Without the status bar nothing lies over the page.
        let full = in_frame(&snapshot_model(), Frame::Full);
        let page = render_screen(&full, &facts(), &params("k=new"), &nine_rows());
        assert_eq!(veil(&page), format!("/{TOKEN}/home?v=more"));
    }

    #[test]
    fn the_status_bar_stays_through_the_refreshes_of_a_page_until_the_person_taps() {
        let queued = screen(fixture!("book-queued.json"));
        let id = queued_id();
        let waiting_book = params(&format!("k=book:{id}&r=3&bar=1"));
        let bar = in_frame(&fixture_model(), Frame::Bar);
        let waiting = render_waiting(&bar, &params("k=new&w=1&bar=1"));
        assert!(waiting.contains(&format!("content='2;url=/{TOKEN}/cat?k=new&amp;w=2&amp;bar=1'")), "{waiting}");
        let page = render_screen(&bar, &facts(), &waiting_book, &queued);
        assert!(page.contains(&format!("content='20;url=/{TOKEN}/cat?k=book:{id}&amp;r=4&amp;bar=1'")), "{page}");
        let front = render_screen(&bar, &facts(), &params("n=wait"), &screen(fixture!("front.json")));
        assert!(front.contains(&format!("content='2;url=/{TOKEN}/cat?bar=1'")), "{front}");
        // Nothing that can be tapped asks for the bar again.
        for page in [&waiting, &page, &front] {
            assert_eq!(page.matches("bar=1").count(), 1, "{page}");
        }
        // A page without the bar does not ask for it.
        let full = in_frame(&fixture_model(), Frame::Full);
        assert!(!render_waiting(&full, &params("k=new&w=1")).contains("bar=1"));
        assert!(!render_screen(&full, &facts(), &waiting_book, &queued).contains("bar=1"));
    }

    #[test]
    fn heights_in_full_fit_the_738_px_between_the_header_and_the_bar_and_690_under_a_band() {
        // The sums of the fixed heights in catalog.css and full_catalog.css,
        // as in the stock test: without a band, then with one.
        let list = |row: i32| 44 + 4 + 9 * row + 4 + 48;
        let device_plain = |row: i32| 44 + 4 + 9 * row + 2 + 20;
        let front = |row: i32| 44 + 4 + 64 + 3 * 28 + 3 * 6 + 6 * row + 2 * 56;
        let grid = 44 + 4 + 5 * 112;
        // With the reader's line, a button and the remove link.
        let book = |text: i32| 44 + 4 + 168 + 24 + 8 + 64 + 70 + 8 + text + 8 + 56 + 44;
        let text = |item: i32| 44 + 4 + 4 * item + 4 + 48;
        let confirm = 56 + 40 + 60 + 24 + 70;
        let problem = 140 + 40 + 14 + 100 + 28 + 56;
        for (name, plain, banded) in [
            ("list", list(69), list(65)),
            ("device without pager", device_plain(69), device_plain(65)),
            ("front", front(64), front(56)),
            ("grid", grid, grid),
            ("book", book(9 * 22), book(9 * 21)),
            ("text", text(152), text(147)),
            ("text with tabs", 44 + text(144), 44 + text(136)),
            ("confirm", confirm, confirm),
            ("problem", problem, problem),
        ] {
            // 16 px of air stay above the bar where there is no band.
            assert!(plain + 16 <= 848 - 50 - 60, "{name} {plain} without a band");
            assert!(banded + 48 <= 848 - 50 - 60, "{name} {banded} with a band");
        }
        // What stands in a row of the banded page: a hit's title and its two
        // lines; a note's source, five lines of quote and its place.
        // A note under its quote has two lines and the quote three; with no
        // source line the note has three as well.
        for (name, height, room) in [
            ("a hit", 5 + 24 + 2 * 17 + 1, 65),
            ("a quote", 4 + 18 + 1 + 5 * 21 + 18 + 1, 147),
            ("a quote with a note", 4 + 18 + 1 + 3 * 21 + 2 + 2 * 19 + 18 + 1, 147),
            ("the same without a source", 4 + 1 + 3 * 21 + 2 + 3 * 19 + 18 + 1, 147),
            ("a note alone", 4 + 18 + 2 + 5 * 19 + 18 + 1, 147),
            ("the same without a source", 4 + 2 + 6 * 19 + 18 + 1, 147),
        ] {
            assert!(height <= room, "{name}: {height} in {room}");
        }
        // The same under the tabs of a notes page, without a band and with
        // one: what is added is the row's own space above and below the text.
        for (name, plain, banded) in [
            ("a quote", 18 + 1 + 5 * 21, 18 + 1 + 4 * 21),
            ("a quote with a note", 18 + 1 + 3 * 21 + 2 + 2 * 19, 18 + 1 + 2 * 21 + 2 + 2 * 19),
            ("the same without a source", 1 + 3 * 21 + 2 + 3 * 19, 1 + 2 * 21 + 2 + 3 * 19),
            ("a note alone", 18 + 2 + 5 * 19, 18 + 2 + 4 * 19),
            ("the same without a source", 2 + 6 * 19, 2 + 4 * 19),
        ] {
            assert!(plain + 20 <= 144, "{name}: {plain} without a band");
            assert!(banded + 23 <= 136, "{name}: {banded} with a band");
        }
        // The sums hold for these rules.
        for rule in [
            ".ct.full .lr{height:65px}",
            ".ct.full:not(.b) .lr{height:69px;",
            ".ct.full:not(.b) .fr{height:64px}",
            ".ct.full .gc{height:112px}",
            "max-height:198px;-webkit-line-clamp:9}",
            ".ct.full.b .bl{max-height:189px;line-height:21px}",
            ".ct.full .nt{height:147px;",
            ".ct.full:not(.b) .nt{height:152px;",
            ".ct.full .lt~.nt{height:144px;padding-top:1px}",
            ".ct.full.b .lt~.nt{height:136px;padding-top:4px}",
            ".ct.full.b .lt~.nt .q{-webkit-line-clamp:4}",
            ".ct.full.b .lt~.nt.hn .q{-webkit-line-clamp:2}",
            ".ct.full.b .lt~.nt.na .n{-webkit-line-clamp:4}",
            ".ct.full .pb2{margin-top:140px}",
        ] {
            assert!(FULL_CATALOG_CSS.contains(rule), "{rule}");
        }
    }

    #[test]
    fn the_full_front_list_book_notes_and_waiting_page_match_the_checked_in_snapshots() {
        let people = in_frame(&people_model(), Frame::Full);
        snapshot("full_front", &render_screen(&people, &facts(), &params(""), &six_front_rows()));
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let p = params(&format!("k=book:{ID}&b=lib:all.title&bp=2"));
        snapshot("full_book", &render_screen(&people, &facts(), &p, &theirs));
        let m = in_frame(&snapshot_model(), Frame::Full);
        snapshot("full_list", &render_screen(&m, &facts(), &params("k=new"), &nine_rows()));
        snapshot("full_text", &render_screen(&m, &facts(), &params("k=notes&n=busy"), &screen(fixture!("text-notes.json"))));
        let bar = in_frame(&people_model(), Frame::Bar);
        snapshot("full_waiting", &render_waiting(&bar, &params("k=new&w=1")));
    }

    // ---- reader positions ----

    /// `reader`'s own place in a book: read to `percent` (`None`: the server
    /// has no number of theirs), `days_ago`.
    fn place(reader: &str, percent: Option<f64>, days_ago: u64) -> Place {
        Place {
            reader: reader.into(),
            progress: percent,
            last_read: Some((NOW - 86_400 * days_ago as i64 - 60) as u64),
        }
    }

    /// `people_model` with reader positions in force. The Open book is
    /// Serena's (the server says so in `book-on-device-theirs.json`): she is
    /// at 34% and read it yesterday. Nicola, who is reading, has the place
    /// `nicola` in it, or has not started it.
    fn positions_model(nicola: Option<Place>) -> PageModel {
        let mut m = people_model();
        let open = m.books.last_mut().unwrap();
        open.owner = Some("2".into());
        open.places = Some(
            std::iter::once(place("2", Some(34.0), 1))
                .chain(nicola)
                .collect(),
        );
        m
    }

    #[test]
    fn the_book_page_says_how_far_the_active_reader_is_whoever_the_book_belongs_to() {
        let p = params(&format!("k=book:{ID}"));
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let line = |m: &PageModel| -> String {
            let page = render_screen(m, &facts(), &p, &theirs);
            let rest = page.split("<p class='wb'>").nth(1).expect("the line");
            rest.split("</p>").next().unwrap().to_string()
        };
        let serenas = "<b>Serena&#39;s book</b>";
        // Nicola has started Serena's book: his percent and his last read.
        assert_eq!(
            line(&positions_model(Some(place("1", Some(9.0), 0)))),
            format!("{serenas} \u{b7} 9% read \u{b7} last read today")
        );
        // He has not: it is new to him, however far she is.
        assert_eq!(line(&positions_model(None)), format!("{serenas} \u{b7} not started"));
        // His bookmark is on this Kindle and the server has no number of his.
        assert_eq!(
            line(&positions_model(Some(place("1", None, 2)))),
            format!("{serenas} \u{b7} last read 2 days ago")
        );
        // He has finished it.
        assert_eq!(
            line(&positions_model(Some(place("1", Some(100.0), 3)))),
            format!("{serenas} \u{b7} finished \u{b7} last read 3 days ago")
        );
        // Serena on the same Kindle: her book, her 34%.
        let mut hers = positions_model(Some(place("1", Some(9.0), 0)));
        hers.people.as_mut().unwrap().active = 1;
        assert_eq!(
            line(&hers),
            "<b>Your book</b> \u{b7} 34% read \u{b7} last read yesterday"
        );
    }

    #[test]
    fn open_carries_the_websites_page_it_showed_like_the_buttons_of_home() {
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let p = params(&format!("k=book:{ID}"));
        let mut m = positions_model(Some(place("1", Some(34.0), 0)));
        let plain = render_screen(&m, &facts(), &p, &theirs);
        assert!(plain.contains("<span class='cta'>Open</span>") && !plain.contains("name='w'"));
        let at = NOW - 600;
        for book in m.books.iter_mut().filter(|book| book.id == ID) {
            book.web = Some(home_page::WebPlace { reader: "1".into(), percent: 34.0, at });
        }
        let field = format!("<input type='hidden' name='w' value='{at}'>");
        let page = render_screen(&m, &facts(), &p, &theirs);
        assert_eq!(page.replace(&field, ""), plain);
        assert_eq!(page.matches(&field).count(), 1);
        // The website's page is Nicola's, not Serena's.
        m.people.as_mut().unwrap().active = 1;
        assert!(!render_screen(&m, &facts(), &p, &theirs).contains("name='w'"));
    }

    #[test]
    fn a_started_book_of_another_reader_matches_the_checked_in_snapshot() {
        let m = positions_model(Some(place("1", Some(9.0), 0)));
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let p = params(&format!("k=book:{ID}&b=lib"));
        snapshot("book_started", &render_screen(&m, &facts(), &p, &theirs));
    }

    /// The books of the People pages in the dump: title, author, percent
    /// read, days since it was read (0 with 0%: never), and the owner's id
    /// (empty: a shared book).
    const SHELF: [(&str, &str, f64, u64, &str); 14] = [
        ("Stoner", "John Williams", 34.0, 0, "1"),
        ("Il nome della rosa", "Umberto Eco", 61.0, 2, "1"),
        ("Se una notte d'inverno un viaggiatore", "Italo Calvino", 12.0, 5, "1"),
        ("Wharf", "Serafina Saltmarshes", 2.0, 9, ""),
        ("Lessico famigliare", "Natalia Ginzburg", 48.0, 1, "2"),
        ("L'amica geniale", "Elena Ferrante", 100.0, 20, "2"),
        ("The Left Hand of Darkness", "Ursula K. Le Guin", 0.0, 0, "2"),
        ("Middlemarch", "George Eliot", 8.0, 40, ""),
        ("La luna e i fal\u{f2}", "Cesare Pavese", 0.0, 0, ""),
        ("Kokoro", "Natsume S\u{14d}seki", 0.0, 0, "1"),
        ("Piranesi", "Susanna Clarke", 100.0, 60, "1"),
        ("A Month in the Country", "J. L. Carr", 77.0, 3, "2"),
        ("The Remains of the Day", "Kazuo Ishiguro", 0.0, 0, ""),
        ("Il barone rampante", "Italo Calvino", 23.0, 12, ""),
    ];

    /// `count` books of `SHELF` (again from the start, as further volumes,
    /// past its end), with ids the catalog can name.
    fn shelf_books(count: usize) -> Vec<BookView> {
        (0..count)
            .map(|n| {
                let (title, author, percent, days, owner) = SHELF[n % SHELF.len()];
                let volume = n / SHELF.len();
                let title = if volume == 0 {
                    title.to_string()
                } else {
                    format!("{title}, volume {}", volume + 1)
                };
                let mut book = book_view(&format!("{n:020x}"), &title);
                book.author = Some(author.to_string());
                if percent > 0.0 {
                    book.progress = Some(percent);
                    book.last_read = Some((NOW - 86_400 * days as i64 - 3_600) as u64);
                }
                book.owner = (!owner.is_empty()).then(|| owner.to_string());
                book
            })
            .collect()
    }

    /// A title on its way to `owner`.
    fn pending(title: &str, owner: Option<&str>) -> Pending {
        Pending {
            title: title.into(),
            owner: owner.map(str::to_string),
            children: vec![],
        }
    }

    /// Writes the pages of a child to `$CATALOG_PAGES_DIR`, as
    /// `child-*.html` for the stock window and `full-child-*.html` for the
    /// whole screen: Home with three books and with nine, the Library, Who's
    /// reading?, More, the keypad (fresh, two digits typed, after a wrong
    /// code) and the front of the catalog.
    #[test]
    fn write_the_childs_pages_for_the_screenshots() {
        let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut egon = reader("5", "Egon");
        egon.child = true;
        egon.week_minutes = Some(45);
        egon.finished_year = Some(3);
        let mut elmer = reader("6", "Elmer");
        elmer.child = true;
        let people = People {
            readers: vec![reader("1", "Nicola"), reader("2", "Serena"), egon, elmer],
            active: 2,
        };
        // Title, author, percent, days since it was read, the owner's id.
        let shelf: [(&str, &str, f64, i64, &str); 9] = [
            ("Pinocchio", "Carlo Collodi", 34.0, 0, "5"),
            ("The Secret Garden", "Frances Hodgson Burnett", 12.0, 3, "1"),
            ("The Wind in the Willows", "Kenneth Grahame", 0.0, 0, ""),
            ("Alice's Adventures in Wonderland", "Lewis Carroll", 100.0, 9, "5"),
            ("Treasure Island", "Robert Louis Stevenson", 0.0, 0, "1"),
            ("Heidi", "Johanna Spyri", 100.0, 30, "5"),
            ("The Railway Children", "E. Nesbit", 0.0, 0, "2"),
            ("Black Beauty", "Anna Sewell", 0.0, 0, ""),
            ("Peter Pan", "J. M. Barrie", 0.0, 0, "5"),
        ];
        let kindle = |count: usize, view: View, leave: home_page::Leave| -> PageModel {
            let books = shelf
                .iter()
                .take(count)
                .enumerate()
                .map(|(n, &(title, author, percent, days, owner))| {
                    let mut book = book_view(&format!("{n:020x}"), title);
                    book.author = Some(author.to_string());
                    book.owner = (!owner.is_empty()).then(|| owner.to_string());
                    book.children = vec!["5".into()];
                    if percent > 0.0 {
                        book.progress = Some(percent);
                        book.last_read = Some((NOW - 86_400 * days - 3_600) as u64);
                    }
                    book
                })
                .collect();
            let mut m = model_with(books);
            m.pending = vec![Pending {
                children: vec!["5".into()],
                ..pending("Little Women", Some("2"))
            }];
            m.on_way = 1;
            m.people = Some(people.clone());
            m.view = view;
            m.leave = leave;
            m
        };
        let locked = || home_page::Leave::Locked;
        let asking = |typed: usize| home_page::Leave::Asking { name: "Nicola".into(), typed };
        let mut wrong = kindle(3, View::Code, asking(0));
        wrong.notice = Some(home_page::Notice::WrongCode);
        for (name, m) in [
            ("home", kindle(3, View::Home, locked())),
            ("home-9", kindle(9, View::Home, locked())),
            ("home-empty", kindle(0, View::Home, locked())),
            ("library", kindle(9, View::Library, locked())),
            ("who", kindle(9, View::Who, locked())),
            ("who-no-code", kindle(9, View::Who, home_page::Leave::Free)),
            ("more", kindle(9, View::More, locked())),
            ("code", kindle(3, View::Code, asking(0))),
            ("code-two-digits", kindle(3, View::Code, asking(2))),
            ("code-wrong", wrong),
        ] {
            for (prefix, frame) in [("", Frame::Stock), ("full-", Frame::Full)] {
                let page = home_page::render(&in_frame(&m, frame));
                assert!(!page.contains('"'), "{name}");
                std::fs::write(dir.join(format!("{prefix}child-{name}.html")), page).unwrap();
            }
        }
        let front = screen(fixture!("front-reader.json"));
        for (prefix, frame) in [("", Frame::Stock), ("full-", Frame::Full)] {
            let m = in_frame(&kindle(9, View::Home, locked()), frame);
            let page = render_screen(&m, &facts(), &params(""), &front);
            std::fs::write(dir.join(format!("{prefix}child-front.html")), page).unwrap();
        }
    }

    /// Writes the pages of the reader profiles to `$CATALOG_PAGES_DIR`, next
    /// to the catalog's: Home with the chip, the empty Home, People with 2, 3
    /// and 6 readers, the Library in each tab and order, the book page in
    /// its three ownerships, More, and the Home without People to compare.
    /// The dump has no cover pictures: every cover is a typeset one.
    #[test]
    fn write_the_people_pages_for_the_screenshots() {
        let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let put = |name: &str, page: String| {
            assert!(!page.contains('"'), "{name}");
            std::fs::write(dir.join(format!("{name}.html")), page).unwrap();
        };
        let mut nicola = reader("1", "Nicola");
        nicola.streak_days = Some(3);
        nicola.week_minutes = Some(95);
        nicola.finished_year = Some(4);
        nicola.quote = Some(Quote {
            text: "He had come to that moment in his age when there occurred to him, with increasing \
                   intensity, a question of such overwhelming simplicity that he had no means to face it. \
                   He found himself wondering if his life were worth the living; if it had ever been."
                .into(),
            title: "Stoner".into(),
        });
        let mut serena = reader("2", "Serena");
        serena.streak_days = Some(12);
        serena.week_minutes = Some(240);
        serena.finished_year = Some(11);
        serena.quote = Some(Quote {
            text: "Noi siamo cinque fratelli.".into(),
            title: "Lessico famigliare".into(),
        });
        let two = People {
            readers: vec![nicola.clone(), serena.clone()],
            active: 0,
        };
        let three = People {
            readers: vec![nicola.clone(), serena.clone(), reader("3", "Marta")],
            active: 0,
        };
        let mut long = reader("4", "Maria Antonietta Rossini");
        long.streak_days = Some(128);
        long.week_minutes = Some(1_265);
        long.finished_year = Some(57);
        let six = People {
            readers: vec![
                nicola.clone(),
                serena.clone(),
                reader("3", "Marta"),
                long,
                reader("5", "Bartholomew-Christopher"),
                reader("6", "Zo\u{eb}"),
            ],
            active: 0,
        };
        // The Kindle: `count` books, the catalog on, a link, one title on
        // its way to each reader and one to nobody.
        let kindle = |count: usize, people: Option<People>| -> PageModel {
            let mut m = model_with(shelf_books(count));
            m.version = "0.6.0+abc1234".into();
            m.pending = vec![
                pending("The Dispossessed", Some("1")),
                pending("Tutti i nostri ieri", Some("2")),
                pending("Ficciones", None),
            ];
            m.links = vec![crate::config::HomeLink::plain(
                1,
                "Knowledge base",
                "https://kb.example.org/",
            )];
            if people.is_none() {
                for book in &mut m.books {
                    book.owner = None;
                }
                for pending in &mut m.pending {
                    pending.owner = None;
                }
            }
            m.people = people;
            m
        };
        let at = |mut m: PageModel, view: View, shelf: Shelf, sort: Sort, page: usize| -> PageModel {
            m.view = view;
            m.shelf = shelf;
            m.sort = sort;
            m.page = page;
            m
        };
        let active = |people: &People, index: usize| People {
            active: index,
            ..people.clone()
        };
        // The same Kindle with no shared book and nothing shared on its way:
        // what nobody claimed is Nicola's.
        let nothing_shared = |mut m: PageModel| -> PageModel {
            for book in &mut m.books {
                book.owner = book.owner.take().or_else(|| Some("1".to_string()));
            }
            for pending in &mut m.pending {
                pending.owner = pending.owner.take().or_else(|| Some("1".to_string()));
            }
            m
        };
        let home = |m: PageModel| home_page::render(&m);

        // Home: without People (to compare), then Nicola's and Serena's.
        put("people-off-home-14", home(kindle(14, None)));
        put("people-off-library-14", home(at(kindle(14, None), View::Library, Shelf::Mine, Sort::Recent, 1)));
        put("people-home-14", home(kindle(14, Some(two.clone()))));
        put("people-home-14-serena", home(kindle(14, Some(active(&two, 1)))));
        put("people-home-3", home(kindle(3, Some(two.clone()))));
        put("people-home-1", home(kindle(1, Some(two.clone()))));
        let mut banded = kindle(14, Some(two.clone()));
        banded.gate = Some(Gate::NoLipc);
        put("people-home-14-gate", home(banded));
        let mut answered = kindle(14, Some(two.clone()));
        answered.notice = Some(home_page::Notice::Missing);
        put("people-home-14-band", home(answered));
        let mut long_title = kindle(14, Some(active(&six, 4)));
        long_title.books[0].title = "The Life and Opinions of Tristram Shandy, Gentleman, in nine volumes".into();
        long_title.books[0].owner = Some("5".into());
        put("people-home-long-names", home(long_title));
        // The empty Home of a reader without books (and no shared ones), with
        // and without the catalog, and with a book on its way to them.
        put("people-home-empty", home(nothing_shared(kindle(14, Some(active(&three, 2))))));
        let mut no_catalog = nothing_shared(kindle(14, Some(active(&three, 2))));
        no_catalog.catalog = false;
        put("people-home-empty-no-catalog", home(no_catalog));
        let mut arriving = nothing_shared(kindle(14, Some(active(&three, 2))));
        arriving.pending.push(pending("Menzogna e sortilegio", Some("3")));
        put("people-home-empty-on-the-way", home(arriving));

        // People.
        let who = |count: usize, people: People| at(kindle(count, Some(people)), View::Who, Shelf::Mine, Sort::Recent, 1);
        put("people-who-2", home(who(14, two.clone())));
        put("people-who-2-serena", home(who(14, active(&two, 1))));
        put("people-who-3", home(who(14, three.clone())));
        put("people-who-6", home(who(14, six.clone())));
        put("people-who-6-no-quote", home(who(14, active(&six, 3))));
        let mut gated = who(14, six.clone());
        gated.gate = Some(Gate::Paused);
        put("people-who-6-gate", home(gated));
        let mut refused = who(14, three.clone());
        refused.notice = Some(home_page::Notice::NoReader);
        put("people-who-3-band", home(refused));
        let mut shared_only = who(14, two.clone());
        for book in &mut shared_only.books {
            book.owner = None;
        }
        put("people-who-2-all-shared", home(shared_only));

        // The Library: each tab, each order, a later page, the arrows.
        let lib = |count: usize, people: People, shelf: Shelf, sort: Sort, page: usize| {
            at(kindle(count, Some(people)), View::Library, shelf, sort, page)
        };
        put("people-library-mine", home(lib(14, two.clone(), Shelf::Mine, Sort::Recent, 1)));
        put("people-library-serena", home(lib(14, two.clone(), Shelf::Reader("2".into()), Sort::Recent, 1)));
        put("people-library-all", home(lib(14, two.clone(), Shelf::All, Sort::Recent, 1)));
        put("people-library-all-title", home(lib(14, two.clone(), Shelf::All, Sort::Title, 1)));
        put("people-library-all-author", home(lib(14, two.clone(), Shelf::All, Sort::Author, 1)));
        put("people-library-all-40-page-2", home(lib(40, two.clone(), Shelf::All, Sort::Title, 2)));
        put("people-library-all-60-page-3", home(lib(60, two.clone(), Shelf::All, Sort::Recent, 3)));
        put("people-library-six-readers", home(lib(14, six.clone(), Shelf::Reader("4".into()), Sort::Author, 1)));
        put(
            "people-library-empty-tab",
            home(nothing_shared(lib(14, three.clone(), Shelf::Reader("3".into()), Sort::Recent, 1))),
        );
        let mut gated = lib(40, two.clone(), Shelf::All, Sort::Recent, 1);
        gated.gate = Some(Gate::NoLipc);
        put("people-library-all-40-gate", home(gated));
        let mut no_catalog = lib(14, two.clone(), Shelf::All, Sort::Recent, 1);
        no_catalog.catalog = false;
        put("people-library-all-no-catalog", home(no_catalog));

        // More.
        put("people-more", home(at(kindle(14, Some(two.clone())), View::More, Shelf::Mine, Sort::Recent, 1)));
        let mut full = at(kindle(14, Some(two.clone())), View::More, Shelf::Mine, Sort::Recent, 1);
        full.links = (1..=6)
            .map(|n| {
                crate::config::HomeLink::plain(
                    n,
                    &format!("Link number {n}"),
                    &format!("https://kb{n}.example.org/"),
                )
            })
            .collect();
        full.paused = true;
        put("people-more-six-links", home(full));

        // The catalog: the personal front, the list, and the book page in its
        // three ownerships (the book is on this Kindle, read to 34%).
        let f = facts();
        let cat = |people: &People| -> PageModel {
            let mut m = kindle(14, Some(people.clone()));
            let mut open = book_view(ID, "A Lantern for the Drowned");
            open.progress = Some(34.0);
            open.last_read = Some((NOW - 86_400) as u64);
            m.books.push(open);
            m
        };
        let m = cat(&two);
        put("people-front-reader", render_screen(&m, &f, &params(""), &screen(fixture!("front-reader.json"))));
        put("people-list-foryou", render_screen(&m, &f, &params("k=foryou"), &screen(fixture!("list-foryou.json"))));
        let p = params(&format!("k=book:{ID}"));
        for (name, body) in [
            ("people-book-mine", fixture!("book-on-device-mine.json")),
            ("people-book-theirs", fixture!("book-on-device-theirs.json")),
            ("people-book-shared", fixture!("book-on-device-shared.json")),
        ] {
            put(name, render_screen(&m, &f, &p, &screen(body)));
        }
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let from_library = params(&format!("k=book:{ID}&b=lib:all.title&bp=2&n=busy"));
        put("people-book-theirs-from-library-band", render_screen(&m, &f, &from_library, &theirs));
        let mut named: serde_json::Value = serde_json::from_str(fixture!("book-on-device-theirs.json")).unwrap();
        named["reader"] = serde_json::json!({"id": "4", "name": "Maria Antonietta Rossini"});
        let long_name = cat(&active(&six, 4));
        put("people-book-theirs-long-name", render_screen(&long_name, &f, &p, &screen(&named.to_string())));
        // Not here: on its way, with `Make it mine` alone, then with
        // `Check again` beside it once the refreshes are used up.
        let away = kindle(14, Some(two.clone()));
        put("people-book-theirs-on-the-way", render_screen(&away, &f, &p, &theirs));
        let still = params(&format!("k=book:{ID}&r=9&n=busy"));
        put("people-book-theirs-still-band", render_screen(&away, &f, &still, &theirs));
        // Not enough room: the link leads to everybody's books.
        let none = screen(fixture!("book-none.json"));
        let Screen::Book(none_book) = &none else { panic!() };
        let mut tight = away.clone();
        tight.free_bytes = Some(f.min_free + none_book.size_bytes.unwrap() - 1);
        put("people-book-no-room", render_screen(&tight, &f, &params_for(&none), &none));

        // In full screen: Home, the Library, More and Who's reading, without
        // People and with them, each at its fullest and with a band; then the
        // catalog pages that carry the chip.
        let full = |m: PageModel| in_frame(&m, Frame::Full);
        let gated = |mut m: PageModel| -> PageModel {
            m.gate = Some(Gate::NoLipc);
            m
        };
        for (name, m) in [
            ("home", kindle(14, None)),
            ("library", at(kindle(40, None), View::Library, Shelf::Mine, Sort::Recent, 1)),
            ("more", at(kindle(14, None), View::More, Shelf::Mine, Sort::Recent, 1)),
            ("people-home-14", kindle(14, Some(two.clone()))),
            ("people-home-3", kindle(3, Some(two.clone()))),
            ("people-home-1", kindle(1, Some(two.clone()))),
            ("people-library-mine", lib(14, two.clone(), Shelf::Mine, Sort::Recent, 1)),
            ("people-library-all-40", lib(40, two.clone(), Shelf::All, Sort::Recent, 1)),
            ("people-more", at(kindle(14, Some(two.clone())), View::More, Shelf::Mine, Sort::Recent, 1)),
            ("people-who-2", who(14, two.clone())),
            ("people-who-6", who(14, six.clone())),
        ] {
            put(&format!("full-{name}"), home(full(m.clone())));
            put(&format!("full-{name}-band"), home(full(gated(m))));
        }
        put("full-people-home-status-bar", home(in_frame(&kindle(14, Some(two.clone())), Frame::Bar)));
        let m = full(cat(&two));
        put("full-people-front-reader", render_screen(&m, &f, &params(""), &screen(fixture!("front-reader.json"))));
        let mut long = book(fixture!("book-on-device-theirs.json"));
        long.blurb = long_blurb();
        let long = Screen::Book(Box::new(long));
        put("full-people-book-theirs", render_screen(&m, &f, &p, &long));
        let banded = params(&format!("k=book:{ID}&n=busy"));
        put("full-people-book-theirs-band", render_screen(&m, &f, &banded, &long));
    }

    /// Writes the pages of reader positions to `$CATALOG_PAGES_DIR`, next to
    /// the People ones, as `positions-*.html`: one Kindle with four readers,
    /// seen by Serena (her own book in the hero, a book of Nicola's she has
    /// started on the shelf) and by Nicola (the same book at his percent),
    /// Serena's Library tab and the tab of all, People (Nicola and Elmer are
    /// both in Stoner), and the catalog page of a book of Serena's that
    /// Nicola has started.
    #[test]
    fn write_the_reader_positions_pages_for_the_screenshots() {
        let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let put = |name: &str, page: String| {
            assert!(!page.contains('"'), "{name}");
            std::fs::write(dir.join(format!("{name}.html")), page).unwrap();
        };
        let mut nicola = reader("1", "Nicola");
        nicola.streak_days = Some(3);
        nicola.week_minutes = Some(95);
        nicola.finished_year = Some(4);
        nicola.quote = Some(Quote {
            text: "He had come to that moment in his age when there occurred to him, with increasing \
                   intensity, a question of such overwhelming simplicity that he had no means to face it."
                .into(),
            title: "Stoner".into(),
        });
        let mut serena = reader("2", "Serena");
        serena.streak_days = Some(12);
        serena.week_minutes = Some(240);
        serena.finished_year = Some(11);
        let mut elmer = reader("3", "Elmer");
        elmer.week_minutes = Some(35);
        let readers = vec![nicola, serena, elmer, reader("4", "Egon")];
        // The Kindle in the hands of the reader at `active`. The numbers of
        // `SHELF` are each book's one value: its owner's own, and everybody's
        // in a shared book nobody holds. On top of them Serena has started
        // Nicola's Il nome della rosa (he is at 61%, she at 18%), Elmer his
        // Stoner (34% and 9%), and Nicola Serena's Open book (34% and 9%).
        let kindle = |active: usize| -> PageModel {
            let mut m = model_with(shelf_books(14));
            m.version = "0.7.0+abc1234".into();
            for book in &mut m.books {
                let whose: Vec<&str> = match (book.owner.as_deref(), book.progress) {
                    (_, None) => vec![],
                    (Some(owner), Some(_)) => vec![owner],
                    (None, Some(_)) => readers.iter().map(|reader| reader.id.as_str()).collect(),
                };
                book.places = Some(
                    whose
                        .into_iter()
                        .map(|reader| Place {
                            reader: reader.to_string(),
                            progress: book.progress,
                            last_read: book.last_read,
                        })
                        .collect(),
                );
            }
            let mut start = |index: usize, place: Place| {
                m.books[index].places.as_mut().unwrap().push(place);
            };
            start(0, place("3", Some(9.0), 0));
            start(1, place("2", Some(18.0), 2));
            let mut open = book_view(ID, "A Lantern for the Drowned");
            open.author = Some("Ilse Varga".into());
            open.owner = Some("2".into());
            open.places = Some(vec![place("2", Some(34.0), 1), place("1", Some(9.0), 4)]);
            m.books.push(open);
            m.people = Some(People {
                readers: readers.clone(),
                active,
            });
            m
        };
        let at = |mut m: PageModel, view: View, shelf: Shelf| -> PageModel {
            m.view = view;
            m.shelf = shelf;
            m
        };
        let home = |m: PageModel| home_page::render(&m);

        put("positions-home-serena", home(kindle(1)));
        put("positions-home-nicola", home(kindle(0)));
        put("positions-library-serena", home(at(kindle(1), View::Library, Shelf::Mine)));
        put("positions-library-all", home(at(kindle(1), View::Library, Shelf::All)));
        // Serena's tab as Nicola sees it: her shelf, his numbers.
        put(
            "positions-library-serena-seen-by-nicola",
            home(at(kindle(0), View::Library, Shelf::Reader("2".into()))),
        );
        put("positions-who-4", home(at(kindle(0), View::Who, Shelf::Mine)));
        // A Kindle with few books: the started book is a row under the hero.
        let mut few = kindle(1);
        few.books.truncate(5);
        put("positions-home-serena-rows", home(few));
        // A reader whose one book here is somebody else's.
        let mut one = kindle(2);
        one.books.truncate(1);
        put("positions-home-one-started", home(one));
        let theirs = screen(fixture!("book-on-device-theirs.json"));
        let p = params(&format!("k=book:{ID}&b=lib"));
        put("positions-book-theirs-started", render_screen(&kindle(0), &facts(), &p, &theirs));
    }

    #[test]
    fn notes_the_confirmation_waiting_and_a_problem_match_the_checked_in_snapshots() {
        let m = snapshot_model();
        snapshot("text", &render_screen(&m, &facts(), &params("k=notes"), &screen(fixture!("text-notes.json"))));
        let open = screen(fixture!("book-on-device.json"));
        let p = params(&format!("k=book:{ID}&c=rm"));
        snapshot("confirm", &render_screen(&m, &facts(), &p, &open));
        snapshot("waiting", &render_waiting(&m, &params("k=new&w=1")));
        snapshot("problem", &render_problem(&m, &params("k=new"), Problem::Offline));
    }
}
