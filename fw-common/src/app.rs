use crate::{
    catalog, Button, DisplayCommand, DisplayEvent, InputEvent, PowerEvent, ReaderSource,
    RenderKind, StorageCommand, SyncCommand, DISPLAY_COMMANDS, DISPLAY_EVENTS, INPUT_EVENTS,
    LATEST_READER_REQUEST_ID, LIBRARY_BROWSE_REQUEST_ID, LIBRARY_EVENTS, POWER_EVENTS,
    STORAGE_COMMANDS, SYNC_COMMANDS, SYNC_EVENTS,
};
#[cfg(feature = "touch-ui")]
use app_core::SavedLight;
use app_core::{
    extend_section_command, library_action_command_for_transition,
    library_browse_command_for_transition, storage_command_for_transition,
    view_change_activity_event, AppView, BookOpenRollback, ParkedStorage, ReaderState,
    ReducerContext, RenderRequest, RepaintRetry, SleepBlockers, SleepGate, StorageDispatch,
    SyncStatus,
};
use core::sync::atomic::Ordering;
use embassy_futures::select::{select3, select4, Either3, Either4};
#[cfg(not(test))]
use embassy_time::Timer;
use embassy_time::{Duration, Instant};

const POST_OPEN_CONFIRM_BLOCK_MS: u64 = 700;
/// Await the first real battery sample briefly before the deferred boot paint.
const BOOT_BATTERY_SEED_WAIT_MS: u64 = 100;
/// Never leave buttons disabled indefinitely if a broken card fails to
/// answer the restored-position read.
const WAKE_RESTORE_INPUT_HOLD_MS: u64 = 10_000;

/// Own the reader state and dispatch input, storage replies, and display
/// acknowledgements, coalescing repaints while a render is in flight.
pub async fn run(initial_ssid: Option<app_core::WifiSsid>) {
    run_with_options(initial_ssid, false, false).await;
}

/// [`run`], enabling board-gated frontlight controls when `frontlight_available` is true.
pub async fn run_with_frontlight(
    initial_ssid: Option<app_core::WifiSsid>,
    frontlight_available: bool,
) {
    run_with_options(initial_ssid, frontlight_available, false).await;
}

/// [`run_with_frontlight`], opening the restored book directly when
/// `wake_into_reading` is true (a wake from a sleep that began on a reading page).
pub async fn run_with_options(
    initial_ssid: Option<app_core::WifiSsid>,
    frontlight_available: bool,
    wake_into_reading: bool,
) {
    #[cfg(feature = "touch-ui")]
    {
        run_with_input_model(
            initial_ssid,
            frontlight_available,
            wake_into_reading,
            app_core::UiInputModel::BezelKeys,
        )
        .await;
    }
    #[cfg(not(feature = "touch-ui"))]
    run_inner(initial_ssid, frontlight_available, wake_into_reading).await;
}

/// [`run_with_options`], selecting the board-fixed [`app_core::UiInputModel`]
/// before boot render or wake restore.
#[cfg(feature = "touch-ui")]
pub async fn run_with_input_model(
    initial_ssid: Option<app_core::WifiSsid>,
    frontlight_available: bool,
    wake_into_reading: bool,
    input_model: app_core::UiInputModel,
) {
    run_inner(
        initial_ssid,
        frontlight_available,
        wake_into_reading,
        input_model,
    )
    .await;
}

async fn run_inner(
    initial_ssid: Option<app_core::WifiSsid>,
    frontlight_available: bool,
    wake_into_reading: bool,
    #[cfg(feature = "touch-ui")] input_model: app_core::UiInputModel,
) {
    crate::runtime_log!("app: started");
    let ctx = reducer_context();
    let base = if wake_into_reading {
        ReaderState::boot_into_reading()
    } else {
        ReaderState::boot()
    };
    let mut state = base.with_frontlight_available(frontlight_available);
    #[cfg(feature = "touch-ui")]
    {
        state = state.with_input_model(input_model);
    }
    // A late frontlight restore must not undo settings changed while boot
    // storage was still loading. Only user edits set this one-way guard.
    let mut frontlight_changed_since_boot = false;
    #[cfg(feature = "touch-ui")]
    let mut deferred_frontlight_restore: Option<SavedLight> = None;
    // Compile-time dev credentials name the network immediately; the
    // display task's boot probe of /READER/WIFI.BIN arrives later and
    // overrides, matching the wifi task's stored-beats-built-in order.
    if let Some(ssid) = initial_ssid {
        state = state.apply_sync_event(app_core::SyncEvent::NetworkSaved(ssid));
    }
    let mut rendering = false;
    let mut render_pending = false;
    let mut chapter_touch_fence = ChapterTouchFence::default();
    #[cfg(feature = "touch-ui")]
    let mut edge_slide_session = app_core::touch::EdgeSlideSession::new();
    #[cfg(feature = "touch-ui")]
    let mut type_relayout = TypeRelayoutState::default();
    #[cfg(feature = "touch-ui")]
    crate::clear_type_relayout_request(None);
    let mut catalog_refresh_requested = true;
    let mut pending_storage = ParkedStorage::new();
    // Type settings changed while away from Reading: the loaded section is
    // paginated under the old layout, so the next entry into Reading must
    // send an extend even though page and chapter are unchanged.
    let mut reader_relayout_pending = false;
    let mut opening_book: Option<u32> = None;
    let mut opening_request_tag: Option<u16> = None;
    let mut open_hold_kind: Option<app_core::OpenHoldKind> = None;
    // Where to put the reader back if the inflight open is refused rather
    // than answered. Set for every open: a book change leaves the reader
    // between two books, storage refuses a catalog-fenced row open once that
    // catalog has been replaced, and it refuses any open while the Wi-Fi
    // session holds the reader's memory. See `app_core::open_hold`.
    let mut open_rollback: Option<BookOpenRollback> = None;
    // A Power press arriving while the app still owes the storage task work.
    let mut sleep_gate = AppSleepGate::new();
    // The one repaint a failed panel transition is owed, so the reader is not
    // left looking at the page before the one the app has already moved to.
    let mut repaint_retry = RepaintRetry::new();
    let mut suppress_input_until_open_settled = false;
    let mut block_confirm_until: Option<Instant> = None;
    // Defer the first paint. ReaderState::boot() defaults to the built-in guide
    // (book_id 1), so drawing it now flashes "About This Reader" until the saved
    // book loads from SD ~1.5s later. Instead, kick the catalog + saved-position
    // restore now and leave the retained image (the sleep screen, on a deep-sleep
    // wake) up until it resolves; the first render is sent when Restored/Scanned
    // lands (see first_render_kind), so wake is a single refresh straight onto the
    // restored book. Now that sleep is terminal, wake is a full reboot — before
    // that this cold-boot path never showed, the real book stayed resident.
    let mut boot_render_pending = true;
    let mut battery_seeded = false;
    let mut boot_render_deadline: Option<Instant> = None;
    // When a Settings step control repaints its value: a light row, or a
    // digit on the Set clock screen. A step applies at once and pushes this
    // back, so a run of taps costs one refresh and each tap lands on a
    // settled frame.
    #[cfg(feature = "touch-ui")]
    let mut step_repaint_deadline: Option<Instant> = None;
    // Deep-sleep wake starts from a temporary Home state. Drop navigation
    // until saved position is restored (or the card proves unreadable), so
    // quick presses cannot act on that placeholder behind the sleep image.
    let mut wake_input_hold_until = wake_into_reading
        .then(|| Instant::now() + Duration::from_millis(WAKE_RESTORE_INPUT_HOLD_MS));
    let mut next_page = NextPageOffer::new();
    if STORAGE_COMMANDS
        .try_send(StorageCommand::LoadCatalogCache)
        .is_err()
    {
        crate::runtime_log!("app: storage queue full for catalog cache");
    }

    loop {
        #[cfg(feature = "touch-ui")]
        crate::set_type_draft_open(state.type_draft.is_some());
        // A step is taken only on a settled frame, so a render in flight was
        // sent after it and already carries the value the frame owes.
        #[cfg(feature = "touch-ui")]
        if rendering {
            step_repaint_deadline = None;
        }

        let nothing_in_flight = app_nothing_in_flight(
            rendering,
            render_pending,
            pending_storage.is_empty(),
            opening_book,
            suppress_input_until_open_settled,
            chapter_touch_fence.is_active(),
        );
        #[cfg(feature = "bench-selftest")]
        {
            #[cfg(feature = "touch-ui")]
            let step_repaint_pending = step_repaint_deadline.is_some();
            #[cfg(not(feature = "touch-ui"))]
            let step_repaint_pending = false;
            crate::bench_selftest::note_app_busy(bench_app_busy(
                nothing_in_flight,
                !state.library_browse.is_idle(),
                matches!(state.library_menu, app_core::LibraryMenu::Busy { .. }),
                step_repaint_pending,
            ));
        }

        // Every event has been handled: if the reader is on a settled page
        // with nothing in flight, let the display task draw the next one.
        next_page.offer(&state, ctx, nothing_in_flight);

        // The parked queue rides alongside the receivers rather than being
        // drained only where a display cycle ends: a refused offer used to
        // wait for the next Settled, and nothing promises another one -- the
        // commands that freed the channel need not produce any app event. A
        // parked open would hold `opening_book` and swallow every press until
        // the reader was rebooted. Racing the send here retries the moment
        // capacity opens, and staying inside the select is what keeps the
        // earlier deadlock closed: the library receiver is still live, so the
        // display task's held event can always land.
        #[cfg(feature = "touch-ui")]
        let event = {
            let received = select4(
                select4(
                    INPUT_EVENTS.receive_ordered(),
                    DISPLAY_EVENTS.receive(),
                    LIBRARY_EVENTS.receive(),
                    SYNC_EVENTS.receive(),
                ),
                offer_parked_storage(&pending_storage),
                select3(
                    wait_for_deadline(boot_render_deadline),
                    wait_for_step_repaint_deadline(
                        step_repaint_deadline.filter(|_| !sleep_gate.is_deferred()),
                    ),
                    // A slide keeps the light until the finger lifts.
                    wait_for_auto_warmth(
                        state.auto_warmth.is_on() && !edge_slide_session.is_active(),
                    ),
                ),
                crate::wait_edge_slide_mailbox(),
            )
            .await;
            match received {
                Either4::First(event) => event,
                Either4::Second(command) => {
                    accept_parked_storage(
                        &mut pending_storage,
                        &mut opening_book,
                        &mut opening_request_tag,
                        &mut open_hold_kind,
                        &mut suppress_input_until_open_settled,
                        state.input_model,
                        command,
                    );
                    if release_deferred_sleep(
                        &mut sleep_gate,
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                        edge_slide_session.is_active(),
                    )
                    .await
                    {
                        step_repaint_deadline = None;
                    }
                    continue;
                }
                Either4::Third(Either3::First(())) => {
                    boot_render_deadline = None;
                    if boot_render_pending
                        && !rendering
                        && !wake_restore_pending(wake_into_reading, &state)
                    {
                        send_render(
                            first_render_kind(&mut boot_render_pending),
                            &state,
                            &mut next_page,
                        )
                        .await;
                        rendering = true;
                        render_pending = false;
                    }
                    continue;
                }
                Either4::Third(Either3::Second(())) => {
                    step_repaint_deadline = None;
                    if crate::touch_contact_veto_active()
                        && !edge_slide_session.track_active()
                        && step_repaint_due(&state, rendering)
                    {
                        // A finger is down, likely the next step. A refresh
                        // now would retire the frame under it.
                        step_repaint_deadline = Some(
                            Instant::now()
                                + Duration::from_millis(u64::from(
                                    app_core::TOUCH_STEP_REPAINT_CONTACT_RETRY_MS,
                                )),
                        );
                    } else if step_repaint_due(&state, rendering) {
                        send_render(
                            first_render_kind(&mut boot_render_pending),
                            &state,
                            &mut next_page,
                        )
                        .await;
                        rendering = true;
                        render_pending = false;
                    }
                    continue;
                }
                Either4::Third(Either3::Third(())) => {
                    follow_wall_clock(
                        &mut state,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                    );
                    continue;
                }
                Either4::Fourth(()) => {
                    drain_edge_slide_mailbox(
                        None,
                        ctx,
                        &mut state,
                        &mut edge_slide_session,
                        &mut frontlight_changed_since_boot,
                        &mut deferred_frontlight_restore,
                        &mut pending_storage,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                        chapter_touch_fence.is_active(),
                        opening_book,
                        suppress_input_until_open_settled,
                        wake_input_hold_until.is_some(),
                    );
                    if release_deferred_sleep(
                        &mut sleep_gate,
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                        edge_slide_session.is_active(),
                    )
                    .await
                    {
                        step_repaint_deadline = None;
                    }
                    continue;
                }
            }
        };
        #[cfg(not(feature = "touch-ui"))]
        let event = {
            let received = select3(
                select4(
                    INPUT_EVENTS.receive(),
                    DISPLAY_EVENTS.receive(),
                    LIBRARY_EVENTS.receive(),
                    SYNC_EVENTS.receive(),
                ),
                offer_parked_storage(&pending_storage),
                wait_for_deadline(boot_render_deadline),
            )
            .await;
            match received {
                Either3::First(event) => event,
                Either3::Second(command) => {
                    accept_parked_storage(
                        &mut pending_storage,
                        &mut opening_book,
                        &mut opening_request_tag,
                        &mut open_hold_kind,
                        &mut suppress_input_until_open_settled,
                        command,
                    );
                    // This branch exists because no Settled may come to drain
                    // the queue, and a Power press held back for the parked
                    // commands is waiting on the same drain. Released here, or
                    // it fires at some later frame, after whatever the reader
                    // pressed next.
                    let _ = release_deferred_sleep(
                        &mut sleep_gate,
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                    )
                    .await;
                    continue;
                }
                Either3::Third(()) => {
                    boot_render_deadline = None;
                    if boot_render_pending
                        && !rendering
                        && !wake_restore_pending(wake_into_reading, &state)
                    {
                        send_render(
                            first_render_kind(&mut boot_render_pending),
                            &state,
                            &mut next_page,
                        )
                        .await;
                        rendering = true;
                        render_pending = false;
                    }
                    continue;
                }
            }
        };
        match event {
            Either4::First(event) => {
                #[cfg(feature = "bench-selftest")]
                crate::bench_selftest::note_app_busy(true);
                #[cfg(feature = "touch-ui")]
                let (event, input_order, input_activity) = event;
                if matches!(event, InputEvent::Sample { button: None, .. }) {
                    #[cfg(feature = "touch-ui")]
                    drain_edge_slide_mailbox(
                        Some(input_order),
                        ctx,
                        &mut state,
                        &mut edge_slide_session,
                        &mut frontlight_changed_since_boot,
                        &mut deferred_frontlight_restore,
                        &mut pending_storage,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                        chapter_touch_fence.is_active(),
                        opening_book,
                        suppress_input_until_open_settled,
                        wake_input_hold_until.is_some(),
                    );
                    // The first real battery reading releases the delayed boot
                    // render. If it arrives after the deadline, repaint an
                    // already visible page when the percentage has changed.
                    let previous_percent = state.battery_percent;
                    state = state.apply_input(ctx, event);
                    battery_seeded = true;
                    let deferred_boot = boot_render_deadline.take().is_some();
                    if deferred_boot
                        && boot_render_pending
                        && !rendering
                        && !wake_restore_pending(wake_into_reading, &state)
                    {
                        send_render(
                            first_render_kind(&mut boot_render_pending),
                            &state,
                            &mut next_page,
                        )
                        .await;
                        rendering = true;
                        render_pending = false;
                    } else if battery_sample_owes_render(
                        boot_render_pending,
                        previous_percent,
                        &state,
                        open_hold_kind,
                        #[cfg(feature = "touch-ui")]
                        type_relayout.awaiting_settle,
                    ) {
                        if rendering {
                            render_pending = true;
                        } else {
                            send_render(RenderKind::Page, &state, &mut next_page).await;
                            rendering = true;
                            render_pending = false;
                        }
                    }
                    #[cfg(feature = "touch-ui")]
                    if release_deferred_sleep(
                        &mut sleep_gate,
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                        edge_slide_session.is_active(),
                    )
                    .await
                    {
                        step_repaint_deadline = None;
                    }
                    continue;
                }
                if suppress_input_during_wake_restore(
                    &mut wake_input_hold_until,
                    state.read_request_pending,
                    Instant::now(),
                ) {
                    #[cfg(feature = "touch-ui")]
                    drain_edge_slide_mailbox(
                        Some(input_order),
                        ctx,
                        &mut state,
                        &mut edge_slide_session,
                        &mut frontlight_changed_since_boot,
                        &mut deferred_frontlight_restore,
                        &mut pending_storage,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                        chapter_touch_fence.is_active(),
                        opening_book,
                        suppress_input_until_open_settled,
                        true,
                    );
                    crate::runtime_log!("app: input ignored during wake restore");
                    continue;
                }
                #[cfg(feature = "touch-ui")]
                // Settle earlier motion/terminals only. A contact published
                // after this input belongs to a later dispatch.
                drain_edge_slide_mailbox(
                    Some(input_order),
                    ctx,
                    &mut state,
                    &mut edge_slide_session,
                    &mut frontlight_changed_since_boot,
                    &mut deferred_frontlight_restore,
                    &mut pending_storage,
                    &mut step_repaint_deadline,
                    rendering,
                    &mut render_pending,
                    chapter_touch_fence.is_active(),
                    opening_book,
                    suppress_input_until_open_settled,
                    wake_input_hold_until.is_some(),
                );
                #[cfg(feature = "touch-ui")]
                if let InputEvent::Touch {
                    action,
                    frame_epoch,
                } = event
                {
                    let meta = crate::published_touch_frame_meta();
                    let eligible = if meta.rescan_request_id.is_some() {
                        rescan_back_matches_current_frame(
                            &state,
                            chapter_touch_fence.is_active(),
                            action,
                            frame_epoch,
                            meta,
                        )
                    } else {
                        touch_event_matches_settled_frame(
                            rendering,
                            render_pending,
                            chapter_touch_fence.is_active(),
                            frame_epoch,
                            meta,
                        ) || page_turn_tap_rides_render(
                            &state,
                            action,
                            chapter_touch_fence.is_active(),
                            frame_epoch,
                            meta,
                        )
                    };
                    if !eligible {
                        // Touch gesture occurred against an unsettled, sleeping,
                        // overflowed, or superseded frame.
                        continue;
                    }
                }
                #[cfg(feature = "touch-ui")]
                if chapter_touch_fence.blocks_physical_page_input(&state, event) {
                    continue;
                }
                if chapter_touch_fence.blocks_bezel_input(&state, event) {
                    continue;
                }
                // Give each list page a chance to settle before accepting another
                // hold tick. A slow SD window read must not build up page jumps.
                if rendering
                    && matches!(event, InputEvent::ButtonRepeat { .. })
                    && matches!(state.view, AppView::Library | AppView::Chapters)
                    && !matches!(state.library_menu, app_core::LibraryMenu::Sheet { .. })
                {
                    continue;
                }
                #[cfg(feature = "touch-ui")]
                if edge_slide_session.is_active() {
                    force_finalize_edge_slide(
                        ctx,
                        &mut state,
                        &mut edge_slide_session,
                        &mut frontlight_changed_since_boot,
                        &mut deferred_frontlight_restore,
                        &mut pending_storage,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                    );
                }
                if matches!(event, InputEvent::ToggleFrontlight { .. }) {
                    state = state.apply_input(ctx, event);
                    let seq = crate::note_power_activity(state.view);
                    let _ = POWER_EVENTS.try_send(PowerEvent::Activity(state.view, seq));
                    if state.frontlight_available {
                        crate::runtime_log!(
                            "app: frontlight toggle brightness={} warmth={}",
                            state.frontlight_brightness,
                            state.frontlight_warmth
                        );
                        // Save only LIGHTA/B. The book may still be
                        // speculative, or saved reader state may not yet have
                        // been restored from the card after boot.
                        frontlight_changed_since_boot = true;
                        #[cfg(feature = "touch-ui")]
                        crate::publish_frontlight_pwm(
                            state.frontlight_brightness,
                            state.frontlight_warmth,
                        );
                        dispatch_frontlight_change(&mut pending_storage, &state);
                        #[cfg(feature = "touch-ui")]
                        let repaints_light_surface = state.touch_step_repaint_surface();
                        #[cfg(not(feature = "touch-ui"))]
                        let repaints_light_surface = state.view == AppView::Settings;
                        if repaints_light_surface {
                            if rendering {
                                render_pending = true;
                            } else {
                                boot_render_deadline = None;
                                send_render(
                                    first_render_kind(&mut boot_render_pending),
                                    &state,
                                    &mut next_page,
                                )
                                .await;
                                rendering = true;
                                render_pending = false;
                            }
                        } else {
                            #[cfg(not(feature = "touch-ui"))]
                            DISPLAY_COMMANDS
                                .send(DisplayCommand::SetFrontlight {
                                    brightness: state.frontlight_brightness,
                                    warmth: state.frontlight_warmth,
                                })
                                .await;
                        }
                    }
                    continue;
                }
                let power_press = matches!(
                    event,
                    InputEvent::Sample {
                        button: Some(Button::Power),
                        ..
                    }
                );
                #[cfg(feature = "touch-ui")]
                let idle_timeout = matches!(event, InputEvent::IdleTimeout { .. });
                #[cfg(not(feature = "touch-ui"))]
                let idle_timeout = false;
                // Power with a type choice waiting closes the Type sheet
                // first. The sleep then waits for the book's new pages like
                // a press made while a book opens. The idle timeout closes
                // the sheet too, and leaves the sleep to the power task.
                #[cfg(feature = "touch-ui")]
                let closes_type_sheet = (power_press || idle_timeout)
                    && state.type_draft.is_some()
                    && opening_book.is_none()
                    && !suppress_input_until_open_settled;
                #[cfg(not(feature = "touch-ui"))]
                let closes_type_sheet = false;
                if idle_timeout && !closes_type_sheet {
                    continue;
                }
                // The reader came back after the power task last looked.
                #[cfg(feature = "touch-ui")]
                if let InputEvent::IdleTimeout { activity } = event {
                    if crate::power_activity_snapshot().sequences().0 != activity
                        || crate::background_work_deferred_by_contact()
                    {
                        continue;
                    }
                }
                #[cfg(feature = "touch-ui")]
                let event = if closes_type_sheet {
                    InputEvent::Touch {
                        action: app_core::touch::UiAction::DismissReadingOverlay,
                        frame_epoch: 0,
                    }
                } else {
                    event
                };
                if power_press && !closes_type_sheet {
                    // Hand off to the power task, which drives the display to its
                    // sleep image and then deep-sleeps the SoC with the Power
                    // button armed as the wake source. Waking is a fresh boot
                    // (deep sleep is terminal), so there is no in-app "asleep"
                    // state to toggle back out of here.
                    //
                    // Unless the app is still holding storage work. Sleep would
                    // reach the display task down its own channel and be picked
                    // up ahead of anything queued behind it, and the pre-sleep
                    // flush there cannot see a command parked in this task -- so
                    // a book open in either position would go down with the
                    // reader's place in the book it was leaving.
                    let blockers = sleep_blockers(
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                        #[cfg(feature = "touch-ui")]
                        edge_slide_session.is_active(),
                    );
                    #[cfg(feature = "touch-ui")]
                    let request = sleep_gate.request(blockers, input_activity);
                    #[cfg(not(feature = "touch-ui"))]
                    let request = sleep_gate.press(blockers).then(explicit_sleep_event);
                    if let Some(request) = request {
                        #[cfg(feature = "touch-ui")]
                        {
                            step_repaint_deadline = None;
                        }
                        crate::runtime_log!("app: sleep requested");
                        let _ = POWER_EVENTS.send(request).await;
                    } else {
                        crate::runtime_log!("app: sleep deferred or superseded");
                    }
                    continue;
                }

                if state.view == AppView::Reading
                    && should_block_post_open_confirm(event, &mut block_confirm_until)
                {
                    crate::runtime_log!("app: confirm ignored after book open");
                    continue;
                }

                if opening_book.is_some() || suppress_input_until_open_settled {
                    crate::runtime_log!("app: input ignored while book open pending");
                    continue;
                }

                // The reducer keeps no time. It gets the clock's reading with
                // the input, which is when the Set clock screen needs it.
                #[cfg(feature = "touch-ui")]
                {
                    follow_wall_clock(
                        &mut state,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                    );
                }
                let previous = state;
                state = state.apply_input(ctx, event);
                if matches!(event, InputEvent::ButtonRepeat { .. }) && state == previous {
                    continue;
                }
                #[cfg(feature = "touch-ui")]
                if let Some(minute_of_day) = app_core::touch_clock_set(event, &previous, &state) {
                    crate::request_wall_clock_set(minute_of_day);
                    crate::runtime_log!(
                        "app: clock set {}:{:02}",
                        minute_of_day / 60,
                        minute_of_day % 60
                    );
                }
                publish_library_browse(&state);
                // Activity carries the post-input view so entering a view
                // immediately gets that view's idle leash (e.g. opening a
                // book starts the long Reading timeout right away).
                if !idle_timeout {
                    let seq = crate::note_power_activity(state.view);
                    let _ = POWER_EVENTS.try_send(PowerEvent::Activity(state.view, seq));
                }
                if previous.type_settings() != state.type_settings()
                    || app_core::is_portrait(previous.orientation)
                        != app_core::is_portrait(state.orientation)
                {
                    reader_relayout_pending = true;
                }
                // Allocate the id speculatively and only commit it if a command
                // actually goes out: bumping the counter for a transition that
                // sends nothing would make an inflight open look stale, and the
                // storage task would skip it without ever answering.
                let request_id = peek_reader_request_id();
                let mut storage_command =
                    storage_command_for_transition(&previous, &state, request_id);
                if storage_command.is_none()
                    && reader_relayout_pending
                    && state.view == AppView::Reading
                {
                    #[cfg(feature = "touch-ui")]
                    let can_extend = !state.has_stale_touch_sd_book();
                    #[cfg(not(feature = "touch-ui"))]
                    let can_extend = true;
                    if can_extend {
                        if let Some(index) = ReaderSource::from_book_id(state.book_id).sd_index() {
                            storage_command =
                                Some(extend_section_command(&state, index, request_id));
                        }
                    }
                }
                let mut dispatched_any_command = storage_command.is_some();
                let dispatched = dispatch_transition_storage(
                    &mut pending_storage,
                    &mut state,
                    &previous,
                    storage_command,
                    request_id,
                    &mut opening_book,
                    &mut opening_request_tag,
                    &mut open_hold_kind,
                    &mut suppress_input_until_open_settled,
                    &mut open_rollback,
                    &mut reader_relayout_pending,
                    #[cfg(feature = "touch-ui")]
                    &mut type_relayout,
                    None,
                );
                let awaiting_chapter_list = dispatched.awaiting_chapter_list;
                #[cfg(feature = "touch-ui")]
                let awaiting_jump_result = dispatched.awaiting_jump_result;
                #[cfg(not(feature = "touch-ui"))]
                let awaiting_jump_result = false;
                #[cfg(feature = "touch-ui")]
                let awaiting_relayout_result = dispatched.awaiting_relayout_result.is_some();
                #[cfg(not(feature = "touch-ui"))]
                let awaiting_relayout_result = false;
                // Settings brightness/warmth are light-only writes. They may
                // arrive before Restored and must never persist a speculative
                // default book or page as a side effect.
                let light_changed = frontlight_values_changed(&previous, &state);
                let saved_light_changed = previous.saved_light() != state.saved_light();
                if light_changed || saved_light_changed {
                    frontlight_changed_since_boot = true;
                    #[cfg(feature = "touch-ui")]
                    crate::publish_frontlight_pwm(
                        state.frontlight_brightness,
                        state.frontlight_warmth,
                    );
                    if saved_light_changed {
                        dispatch_frontlight_change(&mut pending_storage, &state);
                    }
                    dispatched_any_command = true;
                }
                // Read back after the dispatch: a rejected open has rolled the
                // state to where it started, which leaves nothing to persist.
                if progress_owed_without_frontlight(&previous, &state, storage_command.as_ref()) {
                    dispatch_storage(
                        &mut pending_storage,
                        app_core::store_progress_command(&state),
                    );
                    dispatched_any_command = true;
                }
                if let Some(command) = forget_command_for_transition(&previous, &state) {
                    dispatch_storage(&mut pending_storage, command);
                    dispatched_any_command = true;
                }
                if let Some(command) = library_browse_command_for_transition(&previous, &state) {
                    dispatched_any_command = true;
                    if dispatch_storage(&mut pending_storage, command) == StorageDispatch::Rejected
                    {
                        // The reducer has already frozen the Library list on a
                        // move, waiting for an answer that only the storage
                        // task sends -- and it never got the command. Settle
                        // the wait here or the list stays frozen for good.
                        state = state.library_browse_rejected();
                        publish_library_browse(&state);
                    }
                }
                if let Some(command) = library_action_command_for_transition(&previous, &state) {
                    dispatched_any_command = true;
                    if dispatch_storage(&mut pending_storage, command) == StorageDispatch::Rejected
                    {
                        // The reducer has already put the screen on
                        // "clearing…", waiting for an event that only the
                        // storage task sends -- and it never got the command.
                        // Settle the wait here or it never ends.
                        state = state.library_action_rejected();
                    }
                }
                if let Some(command) = sync_command_for_transition(&previous, &state) {
                    dispatched_any_command = true;
                    crate::runtime_log!("app: sync command {:?}", command);
                    if SYNC_COMMANDS.try_send(command).is_err() {
                        crate::runtime_log!("app: sync command queue full");
                    }
                }
                // We used to suppress the render when an open was inflight
                // and wait for the Loaded event. That's fine when the cache
                // hits and the open returns in milliseconds, but on a cache
                // miss the rebuild can take a minute and the UI looks frozen
                // on the previous screen. Let the render through immediately:
                // the Reading view draws "OPENING EPUB" while sd_library's
                // loaded_index doesn't match the requested book. The chapter
                // overview is the exception: its list arrives in a beat, so it
                // waits for that Loaded rather than painting a partial frame.
                chapter_touch_fence.on_transition(state.view, dispatched.pending_chapters_request);
                // The book's folder lists in a beat too, so the Library the
                // key sheet opened paints once, with that folder's rows.
                let awaiting_book_folder = awaiting_book_folder(&state);
                #[cfg(feature = "touch-ui")]
                if dispatched.pending_chapters_request.is_some()
                    || awaiting_jump_result
                    || awaiting_relayout_result
                {
                    // The panel keeps the previous view (or an interim
                    // loading/settling frame for a parked request) until
                    // the matching ChaptersLoaded or Loaded lands.
                    crate::invalidate_touch_frame();
                }
                if awaiting_chapter_list
                    || awaiting_jump_result
                    || awaiting_relayout_result
                    || awaiting_book_folder
                {
                    render_pending = false;
                    // The frame that answers this wait carries the light too.
                    #[cfg(feature = "touch-ui")]
                    {
                        step_repaint_deadline = None;
                    }
                } else if step_defers_repaint(event, &previous, &state, rendering) {
                    #[cfg(feature = "touch-ui")]
                    {
                        step_repaint_deadline = Some(
                            Instant::now()
                                + Duration::from_millis(u64::from(
                                    app_core::TOUCH_STEP_REPAINT_QUIET_MS,
                                )),
                        );
                    }
                } else if !touch_first_input_owes_render(
                    &previous,
                    &state,
                    dispatched_any_command,
                    current_touch_frame_usable(),
                ) {
                    // No-op touch action or shortcut in `TouchFirst` mode while a
                    // valid frame is already on the panel: skip redundant EPD refresh.
                } else if rendering {
                    render_pending = true;
                } else {
                    boot_render_deadline = None;
                    send_render(
                        first_render_kind(&mut boot_render_pending),
                        &state,
                        &mut next_page,
                    )
                    .await;
                    rendering = true;
                    render_pending = false;
                }
                #[cfg(feature = "touch-ui")]
                if closes_type_sheet && power_press {
                    let blockers = sleep_blockers(
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                        edge_slide_session.is_active(),
                    );
                    if let Some(request) = sleep_gate.request(blockers, input_activity) {
                        step_repaint_deadline = None;
                        let _ = POWER_EVENTS.send(request).await;
                    }
                }
            }
            Either4::Second(event) => match event {
                DisplayEvent::Settled {
                    chapter_cursor,
                    firmware_prompt,
                } => {
                    // Before the render lock comes off: clearing it is what
                    // lets the next navigation read state.chapter, and this
                    // correction is the whole reason the two travel together.
                    if let Some(cursor) = chapter_cursor {
                        state = state.apply_chapter_cursor(cursor);
                    }
                    if let Some(prompt_id) = firmware_prompt {
                        state = state.apply_firmware_prompt_shown(prompt_id);
                    }
                    rendering = false;
                    // Below the render lock, so a scenario waiting on this
                    // sees the same instant the app calls the cycle over.
                    #[cfg(feature = "bench-selftest")]
                    crate::bench::note_settled();
                    // The panel took a frame, so a later failure is a fresh one
                    // and gets its own retry.
                    repaint_retry.settled();
                    if !catalog_refresh_requested {
                        catalog_refresh_requested = true;
                        if STORAGE_COMMANDS
                            .try_send(StorageCommand::LoadCatalogCache)
                            .is_err()
                        {
                            crate::runtime_log!("app: storage queue full for catalog cache");
                        }
                    }
                    drain_parked_storage(
                        &mut pending_storage,
                        &mut opening_book,
                        &mut opening_request_tag,
                        &mut open_hold_kind,
                        &mut suppress_input_until_open_settled,
                        #[cfg(feature = "touch-ui")]
                        state.input_model,
                    )
                    .await;
                    if render_pending {
                        send_render(
                            first_render_kind(&mut boot_render_pending),
                            &state,
                            &mut next_page,
                        )
                        .await;
                        rendering = true;
                        render_pending = false;
                    } else if app_core::open_gate_may_lift(
                        suppress_input_until_open_settled,
                        opening_book.is_some(),
                        false,
                    ) {
                        suppress_input_until_open_settled = false;
                        #[cfg(feature = "touch-ui")]
                        clear_settled_type_relayout(&mut type_relayout);
                        block_confirm_until = Some(
                            Instant::now() + Duration::from_millis(POST_OPEN_CONFIRM_BLOCK_MS),
                        );
                    }
                    #[cfg(feature = "touch-ui")]
                    if opening_book.is_none() && !rendering && !render_pending {
                        clear_settled_type_relayout(&mut type_relayout);
                    }
                    // Last, so a deferred press waits for the frame that
                    // resolves the open: the sleep screen is drawn from
                    // whatever last reached the panel, and releasing above
                    // would freeze the pre-open frame onto it.
                    if release_deferred_sleep(
                        &mut sleep_gate,
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                        #[cfg(feature = "touch-ui")]
                        edge_slide_session.is_active(),
                    )
                    .await
                    {
                        #[cfg(feature = "touch-ui")]
                        {
                            step_repaint_deadline = None;
                        }
                    }
                }
                DisplayEvent::FirmwarePromptShown(prompt_id) => {
                    state = state.apply_firmware_prompt_shown(prompt_id);
                }
                DisplayEvent::Asleep => {
                    // Informational only. When the power task's handshake is
                    // still active, deep sleep follows and reboots the chip,
                    // so app state is moot. When that handshake was abandoned
                    // on Activity, the very input that abandoned it queued
                    // render/open work behind the Sleep command — resetting
                    // the render lock or open suppression here would erase
                    // that work's bookkeeping mid-flight. Every render is
                    // answered by its own Settled/RefreshFailed regardless of
                    // interleaved sleeps, so those acks alone advance state.
                    crate::runtime_log!("app: display asleep");
                }
                DisplayEvent::SleepFailed => {
                    // A sleep transition failed, not the current render: a
                    // render sent after the input that aborted the sleep
                    // handshake may still be queued behind that Sleep
                    // command, and its own Settled/RefreshFailed is coming.
                    // Clearing the render lock here would double-render and
                    // drop the coalesced pending frame, so leave both.
                    crate::runtime_log!("app: display sleep failed");
                }
                DisplayEvent::RefreshFailed => {
                    // The frame never reached the panel. Clear the render
                    // lock so the repaint below is not queued behind an
                    // acknowledgement that will never arrive, and drop the
                    // coalesced pending render: it described a frame for a
                    // panel state that no longer holds, and the repaint draws
                    // current state anyway, which is at least as fresh.
                    crate::runtime_log!("app: display refresh failed");
                    rendering = false;
                    render_pending = false;
                    #[cfg(feature = "bench-selftest")]
                    crate::bench_selftest::note_refresh_failed();
                    // This failure ends the display cycle the same way
                    // Settled would, and it is the only other drain point
                    // for the parked storage commands: a queued book open
                    // left in pending_storage would otherwise hold
                    // opening_book forever and suppress every input.
                    drain_parked_storage(
                        &mut pending_storage,
                        &mut opening_book,
                        &mut opening_request_tag,
                        &mut open_hold_kind,
                        &mut suppress_input_until_open_settled,
                        #[cfg(feature = "touch-ui")]
                        state.input_model,
                    )
                    .await;
                    // The panel is showing the page before the one the app is
                    // on -- or half of it -- and nothing else will correct
                    // that: the reader's next press would advance the page
                    // again and render *that*, so the frame they never saw
                    // reads as a page the device skipped. Storage used to
                    // paper over this by accident, because a page turn's
                    // extend answered with Loaded just behind the failure and
                    // any Loaded repaints; the RAM-hit turn no longer sends
                    // one. Ask for the repaint instead of depending on it, and
                    // spend it at most once per settled frame (RepaintRetry).
                    //
                    // Ordered exactly as the Settled arm: a render going out
                    // now leaves the open suppression for that render's own
                    // acknowledgement to lift, and only a cycle that ends here
                    // for good lifts it here.
                    #[cfg(feature = "touch-ui")]
                    let retry = failed_display_should_retry(open_hold_kind, &mut repaint_retry);
                    #[cfg(not(feature = "touch-ui"))]
                    let retry = repaint_retry.failed();
                    if retry {
                        send_render(
                            first_render_kind(&mut boot_render_pending),
                            &state,
                            &mut next_page,
                        )
                        .await;
                        rendering = true;
                    } else if app_core::open_gate_may_lift(
                        suppress_input_until_open_settled,
                        opening_book.is_some(),
                        false,
                    ) {
                        // Loaded may already have cleared opening_book before
                        // this failure discarded its render; without Settled
                        // ever arriving, the suppression flag must be released
                        // here or input stays ignored for good.
                        suppress_input_until_open_settled = false;
                        #[cfg(feature = "touch-ui")]
                        clear_settled_type_relayout(&mut type_relayout);
                        block_confirm_until = Some(
                            Instant::now() + Duration::from_millis(POST_OPEN_CONFIRM_BLOCK_MS),
                        );
                    }
                    #[cfg(feature = "touch-ui")]
                    if opening_book.is_none() && !rendering {
                        clear_settled_type_relayout(&mut type_relayout);
                    }
                    // After the flag, as in Settled. A retry still in flight
                    // holds a deferred press only when an open is riding on it
                    // -- that is the frame the press must not overtake. A plain
                    // failed page turn releases, and the retry is already ahead
                    // of the Sleep command in the display queue, so the sleep
                    // screen is drawn from the repaired frame rather than the
                    // torn one.
                    if release_deferred_sleep(
                        &mut sleep_gate,
                        opening_book,
                        &pending_storage,
                        suppress_input_until_open_settled,
                        #[cfg(feature = "touch-ui")]
                        edge_slide_session.is_active(),
                    )
                    .await
                    {
                        #[cfg(feature = "touch-ui")]
                        {
                            step_repaint_deadline = None;
                        }
                    }
                }
            },
            Either4::Third(event) => {
                #[cfg(feature = "touch-ui")]
                if let crate::LibraryEvent::FrontlightRestored(saved) = event {
                    // It waits for a slide in progress, and a change made
                    // before it arrived goes on top of it.
                    if edge_slide_session.is_active() || frontlight_changed_since_boot {
                        deferred_frontlight_restore = Some(saved);
                        if !edge_slide_session.is_active() {
                            apply_deferred_frontlight_restore(
                                ctx,
                                &mut state,
                                frontlight_changed_since_boot,
                                &mut deferred_frontlight_restore,
                                &mut pending_storage,
                                &mut step_repaint_deadline,
                                rendering,
                                &mut render_pending,
                            );
                        }
                        continue;
                    }
                    // The light comes on at the warmth for the time now.
                    state = state.with_clock(crate::wall_clock());
                }
                // A restore sampled before a later Home toggle or Settings
                // edit must not reverse that user's frontlight choice.
                // A stale or abandoned ChaptersLoaded must not overwrite reader
                // state or draw an outdated chapter list over a newer request.
                if ignore_stale_frontlight_restore(frontlight_changed_since_boot, &event)
                    || chapter_touch_fence.ignore_stale_chapters_loaded(
                        state.view,
                        state.book_id,
                        &event,
                    )
                {
                    continue;
                }
                let rendered = handle_library_event(
                    ctx,
                    &mut state,
                    &mut opening_book,
                    &mut opening_request_tag,
                    &mut open_hold_kind,
                    &mut open_rollback,
                    &mut boot_render_pending,
                    battery_seeded,
                    wake_into_reading,
                    &mut boot_render_deadline,
                    &mut rendering,
                    &mut render_pending,
                    &mut suppress_input_until_open_settled,
                    &mut block_confirm_until,
                    &mut sleep_gate,
                    &mut pending_storage,
                    &mut reader_relayout_pending,
                    &mut next_page,
                    #[cfg(feature = "touch-ui")]
                    edge_slide_session.is_active(),
                    #[cfg(feature = "touch-ui")]
                    &mut type_relayout,
                    &event,
                )
                .await;
                #[cfg(feature = "touch-ui")]
                if edge_slide_session.is_active()
                    && (rendered || !edge_slide_session.surface_holds(&state))
                {
                    force_finalize_edge_slide(
                        ctx,
                        &mut state,
                        &mut edge_slide_session,
                        &mut frontlight_changed_since_boot,
                        &mut deferred_frontlight_restore,
                        &mut pending_storage,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                    );
                }
                chapter_touch_fence.on_library_event(state.view, state.book_id, &event, rendered);
                if !state.read_request_pending {
                    wake_input_hold_until = None;
                }
                if !rendered {
                    continue;
                }
            }
            Either4::Fourth(event) => {
                state = state.apply_sync_event(event);
                #[cfg(feature = "touch-ui")]
                if edge_slide_session.is_active() && !edge_slide_session.surface_holds(&state) {
                    force_finalize_edge_slide(
                        ctx,
                        &mut state,
                        &mut edge_slide_session,
                        &mut frontlight_changed_since_boot,
                        &mut deferred_frontlight_restore,
                        &mut pending_storage,
                        &mut step_repaint_deadline,
                        rendering,
                        &mut render_pending,
                    );
                }
                if state.view != AppView::Wireless {
                    continue;
                }
                if rendering {
                    render_pending = true;
                } else {
                    boot_render_deadline = None;
                    send_render(
                        first_render_kind(&mut boot_render_pending),
                        &state,
                        &mut next_page,
                    )
                    .await;
                    rendering = true;
                    render_pending = false;
                }
            }
        }
    }
}

