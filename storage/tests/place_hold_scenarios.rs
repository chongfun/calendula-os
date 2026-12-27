//! A restore's hold on the stored place.
//!
//! An open that cannot reach the reader's place yet lands them on a
//! provisional page and holds the place: a save at that page is not the
//! reader choosing it, so it must not overwrite the place on the card. The
//! hold ends when the reader turns away from the landing. These scenarios
//! cover the ways the wait for the place can end without the reader doing
//! that, and check the place survives each.

mod support;

use app_core::{AppView, Button, RefreshPolicy, StorageCommand};
use display::font::FontSize;
use proto::anchor::ContentAnchor;
use proto::identity::BookId;
use reader_cache::files::{read_place, read_position_file, read_state_file, PlaceRead};
use support::{epub, first_probe, Card, Device};

const FIRST: &str = "Alpha.epub";
const SECOND: &str = "Beta.epub";

fn open(device: &mut Device, name: &str) {
    to_home(device);
    device.open_library();
    if device.app.library_depth == 0 {
        device.choose("Shelf");
    }
    device.choose(name);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
}

/// Home, answering each press's commands as it goes but running no
/// background slice, so a walk the open left suspended is still where it was.
/// Portrait: the first Back in Reading shows the key sheet, the second acts.
fn to_home(device: &mut Device) {
    if device.app.view == AppView::Reading {
        device.press_only(Button::Back);
        device.press_only(Button::Back);
        device.run_queued();
    }
    while device.app.view != AppView::Home {
        device.press_only(Button::Back);
        device.run_queued();
    }
}

fn shelf() -> Card {
    let card = Card::blank();
    card.put(&format!("BOOKS/Shelf/{FIRST}"), &epub("Alpha", 6, 1));
    card.put(&format!("BOOKS/Shelf/{SECOND}"), &epub("Beta", 6, 2));
    card
}

/// Read the first book deep into a later chapter and put the device to sleep,
/// so the card holds its place. Returns the page.
fn read_deep_and_sleep(card: &Card) -> u32 {
    let mut device = Device::wake(card);
    open(&mut device, FIRST);
    let pages = device.app.sd_page_count;
    device.turn(pages * 3 / 4);
    let deep = device.app.page;
    assert!(
        device.app.chapter >= 3,
        "deep in the book: {:?}",
        device.app.chapter
    );
    device.sleep();
    deep
}

/// The book's cache cleared from the Library's actions sheet, which leaves
/// its place on the card, so the next open builds again from the start.
fn clear_first_books_cache(device: &mut Device) {
    device.open_library();
    if device.app.library_depth == 0 {
        device.choose("Shelf");
    }
    device.point_at(FIRST);
    device.press(Button::PagePrevious);
    device.press(Button::Previous);
    device.press(Button::Confirm);
    device.settle();
    to_home(device);
    device.settle();
}

/// Waiting on the walk, the reader goes Home. The slices carry on and the
/// walk finishes while nobody is reading the book, so the place cannot
/// fire there. Picking the book again closes it out at the landing page
/// first, which the hold has to refuse, and the reopen lands on the place.
#[test]
fn leaving_reading_while_the_place_waits_keeps_it() {
    let card = shelf();
    let deep = read_deep_and_sleep(&card);

    let mut device = Device::wake(&card);
    clear_first_books_cache(&mut device);
    device.open_library();
    if device.app.library_depth == 0 {
        device.choose("Shelf");
    }
    device.point_at(FIRST);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading);
    assert!(
        device.task.pending_place.is_some(),
        "the open is waiting on the walk for the place: page {}",
        device.app.page
    );
    let landed = device.app.page;
    assert_ne!(landed, deep);

    to_home(&mut device);
    device.settle();

    open(&mut device, FIRST);
    device.settle();
    assert_eq!(device.app.page, deep, "{:?}", device.log);
}

fn copy_id(device: &Device) -> BookId {
    device
        .store
        .loaded_book_snapshot()
        .and_then(|loaded| loaded.copy_id)
        .expect("the copy has an id")
}

fn stored_place(card: &Card, id: BookId) -> PlaceRead {
    card.session(|root| read_place(root, id))
}

/// Where the loaded book's position file lives, kept past the session.
struct PositionFile {
    key: String,
    root: proto::library_path::BookRoot,
    locator: String,
}

impl PositionFile {
    fn of(device: &Device) -> Self {
        let loaded = device
            .store
            .loaded_book_snapshot()
            .expect("the book is loaded");
        Self {
            key: proto::cache::cache_key_from(loaded.identity.0)
                .as_str()
                .to_string(),
            root: loaded.root,
            locator: loaded.path.to_string(),
        }
    }

    /// The page it holds: the place an open falls back to, which a held save
    /// must leave alone as it does the anchor.
    fn page(&self, card: &Card) -> Option<u32> {
        let owner = proto::cache::CacheOwner {
            key: &self.key,
            root: self.root,
            locator: &self.locator,
        };
        card.session(|root| read_position_file(root, &owner))
            .map(|(_, page)| page)
    }
}

