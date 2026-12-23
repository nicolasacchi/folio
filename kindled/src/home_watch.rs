//! Auto-return: when a book opened from Folio Home is closed, put the
//! browser back on Folio Home.
//!
//! Three layers, from the safest to the least:
//!   * `parse_line` and `step` are pure. `step` is the whole decision, as a
//!     table (see the spec, 7.2), and is the only place that can say
//!     `ReturnHome`.
//!   * `drive` runs the table over an event source with real deadlines.
//!   * `arm` / `disarm` own the one watcher thread and the `lipc-wait-event`
//!     child it reads.
//!
//! Defensive by construction: armed only by our own `/open`; the Library
//! pass-through before the reader starts (`KPPMainApp` ~0.8 s ahead of
//! `booklet.reader`) is ignored; any other app taking over, a reader that
//! never starts, a 12 h cap, an event stream that ends, and every unknown
//! situation disarm instead of acting; `activeApp` confirms before acting;
//! one return per open (`Done` is absorbing). The close-book event sequence
//! itself was NOT captured on the Paperwhite 12: the staged rollout confirms
//! it before HOME_RETURN is trusted (runbook, Folio Home stage).
//!
//! Full screen (FULLSCREEN=1): while a book opened from Folio Home is being
//! read, the browser behind it keeps the whole screen, and this thread is the
//! one that ends that. When the browser comes back by itself and asks for a
//! Folio page, nothing changes; when it asks for none (a look-up from inside
//! the book opened another site), or the watch ends without a return, the
//! browser gets its bars back.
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
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::{home, lipc, signals};

/// The reader must reach the foreground within this long of `/open`.
pub const START_TIMEOUT: Duration = Duration::from_secs(20);
/// After the Library comes back, wait this long for the reader to reclaim the
/// screen (a pass-through before another book) before asking `activeApp`.
pub const SETTLE: Duration = Duration::from_millis(1500);
/// Longest a watch lives: 12 h of awake time.
pub const READ_CAP: Duration = Duration::from_secs(12 * 60 * 60);
/// Full screen: how long after the browser came back by itself a Folio page
/// may take to be asked for.
#[cfg(not(test))]
const PAGE_WAIT: Duration = Duration::from_secs(3);
#[cfg(test)]
const PAGE_WAIT: Duration = Duration::from_millis(400);
/// Why a watch stops when the browser is in front again without our doing.
const CAME_BACK: &str = "the browser came back by itself";
/// Longest line the parser looks at.
const MAX_LINE: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum App {
    Reader,
    Kpp,
    Browser,
    Other,
}

