#!/usr/bin/env bash
set -eo pipefail

if [ -z "${HOST_TARGET:-}" ]; then
    if ! HOST_TARGET="$(rustc -vV | sed -n 's/^host: //p')" ||
       [ -z "$HOST_TARGET" ]; then
        echo "Error: Failed to detect HOST_TARGET. Is rustc installed?" >&2
        exit 1
    fi
fi

# The one interpreter this repo's Python runs on, from .python-version. There
# is no fallback path any more: the bench harness imports `tomllib` directly,
# so an older python does not degrade, it fails at import. `python3` is not
# assumed to be it -- macOS ships 3.9 under that name -- so a versioned binary
# is preferred and checked against the pin before anything uses it.
#
# Called only by the targets that run Python. Resolving it up front made every
# Rust-only target -- fmt, both clippys, the host tests, the golden frames --
# refuse to start without 3.14 installed, which broke five of the seven CI
# jobs, none of which have any Python in them.
require_python() {
    [ -n "${PYTHON_CHECKED:-}" ] && return 0
    PYTHON_VERSION="$(tr -d '[:space:]' < "$(dirname "$0")/../.python-version")"
    PYTHON_SERIES="$(printf '%s' "$PYTHON_VERSION" | cut -d. -f1,2)"
    # However many components the pin names is how many are compared, so
    # `3.14` is a series contract and `3.14.6` would be an exact one, without
    # this needing to know which was chosen.
    PYTHON_PARTS="$(printf '%s' "$PYTHON_VERSION" | awk -F. '{print NF}')"
    if [ -n "${PYTHON:-}" ]; then
        :
    elif command -v "python${PYTHON_SERIES}" >/dev/null 2>&1; then
        PYTHON="python${PYTHON_SERIES}"
    else
        PYTHON="python3"
    fi
    FOUND="$("$PYTHON" -c "import sys; print('.'.join(str(p) for p in sys.version_info[:$PYTHON_PARTS]))" 2>/dev/null)" || FOUND=""
    if [ "$FOUND" != "$PYTHON_VERSION" ]; then
        echo "Error: this repo needs Python $PYTHON_VERSION (.python-version)." >&2
        echo "  '$PYTHON' is ${FOUND:-not runnable}." >&2
        echo "  Install it and put python${PYTHON_SERIES} on PATH, or set PYTHON=/path/to/python." >&2
        echo "  With a version manager: 'uv python install $PYTHON_VERSION' or 'pyenv install $PYTHON_VERSION'." >&2
        exit 1
    fi
    PYTHON_CHECKED=1
}

# Find the GNU objdump and nm of the pinned S3 toolchain. This objdump consults
# .xt.prop to skip the literal pools mixed into executable sections. LLVM objdump
# treats those bytes as instructions and reports thousands of bogus a1 writes.
require_s3_objdump() {
    # shellcheck source=tools/s3-toolchain.env
    source "$(dirname "$0")/s3-toolchain.env"
    S3_SYSROOT="$(rustup run "$S3_TOOLCHAIN" rustc --print sysroot)"
    S3_OBJDUMP="$(find "$S3_SYSROOT/xtensa-esp-elf" -type f \
        \( -name 'xtensa-esp-elf-objdump' -o -name 'objdump' \) -print -quit)"
    if [ -z "$S3_OBJDUMP" ] || [ ! -x "$S3_OBJDUMP" ]; then
        echo "error: pinned S3 GNU objdump not found in $S3_SYSROOT" >&2
        exit 1
    fi
    S3_NM="${S3_OBJDUMP%objdump}nm"
    if [ ! -x "$S3_NM" ]; then
        echo "error: pinned S3 GNU nm not found at $S3_NM" >&2
        exit 1
    fi
}

# Run checks in parallel, printing each one's output whole and in order, so
# a failure shows under its check's name. Each argument is a check name and
# its options, as in "test-host touch-ui". Checks sharing a build directory
# wait on each other's compiles; target/ is too big to copy per check.
PARALLEL_TMP=""

# Stop every check still running, and its cargo and rustc processes with it.
# Ask bash for its running jobs. A pid list can miss a check started just
# before the signal, and can still hold a reaped pid the system has reused.
parallel_cleanup() {
    local p
    for p in $(jobs -pr); do
        kill -TERM "-$p" 2>/dev/null || true
    done
    wait 2>/dev/null || true
    if [ -n "$PARALLEL_TMP" ]; then
        rm -rf "$PARALLEL_TMP"
    fi
}

