//! Is there a network? What the Kindle itself says, never a guess from a
//! failed request (`OFFLINE=1`, with `HOME=1` and `LIPC=1`).
//!
//! Three things live here:
//!   * [`state`]: two properties of the firmware, asked through lipc.rs and
//!     remembered for a few seconds. With the switch off, or when the Kindle
//!     cannot be asked, the answer is `Online`: then nothing changes for
//!     anybody;
//!   * [`listen`]: one `lipc-wait-event` child that prints a line when Wi-Fi
//!     changes. Its thread only ends the wait of the sync loop, which then
//!     asks [`state`] itself;
//!   * [`watch_alert`]: in airplane mode a browser that is started asks the
//!     system for a connection, and the system lays the question "Do you want
//!     to turn Airplane Mode off?" over our page. The browser waits for the
//!     answer, so no link works before it. For some seconds after a start the
//!     windows on the screen are looked at, and the question is answered. It
//!     asks again at every page load, so home.rs starts a watch for one too;
//!     swap.rs sees to it that there are few.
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

use std::os::unix::io::AsRawFd;
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::home_watch::{FdSource, Poll, Source};
use crate::{guard, lipc, screen, signals};

/// How long an answer of the Kindle's is good for.
const FRESH: Duration = Duration::from_secs(3);
/// How long after `Turn on Wi-Fi` a page goes on looking for the network. At
/// home it is there within about 8 s.
const CONNECT_WITHIN: Duration = Duration::from_secs(90);
/// A child that has ended is started again after this long, and one that never
/// says anything ever later.
const LISTEN_AGAIN: Duration = Duration::from_secs(5);
const LISTEN_AGAIN_MAX: Duration = Duration::from_secs(5 * 60);
/// The longest one child runs (`lipc-wait-event -s`). It ends with the daemon
/// anyway; this only bounds one that somehow does not.
const CHILD_CAP: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The longest wait for a line; a stop is noticed in between.
const IDLE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    #[default]
    Online,
    /// Wi-Fi is on, but the Kindle is connected to nothing.
    Disconnected,
    /// Airplane mode: Wi-Fi is switched off.
    Airplane,
}

type Known = Mutex<Option<(Instant, Network)>>;
static KNOWN: Known = Mutex::new(None);
/// When `Turn on Wi-Fi` was last tapped; `None` once a sync has ended since.
static PRESSED: Mutex<Option<Instant>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// What `state` answers in this thread (a test's choice).
    static PRETENDED: std::cell::Cell<Option<Network>> = const { std::cell::Cell::new(None) };
    /// How many watches for the alert this thread WOULD have started.
    pub static WATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Answers `state` in this test's thread; `None`: the Kindle cannot be asked.
#[cfg(test)]
pub fn pretend(state: Option<Network>) {
    PRETENDED.with(|pretended| pretended.set(state));
}

fn hold<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `OFFLINE=1` and the two switches it needs.
pub fn enabled(config: &Config) -> bool {
    config.offline && config.home && config.lipc
}

/// What the Kindle says about its network. `Online` when the feature is off,
/// on a paused device (nothing is spawned there) and when it does not say.
pub fn state(config: &Config) -> Network {
    if !enabled(config) || guard::locally_paused(config) {
        return Network::Online;
    }
    #[cfg(test)]
    {
        PRETENDED.with(|pretended| pretended.get()).unwrap_or_default()
    }
    #[cfg(not(test))]
    {
        cached(&KNOWN, Instant::now(), &|| ask(config))
    }
}

/// The next `state` asks the Kindle again.
pub fn forget() {
    *hold(&KNOWN) = None;
}

/// The answer in `known` while it is fresh, else a new one. The lock is held
/// while the Kindle is asked: a second thread waits for the same answer.
fn cached(known: &Known, now: Instant, ask: &dyn Fn() -> Network) -> Network {
    let mut known = hold(known);
    if let Some((at, state)) = *known {
        if now.saturating_duration_since(at) < FRESH {
            return state;
        }
    }
    let state = ask();
    *known = Some((now, state));
    state
}

