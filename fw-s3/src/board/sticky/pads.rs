//! Boot-time pad levels and the release of holds an earlier run left behind.
//!
//! A held pad ignores its driver, and a hold survives every reset but a power
//! cycle, reflashing included. `Output::new` lifts the hold while the driver is
//! still off, which would drop the power latch, so these pads are set up here
//! at register level and keep the drivers they get.

#![allow(unsafe_code)] // Raw GPIO, IO_MUX and RTC register writes.

use core::convert::Infallible;

use embedded_hal::digital::{ErrorType, OutputPin};
use esp_hal::gpio::Pin as _;
use esp_hal::peripherals::{GPIO, GPIO8, IO_MUX, LPWR, RTC_IO, USB_DEVICE};
use fw_common::pad::{PadLevel, ReconciledOutput};

use super::{
    BUZZER_PIN, CHARGE_DISABLE_PIN, EPD_POWER_PIN, MIC_CLOCK_PIN, MIC_POWER_PIN, POWER_HOLD_PIN,
    POWER_LOCK_PIN, SD_CS_PIN, SD_POWER_PIN, TOUCH_POWER_PIN, TOUCH_RST_PIN,
};

/// Every pad driven for the whole run, in the order it is set up. The latch
/// comes first, because the board needs it to stay on.
const BOOT_PADS: [(u8, PadLevel); 11] = [
    (POWER_HOLD_PIN, PadLevel::High),
    (POWER_LOCK_PIN, PadLevel::High),
    (CHARGE_DISABLE_PIN, PadLevel::Low),
    (SD_CS_PIN, PadLevel::High),
    // An unpowered card would load the bus it shares with the panel.
    (SD_POWER_PIN, PadLevel::High),
    (EPD_POWER_PIN, PadLevel::High),
    // Reset low with the rail off, so the pad does not feed the controller.
    (TOUCH_RST_PIN, PadLevel::Low),
    (TOUCH_POWER_PIN, PadLevel::Low),
    (MIC_POWER_PIN, PadLevel::Low),
    (MIC_CLOCK_PIN, PadLevel::Low),
    (BUZZER_PIN, PadLevel::Low),
];

/// GPIO0 to GPIO21 are held through the RTC domain, the rest through a
/// register whose bit 0 is GPIO21.
const LAST_RTC_PAD: u8 = 21;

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

    // SAFETY: zero is a valid value of both hold registers, and every pad that
    // matters has its driver on by now.
    rtc.pad_hold().write(|w| unsafe { w.bits(0) });
    // SAFETY: as above.
    rtc.dig_pad_hold().write(|w| unsafe { w.bits(0) });
    // With both force bits clear, a pad is held when its own bit says so.
    rtc.dig_iso().modify(|_, w| {
        w.dg_pad_autohold_en().clear_bit();
        w.clr_dg_pad_autohold().set_bit();
        w.dg_pad_force_hold().clear_bit();
        w.dg_pad_force_unhold().clear_bit()
    });

    esp_hal::rom::ets_delay_us(10);
    for (gpio, level) in BOOT_PADS {
        if pad_reads_high(gpio) != (level == PadLevel::High) {
            report.wrong |= 1 << gpio;
        }
    }
    report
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
}

/// Leave every boot pad held, as an interrupted sleep would.
#[cfg(feature = "bench-selftest")]
pub fn hold_all() {
    for (gpio, _) in BOOT_PADS {
        set_hold(gpio, true);
    }
}

/// An output set up through the registers without lifting its hold. The first
/// write turns the driver on, so the level is there before the pad follows it.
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
        // An earlier program may have left the pad with the RTC mux.
        let rtc_io = RTC_IO::regs();
        match self.0 {
            0..=14 => {
                rtc_io
                    .touch_pad(usize::from(self.0))
                    .modify(|_, w| w.mux_sel().clear_bit());
            }
            19 => {
                rtc_io.rtc_pad19().modify(|_, w| w.mux_sel().clear_bit());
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
    // `BootPad` clears the RTC mux of these pads only.
    let mut i = 0;
    while i < BOOT_PADS.len() {
        assert!(matches!(BOOT_PADS[i].0, 0..=14 | 19 | 22..=48));
        i += 1;
    }
};
