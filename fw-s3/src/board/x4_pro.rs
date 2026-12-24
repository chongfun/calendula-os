//! Xteink X4 Pro (ESP32-S3) board identity, pin map, frontlight curve,
//! peripheral bring-up, media/input seams, and deep-sleep pad hold contract.

use app_core::buttons::PowerEdge;
use app_core::touch::TouchPoint;
use app_core::{Button, DisplayCommand, DisplayOrientation, UiInputModel};
use display::epd::probe::X4ControllerVariant;
use display::epd::{ssd1677, uc8179, uc8279_x4, RefreshMode};
use display::fb::Framebuffer;
use embassy_time::{block_for, Delay, Duration, Instant, Timer};
use esp_hal::dma::{aligned::InternalMemory, DmaDescriptor, DmaRxBuf, DmaTxBuf};
use esp_hal::gpio::{
    Event, Flex, Input, InputConfig, Level, Output, OutputConfig, Pin as _, Pull, WakeupConfig,
};
use esp_hal::i2c::master::{BusTimeout, Config as I2cConfig, I2c};
use esp_hal::peripherals::{
    Peripherals, DMA_CH0, FROM_CPU_INTR2, GPIO0, GPIO10, GPIO21, GPIO38, GPIO39, GPIO4, GPIO8,
    GPIO9, I2C0, LEDC, LPWR, PSRAM, SDHOST, SHA, SPI2, TIMG0, TIMG1, WIFI,
};
use esp_hal::sdmmc::{Config as SdConfig, SdHostController, SlotConfig};
use esp_hal::spi::{
    self,
    master::{Config as SpiConfig, Spi},
};
use esp_hal::time::Rate;
use esp_hal::{Async, Blocking};
use fw_common::board::{
    BoardCapabilities, DigitalButton, PhysicalPoll, TouchPollResult, TouchSample,
};
use fw_common::pad::{HoldCapability, PadHoldSpec, PadLevel, Polarity, ReconciledOutput};
use hal_ext::bm8563::{Bm8563, RtcDateTime};
use hal_ext::cw2017::{Cw2017, X4_PRO_BATINFO};
use hal_ext::gt911::{self, Gt911, TouchTransform};
use static_cell::{ConstStaticCell, StaticCell};
use storage::card::{CountingDevice, NoProgress, Root, SessionError, SessionProgress};

use crate::display_flush::{self, Epd, PanelError};
use crate::epd_probe::{self, ProbeDiag};
use crate::frontlight::Frontlight;
use crate::sdmmc::{SdmmcBus, SdmmcCard};

/// X4 Pro OTA firmware identity (`esp_app_desc_t.project_name`, <= 32 bytes).
pub const BOARD_IDENTITY: &str = proto::ota::IDENTITY_X4_PRO;

/// Short human-readable board token used in boot logs.
pub const BOARD_LOG_NAME: &str = "x4-pro";

/// SD root OTA trigger filename for X4 Pro.
pub const OTA_TRIGGER_FILE: &str = "FWUPDX4P.BIN";

/// ESP-IDF image header `chip_id` expected for ESP32-S3 images.
pub const CHIP_ID: u16 = proto::ota::CHIP_ID_ESP32S3;

/// Static capability profile for the X4 Pro.
pub const CAPABILITIES: BoardCapabilities = BoardCapabilities {
    has_frontlight: true,
    has_home_key: true,
    input_model: UiInputModel::TouchFirst,
    wifi_max_tx_power_qdbm: None,
};

/// Interaction model for X4 Pro (`TouchFirst`).
pub const INPUT_MODEL: UiInputModel = CAPABILITIES.input_model;

/// Whether X4 Pro provides a controllable frontlight.
pub const HAS_FRONTLIGHT: bool = CAPABILITIES.has_frontlight;

/// Whether X4 Pro has a capacitive Home key.
pub const HAS_HOME_KEY: bool = CAPABILITIES.has_home_key;

/// Optional Wi-Fi max TX power cap (`None` = radio default).
#[allow(dead_code)]
pub const WIFI_MAX_TX_POWER_QDBM: Option<i8> = CAPABILITIES.wifi_max_tx_power_qdbm;

// --- Power & rail enables ---

/// Active-high peripheral rail enable asserted at early boot before probing or
/// initializing panel, touch, or SD peripherals.
const PERIPHERAL_ENABLE_PIN: u8 = 1;

// --- EPD SPI bus (800x480 panel: SSD1677 / UC8179 / UC8279) ---

const EPD_SCLK_PIN: u8 = 12;
const EPD_MOSI_PIN: u8 = 11;
const EPD_CS_PIN: u8 = 13;
const EPD_DC_PIN: u8 = 18;
const EPD_RST_PIN: u8 = 14;
const EPD_BUSY_PIN: u8 = 6;

// --- SDMMC 1-bit slot ---

const SDMMC_CLK_PIN: u8 = 41;
const SDMMC_CMD_PIN: u8 = 42;
const SDMMC_D0_PIN: u8 = 40;
/// Active-low SD card power enable. Driven high (off) in deep sleep.
const SDMMC_POWER_PIN: u8 = 5;

// --- Shared I2C bus (BM8563 RTC 0x51, CW2017 gauge 0x63, GT911 touch 0x5D) ---

const I2C_SDA_PIN: u8 = 39;
const I2C_SCL_PIN: u8 = 38;
const RTC_I2C_ADDR: u8 = hal_ext::bm8563::DEFAULT_ADDR;
const GAUGE_I2C_ADDR: u8 = hal_ext::cw2017::DEFAULT_ADDR;
const TOUCH_I2C_ADDR: u8 = hal_ext::gt911::PRIMARY_ADDR;
const TOUCH_INT_PIN: u8 = 10;
const TOUCH_RST_PIN: u8 = 4;
/// Active-low GT911 touch power enable. Driven high (off) in deep sleep.
const TOUCH_POWER_PIN: u8 = 2;

