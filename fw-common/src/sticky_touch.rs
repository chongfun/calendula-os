//! The reTerminal Sticky's touch panel: how its coordinates map to the screen,
//! the order and timing of the steps that start its GT911, and what each read of
//! the running controller means.
//!
//! The panel transform comes from two Sticky drivers that agree. Seeed's
//! OSHW-reTerminal-Sticky (7b47ebec) and FreeInk's SDK (4aee76c9) both name the
//! SSD1677 RAM address that they write for a raw touch point. This firmware's
//! panel driver writes buffer column `nx` and row `ny` to RAM address
//! `(799 - nx, 479 - ny)`, which gives `nx = raw_y` and `ny = 479 - raw_x`.

use app_core::touch::{elapsed_ms, TouchPoint};
use app_core::DisplayOrientation;
use hal_ext::gt911::{self, TouchExtent, TouchTransform, MAX_CONTACTS};

use crate::board::{TouchPollResult, TouchSample};

/// The transform from raw touch coordinates to what the reader sees in
/// `orientation`. Both portrait holds draw through the same frame, and Settings
/// cannot select `PortraitButtonsRight`.
///
/// The SSD1677 path sets which way up the buffer is. A unit with the SSD2677 needs
/// its `fill_chunk` to agree.
pub const fn touch_transform(orientation: DisplayOrientation) -> TouchTransform {
    match orientation {
        DisplayOrientation::LandscapeButtonsBottom => TouchTransform::STICKY_LANDSCAPE_BOTTOM,
        DisplayOrientation::LandscapeButtonsTop => TouchTransform::STICKY_LANDSCAPE_TOP,
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            TouchTransform::STICKY_PORTRAIT
        }
    }
}

const fn map(transform: TouchTransform, raw: TouchPoint) -> TouchPoint {
    let point = transform.map_raw(gt911::TouchPoint { x: raw.x, y: raw.y });
    TouchPoint::new(point.x, point.y)
}

/// A raw touch point in the frame that the reader sees in `orientation`.
pub const fn map_touch_point(orientation: DisplayOrientation, raw: TouchPoint) -> TouchPoint {
    map(touch_transform(orientation), raw)
}

/// A raw touch point in the panel's own buffer coordinates.
pub const fn panel_point(raw: TouchPoint) -> TouchPoint {
    map(TouchTransform::STICKY_PANEL, raw)
}

/// One step of starting the controller. The interrupt line's level as reset
/// rises chooses the controller's I2C address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchStep {
    /// Hold reset low, let the interrupt line float and cut the rail.
    PowerOff,
    /// Turn the rail on with reset still low.
    PowerOn,
    /// Hold reset low and drive the interrupt line to this level.
    HoldReset { int_high: bool },
    /// Let reset go high.
    ReleaseReset,
    /// Drive the interrupt line low, which starts the controller's firmware.
    IntLow,
    /// Let the interrupt line float, since the controller drives it from here.
    IntFloat,
    /// Look for the controller on the bus. The caller reports a failure with
    /// [`TouchBringUp::failed`] and drops the [`TouchBringUp`] on success.
    Identify,
}

/// How long the board waits after each step before the next one. The rail, the
/// reset and the interrupt times are the ones in Seeed's `sticky_touch.cpp` and
/// `gt911.cpp`. The controller sets no upper limit on any of them.
const fn settle_ms(step: TouchStep) -> u32 {
    match step {
        TouchStep::PowerOff => 100,
        TouchStep::PowerOn => 250,
        TouchStep::HoldReset { .. } => 20,
        TouchStep::ReleaseReset => 10,
        TouchStep::IntLow => 60,
        TouchStep::IntFloat => 50,
        TouchStep::Identify => 0,
    }
}

/// Resets in one round, before the rail is cut and the round starts again.
pub const RESETS_PER_ROUND: u8 = 3;
/// How long the rail stays off after a round that found nothing.
pub const RETRY_AFTER_MS: u32 = 30_000;

/// Hands out the steps that start the controller, each once its time has come.
/// The input task asks on every poll, so the keys work while the controller
/// starts and while it is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchBringUp {
    next: TouchStep,
    /// When the last step ran, and how long the board has to wait after it.
    last_ms: u32,
    wait_ms: u32,
    resets: u8,
}

impl TouchBringUp {
    /// Starts with the rail off and reset low, which is how the board boots.
    pub const fn new(now_ms: u32) -> Self {
        Self {
            next: TouchStep::PowerOn,
            last_ms: now_ms,
            wait_ms: 0,
            resets: 0,
        }
    }

