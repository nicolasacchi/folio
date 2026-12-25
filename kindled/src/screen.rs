//! The bars around Folio's pages (`FULLSCREEN=1`): the Kindle's window
//! manager reads from the TITLE of the browser's window how much of the screen
//! the window gets and which bars lie around it, and lays the window out again
//! whenever the title changes. Any X client may rewrite that title. This file
//! is that client: it finds the browser's window, reads its title and writes
//! one of the three titles of [`Bars`].
//!
//! It speaks just enough X11 for that, over the local socket and with nothing
//! but std. The X server is the only truth: every call asks it what the title
//! is, so a new browser process (which starts with the stock title) or another
//! client's change is seen at once. A call is a few local round trips.
//!
//! Three rules keep the screen from becoming a trap:
//!   * only a window whose title is recognisably the browser's is written to; a
//!     firmware that titles it differently gets [`Problem::Unknown`];
//!   * [`restore`] gives the browser its bars back even when the feature has
//!     just gone off;
//!   * a small second process, the guard, does the same when the daemon dies
//!     without a chance to do it. Without a guard the feature is off.
//!
//! This code runs while a page is waiting, and the release profile aborts on
//! panic: no answer of the X server, however broken, may cause one, and no
//! conversation with it may last longer than [`BUDGET`] and one [`TIMEOUT`].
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

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::{lock, signals};

/// The X server's socket on the Kindle: no authorisation, open to every user.
pub const SOCKET: &str = "/tmp/.X11-unix/X0";

/// The longest wait for one read or write.
const TIMEOUT: Duration = Duration::from_millis(500);
/// The longest a whole conversation may go on. It bounds a server that keeps
/// answering, but too slowly for [`TIMEOUT`] to notice.
const BUDGET: Duration = Duration::from_millis(1500);
/// The largest answer that is read. The connection setup and the window list
/// are a few KB; anything above this is not a sane answer.
const MAX_REPLY: usize = 64 * 1024;

// ---- what the rest of the daemon uses ----------------------------------------

/// What lies around, or over, the browser's page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bars {
    /// The browser as Amazon ships it: status bar and address bar.
    Stock,
    /// Nothing: the page has the whole screen.
    None,
    /// The page has the whole screen and the Kindle's status bar lies over its
    /// top.
    Status,
}

impl Bars {
    /// The window title that asks the window manager for these bars.
    fn title(self) -> &'static str {
        match self {
            Bars::Stock => "L:A_N:application_PC:TS_ID:com.lab126.browser_WT:true",
            Bars::None => "L:A_N:application_PC:N_ID:com.lab126.browser_O:U_WT:true",
            Bars::Status => "L:A_N:application_PC:TN_ID:com.lab126.browser_O:U_WT:true",
        }
    }
}

/// How a call that met no problem ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// At least one browser window got another title.
    Changed,
    /// Every browser window had it already; nothing was written.
    Already,
    /// The browser has no window, or one so new that it has no title yet.
    NoWindow,
}

/// Why the bars are not the wanted ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The feature is off: a switch, or no guard.
    Off,
    /// No X server listens there: not a Kindle, or X is not up yet, or no
    /// longer. A server that was killed leaves its socket file behind.
    NoSocket,
    /// The browser's window has a title this version does not know.
    Unknown,
    /// The X server refused, stopped answering or answered nonsense.
    X(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Off => f.write_str("full screen is off"),
            Problem::NoSocket => f.write_str("there is no X server"),
            Problem::Unknown => f.write_str("the browser's window has an unknown title"),
            Problem::X(why) => f.write_str(why),
        }
    }
}

/// Are the switches the feature needs all on?
fn switched_on(config: &Config) -> bool {
    config.fullscreen && config.home && config.lipc
}

/// May pages take the whole screen? FULLSCREEN, HOME and LIPC are on and no
/// guard has failed in this process. A process that never started one, such as
/// `kindled home status`, answers from the switches alone.
pub fn enabled(config: &Config) -> bool {
    switched_on(config) && GUARD.ready()
}

/// Gives every browser window `bars`. With the feature off this is
/// [`Problem::Off`] and no connection is made.
///
/// When the X server fails on the way to `None` or `Status`, the caller is
/// about to show a page for the stock browser, so the stock bars are put back
/// as far as the server still allows it.
pub fn set(config: &Config, bars: Bars) -> Result<Outcome, Problem> {
    let _turn = turn();
    if !enabled(config) {
        return Err(Problem::Off);
    }
    let done = apply(&config.x_socket, bars, Reach::Browser);
    if bars != Bars::Stock && matches!(done, Err(Problem::X(_))) {
        let _ = apply(&config.x_socket, Bars::Stock, Reach::Known);
    }
    done
}

/// Gives the browser its stock bars back. Unlike [`set`] it asks neither the
/// switches nor the guard: a guard that is lost turns the feature off, and that
/// is just when the bars have to come back. In return it writes only to a
/// window that carries one of the titles of [`Bars`]. A browser with any other
/// title has bars of its own: [`Outcome::Already`].
///
/// The daemon calls it only with FULLSCREEN=1; with FULLSCREEN=0 it never opens
/// the X socket. So if the daemon and its guard were both killed and the switch
/// is turned off before the next start, the bars stay away until the browser is
/// started anew or the daemon has run once with FULLSCREEN=1.
pub fn restore(config: &Config) -> Result<Outcome, Problem> {
    let _turn = turn();
    apply(&config.x_socket, Bars::Stock, Reach::Known)
}

/// Is an alert of the Kindle's on the screen? Its windows start their title
/// with [`ALERT_TITLE`] and are mapped while it is up. Only looks. The caller
/// asks with `OFFLINE=1` and in airplane mode only (network.rs), also when
/// the full screen is off.
pub fn alert_up(config: &Config) -> Result<bool, Problem> {
    let _turn = turn();
    let mut x = Client::connect(&config.x_socket)?;
    let root = x.root;
    let net_wm_name = x.intern(b"_NET_WM_NAME");
    let tree = x.ask(QUERY_TREE, &[root], &[]);
    let net_wm_name = x.atom(net_wm_name)?;
    let asked: Vec<[u16; 3]> = x
        .children(tree)?
        .into_iter()
        .map(|window| {
            [
                x.property(window, net_wm_name),
                x.property(window, WM_NAME),
                x.ask(GET_WINDOW_ATTRIBUTES, &[window], &[]),
            ]
        })
        .collect();
    // What the server refuses about one window says nothing about the others.
    let mut refused = None;
    let mut up = false;
    for [title, name, attributes] in asked {
        // All three answers are read before any is judged.
        let title = pass_over(x.value(title), &mut refused)?.flatten();
        let name = pass_over(x.value(name), &mut refused)?.flatten();
        let attributes = pass_over(x.answer(attributes, &[]), &mut refused)?;
        let alert = [title, name]
            .iter()
            .flatten()
            .any(|title| title.starts_with(ALERT_TITLE));
        let shown = attributes.is_some_and(|reply| reply.head.get(26) == Some(&VIEWABLE));
        up |= alert && shown;
    }
    Ok(up)
}

/// Is there a socket where the X server should be?
pub fn socket_present(config: &Config) -> bool {
    std::fs::metadata(&config.x_socket).is_ok_and(|meta| meta.file_type().is_socket())
}

/// One conversation at a time: the Home thread, the watcher and the guard's
/// watch may all want the bars changed. [`set`] looks at the switch after it
/// has its turn, so the [`restore`] that follows a lost guard is the last word.
fn turn() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---- the guard -----------------------------------------------------------------
//
// `kill -9`, a crash or the out-of-memory killer leave the daemon no time to
// give the bars back. So it keeps a child whose standard input is a pipe that
// only the daemon can write to. The kernel closes the daemon's end when the
// daemon is gone, however it went; the child reads the end of its input, sets
// the stock bars and exits.

