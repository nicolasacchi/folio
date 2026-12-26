//! `<base>/last-sync.txt`: the outcome of the most recent pass as plain
//! text, written atomically after every pass that did (or tried) anything.
//! Readable over USB or with any text viewer, and printed by
//! `kindled status` (the KUAL "Status" entry), with no dependency on the
//! server being reachable.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use crate::api::ApiError;
use crate::config::Config;
use crate::sync::SyncReport;
use crate::{device, guard, hardening};

/// How many error lines the file carries.
const MAX_ERROR_LINES: usize = 5;

pub fn path(config: &Config) -> PathBuf {
    config.base_dir.join("last-sync.txt")
}

fn features_line(config: &Config) -> String {
    let flags = [
        ("sdr_push", config.sdr_push),
        ("sdr_apply", config.sdr_apply),
        ("removals", config.removals),
        ("thumbnails", config.thumbnails),
        ("lipc", config.lipc),
        ("clippings", config.clippings),
        ("auto_download", config.auto_download),
        ("hardening", config.hardening && hardening::COMPILED),
        ("home", config.home),
        ("catalog", config.catalog),
        ("positions", config.positions),
    ];
    let mut line = flags
        .iter()
        .map(|(name, on)| format!("{name}={}", u8::from(*on)))
        .collect::<Vec<_>>()
        .join(" ");
    // Said only when switched on.
    if config.resume {
        line.push_str(" resume=1");
    }
    if config.keep_places {
        line.push_str(" keep_places=1");
    }
    if config.vocabulary {
        line.push_str(" vocabulary=1");
    }
    line
}

/// The file's content. `outcome` is the pass report, or the error that
/// ended the pass before there was one.
pub fn render(
    config: &Config,
    outcome: &Result<SyncReport, ApiError>,
    free_bytes: Option<u64>,
    now: &str,
    version: &str,
) -> String {
    let mut text = String::new();
    let mut line = |label: &str, value: String| text.push_str(&format!("{label}: {value}\n"));
    line("time", now.to_string());
    line("kindled", version.to_string());
    match outcome {
        Err(error) => {
            line("result", "FAILED before any work was done".into());
            line("error", error.to_string().chars().take(300).collect());
        }
        Ok(report) => {
            let result = if report.interrupted {
                "interrupted by a stop request"
            } else if report.halted {
                "stopped early (PAUSE file appeared or the userstore went away); state saved"
            } else if report.paused {
                "paused by the server (only the status report was sent)"
            } else if report.errors.is_empty() {
                "ok"
            } else {
                "finished with errors"
            };
            line("result", result.into());
            line(
                "counters",
                format!(
                    "downloaded={} adopted={} removed={} pushed={} applied={} errors={} skipped={}",
                    report.downloaded,
                    report.adopted,
                    report.removed,
                    report.pushed_states,
                    report.applied_states,
                    report.errors.len(),
                    report.skipped.len()
                ),
            );
            for error in report.errors.iter().take(MAX_ERROR_LINES) {
                line("error", error.chars().take(300).collect());
            }
            for (id, reason) in report.skipped.iter().take(20) {
                line("skipped", format!("{id} ({})", reason.as_str()));
            }
            line("orphans", report.orphans.len().to_string());
        }
    }
    line(
        "free space",
        free_bytes.map_or("unknown".into(), |bytes| format!("{} MB", bytes / (1024 * 1024))),
    );
    line("paused", if matches!(outcome, Ok(report) if report.paused) { "yes" } else { "no" }.into());
    line("features", features_line(config));
    text
}

/// Writes the file atomically (temp file in the same directory, fsync,
/// rename). Never creates directories: a missing base directory is an
/// error, not a reason to build one.
pub fn write(config: &Config, text: &str) -> io::Result<()> {
    let target = path(config);
    let tmp = target.with_extension("txt.tmp");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &target)
}

/// An idle daemon would otherwise recreate (temp file, fsync, rename) this
/// file every POLL_INTERVAL just to move the time line — hundreds of
/// userstore metadata updates a day, each a small corruption window on a
/// power cut. The file is left alone when its content is the same apart from
/// the time and free-space lines (both drift on their own) and it was
/// written within the last hour.
fn unchanged_recently(config: &Config, text: &str) -> bool {
    const REFRESH: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    let target = path(config);
    let fresh = fs::metadata(&target)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < REFRESH);
    fresh && fs::read_to_string(&target).is_ok_and(|old| same_but_time(&old, text))
}

fn same_but_time(a: &str, b: &str) -> bool {
    let body = |text: &str| -> Vec<String> {
        text.lines().filter(|line| !line.starts_with("time: ") && !line.starts_with("free space: ")).map(str::to_string).collect()
    };
    body(a) == body(b)
}

