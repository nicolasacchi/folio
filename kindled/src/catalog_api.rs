//! The Folio catalog API as kindled reads it: the answer types, lenient but
//! length-capped parsing, the validators every key and id passes before it
//! reaches a page, the strict query encoder and the classification of the
//! server's refusals.
//!
//! Nothing here does I/O. The shapes are the ones in `fixtures/catalog/`
//! (DESIGN.md section 7): unknown keys are ignored, a missing or mistyped
//! field makes the whole answer unreadable, and every string is capped and
//! stripped of control characters before use, because the answer comes from
//! the network and the daemon runs as root.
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

use serde::Deserialize;
use serde_json::Value;

/// The contract version this build reads.
pub const CONTRACT_V: u64 = 1;
/// A screen answer is never read past this size.
pub const MAX_ANSWER: usize = 64 * 1024;
/// A cover is never read past this size.
pub const MAX_COVER: usize = 256 * 1024;
/// A search term is cut to this many bytes.
pub const MAX_Q_BYTES: usize = 80;
/// Rows on one list page: what a page in full screen draws, and what it asks
/// the server for (`rows`).
pub const MAX_ROWS: usize = 9;
/// Rows a page in the stock browser window draws, whatever was sent.
pub const STOCK_ROWS: usize = 8;
/// Book rows over all sections of the front, in full screen.
pub const MAX_FRONT_ROWS: usize = 6;
/// Book rows of the front in the stock browser window.
pub const STOCK_FRONT_ROWS: usize = 5;
/// Characters of a book's description, in full screen.
pub const MAX_BLURB: usize = 900;
/// Characters of a book's description in the stock browser window.
pub const STOCK_BLURB: usize = 600;
/// Sections of the front.
pub const MAX_SECTIONS: usize = 2;
/// Items on one text page.
pub const MAX_ITEMS: usize = 4;
/// Whose notes can be chosen: everybody's, and each reader's.
pub const MAX_CHOICE: usize = crate::api::MAX_READERS.saturating_add(1);
/// Cells of a grid.
pub const MAX_CELLS: usize = 27;
/// Browse links of the front.
pub const MAX_NAV: usize = 6;
/// Links of a book page.
pub const MAX_LINKS: usize = 3;
/// `[text, is_hit]` pairs of a snippet.
pub const MAX_PAIRS: usize = 16;

// ---- the answer types -----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub k: String,
    pub label: String,
}

/// A row's state as the server sees it; kindled's local truth overrides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    None,
    Queued,
    OnDevice,
    Removing,
    Failed,
    Unsendable,
}

