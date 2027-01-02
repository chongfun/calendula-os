# CalendulaOS architecture

This firmware is a bare-metal Rust reader OS for the Xteink X4 and X3 e-ink
readers: ESP32-C3, monochrome e-paper panels, no PSRAM. The X4 Pro runs on an
ESP32-S3 with 8 MB of PSRAM.

The C3 executable is `fw-c3`. Root Cargo defaults select only the shared host
crates; `tools/cargo-c3.sh` loads `fw-c3/cargo-config.toml` for the RISC-V target
and switch-table memory policy. The package name does not define OTA identity:
the descriptor still uses the unchanged `proto::ota` X3/X4 identities and package
version. Shared `#![no_std]` runtime seams live in `fw-common`, MCU-neutral
drivers live in `hal-ext`, and `fw-s3` is the ESP32-S3 X4 Pro runtime crate
(runtime `X4ControllerVariant` SPI DMA display dispatch across `ssd1677`,
`uc8179` and `uc8279_x4` with `PREV_FB` placed in `.dram2_prev_fb`, native 1-bit
`esp_hal::sdmmc` storage, LEDC frontlight with `LIGHTA.BIN`/`LIGHTB.BIN`
persistence, interrupt-priority `InterruptExecutor<2>` (`FROM_CPU_INTR2`) input
polling over `Bm8563` RTC, `Cw2017` fuel gauge, orientation-aware `Gt911` touch
driven by renderer-produced `HitMap` metadata (frame-fenced `touch-ui` seam
omitted from `fw-c3`, with active-contact idle-sleep veto and coherent
`PUBLISHED_TOUCH_FRAME` publication), `GPIO3` deep sleep with pad-hold reconciliation,
one-way `sync_mem` Wi-Fi sync session, and `FWUPDX4P.BIN` dual-OTA updater).

The design goal is not to imitate a desktop OS. It is a small data pipeline:

```text
buttons -> app state -> display command -> framebuffer -> EPD panel RAM -> refresh -> sleep
```

## Current architecture diagram

```mermaid
flowchart TD
    buttons["GPIO3 power button<br/>ADC button ladders"]
    input_task["input_task<br/>debounce + classify buttons"]
    app_task["app_task<br/>owns ReaderState reducer shell"]
    display_task["board I/O + display task<br/>single owner of EPD bus, SD CS,<br/>ReaderStore, framebuffer"]
    power_task["power_task<br/>idle timer + deep sleep"]
    wifi_task["wifi_task<br/>sync session + browser shelf"]

    app_core["app-core<br/>Copy message contracts<br/>ReaderState reducer<br/>RefreshPlanner"]
    fw_common["fw-common<br/>shared app::run, channels, log,<br/>app_desc, bench_selftest, pad, upload, catalog, wifi_server"]
    display_crate["display<br/>1 bpp framebuffer<br/>drawing + fonts<br/>EPD transforms"]
    proto["proto<br/>bounded book/storage/text/cache models<br/>ZIP/EPUB/XHTML parser pieces"]
    hal_ext["hal-ext<br/>MCU-neutral drivers: bq27220,<br/>cw2017, bm8563, sht40, gt911,<br/>lsm6ds3, spi_dma"]
    ui["ui<br/>bounded layout/render helpers"]

    epd["EPD panel (X4: SSD1677/UC8179, X3: UC8253/UC8279d)<br/>framebuffer / previous-frame RAM"]
    sd["microSD FAT<br/>/BOOKS + card root EPUBs<br/>/READER cache + catalog + state"]
    sleep["ESP32-C3 deep sleep"]

    emulator["tools/emulator<br/>host reducer + panel protocol model<br/>scenario/golden-frame runner"]
    preview["tools/preview<br/>host render/export inspection"]
    fixtures["fixtures<br/>TOML scenarios + golden PNGs"]

    buttons -->|"raw samples"| input_task
    input_task -->|"InputEvent"| app_task
    app_task -->|"DisplayCommand::Render / StageNext / Sleep"| display_task
    app_task -->|"StorageCommand"| display_task
    display_task -->|"DisplayEvent::Settled / Asleep / Failed<br/>LibraryEvent"| app_task
    app_task -->|"PowerEvent::Activity"| power_task
    wifi_task -->|"PowerEvent::BrowserActivity"| power_task
    display_task -->|"PowerEvent::DisplaySettled / DisplayAsleep"| power_task
    power_task -->|"DisplayCommand::Sleep"| display_task
    power_task --> sleep

    app_task -.-> fw_common
    fw_common -.-> app_core
    fw_common -.-> hal_ext
    display_task -.-> app_core
    display_task -.-> fw_common
    display_task -.-> display_crate
    display_task -.-> proto
    display_task -.-> hal_ext
    display_task -.-> ui

    display_task -->|"framebuffer flush<br/>full/fast refresh"| epd
    display_task -->|"SD session<br/>catalog, cache, progress"| sd

    emulator -.-> app_core
    emulator -.-> display_crate
    emulator -.-> proto
    emulator --> fixtures
    preview -.-> display_crate
    preview -.-> proto
```

## Rules

