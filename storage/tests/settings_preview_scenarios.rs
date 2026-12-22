//! End-to-end tests for the portrait BezelKeys Settings typography preview,
//! SD custom font rendering/fallback, and Settings exit/relayout preservation.

mod support;

use app_core::{AppView, Button, FrontButtons, RenderKind};
use display::fb::{FbFrame, Framebuffer};
use display::font::{Alignment, FontFamily, FontSize, FontWeight, LineSpacing};
use proto::font_pack::{
    FONT_PACK_FACE_BOLD, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_FACE_REGULAR,
    FONT_PACK_HEADER_BYTES, FONT_PACK_MAGIC, FONT_PACK_MAX_NAME_BYTES, FONT_PACK_METRIC_BYTES,
    FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL, FONT_PACK_VERSION,
};
use storage::custom_font::{
    draw_settings_preview, CustomPreviewOutcome, DrawOutcome, GlyphCache, MetricCache,
};
#[cfg(feature = "touch-ui")]
use support::literata_pack;
use support::{epub, Card, Device};
use ui::app_render::ui_orientation;
use ui::render::{
    settings_preview_bounds, settings_preview_type, SettingsPreviewBounds, SETTINGS_PREVIEW_TEXT,
};

#[derive(Clone, Copy)]
enum SyntheticGlyphs {
    Normal,
    Oversized,
    Tall,
    Blank,
    Fractional,
}

fn build_synthetic_font_pack(name: &str, identity: u64, glyphs: SyntheticGlyphs) -> Vec<u8> {
    let oversized = matches!(glyphs, SyntheticGlyphs::Oversized);
    let tall = matches!(glyphs, SyntheticGlyphs::Tall);
    let blank = matches!(glyphs, SyntheticGlyphs::Blank);
    let fractional = matches!(glyphs, SyntheticGlyphs::Fractional);
    let (medium_height, medium_baseline) = match glyphs {
        SyntheticGlyphs::Oversized => (250, 220),
        SyntheticGlyphs::Tall => (36, 30),
        _ => (26, 20),
    };
    let specs: &[(u8, u8, u8, u8, u8)] = &[
        // (size_px, style, line_height, baseline, glyph_fill)
        (
            FONT_PACK_SIZE_SMALL,
            FONT_PACK_FACE_REGULAR,
            if oversized { 250 } else { 22 },
            if oversized { 220 } else { 17 },
            0xAA,
        ),
        (
            FONT_PACK_SIZE_MEDIUM,
            FONT_PACK_FACE_REGULAR,
            medium_height,
            medium_baseline,
            0xFF,
        ),
        (
            FONT_PACK_SIZE_MEDIUM,
            FONT_PACK_FACE_BOLD,
            medium_height,
            medium_baseline,
            0xDB,
        ),
        (
            FONT_PACK_SIZE_LARGE,
            FONT_PACK_FACE_REGULAR,
            if oversized { 250 } else { 32 },
            if oversized { 220 } else { 25 },
            0xE7,
        ),
    ];

    let metric_count = 95u32; // Printable ASCII 0x20..=0x7E
    let face_count = specs.len() as u16;
    let face_table_offset = FONT_PACK_HEADER_BYTES as u32;
    let codepoints_offset =
        face_table_offset + u32::from(face_count) * FONT_PACK_FACE_RECORD_BYTES as u32;
    let name_bytes = name.as_bytes();
    let name_len = name_bytes.len().min(FONT_PACK_MAX_NAME_BYTES);
    let name_offset = codepoints_offset;
    let data_offset = name_offset + name_len as u32;

    let metrics_bytes_per_face = metric_count as usize * FONT_PACK_METRIC_BYTES;
    let mut face_records = Vec::new();
    let mut metrics_blob = Vec::new();
    let mut bitmaps_blob = Vec::new();

    let mut cursor = data_offset;
    for &(size_px, style, line_height, baseline, fill) in specs {
        let metrics_offset = cursor;
        cursor += metrics_bytes_per_face as u32;
        let bitmap_offset = cursor;
        let mut face_bitmap_len = 0u32;

        for code in 0x20u8..=0x7Eu8 {
            let (mut width, height, advance_px) = if code == b' ' {
                (0u8, 0u8, (size_px / 4).max(4))
            } else {
                let w = ((size_px / 2) + (code % 3)).min(16);
                let h = if oversized {
                    220
                } else if tall && size_px == FONT_PACK_SIZE_MEDIUM {
                    30
                } else {
                    (size_px * 2 / 3).max(8)
                };
                (w, h, w + 2)
            };
            let advance_fp = if fractional {
                match code {
                    b'a' => {
                        width = 5;
                        88
                    }
                    b'W' => {
                        width = 18;
                        296
                    }
                    b'.' => {
                        width = 3;
                        48
                    }
                    b' ' => 40,
                    _ => u16::from(advance_px) << 4,
                }
            } else {
                u16::from(advance_px) << 4
            };
            let row_bytes = (width as usize).div_ceil(8);
            let len = row_bytes * usize::from(height);
            let offset_in_face = face_bitmap_len;
            for r in 0..usize::from(height) {
                for _ in 0..row_bytes {
                    let pattern = if blank {
                        0
                    } else if r.is_multiple_of(2) {
                        fill
                    } else {
                        !fill | 0x81
                    };
                    bitmaps_blob.push(pattern);
                }
            }
            face_bitmap_len += len as u32;

            let y_offset: i8 = if height == 0 {
                0
            } else if oversized {
                -120
            } else {
                -(height as i8)
            };
            let mut m = [0u8; FONT_PACK_METRIC_BYTES];
            m[0..4].copy_from_slice(&offset_in_face.to_le_bytes());
            m[4..6].copy_from_slice(&(len as u16).to_le_bytes());
            m[6] = width;
            m[7] = height;
            m[8] = 0u8;
            m[9] = y_offset as u8;
            m[10..12].copy_from_slice(&advance_fp.to_le_bytes());
            metrics_blob.extend_from_slice(&m);
        }
        cursor += face_bitmap_len;

        let mut rec = [0u8; FONT_PACK_FACE_RECORD_BYTES];
        rec[0] = size_px;
        rec[1] = style;
        rec[2] = line_height;
        rec[3] = baseline;
        rec[8..12].copy_from_slice(&metrics_offset.to_le_bytes());
        rec[12..16].copy_from_slice(&metric_count.to_le_bytes());
        rec[16..20].copy_from_slice(&bitmap_offset.to_le_bytes());
        rec[20..24].copy_from_slice(&face_bitmap_len.to_le_bytes());
        face_records.extend_from_slice(&rec);
    }

    let total_len = cursor;
    let mut header = [0u8; FONT_PACK_HEADER_BYTES];
    header[0..4].copy_from_slice(FONT_PACK_MAGIC);
    header[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    header[8..12].copy_from_slice(&total_len.to_le_bytes());
    header[12..20].copy_from_slice(&identity.to_le_bytes());
    header[20..22].copy_from_slice(&face_count.to_le_bytes());
    header[22..24].copy_from_slice(&(metric_count as u16).to_le_bytes());
    header[24..26].copy_from_slice(&(name_len as u16).to_le_bytes());
    header[26..28].copy_from_slice(&0b0101u16.to_le_bytes());
    header[28..32].copy_from_slice(&face_table_offset.to_le_bytes());
    header[32..36].copy_from_slice(&codepoints_offset.to_le_bytes());
    header[36..40].copy_from_slice(&name_offset.to_le_bytes());
    header[40..44].copy_from_slice(&data_offset.to_le_bytes());

    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&header);
    out.extend_from_slice(&face_records);
    out.extend_from_slice(&name_bytes[..name_len]);

    // Interleave each face's metrics and bitmaps at the offsets recorded above.
    let mut m_at = 0usize;
    let mut b_at = 0usize;
    for face_idx in 0..usize::from(face_count) {
        let rec_off = face_idx * FONT_PACK_FACE_RECORD_BYTES;
        let b_len = u32::from_le_bytes(
            face_records[rec_off + 20..rec_off + 24]
                .try_into()
                .expect("bitmap len slice"),
        ) as usize;
        out.extend_from_slice(&metrics_blob[m_at..m_at + metrics_bytes_per_face]);
        m_at += metrics_bytes_per_face;
        out.extend_from_slice(&bitmaps_blob[b_at..b_at + b_len]);
        b_at += b_len;
    }
    assert_eq!(out.len(), total_len as usize);
    out
}