impl RowState {
    /// An unknown word is `None`.
    fn from_word(word: &str) -> RowState {
        match word {
            "queued" => RowState::Queued,
            "on_device" => RowState::OnDevice,
            "removing" => RowState::Removing,
            "failed" => RowState::Failed,
            "unsendable" => RowState::Unsendable,
            _ => RowState::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookRow {
    pub id: String,
    pub title: String,
    pub sub: String,
    pub state: RowState,
    pub snippet: Option<Vec<(String, bool)>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavRow {
    pub k: String,
    pub label: String,
    pub meta: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Book(BookRow),
    Nav(NavRow),
}

/// What every screen carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub key: String,
    pub title: String,
    pub meta: Option<String>,
    pub up: Option<Link>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: String,
    pub more: Option<Link>,
    pub rows: Vec<BookRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Front {
    pub head: Head,
    pub fulltext: bool,
    pub sections: Vec<Section>,
    pub nav: Vec<Link>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    pub k: Option<String>,
    pub label: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grid {
    pub head: Head,
    pub cells: Vec<Cell>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    pub head: Head,
    pub page: usize,
    pub pages: usize,
    pub total: u64,
    pub empty: Option<String>,
    pub rows: Vec<Row>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    None,
    Converting,
    Preparing,
    Ready,
    OnDevice,
    Removing,
    Failed,
    Unsendable,
    /// A word of a newer server: treated as `None` without a button.
    Unknown,
}

impl DeliveryState {
    fn from_word(word: &str) -> DeliveryState {
        match word {
            "none" => DeliveryState::None,
            "converting" => DeliveryState::Converting,
            "preparing" => DeliveryState::Preparing,
            "ready" => DeliveryState::Ready,
            "on_device" => DeliveryState::OnDevice,
            "removing" => DeliveryState::Removing,
            "failed" => DeliveryState::Failed,
            "unsendable" => DeliveryState::Unsendable,
            _ => DeliveryState::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Drm,
    External,
    NoSource,
    /// Any other word (read like `NoSource`).
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub state: DeliveryState,
    pub reason: Option<Reason>,
    pub needs_conversion: bool,
    pub can_send: bool,
    pub can_retry: bool,
    pub can_remove: bool,
    pub can_keep: bool,
    /// `Make it mine`: the reader asking may take this Kindle's copy over.
    /// False from a server without reader profiles.
    pub can_claim: bool,
}

/// The reader a book belongs to on this Kindle, as the server names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookReader {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverRef {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookScreen {
    pub head: Head,
    pub id: String,
    pub by: String,
    pub size_bytes: Option<u64>,
    pub blurb: String,
    pub cover: Option<CoverRef>,
    pub delivery: Delivery,
    pub device_paused: bool,
    pub device_removals: Option<bool>,
    /// The owner of this Kindle's copy; `None` for no copy, a shared book and
    /// a server without reader profiles.
    pub reader: Option<BookReader>,
    pub links: Vec<Link>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    Highlight,
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteItem {
    pub kind: NoteKind,
    pub quote: Option<String>,
    pub note: Option<String>,
    pub source: Option<String>,
    pub book: Option<String>,
    pub place: Option<String>,
    pub when: Option<i64>,
    /// The name of the reader who made it; `None` for nobody Folio names,
    /// and from a server that does not say.
    pub who: Option<String>,
}

/// One tab of the choice over a notes page: everybody's notes, or a reader's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub k: String,
    pub label: String,
    pub count: u64,
    /// These are the ones the page lists.
    pub on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub head: Head,
    pub page: usize,
    pub pages: usize,
    pub total: u64,
    pub empty: Option<String>,
    /// Empty where there is nothing to choose, and from a server that does
    /// not offer it.
    pub choice: Vec<Choice>,
    pub items: Vec<NoteItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    Front(Front),
    Grid(Grid),
    List(List),
    Book(Box<BookScreen>),
    Text(Text),
}

impl Screen {
    #[cfg(test)]
    pub fn head(&self) -> &Head {
        match self {
            Screen::Front(front) => &front.head,
            Screen::Grid(grid) => &grid.head,
            Screen::List(list) => &list.head,
            Screen::Book(book) => &book.head,
            Screen::Text(text) => &text.head,
        }
    }

    /// Every book id this screen names (they become sendable).
    pub fn book_ids(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        match self {
            Screen::Front(front) => {
                for section in &front.sections {
                    for row in &section.rows {
                        out.push((row.id.clone(), row.title.clone()));
                    }
                }
            }
            Screen::List(list) => {
                for row in &list.rows {
                    if let Row::Book(row) = row {
                        out.push((row.id.clone(), row.title.clone()));
                    }
                }
            }
            Screen::Book(book) => out.push((book.id.clone(), book.head.title.clone())),
            Screen::Grid(_) | Screen::Text(_) => {}
        }
        out
    }
}

// ---- why an answer is not a screen ------------------------------------------------

/// What the person is told when a read fails (DESIGN.md section 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// No Wi-Fi, or Folio does not answer.
    Offline,
    /// Rate limited, 5xx, 503, or the worker's own budget.
    Busy,
    /// 401.
    Unauthorized,
    /// 404 `catalog_off`.
    CatalogOff,
    /// 404 `notes_off`.
    NotesOff,
    /// 404 `not_found`.
    NotFound,
    /// A 404 without a known code: a Folio without the catalog.
    NoCatalog,
    /// `v` is not 1.
    Newer,
    /// Not JSON, oversized, unknown screen, a missing field.
    Unreadable,
}

/// A catalog answer body, parsed once: a mutation's answer is read for its
/// `ok`, its `error` code and its `Retry-After` rule from this one value.
pub struct Reply(Option<Value>);

impl Reply {
    /// Not JSON, or over the catalog answer cap: nothing in it counts.
    pub fn parse(body: &[u8]) -> Reply {
        if body.len() > MAX_ANSWER {
            return Reply(None);
        }
        Reply(serde_json::from_slice(body).ok())
    }

    /// `ok: true` is all kindled needs from a 2xx answer to a mutation.
    pub fn confirms(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|value| value.get("ok") == Some(&Value::Bool(true)))
    }

    /// The `error` code, when there is one.
    pub fn error_code(&self) -> Option<String> {
        self.0.as_ref()?.get("error")?.as_str().map(str::to_string)
    }

    /// Does this refusal carry a `Retry-After` kindled must honour? Only a
    /// rate limit, an uncoded 429 and a 503; a cap resets at midnight and
    /// must never freeze browsing.
    pub fn honours_retry_after(&self, status: i32) -> bool {
        match self.error_code().as_deref() {
            Some("rate_limited") | Some("database busy") => true,
            Some("send_cap") | Some("queue_full") => false,
            Some(_) => status == 503,
            None => status == 429 || status == 503,
        }
    }
}

/// The `error` code of a JSON body, when there is one.
pub fn error_code(body: &[u8]) -> Option<String> {
    Reply::parse(body).error_code()
}

/// A non-2xx answer to a read. The `error` code first, the status second.
pub fn classify_read_failure(status: i32, body: &[u8]) -> Problem {
    match error_code(body).as_deref() {
        Some("catalog_off") => Problem::CatalogOff,
        Some("notes_off") => Problem::NotesOff,
        Some("not_found") => Problem::NotFound,
        Some("rate_limited") => Problem::Busy,
        Some("unauthorized") => Problem::Unauthorized,
        Some("database busy") => Problem::Busy,
        _ => match status {
            401 => Problem::Unauthorized,
            404 => Problem::NoCatalog,
            429 | 503 => Problem::Busy,
            500..=599 => Problem::Busy,
            _ => Problem::Unreadable,
        },
    }
}

/// `Reply::honours_retry_after` on a raw body.
#[cfg(test)]
pub fn honours_retry_after(status: i32, body: &[u8]) -> bool {
    Reply::parse(body).honours_retry_after(status)
}

// ---- parsing ----------------------------------------------------------------------

/// Control characters become spaces, and at most `max` characters are kept.
pub fn clean(text: &str, max: usize) -> String {
    text.chars()
        .take(max)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn clean_opt(text: Option<String>, max: usize) -> Option<String> {
    text.map(|text| clean(&text, max))
}

#[derive(Deserialize)]
struct RawLink {
    k: String,
    label: String,
}

#[derive(Deserialize)]
struct RawHead {
    key: String,
    title: String,
    #[serde(default)]
    meta: Option<String>,
    #[serde(default)]
    up: Option<RawLink>,
}

#[derive(Deserialize)]
struct RawBookRow {
    id: String,
    title: String,
    #[serde(default)]
    sub: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    snippet: Option<Vec<(String, bool)>>,
}

#[derive(Deserialize)]
struct RawNavRow {
    k: String,
    label: String,
    #[serde(default)]
    meta: Option<String>,
}

#[derive(Deserialize)]
struct RawSection {
    title: String,
    #[serde(default)]
    more: Option<RawLink>,
    rows: Vec<Value>,
}

#[derive(Deserialize)]
struct RawFront {
    #[serde(flatten)]
    head: RawHead,
    #[serde(default)]
    fulltext: bool,
    sections: Vec<RawSection>,
    nav: Vec<RawLink>,
}

#[derive(Deserialize)]
struct RawCell {
    #[serde(default)]
    k: Option<String>,
    label: String,
    #[serde(default)]
    count: u64,
}

#[derive(Deserialize)]
struct RawGrid {
    #[serde(flatten)]
    head: RawHead,
    cells: Vec<RawCell>,
}

#[derive(Deserialize)]
struct RawList {
    #[serde(flatten)]
    head: RawHead,
    page: u64,
    pages: u64,
    total: u64,
    #[serde(default)]
    empty: Option<String>,
    rows: Vec<Value>,
}

#[derive(Deserialize)]
struct RawDelivery {
    state: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    needs_conversion: bool,
    #[serde(default)]
    can_send: bool,
    #[serde(default)]
    can_retry: bool,
    #[serde(default)]
    can_remove: bool,
    #[serde(default)]
    can_keep: bool,
    /// Read leniently, like every member reader profiles added: anything
    /// but `true` means there is nothing to claim, and the book is still
    /// read.
    #[serde(default)]
    can_claim: Value,
}

#[derive(Deserialize)]
struct RawDevice {
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    removals: Option<bool>,
}

#[derive(Deserialize)]
struct RawCover {
    sha256: String,
    size: u64,
}

#[derive(Deserialize)]
struct RawBook {
    #[serde(flatten)]
    head: RawHead,
    id: String,
    by: String,
    #[serde(default)]
    size_bytes: Option<u64>,
    #[serde(default)]
    blurb: String,
    #[serde(default)]
    cover: Option<RawCover>,
    delivery: RawDelivery,
    device: RawDevice,
    /// Read leniently (`book_reader`): a member added later, so its shape
    /// must never make the book unreadable.
    #[serde(default)]
    reader: Value,
    #[serde(default)]
    links: Vec<RawLink>,
}

#[derive(Deserialize)]
struct RawItem {
    kind: String,
    #[serde(default)]
    quote: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    book: Option<String>,
    #[serde(default, rename = "where")]
    place: Option<String>,
    #[serde(default)]
    when: Option<i64>,
    /// Read leniently, like every member reader profiles added: anything
    /// but a name is nobody, and the item is still read.
    #[serde(default)]
    who: Value,
}

#[derive(Deserialize)]
struct RawText {
    #[serde(flatten)]
    head: RawHead,
    page: u64,
    pages: u64,
    total: u64,
    #[serde(default)]
    empty: Option<String>,
    /// Read leniently (`choice`), so its shape never makes the notes
    /// unreadable.
    #[serde(default)]
    choice: Value,
    items: Vec<RawItem>,
}

fn link(raw: RawLink) -> Option<Link> {
    valid_key(&raw.k).then(|| Link {
        k: raw.k,
        label: clean(&raw.label, 120),
    })
}

fn head(raw: RawHead) -> Head {
    Head {
        key: clean(&raw.key, 64),
        title: clean(&raw.title, 200),
        meta: clean_opt(raw.meta, 120),
        up: raw.up.and_then(link),
    }
}

fn snippet(pairs: Option<Vec<(String, bool)>>) -> Option<Vec<(String, bool)>> {
    pairs.map(|pairs| {
        let mut left = 240usize;
        let mut out = Vec::new();
        for (text, hit) in pairs.into_iter().take(MAX_PAIRS) {
            let text = clean(&text, left);
            left = left.saturating_sub(text.chars().count());
            out.push((text, hit));
        }
        out
    })
}

fn book_row(value: &Value) -> Option<BookRow> {
    let raw: RawBookRow = serde_json::from_value(value.clone()).ok()?;
    valid_book_id(&raw.id).then(|| BookRow {
        id: raw.id,
        title: clean(&raw.title, 200),
        sub: clean(&raw.sub, 200),
        state: RowState::from_word(&raw.state),
        snippet: snippet(raw.snippet),
    })
}

fn nav_row(value: &Value) -> Option<NavRow> {
    let raw: RawNavRow = serde_json::from_value(value.clone()).ok()?;
    valid_key(&raw.k).then(|| NavRow {
        k: raw.k,
        label: clean(&raw.label, 120),
        meta: clean_opt(raw.meta, 120),
    })
}

/// A list row by its `t`; a row of a kind this build does not know is left out.
fn row(value: &Value) -> Option<Row> {
    match value.get("t").and_then(Value::as_str) {
        Some("book") => book_row(value).map(Row::Book),
        Some("nav") => nav_row(value).map(Row::Nav),
        _ => None,
    }
}

/// `{id, name}` with a real reader id and a name; anything else is nobody.
fn book_reader(value: &Value) -> Option<BookReader> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| crate::api::valid_reader_id(id))?;
    let name = crate::api::clean_text(
        value.get("name").and_then(Value::as_str)?,
        crate::api::MAX_READER_NAME,
    );
    (!name.is_empty()).then(|| BookReader {
        id: id.to_string(),
        name,
    })
}

fn count(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn front(value: Value) -> Result<Screen, Problem> {
    let raw: RawFront = serde_json::from_value(value).map_err(|_| Problem::Unreadable)?;
    let mut left = MAX_FRONT_ROWS;
    let mut sections = Vec::new();
    for section in raw.sections.into_iter().take(MAX_SECTIONS) {
        let rows: Vec<BookRow> = section
            .rows
            .iter()
            .filter_map(book_row)
            .take(left)
            .collect();
        left = left.saturating_sub(rows.len());
        if rows.is_empty() {
            continue;
        }
        sections.push(Section {
            title: clean(&section.title, 120),
            more: section.more.and_then(link),
            rows,
        });
    }
    Ok(Screen::Front(Front {
        head: head(raw.head),
        fulltext: raw.fulltext,
        sections,
        nav: raw
            .nav
            .into_iter()
            .filter_map(link)
            .take(MAX_NAV)
            .collect(),
    }))
}

fn grid(value: Value) -> Result<Screen, Problem> {
    let raw: RawGrid = serde_json::from_value(value).map_err(|_| Problem::Unreadable)?;
    Ok(Screen::Grid(Grid {
        head: head(raw.head),
        cells: raw
            .cells
            .into_iter()
            .take(MAX_CELLS)
            .map(|cell| Cell {
                k: cell.k.filter(|k| valid_key(k)),
                label: clean(&cell.label, 8),
                count: cell.count,
            })
            .collect(),
    }))
}

fn list(value: Value) -> Result<Screen, Problem> {
    let raw: RawList = serde_json::from_value(value).map_err(|_| Problem::Unreadable)?;
    Ok(Screen::List(List {
        head: head(raw.head),
        page: count(raw.page).clamp(1, 999),
        pages: count(raw.pages).clamp(1, 999),
        total: raw.total,
        empty: clean_opt(raw.empty, 160),
        rows: raw.rows.iter().filter_map(row).take(MAX_ROWS).collect(),
    }))
}

fn book(value: Value) -> Result<Screen, Problem> {
    let raw: RawBook = serde_json::from_value(value).map_err(|_| Problem::Unreadable)?;
    if !valid_book_id(&raw.id) {
        return Err(Problem::Unreadable);
    }
    let reason = raw.delivery.reason.as_deref().map(|word| match word {
        "drm" => Reason::Drm,
        "external" => Reason::External,
        "no_source" => Reason::NoSource,
        _ => Reason::Other,
    });
    Ok(Screen::Book(Box::new(BookScreen {
        head: head(raw.head),
        id: raw.id,
        by: clean(&raw.by, 200),
        size_bytes: raw.size_bytes,
        blurb: clean(&raw.blurb, MAX_BLURB),
        cover: raw
            .cover
            .filter(|cover| crate::home_page::valid_sha(&cover.sha256))
            .map(|cover| CoverRef {
                sha256: cover.sha256,
                size: cover.size,
            }),
        delivery: Delivery {
            state: DeliveryState::from_word(&raw.delivery.state),
            reason,
            needs_conversion: raw.delivery.needs_conversion,
            can_send: raw.delivery.can_send,
            can_retry: raw.delivery.can_retry,
            can_remove: raw.delivery.can_remove,
            can_keep: raw.delivery.can_keep,
            can_claim: matches!(raw.delivery.can_claim, Value::Bool(true)),
        },
        device_paused: raw.device.paused,
        device_removals: raw.device.removals,
        reader: book_reader(&raw.reader),
        links: raw
            .links
            .into_iter()
            .filter_map(link)
            .take(MAX_LINKS)
            .collect(),
    })))
}

/// The tabs of a choice; one without a key kindled accepts or without a
/// label is left out, and anything but a list is no choice.
fn choice(value: &Value) -> Vec<Choice> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let k = entry
                .get("k")
                .and_then(Value::as_str)
                .filter(|k| valid_key(k))?;
            let label = crate::api::clean_text(
                entry.get("label").and_then(Value::as_str)?,
                crate::api::MAX_READER_NAME,
            );
            (!label.is_empty()).then(|| Choice {
                k: k.to_string(),
                label,
                count: entry.get("count").and_then(Value::as_u64).unwrap_or(0),
                on: entry.get("on") == Some(&Value::Bool(true)),
            })
        })
        .take(MAX_CHOICE)
        .collect()
}

fn text(value: Value) -> Result<Screen, Problem> {
    let raw: RawText = serde_json::from_value(value).map_err(|_| Problem::Unreadable)?;
    let items = raw
        .items
        .into_iter()
        .take(MAX_ITEMS)
        .map(|item| NoteItem {
            kind: if item.kind == "note" {
                NoteKind::Note
            } else {
                NoteKind::Highlight
            },
            quote: clean_opt(item.quote, 400),
            note: clean_opt(item.note, 200),
            source: clean_opt(item.source, 200),
            book: item.book.filter(|id| valid_book_id(id)),
            place: clean_opt(item.place, 60),
            when: item.when,
            who: item
                .who
                .as_str()
                .map(|name| crate::api::clean_text(name, crate::api::MAX_READER_NAME))
                .filter(|name| !name.is_empty()),
        })
        .collect();
    Ok(Screen::Text(Text {
        head: head(raw.head),
        page: count(raw.page).clamp(1, 999),
        pages: count(raw.pages).clamp(1, 999),
        total: raw.total,
        empty: clean_opt(raw.empty, 160),
        choice: choice(&raw.choice),
        items,
    }))
}

/// The body of a 2xx answer to a screen request.
pub fn parse_screen(body: &[u8]) -> Result<Screen, Problem> {
    if body.len() > MAX_ANSWER {
        return Err(Problem::Unreadable);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| Problem::Unreadable)?;
    match value.get("v").and_then(Value::as_u64) {
        Some(CONTRACT_V) => {}
        Some(_) => return Err(Problem::Newer),
        None => return Err(Problem::Unreadable),
    }
    if value.get("ok") != Some(&Value::Bool(true)) {
        return Err(Problem::Unreadable);
    }
    match value.get("screen").and_then(Value::as_str) {
        Some("front") => front(value),
        Some("grid") => grid(value),
        Some("list") => list(value),
        Some("book") => book(value),
        Some("text") => text(value),
        _ => Err(Problem::Unreadable),
    }
}

/// `Reply::confirms` on a raw body.
#[cfg(test)]
pub fn confirms(body: &[u8]) -> bool {
    Reply::parse(body).confirms()
}

// ---- validators and encoders ------------------------------------------------------

/// A screen key: `^[a-z]+(:[a-z0-9._]{1,40})?$`, at most 64 bytes.
pub fn valid_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 64 {
        return false;
    }
    let (word, rest) = match key.split_once(':') {
        Some((word, rest)) => (word, Some(rest)),
        None => (key, None),
    };
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    match rest {
        None => true,
        Some(rest) => {
            (1..=40).contains(&rest.len())
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_')
        }
    }
}

