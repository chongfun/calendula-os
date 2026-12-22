//! What the reader is told when a book will not open.
//!
//! Tests run the real storage task over a FAT image and the real reducer over
//! its events. See `support`.

mod support;

use app_core::{AppView, Button, LibraryEvent};
use reader_cache::store::ReaderFault;
use support::{epub, Card, Device};

/// Returns `bytes` as a text conversion leaves them: every byte that is not
/// part of valid UTF-8 becomes U+FFFD (EF BF BD).
fn through_a_text_conversion(bytes: &[u8]) -> Vec<u8> {
    String::from_utf8_lossy(bytes).into_owned().into_bytes()
}

/// Returns `bytes` with the end record pointing the central directory at
/// 0xBFEF0000, the offset a real converted book on a card claimed.
fn with_directory_far_past_the_end(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let eocd = out
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
        .expect("an end record");
    out[eocd + 16..eocd + 20].copy_from_slice(&0xBFEF_0000u32.to_le_bytes());
    out
}

/// Read one book, then go back to the Library and pick `broken`. Returns
/// the events that pick produced.
fn read_then_pick(card: &Card, broken: &str) -> (Device, Vec<LibraryEvent>) {
    let mut device = Device::wake(card);
    device.open_library();
    device.choose("Good.epub");
    assert_eq!(device.app.view, AppView::Reading);
    while device.app.view != AppView::Library {
        device.press(Button::Back);
    }
    let before = device.log.len();
    device.choose(broken);
    let events = device.log[before..].to_vec();
    (device, events)
}

/// A damaged book keeps the reader on its error page, which names the
/// damage.
#[test]
fn a_damaged_book_says_its_file_is_damaged() {
    for (name, bytes) in [
        (
            "Converted.epub",
            through_a_text_conversion(&epub("Converted", 3, 2)),
        ),
        (
            "Far.epub",
            with_directory_far_past_the_end(&epub("Far", 3, 3)),
        ),
    ] {
        let card = Card::blank();
        card.put("BOOKS/Good.epub", &epub("Good", 3, 1));
        card.put(&format!("BOOKS/{name}"), &bytes);

        let (device, events) = read_then_pick(&card, name);

        let book_id = device.app.book_id;
        assert!(
            events.iter().any(|event| matches!(
                event,
                LibraryEvent::BookOpenUnreadable { book_id: id, .. } if *id == book_id
            )),
            "{name}: {events:?}"
        );
        assert_eq!(device.app.view, AppView::Reading, "{name}");
        assert!(device.app.book_unreadable(), "{name}");
        assert_eq!(device.store.reader_fault(), ReaderFault::Damaged, "{name}");
    }
}

/// A book that opens fine leaves no fault behind from the one before it.
#[test]
fn opening_a_good_book_clears_the_last_fault() {
    let card = Card::blank();
    card.put("BOOKS/Good.epub", &epub("Good", 3, 1));
    card.put(
        "BOOKS/Converted.epub",
        &through_a_text_conversion(&epub("Converted", 3, 2)),
    );
    let (mut device, _) = read_then_pick(&card, "Converted.epub");
    assert_eq!(device.store.reader_fault(), ReaderFault::Damaged);

    while device.app.view != AppView::Library {
        device.press(Button::Back);
    }
    device.choose("Good.epub");

    assert!(!device.app.book_unreadable());
    assert_eq!(device.store.reader_fault(), ReaderFault::Unknown);
}

/// A card read refused anywhere in a first open, while reading the row's
/// catalog record, finding the book's folder or reading the book, is a card
/// fault. The book is on the card the whole time, so no message tells the
/// user it is missing or damaged.
#[test]
fn a_refused_read_while_opening_a_book_is_a_card_fault() {
    let mut unreadable = 0usize;
    for probe in 0..4_000 {
        let card = Card::blank();
        card.put("BOOKS/Shelf/Good.epub", &epub("Good", 3, 1));
        let mut device = Device::wake(&card);
        device.open_library();
        device.choose("Shelf");
        device.point_at("Good.epub");
        card.disk.refuse_read_in(Some(probe));
        device.press_only(Button::Confirm);
        device.run_queued();
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        if !fired {
            break;
        }
        if device.app.book_unreadable() {
            unreadable += 1;
            assert_eq!(
                device.store.reader_fault(),
                ReaderFault::Card,
                "probe {probe}: {:?}",
                device.log
            );
        }
    }
    assert!(unreadable > 20, "the sweep reached the open: {unreadable}");
}

