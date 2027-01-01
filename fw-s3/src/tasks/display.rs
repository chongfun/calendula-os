use core::task::Waker;

use crate::board::{BoardFrontlight, BoardMedia, BoardPanel, BoardProbe};
use app_core::storage_loop::{
    loop_arm, owed_work, owed_work_delay_ms, Drained, LoopArm, OpenAction, OpenSequence, OwedWork,
    SleepAction, SleepRefusal, SleepSequence,
};
use app_core::{
    AppView, ChapterCursor, DisplayCommand, DisplayEvent, LibraryEvent, PowerEvent, RefreshPlanner,
    RenderRequest, SleepResume, SyncSession,
};
use core::sync::atomic::Ordering;
use display::epd::RefreshMode;
use display::fb::Framebuffer;
use embassy_futures::select::{select, select5, Either, Either5};
use embassy_time::{Duration, Instant};
use fw_common::board::FrontlightControl;
pub(crate) use fw_common::send_display_event;
use fw_common::{
    library_event_holder, own_waker, place_held_display_event, place_held_library_event,
    poll_to_completion, send_library_event, send_required_library_event,
    storage_command_while_free, HeldSleepRestore, ReaderSource, StorageCommand, DISPLAY_COMMANDS,
    LATEST_READER_REQUEST_ID, LIBRARY_BROWSE_REQUEST_ID, POWER_EVENTS, STORAGE_COMMANDS,
};
use reader_cache::store::ReaderStore;
use reader_cache::{
    READER_COMPRESSED_SCRATCH, READER_CONTAINER_SCRATCH, READER_HEADER_SCRATCH, READER_OPF_SCRATCH,
    READER_TAIL_SCRATCH, READER_XHTML_SCRATCH,
};
use static_cell::ConstStaticCell;
use storage::book_build::{self, ReaderCacheScratch};
#[cfg(feature = "x4-pro")]
use storage::outline_fonts::{OutlineFonts, Tones, LOADED_BYTES};
use storage::task::OwedRescan;
use storage::views::{
    open_loading_plate_request_for_touch_display, rescan_plate_request,
    sleep_request_from_saved_state, OpenPlate,
};

static EPUB_TAIL: ConstStaticCell<[u8; READER_TAIL_SCRATCH]> =
    ConstStaticCell::new([0; READER_TAIL_SCRATCH]);
static EPUB_HEADER: ConstStaticCell<[u8; READER_HEADER_SCRATCH]> =
    ConstStaticCell::new([0; READER_HEADER_SCRATCH]);
static EPUB_NAME: ConstStaticCell<[u8; proto::epub::MAX_ENTRY_NAME_BYTES]> =
    ConstStaticCell::new([0; proto::epub::MAX_ENTRY_NAME_BYTES]);
static EPUB_COMPRESSED: ConstStaticCell<[u8; READER_COMPRESSED_SCRATCH]> =
    ConstStaticCell::new([0; READER_COMPRESSED_SCRATCH]);
static EPUB_CONTAINER: ConstStaticCell<[u8; READER_CONTAINER_SCRATCH]> =
    ConstStaticCell::new([0; READER_CONTAINER_SCRATCH]);
static EPUB_OPF: ConstStaticCell<[u8; READER_OPF_SCRATCH]> =
    ConstStaticCell::new([0; READER_OPF_SCRATCH]);
static EPUB_XHTML: ConstStaticCell<[u8; READER_XHTML_SCRATCH]> =
    ConstStaticCell::new([0; READER_XHTML_SCRATCH]);
static EPUB_ZIP_INFLATE: ConstStaticCell<proto::epub::ZipInflateScratch> =
    ConstStaticCell::new(proto::epub::ZipInflateScratch::new());
static EPUB_DECOMPRESSOR: static_cell::StaticCell<proto::epub::DecompressorOxide> =
    static_cell::StaticCell::new();
static EPUB_SCRATCH: static_cell::StaticCell<ReaderCacheScratch<'static>> =
    static_cell::StaticCell::new();

#[inline(never)]
pub(crate) fn init_epub_scratch() -> &'static mut ReaderCacheScratch<'static> {
    let zip_ref = EPUB_ZIP_INFLATE.take();
    zip_ref.prepare(EPUB_DECOMPRESSOR.init(proto::epub::DecompressorOxide::new()));
    EPUB_SCRATCH.init(ReaderCacheScratch::new(
        EPUB_TAIL.take(),
        EPUB_HEADER.take(),
        EPUB_NAME.take(),
        EPUB_COMPRESSED.take(),
        EPUB_CONTAINER.take(),
        EPUB_OPF.take(),
        EPUB_XHTML.take(),
        zip_ref,
    ))
}

