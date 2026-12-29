//! Coherent frame-fenced touch [`HitMap`] publication and idle-sleep contact veto.

use app_core::touch::{HitMap, TouchModal};
use app_core::SleepTrigger;
use core::cell::{Cell, RefCell};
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
    /// The frame is a reading page with nothing over it. Its page-turn zones
    /// stay live through a page-turn refresh, which keeps this frame's epoch.
    pub reading_page: bool,
    /// The display is repainting the hub's light rows under this frame,
    /// which it kept. A drag on a track may begin during that repaint.
    pub light_repaint: bool,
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
        reading_page: false,
        light_repaint: false,
    };
}

/// What a render about to start draws over the frame on the glass, for
/// [`TouchFrameStore::fence_for_render`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameCarry {
    /// Anything that moves targets. The frame is retired.
    None,
    /// One reading page over another.
    PageTurn,
    /// The reader hub over itself with only the light changed.
    HubLight,
}

/// Single critical-section store pairing frame generation, active visibility, and hit metadata.
pub struct TouchFrameStore {
    epoch: u32,
    action_epoch: u32,
    rescan_request_id: Option<u32>,
    active: bool,
    light_repaint: bool,
    map: HitMap,
}

impl TouchFrameStore {
    pub const fn new() -> Self {
        Self {
            epoch: 0,
            action_epoch: 0,
            rescan_request_id: None,
            active: false,
            light_repaint: false,
            map: HitMap::EMPTY,
        }
    }

    pub fn invalidate(&mut self) {
        self.active = false;
        self.light_repaint = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.action_epoch = self.epoch;
        self.rescan_request_id = None;
        self.map = HitMap::EMPTY;
    }

    /// Invalidates active touch polling during a rescan progress repaint while
    /// preserving the completed-action identity of the active rescan plate.
    pub fn invalidate_preserving_rescan_action(&mut self) {
        self.active = false;
        self.light_repaint = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.map = HitMap::EMPTY;
    }

    pub fn publish(&mut self, map: &HitMap) {
        self.light_repaint = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.action_epoch = self.epoch;
        self.rescan_request_id = None;
        self.map = *map;
        self.active = !map.overflowed();
    }

    /// Fence the frame for a render about to start. Returns true when the
    /// frame was carried instead, with its epoch and any contact kept. A page
    /// turn draws the same zones, as does a hub repaint that changes only the
    /// light. A tap during a page turn's update is a turn the app can queue.
    pub fn fence_for_render(&mut self, carry: FrameCarry) -> bool {
        let carried = self.active
            && match carry {
                FrameCarry::None => false,
                FrameCarry::PageTurn => self.map.is_bare_reading_page(),
                FrameCarry::HubLight => self.map.is_hub_with_light_tracks(),
            };
        if !carried {
            self.invalidate();
        }
        self.light_repaint = carried && carry == FrameCarry::HubLight;
        carried
    }

    /// Publish the map of a render that [`Self::fence_for_render`] carried.
    /// Kept in place when the new page routes touches the way the carried
    /// one does, and published as a new frame otherwise, which is also what
    /// happens if anything retired the frame while the page was drawn.
    pub fn publish_carried(&mut self, map: &HitMap) {
        let same_page = self.map.is_bare_reading_page() && self.map.routes_like(map);
        let same_hub = self.map.is_hub_with_light_tracks() && self.map.lays_out_like(map);
        if self.active && (same_page || same_hub) {
            self.map = *map;
            self.light_repaint = false;
        } else {
            self.publish(map);
        }
    }

    /// Publishes a Library rescan plate. When `progress_only` is true inside an
    /// active rescan group, `action_epoch` stays pinned to the initial rescan
    /// plate so already-queued `Back` actions survive percentage redraws while
    /// `epoch` still advances across every panel flush.
    pub fn publish_rescan_plate(&mut self, map: &HitMap, request_id: u32, progress_only: bool) {
        self.light_repaint = false;
        self.epoch = self.epoch.wrapping_add(1);
        if !progress_only || self.rescan_request_id != Some(request_id) {
            self.action_epoch = self.epoch;
        }
        self.rescan_request_id = (!map.overflowed()).then_some(request_id);
        self.map = *map;
        self.active = !map.overflowed();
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
            reading_page: self.active && self.map.is_bare_reading_page(),
            light_repaint: self.active && self.light_repaint,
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
pub fn fence_touch_frame_for_render(carry: FrameCarry) -> bool {
    PUBLISHED_TOUCH_FRAME.lock(|cell| cell.borrow_mut().fence_for_render(carry))
}

/// See [`TouchFrameStore::publish_carried`].
pub fn publish_carried_touch_frame(map: &HitMap) {
    PUBLISHED_TOUCH_FRAME.lock(|cell| cell.borrow_mut().publish_carried(map));
}

pub fn invalidate_touch_frame_for_rescan_progress() {
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        cell.borrow_mut().invalidate_preserving_rescan_action();
    });
}

