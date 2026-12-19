//! KEY=VALUE config at `/mnt/us/privatecloud/config`. The path and format
//! are inherited from the retired shell-agent prototype, which must NOT be
//! installed alongside kindled (its `init` would rewrite this file).

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Config {
    pub server_url: String,
    pub api_token: String,
    pub document_dir: PathBuf,
    pub state_file: PathBuf,
    pub poll_interval_secs: u64,
    /// While the device is awake, probe the tiny queue-version endpoint
    /// this often and sync immediately on change. 0 disables the fast
    /// path (plain POLL_INTERVAL sleeps).
    pub fast_poll_secs: u64,
    /// Ceiling of the adaptive server-probe interval (`PROBE_MAX`, default
    /// 300). The probe starts at FAST_POLL after any activity and doubles on
    /// each quiet probe up to this; 0 = probe every FAST_POLL like 0.3.0.
    pub probe_max_secs: u64,
    /// Safety-net full pass while probes keep working (`FULL_PASS_INTERVAL`,
    /// default 1800). Never below POLL_INTERVAL; 0 = a full pass every
    /// POLL_INTERVAL like 0.3.0.
    pub full_pass_secs: u64,
    pub auto_download: bool,
    /// The firmware's Library thumbnail cache.
    pub thumbnail_dir: PathBuf,
    /// Where the reader appends highlights/notes.
    pub clippings_path: PathBuf,
    /// Device-side opt-in (`HARDENING=1`) for the reader/experiment
    /// reconciliation in hardening.rs — the only code that touches anything
    /// outside the userstore (`/var/local` markers, `chattr`, `iptables`).
    /// Off by default: without it the daemon neither applies NOR reverts
    /// any of that, whatever policy the server sends.
    pub hardening: bool,
    /// The directory holding the config, state, log and the `PAUSE` sentinel.
    pub base_dir: PathBuf,
    /// The config file this was loaded from (the userstore guard re-checks
    /// it is still readable at the start of every pass).
    pub config_path: PathBuf,

    // ---- per-feature switches -------------------------------------------
    // Each one can only REDUCE what a pass does. SDR_PUSH and CLIPPINGS
    // default on (they only send data to the server); the rest default OFF
    // when the key is absent — a device nothing is verified on starts
    // conservative and the owner turns features on one at a time.
    /// Upload local `.sdr` reading state (`SDR_PUSH`, default on).
    pub sdr_push: bool,
    /// Upload `My Clippings.txt` (`CLIPPINGS`, default on).
    pub clippings: bool,
    /// Restore newer server reading state into the local `.sdr`
    /// (`SDR_APPLY`, default off).
    pub sdr_apply: bool,
    /// Delete books at the server's request (`REMOVALS`, default off).
    pub removals: bool,
    /// Install covers into the firmware thumbnail cache (`THUMBNAILS`,
    /// default off).
    pub thumbnails: bool,
    /// Spawn `lipc-set-prop` / `lipc-get-prop` at all (`LIPC`, default off).
    /// Off: no rescan requests, `awake()` is false (no fast poll), battery
    /// comes from /sys only.
    pub lipc: bool,
    /// Free space that must stay free after any write the daemon makes
    /// (`MIN_FREE_MB`, default 200).
    pub min_free_mb: u64,
    /// A book whose `.sdr` changed within this many seconds counts as open
    /// in the reader (`BOOK_IN_USE_SECS`, default 300, 0 = never): its file
    /// replacement, sidecar apply and removal wait. Detected from the
    /// sidecar mtime alone, no lipc.
    pub book_in_use_secs: u64,
}

pub const DEFAULT_MIN_FREE_MB: u64 = 200;
pub const DEFAULT_BOOK_IN_USE_SECS: u64 = 300;
pub const DEFAULT_PROBE_MAX_SECS: u64 = 300;
pub const DEFAULT_FULL_PASS_SECS: u64 = 1800;
/// Everything the daemon touches must live under this root.
pub const USERSTORE_ROOT: &str = "/mnt/us";