/// Set the store in the card's first font pack, with its faces resident.
fn adopt_custom_layout(device: &mut Device) {
    storage::book_build::adopt_layout(
        &mut device.card,
        &mut device.store,
        &mut device.metrics,
        display::font::TypeSettings {
            family: FontFamily::Custom,
            ..display::font::TypeSettings::DEFAULT
        },
        true,
    );
    assert!(device.store.custom_font_available());
}

fn preview_pixels(fb: &Framebuffer, bounds: SettingsPreviewBounds) -> Vec<bool> {
    let w = fb.frame_width();
    let mut out = Vec::new();
    for y in (bounds.rule_y + 1) as usize..=bounds.bottom as usize {
        for x in 0..w {
            out.push(fb.pixel(x, y));
        }
    }
    out
}

fn has_black_pixel_in_rows(fb: &Framebuffer, y0: i16, y1: i16) -> bool {
    let w = fb.frame_width();
    (y0.max(0)..y1.max(0)).any(|y| (0..w).any(|x| !fb.pixel(x, y as usize)))
}

fn render_settings_with_card(
    device: &Device,
    card: &Card,
    metrics: &mut MetricCache,
) -> (Framebuffer, Framebuffer) {
    let req = device.app.render_request(RenderKind::Page);
    let mut fb_fallback = Framebuffer::new();
    fb_fallback.set_frame(FbFrame::Portrait);
    storage::views::render(&mut fb_fallback, req, &device.store);

    let mut fb_card = Framebuffer::new();
    fb_card.set_frame(FbFrame::Portrait);
    storage::views::render(&mut fb_card, req, &device.store);
    if storage::views::settings_custom_preview_on_card(req, &device.store) {
        let mut glyphs = GlyphCache::new();
        card.session(|root| {
            storage::views::overlay_settings_custom_preview_from_root(
                &mut fb_card,
                req,
                &device.store,
                metrics,
                &mut glyphs,
                root,
            );
        });
    }
    (fb_card, fb_fallback)
}

/// A page set in the card's own font is only its cache's once that font is
/// known, so the wake reads the manifest before it loads the page. A font
/// removed while the device slept leaves the page to the open.
#[test]
fn a_wake_loads_a_custom_font_page_ahead_only_while_the_font_is_there() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 4, 1));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &build_synthetic_font_pack("CustomSpec", 0x1234_5678_9ABC_DEF0, SyntheticGlyphs::Normal),
    );
    let mut device = Device::wake(&card);
    device.app.font_family = display::font::FontFamily::Custom;
    device.open_library();
    device.choose("Sample.epub");
    device.turn(3);
    let page = device.app.page;
    device.sleep();

    let woken = Device::wake_into_reading(&card);
    assert_eq!(woken.app.font_family, display::font::FontFamily::Custom);
    assert_eq!((woken.app.view, woken.app.page), (AppView::Reading, page));
    assert_eq!(woken.card.sessions, 1);
    drop(woken);

    card.delete("READER/FONTS/CUSTOM.FNT");
    let mut woken = Device::wake_into_reading(&card);
    woken.settle();
    assert_eq!(
        woken.app.type_settings().family,
        display::font::FontFamily::Literata
    );
    assert_eq!(woken.app.view, AppView::Reading);
    assert!(woken.card.sessions > 1);
}

