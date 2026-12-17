#!/bin/sh
# Cross-compiles kindled for the Kindle (ARMv7, static musl).
#
# rustls' ring backend contains C/asm, so the build needs an ARM C
# cross-toolchain; the rust-musl-cross docker image provides it. Falls
# back to a local rustup build if docker is unavailable (needs
# CC_armv7_unknown_linux_musleabihf pointing at an ARM musl gcc).
#
# The build is --locked (Cargo.lock is authoritative) and bakes the git
# SHA into the binary (KINDLED_GIT_SHA -> `kindled version`, status
# report), so what runs on the device can be traced back to a commit.
set -eu

cd "$(dirname "$0")"
TARGET=armv7-unknown-linux-musleabihf
IMAGE=messense/rust-musl-cross:armv7-musleabihf

# Short SHA of HEAD; "-dirty" when kindled/ has uncommitted changes (the
# binary then does NOT correspond to that commit).
GIT_SHA=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)
if [ -n "$(git status --porcelain -- . 2>/dev/null)" ]; then
    GIT_SHA="$GIT_SHA-dirty"
fi

if command -v docker >/dev/null 2>&1; then
    docker run --rm -e KINDLED_GIT_SHA="$GIT_SHA" -v "$PWD":/home/rust/src "$IMAGE" \
        cargo build --locked --release --target "$TARGET"
else
    rustup target list --installed | grep -q "$TARGET" || rustup target add "$TARGET"
    KINDLED_GIT_SHA="$GIT_SHA" cargo build --locked --release --target "$TARGET"
fi

BIN="target/$TARGET/release/kindled"
echo
echo "built: $BIN ($(du -h "$BIN" | cut -f1)), version $(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)+$GIT_SHA"
echo "sha256: $(sha256sum "$BIN" | cut -d' ' -f1)"
echo "install: copy it to the device as kindled.new and follow docs/kindled-operations-runbook.html (#deploy-rollback); never overwrite the running binary in one step"
echo "then compare 'sha256sum /mnt/us/privatecloud/kindled' on the device with the line above"