/// The first book read deep into a later chapter and left for the second, so
/// every record holds the deep page, all in one session: a wake would restore
/// the book at its chapter's start, and leaving it writes that page. Then its
/// cache is cleared and it is picked again, which lands short of the place and
/// waits on the walk. Returns the device, the deep page, and the place.
fn waiting_in_one_session(card: &Card) -> (Device, u32, PositionFile, BookId) {
    let mut device = Device::wake(card);
    open(&mut device, FIRST);
    let pages = device.app.sd_page_count;
    device.turn(pages * 3 / 4);
    let deep = device.app.page;
    let position = PositionFile::of(&device);
    let id = copy_id(&device);
    open(&mut device, SECOND);
    assert_eq!(position.page(card), Some(deep), "the switch saved the page");

    to_home(&mut device);
    clear_first_books_cache(&mut device);
    device.open_library();
    if device.app.library_depth == 0 {
        device.choose("Shelf");
    }
    device.point_at(FIRST);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert!(device.task.pending_place.is_some(), "{:?}", device.log);
    assert_ne!(device.app.page, deep);
    (device, deep, position, id)
}

/// Same-session TouchFirst returns retain the hold even if the background
/// walk has finished while the reader was away. Test both immediate sleep
/// (which flushes the landing page) and continued deferred resolution.
#[cfg(feature = "touch-ui")]
#[test]
fn touch_first_exact_returns_keep_and_resume_the_pending_place() {
    use app_core::{touch::UiAction, UiInputModel};

    for view in [AppView::Library, AppView::Settings] {
        for sleep_at_landing in [true, false] {
            let card = shelf();
            let (mut device, deep, position, id) = waiting_in_one_session(&card);
            let PlaceRead::Found(place) = stored_place(&card, id) else {
                panic!("the place is on the card");
            };
            let landed = device.app.page;
            device.app.input_model = UiInputModel::TouchFirst;
            device.touch_only(UiAction::OpenView(view));
            device.run_queued();
            assert_eq!(device.app.view, view);
            // Exercise the paused case as well as the immediate return:
            // let the walk finish with no Reading frame to move.
            if !sleep_at_landing {
                device.settle();
                assert!(device.task.pending_place.is_some());
            }
            while device.app.view == AppView::Library && device.app.library_depth > 0 {
                let previous_depth = device.app.library_depth;
                device.touch_only(UiAction::Back);
                device.run_queued();
                assert!(
                    device.app.library_depth < previous_depth,
                    "Back must ascend a library folder"
                );
            }
            device.touch_only(UiAction::Back);
            device.run_queued();
            assert_eq!(device.app.view, AppView::Reading);
            assert_eq!(device.app.page, landed, "{:?}", device.log);
            assert!(
                device.task.pending_place.is_some(),
                "the return kept the hold"
            );

            if !sleep_at_landing {
                device.settle();
                assert_eq!(device.app.page, deep, "{:?}", device.log);
            }
            device.sleep();
            let PlaceRead::Found(after) = stored_place(&card, id) else {
                panic!("the place is gone");
            };
            assert_eq!(after.anchor, place.anchor);
            assert_eq!(position.page(&card), Some(deep));
        }
    }
}

/// A coalesced settings save at the provisional page cannot become a
/// chosen place when the app acknowledges the resolved page.
#[test]
fn a_coalesced_provisional_save_cannot_replace_the_resolved_place() {
    let card = shelf();
    let (mut device, deep, position, id) = waiting_in_one_session(&card);
    let PlaceRead::Found(place) = stored_place(&card, id) else {
        panic!("the saved place must exist");
    };
    let provisional = device.app.persisted();
    assert_ne!(provisional.screen, deep);

    // Model a save coalesced while its hold was live. Force the next
    // StoreProgress to be due so the held branch must exercise the write path.
    device.task.pending_progress = Some(storage::task::record_for_persisted(
        &device.store,
        provisional,
    ));
    device.task.last_progress_write = None;
    assert_eq!(
        device.task.pending_progress.map(|record| record.screen),
        Some(provisional.screen)
    );

    // The background reply moves the app, and the save at that page must
    // classify the older record before PlaceHold::saved forgets the left page.
    device.settle();
    assert_eq!(device.app.page, deep);
    device.sleep();
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the saved place must survive");
    };
    assert_eq!(after.anchor, place.anchor);
    assert_eq!(position.page(&card), Some(deep));
}

/// Waiting on the walk, the reader picks the other book. The close-out is at
/// the landing page, so it may write neither the place nor the position there.
#[test]
fn switching_while_the_place_waits_keeps_both_records() {
    let card = shelf();
    let (mut device, deep, position, id) = waiting_in_one_session(&card);
    let PlaceRead::Found(place) = stored_place(&card, id) else {
        panic!("the place is on the card");
    };

    open(&mut device, SECOND);
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the place is gone");
    };
    assert_eq!(after.anchor, place.anchor, "the anchor kept the place");
    assert_eq!(
        position.page(&card),
        Some(deep),
        "the position kept the page"
    );
}

