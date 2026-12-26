//! Which finger a GT911 report is about, on every board that has one.

use app_core::touch::TouchPoint;
use hal_ext::gt911;

use crate::board::TouchSample;

/// Follows the track ID of the finger on the glass from one report to the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContactTrack {
    id: Option<u8>,
}

impl ContactTrack {
    pub const fn new() -> Self {
        Self { id: None }
    }

    /// The sample for the input task. A new track ID without a lift means that one
    /// finger left and another landed between two reads. The two points are not one
    /// swipe, so the recognizer gets them as two contacts.
    pub fn sample(&mut self, report: gt911::TouchSample) -> TouchSample {
        let changed = matches!((self.id, report.track_id), (Some(old), Some(new)) if old != new);
        self.id = report.track_id;
        TouchSample {
            count: if changed {
                report.count.max(2)
            } else {
                report.count
            },
            raw_point: report.raw_point.map(|raw| TouchPoint::new(raw.x, raw.y)),
            home_key: report.home_key,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::TouchPollResult;
    use crate::sticky_touch::{self, RunningTouch, TouchRead};
    use crate::touch_frame::TouchFrameStore;
    use crate::TouchPollController;
    use app_core::touch::{GestureEvent, HitMap, SwipePolicy, TouchModal};
    use app_core::{AppView, DisplayOrientation};
    use hal_ext::gt911::TouchTransform;

    const HOLD: DisplayOrientation = DisplayOrientation::PortraitButtonsLeft;

    type MapPoint = fn(DisplayOrientation, TouchPoint) -> TouchPoint;

    /// Both sensors are 480 x 800 with raw X along the short side.
    fn report(count: u8, track_id: u8, x: u16) -> gt911::TouchSample {
        let raw = (count > 0).then_some(gt911::TouchPoint { x, y: 400 });
        gt911::TouchSample {
            count,
            track_id: raw.map(|_| track_id),
            home_key: false,
            point: raw,
            raw_point: raw,
        }
    }

    /// The gesture at the end of `reports`, which are 15 ms apart.
    fn gesture(
        mut read: impl FnMut(gt911::TouchSample) -> TouchPollResult,
        map_point: MapPoint,
        reports: &[gt911::TouchSample],
    ) -> Option<GestureEvent> {
        let mut store = TouchFrameStore::new();
        let mut map = HitMap::EMPTY;
        map.reset(HOLD, AppView::Library, TouchModal::None);
        map.set_swipe(SwipePolicy::list_paging(true, true));
        store.publish(&map);
        let meta = store.meta();
        let mut controller = TouchPollController::new();
        let mut last = None;
        for (index, &report) in reports.iter().enumerate() {
            let now_ms = 15 * index as u32;
            let TouchPollResult::Sample(sample) = read(report) else {
                panic!("{report:?} is a report");
            };
            // As the input task does.
            let outcome = if sample.count > 1 {
                controller.on_multi_contact(now_ms)
            } else {
                controller.on_sample(
                    sample.raw_point,
                    now_ms,
                    meta,
                    meta,
                    |map| store.snapshot(map),
                    map_point,
                )
            };
            last = outcome.gesture;
        }
        last
    }

    /// The result on the X4 Pro and on the Sticky, each from a fresh start.
    fn on_both_boards(reports: &[gt911::TouchSample]) -> [Option<GestureEvent>; 2] {
        let mut track = ContactTrack::new();
        let x4_pro = gesture(
            |report| TouchPollResult::Sample(track.sample(report)),
            |_, raw| {
                let raw = gt911::TouchPoint { x: raw.x, y: raw.y };
                let point = TouchTransform::X4_PRO_PORTRAIT.map_raw(raw);
                TouchPoint::new(point.x, point.y)
            },
            reports,
        );
        let (mut running, _) = RunningTouch::start(TouchTransform::STICKY_EXTENT);
        let sticky = gesture(
            |report| running.result(TouchRead::Report(report)),
            sticky_touch::map_touch_point,
            reports,
        );
        [x4_pro, sticky]
    }

    fn is_swipe(gesture: &Option<GestureEvent>) -> bool {
        matches!(gesture, Some(GestureEvent::Swipe { .. }))
    }

    /// One finger lifts at the left and another lands at the right before the next
    /// read, so the count stays at one.
    #[test]
    fn a_change_of_finger_between_two_reads_is_not_a_swipe_on_either_board() {
        let lift = report(0, 0, 0);
        let one_finger = [report(1, 0, 60), report(1, 0, 420), report(1, 0, 420), lift];
        assert!(on_both_boards(&one_finger).iter().all(is_swipe));

        let two_fingers = [report(1, 0, 60), report(1, 1, 420), report(1, 1, 420), lift];
        assert_eq!(on_both_boards(&two_fingers), [None, None]);
    }

    #[test]
    fn a_lift_clears_the_track_so_any_finger_can_swipe_next() {
        let lift = report(0, 0, 0);
        let reports = [
            report(1, 0, 60),
            report(1, 1, 420),
            lift,
            report(1, 4, 60),
            report(1, 4, 420),
            lift,
        ];
        assert!(on_both_boards(&reports).iter().all(is_swipe));
    }

    #[test]
    fn a_report_keeps_its_count_and_home_key() {
        let mut track = ContactTrack::new();
        let home = gt911::TouchSample {
            home_key: true,
            ..report(0, 0, 0)
        };
        for (report, count, home_key) in [
            (home, 0, true),
            (report(1, 0, 10), 1, false),
            (report(3, 0, 10), 3, false),
            (report(3, 2, 10), 3, false),
            (report(1, 0, 10), 2, false),
        ] {
            let sample = track.sample(report);
            assert_eq!((sample.count, sample.home_key), (count, home_key));
        }
    }
}
