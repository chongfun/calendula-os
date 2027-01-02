//! The evening warmth schedule: which warmth the frontlight has at a minute
//! of the day, and the one byte its settings are saved in.

use crate::FRONTLIGHT_WARMTHS;

/// The hour the light goes back to its daytime warmth.
pub const AUTO_WARMTH_MORNING_HOUR: u8 = 7;

const MINUTES_PER_DAY: u16 = 24 * 60;

/// The earliest and the latest hour the light can start to warm.
const START_HOURS: (u8, u8) = (16, 23);
/// How many hours the light can take to get to its warmest.
const RAMP_HOURS: (u8, u8) = (1, 4);

/// What the settings are until the reader changes them.
const DEFAULT_START_HOUR: u8 = 19;
const DEFAULT_RAMP_HOURS: u8 = 3;
/// A place in [`FRONTLIGHT_WARMTHS`], counted from its first level above zero.
const DEFAULT_PEAK_STEP: u8 = 2;

/// One of the settings a plus and a minus change on the Auto warmth screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AutoWarmthField {
    /// The hour the light starts to warm.
    Start = 0,
    /// The hour the light is at its warmest.
    Peak = 1,
    /// How warm it gets.
    Warmest = 2,
}

/// The warmth the schedule asks for, and which of its steps that is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmthStep {
    /// 0 by day, then 1 for the first warmer level of the evening and so on.
    /// A change by hand lasts until this moves.
    pub step: u8,
    pub warmth: u8,
}

/// The Auto warmth settings in one byte, all the room the saved light record
/// has. Every value is valid. Zero is off with the default hours, and firmware
/// that did not know the setting wrote zero there.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct AutoWarmth(u8);

impl core::fmt::Debug for AutoWarmth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AutoWarmth")
            .field("on", &self.is_on())
            .field("start_hour", &self.start_hour())
            .field("peak_hour", &self.peak_hour())
            .field("warmest", &self.warmest())
            .finish()
    }
}

impl AutoWarmth {
    /// Off, with the default hours and level.
    pub const OFF: Self = Self(0);

    pub const fn from_u8(byte: u8) -> Self {
        Self(byte)
    }

    pub const fn as_u8(self) -> u8 {
        self.0
    }

    pub const fn is_on(self) -> bool {
        self.0 & 1 != 0
    }

    pub const fn with_on(self, on: bool) -> Self {
        Self((self.0 & !1) | on as u8)
    }

    /// The hour of the day the light starts to warm.
    pub const fn start_hour(self) -> u8 {
        let choices = START_HOURS.1 - START_HOURS.0 + 1;
        let offset = (self.0 >> 1) & 0b111;
        START_HOURS.0 + (DEFAULT_START_HOUR - START_HOURS.0 + offset) % choices
    }

    const fn ramp_hours(self) -> u8 {
        let choices = RAMP_HOURS.1 - RAMP_HOURS.0 + 1;
        let offset = (self.0 >> 4) & 0b11;
        RAMP_HOURS.0 + (DEFAULT_RAMP_HOURS - RAMP_HOURS.0 + offset) % choices
    }

    /// The hour of the day the light is at its warmest, which can be after
    /// midnight.
    pub const fn peak_hour(self) -> u8 {
        (self.start_hour() + self.ramp_hours()) % 24
    }

    const fn peak_step(self) -> u8 {
        (DEFAULT_PEAK_STEP + (self.0 >> 6)) % 4
    }

    /// The warmest the schedule makes the light, in percent.
    pub const fn warmest(self) -> u8 {
        FRONTLIGHT_WARMTHS[1 + self.peak_step() as usize]
    }

    const fn with_settings(self, start_hour: u8, ramp_hours: u8, peak_step: u8) -> Self {
        let start = (start_hour + 8 - DEFAULT_START_HOUR) % 8;
        let ramp = (ramp_hours + 4 - DEFAULT_RAMP_HOURS) % 4;
        let peak = (peak_step + 4 - DEFAULT_PEAK_STEP) % 4;
        Self((self.0 & 1) | (start << 1) | (ramp << 4) | (peak << 6))
    }

