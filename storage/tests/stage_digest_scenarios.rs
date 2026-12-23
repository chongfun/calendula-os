//! A page drawn ahead of its press is kept while the store's
//! `page_fingerprint` for it stays put. The digest lists its inputs by
//! hand, so these scenarios check the rule it stands for: a later store
//! with the same digest for the page draws the same frame.

mod support;

use std::cell::RefCell;

use app_core::{AppView, Button, RenderRequest};
use display::fb::Framebuffer;
use display::font::{FontSize, FontStyle, TypeSettings};
use proto::cache::{BlockRecord, PageRecord};
use reader_cache::store::ReaderStore;
use support::{epub, Card, Device};
use ui::reading::ReadingBlocks;

const BOOK: &str = "Long.epub";

/// The frame the display task draws for `request` from RAM.
fn frame_of(request: RenderRequest, store: &ReaderStore) -> Vec<u8> {
    let mut fb = Framebuffer::new();
    assert!(storage::views::render_sd_reading_while(
        &mut fb,
        request,
        store,
        || true
    ));
    fb.bytes().to_vec()
}

/// A page drawn ahead: its request, the digest it was drawn under, and the
/// frame.
struct Staged {
    request: RenderRequest,
    digest: u64,
    frame: Vec<u8>,
}

impl Staged {
    /// Draw `request` ahead, if staging would.
    fn draw(request: RenderRequest, store: &ReaderStore) -> Option<Staged> {
        storage::views::page_can_be_staged(request, store).then(|| Staged {
            request,
            digest: store.page_fingerprint(request.page),
            frame: frame_of(request, store),
        })
    }

    /// Whether the store still has this page's digest. When it does, the
    /// frame a press would draw now must be the staged one.
    fn holds(&self, store: &ReaderStore, after: &str) -> bool {
        let kept = store.page_fingerprint(self.request.page) == self.digest;
        if kept {
            assert!(
                frame_of(self.request, store) == self.frame,
                "page {} drew another frame under an unchanged digest after {after}",
                self.request.page
            );
        }
        kept
    }
}

/// The request for the page `ahead` pages after the one on the glass.
fn request_ahead(device: &Device, ahead: u32) -> RenderRequest {
    let shown = device.frame().expect("a frame is up");
    RenderRequest {
        page: shown.page + ahead,
        ..shown
    }
}

fn open(card: &Card) -> Device {
    let mut device = Device::wake(card);
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device
}

/// A long book opens on its first chapter while the rest builds in the
/// background. Every build step moves the whole-store digest. The next
/// page's own digest stays where it was, so the page drawn ahead is still
/// good when the press comes.
#[test]
fn building_later_chapters_keeps_the_page_drawn_ahead() {
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub("Long", 24, 5));
    let mut device = open(&card);
    assert!(device.store.book_index_is_partial(), "the walk is going");
    let staged =
        Staged::draw(request_ahead(&device, 1), &device.store).expect("the next page is resident");
    let (mut steps, mut kept) = (0, 0);
    let mut whole = device.store.fingerprint();
    while device.store.book_index_is_partial() {
        device.step_background();
        steps += 1;
        let now = device.store.fingerprint();
        assert_ne!(now, whole, "step {steps} changed the store");
        whole = now;
        if staged.holds(&device.store, "a build step") {
            kept += 1;
        }
        assert!(steps < 500, "the walk never finished");
    }
    assert!(steps >= 3, "the build took {steps} steps");
    assert_eq!(kept, steps, "no build step touched the next page");
}

/// A turn, a jump back, the contents list and another book each change
/// what the store holds. A page drawn ahead before any of them is either
/// given up or still the frame a press would draw.
#[test]
fn a_digest_that_holds_means_the_same_frame() {
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub("Long", 8, 5));
    card.put("BOOKS/Other.epub", &epub("Other", 3, 9));
    let mut device = open(&card);
    device.settle();
    let mut watched: Vec<Staged> = Vec::new();
    let mut given_up = 0;
    let mut check = |device: &Device, watched: &mut Vec<Staged>, after: &str| {
        watched.retain(|staged| {
            let kept = staged.holds(&device.store, after);
            given_up += u32::from(!kept);
            kept
        });
        for ahead in 0..3 {
            watched.extend(Staged::draw(request_ahead(device, ahead), &device.store));
        }
    };
    check(&device, &mut watched, "the open");
    assert!(!watched.is_empty(), "pages of the open book are resident");
    for turn in 0..30 {
        device.turn(1);
        check(&device, &mut watched, &format!("turn {turn}"));
    }
    // The contents list borrows the text buffer.
    device.press_only(Button::Confirm);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Chapters, "{:?}", device.log);
    check(&device, &mut watched, "the contents list");
    device.press(Button::Back);
    device.settle();
    check(&device, &mut watched, "leaving the contents list");
    // Another book takes the store.
    device.press(Button::Back);
    device.press(Button::Back);
    device.open_library();
    device.point_at("Other.epub");
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    check(&device, &mut watched, "another book");
    assert!(given_up > 0, "some of that moved a watched page");
}

