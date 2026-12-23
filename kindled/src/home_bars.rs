//! Who has the browser's bars right now (`FULLSCREEN=1`): the keeper.
//!
//! screen.rs can take the bars away and give them back; this file decides
//! when. The rule is one sentence: the bars are away only while a Folio page
//! is what the browser shows. Everything that bears on it is told to one
//! [`BarKeeper`]:
//!   * the Home thread, for every page it is about to draw, and before it
//!     sends the person elsewhere. Its X calls are made at once, because the
//!     page is drawn for the window it really gets;
//!   * appmgrd, through one `lipc-wait-event` child that runs for as long as
//!     the daemon does: which app is in front, and when the browser's process
//!     starts and ends. Without that child nobody would notice that Folio was
//!     left, so while it is not there no page takes the whole screen.
//!
//! What follows from an event is in [`State::happened`], what follows from
//! the time that has passed is in [`State::tick`]. Both are plain functions
//! of the state, the clock and the screen, so the tests play whole evenings
//! without waiting. Sleep and wake send no event and stop the clock used
//! here: a Kindle that wakes up shows what it showed.
//!
//! Three things a starting browser does are put right here:
//!   * it writes its own window title once more after kindled has written the
//!     full-screen one: the title is looked at again a few times after every
//!     page;
//!   * brought up from Amazon Home, it can open Amazon's bookmarks view over
//!     the page it was asked for, also when it was running already;
//!   * it can miss the address it was started with and show another page.
//!
//! For the last two appmgrd is asked for Folio once more, once for each of
//! them at most: the keeper is told whenever kindled asks for Folio (`kindled
//! home open`, the watcher's return after a book), so it knows that a page is
//! due. A browser that the person starts for something else is left alone, and
//! so is one that appmgrd itself starts when a book is closed: in the events
//! it looks just like a look-up.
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

use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::process::Child;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::home_page::Frame;
use crate::home_watch::{self, App, Event, FdSource, LineBuf, Poll, Source};
use crate::screen::{self, Bars, Outcome, Problem};
use crate::{home, lipc};

/// After the X server could not be used, the pages do not ask it again for
/// this long.
const SCREEN_REST: Duration = Duration::from_secs(60);
/// The first page can be asked for while the browser's window is still being
/// made: look again this often, this many times (600 ms in all).
const WINDOW_STEP: Duration = Duration::from_millis(100);
const WINDOW_TRIES: u32 = 6;
/// A browser that shows Folio asks for a page at most this long after it came
/// to the front, or this long before: when it starts, either can be first.
const PAGE_AFTER: Duration = Duration::from_secs(3);
const PAGE_BEFORE: Duration = Duration::from_millis(1500);
/// The same wait when Folio was asked for. The page comes 0.3 to 1 s after
/// the browser; a browser that has missed the address never asks for it.
const EXPECTED_AFTER: Duration = Duration::from_secs(2);
/// When the title is looked at again after a page has taken the screen.
const CHECKS: [Duration; 5] = [
    Duration::from_millis(300),
    Duration::from_millis(800),
    Duration::from_millis(1500),
    Duration::from_secs(3),
    Duration::from_secs(5),
];
/// How often bars that could not be given back are tried again.
const OWED_EVERY: Duration = Duration::from_secs(2);
/// The browser comes to the front in two lines, a moment apart. A line later
/// than this is another arrival, also when the browser was in front already.
const SAME_ARRIVAL: Duration = Duration::from_millis(500);
/// Bookmarks within this long of a new browser process, or of one asked for
/// Folio, coming to the front were opened by the browser, not by the person.
const COVERED_WITHIN: Duration = Duration::from_secs(4);
/// A browser that has not come to the front this long after Folio was asked
/// for is not coming for Folio any more.
const EXPECTED_FOR: Duration = Duration::from_secs(30);
/// How long the second request may take to bring a page when the browser does
/// not even come to the front: the call alone has a bound of 5 s.
const AGAIN_FOR: Duration = Duration::from_secs(8);
/// A child that has ended is started again after this long.
const LISTEN_AGAIN: Duration = Duration::from_secs(5);
/// The longest one child runs (`lipc-wait-event -s`). It ends with the daemon
/// anyway; this only bounds one that somehow does not.
const CHILD_CAP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The longest wait with nothing to do; events and pages end it early.
const IDLE: Duration = Duration::from_secs(60 * 60);

/// `at + wait`, never panicking on overflow.
fn after(at: Instant, wait: Duration) -> Instant {
    at.checked_add(wait).unwrap_or(at)
}

// ---- what appmgrd says -----------------------------------------------------------

/// Amazon's name for the bookmarks view of the browser.
const BOOKMARKS: &str = "KPP_SLATE_BROWSER";
/// The app that runs a script of the Library, Folio's icon among them. It
/// passes by on the way to the browser and ends itself.
const LAUNCHER: &str = "tech.hackerdude.shell_integration.launcher";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Happened {
    /// An app has come to the front.
    Front(App),
    /// Amazon's app has, with the bookmarks of the browser.
    Bookmarks,
    /// The launcher of Folio's icon has.
    Launcher,
    /// A new process of the browser starts.
    BrowserStarts,
    /// The browser's process ends, and its window with it.
    BrowserEnds,
}

/// One line of `lipc-wait-event -m` output; `None` for everything that does
/// not bear on the bars. Besides the lines home_watch.rs knows, one of them
/// with its view:
///   `appStateChange "com.lab126.KPPMainApp" "go" 1 "KPP_SLATE_BROWSER"`
///   `appStateChange "com.lab126.browser" "load" ...`
///   `appStateChange "com.lab126.browser" "unload" ...`
///   `processExited "com.lab126.browser" ...`
fn parse(line: &str) -> Option<Happened> {
    if let Some(Event::Foreground(app)) = home_watch::parse_line(line) {
        let names = |name: &str| {
            line.split_ascii_whitespace()
                .any(|word| word.trim_matches('"') == name)
        };
        return Some(match app {
            App::Kpp if names(BOOKMARKS) => Happened::Bookmarks,
            App::Other if names(LAUNCHER) => Happened::Launcher,
            app => Happened::Front(app),
        });
    }
    let mut words = line
        .split_ascii_whitespace()
        .take(6)
        .map(|word| word.trim_matches('"'))
        .skip_while(|word| !matches!(*word, "appStateChange" | "processExited"));
    let event = words.next()?;
    if App::from_name(words.next()?) != App::Browser {
        return None;
    }
    match (event, words.next()) {
        ("processExited", _) | ("appStateChange", Some("unload")) => Some(Happened::BrowserEnds),
        ("appStateChange", Some("load")) => Some(Happened::BrowserStarts),
        _ => None,
    }
}

// ---- the state -------------------------------------------------------------------------

/// The clock and the screen, injectable for tests.
trait World {
    fn now(&self) -> Instant;
    fn pause(&self, wait: Duration);
    fn take(&self, bars: Bars) -> Result<Outcome, Problem>;
    fn give_back(&self) -> Result<Outcome, Problem>;
}

impl World for Config {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn pause(&self, wait: Duration) {
        std::thread::sleep(wait);
    }
    fn take(&self, bars: Bars) -> Result<Outcome, Problem> {
        screen::set(self, bars)
    }
    fn give_back(&self) -> Result<Outcome, Problem> {
        screen::restore(self)
    }
}

/// A browser process that has just started, or one that already runs and is
/// asked for Folio: both can open Amazon's bookmarks by themselves.
#[derive(Debug, Clone, Copy)]
struct Start {
    began: Instant,
    /// When it came to the front.
    front: Option<Instant>,
}

/// A page the browser is started for, and is asked for once more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Target {
    /// Folio Home; every other page of Folio's counts as it.
    #[default]
    Home,
    /// The page around the site of `HOME_LINK_n`.
    Site(usize),
}

/// A page of ours was asked for, and has not come since.
#[derive(Debug, Clone, Copy)]
struct Expected {
    target: Target,
    since: Instant,
    /// The browser is there: until when the page is waited for.
    due: Option<Instant>,
}

/// How a page is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Wish {
    /// With the Kindle's status bar over the header.
    pub bar: bool,
    /// For the browser with its own bars.
    pub stock: bool,
    /// By the page itself, which refreshes: nobody has touched anything.
    pub refresh: bool,
    /// Which page it is.
    pub target: Target,
}

/// The entry `lipc::save_return` leaves in the Kindle's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WayBack {
    None,
    /// Left behind for a book that is being opened.
    Saved,
    /// That book has been on the screen.
    Read,
}

struct State {
    /// The bars the browser should have. `Stock` unless a page took them.
    wanted: Bars,
    /// appmgrd's events are being read.
    listening: bool,
    /// The daemon is stopping: nothing takes the bars away any more.
    stopped: bool,
    /// When a Folio page was last asked for, and which one.
    asked: Option<Instant>,
    page: Target,
    /// Since when the browser is in front; `None` while another app is, and
    /// while it is not known.
    front: Option<Instant>,
    /// Another app is known to be in front.
    covered: bool,
    /// The launcher was the last to come to the front.
    launcher: bool,
    /// The browser came to the front without a Folio page: until when one is
    /// waited for.
    unanswered: Option<Instant>,
    /// When a page took the screen, and how many of `CHECKS` are done.
    drawn: Option<Instant>,
    checked: usize,
    /// The bars could not be given back: when it is tried again.
    owed: Option<Instant>,
    /// When the X server last could not be used.
    failed_at: Option<Instant>,
    /// What went wrong the last time, already in the log.
    trouble: Option<String>,
    start: Option<Start>,
    expected: Option<Expected>,
    /// For this opening Folio was asked for once more, because no page came,
    /// and because the bookmarks came.
    missed_again: bool,
    covered_again: bool,
    /// This page is to be asked for once more.
    open_again: Option<Target>,
    way_back: WayBack,
}

