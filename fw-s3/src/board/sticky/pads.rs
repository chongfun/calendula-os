//! Boot-time pad levels, the release of holds an earlier run left behind, and
//! the holds that deep sleep needs.
//!
//! A held pad ignores its driver, and a hold survives a software reset and a wake
//! from deep sleep. `Output::new` lifts the hold while the driver is still off,
//! which would let the rails and the card select drop for a moment, so these pads
//! are set up here at register level and keep the drivers they get.
//!
//! The power latch is a flip-flop. GPIO45 (hold) is its data and GPIO46 (lock) its
//! clock, so a rise of the lock copies the hold to the output that keeps the board
//! on. The hold has to be high before the lock rises, and the lock must never rise
//! while the hold is low. With the lock low or steady the output stays as it is, so
//! a software reset, which drops both pads, does not switch the board off.

use core::convert::Infallible;

use embedded_hal::digital::{ErrorType, OutputPin};
use esp_hal::gpio::Pin as _;
use esp_hal::peripherals::{GPIO, GPIO41, GPIO42, GPIO8, IO_MUX, LPWR, RTC_IO, USB_DEVICE};
use fw_common::pad::{PadLevel, ReconciledOutput};
#[cfg(feature = "bench-selftest")]
use fw_common::sticky_sleep::held_pads;
use fw_common::sticky_sleep::{pad_sleep, PadSleep, LAST_RTC_PAD, SLEEP_PADS};

use super::{
    BUZZER_PIN, CHARGE_DISABLE_PIN, CHARGE_STATE_PIN, EPD_BUSY_PIN, EPD_CS_PIN, EPD_DC_PIN,
    EPD_MISO_PIN, EPD_MOSI_PIN, EPD_POWER_PIN, EPD_RST_PIN, EPD_SCLK_PIN, EXTERNAL_POWER_PIN,
    I2C_SCL_PIN, I2C_SDA_PIN, KEY_DOWN_PIN, KEY_OK_PIN, KEY_UP_PIN, MIC_CLOCK_PIN, MIC_DATA_PIN,
    MIC_POWER_PIN, POWER_HOLD_PIN, POWER_LOCK_PIN, SD_CS_PIN, SD_DETECT_PIN, SD_POWER_PIN,
    SENSOR_INT_PIN, TOUCH_INT_PIN, TOUCH_POWER_PIN, TOUCH_RST_PIN, TOUCH_SCL_PIN, TOUCH_SDA_PIN,
    UART0_RX_PIN, UART0_TX_PIN,
};

/// Every pad driven for the whole run, in the order it is set up. The hold comes
/// before the lock, which would switch the board off if it rose first. [`TouchLines`]
/// and [`CardSelect`] change their pads later, and the others keep these levels.
const BOOT_PADS: [(u8, PadLevel); 11] = [
    (POWER_HOLD_PIN, PadLevel::High),
    (POWER_LOCK_PIN, PadLevel::High),
    (CHARGE_DISABLE_PIN, PadLevel::Low),
    (SD_CS_PIN, PadLevel::High),
    // An unpowered card would load the bus it shares with the panel.
    (SD_POWER_PIN, PadLevel::High),
    (EPD_POWER_PIN, PadLevel::High),
    // Reset low with the rail off, so the pad does not feed the controller. The
    // input task turns the rail on.
    (TOUCH_RST_PIN, PadLevel::Low),
    (TOUCH_POWER_PIN, PadLevel::Low),
    (MIC_POWER_PIN, PadLevel::Low),
    (MIC_CLOCK_PIN, PadLevel::Low),
    (BUZZER_PIN, PadLevel::Low),
];

/// Function select of a pad that follows the GPIO output registers.
const GPIO_OUT_SEL: u16 = 256;
const IO_MUX_GPIO: u8 = 1;

/// Hold state found at boot, and what the pads read once it is gone.
#[derive(Clone, Copy, Debug)]
pub struct HoldReport {
    /// Bit n is GPIOn.
    rtc_held: u32,
    /// Bit n is GPIO(21 + n).
    digital_held: u32,
    autohold: bool,
    strap: u32,
    /// The pads that do not read back the level they are driven to.
    wrong: u64,
    /// The pads of the sleep table that read another level before any hold was
    /// lifted. Nothing says that a held pad still reads its level, so the bench
    /// logs these and does not judge them.
    #[cfg(feature = "bench-selftest")]
    held_reads_wrong: u64,
}

