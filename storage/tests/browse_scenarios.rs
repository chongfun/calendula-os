//! Moving through the library's folders when the reader does not wait for
//! the answer. Back while a move is out takes the reader Home, but the
//! storage task still carries the move out, so the app has to end up in the
//! folder storage is in.

mod support;

use app_core::{AppView, Button};
use support::{epub, Card, Device};

fn shelf() -> Card {
    let card = Card::blank();
    card.put("BOOKS/Shelf/Alpha.epub", &epub("Alpha", 2, 1));
    card.put("BOOKS/Shelf/Beta.epub", &epub("Beta", 2, 2));
    card.put("BOOKS/Shelf/Gamma.epub", &epub("Gamma", 2, 3));
    card
}

/// The app and the storage task agree on where browsing is.
fn assert_in_step(device: &Device) {
    assert_eq!(
        device.app.library_depth == 0,
        device.store.browse().is_root(),
        "app depth {} against storage at {:?}",
        device.app.library_depth,
        device.store.browse().path()
    );
    assert_eq!(device.app.library_count, device.store.browse().count());
}

/// Back, and Back again before the Leave is answered. Storage leaves the
/// folder; the Library reopens at the root with it, and Back there goes Home
/// instead of asking storage to leave a folder it is not in.
#[test]
fn a_leave_walked_away_from_leaves_the_app_at_the_root_too() {
    let card = shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    assert_eq!(device.app.library_depth, 1);

    device.press_only(Button::Back);
    device.press_only(Button::Back);
    assert_eq!(device.app.view, AppView::Home);
    device.settle();

    device.open_library();
    assert_in_step(&device);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Home, "{:?}", device.log);
}

/// Confirm on the folder, then Back before the Enter is answered. Storage
/// goes into the folder; the Library reopens there with its rows, and Back
/// leaves it.
#[test]
fn an_enter_walked_away_from_leaves_the_app_in_the_folder_too() {
    let card = shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.point_at("Shelf");
    device.press_only(Button::Confirm);
    device.press_only(Button::Back);
    assert_eq!(device.app.view, AppView::Home);
    device.settle();

    device.open_library();
    assert_in_step(&device);
    assert_eq!(device.app.library_depth, 1);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Library, "{:?}", device.log);
    assert_eq!(device.app.library_depth, 0);
    assert_in_step(&device);
}

/// Back, Back, Files and Back again, all before the first Leave is answered.
/// Storage leaves the folder on the first, and refuses the second at the root
/// with no rows; the app still ends at the root with storage, and Back there
/// goes Home.
#[test]
fn a_leave_replaced_before_its_answer_still_leaves_the_app_at_the_root() {
    let card = shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    assert_eq!(device.app.library_depth, 1);

    device.press_only(Button::Back);
    device.press_only(Button::Back);
    device.press_only(Button::Back);
    assert_eq!(device.app.view, AppView::Library);
    device.press_only(Button::Back);
    device.settle();

    assert_in_step(&device);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Home, "{:?}", device.log);
}

fn series_shelf() -> Card {
    let card = shelf();
    card.put("BOOKS/Loose.epub", &epub("Loose", 2, 4));
    card.put("BOOKS/Shelf/Set/Deep.epub", &epub("Deep", 2, 5));
    card
}

/// The name of the row under the Library cursor.
fn row_under_cursor(device: &Device) -> String {
    let at = usize::from(device.app.selection) - device.store.folder_start();
    device.rows()[at].clone()
}

/// Raise the key sheet over the page and take its Library key.
fn library_from_the_sheet(device: &mut Device) {
    assert_eq!(device.app.view, AppView::Reading);
    device.press(Button::Back);
    assert!(device.app.reading_overlay.is_bezel_sheet());
    device.press(Button::Previous);
    assert_eq!(device.app.view, AppView::Library, "{:?}", device.log);
    assert!(device.app.library_browse.is_idle());
}

/// A boot leaves browsing at the root. The sheet's Library still opens in
/// the folder that holds the open book, on that book, and each Back from
/// there goes up one level and then to the page.
#[test]
fn the_sheets_library_opens_in_the_open_books_folder_after_a_boot() {
    let card = series_shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose("Beta.epub");
    assert_eq!(device.app.view, AppView::Reading);
    device.turn(1);
    let place = (device.app.book_id, device.app.chapter, device.app.page);
    device.sleep();

    let mut device = Device::wake(&card);
    assert!(device.store.browse().is_root());
    if device.app.view != AppView::Reading {
        device.press(Button::Confirm);
    }
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);

    library_from_the_sheet(&mut device);
    assert_eq!(device.app.library_depth, 1);
    assert_eq!(device.store.browse().path().as_str(), "Shelf");
    assert_eq!(row_under_cursor(&device), "Beta.epub");
    assert_in_step(&device);

    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.library_depth, 0);
    assert_eq!(row_under_cursor(&device), "Shelf");
    assert_in_step(&device);

    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(
        (device.app.book_id, device.app.chapter, device.app.page),
        place
    );
}