// --- Digital active-low buttons & charger status ---

/// Left button (`Button::PagePrevious`, active-low). GPIO0 is an ESP32-S3 boot
/// strap pin and must never be used as a boot recovery chord.
const BTN_LEFT_PIN: u8 = 0;
/// Right button (`Button::PageNext`, active-low). Recovery chord with Power.
const BTN_RIGHT_PIN: u8 = 7;
/// Power button (`Button::Power`, active-low). RTC deep-sleep wake source
/// and recovery chord with Right. GPIO3 is an ESP32-S3 JTAG strap rather than
/// a flash/download boot-mode strap like GPIO0.
const BTN_POWER_PIN: u8 = 3;
/// Battery charger status input.
const CHARGER_STAT_PIN: u8 = 21;

// --- Dual cool/warm frontlight (active-high 10 kHz 10-bit LEDC PWM) ---

const FRONTLIGHT_COOL_PIN: u8 = 8;
const FRONTLIGHT_WARM_PIN: u8 = 9;
const PWM_FREQ_HZ: u32 = 10_000;
const PWM_MAX_DUTY: u16 = 1023;

/// Perception-weighted percent-to-duty curve (gamma 1.6554), ported from
/// FreeInk SDK `FrontlightManager.cpp`: `round(65535 * (pct/100)^1.6554)`.
/// On a 10-bit range (`0..=1023`), 1% maps to 1 LSB and every 1% step is distinct.
const GAMMA_TABLE: [u16; 101] = [
    0, 32, 101, 197, 318, 460, 622, 803, 1001, 1217, 1449, 1697, 1960, 2237, 2529, 2835, 3155,
    3488, 3834, 4193, 4565, 4949, 5345, 5753, 6173, 6604, 7047, 7502, 7967, 8444, 8931, 9429, 9938,
    10457, 10987, 11527, 12077, 12638, 13208, 13789, 14379, 14979, 15588, 16208, 16836, 17474,
    18122, 18779, 19445, 20120, 20804, 21497, 22200, 22911, 23631, 24360, 25097, 25843, 26598,
    27362, 28134, 28914, 29703, 30500, 31306, 32120, 32942, 33772, 34611, 35457, 36312, 37175,
    38045, 38924, 39811, 40705, 41608, 42518, 43436, 44361, 45295, 46236, 47185, 48141, 49105,
    50076, 51055, 52042, 53036, 54037, 55046, 56062, 57086, 58117, 59155, 60200, 61253, 62313,
    63380, 64454, 65535,
];

/// Converts brightness (`0..=100`%) and warmth (`0..=100`%) into 10-bit
/// `(cool_duty, warm_duty)` pairs in `0..=PWM_MAX_DUTY`, converting total
/// brightness to PWM resolution before splitting warm/cool channels so low
/// brightness levels preserve at least 1 LSB total duty.
const fn frontlight_duties(brightness_pct: u8, warmth_pct: u8) -> (u16, u16) {
    if brightness_pct == 0 {
        return (0, 0);
    }
    let brightness = if brightness_pct > 100 {
        100
    } else {
        brightness_pct
    } as usize;
    let warmth = if warmth_pct > 100 { 100 } else { warmth_pct } as u32;

    let full = PWM_MAX_DUTY as u32;
    let scaled = (full * GAMMA_TABLE[brightness] as u32 + 32_767) / 65_535;
    let total_duty = if scaled == 0 { 1 } else { scaled };
    let warm_duty = (total_duty * warmth + 50) / 100;
    let cool_duty = total_duty - warm_duty;
    (cool_duty as u16, warm_duty as u16)
}

/// Deep-sleep pad hold contract for X4 Pro rails and EPD `/RST`.
///
/// The panel supply stays powered across deep sleep, so `EPD_RST_PIN` (`14`)
/// must stay HIGH to keep the controller in deep sleep; the active-low
/// `SDMMC_POWER_PIN` (`5`) and `TOUCH_POWER_PIN` (`2`) must stay HIGH so both
/// switchable rails stay powered off across deep sleep.
#[allow(dead_code)]
pub const SLEEP_PAD_SPECS: [PadHoldSpec; 3] = [
    PadHoldSpec::epd_reset(EPD_RST_PIN, false, HoldCapability::RetainedInDeepSleep),
    PadHoldSpec::rail_enable(
        SDMMC_POWER_PIN,
        Polarity::ActiveLow,
        HoldCapability::RetainedInDeepSleep,
    ),
    PadHoldSpec::rail_enable(
        TOUCH_POWER_PIN,
        Polarity::ActiveLow,
        HoldCapability::RetainedInDeepSleep,
    ),
];