#[test]
fn portrait_settings_custom_font_preview_draws_sd_pack_and_falls_back_cleanly() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 2, 1));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &build_synthetic_font_pack("CustomSpec", 0x1234_5678_9ABC_DEF0, SyntheticGlyphs::Normal),
    );

    let mut device = Device::wake(&card);
    assert!(device.app.custom_font_available);
    assert_eq!(device.store.font_pack_count(), 1);

    // Home -> Next opens Settings.
    device.press(Button::Next);
    assert_eq!(device.app.view, AppView::Settings);
    assert_eq!(device.app.selection, 0);

    // Cycle Typeface: Literata -> Merriweather -> Custom.
    device.press(Button::Confirm);
    device.press(Button::Confirm);
    assert_eq!(device.app.font_family, FontFamily::Custom);

    let req = device.app.render_request(RenderKind::Page);
    assert!(storage::views::settings_custom_preview_on_card(
        req,
        &device.store
    ));
    let bounds = settings_preview_bounds(ui_orientation(req.orientation), req.frontlight_available)
        .expect("portrait Settings bounds");

    let mut metrics = MetricCache::new();
    let (fb_medium, fb_fallback) = render_settings_with_card(&device, &card, &mut metrics);
    assert_ne!(
        preview_pixels(&fb_medium, bounds),
        preview_pixels(&fb_fallback, bounds),
        "SD CUSTOM.FNT preview must differ from built-in Literata fallback"
    );
    assert!(
        !has_black_pixel_in_rows(
            &fb_medium,
            bounds.bottom + 1,
            fb_medium.frame_height() as i16 - ui::render::PORTRAIT_KEY_STRIP_LIFT
        ),
        "SD custom preview must stay above bottom key strip"
    );

    // Type size -> Large, Type weight -> Heavy, Line spacing -> Relaxed, Alignment -> Left
    // each update the SD preview immediately.
    device.press(Button::Next); // selection 1: Type size
    device.press(Button::Confirm); // Large
    assert_eq!(device.app.font_size, FontSize::Large);
    let (fb_large, _) = render_settings_with_card(&device, &card, &mut metrics);
    assert_ne!(
        preview_pixels(&fb_large, bounds),
        preview_pixels(&fb_medium, bounds),
        "Type size change must update SD custom preview"
    );

    // Return to Medium so Medium+Heavy (Bold face in synthetic pack) is present.
    device.press(Button::Confirm); // Small
    let (fb_small, _) = render_settings_with_card(&device, &card, &mut metrics);
    assert_ne!(
        preview_pixels(&fb_small, bounds),
        preview_pixels(&fb_medium, bounds),
        "Small size must update SD custom preview"
    );
    device.press(Button::Confirm); // Medium

    device.press(Button::Next); // selection 2: Type weight
    device.press(Button::Confirm); // Heavy
    assert_eq!(device.app.font_weight, FontWeight::Heavy);
    let (fb_heavy, _) = render_settings_with_card(&device, &card, &mut metrics);
    assert_ne!(
        preview_pixels(&fb_heavy, bounds),
        preview_pixels(&fb_medium, bounds),
        "Type weight change must update SD custom preview"
    );

    device.press(Button::Next); // selection 3: Line spacing
    device.press(Button::Confirm); // Relaxed
    assert_eq!(device.app.line_spacing, LineSpacing::Relaxed);
    let (fb_relaxed, _) = render_settings_with_card(&device, &card, &mut metrics);
    assert_ne!(
        preview_pixels(&fb_relaxed, bounds),
        preview_pixels(&fb_heavy, bounds),
        "Line spacing change must update SD custom preview"
    );

    device.press(Button::Next); // selection 4: Alignment
    device.press(Button::Confirm); // Left
    assert_eq!(device.app.alignment, Alignment::Left);
    let (fb_left, _) = render_settings_with_card(&device, &card, &mut metrics);
    assert_ne!(
        preview_pixels(&fb_left, bounds),
        preview_pixels(&fb_relaxed, bounds),
        "Alignment change must update SD custom preview"
    );

    // Exercise the actual card overlay in both front-button layouts, including
    // frontlight rows, and require all pixels outside the preview to stay put.
    for frontlight in [false, true] {
        for front_buttons in [FrontButtons::PagesLeft, FrontButtons::PagesRight] {
            device.app.front_buttons = front_buttons;
            device.app.frontlight_available = frontlight;
            let req = device.app.render_request(RenderKind::Page);
            let bounds = settings_preview_bounds(ui_orientation(req.orientation), frontlight)
                .expect("portrait Settings bounds");
            let (custom, fallback) = render_settings_with_card(&device, &card, &mut metrics);
            assert_ne!(
                preview_pixels(&custom, bounds),
                preview_pixels(&fallback, bounds)
            );
            for y in 0..custom.frame_height() {
                for x in 0..custom.frame_width() {
                    if y < bounds.clip_top() as usize
                        || y > bounds.bottom as usize
                        || x < bounds.left as usize
                        || x >= bounds.right as usize
                    {
                        assert_eq!(custom.pixel(x, y), fallback.pixel(x, y));
                    }
                }
            }
        }
    }
    device.app.frontlight_available = req.frontlight_available;

    // With the face metrics warm, search for a refused bitmap read after
    // actual custom ink has been drawn. Mount first so directory/volume
    // reads cannot accidentally satisfy the recovery assertion.
    let req = device.app.render_request(RenderKind::Page);
    let fault_at = (0..128)
        .find(|&reads| {
            let mut partial = Framebuffer::new();
            storage::views::render(&mut partial, req, &device.store);
            let outcome = card.session(|root| {
                let mut glyphs = GlyphCache::new();
                card.disk.refuse_read_in(Some(reads));
                draw_settings_preview(
                    root,
                    &mut partial,
                    &device.store,
                    &mut metrics,
                    &mut glyphs,
                    settings_preview_type(req),
                    bounds,
                    SETTINGS_PREVIEW_TEXT,
                )
            });
            let consumed = !card.disk.read_refusal_armed();
            card.disk.refuse_read_in(None);
            consumed
                && outcome == CustomPreviewOutcome::FailedAfterClear
                && has_black_pixel_in_rows(&partial, bounds.clip_top(), bounds.bottom + 1)
        })
        .expect("a refused bitmap read after partial custom ink");
    let mut fb_io_fail = Framebuffer::new();
    storage::views::render(&mut fb_io_fail, req, &device.store);
    let mut fb_io_fallback = Framebuffer::new();
    storage::views::render(&mut fb_io_fallback, req, &device.store);
    card.session(|root| {
        let mut glyphs = GlyphCache::new();
        card.disk.refuse_read_in(Some(fault_at));
        storage::views::overlay_settings_custom_preview_from_root(
            &mut fb_io_fail,
            req,
            &device.store,
            &mut metrics,
            &mut glyphs,
            root,
        );
        assert!(!card.disk.read_refusal_armed());
    });
    card.disk.refuse_read_in(None);
    let mut fresh_metrics = MetricCache::new();
    assert_eq!(
        fb_io_fail.bytes(),
        fb_io_fallback.bytes(),
        "mid-draw SD error must restore built-in fallback without leaving partial custom ink"
    );

    // Missing CUSTOM.FNT at render time keeps the built-in fallback intact.
    card.delete("READER/FONTS/CUSTOM.FNT");
    let (fb_missing, fb_missing_fallback) =
        render_settings_with_card(&device, &card, &mut fresh_metrics);
    assert_eq!(
        fb_missing.bytes(),
        fb_missing_fallback.bytes(),
        "missing CUSTOM.FNT must leave built-in fallback intact"
    );

    // Oversized custom pack whose glyphs exceed the preview box restores built-in fallback.
    card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &build_synthetic_font_pack("TooTall", 0x9999_0000_0000_0001, SyntheticGlyphs::Oversized),
    );
    let mut device_tall = Device::wake(&card);
    device_tall.press(Button::Next); // Settings
    device_tall.press(Button::Confirm); // Merriweather
    device_tall.press(Button::Confirm); // Custom (Small -> wait, default size is Medium)
    device_tall.press(Button::Next); // Type size
    device_tall.press(Button::Confirm); // Large
    device_tall.press(Button::Confirm); // Small (has Regular face in our pack)
    let mut tall_metrics = MetricCache::new();
    let (fb_tall, fb_tall_fallback) =
        render_settings_with_card(&device_tall, &card, &mut tall_metrics);
    assert_eq!(
        fb_tall.bytes(),
        fb_tall_fallback.bytes(),
        "custom pack with zero fitting lines must fall back to built-in preview"
    );

    #[cfg(feature = "touch-ui")]
    {
        let mut touch_req = req;
        touch_req.input_model = app_core::UiInputModel::TouchFirst;
        assert!(
            !storage::views::settings_custom_preview_on_card(touch_req, &device.store),
            "TouchFirst portrait Settings must not request BezelKeys custom preview"
        );
    }
}

/// Settings previews the pack it shows, whichever pack the open book is set
/// in, and leaves the book's own faces resident.
#[test]
fn preview_draws_the_selected_pack_and_keeps_the_layouts_faces() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 2, 1));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    for (file, name, identity, glyphs) in [
        ("ALPHA.FNT", "Alpha", 0x0A, SyntheticGlyphs::Normal),
        ("BETA.FNT", "Beta", 0x0B, SyntheticGlyphs::Fractional),
    ] {
        card.put_short(
            &format!("READER/FONTS/{file}"),
            &build_synthetic_font_pack(name, identity, glyphs),
        );
    }
    let mut device = Device::wake(&card);
    adopt_custom_layout(&mut device);
    let resident = device.store.custom_font_identity();

    device.press(Button::Next);
    assert_eq!(device.app.view, AppView::Settings);
    let mut metrics = MetricCache::new();
    let mut previews = Vec::new();
    for pack in [0, 1, 0] {
        device.app.font_family = FontFamily::Custom;
        device.app.font_pack = pack;
        let req = device.app.render_request(RenderKind::Page);
        let bounds =
            settings_preview_bounds(ui_orientation(req.orientation), req.frontlight_available)
                .expect("portrait Settings bounds");
        let (drawn, fallback) = render_settings_with_card(&device, &card, &mut metrics);
        let drawn = preview_pixels(&drawn, bounds);
        assert_ne!(
            drawn,
            preview_pixels(&fallback, bounds),
            "pack {pack} draws its own preview"
        );
        previews.push(drawn);
        assert_eq!(device.store.custom_font_identity(), resident);
    }
    assert_ne!(previews[0], previews[1], "two packs, two previews");
    assert_eq!(previews[0], previews[2], "the caches keep the packs apart");
}