/// Waiting on the walk, the reader changes a setting, then the device sleeps.
/// Both saves are at the landing page, so they may write neither per-book
/// record there. The setting still lands.
#[test]
fn a_settings_save_while_the_place_waits_keeps_both_records() {
    let card = shelf();
    let (mut device, deep, position, id) = waiting_in_one_session(&card);
    let PlaceRead::Found(place) = stored_place(&card, id) else {
        panic!("the place is on the card");
    };

    device.app.refresh_policy = RefreshPolicy::FastOnly;
    let saved = device.app.persisted();
    device.send(StorageCommand::StoreProgress {
        state: saved,
        catalog_epoch: None,
    });
    device.run_queued();
    device.sleep();
    let mirror = card.session(read_state_file).expect("a saved state");
    assert_eq!(
        mirror.refresh_policy, saved.refresh_policy,
        "the setting landed"
    );
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the place is gone");
    };
    assert_eq!(after.anchor, place.anchor, "the anchor kept the place");
    assert_eq!(
        position.page(&card),
        Some(deep),
        "the position kept the page"
    );
}

/// The walk the place waits on ends without finishing, here on a refused
/// read. The wait ends, but the reader is still on the landing page, so the
/// hold has to outlast it or switching books writes that page over the place.
/// Each refusal point gets a fresh copy of one card, read deep once.
#[test]
fn a_walk_that_ends_early_keeps_the_place_it_was_reaching_for() {
    let read = shelf();
    read_deep_and_sleep(&read);
    let mut exercised = false;
    for refusal in 0..400 {
        let card = read.duplicate();
        let mut device = Device::wake(&card);
        clear_first_books_cache(&mut device);
        device.open_library();
        if device.app.library_depth == 0 {
            device.choose("Shelf");
        }
        device.point_at(FIRST);
        device.press_only(Button::Confirm);
        device.run_queued();
        assert!(device.task.pending_place.is_some(), "refusal {refusal}");
        let id = copy_id(&device);
        let PlaceRead::Found(place) = stored_place(&card, id) else {
            panic!("refusal {refusal}: the place is on the card");
        };

        card.disk.refuse_read_in(Some(refusal));
        device.step_background();
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        if !fired {
            break;
        }
        let ended_early =
            device.task.background_build.is_none() && device.store.book_index_is_partial();
        if !ended_early {
            continue;
        }
        exercised = true;

        open(&mut device, SECOND);
        let PlaceRead::Found(after) = stored_place(&card, id) else {
            panic!("refusal {refusal}: the place is gone");
        };
        assert_eq!(
            after.anchor, place.anchor,
            "refusal {refusal}: the switch kept the place the reader left"
        );
    }
    assert!(exercised, "some refused read ended the walk early");
}

/// The first book read deep at the default text size and put to sleep.
/// Returns the page, the copy, and the place the card holds for it.
fn deep_place_at_default_size(card: &Card) -> (u32, BookId, ContentAnchor) {
    let mut device = Device::wake(card);
    open(&mut device, FIRST);
    let pages = device.app.sd_page_count;
    device.turn(pages * 3 / 4);
    let deep = device.app.page;
    let id = copy_id(&device);
    device.sleep();
    let PlaceRead::Found(place) = stored_place(card, id) else {
        panic!("the sleep saved the place");
    };
    (deep, id, place.anchor)
}

/// The reader is on the page a restore under a larger text size put them on.
/// That page starts before the place, so saving it would move the place back.
/// A settings save and the sleep's flush both land on it, and the place has to
/// survive them: back at the old size, the book opens on the page they left.
fn saves_on_the_restored_page_keep_the_place(
    mut device: Device,
    card: &Card,
    deep: u32,
    id: BookId,
    anchor: ContentAnchor,
) {
    let starts_at = device
        .store
        .anchor_for_global_page(device.app.page)
        .expect("the restored page is resident");
    assert!(
        starts_at < anchor,
        "the restored page starts before the place, or this proves nothing: {starts_at:?} {anchor:?}"
    );

    let saved = device.app.persisted();
    device.send(StorageCommand::StoreProgress {
        state: saved,
        catalog_epoch: None,
    });
    device.run_queued();
    device.sleep();
    let PlaceRead::Found(after) = stored_place(card, id) else {
        panic!("the place is gone");
    };
    assert_eq!(after.anchor, anchor, "the saves kept the place");

    let mut device = Device::wake(card);
    device.app.font_size = FontSize::Medium;
    open(&mut device, FIRST);
    device.settle();
    assert_eq!(device.app.page, deep, "{:?}", device.log);
}

/// A larger text size, and the open resolves the place straight away.
#[test]
fn a_restore_under_a_new_text_size_keeps_the_exact_place() {
    let card = shelf();
    let (deep, id, anchor) = deep_place_at_default_size(&card);
    let mut device = Device::wake(&card);
    device.app.font_size = FontSize::Large;
    open(&mut device, FIRST);
    device.settle();
    saves_on_the_restored_page_keep_the_place(device, &card, deep, id, anchor);
}

