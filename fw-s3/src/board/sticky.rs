//! Seeed reTerminal Sticky (ESP32-S3) board identity, pin map, power latch and
//! rails, buttons, and the sensor bus. The panel and the card share SPI2 (see
//! [`media`]), and the touch controller has I2C0 to itself (see [`touch`]).

use app_core::{AppView, Button, DisplayOrientation, UiInputModel};
use display::epd::sticky::{StickyController, SPI_HZ};
use embassy_time::block_for;
use esp_hal::dma::aligned::InternalMemory;
use esp_hal::dma::{DmaDescriptor, DmaRxBuf, DmaTxBuf};
use esp_hal::gpio::{
    Event, Flex, Input, InputConfig, Level, Output, OutputConfig, Pin as _, Pull, WakeupConfig,
};
use esp_hal::i2c::master::{BusTimeout, Config as I2cConfig, I2c};
use esp_hal::peripherals::{
    Peripherals, DMA_CH0, FROM_CPU_INTR2, GPIO0, GPIO1, GPIO11, GPIO12, GPIO13, GPIO14, GPIO15,
    GPIO16, GPIO17, GPIO18, GPIO4, GPIO40, GPIO5, GPIO6, GPIO7, GPIO8, GPIO9, I2C1, LPWR, PSRAM,
    SHA, SPI2, TIMG0, TIMG1, WIFI,
};
use esp_hal::spi;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::{Duration, Instant, Rate};
use esp_hal::{Async, Blocking};
use fw_common::board::{
    BoardCapabilities, ConfirmPowerButton, ConfirmPowerEvent, DigitalButton, NoFrontlight,
    PhysicalPoll, QuarterDbm, TouchPollResult,
};
pub use fw_common::sticky_touch::map_touch_point;
use fw_common::TouchPollOutcome;
use hal_ext::bq27220::Bq27220;
use hal_ext::lsm6ds3;
use static_cell::{ConstStaticCell, StaticCell};
use storage::shared_spi::SlotWatch;

use super::clock::BoardClock;

#[cfg(feature = "bench-selftest")]
mod card_bench;
mod media;
mod pads;
mod panel;
#[cfg(feature = "bench-selftest")]
mod panel_bench;
mod panel_id;
#[cfg(feature = "bench-selftest")]
mod sleep_bench;
mod temperature;
mod touch;
#[cfg(feature = "bench-selftest")]
mod touch_bench;

/// OTA firmware identity (`esp_app_desc_t.project_name`, <= 32 bytes). One
/// identity covers both panel controllers.
pub const BOARD_IDENTITY: &str = proto::ota::IDENTITY_STICKY;

/// Short human-readable board token used in boot logs.
pub const BOARD_LOG_NAME: &str = "sticky";

/// SD root OTA trigger filename.
pub const OTA_TRIGGER_FILE: &str = "FWUPDSTK.BIN";

/// Size of an app slot in `partitions-sticky.csv`.
pub const OTA_SLOT_BYTES: u32 = 0x60_0000;

/// ESP-IDF image header `chip_id` expected for ESP32-S3 images.
pub const CHIP_ID: u16 = proto::ota::CHIP_ID_ESP32S3;

pub const CAPABILITIES: BoardCapabilities = BoardCapabilities::STICKY;
pub const INPUT_MODEL: UiInputModel = CAPABILITIES.input_model;
/// Count the refresh that ran, because a `FastClean` runs as a full one here.
pub const PLANNER_COUNTS_REFRESH_THAT_RAN: bool = true;
pub const HAS_FRONTLIGHT: bool = CAPABILITIES.has_frontlight;
pub const HAS_HOME_KEY: bool = CAPABILITIES.has_home_key;
/// `log_touch` writes each gesture with its action.
pub const LOGS_GESTURES: bool = true;
pub const WIFI_MAX_TX_POWER: Option<QuarterDbm> = CAPABILITIES.wifi_max_tx_power;

// The pin map is from `pin_config.h` in Seeed's OSHW-reTerminal-Sticky (MIT,
// 7b47ebec7148d90cd5e2374e9a30e41ecc1e879d).

// --- Power ---

