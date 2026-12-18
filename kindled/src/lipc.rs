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
//! Caveat verified live on 5.19.2: `reScanFile` on an EXISTING catalog row
//! does NOT re-read the file's metadata — replacing a book in place keeps
//! stale catalog identity. The sync layer therefore deletes + rescans
//! before writing the new bytes.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::Config;

#[cfg(test)]
thread_local! {
    /// How many lipc processes this thread WOULD have spawned (tests).
    pub static SPAWNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
}
