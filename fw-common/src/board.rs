//! Board capability contracts and MCU-neutral hardware-edge primitives shared
//! across firmware targets and host tests.

use app_core::touch::TouchPoint;
use app_core::Button;
#[cfg(feature = "touch-ui")]
use app_core::UiInputModel;

/// Static capability profile of a firmware board build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardCapabilities {
    /// Whether the board drives a controllable frontlight.
    pub has_frontlight: bool,
    /// Whether the board has a capacitive/physical Home key.
    pub has_home_key: bool,
    /// Primary UI interaction model (`TouchFirst` vs. `BezelKeys`).
    #[cfg(feature = "touch-ui")]
    pub input_model: UiInputModel,
    /// The most the Wi-Fi radio may transmit with, or `None` for its default.
    pub wifi_max_tx_power: Option<QuarterDbm>,
}

impl BoardCapabilities {
    pub const X4_PRO: Self = Self {
        has_frontlight: true,
        has_home_key: true,
        #[cfg(feature = "touch-ui")]
        input_model: UiInputModel::TouchFirst,
        wifi_max_tx_power: None,
    };

    /// The reTerminal Sticky.
    pub const STICKY: Self = Self {
        has_frontlight: false,
        has_home_key: false,
        #[cfg(feature = "touch-ui")]
        input_model: UiInputModel::TouchFirst,
        // As in Seeed's firmware, against heat near the card slot.
        wifi_max_tx_power: Some(QuarterDbm::from_dbm(17)),
    };
}

/// A transmit power in the unit the radio driver takes, a quarter of a dBm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct QuarterDbm(i8);

impl QuarterDbm {
    /// A constant that does not fit fails the build.
    pub const fn from_dbm(dbm: i8) -> Self {
        match dbm.checked_mul(4) {
            Some(quarters) => Self(quarters),
            None => panic!("transmit power is out of range"),
        }
    }

    pub const fn from_quarters(quarters: i8) -> Self {
        Self(quarters)
    }

    pub const fn quarters(self) -> i8 {
        self.0
    }
}

/// What came of a board's Wi-Fi transmit cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxPowerCap<E> {
    /// The board declares no cap, so the radio was not touched.
    RadioDefault,
    /// The radio took the cap and reports `radio` back, which can be lower,
    /// because it does not have every step.
    Capped {
        asked: QuarterDbm,
        radio: QuarterDbm,
    },
    /// The radio took the cap and does not say what it uses.
    Unconfirmed {
        asked: QuarterDbm,
    },
    /// The radio took the cap and still reports more than it.
    Exceeded {
        asked: QuarterDbm,
        radio: QuarterDbm,
    },
    Refused(E),
}

/// Give the radio a board's transmit cap. The radio only takes one while it is
/// running, and may forget it when it stops, so this follows every start.
pub fn apply_tx_power_cap<E>(
    cap: Option<QuarterDbm>,
    set: impl FnOnce(QuarterDbm) -> Result<(), E>,
    read_back: impl FnOnce() -> Option<QuarterDbm>,
) -> TxPowerCap<E> {
    let Some(asked) = cap else {
        return TxPowerCap::RadioDefault;
    };
    if let Err(error) = set(asked) {
        return TxPowerCap::Refused(error);
    }
    match read_back() {
        None => TxPowerCap::Unconfirmed { asked },
        Some(radio) if radio > asked => TxPowerCap::Exceeded { asked, radio },
        Some(radio) => TxPowerCap::Capped { asked, radio },
    }
}

/// Board-neutral frontlight actuator seam for shared runtime and upload tasks.
pub trait FrontlightControl {
    /// Apply `brightness_pct` and `warmth_pct` (`0..=100`).
    fn set(&mut self, brightness_pct: u8, warmth_pct: u8);

    /// Turn the frontlight off (`0`, `0`).
    fn off(&mut self) {
        self.set(0, 0);
    }
}

/// Zero-sized no-op frontlight controller for boards without a frontlight.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoFrontlight;

impl FrontlightControl for NoFrontlight {
    fn set(&mut self, _brightness_pct: u8, _warmth_pct: u8) {}
}

/// Debouncer and auto-repeater for active-low/digital GPIO buttons sampled on
/// a fixed polling cadence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DigitalButton {
    debounce_ticks: u8,
    repeat_cooldown: u8,
}

impl DigitalButton {
    /// Consecutive pressed polls required to accept a press edge.
    pub const DEBOUNCE_TICKS: u8 = 2;
    /// Held polls between initial press (or repeat) and the next repeat fire.
    pub const REPEAT_TICKS: u8 = 32;

