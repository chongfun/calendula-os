//! What the reader keeps on the card of the TTF and OTF fonts it has worked on,
//! so that a wake does not load them again.
#![cfg(feature = "outline-fonts")]

mod support;

use app_core::{AppView, Button};
use display::fb::Framebuffer;
use display::font::{FontFamily, FontSize, FontWeight, TypeSettings};
use storage::card::Card as _;
use storage::custom_font::{DrawOutcome, GlyphCache};
use support::{epub_with_body, Card, Device};

static TTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.ttf");
static OTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.otf");

const BOOK: &str = "Saved.epub";
const FONT: &str = "READER/FONTS/Family/Font.ttf";
const SAVED: &str = "READER/FONTSAVE";

/// The last pages have a letter that is not drawn ahead.
fn body() -> String {
    "<p>See the <b>sea</b> and the <i>tree</i>.</p>".repeat(120)
        + &"<p>QUICK foxes jump.</p>".repeat(60)
        + &"<p>\u{c9}t\u{e9}</p>".repeat(60)
}

fn card_with(fonts: &[(&str, &[u8])]) -> Card {
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Saved", &body(), 17),
    );
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    for (path, bytes) in fonts {
        card.put(path, bytes);
    }
    card
}

fn one_family() -> Card {
    card_with(&[(FONT, TTF)])
}

fn open_book(device: &mut Device) {
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert!(device.store.custom_font_available(), "it is measured");
}

fn reading(card: &Card) -> Device {
    let mut device = Device::wake(card);
    device.app.font_family = FontFamily::Custom;
    open_book(&mut device);
    device
}

/// Draws the page as the display task does.
fn glass(device: &mut Device) -> Vec<u8> {
    let request = device.frame().expect("a frame is up");
    storage::views::prepare_letters(
        &mut device.card,
        request,
        &device.store,
        &mut device.metrics,
    );
    let mut fb = Framebuffer::new();
    fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
    fb.set_frame(ui::app_render::fb_frame(request.orientation));
    let page = reader_cache::layout::ReaderPagePlan::new(&device.store, device.app.page).page();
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
    assert_eq!(outcome.expect("card root"), DrawOutcome::Complete);
    let gray = fb.gray_plane().expect("a gray plane").bytes().to_vec();
    [fb.bytes().to_vec(), gray].concat()
}

/// Counts loads of a font by its last sector, which a scan does not read.
fn watch_loads(card: &Card, font: &str) {
    let (_, end) = *card.file_extents(font).last().expect("a font");
    card.disk.watch_reads_in(Some((end - 1, end)));
}