/// How a try to take the bars away ended.
enum Taken {
    Yes,
    NoWindow,
    No,
}

impl State {
    fn new() -> State {
        State {
            wanted: Bars::Stock,
            listening: false,
            stopped: false,
            asked: None,
            page: Target::Home,
            front: None,
            covered: false,
            launcher: false,
            unanswered: None,
            drawn: None,
            checked: 0,
            owed: None,
            failed_at: None,
            trouble: None,
            start: None,
            expected: None,
            missed_again: false,
            covered_again: false,
            open_again: None,
            way_back: WayBack::None,
        }
    }

    /// Logs a trouble once, and its end once.
    fn note(&mut self, trouble: Option<String>) {
        if self.trouble == trouble {
            return;
        }
        match &trouble {
            Some(why) => logln!("home: the browser's bars could not be changed ({why})"),
            None => logln!("home: the browser's bars can be changed again"),
        }
        self.trouble = trouble;
    }

    fn failed(&mut self, now: Instant, problem: &Problem) {
        self.failed_at = Some(now);
        self.note(Some(problem.to_string()));
    }

    /// The X server could not be used a moment ago: a page does not wait for
    /// it again.
    fn resting(&self, now: Instant) -> bool {
        self.failed_at
            .is_some_and(|at| now.saturating_duration_since(at) < SCREEN_REST)
    }

    /// Nothing is away any more, or about to be.
    fn settle(&mut self) {
        self.wanted = Bars::Stock;
        self.drawn = None;
        self.unanswered = None;
        self.owed = None;
    }

    /// Gives the browser its bars back. A failure is owed: `tick` tries again.
    fn give_back(&mut self, world: &dyn World) {
        self.settle();
        match world.give_back() {
            // Only a title that was really written shows that it works again:
            // `Already` is also what a title unknown to screen.rs gives.
            Ok(Outcome::Changed) => self.note(None),
            Ok(Outcome::Already | Outcome::NoWindow) => {}
            Err(problem) => {
                let now = world.now();
                // Without an X server there is no window that lacks its bars.
                if problem != Problem::NoSocket {
                    self.owed = Some(after(now, OWED_EVERY));
                }
                self.failed(now, &problem);
            }
        }
    }

    /// The same when an event says so: X is not asked when nothing is away.
    /// Every event comes in two shapes, and the Library passes by often.
    fn left(&mut self, world: &dyn World) {
        if self.wanted != Bars::Stock || self.owed.is_some() {
            self.give_back(world);
        } else {
            self.unanswered = None;
        }
    }

    /// One try to take the bars away for a page (`Status`: all but the
    /// Kindle's status bar).
    fn take(&mut self, world: &dyn World, bars: Bars) -> Taken {
        match world.take(bars) {
            Ok(Outcome::Changed | Outcome::Already) => {
                self.settle();
                self.wanted = bars;
                self.drawn = Some(world.now());
                self.checked = 0;
                self.note(None);
                Taken::Yes
            }
            Ok(Outcome::NoWindow) => Taken::NoWindow,
            Err(problem) => {
                self.lost(world, &problem);
                Taken::No
            }
        }
    }

    /// The X server failed on the way to a full screen: the page is drawn for
    /// the stock browser, and what the window has now is not known. (After a
    /// lost guard screen.rs gives the bars back itself.)
    fn lost(&mut self, world: &dyn World, problem: &Problem) {
        let now = world.now();
        self.settle();
        if matches!(problem, Problem::X(_)) {
            self.owed = Some(after(now, OWED_EVERY));
        }
        self.failed(now, problem);
    }

    /// A Folio page is asked for: the browser that came, or is coming, to the
    /// front shows Folio. Another page than the expected one leaves that one
    /// expected: a browser that has missed its address opens the last page it
    /// had, which can be one of ours.
    fn page_asked(&mut self, now: Instant, page: Target) {
        self.asked = Some(now);
        self.page = page;
        self.unanswered = None;
        self.expected = self.expected.filter(|expected| expected.target != page);
        if self.front.is_some() {
            self.folio_in_front();
        }
    }

    /// Folio is being asked for, by an icon or by the return after a book.
    fn folio_expected(&mut self, now: Instant, target: Target) {
        self.expected = Some(Expected {
            target,
            since: now,
            due: None,
        });
        self.start = Some(Start {
            began: now,
            front: None,
        });
        self.missed_again = false;
        self.covered_again = false;
    }

    /// Is a page of Folio expected? Not for ever: a browser that comes much
    /// later is there for something else.
    fn expecting(&mut self, now: Instant) -> bool {
        if self
            .expected
            .is_some_and(|expected| now.saturating_duration_since(expected.since) > EXPECTED_FOR)
        {
            self.expected = None;
        }
        self.expected.is_some()
    }

    /// Asks for the page once more, and expects it again.
    fn ask_again(&mut self, now: Instant, target: Target) {
        self.expected = Some(Expected {
            target,
            since: now,
            due: Some(after(now, AGAIN_FOR)),
        });
        self.open_again = Some(target);
    }

    /// No page has come. The browser has missed the address; the second one
    /// it takes. When that one brings nothing either, it is left alone.
    fn page_missed(&mut self, world: &dyn World, now: Instant, expected: Expected) {
        if self.missed_again {
            self.expected = None;
            // Unless another page of ours is what it shows.
            if self.asked.is_none_or(|at| at < expected.since) {
                self.left(world);
            }
            return;
        }
        self.missed_again = true;
        // Its bookmarks may still come, after this second request.
        if let Some(start) = self.start.as_mut() {
            start.front = None;
        }
        self.ask_again(now, expected.target);
    }

    /// The bookmarks have come up. They were opened by the browser when a
    /// page of Folio is still expected, and right after a start that has
    /// asked for one.
    fn bookmarks_came(&mut self, now: Instant) {
        let start = self.start.take();
        let just_started = start.is_some_and(|start| {
            start
                .front
                .is_some_and(|at| now.saturating_duration_since(at) <= COVERED_WITHIN)
                && self.asked.is_some_and(|at| at >= start.began)
        });
        if !self.covered_again && (self.expecting(now) || just_started) {
            self.covered_again = true;
            let target = self.expected.map_or(self.page, |expected| expected.target);
            self.ask_again(now, target);
        }
    }

    /// The person does something else: what was expected is not any more.
    fn give_up(&mut self) {
        self.start = None;
        self.expected = None;
    }

    /// The browser is in front and shows Folio. After a book that was the way
    /// back at work, and the Kindle has used it up.
    fn folio_in_front(&mut self) {
        if self.way_back == WayBack::Read {
            self.way_back = WayBack::None;
        }
    }

    /// What follows from an event.
    fn happened(&mut self, world: &dyn World, event: Happened) {
        let now = world.now();
        match event {
            Happened::Front(App::Browser) => self.browser_in_front(now),
            // A book opened from Folio returns to the page behind it.
            Happened::Front(App::Reader) => {
                self.other_in_front();
                self.unanswered = None;
                self.give_up();
                if self.way_back == WayBack::Saved {
                    self.way_back = WayBack::Read;
                }
            }
            // Under any other view this is the person's doing, or the
            // launcher's. A page that is still expected stays expected: the
            // time that is left decides.
            Happened::Front(App::Kpp) => {
                self.other_in_front();
                self.left(world);
            }
            Happened::Front(App::Other) => {
                self.other_in_front();
                self.give_up();
                self.left(world);
            }
            Happened::Bookmarks => {
                self.other_in_front();
                self.left(world);
                self.bookmarks_came(now);
            }
            // It passes by without a view of its own, so it changes nothing
            // that is shown; what comes after it does.
            Happened::Launcher => self.launcher = true,
            // Two lines for one start: the first one counts.
            Happened::BrowserStarts => {
                if self.expected.is_none() {
                    // Started by hand: an opening of its own.
                    self.missed_again = false;
                    self.covered_again = false;
                }
                if self.start.is_none_or(|start| start.front.is_some()) {
                    self.start = Some(Start {
                        began: now,
                        front: None,
                    });
                }
                self.front = None;
                self.unanswered = None;
            }
            // The window has gone, whatever bars it had. An old process may
            // make way for the one that was asked for Folio; one that had
            // already come for it was closed by the person.
            Happened::BrowserEnds => {
                self.settle();
                self.front = None;
                self.start = None;
                self.expected = self.expected.filter(|expected| expected.due.is_none());
            }
        }
    }

    fn other_in_front(&mut self) {
        self.front = None;
        self.covered = true;
        self.launcher = false;
    }

