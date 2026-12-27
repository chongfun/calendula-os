#![cfg(feature = "touch-ui")]

mod support;

use app_core::touch::{UiAction, MAX_HIT_TARGETS};
use app_core::{
    AppView, DisplayOrientation, InputEvent, LibraryEvent, ReaderSource, ReadingOverlay,
    RenderKind, SettingKey, SettingValue, TouchHomeContinue, UiInputModel,
};
use display::fb::Framebuffer;
use display::font::FontFamily;
use proto::font_pack::{
    FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_HEADER_BYTES, FONT_PACK_MAGIC, FONT_PACK_MAX_NAME_BYTES,
    FONT_PACK_VERSION,
};
use support::{epub, epub_shaped, Card, Device};
use ui::hit_map::HitMap;

fn touch_device(card: &Card) -> Device {
    let mut device = Device::wake(card);
    device.app = device.app.with_input_model(UiInputModel::TouchFirst);
    device.app.frontlight_available = true;
    device
}

fn minimal_font_pack(name: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let name_len = name_bytes.len().min(FONT_PACK_MAX_NAME_BYTES);
    let face_table_offset = FONT_PACK_HEADER_BYTES as u32;
    let codepoints_offset = face_table_offset + FONT_PACK_FACE_RECORD_BYTES as u32;
    let name_offset = codepoints_offset;
    let data_offset = name_offset + name_len as u32;
    let total_len = data_offset;

    let mut header = [0u8; FONT_PACK_HEADER_BYTES];
    header[0..4].copy_from_slice(FONT_PACK_MAGIC);
    header[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    header[8..12].copy_from_slice(&total_len.to_le_bytes());
    header[12..20].copy_from_slice(&1u64.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes());
    header[22..24].copy_from_slice(&0u16.to_le_bytes());
    header[24..26].copy_from_slice(&(name_len as u16).to_le_bytes());
    header[26..28].copy_from_slice(&0u16.to_le_bytes());
    header[28..32].copy_from_slice(&face_table_offset.to_le_bytes());
    header[32..36].copy_from_slice(&codepoints_offset.to_le_bytes());
    header[36..40].copy_from_slice(&name_offset.to_le_bytes());
    header[40..44].copy_from_slice(&data_offset.to_le_bytes());

    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&header);
    out.extend_from_slice(&[0u8; FONT_PACK_FACE_RECORD_BYTES]);
    out.extend_from_slice(&name_bytes[..name_len]);
    out
}

fn render_and_assert_invariants(device: &Device, label: &str) -> HitMap {
    let mut fb = Framebuffer::new();
    let mut hit_map = HitMap::EMPTY;
    let request = device.app.render_request(RenderKind::Page);
    storage::views::render_with_hit_map(&mut fb, request, &device.store, &mut hit_map);
    assert!(!hit_map.overflowed(), "{label}: hit map overflowed");
    assert!(
        hit_map.len() <= MAX_HIT_TARGETS,
        "{label}: target count {} exceeded {MAX_HIT_TARGETS}",
        hit_map.len()
    );
    for (i, t) in hit_map.targets().iter().enumerate() {
        assert!(
            t.bounds.x + t.bounds.w <= hit_map.frame_width
                && t.bounds.y + t.bounds.h <= hit_map.frame_height,
            "{label}: target {i} {:?} out of {}x{}",
            t.bounds,
            hit_map.frame_width,
            hit_map.frame_height
        );
        if t.tap.is_some() || t.long_press.is_some() {
            assert!(
                t.bounds.w >= 56 && t.bounds.h >= 56,
                "{label}: target {i} {:?} smaller than 56x56",
                t.bounds
            );
            if t.bounds.y == 0
                && matches!(t.tap, Some(UiAction::Back | UiAction::DismissLibraryModal))
            {
                assert!(
                    t.bounds.w >= 64 && t.bounds.h >= 56,
                    "{label}: header back {i} {:?} smaller than 64x56",
                    t.bounds
                );
            }
        }
        assert!(
            !matches!(t.tap, Some(UiAction::LegacyButton(_)))
                && !matches!(t.long_press, Some(UiAction::LegacyButton(_))),
            "{label}: LegacyButton emitted in TouchFirst mode"
        );
        for other in hit_map.targets().iter().skip(i + 1) {
            let ax1 = t.bounds.x + t.bounds.w;
            let ay1 = t.bounds.y + t.bounds.h;
            let bx1 = other.bounds.x + other.bounds.w;
            let by1 = other.bounds.y + other.bounds.h;
            assert!(
                !(t.bounds.x < bx1
                    && ax1 > other.bounds.x
                    && t.bounds.y < by1
                    && ay1 > other.bounds.y),
                "{label}: overlap between {:?} and {:?}",
                t.bounds,
                other.bounds
            );
        }
    }
    hit_map
}

#[test]
fn touch_shell_renders_all_views_through_real_storage_and_propagates_custom_font() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 4, 1));
    card.put("BOOKS/Shelf/Beta.epub", &epub("Beta", 3, 2));
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    card.put_short("READER/FONTS/CUSTOM.FNT", &minimal_font_pack("Custom"));

    let mut device = touch_device(&card);
    assert!(
        device.app.custom_font_available,
        "wake should propagate READER/FONTS/CUSTOM.FNT availability"
    );
    let home_map = render_and_assert_invariants(&device, "Home");
    assert!(home_map
        .targets()
        .iter()
        .any(|t| t.tap == Some(UiAction::OpenView(AppView::Library))));

    // Library root
    device.touch(UiAction::OpenView(AppView::Library));
    assert_eq!(device.app.view, AppView::Library);
    let lib_map = render_and_assert_invariants(&device, "Library root");
    assert!(lib_map.targets().iter().any(|t| {
        matches!(
            t.tap,
            Some(UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false
            })
        )
    }));

    // Enter folder ("Shelf/" is row 1), render nested folder view with "up" footer target
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 1,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.library_depth, 1);
    let folder_map = render_and_assert_invariants(&device, "Library folder");
    assert!(folder_map
        .targets()
        .iter()
        .any(|t| t.tap == Some(UiAction::Back)));

    // Open book inside folder
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);
    let reading_map = render_and_assert_invariants(&device, "Reading");
    assert!(reading_map
        .targets()
        .iter()
        .any(|t| t.tap == Some(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub))));

    // Imprint TouchHub overlay & Contents view
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let sheet_map = render_and_assert_invariants(&device, "Reading TouchHub");
    // The storage render path carries the hub's light rows and both tracks.
    assert_eq!(sheet_map.len(), 15);
    let tracks = sheet_map.light_tracks();
    for (side, track) in [
        (
            app_core::touch::EdgeSide::BrightnessTrack,
            tracks.brightness,
        ),
        (app_core::touch::EdgeSide::WarmthTrack, tracks.warmth),
    ] {
        assert!(sheet_map.has_light_track(side));
        assert!(
            sheet_map.swallows_swipe_at(app_core::touch::TouchPoint::new(
                track.x + track.w / 2,
                track.y + track.h / 2,
            ))
        );
    }
    device.touch(UiAction::OpenView(AppView::Chapters));
    assert_eq!(device.app.view, AppView::Chapters);
    render_and_assert_invariants(&device, "Contents");

    // Settings with and without custom_font_available
    device.touch(UiAction::Back);
    device.touch(UiAction::Home);
    device.touch(UiAction::OpenView(AppView::Settings));
    // From Merriweather, the next font step offers Custom iff custom_font_available is true.
    device.touch(UiAction::SetSetting {
        key: SettingKey::FontFamily,
        value: SettingValue::FontFamily(FontFamily::Merriweather),
    });
    device.app = device.app.apply_library_event(
        app_core::ReducerContext::new(1, 4),
        LibraryEvent::CustomFont {
            count: 0,
            kept: 0,
            list: 0,
        },
    );
    let no_custom_map = render_and_assert_invariants(&device, "Settings without custom");
    assert!(!no_custom_map.targets().iter().any(|t| matches!(
        t.tap,
        Some(UiAction::SetSetting {
            key: SettingKey::FontFamily,
            value: SettingValue::FontFamily(FontFamily::Custom),
        })
    )));

    device.app = device.app.apply_library_event(
        app_core::ReducerContext::new(1, 4),
        LibraryEvent::CustomFont {
            count: 1,
            kept: 1,
            list: 0,
        },
    );
    let custom_map = render_and_assert_invariants(&device, "Settings with custom");
    assert!(custom_map.targets().iter().any(|t| matches!(
        t.tap,
        Some(UiAction::SetSetting {
            key: SettingKey::FontFamily,
            value: SettingValue::FontFamily(FontFamily::Custom),
        })
    )));

    // Wireless screen
    device.touch(UiAction::Home);
    device.touch(UiAction::OpenView(AppView::Wireless));
    render_and_assert_invariants(&device, "Wireless");
}

#[test]
fn touch_fenced_library_and_settings_return_preserves_exact_page_zero_and_relayout_reanchors() {
    let card = Card::blank();
    card.put("BOOKS/Story.epub", &epub("Story", 4, 10));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.page, 0);

    // Returning from Settings on page 0 keeps exact page 0 instead of falling back to resume.
    device.touch(UiAction::OpenView(AppView::Settings));
    device.touch(UiAction::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.page, 0);

    // Advance several pages, then verify fenced return from Library & Settings preserves exact position.
    device.touch(UiAction::PageNext);
    device.touch(UiAction::PageNext);
    device.touch(UiAction::PageNext);
    let mid_page = device.app.page;
    assert!(mid_page >= 3);

    device.touch(UiAction::OpenView(AppView::Library));
    assert_eq!(device.app.view, AppView::Library);
    device.touch(UiAction::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.page, mid_page);

    let chapter_before = device.app.chapter;
    let anchor_before = device
        .store
        .anchor_for_global_page(mid_page)
        .expect("the original page has a logical anchor");

    // Change FontSize::Large & LandscapeButtonsBottom in Settings, then return to Reading -> re-anchors!
    device.touch(UiAction::OpenView(AppView::Settings));
    device.touch(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(display::font::FontSize::Large),
    });
    device.touch(UiAction::SetSetting {
        key: SettingKey::Orientation,
        value: SettingValue::Orientation(DisplayOrientation::LandscapeButtonsBottom),
    });
    device.touch(UiAction::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(
        device.app.orientation,
        DisplayOrientation::LandscapeButtonsBottom
    );
    assert_eq!(device.app.chapter, chapter_before);
    let local_page = device.store.local_page_for_global(device.app.page);
    assert_eq!(
        device.store.resident_page_containing(anchor_before),
        Some(local_page),
        "the reflowed page must contain the pre-relayout content anchor"
    );
    assert!(device.store.holds_global_page(device.app.page));
}

#[test]
fn touch_home_retry_reopens_live_unreadable_book() {
    let card = Card::blank();
    card.put("BOOKS/Retry.epub", &epub("Retry", 3, 11));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let book = device.app.book_id;
    device.touch(UiAction::Home);
    // A failed relayout retains the identity but marks the page unreadable.
    device.app.unreadable_book = Some(book);
    assert_eq!(
        device.app.touch_home_continue(),
        TouchHomeContinue::RetryBook
    );
    let map = render_and_assert_invariants(&device, "Home retry");
    let action = UiAction::OpenView(AppView::Reading);
    let target = map
        .targets()
        .iter()
        .find(|t| t.tap == Some(action))
        .unwrap();
    let point = app_core::touch::TouchPoint::new(
        target.bounds.x + target.bounds.w / 2,
        target.bounds.y + target.bounds.h / 2,
    );
    let app_core::touch::HitResult::Target(hit) = map.hit_test(point) else {
        panic!("retry hit target missing");
    };
    assert_eq!(hit.tap, Some(action));
    assert!(map
        .targets()
        .iter()
        .any(|t| t.tap == Some(UiAction::OpenView(AppView::Library))));
    device.touch(hit.tap.unwrap());
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.book_id, book);
    assert!(!device.app.book_unreadable());
}

#[test]
fn touch_stale_catalog_refuses_continue_and_shows_choose_from_library() {
    let card = Card::blank();
    card.put("BOOKS/First.epub", &epub("First", 3, 21));
    card.put("BOOKS/Second.epub", &epub("Second", 3, 22));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let opened_id = device.app.book_id;
    assert!(ReaderSource::from_book_id(opened_id).is_sd());
    device.touch(UiAction::PageNext);

    // Go Home, then simulate card contents changing on rescan so previous book becomes stale.
    let home_tap = InputEvent::Touch {
        action: UiAction::Home,
        frame_epoch: 0,
    };
    let _ = home_tap;
    device.touch(UiAction::Home);
    assert_eq!(device.app.view, AppView::Home);
    assert_eq!(
        device.app.touch_home_continue(),
        TouchHomeContinue::ResumeBook
    );

    // Replace card books while sleeping or trigger refresh dropping Scanned, forcing catalog change.
    card.delete("BOOKS/First.epub");
    card.put("BOOKS/Third.epub", &epub_shaped("Third", 0, 3, false, 99));
    device.run_refresh_dropping_scanned();
    device.settle();

    // Opening Continue on Home with a stale book fails cleanly or shows ChooseFromLibrary.
    if device.app.touch_home_continue() == TouchHomeContinue::ResumeBook {
        device.touch(UiAction::OpenView(AppView::Reading));
    }
    assert_eq!(device.app.view, AppView::Home);
    assert_eq!(
        device.app.touch_home_continue(),
        TouchHomeContinue::ChooseFromLibrary,
        "removed book session should be invalidated after catalog refresh"
    );
    render_and_assert_invariants(&device, "Home after invalidation");
}

#[test]
fn touch_rescan_progress_redraw_matches_full_render() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 2, 31));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.app.library_browse = app_core::LibraryBrowse::Choosing {
        index: 0,
        request_id: 1,
        browse_epoch: device.app.library_browse_epoch,
        rescanning: true,
    };

    let mut start_req = device.app.render_request(RenderKind::Page);
    start_req.footer_percent = None;
    let mut full_req = start_req;
    full_req.footer_percent = Some(60);

    let mut fb_full = Framebuffer::new();
    let mut map_full = HitMap::EMPTY;
    storage::views::render_with_hit_map(&mut fb_full, full_req, &device.store, &mut map_full);

    let mut fb_step = Framebuffer::new();
    let mut map_step = HitMap::EMPTY;
    storage::views::render_with_hit_map(&mut fb_step, start_req, &device.store, &mut map_step);
    ui::app_render::render_library_rescan_progress(&mut fb_step, full_req);
    ui::app_render::rescan_plate_hit_map(full_req, &mut map_step);

    assert_eq!(fb_full.bytes(), fb_step.bytes());
    assert_eq!(map_full, map_step);
}

fn epub_with_subsection_and_count(
    title: &str,
    chapters: usize,
    split_parent_idx: Option<usize>,
    seed: u32,
) -> Vec<u8> {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    entries.push(("mimetype".into(), b"application/epub+zip".to_vec()));
    entries.push((
        "META-INF/container.xml".into(),
        br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
            .to_vec(),
    ));
    let mut manifest = String::from(
        r#"<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>"#,
    );
    let mut spine = String::new();
    let mut nav = String::new();
    for n in 1..=chapters {
        manifest.push_str(&format!(
            r#"<item id="ch{n}" href="ch{n}.xhtml" media-type="application/xhtml+xml"/>"#
        ));
        spine.push_str(&format!(r#"<itemref idref="ch{n}"/>"#));
        if Some(n) == split_parent_idx {
            manifest.push_str(&format!(
                r#"<item id="ch{n}b" href="ch{n}b.xhtml" media-type="application/xhtml+xml"/>"#
            ));
            spine.push_str(&format!(r#"<itemref idref="ch{n}b"/>"#));
            nav.push_str(&format!(
                r#"<li><a href="ch{n}.xhtml">Part {n}</a><ol><li><a href="ch{n}b.xhtml">Subsection {n}a</a></li></ol></li>"#
            ));
            let part_html = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Part {n}</title></head><body>
<h1>Part {n}</h1>
<p>Lead text paragraph for Part {n} ({seed}).</p>
</body></html>"#
            );
            let sub_html = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Subsection {n}a</title></head><body>
<h2>Subsection {n}a</h2>
<p>Subsection {n}a text marker {} {}</p>
</body></html>"#,
                seed, n,
            );
            entries.push((format!("OEBPS/ch{n}.xhtml"), part_html.into_bytes()));
            entries.push((format!("OEBPS/ch{n}b.xhtml"), sub_html.into_bytes()));
        } else {
            nav.push_str(&format!(
                r#"<li><a href="ch{n}.xhtml">Chapter {n}</a></li>"#
            ));
            let html = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter {n}</title></head><body>
<h1>Chapter {n}</h1>
<p>Chapter {n} marker body {}</p>
</body></html>"#,
                "Distinct words for chapter pagination. ".repeat(6)
            );
            entries.push((format!("OEBPS/ch{n}.xhtml"), html.into_bytes()));
        }
    }
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:{seed}</dc:identifier><dc:title>{title}</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>{manifest}</manifest>
  <spine toc="nav">{spine}</spine>
</package>"#
    );
    let nav_doc = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>{title}</title></head>
<body><nav epub:type="toc"><ol>{nav}</ol></nav></body></html>"#
    );
    entries.push(("OEBPS/content.opf".into(), opf.into_bytes()));
    entries.push(("OEBPS/nav.xhtml".into(), nav_doc.into_bytes()));
    let refs: Vec<(&str, Vec<u8>)> = entries
        .into_iter()
        .map(|(k, v)| (Box::leak(k.into_boxed_str()) as &str, v))
        .collect();
    support::zip(&refs)
}