/// Browsing stands in another folder, two levels from the book's. The move
/// goes straight there, and Confirm on the row it lands on is the same book
/// at the same place.
#[test]
fn the_sheets_library_leaves_another_folder_for_the_books_own() {
    let card = series_shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose("Set");
    device.choose("Deep.epub");
    device.turn(1);
    let place = (device.app.book_id, device.app.chapter, device.app.page);

    // Walk browsing back to the root through the sheet's Library.
    library_from_the_sheet(&mut device);
    assert_eq!(device.app.library_depth, 2);
    assert_eq!(row_under_cursor(&device), "Deep.epub");
    device.press(Button::Back);
    device.press(Button::Back);
    assert_eq!(device.app.library_depth, 0);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert!(device.store.browse().is_root());

    library_from_the_sheet(&mut device);
    assert_eq!(device.store.browse().path().as_str(), "Shelf/Set");
    assert_eq!(device.app.library_depth, 2);
    assert_eq!(row_under_cursor(&device), "Deep.epub");
    assert_in_step(&device);

    device.press(Button::Confirm);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(
        (device.app.book_id, device.app.chapter, device.app.page),
        place
    );
}

/// A book at the root has no folder to enter. The cursor still lands on it,
/// and one Back returns to the page.
#[test]
fn the_sheets_library_lands_on_a_book_at_the_root() {
    let card = series_shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Loose.epub");
    device.turn(1);
    let place = (device.app.book_id, device.app.chapter, device.app.page);

    library_from_the_sheet(&mut device);
    assert_eq!(device.app.library_depth, 0);
    assert_eq!(row_under_cursor(&device), "Loose.epub");
    assert_in_step(&device);

    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(
        (device.app.book_id, device.app.chapter, device.app.page),
        place
    );
}

/// The card refuses the listing. Browsing stays where it was, the Library
/// shows that folder, and Back still returns to the page.
#[test]
fn a_refused_listing_leaves_the_sheets_library_where_browsing_was() {
    let card = series_shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose("Set");
    device.choose("Deep.epub");
    library_from_the_sheet(&mut device);
    device.press(Button::Back);
    device.press(Button::Back);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Reading);

    device.press(Button::Back);
    card.disk.refuse_next_reads(1);
    device.press(Button::Previous);
    assert_eq!(device.app.view, AppView::Library, "{:?}", device.log);
    assert!(device.app.library_browse.is_idle());
    assert!(device.store.browse().is_root());
    assert_eq!(device.app.library_depth, 0);
    assert_in_step(&device);

    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
}

/// The reader leaves the sheet's Library before storage lists its folder,
/// then picks a row from the root rows still on screen. Storage has moved
/// to the book's folder by then, so it refuses the pick instead of opening
/// the row with that number there.
#[test]
fn a_pick_on_the_rows_the_sheets_library_replaced_is_refused() {
    let card = series_shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose("Set");
    device.choose("Deep.epub");
    let deep = device.app.book_id;
    library_from_the_sheet(&mut device);
    device.press(Button::Back);
    device.press(Button::Back);
    let root = device.rows();
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert!(device.store.browse().is_root());

    device.press(Button::Back);
    device.press_only(Button::Previous);
    assert_eq!(device.app.view, AppView::Library);
    device.press_only(Button::Back);
    assert_eq!(device.app.view, AppView::Home);
    device.press_only(Button::Back);
    assert_eq!(device.app.view, AppView::Library);
    while device.app.selection > 0 {
        device.press_only(Button::Previous);
    }
    assert_ne!(root[0], "Deep.epub");
    device.press_only(Button::Confirm);
    device.settle();

    assert_eq!(device.app.view, AppView::Library, "{:?}", device.log);
    assert_eq!(device.app.book_id, deep);
    assert_eq!(device.store.browse().path().as_str(), "Shelf/Set");
    assert_eq!(device.app.library_depth, 2);
    assert_in_step(&device);
    // The rows on screen are the folder's now, and a pick on them opens.
    device.choose("Deep.epub");
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
}