/// The data and the clock of the flip-flop that keeps the board on once the key
/// is let go. See [`pads`] for the order they may change in.
const POWER_HOLD_PIN: u8 = 45;
const POWER_LOCK_PIN: u8 = 46;
/// BQ25616 charge enable, active low. GPIO39 is a JTAG pad with a pull-up at
/// reset, so charging stays off until this is driven.
const CHARGE_DISABLE_PIN: u8 = 39;
/// BQ25616 status, low while charging.
const CHARGE_STATE_PIN: u8 = 40;
/// High while USB or other external power is present.
const EXTERNAL_POWER_PIN: u8 = 9;

// --- Panel and microSD on SPI2 ---

const EPD_MOSI_PIN: u8 = 14;
const EPD_MISO_PIN: u8 = 12;
const EPD_SCLK_PIN: u8 = 13;
const EPD_CS_PIN: u8 = 15;
const EPD_DC_PIN: u8 = 16;
const EPD_RST_PIN: u8 = 17;
const EPD_BUSY_PIN: u8 = 18;
const EPD_POWER_PIN: u8 = 47;
const SD_CS_PIN: u8 = 8;
/// Low while a card is in the slot. The only pull-up is the chip's own, which
/// [`early_boot`] turns on.
const SD_DETECT_PIN: u8 = 11;
const SD_POWER_PIN: u8 = 10;
/// How long Seeed's firmware gives the panel and card rails to settle.
const RAIL_SETTLE: Duration = Duration::from_millis(100);

/// One card block, the largest read on this bus. The panel is only written to.
const SPI_RX_BYTES: usize = 512;
static DMA_RX_DESC: ConstStaticCell<InternalMemory<[DmaDescriptor; 1]>> =
    ConstStaticCell::new(InternalMemory::new([DmaDescriptor::EMPTY; 1]));
static DMA_RX_BUF: ConstStaticCell<InternalMemory<[u8; SPI_RX_BYTES]>> =
    ConstStaticCell::new(InternalMemory::new([0; SPI_RX_BYTES]));
static DMA_TX_DESC: ConstStaticCell<InternalMemory<[DmaDescriptor; 1]>> =
    ConstStaticCell::new(InternalMemory::new([DmaDescriptor::EMPTY; 1]));
/// Holds only what the DMA cannot read in place, which is data in flash. That is
/// the init tables, at most 8 bytes a command. Longer data from flash would go
/// out in pieces.
const SPI_TX_BYTES: usize = 64;
static DMA_TX_BUF: ConstStaticCell<InternalMemory<[u8; SPI_TX_BYTES]>> =
    ConstStaticCell::new(InternalMemory::new([0; SPI_TX_BYTES]));

/// The card session and the input task both read the slot's switch.
static CARD_DETECT: StaticCell<Input<'static>> = StaticCell::new();
/// What the input task has seen of the slot, for the card sessions.
static CARD_SLOT: SlotWatch = SlotWatch::new();

/// SPI2 at `hz`. The panel and the card use the same mode and differ in clock.
fn spi_config(hz: u32) -> SpiConfig {
    SpiConfig::default()
        .with_frequency(Rate::from_hz(hz))
        .with_mode(spi::Mode::_0)
}

// --- Sensor bus on I2C1 (BQ27220 gauge 0x55, PCF8563 clock 0x51, SHT40 0x44, LSM6DS3TR-C 0x6A) ---

/// GPIO0 is also the boot strap, which the USB bridge can pull low.
const I2C_SCL_PIN: u8 = 0;
const I2C_SDA_PIN: u8 = 1;
/// Interrupt line of the gauge and the motion sensor. A 10K resistor pulls it up to
/// a supply that stays on in sleep, so whatever holds it low costs 0.33 mA. Boot
/// logs its level, and nothing else reads it.
const SENSOR_INT_PIN: u8 = 7;

// --- Touch controller on I2C0 (GT911 0x5D or 0x14) ---

const TOUCH_SCL_PIN: u8 = 2;
/// GPIO3 is also a strap, which picks the source of the JTAG signals on a chip
/// whose fuses ask for that.
const TOUCH_SDA_PIN: u8 = 3;
const TOUCH_INT_PIN: u8 = 21;
const TOUCH_RST_PIN: u8 = 41;
const TOUCH_POWER_PIN: u8 = 42;