#[test]
fn touch_hub_library_and_contents_roundtrip_preserves_place_and_handles_same_id_switch() {
    let card = Card::blank();
    card.put("BOOKS/First.epub", &epub("First Book", 6, 401));
    card.put("BOOKS/Second.epub", &epub("Second Book", 4, 402));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let first_id = device.app.book_id;
    assert_eq!(device.app.view, AppView::Reading);

    device.touch(UiAction::PageNext);
    device.touch(UiAction::PageNext);
    let saved_page = device.app.page;
    assert!(saved_page > 0);

    // Open TouchHub -> Library -> reopen same book: lands on exact saved position.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    assert_eq!(device.app.reading_overlay, ReadingOverlay::TouchHub);
    device.touch(UiAction::OpenView(AppView::Library));
    assert_eq!(device.app.view, AppView::Library);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);

    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.book_id, first_id);
    assert_eq!(device.app.page, saved_page);

    // Open TouchHub -> Contents -> Back returns to bare Reading.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenView(AppView::Chapters));
    assert_eq!(device.app.view, AppView::Chapters);
    device.touch(UiAction::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);
    assert_eq!(device.app.page, saved_page);

    // Open Second book, switch back to First book: preserves saved place.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 1,
        toggle_expand: false,
    });
    assert_ne!(device.app.book_id, first_id);
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.book_id, first_id);
    assert_eq!(device.app.page, saved_page);
}

#[test]
fn touch_hub_chapter_next_and_prev_subsection_use_jump_chapter_and_past_128_window() {
    let card = Card::blank();
    card.put(
        "BOOKS/LongBook.epub",
        &epub_with_subsection_and_count("Long Book", 131, Some(2), 403),
    );

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.chapter, 0);
    assert!(device.app.sd_chapter_count >= 128);

    // ChapterNext into "Part 2" then "Subsection 2a" via TouchHub (emits JumpChapter, never ExtendSection).
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let before_jump1 = device.app;
    let after_jump1 = before_jump1.apply_input(
        app_core::ReducerContext::new(1, 4),
        InputEvent::Touch {
            action: UiAction::ChapterNext,
            frame_epoch: 0,
        },
    );
    assert!(matches!(
        app_core::storage_command_for_transition(&before_jump1, &after_jump1, 1),
        Some(app_core::StorageCommand::JumpChapter { chapter: 1, .. })
    ));
    let log_before = device.log.len();
    device.touch(UiAction::ChapterNext);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);
    assert_eq!(device.app.chapter, 1);
    assert_eq!(device.store.current_chapter_title(), "Part 2");
    assert!(device.log[log_before..]
        .iter()
        .any(|e| matches!(e, LibraryEvent::Loaded { request_tag, .. } if *request_tag != 0)));

    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::ChapterNext);
    assert_eq!(device.app.chapter, 2);
    assert_eq!(device.store.current_chapter_title(), "Subsection 2a");
    let sub_page = device.app.page;

    // ChapterPrev back to "Part 2".
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::ChapterPrev);
    assert_eq!(device.app.chapter, 1);
    assert_eq!(device.store.current_chapter_title(), "Part 2");
    assert!(device.app.page <= sub_page);

    // Jump via Contents near chapter 127 (visiting Contents loads full >128 chapter count),
    // then step past 128 via TouchHub ChapterNext/Prev.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenView(AppView::Chapters));
    assert!(device.app.sd_chapter_count >= 132);
    let ctx = app_core::ReducerContext::new(1, 4);
    let target = loop {
        let ch_map = render_and_assert_invariants(&device, "Contents page");
        if let Some(action) = ch_map.targets().iter().find_map(|t| match t.tap {
            Some(
                action @ UiAction::ListRow {
                    view: AppView::Chapters,
                    row,
                    toggle_expand: false,
                },
            ) if device.app.resolve_visible_chapter_row(ctx, row) == Some(127) => Some(action),
            _ => None,
        }) {
            break action;
        }
        let prev = device.app.touch_viewport_start;
        device.touch(UiAction::ListPageNext);
        assert_ne!(
            device.app.touch_viewport_start, prev,
            "TOC index 127 not found"
        );
    };
    device.touch(target);
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.chapter, 127);

    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let hub_map_high = render_and_assert_invariants(&device, "Hub past 127 window");
    assert!(hub_map_high
        .targets()
        .iter()
        .any(|t| t.tap == Some(UiAction::ChapterNext)));
    device.touch(UiAction::ChapterNext);
    assert_eq!(device.app.chapter, 128);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);

    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::ChapterPrev);
    assert_eq!(device.app.chapter, 127);
}

#[test]
fn touch_hub_confirmed_chapter_landing_survives_immediate_sleep() {
    let card = Card::blank();
    card.put("BOOKS/Multi.epub", &epub("Multi", 6, 409));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert!(!device.store.book_index_is_partial());
    let book_id = device.app.book_id;
    let origin = device.app.page;
    assert_eq!(device.app.chapter, 0);

    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch_only(UiAction::ChapterNext);
    let optimistic = device.app.page;
    device.run_queued();
    let landed = device.app.page;
    assert_eq!(device.app.chapter, 1);
    assert!(landed > origin);
    assert_eq!(optimistic, landed, "exercise an exact optimistic landing");
    assert!(!device.app.touch_place_pending);
    // No later page turn, book switch or other save-producing action.
    device.sleep();

    let mut restored = touch_device(&card);
    assert_eq!(restored.app.book_id, book_id);
    assert_eq!(restored.app.page, landed);
    restored.touch(UiAction::OpenView(AppView::Reading));
    assert_eq!(restored.app.chapter, 1);
    assert_eq!(restored.app.page, landed);
}

#[test]
fn touch_hub_pending_place_resolution_sync_refusal_and_unavailable_toc() {
    let card = Card::blank();
    card.put("BOOKS/Multi.epub", &epub("Multi", 10, 404));
    card.put("BOOKS/Single.epub", &epub("Single", 1, 405));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 1,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);

    // Single-chapter book: both Prev and Next are disabled (swallowed) in TouchHub.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let single_map = render_and_assert_invariants(&device, "Single chapter TouchHub");
    assert!(!single_map
        .targets()
        .iter()
        .any(|t| matches!(t.tap, Some(UiAction::ChapterPrev | UiAction::ChapterNext))));

    // Switch to Multi-chapter book.
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let book_id = device.app.book_id;
    assert_eq!(device.app.chapter, 0);

    // While sync holds the reader memory, a TouchHub JumpChapter is refused and rolls back to TouchHub.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.sync.loan_granted();
    let log_before = device.log.len();
    device.touch(UiAction::ChapterNext);
    assert!(device.log[log_before..].iter().any(|evt| matches!(
        evt,
        LibraryEvent::BookOpenFailed { book_id: failed, request_tag, .. }
            if *failed == book_id && *request_tag != 0
    )));
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.book_id, book_id);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::TouchHub);
    assert_eq!(device.app.chapter, 0);

    // Release sync loan and verify PendingPlace disables hub chapter buttons & clears on Loaded resolution.
    device.sync = Default::default();
    let pending_evt = LibraryEvent::Loaded {
        book_id,
        pages: device.app.sd_page_count,
        complete: false,
        chapters: device.app.sd_chapter_count,
        current_chapter: 0,
        chapter_pages: device.app.sd_chapter_pages,
        chapter_subsections: device.app.sd_chapter_subsections,
        position: None,
        text_replaced: false,
        request_tag: 0,
        place_pending: true,
        jump_landing: app_core::JumpLanding::Chosen,
        layout_stamp: None,
    };
    device.app = device
        .app
        .apply_library_event(app_core::ReducerContext::new(1, 4), pending_evt);
    assert!(device.app.touch_place_pending);
    let pending_map = render_and_assert_invariants(&device, "PendingPlace TouchHub");
    assert!(!pending_map
        .targets()
        .iter()
        .any(|t| matches!(t.tap, Some(UiAction::ChapterPrev | UiAction::ChapterNext))));

    // A sync-refused Library row pick never opens a book. It preserves the
    // pending place when returning to Reading.
    device.touch(UiAction::OpenView(AppView::Library));
    device.sync.loan_granted();
    let log_before = device.log.len();
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 1,
        toggle_expand: false,
    });
    device.sync = Default::default();
    assert!(device.log[log_before..]
        .iter()
        .any(|evt| matches!(evt, LibraryEvent::RowFailed { .. })));
    assert!(!device.log[log_before..]
        .iter()
        .any(|evt| matches!(evt, LibraryEvent::BookOpenFailed { .. })));
    assert_eq!(device.app.book_id, book_id);
    assert!(device.app.touch_place_pending);
    device.touch_only(UiAction::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert!(device.app.touch_place_pending);
    device.touch_only(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let still_pending_map =
        render_and_assert_invariants(&device, "PendingPlace after failed switch");
    assert!(!still_pending_map
        .targets()
        .iter()
        .any(|t| matches!(t.tap, Some(UiAction::ChapterPrev | UiAction::ChapterNext))));

    // Background Loaded with place_pending: false restores chapter navigation.
    let resolved_evt = LibraryEvent::Loaded {
        book_id,
        pages: 20,
        complete: true,
        chapters: device.app.sd_chapter_count,
        current_chapter: 2,
        chapter_pages: device.app.sd_chapter_pages,
        chapter_subsections: device.app.sd_chapter_subsections,
        position: Some(4),
        text_replaced: true,
        request_tag: 0,
        place_pending: false,
        jump_landing: app_core::JumpLanding::Chosen,
        layout_stamp: None,
    };
    device.app = device
        .app
        .apply_library_event(app_core::ReducerContext::new(1, 4), resolved_evt);
    assert!(!device.app.touch_place_pending);
    device.touch_only(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let ready_map = render_and_assert_invariants(&device, "Resolved TouchHub");
    assert!(ready_map
        .targets()
        .iter()
        .any(|t| t.tap == Some(UiAction::ChapterNext)));
}

#[test]
fn touch_hub_unreadable_jump_shows_error_plate_and_recovers() {
    let card = Card::blank();
    card.put("BOOKS/Vanishing.epub", &epub("Vanishing", 5, 406));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);

    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    assert_eq!(device.app.reading_overlay, ReadingOverlay::TouchHub);

    let origin = (device.app.chapter, device.app.page);
    // Delete EPUB + BOOK.BIN so JumpChapter fails with BookOpenUnreadable.
    let keys = card.list("READER/CACHE2");
    assert_eq!(keys.len(), 1, "one book, one cache directory: {keys:?}");
    let cache_dir = format!("READER/CACHE2/{}", keys[0]);
    card.delete("BOOKS/Vanishing.epub");
    card.delete(&format!("{cache_dir}/BOOK.BIN"));
    device.touch(UiAction::ChapterNext);

    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);
    assert!(device.app.book_unreadable());
    assert_eq!((device.app.chapter, device.app.page), origin);

    let req = device.app.render_request(RenderKind::Page);
    let mut fb = Framebuffer::new();
    let mut map = HitMap::EMPTY;
    storage::views::render_with_hit_map(&mut fb, req, &device.store, &mut map);
    assert_eq!(map.modal, app_core::touch::TouchModal::Plate);
    assert!(map.is_empty());

    // Home retains RetryBook identity while unreadable, then Retry after restore clears it.
    device.home_tap();
    assert_eq!(device.app.view, AppView::Home);
    assert_eq!(
        device.app.touch_home_continue(),
        TouchHomeContinue::RetryBook
    );
    card.put("BOOKS/Vanishing.epub", &epub("Vanishing", 5, 406));
    device.touch(UiAction::OpenView(AppView::Reading));
    assert_eq!(device.app.view, AppView::Reading);
    assert!(!device.app.book_unreadable());
}

#[test]
fn touch_hub_pending_place_survives_background_step_with_stale_prejump_request() {
    fn run_until_unseen_resolved(card: &Card) -> (Device, u16, u32, u32, app_core::RenderRequest) {
        let mut device = touch_device(card);
        device.touch(UiAction::OpenView(AppView::Library));
        device.touch_only(UiAction::ListRow {
            view: AppView::Library,
            row: 0,
            toggle_expand: false,
        });
        device.run_queued();
        assert_eq!(device.app.view, AppView::Reading);
        assert!(
            device.store.book_index_is_partial(),
            "book should remain partial after initial open"
        );

        // Move away from page 0 so the pre-jump frame differs from the short landing page.
        device.touch_only(UiAction::PageNext);
        device.run_queued();
        let pre_jump_page = device.app.page;
        assert_eq!(pre_jump_page, 1);
        let pre_jump_req = Some(device.app.render_request(RenderKind::Page));
        let mut chapters_state = device.app;
        chapters_state.view = AppView::Chapters;
        let chapters_req = Some(chapters_state.render_request(RenderKind::Page));

        // Jump to an unbuilt chapter so JumpChapter lands short and arms awaiting_landing PendingPlace.
        let target_chapter = device.app.sd_chapter_count.saturating_sub(2);
        let request_id = device.host.latest_request.wrapping_add(1).max(1);
        device.host.latest_request = request_id;
        let index = match ReaderSource::from_book_id(device.app.book_id) {
            ReaderSource::Sd { index } => index,
            _ => panic!("expected SD book"),
        };
        device.send(app_core::StorageCommand::JumpChapter {
            request_id,
            book_id: device.app.book_id,
            index,
            catalog_epoch: Some(device.app.catalog_epoch),
            chapter: target_chapter,
            origin_chapter: device.app.chapter,
            origin_page: device.app.page,
            type_settings: device.app.type_settings(),
            portrait: app_core::is_portrait(device.app.orientation),
        });
        device.run_queued();
        assert!(
            device.task.pending_place.is_some(),
            "unbuilt jump must arm pending_place"
        );
        let landed_req = device.app.render_request(RenderKind::Page);
        assert_ne!(
            Some(landed_req.page),
            pre_jump_req.map(|r| r.page),
            "test requires pre-jump page to differ from short landing"
        );

        // Stale pre-jump Reading request must keep PendingPlace, and stale Chapters overlay (None)
        // must keep PendingPlace while still allowing background build slices to advance.
        device.task.background_step(
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            pre_jump_req,
        );
        assert!(device.task.pending_place.is_some());
        assert!(device.task.background_owed(&device.store, chapters_req));
        let pages_before_chapters = device.store.advertised_page_count();
        for _ in 0..8 {
            if device.store.advertised_page_count() > pages_before_chapters
                || device.task.background_build.is_none()
            {
                break;
            }
            device.task.background_step(
                &mut device.card,
                &mut device.host,
                &mut device.store,
                &mut device.metrics,
                chapters_req,
            );
        }
        assert!(
            device.store.advertised_page_count() > pages_before_chapters
                || device.task.background_build.is_none(),
            "background build must make progress under stale chapters_req"
        );
        assert!(device.task.pending_place.is_some());

        // Finish background build and metadata/evidence while display's last_request still sits
        // at pre_jump_req; once only awaiting_landing PendingPlace remains, background_owed is false.
        for _ in 0..200 {
            if !device.task.background_owed(&device.store, pre_jump_req) {
                break;
            }
            device.task.background_step(
                &mut device.card,
                &mut device.host,
                &mut device.store,
                &mut device.metrics,
                pre_jump_req,
            );
        }
        assert!(device.task.background_build.is_none());
        assert!(device.task.pending_place.is_some());
        assert!(!device.task.background_owed(&device.store, pre_jump_req));

        // Once display processes Render(landed), background_owed wakes and resolves to the chapter page.
        assert!(device.task.background_owed(&device.store, Some(landed_req)));
        device.step_background_unseen();
        let book_id = device.app.book_id;
        let resolved_page = device
            .host
            .events
            .iter()
            .find_map(|event| match *event {
                LibraryEvent::Loaded {
                    book_id: id,
                    position: Some(pos),
                    place_pending: false,
                    jump_landing: app_core::JumpLanding::Chosen,
                    ..
                } if id == book_id => Some(pos),
                _ => None,
            })
            .expect("resolved Loaded must be queued before provisional StoreProgress");
        assert!(resolved_page > landed_req.page);
        assert_ne!(resolved_page, pre_jump_page);
        (
            device,
            target_chapter,
            pre_jump_page,
            resolved_page,
            landed_req,
        )
    }

    // Run 1: Even if StoreProgress at the temporary landing page runs while the resolving Loaded
    // is unseen, and the device sleeps BEFORE folding Loaded, pre_jump_page remains saved on disk.
    let early_sleep_card = Card::blank();
    early_sleep_card.put("BOOKS/Long.epub", &epub("Long", 24, 407));
    {
        let (mut device, _, pre_jump_page, _, landed_req) =
            run_until_unseen_resolved(&early_sleep_card);
        let unseen_landing_persisted = device.app.persisted();
        let _ = device.task.handle(
            app_core::StorageCommand::StoreProgress {
                state: unseen_landing_persisted,
                catalog_epoch: Some(device.app.catalog_epoch),
            },
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            &mut device.sync,
            app_core::is_portrait(device.app.orientation),
        );
        device
            .task
            .flush_pending_progress(&mut device.card, &mut device.store);
        assert!(device.power_pressed().is_none());
        let mut before_fold_sleep = touch_device(&early_sleep_card);
        before_fold_sleep.touch(UiAction::OpenView(AppView::Library));
        before_fold_sleep.touch_only(UiAction::ListRow {
            view: AppView::Library,
            row: 0,
            toggle_expand: false,
        });
        before_fold_sleep.run_queued();
        assert_eq!(
            before_fold_sleep.app.page, pre_jump_page,
            "sleeping before app folds unseen Loaded must preserve confirmed place"
        );
        assert_ne!(before_fold_sleep.app.page, landed_req.page);
    }

    // Run 2: Folding the queued Loaded settles onto resolved_page, turning a page retires the
    // hold cleanly, and sleeping after fold saves and restores the settled chapter page.
    let fold_card = Card::blank();
    fold_card.put("BOOKS/Long.epub", &epub("Long", 24, 407));
    {
        let (mut device, target_chapter, _, resolved_page, landed_req) =
            run_until_unseen_resolved(&fold_card);
        device.step_background();
        device.settle();
        assert!(!device.app.touch_place_pending);
        assert!(!device.task.background_owed(&device.store, Some(landed_req)));
        assert_eq!(device.app.chapter, target_chapter);
        assert_eq!(device.app.page, resolved_page);

        assert!(device.power_pressed().is_none());
        let mut after_fold_sleep = touch_device(&fold_card);
        after_fold_sleep.touch(UiAction::OpenView(AppView::Library));
        after_fold_sleep.touch_only(UiAction::ListRow {
            view: AppView::Library,
            row: 0,
            toggle_expand: false,
        });
        after_fold_sleep.run_queued();
        assert_eq!(after_fold_sleep.app.page, resolved_page);
    }
    // Turning a page on a settled resolved chapter also retires the stopped landing hold cleanly.
    let retire_card = Card::blank();
    retire_card.put("BOOKS/Long.epub", &epub("Long", 24, 407));
    let (mut device, _, _, resolved_page, _) = run_until_unseen_resolved(&retire_card);
    device.step_background();
    device.settle();
    assert_eq!(device.app.page, resolved_page);
    device.touch(UiAction::PageNext);
    assert!(device.task.pending_place.is_none());
}

