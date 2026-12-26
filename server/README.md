# Folio — private library server

Rails 8 backend + phone-first web UI for the Kindle private cloud.
SQLite only (no external services): Solid Queue runs conversion jobs
inside Puma, FTS5 powers full-text search, Calibre does the ebook work.

## Requirements

- Ruby 3.3+, Bundler
- Calibre CLI tools on PATH (`ebook-convert`, `ebook-meta`)
- libvips
- SQLite 3 (FTS5 is compiled into the stock library)

## Setup

```sh
bundle install
bin/rails db:prepare db:schema:load:queue
bin/rails db:seed          # prints the web login + first device token
bin/rails server           # Solid Queue runs inside Puma in development
```

Set `ADMIN_EMAIL` / `ADMIN_PASSWORD` before seeding to control the login,
and `ADMIN_NAME` for the name that reader is shown under (default: the
email's local part).
Books, covers and reading-state bundles live under `storage/` (override
with `LIBRARY_ROOT`).

## How it fits together

- **Ingest** (`Library::Ingest`): sha256 dedupe, metadata + cover via
  `ebook-meta`, file stored under `storage/library/<public_id>/`, search
  indexing queued, and an automatic AZW3 conversion queued when the book
  has no Kindle-readable format (EPUB alone is not one).
- **Folder scanning** (`Library::Scan`, Komga-style): point `SCAN_ROOTS`
  at existing ebook folders and scan from the Import page (plus a weekly
  recurring job). Files are *referenced in place* — never copied, moved
  or deleted — so a read-only mount works. Calibre-library layouts
  (`metadata.opf` + `cover.jpg`) supply metadata/covers without shelling
  out; loose files fall back to `ebook-meta`, grouping same-stem formats
  into one book. The `import_files` ledger makes rescans incremental
  (unchanged size+mtime → skipped), remembers deliberate deletes, flags
  vanished files as missing (with optional pruning), and records exact
  duplicates. Scanned books are search-indexed on metadata only; per-book
  "Index full text" opts into Calibre text extraction.
- **A file that changed on disk** keeps its book at the next scan, and the
  copies Folio converted from it are made again. `bin/rails
  library:refresh` does the same at once for the paths it gets on standard
  input. That is how the output of `tools/repair_accents.py` is taken in: it
  finds and repairs EPUBs whose text shows `piů` and `perchč` for `più` and
  `perchè` (run it with `--help`; it keeps the originals). Where Folio sees
  the library under another path, as in a container, translate it:

  ```sh
  tools/repair_accents.py --apply --backup /srv/originals /srv/library \
    | sed 's#^/srv/library#/library#' \
    | docker exec -i folio bin/rails library:refresh
  ```
- **Books from another program** (`Library::Import`): an admin makes a token
  on the Users page, under "Programs that send books", for the reader whose
  books the program sends. The program then sends an EPUB to
  `PUT /api/v1/library/<key>` with `Authorization: Bearer <token>`, where the
  key is a UUID it keeps for that book. The same key again replaces the
  book's EPUB, and the Kindle copy, the cover and the search index are made
  again. The book itself stays, with its reading places, notes and
  deliveries, and so does each title, author or other field that was changed
  in Folio since. `?category=fiction/sf` names the shelf of a book that has
  none, and `kindle=1` also sends the book to the reader's Kindle: the one
  they set as preferred on the Devices page, else the only one seen in the
  last 30 days, else the only one there is. The website uses the same one
  where nobody names a Kindle. Deleting the book in Folio and sending it
  again makes a new one.
- **A book that leaves the Kindle by itself** (`Deliveries::Expiry`): with
  `kindle=1`, a program can add `keep_days=14` (1 to 365). When that many
  days have passed since the book arrived on the Kindle or was last sent,
  Folio asks the Kindle to remove it, on the day after the one the book's
  page names; it stays in the library. A highlight or a note of any reader,
  made on a Kindle or on the website, keeps it there for good. So does
  sending it by hand, or "Keep it" on its page. A reader in the middle of it,
  who opened it in the last 14 days, only puts it off. Both still count after
  Folio has asked, until the Kindle deletes the book: it sends what was read
  and noted first, and Folio's answer stops it. The answer to the program
  repeats `keep_days` when it was taken. The Kindle needs `REMOVALS=1` and
  `SDR_PUSH=1`; without them the book stays, and Folio asks only after a sync
  without errors. The latest send says how long: one without `keep_days` is
  for good.
- **From a web page to a book** (`Library::WebBook`, "From the web" under
  Upload): give an address, and the article on that page becomes an EPUB with
  its pictures and goes to the Kindle chosen there, or only to the library.
  Folio fetches the page itself (`Library::Fetcher`: public addresses only, 5
  MB, one minute for the page and up to 40 pictures; it goes there directly,
  also when `http_proxy` is set, because a proxy would look the address up once
  more), so a page that needs a login or builds its text with JavaScript does
  not work; "Your pages" (`/web_articles`) says so, and lets you try again.
  `/web_articles/new?url=…` fills in the address: the page has a bookmark
  button that uses it, and Folio installed on an Android phone is in the share
  menu. The article is found by Readability, the reader view of Firefox, in a
  process of its own with limits on its memory and its time
  (`Library::ArticleProcess`): a page made to break the parser breaks only
  that. Not for a child's profile.
- **Notes for that program** (`Library::Notes`): with the same token,
  `GET /api/v1/library` lists the books that were sent this way, and
  `GET /api/v1/library/<key>/notes` gives the highlights and notes the
  token's reader made in one of them, on the Kindle or on the website: the
  passage, the words around it, what was typed, when, and how far into the
  book. The list has a `rev` for each book that changes when its notes may
  have, so a program can ask for the list often and for the notes seldom
  (120 requests a minute); an empty `rev` means that Folio cannot tell now.
  `withheld` has the ids of notes that are still there but not given at the
  moment: only an id in neither list is of a deleted one. A highlight that belongs to no reader is given
  only when nobody else reads the book. A token opens nothing else: no other
  book, no other reader's notes. Folio stores only its digest, and revoking
  it leaves the books alone.
- **Conversion** (`ConvertBookJob`): `ebook-convert` on a single-threaded
  `conversion` queue; results are ingested as additional formats of the
  same book. Scans don't auto-convert (that would queue days of CPU for a
  large library) — convert per book from its page.
