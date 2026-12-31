//! The module opened as the page opens it, and held against the storage
//! crate's own test device over a card another FAT implementation formatted.

#[path = "../../../storage/tests/support/mod.rs"]
mod support;

use std::sync::{Mutex, MutexGuard};

use ::display::fb::Framebuffer;
use app_core::{AppView, Button, ReadingOverlay, UiInputModel};
use reader_cache::store::ReaderFault;
use support::{epub, zip};

use crate::device::{Device, Opening};
use crate::{canvas, RamCard};

/// The firmware's channels are statics, so one device runs at a time.
static ONE_DEVICE: Mutex<()> = Mutex::new(());

struct Bench {
    device: Device,
    now: f64,
    opening: Opening,
    _turn: MutexGuard<'static, ()>,
}

fn open_with(name: &str, bytes: &[u8], input_model: UiInputModel) -> Bench {
    let turn = ONE_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
    // What a device from an earlier test left behind.
    while fw_common::INPUT_EVENTS.try_receive().is_ok() {}
    while fw_common::DISPLAY_COMMANDS.try_receive().is_ok() {}
    while fw_common::DISPLAY_EVENTS.try_receive().is_ok() {}
    while fw_common::LIBRARY_EVENTS.try_receive().is_ok() {}
    while fw_common::STORAGE_COMMANDS.try_receive().is_ok() {}
    while fw_common::POWER_EVENTS.try_receive().is_ok() {}
    while fw_common::SYNC_COMMANDS.try_receive().is_ok() {}
    while fw_common::SYNC_EVENTS.try_receive().is_ok() {}
    fw_common::invalidate_touch_frame();
    fw_common::set_touch_contact_veto(false);

    let mut card = RamCard::blank();
    let book = card.create_book(name).expect("the card takes the name");
    for chunk in bytes.chunks(crate::FILE_BUFFER_BYTES) {
        card.append_book(&book, chunk).expect("the card has room");
    }
    let mut device = Device::switch_on(card, input_model, true);
    let mut opening = Opening::Working;
    while opening == Opening::Working {
        opening = device.open_step();
    }
    Bench {
        device,
        now: 0.0,
        opening,
        _turn: turn,
    }
}

fn open(bytes: &[u8]) -> Bench {
    open_with("A Book.epub", bytes, UiInputModel::BezelKeys)
}

impl Bench {
    /// Let `seconds` pass at a browser's frame rate.
    fn wait(&mut self, seconds: u32) {
        for _ in 0..seconds * 60 {
            self.now += 1000.0 / 60.0;
            self.device.tick(self.now);
        }
    }

    fn press(&mut self, button: Button) {
        self.device.key(button, self.now);
        self.wait(3);
    }

    fn view(&self) -> AppView {
        self.device.panel().shown.expect("a frame").view
    }

    fn page(&self) -> u32 {
        self.device.panel().shown.expect("a frame").page
    }

    fn frame(&self) -> Vec<u8> {
        self.device.panel().rgba.clone()
    }
}

/// The same book on the storage crate's test device, open at its first page.
fn host_device(bytes: &[u8]) -> support::Device {
    let card = support::Card::blank();
    card.put("BOOKS/A Book.epub", bytes);
    let mut device = support::Device::wake(&card);
    device.app.battery_percent = 87;
    device.open_library();
    device.choose("A Book.epub");
    assert_eq!(device.app.view, AppView::Reading);
    device
}

fn host_frame(device: &support::Device) -> Vec<u8> {
    let mut fb = Framebuffer::new();
    let request = device.frame().expect("a frame");
    storage::views::render_with_hit_map(
        &mut fb,
        request,
        &device.store,
        &mut ui::hit_map::HitMap::EMPTY.clone(),
    );
    let mut rgba = vec![0; ::display::WIDTH * ::display::HEIGHT * 4];
    canvas::blit(&fb, &mut rgba);
    rgba
}

#[test]
fn every_page_is_the_one_the_storage_task_makes_on_the_host() {
    let book = epub("The Same Pages", 5, 3);
    let mut host = host_device(&book);
    let mut web = open(&book);
    assert_eq!(web.opening, Opening::Open);
    // Long enough for the whole book to be laid out behind the first page.
    web.wait(20);

    let pages = host.app.sd_page_count;
    assert!(pages > 8, "the book has pages to compare: {pages}");
    for page in 0..pages {
        let shown = web.device.panel().shown.expect("a frame");
        assert_eq!((shown.page, shown.page_count), (page, pages));
        assert_eq!(host.app.page, page);
        assert!(web.frame() == host_frame(&host), "page {page} differs");
        host.turn(1);
        web.press(Button::PageNext);
    }
}