#[test]
fn touch_hub_pending_place_pauses_away_on_library_and_home_before_resolution_runs() {
    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 408));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    assert!(device.store.book_index_is_partial());

    let target_chapter = device.app.sd_chapter_count.saturating_sub(2);
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    let index = match ReaderSource::from_book_id(device.app.book_id) {
        ReaderSource::Sd { index } => index,
        _ => panic!("expected SD book"),
    };
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id: device.app.book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    assert!(device.task.pending_place.is_some());
    let landed_page = device.app.page;

    // If the reader opens Home right after the landing frame settles and before a background
    // slice clears awaiting_landing, background_owed/step must pause_away cleanly (stopped)
    // instead of keeping PendingPlace active indefinitely.
    let mut home_state = device.app;
    home_state.view = AppView::Home;
    let home_req = Some(home_state.render_request(RenderKind::Page));
    assert!(device.task.background_owed(&device.store, home_req));
    for _ in 0..200 {
        if !device.task.background_owed(&device.store, home_req) {
            break;
        }
        device.task.background_step(
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            home_req,
        );
    }
    assert!(!device.task.background_owed(&device.store, home_req));
    assert!(device.task.pending_place.is_some());

    // Exact return via Library -> Back resumes the paused_away PendingPlace and resolves
    // directly to the target chapter now that the walk has completed.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenView(AppView::Library));
    assert_eq!(device.app.view, AppView::Library);
    device.touch(UiAction::Back);
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.chapter, target_chapter);
    assert!(device.app.page > landed_page);
    assert!(!device.app.touch_place_pending);

    // Separate run on a fresh partial book: dispatch a Home tap while an unbuilt jump is
    // PendingPlace (with `paused_away` set on pause), then Continue from Home; the exact
    // non-start open validates the held provisional landing page, resumes `paused_away`,
    // and resolves to `target_chapter`.
    let home_card = Card::blank();
    home_card.put("BOOKS/Long2.epub", &epub("Long2", 24, 413));
    let mut home_dev = touch_device(&home_card);
    home_dev.touch(UiAction::OpenView(AppView::Library));
    home_dev.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    home_dev.run_queued();
    let req_id2 = home_dev.host.latest_request.wrapping_add(1).max(1);
    home_dev.host.latest_request = req_id2;
    home_dev.send(app_core::StorageCommand::JumpChapter {
        request_id: req_id2,
        book_id: home_dev.app.book_id,
        index,
        catalog_epoch: Some(home_dev.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: home_dev.app.chapter,
        origin_page: home_dev.app.page,
        type_settings: home_dev.app.type_settings(),
        portrait: app_core::is_portrait(home_dev.app.orientation),
    });
    home_dev.run_queued();
    let landed2 = home_dev.app.page;
    assert!(landed2 > 0);
    assert!(home_dev.task.pending_place.is_some());
    home_dev.touch(UiAction::Home);
    assert_eq!(home_dev.app.view, AppView::Home);
    assert!(home_dev.task.pending_place.is_some());
    home_dev.touch(UiAction::OpenView(AppView::Reading));
    assert_eq!(home_dev.app.view, AppView::Reading);
    assert_eq!(home_dev.app.chapter, target_chapter);
    assert!(home_dev.app.page > landed2);
    assert!(!home_dev.app.touch_place_pending);
    assert!(home_dev.task.pending_place.is_none());
}

#[test]
fn touch_hub_same_page_overlay_does_not_confirm_awaiting_landing() {
    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 409));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    assert!(device.store.book_index_is_partial());

    // Advance to the exact last built page so the provisional short landing matches pre-jump page.
    let last_built = device.app.sd_page_count.saturating_sub(1);
    while device.app.page < last_built {
        let before = device.app.page;
        device.touch_only(UiAction::PageNext);
        device.run_queued();
        assert!(device.app.page > before, "PageNext must advance");
    }
    device.touch_only(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let hub_req = device.app.render_request(RenderKind::Page);
    assert_eq!(hub_req.page, last_built);
    assert_eq!(hub_req.reading_overlay, ReadingOverlay::TouchHub);
    device.app.reading_overlay = ReadingOverlay::None;

    let target_chapter = device.app.sd_chapter_count.saturating_sub(2);
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    let index = match ReaderSource::from_book_id(device.app.book_id) {
        ReaderSource::Sd { index } => index,
        _ => panic!("expected SD book"),
    };
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id: device.app.book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    assert_eq!(device.app.page, last_built);
    assert!(device.task.pending_place.is_some());

    // Finish build using the stale TouchHub frame (same book and page, TouchHub overlay):
    // awaiting_landing must NOT clear or owe PendingPlace work on the TouchHub frame.
    for _ in 0..200 {
        if !device.task.background_owed(&device.store, Some(hub_req)) {
            break;
        }
        device.task.background_step(
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            Some(hub_req),
        );
    }
    assert!(device.task.pending_place.is_some());
    assert!(!device.task.background_owed(&device.store, Some(hub_req)));

    // If TouchHub is opened on the provisional landing page AFTER the jump landed
    // (`place_pending() == true`), background_owed must recognize it rather than stalling behind
    // `awaiting_landing`, and resolve cleanly while the hub stays open.
    device.touch_only(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    let landed_hub_req = device.app.render_request(RenderKind::Page);
    assert_eq!(landed_hub_req.reading_overlay, ReadingOverlay::TouchHub);
    assert!(landed_hub_req.touch_reading_hub.place_pending());
    assert_eq!(landed_hub_req.page, last_built);
    assert!(device
        .task
        .background_owed(&device.store, Some(landed_hub_req)));
    device.step_background();
    device.settle();
    assert_eq!(device.app.chapter, target_chapter);
    assert!(device.app.page > last_built);
    assert!(!device.app.touch_place_pending);
}

#[test]
fn pending_place_row_mismatch_emits_catalog_mismatch_instead_of_stale_loaded() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 24, 410));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    let old_book_id = device.app.book_id;
    let pre_jump_req = Some(device.app.render_request(RenderKind::Page));

    let target_chapter = device.app.sd_chapter_count.saturating_sub(2);
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    let index = match ReaderSource::from_book_id(old_book_id) {
        ReaderSource::Sd { index } => index,
        _ => panic!("expected SD book"),
    };
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id: old_book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    assert!(device.task.pending_place.is_some());

    // Finish background build with stale pre_jump_req so only PendingPlace remains.
    for _ in 0..200 {
        if !device.task.background_owed(&device.store, pre_jump_req) {
            break;
        }
        device.task.background_step(
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            pre_jump_req,
        );
    }
    device.host.events.clear();

    // Replace the SD file with a different book occupying row 0, and drop Scanned so the app still
    // thinks it holds old_book_id at old epoch.
    card.delete("BOOKS/Alpha.epub");
    card.put("BOOKS/AAA_Replaced.epub", &epub("Replaced", 6, 411));
    let _ = device.task.handle(
        app_core::StorageCommand::RefreshCatalog,
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        &mut device.sync,
        app_core::is_portrait(device.app.orientation),
    );
    device
        .host
        .events
        .retain(|event| !matches!(event, LibraryEvent::Scanned { .. }));

    let landed_req = Some(device.app.render_request(RenderKind::Page));
    device.task.background_step(
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        landed_req,
    );
    // A stopped wait still protects the unchosen landing against a save.
    let provisional = storage::task::record_for_persisted(&device.store, device.app.persisted());
    assert!(!storage::task::place_may_be_replaced(
        &mut device.task.pending_place,
        &provisional,
    ));
    assert!(
        device.host.events.iter().any(|e| matches!(
            e,
            LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: true,
                ..
            } if *book_id == old_book_id
        )),
        "row mismatch must emit BookOpenFailed(catalog_mismatch: true), got {:?}",
        device.host.events
    );
    assert!(
        !device
            .host
            .events
            .iter()
            .any(|e| matches!(e, LibraryEvent::Loaded { book_id, .. } if *book_id == old_book_id)),
        "row mismatch must not emit untagged Loaded under old book_id"
    );
}

#[test]
fn failed_touch_jump_reloads_readable_origin_before_page_zero() {
    let card = Card::blank();
    card.put("BOOKS/Recover.epub", &epub("Recover", 36, 416));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.touch(UiAction::PageNext);
    let origin = device.app.page;
    let origin_chapter = device.app.chapter;
    let book_id = device.app.book_id;
    let index = ReaderSource::from_book_id(book_id).sd_index().unwrap();
    assert!(origin > 0);
    assert_eq!(device.store.current_section_start_page, 0);
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    let mut sections = card.list(&format!("{cache}/SECTIONS"));
    sections.sort();
    assert!(sections.len() > 1);
    let target = device.app.sd_chapter_count.saturating_sub(1);
    assert!(u32::from(device.app.sd_chapter_pages[target as usize]) > origin);

    // The requested section cannot load or rebuild, but the origin's
    // independent section file is still on the card.
    card.delete("BOOKS/Recover.epub");
    card.delete(&format!("{cache}/CONT.BIN"));
    card.delete(&format!("{cache}/SECTIONS/{}", sections.last().unwrap()));
    device.store.clear_lines();

    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    let before = device.log.len();
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target,
        origin_chapter,
        origin_page: origin,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    assert!(device.log[before..].iter().any(|event| matches!(
        event,
        LibraryEvent::Loaded {
            position: Some(page),
            jump_landing: app_core::JumpLanding::OriginRestored,
            request_tag,
            ..
        } if *page == origin && *request_tag == app_core::loaded_request_tag(request_id)
    )));
    assert_eq!(
        (device.app.chapter, device.app.page),
        (origin_chapter, origin)
    );
    assert!(device.store.covers_global_page(index as usize, origin));
    assert!(!device.app.book_unreadable());

    // Dispatched path through TouchHub -> ChapterNext also recovers the readable
    // origin via `recover_jump_origin` and keeps TouchHub open.
    let card2 = Card::blank();
    card2.put("BOOKS/RecoverHub.epub", &epub("RecoverHub", 36, 416));
    let mut hub_dev = touch_device(&card2);
    hub_dev.touch(UiAction::OpenView(AppView::Library));
    hub_dev.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let next_sec_ch = (1..hub_dev.app.sd_chapter_count as usize)
        .find(|&ch| {
            !hub_dev
                .store
                .covers_global_page(0, u32::from(hub_dev.app.sd_chapter_pages[ch]))
        })
        .expect("chapter in later section");
    let origin_ch = (next_sec_ch - 1) as u16;
    let origin_pg = u32::from(hub_dev.app.sd_chapter_pages[origin_ch as usize]).max(1);
    while hub_dev.app.page < origin_pg {
        hub_dev.touch(UiAction::PageNext);
    }
    let hub_origin_ch = hub_dev.app.chapter;
    let hub_origin_pg = hub_dev.app.page;
    assert!(hub_origin_pg > 0);
    assert_eq!(hub_dev.store.current_section_start_page, 0);
    assert!(hub_dev.store.covers_global_page(0, hub_origin_pg));
    let cache2 = format!("READER/CACHE2/{}", card2.list("READER/CACHE2")[0]);
    let mut secs2 = card2.list(&format!("{cache2}/SECTIONS"));
    secs2.sort();
    assert!(secs2.len() > 1);
    card2.delete("BOOKS/RecoverHub.epub");
    card2.delete(&format!("{cache2}/CONT.BIN"));
    for sec in &secs2[1..] {
        card2.delete(&format!("{cache2}/SECTIONS/{sec}"));
    }
    hub_dev.store.clear_lines();

    hub_dev.touch_only(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    assert_eq!(hub_dev.app.reading_overlay, ReadingOverlay::TouchHub);
    let hub_before = hub_dev.log.len();
    hub_dev.touch(UiAction::ChapterNext);
    assert!(hub_dev.log[hub_before..].iter().any(|event| matches!(
        event,
        LibraryEvent::Loaded {
            position: Some(page),
            jump_landing: app_core::JumpLanding::OriginRestored,
            ..
        } if *page == hub_origin_pg
    )));
    assert_eq!(
        (hub_dev.app.chapter, hub_dev.app.page),
        (hub_origin_ch, hub_origin_pg)
    );
    assert_eq!(hub_dev.app.reading_overlay, ReadingOverlay::TouchHub);
    assert!(!hub_dev.app.book_unreadable());
}

fn fallback_with_owed_progress(card: &Card) -> (Device, u32) {
    card.put("BOOKS/Fallback.epub", &epub("Fallback", 36, 412));

    let mut device = touch_device(card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let book_id = device.app.book_id;
    let index = match ReaderSource::from_book_id(book_id) {
        ReaderSource::Sd { index } => index,
        _ => panic!("expected SD book"),
    };

    // Move to the last page so the active position lives in a later section file (not `S21000.BIN`)
    // and coalesce `saved_page` into `pending_progress`.
    let cache_dir = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    let mut secs = card.list(&format!("{cache_dir}/SECTIONS"));
    secs.sort();
    assert!(
        secs.len() >= 2,
        "test needs >=2 cached section files, got {secs:?}"
    );
    let last_sec = secs.last().unwrap().clone();
    while device.app.page + 2 < device.app.sd_page_count {
        let before = device.app.page;
        device.touch_only(UiAction::PageNext);
        device.run_queued();
        assert!(device.app.page > before, "PageNext must advance");
    }
    let older_page = device.app.page;
    // The penultimate page is known durable before the final turn is owed.
    assert!(device
        .task
        .flush_pending_progress(&mut device.card, &mut device.store));
    assert_eq!(
        card.session(reader_cache::files::read_state_file)
            .expect("older durable record")
            .screen,
        older_page
    );
    card.disk.refuse_next_writes(u32::MAX);
    device.touch_only(UiAction::PageNext);
    device.run_queued();
    let saved_page = device.app.page;
    assert_eq!(saved_page, older_page + 1);
    device.send(app_core::StorageCommand::StoreProgress {
        state: device.app.persisted(),
        catalog_epoch: Some(device.app.catalog_epoch),
    });
    device.run_queued();
    card.disk.refuse_next_writes(0);
    assert_eq!(
        device.task.pending_progress.map(|r| r.screen),
        Some(saved_page)
    );

    // Force `JumpChapter` to fail loading `last_chapter` in deleted `last_sec` (with deleted EPUB +
    // `CONT.BIN`) while complete `BOOK.BIN` + `S21000.BIN` still loads page 0 as `fell_back_to_start`.
    card.delete("BOOKS/Fallback.epub");
    card.delete(&format!("{cache_dir}/CONT.BIN"));
    card.delete(&format!("{cache_dir}/SECTIONS/{last_sec}"));
    // Evict `saved_page`'s section from RAM so `JumpChapter` cannot answer from RAM.
    device.store.clear_lines();
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: device.app.sd_chapter_count.saturating_sub(1),
        origin_chapter: device.app.chapter,
        origin_page: saved_page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    // Fallback landed on page 0 without overwriting `pending_progress` (`saved_page`).
    assert_eq!(device.app.page, 0, "log={:?}", device.log);
    assert!(device.log.iter().any(|event| matches!(
        event,
        LibraryEvent::Loaded {
            request_tag,
            jump_landing: app_core::JumpLanding::Fallback,
            ..
        } if *request_tag == app_core::loaded_request_tag(request_id)
    )));
    assert!(device.task.pending_place.is_some());
    assert_eq!(
        device.task.pending_progress.map(|r| r.screen),
        Some(saved_page)
    );

    assert_eq!(
        card.session(reader_cache::files::read_state_file)
            .expect("older durable record")
            .screen,
        older_page,
        "the confirmed page must still be unwritten"
    );
    (device, saved_page)
}

#[test]
fn fallback_close_out_retries_original_owed_progress() {
    let card = Card::blank();
    let (mut device, saved_page) = fallback_with_owed_progress(&card);
    let confirmed = device.task.pending_progress.expect("owed confirmed record");
    let fallback = device.app.persisted();
    let loaded = device.store.loaded_book_snapshot().expect("fallback book");
    let key = proto::cache::cache_key_from(loaded.identity.0);
    let root = loaded.root;
    let locator = loaded.path.to_string();
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root,
        locator: &locator,
    };
    let position = || card.session(|root| reader_cache::files::read_position_file(root, &owner));
    let older_position = position().expect("older per-book position");
    assert_eq!(older_position.1, saved_page - 1);

    // Refuse every write: the position and global mirror are independent,
    // and a single refusal can still allow one of them to advance.
    card.disk.refuse_next_writes(u32::MAX);
    assert!(!storage::task::close_out_departing_book(
        &mut device.card,
        &device.store,
        &mut device.task.pending_progress,
        &mut device.task.last_progress_write,
        &mut device.task.pending_place,
        fallback,
    ));
    card.disk.refuse_next_writes(0);
    assert_eq!(device.task.pending_progress, Some(confirmed));
    assert!(device.task.pending_place.is_some());

    assert_eq!(position(), Some(older_position));
    assert_eq!(
        card.session(reader_cache::files::read_state_file)
            .expect("older durable record")
            .screen,
        older_position.1
    );
    // Retry the original record, before any other command writes it.
    assert!(storage::task::close_out_departing_book(
        &mut device.card,
        &device.store,
        &mut device.task.pending_progress,
        &mut device.task.last_progress_write,
        &mut device.task.pending_place,
        fallback,
    ));
    assert!(device.task.pending_progress.is_none());
    assert!(device.task.pending_place.is_some());
    assert_eq!(position(), Some((confirmed.chapter, saved_page)));
    assert_eq!(
        card.session(reader_cache::files::read_state_file)
            .expect("confirmed durable record")
            .screen,
        saved_page
    );
}

#[test]
fn jump_chapter_refused_flush_and_fallback_zero_preserves_pending_progress() {
    let card = Card::blank();
    let (mut device, saved_page) = fallback_with_owed_progress(&card);
    // Even if a queued RefreshCatalog tries to flush `pending_progress` (and fails its write)
    // before the fallback `StoreProgress(screen: 0)` arrives, the page-0 `fallback_hold` must
    // stay active so `StoreProgress(screen: 0)` still cannot overwrite `saved_page`.
    card.disk.refuse_next_writes(1);
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    card.disk.refuse_next_writes(0);
    assert!(device.task.pending_place.is_some());
    assert_eq!(
        device.task.pending_progress.map(|r| r.screen),
        Some(saved_page)
    );

    // Once writes succeed and another `StoreProgress(screen: 0)` arrives, `saved_page` flushes
    // directly while the fallback page-0 hold stays active so subsequent `screen: 0` saves still
    // cannot overwrite `saved_page` on disk.
    device.send(app_core::StorageCommand::StoreProgress {
        state: device.app.persisted(),
        catalog_epoch: Some(device.app.catalog_epoch),
    });
    device.run_queued();
    assert!(device.task.pending_progress.is_none());
    assert!(
        device.task.pending_place.is_some(),
        "fallback page-0 hold must remain active after flushing prior pending_progress"
    );
    device.send(app_core::StorageCommand::StoreProgress {
        state: device.app.persisted(),
        catalog_epoch: Some(device.app.catalog_epoch),
    });
    device.run_queued();
    assert!(device.task.pending_place.is_some());
    let mirror = card
        .session(reader_cache::files::read_state_file)
        .expect("saved state on disk");
    assert_eq!(
        mirror.screen, saved_page,
        "expected confirmed saved_page preserved in STATEA/B rather than fallback screen 0"
    );
}

#[test]
fn touch_hub_page_turn_off_provisional_landing_cancels_pending_place_before_extend_emits() {
    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 415));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    assert!(device.store.book_index_is_partial());

    let target_chapter = device.app.sd_chapter_count.saturating_sub(2);
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    let index = match ReaderSource::from_book_id(device.app.book_id) {
        ReaderSource::Sd { index } => index,
        _ => panic!("expected SD book"),
    };
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id: device.app.book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    let landed = device.app.page;
    assert!(landed > 0);
    assert!(device.app.touch_place_pending);
    assert!(device.task.pending_place.is_some());

    // Turning backward off the provisional landing emits ExtendSection before StoreProgress;
    // ExtendSection must retire the superseded PendingPlace so its Loaded does not re-arm
    // `touch_place_pending` and background completion never pulls the reader away.
    device.touch_only(UiAction::PagePrev);
    device.run_queued();
    assert_eq!(device.app.page, landed - 1);
    assert!(!device.app.touch_place_pending);
    assert!(device.task.pending_place.is_none());

    device.settle();
    assert_eq!(device.app.page, landed - 1);
    assert!(!device.app.touch_place_pending);
    assert!(device.task.pending_place.is_none());
}

