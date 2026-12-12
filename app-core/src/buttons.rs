//! The resistive button ladders, as pure thresholds.
//!
//! Both boards wire the front buttons to one ADC ladder (GPIO1, "nav") and the
//! side buttons to another (GPIO2, "page"), so one calibrated reading in
//! millivolts names at most one button per ladder. The X3 and the X4 share this
//! wiring, so the tables are not device-gated.
//!
//! The tables live here rather than beside the ADC I/O because two callers must
//! agree on them: the input task, which classifies every poll, and the
//! boot-time recovery check, which runs before that task exists. Deriving
//! [`recovery_combo_held`] from the same tables the input loop reads is what
//! keeps a recalibrated band from silently moving the escape hatch off the
//! buttons it documents.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareButton {
    Back,
    Confirm,
    Left,
    Right,
    Up,
    Down,
}

/// One inclusive millivolt window on a ladder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Band {
    pub min: u16,
    pub max: u16,
    pub button: HardwareButton,
}

/// Front-button ladder on GPIO1. These bands scale Adafruit's current 16-bit
/// CircuitPython X4 thresholds to the 12-bit esp-hal ADC reads.
pub const NAV: &[Band] = &[
    Band {
        min: 2400,
        max: 2700,
        button: HardwareButton::Back,
    },
    Band {
        min: 1800,
        max: 2150,
        button: HardwareButton::Confirm,
    },
    Band {
        min: 1000,
        max: 1250,
        button: HardwareButton::Left,
    },
    Band {
        min: 0,
        max: 100,
        button: HardwareButton::Right,
    },
];

/// Side-button ladder on GPIO2, scaled from the same thresholds.
pub const PAGE: &[Band] = &[
    Band {
        min: 1500,
        max: 1800,
        button: HardwareButton::Up,
    },
    Band {
        min: 0,
        max: 100,
        button: HardwareButton::Down,
    },
];

/// The button a calibrated reading names, or `None` between bands (no press).
pub fn classify(value: u16, table: &[Band]) -> Option<HardwareButton> {
    for band in table {
        if value >= band.min && value <= band.max {
            return Some(band.button);
        }
    }
    None
}

/// True when the boot-time recovery combo — `Back` on the front ladder plus
/// `Up` on the side ladder — is held, given one calibrated reading from each.
///
/// The two buttons sit on different ladders, which is the only kind of
/// two-button combo a resistive ladder can report at once: two presses sharing
/// a pin collapse into a single reading that names neither.
pub fn recovery_combo_held(nav_mv: u16, page_mv: u16) -> bool {
    classify(nav_mv, NAV) == Some(HardwareButton::Back)
        && classify(page_mv, PAGE) == Some(HardwareButton::Up)
}

const DEBOUNCE_TICKS: u8 = 2;

// About 480 ms at the C3 input task's 15 ms poll interval.
const REPEAT_COOLDOWN_TICKS: u8 = 32;

/// A debounced ladder press or an elapsed repeat interval for that key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StableEvent {
    Pressed(HardwareButton),
    Repeated(HardwareButton),
}

/// Debounce one ADC ladder without binding physical keys to UI actions.
/// X4 confirms a press with a prompt second ADC reading and uses a longer
/// release debounce. X3 confirms both edges on the regular poll cadence.
pub struct StableButton<const FAST_PRESS: bool> {
    candidate: Option<HardwareButton>,
    current: Option<HardwareButton>,
    ticks: u8,
    cooldown: u8,
}

impl<const FAST_PRESS: bool> Default for StableButton<FAST_PRESS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const FAST_PRESS: bool> StableButton<FAST_PRESS> {
    pub const fn new() -> Self {
        Self {
            candidate: None,
            current: None,
            ticks: 0,
            cooldown: 0,
        }
    }

    /// Whether `next`, read with no button down, starts a press that one
    /// more reading can confirm straight away.
    pub fn starts_press(&self, next: Option<HardwareButton>) -> bool {
        FAST_PRESS && self.current.is_none() && next.is_some()
    }

    /// The poll's reading `first` and the reading taken just after it: a
    /// press when they agree, otherwise the later one as an ordinary poll.
    pub fn confirm(
        &mut self,
        first: Option<HardwareButton>,
        again: Option<HardwareButton>,
    ) -> Option<StableEvent> {
        let (Some(button), true) = (first, again == first) else {
            return self.update(again);
        };
        self.cooldown = REPEAT_COOLDOWN_TICKS;
        self.candidate = Some(button);
        self.current = Some(button);
        self.ticks = DEBOUNCE_TICKS;
        Some(StableEvent::Pressed(button))
    }

