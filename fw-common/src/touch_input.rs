//! Host-testable firmware touch polling controller pairing [`TouchRecognizer`]
//! with coherently snapshotted frame metadata, idle-sleep contact vetoes, and
//! a bounded two-slot [`EdgeSlideMailbox`] for outer-edge frontlight slides.
//!
//! ## Ownership & Mailbox Lifecycle
//! - The input polling task owns [`TouchPollController`] and publishes
//!   [`EdgeSlideEvent`]s via [`publish_edge_slide_event`], waking the app task
//!   on [`EDGE_SLIDE_SIGNAL`].
//! - [`EdgeSlideMailbox`] holds at most two contacts (`finished` and `active`).
//!   Same-contact `Update` displacements coalesce in place (`latest_update_dy`),
//!   while `End` sets a sticky terminal marker (`end = Some((reason, total_dy))`).
//!   A new contact arriving while `active` already holds a sticky terminal
//!   promotes `active` to `finished` when free, or explicitly rejects the new
//!   contact without overwriting either unconsumed terminal.
//! - Each batch captures the latest successfully queued input order. The app
//!   drains only batches preceding its current (or next queued) input, so a
//!   later contact cannot overtake an earlier Power, Home, or touch action.
//!   Physical conflicts publish the earlier contact's terminal before enqueue.

use crate::touch_frame::PublishedFrameMeta;
use app_core::touch::{
    elapsed_ms, CancelReason, ContactIdentity, EdgeSlideBatch, EdgeSlideEndReason, EdgeSlideEvent,
    EdgeSlideKind, GestureConfig, GestureEvent, HitMap, TouchPoint, TouchRecognizer, UiAction,
};
use app_core::{AppView, DisplayOrientation};
use core::cell::RefCell;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchPollOutcome {
    pub action: Option<(UiAction, u32)>,
    /// The gesture that the recognizer reported. Boards only log it, and the
    /// firmware acts on `action`.
    pub gesture: Option<GestureEvent>,
    pub edge_slide: Option<EdgeSlideEvent>,
    pub record_physical_activity: bool,
    pub activity_view: Option<AppView>,
}

impl TouchPollOutcome {
    pub const NONE: Self = Self {
        action: None,
        gesture: None,
        edge_slide: None,
        record_physical_activity: false,
        activity_view: None,
    };
}

/// Bounded two-slot mailbox coalescing edge-slide motion while guaranteeing
/// terminal delivery across contact boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdgeSlideMailbox {
    finished: Option<EdgeSlideBatch>,
    active: Option<EdgeSlideBatch>,
    rejected_contact: Option<ContactIdentity>,
    finished_after_input: u32,
    active_after_input: u32,
}

impl EdgeSlideMailbox {
    pub const fn new() -> Self {
        Self {
            finished: None,
            active: None,
            rejected_contact: None,
            finished_after_input: 0,
            active_after_input: 0,
        }
    }

    pub const fn has_pending(&self) -> bool {
        self.finished.is_some() || self.active.is_some()
    }

    pub fn clear(&mut self) {
        self.finished = None;
        self.active = None;
        self.rejected_contact = None;
    }

    /// Publishes an [`EdgeSlideEvent`]. Returns `false` if a stale/duplicate
    /// packet was ignored or if both bounded contact slots are already occupied
    /// by unconsumed contacts.
    pub fn publish(&mut self, event: EdgeSlideEvent) -> bool {
        self.publish_ordered(event, 0)
    }

    fn publish_ordered(&mut self, event: EdgeSlideEvent, after_input: u32) -> bool {
        if self.rejected_contact == Some(event.contact)
            || self
                .finished
                .is_some_and(|batch| batch.contact == event.contact)
        {
            return false;
        }
        if let Some(active) = self.active.as_mut() {
            if active.contact == event.contact {
                if active.end.is_some() {
                    return false;
                }
                match event.kind {
                    EdgeSlideKind::Start => {
                        active.saw_start = true;
                        active.latest_update_dy = Some(event.total_dy);
                    }
                    EdgeSlideKind::Update => {
                        active.latest_update_dy = Some(event.total_dy);
                    }
                    EdgeSlideKind::End(reason) => {
                        active.end = Some((reason, event.total_dy));
                    }
                }
                return true;
            }

            // A new contact arrived before the app drained the prior one.
            // Never overwrite an unconsumed terminal: promote it to `finished`
            // if free, or reject the new contact cleanly.
            if self.finished.is_some() {
                self.rejected_contact = Some(event.contact);
                return false;
            }
            if active.end.is_none() {
                active.end = Some((
                    EdgeSlideEndReason::Canceled(CancelReason::ConflictingContact),
                    active.latest_update_dy.unwrap_or(0),
                ));
            }
            self.finished = self.active.take();
            self.finished_after_input = self.active_after_input;
        }

        self.active_after_input = after_input;
        match event.kind {
            EdgeSlideKind::Start => {
                self.rejected_contact = None;
                self.active = Some(EdgeSlideBatch {
                    contact: event.contact,
                    side: event.side,
                    saw_start: true,
                    latest_update_dy: Some(event.total_dy),
                    end: None,
                });
                true
            }
            EdgeSlideKind::Update => {
                self.active = Some(EdgeSlideBatch {
                    contact: event.contact,
                    side: event.side,
                    saw_start: false,
                    latest_update_dy: Some(event.total_dy),
                    end: None,
                });
                true
            }
            EdgeSlideKind::End(reason) => {
                self.active = Some(EdgeSlideBatch {
                    contact: event.contact,
                    side: event.side,
                    saw_start: false,
                    latest_update_dy: None,
                    end: Some((reason, event.total_dy)),
                });
                true
            }
        }
    }

    pub fn take_next(&mut self) -> Option<EdgeSlideBatch> {
        self.take_before(None)
    }

    fn take_before(&mut self, input_order: Option<u32>) -> Option<EdgeSlideBatch> {
        // Orders are compared in the bounded outstanding window, including
        // across u32 wrap. Equality means the input was enqueued first.
        let precedes =
            |after: u32| input_order.is_none_or(|input| (input.wrapping_sub(after) as i32) > 0);
        if self.finished.is_some() {
            return if precedes(self.finished_after_input) {
                self.finished.take()
            } else {
                None
            };
        }
        if precedes(self.active_after_input) {
            self.active.take()
        } else {
            None
        }
    }
}

static EDGE_SLIDE_MAILBOX: Mutex<CriticalSectionRawMutex, RefCell<EdgeSlideMailbox>> =
    Mutex::new(RefCell::new(EdgeSlideMailbox::new()));
static EDGE_SLIDE_SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();

// The mailbox is only the producer half of the lifecycle. After the app
// takes a batch, it still owes the reducer and possibly a parked light save.
static APP_EDGE_SLIDE_PENDING: portable_atomic::AtomicBool =
    portable_atomic::AtomicBool::new(false);
static APP_FRONTLIGHT_PARKED: portable_atomic::AtomicBool = portable_atomic::AtomicBool::new(false);

pub(crate) fn set_app_edge_slide_pending(pending: bool) {
    APP_EDGE_SLIDE_PENDING.store(pending, portable_atomic::Ordering::Release);
}

pub(crate) fn set_app_frontlight_parked(parked: bool) {
    APP_FRONTLIGHT_PARKED.store(parked, portable_atomic::Ordering::Release);
}

/// The idle power task must not outrun a claimed contact or a light-only
/// save still owned by the app, even after the producer mailbox is empty.
pub(crate) fn edge_slide_work_pending() -> bool {
    EDGE_SLIDE_MAILBOX.lock(|cell| {
        cell.borrow().has_pending()
            || APP_EDGE_SLIDE_PENDING.load(portable_atomic::Ordering::Acquire)
            || APP_FRONTLIGHT_PARKED.load(portable_atomic::Ordering::Acquire)
    })
}

pub fn publish_edge_slide_event(event: EdgeSlideEvent) -> bool {
    let accepted = crate::channels::INPUT_ORDER.lock(|order| {
        let mut next = order.get();
        let accepted =
            EDGE_SLIDE_MAILBOX.lock(|cell| cell.borrow_mut().publish_ordered(event, next.enqueued));
        if accepted && matches!(event.kind, EdgeSlideKind::Start) {
            // A newly claimed contact is later activity even when no app
            // dispatch has occurred. The producer boundary, not the app's
            // eventual PWM/persistence notifications, cancels old Power.
            next.note_activity();
            order.set(next);
            let _ = crate::note_power_activity(AppView::Reading);
        }
        accepted
    });
    if accepted {
        EDGE_SLIDE_SIGNAL.signal(());
    }
    accepted
}

pub fn take_edge_slide_batch(input_order: Option<u32>) -> Option<EdgeSlideBatch> {
    // With no dispatched input, look at the actual FIFO head under the same
    // lock as enqueue/publication. An input arriving after select polled its
    // receiver cannot be overtaken by a subsequently published contact.
    crate::channels::INPUT_ORDER.lock(|order| {
        let boundary =
            input_order.or_else(|| crate::INPUT_EVENTS.first_order(order.get().enqueued));
        EDGE_SLIDE_MAILBOX.lock(|cell| {
            let batch = cell.borrow_mut().take_before(boundary);
            if batch.is_some() {
                set_app_edge_slide_pending(true);
            }
            batch
        })
    })
}

pub fn clear_edge_slide_mailbox() {
    EDGE_SLIDE_MAILBOX.lock(|cell| {
        cell.borrow_mut().clear();
        set_app_edge_slide_pending(false);
        set_app_frontlight_parked(false);
    });
    EDGE_SLIDE_SIGNAL.try_take();
}

pub fn edge_slide_mailbox_pending() -> bool {
    EDGE_SLIDE_MAILBOX.lock(|cell| cell.borrow().has_pending())
}