pub const DEFAULT_BASE_DIR: &str = "/mnt/us/privatecloud";
pub const DEFAULT_DOCUMENT_DIR: &str = "/mnt/us/documents/PrivateCloud";
pub const DEFAULT_THUMBNAIL_DIR: &str = "/mnt/us/system/thumbnails";
pub const DEFAULT_CLIPPINGS_PATH: &str = "/mnt/us/documents/My Clippings.txt";

impl Config {
    /// All defaults, rooted at `base_dir` / `document_dir`. `load_from`
    /// overrides what the file sets; tests start from this too.
    pub fn defaults(server_url: &str, base_dir: &Path, document_dir: &Path) -> Config {
        Config {
            server_url: server_url.trim_end_matches('/').to_string(),
            api_token: String::new(),
            document_dir: document_dir.to_path_buf(),
            state_file: base_dir.join("state.json"),
            poll_interval_secs: 300,
            fast_poll_secs: 30,
            probe_max_secs: DEFAULT_PROBE_MAX_SECS,
            full_pass_secs: DEFAULT_FULL_PASS_SECS,
            auto_download: true,
            thumbnail_dir: PathBuf::from(DEFAULT_THUMBNAIL_DIR),
            clippings_path: PathBuf::from(DEFAULT_CLIPPINGS_PATH),
            hardening: false,
            base_dir: base_dir.to_path_buf(),
            config_path: base_dir.join("config"),
            sdr_push: true,
            clippings: true,
            sdr_apply: false,
            removals: false,
            thumbnails: false,
            lipc: false,
            min_free_mb: DEFAULT_MIN_FREE_MB,
            book_in_use_secs: DEFAULT_BOOK_IN_USE_SECS,
        }
    }

    pub fn min_free_bytes(&self) -> u64 {
        self.min_free_mb.saturating_mul(1024 * 1024)
    }

    pub fn base_dir() -> PathBuf {
        std::env::var_os("PRIVATECLOUD_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_BASE_DIR))
    }

    pub fn path() -> PathBuf {
        Self::base_dir().join("config")
    }

    pub fn load() -> io::Result<Config> {
        Self::load_from(&Self::path())
    }

    /// Reads and validates the config. Strictly read-only: it never changes
    /// the file's permissions (see `tighten_permissions`).
    pub fn load_from(path: &Path) -> io::Result<Config> {
        let text = fs::read_to_string(path)?;
        let values = parse_key_values(&text);
        let base = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(Self::base_dir);

        let server_url = values
            .get("SERVER_URL")
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "SERVER_URL missing from config")
            })?;

        let mut config = Config::defaults(&server_url, &base, Path::new(DEFAULT_DOCUMENT_DIR));
        config.config_path = path.to_path_buf();
        config.api_token = values.get("API_TOKEN").cloned().unwrap_or_default();
        if let Some(dir) = values.get("DOCUMENT_DIR") {
            config.document_dir = PathBuf::from(dir);
        }
        if let Some(seconds) = values.get("POLL_INTERVAL").and_then(|s| s.parse().ok()) {
            config.poll_interval_secs = seconds;
        }
        if let Some(seconds) = values.get("FAST_POLL").and_then(|s| s.parse().ok()) {
            config.fast_poll_secs = seconds;
        }
        if let Some(seconds) = values.get("PROBE_MAX").and_then(|s| s.parse().ok()) {
            config.probe_max_secs = seconds;
        }
        if let Some(seconds) = values.get("FULL_PASS_INTERVAL").and_then(|s| s.parse().ok()) {
            config.full_pass_secs = seconds;
        }
        config.auto_download = enabled_unless_off(values.get("AUTO_DOWNLOAD"));
        if let Some(dir) = values.get("THUMBNAIL_DIR") {
            config.thumbnail_dir = PathBuf::from(dir);
        }
        if let Some(file) = values.get("CLIPPINGS_PATH") {
            config.clippings_path = PathBuf::from(file);
        }
        config.hardening = values.get("HARDENING").is_some_and(|s| is_enabled(s));
        config.sdr_push = enabled_unless_off(values.get("SDR_PUSH"));
        config.clippings = enabled_unless_off(values.get("CLIPPINGS"));
        config.sdr_apply = values.get("SDR_APPLY").is_some_and(|s| is_enabled(s));
        config.removals = values.get("REMOVALS").is_some_and(|s| is_enabled(s));
        config.thumbnails = values.get("THUMBNAILS").is_some_and(|s| is_enabled(s));
        config.lipc = values.get("LIPC").is_some_and(|s| is_enabled(s));
        if let Some(mb) = values.get("MIN_FREE_MB").and_then(|s| s.parse().ok()) {
            config.min_free_mb = mb;
        }
        if let Some(secs) = values.get("BOOK_IN_USE_SECS").and_then(|s| s.parse().ok()) {
            config.book_in_use_secs = secs;
        }

        // Unit tests run in temp directories; the real thing must stay
        // inside the userstore.
        #[cfg(not(test))]
        validate_paths(&config, Path::new(USERSTORE_ROOT))
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))?;
        Ok(config)
    }

    pub fn write_initial(server_url: &str, api_token: &str) -> io::Result<PathBuf> {
        let path = Self::path();
        #[cfg(not(test))]
        validate_base_dir(&Self::base_dir(), Path::new(USERSTORE_ROOT))
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))?;
        write_initial_at(&path, server_url, api_token)?;
        Ok(path)
    }
}