    /// The browser has come to the front, or something has sent it an address
    /// while it was there.
    fn browser_in_front(&mut self, now: Instant) {
        let same = self
            .front
            .is_some_and(|at| now.saturating_duration_since(at) < SAME_ARRIVAL);
        // The launcher ends itself after the browser it has brought is there,
        // and the browser is then in front as it was.
        let passed_by = std::mem::take(&mut self.launcher) && self.front.is_some();
        if same || passed_by {
            return;
        }
        self.front = Some(now);
        self.covered = false;
        if let Some(start) = self.start.as_mut() {
            start.front.get_or_insert(now);
        }
        // While one is expected, the last page was not the one asked for.
        if self.expecting(now) {
            if let Some(expected) = self.expected.as_mut() {
                expected.due = Some(after(now, EXPECTED_AFTER));
            }
            self.unanswered = None;
        } else if self
            .asked
            .is_some_and(|at| now.saturating_duration_since(at) <= PAGE_BEFORE)
        {
            self.folio_in_front();
        } else {
            self.unanswered = Some(after(now, PAGE_AFTER));
        }
    }

    /// When the title is looked at next.
    fn next_check(&self) -> Option<Instant> {
        let wait = CHECKS.get(self.checked)?;
        self.drawn.map(|drawn| after(drawn, *wait))
    }

    /// When `tick` has something to do next.
    fn next(&self) -> Option<Instant> {
        let expected = self.expected.and_then(|expected| expected.due);
        [self.unanswered, expected, self.owed, self.next_check()]
            .into_iter()
            .flatten()
            .min()
    }

    /// What follows from the time that has passed.
    fn tick(&mut self, world: &dyn World) {
        let now = world.now();
        let due = |at: Option<Instant>| at.is_some_and(|at| now >= at);
        if due(self.unanswered) {
            self.left(world);
        }
        if let Some(expected) = self.expected.filter(|expected| due(expected.due)) {
            self.page_missed(world, now, expected);
        }
        if due(self.owed) {
            self.give_back(world);
        }
        let mut look = false;
        while due(self.next_check()) {
            self.checked = self.checked.saturating_add(1);
            look = true;
        }
        if look && self.wanted != Bars::Stock {
            match world.take(self.wanted) {
                Ok(Outcome::Changed | Outcome::Already) => self.note(None),
                Ok(Outcome::NoWindow) => {}
                Err(problem) => self.lost(world, &problem),
            }
        }
    }
}

// ---- what the daemon's threads share ----------------------------------------------

/// The keeper as the Home thread and the listening thread share it. Whoever
/// changes the bars holds the state for as long as that takes, so a page that
/// is being drawn for the full screen and an event cannot cross.
pub struct BarKeeper {
    state: Mutex<State>,
    /// Ends the wait of the listening thread: a page has given it work.
    wake: OnceLock<UnixStream>,
}

impl BarKeeper {
    pub fn new() -> BarKeeper {
        BarKeeper {
            state: Mutex::new(State::new()),
            wake: OnceLock::new(),
        }
    }

    /// A keeper whose events are being read by nobody but the test.
    #[cfg(test)]
    pub fn listening() -> BarKeeper {
        let keeper = BarKeeper::new();
        keeper.state().listening = true;
        keeper
    }

    /// Is a page of Folio expected?
    #[cfg(test)]
    pub fn expects(&self) -> bool {
        self.expected().is_some()
    }

    /// Which one?
    #[cfg(test)]
    pub fn expected(&self) -> Option<Target> {
        self.state().expected.map(|expected| expected.target)
    }

    /// Another app has come to the front.
    #[cfg(test)]
    pub fn cover(&self) {
        self.state().other_in_front();
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        if let Some(mut wake) = self.wake.get() {
            // A full pipe wakes as well.
            let _ = wake.write(&[1]);
        }
    }

    /// A Folio page is about to be drawn: the window it gets. The bars are
    /// changed first, and the answer is what the window really is.
    pub fn page(&self, config: &Config, wish: Wish) -> Frame {
        if !screen::enabled(config) {
            return Frame::Stock;
        }
        let frame = self.page_on(config, wish);
        self.wake();
        frame
    }

    fn page_on(&self, world: &dyn World, wish: Wish) -> Frame {
        let mut state = self.state();
        let now = world.now();
        // A page that refreshes itself says nothing about who is in front.
        if !wish.refresh {
            state.page_asked(now, wish.target);
        }
        if state.resting(now) {
            // Bars that are owed come back through `tick`.
            return Frame::Stock;
        }
        if wish.stock || !state.listening || state.stopped {
            state.give_back(world);
            return Frame::Stock;
        }
        // Behind another app it leaves the bars as they are, and in front it
        // does not end a wait for a page: the old page can refresh once more
        // while the browser is already on its way to a site.
        if wish.refresh && state.covered {
            return Frame::Stock;
        }
        let waiting = state.unanswered.filter(|_| wish.refresh);
        let (bars, frame) = if wish.bar {
            (Bars::Status, Frame::Bar)
        } else {
            (Bars::None, Frame::Full)
        };
        for attempt in 0..=WINDOW_TRIES {
            if attempt > 0 {
                world.pause(WINDOW_STEP);
            }
            match state.take(world, bars) {
                Taken::Yes => {
                    state.unanswered = waiting;
                    return frame;
                }
                Taken::NoWindow => {}
                Taken::No => return Frame::Stock,
            }
        }
        state.settle();
        state.note(Some("no browser window".to_string()));
        Frame::Stock
    }

    /// The mark on the page around a site: the browser's bars come back, or go
    /// away again. The page stays as it is, so the site keeps its place; the
    /// window under it changes. `may`: this page may have them away right now.
    /// When it may not, or another app has come to the front since the tap, the
    /// mark only ever gives them back.
    pub fn toggle(&self, config: &Config, target: Target, may: bool) {
        self.toggle_on(config, target, may && screen::enabled(config));
        self.wake();
    }

    fn toggle_on(&self, world: &dyn World, target: Target, may: bool) {
        let mut state = self.state();
        let now = world.now();
        let away = state.wanted != Bars::Stock;
        let shown = state.listening && !state.covered && !state.stopped;
        if away || !may || !shown || state.resting(now) {
            state.give_back(world);
            return;
        }
        // Somebody has just touched the page: it is what the browser shows.
        state.page_asked(now, target);
        if matches!(state.take(world, Bars::None), Taken::NoWindow) {
            state.note(Some("no browser window".to_string()));
        }
    }

    /// A page of ours is about to be asked for: by `kindled home open`, which
    /// says so through `POST /opening`, or by the daemon's own return after a
    /// book.
    pub fn expect(&self, target: Target) {
        let now = Instant::now();
        self.state().folio_expected(now, target);
    }

    /// The person leaves Folio by a button or a link of ours. A view of
    /// Amazon's that comes to the front now is what was asked for.
    pub fn leaving(&self) {
        self.state().give_up();
    }

    /// A book is about to be opened; `saved`: the way back to Folio was left
    /// in the Kindle's history for it. Said before the reader is launched, so
    /// its events cannot come first.
    pub fn opening(&self, saved: bool) {
        let mut state = self.state();
        state.give_up();
        if saved {
            state.way_back = WayBack::Saved;
        }
    }

    /// The Kindle did not open it, and the way back has been taken out again.
    pub fn not_opened(&self) {
        self.state().way_back = WayBack::None;
    }

    /// Gives the browser its bars back now.
    pub fn give_back(&self, config: &Config) {
        self.state().give_back(config);
        self.wake();
    }

    /// The daemon stops: the bars come back for good. True: the Kindle's
    /// history still holds a way back to the page that ends with the daemon.
    pub fn stop(&self, config: &Config) -> bool {
        let mut state = self.state();
        state.stopped = true;
        state.give_back(config);
        let left = state.way_back != WayBack::None;
        drop(state);
        self.wake();
        left
    }

    fn stopped(&self) -> bool {
        self.state().stopped
    }

    fn hears(&self) {
        let mut state = self.state();
        state.listening = true;
        state.front = None;
        state.covered = false;
    }

    /// The events have ended: nobody would notice that Folio is left.
    fn deaf(&self, world: &dyn World) {
        let mut state = self.state();
        state.listening = false;
        state.front = None;
        state.covered = false;
        state.give_up();
        if !state.stopped {
            state.left(world);
        }
    }

    // ---- the listening thread ----

    /// Starts listening, for the life of the daemon. `address` is Folio Home's.
    /// Without the thread the pages stay the ones of `FULLSCREEN=0`.
    pub fn listen(self: &Arc<Self>, config: &Config, address: String) {
        if !screen::enabled(config) {
            return;
        }
        // What an earlier daemon may have left; when it fails now, it is owed.
        self.state().give_back(config);
        // The return after a book asks for Folio through lipc.rs.
        let (keeper, switches) = (Arc::downgrade(self), config.clone());
        lipc::before_the_browser_opens(Box::new(move || {
            // Without the guard no page tells the keeper that it has come.
            if let Some(keeper) = keeper.upgrade().filter(|_| screen::enabled(&switches)) {
                // After a book Folio Home comes, whatever was there before.
                keeper.expect(Target::Home);
            }
        }));
        let pipe = UnixStream::pair().and_then(|(ours, theirs)| {
            ours.set_nonblocking(true)?;
            theirs.set_nonblocking(true)?;
            Ok((ours, theirs))
        });
        let started = pipe.and_then(|(ours, theirs)| {
            let _ = self.wake.set(ours);
            let (keeper, config) = (Arc::clone(self), config.clone());
            std::thread::Builder::new()
                .name("home-bars".into())
                .stack_size(256 * 1024)
                .spawn(move || {
                    let spawn = || lipc::wait_browser_events(&config, CHILD_CAP.as_secs());
                    let again = |target| open_again(&config, &home::page_address(&address, target));
                    run(&keeper, &config, &theirs, &spawn, &again, LISTEN_AGAIN);
                })
        });
        if let Err(error) = started {
            logln!("fullscreen: cannot listen to the Kindle's app events ({error}); the pages keep the browser's bars");
        }
    }

