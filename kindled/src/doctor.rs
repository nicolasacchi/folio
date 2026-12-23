//! `kindled doctor [--online]`: a pre-flight report that changes nothing.
//!
//! Offline by default. Reads only: access(2) checks (no probe file is ever
//! created), stat/statvfs, /proc/mounts, /proc via uname, PATH lookups
//! WITHOUT running anything found there. `--online` adds one manifest GET.
//! Every line ends in OK / WARN / BLOCK; any BLOCK makes the exit status
//! non-zero.

use std::ffi::CString;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::api::{Manifest, MAX_MANIFEST_VERSION, MIN_MANIFEST_VERSION};
use crate::config::Config;
use crate::state::State;
use crate::{device, guard, hardening, lock, sync};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Block,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Level::Ok => "OK",
            Level::Warn => "WARN",
            Level::Block => "BLOCK",
        })
    }
}

#[derive(Debug, Clone)]
pub struct Check {
    pub label: &'static str,
    pub detail: String,
    pub level: Level,
}

impl Check {
    fn new(label: &'static str, level: Level, detail: impl Into<String>) -> Check {
        Check { label, detail: detail.into(), level }
    }

    /// `label  detail  LEVEL` — the level is always last on the line.
    pub fn line(&self) -> String {
        format!("{:<16} {}  {}", self.label, self.detail, self.level)
    }
}

/// What the machine looks like, injectable so tests need no real device.
pub struct Env {
    pub firmware: Option<String>,
    pub mounts: String,
    pub machine: String,
    pub path_dirs: Vec<PathBuf>,
    /// `st_dev` of `/`.
    pub root_dev: Option<u64>,
    /// Text of `/etc/hosts` (does `kindle` resolve to loopback?).
    pub hosts: String,
}

impl Env {
    /// `/etc/hosts` is only read when Folio Home is on: a HOME=0 install
    /// touches nothing new.
    pub fn real(config: &Config) -> Env {
        Env {
            firmware: device::firmware_version(),
            mounts: std::fs::read_to_string("/proc/mounts").unwrap_or_default(),
            machine: machine(),
            path_dirs: std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default(),
            root_dev: guard::device_of(Path::new("/")).ok(),
            hosts: if config.home {
                std::fs::read_to_string("/etc/hosts").unwrap_or_default()
            } else {
                String::new()
            },
        }
    }
}

/// `uname -m` through the syscall (no process).
fn machine() -> String {
    let mut info: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut info) } != 0 {
        return String::new();
    }
    info.machine
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8 as char)
        .collect()
}

/// The result of the optional manifest fetch.
pub type Online = Result<Manifest, String>;

fn access(path: &Path, mode: libc::c_int) -> bool {
    CString::new(path.as_os_str().as_encoded_bytes())
        .map(|c| unsafe { libc::access(c.as_ptr(), mode) == 0 })
        .unwrap_or(false)
}

/// First `name` found as an executable file in `dirs` — never run.
fn find_in_path(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter().map(|dir| dir.join(name)).find(|candidate| {
        candidate.is_file() && access(candidate, libc::X_OK)
    })
}

/// Read-only probe for the case-only rename guard: if the upper-cased
/// spelling of an existing file also resolves (a case-insensitive userstore),
/// both spellings must report one device+inode, which is what `same_file`
/// relies on. Anything else is a WARN: a case-only rename could then delete the
/// book it just placed (see the runbook). No such alias: nothing to say.
fn case_alias_check(path: &Path) -> Option<Check> {
    use std::os::unix::fs::MetadataExt;
    let name = path.file_name()?.to_str()?;
    let upper = name.to_uppercase();
    if upper == name {
        return None;
    }
    let alias = path.with_file_name(upper);
    let (a, b) = (std::fs::metadata(path).ok()?, std::fs::metadata(&alias).ok()?);
    Some(if a.dev() == b.dev() && a.ino() == b.ino() {
        Check::new("case-rename", Level::Ok, "case-insensitive userstore; both spellings report one inode")
    } else {
        Check::new(
            "case-rename",
            Level::Warn,
            format!(
                "{} resolves to a different inode than {}: case-only renames are not \
                 detected on this filesystem (kindled falls back to the directory listing)",
                alias.display(),
                path.display()
            ),
        )
    })
}

fn dir_check(label: &'static str, path: &Path, needed: bool) -> Check {
    let shown = path.display();
    if path.is_dir() {
        if access(path, libc::W_OK) {
            Check::new(label, Level::Ok, format!("{shown} exists, writable"))
        } else {
            let level = if needed { Level::Block } else { Level::Warn };
            Check::new(label, level, format!("{shown} exists but is NOT writable"))
        }
    } else {
        let parent_ok = path.parent().is_some_and(|p| p.is_dir() && access(p, libc::W_OK));
        if parent_ok {
            Check::new(label, Level::Warn, format!("{shown} does not exist yet (parent is writable)"))
        } else {
            let level = if needed { Level::Block } else { Level::Warn };
            Check::new(label, level, format!("{shown} does not exist and cannot be created"))
        }
    }
}

