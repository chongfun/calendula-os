//! Browser build of the X4 emulator: the firmware's reducer, renderer, and
//! reading surface compiled to wasm32-unknown-unknown behind a small raw
//! C ABI. The page's JS feeds key presses, a monotonic clock, and fetched
//! book bodies in; it reads frames back as RGBA straight out of wasm memory.
//! No wasm-bindgen — the surface is a handful of scalars and buffer pointers.

#![deny(unsafe_code)]

mod books;
mod library;

use app_core::{
    touch::{
        EdgeSlideEffect, EdgeSlideEvent, EdgeSlideSession, GestureEvent, TouchPoint,
        TouchRecognizer, UiAction,
    },
    AppView, Button, DisplayOrientation, InputEvent, LibraryEvent, LibraryMenu, ReaderSource,
    RefreshPlanner, RenderKind, StorageCommand, SyncEvent, SyncStatus, WifiSsid, MAX_SD_CHAPTERS,
};
use books::{BookStore, SHELF};
use display::epd::RefreshMode;
use display::fb::{FbFrame, Framebuffer};
use display::font::{draw_text, literata, measure_text, FontStyle, TypeSettings};
use display::{HEIGHT, WIDTH};
use library::Row;
use std::sync::{Mutex, PoisonError};
use ui::app_render::{
    render_request_with_hit_map as render_shared, render_sleep as render_shared_sleep,
    UiRenderModel,
};
use ui::hit_map::HitMap;
use ui::reading::ReadingBlocks;
use ui::{UiBook, UiLibraryStatus, UiTocItem};

const PAPER: [u8; 3] = [238, 236, 226];
const INK: [u8; 3] = [22, 22, 20];

/// Simulated card latencies, in ms of the caller's clock.
const OPEN_BOOK_MS: f64 = 650.0;
const REOPEN_BOOK_MS: f64 = 180.0;

/// High-bit tag marking an unmigrated legacy v1 paragraph block index inside
/// the `-places-v2` word array until that book is opened and hydrated.
const LEGACY_PLACE_TAG: u32 = 0x8000_0000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadStatus {
    Empty,
    Loading,
    Ready,
}

#[derive(Clone, Copy)]
enum Op {
    /// `resume`: land on the book's saved place rather than the page the
    /// reducer holds, which is storage's per-book resume.
    FinishOpen {
        book_index: u16,
        resume: bool,
        chapter: Option<u16>,
    },
    Sync(SyncEvent),
    /// Repaint the Settings light labels once the steps have stopped, as the
    /// firmware's app task holds it. Any render in between drops it.
    StepRepaint,
}

/// A screen the page's buttons can put the reader on, through `x4_show`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Home,
    Library,
    /// A page of the book being read.
    Page,
    Contents,
    /// The touch shell's Type sheet, over the page.
    Type,
    /// The touch shell's reading hub, which holds the light tracks.
    Light,
    Wireless,
    Settings,
}

impl Screen {
    const fn from_word(word: u32) -> Option<Self> {
        Some(match word {
            0 => Self::Home,
            1 => Self::Library,
            2 => Self::Page,
            3 => Self::Contents,
            4 => Self::Type,
            5 => Self::Light,
            6 => Self::Wireless,
            7 => Self::Settings,
            _ => return None,
        })
    }
}

struct WebTypeRelayout {
    rollback: app_core::BookOpenRollback,
    layout_key: (u16, TypeSettings, bool),
}

struct WebEmulator {
    state: app_core::ReaderState,
    ctx: app_core::ReducerContext,
    planner: RefreshPlanner,
    fb: Framebuffer,
    rgba: Vec<u8>,
    sleeping: bool,
    store: Option<BookStore>,
    store_book: Option<u16>,
    load_status: LoadStatus,
    touch_jump_pending: Option<app_core::BookOpenRollback>,
    type_relayout_pending: Option<WebTypeRelayout>,
    cached_layouts: std::collections::HashSet<(u16, TypeSettings, bool)>,
    /// Shelf index whose body the page should fetch (`x4_book_wanted`);
    /// cleared when `x4_book_ready` delivers it.
    wanted_book: Option<u16>,
    /// The folder the Library is listing, `/`-separated from the root; the
    /// storage task's browse position.
    library_path: String,
    /// Each shelf book's reading place, as the source stream offset of the
    /// first block on the page the reader was last on (`BookStore::anchor_for_page`).
    /// The device keeps a place per book the same way, anchored so a re-layout keeps it.
    places: [Option<u32>; SHELF.len()],
    /// Unmigrated legacy v1 paragraph block indices restored from `-places-v1`
    /// or carried tagged in `-places-v2` until each book is hydrated.
    legacy_places: [Option<u16>; SHELF.len()],
    /// `places` as the page saves it (`x4_places_ptr`): u32::MAX for none.
    place_words: [u32; SHELF.len()],
    ops: Vec<(f64, Op)>,
    /// The touch epoch: a carried hub light repaint keeps it.
    frame_seq: u32,
    /// Counts every frame the page has to present, a carried one included.
    present_seq: u32,
    last_refresh: u32,
    refresh_count: u64,
    snapshot: [u32; 11],
    touch: TouchRecognizer,
    edge_slide: EdgeSlideSession,
    frontlight_pwm_count: u64,
    last_frontlight_pwm: Option<(u8, u8)>,
    frontlight_save_count: u64,
    last_frontlight_save: Option<(u8, u8)>,
    /// The board clock: what it read when it was last set, and the page
    /// time that was. Absent until the page gives the board one.
    wall_clock: app_core::WallClock,
    wall_clock_set_at: f64,
    /// The latest page time any call gave.
    latest_now: f64,
    displayed_hit_map: HitMap,
    /// The map on the glass when the render in progress began, and whether
    /// that render repaints the hub with only the light changed.
    shown_hit_map: HitMap,
    light_repaint: bool,
    down_hit_map: Option<HitMap>,
    last_gesture: Option<GestureEvent>,
    /// A screen `show` is on its way to, waiting for the book to open.
    show_pending: Option<Screen>,
    /// Set while `show` walks to a screen: the steps on the way draw
    /// nothing, and the screen it ends on is the one frame.
    staging: bool,
}

impl WebEmulator {
    fn boot() -> Self {
        Self::boot_with_options(app_core::UiInputModel::BezelKeys, false)
    }

    fn boot_with_options(input_model: app_core::UiInputModel, frontlight_available: bool) -> Self {
        let mut state = app_core::ReaderState::boot().with_input_model(input_model);
        state.frontlight_available = frontlight_available;
        let mut emu = Self {
            state,
            ctx: app_core::ReducerContext::new(1, 4),
            planner: RefreshPlanner::new(),
            fb: Framebuffer::new(),
            rgba: vec![0; WIDTH * HEIGHT * 4],
            sleeping: false,
            store: None,
            store_book: None,
            load_status: LoadStatus::Empty,
            touch_jump_pending: None,
            type_relayout_pending: None,
            cached_layouts: std::collections::HashSet::new(),
            wanted_book: None,
            library_path: String::new(),
            places: [None; SHELF.len()],
            legacy_places: [None; SHELF.len()],
            place_words: [u32::MAX; SHELF.len()],
            ops: Vec::new(),
            frame_seq: 0,
            present_seq: 0,
            last_refresh: 0,
            refresh_count: 0,
            snapshot: [0; 11],
            touch: TouchRecognizer::new(),
            edge_slide: EdgeSlideSession::new(),
            frontlight_pwm_count: 0,
            last_frontlight_pwm: None,
            frontlight_save_count: 0,
            last_frontlight_save: None,
            wall_clock: app_core::WallClock::ABSENT,
            wall_clock_set_at: 0.0,
            latest_now: 0.0,
            displayed_hit_map: HitMap::EMPTY,
            shown_hit_map: HitMap::EMPTY,
            light_repaint: false,
            down_hit_map: None,
            last_gesture: None,
            show_pending: None,
            staging: false,
        };
        emu.state = emu.state.apply_library_event(
            emu.ctx,
            LibraryEvent::Scanned {
                count: SHELF.len() as u16,
                // The fake shelf is fixed for the life of the page, so it
                // never leaves its first catalog epoch.
                catalog_epoch: 1,
            },
        );
        // The storage task follows every scan with the listing the Library
        // draws from; the reducer takes the book/folder split from it, and
        // without that split the actions sheet treats no row as a book.
        emu.state = emu.state.apply_library_event(
            emu.ctx,
            folder_listed(
                None,
                emu.state.library_browse_epoch.wrapping_add(1),
                &emu.library_path,
                0,
            ),
        );
        emu.restore_active_book(ReaderSource::sd(0).book_id(), 0, 0);
        // The firmware's boot probe of /READER/WIFI.BIN, pretended: a saved
        // network so the Wireless screen opens on the connect/forget offer.
        // Forgetting it exposes the portal flow, which "saves" it back.
        emu.state = emu
            .state
            .apply_sync_event(SyncEvent::NetworkSaved(home_network()));
        emu.open_or_await_book(0, false);
        emu.render(RenderKind::Boot);
        emu
    }

    fn set_input_model(&mut self, input_model: app_core::UiInputModel) {
        self.cancel_active_touch_for_conflict(0.0);
        if self.state.input_model != input_model {
            self.state = self.state.with_input_model(input_model);
            if !self.sleeping
                && self.touch_jump_pending.is_none()
                && self.type_relayout_pending.is_none()
            {
                self.render(RenderKind::Page);
            }
        }
    }

    /// Give the board a clock reading `clock` as of page time `set_at`.
    fn set_wall_clock(&mut self, clock: app_core::WallClock, set_at: f64) {
        self.cancel_active_touch_for_conflict(0.0);
        let had_clock = self.state.clock.available();
        self.wall_clock = clock;
        self.wall_clock_set_at = set_at;
        self.latest_now = self.latest_now.max(set_at);
        self.state = self.state.with_clock(self.wall_clock_now());
        if had_clock != clock.available()
            && !self.sleeping
            && self.touch_jump_pending.is_none()
            && self.type_relayout_pending.is_none()
        {
            self.render(RenderKind::Page);
        }
    }

    /// The board clock's reading: the time it was set to, moved on by the
    /// page time since.
    fn wall_clock_now(&self) -> app_core::WallClock {
        match self.wall_clock.minute_of_day() {
            Some(minute_of_day) => {
                let elapsed_min =
                    ((self.latest_now - self.wall_clock_set_at) / 60_000.0).max(0.0) as u64;
                let minutes =
                    (u64::from(minute_of_day) + elapsed_min) % u64::from(app_core::MINUTES_PER_DAY);
                app_core::WallClock::at(minutes as u16)
            }
            None => self.wall_clock,
        }
    }

    fn set_frontlight_available(&mut self, available: bool) {
        self.cancel_active_touch_for_conflict(0.0);
        if self.state.frontlight_available != available {
            self.state.frontlight_available = available;
            if !self.sleeping
                && self.touch_jump_pending.is_none()
                && self.type_relayout_pending.is_none()
            {
                self.render(RenderKind::Page);
            }
        }
    }

    #[cfg(test)]
    fn set_custom_font_available(&mut self, available: bool) {
        if self.state.custom_font_available != available {
            self.state.custom_font_available = available;
            if !self.sleeping
                && self.touch_jump_pending.is_none()
                && self.type_relayout_pending.is_none()
            {
                self.render(RenderKind::Page);
            }
        }
    }

    fn record_edge_slide_effect(&mut self, eff: EdgeSlideEffect, now: f64) {
        if let Some((brightness, warmth)) = eff.pwm_changed {
            self.frontlight_pwm_count += 1;
            self.last_frontlight_pwm = Some((brightness, warmth));
        }
        if let Some((brightness, warmth)) = eff.finalized_save {
            self.frontlight_save_count += 1;
            self.last_frontlight_save = Some((brightness, warmth));
        }
        // The knob follows the finger, so a drag repaints the hub as it goes.
        if eff.pwm_changed.is_some()
            && self.edge_slide.track_active()
            && self.state.touch_step_repaint_surface()
        {
            self.render(RenderKind::Page);
        }
        // A lift can change the value once more, back to where the drag
        // began included. Its repaint is due unless the hub shows that value.
        let drawn = self
            .planner
            .last_request()
            .map(|shown| (shown.frontlight_brightness, shown.frontlight_warmth));
        let current = (
            self.state.frontlight_brightness,
            self.state.frontlight_warmth,
        );
        if eff.ended && self.state.touch_step_repaint_surface() && drawn != Some(current) {
            self.ops.retain(|(_, op)| !matches!(op, Op::StepRepaint));
            self.ops.push((now, Op::StepRepaint));
        }
    }

    fn cancel_active_touch_for_conflict(&mut self, now: f64) {
        if self.touch.is_active() {
            let down_map = self.down_hit_map.take();
            if let Some(ev) = self.touch.cancel() {
                self.handle_gesture_event(ev, down_map, now);
            }
        }
        if self.edge_slide.is_active() {
            let eff = self.edge_slide.force_finalize(&self.state);
            self.record_edge_slide_effect(eff, now);
        }
    }

    fn toggle_frontlight(&mut self) {
        self.cancel_active_touch_for_conflict(0.0);
        if self.sleeping {
            return;
        }
        let previous = self.state;
        self.state = self.state.apply_input(
            self.ctx,
            InputEvent::ToggleFrontlight {
                battery_percent: 87,
            },
        );
        if self.state.frontlight_available
            && (previous.frontlight_brightness != self.state.frontlight_brightness
                || previous.frontlight_warmth != self.state.frontlight_warmth)
        {
            let pair = (
                self.state.frontlight_brightness,
                self.state.frontlight_warmth,
            );
            self.frontlight_pwm_count += 1;
            self.last_frontlight_pwm = Some(pair);
            self.frontlight_save_count += 1;
            self.last_frontlight_save = Some(pair);
            if self.state.touch_step_repaint_surface()
                && self.touch_jump_pending.is_none()
                && self.type_relayout_pending.is_none()
            {
                self.render(RenderKind::Page);
            }
        }
    }

    fn home_tap(&mut self, now: f64) {
        self.show_pending = None;
        self.cancel_active_touch_for_conflict(now);
        if self.sleeping {
            return;
        }
        self.apply_input_event(
            InputEvent::HomeTap {
                battery_percent: 87,
            },
            false,
            now,
        );
    }

    /// Hydrate `book_index` now if its body has been delivered; otherwise
    /// ask the page to fetch it and leave a poll op behind so the metadata
    /// (and any loading plate) resolves when `x4_book_ready` lands.
    fn open_or_await_book(&mut self, book_index: u16, resume: bool) {
        let resume = resume || self.awaiting_resume(book_index);
        self.ops
            .retain(|(_, op)| !matches!(op, Op::FinishOpen { .. }));
        if self.hydrate_book_metadata(book_index) {
            self.wanted_book = None;
            self.apply_loaded_metadata(book_index, resume, None);
            let saved = self.places.get(usize::from(book_index)).copied().flatten();
            if !resume || saved.is_none() {
                self.note_place();
            }
            return;
        }
        self.load_status = LoadStatus::Loading;
        self.wanted_book = Some(book_index);
        self.ops.push((
            0.0,
            Op::FinishOpen {
                book_index,
                resume,
                chapter: None,
            },
        ));
    }

    fn input(&mut self, button: Button, now: f64) {
        self.show_pending = None;
        self.cancel_active_touch_for_conflict(now);
        if button == Button::Power {
            if self.sleeping {
                self.wake();
            } else {
                self.settle_type_choice(now);
                self.sleeping = true;
                self.cancel_touch_jump();
                self.cancel_type_relayout();
                // A Wi-Fi session ends with the sleep: its remaining steps
                // neither play out while asleep nor wait for the next
                // Wireless screen.
                self.ops.retain(|(_, op)| !matches!(op, Op::Sync(_)));
                self.render_sleep();
            }
            return;
        }
        if self.sleeping {
            return;
        }
        let chapter_jump = self.state.view == AppView::Chapters
            && app_core::physical_key_for(
                self.state.view,
                self.state.orientation,
                self.state.front_buttons,
                Button::Confirm,
            ) == Some(button);
        self.apply_input_event(
            InputEvent::Sample {
                button: Some(button),
                battery_percent: 87,
            },
            chapter_jump,
            now,
        );
    }

    fn apply_input_event(&mut self, event: InputEvent, chapter_jump: bool, now: f64) {
        self.latest_now = self.latest_now.max(now);
        // The Type sheet closed before the relayout began, so nothing on the
        // page answers until the new pages land.
        if self.type_relayout_pending.is_some() {
            return;
        }
        if self.touch_jump_pending.is_some()
            || (self.state.input_model == app_core::UiInputModel::TouchFirst
                && self.touch_open_pending())
        {
            return;
        }
        // As the firmware's app task does, read the board clock before the
        // reducer runs, so the Set clock screen starts from the time now.
        self.state = self.state.with_clock(self.wall_clock_now());
        let previous = self.state;
        self.state = self.state.apply_input(self.ctx, event);
        if app_core::touch_clock_set(event, &previous, &self.state).is_some() {
            self.wall_clock = self.state.clock;
            self.wall_clock_set_at = now;
        }
        if self.state.frontlight_available
            && (previous.frontlight_brightness != self.state.frontlight_brightness
                || previous.frontlight_warmth != self.state.frontlight_warmth)
        {
            let pair = (
                self.state.frontlight_brightness,
                self.state.frontlight_warmth,
            );
            self.frontlight_pwm_count += 1;
            self.last_frontlight_pwm = Some(pair);
            self.frontlight_save_count += 1;
            self.last_frontlight_save = Some(pair);
        }
        // A Library pick waits for storage to say what the row is. The shelf
        // answers at once, before the open below is read off the transition:
        // a row that is a book moves the reader into Reading, and that move
        // owes the open exactly as a keypress into Reading does.
        let mut dispatched_any_command = false;
        if let Some(command) =
            app_core::library_browse_command_for_transition(&previous, &self.state)
        {
            dispatched_any_command = true;
            self.answer_library_move(command);
        }

        let transition_command = if self.state.input_model == app_core::UiInputModel::TouchFirst {
            app_core::storage_command_for_transition(&previous, &self.state, 0)
        } else {
            storage_command_for_transition(previous, self.state)
        };
        let hold = transition_command
            .as_ref()
            .map(|command| app_core::open_hold(command, &previous));
        let is_type_relayout =
            hold.as_ref().and_then(|h| h.kind) == Some(app_core::OpenHoldKind::TypeRelayout);
        let mut awaiting_relayout_result = false;
        if let Some(command) = transition_command {
            dispatched_any_command = true;
            match command {
                StorageCommand::OpenBook {
                    book_id,
                    resolve_place,
                    resume_at_start,
                    ..
                } => {
                    let book_index = ReaderSource::from_book_id(book_id).sd_index().unwrap_or(0);
                    let warm = self.store_ready_for(book_index);
                    // Record departing anchor & layout BEFORE replacing `store` on a TypeRelayout.
                    if is_type_relayout
                        && self.store_book == Some(book_index)
                        && self.load_status == LoadStatus::Ready
                    {
                        if let (Some(store), Some(place)) = (
                            self.store.as_ref(),
                            self.places.get_mut(usize::from(book_index)),
                        ) {
                            if !place.is_some_and(|anchor| {
                                store.page_for_anchor(anchor) == previous.page
                            }) {
                                *place = Some(store.anchor_for_page(previous.page));
                            }
                        }
                        if let Some(legacy) = self.legacy_places.get_mut(usize::from(book_index)) {
                            *legacy = None;
                        }
                        self.cached_layouts.insert((
                            book_index,
                            previous.type_settings(),
                            app_core::is_portrait(previous.orientation),
                        ));
                    }
                    let relayout = self.store_book == Some(book_index) && !self.layout_current();
                    let pending_chapter = self.pending_chapter(book_index);
                    let chapter = if chapter_jump && previous.view == AppView::Chapters {
                        Some(self.state.chapter)
                    } else if previous.view != AppView::Library {
                        pending_chapter
                    } else {
                        None
                    };
                    let resume = chapter.is_none()
                        && (resolve_place
                            || !resume_at_start
                            || previous.view == AppView::Library
                            || relayout
                            || (self.awaiting_resume(book_index)
                                && previous.chapter == self.state.chapter));
                    if !warm && !is_type_relayout {
                        self.load_status = LoadStatus::Loading;
                    }
                    self.wanted_book = (!has_book_text(book_index)).then_some(book_index);
                    let delay = if is_type_relayout {
                        let layout_key = (
                            book_index,
                            self.state.type_settings(),
                            app_core::is_portrait(self.state.orientation),
                        );
                        let cached = self.cached_layouts.contains(&layout_key);
                        self.state.set_touch_relayout_pending(true);
                        self.type_relayout_pending = Some(WebTypeRelayout {
                            rollback: hold
                                .as_ref()
                                .and_then(|h| h.rollback)
                                .expect("TypeRelayout rollback"),
                            layout_key,
                        });
                        if cached {
                            awaiting_relayout_result = true;
                            self.frame_seq = self.frame_seq.wrapping_add(1);
                            self.present_seq = self.present_seq.wrapping_add(1);
                            self.displayed_hit_map = HitMap::EMPTY;
                            REOPEN_BOOK_MS
                        } else {
                            OPEN_BOOK_MS
                        }
                    } else if warm {
                        REOPEN_BOOK_MS
                    } else {
                        OPEN_BOOK_MS
                    };
                    self.ops
                        .retain(|(_, op)| !matches!(op, Op::FinishOpen { .. }));
                    self.ops.push((
                        now + delay,
                        Op::FinishOpen {
                            book_index,
                            resume,
                            chapter,
                        },
                    ));
                }
                StorageCommand::JumpChapter {
                    book_id, chapter, ..
                } => {
                    let book_index = ReaderSource::from_book_id(book_id).sd_index().unwrap_or(0);
                    let warm = self.store_ready_for(book_index);
                    if !warm {
                        self.load_status = LoadStatus::Loading;
                    }
                    self.wanted_book = (!has_book_text(book_index)).then_some(book_index);
                    let delay = if warm { REOPEN_BOOK_MS } else { OPEN_BOOK_MS };
                    self.ops
                        .retain(|(_, op)| !matches!(op, Op::FinishOpen { .. }));
                    self.ops.push((
                        now + delay,
                        Op::FinishOpen {
                            book_index,
                            resume: false,
                            chapter: Some(chapter),
                        },
                    ));
                }
                StorageCommand::ExtendSection { .. } | StorageCommand::StoreProgress { .. } => {
                    // The whole fake book is resident; progress persistence
                    // is the page's job via the snapshot buffer.
                }
                _ => {}
            }
        }
        if let Some(StorageCommand::ClearBookCache {
            request_id, index, ..
        }) = app_core::library_action_command_for_transition(&previous, &self.state)
        {
            dispatched_any_command = true;
            if let Some(&Row::Book(cleared_book)) =
                library::listing(&self.library_path).get(usize::from(index))
            {
                self.cached_layouts
                    .retain(|&(book_idx, _, _)| book_idx != cleared_book);
            }
            // The fake shelf has no on-card cache; the clear settles
            // instantly and always succeeds.
            self.state = self.state.apply_library_event(
                self.ctx,
                LibraryEvent::CacheCleared {
                    request_id,
                    ok: true,
                },
            );
        }

        let sync_start = self.state.sync_start_since(&previous);
        if sync_start.is_some()
            || (previous.sync_status == SyncStatus::ForgetPending
                && self.state.sync_status == SyncStatus::NotConfigured
                && self.state.view == AppView::Wireless)
        {
            dispatched_any_command = true;
        }

        if sync_start == Some(app_core::SyncCommand::StartHotspot) {
            // The hotspot comes up, and a pretend phone joins it.
            self.ops.push((
                now + 900.0,
                Op::Sync(SyncEvent::HotspotUp(
                    app_core::PortalPsk::EMULATOR_DEMO,
                    app_core::PortalSsid::EMULATOR_DEMO,
                )),
            ));
            self.ops.push((
                now + 7000.0,
                Op::Sync(SyncEvent::Serving(app_core::ShelfAddress {
                    name: None,
                    ..app_core::ShelfAddress::demo([192, 168, 4, 1])
                })),
            ));
        } else if sync_start.is_some() {
            if self.state.wifi_network_saved() {
                // The real session joins the network and then serves the book
                // upload page until the user finishes; there is no separate
                // progress-exchange step to pretend at.
                self.ops
                    .push((now + 500.0, Op::Sync(SyncEvent::Connecting)));
                self.ops.push((
                    now + 1600.0,
                    Op::Sync(SyncEvent::Connected([192, 168, 1, 27])),
                ));
                self.ops.push((
                    now + 2600.0,
                    Op::Sync(SyncEvent::Serving(app_core::ShelfAddress::demo([
                        192, 168, 1, 27,
                    ]))),
                ));
            } else {
                // No saved network: the onboarding hotspot comes up (with
                // the fixed demo PSK in place of the per-session one the
                // firmware mints) and a pretend phone submits credentials
                // a few seconds later.
                self.ops.push((
                    now + 900.0,
                    Op::Sync(SyncEvent::PortalUp(
                        app_core::PortalPsk::EMULATOR_DEMO,
                        app_core::PortalSsid::EMULATOR_DEMO,
                    )),
                ));
                self.ops.push((
                    now + 7000.0,
                    Op::Sync(SyncEvent::CredentialsSaved(home_network())),
                ));
            }
        }
        if self.state.view != AppView::Wireless {
            self.ops.retain(|(_, op)| !matches!(op, Op::Sync(_)));
        }

        // Only a page turn moves the place. Re-reading it on any other press
        // would round a resumed anchor down to its page's first block.
        if self.state.page != previous.page {
            self.note_place();
        }
        let jump_hold = hold.filter(|h| h.kind == Some(app_core::OpenHoldKind::JumpChapter));
        let awaiting_jump_result = jump_hold.is_some();
        if let Some(hold) = jump_hold {
            self.touch_jump_pending = hold.rollback;
            self.displayed_hit_map = HitMap::EMPTY;
        }
        if self.state.input_model == app_core::UiInputModel::TouchFirst {
            let frame_usable = !self.displayed_hit_map.overflowed();
            let settled = !awaiting_jump_result
                && !awaiting_relayout_result
                && self.touch_jump_pending.is_none();
            if settled && app_core::touch_step_defers_repaint(event, &previous, &self.state) {
                self.ops.retain(|(_, op)| !matches!(op, Op::StepRepaint));
                self.ops.push((
                    now + f64::from(app_core::TOUCH_STEP_REPAINT_QUIET_MS),
                    Op::StepRepaint,
                ));
            } else if settled
                && app_core::touch_first_input_owes_render(
                    &previous,
                    &self.state,
                    dispatched_any_command,
                    frame_usable,
                )
            {
                self.render(RenderKind::Page);
            }
        } else if self.touch_jump_pending.is_none() && !awaiting_relayout_result {
            self.render(RenderKind::Page);
        }
    }

