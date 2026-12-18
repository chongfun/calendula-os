use crate::light_sleep::{self, Hold};
use crate::{AppView, Button, InputEvent, INPUT_EVENTS, WAKE_PIN_HANDOFF, WAKE_PIN_REQUESTS};
use app_core::buttons::{
    classify, HardwareButton, PowerEdge, StableButton, StableEvent, NAV, PAGE,
};
use embassy_futures::select::select;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcCalScheme, AdcPin};
use esp_hal::gpio::Input;
#[cfg(not(feature = "device-x3"))]
use esp_hal::peripherals::GPIO0;
use esp_hal::peripherals::{ADC1, APB_SARADC, GPIO1, GPIO2};
#[cfg(feature = "device-x3")]
use portable_atomic::AtomicU32;
use portable_atomic::{AtomicBool, Ordering};

type BoardAdc = ADC1<'static>;
type BoardAdcDriver = Adc<'static, BoardAdc, esp_hal::Blocking>;

/// The X3's fuel gauge on the shared I2C bus (GPIO0/GPIO20). The X4 has no
/// gauge; its battery comes from the aux ADC below.
#[cfg(feature = "device-x3")]
pub type BatteryGauge =
    hal_ext::bq27220::Bq27220<esp_hal::i2c::master::I2c<'static, esp_hal::Async>>;

// 15 ms polling; the tick-based constants below are scaled to keep their
// wall-clock behavior.
const POLL_MS: u64 = 15;
// Keep this cadence with light sleep enabled: only the 0 V ladder positions
// can wake by GPIO, so shorter taps on other buttons need regular ADC polls.
const CALIBRATION_ONLY: bool = false;
const RAW_LOG_ENABLED: bool = false;
// On the X4 a ladder press lands on its final reading within a millisecond
// and does not bounce (1 ms traces, October 2026), so a press is confirmed
// by a second reading 2 ms after the first rather than a whole poll later:
// 0-17 ms from press to event instead of 15-30. Releases do chatter: the
// front-right button read between 6 and 455 for up to 24 ms before going
// idle, always in its own band or in none. So a release waits for three
// idle polls (30-45 ms), and chatter can't end a press and start another.
// The X3's ladders have not been traced and keep two polls each way.
#[cfg(not(feature = "device-x3"))]
const FAST_PRESS: bool = true;
#[cfg(feature = "device-x3")]
const FAST_PRESS: bool = false;
const PRESS_CONFIRM_MS: u64 = 2;
const RAW_LOG_TICKS: u8 = 67;
// Battery moves over minutes, not ticks: sample the gauge/ADC once per
// ~3 s instead of at the top of every 15 ms tick. On the X3 each sample
// is two clock-stretched BQ27220 write_reads (up to ~5 ms each behind the
// raised bus timeout), awaited ahead of the button ADC reads — per-tick
// sampling cost input jitter and standing I2C traffic for a value the UI
// hysteresis-holds anyway. Buttons still sample every tick.
const BATTERY_SAMPLE_TICKS: u32 = 200;
/// Values of `APB_SARADC.CTRL.XPD_SAR_FORCE`, which powers the SAR ADC's
/// analog front end. ESP-IDF's `adc_ll` uses the same three.
const XPD_SAR_BY_FSM: u8 = 0b00;
const XPD_SAR_FORCE_OFF: u8 = 0b10;
const XPD_SAR_FORCE_ON: u8 = 0b11;
/// Wait between powering the front end and starting a conversion. This is
/// upstream's value (marigold-os 49acfdd9), tried there on the X4 only, so
/// each burst also drops its first conversion ([`start_burst`]). The code
/// spins for this wait, because a timer round trip costs more.
const SAR_SETTLE_US: u32 = 10;
/// Longest wait for one conversion. Upstream puts a conversion at 10 to
/// 15 us, so only a stalled ADC reaches this.
const ADC_CONVERSION_TIMEOUT_US: u64 = 500;
/// Gap between clearing and setting `onetime_start` when a stalled
/// conversion is started again. esp-hal notes that the ADC's digital
/// controller can miss an edge shorter than three of its clock cycles; this
/// covers three cycles of any clock down to 600 kHz.
const ADC_RESTART_GAP_US: u32 = 5;
/// Logged in place of a ladder reading the ADC did not deliver. The
/// debouncer never sees it.
const LADDER_NO_READING: u16 = u16::MAX;
/// Limits the stalled-conversion log line to one a boot.
static ADC_STALL_LOGGED: AtomicBool = AtomicBool::new(false);
/// Set when the Wi-Fi session starts. That session ends in a reset, so
/// nothing clears this.
static RADIO_UP: AtomicBool = AtomicBool::new(false);
/// X3 battery telemetry, packed `GAUGE_VALID | percent << 16 | mv`, written
/// by the thread-executor `battery_run` task and read lock-free by the
/// interrupt-priority input loop — the gauge's clock-stretched I2C reads
/// (up to ~5 ms behind the raised bus timeout) have no place at interrupt
/// priority. Starts as a flat 100% so the boot paint never shows a
/// spurious 0%, with `GAUGE_VALID` clear: the input loop starts before the
/// thread executor and must not seed the app from this placeholder.
#[cfg(feature = "device-x3")]
static CACHED_GAUGE: AtomicU32 = AtomicU32::new(100 << 16);
/// Set in [`CACHED_GAUGE`] once `battery_run` has stored a real reading.
/// `percent` occupies bits 16..24, so bit 24 is free.
#[cfg(feature = "device-x3")]
const GAUGE_VALID: u32 = 1 << 24;

