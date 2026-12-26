//! The GT911 touch controller on I2C0, with its own rail and reset line. The
//! input task owns it and starts it one step per poll, so a controller that is
//! missing or stops answering never holds up the keys.
//!
//! The addresses, times and order of the start are from `sticky_touch.cpp` and
//! `gt911.cpp` in Seeed's OSHW-reTerminal-Sticky (MIT, 7b47ebec).

#[cfg(feature = "bench-selftest")]
use core::cell::Cell;

use app_core::touch::{EdgeSlideEndReason, GestureEvent, UiAction};
use app_core::{AppView, DisplayOrientation};
#[cfg(feature = "bench-selftest")]
use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex, Mutex};
use embassy_time::{with_timeout, Duration, Instant};
use esp_hal::efuse::{read_bit, STRAP_JTAG_SEL};
use esp_hal::gpio::{Flex, InputConfig, Level, OutputConfig, Pin as _, Pull};
use esp_hal::i2c::master::{BusTimeout, Config as I2cConfig, I2c};
use esp_hal::peripherals::{GPIO2, GPIO21, GPIO3, GPIO41, GPIO42, I2C0};
use esp_hal::time::Rate;
use esp_hal::{Async, Blocking};
use fw_common::board::TouchPollResult;
use fw_common::sticky_touch::{
    map_touch_point, panel_point, RunningTouch, TouchBringUp, TouchRead, TouchStep,
    RESETS_PER_ROUND, RETRY_AFTER_MS,
};
use fw_common::TouchPollOutcome;
use hal_ext::gt911::{Gt911, Identity, TouchTransform, ALT_ADDR, PRIMARY_ADDR};

use super::{pads, TOUCH_INT_PIN, TOUCH_SCL_PIN, TOUCH_SDA_PIN};

/// How long the input task waits for one exchange with the controller, which takes
/// well under a millisecond. The hardware ends a stuck transfer after 5 ms by itself,
/// so this limit only catches a driver that hangs. A task that prints holds the input
/// task up for a whole line at each step of a poll. A shorter limit would cancel
/// contacts during a burst of log lines.
///
/// The limit does not bound the time that the processor is blocked. After a timeout,
/// esp-hal clocks the bus free and spins for up to 50 ms while SDA stays low. The
/// board looks at the lines before each read, so a stuck bus costs at most one such
/// spin before the controller counts as lost.
const BUS_LIMIT: Duration = Duration::from_millis(100);

pub struct TouchPins {
    pub i2c0: I2C0<'static>,
    pub scl: GPIO2<'static>,
    pub sda: GPIO3<'static>,
    pub int: GPIO21<'static>,
    pub rst: GPIO41<'static>,
    pub power: GPIO42<'static>,
}

/// The controller's bus and lines, before the input task takes them.
pub struct TouchHardware {
    i2c: I2c<'static, Blocking>,
    int: Flex<'static>,
    lines: pads::TouchLines,
}

impl TouchHardware {
    pub fn new(pins: TouchPins) -> Self {
        assert_eq!(pins.scl.number(), TOUCH_SCL_PIN);
        assert_eq!(pins.sda.number(), TOUCH_SDA_PIN);
        assert_eq!(pins.int.number(), TOUCH_INT_PIN);
        let i2c = I2c::new(
            pins.i2c0,
            I2cConfig::default()
                .with_frequency(Rate::from_khz(400))
                .with_timeout(BusTimeout::BusCycles(2000)),
        )
        .expect("I2C0 configuration is static and valid")
        .with_scl(pins.scl)
        .with_sda(pins.sda);
        let mut int = Flex::new(pins.int);
        int.apply_output_config(&OutputConfig::default());
        int.apply_input_config(&InputConfig::default().with_pull(Pull::None));
        int.set_input_enable(true);
        Self {
            i2c,
            int,
            lines: pads::TouchLines::new(pins.rst, pins.power),
        }
    }

