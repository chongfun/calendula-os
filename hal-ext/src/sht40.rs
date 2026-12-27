//! Sensirion SHT40 temperature and humidity sensor, used on the reTerminal
//! Sticky to pick the panel's temperature-dependent waveform.
//!
//! Generic over any async `I2c` bus and `DelayNs` timer so it remains
//! MCU-neutral and host-testable. Commands, timing and conversion are from
//! Sensirion's SHT4x datasheet.

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Default 7-bit I2C address of the SHT40.
pub const DEFAULT_ADDR: u8 = 0x44;

const CMD_MEASURE_HIGH_PRECISION: u8 = 0xFD;

/// A high-precision measurement takes at most 8.3 ms. The sensor does not
/// acknowledge a read before it is done.
const MEASURE_DELAY_MS: u32 = 10;

/// The sensor's specified range, in hundredths of a degree C. The raw word
/// can encode -45 C to 130 C.
const MIN_CENTI_C: i16 = -4_000;
const MAX_CENTI_C: i16 = 12_500;

/// Why a measurement gave no temperature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    /// The bus failed, or the sensor did not answer.
    Bus(E),
    /// A word did not match its checksum.
    Crc,
    /// The temperature, in hundredths of a degree C, is one the sensor cannot
    /// measure.
    OutOfRange(i16),
}

/// Sensirion's CRC-8 over one data word (polynomial `0x31`, initial `0xFF`).
const fn crc8(word: [u8; 2]) -> u8 {
    let mut crc = 0xFF ^ word[0];
    let mut bit = 0;
    while bit < 16 {
        if bit == 8 {
            crc ^= word[1];
        }
        crc = if crc & 0x80 != 0 {
            (crc << 1) ^ 0x31
        } else {
            crc << 1
        };
        bit += 1;
    }
    crc
}

/// Converts a raw temperature word into hundredths of a degree C, rounded to
/// nearest: `-45 + 175 * raw / 65535`.
pub const fn decode_centi_c(raw: u16) -> i16 {
    let span = (raw as u32 * 17_500 + 32_767) / 65_535;
    // `span` is at most 17,500, so both terms fit.
    span as i16 - 4_500
}

/// Async driver for the SHT40.
pub struct Sht40<I> {
    i2c: I,
    addr: u8,
}

impl<I> Sht40<I> {
    /// Creates a driver targeting [`DEFAULT_ADDR`].
    pub const fn new(i2c: I) -> Self {
        Self::with_addr(i2c, DEFAULT_ADDR)
    }

    /// Creates a driver targeting a custom 7-bit I2C address.
    pub const fn with_addr(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }
}