run_parallel() {
    local checks=("$@")
    local i check result seconds pids=() failed=()
    local -a args

    # Give each check its own process group. The terminal's Ctrl-C then
    # reaches only this script, and the traps below stop the groups. Without
    # `set -m`, `&` jobs ignore SIGINT, and Ctrl-C would leave builds running.
    set -m
    PARALLEL_TMP="$(mktemp -d)"
    trap parallel_cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP

    for ((i = 0; i < ${#checks[@]}; i++)); do
        read -r -a args <<< "${checks[$i]}"
        (
            start=$SECONDS
            status=0
            "$0" "${args[@]}" > "$PARALLEL_TMP/$i.log" 2>&1 || status=$?
            echo $((SECONDS - start)) > "$PARALLEL_TMP/$i.seconds"
            exit "$status"
        ) &
        pids+=($!)
    done
    echo "Running ${#checks[@]} checks in parallel..."
    echo

    # Print in the order given, so the output of two runs can be diffed.
    for ((i = 0; i < ${#checks[@]}; i++)); do
        check="${checks[$i]}"
        if wait "${pids[$i]}"; then
            result=ok
        else
            result=FAILED
            failed+=("$check")
        fi
        seconds="$(cat "$PARALLEL_TMP/$i.seconds" 2>/dev/null || echo "?")"
        echo "--- $check: $result (${seconds}s) ---"
        cat "$PARALLEL_TMP/$i.log"
        echo
    done

    if [ ${#failed[@]} -ne 0 ]; then
        echo "check.sh $COMMAND: ${#failed[@]} of ${#checks[@]} failed:" >&2
        printf '  %s\n' "${failed[@]}" >&2
        exit 1
    fi
    echo "check.sh $COMMAND: all ${#checks[@]} checks passed."
}

# Run cheap checks first, so their output shows while the cargo ones run.
# Split the host tests by feature set, since cargo runs one test binary at a
# time and one `cargo test` leaves most cores idle.
FAST_CHECKS=(fmt ruff test-bench test-tools dep-boundaries clippy-host
    "test-host default" "test-host touch-ui" test-host-x3)

COMMAND="$1"
shift || true

case "$COMMAND" in
    fmt)
        echo "Running formatting checks..."
        cargo fmt --all -- --check
        cargo fmt --manifest-path fw-s3/Cargo.toml -- --check
        ;;
    clippy-host)
        echo "Running host clippy..."
        cargo clippy \
            --target "$HOST_TARGET" --all-targets -- -D warnings
        echo "Running host clippy (touch-ui)..."
        cargo clippy -p app-core -p ui -p fw-common -p storage \
            --features touch-ui,storage/outline-fonts --target "$HOST_TARGET" --all-targets -- -D warnings
        echo "Running host clippy (device-x3)..."
        cargo clippy -p display -p ui -p storage -p reader-cache \
            --features device-x3 --target "$HOST_TARGET" --all-targets -- -D warnings
        echo "Running host clippy (bench-selftest, serial-log)..."
        cargo clippy -p fw-common -p upload-store -p storage \
            --features fw-common/bench-selftest,upload-store/bench-selftest,storage/bench-selftest,storage/serial-log \
            --target "$HOST_TARGET" --all-targets -- -D warnings
        echo "Running host clippy (powercut-selftest)..."
        cargo clippy -p storage --features powercut-selftest --target "$HOST_TARGET" --all-targets -- -D warnings
        ;;
    clippy-firmware)
        # No argument keeps the local all-board gate; CI selects one board
        # per matrix runner without losing any supported feature combination.
        DEVICE="${1:-both}"
        case "$DEVICE" in
            both|x4|x3) ;;
            *) echo "usage: $0 clippy-firmware [x4|x3]" >&2; exit 2 ;;
        esac

        if [ "$DEVICE" != x3 ]; then
            echo "Running firmware clippy for X4..."
            tools/cargo-c3.sh clippy -p fw-c3 -- -D warnings
            echo "Running firmware clippy with serial-log disabled for X4..."
            tools/cargo-c3.sh clippy -p fw-c3 --no-default-features -- -D warnings
            echo "Running firmware clippy with RTOS light sleep for X4..."
            tools/cargo-c3.sh clippy -p fw-c3 --features light-sleep -- -D warnings
            echo "Running firmware clippy with RTOS light sleep, without serial-log, for X4..."
            tools/cargo-c3.sh clippy -p fw-c3 --no-default-features --features light-sleep -- -D warnings
            echo "Running firmware clippy for the powercut campaign for X4..."
            tools/cargo-c3.sh clippy -p fw-c3 --features powercut-selftest -- -D warnings
            echo "Running firmware clippy for X4 ota-selftest..."
            tools/cargo-c3.sh clippy -p fw-c3 --features ota-selftest -- -D warnings
            echo "Running firmware clippy for X4 bench-selftest..."
            tools/cargo-c3.sh clippy -p fw-c3 --features bench-selftest -- -D warnings
        fi
        if [ "$DEVICE" != x4 ]; then
            echo "Running firmware clippy for X3 (light sleep enabled by default)..."
            tools/cargo-c3.sh clippy -p fw-c3 --features device-x3 -- -D warnings
            echo "Running firmware clippy without serial-log for X3 (light sleep enabled)..."
            tools/cargo-c3.sh clippy -p fw-c3 --no-default-features --features device-x3 -- -D warnings
            echo "Running firmware clippy with light sleep opted out for X3..."
            tools/cargo-c3.sh clippy -p fw-c3 --features device-x3,no-light-sleep -- -D warnings
            echo "Running firmware clippy without serial-log or light sleep for X3..."
            tools/cargo-c3.sh clippy -p fw-c3 --no-default-features --features device-x3,no-light-sleep -- -D warnings
            echo "Running firmware clippy for the powercut campaign for X3..."
            tools/cargo-c3.sh clippy -p fw-c3 --features device-x3,powercut-selftest -- -D warnings
            echo "Running firmware clippy for X3 ota-selftest..."
            tools/cargo-c3.sh clippy -p fw-c3 --features device-x3,ota-selftest -- -D warnings
            echo "Running firmware clippy for X3 bench-selftest..."
            tools/cargo-c3.sh clippy -p fw-c3 --features device-x3,bench-selftest -- -D warnings
        fi
        ;;
    test-host)
        # No argument runs both feature sets. CI gives each its own job.
        FEATURE_SET="${1:-both}"
        case "$FEATURE_SET" in
            both|default|touch-ui) ;;
            *) echo "usage: $0 test-host [default|touch-ui]" >&2; exit 2 ;;
        esac
        if [ "$FEATURE_SET" != touch-ui ]; then
            echo "Running host tests..."
            cargo test --target "$HOST_TARGET"
        fi
        if [ "$FEATURE_SET" != default ]; then
            echo "Running host tests (touch-ui)..."
            cargo test -p app-core -p ui -p fw-common -p storage \
                --features touch-ui,storage/outline-fonts --target "$HOST_TARGET"
        fi
        ;;
    test-host-x3)
        # The UC8253 panel driver is behind `device-x3`, so its tests -- the
        # controller step plans among them -- are invisible to the run above.
        # `device-x3` flips the whole workspace to X3 geometry, so scope
        # tests outside display to the geometry-aware preview fixtures.
        echo "Running X3 host tests..."
        cargo test -p display --features device-x3 --target "$HOST_TARGET"
        # Run only the preview-specific tests in the other crates: their
        # unrelated fixtures may assume X4 geometry. `shared_spi` draws nothing,
        # and the C3 boards compile it too.
        cargo test -p ui --features display/device-x3 --target "$HOST_TARGET" \
            settings_preview_updates_with_typography_and_stays_bounded
        cargo test -p storage --features device-x3 --target "$HOST_TARGET" \
            --test settings_preview_scenarios --test shared_spi_scenarios
        ;;
    golden-frames)
        echo "Checking emulator golden frames for X4..."
        cargo run --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x4 \
            --no-default-features -- --scenario fixtures/scenarios --check fixtures/golden
        
        echo "Checking emulator golden frames for X3..."
        cargo run --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x3 \
            --no-default-features --features device-x3 -- --scenario fixtures/scenarios --check fixtures/golden
        ;;
    test-emulator)
        # tools/emulator is its own cargo workspace, so the root fmt and
        # clippy-host never reach it. Each board compiles a different panel
        # model, and the desktop window lives behind `gui`, so lint and test
        # both feature sets per board.
        echo "Checking emulator formatting..."
        cargo fmt --manifest-path tools/emulator/Cargo.toml -- --check

        echo "Running emulator clippy for X4..."
        cargo clippy --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x4 \
            --no-default-features --all-targets -- -D warnings
        cargo clippy --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x4 \
            --no-default-features --features gui --all-targets -- -D warnings

        echo "Running emulator tests (including reading goldens) for X4..."
        cargo test --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x4 \
            --no-default-features
        cargo test --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x4 \
            --no-default-features --features gui

        echo "Running emulator clippy for X3..."
        cargo clippy --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x3 \
            --no-default-features --features device-x3 --all-targets -- -D warnings
        cargo clippy --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x3 \
            --no-default-features --features device-x3,gui --all-targets -- -D warnings

        echo "Running emulator tests (including reading goldens) for X3..."
        cargo test --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x3 \
            --no-default-features --features device-x3
        cargo test --manifest-path tools/emulator/Cargo.toml --target "$HOST_TARGET" \
            --target-dir tools/emulator/target/x3 \
            --no-default-features --features device-x3,gui
        ;;
    web-emulator)
        # tools/web-emulator is its own cargo workspace, so nothing above
        # reaches it. It stands in for the storage task, so a reducer wait it
        # does not answer compiles cleanly and freezes the page; its tests
        # are what catch that. Both boards, because the site serves both.
        #
        # tools/web-reader is a third workspace: the storage task itself over a
        # card in memory, for a visitor's own book.
        for web_tool in web-emulator web-reader; do
            WEB_MANIFEST=(--manifest-path tools/$web_tool/Cargo.toml)
            echo "Checking $web_tool formatting..."
            cargo fmt "${WEB_MANIFEST[@]}" -- --check

            echo "Running $web_tool clippy and tests for X4..."
            cargo clippy "${WEB_MANIFEST[@]}" --target "$HOST_TARGET" --all-targets -- -D warnings
            cargo test "${WEB_MANIFEST[@]}" --target "$HOST_TARGET"

            echo "Running $web_tool clippy and tests for X3..."
            cargo clippy "${WEB_MANIFEST[@]}" --target "$HOST_TARGET" --all-targets \
                --features device-x3 -- -D warnings
            cargo test "${WEB_MANIFEST[@]}" --target "$HOST_TARGET" --features device-x3

            # The browser build is a different target with its own cfgs; the
            # host runs above do not prove it compiles.
            echo "Running $web_tool clippy for the browser build, X4 and X3..."
            cargo clippy "${WEB_MANIFEST[@]}" --target wasm32-unknown-unknown -- -D warnings
            cargo clippy "${WEB_MANIFEST[@]}" --target wasm32-unknown-unknown \
                --features device-x3 -- -D warnings
        done

        # The font converter is a workspace too. It has no board in it.
        WEB_MANIFEST=(--manifest-path tools/web-fonts/Cargo.toml)
        echo "Checking web-fonts formatting, clippy and tests..."
        cargo fmt "${WEB_MANIFEST[@]}" -- --check
        cargo clippy "${WEB_MANIFEST[@]}" --target "$HOST_TARGET" --all-targets -- -D warnings
        cargo test "${WEB_MANIFEST[@]}" --target "$HOST_TARGET"
        cargo clippy "${WEB_MANIFEST[@]}" --target wasm32-unknown-unknown -- -D warnings
        ;;
    preview)
        PREVIEW_MANIFEST=(--manifest-path tools/preview/Cargo.toml)
        echo "Checking preview formatting..."
        cargo fmt "${PREVIEW_MANIFEST[@]}" -- --check
        echo "Running preview clippy (default, device-x3, touch-ui, device-x3+touch-ui)..."
        cargo clippy "${PREVIEW_MANIFEST[@]}" --target "$HOST_TARGET" --all-targets -- -D warnings
        cargo clippy "${PREVIEW_MANIFEST[@]}" --target "$HOST_TARGET" --all-targets \
            --features device-x3 -- -D warnings
        cargo clippy "${PREVIEW_MANIFEST[@]}" --target "$HOST_TARGET" --all-targets \
            --features touch-ui -- -D warnings
        cargo clippy "${PREVIEW_MANIFEST[@]}" --target "$HOST_TARGET" --all-targets \
            --features device-x3,touch-ui -- -D warnings
        ;;
    build-firmware)
        echo "Building firmware for X4..."
        tools/cargo-c3.sh build -p fw-c3 --release
        
        echo "Building firmware for X3..."
        tools/cargo-c3.sh build -p fw-c3 --release --features device-x3
        ;;
    stack-frames)
        # One ELF path serves both boards. Local verification keeps the
        # sequential all-board check, while CI isolates one board per runner.
        DEVICE="${1:-both}"
        case "$DEVICE" in
            both|x4|x3) ;;
            *) echo "usage: $0 stack-frames [x4|x3]" >&2; exit 2 ;;
        esac
        require_python
        echo "Running stack frame analyzer unit tests..."
        "$PYTHON" -m unittest tools/stack_frames.py

        if [ "$DEVICE" != x3 ]; then
            echo "Checking firmware stack frames for X4..."
            tools/cargo-c3.sh build -p fw-c3 --release
            "$PYTHON" tools/stack_frames.py target/riscv32imc-unknown-none-elf/release/fw-c3
            echo "Checking light-sleep firmware stack frames for X4..."
            tools/cargo-c3.sh build -p fw-c3 --release --features light-sleep
            "$PYTHON" tools/stack_frames.py target/riscv32imc-unknown-none-elf/release/fw-c3
        fi
        if [ "$DEVICE" != x4 ]; then
            echo "Checking firmware stack frames for X3 (light sleep enabled by default)..."
            tools/cargo-c3.sh build -p fw-c3 --release --features device-x3
            "$PYTHON" tools/stack_frames.py target/riscv32imc-unknown-none-elf/release/fw-c3
            echo "Checking firmware stack frames for X3 with light sleep opted out..."
            tools/cargo-c3.sh build -p fw-c3 --release --features device-x3,no-light-sleep
            "$PYTHON" tools/stack_frames.py target/riscv32imc-unknown-none-elf/release/fw-c3
        fi
        ;;
    test-bench)
        # The bench harness produces every device performance number this
        # project has. It runs on the one interpreter resolved above, which is
        # also the one an operator captures with -- a single version, so a
        # budget cannot be enforced in CI and silently skipped on the bench.
        require_python
        echo "Running bench harness tests..."
        "$PYTHON" -m unittest discover -s tools/bench -p 'test_*.py'
        ;;
    test-tools)
        # Operator tooling whose *analysis* decides a pass or a fail, and so
        # cannot be left to be exercised only on a bench. The powercut
        # campaign's landing logic is the whole of what turns an installer
        # durability defect into a reported failure; a bug there reports
        # green on a broken card.
        require_python
        echo "Running device tool tests..."
        "$PYTHON" -m unittest tools/powercut_campaign.py
        "$PYTHON" -m unittest tools/check_dep_boundaries.py
        ;;
    dep-boundaries)
        require_python
        echo "Checking dependency boundaries..."
        "$PYTHON" tools/check_dep_boundaries.py "$@"
        ;;
    s3-lint|s3-stack-frames)
        # Match the C3 board selection: an S3 board is a Cargo feature and a
        # matrix entry, not another toolchain job.
        S3_BOARD="${1:-x4-pro}"
        case "$S3_BOARD" in
            x4-pro|sticky) ;;
            *) echo "usage: $0 {s3-lint|s3-stack-frames} [x4-pro|sticky]" >&2; exit 2 ;;
        esac
        require_python
        tools/cargo-s3.sh --version
        S3_FEATURES="$S3_BOARD,serial-log"
        if [ "$COMMAND" = s3-lint ]; then
            # shellcheck source=tools/s3-toolchain.env
            source "$(dirname "$0")/s3-toolchain.env"
            echo "Checking shared crates with S3 compiler ($S3_TOOLCHAIN)..."
            RUSTUP_TOOLCHAIN="$S3_TOOLCHAIN" tools/cargo.sh check --target "$HOST_TARGET" --locked
            "$PYTHON" tools/check_dep_boundaries.py --require-s3
            for selftest in "" ",ota-selftest" ",font-selftest" ",bench-selftest"; do
                echo "Clippy: S3 $S3_BOARD features $S3_FEATURES$selftest"
                tools/cargo-s3.sh clippy --release --locked --no-default-features \
                    --features "$S3_FEATURES$selftest" -- -D warnings
            done
            echo "Clippy: S3 $S3_BOARD without serial-log"
            tools/cargo-s3.sh clippy --release --locked --no-default-features \
                --features "$S3_BOARD" -- -D warnings
        else
            # The same features as tools/build-release.sh.
            [ "$S3_BOARD" = sticky ] && S3_FEATURES=sticky
            echo "Building S3 $S3_BOARD release firmware ($S3_FEATURES) and checking Rust stack frames..."
            tools/cargo-s3.sh build --release --locked --no-default-features \
                --features "$S3_FEATURES"
            require_s3_objdump
            "$S3_OBJDUMP" --version | head -n 1
            "$PYTHON" -m unittest tools/stack_frames.py
            LLVM_OBJDUMP="$S3_OBJDUMP" LLVM_NM="$S3_NM" \
                "$PYTHON" tools/stack_frames.py --arch xtensa --budget 24576 \
                fw-s3/target/xtensa-esp32s3-none-elf/release/fw-s3
            "$PYTHON" -m unittest tools/sleep_entry.py
            "$0" s3-sleep-entry
        fi
        ;;
    s3-sleep-entry)
        # Both boards enter deep sleep through the same esp-hal code. This checks
        # the last S3 release build, and tools/build-release.sh runs it before
        # it packages one.
        require_python
        require_s3_objdump
        echo "Checking that deep sleep stays out of flash once its pads are off..."
        LLVM_OBJDUMP="$S3_OBJDUMP" "$PYTHON" tools/sleep_entry.py \
            fw-s3/target/xtensa-esp32s3-none-elf/release/fw-s3
        ;;
    s3)
        S3_BOARD="${1:-x4-pro}"
        # run_parallel splits a check on spaces, so refuse a board holding one
        # here. The checks then judge the board as one word.
        if [[ "$S3_BOARD" =~ [[:space:]] ]]; then
            echo "usage: $0 s3 [x4-pro|sticky]" >&2
            exit 2
        fi
        run_parallel "s3-lint $S3_BOARD" "s3-stack-frames $S3_BOARD"
        ;;
    ruff)
        # Python lint and formatting, configured in ruff.toml at the repo
        # root. Refuses to run rather than skipping when ruff is missing, for
        # the same reason --strict refuses when it cannot load its budgets: a
        # check that quietly does nothing is worse than none, because the
        # green tick still appears.
        require_python
        echo "Running Python lint and format checks..."
        if command -v ruff >/dev/null 2>&1; then
            RUFF=(ruff)
        elif "$PYTHON" -c "import ruff" >/dev/null 2>&1; then
            RUFF=("$PYTHON" -m ruff)
        else
            echo "Error: ruff not found. Install the pinned version:" >&2
            echo "  uv tool install ruff==0.16.1" >&2
            echo "  pipx install ruff==0.16.1" >&2
            echo "  pip install ruff==0.16.1" >&2
            echo "(ruff.toml pins the version; brew installs whichever" >&2
            echo " release is current, which may not match.)" >&2
            exit 1
        fi
        "${RUFF[@]}" check .
        # `--check` only reports; `ruff format .` is what fixes it.
        "${RUFF[@]}" format --check .
        ;;
    fast)
        run_parallel "${FAST_CHECKS[@]}"
        ;;
    emulator)
        run_parallel golden-frames test-emulator web-emulator preview
        ;;
    firmware)
        # stack-frames stays one check, since both boards build to one ELF path.
        run_parallel clippy-firmware stack-frames
        ;;
    s3-stack-frames-all)
        # One check for both boards, since they build to one ELF path.
        "$0" s3-stack-frames x4-pro
        "$0" s3-stack-frames sticky
        ;;
    all)
        ALL_CHECKS=("${FAST_CHECKS[@]}" golden-frames test-emulator web-emulator preview
            clippy-firmware stack-frames)
        if [ -f "target/toolchains/export-esp.sh" ]; then
            ALL_CHECKS+=("s3-lint x4-pro" "s3-lint sticky" s3-stack-frames-all)
        else
            echo "Skipping S3 checks (target/toolchains/export-esp.sh missing; run tools/setup-s3.sh for X4 Pro and Sticky)."
        fi
        run_parallel "${ALL_CHECKS[@]}"
        ;;
    *)
        echo "Usage: $0 {fmt|clippy-host|clippy-firmware|test-host|test-host-x3|test-bench|test-tools|dep-boundaries|s3-lint|s3-stack-frames|s3-stack-frames-all|s3-sleep-entry|s3|ruff|golden-frames|test-emulator|web-emulator|preview|build-firmware|stack-frames|fast|emulator|firmware|all}"
        echo "  'all' runs all required C3/root checks, plus S3 when tools/setup-s3.sh is installed."
        exit 1
        ;;
esac
