//! The sample above the Type sheet, for a choice of a TTF or OTF family. It is
//! drawn before the book is laid out in the family, and leaves the pages of the
//! open book as they are.
#![cfg(all(feature = "outline-fonts", feature = "touch-ui"))]

mod support;

use app_core::touch::UiAction;
use app_core::{AppView, SettingKey, SettingValue};
use display::fb::Framebuffer;
use display::font::{Alignment, FontFamily, FontSize, FontWeight, LineSpacing};
use storage::card::Card as _;
use storage::custom_font::GlyphCache;
use support::{epub_with_body, Card, Device};

static TTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.ttf");
static OTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.otf");
static VARIABLE: &[u8] = include_bytes!("../../outline-font/fixtures/literata-variable.ttf");

/// In the order of the list, which is by name.
const FIRST: &str = "READER/FONTS/First/Font.ttf";
const SECOND: &str = "READER/FONTS/Second/Font.ttf";
const SECOND_PLACE: u8 = 1;

/// A card with a book in all four styles and two families.
fn card() -> Card {
    let card = Card::blank();
    let body = "<p>See the <b>sea</b>, the <i>tree</i> and <b><i>more</i></b>.</p>".repeat(120);
    card.put("BOOKS/Sampled.epub", &epub_with_body("Sampled", &body, 17));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put(FIRST, TTF);
    card.put(SECOND, VARIABLE);
    card
}

/// A device with the book open, in the font at `place` in the list or in
/// Literata.
fn reading(card: &Card, place: Option<u8>) -> Device {
    let mut device = Device::wake(card);
    device.app = device
        .app
        .with_input_model(app_core::UiInputModel::TouchFirst);
    if let Some(place) = place {
        device.app.font_family = FontFamily::Custom;
        device.app.font_pack = place;
    }
    device.touch(UiAction::OpenView(AppView::Reading));
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(device.store.custom_font_available(), place.is_some());
    device
}

fn pick(key: SettingKey, value: SettingValue) -> UiAction {
    UiAction::SetSetting { key, value }
}

fn font(place: u8) -> UiAction {
    pick(SettingKey::FontFamily, SettingValue::FontPack(place))
}

fn size(size: FontSize) -> UiAction {
    pick(SettingKey::FontSize, SettingValue::FontSize(size))
}

fn weight(weight: FontWeight) -> UiAction {
    pick(SettingKey::FontWeight, SettingValue::FontWeight(weight))
}

fn blank_frame() -> Framebuffer {
    let mut fb = Framebuffer::new();
    fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
    fb
}

/// The pixels of a frame, and the gray ones when it has any.
fn planes(fb: &Framebuffer) -> Vec<u8> {
    let gray = fb.gray_plane().map_or(&[][..], |gray| &gray.bytes()[..]);
    [&fb.bytes()[..], gray].concat()
}

/// What the display task puts on glass for the frame asked for last.
fn glass(device: &mut Device) -> Framebuffer {
    let request = device.frame().expect("a frame is up");
    storage::views::prepare_letters(
        &mut device.card,
        request,
        &device.store,
        &mut device.metrics,
    );
    draw(device)
}

fn draw(device: &mut Device) -> Framebuffer {
    let request = device.frame().expect("a frame is up");
    let mut fb = blank_frame();
    let custom = storage::views::custom_face_on_card(request, &device.store);
    let on_card = storage::views::settings_custom_preview_on_card(request, &device.store);
    if !custom {
        storage::views::render(&mut fb, request, &device.store);
    }
    let (store, metrics) = (&device.store, &mut device.metrics);
    let mut glyphs = GlyphCache::new();
    let drawn = device.card.with_root(|root| {
        if custom {
            let fonts = storage::custom_font::FontCaches {
                metrics,
                glyphs: Some(&mut glyphs),
            };
            return storage::views::render_reader_from_root_while(
                &mut fb,
                request,
                store,
                fonts,
                root,
                &mut [],
                true,
                || 0,
                || true,
            );
        }
        if on_card {
            storage::views::overlay_settings_custom_preview_from_root(
                &mut fb,
                request,
                store,
                metrics,
                &mut glyphs,
                root,
            );
        }
        true
    });
    assert_eq!(drawn.ok(), Some(true), "the page fell back to Literata");
    fb
}

/// The frame with the sample in the built-in face.
fn stand_in(device: &Device) -> Framebuffer {
    let mut fb = blank_frame();
    let request = device.frame().expect("a frame is up");
    storage::views::render(&mut fb, request, &device.store);
    fb
}