/// The hidden sub-command that runs the guard.
const GUARD_COMMAND: &str = "screen-guard";
/// While the X server fails, the bars are tried again this often...
const RETRY: Duration = Duration::from_secs(1);
/// ...and for this long.
const PATIENCE: Duration = Duration::from_secs(5 * 60);

static GUARD: Guard = Guard::new();

/// The daemon's side of the guard.
struct Guard {
    /// The daemon's end of the pipe, held until the process ends. std opens it
    /// close-on-exec, so no other child of the daemon can keep it open.
    line: Mutex<Option<ChildStdin>>,
    failed: AtomicBool,
}

impl Guard {
    const fn new() -> Guard {
        Guard {
            line: Mutex::new(None),
            failed: AtomicBool::new(false),
        }
    }

    /// False once a guard could not start, or ended before the daemon.
    fn ready(&self) -> bool {
        !self.failed.load(Ordering::SeqCst)
    }

    fn start(&'static self, programs: &[&str], args: &[&str], config: &Config) -> bool {
        let mut line = self
            .line
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if line.is_some() {
            return self.ready();
        }
        let started = spawn_guard(programs, args).and_then(|mut child| {
            let input = child.stdin.take();
            let config = config.clone();
            std::thread::Builder::new()
                .name("screen-guard".into())
                .stack_size(256 * 1024)
                .spawn(move || self.watch(child, &config))?;
            Ok(input)
        });
        match started {
            Ok(input) => {
                *line = input;
                self.ready()
            }
            Err(error) => {
                self.failed.store(true, Ordering::SeqCst);
                logln!("fullscreen: the guard cannot start ({error}); off until the next start");
                false
            }
        }
    }

    /// Reaps the guard. It outlives the daemon, so if it ends first something
    /// killed it: the feature goes off and the browser gets its bars back.
    fn watch(&self, mut child: Child, config: &Config) {
        let _ = child.wait();
        if signals::stopping() {
            return;
        }
        self.failed.store(true, Ordering::SeqCst);
        logln!("fullscreen: the guard has ended; off until the next start");
        // A daemon that stops restores the bars itself.
        keep_restoring(config, RETRY, PATIENCE, signals::stopping);
    }
}

/// Starts the guard process from the first of `programs` that can be started.
/// It gets a process group of its own: upstart and terminals signal the whole
/// group of the daemon, and would otherwise take both at once. And it leaves
/// the daemon's directory, which may be on /mnt/us: a guard that is still at
/// work must not keep the userstore from being unmounted.
fn spawn_guard(programs: &[&str], args: &[&str]) -> io::Result<Child> {
    let mut started = Err(io::Error::from(io::ErrorKind::NotFound));
    for program in programs {
        started = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .current_dir("/")
            .spawn();
        if started.is_ok() {
            break;
        }
    }
    started
}

/// A copy of `program` in memory, without a name in any directory. It goes away
/// with its last user, and no other child of the daemon inherits it.
fn memory_copy(program: &str) -> io::Result<File> {
    // Safety: the name is a C string, and the descriptor is new and has no
    // other owner.
    let mut copy = unsafe {
        let fd = libc::memfd_create(c"screen-guard".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        File::from_raw_fd(fd)
    };
    io::copy(&mut File::open(program)?, &mut copy)?;
    Ok(copy)
}

/// The path under which a child of this process can start `file`.
fn path_in_child(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

/// Starts the guard, once per daemon and before the first page is served.
/// False: the feature is off for this run. A failure is logged here; switches
/// that are off are not a failure. In unit tests nothing is spawned.
pub fn start_guard(config: &Config) -> bool {
    if !switched_on(config) {
        return false;
    }
    if cfg!(test) {
        return true;
    }
    // The running binary itself, even when an update has replaced the file.
    let own = "/proc/self/exe";
    // BusyBox's pidof and killall also look at which file a process runs. A
    // guard started from the binary would be `kindled` to them, and `kill -9
    // $(pidof kindled)` would end it together with the daemon it guards. So it
    // runs from a copy in memory, for under 2 MB. Where that is not possible it
    // runs from the binary: it then guards against everything but such a kill,
    // whose traces the next start of the daemon removes.
    match memory_copy(own) {
        Ok(copy) => GUARD.start(&[&path_in_child(&copy), own], &[GUARD_COMMAND], config),
        Err(_) => GUARD.start(&[own], &[GUARD_COMMAND], config),
    }
}

/// The guard process: waits for the daemon to be gone, then gives the browser
/// its stock bars back.
///
/// It ignores the polite signals: whatever sends them to every process also
/// sends them to the daemon, which may still be busy, or be killed, before it
/// has restored the bars itself. The guard needs no signal to end: it outlives
/// the daemon only by the restore, which takes longer than a moment only while
/// the X server fails. After a clean stop the bars are the stock ones already
/// and nothing is written.
pub fn run_guard(config: &Config) {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // Safety: SIG_IGN installs no handler, so no code runs in signal
        // context.
        unsafe {
            libc::signal(signal, libc::SIG_IGN);
        }
    }
    // The kernel names a process after the file it was started from, here a
    // number. Safety: the name is a C string, which the kernel copies.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"screen-guard".as_ptr());
    }
    let succeeded = || lock::daemon_pid(&lock::daemon_paths()).is_some();
    guard_until_end(config, io::stdin().lock(), RETRY, PATIENCE, succeeded);
}

/// Reads `input` to its end, then restores the bars. If that takes more than
/// one attempt, a new daemon may have been started meanwhile and have a page on
/// the screen; `succeeded` says so, and the bars are then its own business (it
/// restores them itself when it starts).
fn guard_until_end(
    config: &Config,
    mut input: impl Read,
    pause: Duration,
    patience: Duration,
    succeeded: impl Fn() -> bool,
) {
    let mut sink = [0u8; 64];
    loop {
        match input.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // An input that cannot be read cannot announce the end either.
            Err(_) => break,
        }
    }
    keep_restoring(config, pause, patience, succeeded);
}

/// Restores the bars, and while the X server fails tries again every `pause`,
/// for as long as `patience` lasts or until `over` says that somebody else sees
/// to it. Without an X server or a browser window there is nothing to restore:
/// a new browser starts with its bars.
fn keep_restoring(
    config: &Config,
    pause: Duration,
    patience: Duration,
    over: impl Fn() -> bool,
) {
    let started = Instant::now();
    while matches!(restore(config), Err(Problem::X(_))) && started.elapsed() < patience {
        std::thread::sleep(pause);
        if over() {
            return;
        }
    }
}

// ---- the browser's windows -------------------------------------------------------

/// Either half of the browser's `WM_CLASS`.
const BROWSER_CLASS: &[u8] = b"chromium-kindle_browser";
/// How the title of an application window starts, and what names the browser.
const TITLE_START: &[u8] = b"L:A_";
const TITLE_ID: &[u8] = b"ID:com.lab126.browser";
/// The browser may own a 1x1 helper window of the same class; the real one is
/// wider than this.
const HELPER_WIDTH: u16 = 100;
/// How the title of the Kindle's alerts starts, the question about airplane
/// mode among them.
const ALERT_TITLE: &[u8] = b"L:D_N:pillowAlert";

/// Which titles a call may replace.
#[derive(Clone, Copy)]
enum Reach {
    /// Any title that is recognisably the browser's.
    Browser,
    /// Only the titles of [`Bars`].
    Known,
}

impl Reach {
    fn covers(self, title: &[u8]) -> bool {
        match self {
            Reach::Browser => {
                title.starts_with(TITLE_START)
                    && title
                        .windows(TITLE_ID.len())
                        .any(|part| part == TITLE_ID)
            }
            Reach::Known => [Bars::Stock, Bars::None, Bars::Status]
                .iter()
                .any(|bars| bars.title().as_bytes() == title),
        }
    }
}

