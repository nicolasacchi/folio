//! The Folio Home page, pure: ordering, layout, wording and HTML.
//!
//! `render` turns a [`PageModel`] (everything already read from local state by
//! home.rs) into one HTML document: no JavaScript, one inline stylesheet
//! (`home.css`), no external resource. Every dynamic string goes through
//! `escape_html`; ids and hashes are validated before they reach an attribute;
//! all attributes are single-quoted (the source scanners in main.rs split on
//! double quotes, and the page itself must not contain one).
//!
//! Three views share one bottom bar: Home (the current book as a hero, then
//! the next books), Library (15 covers per page, only with 7+ books) and More
//! (owner links, titles on the way, device facts). No view scrolls: every
//! height is fixed by `home.css` for the 636x740 browser viewport.
//!
//! Reader profiles (0.6.0) add a fourth view, People ("Who's reading?"), and
//! make Home the active reader's: their books and the shared ones. The
//! Library then has a tab per reader and one for all, an order to choose, and
//! exists from the first book. All of it is drawn only while the model
//! carries [`People`] (two or more readers); without it every page is byte
//! for byte the page 0.5.0 sent, stylesheet included (`people.css` is only
//! appended with People on).
//!
//! Reader positions (0.7.0) give each reader their own bookmark in a book.
//! While they are in force every [`BookView`] carries each reader's own
//! place (`places`), and a page shows the active reader's: their percent,
//! their last read, their Reading / New / Finished, their order. A book of
//! another reader they have started is on their shelf too, under its owner's
//! name. A People card shows its own reader's. Without reader positions a
//! book has one value for everybody and every page is byte for byte the page
//! 0.6.1 sent (`positions.css` is only appended while they are in force).
//!
//! A reader can be a child. The model of a child's page holds only the books
//! that suit them (home.rs leaves the others out), whoever those belong to,
//! and no link of the owner. Their Library is one tab, and Who's reading?
//! names the other readers and nothing more. With a code set, the way to a
//! grown-up's profile is a keypad ([`View::Code`]). Without a child among the
//! readers no page differs by a byte (`code.css` is only appended to the
//! keypad's).
//!
//! With `RESUME=1` a book can have a later page on the website
//! ([`BookView::web`]). The active reader then sees that percent, the hero
//! says where it is from, and every button that opens the book carries which
//! page it showed (`w`). When there is a doubt the book does not open and a
//! page asks ([`View::Resume`]); for a day after a book was opened at the
//! website's page a band on Home leads back. Without such a page nothing
//! differs by a byte (`resume.css` is only appended to the question's).
//!
//! With `OFFLINE=1` the model says what is known about the network ([`Net`]).
//! Without one the sync cell says `Offline` and when the last sync was, never
//! that it failed; in airplane mode its button is `Turn on Wi-Fi`, and after a
//! tap on it the page refreshes itself until the sync has run. With a network,
//! and nothing that waits to be sent, no page differs by a byte.
//!
//! A page can also fill the whole screen, 636x848 ([`Frame::Full`]). It then
//! draws what the browser's bars were there for: a header with the reader's
//! chip, a handle that lays the Kindle's own status bar over it, and a way
//! out of Folio. The catalog's pages take the same header from here. With
//! the status bar laid over the page ([`Frame::Bar`]) one link covers
//! everything below it, and a tap takes the bar away again. A page in the
//! stock window carries none of it (`full.css` is only appended to a page
//! that fills the screen).
//!
//! A site of the owner can fill the screen too ([`site_page`]). It is shown
//! in a frame under a header of ours, so whatever the site does or fails to
//! do, the way back to Folio and the way out of it stay on the screen.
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
use std::cmp::Ordering;
use std::net::Ipv4Addr;

use crate::api::{valid_reader_id, Reader};
use crate::catalog_api::valid_book_id;
use crate::config::HomeLink;
use crate::network::Network;
use crate::outbox::Refused;

pub const CSS: &str = include_str!("home.css");
/// The few rules of the Catalog and device cells; appended to the page only
/// with `CATALOG=1`, so the stylesheet (and every page) of a device with the
/// catalog off is byte for byte what 0.4.2 sent.
pub const CATALOG_BAR_CSS: &str = include_str!("catalog_bar.css");
/// The rules of the reader profiles (the name chip, the People screen, the
/// Library's tabs, the line that says whose a book is); appended to a page
/// only while People is on.
pub const PEOPLE_CSS: &str = include_str!("people.css");
/// The rules of the owner's name over a cover on Home (a book of another
/// reader the active one has started); appended to a page only while reader
/// positions are in force.
pub const POSITIONS_CSS: &str = include_str!("positions.css");
/// The rules of the keypad; appended to that page only.
const CODE_CSS: &str = include_str!("code.css");
/// The rules of the question where to go on in a book; appended to that page
/// only.
const RESUME_CSS: &str = include_str!("resume.css");
/// The rules of a page that fills the screen: the body, the header (`fh`)
/// with its handle (`fg`) and its way out (`fc`), the link over the page
/// (`ov`), and the taller covers of Home and the Library. Appended after
/// every other sheet of Folio's pages, and only to such a page.
pub const FULL_CSS: &str = include_str!("full.css");
/// The rules of the page around a site: the body that never scrolls, the way
/// back (`fb`) and the site's name (`fn`) in the header, and the frame. Only
/// [`site_page`] has them, after [`FULL_CSS`], which draws the rest of the
/// header.
const SITE_CSS: &str = include_str!("site.css");

/// Covers per Library page (5 x 3).
pub const PAGE_SIZE: usize = 15;
/// Slots in one shelf row.
const ROW_SLOTS: usize = 5;
/// From this many books on, Home is a hero plus one shelf row and the
/// Library view exists.
const LIBRARY_FROM: usize = 7;
/// List rows on Home with 2-4 books.
const LIST_ROWS: usize = 3;
/// Library pages that get a numeral cell of their own in the bar.
const NUMERAL_PAGES: usize = 3;
/// Owner links shown on More.
const MAX_LINKS: usize = 6;
/// Digits of the code to leave a child's profile.
pub const LEAVE_DIGITS: usize = 4;
/// Seconds after a sync request when the page refreshes itself once.
const SYNC_REFRESH_SECS: u32 = 15;
/// Seconds between two refreshes of a page that waits for the network after
/// `Turn on Wi-Fi`. At home it is there within about 8 s.
pub const CONNECT_REFRESH_SECS: u32 = 10;
/// Longest title in the band about a book Folio refused, in characters.
const BAND_TITLE: usize = 28;

/// Why books cannot be opened from the page right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// `LIPC=0`: the lipc module is closed.
    NoLipc,
    /// The local PAUSE file, the server's pause, or a storage guard.
    Paused,
    /// A firmware change or an unknown manifest: the daemon trusts nothing.
    Frozen,
}

impl Gate {
    /// `(lead, rest)` of the grey band that explains the gate.
    pub fn band(self) -> (&'static str, &'static str) {
        match self {
            Gate::NoLipc => (
                "Browse only.",
                "Opening books from here is switched off (LIPC=0).",
            ),
            Gate::Paused => (
                "Folio is paused.",
                "Nothing opens or syncs from here until the pause is lifted.",
            ),
            Gate::Frozen => (
                "Browse only.",
                "kindled does not trust this firmware yet (see kindled.log).",
            ),
        }
    }
}

/// The one-line answer after a button: a closed set, so the redirect never
/// reflects request text. A successful open has no notice: the reader takes
/// the screen, and the page behind it is the plain Home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Sync,
    Busy,
    Paused,
    NoLipc,
    Frozen,
    Missing,
    Unknown,
    Failed,
    /// `POST /who` named nobody this Kindle knows as a reader.
    NoReader,
    /// Reader positions: the book was not opened because its live sidecar is
    /// still somebody's work in progress (the reader is in front, it was
    /// written a moment ago, or a pass is packing it).
    Saving,
    /// Reader positions: the book was not opened because the active reader's
    /// sidecar could not be put in place.
    NoSwap,
    /// Full screen: the Kindle did not accept leaving Folio. The page that
    /// says so has the browser's bars back, and with them its own way out.
    NoClose,
    /// `POST /code`: four digits that are not the code.
    WrongCode,
    /// The website's page: it could not be set, so the book was not opened.
    /// The next tap opens it where the Kindle has it.
    NoResume,
    /// Going back from the website's page did not work, or came too late.
    /// Nothing was changed and nothing was opened.
    NoBack,
    /// The book was not opened because its file is being replaced, or such a
    /// replacement was cut short and cannot be put right at this moment.
    Updating,
}

impl Notice {
    pub const ALL: [Notice; 16] = [
        Notice::Sync,
        Notice::Busy,
        Notice::Paused,
        Notice::NoLipc,
        Notice::Frozen,
        Notice::Missing,
        Notice::Unknown,
        Notice::Failed,
        Notice::NoReader,
        Notice::Saving,
        Notice::NoSwap,
        Notice::NoClose,
        Notice::WrongCode,
        Notice::NoResume,
        Notice::NoBack,
        Notice::Updating,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Notice::Sync => "sync",
            Notice::Busy => "busy",
            Notice::Paused => "paused",
            Notice::NoLipc => "nolipc",
            Notice::Frozen => "frozen",
            Notice::Missing => "missing",
            Notice::Unknown => "unknown",
            Notice::Failed => "failed",
            Notice::NoReader => "noreader",
            Notice::Saving => "saving",
            Notice::NoSwap => "noswap",
            Notice::NoClose => "noclose",
            Notice::WrongCode => "wrongcode",
            Notice::NoResume => "noresume",
            Notice::NoBack => "noback",
            Notice::Updating => "updating",
        }
    }

    /// `None` for anything that is not one of the codes.
    pub fn from_code(code: &str) -> Option<Notice> {
        Notice::ALL.into_iter().find(|notice| notice.code() == code)
    }

    /// `(lead, rest, action)` of the black band; `None` when the answer has
    /// no band of its own: `Sync` turns the sync cell into "Refresh", and the
    /// three gate notices are explained by the gate band instead.
    fn band(self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            Notice::Busy => Some(("A sync is already running.", "", "OK")),
            Notice::Missing => Some((
                "That book's file is not on this Kindle.",
                "It returns at the next sync.",
                "OK",
            )),
            Notice::Unknown => Some(("Folio does not know that book on this Kindle.", "", "OK")),
            Notice::Failed => Some((
                "The Kindle did not accept the request.",
                "See kindled.log.",
                "OK",
            )),
            Notice::NoReader => Some(("Folio does not know that reader on this Kindle.", "", "OK")),
            Notice::Saving => Some((
                "The bookmark of this book is still being saved.",
                "Try again in a moment.",
                "OK",
            )),
            Notice::NoSwap => Some((
                "Your bookmark of this book could not be put in place.",
                "The book was not opened. See kindled.log.",
                "OK",
            )),
            Notice::NoClose => Some((
                "Could not leave Folio.",
                "Use the \u{2715} of the browser.",
                "OK",
            )),
            Notice::WrongCode => Some(("That was not the code.", "", "OK")),
            Notice::NoResume => Some((
                "The page could not be set.",
                "Tap the book again to open it where the Kindle left it.",
                "OK",
            )),
            Notice::NoBack => Some((
                "Could not go back to the old page.",
                "That works for 24 hours. The book is as it was.",
                "OK",
            )),
            Notice::Updating => Some((
                "This book is being updated.",
                "Try again in a moment.",
                "OK",
            )),
            Notice::Sync | Notice::Paused | Notice::NoLipc | Notice::Frozen => None,
        }
    }
}

/// Which of the screens is asked for. A closed set: anything else in the
/// query is Home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Home,
    Library,
    More,
    /// `Who's reading?`: the reader profiles. Home without People.
    Who,
    /// The keypad between a child's profile and a grown-up's. Home while no
    /// code is asked for.
    Code,
    /// `Where do you want to continue?`: the website's page of a book or the
    /// Kindle's. Home while there is nothing to ask.
    Resume,
}

impl View {
    pub fn from_code(code: Option<&str>) -> View {
        match code {
            Some("lib") => View::Library,
            Some("more") => View::More,
            Some("who") => View::Who,
            Some("code") => View::Code,
            Some("resume") => View::Resume,
            _ => View::Home,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            View::Home => "home",
            View::Library => "lib",
            View::More => "more",
            View::Who => "who",
            View::Code => "code",
            View::Resume => "resume",
        }
    }
}

/// Whose books the Library shows (`t`): a tab per reader, and one for all.
/// Only with People on; without it there is one shelf, every book.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Shelf {
    /// The active reader's books and the shared ones: what Home shows. A
    /// child's: the books that suit them.
    #[default]
    Mine,
    /// The same of another reader, by reader id.
    Reader(String),
    /// Every book on this Kindle.
    All,
}

impl Shelf {
    /// `all`, or a reader id; anything else is the active reader's shelf.
    pub fn from_code(code: Option<&str>) -> Shelf {
        match code {
            Some("all") => Shelf::All,
            Some(id) if valid_reader_id(id) => Shelf::Reader(id.to_string()),
            _ => Shelf::Mine,
        }
    }

    /// The value of `t`; `None` for the default.
    fn code(&self) -> Option<&str> {
        match self {
            Shelf::Mine => None,
            Shelf::Reader(id) => Some(id.as_str()),
            Shelf::All => Some("all"),
        }
    }
}

/// The order of the Library (`s`). Only with People on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    /// Reading first, newest first: the order Home uses.
    #[default]
    Recent,
    Title,
    /// By the author as shown; books without one last.
    Author,
}

impl Sort {
    pub const ALL: [Sort; 3] = [Sort::Recent, Sort::Title, Sort::Author];

    /// `title` or `author`; anything else is the usual order.
    pub fn from_code(code: Option<&str>) -> Sort {
        match code {
            Some("title") => Sort::Title,
            Some("author") => Sort::Author,
            _ => Sort::Recent,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Sort::Recent => "recent",
            Sort::Title => "title",
            Sort::Author => "author",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Sort::Recent => "Recent",
            Sort::Title => "Title",
            Sort::Author => "Author",
        }
    }
}

/// `&t=…&s=…` of a Library URL; empty for the active reader's shelf in the
/// usual order, which is what every Library URL of 0.5.0 means. `amp` is
/// `&amp;` in an attribute and `&` in a `Location` header.
pub fn shelf_query(shelf: &Shelf, sort: Sort, amp: &str) -> String {
    let mut out = String::new();
    if let Some(code) = shelf.code() {
        out.push_str(&format!("{amp}t={code}"));
    }
    if sort != Sort::Recent {
        out.push_str(&format!("{amp}s={}", sort.code()));
    }
    out
}

/// The URL of a Library page, for an attribute.
pub fn lib_href(token: &str, shelf: &Shelf, sort: Sort, page: usize) -> String {
    let mut url = format!(
        "/{token}/home?v=lib{}",
        shelf_query(shelf, sort, "&amp;")
    );
    if page > 1 {
        url.push_str(&format!("&amp;p={page}"));
    }
    url
}

/// The Library as the `b` of a catalog page (where its Back leads): `lib`,
/// or `lib:<tab>.<order>`, which is a valid catalog key.
fn lib_key(shelf: &Shelf, sort: Sort) -> String {
    if *shelf == Shelf::Mine && sort == Sort::Recent {
        return "lib".to_string();
    }
    format!("lib:{}.{}", shelf.code().unwrap_or("me"), sort.code())
}

/// The Library URL that `key` names (see `lib_key`), for an attribute;
/// `None` for any other key.
pub fn library_back(token: &str, key: &str, page: usize) -> Option<String> {
    let rest = if key == "lib" {
        ""
    } else {
        key.strip_prefix("lib:")?
    };
    let (tab, order) = rest.split_once('.').unwrap_or((rest, ""));
    let token = if valid_sha(token) { token } else { "" };
    Some(lib_href(
        token,
        &Shelf::from_code(Some(tab)),
        Sort::from_code(Some(order)),
        page.clamp(1, 999),
    ))
}

/// The reader profiles of this Kindle. home.rs builds it from the cache only
/// when that holds two or more readers; without it nothing of the feature
/// is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct People {
    pub readers: Vec<Reader>,
    /// The index of the reader whose Home this is.
    pub active: usize,
}

/// What stands between the reader of this page and the other profiles.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Leave {
    /// One tap: the reader is a grown-up, or no code is set.
    #[default]
    Free,
    /// A child, and a code in front of every grown-up's profile.
    Locked,
    /// The code is being asked for.
    Asking {
        /// The grown-up whose profile it leads to, by their short name.
        name: String,
        /// How many digits have been typed. The digits themselves never
        /// reach a page.
        typed: usize,
    },
}

/// A title on its way to this Kindle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub title: String,
    /// The reader it is for; `None`: a shared book, or no reader profiles.
    pub owner: Option<String>,
    /// The children it suits, by reader id.
    pub children: Vec<String>,
}

/// How the last pass ended, as far as the footer is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassOutcome {
    /// No pass has run (in this daemon, and no `last-sync.txt`).
    Never,
    Ok,
    Errors,
    /// The server could not be reached.
    Failed,
    Paused,
    Frozen,
    /// The storage guard stopped the pass.
    Guard,
}

impl PassOutcome {
    pub fn to_u8(self) -> u8 {
        match self {
            PassOutcome::Never => 0,
            PassOutcome::Ok => 1,
            PassOutcome::Errors => 2,
            PassOutcome::Failed => 3,
            PassOutcome::Paused => 4,
            PassOutcome::Frozen => 5,
            PassOutcome::Guard => 6,
        }
    }

    pub fn from_u8(value: u8) -> PassOutcome {
        match value {
            1 => PassOutcome::Ok,
            2 => PassOutcome::Errors,
            3 => PassOutcome::Failed,
            4 => PassOutcome::Paused,
            5 => PassOutcome::Frozen,
            6 => PassOutcome::Guard,
            _ => PassOutcome::Never,
        }
    }
}

/// The footer's "Last sync" facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStatus {
    /// Unix seconds the pass ended, when known.
    pub when: Option<i64>,
    pub outcome: PassOutcome,
    /// Error count for `PassOutcome::Errors`.
    pub errors: u32,
    /// A pass is running right now.
    pub running: bool,
}

/// What is known about the network, and what waits for it. The default is a
/// Kindle with a network and nothing to send, which is what every page of
/// `OFFLINE=0` is drawn for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Net {
    pub network: Network,
    /// `Turn on Wi-Fi` was tapped a moment ago and no sync has ended since.
    pub connecting: bool,
    /// Unix seconds the last sync ended that reached Folio, when known.
    pub synced: Option<i64>,
    /// How much of what was done here Folio, or a site, does not know yet.
    pub waiting: usize,
    /// A book sent without a network that Folio then refused, until its
    /// reader has seen it.
    pub refused: Option<Refused>,
    /// A page of the catalog from memory: when Folio sent it, unix seconds.
    pub seen: Option<i64>,
}

impl Net {
    pub fn offline(&self) -> bool {
        self.network != Network::Online
    }
}

/// One reader's own place in a book (reader positions): how far they are and
/// when they last read it.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    /// The reader's id; one of the readers.
    pub reader: String,
    /// Their percent, when the server has said.
    pub progress: Option<f64>,
    /// The newer of their last read on the server and their own bookmark on
    /// this Kindle, unix seconds.
    pub last_read: Option<u64>,
}

/// A later page of a book on the website: where it opens, or what its reader
/// is asked about.
#[derive(Debug, Clone, PartialEq)]
pub struct WebPlace {
    /// Whose it is; the active reader.
    pub reader: String,
    /// The percent the website shows.
    pub percent: f64,
    /// When they were there, unix seconds.
    pub at: i64,
}

/// A page of a book, as the question names it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Where {
    pub percent: f64,
    /// When the reader was there, unix seconds.
    pub at: Option<i64>,
}

/// The question where a reader wants to go on in a book. home.rs builds it
/// only while there is something to ask.
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub id: String,
    pub title: String,
    /// The book was opened at the website's page already: is it to go back?
    pub undo: bool,
    /// False: how far the website's page is, is only known roughly.
    pub certain: bool,
    pub website: Where,
    /// `None`: the reader had not opened the book on this Kindle.
    pub kindle: Option<Where>,
    /// The Kindle's page is the likelier answer and stands first.
    pub kindle_first: bool,
}

/// A book that was opened at the website's page not long ago.
#[derive(Debug, Clone, PartialEq)]
pub struct Undone {
    pub id: String,
    pub percent: f64,
}

/// One Folio book on the device (a key of `state.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct BookView {
    pub id: String,
    pub title: String,
    pub author: Option<String>,
    /// The server's number (percent), when it has said.
    pub progress: Option<f64>,
    /// `max(local sidecar mtime, server last-read)`, unix seconds.
    pub last_read: Option<u64>,
    /// SHA-256 of the verified small cover on disk.
    pub cover: Option<String>,
    /// SHA-256 of the verified large cover (the hero's), when there is one.
    pub cover_large: Option<String>,
    /// The file is on the device (a regular file).
    pub available: bool,
    /// The id of the reader it belongs to (the one who sent it); `None`: a
    /// shared book, or no reader profiles. Only ever one of the readers.
    pub owner: Option<String>,
    /// With reader positions in force: the place of every reader who has one
    /// in this book. A reader has one when the server holds a position of
    /// theirs, when a bookmark of theirs is on this Kindle, or when the
    /// book's one value is theirs (the owner's; everybody's in a shared book
    /// nobody holds). A reader without one has not started the book.
    /// `None` without reader positions: `progress` and `last_read` are the
    /// book's one value, the same for whoever looks.
    pub places: Option<Vec<Place>>,
    /// The active reader has a later page of this book on the website; their
    /// place has its percent.
    pub web: Option<WebPlace>,
    /// The children this book suits, by reader id.
    pub children: Vec<String>,
}

impl BookView {
    /// The place `reader` has in this book. `None` without reader positions
    /// too.
    fn place(&self, reader: &str) -> Option<&Place> {
        self.places
            .as_ref()?
            .iter()
            .find(|place| place.reader == reader)
    }

    /// The moment of the website's page that is behind the percent `reader`
    /// sees of this book, when it is one: what their button says (`w`).
    pub fn web_of(&self, reader: Option<&str>) -> Option<i64> {
        self.web
            .as_ref()
            .filter(|web| reader == Some(web.reader.as_str()))
            .map(|web| web.at)
    }

    /// How far `reader` is in this book and when they last read it: their
    /// own with reader positions in force (nothing when they have not
    /// started it), the book's one value otherwise and for nobody in
    /// particular.
    pub fn read_by(&self, reader: Option<&str>) -> (Option<f64>, Option<u64>) {
        match (&self.places, reader) {
            (Some(_), Some(reader)) => self
                .place(reader)
                .map_or((None, None), |place| (place.progress, place.last_read)),
            _ => (self.progress, self.last_read),
        }
    }
}

/// A wall-clock reading in the device's time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Local {
    pub year: i32,
    /// 1..=12
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

/// The window a page is drawn for (screen.rs decides which one it is).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Frame {
    /// The stock browser with its bars: 636 x 740, the page as it always was.
    #[default]
    Stock,
    /// Full screen, 636 x 848: no bar of the Kindle's, a header of our own.
    Full,
    /// Full screen with the Kindle's status bar laid over the header.
    Bar,
}

/// Everything `render` needs. Built by home.rs from local files only.
#[derive(Debug, Clone)]
pub struct PageModel {
    /// The window the page is drawn for.
    pub frame: Frame,
    /// The 64-hex path token (every link and form carries it).
    pub token: String,
    pub books: Vec<BookView>,
    /// The books the server announced that are not on the device yet.
    pub pending: Vec<Pending>,
    pub links: Vec<HomeLink>,
    /// `None`: opening books is possible.
    pub gate: Option<Gate>,
    /// `state.json` could not be read / the userstore guard fails.
    pub storage_ok: bool,
    pub sync: SyncStatus,
    pub free_bytes: Option<u64>,
    /// The Kindle's address in the network at home; `None`: no Wi-Fi, a child
    /// is reading, or this is not More.
    pub lan_address: Option<Ipv4Addr>,
    pub version: String,
    /// Local PAUSE or the server's pause.
    pub paused: bool,
    pub view: View,
    /// The Library page asked for (clamped when rendering).
    pub page: usize,
    pub notice: Option<Notice>,
    pub now: i64,
    /// Unix seconds to wall-clock (`local_time` in production).
    pub local: fn(i64) -> Option<Local>,
    /// `CATALOG=1`: the bar draws the Catalog cell and no owner cell.
    pub catalog: bool,
    /// Books on their way (titles announced plus books sent from the
    /// catalog), for the device cell of the catalog bar.
    pub on_way: usize,
    /// The reader profiles; `None`: fewer than two readers, and every page
    /// is the page 0.5.0 sent.
    pub people: Option<People>,
    /// What leads out of this reader's profile.
    pub leave: Leave,
    /// What `View::Resume` asks.
    pub question: Option<Question>,
    /// The book Home offers to go back in.
    pub undone: Option<Undone>,
    /// The Library tab and order asked for (resolved when rendering).
    pub shelf: Shelf,
    pub sort: Sort,
    /// The network, and what waits for it.
    pub net: Net,
}

// ---- ordering --------------------------------------------------------------

/// `last_read` of a book: the newer of the local sidecar's mtime (fresh even
/// offline) and the server's last-read time (a book read on another device).
pub fn combine_last_read(local_mtime: Option<u64>, server: Option<i64>) -> Option<u64> {
    let server = server
        .and_then(|secs| u64::try_from(secs).ok())
        .filter(|secs| *secs > 0);
    match (local_mtime.filter(|mtime| *mtime > 0), server) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Progress above this counts as finished, exactly as in Folio
/// (`Book::READING_FINISHED_THRESHOLD`): notes, indexes and adverts after the
/// last chapter keep most books from ever reaching 100%.
const FINISHED_ABOVE: f64 = 96.0;

/// Where a book stands, which is also its place in the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// File present, some progress or a read time.
    Reading,
    /// File present, never opened.
    New,
    /// File present, read to the end.
    Finished,
    /// Announced and tracked, but the file is not on the device.
    Missing,
}

impl Kind {
    fn rank(self) -> u8 {
        match self {
            Kind::Reading => 0,
            Kind::New => 1,
            Kind::Finished => 2,
            Kind::Missing => 3,
        }
    }
}

fn kind_from(available: bool, progress: Option<f64>, last_read: Option<u64>) -> Kind {
    if !available {
        Kind::Missing
    } else if progress.is_some_and(|value| value > FINISHED_ABOVE) {
        Kind::Finished
    } else if progress.is_some_and(|value| value > 0.0) || last_read.is_some() {
        Kind::Reading
    } else {
        Kind::New
    }
}

/// A book as one reader sees it (`reader`; `None`: nobody in particular),
/// with what the layout needs to know about it.
fn item_of<'a>(book: &'a BookView, reader: Option<&str>) -> Item<'a> {
    let (progress, last_read) = book.read_by(reader);
    let progress = progress.filter(|value| value.is_finite());
    Item {
        book,
        kind: kind_from(book.available, progress, last_read),
        title: display_title(&book.title),
        progress,
        last_read,
        web: book.web_of(reader),
    }
}

/// Where a book stands for `reader` (see [`BookView::read_by`]).
pub fn kind_of(book: &BookView, reader: Option<&str>) -> Kind {
    let (progress, last_read) = book.read_by(reader);
    kind_from(
        book.available,
        progress.filter(|value| value.is_finite()),
        last_read,
    )
}

/// A book with what the layout needs to know about it.
#[derive(Debug, Clone)]
pub struct Item<'a> {
    pub book: &'a BookView,
    pub kind: Kind,
    /// The title as shown (and sorted by): see [`display_title`].
    pub title: String,
    /// The percent the page shows (a finite number), and the last read: the
    /// own ones of the reader the item was arranged for.
    pub progress: Option<f64>,
    pub last_read: Option<u64>,
    /// The percent is the website's (see [`BookView::web_of`]).
    pub web: Option<i64>,
}

/// The one order Home and Library use: reading (newest first), new (by
/// title), finished (newest first), missing (by title).
pub fn arrange(books: &[BookView]) -> Vec<Item<'_>> {
    arrange_for(books, None)
}

/// The same order as one reader has it: with reader positions in force
/// where a book stands and when it was read are `reader`'s own.
pub fn arrange_for<'a>(books: &'a [BookView], reader: Option<&str>) -> Vec<Item<'a>> {
    let mut items: Vec<Item<'_>> = books.iter().map(|book| item_of(book, reader)).collect();
    items.sort_by(compare);
    items
}

fn compare(a: &Item<'_>, b: &Item<'_>) -> Ordering {
    let recent = || match a.kind {
        Kind::Reading | Kind::Finished => b.last_read.cmp(&a.last_read),
        Kind::New | Kind::Missing => Ordering::Equal,
    };
    a.kind
        .rank()
        .cmp(&b.kind.rank())
        .then_with(recent)
        .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        .then_with(|| a.book.id.cmp(&b.book.id))
}

// ---- titles --------------------------------------------------------------------

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A leading `[...]` or `(...)` tag of at most 40 characters is dropped when
/// at least 3 characters of title follow it.
fn without_tag(text: &str) -> String {
    let close = match text.chars().next() {
        Some('[') => ']',
        Some('(') => ')',
        _ => return text.to_string(),
    };
    let Some(at) = text
        .chars()
        .enumerate()
        .find(|(index, c)| *index > 0 && *c == close)
        .map(|(index, _)| index)
    else {
        return text.to_string();
    };
    let tag_len = at.saturating_add(1);
    if tag_len > 40 {
        return text.to_string();
    }
    let rest: String = text.chars().skip(tag_len).collect();
    let rest = rest.trim_matches(|c| " -\u{2013}\u{2014}_.:".contains(c));
    if rest.chars().count() >= 3 {
        rest.to_string()
    } else {
        text.to_string()
    }
}

/// The title as it is shown: whitespace collapsed, a leading `[Ebook - ITA]`
/// style tag dropped, `_emphasis_` underscores turned into spaces, edge
/// punctuation trimmed. Display only; never sent anywhere. Falls back to the
/// raw title when nothing is left.
pub fn display_title(raw: &str) -> String {
    let collapsed = collapse_spaces(raw);
    let untagged = without_tag(&collapsed);
    let spaced = collapse_spaces(&untagged.replace('_', " "));
    let trimmed = spaced.trim_matches(|c| " -\u{2013}\u{2014}.".contains(c));
    if trimmed.is_empty() {
        raw.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Size class of the hero title: `xl`, none, `md` or `sm`.
fn title_class(title: &str) -> &'static str {
    let chars = title.chars().count();
    let longest = title
        .split_whitespace()
        .map(|word| word.chars().count())
        .max()
        .unwrap_or(0);
    if chars <= 14 && longest <= 11 {
        " xl"
    } else if chars <= 34 && longest <= 15 {
        ""
    } else if chars <= 70 && longest <= 20 {
        " md"
    } else {
        " sm"
    }
}

/// `v0`..`v2`: which typeset cover a book without a picture gets.
pub fn variant(id: &str) -> u32 {
    id.bytes()
        .fold(0u32, |sum, byte| sum.wrapping_add(u32::from(byte)))
        % 3
}

// ---- wording -------------------------------------------------------------------

/// `42%`, `<1%`, `100%`; `None` when there is no usable number.
pub fn percent_text(progress: Option<f64>) -> Option<String> {
    let value = progress.filter(|value| value.is_finite())?;
    Some(if value > 0.0 && value < 1.0 {
        "<1%".to_string()
    } else {
        format!("{}%", bar_percent(value))
    })
}

/// The width of a progress bar: an integer 0..=100 computed here, never
/// request text.
pub fn bar_percent(value: f64) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    value.clamp(0.0, 100.0).round() as u32
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn month_name(month: u32) -> &'static str {
    month
        .checked_sub(1)
        .and_then(|index| MONTHS.get(index as usize))
        .copied()
        .unwrap_or("???")
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian). The inputs
/// come from `localtime_r` (a 32-bit year, month and day), so the i64
/// arithmetic cannot overflow.
#[allow(clippy::arithmetic_side_effects)]
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[allow(clippy::arithmetic_side_effects)] // two bounded day counts
fn day_gap(then: Local, now: Local) -> i64 {
    days_from_civil(now.year, now.month, now.day) - days_from_civil(then.year, then.month, then.day)
}

/// `today`, `yesterday`, `N days ago` (2..=30), else `9 Nov` (`9 Nov 2025` in
/// another year).
pub fn last_read_text(ts: u64, model: &PageModel) -> Option<String> {
    let then = (model.local)(i64::try_from(ts).ok()?)?;
    let now = (model.local)(model.now)?;
    Some(match day_gap(then, now) {
        gap if gap <= 0 => "today".to_string(),
        1 => "yesterday".to_string(),
        gap if gap <= 30 => format!("{gap} days ago"),
        _ if then.year == now.year => format!("{} {}", then.day, month_name(then.month)),
        _ => format!("{} {} {}", then.day, month_name(then.month), then.year),
    })
}

/// `today 14:32` / `yesterday 14:32` / `20 Dec 14:32`.
pub fn when_text(ts: i64, model: &PageModel) -> Option<String> {
    let then = (model.local)(ts)?;
    let now = (model.local)(model.now)?;
    let clock = format!("{:02}:{:02}", then.hour, then.minute);
    Some(match day_gap(then, now) {
        gap if gap <= 0 => format!("today {clock}"),
        1 => format!("yesterday {clock}"),
        _ => format!("{} {} {clock}", then.day, month_name(then.month)),
    })
}

/// `12 Dec 2026`: a date, for notes and highlights.
pub fn date_text(ts: i64, model: &PageModel) -> Option<String> {
    let then = (model.local)(ts)?;
    Some(format!(
        "{} {} {}",
        then.day,
        month_name(then.month),
        then.year
    ))
}

/// The sync cell's time: `22:41` today, `yesterday`, else `19 Dec`.
fn sync_when_text(ts: i64, model: &PageModel) -> Option<String> {
    let then = (model.local)(ts)?;
    let now = (model.local)(model.now)?;
    Some(match day_gap(then, now) {
        gap if gap <= 0 => format!("{:02}:{:02}", then.hour, then.minute),
        1 => "yesterday".to_string(),
        _ => format!("{} {}", then.day, month_name(then.month)),
    })
}

pub fn free_text(bytes: Option<u64>) -> Option<String> {
    let bytes = bytes?;
    Some(if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else {
        format!("{} MB", bytes / 1_000_000)
    })
}

/// `today 14:22 - ok` (with an em dash), the "Last sync" line on More. Without
/// a network the last sync that worked, and why there is none now.
fn last_sync_text(model: &PageModel) -> String {
    let status = &model.sync;
    let to_send = match model.net.waiting {
        0 => String::new(),
        count => format!(" \u{b7} {count} to send"),
    };
    if model.net.offline() {
        let when = model
            .net
            .synced
            .and_then(|ts| when_text(ts, model))
            .unwrap_or_else(|| "never".to_string());
        let why = if model.net.network == Network::Airplane {
            "airplane mode is on"
        } else {
            "no network now"
        };
        return format!("{when} \u{2014} {why}{to_send}");
    }
    let when = status.when.and_then(|ts| when_text(ts, model));
    let outcome = match status.outcome {
        PassOutcome::Never => None,
        PassOutcome::Ok => Some("ok".to_string()),
        PassOutcome::Errors => Some(format!("finished with {} error(s)", status.errors)),
        PassOutcome::Failed => Some("server unreachable".to_string()),
        PassOutcome::Paused => Some("paused".to_string()),
        PassOutcome::Frozen => Some("refused (firmware changed)".to_string()),
        PassOutcome::Guard => Some("storage not available".to_string()),
    };
    let mut text = match (when, outcome) {
        (Some(when), Some(outcome)) => format!("{when} \u{2014} {outcome}"),
        (None, Some(outcome)) => outcome,
        (Some(when), None) => when,
        (None, None) => "never".to_string(),
    };
    if status.running {
        text.push_str(" \u{b7} syncing now\u{2026}");
    }
    text.push_str(&to_send);
    text
}

// ---- escaping and encoding -------------------------------------------------

/// `& < > " '` -> entities. Applied to every dynamic string.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Every byte except `A-Z a-z 0-9 - . _ ~ /` becomes `%XX` (upper-case hex):
/// what appmgrd needs after `app://com.lab126.booklet.reader` (a raw space
/// gives an "Application Error"). Input is the absolute path's raw bytes.
pub fn percent_encode_path(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(*byte));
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