pub async fn wait_edge_slide_mailbox() {
    loop {
        if edge_slide_mailbox_pending() {
            return;
        }
        EDGE_SLIDE_SIGNAL.wait().await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetryOrigin {
    Frame(PublishedFrameMeta),
    Suppressed,
}

/// How long one contact may put off the idle sleep, even one that keeps moving.
/// The touch-down restarted the idle timer, so after this the timer alone decides
/// when the reader sleeps.
const MAX_CONTACT_MS: u32 = 60_000;

/// The time that a contact on the glass has left. A finger face down in a bag, or
/// a contact that is not there, reports forever, so reports alone never add time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ContactTimer {
    down_ms: u32,
    /// The raw point that the next move is measured from. A report of several
    /// contacts has none and never counts as a move.
    anchor: Option<TouchPoint>,
    moved_ms: u32,
}

impl ContactTimer {
    const fn new(anchor: Option<TouchPoint>, now_ms: u32) -> Self {
        Self {
            down_ms: now_ms,
            anchor,
            moved_ms: now_ms,
        }
    }

    /// A point farther from the anchor than a tap may drift is a move.
    fn note_point(&mut self, raw: TouchPoint, now_ms: u32) {
        let anchor = *self.anchor.get_or_insert(raw);
        let drift = raw.x.abs_diff(anchor.x).max(raw.y.abs_diff(anchor.y));
        if drift > GestureConfig::DEFAULT.tap_drift_max_px {
            self.anchor = Some(raw);
            self.moved_ms = now_ms;
        }
    }

    fn expired(&self, now_ms: u32) -> Option<CancelReason> {
        if elapsed_ms(now_ms, self.moved_ms) >= GestureConfig::DEFAULT.max_stationary_hold_ms {
            Some(CancelReason::StationaryTimeout)
        } else if elapsed_ms(now_ms, self.down_ms) >= MAX_CONTACT_MS {
            Some(CancelReason::Canceled)
        } else {
            None
        }
    }
}

/// Stateful per-contact touch controller driven by S3 I2C polls and frame fences.
pub struct TouchPollController {
    recognizer: TouchRecognizer,
    active_map: HitMap,
    active_epoch: Option<u32>,
    retry_origin: Option<RetryOrigin>,
    stale_until_lift: bool,
    /// The contact that vetoes the idle sleep. `None` once it has lifted, run out
    /// of time, or been canceled by Power or a bus error. Only a new contact after
    /// a lift sets it again.
    contact: Option<ContactTimer>,
}

impl TouchPollController {
    pub const fn new() -> Self {
        Self {
            recognizer: TouchRecognizer::new(),
            active_map: HitMap::EMPTY,
            active_epoch: None,
            retry_origin: None,
            stale_until_lift: false,
            contact: None,
        }
    }

    pub const fn contact_veto(&self) -> bool {
        self.contact.is_some()
    }

    pub const fn is_stale(&self) -> bool {
        self.stale_until_lift
    }

    pub const fn active_epoch(&self) -> Option<u32> {
        self.active_epoch
    }

    pub const fn active_view(&self) -> AppView {
        self.active_map.view
    }

    fn enter_inactive_hold(&mut self) -> Option<EdgeSlideEvent> {
        let edge = self
            .recognizer
            .cancel()
            .and_then(EdgeSlideEvent::from_gesture);
        self.active_epoch = None;
        self.stale_until_lift = true;
        edge
    }

    /// Ends a contact that has run out of time. The veto goes, and the finger
    /// stays suppressed until it lifts, so that lift is never a tap.
    fn expire_contact(&mut self, now_ms: u32) -> Option<TouchPollOutcome> {
        let reason = self.contact?.expired(now_ms)?;
        self.contact = None;
        self.active_epoch = None;
        self.stale_until_lift = true;
        let gesture = self.recognizer.cancel_with(reason);
        let edge_slide = gesture.and_then(EdgeSlideEvent::from_gesture);
        Some(TouchPollOutcome {
            gesture,
            edge_slide,
            activity_view: edge_slide.map(|_| self.active_map.view),
            ..TouchPollOutcome::NONE
        })
    }

    /// Processes a GT911 sample (`Some(raw)` while touching, `None` on release).
    pub fn on_sample<S, M>(
        &mut self,
        raw_point: Option<TouchPoint>,
        now_ms: u32,
        pre_meta: PublishedFrameMeta,
        post_meta: PublishedFrameMeta,
        snapshot: S,
        map_raw: M,
    ) -> TouchPollOutcome
    where
        S: FnOnce(&mut HitMap) -> Option<PublishedFrameMeta>,
        M: FnOnce(DisplayOrientation, TouchPoint) -> TouchPoint,
    {
        let Some(raw) = raw_point else {
            self.retry_origin = None;
            // The time can run out between the last report and the lift. This is
            // then the clean lift, so nothing stays suppressed after it.
            if let Some(outcome) = self.expire_contact(now_ms) {
                self.stale_until_lift = false;
                let _ = self.recognizer.up(None, now_ms);
                return outcome;
            }
            self.contact = None;
            if self.stale_until_lift {
                self.stale_until_lift = false;
                let _ = self.recognizer.up(None, now_ms);
                self.active_epoch = None;
                return TouchPollOutcome::NONE;
            }
            let Some(expected_epoch) = self.active_epoch.take() else {
                let _ = self.recognizer.up(None, now_ms);
                return TouchPollOutcome::NONE;
            };
            if !post_meta.active || post_meta.overflowed || post_meta.epoch != expected_epoch {
                let edge_slide = self
                    .recognizer
                    .up(None, now_ms)
                    .and_then(EdgeSlideEvent::from_gesture)
                    .map(|ev| EdgeSlideEvent {
                        kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(
                            CancelReason::Canceled,
                        )),
                        ..ev
                    });
                return TouchPollOutcome {
                    action: None,
                    gesture: None,
                    edge_slide,
                    record_physical_activity: false,
                    activity_view: None,
                };
            }
            let Some(ev) = self.recognizer.up(None, now_ms) else {
                return TouchPollOutcome::NONE;
            };
            if ev.contact().frame_epoch != post_meta.epoch {
                let edge_slide = EdgeSlideEvent::from_gesture(ev).map(|slide| EdgeSlideEvent {
                    kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
                    ..slide
                });
                return TouchPollOutcome {
                    action: None,
                    gesture: None,
                    edge_slide,
                    record_physical_activity: false,
                    activity_view: None,
                };
            }
            let edge_slide = EdgeSlideEvent::from_gesture(ev);
            let action = self
                .active_map
                .route_gesture(ev)
                .map(|act| (act, post_meta.action_epoch));
            return TouchPollOutcome {
                action,
                gesture: Some(ev),
                edge_slide,
                record_physical_activity: false,
                activity_view: (action.is_some() || edge_slide.is_some())
                    .then_some(self.active_map.view),
            };
        };

        // A contact can remain physically held after its gesture is consumed
        // or invalidated, so this comes before the stale check.
        if let Some(outcome) = self.expire_contact(now_ms) {
            return outcome;
        }
        if let Some(contact) = &mut self.contact {
            contact.note_point(raw, now_ms);
        }
        if self.stale_until_lift {
            return TouchPollOutcome::NONE;
        }

        if let Some(expected_epoch) = self.active_epoch {
            if !post_meta.active || post_meta.overflowed || post_meta.epoch != expected_epoch {
                let edge_slide = self.enter_inactive_hold();
                return TouchPollOutcome {
                    action: None,
                    gesture: None,
                    edge_slide,
                    record_physical_activity: false,
                    activity_view: None,
                };
            }
            let view = self.active_map.view;
            let mapped = map_raw(self.active_map.orientation, raw);
            let ev = self.recognizer.move_to(mapped, now_ms);
            if !self.recognizer.is_active() {
                self.active_epoch = None;
                self.stale_until_lift = true;
            }
            let filtered = ev.filter(|e| e.contact().frame_epoch == expected_epoch);
            let edge_slide = filtered.and_then(EdgeSlideEvent::from_gesture);
            let action = filtered
                .and_then(|e| self.active_map.route_gesture(e))
                .map(|act| (act, post_meta.action_epoch));
            return TouchPollOutcome {
                action,
                gesture: filtered,
                edge_slide,
                record_physical_activity: false,
                activity_view: (action.is_some() || edge_slide.is_some()).then_some(view),
            };
        }

        // Fresh touch-down on glass.
        let retry_origin = self.retry_origin.take();
        let retry_ok = match retry_origin {
            None => true,
            Some(RetryOrigin::Suppressed) => false,
            Some(RetryOrigin::Frame(origin)) => {
                origin.active
                    && !origin.overflowed
                    && origin.epoch == pre_meta.epoch
                    && origin.epoch == post_meta.epoch
            }
        };
        self.contact = Some(ContactTimer::new(Some(raw), now_ms));
        if !retry_ok
            || !pre_meta.active
            || !post_meta.active
            || pre_meta.epoch != post_meta.epoch
            || post_meta.overflowed
        {
            let edge_slide = self.enter_inactive_hold();
            return TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide,
                record_physical_activity: true,
                activity_view: None,
            };
        }

        let Some(snap_meta) = snapshot(&mut self.active_map) else {
            let edge_slide = self.enter_inactive_hold();
            return TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide,
                record_physical_activity: true,
                activity_view: None,
            };
        };
        if !snap_meta.active || snap_meta.overflowed || snap_meta.epoch != post_meta.epoch {
            let edge_slide = self.enter_inactive_hold();
            return TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide,
                record_physical_activity: true,
                activity_view: None,
            };
        }

        let mapped = map_raw(self.active_map.orientation, raw);
        let hold_bounds = self.active_map.hold_target_at(mapped);
        self.recognizer
            .set_edge_slide_enabled(self.active_map.edge_slide_enabled);
        self.recognizer
            .set_light_tracks(self.active_map.light_tracks());
        let ev = self.recognizer.down(
            mapped,
            now_ms,
            snap_meta.epoch,
            self.active_map.frame_width,
            hold_bounds,
        );
        let mut edge_slide = ev
            .filter(|e| e.contact().frame_epoch == snap_meta.epoch)
            .and_then(EdgeSlideEvent::from_gesture);
        if self.recognizer.is_active() {
            self.active_epoch = Some(snap_meta.epoch);
        } else {
            let cancel_edge = self.enter_inactive_hold();
            edge_slide = edge_slide.or(cancel_edge);
        }
        let action = ev
            .filter(|e| e.contact().frame_epoch == snap_meta.epoch)
            .and_then(|e| self.active_map.route_gesture(e))
            .map(|act| (act, snap_meta.action_epoch));
        TouchPollOutcome {
            action,
            gesture: ev,
            edge_slide,
            record_physical_activity: true,
            activity_view: self.recognizer.is_active().then_some(self.active_map.view),
        }
    }

    /// Processes a poll iteration where GT911 reported no new packet (`Ok(None)`).
    ///
    /// Never counts as a move, preserving stationary hold and 8s timeout.
    pub fn on_no_report(
        &mut self,
        now_ms: u32,
        pre_meta: PublishedFrameMeta,
        post_meta: PublishedFrameMeta,
    ) -> TouchPollOutcome {
        self.retry_origin = None;
        if let Some(outcome) = self.expire_contact(now_ms) {
            return outcome;
        }
        if let Some(expected_epoch) = self.active_epoch {
            if !pre_meta.active
                || !post_meta.active
                || pre_meta.epoch != post_meta.epoch
                || post_meta.overflowed
                || post_meta.epoch != expected_epoch
            {
                let edge_slide = self.enter_inactive_hold();
                return TouchPollOutcome {
                    action: None,
                    gesture: None,
                    edge_slide,
                    record_physical_activity: false,
                    activity_view: None,
                };
            }
            // The contact timer above runs out no later than the recognizer's
            // own, so a hold is the only event left to come from here.
            if let Some(ev @ GestureEvent::LongPress { .. }) = self.recognizer.tick(now_ms) {
                self.active_epoch = None;
                self.stale_until_lift = true;
                let action = self
                    .active_map
                    .route_gesture(ev)
                    .map(|act| (act, post_meta.action_epoch));
                return TouchPollOutcome {
                    action,
                    gesture: Some(ev),
                    activity_view: action.map(|_| self.active_map.view),
                    ..TouchPollOutcome::NONE
                };
            }
        }

        TouchPollOutcome::NONE
    }

    /// Any failed poll can leave an unacknowledged packet, even if the
    /// status read failed before we could observe its ready bit.
    pub fn on_transport_error(
        &mut self,
        pre_meta: PublishedFrameMeta,
        post_meta: PublishedFrameMeta,
    ) -> Option<EdgeSlideEvent> {
        let had_contact = self.active_epoch.take().is_some()
            || self.stale_until_lift
            || self.recognizer.is_active()
            || self.recognizer.is_suppressed();
        let edge_slide = if had_contact {
            let ev = self.recognizer.on_error();
            self.stale_until_lift = true;
            self.retry_origin = None;
            ev.and_then(EdgeSlideEvent::from_gesture)
        } else {
            let poll_valid = pre_meta.active
                && post_meta.active
                && !pre_meta.overflowed
                && !post_meta.overflowed
                && pre_meta.epoch == post_meta.epoch;
            self.retry_origin = Some(match self.retry_origin {
                None => {
                    if poll_valid {
                        RetryOrigin::Frame(pre_meta)
                    } else {
                        RetryOrigin::Suppressed
                    }
                }
                Some(RetryOrigin::Frame(origin))
                    if poll_valid && origin.epoch == pre_meta.epoch =>
                {
                    RetryOrigin::Frame(origin)
                }
                Some(RetryOrigin::Frame(_)) | Some(RetryOrigin::Suppressed) => {
                    RetryOrigin::Suppressed
                }
            });
            None
        };
        self.contact = None;
        edge_slide
    }

    /// Cancels an active or pending gesture on physical button press.
    ///
    /// Pass `clear_veto = true` for `Button::Power` so explicit sleep is never
    /// vetoed while suppressing that same finger until lift.
    pub fn cancel_for_physical_input(
        &mut self,
        clear_veto: bool,
        now_ms: u32,
    ) -> Option<EdgeSlideEvent> {
        if let Some(outcome) = self.expire_contact(now_ms) {
            return outcome.edge_slide;
        }
        let was_active = self.active_epoch.take().is_some() || self.recognizer.is_active();
        let had_pending_retry = self.retry_origin.take().is_some();
        let edge_slide = self
            .recognizer
            .cancel()
            .and_then(EdgeSlideEvent::from_gesture);
        if self.contact.is_some() || was_active || had_pending_retry {
            self.stale_until_lift = true;
        }
        if clear_veto {
            self.contact = None;
        }
        edge_slide
    }

    /// Cancels any active or pending gesture when GT911 reports multiple
    /// simultaneous contacts, without synthesizing a release. The contact keeps
    /// the veto for the time it has left.
    pub fn on_multi_contact(&mut self, now_ms: u32) -> TouchPollOutcome {
        if let Some(outcome) = self.expire_contact(now_ms) {
            return outcome;
        }
        let was_idle =
            !self.stale_until_lift && self.active_epoch.is_none() && !self.recognizer.is_active();
        if !self.stale_until_lift {
            self.contact.get_or_insert(ContactTimer::new(None, now_ms));
        }
        // The next single report can be of the other finger, so it sets a new anchor.
        if let Some(contact) = &mut self.contact {
            contact.anchor = None;
        }
        self.retry_origin = None;
        let edge_slide = self.enter_inactive_hold();
        TouchPollOutcome {
            action: None,
            gesture: None,
            edge_slide,
            record_physical_activity: was_idle,
            activity_view: None,
        }
    }
}

