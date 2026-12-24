//! Storage while the Wi-Fi session holds the reader's memory.
//!
//! The loan is one way: the EPUB scratch goes to the radio and only the
//! session's reset brings it back. Until then storage refuses anything that
//! needs it. The reader can still leave the Wireless screen while a join is
//! running, so whatever the app is left waiting on has to be told no.

mod support;

use app_core::{AppView, Button, LibraryEvent};
use support::{epub, Card, Device};

fn shelf() -> Card {
    let card = Card::blank();
    card.put("BOOKS/Shelf/Alpha.epub", &epub("Alpha", 2, 1));
    card.put("BOOKS/Shelf/Beta.epub", &epub("Beta", 2, 2));
    card
}

/// A Library pick under the loan is refused out loud, and the Library is
/// usable again rather than holding its rail for a minute.
#[test]
fn a_pick_during_the_loan_is_refused_not_dropped() {
    let card = shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.sync.loan_granted();
    let before = device.log.len();
    device.point_at("Shelf");
    device.press(Button::Confirm);
    assert!(
        device.log[before..]
            .iter()
            .any(|event| matches!(event, LibraryEvent::RowFailed { .. })),
        "{:?}",
        &device.log[before..]
    );
    assert!(device.app.library_browse.is_idle(), "the wait is over");
    assert_eq!(device.app.view, AppView::Library);
}

/// Continuing a book from Home sends an open. Under the loan it is answered
/// as failed, which in the firmware clears the open gate and rolls the app
/// back to Home (`fw/src/tasks/app.rs`, not modeled here), instead of
/// leaving "opening" on screen with input held.
#[test]
fn an_open_during_the_loan_is_answered_as_failed() {
    let card = shelf();
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose("Alpha.epub");
    assert_eq!(device.app.view, AppView::Reading);
    // Portrait: the first Back shows the key sheet, the second acts on it.
    device.press(Button::Back);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Home);

    device.sync.loan_granted();
    let before = device.log.len();
    device.press(Button::Confirm);
    let book_id = device.app.book_id;
    let events = &device.log[before..];
    assert!(
        events.iter().any(|event| matches!(
            event,
            LibraryEvent::BookOpenFailed {
                book_id: id,
                catalog_mismatch: false,
                ..
            } if *id == book_id
        )),
        "{events:?}"
    );
}

/// The browser's list, read the way a session sends it: a piece at a time.
fn shelf_text(card: &Card, piece_bytes: usize) -> Option<String> {
    card.session(|root| {
        let mut text = Vec::new();
        let mut buffer = vec![0u8; piece_bytes];
        loop {
            let piece = upload_store::shelf_list::read_piece(root, text.len() as u32, &mut buffer)?;
            text.extend_from_slice(&buffer[..piece.len]);
            if text.len() as u32 >= piece.total {
                return Some(String::from_utf8(text).expect("the list is text"));
            }
            assert!(piece.len > 0, "a piece makes progress");
        }
    })
}

/// Every book is listed however many there are. The old list was one 4 KB
/// buffer and stopped where it ran out, without saying so.
#[test]
fn a_shelf_longer_than_the_buffer_lists_every_book() {
    let card = Card::blank();
    for index in 0..120 {
        let title = format!("A Book With Quite A Long Name Number {index:03}");
        card.put(&format!("BOOKS/{title}.epub"), &epub(&title, 1, index));
    }
    let mut device = Device::wake(&card);
    let mut buffer = [0u8; 4096];
    assert!(storage::library_sd::write_shelf_list(
        &mut device.card,
        &mut buffer
    ));
    let text = shelf_text(&card, 4096).expect("a list");
    assert!(text.len() > 4096, "{} bytes", text.len());
    assert_eq!(text.lines().count(), 120);
    for index in 0..120 {
        assert!(text.contains(&format!("Number {index:03}|")), "{index}");
    }
    // The size of a piece is the sender's business and changes nothing.
    assert_eq!(shelf_text(&card, 700).as_deref(), Some(text.as_str()));
}