#[test]
fn overwide_custom_preview_falls_back_without_leaking_ink() {
    let card = Card::blank();
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    let mut pack =
        build_synthetic_font_pack("TooWide", 0x1234_5678_9ABC_DEF1, SyntheticGlyphs::Normal);
    // Give every ASCII glyph in every face the maximum representable advance.
    // The first word is wider than either panel even with a normal bitmap.
    let face_count = u16::from_le_bytes([pack[20], pack[21]]) as usize;
    for face in 0..face_count {
        let at = FONT_PACK_HEADER_BYTES + face * FONT_PACK_FACE_RECORD_BYTES;
        let metrics_offset = u32::from_le_bytes(pack[at + 8..at + 12].try_into().unwrap()) as usize;
        for glyph in 0..95 {
            let advance = metrics_offset + glyph * FONT_PACK_METRIC_BYTES + 10;
            pack[advance..advance + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        }
    }
    card.put_short("READER/FONTS/CUSTOM.FNT", &pack);
    let mut device = Device::wake(&card);
    device.press(Button::Next);
    device.press(Button::Confirm);
    device.press(Button::Confirm);
    assert_eq!(device.app.font_family, FontFamily::Custom);
    let req = device.app.render_request(RenderKind::Page);
    assert!(storage::views::settings_custom_preview_on_card(
        req,
        &device.store
    ));
    let bounds = settings_preview_bounds(ui_orientation(req.orientation), req.frontlight_available)
        .expect("portrait Settings bounds");
    let mut metrics = MetricCache::new();
    let mut partial = Framebuffer::new();
    storage::views::render(&mut partial, req, &device.store);
    let outcome = card.session(|root| {
        let mut glyphs = GlyphCache::new();
        draw_settings_preview(
            root,
            &mut partial,
            &device.store,
            &mut metrics,
            &mut glyphs,
            settings_preview_type(req),
            bounds,
            SETTINGS_PREVIEW_TEXT,
        )
    });
    assert_eq!(outcome, CustomPreviewOutcome::FailedAfterClear);
    let (custom, fallback) = render_settings_with_card(&device, &card, &mut metrics);
    assert_eq!(custom.bytes(), fallback.bytes());
}

#[test]
fn overlapping_or_blank_custom_preview_restores_fallback() {
    for (name, glyphs, expect_partial_ink) in [
        ("Tall", SyntheticGlyphs::Tall, true),
        ("Blank", SyntheticGlyphs::Blank, false),
    ] {
        let card = Card::blank();
        card.make_short_folder("READER");
        card.make_short_folder("READER/FONTS");
        card.put_short(
            "READER/FONTS/CUSTOM.FNT",
            &build_synthetic_font_pack(name, 0x1234_5678_9ABC_DEF2, glyphs),
        );
        let mut device = Device::wake(&card);
        device.press(Button::Next);
        device.press(Button::Confirm);
        device.press(Button::Confirm);
        assert_eq!(device.app.font_family, FontFamily::Custom);
        assert_eq!(device.app.font_size, FontSize::Medium);
        device.app.line_spacing = LineSpacing::Compact;
        let req = device.app.render_request(RenderKind::Page);
        assert!(storage::views::settings_custom_preview_on_card(
            req,
            &device.store
        ));
        let bounds =
            settings_preview_bounds(ui_orientation(req.orientation), req.frontlight_available)
                .expect("portrait Settings bounds");
        let mut metrics = MetricCache::new();
        let mut partial = Framebuffer::new();
        storage::views::render(&mut partial, req, &device.store);
        let outcome = card.session(|root| {
            let mut glyphs = GlyphCache::new();
            draw_settings_preview(
                root,
                &mut partial,
                &device.store,
                &mut metrics,
                &mut glyphs,
                settings_preview_type(req),
                bounds,
                SETTINGS_PREVIEW_TEXT,
            )
        });
        assert_eq!(outcome, CustomPreviewOutcome::FailedAfterClear, "{name}");
        assert_eq!(
            has_black_pixel_in_rows(&partial, bounds.clip_top(), bounds.bottom + 1),
            expect_partial_ink,
            "{name}: the tall pack must fail after drawing its first line, the blank pack must draw no ink"
        );
        let (custom, fallback) = render_settings_with_card(&device, &card, &mut metrics);
        assert_eq!(custom.bytes(), fallback.bytes(), "{name}: restore fallback");

        if matches!(glyphs, SyntheticGlyphs::Tall) {
            // Thirty-pixel glyphs overlap at a Compact baseline advance of
            // 25 px, but fit at Relaxed's 31 px without changing the spacing.
            device.app.line_spacing = LineSpacing::Relaxed;
            let req = device.app.render_request(RenderKind::Page);
            storage::views::render(&mut partial, req, &device.store);
            let outcome = card.session(|root| {
                let mut glyphs = GlyphCache::new();
                draw_settings_preview(
                    root,
                    &mut partial,
                    &device.store,
                    &mut metrics,
                    &mut glyphs,
                    settings_preview_type(req),
                    bounds,
                    SETTINGS_PREVIEW_TEXT,
                )
            });
            assert_eq!(outcome, CustomPreviewOutcome::Drawn);
            let (custom, fallback) = render_settings_with_card(&device, &card, &mut metrics);
            assert_ne!(custom.bytes(), fallback.bytes());
        }
    }
}

#[test]
fn entering_changing_and_leaving_settings_keeps_book_closed_and_preserves_position() {
    let card = Card::blank();
    card.put("BOOKS/Novel.epub", &epub("Novel", 3, 7));

    let mut device = Device::wake(&card);
    // Open the book from Home and turn several pages.
    device.press(Button::Confirm);
    assert_eq!(device.app.view, AppView::Reading);
    for _ in 0..4 {
        device.press(Button::Next);
    }
    let saved_page = device.app.page;
    assert!(saved_page > 0, "expected reader to advance past page 0");
    let saved_book_id = device.app.book_id;
    let saved_anchor = device
        .store
        .anchor_for_global_page(saved_page)
        .expect("the original page has a logical anchor");

    // Return Home (first Back summons the portrait sheet; second Back leaves Reading),
    // then enter Settings.
    device.press(Button::Back);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Home);
    device.press(Button::Next);
    assert_eq!(device.app.view, AppView::Settings);

    let log_len_entering_settings = device.log.len();
    let old_store_type = device.store.type_settings();

    // Change Typeface, Type size, Type weight, Line spacing, and Alignment.
    device.press(Button::Confirm); // Merriweather
    device.press(Button::Next);
    device.press(Button::Confirm); // Large
    device.press(Button::Next);
    device.press(Button::Confirm); // Heavy
    device.press(Button::Next);
    device.press(Button::Confirm); // Relaxed
    device.press(Button::Next);
    device.press(Button::Confirm); // Left

    assert_eq!(device.app.view, AppView::Settings);
    assert_eq!(device.app.book_id, saved_book_id);
    assert_eq!(device.app.page, saved_page);
    assert!(
        !device.log[log_len_entering_settings..]
            .iter()
            .any(|e| matches!(
                e,
                app_core::LibraryEvent::Loaded { .. }
                    | app_core::LibraryEvent::ChaptersLoaded { .. }
                    | app_core::LibraryEvent::BookOpenFailed { .. }
                    | app_core::LibraryEvent::BookOpenUnreadable { .. }
            )),
        "changing typography in Settings must not open or relayout the book: {:?}",
        &device.log[log_len_entering_settings..]
    );
    assert_eq!(
        device.store.type_settings(),
        old_store_type,
        "store layout must stay unchanged while the book remains closed in Settings"
    );

    // Leaving Settings preserves the book's closed state and saved reading position.
    let log_len_before_exit = device.log.len();
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Home);
    assert_eq!(device.app.page, saved_page);
    assert_eq!(device.log.len(), log_len_before_exit);

    // Reopening the book from Home triggers relayout under the new settings and preserves place.
    device.press(Button::Confirm);
    assert_eq!(device.app.view, AppView::Reading);
    assert!(
        device.log[log_len_before_exit..]
            .iter()
            .any(|e| matches!(e, app_core::LibraryEvent::Loaded { .. })),
        "reopening the book after leaving Settings must run the OpenBook relayout path"
    );
    assert_eq!(device.app.font_family, FontFamily::Merriweather);
    assert_eq!(device.app.font_size, FontSize::Large);
    assert_eq!(device.app.font_weight, FontWeight::Heavy);
    assert_eq!(device.app.line_spacing, LineSpacing::Relaxed);
    assert_eq!(device.app.alignment, Alignment::Left);
    assert_eq!(device.app.page_layout, Some(device.app.layout_stamp()));
    assert_ne!(
        device.app.page, saved_page,
        "the fixture must reflow to a different page number to catch a stale page restore"
    );
    assert!(device.store.holds_global_page(device.app.page));
    assert_eq!(
        device.store.resident_page_containing(saved_anchor),
        Some(device.store.local_page_for_global(device.app.page)),
        "the reflowed page must contain the pre-relayout content anchor"
    );

    // Cold wake also preserves both the new Settings and the reading position.
    device.sleep();
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.font_family, FontFamily::Merriweather);
    assert_eq!(woken.app.font_size, FontSize::Large);
    assert_eq!(woken.app.font_weight, FontWeight::Heavy);
    assert_eq!(woken.app.line_spacing, LineSpacing::Relaxed);
    assert_eq!(woken.app.alignment, Alignment::Left);
    woken.press(Button::Confirm);
    assert_eq!(woken.app.view, AppView::Reading);
    assert!(woken.store.holds_global_page(woken.app.page));
    assert_eq!(
        woken.store.resident_page_containing(saved_anchor),
        Some(woken.store.local_page_for_global(woken.app.page)),
        "the cold-wake page must contain the pre-relayout content anchor"
    );
}

