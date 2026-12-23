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
use display::font::{Alignment, FontFamily, FontSize, FontStyle, FontWeight, TypeSettings};
use proto::font_pack::{
    font_pack_codepoint_index, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_HEADER_BYTES,
    FONT_PACK_MAGIC, FONT_PACK_VERSION,
};
use storage::custom_font::{DrawOutcome, FontCaches, GlyphCache};
use support::{epub_with_body, Card, Device};
use ui::reading::ReadingBlocks;

const BOOK: &str = "Kerned.epub";
const PAGES: usize = 12;
const PARAGRAPHS: usize = 90;

/// The built-in Literata faces as a font pack, with their kerning pairs
/// when `kerned`.
fn literata_pack(name: &str, identity: u64, kerned: bool) -> Vec<u8> {
    literata_pack_with_pairs(name, identity, kerned, &[])
}

/// [`literata_pack`], overriding or adding `extra_pairs` `(left, right, adjust_fp)`
/// in each face's kerning table.
fn literata_pack_with_pairs(
    name: &str,
    identity: u64,
    kerned: bool,
    extra_pairs: &[(u16, u16, i16)],
) -> Vec<u8> {
    let codepoints: Vec<u16> = (0..=u16::MAX)
        .filter(|codepoint| font_pack_codepoint_index(*codepoint).is_some())
        .collect();
    let sizes = [
        (FontSize::Small, 19u8),
        (FontSize::Medium, 22),
        (FontSize::Large, 26),
    ];
    let styles = [
        (FontStyle::Regular, 0u8),
        (FontStyle::Italic, 1),
        (FontStyle::Bold, 2),
        (FontStyle::BoldItalic, 3),
    ];
    let face_count = sizes.len() * styles.len();
    let face_table_offset = FONT_PACK_HEADER_BYTES;
    let codepoints_offset = face_table_offset + face_count * FONT_PACK_FACE_RECORD_BYTES;
    let name_offset = codepoints_offset + codepoints.len() * 2;
    let data_offset = name_offset + name.len();

    let mut faces = Vec::new();
    let mut data = Vec::new();
    for (size, size_px) in sizes {
        for (style, style_code) in styles {
            let settings = TypeSettings {
                family: FontFamily::Literata,
                size,
                weight: FontWeight::Normal,
                ..TypeSettings::DEFAULT
            };
            let font = ui::reading::body_font(settings, style);
            let mut metrics = Vec::new();
            let mut bitmap = Vec::new();
            for codepoint in &codepoints {
                let (metric, rows) = font
                    .glyph(*codepoint)
                    .or_else(|| font.glyph(b'?' as u16))
                    .expect("the face draws a question mark");
                metrics.extend_from_slice(&(bitmap.len() as u32).to_le_bytes());
                metrics.extend_from_slice(&metric.len.to_le_bytes());
                metrics.extend_from_slice(&[
                    metric.width,
                    metric.height,
                    metric.x_offset as u8,
                    metric.y_offset as u8,
                ]);
                metrics.extend_from_slice(&metric.advance_fp.to_le_bytes());
                bitmap.extend_from_slice(rows);
            }
            let mut kerning = Vec::new();
            let mut pairs = Vec::new();
            if kerned {
                for pair in font.kerning {
                    pairs.push((pair.left, pair.right, pair.adjust_fp));
                }
            }
            for &(left, right, adjust_fp) in extra_pairs {
                if let Some(existing) = pairs.iter_mut().find(|(l, r, _)| *l == left && *r == right)
                {
                    existing.2 = adjust_fp;
                } else {
                    pairs.push((left, right, adjust_fp));
                }
            }
            pairs.sort_by_key(|&(left, right, _)| {
                (
                    proto::font_pack::font_pack_kerning_index(left).unwrap_or(u8::MAX),
                    proto::font_pack::font_pack_kerning_index(right).unwrap_or(u8::MAX),
                )
            });
            for (left, right, adjust_fp) in pairs {
                kerning.extend_from_slice(&left.to_le_bytes());
                kerning.extend_from_slice(&right.to_le_bytes());
                kerning.extend_from_slice(&adjust_fp.to_le_bytes());
            }
            let metrics_offset = data_offset + data.len();
            data.extend_from_slice(&metrics);
            let bitmap_offset = data_offset + data.len();
            data.extend_from_slice(&bitmap);
            let kerning_offset = data_offset + data.len();
            data.extend_from_slice(&kerning);

            let mut record = [0u8; FONT_PACK_FACE_RECORD_BYTES];
            record[0] = size_px;
            record[1] = style_code;
            record[2] = font.line_height;
            record[3] = font.baseline;
            for (at, value) in [
                (8, metrics_offset),
                (12, codepoints.len()),
                (16, bitmap_offset),
                (20, bitmap.len()),
                (24, kerning_offset),
                (28, kerning.len() / 6),
            ] {
                record[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
            }
            faces.extend_from_slice(&record);
        }
    }

    let total_len = data_offset + data.len();
    let mut out = vec![0u8; FONT_PACK_HEADER_BYTES];
    out[0..4].copy_from_slice(FONT_PACK_MAGIC);
    out[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    out[8..12].copy_from_slice(&(total_len as u32).to_le_bytes());
    out[12..20].copy_from_slice(&identity.to_le_bytes());
    out[20..22].copy_from_slice(&(face_count as u16).to_le_bytes());
    out[22..24].copy_from_slice(&(codepoints.len() as u16).to_le_bytes());
    out[24..26].copy_from_slice(&(name.len() as u16).to_le_bytes());
    out[26..28].copy_from_slice(&0b1111u16.to_le_bytes());
    out[28..32].copy_from_slice(&(face_table_offset as u32).to_le_bytes());
    out[32..36].copy_from_slice(&(codepoints_offset as u32).to_le_bytes());
    out[36..40].copy_from_slice(&(name_offset as u32).to_le_bytes());
    out[40..44].copy_from_slice(&(data_offset as u32).to_le_bytes());
    out.extend_from_slice(&faces);
    for codepoint in &codepoints {
        out.extend_from_slice(&codepoint.to_le_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&data);
    assert_eq!(out.len(), total_len);
    out
}

/// Prose thick with pairs Literata kerns, in every style. Each paragraph
/// orders the words differently so the lines break in many places. The
/// spans split kerned pairs between two pieces of one word, and one word
/// is too long for a line, so it is measured glyph by glyph.
fn body() -> String {
    const WORDS: [&str; 24] = [
        "AVATAR",
        "Wave",
        "Tomato,",
        "Type",
        "\u{201C}Yes\u{201D}",
        "To",
        "Yvonne.",
        "Away",
        "<em>Toward Valley Way,</em>",
        "<em>Tokyo.</em>",
        "<em>Wavy Taxes.</em>",
        "Avery",
        "<strong>WAVERLY</strong>",
        "<strong>Typed AWAY.</strong>",
        "Very",
        "<em><strong>Tawny Voyages</strong></em>",
        "Far.",
        "P. T. Yates,",
        "LTd.",
        "\u{2018}Twas Vy\u{2019}s.",
        "A<span>V</span>A<span>T</span>o",
        "W<span>a</span>ve",
        "T<span>y</span>pe",
        "AWAY",
    ];
    const LONG: &str =
        "AVAVAVAVATOTOTOTOWAWAWAWATYTYTYTYAVAVAVAVATOTOTOTOWAWAWAWATYTYTYTYAVAVAVAVATOTO";
    let mut out = String::new();
    for paragraph in 0..PARAGRAPHS {
        out.push_str("<p>");
        // A stride coprime to the word count visits every word once.
        let stride = [5, 7, 11, 13, 17, 19][paragraph % 6];
        for step in 0..WORDS.len() + paragraph % 9 {
            out.push_str(WORDS[(paragraph + step * stride) % WORDS.len()]);
            out.push(' ');
        }
        if paragraph % 8 == 3 {
            out.push_str(LONG);
        }
        out.push_str("</p>");
    }
    out
}

fn card_with(pack: Option<Vec<u8>>) -> Card {
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Kerned", &body(), 11),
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

/// [`glass`], with the glyphs `glyphs` already holds and the device's metric cache.
fn glass_with(device: &mut Device, glyphs: &mut GlyphCache) -> Vec<u8> {
    let request = device.frame().expect("a frame is up");
    glass_with_caches(
        &mut device.card,
        &device.store,
        request,
        &mut device.metrics,
        glyphs,
    )
}

/// Draw `request` as the display task draws a card page, reusing `metrics`
/// and `glyphs` directly.
fn glass_with_caches(
    card: &mut support::SessionCard,
    store: &reader_cache::store::ReaderStore,
    request: app_core::RenderRequest,
    metrics: &mut storage::custom_font::MetricCache,
    glyphs: &mut GlyphCache,
) -> Vec<u8> {
    use storage::card::Card as _;
    let custom = storage::views::custom_face_on_card(request, store);
    let mut fb = Framebuffer::new();
    let mut band = [0u8; 4096];
    card.with_root(|root| {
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
    let request = device.frame().expect("a frame is up");
    ahead_with_caches(
        &mut device.card,
        &device.store,
        request,
        &mut device.metrics,
        glyphs,
        go_on,
    )
}

/// [`ahead`], reusing `metrics` and `glyphs` directly.
fn ahead_with_caches(
    card: &mut support::SessionCard,
    store: &reader_cache::store::ReaderStore,
    request: app_core::RenderRequest,
    metrics: &mut storage::custom_font::MetricCache,
    glyphs: &mut GlyphCache,
    go_on: impl FnMut() -> bool,
) -> Option<Vec<u8>> {
    use storage::card::Card as _;
    assert!(
        storage::views::page_can_be_staged(request, store),
        "a text page in the SD face is staged"
    );
    let fonts = FontCaches {
        metrics,
        glyphs: Some(glyphs),
    };
    let mut fb = Framebuffer::new();
    let finished = card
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
fn read(card: &Card, family: FontFamily, alignment: Alignment) -> Vec<(Vec<String>, Vec<u8>)> {
    let mut device = Device::wake(card);
    if family == FontFamily::Custom {
        assert!(
            device.app.custom_font_available,
            "boot finds the pack on the card"
        );
    }
    device.app.font_family = family;
    device.app.alignment = alignment;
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
    let kerned_card = card_with(Some(literata_pack(
        "Literata Pack",
        0x4B45_524E_4544_0001,
        true,
    )));
    let built_in_card = card_with(None);

    // SD-font justification intentionally uses continuous fixed-point advances
    // (per #474), whereas built-in justification rounds word-by-word except on
    // overrunning hanging lines. Compare exact pixel-for-pixel placement under
    // left alignment.
    let built_in_left = read(&built_in_card, FontFamily::Literata, Alignment::Left);
    let custom_left = read(&kerned_card, FontFamily::Custom, Alignment::Left);
    for (page, ((want_lines, want), (got_lines, got))) in
        built_in_left.iter().zip(&custom_left).enumerate()
    {
        assert!(want_lines.len() > 10, "page {page} is a full page of lines");
        assert_eq!(
            got_lines, want_lines,
            "page {page}: the SD face breaks lines where the built-in face does (left)"
        );
        assert_eq!(
            differing_pixels(got, want),
            0,
            "page {page}: the SD face draws each glyph where the built-in face does (left)"
        );
    }

    // Justified measurement and line breaking must still match exactly.
    let built_in_just = read(&built_in_card, FontFamily::Literata, Alignment::Justified);
    let custom_just = read(&kerned_card, FontFamily::Custom, Alignment::Justified);
    for (page, ((want_lines, _), (got_lines, _))) in
        built_in_just.iter().zip(&custom_just).enumerate()
    {
        assert!(want_lines.len() > 10, "page {page} is a full page of lines");
        assert_eq!(
            got_lines, want_lines,
            "page {page}: the SD face breaks lines where the built-in face does (justified)"
        );
    }
}

/// The control: the same pack without its pairs sets the same text wider.
/// This shows that kerning produces the match in the test above and that
/// the SD face drew the page.
#[test]
fn the_same_pack_without_pairs_sets_the_text_differently() {
    let bare_card = card_with(Some(literata_pack(
        "Literata Bare",
        0x4B45_524E_4544_0002,
        false,
    )));
    let built_in_card = card_with(None);

    for alignment in [Alignment::Left, Alignment::Justified] {
        let built_in = read(&built_in_card, FontFamily::Literata, alignment);
        let bare = read(&bare_card, FontFamily::Custom, alignment);
        let moved: u32 = built_in
            .iter()
            .zip(&bare)
            .map(|((_, want), (_, got))| differing_pixels(got, want))
            .sum();
        assert!(
            moved > 0,
            "unkerned glyphs must land somewhere else ({alignment:?})"
        );
    }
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
    let mut built_in = Framebuffer::new();
    storage::views::render(&mut built_in, request, store);
    assert_eq!(differing_pixels(&fallback, built_in.bytes()), 0);
}

/// A justified line where punctuation attaches to the preceding glyph without
/// a space (`"V , next"` -> `"V, next"`) must carry `CustomLineInkCursor.previous`
/// into `measure.join` so SD layout breaks where built-in Literata does.
#[test]
fn justified_punctuation_join_uses_preceding_glyph_kerning() {
    let font = ui::reading::body_font(TypeSettings::DEFAULT, FontStyle::Regular);
    assert_ne!(
        font.kerning_adjust_fp(b'V' as u16, b',' as u16),
        0,
        "built-in Literata must kern (V, comma) for this regression to distinguish the bug"
    );
    let mut text = String::new();
    for p in 0..18 {
        text.push_str("<p>");
        for _ in 0..24 {
            text.push_str(if p % 2 == 0 {
                "V , Wave "
            } else {
                "T , AVATAR "
            });
        }
        text.push_str("</p>");
    }
    let built_in_card = Card::blank();
    built_in_card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("PunctJoin", &text, 41),
    );
    let kerned_card = Card::blank();
    kerned_card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("PunctJoin", &text, 41),
    );
    kerned_card.make_short_folder("READER");
    kerned_card.make_short_folder("READER/FONTS");
    kerned_card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &literata_pack("Literata Pack", 0x4B45_524E_4544_0011, true),
    );

    let want = read(&built_in_card, FontFamily::Literata, Alignment::Justified);
    let got = read(&kerned_card, FontFamily::Custom, Alignment::Justified);
    for (page, ((want_lines, _), (got_lines, _))) in want.iter().zip(&got).enumerate() {
        assert_eq!(
            got_lines, want_lines,
            "page {page}: justified punctuation join must match built-in line breaks"
        );
    }
}

/// A nonresident kerning-table read failure during page drawing must return
/// `DrawOutcome::Failed` (and stage nothing) rather than returning
/// `DrawOutcome::Complete` with an unkerned pair.
#[test]
fn a_failed_kerning_read_during_draw_fails_instead_of_completing() {
    use storage::card::Card as _;

    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0012, true);
    let card = card_with(Some(pack.clone()));
    let mut device = reading_in_pack(&card);
    let request = device.frame().expect("a frame is up");
    let store = &*device.store;
    let page = reader_cache::layout::ReaderPagePlan::new(store, request.page).page();
    let regular = store
        .custom_font_face(proto::font_pack::FONT_PACK_SIZE_MEDIUM, 0)
        .expect("medium regular face");

    // Warm ASCII metrics without loading any kerning table: single-character
    // runs have no preceding glyph, so kerning tables stay cold.
    let mut metrics = storage::custom_font::MetricCache::new();
    let mut glyphs = GlyphCache::new();
    device
        .card
        .with_root(|root| {
            for ch in ' '..='~' {
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                assert!(storage::custom_font::for_each_metric(
                    root,
                    store,
                    &mut metrics,
                    store.type_settings().size,
                    store.type_settings().weight,
                    FontStyle::Regular,
                    s,
                    &mut None,
                    |_, _| {},
                ));
            }
        })
        .expect("warm metrics");
    assert_eq!(
        metrics.kerning(
            store.custom_font_identity(),
            regular,
            b'A' as u16,
            b'V' as u16
        ),
        None,
        "kerning table must still be cold before the failing draw"
    );

    // Search for the read that loads the kerning table while metrics are warm.
    let pack_start = device
        .card
        .disk
        .find_aligned_bytes(&pack)
        .expect("CUSTOM.FNT lies contiguously on the freshly formatted card");
    let kerning_len = (regular.kerning_count as usize)
        .min(proto::font_pack::FONT_PACK_MAX_KERNING_PAIRS)
        * proto::font_pack::FONT_PACK_KERNING_BYTES;
    assert!(kerning_len > 0, "regular face must carry kerning pairs");
    let kerning_start = pack_start + regular.kerning_offset as usize;
    let kerning_end = kerning_start + kerning_len;

    let identity = store.custom_font_identity();
    let mut saw_kerning_failure = false;
    for fault_at in 0..64 {
        let mut fb = Framebuffer::new();
        fb.set_frame(ui::app_render::fb_frame(request.orientation));
        device.card.disk.refuse_read_in(Some(fault_at));
        let draw_result = {
            let store = &*device.store;
            device.card.with_root(|root| {
                storage::custom_font::draw_reading_page_body(
                    root,
                    &mut fb,
                    store,
                    &mut metrics,
                    &mut glyphs,
                    page,
                    &mut || true,
                    |_, _| {},
                )
            })
        };
        let consumed = !device.card.disk.read_refusal_armed();
        let refused_blocks = device.card.disk.last_refused_read_blocks();
        device.card.disk.refuse_read_in(None);
        let Ok(outcome) = draw_result else {
            continue;
        };
        let overlaps_kerning = |blocks: Option<(u32, u32)>| {
            blocks.is_some_and(|(start, count)| {
                let read_start = start as usize * 512;
                let read_end = read_start + count as usize * 512;
                read_start < kerning_end && read_end > kerning_start
            })
        };
        if consumed
            && overlaps_kerning(refused_blocks)
            && metrics
                .kerning(identity, regular, b'A' as u16, b'V' as u16)
                .is_none()
        {
            assert_eq!(
                outcome,
                DrawOutcome::Failed,
                "fault at read {fault_at} during cold kerning load must fail the draw"
            );
            device.card.disk.refuse_read_in(Some(fault_at));
            let staged = ahead_with_caches(
                &mut device.card,
                &device.store,
                request,
                &mut metrics,
                &mut GlyphCache::new(),
                || true,
            );
            let staged_refused = device.card.disk.last_refused_read_blocks();
            device.card.disk.refuse_read_in(None);
            assert!(
                overlaps_kerning(staged_refused),
                "staging fault at read {fault_at} must also refuse a kerning-table read"
            );
            assert!(
                metrics
                    .kerning(identity, regular, b'A' as u16, b'V' as u16)
                    .is_none(),
                "failed kerning load during staging must leave the table unloaded"
            );
            assert!(
                staged.is_none(),
                "a kerning read failure must not stage a degraded frame"
            );
            saw_kerning_failure = true;
            break;
        }
    }
    assert!(
        saw_kerning_failure,
        "test must hit a read failure while the kerning table is still unloaded"
    );
}

/// Ahead drawing checks `go_on` before cold metric fills and every kerning
/// chunk read, so a press stops the draw at once instead of draining up to
/// 32 chunk reads first.
#[test]
fn a_press_cancels_cold_metric_and_kerning_loads_within_one_read() {
    use storage::card::Card as _;
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0013, true);
    let card = card_with(Some(pack));
    let mut device = reading_in_pack(&card);
    let fresh = glass(&mut device);
    let request = device.frame().expect("a frame is up");
    let page = reader_cache::layout::ReaderPagePlan::new(&device.store, request.page).page();

    for stop_at in [0, 1, 2, 3, 4, 6, 8] {
        let mut metrics = storage::custom_font::MetricCache::new();
        let mut glyphs = GlyphCache::new();
        let mut asked = 0u32;
        let mut fb = Framebuffer::new();
        fb.set_frame(ui::app_render::fb_frame(request.orientation));
        let outcome = {
            let store = &*device.store;
            device
                .card
                .with_root(|root| {
                    storage::custom_font::draw_reading_page_body(
                        root,
                        &mut fb,
                        store,
                        &mut metrics,
                        &mut glyphs,
                        page,
                        &mut || {
                            asked += 1;
                            asked <= stop_at
                        },
                        |_, _| {},
                    )
                })
                .expect("card root")
        };
        assert_eq!(outcome, DrawOutcome::Aborted, "stop_at={stop_at}");
        assert_eq!(
            asked,
            stop_at + 1,
            "cold draw must stop at the first refused ask (stop_at={stop_at})"
        );
        // Drawing again with the same caches must recover the exact frame.
        let recovered = glass_with_caches(
            &mut device.card,
            &device.store,
            request,
            &mut metrics,
            &mut glyphs,
        );
        assert_eq!(
            differing_pixels(&recovered, &fresh),
            0,
            "recovering after cold abort at ask {stop_at}"
        );
    }
}

/// If a kerning-table read fails during pagination, the book still opens and
/// stays readable, but `BOOK.BIN` is not certified complete (`partial=true`,
/// `resume_spine != 0`), so reopening after the card recovers rebuilds the
/// section cache cleanly instead of reusing unkerned line breaks.
#[test]
fn degraded_kerning_build_is_not_certified_for_reuse() {
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0014, true);
    let probe_card = card_with(Some(pack.clone()));
    let probe = reading_in_pack(&probe_card);
    let regular = probe
        .store
        .custom_font_face(proto::font_pack::FONT_PACK_SIZE_MEDIUM, 0)
        .expect("medium regular face");
    let pack_start = probe_card
        .disk
        .find_aligned_bytes(&pack)
        .expect("CUSTOM.FNT lies contiguously on the freshly formatted card");
    let kerning_len = (regular.kerning_count as usize)
        .min(proto::font_pack::FONT_PACK_MAX_KERNING_PAIRS)
        * proto::font_pack::FONT_PACK_KERNING_BYTES;
    assert!(kerning_len > 0, "regular face must carry kerning pairs");
    let kerning_start = pack_start + regular.kerning_offset as usize;
    let kerning_end = kerning_start + kerning_len;
    drop(probe);

    let mut degraded_card = None;
    let mut degraded_writes = 0u64;

    for fault_at in 0..256u32 {
        let card = card_with(Some(pack.clone()));
        let mut device = Device::wake(&card);
        device.app.font_family = FontFamily::Custom;
        device.open_library();
        device.point_at(BOOK);
        card.disk.refuse_read_in(Some(fault_at));
        device.press_only(Button::Confirm);
        device.run_queued();
        let consumed = !card.disk.read_refusal_armed();
        let refused = card.disk.last_refused_read_blocks();
        card.disk.refuse_read_in(None);
        let hit_kerning = refused.is_some_and(|(start, count)| {
            let read_start = start as usize * 512;
            let read_end = read_start + count as usize * 512;
            read_start < kerning_end && read_end > kerning_start
        });
        if device.app.view != AppView::Reading {
            continue;
        }
        device.settle();
        if consumed && hit_kerning {
            assert!(
                device.store.kerning_degraded(),
                "kerning read failure at read {fault_at} must mark the build degraded"
            );
            let row = device
                .store
                .loaded_reader_row(device.app.book_id)
                .expect("loaded book row");
            let current_page = device.frame().expect("frame").page;
            assert!(
                !device.store.book_index_is_partial(),
                "completed degraded build at read {fault_at} stays non-partial in memory"
            );
            assert!(
                device.store.covers_global_page(row, current_page),
                "resident degraded section at read {fault_at} remains usable in this open"
            );
            let cache_key = device.store.cache_key().to_string();
            let layout = device.store.layout_key();
            let (book_partial, book_resume, sec_partial, sec_degraded) = card.session(|root| {
                use embedded_sdmmc::Mode;
                let books = root
                    .open_dir(proto::cache::CACHE_ROOT_DIR)
                    .expect("cache root")
                    .open_dir(proto::cache::CACHE_V2_DIR)
                    .expect("v2 cache dir");
                let book_dir = books.open_dir(cache_key.as_str()).expect("book dir");
                let book_file = book_dir
                    .open_file_in_dir(proto::cache::CACHE_BOOK_FILE, Mode::ReadOnly)
                    .expect("BOOK.BIN");
                let mut bh = [0u8; proto::cache::BOOK_V2_HEADER_BYTES];
                reader_cache::files::read_exact_file(&book_file, &mut bh).expect("read BOOK.BIN");
                let book = proto::cache::decode_book_v2_header(&bh).expect("decode BOOK.BIN");
                let sections = book_dir
                    .open_dir(proto::cache::CACHE_SECTIONS_DIR)
                    .expect("sections dir");
                let mut name =
                    heapless::String::<{ proto::cache::CACHE_SECTION_FILE_BYTES }>::new();
                proto::cache::section_file_name(layout, 0, &mut name);
                let sec_file = sections
                    .open_file_in_dir(name.as_str(), Mode::ReadOnly)
                    .expect("section 0");
                let mut sh = [0u8; proto::cache::SECTION_V2_HEADER_BYTES];
                reader_cache::files::read_exact_file(&sec_file, &mut sh).expect("read section 0");
                let sec = proto::cache::decode_section_v2_header(&sh).expect("decode section 0");
                (book.partial, book.resume_spine, sec.partial, sec.degraded)
            });
            assert!(
                book_partial && book_resume != 0,
                "degraded BOOK.BIN at read {fault_at} must stay unfinished on disk"
            );
            assert!(
                sec_degraded && !sec_partial,
                "degraded section 0 at read {fault_at} must set degraded without partial"
            );
            degraded_writes = card.disk.section_header_writes();
            device.sleep();
            degraded_card = Some(card);
            break;
        }
    }

    let card = degraded_card.expect("found a read failure that degraded kerning during build");
    let mut reopened = Device::wake(&card);
    reopened.app.font_family = FontFamily::Custom;
    reopened.open_library();
    reopened.point_at(BOOK);
    reopened.press_only(Button::Confirm);
    reopened.run_queued();
    reopened.settle();
    assert_eq!(reopened.app.view, AppView::Reading);
    assert!(
        card.disk.section_header_writes() > degraded_writes,
        "reopening after a degraded kerning build must rebuild sections"
    );
    assert!(!reopened.store.kerning_degraded());
    assert!(
        !reopened.store.book_index_is_partial(),
        "clean reopen must publish a complete index"
    );
    let want = read(&card_with(None), FontFamily::Literata, Alignment::Justified);
    let got_lines = lines(&reopened);
    assert_eq!(
        got_lines, want[0].0,
        "rebuilt page 0 must match built-in Literata line breaks"
    );
}

/// Soft-hyphen word splitting must measure the trailing `-` against each
/// candidate head's cursor so `(last_glyph, '-')` kerning determines whether
/// the hyphenated head fits within the line limit.
#[test]
fn soft_hyphen_split_includes_kerning_into_hyphen() {
    use storage::card::Card as _;

    // Use a strong positive (b, -) adjustment (+16 px = 256 in 12.4 fixed-point)
    // so an unkerned hyphen measurement accepts a head that actually overflows.
    let positive_pack = literata_pack_with_pairs(
        "Literata Hyphen+",
        0x4B45_524E_4544_0015,
        true,
        &[(b'b' as u16, b'-' as u16, 255)],
    );
    let neutral_pack = literata_pack_with_pairs(
        "Literata Hyphen0",
        0x4B45_524E_4544_0016,
        true,
        &[(b'b' as u16, b'-' as u16, 0)],
    );
    // Repeating `bb` separated by soft hyphens forces a split mid-word on the
    // first line, with `-` following `b`.
    let mut word = String::new();
    for i in 0..80 {
        if i > 0 {
            word.push('\u{00AD}');
        }
        word.push_str("bb");
    }
    let epub = epub_with_body("SoftHyphen", &format!("<p>{word}</p>"), 51);
    let make_card = |pack: Vec<u8>| {
        let card = Card::blank();
        card.put(&format!("BOOKS/{BOOK}"), &epub);
        card.make_short_folder("READER");
        card.make_short_folder("READER/FONTS");
        card.put_short("READER/FONTS/CUSTOM.FNT", &pack);
        card
    };

    let positive_card = make_card(positive_pack);
    let neutral_card = make_card(neutral_pack);
    let mut positive_dev = reading_in_pack(&positive_card);
    let neutral_dev = reading_in_pack(&neutral_card);

    let pos_first = positive_dev.store.block_text(0).to_string();
    let neu_first = neutral_dev.store.block_text(0).to_string();
    assert!(
        pos_first.ends_with('-'),
        "positive pack line 0 must break with a hyphen: {pos_first:?}"
    );
    assert!(
        neu_first.ends_with('-'),
        "neutral pack line 0 must break with a hyphen: {neu_first:?}"
    );
    assert!(
        pos_first.len() < neu_first.len(),
        "positive (b, -) kerning must shorten the hyphenated head ({pos_first:?} vs {neu_first:?})"
    );

    let store = &*positive_dev.store;
    let page_box = ReadingBlocks::page_box(store);
    let limit = page_box.right - page_box.left;
    let settings = store.type_settings();
    let mut metrics = storage::custom_font::MetricCache::new();
    let mut previous = None;
    let mut width_fp = 0i32;
    positive_dev
        .card
        .with_root(|root| {
            assert!(storage::custom_font::for_each_metric(
                root,
                store,
                &mut metrics,
                settings.size,
                settings.weight,
                FontStyle::Regular,
                &pos_first,
                &mut previous,
                |_, glyph| {
                    if let Some(metric) = glyph.metric {
                        width_fp += glyph.kern_fp + i32::from(metric.advance_fp);
                    }
                },
            ));
        })
        .expect("measure line 0");
    let width = (width_fp + 8) >> 4;
    assert!(
        width <= i32::from(limit),
        "hyphenated line width {width}px must fit within line limit {limit}px"
    );
}

/// When a soft-hyphenated word begins with a style change (with or without a
/// preceding space), the split-word head fit checks must measure the head in
/// the new style so SD-font line breaks match the built-in face.
#[test]
fn soft_hyphen_split_after_style_change_uses_new_style() {
    let mut long_word = String::new();
    for i in 0..24 {
        if i > 0 {
            long_word.push('\u{00AD}');
        }
        long_word.push_str("WW");
    }
    let mut text = String::new();
    for p in 0..16 {
        let prefix = "word ".repeat(3 + (p % 7));
        let sep = if p % 2 == 0 { "" } else { " " };
        text.push_str("<p>");
        text.push_str(&prefix);
        text.push_str("lead");
        text.push_str(sep);
        text.push_str("<strong>");
        text.push_str(&long_word);
        text.push_str("</strong></p>");
    }
    let epub = epub_with_body("StyledSoftHyphen", &text, 52);

    let built_in_card = Card::blank();
    built_in_card.put(&format!("BOOKS/{BOOK}"), &epub);
    let kerned_card = Card::blank();
    kerned_card.put(&format!("BOOKS/{BOOK}"), &epub);
    kerned_card.make_short_folder("READER");
    kerned_card.make_short_folder("READER/FONTS");
    kerned_card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &literata_pack("Literata Pack", 0x4B45_524E_4544_0017, true),
    );

    let want = read(&built_in_card, FontFamily::Literata, Alignment::Left);
    let got = read(&kerned_card, FontFamily::Custom, Alignment::Left);
    assert!(
        want.iter()
            .flat_map(|(lines, _)| lines)
            .any(|line| line.contains(display::font::STYLE_MARKER) && line.ends_with('-')),
        "fixture must exercise a style-changed soft-hyphen split ending in '-'"
    );
    for (page, ((want_lines, _), (got_lines, _))) in want.iter().zip(&got).enumerate() {
        assert_eq!(
            got_lines, want_lines,
            "page {page}: style-changed soft-hyphen splits must match built-in Literata"
        );
    }
}