    pub fn update(&mut self, next: Option<HardwareButton>) -> Option<StableEvent> {
        self.cooldown = self.cooldown.saturating_sub(1);
        if next == self.candidate {
            self.ticks = self.ticks.saturating_add(1);
        } else {
            self.candidate = next;
            self.ticks = 1;
        }

        let needed = if self.candidate.is_none() {
            if FAST_PRESS {
                3
            } else {
                DEBOUNCE_TICKS
            }
        } else {
            DEBOUNCE_TICKS
        };
        if self.ticks < needed {
            return None;
        }

        if self.candidate != self.current {
            self.current = self.candidate;
            if let Some(current) = self.current {
                self.cooldown = REPEAT_COOLDOWN_TICKS;
                return Some(StableEvent::Pressed(current));
            }
            self.cooldown = 0;
            return None;
        }

        let current = self.current?;
        if self.cooldown > 0 {
            return None;
        }
        self.cooldown = REPEAT_COOLDOWN_TICKS;
        Some(StableEvent::Repeated(current))
    }
}

/// The middle of three readings. Rejects a single noisy sample without the
/// latency of averaging across a window.
pub fn median3(a: u16, b: u16, c: u16) -> u16 {
    a.max(b).min(a.min(b).max(c))
}

/// What the confirmer wants the caller to do after a poll.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComboVerdict {
    /// The combo has been held long enough; act on it.
    Confirmed,
    /// Wait [`ComboConfirmer::POLL_MS`] and poll again.
    KeepPolling,
    /// The budget ran out without a confirmed hold; carry on booting.
    GaveUp,
}

/// Confirms that the recovery combo is genuinely *held*, across a span of time
/// rather than at one instant.
///
/// A single reading can land mid-transition while the ADC settles, and the
/// switch it arms is a reboot into another slot — so a run of consecutive
/// in-band readings is required, and any reading that isn't the combo resets
/// the run. The state machine is kept apart from the ADC so the timing
/// behaviour is host-testable.
///
/// FreeInk's `RecoveryBoot` polls 16 times for 5 consecutive holds at ~6 ms,
/// but most of that budget covers `InputManager`'s debounce state machine
/// warming up, which reading the ADC directly doesn't have. The shorter budget
/// here still spans [`ComboConfirmer::CONFIRM_WINDOW_MS`] of continuous hold,
/// and gives up after [`ComboConfirmer::MAX_WINDOW_MS`] on an idle boot.
#[derive(Clone, Copy, Debug, Default)]
pub struct ComboConfirmer {
    consecutive: u8,
    polls: u8,
}

impl ComboConfirmer {
    /// Readings taken before giving up.
    pub const MAX_POLLS: u8 = 8;
    /// Consecutive in-band readings that confirm a hold.
    pub const CONFIRM_POLLS: u8 = 4;
    /// Gap the caller should leave between readings.
    pub const POLL_MS: u32 = 4;

    /// Milliseconds of continuous hold a confirmation actually observes.
    ///
    /// Derived, not asserted in prose: the first reading is taken immediately
    /// and the caller only delays *between* readings, so N readings span N-1
    /// gaps. Stating the window as a literal is how it drifted from the code
    /// before.
    pub const CONFIRM_WINDOW_MS: u32 = (Self::CONFIRM_POLLS as u32 - 1) * Self::POLL_MS;
    /// Worst case an idle boot spends here — the common path, including every
    /// deep-sleep wake, where the latency is felt.
    pub const MAX_WINDOW_MS: u32 = (Self::MAX_POLLS as u32 - 1) * Self::POLL_MS;

    pub const fn new() -> Self {
        Self {
            consecutive: 0,
            polls: 0,
        }
    }

    /// Feed one reading from each ladder.
    pub fn push(&mut self, nav_mv: u16, page_mv: u16) -> ComboVerdict {
        self.polls = self.polls.saturating_add(1);
        if recovery_combo_held(nav_mv, page_mv) {
            self.consecutive += 1;
            if self.consecutive >= Self::CONFIRM_POLLS {
                return ComboVerdict::Confirmed;
            }
        } else {
            self.consecutive = 0;
        }
        if self.polls >= Self::MAX_POLLS {
            ComboVerdict::GaveUp
        } else {
            ComboVerdict::KeepPolling
        }
    }

    /// How many consecutive holds have been seen, for logging a confirmation.
    pub fn consecutive(&self) -> u8 {
        self.consecutive
    }
}

