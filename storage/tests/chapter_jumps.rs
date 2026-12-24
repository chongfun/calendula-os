//! Choosing a chapter from the list, when its text will not come off the card.
//!
//! Tests run the real storage task over a FAT image and the real reducer over
//! its events. See `support`.

mod support;

use app_core::{AppView, Button, LibraryEvent};
use support::{epub, Card, Device};

const BOOK: &str = "86 - Volume 02.epub";
const HOME: &str = "BOOKS/86/86 - Volume 02.epub";

/// A book open on its first page, fully built, with the chapter list showing.
fn on_the_chapter_list() -> (Card, Device) {
    let card = Card::blank();
    card.put(HOME, &epub("86 Volume 2", 6, 2));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    assert_eq!(device.app.view, AppView::Reading);
    // Portrait: the first press shows the key sheet, the second acts on it.
    device.press(Button::Confirm);
    device.press(Button::Confirm);
    assert_eq!(device.app.view, AppView::Chapters);
    (card, device)
}

/// The one book's cache directory, as `READER/CACHE2/<key>`.
fn cache_dir(card: &Card) -> String {
    let keys = card.list("READER/CACHE2");
    assert_eq!(keys.len(), 1, "one book, one cache directory: {keys:?}");
    format!("READER/CACHE2/{}", keys[0])
}

/// Pick the last chapter, and return the events its jump produced.
fn jump_to_last_chapter(device: &mut Device) -> Vec<LibraryEvent> {
    device.press(Button::Previous);
    let before = device.log.len();
    device.press(Button::Confirm);
    device.log[before..].to_vec()
}

/// With the book and its index gone, no page of it loads. The jump says the
/// book is unreadable instead of announcing a page nothing loaded.
#[test]
fn a_chapter_jump_with_nothing_to_load_marks_the_book_unreadable() {
    let (card, mut device) = on_the_chapter_list();
    let book_id = device.app.book_id;
    let dir = cache_dir(&card);
    card.delete(HOME);
    card.delete(&format!("{dir}/BOOK.BIN"));

    let events = jump_to_last_chapter(&mut device);

    assert!(
        events.iter().any(|event| matches!(
            event,
            LibraryEvent::BookOpenUnreadable { book_id: id, .. } if *id == book_id
        )),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, LibraryEvent::Loaded { .. })),
        "no page was announced: {events:?}"
    );
    assert!(device.app.book_unreadable());
    assert_eq!(device.app.view, AppView::Reading, "the book stays selected");
}

/// With the last chapter's section, the book and its content stream gone, the
/// jump falls back to the first page, which still loads from the cache.
#[test]
fn a_chapter_jump_whose_section_will_not_load_lands_on_the_first_page() {
    let (card, mut device) = on_the_chapter_list();
    let book_id = device.app.book_id;
    let dir = cache_dir(&card);
    let sections = format!("{dir}/SECTIONS");
    let mut names = card.list(&sections);
    names.sort();
    assert!(
        names.len() > 1,
        "the book spans several sections: {names:?}"
    );
    // The content stream would rebuild the section without the book.
    card.delete(HOME);
    card.delete(&format!("{dir}/CONT.BIN"));
    card.delete(&format!("{sections}/{}", names.last().unwrap()));

    let events = jump_to_last_chapter(&mut device);

    let landed = events.iter().find_map(|e| match *e {
        LibraryEvent::Loaded {
            book_id: id,
            position,
            ..
        } if id == book_id => Some(position),
        _ => None,
    });
    assert_eq!(landed, Some(Some(0)), "{events:?}");
    assert!(!device.app.book_unreadable());
    assert_eq!(device.app.page, 0);
}

/// The Contents screen numbers a chapter's first page from 1, whichever
/// store holds the list. The on-card list passed the 0-based start page into
/// the row, so every number read one low and the first chapter showed none.
#[test]
fn contents_rows_number_pages_from_one() {
    let card = Card::blank();
    card.put(HOME, &epub("86 Volume 2", 6, 2));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.point_at(BOOK);
    device.press(Button::Confirm);
    device.settle();
    let resident: Vec<u32> = (0..device.store.toc_count())
        .map(|i| device.store.toc_item(i).expect("resident row").page)
        .collect();
    assert_eq!(resident.first(), Some(&1), "{resident:?}");

    // Portrait: the first press shows the key sheet, the second opens Contents.
    device.press(Button::Confirm);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Chapters);
    assert!(device.store.text_holds_toc(), "the list came off the card");
    let listed: Vec<u32> = (0..device.store.overview_chapter_count())
        .map(|i| device.store.overview_row_page(i))
        .collect();
    assert_eq!(listed, resident);
}

/// The chapter count announced by a Loaded event.
fn loaded_chapters(events: &[LibraryEvent]) -> Option<u16> {
    events.iter().rev().find_map(|event| match event {
        LibraryEvent::Loaded { chapters, .. } => Some(*chapters),
        _ => None,
    })
}

/// A jump reloads the book, and with it the resident chapter list, which
/// holds 128. The count from the Contents visit stays, so a longer book is
/// not announced short. Another book still reports its own count.
#[test]
fn a_chapter_jump_keeps_the_full_count_past_the_resident_cap() {
    let card = Card::blank();
    card.put("BOOKS/Shelf/Long.epub", &epub("Long", 140, 3));
    card.put("BOOKS/Shelf/Short.epub", &epub("Short", 6, 2));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose("Long.epub");
    device.settle();
    // Portrait: the first press shows the key sheet, the second opens Contents.
    device.press(Button::Confirm);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Chapters);
    assert_eq!(device.store.overview_chapter_count(), 140);

    let events = jump_to_last_chapter(&mut device);
    assert_eq!(loaded_chapters(&events), Some(140), "{events:?}");

    // Portrait: the first press shows the key sheet, the second goes Home.
    // The library reopens in the book's folder.
    device.press(Button::Back);
    device.press(Button::Back);
    device.open_library();
    let before = device.log.len();
    device.choose("Short.epub");
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(loaded_chapters(&device.log[before..]), Some(6));
}

/// The scan borrows the section arena but must put the full Contents
/// viewport back, even if the book's catalog row has moved.
#[test]
fn catalog_refresh_restores_the_chapters_window_past_the_resident_cap() {
    const CHAPTERS: usize = 280;
    let card = Card::blank();
    card.put("BOOKS/Shelf/Long.epub", &epub("Long", CHAPTERS, 3));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose("Long.epub");
    device.settle();
    device.press(Button::Confirm);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Chapters);
    let index = device.store.loaded_index.expect("loaded book");
    let book_id = device.app.book_id;
    let identity = device.store.loaded_identity;
    assert!(storage::book_build::ensure_toc_window(
        &mut device.card,
        &mut device.store,
        index,
        CHAPTERS - 1,
        None,
        true,
    ));
    let start = device.store.toc_window_start();
    assert!(start > 0, "the selection must move the TOC window");
    assert!(device.store.toc_record_loaded(CHAPTERS - 1));
    let title = device.store.overview_title_at(CHAPTERS - 1).to_owned();
    assert!(!title.is_empty());

    card.put("BOOKS/A.epub", &epub("A", 2, 2));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();

    assert!(device.store.text_holds_toc());
    assert_eq!(device.store.overview_chapter_count(), CHAPTERS);
    assert_eq!(device.store.toc_window_start(), start);
    assert!(device.store.toc_record_loaded(CHAPTERS - 1));
    assert_eq!(device.store.overview_title_at(CHAPTERS - 1), title);
    assert_ne!(device.store.loaded_index, Some(index), "the row moved");
    assert_eq!(
        device.app.book_id, book_id,
        "the reader handle stays stable"
    );

    device.press(Button::Previous);
    device.press(Button::Previous);
    device.press(Button::Confirm);
    assert_eq!(device.app.view, AppView::Reading);
    assert!(!device.app.book_unreadable());
    assert_eq!(device.app.chapter, (CHAPTERS - 2) as u16);
    assert_eq!(device.store.loaded_identity, identity);
    assert_eq!(device.app.book_id, book_id);
    let before = device.app.page;
    device.turn(1);
    assert!(device.app.page > before);
    assert_eq!(device.store.loaded_identity, identity);
    assert_eq!(device.store.persisted_identity(book_id), identity);
    let page = device.app.page;
    device.sleep();

    let device = Device::wake(&card);
    assert_eq!(
        device.store.persisted_identity(device.app.book_id),
        identity
    );
    assert_eq!(device.app.page, page, "the original book kept its place");
}

