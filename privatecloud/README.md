# Kindle Private Cloud Prototype

> **Superseded by `kindled/` — do not install this alongside it.** This
> directory is the first prototype, kept for reference only. The shell agent
> and kindled share `/mnt/us/privatecloud/config`, but use different keys
> (`AUTH_TOKEN` here, `API_TOKEN` in kindled), and the two KUAL extensions
> drive different agents. On a device that runs kindled, do not copy
> `kindle-agent.sh` or the `kual/` extension over. Everything below was only
> ever run on a Paperwhite 11 on firmware 5.19.2.

This is the first safe implementation path: use a self-hosted server for files
and a small Kindle-side agent to download books into the normal local documents
folder. The stock scanner/catalog services then make the books appear in the
existing Kindle Library.

It does not yet intercept tapping a fake archived Library row. The capture in
`observer/captures/action-20260709-152818-fake-remote-catalog-tap` showed that
catalog rows alone are not enough because KPP reports `No download entry found`.

## Server

Put supported files in a host directory, then run:

```sh
python3 privatecloud/server.py --books /path/to/books --host 0.0.0.0 --port 8765 --token-file /path/to/token
```

Endpoints:

- `/manifest.json`
- `/manifest.tsv`
- `/books/<relative-path>`
- `/healthz` (unauthenticated liveness probe)

The filename format `Title -- Author.ext` or `Title - Author.ext` is used to
populate display metadata in the manifest.

### Authentication

All endpoints except `/healthz` require a bearer token:

```
Authorization: Bearer <token>
```

Generate one with:

```sh
openssl rand -hex 32
```

Configure it on the server in one of three ways (first match wins):

1. `--token <token>`
2. `PRIVATECLOUD_TOKEN` environment variable
3. `--token-file <path>` (default: `<books>/.privatecloud-token` if that file
   exists)

The server refuses to start without a token unless `--no-auth` is passed,
which prints a loud warning and is meant for local development only.

### Network exposure

The server binds to `127.0.0.1` by default. Pass `--host 0.0.0.0` explicitly
to serve a LAN.

**Warning:** this prototype speaks plain HTTP. The bearer token and all book
content travel unencrypted, so only expose the server on a trusted LAN or a
WireGuard segment — never on an untrusted network or the public internet.

### Manifest caching

The manifest (JSON and TSV) is built once and rebuilt only when the library
changes. Each request re-walks the directory and compares file names, mtimes,
and sizes; SHA-256 hashing only happens on an actual change or at startup.
Restart the server if you ever need to force a full rebuild.

## Kindle Agent

(Historical — see the note at the top; use `kindled` instead.) `init` refuses
to run when `/mnt/us/privatecloud/config` already exists, so it can no longer
truncate a config that kindled is using.

Copy `kindle-agent.sh` to the Kindle, initialize it with the server URL (and
the same bearer token configured on the server), then sync/list/download:

```sh
sh /mnt/us/privatecloud/kindle-agent.sh init http://HOST_IP:8765 TOKEN
sh /mnt/us/privatecloud/kindle-agent.sh sync
sh /mnt/us/privatecloud/kindle-agent.sh list
sh /mnt/us/privatecloud/kindle-agent.sh download BOOK_ID
```

The token can also be set later by adding an `AUTH_TOKEN=<token>` line to
`/mnt/us/privatecloud/config`, or via the `PRIVATECLOUD_AUTH_TOKEN` environment
variable (`PRIVATECLOUD_SERVER_URL` overrides the configured URL the same way).

The config file lives on the USB-visible `/mnt/us` partition, so the agent
parses it as plain `KEY=VALUE` data instead of sourcing it; only `SERVER_URL`
and `AUTH_TOKEN` are read, and values with unexpected characters are rejected.

Downloaded files go to `/mnt/us/documents/PrivateCloud`. After each download the
agent calls:

- `com.lab126.scanner reScanFile`
- `com.lab126.ccat triggerUpdate`

Those are the same local refresh paths observed during the sideload capture.

## Daemon Language Recommendation

Use Rust for the long-lived Kindle daemon, but keep shell for installation,
KUAL menu entry points, and simple recovery commands.

Why Rust fits this Kindle:

- It can produce one small static ARMv7 binary, so the Kindle does not need a
  Python/Node/runtime stack.
- It is reliable for a daemon that watches files, writes state atomically,
  downloads books, verifies checksums, and recovers after interrupted writes.
- It can call existing Kindle tools such as `lipc-set-prop` when direct LIPC
  bindings are not worth the complexity.
- It avoids the memory and dependency cost of Go/Node/Python on this device.

Keep the first daemon deliberately narrow:

1. Read `/mnt/us/privatecloud/config`.
2. Poll the server manifest.
3. Maintain a local state file under `/mnt/us/privatecloud`.
4. Download selected books into `/mnt/us/documents/PrivateCloud`.
5. Verify SHA-256 before publishing the file.
6. Trigger scanner/catalog refresh.
7. Poll `.sdr` sidecar folders and sync progress state.

Shell remains useful as the compatibility layer around KUAL and for commands
that are already proven on-device. The shell agent in this directory is still
the right prototype until the protocol and state model settle.

## Cross-Kindle Progress Sync

For private books, sync reading position through the local sidecar files rather
than through Amazon WhisperSync.

Model:

1. The server manifest assigns each book a stable private `id`.
2. Kindle A downloads the book and reads it normally.
3. The Kindle reader updates `/mnt/us/documents/PrivateCloud/<book>.sdr/`.
4. The daemon detects changes to files such as `.mbp1` and `.mbs`.
5. The daemon uploads a small sidecar bundle to the private server under that
   book id and device/profile id.
6. Kindle B downloads the same book.
7. Before opening the book, Kindle B downloads the latest sidecar bundle,
   backs up any local sidecar, restores the server copy, and triggers a local
   refresh if needed.

The first conflict policy should be simple: latest modified sidecar wins, with
local backups before overwrite. Later the server can keep per-device versions
and ask for manual conflict resolution if two Kindles read the same book
offline.

## Verified Smoke Test

On 2026-07-09 this was tested end-to-end with the fixture server at
`http://SERVER_IP:8765`:

1. Kindle fetched `/healthz`.
2. Kindle agent synced `/manifest.tsv`.
3. Kindle agent listed one fixture item.
4. Kindle agent downloaded it into `/mnt/us/documents/PrivateCloud`.
5. The Kindle created a normal `.sdr` sidecar.
6. `/var/local/cc.db` showed the file as a visible local Library entry.

This proves the private content-delivery path works. The remaining hard part is
making a not-yet-downloaded private item appear as a remote/searchable stock
Library row and intercepting its tap action cleanly.

## Catalog Row Warning

A remote-only private row injected into `cc.db` appears in the stock Library,
but tapping it triggers Kindle's fatal application dialog because KPP reports
`KSDKLibraryDownloadState: No download entry found`. A follow-up experiment
that also added a matching `ksdk.asset.db` node failed the same way. Raw
private archived rows are not a usable UX.

The tooling for those experiments (a `cc.db` row builder, a `ksdk.asset.db`
row builder, two deploy scripts and two restore scripts) was removed from the
repository on 2026-12-17; git history keeps it. It writes the Kindle's live
system databases under `/var/local`, and must never be recreated on, or run
against, a device. See `observer/README.md` and
`docs/kindle-private-cloud-report.html` for the findings.
