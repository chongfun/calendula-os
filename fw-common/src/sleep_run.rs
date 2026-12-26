//! The verdict of a `deep-sleep` bench run, which sleeps and wakes a set number
//! of times. RAM does not last through a sleep, so the state of the run is one
//! word that the board keeps in RTC memory, and every boot judges itself against
//! the word that the last boot left.
//!
//! The first boot that finds something wrong fails the run. A verdict stays until
//! a power-on, which clears the word, so a later wake cannot count on past it.

/// What reset brought this boot up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootStart {
    Wake,
    /// Anything else, with the code of the reset reason.
    Reset(u8),
}

/// What a boot found, for [`judge`]. The first four only count after a wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepBoot {
    pub start: BootStart,
    pub timer_woke: bool,
    /// Time from the last step before the sleep to this boot, on the RTC.
    pub asleep_ms: u32,
    /// Whether the held pads read their levels as the sleep began.
    pub sleep_levels_ok: bool,
    /// Whether the boot found the holds it expects, and its own pads read right.
    pub holds_ok: bool,
    /// Whether PSRAM started, with no unfinished start before it.
    pub psram_ok: bool,
    /// Whether the first refresh this boot tried ran, and as a full one.
    pub first_refresh_ok: bool,
    /// Whether the touch controller answered.
    pub touch_ok: bool,
}

/// Why a run failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepFault {
    /// A reset that was not a wake, in the middle of the run.
    Reset(u8),
    /// A wake with no run in RTC memory.
    NoRun,
    WakeSource,
    SleepLength,
    SleepLevels,
    Holds,
    Psram,
    FirstRefresh,
    Touch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepVerdict {
    Going,
    Passed,
    Failed(SleepFault),
}

/// The state of a run. Without a run it is the zero that a power-on leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepRun {
    /// Sleeps that a boot has judged, so the failed one is included.
    pub cycle: u8,
    pub verdict: SleepVerdict,
}

/// Marks a word this module wrote. RTC memory can hold another firmware's data.
const TAG: u32 = 0x5C00_0000;
const TAG_MASK: u32 = 0xFF00_0000;

/// The timer wakes the chip after 20 s. The RTC runs on an RC oscillator that is
/// measured again at each boot, and the time since power-on moves with it, so a
/// sleep can look a few seconds off late in a run.
const ASLEEP_MS: core::ops::RangeInclusive<u32> = 15_000..=30_000;

impl SleepRun {
    /// The word for RTC memory: the tag, the verdict, a reset code and the cycle,
    /// one byte each.
    pub const fn to_word(self) -> u32 {
        let (verdict, detail) = match self.verdict {
            SleepVerdict::Going => (0, 0),
            SleepVerdict::Passed => (1, 0),
            SleepVerdict::Failed(fault) => match fault {
                SleepFault::Reset(code) => (2, code),
                SleepFault::NoRun => (3, 0),
                SleepFault::WakeSource => (4, 0),
                SleepFault::SleepLength => (5, 0),
                SleepFault::SleepLevels => (6, 0),
                SleepFault::Holds => (7, 0),
                SleepFault::Psram => (8, 0),
                SleepFault::FirstRefresh => (9, 0),
                SleepFault::Touch => (10, 0),
            },
        };
        TAG | u32::from_be_bytes([0, verdict, detail, self.cycle])
    }

    /// `None` when the word holds no run.
    pub const fn from_word(word: u32) -> Option<Self> {
        if word & TAG_MASK != TAG {
            return None;
        }
        let [_, verdict, detail, cycle] = word.to_be_bytes();
        let verdict = match verdict {
            0 => SleepVerdict::Going,
            1 => SleepVerdict::Passed,
            2 => SleepVerdict::Failed(SleepFault::Reset(detail)),
            3 => SleepVerdict::Failed(SleepFault::NoRun),
            4 => SleepVerdict::Failed(SleepFault::WakeSource),
            5 => SleepVerdict::Failed(SleepFault::SleepLength),
            6 => SleepVerdict::Failed(SleepFault::SleepLevels),
            7 => SleepVerdict::Failed(SleepFault::Holds),
            8 => SleepVerdict::Failed(SleepFault::Psram),
            9 => SleepVerdict::Failed(SleepFault::FirstRefresh),
            10 => SleepVerdict::Failed(SleepFault::Touch),
            _ => return None,
        };
        Some(Self { cycle, verdict })
    }
}

