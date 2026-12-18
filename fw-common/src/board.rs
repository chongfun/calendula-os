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
    /// Optional Wi-Fi maximum TX power cap in quarter-dBm units (e.g. `Some(68)`
    /// for 17 dBm).
    pub wifi_max_tx_power_qdbm: Option<i8>,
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
    use crate::pad::{epd_reset_sleep_level, HoldCapability, PadHoldSpec, PadLevel, Polarity};

    #[test]
    fn board_capabilities_distinguish_x4_pro_and_sticky_profiles() {
        let x4_pro = BoardCapabilities {
            has_frontlight: true,
            has_home_key: true,
            #[cfg(feature = "touch-ui")]
            input_model: UiInputModel::TouchFirst,
            wifi_max_tx_power_qdbm: None,
        };
        let sticky = BoardCapabilities {
            has_frontlight: false,
            has_home_key: false,
            #[cfg(feature = "touch-ui")]
            input_model: UiInputModel::TouchFirst,
            wifi_max_tx_power_qdbm: Some(68),
        };

        assert!(x4_pro.has_frontlight);
        assert!(x4_pro.has_home_key);
        assert_eq!(x4_pro.wifi_max_tx_power_qdbm, None);

        assert!(!sticky.has_frontlight);
        assert!(!sticky.has_home_key);
        #[cfg(feature = "touch-ui")]
        assert_eq!(sticky.input_model, UiInputModel::TouchFirst);
        assert_eq!(sticky.wifi_max_tx_power_qdbm, Some(68));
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
    fn pad_hold_contracts_match_x4_pro_and_sticky_rail_policies() {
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

        // Sticky: gated EPD supply (reset held LOW) + active-high rails (held LOW) + latches (HIGH).
        assert_eq!(epd_reset_sleep_level(true), PadLevel::Low);
        let sticky_epd_rst = PadHoldSpec::epd_reset(17, true, HoldCapability::RetainedInDeepSleep);
        let sticky_latch = PadHoldSpec::retained_active(
            45,
            Polarity::ActiveHigh,
            HoldCapability::RetainedInDeepSleep,
        );
        let sticky_sd_en = PadHoldSpec::rail_enable(
            10,
            Polarity::ActiveHigh,
            HoldCapability::RetainedInDeepSleep,
        );
        assert_eq!(sticky_epd_rst.sleep_level, PadLevel::Low);
        assert_eq!(sticky_latch.sleep_level, PadLevel::High);
        assert_eq!(sticky_sd_en.sleep_level, PadLevel::Low);
    }
}