/// A failed Contents load still settles its own request, even after the
/// catalog has replaced the book's old row.
#[test]
fn catalog_refresh_failed_chapter_load_settles_the_request() {
    let card = Card::blank();
    card.put(HOME, &epub("Original", 6, 2));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    let book_id = device.app.book_id;
    let identity = device.store.loaded_identity;
    card.delete(HOME);
    card.put("BOOKS/A.epub", &epub("Replacement", 2, 9));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();

    let before = device.log.len();
    device.press(Button::Confirm);
    device.press(Button::Confirm);
    assert_eq!(device.app.view, AppView::Chapters);
    assert!(device.log[before..].iter().any(|event| matches!(
        event,
        LibraryEvent::ChaptersLoaded {
            request_id,
            book_id: loaded,
            chapters: 6,
            ..
        } if *request_id == device.host.latest_request && *loaded == book_id
    )));
    assert_eq!(device.store.loaded_identity, identity);
}

/// A catalog replacement may reuse the current handle for an unrelated row.
/// A reader jump refuses a vanished owner; an explicit new Library pick can
/// still open the replacement at that row.
#[test]
fn catalog_refresh_does_not_jump_into_the_replacement_row() {
    let (card, mut device) = on_the_chapter_list();
    let book_id = device.app.book_id;
    let identity = device.store.loaded_identity;
    card.delete(HOME);
    card.put("BOOKS/A.epub", &epub("Replacement", 2, 9));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();

    let events = jump_to_last_chapter(&mut device);
    assert!(events.iter().any(|event| matches!(
        event,
        LibraryEvent::BookOpenUnreadable { book_id: id, .. } if *id == book_id
    )));
    assert_eq!(device.store.persisted_identity(book_id), identity);
    assert!(device.app.book_unreadable());
    assert_eq!(
        device.store.reader_fault(),
        reader_cache::store::ReaderFault::Missing
    );
}

/// Crossing a section boundary in the same book preserves resident chapter
/// tracking without re-reading the entire chapter map from TOC.BIN.
#[test]
fn section_crossing_in_same_book_does_not_reload_chapter_map() {
    let card = Card::blank();
    card.put(HOME, &epub("86 Volume 2", 6, 2));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);

    assert!(device.store.chapter_start_ready());
    let token = device.store.chapter_start_token();
    assert_ne!(token, (0, 0, 0, 0));

    let sec0_pages = device
        .store
        .book_sections
        .iter()
        .next()
        .expect("has section")
        .page_count as u32;
    assert!(sec0_pages > 0);
    assert_eq!(device.store.current_section_start_page, 0);

    // Delete TOC.BIN so an attempt to reload the full TOC chapter map would fail
    // and clear chapter_start_ready.
    let dir = cache_dir(&card);
    card.delete(&format!("{dir}/TOC.BIN"));

    device.turn(sec0_pages);
    device.settle();

    assert_eq!(device.store.current_section_start_page, sec0_pages);
    assert!(device.store.chapter_start_ready());
    assert_eq!(device.store.chapter_start_token(), token);
}

#[test]
fn ensure_toc_viewport_loads_aligned_page_window() {
    let empty_card = Card::blank();
    let mut empty_device = Device::wake(&empty_card);
    assert_eq!(empty_device.store.overview_chapter_count(), 0);
    assert!(
        !storage::book_build::ensure_toc_viewport(
            &mut empty_device.card,
            &mut empty_device.store,
            0,
            0,
            reader_cache::store::TOC_SPARSE_CAPACITY + 1,
            None,
            true,
        ),
        "oversized visible_rows must be rejected even when overview_chapter_count is 0"
    );

    let card = Card::blank();
    card.put(HOME, &epub("TOC Window Book", 300, 4));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);

    device.press(Button::Confirm);
    device.press(Button::Confirm);
    assert_eq!(device.app.view, AppView::Chapters);

    // Prime the sliding TOC window near the end (rows 280..290 in a 300-chapter
    // book where TOC_WINDOW_CAPACITY = 256) so rows 10..20 are initially
    // non-resident, proving ensure_toc_viewport actually loads them on demand.
    assert!(storage::book_build::ensure_toc_viewport(
        &mut device.card,
        &mut device.store,
        0,
        280,
        10,
        None,
        true,
    ));
    assert!(!device.store.toc_record_loaded(10));
    assert!(!device.store.toc_window_covers(10, 10));

    // Collapse chapters 11..=269 as subsections under chapter 10 so visible
    // ordinals 10..20 map to [10, 270..=278] (span 269 > TOC_WINDOW_CAPACITY),
    // whereas unaligned ordinals 11..21 map to [270..=279]. This forces sparse
    // loading when aligned and distinguishes aligned=true from aligned=false.
    for ch in 11..=269 {
        device.store.set_chapter_subsection(ch, true);
    }

    // Ask for misaligned visible start 11 under aligned TouchFirst mode with 10 visible rows:
    // ensure_toc_viewport clamps to aligned page start 10 -> [10, 270..=278].
    let ok = storage::book_build::ensure_toc_viewport(
        &mut device.card,
        &mut device.store,
        0,
        11,
        10,
        None,
        true,
    );
    assert!(ok);
    let expected_aligned = [10, 270, 271, 272, 273, 274, 275, 276, 277, 278];
    assert!(device.store.toc_sparse_covers(&expected_aligned));
    assert!(device.store.toc_record_loaded(10));
    assert!(device.store.toc_record_loaded(278));
    assert!(
        !device.store.toc_record_loaded(279),
        "aligned clamping must keep ordinals 10..20 and omit 279"
    );

    // Compare with unaligned=false at start_visible 11 -> loads [270..=279] and not 10.
    let ok_unaligned = storage::book_build::ensure_toc_viewport(
        &mut device.card,
        &mut device.store,
        0,
        11,
        10,
        None,
        false,
    );
    assert!(ok_unaligned);
    assert!(device.store.toc_window_covers(270, 10));
    assert!(device.store.toc_record_loaded(279));
    assert!(!device.store.toc_record_loaded(10));

    // Oversized visible_rows exceeds TOC_SPARSE_CAPACITY and is refused without
    // disturbing the cached window.
    assert!(!storage::book_build::ensure_toc_viewport(
        &mut device.card,
        &mut device.store,
        0,
        0,
        reader_cache::store::TOC_SPARSE_CAPACITY + 1,
        None,
        true,
    ));
    assert!(device.store.toc_window_covers(270, 10));
}

