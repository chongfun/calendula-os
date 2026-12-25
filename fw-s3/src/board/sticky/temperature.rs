//! The two temperatures a Sticky offers its waveforms: the SHT40 on the sensor
//! bus, which the input task reads, and the SSD1677's own sensor, read at boot.
//!
//! An SSD1677 loads its own reading in every refresh, as in Seeed's firmware, so
//! there the SHT40 is only logged beside it. An SSD2677 takes its waveform code
//! from the SHT40.

use core::sync::atomic::Ordering;

use display::epd::sticky::whole_degrees_c;
use hal_ext::sht40::{Error, Sht40};
use portable_atomic::{AtomicI16, AtomicI8};

const UNKNOWN: i16 = i16::MIN;
const PANEL_UNKNOWN: i8 = i8::MIN;

static SHT40_CENTI_C: AtomicI16 = AtomicI16::new(UNKNOWN);
static PANEL_C: AtomicI8 = AtomicI8::new(PANEL_UNKNOWN);

/// The last SHT40 reading, in hundredths of a degree C. `None` before the first
/// one, and after one that failed.
pub fn sht40_centi_c() -> Option<i16> {
    Some(SHT40_CENTI_C.load(Ordering::Relaxed)).filter(|&reading| reading != UNKNOWN)
}

/// [`sht40_centi_c`] in whole degrees.
pub fn sht40_c() -> Option<i8> {
    sht40_centi_c().map(whole_degrees_c)
}

/// What an SSD1677's own sensor read at boot, in whole degrees C.
pub fn panel_at_boot_c() -> Option<i8> {
    Some(PANEL_C.load(Ordering::Relaxed)).filter(|&reading| reading != PANEL_UNKNOWN)
}

pub fn record_panel(reading: Option<i8>) {
    PANEL_C.store(reading.unwrap_or(PANEL_UNKNOWN), Ordering::Relaxed);
}

/// Take a reading and keep it for [`sht40_centi_c`]. This holds the sensor bus
/// for about 10 ms. After a failure, refreshes go on without a temperature.
pub async fn read_sht40<I: embedded_hal_async::i2c::I2c>(i2c: I) -> Result<i16, Error<I::Error>> {
    let reading = Sht40::new(i2c).read_centi_c(&mut embassy_time::Delay).await;
    let stored = *reading.as_ref().unwrap_or(&UNKNOWN);
    SHT40_CENTI_C.store(stored, Ordering::Relaxed);
    reading
}