    /// Move one setting a step, or `None` at the end of its range. A start
    /// hour that gets too near the warmest hour, or too far from it, takes
    /// that hour along.
    pub const fn stepped(self, field: AutoWarmthField, up: bool) -> Option<Self> {
        const fn moved(value: u8, range: (u8, u8), up: bool) -> Option<u8> {
            if up && value < range.1 {
                Some(value + 1)
            } else if !up && value > range.0 {
                Some(value - 1)
            } else {
                None
            }
        }
        let (start, ramp, peak) = (self.start_hour(), self.ramp_hours(), self.peak_step());
        match field {
            AutoWarmthField::Start => match moved(start, START_HOURS, up) {
                Some(start) => {
                    let ramp = match moved(ramp, RAMP_HOURS, !up) {
                        Some(ramp) => ramp,
                        None => ramp,
                    };
                    Some(self.with_settings(start, ramp, peak))
                }
                None => None,
            },
            AutoWarmthField::Peak => match moved(ramp, RAMP_HOURS, up) {
                Some(ramp) => Some(self.with_settings(start, ramp, peak)),
                None => None,
            },
            AutoWarmthField::Warmest => match moved(peak, (0, 3), up) {
                Some(peak) => Some(self.with_settings(start, ramp, peak)),
                None => None,
            },
        }
    }