#[test]
fn page_can_be_staged_requires_no_reading_overlay() {
    let card = Card::blank();
    card.put(HOME, &epub("Overlay Stage Book", 4, 5));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);

    let mut req = device.app.render_request(app_core::RenderKind::Page);
    req.reading_overlay = app_core::ReadingOverlay::None;
    assert!(storage::views::page_can_be_staged(req, &device.store));

    for overlay in [
        app_core::ReadingOverlay::BezelSheet,
        app_core::ReadingOverlay::TouchHub,
        app_core::ReadingOverlay::TouchTypeSheet,
    ] {
        req.reading_overlay = overlay;
        assert!(
            !storage::views::page_can_be_staged(req, &device.store),
            "overlay {overlay:?} must prevent direct page staging"
        );
    }
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_type_sheet_font_change_preserves_reading_position() {
    let card = Card::blank();
    card.put(HOME, &epub("Type Sheet Reflow", 12, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);

    device.app.input_model = app_core::UiInputModel::TouchFirst;
    device.turn(6);
    device.settle();
    let page_at_medium = device.app.page;
    assert!(page_at_medium > 0);
    let anchor_before = device
        .store
        .page_anchor(device.store.local_page_for_global(page_at_medium))
        .expect("current page anchor");

    device.app.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
    device.touch(app_core::touch::UiAction::SetSetting {
        key: app_core::SettingKey::FontSize,
        value: app_core::SettingValue::FontSize(display::font::FontSize::Large),
    });

    assert_eq!(device.app.font_size, display::font::FontSize::Large);
    assert_ne!(
        device.app.page, page_at_medium,
        "larger typeface must resolve anchor onto a later repaginated page"
    );
    let large_page = device.app.page;
    assert!(
        large_page > 0,
        "resolved Large page must advance past page 0"
    );
    let anchor_after = device
        .store
        .page_anchor(device.store.local_page_for_global(large_page))
        .expect("resolved large page anchor");
    assert!(
        (anchor_after.spine, anchor_after.offset) <= (anchor_before.spine, anchor_before.offset)
    );
    let next_anchor = device
        .store
        .page_anchor(device.store.local_page_for_global(large_page + 1))
        .expect("next large page anchor within section");
    assert!(
        (anchor_before.spine, anchor_before.offset) < (next_anchor.spine, next_anchor.offset),
        "anchor_before {anchor_before:?} must fall within page {large_page} [{anchor_after:?}..{next_anchor:?})"
    );

    // The new font size and resolved page persist across sleep and wake.
    device.sleep();
    let woken = Device::wake(&card);
    assert_eq!(woken.app.font_size, display::font::FontSize::Large);
    assert_eq!(woken.app.page, large_page);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_type_sheet_refused_closeout_preserves_old_layout_and_retries() {
    let card = Card::blank();
    card.put(HOME, &epub("Type Sheet Refused Closeout", 12, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);

    device.app.input_model = app_core::UiInputModel::TouchFirst;
    device.turn(6);
    device.settle();
    let page_at_medium = device.app.page;
    assert!(page_at_medium > 0);

    device.app.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;

    let before_events = device.log.len();
    card.disk.fail_after_writes(0);
    device.touch(app_core::touch::UiAction::SetSetting {
        key: app_core::SettingKey::FontSize,
        value: app_core::SettingValue::FontSize(display::font::FontSize::Large),
    });
    assert!(
        device.log[before_events..].iter().any(|event| matches!(
            event,
            LibraryEvent::BookOpenFailed {
                catalog_mismatch: false,
                ..
            }
        )),
        "write fault during close-out must refuse reopen: {:?}",
        &device.log[before_events..]
    );

    // Production rollback path in `Device::deliver` restores Medium, page, and overlay automatically.
    assert_eq!(device.app.font_size, display::font::FontSize::Medium);
    assert_eq!(device.app.page, page_at_medium);
    assert_eq!(
        device.app.reading_overlay,
        app_core::ReadingOverlay::TouchTypeSheet
    );

    // Lift the fault: flushing the pending save and sleeping keeps the
    // rolled-back Medium layout rather than leaking Large.
    card.disk.refuse_next_writes(0);
    device.sleep();
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.font_size, display::font::FontSize::Medium);
    assert_eq!(woken.app.page, page_at_medium);

    // Reopen into Reading and retry the font change; now it succeeds and persists.
    woken.app.input_model = app_core::UiInputModel::TouchFirst;
    woken.touch(app_core::touch::UiAction::OpenView(AppView::Reading));
    assert_eq!(woken.app.view, AppView::Reading);
    assert_eq!(woken.app.page, page_at_medium);
    woken.app.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
    woken.touch(app_core::touch::UiAction::SetSetting {
        key: app_core::SettingKey::FontSize,
        value: app_core::SettingValue::FontSize(display::font::FontSize::Large),
    });
    assert_eq!(woken.app.font_size, display::font::FontSize::Large);
    let large_page = woken.app.page;
    assert!(large_page > 0);
    woken.sleep();
    let after_retry = Device::wake(&card);
    assert_eq!(after_retry.app.font_size, display::font::FontSize::Large);
    assert_eq!(after_retry.app.page, large_page);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_dropped_scanned_catalog_mismatch_exits_library_on_second_back() {
    let card = Card::blank();
    card.put(HOME, &epub("Second Book", 4, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);

    device.app.input_model = app_core::UiInputModel::TouchFirst;
    device.touch(app_core::touch::UiAction::OpenView(AppView::Library));
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(
        device.app.library_return_origin,
        app_core::ReturnOrigin::Reading
    );

    // Add a new book that shifts catalog indices, rescan on storage, and drop `Scanned`
    // while delivering `FolderListed`.
    card.put("BOOKS/00-First.epub", &epub("First Book", 2, 1));
    device.run_refresh_dropping_scanned();
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(
        device.app.library_return_origin,
        app_core::ReturnOrigin::Reading
    );

    // Leave any nested folder if needed, then press Back twice: the first is refused by
    // the catalog fence (clearing ReturnOrigin::Reading), the second exits to Home.
    while device.app.library_depth > 0 {
        let prev_depth = device.app.library_depth;
        device.touch(app_core::touch::UiAction::Back);
        assert!(
            device.app.library_depth < prev_depth,
            "Back must ascend a library folder"
        );
    }
    let before = device.log.len();
    device.touch(app_core::touch::UiAction::Back);
    assert!(
        device.log[before..].iter().any(|event| matches!(
            event,
            LibraryEvent::BookOpenFailed {
                catalog_mismatch: true,
                ..
            }
        )),
        "stale epoch return must be refused with catalog_mismatch=true: {:?}",
        &device.log[before..]
    );
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(
        device.app.library_return_origin,
        app_core::ReturnOrigin::Home
    );

    device.touch(app_core::touch::UiAction::Back);
    assert_eq!(device.app.view, AppView::Home);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_delivered_scanned_invalidates_session_and_recovers_after_fresh_selection() {
    let card = Card::blank();
    card.put(HOME, &epub("Second Book", 10, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);

    device.app.input_model = app_core::UiInputModel::TouchFirst;
    device.turn(2);
    device.settle();
    let old_epoch = device.app.active_book_epoch;
    assert_eq!(old_epoch, Some(device.app.catalog_epoch));

    // Add a book that takes index 0 and rescan so storage advances catalog_epoch
    // and sends `Scanned`. TouchFirst invalidates the stale Reading session
    // directly into Library, clears active_book_epoch, and Home -> Continue
    // requires a fresh Library selection instead of reopening index 0.
    card.put("BOOKS/00-First.epub", &epub("First Book", 6, 1));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.settle();
    assert_ne!(Some(device.app.catalog_epoch), old_epoch);
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.active_book_epoch, None);
    assert_eq!(
        device.app.library_return_origin,
        app_core::ReturnOrigin::Home
    );

    device.touch(app_core::touch::UiAction::Home);
    assert_eq!(device.app.view, AppView::Home);
    device.touch(app_core::touch::UiAction::OpenView(AppView::Reading));
    assert_eq!(device.app.view, AppView::Library);

    // Selecting the book fresh via TouchFirst establishes its epoch so
    // TouchTypeSheet relayout now succeeds.
    if device.app.library_depth == 0 {
        let folder_row = device
            .rows()
            .iter()
            .position(|row| row == "86")
            .expect("86 folder present");
        device.touch(app_core::touch::UiAction::ListRow {
            view: AppView::Library,
            row: folder_row as u8,
            toggle_expand: false,
        });
    }
    let book_row = device
        .rows()
        .iter()
        .position(|row| row == BOOK)
        .expect("book present in 86 folder");
    device.touch(app_core::touch::UiAction::ListRow {
        view: AppView::Library,
        row: book_row as u8,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.active_book_epoch, Some(device.app.catalog_epoch));

    device.app.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
    device.touch(app_core::touch::UiAction::SetSetting {
        key: app_core::SettingKey::FontSize,
        value: app_core::SettingValue::FontSize(display::font::FontSize::Large),
    });
    assert_eq!(device.app.font_size, display::font::FontSize::Large);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_dropped_scanned_fences_extend_chapters_jump_and_type_sheet() {
    let pick_library_book = |device: &mut Device, folder: Option<&str>, name: &str| {
        if device.app.view != AppView::Library {
            device.touch(app_core::touch::UiAction::OpenView(AppView::Library));
        }
        match folder {
            None => {
                while device.app.library_depth > 0 {
                    let prev_depth = device.app.library_depth;
                    device.touch(app_core::touch::UiAction::Back);
                    assert!(
                        device.app.library_depth < prev_depth,
                        "Back must ascend a library folder"
                    );
                }
            }
            Some(dir) => {
                if device.app.library_depth == 0 {
                    let folder_row = device
                        .rows()
                        .iter()
                        .position(|row| row == dir)
                        .expect("folder present");
                    device.touch(app_core::touch::UiAction::ListRow {
                        view: AppView::Library,
                        row: folder_row as u8,
                        toggle_expand: false,
                    });
                }
            }
        }
        let book_row = device
            .rows()
            .iter()
            .position(|row| row == name)
            .expect("book present in folder");
        device.touch(app_core::touch::UiAction::ListRow {
            view: AppView::Library,
            row: book_row as u8,
            toggle_expand: false,
        });
        device.settle();
    };

    let open_second_book_stale = |in_chapters: bool| -> (Card, Device, u32, u32, u16) {
        let card = Card::blank();
        card.put(HOME, &epub("Second Book", 12, 8));
        let mut device = Device::wake(&card);
        device.open_library();
        device.choose("86");
        device.choose(BOOK);
        device.settle();
        device.app.input_model = app_core::UiInputModel::TouchFirst;
        device.turn(2);
        device.settle();
        let old_epoch = device.app.catalog_epoch;
        let saved_page = device.app.page;
        let saved_chapter = device.app.chapter;
        if in_chapters {
            device.touch(app_core::touch::UiAction::OpenView(AppView::Chapters));
            assert_eq!(device.app.view, AppView::Chapters);
        }
        card.put("BOOKS/00-First.epub", &epub("First Book", 6, 1));
        device.run_refresh_dropping_scanned();
        (card, device, old_epoch, saved_page, saved_chapter)
    };

    // 1. Page turn (ExtendSection + StoreProgress) with dropped Scanned is refused,
    // does not write speculative progress to disk or departing close-out, syncs
    // catalog_epoch, and allows recovery via fresh Library selection to exact saved_page.
    {
        let (card, mut device, old_epoch, saved_page, saved_chapter) =
            open_second_book_stale(false);
        let writes_before = device.card.disk.writes();
        let log_before = device.log.len();
        device.touch_only(app_core::touch::UiAction::PageNext);
        device.run_queued();
        assert_eq!(
            device.card.disk.writes(),
            writes_before,
            "fenced StoreProgress from rejected page turn must not write to disk"
        );
        assert_eq!(device.task.pending_progress, None);
        device.settle();
        assert_eq!(
            card.session(reader_cache::files::read_state_file)
                .map(|record| (record.chapter, record.screen)),
            Some((saved_chapter, saved_page))
        );
        let new_epoch = device.log[log_before..]
            .iter()
            .find_map(|e| match *e {
                LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    catalog_epoch: Some(epoch),
                    ..
                } => Some(epoch),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "stale ExtendSection must fail with catalog_mismatch=true and epoch: {:?}",
                    &device.log[log_before..]
                )
            });
        assert_ne!(new_epoch, old_epoch);
        assert_eq!(device.app.catalog_epoch, new_epoch);
        assert_eq!(device.app.view, AppView::Library);
        assert_eq!(device.app.active_book_epoch, None);

        // Select another book first (exercising invalidated departing close-out), then reopen Second Book.
        pick_library_book(&mut device, None, "00-First.epub");
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.app.active_book_epoch, Some(new_epoch));

        pick_library_book(&mut device, Some("86"), BOOK);
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.app.active_book_epoch, Some(new_epoch));
        assert_eq!(device.app.page, saved_page);
        assert_eq!(device.app.chapter, saved_chapter);
    }

    // 2. Opening Contents (LoadChapters) with dropped Scanned is refused, invalidates to Library
    // with authoritative catalog_epoch, and recovers via fresh Library selection.
    {
        let (_card, mut device, old_epoch, saved_page, saved_chapter) =
            open_second_book_stale(false);
        let log_before = device.log.len();
        device.touch(app_core::touch::UiAction::OpenView(AppView::Chapters));
        let new_epoch = device.log[log_before..]
            .iter()
            .find_map(|e| match *e {
                LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    catalog_epoch: Some(epoch),
                    ..
                } => Some(epoch),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "stale LoadChapters must fail with catalog_mismatch=true and epoch: {:?}",
                    &device.log[log_before..]
                )
            });
        assert_ne!(new_epoch, old_epoch);
        assert_eq!(device.app.catalog_epoch, new_epoch);
        assert_eq!(device.app.view, AppView::Library);
        assert_eq!(device.app.active_book_epoch, None);

        pick_library_book(&mut device, Some("86"), BOOK);
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.app.active_book_epoch, Some(new_epoch));
        assert_eq!(device.app.page, saved_page);
        assert_eq!(device.app.chapter, saved_chapter);
    }

    // 3. Chapter jump (JumpChapter) from Chapters with dropped Scanned is refused, invalidates
    // without corrupting saved position, and recovers via fresh Library selection.
    {
        let (card, mut device, old_epoch, saved_page, saved_chapter) = open_second_book_stale(true);
        let writes_before = device.card.disk.writes();
        let log_before = device.log.len();
        device.touch_only(app_core::touch::UiAction::ListRow {
            view: AppView::Chapters,
            row: 4,
            toggle_expand: false,
        });
        device.run_queued();
        assert_eq!(device.card.disk.writes(), writes_before);
        device.settle();
        assert_eq!(
            card.session(reader_cache::files::read_state_file)
                .map(|record| (record.chapter, record.screen)),
            Some((saved_chapter, saved_page))
        );
        let new_epoch = device.log[log_before..]
            .iter()
            .find_map(|e| match *e {
                LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    catalog_epoch: Some(epoch),
                    ..
                } => Some(epoch),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "stale JumpChapter must fail with catalog_mismatch=true and epoch: {:?}",
                    &device.log[log_before..]
                )
            });
        assert_ne!(new_epoch, old_epoch);
        assert_eq!(device.app.catalog_epoch, new_epoch);
        assert_eq!(device.app.view, AppView::Library);
        assert_eq!(device.app.active_book_epoch, None);

        pick_library_book(&mut device, Some("86"), BOOK);
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.app.active_book_epoch, Some(new_epoch));
        assert_eq!(device.app.page, saved_page);
        assert_eq!(device.app.chapter, saved_chapter);
    }

    // 4. TouchTypeSheet relayout (OpenBook) with dropped Scanned refuses without StoreProgress,
    // invalidates with authoritative catalog_epoch, and recovers via fresh Library selection.
    {
        let (_card, mut device, old_epoch, saved_page, saved_chapter) =
            open_second_book_stale(false);
        device.app.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
        device.settle();
        let writes_before = device.card.disk.writes();
        let log_before = device.log.len();
        device.touch(app_core::touch::UiAction::SetSetting {
            key: app_core::SettingKey::FontSize,
            value: app_core::SettingValue::FontSize(display::font::FontSize::Large),
        });
        let new_epoch = device.log[log_before..]
            .iter()
            .find_map(|e| match *e {
                LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    catalog_epoch: Some(epoch),
                    ..
                } => Some(epoch),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "stale TouchTypeSheet OpenBook must fail with catalog_mismatch=true and epoch: {:?}",
                    &device.log[log_before..]
                )
            });
        assert_ne!(new_epoch, old_epoch);
        assert_eq!(device.app.catalog_epoch, new_epoch);
        assert_eq!(device.app.font_size, display::font::FontSize::Medium);
        assert_eq!(device.app.view, AppView::Library);
        assert_eq!(device.app.active_book_epoch, None);
        assert_eq!(device.card.disk.writes(), writes_before);

        pick_library_book(&mut device, Some("86"), BOOK);
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.app.active_book_epoch, Some(new_epoch));
        assert_eq!(device.app.page, saved_page);
        assert_eq!(device.app.chapter, saved_chapter);
    }
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_fresh_selection_after_invalidation_persists_global_pointer_on_sleep() {
    let card = Card::blank();
    card.put(HOME, &epub("Second Book", 12, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    device.app.input_model = app_core::UiInputModel::TouchFirst;
    device.turn(2);
    device.settle();
    let saved_page = device.app.page;
    let saved_chapter = device.app.chapter;

    card.put("BOOKS/00-First.epub", &epub("First Book", 6, 1));
    device.run_refresh_dropping_scanned();

    // Trigger session invalidation via a stale PageNext refusal without writing
    // speculative progress to disk.
    device.touch_only(app_core::touch::UiAction::PageNext);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.active_book_epoch, None);
    let new_epoch = device.app.catalog_epoch;
    assert_eq!(
        card.session(reader_cache::files::read_state_file)
            .map(|record| (record.chapter, record.screen)),
        Some((saved_chapter, saved_page))
    );

    // Select the unread book fresh and immediately sleep without turning a page.
    while device.app.library_depth > 0 {
        let prev_depth = device.app.library_depth;
        device.touch(app_core::touch::UiAction::Back);
        assert!(
            device.app.library_depth < prev_depth,
            "Back must ascend a library folder"
        );
    }
    let first_row = device
        .rows()
        .iter()
        .position(|row| row == "00-First.epub")
        .expect("00-First.epub present at root");
    device.touch(app_core::touch::UiAction::ListRow {
        view: AppView::Library,
        row: first_row as u8,
        toggle_expand: false,
    });
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.book_id, app_core::ReaderSource::sd(0).book_id());
    assert_eq!(device.app.page, 0);
    assert_eq!(device.app.active_book_epoch, Some(new_epoch));

    device.sleep();

    // Waking restores the newly selected unread book, and reopening Second Book
    // restores its exact saved chapter/page rather than any speculative advance.
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.book_id, app_core::ReaderSource::sd(0).book_id());
    assert_eq!(woken.app.page, 0);

    woken.open_library();
    if woken.app.library_depth == 0 {
        woken.choose("86");
    }
    woken.choose(BOOK);
    woken.settle();
    assert_eq!(woken.app.view, AppView::Reading);
    assert_eq!(woken.app.chapter, saved_chapter);
    assert_eq!(woken.app.page, saved_page);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_dropped_scanned_in_library_allows_direct_book_selection() {
    let card = Card::blank();
    card.put(HOME, &epub("Second Book", 12, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    device.app.input_model = app_core::UiInputModel::TouchFirst;
    device.turn(2);
    device.settle();
    let old_epoch = device.app.catalog_epoch;
    let saved_page = device.app.page;
    let saved_chapter = device.app.chapter;

    device.touch(app_core::touch::UiAction::OpenView(AppView::Library));
    assert_eq!(device.app.view, AppView::Library);

    card.put("BOOKS/00-First.epub", &epub("First Book", 6, 1));
    device.run_refresh_dropping_scanned();
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.catalog_epoch, old_epoch);

    let log_before = device.log.len();
    while device.app.library_depth > 0 {
        let prev_depth = device.app.library_depth;
        device.touch(app_core::touch::UiAction::Back);
        assert!(
            device.app.library_depth < prev_depth,
            "Back must ascend a library folder"
        );
    }
    let first_row = device
        .rows()
        .iter()
        .position(|row| row == "00-First.epub")
        .expect("00-First.epub present at root");
    device.touch(app_core::touch::UiAction::ListRow {
        view: AppView::Library,
        row: first_row as u8,
        toggle_expand: false,
    });
    device.settle();

    assert!(
        !device.log[log_before..]
            .iter()
            .any(|event| matches!(event, LibraryEvent::BookOpenFailed { .. })),
        "direct Library selection must recover via RowIsBook without failing first: {:?}",
        &device.log[log_before..]
    );
    assert_eq!(device.app.view, AppView::Reading);
    assert_ne!(device.app.catalog_epoch, old_epoch);
    assert_eq!(device.app.active_book_epoch, Some(device.app.catalog_epoch));
    assert_eq!(device.app.book_id, app_core::ReaderSource::sd(0).book_id());

    device.sleep();
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.book_id, app_core::ReaderSource::sd(0).book_id());

    woken.open_library();
    if woken.app.library_depth == 0 {
        woken.choose("86");
    }
    woken.choose(BOOK);
    woken.settle();
    assert_eq!(woken.app.chapter, saved_chapter);
    assert_eq!(woken.app.page, saved_page);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_pointer_only_open_flushes_pending_progress_and_refuses_on_write_fault() {
    let card = Card::blank();
    let second_bytes = epub("Second Book", 12, 8);
    card.put("BOOKS/00-First.epub", &epub("First Book", 6, 1));
    card.put(HOME, &second_bytes);

    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    device.app.input_model = app_core::UiInputModel::TouchFirst;

    // Land one save on disk so `last_progress_write` is set, then turn inside
    // the coalescing window so the newer page stays owed in `pending_progress`.
    device.turn(1);
    device.settle();
    device.turn(2);
    device.settle();
    let saved_page = device.app.page;
    let saved_chapter = device.app.chapter;
    assert_eq!(
        device
            .task
            .pending_progress
            .map(|record| (record.chapter, record.screen)),
        Some((saved_chapter, saved_page))
    );

    // Trigger catalog_mismatch invalidation without flushing or unloading
    // Second Book: temporarily alter HOME's length so Back from root Library
    // fails `live_catalog_book` and invalidates the active session.
    device.touch(app_core::touch::UiAction::OpenView(AppView::Library));
    while device.app.library_depth > 0 {
        let prev_depth = device.app.library_depth;
        device.touch(app_core::touch::UiAction::Back);
        assert!(
            device.app.library_depth < prev_depth,
            "Back must ascend a library folder"
        );
    }
    card.delete(HOME);
    card.put(HOME, b"short");
    device.touch(app_core::touch::UiAction::Back);
    card.delete(HOME);
    card.put(HOME, &second_bytes);
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.active_book_epoch, None);
    assert_eq!(
        device
            .task
            .pending_progress
            .map(|record| (record.chapter, record.screen)),
        Some((saved_chapter, saved_page))
    );

    // Selecting another book after invalidation runs a pointer-only open
    // (`previous: None`, `pointer: Some(_)`). A write fault while flushing
    // `pending_progress` must refuse the open and preserve `pending_progress`.
    card.disk.fail_after_writes(0);
    let log_before = device.log.len();
    let first_row = device
        .rows()
        .iter()
        .position(|row| row == "00-First.epub")
        .expect("00-First.epub present at root");
    device.touch(app_core::touch::UiAction::ListRow {
        view: AppView::Library,
        row: first_row as u8,
        toggle_expand: false,
    });
    device.settle();
    assert!(
        device.log[log_before..].iter().any(|event| matches!(
            event,
            LibraryEvent::BookOpenFailed {
                catalog_mismatch: false,
                ..
            }
        )),
        "write fault during FlushPending must refuse pointer-only open: {:?}",
        &device.log[log_before..]
    );
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.active_book_epoch, None);
    assert_eq!(
        device
            .task
            .pending_progress
            .map(|record| (record.chapter, record.screen)),
        Some((saved_chapter, saved_page))
    );

    // Clear the write fault and retry: FlushPending writes Second Book's owed
    // progress, opens 00-First.epub, and updates the global pointer.
    card.disk.refuse_next_writes(0);
    device.touch(app_core::touch::UiAction::ListRow {
        view: AppView::Library,
        row: first_row as u8,
        toggle_expand: false,
    });
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.book_id, app_core::ReaderSource::sd(0).book_id());
    assert_eq!(device.app.page, 0);
    assert_eq!(device.task.pending_progress, None);

    // Sleeping immediately without turning a page persists the new global
    // pointer, while reopening Second Book proves its coalesced page survived.
    device.sleep();
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.book_id, app_core::ReaderSource::sd(0).book_id());

    woken.open_library();
    if woken.app.library_depth == 0 {
        woken.choose("86");
    }
    woken.choose(BOOK);
    woken.settle();
    assert_eq!(woken.app.chapter, saved_chapter);
    assert_eq!(woken.app.page, saved_page);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_settings_remain_durable_after_sd_session_invalidation() {
    let card = Card::blank();
    card.put(HOME, &epub("Second Book", 12, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    device.app.input_model = app_core::UiInputModel::TouchFirst;
    device.turn(2);
    device.settle();
    let saved_page = device.app.page;
    let saved_chapter = device.app.chapter;

    // Invalidate the SD reading session via a catalog rebuild + navigation refusal.
    card.put("BOOKS/00-First.epub", &epub("First Book", 6, 1));
    device.run_refresh_dropping_scanned();
    device.touch(app_core::touch::UiAction::PageNext);
    device.settle();
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.active_book_epoch, None);
    assert!(device.app.has_stale_touch_sd_book());

    // Enter Settings and change RefreshPolicy while the SD session is stale.
    // Inject a temporary write fault first so pending_settings retains the change
    // until sleep flushes it, without disturbing Second Book's position.
    device.touch(app_core::touch::UiAction::Home);
    device.touch(app_core::touch::UiAction::OpenView(AppView::Settings));
    assert_eq!(device.app.view, AppView::Settings);
    card.disk.fail_after_writes(0);
    device.touch(app_core::touch::UiAction::ActivateSetting(
        app_core::SettingKey::RefreshPolicy,
    ));
    let expected_policy = device.app.refresh_policy;
    assert_ne!(expected_policy, app_core::RefreshPolicy::FullOnWake);
    device.settle();
    assert!(
        device.task.pending_settings.is_some(),
        "failed StoreSettings write must retain pending_settings"
    );
    // While the card still refuses writes and no reading progress is owed,
    // sleep flush still returns true (best-effort) while retaining pending_settings
    // until writes succeed.
    assert!(device
        .task
        .flush_pending_progress(&mut device.card, &mut device.store));
    assert!(device.task.pending_settings.is_some());

    card.disk.refuse_next_writes(0);
    assert!(device
        .task
        .flush_pending_progress(&mut device.card, &mut device.store));
    assert_eq!(device.task.pending_settings, None);
    device.sleep();
    let woken = Device::wake(&card);
    assert_eq!(woken.app.refresh_policy, expected_policy);
    assert_eq!(woken.app.chapter, saved_chapter);
    assert_eq!(woken.app.page, saved_page);

    // Even when Scanned was dropped so the app still considers Second Book current
    // (old epoch), editing RefreshPolicy in Settings routes via StoreSettings and
    // persists across reboot without losing the saved chapter/page.
    let mut dropped_device = Device::wake(&card);
    dropped_device.app.input_model = app_core::UiInputModel::TouchFirst;
    card.put("BOOKS/000-Early.epub", &epub("Early Book", 4, 2));
    dropped_device.run_refresh_dropping_scanned();
    assert!(!dropped_device.app.has_stale_touch_sd_book());
    dropped_device.touch(app_core::touch::UiAction::Home);
    dropped_device.touch(app_core::touch::UiAction::OpenView(AppView::Settings));
    dropped_device.touch(app_core::touch::UiAction::ActivateSetting(
        app_core::SettingKey::RefreshPolicy,
    ));
    let expected_dropped_policy = dropped_device.app.refresh_policy;
    assert_ne!(expected_dropped_policy, expected_policy);
    dropped_device.settle();
    dropped_device.sleep();
    let woken_after_drop = Device::wake(&card);
    assert_eq!(woken_after_drop.app.refresh_policy, expected_dropped_policy);
    assert_eq!(woken_after_drop.app.chapter, saved_chapter);
    assert_eq!(woken_after_drop.app.page, saved_page);
}

#[test]
fn ensure_folder_viewport_ignores_oversized_visible_rows_without_clearing_cache() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 2, 1));
    card.put("BOOKS/Beta.epub", &epub("Beta", 2, 2));
    let mut device = Device::wake(&card);
    device.open_library();
    assert_eq!(device.store.folder_rows().len(), 2);

    // Invalid visible_rows (0 or > LIBRARY_WINDOW) must return early before
    // opening the card or wiping resident folder entries.
    device.card.disk.refuse_read_in(Some(0));
    storage::library_sd::ensure_folder_viewport(&mut device.card, &mut device.store, 1, 0, 0);
    assert!(
        device.card.disk.read_refusal_armed(),
        "zero-row request must return before opening the card"
    );
    storage::library_sd::ensure_folder_viewport(
        &mut device.card,
        &mut device.store,
        1,
        reader_cache::store::LIBRARY_WINDOW + 1,
        0,
    );
    assert!(
        device.card.disk.read_refusal_armed(),
        "oversized request must return before opening the card"
    );
    device.card.disk.refuse_read_in(None);
    assert_eq!(device.store.folder_rows().len(), 2);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_transient_probe_fault_during_relayout_preserves_session() {
    let card = Card::blank();
    card.put(HOME, &epub("Second Book", 12, 8));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    device.app.input_model = app_core::UiInputModel::TouchFirst;
    let active_epoch = device.app.active_book_epoch;

    // A transient SD read refusal during live_catalog_book must roll back with
    // catalog_mismatch=false without invalidating the live TouchFirst session.
    device.app.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
    let log_before = device.log.len();
    card.disk.refuse_read_in(Some(0));
    device.touch(app_core::touch::UiAction::SetSetting {
        key: app_core::SettingKey::FontSize,
        value: app_core::SettingValue::FontSize(display::font::FontSize::Large),
    });
    card.disk.refuse_read_in(None);
    assert!(
        device.log[log_before..].iter().any(|event| matches!(
            event,
            LibraryEvent::BookOpenFailed {
                catalog_mismatch: false,
                catalog_epoch: None,
                ..
            }
        )),
        "transient probe fault must fail with catalog_mismatch=false: {:?}",
        &device.log[log_before..]
    );
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.active_book_epoch, active_epoch);
    assert_eq!(device.app.font_size, display::font::FontSize::Medium);

    // Retrying once the card answers succeeds in the preserved session.
    device.touch(app_core::touch::UiAction::SetSetting {
        key: app_core::SettingKey::FontSize,
        value: app_core::SettingValue::FontSize(display::font::FontSize::Large),
    });
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.font_size, display::font::FontSize::Large);
    assert_eq!(device.app.active_book_epoch, active_epoch);

    // Conversely, if storage already rebuilt to a newer epoch (with Scanned
    // dropped), a card read refusal must NOT mask the epoch mismatch.
    card.put("BOOKS/00-First.epub", &epub("First Book", 6, 1));
    device.run_refresh_dropping_scanned();
    device.app.reading_overlay = app_core::ReadingOverlay::TouchTypeSheet;
    let mismatch_log_before = device.log.len();
    card.disk.refuse_read_in(Some(0));
    device.touch(app_core::touch::UiAction::SetSetting {
        key: app_core::SettingKey::FontSize,
        value: app_core::SettingValue::FontSize(display::font::FontSize::Small),
    });
    card.disk.refuse_read_in(None);
    assert!(
        device.log[mismatch_log_before..]
            .iter()
            .any(|event| matches!(
                event,
                LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    catalog_epoch: Some(_),
                    ..
                }
            )),
        "read refusal must not mask epoch mismatch: {:?}",
        &device.log[mismatch_log_before..]
    );
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.active_book_epoch, None);
}