/// A larger text size and no cache, so the open lands short of the place and
/// the walk carries the reader there.
#[test]
fn a_place_the_walk_reaches_under_a_new_text_size_keeps_the_exact_place() {
    let card = shelf();
    let (deep, id, anchor) = deep_place_at_default_size(&card);
    let mut device = Device::wake(&card);
    device.app.font_size = FontSize::Large;
    clear_first_books_cache(&mut device);
    device.open_library();
    if device.app.library_depth == 0 {
        device.choose("Shelf");
    }
    device.point_at(FIRST);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert!(
        device.task.pending_place.is_some(),
        "the open is waiting on the walk for the place: {:?}",
        device.log
    );
    let landed = device.app.page;
    device.settle();
    assert_ne!(device.app.page, landed, "the walk reached the place");
    saves_on_the_restored_page_keep_the_place(device, &card, deep, id, anchor);
}

/// The walk carries the reader to the place under a larger text size, and the
/// app has not yet taken the move when the sleep comes. Returns the device
/// standing on the provisional landing, with the move still on the channel.
fn a_walk_resolves_the_app_has_not_seen(card: &Card) -> (Device, BookId, ContentAnchor) {
    let (_, id, anchor) = deep_place_at_default_size(card);
    let mut device = Device::wake(card);
    device.app.font_size = FontSize::Large;
    clear_first_books_cache(&mut device);
    device.open_library();
    if device.app.library_depth == 0 {
        device.choose("Shelf");
    }
    device.point_at(FIRST);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert!(
        device.task.pending_place.is_some(),
        "the open is waiting on the walk for the place: {:?}",
        device.log
    );
    let landed = device.app.page;
    // A settings save at the landing, twice: the first is written, and the
    // second, inside the write interval, waits in the coalescer.
    for _ in 0..2 {
        device.send(StorageCommand::StoreProgress {
            state: device.app.persisted(),
            catalog_epoch: None,
        });
        device.run_queued();
    }
    assert!(
        device.task.pending_progress.is_some(),
        "a save at the landing is waiting to be written"
    );
    let mut moved = false;
    for _ in 0..10_000 {
        if !device.task.background_owed(&device.store, device.frame()) {
            break;
        }
        device.step_background_unseen();
        moved = device.host.events.iter().any(|event| {
            matches!(
                event,
                app_core::LibraryEvent::Loaded { position: Some(page), .. } if *page != landed
            )
        });
        if moved {
            break;
        }
    }
    assert!(
        moved,
        "the walk reached the place: {:?}",
        device.host.events
    );
    assert_eq!(
        device.app.page, landed,
        "and the app has not taken the move"
    );
    (device, id, anchor)
}

/// A save at the landing was coalesced before the walk resolved, and the
/// sleep's flush writes it. The reader never chose that page.
#[test]
fn a_landing_save_flushed_before_the_app_takes_the_walks_move_keeps_the_place() {
    let card = shelf();
    let (device, id, anchor) = a_walk_resolves_the_app_has_not_seen(&card);
    device.sleep();
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the place is gone");
    };
    assert_eq!(after.anchor, anchor, "the flush kept the place");
}

/// A save at the landing was already on its way to the storage task when the
/// walk resolved, and the sleep drains it before the flush.
#[test]
fn a_landing_save_in_flight_when_the_walk_moves_the_reader_keeps_the_place() {
    let card = shelf();
    let (mut device, id, anchor) = a_walk_resolves_the_app_has_not_seen(&card);
    device.send(StorageCommand::StoreProgress {
        state: device.app.persisted(),
        catalog_epoch: None,
    });
    device.sleep();
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the place is gone");
    };
    assert_eq!(after.anchor, anchor, "the drained save kept the place");
}

/// Waiting on the walk, the reader tries a chapter it has not reached either,
/// and the card refuses the landing page they are on. The jump is refused,
/// which leaves them where the restore put them, so its hold has to stay:
/// once the card recovers, the landing's save would otherwise write over the
/// place.
#[test]
fn a_refused_jump_while_the_place_waits_keeps_it() {
    let card = shelf();
    let deep = read_deep_and_sleep(&card);

    let mut device = Device::wake(&card);
    clear_first_books_cache(&mut device);
    device.open_library();
    if device.app.library_depth == 0 {
        device.choose("Shelf");
    }
    device.point_at(FIRST);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert!(device.task.pending_place.is_some(), "the place waits");
    let landed = device.app.page;
    // A settings save at the landing, twice: the first is written, and the
    // second, inside the write interval, waits in the coalescer.
    for _ in 0..2 {
        device.send(StorageCommand::StoreProgress {
            state: device.app.persisted(),
            catalog_epoch: None,
        });
        device.run_queued();
    }
    assert_ne!(landed, deep);
    assert_eq!(
        device.task.pending_progress.map(|record| record.screen),
        Some(landed),
        "the landing's save is in the coalescer"
    );

    // Portrait: the first press shows the key sheet, the second acts on it.
    device.press_only(Button::Confirm);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Chapters);
    for _ in 0..5 {
        device.press_only(Button::Next);
    }
    card.disk.refuse_next_writes(u32::MAX);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.page, landed, "the jump was refused");
    assert!(device.task.pending_place.is_some(), "the hold survived");
    card.disk.refuse_next_writes(0);
    device.sleep();

    let mut device = Device::wake(&card);
    open(&mut device, FIRST);
    device.settle();
    assert_eq!(device.app.page, deep, "{:?}", device.log);
}