    fn cancel_touch_jump(&mut self) {
        if let Some(rollback) = self.touch_jump_pending.take() {
            self.state = self.state.restore_after_failed_jump(rollback);
            // Cancellation is a boot or explicit restore, not a refusal
            // that returns to the open hub.
            self.state.reading_overlay = app_core::ReadingOverlay::None;
            self.ops
                .retain(|(_, op)| !matches!(op, Op::FinishOpen { .. }));
        }
    }

    /// A type choice still waiting on the sheet goes to sleep with the
    /// reader: the sheet closes and the sleep waits for the new pages, as it
    /// does when the sheet was already closed.
    fn settle_type_choice(&mut self, now: f64) {
        if self.state.type_draft.is_some() {
            self.apply_input_event(
                InputEvent::Touch {
                    action: UiAction::DismissReadingOverlay,
                    frame_epoch: self.frame_seq,
                },
                false,
                now,
            );
        }
        let owed = self.ops.iter().position(|(_, op)| {
            matches!(op, Op::FinishOpen { .. }) && self.type_relayout_pending.is_some()
        });
        if let Some((
            _,
            Op::FinishOpen {
                book_index,
                resume,
                chapter,
            },
        )) = owed.map(|index| self.ops.remove(index))
        {
            self.finish_open(book_index, resume, chapter);
        }
    }

    fn cancel_type_relayout(&mut self) {
        if let Some(relayout) = self.type_relayout_pending.take() {
            self.state.set_touch_relayout_pending(false);
            self.state = self.state.restore_after_failed_open(relayout.rollback);
            self.state.reading_overlay = app_core::ReadingOverlay::None;
            self.ops
                .retain(|(_, op)| !matches!(op, Op::FinishOpen { .. }));
        }
    }

    /// Deep sleep does not return on the device: waking is a boot. It keeps
    /// only what was saved (the book, its place, the settings); a sheet that
    /// was up, the folder the Library was in and any Wi-Fi session are gone,
    /// and the boot's scan relists the root. Without this the page woke with the reading
    /// key sheet or the actions sheet still up, acting on the next press.
    fn wake(&mut self) {
        self.reset_to_home();
        self.render(RenderKind::Page);
    }

    /// Home as a wake leaves it, with nothing drawn yet.
    fn reset_to_home(&mut self) {
        let touch_config = self.touch.config();
        self.touch = TouchRecognizer::with_config(touch_config).unwrap_or_default();
        self.down_hit_map = None;
        self.edge_slide = EdgeSlideSession::new();
        self.sleeping = false;
        self.cancel_touch_jump();
        self.cancel_type_relayout();
        self.state.view = AppView::Home;
        self.state.selection = 0;
        self.state.touch_viewport_start = 0;
        self.state.library_return_origin = app_core::ReturnOrigin::Home;
        self.state.settings_return_origin = app_core::ReturnOrigin::Home;
        self.state.reading_overlay = app_core::ReadingOverlay::None;
        self.state.library_menu = LibraryMenu::None;
        self.state.sync_status = self.state.wireless_entry_status();
        self.library_path.clear();
        self.state = self.state.apply_library_event(
            self.ctx,
            folder_listed(
                None,
                self.state.library_browse_epoch.wrapping_add(1),
                &self.library_path,
                0,
            ),
        );
    }

    /// Whether this board has `screen`. The key boards set their type in
    /// Settings and have no light.
    fn can_show(&self, screen: Screen) -> bool {
        let touch_first = self.state.input_model == app_core::UiInputModel::TouchFirst;
        match screen {
            Screen::Type => touch_first,
            Screen::Light => touch_first && self.state.frontlight_available,
            _ => true,
        }
    }

    /// Put the reader on `screen` in one frame. It starts from Home as a wake
    /// does and goes on with the reader's own inputs, none of which turns a
    /// page or picks a book. False when the board has no such screen.
    fn show(&mut self, screen: Screen, now: f64) -> bool {
        if !self.can_show(screen) {
            return false;
        }
        self.latest_now = self.latest_now.max(now);
        self.show_pending = None;
        self.cancel_active_touch_for_conflict(now);
        self.staging = true;
        if !self.sleeping {
            // Keep a type choice still on the sheet and end a Wi-Fi session,
            // the same steps a sleep takes.
            self.settle_type_choice(now);
            self.ops.retain(|(_, op)| !matches!(op, Op::Sync(_)));
        }
        self.reset_to_home();
        match screen {
            Screen::Home => {}
            Screen::Library => self.leave_home(AppView::Library, now),
            Screen::Wireless => self.leave_home(AppView::Wireless, now),
            Screen::Settings => self.leave_home(AppView::Settings, now),
            Screen::Page | Screen::Contents | Screen::Type | Screen::Light => {
                self.leave_home(AppView::Reading, now);
                self.show_pending = Some(screen);
                self.land_show(now);
            }
        }
        self.staging = false;
        self.render(RenderKind::Page);
        true
    }

    /// Leave Home for `view` the way the reader does: the touch shell's own
    /// action, or the key that Home gives the view on a key board.
    fn leave_home(&mut self, view: AppView, now: f64) {
        let event = if self.state.input_model == app_core::UiInputModel::TouchFirst {
            InputEvent::Touch {
                action: UiAction::OpenView(view),
                frame_epoch: self.frame_seq,
            }
        } else {
            let action = match view {
                AppView::Library => Button::Back,
                AppView::Reading => Button::Confirm,
                AppView::Wireless => Button::Previous,
                AppView::Settings => Button::Next,
                AppView::Home | AppView::Chapters => return,
            };
            let Some(button) = app_core::physical_key_for(
                AppView::Home,
                self.state.orientation,
                self.state.front_buttons,
                action,
            ) else {
                return;
            };
            InputEvent::Sample {
                button: Some(button),
                battery_percent: 87,
            }
        };
        self.apply_input_event(event, false, now);
    }

    /// Open the book at once when its text is here and go on to the screen.
    /// A book the page is still fetching leaves the rest to `tick`.
    fn land_show(&mut self, now: f64) {
        if self.state.view != AppView::Reading {
            self.show_pending = None;
            return;
        }
        let owed = self
            .ops
            .iter()
            .position(|(_, op)| matches!(op, Op::FinishOpen { .. }));
        if let Some(index) = owed {
            let (_, op) = self.ops[index];
            let Op::FinishOpen {
                book_index,
                resume,
                chapter,
            } = op
            else {
                return;
            };
            if !has_book_text(book_index) {
                return;
            }
            self.ops.remove(index);
            self.finish_open(book_index, resume, chapter);
        }
        self.arrive_show(now);
    }

