use crate::input;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::peripherals::LPWR;
use esp_hal::rtc_cntl::sleep::{LowPower, RtcSleepConfig};
use fw_common::{
    power_activity_snapshot, signal_sleep_cancelled, AppView, DisplayCommand,
    PowerActivitySnapshot, PowerEvent, SleepResume, SleepTrigger, WakeKeyGate, WakeKeyStep,
    DISPLAY_COMMANDS, POWER_EVENTS,
};

const fn idle_timeout(view: AppView) -> Duration {
    Duration::from_secs(app_core::idle_timeout_secs(view))
}

#[embassy_executor::task]
pub async fn run(mut lpwr: LPWR<'static>) {
    esp_println::println!("s3-power: started");
    let mut idle = idle_timeout(AppView::Home);
    let mut deadline = Instant::now() + idle;
    let mut sleep_generation: u32 = 0;
    let mut seen_activity = power_activity_snapshot();
    // The activity at the last deferral that got a line. Every new contact is
    // activity, so a contact gets one line however long it defers the sleep.
    let mut logged_deferral = None;
    let mut refusal_logged = false;

    loop {
        match select(POWER_EVENTS.receive(), Timer::at(deadline)).await {
            Either::First(event) => match event {
                PowerEvent::Activity(view, seq) => {
                    // A queued event can already be represented in the
                    // snapshot after canceled sleep. Ignore its idle tier
                    // unless its sequence is genuinely new.
                    if let Some(updated) = seen_activity.accept_ui(seq, view) {
                        seen_activity = updated;
                        idle = idle_timeout(view);
                        deadline = Instant::now() + idle;
                    }
                }
                PowerEvent::BrowserActivity(seq) => {
                    if let Some(updated) = seen_activity.accept_browser(seq) {
                        seen_activity = updated;
                        idle = idle_timeout(AppView::Wireless);
                        deadline = Instant::now() + idle;
                    }
                }
                PowerEvent::SleepNow {
                    ui_seq,
                    browser_seq,
                } => {
                    if wake_would_leave_slot(&mut refusal_logged) {
                        deadline = Instant::now() + idle;
                        continue;
                    }
                    sleep_generation = sleep_generation.wrapping_add(1);
                    let res = enter_sleep(
                        sleep_generation,
                        SleepTrigger::Explicit,
                        idle,
                        PowerActivitySnapshot::for_sleep_request(ui_seq, browser_seq),
                    );
                    match res.await {
                        SleepOutcome::Continue(new_idle) => {
                            let latest = power_activity_snapshot();
                            // A cancellation may consume only the older of
                            // several activities. Derive the leash from the
                            // latest activity before acknowledging the batch.
                            idle = idle_after_sleep(seen_activity, latest, new_idle);
                            seen_activity = latest;
                            deadline = Instant::now() + idle;
                        }
                        SleepOutcome::DeepSleep {
                            activity_before_sleep,
                            trigger,
                        } => {
                            let (returned_lpwr, new_idle) =
                                deep_sleep(lpwr, sleep_generation, trigger, activity_before_sleep)
                                    .await;
                            lpwr = returned_lpwr;
                            let latest = power_activity_snapshot();
                            idle = idle_after_sleep(activity_before_sleep, latest, new_idle);
                            seen_activity = latest;
                            deadline = Instant::now() + idle;
                        }
                    }
                }
                PowerEvent::DisplaySettled
                | PowerEvent::DisplayAsleep(_)
                | PowerEvent::DisplayRefreshFailed
                | PowerEvent::DisplaySleepFailed(_) => {}
            },
            Either::Second(()) => {
                let latest = power_activity_snapshot();
                if let Some(reason) = seen_activity.cancellation_since(latest, SleepTrigger::Idle) {
                    idle = match reason {
                        SleepResume::Activity(view) => idle_timeout(view),
                        _ => idle_timeout(AppView::Wireless),
                    };
                    seen_activity = latest;
                    deadline = Instant::now() + idle;
                    continue;
                }
                if fw_common::upload::UPLOAD_IN_FLIGHT.load(portable_atomic::Ordering::SeqCst) {
                    esp_println::println!("s3-power: idle timeout deferred; upload in flight");
                    idle = idle_timeout(AppView::Wireless);
                    deadline = Instant::now() + idle;
                    continue;
                }
                if fw_common::sleep_vetoed_by_touch(SleepTrigger::Idle) {
                    if logged_deferral != Some(seen_activity) {
                        logged_deferral = Some(seen_activity);
                        esp_println::println!(
                            "s3-power: idle timeout deferred; touch contact active"
                        );
                    }
                    deadline = Instant::now() + Duration::from_millis(250);
                    continue;
                }
                #[cfg(feature = "bench-selftest")]
                if fw_common::bench_selftest::sleep_run_is_over() {
                    deadline = Instant::now() + idle;
                    continue;
                }
                if wake_would_leave_slot(&mut refusal_logged) {
                    deadline = Instant::now() + idle;
                    continue;
                }
                if fw_common::sleep_through_type_sheet(seen_activity) {
                    esp_println::println!("s3-power: idle timeout closes the type sheet");
                    deadline = Instant::now() + Duration::from_secs(1);
                    continue;
                }
                esp_println::println!("s3-power: idle timeout");
                sleep_generation = sleep_generation.wrapping_add(1);
                match enter_sleep(sleep_generation, SleepTrigger::Idle, idle, seen_activity).await {
                    SleepOutcome::Continue(new_idle) => {
                        let latest = power_activity_snapshot();
                        idle = idle_after_sleep(seen_activity, latest, new_idle);
                        seen_activity = latest;
                        deadline = Instant::now() + idle;
                    }
                    SleepOutcome::DeepSleep {
                        activity_before_sleep,
                        trigger,
                    } => {
                        let (returned_lpwr, new_idle) =
                            deep_sleep(lpwr, sleep_generation, trigger, activity_before_sleep)
                                .await;
                        lpwr = returned_lpwr;
                        let latest = power_activity_snapshot();
                        idle = idle_after_sleep(activity_before_sleep, latest, new_idle);
                        seen_activity = latest;
                        deadline = Instant::now() + idle;
                    }
                }
            }
        }
    }
}