#[test]
fn deferred_chapter_jump_reports_page_zero_as_fallback_after_both_loads_fail() {
    let card = Card::blank();
    card.put("BOOKS/Deferred.epub", &epub("Deferred", 48, 423));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();

    // Advance the partial walk far enough that the provisional landing
    // cannot share page zero's section, but the target is still unbuilt.
    for _ in 0..40 {
        if device.store.book_section_count() > 1 {
            break;
        }
        assert!(device.task.background_build.is_some());
        device.step_background();
        device.run_queued();
    }
    assert!(device.store.book_section_count() > 1);
    assert!(device.store.book_index_is_partial());
    let origin = device.app.render_request(RenderKind::Page);
    let book_id = device.app.book_id;
    let index = ReaderSource::from_book_id(book_id).sd_index().unwrap();
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    let target = device.app.sd_chapter_count.saturating_sub(2);
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    assert!(device.app.touch_place_pending);
    let landing = device.app.render_request(RenderKind::Page);
    assert!(
        device
            .store
            .section_for_global_page(landing.page)
            .expect("provisional section")
            .start_page
            > 0
    );

    // Keep the actual app's landing frame unseen while the walk builds
    // the rest of the book. This leaves a deferred target that resolves
    // against the complete index without touching the card.
    for _ in 0..200 {
        if device.task.background_build.is_none() {
            break;
        }
        device.task.background_step(
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            Some(origin),
        );
    }
    assert!(device.task.background_build.is_none());
    assert!(!device.store.book_index_is_partial());
    assert!(device.task.pending_place.is_some());
    let target_page = device
        .store
        .first_page_at_or_after_spine(target)
        .expect("target is indexed");
    assert!(target_page > landing.page);

    // Keep the complete index and first section, but remove the files
    // needed for both the requested and provisional pages and for rebuild.
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    let mut sections = card.list(&format!("{cache}/SECTIONS"));
    sections.sort();
    assert!(sections.len() > 1);
    card.delete("BOOKS/Deferred.epub");
    card.delete(&format!("{cache}/CONT.BIN"));
    for section in &sections[1..] {
        card.delete(&format!("{cache}/SECTIONS/{section}"));
    }
    device.store.clear_lines();
    device.host.events.clear();
    assert!(device.task.background_owed(&device.store, Some(landing)));
    device.task.background_step(
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        Some(landing),
    );
    assert!(
        device.host.events.iter().any(|event| matches!(
            event,
            LibraryEvent::Loaded {
                book_id: id,
                request_tag: 0,
                position: Some(0),
                place_pending: false,
                jump_landing: app_core::JumpLanding::Fallback,
                ..
            } if *id == book_id
        )),
        "expected deferred fallback, got {:?}",
        device.host.events
    );
    assert!(device.store.covers_global_page(index as usize, 0));
    assert!(device.task.pending_place.is_some());
}

#[test]
fn background_build_preserves_provisional_jump_landing_before_render_arrives() {
    let card = Card::blank();
    card.put("BOOKS/Multi.epub", &epub("Multi", 48, 420));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    assert!(device.store.book_index_is_partial());
    let index = ReaderSource::from_book_id(device.app.book_id)
        .sd_index()
        .unwrap() as usize;
    let book_id = device.app.book_id;
    let pre_jump_req = Some(device.app.render_request(RenderKind::Page));

    let target_chapter = device.app.sd_chapter_count / 3;
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id,
        index: index as u16,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    let landed = device.app.page;
    assert!(landed > 0);
    assert!(device.store.covers_global_page(index, landed));
    assert!(device.task.pending_place.is_some());

    // Simulate a background slice firing BEFORE `display` draws `Render(landed)`, while
    // `last_request` still names the pre-jump page (`pre_jump_req`). The slice must be owed and
    // preserve `landed` in RAM rather than reloading the pre-jump section out from under it.
    assert!(device.task.background_owed(&device.store, pre_jump_req));
    device.task.background_step(
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        pre_jump_req,
    );
    assert!(device.store.covers_global_page(index, landed));
    assert!(device.task.pending_place.is_some());

    // Now render `landed` so `resolve_pending_place` can fire and move `pending_place` onto a
    // resolved page in a later section while `last_request` sits at `landed` before `display`
    // draws `Render(resolved)`. If a second background slice runs while `last_request` still
    // names `landed`, it must preserve `resolved` rather than evicting it.
    let landed_req = Some(device.app.render_request(RenderKind::Page));
    device.host.events.clear();
    let mut resolved = None;
    for _ in 0..40 {
        if !device.task.background_owed(&device.store, landed_req) {
            break;
        }
        device.task.background_step(
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            landed_req,
        );
        if let Some(pos) = device.host.events.iter().find_map(|evt| match *evt {
            LibraryEvent::Loaded {
                book_id: id,
                position: Some(pos),
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                ..
            } if id == book_id => Some(pos),
            _ => None,
        }) {
            resolved = Some(pos);
            break;
        }
    }
    let resolved_page = resolved.expect("the requested chapter must resolve within 40 slices");
    assert!(resolved_page > landed);
    assert!(device.store.covers_global_page(index, resolved_page));
    assert!(
        device.task.background_build.is_some(),
        "test requires a live build"
    );
    assert!(device.task.background_owed(&device.store, landed_req));
    device.task.background_step(
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        landed_req,
    );
    assert!(
        device.store.covers_global_page(index, resolved_page),
        "slice before Render(resolved_page) must not evict resolved section"
    );
}

#[test]
fn abandoned_background_build_with_changed_catalog_row_reports_catalog_mismatch() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 24, 421));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    let old_book_id = device.app.book_id;
    let index = ReaderSource::from_book_id(old_book_id).sd_index().unwrap();

    let target_chapter = device.app.sd_chapter_count.saturating_sub(2);
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id: old_book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    assert!(device.task.pending_place.is_some());
    assert!(device.store.book_index_is_partial());

    // Settle `last_request` onto `landed` so `resolve_pending_place` is due on the next slice.
    let landed_req = Some(device.app.render_request(RenderKind::Page));
    device.host.events.clear();

    // Replace the SD file on disk while dropping Scanned: both the background build abandons AND
    // the pending place row identity fails, so storage must report BookOpenFailed(catalog_mismatch).
    card.delete("BOOKS/Alpha.epub");
    card.put("BOOKS/AAA_Replaced.epub", &epub("Replaced", 6, 422));
    let _ = device.task.handle(
        app_core::StorageCommand::RefreshCatalog,
        &mut device.card,
        &mut device.host,
        &mut device.store,
        &mut device.metrics,
        &mut device.sync,
        app_core::is_portrait(device.app.orientation),
    );
    device
        .host
        .events
        .retain(|event| !matches!(event, LibraryEvent::Scanned { .. }));

    if device.task.background_owed(&device.store, landed_req) {
        device.task.background_step(
            &mut device.card,
            &mut device.host,
            &mut device.store,
            &mut device.metrics,
            landed_req,
        );
    }
    let provisional = storage::task::record_for_persisted(&device.store, device.app.persisted());
    assert!(!storage::task::place_may_be_replaced(
        &mut device.task.pending_place,
        &provisional,
    ));
    assert!(device.host.events.iter().any(|evt| matches!(
        evt,
        LibraryEvent::BookOpenFailed {
            book_id,
            catalog_mismatch: true,
            ..
        } if *book_id == old_book_id
    )));
    assert!(!device.host.events.iter().any(|evt| matches!(
        evt,
        LibraryEvent::Loaded { book_id, .. } if *book_id == old_book_id
    )));
}

#[test]
fn type_sheet_deferred_anchor_keeps_the_original_request_until_landing() {
    use display::font::FontSize;

    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 407));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    // A later chapter ensures an uncached progressive layout has to build
    // beyond its initial section before it can resolve the departing anchor.
    for _ in 0..12 {
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::ChapterNext);
    }
    assert!(device.app.chapter >= 12);
    // Advance into the spine item so the saved anchor is beyond its first page.
    let start_spine = device
        .store
        .anchor_for_global_page(device.app.page)
        .unwrap()
        .spine;
    while device.app.page + 1 < device.app.sd_total_pages {
        let cur = device
            .store
            .anchor_for_global_page(device.app.page)
            .unwrap();
        if cur.spine != start_spine {
            break;
        }
        if cur.offset > 0 {
            break;
        }
        let next = device
            .store
            .anchor_for_global_page(device.app.page + 1)
            .unwrap();
        if next.spine != start_spine {
            break;
        }
        device.touch(UiAction::PageNext);
    }
    let old_page = device.app.page;
    let anchor = device.store.anchor_for_global_page(old_page).unwrap();
    assert!(
        anchor.offset > 0,
        "deferred anchor test must start past page 0 of its spine item"
    );
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    // Without the content replay cache this edit follows the real progressive
    // EPUB path, not the synchronous whole-book replay path.
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    card.delete(&format!("{cache}/CONT.BIN"));
    let log_start = device.log.len();
    device.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    let id = device.host.type_relayout_request_id.unwrap();
    let tag = app_core::loaded_request_tag(id);
    device.run_queued();
    assert!(device.log[log_start..].iter().any(|event| matches!(
        event,
        LibraryEvent::Loaded {
            request_tag,
            place_pending: true,
            ..
        } if *request_tag == tag
    )));
    assert!(device.app.touch_relayout_pending);
    assert!(device.task.type_relayout_place_pending(Some(id)));
    assert!(!device
        .task
        .type_relayout_place_pending(Some(id.wrapping_add(1))));
    device.settle();
    assert!(!device.app.touch_relayout_pending);
    assert_eq!(device.host.type_relayout_request_id, None);
    assert!(device.log[log_start..].iter().any(|event| matches!(
        event,
        LibraryEvent::Loaded {
            request_tag,
            place_pending: false,
            ..
        } if *request_tag == tag
    )));
    assert_eq!(device.app.font_size, FontSize::Large);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);
    let remapped = device
        .store
        .anchor_for_global_page(device.app.page)
        .unwrap();
    assert_eq!(remapped.spine, anchor.spine);
    assert!(remapped <= anchor);
    assert!(
        device.app.page + 1 >= device.app.sd_total_pages
            || device
                .store
                .anchor_for_global_page(device.app.page + 1)
                .is_some_and(|next| next > anchor),
        "deferred relayout landing page must contain saved anchor"
    );
}

fn epub_with_image_pages(title: &str, chapters: usize, seed: u32) -> Vec<u8> {
    const PLATE_PNG: &[u8] = include_bytes!("../../fixtures/images/orientation-small.png");
    let mut manifest = String::from(
        r#"    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="plate" href="images/plate.png" media-type="image/png"/>
"#,
    );
    let mut spine = String::new();
    let mut nav_items = String::new();
    let mut chapter_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(chapters);
    for ch in 1..=chapters {
        let id = format!("ch{ch}");
        let href = format!("ch{ch}.xhtml");
        manifest.push_str(&format!(
            "    <item id=\"{id}\" href=\"{href}\" media-type=\"application/xhtml+xml\"/>\n"
        ));
        spine.push_str(&format!("    <itemref idref=\"{id}\"/>\n"));
        nav_items.push_str(&format!("<li><a href=\"{href}\">Chapter {ch}</a></li>"));
        let xhtml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>Chapter {ch}</title></head><body><h1>Chapter {ch}</h1><p><img src=\"images/plate.png\" alt=\"Plate\"/></p><p>Seed {seed} chapter {ch}.</p></body></html>"
        );
        chapter_files.push((format!("OEBPS/{href}"), xhtml.into_bytes()));
    }
    let opf = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<package xmlns=\"http://www.idpf.org/opf\" version=\"3.0\" unique-identifier=\"id\">\n  <metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n    <dc:identifier id=\"id\">urn:test:img-{seed}</dc:identifier><dc:title>{title}</dc:title><dc:language>en</dc:language>\n  </metadata>\n  <manifest>\n{manifest}  </manifest>\n  <spine>\n{spine}  </spine>\n</package>"
    );
    let nav = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/ops\"><head><title>{title}</title></head><body><nav epub:type=\"toc\"><ol>{nav_items}</ol></nav></body></html>"
    );
    let mut entries: Vec<(&str, Vec<u8>)> = vec![
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf", opf.into_bytes()),
        ("OEBPS/nav.xhtml", nav.into_bytes()),
        ("OEBPS/images/plate.png", PLATE_PNG.to_vec()),
    ];
    for (path, bytes) in &chapter_files {
        entries.push((path.as_str(), bytes.clone()));
    }
    support::zip(&entries)
}

