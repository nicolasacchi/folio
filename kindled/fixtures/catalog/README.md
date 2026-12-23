# Folio catalog API: shared fixtures (contract v1, with reader profiles)

These files are the contract between the two pull requests of `../DESIGN.md` (section 12):
**server** (Rails, produces these answers) and **kindled** (Rust, parses and draws them).

- Each `*.json` file is one HTTP response **body**, exactly as the server sends it. Status and
  headers are in the tables below.
- Each PR copies this directory, byte for byte, into its own tree and never edits its copy:
  `server/spec/fixtures/files/catalog_api/` and `kindled/fixtures/catalog/`.
- `SHA256SUMS` lists every `*.json` file. The SHA-256 of `SHA256SUMS` itself is the contract's
  identity; both test suites pin it (DESIGN.md 12.3). This README is not in `SHA256SUMS`.
  For this version: `c4315db629a0750452564c6eb60648f72c0ab845a04d1ef3734ebfceab79ad4e`.
- A change is made in the canonical directory first; then `SHA256SUMS` is regenerated
  (`sha256sum *.json > SHA256SUMS`, C locale order) and both PRs take the new copy and constant.
- Every book, author, series and quotation here is invented.

## Rules that hold for every file

1. Every key shown is always present. A missing value is `null`; an empty list is `[]`.
   The server test for a fixture is "same key set, recursively, and same status".
2. kindled ignores unknown keys, so keys can be added later without raising `v`. The reader
   profile keys (`reader`, `delivery.can_claim`) were added that way: kindled 0.5.0 ignores them,
   and kindled 0.6.0 reads an answer without them as "no reader, nothing to claim". So was
   `items[].who`: kindled up to 0.7.1 ignores it, and kindled 0.7.2 reads an item without it as
   made by nobody it can name. And `choice` of a `text` screen: it is only ever filled for a
   request with `choice=1`, which a kindled that cannot draw it never sends, and an answer without
   it is drawn without a choice.
3. Every string is plain text. No HTML crosses. kindled escapes everything it draws.
4. Book ids are `public_id`: exactly 20 lowercase hex characters. `author:`, `ser:` and `shelf:`
   keys end in the first 16 hex characters of SHA-256 over `"author\0" + name`
   (`"series\0"`, `"shelf\0"`). The digests in these files are real: `Ilse Varga` is
   `author:1f4e02f7b6354335`, `The Tidewater Quartet` is `ser:60608679b0675fc2`.
5. All requests carry the header `X-Api-Token`. All answers are `application/json`, UTF-8,
   at most 64 KiB.
6. kindled reads the `error` code first and the status second.
7. Any request may carry `u=<reader id>` in the query string (`^[0-9]{1,9}$`, a Folio user id):
   the reader who is using the Kindle. Absent, malformed or unknown: the answer is exactly the
   one without it. kindled 0.5.0 never sends it.
8. A request for a `notes` key may carry `choice=1`: this kindled can draw the choice of whose
   notes are listed. Without it the answer lists everybody's, `choice` is `[]` and the key is the
   one asked for without its reader. kindled sends it together with `u`.

## Field reference