/// Debounces the active-low Power button and turns holds into single presses.
///
/// Starts with `down: true` and `ticks: Self::DEBOUNCE_TICKS`: the press that
/// woke the device can still be held at the first samples. Initializing as a
/// confirmed hold ensures contact bounce during the wake hold cannot clear
/// `down` on a single released sample; release requires
/// [`Self::DEBOUNCE_TICKS`] consecutive released samples before a new press
/// can be detected.
#[derive(Clone, Copy, Debug)]
pub struct PowerEdge {
    ticks: u8,
    down: bool,
}

impl PowerEdge {
    pub const DEBOUNCE_TICKS: u8 = 2;

    pub const fn new() -> Self {
        Self {
            ticks: Self::DEBOUNCE_TICKS,
            down: true,
        }
    }

    /// Feed one raw active-low sample (`true` when GPIO3 is low). True on the
    /// sample that confirms a new press.
    pub fn sample(&mut self, raw_pressed: bool) -> bool {
        if raw_pressed {
            self.ticks = self.ticks.saturating_add(1).min(Self::DEBOUNCE_TICKS);
            if self.ticks == Self::DEBOUNCE_TICKS {
                let press = !self.down;
                self.down = true;
                return press;
            }
        } else {
            self.ticks = self.ticks.saturating_sub(1);
            if self.ticks == 0 {
                self.down = false;
            }
        }
        false
    }
}

impl Default for PowerEdge {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wake held past the input task's first samples is not a press across
    /// debounce warm-up or steady hold, and the first debounced press after a
    /// confirmed release is.
    #[test]
    fn a_power_hold_from_boot_is_not_a_press() {
        let mut edge = PowerEdge::new();
        // Contact bounce immediately upon boot does not clear the wake hold.
        assert!(!edge.sample(true));
        assert!(
            !edge.sample(false),
            "single-tick bounce does not clear hold"
        );
        assert!(!edge.sample(true), "bounce returning low does not fire");
        assert!(
            !edge.sample(true),
            "warm debounce does not re-fire held wake"
        );

        for _ in 0..100 {
            assert!(!edge.sample(true), "still the press that woke it");
        }
        // A single high sample from contact bounce while held does not clear
        // the wake hold; two consecutive high samples confirm release.
        assert!(!edge.sample(false));
        assert!(!edge.sample(true), "single-tick bounce does not re-fire");
        assert!(!edge.sample(false));
        assert!(!edge.sample(false), "release confirmed at zero ticks");

        // Fresh press requires DEBOUNCE_TICKS low samples.
        assert!(!edge.sample(true), "first low sample warms up debounce");
        assert!(
            edge.sample(true),
            "second low sample confirms a fresh press"
        );
        assert!(!edge.sample(true), "one press per hold");
        assert!(!edge.sample(false));
        assert!(!edge.sample(false));
        assert!(!edge.sample(true));
        assert!(edge.sample(true));
    }

    /// A boot with the button up clears wake suppression on confirmed
    /// release and reports the first debounced press.
    #[test]
    fn the_first_press_after_an_idle_boot_counts() {
        let mut edge = PowerEdge::new();
        assert!(!edge.sample(false));
        assert!(
            !edge.sample(false),
            "two idle samples confirm release from boot hold"
        );
        assert!(!edge.sample(true), "single low sample does not fire");
        assert!(!edge.sample(false), "noise spike decays back to idle");
        assert!(!edge.sample(true));
        assert!(edge.sample(true));
    }

    /// Mid-band readings for a button, for tests that want a definite press.
    fn center(table: &[Band], button: HardwareButton) -> u16 {
        let band = table
            .iter()
            .find(|b| b.button == button)
            .expect("button is on this ladder");
        band.min + (band.max - band.min) / 2
    }

    #[test]
    fn classify_is_inclusive_at_both_edges() {
        for table in [NAV, PAGE] {
            for band in table {
                assert_eq!(classify(band.min, table), Some(band.button));
                assert_eq!(classify(band.max, table), Some(band.button));
            }
        }
    }

    #[test]
    fn bands_on_a_ladder_never_overlap() {
        for table in [NAV, PAGE] {
            for (i, a) in table.iter().enumerate() {
                for b in &table[i + 1..] {
                    assert!(
                        a.max < b.min || b.max < a.min,
                        "{:?} and {:?} overlap",
                        a.button,
                        b.button
                    );
                }
            }
        }
    }

    #[test]
    fn gaps_between_bands_are_no_press() {
        // 1251..1799 sits between Left and Confirm on the nav ladder.
        assert_eq!(classify(1300, NAV), None);
        // 101..1499 sits between Down and Up on the page ladder.
        assert_eq!(classify(900, PAGE), None);
    }

