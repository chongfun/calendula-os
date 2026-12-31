//! The panel and storage loop, in the order `fw-s3/src/tasks/display.rs` runs
//! it. What a browser has no part of is left out: uploads, updates, the sync
//! loan, panel faults, and progress plates for scans that finish at once on a
//! card holding one book.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use app_core::storage_loop::{
    owed_work, owed_work_delay_ms, Drained, OwedWork, SleepAction, SleepSequence,
};
use app_core::{
    AppView, ChapterCursor, DisplayCommand, DisplayEvent, DisplayOrientation, LibraryEvent,
    PowerEvent, ReaderSource, RefreshPlanner, RenderRequest, StorageCommand, SyncSession,
    UiInputModel,
};
use display::epd::RefreshMode;
use display::fb::Framebuffer;
use embassy_futures::select::{select, select5, Either, Either5};
use embassy_time::{Duration, Instant, Timer};
use fw_common::{
    library_event_holder, place_held_display_event, place_held_library_event, send_display_event,
    send_library_event, send_required_library_event, storage_command_while_free,
    FrontlightHardwareTracker, HeldSleepRestore, DISPLAY_COMMANDS, LATEST_READER_REQUEST_ID,
    LIBRARY_BROWSE_REQUEST_ID, POWER_EVENTS, STORAGE_COMMANDS,
};
use reader_cache::store::{BookLoadStatus, ReaderFault, ReaderStore};
use storage::book_build::{self, ReaderCacheScratch};
use storage::card::Card;
use storage::custom_font::MetricCache;
use storage::task::StorageTask;
use storage::views::{self, OpenPlate};
use ui::hit_map::HitMap;

use crate::canvas;
use crate::card::RamCard;

/// What the panel shows, for the page to read between ticks.
pub struct Panel {
    pub rgba: Vec<u8>,
    /// The touch epoch: a carried hub light repaint keeps it.
    pub frame_seq: u32,
    /// Counts every frame the page has to present, a carried one included.
    pub present_seq: u32,
    /// The last write's [`RefreshMode`] plus one, or zero before the first.
    pub last_refresh: u32,
    pub asleep: bool,
    pub frontlight: (u8, u8),
    /// The request behind the frame. `None` until one is drawn.
    pub shown: Option<RenderRequest>,
    /// Orientation published alongside `rgba` and `present_seq`, so the snapshot
    /// agrees with the frame even while a refresh wait is still running.
    pub orientation: Option<DisplayOrientation>,
    /// Whether the frame is a book's own page, not a plate standing in for it.
    pub shows_page: bool,
    pub fault: Option<ReaderFault>,
}

impl Panel {
    pub fn new() -> Self {
        Self {
            rgba: vec![0; display::WIDTH * display::HEIGHT * 4],
            frame_seq: 0,
            present_seq: 0,
            last_refresh: 0,
            asleep: false,
            frontlight: (0, 0),
            shown: None,
            orientation: None,
            shows_page: false,
            fault: None,
        }
    }
}

/// How long the panel is busy with a refresh, so input that arrives during one
/// is handled as it is on the device. These are the times `web/index.html`
/// animates.
const fn busy_ms(mode: RefreshMode) -> u64 {
    match mode {
        RefreshMode::Full => 1330,
        RefreshMode::FastClean => 550,
        RefreshMode::Fast => 421,
        RefreshMode::PowerDown => 0,
    }
}

type SharedPanel = Rc<RefCell<Panel>>;

struct Screen {
    panel: SharedPanel,
    fb: Box<Framebuffer>,
    prev: Box<Framebuffer>,
    planner: RefreshPlanner,
    hit_map: HitMap,
}

impl Screen {
    fn commit_frame(
        &mut self,
        mode: RefreshMode,
        orientation: Option<DisplayOrientation>,
        keep_touch_frame: bool,
    ) {
        {
            let mut panel = self.panel.borrow_mut();
            canvas::blit(&self.fb, &mut panel.rgba);
            if let Some(orientation) = orientation {
                panel.orientation = Some(orientation);
            }
            panel.last_refresh = mode as u32 + 1;
            panel.present_seq = panel.present_seq.wrapping_add(1);
            if !keep_touch_frame {
                panel.frame_seq = panel.frame_seq.wrapping_add(1);
            }
        }
        self.prev.copy_from(&self.fb);
    }

    async fn flush(
        &mut self,
        mode: RefreshMode,
        orientation: Option<DisplayOrientation>,
        keep_touch_frame: bool,
    ) {
        self.commit_frame(mode, orientation, keep_touch_frame);
        Timer::after(Duration::from_millis(busy_ms(mode))).await;
    }