impl<I: I2c> Sht40<I> {
    /// Measures once and returns the temperature in hundredths of a degree C.
    /// Takes about 10 ms, with the bus idle between the command and the read.
    ///
    /// The humidity word is checked but not returned.
    pub async fn read_centi_c<D: DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<i16, Error<I::Error>> {
        self.i2c
            .write(self.addr, &[CMD_MEASURE_HIGH_PRECISION])
            .await
            .map_err(Error::Bus)?;
        delay.delay_ms(MEASURE_DELAY_MS).await;

        let mut frame = [0u8; 6];
        self.i2c
            .read(self.addr, &mut frame)
            .await
            .map_err(Error::Bus)?;
        let [t_hi, t_lo, t_crc, rh_hi, rh_lo, rh_crc] = frame;
        if crc8([t_hi, t_lo]) != t_crc || crc8([rh_hi, rh_lo]) != rh_crc {
            return Err(Error::Crc);
        }

        let centi_c = decode_centi_c(u16::from_be_bytes([t_hi, t_lo]));
        if !(MIN_CENTI_C..=MAX_CENTI_C).contains(&centi_c) {
            return Err(Error::OutOfRange(centi_c));
        }
        Ok(centi_c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        block_on, I2cExpectation, MockDelay, MockI2cError, ScriptedI2c, Timeline, TimelineEvent,
    };
    use embedded_hal_async::i2c::{ErrorKind, NoAcknowledgeSource};
    use std::vec;
    use std::vec::Vec;

    /// The datasheet's checksum example: `0xBEEF` has CRC `0x92`.
    const DATASHEET_WORD: [u8; 3] = [0xBE, 0xEF, 0x92];

    fn command_exp(addr: u8) -> I2cExpectation {
        I2cExpectation::Write {
            addr,
            data: vec![0xFD],
            result: Ok(()),
        }
    }

    fn frame(temperature: [u8; 3], humidity: [u8; 3]) -> Vec<u8> {
        [temperature, humidity].concat()
    }

    fn with_crc(raw: u16) -> [u8; 3] {
        let [hi, lo] = raw.to_be_bytes();
        [hi, lo, crc8([hi, lo])]
    }

    fn measure(read: Result<Vec<u8>, MockI2cError>) -> Result<i16, Error<MockI2cError>> {
        let mut sensor = Sht40::new(ScriptedI2c::new([
            command_exp(0x44),
            I2cExpectation::Read { addr: 0x44, read },
        ]));
        let result = block_on(sensor.read_centi_c(&mut MockDelay::new()));
        sensor.i2c.assert_exhausted();
        result
    }

    #[test]
    fn crc_matches_known_words() {
        assert_eq!(crc8([0xBE, 0xEF]), 0x92);
        // A bus held low reads as zeros, which must not pass.
        assert_eq!(crc8([0x00, 0x00]), 0x81);
        assert_eq!(crc8([0xFF, 0xFF]), 0xAC);
    }

    #[test]
    fn conversion_follows_the_datasheet_formula() {
        assert_eq!(decode_centi_c(0), -4_500);
        assert_eq!(decode_centi_c(u16::MAX), 13_000);
        // -45 + 175 * 0x6666 / 65535 is exactly 25 C.
        assert_eq!(decode_centi_c(0x6666), 2_500);
        // 85.523 C.
        assert_eq!(decode_centi_c(0xBEEF), 8_552);
        // The two words either side of zero, about -0.002 C and 0.0004 C.
        assert_eq!(decode_centi_c(16_851), 0);
        assert_eq!(decode_centi_c(16_852), 0);
        for raw in 0..=u16::MAX {
            let exact = -4_500.0 + 17_500.0 * f64::from(raw) / 65_535.0;
            let error = f64::from(decode_centi_c(raw)) - exact;
            assert!(error.abs() <= 0.500_001, "raw {raw}: off by {error}");
        }
    }

    #[test]
    fn reads_the_datasheet_word_after_the_measurement_delay() {
        let timeline = Timeline::new();
        let mut sensor = Sht40::new(ScriptedI2c::with_timeline(
            [
                command_exp(0x44),
                I2cExpectation::Read {
                    addr: 0x44,
                    read: Ok(frame(DATASHEET_WORD, DATASHEET_WORD)),
                },
            ],
            timeline.clone(),
        ));
        let mut delay = MockDelay::with_timeline(timeline.clone());

        assert_eq!(block_on(sensor.read_centi_c(&mut delay)), Ok(8_552));

        sensor.i2c.assert_exhausted();
        assert_eq!(
            timeline.snapshot(),
            vec![
                TimelineEvent::Write {
                    addr: 0x44,
                    data: vec![0xFD],
                },
                TimelineEvent::DelayMs(10),
                TimelineEvent::Read { addr: 0x44 },
            ]
        );
    }

    #[test]
    fn a_bad_checksum_on_either_word_is_refused() {
        let good = with_crc(0x6666);
        assert_eq!(measure(Ok(frame(good, good))), Ok(2_500));
        for byte in 0..6 {
            for bit in 0..8 {
                let mut corrupt = frame(good, good);
                corrupt[byte] ^= 1 << bit;
                assert_eq!(
                    measure(Ok(corrupt)),
                    Err(Error::Crc),
                    "byte {byte} bit {bit}"
                );
            }
        }
        assert_eq!(measure(Ok(vec![0x00; 6])), Err(Error::Crc));
        assert_eq!(measure(Ok(vec![0xFF; 6])), Err(Error::Crc));
    }

    #[test]
    fn temperatures_outside_the_sensor_range_are_refused() {
        let measure_raw = |raw| measure(Ok(frame(with_crc(raw), DATASHEET_WORD)));

        assert_eq!(measure_raw(0), Err(Error::OutOfRange(-4_500)));
        assert_eq!(measure_raw(1_870), Err(Error::OutOfRange(-4_001)));
        assert_eq!(measure_raw(1_871), Ok(-4_000));
        assert_eq!(measure_raw(63_664), Ok(12_500));
        assert_eq!(measure_raw(63_665), Err(Error::OutOfRange(12_501)));
        assert_eq!(measure_raw(u16::MAX), Err(Error::OutOfRange(13_000)));
    }

    #[test]
    fn bus_errors_are_passed_on() {
        let nack = MockI2cError(ErrorKind::NoAcknowledge(NoAcknowledgeSource::Address));

        // An absent sensor stops at the command, with no wait and no read.
        let mut sensor = Sht40::with_addr(
            ScriptedI2c::new([I2cExpectation::Write {
                addr: 0x45,
                data: vec![0xFD],
                result: Err(nack),
            }]),
            0x45,
        );
        let mut delay = MockDelay::new();
        assert_eq!(
            block_on(sensor.read_centi_c(&mut delay)),
            Err(Error::Bus(nack))
        );
        assert!(delay.delays_ms.is_empty());
        sensor.i2c.assert_exhausted();

        let bus = MockI2cError(ErrorKind::Bus);
        assert_eq!(measure(Err(bus)), Err(Error::Bus(bus)));
    }
}
