//! What every build WITHOUT the `hardening` cargo feature gets in place of
//! hardening.rs: no code that writes under /var/local or runs
//! chattr/lsattr/iptables/grep exists in the binary at all. `HARDENING=1`
//! in the config only logs a warning (once per process) and the status
//! report says `reader_mode: "unknown"`.

use std::sync::atomic::{AtomicBool, Ordering};

/// Not compiled in.
pub const COMPILED: bool = false;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderStatus {
    pub reader_mode: &'static str,
    pub experiments_frozen: bool,
}

impl Default for ReaderStatus {
    fn default() -> Self {
        ReaderStatus { reader_mode: "unknown", experiments_frozen: false }
    }
}

// Never read here: the stub ignores the policy.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Policy {
    pub modern_reader: bool,
    pub freeze_experiments: bool,
}

/// Does nothing. Warns once that `HARDENING=1` is being ignored.
pub fn reconcile(_policy: Policy, _firmware: Option<&str>) -> ReaderStatus {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        logln!(
            "hardening: HARDENING=1 is set but this kindled was built without the \
             `hardening` cargo feature; ignoring it"
        );
    }
    ReaderStatus::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_is_inert_and_reports_unknown() {
        let status = reconcile(Policy { modern_reader: true, freeze_experiments: true }, Some("5.19.2"));
        assert_eq!(status, ReaderStatus::default());
        assert_eq!(status.reader_mode, "unknown");
    }
}
