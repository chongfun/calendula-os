//! The `deep-sleep` bench scenario. Each boot checks the wake that started it,
//! once the first refresh has been tried, and the scenario then sleeps again.
//! [`fw_common::sleep_run`] has the verdict.

use core::sync::atomic::Ordering;

use display::epd::RefreshMode;
use embassy_time::Duration;
use esp_hal::rtc_cntl::{reset_reason, wakeup_cause, Rtc, SocResetReason, WakeupSource};
use esp_hal::system::Cpu;
use fw_common::bench_selftest::{note_sleep_cycle, SleepCycle};
use fw_common::sleep_run::{judge, BootStart, SleepBoot, SleepVerdict};
use portable_atomic::AtomicU32;

use super::panel::FirstFlush;
use super::{pads, touch};

const CYCLES: u8 = 10;
/// How long after the first refresh the controller may answer. This is more than
/// one round of resets takes.
const TOUCH_LIMIT: Duration = Duration::from_secs(3);

/// The run, as a [`SleepRun`](fw_common::sleep_run::SleepRun) word.
#[allow(unsafe_code)] // #[ram] expands to the unsafe link_section attribute.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static RUN: AtomicU32 = AtomicU32::new(0);

/// When the last sleep began, on the RTC.
#[allow(unsafe_code)] // As above.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static SLEPT_AT_MS: AtomicU32 = AtomicU32::new(0);

/// The held pads that read another level as the last sleep began, low half first.
#[allow(unsafe_code)] // As above.
#[esp_hal::ram(unstable(rtc_fast, persistent))]
static SLEEP_WRONG: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

/// When this boot began, on the RTC.
static BOOTED_AT_MS: AtomicU32 = AtomicU32::new(0);

/// Whether this build is for this scenario.
pub fn selected() -> bool {
    option_env!("BENCH_SCENARIO") == Some("deep-sleep")
}

/// Time since power-on. Deep sleep and resets do not stop it.
#[allow(unsafe_code)]
fn rtc_ms() -> u32 {
    // SAFETY: nothing else in this firmware takes the RTC timer, and this only
    // reads it.
    let rtc = Rtc::new(unsafe { esp_hal::peripherals::RTC_TIMER::steal() });
    rtc.time_since_power_up().as_millis() as u32
}

/// Record the start of a sleep, with the held pads that read another level.
pub fn note_sleep(wrong: u64) {
    SLEEP_WRONG[0].store(wrong as u32, Ordering::Relaxed);
    SLEEP_WRONG[1].store((wrong >> 32) as u32, Ordering::Relaxed);
    SLEPT_AT_MS.store(rtc_ms(), Ordering::Relaxed);
}

/// Record the start of this boot.
pub fn note_boot() {
    BOOTED_AT_MS.store(rtc_ms(), Ordering::Relaxed);
}

/// Log what this boot found, judge it, and tell the scenario.
pub async fn report(first: FirstFlush, psram_ready: bool) {
    let reset = reset_reason(Cpu::ProCpu);
    let wake = wakeup_cause();
    let slept = reset == Some(SocResetReason::CoreDeepSleep);
    let asleep_ms = BOOTED_AT_MS
        .load(Ordering::Relaxed)
        .wrapping_sub(SLEPT_AT_MS.load(Ordering::Relaxed));
    let sleep_wrong = u64::from(SLEEP_WRONG[1].load(Ordering::Relaxed)) << 32
        | u64::from(SLEEP_WRONG[0].load(Ordering::Relaxed));
    let psram_unfinished = crate::psram::unfinished_before_this_boot();
    let holds_ok = pads::boot_was_clean(slept);
    // The input task of a bench build reads every sensor before it starts touch,
    // so the first frame can be done before the controller is.
    let touch_addr = touch::address_by(first.ended + TOUCH_LIMIT).await;

    let boot = SleepBoot {
        start: if slept {
            BootStart::Wake
        } else {
            BootStart::Reset(reset.map_or(0, |reason| reason as u8))
        },
        timer_woke: wake.contains(WakeupSource::Timer),
        asleep_ms,
        sleep_levels_ok: sleep_wrong == 0,
        holds_ok,
        psram_ok: psram_ready && psram_unfinished == 0,
        first_refresh_ok: first.ran == Some(RefreshMode::Full),
        touch_ok: touch_addr != 0,
    };
    let run = judge(RUN.load(Ordering::Relaxed), &boot, CYCLES);
    RUN.store(run.to_word(), Ordering::Relaxed);

    let ok = !matches!(run.verdict, SleepVerdict::Failed(_));
    esp_println::println!(
        "bench: sticky sleep result={} cycle={}/{} verdict={:?} reset={:?} wake={:?}",
        if ok { "ok" } else { "failed" },
        run.cycle,
        CYCLES,
        run.verdict,
        reset,
        wake,
    );
    // The last sleep means nothing on a boot that did not come from one.
    if slept {
        esp_println::println!(
            "bench: sticky slept ms={} wrong_level={:#x} held_reads_wrong={:#x}",
            asleep_ms,
            sleep_wrong,
            pads::held_reads_wrong(),
        );
    }
    esp_println::println!(
        "bench: sticky boot holds_ok={} psram_ready={} psram_unfinished={} first_refresh={:?} first_refresh_ms={} touch_addr=0x{:02X}",
        holds_ok,
        psram_ready,
        psram_unfinished,
        first.ran,
        first.took_ms,
        touch_addr,
    );
    pads::log_levels();
    note_sleep_cycle(SleepCycle {
        number: u32::from(run.cycle),
        last: run.verdict == SleepVerdict::Passed,
        ok,
    });
}