/// Battery-only sample repaints only after boot render finishes and never while
/// a touch-hub `JumpChapter` or `TypeRelayout` hold is keeping the overlay
/// steady until its final render settles.
fn battery_sample_owes_render(
    boot_render_pending: bool,
    previous_percent: u8,
    state: &ReaderState,
    #[cfg_attr(not(feature = "touch-ui"), allow(unused_variables))] open_hold_kind: Option<
        app_core::OpenHoldKind,
    >,
    #[cfg(feature = "touch-ui")] type_relayout_awaiting_settle: bool,
) -> bool {
    #[cfg(feature = "touch-ui")]
    if matches!(
        open_hold_kind,
        Some(app_core::OpenHoldKind::JumpChapter | app_core::OpenHoldKind::TypeRelayout)
    ) || type_relayout_awaiting_settle
    {
        return false;
    }
    !boot_render_pending && state.battery_percent != previous_percent
}

#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TypeRelayoutState {
    /// The rebuilt page's frame is on its way to the panel.
    awaiting_settle: bool,
}

/// Whether a failed refresh is drawn again. Not while a relayout is open,
/// whose answer draws the page.
#[cfg(feature = "touch-ui")]
fn failed_display_should_retry(
    open_hold_kind: Option<app_core::OpenHoldKind>,
    repaint_retry: &mut RepaintRetry,
) -> bool {
    open_hold_kind != Some(app_core::OpenHoldKind::TypeRelayout) && repaint_retry.failed()
}

#[cfg(feature = "touch-ui")]
fn clear_settled_type_relayout(type_relayout: &mut TypeRelayoutState) {
    type_relayout.awaiting_settle = false;
    crate::clear_type_relayout_request(None);
}

/// Keep the original sleep image on the panel until the saved reading
/// position resolves. A positive catalog scan alone still describes Home's
/// temporary book, not the book the reader went to sleep on.
fn wake_restore_pending(wake_into_reading: bool, state: &ReaderState) -> bool {
    wake_into_reading && state.read_request_pending
}

/// Navigation during a wake-into-reading must not act on the boot Home
/// placeholder. Battery-only samples bypass this guard. The timeout is a
/// fail-open fallback for a card that never completes the position restore.
fn suppress_input_during_wake_restore(
    until: &mut Option<Instant>,
    restoration_pending: bool,
    now: Instant,
) -> bool {
    let Some(deadline) = *until else {
        return false;
    };
    if !restoration_pending || now >= deadline {
        *until = None;
        false
    } else {
        true
    }
}

// Unit tests manually poll this app without a firmware timer driver. The
// timer-backed wait is exercised only in firmware; tests feed battery events.
#[cfg(test)]
async fn wait_for_deadline(_deadline: Option<Instant>) {
    core::future::pending().await
}

#[cfg(not(test))]
async fn wait_for_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => Timer::at(deadline).await,
        None => core::future::pending().await,
    }
}

// Unit tests manually poll without a firmware timer driver, so immediate
// step-repaint deadlines (such as track release or deferred restore) resolve
// on the next poll while future quiet windows stay pending.
#[cfg(all(test, feature = "touch-ui"))]
async fn wait_for_step_repaint_deadline(deadline: Option<Instant>) {
    if deadline.is_some_and(|d| d <= Instant::now()) {
        return;
    }
    core::future::pending().await
}

#[cfg(all(not(test), feature = "touch-ui"))]
async fn wait_for_step_repaint_deadline(deadline: Option<Instant>) {
    wait_for_deadline(deadline).await
}

/// Wait for the board clock to move on, while Auto warmth follows it.
#[cfg(feature = "touch-ui")]
async fn wait_for_auto_warmth(follows_clock: bool) {
    if follows_clock {
        crate::wait_wall_clock_tick().await;
    } else {
        core::future::pending().await
    }
}

/// Bring the clock's reading into the state. When Auto warmth moves the light
/// with it, only a screen that shows the warmth is drawn again, and nothing
/// is saved.
#[cfg(feature = "touch-ui")]
fn follow_wall_clock(
    state: &mut ReaderState,
    step_repaint_deadline: &mut Option<Instant>,
    rendering: bool,
    render_pending: &mut bool,
) {
    let before = *state;
    *state = state.with_clock(crate::wall_clock());
    if !frontlight_values_changed(&before, state) {
        return;
    }
    crate::publish_frontlight_pwm(state.frontlight_brightness, state.frontlight_warmth);
    crate::runtime_log!("app: auto warmth={}", state.frontlight_warmth);
    if state.touch_screen_shows_warmth() {
        if rendering {
            *render_pending = true;
        } else {
            *step_repaint_deadline = Some(Instant::now());
        }
    }
}

/// Whether a page-turn tap may be taken while a render is in flight or owed,
/// as a page-turn press is. Only from the reading page frame still published
/// and only while the app is on a bare reading page. Every other touch
/// action waits for a settled frame.
#[cfg(feature = "touch-ui")]
fn page_turn_tap_rides_render(
    state: &ReaderState,
    action: app_core::touch::UiAction,
    awaiting_chapter_list: bool,
    touch_epoch: u32,
    meta: crate::PublishedFrameMeta,
) -> bool {
    matches!(
        action,
        app_core::touch::UiAction::PagePrev | app_core::touch::UiAction::PageNext
    ) && meta.active
        && !meta.overflowed
        && meta.reading_page
        && touch_epoch == meta.action_epoch
        && !awaiting_chapter_list
        && state.input_model == app_core::UiInputModel::TouchFirst
        && state.view == AppView::Reading
        && state.reading_overlay.is_none()
}

/// Tracks the active `LoadChapters` request whose chapter list has not yet
/// been folded and scheduled for rendering, ignoring stale/abandoned replies
/// and keeping pre-Chapters hit maps from acting against
/// `state.view == AppView::Chapters`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ChapterTouchFence {
    pending_request: Option<u32>,
}

fn app_nothing_in_flight(
    rendering: bool,
    render_pending: bool,
    parked_storage_empty: bool,
    opening_book: Option<u32>,
    suppress_input_until_open_settled: bool,
    chapter_fence_active: bool,
) -> bool {
    !rendering
        && !render_pending
        && parked_storage_empty
        && opening_book.is_none()
        && !suppress_input_until_open_settled
        && !chapter_fence_active
}

/// Whether storage still owes the open book's folder. Its answer paints the
/// Library, and a command storage never took has already settled the wait.
fn awaiting_book_folder(state: &ReaderState) -> bool {
    matches!(
        state.library_browse,
        app_core::LibraryBrowse::Locating { .. }
    )
}

#[cfg(any(test, feature = "bench-selftest"))]
const fn bench_app_busy(
    nothing_in_flight: bool,
    library_browse_pending: bool,
    library_action_pending: bool,
    step_repaint_pending: bool,
) -> bool {
    !nothing_in_flight || library_browse_pending || library_action_pending || step_repaint_pending
}

impl ChapterTouchFence {
    const fn is_active(&self) -> bool {
        self.pending_request.is_some()
    }

    /// A BezelKeys chapter choice needs the full TOC. Back can still cancel
    /// the pending view, and Power keeps its normal handling.
    fn blocks_bezel_input(&self, state: &ReaderState, event: InputEvent) -> bool {
        #[cfg(feature = "touch-ui")]
        if state.input_model == app_core::UiInputModel::TouchFirst {
            return false;
        }
        if self.pending_request.is_none() || state.view != AppView::Chapters {
            return false;
        }
        match event {
            InputEvent::ButtonRepeat { .. } => true,
            InputEvent::Sample {
                button: Some(button),
                ..
            } if button != Button::Power => {
                app_core::physical_key_for(
                    state.view,
                    state.orientation,
                    state.front_buttons,
                    Button::Back,
                ) != Some(button)
            }
            _ => false,
        }
    }

    /// Physical page keys have no frame epoch but still need the pending
    /// chapter-list fence. Do not suppress HomeTap or Power.
    #[cfg(feature = "touch-ui")]
    fn blocks_physical_page_input(&self, state: &ReaderState, event: InputEvent) -> bool {
        self.is_active()
            && state.input_model == app_core::UiInputModel::TouchFirst
            && state.view == AppView::Chapters
            && matches!(
                event,
                InputEvent::Sample {
                    button: Some(Button::PageNext | Button::PagePrevious),
                    ..
                }
            )
    }

    fn on_transition(&mut self, view: AppView, pending_chapters_request: Option<u32>) {
        if view != AppView::Chapters {
            self.pending_request = None;
        } else if let Some(request_id) = pending_chapters_request {
            self.pending_request = Some(request_id);
        }
    }

    fn ignore_stale_chapters_loaded(
        &self,
        view: AppView,
        book_id: u32,
        event: &crate::LibraryEvent,
    ) -> bool {
        matches!(
            *event,
            crate::LibraryEvent::ChaptersLoaded {
                request_id,
                book_id: event_book_id,
                ..
            } if view != AppView::Chapters
                || event_book_id != book_id
                || self.pending_request != Some(request_id)
        )
    }

    fn on_library_event(
        &mut self,
        view: AppView,
        book_id: u32,
        event: &crate::LibraryEvent,
        rendered: bool,
    ) {
        let matching_completion = rendered
            && matches!(
                *event,
                crate::LibraryEvent::ChaptersLoaded {
                    request_id,
                    book_id: event_book_id,
                    ..
                } if event_book_id == book_id && self.pending_request == Some(request_id)
            );
        if view != AppView::Chapters || matching_completion {
            self.pending_request = None;
        }
    }
}

#[cfg(test)]
#[test]
fn the_sheets_library_paints_when_the_book_folder_answers() {
    use app_core::{DisplayOrientation, LibraryEvent, ReaderSource};

    let ctx = ReducerContext::new(1, 3);
    let press = |state: ReaderState, button| {
        state.apply_input(
            ctx,
            InputEvent::Sample {
                button: Some(button),
                battery_percent: 80,
            },
        )
    };
    let mut page = ReaderState::boot();
    page.view = AppView::Reading;
    page.book_id = ReaderSource::sd(0).book_id();
    page.orientation = DisplayOrientation::PortraitButtonsLeft;
    let opened = press(press(page, Button::Back), Button::Previous);
    let Some(request_id) = opened.library_browse.request_id() else {
        panic!("no folder asked for: {:?}", opened.library_browse);
    };
    assert_eq!(opened.view, AppView::Library);
    assert!(awaiting_book_folder(&opened));

    // A press the wait ignores leaves the folder owed, and so do rows from
    // a move walked away from.
    for button in [Button::Next, Button::Confirm] {
        assert!(awaiting_book_folder(&press(opened, button)));
    }
    let listing = |request_id| LibraryEvent::FolderListed {
        request_id: Some(request_id),
        browse_epoch: opened.library_browse_epoch,
        depth: 1,
        count: 5,
        books: 5,
        selection: 2,
    };
    let stale = opened.apply_library_event(ctx, listing(request_id.wrapping_sub(1)));
    assert!(awaiting_book_folder(&stale));
    let unasked = opened.apply_library_event(
        ctx,
        LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: opened.library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 3,
            books: 1,
            selection: 2,
        },
    );
    assert!(awaiting_book_folder(&unasked));

    // Every way the wait ends lets the next frame through.
    assert!(!awaiting_book_folder(
        &opened.apply_library_event(ctx, listing(request_id))
    ));
    assert!(!awaiting_book_folder(&opened.apply_library_event(
        ctx,
        LibraryEvent::RowFailed { request_id }
    )));
    assert!(!awaiting_book_folder(&opened.library_browse_rejected()));
    assert!(!awaiting_book_folder(&press(opened, Button::Back)));
}