/// Counts loads of a font by its last sector, which a scan does not read.
fn watch_loads(card: &Card, font: &str) {
    let (_, end) = *card.file_extents(font).last().expect("a font");
    card.disk.watch_reads_in(Some((end - 1, end)));
}

#[test]
fn each_choice_of_a_family_has_a_sample() {
    let card = card();
    let mut device = reading(&card, None);
    let writes = card.disk.writes();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut previous_band: Option<Vec<u8>> = None;
    for choice in [
        font(0),
        font(SECOND_PLACE),
        size(FontSize::Large),
        weight(FontWeight::Heavy),
        size(FontSize::Small),
        pick(
            SettingKey::Alignment,
            SettingValue::Alignment(Alignment::Left),
        ),
        pick(
            SettingKey::LineSpacing,
            SettingValue::LineSpacing(LineSpacing::Compact),
        ),
    ] {
        device.sample_type(choice);
        let request = device.frame().expect("a frame is up");
        assert!(request.touch_reading_hub.type_sample());
        let stand_in = stand_in(&device);
        let sample = glass(&mut device);
        let bounds = ui::app_render::type_sample_bounds(request);
        let (top, bottom) = (bounds.top.max(0) as usize, bounds.bottom as usize);
        let (width, height) = (sample.frame_width(), sample.frame_height());
        let ink = |fb: &Framebuffer, rows: core::ops::Range<usize>| {
            rows.flat_map(|y| (0..width).map(move |x| (x, y)))
                .map(|(x, y)| fb.pixel(x, y))
                .collect::<Vec<_>>()
        };
        let band_planes = |fb: &Framebuffer| {
            let gray = fb.gray_plane().expect("a gray plane");
            let mut out = Vec::new();
            for y in top..=bottom {
                for x in 0..width {
                    out.push(u8::from(fb.pixel(x, y)));
                    out.push(u8::from(gray.pixel(x, y)));
                }
            }
            out
        };
        assert!(
            ink(&sample, top..bottom) != ink(&stand_in, top..bottom),
            "{choice:?} is drawn in the built-in face"
        );
        let gray = sample.gray_plane().expect("a gray plane");
        assert!(gray.bytes().iter().any(|byte| *byte != 0xFF), "some gray");
        for y in top..=bottom {
            for x in 0..width {
                if x < bounds.left.max(0) as usize || x >= bounds.right.max(0) as usize {
                    assert!(
                        sample.pixel(x, y) && gray.pixel(x, y),
                        "{choice:?} drew outside horizontal sample bounds at ({x}, {y})"
                    );
                }
            }
        }
        let sheet = bottom + 1..height;
        assert!(
            ink(&sample, sheet.clone()) == ink(&stand_in, sheet),
            "{choice:?} drew on the sheet"
        );
        let band = band_planes(&sample);
        if let Some(prev) = &previous_band {
            assert_ne!(&band, prev, "{choice:?} left the sample band unchanged");
        }
        previous_band = Some(band);
        let sample = planes(&sample);
        assert!(!seen.contains(&sample), "{choice:?} changed nothing");
        seen.push(sample);
    }
    assert_eq!(card.disk.writes(), writes, "a sample saves nothing");
}

#[test]
fn a_sample_whose_font_cannot_be_read_is_in_the_built_in_face() {
    let card = card();
    let mut device = reading(&card, None);
    card.delete(FIRST);
    device.sample_type(font(0));
    let stand_in = planes(&stand_in(&device));
    assert!(planes(&glass(&mut device)) == stand_in);
}

/// The open book's letters and widths stay, however many choices are passed
/// over, so going back to its page does not load its font.
#[test]
fn samples_leave_the_letters_of_the_open_book() {
    let card = card();
    let mut device = reading(&card, Some(0));
    let page = planes(&glass(&mut device));
    device.sleep();
    // After a wake the letters are here and the font is not.
    let mut device = reading(&card, Some(0));
    assert!(planes(&glass(&mut device)) == page);
    watch_loads(&card, FIRST);
    device.sample_type(font(SECOND_PLACE));
    for size_choice in [FontSize::Large, FontSize::Small, FontSize::Medium] {
        for weight_choice in [FontWeight::Heavy, FontWeight::Normal] {
            device.sample_type(size(size_choice));
            glass(&mut device);
            device.sample_type(weight(weight_choice));
            glass(&mut device);
        }
    }
    device.sample_type(font(0));
    device.touch(UiAction::DismissReadingOverlay);
    assert!(planes(&glass(&mut device)) == page);
    assert_eq!(card.disk.watched_reads(), 0);

    // The letters drawn for the book are all there to save for the next wake.
    device.sleep();
    let mut woken = reading(&card, Some(0));
    assert!(planes(&glass(&mut woken)) == page);
    assert_eq!(card.disk.watched_reads(), 0);
}

