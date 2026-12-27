//! Keeps a card font that crashes the reader from crashing it at every start.
//!
//! The reader goes back to its last book and font when it starts. A mark in RTC
//! memory says that work on a font is under way, and it outlives the reset a
//! crash ends in. The next start then leaves card fonts out, and the one after
//! it tries them again.

use core::sync::atomic::Ordering;

use esp_hal::ram;
use portable_atomic::AtomicU32;

#[ram(unstable(rtc_fast, persistent))]
static AT_WORK: AtomicU32 = AtomicU32::new(0);

/// Not a value an earlier firmware would leave here.
const MARK: u32 = 0x464F_4E54;

/// Say when work on a font starts and ends.
pub fn at_work(busy: bool) {
    AT_WORK.store(if busy { MARK } else { 0 }, Ordering::Relaxed);
}

/// Whether the last start ended during that work. Asked once a start.
pub fn take_crash() -> bool {
    AT_WORK.swap(0, Ordering::Relaxed) == MARK
}