/// A book in a folder used to be left out of the browser's list.
#[test]
fn a_book_in_a_folder_is_listed_with_its_folder() {
    let card = Card::blank();
    card.put("BOOKS/Shelf/Deep/Alpha.epub", &epub("Alpha", 1, 1));
    card.put("BOOKS/Beta.epub", &epub("Beta", 1, 2));
    card.put("Loose.epub", &epub("Loose", 1, 3));
    let mut device = Device::wake(&card);
    assert!(storage::library_sd::write_shelf_list(
        &mut device.card,
        &mut [0u8; 512]
    ));
    let text = shelf_text(&card, 4096).expect("a list");
    let starts = |prefix: &str| text.lines().any(|line| line.starts_with(prefix));
    assert!(starts("F|Shelf/Deep|Alpha|"), "{text}");
    assert!(starts("B|BETA"), "{text}");
    assert!(starts("R|LOOSE"), "{text}");
    assert_eq!(text.lines().count(), 3, "{text}");
}

/// A list the card would not finish is no list, not a shorter one.
#[test]
fn a_list_that_fails_part_way_is_not_served() {
    let card = shelf();
    let mut device = Device::wake(&card);
    let mut buffer = [0u8; 512];
    assert!(storage::library_sd::write_shelf_list(
        &mut device.card,
        &mut buffer
    ));
    assert!(shelf_text(&card, 512).is_some());
    device.card.disk.refuse_next_writes(1);
    assert!(!storage::library_sd::write_shelf_list(
        &mut device.card,
        &mut buffer
    ));
    assert_eq!(shelf_text(&card, 512), None);
}

/// Writing the list allocates, and a cluster an interrupted delete has yet to
/// free could be handed to it. So the delete is finished first, wherever it
/// stopped.
#[test]
fn an_interrupted_delete_is_finished_before_the_list_is_written() {
    use upload_store::reclaim::{read_journal, reclaim_entry, Journal, Place, ReclaimError, Slot};
    let is_unfinished = |journal: &Result<Journal, ReclaimError>| matches!(journal, Ok(Journal::Found(live)) if matches!(live.slot, Slot::Work(_)));
    let mut left_unfinished = 0;
    for landing in 0.. {
        let card = shelf();
        card.put_short("GONE.BIN", &[7; 40_000]);
        let mut device = Device::wake(&card);
        device.card.disk.fail_after_writes(landing);
        let done = card.session(|root| reclaim_entry(root, None, Place::Root, "GONE.BIN").is_ok());
        device.card.disk.refuse_next_writes(0);
        let unfinished = card.session(|root| is_unfinished(&read_journal(root)));
        left_unfinished += u32::from(unfinished);

        assert!(storage::library_sd::write_shelf_list(
            &mut device.card,
            &mut [0u8; 512]
        ));
        let unfinished = card.session(|root| is_unfinished(&read_journal(root)));
        assert!(!unfinished, "{landing} writes landed");
        if done {
            break;
        }
    }
    assert!(left_unfinished > 0, "no cut reached the case");
}

/// A journal the card will not read may still name clusters to free.
#[test]
fn no_list_is_written_over_an_unread_reclaim_journal() {
    let card = shelf();
    card.put_short("GONE.BIN", &[7; 40_000]);
    let mut device = Device::wake(&card);
    card.session(|root| {
        use upload_store::reclaim::{reclaim_entry, Place};
        reclaim_entry(root, None, Place::Root, "GONE.BIN").expect("deletes");
    });
    device.card.disk.refuse_reads_with_magic(Some(*b"CRJ1"));
    let writes = device.card.disk.writes();
    assert!(!storage::library_sd::write_shelf_list(
        &mut device.card,
        &mut [0u8; 512]
    ));
    assert_eq!(device.card.disk.writes(), writes);
}