enum SleepOutcome {
    Continue(Duration),
    DeepSleep {
        activity_before_sleep: PowerActivitySnapshot,
        trigger: SleepTrigger,
    },
}

/// Whether to stay awake because a wake may not come back to this firmware. The
/// log says so once.
fn wake_would_leave_slot(logged: &mut bool) -> bool {
    if crate::ota_update::wake_keeps_slot() {
        return false;
    }
    if !*logged {
        *logged = true;
        esp_println::println!("s3-power: no deep sleep; the running slot is not confirmed valid");
    }
    true
}

/// If multiple notifications accumulated during a sleep handshake, use the
/// latest producer-observed activity rather than the first queued event.
fn idle_after_sleep(
    before: PowerActivitySnapshot,
    latest: PowerActivitySnapshot,
    fallback: Duration,
) -> Duration {
    match before.cancellation_since(latest, SleepTrigger::Idle) {
        Some(SleepResume::Activity(view)) => idle_timeout(view),
        Some(SleepResume::BrowserActivity) => idle_timeout(AppView::Wireless),
        _ => fallback,
    }
}

async fn enter_sleep(
    generation: u32,
    mut trigger: SleepTrigger,
    fallback_idle: Duration,
    mut activity_before_sleep: PowerActivitySnapshot,
) -> SleepOutcome {
    esp_println::println!("s3-power: display sleep gen={}", generation);
    // The explicit request uses the activity stamp captured by the app when
    // Power was pressed, not a snapshot taken after waiting for queue space.
    DISPLAY_COMMANDS
        .send(DisplayCommand::Sleep {
            generation,
            trigger,
        })
        .await;

    loop {
        match POWER_EVENTS.receive().await {
            PowerEvent::DisplayAsleep(acked) if acked == generation => {
                // Activity may arrive even when its notification cannot fit
                // in POWER_EVENTS. The snapshot must outrank the sleep ack.
                if let Some(reason) =
                    activity_before_sleep.cancellation_since(power_activity_snapshot(), trigger)
                {
                    signal_sleep_cancelled(generation, reason);
                    let idle = match reason {
                        SleepResume::Activity(view) => idle_timeout(view),
                        _ => idle_timeout(AppView::Wireless),
                    };
                    return SleepOutcome::Continue(idle);
                }
                if fw_common::sleep_vetoed_by_touch(trigger) {
                    let view = power_activity_snapshot().ui_view();
                    let reason = SleepResume::Activity(view);
                    signal_sleep_cancelled(generation, reason);
                    return SleepOutcome::Continue(idle_timeout(view));
                }
                esp_println::println!("s3-power: deep sleep gen={}", generation);
                return SleepOutcome::DeepSleep {
                    activity_before_sleep,
                    trigger,
                };
            }
            PowerEvent::Activity(view, seq) => {
                if activity_before_sleep.accept_ui(seq, view).is_some() {
                    signal_sleep_cancelled(generation, SleepResume::Activity(view));
                    return SleepOutcome::Continue(idle_timeout(view));
                }
            }
            PowerEvent::BrowserActivity(seq) if trigger == SleepTrigger::Idle => {
                if activity_before_sleep.accept_browser(seq).is_some() {
                    signal_sleep_cancelled(generation, SleepResume::BrowserActivity);
                    return SleepOutcome::Continue(idle_timeout(AppView::Wireless));
                }
            }
            PowerEvent::DisplaySleepFailed(acked) if acked == generation => {
                esp_println::println!("s3-power: display sleep failed; staying awake");
                return SleepOutcome::Continue(fallback_idle);
            }
            PowerEvent::SleepNow {
                ui_seq,
                browser_seq,
            } => {
                // A later explicit Power press supersedes an idle request.
                // Inputs preceding the press must not cancel its intent.
                trigger = SleepTrigger::Explicit;
                activity_before_sleep =
                    PowerActivitySnapshot::for_sleep_request(ui_seq, browser_seq);
            }
            PowerEvent::DisplayAsleep(_)
            | PowerEvent::DisplaySleepFailed(_)
            | PowerEvent::DisplayRefreshFailed
            | PowerEvent::DisplaySettled
            | PowerEvent::BrowserActivity(_) => {}
        }
    }
}

