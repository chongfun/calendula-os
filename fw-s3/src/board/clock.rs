//! The board's clock chip, a BM8563 or the PCF8563 it copies, polled by the
//! input task because that task owns the I2C bus.

use esp_hal::i2c::master::I2c;
use esp_hal::Async;
use hal_ext::bm8563::{Bm8563, RtcDateTime, DEFAULT_ADDR};

/// About a second of input polls. The reader sees minutes, so a reading
/// this fresh turns the minute over within a second of the chip.
const CLOCK_POLL_TICKS: u16 = 67;

/// The date a clock with no valid time starts counting from. Nothing shows
/// it. The chip needs one to accept a time.
const RTC_DATE_WHEN_UNSET: RtcDateTime = RtcDateTime {
    year: 2026,
    month: 1,
    day: 1,
    weekday: 4,
    hour: 0,
    minute: 0,
    second: 0,
};

pub(super) struct BoardClock {
    ticks: u16,
    /// A time the reader set that the chip has not taken yet.
    write: Option<fw_common::ClockWrite>,
}

impl BoardClock {
    /// Start the chip and publish its first reading.
    pub(super) async fn init(i2c: &mut I2c<'static, Async>) -> Self {
        let rtc_init = {
            let mut rtc = Bm8563::with_addr(i2c, DEFAULT_ADDR);
            let init = rtc.init().await;
            let time = rtc.read_time().await;
            (init, time)
        };
        esp_println::println!("s3-rtc: bm8563 init={:?} time={:?}", rtc_init.0, rtc_init.1);
        // A chip that did not answer is still this board's clock. It shows
        // as unset until a later reading says otherwise.
        fw_common::publish_wall_clock_reading(
            rtc_init
                .1
                .map_or(app_core::WallClock::UNSET, wall_clock_reading),
        );
        Self {
            ticks: 0,
            write: None,
        }
    }

    /// Keep the shared clock reading fresh, and write the chip when the
    /// reader has set a time.
    pub(super) async fn poll(&mut self, i2c: &mut I2c<'static, Async>) {
        if let Some(minute_of_day) = fw_common::take_wall_clock_set() {
            // A new time replaces one still being tried, and is written now.
            self.write = Some(fw_common::ClockWrite::new(minute_of_day));
            self.ticks = CLOCK_POLL_TICKS;
        }
        self.ticks = self.ticks.saturating_add(1);
        if self.ticks < CLOCK_POLL_TICKS {
            return;
        }
        self.ticks = 0;
        if let Some(write) = self.write.take() {
            self.try_write(i2c, write).await;
            if self.write.is_some() {
                // The next poll interval tries again. This task does not publish
                // a reading until then, since the chip still has the old time.
                return;
            }
        }
        let reading = Bm8563::with_addr(i2c, DEFAULT_ADDR).read_time().await;
        // A failed read keeps the last reading. The bus may answer next time.
        if let Ok(time) = reading {
            fw_common::publish_wall_clock_reading(wall_clock_reading(time));
        }
    }

    /// Write a time the reader has just set, and use up the tries a failed
    /// write has left. Deep sleep restarts the firmware, which would drop a
    /// held write, so the input task calls this before it lets the device
    /// sleep.
    pub(super) async fn finish_write(&mut self, i2c: &mut I2c<'static, Async>) {
        if let Some(minute_of_day) = fw_common::take_wall_clock_set() {
            self.write = Some(fw_common::ClockWrite::new(minute_of_day));
        }
        while let Some(write) = self.write.take() {
            self.try_write(i2c, write).await;
        }
    }

    /// Write the chip once, and hold the write again when it failed and
    /// has tries left.
    async fn try_write(&mut self, i2c: &mut I2c<'static, Async>, write: fw_common::ClockWrite) {
        let minute_of_day = write.minute_of_day();
        let written = write_clock(i2c, minute_of_day).await;
        esp_println::println!(
            "s3-rtc: set {}:{:02} written={}",
            minute_of_day / 60,
            minute_of_day % 60,
            written,
        );
        self.write = write.after_try(written);
    }
}

/// Set the chip's time of day, with the seconds at zero. The reader sets
/// no date, so the chip keeps the one it has, or gets one to count from.
async fn write_clock(i2c: &mut I2c<'static, Async>, minute_of_day: u16) -> bool {
    let mut rtc = Bm8563::with_addr(i2c, DEFAULT_ADDR);
    let date = match rtc.read_time().await {
        Ok(Some(time)) => time,
        _ => RTC_DATE_WHEN_UNSET,
    };
    let time = RtcDateTime {
        hour: (minute_of_day / 60) as u8,
        minute: (minute_of_day % 60) as u8,
        second: 0,
        ..date
    };
    matches!(rtc.write_time(&time).await, Ok(true))
}

/// The reader's view of a chip reading: its time of day, or unset when the
/// chip has lost power or holds no valid time.
fn wall_clock_reading(time: Option<RtcDateTime>) -> app_core::WallClock {
    match time {
        Some(time) => app_core::WallClock::at(u16::from(time.hour) * 60 + u16::from(time.minute)),
        None => app_core::WallClock::UNSET,
    }
}