#[test]
fn type_sheet_deferred_unreadable_preserves_saved_disk_state_and_canceled_walk_is_silent() {
    use display::font::FontSize;

    // 1. Deferred TypeRelayout fails cleanly via BookOpenUnreadable AFTER provisional
    //    Loaded(place_pending: true): RAM AND saved STATEA/STATEB stay Medium + old anchor.
    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 407));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..12 {
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::ChapterNext);
    }
    let anchor_before = device
        .store
        .anchor_for_global_page(device.app.page)
        .unwrap();
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card.delete(&format!("{cache}/CONT.BIN"));
    device.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    let relayout_id = device.host.type_relayout_request_id.unwrap();
    device.run_queued();
    assert!(device.app.touch_relayout_pending);
    assert!(device.task.type_relayout_place_pending(Some(relayout_id)));

    // Remove the provisional Large section files (`S{:02X}*`) from card and refuse
    // the next build flush write so advancing evicts page 0 from RAM without being
    // able to reload either target or fallback page -> BookOpenUnreadable.
    let layout_prefix = format!("S{:02X}", device.store.layout_key());
    let mut deleted = false;
    for sec in card.list(&format!("{cache}/SECTIONS")) {
        if sec.starts_with(&layout_prefix) {
            card.delete(&format!("{cache}/SECTIONS/{sec}"));
            deleted = true;
        }
    }
    assert!(deleted, "provisional Large section file must exist");
    card.disk.refuse_next_writes(u32::MAX);
    device.step_background();
    card.disk.refuse_next_writes(0);
    device.settle();
    assert!(device.app.book_unreadable());
    assert_eq!(device.app.font_size, FontSize::Medium);
    assert!(!device.app.touch_relayout_pending);

    // Reboot must restore Medium (not the failed Large relayout) and preserve the old anchor.
    let rebooted = touch_device(&card);
    assert_eq!(rebooted.app.font_size, FontSize::Medium);
    let saved_place =
        storage::book_build::load_place(&mut touch_device(&card).card, &rebooted.store, 0);
    assert!(matches!(
        saved_place,
        Some(storage::book_build::SavedPlace::Place { anchor, .. }) if anchor == anchor_before
    ));

    // 2. When deferred TypeRelayout commits and pointer write fails, flush retries before sleep.
    let card_retry = Card::blank();
    card_retry.put("BOOKS/Long.epub", &epub("Long", 24, 407));
    let mut dev_retry = touch_device(&card_retry);
    dev_retry.touch(UiAction::OpenView(AppView::Library));
    dev_retry.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..12 {
        dev_retry.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_retry.touch(UiAction::ChapterNext);
    }
    let cache_retry = format!("READER/CACHE2/{}", card_retry.list("READER/CACHE2")[0]);
    dev_retry.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_retry.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_retry.delete(&format!("{cache_retry}/CONT.BIN"));
    dev_retry.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_retry.run_queued();
    // Run one slice under card read refusal so background_build records attempts = 1,
    // then verify background_attempts_for does not mask that backoff with 0 even when
    // image work would otherwise be eligible on the resident page.
    card_retry.disk.refuse_read_in(Some(0));
    dev_retry.step_background();
    card_retry.disk.refuse_read_in(None);
    dev_retry.store.set_book_has_images(true);
    let img_req = app_core::RenderRequest {
        page: 0,
        image_mode: app_core::ImageMode::Display,
        ..dev_retry.app.render_request(app_core::RenderKind::Page)
    };
    assert_eq!(
        dev_retry
            .task
            .background_attempts_for(&dev_retry.store, Some(img_req), None),
        0
    );
    assert_eq!(
        dev_retry.task.background_attempts_for(
            &dev_retry.store,
            Some(img_req),
            dev_retry.host.type_relayout_request_id,
        ),
        1
    );
    dev_retry.store.set_book_has_images(false);

    card_retry.disk.refuse_writes_with_magic(Some(*b"MGST"));
    let log_before = dev_retry.log.len();
    for _ in 0..64 {
        if !dev_retry
            .task
            .type_relayout_place_pending(dev_retry.host.type_relayout_request_id)
        {
            break;
        }
        dev_retry.step_background();
    }
    assert!(!dev_retry
        .task
        .type_relayout_place_pending(dev_retry.host.type_relayout_request_id));
    assert!(dev_retry.log[log_before..].iter().any(|e| matches!(
        e,
        LibraryEvent::Loaded {
            place_pending: false,
            ..
        }
    )));
    dev_retry.settle();
    assert_eq!(dev_retry.app.font_size, FontSize::Large);
    assert!(dev_retry.task.pending_progress.is_some());
    assert!(dev_retry.task.pending_progress_global_only);
    assert_eq!(
        touch_device(&card_retry).app.font_size,
        FontSize::Medium,
        "reboot before lifting global write fault must still see old typography"
    );
    card_retry.disk.refuse_writes_with_magic(None);
    dev_retry.sleep();
    let after_sleep = touch_device(&card_retry);
    assert_eq!(after_sleep.app.font_size, FontSize::Large);

    // 3. If TypeRelayout request A loses host ownership before finishing, subsequent slices must
    //    not decode images or emit Loaded events for the canceled provisional page.
    let img_epub = epub_with_image_pages("LongImg", 48, 407);
    let card_ctrl = Card::blank();
    card_ctrl.put("BOOKS/LongImg.epub", &img_epub);
    let mut dev_ctrl = touch_device(&card_ctrl);
    dev_ctrl.app.image_mode = app_core::ImageMode::Placeholder;
    dev_ctrl.touch(UiAction::OpenView(AppView::Library));
    dev_ctrl.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..24 {
        dev_ctrl.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_ctrl.touch(UiAction::ChapterNext);
    }
    let cache_ctrl = format!("READER/CACHE2/{}", card_ctrl.list("READER/CACHE2")[0]);
    let pack_name = proto::image::pack::pack_file(dev_ctrl.store.portrait());
    dev_ctrl.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_ctrl.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_ctrl.delete(&format!("{cache_ctrl}/CONT.BIN"));
    dev_ctrl.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_ctrl.run_queued();
    assert!(dev_ctrl
        .task
        .type_relayout_place_pending(dev_ctrl.host.type_relayout_request_id));
    assert!(card_ctrl
        .read(&format!("{cache_ctrl}/{pack_name}"))
        .is_none());
    dev_ctrl.store.set_book_has_images(true);
    let ctrl_img_req = app_core::RenderRequest {
        font_size: FontSize::Large,
        image_mode: app_core::ImageMode::Display,
        ..dev_ctrl.app.render_request(app_core::RenderKind::Page)
    };
    dev_ctrl.task.pending_place = None;
    dev_ctrl.host.type_relayout_request_id = None;
    let ctrl_before = dev_ctrl.host.events.len();
    dev_ctrl.task.background_step(
        &mut dev_ctrl.card,
        &mut dev_ctrl.host,
        &mut dev_ctrl.store,
        &mut dev_ctrl.metrics,
        Some(ctrl_img_req),
    );
    assert!(
        dev_ctrl.host.events[ctrl_before..].iter().any(|e| matches!(
            e,
            LibraryEvent::Loaded {
                position: None,
                text_replaced: true,
                ..
            }
        )),
        "control device with uncached provisional-page image must announce decoded image: {:?}",
        &dev_ctrl.host.events[ctrl_before..]
    );
    assert!(card_ctrl
        .read(&format!("{cache_ctrl}/{pack_name}"))
        .is_some());

    let card_cancel = Card::blank();
    card_cancel.put("BOOKS/LongImg.epub", &img_epub);
    let mut dev_cancel = touch_device(&card_cancel);
    dev_cancel.app.image_mode = app_core::ImageMode::Placeholder;
    dev_cancel.touch(UiAction::OpenView(AppView::Library));
    dev_cancel.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..24 {
        dev_cancel.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_cancel.touch(UiAction::ChapterNext);
    }
    let cache_cancel = format!("READER/CACHE2/{}", card_cancel.list("READER/CACHE2")[0]);
    let cancel_pack = proto::image::pack::pack_file(dev_cancel.store.portrait());
    dev_cancel.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_cancel.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_cancel.delete(&format!("{cache_cancel}/CONT.BIN"));
    dev_cancel.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_cancel.run_queued();
    assert!(dev_cancel
        .task
        .type_relayout_place_pending(dev_cancel.host.type_relayout_request_id));
    assert!(card_cancel
        .read(&format!("{cache_cancel}/{cancel_pack}"))
        .is_none());
    // Simulate host ownership loss (e.g. Scanned/Power/cancel) while provisional-page uncached
    // image work matches the provisional Large layout across two consecutive slices.
    dev_cancel.store.set_book_has_images(true);
    let cancel_img_req = app_core::RenderRequest {
        font_size: FontSize::Large,
        image_mode: app_core::ImageMode::Display,
        ..dev_cancel.app.render_request(app_core::RenderKind::Page)
    };
    dev_cancel.host.type_relayout_request_id = None;
    let events_before = dev_cancel.host.events.len();
    for _ in 0..2 {
        dev_cancel.task.background_step(
            &mut dev_cancel.card,
            &mut dev_cancel.host,
            &mut dev_cancel.store,
            &mut dev_cancel.metrics,
            Some(cancel_img_req),
        );
    }
    assert!(
        dev_cancel.host.events[events_before..]
            .iter()
            .all(|e| !matches!(e, LibraryEvent::Loaded { .. })),
        "canceled relayout must not emit untagged Loaded events across subsequent slices"
    );
    assert!(
        card_cancel
            .read(&format!("{cache_cancel}/{cancel_pack}"))
            .is_none(),
        "canceled relayout must not run idle image decode for provisional page"
    );
    assert!(dev_cancel.task.background_build.is_none());

    // 4. Even when resolve_place hits PlaceTarget::Keep (e.g. legacy SavedPlace::Page at page 0),
    //    TypeRelayout must still commit its deferred pointer settings across sleep/reboot.
    let card_keep = Card::blank();
    card_keep.put("BOOKS/Long.epub", &epub("Long", 24, 409));
    let mut dev_keep = touch_device(&card_keep);
    dev_keep.touch(UiAction::OpenView(AppView::Library));
    dev_keep.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..8 {
        dev_keep.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_keep.touch(UiAction::ChapterNext);
    }
    let cache_keep = format!("READER/CACHE2/{}", card_keep.list("READER/CACHE2")[0]);
    dev_keep.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_keep.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_keep.delete(&format!("{cache_keep}/CONT.BIN"));
    // Force OpenBook's LoadSection (after CloseOutDeparting writes/verifies X4PL) to capture
    // SavedPlace::Unreadable so resolve_place later rereads POS.BIN as legacy SavedPlace::Page.
    card_keep
        .disk
        .refuse_reads_with_magic_after_write(Some(*b"X4PL"), 1);
    dev_keep.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_keep.run_queued();
    assert!(dev_keep
        .task
        .type_relayout_place_pending(dev_keep.host.type_relayout_request_id));
    card_keep.disk.refuse_reads_with_magic(None);
    for dir in card_keep.list("READER/PLACES") {
        for name in card_keep.list(&format!("READER/PLACES/{dir}")) {
            card_keep.delete(&format!("READER/PLACES/{dir}/{name}"));
        }
    }
    let pos_salt = (display::WIDTH as u32 ^ display::HEIGHT as u32) ^ (800 ^ 480);
    let legacy_pos = proto::nvm::PositionRecord {
        chapter: 0,
        screen: 0,
    }
    .encode(pos_salt);
    card_keep.put_short(&format!("{cache_keep}/POS.BIN"), &legacy_pos);
    for _ in 0..64 {
        if !dev_keep
            .task
            .type_relayout_place_pending(dev_keep.host.type_relayout_request_id)
        {
            break;
        }
        dev_keep.step_background();
    }
    assert!(!dev_keep
        .task
        .type_relayout_place_pending(dev_keep.host.type_relayout_request_id));
    dev_keep.settle();
    assert_eq!(dev_keep.app.font_size, FontSize::Large);
    assert!(
        card_keep
            .list("READER/PLACES")
            .iter()
            .all(|d| card_keep.list(&format!("READER/PLACES/{d}")).is_empty()),
        "real PlaceTarget::Keep settlement must persist global state without creating per-book place files"
    );
    assert_eq!(
        touch_device(&card_keep).app.font_size,
        FontSize::Large,
        "real PlaceTarget::Keep settlement must persist FontSize::Large across reboot"
    );

    // Stage a global-only retry record (simulating finish_relayout_pointer global write
    // refusal under PlaceTarget::Keep): refusing sleep write retains pending state;
    // same-book close_out_departing_book on a non-held page preserves pending_progress_global_only;
    // lifting refusal allows sleep to flush global state WITHOUT creating a per-book place file.
    let mut small_state = dev_keep.app;
    small_state.font_size = FontSize::Small;
    let small_record =
        storage::task::record_for_persisted(&dev_keep.store, small_state.persisted());
    dev_keep.task.pending_progress = Some(small_record);
    dev_keep.task.pending_progress_global_only = true;
    card_keep.disk.refuse_next_writes(u32::MAX);
    assert!(!dev_keep
        .task
        .flush_pending_progress(&mut dev_keep.card, &mut dev_keep.store));
    assert_eq!(dev_keep.task.pending_progress, Some(small_record));
    assert!(dev_keep.task.pending_progress_global_only);
    card_keep.disk.refuse_next_writes(0);
    dev_keep.sleep();
    assert!(
        card_keep
            .list("READER/PLACES")
            .iter()
            .all(|d| card_keep.list(&format!("READER/PLACES/{d}")).is_empty()),
        "global-only retry must not create per-book place files"
    );
    let mut keep_rebooted = touch_device(&card_keep);
    assert_eq!(keep_rebooted.app.font_size, FontSize::Small);

    // Same-book OpenBook whose section load fails after close_out_departing_book must not clear
    // an owed global-only retry (and must allow the next sleep/flush to persist it).
    keep_rebooted.touch(UiAction::OpenView(AppView::Reading));
    keep_rebooted.touch(UiAction::PageNext);
    let departing_chapter = keep_rebooted.app.chapter;
    let departing_page = keep_rebooted.app.page;
    assert!(departing_page > 0);
    for dir in card_keep.list("READER/PLACES") {
        for name in card_keep.list(&format!("READER/PLACES/{dir}")) {
            card_keep.delete(&format!("READER/PLACES/{dir}/{name}"));
        }
    }
    for pos in ["POS.BIN", "POSA.BIN", "POSB.BIN"] {
        card_keep.delete(&format!("{cache_keep}/{pos}"));
    }
    assert_eq!(
        storage::book_build::load_position(&mut keep_rebooted.card, &keep_rebooted.store, 0),
        None
    );
    let mut large_retry = keep_rebooted.app;
    large_retry.font_size = FontSize::Large;
    let large_retry_rec =
        storage::task::record_for_persisted(&keep_rebooted.store, large_retry.persisted());
    keep_rebooted.task.pending_progress = Some(large_retry_rec);
    keep_rebooted.task.pending_progress_global_only = true;
    card_keep.delete(&format!("{cache_keep}/CONT.BIN"));
    for sec in card_keep.list(&format!("{cache_keep}/SECTIONS")) {
        card_keep.delete(&format!("{cache_keep}/SECTIONS/{sec}"));
    }
    let long_len = card_keep.read("BOOKS/Long.epub").unwrap().len();
    card_keep.delete("BOOKS/Long.epub");
    card_keep.put("BOOKS/Long.epub", &vec![0u8; long_len]);
    let mut med_ts = keep_rebooted.app.type_settings();
    med_ts.size = FontSize::Medium;
    let mut med_ptr = keep_rebooted.app.persisted();
    med_ptr.font_size = FontSize::Medium as u8;
    let fail_req = 940u32;
    let fail_tag = app_core::loaded_request_tag(fail_req);
    let log_fail = keep_rebooted.log.len();
    keep_rebooted.host.latest_request = fail_req;
    keep_rebooted.send(app_core::StorageCommand::OpenBook {
        request_id: fail_req,
        book_id: keep_rebooted.app.book_id,
        index: 0,
        catalog_epoch: Some(keep_rebooted.app.catalog_epoch),
        chapter: keep_rebooted.app.chapter,
        target_pages: keep_rebooted.app.page as u16,
        type_settings: med_ts,
        font_list: 0,
        portrait: app_core::is_portrait(keep_rebooted.app.orientation),
        previous: Some(keep_rebooted.app.persisted()),
        pointer: Some(app_core::PointerSettings::from_persisted(med_ptr)),
        resolve_place: false,
        resume_at_start: true,
    });
    keep_rebooted.run_queued();
    assert!(
        keep_rebooted.log[log_fail..].iter().any(|e| matches!(
            e,
            LibraryEvent::BookOpenUnreadable { request_tag, .. }
                if *request_tag == fail_tag
        )),
        "queued OpenBook after close_out_departing_book must emit tagged BookOpenUnreadable: {:?}",
        &keep_rebooted.log[log_fail..]
    );
    assert_eq!(
        storage::book_build::load_position(&mut keep_rebooted.card, &keep_rebooted.store, 0),
        Some((departing_chapter, departing_page))
    );
    assert_eq!(
        keep_rebooted.task.pending_progress,
        Some(large_retry_rec),
        "close_out_departing_book must not drop an owed global-only retry before StorePointer"
    );
    assert!(keep_rebooted.task.pending_progress_global_only);
    keep_rebooted.sleep();
    assert_eq!(touch_device(&card_keep).app.font_size, FontSize::Large);

    // 5. A RefreshCatalog scan that bumps catalog_epoch while a deferred TypeRelayout
    //    is in flight must retire that walk immediately (before step_background).
    let card_scan = Card::blank();
    card_scan.put("BOOKS/Alpha.epub", &epub("Alpha", 24, 410));
    let mut dev_scan = touch_device(&card_scan);
    dev_scan.touch(UiAction::OpenView(AppView::Library));
    dev_scan.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..8 {
        dev_scan.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_scan.touch(UiAction::ChapterNext);
    }
    let cache_scan = format!("READER/CACHE2/{}", card_scan.list("READER/CACHE2")[0]);
    dev_scan.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_scan.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_scan.delete(&format!("{cache_scan}/CONT.BIN"));
    dev_scan.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_scan.run_queued();
    assert!(dev_scan
        .task
        .type_relayout_place_pending(dev_scan.host.type_relayout_request_id));
    card_scan.put("BOOKS/Beta.epub", &epub("Beta", 4, 411));
    let log_before_scan = dev_scan.log.len();
    dev_scan.run_refresh_dropping_scanned();
    assert!(
        dev_scan.task.background_build.is_none(),
        "catalog scan bumping epoch must retire pending TypeRelayout walk"
    );
    assert!(dev_scan.log[log_before_scan..].iter().any(|e| matches!(
        e,
        LibraryEvent::BookOpenFailed {
            catalog_mismatch: true,
            ..
        }
    )));
    assert!(!dev_scan.log[log_before_scan..]
        .iter()
        .any(|e| matches!(e, LibraryEvent::Scanned { .. })));
    dev_scan.settle();
    assert!(dev_scan.host.type_relayout_request_id.is_none());
    assert!(!dev_scan.app.touch_relayout_pending);
    assert_eq!(dev_scan.app.font_size, FontSize::Medium);
    dev_scan.touch(UiAction::OpenView(AppView::Library));
    assert_eq!(dev_scan.app.view, AppView::Library);
    dev_scan.sleep();
    let scan_rebooted = touch_device(&card_scan);
    assert_eq!(scan_rebooted.app.font_size, FontSize::Medium);

    // 6. TypeRelayout requesting FontFamily::Custom while !custom_font_available must refuse
    //    cleanly with BookOpenFailed rather than rendering Custom under Literata state.
    let card_cf = Card::blank();
    card_cf.put("BOOKS/Alpha.epub", &epub("Alpha", 6, 412));
    let mut dev_cf = touch_device(&card_cf);
    dev_cf.touch(UiAction::OpenView(AppView::Library));
    dev_cf.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let mut custom_pointer = dev_cf.app.persisted();
    custom_pointer.font_family = display::font::FontFamily::Custom as u8;
    let mut custom_ts = dev_cf.app.type_settings();
    custom_ts.family = display::font::FontFamily::Custom;
    let log_cf = dev_cf.log.len();
    dev_cf.host.latest_request = 950;
    dev_cf.send(app_core::StorageCommand::OpenBook {
        request_id: 950,
        book_id: dev_cf.app.book_id,
        index: 0,
        catalog_epoch: Some(dev_cf.app.catalog_epoch),
        chapter: dev_cf.app.chapter,
        target_pages: dev_cf.app.page as u16,
        type_settings: custom_ts,
        font_list: 0,
        portrait: app_core::is_portrait(dev_cf.app.orientation),
        previous: Some(dev_cf.app.persisted()),
        pointer: Some(app_core::PointerSettings::from_persisted(custom_pointer)),
        resolve_place: true,
        resume_at_start: true,
    });
    dev_cf.settle();
    assert!(dev_cf.log[log_cf..].iter().any(|e| matches!(
        e,
        LibraryEvent::BookOpenFailed {
            catalog_mismatch: false,
            request_tag,
            ..
        } if *request_tag == app_core::loaded_request_tag(950)
    )));
    let log_cf_stale = dev_cf.log.len();
    dev_cf.host.latest_request = 951;
    dev_cf.send(app_core::StorageCommand::OpenBook {
        request_id: 951,
        book_id: dev_cf.app.book_id,
        index: 0,
        catalog_epoch: Some(dev_cf.app.catalog_epoch.wrapping_add(1)),
        chapter: dev_cf.app.chapter,
        target_pages: dev_cf.app.page as u16,
        type_settings: custom_ts,
        font_list: 0,
        portrait: app_core::is_portrait(dev_cf.app.orientation),
        previous: Some(dev_cf.app.persisted()),
        pointer: Some(app_core::PointerSettings::from_persisted(custom_pointer)),
        resolve_place: true,
        resume_at_start: true,
    });
    dev_cf.settle();
    assert!(dev_cf.log[log_cf_stale..].iter().any(|e| matches!(
        e,
        LibraryEvent::BookOpenFailed {
            catalog_mismatch: true,
            catalog_epoch: Some(epoch),
            request_tag,
            ..
        } if *request_tag == app_core::loaded_request_tag(951)
            && *epoch == dev_cf.app.catalog_epoch
    )));

    // 7. An ordinary Library pick (book A -> book B) carrying FontFamily::Custom while
    //    !custom_font_available must NOT be rejected by the same-book TypeRelayout guard.
    let card_pick_cf = Card::blank();
    card_pick_cf.put("BOOKS/Alpha.epub", &epub("Alpha", 4, 413));
    card_pick_cf.put("BOOKS/Beta.epub", &epub("Beta", 4, 414));
    let mut dev_pick_cf = touch_device(&card_pick_cf);
    dev_pick_cf.touch(UiAction::OpenView(AppView::Library));
    dev_pick_cf.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let book_a_ptr = dev_pick_cf.app.persisted();
    let book_b_id = app_core::ReaderSource::sd(1).book_id();
    let mut pick_custom_ts = dev_pick_cf.app.type_settings();
    pick_custom_ts.family = display::font::FontFamily::Custom;
    let mut pick_custom_ptr = book_a_ptr;
    pick_custom_ptr.book_id = book_b_id;
    pick_custom_ptr.font_family = display::font::FontFamily::Custom as u8;
    let log_pick_cf = dev_pick_cf.log.len();
    dev_pick_cf.host.latest_request = 951;
    dev_pick_cf.send(app_core::StorageCommand::OpenBook {
        request_id: 951,
        book_id: book_b_id,
        index: 1,
        catalog_epoch: Some(dev_pick_cf.app.catalog_epoch),
        chapter: 0,
        target_pages: 0,
        type_settings: pick_custom_ts,
        font_list: 0,
        portrait: app_core::is_portrait(dev_pick_cf.app.orientation),
        previous: Some(book_a_ptr),
        pointer: Some(app_core::PointerSettings::from_persisted(pick_custom_ptr)),
        resolve_place: true,
        resume_at_start: true,
    });
    dev_pick_cf.run_queued();
    assert!(
        dev_pick_cf.log[log_pick_cf..].iter().any(|e| matches!(
            e,
            LibraryEvent::Loaded {
                book_id,
                request_tag,
                ..
            } if *book_id == book_b_id && *request_tag == app_core::loaded_request_tag(951)
        )),
        "Library pick must not hit the same-book TypeRelayout Custom guard: {:?}",
        &dev_pick_cf.log[log_pick_cf..]
    );
}