    async fn flush_with_light(
        &mut self,
        mode: RefreshMode,
        orientation: Option<DisplayOrientation>,
        keep_touch_frame: bool,
        frontlight: &mut FrontlightHardwareTracker,
    ) {
        self.commit_frame(mode, orientation, keep_touch_frame);
        let mut wait = core::pin::pin!(Timer::after(Duration::from_millis(busy_ms(mode))));
        loop {
            let light = fw_common::wait_frontlight_pwm_change(
                frontlight.applied_generation(),
                frontlight.is_asleep(),
            );
            match select(wait.as_mut(), light).await {
                Either::First(()) => break,
                Either::Second(target) => {
                    if let Some(pair) = frontlight.sync_from_live(target) {
                        self.panel.borrow_mut().frontlight = pair;
                    }
                }
            }
        }
    }

    /// Whether a frame would change nothing on the panel.
    fn unchanged(&self, mode: RefreshMode) -> bool {
        self.planner.screen_on()
            && self.planner.last_request().is_some()
            && mode == RefreshMode::Fast
            && self.fb.bytes() == self.prev.bytes()
    }

    /// Paint a plate that stands in for the view while the card is read.
    async fn plate(&mut self, request: RenderRequest) {
        let mode = self.planner.mode_for_frame(request, false);
        if !self.unchanged(mode) {
            fw_common::invalidate_touch_frame();
            self.flush(mode, Some(request.orientation), false).await;
            if request.view == AppView::Reading {
                self.planner.record_loading_plate(request, mode);
            } else {
                self.planner.record_render_showing(request, mode, false);
            }
            let mut panel = self.panel.borrow_mut();
            panel.shown = Some(request);
            panel.shows_page = false;
        }
        fw_common::publish_touch_frame(&self.hit_map);
    }

    fn portrait(&self) -> bool {
        self.planner
            .last_request()
            .is_none_or(|last| app_core::is_portrait(last.orientation))
    }
}

/// The storage side of the loop: the firmware's own storage task, over the
/// card in memory.
struct Books {
    card: RamCard,
    task: StorageTask,
    store: Box<ReaderStore>,
    metrics: Box<MetricCache>,
    sync: SyncSession,
}

impl Books {
    fn handle(&mut self, command: StorageCommand, portrait: bool) {
        let command =
            fw_common::current_frontlight_command(command, fw_common::latest_frontlight_change());
        let owed = self.task.handle(
            command,
            &mut self.card,
            &mut Host,
            &mut self.store,
            &mut self.metrics,
            &mut self.sync,
            portrait,
        );
        if let Some(owed) = owed {
            self.task.rescan(
                owed,
                &mut self.card,
                &mut Host,
                &mut self.store,
                &mut self.metrics,
                portrait,
            );
        }
    }

    fn build_owed(&self, planner: &RefreshPlanner) -> Option<OwedWork> {
        owed_work(
            false,
            self.task
                .background_owed(&self.store, planner.last_request())
                && !self.store.text_holds_toc(),
        )
        .filter(|_| library_event_holder().storage_may_run())
    }

    /// Load the list rows or the chapter list `request` draws from.
    fn load_rows(&mut self, request: RenderRequest, context_changed: bool) {
        let portrait = app_core::is_portrait(request.orientation);
        let touch = request.input_model == UiInputModel::TouchFirst;
        let (card, store) = (&mut self.card, &mut *self.store);
        if request.view == AppView::Library {
            if touch {
                let rows = app_core::touch_library_visible_rows(portrait);
                let total = usize::from(store.browse().count());
                let start = app_core::clamp_page_start(
                    usize::from(request.touch_viewport_start),
                    total,
                    rows,
                );
                storage::library_sd::ensure_folder_viewport(
                    card,
                    store,
                    start,
                    rows,
                    request.selection,
                );
            } else {
                storage::library_sd::ensure_folder_page(card, store, request.selection, portrait);
            }
            return;
        }
        if !ReaderSource::from_book_id(request.book_id).is_sd() {
            return;
        }
        let Some(handle) = ReaderStore::selected_book_index(request.book_id) else {
            return;
        };
        let chapters = request.view == AppView::Chapters;
        if !context_changed && !chapters {
            return;
        }
        let row = storage::library_sd::load_reader_entry(card, store, handle);
        let Some(index) = row.filter(|_| chapters) else {
            return;
        };
        if touch {
            book_build::ensure_toc_viewport(
                card,
                store,
                index,
                usize::from(request.touch_viewport_start),
                app_core::touch_toc_visible_rows(portrait),
                request.chapters_expanded,
                true,
            );
        } else {
            book_build::ensure_toc_window(
                card,
                store,
                index,
                request.selection as usize,
                request.chapters_expanded,
                portrait,
            );
        }
    }