/// `wirelessEnable` is `0` in airplane mode. `cmState` is `CONNECTED`, or
/// `NA`, `PENDING` or `READY` without a network. A property that cannot be read
/// says nothing.
fn ask(config: &Config) -> Network {
    match lipc::wireless_enable(config).as_deref() {
        None => return Network::Online,
        Some("0") => return Network::Airplane,
        Some(_) => {}
    }
    match lipc::connection_state(config).as_deref() {
        None | Some("CONNECTED") => Network::Online,
        Some(_) => Network::Disconnected,
    }
}

// ---- `Turn on Wi-Fi` --------------------------------------------------------------

/// Ends airplane mode. True: the Kindle has taken it. The network follows some
/// seconds later, and the sync with it.
pub fn turn_on(config: &Config) -> bool {
    if !enabled(config) || !lipc::turn_wireless_on(config) {
        return false;
    }
    *hold(&PRESSED) = Some(Instant::now());
    forget();
    true
}

/// `Turn on Wi-Fi` was tapped not long ago, and no sync has ended since.
pub fn pressed() -> bool {
    hold(&PRESSED).is_some_and(|at| at.elapsed() < CONNECT_WITHIN)
}

/// The same while there is no network yet: a page looks again by itself.
pub fn connecting(config: &Config) -> bool {
    pressed() && state(config) != Network::Online
}

/// A sync has ended: whoever turned Wi-Fi on sees how it went.
pub fn synced() {
    *hold(&PRESSED) = None;
}

// ---- the changes --------------------------------------------------------------------

/// Starts listening, for the life of the daemon. Without the thread a change
/// is noticed at the next look of the sync loop.
pub fn listen(config: &Config) {
    if !enabled(config) {
        return;
    }
    let config = config.clone();
    let started = std::thread::Builder::new()
        .name("network".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let spawn = || lipc::wait_network_events(&config, CHILD_CAP.as_secs());
            let changed = || {
                forget();
                signals::nudge();
            };
            run(&spawn, &changed, &signals::stopping, LISTEN_AGAIN);
        });
    if let Err(error) = started {
        logln!("network: cannot listen to Wi-Fi's changes ({error}); a sync starts a little later");
    }
}

