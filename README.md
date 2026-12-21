# CalendulaOS

Open firmware for the Xteink X3 and X4 e-readers. Bare-metal Rust, `no_std` on
an ESP32-C3, no heap on the reading path, ~350 ms page turns on warm X4,
~354 ms on X3, with the next page staged ahead of the press.

[![Flashing](https://img.shields.io/badge/Flashing-2b2b2b?style=flat)](docs/FLASHING.md)
[![Custom fonts](https://img.shields.io/badge/Custom_fonts-2b2b2b?style=flat)](docs/CUSTOM_FONTS.md)
[![Architecture](https://img.shields.io/badge/Architecture-2b2b2b?style=flat)](docs/ARCHITECTURE.md)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/home-dark.png">
    <img alt="The CalendulaOS site running the browser emulator: an Xteink X3 held in portrait, showing the home sheet for Alice's Adventures in Wonderland" src="docs/home.png" width="440">
  </picture>
</p>

To look before you flash, [try the emulator](https://chongfun.github.io/calendula-os/)
in your browser — the firmware's own app and rendering code compiled to
WebAssembly, driving a simulated e-ink panel with a shelf of public-domain
books.

## Features

### Reading

- **EPUB 2 & 3** — native table of contents for each (EPUB 3 nav, NCX fallback)
- **Book styles** — supports a subset of EPUB stylesheets for emphasis,
  alignment, indentation and spacing. Preformatted lines keep their spacing
  when you change text size
- **Pictures** — PNG and JPEG images in a book, as blocks or inside a line,
  decoded on the device into 1-bit halftones while you read: the page you are
  on first, then the pages around it, then the rest of the book. SVG, GIF and
  WebP, and PNGs or JPEGs the decoders do not take, show their alt text
- **Typography you control** — Literata or Merriweather, plus an optional custom
  typeface from the SD card; three sizes, two weights, three line spacings, and
  an Alignment setting (Justified with English hyphenation, or Left), and
  three side margins
- **Portrait or landscape** — both landscape holds; front buttons swappable
- **Whole-book pagination cache** — paginates once, reopens in tens of ms; a
  first open publishes pages progressively so you can start reading immediately.
  Parser or wrapping updates rebuild older caches on first open; saved anchors
  from an older text stream use the existing position fallback
- **The cache follows a moved book**: rename or re-shelve a book on the card
  and its pagination follows by directory entry, up to sixteen cache entries
  per batch. For a 147-section book the directory-entry move phase drops from
  about 6,400 block reads to 500; the whole carry, which also re-binds every
  header, is about 1,900
- **Fast page turns** — next page prepared ahead of time while you read; ~300 ms waveform on warm X4, 307 ms on X3
- **Refresh policy** — fast only, clean on wake, or periodic clean pass
- **Durable progress** — two-generation writes so an interrupted flush never
  loses your place

### Library & sync

- **Streamed catalog** — library size isn't bounded by RAM
- **Title-aware folders** — known EPUB titles sort above folders; unknown
  titles use readable filenames while an idle metadata pass discovers the
  real EPUB titles without opening the books
- **Local Wi-Fi shelf** — upload, list, and delete books from your browser
- **Zero-config onboarding** — no stored credentials? the reader raises a
  WPA2 hotspot with a per-session password, captive portal, and QR code
  (network names allow 32 UTF-8 bytes, passwords 64; invalid submissions
  return the form without saving)
- **Per-book cache clearing** — drop one book's cache without touching the
  book or anything else on the card

### Installing & recovery

- **Three ways in** — the web flasher over USB, an SD-card image for units that
  shipped with USB flashing disabled in eFuse, or an in-app update from the card
- **A recovery anchor** — updates install to the far OTA slot and slot 0 stays
  pinned as the anchor, so holding **Back + Up** at reset boots back into it
- **A wrong-board guard** — the X3 and X4 are the same chip, so flashing one
  board's image onto the other used to boot into a blank or scrambled screen
  with no explanation. The device now detects the board at startup, stops, and
  tries to write `BOARDID.TXT` to the SD card naming the image to flash
  instead. With no card in the slot it says the same thing over serial

## Devices

The **X3 is the reference board** — developed, bench-measured, and selected by
default in the emulator and web flasher. The X4 is fully supported;
`tools/check.sh all` covers both boards. The maintainer only has an X3, so X4
changes are host-verified.

The board is a compile-time feature (workspace default is X4); X3 commands carry
`--features device-x3`. X3 firmware now enables RTOS light sleep by default;
add `no-light-sleep` (`--features device-x3,no-light-sleep`) to disable it for
troubleshooting or comparative power measurements. X4 still uses ordinary idle
`wfi` by default. `--no-default-features` disables serial telemetry, not X3
light sleep.

Newer production runs of both readers ship a different panel controller behind
the same glass and case — a UC8279d in place of the X3's UC8253, a UC8179 in
place of the X4's SSD1677 — and nothing on the outside tells you which one you
have. The reader asks the panel directly once per power-on — waking from sleep
reuses the answer — and writes it to `/READER/PROBE.TXT` on the card, so a unit
that renders wrong can be diagnosed without a serial cable. Drivers for the two
newer controllers are not written yet; a unit carrying one runs the existing
driver, exactly as it did before the check existed.

## Development

Install Rust with `rustup`. `rust-toolchain.toml` pins the compiler release
and lists the firmware and wasm targets, so running `rustup toolchain install`
in the checkout fetches exactly what CI builds with. Then the flashing tool:

```sh
rustup toolchain install
cargo install espflash
./tools/install-hooks.sh                                  # optional: git hooks for local feedback
```

```sh
tools/cargo-c3.sh run -p fw-c3 --release --features device-x3   # build, flash, serial monitor
tools/check.sh fast                                       # fmt, clippy, host tests
tools/check.sh emulator                                   # X3 + X4 golden frames, web emulator
tools/check.sh all                                        # complete required Rust/firmware verification, before a pull request
```

`fast`, `emulator`, `firmware`, `s3` and `all` start their checks at once and
print each check's output and run time in a fixed order once the check
finishes. Ctrl-C stops them all.

Only flashing needs the device on USB; everything else builds and tests on a
plain host. Bare `cargo check` and `cargo test` select the shared host crates
(including `fw-common` and MCU-neutral `hal-ext`). C3 firmware lives in
`fw-c3`; `tools/cargo-c3.sh` selects its RISC-V target and memory policy. Use an
explicit host `--target` in scripted checks, and avoid `--workspace` for host
builds because it includes the firmware crates.

X4 Pro (ESP32-S3) support lives in `fw-s3` (`tools/setup-s3.sh`,
`tools/cargo-s3.sh`, checked with `tools/check.sh s3`, packaged with
`tools/build-release.sh x4-pro`), with board-specific wiring isolated in
`fw-s3/src/board/` (`x4_pro`) and its 1-bit SDMMC transport in
`fw-s3/src/sdmmc.rs`. It is a separate platform from the X3/X4 C3 images.
X4 Pro uses the TouchFirst shell: tap visible controls, swipe to page
through lists or turn reading pages, tap the reading center to open navigation,
and use the capacitive Home pad or physical page keys for shortcuts.
Library, Contents, and Settings show the page count at the top left.
Tap the center of the footer to return Home, go up a folder, or resume your book.
On X3 and X4, press Previous or Next to move one row in Library or Contents.
Hold either key to page through the list. Repeats stop at the first or last page.
See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and
[docs/FLASHING.md](docs/FLASHING.md).

The browser emulator builds one wasm per board:

```sh
tools/build-web.sh _site                # X3 + X4 wasm + index.html into _site/
python3 -m http.server -d _site 8000    # http://localhost:8000 — add ?board=x4 for the X4
```

`.github/workflows/pages.yml` publishes on push to `main`.

Hardware bench runs live in `tools/bench`. Run `page-turn` and `sleep-sync`
after display, input, sleep, or SD changes; save soak/storage runs for risky
merges and releases.

```sh
tools/bench/bench.py channel-stress --host                        # host-only concurrency checks
tools/bench/bench.py page-turn --port /dev/cu.usbmodem101 --turns 50
```

## Flashing

`tools/cargo-c3.sh run -p fw-c3 --release` flashes over USB. Tagged releases publish app and SD
images for units without a toolchain or with USB disabled;
[docs/FLASHING.md](docs/FLASHING.md) covers all three paths.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — tasks, ownership rules, memory
  budget, and the measured performance table
- [docs/FLASHING.md](docs/FLASHING.md) — partition layout, release images,
  locked units, in-app updates, and the recovery hatch
- [docs/CUSTOM_FONTS.md](docs/CUSTOM_FONTS.md) — building and installing a
  custom typeface
- [AGENTS.md](AGENTS.md) — the working contract for changes to this repository

## Credits

- [Jon-Vii's MarigoldOS](https://github.com/Jon-Vii/marigold-os), which
  CalendulaOS is a fork of
- [Literata](https://github.com/googlefonts/literata) and
  [Merriweather](https://github.com/SorkinType/Merriweather) (both OFL) for the
  reading typefaces
- [The OpenX4 community SDK](https://github.com/open-x4-epaper/community-sdk)
  for panel addressing behavior
- [Crosspoint Reader](https://github.com/crosspoint-reader/crosspoint-reader)
  for the community reverse-engineering behind X3 device support

## License

MIT