#[test]
fn a_file_cut_short_says_it_is_damaged() {
    let book = epub("Cut Short", 5, 4);
    let web = open(&book[..book.len() / 2]);
    assert_eq!(web.opening, Opening::Refused(ReaderFault::Damaged));
}

#[test]
fn a_file_that_is_not_an_epub_is_refused_and_the_reader_keeps_running() {
    let mut web = open(&b"%PDF-1.7 this is some other kind of file. ".repeat(400));
    assert_eq!(web.opening, Opening::Refused(ReaderFault::Damaged));
    web.wait(1);
    // Back opens the reading keys, and then goes Home.
    web.press(Button::Back);
    web.press(Button::Back);
    assert_eq!(web.view(), AppView::Home);
    drop(web);

    // The Library does not list an empty file, so there is nothing to refuse.
    let web = open(b"");
    assert_eq!(web.opening, Opening::GaveUp);
}

#[test]
fn a_book_sleeps_and_wakes_on_its_page() {
    let mut web = open(&epub("Sleeper", 4, 5));
    web.wait(20);
    web.press(Button::PageNext);
    web.press(Button::PageNext);
    let (page, frame) = (web.page(), web.frame());
    assert_eq!(page, 2);

    web.press(Button::Power);
    assert!(web.device.panel().asleep);
    assert!(web.frame() != frame);
    web.press(Button::PageNext);
    assert!(web.device.panel().asleep, "only Power wakes it");

    web.press(Button::Power);
    assert!(!web.device.panel().asleep);
    assert_eq!(web.page(), page);
    assert!(web.frame() == frame);
    web.press(Button::PageNext);
    assert_eq!(web.page(), page + 1);
}

#[test]
fn touches_turn_pages_and_open_the_reading_sheet() {
    let mut web = open_with("Touch.epub", &epub("Touch", 4, 6), UiInputModel::TouchFirst);
    assert_eq!(web.opening, Opening::Open);
    web.wait(20);
    let portrait = ::display::fb::FbFrame::Portrait;
    let at = |x: usize, y: usize| {
        app_core::touch::TouchPoint::new(
            (portrait.width() * x / 100) as u16,
            (portrait.height() * y / 100) as u16,
        )
    };
    let tap = |web: &mut Bench, x, y| {
        web.device.contact(Some(at(x, y)), web.now);
        web.now += 60.0;
        web.device.contact(None, web.now);
        web.wait(3);
    };
    tap(&mut web, 90, 50);
    assert_eq!(web.page(), 1);
    tap(&mut web, 10, 50);
    assert_eq!(web.page(), 0);
    tap(&mut web, 50, 50);
    let overlay = web.device.panel().shown.expect("a frame").reading_overlay;
    assert_ne!(overlay, ReadingOverlay::None);
    // Home puts the sheet away first.
    web.device.home_tap(web.now);
    web.wait(3);
    web.device.home_tap(web.now);
    web.wait(3);
    assert_eq!(web.view(), AppView::Home);
}

/// 213 x 300 greyscale.
const PLATE_PNG: &[u8] = include_bytes!("../../../fixtures/images/orientation-small.png");

/// A page with a picture and a few pages of text after it.
fn picture_book(png: &[u8]) -> Vec<u8> {
    let text: String = (0..40)
        .map(|n| {
            format!("<p>Paragraph {n} has words enough to fill a line or two of the page.</p>")
        })
        .collect();
    let chapter = format!(
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>One</title></head><body><p><img src="plate.png" alt="A plate"/></p>{text}</body></html>"#
    );
    zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#
                .to_vec(),
        ),
        (
            "book.opf",
            br#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">urn:test:plate</dc:identifier><dc:title>Plate</dc:title></metadata><manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/><item id="plate" href="plate.png" media-type="image/png"/></manifest><spine><itemref idref="ch1"/></spine></package>"#
                .to_vec(),
        ),
        ("ch1.xhtml", chapter.into_bytes()),
        ("plate.png", png.to_vec()),
    ])
}

/// `png` saying it is `side` pixels each way, with its header's checksum
/// made right, so that only the size is wrong with it.
fn claiming_size(png: &[u8], side: u32) -> Vec<u8> {
    let mut png = png.to_vec();
    png[16..20].copy_from_slice(&side.to_be_bytes());
    png[20..24].copy_from_slice(&side.to_be_bytes());
    let crc = png[12..29].iter().fold(!0u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    });
    png[29..33].copy_from_slice(&(!crc).to_be_bytes());
    png
}

