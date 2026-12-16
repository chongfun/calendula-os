//! A book set in an SD font pack: what the line builder measures and what
//! the page draw puts on the glass.
//!
//! The pack here is the built-in Literata tables written out in the pack
//! format, kerning pairs included. A reader who picks it must get the pages
//! the built-in face gives, line for line and pixel for pixel. That holds
//! only if the SD face kerns as the built-in one does, in the measure and in
//! the draw alike.

mod support;

use app_core::{AppView, Button};
use display::fb::Framebuffer;
use display::font::FontFamily;
use storage::custom_font::{DrawOutcome, FontCaches, GlyphCache};
use support::{epub_with_body, kerned_prose, literata_pack, Card, Device};
use ui::reading::ReadingBlocks;

const BOOK: &str = "Kerned.epub";
const PAGES: usize = 12;

fn card_with(pack: Option<Vec<u8>>) -> Card {
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Kerned", &kerned_prose(), 11),
    );
    if let Some(pack) = pack {
        card.make_short_folder("READER");
        card.make_short_folder("READER/FONTS");
        card.put_short("READER/FONTS/CUSTOM.FNT", &pack);
    }
    card
}

/// The page on the glass, drawn as the display task draws a card page,
/// with a glyph cache that lasts the one draw.
fn glass(device: &mut Device) -> Vec<u8> {
    glass_with(device, &mut GlyphCache::new())
}

/// [`glass`], with the glyphs `glyphs` already holds.
fn glass_with(device: &mut Device, glyphs: &mut GlyphCache) -> Vec<u8> {
    use storage::card::Card as _;
    let request = device.frame().expect("a frame is up");
    let store = &*device.store;
    let metrics = &mut *device.metrics;
    let custom = storage::views::custom_face_on_card(request, store);
    let mut fb = Framebuffer::new();
    let mut band = [0u8; 4096];
    device
        .card
        .with_root(|root| {
            if custom {
                // The page render falls back to the built-in face when the
                // SD face cannot draw, which would hide a broken draw here.
                let page = reader_cache::layout::ReaderPagePlan::new(store, request.page).page();
                let mut scratch = Framebuffer::new();
                scratch.set_frame(ui::app_render::fb_frame(request.orientation));
                assert_eq!(
                    storage::custom_font::draw_reading_page_body(
                        root,
                        &mut scratch,
                        store,
                        metrics,
                        glyphs,
                        page,
                        &mut || true,
                        |_, _| {},
                    ),
                    DrawOutcome::Complete,
                    "the SD face draws the page itself"
                );
            }
            let fonts = FontCaches {
                metrics,
                glyphs: Some(glyphs),
            };
            storage::views::render_reader_from_root(
                &mut fb,
                request,
                store,
                fonts,
                root,
                &mut band,
                custom,
                || 0,
            );
        })
        .expect("card root");
    fb.bytes().to_vec()
}

/// The page on the glass, drawn ahead of its press as staging draws it.
/// `go_on` is asked before each line and each glyph read. `None` when it
/// said no, else the frame.
fn ahead(
    device: &mut Device,
    glyphs: &mut GlyphCache,
    go_on: impl FnMut() -> bool,
) -> Option<Vec<u8>> {
    use storage::card::Card as _;
    let request = device.frame().expect("a frame is up");
    let store = &*device.store;
    assert!(
        storage::views::page_can_be_staged(request, store),
        "a text page in the SD face is staged"
    );
    let fonts = FontCaches {
        metrics: &mut device.metrics,
        glyphs: Some(glyphs),
    };
    let mut fb = Framebuffer::new();
    let finished = device
        .card
        .with_root(|root| {
            storage::views::render_reader_from_root_while(
                &mut fb,
                request,
                store,
                fonts,
                root,
                &mut [],
                true,
                || 0,
                go_on,
            )
        })
        .expect("card root");
    finished.then(|| fb.bytes().to_vec())
}

/// A device reading [`BOOK`] in the SD face.
fn reading_in_pack(card: &Card) -> Device {
    let mut device = Device::wake(card);
    assert!(
        device.app.custom_font_available,
        "boot finds the pack on the card"
    );
    device.app.font_family = FontFamily::Custom;
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.store.type_settings().family, FontFamily::Custom);
    device
}

fn lines(device: &Device) -> Vec<String> {
    let store = &*device.store;
    (0..store.block_count())
        .map(|i| store.block_text(i).to_string())
        .collect()
}

/// Open the book in `family` and read its first pages: each page's stored
/// lines and its frame.
fn read(card: &Card, family: FontFamily) -> Vec<(Vec<String>, Vec<u8>)> {
    let mut device = Device::wake(card);
    if family == FontFamily::Custom {
        assert!(
            device.app.custom_font_available,
            "boot finds the pack on the card"
        );
    }
    device.app.font_family = family;
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.store.type_settings().family, family);
    let mut pages = Vec::new();
    for _ in 0..PAGES {
        pages.push((lines(&device), glass(&mut device)));
        device.turn(1);
    }
    pages
}

fn differing_pixels(a: &[u8], b: &[u8]) -> u32 {
    a.iter().zip(b).map(|(a, b)| (a ^ b).count_ones()).sum()
}

#[test]
fn a_kerned_pack_measures_and_draws_as_the_built_in_face_does() {
    let built_in = read(&card_with(None), FontFamily::Literata);
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0001, true);
    let custom = read(&card_with(Some(pack)), FontFamily::Custom);

    for (page, ((want_lines, want), (got_lines, got))) in built_in.iter().zip(&custom).enumerate() {
        assert!(want_lines.len() > 10, "page {page} is a full page of lines");
        assert_eq!(
            got_lines, want_lines,
            "page {page}: the SD face breaks lines where the built-in face does"
        );
        assert_eq!(
            differing_pixels(got, want),
            0,
            "page {page}: the SD face draws each glyph where the built-in face does"
        );
    }
}

