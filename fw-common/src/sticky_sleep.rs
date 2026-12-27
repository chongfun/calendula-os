//! What each pad of the reTerminal Sticky does while the chip is in deep sleep.
//!
//! The firmware walks [`SLEEP_PADS`] in order just before it enters deep sleep.
//! It has every pad of the chip but the ones that lead to flash and PSRAM. The
//! pin numbers are from `pin_config.h` in Seeed's OSHW-reTerminal-Sticky.

use crate::pad::PadLevel;

/// GPIO0 to GPIO21 have their hold bits in the RTC domain. The digital hold
/// register starts at GPIO21, so its bit n is GPIO(21 + n).
pub const LAST_RTC_PAD: u8 = 21;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadSleep {
    /// Driven to this level and held there.
    Held(PadLevel),
    /// The driver, the input buffer and the pulls are off. An RTC pad is held
    /// that way, and the HAL turns off a digital one as the chip goes to sleep.
    Off,
    /// The HAL holds the pad with a pull-up and wakes the chip when it goes low.
    WakeKey,
    /// The pad stays an input without a hold. Use this only for a line that the
    /// board itself pulls to a level or drives.
    Input,
}

use PadLevel::{High, Low};
use PadSleep::{Held, Input, Off, WakeKey};

/// The rails go off before the lines that lead to them go low, and both happen
/// within microseconds. A line left high would feed the part behind it through
/// its protection diodes.
pub const SLEEP_PADS: [(u8, PadSleep); 33] = [
    // The power latch. It is a flip-flop that copies GPIO45 when GPIO46 rises
    // and keeps its output otherwise, so a pad that drops does not cut the power.
    // Only a rise of GPIO46 while GPIO45 is low does. Both stay high through the
    // sleep, and GPIO45 comes first.
    (45, Held(High)),
    (46, Held(High)),
    // The panel rail. The glass keeps its image without power, and the panel is
    // in its own deep sleep before this.
    (47, Held(Low)),
    // The card rail. A wake is a fresh boot, so it identifies the card again.
    (10, Held(Low)),
    // The touch rail. The controller cannot wake the chip, and it needs a full
    // reset after a sleep anyway.
    (42, Held(Low)),
    // The microphone and buzzer supplies, which are off all the time.
    (38, Held(Low)),
    (48, Held(Low)),
    // Charge disable. Low keeps the charger working while the reader sleeps.
    (39, Held(Low)),
    // The panel's reset, select, data/command, clock and data lines. The card
    // shares the last two.
    (17, Held(Low)),
    (15, Held(Low)),
    (16, Held(Low)),
    (13, Held(Low)),
    (14, Held(Low)),
    // The card's select. It has a pull-up to the card rail, which is off.
    (8, Held(Low)),
    // The touch reset, which is high while the reader is awake, and the
    // microphone clock. Both go to parts without power.
    (41, Held(Low)),
    (19, Held(Low)),
    // Outputs of the card, the panel and the microphone, all without power.
    (12, Off),
    (18, Off),
    (20, Off),
    // The card detect switch, which a card holds at ground. The board has no
    // pull-up on it, and the chip's own would leak through the switch for the
    // whole sleep. A boot turns that pull-up on again before it reads the pad.
    (11, Off),
    // The touch bus and interrupt, which are pulled up to the touch rail.
    (2, Off),
    (3, Off),
    (21, Off),
    // The charger's status is open drain, and nothing reads it during sleep.
    (40, Off),
    // UART0 goes to a USB bridge. On battery its I/O supply stays on and its
    // core has no power. Nothing can use the console during sleep, so neither
    // side has to drive the lines.
    (43, Off),
    (44, Off),
    // The OK key has a pull-up on the board and wakes the chip.
    (4, WakeKey),
    // The other keys, and the interrupt line of the gauge and the motion sensor.
    // None of them wakes the chip.
    (5, Input),
    (6, Input),
    (7, Input),
    // High while USB is connected.
    (9, Input),
    // The sensor bus has pull-ups to a rail that stays on. GPIO0 also straps the
    // boot mode, so it must not be held.
    (0, Input),
    (1, Input),
];