#[test]
fn type_sheet_cache_probe_rejects_invalid_utf8_labels_and_bad_toc_offsets() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 24, 423));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);

    let portrait = app_core::is_portrait(device.app.orientation);
    let ts = device.app.type_settings();
    let index = usize::from(
        ReaderSource::from_book_id(device.app.book_id)
            .sd_index()
            .unwrap(),
    );
    assert!(storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        ts,
        portrait,
    ));

    let cache_dir = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    let book_path = format!("{cache_dir}/BOOK.BIN");
    let orig_book = card.read(&book_path).expect("complete BOOK.BIN");

    // Corrupt title UTF-8 byte in BOOK.BIN while keeping header sizes intact.
    let header_bytes: &[u8; proto::cache::BOOK_V2_HEADER_BYTES] = orig_book
        [..proto::cache::BOOK_V2_HEADER_BYTES]
        .try_into()
        .unwrap();
    let header = proto::cache::decode_book_v2_header(header_bytes).unwrap();
    assert!(header.title_text_bytes > 0);
    let title_at = proto::cache::BOOK_V2_HEADER_BYTES
        + usize::from(header.section_count) * proto::cache::BOOK_V2_SECTION_RECORD_BYTES
        + usize::from(header.toc_count) * proto::cache::TOC_RECORD_BYTES
        + header.toc_text_bytes as usize;
    let mut bad_utf8 = orig_book.clone();
    bad_utf8[title_at] = 0xFF;
    card.delete(&book_path);
    card.put_short(&book_path, &bad_utf8);
    assert!(
        !storage::book_build::target_layout_cached(
            &mut device.card,
            index,
            &device.store,
            ts,
            portrait,
        ),
        "BOOK.BIN with invalid UTF-8 label must fail cache probe"
    );

    // Corrupt first TOC record's title offset (bytes 0..4) while keeping title_len valid.
    assert!(header.toc_count > 0);
    let toc_at = proto::cache::BOOK_V2_HEADER_BYTES
        + usize::from(header.section_count) * proto::cache::BOOK_V2_SECTION_RECORD_BYTES;
    let orig_toc =
        proto::cache::decode_toc(&orig_book[toc_at..toc_at + proto::cache::TOC_RECORD_BYTES])
            .unwrap();
    assert!(orig_toc.title_len > 0);
    let mut bad_toc = orig_book.clone();
    bad_toc[toc_at..toc_at + 4].copy_from_slice(&(header.toc_text_bytes + 1).to_le_bytes());
    card.delete(&book_path);
    card.put_short(&book_path, &bad_toc);
    assert!(
        !storage::book_build::target_layout_cached(
            &mut device.card,
            index,
            &device.store,
            ts,
            portrait,
        ),
        "BOOK.BIN with out-of-bounds TOC offset must fail cache probe"
    );

    // Per-section mismatch check (#20): keep header.total_pages intact while shifting
    // 1 page from section 0 to section 1 in BOOK.BIN so section files disagree 1-to-1.
    assert!(header.section_count >= 2);
    let rec0_at = proto::cache::BOOK_V2_HEADER_BYTES;
    let rec1_at = rec0_at + proto::cache::BOOK_V2_SECTION_RECORD_BYTES;
    let mut rec0 = proto::cache::decode_book_v2_section(
        &orig_book[rec0_at..rec0_at + proto::cache::BOOK_V2_SECTION_RECORD_BYTES],
    )
    .unwrap();
    let mut rec1 = proto::cache::decode_book_v2_section(
        &orig_book[rec1_at..rec1_at + proto::cache::BOOK_V2_SECTION_RECORD_BYTES],
    )
    .unwrap();
    assert!(rec0.page_count >= 2);
    rec0.page_count -= 1;
    rec1.start_page -= 1;
    rec1.page_count += 1;
    let mut mismatched_book = orig_book.clone();
    proto::cache::encode_book_v2_section(
        rec0,
        &mut mismatched_book[rec0_at..rec0_at + proto::cache::BOOK_V2_SECTION_RECORD_BYTES],
    )
    .unwrap();
    proto::cache::encode_book_v2_section(
        rec1,
        &mut mismatched_book[rec1_at..rec1_at + proto::cache::BOOK_V2_SECTION_RECORD_BYTES],
    )
    .unwrap();
    card.delete(&book_path);
    card.put_short(&book_path, &mismatched_book);
    assert!(
        !storage::book_build::target_layout_cached(
            &mut device.card,
            index,
            &device.store,
            ts,
            portrait,
        ),
        "BOOK.BIN whose section record page_count disagrees with its section file must fail cache probe"
    );

    // Restore valid BOOK.BIN, then switch to Large so BOOK.BIN now describes Large while
    // Medium's section files + CONT.BIN + valid BOOK.BIN labels/TOC remain on card -> hit!
    card.delete(&book_path);
    card.put_short(&book_path, &orig_book);
    assert!(storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        ts,
        portrait,
    ));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(display::font::FontSize::Large),
    });
    device.touch(UiAction::DismissReadingOverlay);
    let large_ts = device.app.type_settings();
    assert!(storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        ts,
        portrait,
    ));
    assert!(storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        large_ts,
        portrait,
    ));

    // Delete BOOK.BIN while Medium/Large sections + CONT.BIN remain -> must fail both branches!
    card.delete(&book_path);
    assert!(
        !storage::book_build::target_layout_cached(
            &mut device.card,
            index,
            &device.store,
            ts,
            portrait,
        ),
        "section-reindex hit must require readable source-matching BOOK.BIN labels/TOC"
    );

    // Restore Medium BOOK.BIN, then remove all section files -> BOOK.BIN alone without its
    // section files must report false instead of skipping the open loading plate.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(display::font::FontSize::Medium),
    });
    assert!(storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        ts,
        portrait,
    ));
    for sec in card.list(&format!("{cache_dir}/SECTIONS")) {
        card.delete(&format!("{cache_dir}/SECTIONS/{sec}"));
    }
    assert!(
        !storage::book_build::target_layout_cached(
            &mut device.card,
            index,
            &device.store,
            ts,
            portrait,
        ),
        "BOOK.BIN without its section files must not claim cache hit"
    );
}

#[test]
fn type_sheet_aborts_on_anchor_or_build_retry_exhaustion_and_toc_text_read_fault() {
    use display::font::FontSize;

    // 1. Exhausted anchor resolution (PLACE_READ_REFUSALS) must emit BookOpenFailed and restore
    //    prior typography rather than committing deferred pointer settings without the saved place.
    let card_anchor = Card::blank();
    card_anchor.put("BOOKS/Long.epub", &epub("Long", 24, 430));
    let mut dev_anchor = touch_device(&card_anchor);
    dev_anchor.touch(UiAction::OpenView(AppView::Library));
    dev_anchor.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..8 {
        dev_anchor.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_anchor.touch(UiAction::ChapterNext);
    }
    let cache_anchor = format!("READER/CACHE2/{}", card_anchor.list("READER/CACHE2")[0]);
    dev_anchor.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_anchor.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_anchor.delete(&format!("{cache_anchor}/CONT.BIN"));
    card_anchor
        .disk
        .refuse_reads_with_magic_after_write(Some(*b"X4PL"), 1);
    dev_anchor.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_anchor.run_queued();
    let expected_tag = app_core::loaded_request_tag(
        dev_anchor
            .host
            .type_relayout_request_id
            .expect("relayout id"),
    );
    let log_before_anchor = dev_anchor.log.len();
    for _ in 0..16 {
        if !dev_anchor
            .task
            .type_relayout_place_pending(dev_anchor.host.type_relayout_request_id)
        {
            break;
        }
        dev_anchor.step_background();
    }
    assert!(!dev_anchor
        .task
        .type_relayout_place_pending(dev_anchor.host.type_relayout_request_id));
    assert!(
        dev_anchor.log[log_before_anchor..].iter().any(|e| matches!(
            e,
            LibraryEvent::BookOpenFailed {
                catalog_mismatch: false,
                request_tag,
                ..
            } if *request_tag == expected_tag
        )),
        "anchor exhaustion must emit tagged BookOpenFailed, got {:?}",
        &dev_anchor.log[log_before_anchor..]
    );
    assert!(
        !dev_anchor.log[log_before_anchor..].iter().any(|e| matches!(
            e,
            LibraryEvent::Loaded {
                place_pending: false,
                ..
            }
        ))
    );
    dev_anchor.settle();
    card_anchor.disk.refuse_reads_with_magic(None);
    assert_eq!(dev_anchor.app.font_size, FontSize::Medium);
    assert!(!dev_anchor.app.touch_relayout_pending);
    assert!(dev_anchor.task.pending_progress.is_none());
    dev_anchor.sleep();
    assert_eq!(touch_device(&card_anchor).app.font_size, FontSize::Medium);

    // 2. Repeated BackgroundStep::Retry during an active progressive TypeRelayout must hit the
    //    bounded relayout retry budget and emit BookOpenFailed instead of wedging sleep/relayout.
    let card_build = Card::blank();
    card_build.put("BOOKS/Long.epub", &epub("Long", 24, 431));
    let mut dev_build = touch_device(&card_build);
    dev_build.touch(UiAction::OpenView(AppView::Library));
    dev_build.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..12 {
        dev_build.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_build.touch(UiAction::ChapterNext);
    }
    let cache_build = format!("READER/CACHE2/{}", card_build.list("READER/CACHE2")[0]);
    dev_build.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_build.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_build.delete(&format!("{cache_build}/CONT.BIN"));
    dev_build.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_build.run_queued();
    assert!(dev_build
        .task
        .type_relayout_place_pending(dev_build.host.type_relayout_request_id));
    let build_tag = app_core::loaded_request_tag(
        dev_build
            .host
            .type_relayout_request_id
            .expect("relayout id"),
    );
    let log_before_build = dev_build.log.len();
    for _ in 0..8 {
        if !dev_build
            .task
            .type_relayout_place_pending(dev_build.host.type_relayout_request_id)
        {
            break;
        }
        card_build.disk.refuse_read_in(Some(0));
        dev_build.step_background();
    }
    card_build.disk.refuse_read_in(None);
    assert_eq!(dev_build.store.type_settings().size, FontSize::Medium);
    assert!(!dev_build
        .task
        .type_relayout_place_pending(dev_build.host.type_relayout_request_id));
    assert!(
        dev_build.log[log_before_build..].iter().any(|e| matches!(
            e,
            LibraryEvent::BookOpenFailed {
                catalog_mismatch: false,
                request_tag,
                ..
            } if *request_tag == build_tag
        )),
        "relayout build retry exhaustion must emit tagged BookOpenFailed, got {:?}",
        &dev_build.log[log_before_build..]
    );
    dev_build.settle();
    assert!(dev_build.task.background_build.is_none());
    assert_eq!(dev_build.app.font_size, FontSize::Medium);
    assert!(!dev_build.app.touch_relayout_pending);
    dev_build.sleep();
    assert_eq!(touch_device(&card_build).app.font_size, FontSize::Medium);

    // 3. Read failure inside BOOK.BIN's TOC text table must be rejected by target_layout_cached
    //    even when title/author label byte counts are zero.
    let card_toc = Card::blank();
    card_toc.put("BOOKS/ManyChapters.epub", &epub("A", 120, 432));
    let mut dev_toc = touch_device(&card_toc);
    dev_toc.touch(UiAction::OpenView(AppView::Library));
    dev_toc.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let cache_toc = format!("READER/CACHE2/{}", card_toc.list("READER/CACHE2")[0]);
    let toc_book_path = format!("{cache_toc}/BOOK.BIN");
    let orig_toc_book = card_toc.read(&toc_book_path).expect("complete BOOK.BIN");
    let hdr_bytes: &[u8; proto::cache::BOOK_V2_HEADER_BYTES] = orig_toc_book
        [..proto::cache::BOOK_V2_HEADER_BYTES]
        .try_into()
        .unwrap();
    let mut toc_hdr = proto::cache::decode_book_v2_header(hdr_bytes).unwrap();
    assert!(
        toc_hdr.toc_text_bytes > 512,
        "test requires TOC text spanning multiple 512-byte sectors"
    );
    toc_hdr.title_text_bytes = 0;
    toc_hdr.author_text_bytes = 0;
    let mut zero_label_book = orig_toc_book.clone();
    proto::cache::encode_book_v2_header(
        toc_hdr,
        &mut zero_label_book[..proto::cache::BOOK_V2_HEADER_BYTES],
    )
    .unwrap();
    zero_label_book.truncate(proto::cache::book_v2_cache_size(toc_hdr));
    let toc_text_end = proto::cache::book_v2_title_offset(toc_hdr);
    let toc_text_start = toc_text_end - toc_hdr.toc_text_bytes as usize;
    let toc_sector_start = toc_text_start.next_multiple_of(512);
    assert!(
        toc_sector_start + 512 <= toc_text_end,
        "aligned 512-byte sector must lie strictly within TOC text"
    );
    assert!(
        !zero_label_book.windows(4).any(|w| w == b"QQQQ"),
        "sentinel magic must appear only inside injected TOC text sector"
    );
    zero_label_book[toc_sector_start..toc_sector_start + 512].fill(b'Q');
    card_toc.delete(&toc_book_path);
    card_toc.put_short(&toc_book_path, &zero_label_book);

    let portrait = app_core::is_portrait(dev_toc.app.orientation);
    let ts = dev_toc.app.type_settings();
    let idx_toc = usize::from(
        ReaderSource::from_book_id(dev_toc.app.book_id)
            .sd_index()
            .unwrap(),
    );
    assert!(storage::book_build::target_layout_cached(
        &mut dev_toc.card,
        idx_toc,
        &dev_toc.store,
        ts,
        portrait,
    ));
    card_toc.disk.refuse_reads_with_magic(Some(*b"QQQQ"));
    let hit = storage::book_build::target_layout_cached(
        &mut dev_toc.card,
        idx_toc,
        &dev_toc.store,
        ts,
        portrait,
    );
    card_toc.disk.refuse_reads_with_magic(None);
    assert!(
        !hit,
        "target_layout_cached must fail when reading a sector strictly inside TOC text fails"
    );
    assert!(storage::book_build::target_layout_cached(
        &mut dev_toc.card,
        idx_toc,
        &dev_toc.store,
        ts,
        portrait,
    ));
}