/// A book id as the server hands them out: 1..=64 of `[A-Za-z0-9_-]`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A lower-case SHA-256 hex digest.
pub fn valid_sha(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The wall clock in the device's time zone (`localtime_r`, like the log).
pub fn local_time(ts: i64) -> Option<Local> {
    let secs = libc::time_t::try_from(ts).ok()?;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut parts) }.is_null() {
        return None;
    }
    Some(Local {
        year: parts.tm_year.saturating_add(1900),
        month: u32::try_from(parts.tm_mon.saturating_add(1)).ok()?,
        day: u32::try_from(parts.tm_mday).ok()?,
        hour: u32::try_from(parts.tm_hour).ok()?,
        minute: u32::try_from(parts.tm_min).ok()?,
    })
}

// ---- the page --------------------------------------------------------------------

/// One resolved request: the view that is actually drawn, the page, and the
/// books in order.
struct Layout<'a> {
    model: &'a PageModel,
    token: &'a str,
    view: View,
    /// Library page, 1 for the other views.
    page: usize,
    pages: usize,
    /// The books of the shelf in view, in its order: the active reader's on
    /// Home, the tab's in Library. Without reader profiles, every book.
    items: Vec<Item<'a>>,
    /// Every book on this Kindle, whoever it belongs to.
    total: usize,
    /// Display titles of the books on the way to that shelf (on More: to
    /// this Kindle), sorted.
    pending: Vec<String>,
    can_open: bool,
    /// `Some`: People is on.
    people: Option<&'a People>,
    /// What is asked; only with `View::Resume`.
    question: Option<&'a Question>,
    /// The shelf in view: `Mine` everywhere but in a Library tab.
    shelf: Shelf,
    sort: Sort,
}

pub fn render(model: &PageModel) -> String {
    layout(model).document()
}

/// Has this Home a Library to go to?
pub fn has_library(model: &PageModel) -> bool {
    layout(model).has_library()
}

/// The bottom bar of a catalog screen (DESIGN.md 5.1, last column).
pub fn catalog_bar(model: &PageModel) -> String {
    layout(model).catalog_bar()
}

/// The name chip for the header of a catalog page; empty without People, and
/// on a page that fills the screen, which has it in [`full_header`].
pub fn chip(model: &PageModel) -> String {
    if model.frame != Frame::Stock {
        return String::new();
    }
    people_of(model)
        .map(|people| chip_html(token_of(model), people, false))
        .unwrap_or_default()
}

/// What the window adds to the class of the body: `full` for a page that
/// fills the screen, `over` as well while the Kindle's status bar lies over
/// it.
pub fn frame_class(frame: Frame) -> &'static str {
    match frame {
        Frame::Stock => "",
        Frame::Full => " full",
        Frame::Bar => " full over",
    }
}

/// The header of a page that fills the screen, the first thing in its body:
/// the reader's chip, the handle that lays the Kindle's status bar over it,
/// and Close. It is as tall as that bar, so the bar hides the header and
/// nothing else. `hidden`: the hidden fields that bring the same page back.
/// Empty in the stock window.
pub fn full_header(model: &PageModel, hidden: &str) -> String {
    if model.frame == Frame::Stock {
        return String::new();
    }
    let token = token_of(model);
    let chip = people_of(model)
        .map(|people| chip_html(token, people, false))
        .unwrap_or_default();
    header_html(token, &chip, hidden, "Show the status bar")
}

/// The header itself: `left`, then the handle in the middle (`hidden`: the
/// fields it posts, `does`: what it does, for a reader of the screen) and
/// Close on the right.
fn header_html(token: &str, left: &str, hidden: &str, does: &str) -> String {
    format!(
        "<div class='fh'>\n{left}\
         <form class='fg' method='post' action='/{token}/bar'>{hidden}\
         <button type='submit' aria-label='{does}'><i></i></button></form>\n\
         <form class='fc' method='post' action='/{token}/close'>\
         <button type='submit'>Close<i></i></button></form>\n</div>\n"
    )
}

/// What the page around a site has below its header.
pub struct SiteView {
    /// Markup of ours above the frame, or in its place.
    pub note: String,
    /// The address in the frame.
    pub frame: Option<String>,
    /// The page asks for itself again after so many seconds.
    pub refresh: Option<u32>,
}

impl SiteView {
    /// The site itself and nothing else.
    pub fn of(link: &HomeLink) -> SiteView {
        SiteView {
            note: String::new(),
            frame: Some(link.url.clone()),
            refresh: None,
        }
    }
}

/// The header of the page around a site, and of the kept copies that stand in
/// for it without a network (kept_page.rs).
pub fn site_header(token: &str, link: &HomeLink) -> String {
    let token = if valid_sha(token) { token } else { "" };
    let number = link.number;
    let left = format!(
        "<a class='fb' href='/{token}/home'>\u{2039} Folio</a>\n\
         <a class='fn' href='/{token}/site/{number}'>{}</a>\n",
        escape_html(&link.label)
    );
    header_html(
        token,
        &left,
        &format!("<input type='hidden' name='l' value='{number}'>"),
        "Show or hide the bars of the browser",
    )
}

/// A site of the owner in full screen: our header, and the site in a frame
/// under it. The page itself is ours and stays, so the header is there even
/// when the site is not. The frame takes what the header leaves of the
/// window, with the browser's bars away and with the bars back, and is the
/// only thing that scrolls.
///
/// The header leads back to Folio Home, and the site's name asks for the
/// site from its start again. The handle switches the browser's bars, which
/// changes nothing in the page.
///
/// The sandbox lets the site post its forms and keep its cookies. It runs no
/// script, cannot replace this page, and is not told where it is shown.
pub fn site_page(token: &str, link: &HomeLink, view: &SiteView) -> String {
    let header = site_header(token, link);
    let label = escape_html(&link.label);
    let frame = view.frame.as_deref().map_or_else(String::new, |address| {
        format!(
            "<iframe src='{}' sandbox='allow-forms allow-same-origin' referrerpolicy='no-referrer' title='{label}'></iframe>\n",
            escape_html(address)
        )
    });
    let refresh = view.refresh.map_or_else(String::new, |secs| {
        format!("<meta http-equiv='refresh' content='{secs}'>\n")
    });
    format!(
        "<!doctype html>\n<html lang='en'>\n<head>\n<meta charset='utf-8'>\n\
         <meta name='viewport' content='width=device-width, initial-scale=1'>\n{refresh}\
         <title>Folio</title>\n<style>{CSS}{FULL_CSS}{SITE_CSS}</style>\n</head>\n\
         <body class='site'>\n{header}{}{frame}\
         </body>\n</html>\n",
        view.note
    )
}

/// The link over the whole page while the Kindle's status bar is laid over
/// its header: any tap takes the bar away and does nothing else. `href`: the
/// same page without the bar, already escaped for an attribute. Empty in
/// every other window.
pub fn veil(model: &PageModel, href: &str) -> String {
    if model.frame != Frame::Bar {
        return String::new();
    }
    format!("<a class='ov' href='{href}' aria-label='Hide the status bar'></a>\n")
}

/// The reader whose Home this is; `None` without People.
pub fn active_reader(model: &PageModel) -> Option<&Reader> {
    people_of(model).and_then(|people| people.readers.get(people.active))
}

fn token_of(model: &PageModel) -> &str {
    if valid_sha(&model.token) {
        model.token.as_str()
    } else {
        ""
    }
}

/// The reader profiles when People is on: two or more readers, every id
/// fit for an attribute, and an active one among them.
fn people_of(model: &PageModel) -> Option<&People> {
    model.people.as_ref().filter(|people| {
        people.readers.len() >= 2
            && people.active < people.readers.len()
            && people
                .readers
                .iter()
                .all(|reader| valid_reader_id(&reader.id))
    })
}

/// Is a book of `owner` that suits `children` on the shelf of `reader`? A
/// child's shelf is exactly the books that suit them. On a grown-up's a
/// shared book is on everybody's, and `None` is the shelf of all.
fn shelved(owner: Option<&str>, children: &[String], reader: Option<&Reader>) -> bool {
    match (owner, reader) {
        (_, Some(reader)) if reader.child => children.contains(&reader.id),
        (Some(owner), Some(reader)) => owner == reader.id,
        _ => true,
    }
}

/// Is `book` on the shelf of `reader`? Their own books, the shared ones and,
/// with reader positions in force, the books of another reader they have
/// started. A child has started nothing that does not suit them.
fn on_shelf(book: &BookView, reader: Option<&Reader>) -> bool {
    shelved(book.owner.as_deref(), &book.children, reader)
        || reader.is_some_and(|reader| !reader.child && book.place(&reader.id).is_some())
}

/// The reader whose shelf `shelf` is; `None`: every book.
fn shelf_reader<'p>(shelf: &Shelf, people: Option<&'p People>) -> Option<&'p Reader> {
    let people = people?;
    match shelf {
        Shelf::Mine => people.readers.get(people.active),
        Shelf::Reader(id) => people.readers.iter().find(|reader| reader.id == *id),
        Shelf::All => None,
    }
}

fn by_title(a: &Item<'_>, b: &Item<'_>) -> Ordering {
    a.title
        .to_lowercase()
        .cmp(&b.title.to_lowercase())
        .then_with(|| a.book.id.cmp(&b.book.id))
}

/// By the author as shown, books without one last, then by title.
fn by_author(a: &Item<'_>, b: &Item<'_>) -> Ordering {
    let name = |item: &Item<'_>| item.book.author.as_deref().map(str::to_lowercase);
    let authors = match (name(a), name(b)) {
        (Some(first), Some(second)) => first.cmp(&second),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    authors.then_with(|| by_title(a, b))
}

fn layout(model: &PageModel) -> Layout<'_> {
    let token = token_of(model);
    let people = people_of(model);
    let active = people.and_then(|people| people.readers.get(people.active));
    // Every tab is drawn for the reader who is looking.
    let viewer = active.map(|reader| reader.id.as_str());
    let all = if model.storage_ok {
        arrange_for(&model.books, viewer)
    } else {
        Vec::new()
    };
    let total = all.len();
    let mut view = model.view;
    if view == View::Who && people.is_none() {
        view = View::Home;
    }
    if view == View::Code && (people.is_none() || !matches!(model.leave, Leave::Asking { .. })) {
        view = View::Home;
    }
    let question = model
        .question
        .as_ref()
        .filter(|question| view == View::Resume && model.gate.is_none() && valid_id(&question.id));
    if view == View::Resume && question.is_none() {
        view = View::Home;
    }
    // With reader profiles the Library is also the way to the other readers'
    // books, so it exists from the first book.
    let library_from = if people.is_some() { 1 } else { LIBRARY_FROM };
    if view == View::Library && total < library_from {
        view = View::Home;
    }
    let mut shelf = Shelf::Mine;
    if view == View::Library {
        if let (Some(people), Some(active)) = (people, active) {
            shelf = match &model.shelf {
                // A child has no way to anybody else's shelf.
                _ if active.child => Shelf::Mine,
                Shelf::Reader(id)
                    if active.id != *id && people.readers.iter().any(|reader| reader.id == *id) =>
                {
                    Shelf::Reader(id.clone())
                }
                Shelf::All => Shelf::All,
                _ => Shelf::Mine,
            };
        }
    }
    let mut items: Vec<Item<'_>> = {
        let reader = shelf_reader(&shelf, people);
        all.into_iter()
            .filter(|item| on_shelf(item.book, reader))
            .collect()
    };
    if view == View::Home && items.first().is_some_and(|item| item.kind == Kind::Missing) {
        // Nothing can be a hero: the whole shelf is the page.
        view = View::Library;
    }
    let sort = if people.is_some() && view == View::Library {
        model.sort
    } else {
        Sort::Recent
    };
    match sort {
        Sort::Recent => {}
        Sort::Title => items.sort_by(by_title),
        Sort::Author => items.sort_by(by_author),
    }
    let pages = items.len().div_ceil(PAGE_SIZE).max(1);
    let page = if view == View::Library {
        model.page.clamp(1, pages)
    } else {
        1
    };
    let mut pending: Vec<String> = if model.storage_ok {
        // More lists what is on the way to this Kindle, whoever it is for.
        let reader = if view == View::More {
            None
        } else {
            shelf_reader(&shelf, people)
        };
        model
            .pending
            .iter()
            .filter(|pending| shelved(pending.owner.as_deref(), &pending.children, reader))
            .map(|pending| display_title(&pending.title))
            .collect()
    } else {
        Vec::new()
    };
    pending.sort_by_key(|title| title.to_lowercase());
    Layout {
        model,
        token,
        view,
        page,
        pages,
        items,
        total,
        pending,
        can_open: model.gate.is_none(),
        people,
        question,
        shelf,
        sort,
    }
}

/// The URL of the question about the book `id`, for an attribute. `undo`: about
/// the way back.
fn question_href(token: &str, id: &str, undo: bool) -> String {
    format!(
        "/{token}/home?v=resume&amp;id={id}{}",
        if undo { "&amp;at=undo" } else { "" }
    )
}

/// The hidden fields of the question's page: the book, the view, and what is
/// said about it (`at`).
fn question_fields(question: &Question, at: Option<&str>) -> String {
    let mut out = format!(
        "<input type='hidden' name='id' value='{}'><input type='hidden' name='v' value='resume'>\
         <input type='hidden' name='p' value='1'>",
        escape_html(&question.id)
    );
    if let Some(at) = at {
        out.push_str(&format!("<input type='hidden' name='at' value='{at}'>"));
    }
    out
}

/// `""` for one, `"s"` otherwise.
fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// The letter a reader is drawn with: the first letter or digit of the name.
fn monogram_of(name: &str) -> String {
    let letter = initial(name);
    if letter.is_empty() {
        "\u{b7}".to_string()
    } else {
        letter
    }
}

/// A reader's name where room is short (the chip, a tab, a cover's label):
/// the first word, at most twelve characters.
fn first_name(name: &str) -> String {
    let word = name.split_whitespace().next().unwrap_or(name);
    if word.chars().count() > 12 {
        let mut cut: String = word.chars().take(11).collect();
        cut.push('\u{2026}');
        cut
    } else {
        word.to_string()
    }
}

/// `first_name`, unless two readers would then read the same: the whole name.
pub fn short_name(people: &People, reader: &Reader) -> String {
    let short = first_name(&reader.name);
    let same = people
        .readers
        .iter()
        .filter(|other| first_name(&other.name) == short)
        .count();
    if same > 1 {
        reader.name.clone()
    } else {
        short
    }
}

/// The label over a cover that says whose the book is; empty when `owner` is
/// none of the readers.
fn owner_label(people: &People, owner: &str) -> String {
    people
        .readers
        .iter()
        .find(|reader| reader.id == owner)
        .map(|reader| {
            format!(
                "<em class='ob'>{}</em>",
                escape_html(&short_name(people, reader))
            )
        })
        .unwrap_or_default()
}

/// The name chip: whose page this is, and one tap to the People screen.
/// `corner`: laid over the top right corner of the page (Home) instead of
/// standing in the line it is written in.
fn chip_html(token: &str, people: &People, corner: bool) -> String {
    let Some(reader) = people.readers.get(people.active) else {
        return String::new();
    };
    format!(
        "<a class='chip{}' href='/{token}/home?v=who'><b>{}</b><span>{}</span></a>\n",
        if corner { " at" } else { "" },
        escape_html(&monogram_of(&reader.name)),
        escape_html(&short_name(people, reader))
    )
}