// --- Microphone and buzzer, both unused ---

const MIC_CLOCK_PIN: u8 = 19;
const MIC_DATA_PIN: u8 = 20;
const MIC_POWER_PIN: u8 = 38;
const BUZZER_PIN: u8 = 48;

// --- UART0, the console, through a CH343P USB bridge ---

const UART0_TX_PIN: u8 = 43;
const UART0_RX_PIN: u8 = 44;

// --- Active-low keys with 10K pull-ups on the board ---

const KEY_UP_PIN: u8 = 5;
/// Recovery chord with [`KEY_OK_PIN`].
const KEY_DOWN_PIN: u8 = 6;
/// Confirm on a click, Power on a hold. Also the deep-sleep wake key.
const KEY_OK_PIN: u8 = 4;

pub type BoardPanel = panel::StickyPanel;
pub type BoardFrontlight = NoFrontlight;
pub type BoardMedia = media::StickyMedia;
pub type BoardInput = InputHardware;
pub type BoardProbe = panel_id::PanelId;

pub struct EarlyPeripherals {
    pub timg0: TIMG0<'static>,
    pub sha: SHA<'static>,
    pub psram: PSRAM<'static>,
    pub timg1: TIMG1<'static>,
}

pub struct SystemPeripherals {
    pub from_cpu_intr2: FROM_CPU_INTR2<'static>,
    pub lpwr: LPWR<'static>,
    pub wifi: WIFI<'static>,
}

struct PanelPins {
    spi2: SPI2<'static>,
    dma: DMA_CH0<'static>,
    mosi: GPIO14<'static>,
    miso: GPIO12<'static>,
    sclk: GPIO13<'static>,
    cs: GPIO15<'static>,
    dc: GPIO16<'static>,
    rst: GPIO17<'static>,
    busy: GPIO18<'static>,
    card_select: GPIO8<'static>,
}

struct SensorPins {
    i2c1: I2C1<'static>,
    scl: GPIO0<'static>,
    sda: GPIO1<'static>,
    charge_state: GPIO40<'static>,
    external_power: GPIO9<'static>,
    int: GPIO7<'static>,
}

pub struct BoardBoot {
    rails_on: Instant,
    key_up: Input<'static>,
    key_down: Input<'static>,
    key_ok: Input<'static>,
    panel: Option<PanelPins>,
    sensors: SensorPins,
    touch: touch::TouchPins,
    card_detect: &'static Input<'static>,
    from_cpu_intr2: FROM_CPU_INTR2<'static>,
    lpwr: LPWR<'static>,
    wifi: WIFI<'static>,
}

/// Latches the power on and sets every rail before anything else runs.
pub fn early_boot(p: Peripherals) -> (BoardBoot, EarlyPeripherals) {
    let holds = pads::reconcile();
    let rails_on = Instant::now();
    holds.log();

    let pulled_up = |pin: esp_hal::gpio::AnyPin<'static>, number: u8| {
        assert_eq!(pin.number(), number);
        Input::new(pin, InputConfig::default().with_pull(Pull::Up))
    };
    let boot = BoardBoot {
        rails_on,
        key_up: pulled_up(GPIO5::degrade(p.GPIO5), KEY_UP_PIN),
        key_down: pulled_up(GPIO6::degrade(p.GPIO6), KEY_DOWN_PIN),
        key_ok: pulled_up(GPIO4::degrade(p.GPIO4), KEY_OK_PIN),
        panel: Some(PanelPins {
            spi2: p.SPI2,
            dma: p.DMA_CH0,
            mosi: p.GPIO14,
            miso: p.GPIO12,
            sclk: p.GPIO13,
            cs: p.GPIO15,
            dc: p.GPIO16,
            rst: p.GPIO17,
            busy: p.GPIO18,
            card_select: p.GPIO8,
        }),
        sensors: SensorPins {
            i2c1: p.I2C1,
            scl: p.GPIO0,
            sda: p.GPIO1,
            charge_state: p.GPIO40,
            external_power: p.GPIO9,
            int: p.GPIO7,
        },
        touch: touch::TouchPins {
            i2c0: p.I2C0,
            scl: p.GPIO2,
            sda: p.GPIO3,
            int: p.GPIO21,
            rst: p.GPIO41,
            power: p.GPIO42,
        },
        card_detect: CARD_DETECT.init(pulled_up(GPIO11::degrade(p.GPIO11), SD_DETECT_PIN)),
        from_cpu_intr2: p.FROM_CPU_INTR2,
        lpwr: p.LPWR,
        wifi: p.WIFI,
    };
    let early = EarlyPeripherals {
        timg0: p.TIMG0,
        sha: p.SHA,
        psram: p.PSRAM,
        timg1: p.TIMG1,
    };
    (boot, early)
}

