use core::sync::atomic::{AtomicU32, Ordering};

use app_core::touch::{EdgeSlideEvent, EdgeSlideKind, UiAction};
use app_core::{
    physical_key_for, AppView, Button, DisplayOrientation, FrontButtons, InputEvent, RenderRequest,
};
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Instant, Timer};
use fw_common::board::TouchPollResult;
use fw_common::touch_input::{TouchPollController, TouchPollOutcome};
use hal_ext::gt911::{HomeKeyEvent, HomeKeyTracker};
use static_cell::ConstStaticCell;

use crate::board::{self, InputHardware, WakePins};

#[derive(Clone, Copy)]
struct PhysicalButtonContext {
    view: AppView,
    orientation: DisplayOrientation,
    front_buttons: FrontButtons,
    input_model: app_core::UiInputModel,
}

const DEFAULT_PHYSICAL_CONTEXT: u32 = pack_physical_context(PhysicalButtonContext {
    view: AppView::Home,
    orientation: DisplayOrientation::PortraitButtonsLeft,
    front_buttons: FrontButtons::PagesRight,
    input_model: board::INPUT_MODEL,
});
static PHYSICAL_BUTTON_CONTEXT: AtomicU32 = AtomicU32::new(DEFAULT_PHYSICAL_CONTEXT);

const fn pack_physical_context(ctx: PhysicalButtonContext) -> u32 {
    let view_bits = match ctx.view {
        AppView::Home => 0,
        AppView::Library => 1,
        AppView::Reading => 2,
        AppView::Chapters => 3,
        AppView::Wireless => 4,
        AppView::Settings => 5,
    };
    let orient_bits = match ctx.orientation {
        DisplayOrientation::LandscapeButtonsBottom => 0,
        DisplayOrientation::LandscapeButtonsTop => 1,
        DisplayOrientation::PortraitButtonsLeft => 2,
        DisplayOrientation::PortraitButtonsRight => 3,
    };
    let front_bits = match ctx.front_buttons {
        FrontButtons::PagesRight => 0,
        FrontButtons::PagesLeft => 1,
    };
    let input_bits = match ctx.input_model {
        app_core::UiInputModel::BezelKeys => 0,
        app_core::UiInputModel::TouchFirst => 1,
    };
    view_bits | (orient_bits << 4) | (front_bits << 8) | (input_bits << 9)
}

fn unpack_physical_context(bits: u32) -> PhysicalButtonContext {
    let view = match bits & 0xF {
        1 => AppView::Library,
        2 => AppView::Reading,
        3 => AppView::Chapters,
        4 => AppView::Wireless,
        5 => AppView::Settings,
        _ => AppView::Home,
    };
    let orientation = match (bits >> 4) & 0xF {
        0 => DisplayOrientation::LandscapeButtonsBottom,
        1 => DisplayOrientation::LandscapeButtonsTop,
        3 => DisplayOrientation::PortraitButtonsRight,
        _ => DisplayOrientation::PortraitButtonsLeft,
    };
    let front_buttons = if ((bits >> 8) & 1) == 1 {
        FrontButtons::PagesLeft
    } else {
        FrontButtons::PagesRight
    };
    let input_model = if ((bits >> 9) & 1) == 1 {
        app_core::UiInputModel::TouchFirst
    } else {
        app_core::UiInputModel::BezelKeys
    };
    PhysicalButtonContext {
        view,
        orientation,
        front_buttons,
        input_model,
    }
}

pub fn set_physical_button_context(request: &RenderRequest) {
    PHYSICAL_BUTTON_CONTEXT.store(
        pack_physical_context(PhysicalButtonContext {
            view: request.view,
            orientation: request.orientation,
            front_buttons: request.front_keys.front_buttons(),
            input_model: request.input_model,
        }),
        Ordering::Relaxed,
    );
}

static WAKE_PIN_REQUESTS: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static WAKE_PIN_HANDOFF: Channel<CriticalSectionRawMutex, WakePins, 1> = Channel::new();
static WAKE_PIN_RETURN: Channel<CriticalSectionRawMutex, WakePins, 1> = Channel::new();
static SLEEP_INPUT_FENCE_REQUESTS: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static SLEEP_INPUT_FENCE_ACKS: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();

