//! One device with one book on its card: the firmware's app task and the
//! display loop, moved along by the page's clock.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Waker};

use app_core::touch::{EdgeSlideEvent, TouchPoint, UiAction};
use app_core::{AppView, Button, InputEvent, PowerEvent, SleepResume, SleepTrigger, UiInputModel};
use embassy_time::{Duration, Instant, MockDriver};
use fw_common::touch_input::{TouchPollController, TouchPollOutcome};
use fw_common::{DISPLAY_COMMANDS, INPUT_EVENTS, POWER_EVENTS, SYNC_COMMANDS, SYNC_EVENTS};
use reader_cache::store::ReaderFault;

use crate::card::RamCard;
use crate::display::{self, Panel};

const BATTERY_PERCENT: u8 = 87;
/// How much device time one [`Device::open_step`] covers.
const OPEN_STEP_MS: u64 = 50;
/// Device time after which an open that has shown nothing is given up. The
/// clock stands still while a step reads the book, so even a long book is on
/// the panel well inside this. A file the Library does not list never is.
const OPEN_LIMIT_MS: u64 = 2 * 60 * 1000;
/// A tab in the background gets no frames, and catching up on hours of them
/// would do nothing but run timers.
const MAX_TICK_MS: f64 = 1000.0;

type Task = Pin<Box<dyn Future<Output = ()>>>;

/// How an open is going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opening {
    Working,
    /// The book's own page is on the panel.
    Open,
    /// The panel says why the book did not open.
    Refused(ReaderFault),
    GaveUp,
}

pub struct Device {
    tasks: [Task; 2],
    panel: Rc<RefCell<Panel>>,
    touch: TouchPollController,
    /// The finger on the glass, in the frame's own coordinates.
    contact: Option<TouchPoint>,
    page_clock_ms: Option<f64>,
    started: Instant,
    /// The step of the walk from Home to the book that was last asked for.
    asked: Option<AppView>,
    sleeps: u32,
}

impl Device {
    /// Switch on over `card`. The channels behind the tasks are statics, so
    /// there is one device to a module.
    pub fn switch_on(card: RamCard, input_model: UiInputModel, frontlight: bool) -> Self {
        let panel = Rc::new(RefCell::new(Panel::new()));
        let mut device = Self {
            tasks: [
                Box::pin(fw_common::app::run_with_input_model(
                    None,
                    frontlight,
                    false,
                    input_model,
                )),
                Box::pin(display::run(card, panel.clone())),
            ],
            panel,
            touch: TouchPollController::new(),
            contact: None,
            page_clock_ms: None,
            started: Instant::now(),
            asked: None,
            sleeps: 0,
        };
        device.send(InputEvent::Sample {
            button: None,
            battery_percent: BATTERY_PERCENT,
        });
        device.advance(0);
        device
    }