pub fn checks(config: &Config, env: &Env, online: Option<&Online>) -> Vec<Check> {
    let mut out = Vec::new();

    out.push(if access(&config.config_path, libc::R_OK) {
        Check::new("config", Level::Ok, format!("{} readable", config.config_path.display()))
    } else {
        Check::new("config", Level::Block, format!("{} NOT readable", config.config_path.display()))
    });
    out.extend(case_alias_check(&config.config_path));
    out.push(dir_check("base-dir", &config.base_dir, true));
    out.push(dir_check("document-dir", &config.document_dir, true));
    out.push(dir_check("thumbnail-dir", &config.thumbnail_dir, config.thumbnails));
    out.push(match std::fs::metadata(&config.clippings_path) {
        Ok(_) if access(&config.clippings_path, libc::R_OK) => Check::new(
            "clippings",
            Level::Ok,
            format!("{} readable", config.clippings_path.display()),
        ),
        Ok(_) => Check::new(
            "clippings",
            Level::Warn,
            format!("{} exists but is NOT readable", config.clippings_path.display()),
        ),
        Err(_) => Check::new(
            "clippings",
            Level::Ok,
            format!("{} absent (no highlights yet)", config.clippings_path.display()),
        ),
    });
    out.push(if config.state_file.is_file() {
        Check::new("state-file", Level::Ok, format!("{} present", config.state_file.display()))
    } else {
        Check::new(
            "state-file",
            Level::Warn,
            format!("{} absent (a first pass starts blank)", config.state_file.display()),
        )
    });

    // Userstore: separate mount?
    let anchor = guard::nearest_existing(&config.document_dir);
    let anchor_dev = anchor.as_deref().and_then(|a| guard::device_of(a).ok());
    let fs_info = anchor
        .as_deref()
        .and_then(|a| std::fs::canonicalize(a).ok())
        .and_then(|a| guard::filesystem_for(&a, &env.mounts));
    let fs_text = fs_info
        .map(|(mount, kind)| format!("{mount} type {kind}"))
        .unwrap_or_else(|| "mount unknown".to_string());
    out.push(match (anchor_dev, env.root_dev) {
        (Some(dev), Some(root)) if dev != root => {
            Check::new("userstore", Level::Ok, format!("separate mount ({fs_text})"))
        }
        (Some(_), Some(_)) => Check::new(
            "userstore",
            Level::Block,
            format!("DOCUMENT_DIR is on the root filesystem ({fs_text}); the userstore is not mounted"),
        ),
        _ => Check::new("userstore", Level::Block, "cannot determine the device of DOCUMENT_DIR or /"),
    });

    // Free space.
    let free = anchor.as_deref().and_then(device::free_bytes);
    out.push(match free {
        Some(bytes) if bytes >= config.min_free_bytes() => Check::new(
            "free-space",
            Level::Ok,
            format!("{} MB free (MIN_FREE_MB={})", bytes / (1024 * 1024), config.min_free_mb),
        ),
        Some(bytes) => Check::new(
            "free-space",
            Level::Warn,
            format!(
                "{} MB free, below MIN_FREE_MB={}: downloads would be skipped",
                bytes / (1024 * 1024),
                config.min_free_mb
            ),
        ),
        None => Check::new("free-space", Level::Block, "statvfs failed: downloads are refused (fail-closed)"),
    });

    // Firmware + fingerprint (`firmware.accepted`).
    let state = State::read_quiet(&config.state_file).unwrap_or_default();
    let fingerprint = guard::fingerprint(config, &state, env.firmware.as_deref());
    let file = guard::firmware_file(config);
    out.push(match (&env.firmware, &fingerprint) {
        (_, guard::Fingerprint::Lost(message)) => Check::new("firmware", Level::Block, message.clone()),
        (None, guard::Fingerprint::Unset) => Check::new("firmware", Level::Warn, "unreadable and nothing recorded"),
        (None, guard::Fingerprint::Known { value, .. }) => Check::new(
            "firmware",
            Level::Block,
            format!("unreadable; recorded {value:?} - writes are refused"),
        ),
        (Some(now), guard::Fingerprint::Unset) => Check::new(
            "firmware",
            Level::Ok,
            format!("{now:?} (will be recorded in {} after the first successful pass)", file.display()),
        ),
        (Some(now), guard::Fingerprint::Known { value, legacy }) if now == value => Check::new(
            "firmware",
            Level::Ok,
            format!(
                "{now:?} matches the recorded fingerprint ({})",
                if *legacy {
                    "still in state.json; moves to firmware.accepted on the next pass".to_string()
                } else {
                    file.display().to_string()
                }
            ),
        ),
        (Some(now), guard::Fingerprint::Known { value, .. }) => Check::new(
            "firmware",
            Level::Block,
            format!("{now:?} differs from recorded {value:?}; run `kindled accept-firmware` after checking"),
        ),
    });
    out.push(match &fingerprint {
        guard::Fingerprint::Known { value, legacy: false } => {
            Check::new("fingerprint", Level::Ok, format!("{} holds {value:?}", file.display()))
        }
        guard::Fingerprint::Known { value, legacy: true } => Check::new(
            "fingerprint",
            Level::Ok,
            format!("{value:?} is only in state.json (legacy); {} is written on the next pass", file.display()),
        ),
        guard::Fingerprint::Unset => {
            Check::new("fingerprint", Level::Ok, format!("{} absent (nothing delivered yet)", file.display()))
        }
        guard::Fingerprint::Lost(_) => {
            Check::new("fingerprint", Level::Block, format!("{} missing or unusable", file.display()))
        }
    });

    // Polling.
    out.push(Check::new(
        "poll",
        Level::Ok,
        if config.fast_poll_secs == 0 {
            format!("POLL_INTERVAL={}s; FAST_POLL=0: no fast poll", config.poll_interval_secs)
        } else {
            format!(
                "POLL_INTERVAL={}s FAST_POLL={}s PROBE_MAX={}s FULL_PASS_INTERVAL={}s{}",
                config.poll_interval_secs,
                config.fast_poll_secs,
                config.probe_max_secs,
                config.full_pass_secs,
                if config.lipc { "" } else { " (inactive: needs LIPC=1, plain POLL_INTERVAL passes)" }
            )
        },
    ));
    out.push(Check::new(
        "architecture",
        if env.machine.is_empty() || !env.machine.starts_with(std::env::consts::ARCH) {
            Level::Warn
        } else {
            Level::Ok
        },
        format!("machine {:?}, binary built for {}", env.machine, std::env::consts::ARCH),
    ));

    // lipc binaries: looked up, never executed.
    for name in ["lipc-get-prop", "lipc-set-prop", "lipc-wait-event"] {
        let found = find_in_path(name, &env.path_dirs);
        out.push(match (&found, config.lipc) {
            (Some(path), true) => Check::new("lipc", Level::Ok, format!("{name} at {}", path.display())),
            (None, true) if name == "lipc-wait-event" => {
                if config.home && config.fullscreen {
                    Check::new(
                        "lipc",
                        Level::Warn,
                        format!("{name} not in PATH: no page will fill the screen, and auto-return will not work"),
                    )
                } else if config.home && config.home_return {
                    Check::new(
                        "lipc",
                        Level::Warn,
                        format!("{name} not in PATH: auto-return will not work"),
                    )
                } else {
                    Check::new(
                        "lipc",
                        Level::Ok,
                        format!("{name} not in PATH (only auto-return and full screen need it)"),
                    )
                }
            }
            (None, true) => Check::new(
                "lipc",
                Level::Warn,
                format!("{name} not in PATH although LIPC=1 (calls will silently do nothing)"),
            ),
            (Some(path), false) => {
                Check::new("lipc", Level::Ok, format!("{name} at {} (unused: LIPC=0)", path.display()))
            }
            (None, false) => Check::new("lipc", Level::Ok, format!("{name} not in PATH (unused: LIPC=0)")),
        });
    }

    // Switches.
    for (name, on) in [
        ("AUTO_DOWNLOAD", config.auto_download),
        ("SDR_PUSH", config.sdr_push),
        ("SDR_APPLY", config.sdr_apply),
        ("REMOVALS", config.removals),
        ("THUMBNAILS", config.thumbnails),
        ("CLIPPINGS", config.clippings),
        ("LIPC", config.lipc),
        ("HOME", config.home),
        ("CATALOG", config.catalog),
        ("POSITIONS", config.positions),
        ("FULLSCREEN", config.fullscreen),
    ] {
        out.push(Check::new("switch", Level::Ok, format!("{name}={}", u8::from(on))));
    }
    out.push(match (config.hardening, hardening::COMPILED) {
        (false, false) => Check::new("hardening", Level::Ok, "off; not compiled into this binary"),
        (false, true) => Check::new("hardening", Level::Ok, "off (HARDENING not set); compiled in"),
        (true, false) => Check::new(
            "hardening",
            Level::Warn,
            "HARDENING=1 is set but this binary was built without the `hardening` feature: ignored",
        ),
        (true, true) => Check::new(
            "hardening",
            Level::Warn,
            "ENABLED and compiled in: writes /var/local and iptables on a verified firmware only",
        ),
    });

    out.extend(home_checks(config, env));

    out.push(if guard::locally_paused(config) {
        Check::new("pause", Level::Warn, format!("{} exists: passes do nothing", guard::pause_file(config).display()))
    } else {
        Check::new("pause", Level::Ok, format!("no {}", guard::pause_file(config).display()))
    });

    out.extend(lock_checks(&lock::default_paths()));
    out.push(Check::new(
        "pid-file",
        Level::Ok,
        "/var/run/kindled.pid, else /tmp/kindled.pid (written by the KUAL script, not by kindled)",
    ));

    if let Some(online) = online {
        out.extend(online_checks(online));
    }
    out
}

