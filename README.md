# CalendulaOS

Open firmware for Xteink e-readers: the X4 Pro, X4 and X3. It is bare-metal
Rust, `no_std` on the X4 Pro's ESP32-S3 and the X4 and X3's ESP32-C3, with no
heap in internal RAM while reading. The X4 Pro is the reference board and runs a
touch-first shell with a cool and warm frontlight. The X4 and X3 keep their
button-driven shell and stay supported.

[![Flashing](https://img.shields.io/badge/Flashing-2b2b2b?style=flat)](docs/FLASHING.md)
[![Custom fonts](https://img.shields.io/badge/Custom_fonts-2b2b2b?style=flat)](docs/CUSTOM_FONTS.md)
[![Architecture](https://img.shields.io/badge/Architecture-2b2b2b?style=flat)](docs/ARCHITECTURE.md)

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/home-dark.png">
    <img alt="The CalendulaOS site running the browser emulator: an Xteink X4 Pro held in portrait, showing the touch home screen for Alice's Adventures in Wonderland" src="docs/home.png" width="440">
  </picture>
</p>

To look before you flash, [try the emulator](https://chongfun.github.io/calendula-os/)
in your browser. It is the firmware's own app and rendering code compiled to
WebAssembly, driving a simulated e-ink panel with a shelf of public-domain
books. It opens as an X4 Pro you can tap and swipe. The X4 and X3 are one
click away, and buttons under the reader jump to a screen. The page also
lists what the latest release does.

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
- **Covers**: Home and the sleep screen show a large cover of the book you
  are reading without duplicating its title or author (the sleep screen shows
  the centered cover alone). The reader prepares portrait and landscape cover
  sizes once in the background while you read, so they appear a little after
  you first open a book. Books without a cover keep the typographic title and
  sleep screens. Turning pictures off in the Images setting hides covers
- **Typography you control** — Literata or Merriweather, plus an optional custom
  typeface from the SD card; three sizes, two weights, three line spacings, and
  an Alignment setting (Justified with English hyphenation, or Left), and
  three side margins
- **Portrait or landscape** — both landscape holds; front buttons swappable
- **Whole-book pagination cache** — paginates once, reopens in tens of ms; a
  first open publishes pages progressively so you can start reading immediately.
  Cache writes batch records and text at SD sector boundaries.
  Parser or wrapping updates rebuild older caches on first open; saved anchors
  from an older text stream use the existing position fallback
- **The cache follows a moved book**: rename or re-shelve a book on the card
  and its pagination follows by directory entry, up to sixteen cache entries
  per batch. For a 147-section book the directory-entry move phase drops from
  about 6,400 block reads to 500; the whole carry, which also re-binds every
  header, is about 1,900
- **Fast page turns**: about 553 ms from press to settled page on the X4 Pro
  (480 ms waveform). The X4 and X3 prepare the next page while you read, and
  turn in about 350 ms on a warm X4 (300 ms waveform) and 354 ms on the X3
  (307 ms)
- **Refresh policy** — fast only, clean on wake, or periodic clean pass
- **Durable progress** — two-generation writes so an interrupted flush never
  loses your place; on bezel-key devices, catalog refreshes retain the open book
  even when its row changes (TouchFirst SD sessions exit Reading/Chapters to
  Library, or Home when empty, when a refresh advances the catalog epoch;
  built-in books stay open)

### Touch and light on the X4 Pro

- **A shell drawn for fingers**: Home, Library, Contents, Settings and
  Wireless show controls you tap. Swipe to page through a list. Library,
  Contents and Settings show the page count at the top left, and a tap on the
  center of the footer returns Home, goes up a folder, or resumes your book.
  Every screen returns from that same place, and Library marks the book you
  have open
- **Reading by touch**: tap the left edge of the page to go back, and the
  right side, top or bottom to go forward, or swipe. A tap made while the page
  is still changing turns the next one. Tap the middle for the reading hub,
  with chapter steps, Library, Contents, Home, and an Aa sheet that changes
  the type over the live page
- **Frontlight**: cool and warm light. While reading, slide along the left
  edge for brightness and the right edge for warmth. Double-tap Home to
  switch the light on or off. Settings has both controls too, where each tap
  on - or + changes the light at once, and the reader remembers them
- **Auto warmth**: the light can turn warmer by itself in the evening. Tap
  Auto on the Warmth row in Settings, turn the schedule on, and choose when it
  starts, when it is warmest and how warm it gets. It goes back at 7:00. A
  change you make by hand in the evening lasts until the next step. The clock
  has to be set first
- **A clock you set on the device**: Settings has a Clock row. Tap Set, step
  the hours and minutes, and tap Set clock. The reading hub then shows the
  time beside the battery. The same screen switches between the 24-hour and
  12-hour clock, and the reader remembers the choice. The clock keeps running
  while the reader sleeps
- **Keys when you want them**: the two side keys turn pages, and the
  capacitive Home pad goes Home

### Library & sync

- **Streamed catalog** — library size isn't bounded by RAM
- **Title-aware folders** — known EPUB titles sort above folders; unknown
  titles use readable filenames while an idle metadata pass discovers the
  real EPUB titles without opening the books
- **Lists by key on the X4 and X3**: press Previous or Next to move one row in
  Library or Contents. Hold either key to page through the list. Repeats
  stop at the first or last page. The Library shows the book you are reading
  in bold
- **Settings by key on the X4 and X3**: Previous and Next move between rows.
  The two side keys step the selected value back or forward, so going past
  the one you wanted costs one press to undo
- **Status on the key sheet**: in portrait on the X4 and X3, the press that
  brings up the key icons over a page also shows how far through the book
  you are, the chapter, and the battery
- **Library and Settings from the key sheet**: with the sheet up, the two
  front keys that turn pages open Library and Settings. Library opens in
  the folder of the book you are reading, on that book. Back from Settings
  returns to your page. In Library, Back first goes up a folder at a time,
  and from the top folder it returns to your page
- **One press to Home or Contents**: turn `Key sheet` off in Settings on the
  X4 or X3 and a portrait page skips the key sheet. Back goes Home and
  Confirm opens Contents on the first press. This is a trial, and the sheet
  stays on unless you change it
- **Local Wi-Fi shelf** — upload, list, and delete books from your browser;
  scan the code on the Wireless screen or type the address under it. The
  address is new each session, and nobody on the network can reach the shelf
  without it. If the screen also shows an address ending in `.local`, that one
  works in place of the numbers on most networks. On a network you share with
  strangers, use the reader's own hotspot instead
- **Books without a network**: the reader can raise its own hotspot, with a new
  password each session, and serve the same shelf on it
- **Zero-config onboarding** — no stored credentials? the reader raises a
  WPA2 hotspot with a per-session password, captive portal, and QR code;
  nearby network names are listed strongest first without duplicates
  (network names allow 32 UTF-8 bytes, passwords 64; invalid submissions
  return the form without saving)
- **Per-book cache clearing** — drop one book's cache without touching the
  book or anything else on the card

### Installing & recovery

- **Three ways in on the X4 and X3**: the web flasher over USB, an SD-card image for units that
  shipped with USB flashing disabled in eFuse, or an in-app update from the card
- **Two ways in on the X4 Pro**: the web flasher or esptool over USB, or an
  in-app update from the card (`FWUPDX4P.BIN`)
- **Two ways in on the reTerminal Sticky**: the web flasher or esptool over USB,
  or an in-app update from the card (`FWUPDSTK.BIN`)
- **Updates over Wi-Fi**: once CalendulaOS is installed, drop the update file
  on the reader's browser page and confirm it on the reader's own screen
- **A recovery anchor**: updates install to the far OTA slot and slot 0 stays
  pinned as the anchor, so holding **Back + Up** at reset boots back into it
  (**Right + Power** on the X4 Pro, **Down + OK** on the Sticky)
- **A wrong-board guard** — the X3 and X4 are the same chip, so flashing one
  board's image onto the other used to boot into a blank or scrambled screen
  with no explanation. The device now detects the board at startup, stops, and
  tries to write `BOARDID.TXT` to the SD card naming the image to flash
  instead. With no card in the slot it says the same thing over serial. The
  X4 Pro is a different chip with its own image identity, and its updater
  refuses an image built for another board

## Devices

| Board | Chip and firmware | Panel | Input | Status |
| --- | --- | --- | --- | --- |
| **X4 Pro** | ESP32-S3, `fw-s3` | 800 × 480 | Touch, two side keys, Home pad, frontlight | Reference. Developed and bench-measured on hardware |
| **X3** | ESP32-C3, `fw-c3` with `device-x3` | 792 × 528 | Front and side keys | Supported. Tested on hardware |
| **X4** | ESP32-C3, `fw-c3` | 800 × 480 | Front and side keys | Supported. Host-verified only |
| **reTerminal Sticky** | ESP32-S3, `fw-s3` with `sticky` | 800 × 480 | Three keys, touch | Supported. Tested on hardware with the SSD1677 panel. Some units have an SSD2677 panel, which is host-verified only |

The **X4 Pro is the reference board**. It is the maintainer's daily reader,
developed and bench-measured on hardware, and the emulator opens with it. The
X3 is still tested on hardware. The maintainer has no X4, so X4 changes are
host-verified. The Seeed reTerminal Sticky is tested on one unit, over USB and on
battery. All four are supported. `tools/check.sh all` covers the X4
and X3, plus the X4 Pro and Sticky once `tools/setup-s3.sh` has installed their
toolchain.

The X4 Pro is its own platform and its own crate. On the two ESP32-C3 readers
the board is a compile-time feature (workspace default is X4); X3 commands carry
`--features device-x3`. X3 firmware now enables RTOS light sleep by default;
add `no-light-sleep` (`--features device-x3,no-light-sleep`) to disable it for
troubleshooting or comparative power measurements. X4 still uses ordinary idle
`wfi` by default. `--no-default-features` disables serial telemetry, not X3
light sleep.

Newer production runs of the X3 and X4 ship a different panel controller behind
the same glass and case — a UC8279d in place of the X3's UC8253, a UC8179 in
place of the X4's SSD1677 — and nothing on the outside tells you which one you
have. The reader asks the panel directly once per power-on — waking from sleep
reuses the answer — and writes it to `/READER/PROBE.TXT` on the card, so a unit
that renders wrong can be diagnosed without a serial cable. The X3 and X4
firmware does not drive the newer controllers yet; a unit carrying one runs the
existing driver, exactly as it did before the check existed. The X4 Pro has shipped
with more than one controller as well. Its firmware picks the SSD1677, UC8179
or UC8279 driver from the same probe at boot. The UC8179 driver follows a
recorded command sequence and has not been tried on a UC8179 unit.

## Preparing an SD card

Format the card as FAT32 on an MBR partition map, with 16 KB clusters.

- **FAT32 and MBR are required.** The reader opens the first partition of an
  MBR card as FAT32 or FAT16. It cannot open exFAT, which most cards above
  32 GB ship with, or a card with a GUID partition map.
- **16 KB clusters are a recommendation.** On the X3, two cards ran the
  `storage-cache` bench at 16 KB and at 32 KB clusters. At 16 KB both saved a
  reading place and opened books as fast or faster. Page turns did not change.
  Smaller clusters have not been measured.

On macOS, formatting erases the card, so check the disk number first:

```sh
diskutil list external
diskutil eraseDisk FAT32 BOOKS MBRFormat /dev/diskN
diskutil info /dev/diskNs1 | grep 'Allocation Block Size'
```

A card of 32 GB comes out at 16384 bytes, which is 16 KB. A 64 GB card comes
out at 32768, and two more steps bring it to 16 KB:

```sh
diskutil unmountDisk /dev/diskN
sudo newfs_msdos -F 32 -c 32 -v BOOKS /dev/rdiskNs1
diskutil mountDisk /dev/diskN
```

`-c 32` asks for 32 sectors of 512 bytes in a cluster. The volume name can be
up to 11 uppercase characters.

On Linux, make an MBR partition table with one FAT32 partition, then run
`sudo mkfs.vfat -F 32 -s 32 -n BOOKS /dev/sdX1`. On Windows, choose FAT32 with
an allocation unit size of 16 kilobytes.

When you move a library to a new card, copy the `READER` folder along with the
books. It holds each book's cache and reading place, the book titles, and any
custom fonts.

## Development

Install Rust with `rustup`. `rust-toolchain.toml` pins the compiler release
and lists the firmware and wasm targets, so running `rustup toolchain install`
in the checkout fetches exactly what CI builds with. Then the flashing tool:

```sh
rustup toolchain install
cargo install espflash
tools/setup-s3.sh                                         # X4 Pro: the pinned ESP32-S3 toolchain
./tools/install-hooks.sh                                  # optional: git hooks for local feedback
```

```sh
tools/build-release.sh x4-pro                             # X4 Pro: build images into target/release-images/
tools/cargo-c3.sh run -p fw-c3 --release --features device-x3   # X3: build, flash, serial monitor
tools/cargo-c3.sh run -p fw-c3 --release                  # X4: build, flash, serial monitor
tools/check.sh fast                                       # fmt, clippy, host tests
tools/check.sh s3                                         # X4 Pro firmware lint and stack check; add `sticky` for the Sticky
tools/check.sh emulator                                   # X3 + X4 golden frames, web emulator, preview lint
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

The X4 Pro (ESP32-S3) firmware lives in `fw-s3` (`tools/setup-s3.sh`,
`tools/cargo-s3.sh`, checked with `tools/check.sh s3`, packaged with
`tools/build-release.sh x4-pro`), with board-specific wiring isolated in
`fw-s3/src/board/` (`x4_pro` and `sticky`) and its 1-bit SDMMC transport in
`fw-s3/src/sdmmc.rs`. It is a separate platform from the X3/X4 C3 images and
runs the touch-first shell described under Features. It starts the chip's 8 MB
of PSRAM at boot and checks it, and runs without it when a check fails.
See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and
[docs/FLASHING.md](docs/FLASHING.md).

`tools/build-web.sh` builds one emulator wasm per panel geometry, the reader
that opens a visitor's own EPUB on the page, and the converter behind
`fonts.html`, which makes a [custom font](docs/CUSTOM_FONTS.md) pack. The X4
Pro and the Sticky run the X4 build with the touch-first input model:

```sh
tools/build-web.sh _site                # X4 + X3 wasm + index.html into _site/
python3 -m http.server -d _site 8000    # http://localhost:8000 opens the X4 Pro; ?board=x4, x3 or sticky for the others
```

`.github/workflows/pages.yml` publishes on push to `main`.

Hardware bench runs live in `tools/bench`. Run `page-turn` and `sleep-sync`
after display, input, sleep, or SD changes; save soak/storage runs for risky
merges and releases.

```sh
tools/bench/bench.py channel-stress --host                        # host-only concurrency checks
tools/bench/bench.py page-turn --port /dev/cu.usbmodem101 --turns 50 --board x4-pro
```

## Flashing

On the X4 Pro, build with `tools/build-release.sh x4-pro` and write
`firmware-x4-pro.bin` to `0x10000` with esptool. On the X4 and X3,
`tools/cargo-c3.sh run -p fw-c3 --release` flashes over USB. Tagged releases publish app and SD
images for units without a toolchain or with USB disabled, and the
[web flasher](https://chongfun.github.io/calendula-os/) installs them on all
four boards;
[docs/FLASHING.md](docs/FLASHING.md) covers every path.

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
- [FreeInk SDK](https://github.com/Free-Ink/freeink-sdk) for the X4 Pro
  hardware profile and frontlight curve

## License

MIT