#[test]
fn a_picture_is_drawn_and_one_past_the_size_limit_does_not_stop_the_book() {
    // Check the generated IHDR CRC independently before restoring the header bytes.
    // Independently computed with zlib.crc32 for PLATE_PNG's IHDR with 1x1 dimensions.
    let mut same = claiming_size(PLATE_PNG, 1);
    assert_eq!(&same[29..33], &0x3a7e_9b55u32.to_be_bytes());
    same[16..33].copy_from_slice(&PLATE_PNG[16..33]);
    assert!(same == PLATE_PNG);

    let drawn = {
        let mut web = open(&picture_book(PLATE_PNG));
        assert_eq!(web.opening, Opening::Open);
        web.wait(20);
        web.frame()
    };
    for side in [16_000, 60_000, u32::MAX] {
        let mut web = open(&picture_book(&claiming_size(PLATE_PNG, side)));
        assert_eq!(web.opening, Opening::Open, "{side}");
        web.wait(20);
        assert!(web.frame() != drawn, "{side}");
        web.press(Button::PageNext);
        assert_eq!(web.page(), 1, "{side}");
    }
}

#[test]
fn wireless_and_hotspot_both_fail_cleanly_instead_of_hanging() {
    let mut web = open(&epub("Wireless", 3, 3));
    web.wait(10);
    // Home -> Wireless.
    web.press(Button::Back);
    web.press(Button::Back);
    assert_eq!(web.view(), AppView::Home);
    web.press(Button::Previous);
    assert_eq!(web.view(), AppView::Wireless);

    // Start hotspot (Next) and confirm it settles to Error(RadioInit), not stuck starting.
    web.press(Button::Next);
    web.wait(1);
    let shown = web.device.panel().shown.expect("a frame");
    assert_eq!(shown.view, AppView::Wireless);
    assert_eq!(
        shown.sync_status,
        app_core::SyncStatus::Error(app_core::SyncError::RadioInit),
        "expected hotspot start to fail cleanly, got {:?}",
        shown.sync_status
    );

    // Back to Home and re-enter Wireless, then start normal network sync (Confirm).
    web.press(Button::Back);
    assert_eq!(web.view(), AppView::Home);
    web.press(Button::Previous);
    assert_eq!(web.view(), AppView::Wireless);
    web.press(Button::Confirm);
    web.wait(1);
    let shown = web.device.panel().shown.expect("a frame");
    assert_eq!(shown.view, AppView::Wireless);
    assert_eq!(
        shown.sync_status,
        app_core::SyncStatus::Error(app_core::SyncError::RadioInit),
        "expected sync start to fail cleanly, got {:?}",
        shown.sync_status
    );
}

#[test]
fn hub_light_track_drag_updates_frontlight_and_keeps_touch_frame() {
    let mut web = open_with("Light.epub", &epub("Light", 4, 6), UiInputModel::TouchFirst);
    assert_eq!(web.opening, Opening::Open);
    web.wait(20);
    let portrait = ::display::fb::FbFrame::Portrait;
    let at = |x: usize, y: usize| {
        app_core::touch::TouchPoint::new(
            (portrait.width() * x / 100) as u16,
            (portrait.height() * y / 100) as u16,
        )
    };
    // Open the reading hub.
    web.device.contact(Some(at(50, 50)), web.now);
    web.now += 60.0;
    web.device.contact(None, web.now);
    web.wait(3);
    assert!(web
        .device
        .panel()
        .shown
        .expect("a frame")
        .reading_overlay
        .is_touch_hub());

    let mut hit_map = ui::hit_map::HitMap::EMPTY;
    assert!(fw_common::snapshot_touch_frame(&mut hit_map).is_some());
    let track = hit_map.light_tracks().brightness;
    assert!(track.w > 0 && track.h > 0, "brightness track missing");
    let cy = track.y + track.h / 2;
    let x0 = track.x + track.w / 4;
    let x1 = track.x + (track.w * 3) / 4;
    let (frame_before, present_before, light_before) = {
        let panel = web.device.panel();
        (panel.frame_seq, panel.present_seq, panel.frontlight.0)
    };

    web.device
        .contact(Some(app_core::touch::TouchPoint::new(x0, cy)), web.now);
    web.now += 30.0;
    web.device
        .moved(app_core::touch::TouchPoint::new(x1, cy), web.now);
    web.wait(1);
    let (frame_during, present_during, light_during) = {
        let panel = web.device.panel();
        (panel.frame_seq, panel.present_seq, panel.frontlight.0)
    };
    assert_ne!(light_during, light_before, "expected brightness to change");
    assert_ne!(present_during, present_before, "expected hub repaint");
    assert_eq!(
        frame_during, frame_before,
        "hub light repaint must keep the touch frame epoch"
    );

    web.device.contact(None, web.now);
    web.wait(2);
    assert_eq!(web.device.panel().frame_seq, frame_before);
}