/// `init` creates the base directory — one level only, so a missing
/// userstore is an error, not a new directory tree on the rootfs — and
/// writes the private config file into it.
fn write_initial_at(path: &Path, server_url: &str, api_token: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.is_dir() {
            fs::create_dir(parent)?;
        }
    }
    let body = initial_body(server_url, api_token);
    write_private(path, body.as_bytes())
}

/// What `kindled init` writes: every switch, spelled out. Deliberately no
/// HARDENING line: that stays an explicit, manual opt-in (and only does
/// anything in a binary built with the `hardening` cargo feature).
fn initial_body(server_url: &str, api_token: &str) -> String {
    format!(
        "SERVER_URL={}\nAPI_TOKEN={}\nDOCUMENT_DIR={}\nPOLL_INTERVAL=300\n\
         # While the device is awake (needs LIPC=1): look for local changes every FAST_POLL\n\
         # seconds (free), probe the server on an interval that starts at FAST_POLL after any\n\
         # activity and doubles while quiet up to PROBE_MAX, and run a full pass every\n\
         # FULL_PASS_INTERVAL as a safety net. FAST_POLL=0 disables all of it; PROBE_MAX=0 probes\n\
         # every FAST_POLL; FULL_PASS_INTERVAL=0 runs a full pass every POLL_INTERVAL.\n\
         FAST_POLL={}\nPROBE_MAX={}\nFULL_PASS_INTERVAL={}\n\
         # Free space that must remain after any write (MB).\nMIN_FREE_MB={}\n\
         # A book whose reading state changed this recently (seconds) counts as open:\n\
         # its replacement, restore and removal wait. 0 = never wait.\nBOOK_IN_USE_SECS={}\n\
         # Feature switches. 1 = on, 0 = off. Turn the risky ones on one at a time.\n\
         # Download new books automatically.\nAUTO_DOWNLOAD=1\n\
         # Upload local reading position (.sdr) to the server.\nSDR_PUSH=1\n\
         # Upload My Clippings.txt to the server.\nCLIPPINGS=1\n\
         # Write newer server reading position into the local .sdr.\nSDR_APPLY=0\n\
         # Delete books when the server asks (eviction).\nREMOVALS=0\n\
         # Install server-rendered covers into the firmware thumbnail cache.\nTHUMBNAILS=0\n\
         # Run lipc-set-prop / lipc-get-prop (library rescan, awake + battery detection).\nLIPC=0\n",
        server_url.trim_end_matches('/'),
        api_token,
        DEFAULT_DOCUMENT_DIR,
        30,
        DEFAULT_PROBE_MAX_SECS,
        DEFAULT_FULL_PASS_SECS,
        DEFAULT_MIN_FREE_MB,
        DEFAULT_BOOK_IN_USE_SECS
    )
}

/// The config holds the device API token, so it must never be
/// world-readable: created 0600 regardless of umask.
fn write_private(path: &Path, body: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(body)
}

