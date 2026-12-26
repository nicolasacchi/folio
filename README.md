# Folio

Folio is a private, self-hosted ebook library for a household. A server
holds the books and serves a website; `kindled`, a small daemon on a
jailbroken Kindle, brings the books chosen on the website onto the device
and carries reading positions, highlights and notes back. Several people
share one Folio and one Kindle as *readers*, each with their own books,
bookmark, highlights, notes and reading history, with no passwords
between them.

Folio does not imitate Amazon's backend. To the Kindle, every book it
delivers is a local file in `/mnt/us/documents/PrivateCloud` that the stock
scanner indexes and the stock reader opens; reading state travels through
the Folio server, not WhisperSync.

## What it does

### The library and the website

The website is phone-first and installable as a PWA; pages that show
deliveries and reading progress update live.

- **Getting books in.** Upload files from the browser, or point
  `SCAN_ROOTS` at existing ebook folders and scan them: scanned files are
  referenced in place and never copied, moved or deleted, so a read-only
  mount works, and a Calibre library layout supplies metadata and covers.
  Files are deduplicated by SHA-256. Calibre does every conversion; an
  uploaded book with no Kindle-readable format gets an AZW3 conversion
  queued, a scanned one is converted per book or in a batch from the
  Catalog page. Blank descriptions, years and covers can be filled from
  Open Library and Google Books on request.
- **From the web.** Give the address of an article and it becomes a book,
  with its pictures and without the menus and the advertising, and goes to
  the Kindle you choose. A bookmark or a phone's share menu can fill in the
  address. Pages that need a login or JavaScript to show their text do not
  work.
- **Browse.** A paginated grid sorted by date, title or author and
  filtered by format, author, series, category, year and language;
  category shelves taken from the folder taxonomy; a Series index; a
  Duplicates page that merges editions of the same book.
- **Search.** SQLite FTS5 over title, author, series and description,
  plus the full text of the books for which it is switched on, ranked and
  shown with highlighted snippets. A "meaning" mode and a Similar books
  shelf use embeddings computed on the server itself and stored in SQLite.
- **Smart shelves.** Saved, named sets of conditions (author, series,
  category, format, language, published year, date of arrival, reading
  status, has highlights, full text indexed) that match all or any, and
  always show the books that match at the moment. They are the
  household's, not one reader's.
- **In-browser reader.** Opens EPUB, AZW3/MOBI, FB2, CBZ, TXT and PDF
  (foliate-js and pdf.js), and converts to EPUB on demand when a book has
  none of them. Paginated or scrolled, with themes and fonts, a table of
  contents, search inside the book, highlights in four colours, notes, a
  dictionary card (English and Italian, from a local dictionary built by
  `server/script/build_dictionary.rb`), a Wikipedia card, and a vocab
  notebook with export. Each reader has their own position and their own
  settings.
