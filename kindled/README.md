# kindled

Rust sync daemon for the Kindle side of the private cloud. One static
ARMv7 binary (~1 MB), no runtime, HTTPS via rustls with bundled Mozilla
roots (the Kindle's own CA store never matters). Replaces the
`privatecloud/kindle-agent.sh` prototype.

By default kindled stays inside the userstore (`/mnt/us`): it reads and
writes its own directory, `DOCUMENT_DIR` and (only with `THUMBNAILS=1`) the
thumbnail cache, and reads `My Clippings.txt`. The complete list of
everything it touches outside `/mnt/us` is in
[Touched outside the userstore](#touched-outside-the-userstore); with
hardening off that is two lock files on tmpfs plus a few read-only reads, and
`lipc` only when `LIPC=1`. Anything that modifies the system is behind the
explicit [`HARDENING`](#hardening-opt-in) opt-in, which is also a cargo
feature that the Paperwhite 12 build does not include.

**Nothing in this version has been run on a real Paperwhite 12.** It is
tested on a development host against a loopback server only.

## New device / Paperwhite 12

Everything older than 0.3.0 was developed and verified on exactly one
device: a Paperwhite 11 on firmware 5.19.2. **A Paperwhite 12 is different,
unverified hardware**: nothing below is known to work on it, including
whether the binary runs at all. Before anything else, on the device:

```sh
uname -m                          # expect armv7l (a 32-bit ARM userland)
/mnt/us/privatecloud/kindled help # must print the version and usage
```

`kindled help` touches nothing (no config, no network, no files); it only
proves the static armv7 musl binary executes on this kernel. If either
command gives anything else, stop there.

Then follow the staged first run in `docs/kindled-operations-runbook.html`
(`#first-run`): `doctor`, `doctor --online`, `sync --dry-run`, one real
sync with the three safe features, then one switch at a time. Leave
`HARDENING` off (and use a binary built without the `hardening` feature).

**Conservative defaults.** A config that lacks a key gets the safe value:
`SDR_APPLY`, `REMOVALS`, `THUMBNAILS` and `LIPC` default to **off**; only
`AUTO_DOWNLOAD`, `SDR_PUSH` and `CLIPPINGS` default to on, because they
only bring books in or send data to the server (they never delete a book:
a book whose file name changes on the server waits for `REMOVALS=1` instead of
being swapped under its new name). An install that predates
0.3.0 therefore stops evicting books, installing covers, applying server
reading state, asking the scanner to rescan and using the fast poll until
the keys are added. `kindled init` writes every key out explicitly.

**Upgrading from 0.3.0 or older.** The firmware fingerprint moved out of
`state.json` into its own file (see [Firmware fingerprint](#firmware-fingerprint)).
A value 0.3.0 had recorded is carried over by the first pass. An install that
has delivered books but never recorded a fingerprint (anything older than
0.3.0, or a 0.3.0 whose passes always had errors) is treated as "fingerprint
lost": it refuses every book write until you run `kindled accept-firmware`
once, which `kindled doctor` and `last-sync.txt` say plainly.

## What it does

One reconciliation pass per poll (default 300 s; an awake device whose probe
answers waits longer between clean, idle passes, see
[Config](#config) for the cadence). Before anything else
the pass checks, in this order, and does **nothing at all** (no state load,
no write, no request) if one fails: the userstore guard (the config is still
readable and the base directory and `DOCUMENT_DIR` are on another device
than `/`), the local `PAUSE` file, and the pass lock (no usable lock file
also means no pass: it fails closed). Then:

1. Fetch `/api/v1/manifest` from the Folio server (`X-Api-Token` auth,
   redirects are refused). The manifest lists only the books queued for this
   device ("Send to Kindle" in the web UI), never the whole library. It must
   say `"version": 3` or `4`; anything else (missing, older, higher)
   freezes the pass (error logged and reported, no action). Without a
   `generated_at` the clocks are not compared and no server reading state
   is applied. `"paused": true` makes the pass send
   only the status report. A firmware string that differs from the recorded
   fingerprint, or a fingerprint that was lost, does the same (see
   [Firmware fingerprint](#firmware-fingerprint)).
2. **Phase 1, light.** For every book already on the device: reading state
   (push, and apply when `SDR_APPLY=1`) and the cover (`THUMBNAILS=1`); then
   `My Clippings.txt` (`CLIPPINGS`). These small requests never wait behind a
   download and are not skipped when a download is deferred.
3. **Phase 2, heavy.** Downloads, replacements and adoptions, then removals
   (`REMOVALS=1`). A download goes in 4 MiB `Range` chunks (120 s timeout
   each) into `.<filename>.kindled-part`, is SHA-256-verified, then renamed
   into place; a stop request or a lost connection leaves a partial that the
   next pass resumes. A file that is already there with exactly the right
   size and hash is *adopted* (recorded, nothing downloaded or deleted).
   A download needs `MIN_FREE_MB` to remain free afterwards. The new file is
   written whole before the old one is deleted, so the old file's size is not
   counted as free; what an earlier pass already wrote into the partial is
   (a resume needs only the rest). Not enough room: skipped as `low_space`,
   and the partial that cannot be completed is deleted. The bytes received
   are capped at the manifest's size (a server that ignores `Range` and
   sends more is cut off and the partial dropped), and a `206` whose
   `Content-Range` total differs from the manifest's size is refused. Only a
   `416` makes a resume start over; any other 4xx keeps the partial. A book
   whose sidecar changed in the last `BOOK_IN_USE_SECS` (default 300) counts
   as open in the reader: its replacement, restore and removal wait
   (`book_in_use`), but its reading state is still pushed. This is a
   heuristic: it only sees a sidecar written within the window, so a book
   left open across a sleep, or read for longer than the window on one page,
   looks closed, and whether the Paperwhite 12 touches the sidecar on page
   turns is not verified (runbook stage 3). A sidecar dated more than 120 s in
   the future (a clock that was wrong) does not count as in use.
4. POST `/api/v1/device/status`: free/total bytes (statvfs on the documents
   dir), battery, firmware, serial, the pass report (`errors` count plus up
   to 10 messages, up to 50 skipped items with a reason), the clock skew,
   `paused`, the `features` object, the `orphans` list and the list of books
   actually on disk, orphans included (the server reconciles deliveries
   against it and plans evictions). `books` is a claim that nothing else is on
   the device, so it is only sent by a Normal pass that ran to the end from a
   cleanly loaded `state.json`; a paused, frozen, aborted or first pass sends
   no list and the server concludes nothing. The answer must contain
   `"ok": true`.

A PAUSE file that appears, or a userstore that stops looking mounted, *while*
a pass runs is noticed at the same safe points as a stop request (between
items and removals, and right before each delete, rename, cover write and
sidecar swap), and also during a download: before every chunk request and about
once per MiB of a streamed body. The partial file stays for the next pass. The
pass saves its state and ends without acking or reporting anything. (If the
state cannot be saved because the userstore is gone, that is also a quiet halt,
not a failed pass.) A pause
set on the server is only seen at the start of the next pass.

Reading state: the newest `.sdr` sidecar content wins across devices. Local
changes are tar.gz'd and PUT to the server (the answer must carry `"ok":
true` and the SHA-256 of the stored body, otherwise the push is not
believed); a sidecar over 20 MiB is not uploaded and reported as `too_large`.
A newer server bundle is restored locally, after backing up the existing
sidecar to `<book>.sdr.bak-<timestamp>`, only when `SDR_APPLY=1`, the
device clock is within 120 s of the server's (`clock_skew`) and the book is
not in use. The bundle must match the SHA-256 the manifest announced, and its
unpacked size is enforced while writing (a PAX `size` record cannot hide a
larger file); only plain files and directories are accepted, and the parent
folder must already exist (a restore never creates it). Local state the
server has not received (a push that failed or was refused) is never replaced
by an apply: the apply waits for a push that succeeds. Restored files get the
server-side mtime so they never bounce back as fresh changes.

Replacement downloads (server sha changed) with `LIPC=1` delete the old
file, let the scanner drop the row (waiting 1.5 s for it), then rename the
new bytes into place; with `LIPC=0` the rename simply replaces the file in
one step. The `.sdr` sidecar survives the swap, so the reading
position does too. A rename on the server that changes the file's stem
pushes the old sidecar's unsynced reading state *before* anything is
downloaded (a failing download cannot starve the push), and only then the old
file and sidecar are deleted; if the push fails the old copy stays and the
swap is retried next pass. That swap deletes a book, so it needs
`REMOVALS=1`: with `REMOVALS=0` such a book waits (`removals_off`) and
nothing is downloaded. With `SDR_PUSH=0` a sidecar that holds reading state
is kept rather than deleted unsaved. Without `SDR_APPLY=1` the position is
not restored next to the new file (the new stem starts without a sidecar; the
data is on the server if it was pushed); with it, the state this device
pushed from the old sidecar is restored next to the new file. A case-only
rename (`Book.azw3` -> `book.azw3`) on the case-insensitive userstore names the
same file twice: the two paths are compared by device and inode, never by
spelling, and when they are one file the new bytes are renamed into place and
nothing is deleted afterwards (so it needs no `REMOVALS=1` either). Filenames in
one manifest are unique per device (the server adds ` [<6 chars>]` before the
extension on a collision, decided once per delivery and kept, so a name
already on the Kindle does not flip when another delivery is removed or
re-sent). The daemon also treats every tracked book's file on disk as taken,
listed or not: an item whose destination is a file another tracked book still
holds, or entries that map to the same file or sidecar stem, are skipped as
`filename_collision` (the first claimant wins), and a download refuses to
delete a file another state entry points to.

Removals (`REMOVALS=1`) push any newer reading state, delete the book, its
sidecar, its backups and (with `THUMBNAILS=1`) the cover this daemon itself
installed for that book (as recorded in `state.json` and only while it still
has the recorded size; the manifest's cover name is not trusted), then ack so
the server closes the delivery. A removal only ever deletes a plain file
directly inside `DOCUMENT_DIR`; it is acked only after the files are
verifiably gone and the userstore is still mounted, and a failed delete is
neither acked nor forgotten.

State lives in `/mnt/us/privatecloud/state.json` (temp file + fsync +
atomic rename, previous generation kept as `state.json.bak`; the Kindle
loses power whenever it likes). It is rewritten only when something
changed. After a pass that got past the guard, the `PAUSE` check and the
lock, `/mnt/us/privatecloud/last-sync.txt` holds the outcome as plain text
(readable over USB; printed by `kindled status`, the KUAL "Status" entry).
It is rewritten only when something other than its time line changed, or at
most hourly, so an idle daemon does not touch the userstore every poll. (A
frozen pass still writes this status file; it refuses every *book* write.)

**One pass at a time.** A pass takes a non-blocking `flock` on
`/var/run/kindled.lock` (falling back to `/tmp/kindled.lock`). If the
daemon is mid-pass when you hit "Sync now" (or the other way round), the
second one logs `another sync is running` and does nothing. If neither
lock file can be opened the pass does nothing either (and `kindled daemon`
refuses to start): without a lock two processes could interleave deletes,
renames and `state.json` writes. The daemon itself holds a second lock for its
whole life (`/var/run/kindled-daemon.lock`, else `/tmp`), so a second
`kindled daemon` refuses to start.

**Stopping.** `kindled stop` (or SIGTERM/SIGINT) ends the daemon at the next
safe point, normally within a few seconds (a full SHA-256 of a large book or a
retry backoff can take longer), never in the middle of a delete + rename or a
sidecar unpack; state is saved first. The upstart job gives it `kill timeout
90` s before SIGKILL, so `stop kindled` does not cut such a step short.

**Housekeeping.** Only the newest `<book>.sdr.bak-<timestamp>` is kept per
book, and they go when the book is evicted. Scratch directories left by a
killed restore (`.<book>.sdr.unpack-<pid>-<nanos>`) are swept at the start of
a pass once over an hour old; partial downloads no manifest item claims are
swept after 24 h. Both match those exact generated names inside
`DOCUMENT_DIR` and nothing else. Log lines carry a timestamp, identical
consecutive lines collapse into "last message repeated N times" (written when
a different line arrives or the run is an hour old), and the log
is rotated at 1 MiB.

## Commands

```sh
kindled init http://SERVER_IP:3000 <device-token>   # writes config (refuses an unmounted /mnt/us), checks /healthz
kindled sync                 # one pass
kindled sync --dry-run       # fetch the manifest, print what a pass WOULD do
kindled daemon               # loop every POLL_INTERVAL seconds
kindled stop                 # stop the running daemon (exit 0 stopped, 3 none running, 2 failed)
kindled list                 # print server manifest
kindled status               # config, features, pause, tracked books, last-sync.txt (no lipc while paused or after a firmware change)
kindled doctor [--online]    # read-only pre-flight; exit 1 on any BLOCK line
kindled accept-firmware      # trust the current firmware string again
kindled version              # e.g. "kindled 0.3.1+abc1234"
kindled help                 # version + usage; touches nothing
```

* `init` is the only command that creates the base directory (one level) and
  writes the config (0600); `sync` and `daemon` create only the document
  folder (one level, DOCUMENT_DIR) and scratch directories inside the sidecar's
  parent. It rewrites the config from
  scratch: run it once, edit by hand afterwards.
* `sync --dry-run` makes one `GET` of the manifest and nothing else: no
  lock, no state write, no log file, no chmod, no `lipc`, no process. It
  prints per item/removal what a real pass would do under the current
  switches, and `SKIP <reason>` lines (the same reasons the status report
  uses).
* `doctor` reads only: `access(2)` checks (no probe file is created), stat,
  statvfs, `/proc/mounts`, `uname`, and a PATH lookup that never runs what it
  finds. `--online` adds the one manifest `GET`. Every line ends in
  `OK`/`WARN`/`BLOCK`.
* `accept-firmware` takes the pass lock, runs the userstore guard and
  writes the current firmware string to `<base>/firmware.accepted` (atomic, no
  directory is created); a legacy value still in `state.json` is dropped.
* `status`, `list`, `doctor` and `--dry-run` never change file permissions;
  `init`, `sync`, `daemon` and `accept-firmware` re-tighten the config to
  0600.

The version carries the short git SHA of the build (`+abc1234`, or
`+abc1234-dirty` if `kindled/` had uncommitted changes) when built with
`build-kindle.sh`; a plain `cargo build` prints just `0.3.1`. The same
string is sent in the status report and shown on the Devices page.

The device token comes from the Folio web UI (Devices page).

## Config

`/mnt/us/privatecloud/config` is a plain KEY=VALUE file (`#` comments, quotes
around values are ignored; do not install the retired shell prototype
alongside). The last assignment of a key wins. Every key, with the value
used when it is absent:

| Key | Default | Meaning |
| --- | --- | --- |
| `SERVER_URL` | (required) | `https://…`, or `http://IP:3000` on a trusted LAN |
| `API_TOKEN` | empty | device token from the Devices page |
| `DOCUMENT_DIR` | `/mnt/us/documents/PrivateCloud` | where books land; a folder of its own strictly below `/mnt/us/documents` (never kindled's own folder, the thumbnail folder, `system`, `extensions`) |
| `POLL_INTERVAL` | `300` | seconds between passes |
| `FAST_POLL` | `30` | awake-only tick, seconds: the local sidecar check runs every tick, and it is the first server-probe gap; `0` disables. Needs `LIPC=1` (the awake test asks powerd) |
| `PROBE_MAX` | `300` | ceiling of the server-probe gap: it starts at `FAST_POLL` after any activity and doubles on every quiet probe up to this; `0` = probe every `FAST_POLL` (0.3.0) |
| `FULL_PASS_INTERVAL` | `1800` | safety-net full pass while the probe works (awake and answering); never below `POLL_INTERVAL`; `0` = a full pass every `POLL_INTERVAL` (0.3.0) |
| `AUTO_DOWNLOAD` | `1` | `0` = download nothing new (adoption still happens); skipped items are reported as `auto_download_off` |
| `SDR_PUSH` | `1` | upload local reading state (`.sdr`) |
| `CLIPPINGS` | `1` | upload `My Clippings.txt` when its mtime moved |
| `SDR_APPLY` | `0` | write newer server reading state into the local `.sdr` |
| `REMOVALS` | `0` | delete books when the server asks (eviction) |
| `THUMBNAILS` | `0` | install server-rendered covers into the firmware cover cache |
| `LIPC` | `0` | run `lipc-set-prop` / `lipc-get-prop` at all (rescan after a change, awake test, battery) |
| `MIN_FREE_MB` | `200` | free space that must remain after any write |
| `BOOK_IN_USE_SECS` | `300` | a sidecar changed this recently = book is open; `0` = never wait |
| `THUMBNAIL_DIR` | `/mnt/us/system/thumbnails` | the firmware cover cache |
| `CLIPPINGS_PATH` | `/mnt/us/documents/My Clippings.txt` | read-only |
| `HARDENING` | `0` | opt in to system changes; only does anything in a build with `--features hardening` |

On/off spellings: switches that default on are disabled only by an explicit
`0`/`false`/`no`/`off`; switches that default off are enabled only by
`1`/`true`/`yes`/`on`. A switch can only reduce what a pass does.
`PRIVATECLOUD_DIR` overrides the base directory (used by tests/dev).

While the device is awake (`powerd state == active`, which needs `LIPC=1`;
with `LIPC=0` the daemon sticks to `POLL_INTERVAL` and nothing below runs)
the daemon ticks every `FAST_POLL` seconds:

1. **Outbound, every tick**: stat each tracked book's `.sdr` sidecar; if its
   content mtime has moved past both the pushed and applied watermarks (see
   `state.json`), the firmware wrote a fresh reading position locally, and
   that's reason enough to sync. No network involved. The change is probed
   and pushed on that very tick, whatever the probe gap has grown to.
2. **Inbound, on an adaptive gap**: `GET /api/v1/queue_version` (~1 KB). The
   gap starts at `FAST_POLL` after any activity (a pass that did work, a
   changed sidecar, a changed queue version), doubles on every quiet probe up
   to `PROBE_MAX`, and starts over on the next activity, including the device
   waking up (a book queued while it slept is probed for on the first awake
   tick). A moved version means the server has something new.

Either one cuts the wait short and triggers a full sync pass immediately.
Each distinct change triggers **one** early sync: the daemon remembers
which sidecar mtime and which queue version already woke it.

Without a change the full pass is a safety net: every `FULL_PASS_INTERVAL`
(default 30 minutes) after a pass that was clean and idle (no errors, no
self-clearing deferral such as `book_in_use`, `low_space` or `clock_skew`, and
nothing downloaded, removed, pushed or applied) while the probe vouches for "nothing changed" (the device
is awake, no reading position is still waiting to be pushed, and the last probe, or the previous pass's own end-of-pass probe,
was answered within the current gap). When it does not (the device is not
awake, the probe fails, `LIPC=0`) the full pass stays at `POLL_INTERVAL` as in
0.3.0. After a pass fails outright (server unreachable) the wait backs off: 1x,
2x, then 4x `POLL_INTERVAL`, but the probes keep running (at the old
fast pace) and a successful one retries early. A pass
that did nothing because of a failed guard, the `PAUSE` file or a busy lock
is *quiet*: no probes, no backoff. So is a pass the server paused or the
firmware gate froze: one plain sleep, no `lipc-get-prop` every `FAST_POLL`.

## Touched outside the userstore

With hardening off (the default, and the only mode in the Paperwhite 12
build), this is the complete list of what kindled touches outside `/mnt/us`.
A test (`main.rs`, the inventory test) fails if source code gains a new
absolute path or a new `Command::new` that is not on this list.

| What | Access | When |
| --- | --- | --- |
| `/var/run/kindled.lock`, else `/tmp/kindled.lock` | create (0600, `O_NOFOLLOW`), `flock` | every real pass; empty file on tmpfs |
| `/var/run/kindled-daemon.lock`, else `/tmp/kindled-daemon.lock` | create, `flock`, holds the daemon pid | `kindled daemon` and `kindled stop` |
| `/var/run/kindled.pid`, else `/tmp/kindled.pid` | written and removed by the **KUAL script**, not by the binary | KUAL Start/Stop |
| `/proc/<pid>/cmdline` | read | `kindled stop`, KUAL Stop |
| `/proc/mounts` | read | `doctor` |
| `/proc/usid` | read, sent to the server as the serial | status report |
| `/etc/prettyversion.txt`, `/etc/version.txt` | read | firmware fingerprint, status report, `doctor` |
| `/sys/class/power_supply/*/capacity` | read | battery |
| `uname` syscall, `statvfs` | read | `doctor`, free space |
| `lipc-set-prop com.lab126.scanner reScanFile <path>`, `... scanner triggerUpdate 1`, `... ccat triggerUpdate 1` | asks the firmware (a process is spawned) | **only with `LIPC=1`**, after a download, removal or restore |
| `lipc-get-prop com.lab126.powerd battLevel` / `state` | spawn | **only with `LIPC=1`** |
| SIGTERM to the daemon's pid | signal | `kindled stop` |

External commands are looked up through `PATH`, not by absolute path. The
KUAL "Refresh Kindle library" entry also calls `lipc-set-prop` (including
`doFullScan`), but only when the config says `LIPC=1`.

Inside `/mnt/us` but not kindled's own: the cover cache
(`THUMBNAIL_DIR`, written only with `THUMBNAILS=1`; the installed cover
names are in `state.json`) and `My Clippings.txt` (read only). With
`--features hardening` and `HARDENING=1` there is more; see below.

Outside `/mnt/us` the optional boot job writes `/etc/upstart/kindled.conf`
by hand (`mntroot rw`), and that is the only rootfs write; kindled never does
it itself.

## Pausing

Three independent ways, each leaving the device untouched:

* **`PAUSE` file**: create an empty file `/mnt/us/privatecloud/PAUSE` (a
  file manager over USB is enough). Every pass ends before taking the lock
  or touching the network and the daemon neither probes nor backs off.
  Delete the file to resume.
* **Server pause**: the device's pause switch on the server sets
  `"paused": true` in the manifest (and moves the queue version, so a running
  daemon notices on its next probe). The pass sends only the status report
  (which says `paused`; the server then concludes nothing from it). A pass
  already running is not stopped by it.
* **`kindled stop`** / KUAL "Stop background sync": ends the daemon.

A firmware change and a manifest version above 4 also freeze a pass (see
below); those too still send the status report and nothing else.

## Firmware fingerprint

`kindled doctor` also warns (`case-rename`) when the upper-cased spelling of the
config path resolves to a different inode than the config itself: case-only
renames then cannot be detected by inode, and kindled falls back to checking
that the old spelling is still listed in its directory before deleting it.

The trusted firmware string (the first line of `/etc/prettyversion.txt`, else
`/etc/version.txt`) lives in its own file, `/mnt/us/privatecloud/firmware.accepted`
(written atomically with `O_NOFOLLOW`; it never creates a directory), not in
`state.json`, so losing or rewriting `state.json` cannot silently re-record
it. It is written by exactly two things: `kindled accept-firmware`, and the
first real pass that finds no fingerprint anywhere. The file is written
before the first book is tracked in `state.json` (so a pass that dies after its
first book never leaves a "lost" fingerprint behind); a pass that halts before
delivering anything (PAUSE, stop request, userstore guard) writes nothing. A value an older kindled kept in
`state.json` is moved over once, unchanged.

Any later pass that sees a different string, or can no longer read one,
refuses every book write, sends only the status report with an error saying
so, and keeps doing so until you run `kindled accept-firmware`. So does a lost
fingerprint: if `firmware.accepted` is missing (or unreadable, empty, a
symlink) while `state.json` shows the daemon has already delivered books, the
pass freezes and `last-sync.txt` says `firmware fingerprint lost` and what to
run. (With the device's firmware string itself unreadable there is nothing to
compare and a *missing* file is not held against it, as before.) `kindled
doctor` shows the file, the recorded and the current value. A system update
therefore stops kindled until you have looked at it.

## Orphans

A tracked book that is still on disk but is in neither the manifest's
items nor its removals is an *orphan* (typically a delivery the server
forgot). Orphans are reported in the status payload (`orphans`, at most 50)
and marked in `kindled status`; they stay in the `books` list (an omission
from one manifest must not close the delivery on the server). Their files are
**never** deleted automatically. The flag is only *set* by a pass without
errors that ran to the end and is *cleared* for every listed book on every
pass. An orphan whose file name a new delivery wants blocks that delivery
(`filename_collision`) until you delete the orphan by hand, with one
exception: an orphan whose file is byte-for-byte the new item's book (the
recorded sha256, the file's size and its real SHA-256 all match) and sits at
exactly the name the item wants is re-adopted under the new id. Its state entry
moves; nothing is downloaded or deleted, and the sidecar and cover stay. Its
reading-state watermarks restart, so the existing sidecar is pushed once to the
new id. `--dry-run` prints it as `re-adopt`.

## Uninstall

```sh
/mnt/us/privatecloud/kindled stop          # or KUAL: Stop background sync
# if the boot job was installed (the only rootfs write):
#   stop kindled; mntroot rw && rm /etc/upstart/kindled.conf; mntroot ro
rm -r /mnt/us/extensions/folio             # KUAL menu
rm -r /mnt/us/privatecloud                 # binary, config, state, log, last-sync.txt, PAUSE
```

That leaves what kindled put into the userstore on purpose, which is yours
to keep or delete: the books in `DOCUMENT_DIR`, their `.sdr` sidecars and
`.sdr.bak-<timestamp>` backups next to them, and (only if `THUMBNAILS=1` was
ever on) the covers installed in `/mnt/us/system/thumbnails`; their file
names are in `state.json` (`thumbnail_filename`) until you delete it. With
hardening ever enabled, follow the manual revert in the runbook as well.

## Hardening (opt-in)

Two things must both be true: the binary was built with `cargo build
--features hardening` (the Paperwhite 12 build is not, and `build-kindle.sh`
does not pass it), **and** the device's own config says `HARDENING=1`
(`true`/`yes`/`on` also count; anything else is off). Without the feature
the code is not in the binary at all: `HARDENING=1` is ignored, the reader
mode is reported as `unknown`, and `kindled status` / `doctor` say so.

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
regardless of umask; `sync` and `daemon` re-tighten it once per process (not on
load, which never changes permissions) if it has loosened.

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
start/stop background sync, a manual library refresh and a status dump:

```sh
scp -r kual root@KINDLE:/mnt/us/extensions/folio
```

"Start background sync" writes the daemon's pid to `/var/run/kindled.pid`
(falling back to `/tmp/kindled.pid`), tmpfs, so a reboot can't leave a
stale pid behind. "Stop" runs `kindled stop` first (it finds the daemon
through its lock file) and falls back to the pidfile, which counts as
"running" only while `/proc/<pid>/cmdline` still shows `kindled daemon`.
(kindled <= 0.2.4 kept the pidfile at `/mnt/us/privatecloud/kindled.pid`; it is
still read, under the same check, and removed on the next start/stop.) When
the upstart job (`upstart/kindled.conf`, optional) is installed,
start/stop go through upstart as well. "Refresh Kindle library" calls
`lipc-set-prop` only if the config has `LIPC=1`; otherwise it logs that it
did nothing. "Status" appends `kindled status` (including `last-sync.txt`)
to the log.

Logs land in `/mnt/us/privatecloud/kindled.log`. The config permission fix-up
(0600) and the log rotation run only after the config loaded and validated,
the userstore guard passed and no `PAUSE` file exists. When the daemon starts
and finds the log over 1 MiB, it copies the last 1 MiB to `kindled.log.1`
and truncates the log in place.

## Verified

- `cargo test --locked` (304 tests, 311 with `--features hardening`): config
  parsing and every switch, state roundtrip/backup recovery, sdr
  pack/unpack, manifest parsing, retry classification, both locks and the
  child-process stop test, ranged/resumed downloads, and end-to-end passes
  against a loopback HTTP server: removals, renames, collisions, reading-state
  push/apply decision matrix, paused/frozen/guard-failed passes. Two
  whole-tree tests list the fixture directory before and after: a pass with
  every switch at its default writes only books, state files and the log, and
  `sync --dry-run` / `doctor` change nothing (mtimes included) and start no
  process. `cargo clippy --locked --all-targets -- -D warnings` is clean; CI
  runs both.
- Two simulated devices against the live Rails server (kindled <= 0.2.5): 6
  books mirrored with checksum verification; reading progress written on
  device A arrived on device B; repeated syncs converge to a clean no-op; a
  corrupt reading-state bundle is rejected without touching local state.
- Every on-device observation in this repo is from a Paperwhite 11 on
  firmware 5.19.2. **Nothing has been run on a Paperwhite 12, and 0.3.x has
  not been run on any Kindle.**