pub fn publish_touch_frame(map: &HitMap) {
    PUBLISHED_TOUCH_FRAME.lock(|cell| cell.borrow_mut().publish(map));
}

/// The request laying the book out again after a type change, until its
/// frame is on the panel.
static TYPE_RELAYOUT_REQUEST: Mutex<CriticalSectionRawMutex, Cell<Option<u32>>> =
    Mutex::new(Cell::new(None));

pub fn publish_touch_frame_for_rescan_plate(map: &HitMap, request_id: u32, progress_only: bool) {
    PUBLISHED_TOUCH_FRAME.lock(|cell| {
        cell.borrow_mut()
            .publish_rescan_plate(map, request_id, progress_only);
    });
}

pub fn arm_type_relayout_request(request_id: u32) {
    TYPE_RELAYOUT_REQUEST.lock(|cell| cell.set(Some(request_id)));
}

/// Clear the request, or with `Some` only if it is that one.
pub fn clear_type_relayout_request(request_id: Option<u32>) {
    TYPE_RELAYOUT_REQUEST.lock(|cell| {
        if request_id.is_none() || cell.get() == request_id {
            cell.set(None);
        }
    });
}

pub fn active_type_relayout_request_id() -> Option<u32> {
    TYPE_RELAYOUT_REQUEST.lock(Cell::get)
}

/// Producer-side touch action dispatcher shared with `fw-s3::input`: gates on
/// the active published frame epoch, notes physical activity, and forwards the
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
    crate::channels::note_button_press();
    crate::channels::note_physical_input_activity(view);
    send(app_core::InputEvent::Touch {
        action,
        frame_epoch,
    })
}