    fn draw(&mut self, screen: &mut Screen, request: RenderRequest, shows_images: bool) -> bool {
        // The reader has no font pack: the card holds one book and nothing
        // else, so only pictures send a page to the card.
        let sd_page =
            request.view == AppView::Reading && ReaderSource::from_book_id(request.book_id).is_sd();
        if sd_page && shows_images {
            if let Some(scratch) = self.task.epub_scratch.as_deref_mut() {
                let band = scratch.image_band();
                let (store, metrics) = (&*self.store, &mut *self.metrics);
                let (fb, hit_map) = (&mut *screen.fb, &mut screen.hit_map);
                let drawn = self.card.with_root(|root| {
                    views::render_reader_from_root_with_hit_map(
                        fb,
                        request,
                        store,
                        storage::custom_font::FontCaches {
                            metrics,
                            glyphs: None,
                        },
                        root,
                        band,
                        false,
                        clock_us,
                        hit_map,
                    );
                });
                if drawn.is_ok() {
                    return false;
                }
            }
        }
        let shows_cover = views::render_home_with_cover_and_hit_map(
            &mut self.card,
            &mut screen.fb,
            request,
            &self.store,
            &mut screen.hit_map,
        );
        if !shows_cover {
            views::render_with_hit_map(&mut screen.fb, request, &self.store, &mut screen.hit_map);
        }
        shows_cover
    }
}

fn clock_us() -> u64 {
    Instant::now().as_micros()
}

