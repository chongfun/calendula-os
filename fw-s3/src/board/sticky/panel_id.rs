//! What tells the panel's controller apart, read before SPI claims the bus. A
//! Sticky carries an SSD2677, known to answer `0x70` with `07 01 01`, or an
//! SSD1677. This reports what it reads and names neither. It sends the two read
//! commands and no other, since a wrong one can mark the glass.

use esp_hal::delay::Delay;
use esp_hal::gpio::{Flex, InputConfig, OutputConfig, Pull};

const CMD_READ_ID: u8 = 0x70;
const ID_BYTES: usize = 3;
/// First byte an SSD2677 answers.
const SSD2677_ID: u8 = 0x07;
/// "Status Bit Read" in the SSD1677 datasheet. Not sent to an SSD2677, where its
/// meaning is not known.
const CMD_READ_STATUS: u8 = 0x2F;
/// Reset times from Seeed's panel driver.
const RESET_LOW_MS: u32 = 20;
const RESET_SETTLE_MS: u32 = 10;
/// Wait after the ID read, before sampling BUSY.
const BUSY_SETTLE_MS: u32 = 30;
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

/// What one pass read, after its own reset.
#[derive(Clone, Copy, Debug)]
pub struct ProbePass {
    /// The reply to `0x70`, read with the data line pulled up.
    pub id: [u8; ID_BYTES],
    /// `BUSY` at rest, read with the line pulled up.
    pub busy_high: bool,
    /// The reply to `0x2F`, unless `id` already names an SSD2677.
    pub status: Option<u8>,
}

#[derive(Clone, Copy, Debug)]
pub struct PanelId {
    pub passes: [ProbePass; 2],
}

impl PanelId {
    /// The controller part of `READER/PROBE.TXT`.
    pub fn write_report(&self, out: &mut impl core::fmt::Write) {
        for (index, pass) in self.passes.iter().enumerate() {
            let _ = writeln!(
                out,
                "pass {}: id={:02X?} busy_high={} status={:02X?}",
                index + 1,
                pass.id,
                pass.busy_high,
                pass.status,
            );
        }
    }
}

/// Read what tells the two controllers apart, twice. The lines come back as they
/// must be for SPI to take over: inputs, with CS pulled up and reset still driven
/// high.
pub fn read(lines: PanelLines<'_>) -> PanelId {
    let mut bus = IdBus {
        lines,
        delay: Delay::new(),
    };
    bus.configure();
    PanelId {
        passes: core::array::from_fn(|_| bus.pass()),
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
        for pin in [&mut lines.sda, &mut lines.busy] {
            pin.apply_input_config(&InputConfig::default().with_pull(Pull::Up));
            pin.set_input_enable(true);
        }
    }

    fn reset(&mut self) {
        self.lines.rst.set_low();
        self.delay.delay_millis(RESET_LOW_MS);
        self.lines.rst.set_high();
        self.delay.delay_millis(RESET_SETTLE_MS);
    }

    fn pass(&mut self) -> ProbePass {
        self.reset();
        let id = self.read_register(CMD_READ_ID);
        self.delay.delay_millis(BUSY_SETTLE_MS);
        let busy_high = self.lines.busy.is_high();
        let status = (id[0] != SSD2677_ID).then(|| {
            let [status] = self.read_register(CMD_READ_STATUS);
            status
        });
        ProbePass {
            id,
            busy_high,
            status,
        }
    }

    fn read_register<const N: usize>(&mut self, command: u8) -> [u8; N] {
        self.lines.sda.set_output_enable(true);
        self.lines.dc.set_low();
        self.lines.cs.set_low();
        self.clock_delay();
        self.write_byte(command);

        self.lines.dc.set_high();
        self.lines.sda.set_output_enable(false);
        self.clock_delay();
        let reply = core::array::from_fn(|_| self.read_byte());
        self.lines.cs.set_high();
        reply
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