pub fn type_relayout_work_pending() -> bool {
    active_type_relayout_request_id().is_some()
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

/// The Type sheet holds a choice the book is not laid out for yet.
static TYPE_DRAFT_OPEN: portable_atomic::AtomicBool = portable_atomic::AtomicBool::new(false);

pub fn set_type_draft_open(open: bool) {
    TYPE_DRAFT_OPEN.store(open, portable_atomic::Ordering::Release);
}

/// When the idle time runs out over a waiting type choice, have the app close
/// the sheet and lay the book out before sleep. The power task sleeps once the
/// new pages are up, unless a touch or press comes first. `seen` is the
/// activity it went by. False when no choice is waiting.
pub fn sleep_through_type_sheet(seen: crate::PowerActivitySnapshot) -> bool {
    if !TYPE_DRAFT_OPEN.load(portable_atomic::Ordering::Acquire) {
        return false;
    }
    let (activity, _) = seen.sequences();
    let _ = crate::INPUT_EVENTS.try_send(app_core::InputEvent::IdleTimeout { activity });
    true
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

    fn hub_map(brightness: u8) -> HitMap {
        use app_core::{touch::UiAction, AppView};
        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Reading,
            TouchModal::ReadingSheet,
        );
        let step = UiAction::StepFrontlight {
            warmth: false,
            up: false,
        };
        // Minus is inert at zero, and keeps its place.
        map.push(if brightness > 0 {
            HitTarget::tap_only(Rect::new(40, 600, 56, 56), step)
        } else {
            HitTarget::swallow(Rect::new(40, 600, 56, 56))
        });
        map.push_light_track(false, Rect::new(96, 600, 288, 56));
        map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
        map
    }

    /// A hub repaint that changes only the light keeps the frame and says a
    /// repaint is under it. Any other render over the hub retires the frame.
    #[test]
    fn hub_light_repaint_carries_the_hub_frame_and_nothing_else_does() {
        let mut store = TouchFrameStore::new();
        store.publish(&hub_map(50));
        let shown = store.meta();
        assert!(shown.active && !shown.light_repaint);

        assert!(store.fence_for_render(FrameCarry::HubLight));
        let during = store.meta();
        assert_eq!((during.epoch, during.active), (shown.epoch, true));
        assert!(during.light_repaint);
        // The repainted hub has an inert minus, in the same place.
        store.publish_carried(&hub_map(0));
        assert_eq!(store.meta(), shown);

        // A hub that moved its rows is a new frame.
        assert!(store.fence_for_render(FrameCarry::HubLight));
        let mut moved = hub_map(50);
        moved.push_inert(Rect::new(0, 0, 10, 10));
        store.publish_carried(&moved);
        let republished = store.meta();
        assert_ne!(republished.epoch, shown.epoch);
        assert!(republished.active && !republished.light_repaint);

        // A page turn does not carry the hub, and a hub repaint does not
        // carry a page.
        assert!(!store.fence_for_render(FrameCarry::PageTurn));
        assert!(!store.meta().active);
        store.publish(&reading_page_map(
            DisplayOrientation::PortraitButtonsLeft,
            true,
        ));
        assert!(!store.fence_for_render(FrameCarry::HubLight));
        assert!(!store.meta().active && !store.meta().light_repaint);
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
            assert!(store.fence_for_render(FrameCarry::PageTurn));
            assert_eq!(store.meta(), before, "live while the panel updates");
            assert!(store.snapshot(&mut out).is_some());
            store.publish_carried(&reading_page_map(portrait, edge_slides));
            let meta = store.meta();
            assert_eq!((meta.epoch, meta.action_epoch), (shown.epoch, shown.epoch));
            assert!(meta.active && meta.reading_page);
            assert_eq!(meta.edge_slide_enabled, edge_slides);
        }

        // A render that is not a page turn retires the frame.
        assert!(!store.fence_for_render(FrameCarry::None));
        let fenced = store.meta();
        assert!(!fenced.active && !fenced.reading_page);
        assert_ne!(fenced.epoch, shown.epoch);
        assert_eq!(store.snapshot(&mut out), None);

        // Nothing to carry: a page turn over a retired frame publishes anew.
        assert!(!store.fence_for_render(FrameCarry::PageTurn));
        store.publish_carried(&page);
        let republished = store.meta();
        assert!(republished.active && republished.reading_page);
        assert_ne!(republished.epoch, shown.epoch);

        // A frame retired while the page was drawn is not revived in place.
        assert!(store.fence_for_render(FrameCarry::PageTurn));
        store.invalidate();
        let retired = store.meta().epoch;
        store.publish_carried(&page);
        assert_ne!(store.meta().epoch, retired);
        assert!(store.meta().active);

        // A carried render that draws something else publishes a new frame.
        let before = store.meta().epoch;
        assert!(store.fence_for_render(FrameCarry::PageTurn));
        let mut plate = HitMap::EMPTY;
        plate.reset(portrait, AppView::Reading, TouchModal::None);
        store.publish_carried(&plate);
        let plated = store.meta();
        assert_ne!(plated.epoch, before);
        assert!(plated.active && !plated.reading_page);
        // A page turn carries only a bare reading page frame.
        assert!(!store.fence_for_render(FrameCarry::PageTurn));

        // Only a bare reading page is carried: not the hub over it.
        let mut hub = reading_page_map(portrait, false);
        hub.set_swipe(SwipePolicy::READING_HUB);
        store.publish(&hub);
        assert!(!store.meta().reading_page);
        assert!(!store.fence_for_render(FrameCarry::PageTurn));
        assert!(!store.meta().active);

        // Turned the other way up, the zones are not the ones on the glass.
        store.publish(&page);
        let upright = store.meta().epoch;
        assert!(store.fence_for_render(FrameCarry::PageTurn));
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
                reading_page: false,
                light_repaint: false,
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
                reading_page: false,
                light_repaint: false,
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
    fn type_relayout_request_vetoes_idle_sleep() {
        let _guard = crate::channels::test_global_lock();
        crate::touch_input::clear_edge_slide_mailbox();
        set_touch_contact_veto(false);
        clear_type_relayout_request(None);

        arm_type_relayout_request(42);
        assert_eq!(active_type_relayout_request_id(), Some(42));
        assert!(type_relayout_work_pending());
        assert!(!background_work_deferred_by_contact());
        assert!(background_work_deferred_by_touch());
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Explicit));
        // Mismatched clear keeps the active request armed; matching clear clears everything.
        clear_type_relayout_request(Some(99));
        assert!(type_relayout_work_pending());
        clear_type_relayout_request(Some(42));
        assert!(!type_relayout_work_pending());
        assert!(!background_work_deferred_by_touch());
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));
    }
}
