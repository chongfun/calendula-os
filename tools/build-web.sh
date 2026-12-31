#!/usr/bin/env bash
# Build the browser wasm for every supported board and stage the static site
# (web assets + the emulator and the reader for each board + font converter) into OUT_DIR.
#
# The panel geometry is compile-time in the firmware, so each geometry is a
# separate wasm build. A crate always emits one file name, so this script
# builds each one in turn and copies it under a per-board name. index.html
# picks one from ?board=. The default, x4-pro, and sticky load the X4 build.
# The page fetches the reader (tools/web-reader) only when a visitor opens a
# book. The font converter behind fonts.html (tools/web-fonts) is the same for
# every board, and is fetched when a visitor chooses a font.
#
# Usage: tools/build-web.sh [OUT_DIR]     (default: _site)
set -euo pipefail

OUT_DIR="${1:-_site}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

mkdir -p "$OUT_DIR"
cp -R "$ROOT/web/." "$OUT_DIR/"

# Book bodies are runtime-fetched static assets, not compiled into the wasm;
# index.html's BOOK_FILES list matches books.rs's SHELF order.
mkdir -p "$OUT_DIR/books"
cp "$ROOT/tools/web-emulator/books/"*.txt "$OUT_DIR/books/"

build() {
  local name="$1" tool="$2"; shift 2
  cargo build --manifest-path "$ROOT/tools/web-$tool/Cargo.toml" \
    --target wasm32-unknown-unknown --release "$@"
  local out="$OUT_DIR/$name.wasm"
  cp "$ROOT/tools/web-$tool/target/wasm32-unknown-unknown/release/x4_web_$tool.wasm" "$out"
  # Best-effort size pass: CI installs binaryen (pages.yml), locally it is
  # optional — the un-optimized wasm is fully functional, just heavier.
  if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -Oz --strip-debug --strip-producers "$out" -o "$out"
  else
    echo "wasm-opt not found; skipping size pass for ${name} (install binaryen to enable)" >&2
  fi
}

build x4_web_emulator emulator
build x3_web_emulator emulator --features device-x3
build x4_web_reader reader
build x3_web_reader reader --features device-x3
build web_fonts fonts

echo "Wrote web assets and board wasm files to $OUT_DIR"