    /// Creates a released button debouncer.
    pub const fn new() -> Self {
        Self {
            debounce_ticks: 0,
            repeat_cooldown: 0,
        }
    }

    /// Samples the current raw pressed state and returns `true` on the
    /// debounced press edge and each auto-repeat tick while held.
    pub fn poll(&mut self, raw_pressed: bool) -> bool {
        if !raw_pressed {
            self.debounce_ticks = 0;
            self.repeat_cooldown = 0;
            return false;
        }
        if self.debounce_ticks < Self::DEBOUNCE_TICKS {
            self.debounce_ticks += 1;
            if self.debounce_ticks == Self::DEBOUNCE_TICKS {
                self.repeat_cooldown = Self::REPEAT_TICKS;
                return true;
            }
            return false;
        }
        if self.repeat_cooldown > 0 {
            self.repeat_cooldown -= 1;
            if self.repeat_cooldown == 0 {
                self.repeat_cooldown = Self::REPEAT_TICKS;
                return true;
            }
        }
        false
    }
}

/// What one press of a shared Confirm and Power key asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmPowerEvent {
    /// A short press, reported when the key comes up.
    Confirm,
    /// A hold, reported once while the key is still down.
    Power,
}

/// Tells a click from a hold on a key that is both Confirm and Power, polled
/// like [`DigitalButton`]. A key already down at the start, such as from the
/// press that switched the board on, reports nothing until it is released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfirmPowerButton {
    /// Debounced level.
    down: bool,
    /// Samples in a row that disagree with `down`.
    differing: u8,
    /// Polls since the debounced press. `None` once the press is used up.
    held: Option<u8>,
}

impl ConfirmPowerButton {
    /// Polls from the debounced press to [`ConfirmPowerEvent::Power`], about
    /// 400 ms at the 15 ms input cadence.
    pub const HOLD_TICKS: u8 = 27;

    pub const fn new() -> Self {
        Self {
            down: true,
            differing: 0,
            held: None,
        }
    }

    pub fn poll(&mut self, raw_pressed: bool) -> Option<ConfirmPowerEvent> {
        if raw_pressed != self.down {
            self.differing += 1;
            if self.differing < DigitalButton::DEBOUNCE_TICKS {
                return None;
            }
            self.down = raw_pressed;
            self.differing = 0;
            if raw_pressed {
                self.held = Some(0);
                return None;
            }
            return self.held.take().map(|_| ConfirmPowerEvent::Confirm);
        }
        self.differing = 0;
        let held = self.held.as_mut()?;
        *held += 1;
        if *held < Self::HOLD_TICKS {
            return None;
        }
        self.held = None;
        Some(ConfirmPowerEvent::Power)
    }
}

impl Default for ConfirmPowerButton {
    fn default() -> Self {
        Self::new()
    }
}

/// Board-neutral touch controller sample passed to the shared input task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchSample {
    /// Number of contacts reported in this frame.
    pub count: u8,
    /// First raw sensor coordinate when `count > 0`, or `None` for an explicit
    /// zero-contact lift report.
    pub raw_point: Option<TouchPoint>,
    /// Whether the capacitive/controller-backed Home key is currently pressed.
    pub home_key: bool,
}

/// Outcome of polling a board's touch controller, preserving the semantic
/// distinction between absent controller, idle poll, fresh report, and I/O error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPollResult {
    /// Board has no touch controller or the controller is currently unprobed.
    Unavailable,
    /// Controller answered cleanly with no fresh report (`INT`/status clear).
    NoReport,
    /// Controller emitted a fresh report (`raw_point: None` is an explicit lift).
    Sample(TouchSample),
    /// Bus or protocol error occurred during polling (cancel, never release).
    TransportError,
}

/// Physical button edges collected in one board poll tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicalPoll {
    /// Whether a debounced `Button::Power` press fired on this poll.
    pub power_pressed: bool,
    /// Non-power button events emitted on this poll, in order.
    pub buttons: [Option<Button>; 3],
    /// Number of populated entries in [`Self::buttons`].
    pub button_len: u8,
}

impl PhysicalPoll {
    /// Creates an empty poll result with optional `power_pressed` edge.
    pub const fn new(power_pressed: bool) -> Self {
        Self {
            power_pressed,
            buttons: [None; 3],
            button_len: 0,
        }
    }