/// Folio Home rows. Read-only: no bind, no `/dev/urandom`, no runtime-file read.
fn home_checks(config: &Config, env: &Env) -> Vec<Check> {
    let mut out = Vec::new();
    let (warn, text) = crate::home::describe(config);
    out.push(Check::new(
        "home",
        if warn { Level::Warn } else { Level::Ok },
        text,
    ));
    for sentence in &config.home_rejected {
        out.push(Check::new("home-config", Level::Warn, sentence.clone()));
    }
    if config.home {
        let resolves = env.hosts.lines().any(|line| {
            let line = line.split('#').next().unwrap_or("");
            let mut fields = line.split_whitespace();
            fields.next() == Some("127.0.0.1") && fields.any(|name| name == "kindle")
        });
        out.push(if resolves {
            Check::new("home-hosts", Level::Ok, "kindle resolves to 127.0.0.1")
        } else {
            Check::new(
                "home-hosts",
                Level::Warn,
                "no '127.0.0.1 ... kindle' line in /etc/hosts: the browser cannot reach Folio Home",
            )
        });
        for path in crate::home::runtime_paths() {
            let writable = path
                .parent()
                .is_some_and(|p| p.is_dir() && access(p, libc::W_OK));
            out.push(Check::new(
                "home-runtime",
                if writable { Level::Ok } else { Level::Warn },
                format!(
                    "{} (tmpfs, {})",
                    path.display(),
                    if writable {
                        "directory writable"
                    } else {
                        "directory not writable"
                    }
                ),
            ));
        }
        out.push(Check::new(
            "home-cache",
            Level::Ok,
            match crate::home_cache::stats(config) {
                Some((titles, covers, _)) => {
                    format!(
                        "{}: {titles} titles, {covers} covers",
                        crate::home_cache::dir(config).display()
                    )
                }
                None => format!(
                    "{}: absent (created by the first pass)",
                    crate::home_cache::dir(config).display()
                ),
            },
        ));
    }
    out.extend(catalog_checks(config));
    // Reader positions: a warning when the switch is on without the two it
    // needs (nothing would ever be swapped). Off: one line.
    let (positions_warn, positions) = crate::home::positions_text(config);
    out.push(Check::new(
        "positions",
        if positions_warn { Level::Warn } else { Level::Ok },
        positions,
    ));
    // A known limit of 0.7.0: a book counts as in use for BOOK_IN_USE_SECS
    // after Folio Home opened it, not for as long as it stays open.
    if config.positions && config.sdr_apply {
        out.push(Check::new(
            "positions-apply",
            Level::Warn,
            "POSITIONS=1 with SDR_APPLY=1: a server state applied onto a sidecar that was put \
             aside and has just come back can be overwritten by the reader when the book is \
             closed; keep SDR_APPLY=0 while reader positions are on",
        ));
    }
    // Whatever the switch says: a slot file that is there decides what may
    // be done with its book, and one this build cannot read stops all of it.
    for (id, path) in crate::positions::unreadable_slots(config) {
        out.push(Check::new(
            "positions-slot",
            Level::Warn,
            format!(
                "{} cannot be read by this kindled (another version, damaged, or not a plain \
                 file): book {id} is not opened from Folio Home and its reading state is not \
                 synced, nor is the book removed, until the file is put right",
                path.display()
            ),
        ));
    }
    // Full screen: what it needs, and whether the X server is where it is
    // looked for. Nothing is said to it.
    let (screen_warn, screen) = crate::home::full_screen_text(config);
    out.push(Check::new(
        "fullscreen",
        if screen_warn { Level::Warn } else { Level::Ok },
        screen,
    ));
    // HOME=0: no stat of the launcher file either.
    if config.home {
        out.push(
            match crate::launcher::state_at(Path::new(crate::config::LAUNCHER_PATH)) {
                crate::launcher::LauncherState::Installed => {
                    Check::new("home-launcher", Level::Ok, "installed")
                }
                crate::launcher::LauncherState::NotInstalled => {
                    Check::new("home-launcher", Level::Ok, "not installed")
                }
                crate::launcher::LauncherState::Foreign => Check::new(
                    "home-launcher",
                    Level::Warn,
                    "present but not written by kindled",
                ),
            },
        );
    }
    out
}