/// An unfenced relayout still owes a reader error when a rescan removed its
/// owner. The error must render in the new orientation, not a loading plate.
#[test]
fn a_failed_reader_resolution_after_relayout_shows_the_error() {
    let card = Card::blank();
    card.put("BOOKS/Good.epub", &epub("Good", 3, 1));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Good.epub");
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    let book_id = device.app.book_id;
    let handle = app_core::ReaderSource::from_book_id(book_id)
        .sd_index()
        .expect("SD book");

    card.delete("BOOKS/Good.epub");
    card.put("BOOKS/Other.epub", &epub("Other", 2, 2));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();

    device.app.orientation = app_core::DisplayOrientation::LandscapeButtonsBottom;
    assert!(device.store.portrait(), "the previous layout was portrait");
    let command = app_core::open_book_command(
        &device.app,
        handle,
        device.host.latest_request,
        None,
        None,
        None,
    );
    device.send(command);
    device.run_queued();

    assert!(device.app.book_unreadable());
    assert_eq!(device.store.reader_fault(), ReaderFault::Missing);
    let request = device.app.render_request(app_core::RenderKind::Page);
    assert!(!device.store.portrait());
    assert!(!storage::views::reader_shows_plate(request, &device.store));
}

/// A retained handle must distinguish a refused session or record read from a
/// completed lookup that proves no matching owner. A successful retry stages
/// the owner again, not the replacement row.
#[test]
fn reader_resolution_preserves_catalog_read_faults() {
    let card = Card::blank();
    card.put("BOOKS/Good.epub", &epub("Good", 3, 1));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Good.epub");
    let handle = app_core::ReaderSource::from_book_id(device.app.book_id)
        .sd_index()
        .expect("SD book") as usize;
    let identity = device.store.persisted_identity(device.app.book_id);

    // Invalidate the staged row without losing the retained owner.
    device.store.clear_catalog();
    card.disk.refuse_read_in(Some(0));
    assert_eq!(
        storage::library_sd::load_reader_entry_checked(&mut device.card, &mut device.store, handle),
        Err(ReaderFault::Card)
    );
    card.disk.refuse_read_in(None);
    device.card.refuse_one_read_after_mount();
    assert_eq!(
        storage::library_sd::load_reader_entry_checked(&mut device.card, &mut device.store, handle),
        Err(ReaderFault::Card)
    );
    card.disk.refuse_read_in(None);
    assert!(storage::library_sd::load_reader_entry_checked(
        &mut device.card,
        &mut device.store,
        handle,
    )
    .is_ok());
    assert_eq!(
        device.store.persisted_identity(device.app.book_id),
        identity
    );
}