- `#![no_std]`, no heap in internal RAM while reading. The Wi-Fi sync session
  donates loaned buffers to esp-alloc and ends in a reset (see "Wi-Fi sync
  session"). Boards with PSRAM keep card fonts in a heap there (see "Outline
  fonts").
- Two framebuffer allocations: active drawing buffer in main DRAM, previous-frame
  buffer in DRAM2. Each is 48,000 pixel bytes on X4 (800×480) or 52,272 on X3
  (792×528), 1 bpp.
- Display ownership is single-writer: only `display_task` touches the EPD bus —
  except on the board-identity refusal path, where `board_guard`'s refuse task
  owns it because `display_task` is never spawned. One writer either way,
  never two (see Board identity guard).
- Reader state ownership is single-writer: only `app_task` mutates page/menu state.
- Messages are small `Copy` values. Bulk bytes stay in caller-owned buffers.
- Power requests display sleep through `display_task`; it never touches SPI.
- Hardware assumptions live in one of three places:
  - Board wiring in `fw-c3/src/main.rs` and `fw-c3/src/tasks/input.rs` (for C3 X3/X4), and `fw-s3/src/board/{mod,x4_pro}.rs` (with `fw-s3/src/sdmmc.rs` for X4 Pro's SDMMC transport) and `fw-s3/src/board/sticky.rs` for S3 boards.
  - Controller protocol in `display/src/epd/` (`ssd1677`, `uc8253`, `uc8179`, `uc8279_x4`, `uc8279_text`, `ssd2677`, `sticky`, `probe`).
  - How a card on a shared SPI bus is identified in `storage/src/shared_spi.rs`: the 400 kHz clock, the wake and idle byte counts, the wait limits and the card-switch timing. Only the Sticky uses it. `fw-c3/src/sd_session.rs` has its own copy of the clock and the byte counts for the X3 and X4.

## Workspace

```text
app-core/  app state reducer and Copy message contracts shared by firmware/tools
display/   framebuffer, drawing primitives, EPD controller constants and address math
hal-ext/   MCU-neutral embedded-hal / embedded-hal-async drivers
           (bq27220, cw2017, bm8563, sht40, gt911, lsm6ds3, spi_dma including EpdBus::rst_mut
           and EpdBus::wait_uc_idle_high); no ESP dependency
fw-common/ shared #![no_std] firmware seams (app::run, channels/holders, app_desc,
           log, bench, bench_selftest, pad, upload, catalog, wifi_server,
           board (`BoardCapabilities`, `FrontlightControl`, `DigitalButton`,
           `TouchPollResult`), and `touch-ui`-gated touch_frame / touch_input
           coherent hit-map seams); no heap or ESP dependency
fw-c3/     C3 boot, Embassy executor, task wiring, board-owned peripherals,
           wake/sleep pin handoff (WAKE_PIN_REQUESTS, WAKE_PIN_HANDOFF,
           SYNC_LOANS), and C3 board/EPD probes (touch-ui disabled)
fw-s3/     ESP32-S3 runtime crate in its own Cargo workspace; board-specific
           wiring lives in `fw-s3/src/board/{mod,x4_pro}.rs` and X4 Pro's
           1-bit SDMMC transport lives in `fw-s3/src/sdmmc.rs` behind
           `storage::card::StorageTransport` (panel probe, runtime
           X4ControllerVariant ssd1677/uc8179/uc8279-x4 flush + `.dram2_prev_fb`,
           LEDC frontlight + LIGHTA/B, InterruptExecutor<2> input on FROM_CPU_INTR2
           with I2C Bm8563/Cw2017/Gt911 + HitMap-routed touch and idle-sleep veto,
           one-way Wi-Fi loan/sync, FWUPDX4P.BIN OTA updater, GPIO3 deep sleep;
           omit `-C force-frame-pointers` on Xtensa to preserve stack alignment)
ui/        shared shell rendering plus ui::reading, the reader page-plan seam
           (page bounds, ink measurement, wrapping) used by fw and host tools
proto/     bounded book/storage/text/cache models, ZIP/EPUB/XHTML parser
           pieces, and chip-aware OTA validation (proto::ota)
outline-font/ letters, widths and kerning from a TTF or OTF file, and the shelf
           that holds loaded files. It needs an allocator, so it stays out of
           fw-c3
tools/emulator/ host-side development emulator and scenario runner
tools/cargo.sh  Cargo wrapper on the rust-toolchain.toml pin
tools/cargo-c3.sh C3 target and memory policy for firmware builds/checks
tools/cargo-s3.sh S3 Xtensa toolchain wrapper (tools/setup-s3.sh installs it)
tools/bench/    serial bench harness for hardware timing, storage/cache,
                sleep, soak, and host channel-stress checks
```

## Embassy tasks

```text
app_task
  owns ReaderState
  InputEvent -> DisplayCommand::Render
  settled reading page -> DisplayCommand::StageNext, the render a Next press
  would send
  modes: Home, Library, Reading, Chapters, Sync, Settings

board_io/display task
  owns EpdBus, SD CS, ReaderStore, and Framebuffer
  DisplayCommand::Render -> pure framebuffer render from the current ReaderStore snapshot,
  or straight to the refresh when that frame is already staged
  DisplayCommand::StageNext -> next reading page drawn into the framebuffer
  and the panel's new-frame plane while the reader reads
  StorageCommand::* -> serialized SD/FAT/catalog/cache work on the shared SPI bus
  DisplayCommand::Sleep -> sleep screen full refresh -> EPD controller deep sleep -> PowerEvent::DisplayAsleep
  sends DisplayEvent::Settled (or RefreshFailed) to app_task when render completes

input_task
  polls GPIO3 and ADC ladders
  debounced ADC/power edges -> reader Button actions -> InputEvent
  owns GPIO3 until the deep-sleep path asks for it: a WAKE_PIN_REQUESTS ping
  stops the polling and surrenders the Input over WAKE_PIN_HANDOFF

power_task
  observes activity, browser-keepalive, and display-settled events
  asks display_task to sleep the EPD controller, then enters ESP32-C3 deep sleep
  takes GPIO3 off input_task before arming it as the wake source, so the pin
  has a single owner when it is re-materialised
  last step before sleep, with display_task parked: the X3 holds its panel
  pins (/RST high), and the X4 turns off the input buffer, pulls and output
  driver on its idle panel, SPI and SD pads (unverified on hardware, #459)

board_guard refuse task
  spawned INSTEAD of every task above, and only when the boot-time board probe
  confirms this image is running on the other board (see Board identity guard)
  owns EpdBus and SD CS outright, since no display task exists on this path
  attempts /BOARDID.TXT, reports on serial whether it landed, then parks
  forever; never touches the panel, because a mismatched image cannot drive it
  (see Board identity guard)

wifi_task
  parked until SyncCommand::Start arrives from the Wireless screen
  requests StorageCommand::LoanSyncMemory, receives the dismantled EPUB
  scratch as radio heap, joins Wi-Fi in STA mode, reports SyncEvents to
  app_task, then serves the browser shelf page at the device's LAN address
  sends throttled PowerEvent::BrowserActivity keepalives to power_task on
  shelf/portal HTTP requests and upload chunks so active browser use holds off
  idle sleep without cancelling an explicit power-button sleep
  SyncCommand::Exit (the done press) ends the session with a software reset
```

## Wireless session

The wireless session is one-way and modal because the radio blob needs ~100 KB of
heap this firmware does not have while reading. `fw_c3::sync_mem` owns the
plumbing: the display task dismantles the EPUB scratch into raw regions
(`reader_cache::dismantle_scratch`), and the wifi task donates them to
esp-alloc. dram2 (the boot-loader shadow segment) no longer contributes a
radio-heap share: it holds only the previous-frame framebuffer, packed
against its top, and every byte underneath belongs to the main stack —
`fw-c3/build.rs` raises `_stack_start` over the freed bytes and asserts the
reader's 27 KB deep-call floor. The radio makes do with the scratch
regions alone, sized for the upload workload by the `ControllerConfig` in
`tasks/wifi.rs`; heap slack is logged at join and after each upload so
that budget stays observable. The smaller scratch buffers are reused
directly as TCP socket and HTTP buffers. Once loaned, the reader pipeline cannot come back: leaving
the Wireless screen after the radio ran maps to `SyncCommand::Exit`, which is
a software reset; boot restore then reloads the saved position.

A board can cap the radio's transmit power through
`BoardCapabilities::wifi_max_tx_power`. The reTerminal Sticky asks for 17 dBm,
as Seeed's firmware does, to limit heat near its card slot. The X4 Pro keeps the
radio's default. The cap needs a running radio, so `cap_tx_power` in the S3
`tasks/wifi.rs` applies it after `WifiController::new` and again after every
`set_config`, and logs what the driver reports back. A driver that reports more than
the cap gets its own log line.

Before the loan the display task flushes any coalesced reading position
to durable state, because the session's only exit is the reset; a failed
flush refuses the loan rather than dismantling the scratch over an unsaved
position. The refusal is an answer, not a silence: `SYNC_LOANS` carries
`Result<SyncLoan, SyncError>`, the wifi task reports `SyncError::Storage`
to the Wireless screen and re-parks for the next Start, and Confirm
retries the session (nothing was loaned, so no reset is needed and the
position write is retried first). (An earlier
iteration also exchanged the position with a kosync server here; that
shipped unused and was removed — the session is purely a book server.)

Once joined, the wifi task serves a shelf page at `http://<ip>/<token>`.
The token (`app_core::ShelfToken`) is minted from the hardware RNG for each
session, kept in RAM only, and shown on the Wireless screen as a QR code
with the address in text below it. Every route sits under it. A request
without it gets a 404 before it can open a card session, reach the install
journal, or count as browser activity that holds off sleep. The link is
plain HTTP, so the token keeps out devices that merely share the network,
not one that can read its traffic. `powercut-selftest` builds use a fixed
token, because the campaign script cannot read the screen.

The page lists the catalog, shows real upload progress, and offers per-book
removal. It reads the token from its own address. Routes, all after
`/<token>`: `GET /` serves the page, `GET /list` returns the book
list, `POST /upload?name=` streams raw EPUB
bytes, and `POST /delete?name=` removes a book (card-root entries carry
`root=1`; uploads always land in /BOOKS). A delete names a book's 8.3 alias
as the listing gives it, ending `.EPU`; anything else, and any directory, is
refused before a reclaim record is written. Upload bytes reach the display
task — still the single SD owner — through `fw_common::upload`'s two-buffer
ping-pong (re-exported as `fw_c3::upload`): 4 KB chunks carry loaned buffers one way and the buffers come
back on a return channel once written. The display task holds one
interruptible SD session for the upload phase.

The page also installs the custom font, with `GET /fonts`, `POST /font` and
`POST /font-delete`. `upload_store::font_slot` streams a pack to
`/READER/FONTS/CUSTOM.TMP`, checks its digest and every offset in it, and
renames it to `CUSTOM.NEW`. It then deletes `CUSTOM.FNT` and moves the new
pack to that name. Only a checked pack is ever called `CUSTOM.NEW`, so a power
cut after that point is finished at the next start, and one before it leaves
the old font in place. A font change does not touch the catalog. The reader
picks it up when it restarts. Packs under other names are not listed on the
page or changed by it. `storage::book_build::scan_font_packs` finishes a swap
before it lists the packs. While the card refuses that, the list counts as not
read whole, so a chosen typeface is held and not dropped. If the final rename
fails after `CUSTOM.NEW` is written, `POST /font` answers `202` rather than
failing, and `POST /font-delete` carries a retry token in the same delete
cache as `/delete`.

`POST /firmware` takes an app image. `upload_store::firmware_slot` streams it
to `/READER/FIRMWARE.TMP`, a name the boot-time updater does not look for,
enforces each board's app slot size (`Target.max_bytes`), then reads the image
back and checks the board identity, the chip, the checksum and the SHA-256.
`SyncEvent::FirmwareReady` puts the question on the Wireless screen with the
version the image gives itself, and the server refuses a second image until it
is answered. Install and Not now are ignored until that question's own frame
has finished drawing (including when it waits behind a transfer as a held
restore). On Install the card's writer moves the file to this board's trigger
name at the card root and the session resets, so the updater runs as it does
for a file copied by hand. A power cut inside the move leaves both names on one
chain, and the updater unlinks the staged name before it does anything that
could free the clusters. A card error during serving keeps the shelf session
open so Continue returns to Serving and a re-upload can recover; if arming
fails and rollback cannot confirm the trigger is absent, the reader reports
that the update state is unknown instead of a plain write failure. If arming
succeeds but the exit durability barrier refuses to restart, the reader
preserves the armed state (including across leaving and re-entering Wireless)
and offers a restart retry instead of asking for another upload. A failed
discard produces `SyncError::Storage` and displays "card write failed" while
keeping the shelf session open (it does not report an unknown update state or
offer a restart retry).

The hash shows that a file arrived whole, not who made it. Permission comes
from the session's address and from the person who presses Install.

The list is a text file, `/READER/SHELF.TXT`
(`upload_store::shelf_list`). The display task writes it from the catalog
when it grants the loan, so it carries the Library's titles and has no size
limit. A session then appends one line for each book that lands or goes, and
the page applies the lines in order. `/list` asks the display task for the
file a 4 KB piece at a time and sends its full length first, so a list that
stops part way is a failed request in the browser, not a short list. If the
file cannot be kept true it is removed, and `/list` answers 503. Books in
folders are listed without a remove link, because a delete names a book by
its alias in `/BOOKS` or at the card root.

Reading the list changes nothing. The session clears the catalog and settles
the journals when the first upload or delete arrives, so a session that was
only looked at costs the next boot no scan.

The shelf also answers by name, as `calendula.local`. `proto::mdns` holds the
packets and `fw_common::mdns` the socket, which runs in the 4 KB HTTP buffer
only the setup portal needs, so it takes nothing from the radio heap. Before
the address is drawn the reader asks three times, over three quarters of a
second, whether another device uses the name. If one does, it takes
`calendula-` and the end of its MAC, as in the hotspot's name. It answers
questions about an IPv6 address by saying there is none, so a phone does not
wait for one, and stays quiet when the question lists the answer already. A
send that cannot finish is dropped, because the network stack would otherwise
hold every later reply behind it. The QR code keeps the IP address, because some phones and networks do
not look `.local` names up, and a network that refuses the multicast group
costs the session only its name.

Bytes stream into `/READER/UPLOAD` under an opaque name with no long name,
so nothing enters the library namespace until the file is complete and an
interrupted upload leaves only a scratch file. Installing it is a
same-volume move: directory entries are rewritten and the cluster chain is
left alone, so the book arrives in `/BOOKS` under its real filename as a
VFAT long name (FAT also requires an 8.3 alias, which the driver derives;
the catalog scan accepts `.epu` alongside `.epub` and opens books by that
alias). The card is therefore organizable on a computer. Whatever held the
name is parked in `/READER/ROLLBACK` until the install completes, and
reclaimed only then.

One `/READER/INSTALL.JNL` record describes the whole transaction. It is
written before anything is touched and cleared when everything is done,
never updated in between. It names each file by its 8.3 alias, first
cluster and byte size: a delete from a computer frees the alias and the
whole chain, so a book copied on afterwards can take both, and only the
size tells it from the file recorded. Recovery replays it before the
library is scanned or a cached catalog is trusted, and while an unresolved
record stands it owns the names it describes: further uploads *and*
deletes are refused until it clears. Books uploaded before long-name support are recognized by
their `/READER/LABELS/<stem>.ID` identity sidecar and migrated by the same
transaction rather than duplicated; those sidecars are still read for such
books, but no longer written. Legacy `.SRC` digest sidecars are ignored and
removed with their books; upload digests are recorded in the identity ledger.

The cache root is `/READER`, named for the reader rather than for a board,
since the same firmware runs on more than one vendor's hardware. It was
`/XTEINK` until then, and nothing in the firmware knows that: renaming the
directory from a computer carries the catalog, the caches, the reading
position, the Wi-Fi credentials, the fonts and any unresolved install
journal across together, so the layout has one name and one set of rules
rather than a compatibility path kept alive for cards that have already
moved.

Each shelf or onboarding-portal HTTP request and each streamed upload chunk
sends a throttled (every 30 s) `PowerEvent::BrowserActivity` keepalive to the
power task, resetting the 600 s Wireless idle deadline (and cancelling an
idle-initiated sleep handshake) without overriding an explicit power-button
sleep handshake. A Power button press arriving during an idle-initiated sleep
handshake promotes it to explicit, and an active upload writer coordinates with
the power task before abandoning staged files. Sleep cancellations are retained
by generation in a cancellation history table so an older sleep command cannot
discard or consume a newer generation's cancellation. If idle sleep is cancelled,
pre-flush cancellation checkpoints prevent the display task and SD upload session
from committing to sleep; if cancellation arrives after the panel has powered down,
the display task immediately re-initializes and repaints the active screen (holding
and retrying the restore request non-blockingly if the display command queue is temporarily full).
The SD upload session's lifecycle (`Active`, `Closing`, `Inactive`) coordinates
with `wifi_task` (`ensure_upload_session`), ensuring that newly arriving requests
never execute against a session committed to teardown and instead wait for a
fresh upload session. Once an upload writer has timed out waiting for cancellation
and abandoned its staged file, it signals an upload interrupt even if sleep was
subsequently cancelled, notifying the in-flight HTTP request to abort and reclaim
the pipeline rather than hanging indefinitely.
Power/idle sleep and the done press abandon an active writer (the scratch
file's FAT chain is reclaimed, the shelf untouched), close the SD session,
and only then sleep or reset; the done press waits for the stop
acknowledgement so the reset never races an open FAT writer. The boot
rescan then surfaces the new books.

Station credentials come from `/READER/WIFI.BIN` (written by the
onboarding portal below), falling back to compile-time `option_env!`
values (`CALENDULA_WIFI_SSID`/`CALENDULA_WIFI_PASS`) for dev builds.
At boot the display task reads WIFI.BIN once and reports the saved
network's name as `SyncEvent::NetworkSaved`, so the Wireless screen can
show which network is saved and offer connect/forget honestly instead of
guessing from build flags. Forget is a two-press flow (the browse key
arms it, Confirm deletes WIFI.BIN via
`StorageCommand::ForgetWifiCredentials`) and is only reachable while the
radio is untouched; it drops the screen back to the set-up offer — the
recovery path for a wrong password or a changed router that used to
require editing the card on a computer.

With no credentials anywhere, starting a session raises the onboarding portal
instead: a WPA2 hotspot (`CALENDULA-XXXXXX`, the last six hex digits of this
device's MAC, so the name on screen picks out one entry in a Wi-Fi list. Two
devices whose addresses come from one IEEE allocation block cannot share it;
between blocks it discriminates rather than guarantees)
at 192.168.4.1 with a captive DHCP
server, a DNS catch-all (every name resolves to the portal, which makes
phones raise their sign-in sheet unprompted), and a credential form on
port 80. The hotspot's WPA2 PSK is minted per session from the hardware
RNG when the portal starts — the form's plaintext POST is at least
encrypted over RF, and because the PSK exists only in that session's
RAM, nothing secret lives in the repo or is extractable from a release
binary. It rides `SyncEvent::PortalUp` to the Wireless screen, which
encodes the join QR at render time (`ui/src/join_qr.rs`, Nayuki's
no-heap qrcodegen) and prints the password beside it for phones that
cannot scan; the display is the PSK's only channel (supporting both
QR scanning and manual password entry), so the on-screen credentials
and beacon cannot drift. Submitted form fields must all decode successfully
within their UTF-8 byte budgets (32 for each network name, 64 for the password). Invalid or missing
fields return the form without saving; an explicitly empty password remains
valid for an open network. Both firmware targets sort the bounded scan results
in place by descending RSSI, without stable-sort scratch, before deduplicating
by SSID. Equal-strength entries have no required relative order. A valid typed
network name takes precedence over
the dropdown, which is read only when the typed name is blank. This validation lives in `WifiCredentials::from_portal_form`
under host tests. Submitted credentials travel to the display
task as a `StoreWifiCredentials` Copy message, land in WIFI.BIN, and the
next session joins as a station. `proto::captive` holds the sans-IO
DHCP/DNS/HTTP codecs under host tests; the wifi task only owns sockets.

The same hotspot can carry books. `SyncCommand::StartHotspot`, from the
Wireless screen's hotspot key, raises it whether or not a network is saved,
keeps WPA2 and the per-session PSK, and runs the shelf server on it instead
of the credential form. The network list is not scanned, so its 4 KB buffer
holds the DHCP and DNS sockets instead. The screen shows the join code until
the DHCP server confirms a device's address, then the shelf's own code.
A sign-in sheet cannot choose files, so requests without the token get a note
that points at the reader's screen. The note does not hold the address: the
catch-all DNS makes the reader answer for every site, and a page already open
on the phone could read it. An iPhone drops the network if the
sheet closes before the phone's check succeeds, so the reader passes the check
once the sheet has loaded the note.

Embassy is used for cooperative waits: ADC retry delays, button polling, SPI DMA
transfers, BUSY waits, and sleep windows all yield instead of spinning. The real
battery win comes after display settle: the power task asks the display task to
draw a visible sleep screen, power down the EPD controller, then move the ESP32-C3 into
deep sleep. The power button also requests this same sleep path instead of being
treated as ordinary navigation input.

Input/render backpressure is intentionally coalesced. The app keeps at most one
display render in flight. While the display is refreshing, new button events
still update `ReaderState`, but they set a single pending-render flag instead of
queuing stale framebuffer renders. When `DisplayEvent::Settled` or
`RefreshFailed` arrives, the app renders the latest state once. Once a reading
page has settled with nothing in flight, the app also offers the display task the
render a Next press would send, so the page can be staged before the press (see
"Staging the next page").

Storage is also explicit. Files/Home/Reading transitions enqueue
`StorageCommand`s after the visible render settles; render commands never scan
FAT, open EPUBs, build caches, or write progress. Open/extend requests whose
page already sits inside the loaded section window are answered from RAM without
an SD session or a redundant display render, and reading-progress writes are coalesced (at most one
alternating STATEA/STATEB generation per 15 s, flushed before display
sleep, with sleep deferred if the flush fails). The board I/O task is still
the single SPI owner, so display refresh and SD transactions cannot overlap, but
the user-facing view is always drawn from the latest already-owned snapshot.
SD/FAT access goes through an SD session: the board I/O task deselects the
display, clocks the bus down for the card (400 kHz identification with wake
clocks, then 25 MHz data), opens the FAT root, performs one storage action,
clocks two idle bytes with both chip selects high so the card can go idle, and
restores the panel's display SPI clock before returning to EPD work. The card stays powered
between sessions while the device is awake, so only the first session runs the
full CMD0/ACMD41 init; later ones reuse the remembered card type and skip the
handshake, falling back to a cold init if a reused session cannot open the
volume. Deep sleep resets the chip and clears that state.

## Idle light sleep (RTOS idle hook)

On the X3, `--features device-x3` now enables RTOS idle-hook light sleep by
default, replacing esp-rtos's idle `wfi`. For troubleshooting and A/B power
measurements, add `no-light-sleep` to the X3 features to restore `wfi`.
Cargo's `--no-default-features` disables serial telemetry but **does not**
disable X3 light sleep. On the X4 the default remains `wfi`; `light-sleep`
can still be explicitly enabled there but has no physical X4 verification.
Light sleep is independent of the existing terminal deep-sleep handshake in
`fw_c3::tasks::power`: the hook resumes execution in place, while deep sleep
always reboots after a Power-button wake.

The idle hook only runs when no RTOS task is ready. A boot-time Display/Input
hold prevents sleep before those tasks reach their first wait. Each task
releases its hold only while parked for commands or buttons. Extra RAII
inhibitors cover an SD card session, upload, X3 gauge I2C read, and the Wi-Fi
session (which ends in reset). A critical-section recheck of both holds and
inhibitors, plus pending CPU interrupts, precedes the sleep instruction.
The count saturates rather than wrapping to zero under a live guard.

The hook reads the remaining TIMG0 alarm time and declines a sleep shorter
than 2 ms. RTC timer and GPIO-low button signals (GPIO1/2/3) end sleep;
USB D+ (GPIO19) wakes for host enumeration, while continuing SOF traffic
holds the device awake. ADC ladder buttons that do not pull their pins low
are found by the input poll every 15 ms, including after extended idle.
A button already low at the pre-sleep check signals input only on a new
assertion, avoiding a busy loop on held buttons; USB D+ does not signal input.
The hook restores pin input/interrupt settings and clears its latched
GPIO status on wake.

The input task powers the SAR ADC's analog front end only around each sampling
burst. esp-hal's `Adc::new` leaves `APB_SARADC.CTRL.XPD_SAR_FORCE` forced on,
so the task forces it off when it starts. Each burst is power on, a 10 us
settle, the conversions and power off, so the front end is off through every
light sleep. A Wi-Fi session hands it to the hardware state machine instead,
so the radio's own use of the SAR is not blocked. The task spins for each
conversion, which takes less time than a timer round trip, and gives up after
500 us. If a ladder read times out, that ladder skips the poll and keeps its
debounce state, so a stall neither presses nor releases a key. The X4's five
battery conversions share one burst, and if one times out the task keeps the
last battery sample. esp-hal 1.1.1 refuses every other channel until a stalled
conversion's result is read, so the next conversion first starts the stalled
one again and reads it out, dropping the value.

Light sleep pauses the SYSTIMER backing `embassy_time::Instant` and the TIMG0
RTOS alarm. After waking, the hook measures RTC elapsed microseconds, advances
SYSTIMER by the portion it missed, and fires TIMG0's alarm so all Embassy
deadlines (including the deep-sleep leash) stay on wall-clock time. This is
adapted from Marigold PR #34 and includes that implementation's ESP32-C3 RTC
latch and esp-hal 1.1.1 SYSTIMER high-word workarounds. These register writes
and shared RTC access were validated on X3 hardware. The X3 needs all three
power-domain holds (XTAL, RTC regulator and memory) and 1.30 V sleep bias;
removing any of the three holds caused a freeze or reboot in ablation tests.
Four `light-sleep-trial-*` features each add one of upstream's analog
power-downs to this config, for A/B measurement on the X3 (#457). The
exception is `light-sleep-trial-pd-cur`. esp-hal requires bias-sleep with it,
so it turns `light-sleep-trial-bias-sleep` on too, and its result belongs to
the pair. None has run on hardware and none may ship. `fw-c3/Cargo.toml`
describes each one.

**X3 hardware verification:** the X3 completed button, storage, Wi-Fi upload,
USB reconnect, deep-sleep/wake, and timebase checks. Across 149.9 s elapsed,
firmware recorded 131.7 s spent in 8,311 light sleeps (~88% residency) and
~0.06% timer drift. A 500-turn untethered A/B bench run showed an indicative
lower gauge-reported drain with light sleep; its 1 mAh gauge resolution does
not support a precise current-saving claim. Build the untethered X3 version
with `--no-default-features --features device-x3`, and compare against
`--no-default-features --features device-x3,no-light-sleep`. This opt-out
makes the previously light-sleep-free X3 control build reproducible.
An X4 compile is not physical X4 verification.

## Board identity guard

Geometry is a compile-time choice (see Display model below), so an X3 image and
an X4 image are different binaries for the same ESP32-C3. Nothing in the boot
chain separates them: the image header's chip id catches an ESP32-S3 image but
not a sibling-board one, so a wrong-board flash boots and then drives the wrong
panel controller at the wrong geometry. `proto::ota` already refuses a
wrong-board *update* by comparing descriptor identities; the guard closes the
same hole on an initial flash.

```text
esp_hal::init
  -> deep-sleep wake?  yes: skip everything below, boot on
  -> fw_c3::board_probe::fingerprint(I2C0, sda GPIO20, scl GPIO0)
       two read-only address sweeps for the X3-only I2C parts
       (BQ27220 0x55, DS3231 0x68, QMI8658 0x6B/0x6A); the X4 has none
       both pins handed back as inputs before anything else claims them
  -> BoardVerdict::{X3Confirmed, X4Confirmed, Inconclusive}
  -> fw_c3::board_guard::evaluate(verdict, PROJECT_NAME)
       compares against proto::ota::identity_board(this image's identity)
  -> Some(mismatch): spawn ONLY fw_c3::board_guard::refuse and halt
     None:           normal bring-up
```

Rules that make the guard safer than the failure it replaces:

- **Only a confirmed mismatch refuses.** X3 needs at least two of the *same*
  peripherals answering in both passes — the intersection of the two masks, not
  two independent counts, so that two different pairs of spurious ACKs
  (`0b011` then `0b110`) cannot add up to a board. X4 needs a clean, unfaulted
  nothing in both. Passes that disagree, a single stray ACK, or a bus that timed
  out rather than answering are all `Inconclusive` and boot normally — a flaky
  probe must never brick a correctly flashed device. The truth table, including
  the disagreeing-pairs case, is pinned by const assertions in `board_probe`.
- **The message never depends on the panel.** A mismatched image has the wrong
  controller driver compiled in, so the refusal *attempts* `/BOARDID.TXT` — the
  detected board, the firmware's board, and the release asset to flash instead —
  and never touches the panel. The card is the channel a user without a serial
  cable can reach, not a guaranteed one: `write_diagnostic` reports whether
  every write and the close landed, and an absent, full, or unreadable card
  leaves no file. The refusal is therefore *always* emitted on serial first
  (`board: REFUSING TO BOOT …`, then the card's outcome as one of
  `board: wrote /BOARDID.TXT`, `could not write`, or `no SD card for
  diagnostic`), so the two channels together degrade rather than fail. An
  on-screen version
  was built and then removed on the evidence: measured on an X3 running the X4
  build, `init_panel` fails with `Busy(TimedOut)` after 15 s and draws nothing,
  because the two controllers read BUSY in opposite senses and the SSD1677
  driver's wait for a falling edge never fires. It was a quarter-minute stall
  and a framebuffer render in exchange for a blank screen. Worth restoring only
  for a future board pair that shares a controller.
- **The wake path pays nothing.** A deep-sleep wake skips the probe and the
  guard outright: it is the same power-on continuing, the board cannot have
  changed, and the boot that armed the sleep already passed. Only a cold boot
  probes — which is every boot that follows a flash, since flashing ends in a
  reset rather than a wake. No cached verdict is involved, so there is no
  stored state a halt decision could rest on.
- **It halts rather than resets.** A boot loop looks identical to a dead device
  and would rewrite the diagnostic endlessly. The recovery combo (Back + Up)
  still runs before the guard, so the slot-0 anchor remains reachable.
- **C3 only.** The probe pins are the battery divider and U0RXD on the ESP32-C3
  but native USB D+ and a strapping pin on an ESP32-S3, so the pin-touching half
  of `board_probe` is compiled out off RISC-V rather than guarded at runtime.

The clean-absence half of that rule has been exercised on hardware too, by
substitution rather than by an X4: an X3 running a build whose probe table
points at unpopulated addresses answers `found=0b0/0b0 fault=false/false ->
X4Confirmed` in 5 ms, and then refuses in the *other* direction ("detected
Xteink X4, firmware built for Xteink X3", naming `firmware-x4.bin`). So the
found-nothing branch, the absence of phantom ACKs on a bare address set, and
both directions of the mismatch message are all covered. What no X3 can cover
is the X4's GPIO0 battery divider under the probe's open-drain pull-up; if that
misbehaves it yields a faulted pass, which is `Inconclusive` and a normal boot.

Measured on an X3 (2026-08-06): the probe answers `X3Confirmed` with all three
parts found in both passes (`found=0b111/0b111`) in **6 ms**, and costs **+9 ms**
to the pre-task boot stage — `display: started` moves 816 → 825 ms — of which
6 ms is the probe and the rest its two always-on log lines. Boot-to-first-paint
lands at 3001–3075 ms across repeat boots of the same image, a spread wider than
the change itself, so the added cost is not visible in first paint. The BQ27220
reads normally afterward (`input: battery seeded (4309 mV, 99%)`), confirming
the probe leaves the gauge and the pins as it found them.

A single unified X3/X4 binary would remove the problem instead of guarding it,
and is deliberately not the answer here: statically sized framebuffers would
have to be sized for the larger panel, costing the X4 ~8.5 KB of main stack
against a 27 KB floor, and the byte-run rasterizer and portrait glyph transpose
are both specialized against constant dimensions.

## Display model

`display::fb::Framebuffer` is the source of truth. White is bit `1`, black is
bit `0`, row-major.

Geometry and fast-refresh timing depend on the board:

- **X4**: SSD1677, 100-byte rows, ~421 ms fast waveform.
- **X3**: UC8253, 99-byte rows, ~379 ms fast waveform with reference CDI interval configuration (0x29).

### Which controller is on the bus

The board is a compile-time choice; the controller on it is not entirely. Newer
production runs of both devices swap the panel controller for an UltraChip
sibling that shares the UC81xx KW-mode command set — the X3's UC8253 for a
UC8279d, the X4's SSD1677 for a UC8179 — behind identical glass, pinout and
packaging. Nothing outside the device says which one a unit carries.

So boot asks the silicon. Before SPI2 is configured, `fw_c3::main` bit-bangs a
VER (`0x70`) / FLG (`0x71`) read on the panel's own pins through
`fw_c3::epd_probe` (and `fw_s3::main` does the equivalent X4 Pro probe through
`fw_s3::epd_probe` with `fw_common::pad::ReconciledOutput`); only a UC81xx returns
a structured version block. `display::epd::probe` is sans-IO and the only part
with host tests, since no sibling hardware exists to bench (plus
`resolve_x4_controller` / `X4ControllerVariant` for X4-family builds and
`display::epd::{uc8179, uc8279_x4}` for the X4 Pro's UltraChip controllers).
It turns the bytes into a verdict under three rules that a datasheet reading
would not produce:

1. **Two passes that agree**, never one read. A floating bus can produce one
   plausible answer, not the same non-trivial answer twice. A single stray
   match is `Inconclusive`.
2. **FLG must be driven** — not `0x00`, not `0xFF`, and `BUSY_N` set.
3. **The MTP dump rescues a blank VER.** Field UC8279d units answer VER with
   `FF FF FF FF FF`, which rule 2 rejects; the RMTP (`0xA2`) dump is the
   positive evidence that recovers them, in either of two shapes: it opens
   with the `0xA5` refresh-enable key (a programmed MTP), or it is
   non-uniform and a second read reproduces it byte for byte (the blank MTP
   these modules ship with: zeros plus a LUT version stamp at `0x01A`, no
   key, but a driven readback; FreeInk `3c74ea8`). The second read is taken
   only when the first dump is keyless and non-uniform.

Rule 3 is the load-bearing one, and the bench says so. A shipping UC8253 X3
answers the probe with `VER = FF FF FF FF FF` and a genuinely driven
`FLG = 0x13` — byte for byte the field UC8279d signature, clearing every gate
except the last. Its MTP reads a uniform `FF`: no key, and a uniform dump is a
floating line that earns no second read and would not count if it got one.
That is the only thing that keeps it on the UC8253 driver. Neither shape is
belt-and-braces; loosen either and this firmware misidentifies the installed
base.

The read never gates on BUSY: which controller is present is the unknown, so
its BUSY polarity is too (SSD1677 active-high, UC8253 two-phase and idle-high).
A flat post-reset delay covers either. The OEM's NVS `hw_calib/screenType` is
*not* consulted — a full-flash from another unit overwrites that namespace, so
it can name the wrong panel; the live bus is ground truth.

`fw_c3::display_flush` stores the verdict in an `AtomicU8` and routes `init_panel`,
`flush`, `prestage_previous` and `sleep_panel` through it. Only the default
backends exist in `fw-c3` today, so a confirmed sibling still runs them; the UC8179
and UC8279 backends plug into that dispatch when they land. On `fw-s3`,
`fw_s3::display_flush::Epd` carries the probed `X4ControllerVariant` directly and
dispatches `init_panel`, `flush`, `prestage_frame`, and `sleep_panel` at runtime
between `display::epd::ssd1677` (`Ssd1677`, 20 MHz SPI, active-high BUSY),
`display::epd::uc8279_x4` and `display::epd::uc8179` (`Uc8279X4` and `Uc8179`,
both 16 MHz SPI, idle-high BUSY). The two UltraChip parts share opcodes and one
step executor, but not registers, step order or row layout: the UC8279 pads 120
gates and then scans forward, the UC8179 scans rows in reverse and pads after.
On the UC8179, `FastClean` is a clearing refresh from the target's complement,
where the UC8279 runs it as a fast update. The UC8179 sequence matches the
reference driver's recorded trace and has not run on a UC8179 unit.
`fw_s3::epd_probe::active_driver_token` logs the matching driver token to
`READER/PROBE.TXT`.

The reTerminal Sticky has a question of its own, SSD1677 or SSD2677, and
`display::epd::sticky` answers it apart from the probe above. An SSD2677 has to
answer `0x70` with `0x07` and idle with `BUSY` high. An SSD1677 has to hold
`BUSY` low and return chip ID `01` in its status byte (`0x2F`). Two passes must
agree. If they name no controller, boot tries two more. After that the panel gets
no commands beyond the probe's reads.
`display::epd::ssd2677` holds that controller's protocol, whose `PanelState`
decides when a refresh needs a new init or has to be a full one. `Ssd1677State`
in `display::epd::sticky` does the same for that controller. One unit read
`FF FF FF`, `BUSY` low and `01`, and has drawn as an SSD1677. The `ssd2677`
module has not run on a Sticky.

A live probe costs ~70 ms on the X4 and ~200 ms on the X3, whose UC8279d is not
bench-proven to answer the short reset pulse and so retries a missed screening
pass at the vendor's 50 ms identification timing. The X3 also pays a second
vendor-timing pulse for its confirming pass, because a UC8253 presents the
blank-VER shape and that shape has to be settled by an MTP read taken on a bus
the part could actually have answered. It answers a question about
soldered hardware, so the scope of one probe is one *power cycle*, not one
boot: `fw_c3::probe_cache` retains the result in RTC fast RAM beside
`sleep_marker`'s, and a deep-sleep wake, an OTA reset, or a crash reboot reuses
it and pays nothing. The cache magic carries a generation byte that is bumped
when the layout changes *or* when the matcher's rules would reach a different
verdict from the same bytes, because an OTA is a reset and would otherwise
inherit a verdict the new rules disown.

RTC RAM is the store precisely because it is volatile. Flash, NVS and the SD
card all survive being copied onto another unit — the failure mode that makes
the OEM's `hw_calib/screenType` untrustworthy — so a verdict cached there can
outlive the hardware it describes. This one cannot: it is zeroed on first
power-on, which is also the earliest moment the panel could have changed. A
magic word and a rejected-on-unknown verdict byte keep brownout garbage from
decoding as a cache.

The section is 64 bytes with `sleep_marker` sitting in the middle of the
probe cache's two statics, which is how retention across deep sleep is
witnessed rather than assumed: a wake that renders as one quick flicker
instead of a multi-flash full refresh means `SLEEP_IMAGE` came back holding
what the sleep handshake wrote, and the bytes on either side of it cannot have
been treated differently. *Bench note:* a software reset now reuses the
verdict; re-running the probe takes a power cycle, and `main` logs which path
it took.

The verdict, the raw VER/FLG bytes and the MTP header are written to
`/READER/PROBE.TXT` on every boot, so a locked unit with no serial console is
still diagnosable.

The full refresh (the only mode that reliably clears unknown pixels) and normal
page turns differ by controller:

- **X4 (SSD1677)**: The first refresh writes the current frame to both BW and
  RED RAM, then runs the multi-flash full waveform (~3.5 s). Normal turns write
  the current frame to BW RAM with the retained previous frame in RED RAM, then
  trigger the fast waveform (~421 ms). A turn to a staged page (see below)
  starts the waveform without drawing or writing anything first.

  That fast waveform is the panel's own display-mode-2 set from OTP, and OTP
  has only one: the same 21 frames at 50 Hz at every temperature (3 frames, a
  16-frame main phase, 1 and 1). The full refresh's OTP sets, by contrast, run
  176 frames above 20 C, 232 above 15 C and 331 above 10 C, because the ink
  moves faster when warm. The controller's datasheet has no way to read a LUT
  back, but the SSD1677 answers an undocumented `0x33` with its LUT register,
  which is how the page-turn set was copied into `display::epd::FAST_LUT`. A
  warm panel turns pages from that copy with a shorter main phase instead
  (`quick_turn_frames`): 10 frames above 20 C (300 ms) and 13 above 15 C
  (360 ms). Colder panels, or a temperature that could not be read, keep the
  OTP waveform. The copy changes only the main phase, so black to white and
  white to black stay equal and opposite, and the voltages and the other two
  pixel classes are the panel's own. In a blind comparison on an X4 at
  22.5 C, main phases from 8 to 16 frames looked the same.

  The temperature comes from the controller's own sensor, read once at boot
  (`fw_c3::panel_temp`) before the display SPI bus is built: the controller
  answers reads on its data line, which the board wires to MOSI, so the read
  releases that pin and clocks the reply in by hand at 1 MHz. Deep sleep ends in a
  reboot, so every wake reads it again.
- **X3 (UC8253)**: The full plan scrubs both DTM1 and DTM2 to white using the
  absolute `HALF` waveform bank, pauses for the 200 ms inter-refresh settle,
  then loads the deep `FULL` waveform bank, writes the current frame to DTM2
  (against the white DTM1 baseline), and runs the target refresh. The two-phase
  sequence provides clean white erasure followed by bipolar agitation (`WW_FULL`),
  thoroughly eliminating faint ghosting from preceding fast page turns while
  maintaining DC balance with reference CDI timing (`0x29` / `0xA9`). Normal
  turns write the current frame to DTM2; the previous frame is only written to
  DTM1 if it was not already staged. Full and PowerDown retain an explicit
  DTM1 write from the displayed frame after the final refresh. Two independent
  X3 hardware reports on Free-Ink/freeink-sdk#220 also show Fast/Half refreshes
  keep DTM1 synchronized without a subsequent software write (roughly 26 ms
  saved per Fast turn in one report). The X3 flush backend therefore marks
  every successful full-frame refresh as synchronized and skips the redundant
  post-render prestage. This is observed behavior at the fixed 0x29/0xA9
  settings, **not** a proven R50h N2OCP bit definition: the published UC8253c
  datasheet instead describes bit 3 as part of CDI. Further X3 regression
  testing remains required for this firmware's particular waveform sequence.

`RefreshMode::FastClean` sits between those — a one-flicker clean:

- **X4 (SSD1677)**: Runs display-mode-1 with the temperature register forced to
  90 °C, selecting the hotter OTP LUT (~1.5 s, small contrast cost). The sensed
  temperature is restored afterward.
- **X3 (UC8253)**: Uploads the firmware-defined `HALF` LUT bank in absolute CDI
  mode — a similar short clean without temperature overrides.

The X3's clean plans also owe the panel 200 ms of quiet before its RAM is
written again. Nothing in the plan follows that interval, so it rides on
`FlushPlan::settle_after_ms` instead of being the flush's last step, and the
caller holds it: the display task reports the frame, waits, and only then
permits the next RAM write. The now-skipped X3 prestage does not eliminate
this guard; a subsequent StageNext or other RAM write still owes the interval.
The gap is unchanged, only which side of `DisplayEvent::Settled` it falls on,
and that takes it off press-to-settled
on every view change, wake and menu step. A plan is therefore not finished when
its steps are, and a caller that drops the interval rather than deferring it is
the one way to get this wrong: the emulator's panel model refuses a RAM write
while an unheld settle stands, and in firmware the returned `PanelSettle` is a
bound variable, so deleting the wait fails the build. Neither guard reaches the
other's call site.

Waking from the sleep screen and view/context changes avoid the deep full
waveform when the panel's contents are known, but still need a clean pass to
clear old pixels:

- A view or book change, a Library actions-sheet transition, a change of type
  settings, image mode, or orientation always takes `RefreshMode::FastClean`.
  So does the first page after a Reading loading plate, even though the plate
  shares that page's view and book. Normal page turns and small movements in
  the same view remain `Fast`. The fast-refresh counter schedules periodic
  cleans only for `FullEveryTen` (every eight fast turns).
- The first paint after a successful sleep-screen wake takes `FastClean` rather
  than a differential `Fast`, which could leave the sleep image ghosted over
  the page. `FullOnWake` keeps the deep `Full` waveform, as do cold boots and
  failed sleep-frame flushes with unknown panel contents.
- The existing 30-bit sleep-screen digest in `sleep_marker` and
  `hold_woken_sleep_frame` check remain for diagnostics and retention-word
  compatibility. A matching digest does not waive the wake clean, and the S3
  no longer needs to prestage the old frame just to wake.

`RefreshPolicy` in Settings: `FastOnly`, `FullOnWake` (default), or
`FullEveryTen` (legacy name — actually every eight fast refreshes).

`display::epd` contains transform constants validated during bring-up:

- **X4 (SSD1677)**: `MIRROR_X = true`, `MIRROR_Y = false`, and `REVERSE_BITS = true`.
  (`MIRROR_Y = true` was tested and rejected because it made glyphs vertically
  mirrored/upside down.)
- **X3 (UC8253)**: `MIRROR_X = true`, `MIRROR_Y = true`, and `REVERSE_BITS = true`.

The logical framebuffer API stays upright; firmware and host tools remap
bytes/bits before panel-RAM writes, fixing the observed byte and bit order
without leaking hardware orientation into rendering.

Physical orientation is an app/layout concern, not a hardware streaming concern.
The current readable build places logical top on the physical button side. The
reader state already carries a complete orientation enum:

```rust
enum DisplayOrientation {
    LandscapeButtonsBottom,
    LandscapeButtonsTop,
    PortraitButtonsLeft,
    PortraitButtonsRight,
}
```

Default reader mode is `PortraitButtonsLeft`, but the low-level display
transform above should stay fixed unless corruption returns.

Addressing handles the hardware specifics of each controller:

- **X4 (SSD1677)**:
  - SPI mode 0, 20 MHz (the write-mode datasheet maximum; the OpenX4 SDK's 40 MHz worked only on margin).
  - BUSY is active high.
  - X window is pixel-addressed, `0..799`.
  - Y gate scan is reversed, so the full Y window is `479..0`.
- **X3 (UC8253)**:
  - SPI mode 0, 20 MHz.
  - BUSY is active low.
  - Streams 792×528 visible pixels in direct row order; the controller is
    configured for 792×600 gates (extra gates fall outside the panel).

### The Sticky's power latch and pads

The reTerminal Sticky (`--no-default-features --features sticky`) keeps its
own power on through a D flip-flop. GPIO45 (hold) is its data and GPIO46 (lock) its
clock. A rise of the lock copies the hold to the output, which keeps the board on
while it is high, and otherwise the output does not change. So the hold has to be
high before the lock rises, and the lock must not rise while the hold is low. A
software reset drops both pads and is still safe, because a low lock keeps the
output as it is. This comes from Seeed's schematic. Nobody has run the board on
battery with this firmware yet.

`board::early_boot` drives the hold, then the lock. After them it sets every rail,
the charger enable, the touch reset, and the unused microphone and buzzer pads to a
level (`BOOT_PADS` in `fw-s3/src/board/sticky/pads.rs`). The touch rail starts off,
and the input task turns it on later.

An earlier run can leave those pads held, and a held pad ignores its driver.
`Output::new` in esp-hal lifts a hold while the driver is still off, so
`sticky::pads` works on the registers. It puts the level behind the hold and
turns the driver on, and only then lifts the hold. A `bench-selftest` build
checks this on every power-on. It holds the pads, resets once, and logs what the
next boot inherited.

Its SSD1677 shows reading text with one gray level, like the X4 Pro's UC8279, with
the tables in `display/src/epd/ssd1677_text.rs`. An SSD2677 has no such table, so
those units keep 1-bit text. The board logs over UART0 because its USB port is a
UART bridge.

The motion sensor (LSM6DS3TR-C, I2C1) keeps its supply in deep sleep, and only a
loss of power resets it. Nothing here uses it, so `InputHardware::init` turns it
off at every boot and logs what it found as `s3-imu:`. Its interrupt pin (GPIO7)
rests at ground by default, against a 10K pull-up to that same supply.
`lsm6ds3::power_down` makes the pin active low and open drain, so it lets go of the
line. The gauge's alert output shares it.

### The Sticky's touch controller

The GT911 has I2C0 to itself (GPIO2, GPIO3), away from the gauge, clock and
SHT40 on I2C1. It also has its own rail (GPIO42), reset (GPIO41) and interrupt
line (GPIO21). `sticky::touch` owns all of it inside the input task.

The controller needs about half a second of waits to start.
`fw_common::sticky_touch::TouchBringUp` hands out those steps one at a time as
the input task polls, so the keys work meanwhile. The interrupt line's level as
reset rises picks the I2C address, 0x5D or 0x14. The firmware then looks at both.
It logs the address, the product ID, the firmware version and the coordinate
range from the chip. If three resets find no controller, the board cuts the rail,
logs that only the keys work, and tries again every 30 seconds. A chip with
another product ID than "911", which Seeed's firmware also requires, counts as no
controller. The firmware clears the status register of the chip that it found,
because a frame from before the reset would read as a finger.

`RunningTouch` in the same module decides what each read of a running controller
means. The input task restarts the controller from a cold rail after ten failed
reads in a row, or at once when a line of the idle bus is low. The bus pull-ups
are on the touch rail, so a low line means that the rail is off, and each read on
such a bus could block the processor for 50 ms while esp-hal tries to free it. A
restarted controller never reports the lift of a finger that was down before, so
the first result after a start is a lift, which frees the recognizer for the next
tap.

`poll_touch` keeps the four results of the shared `TouchPollResult` apart. A poll
with no new report is `NoReport`, an explicit report of zero contacts is a
`Sample` without a point. A bus error, an impossible contact count or a point far
outside the coordinate range is `TransportError`, which cancels the contact. A
report with a new track ID but no lift between counts as two contacts, because one
finger left and another landed between two reads. `fw_common::contact_track` makes
that check for the X4 Pro as well. While the controller starts, the
result is `Unavailable`. Gestures, hit maps and the sleep veto are the shared
ones that the X4 Pro uses.

A contact on the glass vetoes the idle sleep, on this board and on the X4 Pro.
`TouchPollController` ends that veto after 8 seconds without a move of more than
the tap drift, and after a minute even if the contact keeps moving. Reports of
several contacts never count as moves. The finger then stays suppressed until it
lifts. A reader face down in a bag therefore still goes to sleep.

`fw_common::sticky_touch::map_touch_point` turns a raw point into what the reader
sees, and its host tests compare that with the display's own `FbFrame` maps for
every point in all four orientations. On this board raw X runs along the short
side and raw Y along the long side:

| | From raw (480 x 800) |
|---|---|
| Panel buffer | `x = raw_y`, `y = 479 - raw_x` |
| `LandscapeButtonsBottom` | `x = raw_y`, `y = raw_x` |
| `LandscapeButtonsTop` | `x = 799 - raw_y`, `y = 479 - raw_x` |
| Both portrait holds | `x = raw_x`, `y = 799 - raw_y` |

Settings cannot select `PortraitButtonsRight`, which draws through the same frame
as `PortraitButtonsLeft`. On a unit with the SSD2677 panel the table is right only
if `ssd2677::fill_chunk` puts the buffer the same way up as the SSD1677 path does,
and no such unit has run this firmware.

A controller that reports another range has its points scaled to 480 x 800 first,
and the log warns about the range. The mapping comes from two other Sticky drivers
and from this board's own write direction. The owner checked it by hand on a
release build of b674ec26, in `PortraitButtonsLeft` on USB power. The four corners,
the edge midpoints, four swipes, the footer, Back, a list row, page turns by tap
and swipe, and a center tap all did the right thing, without an error or a contact
that nobody made. On a release build of 6d0fde76 the owner turned pages in portrait
and in both landscape holds, and each of the 44 logged swipes turned one page.

A `serial-log` build writes `s3-touch:` lines after it has sent the action, since
a print blocks. A contact gets one line when it starts and one for its gesture
with the action. It gets a last line when the controller reports the lift, or when
a failed read cancels it. A second finger also gets a line. The X4 Pro only logs
the actions and the second finger.

`tools/build-release.sh sticky` leaves `serial-log` off, so a release image has
none of these lines and no `bench:` or refresh lines. The Sticky prints on a UART,
which waits for every byte whether or not anybody listens. A swipe that turned a
page used to print about 1,070 bytes, or 93 ms at 115200 baud. Boot identity,
errors and lines about opening a book stay.

GPIO3 is also a strap. The chip reads it at a reset only when the
`STRAP_JTAG_SEL` fuse is set. The boot log prints the fuse and the level it read.

### How the S3 boards enter deep sleep

`fw_s3::tasks::power` runs the same steps on the X4 Pro and the Sticky once the
panel is asleep. It borrows the wake key from the input task and waits until the
key has read released for 60 ms (`app_core::WakeKeyGate`), because the key wakes
the chip by its level and a bouncing contact would do so at once. A press during
that wait cancels a sleep that the idle timeout started. After an explicit request
the press is the request, so the sleep goes on when it ends. The input task then
answers a fence with one last poll and uses no bus until it gets the key back, so
the sleep cannot cut an I2C transfer short. The key is read once more after that. If
it is down again, an idle sleep is canceled, and an explicit one gives the key back
and starts over from the loan.

A wake is a reset, and the bootloader starts the other slot if the running one was
not marked valid. The other slot can hold stock firmware, which does not lift the
pad holds that a sleep leaves. So the reader stays awake, and logs that once, while
the running slot is still on trial in `otadata`, or if the boot could not read
`otadata`. Erased `otadata`, as after a flash over USB, has no trial.

### The Sticky's deep sleep

The idle timeout and a hold of the OK key both end in deep sleep, and the OK key
wakes the chip through ext1. `prepare_deep_sleep` asks for that wake first, since
the request is the only step that can fail and return. esp-hal arms the key later,
inside `sleep_deep`, when the rails are off already. From there it sleeps or
panics, and the panic handler resets into `pads::reconcile`, which turns the rails
on again. After the request, `sticky::pads` walks
`fw_common::sticky_sleep::SLEEP_PADS`, which lists what every pad does during
sleep and why. The two latch pads stay high and held. The panel, card and touch
rails go off, and every line to a part without power is low or not driven. The card
detect pad is off too, because a card holds it at ground and the only pull-up is the
chip's own. The charger stays enabled.

The X4 Pro sets its panel holds in `arm_sleep_holds`, when a sleep can still be
canceled. Nothing happens there on the Sticky, so a canceled sleep finds its
rails on and the card still identified. The input task stops using the touch bus
as it answers the last fence before sleep (`pause_touch`), and carries on when it
gets the wake key back.

The digital pads (GPIO22 and up) only keep their holds through deep sleep with
`dg_pad_autohold_en` set. With it, esp-hal also turns off the digital pads that
have no hold as the chip goes to sleep. That takes the flash pads away while a
helper of its loop still runs from flash. The helper is in the instruction cache
by then, because the loop has already called it for GPIO22. The loop is in RAM only
because the compiler inlines it. `tools/sleep_entry.py` checks both in every image
that `tools/check.sh s3-stack-frames` builds or `tools/build-release.sh` packages.

A wake is a fresh boot. `pads::reconcile` lifts the holds as after any reset, the
card is identified again, the panel starts with an init and a full waveform, and
the touch controller starts from a cold rail.

Stock firmware cannot use the card or the panel while their pads are held. Only
the last step before sleep sets those holds, and a wake boots Calendula, which
lifts them. The check of the running slot above ensures that. A reset through EN, which `esptool` also uses, clears them as well.
Holding Down and OK during a boot or a wake selects slot 0. By the time the keys
are read, `reconcile` has already run, so stock firmware starts with nothing held.

The `deep-sleep` bench scenario passed ten timer wakes on USB power. The OK key has
woken the reader from an idle and a requested sleep, and the reader has slept on
battery for a day. With the motion sensor off, sleep draws about 0.40 mA by the
gauge's charge counter. #584 tracks what is left of that.

### The Sticky's panel and the bus it shares

The panel and the microSD card are both on SPI2. An unpowered card pulls the
lines down, so the boot pads turn both rails on and deselect the card before
anything uses the bus. `sticky::panel_id` then identifies the controller by hand,
and `StickyPanel` (`sticky::panel`) takes SPI2 with DMA at 10 MHz. If the probe
names no controller, the panel gets no commands beyond the probe's reads. Frames
are dropped and the rest of the firmware runs.

Such a boot also leaves its slot unmarked (`PanelId::may_mark_slot_valid`), since
nobody can see what the image does. If the image came from a card update, the stock
bootloader returns to the other slot at the next reset. An image that was marked
valid on an earlier boot stays valid.

`storage::shared_spi::SharedBus` owns the panel and implements
`StorageTransport`, so a card session borrows the bus and the panel together. It
is generic over the board's pins (`sticky::media::StickyBus`), so host tests run
it and the SD driver against a model of the card
(`storage/tests/shared_spi_scenarios.rs`).

On a Sticky, an earlier build of this code identified two cards, read raw blocks,
refreshed the panel four times inside one session, and wrote and read back a
file. Later builds scanned a library, turned pages and took a book over Wi-Fi. A
card that does not answer, a card pulled while idle or during a scan, and an
update from the card have not been tested.

- The card identifies at 400 kHz and moves data at 20 MHz. Every way out of a
  session deselects the card and puts the panel's 10 MHz back.
- A progress repaint goes through the session's block device, as on the C3
  boards. The card is deselected and the clock is the panel's until it settles.
- An identified card is not identified again in later sessions. An operation that
  fails, or an empty slot, ends that. A card swapped unseen fails to mount, and
  the session starts over.
- An identification sends at most 75,000 bytes, which take 1.5 s at 400 kHz. A
  card that never answers gets three CMD0 and about 31,000 bytes, which take 0.6 s
  plus 0.3 s of the driver's delays. The time between transfers comes on top and
  has not been measured. If the first try fails, the second one starts by ending a
  multi-block write, because a card left in one takes CMD0 for data.
- A card that fails both tries gets no more traffic until the slot has been empty
  or the board restarts, so it costs one wait and not one for each session. A
  failure of the SPI peripheral does not count, and neither does one while the
  card is still being pushed in.
- The slot's switch (GPIO11, low with a card in) is read before every SPI
  transaction. It has no filter, so the slot counts as empty only after five
  samples over 1 ms. An empty slot gets no traffic, and the session fails with
  `CardInit`, as a missing card does on the X4 Pro.
- The input task polls the same switch through one shared `Input`, and a
  `SlotWatch` tells the bus when two polls in a row found the slot empty. That
  catches a card pulled or swapped while the panel has the bus or an upload
  session waits.
- Once the slot has been empty, the rest of that session fails without traffic,
  even if a card comes back. The next session identifies the card.
- A refresh first identifies a card that no session has met, because a card in SD
  mode can take panel traffic for commands. That does not rescan the library, so
  the books of a card put in at run time appear with the next scan. A progress
  repaint does the same for a card swapped in during its session, and that
  session stays over. The panel's init and sleep commands go out without it,
  as the boot probe of the panel does before any session can run. They are a
  few fixed bytes, and both cards tested were identified after that probe.
- A card that is going in counts as seated after twenty polls in a row with the
  switch closed, which take 300 ms. One empty poll starts that count again. A
  seated card stays seated through a bounce, until two polls in a row are empty.
- GPIO8, the chip select, only ever has its level changed, because `Output::new`
  would let the pad float.

The card's rail stays on until deep sleep.

`Ssd1677Refresh::steps` and `ssd2677::FlushPlan::steps` list what each refresh
sends, and host tests check that order. A refresh that did not settle leaves the
state unknown, and the next one starts with an init and a full waveform. A sleep
from that state resets an SSD1677 to stop its booster, and then sends deep sleep.

`FastClean` runs as a full refresh on both controllers. On this board the planner
counts the refresh that ran, not the one it asked for. On the SSD1677, a full refresh holds `BUSY` for 1,505 ms and a fast
one for 469 ms at a panel reading of 26 C. Changing between them needs no new
init. Every refresh sends the border setting (`0x3C`) and Display Update Control 1
(`0x21`) that go with its kind.

The SSD1677 picks its waveform from its own temperature sensor, as in Seeed's
firmware. The SHT40 on the sensor bus (`sticky::temperature`) picks the SSD2677's.
It read 23.5 C when the SSD1677 read 26 C. It is polled about once a minute, and
its last good reading outlives three failed polls in a row. Without a reading, the
refresh takes the code for 21 to 30 C.

### Staging the next page

A page turn used to draw the page (about 40 ms) and stream it into the
panel's new-frame plane (BW RAM on the X4, 16 ms there; DTM2 on the X3)
after the press, before the waveform could start. Now the next page is
usually there before the press. Once a reading page settles and the
previous-frame plane (RED RAM on the X4, DTM1 on the X3) holds it again, the
app task runs the reducer on a copy of its state to predict the render a Next
press would send (`ReaderState::next_page_request`), and offers it as
`DisplayCommand::StageNext` with the button-press count it predicted at. It
offers nothing outside Reading, past the last page, at the end of a prefix
still being prepared, or while a render, an open, or a chapter turn is in
flight.

The display task (`fw_c3::next_page`) stages the page when it belongs to the
loaded book, is resident in the store in the layout the request names, and
has no images on it. A page with images draws through the image band inside
an SD session and is left to its own render. It draws the page into the
framebuffer, the frame on screen staying in the previous-frame buffer and
plane, and writes it to the panel's new-frame plane.

A page set in a typeface from an SD font pack is staged too. Its glyphs come
from the card, so the display task, which owns the card's bus, opens an SD
session for the draw and holds the light-sleep inhibitor until it ends. The
session checks `BUTTON_PRESSES` across card acquisition, warm-to-cold retry,
volume/root open, and font-file lookup before reaching the per-line and
per-chunk checks inside the draw (`fw_c3::sd_session::with_root_while`,
`storage::views::render_reader_from_root_while`). If the pack cannot draw
the page, nothing is staged and the press's render falls back to the
built-in face. On the X4 the glyph bitmaps one page read stay in a
3 KiB cache (`fw_c3::views::GlyphStore`) for the next page. The X3 has no
static RAM for that, so its cache lasts one draw on the stack and every page
reads its glyphs again. When the press's render arrives for
the same frame, the task skips the draw and the plane write and starts the
refresh (`display_flush::flush_staged`). Full and FastClean refreshes write
the previous-frame plane from the framebuffer as always, and it holds the
staged page, so every mode works.

The render has to match the staged frame. That means an equal
`ReadingPageKey` (book, page, orientation, type settings, image mode, and
background build `footer_percent`, the only request fields a reading page
reads; the rest carry the press's own sample and differ every time) and an
equal 64-bit digest of what the page reads from the reader store
(`ReaderStore::page_fingerprint`). The digest is taken when the page is
staged and again when the render arrives, after that render's own window
loads. It covers what decides that the page is drawn at all (the loaded
book, its status, the layout, whether the text buffer holds the contents
list), what sends the draw to the card (the image mode, whether the book has
images, the layout's font pack, its file and its faces), the resident section's
start and length, the page's position in its chapter for the counter, the page's
own record with the records, styles, paragraph flags and text of its blocks,
and whether the preceding block suppresses the page's opening indent.
A relayout, another book, a section load, or a change to the page itself
makes the staged page a miss, and the render draws the page itself. The
framebuffer and the new-frame plane are otherwise written only by renders,
the loading plate, and the sleep screen, and each of them drops the staged
page.

The digest lists its inputs by hand, so a page draw that starts reading
another store field has to add it. Three checks guard that. A unit test in
`reader-cache` changes each input and requires the digest to move. Scenarios
in `storage/tests/stage_digest_scenarios.rs` draw pages ahead, run page
turns, a contents visit, another book and a background build, and fail when
a frame changes under an unchanged digest. They also check that the body
draw does not ask for a block outside the page's own record. Bench-serial builds
keep the runtime check described below. The whole-store digest
(`ReaderStore::fingerprint`, derived through `Hash` over every field) stays
as the contrast those tests measure against.

The digest leaves out what a page does not read. A background build of later chapters changes the book index, the page total
and the chapter map on every step, and a page staged in an earlier chapter
stays good through all of them. The page counter draws a progress rule for
the build, so the display task draws the staged page with the progress its
render would show and keeps that value in the staged key.

Staging doesn't hold up a press. It starts only when no command is queued,
and gives way to any press counted since the prediction: the draw checks
before each line and the plane write before each band, so a press is handled
within a line's draw, one band's transfer, or one page digest of when
it would have been otherwise. A page in an SD typeface also checks before
each glyph it reads from the card, and a press that stops it waits for that
one read and for the SD session to close. The input task runs at interrupt priority, so
the count moves even while the draw holds the thread executor. After
each idle preparation step the staged page is checked. It is kept when its
digest and the build progress are both unchanged. When only the progress
moved, the page is drawn again at once with the new rule. When the step
changed the page itself, the page waits until preparation has nothing left
to do, since the next step could undo the draw. A page that cannot be drawn
ahead yet waits in the same way. A press during preparation finds either a
good page or nothing, and pays nothing for a check that would fail. Sleep
drops the page, and a sync session stages nothing. The bookkeeping is
`fw_common::stage::StageState`, which host tests cover.

A turn to a staged page logs `staged=true stage=hit` in its `bench: render`
line; `layout_ms` is then only the check and `flush_ms` holds no plane write.
A miss says why (`none`, `other_page`, `store_changed`). Staging logs
`bench: stage`, with what the draw, one page digest (`digest_us`), and the
plane write took (`bw_ms`). Bench-serial builds draw every staged page again
once it is shown and log `bench: stage_check match=...`. Both panels stage;
the X3's path has run only against the emulator's model so far.

## Data-oriented design

State is plain data, not object graphs:

```text
InputEvent        Copy enum
ReaderState       view/book/page/chapter/settings/battery fields
RenderRequest     view/book/page/orientation/refresh/battery percent
Layout<N>         parallel arrays of kind/rect/parent/text span
Framebuffer       single flat byte array
```

`app-core` owns the reader reducer and the shared message contracts. The
firmware `app_task` is an Embassy shell around this pure reducer, and host tools
use the same reducer for deterministic navigation tests. This keeps button flow,
library events, restore events, orientation, refresh policy, and render requests
from drifting between device and emulator.

Under `touch-ui`, `app-core` also carries `UiInputModel::{BezelKeys, TouchFirst}`
(keeping C3 builds on `BezelKeys` with `RenderRequest` at 120 bytes after
adding `margins` and `font_pack`; `touch-ui` builds pack `input_model`,
`touch_viewport_start`, and five single-byte shell metadata fields
`return_origin`, `touch_home_continue`, `custom_font_available`,
`touch_library_in_folder`, and `touch_reading_hub` (`TouchReadingHubCaps`)
inside existing struct padding so `RenderRequest` stays 128 bytes and
`LibraryEvent` carries `place_pending: bool`, `jump_landing`, and
`layout_stamp: Option<LayoutStamp>` at 412 bytes on both C3 and S3,
while `fw-s3` activates `TouchFirst` via `board::INPUT_MODEL` on both cold boot
and wake-into-reading before initial restore/render), a 1-byte
`ReadingOverlay` (`None`, `BezelSheet`, `TouchHub`, `TouchTypeSheet`) shared
across `ReaderState` and `RenderRequest` in place of the old boolean sheet flag,
`InputEvent::HomeTap` for touch-first Home key routing, `ReturnOrigin`
(`library_return_origin` / `settings_return_origin` with
`library_return_without_open` and `settings_return_to_reading` skipping `row_open`
close-out when returning to an unchanged reading book while still fencing
`OpenBook` to the active book's `catalog_epoch` so storage refuses stale indices
if the catalog changed). When `TouchFirst` is active, `ui::touch_render` draws
the full-measure Imprint touch shell across `Home`, `Library`, `Chapters`,
`Settings`, and `Wireless` with renderer-owned `HitMap` invariants (all interactive
targets `>= 56x56`, return and close targets `>= 64x56`,
pairwise non-overlapping, capped at `MAX_HIT_TARGETS = 56` with `TouchHub`
emitting 9 card targets (or 15 on a board with a light, for the two light
rows) plus outside-tap dismiss, strict modal
isolation, and no `LegacyButton` bindings), while bare Reading suppresses bezel
key hints (`"BACK RETURNS HOME"`, debug `last_button`) and keeps tap
and horizontal swipe page turns (five targets from `reading_tap_zones`: the
left quarter of the page at full height goes back, the middle half of the
width by the middle half of the height opens the hub, and the bands above and
below the hub zone and the right quarter go forward) plus a bordered opaque white Imprint
`ReadingOverlay::TouchHub` card (9 base hit targets: `HeaderInfo` swallow,
`Close`, `ProgressBand` swallow, `ChapterPrev`/`ChapterNext` discrete
document-order navigation, `Library`, `Contents`, `Aa` enabled only when
`TouchReadingHubCaps::READING_SURFACE_USABLE` is set and swallowed otherwise, and
`Home`, plus the brightness and warmth rows described below when
`frontlight_available`) rendered from `ReadingHubModel` in both portrait and landscape
(dismissed cleanly by `Close`/outside taps, by a downward swipe via `SwipePolicy::READING_HUB`
that preserves the current page, by horizontal swipes or physical page keys that also turn one page,
and by capacitive `HomeTap` dismissing the hub before returning Home). Tapping enabled `Aa` opens `ReadingOverlay::TouchTypeSheet` over the live reading
page in all four orientations on both X4 and X3 with direct controls for all five typography
settings (`FontFamily` displaying the loaded custom font name when present, `FontSize` as three
directly selectable `A` glyphs across Small/Medium/Large, `FontWeight`, `LineSpacing` as three
directly selectable miniature paragraph samples across Compact/Normal/Relaxed, `Alignment`, and
the reading `Margins` as Narrow/Book/Wide, which the touch `Settings` list leaves out; touch
`Settings` shares the same `FontSize` and `LineSpacing` visual pickers and renders `Orientation`
as three direct device illustrations marking the button edge for portrait, buttons down, and buttons
up—normalizing restored `PortraitButtonsRight` to portrait without adding a fourth option and
re-anchoring `touch_viewport_start` so `Orientation` stays visible across rotation), plus `CLOSE` and `SETTINGS ->` (setting
`settings_return_origin = ReturnOrigin::Reading` and opening on the page containing
`SettingKey::RefreshPolicy` via `touch_settings_page_start_for_key` so landscape skips the
already-visible typography page while keeping page 1 reachable via `Prev`, and `TO BOOK` returns to
bare Reading without resurrecting `TouchTypeSheet`), while active, unavailable,
or boundary options emit no actionable tap (0-refresh no-ops). `TouchTypeSheet`
partitions its card body with swallow targets, sets `outside_tap = Some(DismissReadingOverlay)`, and
sets `SwipePolicy::DISMISS_READING_OVERLAY` so tapping the exposed reading page or swiping downward
dismisses the sheet (while horizontal swipes stay inert).

The hub's progress rule marks chapter breaks with short ticks
(`ui::chapter_ticks::ChapterTicks`, drawn by `draw_chapter_ticks`). A tick sits
at `start_page * 1000 / page_total` for each section that opens a chapter after
the first, so the fill ends against a tick on a chapter's last page.
`storage::views::reading_hub_chapter_ticks` fills them from the resident section
table and `chapter_start` marks without a card read, and only when the book
index is ready and not partial, the marks match the section table, the store
holds the request's layout, and its page total equals the request's. A building
book, a pending place, the chapter-count rule and the indeterminate track get no
ticks. The model holds at most `MAX_CHAPTER_TICKS` (64) breaks in 130 bytes, and
a book with more shows none. The renderer leaves out a tick within 4 px of the
one before it or of either end of the rule. The emulators fill the same field
from their own chapter pages.

A choice on the sheet does not lay the book out. For a card book the app holds
the choice in `ReaderState::type_draft`, and the request carries the drafted settings with
`TouchReadingHubCaps::TYPE_SAMPLE`, so the sheet shows the choice at once over a
short sample drawn in place of the page (`ui::app_render::draw_type_sample`, the
page's own body code with the built-in faces). The storage crate draws the face
of a font pack or of a TTF or OTF family over that stand-in, as it does for the
portrait Settings preview, and a failed read leaves the stand-in or puts it back. A draft that comes back to the type
the sheet opened with is dropped, and the page returns.

Every way out of the sheet (`CLOSE`, a tap or swipe down on the page, a page
key, Home, `SETTINGS ->`) applies the draft in one step, so the book is laid out
once for the last choice and not at all when nothing changed. Power closes the
sheet the same way and the sleep waits for the new pages. An idle timeout with a
draft waiting takes the path of a Power press. The built-in guide has no card
layout to rebuild, so each choice applies to it directly.

On a close that changes the type, `app_core::storage_command_for_transition`
constructs `OpenBook { previous: Some(old_state), pointer: Some(new_settings),
resolve_place: true }`, saving the departing anchor under the old layout before
rebuilding, and `app_core::open_hold` classifies it as `OpenHoldKind::TypeRelayout`.
When `fw-common`'s `app_task` (`dispatch_transition_storage` /
`apply_storage_dispatch_outcome`) accepts that command for sending or parking, it
sets `ReaderState::touch_relayout_pending`
(`TouchReadingHubCaps::RELAYOUT_PENDING`) and arms the hold and input fence,
owning rollback on `StorageDispatch::Rejected`, `BookOpenFailed`,
`BookOpenUnreadable`, or a catalog-invalidating `Scanned`. A rollback lands on the
page in its old type with no sheet over it. Before the relayout, `fw-s3`'s display
task probes `storage::book_build::target_layout_cached` read-only as an advisory
check (validating section metadata and file lengths, not every page anchor inside
section bodies). A layout already on the card settles in one refresh. Any other
draws the departed page under a centered note (`"Repaginating book…"` via
`ui::app_render::draw_type_relayout_notice`) with no touch targets
(`HitMap::empty_plate`), or the ordinary loading plate once that page is no longer
resident, and settles in a second refresh. Active relayout work adds a
`SleepTrigger::Idle` veto in `background_work_deferred_by_touch()` alongside active
touch contact and pending edge-slide work (explicit `Power` sleep is not vetoed by
the touch rule and passes through `AppSleepGate`, which delays `SleepNow` until the
relayout open answers and the final display cycle completes).

Hub-origin `ChapterPrev`/`ChapterNext` emits
`StorageCommand::JumpChapter` directly (never `ExtendSection`) armed with
`OpenHoldKind::JumpChapter`, holds the pre-jump hub frame until `Loaded` /
`BookOpenFailed` / `BookOpenUnreadable` lands (suppressing stale replies and
skipping `recover_unreadable_relayout`), while `storage::views::SdPageOutcome::Error`
keeps `BookLoadStatus::Error` on `TouchModal::Plate` without publishing hub
controls. Outer-edge vertical frontlight slides (`x < 56` for brightness on
`FRONTLIGHT_LEVELS`, `x >= width - 56` for warmth on `FRONTLIGHT_WARMTHS`,
with a 24 px claim threshold, `> 2:1` vertical ratio, 56 px step pitch, and
non-step dead-zone preservation) are enabled only via `HitMap::edge_slide_enabled`
on settled, non-overflowed, light-capable bare `TouchFirst` reading pages with
a usable reading surface (`TouchReadingHubCaps::READING_SURFACE_USABLE` and
`!hub.place_pending`), remaining active even at `0%` brightness (where warming
must keep brightness at `0`). `TouchPollController` forwards edge-slide start,
coalesced updates, and terminal release/cancel/8s-timeout markers through the
bounded two-slot `EdgeSlideMailbox` (`finished` + `active`, keeping the sleep
touch veto armed through app reduction and any parked light save, until the
storage channel accepts the finalized command). Each batch captures the successful input FIFO
insertion order under the same critical section as enqueue; the app drains only
batches preceding the dispatched or next queued input, including battery samples
before they repaint. The FIFO carries a producer activity generation alongside
each event, preserving a Power press's cancellation boundary across app stalls
and deferred persistence. Later physical input or slide claims cancel the
request; earlier app-side finalization does not. No extra queue entries or
InputEvent fields are needed. The batches feed `app_task`'s single-owner
`EdgeSlideSession`, which drives immediate live PWM updates over the coalesced
`FRONTLIGHT_PWM` signal (`FrontlightPwmTarget`, reconciled by `FrontlightHardwareTracker`
across stale `RenderRequest`s, queued `SetFrontlight` commands, sleep/failed-sleep
restores, and wireless upload sessions) with zero e-ink refreshes, zero reading
progress/settings writes, and at most one finalized `FRONTLIGHT_CHANGE` /
`StoreFrontlight` write on release or interruption (`SleepGate` holds explicit
sleep until any parked `StoreFrontlight` lands; a failed on-card light flush
refuses the touch-board sleep attempt and retains the owed write until it
succeeds). Touch-down, Home presses, and accepted edge-slide events also
increment `BUTTON_PRESSES` so in-flight background image decodes and EPUB build
slices yield to the app task immediately, and `fw-s3` defers starting new
`BuildSlice` work while `background_work_deferred_by_touch()` is true. Firmware
and emulators gate
`TouchFirst` screen repaints with `app_core::touch_first_input_owes_render` so
whitespace taps, disabled/current controls, boundary swipes, and ignored
physical keys owe zero refreshes when the current frame is usable and no
command was dispatched.

On a board with a light the hub ends with a brightness row and a warmth row,
stacked in portrait and side by side in landscape, each 56 px tall. A row is a
minus, a track and a plus that tile it, so no tap inside the rows reaches the
outside-tap dismiss. Their touch bounds also reach past the card to the frame
edges the rows lie along (`HubLightRow::reach`), so a tap in the margin under
or beside a row adjusts the light and does not close the hub. The rows do not
wait for the book, so a pending place or
an unreadable book keeps them. A board with no light has no rows and its hub
is the nine base targets. The renderer registers each track with
`HitMap::push_light_track`, which swallows taps, holds and swipes on it and
records its bounds in the map's `LightTracks`. `TouchPollController` and both
emulators hand those bounds to the recognizer at touch-down with
`TouchRecognizer::set_light_tracks`.

A contact that lands on a track reuses the edge-slide path with
`EdgeSide::BrightnessTrack` or `EdgeSide::WarmthTrack`. For a track the
event's `total_dy` carries the finger's place along the rule in permille
(`light_track_permille`, with the rule inset `LIGHT_TRACK_INSET_PX` from both
ends of the bounds so each end value can be reached). The recognizer claims
the contact as a slide once it moves sideways past the tap drift. From then on
the value follows the finger's x wherever the finger goes, stops at both ends,
and the contact cannot become a swipe or a hold. A tap is one released end
event with no start, at the place tapped. `EdgeSlideSession` rounds the place
to the nearest percent (`light_track_target`), drives the light through the
same PWM signal, and saves once when the contact ends on a value other than
the one it began at. The finger has to reach the next percent's own mark to
leave the current one, so a finger resting between two levels does not flip
the light and repaint the hub. A drag that ends at off keeps the level it began at as the
remembered brightness. A canceled contact, a frame change, Home, Power, or the
hub closing ends the slide on the last value it accepted. The app task takes a
track slide only from a frame whose modal is the hub
(`edge_slide_frame_eligible`) while the hub is still open
(`ReaderState::touch_light_slide_eligible`), and the page's edge slides stay
with the bare page.

The knob follows the finger. Each new level during a track slide repaints the
hub at once, or as soon as the repaint in flight ends, so on the X4 Pro the
knob trails the finger by one panel update, about half a second. The contact
has to outlast those repaints. A render that
`app_core::render_is_hub_light_repaint` calls a light repaint (the hub over
itself with nothing changed but the light, the clock and the battery) leaves
the touch frame standing, as a page turn does (`FrameCarry::HubLight`). The
new map is published in place when it puts every target and track where the
old one did (`HitMap::lays_out_like`). A spent minus or plus swallows the tap
in the same rectangle, so the hub at any level qualifies.
`PublishedFrameMeta::light_repaint` tells the app task that such a repaint is
under the frame, and a track slide may then continue or begin while the
render is in flight. Taps on the hub still wait for the settled frame. The
display task keeps applying the light's PWM changes while it waits out the
panel update of a light repaint. That repaint takes
`RefreshPlanner::mode_for_light_repaint` and is recorded with
`record_light_repaint`, so it skips the periodic clean and does not count
toward the next one. A lift whose value the drag already drew sends a frame
the display skips. Both emulators carry the frame, repaint during the slide
and pick the mode the same way.

Multi-page Library, Contents, and Settings lists (`page_count > 1`) show the
current page and total page count in the header and draw vertical dividers on
both sides of the center footer region even on the first and last pages (hiding
only the unavailable paging action); empty and single-page lists omit both the
header count and the vertical dividers while leaving the empty sides inactive.
The horizontal footer rule and the center of the 56 px footer remain unchanged,
sending `UiAction::Back` between fixed Prev and Next regions (`return_rect`). The
label follows the destination (`HOME`, `UP`, or `TO BOOK`). Library uses the
same rectangle for `CANCEL` during a pending browse, including partial rescan
redraws. The book actions sheet handles taps there through its outside dismissal
rule.

Every touch screen returns from that one place. Wireless and Book details draw
the same footer (`HOME` or `TO BOOK` sending `UiAction::Back`, and `CLOSE`
sending `UiAction::DismissLibraryModal`), and no touch header carries a return
control. The book actions sheet has one way out, the footer `CANCEL` and any
tap outside the card, and only the row that opens a screen (`Book details`)
draws an arrow. `Clear cache` runs at once and draws none.

Touch `Settings` shows every choice it can as segments, `Images` included
(`Display`, `Placeholder`, `Suppress`). A stepper is left for the typeface and
the two light rows. A stepper end with nothing further draws nothing and
pushes no target. The light rows step with a minus and a plus through
`UiAction::StepFrontlight { warmth, up }`, which moves one level from the
current value on `FRONTLIGHT_LEVELS` or `FRONTLIGHT_WARMTHS`, so a second tap
counts even though the label is still the old one. The light and its saved
value change on each step. The label repaints once:
`app_core::touch_step_defers_repaint` holds it for
`TOUCH_STEP_REPAINT_QUIET_MS` after the last step, and for
`TOUCH_STEP_REPAINT_CONTACT_RETRY_MS` more while a finger is down, because a
refresh would drop the tap in progress. Any other render draws the current
label and cancels the held one. Both emulators hold the repaint the same way.
The hub's minus and plus send the same action. With the hub open it moves to
the next multiple of `LIGHT_BUTTON_STEP` (10%, `light_track_neighbor`), which
also rounds off a level a drag left between two steps, and the hub holds the
repaint as Settings does (`ReaderState::touch_step_repaint_surface`). At the
end of its range, a minus or plus is dimmed and swallows the tap.

On a board with a clock, Settings ends with a `Clock` row showing the time,
or `not set`, and a `Set` button (`UiAction::OpenClock`). It is not a
`SettingKey`, and the time is not saved, because the clock chip keeps it. The
eleventh row closes up the row spacing
(`touch_settings_visible_rows`, `SettingsRowMetrics::for_list`), so portrait
stays one page and landscape two. A board without a clock has no Clock row
and keeps the roomier spacing. The reading hub's header shows the time left of
the battery when the clock is set.

`Set` opens the Set clock screen, which is the Settings view with
`ReaderState::clock_draft` holding the time being composed. It starts from the
clock's reading, or `CLOCK_DRAFT_START` (12:00) when the clock has none. Plus
and minus over the hours, the minute tens and the minute ones send
`UiAction::StepClock { field, up }`, each group wrapping alone
(`step_clock_minutes`). The digit steps hold their repaint as the light steps
do. `SET CLOCK` sends `UiAction::SetClock`; the footer `CANCEL`, Home and
leaving Settings drop the draft. While the draft is open no other Settings
action runs.

The same screen chooses how times are written, with `12-hour` and `24-hour`
buttons above the digits in portrait and beside them in landscape
(`UiAction::SetClockFormat`). `ClockFormat` is a setting: it holds as soon as
it is tapped, whether or not the time is then set, and `format_clock` writes
the Clock row and the hub header as `21:41` or `9:41 PM`. On the 12-hour
clock the screen adds AM or PM as a fourth group (`ClockField::Meridiem`),
where either step is the other half of the day, and the hour turns through
its own half. A draft is a minute of the day whichever format shows it.

The format is saved with the other settings. It rides
`PersistedAppState::clock_format` and `PointerSettings::clock_format` into bit
5 of the `AppStateRecord` alignment byte (`proto::nvm::pack_clock_format`),
beside the alignment, image mode and margins, and comes back on the
`Restored` and `SettingsRestored` events. Zero is 24-hour, so a record written
without the bit reads as 24-hour and the record version stays the same. The
field is not behind `touch-ui`: a board with no clock shows no time but hands
the bit back as it found it, so a card that visits one keeps the choice.

The reducer keeps no time. `WallClock` is `ABSENT` on a board with no clock,
`UNSET` for a clock with no time, or a minute of the day. The app task copies
the latest reading in with `ReaderState::with_clock` before each input, and
`send_render` stamps the request with the reading at that moment.
`app_core::touch_clock_set` names the one input that sets the clock, and the
app task passes its time to `fw_common::request_wall_clock_set`. A frame
carries the draft in `PackedSettingsScreen`, two bytes that say which screen
Settings shows, which keeps `RenderRequest` at 128 bytes under `touch-ui`.

Auto warmth (`app_core::auto_warmth`) makes the light warmer in the evening.
On a board with a light and a clock the Warmth row has an `Auto` button,
filled while the schedule is on. It opens the Auto warmth screen
(`ReaderState::auto_warmth_open`), which replaces the Settings list as the Set
clock screen does. Its settings are on or off, the hour the light starts to
warm (16:00 to 23:00), the hour it is warmest (1 to 4 hours later) and that
warmth. `AutoWarmth` packs them into one byte. Between the two hours the light
goes through the `FRONTLIGHT_WARMTHS` levels above the daytime warmth, evenly
spaced, and it goes back at `AUTO_WARMTH_MORNING_HOUR` (7:00). While the clock
has no time the schedule does nothing, and the screen says so.

`ReaderState::frontlight_warmth` is the light's own warmth, and
`ReaderState::day_warmth` the one the reader set by day. Only the second is
saved (`ReaderState::saved_light`). `with_clock` moves the first to the
schedule's step for the time. By day, a change by hand sets both. In the
evening it changes the light until the next step (`warmth_held_step`) and is
not saved, so a wake goes back to the schedule. A change to the schedule
applies at once.

While the schedule is on and no slide is in progress, the app task waits on
`wait_wall_clock_tick`, which fires when the clock's reading changes. A step
publishes the PWM value and writes nothing to the card. It repaints only a
screen that shows the warmth (`ReaderState::touch_screen_shows_warmth`). On a
wake, `FrontlightRestored` brings the saved light in and the app reads the
clock first, so the light comes on at the scheduled warmth. A change the
reader makes before that event arrives goes on top of it
(`with_late_saved_light`) and is saved again with the schedule.

`SavedLight` holds the brightness, the daytime warmth and the schedule, on
`StorageCommand::StoreFrontlight`, `LibraryEvent::FrontlightRestored` and the
value the upload teardown saves. On the card the schedule is byte 7 of
`FrontlightRecord`, which older firmware wrote as zero and does not read. Zero
is off, so the record keeps its version and its length.

`fw_common::clock` is the cell between the two tasks. The X4 Pro input task
owns the BM8563 because it owns I2C0. Each poll `InputRuntime::poll_clock`
takes a waiting time (`take_wall_clock_set`), writes it with the seconds at
zero and the chip's date kept (or 2026-01-01 when the chip has no valid
date), then reads the chip about once a second and publishes the reading. A
reading published while a set is waiting is dropped, so the old time cannot
reappear after `SET CLOCK`. A failed read keeps the last reading. The input
task tries a failed write again on the next two polls of the chip
(`ClockWrite`) and does not publish a reading in between. A newer time
replaces one still being tried. Before the device sleeps the task uses up the
tries that are left, because deep sleep restarts the firmware and would drop
them. When every try fails the next reading shows the chip's own time. The
sleep frame carries no time, since it stands for as
long as the device is off.
The desktop emulator takes a scenario-wide `clock = "9:41"` or `"unset"` and
has no clock without it; its window gives a touch board a clock with no time
set, at start and on a switch to that board. A scenario's
`clock_format = "12-hour"` starts it with that format saved, and `[expect]`
can check `clock_format` and `frontlight_warmth`. The web emulator starts a touch board at the
visitor's local time (`x4_set_clock`) and keeps the format in its snapshot.

The desktop emulator has no card, so a scenario stands in for the cover file:
`cover = "fixtures/images/cover.png"` gives the card's books that cover (an
8-bit gray PNG from 48x48 to 448x720, made into the four sizes with the
firmware's scaler and ditherer), and `book_title` and `book_author` give them labels.
It takes the firmware's refresh for a frame that shows the cover
(`RefreshPlanner::mode_for_cover_frame`), so the cover scenarios check the
refresh the cover comes onto the glass with. The web emulator shows no
covers.

A touch Library row marks the book the reader has open with a bar in the left
margin and a heavier title (`UiLibraryRow::open`). The store answers it by
place and size (`ReaderStore::folder_row_is_reading_book`), so a book of the
same name in another folder is not marked. `BezelKeys` rows leave it false.

A tap is refused while a refresh is in flight, with one exception. When the
display task starts a render that `app_core::render_is_touch_page_turn` calls
a page turn (bare Reading over bare Reading, same book and orientation) and
the published frame is a bare reading page, it leaves the touch frame standing
(`fence_touch_frame_for_render`) and publishes the new map in place
(`publish_carried_touch_frame`) when it routes the same
(`HitMap::routes_like`). The frame keeps its epoch, so a contact that began
before the render still resolves. `PublishedFrameMeta::reading_page` tells the
app task, which then takes `PagePrev` and `PageNext` during a render the way
it takes a page key (`page_turn_tap_rides_render`) and turns again when the
render ends. Hub taps and edge slides still wait for the settled frame. A
render that draws anything else, or a frame retired in between, publishes
normally under a new epoch. The hub's light repaint is the other carried
frame, described with the hub's light rows above.

Both native (`--input-model touch-first`)
and web (`?model=touch-first`) emulators expose explicit model selection alongside
the `BezelKeys` default. The web page opens on `?board=x4-pro`, which loads the
X4 build and selects `TouchFirst` with the frontlight available.
`?board=sticky` does the same without the frontlight or the Home key, and its OK
key clicks as Confirm and holds as Power. An unchanged-layout Library or Settings return
preserves the exact requested position, including chapter/page zero:
`resume_at_start: false` prevents the open sequence from interpreting zero
as a request to load an older saved place. The exact return also preserves
a matching pending logical-place hold (book, source identity and held page),
re-arming deferred resolution only if it was paused by leaving Reading.
The provisional landing must not overwrite the saved anchor on sleep.
Layout changes still resolve the
stored logical anchor; cold Continue and actual row selection retain resume
behavior. Under `TouchFirst`, every SD reader command
(`OpenBook`, `ExtendSection`, `LoadChapters`, `JumpChapter`, and
`StoreProgress`, including `Home -> Continue` and in-place `TouchTypeSheet`
relayouts) carries the active book's `active_book_epoch` so storage rejects
commands or drops progress writes from stale epochs. Any `catalog_epoch` advance
or `catalog_mismatch` refusal stamps storage's authoritative `catalog_epoch`
(so a subsequent fresh `RowIsBook` recovers after a dropped `Scanned` event),
invalidates the Reading/Chapters session to `Library` (or `Home` when empty)
and requires a fresh book selection, and suppresses book-position saves
(`StoreProgress`) and departing-book close-out while invalidated so speculative
positions cannot be persisted (settings-only edits in `AppView::Settings` still
route through `StoreSettings` to update global preferences in `STATEA`/`STATEB`
without disturbing book identity or position). A refused open invalidates a
restored snapshot whose epoch is stale. An unreadable in-place relayout
restores the old settings and position but keeps the reader error frame:
the previous buffer is no longer guaranteed resident. Back to Home and
Continue (or a fresh Library selection) retries the old layout from the saved
place; the failure itself owes no position write. `OpenBook` separates
departing close-out (`previous`) from global
pointer persistence (`pointer: Option<PointerSettings>`) so fresh book
selection after invalidation (or leaving an unreadable book) flushes any
previously valid `pending_progress` (refusing the open on write failure) and
still updates `STATEA`/`STATEB`, and a matching outstanding `RowIsBook` adopts a
newer authoritative `catalog_epoch` so direct Library selection recovers even if
`Scanned` was dropped while browsing Library. List views use
cursorless aligned pagination capacities (`Library` 10 portrait / 5 landscape,
`Contents` 10/6, `Settings` 5/5) backed by
`reader_cache::browse::ensure_viewport_page` and
`storage::{library_sd::ensure_folder_viewport, book_build::ensure_toc_viewport}`.

XML comments are discarded through their complete `-->` delimiter in both
buffered and streamed parsing; quotes, embedded markup, and comments larger
than the tag buffer neither become book text nor hide the following text.

EPUB work keeps the same shape:

```text
SD file -> ZIP entry -> inflate window -> XML token -> flat cache record -> glyph blit
```

No DOM, no heap object graph, and no entire-book-in-RAM reader model. Parsers
are allowed to be state machines, but their output is immediately flattened into
bounded records.
The shared XHTML block parser balances self-closing elements immediately, so
an empty formatting, list, table, or heading element cannot affect later text.
Buffered and streamed extraction use that same state transition.

`proto` owns the reader data contracts shared by Home, Files, Reading, Chapters,
and the host preview tool:

- `BookMeta`, `BookProgress`, and `ChapterMeta` for catalog and progress data.
- `BookStorage` and `FileCandidate` for microSD-backed `.epub` discovery.
- `ZipArchive` for host-side central-directory lookup and stored/deflated entry
  reads into caller-owned buffers.
- `ZipStream` for central-directory lookup and entry reads through a bounded
  `ReadAt` interface, which is the path storage-backed EPUBs use. Firmware ZIP
  reads stream deflate input through a reusable inflater scratch state, so large
  compressed members do not have to fit in the compressed scratch buffer.
- `EpubZipOps` as the narrow zip-entry interface cache loaders program
  against. Both zip front-ends implement it, and one shared streaming inflate
  engine sits behind them, so entry reads behave identically regardless of
  whether compressed bytes come from random-access or forward-only storage.
- `EpubPackage` for container/OPF metadata, guide references, nav/NCX and
  cover hrefs, and the spine (no manifest table is retained).
  `parse_opf_streamed` reads the package document of any size in two
  streamed passes and copies only the strings the package needs into a 16 KB
  arena. The first pass lays out one 8-byte slot per spine itemref at the
  arena's top, holding a 48-bit hash of its idref; the second fills each slot
  in place as the manifest item with that id streams past (its href span and
  interned media type and properties), so neither manifest ids nor a spine
  table touch the stack. `EpubPackage::spine` is a `Spine` view over those
  slots. A spine past effective device capacity (the smaller of `MAX_SPINE_ITEMS`
  (1,024) and what the 16 KB arena can hold at 24 bytes per slot, 682 items),
  or one whose hrefs exhaust the arena, marks the package `spine_truncated`,
  and the book's last page says it was cut short.
  `parse_opf_streamed` parses package tags using `StreamingXmlTokenizer`,
  while start-tag lookups in `container.xml` walk `XmlCursor` tokens; both
  skip comments through `-->` and end tags outside quotes like every other
  path.
- `xhtml_blocks_to_sink` with `TextRole`, `FontStyle`, and `TextAlign` as the
  single XHTML extraction path feeding bounded block records.
  Attribute lookup walks complete quoted values, and every tokenizer ends a
  tag at the first `>` outside them, so text inside a tooltip or other
  attribute cannot supply a chapter link, image description, or style.
- `hyphen::word_breaks` for where a word may break at a line end: the book's
  soft hyphens (the only breaks when present), dashes already in a compound,
  and for English (`dc:language` `en*`), Liang's algorithm over the US English
  TeX patterns (hyph-utf8, generated into flash by
  `tools/generate_hyphenation.py` as a trie whose first two levels are direct
  tables). Three letters stay on each side of a pattern break, and words
  under seven letters, acronyms, and words with digits or accents stay whole.
  TeX's two-letter minimum and five-letter words split about one line in six
  in the X3's portrait column; these minimums take it to about one in ten
  across nine light novels, for 2.4 more lines in 100 left at natural spacing.
- `BookV2Header` with `BookV2SectionRecord`, and `SectionV2Header` with
  `PageRecord`, `BlockRecord`, and `TocRecord`, for the bounded binary cache
  records the firmware reads and writes. The earlier `BookCacheHeader`,
  `SectionHeader`, `PageCacheHeader`, `LineRecord`, and `WordRecord` remain in
  `proto::cache` only for the disabled V1 migration path.

The firmware's line builder (`storage::book_build`, the XHTML block sink a spine's
layout streams into) wraps greedily at word spaces. When a word no longer fits
a justified body line, `ui::reading::worth_hyphenating` decides whether moving
it would leave the line loose: each gap growing by more than half a space, or
after two hyphenated lines in a row, by more than a whole space. If so, the
line takes the longest head of the word that fits, with a hyphen. The word is
measured glyph by glyph first (those tables stay cached, since every word is
measured). The patterns, which are cold by the time a line ends, are consulted
only if a two-letter head fits, and only for the head that does. On X4 that
holds hyphenation to about a fifth more time on a cold book build, and idle-time
preparation keeps most of it off the open. A paragraph's last word is never split,
and a word wider than a whole line breaks wherever it can. At draw time,
`justify_extra` leaves a line at natural spacing rather than open gaps past
two spaces, and does the same for lines under two thirds of the measure. Soft
hyphens survive normalisation as break hints and are stripped from stored lines.

Greedy lines are kept unless one goes wrong. The builder also keeps the
words of a justified paragraph's last few lines in `storage::line_window`, each
with its measure on its own (`ui::reading::InkPiece`), taken in the same
pass that measures the line (`StyledInkCursor::push_word`), and a record of
where each stored line starts. A line the page would leave ragged, or a third
hyphenated line in a row, is repaired once two more lines follow it: the builder
takes back the stored lines from three before it (`ReaderStore::truncate_lines`),
and a total-fit search (Knuth and Plass's, without fitness classes) breaks their
words again with the line in hand, which stays in hand for the words to
come. The search judges each line as the page will set it
(`justify_extra`): TeX's badness of 100 r³ for gaps stretched r
half-spaces, and for a line left ragged a premium over any justified one
that grows with its shortfall and triples under two thirds of the measure.
Hyphens cost a little, a hyphen after another a lot. A word is looked up
only where it straddles the end of a line that would be loose without it,
and lookups, the builder's and the search's, share a cache of break
positions that lasts the spine. Lines the search stored are not taken back
again but for the last. The window (9 KB) is the idle tail of the XHTML window
while a spine streams.

All of this applies to text the book sets justified, which is the body
default. The Alignment setting's Left choice turns that text left-aligned
before the line builder sees it (`ui::reading::effective_align`). The text then
keeps words whole, draws at natural spacing, and builds without the pattern
lookups. Centred text keeps its own alignment either way. Alignment is part of
the reader layout config (bit 15, zero for justified), so switching it
rebuilds books, and caches built before the setting existed stay valid under
Justified.

A body paragraph opens with a first-line indent unless it follows a heading, a
block quote or a scene break. Then it opens flush left
(`ui::reading::suppresses_following_indent`). A scene break is a centered
paragraph of marks alone, with no letter or digit and no image
(`is_scene_break_text`), so the rule needs no list of ornaments. The line
builder asks the question of the block it stored last, wraps the opening line
at the full measure and clears the stored paragraph-start flag. A section's
first block therefore draws with its stored indent decision without consulting
the section before it: flush left only when the stored flag suppresses the
indent. The builder remembers the answer across a section flush. Host fixtures
that hold whole paragraphs get the same answer from
`block_first_line_indent`. Layout v29 retires caches built before the rule.

A justified line that ends in a light mark hangs it past the wrap limit, so
the right edge of the text reads as straight. A period, a comma or a hyphen
hangs by three quarters of its advance and a closing quote by half
(`hanging_overhang_for_advance`). The cap is `MAX_HANGING_OVERHANG`, which
equals `READER_WRAP_SAFETY` (4 px). The wrap limit sits that far inside the
page box, so hung ink stays inside the box on both panels and in both
orientations. The built-in word-by-word draw also measures its rounded run
positions: if they would overrun the box, it draws with a continuous
fixed-point pen instead. SD-font justification always retains that pen,
including across spaces, style changes and inline images. A line that ends
in an inline image hangs nothing. The rule belongs to drawing alone
(`hung_justify_extra`). Wrap points do not move, and
the builder still judges a line by `justify_extra`, so the lines it calls
justified are the lines the page justifies. Every draw path applies the rule:
the stored-line path, the inline-image path, the whole-paragraph path the
host fixtures use, and the SD font paths in `storage::custom_font`, which
measure the mark in their own face.

The Margins setting moves both sides of the text in by the same amount
(`PageBox::for_layout`). Narrow is the 8 px inset from before the setting.
Book is 40 px in landscape and 24 px in portrait, and Wide is 72 px and
40 px, on every board. The top and bottom of the page stay where they are.
Pictures keep the frame column, which has the Narrow inset, at every margin
(`PageBox::frame_box`). A picture block is fitted and centered in it and an
inline image is sized by it, so the stored decodes fit every margin. An
inline image wider than a margined line stands on a line of its own and may
run into the right margin.

The firmware still ships one built-in catalog entry as a fallback, but the
board I/O task owns the shared SPI bus while it scans FAT16/FAT32
microSD cards for EPUBs under `/books` and then the card root. X4 SD pins are
configured on the shared SPI bus (SCK GPIO8, MOSI GPIO10, MISO GPIO7, SD CS
GPIO12). SD transactions and display refreshes remain serialized by that single
board-I/O owner.

## SD-backed reader cache

The SD reader uses a V2 whole-book cache. Opening an EPUB parses OPF/TOC/spine,
then builds the whole book up front: every spine item paginates into one or more
fixed-size sections, each section is written to its own file, and a book index
records where each section sits. After that the book reopens from cache in tens
of milliseconds; only the first build of a large book is slow (minutes for
something HPMOR-sized).

XHTML extraction keeps hidden/skipped subtrees
closed through nested elements with the same name; self-closing children do
not hold the skip open. The existing one-byte depth budget rejects nesting
beyond 255 with a recoverable `TEXT DEPTH` load error, rather than saturating
and exposing the hidden tail. Dropping the leaked tail changes the block
sequence, so the fix retires book/section caches and their captured streams
(cache v39) and old reading anchors (content stream v5): a first open rebuilds
from the EPUB, and an old anchor takes the existing position fallback.

The EPUB 3 nav parsers apply the same rule to the table of contents: a link
inside `head`, `style`, `script`, `svg`, or an element hidden from view
(`aria-hidden="true"`, not the `hidden` attribute) is not a chapter, and the
skip lasts until the outer close. The streamed parser the firmware uses keeps
the skipped tag's name in a bounded 24-byte buffer, and nesting past 255
fails the nav parse, so the build tries the NCX and then falls back to the
spine, as for any other unreadable TOC.
Both rules read inline style by tokenizing the `style` attribute as CSS
Syntax does (entities decoded first): comments, strings, escapes, URLs and
blocks are tokens, and a declaration CSS would drop is dropped up to its `;`.
So `display:none` in a `title`, a comment or a string declares nothing, and
`display:n\one` declares `none`. Then each property's last valid declaration
wins, an `!important` one first: the element is hidden when `display` ends at
`none` or `visibility` at `hidden` or `collapse`. Validity follows the CSS
Display 3 grammar, the visibility keywords and the CSS-wide keywords, so
`display: none; display: block` shows the element and `display: none;
display: foo` does not. The `all` shorthand, the only other property that sets
either, counts as a declaration of both; it takes only CSS-wide keywords, and
each leaves the element showing. A value holding `var()`, `env()`, `attr()` or `if()`
cannot be resolved here and counts as visible, the safer error for a reader.
The tokenizer keeps 24-byte words and a 32-deep bracket stack. A host test
checks the declarations it finds against Servo's `cssparser` over generated
styles, and the cascade has its own tests. `TOC.BIN` reloads without a re-parse, and the style rule changes which
text blocks are emitted, so this retires cache v40 and earlier (cache v41) and
old reading anchors (content stream v10).

Three more tags shape book text. `cite` is italic, as `em` is. A digit inside
`sup` is stored as its superscript character, so a note reference reads as
one. The shipped faces have glyphs for superscripts 1, 2 and 3. For a missing
superscript, measurement and drawing use the corresponding digit from the
16px apparatus face, raised by a third of the body baseline
(`display::font::raised_digit`). The pack builder writes an empty metric when
a source font lacks one of the three Latin-1 superscripts. Older packs with a
placeholder glyph in those slots need rebuilding to use the fallback.
The reader marks a raised digit with `RAISED_DIGIT_OFFSET` in place of a
pack offset, and the draw path blits the built-in bitmap for it. Text inside
`pre` keeps its line breaks and spacing. Each source line is a paragraph of
its own, left aligned by default (inherited alignment such as `right` is
preserved, while `justify` becomes `left` for literal lines), with no first-line
indent. A tab expands to four spaces. A space that opens a line or follows
another space is stored as a no-break space. Ordinary wrapping preserves
these spaces and breaks only at regular spaces. If a token is wider than
an empty line, the reader splits it at the last character boundary that fits,
even next to a no-break space, so the entire token stays readable.
`XhtmlBlockSink::push_text_run` carries the
paragraph mode through pending images and their alt text. In `CONT.BIN`, bit 6
suppresses the first-line indent and bit 7 preserves literal lines through
replay. Literal lines still drop control characters but skip prose cleanup,
including the rewrite of decorative separators. This keeps `BlockRecord` the
same size. Cache v54, `CONT.BIN` v8, content stream v18 and layout v31 retire
older captures and pages. Preserving lines and converting superscripts
([#466](https://github.com/chongfun/calendula-os/issues/466)) change byte
offsets. A saved place with an older stream version still identifies the
copy that owns its directory. `PlaceRecord::decode_owner` verifies the
checksum and reads that identity so another copy with the same directory
hash cannot overwrite it. Restoring the anchor requires the current version.

A book build reads the book's stylesheets into a bounded rule table
(`proto::epub::CssRules`). Each 11-byte rule holds a 40-bit selector key,
a 16-bit source order and a packed `CssStyle`. The key distinguishes tags,
classes and qualified classes. For a qualified class, six bits identify
possible matching tags when an oversized opening tag loses its class.
A collision in those six bits favors keeping the text visible. The table
matches bare tags, `.class` and `tag.class`. A selector with a combinator, a pseudo-class,
an attribute test or an id is left out, because cutting it down to its last
part would style elements it does not name. Rules inside `@media` and other
at-rule blocks are left out too. Declarations go through the tokenizer and cascade the `style` attribute uses, so a stylesheet and an attribute agree on what a value means, and an inline declaration wins at equal `!important` priority. The table,
its parse buffers and the path scratch its loader needs are 4 KB carved from
the XHTML scratch between the XHTML stream buffer (`READER_XHTML_SCRATCH - LINE_WINDOW_BYTES - CSS_SCRATCH_BYTES`, now 11 KB; separate from `ZipInflateScratch`'s 32 KiB DEFLATE history ring) and the line window,
so they cost no static RAM and nothing on the stack, and about 275 rules fit.
A full table drops later rules.

The block parser reads a chapter's `<link rel="stylesheet">` elements and
`<style>` text while it skips the `<head>`. At `<body>` it compares a hash of
the chapter's ZIP directory and links with the one the table was loaded from.
When they match, parsing continues without an extra card read. Otherwise
the parser stops with
`XhtmlError::StylesheetsWanted` before any block. The build then reads each
linked stylesheet through the table's stream parser
(`book_build::load_stylesheets`) and starts the chapter again. That costs the
chapter's first window a second time, and one entry lookup and read for each
stylesheet. Consecutive chapters in the same directory that use the same
links share one load. The next build step reuses the scratch and reloads
the first linked stylesheet it encounters. A chapter with no links leaves the table in place and unused while its own `<style>` rules fit; if local rules exceed remaining capacity, `CssRules::begin_body` defers eviction until `<head>` links are known and restarts to clear inactive linked rules and their source identity so the next linked chapter reloads its sheets. The loader checks both the declared size
and the decoded byte count against a 256 KiB limit. Before each file, it
copies the occupied rules into part of the idle chapter window. A failed
read or size mismatch restores the previous rules, including any selectors
the damaged file had overwritten. Rules from a chapter's own `<style>` are appended after the linked ones
(giving linked rules priority if the table fills) and dropped when the next chapter starts.

Linked stylesheets ([#454](https://github.com/chongfun/calendula-os/issues/454))
are optional ZIP entries. Checking that the header and payload fit the archive
and that stored entries have matching sizes lets the loader skip a broken
sheet before a read beyond the book looks like a card failure. The storage
tests trace sector reads to verify that a same-size reopen uses cached sections
and a resize uses `CONT.BIN`. Rebuilding from the EPUB could otherwise produce
identical lines while hiding a cache miss.

An element's style is its stylesheet rules with its `style` attribute winning at equal `!important` priority. `font-style` and `font-weight` set italic and bold for the element's
text, and `normal` takes either back inside an element that set it. A heading
keeps its bold whatever its own tag sets, while an element inside it can still take a normal weight. `text-align` applies to a block
element and to the blocks inside it. Inheritance begins at the body.
Tables inherit alignment unless the table or row specifies its own.
Headings stay centered. `TextAlign::Right` is the fourth alignment: a right-aligned line
wraps in the full column, takes no first-line indent and is drawn so that its
ink ends at the right margin. The cache stores it as align byte 3.
`display: none` from a rule skips the element's subtree the way hidden HTML attributes do, while `visibility: hidden` inherits and can be restored inside descendants with `visibility: visible`; an inline `style` attribute wins over a rule at equal `!important` priority. The parser keeps what a styled element changed in a frame
and puts it back at the end tag. It holds 8 frames, and a styled element
nested deeper than that keeps the style around it.

Three more properties are read on block elements only. `text-indent` of
nothing takes the first-line indent from the element's paragraphs, the way a
`<pre>` line has none. `white-space: pre`, `pre-wrap` and `break-spaces` send
the element's text down the `<pre>` path, and `pre-line` keeps its line
breaks and collapses its spaces. `margin`, `margin-top` and `margin-bottom`
are sorted into nothing, a paragraph's worth, and a scene's worth, which is
1.5em, 20px, 15pt or 4% and up. A scene's margin above or below a `<p>`,
`<div>` or `<section>` puts the `* * *` line that `<hr>` gives before the
next text.

The reader sets paragraphs apart by their indent and the book may set them
apart by space, so these rules keep a book's own spacing from reading as
scene breaks or as missing indents:

- A rule for a bare tag, such as `p`, is the book's default. It neither
  takes the indent away nor makes a scene break.
- `text-indent` of nothing beside a paragraph-sized margin keeps the indent.
- A scene's margin counts only next to a paragraph without the same margin.
- A paragraph with a scene's margin on both sides and text inside is an
  inset, such as a letter, and makes no break. An empty paragraph with those
  margins marks a break whether self-closing or explicitly closed. A centered
  paragraph makes no break.
- No break comes first in a chapter, after a heading or after another break.

A chapter is a spine item, and a long one paginates into several sections. The
builder closes the current section and opens the next when its in-RAM arena
fills, where the text budget (16 KB) is the binding limit for prose, well ahead
of the block (384) and page (96) caps. Sections are invisible while reading: the
reader walks across them seamlessly, and the footer page-in-chapter counter
aggregates every section sharing a spine. While a book is building
progressively in the background, a progress rule sits beside that counter,
counting the spine items the walk builds (front matter included; navigation
documents are not work). It schedules no refreshes of its own: the display task stamps it into
`RenderRequest::footer_percent` as it takes a render, and a loading plate keeps
the value already on the glass (`RefreshPlanner::reading_plate_frame`), so the
plate over the page in front of the reader still skips its flush. The book
index holds up to `MAX_BOOK_SECTIONS` (1,024 sections, on the order of 14,000
pages of prose; each spine item takes at least one, so it also bounds books of
many short files). In RAM it is a `SectionTable` of compact section entries,
since ids run contiguously and each section starts where the last one ended;
the card record keeps the full record. Builds append to the store's table in
place, and index loads fill it directly, so there is one copy. A longer book
caches `partial`.

The build covers every spine item from the first, front matter included
(navigation documents aside), and a book with no saved position opens on its
first page. Layout version 26 retired the builder that started at the OPF
guide's `text` reference and dropped everything before it. The device does not
jump past front matter either: on the X3 library surveyed for it, 52 of 59
books either named no start or pointed their guide's `start` at the cover, so
a jump would have landed on the cover or a color insert anyway.

Pages break by one rule, and every path reads it from `ui::reading`: a block
opens a new page when its ink would cross the bottom of the page box, or it
demands a break, and the page already holds something. The trailing paragraph
gap is not ink. It separates blocks that share a page and is charged only when
the walk advances, so a heading whose rows fit stays on the page even when its
gap would not. The incremental `PageIndexCursor` that builds the on-card page
index, the full walks `paginate_block_pages` and `page_record_at` that the
emulator goldens and the resident-miss fallback use, and the renderer's clip in
`for_each_drawable_block` all take that decision from the same measured pair,
so a page record is drawable by construction. Layout v20 retired indexes from
before the cursor followed it, which had charged the gap and placed such a
heading a page late. Layout v21 retires lines measured with a Regular fallback
for unknown style-marker codes, since drawing retains the running face.

A block that overflows can take blocks from the foot of the page along, so the
page ends early (`BlockPlacement::NewPage { pulled }`). There are three cases.
An orphan: the block continues a paragraph whose opening line is the last on
the page, and that line moves too. A widow: the block is a paragraph's last
line, and the line before it moves too, unless that would leave the
paragraph's opening line alone. A stranded heading: heading lines at the foot
of the page, after those moves, go with the text they introduce. The moved
blocks and the new one must fit a fresh page, and the page that closes must
keep a block that is not a heading, or nothing moves. A forced break moves
nothing. Only single lines of body or quote text count as paragraph lines, so
a host fixture's whole-paragraph blocks are moved only as the text under a
heading. A figure's caption is stored as an ordinary paragraph, so no rule
keeps it with its image.

The cursor decides this as it places the block and does not read later blocks. The
build stays incremental: a page is final once the next page opens, so a
section still seals at a page boundary, and a walk of one section's blocks
arrives at the records the build wrote. A pull does
not cross a section start, because the page that closes is always in the same
arena as the block that closes it. A page takes its offset from its first
block (`layout::place_appended_block`), which is an earlier line after a pull.
One input arrives late. The builder marks a paragraph's end after the line is
placed when the paragraph ends on an empty line in hand. That mark can make
the placed line a widow, so `PageIndexCursor::replace_last_block` decides
again from the state it kept, and a changed answer rebuilds the
section's page index with the full walk. If the line was carried into a new
section before the mark arrived, the line before it is already sealed and the
widow stays. Layout v29 retires indexes from before these rules.

Each section header carries a `font_config` that packs `READER_LAYOUT_VERSION`
with the type size and spacing it was paginated under. A loaded section whose
version or size no longer matches is invalid and forces a rebuild, so bumping
`READER_LAYOUT_VERSION` retires every stale cache after a layout or
cache-encoding change. A spacing-only change re-walks line heights without a
reparse, but only for a section that ends its spine item and, re-walked, starts
at and fills the pages its index record names. The layout key leaves spacing
out of the file name, and a section that fills mid-item ends at a page break
that spacing moves, so another spacing's file of that name may hold other text.

The config is 32 bits in the section and book headers, written across the old
16-bit field and the zero word that followed it. Narrow margins leave the high
half zero, so a header from before the setting reads as the same config and
stays valid. Book and Wide put the margins in bits 16 and 17 and the type size
in bits 18 and 19, and set the old size field to 3, a code no size uses, so
firmware from before the setting rejects those files and rebuilds them. The
layout key has no spare bit and leaves the margins out. Every margin of a
layout shares its file names, and a margin change replays those files in
place from `CONT.BIN` without reading the EPUB. A place saved under another
margin is found by its content anchor, since its page stamp no longer matches.
`PlaceRecord` stores the config's high half in the seven bits above its page
flag (byte 35).

Cache paths use FAT 8.3-safe names because `embedded-sdmmc` operates on short
file names in the firmware path.

Each card session's `VolumeManager` caches two sectors: one of the FAT, and one
of data or directory entries. Following a file's cluster chain and reading the
file therefore do not evict each other. It also remembers up to 16 places along
the chain of the open file followed furthest, and a seek backward in that file
starts from the nearest one. In any other file a seek backward follows the
chain from the start, which costs one read per FAT sector the chain crosses
(2 MB of an unfragmented file at 16 KB clusters).

The Library screen is the card's own folder tree. It shows one folder at a
time: that folder's books, then the folders inside it, each folder marked by a
trailing separator rather than by any difference in weight or shade, since the
panel is one bit deep. At the library root the loose EPUBs sitting at the card
root from before `/BOOKS` existed join the shelf's books in one
title-sorted region when the validated index is available. The live filename
fallback deliberately uses two adjacent book regions instead: `/BOOKS` books
first, then loose card-root EPUBs, each sorted by filename. Keeping the
existing bounded per-directory pager avoids a second cross-root merge algorithm
in the recovery path. All those books remain visible even if `/BOOKS` is
absent. Each row carries the root its locator is relative to, because the pair
is the address: a locator says which root it belongs to only by being paired
with one. Nothing nests at the card root, so its books appear in the root
listing alone. Confirm on a book opens it and Confirm on a folder goes in;
Back goes up a level, and leaves for Home at the library root. While a
per-book action is in flight Back leaves Library whatever the depth, since a
folder move is one of the presses that action is holding, and the rail says
home rather than up for the moment it takes. A card with no folders on it
therefore reads exactly as a flat list did. With a valid index, books sort by
their persisted EPUB title, or by a prettified filename until a title is
known. The comparison folds ASCII case, compares digit runs by value, treats
any run of spaces and punctuation as equal, and breaks ties deterministically
by filename, root and locator; articles are not removed. Folders follow
books, sorted by their physical names in both modes. A row keeps the exact filename
for navigation separately from its presentation-only label.

Scans do not open EPUBs to learn missing titles. After a scan, a
lower-priority discovery pass probes the container and OPF metadata of one
unopened book per idle storage slice, only after foreground commands, position
saves, images, and progressive reading builds. It never writes `BOOK.BIN` or
reading positions. `CATALOG.BIN` v12 uses a previously reserved byte to
distinguish `Unknown`, `UploadLabel`, `BookCache`, `Probed`, and
`NoMetadataTitle`. Only the first two need probes. A title and its source
marker are flushed in that order, with an exact BookId/root/locator/size check
before changing a catalog row. Completed probes survive a reboot; a full
rescan re-queues uncached titles. Transient read errors are deferred after a
bounded number of retries for that session. The worker has a 256 KiB
decompressed OPF limit and a separate 4 MiB ZIP read allowance.

`READER/TITLEIDX.BIN` and `READER/TITLEID2.BIN` are rebuildable views of
`CATALOG.BIN`, not identity stores. Each holds two sorted runs of two-byte
catalog row references and two sets of 16-byte membership prefixes. Each occupies `136 + 36 * book_count` bytes of run/prefix data, plus
16 bytes per 512-byte chunk of the published run and prefix. A larger prior
allocation can survive catalog shrinkage; neither file truncates an existing
FAT chain. The on-card format is versioned (`TIX6`, whose runs are in
natural order); an older format is rebuildable and not reused. The invalid header is written and flushed before
rebuild changes a file's runs. Publication flushes both the chosen run and
prefix and their per-chunk truncated SHA-256 digests before writing the valid
header. A load verifies full SHA-256 digests of the catalog, run and prefix
and checks every published chunk digest. Subsequent page reads verify only
the run chunks they actually touch; folder membership verifies its two
prefix-endpoint chunks. Thus page read integrity work is bounded by the
requested window rather than total library size. Invalid or interrupted caches
are rejected and rebuilt.

Validation and rebuilding are background jobs: hashing, file growth, sorting,
and prefix generation each use bounded card sessions, and reading work takes
priority. The job holds no open file across a yield and is discarded when a
catalog write changes its revision. A confirmed title-field write retires the
proof before writing, then records its moved row in a bounded in-memory overlay
over the old run. That keeps the learned title sorted immediately while the
other slot is rebuilt. At most 12 pending title changes are overlaid; if that
bound is exceeded, browsing falls back to live filename order until the rebuild
finishes. An unconfirmed write cannot install an overlay.

The bulk metadata worker instead retires the old index proof at its first
potential write, uses filename-order fallback during discovery, and requests
one new TIX6 index when the pass is finished, without growing the 12-entry
overlay. The first transition is fenced by the normal physical-anchor fallback
relist; while that relist is pending the Library shows its card-reading state
instead of treating the fenced, empty row window as an empty library.
Completion adopts the rebuilt index through the usual epoch-checked relist.

The following figures are historical, from an earlier 16-row build before
background metadata discovery and the v13 book-details fields; they are not
the current RAM or stack budget. On that 64-bit host build the job state was
approximately 336 bytes (including its 36-byte sorter), the pending validated
snapshot added about 112 bytes to the storage task, and a 16-entry overlay
added about 104 bytes to the reader store. Each older label-only Library row
added about 68 bytes on the 32-bit target, and the index proof about 108 bytes.
The X3 release at that time had a remaining stack region of 28,504 bytes,
versus 30,280 bytes before the title index, above the former 24,576-byte
stack-check budget.

The current design instead keeps 12 resident Library rows and at most 12
title overlays. Each resident row also carries bounded series, title suffix,
and volume metadata in addition to its display label and physical locator.
Catalog v14 uses the previously reserved record byte at offset 2 for the
normalized EPUB title length, saturated at 255 and stored in the same final
write as the title's provenance; zero means no metadata title. The length
tells the UI whether the 64-byte title prefix and 24-byte ending overlap, as they
do for any title under 88 bytes, and the UI then joins the two into the
whole title. A longer title keeps an omission mark between the two. Boot
rescans a v13 catalog, because its probed rows carry no length and the idle
probe skips rows it has already probed. Catalog v15 changes no bytes. The
probe also takes a volume from a marker followed by a subtitle or a
bracketed note ("Vol. 7: Mist", "Vol. 9 (light novel)") and searches the
stored prefix when the ending lacks one, so v14 rows are rescanned and
probed again. The prefix can end inside a number ("Vol. 1" of "Vol. 12"), so
a number in the prefix counts only when a subtitle or bracketed note follows
it. The record remains 507 bytes. The X3
firmware build enforces a 27 KiB stack safety floor; updated on-device
runtime measurements remain outstanding.

Every Library listing, indexed or live, sorts names in natural order:
ASCII case folded, each digit run compared by value ("Vol. 2" before
"Vol. 10"), and any run of spaces and punctuation equal to any other, so
"EIGHTY SIX, Vol. 2" follows "EIGHTY-SIX, Vol. 1". Exact bytes break the
remaining ties, so only identical names compare equal
(`proto::library_path::compare_names`).

A book row with a volume shows it right-aligned at the row's right edge,
taking only its own width plus a 12-pixel gap, so a single digit leaves the
title more room and a wide volume stays whole. Volumes display without
padding or a zero fraction, so a Calibre `1.0` reads `1`.
The title starts after the selection arrow, without a volume marker whose
number matches (`Vol. 3`, `volume 03`, `Book 3`, `#3`, `(3)`), and is cut at
its end with an ellipsis before the number. Only the marker goes. A subtitle
after it stays ("Series, Vol. 7: Mist" reads "Series: Mist"), and so does a
bracketed note such as `[Complete]` or `(Illustrated Edition)`, unless the
note is the volume itself, has exactly the title's letters and digits, or
was cut off partway by the catalog's omission. A note that adds any words,
such as `(Some Series Complete Edition)`, stays.
A row without a volume gives its title the full row width and cuts it in the
middle, keeping the ending in view. A cut moves back to a word break only
when the word fragment it drops is at most a twentieth of the row (about
two letters), so a title fills its row. When a book's series metadata names the folder
it sits in (the same letters and digits, ignoring case and punctuation), its
title drops the series name it starts with, unless nothing would remain. A
folder name alone does not count as evidence of a series. A row's layout
depends only on its own fields and the folder, so scrolling does not reflow
it. Book details, on the per-book actions sheet, shows the joined title
wrapped to three lines and, when present, the series, volume and file name,
from the resident row with no card access; in landscape the labels sit beside
the values.

On entry, the live FAT folder is counted and its order-independent fingerprint
of `(root, full locator, size)` is compared with the corresponding index
range. This is a freshness check only, never proof of ownership. A mismatch
shows the live filename-ordered listing and requests a catalog refresh; a card
read failure refuses the listing rather than treating a partial walk as a
complete folder. The refresh retains the physical folder and relands by exact
place and size when possible. The filename pager still serves folders and the
stale-catalog fallback. Row selection is resolved again by root, exact locator
and size against the live directory before opening and again after a pick's
rescan; it never uses a title or the catalog row's position as identity. When
no checked index or overlay is available, browsing uses the live filename
order while validation or rebuilding runs. Once the index is ready the app
supplies its current selection and waits for the replacement listing; a new
browse generation fences the old row addresses. If an indexed page
becomes corrupt during display-side paging, its previous row addresses are
fenced immediately. Filename-order pages remain unavailable until a storage
background slice relists the current folder and sends a new selection to the
app. When the selected physical row is still resident it is relanded by exact
place and size; otherwise the cursor safely resets to the top. A failed
repair never allows a stale numeric selection to pick another book.

The resident window holds 12 rows. Indexed page crossings read the compact
index and selected catalog records rather than streaming all catalog records;
folder entry counts the live directory and fingerprints its books in one walk.
On the prepared X3 card with 1,259 catalog entries, the initial background
rebuild took about 32 s across 215 sessions, with a longest slice of 375 ms
(19,144 blocks read and 1,089 written in those sessions). A 200-book entry took
239 ms and 301 reads versus 199 ms and 213 reads with the filename pager; a
deep reland took 271 ms and 330 reads versus 206 ms and 213 reads. In a
1,000-book folder, entry took 576 ms and 722 reads versus 925 ms and 1,029
reads, and a deep reland took 615 ms and 762 reads versus 973 ms and 1,029
reads. Indexed forward, reverse and wrap page
reads took 45–57 ms; filename paging took 99–183 ms for 200 books and roughly
509–992 ms for 1,000. An actual first open of a benchmark EPUB changed its
title and installed an overlay in 76 ms (75 blocks read, five written). The
open and immediate return, including panel updates and concurrent background
work, took 6.48 s (3,083 reads, 198 writes) and 2.10 s (three reads, one write).
These are single-device measurements of the original full-run-checking
implementation, not new `TIX6` performance measurements or worst-case bounds.
Index validation
reads the catalog on load, and rebuilding hashes it again before publishing.
Where the reader is lives in
`app_core::browse::Browse` inside the display task's store rather than in the
reducer's `Copy` state.

A move through the tree either lands with a page of rows in front of the
reader, or browsing is put back exactly where it was: the transaction takes a
checkpoint before it descends or ascends, and restores it when any read the
move depends on will not answer, the page included. Going up finds the
returning name in the walk that counts the parent, so a count that will not
finish fails the move rather than landing on a parent only partly seen. The
relist a scan owes is the same transaction: an ordinary refresh returns to the
root, while a refresh requested by stale folder membership preserves the
folder and its selected place when possible. Either lists it or reports that
it could not, because a card that
answered the scan and then would not answer for the rows is not a card with no
books on it, and a row count alone cannot tell those two apart. All of it
lives in `reader_cache::browse` rather than the firmware for the reason the
publish tail does: a fault arriving after the state has already moved is the
shape that keeps getting written wrong, and it cannot be tested inside a
`#![no_main]` binary. The failure the app hears means
standstill, and it keeps its own depth and rows on that word, so a recovery
that quietly moved the storage task somewhere else would leave the two halves
describing different folders.

A press cannot tell a book from a folder on its own: the app holds a row count,
not a listing. So Confirm and a Back at depth send a row-addressed command
(`ChooseLibraryRow`, `LeaveLibraryFolder`, and the actions sheet's
`ClearBookCache`) carrying the position generation the rows were counted in,
and the storage task answers with the new listing, the catalog row a book
turned out to be, or a refusal. Back while a move is out takes the reader Home
and drops the app's claim to the answer, but storage still makes the move, so
a listing that answers nobody still sets the app's rows, depth and
generation, even with a newer move in flight, since storage resolves that one
from where the older one left it; only its cursor goes unused. An adopted
listing also dismisses an open per-book actions sheet, since its selected row
may now name a different book. That generation, not the catalog epoch, is
what guards a row: the catalog epoch says whether the catalog was replaced,
and a scan whose recovery is unfinished declines to rebuild it while going
back to the library root anyway. A row picked in the folder that scan left
names a different child of a different place, so the reposition retires it and
an unsolicited listing from the newer generation overrules the move. Such a
listing lands wherever the reader is; its rows are adopted there. When another
view owns the shared cursor, an unsolicited relist retains a separate Library
selection for the next visit. A book is resolved by exact root, locator and
size against the catalog, not by counting rows: two independent walks agreeing
on order is not something a card edited between them will honour.

The catalog row that resolution produces is fenced to the catalog it was
resolved in, and the fence is carried on the open it leads to. The answer
crosses a queue on its way to the app and the open crosses one coming back, so
a rebuild in that window would leave a different book sitting under the same
number. Both ends check it, because the answer and the scan's own event can
arrive in either order, and a fenced-out open is refused rather than skipped:
the reader is already on the book they asked for and waiting to hear. Opens
that did not come from resolving a row carry no fence, since their index comes
from the app's own active book and refusing those would refuse a boot restore
whose scan the app has not folded yet.

The app's reading handle is stable for that open; it is not a promise about
where the book sits in the next catalog. Storage resolves an unfenced reader
command using the retained owner (root, locator, size, source identity and
copy ID when known), and stages the verified physical row separately from the
handle. A rescan rebinds the loaded row before restoring a Contents window.
Chapter jumps, page extensions, image work and position writes continue to
name that same book in storage. Under `TouchFirst`, an open SD Reading or
Chapters session is nevertheless invalidated once the app receives the new
catalog epoch (via `Scanned` or a mismatch reply; a dropped `Scanned` notice
does not itself invalidate the session); the reader must select the book again
from Library (or returns to Home if the catalog is empty). A fenced Library
pick still uses its actual catalog row, so a new selection cannot inherit the
old handle's owner. If resolution fails, reading commands refuse rather than
falling back to the replacement row, and an unreadable catalog is reported as a
card fault rather than a missing book.
A proved move rebinds any saved-place hold belonging to that loaded copy,
stopping the wait when its old pagination is no longer usable without letting
a provisional page replace the saved place. If a changed catalog stops an
active touch place wait, storage sends a required mismatch reply during the
scan even when the optional `Scanned` notice is missed. The persistence hold
remains until the reader chooses another place; Type relayouts retain their
separate tagged cancellation reply. When no move was proved, a card that refuses
the rebind's lookup proves nothing about the row, so the wait stays live and an
idle slice retries the rebind before any step reads the row; if the scan proved
a move, the wait stops even when the lookup returns a card fault. Repeated
refusals report the book unreadable, not missing, and keep the hold.

A pick of a book the card holds and the catalog does not (a computer added or
moved books while the device was off) rescans before it answers, and that scan
holds the card, and the bus the panel shares, for about 12 s on a 1,100-book X3
card. So the pick runs in two halves. `StorageTask::handle` writes any
coalesced position, sends `LibraryEvent::Rescanning`, keeps the pick, and
returns an `OwedRescan` token the caller cannot drop without a compile warning. The
display task then paints the Library frame already on the glass with an
"updating the library..." footer, one fast refresh, and hands the token to its
loop as work it owes itself (`storage_loop::owed_work`, ahead of a build
slice): that branch waits the settle interval and then calls
`StorageTask::rescan`, which scans and answers with `Scanned` and the row, or
refuses a pick walked away from (next paragraph). The scan does not run
straight after the note because the note's flush yields, and
a Back or Power pressed in that window has its render or sleep queued by the
time the plate settles; the loop takes display commands first, so the Home
frame or the sleep goes ahead of the 12 s scan. Storage stands down while a
rescan is owed, since it is one command's second half. A `Sleep` refuses the
pick through `StorageTask::abandon_rescan` (a required `RowFailed`) rather than
scanning, sleep being terminal; the pre-sleep drain does the same for a pick it
drains. The app folds `Rescanning` into the pick's wait without asking for a
frame, since one would only run after the scan, and `Scanned` clears it. The
kept pick holds the book's locator in the storage task, which lives in the
display task's future: 152 bytes more of it on both boards, and 80 bytes more
of its poll frame. The owed token is a byte of the future and nothing of the
poll frame, which measured the same before and after the deferral.

The note's refresh is a yield, and the app runs during it. Back is the one
press a waiting pick takes, and from Home the reader can then ask for the book
being read by the row it holds, an unfenced open the scan would renumber
under. So `StorageTask::rescan` first asks the host whether the app still
waits on the pick (`LIBRARY_BROWSE_REQUEST_ID`, which the app task publishes
at every fold that can end a Library wait, before it next yields), and refuses
a pick walked away from without scanning. The answer holds through the scan:
both tasks share the thread-mode executor and the scan does not await, so
nothing the app queued against the old catalog runs against a new one. A pick
the reader waits for scans as before, and a newer pick made during the note
gets its own.

The note's progress rule then fills, repainted at most
every 2 s on a fast refresh from inside the scan's one card session. The scan
calls `Card::with_root_reporting`, and `storage::progress::ScanProgress` turns
what it learns into a percentage: catalog rows written, ledger rows joined,
then, when a move has to be proved, bytes hashed against the moved copy's
length (`upload_store::ledger::AssignProgress`, counted through the SHA
engine), then each carry. The weights are X3 milliseconds from one measured
scan (13.3 s, 8.7 s of it the hash), and a revision of the estimate keeps the
percentage earned, so it only rises; it stops at 99 and the frame after the
scan replaces it. Reports come only between card operations, not inside a
block transfer or a directory iteration, and the rate limit counts from the
end of the last repaint. On the device, `FwCard` built by `card_reporting`
hands the scan a sink that borrows the card's device from the open
`VolumeManager` (`VolumeManager::device`, then `SdCard::spi`), which reaches
the panel bus through `SdSpiDevice`, now holding the whole `Epd`. With SD CS
high it restores the panel clock, and `RescanPainter` redraws only the note
and its rule over a copy of the glass (`ui::app_render::render_library_rescan_progress`:
the rows cannot be redrawn, since the scan holds the catalog and the arena)
and flushes it with `flush_plate`, polled to completion with the display
task's own waker, because the scan holds the executor anyway and embassy-time
files timers only under a task's waker. Then it deselects the panel and
restores the card clock. The volume manager drops its two cached sectors and
its seek checkpoints, its open handles are untouched, and the card, deselected
between operations, carries on. A repaint costs about 380 ms on the X3, so a
13 s scan pays about 1.5 s for five of them. The planner gates it
(`RefreshPlanner::rescan_progress_frame`): only over the note, only rising,
and only on a fast refresh or the one-flicker clean a FullEveryTen policy has
come due for. The paint runs at the bottom of the scan's hash, the deepest
point of the scan: about 24 KB with the display task's poll frame, against the
X3's 32 KB stack region.

Behind that list, `/READER/CATALOG.BIN` (v15: `X4CT` magic, u16 book count,
507-byte records with a cached 16-byte `BookId`, bounded series, title
suffix and volume fields, and the title's length) is the whole book set, and stays what the orphan
sweep judges against, the wifi shelf listing, and what a chosen locator
resolves against. Firmware streams it `LIBRARY_WINDOW` (12) entries at a time
instead of holding the whole list in RAM, so library size is bounded by the
card. That count field is also the library's
ceiling: 65,535 books. A card holding more fails the scan rather than
committing the first 65,535 as a complete catalog, since every reader treats a
committed catalog as the whole book set, the orphan sweep included. The currently open book sits in a separate
`active_entry` so the reading path never depends on where the list is
scrolled. On boot/refresh, firmware first loads a window from the cached
snapshot, then refreshes `/BOOKS` and card-root discovery in a storage
command, streaming the fresh catalog out in batches without ever holding it
whole. Discovery skips dot-prefixed entries, so the AppleDouble sidecar
(`._<book>.epub`) Finder writes beside every file it copies to a FAT card is
not catalogued as a phantom, unopenable duplicate. The scan and the folder
listing read long filenames through a buffer sized to the FAT maximum,
because an entry whose long name does not fit is presented under its short
name, and the sidecar's short name (`_BOOK~1.EPU`) no longer carries the
dot that identifies it. A long name longer than a locator component (128
bytes, against FAT's 255 UTF-16 units) is classified by that name but
addressed by its 8.3 alias, which is unique in its directory: browsing
lists the entry under the alias and the catalog records the same locator.
The resolver reads long names through a buffer exactly one component long,
gets such a name back empty, and matches the alias instead. A book listed
this way shows its EPUB title once the metadata probe reads it; a folder
shows the alias. Entries are labeled with the book's real title from its cached
`BOOK.BIN`, falling back to the stored original-filename label for uploaded
8.3-named books, then to the prettified file stem. That label sidecar is filed
under the 8.3 alias alone, and an alias is only unique inside one directory, so
it is read only for the two flat positions the upload scheme that wrote it
could reach: directly under `/BOOKS`, or the card root. A book in a folder a
reader made on a computer takes the file-stem label instead, rather than a name
belonging to whichever file the matching alias came from. Each fresh catalog write
also sweeps `CACHE2` and reclaims caches whose stored source identity no
longer matches any catalogued book, deleting the data files and the emptied
directories while leaving the durable state files intact. Files renders the current
snapshot immediately. It may show “Library unavailable” before any successful
cache/scan, and “No books found” only after a completed scan proves the card
has no EPUBs.

Boot keeps a catalog that still loads, so a card edited on a computer while
the device was off has a snapshot older than its contents. Browsing walks the
card and shows the edits; the catalog is what has to catch up. A row the card
lists and the catalog cannot resolve is taken as proof of exactly that: the
scan runs, the listing is rebuilt, and the reader picks again from a list
that now opens. Only a card that changed pays for it, and only once per
change, which is what keeps an unchanged card on the warm snapshot. The boot
restore checks one file, the saved book's, at its snapshot locator. A file of
the snapshot's length restores as it is. No file there (a move or a delete)
or one of another length (a replacement) means Continue would answer from a
cache the card no longer backs, so the restore sends nothing, queues the
scan, and runs once more after it, as a boot with no snapshot does. A move
the scan proves is then the book Home continues; a deleted or replaced book
finds nothing, so only the settings come back and Home falls back to the
first book the scan found. The restore sends nothing before the scan, the
settings included, because the app saves new settings at once under no book,
and that save would overwrite the identity the scan needs to prove the move.
A scan that fails leaves the old catalog standing, row included, and Home
may still name it, so the row is marked as one the card does not back: an
open of it reports the book unreadable instead of answering from its cache,
until a scan that lands replaces the catalog and the mark with it. A
replacement of exactly the same length passes for the book itself, since
the identity is the path and the size. A card that will not answer is no evidence, and the restore goes ahead from
the snapshot. Only the saved book is checked at boot: a move of any other
book is still proved by the pick that finds it.

An empty snapshot is the exception. Its "No books found" note is drawn in
place of the rows, so a book copied on while the device was off could never
be picked, and that pick is what would start the scan. Boot treats a snapshot
that lists no books as a miss and rescans, so a card with no books scans its
empty shelf on every boot, which costs next to nothing.

A cache key is derived from where a book is, so tidying one into a folder on
a computer re-keys it away from its own reading position. Recognising that as
a move rather than a deletion is a question about *which copy* a file is, and
the firmware has no fact that answers it. Bytes say which book: a card can
hold two copies, and deleting the one being read leaves the other agreeing
perfectly. The FAT chain says which cluster, and clusters are reused: delete
a book and a file written afterwards can be handed its first cluster, so
equality with a recorded cluster number cannot separate the file that kept it
from the file that inherited it.

So the sweep establishes locator-loss semantics and stops there. A claim
whose locator still resolves and still keys here is live. A claim whose
locator cannot be read is unresolved, and the directory is left exactly as it
is, because an I/O failure is not evidence that a book departed. A claim
whose locator is definitively gone retires: the cache is reclaimed, and the
reading position stays in its directory, waiting for the book to come back to
where it was.

Only the scan proves a move. A catalog rebuild matches a departed ledger
record to a new row by size, then by hashing the row's bytes. A proved move
carries the legacy reading position, the pagination
(`reader_cache::files::carry_for_move`) and the saved reader state to the new
key. The new claim's evidence is the digest the scan already computed, so the
book is hashed once.

The pagination moves by directory entry, through the fork's batched
short-name `move_files_in_dir`: each resident layout's sections, sixteen
names per batch, then the content stream, the chapter list, the
image index and the two image packs, and `BOOK.BIN` last and alone. The cover
thumbnail (`COVER.BIN`) is not carried: it stays in the departed directory
and is freed with it, and the idle cover pass makes it again under the new
key. Older firmware did carry a file of that name, and a
carry it left cut can hold the cover under both keys on one chain, so the
paths that settle a cut carry still unlink that name. A batch walks each directory twice whatever
its size, where a move per name walked six times, and writes each source
block once and each destination block twice: the new entries first under a
free mark, then the mark lifted, so a sector the card took only the front of
shows a free slot or a whole entry, not a name over another file's cluster.
The index's single move writes its entry the same way. Each batch links
every name before unlinking any. A carry cut
short leaves the new key with no index, and the old key with a gap the
loader already handles. The headers of the sections, the content stream, the
chapter list, the image index and the book index each name the `(source_hash,
size)` of the book's place, and loaders refuse a header for another place.
So the carry then rewrites that one header sector per file, sections first
and the index last: an index that reads under the new place vouches only for
sections that do too.

Firmware before layout-named sections wrote `S000.BIN`..`S999.BIN`, which no
index names and no layout counts. The carry frees those in the departed
directory instead of moving them, and a finished build's orphan prune frees
any it finds. Both run with the directory's carry markers settled, so a
name sharing a chain with the other side is unlinked, not freed. Their
listing passes are budgeted for a full book under each resident layout
plus every name of that shape, `S000` through `S999`, so a directory at
that size still settles in one carry or one prune.

The carry runs inside the identity join, before the ledger commits the move,
so a reset retries it. It leaves the departed directory's claim in place,
since the retry reads it. A refused carry does not fail the scan: the copy
keeps its `BookId`, whatever was not carried is lost to the new key, and
the book builds again. A FAT move is two writes, and a cut between them
leaves one chain under two names. While a carry is in flight each side holds
a zero-length marker naming the other, `<new key>.MVD` in the departed
directory and `<old key>.LNK` in the destination. Any reclaim of a marked
directory first removes the names the other side also holds, then frees the
rest, so one name survives per chain.

The library ledger,
`/READER/LEDGERA.BIN` and `LEDGERB.BIN`, adopts every physical EPUB the scan
catalogues under a `BookId`: sixteen random bytes from the hardware RNG,
minted once, derived from nothing on the card, and bound by the ledger to the
root, locator and size the copy had when it was adopted (`proto::identity`,
`upload_store::ledger`). Every catalog row caches its id, so the reading path
does not open the ledger. A catalog rebuild joins its fresh rows to the
ledger by place: a row a live record names by root, locator and size keeps
that record's id, every other row is minted one, and the new records are
committed as a ledger generation before the catalog header lands, so no
committed row carries an id the ledger could lose. Two byte-identical files
are two ids with independent state. A copy moved on a computer is matched
back to its record by the search described below, and the record of a copy
that has simply gone stays as a missing book meanwhile. Each record counts
the consecutive scans its place has been missing; a missing record is carried
for eight such scans and then left out, and missing records are the first to
go when a generation would not fit beside the live library, so the ledger
stays near the size of the library rather than of every book that ever
passed through it. A card emptied of books is a scan with no rows, and it
ages every record the same way. A scan that changes nothing writes nothing.

The ledger is durable state where the catalog is a cache, so it is written
the way positions are: whole, to the side that is not live. Records go down
under an all-zero placeholder header and the file is closed at its final
length; then the real header is written over the placeholder in a second
open, so a generation with a header is a generation with all of its records.
Which side is live is kept in a third file, `/READER/LEDGER.JNL`. While a
rewrite lays the target's records down it still names the side that stands,
so whatever the target held before is not consulted; once the records are
down it says which side is being written and what stood on the other; and
after the new header has landed and read back it says which side is live and
what its header is. The journal is two sector-sized slots written
alternately with a sequence number, as `RECLAIM.JNL` is, so a write torn by
a power cut damages the slot being written and the entry before it still
reads; falling back one entry is safe because a generation's ids reach a
committed catalog only after the journal has named it live. A torn write of
a target's header reads the same way: under a journal that says the side is
being written, a target that is not the committed, whole generation expected
is a commit that did not land. A reader believes only what the journal
accounts for. The side it names as
live must hold the header it recorded; during a rewrite, the target is live
if its header landed with the generation after the one that stood, and
otherwise the side that stood is, if it still holds exactly what was
recorded. The generation chosen is then checked for length and every record.
Anything else refuses: a live side that is empty, missing, or under another
header, a header or journal this build did not write, a header or journal
of a version it does not read, or ledger files with no journal beside them.
Those states are the loss of durable identity rather than an interrupted
write, and the side that is not live is missing every id the live one added,
so taking it would re-mint those and orphan whatever comes to hang from
them. The scan asks the ledger before it touches the catalog, so a refusal
leaves the committed catalog serving the shelf as it was and stops only
rebuilds, until the intact records are salvaged by something explicit. The
join stages six-byte `(hash, row)` keys in the scan arena behind one bit per
ledger record and reads the ledger once per 2,730 rows, so a rebuild costs
one sequential pass over the ledger plus one row read and one 16-byte write
per matched row, rather than a file open per book.

A place has one file, so the copy at it has one id: publishing a record for
a place, or moving one to it, drops any other record naming it, since the
caller has just proved which copy is there. Without that, a book deleted on
a computer and uploaded again left the deleted copy's record naming the name
the upload had just taken, and both records stayed live for ever, with the
scan choosing between them by ledger order rather than by evidence. A ledger
that arrives with a place named twice anyway, which this writer does not
produce, gives the row to the first record in ledger order and stops
treating the other as naming anything, so it ages out on the ordinary
retention schedule and the ledger comes back to one id per copy on its own.
While it lasts, that record has no place to give, and neither has the
record of a book a computer replaced with one of another size, which is the
ordinary way to reach the same shape: the row stops matching the old record
and is minted an id of its own, so the old record is carried as missing at a
name the new copy holds. Asking where the displaced id is answers with
nothing rather than with the other copy's file, while the id that holds the
place answers with it. A place belongs to the record the last scan matched
to it, which is the record with no misses, and a place another id holds is
not an empty place a copy can come back to. Resolving one copy's state
against another copy's book is the merge that costs more than the copy.
Both records stay in the ledger, to be matched by their bytes or aged out
with everything else the card stopped holding. Two records that are both
missing keep their places, neither being the one a scan chose.

A copy moved or renamed on a computer is found again rather than adopted as
a stranger, when the card says enough to prove it. The scan already knows
which records named no row and which rows no record named, so the search
runs between those two sets alone: a shelf that did not change reads no
book, and a stable file is not read again to prove what the join matched by
place. Size narrows the candidates and the recorded digest decides, since a
name and a length are not a book.

Most of a library has no digest in the ledger, since a scan adopts a book
without reading it and reading a whole card to adopt it would cost hours for
a move that may never happen. So the open book's bytes are read instead, once
per copy, and recorded in the claim on the cache directory it keeps its
reading place in. The read rides the same background slices the spine walk
uses rather than standing between the reader and their first page: a book is
megabytes and this card gives up around 550 kB a second, so a large one is
the better part of a minute. It follows the book that is open, by root,
locator and length rather than by row number or cache key: a rescan
renumbers rows, and a cache key is 28 bits of a hash that two books can
share, either of which would leave a book unread on another book's account.
A reader who moves on takes the reading with them, and the copy they left is
read again whenever it is opened again. Nothing depends on it finishing, and
a partial read records nothing.

That directory is named for the place the record still names, so the search
asks it for any copy the ledger says nothing about: a book that has been
read can be found again, and one that has not cannot, which is the same rule
the reading place it would carry lives by. A claim naming another book is no
evidence about this one, since a cache key is 28 bits of a hash and two
books can land on one and the same directory.

What a claim says is copied into the copy's own record on the scan that
first misses it, whether or not anything turned up to compare it with. The
cache is a cache: a departed book's directory is what the sweep tidies away,
and the ledger is where identity lives, so once the library has learned what
a copy is, an ordinary tidy-up cannot make it forget. Without that, two
identical copies could lose one of their two claims and leave the other
looking like the only book those bytes could belong to.

So what a copy *is*, for a book the library adopted without reading, is the
bytes seen at its own place while that place looked unchanged. A computer
can put a different book of exactly the same length at that name, which the
join's cheap filter cannot see and no later reading can undo, since nothing
on the card ever said what the first book's bytes were. The copy then takes
the bytes that were read there, and a move carries its id and its reading
place to wherever those bytes go. That is a deliberate rule rather than an
oversight: the alternative is reading every book as the scan adopts it,
which is hours on a full card for a move that may never happen, and the
cost is bounded by what the caches already do, since a same-sized
replacement at a stable name reopens the old book's cache and resumes its
place today. The rule makes that durable across a later rename rather than
inventing it. A copy that arrived as an upload is not in this position: its
bytes were read as it landed.

A copy nothing recorded the bytes of is left missing while the file that
appeared is adopted in its own right. Ambiguity is left alone from either
side: two missing copies of the same bytes, or one missing copy and two
files holding them, are copies no file can be told apart by, so their places
stay as they are. A scan decides a length or leaves it alone. Every
unclaimed file whose length a missing copy has is read, so one match
means one match. There is no reading budget to run out of and
nothing carried to another scan. Bounding that reading instead would mean
deciding on part of the evidence, or keeping a half-finished question
somewhere, and a question that outlives a scan wants a journal of its own
rather than a state spread through the catalog, the ledger and the cache.
What a card costs a scan is therefore the reading of every file whose length
changed hands, which is the size of the reorganisation rather than the size
of the library: measured on the X3, a whole-file read and hash runs at about
580 kB a second, so a book of eight megabytes costs fifteen seconds to prove
and a card nobody reorganised costs nothing at all. A file the card would not give up costs its whole length:
what the files of that length hold is not known well enough to say which
copy any of them is, so those copies are left alone and the files adopted
in their own right.

One scan repairs as many copies as the scan arena holds, which bounds the
memory rather than the evidence: every missing copy's digest is compared
against the ones being carried, so a twin past the end of the table still
refuses the repair.

A repaired locator on its own would leave the reader's place behind, since
a position is filed under the place a book was read from. So the scan
reports each copy it finds again, before it writes the ledger, and the
firmware carries the position from the old directory to the new one,
reusing the digest the scan computed to say what it is vouching for. Reporting
before the write costs a reset nothing: the record is still missing and the
row still unadopted, so the next scan finds the same move and carries the
same place again. A card that refuses the carry itself is the one case this
bridge does not cover: the copy keeps its id and loses its place, rather
than the scan failing over a cache write. The bridge goes when positions
hang from the id, at which point a repaired locator keeps the place with
nothing to copy.

Positions and caches still key by place, and the mapping they will move onto
is what exists now: a place resolves to the id that owns it
(`upload_store::ledger::find_record`), an id resolves to wherever that copy
has got to (`find_by_id`), and the open book carries its id in RAM beside
its locator (`ReaderStore::active_copy_id`), so a rename moves the answer
without changing the question and a copy the last scan missed still answers,
saying how many scans have missed it. Two byte-identical copies are two ids
whose records, sizes and digests move independently, and whose positions are
filed apart because a cache directory is named for a place. The format
change that files a position under its id belongs to the reading-position
work, which moves the page index onto a content anchor in the same
migration: one migration of the position file rather than two.

A managed replacement, an upload landing under a name the shelf already
holds, is the one case where a copy's bytes change under its id, and it
spans two transactions: `INSTALL.JNL` swaps the bytes, and the ledger has to
be told. `/READER/REPLACE.JNL` bridges them. Before the installer writes
`INSTALL.JNL` it publishes an intent there naming the copy's id, the place
the install lands spelled as typed, what stood there (nothing, a predecessor
whose bytes were not read, or one whose digest was read in this session) and
the exact spelling it stood under, and the digest of the bytes staged to
land; the intent stands after `INSTALL.JNL` clears and is cleared only once
the ledger record has been rewritten under the same id with the new size and
digest. What the ledger recorded of the predecessor's bytes is not promoted
into the intent: a computer may have replaced the file with another of the
same size between transactions, which the ledger cannot see, so the
installer says "unknown" and only a caller that hashed the predecessor says
"known". Recovery resolves the intent after the filesystem journals have
settled, and asks the card rather than the record which side won, by hashing
the destination: the new digest is decisive; a known predecessor is
recognised by its digest; an unknown one as any file that is not the new
bytes, which the sole-writer contract makes sufficient; and where nothing
stood, nothing standing is the old landing. Anything else keeps the intent
and refuses, and while it stands no scan adopts and no other change to the
shelf begins. In the session that ran the install the landing is known from
the install's own proof that the destination is on its chain at its size, so
nothing is hashed twice. Names match by FAT's rules on the card and exactly
in the ledger, so an upload spelled another way replaces the copy the installer
found and respells its place, and a rollback puts the predecessor back under
the spelling typed; settling moves the record to whichever spelling the file
ends up under. A book with no long name is found by its rendered alias, the
name a listing shows it under and the locator the library adopts it by, so
it is replaced under that name and keeps its id like any other. Anything
else answering to the name where the upload would land refuses it before
anything is journalled or moved: two entries answering alike, whichever of
them the upload spells, or a folder carrying the name, which unpacking an
EPUB on a computer leaves behind. FAT gives a directory one namespace over
long names and aliases together, with case ignored, so the landing would be
refused by whichever the install had not taken, and the rollback after it,
halfway through. A ledger with no room for a fresh copy's record lets a
missing copy go to make it, chosen when the intent is published from the
records the last scan found missing and verified absent then, which the
sole-writer contract keeps true while it stands; with none to let go of, the
install refuses before anything is journalled. The file is two slots like
the ledger journal, so a torn publication is an install that has not begun
and a torn clear is an intent resolved again. No id or digest enters
`INSTALL.JNL` or `RECLAIM.JNL`: the filesystem transaction decides what the
card holds, and this one records what that means for identity.

```text
/READER/CACHE2/E<hash>/BOOK.BIN
/READER/CACHE2/E<hash>/TOC.BIN
/READER/CACHE2/E<hash>/COVER.BIN
/READER/CACHE2/E<hash>/CONT.BIN
/READER/CACHE2/E<hash>/IMAGES.BIN
/READER/CACHE2/E<hash>/IMGL.BIN
/READER/CACHE2/E<hash>/IMGP.BIN
/READER/CACHE2/E<hash>/SECTIONS/S000.BIN
/READER/CACHE2/E<hash>/SECTIONS/S001.BIN
/READER/CATALOG.BIN
/READER/FONTSAVE/<family>.L<size><weight>
/READER/FONTSAVE/<family>.M<size><weight>
/READER/INSTALL.JNL
/READER/LABELS/<stem>.TXT
/READER/LEDGER.JNL
/READER/LEDGERA.BIN
/READER/LEDGERB.BIN
/READER/PROBE.TXT
/READER/REPLACE.JNL
/READER/ROLLBACK/<txn>
/READER/UPLOAD/<txn>
/READER/STATEA.BIN
/READER/STATEB.BIN
```

`BOOK.BIN` holds a `BookV2Header`, one `BookV2SectionRecord` per section (spine,
start page, page count, partial), TOC records, and a string blob for title,
author, and TOC titles. Section files hold a `SectionV2Header`, page records,
block records, per-block paragraph flags, and the UTF-8 text blob of that
section's pre-wrapped lines. A line marks a style change with ESC and a style
digit, so the build drops ESC and the other ASCII control characters from book
text; lines built before it did (cache v44) are rebuilt on first open.
`TOC.BIN` is a per-book chapter-list sidecar for the Chapters overview,
distinct from the TOC records inside `BOOK.BIN`. Unlisted non-navigation spine
items (such as standalone illustration plates or split continuation files) are
interleaved into `TOC.BIN` in spine order as synthetic sub-sections indented
under their parent chapter (`level = min(parent_level + 1, 3)`, or level 1 for front matter),
with titles synthesized from their filenames (cache v49, `TOC_FILE_VERSION` 3).
When authored TOC links are out of spine order, their original order is retained
without synthetic insertions. Empty-href and utility navigation items
(`toc.xhtml`, `nav.xhtml`) are omitted. The 128-entry resident TOC retains
the first 128 on-disk chapter positions; when its 4 KiB title buffer fills,
later resident titles may be empty but keep their chapter-page targets.
The Chapters overview still loads the complete titles from `TOC.BIN`. In
the Chapters view, authored chapters (`level == 1`) are presented by default
and sub-sections (`level > 1`) are collapsed; pressing the top side button
(`PagePrevious`) expands or collapses the highlighted parent in place, marking
collapsed parents with `▶ ` and expanded parents with `▼ `. Entering Chapters
while reading inside a sub-section automatically expands that parent.
`CONT.BIN` records the build's `push_block` stream — the settings-independent
half of the work — so a type-settings or orientation change replays it into the
same sink instead of re-reading and re-parsing the EPUB. `CONT.BIN` is purely an
accelerator: its header only says `complete` once a whole book has been
captured, and any read or decode failure deletes it and falls back to the EPUB.

The cache write stage fills the remainder of the current 512-byte SD sector
before writing whole sectors. Section headers, records and text share one
stage; aligned bulk text bypasses the stage. BOOK.BIN uses the same path for
its records and labels. CONT.BIN reuses its caller-owned sector buffer,
including after a progressive build resumes at a non-aligned offset. A
suspension or final flush can still write a partial sector, and the final
content header is still rewritten only after the payload is flushed. This
changes I/O boundaries, not the cache bytes or versions.

Parser fixes that retain overlong runs retire book and section caches with
their captured streams (cache v35), and old reading anchors (content stream
v2), because the corrected block sequence changes offsets. A first open
rebuilds from the EPUB, and old anchors are refused through the existing
position fallback. Hiding an element only for a real `hidden` attribute,
rather than for the word anywhere in its tag, retires them again (cache v37,
content stream v3) for the same reason. Decoding a streamed tag's bytes as
UTF-8, rather than one character per byte, retires them once more (cache v38,
content stream v4). Skipping XML comments through `-->`, rather than to their
first `>`, retires them again (cache v42, content stream v11). Finding
`container.xml`'s rootfile through the same tokens, so a commented-out one is
skipped, retires them once more (cache v43, content stream v12). Balancing
self-closing XHTML elements immediately retires them again (cache v45,
content stream v13).

A cold build does not run to the end before the reader sees the book. It
publishes as soon as the section holding the requested page is written, marking
`BOOK.BIN` partial, and finishes the spine in slices from an idle branch of the
display task's loop — so the first page arrives in about a second rather than
after the whole walk, and every other task keeps getting scheduled meanwhile.
Only the pages built so far are addressable until the walk finishes, and the
index says so in two separate ways: `partial` means pages are missing, while
`resume_spine` names the spine item a walk meant to come back for. The second is
what keeps a build interrupted by sleep from capping a book forever — the reader
is clamped to the advertised page count and so can never ask for the first
missing page, so an index nobody is still building is refused on the next open
and rebuilt (progressively again, so the first page still arrives quickly).
While the walk runs, `BOOK.BIN` is rewritten only every 16 sections, so it
trails the sections already written beside it. An open that reloads the index
meanwhile, such as a section crossing or a chapter jump, takes the section
records from the walk the scratch is holding rather than from the file. The
suspend, announce, and partial-index policies are host-tested in
`app-core::storage_loop`, beside the open and sleep sequences.

The active firmware state keeps only loaded book
metadata, the full section index, the active section's page/block records and
text bytes, and small ZIP/XML scratch buffers. Spine XHTML members of any size
stream completely through the resumable block parser in bounded inflate
windows, so chapter content is never truncated by scratch-buffer limits.
`STATEA.BIN`/`STATEB.BIN` store the encoded `AppStateRecord` in alternating
checksummed generations (`proto::durable`), so a torn write never destroys
the last good position; a legacy `STATE.BIN` is still read as a fallback.
Record version 2 and later include the
SD source size and path-derived hash so boot restore can map saved progress
back onto the scanned SD catalog instead of trusting a volatile list index.
The current version 3 also persists the type settings (font size and line
spacing).
Version 6 adds the identity of the chosen SD font pack, eight bytes before the
checksum, so the record is 44 bytes where versions 4 and 5 are 36. An older
record is still read and names no pack: its custom family means the pack in
`CUSTOM.FNT`, or the first pack listed. The first save after an upgrade counts
the older record as the live generation: it goes to the other file and numbers
on from it, so the old state is there until the new one has landed.

### SD font packs

`/READER/FONTS/` holds up to eight packs, each a `.FNT` file with an 8.3 name
(`proto::font_pack`). The scan (`reader_cache::files::scan_font_packs`) walks
the folder for names, eight at a time in name order, and reads only each
file's 64-byte header, until it has eight packs or runs out of names.
`ReaderStore` keeps each pack's identity and file name, and the list order is
file name order. A file that is not a whole pack, a header that counts more
faces or name bytes than the file holds, and a second copy of a pack are passed
over. When the card refuses a read, the scan runs once more. If the
card still will not say what the folder holds, the list stays as it is, so a
passing fault does not cost the reader their typeface. At boot there is no list
to keep, so the reader sees Literata if the saved pack was not read.
`ReaderStore::unlisted_font_pack` then holds the saved identity, and saves go on
naming it, so the next boot that reads the pack restores it. The hold ends when
a scan reads the whole folder without finding the pack, or when the reader picks
another typeface.

`TypeSettings::pack` names the layout's pack by its place in that list, so a
pack change travels with the layout through a relayout and its rollback. The
card and the app agree on a pack by identity: the state record stores it, and
`storage::book_build::typeface_of_record` turns it back into a place at boot.
A missing identity falls back to Literata and keeps the reader's place. A
rescan that moves or removes the chosen pack does the same
(`LibraryEvent::CustomFont { count, kept, list }`). It also marks the pack lost in a
rollback held by either side (`display::font::LOST_FONT_PACK`), so a relayout
that fails after the rescan does not go back to the pack now at that place. The
reader gets the unreadable-book page and Literata, as when the pack is gone.
Everything else that names a pack by place is settled by the same rescan. A
page's layout stamp is marked lost, so its number is not reused in the pack that
took the place. Settings the card has refused follow their pack to its new
place. The app reopens the current page in Literata at the saved place. It does
the same for a chapter jump that was queued behind the scan and landed in the
pack that took the place.

The page owed to the card is saved before the packs are listed again, while its
number still means something. If the card refuses that save, the refresh stops
there, the old list stands, and a background slice tries again. After a scan
that takes the layout's pack, `ReaderStore::layout_pack_lost` holds until the
next layout is adopted. Page numbers sent in that time are not saved as the
book's place.

`list` numbers the pack list and moves when a place in it is lost. The states
the app sends carry the number they were made under (`PersistedAppState::font_list`),
and so does an open (`StorageCommand::OpenBook::font_list`).
Storage reads a place from the previous list only if that place kept its pack,
and as Literata otherwise. An open that names a place that changed hands is set
in Literata at the saved place, so the state it saves does not name the pack
that took the place. The event says only what changed since the last scan,
so it is one of the events the channel must deliver.

One pack's face records are resident. `storage::book_build::adopt_layout`
reads the layout pack's faces when the layout is set. Until they are resident
`ReaderStore::custom_font_identity` is zero, so pages measured without the
pack are not cached under it. When the faces cannot be read, the page is both
measured and drawn in Literata. They are not asked for again until the layout
next changes or the device boots, because reading them under a layout in use
would count its pages again under the page number the reader holds. One pack's
display name is resident too, read by the display task before it draws Settings
or the Type sheet.

`COVER.BIN` is the book's cover thumbnail for the same cache key, made by the
firmware and drawn on Home and the sleep screen (see Covers).
`ReaderStore` holds no cover pixels, only a flag that the loaded book's file
is settled.

### Pictures

A book's PNG and JPEG images are drawn on the panel as 1 bpp halftones,
decoded on the device, by `proto::image` (decoders, ditherer, fitting, the
index and pack formats, the tokens) and `storage::{book_images, image_decode,
image_session, page_images}` (the card side). Baseline (`SOF0`), extended
sequential (`SOF1`), and progressive (`SOF2`) JPEGs are supported; everything else
an `<img>` or `<svg>` names, and any image the decoders do not take (interlaced
PNG, arithmetic/lossless or CMYK JPEG, anything over the pixel caps), keeps the
alt text it always had.

A user-settable `Images` (`ImageMode`: `display` default, `placeholder`, `suppress`,
packed into bits `1..=2` of `AppStateRecord` byte `31`) controls image decoding
and reading layout:
- `display` (default): decodes and draws all supported images using full
  multi-scan AC reconstruction (`proto::image::jpeg::decode_from_reader`) for
  progressive (`SOF2`) JPEGs across up to 10 luma scans and 10 Huffman table
  slots inside `READER_XHTML_SCRATCH` (with sequential `SOF0`/`SOF1` fast path
  and DC-only fallback when scan/table budgets are exceeded). Stored JPEGs read
  directly from the ZIP archive; deflated JPEGs spool once into `SPOOL.TMP`
  like PNGs. Successful full reconstruction is `DecodeStatus::Decoded`;
  budget-limited DC-only fallback is `DecodeStatus::DecodedFast`, a usable
  terminal result until a later image-index version bump enables a retry.
- `placeholder`: preserves the exact illustrated layout, image boxes, and page
  numbers of `display`, skips image decoding and pack reads, and draws labeled
  placeholder outlines instead.
- `suppress`: sets `TypeSettings::suppress_images` (`reader_layout_config` bit
  13 / `layout_key` bit 7, alongside a bumped `LAYOUT_KEY_COUNT = 256` in
  `reader-cache`), omitting image blocks and inline image tokens during layout
  and pagination while keeping `CONT.BIN` and `IMAGES.BIN` complete so toggling
  back and forth between `display` and `suppress` resolves the saved
  `ContentAnchor` (`POSA`/`POSB`) onto the reflowed page without re-parsing EPUB
  XML or disturbing reading position.

`IMAGES.BIN` (v4) is the book's image index, built beside its cache the first time
the book opens: one 64-byte entry per image entry in the EPUB's ZIP central
directory (its name hash, local-header offset and sizes), filed by hash
behind a 257-way fan-out so a lookup is two reads. Every entry is probed at
that build (the first 512 bytes of the image, inflated for a deflated
entry) for its format and size, since the walk below is one pass over the
spine and must know at the first `<img>` whether the image is shown. The
walk then resolves each `src` through `ImageParagraphSink` ahead of the
`CONT.BIN` capture: a shown image is one block (an image block, fitted to
the page box, or an image inside its line when its block height would stay
within 128 rows in both orientations), recorded in `CONT.BIN` with its slot
and source size, so a replay refits it for another page box without the
index. The walk's own layout and every replay fit the same way
(`ui::reading::fit_image`, `fit_inline_image`). An image inside a justified
line is one of the line window's words, measured by its width, so a repair
breaks the lines around it again as it would any others, and the line
justifies as a text line does, its gaps judged by `justify_inline_extra`,
which does not cap them at two spaces. A shown image takes one byte
of the content stream; its placeholder would take its alt text and one, as
before (content stream v16, cache v52, layout v28, image index v4).

Decoding fills one append-only pack per orientation, `IMGL.BIN` and
`IMGP.BIN`: a 16-byte record header (`X4PK`, the image's hash, its fitted
size) and its 1 bpp rows, and the index entry's per-orientation state says
whether the image is decoded there and where its record starts. A decode
streams the image out of the EPUB by its local-header offset: a stored
entry straight from the file, while deflated JPEGs and PNGs first
inflate into a spool file (`SPOOL.TMP`, capped at 4 MiB). JPEGs read that
file at random offsets for progressive scans, whereas PNGs decode it
sequentially. Every buffer is carved from the
EPUB scratch, idle whenever no spine is being laid out
(`ReaderCacheScratch::image_parts`), so pictures add no static RAM. The
index is written only once the record's rows and the pack's new length are
on the card; a decode that stops part way (a press, a card fault) leaves an
orphan tail that nothing points at, and a pack filled mostly by orphans is
started afresh.

The index header names the page boxes its decodes are fitted to, which differ
between boards. A card from another board keeps its content stream and may keep
its pagination, so no build runs that would make the index again. The first
decode or cover pass refits it instead after opening the cache directory as a
writer (`open_v2_book_dir_for_writer*`, checking its claim and settling any cut
carry before reclaiming packs; `book_images::open_book_images_to_decode`,
`proto::image::index::prepare_refit_image_index`): it checks `gives_way` and
the session budget between block runs, forgets every decode, stages the new
header and fan-out in `IMGREF.TMP`, overwrites sector 0 of `IMAGES.BIN`,
reclaims both packs, and removes `IMGREF.TMP`. Probes, inline marks and
reading places hold on any board and stay, so the EPUB is not read again until
an image decodes. Stopping early leaves sector 0 untouched, and a torn sector-0
write recovers from `IMGREF.TMP` on the next open.

Decodes are scheduled by the storage task. An open or a chapter jump decodes
the images of the page it is about to announce first, giving way to a press
or a newer request (the page is then announced as it is, placeholders and
all). Between commands the background slice runs an image pass before any
walk slice: the window around the page on screen (three pages ahead, one
behind, the page itself), listed from the store for resident pages and from
section files for the rest; once the walk is over, the rest of the book
nearest the reader first. Each pass is one SD session bounded at four
seconds and checks `Host::button_presses` (the input task's running count)
between pieces of input and between output rows, so a press waits for one
decode step. What a pass settles is noted in the store (`images_settled`),
so a page whose images need nothing costs no session; the note is forgotten
when the book, its layout or its index changes. A window pass that decoded
an image on the page on screen announces the book again, so the picture
replaces its placeholder.

A page that shows an image is drawn from inside an SD session, as a page in
the custom face is: `storage::page_images::draw_page` reads each image's
entry and record header, checks the record against the rect layout reserved
and the pack's length, and streams its rows through the XHTML window into
`Framebuffer::blit`, which turns pack rows (MSB-first, logical orientation)
into the frame's native rows for each hold. Anything that does not check
out draws the placeholder. The custom face draws the images inside its
lines the same way. A frame that shows a picture, an image block, takes the
full refresh (`RefreshPlanner::mode_for_frame`): a halftone is a field of
isolated pixels, and the one-flicker clean left the text it replaced
ghosted over it on the X3. The frame after it takes the clean, which is
enough to keep the halftone's ghost out of the text. A gray page on the X4 Pro
is the exception and takes a normal turn (see Gray faces). Images inside lines
(symbols set as images, initials) are too small to ghost and keep the
ordinary refresh, though not the X4's shortened quick turn.

The index and packs are carried with the rest of the cache when a move is
proved: any staged `IMGREF.TMP` is recovered or discarded under the departed
identity first (since `IMGREF.TMP` is not carried), the index header is
restamped with the new identity in place
(`proto::image::index::restamp_image_index`) and keeps its own page boxes, and
the packs move untouched, so nothing is decoded again unless the card also
changed boards. A spool left behind is reclaimed with the donor directory.

Reading and chapter navigation typography use generated Literata bitmap assets.
The host generator downloads OFL Literata TTFs and emits Latin-1 glyph
metrics/bitmaps for Regular, Italic, Bold, and BoldItalic. Firmware does not
rasterize TTFs on-device. Glyphs are rasterized in FreeType's monochrome mode
rather than antialiased and thresholded, and the glyph box is taken from that
same mode so the stored metrics describe the stored bitmap. The box is a
pagination input — the wrap reads `x_offset + width` — so changing how it is
derived is a `READER_LAYOUT_VERSION` bump.

Regeneration is pinned across toolchain and configuration, because metrics and rasterization
are wrap and rendering inputs. The TTFs are fetched from immutable upstream commits and
checked against `FONT_SHA256` on every run, Pillow and FreeType are pinned to
`PILLOW_PIN` (`12.3.0`) and `FREETYPE_PIN` (`2.14.3`) — release 11 changed `getlength`
from the hinted advance to the unhinted one, which moves every advance in every face, and
different FreeType builds alter glyph rasterization and placement —, and `THRESHOLD` is
pinned to `128` (overrideable for experiments via `ALLOW_UNPINNED_THRESHOLD=1`). All
mismatches stop the run rather than quietly emitting different tables. Regenerate through a
throwaway environment holding the pin:

```sh
python3.12 -m venv .fontgen && .fontgen/bin/pip install 'pillow==12.3.0' 'freetype-py==2.5.1'
.fontgen/bin/python tools/generate_literata.py    # and the other generators
cargo fmt -p display                              # strips a trailing blank line
```

Under the pin every shipped table reproduces byte for byte, so a regeneration
diff contains only what was intended. Adopting newer metrics is a deliberate
typography change: move the pin, bump `READER_LAYOUT_VERSION`, and re-bless
the goldens and `display/tests/glyph_tables.rs` in the same commit.

### Covers

Home and the sleep screen show the book's cover on every board. When a cover is
shown, neither screen duplicates the book's title or author: the sleep screen
shows the centered cover alone in a hairline frame, and Home pairs the cover
with the progress rule, chapter/page line, and its Continue control (touch) or
bezel rail. When a book has no cover, both screens fall back to the existing
typographic bookplate.

The thumbnails live in the book's cache directory as `COVER.BIN` v3
(`proto::image::cover`). The file opens with its book's identity (the source
hash and the byte size, 8 bytes), followed by an 8-byte format tag:

- `X4CV\x03PIC` followed by four 16-byte `X4PK` pack record headers (80 bytes
  total), then 1 bpp row payloads for the four slots:
  - `PortraitSleep`: fitted inside `448x720` (2:3 -> `448x672`)
  - `PortraitHome`: fitted inside `400x520` (2:3 -> `346x520`)
  - `LandscapeSleep`: fitted inside `448x432` (2:3 -> `288x432`)
  - `LandscapeHome`: fitted inside `256x336` (2:3 -> `224x336`)
  Slots whose fitted dimensions match an earlier slot share its byte offset, so
  no payload is stored twice.
- `X4CV\x03NON` (16 bytes total) says the book has no cover to show: the
  package names none, the book has no such image, the decoders do not take it,
  or `PortraitSleep` would be under 48 pixels on a side.
- Any other file, or none, means the cover has not been made yet, and the
  cover pass makes it. That includes another book's file, a zeroed header left
  by an interrupted write, a v1 `X4CV\x01` sidecar and a v2 `COVER.BIN`.

A cache directory's name is 28 bits of the source hash, so two books can share
one, and the identity refuses a file that a book with another hash left there.
Two books can share the whole hash and the size too, since the hash covers a
book's place and size and not its content. The directory's claim tells those
apart, and both the cover pass and the frames that draw a cover check it.

The storage task makes the file once per book, in an idle image pass of its
own (`image_session::make_cover_while_idle`, `IdleImageStep::Cover`): after
the window pass and once the text is laid out, before the rest of the book's
pictures. The pass opens the cache directory only when its claim names the
book (`reader_cache::files::open_v2_book_dir_for_writer_checked`), so a book
that shares a directory's name with the book that holds it writes nothing
there. That open also settles a carry left cut, as every writer in a claimed
directory must, because the pass truncates or removes `COVER.BIN` and older
firmware's cut carry can leave that file under two keys on one chain. It reads
the container and the package through the EPUB scratch to learn which image
the package names: the `cover-image` item, else an image whose id or path
says cover. A scan of its own finds it
(`proto::epub::find_opf_cover_streamed`), in one pass that keeps nothing but
the cover. The package parser keeps the spine in a 16 KB arena, which a long
package fills. The scan and the parser share one rule for which item is the
cover (`manifest_cover_item`). If the `manifest` start tag, or an `item` start
tag inside the manifest, overflows the tokenizer buffer before a declared
`cover-image` item is found, the scan returns `OpfCover::Unknown` and the pass
leaves no mark. With no cover and no such overflow it returns `OpfCover::None`,
and the pass writes the no-cover mark. The pass finds the image in the image index by
path hash, and runs a single decode pass at `PortraitSleep`'s size (`image_decode::ImageSession::make_cover`).
Inside that single pass, `CoverPackSink` dithers the primary slot directly and
feeds every distinct secondary slot through a pure-integer exact area-averaging
grayscale downscaler (`proto::image::cover::CoverScaler`) and its own ditherer,
all carved from the idle EPUB scratch with zero extra static RAM and no extra
temp files. The file is pre-extended with zeros first so bytes `0..80` stay
invalid until all slot payloads are flushed and verified; only then is the v3
header written at offset `0`. Because the pass needs only the index, it works
for a book whose cache an earlier build made. It runs only while the Images
setting shows pictures.

A press cancels the pass, and it runs again in the next idle slice. A card
fault stops it, and it waits for the next storage command, which clears
`IdleImageWork::cover_stuck`. Both remove what they wrote. If the card refuses
the removal too, a file cut short or with a zeroed header stays: it reads as
not made, and the next pass writes over it. The pass writes the `X4CV\x03NON`
mark only on proof. An index search that a damaged entry cut short proves
nothing, and neither does an image not probed yet, so the pass writes nothing
then (`CoverOutcome::Unknown`) and asks again the next time the book is loaded.
It does the same for a directory another book holds. The store's
`cover_settled` flag keeps a settled book from opening the session again until
another book loads, or a scan finds the open book moved
(`ReaderStore::follow_move`). The store follows a move only when the copy id
it holds is the one that moved, since another copy can share the hash and the
size. That call also points the store's cache key at
the directory the move carried the image index and packs to, when the
directory's claim names the book there; otherwise it clears the key so image
reads stop until an owner-checked restore (`CatalogReadingSection::restore`)
verifies the new directory and adopts its key. The index and the packs are checked
by source hash and byte size alone, which another book can share, so the
reader does not follow its book into a directory that book holds.

Home and the sleep screen read the matching slot from the card each time they
are drawn (`views::render_home_with_cover`, `views::render_sleep_from_card`):
one SD session opens the cache directory only when its claim names the book
(`views::cover_dir`), opens the file, checks its identity against the book and
its header against the file's length, seeks to the slot's offset, draws the
frame with room for a cover of that size (`ui::app_render::cover_rect` is the
one answer for where), and streams the rows through a 448-byte stack buffer
into `Framebuffer::blit`. Nothing is decoded and no cover pixels stay in RAM.
The claim check needs the book's place. The store keeps it for the book the
app holds, loaded or restored at boot (`ReaderStore::retained_reader_snapshot`),
and follows that book when a scan moves its row. Any other book's comes from
its catalog record, one more read. When there is no thumbnail, the directory is
another book's, a read fails, the Images setting hides pictures, or a
wireless session has the card, the firmware draws the frame from RAM without a
cover. The wake path draws the sleep screen the same way before it compares
the frame with the sleep marker's digest, so a sleep screen with a cover is
still recognized.

A dithered cover is a picture, as an image block on a page is (see Pictures),
but Home takes the same refresh with a cover as without one
(`RefreshPlanner::mode_for_cover_frame`). Coming from another view that is the
one-flicker clean, 0.5 s on the X3. The full refresh a picture page takes costs
1.7 s there, which is slow for a screen the reader passes through on the way
to Settings or the Library. The clean can leave a trace of the text it
replaces in the cover's dots, and the next full refresh clears it. A Home that
repaints over the cover it already shows, as when the selection moves, takes a
fast diff. A cover that arrives over a Home drawn without one, as when a
wireless session ends, takes the clean, since the layout moves. The display tasks still count a cover frame as one that shows
images, which keeps the X4's quick turn away from it, and the frame after it
cleans as the frame after a picture page does.

### Gray faces

`display::gray` holds black, gray and white shapes of the same reading faces for
the X4 Pro. They are auto-hinted, and they keep the 1-bit faces' advances,
kerning and line heights, so gray text paginates the same and shares its caches.
Hinting moves the ink off the outline, so each glyph also stores how far, and
`EvenSpacing` uses that to round letters to whole pixels without uneven gaps.

`tools/generate_gray.py` writes one file per face to `display/src/gray/`. It uses
the FreeType inside `freetype-py`, pinned to `2.13.2`, because Pillow cannot
ask for the auto-hinter. `display/tests/gray_tables.rs` pins the result.

On an X4 Pro with PSRAM and a UC8279 panel, reading text is drawn in these
shapes. Each frame there carries a second plane for its gray pixels
(`display/src/fb/gray_layer.rs`), and drawing white erases gray, so a sheet over
a page covers it. TTF and OTF fonts from the card are drawn in gray too. Menus,
pictures, the page footer and font packs stay 1-bit.
Without PSRAM or with another panel, no plane is attached and text is 1-bit.

`fw_s3::display_flush` picks the refresh from what the two frames hold:

| From | To | Refresh |
| --- | --- | --- |
| Known glass | Gray, `Fast` | One gray pass. Unchanged black and white pixels rest |
| Known glass | Gray, `FastClean` | One gray pass that drives every pixel through its opposite |
| Unknown glass, or `Full` | Gray | The panel's own `Full`, then a gray pass for the gray pixels |
| Gray | 1-bit, `Fast` or `FastClean` | The panel's own fast refresh, told each gray pixel is the opposite of its new color |

Gray turns leave a light residue, so after eight fast turns one cleans under every
refresh policy (`RefreshPlanner::mode_for_gray`). The gray tables are in
`display/src/epd/uc8279_text.rs`.

A gray page after a picture page takes a normal turn
(`RefreshPlanner::mode_for_gray_frame`), where a 1-bit page takes the clean.
The gray clean inverts the whole page for 812 ms against 453 ms for a normal
turn, and the normal turn showed no ghost of the picture on the X4 Pro.

### Outline fonts

`outline-font` draws letters from a TTF or OTF file in the same three tones and
the same packed format as the gray faces. `storage::outline_fonts` finds the
files on the card and loads them, on boards with PSRAM (#538). Font packs stay
1-bit.

- The outlines and the auto-hinter come from `skrifa`. The crate's own rasterizer
  counts coverage in whole numbers as FreeType does, because hinted stems often
  land exactly on a cut.
- Advances are the font's own, to a sixteenth of a pixel. The built-in faces round
  theirs to whole pixels.
- Kerning follows `kerning_entries` in `tools/fontgen_common.py`.
- A letter takes up to 23.4 KB of stack from an OTF and 14.5 KB from a TTF, and
  opening a size takes 15.5 KB. So letters have to be made high up in the display
  task, before the page is drawn.
- An open size keeps under 8 KB of heap. A damaged file can ask for about 2 MB
  for a moment, and running out of memory resets the reader, so the heap needs
  that much spare. The `Workspace` keeps up to 850 KB of it until it is dropped.

Each folder in `/READER/FONTS` is a family, named after the folder. The weight,
slant and identity of a file come from its tables, so file names do not matter. A
style the family lacks uses the closest one, slant first, and a variable font is
drawn at the weight itself.

A family sits in the reader's list of font packs, after the packs, and the eight
places cover both. Its identity comes from the fonts in it, in any order, so
renaming the folder keeps the choice, and adding or removing a font makes it
another family. A font is known by its size and table list, which has a checksum
of each table, so an edit that leaves the old checksums in place goes unnoticed.
Everything under "SD font packs" that goes by identity and place holds for
families too.

- **Measuring.** When a layout is adopted, `OutlineFonts::measure` works out the
  widths and kerning of the four styles at its size and weight. It keeps them in
  PSRAM as the metric and kerning records of a pack, and `LayoutFace` answers for
  them as an open pack file would. A line is then broken by the same code as for
  a pack, and a deep EPUB build does no work on the font. On the X4 Pro this
  takes 0.4 to 1.1 seconds, most of it to load the file.
- **Saving.** PSRAM is empty after a deep sleep, so the measures and the letters
  drawn are kept in `/READER/FONTSAVE`, in two files for each family, size and
  weight (`storage/src/saved_fonts.rs`). The measures are written once. The
  letters are written at sleep and when the layout changes, if there are new
  ones. A wake reads both and loads the font only when a page has a new letter.
  A file is written over the last one in place, and its checksum shows a write
  that was cut short. It also holds where the fonts start on the card and their
  dates. A damaged font can have the identity of a good one, so what was saved
  from it is passed over once a good copy replaces it. A book keeps its line
  breaks, which go by the identity alone. Files of families that are gone are deleted when another
  family is measured. Raise the digit in `MAGIC` when letters are drawn
  differently, and `MEASURE_REVISION` when they are measured differently.
- **Drawing.** `prepare_letters` draws the letters a page needs before the page
  render starts. The render then only places them, with the even spacing of the
  gray faces. If a letter is not there, the page falls back to Literata as it does
  when a pack cannot be read. No letters are drawn during a wireless session,
  whose heap is too small for a font.
- **Drawing ahead.** Once a font is loaded, an idle reader draws ASCII and common
  punctuation in all four styles, in 50 ms slices after all other background work
  (`draw_letters_ahead`). The first page after a wake then rarely needs the font.
  A style whose file is not loaded waits until a page loads it.
- **Samples.** For a choice on the Type sheet, `prepare_letters` measures the
  regular style and draws the letters of the sample, from what is saved if it can.
  They are kept apart from those of the open book, whose four tables and letters
  stay, so going back to its page needs no font. A sample saves nothing. If its
  type is chosen, its letters are there for the new layout, and so is the font if
  the sample had to load it.
- **Missing characters.** A character that the font or the pack format lacks is
  measured and drawn as a question mark. Only Latin letters and punctuation are
  measured by their outline, and the others by how far they move the pen.
- **Crashes.** `fw_s3::font_guard` marks RTC memory while card font work is under way.
  If the reader starts and finds the mark, it leaves the families out until the
  next start and keeps the saved choice. Otherwise a font that crashes the reader
  would crash it at every wake.

`Shelf` holds up to 5 MB of files at once and drops the one used longest ago. A
larger file is refused. Letters are kept apart from the files, 256 KB for each of
four styles, so a page whose letters are all there reads nothing. A sample has
room for one style more, until a page is drawn in a TTF or OTF font.

PSRAM is 8 MB. The two gray planes take 96 KB, and the rest is a heap that
`fw_s3::heap` keeps apart from the wireless session's. Once a session starts, Rust
code allocates from the session's heap only. The radio library asks for that heap
by name. PSRAM loses its contents in deep sleep.

`storage/tests/outline_font_pages.rs` reads a book in a family, on a card image.
`outline_font_saved.rs` covers what is saved, and `outline_font_sample.rs` covers
the Type sheet's sample.
`outline-font/tests/literata.rs` holds the crate to the built-in Literata, and
`outline-font/tests/damaged.rs` feeds it broken files. `DAMAGE_RUNS=20000` with a
release build is a longer search.

## Development emulator

`tools/emulator` is a host-side parity tool for fast development loops. It has a
headless scenario runner for agents/CI and an optional egui frontend for manual
interactive testing. The default build is headless; the desktop window is built
with `--features gui` to keep routine checks lightweight.

The emulator intentionally models the behavior that is useful during ordinary
development:

- app reducer state transitions from button and library events
- selected-panel 1 bpp framebuffer rendering (X4 800x480 or X3 792x528)
- shared panel byte/bit transform from `display::epd`
- SSD1677-style BW/RED RAM, address counters/ranges, refresh mode history, and
  deep-sleep command validation
- UC8253 DTM1/DTM2, LUT/CDI, prestage, power, and sleep validation driven by
  the same allocation-free refresh-operation plan as firmware
- scripted scenarios that can assert final view/book/page/selection/panel state,
  dump PNG frames, and compare against golden frames

Deep-sleep wake returns to Home with the reading and Library sheets dismissed
and browsing at the root. Outstanding Library picks are abandoned even when
already at the root, so returning to the Library cannot inherit a wait from
the previous boot. A Wi-Fi session ends with the sleep: the wake shows the
Wireless screen's entry status, and the web emulator drops the session's
queued steps rather than playing them onto the next Wireless screen.

It does not model ESP32-C3 CPU timing, ADC noise, SPI DMA edge cases, BUSY
timings, voltage/temperature behavior, or true e-paper waveform physics. Those
remain hardware-validation concerns.

## Development bench

`tools/bench/bench.py` is the hardware-facing counterpart to the emulator. It
captures serial output with the same DTR/RTS behavior as `tools/serial_capture.py`,
parses structured `bench:` telemetry, writes JSONL logs under `target/bench/`,
and reports timing/storage/sleep summaries. Current hardware suites are guided
workflows; the firmware still has no interactive serial command channel.

Use it in tiers:

- `channel-stress --host` in ordinary development when queue/coalescing,
  refresh-plan, sync-session, reader state, display command, or storage command
  behavior changes.
- short `page-turn` and `sleep-sync` runs before trusting a flashed firmware
  after display, input, sleep, reader rendering, SD session, section cache, or
  progress-write changes.
- longer `reader-soak`, `storage-cache`, and `sleep-sync` runs before releases
  or risky merges.
- `thermal-run` for targeted refresh, ghosting, sleep-screen, enclosure, power,
  SD-card, or ambient-temperature investigations.

Typical commands:

```sh
tools/bench/bench.py channel-stress --host
tools/bench/bench.py page-turn --port /dev/cu.usbmodem101 --turns 50
tools/bench/bench.py storage-cache --port /dev/cu.usbmodem101 --reset-before --seconds 20 --strict
tools/bench/bench.py sleep-sync --port /dev/cu.usbmodem101 --cycles 10
tools/bench/bench.py report target/bench/latest.jsonl
```

Typical development loop:

```sh
cargo test -p app-core -p proto --target aarch64-apple-darwin
cargo test --manifest-path tools/emulator/Cargo.toml --target aarch64-apple-darwin --no-default-features
cargo test --manifest-path tools/emulator/Cargo.toml --target aarch64-apple-darwin --no-default-features --features device-x3
cargo run --manifest-path tools/emulator/Cargo.toml --target aarch64-apple-darwin --no-default-features -- --scenario fixtures/scenarios --check fixtures/golden
cargo run --manifest-path tools/emulator/Cargo.toml --target aarch64-apple-darwin --no-default-features -- --scenario fixtures/scenarios --dump target/emulator
cargo run --manifest-path tools/emulator/Cargo.toml --target aarch64-apple-darwin --no-default-features -- --scenario fixtures/scenarios --present-dump target/emulator-presented
cargo run --manifest-path tools/emulator/Cargo.toml --target aarch64-apple-darwin --features gui -- --gui
```

## Web emulator

`tools/web-emulator` compiles the shared crates (`app-core`, `ui`, `display`,
`proto`) to `wasm32-unknown-unknown` behind a small raw C ABI (no
wasm-bindgen). `web/index.html` is a single self-contained page that hosts the
framebuffer on a canvas inside a device mockup, feeds key presses and a
monotonic clock in, and simulates e-ink refresh behavior (fast updates redraw
with ghosting only; fast-clean flickers once; full runs inversion passes).
Reading progress persists in localStorage through the same
`PersistedAppState`/`LibraryEvent::Restored` shape the firmware uses. Each
book also keeps its own place under `board + "-places-v2"`: the source stream
offset of the first line on the page last read, so a font, margin, or
orientation change lands on the same text even inside a multi-page paragraph.
When `-places-v2` is absent, legacy `-places-v1` paragraph block indices are
restored lazily per book without overwriting `-places-v1`.

Buttons by the reader take it to a screen: Home, Library, a page of the book,
Contents, Wireless and Settings on every board, plus the Type sheet on the
touch boards and the hub's light tracks on the X4 Pro. They sit in a row under the reader, or in a
column beside it in a wide window. Each button calls `x4_show(screen, now)`.
The call starts from Home as a wake leaves it, then walks to the screen with
the reducer's own inputs: touch actions on the touch shell, the positional
Home keys and Confirm on the key boards. The steps on the way draw nothing,
so one button is one frame when the book's text is already loaded. No step
turns a page or picks a book, so the saved places stay as they were. A book
not read yet takes its first page as its place, as Continue gives it. A type
choice still on the Type sheet is kept and a Wi-Fi session ends, as before a
sleep. When the page is still fetching the book's text, that first call draws
the loading frame and the walk waits; once the text arrives it draws the
destination in a second frame, and a key, tap or Home press in the meantime
drops it. `x4_can_show(screen)` says whether the board has
the screen, and the page hides the buttons it lacks. The row is hidden while a
visitor's own book is open, because that module has no `x4_show`.

Parity boundary: everything rendered by the shared crates tracks firmware
changes automatically. The firmware shell (`fw-c3/`) is not compiled; the wasm
crate carries small stand-ins for it:

- a fake SD layer: eight public-domain books in a small folder tree, fetched
  by the page at runtime from `tools/web-emulator/books/*.txt` (regenerated by
  `books/convert.py`), wrapped into single-line `BlockRecord`s and paginated
  with the real `ui::reading` walk. `library.rs` lists each folder as the
  device lists a directory: books, then folders, each in natural order
- a scripted Wi-Fi session ending at `SyncEvent::Serving`
- the storage task's Library answers: the root listing after the boot scan,
  `RowIsBook` for a book row, a `FolderListed` for entering or leaving a
  folder, and an instant `CacheCleared`. A row open, and an open after a
  re-layout, lands on the book's own place, as storage's per-book resume
  does. A Library press waits on storage, so a new wait added to the reducer
  needs its answer here too, or the page freezes on that screen
- a copy of the SD reading-screen composition from `fw-c3/src/views.rs`
  and `fw-s3/src/views.rs` (page body,
  page-in-chapter footer, loading book plate) — a change to that chrome in
  firmware needs the same change mirrored in `tools/web-emulator/src/lib.rs`

### Opening a visitor's own EPUB

`tools/web-reader` is a second wasm module, which the page fetches only when a
visitor picks or drops an EPUB. It has no stand-in for storage. It runs the
firmware's app task (`fw_common::app`), the real `StorageTask` and
`storage::views` over a FAT16 card in memory that holds that one book, so page
breaks, pictures and refusals are the device's own. Its tests compare every
page of a book with the storage crate's test device over a card formatted by
another FAT implementation.

- `card.rs` formats the card and keeps only the blocks that are written
- `display.rs` is the panel and storage loop, in the order
  `fw-s3/src/tasks/display.rs` runs it, without uploads, updates, the sync
  loan or progress plates. A change to that loop's rules may need the same
  change here
- `device.rs` turns the page's clock, keys and touches into what the input and
  power tasks send. `embassy-time`'s mock driver is the clock, since a browser
  gives Rust's std none
- `lib.rs` has the exports the canvas code uses in `tools/web-emulator`, under
  the same names, so the page can put either module on the canvas.
  `tools/web-emulator/src/canvas.rs` is compiled into both

Each book gets a new instance, because the firmware's channels are statics. The
file goes from the browser into that instance's memory and nowhere else. The
page takes files up to 100 MB and saves nothing for an opened book, so its place
is gone once the page is closed. Sleep and wake keep the module running and put
the page back, where the device restarts. Wi-Fi answers that the radio failed.

### Converting a font

`web/fonts.html` turns a visitor's TTF or OTF files into a `CUSTOM.FNT` pack.
Its wasm module is `tools/web-fonts`, which no other page loads and which is
fetched when the first font is chosen. The pack format and the choices in it
are those of `tools/build_font_pack.py`, and a change to one needs the same
change in the other. The tests hold the module to answers from that tool and
read each pack with `proto::font_pack`.

- `glyph.rs` shapes one character with `harfrust` and takes its outline from
  `skrifa`, hinted for one bit to get the box and for gray to get the ink. These
  are ports of the HarfBuzz and FreeType that the tool draws with
- `raster.rs` counts coverage in FreeType's whole-number steps, because hinted
  stems often sit exactly on the ink cut
- `kerning.rs` reads the `kern` and GPOS pairs, and `pack.rs` lays out the file

The faces are drawn one call at a time so the page can show progress. The font
files stay in the module's memory. `docs/CUSTOM_FONTS.md` has measured
differences from the Python tool.

Build, check, and deploy:

```sh
tools/build-web.sh _site          # pages, books, two wasm modules per board, and the font converter
python3 -m http.server -d _site   # local check; X4 Pro by default, ?board=x4, x3 or sticky for the others
tools/check.sh web-emulator       # fmt, clippy, and host tests for all web modules, both boards
```

`tools/check.sh emulator` and CI run the web emulator check too.
`.github/workflows/pages.yml` runs the same build, checks the golden frames,
exports browser-presented scenario screenshots into `images/screens/`, and
publishes the site to GitHub Pages on every push to main that touches `web/`, the
wasm crates, shared crates, or scenario fixtures. A tagged release dispatches
the Pages workflow with its tag, which copies that release's flash images into
the Pages artifact so the ESP web flasher can fetch same-origin firmware. The
built `.wasm` and release images are gitignored; only sources are committed.

## Reader app model

The firmware now has the e-reader surfaces as explicit app state:

- `Home`: current book title, author and progress plus Continue, Library, Sync, and Settings.
- `Library`: selects a book or opens settings.
- `Reading`: owns the active book/page position.
- `Chapters`: selects a chapter within the current book. Authored chapters
  are visible by default and synthesized sub-sections are collapsed,
  expandable in place via the top side button (`PagePrevious`). Confirm
  resolves chapters beyond the resident page table through the on-card TOC;
  Back reloads the page being read, even beyond that table.
- `Settings`: cycles rows -- typeface, type size, type weight, line spacing,
  paragraph alignment, refresh policy, `DisplayOrientation`, front-button
  layout, `Images` (`display` / `placeholder` / `suppress`), and `Margins`
  (`narrow` / `book` / `wide`, bits `3..=4` of `AppStateRecord` byte `31`),
  plus board-gated frontlight brightness and warmth on X4 Pro (`12` total rows
  on X4 Pro). The X4 and X3 end the list with `Key sheet` (`on` / `off`),
  which makes `11` rows there. Portrait shows all rows and omits the position
  indicator; landscape scrolls an eight-row window and shows the selected
  row position (`– n of m –`) in the footer whenever more rows exist than fit.
  In portrait `BezelKeys` mode, the space between the
  last row and the bottom key strip renders a fixed preview passage in the
  selected reading typeface, size, weight, line spacing, and alignment
  (drawing SD `CUSTOM.FNT` when selected and falling back to built-in faces
  if the pack cannot produce a bounded, nonblank preview with nonoverlapping
  lines, without opening the active book). The rows use a 40-pixel step to
  preserve space for this preview with the Margins and Key sheet rows.
  The orientation row offers three of the four holds; the buttons-above
  portrait variant stays in the enum for the persistence format only.
  Under `BezelKeys` the front Previous and Next keys move between rows and
  Confirm steps the selected value forward. The side pair steps that value
  back (`PagePrevious`) and forward (`PageNext`), both wrapping, so a value
  one step behind is one press away. A held side key does not repeat there.
  The screen says so in `"page keys step the value"`, under the heading in
  portrait and in the footer corner in landscape. The side pair follows the
  hold like every other key, so after a step on the Orientation row the
  key that now sits in the page-forward position is the one that steps on.

In BezelKeys Library and Contents, each screen normally starts at an
aligned visible-row boundary. Expanding a parent chapter in Contents
shifts the page containing that parent only as far as needed to keep it
visible while revealing its subsections (up to `rows - 1` children).
While that branch remains expanded, earlier full pages stay aligned and
subsequent pages follow the shifted boundary, with a short page immediately
before it if necessary. The displayed page stays fixed while the cursor
moves within it. Collapsing the branch restores the aligned boundaries. A short navigation press moves one row and wraps at the
ends.
A held navigation key moves one screen per repeat, keeping the cursor row
when it fits and stopping at the terminal page. A held key that changes the
screen stops there: `ReaderState::held_key_spent` names it and drops its later repeats,
because the same key can mean something else on the screen it opened. Home's
Wireless key, for one, is the Wireless screen's forget key. A press that starts a
Library move spends its key the same way, since storage's answer can open a book.
Repeat ticks that arrive
during a list repaint are dropped so a slow SD read cannot queue extra
jumps. The SD listing and TOC windows use the same viewport start as the
renderer. Contents counts visible chapters, including subsections of the
expanded chapter, marks the active reading chapter in bold independently
of the selection arrow (showing both when they coincide, and leaving the
bold mark on the original chapter without transferring it when the cursor
moves, scrolls off screen, or collapses its parent), shows
`"page-back expands sections"` / `"page-back collapses sections"` in the
footer only when `PagePrevious` can expand or collapse the selected
branch, and waits for the list load before accepting a navigation or
chapter choice. A Contents title too long for its row ends in an ellipsis
before the dot leader. The Library sets the book the reader has open in bold
on every board, with the selection arrow free to sit on another row; the
touch Library adds a bar in the margin.

Every surface renders in one hold, so `Home`, `Library`, and `Settings` share
the reading posture rather than rotating independently. Calendula boots into
the portrait hold (`PortraitButtonsLeft`) as the sole documented boot default;
the landscape holds stay in the Settings cycle for the X4's side page buttons.
The shared orientation enum, its persisted byte values, and the cycle order
remain preserved for saved-state compatibility. Home leads with the current
book: its title is the visual anchor, with a restrained menu down the side for Continue,
Library, Sync, and Settings.
Reading mode keeps the page quiet. Its only furniture is the rendered-screen
count within the chapter. Under `BezelKeys` the rest is on the portrait key
sheet, which a named key raises over the bottom of the page. Above its four
key icons the sheet carries one status line: the whole-book progress rule with
its percentage, the chapter title (cut with an ellipsis before it reaches the
battery), and the battery percentage in the corner. The progress is the one
Home draws, and a book whose page count is not known yet shows no rule. Home
shows a small battery percentage and, once the book is measured, writes the
progress as a percentage beside its rule.

The `Key sheet` setting (`ReadingKeys`) chooses what Back and Confirm do on a
portrait reading page. With it on, the default, the first press raises the
sheet and the second acts. With it off, Back goes Home and Confirm opens
Contents on the first press, as landscape does under either value, and the
page shows no sheet and no status line. Page turns are the same both ways.
The setting is an experiment for comparing the two on a device. It shares
byte `30` of `AppStateRecord` with the front-button layout as a `FrontKeys`
value: bit `0` puts the page pair on the left and bit `1` turns the sheet
off. Firmware from before the setting wrote `0` or `1` there, and reads `2`
or `3` as no saved choice.

With the sheet up, the front pair stops turning pages and becomes two
shortcuts. Previous opens Library and Next opens Settings, and the sheet draws
a shelf and the settings icon over them. The side pair still turns pages and
dismisses the sheet. Both shortcuts set `ReaderState::page_return`, so Back
from that Library root or Settings returns to the page in place of Home, the
strip's first key reads `to book` (a return arrow), and the return sends the
`OpenBook` of the book in hand that the touch boards' return sends, with
nothing closed out. `RenderRequest::return_origin` carries the origin on every
board. A book picked from that Library is an ordinary row open. The flag is
not part of the open rollback, so a refused return leaves a Settings whose
Back goes Home.

The sheet's Library opens in the folder that holds the open book, with the
cursor on its row, wherever browsing was left. The press enters
`LibraryBrowse::Locating` and sends `StorageCommand::ShowBookFolder`. Storage
reads the loaded book's place, moves `Browse` there with `Browse::go_to`,
lists the folder, and answers `FolderListed`. A move that changed folder
advances the browse epoch, so a row picked from the rows it replaced is
refused. A folder that will not list
puts browsing back and answers `RowFailed`, and the Library then shows the
folder it was in. The app holds the paint for as long as `Locating` lasts, so
the panel refreshes once. A relist still out when the press arrives is walked
away from. `library_browse_command_for_transition` sends a command for every
new request id. Storage answers an adoption with a listing nobody asked for,
and one that lands during `Locating` brings its rows without ending the wait,
since `ShowBookFolder` finds the folder from wherever browsing is. Inside a
folder Back still goes up one level, so the short way back to the page is
Confirm on the row the cursor starts on.

In Settings the hint line under the heading describes the `Key sheet` row
while the cursor is on it. Portrait says what the current value does, and
landscape, which has no sheet, says the row applies to portrait pages.

Portrait `BezelKeys` screens name each key with a bare icon over its button.
Home's four keys are its whole menu, so portrait Home also writes each key's
name above its icon, with the primary key's name, the one Confirm presses, in
bold as landscape sets it. The other portrait screens do not mark a primary
key.

On the X4, GPIO0 is
the rough battery source, read through a 2:1 divider assumption. Each sample is
the median of five conversions, smoothed against the earlier samples (three
parts old to one part new) and mapped to a percentage through a 14-point Li-Po
discharge curve (`app_core::battery`). The curve is upstream's and was not
measured on our units. The X3 reads voltage and percentage from its fuel gauge.

A reader who falls asleep on a reading page wakes onto it. When the sleep marker
records that deep sleep began on `AppView::Reading`, the app task boots with
`ReaderState::boot_into_reading`, and `LibraryEvent::Restored` opens the saved
SD book as Home's `Continue` key would, holding the deferred boot paint until
the page loads. A sleep begun anywhere else, a cold boot, or a reset lands on
Home.

The current book may be the built-in
fallback or the restored/last-selected microSD EPUB. Home triggers SD scan and
state restore on first render, then `Read` resumes the current EPUB through the
same cache-loading path as Files. If there is no current SD EPUB, `Read` opens
Files when EPUBs are present and falls back to the built-in reader when the card
is empty or unavailable. SD EPUBs use the same flat book/chapter/page fields as
built-in content, but page bodies come from the SD-backed cache instead of
static text arrays.

## Current module map

`fw-c3/src/tasks/display.rs` is intentionally the only task touching the EPD bus and
coordinating SD access on a normal boot — the refusal path replaces it rather
than running beside it. It is the orchestration layer:

```text
display task orchestration
  receives DisplayCommand
  triggers SD scan and EPUB cache loading when needed
  calls view rendering into the framebuffer
  selects refresh mode
  flushes or sleeps the panel
  publishes display/power/library events
```

The deeper modules keep implementation complexity behind narrow data-oriented
interfaces:

```text
fw_common::app            shared reducer loop (app::run), channels, app_desc, log, bench, pad
fw_common::catalog / upload built-in fallback book and upload ping-pong (re-exported in fw_c3)
fw_c3::board_guard         wrong-board refusal: SD diagnostic, then halt
fw_c3::board_probe         C3-only I2C X3/X4 hardware fingerprint
fw_c3::epd_probe           C3-only bit-banged panel-controller probe
fw_c3::rtc                 C3-only RTC deep-sleep wake/sleep wrappers
fw_c3::display_flush       panel-plan execution, RAM streaming, BUSY waits, and sleep
fw_c3::next_page           the next reading page, staged ahead of the press
storage::library_sd     FAT scan, catalog, ledger and move carry (host-tested)
storage::book_build     book open, cache build and replay, saved state (host-tested)
storage::book_images    the book's image index on the card, probing, the chapter lookup
storage::image_decode   decoding images into the orientation packs, nearest the reader first
storage::image_session  the request and idle image passes, one SD session each
storage::cover          the cover thumbnail: which image the package names, and drawing it on Home and sleep
fw_common::sticky_sleep    what each reTerminal Sticky pad does in deep sleep, and why (host-tested)
fw_common::contact_track   the GT911 track ID check that both S3 boards share (host-tested)
fw_common::sticky_touch    the reTerminal Sticky's touch mapping and the start steps of its GT911 (host-tested)
fw_common::sleep_run       the verdict of the Sticky's `deep-sleep` bench run, kept in RTC memory (host-tested)
storage::shared_spi     card sessions on a bus shared with the panel (reTerminal Sticky, host-tested)
storage::page_images    a reading page's pictures, streamed from the pack into the frame
proto::image            PNG, baseline/sequential, and single-pass DC or multi-scan AC progressive JPEG decoders, ditherer, fitting, index/pack/token formats
proto::ota              chip-aware image validation (CHIP_ID_ESP32C3/S3, IDENTITY_X4_PRO, IDENTITY_STICKY)
fw_c3::sd_session          SD session open/close, the storage::card::Card impl, uploads
fw_c3::reader_cache        EPUB-to-cache loading into bounded proto::cache records
fw_c3::reader_cache_files  cache/state/credential/label file records on the card
fw_c3::reader_layout       page indexing, line wrapping, style markers, measurements
fw_c3::reader_store        bounded loaded-book/library state shared by cache and views
fw_c3::sync_mem            the one-way memory loan for the Wi-Fi session
fw_c3::views               thin C3 wrapper over storage::views (optional input debug overlay)
fw_c3::tasks::display      task loop, refresh policy, and event publishing (using fw_common::channels + storage::views plates)
fw_s3::board               X4 Pro pin map, `INPUT_MODEL` (`TouchFirst`), frontlight curve, and deep-sleep pad contract
fw_s3::board::sticky       reTerminal Sticky pin map, power latch, pad holds and deep sleep, panel ID read, SSD1677 and SSD2677 panel, the bus the card shares with it, GT911 touch on I2C0
fw_s3::board::clock        the BM8563 (or PCF8563) clock both S3 boards poll from the input task
fw_s3::epd_probe           X4 Pro bit-banged panel probe using ReconciledOutput (active_driver_token)
fw_s3::probe_report        boot controller probe report writer (READER/PROBE.TXT)
fw_s3::display_flush       runtime X4ControllerVariant SPI DMA init, flush, prestage, and sleep (ssd1677 / uc8179 / uc8279-x4)
fw_s3::frontlight          10 kHz 10-bit LEDC cool/warm frontlight (GPIO8/GPIO9)
fw_s3::hw_sha              hardware SHA-256 adapter for storage
fw_s3::input               InterruptExecutor<2> (FROM_CPU_INTR2, Priority1) input task: I2C0 (Bm8563/Cw2017/Gt911), digital buttons, charger stat, wake-pin handoff, `TouchPollController` + `HitMap` touch, clock reads and sets through `fw_common::clock`
fw_s3::log                 `bench_log!` telemetry macro gated on `serial-log`, which the Sticky release leaves off
fw_s3::bench_selftest      thin S3 wrapper over fw_common::bench_selftest (`bench-selftest` feature)
fw_s3::sd_session          native 1-bit SDMMC bus (GPIO41/42/40, GPIO5 power) + storage::card::Card + uploads
fw_s3::views               thin S3 wrapper over storage::views (`HitMap`-populated renders and SD reader frames)
fw_s3::heap                the PSRAM heap for card fonts, and the switch to the session's
fw_s3::font_selftest       draws letters in four styles of each card font family at boot (`font-selftest` feature)
fw_s3::sync_mem            one-way Wi-Fi heap loan and .dram2_prev_fb slot
fw_s3::mmu                 ESP32-S3 MMU lookup for validating mapped OTA slots
fw_s3::ota_update          FWUPDX4P.BIN / FWUPDSTK.BIN SD updater using slot-0 anchor / slot-1 update policy
fw_s3::sleep_marker        RTC sleep-wake confirmation stamp
fw_s3::tasks::*            display/storage loop (`bench: render`/`sleep`), Wi-Fi portal/STA session, GPIO3 deep sleep
```

Do not split this by moving bus access into a second task unless there is also a
proper request/response protocol for the shared SPI bus. The current invariant
that display refresh and SD reads cannot overlap is more important than file
size.

Persistent app state is represented by `proto::nvm::AppStateRecord`, a compact
versioned/checksummed record for book id, chapter, rendered screen, shell
orientation, reading orientation, refresh policy, source hash, and source file
size. The firmware stores it in alternating `/READER/STATEA.BIN`/`STATEB.BIN`
generations for SD reading progress, while per-copy reading places use
`/READER/PLACES/<hash>/POSA.BIN`/`POSB.BIN` (the directory named by eight hex
digits of a hash of the copy's id, which no 8.3 name can hold, and the record
carrying the full id, the layout-independent content anchor, progression, and
last rendered chapter/screen stamped with the pagination it was counted in),
per-book page
positions use `POSA.BIN`/`POSB.BIN` beside the book's cache, and Wi-Fi
credentials use `WIFIA.BIN`/`WIFIB.BIN`, all framed by `proto::durable`. On
restore and sleep, the per-book place and position files are authoritative over
the global `STATEA.BIN`/`STATEB.BIN` chapter/screen mirror so an interrupted
save cannot present a stale global position. The place's screen is shown only
when the book index (`BOOK.BIN`) was paginated the same way, so a card moved
between an X4 and an X3 shows the place's progression through a complete
index instead of the other panel's page. A partial index (a progressive build
still publishing) gives no page total on wake and places no page by
progression, since its total counts only the pages built so far.
Version 1 places (no screen) still read, a current record on either side wins
over a v1 one whatever their generations, and the next save upgrades the
pair;
flash/NVM fallback remains separate from the record format.

## Performance

| | |
|---|---|
| Page turn | about 350 ms end-to-end on warm X4 above 20 C (300 ms waveform); ~354 ms on X3 (307 ms panel BUSY) |
| Wake from sleep | one flicker, ~1.5 s (deep-sleep Power-button wake only: the boot reads the RTC wake cause plus an RTC-RAM marker the sleep handshake writes after the sleep frame settles, and seeds the refresh planner with the sleep screen it knows the panel holds; a battery pull, crash, or a sleep whose final flush failed boots with unknown panel contents and pays the full 3.5 s) |
| Cold-boot full refresh | 3.5 s |
| Reopen a cached book | tens of milliseconds |
| RAM | X3 and X4: 400 KB SRAM, no PSRAM. X4 Pro: 512 KB SRAM and 8 MB of octal PSRAM at 40 MHz, off in deep sleep (`fw-s3/src/psram.rs`) |
| Usable stack | linked region about 35.5 KB on X4 (34.6 KB on X3); the link fails below 27 KB (`fw-c3/build.rs`) |
| Framebuffers | two (active + previous-frame), 1 bpp each: 48,000 B (X4) or 52,272 B (X3) |

## Bring-up checklist

1. Flash firmware and confirm the reader shell appears.
2. Measure BUSY on GPIO6 during reset and refresh.
3. Confirm full refresh timing.
4. Confirm `TL`, `TR`, `BL`, and `BR` are readable and map consistently.
   Current readable transforms depend on the board:
   - **X4**: `MIRROR_X=true`, `MIRROR_Y=false`, `REVERSE_BITS=true`
   - **X3**: `MIRROR_X=true`, `MIRROR_Y=true`, `REVERSE_BITS=true`
   Logical top currently appears on the physical button
   side; handle this later through `DisplayOrientation`.
5. Validate the Adafruit-scaled ADC ladder bands against this physical unit.
   Current calibrated bands are GPIO1 Back `2400..2700`, Confirm `1800..2150`,
   Left `1000..1250`, Right `0..100`; GPIO2 Up `1500..1800`, Down `0..100`. Raw
   hardware buttons then pass through a CrossPoint-style mapping layer into
   reader actions: front `BACK_CONFIRM_LEFT_RIGHT`, side `PREV_NEXT`. Both
   previous-page buttons emit `Previous`; both next-page buttons emit `Next`.
   Raw ADC serial logging and on-screen GPIO values are now behind debug
   constants so normal firmware only refreshes on debounced button edges.
6. Measure deep-sleep current.

Storage, saved progress, Wi-Fi sync, and the FastClean refresh mode have
all landed since this checklist was written; partial-window refresh
remains deliberately shelved.