/// A press arriving during the first block read of a cold ASCII metric fill
/// must abort before reading the rest of the metric table and leave no
/// partial slot resident in `MetricCache`.
#[test]
fn a_press_during_cold_metric_fill_aborts_before_finishing_the_table() {
    use storage::card::Card as _;

    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0018, true);
    let card = card_with(Some(pack.clone()));
    let mut device = reading_in_pack(&card);
    let fresh = glass(&mut device);
    let request = device.frame().expect("a frame is up");
    let store = &*device.store;
    let page = reader_cache::layout::ReaderPagePlan::new(store, request.page).page();
    let regular = store
        .custom_font_face(proto::font_pack::FONT_PACK_SIZE_MEDIUM, 0)
        .expect("medium regular face");
    let identity = store.custom_font_identity();

    let pack_start = device
        .card
        .disk
        .find_aligned_bytes(&pack)
        .expect("CUSTOM.FNT lies contiguously on the freshly formatted card");
    let metrics_start = pack_start + regular.metrics_offset as usize;
    // Printable ASCII ' '..='~' fills one contiguous metric-cache slot.
    let metrics_end = metrics_start + 95 * proto::font_pack::FONT_PACK_METRIC_BYTES;

    let mut metrics = storage::custom_font::MetricCache::new();
    let mut glyphs = GlyphCache::new();
    let mut fb = Framebuffer::new();
    fb.set_frame(ui::app_render::fb_frame(request.orientation));
    let disk = device.card.disk.clone();
    disk.watch_reads_in(Some((metrics_start, metrics_end)));
    let outcome = device
        .card
        .with_root(|root| {
            storage::custom_font::draw_reading_page_body(
                root,
                &mut fb,
                store,
                &mut metrics,
                &mut glyphs,
                page,
                // Simulate a press latching as soon as the first metric-table block read runs.
                &mut || disk.watched_reads() == 0,
                |_, _| {},
            )
        })
        .expect("card root");
    let metric_reads = disk.watched_reads();
    disk.watch_reads_in(None);

    assert_eq!(
        outcome,
        DrawOutcome::Aborted,
        "a press during cold metric fill must abort the draw"
    );
    assert_eq!(
        metric_reads, 1,
        "cold metric fill must stop after the single in-flight read instead of draining the table"
    );
    assert!(
        metrics.lookup(identity, regular, 'A').is_none(),
        "an aborted cold metric fill must not leave a valid metric slot behind"
    );
    let recovered = glass_with_caches(
        &mut device.card,
        &device.store,
        request,
        &mut metrics,
        &mut glyphs,
    );
    assert_eq!(
        differing_pixels(&recovered, &fresh),
        0,
        "recovering after mid-metric-fill abort must draw the exact frame"
    );
}

