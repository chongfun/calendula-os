//! Books read in a TTF or OTF family from the card. A family stands in the
//! list of font packs, and its pages are measured and drawn from memory.
#![cfg(feature = "outline-fonts")]

mod support;

use app_core::{AppView, Button};
use display::fb::Framebuffer;
use display::font::{FontFamily, FontSize, FontWeight, TypeSettings};
use storage::card::Card as _;
use storage::custom_font::{DrawOutcome, GlyphCache};
use storage::outline_fonts::{OutlineFonts, Tones};
use support::{epub_with_body, kerned_prose, literata_pack, Card, Device};
use ui::reading::ReadingBlocks;

static TTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.ttf");
static OTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.otf");
static VARIABLE: &[u8] = include_bytes!("../../outline-font/fixtures/literata-variable.ttf");

const BOOK: &str = "Families.epub";
const PACK: u64 = 0x4B45_524E_4544_0001;

fn card_with(body: &str, fonts: &[(&str, &[u8])]) -> Card {
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Families", body, 17),
    );
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    for (path, bytes) in fonts {
        card.put(&format!("READER/FONTS/{path}"), bytes);
    }
    card
}

fn one_family() -> Card {
    card_with(&kerned_prose(), &[("Literata/Literata.ttf", TTF)])
}

fn open_book(device: &mut Device) {
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
}

/// A device reading the book in the font at `place` in the list.
fn reading_in(card: &Card, place: u8) -> Device {
    let mut device = Device::wake(card);
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = place;
    open_book(&mut device);
    assert_eq!(device.store.type_settings().family, FontFamily::Custom);
    assert!(device.store.custom_font_available(), "it is measured");
    device
}

fn names(device: &mut Device) -> Vec<String> {
    (0..device.store.font_pack_count())
        .map(|place| {
            storage::book_build::load_font_pack_name(
                &mut device.card,
                &mut device.store,
                &mut device.metrics,
                place,
            );
            device.store.font_pack_name(place).to_string()
        })
        .collect()
}

fn page(device: &Device) -> proto::cache::PageRecord {
    reader_cache::layout::ReaderPagePlan::new(&device.store, device.app.page).page()
}

/// The lines of the page the app is showing.
fn lines(device: &Device) -> Vec<String> {
    let page = page(device);
    let first = usize::from(page.first_block);
    (first..first + usize::from(page.block_count))
        .map(|block| device.store.block_text(block).to_string())
        .collect()
}

/// Draws the page from the letters in memory, on a panel that shows gray.
fn draw(device: &mut Device) -> (DrawOutcome, Framebuffer) {
    let mut fb = Framebuffer::new();
    fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
    let request = device.frame().expect("a frame is up");
    fb.set_frame(ui::app_render::fb_frame(request.orientation));
    let page = page(device);
    let outcome = device.card.with_root(|root| {
        storage::custom_font::draw_reading_page_body(
            root,
            &mut fb,
            &device.store,
            &mut device.metrics,
            &mut GlyphCache::new(),
            page,
            &mut || true,
            |_, _| {},
        )
    });
    (outcome.expect("card root"), fb)
}

/// As the display task draws a page.
fn glass(device: &mut Device) -> Framebuffer {
    let request = device.frame().expect("a frame is up");
    storage::views::prepare_letters(
        &mut device.card,
        request,
        &device.store,
        &mut device.metrics,
    );
    let (outcome, fb) = draw(device);
    assert_eq!(outcome, DrawOutcome::Complete);
    fb
}

/// The first and last columns with ink.
fn ink_columns(fb: &Framebuffer) -> (usize, usize) {
    let inked = |x: &usize| (0..fb.frame_height()).any(|y| !fb.pixel(*x, y));
    let first = (0..fb.frame_width()).find(inked).expect("ink");
    let last = (0..fb.frame_width()).rfind(inked).expect("ink");
    (first, last)
}

fn adopt(device: &mut Device, size: FontSize, weight: FontWeight) {
    let settings = TypeSettings {
        size,
        weight,
        ..device.store.type_settings()
    };
    storage::book_build::adopt_layout(
        &mut device.card,
        &mut device.store,
        &mut device.metrics,
        settings,
        true,
    );
}

