//! TI BQ27220 battery fuel gauge — the Xteink X3's charge source.
//!
//! The X4 reads battery voltage off an ADC divider; the X3 has no such
//! divider and instead carries this I2C gauge, which reports state-of-charge
//! directly (no voltage-to-percent curve to guess at) plus voltage, a
//! signed current whose sign tells charging from discharging, and the
//! charge counters a draw measurement reads.
//!
//! Generic over any async I2C bus so it stays host-testable and free of
//! esp-hal types. Standard-command reads only (write the 1-byte register,
//! read the little-endian u16); the gauge answers these without unsealing.

use embedded_hal_async::i2c::I2c;

/// 7-bit I2C address of the gauge.
pub const ADDRESS: u8 = 0x55;

// Standard commands, each a little-endian u16. Addresses and units are
// from Table 2-1 of TI's BQ27220 Technical Reference Manual (SLUUBD4A),
// where every one of these reads in SEALED mode.
const REG_VOLTAGE: u8 = 0x08;
const REG_REMAINING_CAPACITY: u8 = 0x10;
const REG_FULL_CHARGE_CAPACITY: u8 = 0x12;
// AverageCurrent(). The instantaneous Current() is 0x0C.
const REG_AVERAGE_CURRENT: u8 = 0x14;
const REG_RAW_COULOMB_COUNT: u8 = 0x22;
const REG_STATE_OF_CHARGE: u8 = 0x2C;

/// The gauge's charge counters in mAh, read together so a draw measurement
/// can take one at each end of a window. Charge inside the gauge's CC
/// Deadband (about 5 uV across the sense resistor by default) reaches
/// neither counter, so a draw of tens of uA may not register at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChargeCounters {
    /// RemainingCapacity(): rises on charge up to `full_charge_mah`, falls
    /// on discharge and on the gauge's modeled self-discharge.
    pub remaining_mah: u16,
    /// FullChargeCapacity(): the learned capacity. The state of charge is
    /// `remaining_mah` over this, rounded up to a whole percent.
    pub full_charge_mah: u16,
    /// RawCoulombCount(): charge taken out since the last full charge.
    /// Rises on discharge, falls on charge, and clears at full charge.
    pub raw_coulomb_mah: u16,
}

pub struct Bq27220<I2C> {
    i2c: I2C,
}

impl<I2C: I2c> Bq27220<I2C> {
    pub fn new(i2c: I2C) -> Self {
        Self { i2c }
    }

    async fn read_u16(&mut self, reg: u8) -> Result<u16, I2C::Error> {
        let mut buf = [0u8; 2];
        self.i2c.write_read(ADDRESS, &[reg], &mut buf).await?;
        Ok(u16::from_le_bytes(buf))
    }

    /// Battery terminal voltage in millivolts.
    pub async fn voltage_mv(&mut self) -> Result<u16, I2C::Error> {
        self.read_u16(REG_VOLTAGE).await
    }

    /// State of charge in percent, clamped to 0..=100.
    pub async fn state_of_charge(&mut self) -> Result<u8, I2C::Error> {
        Ok(self.read_u16(REG_STATE_OF_CHARGE).await?.min(100) as u8)
    }

    /// Average current in mA, positive into the battery. The gauge filters
    /// it with a time constant of about 14.5 s, and it reads 0 while the
    /// current stays inside the gauge's Deadband (5 mA by default).
    pub async fn average_current_ma(&mut self) -> Result<i16, I2C::Error> {
        Ok(self.read_u16(REG_AVERAGE_CURRENT).await? as i16)
    }

    /// Whether the pack is charging: the average current flows into it.
    pub async fn charging(&mut self) -> Result<bool, I2C::Error> {
        Ok(self.average_current_ma().await? > 0)
    }

    /// The three [`ChargeCounters`] registers, one write_read each.
    pub async fn charge_counters(&mut self) -> Result<ChargeCounters, I2C::Error> {
        Ok(ChargeCounters {
            remaining_mah: self.read_u16(REG_REMAINING_CAPACITY).await?,
            full_charge_mah: self.read_u16(REG_FULL_CHARGE_CAPACITY).await?,
            raw_coulomb_mah: self.read_u16(REG_RAW_COULOMB_COUNT).await?,
        })
    }

    /// One round trip that returns the pair the input task needs: voltage
    /// (mV) and state of charge (percent).
    pub async fn read(&mut self) -> Result<(u16, u8), I2C::Error> {
        let mv = self.voltage_mv().await?;
        let soc = self.state_of_charge().await?;
        Ok((mv, soc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{block_on, I2cExpectation, MockI2cError, ScriptedI2c};
    use embedded_hal_async::i2c::ErrorKind;
    use std::vec;

    fn read_exp(reg: u8, value: u16) -> I2cExpectation {
        I2cExpectation::WriteRead {
            addr: ADDRESS,
            write: vec![reg],
            read: Ok(value.to_le_bytes().to_vec()),
        }
    }

    #[test]
    fn charge_counters_read_rm_fcc_and_raw_coulomb_count() {
        let mut gauge = Bq27220::new(ScriptedI2c::new([
            read_exp(0x10, 1234),
            read_exp(0x12, 1500),
            read_exp(0x22, 266),
        ]));

        let counters = block_on(gauge.charge_counters()).unwrap();

        assert_eq!(
            counters,
            ChargeCounters {
                remaining_mah: 1234,
                full_charge_mah: 1500,
                raw_coulomb_mah: 266,
            }
        );
        gauge.i2c.assert_exhausted();
    }

    #[test]
    fn charge_counters_stop_at_the_first_bus_error() {
        let mut gauge = Bq27220::new(ScriptedI2c::new([
            read_exp(0x10, 1234),
            I2cExpectation::WriteRead {
                addr: ADDRESS,
                write: vec![0x12],
                read: Err(MockI2cError(ErrorKind::Bus)),
            },
        ]));

        let result = block_on(gauge.charge_counters());

        assert_eq!(result, Err(MockI2cError(ErrorKind::Bus)));
        gauge.i2c.assert_exhausted();
    }

    #[test]
    fn average_current_is_signed_and_sets_charging() {
        // 0xFFF4 is -12 mA, a discharge.
        let mut gauge = Bq27220::new(ScriptedI2c::new([
            read_exp(0x14, 0xFFF4),
            read_exp(0x14, 0xFFF4),
            read_exp(0x14, 350),
            read_exp(0x14, 0),
        ]));

        assert_eq!(block_on(gauge.average_current_ma()), Ok(-12));
        assert_eq!(block_on(gauge.charging()), Ok(false));
        assert_eq!(block_on(gauge.charging()), Ok(true));
        assert_eq!(block_on(gauge.charging()), Ok(false));
        gauge.i2c.assert_exhausted();
    }

    #[test]
    fn read_takes_voltage_then_clamped_state_of_charge() {
        let mut gauge = Bq27220::new(ScriptedI2c::new([
            read_exp(0x08, 4012),
            read_exp(0x2C, 101),
        ]));

        assert_eq!(block_on(gauge.read()), Ok((4012, 100)));
        gauge.i2c.assert_exhausted();
    }
}