| Where | Field | Type | Meaning |
|---|---|---|---|
| every screen | `ok` | `true` | |
| | `v` | `1` | Any other value: kindled shows "needs a newer kindled" |
| | `screen` | `front` `grid` `list` `book` `text` | Which template draws it |
| | `key` | string | The key as the server resolved it |
| | `title` | string | Heading (for a search: the whole result line) |
| | `meta` | string or null | Right-hand text of the heading |
| | `up` | `{k,label}` or null | Parent screen for the back link |
| front | `fulltext` | bool | Draw the `In text` search button |
| | `sections[]` | `{title, more, rows}` | `more` is `{k,label}` or null; `rows` are book rows; 5 rows at most over all sections |
| | `nav[]` | `{k,label}` | Browse links, 6 at most |
| grid | `cells[]` | `{k,label,count}` | Always 27: `A` to `Z`, then `#`. `k` null: grey, not a link |
| list | `page`, `pages`, `total` | int | `pages` is at least 1; `total` counts rows over all pages |
| | `empty` | string or null | Sentence drawn when `rows` is empty |
| | `rows[]` | book rows or nav rows | 8 at most |
| book row | `t` | `"book"` | |
| | `id`, `title`, `sub` | string | `sub`: one line the server chose for the context |
| | `state` | `none` `queued` `on_device` `removing` `failed` `unsendable` | Server's view; kindled overrides with local truth |
| | `snippet` | null or `[[text, is_hit], …]` | Only in `fulltext` results; replaces `sub` |
| nav row | `t` | `"nav"` | |
| | `k`, `label` | string | |
| | `meta` | string or null | A count in words |
| book | `id`, `by`, `blurb` | string | `blurb` may be empty |
| | `size_bytes` | int or null | Size of the file this device would download; null while no Kindle file exists |
| | `cover` | `{sha256,size}` or null | Of exactly what the cover route serves |
| | `delivery.state` | `none` `converting` `preparing` `ready` `on_device` `removing` `failed` `unsendable` | |
| | `delivery.reason` | null, or `drm` `external` `no_source` | Only with `unsendable` |
| | `delivery.since` | unix seconds or null | Not drawn by kindled 0.5.0 |
| | `delivery.needs_conversion` | bool | Only ever true with `none` |
| | `delivery.can_send` `can_retry` `can_remove` `can_keep` | bool | Which button the server allows |
| | `delivery.can_claim` | bool | `Make it mine`: true when `u` is a reader, this device has an active delivery of the book and its owner is somebody else or nobody |
| | `reader` | `{id,name}` or null | The owner of this device's active delivery (the reader who sent it); null: no delivery, or a shared book |
| | `device.paused` | bool | The owner's pause switch for this device |
| | `device.removals` | bool or null | The daemon's last reported `removals` feature; null: never reported |
| | `links[]` | `{k,label}` | 3 at most |
| text | `page`, `pages`, `total`, `empty` | as in list | 4 items a page |
| | `choice[]` | `{k,label,count,on}` | Whose notes can be listed: everybody's, then each reader's who made any, with how many. `on` is the one shown. `[]`: no `choice=1`, or nothing to tell apart |
| | `items[].kind` | `highlight` `note` | |
| | `items[].quote` | string or null | The highlighted passage; null for kind `note` |
| | `items[].note` | string or null | The owner's note |
| | `items[].source` | string or null | Book title; null on a per-book screen |
| | `items[].book` | id or null | Null when the row matches no book |
| | `items[].where` | string or null | `loc. 1203`, `page 48`, … |
| | `items[].when` | unix seconds or null | |
| | `items[].who` | string or null | The name of the reader who made it. Null: nobody is known to have made it, or the device is told about fewer than two readers |
| action | `result` | string | See the action table |
| | `state` | a `delivery.state` | The state after the call |
| error | `ok` | `false` | Absent in the two pre-existing shapes (401, 503) |
| | `error` | string | The code |
| | `reason` | string | Only with `unsendable` |

## Screens: `GET /api/v1/catalog/screen`

All status 200. "kindled draws" names the template in `kindled/src/catalog_page.rs` and the
kindled URL that leads to it (`/<token>/cat?…`).

| Fixture | Request (`k`, `p`, `q`) | kindled URL | kindled draws |
|---|---|---|---|
| `front.json` | `k=front` (or no `k`) | `/cat` | `front`: search form, two sections, six browse links |
| `front-minimal.json` | `k=front`, notes off, no series on the device, nothing indexed for full text | `/cat` | `front`: one section of five rows, five browse links, no `In text` button |
| `front-reader.json` | `k=front&u=1` | `/cat` | `front`: the first section is the reader's (`For Nicola`: next in that reader's series, then picks like what they read; at most three rows; `more` leads to `foryou`), then `New in Folio`. Still two sections and five rows at most |
| `list-foryou.json` | `k=foryou&u=1&p=1` | `/cat?k=foryou` | `list` of book rows: up to 24 picks for the reader. Without a valid `u`: no rows and the `empty` sentence (the shape of `search-empty.json`) |
| `grid.json` | `k=authors` (same shape for `series`, `all`) | `/cat?k=authors` | `grid`: 27 letter cells, `X` grey |
| `list-books.json` | `k=new&p=1` (same shape for `all:<l>`, `author:<h>`, `ser:<h>`, `cat:…`, `catall:…`, `uncat`, `shelf:<h>`) | `/cat?k=new` | `list` of book rows; one row in each row state |
| `list-nav.json` | `k=authors:m&p=1` (same shape for `series:<l>`, `shelves`, `cat:<root>` with sub-shelves) | `/cat?k=authors:m` | `list` of nav rows |
| `list-device.json` | `k=device` | `/cat?k=device` | `list` ("This Kindle"), plus the local free-space line |
| `search-results.json` | `k=search&q=varga` | `/cat?k=search&q=varga` | `list`; heading is `title` |
| `search-fulltext.json` | `k=fulltext&q=lamplighter` | `/cat?k=fulltext&q=lamplighter` | `list` with `snippet` in place of `sub`, hits bold |
| `search-empty.json` | `k=search&q=zzyzx` | `/cat?k=search&q=zzyzx` | `list` with no rows: the `empty` sentence, no pager |
| `text-notes.json` | `k=notes&p=1` (needs `catalog_notes`) | `/cat?k=notes` | `text`: four items of two readers; the last matches no book and is nobody's |
| `text-notes-book.json` | `k=notes:e7b5786676cad3a14fd9&p=1` | `/cat?k=notes:e7b5…` | `text` without the source line; a `note` item; an item without reader, place or date |
| `text-notes-choice.json` | `k=notes&p=1&u=1&choice=1` | `/cat?k=notes` | `text` with the choice over it. A list of the whole library starts with the notes of reader `u` when they have any; `key` says so (`notes:1`), and everybody's are `notes:all`. For one book the keys are `notes:<id>.1` and `notes:<id>.all`, and it starts with everybody's |
| `text-notes-empty.json` | `k=notes` with no annotations | `/cat?k=notes` | `text` with the `empty` sentence |