/// Releases inherited deep-sleep pad holds once GPIO output drivers are active
/// at safe idle levels.
///
/// Clears RTC pad holds on X4 Pro board/rail pads while leaving native USB
/// Serial/JTAG pads (`GPIO19`/`GPIO20`, `pad19`/`pad20`) untouched and never
/// disabling USB pads.
#[allow(unsafe_code)]
pub fn release_deep_sleep_pad_holds() {
    let rtc_cntl = esp_hal::peripherals::LPWR::regs();
    rtc_cntl.dig_iso().modify(|_, w| {
        w.dg_pad_force_unhold()
            .set_bit()
            .dg_pad_autohold_en()
            .clear_bit()
    });
    // Release holds on X4 Pro RTC GPIOs (0..=14, 18, 21) while explicitly
    // leaving native USB D-/D+ (pad19 / pad20) undisturbed.
    rtc_cntl.pad_hold().modify(|_, w| {
        w.touch_pad0().clear_bit();
        w.touch_pad1().clear_bit();
        w.touch_pad2().clear_bit();
        w.touch_pad3().clear_bit();
        w.touch_pad4().clear_bit();
        w.touch_pad5().clear_bit();
        w.touch_pad6().clear_bit();
        w.touch_pad7().clear_bit();
        w.touch_pad8().clear_bit();
        w.touch_pad9().clear_bit();
        w.touch_pad10().clear_bit();
        w.touch_pad11().clear_bit();
        w.touch_pad12().clear_bit();
        w.touch_pad13().clear_bit();
        w.touch_pad14().clear_bit();
        w.pdac2().clear_bit();
        w.pad21().clear_bit()
    });
    // SAFETY: Clearing digital pad holds releases sleep-retained latches on
    // GPIO22..=48 once active drivers are configured; USB D-/D+ (GPIO19/20)
    // live in `pad_hold` and are not touched here.
    rtc_cntl
        .dig_pad_hold()
        .write(|w| unsafe { w.dig_pad_hold().bits(0) });
}

static SDHOST_CTRL: StaticCell<SdHostController<'static>> = StaticCell::new();
static DMA_RX_DESC: ConstStaticCell<InternalMemory<[DmaDescriptor; 1]>> =
    ConstStaticCell::new(InternalMemory::new([DmaDescriptor::EMPTY; 1]));
static DMA_RX_BUF: ConstStaticCell<InternalMemory<[u8; 4]>> =
    ConstStaticCell::new(InternalMemory::new([0u8; 4]));
static DMA_TX_DESC: ConstStaticCell<InternalMemory<[DmaDescriptor; 1]>> =
    ConstStaticCell::new(InternalMemory::new([DmaDescriptor::EMPTY; 1]));
static DMA_TX_BUF: ConstStaticCell<InternalMemory<[u8; 4092]>> =
    ConstStaticCell::new(InternalMemory::new([0u8; 4092]));

pub type BoardPanel = Epd;
pub type BoardFrontlight = Frontlight;
pub type BoardMedia = X4ProMedia;
pub type BoardInput = InputHardware;

storage::impl_transport_card!(pub X4ProCard, SdmmcBus, SdmmcCard);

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

struct DisplayStoragePeripherals {
    epd_sclk: esp_hal::peripherals::GPIO12<'static>,
    epd_mosi: esp_hal::peripherals::GPIO11<'static>,
    epd_cs: esp_hal::peripherals::GPIO13<'static>,
    epd_dc: esp_hal::peripherals::GPIO18<'static>,
    epd_rst: esp_hal::peripherals::GPIO14<'static>,
    epd_busy: esp_hal::peripherals::GPIO6<'static>,
    spi2: SPI2<'static>,
    dma_ch0: DMA_CH0<'static>,
    sdmmc_clk: esp_hal::peripherals::GPIO41<'static>,
    sdmmc_cmd: esp_hal::peripherals::GPIO42<'static>,
    sdmmc_d0: esp_hal::peripherals::GPIO40<'static>,
    sdhost: SDHOST<'static>,
    sdmmc_power: Output<'static>,
}

struct FrontlightPeripherals {
    ledc: LEDC<'static>,
    cool: GPIO8<'static>,
    warm: GPIO9<'static>,
}

pub struct BoardBoot {
    peripheral_enable: Output<'static>,
    touch_power: Output<'static>,
    btn_right_pin: Option<esp_hal::peripherals::GPIO7<'static>>,
    btn_power_pin: Option<esp_hal::peripherals::GPIO3<'static>>,
    btn_right: Option<Input<'static>>,
    btn_power: Option<Input<'static>>,
    display_storage: Option<DisplayStoragePeripherals>,
    frontlight: Option<FrontlightPeripherals>,
    i2c_sda: GPIO39<'static>,
    i2c_scl: GPIO38<'static>,
    i2c0: I2C0<'static>,
    touch_int: GPIO10<'static>,
    touch_rst: GPIO4<'static>,
    btn_left: GPIO0<'static>,
    charger_stat: GPIO21<'static>,
    from_cpu_intr2: FROM_CPU_INTR2<'static>,
    lpwr: LPWR<'static>,
    wifi: WIFI<'static>,
}