    pub fn panel(&self) -> std::cell::Ref<'_, Panel> {
        self.panel.borrow()
    }

    /// Walk from Home to the book as a reader would, a step at a time.
    pub fn open_step(&mut self) -> Opening {
        self.advance(OPEN_STEP_MS);
        let (shown, shows_page, fault) = {
            let panel = self.panel();
            (panel.shown.map(|r| r.view), panel.shows_page, panel.fault)
        };
        if shown == Some(AppView::Reading) && self.asked == Some(AppView::Library) {
            if let Some(fault) = fault {
                return Opening::Refused(fault);
            }
            if shows_page {
                return Opening::Open;
            }
        }
        let next = match shown {
            Some(AppView::Home) => Some((AppView::Home, UiAction::OpenView(AppView::Library))),
            Some(AppView::Library) => Some((
                AppView::Library,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
            )),
            _ => None,
        };
        if let Some((view, action)) = next.filter(|(view, _)| self.asked != Some(*view)) {
            let meta = fw_common::published_touch_frame_meta();
            if meta.active {
                self.asked = Some(view);
                fw_common::dispatch_touch_action(view, action, meta.action_epoch, |event| {
                    INPUT_EVENTS.try_send(event).is_ok()
                });
            }
        }
        if self.started.elapsed() > Duration::from_millis(OPEN_LIMIT_MS) {
            return Opening::GaveUp;
        }
        Opening::Working
    }

    /// Bring the device up to the page's clock.
    pub fn tick(&mut self, page_ms: f64) {
        self.catch_up(page_ms);
        let meta = fw_common::published_touch_frame_meta();
        let outcome = self.touch.on_no_report(now_ms(), meta, meta);
        self.finish_touch(outcome);
        self.advance(0);
    }

    pub fn key(&mut self, button: Button, page_ms: f64) {
        self.catch_up(page_ms);
        let power = button == Button::Power;
        if self.panel().asleep {
            if power {
                fw_common::signal_sleep_cancelled(self.sleeps, SleepResume::PowerButton);
                self.advance(0);
            }
            return;
        }
        self.cancel_touch(power);
        fw_common::note_button_press();
        if !power {
            fw_common::note_physical_input_activity(self.view());
        }
        self.send(InputEvent::Sample {
            button: Some(button),
            battery_percent: BATTERY_PERCENT,
        });
        self.advance(0);
    }

    /// The Home key under the X4 Pro's screen.
    pub fn home_tap(&mut self, page_ms: f64) {
        self.catch_up(page_ms);
        if self.panel().asleep {
            return;
        }
        self.cancel_touch(false);
        fw_common::note_button_press();
        fw_common::note_physical_input_activity(self.view());
        // Home during a type change puts the sheet away and stays on the page.
        if let Some(request) = fw_common::active_type_relayout_request_id() {
            let _ = fw_common::latch_type_relayout_dismissal(request);
            let meta = fw_common::published_touch_frame_meta();
            if meta.active && meta.type_relayout_request_id == Some(request) {
                self.send(InputEvent::Touch {
                    action: UiAction::DismissReadingOverlay,
                    frame_epoch: meta.action_epoch,
                });
            }
        } else {
            self.send(InputEvent::home_tap(BATTERY_PERCENT));
        }
        self.advance(0);
    }

    pub fn toggle_frontlight(&mut self) {
        if self.panel().asleep {
            return;
        }
        self.cancel_touch(false);
        fw_common::note_button_press();
        self.send(InputEvent::ToggleFrontlight {
            battery_percent: BATTERY_PERCENT,
        });
        self.advance(0);
    }

    /// A finger landed on, moved across or left the glass.
    pub fn contact(&mut self, point: Option<TouchPoint>, page_ms: f64) {
        self.catch_up(page_ms);
        if self.panel().asleep || (self.contact.is_none() && point.is_none()) {
            return;
        }
        self.contact = point;
        let meta = fw_common::published_touch_frame_meta();
        let outcome = self.touch.on_sample(
            point,
            now_ms(),
            meta,
            meta,
            fw_common::snapshot_touch_frame,
            // The page already maps a pointer to the frame.
            |_, point| point,
        );
        self.finish_touch(outcome);
        self.advance(0);
    }

    pub fn moved(&mut self, point: TouchPoint, page_ms: f64) {
        if self.contact.is_some() {
            self.contact(Some(point), page_ms);
        }
    }

    /// The browser took the pointer away, so whatever it was doing is off.
    pub fn touch_cancel(&mut self, page_ms: f64) {
        self.catch_up(page_ms);
        self.cancel_touch(false);
        self.contact(None, page_ms);
    }

    fn cancel_touch(&mut self, power: bool) {
        let slide = self.touch.cancel_for_physical_input(power, now_ms());
        publish_slide(slide);
        fw_common::set_touch_contact_veto(self.touch.contact_veto());
    }

    fn finish_touch(&mut self, outcome: TouchPollOutcome) {
        if self.touch.contact_veto() {
            fw_common::set_touch_contact_veto(true);
        }
        let view = outcome.activity_view.unwrap_or_else(|| self.view());
        if outcome.record_physical_activity {
            fw_common::note_button_press();
            fw_common::note_physical_input_activity(view);
        }
        publish_slide(outcome.edge_slide);
        fw_common::set_touch_contact_veto(self.touch.contact_veto());
        if let Some((action, epoch)) = outcome.action {
            fw_common::dispatch_touch_action(view, action, epoch, |event| {
                self.send(event);
                true
            });
        }
    }

    fn view(&self) -> AppView {
        self.panel().shown.map_or(AppView::Home, |r| r.view)
    }

    /// Queue an input, dropping the oldest when the queue is full, as the
    /// firmware's input task does.
    fn send(&self, event: InputEvent) {
        if INPUT_EVENTS.try_send(event).is_err() {
            let _ = INPUT_EVENTS.try_receive();
            let _ = INPUT_EVENTS.try_send(event);
        }
    }

    fn catch_up(&mut self, page_ms: f64) {
        let since = page_ms - self.page_clock_ms.unwrap_or(page_ms);
        // Whole milliseconds, carrying the rest to the next call.
        let step = since.clamp(0.0, MAX_TICK_MS).floor();
        self.page_clock_ms = Some(if since > MAX_TICK_MS || since < 0.0 {
            page_ms
        } else {
            page_ms - (since - step)
        });
        self.advance(step as u64);
    }

    /// Move the clock and run both tasks until neither has more to do.
    fn advance(&mut self, ms: u64) {
        MockDriver::get().advance(Duration::from_millis(ms));
        let mut context = Context::from_waker(Waker::noop());
        // Every wait in either task is on a channel or a timer, so a few
        // rounds settle a whole exchange and the next tick takes up the rest.
        for _ in 0..8 {
            for task in &mut self.tasks {
                let _ = task.as_mut().poll(&mut context);
            }
            self.answer_power();
            if SYNC_COMMANDS.try_receive() == Ok(app_core::SyncCommand::Start) {
                let _ = SYNC_EVENTS
                    .try_send(app_core::SyncEvent::Failed(app_core::SyncError::RadioInit));
            }
        }
    }

    /// The power task, for a device that sleeps only when asked.
    fn answer_power(&mut self) {
        while let Ok(event) = POWER_EVENTS.try_receive() {
            if matches!(event, PowerEvent::SleepNow { .. }) {
                self.sleeps = self.sleeps.wrapping_add(1);
                let _ = DISPLAY_COMMANDS.try_send(app_core::DisplayCommand::Sleep {
                    generation: self.sleeps,
                    trigger: SleepTrigger::Explicit,
                });
            }
        }
    }
}

fn publish_slide(event: Option<EdgeSlideEvent>) {
    if event.is_some_and(fw_common::publish_edge_slide_event) {
        fw_common::note_button_press();
    }
}

fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}
