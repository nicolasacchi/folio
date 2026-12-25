//! Stock-firmware integration through `lipc-set-prop`, the same calls the
//! capture research proved trigger local library ingestion:
//!   com.lab126.scanner reScanFile <path>
//!   com.lab126.ccat    triggerUpdate 1     (pre-5.19 firmware)
//!   com.lab126.scanner triggerUpdate 1     (5.19+: moved to the scanner)
//! On 5.19 the documents folder is also inotify-watched, so most changes
//! index with no trigger at all; the calls stay as best-effort accelerators
//! and are muted when a property doesn't exist on the running firmware.
//! Off-device (tests, dev host) the binary is absent and calls are no-ops.
//!
//! `LIPC=0` (the default when the key is absent) turns the whole module
//! off: this file is the ONLY place `lipc-set-prop` / `lipc-get-prop` are
//! spawned, and every entry point returns before spawning when
//! `config.lipc` is false. In unit tests nothing is spawned at all; the
//! attempts are counted per thread so tests can prove the gate holds.
//!
//! Folio Home (HOME=1 + LIPC=1) adds three calls to the app manager, all
//! through this file:
//!   com.lab126.appmgrd start app://com.lab126.booklet.reader<path>  (open a book)
//!   com.lab126.appmgrd start app://com.lab126.browser?url=<url>     (back to Home)
//!   com.lab126.appmgrd activeApp                                    (lipc-get-prop)
//! and one long-lived reader of its events, `lipc-wait-event -m`, which runs
//! only while a book opened from Folio Home is being read (HOME_RETURN=1).
//! Full screen (FULLSCREEN=1) keeps a second such reader for as long as the
//! daemon runs (home_bars.rs), and adds, with `-s` (a string value):
//!   com.lab126.appmgrd saveContextToView FOLIO:0:app://com.lab126.browser?url=<url>
//!     (closing the book just opened shows Folio Home, without the Library in between)
//!   com.lab126.appmgrd saveContextToView KPP_LIBRARY:0:app://com.lab126.KPPMainApp?view=KPP_LIBRARY
//!     (closing it shows the Kindle's Library after all)
//!   com.lab126.appmgrd startView KPP_HOME:0:app://com.lab126.KPPMainApp?view=KPP_HOME
//!     (leave Folio for the Kindle's own home screen)
//! Reader positions (POSITIONS=1) ask `activeApp` once more, before the
//! sidecar of a book is swapped: not while the reader application is in front.
//! So does the website's page (RESUME=1), before it is written into one.
//! Without a network (OFFLINE=1, network.rs) it asks and tells three more:
//!   com.lab126.cmd   wirelessEnable    (0 in airplane mode; set to 1 to end it)
//!   com.lab126.wifid cmState           (CONNECTED, or what else)
//!   com.lab126.pillow pillowAlert, then com.lab126.browserConnectionUtils
//!     wirelessOn                       (answers the airplane mode question)
//! and keeps one reader of wifid's events for as long as the daemon runs.
//! Verified on a Paperwhite 12 (firmware 5.18.5.0.1) by hand on 2026-12-20,
//! NOT yet from kindled: the staged rollout in the runbook confirms them.
//!
//! Caveat verified live on 5.19.2: `reScanFile` on an EXISTING catalog row
//! does NOT re-read the file's metadata — replacing a book in place keeps
//! stale catalog identity. The sync layer therefore deletes + rescans
//! before writing the new bytes.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Config;