/// A metric-table read failure during pagination must mark the build
/// degraded (`SectionV2Header.degraded = true`, `BOOK.BIN` unfinished) while
/// keeping the open readable, so reopening rebuilds cleanly instead of
/// reusing fallback-advance line breaks.
#[test]
fn degraded_metric_read_during_build_is_not_certified_for_reuse() {
    let pack = literata_pack("Literata Pack", 0x4B45_524E_4544_0019, true);
    let probe_card = card_with(Some(pack.clone()));
    let probe = reading_in_pack(&probe_card);
    let regular = probe
        .store
        .custom_font_face(proto::font_pack::FONT_PACK_SIZE_MEDIUM, 0)
        .expect("medium regular face");
    let pack_start = probe_card
        .disk
        .find_aligned_bytes(&pack)
        .expect("CUSTOM.FNT lies contiguously on the freshly formatted card");
    let metrics_start = pack_start + regular.metrics_offset as usize;
    let metrics_end = metrics_start + 95 * proto::font_pack::FONT_PACK_METRIC_BYTES;
    drop(probe);

    let mut degraded_card = None;
    let mut degraded_writes = 0u64;
    for fault_at in 0..256u32 {
        let card = card_with(Some(pack.clone()));
        let mut device = Device::wake(&card);
        device.app.font_family = FontFamily::Custom;
        device.open_library();
        device.point_at(BOOK);
        card.disk.refuse_read_in(Some(fault_at));
        device.press_only(Button::Confirm);
        device.run_queued();
        let consumed = !card.disk.read_refusal_armed();
        let refused = card.disk.last_refused_read_blocks();
        card.disk.refuse_read_in(None);
        let hit_metrics = refused.is_some_and(|(start, count)| {
            let read_start = start as usize * 512;
            let read_end = read_start + count as usize * 512;
            read_start < metrics_end && read_end > metrics_start
        });
        if device.app.view != AppView::Reading {
            continue;
        }
        device.settle();
        if consumed && hit_metrics {
            assert!(
                device.store.kerning_degraded(),
                "metric read failure at read {fault_at} must mark the build degraded"
            );
            let row = device
                .store
                .loaded_reader_row(device.app.book_id)
                .expect("loaded book row");
            let current_page = device.frame().expect("frame").page;
            assert!(
                !device.store.book_index_is_partial(),
                "completed degraded build at read {fault_at} stays non-partial in memory"
            );
            assert!(
                device.store.covers_global_page(row, current_page),
                "resident degraded section at read {fault_at} remains usable in this open"
            );
            let cache_key = device.store.cache_key().to_string();
            let layout = device.store.layout_key();
            let (book_partial, book_resume, sec_partial, sec_degraded) = card.session(|root| {
                use embedded_sdmmc::Mode;
                let books = root
                    .open_dir(proto::cache::CACHE_ROOT_DIR)
                    .expect("cache root")
                    .open_dir(proto::cache::CACHE_V2_DIR)
                    .expect("v2 cache dir");
                let book_dir = books.open_dir(cache_key.as_str()).expect("book dir");
                let book_file = book_dir
                    .open_file_in_dir(proto::cache::CACHE_BOOK_FILE, Mode::ReadOnly)
                    .expect("BOOK.BIN");
                let mut bh = [0u8; proto::cache::BOOK_V2_HEADER_BYTES];
                reader_cache::files::read_exact_file(&book_file, &mut bh).expect("read BOOK.BIN");
                let book = proto::cache::decode_book_v2_header(&bh).expect("decode BOOK.BIN");
                let sections = book_dir
                    .open_dir(proto::cache::CACHE_SECTIONS_DIR)
                    .expect("sections dir");
                let mut name =
                    heapless::String::<{ proto::cache::CACHE_SECTION_FILE_BYTES }>::new();
                proto::cache::section_file_name(layout, 0, &mut name);
                let sec_file = sections
                    .open_file_in_dir(name.as_str(), Mode::ReadOnly)
                    .expect("section 0");
                let mut sh = [0u8; proto::cache::SECTION_V2_HEADER_BYTES];
                reader_cache::files::read_exact_file(&sec_file, &mut sh).expect("read section 0");
                let sec = proto::cache::decode_section_v2_header(&sh).expect("decode section 0");
                (book.partial, book.resume_spine, sec.partial, sec.degraded)
            });
            assert!(
                book_partial && book_resume != 0,
                "degraded BOOK.BIN at read {fault_at} must stay unfinished on disk"
            );
            assert!(
                sec_degraded && !sec_partial,
                "degraded section 0 at read {fault_at} must set degraded without partial"
            );
            degraded_writes = card.disk.section_header_writes();
            device.sleep();
            degraded_card = Some(card);
            break;
        }
    }

    let card = degraded_card.expect("found a read failure that hit the ASCII metric table");
    let mut reopened = Device::wake(&card);
    reopened.app.font_family = FontFamily::Custom;
    reopened.open_library();
    reopened.point_at(BOOK);
    reopened.press_only(Button::Confirm);
    reopened.run_queued();
    reopened.settle();
    assert_eq!(reopened.app.view, AppView::Reading);
    assert!(
        card.disk.section_header_writes() > degraded_writes,
        "reopening after a degraded metric build must rebuild sections"
    );
    assert!(!reopened.store.kerning_degraded());
    assert!(!reopened.store.book_index_is_partial());
    let want = read(&card_with(None), FontFamily::Literata, Alignment::Justified);
    let got_lines = lines(&reopened);
    assert_eq!(
        got_lines, want[0].0,
        "rebuilt page 0 must match built-in Literata line breaks"
    );
}
