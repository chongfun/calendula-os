#![no_std]
#![forbid(unsafe_code)]

//! Shared runtime behavior; executors, peripheral handles and memory loans
//! belong to each concrete firmware executable.

pub use app_core::*;
pub use channels::*;
#[cfg(feature = "touch-ui")]
pub use clock::*;
#[cfg(feature = "touch-ui")]
pub use touch_frame::*;
#[cfg(feature = "touch-ui")]
pub use touch_input::{
    clear_edge_slide_mailbox, edge_slide_mailbox_pending, publish_edge_slide_event,
    take_edge_slide_batch, wait_edge_slide_mailbox, EdgeSlideMailbox, TouchPollController,
    TouchPollOutcome,
};

pub mod app;
pub mod app_desc;
#[cfg(feature = "bench-selftest")]
pub mod bench;
// The line grammar and frame encoding are plain logic, so the ordinary host
// test run covers them without the bench feature.
#[cfg(any(test, feature = "bench-selftest"))]
pub mod bench_remote;

/// The display task's idle wait: `$idle`, and nothing else, unless this is
/// a bench build. There a `remote` session's frame requests are served
/// while it runs (see `bench_remote::serving_frames` for the arguments).
#[cfg(not(feature = "bench-selftest"))]
#[macro_export]
macro_rules! display_idle_wait {
    ($idle:expr, $vouched:expr, $width:expr, $height:expr, $pixel:expr $(,)?) => {
        $idle
    };
}