#[test]
fn families_follow_the_packs_in_the_list() {
    let long = "A family with a name that goes on for longer than the reader keeps \u{e9}";
    let long_file = format!("{long}/Font.otf");
    let card = card_with(
        "<p>One page.</p>",
        &[
            ("Merriweather/Regular.ttf", TTF),
            ("Copied again/Regular.ttf", TTF),
            (&long_file, OTF),
        ],
    );
    let pack = literata_pack("Zebra Pack", PACK, true);
    card.put_short("READER/FONTS/ZEBRA.FNT", &pack);
    let mut device = Device::wake(&card);
    // Two folders with the same fonts are one family, by the first name.
    assert_eq!(
        names(&mut device),
        ["Zebra Pack", &long[..63], "Copied again"]
    );
    assert_eq!(device.app.font_packs(), 3);
}

#[test]
fn a_page_is_set_and_drawn_in_a_family() {
    let mut device = reading_in(&one_family(), 0);
    for _ in 0..6 {
        let fb = glass(&mut device);
        let gray = fb.gray_plane().expect("a gray plane");
        assert!(gray.bytes().iter().any(|byte| *byte != 0xFF), "some gray");
        let page_box = device.store.page_box();
        let (first, last) = ink_columns(&fb);
        assert!(first as i16 >= page_box.left - 2, "{first} {page_box:?}");
        // Punctuation may hang past the margin.
        assert!((last as i16) < page_box.right + 14, "{last} {page_box:?}");
        assert!(last as i16 > page_box.right - 40, "{last} {page_box:?}");
        device.turn(1);
    }
}

#[test]
fn letters_are_needed_before_a_page_is_drawn() {
    // This page has a letter that is not drawn ahead.
    let card = card_with("<p>\u{c9}</p>", &[("Literata/Literata.ttf", TTF)]);
    let mut device = reading_in(&card, 0);
    assert_eq!(draw(&mut device).0, DrawOutcome::Failed);
    glass(&mut device);
    assert_eq!(draw(&mut device).0, DrawOutcome::Complete);
}

#[test]
fn characters_the_font_or_the_reader_lacks_are_question_marks() {
    let set = |text: &str| {
        let body = format!("<p>{text}</p>");
        let card = card_with(&body, &[("Literata/Literata.ttf", TTF)]);
        let mut device = reading_in(&card, 0);
        glass(&mut device).bytes().to_vec()
    };
    let marks = set("a? b");
    assert!(set("a\u{6F22} b") == marks, "Han is not measured");
    assert!(set("a\u{416} b") == marks, "Cyrillic is not in the font");
    assert!(set("a\u{2074} b") != marks, "a raised digit is drawn");
}

#[test]
fn a_size_or_weight_is_measured_when_it_is_chosen() {
    let few = "Letters from the few this font has, set in every size";
    let body = "<p>".to_string() + &few.repeat(40) + "</p>";
    let card = card_with(&body, &[("Variable/Variable.ttf", VARIABLE)]);
    let mut device = reading_in(&card, 0);
    let mut seen = Vec::new();
    for size in [FontSize::Medium, FontSize::Small, FontSize::Large] {
        for weight in [FontWeight::Normal, FontWeight::Heavy] {
            adopt(&mut device, size, weight);
            assert!(device.store.custom_font_available(), "{size:?} {weight:?}");
            let mut advances = 0;
            device
                .card
                .with_root(|root| {
                    storage::custom_font::for_each_metric(
                        root,
                        &device.store,
                        &mut device.metrics,
                        size,
                        weight,
                        display::font::FontStyle::Regular,
                        few,
                        &mut None,
                        |_, glyph| advances += i32::from(glyph.metric.unwrap().advance_fp),
                    )
                })
                .expect("card root");
            seen.push(advances);
        }
    }
    let [medium, medium_heavy, small, small_heavy, large, large_heavy] = seen[..] else {
        panic!("{seen:?}");
    };
    assert!(small < medium && medium < large, "{seen:?}");
    assert!(small < small_heavy, "{seen:?}");
    assert!(medium < medium_heavy, "{seen:?}");
    assert!(large < large_heavy, "{seen:?}");
}

#[test]
fn a_wake_goes_back_to_the_family_and_the_page() {
    let card = one_family();
    let mut device = reading_in(&card, 0);
    device.turn(3);
    let (at, text) = (device.app.page, lines(&device));
    device.sleep();

    // A pack takes its place in the list.
    let pack = literata_pack("Pack", PACK, true);
    card.put_short("READER/FONTS/PACK.FNT", &pack);
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.font_family, FontFamily::Custom);
    assert_eq!(woken.app.font_pack, 1);
    open_book(&mut woken);
    assert_eq!((woken.app.page, lines(&woken)), (at, text));
    glass(&mut woken);
}