/// `45 min`, `2 h`, `1 h 35 min`.
fn duration_text(minutes: u32) -> String {
    let hours = minutes.checked_div(60).unwrap_or(0);
    let rest = minutes.checked_rem(60).unwrap_or(0);
    match (hours, rest) {
        (0, rest) => format!("{rest} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, rest) => format!("{hours} h {rest} min"),
    }
}

/// What a band says and where it leads.
struct Band {
    lead: Cow<'static, str>,
    rest: &'static str,
    /// `Some((label, href))`: the band is a link.
    action: Option<(&'static str, String)>,
    grey: bool,
}

impl Layout<'_> {
    fn count(&self) -> usize {
        self.items.len()
    }

    /// The page fills the screen and has a header of its own.
    fn full(&self) -> bool {
        self.model.frame != Frame::Stock
    }

    /// The reader whose Home this is, with People on.
    fn active(&self) -> Option<&Reader> {
        self.people
            .and_then(|people| people.readers.get(people.active))
    }

    /// A child is reading.
    fn child(&self) -> bool {
        self.active().is_some_and(|reader| reader.child)
    }

    /// Reader positions are in force: the books carry each reader's place.
    fn positions(&self) -> bool {
        self.people.is_some() && self.model.books.iter().any(|book| book.places.is_some())
    }

    /// Is there a Library to go to? From seven books; with reader profiles
    /// from the first, since it is also where the other readers' books are.
    fn has_library(&self) -> bool {
        let from = if self.people.is_some() {
            1
        } else {
            LIBRARY_FROM
        };
        self.total >= from
    }

    // -- urls and forms --

    /// The URL of a view, for an attribute (`&` is already `&amp;`). The
    /// Library keeps the tab and the order in view.
    fn href(&self, view: View, page: usize) -> String {
        let token = self.token;
        match view {
            View::Home => format!("/{token}/home"),
            View::More => format!("/{token}/home?v=more"),
            View::Who => format!("/{token}/home?v=who"),
            View::Code => format!("/{token}/home?v=code"),
            View::Resume => self.question.map_or_else(
                || format!("/{token}/home"),
                |question| question_href(token, &question.id, question.undo),
            ),
            View::Library => lib_href(token, &self.shelf, self.sort, page),
        }
    }

    fn here(&self) -> String {
        self.href(self.view, self.page)
    }

    /// The same for a page that refreshes itself more than once: `r` says that
    /// nobody has touched it.
    fn here_again(&self) -> String {
        let here = self.here();
        let joint = if here.contains('?') { "&amp;" } else { "?" };
        format!("{here}{joint}r=1")
    }

    /// Where a link of the owner leads, for an attribute. From a page that
    /// fills the screen it goes through the daemon: to the page that shows
    /// the site under a header of ours, or, for a link without one, to the
    /// site itself once the browser has its bars back (it has no header of
    /// ours and no way back). The daemon finds the link by its number; the
    /// request never carries a URL.
    fn link_href(&self, link: &HomeLink) -> String {
        if !self.full() {
            escape_html(&link.url)
        } else if link.frame.is_some() {
            format!("/{}/site/{}", self.token, link.number)
        } else {
            format!("/{}/out?l={}", self.token, link.number)
        }
    }

    /// The hidden fields of a button that opens a book: [`Layout::hidden`],
    /// and which page of the website its percent was, when it was one.
    fn opening(&self, item: &Item<'_>) -> String {
        let mut out = self.hidden(Some(&item.book.id));
        if let Some(at) = item.web {
            out.push_str(&format!("<input type='hidden' name='w' value='{at}'>"));
        }
        out
    }

    /// The hidden fields every form carries so the answer returns here.
    fn hidden(&self, id: Option<&str>) -> String {
        if let (Some(question), None) = (self.question, id) {
            return question_fields(question, question.undo.then_some("undo"));
        }
        let mut out = String::new();
        if let Some(id) = id {
            out.push_str(&format!(
                "<input type='hidden' name='id' value='{}'>",
                escape_html(id)
            ));
        }
        out.push_str(&format!(
            "<input type='hidden' name='v' value='{}'><input type='hidden' name='p' value='{}'>",
            self.view.code(),
            self.page
        ));
        // A Library tab and its order travel too, so the answer returns to
        // the same shelf; the default shelf adds nothing.
        if let Some(code) = self.shelf.code() {
            out.push_str(&format!(
                "<input type='hidden' name='t' value='{}'>",
                escape_html(code)
            ));
        }
        if self.sort != Sort::Recent {
            out.push_str(&format!(
                "<input type='hidden' name='s' value='{}'>",
                self.sort.code()
            ));
        }
        out
    }

    // -- the document --

    fn document(&self) -> String {
        let model = self.model;
        let band = self.band();
        let mut out = String::with_capacity(16 * 1024);
        out.push_str("<!doctype html>\n<html lang='en'>\n<head>\n<meta charset='utf-8'>\n");
        out.push_str("<meta name='viewport' content='width=device-width, initial-scale=1'>\n");
        if model.net.connecting {
            out.push_str(&format!(
                "<meta http-equiv='refresh' content='{CONNECT_REFRESH_SECS};url={}'>\n",
                self.here_again()
            ));
        } else if model.notice == Some(Notice::Sync) && !model.net.offline() {
            out.push_str(&format!(
                "<meta http-equiv='refresh' content='{SYNC_REFRESH_SECS};url={}'>\n",
                self.here()
            ));
        }
        out.push_str("<title>Folio</title>\n<style>");
        out.push_str(CSS);
        if model.catalog {
            out.push_str(CATALOG_BAR_CSS);
        }
        if self.people.is_some() {
            out.push_str(PEOPLE_CSS);
        }
        // A child's Home also has books of other readers, under their names.
        if self.positions() || self.child() {
            out.push_str(POSITIONS_CSS);
        }
        if self.view == View::Code {
            out.push_str(CODE_CSS);
        }
        if self.view == View::Resume {
            out.push_str(RESUME_CSS);
        }
        if self.full() {
            out.push_str(FULL_CSS);
        }
        out.push_str("</style>\n</head>\n");
        let readers = self.people.map_or(0, |people| people.readers.len());
        let class = match self.view {
            View::Home => "home".to_string(),
            View::Library if self.people.is_some() => "lib pp".to_string(),
            View::Library => "lib".to_string(),
            View::More => "more".to_string(),
            View::Who => format!("ppl n{readers}"),
            View::Code => "code".to_string(),
            View::Resume => "rsm".to_string(),
        };
        out.push_str(&format!(
            "<body class='{class}{}{}'>\n",
            if band.is_some() { " b" } else { "" },
            frame_class(model.frame)
        ));
        if self.full() {
            out.push_str(&full_header(model, &self.hidden(None)));
        }
        let banded = band.is_some();
        if let Some(band) = band {
            out.push_str(&self.band_html(&band));
        }
        match self.view {
            View::More => self.more(&mut out, banded),
            View::Library => self.library(&mut out, banded),
            View::Home => self.home(&mut out, banded),
            View::Who => self.who(&mut out),
            View::Code => self.code(&mut out),
            View::Resume => self.ask(&mut out),
        }
        out.push_str(&self.bar());
        if self.full() {
            out.push_str(&veil(model, &self.here()));
        }
        out.push_str("</body>\n</html>\n");
        out
    }

    /// At most one band. The storage notice wins, then the answer to a
    /// button, then the gate, then a book Folio refused when it was sent later,
    /// then the way back from the website's page.
    fn band(&self) -> Option<Band> {
        let model = self.model;
        if !model.storage_ok {
            return Some(Band {
                lead: "Storage is busy.".into(),
                rest: "Unplug USB, then tap Refresh.",
                action: Some(("Refresh", self.here())),
                grey: false,
            });
        }
        // The answer of the People screen exists only with People on, and
        // the keypad's only on the keypad.
        let notice = model.notice.filter(|notice| match notice {
            Notice::NoReader => self.people.is_some(),
            Notice::WrongCode => self.view == View::Code,
            _ => true,
        });
        if let Some((lead, rest, action)) = notice.and_then(Notice::band) {
            return Some(Band {
                lead: lead.into(),
                rest,
                action: Some((action, self.here())),
                grey: false,
            });
        }
        if let Some(gate) = model.gate {
            let (lead, rest) = gate.band();
            return Some(Band {
                lead: lead.into(),
                rest,
                action: None,
                grey: true,
            });
        }
        if let Some(band) = self.refused_band() {
            return Some(band);
        }
        let undone = model
            .undone
            .as_ref()
            .filter(|undone| self.view == View::Home && valid_id(&undone.id))?;
        Some(Band {
            lead: format!(
                "Opened at {} from the website.",
                percent_text(Some(undone.percent))?
            )
            .into(),
            rest: "",
            action: Some(("Change", question_href(self.token, &undone.id, true))),
            grey: false,
        })
    }

    /// A book was sent without a network, and Folio refused it when it was
    /// asked. The link leads to the book's page, which says why.
    fn refused_band(&self) -> Option<Band> {
        let refused = self
            .model
            .net
            .refused
            .as_ref()
            .filter(|refused| self.view == View::Home && valid_book_id(&refused.book.id))?;
        let title = display_title(&refused.book.title);
        let title = if title.chars().count() > BAND_TITLE {
            let mut cut: String = title.chars().take(BAND_TITLE).collect();
            cut.push('\u{2026}');
            cut
        } else {
            title
        };
        let mut href = format!("/{}/cat?k=book:{}", self.token, refused.book.id);
        if !refused.why.is_empty() {
            href.push_str(&format!("&amp;n={}", escape_html(&refused.why)));
        }
        Some(Band {
            lead: format!("\u{201c}{title}\u{201d} could not be sent.").into(),
            rest: "",
            action: Some(("Why", href)),
            grey: false,
        })
    }

    fn band_html(&self, band: &Band) -> String {
        let rest = if band.rest.is_empty() {
            String::new()
        } else {
            format!(" {}", escape_html(band.rest))
        };
        let text = format!("<span><b>{}</b>{rest}</span>", escape_html(&band.lead));
        match &band.action {
            Some((label, href)) => format!(
                "<a class='band{}' href='{href}'>{text}<i>{}</i></a>\n",
                if band.grey { " gate" } else { "" },
                escape_html(label)
            ),
            None => format!("<p class='band gate'>{text}</p>\n"),
        }
    }

    // -- where to go on --

    /// `Where do you want to continue?`: the website's page and the Kindle's,
    /// a button each. After the book was opened at the website's page the two
    /// are to go back and to stay.
    fn ask(&self, out: &mut String) {
        let Some(question) = self.question else {
            return;
        };
        if let Some(people) = self.people.filter(|_| !self.full()) {
            out.push_str(&chip_html(self.token, people, true));
        }
        let far = |page: &Where| percent_text(Some(page.percent)).unwrap_or_default();
        let when = |page: &Where| {
            page.at
                .and_then(|at| when_text(at, self.model))
                .map(|when| format!(" \u{b7} {when}"))
                .unwrap_or_default()
        };
        let website = far(&question.website);
        let website = match (question.undo, question.certain) {
            (true, _) => format!("Keep {website}"),
            (false, true) => website,
            (false, false) => format!("about {website}"),
        };
        let from = format!("from the website{}", when(&question.website));
        let (kindle, left) = match (&question.kindle, question.undo) {
            (Some(page), true) => (
                format!("Go back to {}", far(page)),
                "where the Kindle was before".to_string(),
            ),
            (Some(page), false) => {
                (far(page), format!("where you left the Kindle{}", when(page)))
            }
            (None, true) => (
                "Go back to the beginning".to_string(),
                "the book was new on this Kindle".to_string(),
            ),
            (None, false) => (
                "Start".to_string(),
                "at the beginning of the book".to_string(),
            ),
        };
        let (at_website, at_kindle) = if question.undo { ("keep", "undo") } else { ("web", "kindle") };
        let mut buttons = [
            self.answer(question, at_website, &website, &from),
            self.answer(question, at_kindle, &kindle, &left),
        ];
        if question.kindle_first {
            buttons.reverse();
        }
        out.push_str(&format!(
            "<div class='gap'></div>\n<div class='qs'>\n<h1>Where do you want to continue?</h1>\n\
             <p>{}</p>\n{}<a href='/{}/home'>Back</a>\n</div>\n<div class='gap'></div>\n",
            escape_html(&display_title(&question.title)),
            buttons.concat(),
            self.token
        ));
    }

    /// One answer to the question: how far the page is, and where it is from.
    fn answer(&self, question: &Question, at: &str, far: &str, from: &str) -> String {
        let said = question
            .website
            .at
            .filter(|_| !question.undo)
            .map(|at| format!("<input type='hidden' name='w' value='{at}'>"))
            .unwrap_or_default();
        format!(
            "<form method='post' action='/{}/open'>{}{said}<button type='submit'><b>{}</b><span>{}</span></button></form>\n",
            self.token,
            question_fields(question, Some(at)),
            escape_html(far),
            escape_html(from)
        )
    }

    // -- Home --

    fn home(&self, out: &mut String, banded: bool) {
        let count = self.count();
        if !self.model.storage_ok {
            out.push_str("<div class='gap'></div>\n");
            return;
        }
        if let Some(people) = self.people.filter(|_| !self.full()) {
            out.push_str(&chip_html(self.token, people, true));
        }
        let Some(first) = self.items.first().filter(|item| item.kind != Kind::Missing) else {
            self.empty(out);
            return;
        };
        if count == 1 {
            out.push_str("<div class='gap'></div>\n");
            out.push_str(&self.hero(first, true));
            out.push_str("<div class='gap'></div>\n");
            return;
        }
        out.push_str(&self.hero(first, false));
        out.push_str("<div class='gap'></div>\n");
        let left = if count >= LIBRARY_FROM {
            "Next on the shelf"
        } else {
            "Also on this Kindle"
        };
        self.label(out, banded, left, &self.counts());
        if count <= LIST_ROWS.saturating_add(1) {
            let mut rows = String::new();
            let others = self.items.iter().skip(1);
            let shown = others.clone().count();
            for item in others {
                rows.push_str(&self.row(item));
            }
            let free = LIST_ROWS.saturating_sub(shown);
            for title in self.pending.iter().take(free) {
                rows.push_str(&pending_row(title));
            }
            out.push_str(&format!("<div class='rows'>\n{rows}</div>\n"));
            out.push_str("<div class='gap'></div>\n");
        } else {
            let take = ROW_SLOTS;
            let mut slots: Vec<String> = self
                .items
                .iter()
                .skip(1)
                .take(take)
                .map(|item| self.slot(item))
                .collect();
            let free = ROW_SLOTS.saturating_sub(slots.len());
            slots.extend(self.pending_tiles(free));
            out.push_str(&shelf_rows(&slots));
            out.push_str("<div class='gap s'></div>\n");
        }
    }

    fn label(&self, out: &mut String, banded: bool, left: &str, right: &str) {
        if banded {
            return;
        }
        out.push_str(&format!(
            "<div class='lab'><b>{}</b><span>{}</span></div>\n",
            escape_html(left),
            escape_html(right)
        ));
    }

    /// `3 books`, plus ` · 1 file missing` and ` · 2 on the way` when non-zero.
    fn counts(&self) -> String {
        let count = self.count();
        let mut text = if count == 1 {
            "1 book".to_string()
        } else {
            format!("{count} books")
        };
        let missing = self
            .items
            .iter()
            .filter(|item| item.kind == Kind::Missing)
            .count();
        if missing > 0 {
            text.push_str(&format!(
                " \u{b7} {missing} file{} missing",
                if missing == 1 { "" } else { "s" }
            ));
        }
        if !self.pending.is_empty() {
            text.push_str(&format!(" \u{b7} {} on the way", self.pending.len()));
        }
        text
    }

    /// Home of a reader who has no book on this Kindle while other readers
    /// do: say so, and lead to the catalog and to everybody's books.
    fn empty_shelf(&self, out: &mut String, people: &People, reader: &Reader) {
        let name = short_name(people, reader);
        let pending = self.pending.len();
        let others = self.total;
        let (headline, text) = if pending == 0 {
            (
                format!("No books for {name} yet"),
                format!(
                    "A book {name} sends to this Kindle lands here. The other readers have {others} book{} on it.",
                    plural(others)
                ),
            )
        } else {
            (
                "On the way".to_string(),
                // Not "for <name>": a book that is not yet known to be
                // anybody's is on its way to every reader's Home.
                format!(
                    "{pending} book{} arrive{} at the next sync.",
                    plural(pending),
                    if pending == 1 { "s" } else { "" }
                ),
            )
        };
        let browse = if self.model.catalog {
            format!(
                "<a href='/{}/cat'><span class='cta'>Browse the Folio catalog</span></a>\n",
                self.token
            )
        } else {
            String::new()
        };
        let everyone = format!(
            "<a href='{}'><span class='cta{}'>See everyone&#39;s books</span></a>\n",
            lib_href(self.token, &Shelf::All, Sort::Recent, 1),
            if self.model.catalog { " alt" } else { "" }
        );
        out.push_str("<div class='gap s'></div>\n<div class='empty'>");
        out.push_str("<div class='row5'>");
        out.push_str(&"<span class='tc ghost'></span>".repeat(ROW_SLOTS));
        out.push_str("</div>\n");
        out.push_str(&format!(
            "<h1>{}</h1><p>{}</p>\n{browse}{everyone}</div>\n<div class='gap'></div>\n",
            escape_html(&headline),
            escape_html(&text)
        ));
    }

    fn empty(&self, out: &mut String) {
        if let (Some(people), Some(reader), true) = (self.people, self.active(), self.total > 0) {
            self.empty_shelf(out, people, reader);
            return;
        }
        let model = self.model;
        let pending = self.pending.len();
        let offline = model.net.offline();
        let (headline, text) = if pending == 0 {
            (
                "No books yet".to_string(),
                if offline {
                    "Send a book to this Kindle from Folio. It lands here when the Kindle is online."
                } else {
                    "Send a book to this Kindle from Folio, then tap Sync now. It lands here, cover first."
                }
                .to_string(),
            )
        } else {
            (
                "On the way".to_string(),
                format!(
                    "{pending} book{} arrive{} {}.",
                    if pending == 1 { "" } else { "s" },
                    if pending == 1 { "s" } else { "" },
                    if offline { "when the Kindle is online" } else { "at the next sync" }
                ),
            )
        };
        let slab = if self.sync_paused() {
            "<span class='cta off'>Sync paused</span>\n".to_string()
        } else if offline && !model.net.connecting {
            if model.net.network == Network::Airplane {
                format!(
                    "<form method='post' action='/{}/wifi'>{}<button type='submit'><span class='cta'>Turn on Wi-Fi</span></button></form>\n",
                    self.token,
                    self.hidden(None)
                )
            } else {
                String::new()
            }
        } else if self.sync_requested() || model.sync.running || model.net.connecting {
            format!(
                "<a href='{}'><span class='cta'>Refresh</span></a>\n",
                self.here()
            )
        } else {
            format!(
                "<form method='post' action='/{}/sync'>{}<button type='submit'><span class='cta'>Sync now</span></button></form>\n",
                self.token,
                self.hidden(None)
            )
        };
        let browse = if model.catalog {
            format!(
                "<a href='/{}/cat'><span class='cta alt'>Browse the Folio catalog</span></a>\n",
                self.token
            )
        } else {
            String::new()
        };
        out.push_str("<div class='gap s'></div>\n<div class='empty'>");
        out.push_str("<div class='row5'>");
        out.push_str(&"<span class='tc ghost'></span>".repeat(ROW_SLOTS));
        out.push_str("</div>\n");
        out.push_str(&format!(
            "<h1>{}</h1><p>{}</p>\n{slab}{browse}</div>\n<div class='gap'></div>\n",
            escape_html(&headline),
            escape_html(&text)
        ));
    }

    // -- covers --

    fn picture(&self, sha: Option<&str>) -> Option<String> {
        sha.filter(|sha| valid_sha(sha))
            .map(|sha| format!("<img src='/{}/cover/{sha}.jpg' alt=''>", self.token))
    }

    /// The picture of a book, or `None` when it must be typeset (no cover,
    /// or the file is missing from the device).
    fn small_picture(&self, item: &Item<'_>) -> Option<String> {
        if item.kind == Kind::Missing {
            return None;
        }
        self.picture(item.book.cover.as_deref())
    }

    fn typeset(item: &Item<'_>, author: bool) -> String {
        let class = if item.kind == Kind::Missing {
            "tc gone".to_string()
        } else {
            format!("tc v{}", variant(&item.book.id))
        };
        let by = item
            .book
            .author
            .as_deref()
            .filter(|_| author)
            .map(|name| format!("<s>{}</s>", escape_html(name)))
            .unwrap_or_default();
        format!(
            "<span class='{class}'><u>{}</u>{by}</span>",
            escape_html(&item.title)
        )
    }

    /// The hero's cover when there is no picture: the title and the author
    /// stand right beside it at full size, so it carries only a large
    /// initial over a short rule, in the book's frame variant.
    fn monogram(item: &Item<'_>) -> String {
        let letter = initial(&item.title);
        if letter.is_empty() {
            // No letter or digit to show: the frame with the rule centred.
            return format!(
                "<span class='tc mono bare v{}'><s></s></span>",
                variant(&item.book.id)
            );
        }
        format!(
            "<span class='tc mono v{}'><u>{}</u><s></s></span>",
            variant(&item.book.id),
            escape_html(&letter)
        )
    }

    // -- hero --

    fn hero(&self, item: &Item<'_>, solo: bool) -> String {
        let book = item.book;
        let openable = self.can_open && valid_id(&book.id);
        let started = item.progress.is_some_and(|value| value > 0.0) || item.last_read.is_some();
        let read = item
            .last_read
            .and_then(|ts| last_read_text(ts, self.model))
            .map(|text| format!("read {text}"));
        let kicker = if !openable {
            if started {
                "Last read"
            } else {
                "New"
            }
        } else {
            match item.kind {
                Kind::Reading => "Reading now",
                Kind::Finished => "Finished",
                Kind::New | Kind::Missing => "New",
            }
        };
        let slab = match (openable, item.kind) {
            (false, _) => "Open it from the Kindle Library",
            (true, Kind::Reading) => "Continue reading",
            (true, Kind::Finished) => "Read again",
            (true, Kind::New | Kind::Missing) => "Start reading",
        };
        let percent = match item.kind {
            Kind::Reading => percent_text(item.progress.filter(|value| *value > 0.0)),
            Kind::Finished => Some("100%".to_string()),
            Kind::New | Kind::Missing => None,
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(percent) = percent {
            parts.push(format!("<b>{}</b>", escape_html(&percent)));
        }
        if item.web.is_some() {
            parts.push("from the website".to_string());
        } else if let Some(read) = &read {
            parts.push(escape_html(read));
        }
        let progress = if parts.is_empty() {
            if started {
                String::new()
            } else {
                "Not started yet".to_string()
            }
        } else {
            parts.join(" \u{b7} ")
        };
        let width = match (item.kind, item.progress) {
            (Kind::Finished, _) => 100,
            (Kind::Reading, value) => value.map_or(0, bar_percent).max(2),
            _ => 0,
        };
        let cover = format!(
            "<span class='hcv'>{}{}</span>",
            self.picture(book.cover_large.as_deref())
                .or_else(|| self.picture(book.cover.as_deref()))
                .unwrap_or_else(|| Layout::monogram(item)),
            self.lent_by(book)
        );
        let author = book
            .author
            .as_deref()
            .map(|name| format!("<span class='ha'>{}</span>", escape_html(name)))
            .unwrap_or_default();
        let inner = format!(
            "<span class='hrow'>{cover}<span class='hmeta'>\
             <span class='htop'><span class='kick'>{}</span><span class='ht{}'>{}</span>{author}</span>\
             <span class='hbot'><span class='hp'>{progress}</span>\
             <span class='pb'><span style='width:{width}%'></span></span>\
             <span class='cta{}'>{}</span></span></span></span>",
            escape_html(kicker),
            title_class(&item.title),
            escape_html(&item.title),
            if openable { "" } else { " off" },
            escape_html(slab)
        );
        let class = if solo { "hero solo" } else { "hero" };
        if openable {
            format!(
                "<form class='{class}' method='post' action='/{}/open'>{}<button type='submit'>{inner}</button></form>\n",
                self.token,
                self.opening(item)
            )
        } else {
            format!("<div class='{class}'><span class='dead'>{inner}</span></div>\n")
        }
    }

    // -- shelf slots --

    fn openable(&self, item: &Item<'_>) -> bool {
        self.can_open && item.kind != Kind::Missing && valid_id(&item.book.id)
    }

    /// The owner's name over the cover of a book on the active reader's own
    /// shelf that belongs to another reader: one they have started (reader
    /// positions). Empty for their own books and the shared ones.
    fn lent_by(&self, book: &BookView) -> String {
        let (Some(people), Some(active)) = (self.people, self.active()) else {
            return String::new();
        };
        book.owner
            .as_deref()
            .filter(|owner| *owner != active.id)
            .map(|owner| owner_label(people, owner))
            .unwrap_or_default()
    }

    /// `[mini bar] 10%`, `Read 3 days ago`, `New`, `Finished`, `File missing`.
    fn slot_status(&self, item: &Item<'_>) -> String {
        match item.kind {
            Kind::Missing => "<b>File missing</b>".to_string(),
            Kind::New => "<b>New</b>".to_string(),
            Kind::Finished => "Finished".to_string(),
            Kind::Reading => {
                if let Some(value) = item.progress.filter(|value| *value > 0.0) {
                    format!(
                        "<span class='mb'><i style='width:{}%'></i></span><b>{}</b>",
                        bar_percent(value).max(6),
                        escape_html(&percent_text(Some(value)).unwrap_or_default())
                    )
                } else {
                    let read = item.last_read.and_then(|ts| last_read_text(ts, self.model));
                    escape_html(&read.map_or_else(String::new, |read| format!("Read {read}")))
                }
            }
        }
    }

    fn slot(&self, item: &Item<'_>) -> String {
        let picture = self.small_picture(item);
        let caption = match &picture {
            Some(_) => item.title.clone(),
            None => item.book.author.clone().unwrap_or_default(),
        };
        let cover = picture.unwrap_or_else(|| Layout::typeset(item, false));
        let inner = format!(
            "<span class='cv'>{cover}{}</span><span class='st'>{}</span><span class='ss'>{}</span>",
            self.lent_by(item.book),
            escape_html(&caption),
            self.slot_status(item)
        );
        if self.openable(item) {
            format!(
                "<form class='slot' method='post' action='/{}/open'>{}<button type='submit'>{inner}</button></form>\n",
                self.token,
                self.opening(item)
            )
        } else {
            let dim = if item.kind == Kind::Missing {
                " dim"
            } else {
                ""
            };
            format!("<div class='slot{dim}'><span class='dead'>{inner}</span></div>\n")
        }
    }

    /// Tiles for the books on the way: one each when they all fit in `free`
    /// slots, else a single summary tile; none without a free slot.
    fn pending_tiles(&self, free: usize) -> Vec<String> {
        let tile = |class: &str, text: &str, caption: &str| {
            format!(
                "<div class='slot dim'><span class='dead'><span class='cv'><span class='tc ghost{class}'><u>{text}</u></span></span>\
                 <span class='st'>{}</span><span class='ss'>At next sync</span></span></div>\n",
                escape_html(caption)
            )
        };
        let total = self.pending.len();
        if total == 0 || free == 0 {
            Vec::new()
        } else if total <= free {
            self.pending
                .iter()
                .map(|title| tile("", "On<br>the way", title))
                .collect()
        } else {
            vec![tile(
                " n",
                &format!("<b>{total}</b>on<br>the way"),
                &self.pending.join(", "),
            )]
        }
    }

    // -- list rows --

    fn row(&self, item: &Item<'_>) -> String {
        let book = item.book;
        let cover = match self.small_picture(item) {
            Some(img) => img,
            None => {
                let letter = initial(&item.title);
                let class = if item.kind == Kind::Missing {
                    "tc gone".to_string()
                } else {
                    format!("tc v{}", variant(&book.id))
                };
                format!(
                    "<span class='{class}'><u>{}</u></span>",
                    escape_html(&letter)
                )
            }
        };
        let read = item
            .last_read
            .and_then(|ts| last_read_text(ts, self.model))
            .map(|text| format!("read {text}"));
        let mut meta: Vec<String> = Vec::new();
        if let Some(author) = &book.author {
            meta.push(author.clone());
        }
        match item.kind {
            Kind::Missing => meta.push("file is not on this Kindle".to_string()),
            _ => meta.extend(read),
        }
        let sub = if meta.is_empty() {
            String::new()
        } else {
            format!(
                "<span class='ra'>{}</span>",
                escape_html(&meta.join(" \u{b7} "))
            )
        };
        let right = match item.kind {
            Kind::Reading => match item.progress.filter(|value| *value > 0.0) {
                Some(value) => format!(
                    "<span class='rp'>{}<span class='mb'><i style='width:{}%'></i></span></span>",
                    escape_html(&percent_text(Some(value)).unwrap_or_default()),
                    bar_percent(value).max(6)
                ),
                None => "<span class='rp w'>reading</span>".to_string(),
            },
            Kind::New => "<span class='rp w'>new</span>".to_string(),
            Kind::Finished => "<span class='rp w'>finished</span>".to_string(),
            Kind::Missing => "<span class='rp w'>missing</span>".to_string(),
        };
        let inner = format!(
            "<span class='rr'><span class='rc'>{cover}{}</span><span class='rm'><span class='rt'>{}</span>{sub}</span>{right}</span>",
            self.lent_by(book),
            escape_html(&item.title)
        );
        if self.openable(item) {
            format!(
                "<form class='rw' method='post' action='/{}/open'>{}<button type='submit'>{inner}</button></form>\n",
                self.token,
                self.opening(item)
            )
        } else {
            let dim = if item.kind == Kind::Missing {
                " dim"
            } else {
                ""
            };
            format!("<div class='rw{dim}'><span class='dead'>{inner}</span></div>\n")
        }
    }

    // -- Library --

    fn library(&self, out: &mut String, banded: bool) {
        if !self.model.storage_ok {
            out.push_str("<div class='gap'></div>\n");
            return;
        }
        let start = self.page.saturating_sub(1).saturating_mul(PAGE_SIZE);
        let mut slots: Vec<String> = self
            .items
            .iter()
            .skip(start)
            .take(PAGE_SIZE)
            .map(|item| match self.people {
                Some(people) => self.shelf_slot(people, item),
                None => self.slot(item),
            })
            .collect();
        if self.page >= self.pages {
            let free = PAGE_SIZE.saturating_sub(slots.len());
            slots.extend(self.pending_tiles(free));
        }
        let right = if self.pages > 1 {
            let last = start.saturating_add(PAGE_SIZE).min(self.count());
            let first = start.saturating_add(1);
            if first >= last {
                format!("{last} of {}", self.count())
            } else {
                format!("{first}\u{2013}{last} of {}", self.count())
            }
        } else {
            self.counts()
        };
        match self.people {
            Some(people) => {
                self.tabs(out, people);
                self.sort_row(out, &right);
                if slots.is_empty() {
                    out.push_str(&self.empty_tab(people));
                }
            }
            None => self.label(out, banded, "Library", &right),
        }
        out.push_str(&shelf_rows(&slots));
        out.push_str("<div class='gap'></div>\n");
    }

    /// The Library's tabs with People on: the active reader's shelf first,
    /// then the other readers', then every book. Each says how many books it
    /// holds and keeps the order in view. A child has their own shelf only.
    fn tabs(&self, out: &mut String, people: &People) {
        out.push_str(if people.readers.len() >= 5 {
            "<div class='lt many'>\n"
        } else {
            "<div class='lt'>\n"
        });
        out.push_str(&self.tab(people, &Shelf::Mine, self.active()));
        if !self.child() {
            for (index, reader) in people.readers.iter().enumerate() {
                if index != people.active {
                    out.push_str(&self.tab(people, &Shelf::Reader(reader.id.clone()), Some(reader)));
                }
            }
            out.push_str(&self.tab(people, &Shelf::All, None));
        }
        out.push_str("</div>\n");
    }

    /// A reader's tab with nothing on it: say whose, and lead to the catalog
    /// when it is on (the tabs above lead to the other shelves).
    fn empty_tab(&self, people: &People) -> String {
        let whose = match &self.shelf {
            Shelf::Reader(id) => people.readers.iter().find(|reader| reader.id == *id),
            Shelf::Mine | Shelf::All => self.active(),
        };
        let sentence = match whose {
            Some(reader) => format!(
                "No books for {} on this Kindle yet.",
                short_name(people, reader)
            ),
            None => "No books on this Kindle yet.".to_string(),
        };
        let browse = if self.model.catalog {
            format!(
                "<a href='/{}/cat'>Browse the Folio catalog</a>",
                self.token
            )
        } else {
            String::new()
        };
        format!("<p class='le'>{}{browse}</p>\n", escape_html(&sentence))
    }

    /// One tab: a reader's shelf (`reader`), or every book.
    fn tab(&self, people: &People, shelf: &Shelf, reader: Option<&Reader>) -> String {
        let count = self
            .model
            .books
            .iter()
            .filter(|book| on_shelf(book, reader))
            .count();
        let (mark, label) = match reader {
            // The active reader's tab carries their mark, as the chip does.
            Some(reader) if *shelf == Shelf::Mine => (
                format!("<b>{}</b>", escape_html(&monogram_of(&reader.name))),
                short_name(people, reader),
            ),
            Some(reader) => (String::new(), short_name(people, reader)),
            None => (String::new(), "All".to_string()),
        };
        format!(
            "<a{} href='{}'>{mark}<span>{}</span><u>{count}</u></a>\n",
            if *shelf == self.shelf {
                " class='on'"
            } else {
                ""
            },
            lib_href(self.token, shelf, self.sort, 1),
            escape_html(&label)
        )
    }

    /// The line under the tabs: the three orders, and where in the shelf
    /// this page is.
    fn sort_row(&self, out: &mut String, right: &str) {
        out.push_str("<div class='ls'><span><b>Sort</b>");
        for sort in Sort::ALL {
            out.push_str(&format!(
                "<a{} href='{}'>{}</a>",
                if sort == self.sort { " class='on'" } else { "" },
                lib_href(self.token, &self.shelf, sort, 1),
                sort.label()
            ));
        }
        out.push_str(&format!("</span><i>{}</i></div>\n", escape_html(right)));
    }

    /// A Library slot with People on. The cover opens the book; the caption
    /// under it is a target of its own that leads to the book's catalog page
    /// (with the catalog on, for a book the catalog can name).
    fn shelf_slot(&self, people: &People, item: &Item<'_>) -> String {
        let book = item.book;
        let picture = self.small_picture(item);
        let author = book.author.clone().unwrap_or_default();
        // Sorted by author, every caption names the author; otherwise the
        // caption says what the cover does not.
        let caption = if picture.is_none() || (self.sort == Sort::Author && !author.is_empty()) {
            author
        } else {
            item.title.clone()
        };
        let cover = picture.unwrap_or_else(|| Layout::typeset(item, false));
        // Whose it is, on every shelf but the active reader's own; there,
        // only on a book of another reader they have started.
        let owner = if self.shelf == Shelf::Mine {
            self.lent_by(book)
        } else {
            book.owner
                .as_deref()
                .map(|owner| owner_label(people, owner))
                .unwrap_or_default()
        };
        let top = format!("<span class='cv'>{cover}{owner}</span>");
        let opener = if self.openable(item) {
            format!(
                "<form method='post' action='/{}/open'>{}<button type='submit'>{top}</button></form>",
                self.token,
                self.opening(item)
            )
        } else {
            format!("<span class='dead'>{top}</span>")
        };
        let text = format!(
            "<span class='st'>{}</span><span class='ss'>{}</span>",
            escape_html(&caption),
            self.slot_status(item)
        );
        let details = if self.model.catalog && valid_book_id(&book.id) {
            let mut href = format!(
                "/{}/cat?k=book:{}&amp;b={}",
                self.token,
                book.id,
                lib_key(&self.shelf, self.sort)
            );
            if self.page > 1 {
                href.push_str(&format!("&amp;bp={}", self.page));
            }
            format!("<a class='dt' href='{href}'>{text}</a>")
        } else {
            format!("<span class='dt'>{text}</span>")
        };
        let dim = if item.kind == Kind::Missing {
            " dim"
        } else {
            ""
        };
        format!("<div class='slot sp{dim}'>{opener}{details}</div>\n")
    }

    // -- People --

    /// `3-day streak`, `1 h 35 min this week`, `4 finished in 2026`: the
    /// stats that are there and not zero.
    fn stats(&self, reader: &Reader) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(days) = reader.streak_days.filter(|days| *days > 0) {
            out.push(format!("{days}-day streak"));
        }
        if let Some(minutes) = reader.week_minutes.filter(|minutes| *minutes > 0) {
            out.push(format!("{} this week", duration_text(minutes)));
        }
        if let Some(finished) = reader.finished_year.filter(|count| *count > 0) {
            out.push(match (self.model.local)(self.model.now) {
                Some(now) => format!("{finished} finished in {}", now.year),
                None => format!("{finished} finished this year"),
            });
        }
        out
    }

    /// One reader of the People screen: the mark, the name, what they are
    /// reading, how many books they have here and their stats. The card
    /// tells what that reader's Home will show, so it reads their shelf
    /// (`all` is every book in that reader's order): their own books, the
    /// shared ones, a shared book marked as such, and with reader positions
    /// the books of another reader they have started, marked with the
    /// owner's name. A child's says how many books suit them, whoever those
    /// belong to.
    fn card(&self, people: &People, all: &[Item<'_>], reader: &Reader, active: bool) -> String {
        let shelf: Vec<&Item<'_>> = all
            .iter()
            .filter(|item| on_shelf(item.book, Some(reader)))
            .collect();
        let of_kind = |kind: Kind| shelf.iter().find(|item| item.kind == kind);
        let owner_of = |item: &Item<'_>| {
            let owner = item.book.owner.as_deref().filter(|id| *id != reader.id)?;
            people.readers.iter().find(|other| other.id == owner)
        };
        let tag = |item: &Item<'_>| match (item.book.owner.as_ref(), owner_of(item)) {
            _ if reader.child => String::new(),
            (None, _) => " \u{b7} shared".to_string(),
            (Some(_), Some(owner)) => escape_html(&format!(
                " \u{b7} {}'s book",
                short_name(people, owner)
            )),
            (Some(_), None) => String::new(),
        };
        let reading = if !self.model.storage_ok {
            String::new()
        } else if let Some(item) = of_kind(Kind::Reading) {
            let percent = percent_text(item.progress.filter(|value| *value > 0.0))
                .map(|text| format!(" \u{b7} {}", escape_html(&text)))
                .unwrap_or_default();
            format!("<b>{}</b>{percent}{}", escape_html(&item.title), tag(item))
        } else if let Some(item) = of_kind(Kind::Finished) {
            format!("Finished <b>{}</b>{}", escape_html(&item.title), tag(item))
        } else {
            "Nothing started yet".to_string()
        };
        let mut facts: Vec<String> = Vec::new();
        if self.model.storage_ok {
            let shared = shelf
                .iter()
                .filter(|item| item.book.owner.is_none())
                .count();
            let borrowed = shelf
                .iter()
                .filter(|item| owner_of(item).is_some())
                .count();
            let own = shelf.len().saturating_sub(shared).saturating_sub(borrowed);
            let (own, shared, borrowed) = if reader.child {
                (shelf.len(), 0, 0)
            } else {
                (own, shared, borrowed)
            };
            // The books of another reader are counted only when they are
            // all this reader has here: the line has no room for a third
            // count beside the stats, and the book they are in already
            // says whose it is.
            facts.push(match (own, shared, borrowed) {
                (0, 0, 0) => "No books here yet".to_string(),
                (0, 0, borrowed) => format!("{borrowed} borrowed book{}", plural(borrowed)),
                (own, 0, _) => format!("{own} book{}", plural(own)),
                (0, shared, _) => format!("{shared} shared book{}", plural(shared)),
                (own, shared, _) => format!("{own} book{} and {shared} shared", plural(own)),
            });
        }
        facts.extend(self.stats(reader));
        self.card_html(
            reader,
            active,
            &format!(
                "<span class='pr'>{reading}</span><span class='ps'>{}</span>",
                escape_html(&facts.join(" \u{b7} "))
            ),
        )
    }

    /// Another reader as a child sees them: the name, and whether a code
    /// stands in front of their profile. No title and no number.
    fn name_card(&self, reader: &Reader) -> String {
        let asks = !reader.child && self.model.leave != Leave::Free;
        self.card_html(
            reader,
            false,
            if asks {
                "<span class='ps'>Asks for the code</span>"
            } else {
                ""
            },
        )
    }

    /// The card itself: the mark, the name and the `lines` under it. The
    /// active reader's is marked; any other is one button that switches to
    /// that reader.
    fn card_html(&self, reader: &Reader, active: bool, lines: &str) -> String {
        let inner = format!(
            "<span class='pcr'><span class='pi'>{}</span><span class='pm'>\
             <span class='pn'><b>{}</b>{}</span>{lines}</span>{}</span>",
            escape_html(&monogram_of(&reader.name)),
            escape_html(&reader.name),
            if active { "<i>Current reader</i>" } else { "" },
            if active { "" } else { "<u>\u{203a}</u>" }
        );
        if active {
            format!("<div class='pc on'>{inner}</div>\n")
        } else {
            format!(
                "<form class='pc' method='post' action='/{}/who'>\
                 <input type='hidden' name='id' value='{}'>\
                 <button type='submit'>{inner}</button></form>\n",
                self.token,
                escape_html(&reader.id)
            )
        }
    }

    /// `Who's reading?`: a card per reader, and under them the active
    /// reader's highlight of the day when the server sent one.
    fn who(&self, out: &mut String) {
        let Some(people) = self.people else {
            return;
        };
        let model = self.model;
        // With reader positions every card has its reader's own order;
        // without them one order is everybody's.
        let positions = self.positions();
        let common = if model.storage_ok && !positions {
            arrange(&model.books)
        } else {
            Vec::new()
        };
        let mut right = String::new();
        if model.storage_ok {
            right = format!("{} book{} on this Kindle", self.total, plural(self.total));
            let shared = model
                .books
                .iter()
                .filter(|book| book.owner.is_none())
                .count();
            if shared > 0 && !self.child() {
                right.push_str(&format!(" \u{b7} {shared} shared"));
            }
        }
        out.push_str(&format!(
            "<div class='pt'><h1>Who&#39;s reading?</h1><span>{}</span></div>\n<div class='pcs'>\n",
            escape_html(&right)
        ));
        for (index, reader) in people.readers.iter().enumerate() {
            if index != people.active && self.child() {
                out.push_str(&self.name_card(reader));
                continue;
            }
            let own;
            let all = if model.storage_ok && positions {
                own = arrange_for(&model.books, Some(reader.id.as_str()));
                &own
            } else {
                &common
            };
            out.push_str(&self.card(people, all, reader, index == people.active));
        }
        out.push_str("</div>\n");
        let quote = self
            .active()
            .and_then(|reader| reader.quote.as_ref().map(|quote| (reader, quote)));
        if let Some((reader, quote)) = quote {
            let title = display_title(&quote.title);
            let from = if title.is_empty() {
                String::new()
            } else {
                format!("<span>{}</span>", escape_html(&title))
            };
            out.push_str(&format!(
                "<div class='pq'><b>{}</b><p>\u{201c}{}\u{201d}</p>{from}</div>\n",
                escape_html(&format!(
                    "{}'s highlight of the day",
                    short_name(people, reader)
                )),
                escape_html(&quote.text)
            ));
        }
        out.push_str("<div class='gap'></div>\n");
    }

    // -- the code --

    /// The keypad between a child's profile and a grown-up's: how many
    /// digits were typed, never which. Every key is a button of one form, so
    /// a digit travels in the body of a request and is in no address.
    fn code(&self, out: &mut String) {
        let (Some(people), Some(reader), Leave::Asking { name, typed }) =
            (self.people, self.active(), &self.model.leave)
        else {
            return;
        };
        let dots: String = (0..LEAVE_DIGITS)
            .map(|place| if place < *typed { "<i class='on'></i>" } else { "<i></i>" })
            .collect();
        out.push_str(&format!(
            "<div class='pt'><h1>Code for {}</h1><a class='cx' href='{}'>\u{2039} Cancel</a></div>\n\
             <p class='cp'>Leaving {}&#39;s profile needs a code.</p>\n<div class='gap s'></div>\n\
             <div class='cd'>{dots}</div>\n<form class='kp' method='post' action='/{}/code'>\n",
            escape_html(name),
            self.href(View::Home, 1),
            escape_html(&short_name(people, reader)),
            self.token
        ));
        let digit = |digit: u8| {
            format!("<button type='submit' name='d' value='{digit}'>{digit}</button>\n")
        };
        for key in 1..=9 {
            out.push_str(&digit(key));
        }
        out.push_str("<button class='cl' type='submit' name='x' value='1'>Clear</button>\n");
        out.push_str(&digit(0));
        out.push_str("<span></span>\n</form>\n<div class='gap'></div>\n");
    }

    // -- More --

    fn more(&self, out: &mut String, banded: bool) {
        let model = self.model;
        let mut version = format!("kindled {}", model.version);
        if model.paused {
            version.push_str(" \u{b7} paused");
        }
        // With People on the header's right-hand side is the name chip (the
        // way to the People screen), and the version rides in the heading of
        // the facts below, so More is no taller than it was. A page that
        // fills the screen has the chip in its own header.
        let chipped = self.people.filter(|_| !self.full());
        match chipped {
            Some(people) => out.push_str(&format!(
                "<div class='pt'><h1>Folio</h1>{}</div>\n",
                chip_html(self.token, people, false).trim_end()
            )),
            None => out.push_str(&format!(
                "<div class='pt'><h1>Folio</h1><span>{}</span></div>\n",
                escape_html(&version)
            )),
        }
        let links = model
            .links
            .iter()
            .filter(|link| link.url.starts_with("https://"))
            .take(MAX_LINKS);
        let link_count = links.clone().count();
        if link_count > 0 {
            out.push_str("<div class='sec'><b>Links</b>\n");
            for link in links {
                out.push_str(&format!(
                    "<a class='lk' href='{}' rel='noreferrer noopener'>{}<span>{}</span></a>\n",
                    self.link_href(link),
                    escape_html(&link.label),
                    escape_html(&host_of(&link.url))
                ));
            }
            out.push_str("</div>\n");
        }
        let total = self.pending.len();
        // A band takes 48 px: with one, the list shows one title, so More
        // (six links, the facts) still ends above the bar without scrolling.
        // A page that fills the screen has the room for both.
        let shown = if banded && !self.full() { 1 } else { 2 };
        if total > 0 {
            let note = if total <= shown {
                "at the next sync".to_string()
            } else {
                format!("and {} more", total.saturating_sub(shown))
            };
            out.push_str(&format!(
                "<div class='sec'><b>On the way \u{b7} {total}<span>{note}</span></b>\n"
            ));
            for title in self.pending.iter().take(shown) {
                out.push_str(&format!("<span class='li'>{}</span>\n", escape_html(title)));
            }
            out.push_str("</div>\n");
        }
        let here = model.books.iter().filter(|book| book.available).count();
        let missing = model.books.len().saturating_sub(here);
        let mut books = format!("{here} here");
        if missing > 0 {
            books.push_str(&format!(
                " \u{b7} {missing} file{} missing",
                if missing == 1 { "" } else { "s" }
            ));
        }
        if total > 0 {
            books.push_str(&format!(" \u{b7} {total} on the way"));
        }
        if chipped.is_some() {
            out.push_str(&format!(
                "<div class='sec'><b>This Kindle<span>{}</span></b>\n",
                escape_html(&version)
            ));
        } else {
            out.push_str("<div class='sec'><b>This Kindle</b>\n");
        }
        let mut facts = vec![("Last sync", last_sync_text(model))];
        if model.storage_ok {
            // "0 here" while the storage is busy would be a lie.
            facts.push(("Books", books));
        }
        if let Some(free) = free_text(model.free_bytes) {
            facts.push(("Free space", free));
        }
        // Between the browser's bars, every link and every title that has a
        // place leave none for a fourth fact.
        let packed = !self.full() && link_count == MAX_LINKS && total >= shown;
        if let Some(address) = model.lan_address.filter(|_| !packed) {
            facts.push(("Address", address.to_string()));
        }
        for (name, value) in facts {
            out.push_str(&format!(
                "<p class='kv'><span>{name}</span>{}</p>\n",
                escape_html(&value)
            ));
        }
        out.push_str("</div>\n");
        if self.full() {
            out.push_str(
                "<p class='tip'>Tap the mark at the top for the clock, the battery and the Kindle&#39;s settings.</p>\n",
            );
        }
        out.push_str("<div class='gap'></div>\n");
    }

    // -- the bar --

    fn sync_paused(&self) -> bool {
        self.model.paused || self.model.gate == Some(Gate::Paused)
    }

    fn sync_requested(&self) -> bool {
        self.model.notice == Some(Notice::Sync)
    }

    /// `(text, failed)`: the left half of the sync cell.
    fn sync_status(&self) -> (String, bool) {
        let status = &self.model.sync;
        // Beside the owner's link on a bar with tabs there is no room for a
        // clock after a problem: the problem is what must be read whole.
        let keep_clock = !self.owner_bar() || matches!(status.outcome, PassOutcome::Ok);
        let when = status
            .when
            .filter(|_| keep_clock)
            .and_then(|ts| sync_when_text(ts, self.model))
            .map(|when| format!(" {when}"))
            .unwrap_or_default();
        match status.outcome {
            PassOutcome::Never => ("Never synced".to_string(), false),
            PassOutcome::Failed | PassOutcome::Guard => (format!("Sync failed{when}"), true),
            PassOutcome::Errors => {
                // The pass ran and finished: say so, and say what went wrong.
                let errors = status.errors;
                let plural = if errors == 1 { "" } else { "s" };
                if self.narrow_bar() && errors >= 10 {
                    // Library with arrows and the Catalog cell: the narrowest
                    // bar, where "Synced \u{b7} 12 errors" would be cut.
                    (format!("{errors} errors"), true)
                } else {
                    (format!("Synced{when} \u{b7} {errors} error{plural}"), true)
                }
            }
            PassOutcome::Frozen => (format!("Sync refused{when}"), true),
            // A pass that was skipped is not a sync.
            PassOutcome::Paused => (format!("Paused{when}"), false),
            PassOutcome::Ok => {
                if self.model.net.waiting > 0 {
                    (format!("{} to send", self.model.net.waiting), false)
                } else if when.is_empty() {
                    ("Never synced".to_string(), false)
                } else {
                    (format!("Synced{when}"), false)
                }
            }
        }
    }

    /// Library with arrows and the Catalog cell: the sync cell is narrowest.
    fn narrow_bar(&self) -> bool {
        self.model.catalog
            && self.view == View::Library
            && self.has_library()
            && self.pages > NUMERAL_PAGES
    }

    /// About how many characters of a status have room beside `Turn on Wi-Fi`,
    /// or alone in the cell, from the widths of the other cells (7.2 px a
    /// character at most).
    fn offline_room(&self) -> usize {
        let button = self.model.net.network == Network::Airplane;
        let tabs: usize = if !self.has_library() {
            36
        } else if self.view == View::Library && self.pages > NUMERAL_PAGES {
            12
        } else {
            match self.pages {
                2 => 22,
                3 => 17,
                _ => 28,
            }
        };
        let owner = self.owner_link().is_some() && self.has_library();
        tabs.saturating_add(if self.model.catalog { 0 } else { 10 })
            .saturating_add(if button { 0 } else { 14 })
            .saturating_sub(if owner { 24 } else { 0 })
    }

    /// `Offline`, with what waits to be sent or else when the last sync was, as
    /// far as there is room for it.
    fn offline_status(&self) -> String {
        let net = &self.model.net;
        let room = self.offline_room();
        let mut said = Vec::new();
        if net.waiting > 0 {
            said.push(format!("Offline \u{b7} {} to send", net.waiting));
            said.push(format!("{} to send", net.waiting));
        } else if let Some(when) = net.synced.and_then(|ts| sync_when_text(ts, self.model)) {
            said.push(format!("Offline \u{b7} synced {when}"));
        }
        said.into_iter()
            .find(|text| text.chars().count() <= room)
            .unwrap_or_else(|| "Offline".to_string())
    }

    /// The sync cell without a network. In airplane mode the button turns
    /// Wi-Fi on, and the sync follows by itself; otherwise there is nothing to
    /// press.
    fn offline_cell(&self) -> String {
        let net = &self.model.net;
        if net.connecting {
            return format!(
                "<a class='c sy req' href='{}'><span class='bs'><u>Connecting\u{2026}</u><b>Refresh</b></span></a>\n",
                self.here()
            );
        }
        let status = escape_html(&self.offline_status());
        // An empty Home has its own slab for it.
        let slab = self.view == View::Home && self.total == 0 && self.model.storage_ok;
        if net.network != Network::Airplane || slab {
            return format!("<div class='c sy'><span class='bs'><u>{status}</u></span></div>\n");
        }
        format!(
            "<form class='sy' method='post' action='/{}/wifi'>{}\
             <button class='c' type='submit'><span class='bs'><u>{status}</u><b>Turn on Wi-Fi</b></span></button></form>\n",
            self.token,
            self.hidden(None)
        )
    }

    fn sync_cell(&self) -> String {
        let model = self.model;
        let (status, failed) = self.sync_status();
        let u = |text: &str, bad: bool| {
            format!(
                "<u{}>{}</u>",
                if bad { " class='bad'" } else { "" },
                escape_html(text)
            )
        };
        if self.sync_paused() {
            // "Paused 22:41" would only repeat what the cell says on the right.
            let status = if self.model.sync.outcome == PassOutcome::Paused {
                String::new()
            } else {
                u(&status, failed)
            };
            return format!(
                "<div class='c sy off'><span class='bs'>{status}<b>Sync paused</b></span></div>\n"
            );
        }
        if model.net.offline() {
            return self.offline_cell();
        }
        let requested = if self.sync_requested() {
            Some("Sync requested".to_string())
        } else if model.sync.running || model.net.connecting {
            Some("Syncing\u{2026}".to_string())
        } else {
            None
        };
        if let Some(text) = requested {
            return format!(
                "<a class='c sy req' href='{}'><span class='bs'>{}<b>Refresh</b></span></a>\n",
                self.here(),
                u(&text, false)
            );
        }
        if self.view == View::Home && self.total == 0 && model.storage_ok {
            // The page has its own Sync slab.
            return format!(
                "<div class='c sy'><span class='bs'>{}</span></div>\n",
                u(&status, failed)
            );
        }
        format!(
            "<form class='sy' method='post' action='/{}/sync'>{}\
             <button class='c' type='submit'><span class='bs'>{}<b>Sync now</b></span></button></form>\n",
            self.token,
            self.hidden(None),
            u(&status, failed)
        )
    }

    /// The owner's first link as a cell of its own on Home, one tap from the
    /// Kindle's home screen to the knowledge base. Only an `https://` URL
    /// (config already insists; the page checks again), opened like the links
    /// on More. The cell is narrower when the bar carries many tabs, so the
    /// sync cell always keeps room for its status and its action.
    fn owner_cell(&self) -> String {
        let Some(link) = self.owner_link() else {
            return String::new();
        };
        format!(
            "<a class='c ow' href='{}' rel='noreferrer noopener'>{}</a>\n",
            self.link_href(link),
            escape_html(&link.label)
        )
    }

    /// The link the owner cell shows: Home only, https only.
    fn owner_link(&self) -> Option<&HomeLink> {
        // With the catalog on, no bar has an owner cell: More lists the link.
        if self.view != View::Home || self.model.catalog {
            return None;
        }
        self.model
            .links
            .first()
            .filter(|link| link.url.starts_with("https://"))
    }

    /// Home's bar with both the tabs and the owner's cell: the sync cell is
    /// at its narrowest there (the arrows exist in Library only, where there
    /// is no owner cell).
    fn owner_bar(&self) -> bool {
        (self.model.catalog || self.owner_link().is_some()) && self.has_library()
    }

    /// `Catalog`: the second cell from the right on every bar.
    fn catalog_cell(&self, on: bool) -> String {
        format!(
            "<a class='c ca{}' href='/{}/cat'>Catalog</a>\n",
            if on { " on" } else { "" },
            self.token
        )
    }

    /// `Home`, `Library` from 7 books, the device cell, `Catalog*`, `More`.
    /// Catalog screens turn no Library pages, so there are no numerals or
    /// arrows; the flexible cell says what this Kindle has on the way.
    fn catalog_bar(&self) -> String {
        let mut out = String::from("<nav class='bar'>\n");
        out.push_str(&format!(
            "<a class='c tab' href='{}'>Home</a>\n",
            self.href(View::Home, 1)
        ));
        if self.has_library() {
            out.push_str(&format!(
                "<a class='c tab' href='{}'>Library</a>\n",
                self.href(View::Library, 1)
            ));
        }
        let way = if self.model.on_way > 0 {
            format!("<b>{} on the way</b>", self.model.on_way)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "<a class='c dv' href='/{}/cat?k=device'><span class='bs'><u>This Kindle</u>{way}</span></a>\n",
            self.token
        ));
        out.push_str(&self.catalog_cell(true));
        out.push_str(&format!(
            "<a class='c mo' href='{}'>More</a>\n</nav>\n",
            self.href(View::More, 1)
        ));
        out
    }

    fn bar(&self) -> String {
        let mut out = String::from("<nav class='bar'>\n");
        let tabs = self.has_library();
        let on = |yes: bool| if yes { " on" } else { "" };
        if tabs || matches!(self.view, View::More | View::Who | View::Code | View::Resume) {
            out.push_str(&format!(
                "<a class='c tab{}' href='{}'>Home</a>\n",
                on(self.view == View::Home),
                self.href(View::Home, 1)
            ));
        }
        if tabs {
            let in_library = self.view == View::Library;
            let arrows = self.pages > NUMERAL_PAGES;
            // With arrows there is no numeral to mark: the Library cell is
            // current on every page, and says which page it is.
            let here = in_library && (arrows || self.page == 1);
            let place = if arrows && in_library {
                format!("<u>{}/{}</u>", self.page, self.pages)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "<a class='c tab{}' href='{}'>Library{place}</a>\n",
                on(here),
                self.href(View::Library, 1)
            ));
            if arrows {
                // The arrows turn pages inside Library only: on Home and More
                // they would be inert, so they are not drawn there.
                if in_library {
                    if self.page > 1 {
                        out.push_str(&format!(
                            "<a class='c tab n' href='{}'>\u{2039}</a>\n",
                            self.href(View::Library, self.page.saturating_sub(1))
                        ));
                    } else {
                        out.push_str("<span class='c tab n off'>\u{2039}</span>\n");
                    }
                    if self.page < self.pages {
                        out.push_str(&format!(
                            "<a class='c tab n' href='{}'>\u{203a}</a>\n",
                            self.href(View::Library, self.page.saturating_add(1))
                        ));
                    } else {
                        out.push_str("<span class='c tab n off'>\u{203a}</span>\n");
                    }
                }
            } else {
                for page in 2..=self.pages {
                    out.push_str(&format!(
                        "<a class='c tab n{}' href='{}'>{page}</a>\n",
                        on(self.view == View::Library && self.page == page),
                        self.href(View::Library, page)
                    ));
                }
            }
        }
        out.push_str(&self.sync_cell());
        out.push_str(&self.owner_cell());
        if self.model.catalog {
            out.push_str(&self.catalog_cell(false));
        }
        out.push_str(&format!(
            "<a class='c mo{}' href='{}'>More</a>\n</nav>\n",
            on(self.view == View::More),
            self.href(View::More, 1)
        ));
        out
    }
}