/// After a failed fenced pick of B (which reuses A's handle while A's
/// `reading_identity` remains retained), a catalog refresh clears `active_index`
/// but keeps B's snapshot. An unfenced retry must resolve identity and locator
/// from the same retained owner (B), never pairing B's locator with A's
/// identity and reporting `Missing`.
#[test]
fn retry_after_failed_pick_and_catalog_refresh_opens_selected_book() {
    let mut exercised = false;
    for probe in 0..400 {
        let card = Card::blank();
        card.put("BOOKS/Shelf/A.epub", &epub("A", 3, 1));
        let mut device = Device::wake(&card);
        device.open_library();
        device.choose("Shelf");
        device.choose("A.epub");
        device.settle();
        assert_eq!(device.app.view, AppView::Reading);
        let handle_a = app_core::ReaderSource::from_book_id(device.app.book_id)
            .sd_index()
            .expect("SD book A");
        assert_eq!(handle_a, 0);

        // Add B at /BOOKS root so it takes row 0 (same handle as A) while A shifts to row 1.
        card.put("BOOKS/B.epub", &epub("B", 3, 2));
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.run_queued();
        let id_a = device.store.loaded_identity;

        while device.app.view != AppView::Library {
            device.press(Button::Back);
        }
        device.point_at("B.epub");
        card.disk.refuse_read_in(Some(probe));
        device.press_only(Button::Confirm);
        device.run_queued();
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        if !fired {
            break;
        }
        if !(device.app.view == AppView::Reading
            && device.app.book_unreadable()
            && device.store.reading_book_identity(device.app.book_id) == Some(id_a)
            && device
                .store
                .retained_reader_snapshot(handle_a as usize)
                .is_some_and(|snap| snap.identity != id_a))
        {
            continue;
        }

        exercised = true;
        let b_identity = device
            .store
            .retained_reader_snapshot(handle_a as usize)
            .expect("B snapshot retained")
            .identity;
        assert_ne!(b_identity, id_a);

        // Refresh again so `clear_catalog` clears `active_index` while preserving B's snapshot.
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.run_queued();
        assert_eq!(
            device
                .store
                .retained_reader_snapshot(handle_a as usize)
                .map(|snap| snap.identity),
            Some(b_identity)
        );

        // Retry B unfenced (as BezelKeys Home retry does).
        let retry = app_core::open_book_command(
            &device.app,
            handle_a,
            device.host.latest_request,
            None,
            None,
            None,
        );
        device.send(retry);
        device.run_queued();

        assert!(!device.app.book_unreadable(), "probe {probe}");
        assert_eq!(
            device.store.reader_status(),
            reader_cache::store::BookLoadStatus::Ready,
            "probe {probe}"
        );
        assert_eq!(device.store.loaded_identity, b_identity, "probe {probe}");
        break;
    }
    assert!(
        exercised,
        "expected a probe where B's open failed while keeping A's reading_identity and B's snapshot"
    );
}

/// If a fenced pick of B at row 0 fails during `load_active_entry` (before B
/// is staged), A's retained handle owner must be cleared so returning Home and
/// pressing Confirm retries B at row 0 instead of reopening A.
#[test]
fn retry_after_failed_row_staging_opens_selected_book() {
    let mut exercised = false;
    for probe in 0..400 {
        let card = Card::blank();
        card.put("BOOKS/Shelf/A.epub", &epub("A", 3, 1));
        let mut device = Device::wake(&card);
        device.open_library();
        device.choose("Shelf");
        device.choose("A.epub");
        device.settle();
        assert_eq!(device.app.view, AppView::Reading);
        let handle_a = app_core::ReaderSource::from_book_id(device.app.book_id)
            .sd_index()
            .expect("SD book A");
        assert_eq!(handle_a, 0);
        let id_a = device.store.loaded_identity;

        // Add B at /BOOKS root so B takes row 0 while A shifts to row 1.
        card.put("BOOKS/B.epub", &epub("B", 3, 2));
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.run_queued();

        while device.app.view != AppView::Library {
            device.press(Button::Back);
        }
        device.point_at("B.epub");
        card.disk.refuse_read_in(Some(probe));
        device.press_only(Button::Confirm);
        device.run_queued();
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        if !fired {
            break;
        }
        if !(device.app.view == AppView::Reading
            && device.app.book_unreadable()
            && device.store.reader_fault() == ReaderFault::Card
            && device.store.active_index() != Some(0))
        {
            continue;
        }

        exercised = true;
        while device.app.view != AppView::Home {
            device.press(Button::Back);
        }
        device.press(Button::Confirm);
        device.settle();

        assert_eq!(device.app.view, AppView::Reading, "probe {probe}");
        assert!(!device.app.book_unreadable(), "probe {probe}");
        assert_eq!(
            device.store.reader_status(),
            reader_cache::store::BookLoadStatus::Ready,
            "probe {probe}"
        );
        assert_eq!(device.store.loaded_index, Some(0), "probe {probe}");
        assert_ne!(device.store.loaded_identity, id_a, "probe {probe}");
        let loaded = device
            .store
            .loaded_book_snapshot()
            .expect("loaded book snapshot");
        assert_eq!(loaded.path, "B.epub", "probe {probe}");
        break;
    }
    assert!(
        exercised,
        "expected a probe that fails fenced row staging during load_active_entry"
    );
}