/// Configures early power rails before any recovery chord, panel probe, or
/// peripheral setup runs.
pub fn early_boot(p: Peripherals) -> (BoardBoot, EarlyPeripherals) {
    assert_eq!(p.GPIO1.number(), PERIPHERAL_ENABLE_PIN);
    let peripheral_enable = Output::new(p.GPIO1, Level::High, OutputConfig::default());

    assert_eq!(p.GPIO5.number(), SDMMC_POWER_PIN);
    let sdmmc_power = Output::new(p.GPIO5, Level::High, OutputConfig::default());
    assert_eq!(p.GPIO2.number(), TOUCH_POWER_PIN);
    let touch_power = Output::new(p.GPIO2, Level::Low, OutputConfig::default());

    let boot = BoardBoot {
        peripheral_enable,
        touch_power,
        btn_right_pin: Some(p.GPIO7),
        btn_power_pin: Some(p.GPIO3),
        btn_right: None,
        btn_power: None,
        display_storage: Some(DisplayStoragePeripherals {
            epd_sclk: p.GPIO12,
            epd_mosi: p.GPIO11,
            epd_cs: p.GPIO13,
            epd_dc: p.GPIO18,
            epd_rst: p.GPIO14,
            epd_busy: p.GPIO6,
            spi2: p.SPI2,
            dma_ch0: p.DMA_CH0,
            sdmmc_clk: p.GPIO41,
            sdmmc_cmd: p.GPIO42,
            sdmmc_d0: p.GPIO40,
            sdhost: p.SDHOST,
            sdmmc_power,
        }),
        frontlight: Some(FrontlightPeripherals {
            ledc: p.LEDC,
            cool: p.GPIO8,
            warm: p.GPIO9,
        }),
        i2c_sda: p.GPIO39,
        i2c_scl: p.GPIO38,
        i2c0: p.I2C0,
        touch_int: p.GPIO10,
        touch_rst: p.GPIO4,
        btn_left: p.GPIO0,
        charger_stat: p.GPIO21,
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

impl BoardBoot {
    /// Checks the Right + Power OTA recovery chord before initializing panel,
    /// frontlight, or SD peripherals.
    pub fn recovery_combo_confirmed(&mut self) -> bool {
        let right_pin = self
            .btn_right_pin
            .take()
            .expect("recovery chord checked before input finish");
        let power_pin = self
            .btn_power_pin
            .take()
            .expect("recovery chord checked before input finish");
        assert_eq!(right_pin.number(), BTN_RIGHT_PIN);
        assert_eq!(power_pin.number(), BTN_POWER_PIN);
        let btn_right = Input::new(right_pin, InputConfig::default().with_pull(Pull::Up));
        let btn_power = Input::new(power_pin, InputConfig::default().with_pull(Pull::Up));
        let mut confirmed = true;
        for _ in 0..5 {
            if !(btn_right.is_low() && btn_power.is_low()) {
                confirmed = false;
                break;
            }
            block_for(Duration::from_millis(8));
        }
        self.btn_right = Some(btn_right);
        self.btn_power = Some(btn_power);
        confirmed
    }

    pub fn init_display_storage(&mut self) -> (BoardMedia, ProbeDiag) {
        let mut ds = self
            .display_storage
            .take()
            .expect("display/storage initialized once");
        assert_eq!(ds.epd_sclk.number(), EPD_SCLK_PIN);
        assert_eq!(ds.epd_mosi.number(), EPD_MOSI_PIN);
        assert_eq!(ds.epd_cs.number(), EPD_CS_PIN);
        assert_eq!(ds.epd_dc.number(), EPD_DC_PIN);
        assert_eq!(ds.epd_rst.number(), EPD_RST_PIN);
        assert_eq!(ds.epd_busy.number(), EPD_BUSY_PIN);

        let mut rst = Flex::new(ds.epd_rst.reborrow());
        rst.apply_output_config(&OutputConfig::default());
        rst.set_high();
        rst.set_output_enable(true);
        let diag = epd_probe::probe(epd_probe::ProbePins {
            sclk: Flex::new(ds.epd_sclk.reborrow()),
            sda: Flex::new(ds.epd_mosi.reborrow()),
            cs: Flex::new(ds.epd_cs.reborrow()),
            dc: Flex::new(ds.epd_dc.reborrow()),
            rst: ReconciledOutput::with_idle(rst, PadLevel::High, release_deep_sleep_pad_holds),
        });
        esp_println::println!(
            "s3-boot: epd_probe verdict={} variant={} driver={} lut_ver={:02X}",
            diag.verdict.as_str(),
            diag.variant.as_str(),
            crate::probe_report::active_driver_token(diag.variant),
            diag.lut_ver(),
        );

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
        let (spi_hz, busy_cfg) = match diag.variant {
            X4ControllerVariant::Ssd1677 => (ssd1677::SPI_HZ, InputConfig::default()),
            X4ControllerVariant::Uc8279X4 => (
                uc8279_x4::SPI_HZ,
                InputConfig::default().with_pull(Pull::Up),
            ),
            X4ControllerVariant::Uc8179 => {
                (uc8179::SPI_HZ, InputConfig::default().with_pull(Pull::Up))
            }
        };
        let epd_spi = Spi::new(
            ds.spi2,
            SpiConfig::default()
                .with_frequency(Rate::from_hz(spi_hz))
                .with_mode(spi::Mode::_0),
        )
        .expect("SPI2 configuration is static and valid")
        .with_sck(ds.epd_sclk)
        .with_mosi(ds.epd_mosi)
        .with_dma(ds.dma_ch0)
        .with_buffers(dma_rx, dma_tx)
        .into_async();
        let epd = Epd::new(
            epd_spi,
            Output::new(ds.epd_cs, Level::High, OutputConfig::default()),
            Output::new(ds.epd_dc, Level::Low, OutputConfig::default()),
            Input::new(ds.epd_busy, busy_cfg),
            Output::new(ds.epd_rst, Level::High, OutputConfig::default()),
            diag.variant,
        );

        assert_eq!(ds.sdmmc_clk.number(), SDMMC_CLK_PIN);
        assert_eq!(ds.sdmmc_cmd.number(), SDMMC_CMD_PIN);
        assert_eq!(ds.sdmmc_d0.number(), SDMMC_D0_PIN);
        let sdhost = SDHOST_CTRL.init(
            SdHostController::new(ds.sdhost, SdConfig::default())
                .expect("SDHOST init config is valid"),
        );
        let sd_slot = sdhost
            .slot::<0>(SlotConfig::default())
            .expect("SDHOST slot 0 is free")
            .with_clk(ds.sdmmc_clk)
            .with_cmd(ds.sdmmc_cmd)
            .with_data0(ds.sdmmc_d0);
        let sd = SdmmcBus::new(sd_slot, ds.sdmmc_power);

        (X4ProMedia { epd, sd }, diag)
    }

    pub fn init_frontlight(&mut self) -> BoardFrontlight {
        let fl = self.frontlight.take().expect("frontlight initialized once");
        assert_eq!(fl.cool.number(), FRONTLIGHT_COOL_PIN);
        assert_eq!(fl.warm.number(), FRONTLIGHT_WARM_PIN);
        Frontlight::init(
            fl.ledc,
            fl.cool,
            fl.warm,
            PWM_FREQ_HZ,
            FRONTLIGHT_COOL_PIN,
            FRONTLIGHT_WARM_PIN,
            frontlight_duties,
        )
    }

    pub fn finish_input_and_system(mut self) -> (BoardInput, SystemPeripherals) {
        let _keep_peripheral_enable = self.peripheral_enable;

        let btn_right = self.btn_right.take().unwrap_or_else(|| {
            let pin = self.btn_right_pin.take().expect("btn_right pin available");
            assert_eq!(pin.number(), BTN_RIGHT_PIN);
            Input::new(pin, InputConfig::default().with_pull(Pull::Up))
        });
        let btn_power = self.btn_power.take().unwrap_or_else(|| {
            let pin = self.btn_power_pin.take().expect("btn_power pin available");
            assert_eq!(pin.number(), BTN_POWER_PIN);
            Input::new(pin, InputConfig::default().with_pull(Pull::Up))
        });

        assert_eq!(self.i2c_sda.number(), I2C_SDA_PIN);
        assert_eq!(self.i2c_scl.number(), I2C_SCL_PIN);
        assert_eq!(self.touch_int.number(), TOUCH_INT_PIN);
        assert_eq!(self.touch_rst.number(), TOUCH_RST_PIN);
        assert_eq!(self.btn_left.number(), BTN_LEFT_PIN);
        assert_eq!(self.charger_stat.number(), CHARGER_STAT_PIN);

        let btn_left = Input::new(self.btn_left, InputConfig::default().with_pull(Pull::Up));
        let i2c = I2c::new(
            self.i2c0,
            I2cConfig::default()
                .with_frequency(Rate::from_khz(400))
                .with_timeout(BusTimeout::BusCycles(2000)),
        )
        .expect("I2C0 configuration is static and valid")
        .with_sda(self.i2c_sda)
        .with_scl(self.i2c_scl);

        let input_hw = InputHardware {
            i2c,
            touch_power: self.touch_power,
            touch_rst: Output::new(self.touch_rst, Level::High, OutputConfig::default()),
            touch_int: Flex::new(self.touch_int),
            btn_left,
            btn_right,
            btn_power,
            charger_stat: Input::new(
                self.charger_stat,
                InputConfig::default().with_pull(Pull::Up),
            ),
        };
        let sys = SystemPeripherals {
            from_cpu_intr2: self.from_cpu_intr2,
            lpwr: self.lpwr,
            wifi: self.wifi,
        };
        (input_hw, sys)
    }
}

pub struct X4ProRescanProgress<'a> {
    epd: &'a mut Epd,
    painter: &'a mut dyn crate::sd_session::DisplayPainter<BoardPanel>,
}

impl SessionProgress<SdmmcBus> for X4ProRescanProgress<'_> {
    fn now_ms(&mut self) -> u64 {
        Instant::now().as_millis()
    }

    fn report(&mut self, _device: &mut SdmmcCard<'_>, percent: u8) {
        self.painter.paint(self.epd, percent);
    }
}