#[cfg(test)]
thread_local! {
    /// How many lipc processes this thread WOULD have spawned (tests).
    pub static SPAWNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The arguments of every checked `lipc-set-prop` among them, in order.
    pub static CALLS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The property the Kindle refuses to set (a test's choice).
    pub static REFUSED: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
    /// What `wirelessEnable` and `cmState` say (a test's choice).
    pub static NETWORK: std::cell::Cell<(Option<&'static str>, Option<&'static str>)> =
        const { std::cell::Cell::new((None, None)) };
}
#[cfg(not(test))]
thread_local! {
    static SPAWNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn refresh_file(config: &Config, path: &Path) {
    if !config.lipc {
        return;
    }
    set_prop(&["com.lab126.scanner", "reScanFile", &path.to_string_lossy()]);
    trigger_catalog_update(config);
}

pub fn trigger_catalog_update(config: &Config) {
    if !config.lipc {
        return;
    }
    set_prop(&["com.lab126.scanner", "triggerUpdate", "1"]);
    set_prop(&["com.lab126.ccat", "triggerUpdate", "1"]);
}

/// `lipc-get-prop <service> <property>`: trimmed stdout on success, `None`
/// when LIPC is off, the binary is missing or it fails.
pub fn get_prop(config: &Config, service: &str, property: &str) -> Option<String> {
    if !config.lipc {
        return None;
    }
    if cfg!(test) {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return None;
    }
    let output = Command::new("lipc-get-prop")
        .args([service, property])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok().map(|text| text.trim().to_string())
}

fn set_prop(args: &[&str]) {
    if cfg!(test) {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return;
    }
    let _ = Command::new("lipc-set-prop")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| ()); // not on a Kindle — fine
}

/// The apps appmgrd names (`activeApp`, the event stream).
pub const APP_READER: &str = "com.lab126.booklet.reader";
pub const APP_KPP: &str = "com.lab126.KPPMainApp";
pub const APP_BROWSER: &str = "com.lab126.browser";

/// `lipc-set-prop com.lab126.appmgrd start app://com.lab126.booklet.reader<path>`.
/// `encoded_path` comes from `home_page::percent_encode_path` only (a raw
/// space gives the reader's "Application Error"). True = exit status 0.
pub fn open_book(config: &Config, encoded_path: &str) -> bool {
    if !config.lipc {
        return false;
    }
    set_prop_checked(&[
        "com.lab126.appmgrd",
        "start",
        &format!("app://{APP_READER}{encoded_path}"),
    ])
}

/// What the daemon does before `open_browser` asks appmgrd for Folio.
type BeforeOpen = Box<dyn Fn() + Send + Sync>;
static BEFORE_OPEN: std::sync::Mutex<Option<BeforeOpen>> = std::sync::Mutex::new(None);

/// Full screen: home_bars.rs wants to know that a Folio page is due before
/// the browser moves. Said here, it also holds for the return of
/// home_watch.rs, which knows nothing about bars.
pub fn before_the_browser_opens(tell: BeforeOpen) {
    *BEFORE_OPEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(tell);
}

/// Starts (or brings to the foreground) the Kindle browser on `url`, a page of
/// ours. In the daemon that is Folio Home's: only `kindled home open`, a
/// process of its own, opens another.
pub fn open_browser(config: &Config, url: &str) -> bool {
    if !config.lipc {
        return false;
    }
    if let Some(tell) = BEFORE_OPEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        tell();
    }
    start_browser(config, url)
}

/// `lipc-set-prop com.lab126.appmgrd start app://com.lab126.browser?url=<url>`,
/// the one place where the browser is started. In airplane mode the system
/// then asks its question over the page, so it is looked for (network.rs).
pub fn start_browser(config: &Config, url: &str) -> bool {
    if !config.lipc {
        return false;
    }
    let started = set_prop_checked(&[
        "com.lab126.appmgrd",
        "start",
        &format!("app://{APP_BROWSER}?url={url}"),
    ]);
    if started {
        crate::network::watch_alert(config);
    }
    started
}

/// The longest wait for one of the two answers about the network: a page may
/// be waiting for them.
const NETWORK_BOUND: Duration = Duration::from_secs(2);

