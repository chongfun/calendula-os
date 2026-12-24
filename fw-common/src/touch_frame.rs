//! Coherent frame-fenced touch [`HitMap`] publication and idle-sleep contact veto.

use app_core::touch::{HitMap, TouchModal};
use app_core::SleepTrigger;
use core::cell::RefCell;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;

/// Lightweight published frame status safe to inspect without copying [`HitMap`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishedFrameMeta {
    pub epoch: u32,
    pub action_epoch: u32,
    pub active: bool,
    pub overflowed: bool,
    pub edge_slide_enabled: bool,
    pub modal: TouchModal,
    pub rescan_request_id: Option<u32>,
    pub type_relayout_request_id: Option<u32>,
    /// The frame is a reading page with nothing over it. Its page-turn zones
    /// stay live through a page-turn refresh, which keeps this frame's epoch.
    pub reading_page: bool,
}

impl PublishedFrameMeta {
    pub const INACTIVE: Self = Self {
        epoch: 0,
        action_epoch: 0,
        active: false,
        overflowed: false,
        edge_slide_enabled: false,
        modal: TouchModal::None,
        rescan_request_id: None,
        type_relayout_request_id: None,
        reading_page: false,
    };
}

/// Single critical-section store pairing frame generation, active visibility, and hit metadata.
pub struct TouchFrameStore {
    epoch: u32,
    action_epoch: u32,
    rescan_request_id: Option<u32>,
    type_relayout_request_id: Option<u32>,
    active: bool,
    map: HitMap,
}

impl TouchFrameStore {
    pub const fn new() -> Self {
        Self {
            epoch: 0,
            action_epoch: 0,
            rescan_request_id: None,
            type_relayout_request_id: None,
            active: false,
            map: HitMap::EMPTY,
        }
    }

    pub fn invalidate(&mut self) {
        self.active = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.action_epoch = self.epoch;
        self.rescan_request_id = None;
        self.type_relayout_request_id = None;
        self.map = HitMap::EMPTY;
    }

    /// Invalidates active touch polling during a rescan progress repaint while
    /// preserving the completed-action identity of the active rescan plate.
    pub fn invalidate_preserving_rescan_action(&mut self) {
        self.active = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.map = HitMap::EMPTY;
    }

    pub fn publish(&mut self, map: &HitMap) {
        self.epoch = self.epoch.wrapping_add(1);
        self.action_epoch = self.epoch;
        self.rescan_request_id = None;
        self.type_relayout_request_id = None;
        self.map = *map;
        self.active = !map.overflowed();
    }

    /// Fence the frame for a render about to start. Returns true when the
    /// frame was carried instead: a page turn draws the same zones, so the
    /// frame keeps its epoch, a finger already down keeps its contact, and
    /// a tap during the panel update is a page turn the app can queue.
    pub fn fence_for_render(&mut self, page_turn: bool) -> bool {
        if page_turn && self.active && self.map.is_bare_reading_page() {
            return true;
        }
        self.invalidate();
        false
    }

    /// Publish the map of a render that [`Self::fence_for_render`] carried.
    /// Kept in place when the new page routes touches the way the carried
    /// one does, and published as a new frame otherwise, which is also what
    /// happens if anything retired the frame while the page was drawn.
    pub fn publish_carried(&mut self, map: &HitMap) {
        if self.active && self.map.is_bare_reading_page() && self.map.routes_like(map) {
            self.map = *map;
        } else {
            self.publish(map);
        }
    }

    /// Publishes a Library rescan plate. When `progress_only` is true inside an
    /// active rescan group, `action_epoch` stays pinned to the initial rescan
    /// plate so already-queued `Back` actions survive percentage redraws while
    /// `epoch` still advances across every panel flush.
    pub fn publish_rescan_plate(&mut self, map: &HitMap, request_id: u32, progress_only: bool) {
        self.epoch = self.epoch.wrapping_add(1);
        if !progress_only || self.rescan_request_id != Some(request_id) {
            self.action_epoch = self.epoch;
        }
        self.rescan_request_id = (!map.overflowed()).then_some(request_id);
        self.type_relayout_request_id = None;
        self.map = *map;
        self.active = !map.overflowed();
    }

    /// Publishes a pending `TouchTypeSheet` plate whose only interactive target
    /// is `DismissReadingOverlay` for `request_id`.
    pub fn publish_type_relayout_plate(&mut self, map: &HitMap, request_id: u32) {
        self.epoch = self.epoch.wrapping_add(1);
        self.action_epoch = self.epoch;
        self.rescan_request_id = None;
        self.type_relayout_request_id = (!map.overflowed()).then_some(request_id);
        self.map = *map;
        self.active = !map.overflowed();
    }

