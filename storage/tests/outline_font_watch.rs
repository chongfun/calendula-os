//! Running out of memory resets the reader. Work on card fonts asks for memory
//! only while it is watched, so that the next start knows to leave them out.
#![cfg(feature = "outline-fonts")]

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use app_core::Button;
use display::font::{FontFamily, FontSize, FontWeight, TypeSettings};
use storage::card::Card as _;
use storage::outline_fonts::{OutlineFonts, Tones, LOADED_BYTES};
use support::{epub_with_body, Card, Device};

static TTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.ttf");

thread_local! {
    static WATCHED: Cell<bool> = const { Cell::new(false) };
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    /// Requests for memory, watched and not.
    static REQUESTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

struct Counted;

#[global_allocator]
static HEAP: Counted = Counted;

// SAFETY: every call goes to the system allocator unchanged.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.get() {
            let (watched, not) = REQUESTS.get();
            REQUESTS.set(if WATCHED.get() {
                (watched + 1, not)
            } else {
                (watched, not + 1)
            });
        }
        // SAFETY: the caller keeps the contract of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: the caller keeps the contract of `dealloc`.
        unsafe { System.dealloc(at, layout) }
    }
}

/// Runs `work`, and checks that it asked for memory only while watched.
fn check<R>(what: &str, work: impl FnOnce() -> R) -> R {
    REQUESTS.set((0, 0));
    COUNTING.set(true);
    let done = work();
    COUNTING.set(false);
    let (watched, not) = REQUESTS.get();
    assert!(watched > 0, "{what} did no font work");
    assert_eq!(not, 0, "{what} asked for memory while not watched");
    assert!(!WATCHED.get(), "{what} is still watched");
    done
}

#[test]
fn card_font_work_asks_for_memory_only_while_watched() {
    let card = Card::blank();
    card.put(
        "BOOKS/Watched.epub",
        &epub_with_body("Watched", "<p>A page to <b>draw</b>.</p>", 17),
    );
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put("READER/FONTS/A long family name/Literata.ttf", TTF);

    let mut device = Device::wake(&card);
    let fonts = OutlineFonts::new(LOADED_BYTES, Tones::WithGray);
    let fonts = fonts.watched_by(|busy| WATCHED.set(busy));
    device.metrics.use_outline_fonts(Some(fonts));
    check("a scan", || {
        storage::book_build::scan_font_packs(
            &mut device.card,
            &mut device.store,
            &mut device.metrics,
        )
    });
    assert_eq!(device.metrics.outline_family_count(), 1);

    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = 0;
    device.open_library();
    device.point_at("Watched.epub");
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();

    let settings = TypeSettings {
        size: FontSize::Large,
        weight: FontWeight::Heavy,
        ..device.store.type_settings()
    };
    assert_eq!(settings.family, FontFamily::Custom);
    let mut fonts = OutlineFonts::new(LOADED_BYTES, Tones::WithGray);
    fonts = fonts.watched_by(|busy| WATCHED.set(busy));
    let scanned = device.card.with_root(|root| fonts.scan(root));
    assert_eq!(scanned, Ok(Ok(())));
    check("measuring", || {
        fonts.measure(&mut device.card, 0, settings.size, settings.weight)
    })
    .expect("a usable font");
    check("drawing ahead", || fonts.draw_ahead(&mut || true));
    check("saving letters", || fonts.save_letters(&mut device.card));
    let mut woken = OutlineFonts::new(LOADED_BYTES, Tones::WithGray);
    woken = woken.watched_by(|busy| WATCHED.set(busy));
    let scanned = device.card.with_root(|root| woken.scan(root));
    assert_eq!(scanned, Ok(Ok(())));
    check("reading what is saved", || {
        woken.measure(&mut device.card, 0, settings.size, settings.weight)
    })
    .expect("a usable font");

    let request = device.frame().expect("a frame is up");
    check("drawing letters", || {
        storage::views::prepare_letters(
            &mut device.card,
            request,
            &device.store,
            &mut device.metrics,
        )
    });

    #[cfg(feature = "touch-ui")]
    {
        let mut sample = request;
        sample.input_model = app_core::UiInputModel::TouchFirst;
        sample.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
        sample.touch_reading_hub = sample.touch_reading_hub.with_type_sample(true);
        sample.font_size = FontSize::Large;
        check("a sample", || {
            storage::views::prepare_letters(
                &mut device.card,
                sample,
                &device.store,
                &mut device.metrics,
            )
        });
    }
}