/// `lipc-get-prop com.lab126.cmd wirelessEnable`: `0` in airplane mode.
pub fn wireless_enable(config: &Config) -> Option<String> {
    #[cfg(test)]
    if config.lipc {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return NETWORK.with(|network| network.get()).0.map(String::from);
    }
    ask_network(config, "com.lab126.cmd", "wirelessEnable")
}

/// `lipc-get-prop com.lab126.wifid cmState`: `CONNECTED` with a network.
pub fn connection_state(config: &Config) -> Option<String> {
    #[cfg(test)]
    if config.lipc {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return NETWORK.with(|network| network.get()).1.map(String::from);
    }
    ask_network(config, "com.lab126.wifid", "cmState")
}

fn ask_network(config: &Config, service: &str, property: &str) -> Option<String> {
    if !config.lipc || cfg!(test) {
        return None;
    }
    run_bounded("lipc-get-prop", &[service, property], NETWORK_BOUND, true)
        .1
        .map(|text| text.trim().trim_matches('"').to_string())
        .filter(|text| !text.is_empty())
}

/// `lipc-set-prop com.lab126.cmd wirelessEnable 1`: ends airplane mode.
pub fn turn_wireless_on(config: &Config) -> bool {
    config.lipc && set_prop_checked(&["com.lab126.cmd", "wirelessEnable", "1"])
}

/// Answers the question about airplane mode the system has laid over the
/// browser. Two calls, in this order: the first takes the alert away, the
/// second tells the browser, which waits for the answer, to go on without a
/// network. The first alone leaves the browser stuck. The second is sent only
/// once `gone` says that the alert has left the screen: then it was this one.
/// False: there was nothing to answer, or the Kindle did not take it.
pub fn answer_airplane_alert(config: &Config, gone: &dyn Fn() -> bool) -> bool {
    config.lipc
        && set_prop_checked(&[
            "com.lab126.pillow",
            "pillowAlert",
            r#"{"clientParams":{"alertId":"turnWirelessOnAlert","dismiss":true}}"#,
        ])
        && gone()
        && set_prop_checked(&["com.lab126.browserConnectionUtils", "wirelessOn", "cancel"])
}

/// `lipc-set-prop -s com.lab126.appmgrd saveContextToView FOLIO:0:app://com.lab126.browser?url=<home_url>`:
/// closing the book that is opened next shows the browser on `home_url`. The
/// Kindle uses the entry up on that return, so it is set again for each book.
/// The address carries the path token: the caller never logs it.
pub fn save_return(config: &Config, home_url: &str) -> bool {
    if !config.lipc {
        return false;
    }
    set_prop_checked(&[
        "-s",
        "com.lab126.appmgrd",
        "saveContextToView",
        &format!("FOLIO:0:app://{APP_BROWSER}?url={home_url}"),
    ])
}

/// Puts the Kindle's Library on top of what `save_return` left behind: the
/// next book that is closed shows the Library, as if Folio had never asked.
pub fn return_to_library(config: &Config) -> bool {
    if !config.lipc {
        return false;
    }
    set_prop_checked(&[
        "-s",
        "com.lab126.appmgrd",
        "saveContextToView",
        &format!("KPP_LIBRARY:0:app://{APP_KPP}?view=KPP_LIBRARY"),
    ])
}

/// `lipc-set-prop -s com.lab126.appmgrd startView KPP_HOME:0:app://com.lab126.KPPMainApp?view=KPP_HOME`:
/// shows the Kindle's own home screen. The browser keeps running behind it.
pub fn leave_to_home(config: &Config) -> bool {
    if !config.lipc {
        return false;
    }
    set_prop_checked(&[
        "-s",
        "com.lab126.appmgrd",
        "startView",
        &format!("KPP_HOME:0:app://{APP_KPP}?view=KPP_HOME"),
    ])
}

/// `lipc-get-prop com.lab126.appmgrd activeApp`.
/// Bounded like `set_prop_checked` (5 s): a hung `lipc-get-prop` must not
/// park the watcher thread and its `lipc-wait-event` child for good.
pub fn active_app(config: &Config) -> Option<String> {
    active_app_within(config, BOUND)
}