#[cfg(feature = "bench-selftest")]
#[macro_export]
macro_rules! display_idle_wait {
    ($idle:expr, $vouched:expr, $width:expr, $height:expr, $pixel:expr $(,)?) => {
        $crate::bench_remote::serving_frames($idle, $vouched, $width, $height, $pixel)
    };
}
#[cfg(feature = "bench-selftest")]
pub mod bench_selftest;
pub mod board;
pub mod catalog;
pub mod channels;
#[cfg(feature = "touch-ui")]
pub mod clock;
#[cfg(feature = "touch-ui")]
pub mod contact_track;
pub mod log;
pub mod mdns;
pub mod pad;
#[cfg(any(test, feature = "bench-selftest"))]
pub mod sleep_run;
pub mod stage;
pub mod sticky_sleep;
#[cfg(feature = "touch-ui")]
pub mod sticky_touch;
#[cfg(feature = "touch-ui")]
pub mod touch_frame;
#[cfg(feature = "touch-ui")]
pub mod touch_input;
pub mod upload;
pub mod wifi_server;

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "touch-ui")]
    use crate::channels::saved_light;
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use std::{string::String, sync::Mutex};

    static LOG: Mutex<String> = Mutex::new(String::new());

    // One test owns the global runtime channels and line sink. Other tests
    // exercise local state, so parallel test execution cannot consume these.
    #[test]
    fn boot_waits_for_storage_and_emits_a_home_frame_after_the_answer() {
        let _global_guard = channels::test_global_lock();
        log::install(|args| {
            use core::fmt::Write;
            writeln!(LOG.lock().unwrap(), "{args}").unwrap();
        });
        runtime_log!("bench: sample n={} ok={}", 7, true);
        assert_eq!(*LOG.lock().unwrap(), "bench: sample n=7 ok=true\n");

        let mut task = pin!(app::run(None));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        // The shared app now waits briefly for a real battery sample before
        // the first paint. Seed it before the catalog reply, as X4 does.
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 75,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 1,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("the catalog answer must produce the first render");
        };
        assert_eq!(request.view, AppView::Home);
        assert_eq!(request.kind, RenderKind::Boot);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        // Waking from a sleep that began on a reading page dispatches OpenBook
        // on Restored without closing out a placeholder book or flashing Home,
        // and emits the first Boot render once Loaded arrives.
        let mut wake_task = pin!(app::run_with_options(None, true, true));
        assert!(matches!(wake_task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 75,
            })
            .unwrap();
        assert!(matches!(wake_task.as_mut().poll(&mut cx), Poll::Pending));

        // X4 Pro restores the frontlight before the saved SD book. That
        // metadata must not release the initial paint while Home is a
        // boot-time placeholder.
        LIBRARY_EVENTS
            .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                brightness: 30,
                warmth: 50,
                auto_warmth: AutoWarmth::OFF,
            }))
            .unwrap();
        assert!(matches!(wake_task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        let book_id = ReaderSource::sd(2).book_id();
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Restored {
                book_id,
                catalog_epoch: 1,
                chapter: 3,
                page: 42,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: 1,
                line_spacing: 1,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            })
            .unwrap();
        assert!(matches!(wake_task.as_mut().poll(&mut cx), Poll::Pending));
        let Ok(StorageCommand::OpenBook {
            request_id,
            book_id: opened_id,
            index,
            chapter,
            previous,
            catalog_epoch,
            ..
        }) = STORAGE_COMMANDS.try_receive()
        else {
            panic!("wake into reading must dispatch OpenBook on Restored");
        };
        assert_eq!(opened_id, book_id);
        assert_eq!(index, 2);
        assert_eq!(chapter, 3);
        assert_eq!(previous, None);
        assert_eq!(catalog_epoch, None);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        // Scanned arriving while OpenBook is in flight must not paint early.
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 5,
                catalog_epoch: 1,
            })
            .unwrap();
        assert!(matches!(wake_task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Loaded {
                book_id,
                pages: 100,
                complete: true,
                chapters: 10,
                current_chapter: 3,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(42),
                text_replaced: true,
                request_tag: app_core::loaded_request_tag(request_id),
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            })
            .unwrap();
        assert!(matches!(wake_task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Loaded must produce the deferred boot render");
        };
        assert_eq!(request.view, AppView::Reading);
        assert_eq!(request.kind, RenderKind::Boot);
        assert_eq!(request.book_id, book_id);
        assert_eq!(request.page, 42);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        // A user can press Continue before boot-time restore finishes.
        // When the saved SD book arrives, Reading -> Reading still owes
        // an OpenBook: the built-in book is the actual prior state.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        let mut continue_task = pin!(app::run(None));
        assert!(matches!(
            continue_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: Some(Button::Confirm),
                battery_percent: 75,
            })
            .unwrap();
        assert!(matches!(
            continue_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Continue must render the built-in book");
        };
        assert_eq!(request.view, AppView::Reading);
        assert_eq!(request.book_id, 1);
        while STORAGE_COMMANDS.try_receive().is_ok() {}

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Restored {
                book_id,
                catalog_epoch: 1,
                chapter: 3,
                page: 42,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: 1,
                line_spacing: 1,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            })
            .unwrap();
        assert!(matches!(
            continue_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let Ok(StorageCommand::OpenBook {
            book_id: opened_id,
            index,
            chapter,
            previous,
            ..
        }) = STORAGE_COMMANDS.try_receive()
        else {
            panic!("restoring a different book while Reading must dispatch OpenBook");
        };
        assert_eq!(opened_id, book_id);
        assert_eq!(index, 2);
        assert_eq!(chapter, 3);
        assert!(previous.is_some());

        // A scan can arrive before the saved-book restore and arm the
        // battery-seed boot-render timer. Restored must cancel that timer
        // while OpenBook is pending; the battery sample must not turn it
        // into a premature frame over the retained sleep image.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        let mut scan_first_task = pin!(app::run_with_options(None, false, true));
        assert!(matches!(
            scan_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: 4,
            })
            .unwrap();
        assert!(matches!(
            scan_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Restored {
                book_id,
                catalog_epoch: 1,
                chapter: 3,
                page: 42,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: 1,
                line_spacing: 1,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            })
            .unwrap();
        assert!(matches!(
            scan_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let Ok(StorageCommand::OpenBook {
            request_id,
            book_id: id,
            ..
        }) = STORAGE_COMMANDS.try_receive()
        else {
            panic!("scan_first must dispatch OpenBook on Restored");
        };
        assert_eq!(id, book_id);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 75,
            })
            .unwrap();
        assert!(matches!(
            scan_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(
            DISPLAY_COMMANDS.try_receive().is_err(),
            "a late battery sample must not paint before OpenBook completes"
        );

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Loaded {
                book_id,
                pages: 100,
                complete: true,
                chapters: 10,
                current_chapter: 3,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(42),
                text_replaced: true,
                request_tag: app_core::loaded_request_tag(request_id),
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            })
            .unwrap();
        assert!(matches!(
            scan_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("only Loaded may release the scan-first boot render");
        };
        assert_eq!(request.view, AppView::Reading);
        assert_eq!(request.kind, RenderKind::Boot);
        assert_eq!(request.book_id, book_id);
        assert_eq!(request.page, 42);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        // A deep-sleep wake starts with a provisional Home. Presses before
        // the saved-position answer must not navigate that hidden screen.
        // Battery samples still pass, and a restore with no SD book removes
        // the gate so ordinary Home navigation works.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        let mut gated_task = pin!(app::run_with_options(None, false, true));
        assert!(matches!(gated_task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));

        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Back))
            .unwrap();
        assert!(matches!(gated_task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());
        assert!(STORAGE_COMMANDS.try_receive().is_err());

        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 75,
            })
            .unwrap();
        assert!(matches!(gated_task.as_mut().poll(&mut cx), Poll::Pending));

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Restored {
                book_id: 1,
                catalog_epoch: 1,
                chapter: 0,
                page: 0,
                page_count: 0,
                reading_orientation: 0,
                refresh_policy: 0,
                font_size: 0,
                line_spacing: 0,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            })
            .unwrap();
        assert!(matches!(gated_task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("saved-position answer releases the wake Home frame");
        };
        assert_eq!(request.view, AppView::Home);
        assert_eq!(request.kind, RenderKind::Boot);
        assert_eq!(request.battery_percent, 75);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Back))
            .unwrap();
        assert!(matches!(gated_task.as_mut().poll(&mut cx), Poll::Pending));
        // A settled display is normally needed to let further renders land.
        // The test can emulate that acknowledgement.
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(gated_task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("navigation must resume after restore");
        };
        assert_eq!(request.view, AppView::Library);

        // A battery reading can arrive before the catalog's positive scan,
        // which previously released a provisional Home render before the
        // saved Reading position was known. That scan must not paint.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        let mut sample_first_task = pin!(app::run_with_options(None, false, true));
        assert!(matches!(
            sample_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 67,
            })
            .unwrap();
        assert!(matches!(
            sample_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: 5,
            })
            .unwrap();
        assert!(matches!(
            sample_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(
            DISPLAY_COMMANDS.try_receive().is_err(),
            "a positive scan cannot paint provisional Home before Restored"
        );

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Restored {
                book_id,
                catalog_epoch: 1,
                chapter: 3,
                page: 42,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: 1,
                line_spacing: 1,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            })
            .unwrap();
        assert!(matches!(
            sample_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let Ok(StorageCommand::OpenBook {
            request_id,
            book_id: opened,
            ..
        }) = STORAGE_COMMANDS.try_receive()
        else {
            panic!("sample_first must dispatch OpenBook on Restored");
        };
        assert_eq!(opened, book_id);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        LIBRARY_EVENTS
            .try_send(LibraryEvent::Loaded {
                book_id,
                pages: 100,
                complete: true,
                chapters: 10,
                current_chapter: 3,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(42),
                text_replaced: true,
                request_tag: app_core::loaded_request_tag(request_id),
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            })
            .unwrap();
        assert!(matches!(
            sample_first_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Loaded must release a single Boot render after a positive scan");
        };
        assert_eq!(request.view, AppView::Reading);
        assert_eq!(request.kind, RenderKind::Boot);
        assert_eq!(request.book_id, book_id);
        assert_eq!(request.page, 42);
        assert_eq!(request.battery_percent, 67);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        // A scan confirming that the library is empty terminates restoration
        // and permits Home as the initial frame, even without Restored.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        let mut empty_wake_task = pin!(app::run_with_options(None, false, true));
        assert!(matches!(
            empty_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 60,
            })
            .unwrap();
        assert!(matches!(
            empty_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 6,
            })
            .unwrap();
        assert!(matches!(
            empty_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("an empty library must release Home instead of hanging behind wake");
        };
        assert_eq!(request.view, AppView::Home);
        assert_eq!(request.kind, RenderKind::Boot);
        assert_eq!(request.battery_percent, 60);

        // A successful catalog scan can precede a failed root relist. The
        // positive scan keeps the saved-position gate closed; an accepted
        // LibraryUnreadable settles it and must paint Home without requiring
        // a follow-up button press or a Restored event.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        let mut unreadable_wake_task = pin!(app::run_with_options(None, false, true));
        assert!(matches!(
            unreadable_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 55,
            })
            .unwrap();
        assert!(matches!(
            unreadable_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: 7,
            })
            .unwrap();
        assert!(matches!(
            unreadable_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        LIBRARY_EVENTS
            .try_send(LibraryEvent::LibraryUnreadable { browse_epoch: 8 })
            .unwrap();
        assert!(matches!(
            unreadable_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("unreadable library must release Home as the first wake frame");
        };
        assert_eq!(request.view, AppView::Home);
        assert_eq!(request.kind, RenderKind::Boot);
        assert_eq!(request.battery_percent, 55);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        // An unreadable root notice must not bypass an in-flight saved-book
        // open: Loaded still owns the first wake paint.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        let mut opening_wake_task = pin!(app::run_with_options(None, false, true));
        assert!(matches!(
            opening_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 65,
            })
            .unwrap();
        assert!(matches!(
            opening_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Restored {
                book_id,
                catalog_epoch: 1,
                chapter: 3,
                page: 42,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: 1,
                line_spacing: 1,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            })
            .unwrap();
        assert!(matches!(
            opening_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let Ok(StorageCommand::OpenBook {
            request_id,
            book_id: id,
            ..
        }) = STORAGE_COMMANDS.try_receive()
        else {
            panic!("opening_wake must dispatch OpenBook on Restored");
        };
        assert_eq!(id, book_id);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());
        LIBRARY_EVENTS
            .try_send(LibraryEvent::LibraryUnreadable { browse_epoch: 9 })
            .unwrap();
        assert!(matches!(
            opening_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        assert!(
            DISPLAY_COMMANDS.try_receive().is_err(),
            "LibraryUnreadable must not bypass an in-flight saved-book open"
        );
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Loaded {
                book_id,
                pages: 100,
                complete: true,
                chapters: 10,
                current_chapter: 3,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(42),
                text_replaced: true,
                request_tag: app_core::loaded_request_tag(request_id),
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            })
            .unwrap();
        assert!(matches!(
            opening_wake_task.as_mut().poll(&mut cx),
            Poll::Pending
        ));
        let DisplayCommand::Render(request) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Loaded must release the wake render after an unreadable notice");
        };
        assert_eq!(request.view, AppView::Reading);
        assert_eq!(request.kind, RenderKind::Boot);
        assert_eq!(request.book_id, book_id);
        assert_eq!(request.page, 42);
        assert!(DISPLAY_COMMANDS.try_receive().is_err());

        #[cfg(feature = "touch-ui")]
        touch_first_edge_slides_and_pwm_lifecycle(&mut cx);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn auto_warmth_follows_the_clock_without_a_save_or_a_refresh() {
        use app_core::touch::{HitMap, TouchModal, UiAction};
        use app_core::{UiInputModel, WallClock};

        let _global_guard = channels::test_global_lock();
        let mut cx = Context::from_waker(Waker::noop());
        drain_all_fw_common_channels();
        clock::reset_wall_clock_for_test();
        let at = |hour: u16, minute: u16| WallClock::at(hour * 60 + minute);
        let light = || {
            let pwm = latest_frontlight_pwm();
            (pwm.brightness, pwm.warmth)
        };
        let settle = || {
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
        };
        let saved = SavedLight {
            brightness: 50,
            warmth: 0,
            auto_warmth: AutoWarmth::OFF.with_on(true),
        };

        publish_wall_clock_reading(at(19, 0));
        let mut task = pin!(app::run_with_input_model(
            None,
            true,
            false,
            UiInputModel::TouchFirst
        ));
        assert!(task.as_mut().poll(&mut cx).is_pending());
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 80,
            })
            .unwrap();
        LIBRARY_EVENTS
            .try_send(LibraryEvent::FrontlightRestored(saved))
            .unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        // The light comes on at the evening's warmth, in one change.
        assert_eq!(light(), (50, 25));
        assert_eq!(latest_frontlight_pwm().generation, 1);
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 1,
            })
            .unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        let DisplayCommand::Render(home) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Home render expected");
        };
        assert_eq!(home.view, AppView::Home);
        let mut map = HitMap::EMPTY;
        map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Home,
            TouchModal::None,
        );
        publish_touch_frame(&map);
        settle();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        while STORAGE_COMMANDS.try_receive().is_ok() {}

        // A minute inside a step changes nothing. The next step changes the
        // light alone.
        publish_wall_clock_reading(at(20, 29));
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(latest_frontlight_pwm().generation, 1);
        publish_wall_clock_reading(at(20, 30));
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(light(), (50, 50));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());
        assert!(STORAGE_COMMANDS.try_receive().is_err());
        assert_eq!(latest_frontlight_change(), None);

        // A clock that lost its time gives the daytime warmth back.
        publish_wall_clock_reading(WallClock::UNSET);
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(light(), (50, 0));
        publish_wall_clock_reading(at(22, 0));
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(light(), (50, 75));

        // Turning it off from its screen saves the setting, and the daytime
        // warmth with it.
        for action in [
            UiAction::OpenView(AppView::Settings),
            UiAction::OpenAutoWarmth,
            UiAction::SetAutoWarmth(false),
        ] {
            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action,
                    frame_epoch: published_touch_frame_meta().epoch,
                })
                .unwrap();
            assert!(task.as_mut().poll(&mut cx).is_pending());
            assert!(matches!(
                DISPLAY_COMMANDS.try_receive(),
                Ok(DisplayCommand::Render(_))
            ));
            map.reset(
                DisplayOrientation::PortraitButtonsLeft,
                AppView::Settings,
                TouchModal::None,
            );
            publish_touch_frame(&map);
            settle();
            assert!(task.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(light(), (50, 0));
        let off = SavedLight {
            auto_warmth: AutoWarmth::OFF,
            ..saved
        };
        assert_eq!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::StoreFrontlight(off))
        );
        assert!(STORAGE_COMMANDS.try_receive().is_err());
        clock::reset_wall_clock_for_test();
        drain_all_fw_common_channels();
    }

    /// The Auto warmth settings are not loaded yet when a reader turns the
    /// light on in the first moments of a wake. That save must not lose them.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_light_change_before_the_restore_keeps_the_auto_warmth_settings() {
        use app_core::{UiInputModel, WallClock};

        let _global_guard = channels::test_global_lock();
        let mut cx = Context::from_waker(Waker::noop());
        drain_all_fw_common_channels();
        clock::reset_wall_clock_for_test();
        publish_wall_clock_reading(WallClock::at(22 * 60));
        let mut task = pin!(app::run_with_input_model(
            None,
            true,
            false,
            UiInputModel::TouchFirst
        ));
        INPUT_EVENTS
            .try_send(InputEvent::ToggleFrontlight {
                battery_percent: 80,
            })
            .unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        let by_hand = latest_frontlight_pwm().brightness;
        assert_ne!(by_hand, 0);
        let saved = SavedLight {
            brightness: 0,
            warmth: 10,
            auto_warmth: AutoWarmth::OFF.with_on(true),
        };
        LIBRARY_EVENTS
            .try_send(LibraryEvent::FrontlightRestored(saved))
            .unwrap();
        assert!(task.as_mut().poll(&mut cx).is_pending());
        let pwm = latest_frontlight_pwm();
        assert_eq!((pwm.brightness, pwm.warmth), (by_hand, 75));
        let merged = SavedLight {
            brightness: by_hand,
            ..saved
        };
        assert_eq!(latest_frontlight_change(), Some(merged));
        let mut last = None;
        while let Ok(command) = STORAGE_COMMANDS.try_receive() {
            last = Some(command);
        }
        assert_eq!(last, Some(StorageCommand::StoreFrontlight(merged)));
        clock::reset_wall_clock_for_test();
        drain_all_fw_common_channels();
    }

    #[cfg(feature = "touch-ui")]
    fn drain_all_fw_common_channels() {
        while INPUT_EVENTS.try_receive().is_ok() {}
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        while DISPLAY_EVENTS.try_receive().is_ok() {}
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while LIBRARY_EVENTS.try_receive().is_ok() {}
        while POWER_EVENTS.try_receive().is_ok() {}
        clear_edge_slide_mailbox();
        set_touch_contact_veto(false);
        channels::clear_frontlight_change_for_test();
        channels::reset_frontlight_pwm_for_test();
    }

    #[cfg(feature = "touch-ui")]
    fn publish_reading_hit_map(edge_slide_enabled: bool) -> u32 {
        let mut map = app_core::touch::HitMap::EMPTY;
        map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Reading,
            app_core::touch::TouchModal::None,
        );
        map.set_swipe(app_core::touch::SwipePolicy::READING_TOUCH);
        map.set_edge_slide_enabled(edge_slide_enabled);
        publish_touch_frame(&map);
        published_touch_frame_meta().epoch
    }

    #[cfg(feature = "touch-ui")]
    fn touch_first_edge_slides_and_pwm_lifecycle(cx: &mut Context<'_>) {
        use app_core::touch::{
            ContactIdentity, EdgeSide, EdgeSlideEndReason, EdgeSlideEvent, EdgeSlideKind, HitMap,
            SwipePolicy, TouchModal, UiAction,
        };
        use app_core::{SettingKey, SettingValue, UiInputModel};

        drain_all_fw_common_channels();
        let mut task = pin!(app::run_with_input_model(
            None,
            true,
            false,
            UiInputModel::TouchFirst
        ));
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));

        // Seed battery + catalog scan -> Home boot render -> settle.
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 80,
            })
            .unwrap();
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 1,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        let DisplayCommand::Render(home_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Home render expected");
        };
        assert_eq!(home_req.view, AppView::Home);
        let mut home_map = HitMap::EMPTY;
        home_map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Home,
            TouchModal::None,
        );
        publish_touch_frame(&home_map);
        let home_epoch = published_touch_frame_meta().epoch;
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));

        // Late FrontlightRestored before any light change updates initial live PWM.
        LIBRARY_EVENTS
            .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                brightness: 25,
                warmth: 50,
                auto_warmth: AutoWarmth::OFF,
            }))
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        let pwm = latest_frontlight_pwm();
        assert_ne!(pwm.generation, 0);
        assert_eq!((pwm.brightness, pwm.warmth), (25, 50));

        // Enter bare Reading on built-in book and settle HitMap with edge_slide_enabled = true.
        INPUT_EVENTS
            .try_send(InputEvent::Touch {
                action: UiAction::OpenView(AppView::Reading),
                frame_epoch: home_epoch,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        let DisplayCommand::Render(read_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Reading render expected");
        };
        assert_eq!(read_req.view, AppView::Reading);
        let epoch = publish_reading_hit_map(true);
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while POWER_EVENTS.try_receive().is_ok() {}
        channels::clear_frontlight_change_for_test();

        // 1. Saturated DISPLAY_COMMANDS & STORAGE_COMMANDS:
        //    Start -> Update -> Update -> End(Released) before app drains ->
        //    live PWM updates immediately, 0 intermediate repaints/progress/settings saves,
        //    finalized once (StoreFrontlight of 75, 50).
        for _ in 0..DISPLAY_COMMANDS.capacity() {
            DISPLAY_COMMANDS
                .try_send(DisplayCommand::SetFrontlight {
                    brightness: 0,
                    warmth: 0,
                })
                .unwrap();
        }
        for _ in 0..STORAGE_COMMANDS.capacity() {
            STORAGE_COMMANDS
                .try_send(StorageCommand::RefreshCatalog)
                .unwrap();
        }
        assert!(DISPLAY_COMMANDS.is_full());
        assert!(STORAGE_COMMANDS.is_full());

        let c1 = ContactIdentity {
            id: 1,
            frame_epoch: epoch,
        };
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -50,
            kind: EdgeSlideKind::Update,
        }));
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -80,
            kind: EdgeSlideKind::Update,
        }));
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c1,
            side: EdgeSide::Left,
            total_dy: -80,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));
        // Still unfinalized before app polls!
        assert_eq!(latest_frontlight_change(), None);

        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert!(
            sleep_vetoed_by_touch(SleepTrigger::Idle),
            "an empty mailbox must not permit idle sleep while a light save is parked"
        );
        assert!(!edge_slide_mailbox_pending());
        let pwm = latest_frontlight_pwm();
        assert_eq!((pwm.brightness, pwm.warmth), (75, 50));
        assert_eq!(latest_frontlight_change(), Some(saved_light(75, 50)));
        // Free storage queue placeholders -> exactly one StoreFrontlight of (75, 50) lands; zero Progress/Settings.
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        let mut store_frontlight_count = 0usize;
        while let Ok(cmd) = STORAGE_COMMANDS.try_receive() {
            match cmd {
                StorageCommand::StoreFrontlight(light) => {
                    assert_eq!(light, saved_light(75, 50));
                    store_frontlight_count += 1;
                }
                other => panic!("unexpected storage command during edge slide: {other:?}"),
            }
        }
        assert_eq!(store_frontlight_count, 1);
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        while POWER_EVENTS.try_receive().is_ok() {}
        channels::clear_frontlight_change_for_test();

        // 2. Unchanged slide (up then back to start) owes 0 saves.
        let c2 = ContactIdentity {
            id: 2,
            frame_epoch: epoch,
        };
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c2,
            side: EdgeSide::Left,
            total_dy: -24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c2,
            side: EdgeSide::Left,
            total_dy: 0,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(latest_frontlight_change(), None);
        assert!(STORAGE_COMMANDS.try_receive().is_err());
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (75, 50)
        );
        while POWER_EVENTS.try_receive().is_ok() {}

        // 3. Active slide interrupted by Power + saturated STORAGE_COMMANDS:
        //    force_finalize parks StoreFrontlight; SleepGate defers explicit sleep until StoreFrontlight lands.
        let c3 = ContactIdentity {
            id: 3,
            frame_epoch: epoch,
        };
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c3,
            side: EdgeSide::Right,
            total_dy: -24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (75, 75)
        );
        // Terminal not reached yet -> 0 finalized saves so far. Even an
        // empty producer mailbox must retain the active app-side veto.
        assert_eq!(latest_frontlight_change(), None);
        assert!(!edge_slide_mailbox_pending());
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));

        // Late FrontlightRestored during an active slide must NOT clobber state.
        LIBRARY_EVENTS
            .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                brightness: 10,
                warmth: 0,
                auto_warmth: AutoWarmth::OFF,
            }))
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (75, 75)
        );

        for _ in 0..STORAGE_COMMANDS.capacity() {
            STORAGE_COMMANDS
                .try_send(StorageCommand::RefreshCatalog)
                .unwrap();
        }
        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Power))
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        // Finalized ahead of Power, parked in ParkedStorage, SleepGate holds SleepNow.
        assert_eq!(latest_frontlight_change(), Some(saved_light(75, 75)));
        while let Ok(pev) = POWER_EVENTS.try_receive() {
            assert!(
                !matches!(pev, PowerEvent::SleepNow { .. }),
                "SleepGate must not emit SleepNow before StoreFrontlight lands"
            );
        }
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::StoreFrontlight(SavedLight {
                brightness: 75,
                warmth: 75,
                auto_warmth: AutoWarmth::OFF
            }))
        );
        let mut saw_sleep_now = false;
        while let Ok(pev) = POWER_EVENTS.try_receive() {
            if matches!(pev, PowerEvent::SleepNow { .. }) {
                saw_sleep_now = true;
            }
        }
        assert!(
            saw_sleep_now,
            "SleepGate must release once StoreFrontlight lands"
        );
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));

        // 4. Two quick contacts buffered before drain + Home double-tap ToggleFrontlight with saturated INPUT_EVENTS/DISPLAY_COMMANDS.
        channels::clear_frontlight_change_for_test();
        let c4 = ContactIdentity {
            id: 4,
            frame_epoch: epoch,
        };
        let c5 = ContactIdentity {
            id: 5,
            frame_epoch: epoch,
        };
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c4,
            side: EdgeSide::Left,
            total_dy: 24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c4,
            side: EdgeSide::Left,
            total_dy: 24,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c5,
            side: EdgeSide::Left,
            total_dy: 24,
            kind: EdgeSlideKind::Start,
        }));
        for _ in 0..DISPLAY_COMMANDS.capacity() {
            DISPLAY_COMMANDS
                .try_send(DisplayCommand::SetFrontlight {
                    brightness: 100,
                    warmth: 100,
                })
                .unwrap();
        }
        // ToggleFrontlight arrives ahead of c5 end while INPUT_EVENTS is filled with harmless samples.
        INPUT_EVENTS
            .try_send(InputEvent::ToggleFrontlight {
                battery_percent: 80,
            })
            .unwrap();
        while INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 80,
            })
            .is_ok()
        {}
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        // c4 dropped 75->50, c5 dropped 50->25 and finalized on ToggleFrontlight ->
        // ToggleFrontlight turned light OFF (0, 75), remembering 25, without touching DISPLAY_COMMANDS!
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (0, 75)
        );
        assert_eq!(latest_frontlight_change(), Some(saved_light(0, 75)));
        while INPUT_EVENTS.try_receive().is_ok() {}
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        // Second ToggleFrontlight restores remembered brightness = 25 (from finalized c5)!
        INPUT_EVENTS
            .try_send(InputEvent::ToggleFrontlight {
                battery_percent: 80,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (25, 75)
        );
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        while STORAGE_COMMANDS.try_receive().is_ok() {}

        // An earlier queued Home double-tap must turn 25% off before a
        // later contact raises brightness from zero, even when both arrive
        // while the app executor is stalled.
        INPUT_EVENTS
            .try_send(InputEvent::ToggleFrontlight {
                battery_percent: 80,
            })
            .unwrap();
        let later = ContactIdentity {
            id: 6,
            frame_epoch: epoch,
        };
        for kind in [
            EdgeSlideKind::Start,
            EdgeSlideKind::End(EdgeSlideEndReason::Released),
        ] {
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: later,
                side: EdgeSide::Left,
                total_dy: -24,
                kind,
            }));
        }
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (10, 75)
        );
        assert_eq!(latest_frontlight_change(), Some(saved_light(10, 75)));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while POWER_EVENTS.try_receive().is_ok() {}

        // An earlier Power request must not sleep after a new contact that
        // was published while the app was stalled. The later slide still
        // finalizes and persists.
        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Power))
            .unwrap();
        let after_power = ContactIdentity {
            id: 7,
            frame_epoch: epoch,
        };
        for kind in [
            EdgeSlideKind::Start,
            EdgeSlideKind::End(EdgeSlideEndReason::Released),
        ] {
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: after_power,
                side: EdgeSide::Left,
                total_dy: -24,
                kind,
            }));
        }
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(latest_frontlight_change(), Some(saved_light(25, 75)));
        assert_eq!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::StoreFrontlight(SavedLight {
                brightness: 25,
                warmth: 75,
                auto_warmth: AutoWarmth::OFF
            }))
        );
        while let Ok(event) = POWER_EVENTS.try_receive() {
            assert!(!matches!(event, PowerEvent::SleepNow { .. }));
        }

        // Also cancel Power already deferred behind a full storage queue,
        // including a raw later touch-down before a gesture is classified.
        for _ in 0..STORAGE_COMMANDS.capacity() {
            STORAGE_COMMANDS
                .try_send(StorageCommand::RefreshCatalog)
                .unwrap();
        }
        let before_power = ContactIdentity {
            id: 8,
            frame_epoch: epoch,
        };
        for kind in [
            EdgeSlideKind::Start,
            EdgeSlideKind::End(EdgeSlideEndReason::Released),
        ] {
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: before_power,
                side: EdgeSide::Left,
                total_dy: -24,
                kind,
            }));
        }
        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Power))
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(latest_frontlight_change(), Some(saved_light(50, 75)));
        note_physical_input_activity(AppView::Reading);
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::StoreFrontlight(SavedLight {
                brightness: 50,
                warmth: 75,
                auto_warmth: AutoWarmth::OFF
            }))
        );
        while let Ok(event) = POWER_EVENTS.try_receive() {
            assert!(!matches!(event, PowerEvent::SleepNow { .. }));
        }

        // A battery repaint must not invalidate a completed earlier slide.
        let before_battery = ContactIdentity {
            id: 9,
            frame_epoch: epoch,
        };
        for kind in [
            EdgeSlideKind::Start,
            EdgeSlideKind::End(EdgeSlideEndReason::Released),
        ] {
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: before_battery,
                side: EdgeSide::Left,
                total_dy: -24,
                kind,
            }));
        }
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 79,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(latest_frontlight_change(), Some(saved_light(75, 75)));
        assert_eq!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::StoreFrontlight(SavedLight {
                brightness: 75,
                warmth: 75,
                auto_warmth: AutoWarmth::OFF
            }))
        );
        let DisplayCommand::Render(battery_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("battery sample must repaint");
        };
        assert_eq!(battery_req.frontlight_brightness, 75);
        let epoch = publish_reading_hit_map(true);
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        while DISPLAY_COMMANDS.try_receive().is_ok() {}
        while POWER_EVENTS.try_receive().is_ok() {}

        // 5. Settings edit updates live PWM and renders Settings cleanly.
        INPUT_EVENTS
            .try_send(InputEvent::Touch {
                action: UiAction::OpenView(AppView::Settings),
                frame_epoch: epoch,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        let DisplayCommand::Render(settings_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("Settings render expected");
        };
        assert_eq!(settings_req.view, AppView::Settings);
        let mut settings_map = HitMap::EMPTY;
        settings_map.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Settings,
            TouchModal::None,
        );
        settings_map.set_swipe(SwipePolicy::NONE);
        publish_touch_frame(&settings_map);
        let settings_epoch = published_touch_frame_meta().epoch;
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));

        INPUT_EVENTS
            .try_send(InputEvent::Touch {
                action: UiAction::SetSetting {
                    key: SettingKey::FrontlightBrightness,
                    value: SettingValue::FrontlightBrightness(100),
                },
                frame_epoch: settings_epoch,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (100, 75)
        );
        assert_eq!(latest_frontlight_change(), Some(saved_light(100, 75)));
        let DisplayCommand::Render(updated_settings) = DISPLAY_COMMANDS.try_receive().unwrap()
        else {
            panic!("Settings edit must repaint Settings");
        };
        assert_eq!(updated_settings.frontlight_brightness, 100);
        assert_eq!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::StoreFrontlight(SavedLight {
                brightness: 100,
                warmth: 75,
                auto_warmth: AutoWarmth::OFF
            }))
        );
        drain_all_fw_common_channels();

        // 6. Boot into built-in guide before FrontlightRestored arrives:
        //    unchanged slide during restore defers and applies restore on lift;
        //    changed slide during restore discards restore.
        let mut task_defer = pin!(app::run_with_input_model(
            None,
            true,
            false,
            UiInputModel::TouchFirst
        ));
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 80,
            })
            .unwrap();
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 1,
            })
            .unwrap();
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));
        let _ = DISPLAY_COMMANDS.try_receive().unwrap();
        let mut hmap = HitMap::EMPTY;
        hmap.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Home,
            TouchModal::None,
        );
        publish_touch_frame(&hmap);
        let home_ep = published_touch_frame_meta().epoch;
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));

        INPUT_EVENTS
            .try_send(InputEvent::Touch {
                action: UiAction::OpenView(AppView::Reading),
                frame_epoch: home_ep,
            })
            .unwrap();
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));
        let _ = DISPLAY_COMMANDS.try_receive().unwrap();
        let ep_read = publish_reading_hit_map(true);
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));
        while STORAGE_COMMANDS.try_receive().is_ok() {}
        while POWER_EVENTS.try_receive().is_ok() {}

        // Start a slide at 0%, temporarily step to 10%, receive FrontlightRestored
        // while active, then return to 0% before lifting -> unchanged reversal must
        // preserve and apply the deferred restore (25, 50).
        let c_noop = ContactIdentity {
            id: 90,
            frame_epoch: ep_read,
        };
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c_noop,
            side: EdgeSide::Left,
            total_dy: -24,
            kind: EdgeSlideKind::Start,
        }));
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (10, 0)
        );
        // Late FrontlightRestored arrives during active slide -> deferred, not applied yet.
        LIBRARY_EVENTS
            .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                brightness: 25,
                warmth: 50,
                auto_warmth: AutoWarmth::OFF,
            }))
            .unwrap();
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));
        assert_eq!(
            (
                latest_frontlight_pwm().brightness,
                latest_frontlight_pwm().warmth
            ),
            (10, 0)
        );

        // Returning to 0% on lift emits 0 saves and applies the deferred restore!
        assert!(publish_edge_slide_event(EdgeSlideEvent {
            contact: c_noop,
            side: EdgeSide::Left,
            total_dy: 0,
            kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
        }));
        assert!(matches!(task_defer.as_mut().poll(cx), Poll::Pending));
        assert_eq!(latest_frontlight_change(), None);
        let pwm_after_defer = latest_frontlight_pwm();
        assert_eq!(
            (pwm_after_defer.brightness, pwm_after_defer.warmth),
            (25, 50)
        );

        // Fresh task before any boot restore is accepted:
        // (a) start with unchanged motion, deliver FrontlightRestored (25, 50) while active,
        //     then commit Left brightness 10% -> must preserve restored warmth 50% (10, 50).
        // (b) repeat with Right warmth 75% while (25, 50) deferred -> must preserve brightness 25% (25, 75).
        for (side, total_dy, expected) in [
            (EdgeSide::Left, -24i16, (10u8, 50u8)),
            (EdgeSide::Right, -136i16, (25u8, 75u8)),
        ] {
            drain_all_fw_common_channels();
            let mut task_merge = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            let _ = STORAGE_COMMANDS.try_receive().unwrap();
            INPUT_EVENTS
                .try_send(InputEvent::Sample {
                    button: None,
                    battery_percent: 80,
                })
                .unwrap();
            LIBRARY_EVENTS
                .try_send(LibraryEvent::Scanned {
                    count: 0,
                    catalog_epoch: 1,
                })
                .unwrap();
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            let _ = DISPLAY_COMMANDS.try_receive().unwrap();
            publish_touch_frame(&hmap);
            let home_ep2 = published_touch_frame_meta().epoch;
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::OpenView(AppView::Reading),
                    frame_epoch: home_ep2,
                })
                .unwrap();
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            let _ = DISPLAY_COMMANDS.try_receive().unwrap();
            let ep_read2 = publish_reading_hit_map(true);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            while STORAGE_COMMANDS.try_receive().is_ok() {}
            while POWER_EVENTS.try_receive().is_ok() {}

            let c_edit = ContactIdentity {
                id: 91,
                frame_epoch: ep_read2,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c_edit,
                side,
                total_dy: 24,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            LIBRARY_EVENTS
                .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                    brightness: 25,
                    warmth: 50,
                    auto_warmth: AutoWarmth::OFF,
                }))
                .unwrap();
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            assert_eq!(latest_frontlight_pwm().generation, 0);
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c_edit,
                side,
                total_dy,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
            }));
            assert!(matches!(task_merge.as_mut().poll(cx), Poll::Pending));
            assert_eq!(
                (
                    latest_frontlight_pwm().brightness,
                    latest_frontlight_pwm().warmth
                ),
                expected
            );
            let expected = saved_light(expected.0, expected.1);
            assert_eq!(latest_frontlight_change(), Some(expected));
            assert_eq!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::StoreFrontlight(expected))
            );
        }
        drain_all_fw_common_channels();
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn app_run_lays_the_book_out_once_when_the_type_sheet_closes() {
        use app_core::touch::{HitMap, HitTarget, Rect, TouchModal, UiAction};
        use app_core::{
            loaded_request_tag, DisplayOrientation, JumpLanding, ReaderSource, ReadingOverlay,
            SleepTrigger, UiInputModel, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let next_render = || loop {
            match DISPLAY_COMMANDS.try_receive().unwrap() {
                DisplayCommand::Render(req) => return req,
                DisplayCommand::StageNext { .. } => continue,
                other => panic!("unexpected display command: {other:?}"),
            }
        };
        let _global_guard = channels::test_global_lock();
        drain_all_fw_common_channels();
        clear_type_relayout_request(None);

        let book_id = ReaderSource::sd(0).book_id();
        let mut task = pin!(app::run_with_input_model(
            None,
            true,
            false,
            UiInputModel::TouchFirst
        ));
        let mut cx = Context::from_waker(Waker::noop());

        // Boot into Restored SD book in Reading.
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 82,
            })
            .unwrap();
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Restored {
                book_id,
                catalog_epoch: 3,
                chapter: 1,
                page: 10,
                page_count: 80,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: 1,
                line_spacing: 1,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(boot_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("expected boot render");
        };
        assert_eq!(boot_req.view, AppView::Home);
        let mut map = HitMap::EMPTY;
        map.reset(boot_req.orientation, AppView::Home, TouchModal::None);
        map.push(HitTarget::tap_only(
            Rect::new(0, 0, 120, 120),
            UiAction::OpenView(AppView::Reading),
        ));
        publish_touch_frame(&map);
        let ep_home = published_touch_frame_meta().epoch;
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

        // Open Reading -> OpenBook -> Loaded -> Settled.
        INPUT_EVENTS
            .try_send(InputEvent::Touch {
                action: UiAction::OpenView(AppView::Reading),
                frame_epoch: ep_home,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        let Ok(StorageCommand::OpenBook {
            request_id: open_id,
            ..
        }) = STORAGE_COMMANDS.try_receive()
        else {
            panic!("expected OpenBook");
        };
        let _ = DISPLAY_COMMANDS.try_receive().unwrap(); // loading plate
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Loaded {
                book_id,
                pages: 80,
                complete: true,
                chapters: 8,
                current_chapter: 1,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(10),
                text_replaced: true,
                request_tag: loaded_request_tag(open_id),
                place_pending: false,
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(read_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
            panic!("expected reading render");
        };
        assert_eq!(read_req.reading_overlay, ReadingOverlay::None);
        map.reset(read_req.orientation, AppView::Reading, TouchModal::None);
        publish_touch_frame(&map);
        let ep_read = published_touch_frame_meta().epoch;
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

        let orientation = read_req.orientation;
        fn open_type_sheet<F: core::future::Future>(
            task: &mut core::pin::Pin<&mut F>,
            cx: &mut Context<'_>,
            map: &mut HitMap,
            orientation: DisplayOrientation,
            ep_reading: u32,
            include_type_targets: bool,
        ) -> u32 {
            let next_render = || loop {
                match DISPLAY_COMMANDS.try_receive().unwrap() {
                    DisplayCommand::Render(req) => return req,
                    DisplayCommand::StageNext { .. } => continue,
                    other => panic!("unexpected display command: {other:?}"),
                }
            };
            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                    frame_epoch: ep_reading,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            assert_eq!(next_render().reading_overlay, ReadingOverlay::TouchHub);
            map.reset(orientation, AppView::Reading, TouchModal::ReadingSheet);
            publish_touch_frame(map);
            let ep_hub = published_touch_frame_meta().epoch;
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));

            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
                    frame_epoch: ep_hub,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            let sheet_req = next_render();
            assert_eq!(sheet_req.reading_overlay, ReadingOverlay::TouchTypeSheet);
            map.reset(
                sheet_req.orientation,
                AppView::Reading,
                TouchModal::TypeSheet,
            );
            if include_type_targets {
                map.push(HitTarget::tap_only(
                    Rect::new(368, 352, 96, 56),
                    UiAction::DismissReadingOverlay,
                ));
                map.push(HitTarget::tap_only(
                    Rect::new(32, 400, 96, 56),
                    UiAction::ActivateSetting(SettingKey::FontSize),
                ));
            }
            publish_touch_frame(map);
            let ep_sheet = published_touch_frame_meta().epoch;
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            ep_sheet
        }

        // Tap a size. The sheet shows a sample and storage is left alone.
        fn sample_size<F: core::future::Future>(
            task: &mut core::pin::Pin<&mut F>,
            cx: &mut Context<'_>,
            map: &HitMap,
            ep_sheet: u32,
        ) -> u32 {
            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::ActivateSetting(SettingKey::FontSize),
                    frame_epoch: ep_sheet,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            assert!(STORAGE_COMMANDS.try_receive().is_err());
            let DisplayCommand::Render(sample) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected the sample");
            };
            assert_eq!(sample.reading_overlay, ReadingOverlay::TouchTypeSheet);
            assert!(sample.touch_reading_hub.type_sample());
            publish_touch_frame(map);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            published_touch_frame_meta().epoch
        }
        // The one open the closed sheet owes. Nothing is drawn or touchable
        // until it answers.
        let take_relayout = || {
            let Ok(StorageCommand::OpenBook {
                request_id,
                resolve_place,
                previous,
                ..
            }) = STORAGE_COMMANDS.try_receive()
            else {
                panic!("expected the TypeRelayout OpenBook");
            };
            assert!(resolve_place);
            assert!(previous.is_some());
            assert!(STORAGE_COMMANDS.try_receive().is_err());
            assert!(DISPLAY_COMMANDS.try_receive().is_err());
            assert!(!published_touch_frame_meta().active);
            assert_eq!(active_type_relayout_request_id(), Some(request_id));
            assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
            request_id
        };
        let loaded = |request_id, position, place_pending: bool| LibraryEvent::Loaded {
            book_id,
            pages: 72,
            complete: !place_pending,
            chapters: 8,
            current_chapter: 1,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(position),
            text_replaced: false,
            request_tag: loaded_request_tag(request_id),
            place_pending,
            jump_landing: JumpLanding::Chosen,
            layout_stamp: None,
        };
        let no_sleep_yet = || {
            while let Ok(event) = POWER_EVENTS.try_receive() {
                assert!(matches!(event, PowerEvent::Activity(..)));
            }
        };
        let power = InputEvent::Sample {
            button: Some(Button::Power),
            battery_percent: 82,
        };

        // 1. Two choices and Close cost one open.
        assert!(!sleep_through_type_sheet(power_activity_snapshot()));
        let ep_sheet = open_type_sheet(&mut task, &mut cx, &mut map, orientation, ep_read, true);
        assert!(!sleep_through_type_sheet(power_activity_snapshot()));
        let ep_sheet = sample_size(&mut task, &mut cx, &map, ep_sheet);
        let ep_sheet = sample_size(&mut task, &mut cx, &map, ep_sheet);
        INPUT_EVENTS
            .try_send(InputEvent::Touch {
                action: UiAction::DismissReadingOverlay,
                frame_epoch: ep_sheet,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        let relayout_id = take_relayout();

        // The matching provisional reply must not release either gate or
        // paint a page before its anchor resolves.
        LIBRARY_EVENTS
            .try_send(loaded(relayout_id, 0, true))
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(DISPLAY_COMMANDS.try_receive().is_err());
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
        INPUT_EVENTS
            .try_send(InputEvent::button(Button::PageNext))
            .unwrap();
        INPUT_EVENTS.try_send(InputEvent::home_tap(82)).unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(STORAGE_COMMANDS.try_receive().is_err());
        assert!(DISPLAY_COMMANDS.try_receive().is_err());
        // The frontlight still answers.
        INPUT_EVENTS
            .try_send(InputEvent::ToggleFrontlight {
                battery_percent: 82,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::StoreFrontlight(_))
        ));

        // Remapped position on a different page must NOT trigger ExtendSection or StoreProgress.
        LIBRARY_EVENTS
            .try_send(loaded(relayout_id, 15, false))
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(STORAGE_COMMANDS.try_receive().is_err());
        let laid_out = next_render();
        assert_eq!(laid_out.page, 15);
        assert_eq!(laid_out.reading_overlay, ReadingOverlay::None);
        assert!(!laid_out.touch_reading_hub.relayout_pending());
        assert!(!laid_out.touch_reading_hub.type_sample());
        // Still vetoes idle sleep until Settled completes.
        assert!(sleep_vetoed_by_touch(SleepTrigger::Idle));
        map.reset(laid_out.orientation, AppView::Reading, TouchModal::None);
        publish_touch_frame(&map);
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));

        // 2. Power, or the idle timeout, with a choice waiting closes the
        //    sheet and sleeps once the new page, or the old one after a
        //    refused open, is on the panel. An idle sleep stays the power
        //    task's own, so a finger or the browser can still stop it.
        for (idle, refused) in [(false, false), (false, true), (true, false)] {
            let ep_sheet = open_type_sheet(
                &mut task,
                &mut cx,
                &mut map,
                orientation,
                published_touch_frame_meta().epoch,
                true,
            );
            sample_size(&mut task, &mut cx, &map, ep_sheet);
            while POWER_EVENTS.try_receive().is_ok() {}
            let mut activity = power_activity_snapshot();
            if idle {
                // A finger down, or a press since the power task looked, means
                // the reader is back, so the sheet stays.
                set_touch_contact_veto(true);
                assert!(sleep_through_type_sheet(activity));
                assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
                assert!(STORAGE_COMMANDS.try_receive().is_err());
                set_touch_contact_veto(false);
                assert!(sleep_through_type_sheet(activity));
                note_physical_input_activity(AppView::Reading);
                assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
                assert!(STORAGE_COMMANDS.try_receive().is_err());

                activity = power_activity_snapshot();
                assert!(sleep_through_type_sheet(activity));
            } else {
                INPUT_EVENTS.try_send(power).unwrap();
            }
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let relayout_id = take_relayout();
            no_sleep_yet();
            LIBRARY_EVENTS
                .try_send(if refused {
                    LibraryEvent::BookOpenFailed {
                        book_id,
                        catalog_mismatch: false,
                        catalog_epoch: None,
                        request_tag: loaded_request_tag(relayout_id),
                    }
                } else {
                    loaded(relayout_id, 9, false)
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let landed = next_render();
            assert_eq!(landed.reading_overlay, ReadingOverlay::None);
            no_sleep_yet();
            map.reset(landed.orientation, AppView::Reading, TouchModal::None);
            publish_touch_frame(&map);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(!type_relayout_work_pending());
            if idle {
                assert!(POWER_EVENTS.try_receive().is_err());
                assert!(!sleep_vetoed_by_touch(SleepTrigger::Idle));
                let latest = power_activity_snapshot();
                assert_eq!(
                    activity.cancellation_since(latest, SleepTrigger::Idle),
                    None
                );
            } else {
                assert!(matches!(
                    POWER_EVENTS.try_receive(),
                    Ok(PowerEvent::SleepNow { .. })
                ));
            }
        }

        clear_type_relayout_request(None);
        drain_all_fw_common_channels();
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_hub_light_toggle_restore_and_power_during_track_drag() {
        use app_core::touch::{
            CancelReason, ContactIdentity, EdgeSide, EdgeSlideEndReason, EdgeSlideEvent,
            EdgeSlideKind, HitMap, Rect, TouchModal, UiAction,
        };
        use app_core::{ReadingOverlay, UiInputModel};

        let _global_guard = channels::test_global_lock();
        let mut cx = Context::from_waker(Waker::noop());

        fn open_hub<F: core::future::Future<Output = ()>>(
            task: &mut core::pin::Pin<&mut F>,
            cx: &mut Context<'_>,
        ) -> u32 {
            drain_all_fw_common_channels();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            assert!(matches!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::LoadCatalogCache)
            ));
            INPUT_EVENTS
                .try_send(InputEvent::Sample {
                    button: None,
                    battery_percent: 80,
                })
                .unwrap();
            LIBRARY_EVENTS
                .try_send(LibraryEvent::Scanned {
                    count: 0,
                    catalog_epoch: 1,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            let DisplayCommand::Render(home_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("Home render expected");
            };
            assert_eq!(home_req.view, AppView::Home);
            let mut home_map = HitMap::EMPTY;
            home_map.reset(
                DisplayOrientation::PortraitButtonsLeft,
                AppView::Home,
                TouchModal::None,
            );
            publish_touch_frame(&home_map);
            let home_ep = published_touch_frame_meta().epoch;
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));

            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::OpenView(AppView::Reading),
                    frame_epoch: home_ep,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            let _ = DISPLAY_COMMANDS.try_receive().unwrap();
            let read_ep = publish_reading_hit_map(true);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));

            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                    frame_epoch: read_ep,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            let DisplayCommand::Render(hub_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("Hub render expected");
            };
            assert_eq!(hub_req.reading_overlay, ReadingOverlay::TouchHub);
            let mut hub_map = HitMap::EMPTY;
            hub_map.reset(
                DisplayOrientation::PortraitButtonsLeft,
                AppView::Reading,
                TouchModal::ReadingSheet,
            );
            hub_map.push_light_track(false, Rect::new(88, 600, 304, 56));
            hub_map.push_light_track(true, Rect::new(88, 656, 304, 56));
            publish_touch_frame(&hub_map);
            let hub_ep = published_touch_frame_meta().epoch;
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            while STORAGE_COMMANDS.try_receive().is_ok() {}
            while POWER_EVENTS.try_receive().is_ok() {}
            hub_ep
        }

        // 0. A track drag repaints the hub as it goes, one repaint at a time,
        //    and a second drag may begin while the last repaint is in flight.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let mut hub_map = HitMap::EMPTY;
            hub_map.reset(
                DisplayOrientation::PortraitButtonsLeft,
                AppView::Reading,
                TouchModal::ReadingSheet,
            );
            hub_map.push_light_track(false, Rect::new(88, 600, 304, 56));
            hub_map.push_light_track(true, Rect::new(88, 656, 304, 56));
            let slide = |id, total_dy, kind| EdgeSlideEvent {
                contact: ContactIdentity {
                    id,
                    frame_epoch: hub_ep,
                },
                side: EdgeSide::BrightnessTrack,
                total_dy,
                kind,
            };
            let take_render = || match DISPLAY_COMMANDS.try_receive() {
                Ok(DisplayCommand::Render(req)) => {
                    assert_eq!(req.reading_overlay, ReadingOverlay::TouchHub);
                    Some(req.frontlight_brightness)
                }
                Ok(other) => panic!("unexpected display command {other:?}"),
                Err(_) => None,
            };
            // The display's two ends of a light repaint.
            let start_repaint = || assert!(fence_touch_frame_for_render(FrameCarry::HubLight));
            let end_repaint = || {
                publish_carried_touch_frame(&hub_map);
                assert_eq!(published_touch_frame_meta().epoch, hub_ep);
                DISPLAY_EVENTS
                    .try_send(DisplayEvent::Settled {
                        chapter_cursor: None,
                        firmware_prompt: None,
                    })
                    .unwrap();
            };

            assert!(publish_edge_slide_event(slide(
                1,
                500,
                EdgeSlideKind::Start
            )));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(take_render(), Some(50));

            // The finger moves on while the panel updates. The light follows
            // at once, and one repaint waits for the panel.
            start_repaint();
            for (permille, level) in [(700, 70), (800, 80)] {
                assert!(publish_edge_slide_event(slide(
                    1,
                    permille,
                    EdgeSlideKind::Update
                )));
                assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
                assert_eq!(latest_frontlight_pwm().brightness, level);
                assert_eq!(take_render(), None);
            }
            end_repaint();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(take_render(), Some(80));
            assert_eq!(take_render(), None);

            // The lift lands one level on, during that repaint. It saves
            // once, and its level is drawn when the panel is free.
            start_repaint();
            assert!(publish_edge_slide_event(slide(
                1,
                900,
                EdgeSlideKind::End(EdgeSlideEndReason::Released)
            )));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(latest_frontlight_pwm().brightness, 90);
            assert_eq!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::StoreFrontlight(SavedLight {
                    brightness: 90,
                    warmth: 0,
                    auto_warmth: AutoWarmth::OFF
                }))
            );
            assert_eq!(take_render(), None);
            end_repaint();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(take_render(), Some(90));
            // A new drag begins while that repaint is in flight.
            start_repaint();
            assert!(published_touch_frame_meta().light_repaint);
            assert!(publish_edge_slide_event(slide(
                2,
                300,
                EdgeSlideKind::Start
            )));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(latest_frontlight_pwm().brightness, 30);
            end_repaint();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(take_render(), Some(30));

            // Any other render retires the frame, and the drag with it.
            invalidate_touch_frame();
            assert!(publish_edge_slide_event(slide(
                2,
                900,
                EdgeSlideKind::Update
            )));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(latest_frontlight_pwm().brightness, 30);
        }

        // 1. ToggleFrontlight repaints the Reader Hub on both on and off transitions.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let _hub_ep = open_hub(&mut task, &mut cx);

            INPUT_EVENTS
                .try_send(InputEvent::ToggleFrontlight {
                    battery_percent: 80,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected hub repaint after ToggleFrontlight on");
            };
            assert_eq!(req.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(
                req.frontlight_brightness,
                app_core::DEFAULT_FRONTLIGHT_TOGGLE_BRIGHTNESS
            );
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

            INPUT_EVENTS
                .try_send(InputEvent::ToggleFrontlight {
                    battery_percent: 80,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected hub repaint after ToggleFrontlight off");
            };
            assert_eq!(req.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(req.frontlight_brightness, 0);
        }

        // 2. Power during a hub track drag does not queue a hub Render ahead of Sleep.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let c1 = ContactIdentity {
                id: 1,
                frame_epoch: hub_ep,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // The knob follows the finger, so the drag repaints the hub.
            let DisplayCommand::Render(req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(req.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(req.frontlight_brightness, 50);
            assert!(DISPLAY_COMMANDS.try_receive().is_err());

            // Mirror input.rs: Power cancels the drag, clears touch veto, then sends Power.
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            }));
            set_touch_contact_veto(false);
            note_physical_input_activity(AppView::Reading);
            INPUT_EVENTS
                .try_send(InputEvent::button(Button::Power))
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // Poll again so any immediately-ready step_repaint_deadline would fire if left armed.
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

            assert_eq!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::StoreFrontlight(SavedLight {
                    brightness: 50,
                    warmth: 0,
                    auto_warmth: AutoWarmth::OFF
                }))
            );
            let mut saw_sleep = false;
            while let Ok(pev) = POWER_EVENTS.try_receive() {
                if matches!(pev, PowerEvent::SleepNow { .. }) {
                    saw_sleep = true;
                }
            }
            assert!(saw_sleep, "expected SleepNow after Power during track drag");
            assert!(
                DISPLAY_COMMANDS.try_receive().is_err(),
                "Power during track drag must not queue a hub Render ahead of Sleep"
            );
        }

        // 2b. Same sequence with STORAGE_COMMANDS saturated (deferred sleep).
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let c2 = ContactIdentity {
                id: 2,
                frame_epoch: hub_ep,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c2,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // The knob follows the finger, so the drag repaints the hub. The
            // display carries the frame through that repaint.
            let DisplayCommand::Render(live) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(live.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(live.frontlight_brightness, 50);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            while POWER_EVENTS.try_receive().is_ok() {}
            for _ in 0..STORAGE_COMMANDS.capacity() {
                STORAGE_COMMANDS
                    .try_send(StorageCommand::RefreshCatalog)
                    .unwrap();
            }
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c2,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            }));
            set_touch_contact_veto(false);
            note_physical_input_activity(AppView::Reading);
            INPUT_EVENTS
                .try_send(InputEvent::button(Button::Power))
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(
                DISPLAY_COMMANDS.try_receive().is_err(),
                "deferred sleep must not queue a hub Render while StoreFrontlight is parked"
            );
            while let Ok(pev) = POWER_EVENTS.try_receive() {
                assert!(
                    !matches!(pev, PowerEvent::SleepNow { .. }),
                    "SleepNow must wait until StoreFrontlight lands"
                );
            }
            while STORAGE_COMMANDS.try_receive().is_ok() {}
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::StoreFrontlight(SavedLight {
                    brightness: 50,
                    warmth: 0,
                    auto_warmth: AutoWarmth::OFF
                }))
            );
            let mut saw_sleep = false;
            while let Ok(pev) = POWER_EVENTS.try_receive() {
                if matches!(pev, PowerEvent::SleepNow { .. }) {
                    saw_sleep = true;
                }
            }
            assert!(saw_sleep, "deferred sleep should release after save lands");
            assert!(
                DISPLAY_COMMANDS.try_receive().is_err(),
                "deferred sleep must not queue a hub Render after save lands"
            );
        }

        // 3a. Direct late FrontlightRestored repaints the Reader Hub.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let _hub_ep = open_hub(&mut task, &mut cx);
            LIBRARY_EVENTS
                .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                    brightness: 50,
                    warmth: 75,
                    auto_warmth: AutoWarmth::OFF,
                }))
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected hub repaint after late FrontlightRestored");
            };
            assert_eq!(req.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!((req.frontlight_brightness, req.frontlight_warmth), (50, 75));
        }

        // 3b. Deferred FrontlightRestored across an unchanged track drag repaints the hub.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let c3 = ContactIdentity {
                id: 3,
                frame_epoch: hub_ep,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c3,
                side: EdgeSide::BrightnessTrack,
                total_dy: 200,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // The knob follows the finger, so the drag repaints the hub. The
            // display carries the frame through that repaint.
            let DisplayCommand::Render(live) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(live.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(live.frontlight_brightness, 20);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            LIBRARY_EVENTS
                .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                    brightness: 50,
                    warmth: 75,
                    auto_warmth: AutoWarmth::OFF,
                }))
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(DISPLAY_COMMANDS.try_receive().is_err());

            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c3,
                side: EdgeSide::BrightnessTrack,
                total_dy: 0,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(latest_frontlight_change(), None);
            let DisplayCommand::Render(req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected hub repaint after deferred FrontlightRestored");
            };
            assert_eq!(req.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!((req.frontlight_brightness, req.frontlight_warmth), (50, 75));
        }

        drain_all_fw_common_channels();
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_hub_cancelled_deferred_sleep_and_inflight_render_keep_light_repaint() {
        use app_core::touch::{
            CancelReason, ContactIdentity, EdgeSide, EdgeSlideEndReason, EdgeSlideEvent,
            EdgeSlideKind, HitMap, Rect, TouchModal, UiAction,
        };
        use app_core::{
            JumpLanding, ReadingOverlay, UiInputModel, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS,
        };

        let _global_guard = channels::test_global_lock();
        let mut cx = Context::from_waker(Waker::noop());

        fn open_hub<F: core::future::Future<Output = ()>>(
            task: &mut core::pin::Pin<&mut F>,
            cx: &mut Context<'_>,
        ) -> u32 {
            drain_all_fw_common_channels();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            assert!(matches!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::LoadCatalogCache)
            ));
            INPUT_EVENTS
                .try_send(InputEvent::Sample {
                    button: None,
                    battery_percent: 80,
                })
                .unwrap();
            LIBRARY_EVENTS
                .try_send(LibraryEvent::Scanned {
                    count: 0,
                    catalog_epoch: 1,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            let DisplayCommand::Render(home_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("Home render expected");
            };
            assert_eq!(home_req.view, AppView::Home);
            let mut home_map = HitMap::EMPTY;
            home_map.reset(
                DisplayOrientation::PortraitButtonsLeft,
                AppView::Home,
                TouchModal::None,
            );
            publish_touch_frame(&home_map);
            let home_ep = published_touch_frame_meta().epoch;
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));

            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::OpenView(AppView::Reading),
                    frame_epoch: home_ep,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            let _ = DISPLAY_COMMANDS.try_receive().unwrap();
            let read_ep = publish_reading_hit_map(true);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));

            INPUT_EVENTS
                .try_send(InputEvent::Touch {
                    action: UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                    frame_epoch: read_ep,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            let DisplayCommand::Render(hub_req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("Hub render expected");
            };
            assert_eq!(hub_req.reading_overlay, ReadingOverlay::TouchHub);
            let mut hub_map = HitMap::EMPTY;
            hub_map.reset(
                DisplayOrientation::PortraitButtonsLeft,
                AppView::Reading,
                TouchModal::ReadingSheet,
            );
            hub_map.push_light_track(false, Rect::new(88, 600, 304, 56));
            hub_map.push_light_track(true, Rect::new(88, 656, 304, 56));
            publish_touch_frame(&hub_map);
            let hub_ep = published_touch_frame_meta().epoch;
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
            while STORAGE_COMMANDS.try_receive().is_ok() {}
            while POWER_EVENTS.try_receive().is_ok() {}
            hub_ep
        }

        let loaded_event = || LibraryEvent::Loaded {
            book_id: 1,
            pages: 1,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: true,
            request_tag: 0,
            place_pending: false,
            jump_landing: JumpLanding::Chosen,
            layout_stamp: None,
        };

        // 1. Cancelled deferred sleep resumes the owed hub repaint.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let c1 = ContactIdentity {
                id: 1,
                frame_epoch: hub_ep,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            while POWER_EVENTS.try_receive().is_ok() {}
            // The knob follows the finger, so the drag repaints the hub. The
            // display carries the frame through that repaint.
            let DisplayCommand::Render(live) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(live.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(live.frontlight_brightness, 50);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            for _ in 0..STORAGE_COMMANDS.capacity() {
                STORAGE_COMMANDS
                    .try_send(StorageCommand::RefreshCatalog)
                    .unwrap();
            }
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            }));
            set_touch_contact_veto(false);
            note_physical_input_activity(AppView::Reading);
            INPUT_EVENTS
                .try_send(InputEvent::button(Button::Power))
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(
                DISPLAY_COMMANDS.try_receive().is_err(),
                "deferred sleep must hold the hub repaint while StoreFrontlight is parked"
            );
            while let Ok(pev) = POWER_EVENTS.try_receive() {
                assert!(
                    !matches!(pev, PowerEvent::SleepNow { .. }),
                    "SleepNow must wait until StoreFrontlight lands"
                );
            }

            // Simulate a touch-down cancelling sleep without dispatching an InputEvent.
            note_physical_input_activity(AppView::Reading);
            while STORAGE_COMMANDS.try_receive().is_ok() {}
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::StoreFrontlight(SavedLight {
                    brightness: 50,
                    warmth: 0,
                    auto_warmth: AutoWarmth::OFF
                }))
            );
            while let Ok(pev) = POWER_EVENTS.try_receive() {
                assert!(
                    !matches!(pev, PowerEvent::SleepNow { .. }),
                    "cancelled deferred sleep must not emit SleepNow"
                );
            }
            let DisplayCommand::Render(req) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected hub repaint after deferred sleep was cancelled");
            };
            assert_eq!(req.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!((req.frontlight_brightness, req.frontlight_warmth), (50, 0));
        }

        // 2. Changed track drag + deferred FrontlightRestored interrupted by Loaded
        //    repaints again after Settled with the merged light values.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let c2 = ContactIdentity {
                id: 2,
                frame_epoch: hub_ep,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c2,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // The knob follows the finger, so the drag repaints the hub. The
            // display carries the frame through that repaint.
            let DisplayCommand::Render(live) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(live.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(live.frontlight_brightness, 50);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            LIBRARY_EVENTS
                .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                    brightness: 40,
                    warmth: 75,
                    auto_warmth: AutoWarmth::OFF,
                }))
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(DISPLAY_COMMANDS.try_receive().is_err());

            LIBRARY_EVENTS.try_send(loaded_event()).unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req1) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected first render from Loaded");
            };
            assert_eq!(
                (req1.frontlight_brightness, req1.frontlight_warmth),
                (50, 0)
            );
            assert_eq!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::StoreFrontlight(SavedLight {
                    brightness: 50,
                    warmth: 75,
                    auto_warmth: AutoWarmth::OFF
                }))
            );

            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req2) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected follow-up hub render with merged deferred restore");
            };
            assert_eq!(req2.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(
                (req2.frontlight_brightness, req2.frontlight_warmth),
                (50, 75)
            );
        }

        // 3. Unchanged track drag + deferred FrontlightRestored interrupted by Loaded
        //    repaints again after Settled with the restored light values.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let c3 = ContactIdentity {
                id: 3,
                frame_epoch: hub_ep,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c3,
                side: EdgeSide::BrightnessTrack,
                total_dy: 200,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // The knob follows the finger, so the drag repaints the hub. The
            // display carries the frame through that repaint.
            let DisplayCommand::Render(live) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(live.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(live.frontlight_brightness, 20);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c3,
                side: EdgeSide::BrightnessTrack,
                total_dy: 0,
                kind: EdgeSlideKind::Update,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // The knob follows the finger, so the drag repaints the hub. The
            // display carries the frame through that repaint.
            let DisplayCommand::Render(live) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(live.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(live.frontlight_brightness, 0);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            LIBRARY_EVENTS
                .try_send(LibraryEvent::FrontlightRestored(SavedLight {
                    brightness: 40,
                    warmth: 75,
                    auto_warmth: AutoWarmth::OFF,
                }))
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(DISPLAY_COMMANDS.try_receive().is_err());

            LIBRARY_EVENTS.try_send(loaded_event()).unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req1) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected first render from Loaded");
            };
            assert_eq!((req1.frontlight_brightness, req1.frontlight_warmth), (0, 0));
            assert!(STORAGE_COMMANDS.try_receive().is_err());

            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req2) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected follow-up hub render with deferred FrontlightRestored");
            };
            assert_eq!(req2.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(
                (req2.frontlight_brightness, req2.frontlight_warmth),
                (40, 75)
            );
        }

        // 4. Changed track drag without deferred restore interrupted by Loaded
        //    does not schedule a duplicate follow-up render.
        {
            let mut task = pin!(app::run_with_input_model(
                None,
                true,
                false,
                UiInputModel::TouchFirst
            ));
            let hub_ep = open_hub(&mut task, &mut cx);
            let c4 = ContactIdentity {
                id: 4,
                frame_epoch: hub_ep,
            };
            assert!(publish_edge_slide_event(EdgeSlideEvent {
                contact: c4,
                side: EdgeSide::BrightnessTrack,
                total_dy: 500,
                kind: EdgeSlideKind::Start,
            }));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            // The knob follows the finger, so the drag repaints the hub. The
            // display carries the frame through that repaint.
            let DisplayCommand::Render(live) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected a hub repaint during the track drag");
            };
            assert_eq!(live.reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(live.frontlight_brightness, 50);
            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

            LIBRARY_EVENTS.try_send(loaded_event()).unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            let DisplayCommand::Render(req1) = DISPLAY_COMMANDS.try_receive().unwrap() else {
                panic!("expected first render from Loaded");
            };
            assert_eq!(
                (req1.frontlight_brightness, req1.frontlight_warmth),
                (50, 0)
            );
            assert_eq!(
                STORAGE_COMMANDS.try_receive(),
                Ok(StorageCommand::StoreFrontlight(SavedLight {
                    brightness: 50,
                    warmth: 0,
                    auto_warmth: AutoWarmth::OFF
                }))
            );

            DISPLAY_EVENTS
                .try_send(DisplayEvent::Settled {
                    chapter_cursor: None,
                    firmware_prompt: None,
                })
                .unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(
                DISPLAY_COMMANDS.try_receive().is_err(),
                "Loaded already drew the dragged value; no duplicate render should follow"
            );
        }

        drain_all_fw_common_channels();
    }

    #[test]
    fn firmware_prompt_waits_for_drawn_ack_including_held_restore() {
        let _global_guard = channels::test_global_lock();
        let drain = || {
            while INPUT_EVENTS.try_receive().is_ok() {}
            while DISPLAY_COMMANDS.try_receive().is_ok() {}
            while DISPLAY_EVENTS.try_receive().is_ok() {}
            while STORAGE_COMMANDS.try_receive().is_ok() {}
            while LIBRARY_EVENTS.try_receive().is_ok() {}
            while POWER_EVENTS.try_receive().is_ok() {}
            while SYNC_EVENTS.try_receive().is_ok() {}
            while SYNC_COMMANDS.try_receive().is_ok() {}
        };
        drain();

        let mut task = pin!(app::run(None));
        let mut cx = Context::from_waker(Waker::noop());
        fn settle_pending<F: Future>(
            task: &mut core::pin::Pin<&mut F>,
            cx: &mut Context<'_>,
        ) -> Option<app_core::RenderRequest> {
            let mut last = None;
            loop {
                assert!(matches!(task.as_mut().poll(cx), Poll::Pending));
                let mut saw = false;
                while let Ok(cmd) = DISPLAY_COMMANDS.try_receive() {
                    if let DisplayCommand::Render(req) = cmd {
                        last = Some(req);
                        saw = true;
                        DISPLAY_EVENTS
                            .try_send(DisplayEvent::Settled {
                                chapter_cursor: None,
                                firmware_prompt: None,
                            })
                            .unwrap();
                    }
                }
                if !saw {
                    break;
                }
            }
            last
        }

        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        assert!(matches!(
            STORAGE_COMMANDS.try_receive(),
            Ok(StorageCommand::LoadCatalogCache)
        ));

        // Seed battery and finish boot scan so the first frame paints.
        INPUT_EVENTS
            .try_send(InputEvent::Sample {
                button: None,
                battery_percent: 80,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        LIBRARY_EVENTS
            .try_send(LibraryEvent::Scanned {
                count: 1,
                catalog_epoch: 1,
            })
            .unwrap();
        let boot_req = settle_pending(&mut task, &mut cx).expect("boot render");
        assert_eq!(boot_req.view, AppView::Home);

        // On Home, Previous opens Wireless directly. Confirm starts the session.
        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Previous))
            .unwrap();
        let wireless_req = settle_pending(&mut task, &mut cx).expect("wireless render");
        assert_eq!(wireless_req.view, AppView::Wireless);
        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Confirm))
            .unwrap();
        let _ = settle_pending(&mut task, &mut cx);
        assert_eq!(SYNC_COMMANDS.try_receive(), Ok(SyncCommand::Start));

        // Shelf is serving, then firmware arrives while card session settles
        // the render as undrawn (firmware_prompt: None).
        SYNC_EVENTS
            .try_send(SyncEvent::Serving(app_core::ShelfAddress::demo([
                10, 0, 0, 2,
            ])))
            .unwrap();
        let serving_req = settle_pending(&mut task, &mut cx).expect("serving render");
        assert!(matches!(serving_req.sync_status, SyncStatus::Serving(_)));

        SYNC_EVENTS
            .try_send(SyncEvent::FirmwareReady(Some([0, 12, 0])))
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(prompt_req) =
            DISPLAY_COMMANDS.try_receive().expect("prompt render")
        else {
            panic!("expected firmware prompt render");
        };
        let prompt_id = prompt_req
            .firmware_prompt_id()
            .expect("render must carry firmware prompt id");

        // Undrawn settle clears `rendering` without unlocking Install or Not now.
        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: None,
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

        for button in [Button::Confirm, Button::Back] {
            INPUT_EVENTS.try_send(InputEvent::button(button)).unwrap();
            assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
            assert!(
                SYNC_COMMANDS.try_receive().is_err(),
                "{button:?} must not emit a sync command before the question is drawn"
            );
        }

        // Held-restore completes drawing the question and sends FirmwarePromptShown.
        DISPLAY_EVENTS
            .try_send(DisplayEvent::FirmwarePromptShown(prompt_id))
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Confirm))
            .unwrap();
        let _ = settle_pending(&mut task, &mut cx);
        assert_eq!(
            SYNC_COMMANDS.try_receive(),
            Ok(SyncCommand::InstallFirmware)
        );

        // Failed arm moves to ServingError; a subsequent FirmwareReady unlocked
        // directly by Settled { firmware_prompt: Some(id) } also works.
        SYNC_EVENTS
            .try_send(SyncEvent::Failed(SyncError::Storage))
            .unwrap();
        let error_req = settle_pending(&mut task, &mut cx).expect("serving error render");
        assert!(matches!(
            error_req.sync_status,
            SyncStatus::ServingError(_, SyncError::Storage)
        ));

        SYNC_EVENTS
            .try_send(SyncEvent::FirmwareReady(Some([0, 13, 0])))
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
        let DisplayCommand::Render(next_prompt_req) =
            DISPLAY_COMMANDS.try_receive().expect("next prompt render")
        else {
            panic!("expected second firmware prompt render");
        };
        let next_prompt_id = next_prompt_req
            .firmware_prompt_id()
            .expect("second render must carry firmware prompt id");
        assert_ne!(next_prompt_id, prompt_id);

        DISPLAY_EVENTS
            .try_send(DisplayEvent::Settled {
                chapter_cursor: None,
                firmware_prompt: Some(next_prompt_id),
            })
            .unwrap();
        assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));

        INPUT_EVENTS
            .try_send(InputEvent::button(Button::Confirm))
            .unwrap();
        let _ = settle_pending(&mut task, &mut cx);
        assert_eq!(
            SYNC_COMMANDS.try_receive(),
            Ok(SyncCommand::InstallFirmware)
        );

        drain();
    }

    #[test]
    fn held_prompt_shown_does_not_drop_following_render_ack() {
        let _global_guard = channels::test_global_lock();
        let drain = || {
            while INPUT_EVENTS.try_receive().is_ok() {}
            while DISPLAY_COMMANDS.try_receive().is_ok() {}
            while DISPLAY_EVENTS.try_receive().is_ok() {}
            while STORAGE_COMMANDS.try_receive().is_ok() {}
            while LIBRARY_EVENTS.try_receive().is_ok() {}
            while POWER_EVENTS.try_receive().is_ok() {}
            while SYNC_EVENTS.try_receive().is_ok() {}
            while SYNC_COMMANDS.try_receive().is_ok() {}
            while channels::display_event_holder().pending().is_some() {
                let _ = DISPLAY_EVENTS.try_receive();
                let mut placer = pin!(channels::place_held_display_event());
                let mut cx = Context::from_waker(Waker::noop());
                let _ = placer.as_mut().poll(&mut cx);
            }
        };
        drain();

        // Fill DISPLAY_EVENTS with non-settling notifications so both the
        // held-restore prompt ack and the queued render ack spill into the
        // holder.
        for _ in 0..app_core::DISPLAY_EVENT_SLOTS {
            DISPLAY_EVENTS.try_send(DisplayEvent::Asleep).unwrap();
        }
        let ack = DisplayEvent::Settled {
            chapter_cursor: None,
            firmware_prompt: None,
        };
        channels::send_display_event(&DisplayEvent::FirmwarePromptShown(4));
        channels::send_display_event(&ack);

        // Drain the channel and deliver held events via the real placer.
        let mut received = heapless::Vec::<DisplayEvent, 16>::new();
        while DISPLAY_EVENTS.try_receive().is_ok() {}
        while channels::display_event_holder().pending().is_some() {
            let mut placer = pin!(channels::place_held_display_event());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(placer.as_mut().poll(&mut cx), Poll::Ready(())));
            while let Ok(ev) = DISPLAY_EVENTS.try_receive() {
                received.push(ev).unwrap();
            }
        }
        assert_eq!(
            received.as_slice(),
            &[ack, DisplayEvent::FirmwarePromptShown(4)]
        );

        drain();
    }
}