/// Fixes up configs left world-readable by the shell prototype or a
/// manual edit. Best-effort: a read-only filesystem must not block load.
///
/// Only `init`, `sync` and `daemon` call this; `status`, `doctor` and the
/// dry-run never change anything on disk.
#[cfg(unix)]
pub fn tighten_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.permissions().mode() & 0o777 == 0o600 {
        return;
    }
    let mut perms = meta.permissions();
    perms.set_mode(0o600);
    match fs::set_permissions(path, perms) {
        Ok(()) => logln!("config: tightened {} to 0600", path.display()),
        Err(error) => logln!("config: could not tighten {} to 0600: {error}", path.display()),
    }
}

/// `tighten_permissions`, but only the first time `done` is clear.
pub fn tighten_permissions_once(done: &std::sync::atomic::AtomicBool, path: &Path) {
    if !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
        tighten_permissions(path);
    }
}

#[cfg(not(unix))]
pub fn tighten_permissions(_path: &Path) {}

/// Strict opt-in parse: only an explicit `1`/`true`/`yes`/`on` enables.
/// Anything else — absent, empty, a typo — stays off.
fn is_enabled(value: &str) -> bool {
    ["1", "true", "yes", "on"]
        .iter()
        .any(|accepted| value.eq_ignore_ascii_case(accepted))
}

/// For switches that default ON: only an explicit off spelling disables.
fn enabled_unless_off(value: Option<&String>) -> bool {
    value.is_none_or(|s| {
        !["0", "false", "no", "off"].iter().any(|off| s.eq_ignore_ascii_case(off))
    })
}

/// `path` with symlinks resolved as far as it exists, the rest appended
/// lexically. Refuses relative paths and any `.`/`..` component, so a
/// not-yet-created directory can't smuggle its way out of the root.
pub(crate) fn resolve_path(path: &Path) -> Result<PathBuf, String> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(format!("{} is not an absolute path", path.display()));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(format!("{} contains . or .. components", path.display()));
    }
    let mut existing = path;
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match fs::canonicalize(existing) {
            Ok(mut resolved) => {
                resolved.extend(rest.iter().rev());
                return Ok(resolved);
            }
            Err(_) => {
                let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
                    return Err(format!("cannot resolve {}", path.display()));
                };
                rest.push(name);
                existing = parent;
            }
        }
    }
}

fn require_under(label: &str, path: &Path, root: &Path) -> Result<PathBuf, String> {
    let resolved = resolve_path(path).map_err(|e| format!("{label}: {e}"))?;
    if resolved.starts_with(root) {
        Ok(resolved)
    } else {
        Err(format!(
            "{label} {} resolves to {}, outside {}",
            path.display(),
            resolved.display(),
            USERSTORE_ROOT
        ))
    }
}

/// The userstore root must exist (a missing mount point fails closed).
fn canonical_root(root: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(root).map_err(|e| format!("userstore root {} unusable: {e}", root.display()))
}

/// The base directory must live under the userstore root.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn validate_base_dir(base: &Path, root: &Path) -> Result<(), String> {
    let root = canonical_root(root)?;
    require_under("base directory", base, &root).map(|_| ())
}

/// Every path the daemon writes must resolve under `root` (the userstore),
/// and DOCUMENT_DIR must be a dedicated subfolder: not the root, not the
/// firmware's own `documents` folder.
pub(crate) fn validate_paths(config: &Config, root: &Path) -> Result<(), String> {
    let root = canonical_root(root)?;
    require_under("base directory", &config.base_dir, &root)?;
    let documents = require_under("DOCUMENT_DIR", &config.document_dir, &root)?;
    require_under("THUMBNAIL_DIR", &config.thumbnail_dir, &root)?;
    require_under("CLIPPINGS_PATH", &config.clippings_path, &root)?;
    // Removals and replacements delete by server-supplied file name inside
    // DOCUMENT_DIR, so it must be a folder of its own below the firmware's
    // `documents` folder — never the userstore root, `documents` itself, or
    // a folder that holds kindled's own files or the firmware's (`system`,
    // `extensions`, ...).
    let strictly_below_documents =
        documents.starts_with(root.join("documents")) && documents != root.join("documents");
    if !strictly_below_documents {
        return Err(format!(
            "DOCUMENT_DIR {} must be a dedicated subfolder of {} (e.g. {}), not {}",
            config.document_dir.display(),
            root.join("documents").display(),
            DEFAULT_DOCUMENT_DIR,
            documents.display()
        ));
    }
    let base = resolve_path(&config.base_dir).map_err(|e| format!("base directory: {e}"))?;
    let thumbnails = resolve_path(&config.thumbnail_dir).map_err(|e| format!("THUMBNAIL_DIR: {e}"))?;
    if documents == base || documents == thumbnails || base.starts_with(&documents) || thumbnails.starts_with(&documents) {
        return Err(format!(
            "DOCUMENT_DIR {} must not contain (or be) kindled's own folder or the thumbnail \
             folder",
            config.document_dir.display()
        ));
    }
    Ok(())
}