/// Drive every boot pad to its level, lift each hold behind its own driver,
/// then clear the holds on all other pads and the deep-sleep hold.
pub fn reconcile() -> HoldReport {
    let rtc = LPWR::regs();
    let mut report = HoldReport {
        rtc_held: rtc.pad_hold().read().bits(),
        digital_held: rtc.dig_pad_hold().read().bits(),
        autohold: rtc.dig_iso().read().dg_pad_autohold_en().bit(),
        strap: GPIO::regs().strap().read().bits(),
        wrong: 0,
        #[cfg(feature = "bench-selftest")]
        held_reads_wrong: wrong_levels(sleep_levels()),
    };

    // GPIO19 and GPIO20 start out as the chip's USB pads. Here they are the
    // microphone's.
    USB_DEVICE::regs().conf0().modify(|_, w| {
        w.usb_pad_enable().clear_bit();
        w.dp_pullup().clear_bit()
    });
    for (gpio, level) in BOOT_PADS {
        let Ok(()) =
            ReconciledOutput::with_idle(BootPad(gpio), level, || set_hold(gpio, false)).reconcile();
    }

    #[allow(unsafe_code)] // Raw RTC pad hold clear registers.
    // SAFETY: zero is a valid value of both hold registers, and every pad that
    // matters has its driver on by now.
    rtc.pad_hold().write(|w| unsafe { w.bits(0) });
    #[allow(unsafe_code)] // Raw digital pad hold clear register.
    // SAFETY: as above.
    rtc.dig_pad_hold().write(|w| unsafe { w.bits(0) });
    // With both force bits clear, a pad is held when its own bit says so.
    rtc.dig_iso().modify(|_, w| {
        w.dg_pad_autohold_en().clear_bit();
        w.clr_dg_pad_autohold().set_bit();
        w.dg_pad_force_hold().clear_bit();
        w.dg_pad_force_unhold().clear_bit()
    });

    report.wrong = wrong_levels(BOOT_PADS.into_iter());
    #[cfg(feature = "bench-selftest")]
    {
        critical_section::with(|cs| BOOT_REPORT.borrow(cs).set(Some(report)));
        super::sleep_bench::note_boot();
    }
    report
}

/// The pads that do not read the level they are driven to, as bits.
fn wrong_levels(pads: impl Iterator<Item = (u8, PadLevel)>) -> u64 {
    esp_hal::rom::ets_delay_us(10);
    pads.filter(|&(gpio, level)| pad_reads_high(gpio) != (level == PadLevel::High))
        .fold(0, |wrong, (gpio, _)| wrong | 1 << gpio)
}

/// The pads that deep sleep holds at a level.
fn sleep_levels() -> impl Iterator<Item = (u8, PadLevel)> {
    SLEEP_PADS
        .into_iter()
        .filter_map(|(gpio, sleep)| match sleep {
            PadSleep::Held(level) => Some((gpio, level)),
            _ => None,
        })
}

/// Set every pad up for deep sleep and hold it. This cuts the panel, card and touch
/// rails, so nothing may use their buses again before the chip resets. The latch is
/// high already, and driving it high again changes nothing on the pad.
pub fn hold_for_deep_sleep() {
    for (gpio, sleep) in SLEEP_PADS {
        match sleep {
            PadSleep::Held(level) => {
                BootPad(gpio).drive(level == PadLevel::High);
                set_hold(gpio, true);
            }
            PadSleep::Off => BootPad(gpio).turn_off(),
            PadSleep::WakeKey | PadSleep::Input => {}
        }
    }
    let rtc = LPWR::regs();
    // The hold bits of the digital pads only last through deep sleep with this
    // set. It also makes esp-hal turn off the digital pads that have no hold as
    // it enters deep sleep.
    rtc.dig_iso().modify(|_, w| {
        w.dg_pad_force_unhold().clear_bit();
        w.dg_pad_autohold_en().set_bit()
    });

    let wrong = wrong_levels(sleep_levels());
    #[cfg(feature = "bench-selftest")]
    super::sleep_bench::note_sleep(wrong);
    esp_println::println!(
        "s3-pads: sleep rtc_hold={:#x} digital_hold={:#x} wrong_level={:#x}",
        rtc.pad_hold().read().bits(),
        rtc.dig_pad_hold().read().bits(),
        wrong,
    );
}