    /// Appends a non-power button edge up to the fixed 3-button capacity.
    pub fn push_button(&mut self, button: Button) {
        let idx = usize::from(self.button_len);
        if idx < self.buttons.len() {
            self.buttons[idx] = Some(button);
            self.button_len += 1;
        }
    }

    /// Iterates over non-power button edges emitted on this poll.
    pub fn emitted_buttons(&self) -> impl Iterator<Item = Button> + '_ {
        let len = usize::from(self.button_len).min(self.buttons.len());
        self.buttons[..len].iter().filter_map(|btn| *btn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pad::{HoldCapability, PadHoldSpec, PadLevel, Polarity};
    use std::vec::Vec;

    #[test]
    fn board_capabilities_distinguish_x4_pro_and_sticky_profiles() {
        let x4_pro = BoardCapabilities::X4_PRO;
        let sticky = BoardCapabilities::STICKY;

        assert!(x4_pro.has_frontlight);
        assert!(x4_pro.has_home_key);
        #[cfg(feature = "touch-ui")]
        assert_eq!(x4_pro.input_model, UiInputModel::TouchFirst);
        assert_eq!(x4_pro.wifi_max_tx_power, None);

        assert!(!sticky.has_frontlight);
        assert!(!sticky.has_home_key);
        #[cfg(feature = "touch-ui")]
        assert_eq!(sticky.input_model, UiInputModel::TouchFirst);
        // The radio driver takes quarters of a dBm, so 17 dBm is 68.
        assert_eq!(sticky.wifi_max_tx_power.map(QuarterDbm::quarters), Some(68));
    }

    #[test]
    fn a_board_without_a_transmit_cap_leaves_the_radio_alone() {
        let result = apply_tx_power_cap::<()>(
            None,
            |_| panic!("the radio was given a cap"),
            || panic!("the radio was asked for its cap"),
        );
        assert_eq!(result, TxPowerCap::RadioDefault);
    }

    fn cap_and_read_back(asked: i8, radio: Option<i8>) -> TxPowerCap<()> {
        let taken = core::cell::Cell::new(None);
        let result = apply_tx_power_cap(
            Some(QuarterDbm::from_quarters(asked)),
            |power| {
                taken.set(Some(power.quarters()));
                Ok(())
            },
            || radio.map(QuarterDbm::from_quarters),
        );
        assert_eq!(taken.get(), Some(asked));
        result
    }

    #[test]
    fn a_transmit_cap_reaches_the_radio_and_is_read_back() {
        for radio in [66, 68] {
            assert_eq!(
                cap_and_read_back(68, Some(radio)),
                TxPowerCap::Capped {
                    asked: QuarterDbm::from_quarters(68),
                    radio: QuarterDbm::from_quarters(radio),
                }
            );
        }
        assert_eq!(
            cap_and_read_back(68, None),
            TxPowerCap::Unconfirmed {
                asked: QuarterDbm::from_quarters(68),
            }
        );
    }

    #[test]
    fn a_radio_that_stays_above_the_cap_is_not_reported_as_capped() {
        assert_eq!(
            cap_and_read_back(68, Some(69)),
            TxPowerCap::Exceeded {
                asked: QuarterDbm::from_quarters(68),
                radio: QuarterDbm::from_quarters(69),
            }
        );
    }

    #[test]
    fn a_refused_transmit_cap_is_not_read_back() {
        let result = apply_tx_power_cap(
            Some(QuarterDbm::from_dbm(17)),
            |_| Err("not started"),
            || panic!("the radio was asked for its cap"),
        );
        assert_eq!(result, TxPowerCap::Refused("not started"));
    }

    #[test]
    fn no_frontlight_is_zero_sized_noop() {
        assert_eq!(core::mem::size_of::<NoFrontlight>(), 0);
        let mut fl = NoFrontlight;
        fl.set(80, 50);
        fl.off();
    }

    #[test]
    fn digital_button_debounces_repeats_and_resets_on_release() {
        let mut btn = DigitalButton::new();

        // Single-tick glitch does not fire and resets on release.
        assert!(!btn.poll(true));
        assert!(!btn.poll(false));
        assert!(!btn.poll(true));

        // Second consecutive pressed poll fires the initial press edge.
        assert!(btn.poll(true));

        // Next REPEAT_TICKS - 1 held polls are silent, then repeat fires.
        for _ in 0..(DigitalButton::REPEAT_TICKS - 1) {
            assert!(!btn.poll(true));
        }
        assert!(btn.poll(true));

        // Release resets debounce/repeat state cleanly.
        assert!(!btn.poll(false));
        assert!(!btn.poll(true));
        assert!(btn.poll(true));
    }

    /// The events of `samples`, a list of (pressed, polls) runs.
    fn confirm_power_events(samples: &[(bool, usize)]) -> Vec<ConfirmPowerEvent> {
        let mut button = ConfirmPowerButton::new();
        samples
            .iter()
            .flat_map(|&(pressed, polls)| core::iter::repeat_n(pressed, polls))
            .filter_map(|pressed| button.poll(pressed))
            .collect()
    }

    #[test]
    fn a_click_confirms_on_release_and_a_hold_asks_for_power_once() {
        use ConfirmPowerEvent::{Confirm, Power};
        let hold = usize::from(ConfirmPowerButton::HOLD_TICKS);

        assert_eq!(confirm_power_events(&[(false, 5), (true, 10)]), []);
        assert_eq!(
            confirm_power_events(&[(false, 5), (true, 10), (false, 5)]),
            [Confirm]
        );
        // The last poll that is still a click, and the first that is a hold.
        assert_eq!(
            confirm_power_events(&[(false, 5), (true, hold + 1), (false, 5)]),
            [Confirm]
        );
        assert_eq!(
            confirm_power_events(&[(false, 5), (true, hold + 2)]),
            [Power]
        );
        // Letting go after a hold is not also a click, however long the hold.
        assert_eq!(
            confirm_power_events(&[(false, 5), (true, 600), (false, 5), (true, 5), (false, 5)]),
            [Power, Confirm]
        );
    }

    #[test]
    fn a_confirm_power_key_held_since_boot_waits_for_release() {
        assert_eq!(confirm_power_events(&[(true, 200), (false, 5)]), []);
        assert_eq!(
            confirm_power_events(&[(true, 200), (false, 5), (true, 5), (false, 5)]),
            [ConfirmPowerEvent::Confirm]
        );
    }

    #[test]
    fn a_confirm_power_key_ignores_single_poll_bounces() {
        assert_eq!(
            confirm_power_events(&[(false, 5), (true, 1), (false, 5)]),
            []
        );
        // A bounce at the start and at the end of one press is one click.
        assert_eq!(
            confirm_power_events(&[
                (false, 5),
                (true, 1),
                (false, 1),
                (true, 8),
                (false, 1),
                (true, 1),
                (false, 5)
            ]),
            [ConfirmPowerEvent::Confirm]
        );
    }

    #[test]
    fn physical_poll_preserves_order_and_bounds() {
        let mut poll = PhysicalPoll::new(true);
        poll.push_button(Button::PagePrevious);
        poll.push_button(Button::PageNext);
        poll.push_button(Button::Confirm);
        poll.push_button(Button::Back);

        assert!(poll.power_pressed);
        assert_eq!(poll.button_len, 3);
        let emitted: [Button; 3] = [Button::PagePrevious, Button::PageNext, Button::Confirm];
        let mut count = 0usize;
        for (idx, btn) in poll.emitted_buttons().enumerate() {
            assert_eq!(btn, emitted[idx]);
            count += 1;
        }
        assert_eq!(count, 3);
    }

    #[test]
    fn touch_poll_results_preserve_distinct_transport_states() {
        let lift = TouchPollResult::Sample(TouchSample {
            count: 0,
            raw_point: None,
            home_key: false,
        });
        let down = TouchPollResult::Sample(TouchSample {
            count: 1,
            raw_point: Some(TouchPoint::new(120, 240)),
            home_key: false,
        });

        assert_ne!(TouchPollResult::Unavailable, TouchPollResult::NoReport);
        assert_ne!(TouchPollResult::NoReport, lift);
        assert_ne!(TouchPollResult::TransportError, lift);
        assert_ne!(lift, down);
    }

    #[test]
    fn pad_hold_contracts_match_x4_pro_rail_policy() {
        // X4 Pro: ungated EPD supply (reset held HIGH) + active-low SD/touch rails (held HIGH).
        let x4_pro = [
            PadHoldSpec::epd_reset(14, false, HoldCapability::RetainedInDeepSleep),
            PadHoldSpec::rail_enable(5, Polarity::ActiveLow, HoldCapability::RetainedInDeepSleep),
            PadHoldSpec::rail_enable(2, Polarity::ActiveLow, HoldCapability::RetainedInDeepSleep),
        ];
        for spec in x4_pro {
            assert_eq!(spec.sleep_level, PadLevel::High);
            assert!(spec.is_retained());
        }
    }
}