    /// Works on what `source` brings until it ends, `until` has come or the
    /// daemon stops. True: at least one event line came.
    fn drive(
        &self,
        world: &dyn World,
        source: &mut dyn Source,
        open_again: &dyn Fn(Target),
        until: Option<Instant>,
    ) -> bool {
        let mut lines = LineBuf::default();
        let mut heard = false;
        loop {
            let now = world.now();
            if until.is_some_and(|until| now >= until) {
                return heard;
            }
            let next = {
                let state = self.state();
                if state.stopped {
                    return heard;
                }
                [state.next(), until].into_iter().flatten().min()
            };
            let wait = next.map_or(IDLE, |at| at.saturating_duration_since(now));
            let read = match source.poll(wait) {
                Poll::Data(bytes) => lines.push(&bytes),
                Poll::Timeout => Vec::new(),
                Poll::Closed => return heard,
            };
            let again = {
                let mut state = self.state();
                if state.stopped {
                    return heard;
                }
                for line in &read {
                    heard = true;
                    if let Some(event) = parse(line) {
                        state.happened(world, event);
                    }
                }
                state.tick(world);
                std::mem::take(&mut state.open_again)
            };
            // Without the state: appmgrd may take its time, a page may not.
            if let Some(target) = again {
                open_again(target);
            }
        }
    }
}