/// Owned display + storage media pair for X4 Pro.
pub struct X4ProMedia {
    epd: Epd,
    sd: SdmmcBus,
}

impl X4ProMedia {
    pub fn panel_mut(&mut self) -> &mut BoardPanel {
        &mut self.epd
    }

    pub fn can_show_gray(&self) -> bool {
        self.epd.can_show_gray()
    }

    pub async fn init_panel(&mut self) -> Result<(), PanelError> {
        display_flush::init_panel(&mut self.epd).await
    }

    pub async fn flush(
        &mut self,
        fb: &Framebuffer,
        prev_fb: &Framebuffer,
        mode: RefreshMode,
        dark_background: bool,
        turn_off: bool,
    ) -> Result<RefreshMode, PanelError> {
        display_flush::flush(&mut self.epd, fb, prev_fb, mode, dark_background, turn_off).await
    }

    pub async fn prestage_frame(&mut self, fb: &Framebuffer) -> Result<(), PanelError> {
        display_flush::prestage_frame(&mut self.epd, fb).await
    }

    pub async fn sleep_panel(&mut self) -> Result<(), PanelError> {
        display_flush::sleep_panel(&mut self.epd).await
    }

    pub fn arm_sleep_holds(&mut self) {
        self.epd.rst_mut().set_high();
        self.epd.rst_mut().set_pad_hold(true);
        let sd_pwr = self.sd.power_pin_mut();
        sd_pwr.set_high();
        sd_pwr.set_pad_hold(true);
    }

    pub fn release_sleep_holds(&mut self) {
        self.epd.rst_mut().set_pad_hold(false);
        self.sd.power_pin_mut().set_pad_hold(false);
    }

    pub fn card(&mut self) -> X4ProCard<'_, NoProgress> {
        X4ProCard::new(&mut self.sd)
    }

    pub fn with_root<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, CountingDevice<SdmmcCard<'a>>>) -> R,
    ) -> Result<R, SessionError> {
        X4ProCard::new(&mut self.sd).with_root(f)
    }

    pub fn with_reporting_card<R>(
        &mut self,
        painter: &mut dyn crate::sd_session::DisplayPainter<BoardPanel>,
        f: impl FnOnce(&mut X4ProCard<'_, X4ProRescanProgress<'_>>) -> R,
    ) -> R {
        let mut progress = X4ProRescanProgress {
            epd: &mut self.epd,
            painter,
        };
        let mut card = X4ProCard::reporting(&mut self.sd, &mut progress);
        f(&mut card)
    }

    pub async fn upload_session(
        &mut self,
        frontlight: &mut BoardFrontlight,
        frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
    ) -> Option<DisplayCommand> {
        crate::sd_session::upload_session(&mut self.sd, frontlight, frontlight_tracker).await
    }
}