#[cfg(test)]
#[test]
fn pending_chapter_list_keeps_app_busy_until_loaded() {
    let mut state = ReaderState::boot();
    state.view = AppView::Chapters;
    let mut fence = ChapterTouchFence::default();
    let load_cmd = StorageCommand::LoadChapters {
        request_id: 11,
        book_id: state.book_id,
        index: 0,
        catalog_epoch: None,
    };
    let dispatch = open_dispatch_for_chapters(&load_cmd, 11, StorageDispatch::Sent);
    fence.on_transition(state.view, dispatch.pending_chapters_request);
    assert!(fence.is_active());
    assert!(!app_nothing_in_flight(
        false,
        false,
        true,
        None,
        false,
        fence.is_active(),
    ));

    let loaded = crate::LibraryEvent::ChaptersLoaded {
        request_id: 11,
        book_id: state.book_id,
        pages: 10,
        complete: true,
        chapters: 2,
        current_chapter: 0,
        chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
        chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
        layout_stamp: None,
    };
    fence.on_library_event(state.view, state.book_id, &loaded, true);
    assert!(!fence.is_active());
    assert!(app_nothing_in_flight(
        false,
        false,
        true,
        None,
        false,
        fence.is_active(),
    ));
}

#[cfg(test)]
#[test]
fn pending_library_pick_keeps_bench_busy_until_idle() {
    use app_core::LibraryBrowse;

    let rescanning = LibraryBrowse::Choosing {
        index: 2,
        request_id: 7,
        browse_epoch: 1,
        rescanning: true,
    };
    let choosing = LibraryBrowse::Choosing {
        index: 2,
        request_id: 8,
        browse_epoch: 1,
        rescanning: false,
    };
    let leaving = LibraryBrowse::Leaving {
        request_id: 9,
        browse_epoch: 1,
    };
    assert!(bench_app_busy(true, !rescanning.is_idle(), false, false));
    assert!(bench_app_busy(true, !choosing.is_idle(), false, false));
    assert!(bench_app_busy(true, !leaving.is_idle(), false, false));
    assert!(!bench_app_busy(
        true,
        !LibraryBrowse::Idle.is_idle(),
        false,
        false,
    ));
    assert!(bench_app_busy(true, false, true, false));
    assert!(bench_app_busy(true, false, false, true));
    assert!(!bench_app_busy(true, false, false, false));
}

#[cfg(test)]
#[test]
fn library_menu_busy_keeps_bench_busy_until_cleared() {
    use app_core::{LibraryAction, LibraryBrowse, LibraryMenu};

    let busy = LibraryMenu::Busy {
        index: 1,
        request_id: 42,
        action: LibraryAction::ClearCache,
    };
    assert!(bench_app_busy(
        true,
        !LibraryBrowse::Idle.is_idle(),
        matches!(busy, LibraryMenu::Busy { .. }),
        false,
    ));
    assert!(!bench_app_busy(
        true,
        !LibraryBrowse::Idle.is_idle(),
        matches!(LibraryMenu::None, LibraryMenu::Busy { .. }),
        false,
    ));
}

#[cfg(test)]
#[test]
fn bezel_chapter_input_waits_for_the_matching_list_but_allows_mapped_back() {
    let mut state = ReaderState::boot();
    state.view = AppView::Chapters;
    state.orientation = app_core::DisplayOrientation::LandscapeButtonsTop;
    state.front_buttons = app_core::FrontButtons::PagesLeft;
    let mut fence = ChapterTouchFence::default();
    fence.on_transition(state.view, Some(7));
    let key = |action| {
        app_core::physical_key_for(state.view, state.orientation, state.front_buttons, action)
            .unwrap()
    };
    let repeat = InputEvent::ButtonRepeat {
        button: key(Button::Next),
        battery_percent: 77,
    };
    assert!(fence.blocks_bezel_input(&state, InputEvent::button(key(Button::Next))));
    assert!(fence.blocks_bezel_input(&state, repeat));
    assert!(!fence.blocks_bezel_input(&state, InputEvent::button(key(Button::Back))));
    let loaded = |request_id| crate::LibraryEvent::ChaptersLoaded {
        request_id,
        book_id: state.book_id,
        pages: 60,
        complete: true,
        chapters: 20,
        current_chapter: 0,
        chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
        chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
        layout_stamp: None,
    };
    fence.on_library_event(state.view, state.book_id, &loaded(6), true);
    assert!(fence.blocks_bezel_input(&state, repeat));
    fence.on_library_event(state.view, state.book_id, &loaded(7), true);
    assert!(!fence.blocks_bezel_input(&state, repeat));
}

/// A touch action is actionable only against the same settled, non-overflowed panel generation.
#[cfg(feature = "touch-ui")]
fn touch_event_matches_settled_frame(
    rendering: bool,
    render_pending: bool,
    awaiting_chapter_list: bool,
    touch_epoch: u32,
    meta: crate::PublishedFrameMeta,
) -> bool {
    meta.active
        && !meta.overflowed
        && !rendering
        && !render_pending
        && !awaiting_chapter_list
        && touch_epoch == meta.action_epoch
}

/// A completed Back on the current rescan plate can cancel the same pick
/// even while a battery-only repaint is queued behind the card scan. Unlike
/// row actions, Back needs no resident row or selection to remain stable.
#[cfg(feature = "touch-ui")]
fn rescan_back_matches_current_frame(
    state: &ReaderState,
    awaiting_chapter_list: bool,
    action: app_core::touch::UiAction,
    touch_epoch: u32,
    meta: crate::PublishedFrameMeta,
) -> bool {
    meta.active
        && !meta.overflowed
        && !awaiting_chapter_list
        && state.view == AppView::Library
        && matches!(
            state.library_browse,
            app_core::LibraryBrowse::Choosing { request_id, .. }
                if meta.rescan_request_id == Some(request_id)
        )
        && matches!(
            action,
            app_core::touch::UiAction::LegacyButton(Button::Back) | app_core::touch::UiAction::Back
        )
        && touch_epoch == meta.action_epoch
}

#[cfg(feature = "touch-ui")]
fn current_touch_frame_usable() -> bool {
    let meta = crate::published_touch_frame_meta();
    meta.active && !meta.overflowed
}

#[cfg(not(feature = "touch-ui"))]
const fn current_touch_frame_usable() -> bool {
    true
}

#[cfg(feature = "touch-ui")]
fn touch_first_input_owes_render(
    previous: &ReaderState,
    next: &ReaderState,
    dispatched_any_command: bool,
    frame_usable: bool,
) -> bool {
    app_core::touch_first_input_owes_render(previous, next, dispatched_any_command, frame_usable)
}

#[cfg(not(feature = "touch-ui"))]
const fn touch_first_input_owes_render(
    _previous: &ReaderState,
    _next: &ReaderState,
    _dispatched_any_command: bool,
    _frame_usable: bool,
) -> bool {
    true
}

/// Whether an accepted input was a Settings step whose repaint can wait. A
/// frame already in flight repaints the value itself.
#[cfg(feature = "touch-ui")]
fn step_defers_repaint(
    event: InputEvent,
    previous: &ReaderState,
    state: &ReaderState,
    rendering: bool,
) -> bool {
    !rendering && app_core::touch_step_defers_repaint(event, previous, state)
}

#[cfg(not(feature = "touch-ui"))]
const fn step_defers_repaint(
    _event: InputEvent,
    _previous: &ReaderState,
    _state: &ReaderState,
    _rendering: bool,
) -> bool {
    false
}

/// Whether a held-back step value still needs its repaint when the quiet
/// window ends. A render in flight was sent after the last step.
#[cfg(feature = "touch-ui")]
fn step_repaint_due(state: &ReaderState, rendering: bool) -> bool {
    !rendering && state.touch_step_repaint_surface()
}

/// Whether an input changed the light, regardless of whether it came from
/// the capacitive Home shortcut or a Settings row.
fn frontlight_values_changed(before: &ReaderState, after: &ReaderState) -> bool {
    after.frontlight_available
        && (before.frontlight_brightness != after.frontlight_brightness
            || before.frontlight_warmth != after.frontlight_warmth)
}

/// A late library response describes the saved light before the first user
/// edit. Other library events (including book restoration) remain actionable.
fn ignore_stale_frontlight_restore(
    user_changed_since_boot: bool,
    event: &crate::LibraryEvent,
) -> bool {
    user_changed_since_boot && matches!(event, crate::LibraryEvent::FrontlightRestored(_))
}

/// A light-only update must never manufacture or overwrite a reader's
/// persisted book or position. In particular, boot restore and SD opens can
/// leave speculative placeholders in ReaderState.
fn frontlight_save_command(state: &ReaderState) -> Option<StorageCommand> {
    state
        .frontlight_available
        .then(|| StorageCommand::StoreFrontlight(state.saved_light()))
}

/// The latest light setting is also published outside the storage queue:
/// the display task owns SD exclusively during a Wi-Fi memory loan and
/// persists this value during upload teardown, before the reset.
fn dispatch_frontlight_change(parked: &mut ParkedStorage, state: &ReaderState) {
    if let Some(command) = frontlight_save_command(state) {
        crate::note_frontlight_change(state.saved_light());
        dispatch_storage(parked, command);
    }
}

/// Ignore light differences when deciding whether to write STATEA/B. This
/// applies to both user Settings edits and FrontlightRestored library events.
/// Other changes (such as a page turn) still require their regular save.
fn progress_owed_without_frontlight(
    before: &ReaderState,
    after: &ReaderState,
    dispatched: Option<&StorageCommand>,
) -> bool {
    let without_light = after.with_light_of(before);
    app_core::progress_owed(before, &without_light, dispatched)
}

/// The first app render after boot is tagged `RenderKind::Boot`. The planner
/// picks that frame's waveform from panel state alone; the tag makes the
/// frame after it take the clean waveform. Every render after that is an
/// ordinary page. Consumes the one-shot flag, and every render goes through
/// here, so whichever comes first ends it: a press during the boot restore can
/// paint before `Restored` does, and a flag left up then gated every later
/// library event as if nothing had painted yet.
fn first_render_kind(boot_render_pending: &mut bool) -> RenderKind {
    if core::mem::take(boot_render_pending) {
        RenderKind::Boot
    } else {
        RenderKind::Page
    }
}

/// [`fold_library_event_with_relayout`] with no relayout under way, for the
/// tests that do not involve one.
#[cfg(test)]
#[expect(clippy::too_many_arguments)] // Context, state, open-hold sinks, boot gate, and incoming event; fires in every test build.
fn fold_library_event(
    ctx: ReducerContext,
    state: &mut ReaderState,
    opening_book: &mut Option<u32>,
    opening_request_tag: &mut Option<u16>,
    open_hold_kind: &mut Option<app_core::OpenHoldKind>,
    open_rollback: &mut Option<BookOpenRollback>,
    boot_render_pending: bool,
    event: &crate::LibraryEvent,
) -> bool {
    #[cfg(feature = "touch-ui")]
    let mut ignored_relayout = TypeRelayoutState::default();
    fold_library_event_with_relayout(
        ctx,
        state,
        opening_book,
        opening_request_tag,
        open_hold_kind,
        open_rollback,
        boot_render_pending,
        #[cfg(feature = "touch-ui")]
        &mut ignored_relayout,
        event,
    )
}

/// Folds a library event into reader state and reports whether it owes a
/// render. Called by [`handle_library_event`], which owns the render-or-gate
/// decision that follows.
#[expect(clippy::too_many_arguments)] // Context, state, open-hold sinks, boot gate, relayout state, and incoming event; fires in every X4, X3, and S3 build
fn fold_library_event_with_relayout(
    ctx: ReducerContext,
    state: &mut ReaderState,
    opening_book: &mut Option<u32>,
    opening_request_tag: &mut Option<u16>,
    open_hold_kind: &mut Option<app_core::OpenHoldKind>,
    open_rollback: &mut Option<BookOpenRollback>,
    boot_render_pending: bool,
    #[cfg(feature = "touch-ui")] type_relayout: &mut TypeRelayoutState,
    event: &crate::LibraryEvent,
) -> bool {
    if let (crate::LibraryEvent::CustomFont { kept, .. }, Some(rollback)) =
        (event, open_rollback.as_mut())
    {
        rollback.font_packs_rescanned(*kept);
    }
    if let crate::LibraryEvent::BookOpenFailed {
        book_id,
        catalog_mismatch,
        catalog_epoch,
        ..
    } = *event
    {
        if opening_book.is_some() {
            if !app_core::open_answered_by(event, *opening_book, *opening_request_tag) {
                return false;
            }
            // The book was never opened, so the reader has to land back on the
            // one it was reading rather than sit on a title the storage task
            // refused. Always repaints: the screen is currently showing the open
            // that is not going to happen (or waiting on a jump / relayout).
            *opening_book = None;
            *opening_request_tag = None;
            #[cfg(feature = "touch-ui")]
            let failed_jump = *open_hold_kind == Some(app_core::OpenHoldKind::JumpChapter);
            #[cfg(feature = "touch-ui")]
            let failed_relayout = *open_hold_kind == Some(app_core::OpenHoldKind::TypeRelayout);
            *open_hold_kind = None;
            if catalog_mismatch {
                if let Some(epoch) = catalog_epoch {
                    state.catalog_epoch = epoch;
                }
            }
            if let Some(rollback) = open_rollback.take() {
                crate::runtime_log!(
                    "app: book open failed book_id={book_id}; back to book_id={}",
                    rollback.book_id
                );
                #[cfg(feature = "touch-ui")]
                if failed_jump {
                    *state = state.restore_after_failed_jump(rollback);
                } else {
                    *state = state.restore_after_failed_open(rollback);
                }
                #[cfg(not(feature = "touch-ui"))]
                {
                    *state = state.restore_after_failed_open(rollback);
                }
            }
            #[cfg(feature = "touch-ui")]
            if failed_relayout {
                state.set_touch_relayout_pending(false);
                if catalog_mismatch || state.has_stale_touch_sd_book() {
                    clear_settled_type_relayout(type_relayout);
                } else {
                    type_relayout.awaiting_settle = true;
                }
            }
            #[cfg(feature = "touch-ui")]
            if catalog_mismatch || state.has_stale_touch_sd_book() {
                state.invalidate_stale_reading_session(ctx);
            }
            return true;
        }
        if catalog_mismatch {
            if let Some(epoch) = catalog_epoch {
                state.catalog_epoch = epoch;
            }
            #[cfg(feature = "touch-ui")]
            if state.book_id == book_id
                && state.input_model == app_core::UiInputModel::TouchFirst
                && (matches!(state.view, AppView::Reading | AppView::Chapters)
                    || state.active_book_epoch.is_some())
            {
                state.invalidate_stale_reading_session(ctx);
                return true;
            }
        }
        #[cfg(not(feature = "touch-ui"))]
        let _ = book_id;
        return false;
    }

    if app_core::is_stale_open_reply(event, *opening_book, *opening_request_tag) {
        return false;
    }

    #[cfg(feature = "touch-ui")]
    if *open_hold_kind == Some(app_core::OpenHoldKind::TypeRelayout)
        && matches!(event, crate::LibraryEvent::Scanned { .. })
    {
        let preview = state.apply_library_event(ctx, *event);
        if preview.view != AppView::Reading || preview.has_stale_touch_sd_book() {
            let rollback = open_rollback.take();
            *opening_book = None;
            *opening_request_tag = None;
            *open_hold_kind = None;
            clear_settled_type_relayout(type_relayout);
            let mut restored = if let Some(rollback) = rollback {
                state.restore_after_failed_open(rollback)
            } else {
                *state
            };
            restored.set_touch_relayout_pending(false);
            let invalidated = restored.apply_library_event(ctx, *event);
            *state = invalidated;
            publish_library_browse(state);
            return true;
        }
    }

    // Only the completion of the open we are waiting on may release its
    // initial paint. In particular, a frontlight restore can arrive before
    // the saved book and must not show Home over the retained sleep screen.
    let boot_open_answered = app_core::open_answered_by(event, *opening_book, *opening_request_tag);
    #[cfg(feature = "touch-ui")]
    if *open_hold_kind == Some(app_core::OpenHoldKind::TypeRelayout)
        && boot_open_answered
        && matches!(
            event,
            crate::LibraryEvent::Loaded {
                place_pending: true,
                ..
            }
        )
    {
        // Storage still owes the same request's anchor. Keep the rollback,
        // gate, and modal state; fold the provisional bounds privately so a
        // final no-move/fallback answer can use them without painting them.
        *state = state.apply_library_event(ctx, *event);
        return false;
    }
    let answered_hold_kind = if boot_open_answered {
        let kind = open_hold_kind.take();
        *opening_book = None;
        *opening_request_tag = None;
        #[cfg(feature = "touch-ui")]
        if matches!(event, crate::LibraryEvent::BookOpenUnreadable { .. }) {
            if let Some(rollback) = open_rollback.take() {
                match kind {
                    Some(
                        app_core::OpenHoldKind::OpenBook | app_core::OpenHoldKind::TypeRelayout,
                    ) => {
                        state.recover_unreadable_relayout(ctx, rollback);
                    }
                    Some(app_core::OpenHoldKind::JumpChapter) => {
                        // Storage replaced or cleared its buffer before failing; keep
                        // Reading active at the origin place so the fold below clears
                        // the hub and paints the Reading error recovery instructions.
                        *state = state.recover_jump_origin(rollback);
                    }
                    None => {}
                }
            }
            if kind == Some(app_core::OpenHoldKind::TypeRelayout) {
                type_relayout.awaiting_settle = true;
            }
        }
        #[cfg(feature = "touch-ui")]
        if kind == Some(app_core::OpenHoldKind::JumpChapter)
            && matches!(
                event,
                crate::LibraryEvent::Loaded {
                    jump_landing: app_core::JumpLanding::OriginRestored,
                    ..
                }
            )
        {
            if let Some(rollback) = open_rollback.take() {
                *state = state.recover_jump_origin(rollback);
            }
        }
        *open_rollback = None;
        kind
    } else {
        None
    };
    // Folded first, and unconditionally: `Loaded` carries the navigation bounds
    // the reducer clamps against, and a fold skipped to save a refresh is a
    // bound left stale (see `loaded_repaints`). The repaint is then decided by
    // comparing what the fold actually moved.
    #[cfg_attr(not(feature = "touch-ui"), allow(unused_mut))]
    let mut folded = state.apply_library_event(ctx, *event);
    #[cfg(feature = "touch-ui")]
    if answered_hold_kind == Some(app_core::OpenHoldKind::TypeRelayout)
        && matches!(event, crate::LibraryEvent::Loaded { .. })
    {
        folded.set_touch_relayout_pending(false);
        type_relayout.awaiting_settle = true;
    }
    #[cfg(feature = "touch-ui")]
    if matches!(
        *open_hold_kind,
        Some(app_core::OpenHoldKind::JumpChapter | app_core::OpenHoldKind::TypeRelayout)
    ) {
        *state = folded;
        publish_library_browse(state);
        return false;
    }
    let should_render = if boot_render_pending {
        if opening_book.is_some() {
            false
        } else {
            library_event_allows_first_render(event) || boot_open_answered
        }
    } else {
        #[cfg(feature = "touch-ui")]
        let hold_repaint = matches!(
            answered_hold_kind,
            Some(app_core::OpenHoldKind::JumpChapter | app_core::OpenHoldKind::TypeRelayout)
        ) && matches!(event, crate::LibraryEvent::Loaded { .. });
        #[cfg(not(feature = "touch-ui"))]
        let hold_repaint = false;
        let _ = answered_hold_kind;
        // An open in flight keeps its own way back, so only a settled page
        // is set again here.
        let typeface_lost = opening_book.is_none()
            && matches!(event, crate::LibraryEvent::CustomFont { .. })
            && app_core::reading_typeface_lost(state, &folded);
        hold_repaint || typeface_lost || library_event_affects_view(state, &folded, event)
    };
    *state = folded;
    publish_library_browse(state);
    should_render
}

/// Folds a library event and either renders or lifts the open gate.
///
/// Returns `true` when the event was rendered (or pended), `false` when it owed
/// no repaint — in which case the open gate was checked, and the caller should
/// `continue` to the next loop iteration.
///
/// Handles library events delivered via `LIBRARY_EVENTS`.
#[expect(clippy::too_many_arguments)] // App task state, open-hold sinks, render flags, storage slot, and incoming event.
async fn handle_library_event(
    ctx: ReducerContext,
    state: &mut ReaderState,
    opening_book: &mut Option<u32>,
    opening_request_tag: &mut Option<u16>,
    open_hold_kind: &mut Option<app_core::OpenHoldKind>,
    open_rollback: &mut Option<BookOpenRollback>,
    boot_render_pending: &mut bool,
    battery_seeded: bool,
    wake_into_reading: bool,
    boot_render_deadline: &mut Option<Instant>,
    rendering: &mut bool,
    render_pending: &mut bool,
    suppress_input_until_open_settled: &mut bool,
    block_confirm_until: &mut Option<Instant>,
    sleep_gate: &mut AppSleepGate,
    parked: &mut ParkedStorage,
    reader_relayout_pending: &mut bool,
    next_page: &mut NextPageOffer,
    #[cfg(feature = "touch-ui")] edge_slide_active: bool,
    #[cfg(feature = "touch-ui")] type_relayout: &mut TypeRelayoutState,
    event: &crate::LibraryEvent,
) -> bool {
    // A library event can put the reader on a different book: `RowIsBook`
    // answers a Library press with the catalog row it resolved to, and the
    // fold moves into Reading on it. That transition owes an open exactly as a
    // keypress into Reading does, and the app is the only place that can pay
    // it: the request id it commits is the one a later open is checked
    // against, the gate it arms keeps input off the panel until the book
    // lands, and the rollback it keeps is what puts the reader back if the
    // command is refused.
    let before = *state;
    let answered = app_core::open_answered_by(event, *opening_book, *opening_request_tag);
    #[cfg(feature = "touch-ui")]
    let matched_jump = *open_hold_kind == Some(app_core::OpenHoldKind::JumpChapter)
        && app_core::open_answered_by(event, *opening_book, *opening_request_tag);
    #[cfg(not(feature = "touch-ui"))]
    let matched_jump = false;
    #[cfg(feature = "touch-ui")]
    let matched_relayout = *open_hold_kind == Some(app_core::OpenHoldKind::TypeRelayout)
        && app_core::open_answered_by(event, *opening_book, *opening_request_tag);
    #[cfg(not(feature = "touch-ui"))]
    let matched_relayout = false;
    #[cfg(feature = "touch-ui")]
    let had_relayout_hold = *open_hold_kind == Some(app_core::OpenHoldKind::TypeRelayout);
    #[cfg(feature = "touch-ui")]
    let canceled_relayout = had_relayout_hold.then_some((*opening_book, *opening_request_tag));
    #[cfg(feature = "touch-ui")]
    let jump_origin = open_rollback
        .as_ref()
        .map(|origin| (origin.book_id, origin.chapter, origin.page));
    let repaint = fold_library_event_with_relayout(
        ctx,
        state,
        opening_book,
        opening_request_tag,
        open_hold_kind,
        open_rollback,
        *boot_render_pending,
        #[cfg(feature = "touch-ui")]
        type_relayout,
        event,
    );
    #[cfg(feature = "touch-ui")]
    let scanned_invalidated_relayout = had_relayout_hold
        && matches!(event, crate::LibraryEvent::Scanned { .. })
        && open_hold_kind.is_none();
    #[cfg(not(feature = "touch-ui"))]
    let scanned_invalidated_relayout = false;
    #[cfg(feature = "touch-ui")]
    if scanned_invalidated_relayout {
        if let Some((Some(book_id), Some(tag))) = canceled_relayout {
            let _ = parked.cancel_open(book_id, tag);
        }
    }
    #[cfg(feature = "touch-ui")]
    if matches!(event, crate::LibraryEvent::FrontlightRestored(_)) && state.frontlight_available {
        crate::publish_frontlight_pwm(state.frontlight_brightness, state.frontlight_warmth);
    }
    if let Some(command) = library_browse_command_for_transition(&before, state) {
        if dispatch_storage(parked, command) == StorageDispatch::Rejected {
            *state = state.library_browse_rejected();
            publish_library_browse(state);
        }
    }
    let request_id = peek_reader_request_id();
    // A relayout's provisional answer leaves `opening_book` set. The final
    // answer decides whether to reopen.
    let reopen = (answered && opening_book.is_none())
        .then(|| app_core::reopen_after_lost_typeface(event, state, request_id))
        .flatten();
    if !repaint && reopen.is_none() {
        lift_settled_open_gate(
            *rendering,
            *opening_book,
            suppress_input_until_open_settled,
            block_confirm_until,
            sleep_gate,
            parked,
            #[cfg(feature = "touch-ui")]
            edge_slide_active,
        )
        .await;
        #[cfg(feature = "touch-ui")]
        if opening_book.is_none() && !*rendering && !*render_pending {
            clear_settled_type_relayout(type_relayout);
        }
        return false;
    }
    // A wake restore that takes Home into Reading behaves like Continue:
    // don't close out the boot placeholder book, and roll back a refused open
    // to the restored book on Home. If the user entered Reading before the
    // restore arrived, keep the real prior book so the switch still opens it.
    let transition_before = if matches!(event, crate::LibraryEvent::Restored { .. })
        && before.view == AppView::Home
        && state.view == AppView::Reading
    {
        ReaderState {
            view: before.view,
            selection: before.selection,
            ..*state
        }
    } else if reopen.is_some() {
        // The reader did not read the page that landed, so a refused reopen
        // returns to the current state.
        *state
    } else {
        before
    };
    // A rollback walks the state backwards, and the transition machinery reads
    // any book change as a switch whichever way it points. It would close out
    // the book that failed to open, writing the page the app was holding for
    // it over the real one that book has on the card, and dispatch an open for
    // a book the store is already holding. The open that failed touched
    // nothing, so the reader is back where they started and nothing is owed.
    let rolled_back = matches!(
        event,
        crate::LibraryEvent::BookOpenFailed { .. } | crate::LibraryEvent::BookOpenUnreadable { .. }
    ) || app_core::jump_recovery_reply(event)
        || scanned_invalidated_relayout;
    let command = if reopen.is_some() {
        reopen
    } else if rolled_back || matched_jump || matched_relayout {
        None
    } else {
        storage_command_for_transition(&transition_before, state, request_id)
    };
    // Only where a refused open goes back to. What the fold owes the card is
    // still told from the state before it.
    #[cfg(feature = "touch-ui")]
    let refused_to = if matches!(event, crate::LibraryEvent::CustomFont { .. }) {
        state.font_rescan_origin(&transition_before)
    } else {
        transition_before
    };
    #[cfg(not(feature = "touch-ui"))]
    let refused_to = transition_before;
    // The one event whose index came from a row the storage task just looked
    // up. The open it owes is fenced to the catalog that lookup ran against.
    let catalog_fence = match event {
        crate::LibraryEvent::RowIsBook { catalog_epoch, .. } => Some(*catalog_epoch),
        _ => None,
    };
    let dispatched = dispatch_transition_storage(
        parked,
        state,
        &refused_to,
        command,
        request_id,
        opening_book,
        opening_request_tag,
        open_hold_kind,
        suppress_input_until_open_settled,
        open_rollback,
        reader_relayout_pending,
        #[cfg(feature = "touch-ui")]
        type_relayout,
        catalog_fence,
    );
    #[cfg(not(feature = "touch-ui"))]
    let _ = dispatched;
    // A view the storage task's answer moved the reader into gets that view's
    // idle leash, as a press into it does. A Library pick reaches Reading
    // this way, by `RowIsBook`, and kept the Library's short timeout. Checked
    // after `dispatch_transition_storage` so a rejected open that rolls the
    // reader back to where it was does not push the idle deadline out to the
    // refused view's leash.
    if let Some(PowerEvent::Activity(view, _)) = view_change_activity_event(&before, state) {
        let seq = crate::note_power_activity(view);
        let _ = POWER_EVENTS.try_send(PowerEvent::Activity(view, seq));
    }
    // A jump's confirmed landing can equal the speculative target exactly.
    // It still owes a save, but never a second section load. Compare against
    // the settled origin and let pending-place resolution own provisional
    // landings instead.
    #[cfg(feature = "touch-ui")]
    let save_jump = matched_jump
        && reopen.is_none()
        && app_core::jump_landing_progress_owed(jump_origin, state, event);
    #[cfg(not(feature = "touch-ui"))]
    let save_jump = false;
    if save_jump
        || (!rolled_back
            && !matched_jump
            && !matched_relayout
            && progress_owed_without_frontlight(&transition_before, state, command.as_ref()))
    {
        dispatch_storage(parked, app_core::store_progress_command(state));
    }
    // Neither a catalog scan nor a battery sample can release the first
    // wake paint while saved-position restoration is outstanding. After
    // Restored starts OpenBook, retain the same gate through its Loaded
    // answer. Empty catalogs and SettingsRestored clear read_request_pending,
    // allowing the existing Home fallback.
    #[cfg(feature = "touch-ui")]
    if dispatched.awaiting_relayout_result.is_some() {
        crate::invalidate_touch_frame();
        *boot_render_deadline = None;
        *render_pending = false;
        return false;
    }
    if *boot_render_pending
        && (opening_book.is_some() || wake_restore_pending(wake_into_reading, state))
    {
        *boot_render_deadline = None;
        return false;
    }
    // Rows from a move walked away from can land before the book's folder.
    if awaiting_book_folder(state) {
        return false;
    }
    if *rendering {
        *render_pending = true;
    } else if *boot_render_pending && !battery_seeded {
        if boot_render_deadline.is_none() {
            *boot_render_deadline =
                Some(Instant::now() + Duration::from_millis(BOOT_BATTERY_SEED_WAIT_MS));
        }
    } else {
        *boot_render_deadline = None;
        send_render(first_render_kind(boot_render_pending), state, next_page).await;
        *rendering = true;
        *render_pending = false;
    }
    true
}