/// The settings a reader can change under a page. Each is applied to the
/// store as the storage task applies it, and each must move the digest of
/// a page drawn ahead: the frame a press would draw is no longer that one.
#[test]
fn a_changed_setting_gives_up_the_page_drawn_ahead() {
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub("Long", 3, 5));
    type Change = (&'static str, fn(&mut ReaderStore));
    let changes: &[Change] = &[
        ("a larger type size", |store| {
            let settings = TypeSettings {
                size: FontSize::Large,
                ..store.type_settings()
            };
            store.set_layout(settings, store.portrait());
        }),
        ("the other orientation", |store| {
            store.set_layout(store.type_settings(), !store.portrait());
        }),
        ("images as placeholders", |store| {
            assert!(store.set_image_mode(1));
        }),
        ("a book with images", |store| {
            store.set_book_has_images(true);
        }),
        ("a font pack", |store| {
            store.set_custom_font(Some("Pack"), 7, &[]);
        }),
    ];
    for (what, change) in changes {
        let mut device = open(&card);
        device.settle();
        let staged = Staged::draw(request_ahead(&device, 1), &device.store)
            .expect("the next page is resident");
        change(&mut device.store);
        assert!(!staged.holds(&device.store, what), "{what}");
    }
}

/// The store, noting each block the page draw asks it for.
struct Watched<'a> {
    store: &'a ReaderStore,
    blocks: RefCell<Vec<usize>>,
    counted: RefCell<u32>,
}

impl Watched<'_> {
    fn saw(&self, index: usize) {
        self.blocks.borrow_mut().push(index);
    }
}

impl ReadingBlocks for Watched<'_> {
    fn block_count(&self) -> usize {
        *self.counted.borrow_mut() += 1;
        self.store.block_count()
    }
    fn block(&self, index: usize) -> Option<BlockRecord> {
        self.saw(index);
        self.store.block(index)
    }
    fn block_text(&self, index: usize) -> &str {
        self.saw(index);
        ReadingBlocks::block_text(self.store, index)
    }
    fn block_style(&self, index: usize) -> FontStyle {
        self.saw(index);
        self.store.block_style(index)
    }
    fn page_break_before(&self, index: usize) -> bool {
        self.saw(index);
        self.store.page_break_before(index)
    }
    fn paragraph_end(&self, index: usize) -> bool {
        self.saw(index);
        self.store.paragraph_end(index)
    }
    fn paragraph_start(&self, index: usize) -> bool {
        self.saw(index);
        self.store.paragraph_start(index)
    }
    fn type_settings(&self) -> TypeSettings {
        self.store.type_settings()
    }
    fn page_box(&self) -> ui::reading::PageBox {
        self.store.page_box()
    }
}

/// The digest hashes the blocks of the page's own record and whether the
/// block before it suppresses the opening indent (which
/// `block_first_line_indent` reads through `suppresses_following_indent`),
/// and no others. That is enough only while the body draw does not ask for
/// a block outside that range or for the block count.
#[test]
fn the_body_draw_reads_only_the_blocks_of_its_page() {
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub("Long", 3, 5));
    let mut device = open(&card);
    device.settle();
    for _ in 0..6 {
        let request = device.frame().expect("a frame is up");
        let store = &*device.store;
        let page: PageRecord =
            reader_cache::layout::ReaderPagePlan::new(store, request.page).page();
        let watched = Watched {
            store,
            blocks: RefCell::new(Vec::new()),
            counted: RefCell::new(0),
        };
        let mut fb = Framebuffer::new();
        fb.set_frame(ui::app_render::fb_frame(request.orientation));
        ui::reading::draw_reading_page_body(
            &mut fb,
            &watched,
            page,
            ui::reading::draw_image_placeholder,
        );
        let page_start = usize::from(page.first_block);
        let page_end = page_start + usize::from(page.block_count);
        let range = page_start.saturating_sub(1)..page_end;
        let blocks = watched.blocks.borrow();
        assert!(
            blocks.len() >= page_end - page_start,
            "the draw read the page"
        );
        for index in blocks.iter() {
            assert!(
                range.contains(index),
                "page {}: block {index} is outside {range:?}",
                request.page
            );
        }
        assert_eq!(*watched.counted.borrow(), 0, "the draw asked the count");
        device.turn(1);
    }
}