/// Run the panel and the storage task until the module is dropped.
pub async fn run(card: RamCard, panel: SharedPanel) {
    let mut screen = Screen {
        panel,
        fb: Box::new(Framebuffer::new()),
        prev: Box::new(Framebuffer::new()),
        planner: RefreshPlanner::new(),
        hit_map: HitMap::EMPTY,
    };
    let mut store = Box::new(ReaderStore::new());
    store.init_runtime_defaults();
    let mut books = Books {
        card,
        task: StorageTask::default(),
        store,
        metrics: Box::new(MetricCache::new()),
        sync: SyncSession::default(),
    };
    let mut held_restore = HeldSleepRestore::new();
    let mut frontlight = FrontlightHardwareTracker::new();

    loop {
        if let Some(pair) = frontlight.sync_from_live(fw_common::latest_frontlight_pwm()) {
            screen.panel.borrow_mut().frontlight = pair;
            held_restore.update_frontlight(pair.0, pair.1);
        }
        let restore = if DISPLAY_COMMANDS.is_empty() {
            held_restore.take_for_render()
        } else {
            None
        };
        let is_restore = restore.is_some();
        let incoming = if let Some(request) = restore {
            Either5::First(DisplayCommand::Render(request))
        } else {
            let due = books.build_owed(&screen.planner);
            let attempts = books.task.background_attempts_for(
                &books.store,
                screen.planner.last_request(),
                fw_common::active_type_relayout_request_id(),
            );
            let next = select(
                fw_common::wait_frontlight_pwm_change(
                    frontlight.applied_generation(),
                    frontlight.is_asleep(),
                ),
                select5(
                    DISPLAY_COMMANDS.receive(),
                    storage_command_while_free(false),
                    place_held_library_event(),
                    place_held_display_event(),
                    work_due(due, attempts),
                ),
            );
            match next.await {
                // The next pass picks the new levels up.
                Either::First(_) => continue,
                Either::Second(event) => event,
            }
        };

        match incoming {
            Either5::First(DisplayCommand::Render(request)) => {
                if !is_restore {
                    held_restore.supersede();
                }
                let pair = frontlight.reconcile_for_render(
                    request.frontlight_brightness,
                    request.frontlight_warmth,
                    fw_common::latest_frontlight_pwm(),
                );
                screen.panel.borrow_mut().frontlight = pair;
                let cursor = render(&mut screen, &mut books, &mut frontlight, request).await;
                if is_restore {
                    held_restore.completed();
                } else {
                    let (display_event, power_event) =
                        app_core::display_refresh_outcome(true, cursor, None);
                    send_display_event(&display_event);
                    let _ = POWER_EVENTS.try_send(power_event);
                }
            }
            Either5::First(DisplayCommand::StageNext { .. }) => {}
            Either5::First(DisplayCommand::SetFrontlight { brightness, warmth }) => {
                if let Some(pair) = frontlight.reconcile_for_command(
                    brightness,
                    warmth,
                    fw_common::latest_frontlight_pwm(),
                ) {
                    screen.panel.borrow_mut().frontlight = pair;
                    held_restore.update_frontlight(pair.0, pair.1);
                }
            }
            Either5::First(DisplayCommand::Sleep { generation, .. }) => {
                if fw_common::sleep_is_cancelled(generation).is_some() {
                    continue;
                }
                let request = held_restore
                    .request_for_sleep(screen.planner.last_app_request())
                    .map(|mut req| {
                        if let Some((brightness, warmth)) =
                            frontlight.effective_pair(fw_common::latest_frontlight_pwm())
                        {
                            req.frontlight_brightness = brightness;
                            req.frontlight_warmth = warmth;
                        }
                        req
                    });
                if !sleep(
                    &mut screen,
                    &mut books,
                    &mut held_restore,
                    generation,
                    request,
                )
                .await
                {
                    send_display_event(&DisplayEvent::SleepFailed);
                    POWER_EVENTS
                        .send(PowerEvent::DisplaySleepFailed(generation))
                        .await;
                    continue;
                }
                frontlight.enter_sleep();
                screen.panel.borrow_mut().frontlight = (0, 0);
                send_display_event(&DisplayEvent::Asleep);
                let reason = loop {
                    if let Some(reason) = fw_common::sleep_is_cancelled(generation) {
                        break reason;
                    }
                    fw_common::DISPLAY_RESUME.wait().await;
                };
                // The device restarts here. This module keeps the book open
                // and puts the page back, as a sleep cut short does.
                screen.panel.borrow_mut().asleep = false;
                let light = frontlight.exit_sleep_and_restore(
                    request.map(|req| (req.frontlight_brightness, req.frontlight_warmth)),
                    fw_common::latest_frontlight_pwm(),
                );
                if let Some(pair) = light {
                    screen.panel.borrow_mut().frontlight = pair;
                }
                if let Some(mut request) =
                    app_core::sleep_resume_restore_render(reason, request, false)
                {
                    if let Some((brightness, warmth)) = light {
                        request.frontlight_brightness = brightness;
                        request.frontlight_warmth = warmth;
                    }
                    request.touch_reading_hub =
                        request.touch_reading_hub.with_relayout_pending(false);
                    held_restore.hold(request);
                }
            }
            Either5::Second(command) => {
                if screen.planner.screen_on() {
                    open_plate(&mut screen, &mut books, &command).await;
                }
                let portrait = screen.portrait();
                books.handle(command, portrait);
                note_load(&screen, &books);
            }
            Either5::Third(()) | Either5::Fourth(()) => {}
            Either5::Fifth(()) => {
                let held_off = fw_common::background_work_deferred_by_contact()
                    || (fw_common::type_relayout_work_pending()
                        && !books.task.type_relayout_place_pending(
                            fw_common::active_type_relayout_request_id(),
                        ));
                if !held_off && books.build_owed(&screen.planner).is_some() {
                    books.task.background_step(
                        &mut books.card,
                        &mut Host,
                        &mut books.store,
                        &mut books.metrics,
                        screen.planner.last_request(),
                    );
                    note_load(&screen, &books);
                }
            }
        }
    }
}