/// Whether folding `event` from `state` into `folded` calls for a repaint.
/// Rescan notices return false because the display task paints their plate.
fn library_event_affects_view(
    state: &ReaderState,
    folded: &ReaderState,
    event: &crate::LibraryEvent,
) -> bool {
    match *event {
        crate::LibraryEvent::TitleIndexReady { .. } => {
            state.view == AppView::Library && state.library_browse != folded.library_browse
        }
        // A scan replaces the catalog wholesale. Even at an unchanged count
        // the rows may have been reordered, and the reducer acts on that:
        // it adopts the epoch, can clamp the selection, and dismisses an open
        // action sheet. Repainting on the count alone would leave the panel
        // showing the old rows — and an open sheet the state no longer has —
        // so the next press would be read against a list the reader cannot
        // see, up to Confirm opening a book under a sheet still on screen.
        crate::LibraryEvent::Scanned {
            count,
            catalog_epoch,
        } => {
            #[cfg(feature = "touch-ui")]
            let touch_changed = state.input_model == app_core::UiInputModel::TouchFirst
                && ((state.view == AppView::Home
                    && (folded.touch_home_continue() != state.touch_home_continue()
                        || folded.book_id != state.book_id))
                    || (state.view == AppView::Settings
                        && folded.touch_effective_return_origin()
                            != state.touch_effective_return_origin()));
            #[cfg(not(feature = "touch-ui"))]
            let touch_changed = false;
            folded.view != state.view
                || touch_changed
                || (state.view == AppView::Library
                    && (state.library_count != count || state.catalog_epoch != catalog_epoch))
        }
        crate::LibraryEvent::Loaded {
            book_id,
            text_replaced,
            ..
        } => {
            if state.book_id != book_id {
                return false;
            }
            if app_core::loaded_repaints(
                state.view == AppView::Reading,
                text_replaced,
                folded.page != state.page,
            ) {
                return true;
            }
            #[cfg(feature = "touch-ui")]
            if state.view == AppView::Reading
                && state.reading_overlay.is_touch_hub()
                && (folded.touch_place_pending != state.touch_place_pending
                    || folded.sd_total_pages != state.sd_total_pages
                    || folded.sd_chapter_count != state.sd_chapter_count
                    || folded.chapter != state.chapter
                    || folded.touch_reading_hub_caps() != state.touch_reading_hub_caps())
            {
                return true;
            }
            false
        }
        crate::LibraryEvent::ChaptersLoaded { book_id, .. } => {
            state.book_id == book_id && state.view == AppView::Chapters
        }
        // Handled before the reducer; never reaches here.
        crate::LibraryEvent::BookOpenFailed { .. } => true,
        // The store holds an error where the page was, so the reader is owed
        // the frame that shows it.
        crate::LibraryEvent::BookOpenUnreadable { book_id, .. } => state.book_id == book_id,
        crate::LibraryEvent::ChapterPage {
            book_id,
            chapter,
            page,
        } => {
            state.book_id == book_id
                && state
                    .sd_chapter_pages
                    .get(chapter as usize)
                    .map(|stored| *stored != page.min(u16::MAX as u32) as u16)
                    .unwrap_or(false)
        }
        crate::LibraryEvent::CustomFont { .. } => {
            #[cfg(feature = "touch-ui")]
            let on_type_sheet = state.input_model == app_core::UiInputModel::TouchFirst
                && state.view == AppView::Reading
                && state.reading_overlay.is_touch_type_sheet()
                && !state.touch_relayout_pending;
            #[cfg(not(feature = "touch-ui"))]
            let on_type_sheet = false;
            state.view == AppView::Settings || on_type_sheet
        }
        crate::LibraryEvent::FrontlightRestored(_) => {
            #[cfg(feature = "touch-ui")]
            {
                state.frontlight_available && state.touch_step_repaint_surface()
            }
            #[cfg(not(feature = "touch-ui"))]
            {
                state.frontlight_available
            }
        }
        crate::LibraryEvent::Restored { .. } | crate::LibraryEvent::SettingsRestored { .. } => true,
        // The settled note only shows while the user is still waiting in
        // Library on this very request; an abandoned clear's answer changes
        // nothing on screen, so it must not cost a panel refresh either.
        crate::LibraryEvent::CacheCleared { request_id, .. } => {
            state.view == AppView::Library
                && matches!(
                    state.library_menu,
                    app_core::LibraryMenu::Busy { request_id: outstanding, .. }
                        if outstanding == request_id
                )
        }
        // Always: the status it travels with is what the screen reads, and
        // the fold cannot see it, so a repaint that waited on the fold moving
        // would leave the panel showing rows the store no longer has.
        crate::LibraryEvent::LibraryUnreadable { .. } => true,
        // The display task paints this note itself, before the scan. A render
        // asked for here would run only after the scan, over the new catalog,
        // and `Scanned` already owes the frame that replaces the note.
        crate::LibraryEvent::Rescanning { .. } => false,
        // A move through the tree replaces the rows, and a book found under
        // one leaves Library outright. Compare the fold rather than the
        // event. The answer to a move walked away from still moves the rows,
        // since storage made the move, but only the Library draws them, so
        // on Home it must not cost a panel refresh.
        crate::LibraryEvent::FolderListed { .. }
        | crate::LibraryEvent::RowIsBook { .. }
        | crate::LibraryEvent::RowFailed { .. } => {
            folded.view != state.view
                || (folded.view == AppView::Library
                    && (folded.library_depth != state.library_depth
                        || folded.library_count != state.library_count
                        || folded.library_books != state.library_books
                        || folded.library_menu != state.library_menu
                        // Fallback relists retire the old row window even
                        // when the visible folder and cursor are unchanged.
                        // Repaint to dismiss the temporary card-reading note.
                        || folded.library_browse_epoch != state.library_browse_epoch))
                || folded.selection != state.selection
                || folded.library_browse != state.library_browse
        }
    }
}

fn library_event_allows_first_render(event: &crate::LibraryEvent) -> bool {
    matches!(
        event,
        crate::LibraryEvent::Restored { .. }
            | crate::LibraryEvent::SettingsRestored { .. }
            | crate::LibraryEvent::Scanned { .. }
            | crate::LibraryEvent::TitleIndexReady { .. }
            | crate::LibraryEvent::LibraryUnreadable { .. }
    )
}

/// Sends `command`, parks it behind whatever is already waiting, or reports
/// that it could do neither. See [`ParkedStorage`] for why an open is never
/// the thing that gets dropped.
fn dispatch_storage(parked: &mut ParkedStorage, command: StorageCommand) -> StorageDispatch {
    let outcome = parked.dispatch(command, |command| {
        STORAGE_COMMANDS.try_send(command).is_ok()
    });
    #[cfg(feature = "touch-ui")]
    if matches!(command, StorageCommand::StoreFrontlight(_)) {
        // ParkedStorage reserves a dedicated light slot; a finalized edit
        // remains owed until that slot is accepted by the storage channel.
        crate::touch_input::set_app_frontlight_parked(outcome == StorageDispatch::Parked);
    }
    match outcome {
        StorageDispatch::Sent => log_storage_sent(command),
        StorageDispatch::Parked => log_storage_command("queue", command),
        StorageDispatch::Rejected => log_storage_command("rejected", command),
    }
    outcome
}

/// Lifts the open's input gate on an event that owed no repaint.
///
/// The gate is normally lifted where a display cycle ends, because for an open
/// that repaints the cycle *is* the open landing on the panel. An open answered
/// out of the resident section window at the page the reader was already on
/// moves nothing on screen, so `loaded_repaints` sends no render and no cycle
/// ends — and this event is the last thing that open produces. Left here, the
/// gate never opens again: input ignored, sleep deferred, until the battery
/// goes.
///
/// A frame still in flight is left alone: its own acknowledgement lifts the
/// gate, and it is the frame a deferred press must not overtake.
async fn lift_settled_open_gate(
    rendering: bool,
    opening_book: Option<u32>,
    suppress_input_until_open_settled: &mut bool,
    block_confirm_until: &mut Option<Instant>,
    sleep_gate: &mut AppSleepGate,
    parked: &ParkedStorage,
    #[cfg(feature = "touch-ui")] edge_slide_active: bool,
) {
    if !app_core::open_gate_may_lift(
        *suppress_input_until_open_settled,
        opening_book.is_some(),
        rendering,
    ) {
        return;
    }
    *suppress_input_until_open_settled = false;
    // The same debounce the acknowledgement path applies: the press that opened
    // the book must not carry through into the page now on screen.
    *block_confirm_until = Some(Instant::now() + Duration::from_millis(POST_OPEN_CONFIRM_BLOCK_MS));
    // After the flag, as everywhere else, so the blockers it feeds are current.
    let _ = release_deferred_sleep(
        sleep_gate,
        opening_book,
        parked,
        *suppress_input_until_open_settled,
        #[cfg(feature = "touch-ui")]
        edge_slide_active,
    )
    .await;
}

/// Sends a Power press that was held back, once the app owes nothing — neither
/// storage work nor the frame that resolves an open.
///
/// Called from the two points that end a display cycle, from
/// [`lift_settled_open_gate`], which is the case where no cycle ends, and from
/// the main loop's offer branch, which empties the parked queue without one.
/// Where the open suppression is lifted, *after* it, so the press cannot
/// overtake the frame it is waiting for; the offer branch lifts nothing, and
/// an open it hands over keeps the press held through the same blockers.
/// Capture the activity boundary at the point of the explicit request,
/// before waiting for room in the power-event queue. Earlier inputs must
/// not cancel a later deliberate Power press.
#[cfg(not(feature = "touch-ui"))]
type AppSleepGate = SleepGate;

#[cfg(not(feature = "touch-ui"))]
fn explicit_sleep_event() -> PowerEvent {
    sleep_event_from_snapshot(crate::power_activity_snapshot())
}

fn sleep_event_from_snapshot(snapshot: crate::PowerActivitySnapshot) -> PowerEvent {
    let (ui_seq, browser_seq) = snapshot.sequences();
    PowerEvent::SleepNow {
        ui_seq,
        browser_seq,
    }
}

/// Touch firmware preserves the producer's Power boundary while durability
/// work settles. App-side notifications from earlier work do not invalidate
/// it, but subsequent input does, even before that input is dispatched.
#[cfg(feature = "touch-ui")]
struct AppSleepGate {
    gate: SleepGate,
    activity: u32,
}

#[cfg(feature = "touch-ui")]
impl AppSleepGate {
    const fn new() -> Self {
        Self {
            gate: SleepGate::new(),
            activity: 0,
        }
    }

    fn request(&mut self, blockers: SleepBlockers, activity: u32) -> Option<PowerEvent> {
        self.activity = activity;
        let Some(snapshot) = crate::channels::power_snapshot_for_input_activity(activity) else {
            self.gate = SleepGate::new();
            return None;
        };
        self.gate
            .press(blockers)
            .then(|| sleep_event_from_snapshot(snapshot))
    }

    fn release(&mut self, blockers: SleepBlockers) -> Option<PowerEvent> {
        if !self.gate.is_deferred() {
            return None;
        }
        let Some(snapshot) = crate::channels::power_snapshot_for_input_activity(self.activity)
        else {
            self.gate = SleepGate::new();
            return None;
        };
        self.gate
            .release(blockers)
            .then(|| sleep_event_from_snapshot(snapshot))
    }

    const fn is_deferred(&self) -> bool {
        self.gate.is_deferred()
    }
}

async fn release_deferred_sleep(
    gate: &mut AppSleepGate,
    opening_book: Option<u32>,
    parked: &ParkedStorage,
    awaiting_open_frame: bool,
    #[cfg(feature = "touch-ui")] edge_slide_active: bool,
) -> bool {
    let blockers = sleep_blockers(
        opening_book,
        parked,
        awaiting_open_frame,
        #[cfg(feature = "touch-ui")]
        edge_slide_active,
    );
    #[cfg(feature = "touch-ui")]
    let request = gate.release(blockers);
    #[cfg(not(feature = "touch-ui"))]
    let request = gate.release(blockers).then(explicit_sleep_event);
    if let Some(request) = request {
        crate::runtime_log!("app: deferred sleep released");
        let _ = POWER_EVENTS.send(request).await;
        true
    } else {
        false
    }
}

fn sleep_blockers(
    opening_book: Option<u32>,
    parked: &ParkedStorage,
    awaiting_open_frame: bool,
    #[cfg(feature = "touch-ui")] edge_slide_active: bool,
) -> SleepBlockers {
    SleepBlockers {
        open_unresolved: opening_book.is_some(),
        parked_storage: !parked.is_empty(),
        awaiting_open_frame,
        #[cfg(feature = "touch-ui")]
        edge_slide_pending: edge_slide_active || crate::touch_input::edge_slide_mailbox_pending(),
    }
}

#[cfg(feature = "touch-ui")]
#[expect(clippy::too_many_arguments)] // Frame eligibility checks read independent app-task flags directly.
fn edge_slide_frame_eligible(
    state: &ReaderState,
    meta: crate::PublishedFrameMeta,
    rendering: bool,
    render_pending: bool,
    awaiting_chapter_list: bool,
    opening_book: Option<u32>,
    suppress_input_until_open_settled: bool,
    wake_restore_held: bool,
    contact_epoch: u32,
    side: app_core::touch::EdgeSide,
    track_drag_in_progress: bool,
) -> bool {
    // A track slide comes only from a frame that drew the track, and the
    // epoch below ties the contact to that frame.
    let surface_shown = if side.is_track() {
        meta.modal == app_core::touch::TouchModal::ReadingSheet
    } else {
        meta.edge_slide_enabled
    };
    // A drag on a track repaints the hub as it goes. Those repaints carry
    // the frame, so the epoch still vouches for the contact through them.
    let through_repaint = side.is_track() && (track_drag_in_progress || meta.light_repaint);
    let settled = through_repaint || (!rendering && !render_pending);
    meta.active
        && !meta.overflowed
        && surface_shown
        && meta.epoch == contact_epoch
        && settled
        && !awaiting_chapter_list
        && opening_book.is_none()
        && !suppress_input_until_open_settled
        && !wake_restore_held
        && state.touch_light_slide_eligible(side)
}

#[cfg(feature = "touch-ui")]
#[expect(clippy::too_many_arguments)] // Merges the saved light into state, storage, and repaint sinks.
fn apply_deferred_frontlight_restore(
    ctx: ReducerContext,
    state: &mut ReaderState,
    frontlight_changed_since_boot: bool,
    deferred_frontlight_restore: &mut Option<SavedLight>,
    pending_storage: &mut ParkedStorage,
    step_repaint_deadline: &mut Option<Instant>,
    rendering: bool,
    render_pending: &mut bool,
) {
    let Some(saved) = deferred_frontlight_restore.take() else {
        return;
    };
    if !state.frontlight_available {
        return;
    }
    let before = (state.frontlight_brightness, state.frontlight_warmth);
    *state = state.with_clock(crate::wall_clock());
    if frontlight_changed_since_boot {
        *state = state.with_late_saved_light(saved, true);
        // The change was saved without the settings that had not loaded yet.
        dispatch_frontlight_change(pending_storage, state);
    } else {
        *state = state.apply_library_event(ctx, crate::LibraryEvent::FrontlightRestored(saved));
    }
    crate::publish_frontlight_pwm(state.frontlight_brightness, state.frontlight_warmth);
    if state.touch_step_repaint_surface()
        && (state.frontlight_brightness, state.frontlight_warmth) != before
    {
        if rendering {
            *render_pending = true;
        } else {
            *step_repaint_deadline = Some(Instant::now());
        }
    }
}

#[cfg(feature = "touch-ui")]
#[expect(clippy::too_many_arguments)] // Persists a finalized edge-slide or track value into state, storage, and repaint sinks.
fn commit_edge_slide_finalization(
    state: &mut ReaderState,
    session_active: bool,
    frontlight_changed_since_boot: &mut bool,
    deferred_frontlight_restore: &mut Option<SavedLight>,
    pending_storage: &mut ParkedStorage,
    step_repaint_deadline: &mut Option<Instant>,
    rendering: bool,
    render_pending: &mut bool,
    save: SavedLight,
    side: Option<app_core::touch::EdgeSide>,
) {
    let before = (state.frontlight_brightness, state.frontlight_warmth);
    let mut save = save;
    // With another slide already begun, the saved settings wait for its end.
    if !session_active {
        if let Some(saved) = deferred_frontlight_restore.take() {
            let keep_brightness = *frontlight_changed_since_boot
                || !side.is_some_and(app_core::touch::EdgeSide::drives_warmth);
            *state = state
                .with_clock(crate::wall_clock())
                .with_late_saved_light(saved, keep_brightness);
            save = state.saved_light();
            crate::publish_frontlight_pwm(state.frontlight_brightness, state.frontlight_warmth);
        }
    }
    let state_changed = (state.frontlight_brightness, state.frontlight_warmth) != before;
    // The hub drew the old value under the finger. The repaint that shows
    // the new one is due now, and the loop holds it while a finger is down.
    // When a render is already in flight, it already drew any motion applied
    // before it started, so only a late deferred-restore merge still owes a
    // follow-up frame.
    if state.touch_step_repaint_surface() {
        if rendering {
            if state_changed {
                *render_pending = true;
            }
        } else if side.is_some_and(app_core::touch::EdgeSide::is_track) || state_changed {
            *step_repaint_deadline = Some(Instant::now());
        }
    }
    *frontlight_changed_since_boot = true;
    if state.frontlight_available {
        crate::note_frontlight_change(save);
        dispatch_storage(pending_storage, StorageCommand::StoreFrontlight(save));
    }
    let seq = crate::note_power_activity(state.view);
    let _ = POWER_EVENTS.try_send(PowerEvent::Activity(state.view, seq));
}

#[cfg(feature = "touch-ui")]
#[expect(clippy::too_many_arguments)] // Drains coalesced edge-slide events into app-task state and persistence sinks.
fn drain_edge_slide_mailbox(
    input_order: Option<u32>,
    ctx: ReducerContext,
    state: &mut ReaderState,
    session: &mut app_core::touch::EdgeSlideSession,
    frontlight_changed_since_boot: &mut bool,
    deferred_frontlight_restore: &mut Option<SavedLight>,
    pending_storage: &mut ParkedStorage,
    step_repaint_deadline: &mut Option<Instant>,
    rendering: bool,
    render_pending: &mut bool,
    awaiting_chapter_list: bool,
    opening_book: Option<u32>,
    suppress_input_until_open_settled: bool,
    wake_restore_held: bool,
) {
    while let Some(batch) = crate::touch_input::take_edge_slide_batch(input_order) {
        let meta = crate::published_touch_frame_meta();
        let frame_eligible = edge_slide_frame_eligible(
            state,
            meta,
            rendering,
            *render_pending,
            awaiting_chapter_list,
            opening_book,
            suppress_input_until_open_settled,
            wake_restore_held,
            batch.contact.frame_epoch,
            batch.side,
            batch.side.is_track() && session.active_contact() == Some(batch.contact),
        );
        let on_track = batch.side.is_track();
        let effect = session.apply_batch(state, batch, frame_eligible);
        if let Some((brightness, warmth)) = effect.pwm_changed {
            crate::publish_frontlight_pwm(brightness, warmth);
            let seq = crate::note_power_activity(state.view);
            let _ = POWER_EVENTS.try_send(PowerEvent::Activity(state.view, seq));
            // The knob follows the finger, the lift included. The hub
            // repaints now, or as soon as the repaint in flight is done.
            if on_track && state.touch_step_repaint_surface() {
                if rendering {
                    *render_pending = true;
                } else {
                    *step_repaint_deadline = Some(Instant::now());
                }
            }
        }
        if let Some(save) = effect.finalized_save {
            commit_edge_slide_finalization(
                state,
                session.is_active(),
                frontlight_changed_since_boot,
                deferred_frontlight_restore,
                pending_storage,
                step_repaint_deadline,
                rendering,
                render_pending,
                save,
                effect.finalized_side,
            );
        }
        if effect.ended && !session.is_active() {
            apply_deferred_frontlight_restore(
                ctx,
                state,
                *frontlight_changed_since_boot,
                deferred_frontlight_restore,
                pending_storage,
                step_repaint_deadline,
                rendering,
                render_pending,
            );
        }
    }
    crate::touch_input::set_app_edge_slide_pending(session.is_active());
}

#[cfg(feature = "touch-ui")]
#[expect(clippy::too_many_arguments)] // Finalizes an active edge-slide or track gesture into state, storage, and repaint sinks.
fn force_finalize_edge_slide(
    ctx: ReducerContext,
    state: &mut ReaderState,
    session: &mut app_core::touch::EdgeSlideSession,
    frontlight_changed_since_boot: &mut bool,
    deferred_frontlight_restore: &mut Option<SavedLight>,
    pending_storage: &mut ParkedStorage,
    step_repaint_deadline: &mut Option<Instant>,
    rendering: bool,
    render_pending: &mut bool,
) {
    let effect = session.force_finalize(state);
    if let Some(save) = effect.finalized_save {
        commit_edge_slide_finalization(
            state,
            session.is_active(),
            frontlight_changed_since_boot,
            deferred_frontlight_restore,
            pending_storage,
            step_repaint_deadline,
            rendering,
            render_pending,
            save,
            effect.finalized_side,
        );
    }
    if effect.ended {
        apply_deferred_frontlight_restore(
            ctx,
            state,
            *frontlight_changed_since_boot,
            deferred_frontlight_restore,
            pending_storage,
            step_repaint_deadline,
            rendering,
            render_pending,
        );
    }
    crate::touch_input::set_app_edge_slide_pending(session.is_active());
}

/// Hands parked commands to the storage task in arrival order, for as long as
/// the channel takes them. A refusal ends the drain with the rest still
/// parked, in order; nothing is lost, and the loop's own offer branch retries
/// as soon as a slot frees. Async only so it reads like the other arms of the
/// loop — it never awaits, which is the point (see the body).
async fn drain_parked_storage(
    parked: &mut ParkedStorage,
    opening_book: &mut Option<u32>,
    opening_request_tag: &mut Option<u16>,
    open_hold_kind: &mut Option<app_core::OpenHoldKind>,
    suppress_input_until_open_settled: &mut bool,
    #[cfg(feature = "touch-ui")] input_model: app_core::UiInputModel,
) {
    while let Some(command) = parked.front() {
        // Offered, never awaited. Blocking here would park this task inside
        // the event arm, where it is neither receiving library events nor
        // returning to its select — and the display task stops taking storage
        // commands while it holds a settling event that only this task can
        // receive. Two live tasks, each waiting on the other. Waiting for a
        // slot is only safe from the select, where the receivers stay live.
        if STORAGE_COMMANDS.try_send(command).is_err() {
            return;
        }
        accept_parked_storage(
            parked,
            opening_book,
            opening_request_tag,
            open_hold_kind,
            suppress_input_until_open_settled,
            #[cfg(feature = "touch-ui")]
            input_model,
            command,
        );
    }
}

/// Waits for the storage task to take the oldest parked command, or forever
/// when nothing is parked.
///
/// Safe to await only as a branch of the main loop's select: losing the race
/// cancels the send, and winning it means the command is already queued, so
/// the caller owes it a `pop_front`. `select` polls the receivers first and
/// returns on the first ready branch, so a completed send is never discarded.
async fn offer_parked_storage(parked: &ParkedStorage) -> StorageCommand {
    let Some(command) = parked.front() else {
        return core::future::pending::<StorageCommand>().await;
    };
    STORAGE_COMMANDS.send(command).await;
    command
}

