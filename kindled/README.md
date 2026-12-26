# kindled

kindled is the Kindle's side of Folio: a small daemon for a jailbroken
Kindle. It

- fetches the books that were sent to this Kindle in Folio, checks every byte
  and puts them in the Kindle's library;
- sends Folio where each book was left, its highlights and its notes, and can
  bring in newer ones from another device;
- serves **Folio Home**, a page in the stock Kindle browser: the book being
  read, the shelves of this Kindle, and the whole Folio library to browse and
  send from;
- on a Kindle several people share, gives every reader their own Home and, in
  the same book, their own bookmark, highlights and notes, and shows a child only
  the books that suit them;
- can open a book where its reader left it on Folio's website;
- without a network says so, goes on working with what is on the Kindle, and
  sends by itself later what was done meanwhile.

Books open in the stock reader. kindled is one static ARMv7 binary of less
than 2 MB with no runtime; it speaks HTTPS through rustls with Mozilla's root
certificates built in, so the Kindle's own certificate store never matters.

Three rules shape everything below:

1. **It stays in the userstore.** kindled works inside `/mnt/us`. Outside it
   there are a few lock files on tmpfs, some read-only looks at the system and,
   with [full screen](#full-screen) or [`OFFLINE=1`](#without-a-network) on, a look
   at the windows on the screen and the title of the browser's, all of them
   [listed](#touched-outside-the-userstore). Nothing on the root filesystem is
   written.
2. **What can lose something is off until you switch it on.** Deleting books,
   writing reading state, touching the firmware's cover cache and running
   `lipc` each have a switch, and each switch starts at `0`.
3. **In doubt it does nothing.** An unmounted userstore, a lock that cannot be
   taken, a manifest it does not know or a changed firmware stop a pass before
   it touches a book.

## Contents

- [Which Kindles](#which-kindles)
- [Install](#install): [build](#build), [first run](#first-run),
  [start it](#start-it), [KUAL](#kual)
- [Commands](#commands)
- [Config](#config): [when a pass runs](#when-a-pass-runs)
- [What a pass does](#what-a-pass-does)
- [Folio Home](#folio-home)
- [Full screen](#full-screen): [sites in full screen](#sites-in-full-screen)
- [The catalog](#the-catalog)
- [Readers](#readers): [children](#children)
- [Reader positions](#reader-positions)
- [The page from the website](#the-page-from-the-website)
- [Without a network](#without-a-network)
- [Pausing](#pausing)
- [Firmware fingerprint](#firmware-fingerprint)
- [Orphans](#orphans)
- [Touched outside the userstore](#touched-outside-the-userstore)
- [Hardening](#hardening)
- [Security](#security)
- [Tests](#tests)
- [Verified](#verified)
- [Uninstall](#uninstall)

Installing step by step, upgrading, rolling back and troubleshooting are in
the runbook, `docs/kindled-operations-runbook.html`.

## Which Kindles

kindled has run on a Paperwhite 12 (firmware 5.18.5) and a Paperwhite 11
(firmware 5.19.2); [Verified](#verified) says what was seen on them. Any other
model or firmware is unknown, including whether the binary runs at all. Before
anything else, on the device:

```sh
uname -m                              # expect armv7l, a 32-bit ARM userland
/mnt/us/privatecloud/kindled.new help # must print the version and the usage
```

`kindled help` touches nothing: no config, no network, no file. If either
command answers anything else, stop there.

## Install

### Build

```sh
./build-kindle.sh   # docker (rust-musl-cross image), or a local rustup toolchain
scp target/armv7-unknown-linux-musleabihf/release/kindled \
    root@KINDLE:/mnt/us/privatecloud/kindled.new
```

The build is `--locked`, uses the compiler pinned in `rust-toolchain.toml`,
bakes the git commit into the version and prints the binary's SHA-256. Compare
it with `sha256sum` on the device after copying. Commit first: a `-dirty`
build cannot be traced to a commit. The docker image is there because rustls'
`ring` backend has C and assembly parts that need an ARM musl compiler. CI
builds the same binary for every pull request and every merge to main, and keeps
it, with its checksum, as the artifact `kindled-armv7`.

Always copy to `kindled.new` and swap, as the runbook's deploy section
describes; never write over the running binary.

### First run

The device token comes from the Devices page of Folio. The commands run from
`/mnt/us/privatecloud`:

```sh
kindled init https://folio.example.org <device-token>  # writes the config, checks the server
kindled doctor                                         # read-only checks of the device
kindled doctor --online                                # the same, plus one manifest request
kindled sync --dry-run                                 # prints what a pass would do
kindled sync                                           # one real pass
```

`init` writes every switch into the config with its safe value. A config that
lacks a key gets the same value, so an incomplete file never does more than a
complete one. Bringing books in (`AUTO_DOWNLOAD`) and sending reading state and
clippings to Folio (`SDR_PUSH`, `CLIPPINGS`) are on; everything else is off.
Turn the others on one at a time, in the order of the runbook's staged install.

### Start it

`kindled daemon` runs a pass every few minutes and serves Folio Home. **Nothing
starts it by itself**: after a restart of the Kindle somebody has to start it
again, from KUAL or from a shell:

```sh
cd /mnt/us/privatecloud && setsid nohup ./kindled daemon >> kindled.log 2>&1 < /dev/null &
```

The optional boot job in `upstart/kindled.conf` does it at every boot and
restarts a daemon that died. Installing it is the one step that writes to the
root filesystem (`/etc/upstart/kindled.conf`, by hand, after `mntroot rw`), and
a firmware update removes it. It has been used on the Paperwhite 11 and on the
Paperwhite 12.

### KUAL

`kual/` is a KUAL extension:

```sh
scp -r kual root@KINDLE:/mnt/us/extensions/folio
```

| Entry | Does |
| --- | --- |
| Sync now | one pass |
| Start / Stop background sync | the daemon, through upstart when the boot job is installed |
| Refresh Kindle library | asks the firmware to scan its library; only with `LIPC=1` |
| Status | appends `kindled status` to the log |
| Open Folio Home | `kindled home open` |
| Install / Remove Folio Home launcher | `kindled home install-launcher`, `remove-launcher` |

Everything it prints goes to `/mnt/us/privatecloud/kindled.log`. The script
keeps the daemon's pid in a file on tmpfs and trusts it only while that process
really is `kindled daemon`.

## Commands

```sh
kindled init <server-url> <device-token>
kindled sync                    # one pass
kindled sync --dry-run          # fetch the manifest, print what a pass would do
kindled daemon                  # keep passing, serve Folio Home
kindled stop                    # stop the daemon (exit 0 stopped, 3 none running, 2 failed)
kindled list                    # print the manifest
kindled status                  # config, switches, pause, books, the last pass
kindled doctor [--online]       # read-only checks; exit 1 on any BLOCK line
kindled accept-firmware         # trust the current firmware string
kindled home [status]           # Folio Home: switches, port, links, readers, positions, resume, full screen, offline, cache, launchers
kindled home open [n]           # show Folio Home in the browser, or the site of HOME_LINK_n
kindled home install-launcher [n]  # write /mnt/us/documents/Folio.sh, or Folio-link-n.sh for that site
kindled home remove-launcher [n]   # delete it again
kindled version                 # e.g. kindled 0.10.1+abc1234
kindled help                    # version and usage; touches nothing
```

- `init` is the only command that creates the base directory and writes the
  config. It writes the whole file anew: run it once, edit by hand afterwards.
- `sync --dry-run` makes one `GET` and nothing else: no lock, no file, no
  `lipc`, no process. It prints a line per book, with the reason for each one
  it would skip.
- `doctor` only reads, and never runs the programs it looks for. Every line
  ends in `OK`, `WARN` or `BLOCK`.
- `home open` needs `HOME=1` and `LIPC=1`, and refuses while kindled is paused
  or the firmware is not accepted. When no daemon is running it starts one,
  detached and logging to `kindled.log`, and waits up to 20 seconds for the
  page. It never prints the address: that holds the page's secret. In airplane
  mode with [`OFFLINE=1`](#without-a-network) it stays some 12 seconds longer, to
  answer the Kindle's question over the page.
- `home install-launcher` never overwrites a file at that name that kindled did
  not write, and `remove-launcher` never deletes one.
- The number of `home open`, `install-launcher` and `remove-launcher` is the one of
  a `HOME_LINK_n` that is a [site in full screen](#sites-in-full-screen); any other
  is refused with the line of the config that is missing. Only `remove-launcher`
  also works for a link that is no longer in the config.
- With [full screen](#full-screen) on, `ps` shows two processes more for as long
  as the daemon runs: `/proc/self/fd/<n> screen-guard` and one `lipc-wait-event`.
  The daemon starts both and they end with it. By hand,
  `kindled screen-guard < /dev/null` gives the browser its bars back and ends.
- `status`, `list`, `doctor` and `--dry-run` never change file permissions;
  `init`, `sync`, `daemon` and `accept-firmware` put the config back to `0600`.

The version carries the commit it was built from (`-dirty` when `kindled/` had
uncommitted changes; a plain `cargo build` has none). Folio shows it on the
Devices page.

## Config

`/mnt/us/privatecloud/config` is a plain `KEY=VALUE` file: `#` starts a
comment, quotes around a value are ignored, the last assignment of a key wins.
The daemon reads it when it starts, so restart it after a change.

| Key | Default | Meaning |
| --- | --- | --- |
| `SERVER_URL` | required | `https://…`, or `http://IP:3000` on a trusted network |
| `API_TOKEN` | empty | the device token from Folio's Devices page |
| `DOCUMENT_DIR` | `/mnt/us/documents/PrivateCloud` | where books land: a folder of its own below `/mnt/us/documents` |
| `AUTO_DOWNLOAD` | `1` | download new books |
| `SDR_PUSH` | `1` | send reading state (page, highlights, notes) to Folio |
| `CLIPPINGS` | `1` | send `My Clippings.txt` when it changed |
| `VOCABULARY` | `0` | send the [words looked up on the Kindle](#words-looked-up) to Folio when there are new ones (needs a Folio that takes them, and no other switch) |
| `SDR_APPLY` | `0` | write newer reading state from Folio beside the book. Keep `0` with `POSITIONS=1`, see [Reader positions](#reader-positions) |
| `REMOVALS` | `0` | delete books Folio asks to remove |
| `THUMBNAILS` | `0` | put Folio's covers into the firmware's cover cache |
| `LIPC` | `0` | talk to the firmware through `lipc`: library rescan, awake test, battery, opening books and the browser |
| `HOME` | `0` | Folio Home |
| `HOME_PORT` | `8765` | its port on `127.0.0.1`, 1024 to 65535. A port that is taken means no Folio Home, not no daemon |
| `HOME_RETURN` | `1` | go back to Folio Home when a book opened from it is closed (needs `HOME=1` and `LIPC=1`) |
| `HOME_LINK_1` … `HOME_LINK_6` | none | `Label\|https://host/path`, a button on the More page. The label has 1 to 24 characters; the address is `https://`, plain ASCII, at most 300 bytes. A bad value is ignored and named by `doctor` |
| `CATALOG` | `0` | the Folio library inside Folio Home (needs `HOME=1`) |
| `POSITIONS` | `0` | each reader their own bookmark, highlights and notes (needs `HOME=1`, `LIPC=1` and two or more readers) |
| `RESUME` | `0` | a book opens [where its reader left it on the website](#the-page-from-the-website) (needs reader positions in force), and a book that is delivered again gets its page, highlights and notes back |
| `KEEP_PLACES` | `0` | a book that is replaced by a [new version](#a-new-version-of-a-book) keeps its page, highlights and notes on their words (needs a Folio that knows the way, and no other switch) |
| `FULLSCREEN` | `0` | Folio's pages on the [whole screen](#full-screen), without the browser's bars (needs `HOME=1` and `LIPC=1`) |
| `FULLSCREEN_LINKS` | none | numbers of `HOME_LINK_` entries, separated by commas, as in `1` or `1,3`: their [sites open in full screen](#sites-in-full-screen), inside a page of kindled's (needs `FULLSCREEN=1`). A number that cannot be used is left out and named by `doctor`; its link stays an ordinary one |
| `OFFLINE` | `0` | [without a network](#without-a-network) the pages say so, what is done meanwhile is kept and sent later, and the Kindle's airplane mode question does not block the browser (needs `HOME=1` and `LIPC=1`) |
| `POLL_INTERVAL` | `300` | seconds between passes |
| `FAST_POLL` | `30` | while awake: seconds between looks at the local reading state, and the first gap between questions to the server. `0` switches the fast path off. Needs `LIPC=1` |
| `PROBE_MAX` | `300` | the longest gap between questions to the server. `0` keeps it at `FAST_POLL` |
| `FULL_PASS_INTERVAL` | `1800` | a full pass at least this often while nothing changes. `0` means every `POLL_INTERVAL` |
| `MIN_FREE_MB` | `200` | free space that must remain after any write |
| `BOOK_IN_USE_SECS` | `300` | a book whose reading state changed this recently counts as open. `0` never waits |
| `THUMBNAIL_DIR` | `/mnt/us/system/thumbnails` | the firmware's cover cache |
| `CLIPPINGS_PATH` | `/mnt/us/documents/My Clippings.txt` | only ever read |
| `VOCABULARY_PATH` | `/mnt/us/system/vocabulary/vocab.db` | only ever read |
| `HARDENING` | `0` | system changes; only in a build that has them, see [Hardening](#hardening) |

A switch that is on by default is turned off only by `0`, `false`, `no` or
`off`; one that is off by default is turned on only by `1`, `true`, `yes` or
`on`. `PRIVATECLOUD_DIR` in the environment replaces the base directory, for
tests and development.

### When a pass runs

A pass runs every `POLL_INTERVAL`. With `LIPC=1` kindled can ask whether the
Kindle is awake, and while it is, it looks every `FAST_POLL` seconds:

- **for local changes**, without any network: a book whose sidecar has moved on
  since it was last sent starts a pass at once;
- **for news on the server**, with one small request (about 1 KB). The gap
  between requests starts at `FAST_POLL` after any activity, doubles while
  nothing happens up to `PROBE_MAX`, and starts over when the Kindle wakes up.

While that answers "nothing changed", full passes are only a safety net, every
`FULL_PASS_INTERVAL`. When it cannot answer (asleep, no network, `LIPC=0`), the
full pass stays at `POLL_INTERVAL`. After a pass that could not reach the
server the wait grows to two and then four times `POLL_INTERVAL`, and ends
early as soon as the server answers. Each change triggers one early pass, not
one per look.

A pass that a pause, a frozen firmware or a busy lock stopped is quiet: one
plain wait, no requests in between.

With [`OFFLINE=1`](#without-a-network) kindled knows whether there is a network at
all. Without one no pass runs and no question is sent, for as long as it lasts,
and none counts as failed; the network's return starts the pass that was left
out within seconds.

## What a pass does

**Checks first.** The userstore is mounted, there is no `PAUSE` file, and the
pass lock is free. If one fails nothing happens at all: no request, no write.

**The manifest.** kindled asks Folio for `/api/v1/manifest` with the device
token. It lists the books queued for this Kindle, never the whole library.
kindled reads manifest versions 3 and 4 and refuses anything else, follows no
redirect, and sends only the status report when Folio says the device is
paused.

**Light work, then heavy work.** Reading state, covers, `My Clippings.txt` and
the words looked up go first, so these small requests never wait behind a
download. Downloads and replacements follow, removals come last.

### Downloads

- A book comes in 4 MiB pieces into a hidden partial file, is checked against
  the SHA-256 of the manifest and only then renamed into place. A lost
  connection or a stop leaves the partial for the next pass to continue.
- `MIN_FREE_MB` must remain free afterwards. The new file is complete before
  the old one goes, so the old one's size does not count as free. Without room
  the book is skipped as `low_space`.
- More bytes than the manifest announced are cut off and the partial is
  dropped.
- A file that is already there with the right size and hash is adopted:
  recorded, not downloaded.
- Two books that would share a file name are never mixed: the second is skipped
  as `filename_collision`, and no download deletes a file another book holds.
- A book that is open is left alone (`book_in_use`): its replacement, restore
  and removal wait. "Open" means that its reading state was written within
  `BOOK_IN_USE_SECS`, or that Folio Home opened it for a reader within that
  time. A book left on one page for longer looks closed.

When Folio replaces a book's file under the same name, the sidecar stays where
it is. What it says is a count of bytes, which in a text that changed is another
sentence: see [below](#a-new-version-of-a-book). With `LIPC=1` kindled removes the old file
first and gives the firmware a moment to notice; with `LIPC=0` it is one
rename.

**A new file name** is a deletion of the old file, so it needs `REMOVALS=1`;
without it the book waits as `removals_off`. The old reading state is sent
before the download starts, and the old file goes only once that has
succeeded. With `RESUME=1` the page, the highlights and the notes go along to
the new name on the Kindle itself; with `SDR_APPLY=1` they come back from Folio;
with neither the new file starts at the beginning and the old state is in Folio.
A name that differs only in upper and lower case is the same file on this
filesystem: kindled compares inodes, not spellings, and deletes nothing.

### A new version of a book

With `KEEP_PLACES=1` the page, the highlights and the notes stay on their words
when a book is replaced by another version of it under the same name. kindled asks
Folio, which has both texts, where each place went, and writes the answer into the
sidecar beside the book and into those put aside for other readers, before the new
file is put in place.

| In the book | When its words are gone |
| --- | --- |
| the page, and the furthest page read | the nearest place that did not change |
| a highlight | it leaves the Kindle once Folio has it, and Folio keeps it with its words |
| a note, a bookmark | the nearest place that did not change |

A note stays with the highlight it was made on. With `SDR_PUSH=0` Folio may not have a
highlight: then the highlights and notes in that sidecar stay as they are, and only the
page moves. The same goes for one sidecar that Folio refuses for good, because it no
longer knows the reader or the bundle is too large; the other readers' move.

- **While a book is open** in the reader the new version waits (`book_in_use`), also
  when it is another book. So it does when the page changed while Folio was asked, and
  for a minute after Folio Home opened it. While its places are being moved, Folio Home
  opens the book for nobody.
- **When Folio does not answer**, or does not take a highlight that would leave the
  Kindle, the finished download waits for the next pass. After three such passes the book
  is replaced and nothing is moved, and when Folio does not know one of the two versions,
  at once.
- **Highlights that were not moved** still count in the version they were made in. The
  Kindle never corrects them, so kindled remembers that, and the next new version finds
  them by their words again. For books that came before kindled 0.12.0 nobody wrote down
  which version is meant: highlights and notes older than the book's file stay as they
  are, for good. The page moves in any case.
- **A sidecar file that kindled does not understand** stays as it is, with a line in
  the log.
- **A power cut** at any moment ends with the old book and its old places, or the new
  one with all of the new ones. The next pass, the start of the daemon or a tap on the
  book in Folio Home sees to it, whichever comes first, also without a network. If the
  book was read in before that, from the Kindle's own library, what is new in it stays,
  and the files from before are kept in `places.kept/` as well.

The files from before the last move are kept in
`positions/<book id>/places.before/`, by the reader's id, or `book` when nobody holds
the book. `positions/<book id>/places.json` is there only while a replacement is under
way or waits.

A book Folio removed and sends again in a new version has its places moved in the
same way when `RESUME=1` brings its sidecar back. A new version under a new *name* is
not moved. Keep `SDR_APPLY=0`: a reading state from another Kindle may count in
another version.

**Switching it off**: `KEEP_PLACES=0` and a restart. What was moved stays where it is
and is right for the file that is there. To put a book's old sidecar files back,
stop kindled with the book closed, and copy them from `places.before` over the ones
in `<name>.sdr/`; they fit the old version of the text only.

### Reading state

The Kindle keeps a *sidecar* directory beside each book, `<name>.sdr/`, with the
page, the highlights and the notes.

- **Sending** (`SDR_PUSH=1`): a sidecar that changed is packed and sent, and
  counts as sent only when Folio answers with the hash of what it stored. With it
  goes the hash of the book's file its places count in, unless they count in several.
  Sidecars over 20 MiB are reported as `too_large`.
- **Receiving** (`SDR_APPLY=1`): the newest state wins across devices. A newer
  one from Folio is checked and unpacked beside the book after the present
  sidecar was put into a backup. It waits while the book is open, while the
  clocks differ by more than two minutes, and while anything local has not
  reached Folio: kindled never overwrites what only the Kindle has.
- **Coming back with the book** (`RESUME=1`): a book that arrives without a sidecar
  gets the one Folio has before its file is put in place, so nobody can open it at
  the beginning first. Nothing that is there is overwritten, and `SDR_APPLY` may
  stay `0`. With reader positions in force every reader's comes back; theirs who do
  not hold the book are put aside. When Folio does not answer, or the Kindle has no
  room or cannot write, the finished download waits for the next pass. A bundle that
  is damaged, too large or none of this firmware's is logged, and the book does
  without it.

### Words looked up

The Kindle keeps every word that was looked up in a book, with its sentence, in a
SQLite file of its own (`VOCABULARY_PATH`). With `VOCABULARY=1` kindled sends that
file to Folio, which puts the words into the notebook of whoever was reading and
deletes the file. It is off by default: the file has the words of everybody who
uses the Kindle.

- It goes whole, when it is newer than the last one sent, after the reading states
  of the same pass, because Folio tells the reader of a word by them.
- While the Kindle is writing it (a `-journal` or `-wal` with something in it stands
  beside it) it waits for the next pass.
- An empty file, or one over 10 MiB, is not sent. That, and a refusal by Folio, is
  one line in the log and no error of the pass, and it is not tried again until the
  file changes. When Folio is busy or down, the next pass tries again.
- A Folio that does not take words is never asked to. `kindled sync --dry-run` says
  so.

### Removals

With `REMOVALS=1`, a book Folio asks to remove first has its reading state
sent. Then the book, its sidecar, its backup and the cover kindled itself
installed are deleted, and Folio is told only once they are verifiably gone. A
deletion that failed is neither reported nor forgotten. kindled only ever
deletes a plain file directly inside `DOCUMENT_DIR`.

### The status report

Every pass ends by telling Folio: free space, battery, firmware, the Kindle's
address in the network at home, kindled's version and switches, the errors of the
pass, what was skipped and why, the clock difference, and the books really on the
Kindle. The address is the IPv4 address of the Wi-Fi interface; without one the
report says that there is none. Folio closes deliveries
against that list, so only a pass that ran to its end sends it; any other pass
sends none, and Folio concludes nothing.

### Files kindled keeps

All below `/mnt/us/privatecloud`:

| File | Holds |
| --- | --- |
| `config` | the switches and the device token, `0600` |
| `state.json`, `state.json.bak` | which books are on the Kindle and what was synced. Written whole, synced and renamed into place: the Kindle loses power when it likes |
| `last-sync.txt` | the outcome of the last pass in plain words, readable over USB |
| `firmware.accepted` | the [firmware fingerprint](#firmware-fingerprint) |
| `kindled.log`, `kindled.log.1` | the log, cut at 1 MiB when the daemon starts |
| `home/` | Folio Home's titles and covers |
| `positions/` | the [sidecars put aside](#reader-positions) for other readers and, with `RESUME=1`, the [way back](#the-page-from-the-website) from a page of the website; with `KEEP_PLACES=1`, the sidecar files from before a [new version](#a-new-version-of-a-book) |
| `PAUSE` | yours: see [Pausing](#pausing) |

They are rewritten only when something changed, so an idle daemon leaves the
flash alone. Each book keeps one backup, `<name>.sdr.bak-<timestamp>`, the
newest. Leftovers of an interrupted restore are swept after an hour, partial
downloads nobody wants after a day.

### One at a time, and stopping

One pass runs at a time: a second finds the lock taken, says `another sync is
running` and ends. A second daemon refuses to start. Without a usable lock file
nothing runs at all.

`kindled stop` or SIGTERM ends the daemon at the next safe point, normally
within seconds, never in the middle of a deletion, a rename or an unpack. A
`PAUSE` file or a userstore that vanishes is noticed at the same points, and
about once per MiB of a download.

## Folio Home

The stock Home and Library of a Kindle that is not registered show an error or
nothing. Folio Home takes their place without replacing them: it is a page in
the Kindle's own browser, served by kindled on `127.0.0.1`. A tap on a book
opens it in the stock reader. It has nothing from outside and no script, except
for a small one while there is [no network](#without-a-network). It works
offline and is sized for the Paperwhite 12's browser (636 x 740 CSS pixels, or
636 x 848 in [full screen](#full-screen)) so that nothing scrolls.

`HOME=1` serves it. Opening books and the browser goes through `lipc`, so it
also needs `LIPC=1`; without that the page can be read but its books cannot be
opened, and it says why.

**The bar** runs along the bottom of every screen: Home, Library, the Library's
pages, the last sync with its button, and More. With the catalog on, a
`Catalog` cell stands before More; without it the first `HOME_LINK` has a cell
of its own on Home.

- **Home**: the book read last as one large button (*Continue reading*, *Start
  reading* or *Read again*) and the next books below it: as rows when there are
  two to four, as a shelf of covers from five. A book without a cover gets a
  typeset one. A book whose file is missing is a dashed tile and no button. A
  book still coming from Folio is a tile marked *On the way*.
- **Library**, from seven books: all of them in a grid of 15 a page. Up to
  three pages have their own cells in the bar; with more, arrows take their
  place.
- **More**: your links, the books on their way, the last sync, how many books
  there are, how much space is free, and the Kindle's address in the network at
  home. Without Wi-Fi there is no address, and between the browser's bars six links
  and a full list of books on their way leave no room for it.
- **Sync**: the bar says when the last sync was and how it went. A tap asks for
  one; the page refreshes itself once, 15 seconds later.

Books being read come first, then new ones, then finished ones. A book is
finished past 96%, the same mark as on the website.

**Where it comes from.** An ordinary pass writes titles, authors, progress and
small covers into `home/`, each cover checked against its hash. The page only
reads local files and never talks to the server. The percent is Folio's, as of
the last sync; the order also uses what this Kindle knows, so it is right
offline.

**Opening it.** `kindled home install-launcher` writes
`/mnt/us/documents/Folio.sh`, which the Kindle's library lists like a book; a
tap opens Folio Home, and starts the daemon first when none is running: after a
reboot, without the boot job, that tap is what brings syncing back. A daemon
stopped by hand is started again by a tap too; to keep Folio still, use
[`PAUSE`](#pausing). The page's address holds a secret that changes every time
the daemon starts, so a tab left open from before answers 404; open it from the
launcher again.

**Coming back.** With `HOME_RETURN=1`, closing a book that was opened from Home
brings Home back instead of the stock library. One `lipc-wait-event` process
watches while the book is open. Anything it does not expect (another
application, a book left open for more than twelve hours) ends the watch
instead of acting, and Home is then one tap on the launcher away.

**When it only reads.** While kindled is [paused](#pausing) or the firmware is
not accepted, Folio Home shows a banner, opens nothing and brings nothing back.

## Full screen

With `FULLSCREEN=1` every page of Folio Home and of the catalog fills the
Kindle's screen: the browser's address bar and the Kindle's status bar are gone,
and the page has 636 x 848 CSS pixels instead of 636 x 740. It is still the
Kindle's own browser. `HOME=1` and `LIPC=1` are needed as well; `kindled doctor`
says which one is missing.

**The header.** Every page starts with a header as tall as the Kindle's status
bar:

- on the left the name of the [reader](#readers), when there are readers;
- in the middle a small **handle**. A tap on it lays the Kindle's own status bar
  over the header: the clock, Wi-Fi, the battery, and the pull-down with the
  brightness and the settings. A tap anywhere on the page takes it away again
  and does nothing else;
- on the right **Close**, which leaves Folio for the Kindle's own home screen.
  The Folio icon in the Kindle's library brings it back. If the Kindle does not
  let go, the page says *Could not leave Folio.* and has the browser's bars, with
  their ✕.

Folio shows no clock or battery of its own: a page without scripts would show an
old time, and the Kindle's bar is live.

**The room gained** goes to a larger cover on Home, larger covers in the
Library, nine rows instead of eight in the catalog's lists, six books instead of
five on its front, and up to nine lines of a book's description. The rows and
the longer descriptions come from Folio; a Folio that does not know the request
sends what it always did, and the pages are right with that too.

**Links.** A link on More opens with the browser's normal bars: address, back
and ✕. The next Folio page is full again. A link of your choice can stay in full
screen instead, see [Sites in full screen](#sites-in-full-screen).

**Books.** The stock reader looks as it always does. Just before a book opens,
and with `HOME_RETURN=1`, kindled tells the Kindle to show the browser at Folio
Home when the book is closed. The way back is then direct, without the Kindle's
library in between, and about two seconds shorter. Where the Kindle does not
take that, the watch described under [Folio Home](#folio-home) brings Home back.

While the book is read, the browser behind it may or may not have its bars; closing
the book shows a full page either way, at most after a moment with bars.

**Look-ups.** A look-up from inside a book, in Wikipedia for example, can open
the browser on another site. It has the browser's normal bars a few seconds after
it appears.

**When the bars come back.** A site without an address bar, or a page whose
server is gone, would be a trap. One thread of the daemon, the **keeper**,
decides whether the bars should be away. It follows the Kindle's own events about
which application is in front, through one `lipc-wait-event` process that runs as
long as the daemon does:

| When | The browser |
| --- | --- |
| a Folio page is about to be drawn | has no bars |
| the handle was tapped | has the Kindle's status bar over the page's header |
| *Close*, a link on More that leaves Folio, or a Folio address that is *Not found* | has its bars back |
| the handle was tapped over a [site](#sites-in-full-screen) | has its bars back, or loses them again |
| any application but the browser and the stock reader comes to the front | has its bars back at once |
| the browser comes to the front and no Folio page is asked for within three seconds | has its bars back |
| kindled is [paused](#pausing), or the firmware is not accepted | has its bars back with the next page |
| the daemon starts, stops or dies | has its bars back |

A browser that has just been started has its bars, and puts them back once more
while its first page loads. The keeper looks again during the first five seconds
and takes them away again, so a cold start can show the bars for a moment. A
starting browser can also show something other than Folio for two or three
seconds: another site, or Amazon's bookmarks. The keeper is told whenever Folio is
being opened, by `kindled home open` or on the way back from a book, and then asks
the Kindle for Folio again, once for each of the two.

When the bars cannot be given back at once, the keeper tries again every two
seconds. While the Kindle's events cannot be read, pages are drawn with the bars.

**The guard** is a second process, `screen-guard`, for the case that the daemon
dies, by `kill -9` or for want of memory. It waits on a pipe the daemon holds
open, and when the pipe closes it gives the browser its bars back and exits. If
the X server fails it tries again every second, for five minutes at most; without
an X server it ends at once. It runs from a copy of the binary in memory, so
`pidof kindled` and `killall kindled` do not find it. It takes no lock and is not a
daemon: `kindled stop` and the KUAL menu do not count it as one. If it cannot be
started, or ends before the daemon, there is no full screen until the next start,
and the log says so.

In daily use the daemon has about 1.9 MB resident, the guard 0.5 MB and the
`lipc-wait-event` process 1.4 MB. [`OFFLINE=1`](#without-a-network) adds one more of
the last.

**What is not covered.**

- Both processes killed at the same moment leave the bars away until the next
  start of the daemon, or until `kindled screen-guard < /dev/null` is run. The
  runbook's troubleshooting section says how to get out of a page that does not
  answer.
- A daemon that dies while a book is being read, or is stopped then while kindled
  is [paused](#pausing) or the firmware is not accepted, does not take back the
  return it asked the Kindle for. Closing the book then shows *Not found*, or that
  the page cannot be reached, with the browser's bars: the address ended with that
  daemon. The Folio icon opens Home again.

**What it does to the Kindle.** It rewrites the title of the browser's window,
through the X server that runs on the Kindle, and nothing else. The Kindle's
window manager reads from that title which bars a window gets and lays the
window out again at once. Nothing is written to disk, and a new browser starts
with its own title. kindled looks at the title first and only changes one it
recognises; with any other title, without the X server or without a browser
window the page is drawn for the browser with its bars, as with `FULLSCREEN=0`.

**Switching it off**: `FULLSCREEN=0` and a restart of the daemon. The bars are
back when the daemon stops, and there is nothing else to undo.

### Sites in full screen

A site of your own, a knowledge base for example, can fill the screen as Folio's
pages do. Give it a link and name the link's number:

```sh
HOME_LINK_1=Notes|https://notes.example.org/
FULLSCREEN_LINKS=1
```

The site is shown in a frame inside a page of kindled's, so what is on the screen
always has kindled's header, whatever the site does.

**The header**, from the left:

- **‹ Folio** goes to Folio Home;
- the **label** of the link starts the site again from its first page;
- the **handle** gives the browser its bars back, address and status bar together,
  and takes them away again at the next tap. The site keeps its place;
- **Close** leaves for the Kindle's home screen.

Links, forms and the keyboard work inside the frame, and dragging scrolls it. The
site cannot run scripts there, so one that needs them does not work this way.

**When the site does not come.** Below the header a site that is down leaves the
browser's own error, and one that does not let itself be shown in a frame an empty
page. A link inside the site that leads to another site ends in such an error
too, because only the site of the link may fill the frame; one that wants a new
window does nothing. A tap on the label starts again.

**What the site must allow.** Most sites forbid being shown inside another page.
Yours has to name kindled's, with your `HOME_PORT`:

```text
Content-Security-Policy: frame-ancestors http://kindle:8765
```

and send no `X-Frame-Options`. A cookie it needs must be `SameSite=None; Secure`:
in a frame the browser drops the others. For kb both are one setting:

```toml
[reader]
frame_ancestors = ["http://kindle:8765"]
```

`kindled doctor --online` asks the site once and warns when it does not answer,
forbids the frame or only redirects. When a site sends the same header twice, it
sees the last one.

**When it is an ordinary link.** With `FULLSCREEN=0`, while kindled is
[paused](#pausing), without the guard or when the X server does not answer, the
site opens as every other link does, with the browser's bars. When another
application was in front meanwhile, the site comes back under its header but with
the browser's bars; the handle takes them away.

**An icon of its own.** `kindled home install-launcher 1` writes
`/mnt/us/documents/Folio-link-1.sh`. The Kindle's library lists it under the
link's label; a tap opens the site in full screen and starts the daemon when none
is running. While kindled is paused it opens nothing, like the Folio icon. The file
holds the number and the label, not the address. After a change of the link
restart the daemon, and after a change of the label install the icon again. `kindled home remove-launcher 1` deletes it.

**Switching it off**: empty `FULLSCREEN_LINKS` and restart the daemon; the link
opens with the browser's bars again. Remove the icon as well: it is refused from
then on. kindled 0.8.0 ignores the key, and with it an icon left behind does
nothing but write a usage line to `kindled.log`.

## The catalog

With `CATALOG=1`, Folio Home also shows the whole Folio library: browse it, see
what is on this Kindle, and send a book here. The device's *Catalog on the
Kindle* switch in Folio must be on too.

- **Browse** by author, series, shelf or title, search titles, and search inside
  books when Folio has indexed their text.
- **A book's page** has its cover, its description, its state on this Kindle and
  one button for what can be done: *Send to this Kindle*, *Try again*, *Keep
  it*, *Remove from this Kindle* or *Open*. While a book is on its way the page
  refreshes itself, for about three minutes. A book with DRM is never offered;
  the page says why.
- **Remove** asks first, needs `REMOVALS=1`, and works at most ten times an
  hour.
- **Notes** lists highlights and notes, four to a page, of the whole library or
  of one book. When Folio knows two or more readers, the last line of each
  starts with the name of who made it, and tabs over the list choose whose are
  shown: *Everybody*, or one of the readers who made any. The list of the whole
  library starts with those of whoever is reading, like Home and the Library; a
  book's starts with everybody's, because its link counts them all. The choice
  holds while paging and into a book and back. The tabs need a Folio that
  offers them. The device's *Show notes and highlights on the Kindle* switch in
  Folio turns the notes on.

One thread talks to Folio for all of this: one request at a time, none
repeated, at most 30 a minute, and it waits when Folio says so. When the answer
takes more than two and a half seconds the page says *Asking Folio* and tries
again by itself. A few screens and covers stay in memory, a screen for two
minutes at most; nothing is written to the userstore. When Folio cannot be
reached it says so, and the books on the Kindle still open from Home. With
[`OFFLINE=1`](#without-a-network) the screens seen before can still be opened
without a network, and a book can be sent from them.

## Readers

Several people can share one Kindle and one Folio, with no passwords between
them. A book on the Kindle belongs to the reader who sent it; everybody can
still see and open everybody's books. Folio decides whether there are readers
(the device's *Reader profiles* switch); kindled has no key for it. With fewer
than two readers none of this section applies and the pages are the ones
described above.

- **Who is reading.** Every Home belongs to one reader, the *active* one, whose
  name stands in the top right corner. A tap on it opens **Who's reading?**: a
  card per reader with their book and how far they are, their books on this
  Kindle and a few numbers (streak, reading time this week, books finished).
  Another card switches to that reader. Below stands the active reader's
  highlight of the day. Up to six readers fit.
- **Home** shows the active reader's books and the shared ones, those nobody
  owns.
- **Library** has a tab per reader and one for all, from the first book on, and
  three orders: recent, title, author. Covers of other readers' books carry
  their owner's name. With the catalog on, the caption under a cover leads to
  the book's page.
- **The catalog** is asked as the active reader: its front page has suggestions
  for them, a book they send is theirs, and a book's page says whose it is.
  *Make it mine* takes over a book of somebody else.

The choice of reader is kept in memory and written down by the next pass of the
daemon, or at once without a network when `OFFLINE=1`; after a restart the last
one written is active. A pass started by hand beside the daemon does not know the
choice and leaves the stored one alone. Ownership comes with the manifest, so *Make
it mine* and a book just sent show on Home and in the Library after the next sync.

### Children

A reader can be a **child**. An admin says so on Folio's Users page and chooses
there which categories the child sees; kindled has no key for it.

**What a child sees.** The books that suit them, whoever they belong to, on Home,
in the Library and in the whole catalog, search included, and nothing else. Folio
says which these are: the books of the chosen categories, the ones a parent added,
and the ones sent to or by the child, without the ones a parent hid. Without a
network the Kindle goes by the last sync, and a book Folio has said nothing about
is hidden; so is one that is still on the Kindle but that Folio no longer lists,
because it was deleted, merged into another or its file cannot be found. The
Library has one tab. *Who's reading?* shows the others by name
alone, without books or numbers. Notes lists only what the child marked. A child
can send themselves books from their catalog, under the same limits as everybody.

**Links are hidden.** While a child is reading, More has none of your links and not
the Kindle's address, and the icon of a [site in full screen](#sites-in-full-screen)
opens the child's Home.

**Leaving.** The Kindle goes from a child to a grown-up with one tap, or, when a
code is set for this Kindle on its page in Folio, after its four digits. Between
children it is always one tap. A wrong code changes nothing and may be tried again.
The digits are in no address, on no page and in no log. A new code arrives with the
next full pass, or with *Sync now*.

> **What the code does not protect.** It keeps a child in their part of the
> catalog. It does not lock the books that are on the Kindle: *Close*, then the
> Kindle's own library, lists and opens all of them.

- **Nothing switches by itself**: whoever hands the Kindle to a child chooses the
  child first.
- **After a restart** the reader is the last one that was written down. A switch
  to the child made without a network and with `OFFLINE=0`, or while kindled is
  paused, is only in memory: when the Kindle restarts before the next sync, the
  reader from before is back. With `OFFLINE=1` a switch without a network is
  written down at once.
- A child beyond the sixth reader is not on the Kindle, like any other reader.
- A kindled older than 0.10.0 shows a child the filtered catalog, but every book on
  the Kindle, and lets them switch with one tap. Folio's page of the Kindle says
  so.

## Reader positions

The Kindle keeps one sidecar beside a book, so whoever reads it moves
everybody's bookmark. With `POSITIONS=1` each reader has their own bookmark,
highlights and notes in the same book, sees their own percent on every page,
and their reading counts for them.

It is in force while `POSITIONS=1`, `HOME=1`, `LIPC=1` and there are two or
more readers.

> **Two things to know.**
>
> - It works for books opened **from Folio Home**. A book opened from the
>   Kindle's own library is read on whatever bookmark lies beside it; kindled
>   does not see that open.
> - **Keep `SDR_APPLY=0`.** kindled knows when Folio Home opened a book, not
>   how long it stays open. A newer state from Folio could be written beside a
>   book somebody is still reading, and the reader would write its own older
>   one over it on closing. `kindled doctor` warns when both are on.

**How it works.** The sidecar beside a book is the *live* one and belongs to one
reader, the book's *holder*. Every other reader's is *put aside*, whole:

```text
/mnt/us/privatecloud/positions/<book id>/slot.json      who holds the live sidecar
/mnt/us/privatecloud/positions/<book id>/<reader id>/   that reader's sidecar, put aside
```

When the active reader opens a book somebody else holds, kindled renames the
live sidecar into its holder's directory, renames the active reader's back
beside the book, writes the new holder into `slot.json`, and only then opens
the book. A reader without a sidecar starts at the beginning. Nothing is deleted,
and nothing is copied, except for a sidecar that was made outside `documents/`:
the userstore does not rename such a one back beside the book. The sync loop is woken, so the sidecar put aside
reaches Folio.

**Whose the first bookmark is.** The owner's; a pass writes that down for every
owned book, so a later *Make it mine* does not hand the old owner's bookmark to
the new one. For a shared book it goes to the first reader who opens it from
Folio Home.

**When a swap is refused, the book is not opened**: better that than reading on
somebody else's bookmark.

| The page says | Because |
| --- | --- |
| *The bookmark of this book is still being saved. Try again in a moment.* | the reader application is in front, the sidecar was written less than two seconds ago, a pass is packing it, or the book's file is being replaced under a new name |
| *This book is being updated. Try again in a moment.* | a pass is replacing the book's file at this moment. Under a new file name that lasts for the whole download, which on slow Wi-Fi is minutes: the old sidecar was sent before it and is deleted after it, so what is read in between would be lost. Or a replacement was cut short and its places cannot be put right yet, because the reader application is in front or another kindled is at work. This is said with reader positions off too |
| *Your bookmark of this book could not be put in place.* | anything else, with the reason in `kindled.log` |
| the paused page | the `PAUSE` file, or the userstore check |

**A swap cut short** (the daemon died between two renames) is finished or
undone from what is on disk, at the next start, pass or open, once the book is
at rest. Until then nothing of that book is synced or removed, and the log says
`the unfinished swap of <id> waits`. A directory whose owner cannot be known is
kept as `live.kept-<seconds>` and never sent.

**Sync.** Every sidecar is sent under its own reader's name, the live one and
the ones put aside. State from Folio is only ever written to the live one, and
only the holder's own. When Folio no longer knows a reader, their sidecar
cannot be saved any more: that is logged and holds nothing else up. For
`BOOK_IN_USE_SECS` after Folio Home opened a book for a reader the book counts
as open.

**Removing or renaming a book** sends every reader's sidecar first; if one of
them fails, nothing is deleted. The sidecars put aside survive a new file name,
and a book adopted again under a new id takes them along.

**What each reader sees.** Percent, last read and the order of the shelves are
the active reader's own. The percent is Folio's for that reader; the last read
is the newer of Folio's and the bookmark on this Kindle. A book of somebody
else that a reader has started stands on their Home too, with the owner's name
on its cover. After their first session in it the percent appears with the next
sync.

**A broken `slot.json`** (damaged, or written by a kindled that knows more)
stops everything for its book: it is not opened from Folio Home, not synced and
not removed. `kindled doctor` names the file. `kindled home status` says
whether reader positions are in force and how many books have more than one
bookmark.

**Switching it off**: `POSITIONS=0` and a restart, or *Reader profiles* off in
Folio. Nothing is swapped back and nothing is deleted: each book keeps its last
holder's sidecar, which is still synced under that name, and the others wait
under `positions/` until it is on again.

**Before installing a kindled that does not know reader positions**, open every
book once as its owner from Folio Home and let a pass finish. Such a kindled
sends the sidecar beside a book without a name, and Folio files it under the
owner. The runbook has the details.

## The page from the website

Who reads on the website and on the Kindle finds the book on the Kindle where they
left it on the website, with `RESUME=1`. It needs [reader positions](#reader-positions)
in force, a Folio that knows it, and two clocks that agree within two minutes.
`kindled doctor` and `kindled home status` say what is missing. It also needs kindled
0.10.1: the userstore refuses the way 0.10.0 renames the page file, so that version
asks and then says *The page could not be set.*, and opens a book never opened here
at its beginning.

**The rule** is that a book opens at the page its button shows. When the website's
page is the later one, the button shows its percent, and on Home the large one says
*from the website*. The website and the Kindle count percent differently: the same
page can differ by 1 to 3 points.

| The website's page is later, and | The book |
| --- | --- |
| it is further on, and the button said so | opens there |
| the reader has not opened the book on this Kindle yet | opens there |
| it is behind the Kindle's page | asks, with the Kindle's page first |
| Folio knows it only by how far it is, not by its words | asks, and says *about* |
| it is past 96%, where a book counts as finished | asks |
| it is newer than what the button said | asks |

Who is new to the book here is asked only when the page is not certain or is past
96%.

The question is *Where do you want to continue?*, with a button for the website's
page and one for the Kindle's. Until it is answered nothing is moved, written or
opened. When both pages are nearly the same, when the Kindle's is the later one, or
when the Kindle's cannot be read, the book opens where the Kindle has it. A book
opened from the Kindle's own library counts as read there.

**How it gets there.** The places come with every sync, for a Kindle without a
network. A tap on a book also asks Folio for the newest one, and waits two seconds
at most; within a minute of an answer, or of none, it does not ask again. A sync
does not save the question: Folio may not have worked out the place by then. After
`RESUME=1` is set, one sync tells Folio about it and the one after brings the first
places.

**Going back.** For 24 hours after a book opened at the website's page, Home says
*Opened at 34% from the website.* with *Change*: back to where the Kindle was, or
keep it. Going back changes only the page, and the furthest page read with it:
highlights and notes made since stay. It ends early when the book is replaced by
another version.

**Which books have no place.** A PDF, a KFX file, the text version of a PDF and an
old MOBI without a KF8 part: these open as they always did. Neither has a place
that was made for another file than the one on this Kindle.

**What is written.** The page and its time in the reader's own `<name>.azw3f`,
right before the book opens and under the same conditions as a swap. A reader
without a sidecar gets a new one with this one file. Highlights and notes are in
`<name>.azw3r`, which kindled neither opens nor changes for this. The file from
before stays as a copy, and the way back beside it:

```text
/mnt/us/privatecloud/positions/<book id>/<reader id>.before/   the page file before the last change
/mnt/us/privatecloud/positions/<book id>/resume.json           what *Change* needs
```

A page file with anything in it that kindled does not understand is not changed at
all. When the page cannot be written the book is not opened and the page says *The
page could not be set.*; the reason is in `kindled.log`, and the next tap opens the
book where the Kindle has it.

**Switching it off**: `RESUME=0` and a restart. Pages that were set stay as they
are.

## Without a network

With `OFFLINE=1` (it needs `HOME=1` and `LIPC=1`) one sentence is the whole of it:
**what you have started is on the Kindle and works without a network; whatever you
do meanwhile is kept and sent by itself when the network is back.** There is nothing
to press, before or after.

**How it knows.** kindled asks the Kindle whether Wi-Fi is switched on and
connected, and one `lipc-wait-event` process tells it when that changes. It never
concludes it from a request that failed: with Wi-Fi connected and the line down it
behaves as with `OFFLINE=0`.

**The bar** says `Offline · synced 10:55`, the time of the last sync that worked, or
`Offline · 3 to send` while something waits. Where the bar is narrow only one half of
it is there. In airplane mode the button beside it is **Turn on Wi-Fi**: it ends
airplane mode, the page looks again every ten seconds, and the sync runs by itself
once the Kindle is connected. With Wi-Fi on but no network there is no button,
because the Kindle connects without one.

**The Kindle's own question.** Without a network the browser asks the system for a
connection at every page load, whatever the address. In airplane mode the Kindle then
lays *Do you want to turn Airplane Mode off?* over the page, and no link works until it
is answered; with Wi-Fi on but no network it shows that it is connecting, for up to two
minutes, and then a list of networks. Two things keep that away:

- While there is no network, and only then, every page of Folio has a small script. It
  fetches the next page and puts it in the place of the old one, which is no page load
  for the browser. It does so for links, for buttons and for a page that looks again by
  itself. Once the network is back, the next tap is a page load again and the
  script is gone.
- The first page is still loaded: after the browser was started, or when you switch to
  airplane mode with Folio open. In airplane mode kindled looks for the question for
  about 12 seconds then, takes it away and tells the browser to go on without a network.
  You may see it for a moment. kindled answers three times at most, and only a question
  it has seen on the screen. Without a network but not in airplane mode the Kindle may
  show once that it is connecting. When you follow a link to a site outside, the question
  is yours.

**Books.** Everything on Home and in the Library opens as always. Where you left a
book, highlights and notes are sent with the next sync.

**The catalog.** The screens you have seen since the daemon started, 24 at most, open
again under the line *This page is as you saw it* with its time. Any other one says
*The catalog needs a network.* From a book's page seen before you can send the book
to this Kindle: it is written down, 20 books at most, stands under *On the way*, and
Folio is asked for it when the network is back, in the order they were sent, also after
a restart. When Folio then says no, because the book has been deleted for example,
Home says so once and leads to the reason. *Remove*, *Keep it* and *Make it mine* need
the network.

**kb.** For a site of [`FULLSCREEN_LINKS`](#sites-in-full-screen) that offers it (kb
does), kindled keeps copies of the documents you have started and of a few new ones:
20 MB in all, looked after at most every ten minutes while the Kindle is awake and
online. Without a network they stand in the place of the site, each a whole page
under the same header. *Next*, *Finished* and *Mark as read*
work, and you can write a comment or a reply; it stands under the page as waiting. Search,
other documents and the comments of others need the network. When it is back, what you
did is sent first, with the time you did it, and the next tap leads to the same page on
the site. When the link was revoked or has expired, its copies are deleted and its page
says so. A child gets none of this, like the site itself.

The copies are the site's own pages, served by kindled itself: they run no script of
their own and load nothing, and their forms reach nothing of Folio but the things
above and the buttons of the header. They are not in a frame, because every new frame makes the
browser ask for a network. Of the pages you turn in a document only the furthest and the
last are sent, of the marks you set only the last; up to 140 comments and replies can
wait for each site. The address of the link, which is a secret, is in none of the files
and in no log line. New copies are written only while `MIN_FREE_MB` stays free. A
document that does not arrive within a minute is tried again after 15 minutes, then
ever later, and does not hold up the others. While kindled is
[paused](#pausing) nothing is sent to the site or fetched from it. When the site does not answer although Wi-Fi is connected, the
copies stay for another half minute before a tap tries the site again.

**The files**, all in `/mnt/us/privatecloud`:

```text
outbox.json   books sent from the catalog that wait for Folio
kept/         the copies of kb's documents, and what waits to be sent to the site
```

They are as readable as everything else on the userstore to whoever plugs the Kindle
into a computer: the copies hold the text of your documents.

**Switching it off**: `OFFLINE=0` and a restart. What still waits stays in the two
places above and is sent when it is switched on again; to forget it, stop the daemon and
delete them.

## Pausing

Three independent ways, each leaving the books as they are:

- **The `PAUSE` file.** Create an empty `/mnt/us/privatecloud/PAUSE`; over USB is
  enough. No pass goes further, no request is made. Delete it to resume.
- **The pause switch in Folio.** kindled sees it at its next question to the
  server and from then on sends only the status report. A pass already running
  finishes.
- **`kindled stop`**, or *Stop background sync* in KUAL.

Folio Home only reads while kindled is paused, and is gone when it is stopped.
With [full screen](#full-screen) on, the browser has its bars in both cases.
`HOME_RETURN=0` switches off only the way back from a book, `FULLSCREEN=0` only
full screen, `OFFLINE=0` only what is done [without a network](#without-a-network),
`HOME=0` all of Folio Home.

## Firmware fingerprint

A system update can change everything kindled relies on, so kindled remembers
the firmware it was accepted on. The first pass writes the firmware string to
`firmware.accepted`. When a later pass reads another one, or none, it writes no
book, sends only the status report, and says so in `last-sync.txt`, in `doctor`
and in Folio, until you have looked at the device and run:

```sh
kindled accept-firmware
```

The same happens when the file is missing although kindled has already delivered
books: a lost fingerprint is never silently recorded anew.

## Orphans

A book that kindled delivered and Folio no longer mentions, neither to keep nor
to remove, is an *orphan*. kindled reports it, marks it in `kindled status` and
**never** deletes it. When a new delivery wants its file name, the new one is
skipped as `filename_collision` until you delete the orphan by hand, unless the
two files are identical: then the orphan is adopted under the new id and
nothing is downloaded.

## Touched outside the userstore

The complete list, with [hardening](#hardening) off. A test fails when the
source gains an absolute path or a program that is not accounted for.

| What | Access | When |
| --- | --- | --- |
| `/var/run/kindled.lock` | create, lock | every real pass |
| `/var/run/kindled-daemon.lock` | create, lock, holds the daemon's pid | while the daemon runs; `kindled stop` |
| `/var/run/kindled-sdr.lock` | create, lock | for the moment a sidecar is packed, unpacked, deleted or swapped |
| `/var/run/kindled-home.url` | create `0600`, remove on stop | `HOME=1`: the page's address, for `kindled home open` |
| `/var/run/kindled.pid` | written and removed by the KUAL script | KUAL start and stop |
| `/proc/<pid>/cmdline`, `/proc/mounts`, `/proc/usid` | read | `kindled stop`; `doctor`; the serial number for the status report |
| `/etc/prettyversion.txt`, `/etc/version.txt` | read | the firmware string |
| `/etc/hosts` | read | `doctor`: does `kindle` mean this device? |
| `/sys/class/power_supply/*/capacity` | read | battery |
| `uname`, `statvfs` | system calls, read | `doctor`; free space |
| `getifaddrs` | asks the system for its network interfaces, read | the address of the first `wlan` interface that is up: for the status report, and when More is opened |
| `/dev/urandom` | read, 32 bytes | `HOME=1`: the page's secret, once per start |
| `127.0.0.1:<HOME_PORT>` | listen | `HOME=1`, while the daemon runs. `kindled home open` connects to it |
| `lipc-set-prop com.lab126.scanner` and `com.lab126.ccat` | run | `LIPC=1`: library rescan after a change |
| `lipc-get-prop com.lab126.powerd` | run | `LIPC=1`: awake? battery? |
| `lipc-set-prop com.lab126.appmgrd start …` | run | `HOME=1` and `LIPC=1`: open a book, or the browser at Folio Home or a site's page |
| `lipc-get-prop com.lab126.appmgrd activeApp` | run | while a book opened from Home is watched, and before a sidecar is swapped |
| `lipc-wait-event com.lab126.appmgrd` | one process, while a book opened from Home is being read | `HOME_RETURN=1` |
| the same, once more | one process, while the daemon runs | `FULLSCREEN=1`: which application is in front |
| the same for `com.lab126.wifid` | one process, while the daemon runs | `OFFLINE=1`: Wi-Fi connects, disconnects or is switched off |
| `lipc-get-prop com.lab126.cmd wirelessEnable` and `com.lab126.wifid cmState` | run | `OFFLINE=1`: is there a network? With a page or a look of the sync loop, at most every 3 seconds |
| `lipc-set-prop com.lab126.cmd wirelessEnable 1` | run | `OFFLINE=1`: *Turn on Wi-Fi* |
| `lipc-set-prop com.lab126.pillow pillowAlert …`, then `com.lab126.browserConnectionUtils wirelessOn cancel` | run | `OFFLINE=1`, in airplane mode: the answer to the Kindle's question over a browser kindled has just started |
| `/tmp/.X11-unix/X0` | connect: read the titles and sizes of the windows, rewrite the title of the browser's | `FULLSCREEN=1`: when a Folio page is drawn and in the seconds after, when something else comes to the front, and when the daemon starts, stops or dies. `OFFLINE=1`: only read, for the seconds after a start of the browser in airplane mode. `doctor` only looks whether it is there |
| `screen-guard`, a copy of the binary in memory (`/proc/self/exe` read, `/proc/self/fd/<n>` run; the binary itself where no copy can be made) | one process, waiting | `FULLSCREEN=1`, while the daemon runs |
| `lipc-set-prop com.lab126.appmgrd saveContextToView …` | run | `FULLSCREEN=1` and `HOME_RETURN=1`: Folio Home, just before a book opens; the Kindle's library instead, when the Kindle refuses the book or the daemon stops while it is being read (not while kindled is paused or the firmware is not accepted) |
| `lipc-set-prop com.lab126.appmgrd startView …` | run | `FULLSCREEN=1`: *Close* shows the Kindle's home screen |
| SIGTERM to the daemon | signal | `kindled stop` |

The files under `/var/run` are on tmpfs; where that cannot be written they are
in `/tmp`. Programs are found through `PATH`. The only machine kindled talks to
is the one in `SERVER_URL`. `kindled doctor --online` also asks the sites of
`FULLSCREEN_LINKS`, once each, and with `OFFLINE=1` the daemon asks them for the
copies it keeps. The device token never goes there.

Inside `/mnt/us`, outside its own directory, kindled writes to `DOCUMENT_DIR`,
to `THUMBNAIL_DIR` (only with `THUMBNAILS=1`) and to
`/mnt/us/documents/Folio.sh` and `Folio-link-<n>.sh` (only by the launcher
commands), and reads `My Clippings.txt` and, only with `VOCABULARY=1`, the Kindle's
vocabulary file.

## Hardening

Two system changes meant to keep a certain reader application and its settings
in place. They need a binary built with `cargo build --features hardening`,
which `build-kindle.sh` does not do, **and** `HARDENING=1`. Without both the
code does nothing, and in the normal build it does not exist. Leave it off: it
was only ever used on a Paperwhite 11 with firmware 5.19.2 and refuses any
other firmware.

When it is on, each pass applies what Folio's device page says:

| Setting in Folio | On | Off |
| --- | --- | --- |
| modern reader | creates `/var/local/ENABLE_KPPREADER` and `DISABLE_KPPREADER_WEBLAB` and makes them immutable | deletes `ENABLE_KPPREADER` |
| freeze experiments | makes `/var/local/kindleforeink_weblabs.json` immutable and adds an `iptables` rule against TCP packets containing `kwis-opf` | reverts both |

It also reads `/var/log/messages` to see whether the modern reader is active. To
back out, switch both settings off in Folio while `HARDENING=1` is still set,
let one pass run, then set `HARDENING=0`; the other way round leaves everything
in place. The runbook has the revert by hand.

## Security

**kindled runs as root.** A file name from the server is only ever used as one
plain name inside `DOCUMENT_DIR` or the cover cache. A bundle of reading state
is checked before anything is unpacked: no absolute path, no `..`, no link, a
bounded size.

**The connection.** Use an `https://` `SERVER_URL` when the server has a
certificate. Plain `http://` works and is acceptable on a trusted network, but
the device token then travels in the clear with every request, and whoever can
change the traffic can change books and hashes alike. Across anything else, put
a tunnel around it. Redirects are never followed.

**The device token** is in the config, which kindled keeps at `0600`. The
Kindle's userstore ignores file modes, so whoever holds the unlocked device or
plugs it into a computer can read it. It is sent only to `SERVER_URL` and never
logged.

**Folio Home** listens on `127.0.0.1`. The threat is another web page in the
same browser, or another process, that tries to read it or press its buttons:

1. Every address starts with 64 random hex digits, new at every start of the
   daemon and compared in constant time. Without them every request gets the
   same 404.
2. `Host` must be exactly `kindle:<port>`, which stops DNS rebinding.
3. A button is a POST whose `Origin` and `Referer`, when present, must be the
   page's own. `null` and foreign ones are refused.
4. The page allows itself no script and nothing external
   (`Content-Security-Policy: default-src 'none'`), and escapes everything it
   shows. [Without a network](#without-a-network) it allows one script, by the
   hash of its text (`script-src 'sha256-…'`), and that script may talk to
   kindled only (`connect-src 'self'`). Any other script stays forbidden, in the
   copies of kb's pages too. The script marks its requests with a header, which
   another web page cannot send; no check is left out for it.
5. A book is named by its id and looked up in kindled's own state; a path is
   never taken from a request. Requests are small, one at a time and limited in
   time.

The page's address, and with it the secret, can be seen in the browser's
history and for a moment in the process list. With full screen on, the Kindle's
application manager also holds it while a book opened from Folio Home is open.
It is never logged by kindled; whether the firmware's own log keeps it is not
known.

**Full screen** talks to the Kindle's X server through its local socket. On the
Kindle that socket asks nobody who they are: any program on the device can use
it, with or without kindled, and kindled neither opens nor closes that door. It
only rewrites a title that starts with `L:A_` and names
`ID:com.lab126.browser`, so a firmware that names its windows differently is
left alone. A page without an address bar could be imitated by another site, so
the bars are put back before a link is followed. The address behind a link on
More names it by its number among your `HOME_LINK_` entries and never carries
another address. *Close*, the handle and the word from `kindled home open` that
Folio is being opened are POSTs under rules 1 to 3. With `FULLSCREEN=0` none of
these addresses exists.

**A site in full screen** is a guest in a page of kindled's:

- That page is the only one whose policy lets something from outside in
  (`frame-src`), and it names the one origin of the link. Its address takes a
  number of `FULLSCREEN_LINKS`, never an address, and any other number is the 404.
- The site can learn the origin it is framed by, `http://kindle:<port>`, and
  nothing more: it gets no referrer, so never the page's secret, and the browser
  keeps the two apart as different origins. Rule 3 refuses a form it sends to
  kindled.
- The frame is sandboxed. The site may show pages, send its own forms and keep its
  own cookies. It cannot run scripts, open windows, or replace the page around it,
  so it can neither remove the header nor put itself in its place.
- What the header says is kindled's; what stands below it is the site's. There is
  no address bar to check it by, so frame only a site you trust.
- When the link's address holds a secret, a share link for example, it is in the
  config and in the page on the screen. Around the frame kindled names only the
  site's origin in a header, and the address stands in no log, no icon and no
  message. Opened as an ordinary link it is in the address bar and the browser's
  history, as before.

**The catalog and the readers** add buttons, not listeners. A button can only
name a book the catalog has just shown or one that is on the Kindle, and a
reader Folio has announced. What the server sends is cut to a length, cleaned
and escaped before it is shown. Readers are a convenience between people who
share a Kindle, not a boundary: whoever holds it can switch reader and open
everything. A [child's](#children) profile narrows what Folio shows, and its code
guards the way out of it, inside Folio only. The code is kept as a hash in
`home/library.json`; four digits are quickly found from that by trying them all, by
anybody who reads the userstore over USB.

## Tests

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

CI runs both, and builds the ARM binary. They need no Kindle: passes run end to
end against a server on loopback, `lipc` is a stand-in, and the event stream of
a book being opened and closed is a real capture.

- `fixtures/catalog/` is the contract with the server: the JSON of every catalog
  answer. The server's specs hold the same files, and both sides pin their
  digest, so neither can change alone. Its README says how to change one.
- `src/*.snapshot.html` are whole pages. When a page changes on purpose, the
  failing test leaves the new one in the temporary directory; look at it, then
  copy it over.
- `CATALOG_PAGES_DIR=/tmp/pages cargo test --locked` writes the pages out, to be
  looked at in a browser window of 636 x 740, and the full-screen ones in one of
  636 x 848.

## Verified

Tests do not say what a Kindle does. This does.

**Paperwhite 12, firmware 5.18.5, in daily use** with `LIPC`, `HOME`,
`HOME_RETURN`, `CATALOG`, `POSITIONS`, `THUMBNAILS` and `REMOVALS` on,
`SDR_APPLY` off:

| Seen on the device | How |
| --- | --- |
| books delivered, reading state and clippings sent | the files and Folio's records |
| Folio Home, the Library, *Who's reading?*, switching reader, the catalog's front, a book's page, the notes with their readers' names | screenshots |
| the launcher, opening a book, and closing it bringing Folio Home back | by hand, and in the log |
| a restart of the Kindle: without the boot job, Folio Home and kb in full screen from their icons; with it, the daemon and the first sync by themselves | three restarts, screenshots and the log |
| two readers taking turns in one book, each on their own page | over ssh, checked in the files and in Folio |
| each reader's highlights and notes staying their own | by hand, checked in what Folio received |
| full screen: every main page, the handle and the tap that takes the status bar away, *Close* and the way back by the icon, a link on More and the browser's back arrow, a book closed straight onto Folio Home, the keyboard and a search, sleep and wake | mostly over ssh with simulated taps, comparing screenshots |
| full screen: a browser that was not running, 4 times from the Kindle's home screen and 10 times through the library icon, always ending on Home in full screen; in some of them another site or Amazon's bookmarks showed first, for two or three seconds | the same |
| full screen: the bars coming back when the Kindle's settings are opened, after a look-up from inside a book (within about 5 seconds), with `PAUSE`, after `kindled stop`, after `kill -9` (within 3 seconds) and by `kindled screen-guard < /dev/null`; a book closing onto the Kindle's library after a stop; `FULLSCREEN=0` | the same |
| a site in full screen, with a public test site: its icon (5 starts out of 5 with no browser running), the handle, the label, *‹ Folio*, *Close*, the bars after the Kindle's settings and with `PAUSE`, Folio Home after a book, sleep and wake, `kill -9`; `doctor --online` for a site that allows the frame and one that forbids it | the same |
| kb in full screen: its lists, a document read page by page and opened again at the same page, a comment written with the keyboard, the text size it keeps in a cookie | the same, and in kb |
| `RESUME=1`, with two readers and two books: a book opening at the very line that was first on the website's page, three times; a book never opened here; the question a few seconds after reading on the website; going back, with highlights and a note unharmed; two readers in turn; the question when the website is behind; a book removed and delivered again with the pages and highlights of both its readers; the website's place arriving with nobody touching the Kindle | on the screen, and in the files |
| `REMOVALS=1`: a book taken off by Folio, not within five minutes of being read | in the log and the files |
| a child's profile, also without books: Home, the Library, *Who's reading?*, More and the catalog; a grown-up's book neither found nor opened; the icon of a site opening the child's Home; the code, wrong and right, with three taps half a second apart; the pages from before once the child is no longer marked | the same |

| Not tried on it yet, or not recorded | Runbook |
| --- | --- |
| `SDR_APPLY=1` | stage 6 |
| `REMOVALS=1`: free space running low | stage 7 |
| removing a book from the catalog; the catalog offline | stage 11, C7 and C10 |
| a shared book with reader positions; sleep and wake inside a book; switching reader positions off | stage 13, S7 to S9 |
| a site in full screen: Wi-Fi off, a real finger | stage 15, L4 and L7 |
| `RESUME=1` without Wi-Fi | stage 16, R6 |
| `KEEP_PLACES=1`: whether the reader takes an `.azw3r` that kindled wrote, and shows the highlights and notes on their words | stage 19, V3 to V6 |
| the Kindle's address on More and in Folio: that its Wi-Fi interface is named `wlan…` | stage 20, W0 |
| `VOCABULARY=1`: that the file is where kindled looks and is at rest between two words, and what Folio makes of it | stage 20, W1 to W4 |
| a child's profile without a network, and a restart then | stage 17, K4 |
| `OFFLINE=1`: the bar and *Turn on Wi-Fi*; the sync within seconds of the network's return; the answer to the airplane mode question by kindled itself; hours without a network, asleep and awake | stage 18, N1 to N5 |
| `OFFLINE=1`: a book sent without a network, over a restart of the Kindle; the chosen reader after one | stage 18, N6 and N7 |
| `OFFLINE=1`: kb's copies, a page turned and a comment written without a network | stage 18, N8 and N9 |
| battery use over weeks | R11, C12, P9, S10 |

**What the design rests on**, measured by hand on the same device:

- On the Kindle with a prototype, dragging scrolls a long page in a frame, links and
  documents open inside it, the keyboard works in a search field, and the site keeps
  its place when the browser's bars come and go. A site that is down shows the
  browser's error under the header.
- The userstore ignores file modes, `/tmp` and `/var/run` are tmpfs. A
  modification time set alone becomes the present time; set together with the
  access time it stays, so kindled always sets both.
- The browser is Chromium 75 with a viewport of 636 x 740 CSS pixels and 16
  grays. It reaches a server on the device only as `http://kindle:<port>/`.
- The window manager reads the title of a window, `_NET_WM_NAME`, and lays the
  window out again as soon as any program changes it. The browser's own title,
  `L:A_N:application_PC:TS_ID:com.lab126.browser_WT:true`, keeps 216 pixels for
  the status bar and the address bar and leaves the window 1272 x 1480. With
  `PC:N` (and `O:U`) in it the window is 1272 x 1696, which is a viewport of
  636 x 848 CSS pixels. With `PC:TN` it stays that large and the Kindle's status
  bar, 50.5 CSS pixels tall, lies over the top of the page.
- That title lasts through page changes, the keyboard, a book opened and closed,
  a visit to the Kindle's home screen, sleep and wake. A new browser process
  starts with its own title and writes it once more when its first page arrives.
- The application manager reports which application comes to the front, and says
  nothing about sleep and wake.
- A browser started from the Kindle's home screen can have the Kindle's bookmarks
  laid over its first page.
- In full screen the browser shortens the page itself while the keyboard is
  open, to about 559 CSS pixels.
- `saveContextToView`, a property of the application manager set just before a
  book is opened, makes closing the book land on the browser directly, about two
  seconds sooner than through the Kindle's library. One return uses it up.
- `startView` shows the Kindle's home screen; the browser and its title stay as
  they are behind it.
- On the same Kindle with firmware 5.19: `wirelessEnable` is `0` in airplane mode and
  `1` otherwise, and `cmState` is `CONNECTED` only with a network. A page from
  `127.0.0.1` loads without one, but a browser started in airplane mode asks for a
  connection, and its links are dead until the question is answered. Two calls by hand
  do that: `pillowAlert` takes it away, and `wirelessOn cancel` lets the browser go on;
  the first alone leaves it stuck.
- A sidecar is `<name>.azw3f` (the page) and `<name>.azw3r` (highlights and
  notes). The reader honours one that was swapped while the book was closed. It
  writes the sidecar in the second the book is closed, and nothing in the
  seconds after.
- The page in `<name>.azw3f` is a place in the text of the file's KF8 part, in
  bytes, written as decimal digits. All eight such files that Folio had from this
  Kindle have the same shape. All six highlights that could be compared stand
  exactly, at 0 bytes, where their words are in that text.
- A page file kindled wrote is honoured: the book opens at that page.
- The Kindle's indexer makes an empty sidecar directory beside a new book within
  some 20 seconds.
- Nothing that was made outside `documents/` can be renamed into it, file or
  directory (*Cross-device link*, although it is one mount). What was made in there
  can be renamed into kindled's directory and back, without a copy.

**Paperwhite 11, firmware 5.19.2**: the sync, the boot job and hardening. Not
Folio Home and nothing built on it.

## Uninstall

```sh
/mnt/us/privatecloud/kindled stop
/mnt/us/privatecloud/kindled home remove-launcher   # deletes /mnt/us/documents/Folio.sh
/mnt/us/privatecloud/kindled home remove-launcher 1 # the same for the icon of HOME_LINK_1, if there is one
# only if the boot job was installed:
#   mntroot rw && rm /etc/upstart/kindled.conf; mntroot ro
rm -r /mnt/us/extensions/folio                      # the KUAL menu
rm -r /mnt/us/privatecloud                          # binary, config, state, log, Folio Home's cache,
                                                    # the bookmarks put aside for other readers, and
                                                    # what was kept for the time without a network
```

What stays is yours to keep or delete: the books in `DOCUMENT_DIR` with their
sidecars and backups, and the covers in `/mnt/us/system/thumbnails` if
`THUMBNAILS=1` was ever on. Their names are in `state.json`, so look before
deleting it. If hardening was ever on, revert that first.

To remove only Folio Home: `HOME=0`, restart the daemon, `kindled home
remove-launcher` (and once more with the number of every site that has an icon),
and delete `/mnt/us/privatecloud/home`.
