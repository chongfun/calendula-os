#![cfg(feature = "touch-ui")]

mod support;

use app_core::touch::{UiAction, MAX_HIT_TARGETS};
use app_core::{
    AppView, Button, DisplayOrientation, InputEvent, LibraryEvent, ReaderSource, ReadingOverlay,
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

    // Enter folder ("Shelf/" is row 1), render nested folder view with "up" header Back target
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
    assert_eq!(sheet_map.len(), 9);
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
        LibraryEvent::CustomFont { available: false },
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
        LibraryEvent::CustomFont { available: true },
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

#[allow(dead_code)]
fn _unused_button_witness() -> Button {
    Button::Power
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
    let card = Card::blank();
    card.put("BOOKS/Long.epub", &epub("Long", 24, 407));

    let mut device = touch_device(&card);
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
    device.step_background();
    device.settle();
    assert!(!device.app.touch_place_pending);
    assert!(!device.task.background_owed(&device.store, Some(landed_req)));
    assert_eq!(device.app.chapter, target_chapter);
    assert!(device.app.page > landed_req.page);
    // Turning a page on the resolved chapter retires the stopped landing hold cleanly.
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
}