impl HoldReport {
    pub fn log(&self) {
        let rtc = LPWR::regs();
        let iso = rtc.dig_iso().read();
        esp_println::println!(
            "s3-pads: inherited rtc_hold={:#08x} digital_hold={:#08x} autohold={} strap={:#x}",
            self.rtc_held,
            self.digital_held,
            self.autohold,
            self.strap,
        );
        esp_println::println!(
            "s3-pads: now rtc_hold={:#x} digital_hold={:#x} autohold={} wrong_level={:#x}",
            rtc.pad_hold().read().bits(),
            rtc.dig_pad_hold().read().bits(),
            iso.dg_pad_autohold_en().bit(),
            self.wrong,
        );
        log_levels();
    }
}

/// What [`reconcile`] found, for the `deep-sleep` bench scenario.
#[cfg(feature = "bench-selftest")]
static BOOT_REPORT: critical_section::Mutex<core::cell::Cell<Option<HoldReport>>> =
    critical_section::Mutex::new(core::cell::Cell::new(None));

/// See [`HoldReport::held_reads_wrong`].
#[cfg(feature = "bench-selftest")]
pub fn held_reads_wrong() -> u64 {
    critical_section::with(|cs| BOOT_REPORT.borrow(cs).get())
        .map_or(0, |boot| boot.held_reads_wrong)
}

/// Whether the boot pads read right, both at boot and now. After a sleep, this
/// boot must also have found the holds that [`hold_for_deep_sleep`] sets.
#[cfg(feature = "bench-selftest")]
pub fn boot_was_clean(slept: bool) -> bool {
    let Some(boot) = critical_section::with(|cs| BOOT_REPORT.borrow(cs).get()) else {
        return false;
    };
    let held = held_pads();
    let from_sleep =
        boot.autohold && boot.rtc_held == held.rtc && boot.digital_held == held.digital;
    let fixed = BOOT_PADS
        .into_iter()
        .filter(|&(gpio, _)| gpio != TOUCH_RST_PIN && gpio != TOUCH_POWER_PIN);
    boot.wrong == 0 && wrong_levels(fixed) == 0 && (!slept || from_sleep)
}

/// Log what the latch, the rails and the charger enable read right now.
pub fn log_levels() {
    esp_println::println!(
        "s3-pads: latch hold={} lock={} rails epd={} sd={} touch={} charger_enabled={}",
        pad_reads_high(POWER_HOLD_PIN),
        pad_reads_high(POWER_LOCK_PIN),
        pad_reads_high(EPD_POWER_PIN),
        pad_reads_high(SD_POWER_PIN),
        pad_reads_high(TOUCH_POWER_PIN),
        !pad_reads_high(CHARGE_DISABLE_PIN),
    );
}

/// Leave every boot pad held, as an interrupted sleep would.
#[cfg(feature = "bench-selftest")]
pub fn hold_all() {
    for (gpio, _) in BOOT_PADS {
        set_hold(gpio, true);
    }
}

/// A pad set up through the registers without lifting its hold. The first write
/// turns the driver on, so the level is there before the pad follows it.
struct BootPad(u8);

impl ErrorType for BootPad {
    type Error = Infallible;
}

impl OutputPin for BootPad {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.drive(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), Infallible> {
        self.drive(true);
        Ok(())
    }
}

impl BootPad {
    /// Change only the output level.
    #[allow(unsafe_code)] // Raw GPIO W1TS/W1TC output registers.
    fn set_level(&mut self, high: bool) {
        let gpio = GPIO::regs();
        let (bank1, bit) = (self.0 >= 32, 1u32 << (self.0 % 32));
        // SAFETY: the W1TS and W1TC registers change only the bits written as
        // one, and `bit` is this pad's.
        unsafe {
            match (bank1, high) {
                (false, true) => gpio.out_w1ts().write(|w| w.bits(bit)),
                (false, false) => gpio.out_w1tc().write(|w| w.bits(bit)),
                (true, true) => gpio.out1_w1ts().write(|w| w.bits(bit)),
                (true, false) => gpio.out1_w1tc().write(|w| w.bits(bit)),
            };
        }
    }

    #[allow(unsafe_code)] // Raw GPIO/IO_MUX configuration and output-enable registers.
    fn drive(&mut self, high: bool) {
        self.set_level(high);
        let gpio = GPIO::regs();
        let (bank1, bit) = (self.0 >= 32, 1u32 << (self.0 % 32));
        // SAFETY: 256 selects the plain GPIO output, and 1 is the GPIO function
        // of every pad's IO_MUX.
        unsafe {
            gpio.func_out_sel_cfg(usize::from(self.0))
                .write(|w| w.out_sel().bits(GPIO_OUT_SEL));
            IO_MUX::regs().gpio(usize::from(self.0)).modify(|_, w| {
                w.mcu_sel().bits(IO_MUX_GPIO);
                w.fun_ie().set_bit();
                w.fun_wpu().clear_bit();
                w.fun_wpd().clear_bit()
            });
            if bank1 {
                gpio.enable1_w1ts().write(|w| w.bits(bit));
            } else {
                gpio.enable_w1ts().write(|w| w.bits(bit));
            }
        }
        self.leave_rtc_mux();
    }

