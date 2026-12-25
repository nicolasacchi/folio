//! Is there a network? What the Kindle itself says, never a guess from a
//! failed request (`OFFLINE=1`, with `HOME=1` and `LIPC=1`).
//!
//! Three things live here:
//!   * [`state`]: two properties of the firmware, asked through lipc.rs and
//!     remembered, so that a tap does not wait for them. With the switch off,
//!     or when the Kindle cannot be asked, the answer is `Online`: then nothing
//!     changes for anybody;
//!   * [`listen`]: one `lipc-wait-event` child that prints a line when Wi-Fi
//!     changes. Its thread asks the Kindle then, and ends the wait of the sync
//!     loop. It also asks now and then without a line, so that an answer is at
//!     hand for the next tap;
//!   * [`watch_alert`]: in airplane mode a browser that is started asks the
//!     system for a connection, and the system lays the question "Do you want
//!     to turn Airplane Mode off?" over our page. The browser waits for the
//!     answer, so no link works before it. For some seconds after a start the
//!     windows on the screen are looked at, and the question is answered. It
//!     asks again at every page load, so home.rs starts a watch for one too;
//!     swap.rs sees to it that there are few.
//!
//! **How long an answer can be wrong.** Without a listening child 3 s. With one:
//!   * after a line, for the moment it takes to ask. Where a property gets its
//!     new value later than the line comes, until the next look, 1 s or 4 s
//!     after the line;
//!   * when no line came although something changed, until somebody asks: the
//!     sync loop every `FAST_POLL` seconds, the listener twice a minute, a tap
//!     when neither did for 65 s. Time asleep counts, so after a night the
//!     first tap asks.
//!
//! A wrong `Online` costs a page load with the Kindle's question over it. That
//! load is remembered, and once airplane mode is noticed the question is looked
//! for and answered. A wrong `Airplane` or `Disconnected` hides the network from
//! the pages: Folio's catalog and a site show what is kept, and what is sent
//! waits. Nothing is lost by either.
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

/// How long an answer of the Kindle's is good for while nobody listens to its
/// changes, and for the sync loop in any case.
const FRESH: Duration = Duration::from_secs(3);
/// How long it is good for while the child listens. The listener asks again
/// after `RENEW` when nobody else has, so a tap finds an answer.
const HELD: Duration = Duration::from_secs(65);
const RENEW: Duration = Duration::from_secs(30);
/// The looks after a line, one after the other: the line can come before the
/// properties have their new values.
const SETTLE: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];
/// A page loaded this long before an answer without airplane mode was loaded
/// without it. Longer than the looks after a line go on.
const LOADED_WELL: Duration = Duration::from_secs(10);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    #[default]
    Online,
    /// Wi-Fi is on, but the Kindle is connected to nothing.
    Disconnected,
    /// Airplane mode: Wi-Fi is switched off.
    Airplane,
}

#[derive(Default)]
struct Known {
    /// The answer, and when it was asked for ([`since_boot`]).
    answer: Option<(Duration, Network)>,
    /// A child listens, so a change would have been told.
    heard: bool,
    /// Counts what makes an answer worthless. One that was asked for before is
    /// not kept.
    turn: u64,
    /// When the browser last loaded a page as if this was not airplane mode.
    loaded: Option<Duration>,
}

/// What the threads of the daemon know together.
struct Memory {
    known: Mutex<Known>,
    /// Held while the Kindle is asked: a second thread waits for the same
    /// answer. Whoever finds a known one does not wait.
    asking: Mutex<()>,
}

static MEMORY: Memory = Memory::new();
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

/// Time since the Kindle was started, with the time it slept: an answer from
/// before the night is old in the morning.
fn since_boot() -> Duration {
    // Safety: a timespec is plain numbers, and the call only writes to it.
    let time = unsafe {
        let mut time: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time);
        time
    };
    Duration::new(
        u64::try_from(time.tv_sec).unwrap_or(0),
        u32::try_from(time.tv_nsec).unwrap_or(0),
    )
}