impl Default for TouchPollController {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::touch_frame::TouchFrameStore;
    use app_core::touch::{HitTarget, Rect, TouchModal};
    use app_core::{AppView, Button, DisplayOrientation};

    fn sample_map(orientation: DisplayOrientation, hold: bool) -> HitMap {
        let mut map = HitMap::EMPTY;
        map.reset(orientation, AppView::Reading, TouchModal::None);
        let target = if hold {
            HitTarget {
                bounds: Rect::new(0, 0, 200, 200),
                tap: Some(UiAction::LegacyButton(Button::Previous)),
                long_press: Some(UiAction::LegacyButton(Button::Back)),
            }
        } else {
            HitTarget::tap_only(
                Rect::new(0, 0, 200, 200),
                UiAction::LegacyButton(Button::Previous),
            )
        };
        map.push(target);
        map
    }

    /// A tap at the one point that these tests press.
    fn tapped(id: u32, frame_epoch: u32) -> Option<GestureEvent> {
        let point = TouchPoint::new(50, 50);
        Some(GestureEvent::Tap {
            contact: ContactIdentity { id, frame_epoch },
            start: point,
            end: point,
        })
    }

    fn stationary_timeout(id: u32, frame_epoch: u32) -> Option<GestureEvent> {
        Some(GestureEvent::Canceled {
            contact: ContactIdentity { id, frame_epoch },
            reason: CancelReason::StationaryTimeout,
        })
    }

    fn identity_map(_ori: DisplayOrientation, raw: TouchPoint) -> TouchPoint {
        raw
    }