#[test]
fn type_sheet_cache_probe_anchor_remapping_reboot_persistence_and_failure_recovery() {
    use app_core::touch::{SwipePolicy, TouchModal};
    use app_core::RefreshPlanner;
    use display::font::{FontSize, LineSpacing};

    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 6, 423));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);

    // Turn several pages into the book so anchor resolution has non-zero position to preserve.
    for _ in 0..4 {
        device.touch(UiAction::PageNext);
    }
    let page_before = device.app.page;
    let total_medium = device.app.sd_total_pages;
    assert!(page_before > 0);
    assert!(total_medium > 5);
    let expected_anchor = device.store.anchor_for_global_page(page_before).unwrap();

    // Open TouchHub -> Aa -> TouchTypeSheet.
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    assert_eq!(device.app.reading_overlay, ReadingOverlay::TouchTypeSheet);

    // Refused close-out preserves pre-edit settings without mutating disk pointer.
    let pre_fail_size = device.app.font_size;
    card.disk.refuse_next_writes(u32::MAX);
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::LineSpacing,
        value: SettingValue::LineSpacing(LineSpacing::Relaxed),
    });
    card.disk.refuse_next_writes(0);
    assert_eq!(device.app.font_size, pre_fail_size);
    assert_eq!(device.app.line_spacing, LineSpacing::Normal);
    assert!(!device.app.touch_relayout_pending);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));

    let portrait = app_core::is_portrait(device.app.orientation);
    let medium_settings = device.app.type_settings();
    let index = usize::from(
        ReaderSource::from_book_id(device.app.book_id)
            .sd_index()
            .unwrap(),
    );

    let mut planner = RefreshPlanner::new();
    let sheet_req = device.app.render_request(RenderKind::Page);
    planner.record_render(sheet_req, display::epd::RefreshMode::Fast);

    let tap = |app: app_core::ReaderState, action| {
        app.apply_input(
            app_core::ReducerContext::new(1, 3),
            InputEvent::Touch {
                action,
                frame_epoch: 1,
            },
        )
    };
    let sampled_app = tap(
        device.app,
        UiAction::SetSetting {
            key: SettingKey::FontSize,
            value: SettingValue::FontSize(FontSize::Large),
        },
    );
    let sample_req = sampled_app.render_request(RenderKind::Page);
    planner.record_render(sample_req, display::epd::RefreshMode::Fast);
    let mut large_app = tap(sampled_app, UiAction::DismissReadingOverlay);
    large_app.set_touch_relayout_pending(true);
    let large_settings = large_app.type_settings();

    // Target Large layout is NOT cached yet -> OpenPlate::TypeRelayout draws the page it leaves, with no targets.
    assert!(storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        medium_settings,
        portrait,
    ));
    assert!(!storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        large_settings,
        portrait,
    ));
    let large_cmd =
        app_core::storage_command_for_transition(&sampled_app, &large_app, 901).unwrap();
    let plate = storage::views::open_loading_plate_request_for_touch_display(
        &large_cmd,
        &mut device.card,
        &device.store,
        &planner,
    );
    let plate_req = match plate {
        storage::views::OpenPlate::TypeRelayout(request) => request,
        other => panic!("expected OpenPlate::TypeRelayout, got {other:?}"),
    };
    assert!(plate_req.reading_overlay.is_none());
    assert!(plate_req.touch_reading_hub.relayout_pending());
    assert!(!plate_req.touch_reading_hub.type_sample());
    assert_eq!(plate_req.type_settings(), large_settings);

    // The plate is the page the reader left under a note, or the ordinary
    // loading plate once that page is not resident. Neither takes a touch.
    let draw = |request| {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        assert!(storage::views::render_sd_reading_while_with_hit_map(
            &mut fb,
            request,
            &device.store,
            || true,
            &mut map,
        ));
        assert_eq!(map.modal, TouchModal::Plate);
        assert_eq!(map.swipe, SwipePolicy::NONE);
        assert_eq!(map.len(), 0);
        fb.bytes().to_vec()
    };
    let departed = draw(plate_req);
    let loading = draw(app_core::RenderRequest {
        page: u32::MAX,
        ..plate_req
    });
    assert_ne!(departed, loading);

    // 1. Perform the real relayout (FontSize::Large -> LineSpacing::Relaxed) on FAT disk and verify anchor preservation.
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(display::font::FontSize::Large),
    });
    assert_eq!(device.app.font_size, FontSize::Large);
    assert_eq!(device.app.reading_overlay, ReadingOverlay::None);
    assert!(!device.app.touch_relayout_pending);
    assert!(device.app.sd_total_pages > total_medium);
    let large_page = device.app.page;
    let large_anchor = device.store.anchor_for_global_page(large_page).unwrap();
    assert_eq!(large_anchor.spine, expected_anchor.spine);
    assert!(large_anchor <= expected_anchor);
    assert!(
        large_page + 1 >= device.app.sd_total_pages
            || device
                .store
                .anchor_for_global_page(large_page + 1)
                .is_some_and(|next| next > expected_anchor),
        "relayout landing page must contain expected_anchor"
    );

    // Flipping back to Medium finds its complete section cache -> target_layout_cached == true -> OpenPlate::None!
    assert!(storage::book_build::target_layout_cached(
        &mut device.card,
        index,
        &device.store,
        medium_settings,
        portrait,
    ));
    device.sample_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Medium),
    });
    let mut back_planner = RefreshPlanner::new();
    back_planner.record_render(
        device.app.render_request(RenderKind::Page),
        display::epd::RefreshMode::Fast,
    );
    let back_to_medium_cmd = app_core::StorageCommand::OpenBook {
        request_id: 902,
        book_id: device.app.book_id,
        index: index as u16,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: device.app.chapter,
        target_pages: large_page as u16,
        type_settings: medium_settings,
        font_list: 0,
        portrait,
        previous: Some(device.app.persisted()),
        pointer: Some(app_core::PointerSettings::from_persisted(
            device.app.persisted(),
        )),
        resolve_place: true,
        resume_at_start: true,
    };
    assert_eq!(
        storage::views::open_loading_plate_request_for_touch_display(
            &back_to_medium_cmd,
            &mut device.card,
            &device.store,
            &back_planner,
        ),
        storage::views::OpenPlate::None
    );

    // Valid edit + reboot persistence: remapped position and type settings persist cleanly
    // with no persisted modal/pending flags.
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Small),
    });
    let small_page = device.app.page;
    assert_eq!(device.app.font_size, FontSize::Small);
    device.sleep();

    let mut rebooted = touch_device(&card);
    assert_eq!(rebooted.app.font_size, FontSize::Small);
    assert_eq!(rebooted.app.reading_overlay, ReadingOverlay::None);
    assert!(!rebooted.app.touch_relayout_pending);
    rebooted.touch(UiAction::OpenView(AppView::Reading));
    assert_eq!(rebooted.app.page, small_page);

    // Unreadable EPUB/content on an uncached layout routes to unreadable recovery and rolls back type settings.
    let mut faulty = touch_device(&card);
    faulty.touch(UiAction::OpenView(AppView::Reading));
    faulty.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    faulty.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    let epub_len = card.read("BOOKS/Alpha.epub").expect("epub on card").len();
    card.delete("BOOKS/Alpha.epub");
    card.put("BOOKS/Alpha.epub", &vec![0u8; epub_len]);
    card.delete(&format!("{cache}/CONT.BIN"));
    faulty.choose_type(UiAction::SetSetting {
        key: SettingKey::LineSpacing,
        value: SettingValue::LineSpacing(LineSpacing::Compact),
    });
    assert!(faulty.app.book_unreadable());
    assert_eq!(faulty.app.line_spacing, LineSpacing::Normal);
    assert_eq!(faulty.app.reading_overlay, ReadingOverlay::None);
    assert!(!faulty.app.touch_relayout_pending);

    // Truncated header-only BOOK.BIN (without complete sections) must report false cleanly.
    let cache_dir = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    for sec in card.list(&format!("{cache_dir}/SECTIONS")) {
        card.delete(&format!("{cache_dir}/SECTIONS/{sec}"));
    }
    let book_path = format!("{cache_dir}/BOOK.BIN");
    let full_book = card.read(&book_path).expect("complete BOOK.BIN");
    assert!(full_book.len() > proto::cache::BOOK_V2_HEADER_BYTES);
    card.delete(&book_path);
    card.put(&book_path, &full_book[..proto::cache::BOOK_V2_HEADER_BYTES]);
    assert!(
        !storage::book_build::target_layout_cached(
            &mut rebooted.card,
            index,
            &rebooted.store,
            rebooted.app.type_settings(),
            portrait,
        ),
        "header-only BOOK.BIN without body or section files must not claim cache hit"
    );
}

#[test]
fn type_relayout_post_stage_abort_restores_layout_and_handles_unreadable_rollback() {
    use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
    use display::font::FontSize;

    // 1. Readable rollback: after provisional Large Loaded, build exhaustion must restore
    //    ReaderStore to Medium + outgoing page so rendering shows Page, not Loading Plate.
    let card_ok = Card::blank();
    card_ok.put("BOOKS/Long.epub", &epub("Long", 24, 434));
    let mut dev_ok = touch_device(&card_ok);
    dev_ok.touch(UiAction::OpenView(AppView::Library));
    dev_ok.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..10 {
        dev_ok.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_ok.touch(UiAction::ChapterNext);
    }
    let old_page = dev_ok.app.page;
    let cache_ok = format!("READER/CACHE2/{}", card_ok.list("READER/CACHE2")[0]);
    dev_ok.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_ok.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_ok.delete(&format!("{cache_ok}/CONT.BIN"));
    dev_ok.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_ok.run_queued();
    let tag_ok = app_core::loaded_request_tag(
        dev_ok
            .host
            .type_relayout_request_id
            .expect("active relayout request"),
    );
    let log_ok = dev_ok.log.len();
    for _ in 0..8 {
        if !dev_ok
            .task
            .type_relayout_place_pending(dev_ok.host.type_relayout_request_id)
        {
            break;
        }
        card_ok.disk.refuse_read_in(Some(0));
        dev_ok.step_background();
    }
    card_ok.disk.refuse_read_in(None);
    assert!(dev_ok.log[log_ok..].iter().any(|e| matches!(
        e,
        LibraryEvent::BookOpenFailed { request_tag, .. } if *request_tag == tag_ok
    )));
    dev_ok.settle();
    assert_eq!(dev_ok.app.font_size, FontSize::Medium);
    assert_eq!(dev_ok.app.page, old_page);
    assert!(!dev_ok.app.book_unreadable());
    assert_eq!(dev_ok.store.type_settings().size, FontSize::Medium);
    let req_ok = dev_ok.app.render_request(app_core::RenderKind::Page);
    assert!(!storage::views::reader_shows_plate(req_ok, &dev_ok.store));
    assert!(old_page > 0);
    dev_ok.touch(UiAction::DismissReadingOverlay);
    assert_eq!(dev_ok.app.reading_overlay, ReadingOverlay::None);
    for _ in 0..old_page {
        dev_ok.touch(UiAction::PagePrev);
    }
    assert_eq!(dev_ok.app.page, 0);
    dev_ok.sleep();
    let rebooted_ok = touch_device(&card_ok);
    assert_eq!(rebooted_ok.app.page, 0);

    // 2. Unreadable rollback: if restoring the outgoing layout also fails after retries exhaust,
    //    storage must emit BookOpenUnreadable and Error rendering (no loading plate).
    let card_bad = Card::blank();
    card_bad.put("BOOKS/Long.epub", &epub("Long", 24, 435));
    let mut dev_bad = touch_device(&card_bad);
    dev_bad.touch(UiAction::OpenView(AppView::Library));
    dev_bad.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..10 {
        dev_bad.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        dev_bad.touch(UiAction::ChapterNext);
    }
    let cache_bad = format!("READER/CACHE2/{}", card_bad.list("READER/CACHE2")[0]);
    dev_bad.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    dev_bad.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card_bad.delete(&format!("{cache_bad}/CONT.BIN"));
    dev_bad.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    dev_bad.run_queued();
    let tag_bad = app_core::loaded_request_tag(
        dev_bad
            .host
            .type_relayout_request_id
            .expect("active relayout request"),
    );
    // Wipe sections and corrupt the EPUB before the final retry so rollback reload also fails.
    for sec in card_bad.list(&format!("{cache_bad}/SECTIONS")) {
        card_bad.delete(&format!("{cache_bad}/SECTIONS/{sec}"));
    }
    card_bad.delete(&format!("{cache_bad}/BOOK.BIN"));
    let epub_len = card_bad.read("BOOKS/Long.epub").unwrap().len();
    card_bad.delete("BOOKS/Long.epub");
    card_bad.put("BOOKS/Long.epub", &vec![0u8; epub_len]);
    let log_bad = dev_bad.log.len();
    for _ in 0..8 {
        if !dev_bad
            .task
            .type_relayout_place_pending(dev_bad.host.type_relayout_request_id)
        {
            break;
        }
        card_bad.disk.refuse_read_in(Some(0));
        dev_bad.step_background();
    }
    card_bad.disk.refuse_read_in(None);
    assert!(dev_bad.log[log_bad..].iter().any(|e| matches!(
        e,
        LibraryEvent::BookOpenUnreadable { request_tag, .. } if *request_tag == tag_bad
    )));
    dev_bad.settle();
    assert!(dev_bad.app.book_unreadable());
    assert_eq!(dev_bad.app.font_size, FontSize::Medium);
    let err_req = dev_bad.app.render_request(app_core::RenderKind::Page);
    assert!(err_req.book_unreadable());
    assert!(!storage::views::reader_shows_plate(err_req, &dev_bad.store));
}

#[test]
fn abandoned_build_step_with_moved_place_emits_loaded_before_unreadable_check() {
    use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
    use display::font::FontSize;

    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 28, 436));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..27 {
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::ChapterNext);
    }
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card.delete(&format!("{cache}/CONT.BIN"));
    device.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    device.run_queued();
    let relayout_id = device
        .host
        .type_relayout_request_id
        .expect("active relayout request");
    let tag = app_core::loaded_request_tag(relayout_id);
    assert!(device.task.type_relayout_place_pending(Some(relayout_id)));

    // Probe how many background steps reach the target anchor cleanly so we can
    // remove the active layout's section 000 (S<layout>000.BIN) right before that step.
    let probe_card = Card::blank();
    probe_card.put("BOOKS/Long.epub", &epub("Long", 28, 436));
    let mut probe = touch_device(&probe_card);
    probe.touch(UiAction::OpenView(AppView::Library));
    probe.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..27 {
        probe.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        probe.touch(UiAction::ChapterNext);
    }
    let probe_cache = format!("READER/CACHE2/{}", probe_card.list("READER/CACHE2")[0]);
    probe.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    probe.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    probe_card.delete(&format!("{probe_cache}/CONT.BIN"));
    probe.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    probe.run_queued();
    let probe_tag = app_core::loaded_request_tag(
        probe
            .host
            .type_relayout_request_id
            .expect("probe relayout request"),
    );
    let mut resolve_step = None;
    for step_idx in 0..32 {
        let log_before = probe.log.len();
        probe.step_background();
        if probe.log[log_before..].iter().any(|e| {
            matches!(
                e,
                LibraryEvent::Loaded {
                    position: Some(_),
                    place_pending: false,
                    request_tag,
                    ..
                } if *request_tag == probe_tag
            )
        }) {
            assert_ne!(
                probe.host.last_background_build_step,
                Some(storage::book_build::BackgroundStep::Abandoned)
            );
            resolve_step = Some(step_idx);
            break;
        }
    }
    let resolve_step = resolve_step.expect("probe should reach target anchor");

    // Step until resolve_step, deleting the active layout's section 0 right before that step
    // so reloading provisional reader_page 0 fails and leaves step == Abandoned while Moved settles.
    let mut sec0 = heapless::String::<16>::new();
    proto::cache::section_file_name(device.store.layout_key(), 0, &mut sec0);
    let sec0_name = sec0.as_str().to_string();
    let mut deleted_sec0 = false;
    for step_idx in 0..=resolve_step {
        if step_idx == resolve_step {
            let secs = card.list(&format!("{cache}/SECTIONS"));
            assert!(
                secs.contains(&sec0_name),
                "expected active section 0 file {sec0_name} in {secs:?}"
            );
            card.delete(&format!("{cache}/SECTIONS/{sec0_name}"));
            deleted_sec0 = true;
        }
        let log_before = device.log.len();
        device.step_background();
        if let Some(target) = device.log[log_before..].iter().find_map(|e| match e {
            LibraryEvent::Loaded {
                position: Some(target),
                place_pending: false,
                request_tag,
                ..
            } if *request_tag == tag => Some(*target),
            _ => None,
        }) {
            assert!(deleted_sec0);
            assert_eq!(
                device.host.last_background_build_step,
                Some(storage::book_build::BackgroundStep::Abandoned)
            );
            assert!(!card.list(&format!("{cache}/SECTIONS")).contains(&sec0_name));
            assert!(!device.store.covers_global_page(0, 0));
            assert!(device.task.background_build.is_none());
            assert!(device.store.covers_global_page(0, target));
            device.settle();
            assert!(!device.app.book_unreadable());
            assert_eq!(device.app.font_size, FontSize::Large);
            assert_eq!(touch_device(&card).app.font_size, FontSize::Large);
            return;
        }
    }
    panic!("expected PlaceOutcome::Moved(target) to settle even if build step ended Abandoned");
}

#[test]
fn relayout_unreadable_place_outcome_tries_outgoing_layout_before_error() {
    use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
    use display::font::FontSize;

    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 437));
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..10 {
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::ChapterNext);
    }
    let old_page = device.app.page;
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card.delete(&format!("{cache}/CONT.BIN"));
    device.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    device.run_queued();
    let tag = app_core::loaded_request_tag(
        device
            .host
            .type_relayout_request_id
            .expect("active relayout request"),
    );

    // Let background build resolve the target page offset on BOOK.BIN / end walk, then
    // temporarily delete the non-0000 target section? Easier: wipe the sections directory and
    // finish the build cleanly up to target, wait until PlaceTarget::Page resolves, or corrupt
    // Large sections by refusing the Large target section magic reads only? No: remove the
    // non-resident target section before the resolve slice? Actually deleting SECTIONS and
    // calling step_background once with a finished resume would still read EPUB; refusing writes
    // causes section rebuilds to fail, making Large unreadable during settle_on_a_readable_page!
    let log_before = device.log.len();
    for _ in 0..32 {
        if !device
            .task
            .type_relayout_place_pending(device.host.type_relayout_request_id)
        {
            break;
        }
        // Delete sections and fail card writes during settle_on_a_readable_page once Large walk finishes
        // or once target section becomes resolvable via missing section files.
        let mut secs = card.list(&format!("{cache}/SECTIONS"));
        secs.sort();
        if secs.len() > 1 {
            for s in secs {
                card.delete(&format!("{cache}/SECTIONS/{s}"));
            }
            // Refuse only the two Large write attempts inside resolve_pending_place
            // (target load + page 0 fallback -> PlaceOutcome::Unreadable), leaving
            // abort_relayout_resolution's outgoing Medium reload able to write and succeed.
            card.disk.refuse_next_writes(2);
            device.step_background();
            card.disk.refuse_next_writes(0);
            break;
        }
        device.step_background();
    }
    assert!(
        device.log[log_before..].iter().any(|e| matches!(
            e,
            LibraryEvent::BookOpenFailed {
                catalog_mismatch: false,
                request_tag,
                ..
            } if *request_tag == tag
        )),
        "PlaceOutcome::Unreadable during TypeRelayout must recover readable Medium layout with BookOpenFailed, got {:?}",
        &device.log[log_before..]
    );
    device.settle();
    assert_eq!(device.app.font_size, FontSize::Medium);
    assert_eq!(device.app.page, old_page);
    assert!(!device.app.book_unreadable());
    assert_eq!(device.store.type_settings().size, FontSize::Medium);
}