/// The listening thread: one child after the other, until `over`.
fn run(
    spawn: &dyn Fn() -> Option<Child>,
    changed: &dyn Fn(),
    over: &dyn Fn() -> bool,
    again: Duration,
) {
    let mut said = false;
    let mut wait = again;
    while !over() {
        if let Some(mut child) = spawn() {
            if let Some(events) = child.stdout.take() {
                let mut source = FdSource::new(events.as_raw_fd());
                loop {
                    match source.poll(IDLE) {
                        // Which line it is does not matter: the Kindle is asked.
                        Poll::Data(_) => {
                            (said, wait) = (false, again);
                            changed();
                        }
                        Poll::Timeout if over() => break,
                        Poll::Timeout => {}
                        Poll::Closed => break,
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        if over() {
            return;
        }
        // Once, not each time, when the child ends as soon as it has started.
        if !said {
            logln!("network: the Kindle's Wi-Fi events have ended; asking for them again");
            said = true;
        }
        signals::sleep(wait);
        wait = wait.saturating_mul(2).min(LISTEN_AGAIN_MAX.max(again));
    }
}

// ---- the question over the browser --------------------------------------------------

/// The question comes about 1 s after the browser; a browser that is not
/// running yet takes some seconds more.
const WATCH_FOR: Duration = Duration::from_secs(12);
/// After an answer another one can come: a page of ours with an address from
/// outside in it asks once more.
const WATCH_AFTER: Duration = Duration::from_secs(6);
/// The alert is to be on the screen as briefly as possible, and it comes soon
/// or not at all: the windows are looked at often at first, then less often.
const QUICK: Duration = Duration::from_millis(100);
const QUICK_FOR: Duration = Duration::from_secs(4);
const STEP: Duration = Duration::from_millis(300);
const ANSWERS: usize = 3;
/// A dismissed question is off the screen within this long.
const GONE_WITHIN: Duration = Duration::from_secs(2);

/// The clock and the screen, injectable for tests.
trait World {
    fn now(&self) -> Instant;
    fn pause(&self, wait: Duration);
    /// Is an alert of the system's on the screen?
    fn alert_up(&self) -> bool;
    /// Is it airplane mode at this very moment?
    fn airplane(&self) -> bool;
    /// Takes the question away and, once `gone` says so, lets the browser go
    /// on. False: it was not answered.
    fn answer(&self, gone: &dyn Fn() -> bool) -> bool;
    /// Another watch has taken over, or the daemon stops.
    fn over(&self) -> bool;
}

struct Device<'a> {
    config: &'a Config,
    turn: u64,
}

impl World for Device<'_> {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn pause(&self, wait: Duration) {
        std::thread::sleep(wait);
    }
    fn alert_up(&self) -> bool {
        // An X server that does not answer shows nothing that could be answered.
        screen::alert_up(self.config).unwrap_or(false)
    }
    fn airplane(&self) -> bool {
        forget();
        state(self.config) == Network::Airplane
    }
    fn answer(&self, gone: &dyn Fn() -> bool) -> bool {
        lipc::answer_airplane_alert(self.config, gone)
    }
    fn over(&self) -> bool {
        signals::stopping() || TURN.load(Ordering::SeqCst) != self.turn
    }
}

fn after(at: Instant, wait: Duration) -> Instant {
    at.checked_add(wait).unwrap_or(at)
}

/// Looks for the question until the time is over, and answers it at most
/// `ANSWERS` times. Nothing is sent while no alert is up, or with Wi-Fi on.
/// An alert that stays although the question was dismissed is another one:
/// the browser is not told anything then.
fn watch(world: &dyn World) -> usize {
    let mut answered = 0usize;
    let mut until = after(world.now(), WATCH_FOR);
    let mut quick = after(world.now(), QUICK_FOR);
    while answered < ANSWERS && world.now() < until && !world.over() {
        if world.alert_up() && world.airplane() {
            let gone = || {
                let limit = after(world.now(), GONE_WITHIN);
                while world.alert_up() {
                    if world.now() >= limit {
                        return false;
                    }
                    world.pause(QUICK);
                }
                true
            };
            if world.answer(&gone) {
                answered = answered.saturating_add(1);
                until = until.max(after(world.now(), WATCH_AFTER));
                quick = quick.max(after(world.now(), QUICK_FOR));
            }
        }
        world.pause(if world.now() < quick { QUICK } else { STEP });
    }
    answered
}

/// The watch that counts; an older one ends.
static TURN: AtomicU64 = AtomicU64::new(0);
static WATCH: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// The browser has just been started, or loads a page: in airplane mode its
/// question is looked for, on a thread of its own.
pub fn watch_alert(config: &Config) {
    if state(config) != Network::Airplane {
        return;
    }
    #[cfg(test)]
    {
        WATCHES.with(|watches| watches.set(watches.get() + 1));
    }
    if cfg!(test) {
        return;
    }
    let turn = TURN.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    let config = config.clone();
    let started = std::thread::Builder::new()
        .name("alert".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let answered = watch(&Device { config: &config, turn });
            if answered > 0 {
                logln!("network: answered the Kindle's question about airplane mode ({answered})");
            }
        });
    match started {
        Ok(watch) => *hold(&WATCH) = Some(watch),
        Err(error) => logln!("network: cannot look for the airplane mode question ({error})"),
    }
}

