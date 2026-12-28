//! ST LSM6DS3TR-C motion sensor. The reTerminal Sticky has one on a supply that
//! stays on in deep sleep, and nothing uses it, so this only turns it off.
//!
//! Registers are from ST's LSM6DS3TR-C datasheet.

use embedded_hal_async::i2c::I2c;

/// 7-bit I2C address with the address pin low, as on the Sticky.
pub const DEFAULT_ADDR: u8 = 0x6A;

const REG_WHO_AM_I: u8 = 0x0F;
/// Accelerometer rate and range. A rate of 0 turns that half off.
const REG_CTRL1_XL: u8 = 0x10;
/// The same for the gyroscope.
const REG_CTRL2_G: u8 = 0x11;

const WHO_AM_I: u8 = 0x6A;
const RATE_MASK: u8 = 0xF0;
const POWER_DOWN: u8 = 0x00;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error<E> {
    /// The bus failed, or the sensor did not answer.
    Bus(E),
    /// Another part answered with this identity.
    WrongPart(u8),
}

/// What the sensor was doing before [`power_down`]. Only a loss of power resets
/// it, so firmware that ran earlier can have left it on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub ctrl1_xl: u8,
    pub ctrl2_g: u8,
}

impl Found {
    pub const fn was_running(self) -> bool {
        (self.ctrl1_xl | self.ctrl2_g) & RATE_MASK != 0
    }
}

/// Turns off the accelerometer and the gyroscope.
pub async fn power_down<I: I2c>(i2c: &mut I, addr: u8) -> Result<Found, Error<I::Error>> {
    let part = read(i2c, addr, REG_WHO_AM_I).await?;
    if part != WHO_AM_I {
        return Err(Error::WrongPart(part));
    }
    let found = Found {
        ctrl1_xl: read(i2c, addr, REG_CTRL1_XL).await?,
        ctrl2_g: read(i2c, addr, REG_CTRL2_G).await?,
    };
    for reg in [REG_CTRL1_XL, REG_CTRL2_G] {
        i2c.write(addr, &[reg, POWER_DOWN])
            .await
            .map_err(Error::Bus)?;
    }
    Ok(found)
}

async fn read<I: I2c>(i2c: &mut I, addr: u8, reg: u8) -> Result<u8, Error<I::Error>> {
    let mut value = [0];
    i2c.write_read(addr, &[reg], &mut value)
        .await
        .map_err(Error::Bus)?;
    Ok(value[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{block_on, I2cExpectation, MockI2cError, ScriptedI2c};
    use embedded_hal_async::i2c::ErrorKind;
    use std::vec;

    fn reads(reg: u8, value: u8) -> I2cExpectation {
        I2cExpectation::WriteRead {
            addr: DEFAULT_ADDR,
            write: vec![reg],
            read: Ok(vec![value]),
        }
    }

    fn writes(reg: u8, result: Result<(), MockI2cError>) -> I2cExpectation {
        I2cExpectation::Write {
            addr: DEFAULT_ADDR,
            data: vec![reg, 0x00],
            result,
        }
    }

    #[test]
    fn a_running_sensor_is_reported_and_turned_off() {
        for (ctrl1_xl, ctrl2_g, running) in [
            (0x40, 0x40, true),
            (0x40, 0x00, true),
            (0x00, 0x40, true),
            (0x00, 0x00, false),
            // A range without a rate is still off.
            (0x0C, 0x0C, false),
        ] {
            let mut i2c = ScriptedI2c::new([
                reads(0x0F, 0x6A),
                reads(0x10, ctrl1_xl),
                reads(0x11, ctrl2_g),
                writes(0x10, Ok(())),
                writes(0x11, Ok(())),
            ]);
            let found = block_on(power_down(&mut i2c, DEFAULT_ADDR)).unwrap();
            i2c.assert_exhausted();
            assert_eq!(found, Found { ctrl1_xl, ctrl2_g });
            assert_eq!(found.was_running(), running);
        }
    }

    #[test]
    fn another_part_is_left_alone() {
        let mut i2c = ScriptedI2c::new([reads(0x0F, 0x05)]);
        assert_eq!(
            block_on(power_down(&mut i2c, DEFAULT_ADDR)),
            Err(Error::WrongPart(0x05))
        );
        i2c.assert_exhausted();
    }

    #[test]
    fn a_failed_write_is_not_a_success() {
        let bus = MockI2cError(ErrorKind::Bus);
        let mut i2c = ScriptedI2c::new([
            reads(0x0F, 0x6A),
            reads(0x10, 0x40),
            reads(0x11, 0x40),
            writes(0x10, Ok(())),
            writes(0x11, Err(bus)),
        ]);
        assert_eq!(
            block_on(power_down(&mut i2c, DEFAULT_ADDR)),
            Err(Error::Bus(bus))
        );
        i2c.assert_exhausted();
    }
}