    /// Retire old controls/contacts while preserving the visible Close.
    pub fn fence_type_relayout(&mut self, request_id: u32) {
        if !self.active || !self.map.retain_type_close() {
            self.invalidate();
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        self.action_epoch = self.epoch;
        self.rescan_request_id = None;
        self.type_relayout_request_id = Some(request_id);
    }

    pub fn meta(&self) -> PublishedFrameMeta {
        let overflowed = self.map.overflowed();
        PublishedFrameMeta {
            epoch: self.epoch,
            action_epoch: self.action_epoch,
            active: self.active,
            overflowed,
            edge_slide_enabled: self.active && !overflowed && self.map.edge_slide_enabled,
            modal: self.map.modal,
            rescan_request_id: self.rescan_request_id,
            type_relayout_request_id: self.type_relayout_request_id,
            reading_page: self.active && self.map.is_bare_reading_page(),
        }
    }

    pub fn snapshot(&self, out: &mut HitMap) -> Option<PublishedFrameMeta> {
        if self.active && !self.map.overflowed() {
            *out = self.map;
            Some(self.meta())
        } else {
            None
        }
    }
}

impl Default for TouchFrameStore {
    fn default() -> Self {
        Self::new()
    }
}

static PUBLISHED_TOUCH_FRAME: Mutex<CriticalSectionRawMutex, RefCell<TouchFrameStore>> =
    Mutex::new(RefCell::new(TouchFrameStore::new()));

static TOUCH_CONTACT_VETO: portable_atomic::AtomicBool = portable_atomic::AtomicBool::new(false);

pub fn invalidate_touch_frame() {
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        cell.borrow_mut().invalidate();
    });
}

/// See [`TouchFrameStore::fence_for_render`].
pub fn fence_touch_frame_for_render(page_turn: bool) -> bool {
    PUBLISHED_TOUCH_FRAME.lock(|cell| cell.borrow_mut().fence_for_render(page_turn))
}

/// See [`TouchFrameStore::publish_carried`].
pub fn publish_carried_touch_frame(map: &HitMap) {
    PUBLISHED_TOUCH_FRAME.lock(|cell| cell.borrow_mut().publish_carried(map));
}

pub fn fence_type_relayout_frame(request_id: u32) {
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        cell.borrow_mut().fence_type_relayout(request_id);
    });
}

pub fn invalidate_touch_frame_for_rescan_progress() {
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        cell.borrow_mut().invalidate_preserving_rescan_action();
    });
}

pub fn publish_touch_frame(map: &HitMap) {
    // The final Type preview can reach the panel before the app consumes its
    // Settled event. Keep Close request-scoped across that publication too.
    let relayout = if map.modal == TouchModal::TypeSheet {
        active_type_relayout_request_id()
    } else {
        None
    };
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        let mut store = cell.borrow_mut();
        if let Some(request_id) = relayout {
            store.publish_type_relayout_plate(map, request_id);
        } else {
            store.publish(map);
        }
    });
}

#[derive(Clone, Copy, Default)]
struct TypeRelayoutTracker {
    active_request_id: Option<u32>,
    dismissed_request_id: Option<u32>,
}

impl TypeRelayoutTracker {
    const fn new() -> Self {
        Self {
            active_request_id: None,
            dismissed_request_id: None,
        }
    }

    fn arm(&mut self, request_id: u32) {
        self.active_request_id = Some(request_id);
        self.dismissed_request_id = None;
    }

    fn clear(&mut self, request_id: Option<u32>) {
        if request_id.is_none() || self.active_request_id == request_id {
            self.active_request_id = None;
            self.dismissed_request_id = None;
        }
    }

    fn latch_dismissal(&mut self, request_id: u32) -> bool {
        if self.active_request_id == Some(request_id) {
            self.dismissed_request_id = Some(request_id);
            true
        } else {
            false
        }
    }

    fn latch_active_from_home(&mut self) -> bool {
        if let Some(req_id) = self.active_request_id {
            self.dismissed_request_id = Some(req_id);
            true
        } else {
            false
        }
    }

    fn is_dismissed(&self, request_id: u32) -> bool {
        self.active_request_id == Some(request_id) && self.dismissed_request_id == Some(request_id)
    }
}

