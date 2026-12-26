//! Folio Home: a page in the stock Kindle browser, served by the daemon
//! itself on 127.0.0.1, from which books open in the stock reader.
//!
//! This file is the I/O half: the listener thread, request dispatch, the
//! runtime file that tells the launcher where to point the browser, the
//! gate that decides whether anything may be opened, and the `kindled home`
//! command helpers. The parser and the headers live in home_http.rs, the
//! page in home_page.rs, the offline cache in home_cache.rs, auto-return in
//! home_watch.rs.
//!
//! Safety, in short (README "Folio Home" and "Security" have the long form):
//!   * 127.0.0.1 only; every route sits under a 64-hex path token read from
//!     /dev/urandom at daemon start (constant-time compare); `Host` must be
//!     `kindle:<port>`; POSTs reject a foreign `Origin`/`Referer`; every
//!     failure is the same 404; the token and the URL are never logged;
//!   * the HTTP thread never touches the pass lock, never contacts the
//!     server and never blocks the sync loop: the two share atomics and a
//!     wake pipe, nothing else. It writes under `/mnt/us` in few cases. Two are
//!     right before a book opens: the swap of reader positions and the
//!     website's page, below. The others are for the time without a network
//!     (`OFFLINE=1`): a book to be sent later, the reader who was chosen, and
//!     kb's copies. With `POSITIONS=0` and `OFFLINE=0` (the defaults) it writes
//!     nothing there at all;
//!   * a bind failure, a missing random source or an unwritable runtime file
//!     means "no Folio Home", never "no daemon".
//!
//! Reader profiles (0.6.0): while the cache holds two or more readers, Home
//! is the active reader's, `POST /who` switches reader (the choice is kept
//! in memory; the next pass stores it), `POST /claim` is the catalog's "Make
//! it mine", and every catalog call carries the active reader. With fewer
//! readers both routes are the uniform 404 and every page and every catalog
//! request is the one 0.5.0 made.
//!
//! Reader positions (0.7.0, `POSITIONS=1`, in force only with People on):
//! `POST /open` first makes the active reader the holder of the book's live
//! sidecar. When somebody else holds it, their sidecar is put aside under
//! `<base>/positions` and the active reader's comes back (positions.rs): a
//! few renames and one small file, under the sidecar lock shared with the
//! sync pass (a bounded wait, never the pass lock), after the local pause
//! and the userstore guard were looked at again. A swap that cannot be done
//! opens nothing: the book is never read on another reader's bookmark. Nor
//! is a book opened while a pass replaces its file under a new name. And
//! since the active reader now decides whose bookmark moves, a new choice on
//! `POST /who` wakes the sync loop, so a pass stores it at once.
//!
//! The website's page (0.10.0, `RESUME=1` with reader positions in force): a
//! book opens where its reader left it on the website, when the button said
//! so, and when there is a doubt a page asks first (`v=resume`). The question
//! is a redirect like any answer: nothing is moved, written or opened before
//! it is answered, and the answer is a form like the first one (`at`).
//! resume.rs decides and writes; from here a tap may wait two seconds for
//! Folio's newest word, which another thread asks for.
//!
//! Children: a reader the server calls a child is shown only the books it
//! says suit them, and a book it says nothing about is hidden. That holds for
//! the pages, for `POST /open` (a page drawn before may still have the
//! button) and without the network. The owner's links are not for a child
//! either: their routes are the uniform 404. When the server sent a code,
//! `POST /who` leads from a child to a grown-up over a keypad (`POST /code`).
//! The digits typed so far are kept here, in memory: they are in no address,
//! on no page and in no log line. This keeps a child in the catalog that
//! suits them; the books on the Kindle are open to anybody who leaves Folio
//! for Amazon's own Library.
//!
//! Full screen (0.8.0, `FULLSCREEN=1` with `HOME=1` and `LIPC=1`): before a
//! page is drawn the browser's bars are taken away, and the page is drawn for
//! the whole screen only when that worked. home_bars.rs knows when they come
//! back; from here it is told about every page, about `POST /close` (the
//! Kindle's own home screen), `GET /out` (one of the configured links), a
//! book that is opened, and an answer that is no page. Switched off, none of
//! these routes exists and the X server is never asked for anything.
//!
//! A configured link that `FULLSCREEN_LINKS` names is shown in full screen
//! too: `GET /site/<n>` is a page of ours with our header and the site in a
//! frame, so the bars are away only while a page of ours is shown, as
//! everywhere. When that page may not have the whole screen, the same address
//! leads to the site itself in the plain browser.
//!
//! Without a network (`OFFLINE=1`) that address leads to copies of the site's
//! documents, which kept_page.rs serves below `/kept/<n>/`. What is done there
//! is kept, and a tap after the network is back may wait up to three seconds
//! while it is sent to the site. So this thread writes a few small files under
//! `<base>/kept` too, and talks to a site: never while the device stands still.
//!
//! Every other page knows of the network too (network.rs): the bar says
//! `Offline`, `POST /wifi` ends airplane mode, the catalog shows the screens it
//! still has and keeps a book that is sent, and nothing wakes the sync loop for
//! a pass that could only fail. And every page is changed by a script instead
//! of a page load, because the browser asks for a connection at each of those
//! (swap.rs, `answer`).
//!
//! See the panic-freedom note in home_http.rs: the profile aborts on panic,
//! so this code is written not to.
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

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::api::{self, ApiError, Reader, ResumeOffer};
use crate::catalog::{self, Catalog, Fetched, Mutated, Outcome};
use crate::catalog_api::{self as capi, MutKind, Problem};
use crate::catalog_page::{self as cpage, CatNotice, Facts, Params};
use crate::config::{Config, HomeLink, LAUNCHER_PATH, MAX_HOME_LINKS, USERSTORE_ROOT};
use crate::home_bars::{BarKeeper, Target, Wish};
use crate::home_http::{self, Form, Method, Reject, Request, Response};
use crate::home_page::{
    self, BookView, Frame, Gate, Leave, Net, Notice, PageModel, PassOutcome, Pending, People, Place,
    Question, Shelf, SiteView, Sort, SyncStatus, Undone, View, WebPlace, Where,
};
use crate::kept_page::{self, Visit};
use crate::network::Network;
use crate::positions::{self, Held, Refusal, SwapOptions};
use crate::resume::{self, Folio, Own, Undo, Verdict};
use crate::state::{BookState, State};
use crate::sync::SyncReport;
use crate::{
    device, guard, home_cache, home_watch, kept, lastsync, launcher, lipc, lock, network, screen,
    sdr, signals, swap,
};

/// Where the runtime file (URL + pid) goes, on tmpfs, first usable wins.
pub const RUNTIME_PATHS: [&str; 2] = ["/var/run/kindled-home.url", "/tmp/kindled-home.url"];

const FIRST_BYTE: Duration = Duration::from_secs(2);
const TOTAL: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

// ---- what the sync loop tells the page ------------------------------------------

static PASS_RUNNING: AtomicBool = AtomicBool::new(false);
/// Unix seconds the last pass of THIS daemon ended; 0 = none yet.
static LAST_PASS_UNIX: AtomicI64 = AtomicI64::new(0);
static LAST_PASS_OUTCOME: AtomicU8 = AtomicU8::new(0);
static LAST_PASS_ERRORS: AtomicU32 = AtomicU32::new(0);
/// Unix seconds the running (or last) pass began.
static PASS_BEGAN_UNIX: AtomicI64 = AtomicI64::new(0);
/// Unix seconds the last pass began that ran to its end and refreshed the
/// cache: how old what the cache says is. 0 = none yet.
static GOOD_PASS_UNIX: AtomicI64 = AtomicI64::new(0);
/// Unix seconds that pass ended: what `Offline · synced 10:55` says.
static SYNCED_UNIX: AtomicI64 = AtomicI64::new(0);
/// 0 open, 1 the server paused the device, 2 the pass was frozen.
static GATE_CLOSED_BY_PASS: AtomicU8 = AtomicU8::new(0);
/// The wake pipe exists, so "Sync now" can work.
static WAKE_READY: AtomicBool = AtomicBool::new(false);

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

/// Called by the daemon loop right before `sync::run`.
pub fn pass_started() {
    PASS_BEGAN_UNIX.store(unix_now(), Ordering::SeqCst);
    PASS_RUNNING.store(true, Ordering::SeqCst);
}

/// Called instead of [`pass_finished`] when the network went away during the
/// pass: that is no failure, so what the page says about the last one stands.
pub fn pass_broken_off() {
    PASS_RUNNING.store(false, Ordering::SeqCst);
}

/// Called right after `sync::run`: records how the pass ended for the page's
/// footer and closes (or reopens) the gate that the pass's findings imply.
pub fn pass_finished(outcome: &Result<SyncReport, ApiError>) {
    PASS_RUNNING.store(false, Ordering::SeqCst);
    network::synced();
    let record = |result: PassOutcome, errors: usize| {
        LAST_PASS_OUTCOME.store(result.to_u8(), Ordering::SeqCst);
        LAST_PASS_ERRORS.store(u32::try_from(errors).unwrap_or(u32::MAX), Ordering::SeqCst);
        LAST_PASS_UNIX.store(unix_now(), Ordering::SeqCst);
    };
    match outcome {
        Err(_) => record(PassOutcome::Failed, 0),
        Ok(report) => {
            // Another kindled held the pass lock: the previous outcome stands.
            if report.skipped_locked || report.interrupted {
                return;
            }
            if report.skipped_guard {
                record(PassOutcome::Guard, 0);
            } else if report.paused_locally || report.halted {
                record(PassOutcome::Paused, 0);
            } else if report.paused {
                record(PassOutcome::Paused, 0);
                close_gate(1, "the server paused this device");
            } else if report.frozen {
                record(PassOutcome::Frozen, 0);
                close_gate(2, "the pass was frozen");
            } else {
                GATE_CLOSED_BY_PASS.store(0, Ordering::SeqCst);
                GOOD_PASS_UNIX.store(PASS_BEGAN_UNIX.load(Ordering::SeqCst), Ordering::SeqCst);
                SYNCED_UNIX.store(unix_now(), Ordering::SeqCst);
                if report.errors.is_empty() {
                    record(PassOutcome::Ok, 0);
                } else {
                    record(PassOutcome::Errors, report.errors.len());
                }
            }
        }
    }
}

fn close_gate(value: u8, why: &str) {
    GATE_CLOSED_BY_PASS.store(value, Ordering::SeqCst);
    home_watch::disarm(why);
}

/// Ends the auto-return watcher (a local PAUSE, a shutdown).
pub fn disarm_watch(why: &str) {
    home_watch::disarm(why);
}

// ---- the gate ------------------------------------------------------------------------

/// May anything be opened or relaunched right now? First failing wins:
/// `LIPC=0`, the local PAUSE file, the userstore guard, a pass that found the
/// device paused or frozen, a firmware fingerprint that does not match.
/// These are exactly the states in which the daemon promises to spawn nothing.
pub fn lipc_gate(config: &Config) -> Result<(), Gate> {
    gate_with(config, true, None)
}

fn gate_with(
    config: &Config,
    check_userstore: bool,
    firmware: Option<&Option<String>>,
) -> Result<(), Gate> {
    if !config.lipc {
        return Err(Gate::NoLipc);
    }
    if guard::locally_paused(config) {
        return Err(Gate::Paused);
    }
    if check_userstore && guard::userstore_check(config).is_err() {
        return Err(Gate::Paused);
    }
    match GATE_CLOSED_BY_PASS.load(Ordering::SeqCst) {
        1 => return Err(Gate::Paused),
        2 => return Err(Gate::Frozen),
        _ => {}
    }
    let state = State::read_quiet(&config.state_file).unwrap_or_default();
    let observed = match firmware {
        Some(fixed) => fixed.clone(),
        None => device::firmware_version(),
    };
    let fingerprint = guard::fingerprint(config, &state, observed.as_deref());
    match guard::fingerprint_gate(&fingerprint, observed.as_deref()) {
        guard::FirmwareGate::Match => Ok(()),
        _ => Err(Gate::Frozen),
    }
}

// ---- the browser's bars (full screen) --------------------------------------------

/// `FULLSCREEN=1` and the two switches it needs. Unlike `screen::enabled` it
/// does not ask whether the guard runs: bars that are away come back either
/// way.
fn full_screen_wanted(config: &Config) -> bool {
    config.fullscreen && full_screen_needs(config).is_none()
}

/// Daemon start, before Folio Home serves a page: a daemon that ended without
/// its clean stop, together with its guard, may have left the browser without
/// its bars. Then the guard that covers such an end of this one; without it
/// the pages stay as they are with `FULLSCREEN=0` (screen.rs logs why).
///
/// With `FULLSCREEN=0` nobody looks at the browser's window, so bars left away
/// by an earlier run stay away until the daemon has been started once with
/// `FULLSCREEN=1`, or the browser's process is a new one (after a restart of
/// the Kindle). `kindled doctor` says so.
pub fn prepare_screen(config: &Config) {
    if !full_screen_wanted(config) {
        return;
    }
    // The keeper does it once more when it starts, and goes on when that
    // fails; this one also counts when Folio Home cannot start.
    let _ = screen::restore(config);
    screen::start_guard(config);
}

/// May a page have the browser's bars away right now? Not on a device that
/// stands still, nor while the daemon stops.
fn bars_may_be_away(gate: Option<Gate>) -> bool {
    gate.is_none() && !signals::stopping()
}

/// The window a page gets: the one it wishes for, or the plain one.
fn frame_for(ctx: &Ctx, gate: Option<Gate>, wish: Wish) -> Frame {
    let wish = Wish {
        stock: wish.stock || !bars_may_be_away(gate),
        ..wish
    };
    ctx.bars.page(&ctx.config, wish)
}

/// The end of a clean stop: the browser has its bars, and a book that was
/// opened from Folio closes onto the Kindle's Library again, not onto the
/// address that ends with this daemon. A daemon that is killed cannot do the
/// second: that book closes onto a page that says "Not found".
fn end_full_screen(bars: &BarKeeper, config: &Config, gate: &dyn Fn() -> Result<(), Gate>) {
    if !full_screen_wanted(config) {
        return;
    }
    if bars.stop(config) && gate().is_ok() {
        lipc::return_to_library(config);
    }
}

/// `POST /close`: the Kindle's own home screen comes to the front, the page
/// stays behind it as it is (204), with the browser's bars. When the Kindle
/// does not do it, or nothing may be asked of it, a page says how to leave.
fn close_response(ctx: &Ctx) -> Response {
    ctx.bars.leaving();
    let left = ctx.gate().is_ok() && lipc::leave_to_home(&ctx.config);
    ctx.bars.give_back(&ctx.config);
    if left {
        return Response::no_content();
    }
    logln!("home: could not leave Folio for the Kindle's own home screen");
    Response::see_other(format!(
        "/{}/home?n={}",
        ctx.token,
        Notice::NoClose.code()
    ))
}

/// `POST /bar`: the page the handle was on, now with the Kindle's status bar
/// over its header. A form with `k` is a catalog page, and everything that
/// says where the person was comes along: the list a book was opened from and
/// the question before a removal too, but no notice and no refresh counter.
/// The address is built from the parsed parameters, never from the request's
/// text.
///
/// A form with `l` is the page around a site: the bars change, and the page
/// stays (204), because a page that is loaded again would start the site
/// again. Whatever is wrong with the request, or with the screen, the bars
/// come back.
fn bar_response(ctx: &Ctx, form: &Form) -> Response {
    if form.get("l").is_some() {
        match site_for(ctx, form.get("l")) {
            Some(link) => ctx.bars.toggle(
                &ctx.config,
                Target::Site(link.number),
                bars_may_be_away(ctx.gate().err()),
            ),
            None => ctx.bars.give_back(&ctx.config),
        }
        return Response::no_content();
    }
    if !screen::enabled(&ctx.config) {
        return reject("route");
    }
    let address = address_of(ctx, form);
    let joint = if address.contains('?') { '&' } else { '?' };
    Response::see_other(format!("{address}{joint}bar=1"))
}

/// The page a button was on, for a `Location` header: a catalog page when the
/// form has `k`, else one of Folio Home's.
fn address_of(ctx: &Ctx, form: &Form) -> String {
    if form.get("k").is_some() && ctx.catalog.is_some() {
        let page = Params {
            w: 0,
            r: 0,
            n: None,
            ..Params::from_form(form)
        };
        return page.href(&ctx.token).replace("&amp;", "&");
    }
    let view = view_of(&ctx.config, form);
    format!(
        "/{}/home?v={}&p={}{}{}",
        ctx.token,
        view.code(),
        page_number(form.get("p")),
        home_page::shelf_query(
            &Shelf::from_code(form.get("t")),
            Sort::from_code(form.get("s")),
            "&"
        ),
        question_query(view, form)
    )
}

/// The network as a page may know it. A device that stands still is not
/// asked: its pages say what holds it up instead.
fn network_now(ctx: &Ctx, gate: Option<Gate>) -> Network {
    match gate {
        None => network::state(&ctx.config),
        Some(_) => Network::Online,
    }
}

/// `POST /wifi`: ends airplane mode. The answer is the page the button was on
/// (`l`: the page around the site of that link), which refreshes itself until
/// the network is there and the sync it starts has run. A Kindle that is not in
/// airplane mode any more has nothing to do.
fn wifi_response(ctx: &Ctx, form: &Form) -> Response {
    let refused = match ctx.gate() {
        Err(gate) => Some(notice_for(gate)),
        Ok(()) if network::state(&ctx.config) != Network::Airplane => None,
        Ok(()) if network::turn_on(&ctx.config) => None,
        Ok(()) => Some(Notice::Failed),
    };
    if let Some(notice) = refused {
        return to_view(ctx, View::Home, Some(notice));
    }
    match site_for(ctx, form.get("l")) {
        Some(link) => Response::see_other(kept_page::site_address(&ctx.config, &ctx.token, link, form)),
        None => Response::see_other(address_of(ctx, form)),
    }
}

/// The link a request names by the n of its `HOME_LINK_n`: one digit, and
/// nothing else a request may say about it.
fn link_named<'a>(config: &'a Config, number: Option<&str>) -> Option<&'a HomeLink> {
    number
        .filter(|text| text.len() == 1 && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<usize>().ok())
        .and_then(|number| config.home_link(number))
        .filter(|link| link.url.starts_with("https://"))
}

/// The same for a link that has a page of ours around it.
fn site_link<'a>(config: &'a Config, number: Option<&str>) -> Option<&'a HomeLink> {
    link_named(config, number).filter(|link| link.frame.is_some())
}

/// The same for whoever is using the Kindle: none for a child.
fn site_for<'a>(ctx: &'a Ctx, number: Option<&str>) -> Option<&'a HomeLink> {
    site_link(&ctx.config, number).filter(|_| !child_reads(&ctx.config))
}

/// Off to a configured site in the plain browser, with its bars back.
fn leave_for(ctx: &Ctx, link: &HomeLink) -> Response {
    if full_screen_wanted(&ctx.config) {
        ctx.bars.leaving();
        ctx.bars.give_back(&ctx.config);
    }
    Response::see_other(link.url.clone())
}

/// `GET /out?l=<n>`: `HOME_LINK_n` in the plain browser. Any other number is
/// the uniform 404, for a child every number is, and the request never
/// carries an address.
fn out_response(ctx: &Ctx, query: &str) -> Response {
    let form = Form::parse(query).unwrap_or_default();
    match link_named(&ctx.config, form.get("l")).filter(|_| !child_reads(&ctx.config)) {
        Some(link) => leave_for(ctx, link),
        None => reject("route"),
    }
}

/// `GET /site/<n>`: the page around `HOME_LINK_n`, for a link that
/// `FULLSCREEN_LINKS` names; the uniform 404 for every other. While a child
/// is reading it leads to their Home: the icon in the Kindle's library is
/// there for whoever holds the Kindle. A window that keeps the browser's bars
/// has no use for a second header: there the same address leads to the site
/// itself, so the icon of a link works also with full screen off, on a paused
/// device and when the X server does not answer.
///
/// Without a network it leads to the copies that kindled keeps of the site
/// (`OFFLINE=1`), and nothing is framed: a new frame makes the browser ask for a
/// network. With one, what was done in the copies is sent first, and `query`
/// may say at which place of a kept document the site opens.
fn site_response(ctx: &Ctx, number: &str, query: &str) -> Response {
    let Some(link) = site_link(&ctx.config, Some(number)) else {
        return reject("route");
    };
    if child_reads(&ctx.config) {
        return Response::see_other(format!("/{}/home", ctx.token));
    }
    let wish = Wish {
        target: Target::Site(link.number),
        ..Wish::default()
    };
    let gate = ctx.gate().err();
    let halted = gate.is_some();
    let full = frame_for(ctx, gate, wish) == Frame::Full;
    let origin = link.frame.as_deref().unwrap_or_default();
    if kept::online(&ctx.config, link, halted) {
        let refused = kept::refused(&ctx.config, link);
        let link = &kept_page::link_at(&ctx.config, link, query);
        if !full {
            return leave_for(ctx, link);
        }
        let view = if refused {
            kept_page::refused_view(link)
        } else {
            SiteView::of(link)
        };
        return Response::framing(home_page::site_page(&ctx.token, link, &view), origin);
    }
    match kept_page::copies_at(&ctx.config, &ctx.token, link, query) {
        Some(copies) => Response::see_other(copies),
        None => {
            let view = kept_page::nothing_view(&ctx.config, &ctx.token, link);
            Response::html(home_page::site_page(&ctx.token, link, &view))
        }
    }
}

/// `/kept/<n>/...`: the copies of the site of link `n`. For the links that have
/// a page around them, and never for a child, as with the site itself. They
/// are pages of ours, so the browser's bars are away as on every other.
fn kept_response(ctx: &Ctx, request: &Request, number: &str, path: &[&str]) -> Response {
    let Some(link) = site_for(ctx, Some(number)) else {
        return reject("route");
    };
    let gate = ctx.gate().err();
    let wish = Wish {
        target: Target::Site(link.number),
        ..Wish::default()
    };
    let visit = Visit {
        config: &ctx.config,
        token: &ctx.token,
        link,
        halted: gate.is_some(),
        full: frame_for(ctx, gate, wish) == Frame::Full,
    };
    match request.method {
        Method::Get => kept_page::page(&visit, path, &request.query),
        Method::Post => match post_form(request, ctx.port) {
            Ok(form) => kept_page::act(&visit, path, &form).unwrap_or_else(|| reject("route")),
            Err(why) => reject(why),
        },
    }
}

// ---- the token, the URL and the runtime file ----------------------------------

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        out.push(char::from(
            DIGITS.get(usize::from(byte >> 4)).copied().unwrap_or(b'0'),
        ));
        out.push(char::from(
            DIGITS
                .get(usize::from(byte & 0x0f))
                .copied()
                .unwrap_or(b'0'),
        ));
    }
    out
}

/// 32 bytes from `/dev/urandom`, as 64 lower-case hex characters. Never a
/// weaker fallback.
pub fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| error.to_string())?;
    Ok(hex(&bytes))
}

fn home_url(port: u16, token: &str) -> String {
    format!("http://kindle:{port}/{token}/home")
}

/// The address of a page the browser is started for, from Folio Home's.
pub fn page_address(home: &str, target: Target) -> String {
    match (target, home.strip_suffix("home")) {
        (Target::Site(number), Some(base)) => format!("{base}site/{number}"),
        _ => home.to_string(),
    }
}

pub fn runtime_paths() -> Vec<PathBuf> {
    RUNTIME_PATHS.iter().map(PathBuf::from).collect()
}

fn private_and_ours(meta: &fs::Metadata) -> bool {
    meta.is_file() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() }
}

/// Writes the runtime file to the first candidate that takes it: unlink,
/// `O_EXCL | O_NOFOLLOW` create with mode 0600, `fchmod`, write, then `fstat`
/// and require "private and ours". Never under `/mnt/us` (FUSE: 0777).
fn write_runtime(candidates: &[PathBuf], url: &str) -> Result<PathBuf, String> {
    let body = format!("url={url}\npid={}\n", std::process::id());
    let mut last = "no candidate".to_string();
    for path in candidates {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                last = format!("{}: {error}", path.display());
                continue;
            }
        }
        let attempt = (|| -> std::io::Result<bool> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            Ok(private_and_ours(&file.metadata()?))
        })();
        match attempt {
            Ok(true) => return Ok(path.clone()),
            Ok(false) => {
                last = format!("{} is not private to this user", path.display());
                let _ = fs::remove_file(path);
            }
            Err(error) => {
                last = format!("{}: {error}", path.display());
                let _ = fs::remove_file(path);
            }
        }
    }
    Err(last)
}

/// What `kindled home open` needs from a running daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    pub url: String,
    pub pid: u32,
    pub port: u16,
}

/// `http://kindle:` + 4-5 digits + `/` + 64 lower-case hex + `/home`.
fn parse_runtime_url(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://kindle:")?;
    let (port, rest) = rest.split_once('/')?;
    let (token, tail) = rest.split_once('/')?;
    if !(4..=5).contains(&port.len()) || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if tail != "home" || !home_page::valid_sha(token) {
        return None;
    }
    port.parse().ok()
}

fn read_runtime_file(path: &Path) -> Result<(String, u32, u16), String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if !private_and_ours(&meta) {
        return Err(format!("{} is not private to this user", path.display()));
    }
    let mut text = String::new();
    file.take(512)
        .read_to_string(&mut text)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let mut lines = text.lines();
    let url = lines
        .next()
        .and_then(|line| line.strip_prefix("url="))
        .ok_or("no url line")?;
    let pid: u32 = lines
        .next()
        .and_then(|line| line.strip_prefix("pid="))
        .and_then(|value| value.parse().ok())
        .filter(|pid| *pid > 1)
        .ok_or("no usable pid line")?;
    if lines.next().is_some() {
        return Err("unexpected extra lines".into());
    }
    let port = parse_runtime_url(url).ok_or("the url line is not a Folio Home address")?;
    Ok((url.to_string(), pid, port))
}

/// The runtime file of the running daemon: valid, private, and written by the
/// process that holds the daemon lock. A leftover from a crashed daemon (dead
/// token, no lock held) never yields a URL.
pub fn read_runtime_at(candidates: &[PathBuf], lock_paths: &[PathBuf]) -> Result<Runtime, String> {
    let holder = lock::daemon_pid(lock_paths).ok_or("no daemon is running")?;
    let mut last = "no runtime file".to_string();
    for path in candidates {
        match read_runtime_file(path) {
            Ok((url, pid, port)) if pid == holder => return Ok(Runtime { url, pid, port }),
            Ok(_) => last = format!("{} belongs to another process", path.display()),
            Err(error) => {
                if fs::symlink_metadata(path).is_ok() {
                    last = error;
                }
            }
        }
    }
    Err(last)
}

pub fn read_runtime() -> Result<Runtime, String> {
    read_runtime_at(&runtime_paths(), &lock::daemon_paths())
}

// ---- starting and stopping ------------------------------------------------------

/// The running Folio Home, held by the daemon until it exits.
pub struct Home {
    config: Config,
    bars: Arc<BarKeeper>,
    catalog: Option<Arc<Catalog>>,
    runtime: PathBuf,
    port: u16,
    #[cfg_attr(not(test), allow(dead_code))]
    token: String,
}

impl Home {
    /// The port actually bound.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Writes the runtime file again when it is no longer private to this
    /// user, or gone: the launcher takes no other. The Kindle's interface
    /// opens everything in `/var/run` to a group of its own whenever it
    /// starts, also while this daemon runs. One `stat` on tmpfs otherwise.
    pub fn keep_runtime(&self) {
        if fs::symlink_metadata(&self.runtime).is_ok_and(|meta| private_and_ours(&meta)) {
            return;
        }
        let url = home_url(self.port, &self.token);
        match write_runtime(std::slice::from_ref(&self.runtime), &url) {
            Ok(_) => logln!("home: the launcher's file was open to others or gone; written again"),
            Err(error) => logln!("home: cannot write the launcher's file again ({error})"),
        }
    }

    /// Folio answers: the books that were sent without a network go out now.
    /// The catalog's thread sends them; this only tells it to.
    pub fn send_kept_books(&self) {
        if let Some(catalog) = &self.catalog {
            catalog.send_kept();
        }
    }

    /// Clean stop: end the watcher, give the browser its bars back, remove
    /// the runtime file. The listener dies with the process.
    pub fn shutdown(self) {
        home_watch::disarm("daemon stopping");
        end_full_screen(&self.bars, &self.config, &|| lipc_gate(&self.config));
        let _ = fs::remove_file(&self.runtime);
    }
}

/// Starts Folio Home when `HOME=1`. `None` means the daemon carries on
/// without it (and says why in the log).
pub fn start(config: &Config) -> Option<Home> {
    start_with(config, &runtime_paths())
}

fn start_with(config: &Config, runtime: &[PathBuf]) -> Option<Home> {
    if !config.home {
        return None;
    }
    match signals::enable_wake() {
        Ok(()) => WAKE_READY.store(true, Ordering::SeqCst),
        Err(error) => logln!("home: no wake pipe ({error}); Sync now will not work"),
    }
    let Ok(token) = random_token() else {
        logln!("home: no random source; Folio Home not started");
        return None;
    };
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, config.home_port)) {
        Ok(listener) => listener,
        Err(error) => {
            logln!(
                "home: cannot listen on 127.0.0.1:{} ({error}); the daemon carries on without Folio Home",
                config.home_port
            );
            return None;
        }
    };
    let port = listener
        .local_addr()
        .map(|addr| addr.port())
        .unwrap_or(config.home_port);
    let runtime_file = match write_runtime(runtime, &home_url(port, &token)) {
        Ok(path) => path,
        Err(error) => {
            logln!("home: cannot write the runtime file ({error}); Folio Home not started");
            return None;
        }
    };
    let catalog = Catalog::start(config, Box::new(catalog_wake));
    let bars = Arc::new(BarKeeper::new());
    let ctx = Ctx {
        config: config.clone(),
        token: token.clone(),
        port,
        firmware: None,
        check_userstore: true,
        catalog: catalog.clone(),
        bars: Arc::clone(&bars),
        swap: SwapOptions::real(),
        code: Mutex::default(),
        resume: Folio::default(),
    };
    let spawned = std::thread::Builder::new()
        .name("home".into())
        .stack_size(256 * 1024)
        .spawn(move || serve(listener, &ctx));
    if let Err(error) = spawned {
        logln!("home: cannot start the Folio Home thread ({error}); Folio Home not started");
        let _ = fs::remove_file(&runtime_file);
        return None;
    }
    bars.listen(config, home_url(port, &token));
    let auto_return = if !config.home_return {
        "off"
    } else if !config.lipc {
        "inactive: needs LIPC=1"
    } else {
        "on"
    };
    logln!("home: Folio Home listening on 127.0.0.1:{port} (auto-return {auto_return})");
    if config.home_links.iter().any(|link| link.frame.is_some()) {
        logln!("home: links in full screen: {}", sites_text(config));
    }
    Some(Home {
        config: config.clone(),
        bars,
        catalog,
        runtime: runtime_file,
        port,
        token,
    })
}

// ---- the server -------------------------------------------------------------------

/// What a request handler needs. Built once; `firmware` and `check_userstore`
/// exist so tests can stand in for the device.
pub struct Ctx {
    pub config: Config,
    pub token: String,
    pub port: u16,
    /// `Some(x)`: compare this firmware string instead of reading the device's.
    pub firmware: Option<Option<String>>,
    /// Run the userstore guard (needs a real second device; off in tests).
    pub check_userstore: bool,
    /// The catalog worker: `Some` only with `HOME=1` and `CATALOG=1`.
    pub catalog: Option<Arc<Catalog>>,
    /// Decides when the browser's bars are away (`FULLSCREEN=1`).
    pub bars: Arc<BarKeeper>,
    /// What the swap of reader positions needs from the device (the sidecar
    /// lock, appmgrd's answer, its two waits).
    pub swap: SwapOptions,
    /// The code being typed to leave a child's profile. Kept here between
    /// two taps, so a tap on a page that is about to be replaced counts too.
    pub code: Mutex<CodeEntry>,
    /// What the website last said about the books (`RESUME=1`).
    pub resume: Folio,
}

/// A code being typed.
#[derive(Default)]
pub struct CodeEntry {
    /// The id of the grown-up whose profile it leads to; empty while nobody
    /// was asked for.
    target: String,
    /// The digits so far.
    typed: String,
}

impl Ctx {
    fn gate(&self) -> Result<(), Gate> {
        gate_with(&self.config, self.check_userstore, self.firmware.as_ref())
    }

    fn home_url(&self) -> String {
        home_url(self.port, &self.token)
    }
}

/// One connection at a time, strictly sequential: this thread has nothing to
/// race with and nothing it can stall except itself.
fn serve(listener: TcpListener, ctx: &Ctx) {
    let mut backoff = Duration::ZERO;
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                backoff = Duration::ZERO;
                handle(ctx, stream, FIRST_BYTE, TOTAL)
            }
            // EMFILE and friends: do not spin; back off up to 30 s.
            Err(_) => {
                backoff = next_accept_backoff(backoff);
                std::thread::sleep(backoff);
            }
        }
    }
}

/// 100 ms, doubling per consecutive accept error, capped at 30 s.
fn next_accept_backoff(previous: Duration) -> Duration {
    previous
        .checked_mul(2)
        .unwrap_or(ACCEPT_BACKOFF_MAX)
        .clamp(Duration::from_millis(100), ACCEPT_BACKOFF_MAX)
}

const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(30);

fn handle(ctx: &Ctx, mut stream: TcpStream, first_byte: Duration, total: Duration) {
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let request = {
        let mut read = |buffer: &mut [u8], timeout: Duration| -> std::io::Result<usize> {
            stream.set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
            stream.read(buffer)
        };
        home_http::read_request(&mut read, first_byte, total)
    };
    let response = match request {
        Ok(request) => answer(ctx, &request),
        Err(reject) => {
            match reject {
                // A vanished client, or a spare connection of the browser's, is not news.
                Reject::Closed | Reject::Silent => return,
                Reject::Timeout => {}
                Reject::Limits | Reject::Malformed => log_rejection(reject.reason()),
            }
            Response::not_found()
        }
    };
    let _ = stream.write_all(&response.to_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
}

fn reject(reason: &str) -> Response {
    log_rejection(reason);
    Response::not_found()
}

/// Each rejection reason is logged at most once per `REJECT_LOG_EVERY`, with
/// the number of the ones held back: a browser asking for `/favicon.ico`, or
/// any web page firing requests at the port, must not fill kindled.log on the
/// userstore (and the runbook's "watch for these lines" must stay meaningful).
const REJECT_LOG_EVERY: Duration = Duration::from_secs(600);

#[derive(Default)]
struct RejectLog {
    /// `(reason, when it was last logged, held back since)`; a handful of reasons.
    seen: Vec<(String, Instant, u32)>,
}

impl RejectLog {
    /// The line to write now, if any.
    fn note(&mut self, reason: &str, now: Instant) -> Option<String> {
        if let Some(entry) = self.seen.iter_mut().find(|entry| entry.0 == reason) {
            if now.saturating_duration_since(entry.1) < REJECT_LOG_EVERY {
                entry.2 = entry.2.saturating_add(1);
                return None;
            }
            let held = entry.2;
            entry.1 = now;
            entry.2 = 0;
            return Some(Self::line(reason, held));
        }
        if self.seen.len() < 16 {
            self.seen.push((reason.to_string(), now, 0));
        }
        Some(Self::line(reason, 0))
    }

    fn line(reason: &str, held: u32) -> String {
        if held == 0 {
            format!("home: request rejected ({reason})")
        } else {
            format!("home: request rejected ({reason}); {held} more like it in the last 10 minutes were not logged")
        }
    }
}

static REJECT_LOG: Mutex<Option<RejectLog>> = Mutex::new(None);

fn log_rejection(reason: &str) {
    let line = {
        let mut guard = REJECT_LOG.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get_or_insert_with(RejectLog::default)
            .note(reason, Instant::now())
    };
    if let Some(line) = line {
        logln!("{line}");
    }
}

/// [`respond`], in the form the browser needs without a network: a page load
/// would make it ask the system for a connection, so the pages carry the script
/// that changes them without one (swap.rs). With a network a page is the one
/// `respond` made, byte for byte.
///
/// What is asked for by anybody but the script is a page load: the first tap
/// after airplane mode was switched on, or the start of the browser. The
/// browser asks its question then, whatever the answer is, also for a button
/// that leaves the page as it is. So it is looked for in any case, and by the
/// network there was before: the button may be `Turn on Wi-Fi`.
fn answer(ctx: &Ctx, request: &Request) -> Response {
    if !network::enabled(&ctx.config) {
        return respond(ctx, request);
    }
    if loads_a_page(ctx, request) && ctx.gate().is_ok() {
        network::watch_alert(&ctx.config);
    }
    let response = respond(ctx, request);
    let by_script = swap::by_script(request);
    if by_script && response.location.is_some() {
        return swap::redirect(response);
    }
    // A 404 stays the uniform one. It says nothing about the network either,
    // and the script shows it as it is.
    if response.status != 200 || !response.content_type.starts_with("text/html") {
        return response;
    }
    match network_now(ctx, ctx.gate().err()) {
        Network::Online => response,
        Network::Airplane | Network::Disconnected => swap::page(response),
    }
}

/// Is the browser loading a page of ours, or sending a form for one? Not for a
/// picture in a page, for what `kindled home open` says, nor for anybody
/// without the token.
fn loads_a_page(ctx: &Ctx, request: &Request) -> bool {
    let mut path = request.path.split('/').skip(1);
    let token = path.next().unwrap_or_default();
    !swap::by_script(request)
        && home_http::check_host(request.header("host"), ctx.port)
        && home_http::ct_eq(token.as_bytes(), ctx.token.as_bytes())
        && !matches!(path.next(), None | Some("cover" | "ccover" | "opening"))
}

/// Was the form sent from a kept copy of a page of a site? Such a page has our
/// own origin, so its forms pass where a foreign one does not, and they need no
/// token: an address that goes up from the page's own has it. kb lets no form
/// of a document's author through, but the site itself is not ours.
///
/// The browser says it in the `Referer`: every page of ours is sent with
/// `Referrer-Policy: same-origin`, a page that the script writes into the
/// window keeps that policy and has the address the script gave it, and a kept
/// page has no tag that could change it (`kept_page::without_metas`). Tried
/// with a Chromium, with the script and without it, also with a form that asks
/// for no referrer. A browser that sends none is not told apart: there the token
/// in the address is the only protection, as for a program on the Kindle.
fn pressed_in_a_copy(ctx: &Ctx, request: &Request) -> bool {
    let copies = format!("http://kindle:{}/{}/kept/", ctx.port, ctx.token);
    request.header("referer").is_some_and(|page| page.starts_with(&copies))
}

/// The whole routing decision, in the order of the spec: Host, token, route,
/// then for POST the content type and the origin. Every failure is the same
/// 404; the log line names only the reason.
///
/// In full screen a bare "Not found" has no way out, so an answer that is no
/// page gives the browser its bars back first. Only behind the right token:
/// nobody else can change the screen. A picture that is not there changes
/// nothing.
pub fn respond(ctx: &Ctx, request: &Request) -> Response {
    if !home_http::check_host(request.header("host"), ctx.port) {
        return reject("host");
    }
    let Some(path) = request.path.strip_prefix('/') else {
        return reject("route");
    };
    let mut segments = path.split('/');
    let first = segments.next().unwrap_or("");
    if first.len() != 64 || !home_http::ct_eq(first.as_bytes(), ctx.token.as_bytes()) {
        return reject("token");
    }
    let rest: Vec<&str> = segments.collect();
    let response = route(ctx, request, &rest);
    if response.status == 404
        && !matches!(rest.first(), Some(&("cover" | "ccover")))
        && full_screen_wanted(&ctx.config)
    {
        ctx.bars.give_back(&ctx.config);
    }
    response
}

/// `rest`: the path behind the token.
fn route(ctx: &Ctx, request: &Request, rest: &[&str]) -> Response {
    // What a kept page has: its own forms, and the buttons of the header that
    // Folio put into it.
    if request.method == Method::Post
        && !matches!(rest.first(), Some(&("kept" | "wifi" | "bar" | "close")))
        && pressed_in_a_copy(ctx, request)
    {
        return reject("origin");
    }
    match (request.method, rest) {
        (Method::Get, ["home"]) => page_response(ctx, &request.query),
        (Method::Get, ["cover", name]) => cover_response(ctx, name),
        (Method::Get, ["site", number]) => site_response(ctx, number, &request.query),
        (_, ["kept", number, path @ ..]) if network::enabled(&ctx.config) => {
            kept_response(ctx, request, number, path)
        }
        (Method::Post, ["open"]) | (Method::Post, ["sync"]) => {
            let form_type = request
                .header("content-type")
                .unwrap_or("")
                .to_ascii_lowercase();
            if !form_type.starts_with("application/x-www-form-urlencoded") {
                return reject("type");
            }
            if !home_http::check_origin(
                request.header("origin"),
                request.header("referer"),
                ctx.port,
            ) {
                return reject("origin");
            }
            let form = Form::from_body(&request.body).unwrap_or_default();
            let view = view_of(&ctx.config, &form);
            let page = page_number(form.get("p"));
            // The Library tab and order the button was on (nothing for the
            // default shelf, so the redirect is 0.5.0's).
            let shelf = Shelf::from_code(form.get("t"));
            let sort = Sort::from_code(form.get("s"));
            let opening = if rest.first() == Some(&"open") {
                open_book(ctx, &form)
            } else {
                Opening::No(request_sync(ctx))
            };
            match opening {
                Opening::No(notice) => Response::see_other(format!(
                    "/{}/home?v={}&p={page}&n={}{}{}",
                    ctx.token,
                    view.code(),
                    notice.code(),
                    home_page::shelf_query(&shelf, sort, "&"),
                    question_query(view, &form)
                )),
                Opening::Ask => Response::see_other(format!(
                    "/{}/home?v={}&id={}",
                    ctx.token,
                    View::Resume.code(),
                    form.get("id").filter(|id| home_page::valid_id(id)).unwrap_or("")
                )),
                // A book is opening: the reader takes the screen, and the page
                // that is waiting behind it must be the plain Home, not a stale
                // answer band that would greet the owner on every return.
                Opening::Opened => Response::see_other(format!("/{}/home", ctx.token)),
            }
        }
        (Method::Post, ["who"]) => match post_form(request, ctx.port) {
            Ok(form) => who_post(ctx, &form),
            Err(why) => reject(why),
        },
        (Method::Post, ["code"]) => match post_form(request, ctx.port) {
            Ok(form) => code_post(ctx, &form),
            Err(why) => reject(why),
        },
        (Method::Post, ["wifi"]) if network::enabled(&ctx.config) => {
            match post_form(request, ctx.port) {
                Ok(form) => wifi_response(ctx, &form),
                Err(why) => reject(why),
            }
        }
        (Method::Post, ["close"]) if screen::enabled(&ctx.config) => {
            match post_form(request, ctx.port) {
                Ok(_) => close_response(ctx),
                Err(why) => reject(why),
            }
        }
        // `kindled home open`, right before it starts the browser; with `l`
        // for the site of that link, which is Home while a child is reading.
        (Method::Post, ["opening"]) if screen::enabled(&ctx.config) => {
            match post_form(request, ctx.port) {
                Ok(form) => {
                    let target = match form.get("l") {
                        None => Some(Target::Home),
                        number => site_link(&ctx.config, number).map(|link| {
                            if child_reads(&ctx.config) {
                                Target::Home
                            } else {
                                Target::Site(link.number)
                            }
                        }),
                    };
                    match target {
                        Some(target) => {
                            ctx.bars.expect(target);
                            Response::no_content()
                        }
                        None => reject("route"),
                    }
                }
                Err(why) => reject(why),
            }
        }
        // Also when the guard has gone: the page around a site is still on
        // the screen, and its mark must give the bars back.
        (Method::Post, ["bar"]) if full_screen_wanted(&ctx.config) => {
            match post_form(request, ctx.port) {
                Ok(form) => bar_response(ctx, &form),
                Err(why) => reject(why),
            }
        }
        (Method::Get, ["out"]) if screen::enabled(&ctx.config) => {
            out_response(ctx, &request.query)
        }
        (Method::Get, ["cat"]) if ctx.catalog.is_some() => cat_response(ctx, &request.query),
        (Method::Get, ["ccover", name]) if ctx.catalog.is_some() => ccover_response(ctx, name),
        (Method::Post, [verb @ ("send" | "remove" | "keep" | "claim")])
            if ctx.catalog.is_some() =>
        {
            let form = match post_form(request, ctx.port) {
                Ok(form) => form,
                Err(why) => return reject(why),
            };
            let kind = match *verb {
                "send" => MutKind::Send,
                "remove" => MutKind::Remove,
                "claim" => MutKind::Claim,
                _ => MutKind::Keep,
            };
            cat_post(ctx, kind, &form)
        }
        _ => reject("route"),
    }
}

/// A POST of the catalog, the People screen or the full-screen header: form
/// content type, then the origin check. Else why it is refused.
fn post_form(request: &Request, port: u16) -> Result<Form, &'static str> {
    let form_type = request
        .header("content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if !form_type.starts_with("application/x-www-form-urlencoded") {
        return Err("type");
    }
    if !home_http::check_origin(request.header("origin"), request.header("referer"), port) {
        return Err("origin");
    }
    Ok(Form::from_body(&request.body).unwrap_or_default())
}

/// The reader profiles as the page draws them, from the cache and the choice
/// made since the daemon started. `None` with fewer than two valid readers:
/// People is off, and every page and every catalog request is 0.5.0's.
fn people_of(library: &home_cache::Library) -> Option<People> {
    let mut readers: Vec<Reader> = Vec::new();
    for reader in &library.readers {
        // The cache is a file on the userstore: what it says is checked
        // again before it reaches a page or a request.
        let name = api::clean_text(&reader.name, api::MAX_READER_NAME);
        if readers.len() < api::MAX_READERS
            && api::valid_reader_id(&reader.id)
            && !name.is_empty()
            && !readers.iter().any(|known| known.id == reader.id)
        {
            readers.push(Reader {
                name,
                ..reader.clone()
            });
        }
    }
    if readers.len() < 2 {
        return None;
    }
    let chosen = home_cache::chosen_reader();
    let active = library
        .active_reader(chosen.as_deref())
        .and_then(|active| readers.iter().position(|reader| reader.id == active.id))
        .unwrap_or(0);
    Some(People { readers, active })
}

/// The reader who is using the Kindle; `None` without People.
fn reader_of(people: Option<&People>) -> Option<&Reader> {
    people.and_then(|people| people.readers.get(people.active))
}

/// The id of the reader who is using the Kindle; `None` without People.
fn active_id(people: Option<&People>) -> Option<&str> {
    reader_of(people).map(|reader| reader.id.as_str())
}

/// The child who is using the Kindle; `None` while a grown-up is.
fn child_of(people: Option<&People>) -> Option<&Reader> {
    reader_of(people).filter(|reader| reader.child)
}

/// Is a child using the Kindle?
fn child_reads(config: &Config) -> bool {
    child_of(people_of(&home_cache::load(config)).as_ref()).is_some()
}

/// Does a book suit `child`? Only when the server said so: a book the cache
/// has no entry of, and one the server named no children for, does not.
fn suits(entry: Option<&home_cache::Entry>, child: &Reader) -> bool {
    entry.is_some_and(|entry| entry.children.contains(&child.id))
}

/// The digest of the code in front of the grown-ups' profiles, when there is
/// one. The cache is a file on the userstore: what is no digest is no code.
fn leave_code(library: &home_cache::Library) -> Option<&str> {
    library
        .leave_code
        .as_deref()
        .filter(|digest| home_page::valid_sha(digest))
}

/// The grown-up with this id.
fn grown_up<'a>(people: &'a People, id: &str) -> Option<&'a Reader> {
    people
        .readers
        .iter()
        .find(|reader| reader.id == id && !reader.child)
}

fn code_entry(ctx: &Ctx) -> MutexGuard<'_, CodeEntry> {
    ctx.code.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What leads out of the profile of the reader who is using the Kindle. The
/// keypad is there only for `View::Code`, and only once a grown-up was asked
/// for. Any other page ends the typing: the digits are forgotten, so whoever
/// comes back to the keypad starts from none. The grown-up asked for stays.
fn leave_of(ctx: &Ctx, library: &home_cache::Library, people: Option<&People>, view: View) -> Leave {
    let Some(people) = people.filter(|people| child_of(Some(*people)).is_some()) else {
        return Leave::Free;
    };
    if leave_code(library).is_none() {
        return Leave::Free;
    }
    let mut entry = code_entry(ctx);
    if view != View::Code {
        entry.typed.clear();
    }
    match grown_up(people, &entry.target) {
        Some(reader) if view == View::Code => Leave::Asking {
            name: home_page::short_name(people, reader),
            typed: entry.typed.len(),
        },
        _ => Leave::Locked,
    }
}

/// `POST /who`: the reader chosen on the People screen. Only an id that is
/// one of the cached readers; the choice is kept in memory (the next pass
/// stores it) and the answer is that reader's Home. Without People the route
/// does not exist: the uniform 404, as in 0.5.0.
///
/// From a child to a grown-up with a code set, the answer is the keypad, and
/// the reader stays who it was until `POST /code` has the right digits. Every
/// other switch is one tap, also from one child to another.
fn who_post(ctx: &Ctx, form: &Form) -> Response {
    let library = home_cache::load(&ctx.config);
    let Some(people) = people_of(&library) else {
        return reject("route");
    };
    let chosen = form
        .get("id")
        .and_then(|id| people.readers.iter().find(|reader| reader.id == id));
    match chosen {
        Some(reader)
            if !reader.child
                && child_of(Some(&people)).is_some()
                && leave_code(&library).is_some() =>
        {
            *code_entry(ctx) = CodeEntry {
                target: reader.id.clone(),
                typed: String::new(),
            };
            to_view(ctx, View::Code, None)
        }
        Some(reader) => switch_to(ctx, &people, reader),
        None => to_view(ctx, View::Who, Some(Notice::NoReader)),
    }
}

/// The redirect to a view of Folio Home, with the answer to a button.
fn to_view(ctx: &Ctx, view: View, notice: Option<Notice>) -> Response {
    let answer = notice.map_or_else(String::new, |notice| format!("&n={}", notice.code()));
    Response::see_other(format!("/{}/home?v={}{answer}", ctx.token, view.code()))
}

/// Makes `reader` the one who is using the Kindle; the answer is their Home.
///
/// With reader positions in force the choice decides whose bookmark the
/// next open moves, and with a child among the readers it decides what the
/// next page may show, so then a new choice wakes the sync loop and a pass
/// stores it at once. Until a pass has run to its end (the Kindle is offline,
/// or paused) the choice lives in memory only, and a daemon that restarts
/// meanwhile comes back with the reader stored before. With `OFFLINE=1` no pass
/// runs without a network, so then the choice is stored from here.
fn switch_to(ctx: &Ctx, people: &People, reader: &Reader) -> Response {
    let new = home_cache::chosen_reader().as_deref() != Some(reader.id.as_str());
    home_cache::choose_reader(&reader.id);
    *code_entry(ctx) = CodeEntry::default();
    if network_now(ctx, ctx.gate().err()) != Network::Online
        && !PASS_RUNNING.load(Ordering::SeqCst)
        && !halted(ctx)
    {
        home_cache::store_choice(&ctx.config, &reader.id);
    }
    if new
        && (positions::in_force(&ctx.config, people.readers.len())
            || people.readers.iter().any(|reader| reader.child))
        && WAKE_READY.load(Ordering::SeqCst)
    {
        signals::request_wake();
    }
    Response::see_other(format!("/{}/home", ctx.token))
}

/// `POST /code`: a key of the keypad. `d` is one digit, `x` clears what was
/// typed. With the last digit the code is compared: the right one switches to
/// the grown-up who was asked for, a wrong one changes nothing and says so.
/// Without a child among the readers the route does not exist. While a
/// grown-up is reading the answer is Home: a second tap on the last digit
/// comes after the switch. When nobody was asked for (the daemon has started
/// since), or a pass took the code away, the answer is `Who's reading?`.
fn code_post(ctx: &Ctx, form: &Form) -> Response {
    let library = home_cache::load(&ctx.config);
    let Some(people) =
        people_of(&library).filter(|people| people.readers.iter().any(|reader| reader.child))
    else {
        return reject("route");
    };
    if child_of(Some(&people)).is_none() {
        return Response::see_other(format!("/{}/home", ctx.token));
    }
    let mut entry = code_entry(ctx);
    let (Some(code), Some(reader)) = (leave_code(&library), grown_up(&people, &entry.target)) else {
        return to_view(ctx, View::Who, None);
    };
    if form.get("x").is_some() {
        entry.typed.clear();
    } else if let Some(digit) = form
        .get("d")
        .filter(|digit| digit.len() == 1 && digit.bytes().all(|b| b.is_ascii_digit()))
    {
        entry.typed.push_str(digit);
    }
    if entry.typed.len() < home_page::LEAVE_DIGITS {
        return to_view(ctx, View::Code, None);
    }
    let typed = std::mem::take(&mut entry.typed);
    drop(entry);
    if !home_http::ct_eq(home_cache::leave_code_digest(&typed).as_bytes(), code.as_bytes()) {
        return to_view(ctx, View::Code, Some(Notice::WrongCode));
    }
    switch_to(ctx, &people, reader)
}

/// The sync loop's wake for the catalog worker: nothing while a pass runs.
fn catalog_wake() {
    if WAKE_READY.load(Ordering::SeqCst) && !PASS_RUNNING.load(Ordering::SeqCst) {
        signals::request_wake();
    }
}

/// How long a page waits for the worker before the waiting page.
const CAT_PAGE_WAIT: Duration = Duration::from_millis(2500);
/// How long a button waits for Folio's answer.
const CAT_POST_WAIT: Duration = Duration::from_secs(9);

/// `GET /cat`: a screen from the worker, never a call from this thread.
fn cat_response(ctx: &Ctx, query: &str) -> Response {
    let Some(catalog) = ctx.catalog.as_ref() else {
        return reject("route");
    };
    let form = Form::parse(query).unwrap_or_default();
    let mut params = Params::from_form(&form);
    // A search with nothing to search for is the front, with a word.
    if capi::takes_query(&params.k) && params.q.is_empty() {
        params.k = "front".to_string();
        params.p = 1;
        params.n = Some(CatNotice::Empty);
    }
    let library = home_cache::load(&ctx.config);
    let people = people_of(&library);
    let gate = ctx.gate().err();
    // The two counters are in the address only when the page refreshes itself.
    let wish = Wish {
        bar: form.get("bar") == Some("1"),
        refresh: params.w > 0 || params.r > 0,
        ..Wish::default()
    };
    let frame = frame_for(ctx, gate, wish);
    // With People on the screen is asked for as the active reader; a page
    // that has the whole screen has room for one more row.
    let req = catalog::Req::new(&params.k, params.p, &params.q)
        .for_reader(active_id(people.as_ref()))
        .tall(frame != Frame::Stock);
    // A book they had sent without a network, and Folio refused since.
    let refused = params
        .k
        .strip_prefix("book:")
        .and_then(|id| catalog.tell(id, active_id(people.as_ref())));
    if let Some(why) = refused {
        params.n = params.n.or_else(|| CatNotice::from_code(&why));
    }
    let network = network_now(ctx, gate);
    if network != Network::Online {
        let mut model = build_model(ctx, &library, people, Ask::home(), gate, frame);
        model.net.network = network;
        return Response::html(match catalog.seen_screen(&req) {
            Some((screen, at)) => {
                model.net.seen = Some(at);
                let facts = cat_facts(ctx, catalog, &screen, true);
                cpage::render_screen(&model, &facts, &params, &screen)
            }
            None => cpage::render_offline(&model, &params),
        });
    }
    let fetched = catalog.screen(&req, CAT_PAGE_WAIT);
    let model = build_model(ctx, &library, people, Ask::home(), gate, frame);
    let html = match fetched {
        Fetched::Ready(screen) => {
            let facts = cat_facts(ctx, catalog, &screen, false);
            cpage::render_screen(&model, &facts, &params, &screen)
        }
        Fetched::Failed(problem) => {
            if problem == Problem::Unreadable {
                logln!("catalog: Folio sent an answer this Kindle could not read");
            }
            cpage::render_problem(&model, &params, problem)
        }
        Fetched::Pending if params.w >= cpage::WAIT_ROUNDS => {
            cpage::render_problem(&model, &params, Problem::Busy)
        }
        Fetched::Pending => cpage::render_waiting(&model, &params),
    };
    Response::html(html)
}

/// What only this Kindle knows about the screen's book. `offline`: there is no
/// network, so a book that was sent before cannot come either.
fn cat_facts(ctx: &Ctx, catalog: &Catalog, screen: &capi::Screen, offline: bool) -> Facts {
    let config = &ctx.config;
    let mut facts = Facts {
        removals: config.removals,
        min_free: config.min_free_bytes(),
        downloading: crate::sync::DL_ID_HASH.load(Ordering::SeqCst),
        book_in_use: false,
        cover_ready: false,
        kept: false,
    };
    if let capi::Screen::Book(book) = screen {
        facts.kept = catalog.is_kept(&book.id, offline);
        facts.cover_ready = book
            .cover
            .as_ref()
            .is_some_and(|cover| catalog.has_cover(&book.id, &cover.sha256));
        let path = read_state(config)
            .and_then(|state| state.books.get(&book.id).map(|local| local.path.clone()));
        if let Some(path) = path {
            facts.book_in_use = crate::sync::in_use(config, &book.id, &sdr::sdr_dir_for(&path));
        }
    }
    facts
}

/// `GET /ccover/<id>.jpg`: a verified cover from RAM, else the uniform 404.
fn ccover_response(ctx: &Ctx, name: &str) -> Response {
    let bytes = ctx
        .catalog
        .as_ref()
        .zip(name.strip_suffix(".jpg").filter(|id| capi::valid_book_id(id)))
        .and_then(|(catalog, id)| catalog.cover_bytes(id));
    match bytes {
        Some(bytes) => Response::jpeg(bytes),
        None => reject("route"),
    }
}

/// `POST /send`, `/remove`, `/keep`, `/claim`: checked against local truth,
/// then one call by the worker (as the active reader, with People on); the
/// answer is a redirect to the book page.
fn cat_post(ctx: &Ctx, kind: MutKind, form: &Form) -> Response {
    let Some(catalog) = ctx.catalog.as_ref() else {
        return reject("route");
    };
    let people = people_of(&home_cache::load(&ctx.config));
    let reader = active_id(people.as_ref());
    // "Make it mine" needs a reader to make it theirs: without People the
    // route does not exist, as in 0.5.0.
    if kind == MutKind::Claim && reader.is_none() {
        return reject("route");
    }
    let origin = Params::from_form(form).origin();
    let Some(id) = form.get("id").filter(|id| capi::valid_book_id(id)) else {
        return Response::see_other(cpage::redirect_url(
            &ctx.token,
            None,
            &origin,
            Some(CatNotice::Unknown),
        ));
    };
    let notice = cat_mutation(ctx, catalog, kind, id, reader);
    Response::see_other(cpage::redirect_url(&ctx.token, Some(id), &origin, notice))
}

fn cat_mutation(
    ctx: &Ctx,
    catalog: &Catalog,
    kind: MutKind,
    id: &str,
    reader: Option<&str>,
) -> Option<CatNotice> {
    let config = &ctx.config;
    let on_kindle = || read_state(config).is_some_and(|state| state.books.contains_key(id));
    let offline = || network_now(ctx, ctx.gate().err()) != Network::Online;
    // Of the four only a send can wait for the network.
    let keep = || {
        if halted(ctx) {
            return Some(CatNotice::Offline);
        }
        catalog.keep(id, reader).err()
    };
    if kind != MutKind::Send && offline() {
        return Some(CatNotice::Offline);
    }
    match kind {
        MutKind::Send => {
            if !catalog.is_seen(id) {
                return Some(CatNotice::Unknown);
            }
            let free = guard::nearest_existing(&config.document_dir)
                .and_then(|dir| device::free_bytes(&dir));
            if !cpage::room_for(catalog.size_of(id), free, config.min_free_bytes()) {
                return Some(CatNotice::NoSpace);
            }
            if offline() {
                return keep();
            }
        }
        MutKind::Remove => {
            if !on_kindle() {
                return Some(CatNotice::Unknown);
            }
            if !config.removals {
                return Some(CatNotice::RmOff);
            }
            if !catalog.take_removal() {
                return Some(CatNotice::Refused);
            }
        }
        MutKind::Keep | MutKind::Claim => {
            if !on_kindle() && !catalog.is_seen(id) {
                return Some(CatNotice::Unknown);
            }
        }
    }
    match catalog.mutate(kind, id, reader, CAT_POST_WAIT) {
        Mutated::Answer(Outcome::Done) => (kind == MutKind::Send).then_some(CatNotice::Sent),
        // The network went between the page and the button.
        Mutated::Answer(Outcome::Notice(CatNotice::Offline | CatNotice::Unsure))
            if kind == MutKind::Send && {
                network::forget();
                offline()
            } =>
        {
            keep()
        }
        Mutated::Answer(Outcome::Notice(notice)) => Some(notice),
        Mutated::Answer(Outcome::Silent) => None,
        Mutated::Waiting => Some(CatNotice::Wait),
        Mutated::Busy => Some(CatNotice::Busy),
    }
}

/// `p`: digits, 1..=999; anything else is page 1.
fn page_number(value: Option<&str>) -> usize {
    value
        .filter(|text| text.len() <= 4 && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<usize>().ok())
        .map_or(1, |page| page.clamp(1, 999))
}

/// What a button of the question where to go on says (`at`). A closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// At the website's page.
    Website,
    /// Where the Kindle has the book.
    Kindle,
    /// Back where the Kindle had it before.
    Undo,
    /// Stay at the website's page.
    Keep,
}

impl Answer {
    fn from_code(code: Option<&str>) -> Option<Answer> {
        match code {
            Some("web") => Some(Answer::Website),
            Some("kindle") => Some(Answer::Kindle),
            Some("undo") => Some(Answer::Undo),
            Some("keep") => Some(Answer::Keep),
            _ => None,
        }
    }

    /// Is it one of the way back, not of the question before the book opens?
    fn about_undo(answer: Option<Answer>) -> bool {
        matches!(answer, Some(Answer::Undo | Answer::Keep))
    }
}

/// The view a request names. The question exists only with `RESUME=1`; until
/// then its name is as unknown as any other and means Home.
fn view_of(config: &Config, form: &Form) -> View {
    let view = View::from_code(form.get("v"));
    if view == View::Resume && !config.resume {
        View::Home
    } else {
        view
    }
}

/// What the address of the question needs besides its name: the book, and
/// whether it is about the way back. Empty for every other view.
fn question_query(view: View, form: &Form) -> String {
    match form.get("id").filter(|id| view == View::Resume && home_page::valid_id(id)) {
        Some(id) if Answer::about_undo(Answer::from_code(form.get("at"))) => {
            format!("&id={id}&at=undo")
        }
        Some(id) => format!("&id={id}"),
        None => String::new(),
    }
}

/// What a request asks of the Home page.
struct Ask {
    /// The book the question is about, and whether it is about the way back.
    question: Option<(String, bool)>,
    view: View,
    page: usize,
    shelf: Shelf,
    sort: Sort,
    notice: Option<Notice>,
}

impl Ask {
    /// Plain Home: what a catalog page needs for its bar and its facts.
    fn home() -> Ask {
        Ask {
            question: None,
            view: View::Home,
            page: 1,
            shelf: Shelf::Mine,
            sort: Sort::Recent,
            notice: None,
        }
    }
}

fn page_response(ctx: &Ctx, query: &str) -> Response {
    let form = Form::parse(query).unwrap_or_default();
    let view = view_of(&ctx.config, &form);
    let ask = Ask {
        question: form
            .get("id")
            .filter(|id| view == View::Resume && home_page::valid_id(id))
            .map(|id| (id.to_string(), Answer::about_undo(Answer::from_code(form.get("at"))))),
        view,
        page: page_number(form.get("p")),
        shelf: Shelf::from_code(form.get("t")),
        sort: Sort::from_code(form.get("s")),
        // The band of `POST /close` belongs to a route that only exists in
        // full screen.
        notice: form
            .get("n")
            .and_then(Notice::from_code)
            .filter(|notice| *notice != Notice::NoClose || screen::enabled(&ctx.config))
            .filter(|notice| {
                !matches!(notice, Notice::NoResume | Notice::NoBack) || ctx.config.resume
            }),
    };
    let library = home_cache::load(&ctx.config);
    let people = people_of(&library);
    let gate = ctx.gate().err();
    let wish = Wish {
        bar: form.get("bar") == Some("1"),
        // "Use the X of the browser" needs the browser's bars.
        stock: ask.notice == Some(Notice::NoClose),
        // The page that waits for the network after `Turn on Wi-Fi`.
        refresh: form.get("r") == Some("1") && network::enabled(&ctx.config),
        ..Wish::default()
    };
    let frame = frame_for(ctx, gate, wish);
    Response::html(home_page::render(&build_model(
        ctx, &library, people, ask, gate, frame,
    )))
}

/// `GET /cover/<sha256>.jpg`: a cover of the library, else the uniform 404. The
/// browser keeps it, so a page does not fetch its covers again at every tap.
/// Not one whose bytes are no longer those of its name: a damaged file would
/// be shown long after the next sync has replaced it. The catalog's covers
/// (`/ccover/<id>.jpg`) are named by their book, whose cover can change.
fn cover_response(ctx: &Ctx, name: &str) -> Response {
    let Some(sha) = name
        .strip_suffix(".jpg")
        .filter(|sha| home_page::valid_sha(sha))
    else {
        return reject("route");
    };
    let library = home_cache::load(&ctx.config);
    match home_cache::read_cover(&ctx.config, &library, sha) {
        Some(bytes) => Response {
            keep: hex(&Sha256::digest(&bytes)) == sha,
            ..Response::jpeg(bytes)
        },
        None => reject("route"),
    }
}

/// `state.json`, else its backup; a missing file is an empty state (nothing
/// delivered yet), anything unreadable is `None` ("storage not available").
fn read_state(config: &Config) -> Option<State> {
    if fs::symlink_metadata(&config.state_file)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Some(State::default());
    }
    State::read_quiet(&config.state_file)
        .or_else(|| State::read_quiet(&config.state_file.with_extension("json.bak")))
}

fn notice_for(gate: Gate) -> Notice {
    match gate {
        Gate::NoLipc => Notice::NoLipc,
        Gate::Paused => Notice::Paused,
        Gate::Frozen => Notice::Frozen,
    }
}

/// A book kindled tracks sits directly in the documents folder.
fn directly_in(dir: &Path, path: &Path) -> bool {
    path.parent() == Some(dir) && path.file_name().is_some()
}

/// The local pause and the userstore guard, asked again right before a write.
fn halted(ctx: &Ctx) -> bool {
    guard::locally_paused(&ctx.config)
        || (ctx.check_userstore && guard::userstore_check(&ctx.config).is_err())
}

/// Reader positions: before a book is opened, its live sidecar must be the
/// active reader's. Nothing happens (not even a read of the cache) unless
/// the switch is on, and nothing unless it is in force: People on, so there
/// is an active reader to hold the book for. The owner is the one the cache
/// knows. After a swap the sync loop is woken, so the sidecar just put
/// aside reaches the server under its reader's name. `Err`: the book must
/// not be opened.
fn hold_for_active_reader(ctx: &Ctx, id: &str, path: &Path) -> Result<(), Notice> {
    let config = &ctx.config;
    if !config.positions {
        return Ok(());
    }
    let library = home_cache::load(config);
    let Some(people) = people_of(&library) else {
        return Ok(());
    };
    if !positions::in_force(config, people.readers.len()) {
        return Ok(());
    }
    let Some(reader) = active_id(Some(&people)) else {
        return Ok(());
    };
    let owner = library
        .books
        .get(id)
        .and_then(|entry| entry.reader.as_deref());
    match positions::hold(config, &ctx.swap, &|| halted(ctx), id, path, reader, owner) {
        Ok(Held::Swapped) => {
            if WAKE_READY.load(Ordering::SeqCst) {
                signals::request_wake();
            }
            Ok(())
        }
        Ok(Held::Already | Held::Named) => Ok(()),
        Err(Refusal::Saving) => Err(Notice::Saving),
        Err(Refusal::Paused) => Err(Notice::Paused),
        Err(Refusal::Failed) => Err(Notice::NoSwap),
    }
}

/// The reader whose page on the website counts: the active one, with
/// `RESUME=1` and reader positions in force.
fn resuming<'a>(config: &Config, people: Option<&'a People>) -> Option<&'a str> {
    let people = people?;
    (config.resume && positions::in_force(config, people.readers.len()))
        .then(|| active_id(Some(people)))
        .flatten()
}

/// The website's page of a book, as far as it is known here, for the very file
/// this Kindle holds. `None` while the clocks cannot be compared.
fn website_offer(
    ctx: &Ctx,
    library: &home_cache::Library,
    id: &str,
    book: &BookState,
    reader: &str,
) -> Option<ResumeOffer> {
    if !library.resume {
        return None;
    }
    let cached = library.books.get(id).and_then(|entry| entry.resume.get(reader));
    ctx.resume
        .offer(id, reader, cached, GOOD_PASS_UNIX.load(Ordering::SeqCst))
        .filter(|offer| resume::fits(offer, &book.sha256))
}

/// The website's page of a book when it is the later one, with the page the
/// reader has on this Kindle: what their button shows and a question is about.
fn later_on_website(
    ctx: &Ctx,
    library: &home_cache::Library,
    id: &str,
    book: &BookState,
    reader: &str,
) -> Option<(ResumeOffer, Own)> {
    let offer = website_offer(ctx, library, id, book, reader)?;
    let owner = library.books.get(id).and_then(|entry| entry.reader.as_deref());
    let own = resume::own(&ctx.config, id, &book.path, reader, owner);
    (resume::decide(own, &offer, Some(offer.at)) != Verdict::Kindle).then_some((offer, own))
}

/// Where a tapped book is to open.
enum Page {
    /// Where the Kindle has it: nothing is written.
    Kindle,
    /// At the website's page. `seen` is the page that was compared with it.
    Website { reader: String, offer: ResumeOffer, seen: Own },
    /// Where it was before it was opened at the website's page.
    Undo { reader: String },
}

/// Decides that, before anything is moved or written. `Err`: the book does not
/// open now, because the reader is asked first or their answer cannot be
/// followed.
fn page_for(ctx: &Ctx, form: &Form, id: &str, book: &BookState) -> Result<Page, Opening> {
    let config = &ctx.config;
    if !config.resume {
        return Ok(Page::Kindle);
    }
    let library = home_cache::load(config);
    let people = people_of(&library);
    let Some(reader) = resuming(config, people.as_ref()) else {
        return Ok(Page::Kindle);
    };
    let owner = library.books.get(id).and_then(|entry| entry.reader.as_deref());
    resume::forget_unmade(config, &ctx.swap, &|| halted(ctx), id, book, reader, owner);
    let answer = Answer::from_code(form.get("at"));
    match answer {
        Some(Answer::Kindle) => return Ok(Page::Kindle),
        Some(Answer::Keep) => {
            resume::keep(config, &ctx.swap, &|| halted(ctx), id, reader);
            return Ok(Page::Kindle);
        }
        Some(Answer::Undo) => {
            return match resume::undoable(config, id, book, reader, owner) {
                Some(_) => Ok(Page::Undo { reader: reader.to_string() }),
                None => Err(Opening::No(Notice::NoBack)),
            }
        }
        Some(Answer::Website) | None => {}
    }
    let Some(offer) = website_offer(ctx, &library, id, book, reader) else {
        // The page somebody has just chosen is no longer to be had: the book
        // must not open anywhere else without a word.
        return if answer.is_some() {
            Err(Opening::No(Notice::NoResume))
        } else {
            Ok(Page::Kindle)
        };
    };
    let seen = resume::own(config, id, &book.path, reader, owner);
    if seen == Own::Unclear {
        logln!(
            "resume: the page of {id} for reader {reader} cannot be read on this Kindle; the \
             website's is not used"
        );
    }
    let said = form.get("w").and_then(|at| at.parse::<i64>().ok());
    let website = |offer| Page::Website { reader: reader.to_string(), offer, seen };
    match (resume::decide(seen, &offer, said), answer) {
        (Verdict::Kindle, _) => Ok(Page::Kindle),
        // The answer is about the page the question showed, not a later one.
        (_, Some(_)) if said == Some(offer.at) => Ok(website(offer)),
        (Verdict::Website, None) => Ok(website(offer)),
        _ => Err(Opening::Ask),
    }
}

/// Puts the book, which the reader holds by now, on the page it is to open
/// at. `Err`: it is not there, and the book must not open.
fn set_page(ctx: &Ctx, id: &str, book: &BookState, page: &Page) -> Result<(), Notice> {
    let config = &ctx.config;
    let stopped = || halted(ctx);
    let written = match page {
        Page::Kindle => return Ok(()),
        Page::Website { reader, offer, seen } => {
            let written =
                resume::write(config, &ctx.swap, &stopped, id, &book.path, reader, offer, *seen);
            if written == Err(Refusal::Failed) {
                ctx.resume.refuse(id, reader, offer);
            }
            written
        }
        Page::Undo { reader } => resume::undo(config, &ctx.swap, &stopped, id, book, reader),
    };
    written.map_err(|refusal| match refusal {
        Refusal::Saving => Notice::Saving,
        Refusal::Paused => Notice::Paused,
        Refusal::Failed if matches!(page, Page::Undo { .. }) => Notice::NoBack,
        Refusal::Failed => Notice::NoResume,
    })
}

/// Asks Folio where the active reader is in the tapped book, unless the form
/// says already where it is to open. True when that took a request: up to two
/// seconds in which a pass may have replaced or removed the file.
fn ask_folio(ctx: &Ctx, form: &Form, id: &str) -> bool {
    let config = &ctx.config;
    if !config.resume || Answer::from_code(form.get("at")).is_some() {
        return false;
    }
    let library = home_cache::load(config);
    let people = people_of(&library);
    resuming(config, people.as_ref())
        .filter(|_| library.resume)
        .is_some_and(|reader| ctx.resume.ask(config, id, reader))
}

/// What became of a tap on a book.
enum Opening {
    /// The launch was accepted: there is nothing to say.
    Opened,
    /// The reader is asked where to go on first.
    Ask,
    /// Why not.
    No(Notice),
}

/// The book `id` as kindled's own state has it, when it may be opened now:
/// the path comes from there, never from the request, and is checked before
/// use. A child opens only the books that suit them: any other is unknown.
fn openable(ctx: &Ctx, id: &str) -> Result<BookState, Notice> {
    let config = &ctx.config;
    let book = read_state(config)
        .and_then(|mut state| state.books.remove(id))
        .ok_or(Notice::Unknown)?;
    let library = home_cache::load(config);
    if child_of(people_of(&library).as_ref())
        .is_some_and(|child| !suits(library.books.get(id), child))
    {
        return Err(Notice::Unknown);
    }
    ctx.gate().map_err(notice_for)?;
    let path = &book.path;
    if !directly_in(&config.document_dir, path) {
        return Err(Notice::Unknown);
    }
    if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        return Err(Notice::Missing);
    }
    let inside = match (
        fs::canonicalize(path),
        fs::canonicalize(&config.document_dir),
    ) {
        (Ok(real), Ok(documents)) => real.starts_with(documents),
        _ => false,
    };
    if inside {
        Ok(book)
    } else {
        Err(Notice::Unknown)
    }
}

/// `POST /open`: only an [`openable`] book. Under
/// reader positions the book's live sidecar is made the active reader's
/// first, and a book whose sidecar cannot be swapped is not opened. Where the
/// website has a later page the book is put there, or the reader is asked
/// (`page_for`); a page that cannot be set opens nothing either.
///
/// Whatever the switches say, a book whose file a pass is replacing at this
/// moment does not open, nor one whose places in the text are not put right
/// after a replacement that was cut short (`places::ready`, which does it now
/// when it can).
fn open_book(ctx: &Ctx, form: &Form) -> Opening {
    let config = &ctx.config;
    let Some(id) = form.get("id").filter(|id| home_page::valid_id(id)) else {
        return Opening::No(Notice::Unknown);
    };
    // Said first and looked for second: a pass does it the other way round, so
    // one of the two gives way.
    let announced = crate::sync::announce_opening(id);
    if crate::sync::being_replaced(id) {
        return Opening::No(Notice::Updating);
    }
    let mut book = match openable(ctx, id) {
        Ok(book) => book,
        Err(notice) => return Opening::No(notice),
    };
    let own_pass = PASS_RUNNING.load(Ordering::SeqCst);
    if !crate::sync::places::ready(config, &ctx.swap, &|| halted(ctx), own_pass, id) {
        return Opening::No(Notice::Updating);
    }
    if ask_folio(ctx, form, id) {
        // Everything is looked at again after the wait. A pass that has just
        // replaced or removed the file has not necessarily said so in the
        // state yet.
        book = match openable(ctx, id) {
            Ok(now) if now.path == book.path && now.sha256 == book.sha256 => now,
            Ok(_) | Err(Notice::Unknown | Notice::Missing) => {
                return Opening::No(Notice::Saving)
            }
            Err(notice) => return Opening::No(notice),
        };
    }
    let path = &book.path;
    let page = match page_for(ctx, form, id, &book) {
        Ok(page) => page,
        Err(instead) => return instead,
    };
    if let Err(notice) =
        hold_for_active_reader(ctx, id, path).and_then(|()| set_page(ctx, id, &book, &page))
    {
        return Opening::No(notice);
    }
    let encoded = home_page::percent_encode_path(path.as_os_str().as_bytes());
    // Armed (and subscribed to the app events) BEFORE the launch, so the
    // reader's own "go 1" cannot be missed; only our own /open arms, and only
    // with HOME_RETURN=1 and LIPC=1. A refused launch takes it back.
    home_watch::arm(config, ctx.home_url());
    let saved = screen::enabled(config) && config.home_return && save_return(ctx);
    ctx.bars.opening(saved);
    if !lipc::open_book(config, &encoded) {
        // The next book, opened somewhere else, must not close onto Folio.
        if saved {
            lipc::return_to_library(config);
            ctx.bars.not_opened();
        }
        home_watch::disarm("the Kindle did not accept the book");
        return Opening::No(Notice::Failed);
    }
    announced.accepted();
    Opening::Opened
}

/// Asks the Kindle to show Folio Home itself when the book is closed, without
/// the Library in between. A Kindle that refuses still has the watcher, so
/// the refusal is logged once and the book opens. True: it is set.
fn save_return(ctx: &Ctx) -> bool {
    static REFUSED: AtomicBool = AtomicBool::new(false);
    let saved = lipc::save_return(&ctx.config, &ctx.home_url());
    if !saved && !REFUSED.swap(true, Ordering::SeqCst) {
        logln!("home: the Kindle did not take the way back to Folio; auto-return does it");
    }
    saved
}

/// `POST /sync`: wakes the daemon loop. Never queued behind a running pass,
/// and the pass it causes is the ordinary one (guards, lock, pause all apply).
/// Without a network there is nothing to wake it for: the page that comes says
/// `Offline`, and the pass runs by itself when the network is back.
fn request_sync(ctx: &Ctx) -> Notice {
    if guard::locally_paused(&ctx.config) {
        return Notice::Paused;
    }
    if PASS_RUNNING.load(Ordering::SeqCst) {
        return Notice::Busy;
    }
    if !WAKE_READY.load(Ordering::SeqCst) {
        return Notice::Failed;
    }
    if network_now(ctx, ctx.gate().err()) == Network::Online {
        signals::request_wake();
    }
    Notice::Sync
}

fn last_sync_status(config: &Config) -> SyncStatus {
    let running = PASS_RUNNING.load(Ordering::SeqCst);
    let when = LAST_PASS_UNIX.load(Ordering::SeqCst);
    if when > 0 {
        return SyncStatus {
            when: Some(when),
            outcome: PassOutcome::from_u8(LAST_PASS_OUTCOME.load(Ordering::SeqCst)),
            errors: LAST_PASS_ERRORS.load(Ordering::SeqCst),
            running,
        };
    }
    // No pass in this daemon yet: whatever last-sync.txt remembers.
    let text = fs::read_to_string(lastsync::path(config)).unwrap_or_default();
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .map(str::trim)
    };
    let outcome = match field("result:") {
        Some("ok") => PassOutcome::Ok,
        Some(result) if result.starts_with("finished with errors") => PassOutcome::Errors,
        Some(result) if result.starts_with("FAILED") => PassOutcome::Failed,
        Some(result) if result.starts_with("paused") || result.starts_with("stopped early") => {
            PassOutcome::Paused
        }
        _ => PassOutcome::Never,
    };
    let errors = field("counters:")
        .and_then(|counters| {
            counters
                .split_whitespace()
                .find_map(|part| part.strip_prefix("errors="))
        })
        .and_then(|count| count.parse().ok())
        .unwrap_or(1);
    SyncStatus {
        when: field("time:").and_then(parse_local_timestamp),
        outcome,
        errors,
        running,
    }
}

/// What a page says about the network and what waits for it. The default, a
/// Kindle with a network and nothing to send, with `OFFLINE=0` and on a device
/// that stands still.
fn net_of(
    ctx: &Ctx,
    gate: Option<Gate>,
    people: Option<&People>,
    arrived: &dyn Fn(&str) -> bool,
) -> Net {
    let config = &ctx.config;
    if gate.is_some() || !network::enabled(config) {
        return Net::default();
    }
    let child = child_of(people);
    let books = ctx.catalog.as_ref().map_or(0, |catalog| {
        catalog
            .kept()
            .iter()
            .filter(|book| !arrived(&book.id) && child.is_none_or(|child| child.id == book.u))
            .count()
    });
    // What was done in the site's copies is not the child's.
    let actions = if child.is_some() { 0 } else { kept::waiting(config) };
    let synced = match SYNCED_UNIX.load(Ordering::SeqCst) {
        // Not in this daemon: the last pass before it, when that went well.
        0 => Some(last_sync_status(config))
            .filter(|last| matches!(last.outcome, PassOutcome::Ok | PassOutcome::Errors))
            .and_then(|last| last.when),
        when => Some(when),
    };
    Net {
        network: network::state(config),
        connecting: network::pressed(),
        synced,
        waiting: books.saturating_add(actions),
        refused: ctx
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.refused(active_id(people))),
        seen: None,
    }
}

/// `YYYY-MM-DD HH:MM:SS` in local time (the log's own format) to unix seconds.
fn parse_local_timestamp(text: &str) -> Option<i64> {
    let (date, clock) = text.split_once(' ')?;
    let mut date = date.split('-').map(|part| part.parse::<i32>().ok());
    let mut clock = clock.split(':').map(|part| part.parse::<i32>().ok());
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    parts.tm_year = date.next()??.checked_sub(1900)?;
    parts.tm_mon = date.next()??.checked_sub(1)?;
    parts.tm_mday = date.next()??;
    parts.tm_hour = clock.next()??;
    parts.tm_min = clock.next()??;
    parts.tm_sec = clock.next()??;
    parts.tm_isdst = -1;
    let secs = unsafe { libc::mktime(&mut parts) };
    #[allow(clippy::useless_conversion)] // time_t is i32 or i64 by target
    let secs = i64::from(secs);
    (secs != -1).then_some(secs)
}

/// Each reader's own place in one book, with reader positions in force:
/// what the pages show that reader instead of the book's one value.
///
/// A reader's own is what the server holds of them (`entry.readers`), and
/// their last read is the newer of the server's and their bookmark on this
/// Kindle: the live sidecar (`live`, its newest content mtime) when they
/// hold it, else their sidecar put aside. While nobody holds a book its
/// live sidecar is its owner's. A reader the server holds nothing of has
/// the book's one value when it is theirs: the owner's, and in a shared
/// book nobody holds everybody's, together with that book's live sidecar
/// (whoever read it there, it is the book's one bookmark; a reader with a
/// place of their own in it is not given that bookmark). Anybody else has
/// only their bookmark, and without one no place at all: the book is new to
/// them.
fn places(
    readers: &[Reader],
    entry: Option<&home_cache::Entry>,
    owner: Option<&str>,
    live: Option<u64>,
    local: &positions::Local,
) -> Vec<Place> {
    readers
        .iter()
        .filter_map(|reader| {
            let id = reader.id.as_str();
            let shared_and_unheld = owner.is_none() && local.holder.is_none();
            // The live sidecar is known to be this reader's when they hold
            // the book, and while nobody does when they own it.
            let holds = match local.holder.as_deref() {
                Some(holder) => holder == id,
                None => owner == Some(id),
            };
            let bookmark = if holds {
                live
            } else {
                local
                    .stashed
                    .iter()
                    .find(|(aside, _)| aside == id)
                    .and_then(|(_, mtime)| *mtime)
            };
            let place = |progress, sidecar, server| Place {
                reader: reader.id.clone(),
                progress,
                last_read: home_page::combine_last_read(sidecar, server),
            };
            if let Some(own) = entry.and_then(|entry| entry.readers.get(id)) {
                return Some(place(own.progress_percent, bookmark, own.last_read_at));
            }
            if owner == Some(id) || shared_and_unheld {
                let theirs = place(
                    entry.and_then(|entry| entry.progress_percent),
                    if shared_and_unheld { live } else { bookmark },
                    entry.and_then(|entry| entry.last_read_at),
                );
                let any = theirs.progress.is_some() || theirs.last_read.is_some();
                return (any || local.has(id)).then_some(theirs);
            }
            local.has(id).then(|| place(None, bookmark, None))
        })
        .collect()
}

/// The website's page is where the book will open or what the reader will be
/// asked about: their place says so, whatever number the server sent.
fn show_website(places: &mut Vec<Place>, web: &WebPlace) {
    let (progress, read) = (Some(web.percent), u64::try_from(web.at).ok());
    match places.iter_mut().find(|place| place.reader == web.reader) {
        Some(place) => {
            place.progress = progress;
            place.last_read = place.last_read.max(read);
        }
        None => places.push(Place { reader: web.reader.clone(), progress, last_read: read }),
    }
}

/// The question where `reader` wants to go on in the book `id`, or (`undo`)
/// whether they want to go back. `None` when there is nothing to ask: the
/// Kindle has the later page by now, or the day to go back is over.
fn question_of(
    ctx: &Ctx,
    library: &home_cache::Library,
    state: &State,
    shown: &[BookView],
    reader: &str,
    (id, undo): &(String, bool),
) -> Option<Question> {
    let view = shown.iter().find(|view| view.id == *id && view.available)?;
    let (title, id) = (view.title.clone(), id.clone());
    if *undo {
        let undo = undoable(&ctx.config, library, state, &id, reader)?;
        return Some(Question {
            id,
            title,
            undo: true,
            certain: true,
            website: Where { percent: undo.web.percent, at: Some(undo.at) },
            kindle: undo.kindle.map(|kindle| Where {
                percent: resume::percent(kindle.position, undo.length),
                at: None,
            }),
            kindle_first: true,
        });
    }
    let (offer, own) = later_on_website(ctx, library, &id, state.books.get(&id)?, reader)?;
    Some(Question {
        id,
        title,
        undo: false,
        certain: offer.exact,
        website: Where { percent: offer.percent, at: Some(offer.at) },
        kindle: match own {
            Own::Left { position, at } => Some(Where {
                percent: resume::percent(position, offer.length),
                at: Some(at),
            }),
            Own::Nothing | Own::Unclear => None,
        },
        kindle_first: matches!(own, Own::Left { position, .. } if position > offer.position),
    })
}

/// `resume::undoable` for a book of the state.
fn undoable(
    config: &Config,
    library: &home_cache::Library,
    state: &State,
    id: &str,
    reader: &str,
) -> Option<Undo> {
    let owner = library.books.get(id).and_then(|entry| entry.reader.as_deref());
    resume::undoable(config, id, state.books.get(id)?, reader, owner)
}

/// The last book `reader` was taken to the website's page in, while they can
/// still go back.
fn undone_of(
    config: &Config,
    library: &home_cache::Library,
    state: &State,
    shown: &[BookView],
    reader: &str,
) -> Option<Undone> {
    shown
        .iter()
        .filter(|view| view.available)
        .filter_map(|view| Some((view, undoable(config, library, state, &view.id, reader)?)))
        .max_by_key(|(_, undo)| undo.applied)
        .map(|(view, undo)| Undone { id: view.id.clone(), percent: undo.web.percent })
}

/// Everything the page shows, read from local files only (no request to the
/// server, ever). `library` is the cache as just loaded, `people` the reader
/// profiles it holds (`None`: People is off, and no book has an owner),
/// `gate` what `Ctx::gate` said and `frame` the window `frame_for` made.
/// While a child is reading, the books, the titles on their way, the links
/// and the address that are not for them are left out here, so no page can
/// show one.
fn build_model(
    ctx: &Ctx,
    library: &home_cache::Library,
    people: Option<People>,
    ask: Ask,
    gate: Option<Gate>,
    frame: Frame,
) -> PageModel {
    let config = &ctx.config;
    let storage = if ctx.check_userstore {
        guard::userstore_check(config).is_ok()
    } else {
        true
    };
    let state = if storage { read_state(config) } else { None };
    let storage_ok = state.is_some();
    let state = state.unwrap_or_default();
    // Whose a cached book is: only ever one of the readers the page draws.
    let owner_of = |entry: Option<&home_cache::Entry>| -> Option<String> {
        let id = entry?.reader.as_deref()?;
        people
            .as_ref()?
            .readers
            .iter()
            .any(|reader| reader.id == id)
            .then(|| id.to_string())
    };
    let readers: &[Reader] = people
        .as_ref()
        .map_or(&[], |people| people.readers.as_slice());
    let own_places = positions::in_force(config, readers.len());
    let child = child_of(people.as_ref());
    let shown = |entry: Option<&home_cache::Entry>| child.is_none_or(|child| suits(entry, child));
    let resuming = resuming(config, people.as_ref());

    let books: Vec<BookView> = state
        .books
        .iter()
        .filter(|(id, _)| shown(library.books.get(*id)))
        .map(|(id, book)| {
            let entry = library.books.get(id);
            let stem = book
                .path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned());
            let title = entry
                .map(|entry| entry.title.clone())
                .filter(|title| !title.trim().is_empty())
                .or(stem)
                .unwrap_or_else(|| id.clone());
            let local_read = sdr::latest_mtime(&sdr::sdr_dir_for(&book.path));
            let owner = owner_of(entry);
            let mut places = own_places.then(|| {
                places(
                    readers,
                    entry,
                    owner.as_deref(),
                    local_read,
                    &positions::local(config, id),
                )
            });
            let web = resuming.and_then(|reader| {
                let (offer, _) = later_on_website(ctx, library, id, book, reader)?;
                Some(WebPlace { reader: reader.to_string(), percent: offer.percent, at: offer.at })
            });
            if let (Some(places), Some(web)) = (places.as_mut(), web.as_ref()) {
                show_website(places, web);
            }
            BookView {
                id: id.clone(),
                title,
                author: entry.and_then(|entry| entry.author.clone()),
                progress: entry.and_then(|entry| entry.progress_percent),
                last_read: home_page::combine_last_read(
                    local_read,
                    entry.and_then(|entry| entry.last_read_at),
                ),
                cover: entry
                    .and_then(|entry| entry.cover.clone())
                    .filter(|sha| home_page::valid_sha(sha)),
                cover_large: entry
                    .and_then(|entry| entry.cover_large.clone())
                    .filter(|sha| home_page::valid_sha(sha)),
                available: home_page::valid_id(id)
                    && directly_in(&config.document_dir, &book.path)
                    && fs::symlink_metadata(&book.path).is_ok_and(|meta| meta.is_file()),
                owner,
                places,
                web,
                children: entry
                    .map(|entry| entry.children.clone())
                    .unwrap_or_default(),
            }
        })
        .collect();
    let mut pending: Vec<Pending> = library
        .books
        .iter()
        .filter(|(id, entry)| !state.books.contains_key(*id) && shown(Some(*entry)))
        .map(|(_, entry)| Pending {
            title: entry.title.clone(),
            owner: owner_of(Some(entry)),
            children: entry.children.clone(),
        })
        .collect();
    // Books sent from this Kindle that Home's own list does not know yet
    // (nor whose they are: until the next pass they are on every grown-up's
    // shelf). A child has only what they sent themselves.
    if let Some(catalog) = ctx.catalog.as_ref() {
        for (id, title, sender) in catalog.sent(&|id| state.books.contains_key(id)) {
            if !library.books.contains_key(&id) && child.is_none_or(|child| child.id == sender) {
                pending.push(Pending {
                    title,
                    owner: None,
                    children: vec![sender],
                });
            }
        }
        // And those that wait for a network to be sent.
        for book in catalog.kept() {
            if !state.books.contains_key(&book.id)
                && !library.books.contains_key(&book.id)
                && child.is_none_or(|child| child.id == book.u)
            {
                pending.push(Pending {
                    title: book.title,
                    owner: None,
                    children: vec![book.u],
                });
            }
        }
    }
    let on_way = pending.len();
    let net = net_of(ctx, gate, people.as_ref(), &|id| state.books.contains_key(id));
    let links = if child.is_some() {
        Vec::new()
    } else {
        config.home_links.clone()
    };
    let leave = leave_of(ctx, library, people.as_ref(), ask.view);
    let question = resuming
        .zip(ask.question.as_ref())
        .and_then(|(reader, asked)| question_of(ctx, library, &state, &books, reader, asked));
    let undone = resuming
        .filter(|_| ask.view == View::Home)
        .and_then(|reader| undone_of(config, library, &state, &books, reader));

    PageModel {
        frame,
        token: ctx.token.clone(),
        books,
        pending,
        links,
        gate,
        storage_ok,
        sync: last_sync_status(config),
        free_bytes: guard::nearest_existing(&config.document_dir)
            .and_then(|dir| device::free_bytes(&dir)),
        lan_address: (ask.view == View::More && child.is_none())
            .then(device::lan_address)
            .flatten(),
        version: crate::version(),
        paused: guard::locally_paused(config) || GATE_CLOSED_BY_PASS.load(Ordering::SeqCst) == 1,
        view: ask.view,
        page: ask.page,
        notice: ask.notice,
        now: unix_now(),
        local: home_page::local_time,
        catalog: ctx.catalog.is_some(),
        on_way,
        people,
        leave,
        question,
        undone,
        shelf: ask.shelf,
        sort: ask.sort,
        net,
    }
}

// ---- `kindled home ...` ---------------------------------------------------------------

/// The one-line description doctor and `status` share: `(is_warning, text)`.
pub fn describe(config: &Config) -> (bool, String) {
    if !config.home {
        return (false, "off (HOME=0): no socket, no cache".to_string());
    }
    let links = config.home_links.len();
    if !config.lipc {
        return (
            true,
            "on but read-only: LIPC=0, books cannot be opened and 'kindled home open' refuses"
                .to_string(),
        );
    }
    (
        false,
        format!(
            "on: 127.0.0.1:{}, auto-return {}, {links} link(s)",
            config.home_port,
            if config.home_return { "on" } else { "off" }
        ),
    )
}

/// The reader profiles of the cache in one line, for `kindled home status`.
/// The choice made on the Kindle lives in the daemon until a pass stores it,
/// so this says whose Home it was at the last sync.
fn readers_text(library: &home_cache::Library) -> String {
    match people_of(library) {
        Some(people) => {
            let names: Vec<&str> = people
                .readers
                .iter()
                .map(|reader| reader.name.as_str())
                .collect();
            format!(
                "{} ({}); Home was {}'s at the last sync",
                names.len(),
                names.join(", "),
                people
                    .readers
                    .get(people.active)
                    .map_or("nobody", |reader| reader.name.as_str())
            )
        }
        None if library.readers.is_empty() => {
            "none (reader profiles off: the pages are the 0.5.0 pages)".to_string()
        }
        None => "fewer than two (People needs two: the pages are the 0.5.0 pages)".to_string(),
    }
}

/// The catalog's state in one line, for doctor and status.
pub fn catalog_text(config: &Config) -> String {
    if !config.catalog {
        "off (CATALOG=0)".to_string()
    } else if !config.home {
        "inactive: needs HOME=1".to_string()
    } else {
        "on (Catalog in the Folio Home bar; RAM cache only)".to_string()
    }
}

/// Reader positions in one line, for doctor and `kindled home status`:
/// `(is_warning, text)`. On, the cache says how many readers there are
/// (they are in force only with two) and `<base>/positions` how many books
/// have more than one bookmark. On or off, the books whose slot file this
/// build cannot read are counted when there are any (doctor names them):
/// such a slot keeps its book from being opened, synced or removed whatever
/// the switch says. Off, that is the one directory looked at.
pub fn positions_text(config: &Config) -> (bool, String) {
    let unreadable = match positions::unreadable_slots(config).len() {
        0 => String::new(),
        count => format!(
            "; {count} book(s) whose slot file this kindled cannot read (kindled doctor names \
             them)"
        ),
    };
    if !config.positions {
        return (false, format!("off (POSITIONS=0){unreadable}"));
    }
    if !config.home || !config.lipc {
        return (
            true,
            format!(
                "inactive: needs HOME=1 and LIPC=1 (books are swapped only when Folio Home \
                 opens them){unreadable}"
            ),
        );
    }
    let readers = people_of(&home_cache::load(config)).map_or(0, |people| people.readers.len());
    let several = positions::books_with_several(config);
    let books = format!("{several} book(s) with more than one bookmark{unreadable}");
    if positions::in_force(config, readers) {
        (false, format!("in force; {books}"))
    } else {
        (
            false,
            format!("on but not in force: needs two readers (reader profiles); {books}"),
        )
    }
}

/// The website's page in one line, for doctor and `kindled home status`:
/// `(is_warning, text)`.
pub fn resume_text(config: &Config) -> (bool, String) {
    if !config.resume {
        return (false, "off (RESUME=0)".to_string());
    }
    let restores = "a book delivered again gets its page and highlights back";
    if !config.positions || !config.home || !config.lipc {
        return (
            true,
            format!("on, but only {restores}: the website's page needs POSITIONS=1, HOME=1 and LIPC=1"),
        );
    }
    let library = home_cache::load(config);
    let readers = people_of(&library).map_or(0, |people| people.readers.len());
    if !positions::in_force(config, readers) {
        return (
            false,
            format!("on, but only {restores}: the website's page needs two readers (reader profiles)"),
        );
    }
    if !library.resume {
        return (
            true,
            format!(
                "on, but only {restores}: at the last sync the clock was more than {} s off the \
                 server's, or there was no sync yet",
                crate::sync::CLOCK_SKEW_LIMIT_SECS
            ),
        );
    }
    let books = library.books.values().filter(|entry| !entry.resume.is_empty()).count();
    (false, format!("in force; {books} book(s) with a page on the website"))
}

/// What full screen still needs (`HOME=1`, `LIPC=1` or both); `None` when
/// nothing is missing.
pub fn full_screen_needs(config: &Config) -> Option<&'static str> {
    match (config.home, config.lipc) {
        (true, true) => None,
        (false, true) => Some("HOME=1"),
        (true, false) => Some("LIPC=1"),
        (false, false) => Some("HOME=1 and LIPC=1"),
    }
}

/// Full screen in one line for doctor: `(is_warning, text)`. The X server is
/// not spoken to; only whether its socket is there is looked at, and only
/// with the switch on.
pub fn full_screen_text(config: &Config) -> (bool, String) {
    if !config.fullscreen {
        return (
            false,
            "off (FULLSCREEN=0); a browser that an earlier run left without its bars gets them \
             back from one start with FULLSCREEN=1, or when the Kindle is restarted"
                .to_string(),
        );
    }
    if let Some(missing) = full_screen_needs(config) {
        return (true, format!("on: needs {missing}"));
    }
    if screen::socket_present(config) {
        (false, "on: the X socket is there".to_string())
    } else {
        (
            true,
            format!("on: no X socket at {}", config.x_socket.display()),
        )
    }
}

/// The time without a network in one line, for doctor and `kindled home
/// status`: `(is_warning, text)`. Nothing is asked of the Kindle.
pub fn offline_text(config: &Config) -> (bool, String) {
    if !config.offline {
        return (false, "off (OFFLINE=0)".to_string());
    }
    // It needs the same two switches as the full screen.
    if let Some(missing) = full_screen_needs(config) {
        return (true, format!("on: needs {missing}"));
    }
    if screen::socket_present(config) {
        (false, "on".to_string())
    } else {
        (
            true,
            format!(
                "on, but there is no X socket at {}: the airplane mode question over the browser \
                 stays until somebody answers it",
                config.x_socket.display()
            ),
        )
    }
}

/// The links with a page of ours around them, by number and label (never the
/// address), and what they still need. For the log at start and `kindled home
/// status`.
fn sites_text(config: &Config) -> String {
    let sites: Vec<String> = config
        .home_links
        .iter()
        .filter(|link| link.frame.is_some())
        .map(|link| format!("{} ({})", link.number, link.label))
        .collect();
    if sites.is_empty() {
        return "none (FULLSCREEN_LINKS)".to_string();
    }
    let missing = if !config.fullscreen {
        Some("FULLSCREEN=1")
    } else {
        full_screen_needs(config)
    };
    match missing {
        None => sites.join(", "),
        Some(missing) => format!(
            "{}; with the browser's bars, because full screen needs {missing}",
            sites.join(", ")
        ),
    }
}

/// The icons of links in the Library, also of links that have left the config:
/// such an icon is still there to be removed.
fn site_icons_text() -> String {
    let icons: Vec<String> = (1..=MAX_HOME_LINKS)
        .filter_map(
            |number| match launcher::state_at(&launcher::target(Some(number))) {
                launcher::LauncherState::NotInstalled => None,
                launcher::LauncherState::Installed => Some(format!("{number} installed")),
                launcher::LauncherState::Foreign => {
                    Some(format!("{number} present but not kindled's"))
                }
            },
        )
        .collect();
    if icons.is_empty() {
        "none".to_string()
    } else {
        icons.join(", ")
    }
}

fn auto_return_text(config: &Config) -> &'static str {
    if !config.home_return {
        "off (HOME_RETURN=0)"
    } else if !config.lipc {
        "inactive (needs LIPC=1)"
    } else {
        "on"
    }
}

/// `kindled home` / `kindled home status`: read-only, never prints the token.
pub fn status_lines(config: &Config) -> Vec<String> {
    let mut out = Vec::new();
    out.push(format!(
        "home:          {}",
        if config.home {
            "enabled (HOME=1)"
        } else {
            "disabled (HOME=0)"
        }
    ));
    out.push(format!("port:          {}", config.home_port));
    out.push(format!("auto-return:   {}", auto_return_text(config)));
    out.push(format!("catalog:       {}", catalog_text(config)));
    let labels: Vec<&str> = config
        .home_links
        .iter()
        .map(|link| link.label.as_str())
        .collect();
    out.push(format!(
        "links:         {} ({})",
        labels.len(),
        labels.join(", ")
    ));
    for line in &config.home_rejected {
        out.push(format!("rejected:      {line}"));
    }
    out.push(format!(
        "daemon:        {}",
        match lock::daemon_pid(&lock::daemon_paths()) {
            Some(pid) => match read_runtime() {
                Ok(runtime) if runtime.pid == pid => format!("running (pid {pid}), Folio Home is being served"),
                _ => format!(
                    "running (pid {pid}) but not serving Home (started with HOME=0, or the port was busy \u{2014} see kindled.log)"
                ),
            },
            None => "not running".to_string(),
        }
    ));
    out.push(format!(
        "url:           http://kindle:{}/<token>/home",
        config.home_port
    ));
    out.push(format!(
        "launcher:      {}",
        match launcher::state_at(Path::new(LAUNCHER_PATH)) {
            launcher::LauncherState::Installed => format!("{LAUNCHER_PATH} installed"),
            launcher::LauncherState::NotInstalled => "not installed".to_string(),
            launcher::LauncherState::Foreign => "present but not kindled's".to_string(),
        }
    ));
    out.push(format!(
        "readers:       {}",
        readers_text(&home_cache::load(config))
    ));
    out.push(format!("positions:     {}", positions_text(config).1));
    out.push(format!("resume:        {}", resume_text(config).1));
    out.push(format!(
        "full screen:   {}",
        match (config.fullscreen, full_screen_needs(config)) {
            (false, _) => "off".to_string(),
            (true, None) => "on".to_string(),
            (true, Some(missing)) => format!("off (FULLSCREEN=1 needs {missing})"),
        }
    ));
    out.push(format!("offline:       {}", offline_text(config).1));
    out.push(format!("full links:    {}", sites_text(config)));
    out.push(format!("link icons:    {}", site_icons_text()));
    out.push(format!(
        "cache:         {}",
        match home_cache::stats(config) {
            Some((titles, covers, bytes)) => {
                format!(
                    "{titles} titles, {covers} covers ({} KB) in {}",
                    bytes / 1000,
                    home_cache::dir(config).display()
                )
            }
            None => "empty".to_string(),
        }
    ));
    out
}

/// How long `home open` waits for a daemon it started to serve the page. A
/// start is quick (the page is up before the first sync), but the CPU is slow
/// and the userstore may still be busy right after a boot.
const START_WAIT: Duration = Duration::from_secs(20);

/// The same for a daemon that was already there: another tap may have started
/// it a moment ago.
const RUNNING_WAIT: Duration = Duration::from_secs(5);

const START_STEP: Duration = Duration::from_millis(100);

/// Runs `program daemon` on its own (a session of its own, no stdin), its
/// output appended to `log`: what the KUAL menu does. It outlives the command
/// that started it.
fn spawn_daemon(program: &Path, log: &Path) -> std::io::Result<Child> {
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log)?;
    let mut command = Command::new(program);
    command
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    // Safety: setsid is async-signal-safe and touches nothing but this
    // (forked, not yet exec'd) process.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn()
}

/// The page of the running daemon, which is started first when none runs:
/// after a reboot of the Kindle nothing else does it.
fn serving_daemon(
    runtime: &[PathBuf],
    lock_paths: &[PathBuf],
    start: &dyn Fn() -> std::io::Result<Child>,
    waits: (Duration, Duration),
) -> Result<Runtime, String> {
    let (start_wait, running_wait) = waits;
    if let Ok(found) = read_runtime_at(runtime, lock_paths) {
        return Ok(found);
    }
    let mut child = None;
    if lock::daemon_pid(lock_paths).is_none() {
        logln!("home: no daemon is running; starting it");
        child = Some(start().map_err(|error| format!("cannot start the daemon: {error}"))?);
    }
    let wait = if child.is_some() {
        start_wait
    } else {
        running_wait
    };
    let began = Instant::now();
    loop {
        if let Ok(found) = read_runtime_at(runtime, lock_paths) {
            return Ok(found);
        }
        // A daemon that has already ended, with no other one in its place
        // (two quick taps start two, and one of them leaves at once).
        let ended = child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
        if ended && lock::daemon_pid(lock_paths).is_none() {
            return Err("the daemon ended as soon as it was started; kindled.log says why".to_string());
        }
        if began.elapsed() >= wait {
            return Err(
                "the daemon is running but does not serve Folio Home; restart it, and see kindled.log"
                    .to_string(),
            );
        }
        std::thread::sleep(START_STEP);
    }
}

/// How long `home open` tries to tell the daemon that Folio is about to open.
const OPENING_WAIT: Duration = Duration::from_secs(2);

/// `POST /opening`: tells the daemon that the browser is about to be started
/// for `target`, so that it asks once more when that page does not come (a
/// browser that has just started can miss the address). True: the daemon has
/// taken it. Without it the browser is started all the same.
fn tell_opening(runtime: &Runtime, target: Target, limit: Duration) -> bool {
    let origin = format!("http://kindle:{}", runtime.port);
    let Some(path) = runtime
        .url
        .strip_prefix(&origin)
        .and_then(|path| path.strip_suffix("home"))
    else {
        return false;
    };
    let body = match target {
        Target::Home => String::new(),
        Target::Site(number) => format!("l={number}"),
    };
    let began = Instant::now();
    let told = || -> std::io::Result<bool> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, runtime.port));
        let mut stream = TcpStream::connect_timeout(&address, limit)?;
        let left = limit
            .saturating_sub(began.elapsed())
            .max(Duration::from_millis(1));
        stream.set_write_timeout(Some(left))?;
        stream.set_read_timeout(Some(left))?;
        let request = format!(
            "POST {path}opening HTTP/1.1\r\nHost: kindle:{}\r\nOrigin: {origin}\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            runtime.port,
            body.len()
        );
        stream.write_all(request.as_bytes())?;
        let mut status = [0u8; 12];
        stream.read_exact(&mut status)?;
        Ok(status == *b"HTTP/1.1 204")
    };
    told().unwrap_or(false)
}

/// The link `kindled home open <n>` and `install-launcher <n>` are about, or
/// the line that is missing in the config, and why when it is there and was
/// left out.
fn site_of(config: &Config, number: usize) -> Result<&HomeLink, String> {
    let place = config.config_path.display();
    if !(1..=MAX_HOME_LINKS).contains(&number) {
        return Err(format!(
            "there is no link {number}: links have the numbers 1 to {MAX_HOME_LINKS}"
        ));
    }
    let (mut refusal, about) = match config.home_link(number) {
        Some(link) if link.frame.is_some() => return Ok(link),
        Some(_) => (
            format!(
                "link {number} is not one for full screen: {place} needs {number} in the line \
                 FULLSCREEN_LINKS="
            ),
            format!("FULLSCREEN_LINKS: {number} "),
        ),
        None => (
            format!(
                "there is no usable link {number}: {place} needs a line \
                 HOME_LINK_{number}=Label|https://..."
            ),
            format!("HOME_LINK_{number} "),
        ),
    };
    if let Some(reason) = config
        .home_rejected
        .iter()
        .find(|reason| reason.starts_with(&about))
    {
        refusal.push_str(&format!(" ({reason})"));
    }
    Err(refusal)
}

/// `kindled home open [n]`: the browser on Folio Home, or on the page around
/// the site of link n, and the daemon first when none is running. Says what to
/// do for every refusal, and starts nothing on a refusal.
pub fn open_home(config: &Config, link: Option<usize>) -> Result<String, String> {
    if !config.home {
        return Err(format!(
            "Folio Home is off: set HOME=1 in {} and restart the daemon",
            config.config_path.display()
        ));
    }
    if !config.lipc {
        return Err("opening the browser needs LIPC=1 (see the runbook, stage 4)".to_string());
    }
    let site = link.map(|number| site_of(config, number)).transpose()?;
    let target = site.map_or(Target::Home, |link| Target::Site(link.number));
    match lipc_gate(config) {
        Ok(()) => {}
        Err(Gate::NoLipc) => return Err("opening the browser needs LIPC=1".to_string()),
        Err(Gate::Paused) => {
            return Err("Folio is paused (PAUSE file, or the userstore is not available): not opening anything".to_string())
        }
        Err(Gate::Frozen) => {
            return Err(
                "kindled does not trust this firmware yet: see `kindled doctor` and `kindled accept-firmware`".to_string()
            )
        }
    }
    let runtime = serving_daemon(
        &runtime_paths(),
        &lock::daemon_paths(),
        &|| spawn_daemon(&std::env::current_exe()?, &config.base_dir.join("kindled.log")),
        (START_WAIT, RUNNING_WAIT),
    )?;
    if full_screen_wanted(config) {
        tell_opening(&runtime, target, OPENING_WAIT);
    }
    if !lipc::open_browser(config, &page_address(&runtime.url, target)) {
        return Err("the Kindle did not accept the request".to_string());
    }
    // In airplane mode the question over the page is answered from here, which
    // takes some seconds: this process must not end before.
    network::finish_watch();
    Ok(match site {
        None => "Folio Home opened".to_string(),
        Some(link) => format!("{} opened", link.label),
    })
}

/// `kindled home install-launcher [n]`.
pub fn install_launcher(config: &Config, link: Option<usize>) -> Result<Vec<String>, String> {
    let site = link.map(|number| site_of(config, number)).transpose()?;
    guard::userstore_check(config).map_err(|reason| format!("userstore guard: {reason}"))?;
    let installed = launcher::install(
        config,
        &launcher::target(link),
        Path::new(USERSTORE_ROOT),
        site,
    )?;
    let mut said = vec![format!("wrote {}", installed.target.display())];
    said.push(
        match site {
            None => "it needs HOME=1 and LIPC=1, and starts the daemon when none is running",
            Some(_) => {
                "it needs HOME=1 and LIPC=1 (FULLSCREEN=1 for the full screen), and starts the \
                 daemon when none is running"
            }
        }
        .to_string(),
    );
    if site.is_some() {
        said.push(
            "a daemon that is running knows the link only after a restart, when the config has \
             changed since it started"
                .to_string(),
        );
    }
    Ok(said)
}

/// `kindled home remove-launcher [n]`. The config is not asked: an icon can be
/// removed after its link.
pub fn remove_launcher(link: Option<usize>) -> Result<String, String> {
    let target = launcher::target(link);
    Ok(match launcher::remove_at(&target)? {
        launcher::Removed::Absent => "not installed".to_string(),
        launcher::Removed::Removed => format!("removed {}", target.display()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::BookState;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const PORT: u16 = 8765;
    const FIRMWARE: &str = "Kindle 5.18.5.0.1";

    /// The statics are process-wide; every test here holds this for its life.
    fn serialized() -> MutexGuard<'static, ()> {
        signals::WAKE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct Fixture {
        _guard: MutexGuard<'static, ()>,
        root: PathBuf,
        ctx: Ctx,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let guard = serialized();
            let root =
                std::env::temp_dir().join(format!("kindled-home-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let docs = root.join("docs");
            fs::create_dir_all(&docs).unwrap();
            let mut config = Config::defaults("http://h:1", &root, &docs);
            config.home = true;
            config.lipc = true;
            config.home_return = false;
            crate::state::write_firmware_file(&guard_file(&config), FIRMWARE).unwrap();
            signals::enable_wake().unwrap();
            WAKE_READY.store(true, Ordering::SeqCst);
            signals::take_wake();
            GATE_CLOSED_BY_PASS.store(0, Ordering::SeqCst);
            PASS_BEGAN_UNIX.store(0, Ordering::SeqCst);
            GOOD_PASS_UNIX.store(0, Ordering::SeqCst);
            SYNCED_UNIX.store(0, Ordering::SeqCst);
            PASS_RUNNING.store(false, Ordering::SeqCst);
            LAST_PASS_UNIX.store(0, Ordering::SeqCst);
            network::pretend(None);
            network::synced();
            home_cache::forget_chosen_reader();
            lipc::CALLS.with(|calls| calls.borrow_mut().clear());
            lipc::REFUSED.with(|refused| refused.set(None));
            let ctx = Ctx {
                config,
                token: TOKEN.into(),
                port: PORT,
                firmware: Some(Some(FIRMWARE.into())),
                check_userstore: false,
                catalog: None,
                bars: Arc::new(BarKeeper::new()),
                swap: swap_options(&root),
                code: Mutex::default(),
                resume: Folio::default(),
            };
            Fixture {
                _guard: guard,
                root,
                ctx,
            }
        }

        fn config(&mut self) -> &mut Config {
            &mut self.ctx.config
        }

        /// A book file the state tracks.
        fn book(&self, id: &str, name: &str) -> PathBuf {
            let path = self.ctx.config.document_dir.join(name);
            fs::write(&path, b"book").unwrap();
            self.track(id, &path);
            path
        }

        fn track(&self, id: &str, path: &Path) {
            let mut state = State::read_quiet(&self.ctx.config.state_file).unwrap_or_default();
            state.books.insert(
                id.into(),
                BookState {
                    path: path.to_path_buf(),
                    sha256: "aa".into(),
                    ..Default::default()
                },
            );
            state.save(&self.ctx.config.state_file).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.root.with_extension("sdr-lock"));
            let _ = fs::remove_file(self.root.with_extension("pass-lock"));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn guard_file(config: &Config) -> PathBuf {
        guard::firmware_file(config)
    }

    /// The device as a swap of reader positions finds it in a test: the
    /// sidecar lock in the fixture's own directory, and appmgrd saying that
    /// the browser is in front (where a tap on Folio Home comes from).
    fn swap_options(root: &Path) -> SwapOptions {
        SwapOptions {
            lock_paths: vec![root.with_extension("sdr-lock")],
            pass_lock_paths: vec![root.with_extension("pass-lock")],
            foreground: Some(Arc::new(|| Some(lipc::APP_BROWSER.to_string()))),
            ..SwapOptions::real()
        }
    }

    fn request(method: Method, path: &str, extra: &[(&str, &str)], body: &str) -> Request {
        let mut headers = vec![("host".to_string(), format!("kindle:{PORT}"))];
        if method == Method::Post {
            headers.push((
                "content-type".into(),
                "application/x-www-form-urlencoded".into(),
            ));
        }
        headers.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        );
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        Request {
            method,
            path: path.into(),
            query: query.into(),
            headers,
            body: body.as_bytes().to_vec(),
        }
    }

    fn get(path: &str) -> Request {
        request(Method::Get, path, &[], "")
    }

    fn post(path: &str, body: &str) -> Request {
        request(Method::Post, path, &[], body)
    }

    fn spawns() -> usize {
        lipc::SPAWNS.with(|n| n.get())
    }

    fn text(response: &Response) -> String {
        String::from_utf8_lossy(&response.body).into_owned()
    }

    fn location(response: &Response) -> String {
        assert_eq!(response.status, 303, "{}", text(response));
        response.location.clone().unwrap()
    }

    fn not_found_bytes() -> Vec<u8> {
        Response::not_found().to_bytes()
    }

    // ---- routing and rejection ----

    #[test]
    fn every_bad_request_is_the_same_404() {
        let fixture = Fixture::new("uniform");
        let ctx = &fixture.ctx;
        let home = format!("/{TOKEN}/home");
        let wrong_token = format!("/{}/home", "f".repeat(64));
        let short_token = format!("/{}/home", &TOKEN[..63]);
        let long_token = format!("/{TOKEN}0/home");
        let mut bad_host = get(&home);
        bad_host.headers[0].1 = "127.0.0.1:8765".into();
        let mut no_host = get(&home);
        no_host.headers.clear();
        let mut other_port = get(&home);
        other_port.headers[0].1 = "kindle:8766".into();
        let foreign_origin = request(
            Method::Post,
            &format!("/{TOKEN}/sync"),
            &[("origin", "http://evil.example")],
            "p=1",
        );
        let null_origin = request(
            Method::Post,
            &format!("/{TOKEN}/sync"),
            &[("origin", "null")],
            "p=1",
        );
        let foreign_referer = request(
            Method::Post,
            &format!("/{TOKEN}/sync"),
            &[("referer", "http://evil.example/x")],
            "p=1",
        );
        let mut json = post(&format!("/{TOKEN}/sync"), "p=1");
        json.headers[1].1 = "application/json".into();
        let mut no_type = post(&format!("/{TOKEN}/sync"), "p=1");
        no_type.headers.remove(1);

        let requests = vec![
            get(&wrong_token),
            get(&short_token),
            get(&long_token),
            get("/home"),
            get("/"),
            get(&format!("/{TOKEN}")),
            get(&format!("/{TOKEN}/")),
            get(&format!("/{TOKEN}/nope")),
            get(&format!("/{TOKEN}/home/extra")),
            get(&format!("/{TOKEN}//home")),
            bad_host,
            no_host,
            other_port,
            post(&home, ""),                // POST on a GET route
            get(&format!("/{TOKEN}/open")), // GET on a POST route
            get(&format!("/{TOKEN}/sync")),
            foreign_origin,
            null_origin,
            foreign_referer,
            json,
            no_type,
            get(&format!("/{TOKEN}/cover/short.jpg")),
            get(&format!("/{TOKEN}/cover/{}.png", "a".repeat(64))),
            get(&format!("/{TOKEN}/cover/{}.jpg", "a".repeat(64))), // valid shape, not in the library
        ];
        let expected = not_found_bytes();
        let before = (spawns(), signals::wake_pending());
        for request in &requests {
            assert_eq!(
                respond(ctx, request).to_bytes(),
                expected,
                "{} {}",
                request.path,
                request.method == Method::Post
            );
        }
        // Rejections do nothing: no lipc, no wake.
        assert_eq!((spawns(), signals::wake_pending()), before);
    }

    #[test]
    fn the_home_page_renders_from_local_files_and_clamps_page_and_notice() {
        let fixture = Fixture::new("page");
        fixture.book("a1", "Alpha.azw3");
        fixture.book("b2", "Beta.azw3");
        let ctx = &fixture.ctx;
        let page = respond(ctx, &get(&format!("/{TOKEN}/home")));
        assert_eq!(page.status, 200);
        let body = text(&page);
        assert!(body.contains("<body class='home'>"), "{body}");
        assert!(body.contains("<span>2 books</span>"), "{body}");
        assert!(body.contains("Alpha") && body.contains("Beta")); // file-stem titles: no cache yet
        assert!(body.contains(&format!("action='/{TOKEN}/open'")));
        assert!(!body.contains("class='band"));

        // Out-of-range / junk page numbers clamp, never fail.
        for query in [
            "p=0",
            "p=999999",
            "p=-1",
            "p=abc",
            "p=2",
            "p=%zz",
            "p=1&p=2",
            "v=lib&p=9",
            "v=more",
            "v=%zz",
            "v=lib&v=more",
            "v=<script>",
        ] {
            assert_eq!(
                respond(ctx, &get(&format!("/{TOKEN}/home?{query}"))).status,
                200,
                "{query}"
            );
        }
        // An unknown notice code shows nothing; a known one shows its text.
        assert!(
            !text(&respond(ctx, &get(&format!("/{TOKEN}/home?n=<script>"))))
                .contains("class='band")
        );
        assert!(
            !text(&respond(ctx, &get(&format!("/{TOKEN}/home?n=whatever"))))
                .contains("class='band")
        );
        assert!(text(&respond(ctx, &get(&format!("/{TOKEN}/home?n=busy"))))
            .contains("A sync is already running."));
    }

    #[test]
    fn the_view_is_a_closed_set_and_more_and_library_render() {
        let fixture = Fixture::new("views");
        for n in 0..8 {
            fixture.book(&format!("b{n}"), &format!("Book {n}.azw3"));
        }
        let ctx = &fixture.ctx;
        let home = text(&respond(ctx, &get(&format!("/{TOKEN}/home"))));
        assert!(home.contains("<body class='home'>") && home.contains("Next on the shelf"));
        let lib = text(&respond(ctx, &get(&format!("/{TOKEN}/home?v=lib"))));
        assert!(
            lib.contains("<body class='lib'>") && lib.contains("<b>Library</b>"),
            "{lib}"
        );
        let more = text(&respond(ctx, &get(&format!("/{TOKEN}/home?v=more"))));
        assert!(
            more.contains("<body class='more'>") && more.contains("<h1>Folio</h1>"),
            "{more}"
        );
        // Anything else is Home, and nothing of it is reflected.
        for junk in ["x", "LIB", "%3Cscript%3E", "", "lib%00"] {
            let page = text(&respond(ctx, &get(&format!("/{TOKEN}/home?v={junk}"))));
            assert_eq!(page, home, "{junk}");
        }
        // The first value wins, like every other parameter.
        let first = text(&respond(ctx, &get(&format!("/{TOKEN}/home?v=more&v=lib"))));
        assert!(first.contains("<body class='more'>"));
    }

    #[test]
    fn a_post_returns_to_the_view_and_page_it_came_from() {
        let fixture = Fixture::new("return");
        fixture.book("ok1", "Wharf -- Serafina Saltmarshes.mobi");
        let ctx = &fixture.ctx;
        for (body, expected) in [
            // A successful open always lands on the clean Home URL.
            ("id=ok1&v=lib&p=3", ""),
            ("id=ok1&v=more&p=1", ""),
            ("id=ok1&v=home&p=1", ""),
            ("id=ok1", ""),
            ("id=ok1&v=nope&p=zz", ""),
            ("id=ok1&v=lib&p=100000", ""),
            ("id=ok1&v=<script>&p=<b>", ""),
            ("id=nope&v=lib&p=2", "?v=lib&p=2&n=unknown"),
        ] {
            let response = respond(ctx, &post(&format!("/{TOKEN}/open"), body));
            assert_eq!(
                location(&response),
                format!("/{TOKEN}/home{expected}"),
                "{body}"
            );
        }
        signals::take_wake();
    }

    #[test]
    fn the_page_reads_titles_progress_and_pending_from_the_cache_and_marks_missing_files() {
        let fixture = Fixture::new("cache");
        let kept = fixture.book("a1", "alpha-file.azw3");
        let gone = fixture.book("b2", "beta-file.azw3");
        fs::remove_file(&gone).unwrap();
        let _ = kept;
        let cache = home_cache::dir(&fixture.ctx.config);
        fs::create_dir_all(&cache).unwrap();
        fs::write(
            cache.join("library.json"),
            serde_json::json!({"version": 1, "books": {
                "a1": {"title": "Alpha From Cache", "author": "Ann Author", "filename": "alpha-file.azw3", "progress_percent": 42.4, "last_read_at": 1_766_188_800i64, "cover": null},
                "b2": {"title": "Beta From Cache", "filename": "beta-file.azw3"},
                "p9": {"title": "Not Yet Here", "filename": "x.azw3"}
            }})
            .to_string(),
        )
        .unwrap();
        let body = text(&respond(&fixture.ctx, &get(&format!("/{TOKEN}/home"))));
        assert!(
            body.contains("Alpha From Cache")
                && body.contains("Ann Author")
                && body.contains("42%"),
            "{body}"
        );
        assert!(body.contains("Beta From Cache") && body.contains("file is not on this Kindle"));
        // Two books and a free row slot: the title on the way is a dim row.
        assert!(body.contains("<span class='rt'>Not Yet Here</span>"));
        assert!(!body.contains("beta-file")); // the cache's title wins over the file stem
        assert!(body.contains("<span>2 books \u{b7} 1 file missing \u{b7} 1 on the way</span>"));
    }

    #[test]
    fn a_missing_or_unreadable_state_is_told_apart() {
        let fixture = Fixture::new("state");
        let ctx = &fixture.ctx;
        // Nothing delivered yet: an empty library, not an error.
        let body = text(&respond(ctx, &get(&format!("/{TOKEN}/home"))));
        assert!(body.contains("<h1>No books yet</h1>"), "{body}");
        // A corrupt state with no backup: storage is not available.
        fs::write(&ctx.config.state_file, b"{ nope").unwrap();
        let body = text(&respond(ctx, &get(&format!("/{TOKEN}/home"))));
        assert!(body.contains("Storage is busy."), "{body}");
        // The backup rescues it.
        fixture.track("a1", &ctx.config.document_dir.join("A.azw3"));
        let good = fs::read(&ctx.config.state_file).unwrap();
        fs::write(ctx.config.state_file.with_extension("json.bak"), &good).unwrap();
        fs::write(&ctx.config.state_file, b"{ nope").unwrap();
        assert!(text(&respond(ctx, &get(&format!("/{TOKEN}/home")))).contains("A"));
    }

    // ---- covers ----

    #[test]
    fn a_cover_is_served_only_from_the_library() {
        let fixture = Fixture::new("cover");
        let ctx = &fixture.ctx;
        let sha = "a".repeat(64);
        let covers = home_cache::dir(&ctx.config).join("covers");
        fs::create_dir_all(&covers).unwrap();
        fs::write(
            covers.join(format!("{sha}.jpg")),
            [0xff, 0xd8, 0xff, 0xe0, 1, 2],
        )
        .unwrap();
        let url = format!("/{TOKEN}/cover/{sha}.jpg");
        // On disk but not referenced: 404.
        assert_eq!(respond(ctx, &get(&url)).to_bytes(), not_found_bytes());

        fs::write(
            home_cache::dir(&ctx.config).join("library.json"),
            serde_json::json!({"version": 1, "books": {"a": {"title": "A", "cover": sha}}})
                .to_string(),
        )
        .unwrap();
        let served = respond(ctx, &get(&url));
        assert_eq!((served.status, served.content_type), (200, "image/jpeg"));
        assert_eq!(served.body, [0xff, 0xd8, 0xff, 0xe0, 1, 2]);

        // A symlink at the name, an over-cap file, a name not in the library.
        let (linked, big) = ("b".repeat(64), "c".repeat(64));
        fs::write(fixture.root.join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(
            fixture.root.join("secret"),
            covers.join(format!("{linked}.jpg")),
        )
        .unwrap();
        fs::write(covers.join(format!("{big}.jpg")), vec![0u8; 262_145]).unwrap();
        fs::write(
            home_cache::dir(&ctx.config).join("library.json"),
            serde_json::json!({"version": 1, "books": {
                "a": {"title": "A", "cover": sha}, "b": {"title": "B", "cover": linked}, "c": {"title": "C", "cover": big}}})
            .to_string(),
        )
        .unwrap();
        for name in [&linked, &big, &"d".repeat(64)] {
            assert_eq!(
                respond(ctx, &get(&format!("/{TOKEN}/cover/{name}.jpg"))).to_bytes(),
                not_found_bytes()
            );
        }
    }

    #[test]
    fn the_browser_keeps_a_cover_whose_address_names_its_bytes_and_nothing_else() {
        const STAYS: &str = "\r\nCache-Control: private, max-age=604800, immutable\r\n";
        const GOES: &str = "\r\nCache-Control: no-store\r\n";
        let mut fixture = Fixture::new("cover-kept");
        with_catalog(&mut fixture);
        let head = |fixture: &Fixture, path: &str| {
            let bytes = respond(&fixture.ctx, &get(&format!("/{TOKEN}{path}"))).to_bytes();
            let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 2;
            String::from_utf8(bytes[..end].to_vec()).unwrap()
        };
        let bytes = [0xff, 0xd8, 0xff, 0xe0, 1, 2];
        let (good, damaged) = (hex(&Sha256::digest(bytes)), "a".repeat(64));
        let dir = home_cache::dir(&fixture.ctx.config);
        fs::create_dir_all(dir.join("covers")).unwrap();
        for sha in [&good, &damaged] {
            fs::write(dir.join("covers").join(format!("{sha}.jpg")), bytes).unwrap();
        }
        fs::write(
            dir.join("library.json"),
            serde_json::json!({"version": 1, "books": {
                "a": {"title": "A", "cover": good}, "b": {"title": "B", "cover": damaged}}})
            .to_string(),
        )
        .unwrap();
        let kept = head(&fixture, &format!("/cover/{good}.jpg"));
        assert!(kept.contains(STAYS) && !kept.contains("no-store"), "{kept}");
        // Nothing else about it is new.
        let plain = Response::jpeg(bytes.to_vec()).to_bytes();
        let plain = String::from_utf8_lossy(&plain).into_owned();
        assert!(plain.starts_with(&kept.replace(STAYS, GOES)), "{kept}");

        for path in [
            format!("/cover/{damaged}.jpg"),
            format!("/cover/{}.jpg", "d".repeat(64)),
            "/home".into(),
            "/cat".into(),
        ] {
            let head = head(&fixture, &path);
            assert!(head.contains(GOES) && !head.contains("max-age"), "{path}: {head}");
        }
    }

    // ---- /open ----

    fn open(fixture: &Fixture, id: &str) -> Response {
        respond(
            &fixture.ctx,
            &post(&format!("/{TOKEN}/open"), &format!("id={id}&p=2")),
        )
    }

    fn assert_opened_nothing(before: usize) {
        assert_eq!(spawns(), before, "lipc must not be spawned");
    }

    #[test]
    fn open_refuses_what_is_not_in_the_state_and_spawns_nothing() {
        let fixture = Fixture::new("open-refuse");
        let outside = fixture.root.join("outside.azw3");
        fs::write(&outside, b"x").unwrap();
        fixture.book("ok1", "Real.azw3");
        fixture.track("outside", &outside); // a state entry whose path leaves DOCUMENT_DIR
        let sub = fixture.ctx.config.document_dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fixture.track("nested", &sub.join("Deep.azw3"));
        fs::write(sub.join("Deep.azw3"), b"x").unwrap();
        // A tracked path that is a symlink to a real file in the documents folder.
        let target = fixture.book("target", "Target.azw3");
        let link = fixture.ctx.config.document_dir.join("Link.azw3");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        fixture.track("linked", &link);
        // A tracked path that no longer exists.
        fixture.track("gone", &fixture.ctx.config.document_dir.join("Gone.azw3"));

        let before = spawns();
        for (id, notice) in [
            ("nope", "unknown"),
            ("..", "unknown"),
            ("a%2Fb", "unknown"),
            ("outside", "unknown"),
            ("nested", "unknown"),
            ("linked", "missing"),
            ("gone", "missing"),
            ("", "unknown"),
        ] {
            let target = location(&open(&fixture, id));
            assert_eq!(
                target,
                format!("/{TOKEN}/home?v=home&p=2&n={notice}"),
                "{id}"
            );
        }
        // A missing id field, a broken body, a path-like id.
        for body in ["", "p=1", "id=%zz", "id=/etc/passwd&p=1", "id=../x"] {
            let response = respond(&fixture.ctx, &post(&format!("/{TOKEN}/open"), body));
            assert!(location(&response).ends_with("&n=unknown"), "{body}");
        }
        assert_opened_nothing(before);
    }

    #[test]
    fn open_spawns_once_for_a_real_book_and_says_so() {
        let fixture = Fixture::new("open-ok");
        fixture.book("ok1", "Wharf -- Serafina Saltmarshes.mobi");
        let before = spawns();
        let response = open(&fixture, "ok1");
        assert_eq!(
            location(&response),
            format!("/{TOKEN}/home"),
            "a successful open redirects to the clean Home URL"
        );
        assert_eq!(spawns(), before + 1);
        // Every response, redirects included, carries the headers.
        assert!(String::from_utf8_lossy(&response.to_bytes())
            .contains("Content-Security-Policy: default-src 'none'"));
        // The page behind the reader has no band, and the old code is inert.
        for url in [format!("/{TOKEN}/home"), format!("/{TOKEN}/home?n=opening")] {
            let body = text(&respond(&fixture.ctx, &get(&url)));
            assert!(!body.contains("Opening the book"), "{url}");
            assert!(!body.contains("class='band"), "{url}");
        }
    }

    #[test]
    fn open_is_closed_by_lipc_off_pause_the_pass_gate_and_the_firmware() {
        let mut fixture = Fixture::new("open-gates");
        fixture.book("ok1", "Book.azw3");
        let before = spawns();

        fixture.config().lipc = false;
        assert!(location(&open(&fixture, "ok1")).ends_with("&n=nolipc"));
        fixture.config().lipc = true;

        let pause = guard::pause_file(&fixture.ctx.config);
        fs::write(&pause, b"").unwrap();
        assert!(location(&open(&fixture, "ok1")).ends_with("&n=paused"));
        fs::remove_file(&pause).unwrap();

        GATE_CLOSED_BY_PASS.store(1, Ordering::SeqCst);
        assert!(location(&open(&fixture, "ok1")).ends_with("&n=paused"));
        GATE_CLOSED_BY_PASS.store(2, Ordering::SeqCst);
        assert!(location(&open(&fixture, "ok1")).ends_with("&n=frozen"));
        GATE_CLOSED_BY_PASS.store(0, Ordering::SeqCst);

        fixture.ctx.firmware = Some(Some("Kindle 5.19.0".into()));
        assert!(location(&open(&fixture, "ok1")).ends_with("&n=frozen"));
        fixture.ctx.firmware = Some(None); // unreadable against a recorded one
        assert!(location(&open(&fixture, "ok1")).ends_with("&n=frozen"));
        fixture.ctx.firmware = Some(Some(FIRMWARE.into()));
        assert_opened_nothing(before);

        // And the gate is reflected on the page: read-only, no book forms.
        GATE_CLOSED_BY_PASS.store(1, Ordering::SeqCst);
        let body = text(&respond(&fixture.ctx, &get(&format!("/{TOKEN}/home"))));
        assert!(body.contains("Folio is paused."), "{body}");
        assert!(!body.contains("/open'"));
        GATE_CLOSED_BY_PASS.store(0, Ordering::SeqCst);
        assert_eq!(location(&open(&fixture, "ok1")), format!("/{TOKEN}/home"));
    }

    #[test]
    fn a_successful_open_arms_the_watcher_only_when_return_and_lipc_are_on() {
        let mut fixture = Fixture::new("open-arm");
        fixture.book("ok1", "Book.azw3");
        assert_eq!(location(&open(&fixture, "ok1")), format!("/{TOKEN}/home"));
        assert!(!home_watch::is_armed(), "HOME_RETURN=0 must not arm");
        fixture.config().home_return = true;
        assert_eq!(location(&open(&fixture, "ok1")), format!("/{TOKEN}/home"));
        // The watcher thread cannot start lipc-wait-event in a test and
        // releases its slot; either way nothing stays armed.
        for _ in 0..200 {
            if !home_watch::is_armed() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!home_watch::is_armed());
    }

    // ---- /sync ----

    #[test]
    fn sync_wakes_the_loop_unless_a_pass_runs_or_the_device_is_paused() {
        let fixture = Fixture::new("sync");
        let ctx = &fixture.ctx;
        let url = format!("/{TOKEN}/sync");
        assert!(!signals::wake_pending());

        assert_eq!(
            location(&respond(ctx, &post(&url, "p=3"))),
            format!("/{TOKEN}/home?v=home&p=3&n=sync")
        );
        assert!(signals::wake_pending());
        assert!(signals::take_wake());

        PASS_RUNNING.store(true, Ordering::SeqCst);
        assert!(location(&respond(ctx, &post(&url, "p=1"))).ends_with("&n=busy"));
        assert!(!signals::wake_pending());
        PASS_RUNNING.store(false, Ordering::SeqCst);

        let pause = guard::pause_file(&ctx.config);
        fs::write(&pause, b"").unwrap();
        assert!(location(&respond(ctx, &post(&url, "p=1"))).ends_with("&n=paused"));
        assert!(!signals::wake_pending());
        fs::remove_file(&pause).unwrap();

        // No wake pipe: the answer says so instead of pretending.
        WAKE_READY.store(false, Ordering::SeqCst);
        assert!(location(&respond(ctx, &post(&url, "p=1"))).ends_with("&n=failed"));
        WAKE_READY.store(true, Ordering::SeqCst);
        // A junk page number becomes page 1, and nothing of the body is reflected.
        let response = respond(ctx, &post(&url, "p=<script>"));
        assert_eq!(
            location(&response),
            format!("/{TOKEN}/home?v=home&p=1&n=sync")
        );
        signals::take_wake();
    }

    #[test]
    fn a_post_with_this_origin_or_none_is_accepted() {
        let fixture = Fixture::new("origin");
        let url = format!("/{TOKEN}/sync");
        for extra in [
            vec![],
            vec![("origin", "http://kindle:8765")],
            vec![("referer", "http://kindle:8765/t/home?p=1")],
            vec![
                ("origin", "http://kindle:8765"),
                ("referer", "http://kindle:8765/t/home"),
            ],
        ] {
            let response = respond(&fixture.ctx, &request(Method::Post, &url, &extra, "p=1"));
            assert_eq!(response.status, 303, "{extra:?}");
            signals::take_wake();
        }
    }

    /// A real listener served by the real `serve` loop (the injected firmware
    /// stands in for the device's). Returns the port.
    fn serve_for_test(fixture: &Fixture) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctx = Ctx {
            config: fixture.ctx.config.clone(),
            token: TOKEN.into(),
            port,
            firmware: Some(Some(FIRMWARE.into())),
            check_userstore: false,
            catalog: None,
            bars: Arc::new(BarKeeper::new()),
            swap: swap_options(&fixture.root),
            code: Mutex::default(),
            resume: Folio::default(),
        };
        std::thread::spawn(move || serve(listener, &ctx));
        port
    }

    fn fetch_raw(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        String::from_utf8_lossy(&answer).into_owned()
    }

    #[test]
    fn rejections_are_logged_once_per_reason_and_window_with_the_held_back_count() {
        let start = Instant::now();
        let mut log = RejectLog::default();
        assert_eq!(
            log.note("token", start).as_deref(),
            Some("home: request rejected (token)")
        );
        for second in 1..=5 {
            assert_eq!(log.note("token", start + Duration::from_secs(second)), None);
        }
        // Another reason has its own window.
        assert!(log.note("host", start + Duration::from_secs(6)).is_some());
        // After the window, one line carrying what was held back.
        let line = log
            .note("token", start + REJECT_LOG_EVERY + Duration::from_secs(1))
            .unwrap();
        assert!(
            line.starts_with("home: request rejected (token); 5 more"),
            "{line}"
        );
        assert_eq!(
            log.note("token", start + REJECT_LOG_EVERY + Duration::from_secs(2)),
            None
        );
    }

    #[test]
    fn favicon_style_requests_write_one_log_line_and_the_token_never_reaches_the_log() {
        let mut fixture = Fixture::new("logs-socket");
        fixture.config().home_return = true; // the watcher logs too (no lipc-wait-event in tests)
        fixture.book("ok1", "Book.azw3");
        let port = serve_for_test(&fixture);
        *REJECT_LOG.lock().unwrap() = None;
        *crate::log::CAPTURE.lock().unwrap() = Some(Vec::new());

        let host = format!("Host: kindle:{port}\r\n");
        // Start-of-life traffic over the real socket: a page view, the
        // browser's favicon three times, a hostile page guessing a token, a
        // POST /open with the right origin, a cover that does not exist.
        let page = fetch_raw(port, &format!("GET /{TOKEN}/home HTTP/1.1\r\n{host}\r\n"));
        assert!(page.starts_with("HTTP/1.1 200 OK"), "{page}");
        for _ in 0..3 {
            let answer = fetch_raw(port, &format!("GET /favicon.ico HTTP/1.1\r\n{host}\r\n"));
            assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
        }
        let guess = format!("/{}/home", "f".repeat(64));
        fetch_raw(port, &format!("GET {guess} HTTP/1.1\r\n{host}\r\n"));
        let body = "id=ok1&p=1";
        let opened = fetch_raw(
            port,
            &format!(
                "POST /{TOKEN}/open HTTP/1.1\r\n{host}Origin: http://kindle:{port}\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(opened.starts_with("HTTP/1.1 303"), "{opened}");
        assert!(
            opened.contains(&format!("Location: /{TOKEN}/home\r\n")),
            "{opened}"
        );
        // A POST from another origin is refused and does not open anything.
        let before = spawns();
        let foreign = fetch_raw(
            port,
            &format!(
                "POST /{TOKEN}/open HTTP/1.1\r\n{host}Origin: http://evil.example\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(foreign.starts_with("HTTP/1.1 404"), "{foreign}");
        assert_eq!(spawns(), before);
        // Give the watcher thread (armed by the open) time to log and leave.
        for _ in 0..200 {
            if !home_watch::is_armed() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let lines = crate::log::CAPTURE.lock().unwrap().take().unwrap();
        let joined = lines.join("\n");
        assert!(
            !joined.contains(TOKEN),
            "the token reached the log:\n{joined}"
        );
        assert!(!joined.contains(&"f".repeat(64)), "{joined}");
        assert!(!joined.contains("favicon"), "{joined}");
        let count = |needle: &str| lines.iter().filter(|line| line.contains(needle)).count();
        assert_eq!(count("request rejected (token)"), 1, "{joined}");
        assert_eq!(count("request rejected (origin)"), 1, "{joined}");
        assert!(count("auto-return unavailable") >= 1, "{joined}");
    }

    #[test]
    fn simultaneous_connections_are_all_served_one_after_the_other() {
        let fixture = Fixture::new("concurrent");
        fixture.book("ok1", "Book.azw3");
        let port = serve_for_test(&fixture);
        let workers: Vec<_> = (0..12)
            .map(|_| {
                std::thread::spawn(move || {
                    fetch_raw(
                        port,
                        &format!("GET /{TOKEN}/home HTTP/1.1\r\nHost: kindle:{port}\r\n\r\n"),
                    )
                })
            })
            .collect();
        for worker in workers {
            let answer = worker.join().unwrap();
            assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        }
    }

    #[test]
    fn the_accept_backoff_doubles_from_100_ms_and_stops_at_30_s() {
        let mut wait = Duration::ZERO;
        let mut steps = Vec::new();
        for _ in 0..12 {
            wait = next_accept_backoff(wait);
            steps.push(wait.as_millis());
        }
        assert_eq!(&steps[..4], &[100, 200, 400, 800]);
        assert_eq!(steps.last(), Some(&30_000));
        assert!(steps.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn the_reasons_are_fixed_words_and_no_log_call_formats_the_token_or_the_url() {
        for reason in [
            "host", "token", "route", "origin", "type", "limits", "parse",
        ] {
            assert!(!reason.contains(TOKEN) && reason.len() < 8);
        }
        // The real behaviour is covered by the capturing test above; this
        // guards the multi-line calls and the other Home files the single-line
        // scan used to skip.
        for (name, source) in [
            ("home.rs", include_str!("home.rs")),
            ("home_bars.rs", include_str!("home_bars.rs")),
            ("home_watch.rs", include_str!("home_watch.rs")),
            ("lipc.rs", include_str!("lipc.rs")),
        ] {
            let shipped = source.split("#[cfg(test)]\nmod tests").next().unwrap();
            let mut rest = shipped;
            while let Some(at) = rest.find("logln!(") {
                let call = rest.get(at..).unwrap_or_default();
                let end = call.find(");").unwrap_or(call.len());
                let text = call.get(..end).unwrap_or_default();
                assert!(
                    !text.contains("token") && !text.contains("url") && !text.contains("home_url"),
                    "{name}: {text}"
                );
                rest = call.get(7..).unwrap_or_default();
            }
        }
    }

    // ---- the pass hooks ----

    fn report() -> SyncReport {
        SyncReport::default()
    }

    #[test]
    fn pass_finished_records_the_outcome_and_the_gate() {
        let fixture = Fixture::new("pass");
        let status = |fixture: &Fixture| last_sync_status(&fixture.ctx.config);
        pass_started();
        assert!(status(&fixture).running);
        pass_finished(&Ok(report()));
        let after = status(&fixture);
        assert_eq!((after.outcome, after.running), (PassOutcome::Ok, false));
        assert!(after.when.is_some());

        let mut with_errors = report();
        with_errors.errors = vec!["a".into(), "b".into()];
        pass_finished(&Ok(with_errors));
        assert_eq!(
            (status(&fixture).outcome, status(&fixture).errors),
            (PassOutcome::Errors, 2)
        );

        let mut paused = report();
        paused.paused = true;
        pass_finished(&Ok(paused));
        assert_eq!(status(&fixture).outcome, PassOutcome::Paused);
        assert_eq!(GATE_CLOSED_BY_PASS.load(Ordering::SeqCst), 1);

        // A busy pass (another kindled held the lock) leaves everything as it was.
        let mut busy = report();
        busy.skipped_locked = true;
        pass_finished(&Ok(busy));
        assert_eq!(status(&fixture).outcome, PassOutcome::Paused);
        assert_eq!(GATE_CLOSED_BY_PASS.load(Ordering::SeqCst), 1);

        let mut frozen = report();
        frozen.frozen = true;
        frozen.errors = vec!["firmware".into()];
        pass_finished(&Ok(frozen));
        assert_eq!(
            (
                status(&fixture).outcome,
                GATE_CLOSED_BY_PASS.load(Ordering::SeqCst)
            ),
            (PassOutcome::Frozen, 2)
        );

        // A failed pass (no network) does not touch the gate.
        pass_finished(&Err(ApiError::Http("down".into())));
        assert_eq!(
            (
                status(&fixture).outcome,
                GATE_CLOSED_BY_PASS.load(Ordering::SeqCst)
            ),
            (PassOutcome::Failed, 2)
        );
        // A clean pass that reached the server reopens it.
        pass_finished(&Ok(report()));
        assert_eq!(GATE_CLOSED_BY_PASS.load(Ordering::SeqCst), 0);

        let mut guarded = report();
        guarded.skipped_guard = true;
        pass_finished(&Ok(guarded));
        assert_eq!(status(&fixture).outcome, PassOutcome::Guard);
        assert_eq!(GATE_CLOSED_BY_PASS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_footer_falls_back_to_last_sync_txt_before_any_pass() {
        let fixture = Fixture::new("lastsync");
        let config = &fixture.ctx.config;
        assert_eq!(last_sync_status(config).outcome, PassOutcome::Never);
        fs::write(
            lastsync::path(config),
            "time: 2026-12-20 14:32:05\nkindled: 0.4.0\nresult: finished with errors\ncounters: downloaded=0 errors=3 skipped=0\n",
        )
        .unwrap();
        let status = last_sync_status(config);
        assert_eq!((status.outcome, status.errors), (PassOutcome::Errors, 3));
        let when = status.when.unwrap();
        let local = home_page::local_time(when).unwrap();
        assert_eq!(
            (local.year, local.month, local.day, local.hour, local.minute),
            (2026, 12, 20, 14, 32)
        );
        fs::write(lastsync::path(config), "time: garbage\nresult: ok\n").unwrap();
        let status = last_sync_status(config);
        assert_eq!((status.outcome, status.when), (PassOutcome::Ok, None));
    }

    // ---- the runtime file ----

    fn url() -> String {
        format!("http://kindle:8765/{TOKEN}/home")
    }

    #[test]
    fn the_token_is_64_hex_from_the_random_source_and_differs_each_time() {
        let a = random_token().unwrap();
        let b = random_token().unwrap();
        assert!(home_page::valid_sha(&a) && home_page::valid_sha(&b));
        assert_ne!(a, b);
        assert_eq!(hex(&[0x00, 0xff, 0x0a, 0xb1]), "00ff0ab1");
    }

    #[test]
    fn the_runtime_file_is_private_two_lines_and_replaces_a_leftover() {
        let _guard = serialized();
        let dir = std::env::temp_dir().join(format!("kindled-home-runtime-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kindled-home.url");
        fs::write(&path, b"stale").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();

        let written =
            write_runtime(&[dir.join("missing").join("x"), path.clone()], &url()).unwrap();
        assert_eq!(written, path);
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("url={}\npid={}\n", url(), std::process::id())
        );

        // A symlink planted at the name is replaced, never written through.
        let victim = dir.join("victim");
        fs::write(&victim, b"keep").unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        write_runtime(std::slice::from_ref(&path), &url()).unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());

        // No usable candidate: an error, nothing left behind.
        assert!(write_runtime(&[dir.join("no").join("such").join("file")], &url()).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_runtime_validates_strictly_and_needs_the_daemon_lock() {
        let _guard = serialized();
        let dir = std::env::temp_dir().join(format!("kindled-home-read-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kindled-home.url");
        let locks = vec![dir.join("kindled-daemon.lock")];
        let candidates = vec![path.clone()];
        let write = |body: &str, mode: u32| {
            let _ = fs::remove_file(&path);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let good = format!("url={}\npid={}\n", url(), std::process::id());

        // No daemon holds the lock: a leftover file yields nothing.
        write(&good, 0o600);
        assert_eq!(
            read_runtime_at(&candidates, &locks).unwrap_err(),
            "no daemon is running"
        );

        let daemon = lock::acquire_daemon(&locks);
        assert!(matches!(daemon, lock::DaemonLock::Held(_)));
        let runtime = read_runtime_at(&candidates, &locks).unwrap();
        assert_eq!(
            (runtime.url.as_str(), runtime.pid, runtime.port),
            (url().as_str(), std::process::id(), 8765)
        );

        let other_pid = format!("url={}\npid={}\n", url(), std::process::id() + 1);
        for (body, mode, why) in [
            (good.clone(), 0o644, "wrong mode"),
            (good.clone(), 0o660, "group writable"),
            (other_pid, 0o600, "pid is not the lock holder"),
            (
                format!(
                    "url=http://127.0.0.1:8765/{TOKEN}/home\npid={}\n",
                    std::process::id()
                ),
                0o600,
                "127.0.0.1",
            ),
            (
                format!(
                    "url=http://kindle:8765/{}/home\npid={}\n",
                    &TOKEN[..63],
                    std::process::id()
                ),
                0o600,
                "short token",
            ),
            (
                format!(
                    "url=http://kindle:8765/{}/home\npid={}\n",
                    TOKEN.to_uppercase(),
                    std::process::id()
                ),
                0o600,
                "upper case",
            ),
            (
                format!(
                    "url=http://kindle:87/{TOKEN}/home\npid={}\n",
                    std::process::id()
                ),
                0o600,
                "port",
            ),
            (
                format!(
                    "url=http://kindle:8765/{TOKEN}/home?x=1\npid={}\n",
                    std::process::id()
                ),
                0o600,
                "query",
            ),
            (format!("url={}\npid=1\n", url()), 0o600, "pid 1"),
            (format!("url={}\npid=abc\n", url()), 0o600, "pid text"),
            (format!("url={}\n", url()), 0o600, "no pid"),
            (format!("{good}extra=1\n"), 0o600, "extra line"),
            (String::new(), 0o600, "empty"),
        ] {
            write(&body, mode);
            assert!(read_runtime_at(&candidates, &locks).is_err(), "{why}");
        }
        // A symlink is never followed.
        write(&good, 0o600);
        let real = dir.join("real");
        fs::rename(&path, &real).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(read_runtime_at(&candidates, &locks).is_err());

        // The second candidate is used when the first does not exist.
        let second = dir.join("second.url");
        write(&good, 0o600);
        let ok = read_runtime_at(&[dir.join("absent"), path.clone()], &locks);
        assert!(ok.is_ok() || fs::symlink_metadata(&path).is_ok());
        let _ = second;
        drop(daemon);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn start_writes_serves_and_shutdown_removes_the_runtime_file() {
        let fixture = Fixture::new("start");
        let path = fixture.root.join("kindled-home.url");
        let mut config = fixture.ctx.config.clone();
        config.home_port = 0; // any free port
        let home = start_with(&config, std::slice::from_ref(&path)).expect("starts on a free port");
        let port = home.port();
        assert!(port > 0);
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains(&format!("url=http://kindle:{port}/{}/home\n", home.token)));
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        // Left alone as long as it is private; written again when the
        // interface has opened it to its group, and when it is gone.
        let inode = fs::metadata(&path).unwrap().ino();
        home.keep_runtime();
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(read_runtime_file(&path).is_err());
        home.keep_runtime();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
        fs::remove_file(&path).unwrap();
        home.keep_runtime();
        assert_eq!(fs::read_to_string(&path).unwrap(), written);

        // A real request over a real socket, with the real Host.
        let fetch = |request: String| -> String {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut answer = Vec::new();
            let _ = stream.read_to_end(&mut answer);
            String::from_utf8_lossy(&answer).into_owned()
        };
        let good = fetch(format!(
            "GET /{}/home HTTP/1.1\r\nHost: kindle:{port}\r\n\r\n",
            home.token
        ));
        assert!(good.starts_with("HTTP/1.1 200 OK\r\n"), "{good}");
        assert!(good.contains("Content-Security-Policy: default-src 'none'"));
        assert!(good.contains("<title>Folio</title>"));
        let bad = fetch(format!(
            "GET /{}/home HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n",
            home.token
        ));
        assert!(bad.starts_with("HTTP/1.1 404 Not Found\r\n"), "{bad}");
        let garbage = fetch("NOT HTTP AT ALL\r\n\r\n".into());
        assert!(
            garbage.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{garbage}"
        );
        // A request over the limits gets the uniform 404 too.
        let huge = fetch(format!(
            "GET /{} HTTP/1.1\r\nHost: kindle:{port}\r\n\r\n",
            "a".repeat(3000)
        ));
        assert!(
            huge.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{}",
            &huge[..huge.len().min(80)]
        );

        // The same port cannot be bound twice: the daemon-continues property.
        let mut busy = config.clone();
        busy.home_port = port;
        let other = fixture.root.join("second.url");
        assert!(start_with(&busy, std::slice::from_ref(&other)).is_none());
        assert!(!other.exists(), "a failed start leaves no runtime file");

        home.shutdown();
        assert!(!path.exists());
    }

    #[test]
    fn start_does_nothing_with_home_off_and_nothing_when_no_runtime_file_can_be_written() {
        let fixture = Fixture::new("start-off");
        let path = fixture.root.join("kindled-home.url");
        let mut config = fixture.ctx.config.clone();
        config.home = false;
        assert!(start_with(&config, std::slice::from_ref(&path)).is_none());
        assert!(!path.exists());

        config.home = true;
        config.home_port = 0;
        let nowhere = fixture
            .root
            .join("no")
            .join("such")
            .join("dir")
            .join("x.url");
        assert!(start_with(&config, &[nowhere]).is_none());
    }

    #[test]
    fn a_client_that_sends_nothing_is_dropped_and_the_next_one_is_served() {
        let fixture = Fixture::new("idle");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut ctx = Ctx {
            config: fixture.ctx.config.clone(),
            token: TOKEN.into(),
            port,
            firmware: Some(Some(FIRMWARE.into())),
            check_userstore: false,
            catalog: None,
            bars: Arc::new(BarKeeper::new()),
            swap: swap_options(&fixture.root),
            code: Mutex::default(),
            resume: Folio::default(),
        };
        ctx.config.home = true;
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                handle(
                    &ctx,
                    stream,
                    Duration::from_millis(150),
                    Duration::from_millis(400),
                );
            }
        });
        // Connects, sends nothing, keeps the socket open.
        let mut idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let started = std::time::Instant::now();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .write_all(
                format!("GET /{TOKEN}/home HTTP/1.1\r\nHost: kindle:{port}\r\n\r\n").as_bytes(),
            )
            .unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 200 OK"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // It was closed without a word: a browser would take any for the answer
        // to what it asks next on this connection.
        let mut said = Vec::new();
        let _ = idle.read_to_end(&mut said);
        assert!(said.is_empty(), "{}", String::from_utf8_lossy(&said));

        // A slow drip is cut off by the total budget.
        let mut slow = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        slow.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        for byte in b"GET /x HT" {
            let _ = slow.write_all(&[*byte]);
            std::thread::sleep(Duration::from_millis(80));
        }
        let mut answer = Vec::new();
        let _ = slow.read_to_end(&mut answer);
        assert!(!String::from_utf8_lossy(&answer).contains("200 OK"));
    }

    // ---- the CLI helpers ----

    #[test]
    fn describe_and_status_say_what_is_on_and_never_print_the_token() {
        let mut fixture = Fixture::new("describe");
        fixture.config().home = false;
        assert_eq!(
            describe(&fixture.ctx.config),
            (false, "off (HOME=0): no socket, no cache".into())
        );
        fixture.config().home = true;
        fixture.config().lipc = false;
        let (warn, text) = describe(&fixture.ctx.config);
        assert!(warn && text.contains("read-only: LIPC=0"), "{text}");
        fixture.config().lipc = true;
        fixture.config().home_port = 9000;
        fixture.config().home_links = vec![HomeLink::plain(1, "KB", "https://kb.example/")];
        assert_eq!(
            describe(&fixture.ctx.config),
            (
                false,
                "on: 127.0.0.1:9000, auto-return off, 1 link(s)".into()
            )
        );
        fixture.config().home_return = true;
        assert!(describe(&fixture.ctx.config).1.contains("auto-return on"));

        fixture.config().home_rejected = vec!["HOME_LINK_2 ignored: not an https:// URL".into()];
        let lines = status_lines(&fixture.ctx.config);
        let all = lines.join("\n");
        assert!(all.contains("home:          enabled (HOME=1)"));
        assert!(all.contains("port:          9000"));
        assert!(all.contains("auto-return:   on"));
        assert!(all.contains("links:         1 (KB)"));
        assert!(all.contains("rejected:      HOME_LINK_2 ignored: not an https:// URL"));
        assert!(all.contains("url:           http://kindle:9000/<token>/home"));
        assert!(all.contains("cache:         empty"));
        assert!(all.contains("launcher:"));
        assert!(!all.contains(TOKEN));
    }

    /// A daemon as `home open` sees it: it holds the lock with its pid and
    /// has written the runtime file.
    fn fake_daemon(runtime: &Path, lock_path: &Path) -> fs::File {
        let lock::DaemonLock::Held(held) = lock::acquire_daemon(&[lock_path.to_path_buf()]) else {
            panic!("the daemon lock is taken");
        };
        write_runtime(&[runtime.to_path_buf()], &home_url(PORT, TOKEN)).unwrap();
        held
    }

    /// A child that has already ended, for a start that is only pretended.
    fn ended_child() -> Child {
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        child
    }

    #[test]
    fn home_open_starts_the_daemon_when_none_is_running() {
        let fixture = Fixture::new("open-starts");
        let (runtime, lock_path) = (fixture.root.join("home.url"), fixture.root.join("daemon.lock"));
        let held = std::cell::RefCell::new(None);
        let starts = std::cell::Cell::new(0);
        let start = || {
            starts.set(starts.get() + 1);
            *held.borrow_mut() = Some(fake_daemon(&runtime, &lock_path));
            Ok(ended_child())
        };
        let open = || {
            serving_daemon(
                std::slice::from_ref(&runtime),
                std::slice::from_ref(&lock_path),
                &start,
                (Duration::from_secs(5), Duration::from_millis(50)),
            )
        };
        assert_eq!(open().unwrap().url, home_url(PORT, TOKEN));
        assert_eq!(starts.get(), 1);
        // It runs now: the next tap starts nothing.
        assert_eq!(open().unwrap().url, home_url(PORT, TOKEN));
        assert_eq!(starts.get(), 1);
    }

    #[test]
    fn home_open_says_so_when_the_daemon_does_not_come_up() {
        let fixture = Fixture::new("open-fails");
        let (runtime, lock_path) = (fixture.root.join("home.url"), fixture.root.join("daemon.lock"));
        let open = |start: &dyn Fn() -> std::io::Result<Child>| {
            serving_daemon(
                std::slice::from_ref(&runtime),
                std::slice::from_ref(&lock_path),
                start,
                (Duration::from_secs(5), Duration::from_millis(50)),
            )
            .unwrap_err()
        };
        let missing = || spawn_daemon(&fixture.root.join("no-such-binary"), &fixture.root.join("log"));
        assert!(open(&missing).starts_with("cannot start the daemon: "));
        assert!(open(&|| Ok(ended_child())).starts_with("the daemon ended as soon as it was started"));
        // One that runs without Folio Home (HOME=0 when it was started) is
        // not started a second time.
        let _held = lock::acquire_daemon(std::slice::from_ref(&lock_path));
        let error = open(&|| panic!("a daemon is running already"));
        assert!(error.starts_with("the daemon is running but does not serve Folio Home"), "{error}");
    }

    #[test]
    fn the_daemon_it_starts_is_on_its_own_and_appends_to_the_log() {
        let fixture = Fixture::new("open-spawn");
        let (program, log) = (fixture.root.join("kindled"), fixture.root.join("kindled.log"));
        fs::write(&log, "earlier\n").unwrap();
        // Field 6 of /proc/<pid>/stat is the session.
        fs::write(
            &program,
            "#!/bin/sh\necho \"args=$* pid=$$ session=$(cut -d' ' -f6 /proc/$$/stat)\"\necho problem >&2\n",
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = spawn_daemon(&program, &log).unwrap();
        assert!(child.wait().unwrap().success());
        let pid = child.id();
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            format!("earlier\nargs=daemon pid={pid} session={pid}\nproblem\n")
        );
    }

    #[test]
    fn home_open_explains_every_refusal_in_order() {
        let mut fixture = Fixture::new("cli-open");
        fixture.config().home = false;
        let error = open_home(&fixture.ctx.config, None).unwrap_err();
        assert!(
            error.starts_with("Folio Home is off: set HOME=1 in "),
            "{error}"
        );
        fixture.config().home = true;
        fixture.config().lipc = false;
        assert_eq!(
            open_home(&fixture.ctx.config, None).unwrap_err(),
            "opening the browser needs LIPC=1 (see the runbook, stage 4)"
        );
        fixture.config().lipc = true;
        let before = spawns();
        // The gate reads the device's real firmware here; on this host it is
        // either unreadable or different from the recorded one: refused, quietly.
        fs::write(guard::pause_file(&fixture.ctx.config), b"").unwrap();
        assert!(open_home(&fixture.ctx.config, None)
            .unwrap_err()
            .contains("paused"));
        fs::remove_file(guard::pause_file(&fixture.ctx.config)).unwrap();
        let error = open_home(&fixture.ctx.config, None).unwrap_err();
        assert!(
            error.contains("firmware") || error.contains("paused"),
            "{error}"
        );
        assert_eq!(spawns(), before, "nothing was spawned on a refusal");
    }
    // ---- full screen ----

    use screen::fake::FakeX;

    const STOCK_TITLE: &str = "L:A_N:application_PC:TS_ID:com.lab126.browser_WT:true";

    /// Full screen switched on, with this X server behind it and somebody
    /// who listens to the Kindle's app events. (What the events do is tested
    /// in home_bars.rs.)
    fn full_fixture(tag: &str, x: &FakeX) -> Fixture {
        let mut fixture = Fixture::new(tag);
        fixture.config().fullscreen = true;
        fixture.config().x_socket = x.socket();
        fixture.ctx.bars = Arc::new(BarKeeper::listening());
        fixture
    }

    /// The window a page was drawn for, by what only that window's page has.
    fn drawn_for(page: &str) -> Frame {
        let header = page.contains("<div class='fh'>");
        let veil = page.contains("<a class='ov' ");
        match (header, veil) {
            (false, false) => Frame::Stock,
            (true, false) => Frame::Full,
            (true, true) => Frame::Bar,
            (false, true) => panic!("a veil without the header: {page}"),
        }
    }

    fn lipc_calls() -> Vec<String> {
        lipc::CALLS.with(|calls| calls.borrow().clone())
    }

    fn refuse(property: Option<&'static str>) {
        lipc::REFUSED.with(|refused| refused.set(property));
    }

    #[test]
    fn with_full_screen_off_its_routes_are_the_uniform_404_and_the_x_server_is_never_asked() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-off", &x);
        fixture.book("ok1", "Book.azw3");
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Notes", "https://notes.example/"),
            site(2, "Maps", "https://maps.example/s/secret"),
        ];
        fixture.config().home_return = true;
        // The switch off, and the switch on without what it needs.
        for (fullscreen, lipc) in [(false, true), (true, false)] {
            fixture.config().fullscreen = fullscreen;
            fixture.config().lipc = lipc;
            for request in [
                post(&format!("/{TOKEN}/close"), ""),
                post(&format!("/{TOKEN}/opening"), ""),
                post(&format!("/{TOKEN}/bar"), "v=home&p=1"),
                post(&format!("/{TOKEN}/bar"), "l=2"),
                get(&format!("/{TOKEN}/out?l=1")),
                get(&format!("/{TOKEN}/site/1")),
            ] {
                assert_eq!(respond(&fixture.ctx, &request).to_bytes(), not_found_bytes());
            }
            // The icon of a site opens the site all the same.
            let opened = respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/2")));
            assert_eq!(location(&opened), "https://maps.example/s/secret");
            prepare_screen(&fixture.ctx.config);
            let plain = page(&fixture, "/home");
            assert_eq!(drawn_for(&plain), Frame::Stock);
            assert_eq!(page(&fixture, "/home?bar=1"), plain);
            assert_eq!(page(&fixture, "/home?n=noclose"), plain);
            location(&open(&fixture, "ok1"));
            page(&fixture, "/home");
        }
        assert!(!lipc_calls().iter().any(|call| call.contains("saveContextToView")));
        assert_eq!(x.connections(), 0);
    }

    #[test]
    fn a_page_fills_the_screen_and_the_handle_lays_the_kindles_bar_over_it() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-page", &x);
        assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Full);
        assert_eq!(x.shown(), Some(screen::Bars::None));
        assert_eq!(drawn_for(&page(&fixture, "/home?v=more&bar=1")), Frame::Bar);
        assert_eq!(x.shown(), Some(screen::Bars::Status));
        assert_eq!(drawn_for(&page(&fixture, "/home?v=more")), Frame::Full);
        assert_eq!(x.shown(), Some(screen::Bars::None));
        // A new browser process has its bars: the next page takes them away.
        x.set_title(STOCK_TITLE);
        assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Full);
        assert_eq!(x.shown(), Some(screen::Bars::None));
        // Images change nothing.
        x.set_title(STOCK_TITLE);
        respond(&fixture.ctx, &get(&format!("/{TOKEN}/cover/{}.jpg", "a".repeat(64))));
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
    }

    #[test]
    fn without_a_browser_window_the_page_is_todays_page_after_a_short_wait() {
        let x = FakeX::without_browser();
        let mut fixture = full_fixture("full-nowindow", &x);
        let started = Instant::now();
        let waited_for = page(&fixture, "/home");
        assert_eq!(drawn_for(&waited_for), Frame::Stock);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(600), "{waited:?}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");
        fixture.config().fullscreen = false;
        assert_eq!(page(&fixture, "/home"), waited_for);
    }

    #[test]
    fn a_browser_whose_window_appears_while_the_first_page_waits_is_filled_at_once() {
        let x = FakeX::without_browser();
        let fixture = full_fixture("full-coldstart", &x);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                x.set_title(STOCK_TITLE);
            });
            assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Full);
        });
        assert_eq!(x.shown(), Some(screen::Bars::None));
    }

    #[test]
    fn a_title_this_kindled_does_not_know_is_left_alone_and_the_pages_stay_todays() {
        let x = FakeX::with_browser();
        x.set_title("L:B_N:application_ID:com.lab126.browser");
        let fixture = full_fixture("full-title", &x);
        assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Stock);
        assert!(x.history().is_empty(), "{:?}", x.history());
    }

    #[test]
    fn an_x_server_that_does_not_answer_costs_one_page_and_one_log_line() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-silent", &x);
        x.break_down();
        *crate::log::CAPTURE.lock().unwrap() = Some(Vec::new());
        let started = Instant::now();
        assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Stock);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        let asked = x.connections();
        for _ in 0..3 {
            assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Stock);
        }
        assert_eq!(x.connections(), asked, "the pages that follow do not ask again");
        let lines = crate::log::CAPTURE.lock().unwrap().take().unwrap();
        let said = lines
            .iter()
            .filter(|line| line.contains("the browser's bars could not be changed"))
            .count();
        assert_eq!(said, 1, "{lines:?}");
    }

    #[test]
    fn a_device_that_stands_still_gets_the_browsers_bars_back() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-pause", &x);
        let pause = guard::pause_file(&fixture.ctx.config);
        let full = |fixture: &Fixture| {
            assert_eq!(drawn_for(&page(fixture, "/home")), Frame::Full);
            assert_eq!(x.shown(), Some(screen::Bars::None));
        };
        let stock = |fixture: &Fixture, path: &str| {
            assert_eq!(drawn_for(&page(fixture, path)), Frame::Stock, "{path}");
            assert_eq!(x.shown(), Some(screen::Bars::Stock), "{path}");
        };

        full(&fixture);
        fs::write(&pause, b"").unwrap();
        stock(&fixture, "/home");
        stock(&fixture, "/home?bar=1");
        fs::remove_file(&pause).unwrap();
        full(&fixture);
        GATE_CLOSED_BY_PASS.store(1, Ordering::SeqCst);
        stock(&fixture, "/home");
        GATE_CLOSED_BY_PASS.store(0, Ordering::SeqCst);
        full(&fixture);
        fixture.ctx.firmware = Some(Some("Kindle 5.19.0".into()));
        stock(&fixture, "/home");
        fixture.ctx.firmware = Some(Some(FIRMWARE.into()));

        // The full page still on the screen has a Close: with the pause on
        // nothing is asked of the Kindle, and the browser can be closed.
        full(&fixture);
        fs::write(&pause, b"").unwrap();
        let before = spawns();
        let answer = respond(&fixture.ctx, &post(&format!("/{TOKEN}/close"), ""));
        assert_eq!(location(&answer), format!("/{TOKEN}/home?n=noclose"));
        assert_eq!(spawns(), before);
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
    }

    #[test]
    fn close_leaves_for_the_kindles_home_and_the_next_page_is_full_again() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-close", &x);
        page(&fixture, "/home");
        let answer = respond(&fixture.ctx, &post(&format!("/{TOKEN}/close"), ""));
        assert_eq!((answer.status, answer.body.len()), (204, 0));
        assert_eq!(
            lipc_calls(),
            vec![
                "-s com.lab126.appmgrd startView \
                 KPP_HOME:0:app://com.lab126.KPPMainApp?view=KPP_HOME"
            ]
        );
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Full);
        assert_eq!(x.shown(), Some(screen::Bars::None));
    }

    #[test]
    fn a_close_the_kindle_refuses_says_so_on_a_page_with_the_browsers_bars() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-noclose", &x);
        page(&fixture, "/home");
        refuse(Some("startView"));
        let answer = respond(&fixture.ctx, &post(&format!("/{TOKEN}/close"), ""));
        assert_eq!(location(&answer), format!("/{TOKEN}/home?n=noclose"));
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        for path in ["/home?n=noclose", "/home?n=noclose&bar=1"] {
            let body = page(&fixture, path);
            assert!(body.contains("Could not leave Folio."), "{body}");
            assert_eq!(drawn_for(&body), Frame::Stock);
            assert_eq!(x.shown(), Some(screen::Bars::Stock));
        }
        // Its OK is the plain page: full again.
        assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Full);
    }

    #[test]
    fn the_full_screen_routes_keep_the_origin_type_and_method_discipline() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-discipline", &x);
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Notes", "https://notes.example/"),
            site(2, "Maps", "https://maps.example/"),
        ];
        let (close, bar) = (format!("/{TOKEN}/close"), format!("/{TOKEN}/bar"));
        let before = spawns();
        for request in [
            replacing(post(&close, ""), "origin", "http://evil.example.test"),
            replacing(post(&close, ""), "content-type", "text/plain"),
            replacing(
                post(&format!("/{TOKEN}/opening"), ""),
                "origin",
                "http://evil.example.test",
            ),
            get(&format!("/{TOKEN}/opening")),
            replacing(post(&bar, "v=home"), "origin", "http://evil.example.test"),
            replacing(post(&bar, "v=home"), "content-type", "text/plain"),
            replacing(post(&bar, "l=2"), "origin", "https://maps.example"),
            post(&format!("/{TOKEN}/site/2"), ""),
            get(&format!("/{TOKEN}/site/2/x")),
            get(&format!("/{TOKEN}/site")),
            get(&format!("/{}/site/2", "f".repeat(64))),
            get("/site/2"),
            get(&close),
            get(&bar),
            post(&format!("/{TOKEN}/out"), "l=1"),
            get(&format!("/{}/out?l=1", "f".repeat(64))),
        ] {
            assert_eq!(respond(&fixture.ctx, &request).to_bytes(), not_found_bytes());
        }
        assert_eq!(spawns(), before);
    }

    #[test]
    fn a_page_that_is_not_found_has_the_browsers_bars_to_leave_it_with() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-notfound", &x);
        let not_found = |request: &Request| {
            assert_eq!(respond(&fixture.ctx, request).to_bytes(), not_found_bytes());
        };
        page(&fixture, "/home");
        // A picture that is missing, and somebody without the token.
        not_found(&get(&format!("/{TOKEN}/cover/{}.jpg", "a".repeat(64))));
        not_found(&get(&format!("/{TOKEN}/ccover/{CAT_BOOK}.jpg")));
        not_found(&get(&format!("/{}/home", "f".repeat(64))));
        assert_eq!(x.shown(), Some(screen::Bars::None));
        // The readers were taken away on the server while Who's reading was
        // on the screen; and an address that leads nowhere.
        for request in [
            post(&format!("/{TOKEN}/who"), "id=2"),
            get(&format!("/{TOKEN}/nowhere")),
        ] {
            page(&fixture, "/home");
            assert_eq!(x.shown(), Some(screen::Bars::None));
            not_found(&request);
            assert_eq!(x.shown(), Some(screen::Bars::Stock));
        }
    }

    #[test]
    fn the_handle_brings_the_same_page_back_and_copies_nothing_else() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-bar", &x);
        with_catalog(&mut fixture);
        for (body, expected) in [
            ("v=home&p=1", "home?v=home&p=1&bar=1".to_string()),
            ("v=lib&p=2&t=all&s=title", "home?v=lib&p=2&t=all&s=title&bar=1".into()),
            ("v=lib&p=1&t=2&s=author", "home?v=lib&p=1&t=2&s=author&bar=1".into()),
            ("v=more&p=1&n=busy&x=1", "home?v=more&p=1&bar=1".into()),
            ("", "home?v=home&p=1&bar=1".into()),
            ("v=%3Cb%3E&p=zz&t=%3Ci%3E&s=%0d%0a", "home?v=home&p=1&bar=1".into()),
            ("k=front&p=1", "cat?bar=1".into()),
            ("k=new&p=3", "cat?k=new&p=3&bar=1".into()),
            (
                "k=search&p=2&q=old+maps+%26+%22seas%22",
                format!(
                    "cat?k=search&p=2&q={}&bar=1",
                    capi::encode_query("old maps & \"seas\"")
                ),
            ),
            // A book page knows the list it was opened from, and the question
            // before a removal stays asked.
            (
                "k=book%3A1d0761c5ac75212a2f5e&p=1&w=2&r=1&c=rm&n=sent",
                format!("cat?k=book:{CAT_BOOK}&c=rm&bar=1"),
            ),
            (
                "k=book%3A1d0761c5ac75212a2f5e&p=1&b=lib%3Aall.title&bp=2",
                format!("cat?k=book:{CAT_BOOK}&b=lib:all.title&bp=2&bar=1"),
            ),
            (
                "k=book%3A1d0761c5ac75212a2f5e&p=1&q=old+maps&b=search&bp=2",
                format!("cat?k=book:{CAT_BOOK}&q=old%20maps&b=search&bp=2&bar=1"),
            ),
            (
                "k=book%3A1d0761c5ac75212a2f5e&p=1&b=%3Cb%3E&bp=%0d%0a&c=x",
                format!("cat?k=book:{CAT_BOOK}&bar=1"),
            ),
            ("k=%3Cscript%3E&p=%0d%0a", "cat?bar=1".into()),
        ] {
            let answer = respond(&fixture.ctx, &post(&format!("/{TOKEN}/bar"), body));
            assert_eq!(location(&answer), format!("/{TOKEN}/{expected}"), "{body}");
        }
        // And that page is the one with the Kindle's bar over it.
        for path in ["/home?v=more&p=1&bar=1", "/cat?bar=1"] {
            assert_eq!(drawn_for(&page(&fixture, path)), Frame::Bar, "{path}");
            assert_eq!(x.shown(), Some(screen::Bars::Status), "{path}");
        }
    }

    #[test]
    fn a_full_catalog_page_asks_once_for_the_taller_screen_and_a_stock_one_for_todays() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-catalog", &x);
        let calls = with_catalog(&mut fixture);
        let gets = || calls.gets.lock().unwrap().clone();
        assert_eq!(drawn_for(&page(&fixture, "/cat")), Frame::Full);
        assert_eq!(drawn_for(&page(&fixture, "/cat?bar=1")), Frame::Bar);
        assert_eq!(gets(), vec!["/api/v1/catalog/screen?k=front&p=1&rows=9".to_string()]);
        GATE_CLOSED_BY_PASS.store(1, Ordering::SeqCst);
        assert_eq!(drawn_for(&page(&fixture, "/cat")), Frame::Stock);
        GATE_CLOSED_BY_PASS.store(0, Ordering::SeqCst);
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        assert_eq!(gets().len(), 2);
        assert_eq!(gets()[1], "/api/v1/catalog/screen?k=front&p=1");
    }

    /// A link that `FULLSCREEN_LINKS` names.
    fn site(number: usize, label: &str, url: &str) -> HomeLink {
        let host = url
            .trim_start_matches("https://")
            .split('/')
            .next()
            .unwrap();
        HomeLink {
            frame: Some(format!("https://{host}")),
            ..HomeLink::plain(number, label, url)
        }
    }

    #[test]
    fn the_page_around_a_site_has_the_whole_screen_and_says_only_the_sites_origin() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("site-full", &x);
        fixture.config().home_links = vec![site(2, "Notes", "https://notes.example/s/secret")];
        let answer = respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/2")));
        assert_eq!(answer.status, 200);
        assert_eq!(x.shown(), Some(screen::Bars::None));
        assert!(text(&answer).contains("src='https://notes.example/s/secret'"));
        let bytes = String::from_utf8_lossy(&answer.to_bytes()).into_owned();
        let (head, _) = bytes.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("frame-src https://notes.example"), "{head}");
        assert!(!head.contains("secret"), "{head}");
        // Back to Folio Home, which allows no frame.
        let home = respond(&fixture.ctx, &get(&format!("/{TOKEN}/home")));
        assert!(!String::from_utf8_lossy(&home.to_bytes()).contains("frame-src"));
        assert_eq!(drawn_for(&text(&home)), Frame::Full);
    }

    #[test]
    fn a_site_that_may_not_have_the_screen_opens_in_the_plain_browser() {
        let secret = "https://notes.example/s/secret";
        // The device stands still.
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("site-plain", &x);
        fixture.config().home_links = vec![site(2, "Notes", secret)];
        let open_site =
            |fixture: &Fixture| location(&respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/2"))));
        page(&fixture, "/home");
        assert_eq!(x.shown(), Some(screen::Bars::None));
        let pause = guard::pause_file(&fixture.ctx.config);
        fs::write(&pause, b"").unwrap();
        assert_eq!(open_site(&fixture), secret);
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        fs::remove_file(&pause).unwrap();
        // Nobody listens to the Kindle's app events.
        page(&fixture, "/home");
        fixture.ctx.bars = Arc::new(BarKeeper::new());
        assert_eq!(open_site(&fixture), secret);
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        // The X server does not answer.
        fixture.ctx.bars = Arc::new(BarKeeper::listening());
        x.break_down();
        assert_eq!(open_site(&fixture), secret);
    }

    #[test]
    fn only_a_link_that_full_screen_links_names_has_a_page_around_it() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("site-only", &x);
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Maps", "https://maps.example/"),
            site(2, "Notes", "https://notes.example/"),
        ];
        for number in ["1", "0", "3", "9", "02", "2x", "", "22", "https:"] {
            page(&fixture, "/home");
            let answer = respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/{number}")));
            assert_eq!(answer.to_bytes(), not_found_bytes(), "{number}");
            assert_eq!(x.shown(), Some(screen::Bars::Stock), "{number}");
        }
    }

    #[test]
    fn a_link_that_was_skipped_does_not_shift_the_numbers_of_the_others() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("site-shift", &x);
        // HOME_LINK_1 was no usable link.
        fixture.config().home_links = vec![
            site(2, "Notes", "https://notes.example/"),
            HomeLink::plain(3, "Maps", "https://maps.example/"),
        ];
        let at = |path: &str| respond(&fixture.ctx, &get(&format!("/{TOKEN}{path}")));
        assert!(text(&at("/site/2")).contains("src='https://notes.example/'"));
        assert_eq!(location(&at("/out?l=3")), "https://maps.example/");
        assert_eq!(location(&at("/out?l=2")), "https://notes.example/");
        assert_eq!(at("/out?l=1").to_bytes(), not_found_bytes());
        // What More draws leads to the same places.
        let more = page(&fixture, "/home?v=more");
        assert!(more.contains(&format!("href='/{TOKEN}/site/2'")), "{more}");
        assert!(more.contains(&format!("href='/{TOKEN}/out?l=3'")), "{more}");
    }

    #[test]
    fn the_mark_on_a_site_switches_the_bars_and_leaves_the_page_where_it_is() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("site-mark", &x);
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Maps", "https://maps.example/"),
            site(2, "Notes", "https://notes.example/"),
        ];
        let touch = |fixture: &Fixture, body: &str| {
            let answer = respond(&fixture.ctx, &post(&format!("/{TOKEN}/bar"), body));
            assert_eq!((answer.status, answer.body.len()), (204, 0), "{body}");
            x.shown().unwrap()
        };
        respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/2")));
        assert_eq!(x.shown(), Some(screen::Bars::None));
        assert_eq!(touch(&fixture, "l=2"), screen::Bars::Stock);
        assert_eq!(touch(&fixture, "l=2"), screen::Bars::None);
        // A paused device: back, and not away again until the pause is over.
        let pause = guard::pause_file(&fixture.ctx.config);
        fs::write(&pause, b"").unwrap();
        assert_eq!(touch(&fixture, "l=2"), screen::Bars::Stock);
        assert_eq!(touch(&fixture, "l=2"), screen::Bars::Stock);
        fs::remove_file(&pause).unwrap();
        assert_eq!(touch(&fixture, "l=2"), screen::Bars::None);
        // A number that has no such page only ever gives them back.
        for body in ["l=1", "l=9", "l=", "l=2x"] {
            respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/2")));
            assert_eq!(touch(&fixture, body), screen::Bars::Stock, "{body}");
            assert_eq!(touch(&fixture, body), screen::Bars::Stock, "{body}");
        }
    }

    #[test]
    fn a_link_without_its_line_in_the_config_is_refused_with_the_line_that_is_missing() {
        let mut fixture = Fixture::new("site-refuse");
        fixture.config().fullscreen = true;
        fixture.config().home_links =
            vec![HomeLink::plain(1, "Maps", "https://maps.example/s/secret")];
        fixture.config().home_rejected = vec!["HOME_LINK_3 ignored: not an https:// URL".into()];
        let before = spawns();
        for (number, missing) in [
            (1, "1 in the line FULLSCREEN_LINKS="),
            (2, "HOME_LINK_2=Label|https://"),
            (3, "(HOME_LINK_3 ignored: not an https:// URL)"),
            (0, "links have the numbers 1 to 6"),
            (7, "links have the numbers 1 to 6"),
        ] {
            let open = open_home(&fixture.ctx.config, Some(number)).unwrap_err();
            assert!(open.contains(missing), "{open}");
            assert!(!open.contains("secret"), "{open}");
            assert_eq!(
                install_launcher(&fixture.ctx.config, Some(number)).unwrap_err(),
                open
            );
        }
        assert_eq!(spawns(), before);
    }

    #[test]
    fn the_address_of_a_page_is_made_from_the_one_in_the_runtime_file() {
        let home = home_url(PORT, TOKEN);
        assert_eq!(page_address(&home, Target::Home), home);
        assert_eq!(
            page_address(&home, Target::Site(2)),
            format!("http://kindle:{PORT}/{TOKEN}/site/2")
        );
    }

    #[test]
    fn the_status_lists_the_links_in_full_screen_without_their_addresses() {
        let mut fixture = Fixture::new("site-status");
        let line = |fixture: &Fixture| {
            let lines = status_lines(&fixture.ctx.config);
            assert!(!lines.join("\n").contains("secret"));
            assert!(lines.iter().any(|line| line.starts_with("link icons:")));
            lines
                .into_iter()
                .find(|line| line.starts_with("full links:"))
                .unwrap()
        };
        assert_eq!(line(&fixture), "full links:    none (FULLSCREEN_LINKS)");
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Maps", "https://maps.example/s/secret"),
            site(2, "Notes", "https://notes.example/s/secret"),
        ];
        assert_eq!(
            line(&fixture),
            "full links:    2 (Notes); with the browser's bars, because full screen needs FULLSCREEN=1"
        );
        fixture.config().fullscreen = true;
        assert_eq!(line(&fixture), "full links:    2 (Notes)");
    }

    #[test]
    fn the_way_out_opens_only_the_configured_links_in_the_order_more_draws_them() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-out", &x);
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Notes", "https://notes.example/a?b=1&c=2"),
            HomeLink::plain(2, "Maps", "https://maps.example/"),
        ];
        let more = page(&fixture, "/home?v=more");
        for (number, label) in [(1, "Notes"), (2, "Maps")] {
            assert!(
                more.contains(&format!(
                    "<a class='lk' href='/{TOKEN}/out?l={number}' rel='noreferrer noopener'>{label}<"
                )),
                "{more}"
            );
        }
        assert_eq!(x.shown(), Some(screen::Bars::None));

        let out = |query: &str| respond(&fixture.ctx, &get(&format!("/{TOKEN}/out{query}")));
        for query in [
            "", "?l=", "?l=0", "?l=3", "?l=9", "?l=-1", "?l=01", "?l=1x", "?l=99999999999999999999",
            "?l=https%3A%2F%2Fevil.example%2F", "?url=https%3A%2F%2Fevil.example%2F",
        ] {
            assert_eq!(out(query).to_bytes(), not_found_bytes(), "{query}");
        }

        page(&fixture, "/home?v=more");
        assert_eq!(x.shown(), Some(screen::Bars::None));
        assert_eq!(location(&out("?l=1&url=https%3A%2F%2Fevil.example%2F")), "https://notes.example/a?b=1&c=2");
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        // Back on Folio: full again.
        assert_eq!(drawn_for(&page(&fixture, "/home?v=more")), Frame::Full);
        assert_eq!(location(&out("?l=2")), "https://maps.example/");
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
    }

    #[test]
    fn opening_a_book_leaves_the_way_back_to_folio_behind_before_the_reader_starts() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-return", &x);
        fixture.config().home_return = true;
        let book = fixture.book("ok1", "Book.azw3");
        let encoded = home_page::percent_encode_path(book.as_os_str().as_bytes());
        let expected = vec![
            format!(
                "-s com.lab126.appmgrd saveContextToView \
                 FOLIO:0:app://com.lab126.browser?url=http://kindle:{PORT}/{TOKEN}/home"
            ),
            format!("com.lab126.appmgrd start app://com.lab126.booklet.reader{encoded}"),
        ];
        assert_eq!(location(&open(&fixture, "ok1")), format!("/{TOKEN}/home"));
        assert_eq!(lipc_calls(), expected);
        // A Kindle that does not take it still opens the book.
        refuse(Some("saveContextToView"));
        lipc::CALLS.with(|calls| calls.borrow_mut().clear());
        assert_eq!(location(&open(&fixture, "ok1")), format!("/{TOKEN}/home"));
        assert_eq!(lipc_calls(), expected);
        // Without auto-return the Kindle keeps its own way back.
        refuse(None);
        lipc::CALLS.with(|calls| calls.borrow_mut().clear());
        fixture.config().home_return = false;
        location(&open(&fixture, "ok1"));
        assert_eq!(lipc_calls(), expected[1..]);
    }

    #[test]
    fn a_book_opens_over_a_page_that_stays_full_with_and_without_auto_return() {
        for home_return in [false, true] {
            let x = FakeX::with_browser();
            let mut fixture = full_fixture("full-behind", &x);
            fixture.config().home_return = home_return;
            fixture.book("ok1", "Book.azw3");
            assert_eq!(drawn_for(&page(&fixture, "/home")), Frame::Full);
            let answer = location(&open(&fixture, "ok1"));
            let behind = answer.strip_prefix(&format!("/{TOKEN}")).unwrap().to_string();
            assert_eq!(drawn_for(&page(&fixture, &behind)), Frame::Full);
            assert_eq!(x.history(), vec![screen::Bars::None], "nothing flickers");
        }
    }

    #[test]
    fn a_book_the_kindle_does_not_open_leaves_the_page_full_and_no_way_back_behind() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-refused", &x);
        fixture.config().home_return = true;
        fixture.book("ok1", "Book.azw3");
        page(&fixture, "/home");
        refuse(Some("start"));
        assert!(location(&open(&fixture, "ok1")).ends_with("&n=failed"));
        // The next book of Amazon's closes onto the Library.
        assert_eq!(lipc_calls().last().map(String::as_str), Some(ONTO_THE_LIBRARY));
        assert_eq!(drawn_for(&page(&fixture, "/home?v=home&p=2&n=failed")), Frame::Full);
        assert_eq!(x.shown(), Some(screen::Bars::None));
        // And the stop of the daemon has nothing to take back.
        let before = spawns();
        end_full_screen(&fixture.ctx.bars, &fixture.ctx.config, &|| fixture.ctx.gate());
        assert_eq!(spawns(), before);
    }

    const ONTO_THE_LIBRARY: &str = "-s com.lab126.appmgrd saveContextToView \
         KPP_LIBRARY:0:app://com.lab126.KPPMainApp?view=KPP_LIBRARY";

    #[test]
    fn a_stop_while_a_book_is_read_lets_it_close_onto_the_library() {
        let x = FakeX::with_browser();
        for (paused, expected) in [(false, true), (true, false)] {
            let mut fixture = full_fixture("full-stop", &x);
            fixture.config().home_return = true;
            fixture.book("ok1", "Book.azw3");
            page(&fixture, "/home");
            location(&open(&fixture, "ok1"));
            page(&fixture, "/home");
            if paused {
                // Nothing is asked of a Kindle that stands still.
                fs::write(guard::pause_file(&fixture.ctx.config), b"").unwrap();
            }
            end_full_screen(&fixture.ctx.bars, &fixture.ctx.config, &|| fixture.ctx.gate());
            let said = lipc_calls().iter().any(|call| call == ONTO_THE_LIBRARY);
            assert_eq!(said, expected, "paused: {paused}");
            assert_eq!(x.shown(), Some(screen::Bars::Stock));
        }
    }

    #[test]
    fn the_daemon_gives_the_bars_back_when_it_starts_and_when_it_stops() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-daemon", &x);
        let mut config = fixture.ctx.config.clone();
        config.home_port = 0; // any free port
        // Left over from a daemon that crashed.
        screen::set(&config, screen::Bars::None).unwrap();
        prepare_screen(&config);
        assert_eq!(x.shown(), Some(screen::Bars::Stock));

        let runtime = fixture.root.join("kindled-home.url");
        screen::set(&config, screen::Bars::None).unwrap();
        let home = start_with(&config, std::slice::from_ref(&runtime)).expect("starts");
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        screen::set(&config, screen::Bars::None).unwrap();
        home.shutdown();
        assert_eq!(x.shown(), Some(screen::Bars::Stock));
        assert!(!runtime.exists());
    }

    #[test]
    fn home_open_tells_the_daemon_that_folio_is_coming_and_gives_up_on_one_that_does_not_answer() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-opening", &x);
        let listen = || {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let runtime = Runtime {
                url: home_url(port, TOKEN),
                pid: std::process::id(),
                port,
            };
            (listener, runtime)
        };
        for (fullscreen, target, taken) in [
            (true, Target::Home, Some(Target::Home)),
            (true, Target::Site(2), Some(Target::Site(2))),
            // A daemon that was started before the link was added.
            (true, Target::Site(3), None),
            (false, Target::Home, None),
        ] {
            let (listener, runtime) = listen();
            let port = runtime.port;
            let mut config = fixture.ctx.config.clone();
            config.fullscreen = fullscreen;
            config.home_links = vec![site(2, "Notes", "https://notes.example/")];
            let ctx = Ctx {
                config,
                token: TOKEN.into(),
                port,
                firmware: Some(Some(FIRMWARE.into())),
                check_userstore: false,
                catalog: None,
                bars: Arc::new(BarKeeper::listening()),
                swap: swap_options(&fixture.root),
                code: Mutex::default(),
                resume: Folio::default(),
            };
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                handle(&ctx, stream, FIRST_BYTE, TOTAL);
                ctx.bars.expected()
            });
            assert_eq!(
                tell_opening(&runtime, target, Duration::from_secs(10)),
                taken.is_some()
            );
            assert_eq!(server.join().unwrap(), taken);
        }

        // A daemon that is busy and does not answer: the wait has an end.
        let (listener, runtime) = listen();
        let started = Instant::now();
        assert!(!tell_opening(&runtime, Target::Home, Duration::from_millis(200)));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        // And none at all.
        drop(listener);
        assert!(!tell_opening(
            &runtime,
            Target::Home,
            Duration::from_millis(200)
        ));
    }

    #[test]
    fn the_return_after_a_book_makes_the_daemon_expect_a_page_and_asking_again_does_not() {
        let x = FakeX::with_browser();
        let fixture = full_fixture("full-expect", &x);
        let mut config = fixture.ctx.config.clone();
        config.home_port = 0; // any free port
        let runtime = fixture.root.join("kindled-home.url");
        let home = start_with(&config, std::slice::from_ref(&runtime)).expect("starts");
        assert!(lipc::start_browser(&config, "http://kindle:8765/x/home"));
        assert!(!home.bars.expects());
        // There are no app events in a test, and a thread that finds none
        // forgets what was expected: once, right after its start.
        let told = (0..300).any(|_| {
            assert!(lipc::open_browser(&config, "http://kindle:8765/x/home"));
            let told = home.bars.expects();
            if !told {
                std::thread::sleep(Duration::from_millis(10));
            }
            told
        });
        assert!(told);
        home.shutdown();
    }

    #[test]
    fn a_catalog_page_that_refreshes_itself_behind_another_app_is_drawn_for_the_stock_window() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("full-refresh", &x);
        with_catalog(&mut fixture);
        assert_eq!(drawn_for(&page(&fixture, "/cat")), Frame::Full);
        assert_eq!(drawn_for(&page(&fixture, "/cat?w=1")), Frame::Full);
        fixture.ctx.bars.cover();
        fixture.ctx.bars.give_back(&fixture.ctx.config);
        for path in ["/cat?w=1", "/cat?r=2"] {
            assert_eq!(drawn_for(&page(&fixture, path)), Frame::Stock, "{path}");
            assert_eq!(x.shown(), Some(screen::Bars::Stock), "{path}");
        }
        assert_eq!(drawn_for(&page(&fixture, "/cat")), Frame::Full);
    }

    #[test]
    fn the_status_says_whether_full_screen_is_on_and_what_it_lacks() {
        let mut fixture = Fixture::new("full-status");
        let line = |fixture: &Fixture| {
            status_lines(&fixture.ctx.config)
                .into_iter()
                .find(|line| line.starts_with("full screen:"))
                .unwrap()
        };
        assert_eq!(line(&fixture), "full screen:   off");
        fixture.config().fullscreen = true;
        assert_eq!(line(&fixture), "full screen:   on");
        fixture.config().lipc = false;
        assert_eq!(line(&fixture), "full screen:   off (FULLSCREEN=1 needs LIPC=1)");
    }

    // ---- the catalog routes ----

    const CAT_BOOK: &str = "1d0761c5ac75212a2f5e";

    #[derive(Clone, Default)]
    struct Calls {
        gets: Arc<std::sync::Mutex<Vec<String>>>,
        posts: Arc<std::sync::Mutex<Vec<String>>>,
    }

    struct Scripted(Calls);

    impl catalog::Fetcher for Scripted {
        fn get(
            &mut self,
            path: &str,
            _timeout_secs: u64,
            _cap: usize,
        ) -> Result<crate::api::CatalogAnswer, crate::api::CatalogTransport> {
            self.0.gets.lock().unwrap().push(path.to_string());
            let body: &str = if path.contains("k=front") {
                include_str!("../fixtures/catalog/front.json")
            } else if path.contains("k=book") {
                include_str!("../fixtures/catalog/book-none.json")
            } else {
                return Err(crate::api::CatalogTransport::NoAnswer);
            };
            Ok(crate::api::CatalogAnswer {
                status: 200,
                retry_after: None,
                body: body.as_bytes().to_vec(),
            })
        }

        fn post(
            &mut self,
            path: &str,
            _timeout_secs: u64,
        ) -> Result<crate::api::CatalogAnswer, crate::api::CatalogTransport> {
            self.0.posts.lock().unwrap().push(path.to_string());
            let body = if path.ends_with("/eviction") {
                include_str!("../fixtures/catalog/action-remove-requested.json")
            } else {
                include_str!("../fixtures/catalog/action-send-queued.json")
            };
            Ok(crate::api::CatalogAnswer {
                status: 200,
                retry_after: None,
                body: body.as_bytes().to_vec(),
            })
        }
    }

    fn with_catalog(fixture: &mut Fixture) -> Calls {
        let calls = Calls::default();
        fixture.config().catalog = true;
        fixture.ctx.catalog = Some(Arc::new(Catalog::with_fetcher(
            Box::new(Scripted(calls.clone())),
            Box::new(|| {}),
        )));
        calls
    }

    /// The request with this header set to this value (the first one wins).
    fn replacing(mut request: Request, name: &str, value: &str) -> Request {
        request.headers.retain(|(key, _)| key != name);
        request.headers.push((name.to_string(), value.to_string()));
        request
    }

    fn cat_form(id: &str) -> String {
        format!("id={id}")
    }

    #[test]
    fn with_the_catalog_off_its_routes_are_the_uniform_404() {
        let fixture = Fixture::new("cat-off");
        let ctx = &fixture.ctx;
        for request in [
            get(&format!("/{TOKEN}/cat")),
            get(&format!("/{TOKEN}/ccover/{CAT_BOOK}.jpg")),
            post(&format!("/{TOKEN}/send"), &cat_form(CAT_BOOK)),
            post(&format!("/{TOKEN}/remove"), &cat_form(CAT_BOOK)),
            post(&format!("/{TOKEN}/keep"), &cat_form(CAT_BOOK)),
        ] {
            assert_eq!(respond(ctx, &request).to_bytes(), not_found_bytes());
        }
    }

    #[test]
    fn the_catalog_routes_keep_the_host_token_origin_and_type_discipline() {
        let mut fixture = Fixture::new("cat-discipline");
        let calls = with_catalog(&mut fixture);
        let ctx = &fixture.ctx;
        let send = format!("/{TOKEN}/send");
        let wrong_token = format!("/{}/cat", "f".repeat(64));
        let cases = [
            request(Method::Get, &wrong_token, &[], ""),
            replacing(get(&format!("/{TOKEN}/cat")), "host", "evil.example.test"),
            replacing(
                post(&send, &cat_form(CAT_BOOK)),
                "origin",
                "http://evil.example.test",
            ),
            replacing(post(&send, &cat_form(CAT_BOOK)), "content-type", "text/plain"),
            get(&format!("/{TOKEN}/send")),
        ];
        for request in cases {
            assert_eq!(respond(ctx, &request).to_bytes(), not_found_bytes());
        }
        assert!(calls.gets.lock().unwrap().is_empty());
        assert!(calls.posts.lock().unwrap().is_empty());
    }

    #[test]
    fn the_front_is_drawn_from_one_worker_call_and_carries_no_script() {
        let mut fixture = Fixture::new("cat-front");
        let calls = with_catalog(&mut fixture);
        let response = respond(&fixture.ctx, &get(&format!("/{TOKEN}/cat")));
        assert_eq!(response.status, 200);
        let page = text(&response);
        assert!(page.contains("Cartographer"), "{page}");
        assert!(!page.contains("<script"));
        assert_eq!(calls.gets.lock().unwrap().len(), 1);
        // The same screen again is the cache's.
        respond(&fixture.ctx, &get(&format!("/{TOKEN}/cat")));
        assert_eq!(calls.gets.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_search_with_no_words_is_the_front_with_a_word_and_no_call() {
        let mut fixture = Fixture::new("cat-empty");
        let calls = with_catalog(&mut fixture);
        let response = respond(&fixture.ctx, &get(&format!("/{TOKEN}/cat?k=search&q=")));
        assert_eq!(response.status, 200);
        let gets = calls.gets.lock().unwrap().clone();
        assert!(gets.iter().all(|path| path.contains("k=front")), "{gets:?}");
    }

    #[test]
    fn send_needs_a_book_this_run_has_shown_and_then_asks_folio_once() {
        let mut fixture = Fixture::new("cat-send");
        let calls = with_catalog(&mut fixture);
        let send = format!("/{TOKEN}/send");
        let unseen = respond(&fixture.ctx, &post(&send, &cat_form(CAT_BOOK)));
        assert_eq!(location(&unseen), format!("/{TOKEN}/cat?k=book:{CAT_BOOK}&n=unknown"));
        assert!(calls.posts.lock().unwrap().is_empty());

        respond(&fixture.ctx, &get(&format!("/{TOKEN}/cat")));
        let sent = respond(&fixture.ctx, &post(&send, &cat_form(CAT_BOOK)));
        assert_eq!(location(&sent), format!("/{TOKEN}/cat?k=book:{CAT_BOOK}&n=sent"));
        assert_eq!(calls.posts.lock().unwrap().len(), 1);

        let bad = respond(&fixture.ctx, &post(&send, "id=..%2F..%2Fetc"));
        assert_eq!(location(&bad), format!("/{TOKEN}/cat?n=unknown"));
        assert_eq!(calls.posts.lock().unwrap().len(), 1);
    }

    #[test]
    fn remove_is_local_first_off_with_removals_0_and_capped_at_ten_an_hour() {
        let mut fixture = Fixture::new("cat-remove");
        let calls = with_catalog(&mut fixture);
        let remove = format!("/{TOKEN}/remove");
        let to_book = format!("/{TOKEN}/cat?k=book:{CAT_BOOK}");

        // Not on this Kindle: unknown, whatever REMOVALS says.
        fixture.config().removals = true;
        let unknown = respond(&fixture.ctx, &post(&remove, &cat_form(CAT_BOOK)));
        assert_eq!(location(&unknown), format!("{to_book}&n=unknown"));

        fixture.book(CAT_BOOK, "winter.epub");
        fixture.config().removals = false;
        let off = respond(&fixture.ctx, &post(&remove, &cat_form(CAT_BOOK)));
        assert_eq!(location(&off), format!("{to_book}&n=rmoff"));
        assert!(calls.posts.lock().unwrap().is_empty());

        fixture.config().removals = true;
        for _ in 0..10 {
            let done = respond(&fixture.ctx, &post(&remove, &cat_form(CAT_BOOK)));
            assert_eq!(location(&done), to_book);
        }
        assert_eq!(calls.posts.lock().unwrap().len(), 10);
        let eleventh = respond(&fixture.ctx, &post(&remove, &cat_form(CAT_BOOK)));
        assert_eq!(location(&eleventh), format!("{to_book}&n=refused"));
        assert_eq!(calls.posts.lock().unwrap().len(), 10);
    }

    #[test]
    fn keep_needs_a_book_kindled_tracks_or_has_shown() {
        let mut fixture = Fixture::new("cat-keep");
        let calls = with_catalog(&mut fixture);
        let keep = format!("/{TOKEN}/keep");
        let unknown = respond(&fixture.ctx, &post(&keep, &cat_form(CAT_BOOK)));
        assert!(location(&unknown).ends_with("&n=unknown"));
        assert!(calls.posts.lock().unwrap().is_empty());
        fixture.book(CAT_BOOK, "winter.epub");
        let kept = respond(&fixture.ctx, &post(&keep, &cat_form(CAT_BOOK)));
        assert_eq!(location(&kept), format!("/{TOKEN}/cat?k=book:{CAT_BOOK}"));
        assert_eq!(calls.posts.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_cover_nobody_fetched_is_a_404_and_a_bad_name_too() {
        let mut fixture = Fixture::new("cat-cover");
        with_catalog(&mut fixture);
        for name in [format!("{CAT_BOOK}.jpg"), "..%2Fx.jpg".to_string(), format!("{CAT_BOOK}.png")] {
            let response = respond(&fixture.ctx, &get(&format!("/{TOKEN}/ccover/{name}")));
            assert_eq!(response.to_bytes(), not_found_bytes());
        }
    }

    // ---- without a network ----

    /// `OFFLINE=1` with the catalog, and Folio's calls.
    fn offline_fixture(tag: &str) -> (Fixture, Calls) {
        let mut fixture = Fixture::new(tag);
        fixture.config().offline = true;
        let calls = restart_catalog(&mut fixture);
        (fixture, calls)
    }

    /// A catalog as a start of the daemon makes it.
    fn restart_catalog(fixture: &mut Fixture) -> Calls {
        let calls = Calls::default();
        fixture.config().catalog = true;
        let outbox = crate::outbox::path(&fixture.ctx.config);
        fixture.ctx.catalog = Some(Arc::new(Catalog::with_outbox(
            Box::new(Scripted(calls.clone())),
            Box::new(|| {}),
            Some(outbox),
        )));
        calls
    }

    #[test]
    fn with_offline_0_no_page_and_no_route_knows_of_the_network() {
        let mut fixture = Fixture::new("offline-off");
        with_catalog(&mut fixture);
        fixture.book("b1", "Book.azw3");
        // Not More, which prints the free space.
        let book_page = format!("/cat?k=book:{CAT_BOOK}");
        let paths = ["/home", "/home?r=1", "/home?n=sync", "/cat", book_page.as_str()];
        let pages = |fixture: &Fixture| -> Vec<String> {
            paths.iter().map(|path| page(fixture, path)).collect()
        };
        let before = pages(&fixture);
        let asked = spawns();
        network::pretend(Some(Network::Airplane));
        assert_eq!(pages(&fixture), before);
        let wifi = respond(&fixture.ctx, &post(&format!("/{TOKEN}/wifi"), "v=home"));
        assert_eq!(wifi.to_bytes(), not_found_bytes());
        // A sync that is asked for wakes the loop, as always.
        respond(&fixture.ctx, &post(&format!("/{TOKEN}/sync"), "v=home"));
        assert!(signals::take_wake());
        assert_eq!(spawns(), asked);
        // The key on, but nothing wrong: the same pages, byte for byte.
        fixture.config().offline = true;
        network::pretend(Some(Network::Online));
        assert_eq!(pages(&fixture), before);
    }

    #[test]
    fn in_airplane_mode_the_bar_turns_wi_fi_on_and_the_page_waits_for_the_sync() {
        let (fixture, _) = offline_fixture("offline-wifi");
        fixture.book("b1", "Book.azw3");
        network::pretend(Some(Network::Airplane));
        let home = page(&fixture, "/home");
        assert!(home.contains("<u>Offline</u><b>Turn on Wi-Fi</b>"), "{home}");
        // A sync that worked, then one that failed: only the first is told.
        pass_finished(&Ok(SyncReport::default()));
        SYNCED_UNIX.store(unix_now().saturating_sub(3 * 86_400), Ordering::SeqCst);
        pass_finished(&Err(ApiError::Http("no route".into())));
        let home = page(&fixture, "/home");
        assert!(home.contains("<u>Offline \u{b7} synced ") && !home.contains("failed"), "{home}");

        // Nobody is woken for a sync that cannot be.
        signals::take_wake();
        let sync = respond(&fixture.ctx, &post(&format!("/{TOKEN}/sync"), "v=home&p=1"));
        assert!(location(&sync).starts_with(&format!("/{TOKEN}/home")));
        assert!(!signals::wake_pending());

        // The button has the protections of every other one.
        let wifi = format!("/{TOKEN}/wifi");
        let foreign = replacing(post(&wifi, "v=more&p=1"), "origin", "http://evil.example.test");
        assert_eq!(respond(&fixture.ctx, &foreign).to_bytes(), not_found_bytes());
        assert_eq!(respond(&fixture.ctx, &get(&wifi)).to_bytes(), not_found_bytes());
        assert!(lipc_calls().is_empty());

        let on = respond(&fixture.ctx, &post(&wifi, "v=more&p=1"));
        assert_eq!(location(&on), format!("/{TOKEN}/home?v=more&p=1"));
        assert_eq!(lipc_calls(), ["com.lab126.cmd wirelessEnable 1"]);
        network::pretend(Some(Network::Disconnected));
        let waiting = page(&fixture, "/home?v=more");
        assert!(waiting.contains("Connecting\u{2026}") && waiting.contains("http-equiv='refresh'"));
        network::pretend(Some(Network::Online));
        assert!(page(&fixture, "/home?v=more&r=1").contains("Syncing\u{2026}"));
        pass_finished(&Ok(SyncReport::default()));
        let done = page(&fixture, "/home?v=more&r=1");
        assert!(done.contains("<u>Synced ") && !done.contains("http-equiv"), "{done}");

        // From the catalog it leads back there; when Wi-Fi is on already the
        // Kindle is not told again.
        let back = respond(&fixture.ctx, &post(&wifi, "k=new&p=2"));
        assert_eq!(location(&back), format!("/{TOKEN}/cat?k=new&p=2"));
        assert_eq!(lipc_calls().len(), 1);
        // A Kindle that refuses says so.
        network::pretend(Some(Network::Airplane));
        lipc::REFUSED.with(|refused| refused.set(Some("wirelessEnable")));
        let refused = respond(&fixture.ctx, &post(&wifi, "k=new"));
        assert_eq!(location(&refused), format!("/{TOKEN}/home?v=home&n=failed"));
        assert!(!page(&fixture, "/home").contains("Connecting"));
    }

    /// A request of the script of swap.rs.
    fn by_script(mut request: Request) -> Request {
        request.headers.push(("x-folio-swap".into(), "1".into()));
        request
    }

    /// What the browser gets, head and body.
    fn sent(fixture: &Fixture, request: &Request) -> String {
        String::from_utf8(answer(&fixture.ctx, request).to_bytes()).unwrap()
    }

    #[test]
    fn with_a_network_a_page_is_sent_as_it_was_made_and_without_one_it_has_the_script() {
        let (mut fixture, _) = offline_fixture("offline-script");
        fixture.book("b1", "Book.azw3");
        let paths = ["/home", "/home?v=lib", "/cat?k=new"];
        network::pretend(Some(Network::Online));
        for path in paths {
            let request = get(&format!("/{TOKEN}{path}"));
            let plain = String::from_utf8(respond(&fixture.ctx, &request).to_bytes()).unwrap();
            assert_eq!(sent(&fixture, &request), plain, "{path}");
            assert!(!plain.contains("<script") && !plain.contains("script-src"), "{path}");
        }
        for state in [Network::Airplane, Network::Disconnected] {
            network::pretend(Some(state));
            for path in paths {
                let page = sent(&fixture, &get(&format!("/{TOKEN}{path}")));
                assert!(page.contains("\r\nX-Folio-Offline: 1\r\n"), "{path}");
                assert!(page.contains("; script-src 'sha256-"), "{path}");
                assert_eq!(page.matches("<script>").count(), 1, "{path}");
            }
            // A stranger learns nothing about the network.
            let strange = get(&format!("/{}/home", "0".repeat(64)));
            for request in [strange.clone(), by_script(strange)] {
                assert_eq!(answer(&fixture.ctx, &request).to_bytes(), not_found_bytes());
            }
        }
        // With the switch off nothing is added.
        fixture.config().offline = false;
        assert!(!sent(&fixture, &get(&format!("/{TOKEN}/home"))).contains("<script"));
        network::pretend(None);
    }

    #[test]
    fn a_page_that_waits_for_wifi_is_looked_at_again_by_the_script() {
        let (fixture, _) = offline_fixture("offline-again");
        network::pretend(Some(Network::Airplane));
        respond(&fixture.ctx, &post(&format!("/{TOKEN}/wifi"), "v=more&p=1"));
        network::pretend(Some(Network::Disconnected));
        let page = sent(&fixture, &get(&format!("/{TOKEN}/home?v=more")));
        assert!(page.contains("Connecting\u{2026}") && !page.contains("http-equiv"), "{page}");
        assert!(page.contains(&format!("<meta name='folio-again' content='10' data-to='/{TOKEN}/home?")));
        network::pretend(None);
    }

    #[test]
    fn the_script_is_told_where_a_redirect_leads_and_everybody_else_is_redirected() {
        let (fixture, _) = offline_fixture("offline-redirect");
        let press = post(&format!("/{TOKEN}/sync"), "v=home&p=1");
        // Also once the network is back: the page he taps in is an old one.
        for state in [Network::Airplane, Network::Online] {
            network::pretend(Some(state));
            let plain = answer(&fixture.ctx, &press);
            assert_eq!((plain.status, plain.to.as_deref()), (303, None));
            let told = answer(&fixture.ctx, &by_script(press.clone()));
            assert_eq!((told.status, told.location.as_deref()), (204, None));
            assert!(told.to.unwrap().starts_with(&format!("/{TOKEN}/home?")));
        }
        // The header opens nothing.
        let foreign = replacing(press, "origin", "http://evil.example.test");
        assert_eq!(answer(&fixture.ctx, &by_script(foreign)).to_bytes(), not_found_bytes());
        network::pretend(None);
    }

    #[test]
    fn the_kindles_question_is_looked_for_at_a_page_load_in_airplane_mode_only() {
        let (fixture, _) = offline_fixture("offline-load");
        let load = get(&format!("/{TOKEN}/home"));
        let watches = |request: &Request| {
            let before = network::WATCHES.with(|watches| watches.get());
            answer(&fixture.ctx, request);
            network::WATCHES.with(|watches| watches.get()) - before
        };
        network::pretend(Some(Network::Airplane));
        assert_eq!(watches(&load), 1);
        assert_eq!(watches(&by_script(load.clone())), 0);
        // A button is a page load too, wherever it leads.
        assert_eq!(watches(&post(&format!("/{TOKEN}/sync"), "v=home&p=1")), 1);
        // What belongs to a page, or comes from nobody we know, is none.
        for other in [format!("/{TOKEN}/cover/{TOKEN}.jpg"), "/favicon.ico".into(), "/x/home".into()] {
            assert_eq!(watches(&get(&other)), 0, "{other}");
        }
        for state in [Network::Online, Network::Disconnected] {
            network::pretend(Some(state));
            assert_eq!(watches(&load), 0, "{state:?}");
        }
        network::pretend(None);
    }

    #[test]
    fn a_pass_that_lost_its_network_changes_nothing_a_page_says() {
        let (fixture, _) = offline_fixture("offline-lost");
        fixture.book("b1", "Book.azw3");
        pass_finished(&Ok(SyncReport::default()));
        let before = page(&fixture, "/home");
        pass_started();
        assert!(page(&fixture, "/home").contains("Syncing\u{2026}"));
        pass_broken_off();
        assert_eq!(page(&fixture, "/home"), before);
    }

    #[test]
    fn a_book_sent_without_a_network_is_kept_told_about_and_sent_when_folio_answers() {
        let (mut fixture, calls) = offline_fixture("offline-send");
        let book = format!("/cat?k=book:{CAT_BOOK}");
        assert!(page(&fixture, &book).contains("Send to this Kindle"));
        let asked = calls.gets.lock().unwrap().len();

        network::pretend(Some(Network::Airplane));
        // What was seen is there, what was not is one quiet page; Folio is not
        // asked for either.
        let seen = page(&fixture, &book);
        assert!(seen.contains("as you saw it today") && seen.contains("Send to this Kindle"));
        assert!(page(&fixture, "/cat").contains("The catalog needs a network."));
        assert_eq!(calls.gets.lock().unwrap().len(), asked);

        // Only a send can wait. A removal is refused before it is counted.
        for verb in ["remove", "keep"] {
            let no = respond(&fixture.ctx, &post(&format!("/{TOKEN}/{verb}"), &cat_form(CAT_BOOK)));
            assert!(location(&no).ends_with("&n=offline"), "{verb}");
        }
        let send = format!("/{TOKEN}/send");
        let kept = respond(&fixture.ctx, &post(&send, &cat_form(CAT_BOOK)));
        assert_eq!(location(&kept), format!("/{TOKEN}/cat?k=book:{CAT_BOOK}"));
        assert!(calls.posts.lock().unwrap().is_empty());
        let seen = page(&fixture, &book);
        assert!(seen.contains("It will come when the Kindle is online."), "{seen}");
        assert!(!seen.contains("Send to this Kindle"));
        fixture.book("b1", "Book.azw3");
        fixture.book("b2", "Another.azw3");
        let home = page(&fixture, "/home");
        assert!(home.contains("Offline \u{b7} 1 to send"), "{home}");
        assert!(home.contains("Cartographer"), "it is on its way: {home}");

        // The Kindle is restarted, and the network comes back.
        let calls = restart_catalog(&mut fixture);
        assert!(page(&fixture, "/home").contains("Offline \u{b7} 1 to send"));
        network::pretend(Some(Network::Online));
        fixture.ctx.catalog.as_ref().unwrap().send_kept();
        for _ in 0..500 {
            if fixture.ctx.catalog.as_ref().unwrap().kept().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            *calls.posts.lock().unwrap(),
            [format!("/api/v1/catalog/books/{CAT_BOOK}/delivery")]
        );
        let home = page(&fixture, "/home");
        assert!(!home.contains("to send") && home.contains("Cartographer"), "{home}");
    }

    #[test]
    fn a_book_folio_refused_later_has_a_band_until_its_page_has_said_why() {
        let (mut fixture, _) = offline_fixture("offline-refused");
        fixture.book("b1", "Book.azw3");
        let mut outbox = crate::outbox::Outbox::default();
        outbox.add(crate::outbox::Wanted {
            id: CAT_BOOK.into(),
            title: "Il faro".into(),
            u: String::new(),
        });
        outbox.answered(CAT_BOOK, Some("refused"));
        outbox.save(&crate::outbox::path(&fixture.ctx.config)).unwrap();
        restart_catalog(&mut fixture);
        assert!(page(&fixture, "/home").contains("\u{201c}Il faro\u{201d} could not be sent."));
        let why = page(&fixture, &format!("/cat?k=book:{CAT_BOOK}"));
        assert!(why.contains("Folio refused that request."), "{why}");
        assert!(!page(&fixture, "/home").contains("could not be sent"));
        assert!(!page(&fixture, &format!("/cat?k=book:{CAT_BOOK}")).contains("refused that request"));
    }

    #[test]
    fn a_child_is_told_only_of_what_they_sent_themselves() {
        let (mut fixture, _) = offline_fixture("offline-child");
        let child = |id: &str| Reader {
            child: id == "5",
            ..serde_json::from_value(serde_json::json!({ "id": id, "name": id })).unwrap()
        };
        let library = home_cache::Library {
            readers: vec![child("1"), child("5")],
            ..home_cache::Library::default()
        };
        fs::create_dir_all(home_cache::dir(&fixture.ctx.config)).unwrap();
        fs::write(
            home_cache::dir(&fixture.ctx.config).join("library.json"),
            serde_json::to_vec(&library).unwrap(),
        )
        .unwrap();
        let mut outbox = crate::outbox::Outbox::default();
        for (n, u) in [(1, "1"), (2, "1"), (3, "5")] {
            outbox.add(crate::outbox::Wanted {
                id: format!("{n:020x}"),
                title: format!("Libro {n}"),
                u: u.into(),
            });
        }
        outbox.save(&crate::outbox::path(&fixture.ctx.config)).unwrap();
        restart_catalog(&mut fixture);
        network::pretend(Some(Network::Disconnected));
        home_cache::choose_reader("1");
        assert!(page(&fixture, "/home").contains("3 to send"));
        home_cache::choose_reader("5");
        let home = page(&fixture, "/home?v=more");
        assert!(home.contains("1 to send") && home.contains("Libro 3"), "{home}");
        assert!(!home.contains("Libro 1"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_reader_chosen_without_a_network_is_still_the_one_after_a_restart() {
        let mut fixture = Fixture::new("offline-reader");
        cache_with(&fixture, &[("1", "Elmer"), ("2", "Serena")], &[]);
        let choose = |fixture: &Fixture| {
            let chosen = respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), "id=2"));
            assert_eq!(location(&chosen), format!("/{TOKEN}/home"));
            // The daemon starts again.
            home_cache::forget_chosen_reader();
            home_cache::load(&fixture.ctx.config).chosen_reader
        };
        // With a network the next pass stores it, as it always did.
        network::pretend(Some(Network::Airplane));
        assert_eq!(choose(&fixture), None);
        fixture.config().offline = true;
        network::pretend(Some(Network::Online));
        assert_eq!(choose(&fixture), None);
        network::pretend(Some(Network::Airplane));
        assert_eq!(choose(&fixture).as_deref(), Some("2"));
    }

    #[test]
    fn the_status_says_whether_offline_is_on_and_what_it_lacks() {
        let mut fixture = Fixture::new("offline-status");
        assert_eq!(offline_text(&fixture.ctx.config), (false, "off (OFFLINE=0)".into()));
        fixture.config().offline = true;
        fixture.config().home = false;
        assert_eq!(offline_text(&fixture.ctx.config), (true, "on: needs HOME=1".into()));
        fixture.config().home = true;
        fixture.config().x_socket = fixture.root.join("no-such-socket");
        let (warns, text) = offline_text(&fixture.ctx.config);
        assert!(warns && text.contains("no X socket"), "{text}");
        let x = FakeX::with_browser();
        fixture.config().x_socket = x.socket();
        assert_eq!(offline_text(&fixture.ctx.config), (false, "on".into()));
        assert!(status_lines(&fixture.ctx.config).contains(&"offline:       on".to_string()));
    }

    #[test]
    fn the_catalog_line_says_off_on_or_inactive() {
        let mut fixture = Fixture::new("cat-text");
        assert!(catalog_text(&fixture.ctx.config).starts_with("off"));
        fixture.config().catalog = true;
        assert!(catalog_text(&fixture.ctx.config).starts_with("on"));
        fixture.config().home = false;
        assert_eq!(catalog_text(&fixture.ctx.config), "inactive: needs HOME=1");
        fixture.config().home = true;
        assert!(status_lines(&fixture.ctx.config)
            .iter()
            .any(|line| line.starts_with("catalog:")));
    }

    // ---- reader profiles ----

    /// Writes the cache: these readers (`(id, name)`, the first one the
    /// default) and these books with their owners. No readers: the file is
    /// the one 0.5.0 wrote.
    fn cache_with(fixture: &Fixture, readers: &[(&str, &str)], books: &[(&str, Option<&str>)]) {
        let cache = home_cache::dir(&fixture.ctx.config);
        fs::create_dir_all(&cache).unwrap();
        let mut library = serde_json::json!({"version": 1, "books": {}});
        for (id, owner) in books {
            library["books"][*id] =
                serde_json::json!({"title": format!("Title {id}"), "filename": format!("{id}.azw3")});
            if let (Some(owner), false) = (owner, readers.is_empty()) {
                library["books"][*id]["reader"] = serde_json::json!(owner);
            }
        }
        if let Some((first, _)) = readers.first() {
            library["readers"] = readers
                .iter()
                .map(|(id, name)| serde_json::json!({"id": id, "name": name}))
                .collect();
            library["default_reader"] = serde_json::json!(first);
        }
        fs::write(cache.join("library.json"), library.to_string()).unwrap();
    }

    const NICOLA_AND_SERENA: [(&str, &str); 2] = [("1", "Nicola"), ("2", "Serena")];

    fn page(fixture: &Fixture, path: &str) -> String {
        let response = respond(&fixture.ctx, &get(&format!("/{TOKEN}{path}")));
        assert_eq!(response.status, 200, "{path}");
        text(&response)
    }

    #[test]
    fn with_fewer_than_two_readers_the_pages_the_routes_and_the_catalog_calls_are_0_5_0s() {
        let mut fixture = Fixture::new("people-off");
        fixture.book(CAT_BOOK, "winter.epub");
        for n in 0..8 {
            fixture.book(&format!("b{n}"), &format!("Book {n}.azw3"));
        }
        let owners: Vec<(String, Option<&str>)> = (0..8)
            .map(|n| (format!("b{n}"), [None, Some("1"), Some("2")][n % 3]))
            .collect();
        let mut books: Vec<(&str, Option<&str>)> =
            owners.iter().map(|(id, owner)| (id.as_str(), *owner)).collect();
        books.push((CAT_BOOK, Some("1")));
        // Every page of 0.5.0 that does not print the free space, and the
        // addresses that only mean something with People on.
        let book_page = format!("/cat?k=book:{CAT_BOOK}");
        let paths = [
            "/home",
            "/home?v=lib",
            "/home?v=lib&p=2",
            "/home?n=busy",
            "/cat",
            book_page.as_str(),
            "/home?v=who",
            "/home?n=noreader",
            "/home?v=lib&t=all&s=title",
            "/home?v=lib&t=2&s=author",
        ];
        // One run of the pages with a fresh worker: the HTML and what the
        // worker asked Folio.
        let run = |fixture: &mut Fixture| -> (Vec<String>, Vec<String>, Vec<String>) {
            let calls = with_catalog(fixture);
            let pages: Vec<String> = paths.iter().map(|path| page(fixture, path)).collect();
            let sent = respond(
                &fixture.ctx,
                &post(&format!("/{TOKEN}/send"), &cat_form(CAT_BOOK)),
            );
            assert_eq!(location(&sent), format!("/{TOKEN}/cat?k=book:{CAT_BOOK}&n=sent"));
            for route in ["who", "claim"] {
                let refused = respond(
                    &fixture.ctx,
                    &post(&format!("/{TOKEN}/{route}"), &format!("id=1&id={CAT_BOOK}")),
                );
                assert_eq!(refused.to_bytes(), not_found_bytes(), "{route}");
            }
            let gets = calls.gets.lock().unwrap().clone();
            let posts = calls.posts.lock().unwrap().clone();
            (pages, gets, posts)
        };

        // The cache as 0.5.0 wrote it.
        cache_with(&fixture, &[], &books);
        let (pages, gets, posts) = run(&mut fixture);
        assert_eq!(gets[0], "/api/v1/catalog/screen?k=front&p=1");
        assert_eq!(
            gets[1],
            format!("/api/v1/catalog/screen?k=book%3A{CAT_BOOK}&p=1")
        );
        assert_eq!(posts, vec![format!("/api/v1/catalog/books/{CAT_BOOK}/delivery")]);
        assert_eq!(pages[6], pages[0], "People is Home");
        assert_eq!(pages[7], pages[0], "its answer has no band");
        assert_eq!(pages[8], pages[1], "the Library has one shelf and one order");
        assert_eq!(pages[9], pages[1]);
        for page in &pages {
            for people in ["class='chip", "class='lt", "class='ls'", "class='wb'", "/who", "/claim", ".chip{"] {
                assert!(!page.contains(people), "{people}");
            }
        }

        // One reader, with books of theirs, a choice in memory: still off,
        // and not one byte or one request differs.
        cache_with(&fixture, &[("1", "Nicola")], &books);
        home_cache::choose_reader("1");
        assert_eq!(run(&mut fixture), (pages.clone(), gets.clone(), posts.clone()));
        // Two entries, one of them no reader: still one.
        cache_with(&fixture, &[("1", "Nicola"), ("x", "Nobody")], &books);
        assert_eq!(run(&mut fixture), (pages, gets, posts));
        let more = page(&fixture, "/home?v=more");
        assert!(more.contains("<div class='pt'><h1>Folio</h1><span>kindled "));
        assert!(more.contains("<div class='sec'><b>This Kindle</b>"));
        assert!(!more.contains("class='chip"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn who_switches_the_reader_in_memory_and_lands_on_their_home() {
        let fixture = Fixture::new("who");
        fixture.book("n1", "n1.azw3");
        fixture.book("s1", "s1.azw3");
        fixture.book("sh", "sh.azw3");
        cache_with(
            &fixture,
            &NICOLA_AND_SERENA,
            &[("n1", Some("1")), ("s1", Some("2")), ("sh", None)],
        );
        let file = home_cache::dir(&fixture.ctx.config).join("library.json");
        let stored = fs::read(&file).unwrap();
        let who = format!("/{TOKEN}/who");

        // Nobody has chosen: Home is the default reader's, with the shared book.
        let home = page(&fixture, "/home");
        assert!(home.contains("<a class='chip at'") && home.contains("<span>Nicola</span>"), "{home}");
        assert!(home.contains("Title n1") && home.contains("Title sh") && !home.contains("Title s1"));
        assert!(home.contains("<span>2 books</span>"));
        let people = page(&fixture, "/home?v=who");
        assert!(people.contains("<body class='ppl n2'>") && people.contains("Who&#39;s reading?"));
        assert!(people.contains(&format!("action='/{TOKEN}/who'")));
        assert!(people.contains("name='id' value='2'") && !people.contains("name='id' value='1'"));

        // Chosen: kept in memory, the answer is that reader's Home, and the
        // HTTP thread has written nothing.
        let switched = respond(&fixture.ctx, &post(&who, "id=2"));
        assert_eq!(location(&switched), format!("/{TOKEN}/home"));
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("2"));
        assert_eq!(fs::read(&file).unwrap(), stored);
        let home = page(&fixture, "/home");
        assert!(home.contains("<span>Serena</span>"), "{home}");
        assert!(home.contains("Title s1") && home.contains("Title sh") && !home.contains("Title n1"));
        let people = page(&fixture, "/home?v=who");
        assert!(people.contains("name='id' value='1'") && !people.contains("name='id' value='2'"));

        // An id that is not one of the readers changes nothing and says so,
        // with a code and never with what was sent.
        for bad in ["id=9", "id=", "", "id=2%27", "id=..%2F..", "id=all", "id=%3Cb%3E", "x=2"] {
            let refused = respond(&fixture.ctx, &post(&who, bad));
            assert_eq!(
                location(&refused),
                format!("/{TOKEN}/home?v=who&n=noreader"),
                "{bad}"
            );
        }
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("2"));
        let answer = page(&fixture, "/home?v=who&n=noreader");
        assert!(answer.contains("<b>Folio does not know that reader on this Kindle.</b>"));
        assert!(answer.contains("<body class='ppl n2 b'>"));

        // The same token, host, origin and content-type rules as every POST.
        let wrong_token = format!("/{}/who", "f".repeat(64));
        for request in [
            post(&wrong_token, "id=1"),
            replacing(post(&who, "id=1"), "host", "evil.example.test"),
            replacing(post(&who, "id=1"), "origin", "http://evil.example.test"),
            replacing(post(&who, "id=1"), "origin", "null"),
            replacing(post(&who, "id=1"), "content-type", "text/plain"),
            get(&who),
        ] {
            assert_eq!(respond(&fixture.ctx, &request).to_bytes(), not_found_bytes());
        }
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("2"));
        assert_eq!(fs::read(&file).unwrap(), stored);
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn with_people_on_every_catalog_call_is_the_active_readers_and_claim_is_a_button() {
        let mut fixture = Fixture::new("cat-people");
        let calls = with_catalog(&mut fixture);
        fixture.book(CAT_BOOK, "winter.epub");
        cache_with(&fixture, &NICOLA_AND_SERENA, &[(CAT_BOOK, Some("2"))]);
        let gets = || calls.gets.lock().unwrap().clone();
        let posts = || calls.posts.lock().unwrap().clone();
        let who = format!("/{TOKEN}/who");

        let front = page(&fixture, "/cat");
        assert!(front.contains("<a class='chip'") && front.contains("<span>Nicola</span>"), "{front}");
        assert_eq!(gets(), vec!["/api/v1/catalog/screen?k=front&p=1&u=1".to_string()]);
        // Another reader: asked again as that reader, never served the first one's.
        respond(&fixture.ctx, &post(&who, "id=2"));
        page(&fixture, "/cat");
        assert_eq!(gets().len(), 2);
        assert_eq!(gets()[1], "/api/v1/catalog/screen?k=front&p=1&u=2");
        // And back: each reader's front is still in memory.
        respond(&fixture.ctx, &post(&who, "id=1"));
        page(&fixture, "/cat");
        assert_eq!(gets().len(), 2);

        // The book page is asked as the reader; a cover is not.
        page(&fixture, &format!("/cat?k=book:{CAT_BOOK}"));
        assert_eq!(
            gets()[2],
            format!("/api/v1/catalog/screen?k=book%3A{CAT_BOOK}&p=1&u=1")
        );
        assert!(gets().iter().skip(3).all(|path| !path.contains("u=")), "{:?}", gets());

        // Make it mine: one call, as the reader, and no band on the answer.
        let claim = format!("/{TOKEN}/claim");
        let claimed = respond(&fixture.ctx, &post(&claim, &cat_form(CAT_BOOK)));
        assert_eq!(location(&claimed), format!("/{TOKEN}/cat?k=book:{CAT_BOOK}"));
        assert_eq!(
            posts(),
            vec![format!("/api/v1/catalog/books/{CAT_BOOK}/reader?u=1")]
        );
        // The other buttons go out as the reader too.
        respond(&fixture.ctx, &post(&format!("/{TOKEN}/keep"), &cat_form(CAT_BOOK)));
        assert_eq!(
            posts()[1],
            format!("/api/v1/catalog/books/{CAT_BOOK}/eviction/cancel?u=1")
        );

        // A book this Kindle neither holds nor has shown, and an id that is
        // none: answered here, Folio is not asked.
        let unknown = respond(&fixture.ctx, &post(&claim, "id=ffffffffffffffffffff"));
        assert_eq!(
            location(&unknown),
            format!("/{TOKEN}/cat?k=book:ffffffffffffffffffff&n=unknown")
        );
        let bad = respond(&fixture.ctx, &post(&claim, "id=..%2F..%2Fetc"));
        assert_eq!(location(&bad), format!("/{TOKEN}/cat?n=unknown"));
        assert_eq!(posts().len(), 2);
        // The origin rule holds for it as for the others.
        let foreign = replacing(
            post(&claim, &cat_form(CAT_BOOK)),
            "origin",
            "http://evil.example.test",
        );
        assert_eq!(respond(&fixture.ctx, &foreign).to_bytes(), not_found_bytes());
        assert_eq!(posts().len(), 2);
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_post_from_a_library_tab_returns_to_that_tab_and_order() {
        let fixture = Fixture::new("return-tab");
        for (body, expected) in [
            ("id=nope&v=lib&p=2&t=all&s=title", "?v=lib&p=2&n=unknown&t=all&s=title"),
            ("id=nope&v=lib&p=1&t=2", "?v=lib&p=1&n=unknown&t=2"),
            ("id=nope&v=lib&p=1&s=author", "?v=lib&p=1&n=unknown&s=author"),
            ("id=nope&v=who", "?v=who&p=1&n=unknown"),
            // Anything else is the default shelf and order: the redirect of
            // 0.5.0, and nothing of the request in it.
            ("id=nope&v=lib&p=1&t=%3Cb%3E&s=%3Ci%3E", "?v=lib&p=1&n=unknown"),
            ("id=nope&v=lib&p=1&t=1234567890&s=recent", "?v=lib&p=1&n=unknown"),
            ("id=nope&v=lib&p=1&t=ALL&s=Title", "?v=lib&p=1&n=unknown"),
        ] {
            let response = respond(&fixture.ctx, &post(&format!("/{TOKEN}/open"), body));
            assert_eq!(
                location(&response),
                format!("/{TOKEN}/home{expected}"),
                "{body}"
            );
        }
    }

    #[test]
    fn the_library_has_a_tab_for_each_reader_from_the_first_book() {
        let fixture = Fixture::new("tabs");
        fixture.book("n1", "n1.azw3");
        fixture.book("s1", "s1.azw3");
        cache_with(
            &fixture,
            &NICOLA_AND_SERENA,
            &[("n1", Some("1")), ("s1", Some("2"))],
        );
        // Two books: no Library in 0.5.0, one here, and Home's bar leads to it.
        let home = page(&fixture, "/home");
        assert!(home.contains(&format!("href='/{TOKEN}/home?v=lib'>Library</a>")), "{home}");
        let mine = page(&fixture, "/home?v=lib");
        assert!(mine.contains("<body class='lib pp'>"), "{mine}");
        assert!(mine.contains("Title n1") && !mine.contains("Title s1"));
        let hers = page(&fixture, "/home?v=lib&t=2");
        assert!(hers.contains("Title s1") && !hers.contains("Title n1"));
        let all = page(&fixture, "/home?v=lib&t=all&s=title");
        assert!(all.contains("Title n1") && all.contains("Title s1"));
        // A tab that names nobody is the active reader's.
        assert_eq!(page(&fixture, "/home?v=lib&t=9"), mine);
        assert_eq!(page(&fixture, "/home?v=lib&t=1"), mine);
    }

    // ---- children ----

    const CODE: &str = "4711";

    /// Writes the cache of a family: Nicola (1, the default), Serena (2) and
    /// the children Egon (5) and Elmer (6), the digest of `code`, and
    /// `books`, an object of entries as `library.json` keeps them (each is
    /// given a title).
    fn family(fixture: &Fixture, code: Option<&str>, mut books: serde_json::Value) {
        let cache = home_cache::dir(&fixture.ctx.config);
        fs::create_dir_all(&cache).unwrap();
        for (id, entry) in books.as_object_mut().unwrap() {
            entry["title"] = serde_json::json!(format!("Title {id}"));
        }
        let mut library = serde_json::json!({
            "version": 1,
            "books": books,
            "readers": [
                {"id": "1", "name": "Nicola"},
                {"id": "2", "name": "Serena"},
                {"id": "5", "name": "Egon", "child": true},
                {"id": "6", "name": "Elmer", "child": true}
            ],
            "default_reader": "1",
        });
        if let Some(code) = code {
            library["leave_code"] = serde_json::json!(home_cache::leave_code_digest(code));
        }
        fs::write(cache.join("library.json"), library.to_string()).unwrap();
    }

    /// The books of the family: one of Egon's own, one of Nicola's that suits
    /// him, one of Serena's that does not, one of Elmer's, and one the server
    /// said nothing about; on their way, one that suits Egon and one that
    /// does not. One more file is on the Kindle that the cache has no entry of.
    fn family_books(fixture: &Fixture) -> serde_json::Value {
        for id in ["his", "given", "hers", "elmers", "silent", "Stray"] {
            fixture.book(id, &format!("{id}.azw3"));
        }
        serde_json::json!({
            "his": {"reader": "5", "children": ["5"]},
            "given": {"reader": "1", "children": ["5", "6"], "progress_percent": 34.0},
            "hers": {"reader": "2", "children": []},
            "elmers": {"reader": "6", "children": ["6"]},
            "silent": {},
            "soon": {"reader": "1", "children": ["5"]},
            "later": {"reader": "2"}
        })
    }

    const NOT_EGONS: [&str; 5] = ["Title hers", "Title elmers", "Title silent", "Stray", "Title later"];

    fn body_of(page: String) -> String {
        page.split("</head>").nth(1).unwrap().to_string()
    }

    /// The titles of a page, in the order of `NOT_EGONS`.
    fn hidden_titles(page: &str) -> Vec<&'static str> {
        NOT_EGONS.into_iter().filter(|title| page.contains(title)).collect()
    }

    #[test]
    fn a_childs_pages_name_no_book_that_is_not_for_them() {
        let mut fixture = Fixture::new("child-pages");
        fixture.config().home_links = vec![HomeLink::plain(1, "Notes", "https://notes.example/")];
        let books = family_books(&fixture);
        family(&fixture, None, books);
        // A grown-up's pages have them all, so there is something to hide.
        let all = body_of(page(&fixture, "/home?v=lib&t=all"));
        assert_eq!(hidden_titles(&all), NOT_EGONS);
        device::LAN_ADDRESS.set(Some(std::net::Ipv4Addr::new(192, 168, 1, 37)));
        let more = page(&fixture, "/home?v=more");
        assert!(more.contains("notes.example") && more.contains("192.168.1.37"), "{more}");

        home_cache::choose_reader("5");
        let mine = body_of(page(&fixture, "/home?v=lib"));
        for path in [
            "/home",
            "/home?v=lib",
            "/home?v=lib&t=all",
            "/home?v=lib&t=1",
            "/home?v=lib&t=2&s=title",
            "/home?v=more",
            "/home?v=who",
            "/home?v=code",
        ] {
            let page = body_of(page(&fixture, path));
            assert_eq!(hidden_titles(&page), [""; 0], "{path} {page}");
            assert!(!page.contains("Notes") && !page.contains("t=all"), "{path} {page}");
            assert!(!page.contains("Address") && !page.contains("192.168"), "{path} {page}");
        }
        // The Library is one tab with the two books of his, whatever tab the
        // address names; whose the other one is stands on its cover.
        assert_eq!(body_of(page(&fixture, "/home?v=lib&t=all")), mine);
        assert_eq!(body_of(page(&fixture, "/home?v=lib&t=1")), mine);
        assert!(mine.contains("<span>Egon</span><u>2</u></a>\n</div>"), "{mine}");
        assert!(mine.contains("Title his") && mine.contains("Title given") && mine.contains("Title soon"));
        assert!(mine.contains("<em class='ob'>Nicola</em>"), "{mine}");
        let home = body_of(page(&fixture, "/home"));
        assert!(home.contains("Title his") && home.contains("Title given"), "{home}");
        let more = body_of(page(&fixture, "/home?v=more"));
        assert!(more.contains("2 here \u{b7} 1 on the way"), "{more}");
        // The others are names: no title, no number.
        let who = body_of(page(&fixture, "/home?v=who"));
        assert!(who.contains("<span>2 books on this Kindle</span>"), "{who}");
        assert!(who.contains("<b>Title given</b> \u{b7} 34%</span><span class='ps'>2 books</span>"), "{who}");
        for name in ["Nicola", "Serena", "Elmer"] {
            assert!(
                who.contains(&format!("<span class='pn'><b>{name}</b></span></span><u>\u{203a}</u>")),
                "{who}"
            );
        }
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_parent_sees_on_a_childs_tab_what_the_child_sees() {
        let fixture = Fixture::new("child-tab");
        let books = family_books(&fixture);
        family(&fixture, None, books);
        let tab = body_of(page(&fixture, "/home?v=lib&t=5"));
        assert!(tab.contains("<span>Egon</span><u>2</u>") && tab.contains("<span>Elmer</span><u>2</u>"), "{tab}");
        assert!(tab.contains("Title his") && tab.contains("Title given") && tab.contains("Title soon"));
        assert_eq!(hidden_titles(&tab), [""; 0], "{tab}");
        // On Home nothing has changed: his own, and what is shared.
        let home = body_of(page(&fixture, "/home"));
        assert!(home.contains("Title given") && !home.contains("Title his"), "{home}");
    }

    #[test]
    fn a_book_folio_said_nothing_about_is_hidden_from_a_child() {
        let fixture = Fixture::new("child-silent");
        fixture.book("a", "Alpha.azw3");
        fixture.book("b", "Beta.azw3");
        // An older server names no children; the second file has no entry.
        family(&fixture, None, serde_json::json!({"a": {"reader": "5"}}));
        home_cache::choose_reader("5");
        let home = body_of(page(&fixture, "/home"));
        assert!(home.contains("<h1>No books yet</h1>"), "{home}");
        assert!(!home.contains("Title a") && !home.contains("Beta"), "{home}");
        for id in ["a", "b"] {
            assert!(location(&open(&fixture, id)).contains("&n=unknown"), "{id}");
        }
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_button_on_an_old_page_does_not_open_a_hidden_book() {
        let fixture = Fixture::new("child-open");
        let books = family_books(&fixture);
        family(&fixture, None, books);
        home_cache::choose_reader("5");
        let before = spawns();
        for id in ["hers", "elmers", "silent", "Stray"] {
            assert_eq!(
                location(&open(&fixture, id)),
                format!("/{TOKEN}/home?v=home&p=2&n=unknown"),
                "{id}"
            );
        }
        assert_opened_nothing(before);
        // What suits him opens, whoever it belongs to.
        for id in ["his", "given"] {
            assert_eq!(location(&open(&fixture, id)), format!("/{TOKEN}/home"), "{id}");
        }
        assert_eq!(spawns(), before + 2);
        // And in Serena's hands so does her book.
        home_cache::choose_reader("2");
        assert_eq!(location(&open(&fixture, "hers")), format!("/{TOKEN}/home"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn leaving_a_childs_profile_asks_for_the_code_and_a_wrong_one_changes_nothing() {
        let fixture = Fixture::new("child-code");
        family(&fixture, Some(CODE), serde_json::json!({}));
        let keypad = format!("/{TOKEN}/home?v=code");
        let key = |body: &str| location(&respond(&fixture.ctx, &post(&format!("/{TOKEN}/code"), body)));
        let typed = || body_of(page(&fixture, "/home?v=code")).matches("<i class='on'></i>").count();

        // Into a child's profile there is no code.
        let who = format!("/{TOKEN}/who");
        assert_eq!(location(&respond(&fixture.ctx, &post(&who, "id=5"))), format!("/{TOKEN}/home"));
        let people = body_of(page(&fixture, "/home?v=who"));
        assert_eq!(people.matches("Asks for the code").count(), 2, "Nicola and Serena: {people}");
        // Nobody was asked for yet: there is no keypad, and no key counts.
        assert!(!page(&fixture, "/home?v=code").contains("/code'"));
        assert_eq!(key("d=4"), format!("/{TOKEN}/home?v=who"));

        assert_eq!(location(&respond(&fixture.ctx, &post(&who, "id=2"))), keypad);
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("5"));
        let page_of_keys = body_of(page(&fixture, "/home?v=code"));
        assert!(page_of_keys.contains("<h1>Code for Serena</h1>"), "{page_of_keys}");
        assert!(page_of_keys.contains("Leaving Egon&#39;s profile needs a code."));

        // Four wrong digits: said so, and all of them gone.
        for (at, digit) in ["4", "7", "1"].into_iter().enumerate() {
            assert_eq!(key(&format!("d={digit}")), keypad);
            assert_eq!(typed(), at + 1);
        }
        assert_eq!(key("d=2"), format!("{keypad}&n=wrongcode"));
        let wrong = page(&fixture, "/home?v=code&n=wrongcode");
        assert!(wrong.contains("<b>That was not the code.</b>"), "{wrong}");
        assert_eq!(typed(), 0);
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("5"));
        assert!(page(&fixture, "/home").contains("<span>Egon</span>"));

        // Clear starts again, and what is no digit counts for nothing.
        key("d=4");
        key("d=4");
        assert_eq!(key("x=1"), keypad);
        for body in ["", "d=", "d=a", "d=47", "d=-", "d=%D9%A4"] {
            assert_eq!(key(body), keypad, "{body}");
            assert_eq!(typed(), 0, "{body}");
        }
        // The right code leads to the reader who was asked for.
        for digit in ["4", "7", "1"] {
            key(&format!("d={digit}"));
        }
        assert_eq!(key("d=1"), format!("/{TOKEN}/home"));
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("2"));
        // The last digit tapped twice: the second tap finds a grown-up
        // reading, and ends on their Home like the first.
        assert_eq!(key("d=1"), format!("/{TOKEN}/home"));
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("2"));
        assert!(!page(&fixture, "/home?v=code").contains("/code'"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn digits_typed_before_cancel_are_gone_when_a_child_returns_to_the_keypad() {
        let mut fixture = Fixture::new("child-cancel");
        with_catalog(&mut fixture);
        family(&fixture, Some(CODE), serde_json::json!({}));
        home_cache::choose_reader("5");
        let key = |body: &str| location(&respond(&fixture.ctx, &post(&format!("/{TOKEN}/code"), body)));
        respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), "id=1"));
        // Cancel, the chip, More and the catalog all lead away from it.
        for elsewhere in ["/home", "/home?v=who", "/home?v=more", "/cat"] {
            for digit in ["4", "7", "1"] {
                key(&format!("d={digit}"));
            }
            assert_eq!(page(&fixture, "/home?v=code").matches("<i class='on'></i>").count(), 3);
            page(&fixture, elsewhere);
            let keypad = page(&fixture, "/home?v=code");
            assert!(keypad.contains("<h1>Code for Nicola</h1>"), "{elsewhere}");
            assert!(!keypad.contains("<i class='on'></i>"), "{elsewhere}");
            // The one digit that was missing opens nothing.
            assert_eq!(key("d=1"), format!("/{TOKEN}/home?v=code"), "{elsewhere}");
            assert_eq!(home_cache::chosen_reader().as_deref(), Some("5"), "{elsewhere}");
            key("x=1");
        }
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn the_digits_never_appear_in_an_address_nor_the_code_on_a_page() {
        let fixture = Fixture::new("child-digits");
        family(&fixture, Some("9038"), serde_json::json!({}));
        home_cache::choose_reader("5");
        let mut addresses =
            vec![location(&respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), "id=1")))];
        let mut pages = Vec::new();
        for digit in ["9", "0", "3", "7", "9", "0", "3", "8"] {
            let answer = respond(&fixture.ctx, &post(&format!("/{TOKEN}/code"), &format!("d={digit}")));
            addresses.push(location(&answer));
            pages.push(page(&fixture, "/home?v=code"));
        }
        let keypad = format!("/{TOKEN}/home?v=code");
        let wrong = format!("{keypad}&n=wrongcode");
        let home = format!("/{TOKEN}/home");
        let [once, wrong, home] = [&keypad, &wrong, &home];
        assert_eq!(
            addresses.iter().collect::<Vec<_>>(),
            [once, once, once, once, wrong, once, once, once, home]
        );
        // Two pages with as many digits typed are the same page, whichever
        // digits they were.
        assert_eq!(pages[0], pages[4]);
        assert_eq!(pages[2], pages[6]);
        let digest = home_cache::leave_code_digest("9038");
        assert!(pages.iter().all(|page| !page.contains(&digest) && !page.contains("9038")));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn the_code_route_keeps_the_token_origin_and_type_discipline() {
        let fixture = Fixture::new("child-code-discipline");
        family(&fixture, Some(CODE), serde_json::json!({}));
        home_cache::choose_reader("5");
        respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), "id=1"));
        let code = format!("/{TOKEN}/code");
        for request in [
            post(&format!("/{}/code", "f".repeat(64)), "d=4"),
            replacing(post(&code, "d=4"), "host", "evil.example.test"),
            replacing(post(&code, "d=4"), "origin", "http://evil.example.test"),
            replacing(post(&code, "d=4"), "content-type", "text/plain"),
            get(&format!("{code}?d=4")),
        ] {
            assert_eq!(respond(&fixture.ctx, &request).to_bytes(), not_found_bytes());
        }
        assert!(!page(&fixture, "/home?v=code").contains("<i class='on'></i>"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn another_child_needs_no_code_and_without_one_neither_does_a_grown_up() {
        let fixture = Fixture::new("child-siblings");
        let who = |id: &str| {
            location(&respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), &format!("id={id}"))))
        };
        let home = format!("/{TOKEN}/home");
        family(&fixture, Some(CODE), serde_json::json!({}));
        assert_eq!(who("5"), home);
        assert_eq!(who("6"), home);
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("6"));

        // The code is taken away while it is being asked for.
        assert_eq!(who("1"), format!("{home}?v=code"));
        family(&fixture, None, serde_json::json!({}));
        let key = respond(&fixture.ctx, &post(&format!("/{TOKEN}/code"), "d=4"));
        assert_eq!(location(&key), format!("{home}?v=who"));
        assert!(!page(&fixture, "/home?v=who").contains("Asks for the code"));
        assert_eq!(who("1"), home);
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("1"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_book_a_parent_just_sent_is_not_on_the_childs_home() {
        let mut fixture = Fixture::new("child-sent");
        with_catalog(&mut fixture);
        family(&fixture, None, serde_json::json!({}));
        let send = || {
            // The front has named the book to whoever sends it.
            page(&fixture, "/cat");
            let sent = respond(&fixture.ctx, &post(&format!("/{TOKEN}/send"), &cat_form(CAT_BOOK)));
            assert_eq!(location(&sent), format!("/{TOKEN}/cat?k=book:{CAT_BOOK}&n=sent"));
        };
        let title = "Cartographer";
        send();
        assert!(page(&fixture, "/home?v=more").contains(title));
        home_cache::choose_reader("5");
        assert!(page(&fixture, "/home").contains("<h1>No books yet</h1>"));
        assert!(!page(&fixture, "/home?v=more").contains(title));
        assert!(!page(&fixture, "/cat").contains("on the way</b>"));
        // What he sends himself is on its way to him.
        send();
        assert!(page(&fixture, "/home").contains("<h1>On the way</h1>"));
        assert!(page(&fixture, "/home?v=more").contains(title));
        assert!(page(&fixture, "/cat").contains("<b>1 on the way</b>"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_childs_profile_knows_no_link_of_the_owner_in_either_window() {
        let x = FakeX::with_browser();
        let mut fixture = full_fixture("child-links", &x);
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Maps", "https://maps.example/"),
            site(2, "Notes", "https://notes.example/"),
        ];
        family(&fixture, None, serde_json::json!({}));
        let at = |path: &str| respond(&fixture.ctx, &get(&format!("/{TOKEN}{path}")));
        assert_eq!(at("/site/2").status, 200);
        assert_eq!(location(&at("/out?l=1")), "https://maps.example/");

        home_cache::choose_reader("5");
        for path in ["/site/1", "/site/3", "/out?l=1", "/out?l=2"] {
            page(&fixture, "/home");
            assert_eq!(at(path).to_bytes(), not_found_bytes(), "{path}");
            assert_eq!(x.shown(), Some(screen::Bars::Stock), "{path}");
        }
        // The icon of the site leads to the child's own Home.
        let icon = || respond(&fixture.ctx, &post(&format!("/{TOKEN}/opening"), "l=2"));
        assert_eq!(icon().status, 204);
        assert_eq!(fixture.ctx.bars.expected(), Some(Target::Home));
        assert_eq!(location(&at("/site/2")), format!("/{TOKEN}/home"));
        page(&fixture, "/home");
        assert_eq!(x.shown(), Some(screen::Bars::None));
        let unknown = respond(&fixture.ctx, &post(&format!("/{TOKEN}/opening"), "l=1"));
        assert_eq!(unknown.to_bytes(), not_found_bytes());
        for frame in ["full", "stock"] {
            let more = body_of(page(&fixture, "/home?v=more"));
            assert_eq!(more.contains("class='fh'"), frame == "full");
            assert!(!more.contains("<b>Links</b>"), "{more}");
            assert!(!more.contains("/site/") && !more.contains("/out") && !more.contains("example"), "{more}");
            fixture.config().fullscreen = false;
        }
        let stock = respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/2")));
        assert_eq!(location(&stock), format!("/{TOKEN}/home"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_switch_to_or_from_a_child_is_stored_at_once() {
        let fixture = Fixture::new("child-wake");
        family(&fixture, None, serde_json::json!({}));
        assert!(!fixture.ctx.config.positions);
        for id in ["5", "1"] {
            respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), &format!("id={id}")));
            assert!(signals::take_wake(), "{id}");
        }
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn without_a_child_among_the_readers_every_page_is_byte_for_byte_the_same() {
        let mut fixture = Fixture::new("no-child");
        fixture.config().home_links = vec![HomeLink::plain(1, "Notes", "https://notes.example/")];
        fixture.book("n1", "n1.azw3");
        fixture.book("s1", "s1.azw3");
        fixture.book("sh", "sh.azw3");
        let paths = [
            "/home",
            "/home?v=lib",
            "/home?v=lib&t=2",
            "/home?v=lib&t=all&s=title",
            "/home?v=who",
            // Neither the keypad nor its answer is there without a child.
            "/home?v=code",
            "/home?n=wrongcode",
        ];
        let pages = |fixture: &Fixture| -> Vec<String> {
            let mut pages: Vec<String> = paths.iter().map(|path| page(fixture, path)).collect();
            let switched = respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), "id=2"));
            assert_eq!(location(&switched), format!("/{TOKEN}/home"));
            let code = respond(&fixture.ctx, &post(&format!("/{TOKEN}/code"), "d=4"));
            assert_eq!(code.to_bytes(), not_found_bytes());
            pages.extend(paths.iter().map(|path| page(fixture, path)));
            home_cache::forget_chosen_reader();
            pages
        };
        cache_with(
            &fixture,
            &NICOLA_AND_SERENA,
            &[("n1", Some("1")), ("s1", Some("2")), ("sh", None)],
        );
        let before = pages(&fixture);
        assert_eq!(before[5], before[0]);
        assert_eq!(before[6], before[0]);
        // The same Kindle after a pass against a server that knows children,
        // has none, and still holds a code.
        let file = home_cache::dir(&fixture.ctx.config).join("library.json");
        let mut library: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        library["leave_code"] = serde_json::json!(home_cache::leave_code_digest(CODE));
        for reader in library["readers"].as_array_mut().unwrap() {
            reader["child"] = serde_json::json!(false);
        }
        for (_, book) in library["books"].as_object_mut().unwrap() {
            book["children"] = serde_json::json!([]);
        }
        fs::write(&file, library.to_string()).unwrap();
        assert_eq!(pages(&fixture), before);
    }

    // ---- reader positions ----

    const NICOLA_SERENA_AND_MARTA: [(&str, &str); 3] =
        [("1", "Nicola"), ("2", "Serena"), ("3", "Marta")];

    /// Writes the cache: these readers (the first one the default) and
    /// `books`, an object of entries as `library.json` keeps them (each is
    /// given a title).
    fn cache_of(fixture: &Fixture, readers: &[(&str, &str)], mut books: serde_json::Value) {
        let cache = home_cache::dir(&fixture.ctx.config);
        fs::create_dir_all(&cache).unwrap();
        for (id, entry) in books.as_object_mut().unwrap() {
            entry["title"] = serde_json::json!(format!("Title {id}"));
        }
        let library = serde_json::json!({
            "version": 1,
            "books": books,
            "readers": readers
                .iter()
                .map(|(id, name)| serde_json::json!({"id": id, "name": name}))
                .collect::<Vec<_>>(),
            "default_reader": readers[0].0,
        });
        fs::write(cache.join("library.json"), library.to_string()).unwrap();
    }

    /// A sidecar in `dir` (the live `<stem>.sdr`, or a reader's directory
    /// put aside) whose newest content was written at `mtime`.
    fn sidecar(dir: &Path, mtime: u64) {
        fs::create_dir_all(dir).unwrap();
        let file = fs::File::create(dir.join("book.azw3f")).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(mtime))
            .unwrap();
    }

    /// The live sidecar of a book of the fixture.
    fn live(fixture: &Fixture, name: &str) -> PathBuf {
        sdr::sdr_dir_for(&fixture.ctx.config.document_dir.join(name))
    }

    /// The directory `reader`'s sidecar of `book` is put aside in.
    fn aside(fixture: &Fixture, book: &str, reader: &str) -> PathBuf {
        positions::stash_dir(&fixture.ctx.config, book, reader).unwrap()
    }

    /// Says that `holder` holds the live sidecar of `book`.
    fn held_by(fixture: &Fixture, book: &str, holder: &str) {
        let dir = positions::book_dir(&fixture.ctx.config, book).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(positions::SLOT_FILE),
            serde_json::json!({"version": 1, "holder": holder}).to_string(),
        )
        .unwrap();
    }

    /// A fixture with reader positions switched on.
    fn positions_fixture(tag: &str) -> Fixture {
        let mut fixture = Fixture::new(tag);
        fixture.config().positions = true;
        fixture
    }

    /// The place each reader has in `book`, as the pages are given it:
    /// `(reader, percent, last read)`.
    fn places_in(fixture: &Fixture, book: &str) -> Vec<(String, Option<f64>, Option<u64>)> {
        let library = home_cache::load(&fixture.ctx.config);
        let people = people_of(&library);
        let gate = fixture.ctx.gate().err();
        let model = build_model(&fixture.ctx, &library, people, Ask::home(), gate, Frame::Stock);
        let book = model.books.iter().find(|view| view.id == book).unwrap();
        book.places
            .clone()
            .expect("reader positions are in force")
            .into_iter()
            .map(|place| (place.reader, place.progress, place.last_read))
            .collect()
    }

    fn own(reader: &str, percent: Option<f64>, last_read: Option<u64>) -> (String, Option<f64>, Option<u64>) {
        (reader.to_string(), percent, last_read)
    }

    #[test]
    fn a_readers_own_is_what_the_server_holds_of_them_and_their_bookmark_on_this_kindle() {
        let fixture = positions_fixture("own-entry");
        fixture.book("b", "b.azw3");
        cache_of(
            &fixture,
            &NICOLA_SERENA_AND_MARTA,
            serde_json::json!({"b": {
                "reader": "1", "progress_percent": 40.0, "last_read_at": 1000,
                "readers": {
                    "1": {"progress_percent": 40.0, "last_read_at": 1000},
                    "2": {"progress_percent": 12.5, "last_read_at": 2000}
                }
            }}),
        );
        // Nothing local: each reader's own from the server; Marta, of whom
        // it holds nothing, has no place in Nicola's book.
        let from_server = vec![own("1", Some(40.0), Some(1000)), own("2", Some(12.5), Some(2000))];
        assert_eq!(places_in(&fixture, "b"), from_server);

        // The live sidecar of a book nobody holds is its owner's.
        sidecar(&live(&fixture, "b.azw3"), 1500);
        assert_eq!(
            places_in(&fixture, "b"),
            [own("1", Some(40.0), Some(1500)), own("2", Some(12.5), Some(2000))]
        );

        // Serena holds the book and has read since the last sync; Nicola's
        // sidecar is put aside, newer than what the server has of him too.
        held_by(&fixture, "b", "2");
        sidecar(&live(&fixture, "b.azw3"), 5000);
        sidecar(&aside(&fixture, "b", "1"), 3000);
        assert_eq!(
            places_in(&fixture, "b"),
            [own("1", Some(40.0), Some(3000)), own("2", Some(12.5), Some(5000))]
        );

        // Bookmarks older than the server's last read change nothing: the
        // book was read elsewhere since.
        sidecar(&live(&fixture, "b.azw3"), 1900);
        sidecar(&aside(&fixture, "b", "1"), 900);
        assert_eq!(places_in(&fixture, "b"), from_server);
    }

    #[test]
    fn a_reader_the_server_holds_nothing_of_has_the_books_one_value_only_when_it_is_theirs() {
        let fixture = positions_fixture("own-fallback");
        for id in ["mine", "shared", "held", "lent", "new"] {
            fixture.book(id, &format!("{id}.azw3"));
        }
        let one_value = serde_json::json!({"progress_percent": 25.0, "last_read_at": 800});
        let mut owned = one_value.clone();
        owned["reader"] = serde_json::json!("1");
        cache_of(
            &fixture,
            &NICOLA_SERENA_AND_MARTA,
            serde_json::json!({
                "mine": owned, "shared": one_value, "held": one_value, "lent": owned,
                "new": {"reader": "1"}
            }),
        );

        // Nicola's book, nobody holds it: the book's value and its live
        // sidecar are his, and the book is new to everybody else.
        sidecar(&live(&fixture, "mine.azw3"), 4000);
        assert_eq!(places_in(&fixture, "mine"), [own("1", Some(25.0), Some(4000))]);

        // A shared book nobody holds: the one value is everybody's.
        sidecar(&live(&fixture, "shared.azw3"), 900);
        assert_eq!(
            places_in(&fixture, "shared"),
            [
                own("1", Some(25.0), Some(900)),
                own("2", Some(25.0), Some(900)),
                own("3", Some(25.0), Some(900))
            ]
        );

        // A shared book Serena holds: what the server has is not known to be
        // anybody's, so she has her bookmark and no number, and the others
        // have nothing.
        held_by(&fixture, "held", "2");
        sidecar(&live(&fixture, "held.azw3"), 900);
        assert_eq!(places_in(&fixture, "held"), [own("2", None, Some(900))]);

        // Nicola's book in Serena's hands, his sidecar put aside: the one
        // value stays his, the live sidecar is hers.
        held_by(&fixture, "lent", "2");
        sidecar(&live(&fixture, "lent.azw3"), 5000);
        sidecar(&aside(&fixture, "lent", "1"), 700);
        sidecar(&aside(&fixture, "lent", "3"), 600);
        assert_eq!(
            places_in(&fixture, "lent"),
            [
                own("1", Some(25.0), Some(800)),
                own("2", None, Some(5000)),
                own("3", None, Some(600))
            ]
        );

        // A book nobody has opened: no reader has a place in it.
        assert_eq!(places_in(&fixture, "new"), []);
    }

    #[test]
    fn a_started_book_is_on_its_readers_pages_with_their_percent_and_the_owners_keep_the_owners() {
        let mut fixture = positions_fixture("started");
        let calls = with_catalog(&mut fixture);
        fixture.book(CAT_BOOK, "winter.azw3");
        fixture.book("s1", "s1.azw3");
        cache_of(
            &fixture,
            &NICOLA_SERENA_AND_MARTA,
            serde_json::json!({
                CAT_BOOK: {
                    "reader": "1", "progress_percent": 35.0,
                    "readers": {"1": {"progress_percent": 35.0}, "2": {"progress_percent": 12.0}}
                },
                "s1": {"reader": "2"}
            }),
        );
        let who = format!("/{TOKEN}/who");
        let title = format!("Title {CAT_BOOK}");
        let body = |page: String| page.split("</head>").nth(1).unwrap().to_string();
        let book_page = format!("/cat?k=book:{CAT_BOOK}");

        // Nicola, the owner: his 35% on Home, in every tab and on the book's
        // page, and his name on no cover of his own shelf.
        for path in ["/home", "/home?v=lib", "/home?v=lib&t=all", book_page.as_str()] {
            let page = body(page(&fixture, path));
            assert!(page.contains("35%") && !page.contains("12%"), "{path} {page}");
            assert_eq!(page.contains("class='ob'"), path.ends_with("t=all"), "{path}");
        }

        // Serena: his book is on her Home and in her tab, under his name,
        // at her 12%.
        respond(&fixture.ctx, &post(&who, "id=2"));
        let home = body(page(&fixture, "/home"));
        assert!(home.contains(&title) && home.contains("Title s1"), "{home}");
        assert!(home.contains("<b>12%</b>") && !home.contains("35%"), "{home}");
        assert!(home.contains("<em class='ob'>Nicola</em>"), "{home}");
        let tab = body(page(&fixture, "/home?v=lib"));
        assert!(tab.contains("<span>Serena</span><u>2</u>"), "{tab}");
        assert!(tab.contains("<b>12%</b>") && !tab.contains("35%"), "{tab}");
        assert!(tab.contains("<em class='ob'>Nicola</em>"), "{tab}");
        let book = body(page(&fixture, &book_page));
        assert!(book.contains(" \u{b7} 12% read") && !book.contains("35%"), "{book}");
        // The catalog was asked as each reader; neither answer is the other's.
        assert!(calls.gets.lock().unwrap().iter().any(|path| path.ends_with("&u=2")));

        // People: each card its reader's own. Marta has started nothing of
        // anybody's, and her Home is the empty page.
        let people = body(page(&fixture, "/home?v=who"));
        assert!(people.contains(&format!("<b>{title}</b> \u{b7} 35%</span>")), "{people}");
        assert!(people.contains(&format!(
            "<b>{title}</b> \u{b7} 12% \u{b7} Nicola&#39;s book</span><span class='ps'>1 book</span>"
        )), "{people}");
        assert!(people.contains("<span class='ps'>No books here yet</span>"), "{people}");
        respond(&fixture.ctx, &post(&who, "id=3"));
        let home = body(page(&fixture, "/home"));
        assert!(home.contains("<h1>No books for Marta yet</h1>"), "{home}");
        assert!(!home.contains("12%") && !home.contains("35%"));
        // She opens Nicola's book: her bookmark is on this Kindle, and the
        // book is on her Home before the server knows.
        sidecar(&aside(&fixture, CAT_BOOK, "3"), u64::try_from(unix_now()).unwrap());
        let home = body(page(&fixture, "/home"));
        assert!(home.contains(&title) && home.contains("read today"), "{home}");
        assert!(home.contains("<em class='ob'>Nicola</em>"), "{home}");
        assert!(!home.contains("12%") && !home.contains("35%"));
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn while_reader_positions_are_not_in_force_what_is_known_of_each_reader_changes_no_page() {
        let mut fixture = Fixture::new("positions-off");
        fixture.book("n1", "n1.azw3");
        fixture.book("s1", "s1.azw3");
        fixture.book("sh", "sh.azw3");
        sidecar(&live(&fixture, "n1.azw3"), 1_766_000_000);
        let plain = serde_json::json!({
            "n1": {"reader": "1", "progress_percent": 35.0, "last_read_at": 1_766_100_000},
            "s1": {"reader": "2"},
            "sh": {"progress_percent": 8.0}
        });
        // The same library after a pass against a server that says each
        // reader's own, on a Kindle that has bookmarks put aside.
        let mut rich = plain.clone();
        rich["n1"]["readers"] = serde_json::json!({
            "1": {"progress_percent": 35.0, "last_read_at": 1_766_100_000},
            "2": {"progress_percent": 12.0, "last_read_at": 1_766_200_000}
        });
        rich["sh"]["readers"] = serde_json::json!({"2": {"progress_percent": 90.0}});
        let paths = [
            "/home",
            "/home?v=lib",
            "/home?v=lib&t=2",
            "/home?v=lib&t=all&s=title",
            "/home?v=who",
        ];
        let pages = |fixture: &Fixture, readers: &[(&str, &str)], books: &serde_json::Value| {
            cache_of(fixture, readers, books.clone());
            let mut pages: Vec<String> = paths.iter().map(|path| page(fixture, path)).collect();
            respond(&fixture.ctx, &post(&format!("/{TOKEN}/who"), "id=2"));
            pages.extend(paths.iter().map(|path| page(fixture, path)));
            home_cache::forget_chosen_reader();
            pages
        };
        // What 0.6.1 draws: the switch off, nothing of each reader anywhere.
        let before = pages(&fixture, &NICOLA_AND_SERENA, &plain);
        let alone = pages(&fixture, &[("1", "Nicola")], &plain);
        held_by(&fixture, "n1", "2");
        sidecar(&aside(&fixture, "n1", "1"), 1_766_300_000);
        sidecar(&aside(&fixture, "sh", "2"), 1_766_150_000);

        // Switched off.
        assert_eq!(pages(&fixture, &NICOLA_AND_SERENA, &rich), before);
        // Switched on with one reader: there are no reader profiles.
        fixture.config().positions = true;
        assert_eq!(pages(&fixture, &[("1", "Nicola")], &rich), alone);
        // Switched on, but books cannot be opened from Folio Home.
        fixture.config().lipc = false;
        let read_only = pages(&fixture, &NICOLA_AND_SERENA, &plain);
        assert_eq!(pages(&fixture, &NICOLA_AND_SERENA, &rich), read_only);
        assert_ne!(read_only, before);
        // In force, the same files make other pages: Serena has her own 12%.
        fixture.config().lipc = true;
        let on = pages(&fixture, &NICOLA_AND_SERENA, &rich);
        assert_ne!(on, before);
        assert!(on[5].contains("<b>12%</b>") && !before[5].contains("12%"));
    }

    #[test]
    fn the_status_says_who_the_readers_are() {
        let fixture = Fixture::new("readers-text");
        let line = |fixture: &Fixture| {
            status_lines(&fixture.ctx.config)
                .into_iter()
                .find(|line| line.starts_with("readers:"))
                .unwrap()
        };
        assert_eq!(
            line(&fixture),
            "readers:       none (reader profiles off: the pages are the 0.5.0 pages)"
        );
        cache_with(&fixture, &[("1", "Nicola")], &[]);
        assert_eq!(
            line(&fixture),
            "readers:       fewer than two (People needs two: the pages are the 0.5.0 pages)"
        );
        cache_with(&fixture, &[("2", "Serena"), ("1", "Nicola")], &[]);
        assert_eq!(
            line(&fixture),
            "readers:       2 (Serena, Nicola); Home was Serena's at the last sync"
        );
    }

    // ---- reader positions ----

    use std::collections::BTreeMap;
    use std::time::SystemTime;

    /// The sidecar beside `book` as the reader left it `age` seconds ago,
    /// with `whose` in its bytes.
    fn live_sidecar(book: &Path, whose: &str, age: u64) -> PathBuf {
        let dir = sdr::sdr_dir_for(book);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Wharf.azw3f");
        fs::write(&file, whose).unwrap();
        let when = SystemTime::now() - Duration::from_secs(age);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(when)
            .unwrap();
        dir
    }

    fn sidecar_of(dir: &Path) -> Option<String> {
        fs::read_to_string(dir.join("Wharf.azw3f")).ok()
    }

    /// Everything under `root`: relative path -> (bytes of a file, mtime).
    fn tree(root: &Path) -> BTreeMap<String, (Option<Vec<u8>>, SystemTime)> {
        fn walk(
            root: &Path,
            dir: &Path,
            out: &mut BTreeMap<String, (Option<Vec<u8>>, SystemTime)>,
        ) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let bytes = meta.is_file().then(|| fs::read(&path).unwrap());
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(name, (bytes, meta.modified().unwrap()));
                if meta.is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    /// Nicola's book `n1` with the sidecar he left an hour ago, on a Kindle
    /// with Nicola (the default reader) and Serena. Returns the book.
    fn nicolas_book(fixture: &mut Fixture, positions: bool) -> PathBuf {
        fixture.config().positions = positions;
        let book = fixture.book("n1", "Wharf.azw3");
        live_sidecar(&book, "Nicola", 3600);
        cache_with(fixture, &NICOLA_AND_SERENA, &[("n1", Some("1"))]);
        book
    }

    fn slot_text(fixture: &Fixture) -> String {
        fs::read_to_string(positions::slot_file(&fixture.ctx.config, "n1").unwrap()).unwrap()
    }

    #[test]
    fn with_reader_positions_off_or_not_in_force_an_open_moves_nothing_and_writes_nothing() {
        let mut fixture = Fixture::new("pos-off");
        let book = nicolas_book(&mut fixture, false);
        let lock = fixture.root.with_extension("sdr-lock");

        // Switched off (the default), People on, Serena opens Nicola's book.
        home_cache::choose_reader("2");
        let before = (tree(&fixture.root), spawns());
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!((tree(&fixture.root), spawns()), (before.0.clone(), before.1 + 1));
        assert!(!lock.exists(), "not even the sidecar lock is taken");

        // Switched on, but with one reader there are no reader profiles.
        fixture.config().positions = true;
        cache_with(&fixture, &[("1", "Nicola")], &[("n1", Some("1"))]);
        let before = (tree(&fixture.root), spawns());
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!((tree(&fixture.root), spawns()), (before.0.clone(), before.1 + 1));
        assert!(!lock.exists());
        assert_eq!(sidecar_of(&sdr::sdr_dir_for(&book)).as_deref(), Some("Nicola"));
        assert!(!signals::wake_pending());
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn opening_a_book_another_reader_holds_swaps_the_sidecars_opens_it_and_wakes_the_sync_loop() {
        let mut fixture = Fixture::new("pos-swap");
        let book = nicolas_book(&mut fixture, true);
        let live = sdr::sdr_dir_for(&book);

        // Serena opens Nicola's book for the first time.
        home_cache::choose_reader("2");
        let before = spawns();
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!(spawns(), before + 1, "the book is opened, once");
        assert!(!live.exists(), "she starts at the beginning");
        assert_eq!(sidecar_of(&aside(&fixture, "n1", "1")).as_deref(), Some("Nicola"));
        assert_eq!(
            slot_text(&fixture),
            r#"{"version":1,"holder":"2","first":"1","stems":{"1":"Wharf"}}"#
        );
        // The sidecar just put aside is to reach the server now.
        assert!(signals::take_wake());

        // She reads; then Nicola opens it and is back on his page.
        live_sidecar(&book, "Serena", 3600);
        home_cache::choose_reader("1");
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!(sidecar_of(&live).as_deref(), Some("Nicola"));
        assert_eq!(sidecar_of(&aside(&fixture, "n1", "2")).as_deref(), Some("Serena"));
        assert!(!aside(&fixture, "n1", "1").exists());
        assert!(signals::take_wake());

        // Opening it again as its holder moves nothing and wakes nobody.
        let settled = tree(&fixture.root);
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!(tree(&fixture.root), settled);
        assert!(!signals::wake_pending());
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_book_a_pass_is_replacing_does_not_open_whoever_holds_it_and_whatever_is_switched_on() {
        for (case, positions) in [("no-positions", false), ("its-holder", true)] {
            let mut fixture = Fixture::new(&format!("replaced-{case}"));
            nicolas_book(&mut fixture, positions);
            if positions {
                // His already: the swap has nothing to do and asks nobody.
                assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
            }
            let before = spawns();
            let mark = crate::sync::mark_in_test("n1");
            let target = location(&open(&fixture, "n1"));
            assert_eq!(target, format!("/{TOKEN}/home?v=home&p=2&n=updating"), "{case}");
            assert_opened_nothing(before);
            let said = page(&fixture, "/home?n=updating");
            assert!(said.contains("<b>This book is being updated.</b>"), "{said}");
            drop(mark);
            assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"), "{case}");
        }
    }

    #[test]
    fn a_book_whose_replacement_was_cut_short_opens_once_its_places_are_put_right() {
        let mut fixture = Fixture::new("replaced-cut");
        nicolas_book(&mut fixture, false);
        let kept = positions::book_dir(&fixture.ctx.config, "n1").unwrap();
        fs::create_dir_all(&kept).unwrap();
        let record = kept.join("places.json");
        let plan = format!(
            r#"{{"version":1,"moving":{{"book":"Wharf.azw3","to":"{}","files":[]}}}}"#,
            "0".repeat(64)
        );
        fs::write(&record, plan).unwrap();

        // It cannot be done while the reader application is in front.
        fixture.ctx.swap.foreground = Some(Arc::new(|| Some(lipc::APP_READER.to_string())));
        let before = spawns();
        let target = location(&open(&fixture, "n1"));
        assert_eq!(target, format!("/{TOKEN}/home?v=home&p=2&n=updating"));
        assert_opened_nothing(before);
        // Nor while another kindled is at work.
        fixture.ctx.swap = swap_options(&fixture.root);
        let other = lock::acquire(&fixture.ctx.swap.pass_lock_paths);
        assert!(matches!(other, lock::PassLock::Held(_)));
        let target = location(&open(&fixture, "n1"));
        assert_eq!(target, format!("/{TOKEN}/home?v=home&p=2&n=updating"));
        drop(other);

        // The next tap does it and opens the book, also one of before.
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert!(!fs::read_to_string(&record).unwrap().contains("moving"));
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
    }

    #[test]
    fn the_owner_opening_their_own_book_first_writes_its_slot_and_nothing_else() {
        let mut fixture = Fixture::new("pos-owner");
        nicolas_book(&mut fixture, true);
        let documents = tree(&fixture.ctx.config.document_dir);

        // Nobody chose: Home is Nicola's, the default reader's.
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!(tree(&fixture.ctx.config.document_dir), documents);
        assert_eq!(slot_text(&fixture), r#"{"version":1,"holder":"1","first":"1"}"#);
        assert!(!signals::wake_pending(), "nothing was put aside");
    }

    #[test]
    fn a_book_whose_sidecar_cannot_be_swapped_is_not_opened_and_the_page_says_why() {
        let mut fixture = Fixture::new("pos-refuse");
        let book = nicolas_book(&mut fixture, true);
        let live = sdr::sdr_dir_for(&book);
        let pause = guard::pause_file(&fixture.ctx.config);
        home_cache::choose_reader("2");

        // (what stands in the way, the notice of the redirect)
        for (obstacle, notice) in [
            ("the reader is in front", "saving"),
            ("the sidecar was written a second ago", "saving"),
            ("a pass holds the sidecar lock", "saving"),
            ("a PAUSE file appears while the request runs", "paused"),
            ("appmgrd does not answer", "noswap"),
        ] {
            fixture.ctx.swap = swap_options(&fixture.root);
            live_sidecar(&book, "Nicola", 3600);
            let mut held = None;
            match obstacle {
                "the reader is in front" => {
                    fixture.ctx.swap.foreground =
                        Some(Arc::new(|| Some(lipc::APP_READER.to_string())));
                }
                "the sidecar was written a second ago" => {
                    live_sidecar(&book, "Nicola", 1);
                    fixture.ctx.swap.rest_wait = Duration::ZERO;
                }
                "a pass holds the sidecar lock" => {
                    fixture.ctx.swap.lock_wait = Duration::from_millis(100);
                    held = Some(lock::acquire_sdr(&fixture.ctx.swap.lock_paths, Duration::ZERO));
                    assert!(matches!(held, Some(lock::SdrLock::Held(_))));
                }
                "a PAUSE file appears while the request runs" => {
                    // The gate was open when the request came in; appmgrd is
                    // asked after it, and by then the file is there.
                    let pause = pause.clone();
                    fixture.ctx.swap.foreground = Some(Arc::new(move || {
                        fs::write(&pause, b"").unwrap();
                        Some(lipc::APP_BROWSER.to_string())
                    }));
                }
                _ => fixture.ctx.swap.foreground = Some(Arc::new(|| None)),
            }
            let documents = tree(&fixture.ctx.config.document_dir);
            let before = spawns();

            let target = location(&open(&fixture, "n1"));
            assert_eq!(target, format!("/{TOKEN}/home?v=home&p=2&n={notice}"), "{obstacle}");
            assert_opened_nothing(before);
            assert_eq!(tree(&fixture.ctx.config.document_dir), documents, "{obstacle}");
            assert!(!positions::root(&fixture.ctx.config).exists(), "{obstacle}");
            assert_eq!(sidecar_of(&live).as_deref(), Some("Nicola"), "{obstacle}");
            assert!(!signals::wake_pending(), "{obstacle}");
            drop(held);
            let _ = fs::remove_file(&pause);
        }

        // The two answers of their own, in the band of the page.
        let saving = page(&fixture, "/home?n=saving");
        assert!(saving.contains("<b>The bookmark of this book is still being saved.</b>"), "{saving}");
        assert!(saving.contains("Try again in a moment."));
        let failed = page(&fixture, "/home?n=noswap");
        assert!(failed.contains("<b>Your bookmark of this book could not be put in place.</b>"));
        assert!(failed.contains("The book was not opened."));

        // With nothing in the way the same tap opens the book.
        fixture.ctx.swap = swap_options(&fixture.root);
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!(sidecar_of(&aside(&fixture, "n1", "1")).as_deref(), Some("Nicola"));
        signals::take_wake();
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn the_status_says_whether_reader_positions_are_in_force_and_counts_the_books_with_several_bookmarks() {
        let mut fixture = Fixture::new("pos-status");
        let line = |fixture: &Fixture| {
            status_lines(&fixture.ctx.config)
                .into_iter()
                .find(|line| line.starts_with("positions:"))
                .unwrap()
        };
        assert_eq!(line(&fixture), "positions:     off (POSITIONS=0)");
        assert_eq!(positions_text(&fixture.ctx.config), (false, "off (POSITIONS=0)".into()));

        let book = nicolas_book(&mut fixture, true);
        assert_eq!(
            line(&fixture),
            "positions:     in force; 0 book(s) with more than one bookmark"
        );
        // Serena opens Nicola's book and reads: two bookmarks in it.
        home_cache::choose_reader("2");
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        live_sidecar(&book, "Serena", 3600);
        assert_eq!(
            line(&fixture),
            "positions:     in force; 1 book(s) with more than one bookmark"
        );

        // One reader: on, and not in force. What is put aside stays counted.
        cache_with(&fixture, &[("1", "Nicola")], &[("n1", Some("1"))]);
        assert_eq!(
            line(&fixture),
            "positions:     on but not in force: needs two readers (reader profiles); \
             1 book(s) with more than one bookmark"
        );
        // Without LIPC (or HOME) the switch can do nothing: a warning.
        fixture.config().lipc = false;
        let (warn, text) = positions_text(&fixture.ctx.config);
        assert!(warn && text.starts_with("inactive: needs HOME=1 and LIPC=1"), "{text}");
        signals::take_wake();
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn the_status_counts_the_books_whose_slot_file_this_kindled_cannot_read() {
        let mut fixture = Fixture::new("pos-status-unreadable");
        let line = |fixture: &Fixture| {
            status_lines(&fixture.ctx.config)
                .into_iter()
                .find(|line| line.starts_with("positions:"))
                .unwrap()
        };
        nicolas_book(&mut fixture, true);
        held_by(&fixture, "n1", "1");
        assert_eq!(
            line(&fixture),
            "positions:     in force; 0 book(s) with more than one bookmark"
        );
        // Two more books: one whose slot a later kindled wrote, one whose
        // slot is not a file.
        let later = positions::book_dir(&fixture.ctx.config, "later").unwrap();
        fs::create_dir_all(&later).unwrap();
        fs::write(later.join(positions::SLOT_FILE), r#"{"version":2,"holder":"1"}"#).unwrap();
        let odd = positions::book_dir(&fixture.ctx.config, "odd").unwrap();
        fs::create_dir_all(odd.join(positions::SLOT_FILE)).unwrap();
        assert_eq!(
            line(&fixture),
            "positions:     in force; 0 book(s) with more than one bookmark; 2 book(s) whose \
             slot file this kindled cannot read (kindled doctor names them)"
        );
        // They are there, and in the way, whatever the switch says now.
        fixture.config().positions = false;
        assert_eq!(
            line(&fixture),
            "positions:     off (POSITIONS=0); 2 book(s) whose slot file this kindled cannot \
             read (kindled doctor names them)"
        );
    }

    #[test]
    fn the_live_sidecar_of_a_shared_book_nobody_holds_counts_only_for_readers_without_a_place_of_their_own() {
        let fixture = positions_fixture("own-shared-live");
        fixture.book("shared", "shared.azw3");
        // The server holds a place of Serena's own in the shared book, read
        // on another Kindle, and the book's one value.
        cache_of(
            &fixture,
            &NICOLA_SERENA_AND_MARTA,
            serde_json::json!({"shared": {
                "progress_percent": 25.0, "last_read_at": 800,
                "readers": {"2": {"progress_percent": 60.0, "last_read_at": 2000}}
            }}),
        );
        // Somebody read it here since, from the Kindle's own library: that
        // is not known to be her, so her place stays the server's; for the
        // two without a place of their own it is the book's one bookmark.
        sidecar(&live(&fixture, "shared.azw3"), 5000);
        assert_eq!(
            places_in(&fixture, "shared"),
            [
                own("1", Some(25.0), Some(5000)),
                own("2", Some(60.0), Some(2000)),
                own("3", Some(25.0), Some(5000))
            ]
        );
    }

    #[test]
    fn choosing_a_reader_wakes_the_sync_loop_while_reader_positions_are_in_force() {
        let mut fixture = positions_fixture("who-wake");
        fixture.book("n1", "n1.azw3");
        cache_with(&fixture, &NICOLA_AND_SERENA, &[("n1", Some("1"))]);
        let who = format!("/{TOKEN}/who");

        // The choice decides whose bookmark the next open moves: a pass
        // stores it now, not at the next scheduled one.
        respond(&fixture.ctx, &post(&who, "id=2"));
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("2"));
        assert!(signals::take_wake());
        // Choosing the reader who is chosen already has nothing to store,
        // and neither has a choice that was refused.
        respond(&fixture.ctx, &post(&who, "id=2"));
        respond(&fixture.ctx, &post(&who, "id=9"));
        assert!(!signals::wake_pending());

        // Without reader positions the choice waits for the next pass, as
        // it did in 0.6.1.
        fixture.config().positions = false;
        respond(&fixture.ctx, &post(&who, "id=1"));
        assert_eq!(home_cache::chosen_reader().as_deref(), Some("1"));
        assert!(!signals::wake_pending());
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_swap_that_fails_at_its_second_step_puts_the_holders_sidecar_back_and_opens_nothing() {
        // Root moves a directory whatever its mode says.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let mut fixture = Fixture::new("pos-half");
        let book = nicolas_book(&mut fixture, true);
        let live = sdr::sdr_dir_for(&book);
        // Nicola holds his book; Serena read it before and her sidecar is
        // put aside.
        let slot = r#"{"version":1,"holder":"1","first":"1","stems":{"2":"Wharf"}}"#;
        let serenas = aside(&fixture, "n1", "2");
        fs::create_dir_all(&serenas).unwrap();
        fs::write(serenas.join("Wharf.azw3f"), "Serena").unwrap();
        fs::write(positions::slot_file(&fixture.ctx.config, "n1").unwrap(), slot).unwrap();
        // A directory that may not be written to cannot be moved to another
        // parent: Nicola's sidecar goes aside, hers cannot come back.
        let mode = |mode| fs::set_permissions(&serenas, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o555);
        home_cache::choose_reader("2");
        let before = spawns();

        let target = location(&open(&fixture, "n1"));
        mode(0o755);
        assert_eq!(target, format!("/{TOKEN}/home?v=home&p=2&n=noswap"));
        assert_opened_nothing(before);
        // As before the tap: his sidecar live, hers aside, the slot his and
        // without a swap in it.
        assert_eq!(sidecar_of(&live).as_deref(), Some("Nicola"));
        assert_eq!(sidecar_of(&serenas).as_deref(), Some("Serena"));
        assert!(!aside(&fixture, "n1", "1").exists());
        assert_eq!(slot_text(&fixture), slot);
        assert!(!signals::wake_pending());

        // With the obstacle gone the same tap opens the book on her page.
        assert_eq!(location(&open(&fixture, "n1")), format!("/{TOKEN}/home"));
        assert_eq!(sidecar_of(&live).as_deref(), Some("Serena"));
        signals::take_wake();
        home_cache::forget_chosen_reader();
    }

    // ---- the website's page ----

    use crate::krds::{self, samples};

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// A Kindle with Nicola's Wharf on it, his sidecar beside it, and Serena
    /// using it. She left the book at byte 12,000 of 100,000 a day before the
    /// website's page, ten minutes ago.
    struct Website {
        fixture: Fixture,
        book: PathBuf,
        /// When she was on the website's page.
        at: i64,
    }

    impl Website {
        fn new(tag: &str) -> Website {
            let mut fixture = Fixture::new(tag);
            let book = nicolas_book(&mut fixture, true);
            let config = fixture.config();
            config.resume = true;
            // Nothing listens there: a request ends at once, and the page of
            // the last pass counts.
            config.server_url = "http://127.0.0.1:1".into();
            let mut state = State::read_quiet(&config.state_file).unwrap();
            state.books.get_mut("n1").unwrap().sha256 = SHA.into();
            state.save(&config.state_file).unwrap();
            let website = Website { fixture, book, at: unix_now() - 600 };
            website.slot(r#"{"version":1,"holder":"1","first":"1","stems":{"2":"Wharf"}}"#);
            website.she_left(&samples::left_on(12_000, website.at - 86_400), website.at - 86_400);
            website.says(34_000, true);
            GOOD_PASS_UNIX.store(unix_now(), Ordering::SeqCst);
            home_cache::choose_reader("2");
            website
        }

        fn slot(&self, json: &str) {
            let file = positions::slot_file(&self.fixture.ctx.config, "n1").unwrap();
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, json).unwrap();
        }

        /// Her sidecar, put aside while Nicola's is beside the book.
        fn she_left(&self, page: &[u8], at: i64) {
            let dir = aside(&self.fixture, "n1", "2");
            fs::create_dir_all(&dir).unwrap();
            for (name, bytes) in [("Wharf.azw3f", page), ("Wharf.azw3r", b"her notes".as_slice())] {
                fs::write(dir.join(name), bytes).unwrap();
                let date = std::time::UNIX_EPOCH + Duration::from_secs(at as u64);
                fs::File::options()
                    .write(true)
                    .open(dir.join(name))
                    .unwrap()
                    .set_modified(date)
                    .unwrap();
            }
        }

        /// The cache of the last pass: Folio has her at `position`.
        fn says(&self, position: u64, exact: bool) {
            let percent = resume::percent(position, 100_000);
            let library = serde_json::json!({
                "version": 1,
                "resume": true,
                "readers": [{"id": "1", "name": "Nicola"}, {"id": "2", "name": "Serena"}],
                "default_reader": "1",
                "books": {"n1": {
                    "title": "Wharf", "reader": "1",
                    "readers": {"2": {"progress_percent": 12.0, "last_read_at": self.at - 86_400}},
                    "resume": {"2": {
                        "position": position, "length": 100_000, "percent": percent,
                        "at": self.at, "exact": exact, "sha256": SHA
                    }}
                }}
            });
            let file = home_cache::dir(&self.fixture.ctx.config).join("library.json");
            fs::write(file, library.to_string()).unwrap();
        }

        /// A tap on a button that opens the book, with these fields.
        fn tap(&self, fields: &str) -> String {
            let body = format!("id=n1&v=home&p=1{fields}");
            location(&respond(&self.fixture.ctx, &post(&format!("/{TOKEN}/open"), &body)))
        }

        /// The button she sees: it said which page of the website it showed.
        fn said(&self) -> String {
            format!("&w={}", self.at)
        }

        /// The page the book opens on for whoever holds it now.
        fn live(&self) -> Option<u64> {
            krds::position(&fs::read(sdr::sdr_dir_for(&self.book).join("Wharf.azw3f")).ok()?)
        }

        fn home(&self) -> String {
            page(&self.fixture, "/home")
        }
    }

    impl Drop for Website {
        fn drop(&mut self) {
            signals::take_wake();
            home_cache::forget_chosen_reader();
        }
    }

    fn at_home() -> String {
        format!("/{TOKEN}/home")
    }

    fn asked() -> String {
        format!("/{TOKEN}/home?v=resume&id=n1")
    }

    #[test]
    fn a_book_opens_at_the_websites_page_its_button_showed_and_home_leads_back() {
        let website = Website::new("web-forward");
        let home = website.home();
        assert!(home.contains("<b>34%</b> \u{b7} from the website"), "{home}");
        let field = format!("<input type='hidden' name='w' value='{}'>", website.at);
        assert_eq!(home.matches(&field).count(), 1);

        let before = spawns();
        assert_eq!(website.tap(&website.said()), at_home());
        assert_eq!(spawns(), before + 1, "opened, once");
        assert_eq!(website.live(), Some(34_000));
        // Her notes came with her sidecar as they were; his page is aside.
        let notes = sdr::sdr_dir_for(&website.book).join("Wharf.azw3r");
        assert_eq!(fs::read(notes).unwrap(), b"her notes");
        assert_eq!(sidecar_of(&aside(&website.fixture, "n1", "1")).as_deref(), Some("Nicola"));

        // The way back, for a day: a band, a question, the old page.
        let home = website.home();
        assert!(home.contains("<b>Opened at 34% from the website.</b>"), "{home}");
        assert!(home.contains("&amp;id=n1&amp;at=undo'"));
        assert!(!home.contains("name='w'"), "the website has nothing new to say");
        let question = page(&website.fixture, "/home?v=resume&id=n1&at=undo");
        assert!(question.contains("<b>Go back to 12%</b>") && question.contains("<b>Keep 34%</b>"));
        // Nicola's Home has no such band.
        home_cache::choose_reader("1");
        assert!(!website.home().contains("Opened at"));
        home_cache::choose_reader("2");
        assert_eq!(website.tap("&at=undo"), at_home());
        assert_eq!(website.live(), Some(12_000));
        assert!(!website.home().contains("Opened at"));
    }

    #[test]
    fn a_new_book_nobody_opened_here_opens_at_the_websites_page() {
        let website = Website::new("web-new-book");
        // Nicola's book has just arrived: the indexer has made its folder.
        let live = sdr::sdr_dir_for(&website.book);
        fs::remove_dir_all(&live).unwrap();
        fs::create_dir(&live).unwrap();
        fs::remove_dir_all(aside(&website.fixture, "n1", "2")).unwrap();
        website.slot(r#"{"version":1,"holder":"1","first":"1"}"#);

        assert!(website.home().contains("<b>34%</b> \u{b7} from the website"));
        assert_eq!(website.tap(&website.said()), at_home());
        assert_eq!(website.live(), Some(34_000));
        assert!(!aside(&website.fixture, "n1", "1").exists(), "he has none to put aside");
        assert!(website.home().contains("<b>Opened at 34% from the website.</b>"));
        let question = page(&website.fixture, "/home?v=resume&id=n1&at=undo");
        assert!(question.contains("<b>Go back to the beginning</b>"), "{question}");
    }

    #[test]
    fn staying_at_the_websites_page_opens_the_book_and_takes_the_band_away() {
        let website = Website::new("web-keep");
        website.tap(&website.said());
        assert_eq!(website.tap("&at=keep"), at_home());
        assert_eq!(website.live(), Some(34_000));
        assert!(!website.home().contains("Opened at"));
        // With the offer gone an old page's button goes nowhere else.
        let before = spawns();
        assert_eq!(website.tap("&at=undo"), format!("/{TOKEN}/home?v=home&p=1&n=noback"));
        assert_opened_nothing(before);
        assert_eq!(website.live(), Some(34_000));
    }

    #[test]
    fn a_way_back_that_fails_or_comes_too_late_says_nothing_that_the_next_tap_belies() {
        let website = Website::new("web-no-back");
        website.tap(&website.said());
        let before = spawns();
        let no_back = format!("/{TOKEN}/home?v=home&p=1&n=noback");
        // The new file has no place to be written.
        let kept = positions::book_dir(&website.fixture.ctx.config, "n1").unwrap();
        let part = sdr::sdr_dir_for(&website.book).join(sdr::PART_FILE);
        fs::create_dir(&part).unwrap();
        assert_eq!(website.tap("&at=undo"), no_back);
        // Its day is over.
        fs::remove_dir(&part).unwrap();
        let record = kept.join("resume.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        value["undo"]["2"]["applied"] = serde_json::json!(unix_now() - 86_400);
        fs::write(&record, value.to_string()).unwrap();
        assert_eq!(website.tap("&at=undo"), no_back);
        assert_opened_nothing(before);
        assert_eq!(website.live(), Some(34_000));

        let home = page(&website.fixture, "/home?n=noback");
        assert!(home.contains("<b>Could not go back to the old page.</b> That works for 24 hours. The book is as it was."), "{home}");
        assert!(!home.contains("where the Kindle left it"));
        assert_eq!(website.tap(""), at_home());
        assert_eq!(website.live(), Some(34_000), "as it was");
    }

    #[test]
    fn a_question_swaps_nothing_and_opens_nothing() {
        for (doubt, position, exact, said) in [
            ("the button did not say so", 34_000, true, false),
            ("the website is behind", 5_000, true, true),
            ("the page is known only roughly", 34_000, false, true),
            ("the page is near the end", 97_000, true, true),
        ] {
            let website = Website::new("web-ask");
            website.says(position, exact);
            let fields = if said { website.said() } else { String::new() };
            let (files, before) = (tree(&website.fixture.root), spawns());
            assert_eq!(website.tap(&fields), asked(), "{doubt}");
            assert_opened_nothing(before);
            assert_eq!(tree(&website.fixture.root), files, "{doubt}");

            // The page asks; drawing it changes nothing either.
            let question = page(&website.fixture, "/home?v=resume&id=n1");
            assert!(question.contains("<h1>Where do you want to continue?</h1>"), "{doubt}: {question}");
            let kindle = question.find("where you left the Kindle").unwrap();
            let web = question.find("from the website").unwrap();
            assert_eq!(kindle < web, position == 5_000, "{doubt}");
            assert_eq!(tree(&website.fixture.root), files, "{doubt}");

            // Either answer opens the book, at the page it named.
            let answer = format!("&at=web{}", website.said());
            assert_eq!(website.tap(&answer), at_home(), "{doubt}");
            assert_eq!(website.live(), Some(position), "{doubt}");
        }
        let website = Website::new("web-ask-kindle");
        assert_eq!(website.tap(&format!("&at=kindle{}", website.said())), at_home());
        assert_eq!(website.live(), Some(12_000));
        assert!(!website.home().contains("Opened at"), "nothing was changed");
    }

    #[test]
    fn an_answer_about_a_page_that_is_no_longer_the_websites_is_asked_again() {
        let website = Website::new("web-stale-answer");
        let before = spawns();
        assert_eq!(website.tap(&format!("&at=web&w={}", website.at - 60)), asked());
        assert_opened_nothing(before);
        // And without any page there the book does not open somewhere else.
        cache_with(&website.fixture, &NICOLA_AND_SERENA, &[("n1", Some("1"))]);
        assert_eq!(
            website.tap(&format!("&at=web{}", website.said())),
            format!("/{TOKEN}/home?v=home&p=1&n=noresume")
        );
        assert_opened_nothing(before);
        // An unknown answer is none.
        assert_eq!(website.tap("&at=elsewhere"), at_home());
        assert_eq!(website.live(), Some(12_000));
    }

    #[test]
    fn a_reader_who_has_not_opened_the_book_here_starts_at_the_websites_page() {
        let website = Website::new("web-new");
        fs::remove_dir_all(aside(&website.fixture, "n1", "2")).unwrap();
        assert_eq!(website.tap(""), at_home());
        let file = sdr::sdr_dir_for(&website.book).join("Wharf.azw3f");
        assert_eq!(fs::read(file).unwrap(), krds::first(34_000, website.at));
    }

    #[test]
    fn a_book_opens_as_ever_when_the_kindle_has_the_page_or_nothing_can_be_compared() {
        let day = 86_400;
        for case in [
            "nobody left it on the website",
            "the same page",
            "read later on the Kindle",
            "a position file in an unknown form",
            "a sidecar without a position file",
            "a page for another file",
            "the clocks do not agree",
        ] {
            let website = Website::new("web-as-ever");
            let at = website.at;
            let library = home_cache::dir(&website.fixture.ctx.config).join("library.json");
            let replace = |from: &str, to: &str| {
                let text = fs::read_to_string(&library).unwrap();
                assert!(text.contains(from), "{from} in {text}");
                fs::write(&library, text.replace(from, to)).unwrap();
            };
            let mut page = samples::left_on(12_000, at - day);
            match case {
                "nobody left it on the website" => {
                    cache_with(&website.fixture, &NICOLA_AND_SERENA, &[("n1", Some("1"))]);
                }
                "the same page" => website.says(13_400, true),
                "read later on the Kindle" => {
                    page = samples::left_on(12_000, at + 60);
                    website.she_left(&page, at + 60);
                }
                "a position file in an unknown form" => {
                    page = samples::with_texts("12000", "somewhere", 0);
                    website.she_left(&page, at - day);
                }
                "a sidecar without a position file" => {
                    fs::remove_file(aside(&website.fixture, "n1", "2").join("Wharf.azw3f")).unwrap();
                }
                "a page for another file" => replace(SHA, &"b".repeat(64)),
                _ => replace("\"resume\":true", "\"resume\":false"),
            }
            assert!(!website.home().contains("from the website"), "{case}");
            let before = spawns();
            assert_eq!(website.tap(&website.said()), at_home(), "{case}");
            assert_eq!(spawns(), before + 1, "{case}");
            let live = fs::read(sdr::sdr_dir_for(&website.book).join("Wharf.azw3f")).ok();
            let expected = (case != "a sidecar without a position file").then_some(page);
            assert_eq!(live, expected, "{case}");
            assert!(!website.home().contains("Opened at"), "{case}");
        }
    }

    #[test]
    fn a_book_that_cannot_be_put_on_its_page_is_not_opened_and_the_page_says_why() {
        let mut website = Website::new("web-refuse");
        // She holds the book already, so no swap stands in front of the write.
        website.tap("&at=kindle");
        let before = spawns();
        let answer = |notice: &str| format!("/{TOKEN}/home?v=home&p=1&n={notice}");

        website.fixture.ctx.swap.foreground = Some(Arc::new(|| Some(lipc::APP_READER.to_string())));
        assert_eq!(website.tap(&website.said()), answer("saving"));
        website.fixture.ctx.swap = swap_options(&website.fixture.root);

        // The copy of the old file has no place to go.
        let kept = positions::book_dir(&website.fixture.ctx.config, "n1").unwrap();
        fs::write(kept.join("2.before"), b"in the way").unwrap();
        assert_eq!(website.tap(&website.said()), answer("noresume"));
        assert_opened_nothing(before);
        assert_eq!(website.live(), Some(12_000));
        let home = page(&website.fixture, "/home?n=noresume");
        assert!(home.contains("<b>The page could not be set.</b>"), "{home}");
        assert!(!home.contains("from the website"), "the offer is not made again");
        // The next tap opens it where the Kindle left it.
        assert_eq!(website.tap(&website.said()), at_home());
        assert_eq!(website.live(), Some(12_000));

        // A slot nobody can read stops the book, as it does without all this.
        website.slot(r#"{"version":2,"holder":"2"}"#);
        assert_eq!(website.tap(&website.said()), answer("noswap"));
    }

    /// A Folio that answers every request with `body` (nothing at all: with
    /// `None`), and how many requests came.
    fn folio(body: Option<String>) -> (String, Arc<AtomicU32>) {
        folio_during(body, || ())
    }

    /// [`folio`], with something else going on while the request waits.
    fn folio_during(
        body: Option<String>,
        meanwhile: impl Fn() + Send + 'static,
    ) -> (String, Arc<AtomicU32>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&count);
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_lowercase();
                assert!(head.starts_with("get /api/v1/books/n1/resume "), "{head}");
                assert!(head.contains("x-reader-id: 2"), "{head}");
                meanwhile();
                seen.fetch_add(1, Ordering::SeqCst);
                match &body {
                    Some(body) => {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    None => open.push(stream),
                }
            }
        });
        (url, count)
    }

    #[test]
    fn a_tap_asks_folio_for_the_newest_page_and_an_answer_keeps_for_a_minute() {
        let mut website = Website::new("web-newest");
        let newest = website.at + 300;
        let (url, asks) = folio(Some(format!(
            r#"{{"ok":true,"v":1,"resume":{{"position":48000,"length":100000,"percent":48.0,
                "at":{newest},"exact":true,"sha256":"{SHA}"}}}}"#
        )));
        website.fixture.config().server_url = url;
        // She read on since the last pass: the button still says 34%, so the
        // book does not open at 48% without a word.
        GOOD_PASS_UNIX.store(unix_now() - 300, Ordering::SeqCst);
        assert_eq!(website.tap(&website.said()), asked());
        assert_eq!(asks.load(Ordering::SeqCst), 1);
        assert!(page(&website.fixture, "/home?v=resume&id=n1").contains("<b>48%</b>"));
        // Home knows it by now, and its button opens the book there.
        assert!(website.home().contains("<b>48%</b> \u{b7} from the website"));
        assert_eq!(website.tap(&format!("&w={newest}")), at_home());
        assert_eq!(website.live(), Some(48_000));
        assert_eq!(asks.load(Ordering::SeqCst), 1, "one question a minute");
    }

    #[test]
    fn a_sync_right_before_the_tap_does_not_count_as_folios_newest_word() {
        let mut website = Website::new("web-just-synced");
        let (url, asks) = folio(Some(format!(
            r#"{{"ok":true,"v":1,"resume":{{"position":48000,"length":100000,"percent":48.0,
                "at":{},"exact":true,"sha256":"{SHA}"}}}}"#,
            website.at
        )));
        website.fixture.config().server_url = url;
        // Her name on the People page started a sync, and Folio had not found
        // her page in the Kindle's file yet.
        let library = home_cache::dir(&website.fixture.ctx.config).join("library.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&library).unwrap()).unwrap();
        value["books"]["n1"].as_object_mut().unwrap().remove("resume");
        fs::write(&library, value.to_string()).unwrap();
        assert!(!website.home().contains("from the website"));

        assert_eq!(website.tap(""), asked());
        assert_eq!(asks.load(Ordering::SeqCst), 1);
        // Another such sync while she reads the question changes nothing.
        GOOD_PASS_UNIX.store(unix_now() + 1, Ordering::SeqCst);
        assert!(page(&website.fixture, "/home?v=resume&id=n1").contains("<b>48%</b>"));
        assert_eq!(website.tap(&format!("&at=web{}", website.said())), at_home());
        assert_eq!(website.live(), Some(48_000));
        assert_eq!(asks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_file_that_goes_or_changes_while_folio_is_asked_swaps_nothing_and_opens_nothing() {
        for case in ["renamed", "renamed, state not saved yet", "removed", "another version"] {
            let mut website = Website::new("web-meanwhile");
            let config = website.fixture.ctx.config.clone();
            let (old, new) = (website.book.clone(), website.book.with_file_name("New.azw3"));
            let to = new.clone();
            let (url, asks) = folio_during(Some(r#"{"ok":true,"v":1,"resume":null}"#.into()), move || {
                let mut state = State::read_quiet(&config.state_file).unwrap();
                let book = state.books.get_mut("n1").unwrap();
                match case {
                    "removed" => {
                        fs::remove_file(&old).unwrap();
                        fs::remove_dir_all(sdr::sdr_dir_for(&old)).unwrap();
                        state.books.remove("n1");
                    }
                    "another version" => book.sha256 = "b".repeat(64),
                    _ => {
                        fs::rename(&old, &to).unwrap();
                        fs::rename(sdr::sdr_dir_for(&old), sdr::sdr_dir_for(&to)).unwrap();
                        book.path = to.clone();
                    }
                }
                if case != "renamed, state not saved yet" {
                    state.save(&config.state_file).unwrap();
                }
            });
            website.fixture.config().server_url = url;
            let slot = positions::slot_file(&website.fixture.ctx.config, "n1").unwrap();
            let held = fs::read(&slot).unwrap();

            let before = spawns();
            assert_eq!(website.tap(""), format!("/{TOKEN}/home?v=home&p=1&n=saving"), "{case}");
            assert_eq!(asks.load(Ordering::SeqCst), 1, "{case}");
            assert_opened_nothing(before);
            assert_eq!(fs::read(&slot).unwrap(), held, "{case}: Nicola still holds it");
            assert!(aside(&website.fixture, "n1", "2").exists(), "{case}");
            if case.starts_with("renamed") {
                assert!(!sdr::sdr_dir_for(&website.book).exists(), "{case}");
                assert_eq!(sidecar_of(&sdr::sdr_dir_for(&new)).as_deref(), Some("Nicola"), "{case}");
            }
        }
    }

    #[test]
    fn a_server_that_does_not_answer_costs_two_seconds_and_opens_the_cached_place() {
        let mut website = Website::new("web-silent");
        let (url, asks) = folio(None);
        website.fixture.config().server_url = url;
        GOOD_PASS_UNIX.store(unix_now() - 300, Ordering::SeqCst);
        let began = Instant::now();
        assert_eq!(website.tap(&website.said()), at_home());
        let waited = began.elapsed();
        assert!((1900..4000).contains(&waited.as_millis()), "{waited:?}");
        assert_eq!(website.live(), Some(34_000));
        // Not a second time within the minute.
        let began = Instant::now();
        assert_eq!(website.tap(""), at_home());
        assert!(began.elapsed() < Duration::from_secs(1));
        assert_eq!(asks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn with_resume_off_the_websites_page_changes_no_page_no_file_and_asks_nobody() {
        let mut website = Website::new("web-off");
        website.fixture.config().resume = false;
        GOOD_PASS_UNIX.store(0, Ordering::SeqCst);
        let offered = website.home();
        assert!(!offered.contains("website") && !offered.contains("name='w'"), "{offered}");
        for old in ["/home?v=resume&id=n1", "/home?v=resume&id=n1&at=undo", "/home?n=noresume", "/home?n=noback"] {
            assert_eq!(page(&website.fixture, old), offered, "{old}");
        }
        // The same cache without a word of the website draws the same page.
        let library = home_cache::dir(&website.fixture.ctx.config).join("library.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&library).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("resume");
        value["books"]["n1"].as_object_mut().unwrap().remove("resume");
        fs::write(&library, value.to_string()).unwrap();
        assert_eq!(website.home(), offered);

        website.says(34_000, true);
        assert_eq!(website.tap(&format!("&at=web{}", website.said())), at_home());
        assert_eq!(website.live(), Some(12_000));
        let kept = positions::book_dir(&website.fixture.ctx.config, "n1").unwrap();
        let mut names: Vec<String> = fs::read_dir(kept)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["1", "slot.json"], "a swap, and nothing else");
    }

    #[test]
    fn the_status_says_whether_the_websites_page_is_used_and_what_it_lacks() {
        let mut website = Website::new("web-status");
        assert_eq!(
            resume_text(&website.fixture.ctx.config),
            (false, "in force; 1 book(s) with a page on the website".into())
        );
        let library = home_cache::dir(&website.fixture.ctx.config).join("library.json");
        let text = fs::read_to_string(&library).unwrap();
        fs::write(&library, text.replace("\"resume\":true", "\"resume\":false")).unwrap();
        let (warn, text) = resume_text(&website.fixture.ctx.config);
        assert!(warn && text.contains("the clock was more than 120 s off"), "{text}");
        website.fixture.config().positions = false;
        let (warn, text) = resume_text(&website.fixture.ctx.config);
        assert!(warn && text.contains("needs POSITIONS=1"), "{text}");
        website.fixture.config().resume = false;
        assert_eq!(resume_text(&website.fixture.ctx.config), (false, "off (RESUME=0)".into()));
    }

    // ---- the copies of a site ----

    /// Serena's Kindle in airplane mode, with a copy of one document of the
    /// site of link 2.
    fn copies_fixture(tag: &str, x: &FakeX) -> Fixture {
        let mut fixture = full_fixture(tag, x);
        fixture.config().offline = true;
        fixture.config().home_links = vec![
            HomeLink::plain(1, "Maps", "https://maps.example/"),
            site(2, "Notes", "https://notes.example/s/secret"),
            site(3, "News", "https://news.example/s/secret"),
        ];
        let config = &fixture.ctx.config;
        kept::tests::stock(config, &config.home_links[1], &[kept::tests::FARO]);
        network::pretend(Some(Network::Airplane));
        fixture
    }

    fn copy_of_faro() -> String {
        format!("/{TOKEN}/kept/2/k/books/d/{}", kept::tests::FARO.id)
    }

    #[test]
    fn without_a_network_a_site_is_its_copies_and_with_one_the_site_at_the_same_place() {
        let x = FakeX::with_browser();
        let mut fixture = copies_fixture("copies-frame", &x);
        let at = |fixture: &Fixture, path: &str| respond(&fixture.ctx, &get(path));
        let site = |fixture: &Fixture| at(fixture, &format!("/{TOKEN}/site/2"));
        assert_eq!(location(&site(&fixture)), format!("/{TOKEN}/kept/2/"));
        // A whole page under the header of the site, and nothing in a frame.
        let page = text(&at(&fixture, &copy_of_faro()));
        assert!(page.contains("<div class='fo-h'>") && page.contains("Page 3 of 21"), "{page}");
        assert!(!page.contains("<iframe") && !page.contains("secret"), "{page}");
        assert_eq!(x.shown(), Some(screen::Bars::None));
        // `Turn on Wi-Fi` comes back to the page it was on.
        let place = format!("at=k/books/d/{}&p=4", kept::tests::FARO.id);
        let page = text(&at(&fixture, &format!("{}?p=4", copy_of_faro())));
        assert!(page.contains(&format!(
            "<form method='post' action='/{TOKEN}/wifi'><input type='hidden' name='l' value='2'>\
             <input type='hidden' name='at' value='k/books/d/{}'><input type='hidden' name='p' value='4'>\
             <button type='submit'>Turn on Wi-Fi</button>",
            kept::tests::FARO.id
        )), "{page}");
        let on = respond(&fixture.ctx, &post(&format!("/{TOKEN}/wifi"), &format!("l=2&{place}")));
        assert_eq!(location(&on), format!("/{TOKEN}/site/2?{place}"));
        assert_eq!(location(&at(&fixture, &location(&on))), format!("{}?p=4", copy_of_faro()));

        network::pretend(Some(Network::Disconnected));
        assert!(!text(&at(&fixture, &copy_of_faro())).contains("Turn on Wi-Fi"));
        // The browser's own bars are there: no second header.
        fixture.config().fullscreen = false;
        assert_eq!(location(&site(&fixture)), format!("/{TOKEN}/kept/2/"));
        assert!(!text(&at(&fixture, &copy_of_faro())).contains("<div class='fo-h'>"));
        fixture.config().fullscreen = true;

        network::pretend(Some(Network::Online));
        let there = text(&site(&fixture));
        assert!(there.contains("<iframe src='https://notes.example/s/secret'"), "{there}");
        let back = location(&at(&fixture, &format!("{}?p=4", copy_of_faro())));
        assert_eq!(back, format!("/{TOKEN}/site/2?{place}"));
        let opened = text(&at(&fixture, &back));
        assert!(opened.contains(&format!(
            "<iframe src='https://notes.example/s/secret/k/books/d/{}?p=4' sandbox=",
            kept::tests::FARO.id
        )), "{opened}");
        // Any other place is the start of the site.
        for strange in [
            "at=k/books/d/nobody&p=4",
            "at=../../admin",
            "at=//evil.example/",
            "at=https://evil.example/",
            "at=k/books/d/%27%3E%3Cscript%3E",
            "p=4",
            "x=%zz",
        ] {
            let page = text(&at(&fixture, &format!("/{TOKEN}/site/2?{strange}")));
            assert_eq!(page, there, "{strange}");
        }
        // The switch off: there are no copies, whatever the Kindle says.
        network::pretend(Some(Network::Airplane));
        fixture.config().offline = false;
        assert_eq!(text(&site(&fixture)), there);
        assert_eq!(respond(&fixture.ctx, &get(&copy_of_faro())).to_bytes(), not_found_bytes());
    }

    #[test]
    fn a_site_of_which_nothing_is_kept_says_so_instead_of_the_browser() {
        let x = FakeX::with_browser();
        let mut fixture = copies_fixture("copies-none", &x);
        let site = |fixture: &Fixture| text(&respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/3"))));
        for full in [true, false] {
            fixture.config().fullscreen = full;
            let page = site(&fixture);
            assert!(page.contains("This site needs a network."), "{page}");
            assert!(page.contains("Turn on Wi-Fi") && !page.contains("<iframe"), "{page}");
            assert!(page.contains(&format!("href='/{TOKEN}/home'")), "{page}");
            assert!(!page.contains("news.example") && !page.contains('"'), "{page}");
        }
        network::pretend(Some(Network::Disconnected));
        assert!(!site(&fixture).contains("Wi-Fi"));
    }

    #[test]
    fn the_forms_of_a_copy_have_the_protections_of_every_other_one() {
        let x = FakeX::with_browser();
        let fixture = copies_fixture("copies-forms", &x);
        let turn = format!("{}/turn", copy_of_faro());
        let body = format!("from=3&v={}", kept::tests::VERSION);
        let refused = |request: &Request| {
            assert_eq!(respond(&fixture.ctx, request).to_bytes(), not_found_bytes(), "{request:?}");
        };
        for origin in ["null", "https://notes.example", "http://kindle:9999"] {
            refused(&request(Method::Post, &turn, &[("origin", origin)], &body));
        }
        let mut json = post(&turn, &body);
        json.headers[1].1 = "application/json".into();
        refused(&json);
        refused(&post(&turn.replace(TOKEN, &"f".repeat(64)), &body));
        // Nothing else of ours is below that address, and no other link.
        for path in ["home", "sync", "close", "wifi", "who", "k/books/d/nobody/turn"] {
            refused(&post(&format!("/{TOKEN}/kept/2/{path}"), &body));
        }
        for number in ["1", "4", "02", "x"] {
            refused(&get(&format!("/{TOKEN}/kept/{number}/")));
        }
        assert_eq!(kept::waiting(&fixture.ctx.config), 0);

        let own = format!("http://kindle:{PORT}");
        let turned = respond(&fixture.ctx, &request(Method::Post, &turn, &[("origin", &own)], &body));
        assert_eq!(location(&turned), format!("{}?p=4", copy_of_faro()));
        assert_eq!(kept::waiting(&fixture.ctx.config), 1);
        // The page itself may load nothing.
        let page = respond(&fixture.ctx, &get(&copy_of_faro()));
        assert!(text(&page).contains("Page 4 of 21"));
        let head = String::from_utf8(page.to_bytes()).unwrap();
        assert!(head.contains(
            "Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; img-src data:; \
             form-action 'self'; base-uri 'none'; frame-ancestors 'none'\r\n"
        ), "{head}");
    }

    #[test]
    fn a_button_that_leaves_the_page_as_it_is_brings_the_kindles_question_too() {
        let x = FakeX::with_browser();
        let fixture = copies_fixture("copies-load", &x);
        let watches = || network::WATCHES.with(|watches| watches.get());
        for (path, body) in [("bar", "l=2"), ("close", "")] {
            let press = post(&format!("/{TOKEN}/{path}"), body);
            let before = watches();
            assert_eq!(answer(&fixture.ctx, &press).status, 204, "{path}");
            assert_eq!(watches(), before + 1, "{path}");
            answer(&fixture.ctx, &by_script(press));
            assert_eq!(watches(), before + 1, "{path}");
        }
        // `Turn on Wi-Fi` is tapped in airplane mode, whatever comes of it.
        let before = watches();
        answer(&fixture.ctx, &post(&format!("/{TOKEN}/wifi"), "l=2"));
        assert_eq!(watches(), before + 1);
        // The program that starts the browser is no page.
        answer(&fixture.ctx, &post(&format!("/{TOKEN}/opening"), "l=2"));
        assert_eq!(watches(), before + 1);
    }

    #[test]
    fn a_form_in_a_kept_page_reaches_nothing_of_folio_but_what_the_page_has() {
        let x = FakeX::with_browser();
        let mut fixture = copies_fixture("copies-press", &x);
        with_catalog(&mut fixture);
        family(&fixture, Some("1234"), serde_json::json!({}));
        let from = |page: &str, path: &str, body: &str| {
            let referer = format!("http://kindle:{PORT}{page}");
            let origin = format!("http://kindle:{PORT}");
            let headers = [("origin", origin.as_str()), ("referer", referer.as_str())];
            respond(&fixture.ctx, &request(Method::Post, &format!("/{TOKEN}/{path}"), &headers, body))
        };
        let copy = copy_of_faro();
        signals::take_wake();
        for (path, body) in [
            ("sync", "v=home&p=1".to_string()),
            ("open", "id=b1".to_string()),
            ("who", "id=5".to_string()),
            ("code", "d=1".to_string()),
            ("opening", String::new()),
            ("send", cat_form(CAT_BOOK)),
            ("remove", cat_form(CAT_BOOK)),
            ("keep", cat_form(CAT_BOOK)),
            ("claim", cat_form(CAT_BOOK)),
        ] {
            for page in [copy.clone(), format!("{copy}?p=4"), format!("/{TOKEN}/kept/2/")] {
                assert_eq!(from(&page, path, &body).to_bytes(), not_found_bytes(), "{path}");
            }
            // From a page of Folio's own it is what it always was.
            assert_ne!(from(&format!("/{TOKEN}/home?v=more"), path, &body).status, 404, "{path}");
        }
        home_cache::choose_reader("1");
        let turn = format!("kept/2/k/books/d/{}/turn", kept::tests::FARO.id);
        let body = format!("from=3&v={}", kept::tests::VERSION);
        for (path, body) in [(turn.as_str(), body.as_str()), ("bar", "l=2"), ("close", ""), ("wifi", "l=2")] {
            assert_ne!(from(&copy, path, body).status, 404, "{path}");
        }
        home_cache::forget_chosen_reader();
    }

    #[test]
    fn a_child_gets_no_copy_and_no_word_about_one() {
        let x = FakeX::with_browser();
        let fixture = copies_fixture("copies-child", &x);
        family(&fixture, None, serde_json::json!({}));
        assert_eq!(respond(&fixture.ctx, &get(&copy_of_faro())).status, 200);
        home_cache::choose_reader("5");
        let turn = format!("{}/turn", copy_of_faro());
        for request in [
            get(&format!("/{TOKEN}/kept/2/")),
            get(&copy_of_faro()),
            get(&format!("/{TOKEN}/kept/3/")),
            post(&turn, &format!("from=3&v={}", kept::tests::VERSION)),
        ] {
            assert_eq!(respond(&fixture.ctx, &request).to_bytes(), not_found_bytes());
        }
        assert_eq!(kept::waiting(&fixture.ctx.config), 0);
        let site = respond(&fixture.ctx, &get(&format!("/{TOKEN}/site/2")));
        assert_eq!(location(&site), format!("/{TOKEN}/home"));
        home_cache::forget_chosen_reader();
    }
}