fn saved_files(card: &Card) -> Vec<String> {
    let mut files = card.list(SAVED);
    files.sort();
    files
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
fn a_wake_does_not_load_the_font() {
    let card = one_family();
    let mut device = reading(&card);
    device.turn(2);
    let page = glass(&mut device);
    device.sleep();
    assert_eq!(saved_files(&card).len(), 2, "{:?}", saved_files(&card));

    watch_loads(&card, FONT);
    let mut woken = Device::wake(&card);
    open_book(&mut woken);
    assert!(glass(&mut woken) == page);
    assert_eq!(card.disk.watched_reads(), 0);

    // A page with new letters loads it, once.
    woken.turn(1);
    glass(&mut woken);
    assert_eq!(card.disk.watched_reads(), 0, "nothing new on this one");
    while (woken.app.page as usize) + 1 < woken.store.page_count() {
        woken.turn(1);
        glass(&mut woken);
    }
    assert_eq!(card.disk.watched_reads(), 1);
    let last = glass(&mut woken);
    woken.sleep();

    // The new letters are saved beside the first ones.
    watch_loads(&card, FONT);
    let mut again = Device::wake(&card);
    open_book(&mut again);
    assert!(glass(&mut again) == last);
    again.turn(1);
    glass(&mut again);
    assert_eq!(card.disk.watched_reads(), 0);
}

/// The first pages do not have the letters of the ones after them.
#[test]
fn common_letters_are_drawn_before_a_page_needs_them() {
    let card = one_family();
    let device = reading(&card);
    assert!(!device.metrics.letters_owed());
    device.sleep();

    watch_loads(&card, FONT);
    let mut woken = Device::wake(&card);
    open_book(&mut woken);
    assert!(!woken.metrics.letters_owed());
    let page_has = |device: &Device, text: &str| {
        let page = reader_cache::layout::ReaderPagePlan::new(&device.store, device.app.page).page();
        let mut found = false;
        ui::reading::for_each_drawable_block(&*device.store, page, |block| {
            found |= block.text.contains(text);
            true
        });
        found
    };
    while !page_has(&woken, "QUICK") {
        woken.turn(1);
    }
    glass(&mut woken);
    assert_eq!(card.disk.watched_reads(), 0);
    while !page_has(&woken, "\u{c9}") {
        woken.turn(1);
    }
    glass(&mut woken);
    assert_eq!(card.disk.watched_reads(), 1);
}

/// A sleep can come before the letters are all drawn. The next wake does not
/// load the font for the rest, but draws them once a page has loaded it.
#[test]
fn letters_cut_short_are_taken_up_when_the_font_is_loaded() {
    let card = one_family();
    let mut device = Device::wake(&card);
    device.app.font_family = FontFamily::Custom;
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert!(device.metrics.letters_owed());
    // A press before the first letter leaves everything owed.
    let presses = core::cell::Cell::new(0);
    device.metrics.draw_letters_ahead(|| {
        presses.set(presses.get() + 1);
        presses.get()
    });
    assert!(device.metrics.letters_owed());
    glass(&mut device);
    device.metrics.save_letters(&mut device.card);
    drop(device);

    watch_loads(&card, FONT);
    let mut woken = Device::wake(&card);
    open_book(&mut woken);
    assert!(!woken.metrics.letters_owed());
    assert_eq!(card.disk.watched_reads(), 0);
    while (woken.app.page as usize) + 1 < woken.store.page_count() {
        woken.turn(1);
    }
    glass(&mut woken);
    assert_eq!(card.disk.watched_reads(), 1);
    assert!(woken.metrics.letters_owed());
    woken.settle();
    assert!(!woken.metrics.letters_owed());
}

#[test]
fn a_sleep_with_nothing_new_writes_nothing() {
    let card = one_family();
    let mut device = reading(&card);
    glass(&mut device);
    device.sleep();

    let mut woken = Device::wake(&card);
    open_book(&mut woken);
    glass(&mut woken);
    assert_eq!(woken.power_pressed(), None);
    let writes = card.disk.writes();
    woken.metrics.save_letters(&mut woken.card);
    assert_eq!(card.disk.writes(), writes);
}

#[test]
fn a_size_change_saves_the_letters_of_the_last_size() {
    let card = one_family();
    let mut device = reading(&card);
    glass(&mut device);
    adopt(&mut device, FontSize::Large, FontWeight::Normal);
    assert_eq!(saved_files(&card).len(), 3, "{:?}", saved_files(&card));
}

/// With one file in the family, both weights are drawn from the same letters.
#[test]
fn a_weight_drawn_from_the_same_font_is_saved_too() {
    let card = one_family();
    let mut device = reading(&card);
    glass(&mut device);
    device.sleep();

    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.app.font_weight = FontWeight::Heavy;
    adopt(&mut device, FontSize::Medium, FontWeight::Heavy);
    device.metrics.save_letters(&mut device.card);
    assert_eq!(saved_files(&card).len(), 4, "{:?}", saved_files(&card));

    // Both are on the card now, so going back and forth writes nothing.
    let writes = card.disk.writes();
    for weight in [FontWeight::Normal, FontWeight::Heavy] {
        adopt(&mut device, FontSize::Medium, weight);
        device.metrics.save_letters(&mut device.card);
    }
    assert_eq!(card.disk.writes(), writes);
    drop(device);

    watch_loads(&card, FONT);
    for weight in [FontWeight::Normal, FontWeight::Heavy] {
        let mut woken = Device::wake(&card);
        woken.app.font_weight = weight;
        open_book(&mut woken);
        glass(&mut woken);
        assert_eq!(card.disk.watched_reads(), 0, "{weight:?}");
    }
}

#[test]
fn a_family_with_a_font_of_another_is_saved_too() {
    let card = card_with(&[
        ("READER/FONTS/Alone/Font.ttf", TTF),
        ("READER/FONTS/Both/Font.ttf", TTF),
        ("READER/FONTS/Both/Other.otf", OTF),
    ]);
    let mut device = reading(&card);
    glass(&mut device);
    let first = device.store.type_settings();
    for pack in [1, 0, 1] {
        device.app.font_pack = pack;
        let settings = TypeSettings { pack, ..first };
        storage::book_build::adopt_layout(
            &mut device.card,
            &mut device.store,
            &mut device.metrics,
            settings,
            true,
        );
        device.metrics.save_letters(&mut device.card);
        assert_eq!(saved_files(&card).len(), 4, "{:?}", saved_files(&card));
    }
}

/// Each damaged copy has to give the same page as a card with nothing saved.
#[test]
fn damaged_files_are_passed_over() {
    let card = one_family();
    let mut device = reading(&card);
    device.turn(2);
    let page = glass(&mut device);
    device.sleep();

    for name in saved_files(&card) {
        let path = format!("{SAVED}/{name}");
        let sound = card.read(&path).expect("saved");
        let flipped = |at: usize| {
            let mut bytes = sound.clone();
            bytes[at] ^= 0x10;
            bytes
        };
        let damaged = [
            Vec::new(),
            sound[..20].to_vec(),
            sound[..sound.len() / 2].to_vec(),
            sound[..sound.len() - 1].to_vec(),
            vec![0xFF; sound.len()],
            // The length, the family, the copies, the checksum and the contents.
            flipped(17),
            flipped(9),
            flipped(21),
            flipped(29),
            flipped(40),
            flipped(sound.len() - 1),
        ];
        for bytes in damaged {
            let copy = card.duplicate();
            copy.delete(&path);
            copy.put_short(&path, &bytes);
            watch_loads(&copy, FONT);
            let mut woken = Device::wake(&copy);
            open_book(&mut woken);
            assert!(glass(&mut woken) == page, "{name}");
            assert_eq!(copy.disk.watched_reads(), 1, "{name}");
        }
        // What an earlier and longer save left behind does no harm.
        let copy = card.duplicate();
        copy.delete(&path);
        copy.put_short(&path, &[&sound[..], &[7; 900]].concat());
        watch_loads(&copy, FONT);
        let mut woken = Device::wake(&copy);
        open_book(&mut woken);
        assert!(glass(&mut woken) == page, "{name}");
        assert_eq!(copy.disk.watched_reads(), 0, "{name}");
        // Nor does a file that is longer than any save.
        let copy = card.duplicate();
        copy.delete(&path);
        copy.put_short(&path, &[&sound[..], &vec![7; 1 << 20]].concat());
        watch_loads(&copy, FONT);
        let mut woken = Device::wake(&copy);
        open_book(&mut woken);
        assert!(glass(&mut woken) == page, "{name}");
        assert_eq!(copy.disk.watched_reads(), 0, "{name}");
    }
}

#[test]
fn a_save_that_is_cut_short_is_passed_over() {
    let card = one_family();
    let mut device = reading(&card);
    let first = glass(&mut device);
    device.sleep();

    let mut cut_short = 0;
    for writes in 0..40 {
        let copy = card.duplicate();
        let mut woken = Device::wake(&copy);
        open_book(&mut woken);
        // Letters the last save did not have, so there is more to write.
        let start = woken.app.page;
        while (woken.app.page as usize) + 1 < woken.store.page_count() {
            woken.turn(1);
        }
        glass(&mut woken);
        copy.disk.fail_after_writes(writes);
        woken.metrics.save_letters(&mut woken.card);
        let failed = copy.disk.failed();
        cut_short += u32::from(failed);
        copy.disk.refuse_next_writes(0);
        drop(woken);

        let mut after = Device::wake(&copy);
        open_book(&mut after);
        assert_eq!(after.app.page, start);
        assert!(glass(&mut after) == first, "{writes}");
        if !failed {
            break;
        }
    }
    assert!(cut_short > 2, "{cut_short}");
}

#[test]
fn files_of_a_family_that_is_gone_are_deleted() {
    let card = one_family();
    let mut device = reading(&card);
    glass(&mut device);
    device.sleep();
    let before = saved_files(&card);
    let not_ours = ["NOTES.M00", "NOTES.TXT", "NOTEBOOK.L10"];
    for name in not_ours {
        card.put_short(&format!("{SAVED}/{name}"), b"not ours");
    }

    card.delete(FONT);
    card.put("READER/FONTS/Family/Other.otf", OTF);
    let mut device = reading(&card);
    glass(&mut device);
    device.sleep();
    let after = saved_files(&card);
    assert_eq!(after.len(), 2 + not_ours.len(), "{after:?}");
    assert!(before.iter().all(|file| !after.contains(file)), "{after:?}");
    assert!(not_ours
        .iter()
        .all(|name| after.contains(&name.to_string())));
}

#[test]
fn files_of_a_family_that_could_not_be_read_stay() {
    let card = card_with(&[(FONT, TTF), ("READER/FONTS/Other/Font.otf", OTF)]);
    let mut device = reading(&card);
    glass(&mut device);
    device.sleep();
    let before = saved_files(&card);
    assert_eq!(before.len(), 2, "{before:?}");

    // The next start cannot read this family, and measures the other one.
    card.disk
        .refuse_reads_with_magic(TTF.first_chunk().copied());
    let mut device = Device::wake(&card);
    card.disk.refuse_reads_with_magic(None);
    assert_eq!(device.metrics.outline_family_count(), 1);
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = 0;
    open_book(&mut device);
    glass(&mut device);
    device.sleep();
    let after = saved_files(&card);
    assert_eq!(after.len(), 4, "{after:?}");
    assert!(before.iter().all(|file| after.contains(file)), "{after:?}");
}

/// The wake has to know that a file is no font without loading it again.
#[test]
fn a_font_that_cannot_be_used_is_remembered() {
    // A bold by its header, with nothing usable after that.
    let mut broken = TTF.to_vec();
    let tables = usize::from(u16::from_be_bytes([broken[4], broken[5]]));
    for record in (12..12 + tables * 16).step_by(16) {
        if broken[record..].starts_with(b"OS/2") {
            let at = u32::from_be_bytes(broken[record + 8..record + 12].try_into().unwrap());
            let weight = at as usize + 4;
            broken[weight..weight + 2].copy_from_slice(&700u16.to_be_bytes());
        }
        if broken[record..].starts_with(b"head") {
            broken[record..record + 4].copy_from_slice(b"hexd");
        }
    }
    let bold = "READER/FONTS/Family/Bold.ttf";
    let card = card_with(&[(FONT, TTF), (bold, &broken)]);
    let mut device = reading(&card);
    let page = glass(&mut device);
    device.sleep();

    for font in [FONT, bold] {
        watch_loads(&card, font);
        let mut woken = Device::wake(&card);
        open_book(&mut woken);
        assert!(glass(&mut woken) == page);
        assert_eq!(card.disk.watched_reads(), 0, "{font}");
    }
}

/// The bytes of a table in a font.
fn table(font: &[u8], tag: &[u8; 4]) -> core::ops::Range<usize> {
    let tables = usize::from(u16::from_be_bytes([font[4], font[5]]));
    let (records, _) = font[12..12 + tables * 16].as_chunks::<16>();
    let mut records = records.iter();
    let record = records.find(|record| record.starts_with(tag)).unwrap();
    let field = |at: usize| u32::from_be_bytes(record[at..at + 4].try_into().unwrap()) as usize;
    field(8)..field(8) + field(12)
}

/// Puts a file in another place than the one it replaces, as a computer does.
fn replace(card: &Card, path: &str, bytes: &[u8]) {
    let place = card.file_extents(path);
    card.delete(path);
    card.put("BOOKS/Filler.txt", b"in its old place");
    card.put(path, bytes);
    assert_ne!(card.file_extents(path), place);
}

/// A bad copy can have the size and the table list of the good one.
#[test]
fn a_good_copy_replaces_a_damaged_font() {
    let bold = "READER/FONTS/Family/Bold.ttf";
    let mut good = TTF.to_vec();
    let weight = table(&good, b"OS/2").start + 4;
    good[weight..weight + 2].copy_from_slice(&700u16.to_be_bytes());
    let expected = glass(&mut reading(&card_with(&[(FONT, OTF), (bold, &good)])));

    // Without the first it is refused, and without the second it has no ink.
    for lost in [b"head", b"glyf"] {
        let mut damaged = good.clone();
        damaged[table(&good, lost)].fill(0);
        let card = card_with(&[(FONT, OTF), (bold, &damaged)]);
        let mut device = reading(&card);
        assert!(
            glass(&mut device) != expected,
            "{lost:?} makes no difference"
        );
        device.sleep();

        replace(&card, bold, &good);
        let mut woken = Device::wake(&card);
        open_book(&mut woken);
        assert!(glass(&mut woken) == expected, "{lost:?} is still missing");
    }
}