static TYPE_RELAYOUT_TRACKER: Mutex<CriticalSectionRawMutex, RefCell<TypeRelayoutTracker>> =
    Mutex::new(RefCell::new(TypeRelayoutTracker::new()));

pub fn publish_touch_frame_for_rescan_plate(map: &HitMap, request_id: u32, progress_only: bool) {
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        cell.borrow_mut()
            .publish_rescan_plate(map, request_id, progress_only);
    });
}

pub fn publish_touch_frame_for_type_relayout(map: &HitMap, request_id: u32) {
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        cell.borrow_mut()
            .publish_type_relayout_plate(map, request_id);
    });
}

pub fn arm_type_relayout_request(request_id: u32) {
    TYPE_RELAYOUT_TRACKER.lock(|cell| {
        cell.borrow_mut().arm(request_id);
    });
}

pub fn clear_type_relayout_request(request_id: Option<u32>) {
    TYPE_RELAYOUT_TRACKER.lock(|cell| {
        cell.borrow_mut().clear(request_id);
    });
}

pub fn active_type_relayout_request_id() -> Option<u32> {
    TYPE_RELAYOUT_TRACKER.lock(|cell| cell.borrow().active_request_id)
}

pub fn latch_type_relayout_dismissal(request_id: u32) -> bool {
    TYPE_RELAYOUT_TRACKER.lock(|cell| cell.borrow_mut().latch_dismissal(request_id))
}

/// Producer-side helper called before attempting `INPUT_EVENTS.try_send`: records
/// a `TypeSheet` `Close` tap against the currently displayed frame epoch even if
/// `INPUT_EVENTS` is saturated.
#[cfg(feature = "touch-ui")]
pub fn record_touch_dismissal_for_frame(
    action: app_core::touch::UiAction,
    frame_epoch: u32,
) -> bool {
    let meta = published_touch_frame_meta();
    if !meta.active || meta.overflowed || meta.action_epoch != frame_epoch {
        return false;
    }
    if action == app_core::touch::UiAction::DismissReadingOverlay
        && meta.modal == app_core::touch::TouchModal::TypeSheet
    {
        if let Some(req_id) = meta.type_relayout_request_id {
            return latch_type_relayout_dismissal(req_id);
        }
    }
    false
}

/// Producer-side touch action dispatcher shared with `fw-s3::input`: gates on
/// the active published frame epoch, latches pending Type-sheet dismissal even
/// when `INPUT_EVENTS` is full, notes physical activity, and forwards the
/// constructed [`app_core::InputEvent::Touch`] to `send`.
#[cfg(feature = "touch-ui")]
pub fn dispatch_touch_action(
    view: app_core::AppView,
    action: app_core::touch::UiAction,
    frame_epoch: u32,
    send: impl FnOnce(app_core::InputEvent) -> bool,
) -> bool {
    let meta = published_touch_frame_meta();
    if !meta.active || meta.overflowed || meta.action_epoch != frame_epoch {
        return false;
    }
    let _ = record_touch_dismissal_for_frame(action, frame_epoch);
    crate::channels::note_button_press();
    crate::channels::note_physical_input_activity(view);
    send(app_core::InputEvent::Touch {
        action,
        frame_epoch,
    })
}

pub fn latch_active_type_relayout_dismissal_from_home() -> bool {
    TYPE_RELAYOUT_TRACKER.lock(|cell| cell.borrow_mut().latch_active_from_home())
}

/// Finish the request unless a producer latched a dismissal for a sheet
/// that still needs a bare-Reading repaint. Returns true in that case.
pub fn finish_type_relayout_request(request_id: u32, sheet_visible: bool) -> bool {
    TYPE_RELAYOUT_TRACKER.lock(|cell| {
        let mut tracker = cell.borrow_mut();
        if sheet_visible && tracker.is_dismissed(request_id) {
            return true;
        }
        tracker.clear(Some(request_id));
        false
    })
}

pub fn is_type_relayout_dismissed(request_id: u32) -> bool {
    TYPE_RELAYOUT_TRACKER.lock(|cell| cell.borrow().is_dismissed(request_id))
}

pub fn type_relayout_work_pending() -> bool {
    TYPE_RELAYOUT_TRACKER.lock(|cell| cell.borrow().active_request_id.is_some())
}

pub fn published_touch_frame_meta() -> PublishedFrameMeta {
    PUBLISHED_TOUCH_FRAME.lock(|cell| cell.borrow().meta())
}