/// After a power-on, hold every boot pad and reset, so the next boot has real
/// holds to lift. That boot is a software reset, so this happens once. It must
/// follow the slot being marked valid, or the bootloader rolls back.
#[cfg(feature = "bench-selftest")]
fn rehearse_inherited_holds() {
    use esp_hal::rtc_cntl::{reset_reason, SocResetReason};
    if reset_reason(esp_hal::system::Cpu::ProCpu) != Some(SocResetReason::ChipPowerOn) {
        return;
    }
    esp_println::println!("bench: sticky holds the boot pads and resets");
    pads::hold_all();
    // Let the UART send what it has.
    esp_hal::delay::Delay::new().delay_millis(20);
    esp_hal::system::software_reset();
}

impl BoardBoot {
    /// Checks the Down + OK recovery chord before anything that could hang.
    /// Up is not part of it, and GPIO0 cannot be, since it straps the boot.
    pub fn recovery_combo_confirmed(&mut self) -> bool {
        for _ in 0..5 {
            if !(self.key_down.is_low() && self.key_ok.is_low()) {
                return false;
            }
            block_for(embassy_time::Duration::from_millis(8));
        }
        true
    }

    /// Identifies the panel controller and gives it and the card SPI2. Neither
    /// is sent anything yet. The card already has power, and without it the card
    /// would clamp the lines.
    pub fn init_display_storage(&mut self) -> (BoardMedia, BoardProbe) {
        let mut pins = self.panel.take().expect("panel initialized once");
        assert_eq!(pins.mosi.number(), EPD_MOSI_PIN);
        assert_eq!(pins.miso.number(), EPD_MISO_PIN);
        assert_eq!(pins.sclk.number(), EPD_SCLK_PIN);
        assert_eq!(pins.cs.number(), EPD_CS_PIN);
        assert_eq!(pins.dc.number(), EPD_DC_PIN);
        assert_eq!(pins.rst.number(), EPD_RST_PIN);
        assert_eq!(pins.busy.number(), EPD_BUSY_PIN);

        while self.rails_on.elapsed() < RAIL_SETTLE {}
        let id = panel_id::read(panel_id::PanelLines {
            sclk: Flex::new(pins.sclk.reborrow()),
            sda: Flex::new(pins.mosi.reborrow()),
            cs: Flex::new(pins.cs.reborrow()),
            dc: Flex::new(pins.dc.reborrow()),
            rst: Flex::new(pins.rst.reborrow()),
            busy: Flex::new(pins.busy.reborrow()),
        });
        id.log();
        temperature::record_panel(id.temperature_c());

        let dma_rx = DmaRxBuf::new(
            DMA_RX_DESC.take().get_mut().unsize(),
            DMA_RX_BUF.take().get_mut().unsize(),
        )
        .expect("static DMA RX buffer is valid");
        let dma_tx = DmaTxBuf::new(
            DMA_TX_DESC.take().get_mut().unsize(),
            DMA_TX_BUF.take().get_mut().unsize(),
        )
        .expect("static DMA TX buffer is valid");
        let spi = Spi::new(pins.spi2, spi_config(SPI_HZ))
            .expect("SPI2 configuration is static and valid")
            .with_sck(pins.sclk)
            .with_mosi(pins.mosi)
            .with_miso(pins.miso)
            .with_dma(pins.dma)
            .with_buffers(dma_rx, dma_tx)
            .into_async();
        // An SSD2677 idles high.
        let busy_pull = match id.controller {
            Ok(StickyController::Ssd2677) => Pull::Up,
            Ok(StickyController::Ssd1677) | Err(_) => Pull::None,
        };
        let panel = panel::StickyPanel::new(
            spi,
            Output::new(pins.cs, Level::High, OutputConfig::default()),
            Output::new(pins.dc, Level::Low, OutputConfig::default()),
            Input::new(pins.busy, InputConfig::default().with_pull(busy_pull)),
            Output::new(pins.rst, Level::High, OutputConfig::default()),
            id.controller,
        );
        let card_select = pads::CardSelect::new(pins.card_select);
        (
            media::StickyMedia::new(panel, card_select, self.card_detect),
            id,
        )
    }