    #[test]
    fn combo_holds_when_both_ladders_read_their_button() {
        let nav = center(NAV, HardwareButton::Back);
        let page = center(PAGE, HardwareButton::Up);
        assert!(recovery_combo_held(nav, page));
    }

    #[test]
    fn combo_needs_both_halves() {
        let back = center(NAV, HardwareButton::Back);
        let up = center(PAGE, HardwareButton::Up);
        // An idle ladder reads well above every band.
        let idle = 3000;
        assert!(!recovery_combo_held(back, idle));
        assert!(!recovery_combo_held(idle, up));
        assert!(!recovery_combo_held(idle, idle));
    }

    #[test]
    fn other_presses_are_not_the_combo() {
        let up = center(PAGE, HardwareButton::Up);
        let down = center(PAGE, HardwareButton::Down);
        for other in [
            HardwareButton::Confirm,
            HardwareButton::Left,
            HardwareButton::Right,
        ] {
            assert!(!recovery_combo_held(center(NAV, other), up));
        }
        assert!(!recovery_combo_held(
            center(NAV, HardwareButton::Back),
            down
        ));
    }

    /// An idle boot must not trip the hatch. The nav ladder rests high (no
    /// press pulls it down), so sweep everything above the Back band.
    #[test]
    fn idle_nav_readings_never_hold_the_combo() {
        let up = center(PAGE, HardwareButton::Up);
        for nav_mv in 2701..=3300u16 {
            assert!(!recovery_combo_held(nav_mv, up), "nav {nav_mv} tripped");
        }
    }

    #[test]
    fn median3_picks_the_middle_reading() {
        assert_eq!(median3(1, 2, 3), 2);
        assert_eq!(median3(3, 1, 2), 2);
        assert_eq!(median3(2, 3, 1), 2);
        // Ties collapse to the repeated value, not the outlier.
        assert_eq!(median3(5, 5, 1), 5);
        assert_eq!(median3(1, 1, 5), 1);
        assert_eq!(median3(7, 7, 7), 7);
    }

    #[test]
    fn median3_matches_a_sorted_reference() {
        for a in 0..12u16 {
            for b in 0..12u16 {
                for c in 0..12u16 {
                    let mut sorted = [a, b, c];
                    sorted.sort_unstable();
                    assert_eq!(median3(a, b, c), sorted[1], "median3({a},{b},{c})");
                }
            }
        }
    }

    // --- Confirming a held combo -------------------------------------------

    /// A reading pair for a held combo, and one for an idle ladder.
    fn held() -> (u16, u16) {
        (
            center(NAV, HardwareButton::Back),
            center(PAGE, HardwareButton::Up),
        )
    }
    fn idle() -> (u16, u16) {
        (3000, 3000)
    }

    /// Drive the confirmer over a scripted sequence of polls, as the boot loop
    /// would. `true` means the combo reads held on that poll.
    fn run(script: &[bool]) -> ComboVerdict {
        let mut confirmer = ComboConfirmer::new();
        let mut verdict = ComboVerdict::KeepPolling;
        for &is_held in script {
            let (nav, page) = if is_held { held() } else { idle() };
            verdict = confirmer.push(nav, page);
            if verdict != ComboVerdict::KeepPolling {
                break;
            }
        }
        verdict
    }

    /// The window each constant claims must be the window the poll sequence
    /// actually produces. N readings are separated by N-1 delays, so asserting
    /// the elapsed time against a hand-written literal is what caught this
    /// being off by one interval.
    #[test]
    fn the_stated_windows_match_the_poll_sequence() {
        // Replay the caller's loop, accumulating the delays it would take.
        let mut confirmer = ComboConfirmer::new();
        let (nav, page) = held();
        let mut elapsed = 0;
        loop {
            match confirmer.push(nav, page) {
                ComboVerdict::Confirmed => break,
                ComboVerdict::GaveUp => panic!("a steady hold must confirm"),
                ComboVerdict::KeepPolling => elapsed += ComboConfirmer::POLL_MS,
            }
        }
        assert_eq!(elapsed, ComboConfirmer::CONFIRM_WINDOW_MS);
        assert_eq!(ComboConfirmer::CONFIRM_WINDOW_MS, 12);

        let mut confirmer = ComboConfirmer::new();
        let (nav, page) = idle();
        let mut elapsed = 0;
        loop {
            match confirmer.push(nav, page) {
                ComboVerdict::GaveUp => break,
                ComboVerdict::Confirmed => panic!("an idle ladder must not confirm"),
                ComboVerdict::KeepPolling => elapsed += ComboConfirmer::POLL_MS,
            }
        }
        assert_eq!(elapsed, ComboConfirmer::MAX_WINDOW_MS);
        assert_eq!(ComboConfirmer::MAX_WINDOW_MS, 28);
    }