/// The first letter or digit of a title, upper-cased (`""` without one).
fn initial(title: &str) -> String {
    title
        .chars()
        .find(|c| c.is_alphanumeric())
        .into_iter()
        .flat_map(char::to_uppercase)
        .collect()
}

/// Rows of up to five slots; the last row has no space below it.
fn shelf_rows(slots: &[String]) -> String {
    let mut out = String::new();
    let rows = slots.len().div_ceil(ROW_SLOTS);
    for (index, row) in slots.chunks(ROW_SLOTS).enumerate() {
        let last = index.saturating_add(1) >= rows;
        out.push_str(&format!(
            "<div class='shelf{}'>\n{}</div>\n",
            if last { " last" } else { "" },
            row.concat()
        ));
    }
    out
}

fn pending_row(title: &str) -> String {
    format!(
        "<div class='rw dim'><span class='dead'><span class='rr'><span class='rc'><span class='tc ghost'><u></u></span></span>\
         <span class='rm'><span class='rt'>{}</span><span class='ra'>arrives at the next sync</span></span>\
         <span class='rp w'>on the way</span></span></span></div>\n",
        escape_html(title)
    )
}

/// `kb.example.org` of `https://kb.example.org/path?x`.
fn host_of(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_LARGE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    /// 2026-12-20 14:32:00 UTC.
    const NOW: i64 = 1_797_777_120;

    /// A fixed zone (UTC) so the tests do not depend on the machine's TZ.
    fn utc(ts: i64) -> Option<Local> {
        let days = ts.div_euclid(86_400);
        let secs = ts.rem_euclid(86_400);
        // civil_from_days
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

    /// The tests name what is on the way by its title: nobody's book.
    impl From<&str> for Pending {
        fn from(title: &str) -> Pending {
            Pending {
                title: title.to_string(),
                owner: None,
                children: vec![],
            }
        }
    }

    impl From<String> for Pending {
        fn from(title: String) -> Pending {
            Pending::from(title.as_str())
        }
    }

    fn book(id: &str, title: &str, last_read: Option<u64>) -> BookView {
        BookView {
            id: id.into(),
            title: title.into(),
            author: None,
            progress: None,
            last_read,
            cover: None,
            cover_large: None,
            available: true,
            owner: None,
            places: None,
            web: None,
            children: vec![],
        }
    }

    fn reading(id: &str, title: &str, percent: f64, days_ago: u64) -> BookView {
        let mut b = book(id, title, Some(NOW as u64 - days_ago * 86_400 - 60));
        b.progress = Some(percent);
        b
    }

    /// `n` unread books `b00`.. titled `Book 00`..
    fn unread(n: usize) -> Vec<BookView> {
        (0..n)
            .map(|i| book(&format!("b{i:02}"), &format!("Book {i:02}"), None))
            .collect()
    }

    fn model(books: Vec<BookView>) -> PageModel {
        PageModel {
            frame: Frame::Stock,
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
            free_bytes: Some(12_400_000_000),
            lan_address: None,
            version: "0.4.1+abc1234".into(),
            paused: false,
            view: View::Home,
            page: 1,
            notice: None,
            now: NOW,
            local: utc,
            catalog: false,
            on_way: 0,
            people: None,
            leave: Leave::Free,
            question: None,
            undone: None,
            shelf: Shelf::Mine,
            sort: Sort::Recent,
            net: Net::default(),
        }
    }

    /// `HOME_LINK_1`.
    fn link(label: &str, url: &str) -> HomeLink {
        HomeLink::plain(1, label, url)
    }

    fn ids(items: &[Item<'_>]) -> Vec<String> {
        items.iter().map(|item| item.book.id.clone()).collect()
    }

    fn lib(mut m: PageModel, page: usize) -> PageModel {
        m.view = View::Library;
        m.page = page;
        m
    }

    const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 37);

    fn more(mut m: PageModel) -> PageModel {
        m.view = View::More;
        m
    }

    #[test]
    fn the_test_clock_is_what_it_says() {
        let now = utc(NOW).unwrap();
        assert_eq!(
            (now.year, now.month, now.day, now.hour, now.minute),
            (2026, 12, 20, 14, 32)
        );
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(
            days_from_civil(2000, 3, 1) - days_from_civil(2000, 2, 28),
            2
        );
        assert_eq!(
            days_from_civil(2026, 12, 20) - days_from_civil(2026, 12, 19),
            1
        );
    }

    #[test]
    fn escaping_covers_markup_quotes_and_ampersands_once() {
        assert_eq!(
            escape_html("<script>alert('x')</script>"),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"
        );
        assert_eq!(escape_html("a \"b\" & c"), "a &quot;b&quot; &amp; c");
        // Escaping is not idempotent on purpose: an entity in a title is text.
        assert_eq!(escape_html("&amp;"), "&amp;amp;");
        assert_eq!(escape_html("<b>"), "&lt;b&gt;");
        assert_eq!(escape_html("plain \u{e9}\u{4e2d}"), "plain \u{e9}\u{4e2d}");
        assert_eq!(escape_html(""), "");
    }

    #[test]
    fn markup_in_every_field_never_reaches_the_page_as_markup() {
        let evil = "<script>alert(1)</script><img src=x onerror=y>\"'&";
        let mut hostile = book("a", evil, Some(NOW as u64 - 100));
        hostile.author = Some(evil.into());
        let mut second = book("b", evil, None);
        second.author = Some(evil.into());
        let mut missing = book("c", evil, None);
        missing.available = false;
        for view in [View::Home, View::Library, View::More] {
            let mut books = vec![hostile.clone(), second.clone(), missing.clone()];
            books.extend(unread(5));
            let mut m = model(books);
            m.view = view;
            m.pending = vec![evil.into()];
            m.links = vec![link(evil, "https://example.org/a?b=1&c=2")];
            m.version = evil.into();
            let page = render(&m);
            assert!(!page.contains("<script"), "{view:?} {page}");
            assert!(!page.contains("<img src=x"));
            assert!(!page.contains("onerror=y>"));
            assert!(!page.contains("javascript:"));
            assert!(!page.contains('"'), "the page must be double-quote free");
            assert!(page.contains("&lt;script&gt;"), "{view:?}");
            if view == View::More {
                // The link URL is escaped in the attribute.
                assert!(page.contains("href='https://example.org/a?b=1&amp;c=2'"));
            }
        }
        // Only one img tag per picture, and none from text.
        let mut m = model(vec![hostile.clone(), second.clone()]);
        m.pending = vec![evil.into()];
        assert_eq!(render(&m).matches("<img").count(), 0);
    }

    #[test]
    fn percent_encoding_matches_the_device_example_and_the_edge_cases() {
        let path = "/mnt/us/documents/PrivateCloud/Wharf -- Serafina Saltmarshes.mobi";
        assert_eq!(
            percent_encode_path(path.as_bytes()),
            "/mnt/us/documents/PrivateCloud/Wharf%20--%20Serafina%20Saltmarshes.mobi"
        );
        assert_eq!(percent_encode_path(b"/a%b#c?d'e"), "/a%25b%23c%3Fd%27e");
        assert_eq!(percent_encode_path("/caf\u{e9}".as_bytes()), "/caf%C3%A9");
        assert_eq!(percent_encode_path(b"/a\xffb"), "/a%FFb");
        assert_eq!(percent_encode_path(b"/A-z_0.9~"), "/A-z_0.9~");
        assert_eq!(
            percent_encode_path(b"/a\"b<c>d\\e\n"),
            "/a%22b%3Cc%3Ed%5Ce%0A"
        );
        assert_eq!(percent_encode_path(b""), "");
    }

    #[test]
    fn ids_and_hashes_are_validated() {
        assert!(valid_id("abc_DEF-123"));
        for bad in [
            "",
            "a/b",
            "..",
            "a b",
            "a'b",
            "a\"b",
            "\u{e9}",
            &"a".repeat(65),
        ] {
            assert!(!valid_id(bad), "{bad:?}");
        }
        assert!(valid_id(&"a".repeat(64)));
        assert!(valid_sha(SHA));
        for bad in [
            "",
            "AAAA",
            &SHA.to_uppercase(),
            &SHA[..63],
            &format!("{SHA}0"),
            &SHA.replace('a', "g"),
        ] {
            assert!(!valid_sha(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_order_is_reading_then_new_then_finished_then_missing() {
        let mut finished_old = book("f1", "Finished old", Some(100));
        finished_old.progress = Some(100.0);
        let mut finished_new = book("f2", "Finished new", Some(900));
        finished_new.progress = Some(96.1);
        let mut gone = book("g", "Aardvark gone", Some(5_000));
        gone.available = false;
        let mut reading_no_percent = book("r0", "Read no number", Some(700));
        reading_no_percent.progress = None;
        let mut started_zero = book("r1", "Started at zero", Some(800));
        started_zero.progress = Some(0.0);
        let books = vec![
            book("z", "Zeta", None),
            gone,
            finished_old,
            book("b", "beta", Some(500)),
            book("a", "Alpha", Some(500)),
            finished_new,
            book("n", "Newest", Some(900)),
            book("y", "alpha", None),
            book("x", "alpha", None),
            reading_no_percent,
            started_zero,
        ];
        let items = arrange(&books);
        assert_eq!(
            ids(&items),
            ["n", "r1", "r0", "a", "b", "x", "y", "z", "f2", "f1", "g"]
        );
        let kinds: Vec<Kind> = items.iter().map(|item| item.kind).collect();
        assert_eq!(kinds[0], Kind::Reading);
        assert_eq!(kinds[5], Kind::New);
        assert_eq!(kinds[8], Kind::Finished);
        assert_eq!(kinds[10], Kind::Missing);
    }

    #[test]
    fn a_book_is_finished_past_96_percent_as_on_the_website() {
        for (percent, kind) in [(96.0, Kind::Reading), (96.1, Kind::Finished), (100.0, Kind::Finished)] {
            let mut read = book("b", "Beta", Some(500));
            read.progress = Some(percent);
            assert_eq!(kind_of(&read, None), kind, "{percent}");
        }
    }

    #[test]
    fn ordering_sorts_by_the_display_title() {
        let books = vec![
            book("a", "[Ebook - ITA] Zorro", None),
            book("b", "Mango", None),
            book("c", "[Ebook - ITA] Alba", None),
        ];
        assert_eq!(ids(&arrange(&books)), ["c", "b", "a"]);
    }

    #[test]
    fn local_and_server_read_times_take_the_newer() {
        assert_eq!(combine_last_read(Some(100), Some(50)), Some(100)); // the sidecar is fresher
        assert_eq!(combine_last_read(Some(100), Some(500)), Some(500)); // read elsewhere since
        assert_eq!(combine_last_read(None, Some(500)), Some(500));
        assert_eq!(combine_last_read(Some(100), None), Some(100));
        assert_eq!(combine_last_read(None, None), None);
        assert_eq!(combine_last_read(Some(0), Some(-5)), None);
    }

    #[test]
    fn display_titles_drop_the_noise_and_nothing_else() {
        for (raw, shown) in [
            (
                "[Ebook - ITA] Luigi Pirandello - Così è _se vi pare_ ed 1918",
                "Luigi Pirandello - Così è se vi pare ed 1918",
            ),
            ("Wharf", "Wharf"),
            ("  Two   spaces\tand\ttabs ", "Two spaces and tabs"),
            ("(Penguin Classics) Middlemarch", "Middlemarch"),
            // The tag is the whole title, or leaves too little: kept.
            ("[Ebook]", "[Ebook]"),
            ("[Ebook] Hi", "[Ebook] Hi"),
            // An unclosed or over-long tag is kept.
            ("[unclosed tag Title", "[unclosed tag Title"),
            (
                "[a tag that is much longer than forty characters in total] Title here",
                "[a tag that is much longer than forty characters in total] Title here",
            ),
            // A tag that is not at the start stays.
            ("Title [Ebook]", "Title [Ebook]"),
            ("__Snake_case_title__", "Snake case title"),
            (" - Edge dashes - ", "Edge dashes"),
            ("Trailing dot.", "Trailing dot"),
            // Nothing left: the raw title.
            ("...", "..."),
            ("_ _", "_ _"),
            ("", ""),
            ("Преступление и наказание", "Преступление и наказание"),
        ] {
            assert_eq!(display_title(raw), shown, "{raw:?}");
        }
    }

    #[test]
    fn the_hero_title_size_follows_length_and_the_longest_word() {
        for (title, class) in [
            ("Wharf", " xl"),
            ("Exactly 14 chr", " xl"),
            ("Fifteen chars!!", ""),
            ("Il nome della rosa", ""),
            ("Longestwordof12", ""), // 15 chars, one word of 15
            (
                "Varga Ilse - 1957 - Riflessioni sulle maree di luglio",
                " md",
            ),
            (&"x".repeat(15), ""),
            (&"x".repeat(16), " md"),
            (&"x".repeat(21), " sm"),
            (&"word ".repeat(15), " sm"),
            (&"y".repeat(90), " sm"),
        ] {
            assert_eq!(title_class(title), class, "{title:?}");
        }
        // 12 chars in one word is too wide for xl even though it is short.
        assert_eq!(title_class("Abcdefghijkl"), "");
    }

    #[test]
    fn the_typeset_cover_variant_is_stable_and_spread() {
        assert_eq!(variant("a"), variant("a"));
        assert_eq!(variant(""), 0);
        assert_eq!(variant("a"), 97 % 3);
        let seen: std::collections::BTreeSet<u32> =
            (0..30).map(|i| variant(&format!("book{i:02}"))).collect();
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn progress_and_last_read_wording() {
        for (value, text) in [
            (Some(42.4), Some("42%")),
            (Some(42.5), Some("43%")),
            (Some(0.0), Some("0%")),
            (Some(0.4), Some("<1%")),
            (Some(1.0), Some("1%")),
            (Some(99.4), Some("99%")),
            (Some(99.5), Some("100%")),
            (Some(100.0), Some("100%")),
            (Some(f64::NAN), None),
            (Some(f64::INFINITY), None),
            (None, None),
        ] {
            assert_eq!(percent_text(value).as_deref(), text, "{value:?}");
        }
        assert_eq!(
            (
                bar_percent(-5.0),
                bar_percent(42.4),
                bar_percent(250.0),
                bar_percent(f64::NAN)
            ),
            (0, 42, 100, 0)
        );

        let m = model(vec![]);
        let day = 86_400u64;
        let now = NOW as u64;
        for (ts, text) in [
            (now - 60, "today"),
            (now + 3600, "today"), // clock jitter
            (now - day, "yesterday"),
            (now - 2 * day, "2 days ago"),
            (now - 30 * day, "30 days ago"),
            (now - 41 * day, "9 Nov"),
            (now - 400 * day, "15 Nov 2025"),
        ] {
            assert_eq!(last_read_text(ts, &m).as_deref(), Some(text), "{ts}");
        }
        assert_eq!(when_text(NOW - 60, &m).as_deref(), Some("today 14:31"));
        assert_eq!(
            when_text(NOW - 86_400, &m).as_deref(),
            Some("yesterday 14:32")
        );
        assert_eq!(
            when_text(NOW - 5 * 86_400, &m).as_deref(),
            Some("15 Dec 14:32")
        );
        assert_eq!(sync_when_text(NOW - 600, &m).as_deref(), Some("14:22"));
        assert_eq!(
            sync_when_text(NOW - 86_400, &m).as_deref(),
            Some("yesterday")
        );
        assert_eq!(
            sync_when_text(NOW - 15 * 86_400, &m).as_deref(),
            Some("5 Dec")
        );
        assert_eq!(free_text(Some(12_400_000_000)).as_deref(), Some("12.4 GB"));
        assert_eq!(free_text(Some(850_000_000)).as_deref(), Some("850 MB"));
        assert_eq!(free_text(None), None);
    }

    // ---- layout by number of books ----

    #[test]
    fn no_books_is_the_empty_state_with_a_sync_slab_and_no_tabs() {
        let mut never = model(vec![]);
        never.sync = SyncStatus {
            when: None,
            outcome: PassOutcome::Never,
            errors: 0,
            running: false,
        };
        let page = render(&never);
        assert!(page.contains("<h1>No books yet</h1>"));
        assert!(page.contains(
            "Send a book to this Kindle from Folio, then tap Sync now. It lands here, cover first."
        ));
        assert_eq!(page.matches("class='tc ghost'").count(), 5);
        assert!(page.contains("<span class='cta'>Sync now</span>"));
        assert!(
            page.contains("<div class='c sy'><span class='bs'><u>Never synced</u></span></div>")
        );
        assert!(!page.contains("class='tab") && !page.contains("class='hero"));
        assert!(page.contains("<body class='home'>"));

        let mut waiting = model(vec![]);
        waiting.pending = vec!["Soon".into(), "Later".into()];
        let page = render(&waiting);
        assert!(page.contains("<h1>On the way</h1>"));
        assert!(page.contains("2 books arrive at the next sync."));
        waiting.pending = vec!["Soon".into()];
        assert!(render(&waiting).contains("1 book arrives at the next sync."));
    }

    #[test]
    fn one_book_is_a_solo_hero_between_two_gaps() {
        let mut b = reading("a", "Wharf", 2.0, 0);
        b.author = Some("Serafina Saltmarshes".into());
        let page = render(&model(vec![b]));
        assert!(page.contains("<form class='hero solo' method='post'"));
        let body = page.split("<body").nth(1).unwrap();
        assert!(body.contains("<div class='gap'></div>\n<form class='hero solo'"));
        assert!(body.contains("</form>\n<div class='gap'></div>\n<nav class='bar'>"));
        assert!(!page.contains("class='lab'") && !page.contains("class='rows'"));
        assert!(!page.contains("class='tab"));
    }

    #[test]
    fn two_to_four_books_are_a_hero_and_list_rows_filled_with_titles_on_the_way() {
        let mut m = model(vec![
            reading("a", "Alpha", 10.0, 0),
            reading("b", "Beta", 20.0, 1),
            book("c", "Gamma", None),
        ]);
        let page = render(&m);
        assert_eq!(page.matches("<form class='rw'").count(), 2);
        assert!(
            page.contains("<div class='lab'><b>Also on this Kindle</b><span>3 books</span></div>")
        );
        assert!(!page.contains("class='shelf") && !page.contains("class='tab"));
        assert!(page.contains(
            "<span class='rp'>20%<span class='mb'><i style='width:20%'></i></span></span>"
        ));
        assert!(page.contains("<span class='rp w'>new</span>"));
        // One free row slot is filled with the first title on the way.
        m.pending = vec!["Zulu".into(), "Able".into()];
        let page = render(&m);
        assert_eq!(page.matches("class='rw dim'").count(), 1);
        assert!(page.contains(
            "<span class='rt'>Able</span><span class='ra'>arrives at the next sync</span>"
        ));
        assert!(page.contains("<span>3 books \u{b7} 2 on the way</span>"));
        // Four books: no free slot, no on-the-way row.
        let mut four = model(
            (0..4)
                .map(|i| reading(&format!("r{i}"), &format!("R{i}"), 5.0, i))
                .collect(),
        );
        four.pending = vec!["Zulu".into()];
        let page = render(&four);
        assert_eq!(page.matches("<form class='rw'").count(), 3);
        assert!(!page.contains("class='rw dim'"));
    }

    #[test]
    fn five_and_six_books_are_a_hero_and_one_shelf_row_with_tiles_on_the_way() {
        let m = model(unread(5));
        let page = render(&m);
        assert_eq!(page.matches("<form class='slot'").count(), 4);
        assert_eq!(page.matches("<div class='shelf last'>").count(), 1);
        assert!(!page.contains("class='tab"), "tabs start at 7 books");
        assert!(page.contains("<b>Also on this Kindle</b>"));
        // The free fifth slot takes the title on the way.
        let mut m = model(unread(5));
        m.pending = vec!["Soon".into()];
        let page = render(&m);
        assert_eq!(page.matches("class='slot dim'").count(), 1);
        assert!(page.contains("<span class='st'>Soon</span><span class='ss'>At next sync</span>"));
        // Six books fill the row: nothing on the way is shown.
        let mut six = model(unread(6));
        six.pending = vec!["Soon".into()];
        let page = render(&six);
        assert_eq!(page.matches("<form class='slot'").count(), 5);
        assert!(!page.contains("class='slot dim'"));
    }

    #[test]
    fn seven_books_get_the_shelf_of_the_next_five_and_the_tabs() {
        let page = render(&model(unread(9)));
        assert_eq!(page.matches("<form class='slot'").count(), 5);
        assert!(page.contains("<b>Next on the shelf</b>"));
        assert!(page.contains("<a class='c tab on' href='/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/home'>Home</a>"));
        assert!(page.contains("'>Library</a>"));
        assert!(
            !page.contains("class='c tab n"),
            "one library page: no numerals"
        );
        // The hero is book 1 of the order, the shelf holds 2..=6.
        assert!(page.contains("<span class='ht xl'>Book 00</span>"));
        assert!(
            page.contains("<span class='st'>Book 05</span>") || page.contains("<u>Book 05</u>")
        );
        assert!(!page.contains("Book 06"));
    }

    #[test]
    fn with_no_file_to_open_the_whole_library_is_the_page() {
        let gone: Vec<BookView> = (0..3)
            .map(|i| {
                let mut b = book(&format!("g{i}"), &format!("Gone {i}"), None);
                b.available = false;
                b
            })
            .collect();
        let page = render(&model(gone));
        assert!(page.contains("<body class='lib'>"));
        assert!(page.contains("<b>Library</b><span>3 books \u{b7} 3 files missing</span>"));
        assert!(!page.contains("class='hero") && !page.contains("class='tab"));
        assert_eq!(page.matches("class='slot dim'").count(), 3);
        assert_eq!(page.matches("<b>File missing</b>").count(), 3);
        assert!(!page.contains("/open'"));
    }

    // ---- Library ----

    #[test]
    fn library_pages_hold_fifteen_clamp_and_say_where_they_are() {
        for (n, pages) in [(7, 1), (15, 1), (16, 2), (30, 2), (31, 3), (45, 3), (46, 4)] {
            let m = lib(model(unread(n)), 1);
            let page = render(&m);
            let numerals = page.matches("class='c tab n").count();
            let expect = if pages > 3 { 2 } else { pages - 1 };
            assert_eq!(numerals, expect, "{n} books");
            assert_eq!(page.matches("<form class='slot'").count(), n.min(15), "{n}");
        }
        let m = lib(model(unread(30)), 1);
        let page = render(&m);
        assert!(page.contains("<b>Library</b><span>1\u{2013}15 of 30</span>"));
        assert_eq!(page.matches("<div class='shelf'>").count(), 2);
        assert_eq!(page.matches("<div class='shelf last'>").count(), 1);
        assert!(page.contains("<a class='c tab on' href='/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/home?v=lib'>Library</a>"));
        assert!(page.contains("home?v=lib&amp;p=2'>2</a>"));
        assert!(page.contains("<body class='lib'>"));
        // Page 2 and beyond: the numeral is the current cell; clamped both ways.
        let second = render(&lib(model(unread(30)), 2));
        assert!(second.contains("<b>Library</b><span>16\u{2013}30 of 30</span>"));
        assert!(second.contains("p=2'>2</a>") && second.contains("class='c tab n on'"));
        assert!(
            second.contains("<span class='st'>Book 15</span>") || second.contains("<u>Book 15</u>")
        );
        assert_eq!(render(&lib(model(unread(30)), 99)), second);
        assert_eq!(render(&lib(model(unread(30)), 0)), page);
        // Fewer than 7 books: the Library view is Home.
        assert_eq!(render(&lib(model(unread(6)), 1)), render(&model(unread(6))));
        // One page: the label carries the counts.
        let few = render(&lib(model(unread(8)), 1));
        assert!(few.contains("<span>8 books</span>"));
    }

    #[test]
    fn more_than_three_pages_swap_the_numerals_for_arrows() {
        let first = render(&lib(model(unread(61)), 1));
        assert!(first.contains("<span class='c tab n off'>\u{2039}</span>"));
        assert!(first.contains("home?v=lib&amp;p=2'>\u{203a}</a>"));
        assert!(first.contains("1\u{2013}15 of 61"));
        let third = render(&lib(model(unread(61)), 3));
        assert!(third.contains("home?v=lib&amp;p=2'>\u{2039}</a>"));
        assert!(third.contains("home?v=lib&amp;p=4'>\u{203a}</a>"));
        assert!(render(&lib(model(unread(61)), 4)).contains("46\u{2013}60 of 61"));
        assert!(third.contains("31\u{2013}45 of 61"));
        let last = render(&lib(model(unread(61)), 5));
        assert!(last.contains("<span class='c tab n off'>\u{203a}</span>"));
        assert!(last.contains("<span>61 of 61</span>"));
        assert!(!last.contains("61\u{2013}61"));
        // A single-book last page of any length reads the same way.
        for (books, page, text) in [
            (46, 4, "46 of 46"),
            (16, 2, "16 of 16"),
            (31, 3, "31 of 31"),
        ] {
            let single = render(&lib(model(unread(books)), page));
            assert!(single.contains(&format!("<span>{text}</span>")), "{text}");
        }
        assert!(render(&lib(model(unread(47)), 4)).contains("46\u{2013}47 of 47"));
        // Page 2 steps back to the first page by the plain Library url.
        let second = render(&lib(model(unread(61)), 2));
        assert!(second.contains("home?v=lib'>\u{2039}</a>"));
        // Outside Library there are no arrows: the Library tab is the way in.
        for outside in [model(unread(61)), more(model(unread(61)))] {
            let page = render(&outside);
            assert!(!page.contains("class='c tab n"));
            assert!(!page.contains("\u{203a}</span>") && !page.contains("\u{2039}</span>"));
            assert!(page.contains("<a class='c tab' href='/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/home?v=lib'>Library</a>"));
        }
        // In Library the Library tab is current on every page and says which.
        for (page, text) in [(1, "1/5"), (2, "2/5"), (5, "5/5")] {
            let shown = render(&lib(model(unread(61)), page));
            assert!(
                shown.contains(&format!(
                    "<a class='c tab on' href='/{TOKEN}/home?v=lib'>Library<u>{text}</u></a>"
                )),
                "page {page}"
            );
        }
        // With numerals the numeral is the marker, as before.
        let numerals = render(&lib(model(unread(40)), 2));
        assert!(numerals.contains(">Library</a>") && numerals.contains("class='c tab n on'"));
    }

    #[test]
    fn titles_on_the_way_fill_free_grid_slots_on_the_last_page_and_never_make_a_page() {
        let mut m = lib(model(unread(10)), 1);
        m.pending = vec!["Beta".into(), "alpha".into()];
        let page = render(&m);
        assert_eq!(page.matches("class='tc ghost'").count(), 2);
        let alpha = page.find("<span class='st'>alpha</span>").unwrap();
        let beta = page.find("<span class='st'>Beta</span>").unwrap();
        assert!(alpha < beta);
        assert!(page.contains("<span>10 books \u{b7} 2 on the way</span>"));
        // Too many for the free slots: one summary tile, the titles in the caption.
        let mut many = lib(model(unread(13)), 1);
        many.pending = (0..5).map(|i| format!("Pending {i}").into()).collect();
        let page = render(&many);
        assert_eq!(page.matches("class='tc ghost").count(), 1);
        assert!(page.contains("<u><b>5</b>on<br>the way</u>"));
        assert!(page.contains("Pending 0, Pending 1, Pending 2, Pending 3, Pending 4"));
        // A full page has no free slot: none shown, and no new page appears.
        let mut full = lib(model(unread(15)), 1);
        full.pending = vec!["Soon".into()];
        let page = render(&full);
        assert!(!page.contains("class='tc ghost"));
        assert!(!page.contains("class='c tab n"));
        // Not the last page: none.
        let mut first = lib(model(unread(20)), 1);
        first.pending = vec!["Soon".into()];
        assert!(!render(&first).contains("class='tc ghost"));
    }

    // ---- hero wording ----

    #[test]
    fn the_hero_says_the_state_and_the_slab_says_the_action() {
        let mut reading = reading("a", "Wharf", 8.0, 3);
        reading.author = Some("Serafina Saltmarshes".into());
        let page = render(&model(vec![reading.clone(), book("n", "Other", None)]));
        assert!(page.contains("<span class='kick'>Reading now</span>"));
        assert!(page.contains("<span class='ha'>Serafina Saltmarshes</span>"));
        assert!(page.contains("<span class='hp'><b>8%</b> \u{b7} read 3 days ago</span>"));
        assert!(page.contains("<span class='pb'><span style='width:8%'></span></span>"));
        assert!(page.contains("<span class='cta'>Continue reading</span>"));

        // Read, no number: only the time. A tiny number still shows a sliver.
        let mut nonumber = reading.clone();
        nonumber.progress = None;
        let page = render(&model(vec![nonumber, book("n", "Other", None)]));
        assert!(page.contains("<span class='hp'>read 3 days ago</span>"));
        assert!(page.contains("style='width:2%'"));

        // New.
        let page = render(&model(vec![
            book("n", "Fresh", None),
            book("m", "Other", None),
        ]));
        assert!(page.contains("<span class='kick'>New</span>"));
        assert!(page.contains("<span class='hp'>Not started yet</span>"));
        assert!(page.contains("<span class='pb'><span style='width:0%'></span></span>"));
        assert!(page.contains("<span class='cta'>Start reading</span>"));
        assert!(!page.contains("class='ha'"), "no author, no author line");
        assert!(!page.contains("Unknown"));

        // Finished: the hero when nothing else is open.
        let mut done = book("f", "Done", Some(NOW as u64 - 41 * 86_400));
        done.progress = Some(100.0);
        let page = render(&model(vec![done, book("m", "Other", None)]));
        // "Other" is new and comes first; finished is the hero only alone.
        assert!(page.contains("<span class='kick'>New</span>"));
        let mut done = book("f", "Done", Some(NOW as u64 - 41 * 86_400));
        done.progress = Some(100.0);
        let mut done2 = book("g", "Done too", Some(NOW as u64 - 50 * 86_400));
        done2.progress = Some(100.0);
        let page = render(&model(vec![done2, done]));
        assert!(page.contains("<span class='kick'>Finished</span>"));
        assert!(page.contains("<span class='hp'><b>100%</b> \u{b7} read 9 Nov</span>"));
        assert!(page.contains("<span class='cta'>Read again</span>"));
        assert!(page.contains("style='width:100%'"));
    }

    #[test]
    fn a_picture_cover_is_captioned_with_the_title_and_a_typeset_one_with_the_author() {
        let mut shown = reading("a", "Wharf", 8.0, 0);
        shown.cover = Some(SHA.into());
        let mut typeset = book("t", "Typeset Title", None);
        typeset.author = Some("Some Author".into());
        let mut m = model(vec![shown, typeset]);
        m.books.extend(unread(4)); // 6 books: a shelf
        let page = render(&m);
        assert!(page.contains("<span class='ht xl'>Wharf</span>"));
        assert!(
            page.contains("<u>Typeset Title</u></span></span><span class='st'>Some Author</span>")
        );
        let shelf = lib(m.clone(), 1);
        let page = render(&{
            let mut s = shelf;
            s.view = View::Home;
            s
        });
        assert!(page.contains("<span class='st'>Some Author</span>"));
        // A picture's caption is the title.
        let mut pic = model(unread(6));
        pic.books[3].cover = Some(SHA.into());
        let page = render(&pic);
        assert!(page.contains(&format!(
            "<img src='/{TOKEN}/cover/{SHA}.jpg' alt=''></span><span class='st'>Book 03</span>"
        )));
    }

    #[test]
    fn the_hero_uses_the_large_cover_and_falls_back_to_the_small_one() {
        let mut b = reading("a", "Wharf", 8.0, 0);
        b.cover = Some(SHA.into());
        b.cover_large = Some(SHA_LARGE.into());
        let page = render(&model(vec![b.clone()]));
        assert!(page.contains(&format!(
            "<span class='hcv'><img src='/{TOKEN}/cover/{SHA_LARGE}.jpg' alt=''></span>"
        )));
        assert!(!page.contains(SHA));
        b.cover_large = None;
        let page = render(&model(vec![b.clone()]));
        assert!(page.contains(&format!("/cover/{SHA}.jpg")));
        // The shelf and the grid use the small one.
        b.cover_large = Some(SHA_LARGE.into());
        let mut books = unread(6);
        books.push(b);
        let page = render(&lib(model(books), 1));
        assert!(page.contains(&format!("/cover/{SHA}.jpg")));
        assert!(!page.contains(SHA_LARGE));
        // No picture at all: a typeset cover that carries an initial and a
        // rule, not the title and author that stand right beside it.
        let mut plain = reading("p", "plain", 5.0, 0);
        plain.author = Some("An Author".into());
        let page = render(&model(vec![plain]));
        assert!(page.contains("<span class='hcv'><span class='tc mono v"));
        assert!(page.contains("<u>P</u><s></s></span></span>"));
        assert_eq!(
            page.matches("An Author").count(),
            1,
            "the author once, at large size"
        );
        assert_eq!(page.matches("plain").count(), 1, "the title once");
        // Other scripts and digits get their initial; nothing gives an empty one.
        for (title, initial) in [
            ("\u{424}\u{451}\u{434}\u{43e}\u{440}", "\u{424}"),
            ("  42 days", "4"),
            ("\u{201c}\u{e8}\u{201d}", "\u{c8}"),
            ("<b>x</b>", "B"),
        ] {
            let page = render(&model(vec![book("q", title, None)]));
            assert!(
                page.contains(&format!("<u>{}</u><s></s>", escape_html(initial))),
                "{title}"
            );
        }
        let page = render(&model(vec![book("q", "...", None)]));
        assert!(
            !page.contains("<u></u>") && page.contains("tc mono bare v"),
            "a title without a letter has no glyph"
        );
        // Sizes come from CSS only: no width or height attributes.
        assert!(!page.contains("width='") || page.contains("style='width:"));
        assert!(!page.contains(" height='"));
    }

    #[test]
    fn a_cover_is_referenced_only_when_it_is_a_valid_hash() {
        let mut good = reading("a", "Alpha", 5.0, 0);
        good.cover = Some(SHA.into());
        let mut evil = book("b", "Beta", None);
        evil.cover = Some("../../etc/passwd".into());
        evil.cover_large = Some("../../etc/shadow".into());
        let mut hero_evil = reading("c", "Hero", 5.0, 0);
        hero_evil.cover_large = Some("not a hash".into());
        for books in [vec![good.clone(), evil.clone()], vec![hero_evil, evil]] {
            let page = render(&lib(model(books), 1));
            let body = page.split("</style>").nth(1).unwrap();
            assert!(!body.contains("passwd") && !body.contains("etc/shadow"));
            assert!(!body.contains("not a hash"));
        }
        let page = render(&model(vec![good, book("z", "Zed", None)]));
        assert!(page.contains(&format!("src='/{TOKEN}/cover/{SHA}.jpg'")));
    }

    #[test]
    fn a_missing_file_is_a_dashed_tile_last_in_order_and_never_a_button() {
        let mut gone = reading("g", "Gone", 50.0, 0);
        gone.available = false;
        gone.cover = Some(SHA.into());
        let mut books = unread(6);
        books.push(gone);
        let page = render(&lib(model(books), 1));
        assert!(page.contains("<div class='slot dim'><span class='dead'>"));
        assert!(page.contains("class='tc gone'"));
        assert!(page.contains("<b>File missing</b>"));
        assert!(!page.contains(SHA), "a missing book shows no picture");
        assert!(!page.contains("value='g'"));
        let last = page.rfind("class='slot").unwrap();
        assert!(page[last..].contains("File missing"));
        // On Home (3 books) it is a dimmed row, last.
        let mut gone = book("g", "Gone", None);
        gone.available = false;
        gone.author = Some("Ann".into());
        let page = render(&model(vec![book("a", "Alpha", Some(5)), gone]));
        assert!(page.contains("<div class='rw dim'>"));
        assert!(page.contains("Ann \u{b7} file is not on this Kindle"));
        assert!(page.contains("<span class='rp w'>missing</span>"));
        assert!(!page.contains("value='g'"));
    }

    // ---- the bar ----

    #[test]
    fn the_sync_cell_is_one_button_that_becomes_refresh() {
        let m = model(vec![book("a", "A", Some(5))]);
        let page = render(&m);
        assert!(page.contains(&format!(
            "<form class='sy' method='post' action='/{TOKEN}/sync'><input type='hidden' name='v' value='home'><input type='hidden' name='p' value='1'><button class='c' type='submit'><span class='bs'><u>Synced 14:22</u><b>Sync now</b></span></button></form>"
        )));
        assert!(!page.contains("http-equiv"));
        // After a request: no form, a black link back, and one self refresh.
        let mut requested = m.clone();
        requested.notice = Some(Notice::Sync);
        let page = render(&requested);
        assert!(page.contains(&format!(
            "<a class='c sy req' href='/{TOKEN}/home'><span class='bs'><u>Sync requested</u><b>Refresh</b></span></a>"
        )));
        // The page cannot know when the request was made, so it names no time.
        let mut later = requested.clone();
        later.now = NOW + 3 * 3_600;
        assert_eq!(render(&later), page);
        assert!(!page.contains(
            "action='/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/sync'"
        ));
        assert!(page.contains(&format!(
            "<meta http-equiv='refresh' content='15;url=/{TOKEN}/home'>"
        )));
        assert!(!page.contains("class='band"), "no band for a sync request");
        assert!(!page.contains("<body class='home b'>"));
        // The refresh returns to the same view and page.
        let mut on_library = lib(model(unread(30)), 2);
        on_library.notice = Some(Notice::Sync);
        assert!(
            render(&on_library).contains(&format!("content='15;url=/{TOKEN}/home?v=lib&amp;p=2'"))
        );
        // A running pass looks the same.
        let mut running = m.clone();
        running.sync.running = true;
        let page = render(&running);
        assert!(page.contains("<u>Syncing\u{2026}</u><b>Refresh</b>"));
        assert!(!page.contains("http-equiv"));
        // Only the sync answer carries the refresh.
        for notice in Notice::ALL {
            let mut with = m.clone();
            with.notice = Some(notice);
            assert_eq!(
                render(&with).contains("http-equiv"),
                notice == Notice::Sync,
                "{notice:?}"
            );
        }
    }

    #[test]
    fn the_sync_cell_tells_when_how_and_whether_it_can() {
        let cell = |m: &PageModel| {
            let page = render(m);
            page.split("<nav class='bar'>").nth(1).unwrap().to_string()
        };
        let mut m = model(vec![book("a", "A", Some(5))]);
        for (when, text) in [
            (Some(NOW - 600), "Synced 14:22"),
            (Some(NOW - 86_400), "Synced yesterday"),
            (Some(NOW - 15 * 86_400), "Synced 5 Dec"),
            (None, "Never synced"),
        ] {
            m.sync.when = when;
            assert!(cell(&m).contains(&format!("<u>{text}</u>")), "{text}");
        }
        m.sync.when = Some(NOW - 7_200);
        for outcome in [PassOutcome::Failed, PassOutcome::Guard] {
            m.sync.outcome = outcome;
            assert!(
                cell(&m).contains("<u class='bad'>Sync failed 12:32</u>"),
                "{outcome:?}"
            );
        }
        // A pass that ran and finished is not "failed": it synced, with errors.
        m.sync.outcome = PassOutcome::Errors;
        for (errors, text) in [(1, "1 error"), (2, "2 errors")] {
            m.sync.errors = errors;
            assert!(
                cell(&m).contains(&format!("<u class='bad'>Synced 12:32 \u{b7} {text}</u>")),
                "{errors}"
            );
        }
        // A pass that was skipped for a pause is not a sync either.
        m.sync.outcome = PassOutcome::Paused;
        assert!(cell(&m).contains("<u>Paused 12:32</u>"));
        m.sync.when = None;
        assert!(cell(&m).contains("<u>Paused</u>"));
        m.sync.when = Some(NOW - 7_200);
        m.sync.outcome = PassOutcome::Frozen;
        assert!(cell(&m).contains("<u class='bad'>Sync refused 12:32</u>"));
        m.sync.outcome = PassOutcome::Never;
        m.sync.when = None;
        assert!(cell(&m).contains("<u>Never synced</u>"));
        // Paused: no form, the reason where the action was.
        m.sync = model(vec![]).sync;
        m.sync.outcome = PassOutcome::Paused;
        m.paused = true;
        // The skipped pass's "Paused 14:22" would repeat the cell's own words.
        assert!(cell(&m)
            .contains("<div class='c sy off'><span class='bs'><b>Sync paused</b></span></div>"));
        m.sync.outcome = PassOutcome::Ok;
        let bar = cell(&m);
        assert!(bar.contains("<div class='c sy off'><span class='bs'><u>Synced 14:22</u><b>Sync paused</b></span></div>"));
        assert!(!bar.contains("<form"));
        m.paused = false;
        m.gate = Some(Gate::Paused);
        assert!(cell(&m).contains("Sync paused"));
        // The other two gates still allow a sync request (it answers itself).
        for gate in [Gate::NoLipc, Gate::Frozen] {
            m.gate = Some(gate);
            assert!(cell(&m).contains("<b>Sync now</b>"), "{gate:?}");
        }
    }

    #[test]
    fn the_bar_has_home_library_pages_sync_and_more_in_that_order() {
        let page = render(&lib(model(unread(40)), 2));
        let at = |needle: &str| page.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(
            at(">Home</a>") < at(">Library</a>")
                && at(">Library</a>") < at(">2</a>")
                && at(">2</a>") < at(">3</a>")
                && at(">3</a>") < at("class='sy'")
                && at("class='sy'") < at(">More</a>")
        );
        // More is its own cell; the marker is on the current one.
        let m = render(&more(model(unread(40))));
        assert!(m.contains("<a class='c mo on' href='/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/home?v=more'>More</a>"));
        assert!(m.contains("<a class='c tab' href="));
        assert!(!m.contains("class='c tab on'"));
        // With a handful of books More still has a way back.
        let few = render(&more(model(unread(2))));
        assert!(few.contains(">Home</a>") && !few.contains(">Library</a>"));
        assert!(!render(&model(unread(2))).contains(">Home</a>"));
        // Forms carry the view and page so the answer returns here.
        let forms = render(&lib(model(unread(40)), 3));
        assert!(forms.contains(
            "<input type='hidden' name='v' value='lib'><input type='hidden' name='p' value='3'>"
        ));
    }

    // ---- the owner's link on Home ----

    fn bar_of(m: &PageModel) -> String {
        let page = render(m);
        page.split("<nav class='bar'>").nth(1).unwrap().to_string()
    }

    #[test]
    fn the_first_owner_link_is_a_cell_of_the_home_bar_only() {
        let mut m = model(vec![book("a", "A", Some(5)), book("b", "B", None)]);
        // No link, no cell.
        assert!(!bar_of(&m).contains("class='c ow"));
        m.links = vec![
            link("Knowledge <base>", "https://kb.example.org/x?y=1&z=2"),
            link("Second", "https://two.example.org/"),
        ];
        let bar = bar_of(&m);
        assert!(bar.contains("<a class='c ow' href='https://kb.example.org/x?y=1&amp;z=2' rel='noreferrer noopener'>Knowledge &lt;base&gt;</a>"));
        assert_eq!(bar.matches("class='c ow").count(), 1, "only the first link");
        assert!(!bar.contains("two.example.org"));
        // Between the sync cell and More.
        let at = |needle: &str| bar.find(needle).unwrap();
        assert!(at("class='sy'") < at("class='c ow") && at("class='c ow") < at("class='c mo"));
        // The same attributes as the links on More, which keeps all of them.
        let on_more = render(&more(m.clone()));
        assert!(on_more
            .contains("href='https://kb.example.org/x?y=1&amp;z=2' rel='noreferrer noopener'"));
        assert!(on_more.contains("two.example.org"));
        assert!(!bar_of(&more(m.clone())).contains("class='c ow"));
        assert!(!bar_of(&lib(model(unread(30)), 1)).contains("class='c ow"));
        // Many books: the same cell (no narrow variant, so a label such as
        // "Knowledge base" is never cut to "Knowledge...").
        let mut many = model(unread(61));
        many.links = m.links.clone();
        assert!(bar_of(&many).contains("<a class='c ow' href="));
        assert!(!render(&many).contains("class='c ow t'") && !CSS.contains(".ow.t"));
        // Present in the empty, requested and paused states too.
        for tweak in [
            |m: &mut PageModel| m.notice = Some(Notice::Sync),
            |m: &mut PageModel| m.gate = Some(Gate::Paused),
            |m: &mut PageModel| m.books.clear(),
        ] {
            let mut other = m.clone();
            tweak(&mut other);
            assert!(bar_of(&other).contains("class='c ow"));
        }
        // Never an attribute break, never a double quote, whatever the label.
        let mut evil = m.clone();
        evil.links = vec![link("'\"><script>x</script>", "https://kb.example.org/")];
        let page = render(&evil);
        assert!(!page.contains("<script") && !page.contains('"'));
        assert!(page.contains("&#39;&quot;&gt;&lt;script&gt;"));
        // Only https: a link that is not (config refuses it first) gets no cell.
        let mut plain = m.clone();
        plain.links = vec![
            link("Plain", "http://kb.example.org/"),
            link("Ok", "https://ok.example.org/"),
        ];
        assert!(!bar_of(&plain).contains("class='c ow"));
        plain.links = vec![link("Js", "javascript:alert(1)")];
        assert!(!render(&plain).contains("javascript:"));
    }

    // ---- the catalog's cell and bar (DESIGN.md 5.1) ----

    fn on(mut m: PageModel) -> PageModel {
        m.catalog = true;
        m
    }

    fn cat_bar(m: &PageModel) -> String {
        catalog_bar(m).split("<nav class='bar'>").nth(1).unwrap().to_string()
    }

    #[test]
    fn with_the_catalog_off_nothing_of_it_is_drawn() {
        let page = render(&model(unread(9)));
        assert!(!page.contains("/cat") && !page.contains(">Catalog<"));
        assert!(!page.contains(CATALOG_BAR_CSS));
    }

    #[test]
    fn home_and_more_get_a_catalog_cell_second_from_the_right_and_no_owner_cell() {
        for view in [View::Home, View::More] {
            for books in [unread(2), unread(9)] {
                let mut m = on(model(books));
                m.view = view;
                m.links = vec![link("Knowledge", "https://kb.example.org/")];
                let bar = bar_of(&m);
                assert!(!bar.contains("class='c ow"), "{view:?}");
                let at = |needle: &str| bar.find(needle).unwrap_or_else(|| panic!("{needle}"));
                assert!(at("class='c ca'") < at("class='c mo"), "{bar}");
                if view == View::Home {
                    assert!(at("class='sy'") < at("class='c ca'"), "{bar}");
                }
                assert!(bar.contains(&format!("<a class='c ca' href='/{TOKEN}/cat'>Catalog</a>")));
            }
        }
        // The first link is still reachable: More lists it.
        let mut m = on(more(model(unread(9))));
        m.links = vec![link("Knowledge", "https://kb.example.org/")];
        assert!(render(&m).contains("kb.example.org"));
    }

    #[test]
    fn library_pages_have_the_catalog_cell_too() {
        let bar = bar_of(&on(lib(model(unread(40)), 2)));
        assert!(bar.contains("class='c ca'") && bar.contains("class='sy'"));
        assert!(!bar.contains("class='c ow"));
    }

    #[test]
    fn a_catalog_screen_has_home_library_device_catalog_more() {
        let few = cat_bar(&on(model(unread(3))));
        assert!(!few.contains(">Library<"));
        let mut m = on(model(unread(9)));
        m.on_way = 2;
        let bar = cat_bar(&m);
        let at = |needle: &str| bar.find(needle).unwrap_or_else(|| panic!("{needle}"));
        assert!(
            at(">Home</a>") < at(">Library</a>")
                && at(">Library</a>") < at("class='c dv'")
                && at("class='c dv'") < at("class='c ca on'")
                && at("class='c ca on'") < at("class='c mo'"),
            "{bar}"
        );
        assert!(bar.contains(&format!("href='/{TOKEN}/cat?k=device'")));
        assert!(bar.contains("<u>This Kindle</u><b>2 on the way</b>"));
        m.on_way = 0;
        assert!(!cat_bar(&m).contains("on the way"));
        assert!(!bar.contains("class='sy'") && !bar.contains("class='c ow"));
    }

    /// The text of the status half of the sync cell.
    fn sync_text(bar: &str) -> String {
        let at = bar.find("class='sy'").expect("a sync cell");
        let end = at + bar[at..].find("</u>").expect("a status");
        let start = bar[..end].rfind('>').expect("a tag") + 1;
        bar[start..end].replace("&#183;", "\u{b7}")
    }

    fn has_clock(text: &str) -> bool {
        text.chars().any(|c| c.is_ascii_digit() && text.contains(':'))
    }

    #[test]
    fn the_clock_rule_holds_with_tabs_and_the_catalog_cell() {
        for (outcome, errors, word) in [
            (PassOutcome::Failed, 0, "Sync failed"),
            (PassOutcome::Frozen, 0, "Sync refused"),
            (PassOutcome::Errors, 1, "Synced \u{b7} 1 error"),
        ] {
            let with = |m: PageModel| {
                let mut m = m;
                m.sync.outcome = outcome;
                m.sync.errors = errors;
                m
            };
            // Tabs and the Catalog cell: the problem is read whole, no clock.
            let bar = bar_of(&with(on(model(unread(9)))));
            assert_eq!(sync_text(&bar), word, "{bar}");
            // Catalog off and no owner link: the clock stays.
            let off = sync_text(&bar_of(&with(model(unread(9)))));
            assert!(off.starts_with(word.split(" \u{b7}").next().unwrap()), "{off}");
            assert!(has_clock(&off) && off != word, "{off}");
            // Catalog off, owner link: the old rule, no clock.
            let mut owned = with(model(unread(9)));
            owned.links = vec![link("Knowledge", "https://kb.example.org/")];
            assert_eq!(sync_text(&bar_of(&owned)), word);
            // Catalog on but no tabs: room for the clock.
            let few = sync_text(&bar_of(&with(on(model(unread(3))))));
            assert!(has_clock(&few), "{few}");
        }
        // A good sync keeps its clock beside the Catalog cell.
        let ok = sync_text(&bar_of(&on(model(unread(9)))));
        assert!(ok.starts_with("Synced ") && has_clock(&ok), "{ok}");
    }

    /// Cells of a bar, left to right: their label, `*` after the marked one.
    fn cells(bar: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in bar.lines() {
            let is_cell = ["<a class='c ", "<span class='c ", "<div class='c ", "<form class='sy'"]
                .iter()
                .any(|start| line.starts_with(start));
            if !is_cell {
                continue;
            }
            let class = line.split("class='").nth(1).and_then(|c| c.split('\'').next()).unwrap_or("");
            if class.split(' ').any(|c| c == "sy") {
                out.push("sync".to_string());
                continue;
            }
            let mut text = String::new();
            let mut tag = false;
            for c in line.chars() {
                match c {
                    '<' => tag = true,
                    '>' => tag = false,
                    c if !tag => text.push(c),
                    _ => {}
                }
            }
            let marked = class.split(' ').any(|c| c == "on");
            out.push(format!("{text}{}", if marked { "*" } else { "" }));
        }
        out
    }

    #[test]
    fn every_bar_with_the_catalog_on_is_the_cells_of_the_table_in_order() {
        let table: Vec<(usize, View, usize, Vec<&str>)> = vec![
            (0, View::Home, 1, vec!["sync", "Catalog", "More"]),
            (3, View::Home, 1, vec!["sync", "Catalog", "More"]),
            (3, View::More, 1, vec!["Home", "sync", "Catalog", "More*"]),
            (0, View::More, 1, vec!["Home", "sync", "Catalog", "More*"]),
            (9, View::Home, 1, vec!["Home*", "Library", "sync", "Catalog", "More"]),
            (9, View::Library, 1, vec!["Home", "Library*", "sync", "Catalog", "More"]),
            (9, View::More, 1, vec!["Home", "Library", "sync", "Catalog", "More*"]),
            (20, View::Home, 1, vec!["Home*", "Library", "2", "sync", "Catalog", "More"]),
            (20, View::Library, 1, vec!["Home", "Library*", "2", "sync", "Catalog", "More"]),
            (20, View::Library, 2, vec!["Home", "Library", "2*", "sync", "Catalog", "More"]),
            (20, View::More, 1, vec!["Home", "Library", "2", "sync", "Catalog", "More*"]),
            (40, View::Home, 1, vec!["Home*", "Library", "2", "3", "sync", "Catalog", "More"]),
            (40, View::Library, 3, vec!["Home", "Library", "2", "3*", "sync", "Catalog", "More"]),
            (40, View::More, 1, vec!["Home", "Library", "2", "3", "sync", "Catalog", "More*"]),
            (50, View::Home, 1, vec!["Home*", "Library", "sync", "Catalog", "More"]),
            (50, View::Library, 1, vec!["Home", "Library1/4*", "\u{2039}", "\u{203a}", "sync", "Catalog", "More"]),
            (50, View::Library, 2, vec!["Home", "Library2/4*", "\u{2039}", "\u{203a}", "sync", "Catalog", "More"]),
            (50, View::More, 1, vec!["Home", "Library", "sync", "Catalog", "More*"]),
        ];
        for (books, view, page, expected) in table {
            let mut m = on(model(unread(books)));
            m.view = view;
            m.page = page;
            m.links = vec![link("Knowledge", "https://kb.example.org/")];
            assert_eq!(cells(&bar_of(&m)), expected, "{books} books, {view:?}, page {page}");
        }
        // Catalog screens: the last column of the table.
        for (books, expected) in [
            (0, vec!["Home", "This Kindle", "Catalog*", "More"]),
            (3, vec!["Home", "This Kindle", "Catalog*", "More"]),
            (9, vec!["Home", "Library", "This Kindle", "Catalog*", "More"]),
            (20, vec!["Home", "Library", "This Kindle", "Catalog*", "More"]),
            (50, vec!["Home", "Library", "This Kindle", "Catalog*", "More"]),
        ] {
            let mut m = on(model(unread(books)));
            m.on_way = 0;
            assert_eq!(cells(&cat_bar(&m)), expected, "{books} books");
        }
    }

    #[test]
    fn a_status_fits_the_cell_the_catalog_leaves_it() {
        // Characters the flexible cell holds at 14 px, by bar shape, from the
        // widths measured on the rendered bars (about 7.2 px a character).
        let shapes: [(usize, View, usize, usize); 4] = [
            (50, View::Library, 2, 17),
            (40, View::Home, 1, 21),
            (20, View::Home, 1, 25),
            (9, View::Home, 1, 28),
        ];
        for (books, view, page, budget) in shapes {
            for (outcome, errors, when) in [
                (PassOutcome::Ok, 0, NOW - 600),
                (PassOutcome::Ok, 0, NOW - 86_400 - 600),
                (PassOutcome::Ok, 0, NOW - 5 * 86_400),
                (PassOutcome::Errors, 1, NOW - 600),
                (PassOutcome::Errors, 12, NOW - 600),
                (PassOutcome::Errors, 99, NOW - 600),
                (PassOutcome::Failed, 0, NOW - 600),
                (PassOutcome::Frozen, 0, NOW - 600),
                (PassOutcome::Guard, 0, NOW - 600),
                (PassOutcome::Never, 0, NOW - 600),
            ] {
                let mut m = on(model(unread(books)));
                m.view = view;
                m.page = page;
                m.sync.outcome = outcome;
                m.sync.errors = errors;
                m.sync.when = Some(when);
                let text = sync_text(&bar_of(&m));
                assert!(
                    text.chars().count() <= budget,
                    "{books} books {view:?}: {text:?} is over {budget}"
                );
            }
        }
        let mut m = on(lib(model(unread(50)), 2));
        m.sync.outcome = PassOutcome::Errors;
        m.sync.errors = 12;
        assert_eq!(sync_text(&bar_of(&m)), "12 errors");
        // Where there is room it says the whole thing.
        m.view = View::Home;
        assert_eq!(sync_text(&bar_of(&m)), "Synced \u{b7} 12 errors");
    }

    // ---- without a network ----

    fn without(mut m: PageModel, network: Network) -> PageModel {
        m.net = Net {
            network,
            synced: Some(NOW - 600),
            ..Net::default()
        };
        // What the last try said is no news here.
        m.sync.outcome = PassOutcome::Failed;
        m
    }

    /// The status of the sync cell, whatever kind of cell it is.
    fn status_of(m: &PageModel) -> String {
        let bar = bar_of(m);
        let text = bar.split("<span class='bs'><u>").nth(1).unwrap();
        text.split("</u>").next().unwrap().to_string()
    }

    #[test]
    fn without_a_network_the_bar_says_offline_and_when_the_last_sync_was_never_that_it_failed() {
        let m = model(unread(3));
        for (network, button) in [(Network::Airplane, true), (Network::Disconnected, false)] {
            let mut m = without(m.clone(), network);
            let bar = bar_of(&m);
            assert_eq!(status_of(&m), "Offline \u{b7} synced 14:22");
            assert!(!bar.contains("failed") && !bar.contains("Sync now"), "{bar}");
            assert!(!bar.contains("/sync'"), "{bar}");
            assert_eq!(bar.contains("<b>Turn on Wi-Fi</b>"), button, "{network:?}");
            assert_eq!(bar.contains(&format!("action='/{TOKEN}/wifi'")), button);
            assert!(!render(&m).contains("http-equiv"));

            m.net.waiting = 3;
            assert_eq!(status_of(&m), "Offline \u{b7} 3 to send");
            m.net.waiting = 0;
            m.net.synced = Some(NOW - 86_400);
            assert_eq!(status_of(&m), "Offline \u{b7} synced yesterday");
            m.net.synced = Some(NOW - 15 * 86_400);
            assert_eq!(status_of(&m), "Offline \u{b7} synced 5 Dec");
            m.net.synced = None;
            assert_eq!(status_of(&m), "Offline");
        }
        // The button brings the page back it was on.
        let bar = bar_of(&without(lib(model(unread(30)), 2), Network::Airplane));
        assert!(bar.contains("<input type='hidden' name='v' value='lib'><input type='hidden' name='p' value='2'>"));
        // A pause is still what is said first.
        let mut paused = without(m, Network::Airplane);
        paused.paused = true;
        assert!(bar_of(&paused).contains("<b>Sync paused</b>"));
    }

    #[test]
    fn after_turn_on_wi_fi_the_page_looks_again_by_itself_until_the_sync_has_run() {
        let mut m = without(lib(model(unread(30)), 2), Network::Airplane);
        m.net.connecting = true;
        for (network, says) in [
            (Network::Airplane, "Connecting\u{2026}"),
            (Network::Disconnected, "Connecting\u{2026}"),
            (Network::Online, "Syncing\u{2026}"),
        ] {
            m.net.network = network;
            let page = render(&m);
            assert!(page.contains(&format!("<u>{says}</u><b>Refresh</b>")), "{network:?}");
            assert!(page.contains(&format!(
                "<meta http-equiv='refresh' content='10;url=/{TOKEN}/home?v=lib&amp;p=2&amp;r=1'>"
            )));
        }
        // Home's address has no question mark of its own.
        let mut home = without(model(unread(3)), Network::Disconnected);
        home.net.connecting = true;
        assert!(render(&home).contains(&format!("content='10;url=/{TOKEN}/home?r=1'>")));
        // The sync is over: the page says how it went and stands still.
        m.net.connecting = false;
        m.sync.outcome = PassOutcome::Ok;
        let page = render(&m);
        assert!(page.contains("<u>Synced 14:22</u>") && !page.contains("http-equiv"));
    }

    #[test]
    fn an_offline_status_fits_beside_the_button_on_every_bar() {
        // As in `a_status_fits_the_cell_the_catalog_leaves_it`, with a button
        // that is 36 px wider: about 5 characters less.
        let shapes: [(usize, View, usize, usize); 4] = [
            (50, View::Library, 2, 12),
            (40, View::Home, 1, 17),
            (20, View::Home, 1, 22),
            (9, View::Home, 1, 28),
        ];
        for (books, view, page, budget) in shapes {
            for waiting in [0, 1, 3, 20] {
                for synced in [None, Some(NOW - 600), Some(NOW - 86_400), Some(NOW - 9 * 86_400)] {
                    let mut m = without(on(model(unread(books))), Network::Airplane);
                    (m.view, m.page) = (view, page);
                    (m.net.waiting, m.net.synced) = (waiting, synced);
                    let text = status_of(&m);
                    assert!(text.chars().count() <= budget, "{books} books: {text:?} is over {budget}");
                    // What waits is said on every bar, and that it is offline
                    // on every bar where nothing waits.
                    if waiting > 0 {
                        assert!(text.contains(&format!("{waiting} to send")), "{text}");
                    } else {
                        assert!(text.starts_with("Offline"), "{text}");
                    }
                }
            }
        }
        let narrow = without(on(lib(model(unread(50)), 2)), Network::Airplane);
        assert_eq!(status_of(&narrow), "Offline");
        // Alone in the cell there is room for the time.
        let narrow = without(on(lib(model(unread(50)), 2)), Network::Disconnected);
        assert_eq!(status_of(&narrow), "Offline \u{b7} synced 14:22");
        // The owner's link takes most of the bar.
        let mut owned = without(model(unread(40)), Network::Airplane);
        owned.links = vec![link("Knowledge base", "https://kb.example.org/")];
        assert_eq!(status_of(&owned), "Offline");
    }

    #[test]
    fn with_a_network_only_what_waits_to_be_sent_changes_a_page() {
        for view in [View::Home, View::Library, View::More] {
            let mut m = on(model(unread(20)));
            m.view = view;
            let before = render(&m);
            // When the last sync was is known with a network too.
            m.net.synced = Some(NOW - 600);
            assert_eq!(render(&m), before, "{view:?}");
            m.net.waiting = 2;
            assert_eq!(status_of(&m), "2 to send");
            assert!(bar_of(&m).contains("<b>Sync now</b>"));
            // A problem is still the first thing to say.
            m.sync.outcome = PassOutcome::Failed;
            assert_eq!(status_of_bad(&m), "Sync failed");
        }
    }

    fn status_of_bad(m: &PageModel) -> String {
        let bar = bar_of(m);
        let text = bar.split("<u class='bad'>").nth(1).unwrap();
        text.split("</u>").next().unwrap().to_string()
    }

    #[test]
    fn more_says_why_there_is_no_sync_and_what_waits() {
        let fact = |m: &PageModel| {
            let page = render(m);
            let line = page.split("<span>Last sync</span>").nth(1).unwrap();
            line.split("</p>").next().unwrap().to_string()
        };
        let mut m = without(more(model(unread(3))), Network::Airplane);
        assert_eq!(fact(&m), "today 14:22 \u{2014} airplane mode is on");
        m.net.waiting = 2;
        assert_eq!(fact(&m), "today 14:22 \u{2014} airplane mode is on \u{b7} 2 to send");
        m.net.network = Network::Disconnected;
        m.net.synced = None;
        assert_eq!(fact(&m), "never \u{2014} no network now \u{b7} 2 to send");
        m.net.network = Network::Online;
        m.sync.outcome = PassOutcome::Ok;
        assert_eq!(fact(&m), "today 14:22 \u{2014} ok \u{b7} 2 to send");
    }

    #[test]
    fn an_empty_home_without_a_network_offers_wi_fi_once_and_no_sync() {
        let m = without(model(vec![]), Network::Airplane);
        let page = render(&m);
        assert_eq!(page.matches("Turn on Wi-Fi").count(), 1, "the slab, not the bar too");
        assert!(page.contains("<span class='cta'>Turn on Wi-Fi</span>"));
        assert!(page.contains("when the Kindle is online") && !page.contains("Sync now"));
        assert_eq!(status_of(&m), "Offline \u{b7} synced 14:22");
        let page = render(&without(model(vec![]), Network::Disconnected));
        assert!(!page.contains("Turn on Wi-Fi") && !page.contains("Sync now"));
        let mut waiting = m;
        waiting.net.connecting = true;
        assert!(render(&waiting).contains("<span class='cta'>Refresh</span>"));
    }

    #[test]
    fn a_book_that_could_not_be_sent_later_has_a_band_on_home_that_leads_to_the_reason() {
        let mut m = on(model(unread(3)));
        m.net.refused = Some(Refused {
            book: crate::outbox::Wanted {
                id: "1d0761c5ac75212a2f5e".into(),
                title: "Il <faro> in fondo al mare e altri racconti".into(),
                u: String::new(),
            },
            why: "unknown".into(),
        });
        let page = render(&m);
        assert!(
            page.contains(&format!(
                "<a class='band' href='/{TOKEN}/cat?k=book:1d0761c5ac75212a2f5e&amp;n=unknown'><span><b>\u{201c}Il &lt;faro&gt; in fondo al mare e\u{2026}\u{201d} could not be sent.</b></span><i>Why</i></a>"
            )),
            "{page}"
        );
        // On Home only, and after everything that says more.
        assert!(!render(&more(m.clone())).contains("could not be sent"));
        m.gate = Some(Gate::Paused);
        assert!(!render(&m).contains("could not be sent"));
        m.gate = None;
        m.net.refused.as_mut().unwrap().book.id = "'><b>".into();
        assert!(!render(&m).contains("could not be sent"));
    }

    #[test]
    fn an_empty_library_points_at_the_catalog_and_the_page_stays_clean() {
        let mut m = on(model(vec![]));
        m.books.clear();
        let page = render(&m);
        assert!(page.contains(&format!("href='/{TOKEN}/cat'><span class='cta alt'>Browse the Folio catalog</span>")));
        assert!(!page.contains("<script") && !page.contains('"'));
        assert!(!render(&model(vec![])).contains("Browse the Folio catalog"));
    }

    #[test]
    fn the_catalog_stylesheet_is_added_only_when_the_catalog_is_on() {
        assert!(!render(&model(unread(9))).contains(CATALOG_BAR_CSS));
        let page = render(&on(model(unread(9))));
        assert!(page.contains(CATALOG_BAR_CSS));
        for banned in ["url(", "@import", "<link", "http://", "https://", "expression("] {
            assert!(!CATALOG_BAR_CSS.contains(banned), "{banned}");
        }
        assert!(!CATALOG_BAR_CSS.contains('"'));
        for grey in ["#999", "#aaa", "#bbb", "#ccc", "#eee"] {
            assert!(!CATALOG_BAR_CSS.contains(grey), "{grey}");
        }
    }

    #[test]
    fn no_body_class_is_also_a_stylesheet_selector() {
        // `<body class='more'>` once matched the bar cell's `.more` rule and
        // lost its top padding.
        let whole_word = |needle: &str| -> Vec<usize> {
            CSS.match_indices(needle)
                .filter(|(at, _)| {
                    let next = CSS[at + needle.len()..].chars().next().unwrap_or(' ');
                    !(next.is_ascii_alphanumeric() || next == '-' || next == '_')
                })
                .map(|(at, _)| at)
                .collect()
        };
        for class in [".home", ".lib", ".more"] {
            assert!(whole_word(class).is_empty(), "`{class}` is a body class");
        }
        // `.b` only as `body.b`.
        for at in whole_word(".b") {
            assert!(CSS[..at].ends_with("body"), "a bare `.b` selector at {at}");
        }
        let page = render(&more(model(unread(2))));
        assert!(page.contains("<body class='more'>"));
        assert!(page.contains("<a class='c mo"));
    }

    #[test]
    fn the_page_never_hides_overflow_and_the_hero_picture_has_a_fixed_height() {
        // A shorter viewport degrades to a small scroll, never a clipped bar.
        let body_rule = CSS.lines().find(|line| line.starts_with("body{")).unwrap();
        assert!(!body_rule.contains("overflow"), "{body_rule}");
        // Hero pictures: fixed height, width from the picture, capped width.
        assert!(
            CSS.contains(".hcv img{width:auto;height:360px;max-width:240px;object-fit:contain;")
        );
    }

    #[test]
    fn more_between_the_browsers_bars_has_the_address_unless_it_would_push_the_bar_down() {
        let row = px(CSS, ".kv", "height");
        for links in 0..=6 {
            for titles in 0..=3 {
                for banded in [false, true] {
                    let mut m = more(model(unread(3)));
                    m.lan_address = Some(ADDRESS);
                    m.links = (0..links)
                        .map(|i| link(&format!("L{i}"), "https://kb.example.org/"))
                        .collect();
                    m.pending = (0..titles).map(|i| format!("T{i}").into()).collect();
                    m.notice = banded.then_some(Notice::Busy);
                    let page = render(&m);
                    let count = |class: &str| page.matches(&format!("class='{class}'")).count() as i32;
                    // 740 px are the window; the band stands in the 16 px of
                    // padding above the title.
                    let room = 740 - px(CSS, ".bar", "height")
                        - if banded { px(CSS, ".band", "flex") + 8 } else { 16 };
                    let height = px(CSS, ".pt", "height")
                        + count("sec") * (24 + 16)
                        + count("lk") * px(CSS, ".lk", "height")
                        + count("li") * px(CSS, ".li", "height")
                        + 4
                        + count("kv") * row;
                    let case = format!("{links} links, {titles} titles, band {banded}");
                    assert!(height <= room, "{case}: {height} of {room}");
                    let shown = page.contains("<span>Address</span>");
                    assert_eq!(shown, count("kv") == 4, "{case}");
                    assert!(shown || height + row > room, "{case}: there was room");
                }
            }
        }
    }

    #[test]
    fn more_with_a_band_lists_one_title_on_the_way() {
        let mut m = more(model(unread(10)));
        m.links = (0..6)
            .map(|i| link(&format!("L{i}"), "https://kb.example.org/"))
            .collect();
        m.pending = vec!["Aa".into(), "Bb".into(), "Cc".into()];
        let plain = render(&m);
        assert!(
            plain.contains("<span class='li'>Aa</span>")
                && plain.contains("<span class='li'>Bb</span>")
        );
        assert!(plain.contains("and 1 more"));
        m.notice = Some(Notice::Busy);
        let banded = render(&m);
        assert!(
            banded.contains("<span class='li'>Aa</span>")
                && !banded.contains("<span class='li'>Bb</span>")
        );
        assert!(banded.contains("and 2 more"));
        m.pending = vec!["Aa".into()];
        assert!(render(&m).contains("at the next sync"));
    }

    // ---- bands ----

    #[test]
    fn every_notice_has_its_band_and_a_band_replaces_the_label() {
        let books = vec![reading("a", "A", 5.0, 0), book("b", "B", None)];
        for (notice, text, action) in [
            (Notice::Busy, "<b>A sync is already running.</b>", "OK"),
            (
                Notice::Missing,
                "<b>That book&#39;s file is not on this Kindle.</b> It returns at the next sync.",
                "OK",
            ),
            (
                Notice::Unknown,
                "<b>Folio does not know that book on this Kindle.</b>",
                "OK",
            ),
            (
                Notice::Failed,
                "<b>The Kindle did not accept the request.</b> See kindled.log.",
                "OK",
            ),
        ] {
            let mut m = model(books.clone());
            m.notice = Some(notice);
            let page = render(&m);
            assert!(
                page.contains(&format!("<span>{text}</span><i>{action}</i></a>")),
                "{notice:?}\n{page}"
            );
            assert!(page.contains("<a class='band' href='/"), "{notice:?}");
            assert!(page.contains("<body class='home b'>"));
            assert!(
                !page.contains("class='lab'"),
                "the label gives way to the band"
            );
        }
        // A band leads back to where the page was.
        let mut m = lib(model(unread(30)), 2);
        m.notice = Some(Notice::Busy);
        assert!(render(&m).contains(&format!(
            "<a class='band' href='/{TOKEN}/home?v=lib&amp;p=2'>"
        )));
        assert!(render(&m).contains("<body class='lib b'>"));
    }

    #[test]
    fn every_gate_has_its_band_and_a_gated_page_has_no_book_forms() {
        let books = vec![reading("a", "A", 5.0, 0), book("b", "B", None)];
        let open = render(&model(books.clone()));
        assert_eq!(
            open.matches("action='/").count(),
            3, /* hero + row + sync */
            "{open}"
        );
        assert!(open.contains("<span class='cta'>Continue reading</span>"));
        assert!(!open.contains("class='band"));

        for (gate, lead, rest) in [
            (
                Gate::Paused,
                "Folio is paused.",
                "Nothing opens or syncs from here until the pause is lifted.",
            ),
            (
                Gate::NoLipc,
                "Browse only.",
                "Opening books from here is switched off (LIPC=0).",
            ),
            (
                Gate::Frozen,
                "Browse only.",
                "kindled does not trust this firmware yet (see kindled.log).",
            ),
        ] {
            let mut m = model(books.clone());
            m.gate = Some(gate);
            let page = render(&m);
            assert!(
                page.contains(&format!(
                    "<p class='band gate'><span><b>{lead}</b> {rest}</span></p>"
                )),
                "{gate:?}\n{page}"
            );
            assert!(
                !page.contains("/open'"),
                "{gate:?} still renders an open form"
            );
            assert!(!page.contains("<button type='submit'><span class='hrow'>"));
            assert!(page.contains("<div class='hero'><span class='dead'>"));
            assert!(page.contains("<span class='kick'>Last read</span>"));
            assert!(page.contains("<span class='cta off'>Open it from the Kindle Library</span>"));
            assert!(page.contains("<div class='rw'><span class='dead'>"));
            assert!(page.contains("<body class='home b'>"));
        }
        // A never-read book says New.
        let mut m = model(vec![book("n", "Never", None), book("m", "Other", None)]);
        m.gate = Some(Gate::NoLipc);
        assert!(render(&m).contains("<span class='kick'>New</span>"));
        // Shelf slots are dead too.
        let mut m = model(unread(8));
        m.gate = Some(Gate::Frozen);
        let page = render(&m);
        assert!(page.contains("<div class='slot'><span class='dead'>"));
        assert!(!page.contains("<form class='slot'"));
    }

    #[test]
    fn a_notice_wins_over_a_gate_except_the_notices_the_gate_explains() {
        let mut m = model(vec![book("a", "A", Some(5))]);
        m.gate = Some(Gate::Paused);
        m.notice = Some(Notice::Missing);
        let page = render(&m);
        assert!(page.contains("<a class='band'") && !page.contains("band gate"));
        for notice in [Notice::Paused, Notice::NoLipc, Notice::Frozen] {
            m.notice = Some(notice);
            let page = render(&m);
            assert_eq!(page.matches("class='band").count(), 1, "{notice:?}");
            assert!(page.contains("<p class='band gate'>"), "{notice:?}");
        }
        // The gate notice without a gate: no band at all.
        let mut open = model(vec![book("a", "A", Some(5))]);
        open.notice = Some(Notice::Paused);
        assert!(!render(&open).contains("class='band"));
    }

    #[test]
    fn busy_storage_is_a_black_band_and_an_empty_page() {
        let mut m = model(vec![reading("a", "A", 5.0, 0)]);
        m.storage_ok = false;
        m.pending = vec!["Soon".into()];
        let page = render(&m);
        assert!(page.contains(&format!(
            "<a class='band' href='/{TOKEN}/home'><span><b>Storage is busy.</b> Unplug USB, then tap Refresh.</span><i>Refresh</i></a>"
        )));
        assert!(!page.contains("class='hero") && !page.contains("class='shelf"));
        assert!(!page.contains("class='tc ghost") && !page.contains("Soon"));
        assert!(!page.contains("class='cta"));
        assert!(page.contains("<nav class='bar'>"));
        // More stays reachable, says so too, and does not claim "0 here".
        let on_more = render(&more(m));
        assert!(on_more.contains("<b>Storage is busy.</b>"));
        assert!(on_more.contains("<body class='more b'>"));
        assert!(!on_more.contains("<span>Books</span>"));
        assert!(on_more.contains("<span>Last sync</span>"));
    }

    #[test]
    fn notices_are_a_closed_set() {
        for notice in Notice::ALL {
            assert_eq!(Notice::from_code(notice.code()), Some(notice));
        }
        for bad in ["", "OPENING", "opening ", "<script>", "sync&x=1", "../x"] {
            assert_eq!(Notice::from_code(bad), None, "{bad:?}");
        }
        assert_eq!(Notice::ALL.len(), 16);
        // A successful open has no answer: the old code is just a plain page.
        assert_eq!(Notice::from_code("opening"), None);
        let mut m = model(vec![book("a", "A", Some(5))]);
        m.notice = Notice::from_code("opening");
        let page = render(&m);
        assert!(!page.contains("class='band") && !page.contains("Opening"));
        for view in [None, Some("home"), Some("x"), Some("LIB"), Some("<b>")] {
            assert_eq!(View::from_code(view), View::Home, "{view:?}");
        }
        assert_eq!(View::from_code(Some("lib")), View::Library);
        assert_eq!(View::from_code(Some("more")), View::More);
        for view in [View::Home, View::Library, View::More] {
            assert_eq!(View::from_code(Some(view.code())), view);
        }
    }

    // ---- More ----

    #[test]
    fn more_has_links_titles_on_the_way_and_the_facts() {
        let mut m = more(model(vec![
            reading("a", "Alpha", 5.0, 0),
            book("b", "Beta", None),
        ]));
        m.links = vec![
            link("Knowledge <base>", "https://kb.example.org/x?y=1#z"),
            link("Plain", "http://localhost:8080"),
        ];
        m.pending = (0..4)
            .map(|i| format!("[Ebook] Pending {i}").into())
            .collect();
        m.paused = true;
        m.books[1].available = false;
        let page = render(&m);
        assert!(page.contains("<body class='more'>"));
        assert!(page.contains(
            "<div class='pt'><h1>Folio</h1><span>kindled 0.4.1+abc1234 \u{b7} paused</span></div>"
        ));
        assert!(page.contains("<a class='lk' href='https://kb.example.org/x?y=1#z' rel='noreferrer noopener'>Knowledge &lt;base&gt;<span>kb.example.org</span></a>"));
        // Like the owner cell, More draws only https links.
        assert!(!page.contains("localhost:8080") && !page.contains(">Plain<"));
        assert!(page.contains("<b>On the way \u{b7} 4<span>and 2 more</span></b>"));
        assert!(
            page.contains("<span class='li'>Pending 0</span>\n<span class='li'>Pending 1</span>")
        );
        assert!(!page.contains("Pending 2"));
        assert!(page.contains("<p class='kv'><span>Last sync</span>today 14:22 \u{2014} ok</p>"));
        assert!(page.contains(
            "<p class='kv'><span>Books</span>1 here \u{b7} 1 file missing \u{b7} 4 on the way</p>"
        ));
        assert!(page.contains("<p class='kv'><span>Free space</span>12.4 GB</p>"));
        assert!(!page.contains("Address"), "without Wi-Fi there is none");
        m.lan_address = Some(ADDRESS);
        assert!(render(&m).contains(
            "<p class='kv'><span>Free space</span>12.4 GB</p>\n<p class='kv'><span>Address</span>192.168.1.37</p>\n"
        ));
        assert!(!page.contains("class='lab'"));
        assert!(!page.contains("class='hero") && !page.contains("class='slot"));
        // Short lists, no links, unknown free space: sections come and go.
        let mut small = more(model(vec![]));
        small.pending = vec!["One".into(), "Two".into()];
        small.free_bytes = None;
        let page = render(&small);
        assert!(page.contains("<b>On the way \u{b7} 2<span>at the next sync</span></b>"));
        assert!(!page.contains("Links") && !page.contains("Free space"));
        let nothing = render(&more(model(vec![])));
        assert!(!nothing.contains("On the way"));
        assert!(nothing.contains("<span>Books</span>0 here</p>"));
    }

    #[test]
    fn more_shows_at_most_six_links_and_the_sync_state() {
        let mut m = more(model(vec![]));
        m.links = (0..9)
            .map(|i| link(&format!("L{i}"), "https://kb.example.org/"))
            .collect();
        assert_eq!(render(&m).matches("class='lk'").count(), 6);
        m.sync.running = true;
        m.sync.outcome = PassOutcome::Errors;
        m.sync.errors = 3;
        assert!(render(&m).contains(
            "<span>Last sync</span>today 14:22 \u{2014} finished with 3 error(s) \u{b7} syncing now\u{2026}</p>"
        ));
        for (outcome, text) in [
            (PassOutcome::Failed, "server unreachable"),
            (PassOutcome::Paused, "paused"),
            (PassOutcome::Frozen, "refused (firmware changed)"),
            (PassOutcome::Guard, "storage not available"),
        ] {
            m.sync.running = false;
            m.sync.outcome = outcome;
            assert!(
                render(&m).contains(&format!("today 14:22 \u{2014} {text}</p>")),
                "{outcome:?}"
            );
        }
        m.sync = SyncStatus {
            when: None,
            outcome: PassOutcome::Never,
            errors: 0,
            running: false,
        };
        assert!(render(&m).contains("<span>Last sync</span>never</p>"));
        for outcome in [
            PassOutcome::Never,
            PassOutcome::Ok,
            PassOutcome::Errors,
            PassOutcome::Failed,
            PassOutcome::Paused,
            PassOutcome::Frozen,
            PassOutcome::Guard,
        ] {
            assert_eq!(PassOutcome::from_u8(outcome.to_u8()), outcome);
        }
        assert_eq!(PassOutcome::from_u8(200), PassOutcome::Never);
    }

    #[test]
    fn the_arrows_exist_in_library_only() {
        let mut m = model(unread(61));
        let arrows = |m: &PageModel| bar_of(m).matches("class='c tab n").count();
        assert_eq!(arrows(&m), 0, "Home draws no inert arrows");
        assert!(!bar_of(&m).contains("tab n off"));
        assert_eq!(arrows(&more(m.clone())), 0, "nor does More");
        assert!(!bar_of(&more(m.clone())).contains("tab n off"));
        m.view = View::Library;
        m.page = 1;
        let first = bar_of(&m);
        assert!(first.contains("<span class='c tab n off'>\u{2039}</span>"));
        assert!(first.contains("&page=2") || first.contains("2'>\u{203a}</a>"));
        m.page = 3;
        assert_eq!(arrows(&m), 2);
    }

    #[test]
    fn beside_the_owner_link_a_problem_loses_its_clock_not_its_meaning() {
        let mut m = model(unread(61));
        m.links = vec![link("Knowledge base", "https://kb.example.org/")];
        m.sync.outcome = PassOutcome::Errors;
        m.sync.errors = 1;
        m.sync.when = Some(NOW - 300);
        let bar = bar_of(&m);
        assert!(
            bar.contains("<u class='bad'>Synced \u{b7} 1 error</u>"),
            "{bar}"
        );
        // A clean pass keeps its clock; so does a bar with no owner cell.
        m.sync.outcome = PassOutcome::Ok;
        assert!(bar_of(&m).contains("<u>Synced "));
        assert!(!bar_of(&m).contains("<u>Synced</u>"));
        m.sync.outcome = PassOutcome::Errors;
        m.links.clear();
        assert!(bar_of(&m).contains("1 error</u>") && bar_of(&m).contains("Synced 1"));
    }

    #[test]
    fn more_lists_only_https_links_like_the_owner_cell() {
        let mut m = model(unread(3));
        m.view = View::More;
        m.links = vec![
            link("Plain", "http://plain.example.org/"),
            link("Js", "javascript:alert(1)"),
            link("Ok", "https://ok.example.org/"),
        ];
        let page = render(&m);
        assert!(page.contains("href='https://ok.example.org/'"));
        assert!(!page.contains("plain.example.org") && !page.contains("javascript:"));
        assert!(!page.contains(">Plain<"));
        m.links = vec![link("Plain", "http://plain.example.org/")];
        let page = render(&m);
        assert!(!page.contains("<b>Links</b>") && !page.contains("class='lk'"));
    }

    #[test]
    fn a_title_without_a_letter_gets_the_frame_and_a_centred_rule() {
        let mut dots = book("d", "\u{2026}", Some(NOW as u64 - 60));
        dots.author = Some("Nobody".into());
        let page = render(&model(vec![dots, book("e", "Else", None)]));
        assert!(page.contains("<span class='tc mono bare v"));
        let at = page.find("tc mono bare").unwrap();
        let span = &page[at..page[at..].find("</span>").unwrap() + at];
        assert!(span.contains("<s></s>") && !span.contains("<u>"));
        // With a letter (or a digit) the glyph stays.
        let page = render(&model(vec![
            book("c", "\u{c7}\u{e0} et l\u{e0}", Some(NOW as u64 - 60)),
            book("e", "Else", None),
        ]));
        assert!(page.contains("<u>\u{c7}</u><s></s>") && !page.contains("mono bare"));
    }

    #[test]
    fn host_of_reads_the_host_and_port_only() {
        assert_eq!(host_of("https://kb.example.org/a/b?c#d"), "kb.example.org");
        assert_eq!(host_of("http://h:8080"), "h:8080");
        assert_eq!(host_of("https://h?x"), "h");
        assert_eq!(host_of("weird"), "weird");
    }

    // ---- forms, bad ids, tokens ----

    #[test]
    fn an_unavailable_book_is_not_a_dead_link_and_a_bad_id_is_never_a_form() {
        let mut gone = book("g", "Gone", None);
        gone.available = false;
        let bad = book("../etc", "Bad id", Some(7));
        let page = render(&model(vec![gone, bad]));
        assert!(page.contains("<div class='rw dim'>"));
        assert!(!page.contains("value='g'") && !page.contains("../etc"));
        assert!(!page.contains("name='id'"));
        assert!(page.contains("<span class='cta off'>"));
        // The same on a shelf and in the grid.
        let mut books = unread(7);
        books.push(book("../x", "Bad", Some(9)));
        books.push(book("a b", "Bad too", Some(8)));
        for view in [View::Home, View::Library] {
            let mut m = model(books.clone());
            m.view = view;
            let page = render(&m);
            assert!(!page.contains("../x") && !page.contains("a b'"), "{view:?}");
        }
    }

    #[test]
    fn a_short_token_is_never_written_into_a_link() {
        let mut m = model(vec![book("a", "A", None)]);
        m.token = "short".into();
        let page = render(&m);
        assert!(!page.contains("short"));
    }

    #[test]
    fn every_action_is_a_post_form_and_every_link_is_a_get_of_our_own_page() {
        let mut m = model(unread(40));
        m.view = View::Library;
        m.page = 2;
        m.links = vec![link("KB", "https://kb.example.org/")];
        for view in [View::Home, View::Library, View::More] {
            m.view = view;
            let page = render(&m);
            for form in page.split("<form ").skip(1) {
                let head = form.split('>').next().unwrap();
                assert!(head.contains("method='post'"), "{head}");
                assert!(
                    head.contains(&format!("action='/{TOKEN}/open'"))
                        || head.contains(&format!("action='/{TOKEN}/sync'")),
                    "{head}"
                );
            }
            for anchor in page.split("<a ").skip(1) {
                let head = anchor.split('>').next().unwrap();
                let href = head
                    .split("href='")
                    .nth(1)
                    .unwrap()
                    .split('\'')
                    .next()
                    .unwrap();
                assert!(
                    href.starts_with(&format!("/{TOKEN}/home"))
                        || href == "https://kb.example.org/",
                    "{href}"
                );
                if href.starts_with("https:") {
                    assert!(head.contains("rel='noreferrer noopener'"));
                }
            }
            assert!(!page.contains("target="));
        }
    }

    #[test]
    fn the_page_is_one_document_with_no_script_and_no_external_resource() {
        let mut m = model(vec![reading("a", "A", 5.0, 0), book("b", "B", None)]);
        m.links = vec![link("KB", "https://kb.example.org/")];
        for view in [View::Home, View::Library, View::More] {
            m.view = view;
            let page = render(&m);
            assert!(page.starts_with("<!doctype html>\n<html lang='en'>"));
            for forbidden in [
                "<script",
                "<link",
                "<iframe",
                "<base",
                "http-equiv",
                "@import",
                "url(",
                "src='http",
                "javascript:",
                "onclick",
            ] {
                assert!(!page.contains(forbidden), "{forbidden}");
            }
            assert_eq!(page.matches("<style>").count(), 1);
            assert!(!page.contains('"'));
        }
    }

    #[test]
    fn the_stylesheet_is_generic_families_and_plain_greys() {
        assert!(!CSS.contains('"'));
        assert!(!CSS.contains("url(") && !CSS.contains("@import") && !CSS.contains("@font-face"));
        assert!(!CSS.contains("animation") && !CSS.contains("transition"));
        assert!(!CSS.contains("opacity"));
        // Every font declaration names only generic families.
        for rule in CSS.split(['{', '}']) {
            for decl in rule.split(';') {
                let decl = decl.trim();
                if let Some(value) = decl.strip_prefix("font:") {
                    let family = value.split_whitespace().last().unwrap();
                    assert!(
                        family == "sans-serif" || family == "serif" || family == "inherit",
                        "{decl}"
                    );
                }
                assert!(!decl.starts_with("font-family"), "{decl}");
            }
        }
        for family in [
            "Ember",
            "Bookerly",
            "Baskerville",
            "Caecilia",
            "Helvetica",
            "Arial",
        ] {
            assert!(!CSS.contains(family), "{family}");
        }
        // Colours: black, white and the four greys that were measured clean.
        let mut rest = CSS;
        while let Some(at) = rest.find('#') {
            let hex: String = rest[at + 1..]
                .chars()
                .take_while(|c| c.is_ascii_hexdigit())
                .collect();
            assert!(
                ["000", "fff", "555", "888", "ddd"].contains(&hex.as_str()),
                "colour #{hex}"
            );
            rest = &rest[at + 1..];
        }
        assert!(!CSS.contains("rgb") && !CSS.contains("gray") && !CSS.contains("grey"));
    }

    // ---- reader profiles ----

    use crate::api::Quote;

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

    /// Nicola (reader 1, whose Home it is) and Serena (reader 2).
    fn two() -> People {
        People {
            readers: vec![reader("1", "Nicola"), reader("2", "Serena")],
            active: 0,
        }
    }

    fn owned(mut book: BookView, owner: &str) -> BookView {
        book.owner = Some(owner.into());
        book
    }

    fn with_people(mut m: PageModel, people: People) -> PageModel {
        m.people = Some(people);
        m
    }

    fn pending_for(title: &str, owner: &str) -> Pending {
        Pending {
            owner: Some(owner.into()),
            ..Pending::from(title)
        }
    }

    /// The ids of the books a page can open, in page order.
    fn opened(page: &str) -> Vec<String> {
        page.split("name='id' value='")
            .skip(1)
            .map(|rest| rest.split('\'').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn without_two_readers_every_page_is_the_page_without_the_feature() {
        let mut books = unread(9);
        books[0] = reading("r1", "Reading", 40.0, 1);
        books[1].author = Some("An Author".into());
        let base = |view: View, catalog: bool| {
            let mut m = model(books.clone());
            m.view = view;
            m.catalog = catalog;
            m.pending = vec!["Soon".into()];
            m.links = vec![link("Knowledge base", "https://kb.example.org/")];
            m
        };
        // The same Kindle, with everything reader profiles could add to the
        // model except two usable readers.
        let owned_books: Vec<BookView> = books
            .iter()
            .enumerate()
            .map(|(index, book)| owned(book.clone(), if index % 2 == 0 { "1" } else { "2" }))
            .collect();
        let lone = People {
            readers: vec![reader("1", "Nicola")],
            active: 0,
        };
        let bad_id = People {
            readers: vec![reader("1", "Nicola"), reader("x", "Serena")],
            active: 0,
        };
        let bad_active = People {
            active: 2,
            ..two()
        };
        for catalog in [false, true] {
            for view in [View::Home, View::Library, View::More] {
                let expected = render(&base(view, catalog));
                assert!(!expected.contains(PEOPLE_CSS) && !expected.contains("class='chip"));
                for people in [
                    None,
                    Some(lone.clone()),
                    Some(bad_id.clone()),
                    Some(bad_active.clone()),
                ] {
                    let mut m = base(view, catalog);
                    m.books = owned_books.clone();
                    m.pending = vec![pending_for("Soon", "2")];
                    m.people = people;
                    m.shelf = Shelf::All;
                    m.sort = Sort::Title;
                    assert_eq!(render(&m), expected, "{view:?} {catalog}");
                    m.shelf = Shelf::Reader("2".into());
                    m.sort = Sort::Author;
                    // The answer of the People screen is no answer here.
                    m.notice = Some(Notice::NoReader);
                    assert_eq!(render(&m), expected, "{view:?} {catalog}");
                    assert_eq!(catalog_bar(&m), catalog_bar(&base(view, catalog)));
                    assert_eq!(chip(&m), "");
                    assert!(active_reader(&m).is_none());
                }
            }
            // The People screen is Home, and its answer has no band.
            let home = render(&base(View::Home, catalog));
            let mut who = base(View::Who, catalog);
            assert_eq!(render(&who), home);
            who.notice = Some(Notice::NoReader);
            who.people = Some(lone.clone());
            assert_eq!(render(&who), home);
        }
    }

    #[test]
    fn home_is_the_active_readers_with_the_shared_books_and_a_chip_to_people() {
        let mine = owned(reading("m1", "Mine One", 40.0, 2), "1");
        // Read more recently than anything of Nicola's: the hero of 0.5.0.
        let hers = owned(reading("h1", "Hers One", 60.0, 0), "2");
        let shared = reading("s1", "Shared One", 10.0, 3);
        let mut m = with_people(model(vec![mine, hers, shared]), two());
        let page = render(&m);
        assert!(page.contains("<span class='ht xl'>Mine One</span>"), "{page}");
        assert!(page.contains("Shared One") && !page.contains("Hers One"));
        assert!(page.contains("<span>2 books</span>"));
        assert!(page.contains(&format!(
            "<a class='chip at' href='/{TOKEN}/home?v=who'><b>N</b><span>Nicola</span></a>"
        )));
        assert!(page.contains(PEOPLE_CSS));
        assert!(page.contains("<body class='home'>"));
        // The Library exists from the first book: it is where Serena's are.
        assert!(bar_of(&m).contains(&format!("href='/{TOKEN}/home?v=lib'>Library</a>")));

        // Serena's Home on the same Kindle.
        m.people = Some(People {
            active: 1,
            ..two()
        });
        m.pending = vec![
            pending_for("For Nicola", "1"),
            pending_for("For Serena", "2"),
            "For anybody".into(),
        ];
        let page = render(&m);
        assert!(page.contains("<span class='ht xl'>Hers One</span>"), "{page}");
        assert!(page.contains("Shared One") && !page.contains("Mine One"));
        assert!(page.contains("<b>S</b><span>Serena</span>"));
        // What is on the way counts when it is hers or nobody's.
        assert!(page.contains("<span>2 books \u{b7} 2 on the way</span>"), "{page}");
        assert!(page.contains("For Serena") && page.contains("For anybody"));
        assert!(!page.contains("For Nicola"));
        // More lists everything on its way to the Kindle.
        let page = render(&more(m));
        assert!(page.contains("On the way \u{b7} 3"), "{page}");
    }

    #[test]
    fn a_reader_without_books_gets_an_empty_home_that_leads_somewhere() {
        let books: Vec<BookView> = unread(3).into_iter().map(|b| owned(b, "1")).collect();
        let mut m = with_people(
            model(books),
            People {
                active: 1,
                ..two()
            },
        );
        let page = render(&m);
        assert!(page.contains("<h1>No books for Serena yet</h1>"), "{page}");
        assert!(page.contains("The other readers have 3 books on it."));
        assert!(page.contains(&format!(
            "<a href='/{TOKEN}/home?v=lib&amp;t=all'><span class='cta'>See everyone&#39;s books</span></a>"
        )));
        assert!(!page.contains("/cat") && !page.contains("class='hero"));
        assert!(page.contains("class='chip at'"));
        // The bar keeps its Sync now (the page has no slab of its own) and
        // leads to the Library.
        let bar = bar_of(&m);
        assert!(bar.contains("<b>Sync now</b>") && bar.contains(">Library</a>"), "{bar}");

        // With the catalog: that first, everybody's books second.
        m.catalog = true;
        let page = render(&m);
        assert!(page.contains(&format!(
            "<a href='/{TOKEN}/cat'><span class='cta'>Browse the Folio catalog</span></a>"
        )));
        assert!(page.contains("<span class='cta alt'>See everyone&#39;s books</span>"));
        let browse = page.find("Browse the Folio catalog").unwrap();
        assert!(browse < page.find("See everyone").unwrap());

        // Something is on its way to that reader's Home: hers, or one that
        // is not known to be anybody's, so the page does not say whose.
        m.pending = vec![pending_for("Soon", "2"), pending_for("Not hers", "1")];
        let page = render(&m);
        assert!(page.contains("<h1>On the way</h1>"), "{page}");
        assert!(page.contains("<p>1 book arrives at the next sync.</p>"), "{page}");
        m.pending.push("Just sent".into());
        let page = render(&m);
        assert!(page.contains("<p>2 books arrive at the next sync.</p>"), "{page}");
        assert!(!page.contains("for Serena arrive"));

        // Nothing on the Kindle at all: the first-run page, with the chip.
        let none = with_people(model(vec![]), two());
        let page = render(&none);
        assert!(page.contains("<h1>No books yet</h1>") && page.contains("class='chip at'"));
        assert!(page.contains("<span class='cta'>Sync now</span>"));
        assert!(!bar_of(&none).contains(">Library</a>"));
    }

    #[test]
    fn people_has_a_card_per_reader_and_every_other_card_is_a_button() {
        let mut nicola = reader("1", "Nicola");
        nicola.streak_days = Some(3);
        nicola.week_minutes = Some(95);
        nicola.finished_year = Some(4);
        nicola.quote = Some(Quote {
            text: "A line <worth> keeping.".into(),
            title: "[Ebook] Stoner".into(),
        });
        let mut serena = reader("2", "Serena");
        serena.streak_days = Some(0);
        serena.week_minutes = Some(45);
        serena.quote = Some(Quote {
            text: "Not shown: she is not the reader here.".into(),
            title: String::new(),
        });
        let mut done = book("s1", "Done", Some(NOW as u64 - 86_400));
        done.progress = Some(100.0);
        let books = vec![
            owned(reading("n1", "Stoner", 34.0, 1), "1"),
            owned(reading("n2", "Older", 80.0, 9), "1"),
            owned(book("n3", "Unread", None), "1"),
            owned(done, "2"),
            book("sh", "Shared", None),
        ];
        let people = People {
            readers: vec![nicola, serena, reader("3", "Marta")],
            active: 0,
        };
        let mut m = with_people(model(books), people);
        m.view = View::Who;
        let page = render(&m);
        assert!(page.contains("<body class='ppl n3'>"), "{page}");
        assert!(page.contains(
            "<div class='pt'><h1>Who&#39;s reading?</h1><span>5 books on this Kindle \u{b7} 1 shared</span></div>"
        ));
        // The reader whose Home it is: marked, and nothing to press.
        assert_eq!(page.matches("<div class='pc on'>").count(), 1);
        assert!(page.contains(
            "<span class='pi'>N</span><span class='pm'><span class='pn'><b>Nicola</b><i>Current reader</i></span>\
             <span class='pr'><b>Stoner</b> \u{b7} 34%</span>\
             <span class='ps'>3 books and 1 shared \u{b7} 3-day streak \u{b7} 1 h 35 min this week \u{b7} 4 finished in 2026</span>"
        ), "{page}");
        // A finished book, a stat that is zero left out, no stat at all; a
        // reader with nothing of their own has the shared book on their shelf.
        assert!(page.contains(
            "<span class='pn'><b>Serena</b></span><span class='pr'>Finished <b>Done</b></span>\
             <span class='ps'>1 book and 1 shared \u{b7} 45 min this week</span>"
        ), "{page}");
        assert!(page.contains(
            "<span class='pn'><b>Marta</b></span><span class='pr'>Nothing started yet</span>\
             <span class='ps'>1 shared book</span>"
        ));
        // The others: one form each, carrying only the reader's id.
        assert_eq!(page.matches(&format!("<form class='pc' method='post' action='/{TOKEN}/who'>")).count(), 2);
        assert!(page.contains("<input type='hidden' name='id' value='2'><button type='submit'>"));
        assert!(page.contains("name='id' value='3'") && !page.contains("name='id' value='1'"));
        // The active reader's highlight of the day, escaped, with its book.
        assert!(page.contains(
            "<div class='pq'><b>Nicola&#39;s highlight of the day</b>\
             <p>\u{201c}A line &lt;worth&gt; keeping.\u{201d}</p><span>Stoner</span></div>"
        ), "{page}");
        assert!(!page.contains("Not shown"));
        // The bar leads back to Home, and marks no tab.
        let bar = bar_of(&m);
        assert!(bar.contains(">Home</a>") && bar.contains(">Library</a>") && !bar.contains(" on'"));
        // An answer returns here.
        assert!(bar.contains("<input type='hidden' name='v' value='who'>"));

        // No quote, or one without a title.
        m.people.as_mut().unwrap().active = 2;
        assert!(!render(&m).contains("class='pq'"));
        m.people.as_mut().unwrap().active = 1;
        let page = render(&m);
        assert!(page.contains("<b>Serena&#39;s highlight of the day</b>"));
        assert!(page.contains("reader here.\u{201d}</p></div>"), "{page}");
        // A card tells what that reader's Home will show: a shared book that
        // is being read is on everybody's, and says that it is shared.
        let mut everyones = m.clone();
        everyones.books = vec![reading("sh", "Wharf", 2.0, 0), book("s2", "Unread", None)];
        let page = render(&everyones);
        assert_eq!(
            page.matches(
                "<span class='pr'><b>Wharf</b> \u{b7} 2% \u{b7} shared</span><span class='ps'>2 shared books"
            )
            .count(),
            3,
            "{page}"
        );
        everyones.books.clear();
        let page = render(&everyones);
        assert_eq!(page.matches("<span class='ps'>No books here yet").count(), 3, "{page}");
        // While storage is busy nothing is claimed about anybody's books.
        m.storage_ok = false;
        let page = render(&m);
        assert!(page.contains("<span class='pr'></span><span class='ps'>45 min this week</span>"), "{page}");
        assert!(!page.contains("Nothing started") && !page.contains("on this Kindle"));
    }

    #[test]
    fn people_holds_from_two_to_six_readers_and_escapes_what_it_shows() {
        let evil = "<img src=x onerror=y>";
        for count in 2..=6usize {
            let readers: Vec<Reader> = (1..=count)
                .map(|n| reader(&n.to_string(), &format!("Reader {n} {evil}")))
                .collect();
            let mut m = with_people(
                model(vec![owned(reading("a", evil, 10.0, 1), "1")]),
                People {
                    readers,
                    active: count - 1,
                },
            );
            m.view = View::Who;
            let page = render(&m);
            assert!(page.contains(&format!("<body class='ppl n{count}'>")), "{count}");
            assert_eq!(page.matches("<span class='pcr'>").count(), count);
            assert_eq!(page.matches(&format!("action='/{TOKEN}/who'")).count(), count - 1);
            assert_eq!(page.matches("<div class='pc on'>").count(), 1);
            assert!(!page.contains("<img src=x") && !page.contains('"'), "{count}");
            assert!(page.contains("&lt;img src=x onerror=y&gt;"));
        }
        // The room under six cards is two lines of the quote.
        assert!(PEOPLE_CSS.contains(".n6 .pq p{-webkit-line-clamp:2}"));
        assert!(PEOPLE_CSS.contains(".n5 .pcr,.n6 .pcr{height:83px}"));
    }

    #[test]
    fn a_readers_stats_are_worded_and_left_out_when_absent_or_zero() {
        assert_eq!(duration_text(45), "45 min");
        assert_eq!(duration_text(60), "1 h");
        assert_eq!(duration_text(95), "1 h 35 min");
        assert_eq!(duration_text(600), "10 h");
        let m = with_people(model(vec![]), two());
        let l = layout(&m);
        let mut r = reader("1", "Nicola");
        assert!(l.stats(&r).is_empty());
        r.streak_days = Some(1);
        r.week_minutes = Some(0);
        r.finished_year = Some(1);
        assert_eq!(l.stats(&r), ["1-day streak", "1 finished in 2026"]);
        r.streak_days = Some(12);
        r.week_minutes = Some(125);
        r.finished_year = None;
        assert_eq!(l.stats(&r), ["12-day streak", "2 h 5 min this week"]);
        // Without a clock the year is not named.
        let mut blind = m.clone();
        blind.local = |_| None;
        r.finished_year = Some(3);
        assert_eq!(layout(&blind).stats(&r).last().unwrap(), "3 finished this year");
    }

    #[test]
    fn a_reader_is_named_by_the_first_word_unless_two_would_read_the_same() {
        assert_eq!(first_name("Maria Antonietta Rossini"), "Maria");
        assert_eq!(first_name("Nicola"), "Nicola");
        assert_eq!(first_name("Bartholomew-Christopher"), "Bartholomew\u{2026}");
        assert_eq!(first_name("Twelve-chars"), "Twelve-chars");
        assert_eq!(monogram_of("nicola"), "N");
        assert_eq!(monogram_of("\u{e9}lan"), "\u{c9}");
        assert_eq!(monogram_of("(7 of 9)"), "7");
        assert_eq!(monogram_of("!!!"), "\u{b7}");
        let people = People {
            readers: vec![
                reader("1", "Maria Rossi"),
                reader("2", "Maria Bianchi"),
                reader("3", "Serena Neri"),
            ],
            active: 0,
        };
        assert_eq!(short_name(&people, &people.readers[0]), "Maria Rossi");
        assert_eq!(short_name(&people, &people.readers[2]), "Serena");
        let m = with_people(model(unread(1)), people);
        assert!(render(&m).contains("<b>M</b><span>Maria Rossi</span>"));
    }

    fn shelf_books() -> Vec<BookView> {
        let mut zebra = owned(reading("a", "Zebra", 10.0, 1), "1");
        zebra.author = Some("Carla".into());
        let mut apple = owned(book("b", "Apple", None), "2");
        apple.author = Some("Bruno".into());
        let mut mango = book("c", "Mango", None);
        mango.author = Some("anna".into());
        let banana = owned(book("d", "Banana", None), "1");
        vec![zebra, apple, mango, banana]
    }

    fn shelf(shelf: Shelf, sort: Sort) -> PageModel {
        let mut m = lib(with_people(model(shelf_books()), two()), 1);
        m.shelf = shelf;
        m.sort = sort;
        m
    }

    #[test]
    fn the_library_has_a_tab_per_reader_then_all_each_with_its_count() {
        let page = render(&shelf(Shelf::Mine, Sort::Recent));
        assert!(page.contains("<body class='lib pp'>"), "{page}");
        let tabs = page
            .split("<div class='lt'>")
            .nth(1)
            .unwrap()
            .split("</div>")
            .next()
            .unwrap();
        assert_eq!(
            tabs,
            format!(
                "\n<a class='on' href='/{TOKEN}/home?v=lib'><b>N</b><span>Nicola</span><u>3</u></a>\n\
                 <a href='/{TOKEN}/home?v=lib&amp;t=2'><span>Serena</span><u>2</u></a>\n\
                 <a href='/{TOKEN}/home?v=lib&amp;t=all'><span>All</span><u>4</u></a>\n"
            )
        );
        // The active reader's shelf: their books and the shared one, in
        // Home's order, and nothing says whose (it is theirs to read).
        assert_eq!(opened(&page), ["a", "d", "c"]);
        assert!(!page.contains("class='ob'") && !page.contains("name='t'"));
        assert!(!page.contains("class='lab'"));
        assert!(page.contains("<i>3 books</i></div>"));

        // Another reader's shelf: hers and the shared one; hers are marked.
        let page = render(&shelf(Shelf::Reader("2".into()), Sort::Recent));
        assert_eq!(opened(&page), ["b", "c"]);
        assert_eq!(page.matches("<em class='ob'>Serena</em>").count(), 1);
        assert!(page.contains(&format!(
            "<a class='on' href='/{TOKEN}/home?v=lib&amp;t=2'><span>Serena</span><u>2</u></a>"
        )));
        assert!(page.contains(&format!("<a href='/{TOKEN}/home?v=lib'><b>N</b><span>Nicola</span>")));
        // A button there returns there.
        assert!(page.contains("<input type='hidden' name='t' value='2'>"));

        // All: every book, each owner named, a shared book left bare.
        let page = render(&shelf(Shelf::All, Sort::Recent));
        assert_eq!(opened(&page), ["a", "b", "d", "c"]);
        assert_eq!(page.matches("<em class='ob'>Nicola</em>").count(), 2);
        assert_eq!(page.matches("<em class='ob'>Serena</em>").count(), 1);
        assert!(page.contains("<i>4 books</i></div>"));

        // A tab of the active reader's own id, or of nobody known, is theirs.
        let mine = render(&shelf(Shelf::Mine, Sort::Recent));
        assert_eq!(render(&shelf(Shelf::Reader("1".into()), Sort::Recent)), mine);
        assert_eq!(render(&shelf(Shelf::Reader("9".into()), Sort::Recent)), mine);

        // Many readers: the tabs tighten.
        let mut many = shelf(Shelf::Mine, Sort::Recent);
        many.people = Some(People {
            readers: (1..=6).map(|n| reader(&n.to_string(), &format!("Reader{n}"))).collect(),
            active: 0,
        });
        let page = render(&many);
        assert!(page.contains("<div class='lt many'>"));
        assert_eq!(page.split("<div class='lt many'>").nth(1).unwrap().split("</div>").next().unwrap().matches("<a").count(), 7);
    }

    #[test]
    fn the_library_sorts_by_recent_title_or_author_and_keeps_tab_and_order_in_every_link() {
        assert_eq!(opened(&render(&shelf(Shelf::All, Sort::Title))), ["b", "d", "c", "a"]);
        // By author as shown, whatever its case; a book without one is last.
        let page = render(&shelf(Shelf::All, Sort::Author));
        assert_eq!(opened(&page), ["c", "b", "a", "d"]);
        // Sorted by author, a typeset cover's caption is the author too.
        assert!(page.contains("<span class='st'>anna</span>"));
        let sort = page.split("<div class='ls'>").nth(1).unwrap().split("</div>").next().unwrap();
        assert_eq!(
            sort,
            format!(
                "<span><b>Sort</b><a href='/{TOKEN}/home?v=lib&amp;t=all'>Recent</a>\
                 <a href='/{TOKEN}/home?v=lib&amp;t=all&amp;s=title'>Title</a>\
                 <a class='on' href='/{TOKEN}/home?v=lib&amp;t=all&amp;s=author'>Author</a></span><i>4 books</i>"
            )
        );
        // The tabs keep the order, the forms carry both.
        assert!(page.contains(&format!("href='/{TOKEN}/home?v=lib&amp;s=author'><b>N</b>")));
        assert!(page.contains(&format!("href='/{TOKEN}/home?v=lib&amp;t=2&amp;s=author'><span>Serena</span>")));
        assert!(page.contains(
            "<input type='hidden' name='t' value='all'><input type='hidden' name='s' value='author'>"
        ));
        // The sync cell's refresh and the Library cell stay on the shelf.
        let mut requested = shelf(Shelf::All, Sort::Author);
        requested.notice = Some(Notice::Sync);
        assert!(render(&requested).contains(&format!(
            "content='15;url=/{TOKEN}/home?v=lib&amp;t=all&amp;s=author'"
        )));
        assert!(bar_of(&requested).contains(&format!(
            "<a class='c tab on' href='/{TOKEN}/home?v=lib&amp;t=all&amp;s=author'>Library</a>"
        )));
        // Home and More know no tab: their Library link is the plain one.
        let mut home = shelf(Shelf::All, Sort::Author);
        home.view = View::Home;
        assert!(bar_of(&home).contains(&format!("href='/{TOKEN}/home?v=lib'>Library</a>")));
    }

    #[test]
    fn the_library_pages_and_the_bars_cells_keep_the_tab_and_the_order() {
        let books = |count: usize| -> Vec<BookView> {
            unread(count).into_iter().map(|b| owned(b, "2")).collect()
        };
        // Twenty books of Serena's, seen by Nicola: nothing on his shelf, two
        // pages on hers.
        let mut m = lib(with_people(model(books(20)), two()), 2);
        m.shelf = Shelf::Reader("2".into());
        m.sort = Sort::Title;
        let page = render(&m);
        assert_eq!(opened(&page).len(), 5);
        assert!(page.contains("<i>16\u{2013}20 of 20</i></div>"), "{page}");
        let bar = bar_of(&m);
        assert!(bar.contains(&format!(
            "<a class='c tab' href='/{TOKEN}/home?v=lib&amp;t=2&amp;s=title'>Library</a>"
        )), "{bar}");
        assert!(bar.contains(&format!(
            "<a class='c tab n on' href='/{TOKEN}/home?v=lib&amp;t=2&amp;s=title&amp;p=2'>2</a>"
        )), "{bar}");
        // His own shelf is empty and says so, with the tabs still there.
        m.shelf = Shelf::Mine;
        let page = render(&m);
        assert!(page.contains("<p class='le'>No books for Nicola on this Kindle yet.</p>"), "{page}");
        assert!(page.contains("<span>Nicola</span><u>0</u>") && page.contains("<span>Serena</span><u>20</u>"));
        assert!(opened(&page).is_empty());
        // With the catalog on the empty shelf leads there.
        m.catalog = true;
        assert!(render(&m).contains(&format!(
            "<p class='le'>No books for Nicola on this Kindle yet.<a href='/{TOKEN}/cat'>Browse the Folio catalog</a></p>"
        )));

        // From 46 books the bar has arrows; they turn pages on the same shelf.
        let mut m = lib(with_people(model(books(50)), two()), 3);
        m.shelf = Shelf::All;
        let bar = bar_of(&m);
        assert!(bar.contains(&format!("href='/{TOKEN}/home?v=lib&amp;t=all'>Library<u>3/4</u></a>")), "{bar}");
        assert!(bar.contains(&format!("href='/{TOKEN}/home?v=lib&amp;t=all&amp;p=2'>\u{2039}</a>")));
        assert!(bar.contains(&format!("href='/{TOKEN}/home?v=lib&amp;t=all&amp;p=4'>\u{203a}</a>")));
        // On Home the cells count the active reader's shelf, which is empty.
        m.view = View::Home;
        let bar = bar_of(&m);
        assert!(bar.contains(&format!("href='/{TOKEN}/home?v=lib'>Library</a>")), "{bar}");
        assert!(!bar.contains("class='c tab n"));
    }

    #[test]
    fn a_library_book_has_a_details_target_of_its_own_when_the_catalog_can_name_it() {
        let known = "e7b5786676cad3a14fd9";
        let mut books: Vec<BookView> = unread(17);
        books.push(book(known, "Known to the catalog", None));
        let mut m = lib(with_people(model(books), two()), 2);
        m.catalog = true;
        m.shelf = Shelf::All;
        m.sort = Sort::Title;
        let page = render(&m);
        // The cover is the button that opens; the caption is the link.
        assert!(page.contains(&format!(
            "<div class='slot sp'><form method='post' action='/{TOKEN}/open'>\
             <input type='hidden' name='id' value='{known}'>"
        )), "{page}");
        assert!(page.contains(&format!(
            "</button></form><a class='dt' href='/{TOKEN}/cat?k=book:{known}&amp;b=lib:all.title&amp;bp=2'>\
             <span class='st'></span><span class='ss'><b>New</b></span></a></div>"
        )), "{page}");
        // An id the catalog cannot name, and the catalog off: a caption, no link.
        assert_eq!(page.matches("<a class='dt'").count(), 1);
        assert_eq!(page.matches("<span class='dt'>").count(), 2);
        m.catalog = false;
        assert!(!render(&m).contains("<a class='dt'") && !render(&m).contains("/cat"));
        // Books that cannot be opened keep their details.
        m.catalog = true;
        m.gate = Some(Gate::NoLipc);
        let page = render(&m);
        assert!(page.contains("<div class='slot sp'><span class='dead'>"));
        assert_eq!(page.matches("<a class='dt'").count(), 1);
        assert!(!page.contains("/open'"));

        // The key names the shelf, is one the catalog accepts, and leads back.
        for (shelf, sort, page_no, key, back) in [
            (Shelf::Mine, Sort::Recent, 1, "lib", "?v=lib"),
            (Shelf::Mine, Sort::Author, 3, "lib:me.author", "?v=lib&amp;s=author&amp;p=3"),
            (Shelf::All, Sort::Title, 2, "lib:all.title", "?v=lib&amp;t=all&amp;s=title&amp;p=2"),
            (Shelf::Reader("42".into()), Sort::Recent, 1, "lib:42.recent", "?v=lib&amp;t=42"),
        ] {
            assert_eq!(lib_key(&shelf, sort), key);
            assert!(crate::catalog_api::valid_key(key), "{key}");
            assert_eq!(
                library_back(TOKEN, key, page_no),
                Some(format!("/{TOKEN}/home{back}")),
                "{key}"
            );
        }
        for other in ["", "new", "library", "front", "li", "authors:lib", "LIB"] {
            assert_eq!(library_back(TOKEN, other, 1), None, "{other}");
        }
        // Whatever follows `lib:` falls back to the defaults, never into the URL.
        assert_eq!(
            library_back(TOKEN, "lib:x.y", 0),
            Some(format!("/{TOKEN}/home?v=lib"))
        );
        assert_eq!(library_back("<bad>", "lib", 1), Some("//home?v=lib".to_string()));
    }

    #[test]
    fn more_has_the_chip_and_keeps_its_height() {
        let m = more(with_people(model(unread(3)), two()));
        let page = render(&m);
        assert!(page.contains(&format!(
            "<div class='pt'><h1>Folio</h1><a class='chip' href='/{TOKEN}/home?v=who'><b>N</b><span>Nicola</span></a></div>"
        )), "{page}");
        // The version moved into the heading of the facts: no line was added.
        assert!(page.contains("<div class='sec'><b>This Kindle<span>kindled 0.4.1+abc1234</span></b>"));
        assert_eq!(page.matches("class='kv'").count(), render(&more(model(unread(3)))).matches("class='kv'").count());
        assert!(page.contains("<p class='kv'><span>Books</span>3 here</p>"));
    }

    #[test]
    fn the_view_shelf_and_order_are_closed_sets() {
        assert_eq!(View::from_code(Some("who")), View::Who);
        assert_eq!(View::Who.code(), "who");
        for (code, shelf) in [
            (Some("all"), Shelf::All),
            (Some("2"), Shelf::Reader("2".into())),
            (Some("999999999"), Shelf::Reader("999999999".into())),
            (None, Shelf::Mine),
            (Some(""), Shelf::Mine),
            (Some("ALL"), Shelf::Mine),
            (Some("me"), Shelf::Mine),
            (Some("1234567890"), Shelf::Mine),
            (Some("2'"), Shelf::Mine),
            (Some("<b>"), Shelf::Mine),
        ] {
            assert_eq!(Shelf::from_code(code), shelf, "{code:?}");
        }
        for sort in Sort::ALL {
            assert_eq!(Sort::from_code(Some(sort.code())), sort);
        }
        for junk in [None, Some(""), Some("Title"), Some("recent "), Some("<i>")] {
            assert_eq!(Sort::from_code(junk), Sort::Recent, "{junk:?}");
        }
        assert_eq!(shelf_query(&Shelf::Mine, Sort::Recent, "&"), "");
        assert_eq!(shelf_query(&Shelf::All, Sort::Title, "&"), "&t=all&s=title");
        assert_eq!(shelf_query(&Shelf::Reader("7".into()), Sort::Recent, "&amp;"), "&amp;t=7");
        assert_eq!(Notice::from_code("noreader"), Some(Notice::NoReader));
        // The band of the People screen's answer fits its line like the others.
        let (lead, rest, _) = Notice::NoReader.band().unwrap();
        assert!(lead.chars().count() + rest.chars().count() <= 64);
    }

    // ---- reader positions ----

    /// `reader`'s own place in a book: read to `percent` (`None`: the server
    /// has no number of theirs), `days_ago` (`None`: no last read).
    fn place(reader: &str, percent: Option<f64>, days_ago: Option<u64>) -> Place {
        Place {
            reader: reader.into(),
            progress: percent,
            last_read: days_ago.map(|days| NOW as u64 - days * 86_400 - 60),
        }
    }

    /// The book with reader positions in force, and these places in it.
    fn placed(mut book: BookView, places: Vec<Place>) -> BookView {
        book.places = Some(places);
        book
    }

    /// The same Kindle in the hands of the reader at `index`.
    fn as_reader(mut m: PageModel, index: usize) -> PageModel {
        m.people.as_mut().unwrap().active = index;
        m
    }

    /// Nicola's Wharf, which Serena has started too (he is at 35%, she at
    /// 12%), a book of Serena's nobody has opened and one of Nicola's only he
    /// reads. Nicola is reading.
    fn lent() -> PageModel {
        let wharf = placed(
            owned(reading("w", "Wharf", 35.0, 1), "1"),
            vec![place("1", Some(35.0), Some(1)), place("2", Some(12.0), Some(0))],
        );
        let lessico = placed(owned(book("l", "Lessico famigliare", None), "2"), vec![]);
        let stoner = placed(
            owned(reading("s", "Stoner", 61.0, 3), "1"),
            vec![place("1", Some(61.0), Some(3))],
        );
        with_people(model(vec![wharf, lessico, stoner]), two())
    }

    #[test]
    fn a_book_of_another_reader_they_have_started_is_on_a_readers_home_with_their_own_percent() {
        // Serena: Nicola's Wharf is her hero, at her 12%, under his name.
        let hers = render(&as_reader(lent(), 1));
        assert!(hers.contains("<span class='ht xl'>Wharf</span>"), "{hers}");
        assert!(hers.contains("<em class='ob'>Nicola</em></span><span class='hmeta'>"), "{hers}");
        assert!(hers.contains("<span class='hp'><b>12%</b> \u{b7} read today</span>"), "{hers}");
        assert!(hers.contains("<span class='pb'><span style='width:12%'></span></span>"));
        assert!(hers.contains("<span>2 books</span>"));
        assert!(hers.contains("Lessico famigliare") && !hers.contains("Stoner"));
        assert!(hers.contains(POSITIONS_CSS));
        assert!(!without_css(&hers).contains("35%"));

        // Nicola, on the same Kindle: his own 35%, and nobody's name on his book.
        let his = render(&lent());
        assert!(his.contains("<span class='ht xl'>Wharf</span>"), "{his}");
        assert!(his.contains("<span class='hp'><b>35%</b> \u{b7} read yesterday</span>"), "{his}");
        assert!(his.contains("Stoner") && !his.contains("Lessico famigliare"));
        assert!(!his.contains("class='ob'") && !without_css(&his).contains("12%"));

        // Without reader positions the book has one value and one shelf: its
        // owner's. Serena's Home is her own book, and no rule is added.
        let mut off = as_reader(lent(), 1);
        for book in &mut off.books {
            book.places = None;
        }
        let page = render(&off);
        assert!(page.contains("<span class='ht'>Lessico famigliare</span>"), "{page}");
        assert!(!page.contains("Wharf") && !page.contains("class='ob'"));
        assert!(page.contains(PEOPLE_CSS) && !page.contains(POSITIONS_CSS));
    }

    #[test]
    fn a_library_tab_holds_what_its_reader_has_started_and_shows_the_active_readers_own() {
        let tab = |active: usize, shelf: Shelf| {
            let mut m = lib(as_reader(lent(), active), 1);
            m.shelf = shelf;
            render(&m)
        };
        let nicolas_name = "<em class='ob'>Nicola</em>";
        // Serena's own tab: her book and the one of Nicola's she has started,
        // which says whose it is and how far she is.
        let page = tab(1, Shelf::Mine);
        assert_eq!(opened(&page), ["w", "l"]);
        assert!(page.contains("<span>Serena</span><u>2</u>"), "{page}");
        assert!(page.contains("<span>Nicola</span><u>2</u>"));
        assert!(page.contains("<span>All</span><u>3</u>"));
        assert_eq!(page.matches("class='ob'").count(), 1);
        assert!(page.contains(&format!("<u>Wharf</u></span>{nicolas_name}</span>")), "{page}");
        assert!(page.contains("<i style='width:12%'></i></span><b>12%</b>"), "{page}");
        assert!(!without_css(&page).contains("35%"));
        // Nicola's tab, still for Serena: his books, in her order and with
        // her numbers. The one she has not opened is new to her.
        let page = tab(1, Shelf::Reader("1".into()));
        assert_eq!(opened(&page), ["w", "s"]);
        assert_eq!(page.matches(nicolas_name).count(), 2);
        assert!(page.contains("<b>12%</b>") && page.contains("<span class='ss'><b>New</b></span>"));
        assert!(!without_css(&page).contains("35%") && !page.contains("61%"));
        // Every book, hers under her name.
        let page = tab(1, Shelf::All);
        assert_eq!(opened(&page), ["w", "l", "s"]);
        assert!(page.contains("<em class='ob'>Serena</em>") && page.contains("<b>12%</b>"));

        // Nicola looks at Serena's tab: the book of his she has started is on
        // it, with his own percent.
        let page = tab(0, Shelf::Reader("2".into()));
        assert_eq!(opened(&page), ["w", "l"]);
        assert!(page.contains("<span>Serena</span><u>2</u>"), "{page}");
        assert!(page.contains("<b>35%</b>") && !without_css(&page).contains("12%"));
        // His own tab carries nobody's name.
        let page = tab(0, Shelf::Mine);
        assert_eq!(opened(&page), ["w", "s"]);
        assert!(!page.contains("class='ob'"));
        assert!(page.contains("<b>35%</b>") && page.contains("<b>61%</b>"));
    }

    #[test]
    fn a_people_card_shows_its_own_readers_book_and_percent_and_counts_borrowed_books_only_alone() {
        let nicolas =
            "<span class='pr'><b>Wharf</b> \u{b7} 35%</span><span class='ps'>2 books</span>";
        // The book of Nicola's she is in says whose it is; her count is of
        // her own.
        let serenas = "<span class='pr'><b>Wharf</b> \u{b7} 12% \u{b7} Nicola&#39;s book</span>\
                       <span class='ps'>1 book</span>";
        // Whoever holds the Kindle, each card is its reader's.
        for active in 0..2 {
            let mut m = as_reader(lent(), active);
            m.view = View::Who;
            let page = render(&m);
            assert!(page.contains(nicolas), "{active} {page}");
            assert!(page.contains(serenas), "{active} {page}");
        }
        // The order is the card's reader's too: Serena has read her own book
        // since, Nicola has not opened it.
        let mut m = lent();
        m.view = View::Who;
        m.books[1].places = Some(vec![place("2", Some(80.0), Some(0))]);
        m.books[0].places.as_mut().unwrap()[1] = place("2", Some(12.0), Some(2));
        let page = render(&m);
        assert!(page.contains(nicolas), "{page}");
        assert!(page.contains(
            "<span class='pr'><b>Lessico famigliare</b> \u{b7} 80%</span><span class='ps'>1 book</span>"
        ), "{page}");
        // A reader whose only books here are somebody else's: those are counted.
        m.books[1].owner = Some("1".into());
        let page = render(&m);
        assert!(page.contains(
            "<span class='pr'><b>Lessico famigliare</b> \u{b7} 80% \u{b7} Nicola&#39;s book</span>\
             <span class='ps'>2 borrowed books</span>"
        ), "{page}");
    }

    #[test]
    fn two_readers_in_the_same_book_never_see_each_others_percent_on_any_page() {
        // A shared book and one of Nicola's, both read by both.
        let shared = placed(
            reading("m", "Middlemarch", 35.0, 1),
            vec![place("1", Some(35.0), Some(1)), place("2", Some(12.0), Some(0))],
        );
        let his = placed(
            owned(reading("s", "Stoner", 61.0, 2), "1"),
            vec![place("1", Some(61.0), Some(2)), place("2", Some(78.0), Some(3))],
        );
        let base = with_people(model(vec![shared, his]), two());
        let numbers = [["35%", "61%"], ["12%", "78%"]];
        for active in 0..2 {
            let other = 1 - active;
            let mut pages = vec![render(&as_reader(base.clone(), active))];
            for shelf in [Shelf::Mine, Shelf::Reader((other + 1).to_string()), Shelf::All] {
                for sort in Sort::ALL {
                    let mut m = lib(as_reader(base.clone(), active), 1);
                    m.shelf = shelf.clone();
                    m.sort = sort;
                    pages.push(render(&m));
                }
            }
            assert_eq!(pages.len(), 10);
            for page in &pages {
                let page = without_css(page);
                for own in numbers[active] {
                    assert!(page.contains(own), "{active} {own} {page}");
                }
                for theirs in numbers[other] {
                    assert!(!page.contains(theirs), "{active} {theirs} {page}");
                }
            }
        }
        // People names both readers, each with their own number.
        let mut who = base;
        who.view = View::Who;
        let page = render(&who);
        let cards: Vec<&str> = page.split("<span class='pcr'>").skip(1).collect();
        assert_eq!(cards.len(), 2);
        assert!(cards[0].contains("<b>Middlemarch</b> \u{b7} 35% \u{b7} shared"), "{page}");
        assert!(cards[1].contains("<b>Middlemarch</b> \u{b7} 12% \u{b7} shared"), "{page}");
        assert!(!cards[0].contains("12%") && !cards[1].contains("35%"));
    }

    #[test]
    fn where_a_book_stands_and_the_order_of_a_shelf_are_the_readers_own() {
        // Three shared books somebody holds. Nicola has finished Alpha, reads
        // Beta and has not opened Gamma; Serena reads Alpha and Gamma, and
        // Beta is new to her.
        let alpha = placed(
            book("a", "Alpha", None),
            vec![place("1", Some(100.0), Some(9)), place("2", Some(5.0), Some(0))],
        );
        let beta = placed(book("b", "Beta", None), vec![place("1", Some(40.0), Some(1))]);
        let gamma = placed(book("c", "Gamma", None), vec![place("2", None, Some(4))]);
        let base = with_people(model(vec![alpha, beta, gamma]), two());
        let all = |active: usize, sort: Sort| {
            let mut m = lib(as_reader(base.clone(), active), 1);
            m.shelf = Shelf::All;
            m.sort = sort;
            render(&m)
        };
        let count = |page: &str, status: &str| {
            page.matches(&format!("<span class='ss'>{status}</span>")).count()
        };
        // Nicola: reading, new, finished.
        let his = all(0, Sort::Recent);
        assert_eq!(opened(&his), ["b", "c", "a"]);
        assert_eq!((count(&his, "Finished"), count(&his, "<b>New</b>")), (1, 1), "{his}");
        assert!(his.contains("<b>40%</b>") && !his.contains("<b>5%</b>"));
        // Serena: read today, read four days ago, new.
        let hers = all(1, Sort::Recent);
        assert_eq!(opened(&hers), ["a", "c", "b"]);
        assert_eq!((count(&hers, "Finished"), count(&hers, "<b>New</b>")), (0, 1), "{hers}");
        assert_eq!(count(&hers, "Read 4 days ago"), 1, "{hers}");
        assert!(hers.contains("<b>5%</b>") && !hers.contains("<b>40%</b>"));
        // By title the order is nobody's.
        assert_eq!(opened(&all(0, Sort::Title)), ["a", "b", "c"]);
        assert_eq!(opened(&all(1, Sort::Title)), ["a", "b", "c"]);
        // Home follows: each reader's hero is the book they read last.
        let his = render(&as_reader(base.clone(), 0));
        assert!(his.contains("<span class='ht xl'>Beta</span>"), "{his}");
        assert!(his.contains("<span class='rp w'>finished</span>") && his.contains("<span class='rp w'>new</span>"));
        let hers = render(&as_reader(base.clone(), 1));
        assert!(hers.contains("<span class='ht xl'>Alpha</span>"), "{hers}");
        assert!(hers.contains("<span class='rp w'>reading</span>"), "{hers}");
        assert!(!hers.contains("<span class='rp w'>finished</span>"));
    }

    #[test]
    fn a_reader_with_no_own_shared_or_started_book_gets_the_empty_page_until_they_start_one() {
        let mut m = lent();
        m.people = Some(People {
            readers: vec![reader("1", "Nicola"), reader("2", "Serena"), reader("3", "Marta")],
            active: 2,
        });
        let page = render(&m);
        assert!(page.contains("<h1>No books for Marta yet</h1>"), "{page}");
        assert!(page.contains("The other readers have 3 books on it."));
        assert!(!page.contains("class='hero") && !page.contains("Wharf"));
        let tab = render(&lib(m.clone(), 1));
        assert!(tab.contains("<span>Marta</span><u>0</u>"), "{tab}");
        assert!(tab.contains("No books for Marta on this Kindle yet."));
        let mut who = m.clone();
        who.view = View::Who;
        assert!(render(&who).contains(
            "<span class='pn'><b>Marta</b><i>Current reader</i></span>\
             <span class='pr'>Nothing started yet</span><span class='ps'>No books here yet</span>"
        ));

        // She opens Wharf from the tab of all: her bookmark is on this Kindle
        // and the server has no number of hers yet. It is her one book.
        m.books[0].places.as_mut().unwrap().push(place("3", None, Some(0)));
        let page = render(&m);
        assert!(page.contains("<form class='hero solo'"), "{page}");
        assert!(page.contains("<em class='ob'>Nicola</em></span><span class='hmeta'>"), "{page}");
        assert!(page.contains("<span class='hp'>read today</span>"), "{page}");
        let body = without_css(&page);
        assert!(!body.contains("35%") && !body.contains("12%"));
    }

    #[test]
    fn the_owners_name_is_on_the_cover_of_a_started_book_in_the_rows_and_on_the_shelf() {
        let lent = placed(
            owned(book("n", "Lent", None), "1"),
            vec![place("1", Some(70.0), Some(5)), place("2", Some(10.0), Some(2))],
        );
        let own = placed(owned(book("h", "Hers", None), "2"), vec![place("2", Some(50.0), Some(0))]);
        let more = |count: usize| -> Vec<BookView> {
            unread(count).into_iter().map(|b| placed(owned(b, "2"), vec![])).collect()
        };
        let serena = |books: Vec<BookView>| as_reader(with_people(model(books), two()), 1);
        let label = "<em class='ob'>Nicola</em>";
        // Up to four books: rows.
        let mut books = vec![lent.clone(), own.clone()];
        books.extend(more(2));
        let page = render(&serena(books));
        assert!(page.contains("<div class='rows'>"), "{page}");
        assert!(page.contains(&format!(
            "</span>{label}</span><span class='rm'><span class='rt'>Lent</span>"
        )), "{page}");
        assert_eq!(page.matches("class='ob'").count(), 1);
        // More: the shelf.
        let mut books = vec![lent, own];
        books.extend(more(6));
        let page = render(&serena(books));
        assert!(page.contains("<div class='shelf"), "{page}");
        assert!(page.contains(&format!("<u>Lent</u></span>{label}</span><span class='st'>")), "{page}");
        assert_eq!(page.matches("class='ob'").count(), 1);
    }

    #[test]
    fn the_people_stylesheet_keeps_the_rules_of_the_others() {
        for sheet in [PEOPLE_CSS, POSITIONS_CSS, CODE_CSS, RESUME_CSS, FULL_CSS, SITE_CSS] {
            assert!(!sheet.contains('"'));
            for forbidden in ["url(", "@import", "@font-face", "animation", "transition", "opacity", "rgb", "gray", "grey"] {
                assert!(!sheet.contains(forbidden), "{forbidden}");
            }
            for rule in sheet.split(['{', '}']) {
                for decl in rule.split(';') {
                    let decl = decl.trim();
                    if let Some(value) = decl.strip_prefix("font:") {
                        let family = value.split_whitespace().last().unwrap();
                        assert!(family == "sans-serif" || family == "serif", "{decl}");
                    }
                    assert!(!decl.starts_with("font-family"), "{decl}");
                }
            }
            let mut rest = sheet;
            while let Some(at) = rest.find('#') {
                let hex: String = rest[at + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
                assert!(["000", "fff", "555", "888"].contains(&hex.as_str()), "colour #{hex}");
                rest = &rest[at + 1..];
            }
        }
        // Every target is at least 44 px high: the chip, a tab, an order, a
        // card and the details caption.
        for rule in [
            ".chip{flex:0 0 auto;display:flex;align-items:center;height:44px;",
            ".lt{flex:0 0 44px;",
            ".ls a{padding:0 10px;font:15px/44px sans-serif;",
            ".dt{display:block;position:relative;height:44px}",
            ".n5 .pcr,.n6 .pcr{height:83px}",
        ] {
            assert!(PEOPLE_CSS.contains(rule), "{rule}");
        }
        // The Library with People on: three rows of 176 px and two gaps of
        // 6 px under two 44 px lines are 628 px, inside the 632 px a page
        // with a band has.
        assert!(PEOPLE_CSS.contains(".pp .shelf{flex-basis:176px;height:176px;margin-bottom:6px}"));
        assert!(PEOPLE_CSS.contains(".ls{flex:0 0 44px;"));
    }

    // The pages of the reader profiles without their stylesheet, character
    // for character, like the catalog's. `$CATALOG_PAGES_DIR/snapshots/`
    // receives what was drawn, so a conscious change is checked in from the
    // CI artifact.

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
        let file = format!("home_page.{name}.snapshot.html");
        if let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") {
            let dir = std::path::PathBuf::from(dir).join("snapshots");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(&file), &page).unwrap();
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join(&file);
        let expected = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(page, expected, "{name} changed; compare it with {}", path.display());
    }

    /// Nicola (three books, one of them known to the catalog), Serena (one)
    /// and a shared book; one more on its way to Serena.
    fn people_model() -> PageModel {
        let mut nicola = reader("1", "Nicola");
        nicola.streak_days = Some(3);
        nicola.week_minutes = Some(95);
        nicola.finished_year = Some(4);
        nicola.quote = Some(Quote {
            text: "He had come to that moment in his age when there occurred to him a question of overwhelming simplicity.".into(),
            title: "Stoner".into(),
        });
        let mut stoner = owned(reading("e7b5786676cad3a14fd9", "Stoner", 34.0, 1), "1");
        stoner.author = Some("John Williams".into());
        stoner.cover = Some(SHA.into());
        let mut rosa = owned(reading("b2", "Il nome della rosa", 61.0, 4), "1");
        rosa.author = Some("Umberto Eco".into());
        let mut lessico = owned(book("b3", "Lessico famigliare", None), "2");
        lessico.author = Some("Natalia Ginzburg".into());
        let mut wharf = reading("b4", "Wharf", 2.0, 0);
        wharf.author = Some("Serafina Saltmarshes".into());
        let mut m = with_people(
            model(vec![stoner, rosa, lessico, wharf]),
            People {
                readers: vec![nicola, reader("2", "Serena")],
                active: 0,
            },
        );
        m.pending = vec![pending_for("Kokoro", "2")];
        m.catalog = true;
        m
    }

    // One test a page, so that a run which changes several of them still
    // leaves every one of them in the artifact.

    #[test]
    fn a_readers_home_matches_the_checked_in_snapshot() {
        snapshot("people_home", &render(&people_model()));
    }

    #[test]
    fn the_people_screen_matches_the_checked_in_snapshot() {
        let mut m = people_model();
        m.view = View::Who;
        snapshot("people", &render(&m));
    }

    /// The Kindle of `people_model` with reader positions in force and four
    /// readers. Nicola and Serena are both in his Il nome della rosa (61%
    /// and 18%), Elmer has started Nicola's Stoner (9%, Nicola is at 34%),
    /// Serena reads her own Lessico famigliare, nobody holds the shared
    /// Wharf, and Egon has opened nothing.
    fn positions_model() -> PageModel {
        let mut m = people_model();
        let people = m.people.as_mut().unwrap();
        people.readers.push(reader("3", "Elmer"));
        people.readers.push(reader("4", "Egon"));
        let places = [
            vec![place("1", Some(34.0), Some(1)), place("3", Some(9.0), Some(0))],
            vec![place("1", Some(61.0), Some(4)), place("2", Some(18.0), Some(2))],
            vec![place("2", Some(48.0), Some(0))],
            ["1", "2", "3", "4"].map(|id| place(id, Some(2.0), Some(3))).to_vec(),
        ];
        for (book, places) in m.books.iter_mut().zip(places) {
            book.places = Some(places);
        }
        m
    }

    #[test]
    fn a_readers_home_with_a_started_book_matches_the_checked_in_snapshot() {
        snapshot("positions_home", &render(&as_reader(positions_model(), 1)));
    }

    #[test]
    fn a_readers_tab_with_a_started_book_matches_the_checked_in_snapshot() {
        let mut m = as_reader(positions_model(), 1);
        m.view = View::Library;
        snapshot("positions_library", &render(&m));
    }

    #[test]
    fn people_with_two_readers_in_one_book_matches_the_checked_in_snapshot() {
        let mut m = positions_model();
        m.view = View::Who;
        snapshot("positions_people", &render(&m));
    }

    #[test]
    fn the_library_by_reader_matches_the_checked_in_snapshot() {
        let mut m = people_model();
        m.view = View::Library;
        m.shelf = Shelf::All;
        m.sort = Sort::Title;
        snapshot("people_library", &render(&m));
    }

    // ---- children ----

    /// Reader `id` as a child.
    fn child(id: &str, name: &str) -> Reader {
        Reader {
            child: true,
            ..reader(id, name)
        }
    }

    /// The Kindle in the hands of the child Egon, as home.rs hands it over:
    /// his own book, one of Nicola's that suits him, one more of Nicola's on
    /// its way, and a code in front of Nicola's profile.
    fn child_model() -> PageModel {
        let suited = |mut book: BookView, author: &str| {
            book.author = Some(author.into());
            book.children = vec!["5".into()];
            book
        };
        let mut pinocchio = suited(
            owned(reading("e7b5786676cad3a14fd9", "Pinocchio", 34.0, 0), "5"),
            "Carlo Collodi",
        );
        pinocchio.cover = Some(SHA.into());
        let barone = suited(
            owned(reading("b2", "Il barone rampante", 12.0, 4), "1"),
            "Italo Calvino",
        );
        let mut egon = child("5", "Egon");
        egon.week_minutes = Some(45);
        let mut m = with_people(
            model(vec![pinocchio, barone]),
            People {
                readers: vec![reader("1", "Nicola"), egon, child("6", "Elmer")],
                active: 1,
            },
        );
        m.pending = vec![Pending {
            children: vec!["5".into()],
            ..pending_for("Favole al telefono", "1")
        }];
        m.leave = Leave::Locked;
        m.catalog = true;
        m
    }

    /// The same Kindle asking for the code, two digits typed.
    fn keypad_model() -> PageModel {
        let mut m = child_model();
        m.view = View::Code;
        m.leave = Leave::Asking {
            name: "Nicola".into(),
            typed: 2,
        };
        m
    }

    #[test]
    fn a_childs_shelf_is_what_suits_them_and_not_what_is_shared_or_started() {
        let egon = child("5", "Egon");
        let suited = |mut book: BookView| {
            book.children = vec!["5".into()];
            book
        };
        // Shared, his own by its owner, and started by him: none of it is on
        // his shelf while the book does not name him.
        for hidden in [
            book("a", "Shared", None),
            owned(book("b", "His", None), "5"),
            placed(owned(book("c", "Started", None), "1"), vec![place("5", Some(9.0), Some(0))]),
        ] {
            assert!(!on_shelf(&hidden, Some(&egon)), "{}", hidden.title);
            assert!(on_shelf(&suited(hidden), Some(&egon)));
        }
        // A grown-up's shelf does not care whom a book suits.
        let nicola = reader("1", "Nicola");
        assert!(on_shelf(&suited(owned(book("d", "Mine", None), "1")), Some(&nicola)));
        assert!(!on_shelf(&suited(owned(book("e", "Hers", None), "2")), Some(&nicola)));
        // Of all, every book.
        assert!(on_shelf(&book("f", "Any", None), None));
    }

    #[test]
    fn the_keypad_says_how_many_digits_were_typed_and_posts_each_key() {
        let mut m = keypad_model();
        for typed in 0..LEAVE_DIGITS {
            m.leave = Leave::Asking { name: "Nicola".into(), typed };
            let page = render(&m);
            assert_eq!(page.matches("<i class='on'></i>").count(), typed);
            assert_eq!(page.matches("<i></i>").count(), LEAVE_DIGITS - typed);
        }
        let page = render(&m);
        assert!(page.contains(CODE_CSS));
        let keys = page.split("<form class='kp'").nth(1).unwrap().split("</form>").next().unwrap();
        assert!(keys.starts_with(&format!(" method='post' action='/{TOKEN}/code'>")));
        for digit in 0..=9 {
            assert_eq!(
                keys.matches(&format!("name='d' value='{digit}'>{digit}</button>")).count(),
                1,
                "{digit}"
            );
        }
        assert!(keys.contains("name='x' value='1'>Clear</button>"));
        // Cancel is the child's own Home, and so is the bar's.
        assert!(page.contains(&format!("<a class='cx' href='/{TOKEN}/home'>\u{2039} Cancel</a>")));
        assert!(bar_of(&m).contains(&format!("<a class='c tab' href='/{TOKEN}/home'>Home</a>")));

        // A wrong code says so there, and its OK leads to the keypad again.
        m.notice = Some(Notice::WrongCode);
        assert!(render(&m).contains(&format!(
            "<a class='band' href='/{TOKEN}/home?v=code'><span><b>That was not the code.</b></span><i>OK</i></a>"
        )));
        // While nobody asks for one there is no keypad and no such answer.
        let mut home = child_model();
        let expected = render(&home);
        home.view = View::Code;
        home.notice = Some(Notice::WrongCode);
        assert_eq!(render(&home), expected);
        assert!(!expected.contains(CODE_CSS));
    }

    #[test]
    fn the_keypad_fits_both_windows_with_a_band_and_its_keys_are_wide_enough_for_a_small_finger() {
        let code = |selector: &str, property: &str| px(CODE_CSS, selector, property);
        let (width, height) = (code(".kp button", "width"), code(".kp button", "height"));
        assert!(width >= 120 && height >= 88);
        assert_eq!(3 * width, code(".kp", "width"));
        assert_eq!(4 * height, code(".kp", "height"));
        // The title, the sentence, the dots, the keys and the bar.
        let page = px(CSS, ".pt", "height")
            + code(".cp", "height")
            + code(".cd", "height")
            + code(".kp", "height")
            + px(CSS, ".bar", "height");
        let band = px(CSS, ".band", "flex") + 8;
        assert!(band + page <= 740, "{page}");
        assert!(px(FULL_CSS, ".fh", "height") + band + page <= 848, "{page}");
        assert!(code(".cx", "height") >= 44);
    }

    #[test]
    fn a_childs_home_matches_the_checked_in_snapshot() {
        snapshot("child_home", &render(&child_model()));
    }

    #[test]
    fn a_full_childs_home_matches_the_checked_in_snapshot() {
        snapshot("full_child_home", &render(&framed(child_model(), Frame::Full)));
    }

    #[test]
    fn whos_reading_as_a_child_sees_it_matches_the_checked_in_snapshot() {
        let mut m = child_model();
        m.view = View::Who;
        snapshot("child_people", &render(&m));
    }

    #[test]
    fn a_full_whos_reading_as_a_child_sees_it_matches_the_checked_in_snapshot() {
        let mut m = child_model();
        m.view = View::Who;
        snapshot("full_child_people", &render(&framed(m, Frame::Full)));
    }

    #[test]
    fn the_keypad_matches_the_checked_in_snapshot() {
        snapshot("child_code", &render(&keypad_model()));
    }

    #[test]
    fn a_full_keypad_matches_the_checked_in_snapshot() {
        snapshot("full_child_code", &render(&framed(keypad_model(), Frame::Full)));
    }

    // ---- full screen ----

    fn framed(mut m: PageModel, frame: Frame) -> PageModel {
        m.frame = frame;
        m
    }

    /// Every view of a Kindle with nine books, two owner links and one title
    /// on its way, without reader profiles and with them.
    fn every_view() -> Vec<PageModel> {
        let mut out = Vec::new();
        for people in [None, Some(two())] {
            for view in [View::Home, View::Library, View::Who, View::More] {
                let mut m = model(unread(9));
                m.people = people.clone();
                m.view = view;
                m.pending = vec!["Soon".into()];
                m.links = vec![
                    link("KB", "https://kb.example.org/a?b=1"),
                    HomeLink::plain(2, "Second", "https://two.example.org/"),
                ];
                out.push(m);
            }
        }
        out
    }

    /// The pixels `sheet` gives `property` for exactly `selector` (the last
    /// number of the value).
    fn px(sheet: &str, selector: &str, property: &str) -> i32 {
        sheet
            .split('}')
            .filter_map(|rule| rule.split_once('{'))
            .filter(|(selectors, _)| selectors.split(',').any(|one| one.trim() == selector))
            .flat_map(|(_, body)| body.split(';'))
            .filter_map(|decl| decl.split_once(':'))
            .filter(|(name, _)| name.trim() == property)
            .find_map(|(_, value)| {
                let last = value.split_whitespace().next_back()?;
                last.trim_end_matches("px").parse::<i32>().ok()
            })
            .unwrap_or_else(|| panic!("{selector} has no {property}"))
    }

    #[test]
    fn a_page_in_the_stock_window_carries_nothing_of_the_full_screen() {
        for m in every_view() {
            let page = render(&m);
            assert!(!page.contains(FULL_CSS), "{:?}", m.view);
            for markup in [
                "class='fh'",
                "class='ov'",
                "class='tip'",
                "/bar'",
                "/close'",
                "/out?",
                "/site/",
            ] {
                assert!(!page.contains(markup), "{:?}: {markup}", m.view);
            }
            assert_eq!(full_header(&m, "<input>"), "");
            assert_eq!(veil(&m, "/x"), "");
        }
        assert_eq!(frame_class(Frame::Stock), "");
    }

    #[test]
    fn a_full_page_starts_with_the_header_and_names_the_reader_only_there() {
        for m in every_view() {
            let m = framed(m, Frame::Full);
            let page = render(&m);
            assert!(page.contains(FULL_CSS));
            let body = page.split("<body class='").nth(1).unwrap();
            let (class, body) = body.split_once("'>\n").unwrap();
            assert!(class.ends_with(" full"), "{class}");
            assert!(body.starts_with("<div class='fh'>\n"), "{body}");
            let header = body.split("</div>").next().unwrap();
            let chip = format!(
                "<a class='chip' href='/{TOKEN}/home?v=who'><b>N</b><span>Nicola</span></a>"
            );
            let chips = usize::from(m.people.is_some());
            assert_eq!(header.matches(&chip).count(), chips, "{:?}", m.view);
            assert_eq!(page.matches("class='chip").count(), chips, "{:?}", m.view);
            assert!(!page.contains("class='ov'"));
            assert!(!page.contains("<script") && !page.contains('"'));
        }
        // The first-run page and the one of a busy storage have it too.
        let empty = framed(with_people(model(vec![]), two()), Frame::Full);
        let mut busy = empty.clone();
        busy.storage_ok = false;
        for m in [empty, busy] {
            let page = render(&m);
            assert!(page.contains("<form class='fc'"), "{page}");
            assert_eq!(page.matches("class='chip").count(), 1);
        }
    }

    #[test]
    fn a_band_lies_under_the_header_of_a_full_page() {
        let mut m = framed(model(unread(9)), Frame::Full);
        m.notice = Some(Notice::Busy);
        let page = render(&m);
        assert!(page.contains("<body class='home b full'>\n<div class='fh'>"), "{page}");
        assert!(page.contains("</form>\n</div>\n<a class='band'"), "{page}");
    }

    #[test]
    fn the_handle_and_close_are_forms_that_name_the_page_they_are_on() {
        for m in every_view() {
            let m = framed(m, Frame::Full);
            let page = render(&m);
            for form in page.split("<form ").skip(1) {
                let head = form.split('>').next().unwrap();
                assert!(
                    head.contains(&format!("method='post' action='/{TOKEN}/")),
                    "{head}"
                );
            }
            // The handle returns to the very page Sync now returns to.
            let fields = |class: &str| {
                let form = page.split(&format!("<form class='{class}'")).nth(1).unwrap();
                form.split_once('>').unwrap().1.split("<button").next().unwrap().to_string()
            };
            assert_eq!(fields("fg"), fields("sy"), "{:?}", m.view);
            assert!(fields("fg").contains("name='v'") && fields("fg").contains("name='p'"));
            // Close needs to know nothing but the token.
            assert_eq!(fields("fc"), "");
            assert!(page.contains(&format!("action='/{TOKEN}/bar'>")));
            assert!(page.contains(&format!("action='/{TOKEN}/close'>")));
        }
        // A tab of the Library, its order and its page travel too.
        let mut m = lib(with_people(model(unread(20)), two()), 2);
        m.shelf = Shelf::Reader("2".into());
        m.sort = Sort::Title;
        assert!(render(&framed(m, Frame::Full)).contains(&format!(
            "action='/{TOKEN}/bar'><input type='hidden' name='v' value='lib'>\
             <input type='hidden' name='p' value='2'><input type='hidden' name='t' value='2'>\
             <input type='hidden' name='s' value='title'><button"
        )));
    }

    #[test]
    fn under_the_status_bar_lies_the_same_page_with_one_link_over_it() {
        for m in every_view() {
            let full = render(&framed(m.clone(), Frame::Full));
            let page = render(&framed(m.clone(), Frame::Bar));
            assert_eq!(page.matches("class='ov'").count(), 1, "{:?}", m.view);
            let link = page.split("<a class='ov'").nth(1).unwrap().split("</a>\n").next().unwrap();
            let without = page
                .replace(&format!("<a class='ov'{link}</a>\n"), "")
                .replace(" full over'>", " full'>");
            assert_eq!(without, full, "{:?}", m.view);
        }
        // It leads to the same page: tab, order and page number, and neither
        // the bar nor the answer to a button.
        let mut m = lib(with_people(model(unread(20)), two()), 2);
        m.shelf = Shelf::All;
        m.sort = Sort::Title;
        m.notice = Some(Notice::Busy);
        let page = render(&framed(m, Frame::Bar));
        assert!(page.contains(&format!(
            "<a class='ov' href='/{TOKEN}/home?v=lib&amp;t=all&amp;s=title&amp;p=2' "
        )), "{page}");
    }

    #[test]
    fn a_full_page_reaches_the_owners_links_through_the_daemon_only() {
        for frame in [Frame::Full, Frame::Bar] {
            for m in every_view() {
                let page = render(&framed(m, frame));
                assert!(!page.contains("href='http"), "{page}");
            }
        }
        // A link is called by its number in the config, which may have gaps.
        let numbers = [2, 3, 6];
        let mut m = more(model(vec![]));
        m.links = numbers
            .iter()
            .map(|n| HomeLink::plain(*n, &format!("L{n}"), &format!("https://h{n}.example.org/secret")))
            .collect();
        let page = render(&framed(m.clone(), Frame::Full));
        for n in numbers {
            assert!(page.contains(&format!(
                "<a class='lk' href='/{TOKEN}/out?l={n}' rel='noreferrer noopener'>L{n}<span>h{n}.example.org</span></a>"
            )), "{page}");
        }
        assert!(!page.contains("secret"));
        // The cell on Home's bar is the first of them.
        m.view = View::Home;
        assert!(bar_of(&framed(m, Frame::Full)).contains(&format!(
            "<a class='c ow' href='/{TOKEN}/out?l=2' rel='noreferrer noopener'>L2</a>"
        )));
    }

    // ---- a site of the owner in full screen ----

    /// `HOME_LINK_3`, shown inside a page of ours.
    fn site(label: &str) -> HomeLink {
        HomeLink {
            frame: Some("https://kb.example".into()),
            ..HomeLink::plain(3, label, "https://kb.example/r/secret?a=1&b=2")
        }
    }

    #[test]
    fn a_site_is_opened_inside_folio_from_a_full_page_only() {
        for view in [View::More, View::Home] {
            let mut m = model(unread(9));
            m.view = view;
            m.links = vec![
                site("Knowledge base"),
                HomeLink::plain(4, "Plain", "https://two.example/"),
            ];
            for frame in [Frame::Full, Frame::Bar] {
                let page = render(&framed(m.clone(), frame));
                assert!(page.contains(&format!("href='/{TOKEN}/site/3'")), "{page}");
                assert!(!page.contains("out?l=3") && !page.contains("secret"));
                assert_eq!(page.contains("out?l=4"), view == View::More);
                assert!(!page.contains("/site/4'"));
            }
            // In the stock window it is the ordinary link it always was.
            let page = render(&m);
            assert!(page.contains("href='https://kb.example/r/secret?a=1&amp;b=2'"));
            assert!(!page.contains("/site/"));
        }
    }

    /// The page around a site while there is a network.
    fn site_page(token: &str, link: &HomeLink) -> String {
        super::site_page(token, link, &SiteView::of(link))
    }

    #[test]
    fn the_way_out_of_a_site_is_there_whatever_its_name() {
        // The very Close of Folio's own pages.
        let own = full_header(&framed(model(vec![]), Frame::Full), "");
        let close = own.split("<form class='fc'").nth(1).unwrap();
        for letters in 1..=24 {
            let label = "W".repeat(letters);
            let page = site_page(TOKEN, &site(&label));
            let (before, _) = page.split_once("<iframe").unwrap();
            let header = before.split("<div class='fh'>\n").nth(1).unwrap();
            assert!(header.starts_with(&format!(
                "<a class='fb' href='/{TOKEN}/home'>\u{2039} Folio</a>\n"
            )));
            // The name asks for the site again.
            assert!(header.contains(&format!("<a class='fn' href='/{TOKEN}/site/3'>{label}</a>")));
            // The handle says which site it is on, and nothing else.
            assert!(header.contains(&format!(
                "action='/{TOKEN}/bar'><input type='hidden' name='l' value='3'><button type='submit'"
            )));
            assert!(header.contains(close), "{header}");
        }
        // The longest name ends before the handle begins, the shortest is
        // still wide enough for a finger.
        let handle = 636 / 2 - px(FULL_CSS, ".fg", "width") / 2;
        assert!(px(SITE_CSS, ".fb", "flex") + px(SITE_CSS, ".fn", "max-width") <= handle);
        assert!(px(SITE_CSS, ".fb", "flex") >= 60 && px(SITE_CSS, ".fn", "min-width") >= 60);
        assert!(px(SITE_CSS, ".fb", "height") >= 44);
    }

    #[test]
    fn a_site_is_framed_without_scripts_or_a_referrer_and_leaves_our_page_nothing_to_scroll() {
        let page = site_page(TOKEN, &site("Knowledge base"));
        assert!(page.contains(
            "<iframe src='https://kb.example/r/secret?a=1&amp;b=2' sandbox='allow-forms allow-same-origin' \
             referrerpolicy='no-referrer' title='Knowledge base'></iframe>"
        ), "{page}");
        assert_eq!(page.matches("<iframe").count(), 1);
        // The site's address is in the frame and nowhere else.
        assert_eq!(page.matches("kb.example").count(), 1);
        assert!(!page.contains("http-equiv") && !page.contains("<script"));
        // The header and the frame are the window, however tall it is.
        assert!(SITE_CSS.contains(&format!(
            "top:{0}px;left:0;width:100%;height:calc(100% - {0}px);border:0",
            px(FULL_CSS, ".fh", "height")
        )));
        assert_eq!(px(SITE_CSS, "body.site", "min-height"), 0);
    }

    #[test]
    fn markup_in_a_sites_name_or_address_stays_text() {
        let mut evil = site("'\"><script>x</script>");
        evil.url = "https://kb.example/?q='><script>".into();
        let page = site_page(TOKEN, &evil);
        assert!(!page.contains("<script") && !page.contains('"'), "{page}");
        assert_eq!(
            page.matches("&#39;&quot;&gt;&lt;script&gt;x&lt;/script&gt;")
                .count(),
            2
        );
        assert!(page.contains("src='https://kb.example/?q=&#39;&gt;&lt;script&gt;'"));
        // A token that is none is never written into a link.
        assert!(!site_page("<bad>", &site("KB")).contains("bad>"));
    }

    #[test]
    fn a_site_page_matches_the_checked_in_snapshot() {
        snapshot("site", &site_page(TOKEN, &site("Knowledge base")));
    }

    #[test]
    fn more_in_full_explains_the_handle_and_lists_two_titles_under_a_band_too() {
        let mut m = more(with_people(model(unread(3)), two()));
        m.links = (0..6)
            .map(|i| link(&format!("L{i}"), "https://kb.example.org/"))
            .collect();
        m.pending = vec!["Aa".into(), "Bb".into(), "Cc".into()];
        m.lan_address = Some(ADDRESS);
        m.notice = Some(Notice::Busy);
        let page = render(&framed(m, Frame::Full));
        assert!(page.contains("<span>Address</span>192.168.1.37</p>"), "{page}");
        assert!(page.contains(
            "<p class='tip'>Tap the mark at the top for the clock, the battery and the Kindle&#39;s settings.</p>"
        ), "{page}");
        assert!(page.contains("<span class='li'>Bb</span>") && page.contains("and 1 more"));
        // The chip left the title line, so the version is back in it.
        assert!(page.contains("<h1>Folio</h1><span>kindled 0.4.1+abc1234</span></div>"));
        assert_eq!(page.matches("0.4.1+abc1234").count(), 1);
    }

    #[test]
    fn a_folio_that_could_not_be_left_says_so_and_leads_back_to_home() {
        let mut m = model(unread(9));
        m.notice = Notice::from_code("noclose");
        let page = render(&m);
        assert!(page.contains(&format!(
            "<a class='band' href='/{TOKEN}/home'><span><b>Could not leave Folio.</b> \
             Use the \u{2715} of the browser.</span><i>OK</i></a>"
        )), "{page}");
        assert!(!page.contains("class='fh'"), "the browser has its own bars");
    }

    #[test]
    fn every_full_page_fits_the_738_px_under_the_header_and_690_with_a_band() {
        let full = |selector: &str, property: &str| px(FULL_CSS, selector, property);
        let home = |selector: &str, property: &str| px(CSS, selector, property);
        let people = |selector: &str, property: &str| px(PEOPLE_CSS, selector, property);
        let room = 848 - full(".fh", "height") - home(".bar", "height");
        // The band and the 8 px under it.
        let banded = room - home(".band", "flex") - 8;
        assert_eq!((room, banded), (738, 690));

        // Home. A band takes the place of the 26 px label.
        let label = home(".lab", "height");
        let hero = full(".full .hero", "height");
        let row = home(".rw", "height");
        let shelf = home(".shelf", "height");
        // The frames of the empty shelf, the title, three lines, two buttons.
        let empty = 140 + 36 + 38 + 12 + 72 + 28 + 56 + 14 + 56;
        // Cover, the owner's name, two lines of title, author, percent, bar,
        // button.
        let solo = full(".full .hcv img", "height") + 34 + 18 + 77 + 27 + 34 + 14 + 70;
        // Library: three rows; the second and the third have a gap above.
        let covers = 3 * full(".lib.full .shelf", "height") + 2 * 8;
        let tabbed = people(".lt", "height")
            + people(".ls", "height")
            + 3 * full(".pp.full .shelf", "height")
            + 2 * 6;
        // More: title, six links, two titles on the way, four facts, the
        // line about the handle; every section has 16 px under it.
        let on_more = 44
            + (24 + 6 * home(".lk", "height") + 16)
            + (24 + 2 * home(".li", "height") + 16)
            + (24 + 4 + 4 * home(".kv", "height") + 16)
            + full(".tip", "height");
        let mut pages = vec![
            ("no books".to_string(), empty, empty),
            ("1 book".to_string(), solo, solo),
            ("2 books".to_string(), hero + label + 2 + row, hero + 2 + row),
            ("4 books".to_string(), hero + label + 2 + 3 * row, hero + 2 + 3 * row),
            ("5 books and more".to_string(), hero + label + shelf, hero + shelf),
            ("Library".to_string(), label + covers, covers),
            ("Library by reader".to_string(), tabbed, tabbed),
            ("More".to_string(), on_more, on_more),
        ];
        // Who's reading: the title, a card and its line per reader, and the
        // highlight: its heading, its lines and the book.
        for (readers, card, lines, line) in [
            (2, people(".pcr", "height"), 5, 26),
            (3, people(".n3 .pcr", "height"), 5, 26),
            (4, people(".n4 .pcr", "height"), 4, 26),
            (5, people(".n5 .pcr", "height"), 4, 22),
            (6, people(".n6 .pcr", "height"), full(".n6.full .pq p", "-webkit-line-clamp"), 22),
        ] {
            let height = 44 + 2 + readers * (card + 1) + 14 + 22 + lines * line + 4 + 18;
            pages.push((format!("{readers} readers"), height, height));
        }
        for (name, plain, with_band) in pages {
            assert!(plain <= room, "{name}: {plain} without a band");
            assert!(with_band <= banded, "{name}: {with_band} with a band");
        }

        // A row of the Library is its cover and the caption under it.
        assert_eq!(full(".lib.full .cv", "height") + 8 + 32 + 2 + 16, full(".lib.full .shelf", "height"));
        assert_eq!(full(".pp.full .cv", "height") + people(".dt", "height"), full(".pp.full .shelf", "height"));
        // The header's three targets are wide enough for a finger, and the
        // widest chip ends before the handle begins.
        assert!(full(".fh button", "height") >= 44 && full(".fh .chip", "height") >= 44);
        assert!(full(".fg", "width") >= 120 && full(".fc button", "min-width") >= 90);
        assert!(full(".fh .chip", "min-width") >= 60);
        let widest = 20 + 24 + 7 + people(".chip span", "max-width") + 14 + 14;
        assert!(widest <= 636 / 2 - full(".fg", "width") / 2, "{widest}");
    }

    #[test]
    fn a_hero_title_keeps_to_its_lines_beside_the_larger_cover() {
        // A 2:3 cover fills its box: 269 x 404.
        let width = px(FULL_CSS, ".full .hcv img", "max-width");
        assert_eq!((width * 3 + 1) / 2, px(FULL_CSS, ".full .hcv img", "height"));
        let column = 636 - 2 * 20 - px(FULL_CSS, ".full .hcv", "flex-basis");
        assert_eq!(column, 311);
        for title in [
            "Wharf",
            "Exactly 14 chr",
            "Fifteen chars!!",
            "Il nome della rosa",
            "Longestwordof12",
            "Varga Ilse - 1957 - Riflessioni sulle maree di luglio",
            &"x".repeat(16),
            &"word ".repeat(15),
            &"y".repeat(90),
        ] {
            let (size, clamp) = match title_class(title) {
                " xl" => (46, px(CSS, ".ht.xl", "-webkit-line-clamp")),
                "" => (34, px(CSS, ".ht", "-webkit-line-clamp")),
                " md" => (26, px(CSS, ".ht.md", "-webkit-line-clamp")),
                _ => (21, px(FULL_CSS, ".full .ht.sm", "-webkit-line-clamp")),
            };
            // A letter of the bold serif is about half its size wide; 0.56
            // leaves room for a wide one.
            let per_line = column * 100 / (size * 56);
            let (mut lines, mut used) = (1, 0);
            for word in title.split_whitespace() {
                let letters = word.chars().count() as i32;
                if used > 0 && used + 1 + letters > per_line {
                    lines += 1;
                    used = letters;
                } else {
                    used += letters + i32::from(used > 0);
                }
                // A word longer than a line is broken.
                while used > per_line {
                    lines += 1;
                    used -= per_line;
                }
            }
            assert!(lines <= clamp, "{title:?}: {lines} lines of {per_line} letters");
        }
        // The kicker, the longest title, the author, and the block with the
        // button at the foot.
        let lines = px(FULL_CSS, ".full .ht.sm", "-webkit-line-clamp");
        assert!(16 + 10 + lines * 26 + 31 + 104 <= px(FULL_CSS, ".full .hero", "height"));
    }

    // ---- the website's page ----

    /// The book of `people_model` the questions are about.
    const STONER: &str = "e7b5786676cad3a14fd9";

    /// Nicola's Stoner is at 34% on the website since an hour or so, and at
    /// 12% on the Kindle since three days ago.
    fn asking() -> PageModel {
        let mut m = people_model();
        m.view = View::Resume;
        m.question = Some(Question {
            id: STONER.into(),
            title: "Stoner".into(),
            undo: false,
            certain: true,
            website: Where { percent: 34.0, at: Some(NOW - 4800) },
            kindle: Some(Where { percent: 12.2, at: Some(NOW - 3 * 86_400) }),
            kindle_first: false,
        });
        m
    }

    /// The same Kindle, with the website's page on Nicola's buttons.
    fn from_the_website() -> PageModel {
        let mut m = positions_model();
        // Stoner is the book he read last, wherever that was.
        m.books[0].places.as_mut().unwrap()[0].last_read = Some(NOW as u64 - 10);
        m.books[0].web = Some(WebPlace { reader: "1".into(), percent: 34.0, at: NOW - 10 });
        m
    }

    /// `(what a button says, what is under it, its `at`, its `w`)`.
    fn answers(page: &str) -> Vec<(String, String, String, Option<String>)> {
        let field = |form: &str, name: &str| {
            let value = form.split(&format!("name='{name}' value='")).nth(1)?;
            Some(value.split('\'').next().unwrap().to_string())
        };
        let inside = |form: &str, open: &str, close: &str| {
            form.split(open).nth(1).unwrap().split(close).next().unwrap().to_string()
        };
        let (_, list) = page.split_once("<div class='qs'>").unwrap();
        let list = list.split("</div>").next().unwrap();
        list.split("<form ")
            .skip(1)
            .map(|form| {
                assert_eq!(field(form, "id").as_deref(), Some(STONER));
                (
                    inside(form, "<b>", "</b>"),
                    inside(form, "<span>", "</span>"),
                    field(form, "at").unwrap(),
                    field(form, "w"),
                )
            })
            .collect()
    }

    fn answer(far: &str, from: &str, at: &str, w: Option<i64>) -> (String, String, String, Option<String>) {
        (far.into(), from.into(), at.into(), w.map(|w| w.to_string()))
    }

    #[test]
    fn the_question_says_how_far_both_pages_are_and_when_the_reader_was_there() {
        let web = Some(NOW - 4800);
        let website = answer("34%", "from the website \u{b7} today 13:12", "web", web);
        let kindle = answer("12%", "where you left the Kindle \u{b7} 17 Dec 14:32", "kindle", web);
        assert_eq!(answers(&render(&asking())), [website.clone(), kindle.clone()]);

        // The website is behind: staying is the first answer.
        let mut behind = asking();
        behind.question.as_mut().unwrap().kindle_first = true;
        assert_eq!(answers(&render(&behind)), [kindle.clone(), website]);

        // Only roughly known, and a book that is new on this Kindle.
        let mut rough = asking();
        let question = rough.question.as_mut().unwrap();
        (question.certain, question.kindle) = (false, None);
        assert_eq!(
            answers(&render(&rough)),
            [
                answer("about 34%", "from the website \u{b7} today 13:12", "web", web),
                answer("Start", "at the beginning of the book", "kindle", web),
            ]
        );
    }

    #[test]
    fn the_way_back_offers_the_old_page_and_to_stay() {
        let mut m = asking();
        let question = m.question.as_mut().unwrap();
        (question.undo, question.kindle_first) = (true, true);
        question.kindle = Some(Where { percent: 12.2, at: None });
        let page = render(&m);
        assert_eq!(
            answers(&page),
            [
                answer("Go back to 12%", "where the Kindle was before", "undo", None),
                answer("Keep 34%", "from the website \u{b7} today 13:12", "keep", None),
            ]
        );
        // The buttons around the question lead back to this one, not to the
        // one before a book opens.
        assert!(page.contains(
            "/sync'><input type='hidden' name='id' value='e7b5786676cad3a14fd9'>\
             <input type='hidden' name='v' value='resume'><input type='hidden' name='p' value='1'>\
             <input type='hidden' name='at' value='undo'><button"
        ), "{page}");
        m.question.as_mut().unwrap().kindle = None;
        assert_eq!(answers(&render(&m))[0].0, "Go back to the beginning");
        // The status bar laid over it goes away to the same page.
        assert!(render(&framed(m, Frame::Bar)).contains(&format!(
            "<a class='ov' href='/{TOKEN}/home?v=resume&amp;id={STONER}&amp;at=undo' "
        )));
    }

    #[test]
    fn with_nothing_to_ask_or_nothing_to_open_the_question_is_home() {
        let mut home = people_model();
        let mut m = asking();
        m.question = None;
        assert_eq!(render(&m), render(&home));
        let mut m = asking();
        (m.gate, home.gate) = (Some(Gate::Paused), Some(Gate::Paused));
        assert_eq!(render(&m), render(&home));
        // An id that is none never reaches an attribute.
        let mut m = asking();
        m.question.as_mut().unwrap().id = "'><script>".into();
        assert!(!render(&m).contains("<script"));
    }

    #[test]
    fn a_button_says_that_its_percent_is_the_websites_to_the_reader_it_is_about() {
        let m = from_the_website();
        let page = render(&m);
        assert!(page.contains("<span class='hp'><b>34%</b> \u{b7} from the website</span>"), "{page}");
        let said = format!("<input type='hidden' name='w' value='{}'><button", NOW - 10);
        assert_eq!(page.matches(&said).count(), 1);
        // On every page that has the button, and only on this book's.
        let mut library = m.clone();
        library.view = View::Library;
        let page = render(&library);
        assert_eq!(page.matches(&said).count(), 1);
        assert_eq!(page.matches("name='w'").count(), 1);
        // Elmer has started the book too; the website's page is not his.
        let elmers = render(&as_reader(m.clone(), 2));
        assert!(elmers.contains("<b>9%</b>") && !elmers.contains("from the website"), "{elmers}");
        assert!(!elmers.contains("name='w'"));
    }

    #[test]
    fn a_band_on_home_leads_back_unless_something_else_has_to_be_said() {
        let mut m = from_the_website();
        m.undone = Some(Undone { id: STONER.into(), percent: 34.0 });
        let band = format!(
            "<a class='band' href='/{TOKEN}/home?v=resume&amp;id={STONER}&amp;at=undo'>\
             <span><b>Opened at 34% from the website.</b></span><i>Change</i></a>"
        );
        assert!(render(&m).contains(&band), "{}", render(&m));
        for frame in [Frame::Stock, Frame::Full] {
            assert_eq!(render(&framed(m.clone(), frame)).matches("class='band").count(), 1);
        }
        let mut answered = m.clone();
        answered.notice = Some(Notice::Busy);
        let mut paused = m.clone();
        paused.gate = Some(Gate::Paused);
        let mut library = m.clone();
        library.view = View::Library;
        for other in [answered, paused, library, more(m)] {
            assert!(!render(&other).contains("Opened at"), "{:?}", other.view);
        }
    }

    #[test]
    fn the_question_fits_a_stock_window_with_a_band_and_its_answers_a_finger() {
        let height = |selector: &str| px(RESUME_CSS, selector, "height");
        let button = height(".qs button");
        assert!(button >= 100 && height(".qs a") >= 44);
        // The title in two lines of 26 px, and the spaces around it.
        let asked = 38 + 10 + 2 * 26 + 28 + 2 * (button + px(RESUME_CSS, ".qs form", "margin-bottom")) + height(".qs a");
        assert!(48 + asked <= 740 - 60, "{asked}");
    }

    #[test]
    fn the_question_matches_the_checked_in_snapshot() {
        snapshot("question", &render(&asking()));
    }

    #[test]
    fn a_full_question_matches_the_checked_in_snapshot() {
        snapshot("full_question", &render(&framed(asking(), Frame::Full)));
    }

    /// Writes the pages of the website's place to `$CATALOG_PAGES_DIR`, as
    /// `resume-*.html` for the stock window and `full-resume-*.html` for the
    /// whole screen: Home with the website's percent, the band after a book
    /// was opened there, and the question in its forms.
    #[test]
    fn write_the_pages_of_the_websites_place_for_the_screenshots() {
        let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ask = |change: &dyn Fn(&mut Question)| {
            let mut m = asking();
            change(m.question.as_mut().unwrap());
            m
        };
        let mut opened = from_the_website();
        opened.books[0].web = None;
        opened.undone = Some(Undone { id: STONER.into(), percent: 34.0 });
        let mut failed = from_the_website();
        failed.notice = Some(Notice::NoResume);
        let mut not_back = from_the_website();
        not_back.notice = Some(Notice::NoBack);
        for (name, m) in [
            ("home", from_the_website()),
            ("undo-band", opened),
            ("failed", failed),
            ("not-back", not_back),
            ("question", asking()),
            ("question-behind", ask(&|question: &mut Question| {
                question.website.percent = 9.0;
                question.kindle_first = true;
            })),
            ("question-rough-new", ask(&|question: &mut Question| {
                question.certain = false;
                question.kindle = None;
                question.title = "Varga Ilse - 1957 - Riflessioni sulle maree di luglio e altre prose \
                                  d'occasione, nuova edizione riveduta"
                    .into();
            })),
            ("question-undo", ask(&|question: &mut Question| {
                question.undo = true;
                question.kindle_first = true;
            })),
        ] {
            for (prefix, frame) in [("", Frame::Stock), ("full-", Frame::Full)] {
                let page = render(&framed(m.clone(), frame));
                std::fs::write(dir.join(format!("{prefix}resume-{name}.html")), page).unwrap();
            }
        }
    }

    #[test]
    fn a_full_home_matches_the_checked_in_snapshot() {
        snapshot("full_home", &render(&framed(people_model(), Frame::Full)));
    }

    /// The Library of `people_model` as `people_library` has it.
    fn all_by_title() -> PageModel {
        let mut m = people_model();
        m.view = View::Library;
        m.shelf = Shelf::All;
        m.sort = Sort::Title;
        m
    }

    #[test]
    fn a_full_library_matches_the_checked_in_snapshot() {
        snapshot("full_library", &render(&framed(all_by_title(), Frame::Full)));
    }

    #[test]
    fn a_library_under_the_status_bar_matches_the_checked_in_snapshot() {
        snapshot("full_bar", &render(&framed(all_by_title(), Frame::Bar)));
    }

    #[test]
    fn a_full_people_screen_matches_the_checked_in_snapshot() {
        let mut m = people_model();
        m.view = View::Who;
        snapshot("full_people", &render(&framed(m, Frame::Full)));
    }

    #[test]
    fn a_full_more_matches_the_checked_in_snapshot() {
        let mut m = more(people_model());
        m.lan_address = Some(ADDRESS);
        m.links = vec![
            link("Knowledge base", "https://kb.example.org/"),
            HomeLink::plain(2, "Folio", "https://folio.example.org/shelf"),
        ];
        snapshot("full_more", &render(&framed(m, Frame::Full)));
    }

    /// Writes Home in full for every number of books that has a layout of
    /// its own, and Who's reading for every number of readers, next to the
    /// catalog's pages in `$CATALOG_PAGES_DIR`: to be looked at in a window
    /// of 636 x 848.
    #[test]
    fn write_the_full_pages_for_the_screenshots() {
        let Some(dir) = std::env::var_os("CATALOG_PAGES_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let put = |name: String, m: PageModel| {
            for (suffix, notice) in [("", None), ("-band", Some(Notice::Busy))] {
                let mut m = framed(m.clone(), Frame::Full);
                m.notice = notice;
                std::fs::write(dir.join(format!("{name}{suffix}.html")), render(&m)).unwrap();
            }
        };
        for count in [0, 1, 2, 4, 5, 9] {
            put(format!("full-home-{count}-books"), model(unread(count)));
        }
        // The site is nowhere: the header, and the frame below it.
        for (name, label) in [
            ("site", "Knowledge base"),
            ("site-long-name", "Wide words wander widely"),
        ] {
            std::fs::write(
                dir.join(format!("{name}.html")),
                site_page(TOKEN, &site(label)),
            )
            .unwrap();
        }
        for count in 2..=6 {
            let mut m = people_model();
            m.view = View::Who;
            let readers = &mut m.people.as_mut().unwrap().readers;
            for id in readers.len() + 1..=count {
                readers.push(reader(&id.to_string(), &format!("Reader {id}")));
            }
            put(format!("full-who-{count}-readers"), m);
        }
    }

    /// The whole common-case page, character for character. A change to the
    /// markup or the stylesheet is a conscious edit of this file.
    #[test]
    fn the_common_case_page_matches_the_checked_in_snapshot() {
        let mut hero = book(
            "hero1",
            "The Name of the Wind",
            Some(NOW as u64 - 2 * 86_400),
        );
        hero.author = Some("Patrick Rothfuss".into());
        hero.progress = Some(42.4);
        hero.cover = Some(SHA.into());
        hero.cover_large = Some(SHA_LARGE.into());
        let mut second = book("b2", "Wharf", Some(NOW as u64 - 5 * 86_400));
        second.author = Some("Serafina Saltmarshes".into());
        second.progress = Some(61.0);
        let mut third = book("b3", "Dune & Sons", None);
        third.author = Some("A. Writer".into());
        let mut gone = book("b4", "Lost", None);
        gone.available = false;
        let mut m = model(vec![hero, second, third, gone]);
        m.pending = vec!["Coming soon".into(), "Another".into()];
        m.links = vec![link("Knowledge base", "https://kb.example.org/")];
        let page = render(&m);
        let expected = include_str!("home_page.snapshot.html");
        if page != expected {
            // Left next to the build output for a conscious diff.
            let _ = std::fs::write(
                std::env::temp_dir().join("home_page.snapshot.actual.html"),
                &page,
            );
        }
        assert_eq!(
            page, expected,
            "the page changed; compare it with home_page.snapshot.html"
        );
    }
}