    pub fn init_frontlight(&mut self) -> BoardFrontlight {
        NoFrontlight
    }

    pub fn finish_input_and_system(self) -> (BoardInput, SystemPeripherals) {
        #[cfg(feature = "bench-selftest")]
        rehearse_inherited_holds();

        let pins = self.sensors;
        assert_eq!(pins.scl.number(), I2C_SCL_PIN);
        assert_eq!(pins.sda.number(), I2C_SDA_PIN);
        assert_eq!(pins.charge_state.number(), CHARGE_STATE_PIN);
        assert_eq!(pins.external_power.number(), EXTERNAL_POWER_PIN);
        assert_eq!(pins.int.number(), SENSOR_INT_PIN);
        let i2c = I2c::new(
            pins.i2c1,
            I2cConfig::default()
                .with_frequency(Rate::from_khz(400))
                .with_timeout(BusTimeout::BusCycles(2000)),
        )
        .expect("I2C1 configuration is static and valid")
        .with_scl(pins.scl)
        .with_sda(pins.sda);

        let pull_up = InputConfig::default().with_pull(Pull::Up);
        let input = InputHardware {
            i2c,
            sensor_int: Input::new(pins.int, InputConfig::default()),
            touch: touch::TouchHardware::new(self.touch),
            key_up: self.key_up,
            key_down: self.key_down,
            key_ok: self.key_ok,
            power: PowerPins {
                charge_state: Input::new(pins.charge_state, pull_up),
                external_power: Input::new(pins.external_power, InputConfig::default()),
                card_detect: self.card_detect,
            },
        };
        let system = SystemPeripherals {
            from_cpu_intr2: self.from_cpu_intr2,
            lpwr: self.lpwr,
            wifi: self.wifi,
        };
        (input, system)
    }
}

pub struct WakePins {
    ok: Input<'static>,
}

impl WakePins {
    pub fn power_is_pressed(&self) -> bool {
        self.ok.is_low()
    }
}

#[derive(Debug)]
pub struct SleepPrepareError;

/// Asks for a wake on the OK key, then cuts the rails and holds the pads. The
/// request is the only step that can fail and return, so it runs first, and a
/// refused sleep leaves every rail on. esp-hal arms the key itself inside
/// `sleep_deep`, after the rails are off. From there it sleeps or panics, and the
/// panic handler resets into [`pads::reconcile`], which turns the rails on again.
/// The display task has put the panel to sleep and is parked, and the input task has
/// paused touch, so both buses are idle.
pub fn prepare_deep_sleep(wake: &mut WakePins) -> Result<(), SleepPrepareError> {
    if let Err(err) = wake
        .ok
        .apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true))
    {
        esp_println::println!("s3-sleep: wakeup config err={:?}; aborting sleep", err);
        return Err(SleepPrepareError);
    }
    wake.ok.listen(Event::LowLevel);
    pads::hold_for_deep_sleep();
    Ok(())
}

