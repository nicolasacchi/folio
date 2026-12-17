# kindled

Rust sync daemon for the Kindle side of the private cloud. One static
ARMv7 binary (~1 MB), no runtime, HTTPS via rustls with bundled Mozilla
roots (the Kindle's own CA store never matters). Replaces the
`privatecloud/kindle-agent.sh` prototype.

By default kindled stays inside the userstore (`/mnt/us`): it reads and
writes its own directory, `DOCUMENT_DIR`, the thumbnail cache and
`My Clippings.txt`, and asks the firmware to rescan through `lipc`. The
only exceptions are a lock file and a pidfile on tmpfs (`/var/run` or
`/tmp`, gone at reboot). Anything that modifies the system is behind the
explicit [`HARDENING`](#hardening-opt-in) opt-in.

## New device / Paperwhite 12

Everything here was developed and verified on exactly one device: a
Paperwhite 11 on firmware 5.19.2. **A Paperwhite 12 is different,
unverified hardware** — nothing below is known to work on it, including
whether the binary runs at all. Before anything else, on the device:

```sh
uname -m                          # expect armv7l (a 32-bit ARM userland)
/mnt/us/privatecloud/kindled help # must print the version and usage
```

`kindled help` touches nothing (no config, no network, no files); it only
proves the static armv7 musl binary executes on this kernel. If either
command gives anything else, stop there.

Then follow `docs/kindled-operations-runbook.html` for the pre-flight
checks, the staged install (one manual `kindled sync` → KUAL-started
daemon → upstart job last, if at all) and the rollback steps. Leave
`HARDENING` off.

## What it does

Every poll (default 300 s), one reconciliation pass:

1. Fetch `/api/v1/manifest` from the Folio server (`X-Api-Token` auth).
   The manifest lists only the books queued for this device ("Send to
   Kindle" in the web UI) — never the whole library.
2. Download new/changed books into `/mnt/us/documents/PrivateCloud`:
   stream to `.part`, verify SHA-256, atomic rename, then trigger
   `com.lab126.scanner reScanFile` + `com.lab126.ccat triggerUpdate` so the
   stock Library picks the file up (the capture-proven ingestion path).
3. Sync reading state: the newest `.sdr` sidecar content wins across
   devices. Local changes are tar.gz'd and PUT to the server; newer server
   bundles are restored locally after backing up the existing sidecar to
   `<book>.sdr.bak-<timestamp>`. Restored files get the server-side mtime
   so they never bounce back as fresh changes.
4. Process `removals[]` (manifest v3): push any newer reading state, delete
   the book + sidecar (+ installed thumbnail), drop the catalog row, then
   ack so the server closes the delivery. This is how Folio's low-space
   eviction frees the Kindle.
5. Upload `My Clippings.txt` when its mtime moved — Folio parses
   highlights/notes out of it (the sidecars only carry positions).
6. POST `/api/v1/device/status`: free/total bytes (statvfs on the
   documents dir), battery (`powerd battLevel`), firmware, serial, the
   pass report, and the list of books actually on disk (the server
   reconciles deliveries against it and plans evictions).

Replacement downloads (server sha changed) delete the old file and let the
scanner drop the row *before* the new bytes land — verified on 5.19.2 that
an in-place overwrite keeps stale catalog metadata. The `.sdr` sidecar
survives the swap, so the reading position does too.

A rename on the server that changes the file's stem (so the old `.sdr`
would be orphaned) pushes that sidecar's unsynced reading state before
the old file and sidecar are deleted; if the push fails, the old copy
stays and the swap is retried next pass (the verified `.part` is reused,
not downloaded again). Removals delete the file recorded at download
time, and only ever a plain file directly inside `DOCUMENT_DIR`.

State lives in `/mnt/us/privatecloud/state.json` (temp file + fsync +
atomic rename, previous generation kept as `state.json.bak` — the Kindle
loses power whenever it likes). It is rewritten only when something
changed.

**One pass at a time.** A pass takes a non-blocking `flock` on
`/var/run/kindled.lock` (falling back to `/tmp/kindled.lock`). If the
daemon is mid-pass when you hit "Sync now" (or the other way round), the
second one logs `another sync is running` and does nothing. If neither
lock file can be opened the pass runs unlocked.

**Housekeeping.** Only the newest `<book>.sdr.bak-<timestamp>` is kept
per book, and they go when the book is evicted. Scratch directories left
by a killed restore (`.<book>.sdr.unpack-<pid>-<nanos>`) are swept at the
start of a pass once they are over an hour old. Both match those exact
generated names inside `DOCUMENT_DIR` and nothing else.

## Commands

```sh
kindled init http://SERVER_IP:3000 <device-token>   # writes config, checks /healthz
kindled sync      # one pass
kindled daemon    # loop every POLL_INTERVAL seconds
kindled list      # print server manifest
kindled status    # config, tracked books, server health
kindled version   # e.g. "kindled 0.2.5+abc1234"
kindled help      # version + usage; touches nothing
```

The version carries the short git SHA of the build (`+abc1234`, or
`+abc1234-dirty` if `kindled/` had uncommitted changes) when built with
`build-kindle.sh`; a plain `cargo build` prints just `0.2.5`. The same
string is sent in the status report and shown on the Devices page, so the
binary on the device can be matched to a commit.

The device token comes from the Folio web UI (Devices page).

## Config

`/mnt/us/privatecloud/config` — a plain KEY=VALUE file (do not install the retired shell prototype alongside):

```sh
SERVER_URL=https://folio.example.net   # or http://SERVER_IP:3000 on a trusted LAN
API_TOKEN=...
DOCUMENT_DIR=/mnt/us/documents/PrivateCloud
POLL_INTERVAL=300
FAST_POLL=30        # awake-only change probe; 0 disables
AUTO_DOWNLOAD=1     # 0 = mirror nothing automatically
THUMBNAIL_DIR=/mnt/us/system/thumbnails       # firmware cover cache
CLIPPINGS_PATH=/mnt/us/documents/My Clippings.txt
HARDENING=0         # 1 = opt in to system changes, see "Hardening" below
```

While the device is awake (`powerd state == active`) the daemon checks
twice every `FAST_POLL` seconds, cheapest first:

1. **Outbound** — stat each tracked book's `.sdr` sidecar; if its content
   mtime has moved past both the pushed and applied watermarks (see
   `state.json`), the firmware wrote a fresh reading position locally, and
   that's reason enough to sync. No network involved.
2. **Inbound** — otherwise probe `GET /api/v1/queue_version` (~1 KB); a
   moved version means the server has something new.

Either one cuts the wait short and triggers a full sync pass immediately,
so reading-position changes land in ~30 s in both directions instead of up
to `POLL_INTERVAL`. Battery-neutral by construction: a suspended Kindle
freezes the process (no probes, no radio wakeups), screen-saver state
skips probes too, and the sidecar check is a handful of `stat`s — no
allocation, no IO if there are no tracked books yet.

Each distinct change triggers **one** early sync: the daemon remembers
which sidecar mtime and which queue version already woke it and will not
wake again for the same value, so something a pass cannot clear (a push
the server keeps rejecting, say) falls back to the regular
`POLL_INTERVAL` instead of firing every tick. After a pass fails outright
(server unreachable) the fast path is off until a pass succeeds, and the
wait backs off: 1×, 2×, then 4× `POLL_INTERVAL`.

`PRIVATECLOUD_DIR` overrides the base directory (used by tests/dev).

## Hardening (opt-in)

`HARDENING` is off unless the device's own config says `HARDENING=1`
(`true`/`yes`/`on` also count; anything else is off). The daemon logs
which it is at start, and `kindled status` shows it.

**Off (default):** kindled never touches anything outside the userstore —
no `/var/local` markers, no `chattr`, no `iptables`. It neither applies
nor reverts, whatever the server's device settings say, and reports the
reader mode as `unknown`.

**On:** each pass applies the policy from the manifest's
`device_settings`, exactly as kindled ≤ 0.2.4 always did. A manifest with
no `device_settings` object still means "do nothing". What it touches:

| Server setting | Set | Cleared |
| --- | --- | --- |
| modern reader | create `/var/local/ENABLE_KPPREADER` and `/var/local/DISABLE_KPPREADER_WEBLAB`, `chattr +i` both | `chattr -i` and delete `ENABLE_KPPREADER` |
| freeze experiments | `chattr +i /var/local/kindleforeink_weblabs.json`; insert an `iptables` OUTPUT rule rejecting TCP packets containing `kwis-opf` | `chattr -i` that file; delete the rule |

It also greps `/var/log/messages` (read-only) to report whether the
modern reader is actually active.

This was only ever exercised on a Paperwhite 11 / firmware 5.19.2. On
other hardware or firmware the marker semantics, the immutable-file
behaviour and the `iptables` string match are unverified — leave it off
on a new device until the plain sync has been proven. To back out, clear
both settings on the server's device page while `HARDENING=1` is still
set and let one pass run (that reverts the table above), then set
`HARDENING=0`; switching it off first leaves whatever is in place where
it is.

## Security

Use an `https://` `SERVER_URL` whenever the server has a certificate:
kindled speaks TLS through rustls with bundled Mozilla roots, so the
Kindle's own CA store and clock-era trust list are irrelevant, and the
`X-Api-Token` and the manifest's hashes are protected in transit.

Plain `http://` still works and is fine on a trusted LAN segment, but
then the token goes out unencrypted on every request and is sniffable
anywhere on the path; if that path crosses anything untrusted, tunnel it
(WireGuard, Tailscale, an SSH forward). Downloads are SHA-256-verified
against the manifest, but over plain HTTP the hashes travel on the same
unprotected channel — a man-in-the-middle could substitute both content
and hashes.

The config file holds the device token, so kindled writes it 0600
regardless of umask and re-tightens it on load if it has loosened.

kindled runs as root. Server-supplied filenames are only ever used as a
single plain path component under `DOCUMENT_DIR` / the thumbnail cache,
and reading-state bundles are validated (no absolute paths, `..` or
links) before anything is unpacked.

## Build & install

```sh
./build-kindle.sh   # docker (rust-musl-cross image); rustup fallback
scp target/armv7-unknown-linux-musleabihf/release/kindled root@KINDLE:/mnt/us/privatecloud/kindled.new
```

Copy it as `kindled.new` and follow the runbook's deploy-and-rollback
section; never overwrite the running binary in one step.

The build is `--locked` (Cargo.lock is authoritative), uses the compiler
pinned in `rust-toolchain.toml`, bakes in the git SHA, and prints the
binary's SHA-256 — compare it with `sha256sum /mnt/us/privatecloud/kindled`
on the device after copying. Commit first: a `-dirty` build cannot be
traced back to a commit.

HTTPS comes from rustls (`minreq/https-rustls`) with webpki bundled
roots. rustls' `ring` backend contains C/asm, so cross-builds run inside
the `messense/rust-musl-cross:armv7-musleabihf` docker image, which
carries the ARM musl C toolchain; everything else stays pure Rust and
the binary stays fully static.

## KUAL

`kual/` is a KUAL extension with menu entries for sync-now,
start/stop background sync, and a manual library refresh:

```sh
scp -r kual root@KINDLE:/mnt/us/extensions/folio
```

"Start background sync" writes the daemon's pid to `/var/run/kindled.pid`
(falling back to `/tmp/kindled.pid`) — tmpfs, so a reboot can't leave a
stale pid behind. A recorded pid counts as "running", and is signalled by
"Stop", only while `/proc/<pid>/cmdline` still shows `kindled daemon`;
otherwise it is treated as not running. (kindled ≤ 0.2.4 kept the pidfile
at `/mnt/us/privatecloud/kindled.pid`; it is still read, under the same
check, and removed on the next start/stop.) When the upstart job
(`upstart/kindled.conf`, optional) is installed, start/stop go through
upstart instead.

Logs land in `/mnt/us/privatecloud/kindled.log`. When the daemon starts
and finds the log over 1 MiB, it copies the last 1 MiB to `kindled.log.1`
and truncates the log in place.

## Verified

- `cargo test` — 90 tests: config parsing and the hardening opt-in,
  state roundtrip/backup recovery, sdr pack/unpack, backup pruning and
  scratch sweep, manifest parsing, retry classification, the pass lock,
  fast-poll wake memory, log rotation, and end-to-end passes against a
  loopback HTTP server (removals, renamed deliverables, hardening gating).
  `cargo clippy --all-targets -- -D warnings` is clean; CI runs both.
- Two simulated devices against the live Rails server: 6 books mirrored
  with checksum verification; reading progress written on device A
  arrived on device B; repeated syncs converge to a clean no-op; a
  corrupt reading-state bundle is rejected without touching local state.
- All of the above, and every on-device observation in this repo, is from
  a Paperwhite 11 on firmware 5.19.2. Nothing has been run on a
  Paperwhite 12.