/// Records a parked command that has just reached the storage task: it is off
/// the queue, and an open now owns the input lock until its frame settles.
fn accept_parked_storage(
    parked: &mut ParkedStorage,
    opening_book: &mut Option<u32>,
    opening_request_tag: &mut Option<u16>,
    open_hold_kind: &mut Option<app_core::OpenHoldKind>,
    suppress_input_until_open_settled: &mut bool,
    #[cfg(feature = "touch-ui")] input_model: app_core::UiInputModel,
    command: StorageCommand,
) {
    parked.pop_front();
    #[cfg(feature = "touch-ui")]
    if matches!(command, StorageCommand::StoreFrontlight(_)) {
        crate::touch_input::set_app_frontlight_parked(false);
    }
    log_storage_sent(command);
    if let Some((book_id, tag, kind)) = open_book_id_and_tag(
        command,
        #[cfg(feature = "touch-ui")]
        input_model,
    ) {
        let preserve_hold = *opening_book == Some(book_id)
            && *opening_request_tag == Some(tag)
            && open_hold_kind.is_some();
        *opening_book = Some(book_id);
        *opening_request_tag = Some(tag);
        if !preserve_hold {
            *open_hold_kind = Some(kind);
        }
        *suppress_input_until_open_settled = true;
    }
}

fn open_book_id_and_tag(
    command: StorageCommand,
    #[cfg(feature = "touch-ui")] input_model: app_core::UiInputModel,
) -> Option<(u32, u16, app_core::OpenHoldKind)> {
    match command {
        StorageCommand::OpenBook {
            request_id,
            book_id,
            ..
        } => Some((
            book_id,
            app_core::loaded_request_tag(request_id),
            app_core::OpenHoldKind::OpenBook,
        )),
        #[cfg(feature = "touch-ui")]
        StorageCommand::JumpChapter {
            request_id,
            book_id,
            ..
        } if input_model == app_core::UiInputModel::TouchFirst => Some((
            book_id,
            app_core::loaded_request_tag(request_id),
            app_core::OpenHoldKind::JumpChapter,
        )),
        _ => None,
    }
}

fn should_block_post_open_confirm(event: InputEvent, block_until: &mut Option<Instant>) -> bool {
    let Some(until) = *block_until else {
        return false;
    };
    if Instant::now() >= until {
        *block_until = None;
        return false;
    }
    #[cfg(feature = "touch-ui")]
    if matches!(
        event,
        InputEvent::Touch {
            action: app_core::touch::UiAction::LegacyButton(Button::Confirm),
            ..
        }
    ) {
        return true;
    }
    matches!(
        event,
        InputEvent::Sample {
            button: Some(Button::Confirm),
            ..
        }
    )
}

async fn send_render(kind: RenderKind, state: &ReaderState, next_page: &mut NextPageOffer) {
    // Freeze and stamp together. This is the only place a render is sent, and
    // the instant the state stops being able to change is the boundary the
    // bench pairs presses against -- see `RenderRequest::requested_at_ms`.
    // Stamping on the consumer side instead was wrong: a render queued while
    // the display task is mid-flush, mid-prestage, or inside a storage or
    // background-build step waits for all of it, and a press arriving during
    // that wait would be credited to a frame frozen before it existed.
    // Publishing here and not after apply_input is the difference between
    // seeing the app's state and seeing only the presses. A Library pick is
    // answered by the card, so the move to Reading arrives as a storage
    // event and never touches the input arm: a scenario watching the input
    // side would still read "library" after the book opened, and press
    // Confirm into a hold that Library keeps while a pick is in flight.
    #[cfg(feature = "bench-selftest")]
    crate::bench::publish_view(
        state.view,
        state.orientation,
        state.front_buttons == app_core::FrontButtons::PagesLeft,
        state.library_depth,
        state.page,
        state.selection,
    );
    #[cfg(all(feature = "bench-selftest", feature = "touch-ui"))]
    crate::bench_selftest::publish_touch_navigation(state, reducer_context());
    let mut request = state.render_request(kind);
    request.requested_at_ms = Instant::now().as_millis();
    // A frame shows the time it was drawn at, which can be minutes after the
    // input that last brought the clock's reading into the state.
    #[cfg(feature = "touch-ui")]
    {
        let clock = crate::wall_clock();
        if request.clock.available() && clock.available() {
            request.clock = clock;
        }
    }
    DISPLAY_COMMANDS
        .send(DisplayCommand::Render(next_page.rendered(request)))
        .await;
}

/// The app's half of drawing the next page ahead of the press (see
/// `fw_c3::next_page`): which reading page the last render showed, and
/// which page was offered since.
struct NextPageOffer {
    shown: Option<app_core::ReadingPageKey>,
    offered: Option<app_core::ReadingPageKey>,
}

impl NextPageOffer {
    const fn new() -> Self {
        Self {
            shown: None,
            offered: None,
        }
    }

    /// `request` is going out; the display task drops anything it staged.
    fn rendered(&mut self, request: RenderRequest) -> RenderRequest {
        self.shown = request.reading_page_key();
        self.offered = None;
        request
    }

    /// Offer the display task the render a Next press would send, once per
    /// page: only while `quiet` (no render in flight or pending, no open,
    /// jump, or queued storage request) and while the reader's page is the
    /// page the last render showed, so no turn is on its way.
    fn offer(&mut self, state: &ReaderState, ctx: ReducerContext, quiet: bool) {
        if !quiet
            || self.shown.is_none()
            || state.render_request(RenderKind::Page).reading_page_key() != self.shown
        {
            return;
        }
        // Count first, then look for queued input: a press counted
        // before this read is still queued here (it is skipped), one
        // counted after it makes the display task drop the offer.
        let presses = crate::BUTTON_PRESSES.load(Ordering::Relaxed);
        if !INPUT_EVENTS.is_empty() {
            return;
        }
        let Some(request) = state.next_page_request(ctx) else {
            return;
        };
        let key = request.reading_page_key();
        if key == self.offered {
            return;
        }
        if DISPLAY_COMMANDS
            .try_send(DisplayCommand::StageNext { request, presses })
            .is_ok()
        {
            self.offered = key;
        }
    }
}

/// What a dispatched transition owes the rest of the loop.
struct OpenDispatch {
    /// A chapter list is genuinely in flight on storage, so the current frame
    /// holds until its `ChaptersLoaded` event schedules the Chapters render.
    awaiting_chapter_list: bool,
    /// Request ID of a `LoadChapters` command accepted (`Sent` or `Parked`) by
    /// storage so stale/abandoned replies are ignored and touch stays fenced
    /// across interim renders until that request settles.
    pending_chapters_request: Option<u32>,
    /// A TouchHub chapter jump is in flight, so the panel holds the hub frame
    /// until `Loaded`, `BookOpenFailed`, or `BookOpenUnreadable` lands.
    #[cfg(feature = "touch-ui")]
    awaiting_jump_result: bool,
    /// A TouchTypeSheet fenced relayout open is in flight, so app keeps the
    /// touch frame invalidated until the pending plate or final frame paints.
    #[cfg(feature = "touch-ui")]
    awaiting_relayout_result: Option<u32>,
}

fn open_dispatch_for_chapters(
    command: &StorageCommand,
    request_id: u32,
    outcome: StorageDispatch,
) -> OpenDispatch {
    let is_chapters = matches!(command, StorageCommand::LoadChapters { .. });
    OpenDispatch {
        awaiting_chapter_list: outcome == StorageDispatch::Sent && is_chapters,
        pending_chapters_request: (outcome != StorageDispatch::Rejected && is_chapters)
            .then_some(request_id),
        #[cfg(feature = "touch-ui")]
        awaiting_jump_result: false,
        #[cfg(feature = "touch-ui")]
        awaiting_relayout_result: None,
    }
}

#[expect(clippy::too_many_arguments)] // The parked storage, the state, the transition and the sinks it needs; fires in every X4 and X3 build
fn dispatch_transition_storage(
    parked: &mut ParkedStorage,
    state: &mut ReaderState,
    previous: &ReaderState,
    storage_command: Option<StorageCommand>,
    request_id: u32,
    opening_book: &mut Option<u32>,
    opening_request_tag: &mut Option<u16>,
    open_hold_kind: &mut Option<app_core::OpenHoldKind>,
    suppress_input_until_open_settled: &mut bool,
    open_rollback: &mut Option<BookOpenRollback>,
    reader_relayout_pending: &mut bool,
    #[cfg(feature = "touch-ui")] type_relayout: &mut TypeRelayoutState,
    catalog_fence: Option<u32>,
) -> OpenDispatch {
    // An open that came from resolving a Library row says which catalog the
    // row was resolved in, so the storage task can refuse it when a rebuild
    // has put a different book under that number in the meantime. Stamped
    // here rather than inside the transition, because only the caller knows
    // where the index came from.
    let storage_command = match storage_command {
        Some(StorageCommand::OpenBook {
            request_id,
            book_id,
            index,
            chapter,
            target_pages,
            type_settings,
            font_list,
            portrait,
            previous,
            pointer,
            catalog_epoch,
            resolve_place,
            resume_at_start,
        }) => Some(StorageCommand::OpenBook {
            request_id,
            book_id,
            index,
            chapter,
            target_pages,
            type_settings,
            font_list,
            portrait,
            previous,
            pointer,
            // The event is the better witness: it carries the epoch the row
            // was resolved in, including for a row naming the book already
            // being read, which the state diff cannot tell from staying put.
            // The reducer's own reading stands only where no event answered.
            catalog_epoch: catalog_fence.or(catalog_epoch),
            resolve_place,
            resume_at_start,
        }),
        other => other,
    };
    let mut dispatch = OpenDispatch {
        awaiting_chapter_list: false,
        pending_chapters_request: None,
        #[cfg(feature = "touch-ui")]
        awaiting_jump_result: false,
        #[cfg(feature = "touch-ui")]
        awaiting_relayout_result: None,
    };
    if let Some(command) = storage_command {
        let outcome = dispatch_storage(parked, command);
        dispatch = apply_storage_dispatch_outcome(
            state,
            previous,
            command,
            request_id,
            outcome,
            opening_book,
            opening_request_tag,
            open_hold_kind,
            suppress_input_until_open_settled,
            open_rollback,
            reader_relayout_pending,
            #[cfg(feature = "touch-ui")]
            type_relayout,
        );
    }
    dispatch
}

#[expect(clippy::too_many_arguments)] // Bookkeeping outputs mirrored from dispatch_transition_storage; fires in every X4 and X3 build
fn apply_storage_dispatch_outcome(
    state: &mut ReaderState,
    previous: &ReaderState,
    command: StorageCommand,
    request_id: u32,
    outcome: StorageDispatch,
    opening_book: &mut Option<u32>,
    opening_request_tag: &mut Option<u16>,
    open_hold_kind: &mut Option<app_core::OpenHoldKind>,
    suppress_input_until_open_settled: &mut bool,
    open_rollback: &mut Option<BookOpenRollback>,
    reader_relayout_pending: &mut bool,
    #[cfg(feature = "touch-ui")] type_relayout: &mut TypeRelayoutState,
) -> OpenDispatch {
    match outcome {
        StorageDispatch::Rejected => {
            // Nothing reached the storage task, so nothing is coming back.
            // Arming the open lock here would wait on a Loaded that cannot
            // arrive and ignore every button until the battery is pulled;
            // put the reader back on the book it never actually left
            // instead. The render below then redraws that book.
            let hold = app_core::open_hold(&command, previous);
            if hold.opening_book.is_some() {
                *state = state.restore_after_failed_open(previous.open_rollback());
                #[cfg(feature = "touch-ui")]
                if hold.kind == Some(app_core::OpenHoldKind::TypeRelayout) {
                    state.set_touch_relayout_pending(false);
                    *reader_relayout_pending = false;
                    clear_settled_type_relayout(type_relayout);
                }
            }
            OpenDispatch {
                awaiting_chapter_list: false,
                pending_chapters_request: None,
                #[cfg(feature = "touch-ui")]
                awaiting_jump_result: false,
                #[cfg(feature = "touch-ui")]
                awaiting_relayout_result: None,
            }
        }
        outcome => {
            // Open/extend commands carry the current type settings, so any
            // dispatched command syncs the reader store.
            *reader_relayout_pending = false;
            commit_reader_request_id(request_id);
            // What an open in flight leaves the app holding, decided in
            // `app_core` where a test can walk the whole sequence: the
            // book being waited on, and where to put the reader back if
            // the open is refused rather than answered.
            let hold = app_core::open_hold(&command, previous);
            if let Some(book_id) = hold.opening_book {
                *opening_book = Some(book_id);
                *opening_request_tag = hold.opening_request_tag;
                *open_hold_kind = hold.kind;
                *suppress_input_until_open_settled = true;
                *open_rollback = hold.rollback;
            }
            #[cfg_attr(not(feature = "touch-ui"), allow(unused_mut))]
            let mut dispatch = open_dispatch_for_chapters(&command, request_id, outcome);
            #[cfg(feature = "touch-ui")]
            if hold.kind == Some(app_core::OpenHoldKind::JumpChapter)
                && previous.view == AppView::Reading
                && previous.reading_overlay.is_touch_hub()
            {
                dispatch.awaiting_jump_result = true;
            }
            #[cfg(feature = "touch-ui")]
            if hold.kind == Some(app_core::OpenHoldKind::TypeRelayout) {
                state.set_touch_relayout_pending(true);
                type_relayout.awaiting_settle = false;
                crate::arm_type_relayout_request(request_id);
                dispatch.awaiting_relayout_result = Some(request_id);
            }
            dispatch
        }
    }
}

/// Every page turn sends an extend and a progress write, so those two lines need
/// `serial-log`. A command that has to wait or is refused always gets its line.
fn log_storage_sent(command: StorageCommand) {
    let every_turn = matches!(
        command,
        StorageCommand::ExtendSection { .. } | StorageCommand::StoreProgress { .. }
    );
    if cfg!(feature = "serial-log") || !every_turn {
        log_storage_command("send", command);
    }
}

fn log_storage_command(label: &str, command: StorageCommand) {
    match command {
        StorageCommand::OpenBook {
            request_id,
            book_id,
            index,
            chapter,
            target_pages,
            previous,
            ..
        } => crate::runtime_log!(
            "app: storage {label} open request={request_id} book_id={book_id} index={index} chapter={chapter} target={target_pages} closing={}",
            previous.map_or(0, |state| state.book_id)
        ),
        StorageCommand::ExtendSection {
            request_id,
            book_id,
            index,
            chapter,
            target_pages,
            ..
        } => crate::runtime_log!(
            "app: storage {label} extend request={request_id} book_id={book_id} index={index} chapter={chapter} target={target_pages}"
        ),
        StorageCommand::StoreProgress { .. } => {
            crate::runtime_log!("app: storage {label} progress")
        }
        StorageCommand::StoreSettings { .. } => {
            crate::runtime_log!("app: storage {label} settings")
        }
        StorageCommand::StoreFrontlight(_) => {
            crate::runtime_log!("app: storage {label} frontlight")
        }
        StorageCommand::LoadCatalogCache => {
            crate::runtime_log!("app: storage {label} load catalog cache")
        }
        StorageCommand::RefreshCatalog => {
            crate::runtime_log!("app: storage {label} refresh catalog")
        }
        StorageCommand::LoanSyncMemory => {
            crate::runtime_log!("app: storage {label} loan sync memory")
        }
        StorageCommand::StoreWifiCredentials(_) => {
            crate::runtime_log!("app: storage {label} wifi credentials")
        }
        StorageCommand::StoreWifiApHint { .. } => {
            crate::runtime_log!("app: storage {label} wifi ap hint")
        }
        StorageCommand::ForgetWifiCredentials => {
            crate::runtime_log!("app: storage {label} forget wifi credentials")
        }
        StorageCommand::ClearBookCache {
            request_id,
            index,
            browse_epoch,
        } => {
            crate::runtime_log!(
                "app: storage {label} clear cache request={request_id} index={index} browse={browse_epoch}"
            )
        }
        StorageCommand::ReceiveUpload => {
            crate::runtime_log!("app: storage {label} receive upload")
        }
        StorageCommand::LoadChapters {
            request_id,
            book_id,
            index,
            ..
        } => crate::runtime_log!(
            "app: storage {label} load chapters request={request_id} book_id={book_id} index={index}"
        ),
        StorageCommand::JumpChapter {
            request_id,
            book_id,
            index,
            chapter,
            ..
        } => crate::runtime_log!(
            "app: storage {label} jump chapter request={request_id} book_id={book_id} index={index} chapter={chapter}"
        ),
        StorageCommand::ChooseLibraryRow {
            request_id,
            index,
            browse_epoch,
        } => crate::runtime_log!(
            "app: storage {label} choose row request={request_id} index={index} browse={browse_epoch}"
        ),
        StorageCommand::LeaveLibraryFolder {
            request_id,
            browse_epoch,
        } => crate::runtime_log!(
            "app: storage {label} leave folder request={request_id} browse={browse_epoch}"
        ),
        StorageCommand::AdoptTitleIndex { request_id, browse_epoch, .. } => crate::runtime_log!(
            "app: storage {label} adopt title index request={request_id} browse={browse_epoch}"
        ),
        StorageCommand::ShowBookFolder { request_id } => {
            crate::runtime_log!("app: storage {label} show book folder request={request_id}")
        }
    }
}

fn reducer_context() -> ReducerContext {
    ReducerContext::new(catalog::book_count(), catalog::chapter_count())
}

/// A press on the Wireless screen arms `Starting` or `StartingHotspot`; leaving the screen after
/// the radio ran has to reset the device because the loaned memory can
/// never come back.
fn sync_command_for_transition(previous: &ReaderState, next: &ReaderState) -> Option<SyncCommand> {
    if let Some(start) = next.sync_command_since(previous) {
        return Some(start);
    }
    if previous.view == AppView::Wireless && next.view != AppView::Wireless {
        let radio_ran = !matches!(
            previous.sync_status,
            SyncStatus::NotConfigured | SyncStatus::Idle | SyncStatus::ForgetPending
        );
        if radio_ran {
            return Some(SyncCommand::Exit);
        }
    }
    None
}

/// Confirming the pending forget on the Wireless screen deletes the saved
/// credentials from the card. Both states live before any radio work, so
/// the storage path is still whole.
fn forget_command_for_transition(
    previous: &ReaderState,
    next: &ReaderState,
) -> Option<StorageCommand> {
    (previous.sync_status == SyncStatus::ForgetPending
        && next.sync_status == SyncStatus::NotConfigured
        && next.view == AppView::Wireless)
        .then_some(StorageCommand::ForgetWifiCredentials)
}

/// Reserves the next reader request id without publishing it.
///
/// Publishing is a separate step because the id is how the storage task
/// recognises a stale request: bumping the counter for a transition that ends
/// up sending nothing would strand an open already in flight, which would be
/// skipped as stale and never answer with the `Loaded` the app is waiting on.
fn peek_reader_request_id() -> u32 {
    LATEST_READER_REQUEST_ID
        .load(Ordering::Relaxed)
        .wrapping_add(1)
        .max(1)
}

fn commit_reader_request_id(request_id: u32) {
    LATEST_READER_REQUEST_ID.store(request_id, Ordering::Relaxed);
}

/// Publishes the Library move `state` is waiting on, for the storage task to
/// read before a pick's rescan. Called at every fold that can end the wait and
/// before this task next yields: a wait ended but published only at the top
/// of the loop would be invisible past an await in between.
fn publish_library_browse(state: &ReaderState) {
    LIBRARY_BROWSE_REQUEST_ID.store(
        state.library_browse.request_id().unwrap_or(0),
        Ordering::Relaxed,
    );
}

#[cfg(test)]
mod frontlight_progress_tests {
    use super::{
        frontlight_save_command, frontlight_values_changed, ignore_stale_frontlight_restore,
        progress_owed_without_frontlight, suppress_input_during_wake_restore,
    };
    use crate::{Button, InputEvent, LibraryEvent};
    use app_core::{AppView, AutoWarmth, ReaderState, ReducerContext, SavedLight, StorageCommand};
    use embassy_time::Instant;