- **Search** (`BookSearch`): FTS5 virtual table over title, author,
  series, description and extracted fulltext; bm25-ranked with
  highlighted snippets. The table is created idempotently (see
  `config/initializers/book_search.rb`) because schema.rb cannot
  represent virtual tables.
- **Catalog operations** (`CatalogOperationJob`, buttons on the Catalog
  page): batch-convert everything to a Kindle format, batch full-text
  indexing, and merge-all-duplicates (each group folds into its best
  edition — most formats, then cover, then oldest; a conflicting external
  reference is dropped, ledger-remembered, and its file never touched).
  Fan-out runs on the scan queue, per-book work serializes on the
  conversion queue, and queued work is cancellable.
- **Failed jobs** (`FailedJobs`, top of the Catalog page, admins only):
  the background jobs that stopped with an error, grouped by kind of job,
  with the last error and the books concerned; the navigation counts them.
  "Try again" queues a group once more at a lower priority, so that new
  work goes first and the queue's single thread takes the retried jobs one
  by one when it has nothing else; "Dismiss" forgets the group. A failed
  job stays until one of the two is chosen.
- **Enrichment** (`Library::Enrich`): fills only-blank descriptions,
  years and covers from Open Library (primary) and Google Books
  (fallback) behind a title/author plausibility check, throttled to
  ~1 lookup/s on its own queue; misses are remembered and never retried.
- **Semantic search** (`Library::Embeddings`): one vector per book
  (multilingual MiniLM ONNX via informers, model baked into the image;
  sqlite-vec store in `storage/embeddings.sqlite3`). Powers the
  "meaning" search toggle and the Similar-books shelf; vectors follow
  ingest/edit/enrich/destroy and a weekly batch re-embed.
- **Reading activity** (`/reading` + per-book section): populated from
  the `.sdr` bundles devices sync. `Library::SidecarProgress` inventories
  each bundle and best-effort parses its sidecars (last position,
  bookmarks); the bundle mtime is always a reliable last-read signal even
  when positions aren't parseable. The percent is measured in the text the
  Kindle opened (`Library::Mobi`: the KF8 half of the delivered file when there
  is one); an older number corrects itself when that book syncs again.
- **The website's place on the Kindle** (`Reader::WebPlace`): for a Kindle
  whose kindled reports `resume`, the page each reader left a book on is
  looked up by its words in the exact file that Kindle holds
  (`Reader::Anchor`, letters and digits only, because the EPUB and the Kindle
  file differ in everything else) and offered as a byte offset, in the
  manifest and by `GET /api/v1/books/:public_id/resume`.
  `LocateWebPositionJob` does it 20 seconds after a page turn; the endpoint
  does it at once for a page saved since. A page whose words are not found is
  offered by its percentage and marked as such. A PDF, a KFX, a MOBI without a
  KF8 half and the text version of a PDF have no such place.
  `bin/rails reading:measure_positions` checks the lookup against the
  highlights made on Kindles and the places saved on the website; it prints
  numbers only and changes nothing. On the library it was written for, 6
  highlights of 6 are found at 0 bytes from their Kindle position, and going
  by the percentage alone is off by 0.81% of the book at most.