/// [`active_app`] with the caller's own bound, for the swap of reader
/// positions: the Home thread asks it before a book is opened and has less
/// than the usual 5 s to spend on the answer.
pub fn active_app_within(config: &Config, bound: Duration) -> Option<String> {
    if !config.lipc {
        return None;
    }
    if cfg!(test) {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return None;
    }
    run_bounded(
        "lipc-get-prop",
        &["com.lab126.appmgrd", "activeApp"],
        bound.min(BOUND),
        true,
    )
    .1
    .map(|text| text.trim().to_string())
}

/// `lipc-wait-event -m -s <max_secs> com.lab126.appmgrd appActivating,appStateChange`
/// with its stdout piped. `None` when LIPC is off, in tests, or when the
/// spawn fails. The child gets SIGTERM when the thread that started it ends
/// (`PR_SET_PDEATHSIG`), so even a `kill -9` of the daemon cannot leave it
/// behind; `-s` is the second backstop.
pub fn wait_app_events(config: &Config, max_secs: u64) -> Option<Child> {
    if !config.lipc {
        return None;
    }
    if cfg!(test) {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return None;
    }
    spawn_wait_event("lipc-wait-event", max_secs)
}

/// The same with `processExited` as well, for home_bars.rs: it also wants to
/// know when the browser's process ends.
pub fn wait_browser_events(config: &Config, max_secs: u64) -> Option<Child> {
    if !config.lipc {
        return None;
    }
    if cfg!(test) {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return None;
    }
    spawn_events(
        "lipc-wait-event",
        max_secs,
        "com.lab126.appmgrd",
        "appActivating,appStateChange,processExited",
    )
}

/// The same for Wi-Fi: a line whenever the Kindle connects, disconnects or
/// enters or leaves airplane mode, which takes Wi-Fi's interface away.
pub fn wait_network_events(config: &Config, max_secs: u64) -> Option<Child> {
    if !config.lipc {
        return None;
    }
    if cfg!(test) {
        SPAWNS.with(|n| n.set(n.get() + 1));
        return None;
    }
    spawn_events(
        "lipc-wait-event",
        max_secs,
        "com.lab126.wifid",
        "cmStateChange,cmConnected,cmDisconnected,cmIntfNotAvailable",
    )
}

/// The spawn of `wait_app_events`, with the program injectable so tests can
/// run a script that stands in for `lipc-wait-event`.
pub fn spawn_wait_event(program: &str, max_secs: u64) -> Option<Child> {
    spawn_events(program, max_secs, "com.lab126.appmgrd", "appActivating,appStateChange")
}

/// A child that prints these events of `publisher` and ends with the thread
/// that starts it here, so with the daemon too, however the daemon ends.
fn spawn_events(program: &str, max_secs: u64, publisher: &str, events: &str) -> Option<Child> {
    use std::os::unix::process::CommandExt;
    let daemon = std::process::id();
    let mut command = Command::new(program);
    command
        .args([
            "-m",
            "-s",
            &max_secs.to_string(),
            publisher,
            events,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Safety: prctl and getppid are async-signal-safe and touch nothing but
    // this (forked, not yet exec'd) process.
    unsafe {
        command.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong);
            // The daemon was killed before the line above: no signal will
            // come any more.
            if u32::try_from(libc::getppid()) != Ok(daemon) {
                return Err(std::io::ErrorKind::NotConnected.into());
            }
            Ok(())
        });
    }
    command.spawn().ok()
}

/// The bound on every call the Home thread waits for.
const BOUND: Duration = Duration::from_secs(5);

