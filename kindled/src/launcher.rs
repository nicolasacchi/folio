//! The Library launcher: a "scriptlet", a shell script in `/mnt/us/documents/`
//! that the stock Library lists like a book and runs when tapped. This one
//! only runs `kindled home open`, detached, so the Kindle browser comes up
//! on Folio Home; that command starts the daemon when none is running.
//!
//! Installing it is an explicit command (`kindled home install-launcher`),
//! never part of the daemon, `sync` or `init`. The file is ours only while it
//! carries the marker line; anything else at that name is never overwritten
//! and never deleted.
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

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::state;

/// Line 5 of the script: the proof that kindled wrote it.
pub const MARKER: &str = "# kindled-launcher: 1";

/// A 48x48 1-bit PNG (a black tile with a white F), 103 bytes.
const ICON_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAADAAAAAwAQAAAAB/ecQqAAAALklEQVR42mP4DwYMqNQDBiBgJ4Ni/P//AJHUD4gGrNT/P8RS+EwhmiLTt9iCDgA/UnPDEIEkzAAAAABJRU5ErkJggg==";

/// A scriptlet is never longer than this; reading a file to look for the
/// marker stops here.
const MAX_SCRIPT_BYTES: u64 = 64 * 1024;

/// The script text. The two paths are single-quoted for the shell, so a path
/// holding a quote or a line break is refused rather than escaped.
pub fn script(kindled: &Path, log: &Path) -> Result<String, String> {
    let quoted = |path: &Path| -> Result<String, String> {
        let text = path
            .to_str()
            .ok_or_else(|| format!("{} is not valid UTF-8", path.display()))?;
        if text.contains('\'') || text.chars().any(char::is_control) {
            return Err(format!(
                "{text:?} has a quote or a control character; not writing a script around it"
            ));
        }
        Ok(format!("'{text}'"))
    };
    Ok(format!(
        "#!/bin/sh\n\
         # Name: Folio\n\
         # Author: Folio (kindled)\n\
         # Icon: data:image/png;base64,{ICON_B64}\n\
         {MARKER}\n\
         # Opens Folio Home in the Kindle browser. Written by 'kindled home install-launcher';\n\
         # remove it with 'kindled home remove-launcher'. When Folio's background sync is\n\
         # not running (after a reboot, say), this starts it too.\n\
         setsid {} home open >> {} 2>&1 < /dev/null &\n",
        quoted(kindled)?,
        quoted(log)?
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherState {
    NotInstalled,
    /// Present and carrying our marker.
    Installed,
    /// Present but not ours (or not a regular file).
    Foreign,
}

/// Is `path` ours? Never follows a symlink.
pub fn state_at(path: &Path) -> LauncherState {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return LauncherState::NotInstalled;
    };
    if !meta.is_file() {
        return LauncherState::Foreign;
    }
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    else {
        return LauncherState::Foreign;
    };
    let mut bytes = Vec::new();
    if file.take(MAX_SCRIPT_BYTES).read_to_end(&mut bytes).is_err() {
        return LauncherState::Foreign;
    }
    let text = String::from_utf8_lossy(&bytes);
    if text.lines().take(8).any(|line| line == MARKER) {
        LauncherState::Installed
    } else {
        LauncherState::Foreign
    }
}

/// Writes `text` to `target` through `tmp` (same filesystem), unless
/// something that is not ours is there.
pub fn install_at(target: &Path, tmp: &Path, text: &str) -> Result<(), String> {
    if state_at(target) == LauncherState::Foreign {
        return Err(format!(
            "{} exists and was not written by kindled; not overwriting",
            target.display()
        ));
    }
    let written = (|| -> std::io::Result<()> {
        let mut file = state::create_nofollow(tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, target)
    })();
    written.map_err(|error| {
        let _ = fs::remove_file(tmp);
        format!("cannot write {}: {error}", target.display())
    })
}

/// Temp name used while writing the launcher, in the launcher's own
/// directory; dot-prefixed so the library does not list it.
pub const TMP_NAME: &str = ".Folio.sh.tmp";

/// What `install` did.
#[derive(Debug, PartialEq, Eq)]
pub struct Installed {
    pub target: PathBuf,
}

/// `kindled home install-launcher`: the script for this install's binary and
/// log, written to `target`, whose directory must exist and resolve under the
/// userstore `root`.
pub fn install(config: &Config, target: &Path, root: &Path) -> Result<Installed, String> {
    let text = script(
        &config.base_dir.join("kindled"),
        &config.base_dir.join("kindled.log"),
    )?;
    let parent = target
        .parent()
        .ok_or_else(|| format!("{} has no directory", target.display()))?;
    if !parent.is_dir() {
        return Err(format!(
            "{} does not exist; nothing written",
            parent.display()
        ));
    }
    let resolved = crate::config::resolve_path(parent)?;
    let root = fs::canonicalize(root)
        .map_err(|error| format!("userstore {} unusable: {error}", root.display()))?;
    if !resolved.starts_with(&root) {
        return Err(format!(
            "{} resolves outside the userstore; nothing written",
            parent.display()
        ));
    }
    // The temp file sits beside the target: on the Kindle's userstore (a
    // FUSE mount) a rename from another directory fails with EXDEV even
    // though both are on the same mount, while a rename within one works.
    install_at(target, &parent.join(TMP_NAME), &text)?;
    Ok(Installed {
        target: target.to_path_buf(),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Removed {
    Absent,
    Removed,
}

/// `kindled home remove-launcher`: only our own file goes.
pub fn remove_at(target: &Path) -> Result<Removed, String> {
    match state_at(target) {
        LauncherState::NotInstalled => Ok(Removed::Absent),
        LauncherState::Foreign => Err(format!(
            "{} was not written by kindled; leaving it alone",
            target.display()
        )),
        LauncherState::Installed => fs::remove_file(target)
            .map(|()| Removed::Removed)
            .map_err(|error| format!("cannot remove {}: {error}", target.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kindled-launcher-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn b64_decode(text: &str) -> Vec<u8> {
        let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0u32);
        for c in text.bytes().filter(|c| *c != b'=') {
            acc = (acc << 6) | table.iter().position(|t| *t == c).unwrap() as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        out
    }

    fn sample() -> String {
        script(
            Path::new("/mnt/us/privatecloud/kindled"),
            Path::new("/mnt/us/privatecloud/kindled.log"),
        )
        .unwrap()
    }

    #[test]
    fn the_script_has_the_scriptlet_header_the_marker_and_the_detached_command() {
        let text = sample();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "#!/bin/sh");
        assert_eq!(lines[1], "# Name: Folio");
        assert_eq!(lines[2], "# Author: Folio (kindled)");
        assert!(
            lines[3].starts_with("# Icon: data:image/png;base64,iVBORw0KGgo"),
            "{}",
            lines[3]
        );
        assert_eq!(lines[4], MARKER);
        assert_eq!(
            *lines.last().unwrap(),
            "setsid '/mnt/us/privatecloud/kindled' home open >> '/mnt/us/privatecloud/kindled.log' 2>&1 < /dev/null &"
        );
        assert!(text.ends_with('\n'));
        // Nothing else is started: one command line, the rest are comments.
        assert_eq!(lines.iter().filter(|l| !l.starts_with('#')).count(), 1);
        assert!(!text.contains("lipc"));
    }

    #[test]
    fn a_path_with_a_quote_or_a_line_break_is_refused() {
        for bad in [
            "/mnt/us/it's/kindled",
            "/mnt/us/a\nb/kindled",
            "/mnt/us/a\u{7}/kindled",
        ] {
            assert!(
                script(Path::new(bad), Path::new("/mnt/us/k.log")).is_err(),
                "{bad:?}"
            );
            assert!(
                script(Path::new("/mnt/us/kindled"), Path::new(bad)).is_err(),
                "{bad:?}"
            );
        }
        // Spaces are fine inside single quotes.
        assert!(script(
            Path::new("/mnt/us/my cloud/kindled"),
            Path::new("/mnt/us/my cloud/k.log")
        )
        .is_ok());
    }

    #[test]
    fn the_icon_is_a_48_pixel_one_bit_png() {
        let png = b64_decode(ICON_B64);
        assert_eq!(png.len(), 103);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 48); // width
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 48); // height
        assert_eq!((png[24], png[25]), (1, 0)); // 1 bit per pixel, grayscale
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        assert!(!ICON_B64.contains('\n'));
    }

    #[test]
    fn install_writes_replaces_its_own_and_refuses_anything_else() {
        let root = dir("install");
        let target = root.join("Folio.sh");
        let tmp = root.join("Folio.sh.tmp");
        let text = sample();
        assert_eq!(state_at(&target), LauncherState::NotInstalled);

        install_at(&target, &tmp, &text).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), text);
        assert_eq!(state_at(&target), LauncherState::Installed);
        assert!(!tmp.exists());

        // Re-installing over our own file replaces it.
        install_at(&target, &tmp, &format!("{text}# newer\n")).unwrap();
        assert!(fs::read_to_string(&target).unwrap().ends_with("# newer\n"));

        // A file somebody else wrote is never touched.
        fs::write(&target, "#!/bin/sh\n# Name: KOReader\n").unwrap();
        assert_eq!(state_at(&target), LauncherState::Foreign);
        let error = install_at(&target, &tmp, &text).unwrap_err();
        assert!(error.contains("not written by kindled"), "{error}");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "#!/bin/sh\n# Name: KOReader\n"
        );

        // A symlink at the name (even one pointing at our own script) is not ours to follow.
        fs::remove_file(&target).unwrap();
        let real = root.join("real.sh");
        fs::write(&real, &text).unwrap();
        std::os::unix::fs::symlink(&real, &target).unwrap();
        assert_eq!(state_at(&target), LauncherState::Foreign);
        assert!(install_at(&target, &tmp, &text).is_err());
        assert_eq!(fs::read_to_string(&real).unwrap(), text);
        // A directory at the name likewise.
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        assert_eq!(state_at(&target), LauncherState::Foreign);
        assert!(install_at(&target, &tmp, &text).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_planted_link_at_the_temp_name_is_not_written_through() {
        let root = dir("tmplink");
        let target = root.join("Folio.sh");
        let tmp = root.join("Folio.sh.tmp");
        let victim = root.join("victim");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        assert!(install_at(&target, &tmp, &sample()).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert!(!target.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remove_deletes_ours_leaves_foreign_and_accepts_absent() {
        let root = dir("remove");
        let target = root.join("Folio.sh");
        assert_eq!(remove_at(&target), Ok(Removed::Absent));
        install_at(&target, &root.join("t"), &sample()).unwrap();
        assert_eq!(remove_at(&target), Ok(Removed::Removed));
        assert!(!target.exists());

        fs::write(&target, "#!/bin/sh\n# Name: Folio\necho mine\n").unwrap();
        assert!(remove_at(&target).unwrap_err().contains("leaving it alone"));
        assert!(target.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn install_checks_the_directory_and_the_userstore_root() {
        let root = dir("userstore");
        let documents = root.join("documents");
        let base = root.join("privatecloud");
        fs::create_dir_all(&base).unwrap();
        let config = Config::defaults("http://h:1", &base, &documents.join("PrivateCloud"));

        // No documents directory: nothing is created.
        let target = documents.join("Folio.sh");
        let error = install(&config, &target, &root).unwrap_err();
        assert!(error.contains("does not exist"), "{error}");
        assert!(!documents.exists());

        fs::create_dir_all(&documents).unwrap();
        install(&config, &target, &root).unwrap();
        let text = fs::read_to_string(&target).unwrap();
        assert!(text.contains(&format!("'{}'", base.join("kindled").display())));
        assert!(text.contains(&format!("'{}'", base.join("kindled.log").display())));
        // The temp file is written beside the target, never in the base
        // directory, and is gone afterwards: only Folio.sh is left.
        assert!(!base.join("Folio.sh.tmp").exists());
        assert!(!documents.join(TMP_NAME).exists());
        assert_eq!(fs::read_dir(&documents).unwrap().count(), 1);

        // A directory that is a link out of the userstore is refused.
        let outside = dir("outside");
        fs::remove_file(&target).unwrap();
        fs::remove_dir(&documents).unwrap();
        std::os::unix::fs::symlink(&outside, &documents).unwrap();
        let error = install(&config, &target, &root).unwrap_err();
        assert!(error.contains("outside the userstore"), "{error}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }
}