async fn render(
    screen: &mut Screen,
    books: &mut Books,
    frontlight: &mut FrontlightHardwareTracker,
    mut request: RenderRequest,
) -> Option<ChapterCursor> {
    let last = screen.planner.last_request();
    let page_turn = last.is_some_and(|shown| app_core::render_is_touch_page_turn(&shown, &request));
    let light_repaint =
        last.is_some_and(|shown| app_core::render_is_hub_light_repaint(&shown, &request));
    let touch_frame_carried = fw_common::fence_touch_frame_for_render(if page_turn {
        fw_common::FrameCarry::PageTurn
    } else if light_repaint {
        fw_common::FrameCarry::HubLight
    } else {
        fw_common::FrameCarry::None
    });
    let context_changed =
        last.map(|last| (last.view, last.book_id)) != Some((request.view, request.book_id));
    books.load_rows(request, context_changed);
    if request.view == AppView::Reading {
        request.footer_percent = books
            .task
            .build_progress(request.book_id)
            .map(proto::progress::JobProgress::percent);
    }

    let shows_images = views::reader_page_has_images(request, &books.store);
    let shows_pictures = views::reader_page_has_pictures(request, &books.store);
    let shows_plate = views::reader_shows_plate(request, &books.store);
    // The page the reader is on stays up through a load too short to notice.
    let deferred = shows_plate
        && views::reader_section_loads_quickly(request, &books.store)
        && screen.planner.screen_on()
        && last.is_some();

    if !deferred {
        let shows_cover = books.draw(screen, request, shows_images);
        let shows_pictures = shows_pictures || shows_cover;
        let mode = if light_repaint {
            screen.planner.mode_for_light_repaint(request)
        } else if shows_cover {
            screen.planner.mode_for_cover_frame(request)
        } else {
            screen.planner.mode_for_frame(request, shows_pictures)
        };
        if screen.unchanged(mode) {
            screen.planner.record_skipped_render(request);
        } else {
            let keep_touch_frame = touch_frame_carried && light_repaint;
            if light_repaint {
                screen
                    .flush_with_light(
                        mode,
                        Some(request.orientation),
                        keep_touch_frame,
                        frontlight,
                    )
                    .await;
            } else {
                screen
                    .flush(mode, Some(request.orientation), keep_touch_frame)
                    .await;
            }
            if shows_plate {
                screen.planner.record_loading_plate(request, mode);
            } else if light_repaint {
                screen.planner.record_light_repaint(request, mode);
            } else {
                screen
                    .planner
                    .record_render_showing(request, mode, shows_pictures);
            }
        }
        if touch_frame_carried {
            fw_common::publish_carried_touch_frame(&screen.hit_map);
        } else {
            fw_common::publish_touch_frame(&screen.hit_map);
        }
        let mut panel = screen.panel.borrow_mut();
        panel.shown = Some(request);
        panel.shows_page = request.view == AppView::Reading
            && !shows_plate
            && books.store.reader_status() == BookLoadStatus::Ready;
    }

    if request.view != AppView::Reading {
        return None;
    }
    book_build::track_reading_chapter(&mut books.card, request.page, &mut books.store).map(
        |current_chapter| ChapterCursor {
            book_id: request.book_id,
            page: request.page,
            current_chapter,
        },
    )
}

/// The plate a slow open shows before the card is read.
async fn open_plate(screen: &mut Screen, books: &mut Books, command: &StorageCommand) {
    use app_core::storage_loop::{OpenAction, OpenSequence};
    let opens = OpenSequence::begin(
        command,
        LATEST_READER_REQUEST_ID.load(Ordering::Relaxed),
        books.store.catalog_epoch(),
    )
    .is_some_and(|open| !matches!(open.next(), OpenAction::Refuse { .. }));
    if !opens {
        return;
    }
    match views::open_loading_plate_request_for_touch_display(
        command,
        &mut books.card,
        &books.store,
        &screen.planner,
    ) {
        OpenPlate::BookOpen(request) => {
            views::render_with_hit_map(&mut screen.fb, request, &books.store, &mut screen.hit_map);
            screen.plate(request).await;
        }
        OpenPlate::TypeRelayout(request) => {
            let (_, shows_images) = views::pending_type_plate_reads_card(request, &books.store);
            let _ = books.draw(screen, request, shows_images);
            screen.plate(request).await;
        }
        OpenPlate::None => {}
    }
}

