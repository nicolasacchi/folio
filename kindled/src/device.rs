//! Device telemetry for the status report: storage, battery, firmware,
//! serial. Everything is best-effort — off-device (tests, dev host) the
//! Kindle-specific sources are simply absent and fields come back None.

use std::ffi::{CStr, CString};
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use crate::config::Config;
use crate::lipc;

#[derive(Debug, Default)]
pub struct DeviceInfo {
    pub free_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub battery_percent: Option<i64>,
    pub firmware_version: Option<String>,
    pub serial: Option<String>,
    pub lan_address: Option<Ipv4Addr>,
}

/// `allow_lipc` is false for passes that must not spawn anything (paused,
/// frozen): the battery then comes from /sys only.
pub fn collect(config: &Config, allow_lipc: bool) -> DeviceInfo {
    let (free_bytes, total_bytes) = match statvfs(&config.document_dir) {
        Some(pair) => (Some(pair.0), Some(pair.1)),
        None => (None, None),
    };
    DeviceInfo {
        free_bytes,
        total_bytes,
        battery_percent: battery_percent(config, allow_lipc),
        firmware_version: firmware_version(),
        serial: serial(),
        lan_address: lan_address(),
    }
}

/// The Kindle's address in the network at home, read anew each time: the
/// router may give it another one whenever Wi-Fi comes back.
#[cfg(not(test))]
pub fn lan_address() -> Option<Ipv4Addr> {
    wifi_address(Interfaces::read()?.ipv4())
}

// The machine the tests run on may have Wi-Fi or not: they say so themselves.
#[cfg(test)]
thread_local! {
    pub static LAN_ADDRESS: std::cell::Cell<Option<Ipv4Addr>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub fn lan_address() -> Option<Ipv4Addr> {
    LAN_ADDRESS.get()
}

/// By name, so that neither loopback nor the network over a USB cable is
/// taken for it.
fn wifi_address<'a>(
    interfaces: impl IntoIterator<Item = (&'a [u8], bool, Ipv4Addr)>,
) -> Option<Ipv4Addr> {
    interfaces
        .into_iter()
        .find(|(name, up, _)| *up && name.starts_with(b"wlan"))
        .map(|(_, _, address)| address)
}

/// The list `getifaddrs` makes, freed with this.
struct Interfaces(*mut libc::ifaddrs);

impl Interfaces {
    fn read() -> Option<Interfaces> {
        let mut first = std::ptr::null_mut();
        // SAFETY: `first` is a place for the pointer; it is freed in `drop`.
        (unsafe { libc::getifaddrs(&mut first) } == 0).then_some(Interfaces(first))
    }

    /// `(name, is it up, address)` for every IPv4 address there is.
    fn ipv4(&self) -> impl Iterator<Item = (&[u8], bool, Ipv4Addr)> {
        // SAFETY: the entries, their names and their addresses live as long as
        // the list, which `self` holds. An entry may come without an address;
        // one of the family AF_INET is a `sockaddr_in`.
        let entry = |at: *mut libc::ifaddrs| unsafe { at.as_ref() };
        std::iter::successors(entry(self.0), move |one| entry(one.ifa_next)).filter_map(|one| unsafe {
            let family = one.ifa_addr.as_ref()?.sa_family;
            if libc::c_int::from(family) != libc::AF_INET {
                return None;
            }
            let address = std::ptr::read_unaligned(one.ifa_addr.cast::<libc::sockaddr_in>());
            Some((
                CStr::from_ptr(one.ifa_name).to_bytes(),
                one.ifa_flags & libc::IFF_UP as libc::c_uint != 0,
                Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()),
            ))
        })
    }
}

impl Drop for Interfaces {
    fn drop(&mut self) {
        // SAFETY: from `getifaddrs`, and freed only here.
        unsafe { libc::freeifaddrs(self.0) }
    }
}

/// Free bytes on the filesystem holding `path` — a single statvfs syscall,
/// cheap enough to call before every download to avoid failing mid-write on
/// ENOSPC.
pub fn free_bytes(path: &Path) -> Option<u64> {
    statvfs(path).map(|(free, _total)| free)
}

/// (free, total) in bytes for the filesystem holding `path`.
// The `as u64` casts are no-ops on a 64-bit host but required on the
// 32-bit armv7 device, where these libc fields are narrower.
#[allow(clippy::unnecessary_cast)]
pub fn statvfs(path: &Path) -> Option<(u64, u64)> {
    let c_path = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
    if rc != 0 {
        return None;
    }
    let block = if stats.f_frsize > 0 { stats.f_frsize } else { stats.f_bsize } as u64;
    Some((stats.f_bavail as u64 * block, stats.f_blocks as u64 * block))
}

