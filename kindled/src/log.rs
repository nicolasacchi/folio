//! The daemon's log lines: every line gets a local timestamp, and identical
//! consecutive lines are collapsed ("last message repeated N times") so a
//! permanent condition (a book that never fits, a server that is down)
//! cannot fill the userstore with the same sentence.
//!
//! Output goes to stderr, which the launcher (KUAL script or upstart job)
//! appends to `kindled.log`. All call sites use the `logln!` macro.

use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a run of identical lines may stay silent before the daemon's
/// loop writes the "repeated" note. A line logged once per pass (a server
/// pause, a low-space skip) would otherwise get a note on every pass.
const NOTE_AFTER: Duration = Duration::from_secs(60 * 60);

/// Collapses identical consecutive lines. Pure, so it is unit-tested
/// without touching stderr.
#[derive(Debug, Default)]
pub struct Collapser {
    last: Option<String>,
    repeats: u32,
    /// When the first suppressed repeat of the current run happened.
    since: Option<Instant>,
}

impl Collapser {
    pub const fn new() -> Collapser {
        Collapser { last: None, repeats: 0, since: None }
    }

    /// The lines to emit for `line`: nothing for a repeat, otherwise the
    /// pending "repeated" note (if any) followed by the line itself.
    pub fn push(&mut self, line: &str) -> Vec<String> {
        if self.last.as_deref() == Some(line) {
            self.repeats = self.repeats.saturating_add(1);
            self.since.get_or_insert_with(Instant::now);
            return Vec::new();
        }
        let mut out: Vec<String> = self.flush().into_iter().collect();
        self.last = Some(line.to_string());
        out.push(line.to_string());
        out
    }

    /// The pending "repeated N times" note, if the last line was repeated.
    pub fn flush(&mut self) -> Option<String> {
        let repeats = std::mem::take(&mut self.repeats);
        self.since = None;
        (repeats > 0).then(|| format!("(last message repeated {repeats} times)"))
    }

    /// The pending note, but only when the run has been going on for at
    /// least `age`; the run (and its line) stays open either way, so the
    /// same line logged again later still collapses.
    pub fn flush_after(&mut self, age: Duration) -> Option<String> {
        if self.since.is_some_and(|since| since.elapsed() >= age) {
            return self.flush();
        }
        None
    }
}

static COLLAPSER: Mutex<Collapser> = Mutex::new(Collapser::new());

/// `YYYY-MM-DD HH:MM:SS` in the device's local time zone.
pub fn timestamp() -> String {
    format_local(unsafe { libc::time(std::ptr::null_mut()) })
}

fn format_local(unix_secs: libc::time_t) -> String {
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&unix_secs, &mut parts) }.is_null() {
        return format!("@{unix_secs}");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        parts.tm_year + 1900,
        parts.tm_mon + 1,
        parts.tm_mday,
        parts.tm_hour,
        parts.tm_min,
        parts.tm_sec
    )
}

fn emit(lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let stamp = timestamp();
    let mut stderr = std::io::stderr().lock();
    for message in lines {
        for line in message.lines() {
            // A closed stderr must never take the daemon down.
            let _ = writeln!(stderr, "{stamp} {line}");
        }
    }
}

/// Tests: every message logged while this is `Some` is also kept here.
#[cfg(test)]
pub static CAPTURE: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// Logs one message (use `logln!`).
pub fn line(message: &str) {
    #[cfg(test)]
    if let Ok(mut capture) = CAPTURE.lock() {
        if let Some(lines) = capture.as_mut() {
            lines.push(message.to_string());
        }
    }
    let lines = match COLLAPSER.lock() {
        Ok(mut collapser) => collapser.push(message),
        Err(_) => vec![message.to_string()],
    };
    emit(&lines);
}

/// Writes out a pending "repeated N times" note once its run is an hour
/// old. Called at the top of each daemon loop iteration so a long quiet
/// period does not hide it; the run stays open, so a line that is logged
/// once per pass does not produce a note per pass.
pub fn flush_repeats() {
    if let Ok(mut collapser) = COLLAPSER.lock() {
        if let Some(note) = collapser.flush_after(NOTE_AFTER) {
            emit(&[note]);
        }
    }
}

macro_rules! logln {
    ($($arg:tt)*) => { $crate::log::line(&format!($($arg)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_consecutive_lines_are_collapsed_into_a_count() {
        let mut collapser = Collapser::new();
        assert_eq!(collapser.push("a"), vec!["a"]);
        assert!(collapser.push("a").is_empty());
        assert!(collapser.push("a").is_empty());
        assert_eq!(
            collapser.push("b"),
            vec!["(last message repeated 2 times)", "b"]
        );
        // A line that did not repeat gets no note.
        assert_eq!(collapser.push("c"), vec!["c"]);
        // The same text again after something else is a new line.
        assert_eq!(collapser.push("b"), vec!["b"]);
    }

    #[test]
    fn flush_reports_pending_repeats_once() {
        let mut collapser = Collapser::new();
        assert!(collapser.flush().is_none());
        collapser.push("x");
        collapser.push("x");
        assert_eq!(collapser.flush().as_deref(), Some("(last message repeated 1 times)"));
        assert!(collapser.flush().is_none());
    }

    #[test]
    fn a_line_logged_once_per_pass_gets_no_note_per_pass() {
        let mut collapser = Collapser::new();
        let mut written = collapser.push("paused by the server").len();
        for _pass in 0..100 {
            // The daemon loop's flush at the top of every iteration...
            written += collapser.flush_after(NOTE_AFTER).iter().count();
            // ...then the same line again during the pass.
            written += collapser.push("paused by the server").len();
        }
        assert_eq!(written, 1);
        // A run that has lasted long enough is reported once, and stays open.
        assert_eq!(
            collapser.flush_after(Duration::ZERO).as_deref(),
            Some("(last message repeated 100 times)")
        );
        assert!(collapser.push("paused by the server").is_empty());
    }

    #[test]
    fn timestamps_have_the_fixed_local_shape() {
        let stamp = timestamp();
        let bytes = stamp.as_bytes();
        assert_eq!(bytes.len(), 19, "{stamp}");
        assert_eq!((bytes[4], bytes[7], bytes[10], bytes[13], bytes[16]), (b'-', b'-', b' ', b':', b':'));
        assert!(stamp.chars().filter(|c| c.is_ascii_digit()).count() == 14);
        assert!(format_local(0).starts_with("19"));
    }
}