/// Fractional advances can accumulate more than the entire hanging
/// reserve when each word and space starts at a rounded coordinate.
#[test]
fn custom_font_justification_preserves_fractional_advances() {
    use display::font::FontStyle;
    use proto::anchor::ContentAnchor;
    use proto::cache::PageRecord;
    use proto::image::token::{
        encode_inline_image_token, InlineImageToken, INLINE_IMAGE_TOKEN_BYTES,
    };
    use proto::text::{TextAlign, TextRole};

    let card = Card::blank();
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &build_synthetic_font_pack(
            "Fractional",
            0x1234_5678_9ABC_DEF0,
            SyntheticGlyphs::Fractional,
        ),
    );
    let mut device = Device::wake(&card);
    adopt_custom_layout(&mut device);
    let right = device.store.page_box().right;
    let mut token = [0; INLINE_IMAGE_TOKEN_BYTES];
    let image = encode_inline_image_token(
        InlineImageToken {
            slot: 1,
            width: 22,
            height: 20,
        },
        &mut token,
    );
    // Both natural measures are exactly 460 px: the X4 wrap limit.
    // X3 has room to justify them farther, and exercises the same drift.
    for (line, inline) in [
        (format!("W{}.", ["aaaa"; 18].join(" ")), false),
        (format!("{image} W{}.", ["aaaa"; 17].join(" ")), true),
    ] {
        device.store.clear_lines();
        assert!(device.store.push_line_block(
            &line,
            FontStyle::Regular,
            TextRole::Body,
            TextAlign::Justify,
            false,
            ContentAnchor::at(0, 0),
        ));
        device.store.mark_last_block_unindented();
        if inline {
            device.store.mark_last_block_inline_images(20);
        }
        let mut fb = Framebuffer::new();
        fb.set_frame(FbFrame::Portrait);
        let mut metrics = MetricCache::new();
        let mut glyphs = GlyphCache::new();
        let mut images_drawn = 0;
        assert_eq!(
            card.session(|root| storage::custom_font::draw_reading_page_body(
                root,
                &mut fb,
                &device.store,
                &mut metrics,
                &mut glyphs,
                PageRecord {
                    first_block: 0,
                    block_count: 1,
                },
                &mut || true,
                |_, _| images_drawn += 1,
            )),
            DrawOutcome::Complete
        );
        assert_eq!(images_drawn, usize::from(inline));
        let edge = (0..fb.frame_width())
            .rev()
            .find(|&x| (0..100).any(|y| !fb.pixel(x, y)))
            .expect("the custom font draws ink") as i16
            + 1;
        assert!(
            (right - ui::reading::READER_WRAP_SAFETY + 1..=right).contains(&edge),
            "inline={inline}: hung ink ends at {edge}, page edge {right}"
        );
    }
}

/// A justified custom-font line that carries a superscript digit not in the
/// pack draws through the fractional justified path using the raised-digit
/// fallback rather than seeking into the pack at `RAISED_DIGIT_OFFSET`.
#[test]
fn justified_custom_font_line_draws_missing_superscript_digit() {
    use display::font::FontStyle;
    use proto::anchor::ContentAnchor;
    use proto::cache::PageRecord;
    use proto::text::{TextAlign, TextRole};

    let card = Card::blank();
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &build_synthetic_font_pack(
            "Fractional",
            0x1234_5678_9ABC_DEF0,
            SyntheticGlyphs::Fractional,
        ),
    );
    let mut device = Device::wake(&card);
    adopt_custom_layout(&mut device);
    let line = format!("{} note\u{2074}.", ["aaaa"; 15].join(" "));
    device.store.clear_lines();
    assert!(device.store.push_line_block(
        &line,
        FontStyle::Regular,
        TextRole::Body,
        TextAlign::Justify,
        false,
        ContentAnchor::at(0, 0),
    ));
    device.store.mark_last_block_unindented();

    let mut fb = Framebuffer::new();
    fb.set_frame(FbFrame::Portrait);
    let mut metrics = MetricCache::new();
    let mut glyphs = GlyphCache::new();
    assert_eq!(
        card.session(|root| storage::custom_font::draw_reading_page_body(
            root,
            &mut fb,
            &device.store,
            &mut metrics,
            &mut glyphs,
            PageRecord {
                first_block: 0,
                block_count: 1,
            },
            &mut || true,
            |_, _| {},
        )),
        DrawOutcome::Complete,
        "fractional justified line must draw the raised-digit fallback"
    );
    let right = device.store.page_box().right;
    let edge = (0..fb.frame_width())
        .rev()
        .find(|&x| (0..100).any(|y| !fb.pixel(x, y)))
        .expect("the custom font draws ink") as i16
        + 1;
    assert!(
        (right - ui::reading::READER_WRAP_SAFETY..=right).contains(&edge),
        "justified line with raised digit ends at {edge}, page edge {right}"
    );

    let (sup_metric, _) = display::font::raised_digit(0x2074, 20).expect("raised digit metric");
    let sup_advance = ((sup_metric.advance_fp + 8) >> 4) as i16;
    let dot_start = edge - 3;
    let sup_start = dot_start - sup_advance;
    // `'e'` in `Fractional` has a 2px blank trailing advance before `\u{2074}`'s box,
    // so ink inside `[sup_start, dot_start)` can only come from the raised digit.
    let gap_empty = (sup_start - 1..sup_start).all(|x| (0..100).all(|y| fb.pixel(x as usize, y)));
    assert!(gap_empty, "expected advance gap before raised digit box");
    // The synthetic period fills its last row immediately above the baseline.
    let last_ink = |start: i16, end: i16| {
        (0..100)
            .rev()
            .find(|&y| (start..end).any(|x| !fb.pixel(x as usize, y)))
            .expect("glyph must draw ink") as i16
    };
    let baseline = last_ink(dot_start, edge) + 1;
    let digit_bottom = last_ink(sup_start, dot_start) + 1;
    assert!(
        digit_bottom <= baseline - 20 / 3,
        "digit ends at {digit_bottom}, expected a lift of at least 6px above {baseline}"
    );
}