/// The control: the same pack without its pairs sets the same text wider.
/// This shows that kerning produces the match in the test above and that
/// the SD face drew the page.
#[test]
fn the_same_pack_without_pairs_sets_the_text_differently() {
    let built_in = read(&card_with(None), FontFamily::Literata);
    let pack = literata_pack("Literata Bare", 0x4B45_524E_4544_0002, false);
    let bare = read(&card_with(Some(pack)), FontFamily::Custom);

    let moved: u32 = built_in
        .iter()
        .zip(&bare)
        .map(|((_, want), (_, got))| differing_pixels(got, want))
        .sum();
    assert!(moved > 0, "unkerned glyphs must land somewhere else");
}

/// Staging keeps one glyph cache across pages where the board has the RAM.
/// A page drawn ahead with whatever the earlier pages left in it must be
/// the frame the press's own render draws from nothing.
#[test]
fn a_page_drawn_ahead_is_the_frame_its_press_would_draw() {
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0003, true);
    let card = card_with(Some(pack));
    let mut device = reading_in_pack(&card);
    let mut resident = GlyphCache::new();
    for page in 0..PAGES {
        let mut asked = 0;
        let staged = ahead(&mut device, &mut resident, || {
            asked += 1;
            true
        })
        .expect("nothing stops the draw");
        assert!(asked > 10, "page {page}: the draw asks before each line");
        assert_eq!(
            differing_pixels(&staged, &glass(&mut device)),
            0,
            "page {page}: staged and fresh frames match"
        );
        device.turn(1);
    }
}

/// A draw with every glyph in RAM asks once a line. Each ask beyond that
/// came before a glyph read, so the resident cache spares the card those
/// reads on a page drawn twice and on the page after.
#[test]
fn a_resident_glyph_cache_spares_the_card_on_later_pages() {
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0004, true);
    let card = card_with(Some(pack));
    let mut device = reading_in_pack(&card);
    fn asks(device: &mut Device, glyphs: &mut GlyphCache) -> u32 {
        let mut asked = 0;
        ahead(device, glyphs, || {
            asked += 1;
            true
        })
        .expect("nothing stops the draw");
        asked
    }
    let mut resident = GlyphCache::new();
    let cold = asks(&mut device, &mut resident);
    let again = asks(&mut device, &mut resident);
    assert!(
        again < cold,
        "the same page reads fewer glyphs the second time: {again} of {cold}"
    );
    device.turn(1);
    let next_cold = asks(&mut device, &mut GlyphCache::new());
    let next_warm = asks(&mut device, &mut resident);
    assert!(
        next_warm < next_cold,
        "the next page finds glyphs the first one read: {next_warm} of {next_cold}"
    );
}

/// A press during staging stops the draw at the next line or glyph read,
/// wherever it lands, and what the stopped draw left in the caches does
/// not change the page drawn after it.
#[test]
fn a_press_stops_a_page_drawn_ahead_and_leaves_the_caches_sound() {
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0005, true);
    let card = card_with(Some(pack));
    let mut device = reading_in_pack(&card);
    let fresh = glass(&mut device);
    let mut resident = GlyphCache::new();
    let mut total = 0u32;
    ahead(&mut device, &mut GlyphCache::new(), || {
        total += 1;
        true
    })
    .expect("nothing stops the draw");
    assert!(total > 40, "a cold page asks before lines and glyph reads");
    for stop_at in [0, 1, 2, 7, total / 2, total - 1] {
        let mut asked = 0;
        let stopped = ahead(&mut device, &mut GlyphCache::new(), || {
            asked += 1;
            asked <= stop_at
        });
        assert!(stopped.is_none(), "a no at ask {stop_at} stops the draw");
        assert_eq!(asked, stop_at + 1, "the draw stops at the first no");
        // The same stop against the resident cache, which keeps what the
        // stopped draw read.
        let mut asked = 0;
        ahead(&mut device, &mut resident, || {
            asked += 1;
            asked <= stop_at
        });
        assert_eq!(
            differing_pixels(&glass_with(&mut device, &mut resident), &fresh),
            0,
            "the page after a draw stopped at ask {stop_at}"
        );
    }
}

/// A pack that stops answering part way cannot finish a page ahead of its
/// press. The stage is given up, and the press's own render shows the page
/// in the built-in face.
#[test]
fn a_page_drawn_ahead_is_given_up_when_the_pack_cannot_draw_it() {
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0006, true);
    let card = card_with(Some(pack));
    let mut device = reading_in_pack(&card);
    let in_pack = glass(&mut device);
    // The store still names the pack, which is gone from the card.
    card.delete("READER/FONTS/CUSTOM.FNT");
    assert!(
        ahead(&mut device, &mut GlyphCache::new(), || true).is_none(),
        "no frame is kept from a face that could not draw"
    );
    use storage::card::Card as _;
    let request = device.frame().expect("a frame is up");
    let store = &*device.store;
    let fonts = FontCaches {
        metrics: &mut device.metrics,
        glyphs: Some(&mut GlyphCache::new()),
    };
    let mut fb = Framebuffer::new();
    device
        .card
        .with_root(|root| {
            storage::views::render_reader_from_root(
                &mut fb,
                request,
                store,
                fonts,
                root,
                &mut [],
                true,
                || 0,
            );
        })
        .expect("card root");
    let fallback = fb.bytes().to_vec();
    assert!(
        fallback.iter().any(|byte| *byte != 0xFF),
        "the fallback draws the page"
    );
    // The pack here is Literata, as the fallback face is, so the frames
    // match and the text is shown to be there.
    assert_eq!(differing_pixels(&fallback, &in_pack), 0);
}