#[test]
fn a_family_read_before_is_sampled_from_what_is_saved() {
    let card = card();
    let mut device = reading(&card, Some(SECOND_PLACE));
    glass(&mut device);
    device.sleep();

    let mut device = reading(&card, Some(0));
    device.sample_type(font(SECOND_PLACE));
    let loaded = planes(&{
        let mut fresh = reading(&self::card(), Some(0));
        fresh.sample_type(font(SECOND_PLACE));
        glass(&mut fresh)
    });
    watch_loads(&card, SECOND);
    assert!(planes(&glass(&mut device)) == loaded);
    assert_eq!(card.disk.watched_reads(), 0);
}

/// Another spacing in the font of the page has the letters already.
#[test]
fn a_sample_in_the_font_of_the_page_uses_its_letters() {
    let card = card();
    let mut device = reading(&card, Some(0));
    glass(&mut device);
    device.sleep();

    watch_loads(&card, FIRST);
    let mut woken = reading(&card, Some(0));
    glass(&mut woken);
    woken.sample_type(pick(
        SettingKey::LineSpacing,
        SettingValue::LineSpacing(LineSpacing::Relaxed),
    ));
    let stand_in = planes(&stand_in(&woken));
    assert!(planes(&glass(&mut woken)) != stand_in);
    assert_eq!(card.disk.watched_reads(), 0);
}

#[test]
fn closing_the_sheet_uses_the_font_loaded_for_the_sample() {
    let card = card();
    let mut device = reading(&card, None);
    watch_loads(&card, SECOND);
    device.sample_type(font(SECOND_PLACE));
    glass(&mut device);
    assert_eq!(card.disk.watched_reads(), 1);
    device.touch(UiAction::DismissReadingOverlay);
    assert!(device.store.custom_font_available());
    glass(&mut device);
    assert_eq!(card.disk.watched_reads(), 1);
}

/// The first page starts from the letters of the sample. They are all it needs
/// here, and the font would have to be loaded to draw them again.
#[test]
fn closing_the_sheet_uses_the_letters_of_the_sample() {
    let card = card();
    let mut device = reading(&card, Some(0));
    glass(&mut device);
    device.sleep();
    let saved = card.list("READER/FONTSAVE");
    let letters: Vec<_> = saved.iter().filter(|name| name.contains(".L")).collect();
    assert_eq!(letters.len(), 1, "{saved:?}");

    let mut device = reading(&card, Some(SECOND_PLACE));
    watch_loads(&card, FIRST);
    device.sample_type(font(0));
    glass(&mut device);
    card.delete(&format!("READER/FONTSAVE/{}", letters[0]));
    device.touch(UiAction::DismissReadingOverlay);
    glass(&mut device);
    assert_eq!(card.disk.watched_reads(), 0);
}

/// An OTF takes the same way.
#[test]
fn an_otf_family_has_a_sample() {
    let card = card();
    card.put("READER/FONTS/Zed/Font.otf", OTF);
    let mut device = reading(&card, None);
    device.sample_type(font(2));
    let stand_in = planes(&stand_in(&device));
    assert!(planes(&glass(&mut device)) != stand_in);
}

fn fnv1a_checksum(header: &[u8], body: &[u8]) -> u64 {
    header
        .iter()
        .chain(body)
        .fold(0xCBF2_9CE4_8422_2325, |sum, byte| {
            (sum ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01B3)
        })
}

fn forge_saved_file(original: &[u8], body: &[u8]) -> Vec<u8> {
    let mut header = [0u8; 28];
    header[..16].copy_from_slice(&original[..16]);
    header[16..20].copy_from_slice(&(body.len() as u32).to_le_bytes());
    let sum = fnv1a_checksum(&header[..20], body);
    header[20..28].copy_from_slice(&sum.to_le_bytes());
    [&header[..], body].concat()
}