    /// The last steps of a `show`, from the open book's page.
    fn arrive_show(&mut self, now: f64) {
        let Some(screen) = self.show_pending.take() else {
            return;
        };
        if self.sleeping || self.state.view != AppView::Reading {
            return;
        }
        let touch_first = self.state.input_model == app_core::UiInputModel::TouchFirst;
        let touch = |emu: &mut Self, action: UiAction| {
            let event = InputEvent::Touch {
                action,
                frame_epoch: emu.frame_seq,
            };
            emu.apply_input_event(event, false, now);
        };
        match screen {
            Screen::Contents if touch_first => {
                touch(self, UiAction::OpenView(AppView::Chapters));
            }
            Screen::Contents => {
                // Confirm opens Contents. In portrait the first press only
                // brings up the key sheet, so it takes two.
                for _ in 0..2 {
                    if self.state.view != AppView::Reading {
                        break;
                    }
                    let Some(button) = app_core::physical_key_for(
                        AppView::Reading,
                        self.state.orientation,
                        self.state.front_buttons,
                        Button::Confirm,
                    ) else {
                        break;
                    };
                    self.apply_input_event(
                        InputEvent::Sample {
                            button: Some(button),
                            battery_percent: 87,
                        },
                        false,
                        now,
                    );
                }
            }
            Screen::Light => {
                touch(
                    self,
                    UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
                );
            }
            Screen::Type => {
                touch(
                    self,
                    UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
                );
                touch(
                    self,
                    UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchTypeSheet),
                );
            }
            Screen::Home | Screen::Library | Screen::Page | Screen::Wireless | Screen::Settings => {
            }
        }
    }

    fn tick(&mut self, now: f64) {
        self.latest_now = self.latest_now.max(now);
        if !self.sleeping {
            if let Some(ev) = self.touch.tick(now_ms_u32(now)) {
                let down_map = if self.touch.is_active() {
                    self.down_hit_map
                } else {
                    self.down_hit_map.take()
                };
                self.handle_gesture_event(ev, down_map, now);
            }
        }
        let mut due: Vec<Op> = Vec::new();
        self.ops.retain(|&(deadline, op)| {
            if deadline <= now {
                due.push(op);
                false
            } else {
                true
            }
        });
        for op in due {
            match op {
                Op::FinishOpen {
                    book_index,
                    resume,
                    chapter,
                } => {
                    if !has_book_text(book_index) {
                        // Body still in flight from the page; keep the
                        // loading plate up and poll again shortly.
                        self.ops.push((now + 50.0, op));
                    } else if self.show_pending.is_some() {
                        // The book a `show` was waiting for: its page and
                        // the rest of the way are one frame.
                        self.staging = true;
                        self.finish_open(book_index, resume, chapter);
                        self.arrive_show(now);
                        self.staging = false;
                        self.render(RenderKind::Page);
                    } else {
                        self.finish_open(book_index, resume, chapter)
                    }
                }
                Op::StepRepaint => {
                    if !self.touch.is_idle() {
                        // A refresh now would drop the tap in progress.
                        self.ops.push((
                            now + f64::from(app_core::TOUCH_STEP_REPAINT_CONTACT_RETRY_MS),
                            op,
                        ));
                    } else if self.state.touch_step_repaint_surface() {
                        self.render(RenderKind::Page);
                    }
                }
                Op::Sync(event) => {
                    if self.state.view == AppView::Wireless {
                        self.state = self.state.apply_sync_event(event);
                        if self.touch_jump_pending.is_none() && self.type_relayout_pending.is_none()
                        {
                            self.render(RenderKind::Page);
                        }
                    }
                }
            }
        }
    }

    /// Stand in for the storage task's half of a move through the Library.
    /// Answered within the press that asked, so the reducer always takes the
    /// answer and the browse position can move with it. Moves keep the
    /// browse epoch; only a scan moves it.
    fn answer_library_move(&mut self, command: StorageCommand) {
        let epoch = self.state.library_browse_epoch;
        let event = match command {
            StorageCommand::ChooseLibraryRow {
                request_id, index, ..
            } => match library::listing(&self.library_path).get(usize::from(index)) {
                Some(&Row::Book(book)) => LibraryEvent::RowIsBook {
                    request_id,
                    index: book,
                    catalog_epoch: self.state.catalog_epoch,
                },
                Some(&Row::Folder(name)) => {
                    self.library_path = library::child_path(&self.library_path, name);
                    folder_listed(Some(request_id), epoch, &self.library_path, 0)
                }
                None => LibraryEvent::RowFailed { request_id },
            },
            StorageCommand::LeaveLibraryFolder { request_id, .. } => {
                // Back on the row the folder was entered from, found by name.
                let (parent, name) = library::split_last(&self.library_path);
                let selection = library::listing(parent)
                    .iter()
                    .position(|&row| matches!(row, Row::Folder(folder) if folder == name))
                    .unwrap_or(0);
                self.library_path = parent.to_owned();
                folder_listed(
                    Some(request_id),
                    epoch,
                    &self.library_path,
                    selection as u16,
                )
            }
            StorageCommand::ShowBookFolder { request_id } => {
                // The folder that holds the open book, with the cursor on it.
                let open = ReaderSource::from_book_id(self.state.book_id).sd_index();
                match open.filter(|&book| usize::from(book) < books::SHELF.len()) {
                    Some(book) => {
                        let folder = books::SHELF[usize::from(book)].folder;
                        let selection = library::listing(folder)
                            .iter()
                            .position(|&row| row == Row::Book(book))
                            .unwrap_or(0);
                        self.library_path = folder.to_owned();
                        folder_listed(Some(request_id), epoch, folder, selection as u16)
                    }
                    None => LibraryEvent::RowFailed { request_id },
                }
            }
            _ => return,
        };
        self.state = self.state.apply_library_event(self.ctx, event);
    }

    fn store_ready_for(&self, book_index: u16) -> bool {
        self.store_book == Some(book_index)
            && self.layout_current()
            && self.load_status == LoadStatus::Ready
    }

    /// Whether the store was paginated under the reader's current type
    /// settings and orientation.
    fn layout_current(&self) -> bool {
        self.store.as_ref().is_some_and(|store| {
            store.type_settings() == self.state.type_settings()
                && ReadingBlocks::page_box(store)
                    == ui::reading::PageBox::for_layout(
                        app_core::is_portrait(self.state.orientation),
                        self.state.margins,
                    )
        })
    }

    /// Whether an open of `book_index` is on its way to the book's own
    /// place. Until it lands, the page the reducer holds is not that place.
    fn awaiting_resume(&self, book_index: u16) -> bool {
        self.ops.iter().any(|&(_, op)| {
            matches!(
                op,
                Op::FinishOpen {
                    book_index: book,
                    resume: true,
                    ..
                } if book == book_index
            )
        })
    }

    /// Any pending chapter jump target for `book_index` waiting on simulated
    /// latency or re-layout.
    fn pending_chapter(&self, book_index: u16) -> Option<u16> {
        self.ops.iter().find_map(|&(_, op)| match op {
            Op::FinishOpen {
                book_index: book,
                chapter,
                ..
            } if book == book_index => chapter,
            _ => None,
        })
    }

    /// Record where the reader is in the active book, once nothing is still
    /// moving them: no open in flight, and pages laid out as the reader
    /// sees them.
    fn note_place(&mut self) {
        let Some(book_index) = ReaderSource::from_book_id(self.state.book_id).sd_index() else {
            return;
        };
        let opening = self
            .ops
            .iter()
            .any(|(_, op)| matches!(op, Op::FinishOpen { .. }));
        if opening || !self.store_ready_for(book_index) {
            return;
        }
        if let (Some(store), Some(place)) = (
            self.store.as_ref(),
            self.places.get_mut(usize::from(book_index)),
        ) {
            // An anchor still on this page stands: re-reading it off the page
            // would round it down to the first block, and a later re-layout
            // would land a page short.
            if place.is_some_and(|anchor| store.page_for_anchor(anchor) == self.state.page) {
                return;
            }
            *place = Some(store.anchor_for_page(self.state.page));
            if let Some(legacy) = self.legacy_places.get_mut(usize::from(book_index)) {
                *legacy = None;
            }
        }
    }

    fn finish_open(&mut self, book_index: u16, resume: bool, chapter: Option<u16>) {
        if !self.hydrate_book_metadata(book_index) {
            return;
        }
        self.apply_loaded_metadata(book_index, resume, chapter);
        let saved = self.places.get(usize::from(book_index)).copied().flatten();
        if !resume || saved.is_none() {
            self.note_place();
        }
        self.touch_jump_pending = None;
        if let Some(relayout) = self.type_relayout_pending.take() {
            self.state.set_touch_relayout_pending(false);
            self.cached_layouts.insert(relayout.layout_key);
        }
        self.render(RenderKind::Page);
        // The firmware ends a light drag on a library redraw, the one that
        // keeps the hub's frame included.
        if self.edge_slide.is_active() {
            let eff = self.edge_slide.force_finalize(&self.state);
            self.record_edge_slide_effect(eff, 0.0);
        }
    }

    /// Build the paginated store for `book_index` if its body has arrived
    /// from the page; false while the fetch is still in flight.
    fn hydrate_book_metadata(&mut self, book_index: u16) -> bool {
        if self.store_ready_for(book_index) {
            self.migrate_legacy_place(book_index);
            self.cached_layouts.insert((
                book_index,
                self.state.type_settings(),
                app_core::is_portrait(self.state.orientation),
            ));
            return true;
        }
        let Some(store) = with_book_text(book_index, |text| {
            BookStore::build(
                text,
                self.state.type_settings(),
                app_core::is_portrait(self.state.orientation),
            )
        }) else {
            return false;
        };
        self.store = Some(store);
        self.store_book = Some(book_index);
        self.load_status = LoadStatus::Ready;
        self.migrate_legacy_place(book_index);
        self.cached_layouts.insert((
            book_index,
            self.state.type_settings(),
            app_core::is_portrait(self.state.orientation),
        ));
        true
    }

    /// Translate any pending legacy v1 paragraph block index for `book_index`
    /// into a source stream offset once `self.store` is built.
    fn migrate_legacy_place(&mut self, book_index: u16) {
        let idx = usize::from(book_index);
        let Some(block) = self.legacy_places.get_mut(idx).and_then(Option::take) else {
            return;
        };
        if self.places[idx].is_none() {
            if let Some(store) = self.store.as_ref() {
                self.places[idx] = store.offset_for_legacy_block(block);
            }
        }
    }

    fn apply_loaded_metadata(&mut self, book_index: u16, resume: bool, chapter: Option<u16>) {
        let store = self.store.as_ref().unwrap();
        let mut chapter_pages = [0u16; MAX_SD_CHAPTERS];
        for (slot, item) in chapter_pages.iter_mut().zip(store.chapters.iter()) {
            *slot = item.start_page;
        }
        // A chapter jump lands on that chapter's start page under the current
        // layout. A resume resolves the saved anchor onto its page; a book not
        // read yet has no place and opens where the reducer put it.
        let position = if let Some(target_chapter) = chapter {
            store
                .chapters
                .get(usize::from(target_chapter))
                .map(|c| u32::from(c.start_page))
        } else {
            self.places
                .get(usize::from(book_index))
                .copied()
                .flatten()
                .filter(|_| resume)
                .map(|anchor| store.page_for_anchor(anchor))
        };
        let event = LibraryEvent::Loaded {
            book_id: ReaderSource::sd(book_index).book_id(),
            pages: store.page_count(),
            complete: true,
            chapters: store.chapters.len().max(1).min(u16::MAX as usize) as u16,
            current_chapter: store.chapter_for_page(position.unwrap_or(self.state.page)),
            chapter_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position,
            // Only called where the browser build has just made a book's text
            // resident; it folds the event directly and always redraws.
            text_replaced: true,
            request_tag: 0,
            layout_stamp: Some(app_core::LayoutStamp::for_settings(
                store.type_settings(),
                store.portrait(),
            )),
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
        };
        self.state = self.state.apply_library_event(self.ctx, event);
    }

    fn restore_active_book(&mut self, book_id: u32, chapter: u32, page: u32) {
        self.cancel_touch_jump();
        self.cancel_type_relayout();
        self.state = self.state.apply_library_event(
            self.ctx,
            LibraryEvent::Restored {
                book_id,
                catalog_epoch: self.state.catalog_epoch,
                chapter: chapter.min(u16::MAX as u32) as u16,
                page,
                page_count: 0,
                reading_orientation: self.state.orientation as u8,
                refresh_policy: self.state.refresh_policy as u8,
                font_size: self.state.font_size as u8,
                line_spacing: self.state.line_spacing as u8,
                font_weight: self.state.font_weight as u8,
                font_family: self.state.font_family as u8,
                front_buttons: self.state.front_keys().as_u8(),
                alignment: self.state.alignment as u8,
                image_mode: self.state.image_mode as u8,
                margins: self.state.margins as u8,
                clock_format: self.state.clock_format as u8,
            },
        );
    }

    fn restore(&mut self, snapshot: [u32; 11]) {
        self.show_pending = None;
        self.cancel_touch_jump();
        self.cancel_type_relayout();
        self.cached_layouts.clear();
        let (alignment, image_mode) =
            proto::nvm::unpack_alignment_and_image_mode(snapshot[10] as u8);
        self.state = self.state.apply_library_event(
            self.ctx,
            LibraryEvent::Restored {
                book_id: snapshot[0],
                catalog_epoch: self.state.catalog_epoch,
                chapter: snapshot[1].min(u16::MAX as u32) as u16,
                page: snapshot[2],
                page_count: 0,
                reading_orientation: snapshot[3] as u8,
                refresh_policy: snapshot[4] as u8,
                font_size: snapshot[5] as u8,
                line_spacing: snapshot[6] as u8,
                font_weight: snapshot[7] as u8,
                font_family: snapshot[8] as u8,
                front_buttons: snapshot[9] as u8,
                alignment,
                image_mode,
                margins: proto::nvm::unpack_margins(snapshot[10] as u8),
                clock_format: proto::nvm::unpack_clock_format(snapshot[10] as u8),
            },
        );
        let book_index = ReaderSource::from_book_id(snapshot[0])
            .sd_index()
            .unwrap_or(0);
        self.open_or_await_book(book_index, true);
        self.touch_jump_pending = None;
        self.render(RenderKind::Page);
    }

    fn refresh_place_words(&mut self) {
        for ((word, place), legacy) in self
            .place_words
            .iter_mut()
            .zip(self.places)
            .zip(self.legacy_places)
        {
            *word = match (place, legacy) {
                (Some(offset), _) => {
                    debug_assert!(offset < LEGACY_PLACE_TAG);
                    offset
                }
                (None, Some(block)) => LEGACY_PLACE_TAG | u32::from(block),
                (None, None) => u32::MAX,
            };
        }
    }

    /// Adopt a v2 place word saved for shelf entry `book_index` (`-places-v2`).
    /// Tagged values carry unmigrated v1 block indices; untagged values are
    /// source stream offsets. Out-of-range or reserved words are dropped.
    fn restore_place(&mut self, book_index: u32, anchor: u32) {
        let Ok(index) = usize::try_from(book_index) else {
            return;
        };
        if index >= SHELF.len() || anchor == u32::MAX {
            return;
        }
        if anchor & LEGACY_PLACE_TAG != 0 {
            if let Ok(block) = u16::try_from(anchor & !LEGACY_PLACE_TAG) {
                self.legacy_places[index] = Some(block);
                self.places[index] = None;
            }
        } else {
            self.places[index] = Some(anchor);
            self.legacy_places[index] = None;
        }
    }

    /// Adopt a legacy v1 paragraph block index saved for shelf entry
    /// `book_index` (`-places-v1`), deferred until that book is hydrated.
    fn restore_legacy_place(&mut self, book_index: u32, block_index: u32) {
        let (Ok(index), Ok(block)) = (usize::try_from(book_index), u16::try_from(block_index))
        else {
            return;
        };
        if let Some(slot) = self.legacy_places.get_mut(index) {
            *slot = Some(block);
            self.places[index] = None;
        }
    }

    fn refresh_snapshot(&mut self) {
        let settled = if let Some(relayout) = self.type_relayout_pending.as_ref() {
            self.state.restore_after_failed_open(relayout.rollback)
        } else {
            self.touch_jump_pending.map_or(self.state, |rollback| {
                self.state.restore_after_failed_jump(rollback)
            })
        };
        let persisted = settled.persisted();
        self.snapshot = [
            persisted.book_id,
            u32::from(persisted.chapter),
            persisted.screen,
            u32::from(persisted.reading_orientation),
            u32::from(persisted.refresh_policy),
            u32::from(persisted.font_size),
            u32::from(persisted.line_spacing),
            u32::from(persisted.font_weight),
            u32::from(persisted.font_family),
            u32::from(persisted.front_buttons),
            u32::from(proto::nvm::pack_clock_format(
                proto::nvm::pack_margins(
                    proto::nvm::pack_alignment_and_image_mode(
                        persisted.alignment,
                        persisted.image_mode,
                    ),
                    persisted.margins,
                ),
                persisted.clock_format,
            )),
        ];
    }

    /// A resident TOC can be shown while a warm resume is still pending.
    /// Publish its row metadata without resolving the open or changing the
    /// reader's page, chapter, saved anchor, or pending operation.
    fn sync_resident_toc(&mut self) {
        if self.state.view != AppView::Chapters {
            return;
        }
        let Some(book_index) = ReaderSource::from_book_id(self.state.book_id).sd_index() else {
            return;
        };
        if self.store_book != Some(book_index) || self.load_status != LoadStatus::Ready {
            return;
        }
        let Some(store) = self.store.as_ref() else {
            return;
        };
        self.state.sd_chapter_count = store.chapters.len().max(1).min(u16::MAX as usize) as u16;
        self.state.sd_chapter_pages.fill(0);
        for (slot, item) in self.state.sd_chapter_pages.iter_mut().zip(&store.chapters) {
            *slot = item.start_page;
        }
        // The web shelf has only flat chapter lists.
        self.state.sd_chapter_subsections.fill(0);
        self.state.selection = self
            .state
            .selection
            .min(self.state.sd_chapter_count.saturating_sub(1));
    }

    /// The title of the chapter `request` is reading, or empty while the
    /// store still holds another book: a pick keeps the old book's store
    /// until the new body arrives, and the key sheet can rise before then.
    fn sd_chapter_title(
        store: Option<&BookStore>,
        store_book: Option<u16>,
        request: app_core::RenderRequest,
    ) -> &str {
        let book = ReaderSource::from_book_id(request.book_id).sd_index();
        if book.is_none() || book != store_book {
            return "";
        }
        store
            .and_then(|s| s.chapters.get(usize::from(request.chapter)))
            .map_or("", |c| c.title.as_str())
    }

    fn sd_reading_hub_model<'a>(
        state: &app_core::ReaderState,
        store: Option<&'a BookStore>,
        request: app_core::RenderRequest,
    ) -> ui::app_render::ReadingHubModel<'a> {
        let book_index = ReaderSource::from_book_id(request.book_id)
            .sd_index()
            .unwrap_or(0) as usize;
        let source = &SHELF[book_index % SHELF.len()];
        let chapter_title = store
            .and_then(|s| s.chapters.get(usize::from(request.chapter)))
            .map(|c| c.title.as_str())
            .unwrap_or("");
        let chapter_total = store
            .map(|s| s.chapters.len().max(1).min(u16::MAX as usize) as u16)
            .unwrap_or_else(|| state.sd_chapter_count.max(1));
        let caps = request.touch_reading_hub;
        let place_pending = caps.place_pending();
        let chapter_count = (!place_pending && caps.chapter_count_known()).then_some(chapter_total);
        let (page_current, page_total) =
            if !place_pending && request.page_count > 0 && request.page < request.page_count {
                (
                    Some(request.page.saturating_add(1)),
                    Some(request.page_count),
                )
            } else {
                (None, None)
            };
        // The browser build lays the whole book out at once, so a store in
        // the request's layout whose page count matches holds every chapter's
        // page.
        let chapter_ticks = match (store, page_total) {
            (Some(store), Some(total))
                if store.page_count() == total
                    && store.type_settings() == request.type_settings()
                    && store.portrait() == app_core::is_portrait(request.orientation) =>
            {
                ui::chapter_ticks::ChapterTicks::from_start_pages(
                    store.chapters.iter().map(|c| u32::from(c.start_page)),
                    total,
                )
            }
            _ => ui::chapter_ticks::ChapterTicks::NONE,
        };
        ui::app_render::ReadingHubModel {
            book_title: source.title,
            chapter_title,
            custom_font_name: if state.custom_font_available {
                "Custom"
            } else {
                ""
            },
            chapter_index: request.chapter,
            chapter_count,
            page_current,
            page_total,
            can_prev_chapter: !place_pending && caps.can_prev_chapter(),
            can_next_chapter: !place_pending && caps.can_next_chapter(),
            place_pending,
            build_percent: request.footer_percent,
            chapter_ticks,
        }
    }

    fn render(&mut self, kind: RenderKind) {
        // Async work keeps completing while asleep (a book body arriving for
        // a pending FinishOpen, sync ops); state may hydrate, but nothing
        // may paint over the sleep screen. Waking re-renders explicitly.
        // A `show` on its way draws once, where it ends up.
        if self.sleeping || self.staging {
            return;
        }
        self.ops.retain(|(_, op)| !matches!(op, Op::StepRepaint));
        self.sync_resident_toc();
        // The firmware stamps the clock's reading where it sends a render.
        self.state = self.state.with_clock(self.wall_clock_now());
        let request = self.state.render_request(kind);
        // The firmware keeps the frame through a hub repaint that changes
        // only the light, so a finger on a light track keeps its drag.
        self.light_repaint = self
            .planner
            .last_request()
            .is_some_and(|shown| app_core::render_is_hub_light_repaint(&shown, &request))
            && self.displayed_hit_map.is_hub_with_light_tracks();
        self.shown_hit_map = self.displayed_hit_map;
        let sd_reading =
            request.view == AppView::Reading && ReaderSource::from_book_id(request.book_id).is_sd();
        if sd_reading {
            self.fb
                .set_frame(ui::app_render::fb_frame(request.orientation));
            self.fb.clear(true);
            let ready = self.reader_page_ready(request);
            self.draw_reader_page(request);
            if request.input_model == app_core::UiInputModel::TouchFirst {
                if ready {
                    let hub = Self::sd_reading_hub_model(&self.state, self.store.as_ref(), request);
                    ui::app_render::render_reading_overlay_with_model_and_hit_map(
                        &mut self.fb,
                        request,
                        &hub,
                        &mut self.displayed_hit_map,
                    );
                }
                // The page under the repagination note takes no taps.
                if !ready || request.touch_reading_hub.relayout_pending() {
                    self.displayed_hit_map = HitMap::empty_plate(request.orientation, request.view);
                }
            } else {
                let chapter_title =
                    Self::sd_chapter_title(self.store.as_ref(), self.store_book, request);
                if ready {
                    ui::app_render::render_reading_sheet_overlay_with_hit_map(
                        &mut self.fb,
                        request,
                        chapter_title,
                        &mut self.displayed_hit_map,
                    );
                } else {
                    ui::app_render::render_reading_sheet_overlay(
                        &mut self.fb,
                        request,
                        chapter_title,
                    );
                    self.displayed_hit_map = HitMap::empty_plate(request.orientation, request.view);
                }
            }
        } else {
            self.draw_shell(request, false);
        }
        self.finish_frame(request);
    }

    fn render_sleep(&mut self) {
        self.cancel_active_touch_for_conflict(0.0);
        let request = self.state.render_request(RenderKind::Page);
        self.draw_shell(request, true);
        self.displayed_hit_map = HitMap::EMPTY;
        self.blit();
        self.planner.record_sleep(true);
        self.planner.hold_sleep_frame();
        self.last_refresh = RefreshMode::Full as u32 + 1;
        self.refresh_count += 1;
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.present_seq = self.present_seq.wrapping_add(1);
    }

    fn finish_frame(&mut self, request: app_core::RenderRequest) {
        let carried = core::mem::take(&mut self.light_repaint)
            && self.shown_hit_map.lays_out_like(&self.displayed_hit_map);
        if !carried {
            self.cancel_active_touch_for_conflict(0.0);
        }
        let mode = if carried {
            self.planner.mode_for_light_repaint(request)
        } else {
            self.planner.mode_for(request)
        };
        if carried {
            self.planner.record_light_repaint(request, mode);
        } else {
            self.planner.record_render(request, mode);
        }
        self.last_refresh = mode as u32 + 1;
        self.blit();
        self.refresh_count += 1;
        self.present_seq = self.present_seq.wrapping_add(1);
        if !carried {
            self.frame_seq = self.frame_seq.wrapping_add(1);
        }
    }

    fn touch_open_pending(&self) -> bool {
        self.touch_jump_pending.is_some()
            || (self.type_relayout_pending.is_none()
                && self.state.view == AppView::Reading
                && ReaderSource::from_book_id(self.state.book_id)
                    .sd_index()
                    .is_some_and(|current| {
                        self.ops.iter().any(|(_, op)| {
                            matches!(op, Op::FinishOpen { book_index, .. } if *book_index == current)
                        })
                    }))
    }

    fn touch_down(&mut self, x: u32, y: u32, now: f64) {
        if self.sleeping {
            return;
        }
        self.show_pending = None;
        if self.touch_open_pending() {
            return;
        }
        let fw = self.fb.frame_width();
        let fh = self.fb.frame_height();
        if (x as usize) >= fw || (y as usize) >= fh {
            return;
        }
        let pt = TouchPoint::new(x as u16, y as u16);
        let down_map = self.displayed_hit_map;
        let hold_bounds = down_map.hold_target_at(pt);
        self.touch
            .set_edge_slide_enabled(down_map.edge_slide_enabled);
        self.touch.set_light_tracks(down_map.light_tracks());
        let ev = self
            .touch
            .down(pt, now_ms_u32(now), self.frame_seq, fw as u16, hold_bounds);
        if self.touch.is_active() && self.down_hit_map.is_none() {
            self.down_hit_map = Some(down_map);
        }
        if let Some(ev) = ev {
            let down_map = self.down_hit_map.take();
            self.handle_gesture_event(ev, down_map, now);
        }
    }

    fn touch_move(&mut self, x: u32, y: u32, now: f64) {
        if self.sleeping {
            return;
        }
        let pt = self.clamp_logical_point(x, y);
        let ev = self.touch.move_to(pt, now_ms_u32(now));
        if let Some(ev) = ev {
            let down_map = if self.touch.is_active() {
                self.down_hit_map
            } else {
                self.down_hit_map.take()
            };
            self.handle_gesture_event(ev, down_map, now);
        }
    }

    fn touch_up(&mut self, x: u32, y: u32, now: f64) {
        if self.sleeping {
            let _ = self.touch.up(None, now_ms_u32(now));
            self.down_hit_map = None;
            return;
        }
        let pt = self.clamp_logical_point(x, y);
        let ev = self.touch.up(Some(pt), now_ms_u32(now));
        let down_map = self.down_hit_map.take();
        if let Some(ev) = ev {
            self.handle_gesture_event(ev, down_map, now);
        }
    }

    fn touch_cancel(&mut self, now: f64) {
        let ev = self.touch.cancel();
        let down_map = self.down_hit_map.take();
        if let Some(ev) = ev {
            self.handle_gesture_event(ev, down_map, now);
        }
        // DOM pointercancel/lostpointercapture ends the pointer lifecycle;
        // reset Stale to Idle so the next pointerdown is accepted cleanly.
        let _ = self.touch.up(None, now_ms_u32(now));
    }

    fn clamp_logical_point(&self, x: u32, y: u32) -> TouchPoint {
        let max_x = self.fb.frame_width().saturating_sub(1) as u32;
        let max_y = self.fb.frame_height().saturating_sub(1) as u32;
        TouchPoint::new(x.min(max_x) as u16, y.min(max_y) as u16)
    }

    fn handle_gesture_event(&mut self, event: GestureEvent, down_map: Option<HitMap>, now: f64) {
        self.last_gesture = Some(event);
        if let Some(edge_ev) = EdgeSlideEvent::from_gesture(event) {
            let frame_eligible = !self.sleeping
                && !self.touch_open_pending()
                && edge_ev.contact.frame_epoch == self.frame_seq
                && down_map.is_some_and(|map| {
                    if edge_ev.side.is_track() {
                        map.has_light_track(edge_ev.side)
                    } else {
                        !map.overflowed() && map.edge_slide_enabled
                    }
                });
            let eff = self
                .edge_slide
                .apply_event(&mut self.state, edge_ev, frame_eligible);
            self.record_edge_slide_effect(eff, now);
            return;
        }
        if self.sleeping
            || self.touch_open_pending()
            || event.contact().frame_epoch != self.frame_seq
        {
            return;
        }
        let Some(hit_map) = down_map else {
            return;
        };
        let Some(action) = hit_map.route_gesture(event) else {
            return;
        };
        if matches!(action, UiAction::LegacyButton(Button::Power)) {
            return;
        }
        let chapter_jump = self.state.view == AppView::Chapters
            && matches!(
                action,
                UiAction::LegacyButton(Button::Confirm)
                    | UiAction::ListRow {
                        view: AppView::Chapters,
                        toggle_expand: false,
                        ..
                    }
            );
        self.apply_input_event(
            InputEvent::Touch {
                action,
                frame_epoch: self.frame_seq,
            },
            chapter_jump,
            now,
        );
    }

    /// Everything except the SD reading page goes through the shared shell
    /// renderer, exactly as the firmware's `views::render` does.
    fn draw_shell(&mut self, request: app_core::RenderRequest, sleep: bool) {
        let book_index = ReaderSource::from_book_id(request.book_id)
            .sd_index()
            .unwrap_or(0) as usize
            % SHELF.len();
        let source = &SHELF[book_index];
        // The whole folder is resident, so the window is every row.
        let open_book = ReaderSource::from_book_id(request.book_id).sd_index();
        let titles: Vec<ui::UiLibraryRow<'_>> = library::listing(&self.library_path)
            .into_iter()
            .map(|row| ui::UiLibraryRow {
                name: row.name(),
                is_folder: matches!(row, Row::Folder(_)),
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: matches!(row, Row::Book(index) if open_book == Some(index)),
            })
            .collect();

        let mut toc: Vec<UiTocItem<'_>> = Vec::new();
        let mut chapter_title = "";
        if self.store_book == Some(book_index as u16) && self.load_status == LoadStatus::Ready {
            if let Some(store) = self.store.as_ref() {
                for (idx, chapter) in store.chapters.iter().enumerate() {
                    toc.push(UiTocItem {
                        title: chapter.title.as_str(),
                        level: 1,
                        page: u32::from(chapter.start_page) + 1,
                        has_subsections: false,
                        expanded: false,
                        is_subsection: false,
                        chapter: idx as u16,
                    });
                }
                if let Some(chapter) = store.chapters.get(request.chapter as usize) {
                    chapter_title = chapter.title.as_str();
                }
            }
        }

        let progress = ui::render::book_progress_permille(request.page, request.page_count, 0);

        let model = UiRenderModel {
            active_book: UiBook {
                title: source.title,
                author: source.author,
                progress_permille: progress,
                cover: None,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &titles,
            library_folder: library::split_last(&self.library_path).1,
            library_window_start: 0,
            chapters: &toc,
            chapters_window_start: 0,
            chapters_total: toc.len() as u16,
            chapter_subsections: &[],
            chapter_title,
            custom_font_name: if self.state.custom_font_available {
                "Custom"
            } else {
                ""
            },
        };
        if sleep {
            render_shared_sleep(&mut self.fb, request, &model);
            self.displayed_hit_map = HitMap::EMPTY;
        } else {
            render_shared(&mut self.fb, request, &model, &mut self.displayed_hit_map);
        }
    }

    fn reader_page_ready(&self, request: app_core::RenderRequest) -> bool {
        let book_index = ReaderSource::from_book_id(request.book_id)
            .sd_index()
            .unwrap_or(0);
        if request.touch_reading_hub.relayout_pending() || request.touch_reading_hub.type_sample() {
            return self.store_book == Some(book_index) && self.load_status == LoadStatus::Ready;
        }
        !self.awaiting_resume(book_index)
            && (self.store_ready_for(book_index)
                || (self.store_book == Some(book_index) && self.load_status == LoadStatus::Ready))
    }

    /// The firmware's SD reading page: body blocks through `ui::reading`,
    /// the page-in-chapter counter in the footer, or the loading book plate
    /// while the pretend card is busy.
    fn draw_reader_page(&mut self, request: app_core::RenderRequest) {
        if request.touch_reading_hub.type_sample() {
            ui::app_render::draw_type_sample(&mut self.fb, request);
            return;
        }
        let book_index = ReaderSource::from_book_id(request.book_id)
            .sd_index()
            .unwrap_or(0);
        // A warm open still on its way to the book's place shows the plate,
        // not the page the reducer holds until it lands.
        let ready = self.reader_page_ready(request);
        if !ready {
            let source = &SHELF[book_index as usize % SHELF.len()];
            // Straddle the panel's vertical center (X4: 232/268) so the plate
            // stays centered on the taller X3 instead of riding high.
            let mid = HEIGHT as i16 / 2;
            draw_centered(
                &mut self.fb,
                literata(FontStyle::Bold),
                source.title,
                mid - 8,
            );
            draw_centered(
                &mut self.fb,
                literata(FontStyle::Italic),
                source.author,
                mid + 28,
            );
            return;
        }
        let store = self.store.as_ref().unwrap();
        let safe_page = request.page.min(store.page_count().saturating_sub(1));
        let page = store.page(safe_page);
        ui::reading::draw_reading_page_body(
            &mut self.fb,
            store,
            page,
            ui::reading::draw_image_placeholder,
        );

        let (current, total) = store.chapter_page_position(safe_page);
        let label = format!("{}/{}", current, total);
        ui::reading::draw_reading_page_counter_aligned(
            &mut self.fb,
            &label,
            request.orientation == DisplayOrientation::LandscapeButtonsTop,
        );
        if request.touch_reading_hub.relayout_pending() {
            ui::app_render::draw_type_relayout_notice(&mut self.fb);
        }
    }

    /// Convert the panel-mounted framebuffer (rows mirrored for the X4's
    /// upside-down panel) to viewer-oriented RGBA.
    fn blit(&mut self) {
        let flip_y = !display::DEVICE_IS_X3;
        for y in 0..HEIGHT {
            let src_y = if flip_y { HEIGHT - 1 - y } else { y };
            for x in 0..WIDTH {
                let color = if self.fb.native_pixel(x, src_y) {
                    PAPER
                } else {
                    INK
                };
                let offset = (y * WIDTH + x) * 4;
                self.rgba[offset] = color[0];
                self.rgba[offset + 1] = color[1];
                self.rgba[offset + 2] = color[2];
                self.rgba[offset + 3] = 255;
            }
        }
    }
}

fn home_network() -> WifiSsid {
    WifiSsid::new("HOME-WIFI").unwrap()
}

/// The listing of the folder at `path`, as the storage task reports one.
fn folder_listed(
    request_id: Option<u32>,
    browse_epoch: u32,
    path: &str,
    selection: u16,
) -> LibraryEvent {
    let rows = library::listing(path);
    let books = rows
        .iter()
        .filter(|row| matches!(row, Row::Book(_)))
        .count();
    LibraryEvent::FolderListed {
        request_id,
        browse_epoch,
        depth: library::depth(path),
        count: rows.len() as u16,
        books: books as u16,
        selection,
    }
}