/// The powerd LIPC property is authoritative on every firmware we have
/// seen (verified on 5.19.2); /sys is the fallback and the only source with
/// `LIPC=0` (a plain file read — nothing is spawned).
fn battery_percent(config: &Config, allow_lipc: bool) -> Option<i64> {
    let from_lipc = allow_lipc
        .then(|| lipc::get_prop(config, "com.lab126.powerd", "battLevel"))
        .flatten();
    if let Some(output) = from_lipc {
        if let Ok(level) = output.trim().parse::<i64>() {
            return Some(level);
        }
    }
    for entry in fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        if let Ok(text) = fs::read_to_string(entry.path().join("capacity")) {
            if let Ok(level) = text.trim().parse::<i64>() {
                return Some(level);
            }
        }
    }
    None
}

pub fn firmware_version() -> Option<String> {
    for path in ["/etc/prettyversion.txt", "/etc/version.txt"] {
        if let Ok(text) = fs::read_to_string(path) {
            let line = text.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                return Some(line.chars().take(100).collect());
            }
        }
    }
    None
}

fn serial() -> Option<String> {
    let text = fs::read_to_string("/proc/usid").ok()?;
    // /proc/usid pads with NULs on some firmware.
    let trimmed = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Is the device awake (screen on, radio likely up)? The fast-poll loop
/// only probes the server in this state — a suspended Kindle freezes the
/// process anyway, and screen-saver dozing shouldn't keep the radio busy.
///
/// Asks powerd through lipc. With `LIPC=0` there is no way to ask, so the
/// answer is a firm "not awake": the daemon then sticks to the plain
/// POLL_INTERVAL schedule (no fast poll) instead of guessing. When lipc is
/// on but the call fails (binary missing, dev host) it says awake, which is
/// right for dev boxes and harmless on a device.
pub fn awake(config: &Config) -> bool {
    if !config.lipc {
        return false;
    }
    match lipc::get_prop(config, "com.lab126.powerd", "state") {
        Some(state) => state.eq_ignore_ascii_case("active"),
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statvfs_reports_plausible_numbers_for_tmp() {
        let (free, total) = statvfs(Path::new("/tmp")).expect("statvfs on /tmp");
        assert!(total > 0);
        assert!(free <= total);
    }

    #[test]
    fn free_bytes_matches_statvfs() {
        // Two separate statvfs calls, and other tests write to /tmp in
        // between: equal up to that churn, not bit for bit.
        let (free, _total) = statvfs(Path::new("/tmp")).expect("statvfs on /tmp");
        let again = free_bytes(Path::new("/tmp")).expect("free_bytes on /tmp");
        assert!(free.abs_diff(again) < 64 * 1024 * 1024, "{free} vs {again}");
    }

    const HOME: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 37);
    const OTHER: Ipv4Addr = Ipv4Addr::new(192, 168, 15, 244);

    #[test]
    fn the_address_is_the_one_of_the_first_wifi_interface_that_is_up() {
        let loopback = (&b"lo"[..], true, Ipv4Addr::LOCALHOST);
        let usb = (&b"usb0"[..], true, OTHER);
        assert_eq!(wifi_address([loopback, usb, (b"wlan0", true, HOME)]), Some(HOME));
        assert_eq!(wifi_address([(&b"wlan0"[..], false, OTHER), (b"wlan1", true, HOME)]), Some(HOME));
        assert_eq!(wifi_address([(&b"wlan0"[..], true, HOME), (b"wlan1", true, OTHER)]), Some(HOME));
        // Wi-Fi off, or the name of something else.
        assert_eq!(wifi_address([loopback, usb]), None);
        assert_eq!(wifi_address([loopback]), None);
        assert_eq!(wifi_address([]), None);
    }

    #[test]
    fn the_list_of_the_system_has_loopback_with_its_address() {
        let interfaces = Interfaces::read().expect("getifaddrs");
        assert!(
            interfaces.ipv4().any(|entry| entry == (&b"lo"[..], true, Ipv4Addr::LOCALHOST)),
            "{:?}",
            interfaces.ipv4().collect::<Vec<_>>()
        );
    }

    #[test]
    fn collect_never_panics_off_device() {
        let config = Config::defaults("http://h:1", Path::new("/tmp"), Path::new("/tmp"));
        let info = collect(&config, false);
        assert!(info.total_bytes.is_some());
    }

    #[test]
    fn awake_is_false_without_lipc_and_spawns_nothing() {
        let config = Config::defaults("http://h:1", Path::new("/tmp"), Path::new("/tmp"));
        let before = lipc::SPAWNS.with(|n| n.get());
        assert!(!awake(&config));
        assert_eq!(lipc::SPAWNS.with(|n| n.get()), before);

        let mut on = config;
        on.lipc = true;
        assert!(awake(&on)); // lipc unavailable (stubbed in tests) -> awake
    }
}
