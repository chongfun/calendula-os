//! The board clock as the rest of the firmware sees it.
//!
//! One task owns the clock chip, because it owns the bus the chip is on. It
//! publishes each reading here and takes from here the time the reader asked
//! for. The app task reads the latest reading and asks for a new time. Neither
//! waits on the other.

use core::cell::Cell;

use app_core::WallClock;
use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex, Mutex};
use embassy_sync::signal::Signal;

#[derive(Clone, Copy)]
struct ClockBoard {
    reading: WallClock,
    /// A time the reader set that the clock's owner has not taken yet.
    pending_set: Option<u16>,
}

impl ClockBoard {
    const fn new() -> Self {
        Self {
            reading: WallClock::ABSENT,
            pending_set: None,
        }
    }

    const fn publish_reading(mut self, reading: WallClock) -> Self {
        // Drop readings while a set is waiting, since they can predate the
        // new time. The owner reads again after it writes.
        if self.pending_set.is_none() {
            self.reading = reading;
        }
        self
    }

    const fn request_set(mut self, minute_of_day: u16) -> Self {
        self.reading = WallClock::at(minute_of_day);
        self.pending_set = self.reading.minute_of_day();
        self
    }
}

static CLOCK: Mutex<CriticalSectionRawMutex, Cell<ClockBoard>> =
    Mutex::new(Cell::new(ClockBoard::new()));

/// Raised when the reading changes, which is once a minute or when the reader
/// sets the time.
static CLOCK_TICK: Signal<CriticalSectionRawMutex, ()> = Signal::new();

fn update_clock(update: impl FnOnce(ClockBoard) -> ClockBoard) {
    let moved = CLOCK.lock(|cell| {
        let before = cell.get();
        let after = update(before);
        cell.set(after);
        before.reading != after.reading
    });
    if moved {
        CLOCK_TICK.signal(());
    }
}

/// Wait until the clock's reading has changed since the last wait ended.
pub async fn wait_wall_clock_tick() {
    CLOCK_TICK.wait().await;
}

/// The clock's latest reading, or [`WallClock::ABSENT`] on a board that has
/// published none.
pub fn wall_clock() -> WallClock {
    CLOCK.lock(|cell| cell.get().reading)
}

/// Publish what the clock chip just read. Called by the task that owns it.
pub fn publish_wall_clock_reading(reading: WallClock) {
    update_clock(|board| board.publish_reading(reading));
}

/// Ask for the clock to be set to `minute_of_day`. Readers see the new time
/// at once; the chip gets it when its owner next looks.
pub fn request_wall_clock_set(minute_of_day: u16) {
    update_clock(|board| board.request_set(minute_of_day));
}

/// The time the reader asked for, if one is waiting. Called by the task that
/// owns the clock chip, which writes it and then publishes a fresh reading.
pub fn take_wall_clock_set() -> Option<u16> {
    CLOCK.lock(|cell| {
        let mut board = cell.get();
        let pending = board.pending_set.take();
        cell.set(board);
        pending
    })
}

/// A time on its way to the clock chip, with the write tries it has left.
/// The chip's owner holds it between tries and does not publish a reading
/// meanwhile, so the reader keeps seeing the time they set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockWrite {
    minute_of_day: u16,
    tries_left: u8,
}

impl ClockWrite {
    /// How many times a clock write is tried before it is dropped.
    pub const TRIES: u8 = 3;

    pub const fn new(minute_of_day: u16) -> Self {
        Self {
            minute_of_day,
            tries_left: Self::TRIES,
        }
    }

    pub const fn minute_of_day(self) -> u16 {
        self.minute_of_day
    }

    /// Return the write to try next, or `None` once the chip took the time
    /// or the tries ran out.
    pub const fn after_try(self, written: bool) -> Option<Self> {
        if written || self.tries_left <= 1 {
            return None;
        }
        Some(Self {
            tries_left: self.tries_left - 1,
            ..self
        })
    }
}

#[cfg(all(test, feature = "touch-ui"))]
pub(crate) fn reset_wall_clock_for_test() {
    CLOCK.lock(|cell| cell.set(ClockBoard::new()));
    CLOCK_TICK.reset();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_clock_write_is_tried_again_until_its_tries_run_out() {
        let write = ClockWrite::new(21 * 60);
        assert_eq!(write.after_try(true), None, "a write that landed is done");

        let mut owed = Some(write);
        let mut tries = 0;
        while let Some(next) = owed {
            assert_eq!(next.minute_of_day(), 21 * 60);
            tries += 1;
            owed = next.after_try(false);
        }
        assert_eq!(tries, ClockWrite::TRIES);
    }

    #[test]
    fn a_set_shows_at_once_and_outlasts_a_reading_taken_before_the_write() {
        let board = ClockBoard::new();
        assert_eq!(board.reading, WallClock::ABSENT);

        let running = board.publish_reading(WallClock::at(9 * 60 + 41));
        assert_eq!(running.reading.minute_of_day(), Some(9 * 60 + 41));

        // The reader sets 10:40 while the owner is mid-read of 9:41.
        let mut asked = running.request_set(10 * 60 + 40);
        assert_eq!(asked.reading.minute_of_day(), Some(10 * 60 + 40));
        let stale = asked.publish_reading(WallClock::at(9 * 60 + 41));
        assert_eq!(stale.reading.minute_of_day(), Some(10 * 60 + 40));

        // The owner takes the time once, writes it, and its readings count
        // again from then on.
        assert_eq!(asked.pending_set.take(), Some(10 * 60 + 40));
        assert_eq!(asked.pending_set, None);
        let ticked = asked.publish_reading(WallClock::at(10 * 60 + 41));
        assert_eq!(ticked.reading.minute_of_day(), Some(10 * 60 + 41));

        // A clock that lost power reads as unset.
        assert_eq!(
            ticked.publish_reading(WallClock::UNSET).reading,
            WallClock::UNSET
        );
    }
}