pub async fn take_wake_pins() -> WakePins {
    WAKE_PIN_REQUESTS.send(()).await;
    WAKE_PIN_HANDOFF.receive().await
}

/// Give ownership back after a canceled sleep handshake. The input task stays
/// alive while the pins are on loan so other buttons and touch still
/// contribute producer-side activity before the final sleep decision.
pub async fn return_wake_pins(pins: WakePins) {
    WAKE_PIN_RETURN.send(pins).await;
}

/// Require a fresh input-task poll before the power task's final generation
/// check. Unlike a fixed delay, this acknowledgement is issued only after
/// Home/touch polling and a raw (pre-debounce) page-button check complete.
pub async fn fence_input_before_sleep() {
    SLEEP_INPUT_FENCE_REQUESTS.send(()).await;
    SLEEP_INPUT_FENCE_ACKS.receive().await;
}

const POLL_PERIOD_MS: u64 = 15;
const FALLBACK_BATTERY_MV: u16 = 0;
const FALLBACK_BATTERY_SOC: u8 = 100;

fn send_input_event(event: InputEvent) {
    if fw_common::INPUT_EVENTS.try_send(event).is_ok() {
        return;
    }
    // Never evict a pending button or touch event just to publish battery telemetry.
    if matches!(event, InputEvent::Sample { button: None, .. }) {
        return;
    }
    let _ = fw_common::INPUT_EVENTS.try_receive();
    if fw_common::INPUT_EVENTS.try_send(event).is_err() {
        esp_println::println!("s3-input: event queue full");
    }
}

#[cfg(feature = "bench-selftest")]
pub(crate) fn log_injected_input(button: Button, action: Button) {
    bench_log!(
        "bench: input button={:?} action={:?} aux={} nav={} page_raw={} t_ms={}",
        Some(button),
        action,
        2000,
        0,
        0,
        embassy_time::Instant::now().as_millis(),
    );
}

fn emit_sample(
    button: Option<Button>,
    battery_mv: u16,
    battery_percent: u8,
    record_activity: bool,
) {
    if button.is_some() {
        bench_log!(
            "bench: input button={:?} aux={} nav={} page_raw={} t_ms={}",
            button,
            battery_mv,
            0,
            0,
            embassy_time::Instant::now().as_millis(),
        );
        fw_common::note_button_press();
        if record_activity && button != Some(Button::Power) {
            // Power requests sleep; page/navigation input cancels it.
            // Home is counted on raw press, before its delayed classifier.
            let view =
                unpack_physical_context(PHYSICAL_BUTTON_CONTEXT.load(Ordering::Relaxed)).view;
            fw_common::note_physical_input_activity(view);
        }
    }
    send_input_event(InputEvent::Sample {
        button,
        battery_percent,
    });
}

fn emit_button(button: Button, last_battery: Option<(u16, u8)>) {
    let (mv, soc) = last_battery.unwrap_or((FALLBACK_BATTERY_MV, FALLBACK_BATTERY_SOC));
    emit_sample(Some(button), mv, soc, true);
}

fn emit_home_single_tap(ctx: PhysicalButtonContext, last_battery: Option<(u16, u8)>) -> bool {
    let (mv, soc) = last_battery.unwrap_or((FALLBACK_BATTERY_MV, FALLBACK_BATTERY_SOC));
    if ctx.input_model == app_core::UiInputModel::TouchFirst {
        esp_println::println!(
            "s3-touch: home_key touch_first home_tap view={:?}",
            ctx.view
        );
        fw_common::note_button_press();
        // The Home press itself was already recorded by the GT911 poll.
        send_input_event(InputEvent::home_tap(soc));
        return true;
    }
    if let Some(button) =
        physical_key_for(ctx.view, ctx.orientation, ctx.front_buttons, Button::Back)
    {
        esp_println::println!(
            "s3-touch: home_key view={:?} orient={:?} btn={:?}",
            ctx.view,
            ctx.orientation,
            button
        );
        // The Home press itself was already recorded by the GT911 poll.
        emit_sample(Some(button), mv, soc, false);
        return true;
    }
    false
}