- **Places in a book that was replaced**: a place counts in one version of the
  file, and moves to the next one by its words: the same sentence, else the
  nearest passage that did not change, else as far into the book as before.
  `Reader::KindleText` keeps the texts of the versions a Kindle may still have,
  for half a year, under `storage/kindle_texts/` (compressed; none for a book
  that was never replaced; deleted with the book). A Kindle that
  gets a new file asks `POST /api/v1/books/:public_id/places` where its page,
  highlights and notes are in it. On the website a page and the highlights are
  found again when the book is opened; a page whose words are gone opens about
  where it was, says so, and is not saved until the reader turns it.
- **Device API** (`/api/v1`, token per device): manifest with
  reading-state summaries, file download by format, `.sdr` bundle
  GET/PUT with latest-mtime-wins. Consumed by `../kindled`. Only
  available (non-missing) files are offered.
- **Words looked up on a Kindle** (`Library::Vocabulary`): the manifest's
  `vocabulary_url` takes the Kindle's `vocab.db` as it is
  (`PUT /api/v1/vocabulary`, at most 10 MB) and answers
  `{"new": 3, "waiting": 4}`: the lookups that were not known, and all that have
  no reader yet, the new ones among them. `SettleKindleLookupsJob` puts them into
  the notebooks, after an upload and after every pass of the Kindle; one that
  still waits 60 days after it came is given up. The file is opened read-only,
  believed in nothing (`Library::VocabularyFile`; 422 for any other file), and
  deleted afterwards. Of a longer list the newest 20,000 lookups are read. Each lookup is one row of `kindle_lookups` for good,
  so a word its reader removed does not come back; an id is a place in a book, and
  the same one with a later time is a new lookup. Words are looked up in the
  local dictionary (`script/build_dictionary.rb`); one it does not know is kept
  without a gloss, and a language other than English and Italian is left out.
- **Notes export** (`Annotations::Export`, `/notes/export.md` or `.csv`):
  the Notes page's scope (`kind`, `reader`, `q`), or one book's with
  `book_id`, as a file for anyone signed in, like the pages that show them.
  The response body reads the rows in batches, so a reader's thousands of
  notes take no more memory than a few.
- **Reader profiles**: every user is a reader with a display name
  (`users.name`; the email is only for signing in). Once signed in,
  anyone switches to any other reader from the header menu, with no
  password in between. A book on a Kindle belongs to the reader who sent
  it (`deliveries.user_id`; nobody for a book sent before profiles) and
  can be given to another reader or to everyone from the book page, the
  queue and the device page; every grown-up still sees and opens every book.
  What a Kindle records of a book counts as its owner's reading. With a
  device's "Reader profiles" switch on, the manifest tells the Kindle who
  the readers are (`ReaderProfiles`: name, reading numbers, a highlight
  of the day), and the Kindle's catalog answers for whoever is reading
  there (`u=<reader id>`): their own front section, picks like what they
  read (`KindleCatalog::Picks`, computed by `RefreshReaderPicksJob` and
  only ever read from the cache by a request), and "Make it mine".
- **Children** (`users.child`, set by an admin on the Users page): on the
  Kindle a child finds only the books of `ChildCatalog`: the categories
  chosen for them (`users.child_categories`, at first `fiction/kids_ya`), the
  books a parent added (`child_books`) and their own, without the ones a
  parent hid, which always wins. `KindleCatalog::Audience` is the only place
  the catalog reads books from, so for a child a hidden book is the 404 of a
  book that does not exist, in every list, search, count, cover and button.
  Anyone signed in shows or hides a book on its page, adds every present book
  of an author or a series from the library filtered by it, and looks through
  the result at `/?child=<user id>`. A child cannot sign in, on the website
  or through OPDS, and marking one signs out everyone but the admin who did
  it. A grown-up may switch to the child's profile on the website and still
  sees the whole library there. `devices.leave_code`, four digits or none, is
  what that Kindle asks for before it leaves a child's profile; it is asked
  for by kindled (0.10.0 or later), and does not lock the books already on
  the Kindle.
- **Web UI**: Hotwire, plain CSS, installable PWA. Paginated library grid
  with sort (recent/title/author) and filters (format, author, series,
  "On my Kindle"),
  series index, duplicate-editions page with merge, import status page,
  full-text search, uploads, per-book conversions with live status,
  device-token management.

## Deployment

`Dockerfile` builds a production image with Calibre included; Solid Queue
runs inside Puma (`SOLID_QUEUE_IN_PUMA=1`). A typical compose service
bind-mounts `storage/` for SQLite databases, covers, and uploads, and
optionally mounts an existing ebook folder read-only and points
`SCAN_ROOTS` at it. Set `SECRET_KEY_BASE`, `ADMIN_EMAIL`,
`ADMIN_PASSWORD`, and `APP_HOST` (`ADMIN_NAME` is optional); optional SMTP_* enables password-reset
mail. `docker build --build-arg BUNDLE_WITHOUT="" -t folio:dev .` builds
the dev/test-gem variant used to run the spec suite:
`docker run --rm -v $PWD:/rails -e RAILS_ENV=test folio:dev bundle exec rspec`.

## Tests

```sh
bundle exec rspec
```