pub struct WakePins {
    power: Input<'static>,
    touch_power: Output<'static>,
}

impl WakePins {
    pub fn power_is_pressed(&self) -> bool {
        self.power.is_low()
    }
}

#[derive(Debug)]
pub struct SleepPrepareError;

/// Configures X4 Pro's RTC wakeup source before shutting down the switchable
/// touch rail and holding its pad level across deep sleep.
pub fn prepare_deep_sleep(wake: &mut WakePins) -> Result<(), SleepPrepareError> {
    if let Err(err) = wake
        .power
        .apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true))
    {
        esp_println::println!("s3-sleep: wakeup config err={:?}; aborting sleep", err);
        return Err(SleepPrepareError);
    }
    wake.power.listen(Event::LowLevel);

    // Pin ownership is no longer needed by the input task on the terminal
    // path. Apply the touch-power hold only after wakeup setup succeeded.
    wake.touch_power.set_high();
    wake.touch_power.set_pad_hold(true);
    Ok(())
}

pub struct InputHardware {
    i2c: I2c<'static, Blocking>,
    touch_power: Output<'static>,
    touch_rst: Output<'static>,
    touch_int: Flex<'static>,
    btn_left: Input<'static>,
    btn_right: Input<'static>,
    btn_power: Input<'static>,
    charger_stat: Input<'static>,
}

impl InputHardware {
    pub async fn init(
        mut self,
        on_initial_battery: impl FnOnce(u16, u8),
    ) -> (InputRuntime, Option<(u16, u8)>) {
        // Convert I2C0 into async mode inside the interrupt-executor task so
        // the `I2c<'static, Blocking>` handle can be sent across `spawn` and
        // the I2C0 interrupt handler binds on the executing core.
        let mut i2c = self.i2c.into_async();
        reset_gt911(&mut self.touch_rst, &mut self.touch_int, false).await;

        let rtc_init = {
            let mut rtc = Bm8563::with_addr(&mut i2c, RTC_I2C_ADDR);
            let init = rtc.init().await;
            let time = rtc.read_time().await;
            (init, time)
        };
        esp_println::println!("s3-rtc: bm8563 init={:?} time={:?}", rtc_init.0, rtc_init.1);
        // A chip that did not answer is still this board's clock. It shows
        // as unset until a later reading says otherwise.
        fw_common::publish_wall_clock_reading(
            rtc_init
                .1
                .map_or(app_core::WallClock::UNSET, wall_clock_reading),
        );

        let mut delay = Delay;
        let ready = {
            let mut gauge = Cw2017::with_addr(&mut i2c, GAUGE_I2C_ADDR);
            gauge.ensure_profile(&mut delay, &X4_PRO_BATINFO).await
        };
        let gauge_ready = matches!(ready, Ok(true));
        let (soc_opt, mv_opt) = if gauge_ready {
            let mut gauge = Cw2017::with_addr(&mut i2c, GAUGE_I2C_ADDR);
            read_gauge_metrics(&mut gauge).await
        } else {
            (None, None)
        };
        esp_println::println!(
            "s3-gauge: cw2017 ready={:?} soc={:?} mv={:?}",
            ready,
            soc_opt,
            mv_opt,
        );

        let initial_battery = mv_opt.zip(soc_opt);
        if let Some((mv, soc)) = initial_battery {
            on_initial_battery(mv, soc);
        }

        let mut touch_addr = probe_gt911_addrs(&mut i2c, [TOUCH_I2C_ADDR, gt911::ALT_ADDR]).await;
        if touch_addr.is_none() {
            reset_gt911(&mut self.touch_rst, &mut self.touch_int, true).await;
            touch_addr = probe_gt911_addrs(&mut i2c, [gt911::ALT_ADDR, TOUCH_I2C_ADDR]).await;
        }
        esp_println::println!(
            "s3-touch: gt911 addr=0x{:02X} detected={}",
            touch_addr.unwrap_or(0),
            touch_addr.is_some(),
        );

        let runtime = InputRuntime {
            i2c,
            _touch_rst: self.touch_rst,
            _touch_int: self.touch_int,
            btn_left: self.btn_left,
            btn_right: self.btn_right,
            charger_stat: self.charger_stat,
            wake_pins: Some(WakePins {
                power: self.btn_power,
                touch_power: self.touch_power,
            }),
            power_edge: PowerEdge::new(),
            left_btn: DigitalButton::new(),
            right_btn: DigitalButton::new(),
            last_charging: None,
            touch_addr,
            touch_retry_ticks: 0,
            gauge_ready,
            gauge_ticks: 0,
            clock_ticks: 0,
            clock_write: None,
        };
        (runtime, initial_battery)
    }
}

pub struct InputRuntime {
    i2c: I2c<'static, Async>,
    _touch_rst: Output<'static>,
    _touch_int: Flex<'static>,
    btn_left: Input<'static>,
    btn_right: Input<'static>,
    charger_stat: Input<'static>,
    wake_pins: Option<WakePins>,
    power_edge: PowerEdge,
    left_btn: DigitalButton,
    right_btn: DigitalButton,
    last_charging: Option<bool>,
    touch_addr: Option<u8>,
    touch_retry_ticks: u16,
    gauge_ready: bool,
    gauge_ticks: u16,
    clock_ticks: u16,
    /// A time the reader set that the chip has not taken yet.
    clock_write: Option<fw_common::ClockWrite>,
}