/// A book's public id: exactly 20 lower-case hex characters.
pub fn valid_book_id(id: &str) -> bool {
    id.len() == 20
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The id of a `book:<id>` key (kept for the tests of the key rules).
#[cfg(test)]
pub fn book_key_id(key: &str) -> Option<&str> {
    key.strip_prefix("book:").filter(|id| valid_book_id(id))
}

/// Keys whose `q` goes to the server.
pub fn takes_query(key: &str) -> bool {
    key == "search" || key == "fulltext"
}

/// A search term as the page accepts it: control characters removed,
/// trimmed, at most 80 bytes, cut at a character boundary.
pub fn clean_query(text: &str) -> String {
    let stripped: String = text.chars().filter(|c| !c.is_control()).collect();
    let mut out = String::new();
    for c in stripped.trim().chars() {
        if out.len().saturating_add(c.len_utf8()) > MAX_Q_BYTES {
            break;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// Strict percent-encoding: only `A-Z a-z 0-9 - _ . ~` pass unencoded.
pub fn encode_query(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(
                HEX.get(usize::from(byte >> 4)).copied().unwrap_or(b'0'),
            ));
            out.push(char::from(
                HEX.get(usize::from(byte & 0x0f)).copied().unwrap_or(b'0'),
            ));
        }
    }
    out
}

/// The server path of a screen request. `tall`: the page fills the screen
/// and has room for `MAX_ROWS` rows. A server that does not know `rows`
/// ignores it; a request without it is answered for the stock window.
pub fn screen_path(key: &str, page: usize, query: &str, tall: bool) -> String {
    let mut path = format!(
        "/api/v1/catalog/screen?k={}&p={}",
        encode_query(key),
        page.clamp(1, 999)
    );
    if takes_query(key) {
        path.push_str("&q=");
        path.push_str(&encode_query(query));
    }
    if tall {
        path.push_str(&format!("&rows={MAX_ROWS}"));
    }
    path
}

/// `screen_path` for the reader who is using the Kindle. A notes page is
/// asked for with the choice of whose notes it lists (`choice=1`): with a
/// reader there are the tabs to draw it. A server that does not know `choice`
/// ignores it and lists everybody's.
pub fn screen_path_as(key: &str, page: usize, query: &str, tall: bool, reader: &str) -> String {
    let mut path = with_reader(screen_path(key, page, query, tall), reader);
    let notes = key == "notes" || key.starts_with("notes:");
    if notes && crate::api::valid_reader_id(reader) {
        path.push_str("&choice=1");
    }
    path
}

pub fn cover_path(id: &str) -> String {
    format!("/api/v1/catalog/books/{id}/cover")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutKind {
    Send,
    Remove,
    Keep,
    /// `Make it mine`: this Kindle's copy becomes the asking reader's.
    Claim,
}

pub fn mutation_path(kind: MutKind, id: &str) -> String {
    let tail = match kind {
        MutKind::Send => "delivery",
        MutKind::Remove => "eviction",
        MutKind::Keep => "eviction/cancel",
        MutKind::Claim => "reader",
    };
    format!("/api/v1/catalog/books/{id}/{tail}")
}

/// `path` with `u=<reader id>` added to its query: the reader who is using
/// the Kindle. An empty or malformed id adds nothing, so a Kindle without
/// reader profiles asks exactly what 0.5.0 asked.
pub fn with_reader(path: String, reader: &str) -> String {
    if !crate::api::valid_reader_id(reader) {
        return path;
    }
    let joiner = if path.contains('?') { '&' } else { '?' };
    format!("{path}{joiner}u={reader}")
}

/// "60 kB", "1.3 MB", "5 MB", "3.1 GB".
pub fn size_text(bytes: u64) -> String {
    if bytes < 100_000 {
        let kb = bytes.checked_div(1000).unwrap_or(0);
        let kb = if bytes > 0 { kb.max(1) } else { kb };
        return format!("{kb} kB");
    }
    let (unit, divisor) = if bytes >= 1_000_000_000 {
        ("GB", 100_000_000u64)
    } else {
        ("MB", 100_000u64)
    };
    let tenths = bytes.checked_div(divisor).unwrap_or(0);
    let whole = tenths.checked_div(10).unwrap_or(0);
    let frac = tenths.checked_rem(10).unwrap_or(0);
    if frac == 0 {
        format!("{whole} {unit}")
    } else {
        format!("{whole}.{frac} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const CONTRACT_SHA256: &str =
        "c4315db629a0750452564c6eb60648f72c0ab845a04d1ef3734ebfceab79ad4e";

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../fixtures/catalog/", $name))
        };
    }

    #[test]
    fn the_fixture_copy_is_the_contract() {
        use sha2::{Digest, Sha256};
        let sums = include_str!("../fixtures/catalog/SHA256SUMS");
        assert_eq!(crate::api::hex(&Sha256::digest(sums.as_bytes())), CONTRACT_SHA256);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/catalog");
        let mut checked = 0;
        for line in sums.lines() {
            let (sha, name) = line.split_once("  ").unwrap();
            let bytes = std::fs::read(dir.join(name)).unwrap();
            assert_eq!(crate::api::hex(&Sha256::digest(&bytes)), sha, "{name}");
            checked += 1;
        }
        let files = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count();
        assert_eq!(checked, files, "every fixture is listed");
        assert_eq!(files, 56);
    }

    // ---- reader profiles ----

    fn book_screen(body: &str) -> BookScreen {
        match parse_screen(body.as_bytes()) {
            Ok(Screen::Book(book)) => *book,
            other => panic!("not a book: {other:?}"),
        }
    }

    #[test]
    fn a_book_says_whose_it_is_and_whether_it_can_be_claimed() {
        let mine = book_screen(fixture!("book-on-device-mine.json"));
        assert_eq!(
            mine.reader,
            Some(BookReader {
                id: "1".into(),
                name: "Nicola".into()
            })
        );
        assert!(!mine.delivery.can_claim);
        let theirs = book_screen(fixture!("book-on-device-theirs.json"));
        assert_eq!(theirs.reader.as_ref().map(|r| r.name.as_str()), Some("Serena"));
        assert!(theirs.delivery.can_claim && theirs.delivery.can_remove);
        let shared = book_screen(fixture!("book-on-device-shared.json"));
        assert_eq!(shared.reader, None);
        assert!(shared.delivery.can_claim);
        // Asked without a reader: nobody's to claim.
        let plain = book_screen(fixture!("book-on-device.json"));
        assert_eq!((plain.reader, plain.delivery.can_claim), (None, false));
    }

    #[test]
    fn an_answer_without_the_reader_members_reads_as_no_reader_and_nothing_to_claim() {
        // A server from before reader profiles sends neither member.
        let mut value: Value = serde_json::from_str(fixture!("book-on-device-theirs.json")).unwrap();
        value.as_object_mut().unwrap().remove("reader");
        value["delivery"].as_object_mut().unwrap().remove("can_claim");
        let old = book_screen(&value.to_string());
        assert_eq!((old.reader, old.delivery.can_claim), (None, false));
        assert_eq!(old.delivery.state, DeliveryState::OnDevice);

        // A reader of a shape this build does not know is nobody, and the
        // book is still read.
        for bad in [
            serde_json::json!("2"),
            serde_json::json!(2),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!({"id": 2, "name": "Serena"}),
            serde_json::json!({"id": "2x", "name": "Serena"}),
            serde_json::json!({"id": "2"}),
            serde_json::json!({"id": "2", "name": " \u{7} "}),
            serde_json::json!({"id": "2", "name": 5}),
        ] {
            value["reader"] = bad.clone();
            let book = book_screen(&value.to_string());
            assert_eq!(book.reader, None, "{bad}");
            assert_eq!(book.head.title, "A Lantern for the Drowned");
        }
        // The name is cleaned and cut like a manifest's.
        value["reader"] = serde_json::json!({"id": "2", "name": format!("Ser\u{7}ena {}", "x".repeat(40))});
        let reader = book_screen(&value.to_string()).reader.unwrap();
        assert_eq!(reader.id, "2");
        assert!(reader.name.starts_with("Ser ena x"));
        assert_eq!(reader.name.chars().count(), crate::api::MAX_READER_NAME);
        // `can_claim` of a shape this build does not know is nothing to
        // claim, and the book keeps its other buttons.
        for bad in [
            serde_json::json!(null),
            serde_json::json!("yes"),
            serde_json::json!("true"),
            serde_json::json!(1),
            serde_json::json!([true]),
            serde_json::json!({}),
        ] {
            value["delivery"]["can_claim"] = bad.clone();
            let book = book_screen(&value.to_string());
            assert!(!book.delivery.can_claim, "{bad}");
            assert_eq!(book.delivery.state, DeliveryState::OnDevice, "{bad}");
            assert!(book.delivery.can_remove, "{bad}");
        }
        value["delivery"]["can_claim"] = serde_json::json!(true);
        assert!(book_screen(&value.to_string()).delivery.can_claim);
    }

    #[test]
    fn the_personal_front_and_the_list_for_a_reader_are_an_ordinary_front_and_list() {
        let Screen::Front(front) = screen(fixture!("front-reader.json")) else {
            panic!("front");
        };
        assert_eq!(front.sections.len(), 2);
        assert_eq!(front.sections[0].title, "For Nicola");
        assert_eq!(front.sections[0].rows.len(), 3);
        let more = front.sections[0].more.as_ref().unwrap();
        assert_eq!((more.k.as_str(), more.label.as_str()), ("foryou", "More for you"));
        assert_eq!(front.sections[1].title, "New in Folio");
        assert_eq!(front.sections.iter().map(|s| s.rows.len()).sum::<usize>(), STOCK_FRONT_ROWS);
        let Screen::List(list) = screen(fixture!("list-foryou.json")) else {
            panic!("list");
        };
        assert_eq!(list.head.key, "foryou");
        assert_eq!(list.head.title, "For Nicola");
        assert_eq!(list.head.up.as_ref().map(|up| up.k.as_str()), Some("front"));
        assert_eq!((list.page, list.pages, list.total), (1, 1, 4));
        assert_eq!(list.rows.len(), 4);
        assert!(list.rows.iter().all(|row| matches!(row, Row::Book(_))));
        assert!(valid_key("foryou"));
    }

    #[test]
    fn the_reader_rides_in_the_query_and_only_when_it_is_an_id() {
        let id = "e7b5786676cad3a14fd9";
        assert_eq!(
            with_reader(screen_path("front", 1, "", false), "1"),
            "/api/v1/catalog/screen?k=front&p=1&u=1"
        );
        assert_eq!(
            with_reader(screen_path("search", 2, "ilse varga", false), "999999999"),
            "/api/v1/catalog/screen?k=search&p=2&q=ilse%20varga&u=999999999"
        );
        assert_eq!(
            with_reader(mutation_path(MutKind::Claim, id), "1"),
            format!("/api/v1/catalog/books/{id}/reader?u=1")
        );
        assert_eq!(
            with_reader(mutation_path(MutKind::Send, id), "2"),
            format!("/api/v1/catalog/books/{id}/delivery?u=2")
        );
        assert_eq!(
            with_reader(mutation_path(MutKind::Keep, id), "2"),
            format!("/api/v1/catalog/books/{id}/eviction/cancel?u=2")
        );
        // Nobody, or anything that is not an id: the request 0.5.0 made.
        for nobody in ["", "x", "1x", " 1", "-1", "1&k=all", "1/../2", "1234567890", "\u{661}"] {
            assert_eq!(
                with_reader(screen_path("front", 1, "", false), nobody),
                "/api/v1/catalog/screen?k=front&p=1",
                "{nobody:?}"
            );
            assert_eq!(
                with_reader(mutation_path(MutKind::Send, id), nobody),
                format!("/api/v1/catalog/books/{id}/delivery"),
                "{nobody:?}"
            );
        }
        // A cover is the same for everybody: its path takes no reader.
        assert_eq!(cover_path(id), format!("/api/v1/catalog/books/{id}/cover"));
    }

    #[test]
    fn the_claim_answers_confirm_and_no_reader_is_a_code() {
        assert!(confirms(fixture!("action-claim-claimed.json").as_bytes()));
        assert!(confirms(fixture!("action-claim-already.json").as_bytes()));
        assert!(!confirms(fixture!("error-no-reader.json").as_bytes()));
        assert_eq!(
            error_code(fixture!("error-no-reader.json").as_bytes()).as_deref(),
            Some("no_reader")
        );
    }

    fn screen(body: &str) -> Screen {
        parse_screen(body.as_bytes()).unwrap()
    }

    #[test]
    fn the_front_keeps_two_sections_as_the_layout_and_the_server_do() {
        assert_eq!(MAX_SECTIONS, 2);
        let mut value: Value = serde_json::from_str(fixture!("front.json")).unwrap();
        let first = value["sections"][0].clone();
        let sections = value["sections"].as_array_mut().unwrap();
        while sections.len() < 3 {
            sections.push(first.clone());
        }
        let body = value.to_string();
        match parse_screen(body.as_bytes()).unwrap() {
            Screen::Front(front) => assert_eq!(front.sections.len(), 2),
            other => panic!("not a front: {other:?}"),
        }
    }

    #[test]
    fn a_mutation_answer_over_the_catalog_cap_confirms_nothing() {
        let body = format!("{{\"ok\": true, \"pad\": \"{}\"}}", "x".repeat(MAX_ANSWER));
        assert!(body.len() > MAX_ANSWER);
        assert!(!confirms(body.as_bytes()));
        assert!(confirms(br#"{"ok": true}"#));
    }

    #[test]
    fn the_front_parses_with_sections_and_six_browse_links() {
        let Screen::Front(front) = screen(fixture!("front.json")) else {
            panic!("front");
        };
        assert_eq!(front.head.title, "Catalog");
        assert_eq!(front.head.meta.as_deref(), Some("3,412 books"));
        assert!(front.head.up.is_none() && front.fulltext);
        assert_eq!(front.sections.len(), 2);
        assert_eq!(front.sections.iter().map(|s| s.rows.len()).sum::<usize>(), 5);
        assert_eq!(front.sections[1].more.as_ref().unwrap().k, "new");
        assert_eq!(front.nav.len(), 6);
        assert_eq!(front.sections[0].rows[1].state, RowState::Queued);
        let Screen::Front(minimal) = screen(fixture!("front-minimal.json")) else {
            panic!("front");
        };
        assert!(!minimal.fulltext);
        assert_eq!(minimal.nav.len(), 5);
    }

    #[test]
    fn the_grid_has_27_cells_and_a_grey_one() {
        let Screen::Grid(grid) = screen(fixture!("grid.json")) else {
            panic!("grid");
        };
        assert_eq!(grid.cells.len(), 27);
        assert_eq!(grid.cells[0].label, "A");
        assert_eq!(grid.cells[26].label, "#");
        let grey: Vec<_> = grid.cells.iter().filter(|c| c.k.is_none()).collect();
        assert!(grey.iter().any(|c| c.label == "X"));
    }

    #[test]
    fn the_lists_parse_into_book_and_nav_rows() {
        let Screen::List(books) = screen(fixture!("list-books.json")) else {
            panic!("list");
        };
        assert_eq!(books.rows.len(), 8);
        assert!(books.rows.iter().all(|r| matches!(r, Row::Book(_))));
        assert!(books.pages >= 1 && books.total > 0);
        let states: Vec<RowState> = books
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::Book(b) => Some(b.state),
                Row::Nav(_) => None,
            })
            .collect();
        for state in [
            RowState::None,
            RowState::Queued,
            RowState::OnDevice,
            RowState::Removing,
            RowState::Failed,
            RowState::Unsendable,
        ] {
            assert!(states.contains(&state), "{state:?}");
        }
        let Screen::List(nav) = screen(fixture!("list-nav.json")) else {
            panic!("list");
        };
        assert!(nav.rows.iter().all(|r| matches!(r, Row::Nav(_))) && !nav.rows.is_empty());
        let Screen::List(device) = screen(fixture!("list-device.json")) else {
            panic!("list");
        };
        assert_eq!(device.head.key, "device");
        assert_eq!(device.total, 7);
    }

    #[test]
    fn search_results_keep_their_snippets_and_the_empty_sentence() {
        let Screen::List(full) = screen(fixture!("search-fulltext.json")) else {
            panic!("list");
        };
        let Row::Book(first) = &full.rows[0] else {
            panic!("book row");
        };
        let pairs = first.snippet.as_ref().unwrap();
        assert!(pairs.iter().any(|(_, hit)| *hit));
        let Screen::List(empty) = screen(fixture!("search-empty.json")) else {
            panic!("list");
        };
        assert!(empty.rows.is_empty() && empty.empty.is_some());
        let Screen::List(found) = screen(fixture!("search-results.json")) else {
            panic!("list");
        };
        assert!(found.head.title.contains("results"));
    }

    #[test]
    fn every_book_fixture_parses_with_its_delivery_flags() {
        let cases = [
            (fixture!("book-none.json"), DeliveryState::None),
            (fixture!("book-none-needs-conversion.json"), DeliveryState::None),
            (fixture!("book-converting.json"), DeliveryState::Converting),
            (fixture!("book-preparing.json"), DeliveryState::Preparing),
            (fixture!("book-queued.json"), DeliveryState::Ready),
            (fixture!("book-queued-paused.json"), DeliveryState::Ready),
            (fixture!("book-on-device.json"), DeliveryState::OnDevice),
            (fixture!("book-on-device-removal-off.json"), DeliveryState::OnDevice),
            (fixture!("book-removing.json"), DeliveryState::Removing),
            (fixture!("book-failed-retry.json"), DeliveryState::Failed),
            (fixture!("book-failed-final.json"), DeliveryState::Failed),
            (fixture!("book-unsendable-drm.json"), DeliveryState::Unsendable),
            (fixture!("book-unsendable-external.json"), DeliveryState::Unsendable),
            (fixture!("book-unsendable-no-source.json"), DeliveryState::Unsendable),
        ];
        for (body, state) in cases {
            let Screen::Book(book) = screen(body) else {
                panic!("book");
            };
            assert_eq!(book.delivery.state, state);
            assert!(valid_book_id(&book.id));
            assert_eq!(book.head.key, format!("book:{}", book.id));
        }
        let Screen::Book(on) = screen(fixture!("book-on-device.json")) else {
            panic!("book");
        };
        assert!(on.delivery.can_remove && on.device_removals == Some(true));
        assert_eq!(on.cover.as_ref().unwrap().size, 20121);
        assert_eq!(on.size_bytes, Some(1_389_420));
        assert_eq!(on.links.len(), 3);
        let Screen::Book(off) = screen(fixture!("book-on-device-removal-off.json")) else {
            panic!("book");
        };
        assert!(!off.delivery.can_remove && off.device_removals == Some(false));
        let Screen::Book(paused) = screen(fixture!("book-queued-paused.json")) else {
            panic!("book");
        };
        assert!(paused.device_paused);
        let Screen::Book(drm) = screen(fixture!("book-unsendable-drm.json")) else {
            panic!("book");
        };
        assert_eq!(drm.delivery.reason, Some(Reason::Drm));
        let Screen::Book(retry) = screen(fixture!("book-failed-retry.json")) else {
            panic!("book");
        };
        assert!(retry.delivery.can_retry && retry.cover.is_none());
        let Screen::Book(conv) = screen(fixture!("book-none-needs-conversion.json")) else {
            panic!("book");
        };
        assert!(conv.delivery.needs_conversion && conv.delivery.can_send);
        let Screen::Book(keep) = screen(fixture!("book-removing.json")) else {
            panic!("book");
        };
        assert!(keep.delivery.can_keep);
    }

    #[test]
    fn an_item_without_who_made_it_or_with_a_name_of_another_shape_is_nobodys_and_still_read() {
        // A server from before readers on notes sends no `who`.
        let mut value: Value = serde_json::from_str(fixture!("text-notes.json")).unwrap();
        value["items"][0].as_object_mut().unwrap().remove("who");
        for (index, bad) in [serde_json::json!(2), serde_json::json!({"name": "Serena"}), serde_json::json!(" \u{7} ")]
            .into_iter()
            .enumerate()
        {
            value["items"][index + 1]["who"] = bad;
        }
        let Screen::Text(text) = screen(&value.to_string()) else {
            panic!("text");
        };
        assert_eq!(text.items.len(), 4);
        assert!(text.items.iter().all(|item| item.who.is_none()));
        assert_eq!(text.items[0].place.as_deref(), Some("loc. 1203"));

        // A name is cut like every reader's name.
        value["items"][0]["who"] = serde_json::json!("N".repeat(60));
        let Screen::Text(text) = screen(&value.to_string()) else {
            panic!("text");
        };
        assert_eq!(text.items[0].who.as_ref().map(|name| name.chars().count()), Some(crate::api::MAX_READER_NAME));
    }

    #[test]
    fn a_choice_of_whose_notes_is_read_and_one_of_another_shape_leaves_the_notes_readable() {
        let text = |value: &Value| match screen(&value.to_string()) {
            Screen::Text(text) => text,
            other => panic!("not a text: {other:?}"),
        };
        let fixture: Value = serde_json::from_str(fixture!("text-notes-choice.json")).unwrap();
        let tabs: Vec<_> = text(&fixture)
            .choice
            .into_iter()
            .map(|tab| (tab.k, tab.label, tab.count, tab.on))
            .collect();
        assert_eq!(
            tabs,
            [
                ("notes:all".to_string(), "Everybody".to_string(), 312, false),
                ("notes:1".to_string(), "Nicola".to_string(), 214, true),
                ("notes:2".to_string(), "Serena".to_string(), 96, false),
            ]
        );

        // A server from before the choice sends no such member.
        let mut value = fixture.clone();
        value.as_object_mut().unwrap().remove("choice");
        assert!(text(&value).choice.is_empty());
        for bad in [serde_json::json!(null), serde_json::json!("all"), serde_json::json!({"k": "notes:1"})] {
            value["choice"] = bad;
            let read = text(&value);
            assert!(read.choice.is_empty() && read.items.len() == 4);
        }

        // Tabs that lead nowhere or say nothing are left out, one by one.
        value["choice"] = serde_json::json!([
            {"k": "../etc", "label": "Elmer"}, {"k": "notes:3", "label": " \u{7} "}, 7,
            {"k": "notes:4", "label": "E".repeat(60), "count": "many", "on": 1},
        ]);
        let read = text(&value).choice;
        assert_eq!(read.len(), 1);
        assert_eq!((read[0].k.as_str(), read[0].count, read[0].on), ("notes:4", 0, false));
        assert_eq!(read[0].label.chars().count(), crate::api::MAX_READER_NAME);

        // Everybody and the six readers a Kindle draws, and no more.
        let tab = serde_json::json!({"k": "notes:5", "label": "Egon", "count": 1, "on": false});
        value["choice"] = Value::Array(vec![tab; 12]);
        assert_eq!(text(&value).choice.len(), 7);
    }

    #[test]
    fn only_a_notes_page_asked_for_by_a_reader_asks_for_the_choice() {
        assert_eq!(
            screen_path_as("notes", 2, "", true, "1"),
            "/api/v1/catalog/screen?k=notes&p=2&rows=9&u=1&choice=1"
        );
        assert_eq!(
            screen_path_as("notes:e7b5786676cad3a14fd9.2", 1, "", false, "1"),
            "/api/v1/catalog/screen?k=notes%3Ae7b5786676cad3a14fd9.2&p=1&u=1&choice=1"
        );
        assert_eq!(screen_path_as("notes", 1, "", false, ""), "/api/v1/catalog/screen?k=notes&p=1");
        assert_eq!(screen_path_as("new", 1, "", false, "1"), "/api/v1/catalog/screen?k=new&p=1&u=1");
    }

    #[test]
    fn notes_parse_with_every_nullable_field() {
        let Screen::Text(all) = screen(fixture!("text-notes.json")) else {
            panic!("text");
        };
        assert_eq!(all.items.len(), 4);
        assert!(all.items.last().unwrap().book.is_none());
        let Screen::Text(one) = screen(fixture!("text-notes-book.json")) else {
            panic!("text");
        };
        assert!(one.items.iter().all(|i| i.source.is_none()));
        assert!(one.items.iter().any(|i| i.kind == NoteKind::Note && i.quote.is_none()));
        assert!(one.items.iter().any(|i| i.place.is_none() && i.when.is_none()));
        assert_eq!(one.head.up.as_ref().unwrap().label, "Book");
        let names = |text: &Text| -> Vec<Option<String>> { text.items.iter().map(|i| i.who.clone()).collect() };
        assert_eq!(names(&all), [Some("Nicola".into()), Some("Serena".into()), Some("Nicola".into()), None]);
        assert_eq!(names(&one), [Some("Nicola".into()), Some("Serena".into()), Some("Serena".into()), None]);
        let Screen::Text(empty) = screen(fixture!("text-notes-empty.json")) else {
            panic!("text");
        };
        assert!(empty.items.is_empty() && empty.empty.is_some());
    }

    #[test]
    fn every_error_fixture_is_classified() {
        let read = |status: i32, body: &str| classify_read_failure(status, body.as_bytes());
        assert_eq!(read(404, fixture!("error-catalog-off.json")), Problem::CatalogOff);
        assert_eq!(read(404, fixture!("error-notes-off.json")), Problem::NotesOff);
        assert_eq!(read(404, fixture!("error-not-found.json")), Problem::NotFound);
        assert_eq!(read(429, fixture!("error-rate-limited.json")), Problem::Busy);
        assert_eq!(read(401, fixture!("error-unauthorized.json")), Problem::Unauthorized);
        assert_eq!(read(503, fixture!("error-database-busy.json")), Problem::Busy);
        // No code at all: the status decides.
        assert_eq!(read(404, "<html>Not found</html>"), Problem::NoCatalog);
        assert_eq!(read(502, "bad gateway"), Problem::Busy);
        assert_eq!(read(429, ""), Problem::Busy);
        assert_eq!(read(400, ""), Problem::Unreadable);
        // The code wins over the status.
        assert_eq!(read(500, fixture!("error-catalog-off.json")), Problem::CatalogOff);
    }

    #[test]
    fn retry_after_is_honoured_only_where_it_cannot_freeze_browsing() {
        let honours = |status: i32, body: &str| honours_retry_after(status, body.as_bytes());
        assert!(honours(429, fixture!("error-rate-limited.json")));
        assert!(honours(503, fixture!("error-database-busy.json")));
        assert!(honours(429, "plain text"));
        assert!(honours(503, "plain text"));
        assert!(!honours(429, fixture!("error-send-cap.json")));
        assert!(!honours(429, fixture!("error-queue-full.json")));
        assert!(!honours(404, fixture!("error-not-found.json")));
    }

    #[test]
    fn the_action_fixtures_confirm_and_the_error_fixtures_do_not() {
        for body in [
            fixture!("action-send-queued.json"),
            fixture!("action-send-queued-converting.json"),
            fixture!("action-send-rearmed.json"),
            fixture!("action-send-already.json"),
            fixture!("action-remove-requested.json"),
            fixture!("action-remove-already.json"),
            fixture!("action-keep-cancelled.json"),
            fixture!("action-keep-already.json"),
        ] {
            assert!(confirms(body.as_bytes()), "{body}");
        }
        for body in [
            fixture!("error-send-cap.json"),
            fixture!("error-queue-full.json"),
            fixture!("error-not-on-device.json"),
            fixture!("error-removals-off.json"),
            fixture!("error-unsendable-drm.json"),
        ] {
            assert!(!confirms(body.as_bytes()), "{body}");
        }
        assert_eq!(
            error_code(fixture!("error-send-cap.json").as_bytes()).as_deref(),
            Some("send_cap")
        );
        assert_eq!(
            error_code(fixture!("error-queue-full.json").as_bytes()).as_deref(),
            Some("queue_full")
        );
        assert_eq!(
            error_code(fixture!("error-removals-off.json").as_bytes()).as_deref(),
            Some("removals_off")
        );
        assert_eq!(
            error_code(fixture!("error-not-on-device.json").as_bytes()).as_deref(),
            Some("not_on_device")
        );
        assert_eq!(
            error_code(fixture!("error-unsendable-no-source.json").as_bytes()).as_deref(),
            Some("unsendable")
        );
    }

    #[test]
    fn unreadable_answers_give_the_right_problem() {
        let front = fixture!("front.json");
        assert_eq!(parse_screen(b"not json"), Err(Problem::Unreadable));
        assert_eq!(parse_screen(b"[]"), Err(Problem::Unreadable));
        assert_eq!(parse_screen(b""), Err(Problem::Unreadable));
        // v: 2, and a v that is not a number.
        let newer = front.replace("\"v\": 1", "\"v\": 2");
        assert_ne!(newer, front);
        assert_eq!(parse_screen(newer.as_bytes()), Err(Problem::Newer));
        let odd = front.replace("\"v\": 1", "\"v\": \"1\"");
        assert_eq!(parse_screen(odd.as_bytes()), Err(Problem::Unreadable));
        // An unknown screen.
        let strange = front.replace("\"screen\": \"front\"", "\"screen\": \"carousel\"");
        assert_eq!(parse_screen(strange.as_bytes()), Err(Problem::Unreadable));
        // A missing required field, and a wrong type.
        let missing = front.replace("\"title\": \"Catalog\"", "\"label\": \"Catalog\"");
        assert_eq!(parse_screen(missing.as_bytes()), Err(Problem::Unreadable));
        let wrong = front.replace("\"fulltext\": true", "\"fulltext\": \"yes\"");
        assert_eq!(parse_screen(wrong.as_bytes()), Err(Problem::Unreadable));
        let no_ok = front.replace("\"ok\": true", "\"ok\": false");
        assert_eq!(parse_screen(no_ok.as_bytes()), Err(Problem::Unreadable));
        // Oversized.
        let big = format!("{front}{}", " ".repeat(MAX_ANSWER));
        assert_eq!(parse_screen(big.as_bytes()), Err(Problem::Unreadable));
    }

    #[test]
    fn unknown_fields_and_unknown_words_are_tolerated() {
        let body = fixture!("book-none.json").replacen(
            "\"ok\": true,",
            "\"ok\": true, \"future\": [1, 2, {\"x\": null}],",
            1,
        );
        assert!(parse_screen(body.as_bytes()).is_ok());
        let body = fixture!("book-none.json").replace("\"state\": \"none\"", "\"state\": \"vaulted\"");
        let Screen::Book(book) = screen(&body) else {
            panic!("book");
        };
        assert_eq!(book.delivery.state, DeliveryState::Unknown);
        let body = fixture!("list-books.json").replace("\"state\": \"queued\"", "\"state\": \"maybe\"");
        let Screen::List(list) = screen(&body) else {
            panic!("list");
        };
        assert!(list.rows.iter().any(|r| matches!(r, Row::Book(b) if b.state == RowState::None)));
    }

    #[test]
    fn hostile_text_is_capped_and_stripped_but_never_interpreted() {
        let long = "x".repeat(500);
        let body = fixture!("book-none.json").replace(
            "\"by\": \"Ilse Varga\"",
            &format!("\"by\": \"{long}\\u0007<b>\""),
        );
        let Screen::Book(book) = screen(&body) else {
            panic!("book");
        };
        assert_eq!(book.by.chars().count(), 200);
        assert!(!book.by.chars().any(char::is_control));
        assert_eq!(clean("a\u{0}b\nc", 10), "a b c");
        assert_eq!(clean("héllo", 2), "hé");
    }

    #[test]
    fn rows_and_links_with_bad_keys_or_ids_are_dropped() {
        let body = fixture!("list-books.json").replacen(
            "\"id\": \"",
            "\"id\": \"UPPERCASE00000000000\", \"id_was\": \"",
            1,
        );
        let Screen::List(list) = screen(&body) else {
            panic!("list");
        };
        assert_eq!(list.rows.len(), 7);
        let body = fixture!("front.json").replace("\"k\": \"authors\"", "\"k\": \"../etc/passwd\"");
        let Screen::Front(front) = screen(&body) else {
            panic!("front");
        };
        assert_eq!(front.nav.len(), 5);
    }

    #[test]
    fn lists_are_capped_before_use() {
        let rows: Vec<String> = (0..20)
            .map(|n| {
                format!(
                    "{{\"t\":\"book\",\"id\":\"{n:020x}\",\"title\":\"T{n}\",\"sub\":\"\",\"state\":\"none\",\"snippet\":null}}"
                )
            })
            .collect();
        let body = format!(
            "{{\"ok\":true,\"v\":1,\"screen\":\"list\",\"key\":\"new\",\"title\":\"New\",\"meta\":null,\"up\":null,\"page\":1,\"pages\":3,\"total\":60,\"empty\":null,\"rows\":[{}]}}",
            rows.join(",")
        );
        let Screen::List(list) = screen(&body) else {
            panic!("list");
        };
        assert_eq!(list.rows.len(), MAX_ROWS);
        let pairs: Vec<String> = (0..40).map(|_| "[\"ab\",true]".to_string()).collect();
        let body = fixture!("search-fulltext.json").replacen(
            "\"snippet\": [",
            &format!("\"snippet\": [{},", pairs.join(",")),
            1,
        );
        let Screen::List(list) = screen(&body) else {
            panic!("list");
        };
        let Row::Book(first) = &list.rows[0] else {
            panic!("book");
        };
        assert!(first.snippet.as_ref().unwrap().len() <= MAX_PAIRS);
    }

    #[test]
    fn a_ninth_row_a_sixth_front_row_and_a_long_description_are_read_and_no_more() {
        let mut value: Value = serde_json::from_str(fixture!("list-books.json")).unwrap();
        let row = value["rows"][0].clone();
        for _ in 0..3 {
            value["rows"].as_array_mut().unwrap().push(row.clone());
            let Screen::List(list) = screen(&value.to_string()) else {
                panic!("list");
            };
            assert_eq!(list.rows.len(), 9);
        }
        let mut value: Value = serde_json::from_str(fixture!("front.json")).unwrap();
        for _ in 0..3 {
            value["sections"][1]["rows"].as_array_mut().unwrap().push(row.clone());
            let Screen::Front(front) = screen(&value.to_string()) else {
                panic!("front");
            };
            assert_eq!(front.sections.iter().map(|s| s.rows.len()).sum::<usize>(), 6);
        }
        let mut value: Value = serde_json::from_str(fixture!("book-none.json")).unwrap();
        value["blurb"] = serde_json::json!("\u{e9}".repeat(1_000));
        assert_eq!(book_screen(&value.to_string()).blurb.chars().count(), 900);
    }

    #[test]
    fn keys_follow_the_rule() {
        for ok in [
            "front", "new", "all:a", "all:0", "author:0eee8d3054610f4d", "cat:fiction.sf_x",
            "book:e7b5786676cad3a14fd9", "notes", "notes:all", "notes:e7b5786676cad3a14fd9.123456789",
        ] {
            assert!(valid_key(ok), "{ok}");
        }
        let long = format!("cat:{}", "a".repeat(41));
        let longest = format!("cat:{}", "a".repeat(40));
        for bad in [
            "", ":", "a:", ":a", "Front", "front/x", "front%2f", "a:b:c", "a b", "a:B", "front\n",
            "../x", "all:a/b", &long, &"a".repeat(65),
        ] {
            assert!(!valid_key(bad), "{bad:?}");
        }
        assert!(valid_key(&longest));
    }

    #[test]
    fn ids_are_twenty_lower_case_hex() {
        assert!(valid_book_id("e7b5786676cad3a14fd9"));
        for bad in [
            "", "e7b5786676cad3a14fd", "e7b5786676cad3a14fd9a", "E7b5786676cad3a14fd9",
            "e7b5786676cad3a14fdg", "e7b5786676cad3a14fd/",
        ] {
            assert!(!valid_book_id(bad), "{bad}");
        }
        assert_eq!(
            book_key_id("book:e7b5786676cad3a14fd9"),
            Some("e7b5786676cad3a14fd9")
        );
        assert_eq!(book_key_id("book:short"), None);
    }

    #[test]
    fn a_search_term_is_cleaned_and_cut_on_a_character_boundary() {
        assert_eq!(clean_query("  varga \u{7}\n"), "varga");
        assert_eq!(clean_query(""), "");
        let long = "a".repeat(200);
        assert_eq!(clean_query(&long).len(), 80);
        // 79 ASCII bytes, then a two-byte character that would straddle the cut.
        let straddle = format!("{}é", "a".repeat(79));
        let cut = clean_query(&straddle);
        assert_eq!(cut.len(), 79);
        assert!(cut.is_char_boundary(cut.len()));
        let accents = "é".repeat(60);
        assert_eq!(clean_query(&accents).len(), 80);
    }

    #[test]
    fn the_query_encoder_lets_only_the_unreserved_pass() {
        assert_eq!(encode_query("AZaz09-_.~"), "AZaz09-_.~");
        assert_eq!(encode_query("a b&c=d/e?f#g%h+i"), "a%20b%26c%3Dd%2Fe%3Ff%23g%25h%2Bi");
        assert_eq!(encode_query("é"), "%C3%A9");
        assert_eq!(encode_query("\"'<>"), "%22%27%3C%3E");
        assert_eq!(encode_query("book:ab"), "book%3Aab");
    }

    #[test]
    fn server_paths_are_built_from_validated_parts() {
        assert_eq!(screen_path("front", 1, "ignored", false), "/api/v1/catalog/screen?k=front&p=1");
        assert_eq!(
            screen_path("search", 2, "ilse varga", false),
            "/api/v1/catalog/screen?k=search&p=2&q=ilse%20varga"
        );
        assert_eq!(
            screen_path("fulltext", 1000, "é", false),
            "/api/v1/catalog/screen?k=fulltext&p=999&q=%C3%A9"
        );
        assert_eq!(
            screen_path("author:0eee8d3054610f4d", 1, "", false),
            "/api/v1/catalog/screen?k=author%3A0eee8d3054610f4d&p=1"
        );
        // A page in full screen says how many rows it has room for.
        assert_eq!(
            screen_path("new", 2, "", true),
            "/api/v1/catalog/screen?k=new&p=2&rows=9"
        );
        assert_eq!(
            with_reader(screen_path("search", 2, "a&rows=1", true), "1"),
            "/api/v1/catalog/screen?k=search&p=2&q=a%26rows%3D1&rows=9&u=1"
        );
        assert_eq!(
            mutation_path(MutKind::Send, "e7b5786676cad3a14fd9"),
            "/api/v1/catalog/books/e7b5786676cad3a14fd9/delivery"
        );
        assert_eq!(
            mutation_path(MutKind::Keep, "e7b5786676cad3a14fd9"),
            "/api/v1/catalog/books/e7b5786676cad3a14fd9/eviction/cancel"
        );
        assert_eq!(
            mutation_path(MutKind::Remove, "e7b5786676cad3a14fd9"),
            "/api/v1/catalog/books/e7b5786676cad3a14fd9/eviction"
        );
        assert_eq!(
            cover_path("e7b5786676cad3a14fd9"),
            "/api/v1/catalog/books/e7b5786676cad3a14fd9/cover"
        );
    }

    #[test]
    fn sizes_read_like_the_pages_say_them() {
        assert_eq!(size_text(1_389_420), "1.3 MB");
        assert_eq!(size_text(5_000_000), "5 MB");
        assert_eq!(size_text(8_400_000), "8.4 MB");
        assert_eq!(size_text(3_100_000_000), "3.1 GB");
        assert_eq!(size_text(60_000), "60 kB");
        assert_eq!(size_text(1_200), "1 kB");
        assert_eq!(size_text(300), "1 kB");
        assert_eq!(size_text(99_999), "99 kB");
        assert_eq!(size_text(0), "0 kB");
        assert_eq!(size_text(100_000), "0.1 MB");
    }
}