/// Moving the copy during a deferred restore retires its old pagination,
/// but the provisional landing is still not a choice to replace its place.
#[test]
fn a_moved_copy_keeps_its_saved_place_hold() {
    let card = shelf();
    let (mut device, deep, _, id) = waiting_in_one_session(&card);
    let PlaceRead::Found(before) = stored_place(&card, id) else {
        panic!("the saved place must exist");
    };
    let book_id = device.app.book_id;
    let old_identity = device.store.persisted_identity(book_id);
    let provisional = device.app.persisted();
    assert_ne!(provisional.screen, deep);

    card.rename("BOOKS/Shelf/Alpha.epub", "BOOKS/Shelf/Zeta.epub");
    device.send(StorageCommand::RefreshCatalog);
    device.run_queued();
    assert_ne!(device.store.persisted_identity(book_id), old_identity);
    assert_eq!(copy_id(&device), id);
    assert!(device.store.loaded_reader_row(book_id).is_some());
    // The next due slice used to drop the hold on its stale identity.
    device.step_background();
    let record = storage::task::record_for_persisted(&device.store, provisional);
    assert!(!storage::task::place_may_be_replaced(
        &mut device.task.pending_place,
        &record,
    ));
    device.task.pending_progress = Some(record);
    device.sleep();
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the saved place must survive the move");
    };
    assert_eq!(after.anchor, before.anchor);
}

/// Every book's cache files deleted behind the device's back.
fn clear_all_books_caches(card: &Card) {
    for key in card.list("READER/CACHE2") {
        let dir = format!("READER/CACHE2/{key}");
        for name in card.list(&dir) {
            if name == "SECTIONS" {
                let sections = format!("{dir}/SECTIONS");
                for sec in card.list(&sections) {
                    card.delete(&format!("{sections}/{sec}"));
                }
            } else if name == "BOOK.BIN" || name == "CONT.BIN" || name == "TOC.BIN" {
                card.delete(&format!("{dir}/{name}"));
            }
        }
    }
}

/// [`waiting_in_one_session`], then a catalog refresh that finds a new book
/// while the card refuses one read.
struct RefusedRefresh {
    card: Card,
    device: Device,
    deep: u32,
    landed: u32,
    position: PositionFile,
    id: BookId,
    /// The place and page on the card before the refresh.
    saved: ContentAnchor,
    saved_page: Option<u32>,
    book_id: u32,
    old_row: usize,
    epoch_before: u32,
    fired: bool,
}

impl RefusedRefresh {
    const PROBES: u32 = 200;

    fn at(probe: u32, prepare: fn(&Card)) -> Self {
        let card = shelf();
        let (mut device, deep, position, id) = waiting_in_one_session(&card);
        let PlaceRead::Found(before) = stored_place(&card, id) else {
            panic!("the saved place must exist");
        };
        let saved_page = position.page(&card);
        let book_id = device.app.book_id;
        let old_row = device.store.loaded_index.expect("loaded book row");
        let epoch_before = device.store.catalog_epoch();
        let landed = device.app.page;
        assert_ne!(landed, deep);

        prepare(&card);
        card.put("BOOKS/A.epub", &epub("A", 2, 3));
        device.log.clear();
        card.disk.refuse_read_in(Some(probe));
        device.send(StorageCommand::RefreshCatalog);
        device.run_queued();
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        Self {
            card,
            device,
            deep,
            landed,
            position,
            id,
            saved: before.anchor,
            saved_page,
            book_id,
            old_row,
            epoch_before,
            fired,
        }
    }

    /// The scan finished and renumbered the shelf.
    fn scanned(&self) -> bool {
        self.device.store.status == reader_cache::store::LibraryScanStatus::Ready
            && self.device.store.catalog_count_u16() == 3
            && self.device.store.catalog_epoch() > self.epoch_before
    }

    /// The scan finished, but the refusal left the open book without a row.
    fn unbound(&self) -> bool {
        self.scanned() && self.device.store.loaded_reader_row(self.book_id).is_none()
    }

    /// The reads worth refusing: those from the end of the scan on.
    fn probes(prepare: fn(&Card)) -> std::ops::Range<u32> {
        first_probe(Self::PROBES, |probe| Self::at(probe, prepare).scanned())..Self::PROBES
    }
}

