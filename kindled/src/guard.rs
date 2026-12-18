//! Fail-closed checks that run before the daemon writes anything:
//!
//!   * the userstore guard — is `/mnt/us` really mounted (config still
//!     readable, DOCUMENT_DIR's nearest existing ancestor on a different
//!     device than `/`)? Without it a missing mount would turn every write
//!     into a write on the rootfs;
//!   * the local pause sentinel `<base>/PAUSE`;
//!   * the firmware fingerprint comparison;
//!   * `/proc/mounts` lookup for `doctor`.
//!
//! Everything here only reads.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::config::Config;

/// The device (`st_dev`) holding `path`.
pub fn device_of(path: &Path) -> std::io::Result<u64> {
    fs::metadata(path).map(|meta| meta.dev())
}

/// `path`, or its closest ancestor that exists.
pub fn nearest_existing(path: &Path) -> Option<PathBuf> {
    path.ancestors().find(|p| fs::symlink_metadata(p).is_ok()).map(Path::to_path_buf)
}

/// The userstore guard against the real `/`.
pub fn userstore_check(config: &Config) -> Result<(), String> {
    let root_dev = device_of(Path::new("/")).map_err(|e| format!("cannot stat /: {e}"))?;
    userstore_check_against(config, root_dev)
}

/// The guard with the root device injected (tests). `Err` carries the
/// one-line reason; callers do nothing else — no state load, no writes, no
/// report — and do not count it as a network failure.
pub fn userstore_check_against(config: &Config, root_dev: u64) -> Result<(), String> {
    fs::File::open(&config.config_path).map_err(|e| {
        format!("config {} is not readable ({e})", config.config_path.display())
    })?;
    for (label, path) in [("base directory", &config.base_dir), ("DOCUMENT_DIR", &config.document_dir)] {
        let anchor = nearest_existing(path)
            .ok_or_else(|| format!("{label} {} has no existing ancestor", path.display()))?;
        let dev = device_of(&anchor)
            .map_err(|e| format!("cannot stat {} ({e})", anchor.display()))?;
        if dev == root_dev {
            return Err(format!(
                "{label} {} is on the root filesystem (nearest existing ancestor {}): \
                 the userstore does not look mounted",
                path.display(),
                anchor.display()
            ));
        }
    }
    if !config.base_dir.is_dir() {
        return Err(format!("base directory {} does not exist", config.base_dir.display()));
    }
    Ok(())
}

/// The local pause sentinel: a file named `PAUSE` in the base directory
/// (create or delete it from a file manager over USB).
pub fn pause_file(config: &Config) -> PathBuf {
    config.base_dir.join("PAUSE")
}

pub fn locally_paused(config: &Config) -> bool {
    fs::symlink_metadata(pause_file(config)).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareGate {
    /// Nothing recorded yet and the firmware is known: record it after the
    /// first successful real pass.
    Record(String),
    /// Same as recorded.
    Match,
    /// Different from (or no longer readable against) the recorded string.
    Mismatch(String),
    /// Nothing recorded and nothing readable: nothing to compare.
    Unchecked,
}

pub fn firmware_gate(recorded: Option<&str>, observed: Option<&str>) -> FirmwareGate {
    match (recorded, observed) {
        (None, Some(now)) => FirmwareGate::Record(now.to_string()),
        (None, None) => FirmwareGate::Unchecked,
        (Some(was), Some(now)) if was == now => FirmwareGate::Match,
        (Some(was), now) => FirmwareGate::Mismatch(format!(
            "firmware changed (recorded {was:?}, now {:?}); refusing every write until you \
             check the device and run `kindled accept-firmware`",
            now.unwrap_or("<unreadable>")
        )),
    }
}

/// (mount point, filesystem type) of the mount holding `path`, from the
/// text of /proc/mounts: the longest mount point that is a path prefix.
pub fn filesystem_for(path: &Path, mounts: &str) -> Option<(String, String)> {
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _device = fields.next()?;
            let mount_point = fields.next()?.replace("\\040", " ");
            let fs_type = fields.next()?.to_string();
            path.starts_with(&mount_point).then_some((mount_point, fs_type))
        })
        .max_by_key(|(mount_point, _)| mount_point.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> (PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("kindled-guard-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("base")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("base/config"), "SERVER_URL=http://h:1\n").unwrap();
        let config = Config::defaults("http://h:1", &root.join("base"), &root.join("docs/PC"));
        (root, config)
    }

    #[test]
    fn passes_when_everything_sits_on_another_device_than_root() {
        let (root, config) = fixture("ok");
        let dev = device_of(&root).unwrap();
        // Pretend `/` is some other device.
        assert_eq!(userstore_check_against(&config, dev + 1), Ok(()));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn refuses_when_the_document_dir_is_on_the_root_device() {
        let (root, config) = fixture("rootfs");
        let dev = device_of(&root).unwrap();
        let error = userstore_check_against(&config, dev).unwrap_err();
        assert!(error.contains("does not look mounted"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn refuses_when_the_config_file_is_gone() {
        let (root, config) = fixture("noconfig");
        fs::remove_file(&config.config_path).unwrap();
        let dev = device_of(&root).unwrap();
        let error = userstore_check_against(&config, dev + 1).unwrap_err();
        assert!(error.contains("not readable"), "{error}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_real_root_check_is_wired_to_stat_of_slash() {
        // The temp dir may or may not be a separate mount, but the call
        // must work and agree with the injected form.
        let (root, config) = fixture("real");
        let root_dev = device_of(Path::new("/")).unwrap();
        assert_eq!(userstore_check(&config), userstore_check_against(&config, root_dev));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nearest_existing_walks_up_to_a_real_directory() {
        let (root, _) = fixture("nearest");
        assert_eq!(nearest_existing(&root.join("docs/a/b/c")), Some(root.join("docs")));
        assert_eq!(nearest_existing(&root.join("docs")), Some(root.join("docs")));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pause_sentinel_is_a_file_named_pause_in_the_base_dir() {
        let (root, config) = fixture("pause");
        assert!(!locally_paused(&config));
        fs::write(root.join("base/PAUSE"), b"").unwrap();
        assert!(locally_paused(&config));
        assert_eq!(pause_file(&config), root.join("base/PAUSE"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn firmware_gate_covers_every_case() {
        assert_eq!(firmware_gate(None, Some("a")), FirmwareGate::Record("a".into()));
        assert_eq!(firmware_gate(None, None), FirmwareGate::Unchecked);
        assert_eq!(firmware_gate(Some("a"), Some("a")), FirmwareGate::Match);
        assert!(matches!(firmware_gate(Some("a"), Some("b")), FirmwareGate::Mismatch(_)));
        assert!(matches!(firmware_gate(Some("a"), None), FirmwareGate::Mismatch(_)));
    }

    #[test]
    fn filesystem_lookup_takes_the_longest_mount_prefix() {
        let mounts = "rootfs / ext3 rw 0 0\n/dev/mmcblk0p4 /mnt/us vfat rw 0 0\ntmpfs /var/run tmpfs rw 0 0\n";
        assert_eq!(
            filesystem_for(Path::new("/mnt/us/documents/PC"), mounts),
            Some(("/mnt/us".into(), "vfat".into()))
        );
        assert_eq!(
            filesystem_for(Path::new("/mnt/usx/y"), mounts),
            Some(("/".into(), "ext3".into()))
        );
        assert_eq!(filesystem_for(Path::new("/x"), ""), None);
    }
}