    /// Runs in the input task, so the I2C0 interrupt binds on its executor.
    pub fn into_touch(self) -> Touch {
        // GPIO3 is SDA and also a strap. The chip reads it at a reset only when
        // this fuse is set, and then it picks where the JTAG signals come from.
        esp_println::println!(
            "s3-touch: gpio3 strap high={} jtag_follows_strap={}",
            pads::gpio3_strapped_high(),
            read_bit(STRAP_JTAG_SEL),
        );
        Touch {
            i2c: self.i2c.into_async(),
            int: self.int,
            lines: self.lines,
            state: State::Starting(TouchBringUp::new(now_ms())),
            paused: false,
            log: TouchLog::new(),
        }
    }
}

enum State {
    Starting(TouchBringUp),
    Ready { addr: u8, running: RunningTouch },
}

pub struct Touch {
    i2c: I2c<'static, Async>,
    int: Flex<'static>,
    lines: pads::TouchLines,
    state: State,
    paused: bool,
    log: TouchLog,
}

impl Touch {
    /// Stops using the bus, so the board can cut the rail for deep sleep. The
    /// caller polls for the last time before this.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Carries on after a sleep that did not happen. The rail stayed on.
    pub fn resume(&mut self) {
        self.paused = false;
    }

    pub async fn poll(&mut self) -> TouchPollResult {
        if self.paused {
            return TouchPollResult::Unavailable;
        }
        match &mut self.state {
            State::Starting(bring_up) => match bring_up.poll(now_ms()) {
                Some(step) => self.run_step(step).await,
                None => TouchPollResult::Unavailable,
            },
            State::Ready { addr, running } => {
                let read = read_report(&mut self.i2c, *addr).await;
                let result = running.result(read);
                if running.is_lost() {
                    esp_println::println!(
                        "s3-touch: gt911 stopped answering, bus_low={}; starting it again",
                        read == TouchRead::BusLow,
                    );
                    self.restart();
                }
                result
            }
        }
    }

    async fn run_step(&mut self, step: TouchStep) -> TouchPollResult {
        match step {
            TouchStep::PowerOff => self.power_off(),
            TouchStep::PowerOn => self.lines.set_power(true),
            TouchStep::HoldReset { int_high } => {
                self.lines.set_reset(false);
                self.drive_int(int_high.into());
            }
            TouchStep::ReleaseReset => self.lines.set_reset(true),
            TouchStep::IntLow => self.drive_int(Level::Low),
            TouchStep::IntFloat => self.int.set_output_enable(false),
            TouchStep::Identify => {
                if let Some(first) = self.identify().await {
                    return first;
                }
            }
        }
        TouchPollResult::Unavailable
    }

    fn drive_int(&mut self, level: Level) {
        self.int.set_level(level);
        self.int.set_output_enable(true);
    }

    /// The rail goes first. A high reset line would feed the controller.
    fn power_off(&mut self) {
        self.lines.set_power(false);
        self.lines.set_reset(false);
        self.int.set_output_enable(false);
        #[cfg(feature = "bench-selftest")]
        note_address(0);
    }

    /// Looks for the controller at the address that the reset asked for and then
    /// at the other one. Returns the first poll result of one that it found.
    async fn identify(&mut self) -> Option<TouchPollResult> {
        let State::Starting(bring_up) = &mut self.state else {
            return None;
        };
        let int_high = bring_up.int_high();
        let asked = if int_high { ALT_ADDR } else { PRIMARY_ADDR };
        let other = if int_high { PRIMARY_ADDR } else { ALT_ADDR };
        // Nothing answers on a bus that idles low, and a try would block.
        let addrs = if pads::touch_bus_is_low() {
            &[][..]
        } else {
            &[asked, other][..]
        };
        for &addr in addrs {
            let mut chip = Gt911::with_addr(&mut self.i2c, addr, TouchTransform::STICKY_PANEL);
            let Ok(Ok(id)) = with_timeout(BUS_LIMIT, chip.read_identity()).await else {
                continue;
            };
            if !id.is_gt911() || !id.extent.is_plausible() {
                esp_println::println!("s3-touch: gt911 addr=0x{:02X} bad identity {:?}", addr, id);
                continue;
            }
            // The status can hold a frame from before the reset, which would read
            // as a finger.
            if let Ok(Ok(())) = with_timeout(BUS_LIMIT, chip.clear_status()).await {
                return Some(self.ready(addr, id, int_high));
            }
        }
        if bring_up.failed(now_ms()) {
            self.power_off();
            esp_println::println!(
                "s3-touch: no gt911 at 0x{:02X} or 0x{:02X} after {} resets; keys only, trying again in {} s",
                PRIMARY_ADDR,
                ALT_ADDR,
                RESETS_PER_ROUND,
                RETRY_AFTER_MS / 1000,
            );
        }
        None
    }