/// If a post-scan catalog lookup suffers a transient read failure after the
/// catalog renumbered the book, a subsequent Chapters retry rebinds the loaded
/// row; returning from Chapters must rebind `pending_place.index` too instead
/// of dropping the hold and overwriting the saved position.
#[test]
fn transient_post_scan_read_failure_keeps_saved_place_hold_after_chapters_return() {
    let mut exercised = false;
    for probe in RefusedRefresh::probes(|_| {}) {
        let refresh = RefusedRefresh::at(probe, |_| {});
        if !refresh.fired {
            break;
        }
        if !refresh.unbound() {
            continue;
        }
        let RefusedRefresh {
            card,
            mut device,
            deep,
            landed,
            position,
            id,
            saved,
            book_id,
            old_row,
            ..
        } = refresh;

        // Portrait: first Confirm opens the key sheet, second enters Chapters.
        device.press_only(Button::Confirm);
        device.press_only(Button::Confirm);
        device.run_queued();
        assert_eq!(device.app.view, AppView::Chapters, "probe {probe}");
        let Some(new_row) = device.store.loaded_reader_row(book_id) else {
            continue;
        };
        assert_ne!(
            new_row, old_row,
            "probe {probe}: catalog refresh must have shifted Alpha.epub to a new row"
        );
        assert!(
            device.task.pending_place.is_some(),
            "probe {probe}: hold must survive transient post-scan read failure"
        );

        // Backing out returns to Reading cleanly (not unreadable) on the rebound row.
        device.press_only(Button::Back);
        device.run_queued();
        assert_eq!(device.app.view, AppView::Reading, "probe {probe}");
        assert!(!device.app.book_unreadable(), "probe {probe}");
        assert_eq!(
            device.store.reader_status(),
            reader_cache::store::BookLoadStatus::Ready,
            "probe {probe}"
        );
        assert_eq!(
            device.store.loaded_reader_row(book_id),
            Some(new_row),
            "probe {probe}"
        );
        assert_eq!(device.app.page, landed, "probe {probe}");
        assert!(
            device.task.pending_place.is_some(),
            "probe {probe}: returning from Chapters must preserve the hold"
        );

        exercised = true;
        // Switching books must run departing close-out without overwriting the saved anchor or position.
        open(&mut device, SECOND);
        let PlaceRead::Found(after) = stored_place(&card, id) else {
            panic!("probe {probe}: saved place vanished");
        };
        assert_eq!(after.anchor, saved, "probe {probe}");
        assert_eq!(position.page(&card), Some(deep), "probe {probe}");
        break;
    }
    assert!(
        exercised,
        "expected a probe that fails post-scan reader rebinding, rebinds via Chapters, and returns readable"
    );
}

/// A card read refused while a catalog refresh rebinds the open book is not
/// evidence that the book left its row. The wait for the place must stay
/// live, with no mismatch reply, and reach the place once a later slice can
/// read the catalog again.
#[test]
fn refused_post_scan_rebind_still_reaches_the_place() {
    let mut exercised = false;
    for probe in RefusedRefresh::probes(|_| {}) {
        let refresh = RefusedRefresh::at(probe, |_| {});
        if !refresh.fired {
            break;
        }
        // Only the probe whose refusal lands on the rebind itself.
        if !refresh.unbound() {
            continue;
        }
        let RefusedRefresh {
            mut device,
            deep,
            book_id,
            ..
        } = refresh;
        exercised = true;
        assert!(
            !device.log.iter().any(|event| matches!(
                event,
                app_core::LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    ..
                }
            )),
            "probe {probe}: a refused read is not a mismatch: {:?}",
            device.log
        );

        device.settle();
        assert_eq!(device.app.view, AppView::Reading, "probe {probe}");
        assert_eq!(device.app.book_id, book_id, "probe {probe}");
        assert!(!device.app.book_unreadable(), "probe {probe}");
        assert!(
            device.store.loaded_reader_row(book_id).is_some(),
            "probe {probe}: a later slice rebinds the book"
        );
        assert_eq!(device.app.page, deep, "probe {probe}: {:?}", device.log);
        break;
    }
    assert!(
        exercised,
        "expected a probe that refuses the post-scan rebind"
    );
}

/// A card that keeps refusing the deferred rebind ends the wait as an
/// unreadable book, not a missing one, and the saved place survives.
#[test]
fn a_card_that_keeps_refusing_the_rebind_reports_unreadable_and_keeps_the_place() {
    let mut exercised = false;
    for probe in RefusedRefresh::probes(|_| {}) {
        let refresh = RefusedRefresh::at(probe, |_| {});
        if !refresh.fired {
            break;
        }
        if !refresh.unbound() {
            continue;
        }
        let RefusedRefresh {
            card,
            mut device,
            position,
            id,
            saved,
            saved_page,
            book_id,
            ..
        } = refresh;
        exercised = true;

        // Slices one at a time: with the catalog refused, other background
        // jobs retry too, and only the firmware's backoff paces them.
        let unreadable = |log: &[app_core::LibraryEvent]| {
            log.iter().any(|event| {
                matches!(
                    event,
                    app_core::LibraryEvent::BookOpenUnreadable { book_id: id, .. } if *id == book_id
                )
            })
        };
        card.disk
            .refuse_reads_with_magic(Some(*proto::catalog::CATALOG_MAGIC));
        for _ in 0..200 {
            if unreadable(&device.log) {
                break;
            }
            device.step_background();
        }
        card.disk.refuse_reads_with_magic(None);
        assert!(unreadable(&device.log), "probe {probe}: {:?}", device.log);
        assert!(
            !device.log.iter().any(|event| matches!(
                event,
                app_core::LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    ..
                }
            )),
            "probe {probe}: {:?}",
            device.log
        );
        assert!(device.app.book_unreadable(), "probe {probe}");
        assert!(device.task.pending_place.is_some(), "probe {probe}");

        device.sleep();
        let PlaceRead::Found(after) = stored_place(&card, id) else {
            panic!("probe {probe}: the saved place vanished");
        };
        assert_eq!(after.anchor, saved, "probe {probe}");
        assert_eq!(position.page(&card), saved_page, "probe {probe}");
        break;
    }
    assert!(
        exercised,
        "expected a probe that refuses the post-scan rebind"
    );
}