    /// Turn the driver, the input buffer and the pulls off. An RTC pad is then
    /// held, and esp-hal does the rest for a digital one as it enters deep sleep.
    /// Until then a digital pad keeps its function, so UART0 can still log.
    #[allow(unsafe_code)] // Raw GPIO/IO_MUX disable registers for deep sleep.
    fn turn_off(&mut self) {
        let gpio = GPIO::regs();
        let bit = 1u32 << (self.0 % 32);
        if self.0 >= 32 {
            // SAFETY: a W1TC register changes only the bits written as one.
            gpio.enable1_w1tc().write(|w| unsafe { w.bits(bit) });
        } else {
            // SAFETY: as above.
            gpio.enable_w1tc().write(|w| unsafe { w.bits(bit) });
        }
        if self.0 > LAST_RTC_PAD {
            return;
        }
        // SAFETY: 256 selects the plain GPIO output, whose driver is off now, and
        // 1 is the GPIO function of every pad's IO_MUX.
        unsafe {
            gpio.func_out_sel_cfg(usize::from(self.0))
                .write(|w| w.out_sel().bits(GPIO_OUT_SEL));
            IO_MUX::regs().gpio(usize::from(self.0)).modify(|_, w| {
                w.mcu_sel().bits(IO_MUX_GPIO);
                w.fun_ie().clear_bit();
                w.fun_wpu().clear_bit();
                w.fun_wpd().clear_bit()
            });
        }
        self.leave_rtc_mux();
        set_hold(self.0, true);
    }

    /// Give the pad to the digital mux. An earlier program may have left it with
    /// the RTC one.
    fn leave_rtc_mux(&mut self) {
        let rtc_io = RTC_IO::regs();
        match self.0 {
            0..=14 => {
                rtc_io
                    .touch_pad(usize::from(self.0))
                    .modify(|_, w| w.mux_sel().clear_bit());
            }
            15 => {
                rtc_io.xtal_32p_pad().modify(|_, w| w.mux_sel().clear_bit());
            }
            16 => {
                rtc_io.xtal_32n_pad().modify(|_, w| w.mux_sel().clear_bit());
            }
            17 => {
                rtc_io.pad_dac1().modify(|_, w| w.mux_sel().clear_bit());
            }
            18 => {
                rtc_io.pad_dac2().modify(|_, w| w.mux_sel().clear_bit());
            }
            19 => {
                rtc_io.rtc_pad19().modify(|_, w| w.mux_sel().clear_bit());
            }
            20 => {
                rtc_io.rtc_pad20().modify(|_, w| w.mux_sel().clear_bit());
            }
            21 => {
                rtc_io.rtc_pad21().modify(|_, w| w.mux_sel().clear_bit());
            }
            _ => {}
        }
    }
}