#[test]
fn right_aligned_custom_font_mixed_styles_stay_within_page_right() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 1, 1));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &build_synthetic_font_pack(
            "Fractional",
            0x1234_5678_9ABC_DEF2,
            SyntheticGlyphs::Fractional,
        ),
    );
    let mut device = Device::wake(&card);
    adopt_custom_layout(&mut device);

    let mut line = String::new();
    for i in 0..12 {
        let style = if i % 2 == 0 {
            display::font::FontStyle::Regular
        } else {
            display::font::FontStyle::Bold
        };
        line.push(display::font::STYLE_MARKER);
        line.push(display::font::style_marker_code(style));
        line.push_str("Wa");
    }
    assert!(device.store.push_line_block(
        &line,
        display::font::FontStyle::Regular,
        proto::text::TextRole::Body,
        proto::text::TextAlign::Right,
        true,
        proto::anchor::ContentAnchor::at(0, 0),
    ));
    device.store.mark_last_block_unindented();

    let mut fb = Framebuffer::new();
    fb.set_frame(FbFrame::Portrait);
    let mut metrics = MetricCache::new();
    let mut glyphs = GlyphCache::new();
    assert_eq!(
        card.session(|root| storage::custom_font::draw_reading_page_body(
            root,
            &mut fb,
            &device.store,
            &mut metrics,
            &mut glyphs,
            proto::cache::PageRecord {
                first_block: 0,
                block_count: 1,
            },
            &mut || true,
            |_, _| {},
        )),
        DrawOutcome::Complete,
        "right-aligned mixed-style custom font line must draw"
    );
    let page_box = ui::reading::ReadingBlocks::page_box(&*device.store);
    let right = page_box.right;
    let first_ink = (0..fb.frame_width())
        .find(|&x| (0..100).any(|y| !fb.pixel(x, y)))
        .expect("the custom font draws ink") as i16;
    let edge = (0..fb.frame_width())
        .rev()
        .find(|&x| (0..100).any(|y| !fb.pixel(x, y)))
        .expect("the custom font draws ink") as i16
        + 1;
    assert!(
        (right - 1..=right).contains(&edge) && first_ink > page_box.left + 20,
        "right-aligned custom font line drew {first_ink}..{edge}, expected end at {right}"
    );

    let mut fb_regular = Framebuffer::new();
    fb_regular.set_frame(FbFrame::Portrait);
    let mut metrics_regular = MetricCache::new();
    let reg_line: String = (0..12)
        .map(|_| {
            format!(
                "{}{}Wa",
                display::font::STYLE_MARKER,
                display::font::style_marker_code(display::font::FontStyle::Regular)
            )
        })
        .collect();
    device.store.clear_lines();
    assert!(device.store.push_line_block(
        &reg_line,
        display::font::FontStyle::Regular,
        proto::text::TextRole::Body,
        proto::text::TextAlign::Right,
        true,
        proto::anchor::ContentAnchor::at(0, 0),
    ));
    device.store.mark_last_block_unindented();
    assert_eq!(
        card.session(|root| storage::custom_font::draw_reading_page_body(
            root,
            &mut fb_regular,
            &device.store,
            &mut metrics_regular,
            &mut glyphs,
            proto::cache::PageRecord {
                first_block: 0,
                block_count: 1,
            },
            &mut || true,
            |_, _| {},
        )),
        DrawOutcome::Complete
    );
    let bold_bitmap_differs =
        (0..fb.frame_width()).any(|x| (0..100).any(|y| fb.pixel(x, y) != fb_regular.pixel(x, y)));
    assert!(
        bold_bitmap_differs,
        "bold runs must draw the bold face bitmap rather than regular"
    );
}

#[test]
fn right_aligned_custom_font_inline_image_mixed_styles_stay_within_page_right() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 1, 1));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short(
        "READER/FONTS/CUSTOM.FNT",
        &build_synthetic_font_pack(
            "Fractional",
            0x1234_5678_9ABC_DEF3,
            SyntheticGlyphs::Fractional,
        ),
    );
    let mut device = Device::wake(&card);
    adopt_custom_layout(&mut device);

    let mut token_buf = [0u8; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
    let image = proto::image::token::encode_inline_image_token(
        proto::image::token::InlineImageToken {
            slot: 1,
            width: 12,
            height: 12,
        },
        &mut token_buf,
    );
    let mut line = String::from(image);
    for i in 0..12 {
        let style = if i % 2 == 0 {
            display::font::FontStyle::Regular
        } else {
            display::font::FontStyle::Bold
        };
        line.push(display::font::STYLE_MARKER);
        line.push(display::font::style_marker_code(style));
        line.push_str("Wa");
    }
    assert!(device.store.push_line_block(
        &line,
        display::font::FontStyle::Regular,
        proto::text::TextRole::Body,
        proto::text::TextAlign::Right,
        true,
        proto::anchor::ContentAnchor::at(0, 0),
    ));
    device.store.mark_last_block_inline_images(12);
    device.store.mark_last_block_unindented();

    let page_box = ui::reading::ReadingBlocks::page_box(&*device.store);
    let right = page_box.right;
    let mut fb = Framebuffer::new();
    fb.set_frame(FbFrame::Portrait);
    let mut metrics = MetricCache::new();
    let mut glyphs = GlyphCache::new();
    let mut image_x = None;
    assert_eq!(
        card.session(|root| storage::custom_font::draw_reading_page_body(
            root,
            &mut fb,
            &device.store,
            &mut metrics,
            &mut glyphs,
            proto::cache::PageRecord {
                first_block: 0,
                block_count: 1,
            },
            &mut || true,
            |_, placed| {
                image_x = Some(placed.x);
                assert!(
                    placed.x > page_box.left + 20 && placed.x + placed.width as i16 <= right,
                    "custom-font inline image out of bounds: x={} width={}",
                    placed.x,
                    placed.width
                );
            },
        )),
        DrawOutcome::Complete,
        "right-aligned mixed-style custom font inline-image line must draw"
    );
    assert!(image_x.is_some());
    let edge = (0..fb.frame_width())
        .rev()
        .find(|&x| (0..100).any(|y| !fb.pixel(x, y)))
        .expect("the custom font draws ink") as i16
        + 1;
    assert!(
        (right - 1..=right).contains(&edge),
        "right-aligned custom font inline-image line ends at {edge}, page edge {right}"
    );

    let mut fb_regular = Framebuffer::new();
    fb_regular.set_frame(FbFrame::Portrait);
    let mut metrics_regular = MetricCache::new();
    let mut reg_line = String::from(image);
    for _ in 0..12 {
        reg_line.push(display::font::STYLE_MARKER);
        reg_line.push(display::font::style_marker_code(
            display::font::FontStyle::Regular,
        ));
        reg_line.push_str("Wa");
    }
    device.store.clear_lines();
    assert!(device.store.push_line_block(
        &reg_line,
        display::font::FontStyle::Regular,
        proto::text::TextRole::Body,
        proto::text::TextAlign::Right,
        true,
        proto::anchor::ContentAnchor::at(0, 0),
    ));
    device.store.mark_last_block_inline_images(12);
    device.store.mark_last_block_unindented();
    assert_eq!(
        card.session(|root| storage::custom_font::draw_reading_page_body(
            root,
            &mut fb_regular,
            &device.store,
            &mut metrics_regular,
            &mut glyphs,
            proto::cache::PageRecord {
                first_block: 0,
                block_count: 1,
            },
            &mut || true,
            |_, _| {},
        )),
        DrawOutcome::Complete
    );
    let bold_bitmap_differs =
        (0..fb.frame_width()).any(|x| (0..100).any(|y| fb.pixel(x, y) != fb_regular.pixel(x, y)));
    assert!(
        bold_bitmap_differs,
        "bold runs next to inline image must draw bold bitmaps rather than regular"
    );
}

/// A touch device reading a three-chapter book, with a font pack on the card
/// and the reader some pages in.
#[cfg(feature = "touch-ui")]
fn touch_reader(card: &Card) -> Device {
    let pack = build_synthetic_font_pack("Sampled", 0x5A3B_1E00, SyntheticGlyphs::Normal);
    touch_reader_with_pack(card, &pack)
}

#[cfg(feature = "touch-ui")]
fn touch_reader_with_pack(card: &Card, pack: &[u8]) -> Device {
    use app_core::touch::UiAction;
    card.put("BOOKS/Novel.epub", &epub("Novel", 3, 7));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short("READER/FONTS/CUSTOM.FNT", pack);
    let mut device = Device::wake(card);
    device.app = device
        .app
        .with_input_model(app_core::UiInputModel::TouchFirst);
    device.touch(UiAction::OpenView(AppView::Reading));
    for _ in 0..4 {
        device.touch(UiAction::PageNext);
    }
    assert_eq!(device.app.page, 4);
    device
}

#[cfg(feature = "touch-ui")]
fn pick(key: app_core::SettingKey, value: app_core::SettingValue) -> app_core::touch::UiAction {
    app_core::touch::UiAction::SetSetting { key, value }
}

/// The frame on screen, with a card face drawn as the firmware draws it.
#[cfg(feature = "touch-ui")]
fn draw_sample(device: &Device, card: &Card, metrics: &mut MetricCache) -> Framebuffer {
    let request = device.app.render_request(RenderKind::Page);
    let mut fb = Framebuffer::new();
    storage::views::render(&mut fb, request, &device.store);
    card.session(|root| {
        storage::views::overlay_settings_custom_preview_from_root(
            &mut fb,
            request,
            &device.store,
            metrics,
            &mut GlyphCache::new(),
            root,
        );
    });
    fb
}