#[test]
fn reading_reload_fallback_keeps_pending_place_hold() {
    let card = shelf();
    let (mut device, deep, _position, id) = waiting_in_one_session(&card);
    let PlaceRead::Found(before) = stored_place(&card, id) else {
        panic!("the saved place must exist");
    };
    assert!(device.task.pending_place.is_some());
    assert_ne!(device.app.page, deep);

    // Clear the book's cache files without moving it so RefreshCatalog fails
    // section restoration and arms `reading_reload_owed` while keeping the hold.
    for key in card.list("READER/CACHE2") {
        let dir = format!("READER/CACHE2/{key}");
        for name in card.list(&dir) {
            if name == "SECTIONS" {
                let sections = format!("{dir}/SECTIONS");
                for sec in card.list(&sections) {
                    card.delete(&format!("{sections}/{sec}"));
                }
            } else if name == "BOOK.BIN" || name == "CONT.BIN" || name == "TOC.BIN" {
                card.delete(&format!("{dir}/{name}"));
            }
        }
    }
    device.send(StorageCommand::RefreshCatalog);
    device.run_queued();
    assert_eq!(device.store.page_count(), 0);
    assert!(device.task.pending_place.is_some());

    // Run the reload slice with a requested page beyond rebuilt coverage.
    let mut out_of_range = device.app.render_request(app_core::RenderKind::Page);
    out_of_range.page = 200;
    assert!(device
        .task
        .background_owed(&device.store, Some(out_of_range)));
    device.host.events.clear();
    device.task.background_step(
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        Some(out_of_range),
    );
    let fallback = device
        .host
        .events
        .iter()
        .find_map(|event| match *event {
            app_core::LibraryEvent::Loaded {
                position: Some(pos),
                text_replaced: true,
                ..
            } => Some(pos),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "expected Loaded fallback after out-of-range reload, got {:?}",
                device.host.events
            )
        });

    let mut fallback_persisted = device.app.persisted();
    fallback_persisted.screen = fallback;
    let fallback_record = storage::task::record_for_persisted(&device.store, fallback_persisted);
    assert!(
        !storage::task::place_may_be_replaced(&mut device.task.pending_place, &fallback_record),
        "fallback landing {fallback} must remain protected by PlaceHold::settled_on"
    );

    device.send(StorageCommand::StoreProgress {
        state: fallback_persisted,
        catalog_epoch: Some(device.app.catalog_epoch),
    });
    device.run_queued();
    device.sleep();
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the saved place must survive fallback reload and sleep");
    };
    assert_eq!(after.anchor, before.anchor);
}

#[test]
fn reading_reload_fallback_without_existing_hold_protects_saved_place() {
    let card = shelf();
    let mut device = Device::wake(&card);
    open(&mut device, FIRST);
    device.settle();
    device.turn(5);
    let saved_page = device.app.page;
    assert_eq!(saved_page, 5);
    let id = copy_id(&device);
    assert!(
        device
            .task
            .flush_pending_progress(&mut device.card, &mut device.store),
        "flushing coalesced progress must persist page 5"
    );
    assert_eq!(device.app.page, saved_page);
    assert!(device.task.pending_place.is_none());
    let PlaceRead::Found(before) = stored_place(&card, id) else {
        panic!("the saved place must exist before cache removal");
    };

    for key in card.list("READER/CACHE2") {
        let dir = format!("READER/CACHE2/{key}");
        for name in card.list(&dir) {
            if name == "SECTIONS" {
                let sections = format!("{dir}/SECTIONS");
                for sec in card.list(&sections) {
                    card.delete(&format!("{sections}/{sec}"));
                }
            } else if name == "BOOK.BIN" || name == "CONT.BIN" || name == "TOC.BIN" {
                card.delete(&format!("{dir}/{name}"));
            }
        }
    }
    device.send(StorageCommand::RefreshCatalog);
    device.run_queued();
    assert_eq!(device.store.page_count(), 0);
    assert!(device.task.pending_place.is_none());

    let mut out_of_range = device.app.render_request(app_core::RenderKind::Page);
    out_of_range.page = 200;
    assert!(device
        .task
        .background_owed(&device.store, Some(out_of_range)));
    device.host.events.clear();
    device.task.background_step(
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        Some(out_of_range),
    );
    let fallback = device
        .host
        .events
        .iter()
        .find_map(|event| match *event {
            app_core::LibraryEvent::Loaded {
                position: Some(pos),
                text_replaced: true,
                ..
            } => Some(pos),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!(
                "expected Loaded fallback after out-of-range reload, got {:?}",
                device.host.events
            )
        });
    assert!(
        device.task.pending_place.is_some(),
        "reload fallback without an existing hold must install a fallback hold"
    );

    // A save naming the pre-fold page the app still shows must remain held
    // instead of retiring the fallback hold before Loaded is folded.
    let mut pre_fold_persisted = device.app.persisted();
    pre_fold_persisted.screen = out_of_range.page;
    let pre_fold_record = storage::task::record_for_persisted(&device.store, pre_fold_persisted);
    assert!(
        !storage::task::place_may_be_replaced(&mut device.task.pending_place, &pre_fold_record),
        "pre-fold save at {} must remain held against fallback {fallback}",
        out_of_range.page
    );
    assert!(device.task.pending_place.is_some());
    device.send(StorageCommand::StoreProgress {
        state: pre_fold_persisted,
        catalog_epoch: Some(device.app.catalog_epoch),
    });
    device.run_queued();
    assert!(
        device.task.pending_place.is_some(),
        "pre-fold StoreProgress must not retire the fallback hold"
    );

    let mut fallback_persisted = device.app.persisted();
    fallback_persisted.screen = fallback;
    let fallback_record = storage::task::record_for_persisted(&device.store, fallback_persisted);
    assert!(
        !storage::task::place_may_be_replaced(&mut device.task.pending_place, &fallback_record),
        "fallback landing {fallback} must remain protected against saves"
    );

    device.send(StorageCommand::StoreProgress {
        state: fallback_persisted,
        catalog_epoch: Some(device.app.catalog_epoch),
    });
    device.run_queued();
    assert_eq!(device.power_pressed(), None, "the sleep proceeded");
    let PlaceRead::Found(after) = stored_place(&card, id) else {
        panic!("the saved place must survive fallback reload and sleep");
    };
    assert_eq!(after.anchor, before.anchor);

    let away = if fallback > 0 { fallback - 1 } else { 1 };
    assert_ne!(away, fallback);
    let mut away_persisted = device.app.persisted();
    away_persisted.screen = away;
    let away_record = storage::task::record_for_persisted(&device.store, away_persisted);
    assert!(
        storage::task::place_may_be_replaced(&mut device.task.pending_place, &away_record),
        "explicit navigation off fallback {fallback} to {away} must retire the fallback hold"
    );
    assert!(device.task.pending_place.is_none());
}