/// What the Kindle says about its network, as far as it is known; it is asked
/// only when nothing is. `Online` when the feature is off, on a paused device
/// (nothing is spawned there) and when it does not say.
pub fn state(config: &Config) -> Network {
    no_older_than(config, HELD)
}

/// The same for the sync loop, which nobody waits for: a few seconds old at
/// most.
pub fn look(config: &Config) -> Network {
    no_older_than(config, FRESH)
}

fn no_older_than(config: &Config, age: Duration) -> Network {
    if !enabled(config) || guard::locally_paused(config) {
        return Network::Online;
    }
    #[cfg(test)]
    {
        let _ = age;
        PRETENDED.with(|pretended| pretended.get()).unwrap_or_default()
    }
    #[cfg(not(test))]
    {
        let state = MEMORY.answer(age, &since_boot, &|| Some(ask(config)));
        catch_up(config, state);
        state
    }
}

/// The next `state` asks the Kindle again.
pub fn forget() {
    MEMORY.forget();
}

/// What the listening thread tells [`Memory::hear`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heard {
    /// A child listens, and has had a moment to begin with it.
    Began,
    /// A line: something has changed.
    Line,
    /// A moment after a line.
    Later,
    /// No line for a while.
    Nothing,
    /// The child has ended.
    Ended,
}

impl Memory {
    const fn new() -> Memory {
        Memory {
            known: Mutex::new(Known {
                answer: None,
                heard: false,
                turn: 0,
                loaded: None,
            }),
            asking: Mutex::new(()),
        }
    }

    /// The answer, if it is younger than `age` and still good.
    fn recent(&self, age: Duration, now: Duration) -> Option<Network> {
        let known = hold(&self.known);
        let (at, state) = known.answer?;
        let good = if known.heard { HELD } else { FRESH };
        (now.saturating_sub(at) < age.min(good)).then_some(state)
    }

    /// The known answer, or a new one when it is not younger than `age`.
    /// `ask` says `None` when the Kindle must not be asked.
    fn answer(
        &self,
        age: Duration,
        clock: &dyn Fn() -> Duration,
        ask: &dyn Fn() -> Option<Network>,
    ) -> Network {
        if let Some(state) = self.recent(age, clock()) {
            return state;
        }
        let _one = hold(&self.asking);
        // Another thread may have asked meanwhile.
        if let Some(state) = self.recent(age, clock()) {
            return state;
        }
        let turn = hold(&self.known).turn;
        let at = clock();
        let Some(state) = ask() else {
            return Network::Online;
        };
        let mut known = hold(&self.known);
        if known.turn == turn {
            known.answer = Some((at, state));
        }
        state
    }

    fn forget(&self) {
        let mut known = hold(&self.known);
        known.answer = None;
        known.turn = known.turn.wrapping_add(1);
    }

    /// Asks as often as what the listener says makes it necessary. `None`: it
    /// was not necessary.
    fn hear(
        &self,
        heard: Heard,
        clock: &dyn Fn() -> Duration,
        ask: &dyn Fn() -> Option<Network>,
    ) -> Option<Network> {
        let age = match heard {
            Heard::Ended => {
                hold(&self.known).heard = false;
                return None;
            }
            // What was known before may have changed before anybody listened.
            Heard::Began => {
                self.forget();
                hold(&self.known).heard = true;
                Duration::ZERO
            }
            // A tap that asked since the line has the answer already.
            Heard::Line => {
                self.forget();
                RENEW
            }
            Heard::Later => Duration::ZERO,
            Heard::Nothing => RENEW,
        };
        Some(self.answer(age, clock, ask))
    }

    /// The browser loads a page, and nobody knows of airplane mode.
    fn page_loaded(&self, now: Duration) {
        hold(&self.known).loaded = Some(now);
    }

    /// Was that wrong, now that `state` is known? Says so once.
    fn missed(&self, state: Network, now: Duration) -> bool {
        let mut known = hold(&self.known);
        let Some(at) = known.loaded else {
            return false;
        };
        let age = now.saturating_sub(at);
        let missed = state == Network::Airplane && age < HELD;
        if missed || age >= LOADED_WELL {
            known.loaded = None;
        }
        missed
    }
}

