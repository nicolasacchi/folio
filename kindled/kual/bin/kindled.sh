#!/bin/sh
# KUAL entry points for the kindled daemon. Shell stays deliberately thin:
# all real logic lives in the Rust binary.
#
# When the upstart job is installed (/etc/upstart/kindled.conf, see
# ../upstart/kindled.conf) start/stop delegate to it — upstart would
# otherwise respawn a daemon KUAL had stopped, and two supervisors would
# fight over one pid.
#
# The pidfile lives on tmpfs (/var/run, else /tmp), so it cannot survive a
# reboot and point at whatever process inherited the number. A recorded pid
# is trusted — and signalled — only while /proc/<pid>/cmdline shows it is
# still "kindled daemon"; anything else is treated as "not running".
#
# `kindled stop` (the binary) is the primary way to stop the daemon: it finds
# it through the daemon lock file, checks the pid, sends SIGTERM and waits
# for the exit. The pidfile logic below stays as the fallback for a daemon
# started by an older binary, which has no daemon lock.
#
# Busybox sh: no bashisms.
set -eu

PRIVATECLOUD_DIR=${PRIVATECLOUD_DIR:-/mnt/us/privatecloud}
KINDLED="$PRIVATECLOUD_DIR/kindled"
LOG="$PRIVATECLOUD_DIR/kindled.log"
# Where kindled <= 0.2.4 kept the pidfile (on the userstore). Never
# written any more; still honoured — under the same cmdline check — so a
# daemon started before the upgrade can be found and stopped.
LEGACY_PIDFILE="$PRIVATECLOUD_DIR/kindled.pid"

if [ -d /var/run ] && [ -w /var/run ]; then
    PIDFILE=/var/run/kindled.pid
else
    PIDFILE=/tmp/kindled.pid
fi

log() {
    printf '%s %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*" >> "$LOG"
}

# Is `LIPC` switched on in the config? Mirrors the binary's parser: the last
# `KEY=VALUE` line wins, quotes and spaces around the value are ignored,
# anything but 1/true/yes/on (any case) is off. Read-only.
lipc_enabled() {
    value=$(grep -E '^[[:space:]]*LIPC[[:space:]]*=' "$PRIVATECLOUD_DIR/config" 2>/dev/null \
        | tail -n 1 | cut -d= -f2- | tr -d "\"' \t\r" | tr 'A-Z' 'a-z') || return 1
    case "$value" in
        1 | true | yes | on) return 0 ;;
        *) return 1 ;;
    esac
}

upstart_managed() {
    [ -f /etc/upstart/kindled.conf ] && command -v initctl >/dev/null 2>&1
}

# Prints the pid recorded in pidfile $1 if — and only if — that process is
# a live kindled daemon. A missing/garbled file, a dead pid, or a pid that
# now belongs to something else all return 1 and print nothing.
pid_from() {
    [ -f "$1" ] || return 1
    candidate=$(head -n 1 "$1" 2>/dev/null) || return 1
    case "$candidate" in
        '' | *[!0-9]*) return 1 ;;
    esac
    [ -r "/proc/$candidate/cmdline" ] || return 1
    tr '\000' ' ' < "/proc/$candidate/cmdline" 2>/dev/null | grep -q 'kindled daemon' || return 1
    printf '%s\n' "$candidate"
}

# The running daemon's pid, or nothing (and status 1).
daemon_pid() {
    pid_from "$PIDFILE" || pid_from "$LEGACY_PIDFILE"
}

# Stops the daemon through the binary. Exit status of `kindled stop`:
# 0 stopped, 3 no daemon holds the lock, 2 it could not be stopped; anything
# else (an older binary without the command) counts as "not handled".
# Returns 0 when a daemon was stopped, 1 when none was found there, 2 when
# one was found but did not stop.
stop_with_binary() {
    [ -x "$KINDLED" ] || return 1
    rc=0
    out=$("$KINDLED" stop 2>&1) || rc=$?
    case "$rc" in
        0) log "$out"; return 0 ;;
        2) log "$out"; return 2 ;;
        *) return 1 ;;
    esac
}

case "${1:-}" in
    sync)
        log "manual sync"
        "$KINDLED" sync >> "$LOG" 2>&1 || log "sync exited with errors"
        ;;
    start)
        if upstart_managed; then
            if out=$(start kindled 2>&1); then
                log "daemon start requested via upstart: $out"
            else
                log "upstart could not start the daemon: $out"
            fi
        elif pid=$(daemon_pid); then
            log "daemon already running (pid $pid)"
        else
            rm -f "$PIDFILE" "$LEGACY_PIDFILE"
            "$KINDLED" daemon >> "$LOG" 2>&1 &
            pid=$!
            echo "$pid" > "$PIDFILE"
            log "daemon started (pid $pid)"
        fi
        ;;
    stop)
        if upstart_managed; then
            # Stop the supervisor first, or it would respawn the daemon.
            if out=$(stop kindled 2>&1); then
                log "daemon stop requested via upstart: $out"
            else
                log "upstart could not stop the daemon: $out"
            fi
        fi
        rc=0
        stop_with_binary || rc=$?
        if [ "$rc" -eq 1 ]; then
            # No daemon lock held: an older binary may still be running.
            if pid=$(daemon_pid); then
                if kill "$pid" 2>/dev/null; then
                    log "daemon stopped (pid $pid, via pidfile)"
                else
                    log "could not signal daemon (pid $pid)"
                fi
                rm -f "$PIDFILE" "$LEGACY_PIDFILE"
            else
                rm -f "$PIDFILE" "$LEGACY_PIDFILE"
                upstart_managed || log "daemon was not running"
            fi
        elif [ "$rc" -eq 0 ]; then
            rm -f "$PIDFILE" "$LEGACY_PIDFILE"
        fi
        ;;
    status)
        log "status requested"
        "$KINDLED" status >> "$LOG" 2>&1 || log "status exited with errors"
        ;;
    home-open)
        log "Folio Home: open requested"
        "$KINDLED" home open >> "$LOG" 2>&1 || log "home open exited with errors"
        ;;
    home-install)
        log "Folio Home: install launcher requested"
        "$KINDLED" home install-launcher >> "$LOG" 2>&1 || log "home install-launcher exited with errors"
        ;;
    home-remove)
        log "Folio Home: remove launcher requested"
        "$KINDLED" home remove-launcher >> "$LOG" 2>&1 || log "home remove-launcher exited with errors"
        ;;
    refresh)
        # Same switch as the binary's: lipc is only ever called when the
        # config says LIPC=1 (absent = off; accepted spellings as in the
        # binary: 1, true, yes, on).
        if [ -e "$PRIVATECLOUD_DIR/PAUSE" ] || [ -L "$PRIVATECLOUD_DIR/PAUSE" ]; then
            log "library refresh skipped: $PRIVATECLOUD_DIR/PAUSE exists (paused)"
        elif lipc_enabled; then
            lipc-set-prop com.lab126.scanner doFullScan 1 2>/dev/null || true
            lipc-set-prop com.lab126.scanner triggerUpdate 1 2>/dev/null || true
            lipc-set-prop com.lab126.ccat triggerUpdate 1 2>/dev/null || true
            log "library refresh requested"
        else
            log "library refresh skipped: LIPC is off in $PRIVATECLOUD_DIR/config"
        fi
        ;;
    *)
        log "unknown command: ${1:-}"
        exit 2
        ;;
esac