    fn reading_page_map(edge_slides: bool) -> HitMap {
        use app_core::touch::SwipePolicy;
        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Reading,
            TouchModal::None,
        );
        map.push(HitTarget::tap_only(
            Rect::new(0, 0, 120, 800),
            UiAction::PagePrev,
        ));
        map.push(HitTarget::tap_only(
            Rect::new(360, 0, 120, 800),
            UiAction::PageNext,
        ));
        map.set_swipe(SwipePolicy::READING_TOUCH);
        map.set_edge_slide_enabled(edge_slides);
        map
    }

    /// Taps keep working through a page-turn refresh: one that starts while
    /// the panel updates, and one whose finger is down across the moment the
    /// new page is published. A render that is not a page turn still drops
    /// the finger on the glass.
    #[test]
    fn taps_survive_a_carried_page_turn_and_not_any_other_render() {
        let mut store = TouchFrameStore::new();
        store.publish(&reading_page_map(false));
        let page = store.meta();
        let mut ctrl = TouchPollController::new();
        let next = TouchPoint::new(420, 400);
        let tap = |ctrl: &mut TouchPollController,
                   store: &mut TouchFrameStore,
                   down_ms: u32,
                   between: &mut dyn FnMut(&mut TouchFrameStore)| {
            let meta = store.meta();
            let down = ctrl.on_sample(
                Some(next),
                down_ms,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            );
            assert_eq!(down.action, None);
            between(store);
            let meta = store.meta();
            ctrl.on_sample(
                None,
                down_ms + 60,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            )
            .action
        };

        // The first tap turns the page, and its render carries the frame.
        assert_eq!(
            tap(&mut ctrl, &mut store, 100, &mut |_| {}),
            Some((UiAction::PageNext, page.epoch))
        );
        assert!(store.fence_for_render(crate::FrameCarry::PageTurn));
        // A tap wholly inside the panel update.
        assert_eq!(
            tap(&mut ctrl, &mut store, 300, &mut |_| {}),
            Some((UiAction::PageNext, page.epoch))
        );
        // A finger down across the publish of the new page.
        assert_eq!(
            tap(&mut ctrl, &mut store, 500, &mut |store| {
                store.publish_carried(&reading_page_map(true));
            }),
            Some((UiAction::PageNext, page.epoch))
        );
        // And down across the start of the next page turn.
        assert_eq!(
            tap(&mut ctrl, &mut store, 700, &mut |store| {
                assert!(store.fence_for_render(crate::FrameCarry::PageTurn));
            }),
            Some((UiAction::PageNext, page.epoch))
        );
        store.publish_carried(&reading_page_map(true));

        // Opening the hub is not a page turn: the finger on the glass when
        // that render starts is dropped, and so is one that lands during it.
        assert_eq!(
            tap(&mut ctrl, &mut store, 900, &mut |store| {
                assert!(!store.fence_for_render(crate::FrameCarry::None));
            }),
            None
        );
        assert_eq!(tap(&mut ctrl, &mut store, 1_100, &mut |_| {}), None);
    }

    #[test]
    fn active_down_no_report_long_press_and_consumed_lift() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, true));
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();

        let out = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            out,
            TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide: None,
                record_physical_activity: true,
                activity_view: Some(AppView::Reading),
            }
        );
        assert!(ctrl.contact_veto());

        // Stationary GT911 Ok(None) at 450ms triggers LongPress without extending clock.
        assert_eq!(ctrl.on_no_report(549, meta, meta), TouchPollOutcome::NONE);
        assert_eq!(
            ctrl.on_no_report(550, meta, meta).action,
            Some((UiAction::LegacyButton(Button::Back), meta.epoch))
        );
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // Lift consumes release cleanly and clears veto.
        let up = ctrl.on_sample(
            None,
            600,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(up, TouchPollOutcome::NONE);
        assert!(!ctrl.contact_veto());
        assert!(!ctrl.is_stale());

        // Clean second tap works immediately.
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let meta2 = store.meta();
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            700,
            meta2,
            meta2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let up2 = ctrl.on_sample(
            None,
            740,
            meta2,
            meta2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            up2,
            TouchPollOutcome {
                action: Some((UiAction::LegacyButton(Button::Previous), meta2.epoch)),
                gesture: tapped(2, meta2.epoch),
                edge_slide: None,
                record_physical_activity: false,
                activity_view: Some(AppView::Reading),
            }
        );
    }

    #[test]
    fn orientation_is_locked_at_down_and_stationary_timeout_clears_veto() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(
            DisplayOrientation::LandscapeButtonsBottom,
            false,
        ));
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();

        let _ = ctrl.on_sample(
            Some(TouchPoint::new(20, 20)),
            1_000,
            meta,
            meta,
            |dst| store.snapshot(dst),
            |ori, raw| {
                assert_eq!(ori, DisplayOrientation::LandscapeButtonsBottom);
                raw
            },
        );
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(22, 20)),
            1_100,
            meta,
            meta,
            |dst| store.snapshot(dst),
            |ori, raw| {
                assert_eq!(ori, DisplayOrientation::LandscapeButtonsBottom);
                raw
            },
        );

        // 8s without a move clears contact_veto while suppressing release until lift.
        // The report at 1_100 drifted less than a tap may, so it added no time.
        assert_eq!(ctrl.on_no_report(8_999, meta, meta), TouchPollOutcome::NONE);
        assert!(ctrl.contact_veto());
        assert_eq!(
            ctrl.on_no_report(9_000, meta, meta),
            TouchPollOutcome {
                gesture: stationary_timeout(1, meta.epoch),
                ..TouchPollOutcome::NONE
            }
        );
        assert!(!ctrl.contact_veto());
        assert!(ctrl.is_stale());

        let up = ctrl.on_sample(
            None,
            9_500,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(up, TouchPollOutcome::NONE);
        assert!(!ctrl.is_stale());
    }

    #[test]
    fn inactive_frame_and_mid_contact_frame_change_veto_and_suppress() {
        let mut store = TouchFrameStore::new();
        let mut ctrl = TouchPollController::new();
        let inactive = store.meta();

        // Down on inactive frame sets veto and physical activity without dispatching touch.
        let down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            inactive,
            inactive,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            down,
            TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide: None,
                record_physical_activity: true,
                activity_view: None,
            }
        );
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // Still held while frame becomes active: remains suppressed until lift.
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let active = store.meta();
        let mv = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            120,
            active,
            active,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(mv, TouchPollOutcome::NONE);
        assert!(ctrl.contact_veto());
        let up = ctrl.on_sample(
            None,
            140,
            active,
            active,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(up, TouchPollOutcome::NONE);
        assert!(!ctrl.contact_veto());
        assert!(!ctrl.is_stale());

        // Frame invalidates mid-contact: cancels gesture, keeps veto until 8s or lift, never dispatches.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            active,
            active,
            |dst| store.snapshot(dst),
            identity_map,
        );
        store.invalidate();
        let inv = store.meta();
        assert_eq!(ctrl.on_no_report(220, inv, inv), TouchPollOutcome::NONE);
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(None, 240, inv, inv, |dst| store.snapshot(dst), identity_map),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.contact_veto());
    }

    #[test]
    fn pr416_touch_down_rejects_frames_changed_during_poll_or_snapshot() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let old = store.meta();
        store.publish(&sample_map(DisplayOrientation::LandscapeButtonsTop, false));
        let polled = store.meta();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsRight, false));
        let settled = store.meta();
        let point = TouchPoint::new(50, 50);

        for during_poll in [true, false] {
            let mut ctrl = TouchPollController::new();
            let pre = if during_poll { old } else { polled };
            let down = ctrl.on_sample(
                Some(point),
                100,
                pre,
                polled,
                |dst| {
                    assert!(!during_poll, "a changed poll epoch must skip the snapshot");
                    store.snapshot(dst)
                },
                |_, _| panic!("a mismatched frame must not interpret the coordinates"),
            );
            assert_eq!(
                down,
                TouchPollOutcome {
                    action: None,
                    gesture: None,
                    edge_slide: None,
                    record_physical_activity: true,
                    activity_view: None,
                }
            );
            assert!(ctrl.contact_veto());
            assert_eq!(ctrl.active_epoch(), None);

            let mut sample = |point, time| {
                ctrl.on_sample(
                    point,
                    time,
                    settled,
                    settled,
                    |dst| store.snapshot(dst),
                    identity_map,
                )
            };
            assert_eq!(sample(Some(point), 120), TouchPollOutcome::NONE);
            assert_eq!(sample(None, 140), TouchPollOutcome::NONE);
            assert!(sample(Some(point), 200).record_physical_activity);
            assert_eq!(
                sample(None, 240).action,
                Some((UiAction::LegacyButton(Button::Previous), settled.epoch))
            );
            assert!(!ctrl.contact_veto());
        }
    }

    #[test]
    fn pr416_idle_veto_timeout_wraps_without_rearming_the_same_finger() {
        let store = TouchFrameStore::new();
        let inactive = store.meta();
        let mut ctrl = TouchPollController::new();
        let point = Some(TouchPoint::new(50, 50));
        let moved = Some(TouchPoint::new(50, 67));
        let sample = |ctrl: &mut TouchPollController, point, time| {
            ctrl.on_sample(
                point,
                time,
                inactive,
                inactive,
                |dst| store.snapshot(dst),
                identity_map,
            )
        };

        assert!(sample(&mut ctrl, point, u32::MAX - 4_000).record_physical_activity);
        assert_eq!(
            sample(&mut ctrl, moved, u32::MAX - 1_000),
            TouchPollOutcome::NONE
        );
        assert_eq!(
            ctrl.on_no_report(6_998, inactive, inactive),
            TouchPollOutcome::NONE
        );
        assert!(ctrl.contact_veto());
        assert_eq!(
            ctrl.on_no_report(6_999, inactive, inactive),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.contact_veto());

        assert_eq!(sample(&mut ctrl, point, 7_020), TouchPollOutcome::NONE);
        assert!(!ctrl.contact_veto());
        assert_eq!(sample(&mut ctrl, None, 7_040), TouchPollOutcome::NONE);
        assert!(sample(&mut ctrl, point, 7_060).record_physical_activity);
        assert!(ctrl.contact_veto());
    }

    /// The input task's poll period.
    const POLL_MS: u32 = 15;
    const HOUR_MS: u32 = 3_600_000;

    /// Reports `raw_at` on every poll for an hour, then lifts. Returns when the
    /// veto went and every outcome that was not empty.
    fn hold_for_an_hour(
        store: &TouchFrameStore,
        ctrl: &mut TouchPollController,
        raw_at: impl Fn(u32) -> TouchPoint,
    ) -> (Option<u32>, std::vec::Vec<(u32, TouchPollOutcome)>) {
        let meta = store.meta();
        let mut veto_ended = None;
        let mut outcomes = std::vec::Vec::new();
        for now in (0..=HOUR_MS).step_by(POLL_MS as usize) {
            let raw = (now < HOUR_MS).then(|| raw_at(now));
            let out = ctrl.on_sample(
                raw,
                now,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            );
            if out != TouchPollOutcome::NONE {
                outcomes.push((now, out));
            }
            if ctrl.contact_veto() {
                assert_eq!(veto_ended, None, "the veto came back at {now}");
            } else {
                veto_ended.get_or_insert(now);
            }
        }
        (veto_ended, outcomes)
    }

    #[test]
    fn a_contact_that_reports_one_point_for_an_hour_stops_vetoing_sleep() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let mut ctrl = TouchPollController::new();
        // The point trembles by as much as a tap may drift.
        let (veto_ended, outcomes) = hold_for_an_hour(&store, &mut ctrl, |now| {
            TouchPoint::new(50 + (now / POLL_MS % 2) as u16 * 16, 50)
        });
        assert!(veto_ended.is_some_and(|ms| ms <= 8_000 + POLL_MS));
        // Activity once, at the touch-down, and no action from the lift.
        assert!(outcomes[0].1.record_physical_activity);
        assert!(outcomes[1..]
            .iter()
            .all(|(_, out)| !out.record_physical_activity));
        assert!(outcomes.iter().all(|(_, out)| out.action.is_none()));
        assert!(!ctrl.is_stale());
    }

    /// Reports `raw_at` on every poll before `lift_ms`, lifts there, and then
    /// taps. Returns the outcomes of the lift and of the tap.
    fn hold_then_tap(
        lift_ms: u32,
        raw_at: impl Fn(u32) -> TouchPoint,
    ) -> (TouchPollOutcome, TouchPollOutcome) {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();
        let mut sample = |raw, now| {
            ctrl.on_sample(
                raw,
                now,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            )
        };
        for now in (0..lift_ms).step_by(POLL_MS as usize) {
            assert_eq!(sample(Some(raw_at(now)), now).action, None, "at {now}");
        }
        let lift = sample(None, lift_ms);
        sample(Some(TouchPoint::new(50, 50)), lift_ms + 100);
        let tap = sample(None, lift_ms + 150);
        assert!(!ctrl.contact_veto());
        (lift, tap)
    }

    #[test]
    fn a_lift_that_is_the_first_sample_after_the_limit_is_not_a_tap() {
        let still = |_| TouchPoint::new(50, 50);
        // The last report before each lift is under the limit. 7,999 is in time.
        let (lift, _) = hold_then_tap(7_999, still);
        assert!(lift.action.is_some());
        for lift_ms in [8_000, 8_009] {
            let (lift, tap) = hold_then_tap(lift_ms, still);
            assert_eq!(lift.action, None, "at {lift_ms}");
            assert_eq!(lift.gesture, stationary_timeout(1, 1));
            assert!(tap.action.is_some(), "the next tap has to work");
        }
    }

    #[test]
    fn a_moving_contact_that_lifts_just_past_a_minute_does_nothing() {
        // Out past the tap drift and back again, so that only the minute ends it.
        let wander = |now| TouchPoint::new(50 + (now / 3_000 % 2) as u16 * 20, 50);
        let (lift, tap) = hold_then_tap(60_000, wander);
        assert_eq!(lift.action, None);
        assert!(matches!(
            lift.gesture,
            Some(GestureEvent::Canceled {
                reason: CancelReason::Canceled,
                ..
            })
        ));
        assert!(tap.action.is_some(), "the next tap has to work");
    }

    #[test]
    fn several_contacts_that_report_for_an_hour_stop_vetoing_sleep() {
        let store = TouchFrameStore::new();
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();
        assert!(ctrl.on_multi_contact(0).record_physical_activity);
        for now in (POLL_MS..HOUR_MS).step_by(POLL_MS as usize) {
            // Every 1.5 seconds the controller reports only one of the two contacts.
            let out = if now % 1_500 == 0 {
                let raw = Some(TouchPoint::new(50, 50));
                ctrl.on_sample(
                    raw,
                    now,
                    meta,
                    meta,
                    |dst| store.snapshot(dst),
                    identity_map,
                )
            } else {
                ctrl.on_multi_contact(now)
            };
            assert_eq!(out, TouchPollOutcome::NONE);
            assert_eq!(ctrl.contact_veto(), now < 8_000, "at {now}");
        }
    }

    #[test]
    fn the_finger_that_stays_after_two_contacts_has_not_moved() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();
        for now in (0..12_000).step_by(POLL_MS as usize) {
            // The second finger is far from the first, which lifts at 3 seconds.
            let raw = match now {
                0..2_000 => TouchPoint::new(50, 50),
                2_000..3_000 => {
                    ctrl.on_multi_contact(now);
                    continue;
                }
                _ => TouchPoint::new(400, 700),
            };
            ctrl.on_sample(
                Some(raw),
                now,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            );
            assert_eq!(ctrl.contact_veto(), now < 8_000, "at {now}");
        }
    }

    /// A drag may hold off the sleep while it moves, for a minute at most.
    #[test]
    fn a_drag_that_never_stops_vetoes_sleep_for_a_minute() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let mut ctrl = TouchPollController::new();
        // 20 pixels a second, up and down the long side.
        let (veto_ended, outcomes) = hold_for_an_hour(&store, &mut ctrl, |now| {
            let along = now / 50 % 1_400;
            TouchPoint::new(50, along.min(1_400 - along) as u16)
        });
        assert_eq!(veto_ended, Some(60_000));
        assert_eq!(
            outcomes[1..],
            [(
                60_000,
                TouchPollOutcome {
                    gesture: Some(GestureEvent::Canceled {
                        contact: ContactIdentity {
                            id: 1,
                            frame_epoch: store.meta().epoch,
                        },
                        reason: CancelReason::Canceled,
                    }),
                    ..TouchPollOutcome::NONE
                }
            )]
        );
    }

    #[test]
    fn a_hold_and_a_swipe_still_work_when_every_poll_reports() {
        let mut store = TouchFrameStore::new();
        let mut map = sample_map(DisplayOrientation::PortraitButtonsLeft, true);
        map.set_swipe(app_core::touch::SwipePolicy::READING_TOUCH);
        store.publish(&map);
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();
        let mut contact = |start_ms: u32, points: &[TouchPoint]| {
            let mut actions = std::vec::Vec::new();
            for (poll, raw) in points.iter().copied().map(Some).chain([None]).enumerate() {
                let now = start_ms + poll as u32 * POLL_MS;
                let out = ctrl.on_sample(
                    raw,
                    now,
                    meta,
                    meta,
                    |dst| store.snapshot(dst),
                    identity_map,
                );
                actions.extend(out.action.map(|(action, _)| action));
            }
            actions
        };
        // Two seconds on a control that has a hold action.
        assert_eq!(
            contact(0, &[TouchPoint::new(50, 50); 134]),
            [UiAction::LegacyButton(Button::Back)]
        );
        let swipe: std::vec::Vec<_> = (0..20)
            .map(|step| TouchPoint::new(400 - step * 10, 400))
            .collect();
        assert_eq!(contact(10_000, &swipe), [UiAction::PageNext]);
    }

    #[test]
    fn power_and_nav_buttons_and_error_cancel_cleanly() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();

        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        // Physical nav button cancels touch gesture, keeps veto up to 8s.
        ctrl.cancel_for_physical_input(false, 120);
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(
                None,
                140,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map
            ),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.contact_veto());

        // Physical Power clears veto immediately and suppresses same finger until lift.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        ctrl.cancel_for_physical_input(true, 220);
        assert!(!ctrl.contact_veto());
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(
                None,
                240,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map
            ),
            TouchPollOutcome::NONE
        );

        // Transport error clears veto and suppresses until lift.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            300,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        ctrl.on_transport_error(meta, meta);
        assert!(!ctrl.contact_veto());
        assert!(ctrl.is_stale());
    }

    #[test]
    fn move_to_deactivation_clears_stationary_veto_and_expires_consumed_veto() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, true));
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();

        // StationaryTimeout triggered on a move_to sample clears veto immediately.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let timed_out = ctrl.on_sample(
            Some(TouchPoint::new(51, 50)),
            8_100,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            timed_out,
            TouchPollOutcome {
                gesture: stationary_timeout(1, meta.epoch),
                ..TouchPollOutcome::NONE
            }
        );
        assert!(!ctrl.contact_veto());
        assert!(ctrl.is_stale());

        let _ = ctrl.on_sample(
            None,
            8_120,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert!(!ctrl.is_stale());

        // LongPress resolved via move_to enters stale_until_lift with an 8s expiry deadline.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            10_000,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let held = ctrl.on_sample(
            Some(TouchPoint::new(51, 50)),
            10_450,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            held,
            TouchPollOutcome {
                action: Some((UiAction::LegacyButton(Button::Back), meta.epoch)),
                gesture: Some(GestureEvent::LongPress {
                    contact: ContactIdentity {
                        id: 2,
                        frame_epoch: meta.epoch,
                    },
                    start: TouchPoint::new(50, 50),
                    current: TouchPoint::new(51, 50),
                }),
                edge_slide: None,
                record_physical_activity: false,
                activity_view: Some(AppView::Reading),
            }
        );
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // Moves keep the physical veto alive even after a consumed action
        // changes the frame. Eight seconds without one expires it.
        store.invalidate();
        let invalid = store.meta();
        for (now, y) in [(15_000, 70), (19_000, 90), (23_000, 110)] {
            assert_eq!(
                ctrl.on_sample(
                    Some(TouchPoint::new(51, y)),
                    now,
                    invalid,
                    invalid,
                    |dst| store.snapshot(dst),
                    identity_map,
                ),
                TouchPollOutcome::NONE
            );
            assert!(ctrl.contact_veto());
        }
        assert_eq!(
            ctrl.on_no_report(30_999, invalid, invalid),
            TouchPollOutcome::NONE
        );
        assert!(ctrl.contact_veto());
        assert_eq!(
            ctrl.on_no_report(31_000, invalid, invalid),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.contact_veto());
    }

    #[test]
    fn activity_view_tracks_accepted_frame_and_defaults_none_when_inactive() {
        let mut store = TouchFrameStore::new();
        let mut map = sample_map(DisplayOrientation::PortraitButtonsLeft, false);
        map.view = AppView::Library;
        store.publish(&map);
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();

        let down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(down.activity_view, Some(AppView::Library));

        let up = ctrl.on_sample(
            None,
            130,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(up.activity_view, Some(AppView::Library));
        assert_eq!(ctrl.active_view(), AppView::Library);

        // Pre/post epoch skew rejects touch-down with activity_view = None so caller uses post-poll view.
        let mut map2 = sample_map(DisplayOrientation::PortraitButtonsLeft, false);
        map2.view = AppView::Settings;
        store.publish(&map2);
        let post_meta = store.meta();
        let skewed = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            meta,
            post_meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            skewed,
            TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide: None,
                record_physical_activity: true,
                activity_view: None,
            }
        );
    }

    #[test]
    fn epoch_change_on_release_discards_tap_and_rearms_for_next_tap() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let meta1 = store.meta();
        let mut ctrl = TouchPollController::new();

        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            meta1,
            meta1,
            |dst| store.snapshot(dst),
            identity_map,
        );

        // Publish a new frame epoch before the release poll runs.
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let meta2 = store.meta();
        let up = ctrl.on_sample(
            None,
            130,
            meta2,
            meta2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(up, TouchPollOutcome::NONE);
        assert!(!ctrl.is_stale());
        assert!(!ctrl.contact_veto());

        // Very next tap against the settled frame must succeed immediately.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            meta2,
            meta2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let up2 = ctrl.on_sample(
            None,
            230,
            meta2,
            meta2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            up2,
            TouchPollOutcome {
                action: Some((UiAction::LegacyButton(Button::Previous), meta2.epoch)),
                gesture: tapped(2, meta2.epoch),
                edge_slide: None,
                record_physical_activity: false,
                activity_view: Some(AppView::Reading),
            }
        );
    }

    #[test]
    fn transport_error_while_idle_allows_retry_while_active_suppresses_until_lift() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();

        // Idle GT911 error must not poison a pending retry packet for a fresh touch-down.
        ctrl.on_transport_error(meta, meta);
        assert!(!ctrl.is_stale());
        assert!(!ctrl.contact_veto());

        let down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(down.activity_view, Some(AppView::Reading));
        let up = ctrl.on_sample(
            None,
            130,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            up.action,
            Some((UiAction::LegacyButton(Button::Previous), meta.epoch))
        );

        // Active contact I2C error must suppress the rest of the contact until lift.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            meta,
            meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        ctrl.on_transport_error(meta, meta);
        assert!(!ctrl.contact_veto());
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(
                Some(TouchPoint::new(50, 50)),
                220,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );
        assert_eq!(
            ctrl.on_sample(
                None,
                250,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.is_stale());
    }

    #[test]
    fn retained_gt911_retry_is_fenced_to_origin_frame_across_epoch_changes() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let epoch1 = store.meta();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let epoch2 = store.meta();
        let mut ctrl = TouchPollController::new();

        // 1. Cross-frame retry (failed on epoch1, retried on epoch2) is suppressed until clean lift.
        ctrl.on_transport_error(epoch1, epoch1);
        let down_stale = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            epoch2,
            epoch2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            down_stale,
            TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide: None,
                record_physical_activity: true,
                activity_view: None,
            }
        );
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(
                None,
                140,
                epoch2,
                epoch2,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.is_stale());
        assert!(!ctrl.contact_veto());

        // Clean tap on epoch2 recovers normally.
        assert_eq!(
            ctrl.on_sample(
                Some(TouchPoint::new(50, 50)),
                200,
                epoch2,
                epoch2,
                |dst| store.snapshot(dst),
                identity_map,
            )
            .activity_view,
            Some(AppView::Reading)
        );
        assert_eq!(
            ctrl.on_sample(
                None,
                230,
                epoch2,
                epoch2,
                |dst| store.snapshot(dst),
                identity_map,
            )
            .action,
            Some((UiAction::LegacyButton(Button::Previous), epoch2.epoch))
        );

        // 2. Repeated failures spanning multiple epochs preserve earliest origin / suppress retry.
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let epoch3 = store.meta();
        ctrl.on_transport_error(epoch1, epoch1);
        ctrl.on_transport_error(epoch2, epoch2);
        let multi_retry = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            300,
            epoch3,
            epoch3,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(multi_retry.action, None);
        assert_eq!(multi_retry.activity_view, None);
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(
                None,
                320,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );

        // 3. Frame change during failed poll (pre=epoch2, post=epoch3) suppresses retry on epoch3.
        ctrl.on_transport_error(epoch2, epoch3);
        let mid_poll_skew = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            400,
            epoch3,
            epoch3,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(mid_poll_skew.activity_view, None);
        assert!(ctrl.is_stale());
        let _ = ctrl.on_sample(
            None,
            420,
            epoch3,
            epoch3,
            |dst| store.snapshot(dst),
            identity_map,
        );

        // 4. Inactive or overflowed origin frame suppresses retry even once active frame settles.
        let inactive = PublishedFrameMeta {
            active: false,
            ..epoch1
        };
        let overflowed = PublishedFrameMeta {
            overflowed: true,
            ..epoch1
        };
        for bad_origin in [inactive, overflowed] {
            ctrl.on_transport_error(bad_origin, bad_origin);
            let bad_retry = ctrl.on_sample(
                Some(TouchPoint::new(50, 50)),
                500,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            );
            assert_eq!(bad_retry.activity_view, None);
            assert!(ctrl.is_stale());
            let _ = ctrl.on_sample(
                None,
                520,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            );
        }

        // 5. Ok(None) clears retained-packet retry state so a subsequent tap works.
        ctrl.on_transport_error(epoch1, epoch1);
        assert_eq!(
            ctrl.on_no_report(600, epoch3, epoch3),
            TouchPollOutcome::NONE
        );
        assert_eq!(
            ctrl.on_sample(
                Some(TouchPoint::new(50, 50)),
                620,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            )
            .activity_view,
            Some(AppView::Reading)
        );
        assert_eq!(
            ctrl.on_sample(
                None,
                650,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            )
            .action,
            Some((UiAction::LegacyButton(Button::Previous), epoch3.epoch))
        );

        // 6. Release packet while retry is pending clears retry state cleanly.
        ctrl.on_transport_error(epoch1, epoch1);
        assert_eq!(
            ctrl.on_sample(
                None,
                700,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );
        assert_eq!(
            ctrl.on_sample(
                Some(TouchPoint::new(50, 50)),
                720,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            )
            .activity_view,
            Some(AppView::Reading)
        );
        assert_eq!(
            ctrl.on_sample(
                None,
                740,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            )
            .action,
            Some((UiAction::LegacyButton(Button::Previous), epoch3.epoch))
        );

        // 7. Physical input during pending retry suppresses any pending contact on that frame.
        ctrl.on_transport_error(epoch3, epoch3);
        ctrl.cancel_for_physical_input(false, 800);
        let post_phys = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            810,
            epoch3,
            epoch3,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(post_phys.activity_view, None);
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(
                None,
                840,
                epoch3,
                epoch3,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.is_stale());
    }

    #[test]
    fn home_held_suppresses_glass_gesture_while_retaining_veto() {
        let mut store = TouchFrameStore::new();
        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::LandscapeButtonsTop,
            AppView::Reading,
            TouchModal::None,
        );
        map.push(HitTarget::tap_only(
            app_core::touch::Rect::new(0, 0, 120, 120),
            UiAction::LegacyButton(Button::Previous),
        ));
        store.publish(&map);
        let epoch1 = store.meta();
        let mut ctrl = TouchPollController::new();

        // 1. Glass touch begins while capacitive Home is held down: controller cancels
        // immediately, keeps the physical contact veto, and suppresses release even on lift
        // while Home remains held or after Home releases mid-contact.
        let down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(down.activity_view, Some(AppView::Reading));
        ctrl.cancel_for_physical_input(false, 100);
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        let moved = ctrl.on_sample(
            Some(TouchPoint::new(52, 50)),
            115,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(moved.action, None);
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        let lifted = ctrl.on_sample(
            None,
            130,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(lifted, TouchPollOutcome::NONE);
        assert!(!ctrl.contact_veto());
        assert!(!ctrl.is_stale());

        // 2. After a clean lift, a subsequent tap acts normally.
        let next_down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(next_down.activity_view, Some(AppView::Reading));
        let next_up = ctrl.on_sample(
            None,
            230,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            next_up.action,
            Some((UiAction::LegacyButton(Button::Previous), epoch1.epoch))
        );
    }

    #[test]
    fn rescan_progress_preserves_back_action_epoch_across_progress_repaints() {
        let mut store = TouchFrameStore::new();
        let mut plate = HitMap::EMPTY;
        plate.reset(
            DisplayOrientation::LandscapeButtonsTop,
            AppView::Library,
            app_core::touch::TouchModal::LibraryHeld,
        );
        plate.push(HitTarget::tap_only(
            app_core::touch::Rect::new(0, 0, 120, 120),
            UiAction::LegacyButton(Button::Back),
        ));
        store.publish_rescan_plate(&plate, 17, false);
        let start_meta = store.meta();
        let mut ctrl = TouchPollController::new();

        // Tap Back against the initial rescan plate -> carries initial action_epoch.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            start_meta,
            start_meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let released = ctrl.on_sample(
            None,
            130,
            start_meta,
            start_meta,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            released.action,
            Some((
                UiAction::LegacyButton(Button::Back),
                start_meta.action_epoch
            ))
        );

        // Progress repaint advances `epoch` while preserving `action_epoch`, so the
        // queued Back action still validates against `store.meta().action_epoch`.
        store.invalidate_preserving_rescan_action();
        let mid_flush = store.meta();
        assert!(!mid_flush.active);
        store.publish_rescan_plate(&plate, 17, true);
        let progress_meta = store.meta();
        assert_ne!(progress_meta.epoch, start_meta.epoch);
        assert_eq!(progress_meta.action_epoch, start_meta.action_epoch);
    }

    #[test]
    fn multi_contact_cancels_active_gesture_without_synthetic_release_until_lift() {
        let mut store = TouchFrameStore::new();
        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::LandscapeButtonsTop,
            AppView::Reading,
            TouchModal::None,
        );
        map.push(HitTarget::tap_only(
            app_core::touch::Rect::new(0, 0, 800, 480),
            UiAction::LegacyButton(Button::Next),
        ));
        map.set_swipe(app_core::touch::SwipePolicy::LEGACY_NAV);
        store.publish(&map);
        let epoch1 = store.meta();
        let mut ctrl = TouchPollController::new();

        // 1. Finger 1 lands at (100, 300).
        let down = ctrl.on_sample(
            Some(TouchPoint::new(100, 300)),
            100,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(down.activity_view, Some(AppView::Reading));
        assert!(ctrl.contact_veto());

        // 2. Second finger lands at (300, 300): cancel gesture, retain veto, no release event.
        let multi = ctrl.on_multi_contact(115);
        assert_eq!(multi, TouchPollOutcome::NONE);
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // 3. Finger 1 lifts so GT911 slot 0 jumps to (300, 300): suppressed, no swipe/tap.
        let moved_to_second = ctrl.on_sample(
            Some(TouchPoint::new(300, 300)),
            130,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(moved_to_second, TouchPollOutcome::NONE);
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // 4. Finger 2 lifts -> clears stale & veto with zero action.
        let all_up = ctrl.on_sample(
            None,
            150,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(all_up, TouchPollOutcome::NONE);
        assert!(!ctrl.contact_veto());
        assert!(!ctrl.is_stale());

        // 5. Simultaneous two-finger down from idle records activity & stays suppressed until lift.
        let sim_down = ctrl.on_multi_contact(200);
        assert_eq!(
            sim_down,
            TouchPollOutcome {
                action: None,
                gesture: None,
                edge_slide: None,
                record_physical_activity: true,
                activity_view: None,
            }
        );
        assert!(ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // Stationary timeout followed by another multi-contact does not re-arm timed-out veto.
        let timeout_ms = 200 + GestureConfig::DEFAULT.max_stationary_hold_ms;
        assert_eq!(ctrl.on_multi_contact(timeout_ms), TouchPollOutcome::NONE);
        assert!(!ctrl.contact_veto());
        assert_eq!(
            ctrl.on_sample(
                None,
                timeout_ms + 20,
                epoch1,
                epoch1,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );

        // 6. Clean single tap afterwards works normally.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(100, 300)),
            timeout_ms + 40,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let next_up = ctrl.on_sample(
            None,
            timeout_ms + 60,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            next_up.action,
            Some((UiAction::LegacyButton(Button::Next), epoch1.action_epoch))
        );
    }

    #[test]
    fn status_read_error_during_repaint_fences_unacknowledged_contact() {
        let mut store = TouchFrameStore::new();
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        store.invalidate();
        let painting = store.meta();
        let mut ctrl = TouchPollController::new();

        // Even a failed status read can leave a ready packet unread. It is
        // not safe to assign its eventual point to the newly settled frame.
        ctrl.on_transport_error(painting, painting);
        store.publish(&sample_map(DisplayOrientation::PortraitButtonsLeft, false));
        let settled = store.meta();
        let down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            100,
            settled,
            settled,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(down.activity_view, None);
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(
                None,
                130,
                settled,
                settled,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );

        // A successful no-packet poll establishes that the retry is no
        // longer pending, so an unrelated later tap can proceed normally.
        ctrl.on_transport_error(painting, painting);
        assert_eq!(
            ctrl.on_no_report(160, settled, settled),
            TouchPollOutcome::NONE
        );
        let down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            settled,
            settled,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(down.activity_view, Some(AppView::Reading));
        let up = ctrl.on_sample(
            None,
            230,
            settled,
            settled,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            up.action,
            Some((
                UiAction::LegacyButton(Button::Previous),
                settled.action_epoch
            ))
        );
    }

    #[test]
    fn power_cancels_pending_retry_without_rearming_veto_or_activity() {
        let mut store = TouchFrameStore::new();
        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::LandscapeButtonsTop,
            AppView::Reading,
            TouchModal::None,
        );
        map.push(HitTarget::tap_only(
            app_core::touch::Rect::new(0, 0, 120, 120),
            UiAction::LegacyButton(Button::Previous),
        ));
        store.publish(&map);
        let epoch1 = store.meta();
        let mut ctrl = TouchPollController::new();

        // 1. Confirmed PointRead/StatusClear fails while idle -> retry_origin armed.
        ctrl.on_transport_error(epoch1, epoch1);
        assert!(!ctrl.contact_veto());
        assert!(!ctrl.is_stale());

        // 2. Explicit Power press clears veto and keeps pending retry stale until lift.
        ctrl.cancel_for_physical_input(true, 100);
        assert!(!ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // 3. Retained point delivery stays completely ignored (no veto, no physical activity).
        let retained = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            120,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(retained, TouchPollOutcome::NONE);
        assert!(!ctrl.contact_veto());
        assert!(ctrl.is_stale());

        // 4. Lift clears stale_until_lift, and a subsequent tap on the same frame works.
        assert_eq!(
            ctrl.on_sample(
                None,
                140,
                epoch1,
                epoch1,
                |dst| store.snapshot(dst),
                identity_map,
            ),
            TouchPollOutcome::NONE
        );
        assert!(!ctrl.is_stale());
        let next_down = ctrl.on_sample(
            Some(TouchPoint::new(50, 50)),
            200,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(next_down.activity_view, Some(AppView::Reading));
        let next_up = ctrl.on_sample(
            None,
            230,
            epoch1,
            epoch1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            next_up.action,
            Some((
                UiAction::LegacyButton(Button::Previous),
                epoch1.action_epoch
            ))
        );
    }

    fn edge_slide_reading_map(orientation: DisplayOrientation) -> HitMap {
        let mut map = sample_map(orientation, false);
        map.set_swipe(app_core::touch::SwipePolicy::READING_TOUCH);
        map.set_edge_slide_enabled(true);
        map
    }

    #[test]
    fn touch_poll_controller_emits_edge_slide_outcomes_and_handles_conflicts_timeouts_and_stale() {
        use app_core::touch::EdgeSide;

        let mut store = TouchFrameStore::new();
        store.publish(&edge_slide_reading_map(
            DisplayOrientation::PortraitButtonsLeft,
        ));
        let meta1 = store.meta();
        assert!(meta1.edge_slide_enabled);
        let mut ctrl = TouchPollController::new();

        // 1. Clean release edge slide emits Start, Update, End(Released).
        let down = ctrl.on_sample(
            Some(TouchPoint::new(15, 300)),
            100,
            meta1,
            meta1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(down.edge_slide, None);
        assert_eq!(down.activity_view, Some(AppView::Reading));

        let mv1 = ctrl.on_sample(
            Some(TouchPoint::new(15, 276)),
            120,
            meta1,
            meta1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            mv1.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: meta1.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -24,
                kind: EdgeSlideKind::Start,
            })
        );

        let mv2 = ctrl.on_sample(
            Some(TouchPoint::new(15, 220)),
            140,
            meta1,
            meta1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            mv2.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: meta1.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -80,
                kind: EdgeSlideKind::Update,
            })
        );

        let up = ctrl.on_sample(
            None,
            160,
            meta1,
            meta1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            up.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: meta1.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -80,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
            })
        );

        // 2. Stale frame on move, release, and on_no_report ends an active slide cleanly.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(780, 300)),
            200,
            meta1,
            meta1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let start2 = ctrl.on_sample(
            Some(TouchPoint::new(780, 276)),
            220,
            meta1,
            meta1,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert!(matches!(
            start2.edge_slide,
            Some(EdgeSlideEvent {
                side: EdgeSide::Right,
                kind: EdgeSlideKind::Start,
                ..
            })
        ));
        store.invalidate();
        let inv = store.meta();
        let no_rep = ctrl.on_no_report(240, inv, inv);
        assert_eq!(
            no_rep.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: meta1.epoch,
                },
                side: EdgeSide::Right,
                total_dy: -24,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            })
        );
        assert!(ctrl.is_stale());
        assert_eq!(
            ctrl.on_sample(None, 260, inv, inv, |dst| store.snapshot(dst), identity_map),
            TouchPollOutcome::NONE
        );

        // Stale frame directly on move and on release while still lifted.
        store.publish(&edge_slide_reading_map(
            DisplayOrientation::PortraitButtonsLeft,
        ));
        let meta2 = store.meta();
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 300)),
            300,
            meta2,
            meta2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 276)),
            320,
            meta2,
            meta2,
            |dst| store.snapshot(dst),
            identity_map,
        );
        store.publish(&edge_slide_reading_map(
            DisplayOrientation::PortraitButtonsLeft,
        ));
        let meta3 = store.meta();
        let stale_mv = ctrl.on_sample(
            Some(TouchPoint::new(15, 220)),
            340,
            meta3,
            meta3,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            stale_mv.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 3,
                    frame_epoch: meta2.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -24,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            })
        );
        let _ = ctrl.on_sample(
            None,
            360,
            meta3,
            meta3,
            |dst| store.snapshot(dst),
            identity_map,
        );

        // Stale frame detected at lift (`on_sample(None)` on frame epoch mismatch).
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 300)),
            400,
            meta3,
            meta3,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 276)),
            420,
            meta3,
            meta3,
            |dst| store.snapshot(dst),
            identity_map,
        );
        store.publish(&edge_slide_reading_map(
            DisplayOrientation::PortraitButtonsLeft,
        ));
        let meta4 = store.meta();
        let stale_up = ctrl.on_sample(
            None,
            440,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            stale_up.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 4,
                    frame_epoch: meta3.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -24,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            })
        );

        // 3. Physical input (Power / nav / Home), multi-contact, and transport errors cancel with End.
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 300)),
            500,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 270)),
            520,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            ctrl.cancel_for_physical_input(true, 530),
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 5,
                    frame_epoch: meta4.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -30,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            })
        );
        assert!(!ctrl.contact_veto());
        let _ = ctrl.on_sample(
            None,
            540,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );

        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 300)),
            600,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 270)),
            620,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let multi = ctrl.on_multi_contact(630);
        assert_eq!(
            multi.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 6,
                    frame_epoch: meta4.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -30,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            })
        );
        assert!(ctrl.contact_veto());
        let _ = ctrl.on_sample(
            None,
            640,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );

        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 300)),
            700,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 270)),
            720,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert_eq!(
            ctrl.on_transport_error(meta4, meta4),
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 7,
                    frame_epoch: meta4.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -30,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(
                    CancelReason::TransportError
                )),
            })
        );
        assert_eq!(
            ctrl.on_sample(
                None,
                740,
                meta4,
                meta4,
                |dst| store.snapshot(dst),
                identity_map
            ),
            TouchPollOutcome::NONE
        );

        // 4. 8 s stationary timeout across u32 wraparound clears contact_veto and suppresses lift action.
        let t0 = u32::MAX - 500;
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 300)),
            t0,
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        let _ = ctrl.on_sample(
            Some(TouchPoint::new(15, 260)),
            t0.wrapping_add(20),
            meta4,
            meta4,
            |dst| store.snapshot(dst),
            identity_map,
        );
        assert!(ctrl.contact_veto());
        let t_out = ctrl.on_no_report(t0.wrapping_add(8_020), meta4, meta4);
        assert_eq!(
            t_out.edge_slide,
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id: 8,
                    frame_epoch: meta4.epoch,
                },
                side: EdgeSide::Left,
                total_dy: -40,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(
                    CancelReason::StationaryTimeout
                )),
            })
        );
        assert!(!ctrl.contact_veto());
        assert_eq!(
            ctrl.on_sample(
                None,
                t0.wrapping_add(8_100),
                meta4,
                meta4,
                |dst| store.snapshot(dst),
                identity_map
            ),
            TouchPollOutcome::NONE
        );
    }

    /// A hub map with a dismiss swipe, an outside tap and both light tracks.
    /// Each rule runs from x 100 to x 379.
    fn hub_light_map() -> HitMap {
        use app_core::touch::{Rect, SwipePolicy, TouchModal};
        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Reading,
            TouchModal::ReadingSheet,
        );
        map.push_light_track(false, Rect::new(88, 600, 304, 64));
        map.push_light_track(true, Rect::new(88, 664, 304, 64));
        map.set_swipe(SwipePolicy::READING_HUB);
        map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
        map
    }

    #[test]
    fn a_hub_track_contact_is_a_light_slide_and_never_an_action() {
        use app_core::touch::EdgeSide;

        let mut store = TouchFrameStore::new();
        store.publish(&hub_light_map());
        let meta = store.meta();
        let mut ctrl = TouchPollController::new();
        let sample = |ctrl: &mut TouchPollController,
                      store: &TouchFrameStore,
                      point: Option<(u16, u16)>,
                      now_ms: u32,
                      meta: PublishedFrameMeta| {
            ctrl.on_sample(
                point.map(|(x, y)| TouchPoint::new(x, y)),
                now_ms,
                meta,
                meta,
                |dst| store.snapshot(dst),
                identity_map,
            )
        };
        let slide = |id: u32, side, total_dy, kind| {
            Some(EdgeSlideEvent {
                contact: ContactIdentity {
                    id,
                    frame_epoch: meta.epoch,
                },
                side,
                total_dy,
                kind,
            })
        };

        // 1. A drag: the light follows from the first move past the tap
        // drift, and no page turn or dismiss comes of the sideways motion.
        let down = sample(&mut ctrl, &store, Some((170, 632)), 100, meta);
        assert_eq!((down.action, down.edge_slide), (None, None));
        let start = sample(&mut ctrl, &store, Some((240, 632)), 120, meta);
        assert_eq!(
            start.edge_slide,
            slide(1, EdgeSide::BrightnessTrack, 502, EdgeSlideKind::Start)
        );
        assert_eq!(start.action, None);
        let update = sample(&mut ctrl, &store, Some((310, 500)), 140, meta);
        assert_eq!(
            update.edge_slide,
            slide(1, EdgeSide::BrightnessTrack, 753, EdgeSlideKind::Update)
        );
        let up = sample(&mut ctrl, &store, None, 160, meta);
        assert_eq!(
            up.edge_slide,
            slide(
                1,
                EdgeSide::BrightnessTrack,
                753,
                EdgeSlideKind::End(EdgeSlideEndReason::Released)
            )
        );
        assert_eq!(up.action, None);
        assert_eq!(up.activity_view, Some(AppView::Reading));

        // 2. A tap is one released end at the tapped position.
        let _ = sample(&mut ctrl, &store, Some((310, 696)), 200, meta);
        let tap = sample(&mut ctrl, &store, None, 240, meta);
        assert_eq!(
            tap.edge_slide,
            slide(
                2,
                EdgeSide::WarmthTrack,
                753,
                EdgeSlideKind::End(EdgeSlideEndReason::Released)
            )
        );
        assert_eq!(tap.action, None);

        // 3. A straight pull down from a track is not the dismiss swipe.
        let _ = sample(&mut ctrl, &store, Some((240, 632)), 300, meta);
        let _ = sample(&mut ctrl, &store, Some((244, 780)), 320, meta);
        let pulled = sample(&mut ctrl, &store, None, 340, meta);
        assert_eq!((pulled.action, pulled.edge_slide), (None, None));

        // 4. A frame change under the finger ends the drag as canceled, and
        // the finger does nothing more until it lifts.
        let _ = sample(&mut ctrl, &store, Some((170, 632)), 400, meta);
        let _ = sample(&mut ctrl, &store, Some((240, 632)), 420, meta);
        store.publish(&hub_light_map());
        let redrawn = store.meta();
        let fenced = sample(&mut ctrl, &store, Some((310, 632)), 440, redrawn);
        assert_eq!(
            fenced.edge_slide,
            slide(
                4,
                EdgeSide::BrightnessTrack,
                502,
                EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled))
            )
        );
        assert!(ctrl.is_stale());
        let held = sample(&mut ctrl, &store, Some((370, 632)), 460, redrawn);
        assert_eq!((held.action, held.edge_slide), (None, None));
        let lifted = sample(&mut ctrl, &store, None, 480, redrawn);
        assert_eq!((lifted.action, lifted.edge_slide), (None, None));

        // 5. Power or Home during a drag ends it at the last position.
        let _ = sample(&mut ctrl, &store, Some((170, 696)), 500, redrawn);
        let _ = sample(&mut ctrl, &store, Some((240, 696)), 520, redrawn);
        let canceled = ctrl.cancel_for_physical_input(true, 540);
        assert!(matches!(
            canceled,
            Some(EdgeSlideEvent {
                side: EdgeSide::WarmthTrack,
                total_dy: 502,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
                ..
            })
        ));

        // 6. The same contact on a frame without tracks swipes as before.
        let _ = sample(&mut ctrl, &store, None, 560, redrawn);
        store.publish(&edge_slide_reading_map(
            DisplayOrientation::PortraitButtonsLeft,
        ));
        let page = store.meta();
        let _ = sample(&mut ctrl, &store, Some((170, 632)), 600, page);
        let _ = sample(&mut ctrl, &store, Some((310, 632)), 620, page);
        let swiped = sample(&mut ctrl, &store, None, 640, page);
        assert_eq!(swiped.edge_slide, None);
        assert!(matches!(swiped.action, Some((UiAction::PagePrev, _))));
    }

    #[test]
    fn edge_slide_mailbox_respects_input_order_across_wrap() {
        use app_core::touch::EdgeSide;

        let mut mailbox = EdgeSlideMailbox::new();
        let earlier = ContactIdentity {
            id: 1,
            frame_epoch: 10,
        };
        let later = ContactIdentity {
            id: 2,
            frame_epoch: 10,
        };
        for (contact, order) in [(earlier, u32::MAX), (later, 0)] {
            for kind in [
                EdgeSlideKind::Start,
                EdgeSlideKind::End(EdgeSlideEndReason::Released),
            ] {
                assert!(mailbox.publish_ordered(
                    EdgeSlideEvent {
                        contact,
                        side: EdgeSide::Left,
                        total_dy: -24,
                        kind,
                    },
                    order,
                ));
            }
        }

        assert_eq!(mailbox.take_before(Some(0)).unwrap().contact, earlier);
        assert_eq!(mailbox.take_before(Some(0)), None);
        assert!(mailbox.has_pending());
        assert_eq!(mailbox.take_before(Some(1)).unwrap().contact, later);
        assert!(!mailbox.has_pending());
    }

    #[test]
    fn edge_slide_mailbox_preserves_post_drain_terminals_and_two_contact_slots() {
        use app_core::touch::EdgeSide;

        let mut mailbox = EdgeSlideMailbox::new();
        let c1 = ContactIdentity {
            id: 1,
            frame_epoch: 10,
        };
        let c2 = ContactIdentity {
            id: 2,
            frame_epoch: 10,
        };
        let c3 = ContactIdentity {
            id: 3,
            frame_epoch: 10,
        };

        // 1. Coalesces a complete Start + multiple Updates + End before app drains.
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -40,
            kind: EdgeSlideKind::Update,
        }));
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -50,
            kind: EdgeSlideKind::Update,
        }));
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -80,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));
        assert_eq!(
            mailbox.take_next(),
            Some(EdgeSlideBatch {
                contact: c1,
                side: EdgeSide::Left,
                saw_start: true,
                latest_update_dy: Some(-50),
                end: Some((EdgeSlideEndReason::Released, -80)),
            })
        );
        assert!(!mailbox.has_pending());

        // 2. Same contact receiving Update / End(Canceled) after app already drained Start (`active.is_none()`).
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -90,
            kind: EdgeSlideKind::Update,
        }));
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -90,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
        }));
        assert_eq!(
            mailbox.take_next(),
            Some(EdgeSlideBatch {
                contact: c1,
                side: EdgeSide::Left,
                saw_start: false,
                latest_update_dy: Some(-90),
                end: Some((EdgeSlideEndReason::Canceled(CancelReason::Canceled), -90)),
            })
        );
        assert_eq!(mailbox.take_next(), None);

        // 3. Two-slot preservation across two completed contacts + 3rd contact rejection.
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -24,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c2,
            side: EdgeSide::Right,
            total_dy: -80,
            kind: EdgeSlideKind::Start,
        }));
        assert!(mailbox.publish(EdgeSlideEvent {
            contact: c2,
            side: EdgeSide::Right,
            total_dy: -80,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));
        // Both slots now hold unconsumed terminals: 3rd contact is cleanly rejected (including later updates).
        assert!(!mailbox.publish(EdgeSlideEvent {
            contact: c3,
            side: EdgeSide::Left,
            total_dy: -24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(!mailbox.publish(EdgeSlideEvent {
            contact: c3,
            side: EdgeSide::Left,
            total_dy: -80,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));

        // FIFO drain returns finished (c1) then active (c2) untouched!
        assert_eq!(
            mailbox.take_next(),
            Some(EdgeSlideBatch {
                contact: c1,
                side: EdgeSide::Left,
                saw_start: true,
                latest_update_dy: Some(-24),
                end: Some((EdgeSlideEndReason::Released, -24)),
            })
        );
        assert_eq!(
            mailbox.take_next(),
            Some(EdgeSlideBatch {
                contact: c2,
                side: EdgeSide::Right,
                saw_start: true,
                latest_update_dy: Some(-80),
                end: Some((EdgeSlideEndReason::Released, -80)),
            })
        );
        assert_eq!(mailbox.take_next(), None);
    }
}