/// One line per candidate lock directory, and a BLOCK when none is writable:
/// no pass can ever run then.
fn lock_checks(paths: &[PathBuf]) -> Vec<Check> {
    let mut out = Vec::new();
    let mut any_usable = false;
    for path in paths {
        let writable = path.parent().is_some_and(|p| p.is_dir() && access(p, libc::W_OK));
        any_usable |= writable;
        out.push(Check::new(
            "lock-file",
            if writable { Level::Ok } else { Level::Warn },
            format!("{} (tmpfs, {})", path.display(), if writable { "directory writable" } else { "directory not writable" }),
        ));
    }
    if !any_usable {
        out.push(Check::new(
            "lock-file",
            Level::Block,
            "no lock directory is writable: every pass refuses to run unlocked",
        ));
    }
    out
}

/// The catalog rows: off, on, or on but inactive without Folio Home; warnings
/// for the settings that make it less useful.
fn catalog_checks(config: &Config) -> Vec<Check> {
    let mut out = vec![Check::new(
        "catalog",
        if config.catalog && !config.home { Level::Warn } else { Level::Ok },
        crate::home::catalog_text(config),
    )];
    if config.catalog && config.home {
        if !config.lipc {
            out.push(Check::new(
                "catalog-lipc",
                Level::Warn,
                "CATALOG=1 with LIPC=0: books cannot be opened from the catalog",
            ));
        }
        if !config.removals {
            out.push(Check::new(
                "catalog-removals",
                Level::Ok,
                "REMOVALS=0: a book page only says that removal is switched off",
            ));
        }
    }
    out
}