#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_views_fill_chapters_uses_touch_viewport_start() {
    let card = Card::blank();
    card.put(HOME, &epub("TOC View Book", 300, 4));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();
    device.app.input_model = app_core::UiInputModel::TouchFirst;

    device.touch(app_core::touch::UiAction::OpenView(AppView::Chapters));
    device.settle();
    assert_eq!(device.app.view, AppView::Chapters);

    // Keep selection = 2 while TouchFirst viewport moves to 275 in portrait (25 * 11).
    device.app.orientation = app_core::DisplayOrientation::PortraitButtonsLeft;
    device.app.selection = 2;
    device.app.touch_viewport_start = 275;
    let rows = app_core::touch_toc_visible_rows(true);
    assert!(storage::book_build::ensure_toc_viewport(
        &mut device.card,
        &mut device.store,
        0,
        275,
        rows,
        device.app.chapters_expanded,
        true,
    ));

    let request = device.app.render_request(app_core::RenderKind::Page);
    let mut library_entries = [ui::UiLibraryRow {
        name: "",
        is_folder: false,
        series: "",
        title_suffix: "",
        title_len: 0,
        volume: "",
        file_name: "",
        open: false,
    }; reader_cache::store::LIBRARY_WINDOW];
    let mut chapters = [ui::UiTocItem {
        title: "",
        level: 1,
        page: 0,
        has_subsections: false,
        expanded: false,
        is_subsection: false,
        chapter: 0,
    }; storage::views::MAX_UI_CHAPTERS];
    let model =
        storage::views::ui_model(request, &device.store, &mut library_entries, &mut chapters);
    let first_idx = 275usize
        .checked_sub(usize::from(model.chapters_window_start))
        .expect("window covers chapter 275");
    assert_eq!(model.chapters[first_idx].chapter, 275);
    assert_eq!(model.chapters[first_idx].title, "Chapter 276");

    // Independently prove chapter 275's title is rendered: changing only that
    // resident title must change the framebuffer, not merely the row action.
    // Then tap row 0 to check the reducer independently.
    let mut fb = display::fb::Framebuffer::new();
    let mut hit_map = ui::hit_map::HitMap::EMPTY;
    ui::app_render::render_request_with_hit_map(&mut fb, request, &model, &mut hit_map);
    let mut changed_chapters = model.chapters.to_vec();
    changed_chapters[first_idx].title = "Different title";
    let changed_model = ui::app_render::UiRenderModel {
        chapters: &changed_chapters,
        ..model
    };
    let mut changed_frame = display::fb::Framebuffer::new();
    let mut changed_map = ui::hit_map::HitMap::EMPTY;
    ui::app_render::render_request_with_hit_map(
        &mut changed_frame,
        request,
        &changed_model,
        &mut changed_map,
    );
    assert_ne!(
        fb.bytes(),
        changed_frame.bytes(),
        "chapter 275 must be drawn"
    );
    let row0 = hit_map
        .targets()
        .iter()
        .find_map(|t| match t.tap {
            Some(
                action @ app_core::touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 0,
                    toggle_expand: false,
                },
            ) => Some(action),
            _ => None,
        })
        .expect("rendered row 0 touch target");
    device.touch(row0);
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.chapter, 275);
}