/// The panel is already asleep, but wake-pin handoff and Power release can
/// take arbitrarily long. Continue monitoring other input until the final
/// generation check. If activity arrived, restore the display and return the
/// wake pins so the input task can resume normal operation.
async fn deep_sleep(
    lpwr: LPWR<'static>,
    generation: u32,
    trigger: SleepTrigger,
    activity_before_sleep: PowerActivitySnapshot,
) -> (LPWR<'static>, Duration) {
    let mut wake = input::take_wake_pins().await;

    let mut key = WakeKeyGate::new(trigger);
    loop {
        // Keep input_task polling other buttons and touch throughout this interval;
        // only the wake/power-rail GPIO handles are loaned.
        loop {
            match key.sample(wake.power_is_pressed()) {
                WakeKeyStep::Released => break,
                WakeKeyStep::Cancel => return cancel_for_wake_key(lpwr, generation, wake).await,
                WakeKeyStep::Wait => {}
            }
            if let Some(reason) =
                activity_before_sleep.cancellation_since(power_activity_snapshot(), trigger)
            {
                esp_println::println!(
                    "s3-sleep: gen={} cancelled while waiting for Power ({:?})",
                    generation,
                    reason
                );
                signal_sleep_cancelled(generation, reason);
                input::return_wake_pins(wake).await;
                let idle = match reason {
                    SleepResume::Activity(view) => idle_timeout(view),
                    _ => idle_timeout(AppView::Wireless),
                };
                return (lpwr, idle);
            }
            if fw_common::sleep_vetoed_by_touch(trigger) {
                let view = power_activity_snapshot().ui_view();
                esp_println::println!(
                    "s3-sleep: gen={} cancelled while waiting for Power (touch contact)",
                    generation
                );
                signal_sleep_cancelled(generation, SleepResume::Activity(view));
                input::return_wake_pins(wake).await;
                return (lpwr, idle_timeout(view));
            }
            Timer::after_millis(WakeKeyGate::POLL_MS).await;
        }

        // Wait for the input task to poll touch/buttons and sample raw nav-button
        // levels. Two 15ms debounce samples are not guaranteed by a fixed 20ms
        // grace period; the acknowledgement fences the producer before the final
        // snapshot. Nothing may await between that check and sleep_deep().
        input::fence_input_before_sleep().await;
        if let Some(reason) =
            activity_before_sleep.cancellation_since(power_activity_snapshot(), trigger)
        {
            esp_println::println!(
                "s3-sleep: gen={} cancelled after wake-pin handoff ({:?})",
                generation,
                reason
            );
            signal_sleep_cancelled(generation, reason);
            input::return_wake_pins(wake).await;
            let idle = match reason {
                SleepResume::Activity(view) => idle_timeout(view),
                _ => idle_timeout(AppView::Wireless),
            };
            return (lpwr, idle);
        }
        if fw_common::sleep_vetoed_by_touch(trigger) {
            let view = power_activity_snapshot().ui_view();
            esp_println::println!(
                "s3-sleep: gen={} cancelled after wake-pin handoff (touch contact)",
                generation
            );
            signal_sleep_cancelled(generation, SleepResume::Activity(view));
            input::return_wake_pins(wake).await;
            return (lpwr, idle_timeout(view));
        }

        match key.sample(wake.power_is_pressed()) {
            WakeKeyStep::Released => break,
            WakeKeyStep::Cancel => return cancel_for_wake_key(lpwr, generation, wake).await,
            // The key went down again during the fence. Input stays parked until it
            // has the pins back, so return them and start the wait over.
            WakeKeyStep::Wait => {
                input::return_wake_pins(wake).await;
                wake = input::take_wake_pins().await;
            }
        }
    }

    // Configure the wake source before shutting down rails or holding pads;
    // never enter deep sleep without a working Power-button wake path.
    if crate::board::prepare_deep_sleep(&mut wake).is_err() {
        signal_sleep_cancelled(generation, SleepResume::PowerButton);
        input::return_wake_pins(wake).await;
        return (lpwr, idle_timeout(AppView::Home));
    }

    esp_println::println!("s3-sleep: entering deep sleep");
    esp_println::Printer::write_bytes(b"");

    let mut low_power = LowPower::new(lpwr);
    #[cfg(feature = "bench-selftest")]
    low_power.set_wakeup_deadline(
        esp_hal::time::Instant::now()
            + esp_hal::time::Duration::from_secs(crate::bench_selftest::SLEEP_WAKE_AFTER.as_secs()),
    );
    low_power.sleep_deep(RtcSleepConfig::deep());
}

/// The input task starts over with the key when it gets the pins back, so the
/// press that ends up here does nothing else.
async fn cancel_for_wake_key(
    lpwr: LPWR<'static>,
    generation: u32,
    wake: crate::board::WakePins,
) -> (LPWR<'static>, Duration) {
    esp_println::println!("s3-sleep: gen={} cancelled by Power", generation);
    let view = power_activity_snapshot().ui_view();
    signal_sleep_cancelled(generation, SleepResume::PowerButton);
    input::return_wake_pins(wake).await;
    (lpwr, idle_timeout(view))
}