/// One whole conversation: find the browser's windows, compare their titles,
/// write where needed. A window that disappears meanwhile is skipped; one the
/// server refuses is reported, after the others had their turn.
fn apply(socket: &Path, bars: Bars, reach: Reach) -> Result<Outcome, Problem> {
    let mut x = Client::connect(socket)?;
    let root = x.root;
    let net_wm_name = x.intern(b"_NET_WM_NAME");
    let utf8_string = x.intern(b"UTF8_STRING");
    let tree = x.ask(QUERY_TREE, &[root], &[]);
    let net_wm_name = x.atom(net_wm_name)?;
    let utf8_string = x.atom(utf8_string)?;
    let windows = x.children(tree)?;

    let mut refused = None;
    let classes: Vec<(u32, u16)> = windows
        .into_iter()
        .map(|window| (window, x.property(window, WM_CLASS)))
        .collect();
    let mut browsers = Vec::new();
    for (window, asked) in classes {
        let class = pass_over(x.value(asked), &mut refused)?.flatten();
        if class.is_some_and(|class| class.split(|b| *b == 0).any(|name| name == BROWSER_CLASS)) {
            browsers.push(window);
        }
    }

    let wanted = bars.title().as_bytes();
    let wanted_length = u32::try_from(wanted.len()).unwrap_or(0);
    // The stock browser has no WM_NAME.
    let wanted_name = (bars != Bars::Stock).then_some(wanted);
    let (mut changed, mut already, mut foreign) = (false, false, false);
    for window in browsers {
        let size = x.ask(GET_GEOMETRY, &[window], &[]);
        let title = x.property(window, net_wm_name);
        let name = x.property(window, WM_NAME);
        // All three answers are read before any is judged.
        let size = pass_over(x.answer(size, &[]), &mut refused)?;
        let title = pass_over(x.value(title), &mut refused)?;
        let name = pass_over(x.value(name), &mut refused)?;
        let (Some(size), Some(title), Some(name)) = (size, title, name) else {
            continue;
        };
        if u16_at(&size.head, 16).unwrap_or(0) <= HELPER_WIDTH {
            continue;
        }
        // The browser makes its window first and titles it a moment later. Until
        // then the window manager does not show it.
        let Some(title) = title.filter(|title| !title.is_empty()) else {
            continue;
        };
        if !reach.covers(&title) {
            foreign = true;
            continue;
        }
        if title == wanted && name.as_deref() == wanted_name {
            already = true;
            continue;
        }
        let first = x.ask(
            CHANGE_PROPERTY,
            &[window, net_wm_name, utf8_string, BYTES, wanted_length],
            wanted,
        );
        let second = match wanted_name {
            Some(name) => x.ask(
                CHANGE_PROPERTY,
                &[window, WM_NAME, STRING, BYTES, wanted_length],
                name,
            ),
            None => x.ask(DELETE_PROPERTY, &[window, WM_NAME], &[]),
        };
        // The two writes have no answer of their own. This one comes after
        // them, and after any error they caused.
        let written = x.ask(GET_INPUT_FOCUS, &[], &[]);
        changed |= pass_over(x.answer(written, &[first, second]), &mut refused)?.is_some();
    }

    if let Some(why) = refused {
        return Err(Problem::X(why));
    }
    Ok(match (changed, already, foreign, reach) {
        (true, ..) => Outcome::Changed,
        (_, true, ..) => Outcome::Already,
        (_, _, true, Reach::Browser) => return Err(Problem::Unknown),
        (_, _, true, Reach::Known) => Outcome::Already,
        _ => Outcome::NoWindow,
    })
}

/// Decides what a fault of one window means for the others: a window that is
/// gone is no news, a refusal is kept for the end (the first one), a broken
/// connection ends the conversation.
fn pass_over<T>(
    result: Result<T, Fault>,
    refused: &mut Option<String>,
) -> Result<Option<T>, Problem> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Fault::Gone) => Ok(None),
        Err(Fault::Refused(why)) => {
            refused.get_or_insert(why);
            Ok(None)
        }
        Err(fault @ Fault::Broken(_)) => Err(fault.into()),
    }
}

// ---- the X11 protocol --------------------------------------------------------------
//
// Everything is little-endian, as the first byte of the greeting asks for. A
// request is a header of 4 bytes and a body in 32-bit units; requests are
// numbered from 1 by both sides. The server sends blocks of 32 bytes: an answer
// (with more behind it, its length in 32-bit units), an error, or an event.

const CHANGE_PROPERTY: u8 = 18;
const DELETE_PROPERTY: u8 = 19;
const GET_WINDOW_ATTRIBUTES: u8 = 3;
const GET_GEOMETRY: u8 = 14;
const GET_INPUT_FOCUS: u8 = 43;
const GET_PROPERTY: u8 = 20;
const INTERN_ATOM: u8 = 16;
const QUERY_TREE: u8 = 15;

/// Atoms every X server has under these numbers.
const STRING: u32 = 31;
const WM_NAME: u32 = 39;
const WM_CLASS: u32 = 67;

/// The map state of a window that is on the screen.
const VIEWABLE: u8 = 2;

/// The property format of text: units of 8 bits.
const BYTES: u32 = 8;
/// How much of a property is read, in 32-bit units: 1 KiB, several times the
/// longest title.
const PROPERTY_UNITS: u32 = 256;

/// The first byte of a block; any other value is an event.
const ERROR: u8 = 0;
const REPLY: u8 = 1;
/// The one event that has more behind its 32 bytes, like an answer. The top bit
/// of an event only says that another client sent it.
const GENERIC_EVENT: u8 = 35;
const EVENT_MASK: u8 = 0x7f;

/// The errors for a window that no longer exists; GetGeometry reports the
/// second one.
const BAD_WINDOW: u8 = 3;
const BAD_DRAWABLE: u8 = 9;

/// Why a request has no answer.
enum Fault {
    /// Its window no longer exists.
    Gone,
    /// The server refused it. The conversation can go on.
    Refused(String),
    /// The conversation is over.
    Broken(String),
}

impl From<Fault> for Problem {
    fn from(fault: Fault) -> Problem {
        Problem::X(match fault {
            Fault::Gone => "the X server says the window does not exist".to_string(),
            Fault::Refused(why) | Fault::Broken(why) => why,
        })
    }
}

fn broken(why: &str) -> Fault {
    Fault::Broken(why.to_string())
}

fn io_fault(error: &io::Error) -> Fault {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            broken("the X server does not answer")
        }
        _ => Fault::Broken(format!("the connection to the X server failed ({error})")),
    }
}

struct Reply {
    head: [u8; 32],
    body: Vec<u8>,
}

/// A connection. Requests are collected and go out together when the first
/// answer is wanted, so asking many windows costs one round trip.
struct Client {
    stream: BufReader<UnixStream>,
    started: Instant,
    /// The number of the last request.
    sequence: u16,
    unsent: Vec<u8>,
    root: u32,
}