/// `lipc-set-prop` with an exit status and a hard bound of 5 s (spawn, poll
/// `try_wait` every 50 ms, kill): the Home thread must never hang on it.
/// In tests: counted, noted, and "it worked" unless the test refuses the
/// property.
fn set_prop_checked(args: &[&str]) -> bool {
    if cfg!(test) {
        SPAWNS.with(|n| n.set(n.get() + 1));
        #[cfg(test)]
        {
            CALLS.with(|calls| calls.borrow_mut().push(args.join(" ")));
            if REFUSED.with(|refused| refused.get()).is_some_and(|name| args.contains(&name)) {
                return false;
            }
        }
        return true;
    }
    run_bounded("lipc-set-prop", args, BOUND, false).0
}

/// Runs `program args` for at most `bound`: (exit status 0, stdout when
/// `capture`). A child that outlives the bound is killed and reaped. Stdout is
/// read on a helper thread so a chatty child cannot fill the pipe and stall.
fn run_bounded(
    program: &str,
    args: &[&str],
    bound: Duration,
    capture: bool,
) -> (bool, Option<String>) {
    use std::io::Read;
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .spawn()
    else {
        return (false, None); // not on a Kindle
    };
    let reader = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = out.by_ref().take(64 * 1024).read_to_string(&mut text);
            text
        })
    });
    let deadline = Instant::now() + bound;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let text = reader.and_then(|handle| handle.join().ok());
    (ok, if ok { text } else { None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn config(lipc: bool) -> Config {
        let mut config = Config::defaults("http://h:1", Path::new("/x"), Path::new("/x/d"));
        config.lipc = lipc;
        config
    }

    fn spawns() -> usize {
        SPAWNS.with(|n| n.get())
    }

    #[test]
    fn nothing_is_spawned_when_lipc_is_off() {
        let off = config(false);
        let before = spawns();
        refresh_file(&off, &PathBuf::from("/x/d/Book.azw3"));
        trigger_catalog_update(&off);
        assert_eq!(get_prop(&off, "com.lab126.powerd", "state"), None);
        assert_eq!(spawns(), before);
    }

    #[test]
    fn calls_are_made_when_lipc_is_on() {
        let on = config(true);
        let before = spawns();
        refresh_file(&on, &PathBuf::from("/x/d/Book.azw3"));
        assert_eq!(spawns(), before + 3); // reScanFile + 2x triggerUpdate
        get_prop(&on, "com.lab126.powerd", "state");
        assert_eq!(spawns(), before + 4);
    }

    #[test]
    fn the_appmgrd_calls_spawn_nothing_when_lipc_is_off() {
        let off = config(false);
        let before = spawns();
        assert!(!open_book(&off, "/mnt/us/documents/PrivateCloud/A.mobi"));
        assert!(!open_browser(&off, "http://kindle:8765/x/home"));
        assert!(!save_return(&off, "http://kindle:8765/x/home"));
        assert!(!leave_to_home(&off));
        assert!(!return_to_library(&off));
        assert_eq!(active_app(&off), None);
        assert!(wait_app_events(&off, 60).is_none());
        assert!(wait_browser_events(&off, 60).is_none());
        assert_eq!(spawns(), before);
    }

    #[test]
    fn each_appmgrd_call_counts_one_spawn_when_lipc_is_on() {
        let on = config(true);
        let before = spawns();
        assert!(open_book(&on, "/mnt/us/documents/PrivateCloud/A.mobi"));
        assert_eq!(spawns(), before + 1);
        assert!(open_browser(&on, "http://kindle:8765/x/home"));
        assert_eq!(spawns(), before + 2);
        assert_eq!(active_app(&on), None);
        assert_eq!(spawns(), before + 3);
        assert!(wait_app_events(&on, 60).is_none());
        assert_eq!(spawns(), before + 4);
    }

    #[test]
    fn the_return_and_the_way_out_ask_appmgrd_in_the_form_the_kindle_understands() {
        let on = config(true);
        CALLS.with(|calls| calls.borrow_mut().clear());
        assert!(save_return(&on, "http://kindle:8765/x/home"));
        assert!(leave_to_home(&on));
        assert!(return_to_library(&on));
        assert_eq!(
            CALLS.with(|calls| calls.borrow().clone()),
            vec![
                "-s com.lab126.appmgrd saveContextToView \
                 FOLIO:0:app://com.lab126.browser?url=http://kindle:8765/x/home",
                "-s com.lab126.appmgrd startView \
                 KPP_HOME:0:app://com.lab126.KPPMainApp?view=KPP_HOME",
                "-s com.lab126.appmgrd saveContextToView \
                 KPP_LIBRARY:0:app://com.lab126.KPPMainApp?view=KPP_LIBRARY",
            ]
        );
    }

    #[test]
    fn the_calls_about_the_network_spawn_nothing_when_lipc_is_off_and_count_when_it_is_on() {
        for (lipc, each) in [(false, 0), (true, 1)] {
            let config = config(lipc);
            let before = spawns();
            assert_eq!(wireless_enable(&config), None);
            assert_eq!(connection_state(&config), None);
            assert!(wait_network_events(&config, 60).is_none());
            assert_eq!(turn_wireless_on(&config), lipc);
            assert_eq!(spawns(), before + 4 * each);
        }
        assert!(!answer_airplane_alert(&config(false), &|| panic!("nothing was dismissed")));
    }

    #[test]
    fn the_airplane_question_is_dismissed_first_and_the_browser_told_once_it_is_gone() {
        const DISMISS: &str = "com.lab126.pillow pillowAlert \
            {\"clientParams\":{\"alertId\":\"turnWirelessOnAlert\",\"dismiss\":true}}";
        const GO_ON: &str = "com.lab126.browserConnectionUtils wirelessOn cancel";
        let on = config(true);
        let calls = || CALLS.with(|calls| calls.borrow().clone());
        let forget = || CALLS.with(|calls| calls.borrow_mut().clear());

        forget();
        // Asked between the two calls, not before the first one.
        let gone = || {
            assert_eq!(calls(), [DISMISS]);
            true
        };
        assert!(answer_airplane_alert(&on, &gone));
        assert_eq!(calls(), [DISMISS, GO_ON]);

        // An alert that stays is another one: the browser is told nothing.
        forget();
        assert!(!answer_airplane_alert(&on, &|| false));
        assert_eq!(calls(), [DISMISS]);

        // A Kindle that refuses the first call does not get the second.
        forget();
        REFUSED.with(|refused| refused.set(Some("pillowAlert")));
        assert!(!answer_airplane_alert(&on, &|| true));
        REFUSED.with(|refused| refused.set(None));
        assert_eq!(calls(), [DISMISS]);
    }

    #[test]
    fn turning_wi_fi_on_sets_the_one_property() {
        CALLS.with(|calls| calls.borrow_mut().clear());
        assert!(turn_wireless_on(&config(true)));
        assert_eq!(
            CALLS.with(|calls| calls.borrow().clone()),
            ["com.lab126.cmd wirelessEnable 1"]
        );
    }

    #[test]
    fn a_hung_call_is_killed_at_the_bound_and_a_quick_one_returns_its_output() {
        let started = Instant::now();
        let (ok, text) = run_bounded("sleep", &["30"], Duration::from_millis(200), true);
        assert!(!ok);
        assert_eq!(text, None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        let (ok, text) = run_bounded("sh", &["-c", "echo com.lab126.KPPMainApp"], BOUND, true);
        assert!(ok);
        assert_eq!(text.as_deref(), Some("com.lab126.KPPMainApp\n"));
        // Output is not captured unless asked for; failure carries none.
        assert_eq!(run_bounded("true", &[], BOUND, false), (true, None));
        assert_eq!(run_bounded("false", &[], BOUND, true), (false, None));
        assert_eq!(
            run_bounded("/nonexistent-program", &[], BOUND, true),
            (false, None)
        );
    }
}