struct PowerPins {
    charge_state: Input<'static>,
    external_power: Input<'static>,
    card_detect: &'static Input<'static>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PowerLevels {
    external_power: bool,
    charging: bool,
    card_present: bool,
}

impl PowerPins {
    fn sample(&self) -> PowerLevels {
        PowerLevels {
            external_power: self.external_power.is_high(),
            charging: self.charge_state.is_low(),
            card_present: self.card_detect.is_low(),
        }
    }
}

pub struct InputHardware {
    i2c: I2c<'static, Blocking>,
    sensor_int: Input<'static>,
    touch: touch::TouchHardware,
    key_up: Input<'static>,
    key_down: Input<'static>,
    key_ok: Input<'static>,
    power: PowerPins,
}

impl InputHardware {
    pub async fn init(
        self,
        on_initial_battery: impl FnOnce(u16, u8),
    ) -> (InputRuntime, Option<(u16, u8)>) {
        // Here rather than at boot, so the I2C1 interrupt binds on this task's
        // executor.
        let mut i2c = self.i2c.into_async();
        // This comes first, so an SSD2677 has it for its first refresh.
        let temperature = temperature::read_sht40(&mut i2c).await;
        esp_println::println!(
            "s3-temp: sht40 centi_c={:?} panel_c={:?}",
            temperature,
            temperature::panel_at_boot_c(),
        );
        let clock = BoardClock::init(&mut i2c).await;
        // Its supply stays on in deep sleep, and other firmware can have left it
        // running. Its interrupt pin rests low until this releases it.
        let int_was_high = self.sensor_int.is_high();
        let motion = lsm6ds3::power_down(&mut i2c, lsm6ds3::DEFAULT_ADDR).await;
        esp_println::println!(
            "s3-imu: lsm6ds3 was_running={:?} found={:x?} int_high={}->{}",
            motion.map(lsm6ds3::Found::was_running).ok(),
            motion,
            int_was_high,
            self.sensor_int.is_high(),
        );

        let gauge = Bq27220::new(&mut i2c).read().await;
        esp_println::println!("s3-gauge: bq27220 mv_soc={:?}", gauge);
        let initial_battery = gauge.ok();
        if let Some((mv, soc)) = initial_battery {
            on_initial_battery(mv, soc);
        }
        // Raw levels, so a key stuck low shows up in a log.
        esp_println::println!(
            "s3-input: keys high up={} down={} ok={}",
            self.key_up.is_high(),
            self.key_down.is_high(),
            self.key_ok.is_high(),
        );
        #[cfg(feature = "bench-selftest")]
        report_sensors(&mut i2c).await;

        #[cfg_attr(not(feature = "bench-selftest"), allow(unused_mut))]
        let mut touch = self.touch.into_touch();
        #[cfg(feature = "bench-selftest")]
        if touch_bench::selected() {
            let ok = touch_bench::cycle_rail(&mut touch, &mut i2c).await;
            fw_common::bench_selftest::note_touch_rail(ok);
        }

        let runtime = InputRuntime {
            i2c,
            touch,
            key_up: self.key_up,
            key_down: self.key_down,
            wake_pins: Some(WakePins { ok: self.key_ok }),
            up: DigitalButton::new(),
            down: DigitalButton::new(),
            ok: ConfirmPowerButton::new(),
            power: self.power,
            last_power: None,
            gauge_ticks: 0,
            temperature_ticks: 0,
            clock,
        };
        (runtime, initial_battery)
    }
}

/// The parts of the sensor bus an ordinary boot does not show.
#[cfg(feature = "bench-selftest")]
async fn report_sensors(i2c: &mut I2c<'static, Async>) {
    use hal_ext::bm8563::{Bm8563, DEFAULT_ADDR};
    {
        let mut gauge = Bq27220::new(&mut *i2c);
        esp_println::println!(
            "bench: sticky gauge current_ma={:?} counters={:?}",
            gauge.average_current_ma().await,
            gauge.charge_counters().await,
        );
    }
    // Write back the time just read, and read it again two seconds later. A
    // clock that has lost its time is left for the reader to set.
    let mut rtc = Bm8563::with_addr(i2c, DEFAULT_ADDR);
    let before = rtc.read_time().await;
    let written = match &before {
        Ok(Some(time)) => Some(rtc.write_time(time).await),
        _ => None,
    };
    embassy_time::Timer::after_secs(2).await;
    let after = rtc.read_time().await;
    esp_println::println!(
        "bench: sticky clock before={:?} written={:?} after_2s={:?}",
        before,
        written,
        after,
    );
}

pub struct InputRuntime {
    i2c: I2c<'static, Async>,
    touch: touch::Touch,
    key_up: Input<'static>,
    key_down: Input<'static>,
    wake_pins: Option<WakePins>,
    up: DigitalButton,
    down: DigitalButton,
    ok: ConfirmPowerButton,
    power: PowerPins,
    last_power: Option<PowerLevels>,
    gauge_ticks: u16,
    temperature_ticks: u16,
    clock: BoardClock,
}

impl InputRuntime {
    const GAUGE_POLL_TICKS: u16 = 200;
    /// About a minute.
    const TEMPERATURE_POLL_TICKS: u16 = 4_000;