impl App {
    pub fn from_name(name: &str) -> App {
        match name.trim().trim_matches('"') {
            lipc::APP_READER => App::Reader,
            lipc::APP_KPP => App::Kpp,
            lipc::APP_BROWSER => App::Browser,
            _ => App::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// An app finished coming to the foreground.
    Foreground(App),
    /// The current state's timer ran out.
    Deadline,
    /// The answer of the `activeApp` confirmation.
    ActiveApp(Option<App>),
    /// The event stream ended (child exit, `-s` cap, kill).
    Closed,
}

/// One line of `lipc-wait-event -m` output as an event, or `None` for
/// everything we do not act on. Exactly two shapes count (a timestamp token
/// from `-t` in front is tolerated):
///   `appActivating 1 "<app>" ...`
///   `appStateChange "<app>" "go" 1 ...`
/// In the captured open sequence both always arrive as a pair, so treating
/// each as the same idempotent event works when a firmware emits only one.
pub fn parse_line(line: &str) -> Option<Event> {
    if line.len() > MAX_LINE {
        return None;
    }
    let tokens: Vec<&str> = line.split_ascii_whitespace().collect();
    let start = tokens
        .iter()
        .take(3)
        .position(|token| matches!(*token, "appActivating" | "appStateChange"))?;
    let rest = tokens.get(start..)?;
    match rest {
        ["appActivating", "1", app, ..] => Some(Event::Foreground(App::from_name(app))),
        ["appStateChange", app, state, "1", ..] if state.trim_matches('"') == "go" => {
            Some(Event::Foreground(App::from_name(app)))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    WaitReader,
    Reading,
    Settling,
    Confirming,
    /// The start deadline ran out without a `Foreground(Reader)`: the watcher
    /// may simply have subscribed after the reader was already up, so ask
    /// `activeApp` before giving up.
    StartCheck,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    StartTimer(Duration),
    AskActiveApp,
    ReturnHome,
    Stop(&'static str),
}

/// The decision table. `ReturnHome` appears only on the path
/// WaitReader -> Reading -> Settling -> Confirming -> Done, which needs a
/// `Foreground(Reader)`, a later `Foreground(Kpp)`, a quiet SETTLE and an
/// `activeApp` that still says the Library.
pub fn step(state: State, event: &Event) -> (State, Action) {
    use Action::{AskActiveApp, ReturnHome, StartTimer, Stop};
    use State::{Confirming, Done, Reading, Settling, StartCheck, WaitReader};
    match (state, event) {
        // 21: absorbing.
        (Done, _) => (Done, Action::None),
        // 20
        (_, Event::Closed) => (Done, Stop("event stream ended")),

        // 1-5
        (WaitReader, Event::Foreground(App::Kpp)) => (WaitReader, Action::None),
        (WaitReader, Event::Foreground(App::Browser)) => (WaitReader, Action::None),
        (WaitReader, Event::Foreground(App::Reader)) => (Reading, StartTimer(READ_CAP)),
        (WaitReader, Event::Foreground(App::Other)) => (
            Done,
            Stop("another app took over before the reader started"),
        ),
        (WaitReader, Event::Deadline) => (StartCheck, AskActiveApp),

        // 23-26: the late-subscription check. A reader that is already the
        // active app means the events were missed, not that nothing started;
        // the close is then seen the usual way.
        (StartCheck, Event::ActiveApp(Some(App::Reader))) => (Reading, StartTimer(READ_CAP)),
        (StartCheck, Event::ActiveApp(_)) => (Done, Stop("the reader did not start")),
        (StartCheck, Event::Foreground(App::Reader)) => (Reading, StartTimer(READ_CAP)),
        (StartCheck, Event::Foreground(_)) => (StartCheck, Action::None),

        // 6-10
        (Reading, Event::Foreground(App::Reader)) => (Reading, Action::None),
        (Reading, Event::Foreground(App::Kpp)) => (Settling, StartTimer(SETTLE)),
        (Reading, Event::Foreground(App::Browser)) => (Done, Stop(CAME_BACK)),
        (Reading, Event::Foreground(App::Other)) => (Done, Stop("another app took over")),
        (Reading, Event::Deadline) => (Done, Stop("12 h cap")),

        // 11-15
        (Settling, Event::Foreground(App::Kpp)) => (Settling, Action::None),
        (Settling, Event::Foreground(App::Reader)) => (Reading, StartTimer(READ_CAP)),
        (Settling, Event::Foreground(App::Browser)) => (Done, Stop(CAME_BACK)),
        (Settling, Event::Foreground(App::Other)) => (Done, Stop("another app took over")),
        (Settling, Event::Deadline) => (Confirming, AskActiveApp),

        // 16-19
        (Confirming, Event::ActiveApp(Some(App::Kpp))) => (Done, ReturnHome),
        (Confirming, Event::ActiveApp(Some(App::Reader))) => (Reading, StartTimer(READ_CAP)),
        (Confirming, Event::ActiveApp(_)) => (Done, Stop("active app is not the Library")),
        (Confirming, Event::Foreground(_)) => (Confirming, Action::None),

        // 22: anything else (an ActiveApp outside Confirming, a Deadline in
        // Confirming) changes nothing.
        (other, _) => (other, Action::None),
    }
}

// ---- the driver ------------------------------------------------------------------

/// How an event source answered.
#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    Data(Vec<u8>),
    Timeout,
    Closed,
}

pub trait Source {
    /// Waits at most `timeout` for output.
    fn poll(&mut self, timeout: Duration) -> Poll;
}

/// `poll(2)` + `read(2)` on a descriptor (the child's stdout). No periodic
/// wakeup: the wait is the next deadline, or a kill/exit of the child.
pub struct FdSource {
    fd: RawFd,
}

impl FdSource {
    pub fn new(fd: RawFd) -> FdSource {
        FdSource { fd }
    }
}

impl Source for FdSource {
    fn poll(&mut self, timeout: Duration) -> Poll {
        let millis = timeout.as_millis().saturating_add(1).min(i32::MAX as u128) as libc::c_int;
        let mut watched = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut watched, 1, millis) };
        if ready < 0 {
            // EINTR and friends: the caller's loop looks at the clock.
            return Poll::Timeout;
        }
        if ready == 0 {
            return Poll::Timeout;
        }
        let mut buffer = [0u8; 4096];
        let read = unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        match read {
            n if n > 0 => Poll::Data(buffer.get(..n as usize).unwrap_or_default().to_vec()),
            0 => Poll::Closed,
            _ => {
                let error = std::io::Error::last_os_error();
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    Poll::Timeout
                } else {
                    Poll::Closed
                }
            }
        }
    }
}

/// Splits a byte stream into lines. A line longer than the cap is dropped
/// whole, up to its newline.
#[derive(Debug, Default)]
pub struct LineBuf {
    carry: Vec<u8>,
    skipping: bool,
}

impl LineBuf {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for byte in bytes {
            if *byte == b'\n' {
                if !self.skipping {
                    lines.push(String::from_utf8_lossy(&self.carry).into_owned());
                }
                self.carry.clear();
                self.skipping = false;
            } else if !self.skipping {
                if self.carry.len() >= MAX_LINE {
                    self.carry.clear();
                    self.skipping = true;
                } else {
                    self.carry.push(*byte);
                }
            }
        }
        lines
    }
}

/// Timers, injectable so tests need not wait seconds.
#[derive(Debug, Clone, Copy)]
pub struct Timers {
    pub start: Duration,
    pub settle: Duration,
    pub cap: Duration,
}

impl Timers {
    pub const REAL: Timers = Timers {
        start: START_TIMEOUT,
        settle: SETTLE,
        cap: READ_CAP,
    };

    fn scaled(&self, wanted: Duration) -> Duration {
        if wanted == SETTLE {
            self.settle
        } else if wanted == READ_CAP {
            self.cap
        } else {
            wanted
        }
    }
}

/// What the world offers the driver.
pub struct Hooks<'a> {
    /// `lipc-get-prop ... activeApp`, mapped.
    pub ask_active: &'a dyn Fn() -> Option<App>,
    /// Put the browser back on Folio Home (does its own gate check and logs).
    pub go_home: &'a dyn Fn(),
    /// The watch was superseded or the daemon is stopping.
    pub cancelled: &'a dyn Fn() -> bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// `go_home` was called (once).
    Returned,
    Stopped(&'static str),
    Cancelled,
}

/// `Instant::now() + d`, never panicking on overflow.
fn after(d: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(d).unwrap_or(now)
}

/// Runs the table over `source` until it reaches `Done`.
pub fn drive(source: &mut dyn Source, hooks: &Hooks, timers: Timers) -> Outcome {
    let mut state = State::WaitReader;
    let mut deadline = after(timers.start);
    let mut lines = LineBuf::default();
    let mut queue: VecDeque<Event> = VecDeque::new();
    loop {
        if (hooks.cancelled)() {
            return Outcome::Cancelled;
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        match source.poll(wait) {
            Poll::Data(bytes) => {
                for line in lines.push(&bytes) {
                    queue.extend(parse_line(&line));
                }
            }
            Poll::Timeout => {
                if Instant::now() >= deadline {
                    queue.push_back(Event::Deadline);
                }
            }
            Poll::Closed => {
                // The end of the stream we ended ourselves (superseded, shut
                // down) is not news.
                if (hooks.cancelled)() {
                    return Outcome::Cancelled;
                }
                queue.push_back(Event::Closed);
            }
        }
        while let Some(event) = queue.pop_front() {
            let (next, action) = step(state, &event);
            state = next;
            match action {
                Action::None => {}
                Action::StartTimer(wanted) => deadline = after(timers.scaled(wanted)),
                Action::AskActiveApp => queue.push_back(Event::ActiveApp((hooks.ask_active)())),
                Action::ReturnHome => {
                    if (hooks.cancelled)() {
                        return Outcome::Cancelled;
                    }
                    (hooks.go_home)();
                    return Outcome::Returned;
                }
                Action::Stop(why) => return Outcome::Stopped(why),
            }
        }
        // `Done` is only ever reached together with Return or Stop above.
        if state == State::Done {
            return Outcome::Stopped("finished");
        }
    }
}

// ---- the one watcher -------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Watch {
    generation: u64,
    /// The `lipc-wait-event` child, 0 until the thread has spawned it.
    child_pid: i32,
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);
static WATCH_GENERATION: AtomicU64 = AtomicU64::new(0);