#[embassy_executor::task]
pub async fn run(
    mut media: BoardMedia,
    mut frontlight: BoardFrontlight,
    mut woke_on_sleep_screen: Option<crate::sleep_marker::SleepScreen>,
    probe_diag: BoardProbe,
    scratch: &'static mut ReaderCacheScratch<'static>,
    gray_planes: Option<[&'static mut Framebuffer; 2]>,
) {
    esp_println::println!("s3-display: started t_ms={}", Instant::now().as_millis());

    static FB: static_cell::StaticCell<Framebuffer> = static_cell::StaticCell::new();
    let fb = FB.init(Framebuffer::new());
    let prev_fb = crate::sync_mem::take_prev_fb().expect("prev_fb claimed once");
    // PSRAM holds both the planes and the card's TTF and OTF fonts.
    #[cfg(any(feature = "x4-pro", feature = "font-selftest"))]
    let has_psram = gray_planes.is_some();
    #[cfg(all(feature = "sticky", feature = "bench-selftest"))]
    let gray_planes = media.lend_bench_frames(gray_planes);
    // Reading pages come out in gray only when the frames can hold it.
    if let Some([drawn, shown]) = gray_planes.filter(|_| media.can_show_gray()) {
        fb.attach_gray(drawn);
        prev_fb.attach_gray(shown);
    }
    esp_println::println!("s3-display: gray text {}", fb.can_hold_gray());

    let mut sync_session = SyncSession::default();
    let mut storage_task = storage::task::StorageTask::default();
    storage_task.epub_scratch = Some(scratch);
    let mut owed_rescan: Option<OwedRescan> = None;
    let mut refresh_planner =
        RefreshPlanner::new().with_panel_shows_sleep_screen(woke_on_sleep_screen.is_some());
    bench_log!(
        "bench: wake sleep_screen={} reading={}",
        woke_on_sleep_screen.is_some(),
        woke_on_sleep_screen.is_some_and(|screen| screen.reading),
    );

    static SD_LIBRARY: ConstStaticCell<ReaderStore> = ConstStaticCell::new(ReaderStore::new());
    let sd_library = SD_LIBRARY.take();
    sd_library.init_runtime_defaults();

    static FONT_METRICS: ConstStaticCell<storage::custom_font::MetricCache> =
        ConstStaticCell::new(storage::custom_font::MetricCache::new());
    let font_metrics = FONT_METRICS.take();
    // Glyph bitmaps read for one page are still held for the next.
    static FONT_GLYPHS: ConstStaticCell<storage::custom_font::GlyphCache> =
        ConstStaticCell::new(storage::custom_font::GlyphCache::new());
    let font_glyphs = FONT_GLYPHS.take();

    static DISPLAY_HIT_MAP: ConstStaticCell<ui::hit_map::HitMap> =
        ConstStaticCell::new(ui::hit_map::HitMap::EMPTY);
    let hit_map = DISPLAY_HIT_MAP.take();

    // The app queues this load before it first waits, so the boot can do the
    // load in the same card session as the update check.
    let first = STORAGE_COMMANDS.receive().await;
    let mut check = UpdateCheck {
        probe_diag: &probe_diag,
        outcome: None,
    };
    let went_on = storage_task.boot(
        &mut media.card(),
        &mut FwHost,
        sd_library,
        font_metrics,
        last_portrait(&refresh_planner),
        woke_on_sleep_screen.is_some_and(|screen| screen.reading),
        &mut check,
    );
    if !went_on {
        esp_println::println!("s3-display: {:?}; resetting", check.outcome);
        embassy_time::Timer::after(Duration::from_millis(50)).await;
        esp_hal::system::software_reset();
    }
    if check.outcome.is_none() {
        esp_println::println!("s3-display: no card; update check and probe report skipped");
    }
    if !matches!(first, StorageCommand::LoadCatalogCache) {
        storage::task::Host::requeue(&mut FwHost, first);
    }

    #[cfg(feature = "ota-selftest")]
    if crate::ota_update::run_selftest() {
        esp_println::println!("s3-selftest: staged; resetting");
        embassy_time::Timer::after(Duration::from_millis(50)).await;
        esp_hal::system::software_reset();
    }

    // This forgets a crash, so it comes after an update could have reset.
    #[cfg(feature = "x4-pro")]
    font_metrics.use_outline_fonts(card_fonts(has_psram, fb.can_hold_gray()));

    #[cfg(feature = "font-selftest")]
    if has_psram {
        crate::font_selftest::run(&mut media);
    }

    let mut held_restore = HeldSleepRestore::new();
    let mut frontlight_tracker = fw_common::FrontlightHardwareTracker::new();
    // Sleep interrupted an upload session while this task was its sole
    // DISPLAY_COMMANDS receiver. Preserve the sleep until the queued
    // commands are drained rather than evicting any render acknowledgement.
    let mut pending_upload_sleep: Option<DisplayCommand> = None;
    let mut shown_has_images = false;

    loop {
        if let Some((brightness, warmth)) =
            frontlight_tracker.sync_from_live(fw_common::latest_frontlight_pwm())
        {
            frontlight.set(brightness, warmth);
            held_restore.update_frontlight(brightness, warmth);
        }
        let (incoming, is_restore) = if DISPLAY_COMMANDS.is_empty() {
            if let Some(sleep) =
                fw_common::take_deferred_display_sleep(true, &mut pending_upload_sleep)
            {
                (Either5::First(sleep), false)
            } else if let Some(req) = held_restore.take_for_render() {
                esp_println::println!("s3-display: rendering held restore");
                (Either5::First(DisplayCommand::Render(req)), true)
            } else {
                let due = owed_work(
                    owed_rescan.is_some(),
                    slice_owed(&storage_task, sd_library, &refresh_planner, font_metrics),
                )
                .filter(|_| !sync_session.active() && library_event_holder().storage_may_run());

                match fw_common::display_idle_wait!(
                    select(
                        fw_common::wait_frontlight_pwm_change(
                            frontlight_tracker.applied_generation(),
                            frontlight_tracker.is_asleep(),
                        ),
                        select5(
                            DISPLAY_COMMANDS.receive(),
                            storage_command_while_free(owed_rescan.is_some()),
                            place_held_library_event(),
                            place_held_display_event(),
                            owed_work_due(
                                due,
                                storage_task.background_attempts_for(
                                    sd_library,
                                    refresh_planner.last_request(),
                                    fw_common::active_type_relayout_request_id(),
                                ),
                            ),
                        ),
                    ),
                    // For a bench frame dump: the frame the panel was last given.
                    !sync_session.active(),
                    prev_fb.frame_width(),
                    prev_fb.frame_height(),
                    |x, y| {
                        use fw_common::bench_remote::Shade;
                        prev_fb
                            .frame()
                            .map_to_native(x, y)
                            .map_or(Shade::White, |(nx, ny)| {
                                let gray = prev_fb.gray_plane();
                                Shade::of(
                                    prev_fb.native_pixel(nx, ny),
                                    gray.is_some_and(|gray| !gray.native_pixel(nx, ny)),
                                )
                            })
                    },
                )
                .await
                {
                    Either::First(target) => {
                        if let Some((brightness, warmth)) =
                            frontlight_tracker.sync_from_live(target)
                        {
                            frontlight.set(brightness, warmth);
                            held_restore.update_frontlight(brightness, warmth);
                        }
                        continue;
                    }
                    Either::Second(ev) => (ev, false),
                }
            }
        } else {
            // An unrelated queued command, such as SetFrontlight, cannot
            // replace the sleep frame. Drain DISPLAY_COMMANDS first so a queued
            // Render/Sleep supersedes any held restore or SetFrontlight updates
            // it before it paints.
            let due = owed_work(
                owed_rescan.is_some(),
                slice_owed(&storage_task, sd_library, &refresh_planner, font_metrics),
            )
            .filter(|_| !sync_session.active() && library_event_holder().storage_may_run());

            match select(
                fw_common::wait_frontlight_pwm_change(
                    frontlight_tracker.applied_generation(),
                    frontlight_tracker.is_asleep(),
                ),
                select5(
                    DISPLAY_COMMANDS.receive(),
                    storage_command_while_free(owed_rescan.is_some()),
                    place_held_library_event(),
                    place_held_display_event(),
                    owed_work_due(
                        due,
                        storage_task
                            .background_attempts(sd_library, refresh_planner.last_request()),
                    ),
                ),
            )
            .await
            {
                Either::First(target) => {
                    if let Some((brightness, warmth)) = frontlight_tracker.sync_from_live(target) {
                        frontlight.set(brightness, warmth);
                        held_restore.update_frontlight(brightness, warmth);
                    }
                    continue;
                }
                Either::Second(ev) => (ev, false),
            }
        };

        let owed_due_for_fifth = owed_work(
            owed_rescan.is_some(),
            slice_owed(&storage_task, sd_library, &refresh_planner, font_metrics),
        )
        .filter(|_| !sync_session.active() && library_event_holder().storage_may_run());

        match incoming {
            Either5::Fifth(()) => match owed_due_for_fifth {
                Some(OwedWork::Rescan) => {
                    if let Some(owed) = owed_rescan.take() {
                        let portrait = last_portrait(&refresh_planner);
                        let mut painter = RescanPainter {
                            fb,
                            prev_fb,
                            refresh_planner: &mut refresh_planner,
                            hit_map,
                            request_id: owed.request_id(),
                            waker: own_waker().await,
                        };
                        media.with_reporting_card(&mut painter, |card| {
                            storage_task.rescan(
                                owed,
                                card,
                                &mut FwHost,
                                sd_library,
                                font_metrics,
                                portrait,
                            );
                        });
                    }
                }
                Some(OwedWork::BuildSlice)
                    if !fw_common::background_work_deferred_by_contact()
                        && (!fw_common::type_relayout_work_pending()
                            || storage_task.type_relayout_place_pending(
                                fw_common::active_type_relayout_request_id(),
                            )) =>
                {
                    if storage_task.background_owed(sd_library, refresh_planner.last_request()) {
                        storage_task.background_step(
                            &mut media.card(),
                            &mut FwHost,
                            sd_library,
                            font_metrics,
                            refresh_planner.last_request(),
                        );
                    } else {
                        #[cfg(feature = "x4-pro")]
                        font_metrics.draw_letters_ahead(|| {
                            fw_common::BUTTON_PRESSES.load(Ordering::Relaxed)
                        });
                    }
                }
                Some(OwedWork::BuildSlice) | None => {}
            },
            Either5::Third(()) | Either5::Fourth(()) => {}
            Either5::First(DisplayCommand::StageNext { .. }) => {}
            Either5::First(DisplayCommand::SetFrontlight { brightness, warmth }) => {
                if let Some((b, w)) = frontlight_tracker.reconcile_for_command(
                    brightness,
                    warmth,
                    fw_common::latest_frontlight_pwm(),
                ) {
                    frontlight.set(b, w);
                    // A held sleep-restore frame was frozen before this toggle.
                    // Keep its PWM fields current so restoring the pixels does
                    // not undo the frontlight change that cancelled sleep.
                    held_restore.update_frontlight(b, w);
                }
            }
            Either5::First(DisplayCommand::Render(mut request)) => {
                let dequeued_at_ms = Instant::now().as_millis();
                if !is_restore && held_restore.supersede() {
                    esp_println::println!("s3-display: held restore superseded by render");
                }
                // Touches while a panel update is in progress must not
                // dispatch actions from either the stale or incoming frame.
                // A page turn is the exception: both pages have the same
                // zones, so the frame is carried and a tap turns again.
                let page_turn = refresh_planner
                    .last_request()
                    .is_some_and(|shown| app_core::render_is_touch_page_turn(&shown, &request));
                // The hub over itself with only the light changed keeps its
                // frame too, so a drag on a light track outlasts the repaint.
                let light_repaint = refresh_planner
                    .last_request()
                    .is_some_and(|shown| app_core::render_is_hub_light_repaint(&shown, &request));
                let touch_frame_carried = fw_common::fence_touch_frame_for_render(if page_turn {
                    fw_common::FrameCarry::PageTurn
                } else if light_repaint {
                    fw_common::FrameCarry::HubLight
                } else {
                    fw_common::FrameCarry::None
                });
                crate::input::set_physical_button_context(&request);
                let (b, w) = frontlight_tracker.reconcile_for_render(
                    request.frontlight_brightness,
                    request.frontlight_warmth,
                    fw_common::latest_frontlight_pwm(),
                );
                frontlight.set(b, w);

                let content_context_changed = refresh_planner
                    .last_request()
                    .map(|last| (last.view, last.book_id))
                    != Some((request.view, request.book_id));

                if !sync_session.active() {
                    let portrait = app_core::is_portrait(request.orientation);
                    // The Type sheet names the typeface. One pack's name is
                    // kept.
                    if request.font_family == display::font::FontFamily::Custom {
                        storage::book_build::load_font_pack_name(
                            &mut media.card(),
                            sd_library,
                            font_metrics,
                            request.font_pack,
                        );
                    }
                    if request.view == AppView::Library {
                        if request.input_model == app_core::UiInputModel::TouchFirst {
                            let rows = app_core::touch_library_visible_rows(portrait);
                            let total = usize::from(sd_library.browse().count());
                            let start = app_core::clamp_page_start(
                                usize::from(request.touch_viewport_start),
                                total,
                                rows,
                            );
                            storage::library_sd::ensure_folder_viewport(
                                &mut media.card(),
                                sd_library,
                                start,
                                rows,
                                request.selection,
                            );
                        } else {
                            storage::library_sd::ensure_folder_page(
                                &mut media.card(),
                                sd_library,
                                request.selection,
                                portrait,
                            );
                        }
                    } else if ReaderSource::from_book_id(request.book_id).is_sd() {
                        if let Some(handle) = ReaderStore::selected_book_index(request.book_id) {
                            let chapters = request.view == AppView::Chapters;
                            if content_context_changed || chapters {
                                let row = storage::library_sd::load_reader_entry(
                                    &mut media.card(),
                                    sd_library,
                                    handle,
                                );
                                if let Some(index) = row.filter(|_| chapters) {
                                    if request.input_model == app_core::UiInputModel::TouchFirst {
                                        book_build::ensure_toc_viewport(
                                            &mut media.card(),
                                            sd_library,
                                            index,
                                            usize::from(request.touch_viewport_start),
                                            app_core::touch_toc_visible_rows(portrait),
                                            request.chapters_expanded,
                                            true,
                                        );
                                    } else {
                                        book_build::ensure_toc_window(
                                            &mut media.card(),
                                            sd_library,
                                            index,
                                            request.selection as usize,
                                            request.chapters_expanded,
                                            portrait,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                if request.view == AppView::Reading {
                    request.footer_percent = storage_task
                        .build_progress(request.book_id)
                        .map(proto::progress::JobProgress::percent);
                }

                let shows_images = crate::views::reader_page_has_images(request, sd_library);
                let shows_pictures = crate::views::reader_page_has_pictures(request, sd_library);
                let shows_plate = crate::views::reader_shows_plate(request, sd_library);
                let deferred = shows_plate
                    && crate::views::reader_section_loads_quickly(request, sd_library)
                    && refresh_planner.screen_on()
                    && refresh_planner.last_request().is_some();

                let layout_start = Instant::now();
                let mut shows_cover = false;
                if !render_reader_from_card(
                    &mut media,
                    fb,
                    request,
                    sd_library,
                    storage::custom_font::FontCaches {
                        metrics: &mut *font_metrics,
                        glyphs: Some(&mut *font_glyphs),
                    },
                    &mut storage_task.epub_scratch,
                    shows_images,
                    hit_map,
                ) {
                    // Home with the book's cover reads its thumbnail from
                    // the card, which a wireless session has to itself.
                    shows_cover = !sync_session.active()
                        && storage::views::render_home_with_cover_and_hit_map(
                            &mut media.card(),
                            fb,
                            request,
                            sd_library,
                            hit_map,
                        );
                    if !shows_cover {
                        crate::views::render_with_hit_map(fb, request, sd_library, hit_map);
                    }
                    if !sync_session.active()
                        && crate::views::settings_custom_preview_on_card(request, sd_library)
                    {
                        // A wireless session has the memory letters would go to.
                        #[cfg(feature = "x4-pro")]
                        if storage_task.epub_scratch.is_some() {
                            storage::views::prepare_letters(
                                &mut media.card(),
                                request,
                                sd_library,
                                font_metrics,
                            );
                        }
                        render_settings_custom_preview_from_card(
                            &mut media,
                            fb,
                            request,
                            sd_library,
                            font_metrics,
                            font_glyphs,
                        );
                    }
                }
                let layout_ms = layout_start.elapsed().as_millis();
                // A cover is a picture too, drawn from the card.
                let shows_images = shows_images || shows_cover;
                let shows_pictures = shows_pictures || shows_cover;

                if !refresh_planner.screen_on() && refresh_planner.last_request().is_none() {
                    esp_println::println!("s3-display: wake init start");
                    if let Err(err) = media.init_panel().await {
                        esp_println::println!("s3-display: wake init failed={:?}", err);
                        refresh_planner.record_failure();
                        if is_restore {
                            recover_failed_restore(request, &mut held_restore).await;
                        } else {
                            let (display_event, power_event) =
                                app_core::display_refresh_outcome(false, None, None);
                            send_display_event(&display_event);
                            let _ = POWER_EVENTS.try_send(power_event);
                        }
                        continue;
                    }
                }

                let waking = refresh_planner.panel_shows_sleep_screen();
                if let Some(screen) = woke_on_sleep_screen.take() {
                    if waking {
                        hold_woken_sleep_frame(
                            screen,
                            &mut media,
                            prev_fb,
                            request,
                            sd_library,
                            &mut refresh_planner,
                        );
                    }
                }
                // Wake now takes FastClean or Full, neither of which needs
                // the old frame prestaged in controller RAM.
                let gray = fb.gray_plane().is_some();
                let mode = if light_repaint {
                    refresh_planner.mode_for_light_repaint(request)
                } else if shows_cover {
                    let mode = refresh_planner.mode_for_cover_frame(request);
                    if gray {
                        refresh_planner.mode_for_gray(mode)
                    } else {
                        mode
                    }
                } else if gray {
                    refresh_planner.mode_for_gray_frame(request, shows_pictures)
                } else {
                    refresh_planner.mode_for_frame(request, shows_pictures)
                };
                if deferred {
                    fb.copy_from(prev_fb);
                }
                let skipped = deferred
                    || (refresh_planner.screen_on()
                        && refresh_planner.last_request().is_some()
                        && mode == RefreshMode::Fast
                        && fb.same_as(prev_fb));

                let flush_start = Instant::now();
                let flushed = if skipped {
                    Ok(mode)
                } else if light_repaint {
                    // The finger keeps moving while the rows repaint, so the
                    // light follows it through the panel update.
                    let mut flush = core::pin::pin!(media.flush(fb, prev_fb, mode, false, false));
                    loop {
                        let light = fw_common::wait_frontlight_pwm_change(
                            frontlight_tracker.applied_generation(),
                            frontlight_tracker.is_asleep(),
                        );
                        match select(flush.as_mut(), light).await {
                            Either::First(flushed) => break flushed,
                            Either::Second(target) => {
                                if let Some((b, w)) = frontlight_tracker.sync_from_live(target) {
                                    frontlight.set(b, w);
                                }
                            }
                        }
                    }
                } else {
                    media.flush(fb, prev_fb, mode, false, false).await
                };

                if let Ok(effective_mode) = flushed {
                    if is_restore {
                        held_restore.completed();
                    }
                    if deferred {
                    } else if touch_frame_carried {
                        fw_common::publish_carried_touch_frame(hit_map);
                    } else {
                        fw_common::publish_touch_frame(hit_map);
                    }
                    let flush_ms = flush_start.elapsed().as_millis();
                    if !deferred {
                        shown_has_images = shows_images;
                    }
                    if deferred {
                    } else if skipped {
                        refresh_planner.record_skipped_render(request);
                    } else {
                        // A normal Reading render can draw the loading plate
                        // too, not just the storage-driven flush_plate path.
                        // Keep that fact until the real page replaces it.
                        let counted = counted_mode(mode, effective_mode);
                        if shows_plate {
                            refresh_planner.record_loading_plate(request, counted);
                        } else if light_repaint {
                            refresh_planner.record_light_repaint(request, counted);
                        } else {
                            refresh_planner.record_render_showing(request, counted, shows_pictures);
                        }
                        prev_fb.copy_from(fb);
                    }
                    let chapter_cursor = if request.view == AppView::Reading {
                        book_build::track_reading_chapter(
                            &mut media.card(),
                            request.page,
                            sd_library,
                        )
                        .map(|current_chapter| ChapterCursor {
                            book_id: request.book_id,
                            page: request.page,
                            current_chapter,
                        })
                    } else {
                        None
                    };
                    let settled_at_ms = Instant::now().as_millis();
                    let firmware_prompt =
                        (!deferred).then(|| request.firmware_prompt_id()).flatten();
                    if is_restore {
                        if let Some(prompt_id) = firmware_prompt {
                            send_display_event(&DisplayEvent::FirmwarePromptShown(prompt_id));
                        }
                    } else {
                        let (display_event, power_event) = app_core::display_refresh_outcome(
                            true,
                            chapter_cursor,
                            firmware_prompt,
                        );
                        send_display_event(&display_event);
                        let _ = POWER_EVENTS.try_send(power_event);
                    }
                    bench_log!(
                        "bench: render view={:?} mode={:?} effective_mode={:?} page={} chapter={} staged={} stage={} layout_ms={} flush_ms={} req_ms={} deq_ms={} t_ms={} skipped={} pictures={} plate={}",
                        request.view,
                        mode,
                        effective_mode,
                        request.page,
                        request.chapter,
                        false,
                        "off",
                        layout_ms,
                        flush_ms,
                        request.requested_at_ms,
                        dequeued_at_ms,
                        settled_at_ms,
                        skipped,
                        shows_pictures,
                        shows_plate,
                    );
                    if !skipped {
                        bench_log!(
                            "s3-display: flush ok view={:?} mode={:?} t_ms={}",
                            request.view,
                            mode,
                            flush_ms,
                        );
                        let _ = media.prestage_frame(prev_fb).await;
                    }
                } else {
                    refresh_planner.record_failure();
                    esp_println::println!(
                        "s3-display: flush err view={:?} mode={:?}",
                        request.view,
                        mode,
                    );
                    if is_restore {
                        recover_failed_restore(request, &mut held_restore).await;
                    } else {
                        let (display_event, power_event) =
                            app_core::display_refresh_outcome(false, None, None);
                        send_display_event(&display_event);
                        let _ = POWER_EVENTS.try_send(power_event);
                    }
                }
            }
            Either5::First(DisplayCommand::Sleep { generation, .. }) => {
                if let Some(reason) = fw_common::sleep_is_cancelled(generation) {
                    esp_println::println!(
                        "s3-display: sleep gen={} cancelled ({:?})",
                        generation,
                        reason
                    );
                    continue;
                }

                if let Some(owed) = owed_rescan.take() {
                    storage_task.abandon_rescan(owed, &mut FwHost);
                }

                let mut sleep = SleepSequence::new(STORAGE_COMMANDS.capacity());
                let mut may_keep_draining = library_event_holder().sleep_may_proceed();
                let refusal = loop {
                    if !may_keep_draining {
                        break None;
                    }
                    match sleep.next() {
                        SleepAction::TakeQueued => match STORAGE_COMMANDS.try_receive() {
                            Err(_) => sleep.queue_empty(),
                            Ok(command) => match sleep.drained(&command) {
                                Drained::Apply => {
                                    let portrait = last_portrait(&refresh_planner);
                                    let command = fw_common::current_frontlight_command(
                                        command,
                                        fw_common::latest_frontlight_change(),
                                    );
                                    let owed = storage_task.handle(
                                        command,
                                        &mut media.card(),
                                        &mut FwHost,
                                        sd_library,
                                        font_metrics,
                                        &mut sync_session,
                                        portrait,
                                    );
                                    if let Some(owed) = owed {
                                        storage_task.abandon_rescan(owed, &mut FwHost);
                                    }
                                    sleep.applied();
                                    may_keep_draining = library_event_holder().sleep_may_proceed();
                                }
                                Drained::RequeueAndRefuse => {
                                    sleep.requeued(STORAGE_COMMANDS.try_send(command).is_ok());
                                }
                            },
                        },
                        SleepAction::FlushProgress => {
                            let stored =
                                storage_task.flush_pending_progress(&mut media.card(), sd_library);
                            sleep.flushed(stored);
                        }
                        SleepAction::Refuse(refusal) => break Some(refusal),
                        SleepAction::Proceed => break None,
                    }
                };

                let sleep_holds_an_event =
                    refusal.is_none() && !library_event_holder().sleep_may_proceed();
                if refusal.is_some() || sleep_holds_an_event {
                    if let Some(r) = refusal {
                        match r {
                            SleepRefusal::UploadQueued => {
                                esp_println::println!("s3-display: sleep deferred; upload queued");
                            }
                            SleepRefusal::UploadLost => {
                                esp_println::println!("s3-display: sleep deferred; upload lost");
                            }
                            SleepRefusal::ProgressUnwritten => {
                                esp_println::println!(
                                    "s3-display: sleep deferred; progress or frontlight unwritten"
                                );
                            }
                        }
                    }
                    send_display_event(&DisplayEvent::SleepFailed);
                    send_required_power_event(PowerEvent::DisplaySleepFailed(generation)).await;
                    continue;
                }

                let panel_ready =
                    if !refresh_planner.screen_on() && refresh_planner.last_request().is_none() {
                        match media.init_panel().await {
                            Ok(()) => true,
                            Err(err) => {
                                esp_println::println!("s3-display: sleep init err={:?}", err);
                                false
                            }
                        }
                    } else {
                        true
                    };

                let request = held_restore
                    .request_for_sleep(refresh_planner.last_app_request())
                    .or_else(|| {
                        sleep_request_from_saved_state(
                            &mut media.card(),
                            sd_library,
                            storage_task.pending_progress.as_ref(),
                            true,
                        )
                    })
                    .map(|mut req| {
                        // Stamp the latest applied frontlight setting (which may
                        // have arrived via SetFrontlight or live PWM without a
                        // Render) so a cancelled or failed sleep restores it.
                        if let Some((brightness, warmth)) =
                            frontlight_tracker.effective_pair(fw_common::latest_frontlight_pwm())
                        {
                            req.frontlight_brightness = brightness;
                            req.frontlight_warmth = warmth;
                        }
                        req
                    });
                if let Some(reason) = fw_common::sleep_is_cancelled(generation) {
                    esp_println::println!(
                        "s3-display: sleep gen={} cancelled before flush ({:?})",
                        generation,
                        reason
                    );
                    continue;
                }

                let sleep_start = Instant::now();
                bench_log!(
                    "bench: sleep phase=requested screen_on={} t_ms={}",
                    refresh_planner.screen_on(),
                    sleep_start.as_millis(),
                );
                // Only a sleep committed to painting can supersede the
                // previous restoration. Cancelled/refused sleeps above retain it.
                if held_restore.supersede() {
                    esp_println::println!("s3-display: held restore superseded by sleep");
                }
                // A sleep committed to painting supersedes the boot-time wake
                // marker so an abandoned deep sleep cannot later reconstruct an
                // older sleep screen over `prev_fb`.
                woke_on_sleep_screen = None;
                // Invalidate touch targets only when the sleep image is really
                // about to replace the list. A cancelled/refused sleep leaves
                // the original screen available and must not disable touches.
                fw_common::invalidate_touch_frame();
                frontlight_tracker.enter_sleep();
                frontlight.off();

                if let Some(request) = request {
                    if sync_session.active() {
                        crate::views::render_sleep(fb, request, sd_library);
                    } else {
                        storage::views::render_sleep_from_card(
                            &mut media.card(),
                            fb,
                            request,
                            sd_library,
                        );
                    }
                    bench_log!(
                        "bench: sleep_frame view={:?} page={} page_count={} chapter={}",
                        request.view,
                        request.page,
                        request.page_count,
                        request.chapter,
                    );
                } else {
                    crate::views::render_sleep_blank(fb);
                }
                let sleep_screen = crate::sleep_marker::SleepScreen {
                    digest: crate::sleep_marker::frame_digest(fb),
                    reading: request.is_some_and(|req| req.view == AppView::Reading),
                };
                let sleep_flush_start = Instant::now();
                let sleep_frame_settled = if panel_ready {
                    match media
                        .flush(fb, prev_fb, RefreshMode::Full, false, true)
                        .await
                    {
                        Ok(_) => {
                            prev_fb.copy_from(fb);
                            true
                        }
                        Err(err) => {
                            esp_println::println!("s3-display: sleep flush err={:?}", err);
                            false
                        }
                    }
                } else {
                    false
                };
                bench_log!(
                    "bench: sleep phase=refresh ok={} flush_ms={} t_ms={}",
                    sleep_frame_settled,
                    sleep_flush_start.elapsed().as_millis(),
                    Instant::now().as_millis(),
                );
                let panel_slept = media.sleep_panel().await.is_ok();
                bench_log!(
                    "bench: sleep phase=deep ok={} t_ms={}",
                    panel_slept,
                    Instant::now().as_millis(),
                );
                if panel_slept {
                    refresh_planner.record_sleep(sleep_frame_settled);
                    if sleep_frame_settled {
                        refresh_planner.hold_sleep_frame();
                    }
                }
                crate::sleep_marker::record_sleep_image(
                    (panel_slept && sleep_frame_settled).then_some(sleep_screen),
                );

                // PSRAM is lost in deep sleep. A wireless session has the heap
                // these letters are not in.
                #[cfg(feature = "x4-pro")]
                if panel_slept && storage_task.epub_scratch.is_some() {
                    font_metrics.save_letters(&mut media.card());
                    bench_log!(
                        "bench: sleep phase=fonts t_ms={}",
                        Instant::now().as_millis()
                    );
                }

                if panel_slept {
                    bench_log!(
                        "bench: sleep phase=complete ok=true elapsed_ms={} t_ms={}",
                        sleep_start.elapsed().as_millis(),
                        Instant::now().as_millis(),
                    );
                    media.arm_sleep_holds();

                    send_display_event(&DisplayEvent::Asleep);
                    send_required_power_event(PowerEvent::DisplayAsleep(generation)).await;
                    // The power task may wait arbitrarily long for Power
                    // release. Retain board holds throughout that wait.
                    let resume_reason = park_until_resumed(generation).await;

                    media.release_sleep_holds();
                    let restored = frontlight_tracker.exit_sleep_and_restore(
                        request.map(|req| (req.frontlight_brightness, req.frontlight_warmth)),
                        fw_common::latest_frontlight_pwm(),
                    );
                    if let Some((brightness, warmth)) = restored {
                        frontlight.set(brightness, warmth);
                    }

                    // Do not use !DISPLAY_COMMANDS.is_empty() as evidence of
                    // a replacement frame: frontlight-only commands queue
                    // during a sleep cancellation but paint no pixels.
                    // Hold the restore until an actual queued Render (or
                    // another Sleep) supersedes it, or until the queue drains.
                    if let Some(mut req) =
                        app_core::sleep_resume_restore_render(resume_reason, request, false)
                    {
                        if let Some((brightness, warmth)) = restored {
                            req.frontlight_brightness = brightness;
                            req.frontlight_warmth = warmth;
                        }
                        held_restore.hold(sanitize_held_restore_request(req));
                    }
                } else {
                    bench_log!(
                        "bench: sleep phase=complete ok=false elapsed_ms={} t_ms={}",
                        sleep_start.elapsed().as_millis(),
                        Instant::now().as_millis(),
                    );
                    refresh_planner.record_failure();
                    let restored = frontlight_tracker.exit_sleep_and_restore(
                        request.map(|req| (req.frontlight_brightness, req.frontlight_warmth)),
                        fw_common::latest_frontlight_pwm(),
                    );
                    if let Some((brightness, warmth)) = restored {
                        frontlight.set(brightness, warmth);
                    }
                    if let Some(mut req) = request {
                        if let Some((brightness, warmth)) = restored {
                            req.frontlight_brightness = brightness;
                            req.frontlight_warmth = warmth;
                        }
                        // Even a failed sleep-frame flush leaves the old
                        // display invalidated (and possibly partially painted).
                        // Reinitialize and repaint before enabling row taps.
                        held_restore.hold(sanitize_held_restore_request(req));
                    }
                    send_display_event(&DisplayEvent::SleepFailed);
                    send_required_power_event(PowerEvent::DisplaySleepFailed(generation)).await;
                }
            }
            Either5::Second(command) => match loop_arm(&command, sync_session) {
                LoopArm::UploadSession => {
                    let new_sleep = media
                        .upload_session(&mut frontlight, &mut frontlight_tracker)
                        .await;
                    if let Some(request) = fw_common::upload::take_owed_render() {
                        held_restore.hold(request);
                    }
                    let live = fw_common::latest_frontlight_pwm();
                    if let Some((brightness, warmth)) = frontlight_tracker.sync_from_live(live) {
                        frontlight.set(brightness, warmth);
                    }
                    if let Some((brightness, warmth)) = frontlight_tracker.effective_pair(live) {
                        held_restore.update_frontlight(brightness, warmth);
                    }
                    // A later wireless upload must not overwrite a sleep
                    // already waiting behind the display-command queue.
                    pending_upload_sleep = pending_upload_sleep.or(new_sleep);
                }
                LoopArm::RefusedUpload => {
                    esp_println::println!("s3-storage: upload refused outside sync");
                }
                LoopArm::Apply => {
                    let will_stage = OpenSequence::begin(
                        &command,
                        LATEST_READER_REQUEST_ID.load(Ordering::Relaxed),
                        sd_library.catalog_epoch(),
                    )
                    .is_some_and(|open| !matches!(open.next(), OpenAction::Refuse { .. }));
                    if refresh_planner.screen_on() && will_stage {
                        match open_loading_plate_request_for_touch_display(
                            &command,
                            &mut media.card(),
                            sd_library,
                            &refresh_planner,
                        ) {
                            OpenPlate::BookOpen(loading_request) => {
                                crate::views::render_with_hit_map(
                                    fb,
                                    loading_request,
                                    sd_library,
                                    hit_map,
                                );
                                let _ = shown_has_images;
                                shown_has_images = false;
                                flush_plate(
                                    media.plate_panel(),
                                    fb,
                                    prev_fb,
                                    &mut refresh_planner,
                                    loading_request,
                                    hit_map,
                                    PlateMode::Standard,
                                )
                                .await;
                            }
                            OpenPlate::TypeRelayout(loading_request) => {
                                let (_, shows_images) = crate::views::pending_type_plate_reads_card(
                                    loading_request,
                                    sd_library,
                                );
                                if !render_reader_from_card(
                                    &mut media,
                                    fb,
                                    loading_request,
                                    sd_library,
                                    storage::custom_font::FontCaches {
                                        metrics: &mut *font_metrics,
                                        glyphs: Some(&mut *font_glyphs),
                                    },
                                    &mut storage_task.epub_scratch,
                                    shows_images,
                                    hit_map,
                                ) {
                                    crate::views::render_with_hit_map(
                                        fb,
                                        loading_request,
                                        sd_library,
                                        hit_map,
                                    );
                                }
                                shown_has_images = shows_images;
                                flush_plate(
                                    media.plate_panel(),
                                    fb,
                                    prev_fb,
                                    &mut refresh_planner,
                                    loading_request,
                                    hit_map,
                                    PlateMode::Standard,
                                )
                                .await;
                            }
                            OpenPlate::None => {}
                        }
                    }
                    let portrait = last_portrait(&refresh_planner);
                    let command = fw_common::current_frontlight_command(
                        command,
                        fw_common::latest_frontlight_change(),
                    );
                    let owed = if matches!(command, StorageCommand::RefreshCatalog) {
                        let initial_request = held_restore
                            .pending()
                            .or_else(|| refresh_planner.last_app_request());
                        let epoch_before = sd_library.catalog_epoch();
                        let progress = app_core::CatalogRefreshProgress::new(
                            initial_request,
                            &refresh_planner,
                        );
                        let (owed, progress) = {
                            let mut painter = CatalogRefreshPainter {
                                fb,
                                prev_fb,
                                refresh_planner: &mut refresh_planner,
                                woke_on_sleep_screen: &mut woke_on_sleep_screen,
                                hit_map,
                                waker: own_waker().await,
                                progress,
                            };
                            let owed = media.with_reporting_card(&mut painter, |card| {
                                storage_task.handle(
                                    command,
                                    card,
                                    &mut FwHost,
                                    sd_library,
                                    font_metrics,
                                    &mut sync_session,
                                    portrait,
                                )
                            });
                            (owed, painter.progress)
                        };
                        let catalog_changed = sd_library.catalog_epoch() != epoch_before;
                        if progress.boot_scan() && progress.attempted() {
                            refresh_planner.mark_loading_plate();
                        } else if let Some(mut original) =
                            progress.restore_request(initial_request, catalog_changed)
                        {
                            // Reuse the normal render path for touch activation,
                            // panel re-init and bounded retries. A queued app
                            // render or sleep can supersede this restore.
                            if let Some((brightness, warmth)) = frontlight_tracker
                                .effective_pair(fw_common::latest_frontlight_pwm())
                            {
                                original.frontlight_brightness = brightness;
                                original.frontlight_warmth = warmth;
                            }
                            held_restore.hold(sanitize_held_restore_request(original));
                            if catalog_changed {
                                embassy_futures::yield_now().await;
                            }
                        } else if !progress.boot_scan()
                            && catalog_changed
                            && initial_request.is_some_and(|r| r.view == AppView::Library)
                        {
                            held_restore.supersede();
                            embassy_futures::yield_now().await;
                        }
                        owed
                    } else {
                        storage_task.handle(
                            command,
                            &mut media.card(),
                            &mut FwHost,
                            sd_library,
                            font_metrics,
                            &mut sync_session,
                            portrait,
                        )
                    };
                    if let Some(owed) = owed {
                        if let Some(note) = rescan_plate_request(&refresh_planner) {
                            if note.input_model == app_core::UiInputModel::TouchFirst {
                                let rows = app_core::touch_library_visible_rows(portrait);
                                let total = usize::from(sd_library.browse().count());
                                let start = app_core::clamp_page_start(
                                    usize::from(note.touch_viewport_start),
                                    total,
                                    rows,
                                );
                                storage::library_sd::ensure_folder_viewport(
                                    &mut media.card(),
                                    sd_library,
                                    start,
                                    rows,
                                    note.selection,
                                );
                            } else {
                                storage::library_sd::ensure_folder_page(
                                    &mut media.card(),
                                    sd_library,
                                    note.selection,
                                    portrait,
                                );
                            }
                            crate::views::render_with_hit_map(fb, note, sd_library, hit_map);
                            flush_plate(
                                media.plate_panel(),
                                fb,
                                prev_fb,
                                &mut refresh_planner,
                                note,
                                hit_map,
                                PlateMode::RescanStart(owed.request_id()),
                            )
                            .await;
                        }
                        owed_rescan = Some(owed);
                    }
                }
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlateMode {
    Standard,
    BootIndexing,
    RescanStart(u32),
    RescanProgress(u32),
}

fn sanitize_held_restore_request(mut req: RenderRequest) -> RenderRequest {
    req.touch_reading_hub = req.touch_reading_hub.with_relayout_pending(false);
    req
}

/// The refresh the planner records after asking for `asked` and getting `ran`.
const fn counted_mode(asked: RefreshMode, ran: RefreshMode) -> RefreshMode {
    if crate::board::PLANNER_COUNTS_REFRESH_THAT_RAN {
        ran
    } else {
        asked
    }
}

async fn flush_plate(
    panel: &mut BoardPanel,
    fb: &Framebuffer,
    prev_fb: &mut Framebuffer,
    refresh_planner: &mut RefreshPlanner,
    request: RenderRequest,
    hit_map: &ui::hit_map::HitMap,
    plate_mode: PlateMode,
) {
    let publish_plate = |map: &ui::hit_map::HitMap| match plate_mode {
        PlateMode::Standard | PlateMode::BootIndexing => fw_common::publish_touch_frame(map),
        PlateMode::RescanStart(request_id) => {
            fw_common::publish_touch_frame_for_rescan_plate(map, request_id, false)
        }
        PlateMode::RescanProgress(request_id) => {
            fw_common::publish_touch_frame_for_rescan_plate(map, request_id, true)
        }
    };
    let mode = refresh_planner.mode_for_frame(request, false);
    if refresh_planner.screen_on()
        && refresh_planner.last_request().is_some()
        && mode == RefreshMode::Fast
        && fb.same_as(prev_fb)
    {
        publish_plate(hit_map);
        return;
    }
    // A storage-driven loading or rescan plate replaces the interactive view;
    // invalidate touch targets before touching the panel so in-flight touches
    // cannot select a row from the obscured list. Progress updates within the
    // same rescan preserve the completed-Back action identity while advancing `epoch`.
    if matches!(plate_mode, PlateMode::RescanProgress(_)) {
        fw_common::invalidate_touch_frame_for_rescan_progress();
    } else {
        fw_common::invalidate_touch_frame();
    }
    if let Ok(ran) = panel.flush(fb, prev_fb, mode, false, false).await {
        let mode = counted_mode(mode, ran);
        publish_plate(hit_map);
        if matches!(plate_mode, PlateMode::BootIndexing) {
            refresh_planner.record_boot_plate(request, mode);
        } else if request.view == AppView::Reading {
            refresh_planner.record_loading_plate(request, mode);
        } else {
            refresh_planner.record_render_showing(request, mode, false);
        }
        prev_fb.copy_from(fb);
        let _ = panel.prestage_frame(prev_fb).await;
    } else {
        refresh_planner.record_failure();
    }
}

struct RescanPainter<'a> {
    fb: &'a mut Framebuffer,
    prev_fb: &'a mut Framebuffer,
    refresh_planner: &'a mut RefreshPlanner,
    hit_map: &'a mut ui::hit_map::HitMap,
    request_id: u32,
    waker: Waker,
}

impl crate::sd_session::DisplayPainter<BoardPanel> for RescanPainter<'_> {
    fn paint(&mut self, panel: &mut BoardPanel, percent: u8) {
        let Some(request) = self.refresh_planner.rescan_progress_frame(percent) else {
            return;
        };
        self.fb.copy_from(self.prev_fb);
        ui::app_render::render_library_rescan_progress(self.fb, request);
        ui::app_render::rescan_plate_hit_map(request, self.hit_map);
        poll_to_completion(
            flush_plate(
                panel,
                self.fb,
                self.prev_fb,
                self.refresh_planner,
                request,
                self.hit_map,
                PlateMode::RescanProgress(self.request_id),
            ),
            &self.waker,
        );
    }
}

struct CatalogRefreshPainter<'a> {
    fb: &'a mut Framebuffer,
    prev_fb: &'a mut Framebuffer,
    refresh_planner: &'a mut RefreshPlanner,
    woke_on_sleep_screen: &'a mut Option<crate::sleep_marker::SleepScreen>,
    hit_map: &'a mut ui::hit_map::HitMap,
    waker: Waker,
    progress: app_core::CatalogRefreshProgress,
}

impl crate::sd_session::DisplayPainter<BoardPanel> for CatalogRefreshPainter<'_> {
    fn paint(&mut self, panel: &mut BoardPanel, percent: u8) {
        let Some(request) = self.progress.next_frame(self.refresh_planner, percent) else {
            return;
        };
        if !self.refresh_planner.screen_on() {
            esp_println::println!("s3-display: indexing wake init start");
            if let Err(err) = poll_to_completion(panel.init_panel(), &self.waker) {
                esp_println::println!("s3-display: indexing wake init failed={:?}", err);
                self.refresh_planner.record_failure();
                return;
            }
            *self.woke_on_sleep_screen = None;
            ui::app_render::render_library_indexing_plate(self.fb, request);
        } else {
            self.fb.copy_from(self.prev_fb);
            if self.progress.boot_scan() {
                ui::app_render::render_library_indexing_plate_progress(self.fb, request);
            } else {
                ui::app_render::render_catalog_refresh_footer(self.fb, request);
            }
        }
        // Ordinary catalog refreshes have no pick request to fence. The
        // overlay may obscure actions and the scan may replace row identities,
        // so publish an empty map until the normal shell render restores it.
        self.hit_map.reset(
            request.orientation,
            request.view,
            ui::hit_map::TouchModal::Plate,
        );
        poll_to_completion(
            flush_plate(
                panel,
                self.fb,
                self.prev_fb,
                self.refresh_planner,
                request,
                self.hit_map,
                if self.progress.boot_scan() {
                    PlateMode::BootIndexing
                } else {
                    PlateMode::Standard
                },
            ),
            &self.waker,
        );
    }
}

/// Whether an idle reader has a slice of work to do. Letters come last, and not
/// in a wireless session, which has the heap they go in.
fn slice_owed(
    storage_task: &storage::task::StorageTask,
    sd_library: &ReaderStore,
    refresh_planner: &RefreshPlanner,
    font_metrics: &storage::custom_font::MetricCache,
) -> bool {
    #[cfg(feature = "x4-pro")]
    let letters = storage_task.epub_scratch.is_some() && font_metrics.letters_owed();
    #[cfg(not(feature = "x4-pro"))]
    let letters = {
        let _ = font_metrics;
        false
    };
    (letters || storage_task.background_owed(sd_library, refresh_planner.last_request()))
        && !sd_library.text_holds_toc()
}

async fn owed_work_due(work: Option<OwedWork>, attempts: u8) {
    let Some(work) = work else {
        return core::future::pending::<()>().await;
    };
    embassy_time::Timer::after(Duration::from_millis(owed_work_delay_ms(work, attempts))).await;
}

async fn recover_failed_restore(request: RenderRequest, held: &mut HeldSleepRestore) {
    if held.retry_failed(request) {
        // Retry a transient controller BUSY/reset failure, but do not loop
        // indefinitely on a broken panel.
        embassy_time::Timer::after(Duration::from_millis(200)).await;
    } else {
        // Synthetic restores have no app render lock. After two retries,
        // release recovery to the app's bounded repaint path.
        esp_println::println!("s3-display: synthetic restore retries exhausted");
        let (display_event, power_event) = app_core::display_refresh_outcome(false, None, None);
        send_display_event(&display_event);
        let _ = POWER_EVENTS.try_send(power_event);
    }
}

async fn park_until_resumed(generation: u32) -> SleepResume {
    // Do not time out: Power may be held longer than five seconds while the
    // power task waits for release. Returning early would clear the EPD reset
    // and SD power pad holds before deep sleep. A successful deep sleep never
    // returns; only an explicit cancellation can safely resume this task.
    loop {
        if let Some(reason) = fw_common::sleep_is_cancelled(generation) {
            return reason;
        }
        fw_common::DISPLAY_RESUME.wait().await;
    }
}

/// What draws the card's TTF and OTF fonts, when the reader can use them.
#[cfg(feature = "x4-pro")]
fn card_fonts(has_psram: bool, shows_gray: bool) -> Option<OutlineFonts> {
    let crashed = crate::font_guard::take_crash();
    if crashed {
        esp_println::println!("s3-fonts: off this time, a card font stopped the last start");
    }
    let tones = if shows_gray {
        Tones::WithGray
    } else {
        Tones::BlackOnly
    };
    (has_psram && !crashed)
        .then(|| OutlineFonts::new(LOADED_BYTES, tones).watched_by(crate::font_guard::at_work))
}

#[inline(never)]
#[expect(clippy::too_many_arguments)] // Media, framebuffer, request, store, fonts, scratch loan, image toggle, and hit map; fires in every S3 build.
fn render_reader_from_card(
    media: &mut BoardMedia,
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: storage::custom_font::FontCaches<'_>,
    epub_scratch: &mut Option<&'static mut ReaderCacheScratch<'static>>,
    shows_images: bool,
    hit_map: &mut ui::hit_map::HitMap,
) -> bool {
    if request.view != AppView::Reading || !ReaderSource::from_book_id(request.book_id).is_sd() {
        return false;
    }
    // The page behind the repagination note is still set in the old type.
    let custom = if request.touch_reading_hub.relayout_pending() {
        crate::views::pending_type_plate_reads_card(request, sd_library).0
    } else {
        crate::views::custom_face_on_card(request, sd_library)
    } && !display::font::builtin_custom_available();
    // A wireless session has the scratch, and the memory letters would go to.
    #[cfg(feature = "x4-pro")]
    let may_draw_letters = custom && epub_scratch.is_some();
    let band = match epub_scratch.as_deref_mut().filter(|_| shows_images) {
        Some(scratch) => scratch.image_band(),
        None if custom => &mut [][..],
        None => return false,
    };
    #[cfg(feature = "x4-pro")]
    if may_draw_letters {
        storage::views::prepare_letters(&mut media.card(), request, sd_library, fonts.metrics);
    }
    media
        .with_root(|root| {
            crate::views::render_reader_from_root_with_hit_map(
                fb, request, sd_library, fonts, root, band, custom, hit_map,
            );
        })
        .is_ok()
}

#[inline(never)]
fn render_settings_custom_preview_from_card(
    media: &mut BoardMedia,
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    font_metrics: &mut storage::custom_font::MetricCache,
    font_glyphs: &mut storage::custom_font::GlyphCache,
) {
    let _ = media.with_root(|root| {
        crate::views::overlay_settings_custom_preview_from_root(
            fb,
            request,
            sd_library,
            font_metrics,
            font_glyphs,
            root,
        );
    });
}

async fn send_required_power_event(event: PowerEvent) {
    // Never evict an Activity event to make room for the acknowledgment:
    // Activity preceding DisplayAsleep must be processed first to cancel
    // sleep. The power task is receiving while this handshake is active.
    POWER_EVENTS.send(event).await;
}

struct FwHost;

impl storage::task::Host for FwHost {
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
        ensure_epub_scratch(slot)
    }

    fn network_saved(&mut self, ssid: app_core::WifiSsid) {
        let _ = fw_common::SYNC_EVENTS.try_send(fw_common::SyncEvent::NetworkSaved(ssid));
    }

    fn wifi_storage_result(&mut self, confirmed: bool) {
        let _ = fw_common::WIFI_STORAGE_RESULTS.try_send(confirmed);
    }

    fn grant_sync_loan(
        &mut self,
        card: &mut impl storage::card::Card,
        scratch: &'static mut ReaderCacheScratch<'static>,
    ) {
        let mut loan = crate::sync_mem::dismantle_scratch(scratch);
        let stored_wifi = book_build::load_wifi_credentials(card);
        loan.wifi_hint = stored_wifi.as_ref().and_then(|creds| {
            let ssid = &creds.ssid[..creds.ssid_len.min(32) as usize];
            book_build::load_wifi_ap_hint(card)
                .filter(|hint| hint.matches_ssid(ssid))
                .map(|hint| app_core::WifiApHint {
                    bssid: hint.bssid,
                    channel: hint.channel,
                })
        });
        loan.wifi = stored_wifi.map(|record| app_core::WifiCredentials {
            ssid: record.ssid,
            ssid_len: record.ssid_len,
            password: record.password,
            password_len: record.password_len,
        });
        let listed = storage::library_sd::write_shelf_list(card, loan.http_b);
        fw_common::upload::shelf_list_written(listed);
        if !listed {
            esp_println::println!("s3-storage: no book list for the browser");
        }
        if crate::SYNC_LOANS.try_send(Ok(loan)).is_err() {
            esp_println::println!("s3-storage: sync loan channel full");
        }
    }

    fn refuse_sync_loan(&mut self) {
        let _ = crate::SYNC_LOANS.try_send(Err(app_core::SyncError::Storage));
    }
}

fn ensure_epub_scratch<'a>(
    epub_scratch: &'a mut Option<&'static mut ReaderCacheScratch<'static>>,
) -> &'a mut ReaderCacheScratch<'static> {
    epub_scratch
        .as_deref_mut()
        .expect("EPUB scratch is lent only to the sync session")
}

fn hold_woken_sleep_frame(
    screen: crate::sleep_marker::SleepScreen,
    media: &mut BoardMedia,
    prev_fb: &mut Framebuffer,
    request: RenderRequest,
    library: &ReaderStore,
    refresh_planner: &mut RefreshPlanner,
) {
    let start = Instant::now();
    // Redraw the sleep screen with its cover, to match the frame the sleep
    // path drew.
    storage::views::render_sleep_from_card(&mut media.card(), prev_fb, request, library);
    let held = crate::sleep_marker::matches(screen, prev_fb);
    if held {
        refresh_planner.hold_sleep_frame();
    }
    bench_log!(
        "bench: wake_frame held={} view={:?} page={} page_count={} chapter={} draw_us={}",
        held,
        request.view,
        request.page,
        request.page_count,
        request.chapter,
        start.elapsed().as_micros(),
    );
}

/// The boot's first use of the card.
struct UpdateCheck<'p> {
    probe_diag: &'p crate::board::BoardProbe,
    /// What the update check did, or `None` when the card never opened.
    outcome: Option<crate::ota_update::UpdateOutcome>,
}

impl<C: storage::card::Card> storage::card::BootCheck<C> for UpdateCheck<'_> {
    // Out of line, so its frame is gone before the catalog load runs.
    #[inline(never)]
    fn run<'a>(&mut self, root: &storage::card::Root<'a, C::Device<'a>>) -> bool
    where
        C: 'a,
    {
        let outcome = crate::ota_update::apply_pending_update(root);
        self.outcome = Some(outcome);
        // A boot about to reset leaves the report to the new image.
        let goes_on = !outcome.needs_reset();
        if goes_on {
            crate::probe_report::write(root, self.probe_diag);
        }
        goes_on
    }
}

fn last_portrait(planner: &RefreshPlanner) -> bool {
    planner
        .last_request()
        .map(|last| app_core::is_portrait(last.orientation))
        .unwrap_or(true)
}