// ---------------------------------------------------------------------------
// Runtime book delivery. Only the shelf metadata is compiled in; the page
// fetches each body (`_site/books/*.txt`) on demand and hands it over through
// `x4_book_alloc` + `x4_book_ready`. Behind mutexes for the same reason as
// EMULATOR below.

const BOOK_NONE: Option<String> = None;
static BOOK_TEXTS: Mutex<[Option<String>; SHELF.len()]> = Mutex::new([BOOK_NONE; SHELF.len()]);
static INCOMING_BOOK: Mutex<Vec<u8>> = Mutex::new(Vec::new());

fn has_book_text(book_index: u16) -> bool {
    let texts = BOOK_TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
    texts[book_index as usize % SHELF.len()].is_some()
}

/// Runs `f` with the delivered body of a shelf entry while holding the lock.
/// Lock order is strictly `EMULATOR` -> `BOOK_TEXTS`.
fn with_book_text<R>(book_index: u16, f: impl FnOnce(&str) -> R) -> Option<R> {
    let texts = BOOK_TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
    texts[book_index as usize % SHELF.len()].as_deref().map(f)
}

fn draw_centered(
    fb: &mut Framebuffer,
    font: &'static display::font::BitmapFont,
    text: &str,
    y: i16,
) {
    let width = measure_text(font, text) as i16;
    draw_text(fb, font, text, (WIDTH as i16 - width) / 2, y, false);
}

/// The desktop emulator's transition-to-storage-command mapping, verbatim.
fn storage_command_for_transition(
    previous: app_core::ReaderState,
    next: app_core::ReaderState,
) -> Option<StorageCommand> {
    let index = ReaderSource::from_book_id(next.book_id).sd_index()?;
    if next.view != AppView::Reading {
        return None;
    }

    if previous.book_id != next.book_id
        || previous.chapter != next.chapter
        || previous.view != AppView::Reading
    {
        return Some(StorageCommand::OpenBook {
            // The emulated shelf is one catalog that stands still, so no open
            // here is fenced to a generation it could fall out of.
            catalog_epoch: None,
            request_id: 0,
            book_id: next.book_id,
            index,
            chapter: next.chapter,
            target_pages: 5,
            type_settings: next.type_settings(),
            font_list: next.persisted().font_list,
            portrait: app_core::is_portrait(next.orientation),
            previous: (previous.book_id != next.book_id).then(|| previous.persisted()),
            pointer: None,
            // The emulator has no card, so no copy has a stored place to
            // resolve; its opens land on the page they name.
            resolve_place: false,
            resume_at_start: true,
        });
    }

    if next.page.saturating_add(2) >= next.sd_page_count {
        return Some(StorageCommand::ExtendSection {
            catalog_epoch: None,
            request_id: 0,
            book_id: next.book_id,
            index,
            chapter: next.chapter,
            target_pages: next.page.saturating_add(5).min(u16::MAX as u32) as u16,
            type_settings: next.type_settings(),
            portrait: app_core::is_portrait(next.orientation),
        });
    }

    if previous.page != next.page {
        return Some(StorageCommand::StoreProgress {
            state: next.persisted(),
            catalog_epoch: None,
        });
    }

    None
}

fn now_ms_u32(now: f64) -> u32 {
    if now.is_finite() && now >= 0.0 {
        (now as u64 & 0xFFFF_FFFF) as u32
    } else {
        0
    }
}

/// Maps normalized visual canvas coordinates `(u, v)` (`0.0..1.0` inside the
/// CSS-transformed canvas rect) onto logical drawing-frame coordinates, matching
/// `web/index.html`'s pointer mapper across `.device.portrait`, `.device.buttons-up`,
/// and X4 `blit()` Y-flip.
#[cfg(test)]
pub fn web_client_to_logical(
    u: f32,
    v: f32,
    orientation: DisplayOrientation,
) -> Option<TouchPoint> {
    web_client_to_logical_with_clamp(u, v, orientation, false)
}

/// Maps normalized visual canvas coordinates `(u, v)` into logical frame
/// coordinates, optionally clamping out-of-range coordinates into `[0, 1)`
/// during active drag/release tracking.
pub fn web_client_to_logical_with_clamp(
    u: f32,
    v: f32,
    orientation: DisplayOrientation,
    clamp: bool,
) -> Option<TouchPoint> {
    if !u.is_finite() || !v.is_finite() {
        return None;
    }
    if !clamp && (!(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v)) {
        return None;
    }
    let u = u.clamp(0.0, 0.999_999);
    let v = v.clamp(0.0, 0.999_999);
    let (cx, cy) = match orientation {
        DisplayOrientation::LandscapeButtonsBottom => (u, v),
        DisplayOrientation::LandscapeButtonsTop => (1.0 - u, 1.0 - v),
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            (1.0 - v, u)
        }
    };
    let nx = ((cx.clamp(0.0, 0.999_999) * WIDTH as f32).floor() as usize).min(WIDTH - 1);
    let src_y = ((cy.clamp(0.0, 0.999_999) * HEIGHT as f32).floor() as usize).min(HEIGHT - 1);
    let ny = if display::DEVICE_IS_X3 {
        src_y
    } else {
        HEIGHT - 1 - src_y
    };
    let frame = match orientation {
        DisplayOrientation::LandscapeButtonsBottom => FbFrame::Landscape,
        DisplayOrientation::LandscapeButtonsTop => FbFrame::LandscapeFlipped,
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            FbFrame::Portrait
        }
    };
    let (lx, ly) = frame.native_to_frame(nx, ny)?;
    Some(TouchPoint::new(lx as u16, ly as u16))
}

// ---------------------------------------------------------------------------
// Raw wasm ABI. Single-threaded in the browser; Mutex keeps the statics safe
// under `#![deny(unsafe_code)]` and coordinates unit tests. `Box` keeps
// exported framebuffer/snapshot/places pointers at stable heap addresses.

static EMULATOR: Mutex<Option<Box<WebEmulator>>> = Mutex::new(None);