/// The pads that are held while the chip sleeps, as the two hold registers show
/// them. The HAL lifts the wake key's hold before the board code runs, so a wake
/// finds exactly these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldPads {
    /// Bit n is GPIOn.
    pub rtc: u32,
    /// Bit n is GPIO(21 + n).
    pub digital: u32,
}

pub const fn held_pads() -> HeldPads {
    let mut held = HeldPads { rtc: 0, digital: 0 };
    let mut i = 0;
    while i < SLEEP_PADS.len() {
        let (gpio, sleep) = SLEEP_PADS[i];
        match sleep {
            Held(_) if gpio > LAST_RTC_PAD => held.digital |= 1 << (gpio - LAST_RTC_PAD),
            Held(_) => held.rtc |= 1 << gpio,
            Off if gpio <= LAST_RTC_PAD => held.rtc |= 1 << gpio,
            Off | WakeKey | Input => {}
        }
        i += 1;
    }
    held
}

/// What the table says about `gpio`. A board can check its own pin map against
/// it at compile time.
pub const fn pad_sleep(gpio: u8) -> Option<PadSleep> {
    let mut i = 0;
    while i < SLEEP_PADS.len() {
        if SLEEP_PADS[i].0 == gpio {
            return Some(SLEEP_PADS[i].1);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(gpio: u8) -> usize {
        SLEEP_PADS.iter().position(|&(pad, _)| pad == gpio).unwrap()
    }

    #[test]
    fn every_pad_is_listed_once_except_flash_and_psram() {
        let mut pads = SLEEP_PADS.map(|(gpio, _)| gpio);
        pads.sort_unstable();
        assert!(pads.iter().copied().eq((0..=21).chain(38..=48)));
    }

    #[test]
    fn the_latch_is_held_high_before_anything_else_changes() {
        assert_eq!(SLEEP_PADS[0], (45, Held(High)));
        assert_eq!(SLEEP_PADS[1], (46, Held(High)));
        assert!(SLEEP_PADS[2..]
            .iter()
            .all(|&(_, sleep)| sleep != Held(High)));
    }

    #[test]
    fn no_line_to_an_unpowered_part_is_left_high() {
        let panel = [12, 13, 14, 15, 16, 17, 18];
        let card = [8, 12, 13, 14];
        let touch = [2, 3, 21, 41];
        let microphone = [19, 20];
        for (rail, lines) in [
            (47, &panel[..]),
            (10, &card[..]),
            (42, &touch[..]),
            (38, &microphone[..]),
        ] {
            assert_eq!(pad_sleep(rail), Some(Held(Low)));
            for &line in lines {
                assert!(
                    matches!(pad_sleep(line), Some(Held(Low) | Off)),
                    "GPIO{line}"
                );
                assert!(position(rail) < position(line), "GPIO{line}");
            }
        }
    }

    #[test]
    fn a_card_in_the_slot_draws_nothing_through_the_detect_pad() {
        assert_eq!(pad_sleep(11), Some(Off));
        assert_ne!(held_pads().rtc & (1 << 11), 0);
    }

    #[test]
    fn a_lookup_returns_the_row_of_its_own_pad() {
        for &(gpio, sleep) in &SLEEP_PADS {
            assert_eq!(pad_sleep(gpio), Some(sleep), "GPIO{gpio}");
        }
        // A flash pad has no row.
        assert_eq!(pad_sleep(26), None);
    }

    #[test]
    fn the_boot_strap_and_the_keys_are_not_held() {
        let held = held_pads();
        for gpio in [0, 1, 4, 5, 6, 7, 9] {
            assert_eq!(held.rtc & (1 << gpio), 0, "GPIO{gpio}");
        }
    }

    #[test]
    fn only_the_ok_key_wakes_the_chip() {
        let mut keys = SLEEP_PADS.iter().filter(|(_, sleep)| *sleep == WakeKey);
        assert_eq!(keys.next(), Some(&(4, WakeKey)));
        assert_eq!(keys.next(), None);
    }

    #[test]
    fn held_pads_match_the_register_layout() {
        let held = held_pads();
        // GPIO 2, 3, 8, and 10 to 21.
        assert_eq!(held.rtc, 0x003F_FD0C);
        // GPIO 38, 39, 41, 42, and 45 to 48.
        assert_eq!(held.digital, 0x0F36_0000);
    }
}
