//! Whether the refresh times from the Sticky's `panel-refresh` bench scenario
//! make sense.
//!
//! This judges how long `BUSY` was held. It says nothing about the pixels.

use core::ops::RangeInclusive;

use crate::epd::RefreshMode;

/// What a full waveform can plausibly take. The bench unit takes 1,505 ms.
const FULL_BUSY_MS: RangeInclusive<u64> = 500..=10_000;
/// What a fast waveform can plausibly take. The bench unit takes 469 ms.
const FAST_BUSY_MS: RangeInclusive<u64> = 150..=1_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// A refresh ran as another kind than the one asked for, or a fast one took
    /// more than half as long as a full one, so it ran a full waveform.
    Failed,
    /// `BUSY` was held for a time that fits no waveform. A fast refresh that ends
    /// at once has drawn nothing.
    Implausible,
}

impl Verdict {
    /// The `result=` token of the bench line.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Implausible => "implausible",
        }
    }
}

/// The shortest and longest of the refreshes of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spread {
    pub count: u32,
    pub min: u64,
    pub max: u64,
}

impl Spread {
    const EMPTY: Self = Self {
        count: 0,
        min: u64::MAX,
        max: 0,
    };

    fn add(&mut self, busy_ms: u64) {
        self.count += 1;
        self.min = self.min.min(busy_ms);
        self.max = self.max.max(busy_ms);
    }

    fn is_within(&self, range: &RangeInclusive<u64>) -> bool {
        range.contains(&self.min) && range.contains(&self.max)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshTimes {
    pub full: Spread,
    pub fast: Spread,
    kept_modes: bool,
}

impl Default for RefreshTimes {
    fn default() -> Self {
        Self {
            full: Spread::EMPTY,
            fast: Spread::EMPTY,
            kept_modes: true,
        }
    }
}

impl RefreshTimes {
    /// Add a refresh that was asked for as `asked` and ran as `ran`.
    pub fn add(&mut self, asked: RefreshMode, ran: RefreshMode, busy_ms: u64) {
        self.kept_modes &= asked == ran;
        match ran {
            RefreshMode::Fast => self.fast.add(busy_ms),
            RefreshMode::Full | RefreshMode::FastClean | RefreshMode::PowerDown => {
                self.full.add(busy_ms);
            }
        }
    }

    /// Whether the full refreshes so far did what they were told. If not,
    /// nothing more should be sent.
    pub fn full_is_plausible(&self) -> bool {
        self.kept_modes && self.full.is_within(&FULL_BUSY_MS)
    }

    pub fn verdict(&self) -> Verdict {
        if !self.full.is_within(&FULL_BUSY_MS) {
            Verdict::Implausible
        } else if !self.kept_modes || self.fast.max.saturating_mul(2) >= self.full.min {
            Verdict::Failed
        } else if !self.fast.is_within(&FAST_BUSY_MS) {
            Verdict::Implausible
        } else {
            Verdict::Ok
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RefreshMode::{Fast, Full};

    fn times(full: &[u64], fast: &[u64]) -> RefreshTimes {
        let mut times = RefreshTimes::default();
        for &busy_ms in full {
            times.add(Full, Full, busy_ms);
        }
        for &busy_ms in fast {
            times.add(Fast, Fast, busy_ms);
        }
        times
    }

    #[test]
    fn the_bench_units_times_are_ok() {
        let times = times(&[1_505, 1_506], &[469, 470]);
        assert_eq!(times.verdict(), Verdict::Ok);
        assert_eq!(
            (times.full, times.fast),
            (
                Spread {
                    count: 2,
                    min: 1_505,
                    max: 1_506
                },
                Spread {
                    count: 2,
                    min: 469,
                    max: 470
                },
            )
        );
    }

    #[test]
    fn a_fast_refresh_as_long_as_a_full_one_failed() {
        for fast in [753, 1_505, 1_700] {
            let times = times(&[1_505], &[469, fast]);
            assert_eq!(times.verdict(), Verdict::Failed, "{fast}");
        }
        assert_eq!(times(&[1_505], &[469, 752]).verdict(), Verdict::Ok);
    }

    #[test]
    fn a_refresh_that_ran_as_another_kind_failed() {
        let mut fast_became_full = times(&[1_505], &[469]);
        fast_became_full.add(Fast, Full, 1_505);
        assert_eq!(fast_became_full.verdict(), Verdict::Failed);
        assert!(!fast_became_full.full_is_plausible());

        let mut full_became_fast = times(&[1_505], &[469]);
        full_became_fast.add(Full, Fast, 469);
        assert_eq!(full_became_fast.verdict(), Verdict::Failed);
    }

    #[test]
    fn a_refresh_that_drew_nothing_is_implausible() {
        for fast in [&[0][..], &[149], &[469, 3], &[]] {
            let times = times(&[1_505], fast);
            assert_eq!(times.verdict(), Verdict::Implausible, "{fast:?}");
        }
        assert_eq!(times(&[1_505], &[150]).verdict(), Verdict::Ok);
        assert_eq!(times(&[4_000], &[1_501]).verdict(), Verdict::Implausible);
    }

    #[test]
    fn a_full_refresh_outside_its_range_is_implausible() {
        for full in [&[0][..], &[499], &[10_001], &[1_505, 20], &[]] {
            let times = times(full, &[]);
            assert!(!times.full_is_plausible(), "{full:?}");
            assert_eq!(times.verdict(), Verdict::Implausible, "{full:?}");
        }
        for full in [500, 10_000] {
            assert!(times(&[full], &[]).full_is_plausible());
        }
    }
}