    /// Starts by cutting the rail of a controller that stopped answering.
    pub const fn restart(now_ms: u32) -> Self {
        Self {
            next: TouchStep::PowerOff,
            ..Self::new(now_ms)
        }
    }

    /// The interrupt level of the current reset. The level changes with every
    /// reset, in case the board ties the line or the chip ignores it.
    pub const fn int_high(&self) -> bool {
        self.resets % 2 == 1
    }

    /// The step to run now, or `None` while the last one settles.
    pub fn poll(&mut self, now_ms: u32) -> Option<TouchStep> {
        if elapsed_ms(now_ms, self.last_ms) < self.wait_ms {
            return None;
        }
        let step = self.next;
        self.last_ms = now_ms;
        self.wait_ms = settle_ms(step);
        self.next = match step {
            TouchStep::PowerOff => TouchStep::PowerOn,
            TouchStep::PowerOn => self.hold_reset(),
            TouchStep::HoldReset { .. } => TouchStep::ReleaseReset,
            TouchStep::ReleaseReset => TouchStep::IntLow,
            TouchStep::IntLow => TouchStep::IntFloat,
            TouchStep::IntFloat | TouchStep::Identify => TouchStep::Identify,
        };
        Some(step)
    }

    const fn hold_reset(&self) -> TouchStep {
        TouchStep::HoldReset {
            int_high: self.int_high(),
        }
    }

    /// Records that [`TouchStep::Identify`] found no controller. Returns true
    /// when that ended a round. The caller then runs [`TouchStep::PowerOff`]
    /// itself, and the next round starts after [`RETRY_AFTER_MS`].
    pub fn failed(&mut self, now_ms: u32) -> bool {
        self.resets += 1;
        if self.resets < RESETS_PER_ROUND {
            self.next = self.hold_reset();
            return false;
        }
        *self = Self {
            wait_ms: RETRY_AFTER_MS,
            ..Self::new(now_ms)
        };
        true
    }
}

/// Failed reads in a row before the controller is started again from a cold rail.
pub const LOST_AFTER: u8 = 10;

/// A raw point moved to the range of the Sticky's sensor. `None` when the point is
/// more than an eighth past the controller's own `extent`. Such a point is not a
/// finger, and a clamp would make it a tap in a corner.
fn sensor_point(extent: TouchExtent, raw: gt911::TouchPoint) -> Option<TouchPoint> {
    let near = |value: u16, extent: u16| value <= extent.saturating_add(extent / 8);
    if !near(raw.x, extent.x) || !near(raw.y, extent.y) {
        return None;
    }
    let point = extent.rescale(raw, TouchTransform::STICKY_EXTENT);
    Some(TouchPoint::new(point.x, point.y))
}

/// What the board got from one read of the running controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchRead {
    /// A line of the idle bus was low, so the board did not read. The pull-ups are
    /// on the controller's rail, and a read on such a bus can block for 50 ms.
    BusLow,
    Failed,
    NoReport,
    Report(gt911::TouchSample),
}

/// Turns the reads of a controller that has started into poll results, and tells
/// when the controller is lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunningTouch {
    extent: TouchExtent,
    failures: u8,
    /// The track ID of the finger on the glass.
    track: Option<u8>,
}

impl RunningTouch {
    /// Also returns the result to report before the first read. That result is a
    /// lift, because a restarted controller never reports the lift of a finger that
    /// was down when it stopped. The failed reads before a restart have canceled
    /// that finger's gesture, so the lift cannot be a tap.
    pub const fn start(extent: TouchExtent) -> (Self, TouchPollResult) {
        let running = Self {
            extent,
            failures: 0,
            track: None,
        };
        let lift = TouchPollResult::Sample(TouchSample {
            count: 0,
            raw_point: None,
            home_key: false,
        });
        (running, lift)
    }

    pub fn result(&mut self, read: TouchRead) -> TouchPollResult {
        let result = match read {
            TouchRead::BusLow => {
                self.failures = LOST_AFTER;
                return TouchPollResult::TransportError;
            }
            TouchRead::Failed => None,
            TouchRead::NoReport => Some(TouchPollResult::NoReport),
            TouchRead::Report(report) => self.sample(report).map(TouchPollResult::Sample),
        };
        self.failures = match result {
            Some(_) => 0,
            None => self.failures.saturating_add(1),
        };
        result.unwrap_or(TouchPollResult::TransportError)
    }