#[test]
fn a_boot_without_card_fonts_keeps_the_saved_family() {
    let card = one_family();
    let mut device = reading_in(&card, 0);
    device.turn(3);
    device.sleep();

    let mut without = Device::wake_without_outline_fonts(&card);
    assert_eq!(without.app.font_packs(), 0);
    assert_eq!(without.app.font_family, FontFamily::Literata);
    open_book(&mut without);
    without.turn(1);
    without.sleep();

    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.font_family, FontFamily::Custom);
    open_book(&mut woken);
    glass(&mut woken);
}

#[test]
fn a_family_that_cannot_be_read_leaves_the_book_in_literata() {
    let card = one_family();
    let mut device = Device::wake(&card);
    device.app.font_family = FontFamily::Custom;
    // The name and the headers read, and the file is gone when it is wanted.
    card.delete("READER/FONTS/Literata/Literata.ttf");
    open_book(&mut device);
    assert!(!device.store.custom_font_available());
    let literata = {
        let mut device = Device::wake(&card);
        open_book(&mut device);
        lines(&device)
    };
    assert_eq!(lines(&device), literata);
}

/// The fixture with a bold's header. `usable` is false for a file that has only
/// that right.
fn bold(usable: bool) -> Vec<u8> {
    let mut font = TTF.to_vec();
    let tables = usize::from(u16::from_be_bytes([font[4], font[5]]));
    for record in (12..12 + tables * 16).step_by(16) {
        if font[record..].starts_with(b"OS/2") {
            // The checksum, which is what tells the file from the regular.
            font[record + 4] ^= 1;
            let at = u32::from_be_bytes(font[record + 8..record + 12].try_into().unwrap());
            let weight = at as usize + 4;
            font[weight..weight + 2].copy_from_slice(&700u16.to_be_bytes());
        }
        if !usable && font[record..].starts_with(b"head") {
            font[record..record + 4].copy_from_slice(b"hexd");
        }
    }
    font
}

fn with_bold(body: &str, bold: &[u8]) -> Card {
    let fonts = [("Two/Regular.otf", OTF), ("Two/Bold.ttf", bold)];
    card_with(body, &fonts)
}

#[test]
fn a_style_with_only_a_question_mark_is_drawn() {
    let card = with_bold("<p>Now what<b>?</b></p>", &bold(true));
    glass(&mut reading_in(&card, 0));
}

/// A question mark is for a letter the font lacks, and not for one the card
/// would not give.
#[test]
fn a_letter_that_could_not_be_loaded_is_not_a_question_mark() {
    let first = "<p>Start <b>here?</b></p>".repeat(60);
    let body = first + &"<p>Then <b>\u{c9}</b></p>".repeat(60);
    let card = with_bold(&body, &bold(true));
    let mut device = Device::wake(&card);
    // Room for one of the two files, so each page loads what it needs.
    let fonts = OutlineFonts::new(OTF.len(), Tones::WithGray);
    device.metrics.use_outline_fonts(Some(fonts));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.settle();
    device.app.font_family = FontFamily::Custom;
    open_book(&mut device);
    glass(&mut device);
    while !lines(&device).iter().any(|line| line.contains('\u{c9}')) {
        device.turn(1);
    }
    let request = device.frame().expect("a frame is up");
    let prepare = |device: &mut Device| {
        let Device {
            card,
            store,
            metrics,
            ..
        } = device;
        storage::views::prepare_letters(card, request, store, metrics);
    };
    card.disk.refuse_next_reads(1000);
    prepare(&mut device);
    card.disk.refuse_next_reads(0);
    assert_eq!(draw(&mut device).0, DrawOutcome::Failed);
    prepare(&mut device);
    assert_eq!(draw(&mut device).0, DrawOutcome::Complete);
}

/// The old list stays when a pack cannot be read, and its families with it.
#[test]
fn a_scan_that_is_not_taken_leaves_the_families_alone() {
    let pack = literata_pack("Pack", PACK, true);
    let card = card_with("<p>Read on.</p>", &[("Family/One.ttf", TTF)]);
    card.put_short("READER/FONTS/PACK.FNT", &pack);
    let mut device = reading_in(&card, 1);
    let before = glass(&mut device);

    // Another font makes it another family.
    card.put("READER/FONTS/Family/Two.otf", OTF);
    card.disk
        .refuse_reads_with_magic(pack.first_chunk().copied());
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.settle();
    card.disk.refuse_reads_with_magic(None);
    assert_eq!(device.app.font_family, FontFamily::Custom);
    assert_eq!(device.store.font_pack_count(), 2);
    assert!(glass(&mut device).bytes() == before.bytes());

    device.send(app_core::StorageCommand::RefreshCatalog);
    device.settle();
    assert_eq!(device.app.font_family, FontFamily::Literata);
}

