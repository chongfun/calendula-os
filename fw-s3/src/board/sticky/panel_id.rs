//! What tells the panel's controller apart, read before SPI claims the bus. A
//! Sticky carries an SSD2677, known to answer `0x70` with `07 01 01`, or an
//! SSD1677. This reports what it reads and names neither. It sends the two read
//! commands and no other, since a wrong one can mark the glass.

use display::epd::sticky::{
    needs_status, ProbeReading, CMD_READ_ID, CMD_READ_STATUS, PROBE_BUSY_SETTLE_MS,
    PROBE_READ_MAX_HZ, PROBE_RESET_LOW_MS, PROBE_RESET_SETTLE_MS,
};
use embassy_time::{block_for, Duration};
use esp_hal::delay::Delay;
use esp_hal::gpio::{Flex, InputConfig, OutputConfig, Pull};

/// Half a bit period at about 500 kHz.
const CLOCK_HALF_PERIOD_US: u32 = 1;
const _: () = assert!(500_000 / CLOCK_HALF_PERIOD_US <= PROBE_READ_MAX_HZ);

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

#[derive(Clone, Copy, Debug)]
pub struct PanelId {
    pub passes: [ProbeReading; 2],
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
        block_for(Duration::from_millis(PROBE_RESET_LOW_MS));
        self.lines.rst.set_high();
        block_for(Duration::from_millis(PROBE_RESET_SETTLE_MS));
    }

    fn pass(&mut self) -> ProbeReading {
        self.reset();
        let id = self.read_register(CMD_READ_ID);
        block_for(Duration::from_millis(PROBE_BUSY_SETTLE_MS));
        let busy_high = self.lines.busy.is_high();
        let status = needs_status(id).then(|| {
            let [status] = self.read_register(CMD_READ_STATUS);
            status
        });
        ProbeReading {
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