    /// The warmth at a minute of the day, or the daytime warmth when the clock
    /// has no time. The evening goes through the supported levels above the
    /// daytime one, evenly spaced, the first at the start hour and the last at
    /// the warmest hour.
    pub const fn at(self, minute_of_day: Option<u16>, day_warmth: u8) -> WarmthStep {
        let day = WarmthStep {
            step: 0,
            warmth: day_warmth,
        };
        let Some(minute) = minute_of_day else {
            return day;
        };
        if !self.is_on() {
            return day;
        }
        let start = self.start_hour() as u16 * 60;
        let since_start = (minute % MINUTES_PER_DAY + MINUTES_PER_DAY - start) % MINUTES_PER_DAY;
        let morning = AUTO_WARMTH_MORNING_HOUR as u16 * 60 + MINUTES_PER_DAY - start;
        if since_start >= morning {
            return day;
        }
        let last = 1 + self.peak_step() as usize;
        let mut first = 0;
        while first <= last && FRONTLIGHT_WARMTHS[first] <= day_warmth {
            first += 1;
        }
        if first > last {
            return day;
        }
        let gaps = last - first;
        let passed = since_start as usize * gaps / (self.ramp_hours() as usize * 60);
        let passed = if passed < gaps { passed } else { gaps };
        WarmthStep {
            step: passed as u8 + 1,
            warmth: FRONTLIGHT_WARMTHS[first + passed],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(schedule: AutoWarmth, hour: u16, minute: u16, day: u8) -> (u8, u8) {
        let step = schedule.at(Some(hour * 60 + minute), day);
        (step.step, step.warmth)
    }

    #[test]
    fn zero_is_off_with_the_default_hours_and_every_byte_round_trips() {
        let off = AutoWarmth::from_u8(0);
        assert_eq!(off, AutoWarmth::OFF);
        assert!(!off.is_on());
        assert_eq!((off.start_hour(), off.peak_hour()), (19, 22));
        assert_eq!(off.warmest(), 75);

        let mut seen = [false; 256];
        for byte in 0..=u8::MAX {
            let settings = AutoWarmth::from_u8(byte);
            assert_eq!(settings.as_u8(), byte);
            let same = settings.with_settings(
                settings.start_hour(),
                settings.ramp_hours(),
                settings.peak_step(),
            );
            assert_eq!(same, settings, "byte {byte:#04x}");
            assert!((16..=23).contains(&settings.start_hour()));
            assert!((1..=4).contains(&settings.ramp_hours()));
            assert!(settings.warmest() > 0);
            let key = usize::from(settings.is_on())
                + 2 * usize::from(settings.start_hour() - 16)
                + 16 * usize::from(settings.ramp_hours() - 1)
                + 64 * usize::from(settings.peak_step());
            assert!(!seen[key], "two bytes mean the same settings");
            seen[key] = true;
        }
    }

    #[test]
    fn the_evening_steps_through_the_levels_and_the_morning_goes_back() {
        // 19:00 to 22:00 up to 75%, from a daytime 0%: three levels, one at
        // each end and one halfway.
        let schedule = AutoWarmth::OFF.with_on(true);
        assert_eq!(at(schedule, 12, 0, 0), (0, 0));
        assert_eq!(at(schedule, 18, 59, 0), (0, 0));
        assert_eq!(at(schedule, 19, 0, 0), (1, 25));
        assert_eq!(at(schedule, 20, 29, 0), (1, 25));
        assert_eq!(at(schedule, 20, 30, 0), (2, 50));
        assert_eq!(at(schedule, 21, 59, 0), (2, 50));
        assert_eq!(at(schedule, 22, 0, 0), (3, 75));
        // Midnight is nothing special, and it stays warm until morning.
        assert_eq!(at(schedule, 23, 59, 0), (3, 75));
        assert_eq!(at(schedule, 0, 0, 0), (3, 75));
        assert_eq!(at(schedule, 6, 59, 0), (3, 75));
        assert_eq!(at(schedule, 7, 0, 0), (0, 0));
    }

    #[test]
    fn the_ramp_can_cross_midnight() {
        let mut schedule = AutoWarmth::OFF.with_on(true);
        while let Some(later) = schedule.stepped(AutoWarmthField::Start, true) {
            schedule = later;
        }
        while let Some(later) = schedule.stepped(AutoWarmthField::Peak, true) {
            schedule = later;
        }
        while let Some(warmer) = schedule.stepped(AutoWarmthField::Warmest, true) {
            schedule = warmer;
        }
        assert_eq!((schedule.start_hour(), schedule.peak_hour()), (23, 3));
        assert_eq!(schedule.warmest(), 100);
        assert_eq!(at(schedule, 22, 59, 0), (0, 0));
        assert_eq!(at(schedule, 23, 0, 0), (1, 25));
        assert_eq!(at(schedule, 0, 19, 0), (1, 25));
        assert_eq!(at(schedule, 0, 20, 0), (2, 50));
        assert_eq!(at(schedule, 1, 40, 0), (3, 75));
        assert_eq!(at(schedule, 2, 59, 0), (3, 75));
        assert_eq!(at(schedule, 3, 0, 0), (4, 100));
        assert_eq!(at(schedule, 7, 0, 0), (0, 0));
    }

    #[test]
    fn the_evening_starts_above_the_daytime_warmth_and_does_not_cool_the_light() {
        let schedule = AutoWarmth::OFF.with_on(true);
        // A level a drag left between two steps starts from the next one up.
        assert_eq!(at(schedule, 19, 0, 30), (1, 50));
        assert_eq!(at(schedule, 21, 59, 30), (1, 50));
        assert_eq!(at(schedule, 22, 0, 30), (2, 75));
        // One level left is one step, taken at the start hour.
        assert_eq!(at(schedule, 19, 0, 50), (1, 75));
        assert_eq!(at(schedule, 22, 0, 50), (1, 75));
        for day in [75, 80, 100] {
            assert_eq!(at(schedule, 22, 0, day), (0, day));
        }
    }

    #[test]
    fn off_or_no_time_leaves_the_daytime_warmth() {
        for hour in 0..24 {
            assert_eq!(at(AutoWarmth::OFF, hour, 0, 40), (0, 40));
        }
        let on = AutoWarmth::OFF.with_on(true);
        let day = WarmthStep {
            step: 0,
            warmth: 40,
        };
        assert_eq!(on.at(None, 40), day);
    }

    #[test]
    fn a_start_hour_takes_the_warmest_hour_along_only_when_it_must() {
        use AutoWarmthField::{Peak, Start};
        let hours = |schedule: AutoWarmth| (schedule.start_hour(), schedule.peak_hour());
        let schedule = AutoWarmth::OFF.with_on(true);
        let later = schedule.stepped(Start, true).unwrap();
        assert_eq!(hours(later), (20, 22));
        let later = later.stepped(Start, true).unwrap();
        assert_eq!(hours(later), (21, 22));
        let later = later.stepped(Start, true).unwrap();
        assert_eq!(hours(later), (22, 23));
        assert_eq!(later.stepped(Peak, false), None);
        assert!(later.is_on());

        let earlier = schedule.stepped(Start, false).unwrap();
        assert_eq!(hours(earlier), (18, 22));
        assert_eq!(earlier.stepped(Peak, true), None);
        let earlier = earlier.stepped(Start, false).unwrap();
        assert_eq!(hours(earlier), (17, 21));
        let earlier = earlier.stepped(Start, false).unwrap();
        assert_eq!(hours(earlier), (16, 20));
        assert_eq!(earlier.stepped(Start, false), None);
    }
}