fn parse_key_values(text: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            values.insert(key.trim().to_string(), value.to_string());
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_values_with_comments_and_quotes() {
        let values = parse_key_values(
            "# comment\nSERVER_URL=\"http://h:1\"\n\nAPI_TOKEN=abc\nBAD LINE\nPOLL_INTERVAL=60\n",
        );
        assert_eq!(values.get("SERVER_URL").unwrap(), "http://h:1");
        assert_eq!(values.get("API_TOKEN").unwrap(), "abc");
        assert_eq!(values.get("POLL_INTERVAL").unwrap(), "60");
        assert!(!values.contains_key("BAD LINE"));
    }

    #[test]
    fn load_from_reads_full_config() {
        let dir = std::env::temp_dir().join(format!("kindled-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");
        fs::write(
            &path,
            "SERVER_URL=http://192.0.2.1:3000/\nAPI_TOKEN=tok\nAUTO_DOWNLOAD=0\n",
        )
        .unwrap();

        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.server_url, "http://192.0.2.1:3000");
        assert_eq!(config.api_token, "tok");
        assert!(!config.auto_download);
        assert_eq!(config.poll_interval_secs, 300);
        // HARDENING absent -> off.
        assert!(!config.hardening);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hardening_is_off_unless_explicitly_enabled() {
        let dir = std::env::temp_dir().join(format!("kindled-test-hard-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");
        let load = |line: &str| {
            fs::write(&path, format!("SERVER_URL=http://h:1\n{line}\n")).unwrap();
            Config::load_from(&path).unwrap().hardening
        };

        assert!(!load(""));
        assert!(!load("HARDENING="));
        assert!(!load("HARDENING=0"));
        assert!(!load("HARDENING=false"));
        assert!(!load("HARDENING=enabled")); // not an accepted spelling
        assert!(!load("# HARDENING=1"));
        assert!(load("HARDENING=1"));
        assert!(load("HARDENING=true"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn initial_config_does_not_enable_hardening() {
        let values = parse_key_values(&initial_body("http://h:1/", "tok"));
        assert_eq!(values.get("SERVER_URL").unwrap(), "http://h:1");
        assert_eq!(values.get("API_TOKEN").unwrap(), "tok");
        assert!(!values.contains_key("HARDENING"));
    }

    #[test]
    fn the_poll_keys_default_and_parse_and_init_writes_them() {
        let dir = std::env::temp_dir().join(format!("kindled-test-poll-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");
        fs::write(&path, "SERVER_URL=http://h:1\n").unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!((config.fast_poll_secs, config.probe_max_secs, config.full_pass_secs), (30, 300, 1800));

        fs::write(&path, "SERVER_URL=http://h:1\nPROBE_MAX=120\nFULL_PASS_INTERVAL=900\nFAST_POLL=10\n").unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!((config.fast_poll_secs, config.probe_max_secs, config.full_pass_secs), (10, 120, 900));
        // A typo keeps the default.
        fs::write(&path, "SERVER_URL=http://h:1\nPROBE_MAX=soon\n").unwrap();
        assert_eq!(Config::load_from(&path).unwrap().probe_max_secs, 300);

        // `init` spells the three keys out, and the file it writes loads back.
        let values = parse_key_values(&initial_body("http://h:1", "tok"));
        assert_eq!(values.get("FAST_POLL").unwrap(), "30");
        assert_eq!(values.get("PROBE_MAX").unwrap(), "300");
        assert_eq!(values.get("FULL_PASS_INTERVAL").unwrap(), "1800");
        fs::write(&path, initial_body("http://h:1", "tok")).unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!((config.fast_poll_secs, config.probe_max_secs, config.full_pass_secs), (30, 300, 1800));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_private_creates_file_with_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kindled-test-mode-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");

        write_private(&path, b"SERVER_URL=http://h:1\n").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn load_does_not_chmod_but_tighten_permissions_does() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("kindled-test-tighten-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");
        fs::write(&path, "SERVER_URL=http://h:1\nAPI_TOKEN=tok\n").unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&path, perms).unwrap();

        // Loading is read-only: it must not touch the mode.
        Config::load_from(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);

        // Only the explicit tightening step changes it.
        tighten_permissions(&path);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_permission_fix_up_runs_once_per_process() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("kindled-test-tighten-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let file = root.join("config");
        fs::write(&file, b"x").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let done = std::sync::atomic::AtomicBool::new(false);

        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        tighten_permissions_once(&done, &file);
        assert_eq!(mode(&file), 0o600);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        tighten_permissions_once(&done, &file);
        assert_eq!(mode(&file), 0o644, "tried again on a later pass");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn init_creates_one_directory_level_and_never_a_tree() {
        let root = std::env::temp_dir().join(format!("kindled-test-init-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // The userstore itself is missing: nothing may be built.
        let deep = root.join("not-mounted").join("privatecloud").join("config");
        assert!(write_initial_at(&deep, "http://h:1", "t").is_err());
        assert!(!root.join("not-mounted").exists(), "init built a directory tree");

        // The base directory alone is created.
        let shallow = root.join("privatecloud").join("config");
        write_initial_at(&shallow, "http://h:1", "t").unwrap();
        assert!(shallow.is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn switches_default_conservatively_and_parse_strictly() {
        let dir = std::env::temp_dir().join(format!("kindled-test-switch-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");
        let load = |extra: &str| {
            fs::write(&path, format!("SERVER_URL=http://h:1\n{extra}\n")).unwrap();
            Config::load_from(&path).unwrap()
        };

        let bare = load("");
        assert!(bare.sdr_push && bare.clippings && bare.auto_download);
        assert!(!bare.sdr_apply && !bare.removals && !bare.thumbnails && !bare.lipc);
        assert_eq!(bare.min_free_mb, 200);
        assert_eq!(bare.book_in_use_secs, 300);
        assert_eq!(bare.base_dir, dir);
        assert_eq!(bare.config_path, path);

        let all = load("SDR_APPLY=1\nREMOVALS=yes\nTHUMBNAILS=true\nLIPC=on\nMIN_FREE_MB=50\nBOOK_IN_USE_SECS=60");
        assert!(all.sdr_apply && all.removals && all.thumbnails && all.lipc);
        assert_eq!(all.min_free_mb, 50);
        assert_eq!(all.book_in_use_secs, 60);
        assert_eq!(all.min_free_bytes(), 50 * 1024 * 1024);

        let typo = load("LIPC=enabled\nSDR_APPLY=\nREMOVALS=2");
        assert!(!typo.lipc && !typo.sdr_apply && !typo.removals);

        let off = load("SDR_PUSH=0\nCLIPPINGS=false\nAUTO_DOWNLOAD=0");
        assert!(!off.sdr_push && !off.clippings && !off.auto_download);
        for spelling in ["off", "no", "OFF", "False"] {
            let c = load(&format!("AUTO_DOWNLOAD={spelling}"));
            assert!(!c.auto_download, "AUTO_DOWNLOAD={spelling}");
        }
        let odd = load("SDR_PUSH=maybe");
        assert!(odd.sdr_push); // only an explicit off disables a default-on switch

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn initial_config_lists_every_switch_and_loads_back() {
        let body = initial_body("http://h:1/", "tok");
        let values = parse_key_values(&body);
        for key in [
            "AUTO_DOWNLOAD", "SDR_PUSH", "CLIPPINGS", "SDR_APPLY", "REMOVALS", "THUMBNAILS",
            "LIPC", "MIN_FREE_MB", "BOOK_IN_USE_SECS",
        ] {
            assert!(values.contains_key(key), "template lacks {key}");
            assert!(body.contains(&format!("\n{key}=")), "{key} not on its own line");
        }
        // The template starts a new device in the conservative mode.
        assert_eq!(values.get("SDR_APPLY").unwrap(), "0");
        assert_eq!(values.get("LIPC").unwrap(), "0");
    }

    fn userstore_fixture(tag: &str) -> (PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("kindled-test-root-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("documents")).unwrap();
        fs::create_dir_all(root.join("privatecloud")).unwrap();
        let mut config = Config::defaults(
            "http://h:1",
            &root.join("privatecloud"),
            &root.join("documents/PrivateCloud"),
        );
        config.thumbnail_dir = root.join("system/thumbnails");
        config.clippings_path = root.join("documents/My Clippings.txt");
        (root, config)
    }

    #[test]
    fn paths_under_the_userstore_root_are_accepted() {
        let (root, config) = userstore_fixture("ok");
        assert_eq!(validate_paths(&config, &root), Ok(()));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn paths_outside_the_userstore_root_are_refused() {
        let (root, config) = userstore_fixture("out");
        let other = std::env::temp_dir();
        for mutate in [
            (|c: &mut Config, o: &Path| c.document_dir = o.join("elsewhere")) as fn(&mut Config, &Path),
            |c, o| c.thumbnail_dir = o.join("thumbs"),
            |c, o| c.clippings_path = o.join("clip.txt"),
            |c, o| c.base_dir = o.join("base"),
            |c, _| c.document_dir = PathBuf::from("/etc/kindled"),
            |c, _| c.document_dir = PathBuf::from("relative/docs"),
        ] {
            let mut bad = config.clone();
            mutate(&mut bad, &other);
            assert!(validate_paths(&bad, &root).is_err(), "{bad:?}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dot_dot_and_symlink_escapes_are_refused() {
        let (root, mut config) = userstore_fixture("escape");
        config.document_dir = root.join("documents/../../escape");
        assert!(validate_paths(&config, &root).is_err());

        #[cfg(unix)]
        {
            let outside = std::env::temp_dir().join(format!("kindled-test-outside-{}", std::process::id()));
            fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
            config.document_dir = root.join("link/PrivateCloud");
            assert!(validate_paths(&config, &root).is_err());
            fs::remove_dir_all(&outside).unwrap();
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn document_dir_must_be_a_dedicated_subfolder() {
        let (root, mut config) = userstore_fixture("dedicated");
        config.document_dir = root.clone();
        assert!(validate_paths(&config, &root).unwrap_err().contains("dedicated"));
        config.document_dir = root.join("documents");
        assert!(validate_paths(&config, &root).unwrap_err().contains("dedicated"));
        config.document_dir = root.join("documents/PrivateCloud");
        assert!(validate_paths(&config, &root).is_ok());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn document_dir_may_not_be_kindleds_own_or_the_firmwares_folder() {
        // Removals and replacements delete by server-supplied name there.
        let (root, config) = userstore_fixture("not-own");
        for bad in ["privatecloud", "system", "system/thumbnails", "extensions", "documents/../system"] {
            let mut config = config.clone();
            config.document_dir = root.join(bad);
            assert!(validate_paths(&config, &root).is_err(), "{bad}");
        }
        // A folder that would CONTAIN kindled's own folder is just as bad.
        let mut config = config.clone();
        config.base_dir = root.join("documents/PrivateCloud/base");
        config.document_dir = root.join("documents/PrivateCloud");
        assert!(validate_paths(&config, &root).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn init_may_only_use_a_base_dir_under_the_userstore() {
        let (root, config) = userstore_fixture("init-base");
        assert!(validate_base_dir(&config.base_dir, &root).is_ok());
        assert!(validate_base_dir(&std::env::temp_dir().join("elsewhere"), &root).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_missing_userstore_root_refuses() {
        let (root, config) = userstore_fixture("missing");
        let gone = root.join("not-mounted");
        assert!(validate_paths(&config, &gone).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