/// The sample's own pixels. The sheet below it names the choice, so it
/// changes with every tap.
#[cfg(feature = "touch-ui")]
fn sample_pixels(device: &Device, fb: &Framebuffer) -> Vec<bool> {
    let bounds = ui::app_render::type_sample_bounds(device.app.render_request(RenderKind::Page));
    (bounds.top.max(0) as usize..bounds.bottom as usize)
        .flat_map(|y| (0..fb.frame_width()).map(move |x| (x, y)))
        .map(|(x, y)| fb.pixel(x, y))
        .collect()
}

#[cfg(feature = "touch-ui")]
fn text_reloads(device: &Device) -> usize {
    let replaced = |event: &&app_core::LibraryEvent| {
        matches!(
            event,
            app_core::LibraryEvent::Loaded {
                text_replaced: true,
                ..
            }
        )
    };
    device.log.iter().filter(replaced).count()
}

#[cfg(feature = "touch-ui")]
#[test]
fn type_samples_leave_the_book_alone_until_the_sheet_closes() {
    use app_core::{touch::UiAction, SettingKey, SettingValue};

    let card = Card::blank();
    let mut device = touch_reader(&card);
    let anchor = device.store.anchor_for_global_page(4).unwrap();
    let opened_with = device.app.type_settings();
    let (writes, reloads) = (card.disk.writes(), text_reloads(&device));

    // Passing over fonts and sizes writes nothing and keeps the book as it is.
    let family = |family| pick(SettingKey::FontFamily, SettingValue::FontFamily(family));
    let size = |size| pick(SettingKey::FontSize, SettingValue::FontSize(size));
    for choice in [
        family(FontFamily::Merriweather),
        family(FontFamily::Custom),
        size(FontSize::Large),
        size(FontSize::Medium),
        family(FontFamily::Literata),
    ] {
        device.sample_type(choice);
        assert_eq!(device.app.type_settings(), opened_with);
        assert_eq!(device.store.type_settings(), opened_with);
    }
    // Back at the type the sheet opened with, closing it costs nothing.
    device.touch(UiAction::DismissReadingOverlay);
    assert_eq!(device.app.page, 4);
    assert_eq!(card.disk.writes(), writes);
    assert_eq!(text_reloads(&device), reloads);

    // Several choices make one new layout, at the place the reader was.
    device.sample_type(family(FontFamily::Merriweather));
    device.sample_type(family(FontFamily::Custom));
    device.sample_type(size(FontSize::Large));
    assert_eq!(card.disk.writes(), writes);
    device.touch(UiAction::DismissReadingOverlay);
    assert_eq!(text_reloads(&device), reloads + 1);
    assert_eq!(device.store.type_settings(), device.app.type_settings());
    assert_eq!(device.app.font_family, FontFamily::Custom);
    assert_eq!(device.app.font_size, FontSize::Large);
    assert!(device.app.reading_overlay.is_none());
    let page = device.app.page;
    assert!(device.store.anchor_for_global_page(page).unwrap() <= anchor);
    assert!(device.store.anchor_for_global_page(page + 1).unwrap() > anchor);

    // The choice and the place outlive the power-on.
    device.sleep();
    let mut rebooted = Device::wake(&card);
    rebooted.app = rebooted
        .app
        .with_input_model(app_core::UiInputModel::TouchFirst);
    assert_eq!(rebooted.app.font_family, FontFamily::Custom);
    assert_eq!(rebooted.app.font_size, FontSize::Large);
    rebooted.touch(UiAction::OpenView(AppView::Reading));
    assert_eq!(rebooted.app.page, page);
}

/// The Settings link takes the choice along, and the book opens in it at the
/// place the reader left, also after a sleep in between.
#[cfg(feature = "touch-ui")]
#[test]
fn leaving_the_type_sheet_by_settings_keeps_the_choice_and_the_place() {
    use app_core::{touch::UiAction, SettingKey, SettingValue};

    for sleeps in [false, true] {
        let card = Card::blank();
        let mut device = touch_reader(&card);
        let anchor = device.store.anchor_for_global_page(4).unwrap();
        device.sample_type(pick(
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        ));
        assert!(
            device.task.pending_progress.is_some(),
            "the page must still be unsaved"
        );
        device.touch(UiAction::OpenView(AppView::Settings));
        assert_eq!(device.app.view, AppView::Settings);
        assert_eq!(device.app.font_size, FontSize::Large);
        if sleeps {
            device.sleep();
            device = Device::wake(&card);
            device.app = device
                .app
                .with_input_model(app_core::UiInputModel::TouchFirst);
            assert_eq!(device.app.font_size, FontSize::Large);
            device.touch(UiAction::OpenView(AppView::Reading));
        } else {
            device.touch(UiAction::Back);
        }
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.store.type_settings().size, FontSize::Large);
        let page = device.app.page;
        assert!(device.store.anchor_for_global_page(page).unwrap() <= anchor);
        assert!(device.store.anchor_for_global_page(page + 1).unwrap() > anchor);
    }
}

#[cfg(feature = "touch-ui")]
#[test]
fn type_sample_draws_each_choice_and_falls_back_when_the_card_fails() {
    use app_core::{DisplayOrientation, SettingKey, SettingValue};

    let card = Card::blank();
    let mut device = touch_reader(&card);
    let family = |family| pick(SettingKey::FontFamily, SettingValue::FontFamily(family));
    for orientation in [
        DisplayOrientation::PortraitButtonsLeft,
        DisplayOrientation::LandscapeButtonsBottom,
    ] {
        device.app.orientation = orientation;
        // Lay the book out for this orientation. A choice that goes back to
        // the page's own type shows the page.
        device.choose_type(family(FontFamily::Merriweather));
        device.choose_type(family(FontFamily::Literata));
        let mut metrics = MetricCache::new();
        assert!(!sample_pixels(&device, &Framebuffer::new()).contains(&false));
        let mut last = Vec::new();
        for choice in [
            family(FontFamily::Merriweather),
            family(FontFamily::Literata),
            pick(
                SettingKey::LineSpacing,
                SettingValue::LineSpacing(LineSpacing::Relaxed),
            ),
            pick(
                SettingKey::LineSpacing,
                SettingValue::LineSpacing(LineSpacing::Normal),
            ),
            family(FontFamily::Custom),
        ] {
            device.sample_type(choice);
            let request = device.app.render_request(RenderKind::Page);
            assert_eq!(
                storage::views::settings_custom_preview_on_card(request, &device.store),
                request.font_family == FontFamily::Custom
            );
            let sample = sample_pixels(&device, &draw_sample(&device, &card, &mut metrics));
            // A clear pixel is ink.
            assert!(sample.contains(&false), "{choice:?} drew no ink");
            assert!(sample != last, "{choice:?} changed nothing");
            last = sample;
        }

        // The card face stays above the sheet, and a refused read leaves the
        // built-in stand-in with no partial ink.
        let request = device.app.render_request(RenderKind::Page);
        let bounds = ui::app_render::type_sample_bounds(request);
        let mut stand_in = Framebuffer::new();
        storage::views::render(&mut stand_in, request, &device.store);
        let sampled = draw_sample(&device, &card, &mut metrics);
        assert_ne!(sampled.bytes(), stand_in.bytes());
        for y in bounds.bottom as usize + 1..sampled.frame_height() {
            for x in 0..sampled.frame_width() {
                assert_eq!(sampled.pixel(x, y), stand_in.pixel(x, y));
            }
        }
        let mut refused = 0;
        for reads in 0..64 {
            let mut fb = Framebuffer::new();
            storage::views::render(&mut fb, request, &device.store);
            card.session(|root| {
                card.disk.refuse_read_in(Some(reads));
                storage::views::overlay_settings_custom_preview_from_root(
                    &mut fb,
                    request,
                    &device.store,
                    &mut metrics,
                    &mut GlyphCache::new(),
                    root,
                );
            });
            let armed = card.disk.read_refusal_armed();
            card.disk.refuse_read_in(None);
            if !armed {
                refused += 1;
                assert_eq!(fb.bytes(), stand_in.bytes(), "read {reads}");
            }
        }
        assert!(refused > 1);
        device.touch(app_core::touch::UiAction::DismissReadingOverlay);
        device.sample_type(family(FontFamily::Literata));
        device.touch(app_core::touch::UiAction::DismissReadingOverlay);
    }
}

