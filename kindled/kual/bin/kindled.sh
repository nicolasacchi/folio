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

case "${1:-}" in
    sync)
        log "manual sync"
        "$KINDLED" sync >> "$LOG" 2>&1 || log "sync exited with errors"
        ;;
    start)
        if upstart_managed; then
            start kindled >/dev/null 2>&1 || true
            log "daemon start requested via upstart"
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
            stop kindled >/dev/null 2>&1 || true
            log "daemon stop requested via upstart"
        elif pid=$(daemon_pid); then
            if kill "$pid" 2>/dev/null; then
                log "daemon stopped (pid $pid)"
            else
                log "could not signal daemon (pid $pid)"
            fi
            rm -f "$PIDFILE" "$LEGACY_PIDFILE"
        else
            rm -f "$PIDFILE" "$LEGACY_PIDFILE"
            log "daemon was not running"
        fi
        ;;
    refresh)
        lipc-set-prop com.lab126.scanner doFullScan 1 2>/dev/null || true
        lipc-set-prop com.lab126.scanner triggerUpdate 1 2>/dev/null || true
        lipc-set-prop com.lab126.ccat triggerUpdate 1 2>/dev/null || true
        log "library refresh requested"
        ;;
    *)
        log "unknown command: ${1:-}"
        exit 2
        ;;
esac