fn emit_toggle_frontlight(last_battery: Option<(u16, u8)>) {
    fw_common::note_button_press();
    // Both Home presses were recorded before classification. Do not create
    // a new activity generation when the delayed double-tap resolves.
    let (_, soc) = last_battery.unwrap_or((FALLBACK_BATTERY_MV, FALLBACK_BATTERY_SOC));
    esp_println::println!("s3-touch: home_key double_tap toggle_frontlight");
    send_input_event(InputEvent::ToggleFrontlight {
        battery_percent: soc,
    });
}

fn emit_touch_action(view: AppView, action: UiAction, frame_epoch: u32) {
    let _ = fw_common::dispatch_touch_action(view, action, frame_epoch, |event| {
        send_input_event(event);
        true
    });
}

fn publish_edge_slide(event: Option<EdgeSlideEvent>) {
    if let Some(ev) = event {
        if fw_common::publish_edge_slide_event(ev) {
            fw_common::note_button_press();
        }
    }
}

#[embassy_executor::task]
pub async fn run(hw: InputHardware) {
    let (mut runtime, mut last_battery) =
        hw.init(|mv, soc| emit_sample(None, mv, soc, false)).await;

    let mut home_key = HomeKeyTracker::new();
    static TOUCH_CONTROLLER: ConstStaticCell<TouchPollController> =
        ConstStaticCell::new(TouchPollController::new());
    let touch_ctrl = TOUCH_CONTROLLER.take();
    // Set from the answer to a sleep fence until the wake pins come back.
    let mut fenced = false;

    loop {
        let mut fence_requested = false;
        if runtime.has_wake_pins() {
            if let Either::First(()) = select(
                WAKE_PIN_REQUESTS.receive(),
                Timer::after_millis(POLL_PERIOD_MS),
            )
            .await
            {
                // A pending Home press was already counted at touch-down.
                // Keep its classification state: a canceled handoff must
                // resume polling without inventing or losing a Home action.
                WAKE_PIN_HANDOFF.send(runtime.take_wake_pins()).await;
                continue;
            }
        } else if fenced {
            // Deep sleep can start at any moment and would cut a transfer short,
            // which can leave a bus line low until the next boot. So use no bus
            // until the power task calls the sleep off.
            runtime.return_wake_pins(WAKE_PIN_RETURN.receive().await);
            fenced = false;
            continue;
        } else {
            match select3(
                WAKE_PIN_RETURN.receive(),
                SLEEP_INPUT_FENCE_REQUESTS.receive(),
                Timer::after_millis(POLL_PERIOD_MS),
            )
            .await
            {
                Either3::First(pins) => {
                    runtime.return_wake_pins(pins);
                    continue;
                }
                Either3::Second(()) => fence_requested = true,
                Either3::Third(()) => {}
            }
        }
        if fence_requested {
            // Finish any clock write now. Deep sleep restarts the firmware
            // and drops a held one, and the bus work has to come before the
            // last touch sample.
            runtime.finish_clock_write().await;
        }

        let phys_ctx = unpack_physical_context(PHYSICAL_BUTTON_CONTEXT.load(Ordering::Relaxed));
        let poll_now_ms = Instant::now().as_millis() as u32;
        let phys_poll = runtime.poll_buttons();
        if phys_poll.power_pressed {
            publish_edge_slide(touch_ctrl.cancel_for_physical_input(true, poll_now_ms));
            fw_common::set_touch_contact_veto(false);
            if home_key.flush_pending() {
                emit_home_single_tap(phys_ctx, last_battery);
            }
            emit_button(Button::Power, last_battery);
        }
        for button in phys_poll.emitted_buttons() {
            publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, poll_now_ms));
            fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
            if home_key.flush_pending() {
                emit_home_single_tap(phys_ctx, last_battery);
            }
            emit_button(button, last_battery);
        }

        let pre_meta = fw_common::published_touch_frame_meta();
        let poll_res = runtime.poll_touch().await;
        let now_ms = Instant::now().as_millis() as u32;
        // A `remote` bench session's scripted finger stands in for the
        // controller's report. Its point is already in frame coordinates,
        // so it skips the digitizer's mounting transform below.
        #[cfg(feature = "bench-selftest")]
        let (poll_res, scripted) = {
            use fw_common::bench_remote::SyntheticTouch;
            use fw_common::board::TouchSample;
            match fw_common::bench_remote::poll_touch(now_ms) {
                SyntheticTouch::None => (poll_res, false),
                SyntheticTouch::Down(point) => (
                    TouchPollResult::Sample(TouchSample {
                        count: 1,
                        raw_point: Some(point),
                        home_key: false,
                    }),
                    true,
                ),
                SyntheticTouch::Lift => (
                    TouchPollResult::Sample(TouchSample {
                        count: 0,
                        raw_point: None,
                        home_key: false,
                    }),
                    true,
                ),
                SyntheticTouch::Cancel => {
                    publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                    fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                    (
                        TouchPollResult::Sample(TouchSample {
                            count: 0,
                            raw_point: None,
                            home_key: false,
                        }),
                        true,
                    )
                }
            }
        };
        let post_meta = fw_common::published_touch_frame_meta();
        let post_phys_ctx =
            unpack_physical_context(PHYSICAL_BUTTON_CONTEXT.load(Ordering::Relaxed));

        match poll_res {
            TouchPollResult::Sample(sample) => {
                let sample_home = board::HAS_HOME_KEY && sample.home_key;
                let begins_press = home_key.begins_press(sample_home);
                if begins_press {
                    // Record physical interaction at press down, not when
                    // SingleTap/DoubleTap resolves 350ms later, and cancel
                    // any conflicting active touchscreen gesture.
                    publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                    fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                    fw_common::note_button_press();
                    fw_common::note_physical_input_activity(post_phys_ctx.view);
                }
                let home_event = home_key.update(sample_home, now_ms);
                // Home does nothing over the repagination note. The new page
                // may be up by the time the tap is known, and it was not the
                // page pressed.
                if begins_press && fw_common::type_relayout_work_pending() {
                    home_key.ignore_press();
                }
                let home_resolved = match home_event {
                    HomeKeyEvent::SingleTap => emit_home_single_tap(post_phys_ctx, last_battery),
                    HomeKeyEvent::DoubleTap => {
                        if board::HAS_FRONTLIGHT {
                            emit_toggle_frontlight(last_battery);
                            true
                        } else {
                            false
                        }
                    }
                    HomeKeyEvent::None => false,
                };
                let home_active = home_resolved || home_key.is_pressed();
                if home_active {
                    publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                    fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                }

                let outcome = if sample.count > 1 {
                    touch_ctrl.on_multi_contact(now_ms)
                } else {
                    touch_ctrl.on_sample(
                        sample.raw_point,
                        now_ms,
                        pre_meta,
                        post_meta,
                        fw_common::snapshot_touch_frame,
                        #[cfg(not(feature = "bench-selftest"))]
                        board::map_touch_point,
                        #[cfg(feature = "bench-selftest")]
                        |orientation, raw| {
                            if scripted {
                                raw
                            } else {
                                board::map_touch_point(orientation, raw)
                            }
                        },
                    )
                };
                // A contact started or continued while Home is held (or
                // resolved) is conflicting too. Keep its physical veto
                // but suppress its gesture until a clean lift.
                if home_active {
                    publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                    if let Some(ev) = outcome.edge_slide {
                        if matches!(ev.kind, EdgeSlideKind::End(_)) {
                            publish_edge_slide(Some(ev));
                        }
                    }
                }
                // On lift/timeout keep the old veto until any terminal
                // has been published. On down, arm it immediately.
                if touch_ctrl.contact_veto() {
                    fw_common::set_touch_contact_veto(true);
                }
                let touch_view = outcome.activity_view.unwrap_or(post_phys_ctx.view);
                if outcome.record_physical_activity {
                    fw_common::note_button_press();
                    fw_common::note_physical_input_activity(touch_view);
                }
                if !home_active {
                    if let Some(ev) = outcome.edge_slide {
                        if !matches!(
                            ev.kind,
                            EdgeSlideKind::End(app_core::touch::EdgeSlideEndReason::Canceled(_))
                        ) && home_key.flush_pending()
                            && emit_home_single_tap(post_phys_ctx, last_battery)
                        {
                            let _ = touch_ctrl.cancel_for_physical_input(false, now_ms);
                            fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                        } else {
                            publish_edge_slide(Some(ev));
                        }
                    }
                }
                fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                if let Some((action, frame_epoch)) = outcome.action {
                    if !home_active {
                        if home_key.flush_pending()
                            && emit_home_single_tap(post_phys_ctx, last_battery)
                        {
                            publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                            fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                        } else {
                            #[cfg(feature = "bench-selftest")]
                            fw_common::bench_remote::note_touch_action();
                            emit_touch_action(touch_view, action, frame_epoch);
                            if !board::LOGS_GESTURES {
                                bench_log!("s3-touch: action={:?} epoch={}", action, frame_epoch);
                            }
                        }
                    }
                }
                // A print can block, so the action goes first.
                runtime.log_touch(
                    post_phys_ctx.view,
                    post_phys_ctx.orientation,
                    poll_res,
                    &outcome,
                );
            }
            TouchPollResult::NoReport => {
                let home_resolved = board::HAS_HOME_KEY
                    && home_key.tick(now_ms) == HomeKeyEvent::SingleTap
                    && emit_home_single_tap(post_phys_ctx, last_battery);
                let home_active = home_resolved || home_key.is_pressed();
                if home_active {
                    publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                    fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                }
                let outcome = touch_ctrl.on_no_report(now_ms, pre_meta, post_meta);
                if !home_active {
                    publish_edge_slide(outcome.edge_slide);
                } else if let Some(ev) = outcome.edge_slide {
                    if matches!(ev.kind, EdgeSlideKind::End(_)) {
                        publish_edge_slide(Some(ev));
                    }
                }
                fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                if let Some((action, frame_epoch)) = outcome.action {
                    if !home_active {
                        if home_key.flush_pending()
                            && emit_home_single_tap(post_phys_ctx, last_battery)
                        {
                            publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                            fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                        } else {
                            #[cfg(feature = "bench-selftest")]
                            fw_common::bench_remote::note_touch_action();
                            emit_touch_action(touch_ctrl.active_view(), action, frame_epoch);
                            if !board::LOGS_GESTURES {
                                bench_log!(
                                    "s3-touch: hold action={:?} epoch={}",
                                    action,
                                    frame_epoch
                                );
                            }
                        }
                    }
                }
                runtime.log_touch(
                    post_phys_ctx.view,
                    post_phys_ctx.orientation,
                    poll_res,
                    &outcome,
                );
            }
            TouchPollResult::TransportError => {
                runtime.log_touch(
                    post_phys_ctx.view,
                    post_phys_ctx.orientation,
                    poll_res,
                    &TouchPollOutcome::NONE,
                );
                publish_edge_slide(touch_ctrl.on_transport_error(pre_meta, post_meta));
                let home_resolved =
                    board::HAS_HOME_KEY && home_key.tick(now_ms) == HomeKeyEvent::SingleTap;
                if home_resolved || home_key.is_pressed() {
                    // A retained packet must not survive a conflicting
                    // Home action merely because this poll failed.
                    publish_edge_slide(touch_ctrl.cancel_for_physical_input(false, now_ms));
                }
                fw_common::set_touch_contact_veto(touch_ctrl.contact_veto());
                if home_resolved {
                    emit_home_single_tap(post_phys_ctx, last_battery);
                }
            }
            TouchPollResult::Unavailable => {}
        }

        if let Some((mv, soc)) = runtime.poll_telemetry(last_battery).await {
            last_battery = Some((mv, soc));
            emit_sample(None, mv, soc, false);
        }
        if !fence_requested {
            runtime.poll_clock().await;
        }

        if fence_requested {
            // A freshly pressed page button may not yet have reached the
            // second 15ms debounce sample. Check the raw levels immediately
            // before acknowledging the poll instead of waiting for an event.
            if runtime.any_nav_raw_pressed() {
                fw_common::note_physical_input_activity(phys_ctx.view);
            }
            runtime.pause_touch();
            SLEEP_INPUT_FENCE_ACKS.send(()).await;
            fenced = true;
        }
    }
}
