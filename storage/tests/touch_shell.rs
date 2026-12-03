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
        .any(|t| t.tap == Some(UiAction::OpenReadingOverlay(ReadingOverlay::BezelSheet))));

    // Transitional BezelSheet in Portrait & Contents view
    device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::BezelSheet));
    let sheet_map = render_and_assert_invariants(&device, "Reading BezelSheet");
    assert_eq!(sheet_map.len(), 4);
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