## Book: `GET /api/v1/catalog/screen?k=book:<id>`

All status 200, template `book` (and `confirm` for `c=rm`). The row is the row of the state
table in DESIGN.md 5.5 that kindled reaches, which depends on local state: "here" means the id
is in `state.json` and the file exists.

| Fixture | Server state | Row when not here | Row when here |
|---|---|---|---|
| `book-none.json` | `none`, Kindle file exists | 20 `Send to this Kindle` (18 when it does not fit) | 6 `Open` |
| `book-none-needs-conversion.json` | `none`, `needs_conversion` | 19 `Convert and send` | 6 |
| `book-converting.json` | `converting` (queued, being converted) | 11, refreshes | 6 |
| `book-preparing.json` | `preparing` (queued, copy being built) | 10, refreshes | 6 |
| `book-queued.json` | `ready` (queued, the manifest lists it) | 9, refreshes; 7 while `DL_ID_HASH` matches | 6 |
| `book-queued-paused.json` | `ready`, `device.paused` | 8 | 6 |
| `book-on-device.json` | `on_device`, `can_remove`, `device.removals` true | 9 (the file is gone locally; the pass fetches it again) | 3 `Open` and `Remove from this Kindle` with `REMOVALS=1`; 4 with `REMOVALS=0`. With `c=rm` and row 3: `confirm` |
| `book-on-device-removal-off.json` | `on_device`, `can_remove` false, `device.removals` false | 9 | 4 with `REMOVALS=0` (the explanation: removal is switched off); 5 with `REMOVALS=1` (Folio has not heard yet) |
| `book-on-device-mine.json` | as `book-on-device.json`, asked with `u=1`, sent by reader 1 | 9 | 3; the page says whose book it is, no `Make it mine` |
| `book-on-device-theirs.json` | as `book-on-device.json`, asked with `u=1`, sent by reader 2 | 9 | 3, plus `Make it mine` (`can_claim`) |
| `book-on-device-shared.json` | as `book-on-device.json`, asked with `u=1`, sent by nobody (a delivery from before reader profiles) | 9 | 3, plus `Make it mine` |
| `book-removing.json` | `removing`, `can_keep` | 17 `Keep it` | 2 `Keep it` (1 when just read) |
| `book-failed-retry.json` | `failed`, `can_retry`; no cover | 12 `Try again` | 6 |
| `book-failed-final.json` | `failed`; no cover | 13, no button | 6 |
| `book-unsendable-drm.json` | `unsendable`, `drm` (not offered) | 14, no button | 6 |
| `book-unsendable-external.json` | `unsendable`, `external`; no cover | 15, no button | 6 |
| `book-unsendable-no-source.json` | `unsendable`, `no_source`; no cover | 16, no button | 6 |

"Queued" in the web's words covers three book states here: `converting`, `preparing` and
`ready`. In list rows all three are `queued`.

## Cover: `GET /api/v1/catalog/books/:public_id/cover`

200 `image/jpeg`, the small grayscale rendition (240 x 320), whose size and SHA-256 are the
book screen's `cover`. No fixture (kindled's tests use any bytes with a matching hash). No cover
or no such book: 404 `error-not-found.json`. kindled serves it at `/<token>/ccover/<id>.jpg`
from RAM only.

## Actions

All status 200. kindled answers its own POST with a 303 to the book page.

