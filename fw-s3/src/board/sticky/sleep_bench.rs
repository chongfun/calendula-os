//! The `deep-sleep` bench scenario. Each boot checks the wake that started it,
//! once the first frame is on the glass, and the scenario then sleeps again.

use core::sync::atomic::Ordering;

use display::epd::RefreshMode;
use embassy_time::Duration;
use esp_hal::rtc_cntl::{reset_reason, wakeup_cause, SocResetReason, WakeupSource};
use esp_hal::system::Cpu;
use fw_common::bench_selftest::{note_sleep_cycle, SleepCycle};
use portable_atomic::AtomicU32;

use super::{pads, touch};

const CYCLES: u32 = 10;
/// More than one round of resets takes.
const TOUCH_LIMIT: Duration = Duration::from_secs(3);

/// Sleeps since the last boot that was not a wake.
#[allow(unsafe_code)] // #[ram] expands to the unsafe link_section attribute.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static SLEEPS: AtomicU32 = AtomicU32::new(0);

/// Whether this build is for this scenario.
pub fn selected() -> bool {
    option_env!("BENCH_SCENARIO") == Some("deep-sleep")
}

/// Log what this boot found, and tell the scenario whether all of it was right.
/// A boot that is not a wake starts the count again and has no holds to check.
pub async fn report(first: RefreshMode, first_ms: u64, psram_ready: bool) {
    let reset = reset_reason(Cpu::ProCpu);
    let wake = wakeup_cause();
    let slept = reset == Some(SocResetReason::CoreDeepSleep);
    let number = if slept {
        SLEEPS.load(Ordering::Relaxed).saturating_add(1)
    } else {
        0
    };
    SLEEPS.store(number, Ordering::Relaxed);

    let psram_unfinished = crate::psram::unfinished_starts();
    let holds_ok = pads::boot_was_clean(slept);
    // The input task of a bench build reads every sensor before it starts touch,
    // so the first frame can be done before the controller is.
    let touch_addr = touch::wait_for_address(TOUCH_LIMIT).await;
    let wake_ok = !slept || wake.contains(WakeupSource::Timer);
    let ok = holds_ok
        && wake_ok
        && psram_ready
        && psram_unfinished == 0
        && first == RefreshMode::Full
        && touch_addr != 0;
    esp_println::println!(
        "bench: sticky sleep result={} cycle={}/{} reset={:?} wake={:?} holds_ok={} psram_ready={} psram_unfinished={} first_refresh={:?} first_refresh_ms={} touch_addr=0x{:02X}",
        if ok { "ok" } else { "failed" },
        number,
        CYCLES,
        reset,
        wake,
        holds_ok,
        psram_ready,
        psram_unfinished,
        first,
        first_ms,
        touch_addr,
    );
    pads::log_levels();
    note_sleep_cycle(SleepCycle {
        number,
        last: number >= CYCLES,
        ok,
    });
}