#[test]
fn store_global_settings_migrates_legacy_v4_state_identity_for_resume() {
    let book_bytes = epub("Flat Legacy Book", 8, 5);
    let card = Card::blank();
    card.put("BOOKS/Flat.epub", &book_bytes);
    let mut device = Device::wake(&card);
    let (display_name, size) = {
        let entry = device
            .store
            .catalog_entry(0)
            .expect("flat catalog entry present");
        (entry.display_name.clone(), entry.byte_size)
    };
    let legacy_hash = proto::cache::legacy_source_hash(&display_name, size)
        .expect("flat book has a pre-v8 legacy identity");

    let remove_state_files = || {
        for name in ["READER/STATEA.BIN", "READER/STATEB.BIN", "READER/STATE.BIN"] {
            if card.read(name).is_some() {
                card.delete(name);
            }
        }
    };
    let encode_v4 = |hash: u32| -> [u8; proto::nvm::AppStateRecord::V5_ENCODED_LEN] {
        let mut record = proto::nvm::AppStateRecord::new(app_core::FIRST_SD_BOOK_ID);
        record.chapter = 2;
        record.screen = 7;
        record.source_hash = hash;
        record.source_size = size;
        // The old layout stops at its checksum, before the font pack.
        let mut raw = [0u8; proto::nvm::AppStateRecord::V5_ENCODED_LEN];
        raw.copy_from_slice(&record.encode()[..proto::nvm::AppStateRecord::V5_ENCODED_LEN]);
        raw[4] = 4;
        let mut fnv = 0x811C_9DC5u32;
        for byte in &raw[..32] {
            fnv ^= *byte as u32;
            fnv = fnv.wrapping_mul(0x0100_0193);
        }
        raw[32..36].copy_from_slice(&fnv.to_le_bytes());
        raw
    };

    // An unresolvable legacy identity refuses StoreSettings rather than dropping
    // legacy interpretation across a V5 rewrite.
    remove_state_files();
    card.put_short("READER/STATE.BIN", &encode_v4(legacy_hash ^ 1));
    let mut bad_settings = device.app.persisted();
    bad_settings.refresh_policy = app_core::RefreshPolicy::FullEveryTen as u8;
    assert!(
        !storage::book_build::store_global_settings(&mut device.card, &device.store, bad_settings),
        "unresolvable legacy identity must refuse settings-only V5 rewrite"
    );

    // A uniquely matched legacy identity migrates to v8 on StoreSettings and
    // preserves both the updated setting and resume to the original book/position.
    remove_state_files();
    card.put_short("READER/STATE.BIN", &encode_v4(legacy_hash));
    let mut next_settings = device.app.persisted();
    next_settings.refresh_policy = app_core::RefreshPolicy::FullEveryTen as u8;
    assert!(storage::book_build::store_global_settings(
        &mut device.card,
        &device.store,
        next_settings
    ));
    device.sleep();

    let woken = Device::wake(&card);
    assert_eq!(
        woken.app.refresh_policy,
        app_core::RefreshPolicy::FullEveryTen
    );
    assert_eq!(woken.app.book_id, app_core::FIRST_SD_BOOK_ID);
    assert_eq!(woken.app.chapter, 2);
    assert_eq!(woken.app.page, 7);
}