    #[test]
    fn wake_restore_input_hold_releases_on_position_or_timeout() {
        let mut hold = Some(Instant::from_millis(10_100));
        assert!(suppress_input_during_wake_restore(
            &mut hold,
            true,
            Instant::from_millis(100),
        ));
        assert!(suppress_input_during_wake_restore(
            &mut hold,
            true,
            Instant::from_millis(10_099),
        ));
        assert!(!suppress_input_during_wake_restore(
            &mut hold,
            false,
            Instant::from_millis(101),
        ));
        assert_eq!(hold, None);

        let mut timed_out = Some(Instant::from_millis(10_100));
        assert!(!suppress_input_during_wake_restore(
            &mut timed_out,
            true,
            Instant::from_millis(10_100),
        ));
        assert_eq!(timed_out, None);
        assert!(!suppress_input_during_wake_restore(
            &mut timed_out,
            true,
            Instant::from_millis(10_101),
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_events_cannot_target_a_different_or_overflowed_frame() {
        use super::touch_event_matches_settled_frame as allowed;
        use crate::PublishedFrameMeta;

        let ok = PublishedFrameMeta {
            epoch: 5,
            action_epoch: 5,
            active: true,
            overflowed: false,
            edge_slide_enabled: false,
            rescan_request_id: None,
            ..PublishedFrameMeta::INACTIVE
        };
        assert!(allowed(false, false, false, 5, ok));
        assert!(!allowed(true, false, false, 5, ok));
        assert!(!allowed(false, true, false, 5, ok));
        assert!(!allowed(false, false, false, 4, ok));
        // Rescan progress updates advance `epoch` while keeping `action_epoch` stable.
        assert!(allowed(
            false,
            false,
            false,
            5,
            PublishedFrameMeta {
                epoch: 9,
                action_epoch: 5,
                active: true,
                overflowed: false,
                edge_slide_enabled: false,
                rescan_request_id: Some(1),
                ..PublishedFrameMeta::INACTIVE
            }
        ));
        // A prior Reading render may publish and settle after Chapters starts
        // waiting for storage. Its newly published epoch is still ineligible.
        assert!(!allowed(false, false, true, 5, ok));
        assert!(!allowed(
            false,
            false,
            false,
            5,
            PublishedFrameMeta {
                active: false,
                ..ok
            }
        ));
        assert!(!allowed(
            false,
            false,
            false,
            5,
            PublishedFrameMeta {
                overflowed: true,
                ..ok
            }
        ));
    }

    /// A page-turn tap is taken during a render like a page-turn press. The
    /// hub, and a tap from any frame but the reading page still published,
    /// wait for a settled frame.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn page_turn_taps_ride_a_render_and_other_touches_wait() {
        use super::{page_turn_tap_rides_render as rides, touch_event_matches_settled_frame};
        use app_core::touch::UiAction;
        use app_core::{ReadingOverlay, UiInputModel};

        let mut reading = ReaderState::boot();
        reading.input_model = UiInputModel::TouchFirst;
        reading.view = AppView::Reading;
        let page = crate::PublishedFrameMeta {
            epoch: 7,
            action_epoch: 7,
            active: true,
            reading_page: true,
            ..crate::PublishedFrameMeta::INACTIVE
        };
        // Mid-render, the settled rule refuses everything.
        assert!(!touch_event_matches_settled_frame(
            true, false, false, 7, page
        ));
        for turn in [UiAction::PagePrev, UiAction::PageNext] {
            assert!(rides(&reading, turn, false, 7, page));
            // A tap from an earlier frame, or one retired since.
            assert!(!rides(&reading, turn, false, 6, page));
            assert!(!rides(
                &reading,
                turn,
                false,
                7,
                crate::PublishedFrameMeta {
                    active: false,
                    reading_page: false,
                    ..page
                }
            ));
            // The published frame is not a bare reading page.
            assert!(!rides(
                &reading,
                turn,
                false,
                7,
                crate::PublishedFrameMeta {
                    reading_page: false,
                    ..page
                }
            ));
            assert!(!rides(
                &reading,
                turn,
                false,
                7,
                crate::PublishedFrameMeta {
                    overflowed: true,
                    ..page
                }
            ));
            // The app has already left the bare page.
            let mut hub = reading;
            hub.reading_overlay = ReadingOverlay::TouchHub;
            assert!(!rides(&hub, turn, false, 7, page));
            let mut home = reading;
            home.view = AppView::Home;
            assert!(!rides(&home, turn, false, 7, page));
            // Contents is waiting for its list.
            assert!(!rides(&reading, turn, true, 7, page));
        }
        for other in [
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
            UiAction::ChapterNext,
            UiAction::Home,
            UiAction::Back,
        ] {
            assert!(!rides(&reading, other, false, 7, page));
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn completed_rescan_back_survives_queued_battery_repaint() {
        use super::{rescan_back_matches_current_frame, touch_event_matches_settled_frame};
        use app_core::{touch::UiAction, LibraryBrowse};

        let mut state = ReaderState::boot();
        state.view = AppView::Library;
        state.library_browse = LibraryBrowse::Choosing {
            index: 0,
            request_id: 1,
            browse_epoch: 0,
            rescanning: true,
        };
        let meta = crate::PublishedFrameMeta {
            epoch: 9,
            action_epoch: 5,
            active: true,
            overflowed: false,
            edge_slide_enabled: false,
            rescan_request_id: Some(1),
            ..crate::PublishedFrameMeta::INACTIVE
        };
        let back = UiAction::LegacyButton(Button::Back);

        assert!(!touch_event_matches_settled_frame(
            true, false, false, 5, meta
        ));
        assert!(rescan_back_matches_current_frame(
            &state, false, back, 5, meta
        ));
        assert!(!rescan_back_matches_current_frame(
            &state, false, back, 4, meta
        ));
        assert!(!rescan_back_matches_current_frame(
            &state, true, back, 5, meta
        ));

        // The rescan notification may be delayed behind input or dropped.
        // The published request identity, not the advisory flag, proves Back
        // still targets the outstanding pick.
        state.library_browse = LibraryBrowse::Choosing {
            index: 0,
            request_id: 1,
            browse_epoch: 0,
            rescanning: false,
        };
        assert!(rescan_back_matches_current_frame(
            &state, false, back, 5, meta
        ));
        let stale_pick = crate::PublishedFrameMeta {
            rescan_request_id: Some(2),
            ..meta
        };
        assert!(!rescan_back_matches_current_frame(
            &state, false, back, 5, stale_pick
        ));
        assert!(!rescan_back_matches_current_frame(
            &state,
            false,
            UiAction::LegacyButton(Button::Confirm),
            5,
            meta
        ));
        for invalid in [
            crate::PublishedFrameMeta {
                active: false,
                ..meta
            },
            crate::PublishedFrameMeta {
                overflowed: true,
                ..meta
            },
            crate::PublishedFrameMeta {
                rescan_request_id: None,
                ..meta
            },
        ] {
            assert!(!rescan_back_matches_current_frame(
                &state, false, back, 5, invalid
            ));
        }
        let canceled = state.apply_input(
            ReducerContext::new(1, 3),
            InputEvent::Touch {
                action: back,
                frame_epoch: 5,
            },
        );
        assert_eq!(canceled.view, AppView::Home);
        assert!(!rescan_back_matches_current_frame(
            &canceled, false, back, 5, meta
        ));
        state.library_browse = LibraryBrowse::Idle;
        assert!(!rescan_back_matches_current_frame(
            &state, false, back, 5, meta
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn post_open_confirm_block_covers_touch_center_tap() {
        let mut block = Some(Instant::now() + embassy_time::Duration::from_millis(500));
        assert!(super::should_block_post_open_confirm(
            InputEvent::Touch {
                action: app_core::touch::UiAction::LegacyButton(Button::Confirm),
                frame_epoch: 1,
            },
            &mut block,
        ));
        assert!(!super::should_block_post_open_confirm(
            InputEvent::Touch {
                action: app_core::touch::UiAction::LegacyButton(Button::Next),
                frame_epoch: 1,
            },
            &mut block,
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn chapter_touch_fence_correlates_request_ids_across_all_outcomes() {
        use super::{
            library_event_affects_view, open_dispatch_for_chapters,
            touch_event_matches_settled_frame, ChapterTouchFence,
        };
        use crate::PublishedFrameMeta;
        use app_core::{
            ReaderSource, StorageDispatch, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let ctx = ReducerContext::new(1, 3);
        let book_id = ReaderSource::sd(0).book_id();
        let meta = PublishedFrameMeta {
            epoch: 5,
            action_epoch: 5,
            active: true,
            overflowed: false,
            edge_slide_enabled: false,
            rescan_request_id: None,
            ..PublishedFrameMeta::INACTIVE
        };
        let load_cmd = StorageCommand::LoadChapters {
            request_id: 10,
            book_id,
            index: 0,
            catalog_epoch: None,
        };

        // Sent arm: fence active until matching ChaptersLoaded schedules render.
        let sent = open_dispatch_for_chapters(&load_cmd, 10, StorageDispatch::Sent);
        assert!(sent.awaiting_chapter_list);
        assert_eq!(sent.pending_chapters_request, Some(10));

        let mut fence = ChapterTouchFence::default();
        fence.on_transition(AppView::Chapters, sent.pending_chapters_request);
        assert!(fence.is_active());
        assert!(!touch_event_matches_settled_frame(
            false,
            false,
            fence.is_active(),
            5,
            meta
        ));

        // 1. Older same-book Loaded does NOT clear the chapter fence even if it repaints.
        let prior_loaded = LibraryEvent::Loaded {
            book_id,
            pages: 20,
            complete: true,
            chapters: 4,
            current_chapter: 1,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: true,
            request_tag: 0,
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        let mut chapters_state = ReaderState::boot();
        chapters_state.book_id = book_id;
        chapters_state.view = AppView::Chapters;
        let folded = chapters_state.apply_library_event(ctx, prior_loaded);
        assert!(library_event_affects_view(
            &chapters_state,
            &folded,
            &prior_loaded
        ));
        fence.on_library_event(folded.view, folded.book_id, &prior_loaded, true);
        assert!(fence.is_active());
        // 2. Even if an older render settles, touch stays blocked while fenced.
        assert!(!touch_event_matches_settled_frame(
            false,
            false,
            fence.is_active(),
            5,
            meta
        ));

        // 3. Matching ChaptersLoaded arriving during `rendering = true` transfers fence to render lock.
        let matching_chapters = LibraryEvent::ChaptersLoaded {
            request_id: 10,
            book_id,
            pages: 20,
            complete: true,
            chapters: 4,
            current_chapter: 1,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            layout_stamp: None,
        };
        let folded = folded.apply_library_event(ctx, matching_chapters);
        assert!(library_event_affects_view(
            &chapters_state,
            &folded,
            &matching_chapters
        ));
        fence.on_library_event(folded.view, folded.book_id, &matching_chapters, true);
        assert!(!fence.is_active());
        // Caller transfers protection to `render_pending = true` while `rendering = true`.
        assert!(!touch_event_matches_settled_frame(
            true,
            true,
            fence.is_active(),
            5,
            meta
        ));

        // 4. Stale ChaptersLoaded (req 10) after re-entering Chapters with req 20 leaves req 20 fenced.
        fence.on_transition(AppView::Reading, None);
        let reenter = open_dispatch_for_chapters(&load_cmd, 20, StorageDispatch::Sent);
        fence.on_transition(AppView::Chapters, reenter.pending_chapters_request);
        fence.on_library_event(AppView::Chapters, book_id, &matching_chapters, true);
        assert!(fence.is_active());
        assert_eq!(
            fence,
            ChapterTouchFence {
                pending_request: Some(20)
            }
        );

        // 5. Leaving Chapters before completion abandons the fence cleanly.
        fence.on_transition(AppView::Reading, None);
        assert!(!fence.is_active());
        assert!(touch_event_matches_settled_frame(
            false,
            false,
            fence.is_active(),
            5,
            meta
        ));

        // 6. Parked LoadChapters still holds touch fence even though it does not defer rendering.
        let parked = open_dispatch_for_chapters(&load_cmd, 30, StorageDispatch::Parked);
        assert!(!parked.awaiting_chapter_list);
        assert_eq!(parked.pending_chapters_request, Some(30));
        fence.on_transition(AppView::Chapters, parked.pending_chapters_request);
        assert!(fence.is_active());
        assert!(!touch_event_matches_settled_frame(
            false,
            false,
            fence.is_active(),
            5,
            meta
        ));

        // 7. Rejected LoadChapters does not arm any permanent fence.
        let mut rejected_fence = ChapterTouchFence::default();
        let rejected = open_dispatch_for_chapters(&load_cmd, 40, StorageDispatch::Rejected);
        assert!(!rejected.awaiting_chapter_list);
        assert_eq!(rejected.pending_chapters_request, None);
        rejected_fence.on_transition(AppView::Chapters, rejected.pending_chapters_request);
        assert!(!rejected_fence.is_active());
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_physical_page_keys_wait_for_matching_chapter_list() {
        use super::ChapterTouchFence;
        use app_core::{ReaderSource, UiInputModel, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS};

        let mut state = ReaderState::boot();
        state.input_model = UiInputModel::TouchFirst;
        state.view = AppView::Chapters;
        state.book_id = ReaderSource::sd(0).book_id();
        let mut fence = ChapterTouchFence::default();
        fence.on_transition(AppView::Chapters, Some(20));
        for button in [Button::PageNext, Button::PagePrevious] {
            assert!(fence.blocks_physical_page_input(&state, InputEvent::button(button)));
        }
        assert!(!fence.blocks_physical_page_input(&state, InputEvent::home_tap(75)));
        assert!(!fence.blocks_physical_page_input(&state, InputEvent::button(Button::Power)));

        let stale = LibraryEvent::ChaptersLoaded {
            request_id: 19,
            book_id: state.book_id,
            pages: 100,
            complete: true,
            chapters: 20,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            layout_stamp: None,
        };
        assert!(fence.ignore_stale_chapters_loaded(state.view, state.book_id, &stale));
        assert!(fence.blocks_physical_page_input(&state, InputEvent::button(Button::PageNext)));

        let matching = LibraryEvent::ChaptersLoaded {
            request_id: 20,
            book_id: state.book_id,
            pages: 100,
            complete: true,
            chapters: 20,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            layout_stamp: None,
        };
        assert!(!fence.ignore_stale_chapters_loaded(state.view, state.book_id, &matching));
        fence.on_library_event(state.view, state.book_id, &matching, true);
        assert!(!fence.blocks_physical_page_input(&state, InputEvent::button(Button::PageNext)));

        // Leaving Chapters cancels the fence, and BezelKeys remains unchanged.
        fence.on_transition(AppView::Chapters, Some(21));
        state.input_model = UiInputModel::BezelKeys;
        assert!(!fence.blocks_physical_page_input(&state, InputEvent::button(Button::PageNext)));
        state.input_model = UiInputModel::TouchFirst;
        fence.on_transition(AppView::Reading, None);
        assert!(!fence.is_active());
        assert!(!fence.blocks_physical_page_input(&state, InputEvent::button(Button::PageNext)));
    }

    #[test]
    fn stale_chapters_loaded_is_ignored_before_fold_and_repaint() {
        use super::{fold_library_event, open_dispatch_for_chapters, ChapterTouchFence};
        use app_core::{
            ReaderSource, StorageDispatch, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let ctx = ReducerContext::new(1, 3);
        let book_id = ReaderSource::sd(0).book_id();
        let other_book_id = ReaderSource::sd(1).book_id();
        let load_cmd = StorageCommand::LoadChapters {
            request_id: 20,
            book_id,
            index: 0,
            catalog_epoch: None,
        };

        let mut chapters_state = ReaderState::boot();
        chapters_state.book_id = book_id;
        chapters_state.view = AppView::Chapters;
        chapters_state.sd_chapter_count = 7;

        let mut fence = ChapterTouchFence::default();
        let dispatch = open_dispatch_for_chapters(&load_cmd, 20, StorageDispatch::Sent);
        fence.on_transition(AppView::Chapters, dispatch.pending_chapters_request);

        // 1. Stale ChaptersLoaded (older request_id) is ignored before folding or repainting.
        let stale_req = LibraryEvent::ChaptersLoaded {
            request_id: 10,
            book_id,
            pages: 10,
            complete: true,
            chapters: 2,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            layout_stamp: None,
        };
        assert!(fence.ignore_stale_chapters_loaded(
            chapters_state.view,
            chapters_state.book_id,
            &stale_req
        ));
        assert_eq!(
            fence,
            ChapterTouchFence {
                pending_request: Some(20)
            }
        );

        // 2. Wrong book_id ChaptersLoaded is ignored even if request_id matches.
        let wrong_book = LibraryEvent::ChaptersLoaded {
            request_id: 20,
            book_id: other_book_id,
            pages: 10,
            complete: true,
            chapters: 2,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            layout_stamp: None,
        };
        assert!(fence.ignore_stale_chapters_loaded(
            chapters_state.view,
            chapters_state.book_id,
            &wrong_book
        ));

        // 3. Ordinary Loaded is NOT blocked by the stale-chapters filter.
        let regular_loaded = LibraryEvent::Loaded {
            book_id,
            pages: 20,
            complete: true,
            chapters: 7,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        assert!(!fence.ignore_stale_chapters_loaded(
            chapters_state.view,
            chapters_state.book_id,
            &regular_loaded
        ));

        // 4. Matching ChaptersLoaded passes filter, folds chapter metadata, repaints, and clears fence.
        let matching = LibraryEvent::ChaptersLoaded {
            request_id: 20,
            book_id,
            pages: 30,
            complete: true,
            chapters: 12,
            current_chapter: 3,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            layout_stamp: None,
        };
        assert!(!fence.ignore_stale_chapters_loaded(
            chapters_state.view,
            chapters_state.book_id,
            &matching
        ));
        let mut opening_book = None;
        let mut opening_request_tag = None;
        let mut open_hold_kind = None;
        let mut open_rollback = None;
        let should_render = fold_library_event(
            ctx,
            &mut chapters_state,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &matching,
        );
        assert!(should_render);
        assert_eq!(chapters_state.sd_chapter_count, 12);
        fence.on_library_event(
            chapters_state.view,
            chapters_state.book_id,
            &matching,
            should_render,
        );
        assert_eq!(
            fence,
            ChapterTouchFence {
                pending_request: None
            }
        );

        // 5. After leaving Chapters, even the previously issued request_id is ignored.
        fence.on_transition(AppView::Chapters, Some(30));
        fence.on_transition(AppView::Reading, None);
        let abandoned = LibraryEvent::ChaptersLoaded {
            request_id: 30,
            book_id,
            pages: 30,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            layout_stamp: None,
        };
        assert!(fence.ignore_stale_chapters_loaded(AppView::Reading, book_id, &abandoned));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn fold_library_event_preserves_hold_on_stale_loaded_and_clears_origin_on_catalog_mismatch() {
        use super::fold_library_event;
        use app_core::{
            loaded_request_tag, InputEvent, ReaderSource, ReturnOrigin, UiInputModel,
            MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let ctx = ReducerContext::new(1, 3);
        let mut before = ReaderState::boot();
        before.book_id = ReaderSource::sd(0).book_id();
        before.view = AppView::Reading;
        before.input_model = UiInputModel::TouchFirst;
        before.catalog_epoch = 4;
        before.active_book_epoch = Some(4);
        before.stamp_page_layout();

        let in_lib = before.apply_input(
            ctx,
            InputEvent::Touch {
                action: app_core::touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        assert_eq!(in_lib.library_return_origin, ReturnOrigin::Reading);

        let mut after_back = in_lib.apply_input(
            ctx,
            InputEvent::Touch {
                action: app_core::touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        let mut opening_book = Some(in_lib.book_id);
        let mut opening_request_tag = Some(loaded_request_tag(50));
        let mut open_hold_kind = Some(app_core::OpenHoldKind::OpenBook);
        let mut open_rollback = Some(in_lib.open_rollback());

        // Stale Loaded from an earlier extend does not clear the open hold or rollback.
        let stale_extend = LibraryEvent::Loaded {
            book_id: in_lib.book_id,
            pages: 40,
            complete: true,
            chapters: 2,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: loaded_request_tag(49),
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        assert!(!fold_library_event(
            ctx,
            &mut after_back,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &stale_extend,
        ));
        assert_eq!(opening_book, Some(in_lib.book_id));
        assert!(open_rollback.is_some());

        // A stale unreadable extend must not consume the same-book open hold.
        let stale_unreadable = LibraryEvent::BookOpenUnreadable {
            book_id: in_lib.book_id,
            request_tag: loaded_request_tag(49),
        };
        assert!(!fold_library_event(
            ctx,
            &mut after_back,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &stale_unreadable,
        ));
        assert_eq!(opening_book, Some(in_lib.book_id));
        assert_eq!(opening_request_tag, Some(loaded_request_tag(50)));
        assert!(open_rollback.is_some());
        assert!(!after_back.book_unreadable());

        let stale_refusal = LibraryEvent::BookOpenFailed {
            book_id: in_lib.book_id,
            catalog_mismatch: true,
            catalog_epoch: Some(in_lib.catalog_epoch.wrapping_add(1)),
            request_tag: loaded_request_tag(49),
        };
        assert!(!fold_library_event(
            ctx,
            &mut after_back,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &stale_refusal,
        ));
        assert_eq!(opening_book, Some(in_lib.book_id));
        assert!(open_rollback.is_some());

        // Catalog-mismatch refusal rolls back to Library and clears ReturnOrigin::Reading.
        let failed = LibraryEvent::BookOpenFailed {
            book_id: in_lib.book_id,
            catalog_mismatch: true,
            catalog_epoch: Some(in_lib.catalog_epoch.wrapping_add(1)),
            request_tag: loaded_request_tag(50),
        };
        assert!(fold_library_event(
            ctx,
            &mut after_back,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &failed,
        ));
        assert_eq!(opening_book, None);
        assert_eq!(opening_request_tag, None);
        assert!(open_rollback.is_none());
        assert_eq!(after_back.view, AppView::Library);
        assert_eq!(after_back.library_return_origin, ReturnOrigin::Home);
    }

    #[test]
    fn settings_light_edit_never_writes_a_speculative_saved_position() {
        let ctx = ReducerContext::new(1, 3);
        let mut before = ReaderState::boot().with_frontlight_available(true);
        before.view = AppView::Settings;
        before.selection = 10;
        // Simulate a reader awaiting saved-state restoration. A light edit
        // must not write this temporary book/page into STATEA/B.
        before.book_id = 1;
        before.page = 0;
        let after = before.apply_input(
            ctx,
            InputEvent::Sample {
                button: Some(Button::Confirm),
                battery_percent: 100,
            },
        );
        assert!(frontlight_values_changed(&before, &after));
        assert_eq!(
            frontlight_save_command(&after),
            Some(StorageCommand::StoreFrontlight(after.saved_light()))
        );
        assert!(!progress_owed_without_frontlight(&before, &after, None));

        // Changing the warmth row is also light-only, but an actual page
        // change must still be saved even with a simultaneous light edit.
        let mut warmth_before = before;
        warmth_before.selection = 11;
        let warmth_after = warmth_before.apply_input(
            ctx,
            InputEvent::Sample {
                button: Some(Button::Confirm),
                battery_percent: 100,
            },
        );
        assert!(frontlight_values_changed(&warmth_before, &warmth_after));
        assert!(!progress_owed_without_frontlight(
            &warmth_before,
            &warmth_after,
            None,
        ));
        let mut moved = after;
        moved.page = 12;
        assert!(progress_owed_without_frontlight(&before, &moved, None));
    }

    #[test]
    fn user_light_change_outlives_delayed_boot_frontlight_restore() {
        let ctx = ReducerContext::new(1, 3);
        let before = ReaderState::boot().with_frontlight_available(true);
        let toggled = before.apply_input(
            ctx,
            InputEvent::ToggleFrontlight {
                battery_percent: 100,
            },
        );
        let stale = LibraryEvent::FrontlightRestored(SavedLight {
            brightness: 75,
            warmth: 50,
            auto_warmth: AutoWarmth::OFF,
        });
        assert!(!ignore_stale_frontlight_restore(false, &stale));
        assert!(ignore_stale_frontlight_restore(true, &stale));
        assert_ne!(
            toggled
                .apply_library_event(ctx, stale)
                .frontlight_brightness,
            toggled.frontlight_brightness
        );
        // Ignoring only the frontlight response must not discard normal
        // boot catalog and book restoration events.
        assert!(!ignore_stale_frontlight_restore(
            true,
            &LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 1,
            },
        ));
        // A restored light value alone must not create a progress write.
        let restored = before.apply_library_event(ctx, stale);
        assert!(!progress_owed_without_frontlight(&before, &restored, None,));
    }

    /// A Settings light step holds its repaint so a run of taps costs one
    /// refresh. Nothing else may be held back with it.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn settings_light_step_holds_its_repaint_and_nothing_else() {
        use super::{step_defers_repaint, step_repaint_due};
        use app_core::touch::UiAction;
        use app_core::{SettingKey, SettingValue, UiInputModel};

        let ctx = ReducerContext::new(1, 3);
        let touch = |action| InputEvent::Touch {
            action,
            frame_epoch: 1,
        };
        let raise = touch(UiAction::StepFrontlight {
            warmth: false,
            up: true,
        });
        let mut settings = ReaderState::boot().with_frontlight_available(true);
        settings.input_model = UiInputModel::TouchFirst;
        settings.view = AppView::Settings;

        let stepped = settings.apply_input(ctx, raise);
        assert_ne!(
            stepped.frontlight_brightness,
            settings.frontlight_brightness
        );
        assert!(step_defers_repaint(raise, &settings, &stepped, false));
        // The step went out with a storage write, so the general rule would
        // have refreshed for it.
        assert!(app_core::touch_first_input_owes_render(
            &settings, &stepped, true, true
        ));

        // A frame already in flight repaints the label itself.
        assert!(!step_defers_repaint(raise, &settings, &stepped, true));
        // A step at the end of the range changed nothing and owes nothing.
        let top = settings.set_frontlight(100, 0);
        assert_eq!(top.apply_input(ctx, raise), top);
        assert!(!step_defers_repaint(raise, &top, &top, false));

        // Any other setting is drawn at once, light rows included.
        let images = touch(UiAction::SetSetting {
            key: SettingKey::ImageMode,
            value: SettingValue::ImageMode(app_core::ImageMode::Suppress),
        });
        let suppressed = settings.apply_input(ctx, images);
        assert_ne!(suppressed, settings);
        assert!(!step_defers_repaint(images, &settings, &suppressed, false));
        // So is a step that arrives with any other visible change.
        let mut moved = stepped;
        moved.touch_viewport_start += 1;
        assert!(!step_defers_repaint(raise, &settings, &moved, false));
        // The Home shortcut toggles the light outside Settings rows.
        let toggle = InputEvent::ToggleFrontlight {
            battery_percent: 100,
        };
        let toggled = settings.apply_input(ctx, toggle);
        assert!(!step_defers_repaint(toggle, &settings, &toggled, false));

        // The window ends: repaint on a settled Settings frame only.
        assert!(step_repaint_due(&stepped, false));
        assert!(!step_repaint_due(&stepped, true));
        let mut left = stepped;
        left.view = AppView::Home;
        assert!(!step_repaint_due(&left, false));
    }

    /// The hub's light rows hold a step's repaint as Settings does, and a
    /// light slide is taken only from the surface that offers it.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn the_hub_holds_a_light_step_and_takes_only_its_own_slides() {
        use super::{edge_slide_frame_eligible, step_defers_repaint, step_repaint_due};
        use app_core::touch::{EdgeSide, TouchModal, UiAction};
        use app_core::{ReadingOverlay, UiInputModel};

        let ctx = ReducerContext::new(1, 3);
        let raise = InputEvent::Touch {
            action: UiAction::StepFrontlight {
                warmth: false,
                up: true,
            },
            frame_epoch: 7,
        };
        let mut hub = ReaderState::boot()
            .with_frontlight_available(true)
            .set_frontlight(50, 50);
        hub.input_model = UiInputModel::TouchFirst;
        hub.view = AppView::Reading;
        hub.reading_overlay = ReadingOverlay::TouchHub;

        let stepped = hub.apply_input(ctx, raise);
        assert_eq!(
            stepped.frontlight_brightness,
            50 + app_core::LIGHT_BUTTON_STEP
        );
        assert!(step_defers_repaint(raise, &hub, &stepped, false));
        assert!(!step_defers_repaint(raise, &hub, &stepped, true));
        assert!(step_repaint_due(&stepped, false));
        assert!(!step_repaint_due(&stepped, true));
        // The hub closed before the window ended, and its close drew the page.
        let mut closed = stepped;
        closed.reading_overlay = ReadingOverlay::None;
        assert!(!step_repaint_due(&closed, false));

        let hub_frame = crate::PublishedFrameMeta {
            epoch: 7,
            action_epoch: 7,
            active: true,
            modal: TouchModal::ReadingSheet,
            ..crate::PublishedFrameMeta::INACTIVE
        };
        let page_frame = crate::PublishedFrameMeta {
            modal: TouchModal::None,
            edge_slide_enabled: true,
            reading_page: true,
            ..hub_frame
        };
        let eligible = |state: &ReaderState, meta, rendering, epoch, side| {
            edge_slide_frame_eligible(
                state, meta, rendering, false, false, None, false, false, epoch, side, false,
            )
        };
        for track in [EdgeSide::BrightnessTrack, EdgeSide::WarmthTrack] {
            assert!(eligible(&hub, hub_frame, false, 7, track));
            // A drag already in progress keeps going through its own
            // repaints, and still ends when the frame under it is retired.
            let dragging = |meta, rendering, pending, epoch| {
                edge_slide_frame_eligible(
                    &hub, meta, rendering, pending, false, None, false, false, epoch, track, true,
                )
            };
            assert!(dragging(hub_frame, true, false, 7));
            assert!(dragging(hub_frame, true, true, 7));
            assert!(!dragging(hub_frame, true, false, 6));
            assert!(!dragging(page_frame, true, false, 7));
            // A new drag may begin while the display repaints the rows.
            let repainting = crate::PublishedFrameMeta {
                light_repaint: true,
                ..hub_frame
            };
            assert!(eligible(&hub, repainting, true, 7, track));
            assert!(!eligible(&hub, repainting, true, 6, track));
            // A refresh in flight, an older frame, a frame with no hub, a
            // frame that overflowed and a closed hub each refuse the slide.
            assert!(!eligible(&hub, hub_frame, true, 7, track));
            assert!(!eligible(&hub, hub_frame, false, 6, track));
            assert!(!eligible(&hub, page_frame, false, 7, track));
            let overflowed = crate::PublishedFrameMeta {
                overflowed: true,
                ..hub_frame
            };
            assert!(!eligible(&hub, overflowed, false, 7, track));
            assert!(!eligible(&closed, hub_frame, false, 7, track));
        }
        // The page edges stay with the bare page.
        assert!(eligible(&closed, page_frame, false, 7, EdgeSide::Left));
        assert!(!eligible(&hub, hub_frame, false, 7, EdgeSide::Left));
        assert!(!eligible(&hub, page_frame, false, 7, EdgeSide::Right));
    }

    #[test]
    fn frontlight_saves_never_include_speculative_or_boot_reader_state() {
        let unavailable = ReaderState::boot();
        assert_eq!(frontlight_save_command(&unavailable), None);
        let mut state = unavailable.with_frontlight_available(true);
        state.book_id = 1; // Not an SD title; boot restore has not yet landed.
        state = state.set_frontlight(55, 25);
        assert_eq!(
            frontlight_save_command(&state),
            Some(StorageCommand::StoreFrontlight(SavedLight {
                brightness: 55,
                warmth: 25,
                auto_warmth: AutoWarmth::OFF
            }))
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_rescan_back_render_suppression_and_confirm_block() {
        use super::{
            rescan_back_matches_current_frame, should_block_post_open_confirm,
            touch_first_input_owes_render,
        };
        use app_core::{touch::UiAction, LibraryBrowse, UiInputModel};

        let ctx = ReducerContext::new(1, 3);
        let mut state = ReaderState::boot();
        state.input_model = UiInputModel::TouchFirst;
        state.view = AppView::Library;
        state.library_browse = LibraryBrowse::Choosing {
            index: 0,
            request_id: 7,
            browse_epoch: 1,
            rescanning: true,
        };
        let meta = crate::PublishedFrameMeta {
            epoch: 3,
            action_epoch: 2,
            active: true,
            overflowed: false,
            edge_slide_enabled: false,
            rescan_request_id: Some(7),
            ..crate::PublishedFrameMeta::INACTIVE
        };
        assert!(rescan_back_matches_current_frame(
            &state,
            false,
            UiAction::Back,
            2,
            meta,
        ));

        // No-op HomeTap on Home suppresses redundant EPD render in TouchFirst mode
        // while a valid settled frame is on the glass.
        let mut home = ReaderState::boot();
        home.input_model = UiInputModel::TouchFirst;
        let same = home.apply_input(ctx, InputEvent::home_tap(home.battery_percent));
        assert!(!touch_first_input_owes_render(&home, &same, false, true));
        // If the published touch frame is missing/overflowed, even a no-op must repaint.
        assert!(touch_first_input_owes_render(&home, &same, false, false));
        // Real navigation owes render, and BezelKeys always renders.
        let lib = home.apply_input(
            ctx,
            InputEvent::Touch {
                action: UiAction::OpenView(AppView::Library),
                frame_epoch: 1,
            },
        );
        assert!(touch_first_input_owes_render(&home, &lib, false, true));

        // Post-open confirm block ignores HomeTap and UiAction::Back.
        let mut block = Some(Instant::now() + embassy_time::Duration::from_millis(500));
        assert!(!should_block_post_open_confirm(
            InputEvent::home_tap(77),
            &mut block
        ));
        assert!(!should_block_post_open_confirm(
            InputEvent::Touch {
                action: UiAction::Back,
                frame_epoch: 1,
            },
            &mut block
        ));
    }

    #[test]
    fn fold_library_event_ignores_mismatched_book_open_failed() {
        let ctx = ReducerContext::new(1, 3);
        let original_id = app_core::ReaderSource::sd(0).book_id();
        let active_id = app_core::ReaderSource::sd(1).book_id();
        let stale_id = app_core::ReaderSource::sd(2).book_id();

        let mut origin = ReaderState::boot();
        origin.view = AppView::Reading;
        origin.book_id = original_id;
        origin.page = 40;
        let rollback = origin.open_rollback();

        let mut state = origin;
        state.book_id = active_id;
        state.page = 0;
        let mut opening_book = Some(active_id);
        let mut opening_request_tag = Some(7);
        let mut open_hold_kind = Some(app_core::OpenHoldKind::OpenBook);
        let mut open_rollback = Some(rollback);

        // A stale BookOpenFailed for another book_id must not consume
        // active_id's hold, rollback, or schedule a repaint.
        let stale = crate::LibraryEvent::BookOpenFailed {
            book_id: stale_id,
            catalog_mismatch: true,
            catalog_epoch: Some(9),
            request_tag: 7,
        };
        assert!(!super::fold_library_event(
            ctx,
            &mut state,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &stale,
        ));
        assert_eq!(opening_book, Some(active_id));
        assert_eq!(opening_request_tag, Some(7));
        assert!(open_rollback.is_some());
        assert_eq!(state.book_id, active_id);

        // Matching BookOpenFailed clears the hold and restores the rollback.
        let matched = crate::LibraryEvent::BookOpenFailed {
            book_id: active_id,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: 7,
        };
        assert!(super::fold_library_event(
            ctx,
            &mut state,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &matched,
        ));
        assert_eq!(opening_book, None);
        assert_eq!(opening_request_tag, None);
        assert!(open_rollback.is_none());
        assert_eq!(state.book_id, original_id);
        assert_eq!(state.page, 40);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn fold_library_event_invalidates_stale_reading_session_on_scanned_and_catalog_mismatch() {
        use app_core::{ReaderSource, ReturnOrigin, UiInputModel};

        let ctx = ReducerContext::new(1, 3);
        let book_id = ReaderSource::sd(1).book_id();

        let restored = ReaderState::boot().apply_library_event(
            ctx,
            crate::LibraryEvent::Restored {
                book_id,
                catalog_epoch: 4,
                chapter: 1,
                page: 10,
                page_count: 100,
                reading_orientation: 0,
                refresh_policy: 0,
                font_size: 1,
                line_spacing: 1,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        let mut reading_state = restored;
        reading_state.input_model = UiInputModel::TouchFirst;
        reading_state.view = AppView::Reading;
        reading_state.library_count = 6;

        // 1. Scanned advancing catalog_epoch while in TouchFirst Reading exits to
        // Library, clears active_book_epoch, and requests a repaint.
        let mut after_scan = reading_state;
        let mut opening_book = None;
        let mut opening_request_tag = None;
        let mut open_hold_kind = None;
        let mut open_rollback = None;
        assert!(super::fold_library_event(
            ctx,
            &mut after_scan,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &crate::LibraryEvent::Scanned {
                count: 6,
                catalog_epoch: 5,
            },
        ));
        assert_eq!(after_scan.view, AppView::Library);
        assert_eq!(after_scan.active_book_epoch, None);
        assert_eq!(after_scan.library_return_origin, ReturnOrigin::Home);

        // 2. A catalog_mismatch refusal on a fenced non-OpenBook command (e.g.
        // ExtendSection / LoadChapters / JumpChapter with opening_book == None)
        // invalidates Reading/Chapters into Library, updates catalog_epoch, and
        // allows a subsequent fresh Library RowIsBook selection to succeed.
        let mut stale_reading = reading_state;
        assert!(super::fold_library_event(
            ctx,
            &mut stale_reading,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &crate::LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: true,
                catalog_epoch: Some(7),
                request_tag: 0,
            },
        ));
        assert_eq!(stale_reading.view, AppView::Library);
        assert_eq!(stale_reading.active_book_epoch, None);
        assert_eq!(stale_reading.catalog_epoch, 7);

        stale_reading = stale_reading.apply_input(
            ctx,
            app_core::InputEvent::Touch {
                action: app_core::touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
                frame_epoch: 0,
            },
        );
        let request_id = stale_reading
            .library_browse
            .request_id()
            .expect("tapping Library row starts a RowIsBook request");
        assert!(super::fold_library_event(
            ctx,
            &mut stale_reading,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &crate::LibraryEvent::RowIsBook {
                request_id,
                index: 2,
                catalog_epoch: 7,
            },
        ));
        assert_eq!(stale_reading.view, AppView::Reading);
        assert_eq!(stale_reading.active_book_epoch, Some(7));

        // 3. A catalog_mismatch refusal on a Home -> Continue OpenBook clears
        // active_book_epoch and syncs catalog_epoch even after rolling back to
        // Home, so retrying Continue diverts to Library.
        let mut home_origin = reading_state;
        home_origin.view = AppView::Home;
        let mut continuing = home_origin;
        continuing.view = AppView::Reading;
        let mut opening_book = Some(book_id);
        let mut opening_request_tag = Some(app_core::loaded_request_tag(21));
        let mut open_hold_kind = Some(app_core::OpenHoldKind::OpenBook);
        let mut open_rollback = Some(home_origin.open_rollback());
        assert!(super::fold_library_event(
            ctx,
            &mut continuing,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &crate::LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: true,
                catalog_epoch: Some(8),
                request_tag: app_core::loaded_request_tag(21),
            },
        ));
        assert_eq!(continuing.view, AppView::Home);
        assert_eq!(continuing.active_book_epoch, None);
        assert_eq!(continuing.catalog_epoch, 8);

        // A non-mismatch refusal after Scanned must not resurrect the old
        // reading session from its rollback snapshot.
        let mut pending = reading_state;
        pending.catalog_epoch = 9;
        let mut opening_book = Some(book_id);
        let mut opening_request_tag = Some(app_core::loaded_request_tag(22));
        let mut open_hold_kind = Some(app_core::OpenHoldKind::OpenBook);
        let mut open_rollback = Some(reading_state.open_rollback());
        assert!(super::fold_library_event(
            ctx,
            &mut pending,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &crate::LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: false,
                catalog_epoch: None,
                request_tag: app_core::loaded_request_tag(22),
            },
        ));
        assert_eq!(pending.view, AppView::Library);
        assert_eq!(pending.catalog_epoch, 9);
        assert_eq!(pending.active_book_epoch, None);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_wireless_done_from_credentials_saved_requests_sync_exit() {
        let mut state = ReaderState::boot().with_input_model(app_core::UiInputModel::TouchFirst);
        state.view = AppView::Wireless;
        state.sync_status = crate::SyncStatus::CredentialsSaved;
        let next = state.apply_input(
            ReducerContext::new(1, 3),
            InputEvent::Touch {
                action: app_core::touch::UiAction::Back,
                frame_epoch: 1,
            },
        );
        assert_eq!(next.view, AppView::Home);
        assert_eq!(
            super::sync_command_for_transition(&state, &next),
            Some(crate::SyncCommand::Exit)
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_hub_jump_chapter_holds_render_handles_stale_fail_unreadable_and_match() {
        use app_core::{
            loaded_request_tag, storage_command_for_transition, OpenHoldKind, ReaderSource,
            ReadingOverlay, UiInputModel, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let ctx = ReducerContext::new(1, 3);
        let book_id = ReaderSource::sd(0).book_id();
        let mut state = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        state.view = AppView::Reading;
        state.book_id = book_id;
        state.library_count = 1;
        state.catalog_epoch = 2;
        state.active_book_epoch = Some(2);
        state.page = 12;
        state.sd_page_count = 40;
        state.sd_total_pages = 40;
        state.sd_chapter_count = 4;
        state.chapter = 1;
        state.reading_overlay = ReadingOverlay::TouchHub;

        let mut next = state.apply_input(
            ctx,
            InputEvent::Touch {
                action: app_core::touch::UiAction::ChapterNext,
                frame_epoch: 1,
            },
        );
        assert_eq!(next.reading_overlay, ReadingOverlay::None);
        let cmd = storage_command_for_transition(&state, &next, 33).expect("JumpChapter expected");
        assert!(matches!(
            cmd,
            crate::StorageCommand::JumpChapter {
                book_id: id,
                chapter: 2,
                request_id: 33,
                ..
            } if id == book_id
        ));

        let mut opening_book = None;
        let mut opening_request_tag = None;
        let mut open_hold_kind = None;
        let mut suppress_input = false;
        let mut open_rollback = None;
        let mut relayout_pending = false;
        let mut type_relayout = super::TypeRelayoutState::default();
        let mut rejected_next = next;
        let rejected_dispatch = super::apply_storage_dispatch_outcome(
            &mut rejected_next,
            &state,
            cmd,
            33,
            super::StorageDispatch::Rejected,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut relayout_pending,
            &mut type_relayout,
        );
        assert!(!rejected_dispatch.awaiting_jump_result);
        assert_eq!(opening_book, None);
        assert_eq!(rejected_next.reading_overlay, ReadingOverlay::TouchHub);
        assert_eq!(rejected_next.chapter, 1);

        let dispatch = super::apply_storage_dispatch_outcome(
            &mut next,
            &state,
            cmd,
            33,
            super::StorageDispatch::Sent,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut relayout_pending,
            &mut type_relayout,
        );
        assert!(dispatch.awaiting_jump_result);
        assert_eq!(opening_book, Some(book_id));
        assert_eq!(opening_request_tag, Some(loaded_request_tag(33)));
        assert_eq!(open_hold_kind, Some(OpenHoldKind::JumpChapter));
        assert!(suppress_input);
        assert!(open_rollback.is_some());

        // Stale Loaded with wrong tag is ignored without dropping hold.
        let mut jumped = next;
        let stale_loaded = crate::LibraryEvent::Loaded {
            book_id,
            pages: 40,
            complete: true,
            chapters: 4,
            current_chapter: 1,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(12),
            text_replaced: false,
            request_tag: loaded_request_tag(32),
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        assert!(!super::fold_library_event(
            ctx,
            &mut jumped,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &stale_loaded,
        ));
        assert_eq!(opening_book, Some(book_id));

        // An unrelated library failure updates the catalog but cannot paint
        // the optimistic jump target before the matching reply.
        assert!(!super::fold_library_event(
            ctx,
            &mut jumped,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &crate::LibraryEvent::LibraryUnreadable { browse_epoch: 1 },
        ));
        assert_eq!(jumped.library_browse_epoch, 1);
        assert_eq!(opening_book, Some(book_id));

        // Matching Loaded (even with text_replaced: false) repaints and clears hold.
        let matched_loaded = crate::LibraryEvent::Loaded {
            book_id,
            pages: 40,
            complete: true,
            chapters: 4,
            current_chapter: 2,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(20),
            text_replaced: false,
            request_tag: loaded_request_tag(33),
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        assert!(super::fold_library_event(
            ctx,
            &mut jumped,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &matched_loaded,
        ));
        assert_eq!(opening_book, None);
        assert_eq!(open_hold_kind, None);
        assert!(open_rollback.is_none());
        assert_eq!(jumped.page, 20);
        assert_eq!(jumped.chapter, 2);
        let origin = Some((state.book_id, state.chapter, state.page));
        assert!(app_core::jump_landing_progress_owed(
            origin,
            &jumped,
            &matched_loaded
        ));
        let mut provisional = matched_loaded;
        if let crate::LibraryEvent::Loaded { place_pending, .. } = &mut provisional {
            *place_pending = true;
        }
        assert!(!app_core::jump_landing_progress_owed(
            origin,
            &jumped,
            &provisional
        ));
        // Both readable recovery dispositions refuse a new progress write.
        for disposition in [
            app_core::JumpLanding::OriginRestored,
            app_core::JumpLanding::Fallback,
        ] {
            let mut recovery = matched_loaded;
            if let crate::LibraryEvent::Loaded { jump_landing, .. } = &mut recovery {
                *jump_landing = disposition;
            }
            assert!(!app_core::jump_landing_progress_owed(
                origin, &jumped, &recovery
            ));
        }
        let mut first_page = matched_loaded;
        if let crate::LibraryEvent::Loaded {
            position,
            current_chapter,
            ..
        } = &mut first_page
        {
            *position = Some(0);
            *current_chapter = 0;
        }
        let first = jumped.apply_library_event(ctx, first_page);
        assert!(app_core::jump_landing_progress_owed(
            origin,
            &first,
            &first_page
        ));
        // A target refusal that restores the origin owes no new save.
        assert!(!app_core::jump_landing_progress_owed(
            Some((jumped.book_id, jumped.chapter, jumped.page)),
            &jumped,
            &matched_loaded
        ));

        // A readable origin recovery reports the actual reloaded page,
        // restores the hub, and refreshes its metadata without saving it.
        let mut recovered = next;
        let mut recovered_open = Some(book_id);
        let mut recovered_tag = Some(loaded_request_tag(33));
        let mut recovered_kind = Some(OpenHoldKind::JumpChapter);
        let mut recovered_rollback = Some(state.open_rollback());
        let mut recovery = matched_loaded;
        if let crate::LibraryEvent::Loaded {
            position,
            current_chapter,
            jump_landing,
            ..
        } = &mut recovery
        {
            *position = Some(state.page);
            *current_chapter = state.chapter;
            *jump_landing = app_core::JumpLanding::OriginRestored;
        }
        assert!(super::fold_library_event(
            ctx,
            &mut recovered,
            &mut recovered_open,
            &mut recovered_tag,
            &mut recovered_kind,
            &mut recovered_rollback,
            false,
            &recovery,
        ));
        assert_eq!(recovered.reading_overlay, ReadingOverlay::TouchHub);
        assert_eq!(
            (recovered.chapter, recovered.page),
            (state.chapter, state.page)
        );
        assert!(recovered_open.is_none());

        // BookOpenFailed rolls back to the open TouchHub.
        let mut fail_state = next;
        let mut fail_opening = Some(book_id);
        let mut fail_tag = Some(loaded_request_tag(34));
        let mut fail_kind = Some(OpenHoldKind::JumpChapter);
        let mut fail_rollback = Some(state.open_rollback());
        assert!(super::fold_library_event(
            ctx,
            &mut fail_state,
            &mut fail_opening,
            &mut fail_tag,
            &mut fail_kind,
            &mut fail_rollback,
            false,
            &crate::LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: false,
                catalog_epoch: None,
                request_tag: loaded_request_tag(34),
            },
        ));
        assert_eq!(fail_opening, None);
        assert_eq!(fail_kind, None);
        assert_eq!(fail_state.view, AppView::Reading);
        assert_eq!(fail_state.reading_overlay, ReadingOverlay::TouchHub);
        assert_eq!(fail_state.chapter, 1);

        // Unreadable storage leaves an error plate at the settled origin.
        let mut bad_state = next;
        let mut bad_opening = Some(book_id);
        let mut bad_tag = Some(loaded_request_tag(35));
        let mut bad_kind = Some(OpenHoldKind::JumpChapter);
        let mut bad_rollback = Some(state.open_rollback());
        assert!(super::fold_library_event(
            ctx,
            &mut bad_state,
            &mut bad_opening,
            &mut bad_tag,
            &mut bad_kind,
            &mut bad_rollback,
            false,
            &crate::LibraryEvent::BookOpenUnreadable {
                book_id,
                request_tag: loaded_request_tag(35),
            },
        ));
        assert!(bad_state.book_unreadable());
        assert_eq!(bad_state.reading_overlay, ReadingOverlay::None);
        assert_eq!(
            (bad_state.chapter, bad_state.page),
            (state.chapter, state.page)
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_hub_repaints_on_background_metadata_loaded_while_bare_reading_skips() {
        use app_core::{
            ReaderSource, ReadingOverlay, UiInputModel, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let ctx = ReducerContext::new(1, 3);
        let book_id = ReaderSource::sd(0).book_id();
        let mut hub_state = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        hub_state.view = AppView::Reading;
        hub_state.book_id = book_id;
        hub_state.library_count = 1;
        hub_state.catalog_epoch = 2;
        hub_state.active_book_epoch = Some(2);
        hub_state.page = 5;
        hub_state.sd_page_count = 10;
        hub_state.sd_total_pages = 0;
        hub_state.sd_chapter_count = 4;
        hub_state.touch_place_pending = true;
        hub_state.reading_overlay = ReadingOverlay::TouchHub;

        let resolved_loaded = crate::LibraryEvent::Loaded {
            book_id,
            pages: 42,
            complete: true,
            chapters: 4,
            current_chapter: 1,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        let mut opening_book = None;
        let mut opening_request_tag = None;
        let mut open_hold_kind = None;
        let mut open_rollback = None;
        assert!(super::fold_library_event(
            ctx,
            &mut hub_state,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &resolved_loaded,
        ));
        assert!(!hub_state.touch_place_pending);
        assert_eq!(hub_state.sd_total_pages, 42);

        // Bare reading ignores metadata-only Loaded (no page/text change).
        let mut bare_state = hub_state;
        bare_state.reading_overlay = ReadingOverlay::None;
        let bare_update = crate::LibraryEvent::Loaded {
            book_id,
            pages: 50,
            complete: true,
            chapters: 5,
            current_chapter: 1,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        assert!(!super::fold_library_event(
            ctx,
            &mut bare_state,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &bare_update,
        ));
    }

    #[test]
    fn battery_sample_skips_render_while_jump_chapter_or_type_relayout_hold_is_active() {
        let mut state = ReaderState::boot();
        state.battery_percent = 80;
        #[cfg(not(feature = "touch-ui"))]
        {
            assert!(super::battery_sample_owes_render(false, 81, &state, None));
            assert!(super::battery_sample_owes_render(
                false,
                81,
                &state,
                Some(app_core::OpenHoldKind::OpenBook),
            ));
            assert!(!super::battery_sample_owes_render(true, 81, &state, None));
            assert!(!super::battery_sample_owes_render(false, 80, &state, None));
        }
        #[cfg(feature = "touch-ui")]
        {
            assert!(super::battery_sample_owes_render(
                false, 81, &state, None, false
            ));
            assert!(super::battery_sample_owes_render(
                false,
                81,
                &state,
                Some(app_core::OpenHoldKind::OpenBook),
                false,
            ));
            assert!(!super::battery_sample_owes_render(
                false,
                81,
                &state,
                Some(app_core::OpenHoldKind::JumpChapter),
                false,
            ));
            assert!(!super::battery_sample_owes_render(
                false,
                81,
                &state,
                Some(app_core::OpenHoldKind::TypeRelayout),
                false,
            ));
            assert!(!super::battery_sample_owes_render(
                false, 81, &state, None, true
            ));
            assert!(!super::battery_sample_owes_render(
                true, 81, &state, None, false
            ));
            assert!(!super::battery_sample_owes_render(
                false, 80, &state, None, false
            ));
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn unreadable_contents_jump_keeps_reading_view_to_show_error_screen() {
        let ctx = ReducerContext::new(1, 3);
        let book_id = app_core::ReaderSource::sd(0).book_id();
        let mut state = ReaderState::boot().with_input_model(app_core::UiInputModel::TouchFirst);
        state.view = AppView::Chapters;
        state.book_id = book_id;
        state.chapter = 1;
        state.page = 4;
        state.sd_page_count = 12;
        state.sd_chapter_count = 4;
        state.catalog_epoch = 2;
        state.active_book_epoch = Some(2);

        let rollback = state.open_rollback();
        state.view = AppView::Reading;
        state.chapter = 3;
        state.page = 9;

        let mut opening_book = Some(book_id);
        let mut opening_request_tag = Some(7u16);
        let mut open_hold_kind = Some(app_core::OpenHoldKind::JumpChapter);
        let mut open_rollback = Some(rollback);

        let unreadable = crate::LibraryEvent::BookOpenUnreadable {
            book_id,
            request_tag: 7,
        };
        assert!(super::fold_library_event(
            ctx,
            &mut state,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &unreadable,
        ));
        assert_eq!(state.view, AppView::Reading);
        assert_eq!((state.chapter, state.page), (1, 4));
        assert!(state.book_unreadable());
    }

    /// When an open lands in a pack a rescan took away, the app opens the
    /// book again in the typeface it went back to. The new open saves no page
    /// on the way out, and the input gate stays shut.
    #[test]
    fn an_open_that_lands_in_a_lost_pack_is_opened_again() {
        let _guard = crate::channels::test_global_lock();
        while crate::STORAGE_COMMANDS.try_receive().is_ok() {}
        let ctx = ReducerContext::new(1, 3);
        let book_id = app_core::ReaderSource::sd(0).book_id();
        let literata = ReaderState::boot().type_settings();
        let mut chosen = ReaderState::boot().apply_library_event(
            ctx,
            crate::LibraryEvent::CustomFont {
                count: 1,
                kept: 0,
                list: 0,
            },
        );
        chosen.view = AppView::Settings;
        while chosen.type_settings().typeface() < 2 {
            chosen = chosen.apply_input(ctx, InputEvent::button(Button::Confirm));
        }
        let custom = chosen.type_settings();
        for (landed, reopens) in [(custom, true), (literata, false)] {
            let mut state = ReaderState::boot();
            state.view = AppView::Reading;
            state.book_id = book_id;
            state.sd_page_count = 12;
            state.page = 4;
            let portrait = app_core::is_portrait(state.orientation);
            state.page_layout = Some(app_core::layout_stamp_for(custom, portrait));
            let loaded = LibraryEvent::Loaded {
                book_id,
                pages: 15,
                complete: true,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: 7,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: Some(app_core::LayoutStamp::for_settings(landed, portrait)),
            };
            let mut opening_book = Some(book_id);
            let mut opening_request_tag = Some(7);
            let mut open_hold_kind = Some(app_core::OpenHoldKind::OpenBook);
            let mut open_rollback = None;
            let mut suppress_input = true;
            let mut rendering = true;
            let mut parked = app_core::ParkedStorage::new();
            #[cfg(feature = "touch-ui")]
            let mut type_relayout = super::TypeRelayoutState::default();
            let request_id = super::peek_reader_request_id();
            {
                let mut sleep_gate = super::AppSleepGate::new();
                let mut next_page = super::NextPageOffer::new();
                let (mut boot_pending, mut deadline) = (false, None);
                let (mut render_pending, mut block_confirm) = (false, None);
                let mut relayout_pending = false;
                let mut fut = core::pin::pin!(super::handle_library_event(
                    ctx,
                    &mut state,
                    &mut opening_book,
                    &mut opening_request_tag,
                    &mut open_hold_kind,
                    &mut open_rollback,
                    &mut boot_pending,
                    false,
                    false,
                    &mut deadline,
                    &mut rendering,
                    &mut render_pending,
                    &mut suppress_input,
                    &mut block_confirm,
                    &mut sleep_gate,
                    &mut parked,
                    &mut relayout_pending,
                    &mut next_page,
                    #[cfg(feature = "touch-ui")]
                    false,
                    #[cfg(feature = "touch-ui")]
                    &mut type_relayout,
                    &loaded,
                ));
                let mut waker_cx = core::task::Context::from_waker(core::task::Waker::noop());
                assert!(core::future::Future::poll(fut.as_mut(), &mut waker_cx).is_ready());
            }
            let sent = crate::STORAGE_COMMANDS.try_receive().ok();
            if reopens {
                assert!(
                    matches!(
                        sent,
                        Some(StorageCommand::OpenBook {
                            type_settings,
                            resolve_place: true,
                            previous: None,
                            ..
                        }) if type_settings == literata
                    ),
                    "{sent:?}"
                );
                assert_eq!(opening_book, Some(book_id));
                assert_eq!(
                    opening_request_tag,
                    Some(app_core::loaded_request_tag(request_id))
                );
                assert!(suppress_input);
            } else {
                assert!(sent.is_none(), "{sent:?}");
                assert_eq!(opening_book, None);
            }
        }
    }

    /// A rescan that takes the pack of the page being read owes the open
    /// that sets the book again, and one that keeps it owes nothing.
    #[test]
    fn a_font_rescan_reopens_the_page_only_when_its_pack_is_lost() {
        let ctx = ReducerContext::new(1, 3);
        let book_id = app_core::ReaderSource::sd(0).book_id();
        let literata = ReaderState::boot().font_family;
        for (kept, opening, repaints) in [
            (0b01, false, false),
            (0b10, false, true),
            (0b10, true, false),
        ] {
            let mut state = ReaderState::boot().apply_library_event(
                ctx,
                crate::LibraryEvent::CustomFont {
                    count: 2,
                    kept: 0,
                    list: 0,
                },
            );
            while state.font_family == literata || state.type_settings().typeface() < 2 {
                state.view = AppView::Settings;
                state.selection = 0;
                state = state.apply_input(ctx, InputEvent::button(Button::Confirm));
            }
            state.view = AppView::Reading;
            state.book_id = book_id;
            state.sd_page_count = 12;
            state.page = 4;
            state.stamp_page_layout();
            let before = state;
            let repaint = super::fold_library_event(
                ctx,
                &mut state,
                &mut opening.then_some(book_id),
                &mut opening.then_some(7),
                &mut opening.then_some(app_core::OpenHoldKind::OpenBook),
                &mut None,
                false,
                &crate::LibraryEvent::CustomFont {
                    count: 2,
                    kept,
                    list: 0,
                },
            );
            assert_eq!(repaint, repaints, "{kept:#b} opening: {opening}");
            if repaint {
                assert_eq!(state.font_family, literata);
                let owed = app_core::storage_command_for_transition(&before, &state, 9);
                assert!(
                    matches!(
                        owed,
                        Some(StorageCommand::OpenBook { type_settings, resolve_place: true, .. })
                            if type_settings == state.type_settings()
                    ),
                    "{owed:?}"
                );
            }
        }
    }

    /// Close the Type sheet, which puts its choice in force.
    #[cfg(feature = "touch-ui")]
    fn close_type_sheet(ctx: ReducerContext, state: ReaderState) -> ReaderState {
        state.apply_input(
            ctx,
            InputEvent::Touch {
                action: app_core::touch::UiAction::DismissReadingOverlay,
                frame_epoch: 1,
            },
        )
    }

    /// A font rescan between a relayout's start and its refusal decides
    /// whether going back finds the pack the reader was in.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_refused_relayout_goes_back_only_to_a_pack_the_rescan_kept() {
        let ctx = ReducerContext::new(1, 3);
        let book_id = app_core::ReaderSource::sd(0).book_id();
        let literata = ReaderState::boot().font_family;
        for (kept, stays) in [(0b10, true), (0b01, false)] {
            let mut state =
                ReaderState::boot().with_input_model(app_core::UiInputModel::TouchFirst);
            state.view = AppView::Reading;
            state.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
            state.book_id = book_id;
            state.sd_page_count = 12;
            state.catalog_epoch = 2;
            state.active_book_epoch = Some(2);
            state.custom_font_available = true;
            state.font_pack_count = 2;
            state.stamp_page_layout();
            state = state.apply_input(
                ctx,
                app_core::InputEvent::Touch {
                    action: app_core::touch::UiAction::SetSetting {
                        key: app_core::SettingKey::FontFamily,
                        value: app_core::SettingValue::FontPack(1),
                    },
                    frame_epoch: 0,
                },
            );
            state = close_type_sheet(ctx, state);
            let chosen = state.font_family;
            assert_ne!(chosen, literata);
            assert_eq!(state.font_pack, 1);

            let mut opening_book = Some(book_id);
            let mut opening_request_tag = Some(7u16);
            let mut open_hold_kind = Some(app_core::OpenHoldKind::TypeRelayout);
            let mut open_rollback = Some(state.open_rollback());
            for event in [
                crate::LibraryEvent::CustomFont {
                    count: 3,
                    kept,
                    list: 0,
                },
                crate::LibraryEvent::BookOpenFailed {
                    book_id,
                    catalog_mismatch: false,
                    catalog_epoch: None,
                    request_tag: 7,
                },
            ] {
                super::fold_library_event(
                    ctx,
                    &mut state,
                    &mut opening_book,
                    &mut opening_request_tag,
                    &mut open_hold_kind,
                    &mut open_rollback,
                    false,
                    &event,
                );
            }
            let landed = if stays { (chosen, 1) } else { (literata, 0) };
            assert_eq!((state.font_family, state.font_pack), landed, "{kept:#b}");
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn type_relayout_parked_promotion_rejection_unchanged_loaded_fail_unreadable_and_scanned_contracts(
    ) {
        use super::{
            accept_parked_storage, apply_storage_dispatch_outcome, clear_settled_type_relayout,
            fold_library_event_with_relayout, library_event_affects_view, TypeRelayoutState,
        };
        use app_core::touch::UiAction;
        use app_core::{
            extend_section_command, loaded_request_tag, open_hold, progress_owed,
            storage_command_for_transition, JumpLanding, OpenHoldKind, ParkedStorage,
            ReadingOverlay, StorageDispatch, UiInputModel, MAX_SD_CHAPTERS,
            MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let _guard = crate::channels::test_global_lock();
        crate::clear_type_relayout_request(None);

        let ctx = ReducerContext::new(1, 3);
        let book_id = app_core::ReaderSource::sd(0).book_id();
        let mut sheet = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        sheet.view = AppView::Reading;
        sheet.reading_overlay = ReadingOverlay::TouchTypeSheet;
        sheet.book_id = book_id;
        sheet.catalog_epoch = 4;
        sheet.active_book_epoch = Some(4);
        sheet.sd_page_count = 60;
        sheet.sd_total_pages = 60;
        sheet.sd_chapter_count = 6;
        sheet.chapter = 2;
        sheet.page = 14;
        sheet.stamp_page_layout();

        let resized = sheet.apply_input(
            ctx,
            InputEvent::Touch {
                action: UiAction::ActivateSetting(app_core::SettingKey::FontSize),
                frame_epoch: 1,
            },
        );
        let resized = close_type_sheet(ctx, resized);
        assert_ne!(resized.font_size, sheet.font_size);
        let cmd = storage_command_for_transition(&sheet, &resized, 41).unwrap();
        assert_eq!(
            open_hold(&cmd, &sheet).kind,
            Some(OpenHoldKind::TypeRelayout)
        );

        // 1. Rejection clears both touch_relayout_pending AND reader_relayout_pending + tracker.
        let mut rej_state = resized;
        let mut opening_book = None;
        let mut opening_request_tag = None;
        let mut open_hold_kind = None;
        let mut suppress_input = false;
        let mut open_rollback = None;
        let mut reader_relayout_pending = true;
        let mut type_relayout = TypeRelayoutState::default();
        let rej = apply_storage_dispatch_outcome(
            &mut rej_state,
            &sheet,
            cmd,
            41,
            StorageDispatch::Rejected,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut reader_relayout_pending,
            &mut type_relayout,
        );
        assert!(rej.awaiting_relayout_result.is_none());
        assert!(!rej_state.touch_relayout_pending);
        assert!(!reader_relayout_pending);
        assert_eq!(rej_state.font_size, sheet.font_size);
        assert!(!crate::type_relayout_work_pending());

        // 2. Parked promotion preserves OpenHoldKind::TypeRelayout (never downgrades to OpenBook).
        let mut parked = ParkedStorage::new();
        assert_eq!(parked.dispatch(cmd, |_| false), StorageDispatch::Parked);
        let mut state = resized;
        let dispatch = apply_storage_dispatch_outcome(
            &mut state,
            &sheet,
            cmd,
            41,
            StorageDispatch::Parked,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut reader_relayout_pending,
            &mut type_relayout,
        );
        assert_eq!(dispatch.awaiting_relayout_result, Some(41));
        assert_eq!(open_hold_kind, Some(OpenHoldKind::TypeRelayout));
        assert!(state.touch_relayout_pending);
        assert_eq!(crate::active_type_relayout_request_id(), Some(41));
        let popped = parked.front().unwrap();
        parked.pop_front();
        // Re-park popped and run accept_parked_storage to mimic ParkedStorage drain.
        assert_eq!(parked.dispatch(popped, |_| false), StorageDispatch::Parked);
        accept_parked_storage(
            &mut parked,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            UiInputModel::TouchFirst,
            popped,
        );
        assert_eq!(open_hold_kind, Some(OpenHoldKind::TypeRelayout));

        // 3. Stale Loaded/Extend while held does not repaint or drop hold;
        // matching Loaded with identical page and text_replaced == false still forces repaint.
        let mut stale_loaded = state;
        assert!(!fold_library_event_with_relayout(
            ctx,
            &mut stale_loaded,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &mut type_relayout,
            &crate::LibraryEvent::Loaded {
                book_id,
                pages: 60,
                complete: true,
                chapters: 6,
                current_chapter: 2,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: loaded_request_tag(40),
                place_pending: false,
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            },
        ));
        assert_eq!(open_hold_kind, Some(OpenHoldKind::TypeRelayout));

        let same_page_loaded = crate::LibraryEvent::Loaded {
            book_id,
            pages: 75,
            complete: true,
            chapters: 6,
            current_chapter: 2,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(14),
            text_replaced: false,
            request_tag: loaded_request_tag(41),
            place_pending: false,
            jump_landing: JumpLanding::Chosen,
            layout_stamp: None,
        };
        let mut finished = state;
        assert!(fold_library_event_with_relayout(
            ctx,
            &mut finished,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &mut type_relayout,
            &same_page_loaded,
        ));
        assert_eq!(open_hold_kind, None);
        assert!(!finished.touch_relayout_pending);
        assert!(type_relayout.awaiting_settle);
        assert_eq!(finished.reading_overlay, ReadingOverlay::None);
        assert!(crate::type_relayout_work_pending());
        clear_settled_type_relayout(&mut type_relayout);
        assert!(!type_relayout.awaiting_settle);
        assert!(!crate::type_relayout_work_pending());
        // CustomFont updates while idle in TouchTypeSheet owe a repaint.
        finished.reading_overlay = ReadingOverlay::TouchTypeSheet;
        let mut with_custom = finished;
        with_custom.custom_font_available = true;
        assert!(library_event_affects_view(
            &finished,
            &with_custom,
            &crate::LibraryEvent::CustomFont {
                count: 1,
                kept: 1,
                list: 0
            }
        ));

        // 4. BookOpenFailed lands on the page with the old size;
        // BookOpenUnreadable recovers cleanly; Scanned invalidation rolls back type edits.
        let cmd2 = storage_command_for_transition(&sheet, &resized, 42).unwrap();
        let mut state2 = resized;
        let _ = apply_storage_dispatch_outcome(
            &mut state2,
            &sheet,
            cmd2,
            42,
            StorageDispatch::Sent,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut reader_relayout_pending,
            &mut type_relayout,
        );
        assert!(fold_library_event_with_relayout(
            ctx,
            &mut state2,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &mut type_relayout,
            &crate::LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: false,
                catalog_epoch: None,
                request_tag: loaded_request_tag(42),
            },
        ));
        assert_eq!(state2.font_size, sheet.font_size);
        assert_eq!(state2.reading_overlay, ReadingOverlay::None);
        assert!(!state2.touch_relayout_pending);

        // BookOpenUnreadable recovers cleanly via recover_unreadable_relayout.
        crate::clear_type_relayout_request(None);
        let cmd3 = storage_command_for_transition(&sheet, &resized, 43).unwrap();
        let mut state3 = resized;
        let _ = apply_storage_dispatch_outcome(
            &mut state3,
            &sheet,
            cmd3,
            43,
            StorageDispatch::Sent,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut reader_relayout_pending,
            &mut type_relayout,
        );
        assert!(fold_library_event_with_relayout(
            ctx,
            &mut state3,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &mut type_relayout,
            &crate::LibraryEvent::BookOpenUnreadable {
                book_id,
                request_tag: loaded_request_tag(43),
            },
        ));
        assert!(state3.book_unreadable());
        assert_eq!(state3.font_size, sheet.font_size);
        assert_eq!(state3.reading_overlay, ReadingOverlay::None);
        assert!(!state3.touch_relayout_pending);

        // Scanned changing catalog epoch during TypeRelayout restores pre-edit type settings,
        // clears hold and tracker, and invalidates to Library.
        crate::clear_type_relayout_request(None);
        let mut sheet_custom = sheet.apply_input(
            ctx,
            InputEvent::Touch {
                action: UiAction::ActivateSetting(app_core::SettingKey::FontFamily),
                frame_epoch: 1,
            },
        );
        sheet_custom = close_type_sheet(ctx, sheet_custom);
        assert_ne!(sheet_custom.font_family, sheet.font_family);
        sheet_custom.reading_overlay = ReadingOverlay::TouchTypeSheet;
        sheet_custom.stamp_page_layout();
        let edited = sheet_custom.apply_input(
            ctx,
            InputEvent::Touch {
                action: UiAction::ActivateSetting(app_core::SettingKey::FontSize),
                frame_epoch: 1,
            },
        );
        let edited = close_type_sheet(ctx, edited);
        let cmd4 = storage_command_for_transition(&sheet_custom, &edited, 44).unwrap();
        let mut state4 = edited;
        let _ = apply_storage_dispatch_outcome(
            &mut state4,
            &sheet_custom,
            cmd4,
            44,
            StorageDispatch::Sent,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut reader_relayout_pending,
            &mut type_relayout,
        );
        assert!(fold_library_event_with_relayout(
            ctx,
            &mut state4,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut open_rollback,
            false,
            &mut type_relayout,
            &crate::LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: 5,
            },
        ));
        assert_eq!(open_hold_kind, None);
        assert_eq!(opening_book, None);
        assert!(!crate::type_relayout_work_pending());
        assert_eq!(state4.font_size, sheet_custom.font_size);
        assert_eq!(state4.font_family, sheet_custom.font_family);
        assert_eq!(state4.view, AppView::Library);
        assert!(!state4.touch_relayout_pending);
        let _ = extend_section_command(&sheet, 0, 1);
        let _ = progress_owed(&sheet, &resized, Some(&cmd));

        // Parked TypeRelayout canceled by Scanned must be removed from ParkedStorage
        // via handle_library_event while preserving unrelated parked commands and
        // clearing the relayout hold.
        let mut parked_scan = ParkedStorage::new();
        let unrelated = app_core::store_progress_command(&sheet);
        assert_eq!(
            parked_scan.dispatch(unrelated, |_| false),
            StorageDispatch::Parked
        );
        let cancel_cmd = storage_command_for_transition(&sheet, &resized, 45).unwrap();
        let mut state5 = resized;
        assert_eq!(
            parked_scan.dispatch(cancel_cmd, |_| false),
            StorageDispatch::Parked
        );
        let _ = apply_storage_dispatch_outcome(
            &mut state5,
            &sheet,
            cancel_cmd,
            45,
            StorageDispatch::Parked,
            &mut opening_book,
            &mut opening_request_tag,
            &mut open_hold_kind,
            &mut suppress_input,
            &mut open_rollback,
            &mut reader_relayout_pending,
            &mut type_relayout,
        );
        let mut boot_render_pending = false;
        let mut boot_render_deadline = None;
        let mut rendering = true;
        let mut render_pending = false;
        let mut block_confirm_until = None;
        let mut sleep_gate = super::AppSleepGate::new();
        let mut next_page = super::NextPageOffer::new();
        let scanned_event = crate::LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 6,
        };
        let mut waker_cx = core::task::Context::from_waker(core::task::Waker::noop());
        {
            let mut fut = core::pin::pin!(super::handle_library_event(
                ctx,
                &mut state5,
                &mut opening_book,
                &mut opening_request_tag,
                &mut open_hold_kind,
                &mut open_rollback,
                &mut boot_render_pending,
                false,
                false,
                &mut boot_render_deadline,
                &mut rendering,
                &mut render_pending,
                &mut suppress_input,
                &mut block_confirm_until,
                &mut sleep_gate,
                &mut parked_scan,
                &mut reader_relayout_pending,
                &mut next_page,
                false,
                &mut type_relayout,
                &scanned_event,
            ));
            assert_eq!(
                core::future::Future::poll(fut.as_mut(), &mut waker_cx),
                core::task::Poll::Ready(true)
            );
        }
        assert!(render_pending);
        assert_eq!(open_hold_kind, None);
        assert_eq!(opening_book, None);
        assert!(!crate::type_relayout_work_pending());
        assert!(!state5.touch_relayout_pending);
        assert_eq!(parked_scan.front(), Some(unrelated));
        parked_scan.pop_front();
        assert!(parked_scan.is_empty());
        crate::invalidate_touch_frame();
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn custom_font_unavailable_relayout_fences_frame_and_defers_render() {
        use super::TypeRelayoutState;
        use crate::touch::UiAction;
        use app_core::{ParkedStorage, ReadingOverlay, SettingKey, UiInputModel};

        let _guard = crate::channels::test_global_lock();
        while crate::STORAGE_COMMANDS.try_receive().is_ok() {}
        crate::clear_type_relayout_request(None);
        crate::invalidate_touch_frame();
        let ctx = ReducerContext::new(1, 3);
        let book_id = app_core::ReaderSource::sd(0).book_id();
        let mut sheet = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        let literata_family = sheet.font_family;
        sheet.view = AppView::Reading;
        sheet.reading_overlay = ReadingOverlay::TouchTypeSheet;
        sheet.book_id = book_id;
        sheet.catalog_epoch = 4;
        sheet.active_book_epoch = Some(4);
        sheet.sd_page_count = 60;
        sheet.sd_total_pages = 60;
        sheet.page = 10;
        sheet.custom_font_available = true;
        // Cycle Literata -> Merriweather -> Custom.
        for _ in 0..2 {
            sheet = sheet.apply_input(
                ctx,
                InputEvent::Touch {
                    action: UiAction::ActivateSetting(SettingKey::FontFamily),
                    frame_epoch: 1,
                },
            );
        }
        sheet = close_type_sheet(ctx, sheet);
        assert_ne!(sheet.font_family, literata_family);
        sheet.reading_overlay = ReadingOverlay::TouchTypeSheet;
        sheet.stamp_page_layout();

        let mut opening_book = None;
        let mut opening_request_tag = None;
        let mut open_hold_kind = None;
        let mut open_rollback = None;
        let mut boot_render_pending = false;
        let mut boot_render_deadline = None;
        let mut rendering = false;
        let mut render_pending = false;
        let mut suppress_input = false;
        let mut block_confirm_until = None;
        let mut sleep_gate = super::AppSleepGate::new();
        let mut parked = ParkedStorage::new();
        let mut reader_relayout_pending = false;
        let mut next_page = super::NextPageOffer::new();
        let mut type_relayout = TypeRelayoutState::default();
        let event = crate::LibraryEvent::CustomFont {
            count: 0,
            kept: 0,
            list: 0,
        };
        let mut waker_cx = core::task::Context::from_waker(core::task::Waker::noop());
        {
            let mut fut = core::pin::pin!(super::handle_library_event(
                ctx,
                &mut sheet,
                &mut opening_book,
                &mut opening_request_tag,
                &mut open_hold_kind,
                &mut open_rollback,
                &mut boot_render_pending,
                false,
                false,
                &mut boot_render_deadline,
                &mut rendering,
                &mut render_pending,
                &mut suppress_input,
                &mut block_confirm_until,
                &mut sleep_gate,
                &mut parked,
                &mut reader_relayout_pending,
                &mut next_page,
                false,
                &mut type_relayout,
                &event,
            ));
            assert_eq!(
                core::future::Future::poll(fut.as_mut(), &mut waker_cx),
                core::task::Poll::Ready(false)
            );
        }
        assert_eq!(sheet.font_family, literata_family);
        assert!(sheet.touch_relayout_pending);
        assert!(!rendering);
        assert!(!render_pending);
        assert!(crate::type_relayout_work_pending());
        assert!(crate::active_type_relayout_request_id().is_some());

        // Changing font availability when not on Custom must still repaint cleanly.
        crate::invalidate_touch_frame();
        let mut no_change = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        no_change.view = AppView::Reading;
        no_change.reading_overlay = ReadingOverlay::TouchTypeSheet;
        no_change.book_id = book_id;
        no_change.catalog_epoch = 4;
        no_change.active_book_epoch = Some(4);
        no_change.sd_page_count = 60;
        no_change.custom_font_available = false;
        no_change.font_family = literata_family;
        no_change.stamp_page_layout();
        let mut opening2 = None;
        let mut tag2 = None;
        let mut kind2 = None;
        let mut rollback2 = None;
        let mut boot2 = false;
        let mut deadline2 = None;
        let mut rendering2 = true;
        let mut render_pending2 = false;
        let mut suppress2 = false;
        let mut confirm2 = None;
        let mut sleep2 = super::AppSleepGate::new();
        let mut parked2 = ParkedStorage::new();
        let mut relayout2 = false;
        let mut next2 = super::NextPageOffer::new();
        let mut tracker2 = TypeRelayoutState::default();
        let avail_event = crate::LibraryEvent::CustomFont {
            count: 1,
            kept: 1,
            list: 0,
        };
        {
            let mut fut2 = core::pin::pin!(super::handle_library_event(
                ctx,
                &mut no_change,
                &mut opening2,
                &mut tag2,
                &mut kind2,
                &mut rollback2,
                &mut boot2,
                false,
                false,
                &mut deadline2,
                &mut rendering2,
                &mut render_pending2,
                &mut suppress2,
                &mut confirm2,
                &mut sleep2,
                &mut parked2,
                &mut relayout2,
                &mut next2,
                false,
                &mut tracker2,
                &avail_event,
            ));
            assert_eq!(
                core::future::Future::poll(fut2.as_mut(), &mut waker_cx),
                core::task::Poll::Ready(true)
            );
        }
        assert!(render_pending2);
        assert!(!no_change.touch_relayout_pending);
        while crate::STORAGE_COMMANDS.try_receive().is_ok() {}
        crate::clear_type_relayout_request(None);
        crate::invalidate_touch_frame();
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn provisional_type_relayout_recovers_tracker_and_sleep_on_failed_or_unreadable_final_reply() {
        use super::{apply_storage_dispatch_outcome, sleep_blockers, TypeRelayoutState};
        use crate::touch::UiAction;
        use app_core::{
            storage_command_for_transition, JumpLanding, ParkedStorage, ReadingOverlay, SettingKey,
            StorageDispatch, UiInputModel, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let _guard = crate::channels::test_global_lock();
        for terminal_unreadable in [false, true] {
            crate::invalidate_touch_frame();
            let ctx = ReducerContext::new(1, 3);
            let mut before = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
            let original_size = before.font_size;
            before.view = AppView::Reading;
            before.reading_overlay = ReadingOverlay::TouchTypeSheet;
            before.book_id = app_core::ReaderSource::sd(0).book_id();
            before.catalog_epoch = 4;
            before.active_book_epoch = Some(4);
            before.sd_page_count = 60;
            before.sd_total_pages = 60;
            before.page = 10;
            before.stamp_page_layout();
            let mut state = before.apply_input(
                ctx,
                InputEvent::Touch {
                    action: UiAction::ActivateSetting(SettingKey::FontSize),
                    frame_epoch: 1,
                },
            );
            state = close_type_sheet(ctx, state);
            assert_ne!(state.font_size, original_size);
            let req_id = 77u32;
            let cmd = storage_command_for_transition(&before, &state, req_id).unwrap();
            let mut opening_book = None;
            let mut opening_request_tag = None;
            let mut open_hold_kind = None;
            let mut open_rollback = None;
            let mut reader_relayout_pending = false;
            let mut suppress_input = false;
            let mut type_relayout = TypeRelayoutState::default();
            let _ = apply_storage_dispatch_outcome(
                &mut state,
                &before,
                cmd,
                req_id,
                StorageDispatch::Sent,
                &mut opening_book,
                &mut opening_request_tag,
                &mut open_hold_kind,
                &mut suppress_input,
                &mut open_rollback,
                &mut reader_relayout_pending,
                &mut type_relayout,
            );
            let tag = opening_request_tag.expect("relayout tag");
            let provisional = crate::LibraryEvent::Loaded {
                book_id: state.book_id,
                pages: 14,
                complete: false,
                chapters: 4,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(0),
                text_replaced: true,
                request_tag: tag,
                place_pending: true,
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            };
            let terminal = if terminal_unreadable {
                crate::LibraryEvent::BookOpenUnreadable {
                    book_id: state.book_id,
                    request_tag: tag,
                }
            } else {
                crate::LibraryEvent::BookOpenFailed {
                    book_id: state.book_id,
                    catalog_mismatch: false,
                    catalog_epoch: None,
                    request_tag: tag,
                }
            };
            let mut boot_render_pending = false;
            let mut boot_render_deadline = None;
            let mut rendering = true;
            let mut render_pending = false;
            let mut block_confirm_until = None;
            let mut sleep_gate = super::AppSleepGate::new();
            let mut parked = ParkedStorage::new();
            let mut next_page = super::NextPageOffer::new();
            let mut waker_cx = core::task::Context::from_waker(core::task::Waker::noop());
            {
                let mut fut1 = core::pin::pin!(super::handle_library_event(
                    ctx,
                    &mut state,
                    &mut opening_book,
                    &mut opening_request_tag,
                    &mut open_hold_kind,
                    &mut open_rollback,
                    &mut boot_render_pending,
                    false,
                    false,
                    &mut boot_render_deadline,
                    &mut rendering,
                    &mut render_pending,
                    &mut suppress_input,
                    &mut block_confirm_until,
                    &mut sleep_gate,
                    &mut parked,
                    &mut reader_relayout_pending,
                    &mut next_page,
                    false,
                    &mut type_relayout,
                    &provisional,
                ));
                assert_eq!(
                    core::future::Future::poll(fut1.as_mut(), &mut waker_cx),
                    core::task::Poll::Ready(false)
                );
            }
            assert!(suppress_input);
            {
                let mut fut2 = core::pin::pin!(super::handle_library_event(
                    ctx,
                    &mut state,
                    &mut opening_book,
                    &mut opening_request_tag,
                    &mut open_hold_kind,
                    &mut open_rollback,
                    &mut boot_render_pending,
                    false,
                    false,
                    &mut boot_render_deadline,
                    &mut rendering,
                    &mut render_pending,
                    &mut suppress_input,
                    &mut block_confirm_until,
                    &mut sleep_gate,
                    &mut parked,
                    &mut reader_relayout_pending,
                    &mut next_page,
                    false,
                    &mut type_relayout,
                    &terminal,
                ));
                assert_eq!(
                    core::future::Future::poll(fut2.as_mut(), &mut waker_cx),
                    core::task::Poll::Ready(true)
                );
            }
            assert_eq!(state.font_size, original_size);
            assert_eq!(state.book_unreadable(), terminal_unreadable);
            assert!(!state.touch_relayout_pending);
            assert_eq!(opening_book, None);
            assert!(render_pending);
            assert!(type_relayout.awaiting_settle);
            // Once display finishes rendering recovery, clear tracker + confirm sleep blocker drops.
            super::clear_settled_type_relayout(&mut type_relayout);
            assert!(!crate::type_relayout_work_pending());
            let blockers = sleep_blockers(opening_book, &parked, false, false);
            assert!(!blockers.any());
            crate::invalidate_touch_frame();
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn failed_display_skips_retry_while_type_relayout_hold_is_unresolved() {
        use super::failed_display_should_retry;
        use app_core::{OpenHoldKind, RepaintRetry};

        let mut retry = RepaintRetry::new();
        assert!(!failed_display_should_retry(
            Some(OpenHoldKind::TypeRelayout),
            &mut retry
        ));
        // Retry budget was not spent during the unresolved TypeRelayout hold.
        assert!(failed_display_should_retry(None, &mut retry));
        assert!(!failed_display_should_retry(None, &mut retry));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn scanned_repaints_touch_first_home_and_settings_when_capabilities_change() {
        use super::library_event_affects_view;
        use app_core::{ReaderSource, ReturnOrigin, TouchHomeContinue, UiInputModel};

        let ctx = ReducerContext {
            builtin_book_count: 1,
            builtin_chapter_count: 1,
        };
        let mut home = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        home.view = AppView::Home;
        home.book_id = ReaderSource::sd(0).book_id();
        home.library_count = 3;
        home.catalog_epoch = 1;
        home.active_book_epoch = Some(1);
        assert_eq!(home.touch_home_continue(), TouchHomeContinue::ResumeBook);

        // Same epoch leaves Home unchanged and needs no repaint.
        let same_epoch = crate::LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        };
        let home_same = home.apply_library_event(ctx, same_epoch);
        assert!(!library_event_affects_view(&home, &home_same, &same_epoch));

        // New epoch invalidates the SD book CTA (ResumeBook -> ChooseFromLibrary).
        let new_epoch = crate::LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 2,
        };
        let home_changed = home.apply_library_event(ctx, new_epoch);
        assert_eq!(
            home_changed.touch_home_continue(),
            TouchHomeContinue::ChooseFromLibrary
        );
        assert!(library_event_affects_view(&home, &home_changed, &new_epoch));

        // Settings back label switches from "back" (Reading) to "home" when stale.
        let mut settings = home;
        settings.view = AppView::Settings;
        settings.settings_return_origin = ReturnOrigin::Reading;
        assert_eq!(
            settings.touch_effective_return_origin(),
            ReturnOrigin::Reading
        );
        let settings_same = settings.apply_library_event(ctx, same_epoch);
        assert!(!library_event_affects_view(
            &settings,
            &settings_same,
            &same_epoch
        ));
        let settings_changed = settings.apply_library_event(ctx, new_epoch);
        assert_eq!(
            settings_changed.touch_effective_return_origin(),
            ReturnOrigin::Home
        );
        assert!(library_event_affects_view(
            &settings,
            &settings_changed,
            &new_epoch
        ));
    }
}