    fn assert_hold_release<const FAST_PRESS: bool>() {
        let mut stable = StableButton::<FAST_PRESS>::new();
        // Raw Confirm can mean Next after the reader's mapping is applied.
        let button = Some(HardwareButton::Confirm);
        let press = if stable.starts_press(button) {
            stable.confirm(button, button)
        } else {
            assert_eq!(stable.update(button), None);
            stable.update(button)
        };
        assert_eq!(press, Some(StableEvent::Pressed(HardwareButton::Confirm)));

        for _ in 0..2 {
            for _ in 1..REPEAT_COOLDOWN_TICKS {
                assert_eq!(stable.update(button), None);
            }
            assert_eq!(
                stable.update(button),
                Some(StableEvent::Repeated(HardwareButton::Confirm))
            );
        }
        for _ in 1..REPEAT_COOLDOWN_TICKS {
            assert_eq!(stable.update(button), None);
        }
        // Release on the poll that was due to repeat, before release debounce
        // has settled. It must suppress the repeat immediately.
        for _ in 0..REPEAT_COOLDOWN_TICKS {
            assert_eq!(stable.update(None), None);
        }
    }

    #[test]
    fn bezel_hold_repeats_at_the_poll_cadence_and_release_stops_it() {
        assert_hold_release::<false>();
        assert_hold_release::<true>();
    }

    #[test]
    fn a_steady_hold_confirms_on_the_fourth_poll() {
        let mut confirmer = ComboConfirmer::new();
        let (nav, page) = held();
        for _ in 1..ComboConfirmer::CONFIRM_POLLS {
            assert_eq!(confirmer.push(nav, page), ComboVerdict::KeepPolling);
        }
        assert_eq!(confirmer.push(nav, page), ComboVerdict::Confirmed);
        assert_eq!(confirmer.consecutive(), ComboConfirmer::CONFIRM_POLLS);
    }

    #[test]
    fn an_idle_boot_gives_up_within_the_budget() {
        assert_eq!(run(&[false; 8]), ComboVerdict::GaveUp);
    }

    /// The failure the confirm loop exists to fix: the first readings land
    /// mid-transition while the ADC settles, but the button really is held.
    #[test]
    fn a_hold_still_confirms_after_unsettled_first_readings() {
        assert_eq!(
            run(&[false, false, true, true, true, true]),
            ComboVerdict::Confirmed
        );
    }

    /// The failure it exists to prevent: a transient that never becomes a hold.
    #[test]
    fn a_transient_blip_never_confirms() {
        assert_eq!(
            run(&[true, false, true, false, true, false, true, false]),
            ComboVerdict::GaveUp
        );
    }

    #[test]
    fn an_interrupted_run_starts_the_count_over() {
        // Two holds, a break, then four: the first two don't carry over, so
        // confirmation comes from the second run, on poll 7 rather than poll 6.
        let mut confirmer = ComboConfirmer::new();
        let (nav, page) = held();
        let (idle_nav, idle_page) = idle();
        assert_eq!(confirmer.push(nav, page), ComboVerdict::KeepPolling);
        assert_eq!(confirmer.push(nav, page), ComboVerdict::KeepPolling);
        assert_eq!(
            confirmer.push(idle_nav, idle_page),
            ComboVerdict::KeepPolling
        );
        assert_eq!(confirmer.consecutive(), 0, "the break must reset the run");
        for _ in 1..ComboConfirmer::CONFIRM_POLLS {
            assert_eq!(confirmer.push(nav, page), ComboVerdict::KeepPolling);
        }
        assert_eq!(confirmer.push(nav, page), ComboVerdict::Confirmed);
    }

    #[test]
    fn a_hold_arriving_too_late_is_not_confirmed() {
        // Held only for the last two polls of the budget.
        assert_eq!(
            run(&[false, false, false, false, false, false, true, true]),
            ComboVerdict::GaveUp
        );
    }

    #[test]
    fn confirmation_never_needs_more_than_the_budget() {
        // Whatever the script, the confirmer answers within MAX_POLLS pushes.
        let mut confirmer = ComboConfirmer::new();
        let (nav, page) = idle();
        for i in 1..=ComboConfirmer::MAX_POLLS {
            let verdict = confirmer.push(nav, page);
            if i == ComboConfirmer::MAX_POLLS {
                assert_eq!(verdict, ComboVerdict::GaveUp);
            } else {
                assert_eq!(verdict, ComboVerdict::KeepPolling);
            }
        }
    }
}
