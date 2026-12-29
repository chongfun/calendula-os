# CalendulaOS bench harness

`tools/bench/bench.py` captures hardware serial logs, parses structured
`bench:` telemetry, and summarizes development bench runs. It does not control
the reader over serial; current hardware suites are guided workflows.

`tools/bench/remote.py` is the tool that does control it. Against a
`BENCH_SCENARIO=remote` bench build it presses keys, taps the screen and
saves the frame the panel was given. See "Host-driven checks" in
`docs/agents/bench.md`.

## Common runs

```sh
tools/bench/bench.py channel-stress --host
tools/bench/bench.py page-turn --port /dev/cu.usbmodem101 --turns 50
tools/bench/bench.py page-turn --port /dev/cu.usbmodem101 --reset-before --seconds 20
tools/bench/bench.py sleep-sync --port /dev/cu.usbmodem101 --cycles 10
tools/bench/bench.py storage-cache --port /dev/cu.usbmodem101 --reset-before --seconds 20 --strict
tools/bench/bench.py report target/bench/latest.jsonl
tools/bench/bench.py report --strict target/bench/latest.jsonl
```

Longer release/risky-merge runs:

```sh
tools/bench/bench.py reader-soak --port /dev/cu.usbmodem101 --minutes 30
tools/bench/bench.py storage-cache --port /dev/cu.usbmodem101 --cold --warm
tools/bench/bench.py sleep-sync --port /dev/cu.usbmodem101 --cycles 20
```

## Output

Raw serial remains visible in the terminal. Parsed records are appended as
JSONL under `target/bench/` by default:

```json
{"event":"render","flush_ms":405,"layout_ms":13,"mode":"Fast","page":42,"suite":"page-turn"}
{"event":"prestage","staged":true,"elapsed_ms":24,"suite":"page-turn"}
```

The `render` event is emitted at the settle — the moment `DisplayEvent::Settled`
goes out and the glass is done — so the `page turn` figure it anchors is true
press-to-settled. On X4, the RED prestage that runs afterwards is real work on
the display task and still gates the next command, but the reader does not wait
on it, so it is its own event (the capture loop consumes this paired prestage
record after reaching the requested reading turn count). On X3, the UC8253
synchronizes DTM1 during refresh and no longer emits a post-render prestage
record: use `--board x3` for capture so the collector stops at the final
paired render and loads the X3 budgets, which do not require prestage samples.
X4-Pro also has no post-render prestage event. If no board is specified, the
collector preserves the bounded legacy prestage wait. Firmware before 2026-07-27
printed one combined render line after the prestage; `report` still summarizes
those logs, but their `page turn` runs ~24 ms long and must not be compared
against a newer run's.

Do not commit run logs. Keep only parser code, suite docs, and stable budgets in
the repo.

`--reset-before` uses `espflash reset` before opening the raw serial capture.
This is useful for boot, catalog-cache, and sleep/wake smoke runs because it
does not rely on catching a manual button press at the right moment.

`report --strict` exits non-zero when checked-in warning budgets are exceeded or
when the selected suite did not capture its expected signal: storage telemetry
for `storage-cache`, a completed sleep for `sleep-sync`, a completed sleep with
a wake *later in the same run* for `reader-soak` (waking the device to start the
capture does not answer for a sleep at the end of it), and for `page-turn` both
input-to-Reading-render timing and the full turn count that was asked for. Any
`sleep` phase the firmware reported as failed fails both sleep suites, whether
or not a later cycle succeeded. Capture commands also accept `--strict`,
applying the same gate to the log they just wrote.

`page-turn --turns N` stops on N *paired* turns — presses answered by a Reading
render — not on N Reading renders, so a boot paint or a storage-driven repaint
cannot consume one of them.

Budgets and signal checks follow the *workflow* a capture ran, which for
`thermal-run` is its `--suite` choice rather than `thermal-run` itself: a
`thermal-run --suite sleep-sync` run owes sleep telemetry and is held to the
Full-refresh budgets. A workflow name the harness does not recognize is
reported as ungated rather than quietly skipped. A run's samples are measured
only against the sections its own workflow owns, so pooling several logs in
one `report` cannot let one capture decide another's verdict. Logs that
predate suite labels are reported on their own — pooled with a labelled one
they stay outside every budget section, and `--strict` says so rather than
guessing where they belong.

