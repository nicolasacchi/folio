# Security Policy

## Scope and threat model

This is a self-hosted project designed for a **trusted private network**.
It is not hardened for public internet exposure:

- The kindled↔server device API authenticates with a bearer token.
  kindled supports HTTPS and it is the preferred transport; the legacy
  `privatecloud/` prototype is plain HTTP only. Deploy them only on a
  trusted LAN or over WireGuard/Tailscale.
- The Folio web UI should be served over HTTPS (Rails `force_ssl` is
  enabled in production; put a TLS-terminating reverse proxy in front of
  it).
- The Kindle daemon runs on a jailbroken device and intentionally
  interacts with firmware internals; only run it against servers you
  control. It is conservative by default: every feature that deletes
  books, writes server reading state or covers into the device, or calls
  the firmware's `lipc` is a separate off-by-default switch; it refuses to
  act when the userstore is not mounted, when a `PAUSE` file or the server
  pause is set, and after a firmware change until `kindled accept-firmware`.
  The system-modifying "hardening" code is a cargo feature that is absent
  from the default build. Outside `/mnt/us` the default build touches two
  lock files on tmpfs and reads a few `/etc`, `/proc` and `/sys` files; the
  exact inventory is in `kindled/README.md`. It has run on a Paperwhite 11
  (firmware 5.19.2) and a Paperwhite 12 (firmware 5.18.5); any other device
  is unverified.

Security reports are in scope for issues that break this model — for
example token leakage, authentication bypass on the device API or web UI,
path traversal in file serving/download, or unsafe handling of uploaded
ebooks. Issues that only apply when the server is exposed to the open
internet are still welcome, but please say so in the report.

## Reporting a vulnerability

Please report vulnerabilities through **GitHub Private Vulnerability
Reporting** on the repository:

https://github.com/nicolasacchi/folio/security/advisories/new

Please do not open public issues for security problems. Include a
description, affected component (`server/`, `kindled/`, `privatecloud/`,
`tools/`), steps to reproduce, and the commit or version you tested
against. There is no bounty program and no formal response-time
commitment — this is a hobby project — but reports will be acknowledged
and credited (with your permission) in the fix commit.