pub fn snapshot_touch_frame(out: &mut HitMap) -> Option<PublishedFrameMeta> {
    PUBLISHED_TOUCH_FRAME.lock(|cell| cell.borrow().snapshot(out))
}

pub fn set_touch_contact_veto(active: bool) {
    TOUCH_CONTACT_VETO.store(active, portable_atomic::Ordering::Release);
}

pub fn touch_contact_veto_active() -> bool {
    TOUCH_CONTACT_VETO.load(portable_atomic::Ordering::Acquire)
}

pub fn background_work_deferred_by_contact() -> bool {
    touch_contact_veto_active() || crate::touch_input::edge_slide_work_pending()
}

pub fn background_work_deferred_by_touch() -> bool {
    background_work_deferred_by_contact() || type_relayout_work_pending()
}

pub fn sleep_vetoed_by_touch(trigger: SleepTrigger) -> bool {
    trigger == SleepTrigger::Idle && background_work_deferred_by_touch()
}

#[cfg(test)]
mod tests {
    use super::*;
    use app_core::touch::{HitTarget, Rect, SwipePolicy, TouchModal, TouchPoint, UiAction};
    use app_core::{AppView, Button, DisplayOrientation};

    fn reading_page_map(orientation: DisplayOrientation, edge_slides: bool) -> HitMap {
        let mut map = HitMap::EMPTY;
        map.reset(orientation, AppView::Reading, TouchModal::None);
        map.push(HitTarget::tap_only(
            Rect::new(0, 0, 120, 800),
            UiAction::PagePrev,
        ));
        map.push(HitTarget::tap_only(
            Rect::new(120, 200, 240, 400),
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        ));
        map.push(HitTarget::tap_only(
            Rect::new(360, 0, 120, 800),
            UiAction::PageNext,
        ));
        map.set_swipe(SwipePolicy::READING_TOUCH);
        map.set_edge_slide_enabled(edge_slides);
        map
    }

    /// A page turn keeps the frame, epoch included, from the start of its
    /// render through its publish. Every other render retires it.
    #[test]
    fn page_turn_render_carries_the_reading_frame_and_nothing_else_does() {
        let portrait = DisplayOrientation::PortraitButtonsLeft;
        let page = reading_page_map(portrait, true);
        let mut store = TouchFrameStore::new();
        let mut out = HitMap::EMPTY;

        store.publish(&page);
        let shown = store.meta();
        assert!(shown.active && shown.reading_page && shown.edge_slide_enabled);

        // Page after page: one frame, and the next page's own slide rule.
        for edge_slides in [false, true, true] {
            let before = store.meta();
            assert!(store.fence_for_render(true));
            assert_eq!(store.meta(), before, "live while the panel updates");
            assert!(store.snapshot(&mut out).is_some());
            store.publish_carried(&reading_page_map(portrait, edge_slides));
            let meta = store.meta();
            assert_eq!((meta.epoch, meta.action_epoch), (shown.epoch, shown.epoch));
            assert!(meta.active && meta.reading_page);
            assert_eq!(meta.edge_slide_enabled, edge_slides);
        }

        // A render that is not a page turn retires the frame.
        assert!(!store.fence_for_render(false));
        let fenced = store.meta();
        assert!(!fenced.active && !fenced.reading_page);
        assert_ne!(fenced.epoch, shown.epoch);
        assert_eq!(store.snapshot(&mut out), None);

        // Nothing to carry: a page turn over a retired frame publishes anew.
        assert!(!store.fence_for_render(true));
        store.publish_carried(&page);
        let republished = store.meta();
        assert!(republished.active && republished.reading_page);
        assert_ne!(republished.epoch, shown.epoch);

        // A frame retired while the page was drawn is not revived in place.
        assert!(store.fence_for_render(true));
        store.invalidate();
        let retired = store.meta().epoch;
        store.publish_carried(&page);
        assert_ne!(store.meta().epoch, retired);
        assert!(store.meta().active);

        // A carried render that draws something else publishes a new frame.
        let before = store.meta().epoch;
        assert!(store.fence_for_render(true));
        let mut plate = HitMap::EMPTY;
        plate.reset(portrait, AppView::Reading, TouchModal::None);
        store.publish_carried(&plate);
        let plated = store.meta();
        assert_ne!(plated.epoch, before);
        assert!(plated.active && !plated.reading_page);
        // A page turn carries only a bare reading page frame.
        assert!(!store.fence_for_render(true));

        // Only a bare reading page is carried: not the hub over it.
        let mut hub = reading_page_map(portrait, false);
        hub.set_swipe(SwipePolicy::READING_HUB);
        store.publish(&hub);
        assert!(!store.meta().reading_page);
        assert!(!store.fence_for_render(true));
        assert!(!store.meta().active);

        // Turned the other way up, the zones are not the ones on the glass.
        store.publish(&page);
        let upright = store.meta().epoch;
        assert!(store.fence_for_render(true));
        store.publish_carried(&reading_page_map(
            DisplayOrientation::LandscapeButtonsBottom,
            true,
        ));
        assert_ne!(store.meta().epoch, upright);
    }

