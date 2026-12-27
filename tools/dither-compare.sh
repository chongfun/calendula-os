#!/usr/bin/env bash
# Render pictures through every dither pipeline into target/dither-compare
# and time the pipelines on the host. Pass PNG, JPEG or EPUB paths to add to
# the built-in charts and fixtures. The page box is the X3's. Set DEVICE=x4
# for the X4's. Run with --help for the options.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PINNED="$(sed -n -E 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*["'"'"']([^"'"'"']+)["'"'"'].*$/\1/p' "$ROOT/rust-toolchain.toml" | head -n 1)"
if [ -z "${RUSTUP_TOOLCHAIN:-}" ] && [ -z "$PINNED" ]; then
    echo "error: no channel found in $ROOT/rust-toolchain.toml; set RUSTUP_TOOLCHAIN to override." >&2
    exit 1
fi
TOOLCHAIN="${RUSTUP_TOOLCHAIN:-$PINNED}"
HOST_TARGET="${HOST_TARGET:-$(rustup run "$TOOLCHAIN" rustc -vV | sed -n 's/^host: //p')}"
DEVICE="${DEVICE:-x3}"

case "$DEVICE" in
    x3) FEATURES=(--features device-x3) ;;
    x4) FEATURES=() ;;
    *) echo "DEVICE must be x3 or x4" >&2; exit 2 ;;
esac

# Release, since the timings mean nothing in a debug build. Each board keeps
# its own build directory, as tools/check.sh does.
exec "$ROOT/tools/cargo.sh" run --release --manifest-path "$ROOT/tools/emulator/Cargo.toml" \
    --target "$HOST_TARGET" --target-dir "$ROOT/tools/emulator/target/$DEVICE" \
    --no-default-features ${FEATURES[@]+"${FEATURES[@]}"} --bin dither-compare -- "$@"