/// Save what is owed and draw the sleep screen. False when the save failed.
async fn sleep(
    screen: &mut Screen,
    books: &mut Books,
    held_restore: &mut HeldSleepRestore,
    generation: u32,
    request: Option<RenderRequest>,
) -> bool {
    let mut sequence = SleepSequence::new(STORAGE_COMMANDS.capacity());
    while library_event_holder().sleep_may_proceed() {
        match sequence.next() {
            SleepAction::TakeQueued => match STORAGE_COMMANDS.try_receive() {
                Err(_) => sequence.queue_empty(),
                Ok(command) => match sequence.drained(&command) {
                    Drained::Apply => {
                        let portrait = screen.portrait();
                        let command = fw_common::current_frontlight_command(
                            command,
                            fw_common::latest_frontlight_change(),
                        );
                        let owed = books.task.handle(
                            command,
                            &mut books.card,
                            &mut Host,
                            &mut books.store,
                            &mut books.metrics,
                            &mut books.sync,
                            portrait,
                        );
                        if let Some(owed) = owed {
                            books.task.abandon_rescan(owed, &mut Host);
                        }
                        sequence.applied();
                    }
                    Drained::RequeueAndRefuse => {
                        sequence.requeued(STORAGE_COMMANDS.try_send(command).is_ok());
                    }
                },
            },
            SleepAction::FlushProgress => {
                let stored = books
                    .task
                    .flush_pending_progress(&mut books.card, &mut books.store);
                sequence.flushed(stored);
            }
            SleepAction::Refuse(_) => return false,
            SleepAction::Proceed => break,
        }
    }
    if !library_event_holder().sleep_may_proceed()
        || fw_common::sleep_is_cancelled(generation).is_some()
    {
        return false;
    }
    held_restore.supersede();
    fw_common::invalidate_touch_frame();
    match request {
        Some(request) => {
            views::render_sleep_from_card(&mut books.card, &mut screen.fb, request, &books.store);
        }
        None => views::render_sleep_blank(&mut screen.fb),
    }
    screen.panel.borrow_mut().asleep = true;
    screen.flush(RefreshMode::Full, None, false).await;
    screen.planner.record_sleep(true);
    screen.planner.hold_sleep_frame();
    true
}

fn note_load(screen: &Screen, books: &Books) {
    screen.panel.borrow_mut().fault =
        (books.store.reader_status() == BookLoadStatus::Error).then(|| books.store.reader_fault());
}

async fn work_due(work: Option<OwedWork>, attempts: u8) {
    match work {
        Some(work) => {
            Timer::after(Duration::from_millis(owed_work_delay_ms(work, attempts))).await;
        }
        None => core::future::pending().await,
    }
}

/// What the storage task asks of the firmware, answered as `fw-s3` does.
struct Host;

impl storage::task::Host for Host {
    fn send(&mut self, event: &LibraryEvent) {
        send_library_event(event);
    }

    fn send_required(&mut self, event: &LibraryEvent) {
        send_required_library_event(event);
    }

    fn send_loaded(&mut self, event: &LibraryEvent) {
        send_required_library_event(event);
    }

    fn active_type_relayout_request_id(&self) -> Option<u32> {
        fw_common::active_type_relayout_request_id()
    }

    fn latest_reader_request_id(&self) -> u32 {
        LATEST_READER_REQUEST_ID.load(Ordering::Relaxed)
    }

    fn button_presses(&self) -> u32 {
        fw_common::BUTTON_PRESSES.load(Ordering::Relaxed)
    }

    fn waiting_on_pick(&self, request_id: u32) -> bool {
        LIBRARY_BROWSE_REQUEST_ID.load(Ordering::Relaxed) == request_id
    }

    fn requeue(&mut self, command: StorageCommand) {
        let _ = STORAGE_COMMANDS.try_send(command);
    }

    fn ensure_scratch<'s>(
        &mut self,
        slot: &'s mut Option<&'static mut ReaderCacheScratch<'static>>,
    ) -> &'s mut ReaderCacheScratch<'static> {
        slot.get_or_insert_with(new_scratch)
    }

    // No radio here, so nothing saves a network or asks for its memory.
    fn network_saved(&mut self, _ssid: app_core::WifiSsid) {}

    fn wifi_storage_result(&mut self, _confirmed: bool) {}

    fn grant_sync_loan(
        &mut self,
        _card: &mut impl Card,
        _scratch: &'static mut ReaderCacheScratch<'static>,
    ) {
    }

    fn refuse_sync_loan(&mut self) {}
}

/// The build's working buffers, which live as long as the module does.
fn new_scratch() -> &'static mut ReaderCacheScratch<'static> {
    let zip = Box::leak(Box::new(proto::epub::ZipInflateScratch::new()));
    zip.prepare(Box::leak(Box::new(proto::epub::DecompressorOxide::new())));
    Box::leak(Box::new(ReaderCacheScratch::new(
        Box::leak(Box::new([0; reader_cache::READER_TAIL_SCRATCH])),
        Box::leak(Box::new([0; reader_cache::READER_HEADER_SCRATCH])),
        Box::leak(Box::new([0; proto::epub::MAX_ENTRY_NAME_BYTES])),
        Box::leak(Box::new([0; reader_cache::READER_COMPRESSED_SCRATCH])),
        Box::leak(Box::new([0; reader_cache::READER_CONTAINER_SCRATCH])),
        Box::leak(Box::new([0; reader_cache::READER_OPF_SCRATCH])),
        Box::leak(Box::new([0; reader_cache::READER_XHTML_SCRATCH])),
        zip,
    )))
}