/// Records the outcome of a pass. Passes that touched nothing (lock busy,
/// userstore guard, local PAUSE) leave the previous file alone.
pub fn record(config: &Config, outcome: &Result<SyncReport, ApiError>) {
    if let Ok(report) = outcome {
        if report.skipped_locked || report.skipped_guard || report.paused_locally {
            return;
        }
    }
    let free = guard::nearest_existing(&config.document_dir).and_then(|dir| device::free_bytes(&dir));
    let text = render(config, outcome, free, &crate::log::timestamp(), &crate::version());
    if unchanged_recently(config, &text) {
        return;
    }
    if let Err(error) = write(config, &text) {
        logln!("could not write {}: {error}", path(config).display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Skip;

    fn config(dir: &std::path::Path) -> Config {
        Config::defaults("http://127.0.0.1:1", dir, dir)
    }

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kindled-lastsync-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn renders_counters_errors_skips_space_and_features() {
        let root = dir("render");
        let mut report = SyncReport { downloaded: 2, ..SyncReport::default() };
        report.errors.push("book (x): boom".into());
        report.skipped.push(("abc".into(), Skip::LowSpace));
        let text = render(&config(&root), &Ok(report), Some(5 * 1024 * 1024), "2026-01-02 03:04:05", "9.9");
        assert!(text.contains("time: 2026-01-02 03:04:05\n"), "{text}");
        assert!(text.contains("kindled: 9.9\n"));
        assert!(text.contains("result: finished with errors\n"));
        assert!(text.contains("downloaded=2 adopted=0 removed=0 pushed=0 applied=0 errors=1 skipped=1"));
        assert!(text.contains("error: book (x): boom\n"));
        assert!(text.contains("skipped: abc (low_space)\n"));
        assert!(text.contains("free space: 5 MB\n"));
        assert!(text.contains("paused: no\n"));
        assert!(text.contains("features: sdr_push=1 sdr_apply=0 removals=0"), "{text}");
        assert!(text.contains("catalog=0"), "{text}");
        assert!(text.contains("positions=0"), "{text}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn some_features_are_named_only_when_they_are_on() {
        let root = dir("render-resume");
        let mut config = config(&root);
        let text = |config: &Config| render(config, &Ok(SyncReport::default()), None, "now", "9.9");
        let off = text(&config);
        assert!(!off.contains("resume"), "{off}");
        config.resume = true;
        assert_eq!(text(&config), off.replace("positions=0\n", "positions=0 resume=1\n"));
        config.keep_places = true;
        assert_eq!(text(&config), off.replace("positions=0\n", "positions=0 resume=1 keep_places=1\n"));
        config.vocabulary = true;
        assert_eq!(
            text(&config),
            off.replace("positions=0\n", "positions=0 resume=1 keep_places=1 vocabulary=1\n")
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_pass_and_a_paused_pass_are_described() {
        let root = dir("failed");
        let failed = render(&config(&root), &Err(ApiError::Http("down".into())), None, "t", "v");
        assert!(failed.contains("result: FAILED before any work was done\n"));
        assert!(failed.contains("error: http error: down\n"));
        assert!(failed.contains("free space: unknown\n"));

        let paused = SyncReport { paused: true, ..SyncReport::default() };
        let text = render(&config(&root), &Ok(paused), None, "t", "v");
        assert!(text.contains("paused: yes\n"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_file_is_replaced_atomically_and_leaves_no_temp_file() {
        let root = dir("write");
        let config = config(&root);
        write(&config, "first\n").unwrap();
        write(&config, "second\n").unwrap();
        assert_eq!(fs::read_to_string(path(&config)).unwrap(), "second\n");
        let names: Vec<_> = fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("last-sync.txt")]);

        // Never creates the directory.
        let missing = Config::defaults("http://x", &root.join("nope"), &root);
        assert!(write(&missing, "x").is_err());
        assert!(!root.join("nope").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn passes_that_did_nothing_leave_the_file_alone() {
        let root = dir("quiet");
        let config = config(&root);
        for report in [
            SyncReport { skipped_locked: true, ..SyncReport::default() },
            SyncReport { skipped_guard: true, ..SyncReport::default() },
            SyncReport { paused_locally: true, ..SyncReport::default() },
        ] {
            record(&config, &Ok(report));
        }
        assert!(!path(&config).exists());
        record(&config, &Ok(SyncReport::default()));
        assert!(path(&config).exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_idle_pass_does_not_rewrite_the_file_but_a_change_does() {
        let root = dir("idle");
        let config = config(&root);
        let idle = Ok(SyncReport::default());
        record(&config, &idle);
        let first = fs::read_to_string(path(&config)).unwrap();
        // Age the file's time line: an identical pass leaves the bytes alone.
        fs::write(path(&config), first.replace("time: ", "time: 1999-")).unwrap();
        record(&config, &idle);
        assert!(fs::read_to_string(path(&config)).unwrap().contains("time: 1999-"));
        // A different result is written at once.
        record(&config, &Ok(SyncReport { downloaded: 1, ..SyncReport::default() }));
        let text = fs::read_to_string(path(&config)).unwrap();
        assert!(!text.contains("1999-") && text.contains("downloaded=1"), "{text}");
        fs::remove_dir_all(&root).unwrap();
    }
}