/// The listening thread: one child after the other, until the daemon stops.
fn run(
    keeper: &BarKeeper,
    world: &dyn World,
    wake: &UnixStream,
    spawn: &dyn Fn() -> Option<Child>,
    open_again: &dyn Fn(Target),
    listen_again: Duration,
) {
    let mut said = false;
    while !keeper.stopped() {
        if let Some(mut child) = spawn() {
            if let Some(events) = child.stdout.take() {
                keeper.hears();
                let mut ears = Ears {
                    events: Some(events.as_raw_fd()),
                    wake,
                };
                if keeper.drive(world, &mut ears, open_again, None) {
                    said = false;
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        if keeper.stopped() {
            return;
        }
        // Once, not every few seconds, when the child ends as soon as it has
        // started.
        if !said {
            logln!("fullscreen: the Kindle's app events have ended; the pages keep the browser's bars until they are back");
            said = true;
        }
        keeper.deaf(world);
        // Bars that are owed are tried again meanwhile.
        let until = after(world.now(), listen_again);
        let mut ears = Ears { events: None, wake };
        keeper.drive(world, &mut ears, open_again, Some(until));
    }
}

/// Asks appmgrd for `address`, a page of ours, once more, unless nothing may be
/// opened right now.
/// The keeper knows about this request: it has decided on it.
fn open_again(config: &Config, address: &str) {
    if home::lipc_gate(config).is_err() {
        return;
    }
    if lipc::start_browser(config, address) {
        logln!("home: the browser did not end on Folio; asked for it once more");
    } else {
        logln!("home: the browser did not end on Folio, and the Kindle did not accept a second request");
    }
}

/// The child's output and the wake of the Home thread, in one `poll(2)`.
struct Ears<'a> {
    /// `None`: there is no child to listen to at the moment.
    events: Option<RawFd>,
    wake: &'a UnixStream,
}

impl Source for Ears<'_> {
    fn poll(&mut self, timeout: Duration) -> Poll {
        let millis = timeout.as_millis().saturating_add(1).min(i32::MAX as u128) as libc::c_int;
        let watch = |fd: RawFd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // poll(2) passes over a negative descriptor.
        let mut watched = [watch(self.events.unwrap_or(-1)), watch(self.wake.as_raw_fd())];
        // Safety: two initialised entries, and the count says two.
        let ready = unsafe { libc::poll(watched.as_mut_ptr(), 2, millis) };
        if ready <= 0 {
            // Time, or a signal: the caller looks at the clock.
            return Poll::Timeout;
        }
        let [events, wake] = watched;
        if wake.revents != 0 {
            let mut sink = [0u8; 64];
            let mut pipe = self.wake;
            while matches!(pipe.read(&mut sink), Ok(count) if count > 0) {}
        }
        if events.revents != 0 {
            return FdSource::new(events.fd).poll(Duration::ZERO);
        }
        Poll::Timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    // ---- the lines ----

    #[test]
    fn the_lines_that_bear_on_the_bars_are_read_and_nothing_else() {
        for (line, expected) in [
            (FRONT_BROWSER, Some(Happened::Front(App::Browser))),
            (r#"appActivating 1 "com.lab126.browser" """#, Some(Happened::Front(App::Browser))),
            (FRONT_READER, Some(Happened::Front(App::Reader))),
            (FRONT_LIBRARY, Some(Happened::Front(App::Kpp))),
            (BOOKMARKS_COME, Some(Happened::Bookmarks)),
            (r#"appStateChange "com.lab126.KPPMainApp" "pause" 1 "KPP_SLATE_BROWSER""#, None),
            (FRONT_LAUNCHER, Some(Happened::Launcher)),
            (
                r#"processExited "tech.hackerdude.shell_integration.launcher" 18652 0"#,
                None,
            ),
            (FRONT_SETTINGS, Some(Happened::Front(App::Other))),
            (LOAD, Some(Happened::BrowserStarts)),
            (UNLOAD, Some(Happened::BrowserEnds)),
            (EXITED, Some(Happened::BrowserEnds)),
            (
                r#"1766241120.5 processExited "com.lab126.browser" 4711 0"#,
                Some(Happened::BrowserEnds),
            ),
            (r#"appStateChange "com.lab126.browser" "go" 0 """#, None),
            (r#"appStateChange "com.lab126.browser" "pause" 1 """#, None),
            (r#"appStateChange "com.lab126.KPPMainApp" "pause" 1 "KPP_HOME""#, None),
            (r#"appStateChange "com.lab126.KPPMainApp" "load" 1 """#, None),
            (r#"appStateChange "com.lab126.booklet.reader" "unload" 1 """#, None),
            (r#"processExited "com.lab126.something" 4711 0"#, None),
            (r#"appStarted "com.lab126.browser" """#, None),
            ("processExited", None),
            ("appStateChange", None),
            ("", None),
        ] {
            assert_eq!(parse(line), expected, "{line}");
        }
    }

    // ---- whole evenings on a clock of their own ----

    const FRONT_BROWSER: &str = r#"appStateChange "com.lab126.browser" "go" 1 """#;
    const FRONT_READER: &str = r#"appStateChange "com.lab126.booklet.reader" "go" 1 """#;
    const FRONT_LIBRARY: &str = r#"appStateChange "com.lab126.KPPMainApp" "go" 1 "KPP_LIBRARY""#;
    const FRONT_SETTINGS: &str = r#"appStateChange "com.lab126.booklet.settings" "go" 1 """#;
    const BOOKMARKS_COME: &str =
        r#"appStateChange "com.lab126.KPPMainApp" "go" 1 "KPP_SLATE_BROWSER""#;
    const FRONT_LAUNCHER: &str =
        r#"appStateChange "tech.hackerdude.shell_integration.launcher" "go" 1 """#;
    const LOAD: &str = r#"appStateChange "com.lab126.browser" "load" 1 """#;
    const UNLOAD: &str = r#"appStateChange "com.lab126.browser" "unload" 0 """#;
    const EXITED: &str = r#"processExited "com.lab126.browser" 4711 0"#;

    /// Something that happens at a moment of the story.
    #[derive(Clone, Copy)]
    enum Now {
        /// A line of appmgrd's.
        Says(&'static str),
        /// A Folio page is asked for, and drawn for this window.
        Page(Frame),
        /// The handle of the header: the same with the Kindle's status bar.
        PageWithBar(Frame),
        /// A page for the browser with its bars (the device is paused).
        StockPage,
        /// A page refreshes itself.
        Refresh(Frame),
        /// Folio is asked for: the icon, or the return after a book.
        Expect,
        /// The page around the site of link 2 is asked for by its icon, comes
        /// and is drawn for this window, and its mark is touched (`true`: it
        /// may have the bars away).
        ExpectSite,
        SitePage(Frame),
        Mark(bool),
        /// The last one that was asked for again.
        AskedFor(Target),
        /// Chromium writes its own title.
        ChromiumTitles,
        /// The browser's window is there, as a new process makes it.
        WindowAppears,
        WindowGoes,
        /// The X server stops answering, or answers again.
        XStalls(bool),
        Opening,
        Leaving,
        /// The browser's window has these bars at this moment.
        Shows(Bars),
        /// Folio has been asked for again this often so far.
        AskedAgain(u32),
        /// The event child ends.
        Ends,
    }
    use Now::*;

    struct Play {
        keeper: BarKeeper,
        base: Instant,
        /// Milliseconds since the story began.
        clock: Cell<u64>,
        /// The bars of the browser's window; `None`: there is no window.
        window: Cell<Option<Bars>>,
        stalled: Cell<bool>,
        /// Every X conversation, by its moment.
        conversations: RefCell<Vec<u64>>,
        asked_again: Cell<u32>,
        asked_for: Cell<Option<Target>>,
        story: RefCell<VecDeque<(u64, Now)>>,
    }

    impl World for Play {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.clock.get())
        }
        fn pause(&self, wait: Duration) {
            self.clock.set(self.clock.get() + wait.as_millis() as u64);
        }
        fn take(&self, bars: Bars) -> Result<Outcome, Problem> {
            self.write(bars)
        }
        fn give_back(&self) -> Result<Outcome, Problem> {
            self.write(Bars::Stock)
        }
    }

    impl Play {
        fn new(window: Option<Bars>, story: &[(u64, Now)]) -> Play {
            Play {
                keeper: BarKeeper::listening(),
                base: Instant::now(),
                clock: Cell::new(0),
                window: Cell::new(window),
                stalled: Cell::new(false),
                conversations: RefCell::new(Vec::new()),
                asked_again: Cell::new(0),
                asked_for: Cell::new(None),
                story: RefCell::new(story.iter().copied().collect()),
            }
        }

        fn write(&self, bars: Bars) -> Result<Outcome, Problem> {
            self.conversations.borrow_mut().push(self.clock.get());
            if self.stalled.get() {
                return Err(Problem::X("it does not answer".into()));
            }
            Ok(match self.window.get() {
                None => Outcome::NoWindow,
                Some(has) if has == bars => Outcome::Already,
                Some(_) => {
                    self.window.set(Some(bars));
                    Outcome::Changed
                }
            })
        }

        /// The next moment of the story, when it lies within `timeout`.
        fn step(&self, timeout: Duration) -> Poll {
            let end = self.clock.get().saturating_add(timeout.as_millis() as u64);
            let next = self.story.borrow().front().copied();
            let Some((at, now)) = next.filter(|(at, _)| *at <= end) else {
                self.clock.set(end);
                return Poll::Timeout;
            };
            self.story.borrow_mut().pop_front();
            self.clock.set(self.clock.get().max(at));
            match now {
                Says(line) => return Poll::Data(format!("{line}\n").into_bytes()),
                Ends => return Poll::Closed,
                Page(frame) => {
                    assert_eq!(self.keeper.page_on(self, PLAIN), frame, "at {at} ms");
                }
                PageWithBar(frame) => {
                    let wish = Wish { bar: true, ..PLAIN };
                    assert_eq!(self.keeper.page_on(self, wish), frame, "at {at} ms");
                }
                StockPage => {
                    let wish = Wish { stock: true, ..PLAIN };
                    assert_eq!(self.keeper.page_on(self, wish), Frame::Stock, "at {at} ms");
                }
                Refresh(frame) => {
                    let wish = Wish { refresh: true, ..PLAIN };
                    assert_eq!(self.keeper.page_on(self, wish), frame, "at {at} ms");
                }
                Expect => {
                    let now = self.now();
                    self.keeper.state().folio_expected(now, Target::Home);
                }
                ExpectSite => {
                    let now = self.now();
                    self.keeper.state().folio_expected(now, SITE);
                }
                SitePage(frame) => {
                    let wish = Wish {
                        target: SITE,
                        ..PLAIN
                    };
                    assert_eq!(self.keeper.page_on(self, wish), frame, "at {at} ms");
                }
                Mark(may) => self.keeper.toggle_on(self, SITE, may),
                AskedFor(target) => {
                    assert_eq!(self.asked_for.get(), Some(target), "at {at} ms");
                }
                ChromiumTitles | WindowAppears => self.window.set(Some(Bars::Stock)),
                WindowGoes => self.window.set(None),
                XStalls(stalled) => self.stalled.set(stalled),
                Opening => self.keeper.opening(true),
                Leaving => self.keeper.leaving(),
                Shows(bars) => assert_eq!(self.window.get(), Some(bars), "at {at} ms"),
                AskedAgain(times) => assert_eq!(self.asked_again.get(), times, "at {at} ms"),
            }
            Poll::Timeout
        }
    }

    struct Story<'a>(&'a Play);

    impl Source for Story<'_> {
        fn poll(&mut self, timeout: Duration) -> Poll {
            self.0.step(timeout)
        }
    }

    /// Plays the story to its last moment, with a browser that has been
    /// running for long.
    fn play(story: &[(u64, Now)]) -> Play {
        play_from(Some(Bars::Stock), story)
    }

    fn play_from(window: Option<Bars>, story: &[(u64, Now)]) -> Play {
        assert!(story.windows(2).all(|pair| pair[0].0 <= pair[1].0), "out of order");
        let play = Play::new(window, story);
        let last = story.last().map_or(0, |(at, _)| *at);
        let until = play.base + Duration::from_millis(last + 1);
        let again = |target| {
            play.asked_again.set(play.asked_again.get() + 1);
            play.asked_for.set(Some(target));
        };
        play.keeper.drive(&play, &mut Story(&play), &again, Some(until));
        assert!(play.story.borrow().is_empty(), "the story was not played to its end");
        play
    }

    /// A page the person asks for.
    const PLAIN: Wish = Wish {
        bar: false,
        stock: false,
        refresh: false,
        target: Target::Home,
    };
    const SITE: Target = Target::Site(2);
    const FULL: Now = Page(Frame::Full);
    const AWAY: Now = Shows(Bars::None);
    const BACK: Now = Shows(Bars::Stock);

    // ---- the table ----

    #[test]
    fn another_app_in_front_gives_the_bars_back_at_once() {
        for app in [FRONT_LIBRARY, FRONT_SETTINGS] {
            play(&[(0, FULL), (100, AWAY), (20_000, AWAY), (20_001, Says(app)), (20_002, BACK)]);
        }
    }

    #[test]
    fn leaving_through_the_kindles_own_pull_down_gives_the_bars_back() {
        play(&[
            (0, FULL),
            (9_000, PageWithBar(Frame::Bar)),
            (9_100, Shows(Bars::Status)),
            // The pull-down itself is no app; its settings are.
            (20_000, Shows(Bars::Status)),
            (20_001, Says(FRONT_SETTINGS)),
            (20_002, BACK),
            // A look-up from a book of Amazon's own library.
            (60_000, Says(FRONT_LIBRARY)),
            (70_000, Says(FRONT_READER)),
            (90_000, Says(FRONT_BROWSER)),
            (99_000, BACK),
        ]);
    }

    #[test]
    fn a_book_is_read_over_the_full_page_and_closes_onto_it() {
        let play = play(&[
            (0, FULL),
            (10_000, Opening),
            (10_050, FULL), // the answer to the tap, behind the reader
            (11_500, Says(FRONT_READER)),
            (11_600, AWAY),
            (3_600_000, AWAY),
            (3_600_010, Says(FRONT_BROWSER)),
            (3_600_900, FULL),
            (3_610_000, AWAY),
        ]);
        assert_eq!(play.keeper.state().way_back, WayBack::None, "the Kindle has used it");
    }

    #[test]
    fn a_look_up_from_inside_the_book_has_the_browsers_bars_after_three_seconds() {
        play(&[
            (0, FULL),
            (10_050, FULL),
            (11_500, Says(FRONT_READER)),
            (600_000, Says(FRONT_BROWSER)),
            (602_900, AWAY),
            (603_010, BACK),
        ]);
    }

    #[test]
    fn a_second_tap_while_the_book_opens_does_not_keep_the_bars_from_a_look_up() {
        play(&[
            (0, FULL),
            (10_050, FULL),
            (10_800, FULL), // the person taps Library on the page still showing
            (11_500, Says(FRONT_READER)),
            (600_000, Says(FRONT_BROWSER)),
            (603_010, BACK),
        ]);
    }

    #[test]
    fn a_page_counts_from_shortly_before_the_browser_is_in_front() {
        for before in [100, 1_400] {
            play(&[
                (0, Says(FRONT_LIBRARY)),
                (20_000, FULL),
                (20_000 + before, Says(FRONT_BROWSER)),
                (30_000, AWAY),
            ]);
        }
        play(&[
            (0, Says(FRONT_LIBRARY)),
            (20_000, FULL),
            (21_700, Says(FRONT_BROWSER)),
            (24_800, BACK),
        ]);
    }

    #[test]
    fn the_two_shapes_of_one_event_are_one_arrival() {
        // The second line comes 1.6 s after the page: it must not count as a
        // browser that came without one.
        play(&[
            (0, FULL),
            (1_400, Says(FRONT_BROWSER)),
            (1_600, Says(r#"appActivating 1 "com.lab126.browser" """#)),
            (10_000, AWAY),
        ]);
    }

    #[test]
    fn a_site_opened_while_folio_is_in_front_has_the_browsers_bars_after_three_seconds() {
        // The browser is told to show another address (a Wi-Fi login page):
        // it comes to the front although it is there already.
        play(&[
            (0, Says(FRONT_BROWSER)),
            (100, FULL),
            (20_000, Says(FRONT_BROWSER)),
            (22_900, AWAY),
            (23_010, BACK),
        ]);
        // The icon does the same, and brings a page.
        play(&[
            (0, Says(FRONT_BROWSER)),
            (100, FULL),
            (20_000, Says(FRONT_BROWSER)),
            (20_600, FULL),
            (40_000, AWAY),
        ]);
    }

    #[test]
    fn a_page_that_refreshes_itself_is_nobodys_arrival() {
        // Behind another app it takes nothing away and is not drawn full, and
        // a look-up that follows it is a look-up all the same.
        play(&[
            (0, FULL),
            (10_000, Says(FRONT_SETTINGS)),
            (10_001, BACK),
            (20_000, Refresh(Frame::Stock)),
            (20_001, BACK),
        ]);
        play(&[
            (0, FULL),
            (10_000, Says(FRONT_READER)),
            (60_000, Refresh(Frame::Stock)),
            (60_001, AWAY),
            (61_000, Says(FRONT_BROWSER)),
            (62_000, Refresh(Frame::Full)),
            (64_010, BACK),
        ]);
        // In front of everybody it is the page it was.
        play(&[(0, FULL), (20_000, Refresh(Frame::Full)), (30_000, AWAY)]);
    }

    #[test]
    fn a_cold_start_ends_in_full_screen_although_chromium_titles_its_window_again() {
        // After a reboot, or after the browser's own Close.
        for (page, title) in [(1_000, 1_150), (1_000, 1_700), (1_000, 3_500), (300, 900)] {
            play_from(
                None,
                &[
                    (0, Says(LOAD)),
                    (100, Says(LOAD)),
                    (200, WindowAppears),
                    (page, FULL),
                    (page + 1, Says(FRONT_BROWSER)),
                    (title, ChromiumTitles),
                    (page + 5_100, AWAY),
                    (60_000, AWAY),
                ],
            );
        }
    }

    #[test]
    fn a_page_that_comes_before_the_window_waits_for_it() {
        play_from(None, &[(0, Says(LOAD)), (100, Page(Frame::Stock)), (900, WindowAppears)]);
        // The window is there when the page asks for the third time.
        let play = Play::new(None, &[]);
        struct Late<'a>(&'a Play);
        impl World for Late<'_> {
            fn now(&self) -> Instant {
                self.0.now()
            }
            fn pause(&self, wait: Duration) {
                self.0.pause(wait);
                if self.0.clock.get() >= 200 {
                    self.0.window.set(Some(Bars::Stock));
                }
            }
            fn take(&self, bars: Bars) -> Result<Outcome, Problem> {
                self.0.take(bars)
            }
            fn give_back(&self) -> Result<Outcome, Problem> {
                self.0.give_back()
            }
        }
        assert_eq!(play.keeper.page_on(&Late(&play), PLAIN), Frame::Full);
        assert_eq!(play.window.get(), Some(Bars::None));
    }

    #[test]
    fn a_title_that_chromium_writes_after_the_person_has_left_stays() {
        play(&[
            (0, FULL),
            (100, Says(FRONT_LIBRARY)),
            (200, BACK),
            (6_000, BACK),
        ]);
    }

    #[test]
    fn bookmarks_that_cover_folio_at_a_cold_start_are_answered_once_and_folio_ends_in_front() {
        // The events and times of a real start, with a page and without one
        // before the bookmarks.
        for page_first in [true, false] {
            let page = if page_first { FULL } else { AskedAgain(0) };
            play_from(
                None,
                &[
                    (0, Expect),
                    (170, Says(LOAD)),
                    (510, Says(LOAD)),
                    (600, WindowAppears),
                    (750, Says(FRONT_BROWSER)),
                    (760, Says(r#"appActivating 1 "com.lab126.browser" """#)),
                    (840, Says(r#"appStateChange "com.lab126.KPPMainApp" "pause" 0 "KPP_HOME""#)),
                    (1_200, page),
                    (1_700, AskedAgain(0)),
                    (1_710, Says(BOOKMARKS_COME)),
                    (1_711, BACK),
                    (1_712, AskedAgain(1)),
                    (1_720, Says(r#"appActivating 1 "com.lab126.KPPMainApp" """#)),
                    (2_950, Says(FRONT_BROWSER)),
                    (3_300, FULL),
                    // The browser came to the front a second time.
                    (3_610, Says(FRONT_BROWSER)),
                    (20_000, AWAY),
                    (20_001, AskedAgain(1)),
                ],
            );
        }
    }

    #[test]
    fn bookmarks_that_a_running_browser_opens_over_folio_are_answered_once() {
        // The times of a real tap on the icon, some seconds after Close.
        for page_first in [true, false] {
            let page = if page_first { FULL } else { AskedAgain(0) };
            play(&[
                (0, FULL),
                (10_000, Leaving),
                (10_200, Says(FRONT_LIBRARY)),
                (18_000, Expect),
                (18_231, Says(FRONT_BROWSER)),
                (18_400, page),
                (18_516, Says(BOOKMARKS_COME)),
                (18_517, BACK),
                (18_518, AskedAgain(1)),
                (19_051, Says(BOOKMARKS_COME)),
                (19_800, Says(FRONT_BROWSER)),
                (20_100, FULL),
                (40_000, AWAY),
                // The person opens them now.
                (40_001, Says(BOOKMARKS_COME)),
                (60_000, AskedAgain(1)),
            ]);
        }
    }

    #[test]
    fn a_browser_that_missed_the_address_is_asked_for_folio_once_more() {
        // The events and times of a real start through the Library's icon,
        // which ended on the browser's own first page.
        let start = [
            (2_780, Says(r#"appStateChange "tech.hackerdude.shell_integration.launcher" "load" 0 """#)),
            (2_954, Says(FRONT_LAUNCHER)),
            (2_969, Says(r#"appStateChange "com.lab126.KPPMainApp" "pause" 0 "KPP_LIBRARY""#)),
            (3_100, Expect),
            (3_255, Says(LOAD)),
            (3_559, Says(LOAD)),
            (3_600, WindowAppears),
            (3_750, Says(FRONT_BROWSER)),
            (
                3_799,
                Says(r#"appStateChange "tech.hackerdude.shell_integration.launcher" "pause" 0 """#),
            ),
            (
                4_813,
                Says(r#"processExited "tech.hackerdude.shell_integration.launcher" 18652 0"#),
            ),
            (5_740, AskedAgain(0)),
            (5_760, AskedAgain(1)),
            (6_000, Says(FRONT_BROWSER)),
        ];
        let with = |rest: &[(u64, Now)]| {
            let story: Vec<(u64, Now)> = start.iter().chain(rest).copied().collect();
            play_from(None, &story);
        };
        with(&[(6_500, FULL), (30_000, AWAY), (30_001, AskedAgain(1))]);
        // The second request brings no page either: the browser is left as
        // it is.
        with(&[(8_100, BACK), (60_000, AskedAgain(1)), (60_001, BACK)]);
    }

    #[test]
    fn a_browser_closed_before_folio_came_is_not_followed_by_folio_later() {
        play_from(
            None,
            &[
                (0, Expect),
                (200, Says(LOAD)),
                (600, WindowAppears),
                (700, Says(FRONT_BROWSER)),
                // The person closes the browser's own first page, and opens
                // the browser again for something else.
                (2_000, Says(UNLOAD)),
                (2_100, Says(EXITED)),
                (2_100, WindowGoes),
                (12_000, Says(LOAD)),
                (12_400, WindowAppears),
                (12_500, Says(FRONT_BROWSER)),
                (40_000, AskedAgain(0)),
                (40_001, BACK),
            ],
        );
    }

    #[test]
    fn bars_that_are_away_wait_for_the_second_request_and_then_come_back() {
        play(&[
            (0, Says(FRONT_BROWSER)),
            (100, FULL),
            (10_000, Expect),
            (10_100, Says(FRONT_BROWSER)),
            (12_050, AskedAgain(0)),
            (12_110, AskedAgain(1)),
            (12_200, AWAY),
            // The browser does not even come to the front for it.
            (20_000, AWAY),
            (20_110, BACK),
            (60_000, AskedAgain(1)),
        ]);
    }

    #[test]
    fn a_missed_address_and_the_bookmarks_in_one_start_are_answered_once_each() {
        play_from(
            None,
            &[
                (0, Expect),
                (170, Says(LOAD)),
                (600, WindowAppears),
                (750, Says(FRONT_BROWSER)),
                (2_760, AskedAgain(1)),
                (3_000, Says(FRONT_BROWSER)),
                (3_400, FULL),
                (3_900, Says(BOOKMARKS_COME)),
                (3_901, AskedAgain(2)),
                (4_400, Says(FRONT_BROWSER)),
                // Whatever happens now, nobody asks a third time.
                (5_000, Says(BOOKMARKS_COME)),
                (6_000, Says(FRONT_BROWSER)),
                (60_000, AskedAgain(2)),
                (60_001, BACK),
            ],
        );
        // Nor when the browser ends and starts again and again.
        let mut story = vec![(0, Expect)];
        for round in 0..4 {
            let at = 1_000 + round * 4_000;
            story.extend([
                (at, Says(LOAD)),
                (at + 500, Says(FRONT_BROWSER)),
                (at + 3_000, Says(EXITED)),
            ]);
        }
        story.push((30_000, AskedAgain(1)));
        play(&story);
    }

    #[test]
    fn amazons_own_pages_in_front_change_nothing_about_a_page_that_is_still_due() {
        // The launcher or the person; the time that is left decides.
        play(&[
            (0, Expect),
            (170, Says(LOAD)),
            (750, Says(FRONT_BROWSER)),
            (1_000, Says(FRONT_LIBRARY)),
            (2_700, AskedAgain(0)),
            (2_760, AskedAgain(1)),
        ]);
    }

    #[test]
    fn the_launcher_of_the_icon_may_pass_by_before_and_after_the_browser() {
        play(&[
            (0, Says(FRONT_LIBRARY)),
            (100, Says(FRONT_LAUNCHER)),
            (200, Expect),
            (900, Says(FRONT_BROWSER)),
            (1_400, FULL),
            (3_000, Says(FRONT_LAUNCHER)),
            (3_100, Says(FRONT_BROWSER)),
            (20_000, AWAY),
            (20_001, AskedAgain(0)),
        ]);
    }

    #[test]
    fn folio_is_not_asked_for_again_when_the_person_did_something_else() {
        // The browser started by hand: nothing is expected.
        for view in [FRONT_LIBRARY, BOOKMARKS_COME] {
            play(&[
                (0, FULL),
                (10_000, Says(LOAD)),
                (11_000, Says(FRONT_BROWSER)),
                (12_000, Says(view)),
                (30_000, AskedAgain(0)),
            ]);
        }
        // Leaving for Amazon Home right after a start that brought the page.
        play(&[
            (0, Expect),
            (100, Says(LOAD)),
            (1_000, Says(FRONT_BROWSER)),
            (1_500, FULL),
            (2_500, Says(FRONT_LIBRARY)),
            (30_000, AskedAgain(0)),
        ]);
        // The bookmarks, opened by hand: later, or by a browser that runs.
        for (story_start, bookmarks) in [(LOAD, 5_200), (FRONT_LIBRARY, 2_000)] {
            play(&[
                (0, Says(story_start)),
                (1_000, Says(FRONT_BROWSER)),
                (1_100, FULL),
                (bookmarks, Says(BOOKMARKS_COME)),
                (30_000, AskedAgain(0)),
            ]);
        }
        // Close, a link or a book, all sooner.
        for tap in [Leaving, Opening] {
            play(&[
                (0, Says(LOAD)),
                (1_000, Says(FRONT_BROWSER)),
                (1_100, FULL),
                (3_000, tap),
                (3_500, Says(BOOKMARKS_COME)),
                (30_000, AskedAgain(0)),
            ]);
        }
        // Another app or a book while the page is still due, and a browser
        // that comes much later.
        for (at, line) in [(1_000, FRONT_READER), (1_000, FRONT_SETTINGS)] {
            play(&[
                (0, Expect),
                (500, Says(FRONT_BROWSER)),
                (at, Says(line)),
                (30_000, AskedAgain(0)),
            ]);
        }
        play(&[(0, Expect), (40_000, Says(FRONT_BROWSER)), (60_000, AskedAgain(0))]);
    }

    #[test]
    fn bookmarks_over_a_page_of_ours_are_answered_although_nobody_said_it_was_due() {
        // `kindled home open` could not tell the daemon.
        play(&[
            (0, Says(LOAD)),
            (750, Says(FRONT_BROWSER)),
            (1_100, FULL),
            (1_710, Says(BOOKMARKS_COME)),
            (1_712, AskedAgain(1)),
        ]);
    }

    // ---- a site inside a page of ours ----

    #[test]
    fn a_cold_start_for_a_site_that_misses_the_address_is_asked_for_that_site_again() {
        let story = [
            (0, ExpectSite),
            (170, Says(LOAD)),
            (600, WindowAppears),
            (750, Says(FRONT_BROWSER)),
            (2_740, AskedAgain(0)),
            (2_760, AskedAgain(1)),
            (2_761, AskedFor(SITE)),
            (3_000, Says(FRONT_BROWSER)),
        ];
        let with = |rest: &[(u64, Now)]| {
            let story: Vec<(u64, Now)> = story.iter().chain(rest).copied().collect();
            play_from(None, &story);
        };
        with(&[
            (3_500, SitePage(Frame::Full)),
            (30_000, AWAY),
            (30_001, AskedAgain(1)),
        ]);
        // Nothing comes: once is enough, and the browser keeps its bars.
        with(&[(30_000, AskedAgain(1)), (30_001, BACK)]);
    }

    #[test]
    fn bookmarks_over_a_site_are_answered_with_the_site_before_and_after_its_page() {
        for page in [SitePage(Frame::Full), AskedAgain(0)] {
            play_from(
                None,
                &[
                    (0, ExpectSite),
                    (170, Says(LOAD)),
                    (600, WindowAppears),
                    (750, Says(FRONT_BROWSER)),
                    (1_200, page),
                    (1_710, Says(BOOKMARKS_COME)),
                    (1_711, BACK),
                    (1_712, AskedAgain(1)),
                    (1_713, AskedFor(SITE)),
                    (2_950, Says(FRONT_BROWSER)),
                    (3_300, SitePage(Frame::Full)),
                    (20_000, AWAY),
                    (20_001, AskedAgain(1)),
                ],
            );
        }
    }

    #[test]
    fn a_browser_that_opens_its_last_page_of_ours_instead_is_asked_for_the_right_one() {
        // Folio Home where the site was asked for, and the other way round.
        for (expect, shown, target, right) in [
            (ExpectSite, FULL, SITE, SitePage(Frame::Full)),
            (Expect, SitePage(Frame::Full), Target::Home, FULL),
        ] {
            let start = [
                (0, expect),
                (170, Says(LOAD)),
                (600, WindowAppears),
                (750, Says(FRONT_BROWSER)),
                (1_200, shown),
                (2_760, AskedAgain(1)),
                (2_761, AskedFor(target)),
                (3_000, Says(FRONT_BROWSER)),
            ];
            let with = |rest: &[(u64, Now)]| {
                let story: Vec<(u64, Now)> = start.iter().chain(rest).copied().collect();
                play_from(None, &story);
            };
            with(&[(3_500, right), (30_000, AWAY), (30_001, AskedAgain(1))]);
            // The same page again: it is ours, and stays as it is.
            with(&[(3_500, shown), (30_000, AWAY), (30_001, AskedAgain(1))]);
        }
    }

    #[test]
    fn the_mark_on_a_site_gives_the_bars_back_and_takes_them_away_again() {
        play(&[
            (0, SitePage(Frame::Full)),
            (10_000, Mark(true)),
            (10_001, BACK),
            // It is the person's wish: nothing takes them away behind it.
            (60_000, BACK),
            (60_001, Mark(true)),
            (60_002, AWAY),
            // The title Chromium may write is looked at as after a page.
            (60_100, ChromiumTitles),
            (60_400, AWAY),
            (90_000, AWAY),
        ]);
    }

    #[test]
    fn the_mark_only_gives_the_bars_back_while_they_may_not_be_away() {
        play(&[
            (0, SitePage(Frame::Full)),
            (10_000, Mark(false)),
            (10_001, BACK),
            (20_000, Mark(false)),
            (20_001, BACK),
            // The device stands still no more.
            (30_000, Mark(true)),
            (30_001, AWAY),
        ]);
        // Nobody listens to the events, or the daemon stops.
        for stopped in [false, true] {
            let play = play(&[(0, SitePage(Frame::Full)), (10_000, Mark(true))]);
            play.keeper.state().listening = stopped;
            play.keeper.state().stopped = stopped;
            play.keeper.toggle_on(&play, SITE, true);
            assert_eq!(play.window.get(), Some(Bars::Stock), "stopped: {stopped}");
        }
        // A moment ago the X server did not answer.
        play(&[
            (0, SitePage(Frame::Full)),
            (10_000, XStalls(true)),
            (10_001, Mark(true)),
            (10_002, AWAY),
            (11_000, XStalls(false)),
            (11_001, Mark(true)),
            (11_002, BACK),
            (12_000, Mark(true)),
            (12_001, BACK),
        ]);
    }

    #[test]
    fn a_site_left_through_the_settings_comes_back_with_its_bars_and_the_mark_takes_them_away() {
        play(&[
            (0, SitePage(Frame::Full)),
            (10_000, Says(FRONT_SETTINGS)),
            (10_001, BACK),
            (40_000, Says(FRONT_BROWSER)),
            (40_500, BACK),
            // Within the three seconds in which a page is waited for: the
            // touch says that the page is there.
            (41_000, Mark(true)),
            (41_001, AWAY),
            (60_000, AWAY),
            (60_001, Says(FRONT_LIBRARY)),
            (60_002, BACK),
        ]);
    }

    #[test]
    fn a_tap_on_the_mark_that_arrives_behind_another_app_leaves_the_bars() {
        play(&[
            (0, SitePage(Frame::Full)),
            (10_000, Mark(true)),
            (10_001, BACK),
            (20_000, Says(FRONT_SETTINGS)),
            (20_500, Mark(true)),
            (20_501, BACK),
            (40_000, Says(FRONT_BROWSER)),
            (41_000, Mark(true)),
            (41_001, AWAY),
        ]);
    }

    #[test]
    fn after_a_book_folio_home_is_expected_and_not_the_site_from_before() {
        play(&[
            (0, SitePage(Frame::Full)),
            (10_000, FULL),
            (20_000, Opening),
            (22_000, Says(FRONT_READER)),
            (600_000, Says(FRONT_LIBRARY)),
            (601_000, Expect),
            (601_500, Says(FRONT_BROWSER)),
            (603_510, AskedAgain(1)),
            (603_511, AskedFor(Target::Home)),
        ]);
    }

    #[test]
    fn a_stalled_x_server_gets_no_more_pages_but_gives_the_bars_back_when_it_answers() {
        // The page before was full; the next one meets the stall.
        let play = play(&[
            (0, FULL),
            (10_000, XStalls(true)),
            (10_001, Page(Frame::Stock)),
            (10_002, AWAY),
            (12_500, AWAY),
            (15_000, XStalls(false)),
            (17_100, BACK),
            // Pages do not try for a minute after the last failure (14 s),
            // and nothing is owed any more.
            (30_000, Page(Frame::Stock)),
            (30_001, BACK),
            (74_100, FULL),
            (74_200, AWAY),
        ]);
        let asked: Vec<u64> = play
            .conversations
            .borrow()
            .iter()
            .copied()
            .filter(|at| (10_001..74_000).contains(at))
            .collect();
        assert_eq!(asked, vec![10_001, 12_001, 14_001, 16_001]);
    }

    #[test]
    fn bars_that_could_not_be_given_back_are_tried_again_every_two_seconds() {
        // Another app came to the front while X stood still.
        play(&[
            (0, FULL),
            (20_000, XStalls(true)),
            (20_001, Says(FRONT_LIBRARY)),
            (25_000, AWAY),
            (25_001, XStalls(false)),
            (27_100, BACK),
        ]);
        // The stall meets one of the looks after a page.
        play(&[
            (0, FULL),
            (400, XStalls(true)),
            (900, AWAY),
            (901, XStalls(false)),
            (3_000, BACK),
        ]);
    }

    #[test]
    fn the_end_of_the_browser_leaves_nothing_to_do_and_its_next_start_begins_afresh() {
        for end in [UNLOAD, EXITED] {
            let play = play(&[
                (0, FULL),
                (9_000, Says(end)),
                (9_010, WindowGoes),
                (20_000, Says(LOAD)),
                (20_100, WindowAppears),
                (20_900, Says(FRONT_BROWSER)),
                (30_000, BACK), // it shows some other site
            ]);
            assert!(
                play.conversations.borrow().iter().all(|at| *at < 9_000),
                "nothing was asked of X: {:?}",
                play.conversations.borrow()
            );
        }
    }

    #[test]
    fn a_wake_after_sleep_changes_nothing() {
        // appmgrd says nothing, and X is not asked for anything either.
        let play = play(&[(0, FULL), (28_800_000, AWAY)]);
        assert!(play.conversations.borrow().iter().all(|at| *at <= 5_000));
    }

    #[test]
    fn a_device_that_is_paused_gets_the_bars_back_with_its_next_page() {
        play(&[(0, FULL), (400, StockPage), (401, BACK), (9_000, BACK), (9_001, FULL), (9_002, AWAY)]);
    }

    #[test]
    fn while_the_events_are_not_heard_no_page_is_full_and_the_bars_are_back() {
        let play = play(&[(0, FULL), (20_000, AWAY), (20_001, Ends)]);
        play.keeper.deaf(&play);
        assert_eq!(play.window.get(), Some(Bars::Stock));
        assert_eq!(play.keeper.page_on(&play, PLAIN), Frame::Stock);
        play.keeper.hears();
        assert_eq!(play.keeper.page_on(&play, PLAIN), Frame::Full);
    }

    #[test]
    fn after_the_stop_no_page_takes_the_bars_away_again() {
        let play = play(&[(0, FULL)]);
        play.keeper.state().stopped = true;
        assert_eq!(play.keeper.page_on(&play, PLAIN), Frame::Stock);
        assert_eq!(play.window.get(), Some(Bars::Stock));
    }

    #[test]
    fn a_title_that_is_not_ours_does_not_count_as_the_end_of_a_trouble() {
        // `Already` comes from a window with a title screen.rs does not know,
        // too: only a written title says that it works again.
        let mut state = State::new();
        state.trouble = Some("the browser's window has an unknown title".into());
        let play = play(&[]);
        state.give_back(&play);
        assert!(state.trouble.is_some());
        play.window.set(Some(Bars::None));
        state.give_back(&play);
        assert_eq!(state.trouble, None);
    }

    // ---- the thread and its child ----

    use crate::screen::fake::FakeX;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        for _ in 0..500 {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("not within 5 s: {what}");
    }

    /// A stand-in for `lipc-wait-event` that prints what is put into `says`
    /// and ends when `ends` exists.
    struct FakeChild {
        dir: PathBuf,
    }

    impl FakeChild {
        fn new(tag: &str) -> FakeChild {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("kindled-bars-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let at = dir.display();
            let script = dir.join("lipc-wait-event");
            fs::write(
                &script,
                format!(
                    "#!/bin/sh\necho $$ >> '{at}/pids'\nwhile [ ! -e '{at}/ends' ]; do\n\
                     if mv '{at}/says' '{at}/said' 2>/dev/null; then cat '{at}/said'; fi\n\
                     sleep 0.02\ndone\nrm '{at}/ends'\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            FakeChild { dir }
        }

        fn spawn(&self) -> Option<Child> {
            // A just-written script can briefly be "text file busy" when
            // another test forks at the same moment.
            (0..40).find_map(|_| {
                lipc::spawn_wait_event(&self.dir.join("lipc-wait-event").display().to_string(), 60)
                    .or_else(|| {
                        std::thread::sleep(Duration::from_millis(25));
                        None
                    })
            })
        }

        fn says(&self, line: &str) {
            // Whole or not at all: the script takes the file away by its name.
            fs::write(self.dir.join("draft"), format!("{line}\n")).unwrap();
            fs::rename(self.dir.join("draft"), self.dir.join("says")).unwrap();
        }

        fn ends(&self) {
            fs::write(self.dir.join("ends"), b"").unwrap();
        }

        fn started(&self) -> Vec<i32> {
            fs::read_to_string(self.dir.join("pids"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.parse().ok())
                .collect()
        }
    }

    impl Drop for FakeChild {
        fn drop(&mut self) {
            for pid in self.started() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Ends the thread however the test ends: a scope waits for its threads.
    struct StopAtEnd<'a>(&'a BarKeeper);

    impl Drop for StopAtEnd<'_> {
        fn drop(&mut self) {
            self.0.state().stopped = true;
            self.0.wake();
        }
    }

    #[test]
    fn the_events_of_the_child_reach_the_screen_and_a_child_that_dies_is_replaced() {
        let x = FakeX::with_browser();
        let mut config = Config::defaults(
            "http://h:1",
            std::path::Path::new("/x"),
            std::path::Path::new("/x/d"),
        );
        (config.home, config.lipc, config.fullscreen) = (true, true, true);
        config.x_socket = x.socket();
        let child = FakeChild::new("thread");
        let keeper = BarKeeper::new();
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        theirs.set_nonblocking(true).unwrap();
        keeper.wake.set(ours).unwrap();
        // Nobody listens yet: the page is the browser's own size.
        assert_eq!(keeper.page(&config, PLAIN), Frame::Stock);

        let over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                run(
                    &keeper,
                    &config,
                    &theirs,
                    &|| child.spawn(),
                    &|_| {},
                    Duration::from_millis(300),
                );
                over.store(true, Ordering::SeqCst);
            });
            let _stop = StopAtEnd(&keeper);
            wait_until("the first child", || keeper.state().listening);
            assert_eq!(keeper.page(&config, PLAIN), Frame::Full);
            // The look after the page needs no event: the page woke the thread.
            x.set_title("L:A_N:application_PC:TS_ID:com.lab126.browser_WT:true");
            wait_until("the title is looked at again", || x.shown() == Some(Bars::None));
            child.says(FRONT_SETTINGS);
            wait_until("the bars after an event", || x.shown() == Some(Bars::Stock));

            assert_eq!(keeper.page(&config, PLAIN), Frame::Full);
            child.ends();
            wait_until("the bars after the end of the child", || {
                x.shown() == Some(Bars::Stock)
            });
            wait_until("the second child", || {
                child.started().len() == 2 && keeper.state().listening
            });
            assert_eq!(keeper.page(&config, PLAIN), Frame::Full);

            // The daemon stops: the bars are back, the thread and its child end.
            assert!(!keeper.stop(&config));
            assert_eq!(x.shown(), Some(Bars::Stock));
            wait_until("the end of the thread", || over.load(Ordering::SeqCst));
            for pid in child.started() {
                assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "child {pid} lives on");
            }
        });
    }
}