pub struct InputPins {
    /// Power button. Held as an `Option` because the deep-sleep path takes it:
    /// the power task re-materialises GPIO3 as the RTC wake source, which is
    /// only sound once this task's handle is gone, so `release_power_button`
    /// hands it over and stops polling. Deep sleep is terminal, so the pin
    /// never comes back.
    pub power: Option<Input<'static>>,
    /// X4 only: battery voltage on the GPIO0 ADC divider. On the X3 GPIO0 is
    /// I2C SCL, so the aux channel does not exist and the `battery_run`
    /// task's cached gauge word replaces it.
    #[cfg(not(feature = "device-x3"))]
    pub aux_pin: AdcPin<GPIO0<'static>, BoardAdc, AdcCalCurve<BoardAdc>>,
    pub nav_pin: AdcPin<GPIO1<'static>, BoardAdc, AdcCalCurve<BoardAdc>>,
    pub page_pin: AdcPin<GPIO2<'static>, BoardAdc, AdcCalCurve<BoardAdc>>,
}

#[derive(Clone, Copy)]
struct RawSample {
    aux: u16,
    nav: u16,
    page: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum FrontLayout {
    BackConfirmLeftRight,
    BackConfirmRightLeft,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum SideLayout {
    PrevNext,
    NextPrev,
}

const FRONT_LAYOUT: FrontLayout = FrontLayout::BackConfirmLeftRight;
const SIDE_LAYOUT: SideLayout = SideLayout::PrevNext;

#[embassy_executor::task]
pub async fn run(adc: BoardAdcDriver, mut pins: InputPins) {
    esp_println::println!("input: started");
    let mut sar = Sar { adc, stalled: None };
    // esp-hal's `Adc::new` leaves the front end forced on for good.
    sar_adc_power_off();

    let mut power_edge = PowerEdge::new();
    let mut nav_stable = StableButton::<FAST_PRESS>::new();
    let mut page_stable = StableButton::<FAST_PRESS>::new();
    let mut raw_log_ticks = 0u8;
    let mut reported_percent: Option<u8> = None;
    let mut battery_seeded = false;
    // (mv, percent, aux, valid) from the most recent battery sample; ticks
    // between samples reuse it. Seed on X4 immediately so Restored can
    // draw the true charge; X3 retries each poll until its async gauge seeds.
    let mut battery: (u16, u8, u16, bool) = read_power(&mut sar, &mut pins).await;
    let mut battery_ticks: u32 = if battery.3 {
        let percent = stable_percent(&mut reported_percent, battery.1);
        emit(None, percent, false);
        battery_seeded = true;
        esp_println::println!("input: battery seeded ({} mV, {}%)", battery.0, percent);
        1 % BATTERY_SAMPLE_TICKS
    } else {
        0
    };
    loop {
        // Release the input boot hold only while waiting. Sleeping across
        // ADC conversions or debounce would suspend a live peripheral.
        light_sleep::BUTTON_WAKE.reset();
        light_sleep::release(Hold::Input);
        select(
            Timer::after_millis(POLL_MS),
            light_sleep::BUTTON_WAKE.wait(),
        )
        .await;
        light_sleep::hold(Hold::Input);

        if release_power_button(&mut pins).await {
            return;
        }

        if battery_ticks == 0 || !battery_seeded {
            battery = read_power(&mut sar, &mut pins).await;
        }
        battery_ticks = (battery_ticks + 1) % BATTERY_SAMPLE_TICKS;
        let (battery_mv, raw_percent, aux, battery_valid) = battery;
        let (nav_raw, page_raw) = sample_ladders(&mut sar, &mut pins);
        let sample = RawSample {
            aux,
            nav: nav_raw.unwrap_or(LADDER_NO_READING),
            page: page_raw.unwrap_or(LADDER_NO_READING),
        };
        if RAW_LOG_ENABLED {
            raw_log_ticks = raw_log_ticks.wrapping_add(1);
            if raw_log_ticks >= RAW_LOG_TICKS {
                raw_log_ticks = 0;
                esp_println::println!(
                    "input raw: gpio0={} gpio1={} gpio2={}",
                    sample.aux,
                    sample.nav,
                    sample.page,
                );
            }
        }

        if CALIBRATION_ONLY {
            continue;
        }

        // Invalid samples are the X3 boot placeholder (flat 100%); keep them
        // out of the hysteresis state so a first real reading of 99% is not
        // held at 100% as noise against the placeholder.
        let percent = if battery_valid {
            stable_percent(&mut reported_percent, raw_percent)
        } else {
            raw_percent
        };

        // The app boots with a placeholder 100% battery and only learns the
        // real charge from a Sample, which otherwise rides on a button press.
        // Push one button-less reading now so the first screen after a wake
        // (deep sleep is terminal -- wake is a cold boot) shows the true
        // charge instead of a flat 100%. On the X3 hold the seed until
        // battery_run's first successful gauge read: this loop starts before
        // the thread executor, and seeding from the placeholder cache would
        // pin the first paint at 100% until the next button press.
        if !battery_seeded && battery_valid {
            emit(None, percent, false);
            battery_seeded = true;
            esp_println::println!("input: battery seeded ({} mV, {}%)", battery_mv, percent);
        }

        let power = pins
            .power
            .as_ref()
            .expect("power button owned by input task");
        if power_edge.sample(power.is_low()) {
            emit(Some(Button::Power), percent, false);
            log_input(Some(Button::Power), sample);
        }

        // A reading the ADC did not deliver says nothing about the key, so
        // that ladder skips the poll. Counted as no button, it would release
        // a held key and turn its next reading into a fresh press.
        let nav = match nav_raw.map(|raw| classify(raw, NAV)) {
            None => None,
            Some(reading) if nav_stable.starts_press(reading) => {
                Timer::after_millis(PRESS_CONFIRM_MS).await;
                sample_one_pin(&mut sar, &mut pins, AdcInput::Nav)
                    .and_then(|again| nav_stable.confirm(reading, classify(again, NAV)))
            }
            Some(reading) => nav_stable.update(reading),
        };
        if let Some(nav) = nav {
            emit_stable(nav, percent, sample);
        }

        let page = match page_raw.map(|raw| classify(raw, PAGE)) {
            None => None,
            Some(reading) if page_stable.starts_press(reading) => {
                Timer::after_millis(PRESS_CONFIRM_MS).await;
                sample_one_pin(&mut sar, &mut pins, AdcInput::Page)
                    .and_then(|again| page_stable.confirm(reading, classify(again, PAGE)))
            }
            Some(reading) => page_stable.update(reading),
        };
        if let Some(page) = page {
            emit_stable(page, percent, sample);
        }
    }
}

/// Surrenders the Power button to the power task if it has asked for it,
/// leaving this task with nothing on GPIO3. Returns true if ownership was
/// transferred, indicating the task should terminate.
///
/// The power task blocks on the handoff before it arms the wake source and
/// cuts power, so this costs the deep-sleep path about one poll tick, plus
/// any in-progress sample. The send never blocks in practice: the request
/// is only sent once per boot, so the single handoff slot is always free.
async fn release_power_button(pins: &mut InputPins) -> bool {
    if WAKE_PIN_REQUESTS.try_receive().is_err() {
        return false;
    }
    let power = pins
        .power
        .take()
        .expect("wake pin requested after ownership transfer");
    esp_println::println!("input: released power button for deep sleep");
    WAKE_PIN_HANDOFF.send(power).await;
    true
}

/// Read the battery, returning `(millivolts, percent, aux_raw, valid)`.
/// `aux_raw` is the debug value reported as the aux channel: the raw ADC
/// reading on the X4, the gauge voltage on the X3 (which has no aux ADC).
/// `valid` is false on the X3 until `battery_run` caches its first real
/// gauge reading, and on the X4 only while the ADC has failed every sample
/// since boot. On an I2C error the X3 keeps reporting the last cached
/// reading rather than a spurious 0%.
///
/// The X4 takes the median of five conversions in one powered burst,
/// smooths it against the earlier samples, and maps the result through a
/// Li-Po discharge curve. Its `aux_raw` is the median, before smoothing. If
/// a conversion times out it keeps the last sample, with an `aux_raw` of 0.
#[cfg(not(feature = "device-x3"))]
async fn read_power(sar: &mut Sar, pins: &mut InputPins) -> (u16, u8, u16, bool) {
    use portable_atomic::Ordering::Relaxed;

    let mut readings = [0u16; 5];
    let mut converted = true;
    start_burst(sar, pins, AdcInput::Battery);
    for reading in &mut readings {
        let Some(value) = convert(sar, pins, AdcInput::Battery) else {
            converted = false;
            break;
        };
        *reading = value;
    }
    sar_adc_power_off();
    let stored = SMOOTHED_BATTERY.load(Relaxed);
    let previous = (stored & BATTERY_SMOOTHED != 0).then_some(stored as u16);
    if !converted {
        // A missing conversion is not 0 V, so it is not averaged in. Before
        // the first sample the loop asks again on the next poll.
        return match previous {
            Some(mv) => (mv, app_core::battery::lipo_percent(mv), 0, true),
            None => (0, 100, 0, false),
        };
    }
    let aux = app_core::battery::median5(readings);
    let mv = app_core::battery::smooth_mv(previous, battery_mv(aux));
    SMOOTHED_BATTERY.store(BATTERY_SMOOTHED | u32::from(mv), Relaxed);
    (mv, app_core::battery::lipo_percent(mv), aux, true)
}

/// The X4's smoothed battery voltage between samples, `BATTERY_SMOOTHED | mv`,
/// zero until the first one. Only the input task touches it. Nothing clears
/// it: sampling never pauses while the chip runs, and deep sleep and the
/// Wi-Fi session both end in a reset.
#[cfg(not(feature = "device-x3"))]
static SMOOTHED_BATTERY: portable_atomic::AtomicU32 = portable_atomic::AtomicU32::new(0);
/// Set in [`SMOOTHED_BATTERY`] once it holds a sample. The voltage occupies
/// bits 0..16, so bit 16 is free.
#[cfg(not(feature = "device-x3"))]
const BATTERY_SMOOTHED: u32 = 1 << 16;

#[cfg(feature = "device-x3")]
async fn read_power(_sar: &mut Sar, _pins: &mut InputPins) -> (u16, u8, u16, bool) {
    let packed = CACHED_GAUGE.load(Ordering::Relaxed);
    let mv = packed as u16;
    let percent = (packed >> 16) as u8;
    (mv, percent, mv, packed & GAUGE_VALID != 0)
}

/// X3 battery telemetry, deliberately independent of the 15 ms button
/// scanner now that input runs at interrupt priority: the slow-moving
/// gauge is sampled every 30 seconds on the thread executor, and the
/// input loop reads the cached word without touching I2C. On errors the
/// last good reading stays displayed; until the first success the word
/// keeps the boot placeholder (flat 100%) with `GAUGE_VALID` clear, so the
/// input task's boot seed waits for a real reading.
#[cfg(feature = "device-x3")]
#[embassy_executor::task]
pub async fn battery_run(mut gauge: BatteryGauge) {
    let mut failures = 0u32;
    let mut counters_logged = false;
    loop {
        let reading = {
            let _awake = light_sleep::inhibit_light_sleep();
            gauge.read().await
        };
        match reading {
            Ok((mv, percent)) => {
                if failures > 0 {
                    esp_println::println!("battery: gauge recovered after {} failures", failures);
                    failures = 0;
                }
                CACHED_GAUGE.store(
                    GAUGE_VALID | u32::from(mv) | (u32::from(percent) << 16),
                    Ordering::Relaxed,
                );
                if !counters_logged {
                    counters_logged = log_charge_counters(&mut gauge, mv, percent).await;
                }
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                esp_println::println!("battery: gauge read failed ({:?})", error);
            }
        }
        let delay_secs = if CACHED_GAUGE.load(Ordering::Relaxed) & GAUGE_VALID != 0 {
            30
        } else {
            1
        };
        Timer::after_secs(delay_secs).await;
    }
}

/// Prints the gauge's charge counters once per boot: the starting point
/// for measuring draw from the charge that leaves the battery (#243).
/// Returns whether the read worked, so a failure tries again next pass.
#[cfg(feature = "device-x3")]
async fn log_charge_counters(gauge: &mut BatteryGauge, mv: u16, percent: u8) -> bool {
    let read = {
        let _awake = light_sleep::inhibit_light_sleep();
        match gauge.charge_counters().await {
            Ok(counters) => gauge.average_current_ma().await.map(|ma| (counters, ma)),
            Err(error) => Err(error),
        }
    };
    match read {
        Ok((counters, average_ma)) => {
            esp_println::println!(
                "battery: gauge mv={} soc={}% avg_ma={} remaining_mah={} full_mah={} raw_coulomb_mah={} uptime_ms={}",
                mv,
                percent,
                average_ma,
                counters.remaining_mah,
                counters.full_charge_mah,
                counters.raw_coulomb_mah,
                Instant::now().as_millis()
            );
            true
        }
        Err(error) => {
            esp_println::println!("battery: gauge counters read failed ({:?})", error);
            false
        }
    }
}

/// ADC noise straddling a percent boundary makes the displayed battery
/// flip between adjacent values on every refresh. Hold the reported
/// percent until the raw reading moves at least two points.
fn stable_percent(reported: &mut Option<u8>, raw: u8) -> u8 {
    match reported {
        Some(current) if raw.abs_diff(*current) < 2 => *current,
        _ => {
            *reported = Some(raw);
            raw
        }
    }
}

fn emit_stable(event: StableEvent, battery_percent: u8, sample: RawSample) {
    let (hardware, repeated) = match event {
        StableEvent::Pressed(button) => (button, false),
        StableEvent::Repeated(button) => (button, true),
    };
    let button = map_hardware(hardware);
    if repeated
        && matches!(button, Button::Back | Button::Confirm)
        && !matches!(
            fw_common::power_activity_snapshot().ui_view(),
            AppView::Library | AppView::Chapters
        )
    {
        return;
    }
    emit(Some(button), battery_percent, repeated);
    log_input(Some(button), sample);
}

fn emit(button: Option<Button>, battery_percent: u8, repeated: bool) {
    if let Some(btn) = button {
        crate::note_button_press();
        if btn != Button::Power {
            // Power requests sleep; navigation/page input cancels it even while
            // the app task is blocked or POWER_EVENTS is temporarily full.
            fw_common::note_physical_input_activity(fw_common::power_activity_snapshot().ui_view());
        }
    }
    let event = match (button, repeated) {
        (Some(button), true) => InputEvent::ButtonRepeat {
            button,
            battery_percent,
        },
        _ => InputEvent::Sample {
            button,
            battery_percent,
        },
    };
    if INPUT_EVENTS.try_send(event).is_ok() {
        return;
    }
    let _ = INPUT_EVENTS.try_receive();
    if INPUT_EVENTS.try_send(event).is_err() {
        esp_println::println!("input: event queue full");
    }
}

/// The X4 senses battery through a 2x divider on the aux ADC. The X3 reads
/// true voltage from its gauge, so this lives only in the X4 build.
#[cfg(not(feature = "device-x3"))]
fn battery_mv(aux_mv: u16) -> u16 {
    aux_mv.saturating_mul(2)
}

/// Log a press the scenario injected, in the shape a real one takes plus
/// the action it meant.
///
/// The harness pairs a press to a render through this line, so an injected
/// press that skips it is invisible to `page turn` and the capture comes
/// home with renders and no durations. The line keeps the real press's
/// `button=` field, the physical key the reducer will see, and adds
/// `action=`, the logical action the scenario asked for. They differ under a
/// swapped front pair or a flipped orientation, and the host pairs on the
/// action when it is present, so a genuine page turn on PagesLeft, whose key
/// is Confirm, still counts. A manual capture carries no `action=` and reads
/// exactly as before.
#[cfg(feature = "bench-selftest")]
pub(crate) fn log_injected_input(button: Button, action: Button) {
    bench_log!(
        "bench: input button={:?} action={:?} aux={} nav={} page_raw={} t_ms={}",
        Some(button),
        action,
        2000,
        0,
        0,
        Instant::now().as_millis(),
    );
}

fn log_input(button: Option<Button>, sample: RawSample) {
    bench_log!(
        "bench: input button={:?} aux={} nav={} page_raw={} t_ms={}",
        button,
        sample.aux,
        sample.nav,
        sample.page,
        Instant::now().as_millis(),
    );
}

fn map_hardware(button: HardwareButton) -> Button {
    match button {
        HardwareButton::Back => Button::Back,
        HardwareButton::Confirm => Button::Confirm,
        HardwareButton::Left => match FRONT_LAYOUT {
            FrontLayout::BackConfirmLeftRight => Button::Previous,
            FrontLayout::BackConfirmRightLeft => Button::Next,
        },
        HardwareButton::Right => match FRONT_LAYOUT {
            FrontLayout::BackConfirmLeftRight => Button::Next,
            FrontLayout::BackConfirmRightLeft => Button::Previous,
        },
        HardwareButton::Up => match SIDE_LAYOUT {
            SideLayout::PrevNext => Button::PagePrevious,
            SideLayout::NextPrev => Button::PageNext,
        },
        HardwareButton::Down => match SIDE_LAYOUT {
            SideLayout::PrevNext => Button::PageNext,
            SideLayout::NextPrev => Button::PagePrevious,
        },
    }
}

/// Opens a sampling burst. Every conversion must run between this call and
/// [`sar_adc_power_off`]. The first conversion after power on is the one
/// most likely to read an unsettled front end, so this runs one conversion
/// of `first` and drops it.
fn start_burst(sar: &mut Sar, pins: &mut InputPins, first: AdcInput) {
    sar_adc_power_on();
    let _ = convert(sar, pins, first);
}

/// Powers the SAR front end and waits [`SAR_SETTLE_US`]. Only
/// [`start_burst`] calls it.
fn sar_adc_power_on() {
    #[allow(unsafe_code)]
    // SAFETY: `xpd_sar_force` is a 2-bit field, and 0b11 forces power on.
    APB_SARADC::regs()
        .ctrl()
        .modify(|_, w| unsafe { w.xpd_sar_force().bits(XPD_SAR_FORCE_ON) });
    esp_hal::delay::Delay::new().delay_micros(SAR_SETTLE_US);
}

fn sar_adc_power_off() {
    // During a Wi-Fi session the hardware state machine gets the front end
    // back, so a forced off cannot block the radio's own use of the SAR.
    let mode = if RADIO_UP.load(Ordering::Relaxed) {
        XPD_SAR_BY_FSM
    } else {
        XPD_SAR_FORCE_OFF
    };
    #[allow(unsafe_code)]
    // SAFETY: `xpd_sar_force` is a 2-bit field. 0b00 leaves power to the
    // hardware state machine and 0b10 forces it off.
    APB_SARADC::regs()
        .ctrl()
        .modify(|_, w| unsafe { w.xpd_sar_force().bits(mode) });
}

/// Hands the SAR front end to the hardware state machine before the radio
/// starts, without waiting for the next poll to do it. The Wi-Fi task calls
/// this once.
pub(crate) fn hand_sar_to_radio() {
    RADIO_UP.store(true, Ordering::Relaxed);
    // The input task runs at interrupt priority, so it cannot run inside
    // this critical section. This leaves a burst in flight alone. The
    // burst ends in `sar_adc_power_off`, which now sees `RADIO_UP`.
    critical_section::with(|_| {
        let ctrl = APB_SARADC::regs().ctrl();
        if ctrl.read().xpd_sar_force().bits() == XPD_SAR_FORCE_OFF {
            #[allow(unsafe_code)]
            // SAFETY: `xpd_sar_force` is a 2-bit field, and 0b00 leaves
            // power to the hardware state machine.
            ctrl.modify(|_, w| unsafe { w.xpd_sar_force().bits(XPD_SAR_BY_FSM) });
        }
    });
}

/// The ADC driver, and the pin whose conversion it still counts as in flight.
struct Sar {
    adc: BoardAdcDriver,
    /// Set when a conversion times out. esp-hal 1.1.1's `Adc` refuses every
    /// other channel with `WouldBlock` until that conversion's result is
    /// read, so [`convert`] reads it out before anything else.
    stalled: Option<AdcInput>,
}

/// The pins this task converts.
#[derive(Clone, Copy)]
enum AdcInput {
    Nav,
    Page,
    #[cfg(not(feature = "device-x3"))]
    Battery,
}

/// Reads both ladders in one powered burst. `None` is a reading the ADC
/// did not deliver.
fn sample_ladders(sar: &mut Sar, pins: &mut InputPins) -> (Option<u16>, Option<u16>) {
    start_burst(sar, pins, AdcInput::Nav);
    let nav = convert(sar, pins, AdcInput::Nav);
    let page = convert(sar, pins, AdcInput::Page);
    sar_adc_power_off();
    (nav, page)
}

/// Reads one ladder pin, powering the front end for just that conversion.
fn sample_one_pin(sar: &mut Sar, pins: &mut InputPins, input: AdcInput) -> Option<u16> {
    start_burst(sar, pins, input);
    let value = convert(sar, pins, input);
    sar_adc_power_off();
    value
}

/// Converts one pin, inside a burst opened by [`start_burst`]. Returns `None`
/// if the ADC has not finished after [`ADC_CONVERSION_TIMEOUT_US`], or if a
/// conversion that stalled earlier still cannot be read out.
fn convert(sar: &mut Sar, pins: &mut InputPins, input: AdcInput) -> Option<u16> {
    if let Some(stalled) = sar.stalled {
        // Read the stalled conversion out so the driver lets go of its
        // channel. Whatever it holds may predate this burst's power on, so
        // run it again and drop the value.
        restart_conversion();
        read_pin(&mut sar.adc, pins, stalled)?;
        sar.stalled = None;
    }
    let value = read_pin(&mut sar.adc, pins, input);
    if value.is_none() {
        sar.stalled = Some(input);
        if !ADC_STALL_LOGGED.swap(true, Ordering::Relaxed) {
            esp_println::println!("input: adc conversion timed out");
        }
    }
    value
}

/// Starts the last conversion esp-hal set up once more, for one that
/// stalled. esp-hal writes the channel and attenuation only when it starts
/// a conversion, and it has refused every start since the stall, so they
/// still name the stalled pin.
fn restart_conversion() {
    let regs = APB_SARADC::regs();
    regs.int_clr().write(|w| w.adc1_done().clear_bit_by_one());
    regs.onetime_sample()
        .modify(|_, w| w.onetime_start().clear_bit());
    esp_hal::delay::Delay::new().delay_micros(ADC_RESTART_GAP_US);
    regs.onetime_sample()
        .modify(|_, w| w.onetime_start().set_bit());
}

fn read_pin(adc: &mut BoardAdcDriver, pins: &mut InputPins, input: AdcInput) -> Option<u16> {
    match input {
        AdcInput::Nav => read_adc_blocking(adc, &mut pins.nav_pin),
        AdcInput::Page => read_adc_blocking(adc, &mut pins.page_pin),
        #[cfg(not(feature = "device-x3"))]
        AdcInput::Battery => read_adc_blocking(adc, &mut pins.aux_pin),
    }
}

/// Runs one conversion and spins until it is done, since a timer round trip
/// costs more than the conversion. Returns `None` if the ADC has not
/// finished after [`ADC_CONVERSION_TIMEOUT_US`]; [`convert`] then owns the
/// recovery.
fn read_adc_blocking<P, CS>(
    adc: &mut BoardAdcDriver,
    pin: &mut AdcPin<P, BoardAdc, CS>,
) -> Option<u16>
where
    P: esp_hal::analog::adc::AdcChannel,
    CS: AdcCalScheme<BoardAdc>,
{
    let deadline = Instant::now() + Duration::from_micros(ADC_CONVERSION_TIMEOUT_US);
    loop {
        // Read the clock before the ADC, so a conversion that finished
        // while this task was preempted past the deadline still counts.
        let timed_out = Instant::now() >= deadline;
        match adc.read_oneshot(pin) {
            Ok(value) => return Some(value),
            Err(nb::Error::WouldBlock) if !timed_out => core::hint::spin_loop(),
            Err(_) => return None,
        }
    }
}