/// The card's chip select. [`reconcile`] has the pad driven high already, and
/// `Output::new` would let it float for a moment, so this only changes its level.
pub struct CardSelect(GPIO8<'static>);

impl CardSelect {
    pub fn new(pin: GPIO8<'static>) -> Self {
        assert_eq!(pin.number(), SD_CS_PIN);
        Self(pin)
    }

    pub fn select(&mut self) {
        BootPad(self.0.number()).set_level(false);
    }

    pub fn deselect(&mut self) {
        BootPad(self.0.number()).set_level(true);
    }
}

/// The touch controller's reset line and rail. [`reconcile`] has both pads driven
/// low already, and `Output::new` would let them float for a moment, so this only
/// changes their levels.
pub struct TouchLines {
    rst: GPIO41<'static>,
    power: GPIO42<'static>,
}

impl TouchLines {
    pub fn new(rst: GPIO41<'static>, power: GPIO42<'static>) -> Self {
        assert_eq!(rst.number(), TOUCH_RST_PIN);
        assert_eq!(power.number(), TOUCH_POWER_PIN);
        Self { rst, power }
    }

    /// The reset line is active low.
    pub fn set_reset(&mut self, high: bool) {
        BootPad(self.rst.number()).set_level(high);
    }

    pub fn set_power(&mut self, on: bool) {
        BootPad(self.power.number()).set_level(on);
    }
}

/// What the chip read on GPIO3 as it came out of the last reset. The strap
/// register has GPIO3 in bit 5.
pub fn gpio3_strapped_high() -> bool {
    GPIO::regs().strap().read().bits() & (1 << 5) != 0
}

/// Whether a line of the idle touch bus reads low. Its pull-ups are on the touch
/// rail, so a controller without power pulls both lines down.
pub fn touch_bus_is_low() -> bool {
    !pad_reads_high(TOUCH_SCL_PIN) || !pad_reads_high(TOUCH_SDA_PIN)
}

#[allow(unsafe_code)] // Raw RTC/digital pad hold bitmask registers.
fn set_hold(gpio: u8, held: bool) {
    let rtc = LPWR::regs();
    let change = |bits: u32, bit: u32| if held { bits | bit } else { bits & !bit };
    if gpio <= LAST_RTC_PAD {
        // SAFETY: bit n of this register holds GPIOn, and the others keep
        // their value.
        rtc.pad_hold()
            .modify(|r, w| unsafe { w.bits(change(r.bits(), 1 << gpio)) });
    } else {
        // SAFETY: bit n of this register holds GPIO(21 + n), and the others
        // keep their value.
        rtc.dig_pad_hold()
            .modify(|r, w| unsafe { w.bits(change(r.bits(), 1 << (gpio - LAST_RTC_PAD))) });
    }
}

fn pad_reads_high(gpio: u8) -> bool {
    let regs = GPIO::regs();
    let bank = if gpio >= 32 {
        regs.in1().read().bits()
    } else {
        regs.in_().read().bits()
    };
    bank & (1 << (gpio % 32)) != 0
}

const _: () = {
    assert!(BOOT_PADS[0].0 == POWER_HOLD_PIN && BOOT_PADS[1].0 == POWER_LOCK_PIN);
    // The sleep table lives in a crate that has host tests and numbers the pads
    // itself. These check it against the pin map.
    let (high, low) = (
        PadSleep::Held(PadLevel::High),
        PadSleep::Held(PadLevel::Low),
    );
    assert!(sleeps(&[POWER_HOLD_PIN, POWER_LOCK_PIN], high));
    assert!(sleeps(
        &[EPD_POWER_PIN, SD_POWER_PIN, TOUCH_POWER_PIN, MIC_POWER_PIN],
        low
    ));
    assert!(sleeps(
        &[
            EPD_RST_PIN,
            EPD_CS_PIN,
            EPD_DC_PIN,
            EPD_SCLK_PIN,
            EPD_MOSI_PIN,
            SD_CS_PIN
        ],
        low
    ));
    assert!(sleeps(
        &[BUZZER_PIN, CHARGE_DISABLE_PIN, TOUCH_RST_PIN, MIC_CLOCK_PIN],
        low
    ));
    assert!(sleeps(
        &[
            EPD_MISO_PIN,
            EPD_BUSY_PIN,
            CHARGE_STATE_PIN,
            TOUCH_SCL_PIN,
            TOUCH_SDA_PIN,
            TOUCH_INT_PIN
        ],
        PadSleep::Off
    ));
    assert!(sleeps(&[KEY_OK_PIN], PadSleep::WakeKey));
    assert!(sleeps(
        &[
            KEY_UP_PIN,
            KEY_DOWN_PIN,
            EXTERNAL_POWER_PIN,
            I2C_SCL_PIN,
            I2C_SDA_PIN
        ],
        PadSleep::Input
    ));
    assert!(sleeps(
        &[SD_DETECT_PIN, MIC_DATA_PIN, UART0_TX_PIN, UART0_RX_PIN],
        PadSleep::Off
    ));
    assert!(sleeps(&[SENSOR_INT_PIN], PadSleep::Input));
};

const fn sleeps(pads: &[u8], expected: PadSleep) -> bool {
    let mut i = 0;
    while i < pads.len() {
        let same = match (pad_sleep(pads[i]), expected) {
            (Some(PadSleep::Held(a)), PadSleep::Held(b)) => a as u8 == b as u8,
            (Some(PadSleep::Off), PadSleep::Off)
            | (Some(PadSleep::WakeKey), PadSleep::WakeKey)
            | (Some(PadSleep::Input), PadSleep::Input) => true,
            _ => false,
        };
        if !same {
            return false;
        }
        i += 1;
    }
    true
}