#[test]
fn bezel_expand_crossing_toc_window_keeps_selected_chapter_and_loads_children() {
    let card = Card::blank();
    card.put(HOME, &epub("Window Expand Book", 280, 9));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("86");
    device.choose(BOOK);
    device.settle();

    device.press(Button::Confirm);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Chapters);

    // Shape TOC into:
    // - Branch 0: parent 0 with subsections 1..=241
    // - Top-level chapters 242..=254 (13 chapters)
    // - Branch 255: parent 255 (at portrait last row 14 when branch 0 is collapsed, and at
    //   the 256-entry TOC_WINDOW_CAPACITY boundary!) with subsections 256..=259
    // - Top-level chapters 260..=279
    let mut subs = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
    for ch in 1..=241 {
        subs[ch / 8] |= 1 << (ch % 8);
        device.store.set_chapter_subsection(ch, true);
    }
    for ch in 256..=259 {
        subs[ch / 8] |= 1 << (ch % 8);
        device.store.set_chapter_subsection(ch, true);
    }
    device.app.sd_chapter_subsections = subs;

    for portrait in [true, false] {
        device.app.orientation = if portrait {
            app_core::DisplayOrientation::PortraitButtonsLeft
        } else {
            app_core::DisplayOrientation::LandscapeButtonsBottom
        };

        // Start with branch 0 expanded and window at 0..256 (so 256..=259 are NOT loaded).
        device.app.chapters_expanded = Some(0);
        device.app.selection = 0;
        assert!(storage::book_build::ensure_toc_window(
            &mut device.card,
            &mut device.store,
            0,
            0,
            Some(0),
            portrait,
        ));
        assert!(device.store.toc_record_loaded(0));
        assert!(!device.store.toc_record_loaded(256));

        // Move selection to chapter 255 (in landscape, chapter 255 is also past row 8; in portrait,
        // once branch 0 collapses, chapter 255 is visible ordinal 14 = last row!).
        device.app.selection = 255;
        device.press(Button::PagePrevious);
        assert_eq!(
            device.app.chapters_expanded,
            Some(255),
            "closing branch 0 and opening branch 255 must keep selection at 255"
        );
        assert_eq!(device.app.selection, 255);

        // Moving onto an already-visible child must retain the shifted window.
        for selection in [255, 256] {
            device.app.selection = selection;
            assert!(storage::book_build::ensure_toc_window(
                &mut device.card,
                &mut device.store,
                0,
                usize::from(device.app.selection),
                device.app.chapters_expanded,
                portrait,
            ));
            for ch in 255..=259 {
                assert!(
                    device.store.toc_record_loaded(ch),
                    "portrait={portrait}: revealed chapter/child {ch} must be loaded across 256 boundary"
                );
            }

            let request = device.app.render_request(app_core::RenderKind::Page);
            let mut library_entries = [ui::UiLibraryRow {
                name: "",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            }; reader_cache::store::LIBRARY_WINDOW];
            let mut chapters = [ui::UiTocItem {
                title: "",
                level: 1,
                page: 0,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            }; storage::views::MAX_UI_CHAPTERS];
            let model = storage::views::ui_model(
                request,
                &device.store,
                &mut library_entries,
                &mut chapters,
            );

            let find_title = |ch: u16| -> Option<&str> {
                model
                    .chapters
                    .iter()
                    .find(|item| item.chapter == ch)
                    .map(|item| item.title)
            };
            assert_eq!(find_title(255), Some("Chapter 256"));
            assert_eq!(find_title(256), Some("Chapter 257"));
            assert_eq!(find_title(259), Some("Chapter 260"));
        }
        device.app.selection = 255;
        // Verify Confirm still opens the selected parent chapter 255.
        let before_confirm = device.app;
        device.app = device.app.apply_input(
            app_core::ReducerContext::new(1, 3),
            app_core::InputEvent::button(Button::Confirm),
        );
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.app.chapter, 255);
        device.app = before_confirm;
    }
}

/// The same unresolved handle reports Card when its catalog cannot be read.
#[test]
fn reader_jump_reports_a_catalog_read_failure() {
    let (card, mut device) = on_the_chapter_list();
    card.delete(HOME);
    card.put("BOOKS/A.epub", &epub("Replacement", 2, 9));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();

    device.press_only(Button::Previous);
    device.run_queued();
    device.press_only(Button::Confirm);
    device.card.refuse_one_read_after_mount();
    device.run_queued();

    assert!(device.app.book_unreadable());
    assert_eq!(
        device.store.reader_fault(),
        reader_cache::store::ReaderFault::Card
    );
}