| Fixture | Request | When | kindled route and notice |
|---|---|---|---|
| `action-send-queued.json` | `POST /api/v1/catalog/books/:id/delivery` | New delivery, Kindle file ready | `POST /send`, `n=sent` (no band); page row 9 |
| `action-send-queued-converting.json` | same | New delivery, conversion started | `POST /send`, `n=sent`; page row 11 |
| `action-send-rearmed.json` | same | A removed delivery re-armed | `POST /send`, `n=sent`; page row 10 |
| `action-send-already.json` | same | An active delivery existed (also: `Try again`, and a Send that cancelled a pending removal) | `POST /send`, `n=sent` |
| `action-remove-requested.json` | `POST /api/v1/catalog/books/:id/eviction` | Removal requested | `POST /remove`, no band; page row 2 |
| `action-remove-already.json` | same | It was already requested | `POST /remove`, no band |
| `action-keep-cancelled.json` | `POST /api/v1/catalog/books/:id/eviction/cancel` | Removal cancelled | `POST /keep`, no band; page row 3 |
| `action-keep-already.json` | same | Nothing was requested | `POST /keep`, no band |
| `action-claim-claimed.json` | `POST /api/v1/catalog/books/:id/reader?u=1` | The delivery now belongs to reader `u` | `POST /claim`, no band; the page says it is the reader's |
| `action-claim-already.json` | same | It already did | `POST /claim`, no band |

`result` values: send `queued`, `rearmed`, `already`; remove `requested`, `already`; keep
`cancelled`, `already`; claim `claimed`, `already`. kindled treats any 2xx as success and does
not branch on `result`.

`POST …/delivery?u=1` gives a delivery it creates or re-arms to reader `u`; an already active
delivery keeps its owner. The answers are the `action-send-*` ones.

## Errors

| Fixture | Status, headers | Returned by | kindled shows (read) | kindled notice (button) |
|---|---|---|---|---|
| `error-catalog-off.json` | 404 | Every catalog route while the device's `catalog_enabled` is off, or for a device that is not a physical Kindle | Problem: "The catalog is switched off for this Kindle." | `refused` |
| `error-notes-off.json` | 404 | `screen?k=notes…` while `catalog_notes` is off | Problem: "Notes are switched off for this Kindle." | n/a |
| `error-not-found.json` | 404 | Unknown key, letter, digest or book; cover without a cover | Problem: "Folio does not have that page any more." | `unknown` |
| `error-rate-limited.json` | 429, `Retry-After: <1..60>` | Rack::Attack, any throttle, on a path under `/api/v1/catalog/` | Problem: "Folio is busy." No call before `Retry-After` | `busy` |
| `error-send-cap.json` | 429, no `Retry-After` | `POST …/delivery`, 31st new send of the UTC day | n/a | `cap` |
| `error-queue-full.json` | 429, no `Retry-After` | `POST …/delivery`, 51st pending delivery | n/a | `full` |
| `error-unsendable-drm.json` | 422 | `POST …/delivery` | n/a | none; the page shows row 14 |
| `error-unsendable-external.json` | 422 | `POST …/delivery` | n/a | none; row 15 |
| `error-unsendable-no-source.json` | 422 | `POST …/delivery` | n/a | none; row 16 |
| `error-not-on-device.json` | 409 | `POST …/eviction` without a delivered delivery; `POST …/eviction/cancel` or `POST …/reader` without an active one | n/a | `unknown` |
| `error-removals-off.json` | 409 | `POST …/eviction` while the daemon last reported `removals: false` | n/a | `rmlater` |
| `error-no-reader.json` | 422 | `POST …/reader` without a valid `u` | n/a | `unknown` |
| `error-unauthorized.json` | 401 | Any route, no or wrong token (pre-existing shape, no `ok`) | Problem: "Folio no longer accepts this Kindle." | `refused` |
| `error-database-busy.json` | 503, `Retry-After: 60` | Any route, SQLite write lock (pre-existing shape, no `ok`) | Problem: "Folio is busy." | `busy` |

Not a server answer, so no fixture:

- **Offline** is kindled only: the connection cannot be made, or no answer comes. Reads show the
  problem page "Folio can't be reached."; buttons give `offline` (nothing was sent) or `unsure`
  (sent, no answer).
- **A 404 without a known code** (a Folio server that does not have the catalog API yet answers
  with its ordinary 404 page): problem page "This Folio has no catalog for this Kindle."
- **A body that is not JSON, is over 64 KiB, has `v` other than 1, or an unknown `screen`**:
  the problem pages of DESIGN.md section 10.
- **`REMOVALS=0`**: kindled refuses `/remove` itself with `rmoff`; the server is not called.
