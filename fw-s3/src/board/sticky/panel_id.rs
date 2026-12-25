//! The panel controller's answer to command `0x70`, read before SPI claims the
//! bus. A Sticky carries an SSD1677 or an SSD2677, and an SSD2677 is known to
//! answer `07 01 01`. This only reports the bytes. It sends no other command,
//! since a wrong one can mark the glass.

use esp_hal::delay::Delay;
use esp_hal::gpio::{Flex, InputConfig, OutputConfig, Pull};

const CMD_READ_ID: u8 = 0x70;
const ID_BYTES: usize = 3;
/// Reset times from Seeed's panel driver.
const RESET_LOW_MS: u32 = 20;
const RESET_SETTLE_MS: u32 = 10;
/// Half a bit period at about 500 kHz.
const CLOCK_HALF_PERIOD_US: u32 = 1;

/// The panel's side of the bus it shares with the card. The caller keeps the
/// card powered and deselected.
pub struct PanelLines<'d> {
    pub sclk: Flex<'d>,
    /// The controller's one data pin, which it also answers on.
    pub sda: Flex<'d>,
    pub cs: Flex<'d>,
    pub dc: Flex<'d>,
    pub rst: Flex<'d>,
    pub busy: Flex<'d>,
}

/// Two reads of the same length, one with the panel selected and one without.
/// The second is what the data line reads when nobody drives it.
#[derive(Clone, Copy, Debug)]
pub struct PanelId {
    pub selected: [u8; ID_BYTES],
    pub deselected: [u8; ID_BYTES],
    /// BUSY after reset. The two controllers idle at opposite levels.
    pub busy_high: bool,
}

impl PanelId {
    /// The bytes, when they differ from an idle line. A controller that answers
    /// with the idle level looks the same as one that does not answer.
    pub fn answer(&self) -> Option<[u8; ID_BYTES]> {
        (self.selected != self.deselected).then_some(self.selected)
    }

    /// The controller part of `READER/PROBE.TXT`.
    pub fn write_report(&self, out: &mut impl core::fmt::Write) {
        let _ = writeln!(out, "id 0x70:    {:02X?}", self.answer());
        let _ = writeln!(out, "selected:   {:02X?}", self.selected);
        let _ = writeln!(out, "deselected: {:02X?}", self.deselected);
        let _ = writeln!(out, "busy high:  {}", self.busy_high);
    }
}

/// Reset the controller and read its ID. The lines come back as they must be
/// for SPI to take over: inputs, with CS pulled up and reset still driven high.
pub fn read(lines: PanelLines<'_>) -> PanelId {
    let mut bus = IdBus {
        lines,
        delay: Delay::new(),
    };
    bus.configure();
    bus.reset();
    let busy_high = bus.lines.busy.is_high();
    let selected = bus.read_id(true);
    let deselected = bus.read_id(false);
    PanelId {
        selected,
        deselected,
        busy_high,
    }
}

struct IdBus<'d> {
    lines: PanelLines<'d>,
    delay: Delay,
}

impl IdBus<'_> {
    fn configure(&mut self) {
        let lines = &mut self.lines;
        lines.cs.set_high();
        lines.sclk.set_low();
        lines.dc.set_low();
        lines.sda.set_low();
        lines.rst.set_high();
        for pin in [
            &mut lines.cs,
            &mut lines.sclk,
            &mut lines.dc,
            &mut lines.sda,
            &mut lines.rst,
        ] {
            pin.apply_output_config(&OutputConfig::default());
            pin.set_output_enable(true);
        }
        // Weaker than any pull-up on the board, and it settles a floating line.
        lines
            .sda
            .apply_input_config(&InputConfig::default().with_pull(Pull::Down));
        lines.sda.set_input_enable(true);
        lines.busy.apply_input_config(&InputConfig::default());
        lines.busy.set_input_enable(true);
    }

    fn reset(&mut self) {
        self.lines.rst.set_low();
        self.delay.delay_millis(RESET_LOW_MS);
        self.lines.rst.set_high();
        self.delay.delay_millis(RESET_SETTLE_MS);
    }

    fn read_id(&mut self, select: bool) -> [u8; ID_BYTES] {
        self.lines.sda.set_output_enable(true);
        self.lines.dc.set_low();
        self.lines.cs.set_level((!select).into());
        self.clock_delay();
        self.write_byte(CMD_READ_ID);

        self.lines.dc.set_high();
        self.lines.sda.set_output_enable(false);
        self.clock_delay();
        let id = core::array::from_fn(|_| self.read_byte());
        self.lines.cs.set_high();
        id
    }

    fn write_byte(&mut self, byte: u8) {
        for bit in (0..8).rev() {
            self.lines.sda.set_level((byte >> bit & 1 != 0).into());
            self.clock_delay();
            self.lines.sclk.set_high();
            self.clock_delay();
            self.lines.sclk.set_low();
        }
    }

    fn read_byte(&mut self) -> u8 {
        (0..8).fold(0, |byte, _| {
            self.clock_delay();
            let bit = u8::from(self.lines.sda.is_high());
            self.lines.sclk.set_high();
            self.clock_delay();
            self.lines.sclk.set_low();
            byte << 1 | bit
        })
    }

    fn clock_delay(&self) {
        self.delay.delay_micros(CLOCK_HALF_PERIOD_US);
    }
}

impl Drop for IdBus<'_> {
    fn drop(&mut self) {
        let lines = &mut self.lines;
        lines.cs.set_high();
        for (pin, pull) in [
            (&mut lines.cs, Pull::Up),
            (&mut lines.sclk, Pull::None),
            (&mut lines.sda, Pull::None),
            (&mut lines.dc, Pull::None),
        ] {
            pin.set_output_enable(false);
            pin.apply_input_config(&InputConfig::default().with_pull(pull));
            pin.set_input_enable(true);
        }
    }
}