/// The online row of the catalog: one read of the front screen.
pub fn catalog_online(config: &Config, probe: crate::catalog::Probe) -> Vec<Check> {
    use crate::catalog::Probe;
    if !(config.catalog && config.home) {
        return Vec::new();
    }
    let (level, text) = match probe {
        Probe::Ok => (Level::Ok, "the server answers the front screen"),
        Probe::Off => (Level::Warn, "switched off on the server for this device"),
        Probe::NoCatalog => (Level::Warn, "this server has no catalog (update Folio)"),
        Probe::Unauthorized => (Level::Warn, "the server refused this device's token"),
        Probe::Unreachable => (Level::Warn, "the server did not answer"),
        Probe::Unreadable => (Level::Warn, "the answer could not be read"),
    };
    vec![Check::new("catalog-online", level, text)]
}

fn online_checks(online: &Online) -> Vec<Check> {
    let manifest = match online {
        Ok(manifest) => manifest,
        Err(error) => return vec![Check::new("manifest", Level::Block, format!("fetch failed: {error}"))],
    };
    let mut out = Vec::new();
    out.push(match manifest.check_version() {
        Ok(()) => Check::new(
            "manifest-version",
            Level::Ok,
            manifest.version.map_or(String::new(), |version| version.to_string()),
        ),
        Err(_) => Check::new(
            "manifest-version",
            Level::Block,
            format!(
                "{} is not one of the {MIN_MANIFEST_VERSION}..={MAX_MANIFEST_VERSION} this \
                 kindled understands (every pass would do nothing)",
                manifest.version.map_or("<missing>".to_string(), |version| version.to_string())
            ),
        ),
    });
    out.push(if manifest.paused {
        Check::new("server-paused", Level::Warn, "the server asks this device to stand still")
    } else {
        Check::new("server-paused", Level::Ok, "false")
    });
    let skew = manifest.clock_skew_secs(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    );
    out.push(match skew {
        Some(secs) if sync::clock_ok(Some(secs)) => {
            Check::new("clock-skew", Level::Ok, format!("{secs}s (device minus server)"))
        }
        Some(secs) => Check::new(
            "clock-skew",
            Level::Warn,
            format!("{secs}s: server reading state is not applied while the clock is this far off (local state is still pushed)"),
        ),
        None => Check::new("clock-skew", Level::Warn, "unknown (manifest has no generated_at)"),
    });
    out
}

