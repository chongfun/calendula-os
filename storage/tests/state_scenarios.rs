//! The global state record a settings change saves, and what it may write
//! beside it.

mod support;

use app_core::{AppView, LibraryEvent, ReaderSource, StorageCommand};
use reader_cache::files::read_position_file;
use support::{epub, Card, Device};

/// A boot that restored nothing still names a book: the scan defaults the
/// reader to the first catalog row, which nobody has opened. A settings
/// change saves the state then, with that book at page 0. The settings have
/// to land, but the book's own position on the card is not the app's to
/// overwrite: its page 0 is a default, and the card's page is the reader's.
#[test]
fn a_settings_save_before_any_open_leaves_the_books_position_alone() {
    let card = Card::blank();
    card.put("BOOKS/Shelf/Alpha.epub", &epub("Alpha", 6, 1));
    card.put("BOOKS/Shelf/Beta.epub", &epub("Beta", 6, 2));

    // Read the first catalog row to page 9 and sleep, so the card holds its
    // position. Then lose the state file, as a card from a firmware that kept
    // none, or a fresh one, does.
    let mut device = Device::wake(&card);
    let name = device
        .store
        .catalog_entry(0)
        .expect("a first row")
        .display_name
        .rsplit('/')
        .next()
        .expect("a file name")
        .to_string();
    device.open_library();
    device.choose("Shelf");
    device.choose(&name);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(device.app.book_id, ReaderSource::sd(0).book_id());
    device.turn(9);
    let loaded = device.store.loaded_book_snapshot().expect("loaded");
    let (root, locator) = (loaded.root, loaded.path.to_string());
    let key = proto::cache::cache_key_from(loaded.identity.0);
    device.sleep();
    // Written as A/B generations, with a legacy single file read as well.
    for name in ["STATEA.BIN", "STATEB.BIN", "STATE.BIN"] {
        let path = format!("READER/{name}");
        if card.read(&path).is_some() {
            card.delete(&path);
        }
    }
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root,
        locator: &locator,
    };
    let position = || card.session(|root| read_position_file(root, &owner));
    assert_eq!(position().map(|(_, page)| page), Some(9));

    // Nothing restored, so the reader is on the scan's default.
    let mut device = Device::wake(&card);
    assert_eq!(device.app.book_id, ReaderSource::sd(0).book_id());
    assert!(!device.store.holds_book(device.app.book_id));

    // What a settings change dispatches.
    let record = device.app.persisted();
    device.send(StorageCommand::StoreProgress {
        state: record,
        catalog_epoch: None,
    });
    device.settle();
    device.sleep();

    assert_eq!(
        position().map(|(_, page)| page),
        Some(9),
        "the book's position is the reader's"
    );
    assert!(
        ["STATEA.BIN", "STATEB.BIN"]
            .iter()
            .any(|name| card.read(&format!("READER/{name}")).is_some()),
        "the settings still landed"
    );
}

/// A boot onto a saved book checks for a firmware update, loads the catalog
/// snapshot, restores the book and lists the library. Every session it opens
/// is a remount the reader waits for, so they share one.
#[test]
fn a_boot_onto_a_saved_book_opens_one_card_session() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 6, 1));
    card.put("BOOKS/Beta.epub", &epub("Beta", 6, 2));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Beta.epub");
    device.turn(5);
    let book_id = device.app.book_id;
    device.sleep();

    let woken = Device::wake_queued_only(&card);
    assert!(
        woken.saw(|event| matches!(
            event,
            LibraryEvent::Restored { book_id: restored, page: 5, page_count, .. }
                if *restored == book_id && *page_count > 0
        )),
        "{:?}",
        woken.log
    );
    assert!(woken.saw(|event| matches!(event, LibraryEvent::FolderListed { .. })));
    assert_eq!(woken.card.sessions, 1);
}

/// The session every restore step shares will not open. Each step reports its
/// own failure, and the scan that follows still brings the book back.
#[test]
fn a_boot_whose_first_mount_is_refused_restores_after_a_scan() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 6, 1));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Alpha.epub");
    device.turn(3);
    let book_id = device.app.book_id;
    device.sleep();

    let woken = Device::wake_refusing_one_mount(&card);
    assert!(woken.saw(|event| matches!(event, LibraryEvent::CustomFont { available: false })));
    assert!(
        woken.saw(|event| matches!(
            event,
            LibraryEvent::Restored { book_id: restored, page: 3, .. } if *restored == book_id
        )),
        "{:?}",
        woken.log
    );
}

/// Two books, the second closed on `turns` pages in after `change` set the
/// reader up, and the frame it slept on.
fn asleep_on_a_page(turns: u32, change: impl FnOnce(&mut Device)) -> (Card, app_core::ReaderState) {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 6, 1));
    card.put("BOOKS/Beta.epub", &epub("Beta", 6, 2));
    let mut device = Device::wake(&card);
    change(&mut device);
    device.open_library();
    device.choose("Beta.epub");
    device.turn(turns);
    let app = device.app;
    device.sleep();
    (card, app)
}

fn loaded(device: &Device) -> LibraryEvent {
    *device
        .log
        .iter()
        .rev()
        .find(|event| matches!(event, LibraryEvent::Loaded { .. }))
        .expect("the open was answered")
}