#[test]
fn reading_reload_fallback_keeps_active_place_restore_live() {
    let card = shelf();
    let (mut device, deep, _position, _id) = waiting_in_one_session(&card);
    assert!(device.task.pending_place.is_some());
    assert_ne!(device.app.page, deep);

    for key in card.list("READER/CACHE2") {
        let dir = format!("READER/CACHE2/{key}");
        for name in card.list(&dir) {
            if name == "SECTIONS" {
                let sections = format!("{dir}/SECTIONS");
                for sec in card.list(&sections) {
                    card.delete(&format!("{sections}/{sec}"));
                }
            } else if name == "BOOK.BIN" || name == "CONT.BIN" || name == "TOC.BIN" {
                card.delete(&format!("{dir}/{name}"));
            }
        }
    }
    device.send(StorageCommand::RefreshCatalog);
    device.run_queued();
    assert_eq!(device.store.page_count(), 0);
    assert!(device.task.pending_place.is_some());

    let mut out_of_range = device.app.render_request(app_core::RenderKind::Page);
    out_of_range.page = 200;
    assert!(device
        .task
        .background_owed(&device.store, Some(out_of_range)));
    device.host.events.clear();
    device.task.background_step(
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        Some(out_of_range),
    );
    assert!(
        device.host.events.iter().any(|event| matches!(
            event,
            app_core::LibraryEvent::Loaded {
                position: Some(_),
                text_replaced: true,
                ..
            }
        )),
        "expected Loaded fallback after out-of-range reload, got {:?}",
        device.host.events
    );
    device.settle();
    assert_eq!(
        device.app.page, deep,
        "unfinished saved-place restore must complete once pagination reaches deep: {:?}",
        device.log
    );
}

#[test]
fn refused_post_scan_lookup_and_empty_arena_keeps_pending_place_retry_budget() {
    let mut exercised = false;
    for probe in RefusedRefresh::probes(clear_all_books_caches) {
        let refresh = RefusedRefresh::at(probe, clear_all_books_caches);
        if !refresh.fired {
            break;
        }
        if !refresh.unbound() || refresh.device.store.page_count() != 0 {
            continue;
        }
        let RefusedRefresh {
            card,
            mut device,
            deep,
            book_id,
            ..
        } = refresh;
        exercised = true;

        card.disk
            .refuse_reads_with_magic(Some(*proto::catalog::CATALOG_MAGIC));
        device.step_background();
        card.disk.refuse_reads_with_magic(None);
        assert!(
            !device.log.iter().any(|event| matches!(
                event,
                app_core::LibraryEvent::BookOpenUnreadable { book_id: id, .. } if *id == book_id
            )),
            "probe {probe}: single refusal must spend rebind retry budget, not report unreadable: {:?}",
            device.log
        );
        assert!(!device.app.book_unreadable(), "probe {probe}");

        device.settle();
        assert!(
            device.store.loaded_reader_row(book_id).is_some(),
            "probe {probe}: deferred rebind must succeed once card recovers"
        );
        assert!(device.store.page_count() > 0, "probe {probe}");
        assert!(!device.app.book_unreadable(), "probe {probe}");
        assert_eq!(device.app.page, deep, "probe {probe}: {:?}", device.log);
        break;
    }
    assert!(
        exercised,
        "expected a probe that leaves an empty arena and refuses the post-scan lookup"
    );
}