/// The sample must look like the page that follows it, so a card face is
/// kerned in it. The pack holds the built-in Literata, which the built-in
/// sample draws with the page's own code.
#[cfg(feature = "touch-ui")]
#[test]
fn a_card_faces_type_sample_is_kerned_like_the_page() {
    use app_core::{SettingKey, SettingValue};

    let sample = |kerned| {
        let card = Card::blank();
        let pack = literata_pack("Literata Pack", 0x5A3B_1E01, kerned);
        let mut device = touch_reader_with_pack(&card, &pack);
        let family = |family| pick(SettingKey::FontFamily, SettingValue::FontFamily(family));
        let left = SettingValue::Alignment(display::font::Alignment::Left);
        device.sample_type(pick(SettingKey::Alignment, left));
        let mut metrics = MetricCache::new();
        let built_in = draw_sample(&device, &card, &mut metrics);
        device.sample_type(family(FontFamily::Custom));
        let request = device.app.render_request(RenderKind::Page);
        assert!(storage::views::settings_custom_preview_on_card(
            request,
            &device.store
        ));
        let custom = draw_sample(&device, &card, &mut metrics);
        let (custom, built_in) = (
            sample_pixels(&device, &custom),
            sample_pixels(&device, &built_in),
        );
        custom.iter().zip(&built_in).filter(|(a, b)| a != b).count()
    };
    assert_eq!(sample(true), 0);
    assert!(sample(false) > 0);
}

/// A pack as the shelf page sends one, with a digest that matches.
fn uploadable_pack(name: &str) -> Vec<u8> {
    use proto::font_pack::{FontPackHasher, FONT_PACK_CODEPOINT_COUNT};
    let mut pack = build_synthetic_font_pack(name, 0, SyntheticGlyphs::Normal);
    pack[22..24].copy_from_slice(&FONT_PACK_CODEPOINT_COUNT.to_le_bytes());
    let mut hasher = FontPackHasher::default();
    hasher.update(&pack);
    pack[12..20].copy_from_slice(&hasher.finish().to_le_bytes());
    pack
}

fn upload_font(card: &Card, pack: &[u8]) {
    card.session(|root| {
        let mut upload =
            upload_store::font_slot::FontUpload::begin(root, pack.len() as u32).expect("begin");
        for chunk in pack.chunks(4096) {
            upload.write(chunk).expect("write");
        }
        assert_eq!(
            upload.install(root).expect("install"),
            upload_store::font_slot::InstallStatus::Installed
        );
    });
}

/// Upload a font, read in it, then remove it from the shelf page. The next
/// start is in Literata, on the page that holds the reader's place.
#[test]
fn removing_the_font_in_use_falls_back_and_keeps_the_place() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 6, 1));
    upload_font(&card, &uploadable_pack("Uploaded"));

    let mut device = Device::wake(&card);
    assert!(device.app.custom_font_available);
    device.app.font_family = FontFamily::Custom;
    device.open_library();
    device.choose("Sample.epub");
    device.settle();
    device.turn(device.app.sd_page_count / 2);
    assert_eq!(device.store.type_settings().family, FontFamily::Custom);
    let place = device
        .store
        .anchor_for_global_page(device.app.page)
        .expect("the page is resident");
    assert!(device.app.page > 0);
    device.sleep();

    card.session(|root| upload_store::font_slot::remove(root).expect("remove"));

    let mut device = Device::wake(&card);
    assert!(!device.app.custom_font_available);
    assert_eq!(device.app.font_family, FontFamily::Literata);
    if device.app.view != AppView::Reading {
        device.press(Button::Confirm);
    }
    device.settle();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(device.store.type_settings().family, FontFamily::Literata);
    let page = device.app.page;
    let starts_at = device.store.anchor_for_global_page(page).expect("resident");
    assert!(starts_at <= place, "{starts_at:?} is past {place:?}");
    device.turn(1);
    let next = device.store.anchor_for_global_page(page + 1).expect("next");
    assert!(place < next, "{place:?} is not on the page before {next:?}");
}

/// Power lost after the pack was checked and before it took its place.
#[test]
fn a_font_swap_that_lost_power_finishes_at_the_next_start() {
    let card = Card::blank();
    upload_font(&card, &uploadable_pack("Old"));
    let pack = uploadable_pack("New");
    card.put_short("READER/FONTS/CUSTOM.NEW", &pack);

    let device = Device::wake(&card);
    assert!(device.app.custom_font_available);
    assert_eq!(card.read("READER/FONTS/CUSTOM.FNT"), Some(pack));
    assert_eq!(card.list("READER/FONTS"), ["CUSTOM.FNT"]);
}

/// Sleep with the pack at `pack` chosen, and give back its identity.
fn choose_pack(card: &Card, pack: u8) -> u64 {
    let mut device = Device::wake(card);
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = pack;
    device.open_library();
    device.choose("Sample.epub");
    device.settle();
    assert_eq!(device.store.type_settings().pack, pack);
    let identity = device.store.font_pack_identity(pack);
    device.sleep();
    identity
}

fn chosen_pack(device: &Device) -> Option<u64> {
    (device.app.font_family == FontFamily::Custom)
        .then(|| device.store.font_pack_identity(device.app.font_pack))
}

/// The page changes `CUSTOM.FNT` and no other pack, wherever it lists.
#[test]
fn the_shelf_page_leaves_other_packs_and_the_choice_of_one_alone() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 6, 1));
    let other = uploadable_pack("Other");
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short("READER/FONTS/OTHER.FNT", &other);
    let chosen = choose_pack(&card, 0);

    upload_font(&card, &uploadable_pack("Uploaded"));
    let device = Device::wake(&card);
    assert_eq!(device.app.font_packs(), 2);
    assert_eq!(device.app.font_pack, 1, "CUSTOM.FNT is listed first");
    assert_eq!(chosen_pack(&device), Some(chosen));
    drop(device);

    card.session(|root| upload_store::font_slot::remove(root).expect("remove"));
    let device = Device::wake(&card);
    assert_eq!(chosen_pack(&device), Some(chosen));
    assert_eq!(card.read("READER/FONTS/OTHER.FNT"), Some(other));
}

/// The chosen font was sent again and power went between the two names. A
/// card that then refuses to finish the swap has not removed the font.
#[test]
fn a_swap_the_card_will_not_finish_keeps_the_chosen_font() {
    let card = Card::blank();
    card.put("BOOKS/Sample.epub", &epub("Sample", 6, 1));
    let pack = uploadable_pack("Uploaded");
    upload_font(&card, &pack);
    let chosen = choose_pack(&card, 0);
    card.delete("READER/FONTS/CUSTOM.FNT");
    card.put_short("READER/FONTS/CUSTOM.NEW", &pack);

    card.disk.refuse_next_writes(u32::MAX);
    let device = Device::wake(&card);
    card.disk.refuse_next_writes(0);
    assert_eq!(chosen_pack(&device), None, "nothing to draw it with yet");
    assert_eq!(device.store.unlisted_font_pack(), Some(chosen));
    device.sleep();

    let device = Device::wake(&card);
    assert_eq!(chosen_pack(&device), Some(chosen));
    assert_eq!(card.list("READER/FONTS"), ["CUSTOM.FNT"]);
}