    fn ready(&mut self, addr: u8, id: Identity, reset_int_high: bool) -> TouchPollResult {
        // This comes before the prints, which can block.
        #[cfg(feature = "bench-selftest")]
        note_address(addr);
        esp_println::println!(
            "s3-touch: gt911 addr=0x{:02X} id={} fw=0x{:04X} extent={}x{} reset_int_high={} int_high={} t_ms={}",
            addr,
            id.product(),
            id.firmware,
            id.extent.x,
            id.extent.y,
            reset_int_high,
            self.int.is_high(),
            now_ms(),
        );
        if id.extent != TouchTransform::STICKY_EXTENT {
            esp_println::println!(
                "s3-touch: extent is not 480x800; scaling each axis, so taps can land in the wrong place"
            );
        }
        let (running, first) = RunningTouch::start(id.extent);
        self.state = State::Ready { addr, running };
        first
    }

    /// Logs what one poll found and what the shared recognizer made of it.
    pub fn log(
        &mut self,
        view: AppView,
        orientation: DisplayOrientation,
        result: TouchPollResult,
        outcome: &TouchPollOutcome,
    ) {
        self.log.note(view, orientation, result, outcome);
    }

    /// Starts the controller again, beginning with a cut of its rail.
    pub fn restart(&mut self) {
        #[cfg(feature = "bench-selftest")]
        note_address(0);
        self.state = State::Starting(TouchBringUp::restart(now_ms()));
    }
}

async fn read_report(i2c: &mut I2c<'static, Async>, addr: u8) -> TouchRead {
    if pads::touch_bus_is_low() {
        return TouchRead::BusLow;
    }
    let mut chip = Gt911::with_addr(i2c, addr, TouchTransform::STICKY_PANEL);
    match with_timeout(BUS_LIMIT, chip.poll()).await {
        Ok(Ok(Some(report))) => TouchRead::Report(report),
        Ok(Ok(None)) => TouchRead::NoReport,
        Ok(Err(_)) | Err(_) => TouchRead::Failed,
    }
}

fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

/// The address the controller answers at, or 0 while it is not running.
#[cfg(feature = "bench-selftest")]
static ADDRESS: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// The first answer of this boot and its address. A later restart does not clear it.
#[cfg(feature = "bench-selftest")]
static FIRST_ANSWER: Mutex<CriticalSectionRawMutex, Cell<Option<(Instant, u8)>>> =
    Mutex::new(Cell::new(None));

#[cfg(feature = "bench-selftest")]
fn note_address(addr: u8) {
    if addr != 0 {
        FIRST_ANSWER.lock(|first| {
            first.set(first.get().or_else(|| Some((Instant::now(), addr))));
        });
    }
    ADDRESS.store(addr, core::sync::atomic::Ordering::Release);
}

#[cfg(feature = "bench-selftest")]
pub fn address() -> u8 {
    ADDRESS.load(core::sync::atomic::Ordering::Acquire)
}

/// Waits for the first answer of this boot. Returns 0 if it had not come by
/// `deadline`, even if the deadline had passed before this call.
#[cfg(feature = "bench-selftest")]
pub async fn address_by(deadline: Instant) -> u8 {
    loop {
        // An answer that this look misses is later than `looked_at`.
        let looked_at = Instant::now();
        match FIRST_ANSWER.lock(Cell::get) {
            Some((at, addr)) if at <= deadline => return addr,
            Some(_) => return 0,
            None if looked_at >= deadline => return 0,
            None => embassy_time::Timer::after_millis(10).await,
        }
    }
}

/// The contact on the glass, for the line that its lift gets.
struct Contact {
    down_ms: u32,
    reports: u32,
    /// Whether the line about several contacts is out.
    several: bool,
}