/// The state of the run after this boot. `last` is the word from RTC memory, and
/// `cycles` the number of sleeps the run wants.
pub fn judge(last: u32, boot: &SleepBoot, cycles: u8) -> SleepRun {
    let last = SleepRun::from_word(last);
    if let Some(run) = last.filter(|run| run.verdict != SleepVerdict::Going) {
        return run;
    }
    let slept = boot.start == BootStart::Wake;
    let cycle = match last {
        Some(run) if slept => run.cycle.saturating_add(1),
        Some(run) => run.cycle,
        None => 0,
    };
    let fault = match (boot.start, last) {
        (BootStart::Reset(code), Some(_)) => Some(SleepFault::Reset(code)),
        (BootStart::Wake, None) => Some(SleepFault::NoRun),
        _ if slept && !boot.timer_woke => Some(SleepFault::WakeSource),
        _ if slept && !ASLEEP_MS.contains(&boot.asleep_ms) => Some(SleepFault::SleepLength),
        _ if slept && !boot.sleep_levels_ok => Some(SleepFault::SleepLevels),
        _ if !boot.holds_ok => Some(SleepFault::Holds),
        _ if !boot.psram_ok => Some(SleepFault::Psram),
        _ if !boot.first_refresh_ok => Some(SleepFault::FirstRefresh),
        _ if !boot.touch_ok => Some(SleepFault::Touch),
        _ => None,
    };
    let verdict = match fault {
        Some(fault) => SleepVerdict::Failed(fault),
        None if cycle >= cycles => SleepVerdict::Passed,
        None => SleepVerdict::Going,
    };
    SleepRun { cycle, verdict }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SleepVerdict::{Failed, Going, Passed};

    const CYCLES: u8 = 10;
    /// A software reset. The bench resets once after a power-on, before the first
    /// boot is judged.
    const SOFTWARE: u8 = 3;

    const WAKE: SleepBoot = SleepBoot {
        start: BootStart::Wake,
        timer_woke: true,
        asleep_ms: 20_300,
        sleep_levels_ok: true,
        holds_ok: true,
        psram_ok: true,
        first_refresh_ok: true,
        touch_ok: true,
    };
    /// A first boot has no sleep to check.
    const FIRST: SleepBoot = SleepBoot {
        start: BootStart::Reset(SOFTWARE),
        timer_woke: false,
        asleep_ms: 0,
        sleep_levels_ok: false,
        ..WAKE
    };

    fn run(cycle: u8, verdict: SleepVerdict) -> SleepRun {
        SleepRun { cycle, verdict }
    }

    /// Judge `boots` after a first boot that was right, as a board would.
    fn after(boots: &[SleepBoot]) -> SleepRun {
        let first = judge(0, &FIRST, CYCLES);
        assert_eq!(first, run(0, Going));
        boots
            .iter()
            .fold(first, |last, boot| judge(last.to_word(), boot, CYCLES))
    }

    #[test]
    fn a_clean_run_passes_at_its_last_cycle_and_counts_no_further() {
        assert_eq!(after(&[WAKE; 9]), run(9, Going));
        assert_eq!(after(&[WAKE; 10]), run(10, Passed));
        assert_eq!(after(&[WAKE; 12]), run(10, Passed));
    }

    #[test]
    fn every_fault_fails_the_run_at_its_own_cycle_and_stays() {
        let bad = [
            (
                SleepFault::WakeSource,
                SleepBoot {
                    timer_woke: false,
                    ..WAKE
                },
            ),
            (
                SleepFault::SleepLength,
                SleepBoot {
                    asleep_ms: 14_999,
                    ..WAKE
                },
            ),
            (
                SleepFault::SleepLength,
                SleepBoot {
                    asleep_ms: 30_001,
                    ..WAKE
                },
            ),
            (
                SleepFault::SleepLevels,
                SleepBoot {
                    sleep_levels_ok: false,
                    ..WAKE
                },
            ),
            (
                SleepFault::Holds,
                SleepBoot {
                    holds_ok: false,
                    ..WAKE
                },
            ),
            (
                SleepFault::Psram,
                SleepBoot {
                    psram_ok: false,
                    ..WAKE
                },
            ),
            (
                SleepFault::FirstRefresh,
                SleepBoot {
                    first_refresh_ok: false,
                    ..WAKE
                },
            ),
            (
                SleepFault::Touch,
                SleepBoot {
                    touch_ok: false,
                    ..WAKE
                },
            ),
        ];
        for (fault, boot) in bad {
            assert_eq!(after(&[WAKE, boot]), run(2, Failed(fault)), "{fault:?}");
            // Good wakes afterward do not hide the failure, whatever their number.
            let mut boots = [WAKE; 20];
            boots[1] = boot;
            assert_eq!(after(&boots), run(2, Failed(fault)), "{fault:?}");
        }
    }

    #[test]
    fn a_reset_in_the_middle_of_a_run_fails_it() {
        let panicked = SleepBoot {
            start: BootStart::Reset(SOFTWARE),
            ..FIRST
        };
        let failed = run(2, Failed(SleepFault::Reset(SOFTWARE)));
        assert_eq!(after(&[WAKE, WAKE, panicked]), failed);
        assert_eq!(after(&[WAKE, WAKE, panicked, WAKE, panicked]), failed);
        // Between the first boot and the first sleep as well.
        let watchdog = SleepBoot {
            start: BootStart::Reset(16),
            ..FIRST
        };
        assert_eq!(after(&[watchdog]), run(0, Failed(SleepFault::Reset(16))));
    }

    #[test]
    fn the_first_boot_can_fail_the_run() {
        let boot = SleepBoot {
            psram_ok: false,
            ..FIRST
        };
        let first = judge(0, &boot, CYCLES);
        assert_eq!(first, run(0, Failed(SleepFault::Psram)));
        assert_eq!(judge(first.to_word(), &WAKE, CYCLES), first);
    }

    #[test]
    fn rtc_memory_without_a_run_starts_one_only_at_a_reset() {
        for word in [0, 7, u32::MAX, TAG | 0x00FF_0000] {
            assert_eq!(judge(word, &FIRST, CYCLES), run(0, Going), "{word:#x}");
            assert_eq!(
                judge(word, &WAKE, CYCLES),
                run(0, Failed(SleepFault::NoRun)),
                "{word:#x}"
            );
        }
    }

    #[test]
    fn a_run_survives_rtc_memory_as_it_was() {
        let verdicts = [
            Going,
            Passed,
            Failed(SleepFault::Reset(16)),
            Failed(SleepFault::NoRun),
            Failed(SleepFault::WakeSource),
            Failed(SleepFault::SleepLength),
            Failed(SleepFault::SleepLevels),
            Failed(SleepFault::Holds),
            Failed(SleepFault::Psram),
            Failed(SleepFault::FirstRefresh),
            Failed(SleepFault::Touch),
        ];
        for verdict in verdicts {
            let state = run(9, verdict);
            assert_eq!(SleepRun::from_word(state.to_word()), Some(state));
        }
    }
}