fn slot() -> std::sync::MutexGuard<'static, Option<Watch>> {
    match WATCH.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn terminate(pid: i32) {
    if pid > 1 {
        // SIGTERM only; the owning thread reaps. A zombie that has not been
        // reaped yet cannot be mistaken for another process.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

/// Is a watch armed right now?
pub fn is_armed() -> bool {
    slot().is_some()
}

/// Starts watching for the close of the book that `/open` just launched. At
/// most one watcher exists: arming again ends the previous one. Not armed at
/// all when HOME_RETURN=0 or LIPC=0.
pub fn arm(config: &Config, home_url: String) {
    arm_with(config, home_url, real_spawn);
}

/// How the watcher starts its event reader (injectable for tests).
pub type Spawn = fn(&Config) -> Option<std::process::Child>;

fn real_spawn(config: &Config) -> Option<std::process::Child> {
    lipc::wait_app_events(config, READ_CAP.as_secs())
}

pub fn arm_with(config: &Config, home_url: String, spawn: Spawn) {
    if !config.home_return || !config.lipc {
        return;
    }
    let opened = home::page_in_front();
    let generation = {
        let mut guard = slot();
        if let Some(old) = guard.take() {
            WATCH_GENERATION.fetch_add(1, Ordering::SeqCst);
            terminate(old.child_pid);
        }
        let generation = WATCH_GENERATION
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        *guard = Some(Watch {
            generation,
            child_pid: 0,
        });
        generation
    };
    let watched = config.clone();
    let spawned = std::thread::Builder::new()
        .name("home-watch".into())
        .stack_size(256 * 1024)
        .spawn(move || run(&watched, &home_url, generation, opened, spawn));
    if let Err(error) = spawned {
        logln!("home: auto-return unavailable (cannot start the watcher: {error})");
        release(generation);
        home::bars_back_unless_asked(config, opened, Duration::ZERO);
    }
}

/// Ends the watcher, if any (a local PAUSE, a server pause, a shutdown).
pub fn disarm(why: &str) {
    // The kill stays inside the lock, like in `arm`: the owning thread only
    // reaps after it has left the slot, so the pid cannot have been reused.
    let ended = {
        let mut guard = slot();
        match guard.take() {
            Some(old) => {
                WATCH_GENERATION.fetch_add(1, Ordering::SeqCst);
                terminate(old.child_pid);
                true
            }
            None => false,
        }
    };
    if ended {
        logln!("home: auto-return disarmed ({why})");
    }
}

fn current(generation: u64) -> bool {
    slot().is_some_and(|watch| watch.generation == generation)
}

/// What a watch leaves to be done about the browser's bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The browser was sent to Folio Home: that page keeps the full screen.
    SentHome,
    /// The browser is in front and shows Folio, or another site.
    CameBack,
    /// Nobody watches any more, and no return was seen.
    Unseen,
}

/// The watcher thread. `opened` is what `home::page_in_front` said when the
/// book was tapped: a Folio page asked for since then (a newer watch begins
/// with one) decides about the bars, not this watch.
fn run(config: &Config, home_url: &str, generation: u64, opened: u64, spawn: Spawn) {
    let wait = match watch(config, home_url, generation, spawn) {
        Ending::SentHome => return,
        Ending::CameBack => PAGE_WAIT,
        Ending::Unseen => Duration::ZERO,
    };
    home::bars_back_unless_asked(config, opened, wait);
}

/// Reads the events of one book until its watch is over; the slot is free
/// and the child is gone when this returns.
fn watch(config: &Config, home_url: &str, generation: u64, spawn: Spawn) -> Ending {
    let Some(mut child) = spawn(config) else {
        logln!("home: auto-return unavailable (lipc-wait-event did not start)");
        release(generation);
        return Ending::Unseen;
    };
    // Publish the pid, unless we were superseded while spawning.
    {
        let mut guard = slot();
        match guard.as_mut() {
            Some(watch) if watch.generation == generation => watch.child_pid = child.id() as i32,
            _ => {
                drop(guard);
                let _ = child.kill();
                let _ = child.wait();
                return Ending::Unseen;
            }
        }
    }
    let Some(stdout) = child.stdout.take() else {
        release(generation);
        let _ = child.kill();
        let _ = child.wait();
        return Ending::Unseen;
    };
    let mut source = FdSource::new(stdout.as_raw_fd());
    let ask = || lipc::active_app(config).map(|name| App::from_name(&name));
    let sent_home = std::cell::Cell::new(false);
    let go = || {
        if !current(generation) {
            return;
        }
        match home::lipc_gate(config) {
            Ok(()) => {
                if lipc::open_browser(config, home_url) {
                    sent_home.set(true);
                    logln!("home: book closed \u{2014} back to Folio Home");
                } else {
                    logln!(
                        "home: book closed, but the Kindle did not accept the request to go back"
                    );
                }
            }
            Err(gate) => logln!("home: book closed, not returning ({gate:?})"),
        }
    };
    let cancelled = || signals::stopping() || !current(generation);
    let hooks = Hooks {
        ask_active: &ask,
        go_home: &go,
        cancelled: &cancelled,
    };
    let outcome = drive(&mut source, &hooks, Timers::REAL);
    let ending = match outcome {
        // The Kindle may have refused the return, or the device stands still.
        Outcome::Returned if sent_home.get() => Ending::SentHome,
        Outcome::Returned | Outcome::Cancelled => Ending::Unseen,
        Outcome::Stopped(why) => {
            logln!("home: auto-return off for this book ({why})");
            if why == CAME_BACK {
                Ending::CameBack
            } else {
                Ending::Unseen
            }
        }
    };
    // Leave the slot first, then end and reap the child: nobody signals a
    // pid after this point.
    release(generation);
    let _ = child.kill();
    let _ = child.wait();
    ending
}

/// Clears the slot when it still belongs to `generation`.
fn release(generation: u64) {
    let mut guard = slot();
    if guard.is_some_and(|watch| watch.generation == generation) {
        *guard = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::fs;

    /// The real capture from the brief (opening a book from the browser, then
    /// the browser started again), one line per event.
    const CAPTURE: &str = r#"appStarted "com.lab126.KPPMainApp" "KPP_LIBRARY"
appStateChange "com.lab126.KPPMainApp" "go" 1 "KPP_LIBRARY"
appActivating 1 "com.lab126.KPPMainApp" ""
appStateChange "com.lab126.browser" "pause" 0 ""
historyChange "app://com.lab126.KPPMainApp?view=KPP_HOME" "app://com.lab126.KPPMainApp?view=KPP_LIBRARY" "KPP_HOME" "KPP_LIBRARY" 0 0
appStateChange "com.lab126.browser" "pause" 1 ""
appPaused "com.lab126.browser"
appStateChange "com.lab126.booklet.reader" "go" 0 ""
appActivating 0 "com.lab126.booklet.reader" ""
appStarted "com.lab126.booklet.reader" ""
appStateChange "com.lab126.booklet.reader" "go" 1 ""
appActivating 1 "com.lab126.booklet.reader" ""
appStateChange "com.lab126.KPPMainApp" "pause" 0 "KPP_LIBRARY"
appPaused "com.lab126.KPPMainApp"
appStateChange "com.lab126.browser" "go" 0 ""
appActivating 0 "com.lab126.browser" ""
appStarted "com.lab126.browser" ""
appStateChange "com.lab126.booklet.reader" "pause" 0 ""
appPaused "com.lab126.booklet.reader""#;

    fn fg(app: App) -> Event {
        Event::Foreground(app)
    }

    #[test]
    fn the_capture_parses_to_exactly_the_foreground_events() {
        let events: Vec<(usize, Event)> = CAPTURE
            .lines()
            .enumerate()
            .filter_map(|(index, line)| parse_line(line).map(|event| (index, event)))
            .collect();
        assert_eq!(
            events,
            vec![
                (1, fg(App::Kpp)),     // appStateChange KPPMainApp go 1
                (2, fg(App::Kpp)),     // appActivating 1 KPPMainApp
                (10, fg(App::Reader)), // go 1
                (11, fg(App::Reader)), // appActivating 1
            ]
        );
        // The same lines with a -t style timestamp in front.
        for prefix in ["1766241120.5", "[12:00:01]", "1766241120"] {
            let stamped: Vec<Event> = CAPTURE
                .lines()
                .filter_map(|line| parse_line(&format!("{prefix} {line}")))
                .collect();
            assert_eq!(stamped.len(), 4, "{prefix}");
        }
    }

    #[test]
    fn everything_else_is_not_an_event() {
        for line in [
            "",
            "garbage",
            "appActivating",
            "appActivating 1",
            "appActivating 0 \"com.lab126.booklet.reader\" \"\"",
            "appActivating x \"com.lab126.booklet.reader\"",
            "appStateChange \"com.lab126.booklet.reader\" \"go\" 0 \"\"",
            "appStateChange \"com.lab126.booklet.reader\" \"pause\" 1 \"\"",
            "appStateChange \"com.lab126.booklet.reader\" \"go\"",
            "appStarted \"com.lab126.booklet.reader\" \"\"",
            "appPaused \"com.lab126.browser\"",
            "historyChange \"a\" \"b\" \"c\" \"d\" 0 0",
            "a b c appActivating 1 \"com.lab126.booklet.reader\"", // too far in
            "foo appActivating 1",
        ] {
            assert_eq!(parse_line(line), None, "{line:?}");
        }
        let long = format!("appActivating 1 \"{}\"", "a".repeat(600));
        assert_eq!(parse_line(&long), None);
        // Other apps map to Other.
        assert_eq!(
            parse_line("appActivating 1 \"com.lab126.something\" \"\""),
            Some(fg(App::Other))
        );
        assert_eq!(parse_line("appActivating 1 \"\""), Some(fg(App::Other)));
    }

    #[test]
    fn lines_are_split_carried_and_capped() {
        let mut buf = LineBuf::default();
        assert!(buf.push(b"appActiv").is_empty());
        assert_eq!(
            buf.push(b"ating 1 x\nsecond\nthi"),
            vec!["appActivating 1 x", "second"]
        );
        assert_eq!(buf.push(b"rd\n"), vec!["third"]);
        // A line over the cap is dropped whole, the next one survives.
        let mut buf = LineBuf::default();
        let mut long = vec![b'x'; 5000];
        long.extend_from_slice(b"\nok\n");
        assert_eq!(buf.push(&long), vec!["ok"]);
        // Byte by byte gives the same lines.
        let mut buf = LineBuf::default();
        let lines: Vec<String> = b"a\nb\n".iter().flat_map(|b| buf.push(&[*b])).collect();
        assert_eq!(lines, vec!["a", "b"]);
    }

    // ---- the table, one test per row ----

    use Action as A;
    use State::{Confirming, Done, Reading, Settling, StartCheck, WaitReader};

    fn row(state: State, event: Event, next: State, action: Action) {
        assert_eq!(step(state, &event), (next, action), "{state:?} + {event:?}");
    }

    #[test]
    fn rows_1_to_5_waiting_for_the_reader() {
        row(WaitReader, fg(App::Kpp), WaitReader, A::None); // 1
        row(WaitReader, fg(App::Browser), WaitReader, A::None); // 2
        row(
            WaitReader,
            fg(App::Reader),
            Reading,
            A::StartTimer(READ_CAP),
        ); // 3
        row(
            WaitReader,
            fg(App::Other),
            Done,
            A::Stop("another app took over before the reader started"),
        ); // 4
           // 5: not a give-up yet; the watcher may have subscribed late.
        row(WaitReader, Event::Deadline, StartCheck, A::AskActiveApp);
    }

    #[test]
    fn rows_23_to_26_the_late_subscription_check() {
        // The reader is already the active app: the events were missed.
        row(
            StartCheck,
            Event::ActiveApp(Some(App::Reader)),
            Reading,
            A::StartTimer(READ_CAP),
        ); // 23
        for answer in [Some(App::Kpp), Some(App::Browser), Some(App::Other), None] {
            row(
                StartCheck,
                Event::ActiveApp(answer),
                Done,
                A::Stop("the reader did not start"),
            ); // 24
        }
        row(
            StartCheck,
            fg(App::Reader),
            Reading,
            A::StartTimer(READ_CAP),
        ); // 25
        for app in [App::Kpp, App::Browser, App::Other] {
            row(StartCheck, fg(app), StartCheck, A::None); // 26
        }
        row(
            StartCheck,
            Event::Closed,
            Done,
            A::Stop("event stream ended"),
        );
        row(StartCheck, Event::Deadline, StartCheck, A::None);
    }

    #[test]
    fn rows_6_to_10_reading() {
        row(Reading, fg(App::Reader), Reading, A::None); // 6
        row(Reading, fg(App::Kpp), Settling, A::StartTimer(SETTLE)); // 7
        row(
            Reading,
            fg(App::Browser),
            Done,
            A::Stop("the browser came back by itself"),
        ); // 8
        row(
            Reading,
            fg(App::Other),
            Done,
            A::Stop("another app took over"),
        ); // 9
        row(Reading, Event::Deadline, Done, A::Stop("12 h cap")); // 10
    }

    #[test]
    fn rows_11_to_15_settling() {
        row(Settling, fg(App::Kpp), Settling, A::None); // 11
        row(Settling, fg(App::Reader), Reading, A::StartTimer(READ_CAP)); // 12
        row(
            Settling,
            fg(App::Browser),
            Done,
            A::Stop("the browser came back by itself"),
        ); // 13
        row(
            Settling,
            fg(App::Other),
            Done,
            A::Stop("another app took over"),
        ); // 14
        row(Settling, Event::Deadline, Confirming, A::AskActiveApp); // 15
    }

    #[test]
    fn rows_16_to_19_confirming() {
        row(
            Confirming,
            Event::ActiveApp(Some(App::Kpp)),
            Done,
            A::ReturnHome,
        ); // 16
        row(
            Confirming,
            Event::ActiveApp(Some(App::Reader)),
            Reading,
            A::StartTimer(READ_CAP),
        ); // 17
        for answer in [Some(App::Browser), Some(App::Other), None] {
            row(
                Confirming,
                Event::ActiveApp(answer),
                Done,
                A::Stop("active app is not the Library"),
            ); // 18
        }
        for app in [App::Reader, App::Kpp, App::Browser, App::Other] {
            row(Confirming, fg(app), Confirming, A::None); // 19
        }
    }

    #[test]
    fn rows_20_to_22_closed_done_and_the_rest() {
        for state in [WaitReader, Reading, Settling, Confirming, StartCheck] {
            row(state, Event::Closed, Done, A::Stop("event stream ended")); // 20
        }
        for event in [
            fg(App::Kpp),
            fg(App::Reader),
            Event::Deadline,
            Event::ActiveApp(Some(App::Kpp)),
            Event::Closed,
        ] {
            row(Done, event, Done, A::None); // 21
        }
        // 22: pairs the table does not mention change nothing.
        for state in [WaitReader, Reading, Settling] {
            row(state, Event::ActiveApp(Some(App::Kpp)), state, A::None);
        }
        row(Confirming, Event::Deadline, Confirming, A::None);
    }

    #[test]
    fn the_capture_replayed_ignores_the_pass_through_and_returns_exactly_once() {
        let mut state = WaitReader;
        let mut actions = Vec::new();
        for line in CAPTURE.lines().take(14) {
            if let Some(event) = parse_line(line) {
                let (next, action) = step(state, &event);
                state = next;
                actions.push(action);
            }
        }
        // KPP pass-through twice (ignored), then the reader starts.
        assert_eq!(
            actions,
            vec![A::None, A::None, A::StartTimer(READ_CAP), A::None]
        );
        assert_eq!(state, Reading);

        // A synthetic close: the Library comes back, the settle timer runs out,
        // activeApp confirms.
        let mut returns = 0;
        for event in [
            fg(App::Kpp),
            fg(App::Kpp),
            Event::Deadline,
            Event::ActiveApp(Some(App::Kpp)),
            Event::Deadline,
            fg(App::Kpp),
            Event::Closed,
        ] {
            let (next, action) = step(state, &event);
            state = next;
            returns += usize::from(action == A::ReturnHome);
        }
        assert_eq!(returns, 1);
        assert_eq!(state, Done);
    }

    #[test]
    fn the_library_alone_never_returns_and_done_is_absorbing() {
        // A storm of Library events with no reader before it: never a return.
        let mut state = WaitReader;
        for _ in 0..50 {
            for event in [
                fg(App::Kpp),
                fg(App::Browser),
                Event::ActiveApp(Some(App::Kpp)),
            ] {
                let (next, action) = step(state, &event);
                assert_ne!(action, A::ReturnHome);
                state = next;
            }
        }
        assert_eq!(state, WaitReader);
        // The only route to ReturnHome needs a reader sighting first.
        let all_events = [
            fg(App::Reader),
            fg(App::Kpp),
            fg(App::Browser),
            fg(App::Other),
            Event::Deadline,
            Event::Closed,
            Event::ActiveApp(Some(App::Kpp)),
            Event::ActiveApp(Some(App::Reader)),
            Event::ActiveApp(None),
        ];
        let mut reachable_without_reader = vec![WaitReader];
        let mut frontier = vec![WaitReader];
        while let Some(current) = frontier.pop() {
            for event in all_events
                .iter()
                .filter(|e| **e != fg(App::Reader) && **e != Event::ActiveApp(Some(App::Reader)))
            {
                let (next, action) = step(current, event);
                assert_ne!(action, A::ReturnHome, "{current:?} + {event:?}");
                if !reachable_without_reader.contains(&next) {
                    reachable_without_reader.push(next);
                    frontier.push(next);
                }
            }
        }
        // After Done nothing yields an action, ever.
        for event in &all_events {
            assert_eq!(step(Done, event), (Done, A::None));
        }
        // Settling -> Reader -> Kpp -> ... returns once, not twice.
        let mut state = Settling;
        let mut returns = 0;
        for event in [
            fg(App::Reader),
            fg(App::Kpp),
            Event::Deadline,
            Event::ActiveApp(Some(App::Kpp)),
            fg(App::Kpp),
            Event::Deadline,
            Event::ActiveApp(Some(App::Kpp)),
        ] {
            let (next, action) = step(state, &event);
            state = next;
            returns += usize::from(action == A::ReturnHome);
        }
        assert_eq!(returns, 1);
    }

    // ---- the driver, with a real pipe as the event source ----

    fn pipe() -> (RawFd, RawFd) {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    fn write_fd(fd: RawFd, text: &str) {
        let n = unsafe { libc::write(fd, text.as_ptr().cast(), text.len()) };
        assert_eq!(n as usize, text.len());
    }

    fn close_fd(fd: RawFd) {
        unsafe { libc::close(fd) };
    }

    const FAST: Timers = Timers {
        start: Duration::from_millis(150),
        settle: Duration::from_millis(60),
        cap: Duration::from_secs(30),
    };

    struct Probe {
        asked: Cell<u32>,
        went: Cell<u32>,
        answer: RefCell<Option<App>>,
        cancel: Cell<bool>,
    }

    impl Probe {
        fn new(answer: Option<App>) -> Probe {
            Probe {
                asked: Cell::new(0),
                went: Cell::new(0),
                answer: RefCell::new(answer),
                cancel: Cell::new(false),
            }
        }

        fn run(&self, fd: RawFd, timers: Timers) -> Outcome {
            let ask = || {
                self.asked.set(self.asked.get() + 1);
                *self.answer.borrow()
            };
            let go = || self.went.set(self.went.get() + 1);
            let cancelled = || self.cancel.get();
            let hooks = Hooks {
                ask_active: &ask,
                go_home: &go,
                cancelled: &cancelled,
            };
            drive(&mut FdSource::new(fd), &hooks, timers)
        }
    }

    #[test]
    fn the_driver_returns_once_after_a_real_looking_open_and_close() {
        let (read, write) = pipe();
        // Open: the Library passes through, then the reader.
        for line in CAPTURE.lines().take(12) {
            write_fd(write, &format!("{line}\n"));
        }
        // Close: the Library comes back; then silence (the settle timer fires).
        write_fd(
            write,
            "appStateChange \"com.lab126.KPPMainApp\" \"go\" 1 \"KPP_LIBRARY\"\n",
        );
        let probe = Probe::new(Some(App::Kpp));
        assert_eq!(probe.run(read, FAST), Outcome::Returned);
        assert_eq!((probe.asked.get(), probe.went.get()), (1, 1));
        close_fd(read);
        close_fd(write);
    }

    #[test]
    fn the_driver_does_not_return_when_the_library_is_not_what_is_active() {
        for answer in [Some(App::Reader), Some(App::Browser), None] {
            let (read, write) = pipe();
            write_fd(
                write,
                "appActivating 1 \"com.lab126.booklet.reader\" \"\"\n",
            );
            write_fd(write, "appActivating 1 \"com.lab126.KPPMainApp\" \"\"\n");
            let probe = Probe::new(answer);
            let timers = Timers {
                cap: Duration::from_millis(200),
                ..FAST
            };
            let outcome = probe.run(read, timers);
            // A reader answer sends it back to Reading, which then ends at the cap.
            let expected = if answer == Some(App::Reader) {
                Outcome::Stopped("12 h cap")
            } else {
                Outcome::Stopped("active app is not the Library")
            };
            assert_eq!(outcome, expected, "{answer:?}");
            assert_eq!(probe.went.get(), 0);
            close_fd(read);
            close_fd(write);
        }
    }

    #[test]
    fn the_driver_gives_up_when_the_reader_never_starts_or_the_stream_ends() {
        let (read, write) = pipe();
        // Only the pass-through ever arrives.
        write_fd(write, "appActivating 1 \"com.lab126.KPPMainApp\" \"\"\n");
        let started = Instant::now();
        let probe = Probe::new(Some(App::Kpp));
        assert_eq!(
            probe.run(read, FAST),
            Outcome::Stopped("the reader did not start")
        );
        assert!(started.elapsed() >= Duration::from_millis(140));
        assert_eq!(probe.asked.get(), 1, "activeApp is asked before giving up");
        assert_eq!(probe.went.get(), 0);
        close_fd(read);
        close_fd(write);

        let (read, write) = pipe();
        close_fd(write); // EOF at once
        let probe = Probe::new(None);
        assert_eq!(
            probe.run(read, FAST),
            Outcome::Stopped("event stream ended")
        );
        close_fd(read);
    }

    #[test]
    fn the_driver_stops_for_another_app_and_for_a_cancel() {
        let (read, write) = pipe();
        write_fd(write, "appActivating 1 \"com.lab126.booklet.reader\" \"\"\nappActivating 1 \"com.lab126.store\" \"\"\n");
        let probe = Probe::new(None);
        assert_eq!(
            probe.run(read, FAST),
            Outcome::Stopped("another app took over")
        );
        close_fd(read);
        close_fd(write);

        // Cancelled (superseded or the daemon stopping): noticed at the next wake.
        let (read, write) = pipe();
        let probe = Probe::new(Some(App::Kpp));
        probe.cancel.set(true);
        assert_eq!(probe.run(read, FAST), Outcome::Cancelled);
        assert_eq!(probe.went.get(), 0);
        close_fd(read);
        close_fd(write);
    }

    #[test]
    fn a_cancel_during_the_confirmation_prevents_the_return() {
        let (read, write) = pipe();
        write_fd(write, "appActivating 1 \"com.lab126.booklet.reader\" \"\"\nappActivating 1 \"com.lab126.KPPMainApp\" \"\"\n");
        let probe = Probe::new(Some(App::Kpp));
        let cancel = &probe.cancel;
        let ask = || {
            cancel.set(true); // pause arrives while we ask
            Some(App::Kpp)
        };
        let go = || probe.went.set(probe.went.get() + 1);
        let cancelled = || cancel.get();
        let hooks = Hooks {
            ask_active: &ask,
            go_home: &go,
            cancelled: &cancelled,
        };
        assert_eq!(
            drive(&mut FdSource::new(read), &hooks, FAST),
            Outcome::Cancelled
        );
        assert_eq!(probe.went.get(), 0);
        close_fd(read);
        close_fd(write);
    }

    #[test]
    fn nothing_is_armed_without_return_and_lipc() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut config = Config::defaults(
            "http://h:1",
            std::path::Path::new("/x"),
            std::path::Path::new("/x/d"),
        );
        config.home = true;
        config.lipc = false;
        arm(&config, "http://kindle:8765/t/home".into());
        assert!(!is_armed());
        config.lipc = true;
        config.home_return = false;
        arm(&config, "http://kindle:8765/t/home".into());
        assert!(!is_armed());
        disarm("nothing to do"); // a no-op, not a panic
    }

    #[test]
    fn a_reader_that_is_already_up_when_the_deadline_hits_is_still_watched() {
        // The subscription landed after the reader's own events: nothing
        // arrives, activeApp says reader, and the close is then seen as usual.
        let (read, write) = pipe();
        let probe = Probe::new(Some(App::Reader));
        let started = Instant::now();
        let timers = Timers {
            cap: Duration::from_millis(400),
            ..FAST
        };
        // The close arrives after the deadline + check.
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            write_fd(write, "appActivating 1 \"com.lab126.KPPMainApp\" \"\"\n");
            write
        });
        // With a Library answer to the later confirmation, it returns home.
        let asked = Cell::new(0u32);
        let went = Cell::new(0u32);
        let ask = || {
            asked.set(asked.get() + 1);
            if asked.get() == 1 {
                Some(App::Reader) // the start check
            } else {
                Some(App::Kpp) // the confirmation after the close
            }
        };
        let go = || went.set(went.get() + 1);
        let cancelled = || false;
        let hooks = Hooks {
            ask_active: &ask,
            go_home: &go,
            cancelled: &cancelled,
        };
        let outcome = drive(&mut FdSource::new(read), &hooks, timers);
        let write = closer.join().unwrap();
        assert_eq!(outcome, Outcome::Returned);
        assert_eq!((asked.get(), went.get()), (2, 1));
        assert!(started.elapsed() >= Duration::from_millis(300));
        let _ = probe;
        close_fd(read);
        close_fd(write);
    }

    #[test]
    fn the_end_of_a_stream_we_ended_ourselves_is_cancelled_not_reported() {
        struct Ends<'a>(&'a Cell<bool>);
        impl Source for Ends<'_> {
            fn poll(&mut self, _timeout: Duration) -> Poll {
                self.0.set(true); // we were superseded; the child we killed hangs up
                Poll::Closed
            }
        }
        let flag = Cell::new(false);
        let ask = || None;
        let go = || {};
        let cancelled = || flag.get();
        let hooks = Hooks {
            ask_active: &ask,
            go_home: &go,
            cancelled: &cancelled,
        };
        assert_eq!(drive(&mut Ends(&flag), &hooks, FAST), Outcome::Cancelled);
    }

    // ---- the real watcher thread and its child, against a fake lipc-wait-event ----

    static SCRIPT: Mutex<Option<String>> = Mutex::new(None);

    fn script_spawn(_config: &Config) -> Option<std::process::Child> {
        let path = SCRIPT.lock().ok()?.clone()?;
        // A just-written script can briefly be "text file busy" when another
        // test forks at the same moment.
        for _ in 0..40 {
            if let Some(child) = lipc::spawn_wait_event(&path, 60) {
                return Some(child);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        None
    }

    struct Fake {
        dir: std::path::PathBuf,
        pids: std::path::PathBuf,
    }

    impl Fake {
        /// `body` runs after the pid is recorded.
        fn new(tag: &str, body: &str) -> Fake {
            use std::os::unix::fs::PermissionsExt;
            let dir =
                std::env::temp_dir().join(format!("kindled-watch-{tag}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let pids = dir.join("pids");
            let script = dir.join("lipc-wait-event");
            fs::write(
                &script,
                format!("#!/bin/sh\necho $$ >> '{}'\n{body}\n", pids.display()),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            *SCRIPT.lock().unwrap() = Some(script.display().to_string());
            Fake { dir, pids }
        }

        fn pids(&self) -> Vec<i32> {
            fs::read_to_string(&self.pids)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect()
        }

        fn wait_for_children(&self, count: usize) -> Vec<i32> {
            wait_until(|| self.pids().len() >= count);
            self.pids()
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            *SCRIPT.lock().unwrap() = None;
            for pid in self.pids() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn wait_until(condition: impl Fn() -> bool) {
        for _ in 0..300 {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("condition not reached in 3 s");
    }

    /// True once the process no longer exists at all (killed AND reaped: a
    /// zombie still answers `kill(pid, 0)`).
    fn gone(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) != 0 }
    }

    fn watch_config() -> Config {
        let mut config = Config::defaults(
            "http://h:1",
            std::path::Path::new("/x"),
            std::path::Path::new("/x/d"),
        );
        config.home = true;
        config.lipc = true;
        config.home_return = true;
        config
    }

    #[test]
    fn arming_again_ends_and_reaps_the_previous_child_so_at_most_one_lives() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fake = Fake::new("rearm", "exec sleep 300");
        let config = watch_config();
        arm_with(&config, "http://kindle:8765/t/home".into(), script_spawn);
        let first = fake.wait_for_children(1)[0];
        wait_until(|| slot().is_some_and(|watch| watch.child_pid == first));
        assert!(!gone(first));

        arm_with(&config, "http://kindle:8765/t/home".into(), script_spawn);
        let second = fake.wait_for_children(2)[1];
        wait_until(|| gone(first)); // SIGTERM sent, then reaped by its thread
        wait_until(|| slot().is_some_and(|watch| watch.child_pid == second));
        let alive: Vec<i32> = fake.pids().into_iter().filter(|pid| !gone(*pid)).collect();
        assert_eq!(alive, vec![second], "one child at most");
        assert!(is_armed());

        // Disarming kills the live one and empties the slot.
        disarm("test");
        assert!(!is_armed());
        wait_until(|| gone(second));
    }

    #[test]
    fn a_child_that_exits_by_itself_is_reaped_and_the_slot_empties() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fake = Fake::new("exits", "exit 0");
        arm_with(
            &watch_config(),
            "http://kindle:8765/t/home".into(),
            script_spawn,
        );
        let pid = fake.wait_for_children(1)[0];
        wait_until(|| !is_armed());
        wait_until(|| gone(pid));
    }

    #[test]
    fn a_watcher_whose_child_cannot_start_leaves_nothing_behind() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *SCRIPT.lock().unwrap() = None;
        arm_with(
            &watch_config(),
            "http://kindle:8765/t/home".into(),
            script_spawn,
        );
        wait_until(|| !is_armed());
    }

    // ---- the browser's bars (full screen) ----

    use crate::screen::{self, fake::FakeX, Bars};

    const READER_IN_FRONT: &str = r#"echo 'appActivating 1 "com.lab126.booklet.reader" ""'"#;
    const BROWSER_IN_FRONT: &str = r#"echo 'appActivating 1 "com.lab126.browser" ""'"#;

    /// Full screen on, and a page just drawn for it in the browser of `x`.
    fn full_config(x: &FakeX) -> Config {
        home::forget_bars();
        let mut config = watch_config();
        config.fullscreen = true;
        config.x_socket = x.socket();
        screen::set(&config, Bars::None).unwrap();
        config
    }

    /// A book that is read until `close` is called; then the browser is in
    /// front again.
    struct Book {
        fake: Fake,
        closed: std::path::PathBuf,
    }

    impl Book {
        fn new(tag: &str) -> Book {
            let closed = std::env::temp_dir()
                .join(format!("kindled-watch-{tag}-{}-closed", std::process::id()));
            let _ = fs::remove_file(&closed);
            let body = format!(
                "{READER_IN_FRONT}\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n{BROWSER_IN_FRONT}\nexec sleep 300",
                closed.display()
            );
            Book {
                fake: Fake::new(tag, &body),
                closed,
            }
        }

        fn open(&self, config: &Config, count: usize) {
            arm_with(config, "http://kindle:8765/t/home".into(), script_spawn);
            self.fake.wait_for_children(count);
        }

        fn close(&self) {
            fs::write(&self.closed, b"").unwrap();
        }
    }

    impl Drop for Book {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.closed);
        }
    }

    #[test]
    fn a_book_is_read_over_the_full_page_and_a_look_up_from_it_gets_the_browsers_bars() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let x = FakeX::with_browser();
        let config = full_config(&x);
        let book = Book::new("look-up");
        book.open(&config, 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(x.shown(), Some(Bars::None), "the book is still being read");
        // The browser comes to the front, and nobody asks for a Folio page.
        book.close();
        wait_until(|| x.shown() == Some(Bars::Stock));
    }

    #[test]
    fn a_book_closed_onto_a_folio_page_leaves_it_full() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let x = FakeX::with_browser();
        let config = full_config(&x);
        let book = Book::new("closed");
        book.open(&config, 1);
        book.close();
        home::page_in_front(); // what the browser asks for when it comes back
        wait_until(|| !is_armed());
        std::thread::sleep(PAGE_WAIT + Duration::from_millis(200));
        assert_eq!(x.shown(), Some(Bars::None));
        assert_eq!(x.history(), vec![Bars::None], "and it never flickered");
    }

    #[test]
    fn a_watch_that_ends_without_a_return_gives_the_browser_its_bars_back() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Disarmed: the device was paused, or the daemon stops.
        let x = FakeX::with_browser();
        let config = full_config(&x);
        let book = Book::new("disarmed");
        book.open(&config, 1);
        disarm("test");
        wait_until(|| x.shown() == Some(Bars::Stock));
        drop(book);

        // The events end, and a watcher that cannot start at all.
        let x = FakeX::with_browser();
        let config = full_config(&x);
        let ended = Fake::new("ended", "exit 0");
        arm_with(&config, "http://kindle:8765/t/home".into(), script_spawn);
        wait_until(|| x.shown() == Some(Bars::Stock));
        drop(ended);
        screen::set(&config, Bars::None).unwrap();
        arm_with(&config, "http://kindle:8765/t/home".into(), script_spawn);
        wait_until(|| x.shown() == Some(Bars::Stock));
    }

    #[test]
    fn a_newer_book_keeps_the_full_page_when_the_older_watch_ends() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let x = FakeX::with_browser();
        let config = full_config(&x);
        let book = Book::new("newer");
        book.open(&config, 1);
        let first = book.fake.pids()[0];
        book.open(&config, 2);
        wait_until(|| gone(first));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(x.history(), vec![Bars::None]);
        disarm("test");
        wait_until(|| x.shown() == Some(Bars::Stock));
    }

    #[test]
    fn the_child_dies_with_the_thread_that_started_it() {
        let _serial = signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _fake = Fake::new("pdeath", "exec sleep 300");
        let mut child = std::thread::spawn(|| script_spawn(&watch_config()).unwrap())
            .join()
            .unwrap(); // the starting thread is gone now
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < Duration::from_secs(3), "child lives on");
            std::thread::sleep(Duration::from_millis(10));
        };
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }
}