- **The vocab notebook** also takes in the words looked up in the stock
  reader's dictionary on the Kindle, with the sentence and the book, when
  kindled's `VOCABULARY` switch is on. See
  [Words looked up on the Kindle](#words-looked-up-on-the-kindle).
- **Scanned PDFs.** A scan can get an OCR text layer (`ocrmypdf`) and a
  text-only companion that reflows on a small screen; the source file is
  never modified.
- **Reading history and statistics.** The Reading page shows the signed-in
  reader's web reading, what is being read on the Kindles, and statistics
  derived from position samples: a calendar of reading days, the current
  streak, sessions, finished books and a split by device. They are
  estimates built from "the position changed" events, not a stopwatch.
- **Notes.** One page with the highlights and notes of the whole library,
  filtered by kind and by reader and searchable; each book page lists its
  own. Both save what they list as Markdown or CSV. See
  [Highlights and notes](#highlights-and-notes).
- **Books held elsewhere.** A book owned in a store's own reader can be
  listed without a file, by hand or from a CSV. A DRM-protected file is
  detected and labelled; Folio never converts, opens, delivers or decrypts
  it.
- **Other reading apps.** A read-only OPDS 1.2 catalog at `/opds` (HTTP
  Basic with a Folio login) and a KOReader progress-sync endpoint at
  `/kosync/`.

### Delivery to Kindles

- **The queue.** "Send to Kindle" on a book page queues that book for one
  device. A Kindle is told only about the books queued for it, never about
  the whole library. The Queue page shows, per device, what is waiting,
  what is being removed and what has landed.
- **A copy the Kindle shows properly.** Before delivery Folio prepares a
  copy of the file so that the Kindle's Library shows its cover; the three
  conditions it meets are in
  [docs/kindle-519-cover-tile-findings.html](docs/kindle-519-cover-tile-findings.html).
  A scanned PDF can be sent as it is, with its OCR layer, or as its text
  version, chosen per device.
- **Per-device state.** Each device page shows when the Kindle was last
  seen and last synced, battery, firmware, its address at home, the daemon's
  version and switches, what is on the device, what is queued, a history of sync
  passes with their errors and skipped items, and the books on the Kindle
  that Folio does not know. A device can be paused from there, and its
  token replaced.
- **Storage.** The daemon reports free and total space. Each device has a
  "keep free" threshold; when the queue would cross it, Folio suggests
  removals in this order: finished books, books never opened, books left
  untouched for a long time. The suggestions are applied in one tap, or
  automatically when the device's auto-remove switch is on.
- **Removal.** A removal asked for on the website rides the Kindle's next
  sync. The daemon, when its `REMOVALS` switch is on, uploads the book's
  last reading state, deletes the file and its sidecar, and confirms; the
  delivery stays in Folio as history. For a Kindle whose daemon reports
  the switch off, Folio offers no removal and says why.
- **Which Kindle.** Each reader can set a preferred Kindle on the Devices
  page. For one who has not, Folio uses the only Kindle seen in the last 30
  days, or the only one there is.
- **Books for some days.** A program that sends books can say how many days
  one stays on the Kindle. After that it leaves by itself, unless somebody
  made a highlight or a note in it, and stays in the library
  ([server/README.md](server/README.md)).

### On the Kindle

`kindled` is one static ARMv7 binary of less than 2 MB with no runtime. It runs
one reconciliation pass per poll: fetch the manifest, upload reading state
and `My Clippings.txt`, download what is queued (in resumable chunks,
SHA-256-verified, renamed into place), perform removals, report status.

- **Folio Home** (`HOME=1`) is a home screen for the books Folio put on
  the Kindle: a page in the stock Kindle browser, served by kindled on
  `127.0.0.1`. Home shows the book last read as a large "Continue reading"
  button and the next books below it; Library is a grid of every cover;
  More holds the owner's links and the state of the device. A tap opens
  the book in the stock reader. The page has no script and works offline.
- **Full screen** (`FULLSCREEN=1`) gives those pages the whole screen: the
  browser's bars are gone, a small handle at the top brings up the Kindle's
  own status bar, and *Close* leaves for the Kindle's home screen. The bars
  are back when Folio is left, when the browser shows another site, and when
  kindled has stopped. A site of your own, a knowledge base for example, can
  be shown the same way (`FULLSCREEN_LINKS`), under a header of kindled's and
  with an icon of its own in the Kindle's library.
- **The catalog on the Kindle** (`CATALOG=1`, and the device's *Catalog on
  the Kindle* switch in Folio) lets the same page browse and search the
  whole Folio library, send a book to this Kindle, remove one from it
  (with `REMOVALS=1`), and, when the device's notes switch is on, read
  highlights and notes.
- **Sync now** is a cell of Folio Home's bar and an entry of the KUAL
  menu; either one starts a pass at once instead of at the next poll.
- **Auto-return** (`HOME_RETURN`) puts the browser back on Folio Home
  when a book opened from it is closed.
- **A launcher and a menu.** `kindled home install-launcher` writes
  `/mnt/us/documents/Folio.sh`, which the Kindle's Library lists like a
  book and which opens Folio Home, starting the daemon first when none is
  running; the KUAL extension in `kindled/kual/` has entries for sync,
  start and stop, status and Folio Home.

What each of these does in detail, and its limits, is in
[kindled/README.md](kindled/README.md).

### Readers

Every user of Folio is a reader with a name. The sign-in page keeps
strangers out; past it, anyone becomes any other reader from the menu in
the website's header, in one tap and without a password.

- **A book on a Kindle belongs to the reader who sent it**, from the
  website or from the Kindle's catalog. It can be given to another reader
  or to everyone; a book nobody owns is *shared*. Owning decides whose
  shelf the book sits on and whose reading it is, never who may open it:
  every grown-up sees and opens every book.
- **Shelves per reader.** On the website, "On my Kindle" and "Keep
  reading" are the signed-in reader's, and so are the Reading page's
  history and statistics. On the Kindle, Folio Home is the home of whoever
  is reading: their books and the shared ones, and a Library with a tab
  per reader.
- **The People screen** on the Kindle ("Who's reading?") has a card per
  reader with the book they are in and their numbers (streak, time this
  week, books finished this year); a tap on a card switches reader. Under
  the cards stands the active reader's highlight of the day, when the
  device's catalog and notes switches are on. The Kindle's catalog answers
  for the active reader, with a section of picks for them and "Make it
  mine" on a book.
- **Who the readers are** is decided in Folio: admins name and invite
  readers on the Users page, and each device has a *Reader profiles*
  switch and a main user, the reader the Kindle starts with. The Kindle
  shows readers once Folio announces two or more (`kindled` 0.6.0 or
  later).
- **A child** is a reader an admin marks as one on the Users page. On the
  Kindle, Folio Home and the catalog show them only the books of the
  categories the admin chose (at first *Ragazzi e YA*), the books a parent
  added and the ones sent to them; a book a parent hid stays hidden. Book
  pages have *Show to* and *Hide from* for each child, the library filtered
  by one author or series adds all of it at once, and the Users page links to
  the catalog as the child finds it. A child cannot sign in, on the website or
  through OPDS, because every session can become any reader. An optional
  four-digit code per Kindle guards the way from the child's profile to a
  grown-up's. It protects the rest of the catalog, not the books already on
  the Kindle, which the Kindle's own library opens for anybody
  ([kindled/README.md, "Children"](kindled/README.md#children); `kindled`
  0.10.0 or later).

### Reader positions

With `POSITIONS=1` (`kindled` 0.7.0 or later, with `HOME=1`, `LIPC=1` and
two or more readers) each reader has their own bookmark, highlights and
notes in the same book on the same Kindle, uploaded under their name, and
their reading counts for them. Every percent, "last read" and
Reading/Finished mark on Folio Home, in each Library tab, on a People card
and on the catalog's book page is the active reader's own.

The Kindle keeps one sidecar beside a book, so kindled keeps every other
reader's sidecar aside in its own directory. A *swap* happens in exactly
one place: when a reader opens, from Folio Home, a book whose sidecar is
another reader's, kindled renames that sidecar aside and the opening
reader's back beside the book, and only then starts the stock reader; a
book opened from the Kindle's own library is read on whatever sidecar is
there.

How a swap is refused, recovered and synced, the limit that asks for
`SDR_APPLY=0` while `POSITIONS=1`, and what was measured on a device and
what was not, are in
[kindled/README.md, "Reader positions"](kindled/README.md#reader-positions)
and in stage 13 of the
[runbook](docs/kindled-operations-runbook.html).

### Words looked up on the Kindle

The Kindle keeps every word looked up in its dictionary in a list, with the
sentence and the book. With `VOCABULARY=1` kindled uploads that list when it
has grown, and Folio puts each English or Italian word once into the vocab
notebook of the reader who looked it up, under its dictionary form and with
the meaning when Folio's dictionary knows the word.

The list names no reader. Folio takes the one whose bookmark in that book moved
next on that Kindle, within a day. When that was more than an hour later and
somebody else had the book on the same day too, nobody can say who it was. When
a whole day has passed without a bookmark, Folio takes the only reader who has
one in that book there; not for words from before the first bookmark it knows,
when somebody else may have had the book. A word without a reader waits, and so
does one from a book Folio did not send to that Kindle. Folio looks again after
every sync, for 60 days, and then leaves it out.

A word taken out of the notebook stays out until it is looked up again. The
uploaded list itself is not kept, and a sentence only as long as its word waits,
or in the notebook.

### Highlights and notes

Highlights and notes reach Folio from the Kindle (kindled uploads
`My Clippings.txt` and each reader's sidecar) and from the in-browser
reader. The Notes page, every book page and the in-browser reader's list
show them, each with the name of the reader who made it. For a highlight
made on a Kindle that is the reader whose sidecar holds it: with reader
positions each reader's own, otherwise the reader the book belongs to. A
highlight that no reader's sidecar holds is shown without a name. The
in-browser reader draws the Kindle's highlights of a book next to its own.
With a device's *Show notes and highlights on the Kindle* switch on, the
Kindle's catalog shows them too, read-only, with the same names. When there
is more than one reader's to tell apart, its Notes page has a tab for
everybody's and one for each reader who made any. It opens on those of
whoever is reading; a book's notes open on everybody's.

*Export Markdown* and *Export CSV* on the Notes page save everything it lists
with the filters it has, so a reader's notes are that reader's chip and then
the export; a book page exports the notes of the book. A file goes book by
book: title and author, then each highlight in reading order with its note,
its location, the date and the reader. A highlight made in the in-browser
reader has no Kindle location and says which section of the book it is in.
In the CSV a cell that a spreadsheet would run as a formula starts with an
apostrophe.

### Reading progress between devices and the web reader

- **Kindle to server.** After reading, kindled packs the book's `.sdr`
  sidecar and uploads it (`SDR_PUSH`, on by default). The server keeps one
  bundle per book, device and reader and reads a position and an
  approximate percent out of it.
- **Server to Kindle.** The manifest offers a Kindle the latest bundle of
  the same reader across all devices. kindled writes it over the local
  sidecar only with `SDR_APPLY=1` (off by default), only while the clocks
  agree and the book is not open, and after backing up what was there. Two
  Kindles with it on converge on the latest position.
- **Web reader and Kindle.** The web reader keeps its own position per
  reader and book. When a book is opened there and that reader's Kindle is
  further ahead, it offers to go there, and it keeps checking while the
  book is open. In the other direction, with a device's *Web reader
  position sync* switch on, the web position is written into a copy of
  that reader's latest Kindle bundle, which the Kindle then applies like
  any other (so it needs `SDR_APPLY=1` there); a move backwards asks
  first. Design and open points:
  [docs/web-reader-plan.md](docs/web-reader-plan.md).
- **From the website to the Kindle at the next tap.** With `RESUME=1`
  (off by default, needs reader positions; `kindled` 0.10.1 or later) a book
  opened from Folio Home opens at the page its reader left on the website,
  when that is the later one and further on, as the button says; when it is
  behind or uncertain, a page asks. Folio works the place out in the exact
  file on that Kindle, and kindled writes only the page, never the highlights
  and notes. For a day Home offers the way back. A book that is delivered
  again gets its page, highlights and notes back. PDFs have no such place.
  Neither `SDR_APPLY` nor *Web reader position sync* is needed for it. See
  [kindled/README.md, "The page from the website"](kindled/README.md#the-page-from-the-website).
- **One number per reader.** Folio Home and "Keep reading" show the later
  of a reader's Kindle state and their web position.
- **KOReader.** The `/kosync/` endpoint stores what KOReader sends, per
  KOReader account and document; it is not tied to the positions above.

## How the pieces fit

```mermaid
flowchart LR
  subgraph server["Folio server (Rails 8, SQLite)"]
    web["Website and in-browser reader"]
    api["Device API, /api/v1"]
    feeds["OPDS catalog and KOReader sync"]
    store[("storage/: databases, books, covers, reading-state bundles")]
    web --- store
    api --- store
    feeds --- store
  end
  subgraph kindle["Jailbroken Kindle"]
    daemon["kindled"]
    home["Folio Home, 127.0.0.1, in the stock browser"]
    books[("documents/PrivateCloud: books and .sdr sidecars")]
    stock["Stock reader and Library"]
    daemon --> books
    daemon --- home
    home -->|opens a book| stock
    stock --- books
  end
  people["Phones and computers"] -->|web session| web
  daemon -->|device token| api
  apps["KOReader, OPDS readers"] -->|own credentials| feeds
```

- **The server** (`server/`) is one Rails 8 application on SQLite with no
  external services: Solid Queue runs the background jobs inside Puma,
  FTS5 does search, and every heavy ebook operation shells out to Calibre.
- **The daemon** (`kindled/`) is Rust because the Kindle has no runtime to
  spare. It only ever calls the server; the server never calls the Kindle.
- **The device API** (`/api/v1`, one token per device, sent as
  `X-Api-Token`) is everything the daemon uses: the manifest of queued
  books and removals, file downloads, covers, reading-state bundles up and
  down, the status report, the removal acknowledgement, the clippings
  upload, the upload of the looked-up words, a small queue-version probe, and the catalog screens and buttons
  for the Kindle's catalog. Its shape is described in
  [docs/folio-architecture.html](docs/folio-architecture.html).

Where state lives:

| Place | What |
| --- | --- |
| Server, `server/storage/` | The SQLite databases (library, queue, search index; cache and cable in production). |
| Server, `LIBRARY_ROOT` (default `server/storage/`) | Uploaded and converted books, covers, prepared delivery copies, OCR and text companions, the embeddings, and one reading-state bundle per book, device and reader. Scanned books stay where `SCAN_ROOTS` found them. |
| Kindle, `/mnt/us/privatecloud/` | The binary, the config (holds the device token, mode 0600), `state.json`, the accepted firmware string, `last-sync.txt`, the log, Folio Home's cache (`home/`) and the sidecars put aside for reader positions (`positions/`). |
| Kindle, `/mnt/us/documents/PrivateCloud/` | The delivered books and, beside each, the sidecar the stock reader writes. |
| Kindle, tmpfs | Lock files and Folio Home's address for the running daemon. The catalog's screens are kept in memory only. |

## Repository layout

| Path | What |
| --- | --- |
| [`server/`](server/README.md) | Folio: the server, the website and the device API. |
| [`kindled/`](kindled/README.md) | The Kindle daemon, its KUAL extension and its optional upstart job. |
| `docs/` | Architecture, the operations runbook, device findings, design notes. See [Documents](#documents). |
| [`observer/`](observer/README.md) | Read-only SSH capture scripts for mapping a jailbroken Kindle, and the findings from them. |
| [`privatecloud/`](privatecloud/README.md) | The first prototypes (a Python manifest server and a shell agent), kept for reference. Not a supported way to run Folio; do not install them on a device next to kindled. |
| `tools/` | A script for an ebook folder tree, run beside Folio: repairing Italian EPUBs with wrong accented letters (`repair_accents.py`). |

## Requirements

For the server:

- Ruby 3.3.14 and Bundler
- Calibre's command-line tools on `PATH` (`ebook-convert`, `ebook-meta`)
- libvips
- SQLite 3 with FTS5
- `ocrmypdf` with Tesseract language data, only for OCR of scanned PDFs

`server/Dockerfile` builds an image that contains all of them.

For the daemon:

- Docker, or rustup with an ARM musl C toolchain, to build it
- A jailbroken Kindle with SSH access and, for the menu, KUAL

## Quick start

### Server

```sh
cd server
bundle install
bin/rails db:prepare db:schema:load:queue db:seed   # prints the web login and the first device token
bin/rails server                                    # http://localhost:3000
```

Set `ADMIN_EMAIL`, `ADMIN_PASSWORD` and `ADMIN_NAME` before seeding to
choose the first login; otherwise a password is generated and printed
once. `bin/rails server` listens on localhost; pass `-b 0.0.0.0` only on a
trusted LAN so that phones and the Kindle on that network can reach it.
Further device tokens come from the Devices page, where each is shown
once.

Scanning existing folders, the production image and its environment
variables are in [server/README.md](server/README.md).

### Daemon

A first install on a Kindle is not a copy-and-run. It goes through
[docs/kindled-operations-runbook.html](docs/kindled-operations-runbook.html):
a read-only pre-flight, then a staged install that turns on one thing at a
time, each stage with its check and its way back. What can be done before
that touches nothing on the device:

```sh
cd kindled
./build-kindle.sh        # cross-compiles; prints the binary's version and SHA-256
scp target/armv7-unknown-linux-musleabihf/release/kindled root@KINDLE:/mnt/us/privatecloud/kindled.new
ssh root@KINDLE /mnt/us/privatecloud/kindled.new help   # proves the binary runs; touches nothing
```

The staged install then goes through the daemon's commands in this order,
the read-only ones before the first real pass:

```sh
kindled init http://SERVER_IP:3000 <device-token>   # writes the config, checks the server
kindled doctor                                      # read-only pre-flight; --online also fetches the manifest
kindled sync --dry-run                              # prints what a pass would do
kindled sync                                        # one pass
kindled daemon                                      # a pass every POLL_INTERVAL seconds
```

Every later update follows the runbook's "Deploy / upgrade with rollback":
the binary is copied as `kindled.new` and swapped, never written over the
running one.

### What has run on a real Kindle

The daemon is tested on a development host against a loopback server
(`cargo test --locked`). Evidence from real devices is partial and is
recorded feature by feature, not summarised here: the
["Verified" section of kindled/README.md](kindled/README.md#verified) and
the runbook say what was observed on a Paperwhite 11 (firmware 5.19.2) and
on a Paperwhite 12 (firmware 5.18.5), what was only measured by hand, and
what has not run at all. Any other model or firmware is unverified; start
from the runbook's pre-flight.

## The daemon's switches

kindled reads `/mnt/us/privatecloud/config`, a plain `KEY=VALUE` file. A
key that is absent gets the safe value, and a switch can only reduce what
a pass does. The reference, with every key and default, is
[kindled/README.md, "Config"](kindled/README.md#config).

| Family | Keys | What it is for |
| --- | --- | --- |
| Connection and places | `SERVER_URL`, `API_TOKEN`, `DOCUMENT_DIR`, `THUMBNAIL_DIR`, `CLIPPINGS_PATH`, `VOCABULARY_PATH` | Which server, which token, where books land. |
| Cadence | `POLL_INTERVAL`, `FAST_POLL`, `PROBE_MAX`, `FULL_PASS_INTERVAL` | How often a pass runs, and how quickly an awake Kindle notices a change. |
| Bringing in and sending out (on by default) | `AUTO_DOWNLOAD`, `SDR_PUSH`, `CLIPPINGS` | Download queued books; upload reading state and clippings. None of them deletes anything. |
| Sending the words looked up (off by default) | `VOCABULARY` | Send the Kindle's list of looked-up words, for the word notebooks of its readers. |
| Changing the device (off by default) | `SDR_APPLY`, `REMOVALS`, `THUMBNAILS`, `LIPC` | Write server reading state into a sidecar; delete books the server asks to remove; install covers into the firmware's cache; call the firmware's `lipc` at all. |
| Margins | `MIN_FREE_MB`, `BOOK_IN_USE_SECS` | Free space that must remain; how long a book counts as open. |
| Folio Home (off by default) | `HOME`, `HOME_PORT`, `HOME_RETURN`, `HOME_LINK_1` to `HOME_LINK_6`, `CATALOG`, `POSITIONS`, `RESUME`, `FULLSCREEN`, `FULLSCREEN_LINKS` | The home page, auto-return, the owner's links, the catalog, reader positions, the page from the website, full screen, sites in full screen. Opening a book, reader positions and full screen need `LIPC=1` as well. |
| System changes (off, and absent from the default build) | `HARDENING` | Changes outside the userstore; needs a binary built with `--features hardening`. |

Some things are switched in Folio, per device, on the device's page: pause,
the "keep free" threshold and auto-remove, the main user, *Reader
profiles*, *Catalog on the Kindle*, *Show notes and highlights on the
Kindle*, *Web reader position sync* and the code to leave a child's profile.

Three ways stop the daemon from acting without removing anything: an empty
file `/mnt/us/privatecloud/PAUSE`, the device's pause switch in Folio, and
`kindled stop`. A firmware string that differs from the accepted one also
freezes every pass until `kindled accept-firmware`.

## Tests

```sh
cd server && bundle exec rspec
cd kindled && cargo test --locked && cargo clippy --locked --all-targets -- -D warnings
```

`server/e2e/` holds Playwright tests of the in-browser reader. CI runs all
three.

## Security

Folio is made for a trusted private network, not for the public internet.

- **Between household members there are no passwords.** The sign-in page
  is the boundary; behind it, anyone switches to any reader, and on the
  Kindle anyone holding it can switch reader, open any book and make any
  book theirs. Reader profiles are a convenience among people who share a
  library, not a separation between them. A child's profile narrows what the
  Kindle's Folio pages show; its code does not lock the books on the device.
  Removing a user, changing a password or marking a child ends the other
  sessions, and every session ends after 30 days.
- **The device token.** The device API authenticates each Kindle with its
  own token. Folio stores only a digest and shows the token once, at
  creation or replacement; on the Kindle it sits in a config file with
  mode 0600. A device may fetch only the books queued for it.
- **Transport.** kindled speaks HTTPS with its own bundled root
  certificates, and that is the preferred transport; plain HTTP sends the
  token unencrypted on every request. Either way, keep server and Kindle
  on a trusted LAN or a tunnel such as WireGuard or Tailscale. Serve the
  website over HTTPS: `force_ssl` is on in production, behind a
  TLS-terminating reverse proxy.
- **Folio Home listens on loopback only.** kindled, which runs as root,
  binds `127.0.0.1`, puts every address under a random 64-hex path token
  that changes at each daemon start, accepts only the `Host` it expects,
  checks the origin of every button, and serves no script. The full list
  of defences and accepted exposures is in
  [kindled/README.md, "Security"](kindled/README.md#security).
- **The catalog on the Kindle** shows every title and description of the
  library to whoever holds the unlocked Kindle and lets them send books to
  it and ask for removals from it, within fixed limits. It is off unless
  switched on both in Folio and in the daemon's config.
- **The daemon is conservative by default.** Everything that deletes
  books, writes into the device's reading state or cover cache, or calls
  `lipc` is a separate switch that is off unless set. kindled refuses to
  act when the userstore is not mounted, when paused, and after a firmware
  change. With every switch at its default, outside `/mnt/us` it touches
  lock files on tmpfs and reads a few system files; the exact inventory is
  in
  [kindled/README.md, "Touched outside the userstore"](kindled/README.md#touched-outside-the-userstore).
  Run it only against a server you control.
- **Calls to other hosts.** Metadata enrichment queries Open Library and Google
  Books, and runs only when started from the Catalog page. "From the web"
  fetches the page a reader names and its pictures. Folio refuses private
  addresses, also behind a redirect, and the public ones of the network it sees
  itself in. In a container that is the container's network: devices at home
  that can be reached under a public address of their own, as is usual with
  IPv6, are then not told apart from the internet. Enrichment and this go out
  directly, also when `http_proxy` is set. The in-browser reader's Wikipedia
  card is fetched by the browser from Wikipedia.
- **Local captures stay local.** Capture output, temporary directories,
  database files and key material taken from a Kindle are ignored by git:
  they may contain account or device information or proprietary Amazon
  material, and must be redacted by hand before they are shared.

To report a vulnerability, use GitHub Private Vulnerability Reporting, as
described in [SECURITY.md](SECURITY.md); please do not open a public
issue.

## Documents

| Document | Open it for |
| --- | --- |
| [server/README.md](server/README.md) | The server's setup, how ingest, scanning, conversion and search work, deployment. |
| [kindled/README.md](kindled/README.md) | The daemon's reference: what a pass does, Folio Home, full screen, the catalog, reader profiles, reader positions, commands, config, security, what is verified. |
| [docs/kindled-operations-runbook.html](docs/kindled-operations-runbook.html) | Installing and operating the daemon: pre-flight, staged install, deploy and rollback, kill switches, boot persistence, troubleshooting. |
| [docs/folio-architecture.html](docs/folio-architecture.html) | The architecture in one place: data model, device API and manifest, the daemon's pass, delivery preparation, storage management. |
| [docs/kindle-519-cover-tile-findings.html](docs/kindle-519-cover-tile-findings.html) | The three conditions a sideloaded book must meet for the Kindle to show its cover. |
| [docs/kindle-519-kpp-reader-routing.html](docs/kindle-519-kpp-reader-routing.html) | How the firmware chooses its modern reader, which the `HARDENING` settings act on. |
| [docs/web-reader-plan.md](docs/web-reader-plan.md) | The in-browser reader's design and the position sync with the Kindle. |
| [docs/folio-library-categories-design.html](docs/folio-library-categories-design.html), [docs/library-taxonomy.yml](docs/library-taxonomy.yml) | Categories from folders, and the taxonomy the shelves follow. |
| [docs/folio-drm-purchased-books-2026-12.html](docs/folio-drm-purchased-books-2026-12.html) | What Folio does and does not do with purchased, DRM-protected books (in Italian). |
| [docs/folio-ocr-engine-eval-2026-08.html](docs/folio-ocr-engine-eval-2026-08.html) | An evaluation of OCR engines for scans whose text layer is unusable. |
| [docs/kindle-private-cloud-report.html](docs/kindle-private-cloud-report.html), [observer/README.md](observer/README.md) | The capture research on the Kindle's own sync that the design rests on. |

## License

AGPLv3 — see `LICENSE`. The server component is network software, so the
Affero clause applies: if you run a modified Folio instance for others,
you must offer them its source.

### Third-party

The in-browser reader vendors foliate-js (MIT), pdf.js (Apache-2.0),
and reader fonts (SIL OFL). Copies of those licenses live under
`server/public/reader/`; this file does not restate them.