Whether a budget or a signal had anything to measure is decided **per run**,
even when several are pooled: a capture that produced none of a budget's
telemetry is not covered by a sibling run that did, and the warning names the
run. The medians and percentiles those budgets gate are still computed across
every run the section owns.

**Runs on the Python series in `.python-version`** (3.14), which
`tools/check.sh` resolves — macOS ships 3.9 as `python3`, so do not assume
that name. Budgets parse with `tomllib`, which that interpreter always has;
while the parser was optional `--strict` could silently check nothing, which
is how a 16.7x budget overrun once passed clean. A budget file that cannot be
read or parsed still fails `--strict` and warns a plain report.

Warning budgets default to `tools/bench/benches.toml`, which accommodates both
boards (including the X4's ~421 ms Fast waveform and ~470 ms press-to-settled).
To enforce the tighter waveform and controller intervals of the X3 panel (such
as the A12 CDI interval tuning, 307 ms Fast BUSY, 400 ms turn ceiling), pass
`--board x3` or `--budgets tools/bench/benches-x3.toml`. When `--board x3` is used
during capture, the board profile is recorded in metadata so subsequent
`report` commands select `benches-x3.toml` automatically.

The `page turn` statistic is guarded against operator cadence: the report
prints a `page inputs:` line accounting for every press (`presses`,
`page_turns`, `nav`, `coalesced`, `unmatched`, `reading_renders`), suppresses
the median when more than 10% of presses produced no page turn, and budgets
give the median a plausibility floor as well as a ceiling. That test is
applied to each capture before the runs are pooled — a pooled report names an
untrusted run and leaves it out of the median rather than diluting it in the
clean ones, and suppresses the median entirely when no run survives. Each press is
credited to the first render whose request was *frozen* after it — `req_ms`,
stamped by the app as the reader state stops being able to change — so a
press landing while a render is already in flight waits for the next frame
instead of being charged the remainder of this one, and presses the app
coalesced into one frame are reported as `coalesced` rather than each given a
duration of their own. The report also warns when `t_ms` goes backwards
without a completed deep sleep — an unexplained mid-capture reset interleaves
two boot time bases.

`report` additionally summarizes cache-build telemetry (`storage build` with
its spine/write split and read/write block totals, `first page`, `bg build`)
and, for captures that witnessed a boot (`--reset-before`, a wake, or a
reset), `boot to paint` — the `t_ms` of the boot's first render, i.e.
boot-to-first-paint — with per-stage medians when the firmware's stamped
boot-stage lines are present.

### Staged page telemetry

The next reading page is drawn and written to the panel's new-frame plane
while the reader reads (see "Staging the next page" in
[`docs/ARCHITECTURE.md`](../../docs/ARCHITECTURE.md)). Each `bench: render`
line says whether its page was staged (`staged=true stage=hit`) or why not
(`stage=none`, `other_page`, `store_changed`). A staged page's `layout_ms` is
only the check that it still holds, and its `flush_ms` has no plane write.
`bench: stage` reports each staging: `step=bw` with the draw, one store
fingerprint (`digest_us`) and the plane write when it got that far, `step=render`
when a press stopped the draw, and `step=check` when the page couldn't be
staged. Bench-serial builds draw every staged page again once it is shown and
log `bench: stage_check match=...`.

`report` counts staged pages, splits page-turn times into staged and drawn
turns, and treats any `stage_check` that didn't match as a warning, which
`--strict` turns into a failure. `check_forward_turns.py` prints the same split
and fails on a mismatch.

## When to use

- Use `channel-stress --host` during normal development when touching reader
  state, display command, storage command, sync session, refresh plan, or
  queue/coalescing behavior.
- Use short `page-turn` and `sleep-sync` runs before trusting a flashed firmware
  after display, input, sleep, reader rendering, SD session, section cache, or
  progress-write changes.
- Use `reader-soak`, `storage-cache`, and longer `sleep-sync` runs before
  releases or risky merges.
- Use `thermal-run` for targeted refresh, ghosting, sleep-screen, enclosure,
  power, SD-card, or ambient-temperature investigations.