    #[test]
    fn store_publish_invalidate_and_overflow_are_coherent() {
        let mut store = TouchFrameStore::new();
        assert_eq!(store.meta(), PublishedFrameMeta::INACTIVE);
        let mut out = HitMap::EMPTY;
        assert_eq!(store.snapshot(&mut out), None);

        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Home,
            TouchModal::None,
        );
        map.push(HitTarget::tap_only(
            Rect::new(0, 750, 120, 48),
            UiAction::LegacyButton(Button::Back),
        ));
        store.publish(&map);
        let meta = store.meta();
        assert!(meta.active);
        assert!(!meta.overflowed);
        assert_eq!(meta.epoch, 1);
        assert_eq!(meta.action_epoch, 1);
        assert_eq!(store.snapshot(&mut out), Some(meta));
        assert!(matches!(
            out.hit_test(TouchPoint::new(50, 770)),
            app_core::touch::HitResult::Target(t) if t.tap == Some(UiAction::LegacyButton(Button::Back))
        ));
        assert!(matches!(
            store.snapshot(&mut out),
            Some(m) if m.epoch == 1 && m.action_epoch == 1
        ));

        store.invalidate();
        assert_eq!(
            store.meta(),
            PublishedFrameMeta {
                epoch: 2,
                action_epoch: 2,
                active: false,
                overflowed: false,
                edge_slide_enabled: false,
                modal: TouchModal::None,
                rescan_request_id: None,
                type_relayout_request_id: None,
                reading_page: false,
            }
        );
        assert_eq!(store.snapshot(&mut out), None);

