//! ST LSM6DS3TR-C motion sensor. The reTerminal Sticky has one on a supply that
//! stays on in deep sleep, and nothing uses it, so this turns it off and lets go of
//! its interrupt line.
//!
//! Registers are from ST's LSM6DS3TR-C datasheet.

use embedded_hal_async::i2c::I2c;

/// 7-bit I2C address with the address pin low, as on the Sticky.
pub const DEFAULT_ADDR: u8 = 0x6A;

/// What drives INT1. The routes in [`REG_CTRL4_C`], [`REG_MASTER_CONFIG`] and
/// [`REG_MD1_CFG`] add to it.
const REG_INT1_CTRL: u8 = 0x0D;
const REG_WHO_AM_I: u8 = 0x0F;
/// Accelerometer rate and range. A rate of 0 turns that half off.
const REG_CTRL1_XL: u8 = 0x10;
/// The same for the gyroscope.
const REG_CTRL2_G: u8 = 0x11;
/// Bus options and the polarity and drive of the interrupt pins.
const REG_CTRL3_C: u8 = 0x12;
/// Can send the sources of INT2 to INT1 too. Everything in it is off by default.
const REG_CTRL4_C: u8 = 0x13;
/// Sensor hub, which has its own route to INT1. Also off by default.
const REG_MASTER_CONFIG: u8 = 0x1A;
const REG_MD1_CFG: u8 = 0x5E;

const WHO_AM_I: u8 = 0x6A;
const RATE_MASK: u8 = 0xF0;
const POWER_DOWN: u8 = 0x00;
const NO_SOURCE: u8 = 0x00;
/// `H_LACTIVE` and `PP_OD`: the interrupt pins are active low and open drain.
const INT_RELEASED: u8 = 0x30;
/// `BOOT` and `SW_RESET`, which start something when written as 1.
const CTRL3_COMMANDS: u8 = 0x81;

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
    pub ctrl3_c: u8,
}

impl Found {
    pub const fn was_running(self) -> bool {
        (self.ctrl1_xl | self.ctrl2_g) & RATE_MASK != 0
    }
}

/// Turns off the accelerometer and the gyroscope, and releases INT1.
///
/// INT1 rests at ground by default, also with both halves off. A pull-up on the
/// line then draws current for as long as the sensor has power.
pub async fn power_down<I: I2c>(i2c: &mut I, addr: u8) -> Result<Found, Error<I::Error>> {
    let part = read(i2c, addr, REG_WHO_AM_I).await?;
    if part != WHO_AM_I {
        return Err(Error::WrongPart(part));
    }
    let found = Found {
        ctrl1_xl: read(i2c, addr, REG_CTRL1_XL).await?,
        ctrl2_g: read(i2c, addr, REG_CTRL2_G).await?,
        ctrl3_c: read(i2c, addr, REG_CTRL3_C).await?,
    };
    // The sources go before the polarity. One that is still active would pull an
    // active-low pin to ground.
    for (reg, value) in [
        (REG_CTRL1_XL, POWER_DOWN),
        (REG_CTRL2_G, POWER_DOWN),
        (REG_INT1_CTRL, NO_SOURCE),
        (REG_CTRL4_C, NO_SOURCE),
        (REG_MASTER_CONFIG, NO_SOURCE),
        (REG_MD1_CFG, NO_SOURCE),
        (REG_CTRL3_C, found.ctrl3_c & !CTRL3_COMMANDS | INT_RELEASED),
    ] {
        i2c.write(addr, &[reg, value]).await.map_err(Error::Bus)?;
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

    fn writes(reg: u8, value: u8, result: Result<(), MockI2cError>) -> I2cExpectation {
        I2cExpectation::Write {
            addr: DEFAULT_ADDR,
            data: vec![reg, value],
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
                reads(0x12, 0x04),
                writes(0x10, 0x00, Ok(())),
                writes(0x11, 0x00, Ok(())),
                writes(0x0D, 0x00, Ok(())),
                writes(0x13, 0x00, Ok(())),
                writes(0x1A, 0x00, Ok(())),
                writes(0x5E, 0x00, Ok(())),
                writes(0x12, 0x34, Ok(())),
            ]);
            let found = block_on(power_down(&mut i2c, DEFAULT_ADDR)).unwrap();
            i2c.assert_exhausted();
            assert_eq!(
                found,
                Found {
                    ctrl1_xl,
                    ctrl2_g,
                    ctrl3_c: 0x04
                }
            );
            assert_eq!(found.was_running(), running);
        }
    }

    #[test]
    fn releasing_the_interrupt_keeps_the_bus_options() {
        for (before, after) in [
            (0x04, 0x34),
            // Block update, which stock firmware may have set.
            (0x44, 0x74),
            // A second boot changes nothing.
            (0x34, 0x34),
            // The write clears BOOT and SW_RESET, so it starts neither.
            (0x85, 0x34),
        ] {
            let mut i2c = ScriptedI2c::new([
                reads(0x0F, 0x6A),
                reads(0x10, 0x00),
                reads(0x11, 0x00),
                reads(0x12, before),
                writes(0x10, 0x00, Ok(())),
                writes(0x11, 0x00, Ok(())),
                writes(0x0D, 0x00, Ok(())),
                writes(0x13, 0x00, Ok(())),
                writes(0x1A, 0x00, Ok(())),
                writes(0x5E, 0x00, Ok(())),
                writes(0x12, after, Ok(())),
            ]);
            block_on(power_down(&mut i2c, DEFAULT_ADDR)).unwrap();
            i2c.assert_exhausted();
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
            reads(0x12, 0x04),
            writes(0x10, 0x00, Ok(())),
            writes(0x11, 0x00, Err(bus)),
        ]);
        assert_eq!(
            block_on(power_down(&mut i2c, DEFAULT_ADDR)),
            Err(Error::Bus(bus))
        );
        i2c.assert_exhausted();
    }
}