impl Client {
    fn connect(socket: &Path) -> Result<Client, Problem> {
        // A development machine may have a real X server there.
        if cfg!(test) && socket == Path::new(SOCKET) {
            return Err(Problem::NoSocket);
        }
        let stream = UnixStream::connect(socket).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Problem::NoSocket,
            _ => Problem::X(format!("cannot connect to the X server ({error})")),
        })?;
        stream
            .set_read_timeout(Some(TIMEOUT))
            .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
            .map_err(|error| io_fault(&error))?;
        let mut client = Client {
            stream: BufReader::new(stream),
            started: Instant::now(),
            sequence: 0,
            // Little-endian, protocol 11.0, no authorisation.
            unsent: vec![b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            root: 0,
        };
        client.send()?;
        client.root = client.read_setup()?;
        Ok(client)
    }

    /// The server's side of the greeting; returns the root window of the first
    /// screen.
    fn read_setup(&mut self) -> Result<u32, Fault> {
        let mut head = [0u8; 8];
        self.read_full(&mut head)?;
        let [status, _, _, _, _, _, low, high] = head;
        if status != 1 {
            return Err(broken("the X server refused the connection"));
        }
        let body = self.read_body(u32::from(u16::from_le_bytes([low, high])))?;
        let vendor = u16_at(&body, 16).map(|length| usize::from(length).next_multiple_of(4));
        let formats = body.get(21).map(|count| usize::from(*count).saturating_mul(8));
        vendor
            .zip(formats)
            .and_then(|(vendor, formats)| {
                u32_at(&body, 32usize.saturating_add(vendor).saturating_add(formats))
            })
            .filter(|root| *root != 0)
            .ok_or_else(|| broken("the X server named no screen"))
    }

    /// Adds a request to the next batch and returns its number. `words` and
    /// `tail` are its body. The data byte of the header is 0 in every request
    /// made here.
    fn ask(&mut self, opcode: u8, words: &[u32], tail: &[u8]) -> u16 {
        let units = tail
            .len()
            .div_ceil(4)
            .saturating_add(words.len())
            .saturating_add(1);
        let units = u16::try_from(units).unwrap_or(u16::MAX);
        self.unsent.extend([opcode, 0]);
        self.unsent.extend(units.to_le_bytes());
        for word in words {
            self.unsent.extend(word.to_le_bytes());
        }
        self.unsent.extend(tail);
        // Every request is a multiple of 4 bytes, so the batch is one too.
        let padded = self.unsent.len().next_multiple_of(4);
        self.unsent.resize(padded, 0);
        self.sequence = self.sequence.wrapping_add(1);
        self.sequence
    }

    fn intern(&mut self, name: &[u8]) -> u16 {
        let length = u32::try_from(name.len()).unwrap_or(0);
        self.ask(INTERN_ATOM, &[length], name)
    }

    /// Asks for a property of any type, from its start.
    fn property(&mut self, window: u32, property: u32) -> u16 {
        self.ask(GET_PROPERTY, &[window, property, 0, 0, PROPERTY_UNITS], &[])
    }

    fn atom(&mut self, asked: u16) -> Result<u32, Fault> {
        let reply = self.answer(asked, &[])?;
        u32_at(&reply.head, 8)
            .filter(|atom| *atom != 0)
            .ok_or_else(|| broken("the X server returned no atom"))
    }

    fn children(&mut self, asked: u16) -> Result<Vec<u32>, Fault> {
        let reply = self.answer(asked, &[])?;
        let count = usize::from(u16_at(&reply.head, 16).unwrap_or(0));
        let windows: Vec<u32> = reply
            .body
            .chunks_exact(4)
            .take(count)
            .filter_map(|word| u32_at(word, 0))
            .collect();
        if windows.len() < count {
            return Err(broken("the X server's window list is cut short"));
        }
        Ok(windows)
    }

    /// The value of a property, `None` when the window does not have it.
    fn value(&mut self, asked: u16) -> Result<Option<Vec<u8>>, Fault> {
        let Reply { head, mut body } = self.answer(asked, &[])?;
        let [_, format, ..] = head;
        let kind = u32_at(&head, 8).unwrap_or(0);
        if kind == 0 {
            return Ok(None);
        }
        let items = u32_at(&head, 16).unwrap_or(0);
        let length = usize::try_from(items)
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::from(format / 8));
        if length > body.len() {
            return Err(broken("the X server's property is cut short"));
        }
        body.truncate(length);
        Ok(Some(body))
    }

    /// The answer to request `asked`. `writes` are the requests since the last
    /// answer that have none of their own; an error of theirs is returned in
    /// its place, once it has been read.
    fn answer(&mut self, asked: u16, writes: &[u16]) -> Result<Reply, Fault> {
        self.send()?;
        let mut failed = None;
        loop {
            let mut head = [0u8; 32];
            self.read_full(&mut head)?;
            let [kind, code, n0, n1, l0, l1, l2, l3, _, _, opcode, ..] = head;
            let number = u16::from_le_bytes([n0, n1]);
            let units = u32::from_le_bytes([l0, l1, l2, l3]);
            match kind {
                ERROR => {
                    let fault = match code {
                        BAD_WINDOW | BAD_DRAWABLE => Fault::Gone,
                        _ => Fault::Refused(format!(
                            "the X server refused request {opcode} (error {code})"
                        )),
                    };
                    if number == asked {
                        return Err(fault);
                    }
                    if !writes.contains(&number) {
                        return Err(broken("the X server answers out of turn"));
                    }
                    failed.get_or_insert(fault);
                }
                REPLY => {
                    let body = self.read_body(units)?;
                    if number != asked {
                        return Err(broken("the X server answers out of turn"));
                    }
                    return match failed {
                        Some(fault) => Err(fault),
                        None => Ok(Reply { head, body }),
                    };
                }
                // Nobody asked for events, but some are sent to every client.
                _ if kind & EVENT_MASK == GENERIC_EVENT => {
                    self.read_body(units)?;
                }
                _ => {}
            }
        }
    }

    /// Sends the collected requests, if there are any.
    fn send(&mut self) -> Result<(), Fault> {
        if !self.unsent.is_empty() {
            self.stream
                .get_mut()
                .write_all(&self.unsent)
                .map_err(|error| io_fault(&error))?;
            self.unsent.clear();
        }
        Ok(())
    }

    /// Reads `units` times 4 bytes, or refuses before allocating anything.
    fn read_body(&mut self, units: u32) -> Result<Vec<u8>, Fault> {
        let length = usize::try_from(units)
            .ok()
            .and_then(|units| units.checked_mul(4))
            .filter(|length| *length <= MAX_REPLY)
            .ok_or_else(|| broken("the X server announced an absurdly long answer"))?;
        let mut body = vec![0u8; length];
        self.read_full(&mut body)?;
        Ok(body)
    }

    /// Fills `buffer`, within the time left for the conversation.
    fn read_full(&mut self, buffer: &mut [u8]) -> Result<(), Fault> {
        let mut filled = 0usize;
        while let Some(rest) = buffer.get_mut(filled..).filter(|rest| !rest.is_empty()) {
            if self.started.elapsed() >= BUDGET {
                return Err(broken("the X server answers too slowly"));
            }
            match self.stream.read(rest) {
                Ok(0) => return Err(broken("the X server closed the connection")),
                Ok(count) => filled = filled.saturating_add(count),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io_fault(&error)),
            }
        }
        Ok(())
    }
}

/// The little-endian numbers at a byte offset; `None` past the end.
fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let field = bytes.get(at..)?.first_chunk::<2>()?;
    Some(u16::from_le_bytes(*field))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..)?.first_chunk::<4>()?;
    Some(u32::from_le_bytes(*field))
}