#[test]
fn refresh_catalog_with_flush_refusal_still_retires_lost_custom_font_relayout() {
    // A record that owes no place does not hold up the listing. One that owes
    // a page does, until the card takes it.
    for global_only in [true, false] {
        flush_refusal_retires_lost_custom_font_relayout(global_only);
    }
}

fn flush_refusal_retires_lost_custom_font_relayout(global_only: bool) {
    use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
    use display::font::{FontFamily, FontSize};

    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 438));
    // Install a valid custom font pack via existing helper or put minimal valid font pack?
    // Even without a full font pack on disk, we can arm custom_font_available on store + app,
    // enqueue the deferred Custom size relayout, then trigger RefreshCatalog with write refusal
    // (where load_custom_font_manifest sees no FONTS/ pack on card -> custom_font_available = false).
    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..10 {
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::ChapterNext);
    }
    device.store.set_custom_font(Some("CustomTest"), 1, &[]);
    device.app.custom_font_available = true;
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontFamily,
        value: SettingValue::FontFamily(FontFamily::Custom),
    });
    let cache = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    card.delete(&format!("{cache}/CONT.BIN"));
    device.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    device.run_queued();
    let tag = app_core::loaded_request_tag(
        device
            .host
            .type_relayout_request_id
            .expect("active Custom relayout"),
    );
    assert!(device
        .task
        .type_relayout_place_pending(device.host.type_relayout_request_id));
    assert_eq!(device.store.type_settings().family, FontFamily::Custom);

    // Stage pending progress + refuse writes so RefreshCatalog fails scan_books_after_flush!
    device.task.pending_progress = Some(storage::task::record_for_persisted(
        &device.store,
        device.app.persisted(),
    ));
    device.task.pending_progress_global_only = global_only;
    let log_before = device.log.len();
    card.disk.refuse_next_writes(u32::MAX);
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    card.disk.refuse_next_writes(0);
    if !global_only {
        assert!(device
            .task
            .type_relayout_place_pending(device.host.type_relayout_request_id));
        assert_eq!(device.app.font_family, FontFamily::Custom);
        assert_eq!(device.store.type_settings().family, FontFamily::Custom);
        assert!(device.task.catalog_refresh.owed);
        // The next background slice sends the refresh again.
        device.step_background();
        assert!(!device.task.catalog_refresh.owed);
        device.run_queued();
    }

    assert!(!device
        .task
        .type_relayout_place_pending(device.host.type_relayout_request_id));
    assert!(device.task.background_build.is_none());
    assert!(
        device.log[log_before..].iter().any(|e| matches!(
            e,
            LibraryEvent::BookOpenUnreadable { request_tag, .. } if *request_tag == tag
        )),
        "RefreshCatalog losing custom font must retire Custom relayout even if flush refuses: {:?}",
        &device.log[log_before..]
    );
    device.settle();
    assert_eq!(device.app.font_family, FontFamily::Literata);
    assert_eq!(device.app.font_size, FontSize::Medium);
    assert!(device.app.book_unreadable());
    let req = device.app.render_request(app_core::RenderKind::Page);
    assert!(!storage::views::reader_shows_plate(req, &device.store));
}

#[test]
fn sync_type_relayout_failed_pointer_write_uses_global_only_retry_and_survives_rollback() {
    use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
    use display::font::FontSize;

    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 20, 438));
    card.put("BOOKS/Beta.epub", &epub("Beta", 6, 439));
    let mut device = touch_device(&card);

    // Pre-warm Beta so its ordinary pick later tests ReadOnly + StorePointer refusal cleanly.
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 1,
        toggle_expand: false,
    });
    assert_eq!(device.app.view, AppView::Reading);

    // Open Alpha, move well inside the book, and pre-cache both Large and Medium layouts.
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let alpha_id = device.app.book_id;
    for _ in 0..10 {
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::ChapterNext);
    }
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    device.settle();
    assert_eq!(device.app.font_size, FontSize::Large);
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Medium),
    });
    device.settle();
    assert_eq!(device.app.font_size, FontSize::Medium);

    // Fail the global state write (MGST) on a synchronous cached Medium -> Large relayout.
    card.disk.refuse_writes_with_magic(Some(*b"MGST"));
    device.choose_type(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    card.disk.refuse_writes_with_magic(None);
    assert_eq!(device.app.book_id, alpha_id);
    assert_eq!(device.app.font_size, FontSize::Large);
    assert!(device.task.pending_progress.is_some());
    assert!(device.task.pending_progress_global_only);

    // Trigger a second Type edit from the same held page whose background build exhausts retries
    // and rolls back to Large: close_out must flush the global-only pointer rather than drop it.
    let alpha_dir = card
        .list("READER/CACHE2")
        .into_iter()
        .map(|d| format!("READER/CACHE2/{d}"))
        .find(|d| {
            card.list(d).contains(&"CONT.BIN".to_string())
                && card.list(&format!("{d}/SECTIONS")).len() > 8
        })
        .expect("Alpha cache directory");
    card.delete(&format!("{alpha_dir}/CONT.BIN"));
    device.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Small),
    });
    device.run_queued();
    let rollback_tag = app_core::loaded_request_tag(
        device
            .host
            .type_relayout_request_id
            .expect("active Small relayout"),
    );
    let log_rb = device.log.len();
    for _ in 0..8 {
        if !device
            .task
            .type_relayout_place_pending(device.host.type_relayout_request_id)
        {
            break;
        }
        card.disk.refuse_read_in(Some(0));
        device.step_background();
    }
    card.disk.refuse_read_in(None);
    assert!(device.log[log_rb..].iter().any(|e| matches!(
        e,
        LibraryEvent::BookOpenFailed { request_tag, .. } if *request_tag == rollback_tag
    )));
    device.settle();
    assert_eq!(device.app.font_size, FontSize::Large);
    device.sleep();
    assert_eq!(touch_device(&card).app.font_size, FontSize::Large);

    // Ordinary Library pick whose StorePointer write fails must stay in normal progress mode.
    let mut ord = touch_device(&card);
    ord.touch(UiAction::OpenView(AppView::Library));
    card.disk.refuse_writes_with_magic(Some(*b"MGST"));
    ord.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 1,
        toggle_expand: false,
    });
    card.disk.refuse_writes_with_magic(None);
    assert!(ord.task.pending_progress.is_some());
    assert!(!ord.task.pending_progress_global_only);
}

#[test]
fn removing_last_book_during_pending_chapter_jump_routes_to_home() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 36, 423));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    let book_id = device.app.book_id;
    let index = ReaderSource::from_book_id(book_id).sd_index().unwrap();
    let target_chapter = device.app.sd_chapter_count.saturating_sub(2);
    let request_id = device.host.latest_request.wrapping_add(1).max(1);
    device.host.latest_request = request_id;
    device.send(app_core::StorageCommand::JumpChapter {
        request_id,
        book_id,
        index,
        catalog_epoch: Some(device.app.catalog_epoch),
        chapter: target_chapter,
        origin_chapter: device.app.chapter,
        origin_page: device.app.page,
        type_settings: device.app.type_settings(),
        portrait: app_core::is_portrait(device.app.orientation),
    });
    device.run_queued();
    assert!(device.task.pending_place.is_some());
    assert!(device.app.touch_place_pending);
    assert!(device.store.book_index_is_partial());

    card.delete("BOOKS/Alpha.epub");
    let before = device.log.len();
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    let events = &device.log[before..];
    let scanned_pos = events
        .iter()
        .position(|e| matches!(e, LibraryEvent::Scanned { count: 0, .. }))
        .unwrap_or_else(|| panic!("expected Scanned {{ count: 0 }}, got {events:?}"));
    let failed_pos = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("expected BookOpenFailed(catalog_mismatch), got {events:?}"));
    assert!(
        scanned_pos < failed_pos,
        "Scanned(0) must precede BookOpenFailed so TouchFirst lands on Home: {events:?}"
    );
    assert_eq!(device.app.library_count, 0);
    assert_eq!(device.app.view, AppView::Home);
    assert!(!device.app.touch_place_pending);
    assert_eq!(device.app.active_book_epoch, None);
}

#[test]
fn removing_last_book_during_pending_type_relayout_routes_to_home() {
    use display::font::FontSize;

    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 24, 424));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    for _ in 0..8 {
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::ChapterNext);
    }
    let cache_dir = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
    card.delete(&format!("{cache_dir}/CONT.BIN"));
    device.choose_type_only(UiAction::SetSetting {
        key: SettingKey::FontSize,
        value: SettingValue::FontSize(FontSize::Large),
    });
    device.run_queued();
    assert!(device
        .task
        .type_relayout_place_pending(device.host.type_relayout_request_id));
    assert!(device.app.touch_relayout_pending);

    card.delete("BOOKS/Alpha.epub");
    let before = device.log.len();
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    let events = &device.log[before..];
    let scanned_pos = events
        .iter()
        .position(|e| matches!(e, LibraryEvent::Scanned { count: 0, .. }))
        .unwrap_or_else(|| panic!("expected Scanned {{ count: 0 }}, got {events:?}"));
    let failed_pos = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LibraryEvent::BookOpenFailed {
                    catalog_mismatch: true,
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("expected BookOpenFailed(catalog_mismatch), got {events:?}"));
    assert!(
        scanned_pos < failed_pos,
        "Scanned(0) must precede BookOpenFailed so TouchFirst lands on Home: {events:?}"
    );
    assert_eq!(device.app.library_count, 0);
    assert_eq!(device.app.view, AppView::Home);
    assert!(!device.app.touch_relayout_pending);
    assert_eq!(device.app.active_book_epoch, None);
}

#[test]
fn failed_sd_mount_during_refresh_keeps_resident_section_and_touch_targets() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 6, 426));

    let mut device = touch_device(&card);
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    let pages_before = device.store.page_count();
    assert!(pages_before > 0);
    let req = device.app.render_request(RenderKind::Page);
    assert!(!storage::views::reader_shows_plate(req, &device.store));
    let mut fb_before = display::fb::Framebuffer::new();
    let mut map_before = ui::hit_map::HitMap::EMPTY;
    storage::views::render_with_hit_map(&mut fb_before, req, &device.store, &mut map_before);
    assert!(
        map_before.len() >= 3,
        "expected reading touch targets, got {}",
        map_before.len()
    );

    card.disk.refuse_next_reads(u32::MAX);
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    card.disk.refuse_next_reads(0);

    assert_eq!(
        device.store.page_count(),
        pages_before,
        "failed SD mount must leave the resident reading section intact"
    );
    assert_eq!(device.app.view, AppView::Reading);
    assert!(!device.app.book_unreadable());
    let req_after = device.app.render_request(RenderKind::Page);
    assert!(!storage::views::reader_shows_plate(
        req_after,
        &device.store
    ));
    let mut fb_after = display::fb::Framebuffer::new();
    let mut map_after = ui::hit_map::HitMap::EMPTY;
    storage::views::render_with_hit_map(&mut fb_after, req_after, &device.store, &mut map_after);
    assert_eq!(map_after.len(), map_before.len());
    assert_eq!(fb_after.bytes(), fb_before.bytes());
}

/// The 12-hour clock is a saved setting. It comes back after a sleep whichever
/// record was written last: a settings save, a book open's pointer or a page
/// save. The time itself is the board clock's and is not on the card.
#[test]
fn clock_format_survives_sleep_through_settings_saves_opens_and_page_turns() {
    use app_core::{ClockFormat, WallClock};

    let card = Card::blank();
    card.put("BOOKS/One.epub", &epub("One", 3, 611));
    card.put("BOOKS/Two.epub", &epub("Two", 3, 612));
    let wake = |card: &Card| {
        let mut device = touch_device(card);
        device.app = device.app.with_clock(WallClock::at(9 * 60 + 41));
        device
    };
    let choose_format = |device: &mut Device, format| {
        device.touch(UiAction::OpenView(AppView::Settings));
        device.touch(UiAction::OpenClock);
        device.touch(UiAction::SetClockFormat(format));
        device.touch(UiAction::Back);
        assert_eq!(device.app.clock_format, format);
    };
    let open_row = |device: &mut Device, row| {
        device.touch(UiAction::OpenView(AppView::Library));
        device.touch(UiAction::ListRow {
            view: AppView::Library,
            row,
            toggle_expand: false,
        });
        assert_eq!(device.app.view, AppView::Reading);
    };

    // A reader with a book open chooses the 12-hour clock in Settings.
    let mut device = wake(&card);
    assert_eq!(device.app.clock_format, ClockFormat::TwentyFourHour);
    open_row(&mut device, 0);
    choose_format(&mut device, ClockFormat::TwelveHour);
    device.sleep();

    // Opening another book writes the pointer record. It keeps the format.
    let mut device = wake(&card);
    assert_eq!(device.app.clock_format, ClockFormat::TwelveHour);
    open_row(&mut device, 1);
    device.sleep();

    // So does a page save.
    let mut device = wake(&card);
    assert_eq!(device.app.clock_format, ClockFormat::TwelveHour);
    device.touch(UiAction::OpenView(AppView::Reading));
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.touch(UiAction::ChapterNext);
    assert_eq!(device.app.chapter, 1);
    device.sleep();

    // Choosing the 24-hour clock again is saved the same way.
    let mut device = wake(&card);
    assert_eq!(device.app.clock_format, ClockFormat::TwelveHour);
    assert_eq!(device.app.chapter, 1);
    choose_format(&mut device, ClockFormat::TwentyFourHour);
    device.sleep();
    assert_eq!(wake(&card).app.clock_format, ClockFormat::TwentyFourHour);
}

fn hub_ticks(device: &Device) -> ui::chapter_ticks::ChapterTicks {
    storage::views::reading_hub_chapter_ticks(
        device.app.render_request(RenderKind::Page),
        &device.store,
    )
}

fn open_first_book_only(device: &mut Device) {
    device.touch(UiAction::OpenView(AppView::Library));
    device.touch_only(UiAction::ListRow {
        view: AppView::Library,
        row: 0,
        toggle_expand: false,
    });
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading);
}

/// The hub's ticks through real storage: none while the book is building,
/// then one where each chapter after the first opens.
#[test]
fn touch_hub_chapter_ticks_wait_for_the_whole_index() {
    const CHAPTERS: usize = 6;
    let card = Card::blank();
    card.put("BOOKS/Ticks.epub", &epub("Ticks", CHAPTERS, 562));
    let mut device = touch_device(&card);
    open_first_book_only(&mut device);
    device.touch_only(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
    device.run_queued();

    assert!(
        device.store.book_index_is_partial(),
        "the walk is suspended"
    );
    assert_eq!(device.app.sd_total_pages, 0);
    assert!(hub_ticks(&device).is_empty());

    device.settle();
    assert!(!device.store.book_index_is_partial(), "the build finished");
    let total = device.app.sd_total_pages;
    let starts: Vec<u32> = (1..CHAPTERS)
        .map(|chapter| u32::from(device.app.sd_chapter_pages[chapter]))
        .collect();
    let expected: Vec<u16> = starts
        .iter()
        .map(|start| (start * 1000 / total) as u16)
        .collect();
    assert_eq!(hub_ticks(&device).as_slice(), expected.as_slice());

    // Each tick is the page where the hub's chapter label changes.
    for (index, &start) in starts.iter().enumerate() {
        let chapter = index as u16 + 1;
        assert_eq!(device.store.current_chapter_for_page(start), chapter);
        assert_eq!(
            device.store.current_chapter_for_page(start - 1),
            chapter - 1
        );
    }

    // A place still resolving has no page to measure from.
    let mut pending = device.app;
    pending.touch_place_pending = true;
    let pending_request = pending.render_request(RenderKind::Page);
    assert!(storage::views::reading_hub_chapter_ticks(pending_request, &device.store).is_empty());

    // The store's pages are portrait pages, so a landscape request has none.
    let mut turned = device.app;
    turned.orientation = DisplayOrientation::LandscapeButtonsBottom;
    let turned_request = turned.render_request(RenderKind::Page);
    assert!(storage::views::reading_hub_chapter_ticks(turned_request, &device.store).is_empty());

    // The same index marked partial, as a book over the spine cap stays,
    // gets no ticks even when the page total matches.
    device.store.commit_book_index(total, true);
    assert!(device.store.chapter_break_pages().count() > 1);
    assert!(hub_ticks(&device).is_empty());
    device.store.commit_book_index(total, false);
    assert_eq!(hub_ticks(&device).as_slice(), expected.as_slice());

    // A total from another layout does not match the index.
    let mut other_total = device.app;
    other_total.sd_total_pages = total + 1;
    let other_request = other_total.render_request(RenderKind::Page);
    assert!(storage::views::reading_hub_chapter_ticks(other_request, &device.store).is_empty());
}

#[test]
fn touch_hub_single_chapter_book_has_no_chapter_ticks() {
    let card = Card::blank();
    card.put("BOOKS/One.epub", &epub("One", 1, 563));
    let mut device = touch_device(&card);
    open_first_book_only(&mut device);
    device.settle();
    assert!(!device.store.book_index_is_partial());
    assert!(device.app.sd_total_pages > 1);
    assert!(hub_ticks(&device).is_empty());
}
