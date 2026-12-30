//! Which controller the panel has, read before SPI claims the bus.
//!
//! Until [`sticky::identify`] names one, this sends the two read commands and
//! nothing else, since a wrong command can mark the glass. A named SSD1677 is
//! then asked for its temperature, which draws nothing.

use display::epd::ssd1677;
use display::epd::sticky::{self, Probe, ProbeReading, ProbeRefusal, StickyController};
use embassy_time::{block_for, Duration, Instant};
use esp_hal::delay::Delay;
use esp_hal::gpio::{Flex, InputConfig, OutputConfig, Pull};

/// Half a bit period at about 500 kHz.
const CLOCK_HALF_PERIOD_US: u32 = 1;
const _: () = assert!(500_000 / CLOCK_HALF_PERIOD_US <= sticky::PROBE_READ_MAX_HZ);
/// Longest wait for a command that draws nothing.
const BUSY_LIMIT: Duration = Duration::from_millis(100);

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
    passes: [ProbeReading; 2],
    pub controller: Result<StickyController, ProbeRefusal>,
    /// Why an earlier pair of passes named no controller.
    first_refusal: Option<ProbeRefusal>,
    /// The temperature register of an SSD1677, unless it did not settle.
    temperature: Option<[u8; 2]>,
}

impl PanelId {
    /// The panel's own temperature, in whole degrees C.
    pub fn temperature_c(&self) -> Option<i8> {
        self.temperature.and_then(sticky::ssd1677_temperature_c)
    }

    /// Whether the running image may mark its slot valid. It may not while
    /// nobody can see what the image does.
    pub const fn may_mark_slot_valid(&self) -> bool {
        sticky::may_mark_slot_valid(self.controller)
    }

    /// The controller, or why the probe named none.
    const fn verdict(&self) -> &'static str {
        match self.controller {
            Ok(controller) => controller.as_str(),
            Err(refusal) => refusal.as_str(),
        }
    }

    pub fn log(&self) {
        if let Some(refusal) = self.first_refusal {
            esp_println::println!("s3-boot: panel probe ran again after {}", refusal.as_str());
        }
        for (index, pass) in self.passes.iter().enumerate() {
            esp_println::println!(
                "s3-boot: panel probe pass={} id_0x70={:02X?} busy_high={} status_0x2f={:02X?}",
                index + 1,
                pass.id,
                pass.busy_high,
                pass.status,
            );
        }
        esp_println::println!(
            "s3-boot: panel identified={} verdict={} temperature_raw={:02X?} celsius={:?}",
            self.controller.is_ok(),
            self.verdict(),
            self.temperature,
            self.temperature_c(),
        );
    }

    /// The controller part of `READER/PROBE.TXT`.
    pub fn write_report(&self, out: &mut impl core::fmt::Write) {
        let _ = writeln!(out, "controller: {}", self.verdict());
        if let Some(refusal) = self.first_refusal {
            let _ = writeln!(out, "first try: {}", refusal.as_str());
        }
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
        let _ = writeln!(out, "panel temperature: {:?} C", self.temperature_c());
    }
}

/// Identify the controller. The lines come back as they must be for SPI to take
/// over: inputs, with CS pulled up and reset still driven high.
pub fn read(lines: PanelLines<'_>) -> PanelId {
    let mut bus = IdBus {
        lines,
        delay: Delay::new(),
    };
    bus.configure();
    let Probe {
        passes,
        controller,
        first_refusal,
    } = sticky::probe(|| bus.pass());
    let temperature = match controller {
        Ok(StickyController::Ssd1677) => bus.ssd1677_temperature(),
        Ok(StickyController::Ssd2677) | Err(_) => None,
    };
    PanelId {
        passes,
        controller,
        first_refusal,
        temperature,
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
        block_for(Duration::from_millis(sticky::PROBE_RESET_LOW_MS));
        self.lines.rst.set_high();
        block_for(Duration::from_millis(sticky::PROBE_RESET_SETTLE_MS));
    }

    fn pass(&mut self) -> ProbeReading {
        self.reset();
        let id = self.read_register(sticky::CMD_READ_ID);
        block_for(Duration::from_millis(sticky::PROBE_BUSY_SETTLE_MS));
        let busy_high = self.lines.busy.is_high();
        let status = sticky::needs_status(id).then(|| {
            let [status] = self.read_register(sticky::CMD_READ_STATUS);
            status
        });
        ProbeReading {
            id,
            busy_high,
            status,
        }
    }

    /// Have an SSD1677 load its own sensor's reading, and read it back.
    fn ssd1677_temperature(&mut self) -> Option<[u8; 2]> {
        self.reset();
        self.write_register(ssd1677::CMD_SW_RESET, None);
        self.wait_busy_low()?;
        // This selects the internal sensor.
        self.write_register(ssd1677::CMD_TEMP_SENSOR, Some(0x80));
        self.write_register(
            ssd1677::CMD_DISPLAY_UPDATE_CTRL2,
            Some(ssd1677::UPDATE_SEQUENCE_LOAD_TEMP),
        );
        self.write_register(ssd1677::CMD_MASTER_ACTIVATION, None);
        self.wait_busy_low()?;
        let temperature = self.read_register(ssd1677::CMD_READ_TEMPERATURE);
        #[cfg(feature = "bench-selftest")]
        if super::gray_bench::selected() {
            self.log_factory_waveforms();
        }
        Some(temperature)
    }

    /// Have the controller load each of its own waveforms, and log what its
    /// registers then hold. Neither sequence drives the glass.
    #[cfg(feature = "bench-selftest")]
    fn log_factory_waveforms(&mut self) {
        // Clock on, load the temperature, load the waveform, clock off.
        for (name, sequence) in [("full", 0xB1), ("fast", 0xB9)] {
            self.write_register(ssd1677::CMD_DISPLAY_UPDATE_CTRL2, Some(sequence));
            self.write_register(ssd1677::CMD_MASTER_ACTIVATION, None);
            let settled = self.wait_busy_low().is_some();
            // 0x33 reads the waveform register back. No datasheet lists it, but
            // an X4 answers it. 0x2D is "OTP Register Read for Display Option".
            let waveform: [u8; 112] = self.read_register(0x33);
            let option: [u8; 11] = self.read_register(0x2D);
            esp_println::println!(
                "bench: gray factory={} settled={} option_0x2d={:02X?}",
                name,
                settled,
                option
            );
            for (index, bytes) in waveform.chunks(16).enumerate() {
                esp_println::println!(
                    "bench: gray factory={} at={} {:02X?}",
                    name,
                    index * 16,
                    bytes
                );
            }
        }
    }

    /// Wait for an SSD1677 to finish, which it shows by dropping `BUSY`. The
    /// driver gives `BUSY` the same time to rise before it trusts a low level.
    fn wait_busy_low(&self) -> Option<()> {
        block_for(Duration::from_millis(
            StickyController::Ssd1677.busy_grace_ms(),
        ));
        let start = Instant::now();
        while self.lines.busy.is_high() {
            if start.elapsed() > BUSY_LIMIT {
                return None;
            }
        }
        Some(())
    }

    fn write_register(&mut self, command: u8, data: Option<u8>) {
        self.lines.sda.set_output_enable(true);
        self.lines.dc.set_low();
        self.lines.cs.set_low();
        self.clock_delay();
        self.write_byte(command);
        self.lines.dc.set_high();
        if let Some(data) = data {
            self.write_byte(data);
        }
        self.clock_delay();
        self.lines.cs.set_high();
        self.clock_delay();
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