fn with_emulator<R>(f: impl FnOnce(&mut WebEmulator) -> R) -> R {
    let mut guard = EMULATOR.lock().unwrap_or_else(PoisonError::into_inner);
    let emu = guard.get_or_insert_with(|| Box::new(WebEmulator::boot()));
    f(emu)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_boot() {
    with_emulator(|_| {});
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_set_input_model(model: u32) {
    let model = match model {
        1 => app_core::UiInputModel::TouchFirst,
        _ => app_core::UiInputModel::BezelKeys,
    };
    with_emulator(|emu| emu.set_input_model(model));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_set_frontlight_available(available: u32) {
    with_emulator(|emu| emu.set_frontlight_available(available != 0));
}

/// Give the board a clock, as the X4 Pro has. `minute_of_day` past 1439
/// means a clock with no time set; `second` places the page time `now_ms`
/// within its minute, so the next minute turns over when the wall clock's
/// does.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_set_clock(minute_of_day: u32, second: u32, now_ms: f64) {
    let clock = if minute_of_day < u32::from(app_core::MINUTES_PER_DAY) {
        app_core::WallClock::at(minute_of_day as u16)
    } else {
        app_core::WallClock::UNSET
    };
    let set_at = now_ms - f64::from(second.min(59)) * 1000.0;
    with_emulator(|emu| emu.set_wall_clock(clock, set_at));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_toggle_frontlight() {
    with_emulator(WebEmulator::toggle_frontlight);
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frontlight_brightness() -> u32 {
    with_emulator(|emu| u32::from(emu.state.frontlight_brightness))
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frontlight_warmth() -> u32 {
    with_emulator(|emu| u32::from(emu.state.frontlight_warmth))
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frontlight_pwm_count() -> u32 {
    with_emulator(|emu| emu.frontlight_pwm_count as u32)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frontlight_save_count() -> u32 {
    with_emulator(|emu| emu.frontlight_save_count as u32)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_home_tap(now_ms: f64) {
    with_emulator(|emu| emu.home_tap(now_ms));
}

/// Put the reader on a screen, for the page's buttons: 0 Home, 1 Library,
/// 2 a page of the book, 3 Contents, 4 the Type sheet, 5 the light controls,
/// 6 Wireless, 7 Settings. Returns 0 when the board has no such screen.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_show(screen: u32, now_ms: f64) -> u32 {
    let Some(screen) = Screen::from_word(screen) else {
        return 0;
    };
    with_emulator(|emu| u32::from(emu.show(screen, now_ms)))
}

/// Whether `x4_show` can reach `screen` on this board, so the page can leave
/// out a button that would do nothing.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_can_show(screen: u32) -> u32 {
    let Some(screen) = Screen::from_word(screen) else {
        return 0;
    };
    with_emulator(|emu| u32::from(emu.can_show(screen)))
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_key(button: u32, now_ms: f64) {
    let button = match button {
        0 => Button::Power,
        1 => Button::Back,
        2 => Button::Confirm,
        3 => Button::Previous,
        4 => Button::Next,
        5 => Button::PagePrevious,
        _ => Button::PageNext,
    };
    with_emulator(|emu| emu.input(button, now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_tick(now_ms: f64) {
    with_emulator(|emu| emu.tick(now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_down(x: u32, y: u32, now_ms: f64) {
    with_emulator(|emu| emu.touch_down(x, y, now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_move(x: u32, y: u32, now_ms: f64) {
    with_emulator(|emu| emu.touch_move(x, y, now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_up(x: u32, y: u32, now_ms: f64) {
    with_emulator(|emu| emu.touch_up(x, y, now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_cancel(now_ms: f64) {
    with_emulator(|emu| emu.touch_cancel(now_ms));
}

/// Maps normalized visual canvas coordinates `(u, v)` into packed logical
/// frame coordinates `((x as u32) << 16) | (y as u32)`, or `u32::MAX` if invalid
/// or out of bounds when `clamp == 0`.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_canvas_to_logical(u: f32, v: f32, orientation: u32, clamp: u32) -> u32 {
    let orientation = match orientation {
        0 => DisplayOrientation::LandscapeButtonsBottom,
        1 => DisplayOrientation::LandscapeButtonsTop,
        2 => DisplayOrientation::PortraitButtonsLeft,
        3 => DisplayOrientation::PortraitButtonsRight,
        _ => return u32::MAX,
    };
    match web_client_to_logical_with_clamp(u, v, orientation, clamp != 0) {
        Some(pt) => (u32::from(pt.x) << 16) | u32::from(pt.y),
        None => u32::MAX,
    }
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frame_ptr() -> *const u8 {
    with_emulator(|emu| emu.rgba.as_ptr())
}

/// Changes whenever there is a frame for the page to present.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_present_seq() -> u32 {
    with_emulator(|emu| emu.present_seq)
}

/// The touch epoch of the frame to present. A frame that keeps it has the
/// layout of the one before, so a finger on the glass stays live through it.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frame_seq() -> u32 {
    with_emulator(|emu| emu.frame_seq)
}

/// Refresh mode of the most recent panel write: 0 none, 1 full, 2 fast,
/// 3 fast-clean (RefreshMode discriminant + 1).
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_last_refresh() -> u32 {
    with_emulator(|emu| emu.last_refresh)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_sleeping() -> u32 {
    with_emulator(|emu| emu.sleeping as u32)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_snapshot_ptr() -> *const u32 {
    with_emulator(|emu| {
        emu.refresh_snapshot();
        emu.snapshot.as_ptr()
    })
}

/// Every shelf book's reading place, for the page to save beside the
/// snapshot: `x4_place_count` words, one per shelf index, each the first
/// block of the page last read or u32::MAX for a book not read yet.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_places_ptr() -> *const u32 {
    with_emulator(|emu| {
        emu.refresh_place_words();
        emu.place_words.as_ptr()
    })
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_place_count() -> u32 {
    SHELF.len() as u32
}

/// Restore one word of a saved `x4_places_ptr` (`-places-v2`).
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_restore_place(book_index: u32, anchor: u32) {
    with_emulator(|emu| emu.restore_place(book_index, anchor));
}

/// Restore one word of a legacy v1 paragraph-index places array (`-places-v1`).
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_restore_legacy_place(book_index: u32, block_index: u32) {
    with_emulator(|emu| emu.restore_legacy_place(book_index, block_index));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_restore(
    book_id: u32,
    chapter: u32,
    page: u32,
    orientation: u32,
    policy: u32,
    size: u32,
    spacing: u32,
    weight: u32,
    family: u32,
    front_buttons: u32,
    alignment: u32,
) {
    with_emulator(|emu| {
        emu.restore([
            book_id,
            chapter,
            page,
            orientation,
            policy,
            size,
            spacing,
            weight,
            family,
            front_buttons,
            alignment,
        ]);
    });
}

/// Shelf index of the book body the emulator is waiting on, or -1. The page
/// polls this each frame and answers with `x4_book_alloc` + `x4_book_ready`.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_book_wanted() -> i32 {
    with_emulator(|emu| match emu.wanted_book {
        Some(index) => i32::from(index),
        None => -1,
    })
}

/// Stage an incoming book body: returns a `len`-byte buffer for the page to
/// copy the fetched text into. Growing the buffer may move wasm memory, so
/// the page must take its view of memory after this call.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_book_alloc(len: u32) -> *mut u8 {
    let mut incoming = INCOMING_BOOK.lock().unwrap_or_else(PoisonError::into_inner);
    incoming.clear();
    incoming.resize(len as usize, 0);
    incoming.as_mut_ptr()
}

/// Commit the staged buffer as shelf entry `index`'s body. Any open waiting
/// on it (the loading plate, or boot's Continue metadata) resolves on the
/// next `x4_tick` via the poll op the open left behind.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_book_ready(index: u32) {
    let index = index as usize % SHELF.len();
    let bytes = {
        let mut incoming = INCOMING_BOOK.lock().unwrap_or_else(PoisonError::into_inner);
        core::mem::take(&mut *incoming)
    };
    {
        let mut texts = BOOK_TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
        texts[index] = Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    with_emulator(|emu| {
        if emu.wanted_book == Some(index as u16) {
            emu.wanted_book = None;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, PoisonError};

    /// The book bodies and the page's delivery buffer are process-wide
    /// statics, so tests take turns.
    static SERIAL: Mutex<()> = Mutex::new(());

    const BODIES: [&str; SHELF.len()] = [
        include_str!("../books/alice.txt"),
        include_str!("../books/carol.txt"),
        include_str!("../books/aesop.txt"),
        include_str!("../books/pegana.txt"),
        include_str!("../books/timemachine.txt"),
        include_str!("../books/warworlds.txt"),
        include_str!("../books/mars.txt"),
        include_str!("../books/lastmen.txt"),
    ];

    /// One frame of the page's loop: deliver the body the emulator asked
    /// for, the way `index.html`'s `deliverBook` does, then tick.
    fn pump(emu: &mut WebEmulator, now: f64) {
        if let Some(index) = emu.wanted_book.take() {
            let mut texts = BOOK_TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
            texts[usize::from(index)] = Some(BODIES[usize::from(index)].to_string());
        }
        emu.tick(now);
    }

    fn settle(emu: &mut WebEmulator, from: f64) -> f64 {
        let mut now = from;
        for _ in 0..40 {
            now += 50.0;
            pump(emu, now);
        }
        now
    }

    fn booted() -> WebEmulator {
        let mut emu = WebEmulator::boot();
        settle(&mut emu, 0.0);
        emu
    }

    #[test]
    fn library_pick_opens_the_chosen_book() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        assert_eq!(emu.state.view, AppView::Home);
        emu.input(Button::Back, 3000.0);
        assert_eq!(emu.state.view, AppView::Library);
        emu.input(Button::Next, 3100.0);
        emu.input(Button::Confirm, 3200.0);
        assert_eq!(emu.state.view, AppView::Reading, "the pick must not hang");
        let picked = reading_shelf_index(&emu);
        assert_eq!(SHELF[usize::from(picked)].title, "Aesop's Fables");
        settle(&mut emu, 3200.0);
        assert!(
            emu.store_ready_for(picked),
            "the chosen book's text is laid out"
        );
        assert!(emu.state.sd_page_count > 1);
    }

    #[test]
    fn library_walks_into_folders_and_back_out() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.input(Button::Back, 3000.0);
        // The root's last row is its one folder, below the four books.
        emu.input(Button::Previous, 3100.0);
        assert_eq!(emu.state.selection, 4);
        emu.input(Button::Confirm, 3200.0);
        assert_eq!(emu.library_path, "Science Fiction");
        assert_eq!((emu.state.library_depth, emu.state.library_count), (1, 3));
        assert_eq!(emu.state.library_books, 2);
        // Its folder sits below its two books.
        emu.input(Button::Previous, 3300.0);
        emu.input(Button::Confirm, 3400.0);
        assert_eq!(emu.library_path, "Science Fiction/H. G. Wells");
        assert_eq!(emu.state.library_depth, 2);
        // Back leaves one level, onto the folder that was entered.
        emu.input(Button::Back, 3500.0);
        assert_eq!(emu.state.view, AppView::Library);
        assert_eq!(emu.library_path, "Science Fiction");
        assert_eq!(emu.state.selection, 2);
        emu.input(Button::Confirm, 3600.0);
        emu.input(Button::Next, 3700.0);
        emu.input(Button::Confirm, 3800.0);
        assert_eq!(emu.state.view, AppView::Reading);
        let picked = reading_shelf_index(&emu);
        assert_eq!(SHELF[usize::from(picked)].title, "The War of the Worlds");
        settle(&mut emu, 3800.0);
        assert!(emu.store_ready_for(picked));
    }

    /// Press each button in turn, letting anything it opened land.
    fn press(emu: &mut WebEmulator, now: &mut f64, buttons: &[Button]) {
        for &button in buttons {
            *now += 100.0;
            emu.input(button, *now);
            *now = settle(emu, *now);
        }
    }

    /// Back out to Home from wherever the reader is.
    fn go_home(emu: &mut WebEmulator, now: &mut f64) {
        for _ in 0..4 {
            if emu.state.view == AppView::Home {
                return;
            }
            press(emu, now, &[Button::Back]);
        }
        panic!("Back did not reach Home");
    }

    /// Open the book on root Library row `row`, from anywhere.
    fn open_root_row(emu: &mut WebEmulator, now: &mut f64, row: usize) {
        go_home(emu, now);
        press(emu, now, &[Button::Back]);
        assert_eq!(emu.state.view, AppView::Library);
        while usize::from(emu.state.selection) < row {
            press(emu, now, &[Button::Next]);
        }
        while usize::from(emu.state.selection) > row {
            press(emu, now, &[Button::Previous]);
        }
        press(emu, now, &[Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Reading);
    }

    fn turn_pages(emu: &mut WebEmulator, now: &mut f64, count: usize) {
        for _ in 0..count {
            press(emu, now, &[Button::PageNext]);
        }
    }

    // Root rows, A to Z: A Christmas Carol, Aesop's Fables, Alice's
    // Adventures in Wonderland, The Gods of Pegana, Science Fiction/.
    const CAROL_ROW: usize = 0;
    const ALICE_ROW: usize = 2;

    #[test]
    fn switching_books_keeps_each_books_place() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        assert_eq!(emu.state.page, 20);

        open_root_row(&mut emu, &mut now, CAROL_ROW);
        assert_eq!(
            SHELF[usize::from(reading_shelf_index(&emu))].title,
            "A Christmas Carol"
        );
        assert_eq!(emu.state.page, 0, "a book not read yet opens at the start");
        turn_pages(&mut emu, &mut now, 3);

        open_root_row(&mut emu, &mut now, ALICE_ROW);
        assert_eq!(emu.state.page, 20, "back on Alice's own place");
        open_root_row(&mut emu, &mut now, CAROL_ROW);
        assert_eq!(emu.state.page, 3, "and on Carol's");
        open_root_row(&mut emu, &mut now, CAROL_ROW);
        assert_eq!(emu.state.page, 3, "picking the open book keeps its place");
    }

    #[test]
    fn a_relayout_keeps_the_place() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 30);
        let anchor = emu.store.as_ref().unwrap().anchor_for_page(emu.state.page);
        let pages_before = emu.state.sd_page_count;

        // Settings is right of Home; its second row is the font size.
        go_home(&mut emu, &mut now);
        press(
            &mut emu,
            &mut now,
            &[Button::Next, Button::Next, Button::Confirm, Button::Back],
        );
        press(&mut emu, &mut now, &[Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_ne!(
            emu.state.sd_page_count, pages_before,
            "the book re-paginated"
        );

        let store = emu.store.as_ref().unwrap();
        let page = emu.state.page;
        assert!(store.anchor_for_page(page) <= anchor);
        assert!(page + 1 >= store.page_count() || store.anchor_for_page(page + 1) > anchor);
    }

    #[test]
    fn font_sizes_round_trip_to_the_same_page() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 30);
        let page = emu.state.page;

        // Font size cycles through three values; read under each, then
        // come back to the first. Nothing may wear the place down.
        for _ in 0..3 {
            go_home(&mut emu, &mut now);
            press(
                &mut emu,
                &mut now,
                &[Button::Next, Button::Next, Button::Confirm, Button::Back],
            );
            press(&mut emu, &mut now, &[Button::Confirm]);
            assert_eq!(emu.state.view, AppView::Reading);
        }
        assert_eq!(emu.state.page, page, "back on the page it started on");
    }

    #[test]
    fn reopening_without_a_relayout_keeps_the_anchor() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 30);
        let page = emu.state.page;

        // As the round trip above, but Continue from Home once under each
        // size before moving on, and reload under one of them. Neither
        // open turns a page, so neither may move the place.
        for step in 0..3 {
            go_home(&mut emu, &mut now);
            press(
                &mut emu,
                &mut now,
                &[Button::Next, Button::Next, Button::Confirm, Button::Back],
            );
            press(&mut emu, &mut now, &[Button::Confirm]);
            go_home(&mut emu, &mut now);
            press(&mut emu, &mut now, &[Button::Confirm]);
            assert_eq!(emu.state.view, AppView::Reading);
            if step == 0 {
                emu.refresh_place_words();
                emu.refresh_snapshot();
                let mut reloaded = booted();
                for (index, &word) in emu.place_words.iter().enumerate() {
                    reloaded.restore_place(index as u32, word);
                }
                reloaded.restore(emu.snapshot);
                now = settle(&mut reloaded, now);
                emu = reloaded;
            }
        }
        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Confirm]);
        assert_eq!(emu.state.page, page, "back on the page it started on");
    }

    /// The snapshot keeps the clock format in the same word, beside the
    /// settings already there.
    #[test]
    fn snapshot_round_trips_the_clock_format() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for format in [
            app_core::ClockFormat::TwelveHour,
            app_core::ClockFormat::TwentyFourHour,
        ] {
            let mut emu = booted();
            emu.state.margins = display::font::Margins::Wide;
            emu.state.clock_format = format;
            emu.refresh_snapshot();
            assert_eq!(
                proto::nvm::unpack_clock_format(emu.snapshot[10] as u8),
                format as u8
            );

            let mut reloaded = booted();
            reloaded.restore(emu.snapshot);
            assert_eq!(reloaded.state.clock_format, format);
            assert_eq!(reloaded.state.margins, display::font::Margins::Wide);
        }
    }

    /// The key sheet's Library opens in the open book's folder, on its row,
    /// wherever browsing was left, and Back climbs out to the page.
    #[test]
    fn the_sheets_library_opens_in_the_open_books_folder() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        // Into Science Fiction, then H. G. Wells, and open its second book.
        press(
            &mut emu,
            &mut now,
            &[Button::Back, Button::Previous, Button::Confirm],
        );
        press(&mut emu, &mut now, &[Button::Previous, Button::Confirm]);
        press(&mut emu, &mut now, &[Button::Next, Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Reading);
        let book = reading_shelf_index(&emu);
        assert_eq!(
            SHELF[usize::from(book)].folder,
            "Science Fiction/H. G. Wells"
        );
        let place = (emu.state.chapter, emu.state.page);

        // Leave browsing at the root, then come back to the page.
        go_home(&mut emu, &mut now);
        press(
            &mut emu,
            &mut now,
            &[Button::Back, Button::Back, Button::Back],
        );
        assert_eq!(
            (emu.state.view, emu.library_path.as_str()),
            (AppView::Library, "")
        );
        press(&mut emu, &mut now, &[Button::Back, Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Reading);

        press(&mut emu, &mut now, &[Button::Back]);
        assert!(emu.state.reading_overlay.is_bezel_sheet());
        press(&mut emu, &mut now, &[Button::Previous]);
        assert_eq!(emu.state.view, AppView::Library);
        assert_eq!(emu.library_path, "Science Fiction/H. G. Wells");
        assert_eq!(emu.state.library_depth, 2);
        let rows = library::listing(&emu.library_path);
        assert_eq!(rows[usize::from(emu.state.selection)], Row::Book(book));

        press(&mut emu, &mut now, &[Button::Back, Button::Back]);
        assert_eq!(
            (emu.state.view, emu.state.library_depth),
            (AppView::Library, 0)
        );
        press(&mut emu, &mut now, &[Button::Back]);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(reading_shelf_index(&emu), book);
        assert_eq!((emu.state.chapter, emu.state.page), place);
    }

    /// The snapshot keeps the Key sheet setting in the front buttons word,
    /// so a reload brings back both front-key settings.
    #[test]
    fn snapshot_round_trips_the_key_sheet_setting() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for front in [
            app_core::FrontButtons::PagesRight,
            app_core::FrontButtons::PagesLeft,
        ] {
            for keys in [app_core::ReadingKeys::Sheet, app_core::ReadingKeys::Direct] {
                let mut emu = booted();
                emu.state.front_buttons = front;
                emu.state.reading_keys = keys;
                emu.refresh_snapshot();
                assert_eq!(
                    emu.snapshot[9],
                    u32::from(app_core::FrontKeys::new(front, keys).as_u8())
                );

                let mut reloaded = booted();
                reloaded.restore(emu.snapshot);
                assert_eq!(reloaded.state.front_buttons, front);
                assert_eq!(reloaded.state.reading_keys, keys);
            }
        }
    }

    /// The snapshot stores the margins in the word that holds alignment and
    /// image mode. A book laid out under one margin is stale under another.
    #[test]
    fn snapshot_round_trips_margins_and_a_change_relays_the_book() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for margins in [
            display::font::Margins::Narrow,
            display::font::Margins::Book,
            display::font::Margins::Wide,
        ] {
            let mut emu = booted();
            emu.state.alignment = display::font::Alignment::Left;
            emu.state.margins = margins;
            emu.refresh_snapshot();
            assert_eq!(
                proto::nvm::unpack_margins(emu.snapshot[10] as u8),
                margins as u8
            );

            let mut reloaded = booted();
            reloaded.restore(emu.snapshot);
            assert_eq!(reloaded.state.margins, margins);
            assert_eq!(reloaded.state.alignment, display::font::Alignment::Left);
        }

        let mut emu = booted();
        let mut now = 0.0;
        open_root_row(&mut emu, &mut now, 0);
        let book = reading_shelf_index(&emu);
        assert!(emu.store_ready_for(book));
        let narrow_pages = emu.state.sd_page_count;

        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Next; 10]);
        assert_eq!(emu.state.view, AppView::Settings);
        press(&mut emu, &mut now, &[Button::Confirm, Button::Confirm]);
        assert_eq!(emu.state.margins, display::font::Margins::Wide);
        assert!(!emu.layout_current(), "a Narrow layout is stale under Wide");

        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.store_ready_for(book), "laid out again under Wide");
        assert!(
            emu.state.sd_page_count > narrow_pages,
            "{} pages under Wide after {narrow_pages}",
            emu.state.sd_page_count
        );
    }

    #[test]
    fn snapshot_round_trips_image_modes_and_alignment() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for alignment in [
            display::font::Alignment::Justified,
            display::font::Alignment::Left,
        ] {
            for image_mode in [
                app_core::ImageMode::Display,
                app_core::ImageMode::Placeholder,
                app_core::ImageMode::Suppress,
            ] {
                let mut emu = booted();
                emu.state.alignment = alignment;
                emu.state.image_mode = image_mode;
                emu.refresh_snapshot();
                let expected =
                    proto::nvm::pack_alignment_and_image_mode(alignment as u8, image_mode as u8);
                assert_eq!(emu.snapshot[10] as u8, expected);

                let mut reloaded = booted();
                reloaded.restore(emu.snapshot);
                assert_eq!(reloaded.state.alignment, alignment);
                assert_eq!(reloaded.state.image_mode, image_mode);
            }
        }
    }

    #[test]
    fn places_survive_a_reload() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        open_root_row(&mut emu, &mut now, CAROL_ROW);
        turn_pages(&mut emu, &mut now, 2);
        emu.refresh_place_words();
        emu.refresh_snapshot();

        // What index.html does on the next visit: places, then the snapshot.
        let mut reloaded = booted();
        for (index, &word) in emu.place_words.iter().enumerate() {
            reloaded.restore_place(index as u32, word);
        }
        reloaded.restore(emu.snapshot);
        let mut now = settle(&mut reloaded, 9000.0);
        assert_eq!(reloaded.state.page, 2, "the active book resumes as before");
        open_root_row(&mut reloaded, &mut now, ALICE_ROW);
        assert_eq!(reloaded.state.page, 20);
    }

    #[test]
    fn page_turns_do_not_snap_back_to_a_saved_place() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        let first_chapter_end = emu.store.as_ref().unwrap().chapters[1].start_page;
        // Through a chapter boundary, which reopens the section here.
        for page in 1..=u32::from(first_chapter_end) + 2 {
            turn_pages(&mut emu, &mut now, 1);
            assert_eq!(emu.state.page, page);
        }
    }

    #[test]
    fn superseded_resume_preserves_reading_position() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        assert_eq!(emu.state.page, 20);

        // Switch to Carol, leaving Carol's book store resident.
        open_root_row(&mut emu, &mut now, CAROL_ROW);
        assert_eq!(
            SHELF[usize::from(reading_shelf_index(&emu))].title,
            "A Christmas Carol"
        );
        assert_eq!(emu.state.page, 0);

        // Select Alice from Library. This schedules FinishOpen { resume: true }.
        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Back]);
        assert_eq!(emu.state.view, AppView::Library);
        for _ in 0..ALICE_ROW {
            press(&mut emu, &mut now, &[Button::Next]);
        }
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(reading_shelf_index(&emu), 0);
        assert!(emu.awaiting_resume(0));

        // Before loading completes, return to Home and select Continue.
        while emu.state.view != AppView::Home {
            now += 100.0;
            emu.input(Button::Back, now);
        }
        assert_eq!(emu.state.view, AppView::Home);
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);

        // Settle the simulated loading latency.
        settle(&mut emu, now);
        assert_eq!(
            emu.state.page, 20,
            "Alice must resume to page 20, not reset to page 0"
        );
        let store = emu.store.as_ref().unwrap();
        assert_eq!(
            emu.places[0],
            Some(store.anchor_for_page(20)),
            "Alice's saved anchor must be preserved"
        );
    }

    #[test]
    fn backing_out_of_chapters_preserves_pending_resume() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        assert_eq!(emu.state.page, 20);
        let original_anchor = emu.places[0].expect("Alice's anchor saved");

        // Switch to Carol, leaving Carol's book store resident.
        open_root_row(&mut emu, &mut now, CAROL_ROW);
        assert_eq!(
            SHELF[usize::from(reading_shelf_index(&emu))].title,
            "A Christmas Carol"
        );
        assert_eq!(emu.state.page, 0);

        // Select Alice from Library. This schedules FinishOpen { resume: true }.
        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Back]);
        assert_eq!(emu.state.view, AppView::Library);
        for _ in 0..ALICE_ROW {
            press(&mut emu, &mut now, &[Button::Next]);
        }
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(reading_shelf_index(&emu), 0);
        assert!(emu.awaiting_resume(0));

        // Before loading finishes, enter Chapters using Confirm twice.
        now += 100.0;
        emu.input(Button::Confirm, now);
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Chapters);
        assert!(emu.awaiting_resume(0));

        // Press Back without selecting another chapter.
        now += 100.0;
        emu.input(Button::Back, now);
        assert_eq!(emu.state.view, AppView::Reading);

        // Settle the simulated loading latency.
        settle(&mut emu, now);
        assert_eq!(
            emu.state.page, 20,
            "Alice must resume to page 20, not reset to page 0"
        );
        assert_eq!(
            emu.places[0],
            Some(original_anchor),
            "Alice's saved anchor must remain unchanged"
        );
    }

    #[test]
    fn chapter_jump_with_pages_left_clears_resume_and_updates_anchor() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        assert_eq!(emu.state.page, 20);
        let original_anchor = emu.places[0].expect("Alice's anchor saved");

        // Switch to Carol, leaving Carol's book store resident.
        open_root_row(&mut emu, &mut now, CAROL_ROW);
        assert_eq!(
            SHELF[usize::from(reading_shelf_index(&emu))].title,
            "A Christmas Carol"
        );
        assert_eq!(emu.state.page, 0);

        // Select Alice from Library. This schedules FinishOpen { resume: true }.
        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Back]);
        assert_eq!(emu.state.view, AppView::Library);
        for _ in 0..ALICE_ROW {
            press(&mut emu, &mut now, &[Button::Next]);
        }
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(reading_shelf_index(&emu), 0);
        assert!(emu.awaiting_resume(0));

        // Enable Pages Left.
        emu.state.front_buttons = app_core::FrontButtons::PagesLeft;

        // Under PagesLeft, physical Next produces logical Confirm.
        // Confirm summons the reading sheet, then enters Chapters.
        now += 100.0;
        emu.input(Button::Next, now);
        now += 100.0;
        emu.input(Button::Next, now);
        assert_eq!(emu.state.view, AppView::Chapters);
        assert!(emu.awaiting_resume(0));

        // Select the currently highlighted chapter (chapter 0) using physical Next
        // (which arrives as logical Confirm under PagesLeft).
        now += 100.0;
        emu.input(Button::Next, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.chapter, 0);

        // Settle the simulated loading latency.
        settle(&mut emu, now);
        let store = emu.store.as_ref().unwrap();
        let chapter_0_start_page = u32::from(store.chapters[0].start_page);
        assert_eq!(
            emu.state.page, chapter_0_start_page,
            "Alice must land on chapter 0, not resume to page 20"
        );
        let new_anchor = store.anchor_for_page(chapter_0_start_page);
        assert_eq!(
            emu.places[0],
            Some(new_anchor),
            "Alice's saved anchor must be updated to the selected chapter"
        );
        assert_ne!(new_anchor, original_anchor);
    }

    #[test]
    fn chapter_jump_during_pending_relayout_lands_on_chapter() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        assert_eq!(emu.state.page, 20);
        let original_anchor = emu.places[0].expect("Alice's anchor saved");
        let target_chapter = emu.state.chapter + 1;
        assert!(
            usize::from(target_chapter) < emu.store.as_ref().unwrap().chapters.len(),
            "next chapter must exist"
        );

        // Change typography in Settings.
        go_home(&mut emu, &mut now);
        press(
            &mut emu,
            &mut now,
            &[Button::Next, Button::Next, Button::Confirm, Button::Back],
        );
        assert_eq!(emu.state.view, AppView::Home);

        // Select Continue, scheduling a re-layout and resume.
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.awaiting_resume(0));

        // Before it completes, enter Chapters and select the next chapter.
        now += 100.0;
        emu.input(Button::Confirm, now);
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Chapters);

        now += 100.0;
        emu.input(Button::Next, now);
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(
            emu.state.chapter, target_chapter,
            "jumped to the next chapter"
        );

        settle(&mut emu, now);
        let store = emu.store.as_ref().unwrap();
        let chapter_start_page = u32::from(store.chapters[usize::from(target_chapter)].start_page);
        assert_eq!(
            emu.state.page, chapter_start_page,
            "must land on the chosen chapter start page under the new layout"
        );
        let new_anchor = store.anchor_for_page(chapter_start_page);
        assert_ne!(new_anchor, original_anchor);
        assert_eq!(
            emu.places[0],
            Some(new_anchor),
            "explicit chapter jump must update the saved anchor"
        );
    }

    #[test]
    fn superseded_chapter_jump_preserves_target_and_updates_anchor() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        assert_eq!(emu.state.page, 20);
        let original_anchor = emu.places[0].expect("Alice's anchor saved");
        let target_chapter = emu.state.chapter + 1;
        assert!(
            usize::from(target_chapter) < emu.store.as_ref().unwrap().chapters.len(),
            "next chapter must exist"
        );

        // Change typography in Settings.
        go_home(&mut emu, &mut now);
        press(
            &mut emu,
            &mut now,
            &[Button::Next, Button::Next, Button::Confirm, Button::Back],
        );
        assert_eq!(emu.state.view, AppView::Home);

        // Select Continue, scheduling a re-layout and resume.
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.awaiting_resume(0));

        // Before it completes, enter Chapters and select the next chapter.
        now += 100.0;
        emu.input(Button::Confirm, now);
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Chapters);

        now += 100.0;
        emu.input(Button::Next, now);
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(
            emu.state.chapter, target_chapter,
            "jumped to the next chapter"
        );

        // Before the chapter jump finishes loading, back out to Home.
        // In portrait Reading, Back summons the reading sheet, then exits to Home.
        now += 100.0;
        emu.input(Button::Back, now);
        now += 100.0;
        emu.input(Button::Back, now);
        assert_eq!(emu.state.view, AppView::Home);

        // Select Continue from Home while re-layout and chapter jump are still pending.
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);

        // Settle the simulated loading latency.
        settle(&mut emu, now);
        let store = emu.store.as_ref().unwrap();
        let chapter_start_page = u32::from(store.chapters[usize::from(target_chapter)].start_page);
        assert_eq!(
            emu.state.page, chapter_start_page,
            "must land on the chosen chapter start page under the new layout"
        );
        assert_eq!(emu.state.chapter, target_chapter);
        let new_anchor = store.anchor_for_page(chapter_start_page);
        assert_ne!(new_anchor, original_anchor);
        assert_eq!(
            emu.places[0],
            Some(new_anchor),
            "explicit chapter jump target must be preserved and update the saved anchor"
        );
    }

    #[test]
    fn reloading_after_changing_typography_preserves_anchor() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 30);
        assert_eq!(emu.state.page, 30);
        let original_anchor = emu.places[0].expect("Alice's anchor saved");

        // Return to Home, change font size in Settings, but do not reopen the book.
        go_home(&mut emu, &mut now);
        press(
            &mut emu,
            &mut now,
            &[Button::Next, Button::Next, Button::Confirm, Button::Back],
        );
        assert_eq!(emu.state.view, AppView::Home);

        // Save places and snapshot as index.html does before reload.
        emu.refresh_place_words();
        emu.refresh_snapshot();
        assert_eq!(emu.snapshot[2], 30, "snapshot retains old page number");

        // Reload the browser: restore places then the snapshot.
        let mut reloaded = booted();
        for (index, &word) in emu.place_words.iter().enumerate() {
            reloaded.restore_place(index as u32, word);
        }
        reloaded.restore(emu.snapshot);
        now = settle(&mut reloaded, 9000.0);

        // The original anchor must be preserved, not overwritten by old page 30.
        assert_eq!(
            reloaded.places[0],
            Some(original_anchor),
            "original anchor must be retained after reload"
        );

        // Continuing reading opens at the anchor's page in the new layout.
        press(&mut reloaded, &mut now, &[Button::Confirm]);
        assert_eq!(reloaded.state.view, AppView::Reading);
        let store = reloaded.store.as_ref().unwrap();
        let expected_page = store.page_for_anchor(original_anchor);
        assert_eq!(reloaded.state.page, expected_page);
        assert_eq!(
            reloaded.places[0],
            Some(original_anchor),
            "anchor stands after opening under the new layout"
        );
    }

    #[test]
    fn explicit_chapter_jump_updates_saved_anchor() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 10);
        let original_anchor = emu.places[0].expect("Alice's anchor saved");
        let target_chapter = emu.state.chapter + 1;
        assert!(
            usize::from(target_chapter) < emu.store.as_ref().unwrap().chapters.len(),
            "next chapter must exist"
        );

        // Open Chapters (TOC) and jump to the next chapter. In portrait hold,
        // Confirm first summons the reading sheet, then enters Chapters.
        press(&mut emu, &mut now, &[Button::Confirm, Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Chapters);
        press(&mut emu, &mut now, &[Button::Next, Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(
            emu.state.chapter, target_chapter,
            "jumped to the next chapter"
        );

        let store = emu.store.as_ref().unwrap();
        let chapter_start_page = u32::from(store.chapters[usize::from(target_chapter)].start_page);
        assert_eq!(emu.state.page, chapter_start_page);
        let new_anchor = store.anchor_for_page(chapter_start_page);
        assert_ne!(new_anchor, original_anchor);
        assert_eq!(
            emu.places[0],
            Some(new_anchor),
            "explicit chapter jump must update the saved anchor"
        );
    }

    fn reading_shelf_index(emu: &WebEmulator) -> u16 {
        ReaderSource::from_book_id(emu.state.book_id)
            .sd_index()
            .expect("reading a shelf book")
    }

    /// Waking is a boot on the device, so a sheet left up and the folder the
    /// Library was in do not survive it.
    #[test]
    fn waking_drops_a_sheet_and_the_folder_the_library_was_in() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.input(Button::Back, 3000.0);
        emu.input(Button::Previous, 3100.0);
        emu.input(Button::Confirm, 3200.0);
        assert_eq!(emu.library_path, "Science Fiction");
        emu.input(Button::PagePrevious, 3300.0);
        assert!(matches!(emu.state.library_menu, LibraryMenu::Sheet { .. }));

        emu.input(Button::Power, 3400.0);
        emu.input(Button::Power, 3500.0);
        assert_eq!(emu.state.view, AppView::Home);
        assert_eq!(emu.state.library_menu, LibraryMenu::None);
        assert_eq!(emu.library_path, "");
        assert_eq!((emu.state.library_depth, emu.state.library_count), (0, 5));

        // Into the Library: the root, no sheet, and OK picks a row rather
        // than confirming a cache clear.
        emu.input(Button::Back, 3600.0);
        assert_eq!(emu.state.view, AppView::Library);
        assert_eq!(emu.state.library_menu, LibraryMenu::None);
        assert_eq!(emu.state.selection, 0);
        emu.input(Button::Confirm, 3700.0);
        assert_eq!(emu.state.view, AppView::Reading);
    }

    /// The portrait reading key sheet, likewise: Reading reopens on the page,
    /// not on a sheet whose labels the next press would act on.
    #[test]
    fn waking_drops_the_reading_key_sheet() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.input(Button::Confirm, 3000.0);
        assert_eq!(emu.state.view, AppView::Reading);
        emu.input(Button::Confirm, 3100.0);
        assert!(
            emu.state.reading_overlay.is_bezel_sheet(),
            "portrait Confirm raises the key sheet"
        );

        emu.input(Button::Power, 3200.0);
        emu.input(Button::Power, 3300.0);
        emu.input(Button::Confirm, 3400.0);
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.state.reading_overlay.is_none());
    }

    /// A pick keeps the last book's store until the new body arrives. The
    /// key sheet raised in that gap names no chapter, and once the book
    /// has loaded it names the new book's own.
    #[test]
    fn the_key_sheet_does_not_name_the_last_books_chapter_while_a_pick_loads() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        let title = |emu: &WebEmulator| {
            let request = emu.state.render_request(RenderKind::Page);
            WebEmulator::sd_chapter_title(emu.store.as_ref(), emu.store_book, request).to_string()
        };
        press(&mut emu, &mut now, &[Button::Confirm]);
        let alice = reading_shelf_index(&emu);
        let alice_title = title(&emu);
        assert!(!alice_title.is_empty(), "the open book names its chapter");

        // Pick another book and raise the sheet before its body arrives.
        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Back]);
        assert_eq!(emu.state.view, AppView::Library);
        while usize::from(emu.state.selection) > CAROL_ROW {
            press(&mut emu, &mut now, &[Button::Previous]);
        }
        emu.input(Button::Confirm, now + 100.0);
        emu.input(Button::Confirm, now + 200.0);
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.state.reading_overlay.is_bezel_sheet());
        assert_ne!(reading_shelf_index(&emu), alice, "the pick is another book");
        assert_eq!(emu.store_book, Some(alice), "whose body has not arrived");
        assert_eq!(title(&emu), "");

        settle(&mut emu, now + 200.0);
        assert_ne!(emu.store_book, Some(alice));
        assert_ne!(title(&emu), alice_title);
        assert!(
            !title(&emu).is_empty(),
            "the loaded book names its own chapter"
        );
    }

    /// A Wi-Fi session does not survive a sleep either: the wake shows the
    /// connect offer, and the old session's queued steps do not play out on
    /// a Wireless screen nobody started a session from.
    #[test]
    fn waking_drops_the_wireless_session() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.input(Button::Previous, 3000.0);
        assert_eq!(emu.state.view, AppView::Wireless);
        emu.input(Button::Confirm, 3100.0);
        assert_eq!(emu.state.sync_status, SyncStatus::Starting);
        emu.tick(3700.0);
        assert_eq!(emu.state.sync_status, SyncStatus::Connecting);

        emu.input(Button::Power, 3800.0);
        emu.tick(4800.0);
        emu.input(Button::Power, 4900.0);
        assert_eq!(emu.state.sync_status, SyncStatus::Idle, "a boot's status");

        emu.input(Button::Previous, 5000.0);
        assert_eq!(emu.state.view, AppView::Wireless);
        emu.tick(9000.0);
        assert_eq!(
            emu.state.sync_status,
            SyncStatus::Idle,
            "no step of the old session lands on the new screen"
        );
    }

    #[test]
    fn the_hotspot_shows_its_join_code_and_then_the_shelf() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.input(Button::Previous, 3000.0);
        emu.input(Button::Next, 3100.0);
        assert_eq!(emu.state.sync_status, SyncStatus::StartingHotspot);
        emu.tick(4100.0);
        assert!(matches!(emu.state.sync_status, SyncStatus::HotspotUp(..)));
        emu.tick(10_200.0);
        assert!(matches!(emu.state.sync_status, SyncStatus::Serving(..)));
    }

    #[test]
    fn library_actions_sheet_settles_a_cache_clear() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.input(Button::Back, 3000.0);
        emu.input(Button::PagePrevious, 3100.0);
        assert_eq!(
            emu.state.library_menu,
            app_core::LibraryMenu::Sheet {
                row: app_core::BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            },
            "every shelf row is a book, so each opens the sheet on Book details"
        );
        emu.input(Button::Confirm, 3150.0);
        assert_eq!(emu.state.library_menu, app_core::LibraryMenu::Details);
        emu.input(Button::Back, 3180.0);
        assert_eq!(emu.state.library_menu, app_core::LibraryMenu::None);

        emu.input(Button::PagePrevious, 3200.0);
        emu.input(Button::Previous, 3220.0);
        assert_eq!(
            emu.state.library_menu,
            app_core::LibraryMenu::Sheet { row: 0 }
        );
        emu.input(Button::Confirm, 3250.0);
        assert!(matches!(
            emu.state.library_menu,
            app_core::LibraryMenu::Done { ok: true, .. }
        ));
    }

    #[test]
    fn web_client_to_logical_inverts_css_rotations_and_blit_flip() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for orientation in [
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
        ] {
            let frame = ui::app_render::fb_frame(orientation);
            let fw = frame.width();
            let fh = frame.height();
            for &(lx, ly) in &[
                (0usize, 0usize),
                (25, 41),
                (fw / 2, fh / 2),
                (fw - 1, fh - 1),
            ] {
                let mut emu = WebEmulator::boot();
                emu.fb.set_frame(frame);
                emu.fb.clear(true);
                emu.fb.set_pixel(lx, ly, false);
                emu.blit();

                let mut found = None;
                for cy in 0..HEIGHT {
                    for cx in 0..WIDTH {
                        let offset = (cy * WIDTH + cx) * 4;
                        if emu.rgba[offset] == INK[0] {
                            found = Some((cx, cy));
                        }
                    }
                }
                let (cx, cy) = found.expect("one ink pixel in rgba");
                let cx_n = (cx as f32 + 0.5) / WIDTH as f32;
                let cy_n = (cy as f32 + 0.5) / HEIGHT as f32;
                let (u, v) = match orientation {
                    DisplayOrientation::LandscapeButtonsBottom => (cx_n, cy_n),
                    DisplayOrientation::LandscapeButtonsTop => (1.0 - cx_n, 1.0 - cy_n),
                    DisplayOrientation::PortraitButtonsLeft
                    | DisplayOrientation::PortraitButtonsRight => (cy_n, 1.0 - cx_n),
                };
                assert_eq!(
                    web_client_to_logical(u, v, orientation),
                    Some(TouchPoint::new(lx as u16, ly as u16)),
                    "orientation {orientation:?} ({lx}, {ly})"
                );
            }
        }
    }

    #[test]
    fn web_touch_ignores_cold_and_warm_pending_opens() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;
        // Boot has Alice resident; selecting Carol is a cold open the first
        // time and a warm resume when selecting the same book again.
        for warm in [false, true] {
            go_home(&mut emu, &mut now);
            press(&mut emu, &mut now, &[Button::Back]);
            assert_eq!(emu.state.view, AppView::Library);
            while emu.state.selection > 0 {
                press(&mut emu, &mut now, &[Button::Previous]);
            }
            now += 100.0;
            emu.input(Button::Confirm, now);
            assert_eq!(emu.state.view, AppView::Reading);
            assert!(emu.touch_open_pending());
            assert_eq!(emu.store_ready_for(reading_shelf_index(&emu)), warm);

            let before = emu.state;
            let seq = emu.frame_seq;
            emu.touch_down(360, 300, now + 10.0);
            emu.touch_move(220, 300, now + 20.0);
            emu.touch_up(220, 300, now + 30.0);
            assert_eq!(emu.state, before);
            assert_eq!(emu.frame_seq, seq);
            assert_eq!(emu.touch.phase(), app_core::touch::RecognizerPhase::Idle);

            // A press on the loading plate cannot act on the settled page
            // even if its release comes after the book finishes opening.
            emu.touch_down(360, 300, now + 40.0);
            now = settle(&mut emu, now + 40.0);
            assert!(!emu.touch_open_pending());
            let page = emu.state.page;
            emu.touch_up(220, 300, now + 10.0);
            assert_eq!(emu.state.page, page);
            emu.touch_down(360, 300, now + 20.0);
            emu.touch_up(220, 300, now + 40.0);
            assert_eq!(emu.state.page, page + 1);
            now = settle(&mut emu, now + 40.0);
        }
    }

    #[test]
    fn pr416_web_repaint_cancels_touch_even_when_the_target_does_not_move() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        assert_eq!(emu.state.view, AppView::Home);
        let (x, y) = (100, (FbFrame::Portrait.height() - 40) as u32);

        emu.touch_down(x, y, 3_000.0);
        assert!(emu.touch.is_active());
        let home_frame = emu.frame_seq;
        emu.render(RenderKind::Page);
        assert_ne!(emu.frame_seq, home_frame);
        assert!(!emu.touch.is_active());

        let home = emu.state;
        emu.touch_up(x, y, 3_040.0);
        assert_eq!(emu.state, home);

        // The same target still opens Library on a fresh contact.
        emu.touch_down(x, y, 3_100.0);
        emu.touch_up(x, y, 3_140.0);
        assert_eq!(emu.state.view, AppView::Library);
    }

    #[test]
    fn web_touch_tap_swipe_hold_and_cancel() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;

        // Tap portrait bottom slot 0 (Library).
        let slot0_y = (FbFrame::Portrait.height() - 40) as u32;
        emu.touch_down(100, slot0_y, now);
        emu.touch_up(100, slot0_y, now + 40.0);
        assert_eq!(emu.state.view, AppView::Library);

        // Cancel suppresses tap without breaking subsequent contacts.
        emu.touch_down(100, slot0_y, now + 100.0);
        emu.touch_cancel(now + 120.0);
        assert_eq!(emu.state.view, AppView::Library);
        assert_eq!(emu.touch.phase(), app_core::touch::RecognizerPhase::Idle);

        // Tap row 0 in Library to open A Christmas Carol.
        emu.touch_down(220, 118, now + 200.0);
        emu.touch_up(220, 118, now + 240.0);
        assert_eq!(emu.state.view, AppView::Reading);
        now = settle(&mut emu, now + 240.0);

        // Swipe left turns forward one page.
        emu.touch_down(360, 300, now + 50.0);
        emu.touch_move(220, 300, now + 70.0);
        emu.touch_up(220, 300, now + 90.0);
        assert_eq!(emu.state.page, 1);

        // Stationary hold with a target rect fires LongPress on tick() and consumes release.
        let target = display::Rect::new(100, 100, 200, 200);
        assert_eq!(
            emu.touch.down(
                TouchPoint::new(150, 150),
                now_ms_u32(now + 200.0),
                emu.frame_seq,
                emu.fb.frame_width() as u16,
                Some(target),
            ),
            None
        );
        emu.tick(now + 700.0);
        assert!(matches!(
            emu.last_gesture,
            Some(GestureEvent::LongPress { .. })
        ));
        assert_eq!(
            emu.touch.phase(),
            app_core::touch::RecognizerPhase::Consumed
        );
        emu.touch_up(150, 150, now + 750.0);
        assert_eq!(emu.state.page, 1);
        assert_eq!(emu.touch.phase(), app_core::touch::RecognizerPhase::Idle);

        // Orientation/frame change cancels an active contact before lift,
        // suppressing stale swipe/tap while accepting the next clean contact.
        emu.touch_down(100, 300, now + 800.0);
        assert_eq!(
            emu.touch.phase(),
            app_core::touch::RecognizerPhase::Tracking
        );
        emu.state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        emu.render(RenderKind::Page);
        assert_eq!(emu.touch.phase(), app_core::touch::RecognizerPhase::Stale);
        emu.touch_up(500, 100, now + 840.0);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.page, 1);
        assert_eq!(emu.touch.phase(), app_core::touch::RecognizerPhase::Idle);

        // Terminal DOM cancel (`touch_cancel` with no matching `touch_up`)
        // leaves the recognizer Idle so the very next tap emits cleanly.
        let mut emu2 = booted();
        emu2.touch_down(100, slot0_y, 3100.0);
        emu2.touch_cancel(3110.0);
        assert_eq!(emu2.state.view, AppView::Home);
        assert_eq!(emu2.touch.phase(), app_core::touch::RecognizerPhase::Idle);
        emu2.touch_down(100, slot0_y, 3120.0);
        emu2.touch_up(100, slot0_y, 3160.0);
        assert_eq!(emu2.state.view, AppView::Library);
        assert!(matches!(emu2.last_gesture, Some(GestureEvent::Tap { .. })));
    }

    #[test]
    fn x4_canvas_to_logical_handles_all_orientations_clamping_and_invalid_inputs() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for (raw_orientation, orientation) in [
            (0u32, DisplayOrientation::LandscapeButtonsBottom),
            (1u32, DisplayOrientation::LandscapeButtonsTop),
            (2u32, DisplayOrientation::PortraitButtonsLeft),
            (3u32, DisplayOrientation::PortraitButtonsRight),
        ] {
            let expected =
                web_client_to_logical(0.25, 0.75, orientation).expect("valid normalized point");
            let packed = x4_canvas_to_logical(0.25, 0.75, raw_orientation, 0);
            assert_ne!(packed, u32::MAX);
            assert_eq!(
                TouchPoint::new((packed >> 16) as u16, (packed & 0xFFFF) as u16),
                expected
            );
        }

        // Unclamped rejects outside [0, 1), while clamped saturates inside bounds.
        assert_eq!(x4_canvas_to_logical(-0.1, 0.5, 0, 0), u32::MAX);
        assert_eq!(x4_canvas_to_logical(1.0, 0.5, 0, 0), u32::MAX);
        let clamped_neg = x4_canvas_to_logical(-0.1, 0.5, 0, 1);
        assert_ne!(clamped_neg, u32::MAX);
        assert_eq!(
            TouchPoint::new((clamped_neg >> 16) as u16, (clamped_neg & 0xFFFF) as u16),
            web_client_to_logical(0.0, 0.5, DisplayOrientation::LandscapeButtonsBottom).unwrap()
        );
        let clamped_high = x4_canvas_to_logical(1.2, 0.5, 0, 1);
        assert_ne!(clamped_high, u32::MAX);
        assert_eq!(
            TouchPoint::new((clamped_high >> 16) as u16, (clamped_high & 0xFFFF) as u16),
            web_client_to_logical(0.999_999, 0.5, DisplayOrientation::LandscapeButtonsBottom)
                .unwrap()
        );
        // Invalid orientation or NaN rejected regardless of clamp.
        assert_eq!(x4_canvas_to_logical(0.5, 0.5, 4, 1), u32::MAX);
        assert_eq!(x4_canvas_to_logical(f32::NAN, 0.5, 0, 1), u32::MAX);
    }

    #[test]
    fn undrawn_chapter_row_tap_during_cold_open_is_ignored() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        // Ensure shelf book 5 has no resident body yet so entering Contents
        // renders "no chapters found" with 0 drawn rows.
        {
            let mut texts = BOOK_TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
            texts[5] = None;
        }
        let mut emu = WebEmulator::boot();
        emu.restore_active_book(app_core::ReaderSource::sd(5).book_id(), 0, 0);
        emu.input(Button::Confirm, 100.0);
        emu.input(Button::Confirm, 120.0);
        emu.input(Button::Confirm, 140.0);
        assert_eq!(emu.state.view, AppView::Chapters);
        assert!(emu
            .displayed_hit_map
            .targets()
            .iter()
            .all(|t| !matches!(t.tap, Some(UiAction::ListRow { .. }))));

        emu.touch_down(220, 118, 200.0);
        emu.touch_up(220, 118, 240.0);
        assert_eq!(emu.state.view, AppView::Chapters);
        assert_eq!(emu.state.chapter, 0);
    }

    #[test]
    fn web_touch_chapter_jump_updates_page_and_saved_anchor() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;

        // Open Alice (book 0) and advance several pages so a non-zero place is saved.
        press(&mut emu, &mut now, &[Button::Confirm]);
        turn_pages(&mut emu, &mut now, 20);
        assert_eq!(emu.state.page, 20);
        let original_anchor = emu.places[0].expect("Alice's anchor saved");

        // Warm-reopen Alice from Library while Alice's store/TOC stays resident
        // (`FinishOpen { resume: true }` pending), then open Contents and tap
        // drawn chapter row 1 (Chapter 2) before FinishOpen settles.
        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Back]);
        assert_eq!(emu.state.view, AppView::Library);
        for _ in 0..ALICE_ROW {
            press(&mut emu, &mut now, &[Button::Next]);
        }
        now += 100.0;
        emu.input(Button::Confirm, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.store_ready_for(0));
        assert!(emu.awaiting_resume(0));

        emu.input(Button::Confirm, now + 20.0);
        emu.input(Button::Confirm, now + 40.0);
        assert_eq!(emu.state.view, AppView::Chapters);
        assert!(
            emu.displayed_hit_map
                .targets()
                .iter()
                .filter(|t| matches!(t.tap, Some(UiAction::ListRow { .. })))
                .count()
                > 1
        );
        assert!(emu.awaiting_resume(0));

        // The resident TOC must publish matching reducer metadata without
        // settling the pending resume or modifying the saved place.
        let store = emu.store.as_ref().unwrap();
        assert_eq!(
            usize::from(emu.state.sd_chapter_count),
            store.chapters.len()
        );
        assert_eq!(emu.state.sd_chapter_pages[1], store.chapters[1].start_page);
        assert_eq!(emu.places[0], Some(original_anchor));

        // Tap a nonzero displayed row before FinishOpen settles; this must
        // supersede the resume with an explicit chapter jump.
        emu.touch_down(220, 154, now + 60.0);
        emu.touch_up(220, 154, now + 80.0);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.chapter, 1);
        assert!(!emu.awaiting_resume(0));
        assert_eq!(emu.pending_chapter(0), Some(1));
        assert_eq!(emu.places[0], Some(original_anchor));

        now = settle(&mut emu, now + 80.0);
        let chapter_1_anchor = {
            let store = emu.store.as_ref().unwrap();
            let chapter_1_start_page = u32::from(store.chapters[1].start_page);
            assert_eq!(emu.state.page, chapter_1_start_page);
            let anchor = store.anchor_for_page(chapter_1_start_page);
            assert_eq!(emu.places[0], Some(anchor));
            anchor
        };

        // Once settled with the full TOC loaded, tapping another drawn chapter
        // row (row 2, `118 + 2 * TOC_ROW_STEP = 190`) moves both page and saved
        // anchor to Chapter 3.
        press(&mut emu, &mut now, &[Button::Confirm, Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Chapters);
        assert!(
            emu.displayed_hit_map
                .targets()
                .iter()
                .filter(|t| matches!(t.tap, Some(UiAction::ListRow { .. })))
                .count()
                > 2
        );
        emu.touch_down(220, 190, now + 20.0);
        emu.touch_up(220, 190, now + 40.0);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.chapter, 2);

        settle(&mut emu, now + 40.0);
        let store = emu.store.as_ref().unwrap();
        let chapter_2_start_page = u32::from(store.chapters[2].start_page);
        assert_eq!(emu.state.page, chapter_2_start_page);
        let chapter_2_anchor = store.anchor_for_page(chapter_2_start_page);
        assert_ne!(chapter_2_anchor, chapter_1_anchor);
        assert_eq!(emu.places[0], Some(chapter_2_anchor));

        // Wireless idle-connecting leaves whitespace and inactive slots unmapped.
        go_home(&mut emu, &mut now);
        press(&mut emu, &mut now, &[Button::Previous]);
        assert_eq!(emu.state.view, AppView::Wireless);
        let wifi_before = emu.state;
        emu.touch_down(240, 300, now + 20.0);
        emu.touch_up(240, 300, now + 40.0);
        assert_eq!(emu.state, wifi_before);

        // LandscapeButtonsTop + PagesLeft: touch swipes and mirrored rail taps do not double-swap.
        go_home(&mut emu, &mut now);
        emu.state.orientation = DisplayOrientation::LandscapeButtonsTop;
        emu.state.front_buttons = app_core::FrontButtons::PagesLeft;
        emu.render(RenderKind::Page);
        // Enter Reading in LandscapeButtonsTop + PagesLeft via Home rail slot 1 (Home skips PagesLeft swap).
        let slot1_y = ((200 * HEIGHT) / 480) as u32 + 8;
        emu.touch_down(700, slot1_y, now + 20.0);
        emu.touch_up(700, slot1_y, now + 40.0);
        assert_eq!(emu.state.view, AppView::Reading);
        now = settle(&mut emu, now + 40.0);
        let start_page = emu.state.page;
        // Swiping Left must turn forward (`Next`) without being double-swapped/inverted.
        emu.touch_down(500, 200, now + 20.0);
        emu.touch_move(300, 200, now + 40.0);
        emu.touch_up(300, 200, now + 60.0);
        assert_eq!(emu.state.page, start_page + 1);
    }

    fn tap_target(emu: &mut WebEmulator, now: &mut f64, action: UiAction) {
        let rect = emu
            .displayed_hit_map
            .targets()
            .iter()
            .find(|t| t.tap == Some(action))
            .unwrap_or_else(|| panic!("missing web target {action:?} in {:?}", emu.state.view))
            .bounds;
        let x = u32::from(rect.x + rect.w / 2);
        let y = u32::from(rect.y + rect.h / 2);
        emu.touch_down(x, y, *now);
        *now += 40.0;
        emu.touch_up(x, y, *now);
        *now += 60.0;
    }

    fn tap_setting_target(
        emu: &mut WebEmulator,
        now: &mut f64,
        key: app_core::SettingKey,
        value: app_core::SettingValue,
    ) {
        let rect = emu
            .displayed_hit_map
            .targets()
            .iter()
            .find(|t| t.tap == Some(UiAction::SetSetting { key, value }))
            .unwrap_or_else(|| panic!("missing web setting {key:?} = {value:?}"))
            .bounds;
        let x = u32::from(rect.x + rect.w / 2);
        let y = u32::from(rect.y + rect.h / 2);
        emu.touch_down(x, y, *now);
        *now += 40.0;
        emu.touch_up(x, y, *now);
        *now += 60.0;
    }

    #[test]
    fn web_touch_first_shell_reading_relayout_wake_and_refresh_discipline() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = WebEmulator::boot_with_options(app_core::UiInputModel::TouchFirst, true);
        let mut now = 3_000.0;
        now = settle(&mut emu, now);
        assert_eq!(emu.state.input_model, app_core::UiInputModel::TouchFirst);
        assert_eq!(emu.state.view, AppView::Home);

        // Ignored bezel key and whitespace owe 0 refreshes.
        let r0 = emu.refresh_count;
        emu.input(Button::Confirm, now);
        emu.touch_down(12, 420, now + 20.0);
        emu.touch_up(12, 420, now + 60.0);
        now += 100.0;
        assert_eq!(emu.refresh_count, r0);

        // Library row tap opens root row 0, page turns save anchor.
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Library));
        assert_eq!(emu.state.view, AppView::Library);
        tap_target(
            &mut emu,
            &mut now,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        assert_eq!(emu.state.view, AppView::Reading);
        let shelf_idx = usize::from(reading_shelf_index(&emu));
        now = settle(&mut emu, now);
        assert_eq!(emu.state.page, 0);

        // Turn forward via right zone tap and horizontal swipe.
        tap_target(&mut emu, &mut now, UiAction::PageNext);
        assert_eq!(emu.state.page, 1);
        emu.touch_down(360, 300, now);
        emu.touch_move(200, 300, now + 20.0);
        emu.touch_up(200, 300, now + 40.0);
        now += 80.0;
        assert_eq!(emu.state.page, 2);

        // A model switch while a settled hub is visible must clear it,
        // not leave an invisible sheet that consumes the next bezel Back.
        let settled_page = emu.state.page;
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        emu.set_input_model(app_core::UiInputModel::BezelKeys);
        assert!(emu.state.reading_overlay.is_none());
        emu.input(Button::Back, now);
        now += 100.0;
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.state.reading_overlay.is_bezel_sheet());
        emu.set_input_model(app_core::UiInputModel::TouchFirst);
        assert!(emu.state.reading_overlay.is_none());
        assert_eq!(emu.state.page, settled_page);

        // Center zone tap opens TouchHub -> navigate to Contents -> jump to chapter 1.
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        assert!(emu.state.reading_overlay.is_touch_hub());
        assert_eq!(emu.displayed_hit_map.len(), 15);
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Chapters));
        assert_eq!(emu.state.view, AppView::Chapters);
        assert!(emu.displayed_hit_map.targets().iter().any(|t| matches!(
            t.tap,
            Some(UiAction::ListRow {
                view: AppView::Chapters,
                toggle_expand: false,
                ..
            })
        )));
        let settled = emu.state;
        let settled_anchor = emu.places[shelf_idx];
        let r_contents = emu.refresh_count;
        let chapter_row = UiAction::ListRow {
            view: AppView::Chapters,
            row: 1,
            toggle_expand: false,
        };
        tap_target(&mut emu, &mut now, chapter_row);
        assert!(emu.touch_jump_pending.is_some());
        assert_eq!(emu.refresh_count, r_contents);
        emu.refresh_snapshot();
        assert_eq!(emu.snapshot[1], u32::from(settled.chapter));
        assert_eq!(emu.snapshot[2], settled.page);
        emu.input(Button::Power, now);
        now = settle(&mut emu, now);
        assert!(emu.sleeping);
        assert!(emu.touch_jump_pending.is_none());
        assert_eq!(emu.places[shelf_idx], settled_anchor);
        emu.input(Button::Power, now);
        now += 100.0;
        assert_eq!(emu.state.view, AppView::Home);
        assert_eq!(emu.state.page, settled.page);
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
        now = settle(&mut emu, now);
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Chapters));
        tap_target(&mut emu, &mut now, chapter_row);
        assert_eq!(emu.state.view, AppView::Reading);
        now = settle(&mut emu, now);
        let ch1_page = u32::from(emu.store.as_ref().unwrap().chapters[1].start_page);
        assert_eq!(emu.state.page, ch1_page);
        let ch1_anchor = emu.places[shelf_idx].expect("saved chapter 1 anchor");

        // HomeTap goes Home, then open Settings -> change font size & orientation -> Continue re-anchors.
        emu.home_tap(now);
        assert_eq!(emu.state.view, AppView::Home);
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Settings));
        tap_setting_target(
            &mut emu,
            &mut now,
            app_core::SettingKey::FontSize,
            app_core::SettingValue::FontSize(display::font::FontSize::Large),
        );
        tap_setting_target(
            &mut emu,
            &mut now,
            app_core::SettingKey::Orientation,
            app_core::SettingValue::Orientation(DisplayOrientation::LandscapeButtonsBottom),
        );
        tap_target(&mut emu, &mut now, UiAction::Back);
        assert_eq!(emu.state.view, AppView::Home);
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
        now = settle(&mut emu, now);
        assert_eq!(emu.places[shelf_idx], Some(ch1_anchor));
        assert_eq!(
            emu.state.orientation,
            DisplayOrientation::LandscapeButtonsBottom
        );

        // Landscape TouchHub opens on center tap; physical PageNext dismisses AND turns 1 page.
        let p_before = emu.state.page;
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        assert!(emu.state.reading_overlay.is_touch_hub());
        assert_eq!(emu.displayed_hit_map.len(), 15);
        emu.input(Button::PageNext, now);
        now += 80.0;
        assert!(emu.state.reading_overlay.is_none());
        assert_eq!(emu.state.page, p_before + 1);

        // Hub-origin ChapterPrev / ChapterNext holds pre-jump render until FinishOpen settles.
        let ch_before = emu.state.chapter;
        assert!(ch_before >= 1);
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        let r_before_jump = emu.refresh_count;
        tap_target(&mut emu, &mut now, UiAction::ChapterPrev);
        // Host property toggles during the hub-jump settle window must not flush an interim frame.
        emu.set_frontlight_available(false);
        assert_eq!(
            emu.refresh_count, r_before_jump,
            "SD hub JumpChapter must hold pre-jump dismissal render until FinishOpen settles"
        );
        now = settle(&mut emu, now);
        emu.set_frontlight_available(true);
        assert_eq!(emu.refresh_count, r_before_jump + 2);
        assert_eq!(emu.state.chapter, ch_before - 1);
        assert!(emu.state.reading_overlay.is_none());

        // Restoring the same warm book while a TouchHub jump FinishOpen is queued must retire it.
        emu.input(Button::PageNext, now);
        now += 80.0;
        let restored_book = emu.state.book_id;
        let restored_chapter = emu.state.chapter;
        let restored_page = emu.state.page;
        emu.refresh_snapshot();
        let saved_snap = emu.snapshot;
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_target(&mut emu, &mut now, UiAction::ChapterNext);
        assert!(emu.touch_open_pending());
        emu.wanted_book = Some(5);
        emu.restore(saved_snap);
        assert!(!emu.touch_open_pending());
        assert_eq!(emu.wanted_book, None);
        now = settle(&mut emu, now);
        assert_eq!(emu.state.book_id, restored_book);
        assert_eq!(emu.state.chapter, restored_chapter);
        assert_eq!(emu.state.page, restored_page);

        // Reopen TouchHub -> Aa is active on usable SD page -> header swallow keeps hub open ->
        // a pull up from a light track is no slide and no swipe -> Close dismisses cleanly.
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        assert_eq!(emu.displayed_hit_map.len(), 15);
        assert!(emu.displayed_hit_map.targets().iter().any(|t| {
            t.tap
                == Some(UiAction::OpenReadingOverlay(
                    app_core::ReadingOverlay::TouchTypeSheet,
                ))
        }));
        let swallow = emu
            .displayed_hit_map
            .targets()
            .iter()
            .find(|t| t.tap.is_none() && t.long_press.is_none())
            .expect("swallow target in TouchHub")
            .bounds;
        let r_swallow = emu.refresh_count;
        let sx = u32::from(swallow.x + swallow.w / 2);
        let sy = u32::from(swallow.y + swallow.h / 2);
        emu.touch_down(sx, sy, now);
        emu.touch_up(sx, sy, now + 30.0);
        now += 60.0;
        assert!(emu.state.reading_overlay.is_touch_hub());
        assert_eq!(emu.refresh_count, r_swallow);
        let track = emu.displayed_hit_map.light_tracks().brightness;
        let hx = u32::from(track.x + track.w / 2);
        let hy = u32::from(track.y + track.h / 2);
        let b_before = emu.state.frontlight_brightness;
        let p_hint = emu.state.page;
        emu.touch_down(hx, hy, now);
        emu.touch_move(hx, hy.saturating_sub(60), now + 20.0);
        emu.touch_up(hx, hy.saturating_sub(60), now + 40.0);
        now += 60.0;
        assert!(emu.state.reading_overlay.is_touch_hub());
        assert_eq!(emu.refresh_count, r_swallow);
        assert_eq!(emu.state.frontlight_brightness, b_before);
        assert_eq!(emu.state.page, p_hint);
        emu.set_frontlight_available(false);
        assert_eq!(emu.displayed_hit_map.len(), 9);
        emu.set_frontlight_available(true);
        assert_eq!(emu.displayed_hit_map.len(), 15);
        tap_target(&mut emu, &mut now, UiAction::DismissReadingOverlay);
        assert!(emu.state.reading_overlay.is_none());

        // Sleep + wake cancels any queued TouchHub jump and preserves TouchFirst and frontlight_available.
        let pre_sleep_page = emu.state.page;
        let pre_sleep_chapter = emu.state.chapter;
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_target(&mut emu, &mut now, UiAction::ChapterNext);
        assert!(emu.touch_open_pending());
        emu.refresh_snapshot();
        assert_eq!(emu.snapshot[1], u32::from(pre_sleep_chapter));
        assert_eq!(emu.snapshot[2], pre_sleep_page);
        emu.set_input_model(app_core::UiInputModel::BezelKeys);
        let optimistic = emu.state;
        emu.input(Button::PageNext, now);
        assert_eq!(emu.state, optimistic);
        emu.set_input_model(app_core::UiInputModel::TouchFirst);
        assert!(!emu.ops.is_empty());
        emu.input(Button::Power, now);
        assert!(emu.sleeping);
        assert!(!emu.touch_open_pending());
        assert!(emu.ops.is_empty());
        let r_asleep = emu.refresh_count;
        now = settle(&mut emu, now);
        assert_eq!(emu.refresh_count, r_asleep);
        assert_eq!(emu.state.page, pre_sleep_page);
        assert_eq!(emu.state.chapter, pre_sleep_chapter);
        let saved_page = emu
            .store
            .as_ref()
            .unwrap()
            .page_for_anchor(emu.places[shelf_idx].expect("saved place preserved"));
        assert_eq!(saved_page, pre_sleep_page);
        assert_eq!(pre_sleep_chapter, 0);
        emu.input(Button::Power, now + 100.0);
        assert!(!emu.sleeping);
        assert_eq!(emu.state.input_model, app_core::UiInputModel::TouchFirst);
        assert!(emu.state.frontlight_available);
        assert_eq!(emu.state.view, AppView::Home);
        let r_wake = emu.refresh_count;
        let _ = settle(&mut emu, now + 100.0);
        assert_eq!(emu.refresh_count, r_wake);

        // Direct ABI export smoke checks (`x4_set_input_model`, `x4_home_tap`).
        x4_boot();
        x4_set_input_model(1);
        x4_set_frontlight_available(1);
        with_emulator(|emu| {
            assert_eq!(emu.state.input_model, app_core::UiInputModel::TouchFirst);
            assert!(emu.state.frontlight_available);
        });
        x4_home_tap(5_000.0);
        with_emulator(|emu| assert_eq!(emu.state.view, AppView::Home));
    }

    /// The hub's light rows on the web: a drag moves the light with no
    /// refresh until the lift, a tap sets the value, and plus steps it.
    #[test]
    fn web_touch_hub_light_tracks_drag_tap_and_step() {
        use app_core::touch::{light_track_level, light_track_permille};

        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::PortraitButtonsRight,
            DisplayOrientation::LandscapeButtonsTop,
        ] {
            let mut emu = WebEmulator::boot_with_options(app_core::UiInputModel::TouchFirst, true);
            let mut now = 1_000.0;
            emu.state.orientation = orientation;
            emu.render(RenderKind::Page);
            tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
            now = settle(&mut emu, now);
            tap_target(
                &mut emu,
                &mut now,
                UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
            );
            now = settle(&mut emu, now);
            assert!(emu.state.reading_overlay.is_touch_hub());
            assert_eq!(emu.displayed_hit_map.len(), 15);
            let tracks = emu.displayed_hit_map.light_tracks();
            let level_at = |track: app_core::touch::Rect, x: u32| {
                light_track_level(light_track_permille(track, x as u16))
            };
            let page = emu.state.page;
            let warmth = emu.state.frontlight_warmth;

            // A drag: the light follows and the hub redraws its knob under
            // the finger, on the same frame. The lift owes one save and no
            // further refresh, the value being drawn already.
            let track = tracks.brightness;
            let cy = u32::from(track.y + track.h / 2);
            let x0 = u32::from(track.x + track.w / 4);
            let x1 = u32::from(track.x + (track.w * 3) / 4);
            let (r0, pwm0, save0) = (
                emu.refresh_count,
                emu.frontlight_pwm_count,
                emu.frontlight_save_count,
            );
            let (frame, presented) = (emu.frame_seq, emu.present_seq);
            emu.touch_down(x0, cy, now);
            emu.touch_move(x1, cy, now + 20.0);
            let level = level_at(track, x1);
            assert_eq!(emu.state.frontlight_brightness, level);
            assert_eq!(emu.frontlight_pwm_count, pwm0 + 1);
            assert_eq!(emu.refresh_count, r0 + 1);
            assert_eq!(emu.last_refresh, RefreshMode::Fast as u32 + 1);
            assert_eq!(emu.frame_seq, frame, "the drag keeps its frame");
            assert_ne!(emu.present_seq, presented, "the page draws the knob");
            assert!(emu.touch.is_active() && emu.edge_slide.track_active());
            pump(&mut emu, now + 40.0);
            assert_eq!(emu.refresh_count, r0 + 1);
            assert_eq!(emu.frontlight_save_count, save0);
            emu.touch_up(x1, cy, now + 60.0);
            now = settle(&mut emu, now + 60.0);
            assert_eq!(emu.refresh_count, r0 + 1);
            assert_eq!(emu.frontlight_save_count, save0 + 1);
            assert_eq!(emu.last_frontlight_save, Some((level, warmth)));
            assert!(emu.state.reading_overlay.is_touch_hub());
            assert_eq!(emu.state.page, page);
            assert_eq!(emu.displayed_hit_map.light_tracks(), tracks);

            // A tap on the warmth track sets the value under it.
            let track = tracks.warmth;
            let (x, y) = (
                u32::from(track.x + track.w / 5),
                u32::from(track.y + track.h / 2),
            );
            emu.touch_down(x, y, now);
            emu.touch_up(x, y, now + 40.0);
            now = settle(&mut emu, now + 40.0);
            assert_eq!(emu.state.frontlight_warmth, level_at(track, x));
            assert_eq!(emu.refresh_count, r0 + 2);
            assert_eq!(emu.frontlight_save_count, save0 + 2);

            // Plus moves to the next step up from wherever the drag left the
            // light, and its value is drawn after the quiet window.
            tap_target(
                &mut emu,
                &mut now,
                UiAction::StepFrontlight {
                    warmth: false,
                    up: true,
                },
            );
            assert_eq!(
                emu.state.frontlight_brightness,
                (level / app_core::LIGHT_BUTTON_STEP + 1) * app_core::LIGHT_BUTTON_STEP
            );
            pump(&mut emu, now);
            assert_eq!(emu.refresh_count, r0 + 2);
            now = settle(&mut emu, now);
            assert_eq!(emu.refresh_count, r0 + 3);
            assert!(emu.state.reading_overlay.is_touch_hub());

            // Home double-tap toggles brightness to off and back, repainting
            // the hub so minus and plus stay matched to the light.
            let brightness = emu.state.frontlight_brightness;
            let has_step = |emu: &WebEmulator, warmth, up| {
                emu.displayed_hit_map
                    .targets()
                    .iter()
                    .any(|t| t.tap == Some(UiAction::StepFrontlight { warmth, up }))
            };
            emu.toggle_frontlight();
            assert_eq!(emu.state.frontlight_brightness, 0);
            assert_eq!(emu.refresh_count, r0 + 4);
            assert!(!has_step(&emu, false, false));
            assert!(has_step(&emu, false, true));
            emu.toggle_frontlight();
            assert_eq!(emu.state.frontlight_brightness, brightness);
            assert_eq!(emu.refresh_count, r0 + 5);
            assert!(has_step(&emu, false, false));

            // A book load that redraws the hub ends a drag on the value it
            // reached, though the hub keeps its frame.
            let track = tracks.warmth;
            let cy = u32::from(track.y + track.h / 2);
            let (x0, x1) = (
                u32::from(track.x + track.w / 2),
                u32::from(track.x + (track.w * 3) / 4),
            );
            let save1 = emu.frontlight_save_count;
            emu.touch_down(x0, cy, now);
            emu.touch_move(x1, cy, now + 20.0);
            assert!(emu.edge_slide.track_active());
            let frame = emu.frame_seq;
            let book = ReaderSource::from_book_id(emu.state.book_id)
                .sd_index()
                .expect("a shelf book");
            emu.finish_open(book, true, None);
            assert!(emu.state.reading_overlay.is_touch_hub());
            assert_eq!(emu.frame_seq, frame, "the hub kept its frame");
            assert!(!emu.edge_slide.is_active());
            assert_eq!(emu.frontlight_save_count, save1 + 1);
            assert_eq!(emu.state.frontlight_warmth, level_at(track, x1));
            emu.touch_move(x0, cy, now + 40.0);
            assert_eq!(emu.state.frontlight_warmth, level_at(track, x1));
            emu.touch_up(x0, cy, now + 60.0);
            assert_eq!(emu.frontlight_save_count, save1 + 1);
        }
    }

    #[test]
    fn web_touch_frontlight_edge_slides_across_orientations_and_toggles() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::PortraitButtonsRight,
            DisplayOrientation::LandscapeButtonsTop,
        ] {
            let mut emu = WebEmulator::boot_with_options(app_core::UiInputModel::TouchFirst, true);
            let mut now = 1_000.0;
            emu.state.orientation = orientation;
            emu.render(RenderKind::Page);

            // Home disables edge slides.
            let pwm_home = emu.frontlight_pwm_count;
            let save_home = emu.frontlight_save_count;
            emu.touch_down(15, 250, now);
            emu.touch_move(15, 190, now + 20.0);
            emu.touch_up(15, 190, now + 40.0);
            now += 100.0;
            assert_eq!(emu.frontlight_pwm_count, pwm_home);
            assert_eq!(emu.frontlight_save_count, save_home);

            // Enter bare Reading and settle async load if cold.
            tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
            now = settle(&mut emu, now);
            assert_eq!(emu.state.view, AppView::Reading);
            assert!(emu.displayed_hit_map.edge_slide_enabled);

            let fw = emu.displayed_hit_map.frame_width as u32;
            let left_x = 15u32;
            let right_x = fw - 15;
            let start_y = 300u32;

            // Right-edge warmth at brightness == 0 must not turn light on.
            let page_before = emu.state.page;
            let r_before = emu.refresh_count;
            emu.touch_down(right_x, start_y, now);
            emu.touch_move(right_x, start_y - 80, now + 20.0);
            assert_eq!(emu.state.frontlight_brightness, 0);
            assert_eq!(emu.state.frontlight_warmth, 50);
            assert_eq!(emu.refresh_count, r_before);
            emu.touch_up(right_x, start_y - 80, now + 40.0);
            now += 100.0;
            assert_eq!(emu.state.page, page_before);
            assert_eq!(emu.refresh_count, r_before);
            assert_eq!(emu.frontlight_save_count, save_home + 1);

            // Left-edge brightness slide updates level + remembered brightness with 0 repaints.
            emu.touch_down(left_x, start_y, now);
            emu.touch_move(left_x, start_y - 136, now + 30.0);
            assert_eq!(emu.state.frontlight_brightness, 50);
            assert_eq!(emu.refresh_count, r_before);
            emu.touch_up(left_x, start_y - 136, now + 50.0);
            now += 100.0;
            assert_eq!(emu.frontlight_save_count, save_home + 2);

            // Home double-tap toggles OFF -> ON restoring remembered 50.
            emu.toggle_frontlight();
            assert_eq!(emu.state.frontlight_brightness, 0);
            assert_eq!(emu.refresh_count, r_before);
            emu.toggle_frontlight();
            assert_eq!(emu.state.frontlight_brightness, 50);
            assert_eq!(emu.refresh_count, r_before);

            // Unchanged return-to-start owes 0 saves.
            let saves_before_noop = emu.frontlight_save_count;
            emu.touch_down(left_x, start_y, now);
            emu.touch_move(left_x, start_y - 24, now + 20.0);
            assert_eq!(emu.state.frontlight_brightness, 75);
            emu.touch_move(left_x, start_y, now + 40.0);
            assert_eq!(emu.state.frontlight_brightness, 50);
            emu.touch_up(left_x, start_y, now + 60.0);
            now += 100.0;
            assert_eq!(emu.frontlight_save_count, saves_before_noop);

            // TouchHub disables edge slide.
            tap_target(
                &mut emu,
                &mut now,
                UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
            );
            assert!(!emu.displayed_hit_map.edge_slide_enabled);
            let pwm_hub = emu.frontlight_pwm_count;
            emu.touch_down(left_x, start_y, now);
            emu.touch_move(left_x, start_y - 80, now + 20.0);
            emu.touch_up(left_x, start_y - 80, now + 40.0);
            now += 100.0;
            assert_eq!(emu.frontlight_pwm_count, pwm_hub);
            tap_target(&mut emu, &mut now, UiAction::DismissReadingOverlay);
            assert!(emu.displayed_hit_map.edge_slide_enabled);

            // 8 s stationary timeout finalizes changed slide; Power finalizes active slide.
            let saves_before_timeout = emu.frontlight_save_count;
            emu.touch_down(left_x, start_y, now);
            emu.touch_move(left_x, start_y - 24, now + 20.0);
            assert_eq!(emu.state.frontlight_brightness, 75);
            emu.tick(
                now + 20.0
                    + f64::from(app_core::touch::GestureConfig::DEFAULT.max_stationary_hold_ms),
            );
            assert_eq!(emu.frontlight_save_count, saves_before_timeout + 1);
            emu.touch_up(left_x, start_y - 24, now + 9_000.0);
            now += 10_000.0;

            emu.touch_down(left_x, start_y, now);
            emu.touch_move(left_x, start_y + 24, now + 20.0);
            assert_eq!(emu.state.frontlight_brightness, 50);
            emu.input(Button::Power, now + 30.0);
            assert!(emu.sleeping);
            assert_eq!(emu.frontlight_save_count, saves_before_timeout + 2);
            emu.input(Button::Power, now + 100.0);
            assert!(!emu.sleeping);

            // frontlight_available = false disables edge slides on bare Reading.
            tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
            now = settle(&mut emu, now);
            assert_eq!(emu.state.view, AppView::Reading);
            assert!(emu.displayed_hit_map.edge_slide_enabled);
            emu.set_frontlight_available(false);
            assert!(!emu.displayed_hit_map.edge_slide_enabled);
            let pwm_nolight = emu.frontlight_pwm_count;
            emu.touch_down(left_x, start_y, now);
            emu.touch_move(left_x, start_y - 80, now + 20.0);
            emu.touch_up(left_x, start_y - 80, now + 40.0);
            now += 100.0;
            assert_eq!(emu.frontlight_pwm_count, pwm_nolight);

            // Settings + C ABI parity.
            emu.set_frontlight_available(true);
            emu.home_tap(now);
            tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Settings));
            let brighter = UiAction::StepFrontlight {
                warmth: false,
                up: true,
            };
            if emu
                .displayed_hit_map
                .targets()
                .iter()
                .all(|t| t.tap != Some(brighter))
            {
                tap_target(&mut emu, &mut now, UiAction::ListPageNext);
            }
            // Two steps change the light twice and repaint the label once,
            // after the taps have stopped.
            let r_settings = emu.refresh_count;
            tap_target(&mut emu, &mut now, brighter);
            assert_eq!(emu.state.frontlight_brightness, 75);
            tap_target(&mut emu, &mut now, brighter);
            assert_eq!(emu.state.frontlight_brightness, 100);
            assert_eq!(emu.refresh_count, r_settings);
            now += f64::from(app_core::TOUCH_STEP_REPAINT_QUIET_MS);
            emu.tick(now);
            assert_eq!(emu.refresh_count, r_settings + 1);
            emu.toggle_frontlight();
            assert_eq!(emu.state.frontlight_brightness, 0);
            assert_eq!(emu.refresh_count, r_settings + 2);
        }

        // C ABI toggle & counters smoke check.
        x4_boot();
        x4_set_input_model(1);
        x4_set_frontlight_available(1);
        x4_toggle_frontlight();
        assert_eq!(x4_frontlight_brightness(), 25);
        assert_eq!(x4_frontlight_warmth(), 0);
        assert!(x4_frontlight_pwm_count() >= 1);
        assert!(x4_frontlight_save_count() >= 1);
    }

    #[test]
    fn touch_type_sheet_relayout_anchor_pending_plate_and_settings_return() {
        use app_core::{ReadingOverlay, SettingKey, SettingValue};
        use display::font::{Alignment, FontFamily, FontSize, FontWeight, LineSpacing};

        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.set_input_model(app_core::UiInputModel::TouchFirst);
        emu.set_frontlight_available(true);
        let mut now = 3000.0;
        assert_eq!(emu.state.view, AppView::Home);

        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
        now = settle(&mut emu, now);
        assert_eq!(emu.state.view, AppView::Reading);

        // Turn a few pages so anchor preservation is non-trivial.
        for _ in 0..3 {
            tap_target(&mut emu, &mut now, UiAction::PageNext);
        }
        assert_eq!(emu.state.page, 3);
        let original_anchor = emu.places[0].expect("departing anchor");

        // TouchHub -> Aa -> TouchTypeSheet.
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::TouchTypeSheet);

        // Picking uncached FontSize::Large costs a sample. Closing the sheet costs the
        // note over the departed page and the page in its new type, at the same place.
        let r_large = emu.refresh_count;
        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        assert_eq!(emu.refresh_count, r_large + 1);
        assert_eq!(emu.state.font_size, FontSize::Medium);
        assert!(!emu.state.touch_relayout_pending);
        tap_target(&mut emu, &mut now, UiAction::DismissReadingOverlay);
        assert_eq!(emu.refresh_count, r_large + 2);
        assert!(emu.state.touch_relayout_pending);
        // Snapshot during pending relayout reflects pre-edit rollback state safely.
        emu.refresh_snapshot();
        assert_eq!(emu.snapshot[5], FontSize::Medium as u32);
        now = settle(&mut emu, now);
        assert_eq!(emu.refresh_count, r_large + 3);
        assert_eq!(emu.state.font_size, FontSize::Large);
        assert!(!emu.state.touch_relayout_pending);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);
        assert_eq!(
            emu.store.as_ref().unwrap().page_for_anchor(original_anchor),
            emu.state.page
        );

        // Flipping back to cached Medium takes the sample and 1 more refresh.
        for overlay in [ReadingOverlay::TouchHub, ReadingOverlay::TouchTypeSheet] {
            tap_target(&mut emu, &mut now, UiAction::OpenReadingOverlay(overlay));
        }
        let r_med = emu.refresh_count;
        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        assert!(!emu.state.touch_relayout_pending);
        tap_target(&mut emu, &mut now, UiAction::DismissReadingOverlay);
        assert_eq!(emu.refresh_count, r_med + 1);
        assert_eq!(emu.displayed_hit_map.len(), 0);
        now = settle(&mut emu, now);
        assert_eq!(emu.refresh_count, r_med + 2);
        assert_eq!(emu.state.font_size, FontSize::Medium);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);
        assert_eq!(
            emu.store.as_ref().unwrap().page_for_anchor(original_anchor),
            emu.state.page
        );

        // Clearing cache for a primed second shelf book removes only that book's key and preserves book 0's cached Large layout.
        let large_book0_key = {
            let mut large_ts = emu.state.type_settings();
            large_ts.size = FontSize::Large;
            (0u16, large_ts, true)
        };
        assert!(emu.cached_layouts.contains(&large_book0_key));
        emu.home_tap(now);
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Library));
        tap_target(
            &mut emu,
            &mut now,
            UiAction::ListRow {
                view: AppView::Library,
                row: 1,
                toggle_expand: false,
            },
        );
        now = settle(&mut emu, now);
        let row1_key = (
            app_core::ReaderSource::from_book_id(emu.state.book_id)
                .sd_index()
                .expect("row 1 SD book"),
            emu.state.type_settings(),
            true,
        );
        assert!(emu.cached_layouts.contains(&row1_key));
        emu.home_tap(now);
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Library));
        let row1 = emu
            .displayed_hit_map
            .targets()
            .iter()
            .find(|t| {
                matches!(
                    t.long_press,
                    Some(UiAction::ListRow {
                        view: AppView::Library,
                        row: 1,
                        toggle_expand: true,
                    })
                )
            })
            .expect("row 1 book long_press target")
            .bounds;
        let cx = u32::from(row1.x + row1.w / 2);
        let cy = u32::from(row1.y + row1.h / 2);
        emu.touch_down(cx, cy, now);
        now += 600.0;
        emu.tick(now);
        emu.touch_up(cx, cy, now + 20.0);
        now += 80.0;
        tap_target(&mut emu, &mut now, UiAction::LibrarySheetAction { row: 0 });
        assert!(!emu.cached_layouts.contains(&row1_key));
        assert!(emu.cached_layouts.contains(&large_book0_key));
        tap_target(&mut emu, &mut now, UiAction::Back);
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
        now = settle(&mut emu, now);
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );

        // Close lays the book out in the new spacing.
        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::LineSpacing,
            SettingValue::LineSpacing(LineSpacing::Relaxed),
        );
        assert!(!emu.state.touch_relayout_pending);
        tap_target(&mut emu, &mut now, UiAction::DismissReadingOverlay);
        assert_eq!(emu.state.view, AppView::Reading);
        assert!(emu.state.touch_relayout_pending);
        now = settle(&mut emu, now);
        assert_eq!(emu.state.line_spacing, LineSpacing::Relaxed);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);
        assert!(!emu.state.touch_relayout_pending);

        // Reopen sheet, exercise Custom Font + FontWeight + Alignment, then SETTINGS -> Back returns to bare Reading.
        emu.set_custom_font_available(true);
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_target(
            &mut emu,
            &mut now,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        for fam in [FontFamily::Merriweather, FontFamily::Custom] {
            tap_setting_target(
                &mut emu,
                &mut now,
                SettingKey::FontFamily,
                SettingValue::FontFamily(fam),
            );
        }

        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::FontWeight,
            SettingValue::FontWeight(FontWeight::Heavy),
        );
        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::Alignment,
            SettingValue::Alignment(Alignment::Left),
        );
        assert_ne!(emu.state.alignment, Alignment::Left);

        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Settings));
        assert_eq!(emu.state.view, AppView::Settings);
        assert_eq!(emu.state.font_family, FontFamily::Custom);
        assert_eq!(emu.state.font_weight, FontWeight::Heavy);
        assert_eq!(emu.state.alignment, Alignment::Left);
        tap_target(&mut emu, &mut now, UiAction::Back);
        now = settle(&mut emu, now);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);

        // Power after Close has started a relayout sleeps once it is done.
        for overlay in [ReadingOverlay::TouchHub, ReadingOverlay::TouchTypeSheet] {
            tap_target(&mut emu, &mut now, UiAction::OpenReadingOverlay(overlay));
        }
        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_target(&mut emu, &mut now, UiAction::DismissReadingOverlay);
        assert!(emu.state.touch_relayout_pending);
        // The old page is up under the note, and nothing on it can be tapped.
        assert_eq!(
            emu.displayed_hit_map,
            HitMap::empty_plate(emu.state.orientation, AppView::Reading)
        );
        emu.input(Button::Power, now);
        assert!(emu.sleeping);
        emu.input(Button::Power, now + 100.0);
        assert!(!emu.sleeping);
        assert!(!emu.state.touch_relayout_pending);
        assert_eq!(emu.state.font_size, FontSize::Large);

        // Power over a choice still waiting takes it to sleep.
        now += 200.0;
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
        now = settle(&mut emu, now);
        for overlay in [ReadingOverlay::TouchHub, ReadingOverlay::TouchTypeSheet] {
            tap_target(&mut emu, &mut now, UiAction::OpenReadingOverlay(overlay));
        }
        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Small),
        );
        assert_eq!(emu.state.font_size, FontSize::Large);
        emu.input(Button::Power, now);
        assert!(emu.sleeping);
        assert_eq!(emu.state.font_size, FontSize::Small);
        assert_eq!(emu.state.type_draft, None);
    }

    #[test]
    fn legacy_v1_places_migrate_lazily_and_do_not_double_convert() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        const ALICE_SHELF: usize = 0;
        const CAROL_SHELF: usize = 1;
        let alice_store = BookStore::build(BODIES[ALICE_SHELF], TypeSettings::DEFAULT, true);
        let carol_store = BookStore::build(BODIES[CAROL_SHELF], TypeSettings::DEFAULT, true);
        // Pick later-chapter paragraph block indices where paragraph index << byte offset.
        let alice_legacy_block: u16 = 80;
        let alice_expected_offset = alice_store
            .offset_for_legacy_block(alice_legacy_block)
            .expect("alice block 80 exists");
        assert!(
            alice_expected_offset > u32::from(alice_legacy_block) * 10,
            "offset {alice_expected_offset} must diverge strongly from block index {alice_legacy_block}"
        );
        let alice_expected_page = alice_store.page_for_anchor(alice_expected_offset);
        assert!(
            alice_store.page_for_anchor(u32::from(alice_legacy_block)) < alice_expected_page,
            "unmigrated block index as byte offset would land on an earlier page"
        );

        let carol_legacy_block: u16 = 120;
        let carol_expected_offset = carol_store
            .offset_for_legacy_block(carol_legacy_block)
            .expect("carol block 120 exists");
        let carol_expected_page = carol_store.page_for_anchor(carol_expected_offset);
        assert!(
            carol_store.page_for_anchor(u32::from(carol_legacy_block)) < carol_expected_page,
            "unmigrated block index as byte offset would land on an earlier page"
        );

        // Initial upgrade visit: host loads `-places-v1` via restore_legacy_place
        // and `-progress-v1` via restore(snapshot), as index.html does on boot.
        let mut prior = booted();
        prior.refresh_snapshot();
        let mut snapshot = prior.snapshot;
        // Set a differing page in the snapshot to prove Continue resolves from
        // the migrated v1 block index rather than the snapshot page.
        snapshot[2] = 5;

        let mut emu = WebEmulator::boot();
        emu.restore_legacy_place(ALICE_SHELF as u32, u32::from(alice_legacy_block));
        emu.restore_legacy_place(CAROL_SHELF as u32, u32::from(carol_legacy_block));
        emu.restore(snapshot);
        let mut now = settle(&mut emu, 0.0);

        // Continue into Alice: Alice lands on the migrated paragraph page and
        // Carol stays tagged as a pending v1 block index until opened.
        press(&mut emu, &mut now, &[Button::Confirm]);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.page, alice_expected_page);
        assert_eq!(emu.places[ALICE_SHELF], Some(alice_expected_offset));
        assert_eq!(emu.legacy_places[ALICE_SHELF], None);
        assert_eq!(emu.places[CAROL_SHELF], None);
        assert_eq!(emu.legacy_places[CAROL_SHELF], Some(carol_legacy_block));

        emu.refresh_place_words();
        assert_eq!(emu.place_words[ALICE_SHELF], alice_expected_offset);
        assert!(emu.place_words[ALICE_SHELF] < LEGACY_PLACE_TAG);
        assert_eq!(
            emu.place_words[CAROL_SHELF],
            LEGACY_PLACE_TAG | u32::from(carol_legacy_block)
        );
        emu.refresh_snapshot();

        // Reload browser: host restores ONLY `-places-v2` via restore_place.
        let mut reloaded = WebEmulator::boot();
        for (index, &word) in emu.place_words.iter().enumerate() {
            reloaded.restore_place(index as u32, word);
        }
        reloaded.restore(emu.snapshot);
        now = settle(&mut reloaded, 9000.0);
        // Alice must NOT double-convert and must stay on the exact same page/offset.
        assert_eq!(reloaded.places[ALICE_SHELF], Some(alice_expected_offset));
        assert_eq!(reloaded.state.page, alice_expected_page);

        // Now open Carol: Carol migrates once from its tagged v1 block index.
        open_root_row(&mut reloaded, &mut now, CAROL_ROW);
        assert_eq!(reloaded.state.page, carol_expected_page);
        assert_eq!(reloaded.places[CAROL_SHELF], Some(carol_expected_offset));
        assert_eq!(reloaded.legacy_places[CAROL_SHELF], None);
        reloaded.refresh_place_words();
        assert_eq!(reloaded.place_words[CAROL_SHELF], carol_expected_offset);
    }

    #[test]
    fn restore_place_drops_invalid_and_reserved_words() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = WebEmulator::boot();
        let initial_places = emu.places;
        emu.restore_place(0, u32::MAX);
        emu.restore_place(1, LEGACY_PLACE_TAG | 0x1_0000);
        emu.restore_place(SHELF.len() as u32, 123);
        emu.restore_legacy_place(1, u32::from(u16::MAX) + 1);
        emu.restore_legacy_place(SHELF.len() as u32, 5);
        assert_eq!(emu.places, initial_places);
        assert_eq!(emu.legacy_places, [None; SHELF.len()]);
    }

    #[test]
    fn web_hub_chapter_ticks_require_matching_store_layout() {
        use display::font::FontSize;
        use ui::chapter_ticks::ChapterTicks;

        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        emu.set_input_model(app_core::UiInputModel::TouchFirst);
        let mut now = 3000.0;
        tap_target(&mut emu, &mut now, UiAction::OpenView(AppView::Reading));
        let _ = settle(&mut emu, now);
        assert_eq!(emu.state.view, AppView::Reading);

        let store = emu.store.as_ref().expect("book store loaded");
        let base_request = emu.state.render_request(RenderKind::Page);
        assert_eq!(base_request.page_count, store.page_count());
        let matched = WebEmulator::sd_reading_hub_model(&emu.state, Some(store), base_request);
        assert!(!matched.chapter_ticks.is_empty());

        let mut other_type = base_request;
        other_type.font_size = if base_request.font_size == FontSize::Large {
            FontSize::Medium
        } else {
            FontSize::Large
        };
        assert_eq!(
            WebEmulator::sd_reading_hub_model(&emu.state, Some(store), other_type).chapter_ticks,
            ChapterTicks::NONE
        );

        let mut other_orientation = base_request;
        other_orientation.orientation = if app_core::is_portrait(base_request.orientation) {
            DisplayOrientation::LandscapeButtonsBottom
        } else {
            DisplayOrientation::PortraitButtonsLeft
        };
        assert_eq!(
            WebEmulator::sd_reading_hub_model(&emu.state, Some(store), other_orientation)
                .chapter_ticks,
            ChapterTicks::NONE
        );
    }

    const SCREENS: [Screen; 8] = [
        Screen::Home,
        Screen::Library,
        Screen::Page,
        Screen::Contents,
        Screen::Type,
        Screen::Light,
        Screen::Wireless,
        Screen::Settings,
    ];

    /// What the page writes to storage after a frame: each book's place and
    /// the snapshot, whose first three words are the book and its page.
    fn saved(emu: &mut WebEmulator) -> ([u32; SHELF.len()], [u32; 11]) {
        emu.refresh_place_words();
        emu.refresh_snapshot();
        (emu.place_words, emu.snapshot)
    }

    /// A touch board, as the page sets one up, with nothing left to load.
    fn booted_touch() -> (WebEmulator, f64) {
        let mut emu = booted();
        emu.set_input_model(app_core::UiInputModel::TouchFirst);
        emu.set_frontlight_available(true);
        let now = settle(&mut emu, 3000.0);
        (emu, now)
    }

    #[test]
    fn show_reaches_each_touch_screen_in_one_frame() {
        use app_core::ReadingOverlay;

        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut emu, mut now) = booted_touch();
        for (screen, view, overlay) in [
            (Screen::Library, AppView::Library, ReadingOverlay::None),
            (Screen::Page, AppView::Reading, ReadingOverlay::None),
            (Screen::Contents, AppView::Chapters, ReadingOverlay::None),
            (
                Screen::Type,
                AppView::Reading,
                ReadingOverlay::TouchTypeSheet,
            ),
            (Screen::Light, AppView::Reading, ReadingOverlay::TouchHub),
            (Screen::Wireless, AppView::Wireless, ReadingOverlay::None),
            (Screen::Settings, AppView::Settings, ReadingOverlay::None),
            (Screen::Home, AppView::Home, ReadingOverlay::None),
        ] {
            let frames = emu.present_seq;
            now += 100.0;
            assert!(emu.show(screen, now), "{screen:?}");
            assert_eq!(
                (emu.state.view, emu.state.reading_overlay),
                (view, overlay),
                "{screen:?}"
            );
            assert_eq!(emu.present_seq, frames + 1, "{screen:?} is one frame");
            if screen == Screen::Light {
                assert!(emu.displayed_hit_map.is_hub_with_light_tracks());
            }
            now = settle(&mut emu, now);
            assert_eq!(
                (emu.state.view, emu.state.reading_overlay),
                (view, overlay),
                "{screen:?} stays"
            );
            assert_eq!(
                emu.present_seq,
                frames + 1,
                "{screen:?} draws nothing later"
            );
        }

        // The frame a show leaves takes taps like any other.
        emu.show(Screen::Library, now);
        tap_target(
            &mut emu,
            &mut now,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        assert_eq!(emu.state.view, AppView::Reading);
    }

    #[test]
    fn show_leaves_every_saved_place_alone() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        for touch_first in [false, true] {
            let mut emu = booted();
            let mut now = 3000.0;
            press(&mut emu, &mut now, &[Button::Confirm]);
            turn_pages(&mut emu, &mut now, 20);
            open_root_row(&mut emu, &mut now, CAROL_ROW);
            turn_pages(&mut emu, &mut now, 2);
            // A larger size puts each place inside a page, where reading the
            // place off the page again would move it.
            let (places, mut snapshot) = saved(&mut emu);
            snapshot[5] = (snapshot[5] + 1) % 3;
            let mut emu = booted();
            for (index, &word) in places.iter().enumerate() {
                emu.restore_place(index as u32, word);
            }
            emu.restore(snapshot);
            if touch_first {
                emu.set_input_model(app_core::UiInputModel::TouchFirst);
                emu.set_frontlight_available(true);
            }
            now = settle(&mut emu, now);
            let before = saved(&mut emu);
            assert_eq!(before.0, places);
            assert_ne!(before.0[0], u32::MAX, "Alice has a place");

            for asleep in [false, true] {
                for screen in SCREENS {
                    if asleep {
                        emu.input(Button::Power, now);
                        assert!(emu.sleeping);
                    }
                    now += 100.0;
                    let shown = emu.show(screen, now);
                    assert_eq!(shown, emu.can_show(screen));
                    // A show wakes the reader, and one it refuses does not.
                    assert_eq!(emu.sleeping, asleep && !shown);
                    let what = format!("{screen:?}, touch {touch_first}, asleep {asleep}");
                    assert_eq!(saved(&mut emu), before, "{what}");
                    now = settle(&mut emu, now);
                    assert_eq!(saved(&mut emu), before, "{what}, settled");
                    if asleep && emu.sleeping {
                        emu.input(Button::Power, now);
                    }
                }
            }
        }
    }

    #[test]
    fn show_on_a_key_board_uses_its_keys_and_leaves_out_touch_screens() {
        use app_core::ReadingOverlay;

        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        // Both holds, and the front pairs both ways round: Home takes its
        // keys by position, and portrait Confirm asks twice for Contents.
        for (orientation, front_buttons) in [(0, 0), (0, 1), (2, 0), (3, 1)] {
            let mut emu = booted();
            emu.refresh_snapshot();
            let mut snapshot = emu.snapshot;
            snapshot[3] = orientation;
            snapshot[9] = front_buttons;
            emu.restore(snapshot);
            let mut now = settle(&mut emu, 3000.0);
            for (screen, view) in [
                (Screen::Library, AppView::Library),
                (Screen::Page, AppView::Reading),
                (Screen::Contents, AppView::Chapters),
                (Screen::Wireless, AppView::Wireless),
                (Screen::Settings, AppView::Settings),
                (Screen::Home, AppView::Home),
            ] {
                let frames = emu.present_seq;
                now += 100.0;
                assert!(emu.show(screen, now));
                let what = format!("{screen:?}, hold {orientation}, pairs {front_buttons}");
                assert_eq!(emu.state.view, view, "{what}");
                assert_eq!(emu.state.reading_overlay, ReadingOverlay::None, "{what}");
                assert_eq!(emu.present_seq, frames + 1, "{what}");
                now = settle(&mut emu, now);
                assert_eq!(emu.state.view, view, "{what}, settled");
            }

            for screen in [Screen::Type, Screen::Light] {
                let (state, frames) = (emu.state, emu.present_seq);
                assert!(!emu.can_show(screen));
                assert!(!emu.show(screen, now));
                assert_eq!((emu.state, emu.present_seq), (state, frames));
            }
        }
    }

    #[test]
    fn show_waits_for_a_book_the_page_is_still_fetching() {
        use app_core::ReadingOverlay;

        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let unfetched = || {
            let mut texts = BOOK_TEXTS.lock().unwrap_or_else(PoisonError::into_inner);
            texts[0] = None;
            drop(texts);
            WebEmulator::boot_with_options(app_core::UiInputModel::TouchFirst, true)
        };

        let mut emu = unfetched();
        assert!(emu.show(Screen::Type, 100.0));
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);
        assert_eq!(emu.show_pending, Some(Screen::Type));
        let frames = emu.present_seq;
        settle(&mut emu, 100.0);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::TouchTypeSheet);
        assert_eq!(
            emu.present_seq,
            frames + 1,
            "the sheet arrives in one frame"
        );

        // The visitor's own press in the meantime ends the walk.
        let mut emu = unfetched();
        assert!(emu.show(Screen::Type, 100.0));
        emu.home_tap(150.0);
        settle(&mut emu, 150.0);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);

        // A tap also cancels a pending screen, even before the page is ready
        // to act on it.
        let mut emu = unfetched();
        assert!(emu.show(Screen::Type, 100.0));
        emu.touch_down(240, 400, 150.0);
        settle(&mut emu, 150.0);
        assert_eq!(emu.state.view, AppView::Reading);
        assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);

        // A screen outside the book stays up when the book arrives later.
        for screen in [Screen::Library, Screen::Home, Screen::Settings] {
            let mut emu = unfetched();
            assert!(emu.show(Screen::Page, 100.0));
            assert!(emu.show(screen, 150.0));
            let view = emu.state.view;
            let (mut places, snapshot) = saved(&mut emu);
            assert_eq!(places[0], u32::MAX, "the book is not read yet");
            settle(&mut emu, 150.0);
            assert_eq!(emu.state.view, view, "{screen:?}");
            assert_eq!(emu.state.reading_overlay, ReadingOverlay::None);
            // The open gives the book its first page as its place, as
            // Continue does, which is where it would open anyway.
            places[0] = 0;
            assert_eq!(saved(&mut emu), (places, snapshot), "{screen:?}");
        }
    }

    #[test]
    fn show_starts_over_from_home() {
        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let mut emu = booted();
        let mut now = 3000.0;

        // From inside a folder, the Library shows its root.
        press(
            &mut emu,
            &mut now,
            &[Button::Back, Button::Previous, Button::Confirm],
        );
        assert_eq!(emu.library_path, "Science Fiction");
        assert!(emu.show(Screen::Library, now));
        assert_eq!(emu.state.view, AppView::Library);
        assert_eq!(
            (emu.library_path.as_str(), emu.state.library_depth),
            ("", 0)
        );

        // A Wi-Fi session ends, and none of its steps lands later.
        assert!(emu.show(Screen::Wireless, now));
        press(&mut emu, &mut now, &[Button::Confirm]);
        assert_ne!(emu.state.sync_status, SyncStatus::Idle);
        assert!(emu.show(Screen::Wireless, now));
        assert_eq!(emu.state.sync_status, SyncStatus::Idle);
        let frames = emu.present_seq;
        settle(&mut emu, now);
        assert_eq!(emu.state.sync_status, SyncStatus::Idle);
        assert_eq!(emu.present_seq, frames);
    }

    #[test]
    fn show_keeps_a_type_choice_left_on_the_sheet() {
        use app_core::{SettingKey, SettingValue};
        use display::font::FontSize;

        let _turn = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut emu, mut now) = booted_touch();
        assert!(emu.show(Screen::Type, now));
        assert_eq!(emu.state.font_size, FontSize::Medium);
        tap_setting_target(
            &mut emu,
            &mut now,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        assert!(emu.state.type_draft.is_some());
        let before = saved(&mut emu).0;

        assert!(emu.show(Screen::Library, now));
        assert_eq!(emu.state.view, AppView::Library);
        assert_eq!(emu.state.font_size, FontSize::Large);
        assert!(emu.state.type_draft.is_none());
        assert!(emu.layout_current(), "the book is laid out in the new size");
        assert_eq!(saved(&mut emu).0, before);
        settle(&mut emu, now);
        assert_eq!(emu.state.view, AppView::Library);
        assert_eq!(emu.state.font_size, FontSize::Large);
    }
}