/// A page was loaded under a question that nobody looked for: look now.
fn catch_up(config: &Config, state: Network) {
    if MEMORY.missed(state, since_boot()) {
        start_watch(config);
    }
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
/// is noticed at the next look of the sync loop or the next tap.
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
            // Nothing is spawned on a paused device.
            let asked = || (!guard::locally_paused(&config)).then(|| ask(&config));
            let hear = |heard| {
                if let Some(state) = MEMORY.hear(heard, &since_boot, &asked) {
                    catch_up(&config, state);
                    // The loop looks for itself what that means for it.
                    signals::nudge();
                }
            };
            run(&spawn, &hear, &signals::stopping, &Waits::REAL);
        });
    if let Err(error) = started {
        logln!("network: cannot listen to Wi-Fi's changes ({error}); a sync starts a little later");
    }
}

/// The listening thread's waits, injectable for tests.
struct Waits {
    again: Duration,
    settle: [Duration; 2],
    renew: Duration,
}

impl Waits {
    const REAL: Waits = Waits {
        again: LISTEN_AGAIN,
        settle: SETTLE,
        renew: RENEW,
    };
}

/// The listening thread: one child after the other, until `over`.
fn run(
    spawn: &dyn Fn() -> Option<Child>,
    hear: &dyn Fn(Heard),
    over: &dyn Fn() -> bool,
    waits: &Waits,
) {
    let again = waits.again;
    let mut said = false;
    let mut wait = again;
    while !over() {
        if let Some(mut child) = spawn() {
            if let Some(events) = child.stdout.take() {
                let mut source = FdSource::new(events.as_raw_fd());
                let mut looks = waits.settle.iter();
                let mut began = false;
                loop {
                    let next = looks.next();
                    match source.poll(next.copied().unwrap_or(waits.renew)) {
                        // Which line it is does not matter: the Kindle is asked.
                        Poll::Data(_) => {
                            (said, wait) = (false, again);
                            looks = waits.settle.iter();
                            hear(Heard::Line);
                        }
                        Poll::Timeout if over() => break,
                        // A child that ends at once does not get this far, so
                        // nobody relies on it.
                        Poll::Timeout if !began => {
                            began = true;
                            hear(Heard::Began);
                        }
                        Poll::Timeout if next.is_some() => hear(Heard::Later),
                        Poll::Timeout => hear(Heard::Nothing),
                        Poll::Closed => break,
                    }
                }
                hear(Heard::Ended);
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
        no_older_than(self.config, Duration::ZERO) == Network::Airplane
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
/// question is looked for, on a thread of its own. When that is not known to be
/// airplane mode the load is remembered, for `catch_up`.
pub fn watch_alert(config: &Config) {
    if !enabled(config) {
        return;
    }
    if state(config) == Network::Airplane {
        start_watch(config);
    } else {
        MEMORY.page_loaded(since_boot());
    }
}

fn start_watch(config: &Config) {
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
    fn the_clock_runs_and_starts_with_the_kindle() {
        let before = since_boot();
        assert!(before > Duration::ZERO);
        std::thread::sleep(Duration::from_millis(2));
        assert!(since_boot() > before);
    }

    /// A Kindle with a clock of its own that counts how often it is asked.
    struct Asked {
        memory: Memory,
        now: Cell<u64>,
        says: Cell<Network>,
        times: Cell<usize>,
    }

    impl Asked {
        fn new(says: Network) -> Asked {
            Asked {
                memory: Memory::new(),
                now: Cell::new(1_000),
                says: Cell::new(says),
                times: Cell::new(0),
            }
        }

        fn no_older_than(&self, age: Duration) -> Network {
            self.memory.answer(age, &|| Duration::from_secs(self.now.get()), &|| {
                self.times.set(self.times.get() + 1);
                Some(self.says.get())
            })
        }

        fn tap(&self) -> Network {
            self.no_older_than(HELD)
        }

        fn hear(&self, heard: Heard) {
            self.memory.hear(heard, &|| Duration::from_secs(self.now.get()), &|| {
                self.times.set(self.times.get() + 1);
                Some(self.says.get())
            });
        }

        fn later(&self, secs: u64) {
            self.now.set(self.now.get() + secs);
        }
    }

    #[test]
    fn while_nobody_listens_an_answer_is_good_for_three_seconds() {
        let kindle = Asked::new(Network::Airplane);
        assert_eq!(kindle.tap(), Network::Airplane);
        kindle.says.set(Network::Online);
        kindle.later(2);
        assert_eq!(kindle.tap(), Network::Airplane);
        assert_eq!(kindle.times.get(), 1);
        kindle.later(1);
        assert_eq!(kindle.tap(), Network::Online);
        assert_eq!(kindle.times.get(), 2);
        // Also when the child has ended.
        kindle.hear(Heard::Began);
        kindle.hear(Heard::Ended);
        kindle.later(3);
        kindle.says.set(Network::Disconnected);
        assert_eq!(kindle.tap(), Network::Disconnected);
    }

    #[test]
    fn while_the_child_listens_no_tap_asks_the_kindle() {
        let kindle = Asked::new(Network::Online);
        kindle.hear(Heard::Began);
        for minute in 0..5 {
            for _ in 0..6 {
                let before = kindle.times.get();
                for _ in 0..5 {
                    kindle.later(1);
                    assert_eq!(kindle.tap(), Network::Online);
                }
                kindle.later(5);
                assert_eq!(kindle.times.get(), before, "{minute}");
            }
            // The listener's own look, twice a minute.
            kindle.later(30);
            kindle.hear(Heard::Nothing);
        }
        assert_eq!(kindle.times.get(), 6);
        // Not when the sync loop has just asked.
        kindle.later(29);
        kindle.no_older_than(FRESH);
        kindle.later(1);
        kindle.hear(Heard::Nothing);
        assert_eq!(kindle.times.get(), 7);
        // The Kindle slept, and the listener with it: the first tap asks, once.
        kindle.later(8 * 60 * 60);
        kindle.says.set(Network::Airplane);
        assert_eq!(kindle.tap(), Network::Airplane);
        assert_eq!(kindle.tap(), Network::Airplane);
        assert_eq!(kindle.times.get(), 8);
    }

    #[test]
    fn a_line_is_followed_at_once_and_again_when_the_property_is_late() {
        let kindle = Asked::new(Network::Online);
        kindle.hear(Heard::Began);
        kindle.later(20);
        kindle.says.set(Network::Airplane);
        kindle.hear(Heard::Line);
        assert_eq!(kindle.times.get(), 2);
        assert_eq!(kindle.tap(), Network::Airplane);

        // The line comes first and the new value a moment later.
        kindle.hear(Heard::Line);
        kindle.says.set(Network::Online);
        kindle.later(1);
        assert_eq!(kindle.tap(), Network::Airplane);
        kindle.hear(Heard::Later);
        assert_eq!(kindle.tap(), Network::Online);
        assert_eq!(kindle.times.get(), 4);
    }

    #[test]
    fn an_answer_that_was_asked_for_before_the_line_is_not_kept() {
        let kindle = Asked::new(Network::Airplane);
        kindle.hear(Heard::Began);
        kindle.memory.forget();
        let clock = || Duration::from_secs(kindle.now.get());
        // `Turn on Wi-Fi` is tapped while the Kindle still answers.
        let old = kindle.memory.answer(HELD, &clock, &|| {
            kindle.memory.forget();
            Some(Network::Online)
        });
        assert_eq!(old, Network::Online);
        assert_eq!(kindle.tap(), Network::Airplane);
    }

    #[test]
    fn a_kindle_that_must_not_be_asked_leaves_nothing_behind() {
        let kindle = Asked::new(Network::Airplane);
        let clock = || Duration::from_secs(kindle.now.get());
        assert_eq!(kindle.memory.hear(Heard::Began, &clock, &|| None), Some(Network::Online));
        assert_eq!(kindle.tap(), Network::Airplane);
    }

    #[test]
    fn a_tap_does_not_wait_while_the_listener_asks() {
        let memory = Memory::new();
        let second = || Duration::from_secs(1_000);
        memory.hear(Heard::Began, &second, &|| Some(Network::Online));
        std::thread::scope(|scope| {
            memory.hear(Heard::Later, &second, &|| {
                // In the middle of the question, from another thread.
                let tap = scope.spawn(|| memory.answer(HELD, &second, &|| panic!("a tap asked")));
                assert_eq!(tap.join().unwrap(), Network::Online);
                Some(Network::Airplane)
            });
        });
        assert_eq!(memory.answer(HELD, &second, &|| panic!("a tap asked")), Network::Airplane);
    }

    #[test]
    fn a_page_loaded_before_airplane_mode_was_noticed_is_caught_up_with_once() {
        let at = |secs: u64| Duration::from_secs(1_000 + secs);
        let memory = Memory::new();
        assert!(!memory.missed(Network::Airplane, at(0)), "nothing was loaded");
        // The property is late: the first look still says Online.
        memory.page_loaded(at(0));
        assert!(!memory.missed(Network::Online, at(1)));
        assert!(memory.missed(Network::Airplane, at(4)));
        assert!(!memory.missed(Network::Airplane, at(5)));
        // No line came at all.
        memory.page_loaded(at(100));
        assert!(memory.missed(Network::Airplane, at(160)));
        // There was a network after the load, so it was loaded with one.
        memory.page_loaded(at(200));
        assert!(!memory.missed(Network::Online, at(215)));
        assert!(!memory.missed(Network::Airplane, at(220)));
        // Too long ago: he has seen the question himself.
        memory.page_loaded(at(300));
        assert!(!memory.missed(Network::Airplane, at(400)));
    }

    const SHORT: Waits = Waits {
        again: Duration::from_millis(1),
        settle: [Duration::from_millis(20), Duration::from_millis(20)],
        renew: Duration::from_millis(20),
    };

    #[test]
    fn the_listener_looks_after_a_line_and_goes_on_looking_when_none_comes() {
        let heard = RefCell::new(Vec::new());
        let child = RefCell::new(None);
        // It listens for a while, says one line and then nothing more.
        let spawn = || {
            let mut cat = Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            *child.borrow_mut() = cat.stdin.take();
            Some(cat)
        };
        let hear = |what| {
            heard.borrow_mut().push(what);
            if heard.borrow().len() == 3 {
                use std::io::Write;
                let mut pipe = child.borrow_mut();
                writeln!(pipe.as_mut().unwrap(), "cmConnected").unwrap();
            }
        };
        use Heard::{Began, Ended, Later, Line, Nothing};
        let line = || heard.borrow().iter().position(|what| *what == Line);
        run(&spawn, &hear, &|| line().is_some_and(|at| heard.borrow().len() > at + 3), &SHORT);
        // On a busy machine the line may take a while to come.
        let line = line().unwrap();
        let heard = heard.borrow();
        assert_eq!(heard[..3], [Began, Later, Nothing]);
        assert!(heard[3..line].iter().all(|what| *what == Nothing));
        assert_eq!(heard[line..], [Line, Later, Later, Nothing, Ended]);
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
            &|heard| told.set(told.get() + usize::from(heard == Heard::Line)),
            &|| told.get() >= 2,
            &Waits { again: Duration::from_millis(1), ..Waits::REAL },
        );
        assert_eq!((started.get(), told.get()), (2, 2));
        // One that cannot be started is tried again too, without a line for each.
        let tries = Cell::new(0);
        run(
            &|| {
                tries.set(tries.get() + 1);
                None
            },
            &|heard| panic!("nothing has changed: {heard:?}"),
            &|| tries.get() >= 3,
            &SHORT,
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