        // Overflowed HitMap must stay inactive even if published.
        let mut overflow_map = HitMap::EMPTY;
        overflow_map.reset(
            DisplayOrientation::LandscapeButtonsBottom,
            AppView::Chapters,
            TouchModal::None,
        );
        overflow_map.set_swipe(SwipePolicy::LEGACY_NAV);
        for idx in 0..=app_core::touch::MAX_HIT_TARGETS {
            overflow_map.push(HitTarget::tap_only(
                Rect::new(idx as u16, 0, 1, 10),
                UiAction::DismissLibraryModal,
            ));
        }
        assert!(overflow_map.overflowed());
        store.publish(&overflow_map);
        assert_eq!(
            store.meta(),
            PublishedFrameMeta {
                epoch: 3,
                action_epoch: 3,
                active: false,
                overflowed: true,
                edge_slide_enabled: false,
                modal: TouchModal::None,
                rescan_request_id: None,
                type_relayout_request_id: None,
                reading_page: false,
            }
        );
        assert_eq!(store.snapshot(&mut out), None);
    }

    #[test]
    fn rescan_progress_preserves_action_epoch_while_fencing_flushes() {
        let mut store = TouchFrameStore::new();
        let mut plate = HitMap::EMPTY;
        plate.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Library,
            TouchModal::LibraryHeld,
        );
        plate.push(HitTarget::tap_only(
            Rect::new(0, 750, 120, 48),
            UiAction::LegacyButton(Button::Back),
        ));
        plate.set_swipe(SwipePolicy::BACK_ONLY);

        store.publish_rescan_plate(&plate, 17, false);
        let initial = store.meta();
        assert!(initial.active);
        assert_eq!(initial.epoch, 1);
        assert_eq!(initial.action_epoch, 1);
        assert_eq!(initial.rescan_request_id, Some(17));

        // Progress flush invalidates polling mid-flush without resetting action_epoch.
        store.invalidate_preserving_rescan_action();
        let mid_flush = store.meta();
        assert!(!mid_flush.active);
        assert_eq!(mid_flush.epoch, 2);
        assert_eq!(mid_flush.action_epoch, 1);

        // Progress completion advances poll epoch while keeping initial action_epoch.
        store.publish_rescan_plate(&plate, 17, true);
        let progress = store.meta();
        assert!(progress.active);
        assert_eq!(progress.epoch, 3);
        assert_eq!(progress.action_epoch, 1);
        assert_eq!(progress.rescan_request_id, Some(17));

        // Replacement screen invalidation + publish assigns a new action_epoch.
        store.invalidate();
        let replaced_flush = store.meta();
        assert!(!replaced_flush.active);
        assert_eq!(replaced_flush.action_epoch, 4);
        store.publish(&plate);
        let replaced = store.meta();
        assert!(replaced.active);
        assert_eq!(replaced.epoch, 5);
        assert_eq!(replaced.action_epoch, 5);
        assert_eq!(replaced.rescan_request_id, None);

        // Progress for a different pick must not preserve an earlier action epoch.
        store.publish_rescan_plate(&plate, 17, false);
        let first_pick = store.meta();
        store.invalidate_preserving_rescan_action();
        store.publish_rescan_plate(&plate, 18, true);
        let second_pick = store.meta();
        assert_eq!(second_pick.rescan_request_id, Some(18));
        assert_ne!(first_pick.action_epoch, second_pick.action_epoch);
    }

    #[test]
    fn contact_veto_gates_idle_sleep_only() {
        let _guard = crate::channels::test_global_lock();
        crate::touch_input::clear_edge_slide_mailbox();
        set_touch_contact_veto(true);
        assert!(background_work_deferred_by_touch());
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Explicit));
        set_touch_contact_veto(false);
        assert!(!background_work_deferred_by_touch());
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));

        // Queued edge-slide mailbox work also defers background slices and vetoes idle sleep.
        let ev = app_core::touch::EdgeSlideEvent {
            contact: app_core::touch::ContactIdentity {
                id: 1,
                frame_epoch: 1,
            },
            side: app_core::touch::EdgeSide::Left,
            total_dy: -24,
            kind: app_core::touch::EdgeSlideKind::Start,
        };
        assert!(crate::touch_input::publish_edge_slide_event(ev));
        assert!(background_work_deferred_by_touch());
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
        crate::touch_input::clear_edge_slide_mailbox();
        clear_type_relayout_request(None);
        assert!(!background_work_deferred_by_touch());
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));
    }

    #[test]
    fn type_relayout_plate_and_tracker_latch_and_veto_idle_sleep() {
        let _guard = crate::channels::test_global_lock();
        crate::touch_input::clear_edge_slide_mailbox();
        set_touch_contact_veto(false);
        clear_type_relayout_request(None);

        let mut store = TouchFrameStore::new();
        let mut plate = HitMap::EMPTY;
        plate.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Reading,
            TouchModal::TypeSheet,
        );
        plate.push(HitTarget::tap_only(
            Rect::new(368, 352, 96, 56),
            UiAction::DismissReadingOverlay,
        ));
        store.publish_type_relayout_plate(&plate, 42);
        let meta = store.meta();
        assert!(meta.active);
        assert_eq!(meta.modal, TouchModal::TypeSheet);
        assert_eq!(meta.type_relayout_request_id, Some(42));
        assert_eq!(meta.rescan_request_id, None);

        store.publish(&plate);
        assert_eq!(store.meta().type_relayout_request_id, None);

        // Tracker arm/latch/clear and idle sleep veto.
        arm_type_relayout_request(42);
        assert_eq!(active_type_relayout_request_id(), Some(42));
        assert!(type_relayout_work_pending());
        assert!(!background_work_deferred_by_contact());
        assert!(background_work_deferred_by_touch());
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Explicit));
        assert!(!is_type_relayout_dismissed(42));
        assert!(!latch_type_relayout_dismissal(99));
        assert!(latch_type_relayout_dismissal(42));
        assert!(is_type_relayout_dismissed(42));

        // Mismatched clear keeps the active request armed; matching clear clears everything.
        clear_type_relayout_request(Some(99));
        assert!(type_relayout_work_pending());
        clear_type_relayout_request(Some(42));
        assert!(!type_relayout_work_pending());
        assert!(!background_work_deferred_by_touch());
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));

        // Home latch targets whatever active request exists.
        arm_type_relayout_request(55);
        assert!(latch_active_type_relayout_dismissal_from_home());
        assert!(is_type_relayout_dismissed(55));
        clear_type_relayout_request(None);
        assert!(!latch_active_type_relayout_dismissal_from_home());
    }
}