/// Print the report; `true` when nothing blocks.
pub fn report(checks: &[Check]) -> bool {
    for check in checks {
        println!("{}", check.line());
    }
    !checks.iter().any(|c| c.level == Level::Block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(tag: &str) -> (PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("kindled-doctor-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("base")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("base/config"), "SERVER_URL=http://h:1\n").unwrap();
        let mut config = Config::defaults("http://h:1", &root.join("base"), &root.join("docs/PC"));
        config.thumbnail_dir = root.join("thumbs");
        config.clippings_path = root.join("docs/My Clippings.txt");
        (root, config)
    }

    fn env(root: &Path, separate_mount: bool) -> Env {
        let dev = guard::device_of(root).unwrap();
        Env {
            firmware: Some("Kindle 5.19.2".into()),
            mounts: format!("rootfs / ext3 rw 0 0\n/dev/x {} vfat rw 0 0\n", root.display()),
            machine: std::env::consts::ARCH.to_string(),
            path_dirs: vec![],
            root_dev: Some(if separate_mount { dev + 1 } else { dev }),
            hosts: String::new(),
        }
    }

    fn level(checks: &[Check], label: &str, containing: &str) -> Level {
        checks
            .iter()
            .find(|c| c.label == label && c.detail.contains(containing))
            .unwrap_or_else(|| panic!("no {label} check containing {containing:?}: {checks:#?}"))
            .level
    }

    #[test]
    fn every_line_ends_in_a_level() {
        let (root, config) = fixture("lines");
        for check in checks(&config, &env(&root, true), None) {
            let line = check.line();
            assert!(
                line.ends_with("  OK") || line.ends_with("  WARN") || line.ends_with("  BLOCK"),
                "{line}"
            );
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn no_writable_lock_directory_blocks() {
        let missing = vec![PathBuf::from("/nonexistent-kindled-dir/a.lock")];
        assert!(lock_checks(&missing).iter().any(|c| c.level == Level::Block));
        let tmp = vec![std::env::temp_dir().join("kindled-doctor-test.lock")];
        assert!(lock_checks(&tmp).iter().all(|c| c.level != Level::Block));
    }

    #[test]
    fn a_healthy_userstore_has_no_block() {
        let (root, config) = fixture("healthy");
        let found = checks(&config, &env(&root, true), None);
        assert!(!found.iter().any(|c| c.level == Level::Block), "{found:#?}");
        assert_eq!(level(&found, "userstore", "separate mount"), Level::Ok);
        assert!(report(&found));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_userstore_on_the_root_device_blocks() {
        let (root, config) = fixture("rootfs");
        let found = checks(&config, &env(&root, false), None);
        assert_eq!(level(&found, "userstore", "root filesystem"), Level::Block);
        assert!(!report(&found));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn doctor_creates_nothing() {
        let (root, config) = fixture("readonly");
        let before: Vec<_> = walk(&root);
        checks(&config, &env(&root, true), None);
        assert_eq!(walk(&root), before);
        assert!(!config.document_dir.exists()); // missing dir is reported, not created
        fs::remove_dir_all(&root).unwrap();
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut found = vec![];
        for entry in fs::read_dir(dir).unwrap().flatten() {
            found.push(entry.path());
            if entry.path().is_dir() {
                found.extend(walk(&entry.path()));
            }
        }
        found.sort();
        found
    }

    #[test]
    fn firmware_fingerprint_mismatch_blocks() {
        let (root, config) = fixture("fp");
        State { firmware: Some("Kindle 5.18.0".into()), ..Default::default() }
            .save(&config.state_file)
            .unwrap();
        let found = checks(&config, &env(&root, true), None);
        assert_eq!(level(&found, "firmware", "differs"), Level::Block);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_fingerprint_file_is_shown_and_a_lost_one_blocks() {
        let (root, config) = fixture("fp-file");
        // Nothing yet, nothing delivered: fine, and it says where it will go.
        let found = checks(&config, &env(&root, true), None);
        assert_eq!(level(&found, "firmware", "firmware.accepted"), Level::Ok);
        assert_eq!(level(&found, "fingerprint", "absent"), Level::Ok);

        crate::state::write_firmware_file(&guard::firmware_file(&config), "Kindle 5.19.2").unwrap();
        let found = checks(&config, &env(&root, true), None);
        assert_eq!(level(&found, "firmware", "matches"), Level::Ok);
        assert_eq!(level(&found, "fingerprint", "Kindle 5.19.2"), Level::Ok);
        crate::state::write_firmware_file(&guard::firmware_file(&config), "Kindle 5.18.0").unwrap();
        assert_eq!(level(&checks(&config, &env(&root, true), None), "firmware", "differs"), Level::Block);

        // Books delivered, file gone: BLOCK with the way out.
        fs::remove_file(guard::firmware_file(&config)).unwrap();
        let mut state = State::default();
        state.books.insert("a".into(), Default::default());
        state.save(&config.state_file).unwrap();
        let found = checks(&config, &env(&root, true), None);
        assert_eq!(level(&found, "firmware", "accept-firmware"), Level::Block);
        assert_eq!(level(&found, "fingerprint", "missing"), Level::Block);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_poll_settings_are_listed() {
        let (root, mut config) = fixture("poll");
        let found = checks(&config, &env(&root, true), None);
        assert_eq!(level(&found, "poll", "PROBE_MAX=300s FULL_PASS_INTERVAL=1800s (inactive"), Level::Ok);
        config.lipc = true;
        assert_eq!(level(&checks(&config, &env(&root, true), None), "poll", "FAST_POLL=30s PROBE_MAX=300s"), Level::Ok);
        config.fast_poll_secs = 0;
        assert_eq!(level(&checks(&config, &env(&root, true), None), "poll", "no fast poll"), Level::Ok);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lipc_binaries_are_found_but_never_run() {
        let (root, mut config) = fixture("lipc");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let marker = root.join("ran");
        let script = bin.join("lipc-get-prop");
        fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut e = env(&root, true);
        e.path_dirs = vec![bin];
        config.lipc = true;
        let found = checks(&config, &e, None);
        assert_eq!(level(&found, "lipc", "lipc-get-prop at"), Level::Ok);
        assert_eq!(level(&found, "lipc", "lipc-set-prop not in PATH"), Level::Warn);
        assert!(!marker.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn switches_pause_and_hardening_are_listed() {
        let (root, config) = fixture("switches");
        fs::write(root.join("base/PAUSE"), b"").unwrap();
        let found = checks(&config, &env(&root, true), None);
        for name in ["SDR_PUSH=1", "SDR_APPLY=0", "REMOVALS=0", "THUMBNAILS=0", "CLIPPINGS=1", "LIPC=0", "AUTO_DOWNLOAD=1"] {
            assert_eq!(level(&found, "switch", name), Level::Ok);
        }
        assert_eq!(level(&found, "pause", "exists"), Level::Warn);
        assert!(found.iter().any(|c| c.label == "hardening"));
        assert!(found.iter().any(|c| c.label == "lock-file" && c.detail.contains("/var/run/kindled.lock")));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_home_rows_follow_the_switches_and_the_hosts_file() {
        let (root, mut config) = fixture("home-rows");
        let mut machine = env(&root, true);
        // HOME=0: one OK line, nothing about sockets or hosts.
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "home", "off (HOME=0)"), Level::Ok);
        assert!(!found
            .iter()
            .any(|c| matches!(c.label, "home-hosts" | "home-runtime" | "home-cache" | "home-launcher")));
        assert_eq!(level(&found, "switch", "HOME=0"), Level::Ok);
        // HOME=0 reads no /etc/hosts and stats no launcher.
        assert!(crate::doctor::Env::real(&config).hosts.is_empty());

        // HOME=1, LIPC=0: read-only warning; no /etc/hosts line: warning.
        config.home = true;
        config.home_rejected = vec!["HOME_LINK_2 ignored: not an https:// URL".into()];
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "home", "read-only"), Level::Warn);
        assert_eq!(
            level(&found, "home-config", "HOME_LINK_2 ignored"),
            Level::Warn
        );
        assert_eq!(
            level(&found, "home-hosts", "cannot reach Folio Home"),
            Level::Warn
        );
        assert!(found.iter().any(|c| c.label == "home-runtime"));
        assert_eq!(
            level(&found, "home-cache", "absent (created by the first pass)"),
            Level::Ok
        );

        // The hosts file names kindle (comments and other names do not count).
        for (hosts, ok) in [
            ("127.0.0.1 localhost kindle\n", true),
            ("127.0.0.1\tkindle # loopback\n", true),
            ("::1 localhost\n127.0.0.1 localhost\n", false),
            ("192.168.1.5 kindle\n", false),
            ("# 127.0.0.1 kindle\n", false),
            ("127.0.0.1 kindle2 mykindle\n", false),
        ] {
            machine.hosts = hosts.to_string();
            let found = checks(&config, &machine, None);
            let want = if ok { Level::Ok } else { Level::Warn };
            assert_eq!(level(&found, "home-hosts", ""), want, "{hosts:?}");
        }

        // lipc-wait-event: only auto-return needs it, and only with LIPC=1.
        config.lipc = true;
        config.home_return = true;
        let found = checks(&config, &machine, None);
        assert_eq!(
            level(
                &found,
                "lipc",
                "lipc-wait-event not in PATH: auto-return will not work"
            ),
            Level::Warn
        );
        config.home_return = false;
        let found = checks(&config, &machine, None);
        assert_eq!(
            level(
                &found,
                "lipc",
                "lipc-wait-event not in PATH (only auto-return"
            ),
            Level::Ok
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn online_checks_report_version_pause_and_skew() {
        let manifest: Manifest = serde_json::from_str(
            r#"{"version": 4, "paused": true, "generated_at": 1000000000, "items": []}"#,
        )
        .unwrap();
        let found = online_checks(&Ok(manifest));
        assert_eq!(level(&found, "manifest-version", "4"), Level::Ok);
        assert_eq!(level(&found, "server-paused", "stand still"), Level::Warn);
        assert_eq!(level(&found, "clock-skew", "not applied"), Level::Warn);

        let future: Manifest = serde_json::from_str(r#"{"version": 5, "items": []}"#).unwrap();
        assert_eq!(level(&online_checks(&Ok(future)), "manifest-version", "not one of"), Level::Block);
        let none: Manifest = serde_json::from_str(r#"{"items": []}"#).unwrap();
        assert_eq!(level(&online_checks(&Ok(none)), "manifest-version", "<missing>"), Level::Block);
        assert_eq!(level(&online_checks(&Err("down".into())), "manifest", "down"), Level::Block);
    }

    #[test]
    fn a_case_alias_with_another_inode_warns_and_one_with_the_same_inode_is_ok() {
        let (root, config) = fixture("case-alias");
        // Case-sensitive filesystem: no alias, nothing to report.
        assert!(case_alias_check(&config.config_path).is_none());
        // A different file under the upper-cased name stands in for a
        // filesystem that hands out per-spelling inodes.
        fs::write(root.join("base/CONFIG"), "x").unwrap();
        let check = case_alias_check(&config.config_path).unwrap();
        assert_eq!(check.level, Level::Warn, "{check:?}");
        fs::remove_file(root.join("base/CONFIG")).unwrap();
        fs::hard_link(&config.config_path, root.join("base/CONFIG")).unwrap();
        assert_eq!(case_alias_check(&config.config_path).unwrap().level, Level::Ok);
    }
    #[test]
    fn the_catalog_rows_follow_the_switches() {
        let (root, mut config) = fixture("catalog-rows");
        let machine = env(&root, true);
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "catalog", "off (CATALOG=0)"), Level::Ok);
        assert_eq!(level(&found, "switch", "CATALOG=0"), Level::Ok);
        assert!(!found.iter().any(|c| c.label.starts_with("catalog-")));

        config.catalog = true;
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "catalog", "inactive: needs HOME=1"), Level::Warn);

        config.home = true;
        config.lipc = false;
        config.removals = false;
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "catalog", "on"), Level::Ok);
        assert_eq!(level(&found, "catalog-lipc", "LIPC=0"), Level::Warn);
        assert_eq!(level(&found, "catalog-removals", "REMOVALS=0"), Level::Ok);
        config.lipc = true;
        config.removals = true;
        let found = checks(&config, &machine, None);
        assert!(!found.iter().any(|c| c.label.starts_with("catalog-")));
    }

    #[test]
    fn reader_positions_are_listed_and_warned_about_when_home_or_lipc_is_off() {
        let (root, mut config) = fixture("positions");
        let machine = env(&root, true);
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "switch", "POSITIONS=0"), Level::Ok);
        assert_eq!(level(&found, "positions", "off (POSITIONS=0)"), Level::Ok);

        // On without Folio Home, and on with Home but without LIPC: the
        // switch can never swap anything.
        config.positions = true;
        for (home, lipc) in [(false, false), (false, true), (true, false)] {
            (config.home, config.lipc) = (home, lipc);
            let found = checks(&config, &machine, None);
            assert_eq!(level(&found, "switch", "POSITIONS=1"), Level::Ok);
            assert_eq!(
                level(&found, "positions", "inactive: needs HOME=1 and LIPC=1"),
                Level::Warn,
                "HOME={home} LIPC={lipc}"
            );
        }
        // With both, it says whether there are readers to keep apart.
        (config.home, config.lipc) = (true, true);
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "positions", "on but not in force: needs two readers"), Level::Ok);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn full_screen_names_the_switch_it_lacks_and_says_whether_the_x_socket_is_there() {
        let (root, mut config) = fixture("fullscreen");
        let machine = env(&root, true);
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "switch", "FULLSCREEN=0"), Level::Ok);
        assert_eq!(level(&found, "fullscreen", "off (FULLSCREEN=0)"), Level::Ok);
        // What to do about bars that an earlier run left away.
        assert_eq!(level(&found, "fullscreen", "one start with FULLSCREEN=1"), Level::Ok);

        config.fullscreen = true;
        for (home, lipc, missing) in [
            (false, false, "on: needs HOME=1 and LIPC=1"),
            (false, true, "on: needs HOME=1"),
            (true, false, "on: needs LIPC=1"),
        ] {
            (config.home, config.lipc) = (home, lipc);
            let found = checks(&config, &machine, None);
            assert_eq!(level(&found, "fullscreen", missing), Level::Warn);
        }

        (config.home, config.lipc) = (true, true);
        config.x_socket = root.join("no-such-socket");
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "fullscreen", "on: no X socket at "), Level::Warn);
        // Without the event reader no page may take the whole screen.
        assert_eq!(level(&found, "lipc", "no page will fill the screen"), Level::Warn);
        let x = crate::screen::fake::FakeX::with_browser();
        config.x_socket = x.socket();
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "fullscreen", "on: the X socket is there"), Level::Ok);
        assert_eq!(x.connections(), 0, "doctor only looks at the socket");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reader_positions_together_with_sdr_apply_are_warned_about() {
        let (root, mut config) = fixture("positions-apply");
        let machine = env(&root, true);
        let warned = |config: &Config| {
            checks(config, &machine, None).iter().any(|c| c.label == "positions-apply")
        };
        // Either switch alone says nothing.
        for (positions, apply) in [(false, false), (true, false), (false, true)] {
            (config.positions, config.sdr_apply) = (positions, apply);
            assert!(!warned(&config), "POSITIONS={positions} SDR_APPLY={apply}");
        }
        (config.positions, config.sdr_apply) = (true, true);
        let found = checks(&config, &machine, None);
        assert_eq!(level(&found, "positions-apply", "keep SDR_APPLY=0"), Level::Warn);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_book_whose_slot_file_this_build_cannot_read_is_named_with_the_files_path() {
        use crate::positions;
        let (root, mut config) = fixture("slots");
        let machine = env(&root, true);
        let positions_dir = positions::root(&config);
        let slot_of = |id: &str| positions_dir.join(id).join(positions::SLOT_FILE);
        for id in ["good", "later", "torn", "odd"] {
            fs::create_dir_all(positions::book_dir(&config, id).unwrap()).unwrap();
        }
        fs::write(slot_of("good"), r#"{"version":1,"holder":"1","first":"1"}"#).unwrap();
        fs::write(slot_of("later"), r#"{"version":2,"holder":"1"}"#).unwrap();
        fs::write(slot_of("torn"), r#"{"version":1,"hol"#).unwrap();
        fs::create_dir_all(slot_of("odd")).unwrap();
        // A book that has no slot at all is a book nobody holds.
        fs::create_dir_all(positions::book_dir(&config, "none").unwrap()).unwrap();

        // Whatever the switch says: a slot that is there decides what a
        // pass may do with the book.
        for on in [false, true] {
            (config.positions, config.home, config.lipc) = (on, on, on);
            let found = checks(&config, &machine, None);
            let named: Vec<&Check> = found.iter().filter(|c| c.label == "positions-slot").collect();
            assert_eq!(named.len(), 3, "POSITIONS={on}: {named:#?}");
            for id in ["later", "torn", "odd"] {
                let path = slot_of(id).display().to_string();
                assert_eq!(level(&found, "positions-slot", &path), Level::Warn, "{id}");
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_online_catalog_row_says_what_the_one_call_found() {
        use crate::catalog::Probe;
        let (_root, mut config) = fixture("catalog-online");
        assert!(catalog_online(&config, Probe::Ok).is_empty());
        config.catalog = true;
        config.home = true;
        let row = |probe| catalog_online(&config, probe);
        assert_eq!(level(&row(Probe::Ok), "catalog-online", "answers"), Level::Ok);
        for (probe, words) in [
            (Probe::Off, "switched off on the server"),
            (Probe::NoCatalog, "no catalog"),
            (Probe::Unauthorized, "refused"),
            (Probe::Unreachable, "did not answer"),
            (Probe::Unreadable, "could not be read"),
        ] {
            assert_eq!(level(&row(probe), "catalog-online", words), Level::Warn);
        }
    }
}