/// Waits for the end of the watch, if there is one. For `kindled home open`:
/// the watch would end with the process.
pub fn finish_watch() {
    let watch = hold(&WATCH).take();
    if let Some(watch) = watch {
        let _ = watch.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::path::Path;
    use std::process::{Command, Stdio};

    fn config() -> Config {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        (config.offline, config.home, config.lipc) = (true, true, true);
        config
    }

    fn says(wireless: Option<&'static str>, connection: Option<&'static str>) -> Network {
        lipc::NETWORK.with(|network| network.set((wireless, connection)));
        let state = ask(&config());
        lipc::NETWORK.with(|network| network.set((None, None)));
        state
    }

    #[test]
    fn the_two_properties_say_online_no_network_or_airplane() {
        assert_eq!(says(Some("1"), Some("CONNECTED")), Network::Online);
        for connection in ["NA", "PENDING", "READY"] {
            assert_eq!(says(Some("1"), Some(connection)), Network::Disconnected, "{connection}");
        }
        assert_eq!(says(Some("0"), Some("NA")), Network::Airplane);
        // Wi-Fi is off, whatever the other property still says.
        assert_eq!(says(Some("0"), Some("CONNECTED")), Network::Airplane);
        // A Kindle that does not answer is taken for one with a network.
        assert_eq!(says(None, None), Network::Online);
        assert_eq!(says(None, Some("NA")), Network::Online);
        assert_eq!(says(Some("1"), None), Network::Online);
    }

    #[test]
    fn without_the_switch_or_what_it_needs_there_is_always_a_network_and_nobody_is_asked() {
        pretend(Some(Network::Airplane));
        let before = lipc::SPAWNS.with(|n| n.get());
        assert_eq!(state(&config()), Network::Airplane);
        for off in [
            |config: &mut Config| config.offline = false,
            |config: &mut Config| config.home = false,
            |config: &mut Config| config.lipc = false,
        ] {
            let mut config = config();
            off(&mut config);
            assert_eq!(state(&config), Network::Online);
            assert!(!turn_on(&config));
        }
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), before);
        pretend(None);
        assert_eq!(state(&config()), Network::Online);
    }

    #[test]
    fn an_answer_is_good_for_three_seconds_and_for_no_longer() {
        let known: Known = Mutex::new(None);
        let asked = Cell::new(0);
        let answer = Cell::new(Network::Airplane);
        let ask = || {
            asked.set(asked.get() + 1);
            answer.get()
        };
        let start = Instant::now();
        assert_eq!(cached(&known, start, &ask), Network::Airplane);
        answer.set(Network::Online);
        assert_eq!(cached(&known, start + Duration::from_secs(2), &ask), Network::Airplane);
        assert_eq!(asked.get(), 1);
        assert_eq!(cached(&known, start + Duration::from_secs(3), &ask), Network::Online);
        assert_eq!(asked.get(), 2);
        // A change that was reported is seen at once.
        answer.set(Network::Disconnected);
        *hold(&known) = None;
        assert_eq!(cached(&known, start + Duration::from_secs(3), &ask), Network::Disconnected);
    }

    #[test]
    fn every_line_of_the_event_reader_tells_of_a_change_and_a_reader_that_ends_is_started_again() {
        let started = Cell::new(0);
        let told = Cell::new(0);
        let spawn = || {
            started.set(started.get() + 1);
            Command::new("sh")
                .args(["-c", "echo 'cmStateChange \"NA\"'"])
                .stdout(Stdio::piped())
                .spawn()
                .ok()
        };
        run(
            &spawn,
            &|| told.set(told.get() + 1),
            &|| told.get() >= 2,
            Duration::from_millis(1),
        );
        assert_eq!((started.get(), told.get()), (2, 2));
        // One that cannot be started is tried again too, without a line for each.
        let tries = Cell::new(0);
        run(
            &|| {
                tries.set(tries.get() + 1);
                None
            },
            &|| panic!("nothing has changed"),
            &|| tries.get() >= 3,
            Duration::from_millis(1),
        );
        assert_eq!(tries.get(), 3);
    }

    // ---- the question, on a clock of its own ----

    /// Alerts that come up at these milliseconds and go when they are
    /// dismissed (`stubborn`: they do not).
    struct Evening {
        start: Instant,
        passed: Cell<u64>,
        comes: RefCell<Vec<u64>>,
        stubborn: bool,
        airplane: bool,
        over_at: Option<u64>,
        sent: RefCell<Vec<(&'static str, u64)>>,
    }

    fn evening(comes: &[u64]) -> Evening {
        Evening {
            start: Instant::now(),
            passed: Cell::new(0),
            comes: RefCell::new(comes.to_vec()),
            stubborn: false,
            airplane: true,
            over_at: None,
            sent: RefCell::new(Vec::new()),
        }
    }

    impl World for Evening {
        fn now(&self) -> Instant {
            self.start + Duration::from_millis(self.passed.get())
        }
        fn pause(&self, wait: Duration) {
            self.passed.set(self.passed.get() + wait.as_millis() as u64);
        }
        fn alert_up(&self) -> bool {
            self.comes.borrow().first().is_some_and(|at| self.passed.get() >= *at)
        }
        fn airplane(&self) -> bool {
            self.airplane
        }
        fn answer(&self, gone: &dyn Fn() -> bool) -> bool {
            self.sent.borrow_mut().push(("dismiss", self.passed.get()));
            if !self.stubborn {
                self.comes.borrow_mut().remove(0);
            }
            if !gone() {
                return false;
            }
            self.sent.borrow_mut().push(("go on", self.passed.get()));
            true
        }
        fn over(&self) -> bool {
            self.over_at.is_some_and(|at| self.passed.get() >= at)
        }
    }

    fn sent(world: &Evening) -> Vec<&'static str> {
        world.sent.borrow().iter().map(|(what, _)| *what).collect()
    }

    #[test]
    fn the_question_is_answered_as_soon_as_it_is_up_and_looked_for_once_more() {
        let world = evening(&[1_000]);
        assert_eq!(watch(&world), 1);
        assert_eq!(sent(&world), ["dismiss", "go on"]);
        let at = world.sent.borrow()[0].1;
        assert!((1_000..=1_100).contains(&at), "on the screen for a tenth of a second: {at}");
        assert!(world.passed.get() >= 12_000);

        // The page's outside address brings it a second time, also when the
        // first one came late.
        let world = evening(&[1_000, 2_500]);
        assert_eq!(watch(&world), 2);
        assert_eq!(sent(&world), ["dismiss", "go on", "dismiss", "go on"]);
        let world = evening(&[11_000, 15_000]);
        assert_eq!(watch(&world), 2);
    }

    #[test]
    fn no_alert_and_no_airplane_mode_mean_that_nothing_is_sent() {
        let world = evening(&[]);
        assert_eq!(watch(&world), 0);
        assert!(sent(&world).is_empty());
        assert!((12_000..13_000).contains(&world.passed.get()));

        // Wi-Fi is on again: whatever is up is not the browser's question.
        let mut world = evening(&[1_000]);
        world.airplane = false;
        assert_eq!(watch(&world), 0);
        assert!(sent(&world).is_empty());

        // It comes long after the browser: not the browser's either.
        let world = evening(&[20_000]);
        assert_eq!(watch(&world), 0);
        assert!(sent(&world).is_empty());
    }

    #[test]
    fn the_browser_is_told_nothing_while_the_alert_stays_and_there_are_three_answers_at_most() {
        let mut world = evening(&[1_000]);
        world.stubborn = true;
        assert_eq!(watch(&world), 0);
        assert!(sent(&world).iter().all(|what| *what == "dismiss"));

        let world = evening(&[500, 1_000, 1_500, 2_000, 2_500]);
        assert_eq!(watch(&world), 3);
        assert_eq!(sent(&world).len(), 6);
    }

    #[test]
    fn a_newer_watch_ends_the_older_one() {
        let mut world = evening(&[5_000]);
        world.over_at = Some(2_000);
        assert_eq!(watch(&world), 0);
        assert!(world.passed.get() < 3_000);
    }

    #[test]
    fn starting_the_browser_starts_a_watch_only_in_airplane_mode() {
        let watches = || WATCHES.with(|watches| watches.get());
        let before = watches();
        for (network, more) in [
            (Some(Network::Online), 0),
            (Some(Network::Disconnected), 0),
            (None, 0),
            (Some(Network::Airplane), 1),
        ] {
            pretend(network);
            let at = watches();
            assert!(lipc::start_browser(&config(), "http://kindle:8765/x/home"));
            assert_eq!(watches(), at + more, "{network:?}");
        }
        // With the switch off, never; and a start that was refused has no question.
        let mut off = config();
        off.offline = false;
        assert!(lipc::start_browser(&off, "http://kindle:8765/x/home"));
        lipc::REFUSED.with(|refused| refused.set(Some("com.lab126.appmgrd")));
        assert!(!lipc::start_browser(&config(), "http://kindle:8765/x/home"));
        lipc::REFUSED.with(|refused| refused.set(None));
        assert_eq!(watches(), before + 1);
        pretend(None);
    }
}