#[test]
fn a_font_that_cannot_be_used_is_replaced_by_another() {
    let body = "<p>Plain <b>bold</b></p>";
    let card = with_bold(body, &bold(false));
    let page = glass(&mut reading_in(&card, 0));
    let alone = card_with(body, &[("One/Regular.otf", OTF)]);
    assert!(page.bytes() == glass(&mut reading_in(&alone, 0)).bytes());
}

#[test]
fn prepare_letters_skips_toc_buffer_and_loading_plates() {
    // This page has a letter that is not drawn ahead.
    let card = card_with("<p>\u{c9}</p>", &[("Literata/Literata.ttf", TTF)]);
    let mut device = reading_in(&card, 0);
    assert_eq!(draw(&mut device).0, DrawOutcome::Failed);
    let request = device.frame().expect("a frame is up");

    // While the shared text arena holds TOC records, prepare_letters must not
    // read bogus block offsets from it.
    device.store.set_text_holds_toc(true);
    storage::views::prepare_letters(
        &mut device.card,
        request,
        &device.store,
        &mut device.metrics,
    );
    device.store.set_text_holds_toc(false);
    assert_eq!(draw(&mut device).0, DrawOutcome::Failed);

    // When a loading plate is due (here because the requested orientation does
    // not match the resident layout), prepare_letters must skip the page.
    let mut plate_req = request;
    plate_req.orientation = if app_core::is_portrait(request.orientation) {
        app_core::DisplayOrientation::LandscapeButtonsBottom
    } else {
        app_core::DisplayOrientation::PortraitButtonsRight
    };
    storage::views::prepare_letters(
        &mut device.card,
        plate_req,
        &device.store,
        &mut device.metrics,
    );
    assert_eq!(draw(&mut device).0, DrawOutcome::Failed);

    // Under a pending touch type relayout, the departed page is still drawn
    // behind the notice and needs its letters prepared.
    #[cfg(feature = "touch-ui")]
    {
        let mut relayout_req = request;
        relayout_req.input_model = app_core::UiInputModel::TouchFirst;
        relayout_req.font_size = match request.font_size {
            FontSize::Large => FontSize::Small,
            _ => FontSize::Large,
        };
        relayout_req.touch_reading_hub = relayout_req.touch_reading_hub.with_relayout_pending(true);
        storage::views::prepare_letters(
            &mut device.card,
            relayout_req,
            &device.store,
            &mut device.metrics,
        );
        assert_eq!(draw(&mut device).0, DrawOutcome::Complete);
    }

    #[cfg(not(feature = "touch-ui"))]
    {
        storage::views::prepare_letters(
            &mut device.card,
            request,
            &device.store,
            &mut device.metrics,
        );
        assert_eq!(draw(&mut device).0, DrawOutcome::Complete);
    }
}

#[test]
fn a_rejected_rescan_with_only_packs_does_not_commit_outline_families() {
    let pack = literata_pack("Pack", PACK, true);
    let card = Card::blank();
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short("READER/FONTS/PACK.FNT", &pack);
    let mut device = Device::wake(&card);
    assert_eq!(device.store.font_pack_count(), 1);
    assert_eq!(device.metrics.outline_family_count(), 0);
    assert!(device.store.font_list_whole());

    card.put("READER/FONTS/Good/Good.ttf", TTF);
    card.put("READER/FONTS/Bad/Bad.otf", OTF);
    card.disk
        .refuse_reads_with_magic(OTF.first_chunk().copied());
    storage::book_build::scan_font_packs(&mut device.card, &mut device.store, &mut device.metrics);
    card.disk.refuse_reads_with_magic(None);

    assert_eq!(device.store.font_pack_count(), 1);
    assert_eq!(device.metrics.outline_family_count(), 0);
}

#[test]
fn outline_fonts_not_configured_keeps_font_list_whole() {
    let pack = literata_pack("Pack", PACK, true);
    let card = Card::blank();
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short("READER/FONTS/PACK.FNT", &pack);
    let mut device = Device::wake(&card);
    *device.metrics = storage::custom_font::MetricCache::new();
    storage::book_build::scan_font_packs(&mut device.card, &mut device.store, &mut device.metrics);
    assert_eq!(device.store.font_pack_count(), 1);
    assert!(device.store.font_list_whole());
}