impl InputRuntime {
    /// About a second of input polls. The reader sees minutes, so a reading
    /// this fresh turns the minute over within a second of the chip.
    const CLOCK_POLL_TICKS: u16 = 67;
    const GAUGE_POLL_TICKS: u16 = 200;
    const GAUGE_RETRY_TICKS: u16 = 667;
    const TOUCH_RETRY_TICKS: u16 = 500;

    pub fn has_wake_pins(&self) -> bool {
        self.wake_pins.is_some()
    }

    pub fn take_wake_pins(&mut self) -> WakePins {
        self.wake_pins.take().expect("wake pins owned")
    }

    pub fn return_wake_pins(&mut self, pins: WakePins) {
        self.wake_pins = Some(pins);
        // Re-arm edge tracking after the power task owned the pin.
        self.power_edge = PowerEdge::new();
    }

    pub fn poll_buttons(&mut self) -> PhysicalPoll {
        let power_pressed = self
            .wake_pins
            .as_ref()
            .is_some_and(|pins| self.power_edge.sample(pins.power.is_low()));
        let mut poll = PhysicalPoll::new(power_pressed);
        if self.left_btn.poll(self.btn_left.is_low()) {
            poll.push_button(Button::PagePrevious);
        }
        if self.right_btn.poll(self.btn_right.is_low()) {
            poll.push_button(Button::PageNext);
        }
        poll
    }

    pub fn any_nav_raw_pressed(&self) -> bool {
        app_core::sleep_fence_page_pressed(self.btn_left.is_low(), self.btn_right.is_low())
    }

    pub async fn poll_touch(&mut self) -> TouchPollResult {
        if let Some(addr) = self.touch_addr {
            let poll_res = {
                let mut touch =
                    Gt911::with_addr(&mut self.i2c, addr, TouchTransform::X4_PRO_LANDSCAPE);
                touch.poll().await
            };
            match poll_res {
                Ok(Some(sample)) => TouchPollResult::Sample(TouchSample {
                    count: sample.count,
                    raw_point: sample.raw_point.map(|pt| TouchPoint::new(pt.x, pt.y)),
                    home_key: sample.home_key,
                }),
                Ok(None) => TouchPollResult::NoReport,
                Err(_) => TouchPollResult::TransportError,
            }
        } else {
            self.touch_retry_ticks = self.touch_retry_ticks.wrapping_add(1);
            if self.touch_retry_ticks >= Self::TOUCH_RETRY_TICKS {
                self.touch_retry_ticks = 0;
                self.touch_addr =
                    probe_gt911_addrs(&mut self.i2c, [TOUCH_I2C_ADDR, gt911::ALT_ADDR]).await;
                if let Some(addr) = self.touch_addr {
                    esp_println::println!("s3-touch: gt911 recovered addr=0x{:02X}", addr);
                }
            }
            TouchPollResult::Unavailable
        }
    }

    /// Keep the shared clock reading fresh, and write the chip when the
    /// reader has set a time. This task owns the bus the chip is on.
    pub async fn poll_clock(&mut self) {
        if let Some(minute_of_day) = fw_common::take_wall_clock_set() {
            // A new time replaces one still being tried, and is written now.
            self.clock_write = Some(fw_common::ClockWrite::new(minute_of_day));
            self.clock_ticks = Self::CLOCK_POLL_TICKS;
        }
        self.clock_ticks = self.clock_ticks.saturating_add(1);
        if self.clock_ticks < Self::CLOCK_POLL_TICKS {
            return;
        }
        self.clock_ticks = 0;
        if let Some(write) = self.clock_write.take() {
            self.try_clock_write(write).await;
            if self.clock_write.is_some() {
                // The next poll interval tries again. This task does not publish
                // a reading until then, since the chip still has the old time.
                return;
            }
        }
        let reading = Bm8563::with_addr(&mut self.i2c, RTC_I2C_ADDR)
            .read_time()
            .await;
        // A failed read keeps the last reading. The bus may answer next time.
        if let Ok(time) = reading {
            fw_common::publish_wall_clock_reading(wall_clock_reading(time));
        }
    }

    /// Write a time the reader has just set, and use up the tries a failed
    /// write has left. Deep sleep restarts the firmware, which would drop a
    /// held write, so the input task calls this before it lets the device
    /// sleep.
    pub async fn finish_clock_write(&mut self) {
        if let Some(minute_of_day) = fw_common::take_wall_clock_set() {
            self.clock_write = Some(fw_common::ClockWrite::new(minute_of_day));
        }
        while let Some(write) = self.clock_write.take() {
            self.try_clock_write(write).await;
        }
    }

    /// Write the chip once, and hold the write again when it failed and
    /// has tries left.
    async fn try_clock_write(&mut self, write: fw_common::ClockWrite) {
        let minute_of_day = write.minute_of_day();
        let written = self.write_clock(minute_of_day).await;
        esp_println::println!(
            "s3-rtc: set {}:{:02} written={}",
            minute_of_day / 60,
            minute_of_day % 60,
            written,
        );
        self.clock_write = write.after_try(written);
    }

    /// Set the chip's time of day, with the seconds at zero. The reader sets
    /// no date, so the chip keeps the one it has, or gets one to count from.
    async fn write_clock(&mut self, minute_of_day: u16) -> bool {
        let mut rtc = Bm8563::with_addr(&mut self.i2c, RTC_I2C_ADDR);
        let date = match rtc.read_time().await {
            Ok(Some(time)) => time,
            _ => RTC_DATE_WHEN_UNSET,
        };
        let time = RtcDateTime {
            hour: (minute_of_day / 60) as u8,
            minute: (minute_of_day % 60) as u8,
            second: 0,
            ..date
        };
        matches!(rtc.write_time(&time).await, Ok(true))
    }