/// From the update check to the first page in RAM, a wake into reading opens
/// the card once.
#[test]
fn a_wake_into_reading_has_its_page_after_one_card_session() {
    for turns in [0, 5, 20, 47] {
        let (card, slept) = asleep_on_a_page(turns, |_| {});
        let mut woken = Device::power_on(&card);
        woken.app = app_core::ReaderState::boot_into_reading();
        // A touch-first board fences the open to the catalog, which checks
        // the file on the card first unless the boot already has.
        #[cfg(feature = "touch-ui")]
        {
            woken.app = woken
                .app
                .with_input_model(app_core::UiInputModel::TouchFirst);
        }
        let mut checked = false;
        assert!(woken.boot(true, || {
            checked = true;
            true
        }));
        woken.run_queued();
        assert!(checked);
        assert_eq!(woken.card.sessions, 1, "page {turns}");
        assert_eq!(woken.app.view, AppView::Reading);
        assert_eq!(
            (woken.app.book_id, woken.app.page, woken.app.chapter),
            (slept.book_id, slept.page, slept.chapter)
        );
        let index = usize::from(
            ReaderSource::from_book_id(slept.book_id)
                .sd_index()
                .unwrap(),
        );
        assert!(woken.store.covers_global_page(index, slept.page));
    }
}

/// Loading the page ahead of the open changes when the card is read, not what
/// the open answers or what the next sleep saves.
#[test]
fn a_preloaded_page_opens_as_the_open_would_have_loaded_it() {
    for turns in [0, 5, 20, 47] {
        let (card, _) = asleep_on_a_page(turns, |_| {});
        let plain = Device::wake_into_reading_unloaded(&card);
        let ahead = Device::wake_into_reading(&card);
        assert!(ahead.card.sessions < plain.card.sessions);
        assert_eq!(loaded(&ahead), loaded(&plain));
        assert_eq!(ahead.app, plain.app);

        let mut ahead = ahead;
        ahead.settle();
        if turns < 47 {
            ahead.turn(1);
        }
        let page = ahead.app.page;
        ahead.sleep();
        assert_eq!(Device::wake_into_reading(&card).app.page, page);
    }
}

/// The preload lays the page out as the app will ask for it. Any setting it
/// missed would drop the page and cost the open its sessions back.
#[test]
fn a_preload_follows_the_saved_layout() {
    let (card, slept) = asleep_on_a_page(5, |device| {
        device.app.font_size = display::font::FontSize::Large;
        device.app.margins = display::font::Margins::Wide;
        device.app.orientation = app_core::DisplayOrientation::LandscapeButtonsBottom;
    });
    let woken = Device::wake_into_reading(&card);
    assert_eq!(woken.app.type_settings(), slept.type_settings());
    assert_eq!(woken.app.page, slept.page);
    assert_eq!(woken.card.sessions, 1);
}

/// With no cache to load from, the boot builds nothing. The open does, in a
/// session of its own, and lands on the same page.
#[test]
fn a_wake_with_no_cache_leaves_the_build_to_the_open() {
    let (card, slept) = asleep_on_a_page(5, |_| {});
    let mut clearing = Device::wake(&card);
    let index = ReaderSource::from_book_id(slept.book_id)
        .sd_index()
        .unwrap();
    assert!(storage::book_build::clear_book_cache(
        &mut clearing.card,
        &mut clearing.store,
        index
    ));
    drop(clearing);

    let mut woken = Device::power_on(&card);
    woken.app = app_core::ReaderState::boot_into_reading();
    assert!(woken.boot(true, || true));
    assert_eq!(woken.card.sessions, 1);
    assert!(!woken
        .store
        .covers_global_page(usize::from(index), slept.page));
    woken.settle();
    assert_eq!(
        (woken.app.view, woken.app.page),
        (AppView::Reading, slept.page)
    );
}

/// An update that asked for a reset ends the boot: nothing after it reads the
/// card or reaches the app.
#[test]
fn an_update_that_needs_a_reset_stops_the_boot() {
    let (card, _) = asleep_on_a_page(5, |_| {});
    let before = card.disk.writes();
    let mut woken = Device::power_on(&card);
    assert!(!woken.boot(true, || false));
    assert_eq!(woken.card.sessions, 1);
    assert!(woken.log.is_empty(), "{:?}", woken.log);
    assert!(woken.store.catalog_is_empty());
    assert_eq!(card.disk.writes(), before);
}

/// A computer replaced the saved book while the device slept. Its cache still
/// stands, and the wake must not show a page from it.
#[test]
fn a_replaced_book_is_not_preloaded() {
    let (card, _) = asleep_on_a_page(5, |_| {});
    card.delete("BOOKS/Beta.epub");
    card.put("BOOKS/Beta.epub", &epub("Beta", 3, 9));
    let mut woken = Device::power_on(&card);
    woken.app = app_core::ReaderState::boot_into_reading();
    assert!(woken.boot(true, || true));
    assert!(!woken.saw(|event| matches!(event, LibraryEvent::Restored { .. })));
    assert!(woken.store.loaded_book_snapshot().is_none());
}