/// Invalid or cross-family refusal entries in a sample's saved measures must
/// not refuse the open book's font file.
#[test]
fn a_sample_with_invalid_or_cross_family_refusals_keeps_the_open_book_font() {
    const SAVED: &str = "READER/FONTSAVE";
    let card = card();

    // Save FIRST's measures and letters, and capture its font file identity.
    let mut device = reading(&card, Some(0));
    let _ = glass(&mut device);
    device.sleep();
    let first_files = card.list(SAVED);
    let first_letters = first_files
        .iter()
        .find(|name| name.contains(".L"))
        .expect("saved letters for FIRST");
    let first_letters_bytes = card.read(&format!("{SAVED}/{first_letters}")).unwrap();
    let first_file_id = u64::from_le_bytes(first_letters_bytes[28..36].try_into().unwrap());

    // Save SECOND's measures so we have its exact saved file header and body.
    let mut device = reading(&card, Some(SECOND_PLACE));
    let _ = glass(&mut device);
    device.sleep();
    let second_measures = card
        .list(SAVED)
        .into_iter()
        .find(|name| name.contains(".M") && !first_files.contains(name))
        .expect("saved measures for SECOND");
    let second_path = format!("{SAVED}/{second_measures}");
    let original = card.read(&second_path).unwrap();
    let orig_body = &original[28..];

    // Case 1: valid checksum, truncated right after refusing FIRST's file.
    let mut truncated_body = vec![1u8];
    truncated_body.extend_from_slice(&first_file_id.to_le_bytes());
    // Case 2: complete measures body with FIRST's file added to refusals.
    let orig_refused_len = usize::from(orig_body[0]);
    let mut cross_family_body = vec![orig_body[0] + 1];
    cross_family_body.extend_from_slice(&first_file_id.to_le_bytes());
    cross_family_body.extend_from_slice(&orig_body[1..1 + orig_refused_len * 8]);
    cross_family_body.extend_from_slice(&orig_body[1 + orig_refused_len * 8..]);

    for (label, body) in [
        ("truncated", truncated_body),
        ("cross-family", cross_family_body),
    ] {
        let copy = card.duplicate();
        copy.delete(&second_path);
        copy.put_short(&second_path, &forge_saved_file(&original, &body));

        let mut device = reading(&copy, Some(0));
        let page = planes(&glass(&mut device));
        device.sample_type(font(SECOND_PLACE));
        let _ = glass(&mut device);
        device.sample_type(font(0));
        device.touch(UiAction::DismissReadingOverlay);
        assert!(
            device.store.custom_font_available(),
            "{label}: custom font lost"
        );
        assert!(
            planes(&glass(&mut device)) == page,
            "{label}: open book lost its card font"
        );
    }
}

/// A sample in the open book's own style and size must not dirty its saved
/// page cut or cause a later save to write preview glyphs to the card.
#[test]
fn a_sample_in_the_open_books_style_leaves_nothing_to_save() {
    let card = Card::blank();
    let body = "<p>see the sea.</p>".repeat(120);
    card.put("BOOKS/Sampled.epub", &epub_with_body("Sampled", &body, 17));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put(FIRST, TTF);

    // Open without running draw_letters_ahead so characters present only in
    // TYPE_SAMPLE_TEXT (such as 'B', 'j', 'v') are absent from the page cut.
    let mut device = Device::wake(&card);
    device.app.font_family = FontFamily::Custom;
    device.open_library();
    device.point_at("Sampled.epub");
    device.press_only(app_core::Button::Confirm);
    device.run_queued();
    let _ = glass(&mut device);
    device.metrics.save_letters(&mut device.card);
    drop(device);

    // After wake the saved page cut is clean and the font file is not loaded.
    let mut woken = reading(&card, Some(0));
    let page = planes(&glass(&mut woken));
    let writes = card.disk.writes();
    woken.metrics.save_letters(&mut woken.card);
    assert_eq!(card.disk.writes(), writes);

    // Sampling another line spacing uses the open book's exact (style, px),
    // drawing sample-only letters outside the page cut.
    watch_loads(&card, FIRST);
    woken.sample_type(pick(
        SettingKey::LineSpacing,
        SettingValue::LineSpacing(LineSpacing::Relaxed),
    ));
    let stand_in = planes(&stand_in(&woken));
    assert!(planes(&glass(&mut woken)) != stand_in);
    assert_eq!(
        card.disk.watched_reads(),
        1,
        "sample should have loaded the font for missing sample letters"
    );
    woken.metrics.save_letters(&mut woken.card);
    assert_eq!(card.disk.writes(), writes, "sample dirtied the page cut");

    // Dismissing back to the book restores the original page. (`Device::touch`
    // also settles idle background work, which runs `draw_letters_ahead` once
    // the font file is loaded in RAM, so we assert zero writes above before
    // `settle` runs.)
    woken.sample_type(pick(
        SettingKey::LineSpacing,
        SettingValue::LineSpacing(LineSpacing::Normal),
    ));
    woken.touch(UiAction::DismissReadingOverlay);
    assert!(planes(&glass(&mut woken)) == page);
}