    pub async fn poll_telemetry(&mut self, last_battery: Option<(u16, u8)>) -> Option<(u16, u8)> {
        let charging = self.charger_stat.is_low();
        if self.last_charging != Some(charging) {
            self.last_charging = Some(charging);
            esp_println::println!("s3-power: charger_active={}", charging);
        }

        self.gauge_ticks = self.gauge_ticks.wrapping_add(1);
        if self.gauge_ready {
            if self.gauge_ticks >= Self::GAUGE_POLL_TICKS {
                self.gauge_ticks = 0;
                let sample = {
                    let mut gauge = Cw2017::with_addr(&mut self.i2c, GAUGE_I2C_ADDR);
                    gauge.sample().await
                };
                if let Ok(Some((mv, soc))) = sample {
                    if last_battery.is_none_or(|(_, prev_soc)| prev_soc.abs_diff(soc) >= 2) {
                        return Some((mv, soc));
                    }
                }
            }
        } else if self.gauge_ticks >= Self::GAUGE_RETRY_TICKS {
            self.gauge_ticks = 0;
            let mut delay = Delay;
            let retry_ready = {
                let mut gauge = Cw2017::with_addr(&mut self.i2c, GAUGE_I2C_ADDR);
                gauge.ensure_profile(&mut delay, &X4_PRO_BATINFO).await
            };
            if matches!(retry_ready, Ok(true)) {
                self.gauge_ready = true;
                let sample = {
                    let mut gauge = Cw2017::with_addr(&mut self.i2c, GAUGE_I2C_ADDR);
                    gauge.sample().await
                };
                if let Ok(Some((mv, soc))) = sample {
                    return Some((mv, soc));
                }
            }
        }
        None
    }
}

/// The date a clock with no valid time starts counting from. Nothing shows
/// it. The chip needs one to accept a time.
const RTC_DATE_WHEN_UNSET: RtcDateTime = RtcDateTime {
    year: 2026,
    month: 1,
    day: 1,
    weekday: 4,
    hour: 0,
    minute: 0,
    second: 0,
};

/// The reader's view of a chip reading: its time of day, or unset when the
/// chip has lost power or holds no valid time.
fn wall_clock_reading(time: Option<RtcDateTime>) -> app_core::WallClock {
    match time {
        Some(time) => app_core::WallClock::at(u16::from(time.hour) * 60 + u16::from(time.minute)),
        None => app_core::WallClock::UNSET,
    }
}

const fn touch_transform(orientation: DisplayOrientation) -> TouchTransform {
    match orientation {
        DisplayOrientation::LandscapeButtonsBottom => TouchTransform::X4_PRO_LANDSCAPE_BOTTOM,
        DisplayOrientation::LandscapeButtonsTop => TouchTransform::X4_PRO_LANDSCAPE,
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            TouchTransform::X4_PRO_PORTRAIT
        }
    }
}

pub fn map_touch_point(
    orientation: DisplayOrientation,
    raw: app_core::touch::TouchPoint,
) -> app_core::touch::TouchPoint {
    let mapped =
        touch_transform(orientation).map_raw(hal_ext::gt911::TouchPoint { x: raw.x, y: raw.y });
    app_core::touch::TouchPoint::new(mapped.x, mapped.y)
}

async fn reset_gt911(
    touch_rst: &mut Output<'static>,
    touch_int: &mut Flex<'static>,
    int_high: bool,
) {
    touch_rst.set_low();
    touch_int.apply_output_config(&OutputConfig::default());
    touch_int.set_input_enable(false);
    if int_high {
        touch_int.set_high();
    } else {
        touch_int.set_low();
    }
    touch_int.set_output_enable(true);
    Timer::after_millis(10).await;

    touch_rst.set_high();
    Timer::after_millis(10).await;
    // GT911 datasheet reset timing: hold INT low for >=50 ms after address
    // latch before releasing it to floating input.
    touch_int.set_low();
    Timer::after_millis(50).await;

    touch_int.set_output_enable(false);
    touch_int.apply_input_config(&InputConfig::default().with_pull(Pull::None));
    touch_int.set_input_enable(true);
    Timer::after_millis(50).await;
}

async fn probe_gt911_addrs(i2c: &mut I2c<'static, Async>, addrs: [u8; 2]) -> Option<u8> {
    for addr in addrs {
        let mut probe = Gt911::with_addr(&mut *i2c, addr, TouchTransform::X4_PRO_PORTRAIT);
        if matches!(probe.probe().await, Ok(true)) {
            return Some(addr);
        }
    }
    None
}

async fn read_gauge_metrics(
    gauge: &mut Cw2017<&mut I2c<'static, Async>>,
) -> (Option<u8>, Option<u16>) {
    let soc = gauge.read_soc().await.ok().flatten();
    let mv = gauge.read_millivolts().await.ok();
    (soc, mv)
}

const _: () = {
    assert!(BOARD_IDENTITY.len() <= 32);

    let mut i = 0;
    while i < SLEEP_PAD_SPECS.len() {
        assert!(matches!(SLEEP_PAD_SPECS[i].sleep_level, PadLevel::High));
        assert!(SLEEP_PAD_SPECS[i].is_retained());
        i += 1;
    }

    let (c0, w0) = frontlight_duties(0, 50);
    assert!(c0 == 0 && w0 == 0);

    let (c1, w1) = frontlight_duties(1, 0);
    assert!(c1 == 1 && w1 == 0);

    let (c2, w2) = frontlight_duties(100, 0);
    assert!(c2 == 1023 && w2 == 0);

    let (c3, w3) = frontlight_duties(100, 100);
    assert!(c3 == 0 && w3 == 1023);
};
