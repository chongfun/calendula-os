//! The `touch-report` bench scenario, and the count of touch reports that every
//! bench build logs once a minute.

use app_core::DisplayOrientation;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::i2c::master::I2c;
use esp_hal::Async;
use fw_common::board::TouchPollResult;
use fw_common::sticky_touch::{map_touch_point, panel_point};
use fw_common::TouchPollOutcome;
use hal_ext::bm8563::{self, Bm8563};
use hal_ext::bq27220::Bq27220;

use super::touch::{address, gesture_name, Touch};
use super::{pads, temperature};

const CYCLES: u32 = 10;
/// More than one round of resets takes.
const START_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether this build is for this scenario.
pub fn selected() -> bool {
    option_env!("BENCH_SCENARIO") == Some("touch-report")
}

/// Cuts the touch rail ten times and starts the controller again, while it reads
/// the gauge, the SHT40 and the clock on the other bus. Returns whether the
/// controller came back every time and no sensor read failed.
pub async fn cycle_rail(touch: &mut Touch, sensors: &mut I2c<'static, Async>) -> bool {
    let mut all_ok = true;
    for cycle in 1..=CYCLES {
        touch.restart();
        let started = Instant::now();
        let (mut reads, mut failed) = (0u32, 0u32);
        let addr = loop {
            touch.poll().await;
            let gauge_ok = Bq27220::new(&mut *sensors).read().await.is_ok();
            let sht40_ok = temperature::read_sht40(&mut *sensors).await.is_ok();
            // A clock that lost its time still answers.
            let clock_ok = Bm8563::with_addr(&mut *sensors, bm8563::DEFAULT_ADDR)
                .read_time()
                .await
                .is_ok();
            reads += 3;
            failed += u32::from(!gauge_ok) + u32::from(!sht40_ok) + u32::from(!clock_ok);
            let addr = address();
            if addr != 0 || started.elapsed() > START_TIMEOUT {
                break addr;
            }
            Timer::after_millis(5).await;
        };
        let ok = addr != 0 && failed == 0;
        all_ok &= ok;
        esp_println::println!(
            "bench: sticky touch rail result={} cycle={}/{} addr=0x{:02X} start_ms={} sensor_reads={} sensor_failed={}",
            if ok { "ok" } else { "failed" },
            cycle,
            CYCLES,
            addr,
            started.elapsed().as_millis(),
            reads,
            failed,
        );
    }
    pads::log_levels();
    all_ok
}

/// What the polls that the controller answered found since boot.
pub struct ReportCounts {
    polls: u32,
    contacts: u32,
    lifts: u32,
    errors: u32,
    down: bool,
    /// Polls left until the next line.
    until_line: u32,
}

impl ReportCounts {
    /// About a minute.
    const LINE_EVERY: u32 = 3_500;

    pub const fn new() -> Self {
        Self {
            polls: 0,
            contacts: 0,
            lifts: 0,
            errors: 0,
            down: false,
            until_line: Self::LINE_EVERY,
        }
    }

    pub fn note(
        &mut self,
        orientation: DisplayOrientation,
        result: TouchPollResult,
        outcome: &TouchPollOutcome,
    ) {
        if result == TouchPollResult::Unavailable {
            return;
        }
        self.polls += 1;
        match result {
            TouchPollResult::NoReport | TouchPollResult::Unavailable => {}
            TouchPollResult::Sample(sample) => {
                let down = sample.count > 0;
                self.contacts += u32::from(down && !self.down);
                self.lifts += u32::from(!down && self.down);
                self.down = down;
            }
            TouchPollResult::TransportError => self.errors += 1,
        }
        if selected() {
            log_report(orientation, result, outcome);
        }
        self.until_line -= 1;
        if self.until_line == 0 {
            self.until_line = Self::LINE_EVERY;
            esp_println::println!(
                "bench: sticky touch polls={} contacts={} lifts={} errors={} t_ms={}",
                self.polls,
                self.contacts,
                self.lifts,
                self.errors,
                Instant::now().as_millis(),
            );
        }
    }
}

/// One line for each report. A poll without a report gets one only when the
/// recognizer reports a gesture on it, for example a hold.
fn log_report(
    orientation: DisplayOrientation,
    result: TouchPollResult,
    outcome: &TouchPollOutcome,
) {
    let gesture = outcome.gesture.map_or("none", gesture_name);
    let action = outcome.action.map(|(action, _)| action);
    let (kind, count, raw) = match result {
        TouchPollResult::Sample(sample) => match sample.raw_point {
            Some(raw) => ("contact", sample.count, raw),
            None => ("lift", 0, Default::default()),
        },
        TouchPollResult::TransportError => ("error", 0, Default::default()),
        TouchPollResult::NoReport if outcome.gesture.is_some() => {
            ("no-report", 0, Default::default())
        }
        TouchPollResult::NoReport | TouchPollResult::Unavailable => return,
    };
    if kind != "contact" {
        esp_println::println!(
            "bench: touch report={} gesture={} action={:?}",
            kind,
            gesture,
            action,
        );
        return;
    }
    let (panel, logical) = (panel_point(raw), map_touch_point(orientation, raw));
    esp_println::println!(
        "bench: touch report=contact n={} raw={},{} panel={},{} logical={},{} orient={:?} gesture={} action={:?}",
        count,
        raw.x,
        raw.y,
        panel.x,
        panel.y,
        logical.x,
        logical.y,
        orientation,
        gesture,
        action,
    );
}