/// Writes one line when a contact starts, one per gesture and one when the finger
/// lifts. A bench build for `touch-report` also writes every report.
///
/// The input task calls this after it has sent the action. A print blocks once the
/// UART's 128 byte buffer is full, so the lines of a lift have to stay short.
struct TouchLog {
    contact: Option<Contact>,
    #[cfg(feature = "bench-selftest")]
    counts: super::touch_bench::ReportCounts,
}

impl TouchLog {
    const fn new() -> Self {
        Self {
            contact: None,
            #[cfg(feature = "bench-selftest")]
            counts: super::touch_bench::ReportCounts::new(),
        }
    }

    fn note(
        &mut self,
        view: AppView,
        orientation: DisplayOrientation,
        result: TouchPollResult,
        outcome: &TouchPollOutcome,
    ) {
        #[cfg(feature = "bench-selftest")]
        self.counts.note(orientation, result, outcome);

        let sample = match result {
            TouchPollResult::Unavailable => return,
            TouchPollResult::NoReport => None,
            TouchPollResult::Sample(sample) => Some(sample),
            TouchPollResult::TransportError => {
                if self.contact.take().is_some() {
                    bench_log!("s3-touch: read failed, contact canceled");
                }
                return;
            }
        };
        if let Some((raw, count)) = sample.and_then(|s| Some((s.raw_point?, s.count))) {
            if self.contact.is_none() {
                let (panel, logical) = (panel_point(raw), map_touch_point(orientation, raw));
                bench_log!(
                    "s3-touch: down raw=({},{}) n={} panel=({},{}) logical=({},{}) orient={:?} view={:?}",
                    raw.x,
                    raw.y,
                    count,
                    panel.x,
                    panel.y,
                    logical.x,
                    logical.y,
                    orientation,
                    view,
                );
            }
            let contact = self.contact.get_or_insert(Contact {
                down_ms: now_ms(),
                reports: 0,
                several: false,
            });
            contact.reports += 1;
            if count > 1 && !contact.several {
                contact.several = true;
                bench_log!("s3-touch: several contacts, gesture dropped");
            }
        }
        if let Some(gesture) = outcome.gesture {
            log_gesture(gesture, outcome.action.map(|(action, _)| action));
        }
        if sample.is_some_and(|sample| sample.raw_point.is_none()) {
            if let Some(contact) = self.contact.take() {
                bench_log!(
                    "s3-touch: up held_ms={} reports={}",
                    now_ms().wrapping_sub(contact.down_ms),
                    contact.reports,
                );
            }
        }
    }
}

fn log_gesture(gesture: GestureEvent, action: Option<UiAction>) {
    let (start, end) = match gesture {
        GestureEvent::Tap { start, end, .. }
        | GestureEvent::Swipe { start, end, .. }
        | GestureEvent::EdgeSlideEnd { start, end, .. } => (start, end),
        GestureEvent::LongPress { start, current, .. } => (start, current),
        GestureEvent::Canceled { reason, .. } => {
            bench_log!("s3-touch: gesture=canceled reason={:?}", reason);
            return;
        }
        // The Sticky has no light, so no screen turns edge slides on.
        GestureEvent::EdgeSlideStart { .. } | GestureEvent::EdgeSlideUpdate { .. } => return,
    };
    bench_log!(
        "s3-touch: gesture={} logical=({},{})..({},{}) action={:?}",
        gesture_name(gesture),
        start.x,
        start.y,
        end.x,
        end.y,
        action,
    );
}

pub fn gesture_name(gesture: GestureEvent) -> &'static str {
    use app_core::touch::SwipeDirection::{Down, Left, Right, Up};
    match gesture {
        GestureEvent::Tap { .. } => "tap",
        GestureEvent::LongPress { .. } => "hold",
        GestureEvent::Swipe { direction, .. } => match direction {
            Left => "swipe-left",
            Right => "swipe-right",
            Up => "swipe-up",
            Down => "swipe-down",
        },
        GestureEvent::EdgeSlideEnd {
            reason: EdgeSlideEndReason::Canceled(_),
            ..
        }
        | GestureEvent::Canceled { .. } => "canceled",
        GestureEvent::EdgeSlideStart { .. }
        | GestureEvent::EdgeSlideUpdate { .. }
        | GestureEvent::EdgeSlideEnd { .. } => "edge-slide",
    }
}