/// A small X server for tests: it keeps windows and their properties, answers
/// the requests this file makes and can be told to misbehave.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    /// The browser's window in [`FakeX::with_browser`].
    pub(crate) const BROWSER: u32 = 0x40_0001;
    const ROOT: u32 = 0x1e7;
    /// The number of the first atom that is not predefined.
    const FIRST_ATOM: u32 = 300;

    /// Property number to (type, value).
    pub(crate) type Properties = BTreeMap<u32, (u32, Vec<u8>)>;

    /// How the server misbehaves. Numbers are request codes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Quirk {
        Healthy,
        /// Accepts the connection and never says a word.
        Silent,
        /// Sends its greeting one byte at a time.
        Slow,
        /// Turns the connection down.
        Unfriendly,
        /// Announces the longest greeting the protocol has room for.
        AbsurdGreeting,
        /// Answers the request with this error.
        Refuses(u8, u8),
        /// Closes the connection in the middle of the answer.
        CutsOff(u8),
        /// Announces an answer of 16 GiB.
        Absurd(u8),
        /// Leaves out what the answer's own counters promise.
        Hollow(u8),
        /// The browser's window is gone when the request arrives.
        LosesBrowser(u8),
        /// Puts events in front of every answer.
        Chatty,
    }

    struct Window {
        id: u32,
        width: u16,
        mapped: bool,
        properties: Properties,
    }

    struct State {
        quirk: Quirk,
        atoms: Vec<String>,
        windows: Vec<Window>,
        connections: usize,
        writes: usize,
        history: Vec<Bars>,
    }

    pub(crate) struct FakeX {
        dir: PathBuf,
        state: Arc<Mutex<State>>,
        stop: Arc<AtomicBool>,
        server: Option<JoinHandle<()>>,
    }

    fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
        state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn known(title: &[u8]) -> Option<Bars> {
        [Bars::Stock, Bars::None, Bars::Status]
            .into_iter()
            .find(|bars| bars.title().as_bytes() == title)
    }

    impl FakeX {
        /// A screen with the browser's window, as a new browser process has it.
        pub(crate) fn with_browser() -> FakeX {
            let x = FakeX::without_browser();
            x.add_browser_window(BROWSER, 1272, Bars::Stock.title());
            x
        }

        /// A screen with one window that is not the browser's.
        pub(crate) fn without_browser() -> FakeX {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "kindled-x-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let listener = UnixListener::bind(dir.join("X0")).unwrap();
            let state = Arc::new(Mutex::new(State {
                quirk: Quirk::Healthy,
                atoms: Vec::new(),
                windows: Vec::new(),
                connections: 0,
                writes: 0,
                history: Vec::new(),
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let server = {
                let (state, stop) = (state.clone(), stop.clone());
                std::thread::spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        lock(&state).connections += 1;
                        // An error only means that the client has left.
                        let _ = converse(stream.unwrap(), &state);
                    }
                })
            };
            let x = FakeX {
                dir,
                state,
                stop,
                server: Some(server),
            };
            x.add_window(0x20_0001, 1272, b"awesome\0awesome\0", "L:C_N:titleBar");
            x
        }

        pub(crate) fn add_browser_window(&self, id: u32, width: u16, title: &str) {
            self.add_window(
                id,
                width,
                b"chromium-kindle_browser\0chromium-kindle_browser\0",
                title,
            );
        }

        fn add_window(&self, id: u32, width: u16, class: &[u8], title: &str) {
            let mut state = lock(&self.state);
            let (net, utf8) = (atom(&mut state, "_NET_WM_NAME"), atom(&mut state, "UTF8_STRING"));
            state.windows.push(Window {
                id,
                width,
                mapped: true,
                properties: BTreeMap::from([
                    (WM_CLASS, (STRING, class.to_vec())),
                    (net, (utf8, title.as_bytes().to_vec())),
                ]),
            });
        }

        /// An alert of the Kindle's, on the screen or not.
        pub(crate) fn add_alert(&self, id: u32, mapped: bool) {
            self.add_window(id, 1000, b"webreader\0webreader\0", "L:D_N:pillowAlert_ID:com.lab126.pillow");
            self.map(id, mapped);
        }

        /// Shows a window, or hides it.
        pub(crate) fn map(&self, id: u32, mapped: bool) {
            if let Some(window) = find(&mut lock(&self.state), id) {
                window.mapped = mapped;
            }
        }

        pub(crate) fn socket(&self) -> PathBuf {
            self.dir.join("X0")
        }

        /// The bars the browser's title asks for; `None` without a browser or
        /// with a title that is none of ours.
        pub(crate) fn shown(&self) -> Option<Bars> {
            self.shown_by(BROWSER)
        }

        pub(crate) fn shown_by(&self, window: u32) -> Option<Bars> {
            let net = atom(&mut lock(&self.state), "_NET_WM_NAME");
            self.properties(window)
                .get(&net)
                .and_then(|(_, title)| known(title))
        }

        /// Every property of a window; empty when there is no such window.
        pub(crate) fn properties(&self, window: u32) -> Properties {
            lock(&self.state)
                .windows
                .iter()
                .find(|w| w.id == window)
                .map(|w| w.properties.clone())
                .unwrap_or_default()
        }

        /// The bars written to the browser's title, in order.
        pub(crate) fn history(&self) -> Vec<Bars> {
            lock(&self.state).history.clone()
        }

        pub(crate) fn connections(&self) -> usize {
            lock(&self.state).connections
        }

        /// How many requests asked for a property to be changed or deleted.
        pub(crate) fn writes(&self) -> usize {
            lock(&self.state).writes
        }

        /// Puts a new browser window in the place of the old one, if there was
        /// one: a browser that has just started, or another firmware's.
        pub(crate) fn set_title(&self, title: &str) {
            lock(&self.state).windows.retain(|w| w.id != BROWSER);
            self.add_browser_window(BROWSER, 1272, title);
        }

        /// Leaves the browser's window without a title, as it is for a moment
        /// after its creation.
        pub(crate) fn remove_title(&self) {
            let mut state = lock(&self.state);
            let net = atom(&mut state, "_NET_WM_NAME");
            if let Some(window) = find(&mut state, BROWSER) {
                window.properties.remove(&net);
            }
        }

        pub(crate) fn behave(&self, quirk: Quirk) {
            lock(&self.state).quirk = quirk;
        }

        /// From now on the server accepts connections and never answers.
        pub(crate) fn break_down(&self) {
            self.behave(Quirk::Silent);
        }
    }

    impl Drop for FakeX {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(self.socket());
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn atom(state: &mut State, name: &str) -> u32 {
        let at = match state.atoms.iter().position(|known| known == name) {
            Some(at) => at,
            None => {
                state.atoms.push(name.to_string());
                state.atoms.len() - 1
            }
        };
        FIRST_ATOM + at as u32
    }

    fn greeting() -> Vec<u8> {
        let mut body = vec![0u8; 32];
        body[16] = 5; // the vendor's name
        body[20] = 1; // screens
        body[21] = 2; // pixmap formats
        body.extend(b"Elmer\0\0\0");
        body.extend([0u8; 16]);
        body.extend(ROOT.to_le_bytes());
        body.extend([0u8; 36]);
        let mut out = vec![1, 0, 11, 0, 0, 0];
        out.extend(((body.len() / 4) as u16).to_le_bytes());
        out.extend(body);
        out
    }

    fn converse(mut stream: UnixStream, state: &Mutex<State>) -> io::Result<()> {
        let mut hello = [0u8; 12];
        stream.read_exact(&mut hello)?;
        assert_eq!(hello, [b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let quirk = lock(state).quirk;
        match quirk {
            Quirk::Silent => {
                io::copy(&mut stream, &mut io::sink())?;
                return Ok(());
            }
            Quirk::Slow => {
                for byte in greeting() {
                    stream.write_all(&[byte])?;
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            Quirk::Unfriendly => return stream.write_all(&[0, 0, 11, 0, 0, 0, 0, 0]),
            Quirk::AbsurdGreeting => {
                return stream.write_all(&[1, 0, 11, 0, 0, 0, 0xff, 0xff]);
            }
            _ => stream.write_all(&greeting())?,
        }
        let mut sequence = 0u16;
        loop {
            let mut head = [0u8; 4];
            stream.read_exact(&mut head)?;
            let units = u16::from_le_bytes([head[2], head[3]]);
            let mut body = vec![0u8; (usize::from(units) - 1) * 4];
            stream.read_exact(&mut body)?;
            sequence = sequence.wrapping_add(1);
            let opcode = head[0];

            let mut state = lock(state);
            if quirk == Quirk::LosesBrowser(opcode) {
                state.windows.retain(|w| w.id != BROWSER);
            }
            let answer = match quirk {
                Quirk::Refuses(refused, code) if refused == opcode => Err(code),
                _ => serve(&mut state, opcode, &body),
            };
            drop(state);

            if quirk == Quirk::Chatty {
                // A keymap event (no sequence number), one sent by another
                // client, and a generic one with 8 more bytes.
                let mut events = [0u8; 104];
                events[0] = 11;
                events[1..32].fill(0xff);
                events[32] = 0x80 | 33;
                events[64] = GENERIC_EVENT;
                events[68] = 2;
                events[96..].fill(1);
                stream.write_all(&events)?;
            }
            match answer {
                Err(code) => {
                    let mut error = [0u8; 32];
                    error[1] = code;
                    error[2..4].copy_from_slice(&sequence.to_le_bytes());
                    error[10] = opcode;
                    stream.write_all(&error)?;
                }
                Ok(None) => {}
                Ok(Some((mut head, body))) => {
                    head[0] = REPLY;
                    head[2..4].copy_from_slice(&sequence.to_le_bytes());
                    head[4..8].copy_from_slice(&((body.len() / 4) as u32).to_le_bytes());
                    if quirk == Quirk::CutsOff(opcode) {
                        return stream.write_all(&head[..20]);
                    }
                    if quirk == Quirk::Absurd(opcode) {
                        head[4..8].fill(0xff);
                        return stream.write_all(&head);
                    }
                    if quirk == Quirk::Hollow(opcode) {
                        head[4..8].fill(0);
                        stream.write_all(&head)?;
                        continue;
                    }
                    stream.write_all(&head)?;
                    stream.write_all(&body)?;
                }
            }
        }
    }

    type Answer = Option<([u8; 32], Vec<u8>)>;

    /// One request on the kept windows: its answer, `None` for a request that
    /// has none, or an error code.
    fn serve(state: &mut State, opcode: u8, body: &[u8]) -> Result<Answer, u8> {
        let word = |at: usize| u32_at(body, at * 4).unwrap();
        let mut head = [0u8; 32];
        let mut rest = Vec::new();
        match opcode {
            INTERN_ATOM => {
                let length = usize::from(u16_at(body, 0).unwrap());
                let name = std::str::from_utf8(&body[4..4 + length]).unwrap();
                head[8..12].copy_from_slice(&atom(state, name).to_le_bytes());
            }
            QUERY_TREE => {
                assert_eq!(word(0), ROOT);
                head[16..18].copy_from_slice(&(state.windows.len() as u16).to_le_bytes());
                for window in &state.windows {
                    rest.extend(window.id.to_le_bytes());
                }
            }
            GET_INPUT_FOCUS => {}
            GET_WINDOW_ATTRIBUTES => {
                let window = find(state, word(0)).ok_or(BAD_WINDOW)?;
                head[26] = if window.mapped { VIEWABLE } else { 0 };
                rest.resize(12, 0);
            }
            GET_GEOMETRY => {
                let window = find(state, word(0)).ok_or(BAD_DRAWABLE)?;
                head[16..18].copy_from_slice(&window.width.to_le_bytes());
            }
            GET_PROPERTY => {
                let window = find(state, word(0)).ok_or(BAD_WINDOW)?;
                if let Some((kind, value)) = window.properties.get(&word(1)) {
                    head[1] = 8;
                    head[8..12].copy_from_slice(&kind.to_le_bytes());
                    head[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
                    rest.extend(value);
                    rest.resize(rest.len().next_multiple_of(4), 0);
                }
            }
            CHANGE_PROPERTY => {
                state.writes += 1;
                let net = atom(state, "_NET_WM_NAME");
                let window = find(state, word(0)).ok_or(BAD_WINDOW)?;
                assert_eq!(body[12], 8, "text is written in units of 8 bits");
                let value = body[20..20 + word(4) as usize].to_vec();
                let title = known(&value).filter(|_| word(0) == BROWSER && word(1) == net);
                window.properties.insert(word(1), (word(2), value));
                state.history.extend(title);
                return Ok(None);
            }
            DELETE_PROPERTY => {
                state.writes += 1;
                let window = find(state, word(0)).ok_or(BAD_WINDOW)?;
                window.properties.remove(&word(1));
                return Ok(None);
            }
            other => panic!("the fake X server does not know request {other}"),
        }
        Ok(Some((head, rest)))
    }

    fn find(state: &mut State, id: u32) -> Option<&mut Window> {
        state.windows.iter_mut().find(|w| w.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeX, Quirk, BROWSER};
    use super::*;

    const FOREIGN: &str = "L:A_N:application_ID:com.example.browser_PC:TS";

    fn config(x: &FakeX) -> Config {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        config.fullscreen = true;
        config.home = true;
        config.lipc = true;
        config.x_socket = x.socket();
        config
    }

    fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
        let started = Instant::now();
        while !holds() {
            assert!(started.elapsed() < Duration::from_secs(30), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asks a misbehaving server for the whole screen and returns the problem.
    /// The conversation must end within its budget, plus room for a busy
    /// machine.
    fn trouble(quirk: Quirk) -> String {
        let x = FakeX::with_browser();
        x.behave(quirk);
        let started = Instant::now();
        let done = apply(&x.socket(), Bars::None, Reach::Browser);
        let took = started.elapsed();
        assert!(took < BUDGET + TIMEOUT + Duration::from_secs(2), "{quirk:?}: {took:?}");
        match done {
            Err(Problem::X(why)) => why,
            other => panic!("{quirk:?}: {other:?}"),
        }
    }

    #[test]
    fn an_alert_is_up_only_while_its_window_is_on_the_screen() {
        let x = FakeX::with_browser();
        let mut config = config(&x);
        // The full screen has nothing to do with it.
        config.fullscreen = false;
        assert_eq!(alert_up(&config), Ok(false));
        x.add_alert(0x60_0001, false);
        assert_eq!(alert_up(&config), Ok(false));
        x.map(0x60_0001, true);
        assert_eq!(alert_up(&config), Ok(true));
        x.map(0x60_0001, false);
        assert_eq!(alert_up(&config), Ok(false));
        assert_eq!(x.writes(), 0, "it only looks");

        // A window that is gone meanwhile, and a server that is in trouble.
        x.map(0x60_0001, true);
        x.behave(Quirk::LosesBrowser(GET_PROPERTY));
        assert_eq!(alert_up(&config), Ok(true));
        x.behave(Quirk::CutsOff(GET_WINDOW_ATTRIBUTES));
        assert!(matches!(alert_up(&config), Err(Problem::X(_))));
        config.x_socket = Path::new("/no/such/socket").to_path_buf();
        assert_eq!(alert_up(&config), Err(Problem::NoSocket));
    }

    #[test]
    fn the_stock_window_goes_full_and_comes_back_exactly_as_it_was() {
        let x = FakeX::with_browser();
        let config = config(&x);
        let stock = x.properties(BROWSER);

        assert_eq!(set(&config, Bars::None), Ok(Outcome::Changed));
        assert_eq!(x.shown(), Some(Bars::None));
        // Both names carry the title; WM_NAME is a plain string.
        let title = b"L:A_N:application_PC:N_ID:com.lab126.browser_O:U_WT:true".to_vec();
        assert_eq!(x.properties(BROWSER).get(&WM_NAME), Some(&(STRING, title)));

        assert_eq!(set(&config, Bars::Status), Ok(Outcome::Changed));
        assert_eq!(x.shown(), Some(Bars::Status));

        assert_eq!(set(&config, Bars::Stock), Ok(Outcome::Changed));
        assert_eq!(x.properties(BROWSER), stock);

        set(&config, Bars::None).unwrap();
        assert_eq!(restore(&config), Ok(Outcome::Changed));
        assert_eq!(x.properties(BROWSER), stock);
    }

    #[test]
    fn a_window_that_already_has_the_title_is_not_written_to() {
        let x = FakeX::with_browser();
        let config = config(&x);
        assert_eq!(set(&config, Bars::Stock), Ok(Outcome::Already));
        assert_eq!(restore(&config), Ok(Outcome::Already));
        assert_eq!(x.writes(), 0);

        set(&config, Bars::None).unwrap();
        let writes = x.writes();
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Already));
        assert_eq!(x.writes(), writes);
    }

    #[test]
    fn a_title_that_only_one_of_the_two_names_has_is_completed() {
        let x = FakeX::with_browser();
        let config = config(&x);
        // The main title is the wanted one and WM_NAME is missing.
        x.set_title(Bars::None.title());
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Changed));
        assert!(x.properties(BROWSER).contains_key(&WM_NAME));
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Already));
    }

    #[test]
    fn a_new_browser_process_gets_the_whole_screen_again() {
        let x = FakeX::with_browser();
        let config = config(&x);
        set(&config, Bars::None).unwrap();
        x.set_title(Bars::Stock.title());
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Changed));
        assert_eq!(x.shown(), Some(Bars::None));
    }

    #[test]
    fn without_a_browser_window_nothing_is_written() {
        let x = FakeX::without_browser();
        let config = config(&x);
        assert_eq!(set(&config, Bars::None), Ok(Outcome::NoWindow));
        assert_eq!(restore(&config), Ok(Outcome::NoWindow));
        assert_eq!(x.writes(), 0);
    }

    #[test]
    fn an_unknown_title_is_left_alone() {
        let x = FakeX::with_browser();
        let config = config(&x);
        for title in [FOREIGN, "Serena", "L:D_N:dialog_ID:com.lab126.browser"] {
            x.set_title(title);
            for bars in [Bars::None, Bars::Status, Bars::Stock] {
                assert_eq!(set(&config, bars), Err(Problem::Unknown), "{title}");
            }
            // It has bars of its own, so there is nothing to give back.
            assert_eq!(restore(&config), Ok(Outcome::Already), "{title}");
        }
        assert_eq!(x.writes(), 0);
    }

    #[test]
    fn a_window_that_has_no_title_yet_counts_as_no_window() {
        let x = FakeX::with_browser();
        let config = config(&x);
        let leave_untitled: [fn(&FakeX); 2] = [|x| x.remove_title(), |x| x.set_title("")];
        for untitled in leave_untitled {
            untitled(&x);
            assert_eq!(set(&config, Bars::None), Ok(Outcome::NoWindow));
            assert_eq!(restore(&config), Ok(Outcome::NoWindow));
        }
        assert_eq!(x.writes(), 0);

        // The browser has got round to it.
        x.set_title(Bars::Stock.title());
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Changed));
    }

    #[test]
    fn giving_the_bars_back_changes_only_a_title_written_by_folio() {
        let x = FakeX::with_browser();
        let config = config(&x);
        // Recognisably the browser, on a firmware with one more key.
        x.set_title("L:A_N:application_PC:TS_ID:com.lab126.browser_WT:true_GS:false");
        assert_eq!(restore(&config), Ok(Outcome::Already));
        assert_eq!(x.writes(), 0);
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Changed));
        assert_eq!(restore(&config), Ok(Outcome::Changed));
        assert_eq!(x.shown(), Some(Bars::Stock));
    }

    #[test]
    fn a_1x1_sibling_of_the_same_class_is_ignored() {
        let x = FakeX::without_browser();
        let config = config(&x);
        x.add_browser_window(7, 1, Bars::Stock.title());
        assert_eq!(set(&config, Bars::None), Ok(Outcome::NoWindow));

        x.set_title(Bars::Stock.title());
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Changed));
        assert_eq!(x.shown(), Some(Bars::None));
        assert_eq!(x.shown_by(7), Some(Bars::Stock));
    }

    #[test]
    fn two_browser_windows_are_both_changed() {
        let x = FakeX::with_browser();
        let config = config(&x);
        x.add_browser_window(7, 1272, Bars::Stock.title());
        // A third one that is not understood stays as it is.
        x.add_browser_window(8, 1272, FOREIGN);
        let foreign = x.properties(8);
        for bars in [Bars::None, Bars::Stock] {
            assert_eq!(set(&config, bars), Ok(Outcome::Changed));
            assert_eq!((x.shown(), x.shown_by(7)), (Some(bars), Some(bars)));
        }
        assert_eq!(x.properties(8), foreign);
    }

    #[test]
    fn a_window_that_disappears_meanwhile_is_skipped() {
        for request in [GET_PROPERTY, GET_GEOMETRY, CHANGE_PROPERTY] {
            let x = FakeX::with_browser();
            let config = config(&x);
            x.behave(Quirk::LosesBrowser(request));
            assert_eq!(set(&config, Bars::None), Ok(Outcome::NoWindow), "{request}");

            let x = FakeX::with_browser();
            x.add_browser_window(7, 1272, Bars::Stock.title());
            x.behave(Quirk::LosesBrowser(request));
            let done = apply(&x.socket(), Bars::None, Reach::Browser);
            assert_eq!(done, Ok(Outcome::Changed), "{request}");
            assert_eq!(x.shown_by(7), Some(Bars::None), "{request}");
        }
    }

    #[test]
    fn an_x_error_is_a_problem_that_names_the_request() {
        for request in [
            INTERN_ATOM,
            QUERY_TREE,
            GET_PROPERTY,
            GET_GEOMETRY,
            CHANGE_PROPERTY,
            GET_INPUT_FOCUS,
        ] {
            assert_eq!(
                trouble(Quirk::Refuses(request, 11)),
                format!("the X server refused request {request} (error 11)")
            );
        }
        assert_eq!(
            trouble(Quirk::Unfriendly),
            "the X server refused the connection"
        );
    }

    #[test]
    fn a_change_that_cannot_be_confirmed_is_taken_back() {
        let x = FakeX::with_browser();
        let config = config(&x);
        x.behave(Quirk::Refuses(GET_INPUT_FOCUS, 17));
        assert!(matches!(set(&config, Bars::None), Err(Problem::X(_))));
        assert_eq!(x.history(), [Bars::None, Bars::Stock]);
        assert_eq!(x.shown(), Some(Bars::Stock));
    }

    #[test]
    fn a_truncated_answer_is_a_problem() {
        for request in [
            INTERN_ATOM,
            QUERY_TREE,
            GET_PROPERTY,
            GET_GEOMETRY,
            GET_INPUT_FOCUS,
        ] {
            let why = trouble(Quirk::CutsOff(request));
            assert!(why.contains("connection"), "{request}: {why}");
        }
        // Complete answers that promise more than they hold.
        for request in [QUERY_TREE, GET_PROPERTY] {
            let why = trouble(Quirk::Hollow(request));
            assert!(why.contains("cut short"), "{request}: {why}");
        }
    }

    #[test]
    fn an_absurd_length_is_refused() {
        for quirk in [
            Quirk::AbsurdGreeting,
            Quirk::Absurd(INTERN_ATOM),
            Quirk::Absurd(QUERY_TREE),
            Quirk::Absurd(GET_PROPERTY),
        ] {
            let why = trouble(quirk);
            assert!(why.contains("absurdly long"), "{quirk:?}: {why}");
        }
    }

    #[test]
    fn a_silent_or_slow_server_does_not_hold_the_page_up() {
        assert_eq!(trouble(Quirk::Silent), "the X server does not answer");
        assert_eq!(trouble(Quirk::Slow), "the X server answers too slowly");

        let x = FakeX::with_browser();
        let config = config(&x);
        x.break_down();
        assert!(matches!(set(&config, Bars::None), Err(Problem::X(_))));
        assert!(matches!(restore(&config), Err(Problem::X(_))));
    }

    #[test]
    fn events_between_the_answers_are_passed_over() {
        let x = FakeX::with_browser();
        let config = config(&x);
        x.behave(Quirk::Chatty);
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Changed));
        assert_eq!(x.shown(), Some(Bars::None));
        assert_eq!(set(&config, Bars::None), Ok(Outcome::Already));
    }

    #[test]
    fn with_a_switch_off_no_connection_is_made() {
        let x = FakeX::with_browser();
        let on = config(&x);
        assert!(enabled(&on));
        let switches: [fn(&mut Config); 3] = [
            |c| c.fullscreen = false,
            |c| c.home = false,
            |c| c.lipc = false,
        ];
        for turn_off in switches {
            let mut off = on.clone();
            turn_off(&mut off);
            assert!(!enabled(&off));
            assert!(!start_guard(&off));
            for bars in [Bars::None, Bars::Status, Bars::Stock] {
                assert_eq!(set(&off, bars), Err(Problem::Off));
            }
        }
        assert_eq!(x.connections(), 0);
    }

    #[test]
    fn giving_the_bars_back_does_not_ask_the_switch() {
        let x = FakeX::with_browser();
        let mut config = config(&x);
        set(&config, Bars::None).unwrap();
        config.fullscreen = false;
        assert_eq!(restore(&config), Ok(Outcome::Changed));
        assert_eq!(x.shown(), Some(Bars::Stock));
    }

    #[test]
    fn a_server_that_is_not_there_is_told_apart_from_one_that_fails() {
        let x = FakeX::with_browser();
        let mut config = config(&x);
        assert!(socket_present(&config));
        x.break_down();
        assert!(matches!(set(&config, Bars::None), Err(Problem::X(_))));

        config.x_socket = x.socket().with_file_name("X1");
        assert!(!socket_present(&config));
        assert_eq!(set(&config, Bars::None), Err(Problem::NoSocket));
        leave_a_dead_socket(&config.x_socket);
        assert!(socket_present(&config));
        assert_eq!(set(&config, Bars::None), Err(Problem::NoSocket));
    }

    /// The file of a server that was killed: nobody listens, nobody removed it.
    fn leave_a_dead_socket(path: &Path) {
        drop(std::os::unix::net::UnixListener::bind(path).unwrap());
    }

    #[test]
    fn the_guard_restores_the_bars_when_its_input_ends_and_not_before() {
        let x = FakeX::with_browser();
        let config = config(&x);
        set(&config, Bars::None).unwrap();
        let (mut daemon, guard) = UnixStream::pair().unwrap();
        let guarding = {
            let config = config.clone();
            std::thread::spawn(move || guard_until_end(&config, guard, RETRY, PATIENCE, || false))
        };
        daemon.write_all(b"still here").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(x.shown(), Some(Bars::None));

        drop(daemon);
        guarding.join().unwrap();
        assert_eq!(x.shown(), Some(Bars::Stock));
    }

    /// The pause between two attempts in the tests of the guard.
    const SHORT_PAUSE: Duration = Duration::from_millis(20);

    #[test]
    fn the_guard_keeps_trying_until_the_x_server_answers_again() {
        let x = FakeX::with_browser();
        let config = config(&x);
        set(&config, Bars::None).unwrap();
        x.break_down();
        let before = x.connections();
        let guarding = std::thread::spawn(move || {
            guard_until_end(&config, io::empty(), SHORT_PAUSE, PATIENCE, || false)
        });
        eventually("the guard gave up", || x.connections() >= before + 3);
        assert_eq!(x.shown(), Some(Bars::None));

        x.behave(Quirk::Healthy);
        guarding.join().unwrap();
        assert_eq!(x.shown(), Some(Bars::Stock));
    }

    #[test]
    fn the_guard_does_not_wait_for_a_server_or_a_browser_that_is_gone() {
        let over = || -> bool { panic!("there was a second attempt") };
        let x = FakeX::without_browser();
        let mut config = config(&x);
        guard_until_end(&config, io::empty(), SHORT_PAUSE, PATIENCE, over);
        config.x_socket = x.socket().with_file_name("X1");
        guard_until_end(&config, io::empty(), SHORT_PAUSE, PATIENCE, over);
        leave_a_dead_socket(&config.x_socket);
        guard_until_end(&config, io::empty(), SHORT_PAUSE, PATIENCE, over);
    }

    #[test]
    fn the_guard_gives_up_when_its_patience_ends() {
        let x = FakeX::with_browser();
        let config = config(&x);
        x.break_down();
        // Long enough for a second attempt on a busy machine.
        let patience = Duration::from_secs(4);
        let started = Instant::now();
        guard_until_end(&config, io::empty(), SHORT_PAUSE, patience, || false);
        assert!(x.connections() >= 2, "{}", x.connections());
        assert!(started.elapsed() >= patience);
    }

    #[test]
    fn a_late_guard_leaves_the_full_screen_of_a_new_daemon_alone() {
        let x = FakeX::with_browser();
        let config = config(&x);
        set(&config, Bars::None).unwrap();
        x.break_down();
        // The first attempt fails; a second one would not.
        let new_daemon = || {
            x.behave(Quirk::Healthy);
            true
        };
        guard_until_end(&config, io::empty(), SHORT_PAUSE, PATIENCE, new_daemon);
        assert_eq!(x.shown(), Some(Bars::None));
    }

    #[test]
    fn a_guard_from_memory_has_neither_the_binarys_name_nor_the_daemons_directory() {
        let copy = memory_copy("/bin/sh").unwrap();
        // The path that cannot be started stands for a copy that may not run.
        let programs = ["/nonexistent-program", &path_in_child(&copy)];
        let mut child = spawn_guard(&programs, &["-c", "read line"]).unwrap();
        // It runs on its own: the daemon need not keep the copy open.
        drop(copy);
        // The child can still show the program it was started by for a moment.
        let exe = format!("/proc/{}/exe", child.id());
        eventually("the guard does not run from the copy", || {
            let link = std::fs::read_link(&exe).unwrap();
            let name = link.file_name().unwrap().to_string_lossy();
            name.starts_with("memfd:screen-guard")
        });
        let directory = std::fs::read_link(format!("/proc/{}/cwd", child.id())).unwrap();
        assert_eq!(directory, Path::new("/"));
        assert!(child.try_wait().unwrap().is_none());

        drop(child.stdin.take());
        child.wait().unwrap();
    }

    #[test]
    fn the_guard_sees_the_daemon_end_even_while_another_child_lives_on() {
        let x = FakeX::with_browser();
        let config = config(&x);
        static LIVE: Guard = Guard::new();
        let mark = x.socket().with_file_name("ended");
        let script = format!("cat; : > '{}'", mark.display());
        assert!(LIVE.start(&["sh"], &["-c", &script], &config));
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!mark.exists());
        assert!(LIVE.ready());

        // What the kernel does when the daemon is gone.
        drop(LIVE.line.lock().unwrap().take());
        eventually("the guard did not see the end of its input", || mark.exists());
        other.kill().unwrap();
        other.wait().unwrap();
        eventually("the end of the guard was not noticed", || !LIVE.ready());
    }

    #[test]
    fn a_guard_that_ends_too_early_turns_the_feature_off_and_gives_the_bars_back() {
        let x = FakeX::with_browser();
        let config = config(&x);
        set(&config, Bars::None).unwrap();
        static SHORT: Guard = Guard::new();
        SHORT.start(&["sh"], &["-c", "exit 1"], &config);
        eventually("the bars did not come back", || {
            !SHORT.ready() && x.shown() == Some(Bars::Stock)
        });
        // It is not started again behind the owner's back.
        assert!(!SHORT.start(&["sh"], &["-c", "cat"], &config));
    }

    #[test]
    fn the_bars_come_back_after_a_lost_guard_even_if_the_x_server_fails_at_first() {
        let x = FakeX::with_browser();
        let config = config(&x);
        set(&config, Bars::None).unwrap();
        x.break_down();
        let before = x.connections();
        static LOST: Guard = Guard::new();
        LOST.start(&["sh"], &["-c", "exit 1"], &config);
        eventually("nothing was tried", || x.connections() > before);
        x.behave(Quirk::Healthy);
        eventually("the bars did not come back", || x.shown() == Some(Bars::Stock));
    }

    #[test]
    fn a_guard_that_cannot_start_turns_the_feature_off() {
        let x = FakeX::with_browser();
        static MISSING: Guard = Guard::new();
        assert!(!MISSING.start(&["/nonexistent-program"], &[], &config(&x)));
        assert!(!MISSING.ready());
    }
}