    pub fn has_wake_pins(&self) -> bool {
        self.wake_pins.is_some()
    }

    pub fn take_wake_pins(&mut self) -> WakePins {
        self.wake_pins.take().expect("wake pins owned")
    }

    pub fn return_wake_pins(&mut self, pins: WakePins) {
        self.wake_pins = Some(pins);
        // The press that asked for sleep may still be down.
        self.ok = ConfirmPowerButton::new();
        self.touch.resume();
    }

    pub fn poll_buttons(&mut self) -> PhysicalPoll {
        let ok = self
            .wake_pins
            .as_ref()
            .and_then(|pins| self.ok.poll(pins.power_is_pressed()));
        let mut poll = PhysicalPoll::new(ok == Some(ConfirmPowerEvent::Power));
        if ok == Some(ConfirmPowerEvent::Confirm) {
            poll.push_button(Button::Confirm);
        }
        if self.up.poll(self.key_up.is_low()) {
            poll.push_button(Button::PagePrevious);
        }
        if self.down.poll(self.key_down.is_low()) {
            poll.push_button(Button::PageNext);
        }
        poll
    }

    pub fn any_nav_raw_pressed(&self) -> bool {
        app_core::sleep_fence_page_pressed(self.key_up.is_low(), self.key_down.is_low())
    }

    pub async fn poll_touch(&mut self) -> TouchPollResult {
        self.touch.poll().await
    }

    /// Leaves the touch bus alone from here on, since the rail is about to go.
    /// [`Self::return_wake_pins`] undoes this when the sleep is canceled.
    pub fn pause_touch(&mut self) {
        self.touch.pause();
    }

    pub fn log_touch(
        &mut self,
        view: AppView,
        orientation: DisplayOrientation,
        result: TouchPollResult,
        outcome: &TouchPollOutcome,
    ) {
        self.touch.log(view, orientation, result, outcome);
    }

    pub async fn poll_clock(&mut self) {
        self.clock.poll(&mut self.i2c).await;
    }

    pub async fn finish_clock_write(&mut self) {
        self.clock.finish_write(&mut self.i2c).await;
    }

    pub async fn poll_telemetry(&mut self, last_battery: Option<(u16, u8)>) -> Option<(u16, u8)> {
        let levels = self.power.sample();
        CARD_SLOT.note(levels.card_present);
        if self.last_power != Some(levels) {
            self.last_power = Some(levels);
            esp_println::println!(
                "s3-power: external_power={} charging={} card_present={}",
                levels.external_power,
                levels.charging,
                levels.card_present,
            );
        }

        self.temperature_ticks += 1;
        if self.temperature_ticks >= Self::TEMPERATURE_POLL_TICKS {
            self.temperature_ticks = 0;
            let had_reading = temperature::sht40_centi_c().is_some();
            let reading = temperature::read_sht40(&mut self.i2c).await;
            if reading.is_ok() != had_reading {
                esp_println::println!("s3-temp: sht40 centi_c={:?}", reading);
            }
        }

        self.gauge_ticks += 1;
        if self.gauge_ticks < Self::GAUGE_POLL_TICKS {
            return None;
        }
        self.gauge_ticks = 0;
        let (mv, soc) = Bq27220::new(&mut self.i2c).read().await.ok()?;
        last_battery
            .is_none_or(|(_, last_soc)| last_soc.abs_diff(soc) >= 2)
            .then_some((mv, soc))
    }
}

const _: () = assert!(BOARD_IDENTITY.len() <= 32);

/// One byte the host sent to the UART0 console, for the bench's `remote`
/// scenario. The boot ROM left the receiver running on its pad, and esp-println
/// logs through the ROM, so no driver owns UART0. The 128 byte FIFO holds two
/// commands, and the host sends one and waits.
#[cfg(feature = "bench-selftest")]
pub fn console_rx_byte() -> Option<u8> {
    let regs = esp_hal::peripherals::UART0::regs();
    (regs.status().read().rxfifo_cnt().bits() > 0)
        .then(|| regs.fifo().read().rxfifo_rd_byte().bits())
}