    /// Whether the caller has to start the controller again.
    pub const fn is_lost(&self) -> bool {
        self.failures >= LOST_AFTER
    }

    /// `None` for a report that the controller cannot mean.
    fn sample(&mut self, report: gt911::TouchSample) -> Option<TouchSample> {
        if report.count > MAX_CONTACTS {
            return None;
        }
        let raw_point = match report.raw_point {
            Some(raw) => Some(sensor_point(self.extent, raw)?),
            None => None,
        };
        // A new track ID without a lift means that one finger left and another
        // landed between two reads. The two points are not one swipe, so the
        // recognizer gets them as two contacts.
        let changed = matches!((self.track, report.track_id), (Some(old), Some(new)) if old != new);
        self.track = report.track_id;
        Some(TouchSample {
            count: if changed {
                report.count.max(2)
            } else {
                report.count
            },
            raw_point,
            home_key: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::touch_frame::TouchFrameStore;
    use crate::TouchPollController;
    use app_core::touch::{
        GestureEvent, HitMap, HitTarget, Rect, SwipeDirection, SwipePolicy, TouchModal, UiAction,
    };
    use app_core::AppView;
    use display::fb::FbFrame;
    use std::vec::Vec;

    const ORIENTATIONS: [DisplayOrientation; 4] = [
        DisplayOrientation::LandscapeButtonsBottom,
        DisplayOrientation::LandscapeButtonsTop,
        DisplayOrientation::PortraitButtonsLeft,
        DisplayOrientation::PortraitButtonsRight,
    ];

    fn frame(orientation: DisplayOrientation) -> FbFrame {
        ui::app_render::fb_frame(orientation)
    }

    /// What the sensor reports for a finger on this pixel of the drawn frame.
    /// It goes through the display's own map, so a transform that disagrees with
    /// the display fails.
    fn finger_on(orientation: DisplayOrientation, x: u16, y: u16) -> TouchPoint {
        let (nx, ny) = frame(orientation)
            .map_to_native(usize::from(x), usize::from(y))
            .unwrap();
        TouchPoint::new(479 - ny as u16, nx as u16)
    }

    #[test]
    fn every_sensor_point_lands_on_the_pixel_the_display_draws_there() {
        for orientation in ORIENTATIONS {
            for x in 0..480 {
                for y in 0..800 {
                    let raw = TouchPoint::new(x, y);
                    let panel = panel_point(raw);
                    let drawn = frame(orientation)
                        .native_to_frame(usize::from(panel.x), usize::from(panel.y))
                        .unwrap();
                    let mapped = map_touch_point(orientation, raw);
                    assert_eq!((usize::from(mapped.x), usize::from(mapped.y)), drawn);
                }
            }
        }
    }

    #[test]
    fn corners_edges_and_center_have_the_expected_raw_points() {
        use DisplayOrientation::*;
        // Logical point, raw point.
        let portrait = [
            ((0, 0), (0, 799)),
            ((479, 0), (479, 799)),
            ((0, 799), (0, 0)),
            ((479, 799), (479, 0)),
            ((240, 0), (240, 799)),
            ((240, 799), (240, 0)),
            ((0, 400), (0, 399)),
            ((479, 400), (479, 399)),
            ((240, 400), (240, 399)),
        ];
        let bottom = [
            ((0, 0), (0, 0)),
            ((799, 0), (0, 799)),
            ((0, 479), (479, 0)),
            ((799, 479), (479, 799)),
            ((400, 0), (0, 400)),
            ((400, 479), (479, 400)),
            ((0, 240), (240, 0)),
            ((799, 240), (240, 799)),
            ((400, 240), (240, 400)),
        ];
        let top = bottom.map(|((x, y), raw)| ((799 - x, 479 - y), raw));
        for (orientation, points) in [
            (PortraitButtonsLeft, portrait),
            (PortraitButtonsRight, portrait),
            (LandscapeButtonsBottom, bottom),
            (LandscapeButtonsTop, top),
        ] {
            for ((x, y), (raw_x, raw_y)) in points {
                let raw = TouchPoint::new(raw_x, raw_y);
                assert_eq!(finger_on(orientation, x, y), raw, "{orientation:?}");
                assert_eq!(map_touch_point(orientation, raw), TouchPoint::new(x, y));
            }
        }
        // The controller can report its extent itself, which is one past the end.
        for orientation in ORIENTATIONS {
            assert_eq!(
                map_touch_point(orientation, TouchPoint::new(480, 800)),
                map_touch_point(orientation, TouchPoint::new(479, 799)),
                "{orientation:?}"
            );
        }
    }

    fn list_row(row: u8) -> UiAction {
        UiAction::ListRow {
            view: AppView::Library,
            row,
            toggle_expand: false,
        }
    }

    /// Four full-width rows of 80 pixels under a 56 pixel header, and a footer
    /// that goes back.
    fn list_map(orientation: DisplayOrientation) -> HitMap {
        let mut map = HitMap::EMPTY;
        map.reset(orientation, AppView::Library, TouchModal::None);
        for row in 0..4 {
            map.push(HitTarget::tap_only(
                Rect::new(0, 56 + 80 * u16::from(row), map.frame_width, 80),
                list_row(row),
            ));
        }
        map.push(HitTarget::tap_only(
            Rect::new(
                map.frame_width / 3,
                map.frame_height - 56,
                map.frame_width / 3,
                56,
            ),
            UiAction::Back,
        ));
        map.set_swipe(SwipePolicy::list_paging(true, true));
        map
    }

    /// Moves a finger through these drawn pixels, 15 ms apart, and lifts it.
    fn drag(
        orientation: DisplayOrientation,
        path: &[(u16, u16)],
    ) -> (Option<UiAction>, Option<GestureEvent>) {
        let mut store = TouchFrameStore::new();
        store.publish(&list_map(orientation));
        let meta = store.meta();
        let mut controller = TouchPollController::new();
        let mut poll = |raw, now_ms| {
            controller.on_sample(
                raw,
                now_ms,
                meta,
                meta,
                |map| store.snapshot(map),
                map_touch_point,
            )
        };
        let mut now_ms = 0;
        for &(x, y) in path {
            let outcome = poll(Some(finger_on(orientation, x, y)), now_ms);
            assert_eq!(outcome.action, None);
            now_ms += 15;
        }
        let outcome = poll(None, now_ms);
        (outcome.action.map(|(action, _)| action), outcome.gesture)
    }

    #[test]
    fn taps_reach_the_row_and_the_footer_under_the_finger() {
        for orientation in ORIENTATIONS {
            let (width, height) = (
                frame(orientation).width() as u16,
                frame(orientation).height() as u16,
            );
            for row in 0..4 {
                for (x, y) in [
                    (0, 56 + 80 * row),
                    (width - 1, 56 + 80 * row + 79),
                    (width / 2, 56 + 80 * row + 40),
                ] {
                    assert_eq!(
                        drag(orientation, &[(x, y)]).0,
                        Some(list_row(row as u8)),
                        "{orientation:?} ({x}, {y})"
                    );
                }
            }
            assert_eq!(
                drag(orientation, &[(width / 2, height - 28)]).0,
                Some(UiAction::Back)
            );
            // The header and the space beside the footer have no target.
            assert_eq!(drag(orientation, &[(width / 2, 20)]).0, None);
            assert_eq!(drag(orientation, &[(4, height - 4)]).0, None);
        }
    }

    #[test]
    fn swipes_go_the_way_the_finger_goes() {
        for orientation in ORIENTATIONS {
            let (x, y) = (
                frame(orientation).width() as u16 / 2,
                frame(orientation).height() as u16 / 2,
            );
            for (end, expected) in [
                ((x - 150, y), SwipeDirection::Left),
                ((x + 150, y), SwipeDirection::Right),
                ((x, y - 150), SwipeDirection::Up),
                ((x, y + 150), SwipeDirection::Down),
            ] {
                let middle = ((x + end.0) / 2, (y + end.1) / 2);
                let (_, gesture) = drag(orientation, &[(x, y), middle, end]);
                assert!(
                    matches!(gesture, Some(GestureEvent::Swipe { direction, .. })
                        if direction == expected),
                    "{orientation:?} {expected:?} {gesture:?}"
                );
            }
        }
    }

    /// Asks every 15 ms, as the input task does, until `until_ms`.
    fn run(bring_up: &mut TouchBringUp, from_ms: u32, until_ms: u32) -> Vec<(u32, TouchStep)> {
        (from_ms..until_ms)
            .step_by(15)
            .filter_map(|now| bring_up.poll(now).map(|step| (now, step)))
            .take_while(|&(_, step)| step != TouchStep::Identify)
            .collect()
    }

    #[test]
    fn steps_come_in_order_and_never_early() {
        let mut bring_up = TouchBringUp::new(0);
        let steps = run(&mut bring_up, 0, 5_000);
        assert!(steps.iter().map(|&(_, step)| step).eq([
            TouchStep::PowerOn,
            TouchStep::HoldReset { int_high: false },
            TouchStep::ReleaseReset,
            TouchStep::IntLow,
            TouchStep::IntFloat,
        ]));
        for pair in steps.windows(2) {
            assert!(pair[1].0 - pair[0].0 >= settle_ms(pair[0].1));
        }
        // The whole start fits in half a second at the input task's pace.
        assert!(steps.last().unwrap().0 + settle_ms(TouchStep::IntFloat) < 500);

        let mut restart = TouchBringUp::restart(0);
        assert_eq!(restart.poll(0), Some(TouchStep::PowerOff));
        assert_eq!(restart.poll(99), None);
        assert_eq!(restart.poll(100), Some(TouchStep::PowerOn));
    }

    #[test]
    fn resets_alternate_the_address_and_a_failed_round_waits() {
        let mut bring_up = TouchBringUp::new(0);
        let mut now = 0;
        let mut levels = Vec::new();
        loop {
            match bring_up.poll(now) {
                Some(TouchStep::HoldReset { int_high }) => levels.push(int_high),
                Some(TouchStep::Identify) if bring_up.failed(now) => break,
                _ => {}
            }
            now += 15;
        }
        assert_eq!(levels, [false, true, false]);
        assert_eq!(bring_up.poll(now + RETRY_AFTER_MS - 1), None);
        assert_eq!(
            bring_up.poll(now + RETRY_AFTER_MS),
            Some(TouchStep::PowerOn)
        );
    }

    fn report(count: u8, track_id: u8, x: u16, y: u16) -> TouchRead {
        let raw = (count > 0).then_some(gt911::TouchPoint { x, y });
        TouchRead::Report(gt911::TouchSample {
            count,
            track_id: raw.map(|_| track_id),
            home_key: false,
            point: raw,
            raw_point: raw,
        })
    }

    fn contact(count: u8, x: u16, y: u16) -> TouchPollResult {
        TouchPollResult::Sample(TouchSample {
            count,
            raw_point: Some(TouchPoint::new(x, y)),
            home_key: false,
        })
    }

    /// The list screen with a recognizer that gets each poll result the way the
    /// input task hands it on, 15 ms apart.
    struct Screen {
        store: TouchFrameStore,
        controller: TouchPollController,
        now_ms: u32,
    }

    impl Screen {
        const HOLD: DisplayOrientation = DisplayOrientation::PortraitButtonsLeft;

        fn new() -> Self {
            let mut store = TouchFrameStore::new();
            store.publish(&list_map(Self::HOLD));
            Self {
                store,
                controller: TouchPollController::new(),
                now_ms: 0,
            }
        }

        fn poll(&mut self, result: TouchPollResult) -> Option<UiAction> {
            self.now_ms += 15;
            let meta = self.store.meta();
            let outcome = match result {
                TouchPollResult::Unavailable => return None,
                TouchPollResult::TransportError => {
                    self.controller.on_transport_error(meta, meta);
                    return None;
                }
                TouchPollResult::NoReport => self.controller.on_no_report(self.now_ms, meta, meta),
                TouchPollResult::Sample(sample) if sample.count > 1 => {
                    self.controller.on_multi_contact(self.now_ms)
                }
                TouchPollResult::Sample(sample) => self.controller.on_sample(
                    sample.raw_point,
                    self.now_ms,
                    meta,
                    meta,
                    |map| self.store.snapshot(map),
                    map_touch_point,
                ),
            };
            outcome.action.map(|(action, _)| action)
        }

        /// What a finger that lands on row 0 and lifts does.
        fn tap_row(&mut self, running: &mut RunningTouch) -> Option<UiAction> {
            let raw = finger_on(Self::HOLD, 240, 96);
            assert_eq!(self.poll(running.result(report(1, 0, raw.x, raw.y))), None);
            self.poll(running.result(report(0, 0, 0, 0)))
        }
    }

    #[test]
    fn the_first_tap_after_a_restart_in_mid_contact_works() {
        for lost_by in [TouchRead::Failed, TouchRead::BusLow] {
            let mut screen = Screen::new();
            let (mut running, first) = RunningTouch::start(TouchTransform::STICKY_EXTENT);
            assert_eq!(screen.poll(first), None);
            assert_eq!(screen.poll(running.result(report(1, 0, 240, 700))), None);
            while !running.is_lost() {
                assert_eq!(screen.poll(running.result(lost_by)), None);
            }
            assert!(screen.controller.is_stale());

            let (mut running, first) = RunningTouch::start(TouchTransform::STICKY_EXTENT);
            assert_eq!(screen.poll(first), None);
            assert_eq!(screen.tap_row(&mut running), Some(list_row(0)));
        }
    }

    #[test]
    fn a_low_bus_loses_the_controller_at_once_and_failures_after_ten() {
        let (mut running, _) = RunningTouch::start(TouchTransform::STICKY_EXTENT);
        for good in [TouchRead::NoReport, report(0, 0, 0, 0)] {
            for _ in 1..LOST_AFTER {
                assert_eq!(
                    running.result(TouchRead::Failed),
                    TouchPollResult::TransportError
                );
                assert!(!running.is_lost());
            }
            // One read that works starts the count again.
            assert_ne!(running.result(good), TouchPollResult::TransportError);
        }
        for _ in 0..LOST_AFTER {
            assert!(!running.is_lost());
            running.result(TouchRead::Failed);
        }
        assert!(running.is_lost());

        let (mut running, _) = RunningTouch::start(TouchTransform::STICKY_EXTENT);
        assert_eq!(
            running.result(TouchRead::BusLow),
            TouchPollResult::TransportError
        );
        assert!(running.is_lost());
    }

    #[test]
    fn reports_that_no_finger_makes_are_failed_reads() {
        let (mut running, _) = RunningTouch::start(TouchTransform::STICKY_EXTENT);
        // The extent is legal, and a little more is still a finger at the edge.
        for (x, y) in [(480, 800), (540, 900)] {
            assert_eq!(running.result(report(1, 0, x, y)), contact(1, 479, 799));
        }
        assert_eq!(running.result(report(5, 0, 1, 2)), contact(5, 1, 2));
        for (failures, wild) in (1..).zip([
            report(1, 0, 541, 2),
            report(1, 0, 1, 901),
            report(1, 0, 0xFFFF, 0xFFFF),
            report(6, 0, 1, 2),
        ]) {
            assert_eq!(running.result(wild), TouchPollResult::TransportError);
            assert_eq!(running.failures, failures);
        }
    }

    #[test]
    fn a_controller_with_another_range_is_scaled_to_the_sensor() {
        let (mut running, _) = RunningTouch::start(TouchExtent { x: 1024, y: 600 });
        for (raw, scaled) in [
            ((0, 0), (0, 0)),
            ((512, 300), (240, 400)),
            ((1023, 599), (479, 799)),
            ((1100, 650), (479, 799)),
        ] {
            assert_eq!(
                running.result(report(1, 0, raw.0, raw.1)),
                contact(1, scaled.0, scaled.1)
            );
        }
        assert_eq!(
            running.result(report(1, 0, 0, 676)),
            TouchPollResult::TransportError
        );
    }

    /// One finger lifts at the left and another lands at the right before the next
    /// read, so the count stays at one.
    #[test]
    fn a_change_of_finger_between_two_reads_is_not_a_swipe() {
        for (second_track, swipes) in [(0, true), (1, false)] {
            let mut screen = Screen::new();
            let (mut running, _) = RunningTouch::start(TouchTransform::STICKY_EXTENT);
            assert_eq!(screen.poll(running.result(report(1, 0, 60, 400))), None);
            for _ in 0..2 {
                let read = report(1, second_track, 420, 400);
                assert_eq!(screen.poll(running.result(read)), None);
            }
            let action = screen.poll(running.result(report(0, 0, 0, 0)));
            assert_eq!(action.is_some(), swipes, "{action:?}");
            // The lift clears the track, so any finger can tap next.
            assert_eq!(screen.tap_row(&mut running), Some(list_row(0)));
        }
    }

    #[test]
    fn waits_survive_the_clock_wrapping() {
        let start = u32::MAX - 100;
        let mut bring_up = TouchBringUp::new(start);
        assert_eq!(bring_up.poll(start), Some(TouchStep::PowerOn));
        assert_eq!(bring_up.poll(start.wrapping_add(249)), None);
        assert!(bring_up.poll(start.wrapping_add(250)).is_some());
    }
}
