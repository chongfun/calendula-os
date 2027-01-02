use crate::{
    render::{render_shell, ReadingSheetStatus},
    UiBook, UiImageMode, UiLibraryStatus, UiOrientation, UiRefreshPolicy, UiShell, UiSyncStatus,
    UiTocItem, UiView,
};
use app_core::{
    AppView, Button, DisplayOrientation, FrontButtons, ImageMode, RefreshPolicy, RenderRequest,
    SyncError, SyncStatus,
};
use display::fb::{FbFrame, Framebuffer};
use display::font::{draw_text, literata_display, literata_small, measure_text, FontStyle};
use display::render::draw_ascii;
use display::Rect;

#[derive(Clone, Copy, Debug)]
pub struct UiRenderModel<'a> {
    pub active_book: UiBook<'a>,
    pub library_status: UiLibraryStatus,
    pub library_entries: &'a [crate::UiLibraryRow<'a>],
    /// The folder being shown, or empty at the library root.
    pub library_folder: &'a str,
    /// Absolute row number of `library_entries[0]`; the resident window
    /// the firmware streamed in around the current selection.
    pub library_window_start: u16,
    pub chapters: &'a [UiTocItem<'a>],
    /// Absolute TOC index of `chapters[0]` and the full on-disk chapter
    /// count; long TOCs stream a window around the visible rows.
    pub chapters_window_start: u16,
    pub chapters_total: u16,
    pub chapter_subsections: &'a [u8],
    /// Current chapter title resolved over the whole book; empty for built-in
    /// books or before a book is open. See `UiShell::chapter_title`.
    pub chapter_title: &'a str,
    pub custom_font_name: &'a str,
}

#[cfg(feature = "touch-ui")]
pub use crate::touch_render::draw_type_relayout_notice;
#[cfg(feature = "touch-ui")]
pub use crate::type_sample::{draw_type_sample, type_sample_bounds, TYPE_SAMPLE_TEXT};

#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug)]
pub struct ReadingHubModel<'a> {
    pub book_title: &'a str,
    pub chapter_title: &'a str,
    pub custom_font_name: &'a str,
    pub chapter_index: u16,
    pub chapter_count: Option<u16>,
    pub page_current: Option<u32>,
    pub page_total: Option<u32>,
    pub can_prev_chapter: bool,
    pub can_next_chapter: bool,
    pub place_pending: bool,
    pub build_percent: Option<u8>,
    /// Chapter breaks to mark on the progress rule. Filled only for a book
    /// whose whole index is built, and drawn only beside a page total.
    pub chapter_ticks: crate::chapter_ticks::ChapterTicks,
}

/// The drawing frame for an orientation: where `set_pixel` coordinates put
/// ink on the panel as held. Every renderer sets this before drawing; the
/// framebuffer is a long-lived static that remembers the previous frame.
pub fn fb_frame(orientation: DisplayOrientation) -> FbFrame {
    match orientation {
        DisplayOrientation::LandscapeButtonsBottom => FbFrame::Landscape,
        DisplayOrientation::LandscapeButtonsTop => FbFrame::LandscapeFlipped,
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            FbFrame::Portrait
        }
    }
}

/// Draw the summoned portrait key sheet over a finished reading page, for
/// every reading compositor, so the band cannot drift between them. A no-op
/// unless the request holds the sheet up. `chapter_title` is the chapter
/// being read, for the status line; an empty one leaves it out.
pub fn render_reading_sheet_overlay(
    fb: &mut Framebuffer,
    request: RenderRequest,
    chapter_title: &str,
) {
    #[cfg(feature = "touch-ui")]
    if request.input_model == app_core::UiInputModel::TouchFirst {
        render_reading_overlay_with_model_inner(fb, request, None, chapter_title, None);
        return;
    }
    if !request.reading_overlay.is_bezel_sheet() || !app_core::is_portrait(request.orientation) {
        return;
    }
    crate::render::render_reading_sheet(
        fb,
        ui_orientation(request.orientation),
        request.front_keys.front_buttons() == FrontButtons::PagesLeft,
        reading_sheet_status(request, chapter_title),
    );
}

/// The key sheet's status line for `request`. The progress is the one Home
/// draws, and it is left out for a book whose page count is not known.
fn reading_sheet_status(request: RenderRequest, chapter_title: &str) -> ReadingSheetStatus<'_> {
    let measured = request.page_count > 0 && request.page < request.page_count;
    ReadingSheetStatus {
        chapter_title,
        progress_permille: measured
            .then(|| crate::render::book_progress_permille(request.page, request.page_count, 0)),
        battery_percent: request.battery_percent,
    }
}

#[cfg(feature = "touch-ui")]
pub fn render_reading_overlay_with_model(
    fb: &mut Framebuffer,
    request: RenderRequest,
    hub: &ReadingHubModel<'_>,
) {
    render_reading_overlay_with_model_inner(fb, request, Some(hub), hub.chapter_title, None);
}

#[cfg(feature = "touch-ui")]
pub fn render_reading_overlay_with_model_and_hit_map(
    fb: &mut Framebuffer,
    request: RenderRequest,
    hub: &ReadingHubModel<'_>,
    hit_map: &mut crate::hit_map::HitMap,
) {
    render_reading_overlay_with_model_inner(
        fb,
        request,
        Some(hub),
        hub.chapter_title,
        Some(hit_map),
    );
}

#[cfg(feature = "touch-ui")]
pub fn populate_reading_hit_map(request: RenderRequest, hit_map: &mut crate::hit_map::HitMap) {
    if request.input_model == app_core::UiInputModel::TouchFirst {
        let fallback = fallback_reading_hub_model(request);
        crate::touch_render::populate_reading_hit_map(request, &fallback, hit_map);
        return;
    }
    if request.reading_overlay.is_bezel_sheet() && app_core::is_portrait(request.orientation) {
        crate::render::populate_reading_sheet_hit_map(
            ui_orientation(request.orientation),
            request.front_keys.front_buttons() == FrontButtons::PagesLeft,
            hit_map,
        );
        return;
    }
    let frame = fb_frame(request.orientation);
    hit_map.reset(
        request.orientation,
        AppView::Reading,
        crate::hit_map::TouchModal::None,
    );
    crate::render::push_horizontal_thirds(
        hit_map,
        0,
        frame.width() as u16,
        0,
        frame.height() as u16,
    );
    hit_map.set_swipe(crate::hit_map::SwipePolicy::LEGACY_NAV);
}

#[cfg(feature = "touch-ui")]
pub fn render_reading_sheet_overlay_with_hit_map(
    fb: &mut Framebuffer,
    request: RenderRequest,
    chapter_title: &str,
    hit_map: &mut crate::hit_map::HitMap,
) {
    render_reading_overlay_with_model_inner(fb, request, None, chapter_title, Some(hit_map));
}

#[cfg(feature = "touch-ui")]
fn fallback_reading_hub_model(request: RenderRequest) -> ReadingHubModel<'static> {
    let caps = request.touch_reading_hub;
    let place_pending = caps.place_pending();
    ReadingHubModel {
        book_title: "",
        chapter_title: "",
        custom_font_name: "",
        chapter_index: request.chapter,
        chapter_count: None,
        page_current: (!place_pending
            && request.page_count > 0
            && request.page < request.page_count)
            .then_some(request.page.saturating_add(1)),
        page_total: (!place_pending && request.page_count > 0 && request.page < request.page_count)
            .then_some(request.page_count),
        can_prev_chapter: !place_pending && caps.can_prev_chapter(),
        can_next_chapter: !place_pending && caps.can_next_chapter(),
        place_pending,
        build_percent: request.footer_percent,
        chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
    }
}

#[cfg(feature = "touch-ui")]
fn reading_hub_model_from_ui_model<'a>(
    request: RenderRequest,
    model: &'a UiRenderModel<'a>,
) -> ReadingHubModel<'a> {
    let is_sd = app_core::ReaderSource::from_book_id(request.book_id).is_sd();
    let caps = request.touch_reading_hub;
    let place_pending = caps.place_pending();
    let chapters_total = (model.chapters_total > 0).then_some(model.chapters_total);
    let chapter_count = (!place_pending && caps.chapter_count_known())
        .then_some(chapters_total)
        .flatten();
    let can_prev_chapter = !place_pending && caps.can_prev_chapter();
    let can_next_chapter = !place_pending
        && caps.can_next_chapter()
        && chapter_count.is_some_and(|total| request.chapter.saturating_add(1) < total);
    let chapter_title = model_chapter_title(request, model);
    let (page_current, page_total) =
        if is_sd && !place_pending && request.page_count > 0 && request.page < request.page_count {
            (
                Some(request.page.saturating_add(1)),
                Some(request.page_count),
            )
        } else {
            (None, None)
        };
    ReadingHubModel {
        book_title: model.active_book.title,
        chapter_title,
        custom_font_name: model.custom_font_name,
        chapter_index: request.chapter,
        chapter_count,
        page_current,
        page_total,
        can_prev_chapter,
        can_next_chapter,
        place_pending,
        build_percent: request.footer_percent,
        chapter_ticks: chapter_ticks_from_ui_model(model, page_total),
    }
}

/// Chapter breaks for a hub drawn from the shared model, as the emulators
/// draw a card book. The model holds a window of the contents, so ticks need
/// the whole list resident and every row's page known.
#[cfg(feature = "touch-ui")]
fn chapter_ticks_from_ui_model(
    model: &UiRenderModel<'_>,
    page_total: Option<u32>,
) -> crate::chapter_ticks::ChapterTicks {
    use crate::chapter_ticks::ChapterTicks;
    let Some(total) = page_total else {
        return ChapterTicks::NONE;
    };
    let whole_list = model.chapters_window_start == 0
        && model.chapters.len() == usize::from(model.chapters_total);
    if !whole_list || model.chapters.iter().any(|item| item.page == 0) {
        return ChapterTicks::NONE;
    }
    ChapterTicks::from_start_pages(model.chapters.iter().map(|item| item.page - 1), total)
}

#[cfg(feature = "touch-ui")]
fn render_reading_overlay_with_model_inner(
    fb: &mut Framebuffer,
    request: RenderRequest,
    hub: Option<&ReadingHubModel<'_>>,
    chapter_title: &str,
    hit_map: Option<&mut crate::hit_map::HitMap>,
) {
    if request.input_model == app_core::UiInputModel::TouchFirst {
        let fallback;
        let hub = match hub {
            Some(hub) => hub,
            None => {
                fallback = fallback_reading_hub_model(request);
                &fallback
            }
        };
        if request.reading_overlay.is_touch_hub() {
            crate::touch_render::render_reading_hub(fb, request, hub);
        } else if request.reading_overlay.is_touch_type_sheet() {
            crate::touch_render::render_reading_type_sheet(fb, request, hub);
        }
        if let Some(hit_map) = hit_map {
            crate::touch_render::populate_reading_hit_map(request, hub, hit_map);
        }
        return;
    }
    if !request.reading_overlay.is_bezel_sheet() || !app_core::is_portrait(request.orientation) {
        if let Some(hit_map) = hit_map {
            populate_reading_hit_map(request, hit_map);
        }
        return;
    }
    let status = reading_sheet_status(request, chapter_title);
    if let Some(hit_map) = hit_map {
        crate::render::render_reading_sheet_with_hit_map(
            fb,
            ui_orientation(request.orientation),
            request.front_keys.front_buttons() == FrontButtons::PagesLeft,
            status,
            hit_map,
        );
    } else {
        crate::render::render_reading_sheet(
            fb,
            ui_orientation(request.orientation),
            request.front_keys.front_buttons() == FrontButtons::PagesLeft,
            status,
        );
    }
}

/// Builds the held-Library [`HitMap`](crate::hit_map::HitMap) published for a Library rescan plate
/// without allocating a [`Framebuffer`].
#[cfg(feature = "touch-ui")]
pub fn rescan_plate_hit_map(request: RenderRequest, hit_map: &mut crate::hit_map::HitMap) {
    if request.input_model == app_core::UiInputModel::TouchFirst {
        crate::touch_render::rescan_plate_hit_map(request, hit_map);
        return;
    }
    let orientation = ui_orientation(request.orientation);
    let mut layout = crate::render::ShellLayout::for_orientation(orientation);
    layout.pages_left = request.front_keys.front_buttons() == FrontButtons::PagesLeft;
    hit_map.reset(
        request.orientation,
        AppView::Library,
        crate::hit_map::TouchModal::LibraryHeld,
    );
    if app_core::is_portrait(request.orientation) {
        let frame_width = fb_frame(request.orientation).width() as u16;
        crate::render::push_portrait_rail_key(
            hit_map,
            frame_width,
            layout.frame_height,
            layout.pages_left,
            0,
        );
    } else {
        crate::render::push_landscape_rail_key(hit_map, layout, 0);
    }
    hit_map.set_swipe(crate::hit_map::SwipePolicy::BACK_ONLY);
}

/// Set the framebuffer's drawing orientation and render the requested view
/// using the supplied model.
pub fn render_request(fb: &mut Framebuffer, request: RenderRequest, model: &UiRenderModel<'_>) {
    render_request_inner(fb, request, model, None);
}

/// Set the framebuffer's drawing orientation, render the requested view, and
/// populate `hit_map` with the rendered frame's touch targets.
#[cfg(feature = "touch-ui")]
pub fn render_request_with_hit_map(
    fb: &mut Framebuffer,
    request: RenderRequest,
    model: &UiRenderModel<'_>,
    hit_map: &mut crate::hit_map::HitMap,
) {
    render_request_inner(fb, request, model, Some(hit_map));
}

#[cfg(feature = "touch-ui")]
type HitMapOpt<'a> = Option<&'a mut crate::hit_map::HitMap>;
#[cfg(not(feature = "touch-ui"))]
type HitMapOpt<'a> = Option<&'a mut ()>;

/// The title of the chapter `request` is reading: the one resolved over the
/// whole book when the model has it, else the listed chapter's.
fn model_chapter_title<'a>(request: RenderRequest, model: &UiRenderModel<'a>) -> &'a str {
    if !model.chapter_title.is_empty() {
        return model.chapter_title;
    }
    model
        .chapters
        .iter()
        .find(|item| item.chapter == request.chapter)
        .map_or("", |item| item.title)
}

fn render_request_inner(
    fb: &mut Framebuffer,
    request: RenderRequest,
    model: &UiRenderModel<'_>,
    hit_map: HitMapOpt<'_>,
) {
    fb.set_frame(fb_frame(request.orientation));
    if request.view == AppView::Reading {
        render_builtin_reading(fb, request, model);
        #[cfg(feature = "touch-ui")]
        if request.input_model == app_core::UiInputModel::TouchFirst {
            let hub = reading_hub_model_from_ui_model(request, model);
            if let Some(hit_map) = hit_map {
                render_reading_overlay_with_model_and_hit_map(fb, request, &hub, hit_map);
            } else {
                render_reading_overlay_with_model(fb, request, &hub);
            }
            return;
        }
        let chapter_title = model_chapter_title(request, model);
        #[cfg(feature = "touch-ui")]
        if let Some(hit_map) = hit_map {
            render_reading_sheet_overlay_with_hit_map(fb, request, chapter_title, hit_map);
        } else {
            render_reading_sheet_overlay(fb, request, chapter_title);
        }
        #[cfg(not(feature = "touch-ui"))]
        {
            let _ = hit_map;
            render_reading_sheet_overlay(fb, request, chapter_title);
        }
        return;
    }

    let shell = UiShell {
        view: ui_view(request.view),
        orientation: ui_orientation(request.orientation),
        front_pages_left: request.front_keys.front_buttons() == FrontButtons::PagesLeft,
        key_sheet: request.front_keys.reading_keys() == app_core::ReadingKeys::Sheet,
        refresh_policy: ui_refresh_policy(request.refresh_policy),
        font_size: request.font_size,
        line_spacing: request.line_spacing,
        font_weight: request.font_weight,
        font_family: request.font_family,
        alignment: request.alignment,
        margins: request.margins,
        image_mode: ui_image_mode(request.image_mode),
        custom_font_name: model.custom_font_name,
        frontlight_available: request.frontlight_available,
        frontlight_brightness: request.frontlight_brightness,
        frontlight_warmth: request.frontlight_warmth,
        selection: request.selection,
        chapter: request.chapter,
        chapter_title: model.chapter_title,
        page: request.page,
        page_count: request.page_count,
        battery_percent: request.battery_percent,
        active_book: model.active_book,
        library_status: model.library_status,
        library_entries: model.library_entries,
        library_folder: model.library_folder,
        library_window_start: model.library_window_start,
        library_total: request.library_count,
        chapters: model.chapters,
        chapters_window_start: model.chapters_window_start,
        chapters_total: model.chapters_total,
        chapters_expanded: request.chapters_expanded,
        chapter_subsections: model.chapter_subsections,
        sync_status: ui_sync_status(request.sync_status),
        wifi_ssid: core::str::from_utf8(
            &request.wifi_ssid[..request.wifi_ssid_len.min(32) as usize],
        )
        .unwrap_or(""),
        library_menu: request.library_menu,
        library_move_pending: request.library_move_pending,
        library_rescanning: request.library_rescanning,
        library_rescan_percent: request.footer_percent,
        #[cfg(feature = "touch-ui")]
        input_model: request.input_model,
        return_origin: request.return_origin,
        #[cfg(feature = "touch-ui")]
        touch_home_continue: request.touch_home_continue,
        #[cfg(feature = "touch-ui")]
        custom_font_available: request.custom_font_available,
        #[cfg(feature = "touch-ui")]
        font_pack: request.font_pack,
        #[cfg(feature = "touch-ui")]
        font_pack_count: request.font_pack_count,
        #[cfg(feature = "touch-ui")]
        touch_library_in_folder: request.touch_library_in_folder,
        #[cfg(feature = "touch-ui")]
        touch_viewport_start: request.touch_viewport_start,
        #[cfg(feature = "touch-ui")]
        clock: request.clock,
        #[cfg(feature = "touch-ui")]
        settings_screen: request.settings_screen.screen(),
        #[cfg(feature = "touch-ui")]
        clock_format: request.clock_format,
    };
    #[cfg(feature = "touch-ui")]
    if let Some(hit_map) = hit_map {
        crate::render::render_shell_with_hit_map(fb, &shell, hit_map);
    } else {
        render_shell(fb, &shell);
    }
    #[cfg(not(feature = "touch-ui"))]
    {
        let _ = hit_map;
        render_shell(fb, &shell);
    }
}

/// Redraw only the rescan note of the Library frame in `fb`, giving the
/// frame [`render_request`] draws for `request`. For progress repaints
/// mid-scan, when the scan holds the rows' catalog and arena.
pub fn render_library_rescan_progress(fb: &mut Framebuffer, request: RenderRequest) {
    fb.set_frame(fb_frame(request.orientation));
    #[cfg(feature = "touch-ui")]
    if request.input_model == app_core::UiInputModel::TouchFirst {
        crate::touch_render::redraw_rescan_footer(
            fb,
            ui_orientation(request.orientation),
            request.footer_percent,
        );
        return;
    }
    crate::render::redraw_rescan_footer(
        fb,
        ui_orientation(request.orientation),
        request.footer_percent,
    );
}

/// Clear any shell view's footer row (preserving the landscape battery corner)
/// and draw the library indexing note and progress rule at `request.footer_percent`.
pub fn render_catalog_refresh_footer(fb: &mut Framebuffer, request: RenderRequest) {
    fb.set_frame(fb_frame(request.orientation));
    #[cfg(feature = "touch-ui")]
    if request.input_model == app_core::UiInputModel::TouchFirst {
        crate::touch_render::redraw_catalog_refresh_footer(
            fb,
            ui_orientation(request.orientation),
            request.view,
            request.footer_percent,
        );
        return;
    }
    let library_sheet_open = request.view == AppView::Library
        && matches!(request.library_menu, app_core::LibraryMenu::Sheet { .. });
    crate::render::redraw_catalog_refresh_footer(
        fb,
        ui_orientation(request.orientation),
        request.footer_percent,
        request.view == AppView::Library && request.frontlight_available && !library_sheet_open,
        library_sheet_open,
    );
}

/// Full-screen centered indexing plate for a boot-time catalog scan running
/// before the first normal screen has painted.
pub fn render_library_indexing_plate(fb: &mut Framebuffer, request: RenderRequest) {
    fb.set_frame(fb_frame(request.orientation));
    crate::render::render_indexing_plate(fb, request.footer_percent);
}

/// Update only the centered note and progress rule on an already-painted boot
/// indexing plate.
pub fn render_library_indexing_plate_progress(fb: &mut Framebuffer, request: RenderRequest) {
    fb.set_frame(fb_frame(request.orientation));
    crate::render::redraw_indexing_plate_progress(fb, request.footer_percent);
}

fn ui_sync_status(status: SyncStatus) -> UiSyncStatus {
    match status {
        SyncStatus::NotConfigured => UiSyncStatus::NotConfigured,
        SyncStatus::Idle => UiSyncStatus::Idle,
        SyncStatus::ForgetPending => UiSyncStatus::ForgetPending,
        SyncStatus::Starting => UiSyncStatus::Starting,
        SyncStatus::StartingHotspot => UiSyncStatus::StartingHotspot,
        SyncStatus::Connecting => UiSyncStatus::Connecting,
        SyncStatus::Connected(ip) => UiSyncStatus::Connected(ip),
        SyncStatus::PortalUp(psk, ssid) => UiSyncStatus::PortalUp(psk, ssid),
        SyncStatus::HotspotUp(psk, ssid) => UiSyncStatus::HotspotUp(psk, ssid),
        SyncStatus::Serving(address) => UiSyncStatus::Serving(address),
        SyncStatus::FirmwareReady { version, .. } => UiSyncStatus::FirmwareReady(version),
        SyncStatus::InstallingFirmware(_) => UiSyncStatus::InstallingFirmware,
        SyncStatus::ServingError(_, error) => UiSyncStatus::ServingError {
            reason: sync_error_label(error),
            hints: serving_error_hints(error),
            retry_restart: error == SyncError::FirmwareArmed,
        },
        SyncStatus::CredentialsSaved => UiSyncStatus::CredentialsSaved,
        SyncStatus::Error(error) => UiSyncStatus::Error {
            reason: sync_error_label(error),
            retryable: error.is_retryable(),
        },
    }
}

fn sync_error_label(error: SyncError) -> &'static str {
    match error {
        SyncError::RadioInit => "radio failed",
        SyncError::Join => "wi-fi join failed",
        SyncError::Dhcp => "no network address",
        SyncError::Storage => "card write failed",
        SyncError::FirmwareUncertain => "update state unknown",
        SyncError::FirmwareArmed => "update ready \u{00B7} restart failed",
    }
}

fn serving_error_hints(error: SyncError) -> [&'static str; 2] {
    match error {
        SyncError::FirmwareUncertain => [
            "card failed while cancelling the update",
            "the next restart may still install it",
        ],
        SyncError::FirmwareArmed => [
            "settings could not be saved to the card",
            "retry to restart and install the update",
        ],
        _ => [
            "the shelf is still open",
            "send the file again once the card is ready",
        ],
    }
}

/// Where the sleep screen draws a cover of `size`: centered both
/// horizontally and vertically on the panel.
fn sleep_cover_rect(frame_width: usize, frame_height: usize, (width, height): (u16, u16)) -> Rect {
    let x = (frame_width as u16).saturating_sub(width) / 2;
    let y = (frame_height as u16).saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

/// Where `request`'s Home, or its sleep screen when `sleep`, draws a cover of
/// `size`. `None` for a frame with no cover, or a size past the slot's box.
pub fn cover_rect(request: RenderRequest, sleep: bool, size: (u16, u16)) -> Option<Rect> {
    let portrait = app_core::is_portrait(request.orientation);
    let slot = proto::image::cover::CoverSlot::for_frame(portrait, sleep);
    let (box_w, box_h) = slot.box_size();
    if size.0 == 0 || size.1 == 0 || size.0 > box_w || size.1 > box_h {
        return None;
    }
    let orientation = ui_orientation(request.orientation);
    if sleep {
        let frame = fb_frame(request.orientation);
        return Some(sleep_cover_rect(frame.width(), frame.height(), size));
    }
    if request.view != AppView::Home {
        return None;
    }
    #[cfg(feature = "touch-ui")]
    if request.input_model == app_core::UiInputModel::TouchFirst {
        return crate::touch_render::home_shows_book(request.touch_home_continue).then(|| {
            crate::touch_render::home_cover_rect(
                crate::touch_render::TouchLayout::for_orientation(orientation),
                size,
            )
        });
    }
    Some(crate::render::home_cover_rect(
        crate::render::ShellLayout::for_orientation(orientation),
        size,
    ))
}

/// The sleep bookplate: when the book has a cover, the centered cover in a
/// hairline frame fills the screen alone (no duplicated title or author).
/// Without a cover, the one ceremonial centered typographic screen stands:
/// caps author, progress rule, italic chapter name, no battery.
pub fn render_sleep(fb: &mut Framebuffer, request: RenderRequest, model: &UiRenderModel<'_>) {
    fb.set_frame(fb_frame(request.orientation));
    fb.clear(true);

    if let Some(size) = model.active_book.cover {
        let rect = sleep_cover_rect(fb.frame_width(), fb.frame_height(), size);
        crate::render::cover_frame(fb, rect);
        return;
    }

    // Centered ceremonial furniture, sized to the frame: the landscape
    // plate keeps its historical 800-wide geometry (including the X3's
    // 400-centered block); the portrait plate narrows to the upright leaf
    // and drops the block deeper into it.
    let portrait = fb.frame_width() < fb.frame_height();
    let cx = if portrait {
        fb.frame_width() as i16 / 2
    } else {
        400
    };
    let max_w = if portrait {
        fb.frame_width() as i16 - 60
    } else {
        720
    };
    let title_y = if portrait {
        fb.frame_height() as i16 * 3 / 7
    } else {
        204
    };

    draw_sleep_title(fb, model.active_book.title, cx, title_y, max_w as u16);
    if !model.active_book.author.is_empty() {
        let caps = literata_small(FontStyle::Regular);
        let width = crate::render::ls_width(caps, model.active_book.author, 3);
        crate::render::ls_caps(
            fb,
            caps,
            model.active_book.author,
            cx - width / 2,
            title_y + 42,
            3,
        );
    }

    let permille = crate::render::book_progress_permille(
        request.page,
        request.page_count,
        model.active_book.progress_permille,
    );
    crate::render::progress_rule(fb, cx - 120, title_y + 98, 240, permille);

    // The sleep colophon is centered on the full frame width, so it can run
    // wider than Home's left-column colophon before a long chapter name
    // needs truncating.
    let colophon_max_w = max_w;
    let colophon_w = crate::render::chapter_colophon_width(
        model.chapters,
        request.chapter,
        model.chapter_title,
        colophon_max_w,
    );
    crate::render::draw_chapter_colophon(
        fb,
        model.chapters,
        request.chapter,
        model.chapter_title,
        cx - colophon_w / 2,
        title_y + 136,
        colophon_max_w,
    );
}

/// The sleep plate's display-face title, centered on `cx` within `max_w`.
/// Two-line titles grow upward so the author/rule furniture below keeps
/// its place, mirroring the home title page, and a title cut short ends
/// in `...` as it does there.
fn draw_sleep_title(fb: &mut Framebuffer, title: &str, cx: i16, title_y: i16, max_w: u16) {
    let font = literata_display();
    let (lines, count, overflow) = crate::render::wrap_title_lines(font, title, max_w, 2);
    for (index, line) in lines[..count].iter().enumerate() {
        let y = title_y - 54 * (count - 1 - index) as i16;
        let ellipsis = if overflow && index == count - 1 {
            "..."
        } else {
            ""
        };
        draw_font_centered_fit(fb, font, line, ellipsis, cx, y, max_w);
    }
}

/// Draws `text` then `suffix` centered on `cx`, trimming `text` until the
/// two together fit `max_w`.
fn draw_font_centered_fit(
    fb: &mut Framebuffer,
    font: &display::font::BitmapFont,
    text: &str,
    suffix: &str,
    cx: i16,
    y: i16,
    max_w: u16,
) {
    let room = max_w.saturating_sub(measure_text(font, suffix));
    let mut shown = text;
    while measure_text(font, shown) > room && !shown.is_empty() {
        let mut end = shown.len() - 1;
        while end > 0 && !shown.is_char_boundary(end) {
            end -= 1;
        }
        shown = shown[..end].trim_end();
    }
    let width = measure_text(font, shown) + measure_text(font, suffix);
    let x = cx - width as i16 / 2;
    let end = draw_text(fb, font, shown, x, y, false);
    draw_text(fb, font, suffix, end, y, false);
}

fn render_builtin_reading(fb: &mut Framebuffer, request: RenderRequest, model: &UiRenderModel<'_>) {
    fb.clear(true);
    draw_ascii(fb, "READ MODE", 64, 96, false);
    draw_ascii(fb, model.active_book.title, 64, 136, false);
    #[cfg(feature = "touch-ui")]
    let touch_first = request.input_model == app_core::UiInputModel::TouchFirst;
    #[cfg(not(feature = "touch-ui"))]
    let touch_first = false;
    if !touch_first {
        draw_ascii(fb, "BACK RETURNS HOME", 64, 176, false);
    }
    let mut chapter_buf = [0u8; 10];
    let chapter_y = if touch_first { 192 } else { 232 };
    draw_ascii(fb, "CHAPTER", 64, chapter_y, false);
    draw_ascii(
        fb,
        fmt_u32(request.chapter as u32 + 1, &mut chapter_buf),
        160,
        chapter_y,
        false,
    );
    if !touch_first {
        if let Some(button) = request.last_button {
            draw_ascii(fb, button_label(button), 64, 280, false);
        }
    }
}

const fn ui_view(view: AppView) -> UiView {
    match view {
        AppView::Home => UiView::Home,
        AppView::Library => UiView::Library,
        AppView::Reading => UiView::Home,
        AppView::Chapters => UiView::Chapters,
        AppView::Wireless => UiView::Wireless,
        AppView::Settings => UiView::Settings,
    }
}

pub const fn ui_orientation(orientation: DisplayOrientation) -> UiOrientation {
    match orientation {
        DisplayOrientation::LandscapeButtonsBottom => UiOrientation::LandscapeButtonsBottom,
        DisplayOrientation::LandscapeButtonsTop => UiOrientation::LandscapeButtonsTop,
        DisplayOrientation::PortraitButtonsLeft => UiOrientation::PortraitButtonsLeft,
        DisplayOrientation::PortraitButtonsRight => UiOrientation::PortraitButtonsRight,
    }
}

fn ui_refresh_policy(policy: RefreshPolicy) -> UiRefreshPolicy {
    match policy {
        RefreshPolicy::FastOnly => UiRefreshPolicy::FastOnly,
        RefreshPolicy::FullOnWake => UiRefreshPolicy::FullOnWake,
        RefreshPolicy::FullEveryTen => UiRefreshPolicy::FullEveryTen,
    }
}

fn ui_image_mode(mode: ImageMode) -> UiImageMode {
    match mode {
        ImageMode::Display => UiImageMode::Display,
        ImageMode::Placeholder => UiImageMode::Placeholder,
        ImageMode::Suppress => UiImageMode::Suppress,
    }
}

fn button_label(button: Button) -> &'static str {
    match button {
        Button::Power => "POWER",
        Button::Back => "BACK",
        Button::Confirm => "OK",
        Button::Previous => "PREV",
        Button::Next => "NEXT",
        Button::PagePrevious => "PAGE-",
        Button::PageNext => "PAGE+",
    }
}

fn fmt_u32(n: u32, buf: &mut [u8; 10]) -> &str {
    let mut i = buf.len();
    let mut v = n;
    if v == 0 {
        i -= 1;
        buf[i] = b'0';
    }
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    core::str::from_utf8(&buf[i..]).unwrap_or("?")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key sheet reports progress only for a page inside a measured
    /// book, counting the page being read as Home's rule does.
    #[test]
    fn the_key_sheet_reports_progress_only_for_a_measured_book() {
        let request = |page, sd_page_count| {
            let mut state = app_core::ReaderState::boot();
            state.page = page;
            state.sd_page_count = sd_page_count;
            state.sd_total_pages = sd_page_count;
            state.battery_percent = 64;
            state.render_request(app_core::RenderKind::Page)
        };
        let measured = request(37, 90);
        assert_eq!(measured.page_count, 90, "the fixture is a measured book");
        let status = reading_sheet_status(measured, "Chapter Two");
        assert_eq!(status.chapter_title, "Chapter Two");
        assert_eq!(status.battery_percent, 64);
        assert_eq!(status.progress_permille, Some(422));

        assert_eq!(
            reading_sheet_status(request(0, 0), "").progress_permille,
            None
        );
        assert_eq!(
            reading_sheet_status(request(95, 90), "").progress_permille,
            None
        );
    }

    /// The sleep plate draws the progress rule from a restored page, which no
    /// open may have clamped to the count yet. A page at the top of the range
    /// draws the full rule, as the last page does.
    #[test]
    fn sleep_progress_from_a_restored_page_at_the_top_is_full() {
        let model = UiRenderModel {
            active_book: UiBook {
                title: "",
                author: "",
                progress_permille: 0,
                cover: None,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &[],
            library_folder: "",
            library_window_start: 0,
            chapters: &[],
            chapters_window_start: 0,
            chapters_total: 0,
            chapter_subsections: &[],
            chapter_title: "",
            custom_font_name: "",
        };
        let plate = |page| {
            let mut state = app_core::ReaderState::boot();
            state.page = page;
            state.sd_page_count = 500;
            state.sd_total_pages = 500;
            let mut fb = Framebuffer::new();
            render_sleep(
                &mut fb,
                state.render_request(app_core::RenderKind::Page),
                &model,
            );
            fb
        };
        assert!(plate(u32::MAX).bytes() == plate(499).bytes());
        assert!(plate(499).bytes() != plate(0).bytes());
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn pr416_rescan_plate_only_exposes_back_and_respects_portrait_button_order() {
        use crate::hit_map::{HitMap, HitResult, TouchModal, UiAction};
        use app_core::touch::{SwipeDirection, TouchPoint};

        let mut state = app_core::ReaderState::boot();
        state.view = AppView::Library;
        state.orientation = DisplayOrientation::PortraitButtonsRight;
        let mut map = HitMap::EMPTY;
        let back = Some(UiAction::LegacyButton(Button::Back));

        for front_buttons in [FrontButtons::PagesLeft, FrontButtons::PagesRight] {
            state.front_buttons = front_buttons;
            let mut request = state.render_request(app_core::RenderKind::Page);
            request.library_rescanning = true;
            // Reuse the map from an interactive frame with page-turn swipes.
            populate_reading_hit_map(request, &mut map);
            rescan_plate_hit_map(request, &mut map);

            assert_eq!(map.orientation, state.orientation);
            assert_eq!(map.view, AppView::Library);
            assert_eq!(map.modal, TouchModal::LibraryHeld);
            assert_eq!(map.len(), 1);
            let (back_quarter, inactive_quarter) = match front_buttons {
                FrontButtons::PagesLeft => (5, 1),
                FrontButtons::PagesRight => (1, 5),
            };
            let point =
                |quarter| TouchPoint::new(map.frame_width * quarter / 8, map.frame_height - 1);
            assert!(
                matches!(map.hit_test(point(back_quarter)), HitResult::Target(t) if t.tap == back)
            );
            assert_eq!(map.hit_test(point(inactive_quarter)), HitResult::Miss);
            assert_eq!(
                map.hit_test(TouchPoint::new(map.frame_width / 2, 0)),
                HitResult::Miss
            );
            assert_eq!(map.swipe.action_for(SwipeDirection::Left), None);
            assert_eq!(map.swipe.action_for(SwipeDirection::Right), None);
            assert_eq!(map.swipe.action_for(SwipeDirection::Up), back);
            assert_eq!(map.swipe.action_for(SwipeDirection::Down), back);
        }
    }

    fn book_model(title: &'static str, cover: Option<(u16, u16)>) -> UiRenderModel<'static> {
        UiRenderModel {
            active_book: UiBook {
                title,
                author: "An Author With a Long Name",
                progress_permille: 420,
                cover,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &[],
            library_folder: "",
            library_window_start: 0,
            chapters: &[],
            chapters_window_start: 0,
            chapters_total: 0,
            chapter_subsections: &[],
            chapter_title: "A Chapter",
            custom_font_name: "",
        }
    }

    const ORIENTATIONS: [DisplayOrientation; 4] = [
        DisplayOrientation::LandscapeButtonsBottom,
        DisplayOrientation::LandscapeButtonsTop,
        DisplayOrientation::PortraitButtonsLeft,
        DisplayOrientation::PortraitButtonsRight,
    ];
    const TITLES: [&str; 2] = [
        "Short",
        "A Title Long Enough to Wrap Onto Every Line the Page Will Give It and Then Be Cut",
    ];

    /// Four test sizes fitting `slot`: full box, wide, narrow, and smallest.
    fn slot_sizes(slot: proto::image::cover::CoverSlot) -> [(u16, u16); 4] {
        let (bw, bh) = slot.box_size();
        [(bw, bh), (bw, 120), (90, bh), (48, 48)]
    }

    /// Draws the frame with a cover of `size` and checks that it has room
    /// (inside the frame, nothing drawn where its pixels go, hairline around
    /// it) and does not duplicate the title or author.
    fn assert_cover_has_room(
        request: RenderRequest,
        sleep: bool,
        title: &'static str,
        size: (u16, u16),
        what: &str,
    ) -> Rect {
        let rect = cover_rect(request, sleep, size).unwrap_or_else(|| panic!("{what}: a cover"));
        assert_eq!((rect.w, rect.h), size, "{what}");
        let model = book_model(title, Some(size));
        let mut fb = Framebuffer::new();
        if sleep {
            render_sleep(&mut fb, request, &model);
        } else {
            render_request(&mut fb, request, &model);
        }
        let (x0, y0) = (usize::from(rect.x), usize::from(rect.y));
        let (x1, y1) = (x0 + usize::from(rect.w), y0 + usize::from(rect.h));
        assert!(x0 >= 1 && y0 >= 1, "{what}: {rect:?}");
        assert!(
            x1 < fb.frame_width() && y1 < fb.frame_height(),
            "{what}: {rect:?} in {}x{}",
            fb.frame_width(),
            fb.frame_height()
        );
        for y in y0..y1 {
            for x in x0..x1 {
                assert!(fb.pixel(x, y), "{what}: ink at ({x}, {y}) under the cover");
            }
        }
        for x in x0 - 1..=x1 {
            assert!(
                !fb.pixel(x, y0 - 1) && !fb.pixel(x, y1),
                "{what}: frame at x {x}"
            );
        }
        for y in y0 - 1..=y1 {
            assert!(
                !fb.pixel(x0 - 1, y) && !fb.pixel(x1, y),
                "{what}: frame at y {y}"
            );
        }
        // Title and author are not duplicated when a cover is shown.
        let mut unlabeled = book_model("", Some(size));
        unlabeled.active_book.author = "";
        let mut bare = Framebuffer::new();
        if sleep {
            render_sleep(&mut bare, request, &unlabeled);
        } else {
            render_request(&mut bare, request, &unlabeled);
        }
        assert!(
            fb.bytes() == bare.bytes(),
            "{what}: title or author was duplicated alongside the cover"
        );
        // Sleep shows pure cover art with no progress or chapter furniture.
        if sleep {
            let mut other_place = request;
            other_place.page = 1;
            other_place.page_count = 999;
            let mut other_model = unlabeled;
            other_model.chapter_title = "Different Chapter";
            other_model.active_book.progress_permille = 950;
            let mut pure = Framebuffer::new();
            render_sleep(&mut pure, other_place, &other_model);
            assert!(
                fb.bytes() == pure.bytes(),
                "{what}: sleep drew extra furniture beside the cover"
            );
        }
        rect
    }

    #[test]
    fn a_cover_has_room_on_home_and_the_sleep_screen_in_every_hold() {
        for orientation in ORIENTATIONS {
            let mut state = app_core::ReaderState::boot();
            state.orientation = orientation;
            state.page = 37;
            state.sd_page_count = 90;
            state.sd_total_pages = 90;
            let request = state.render_request(app_core::RenderKind::Page);
            assert_eq!(request.view, AppView::Home);
            let portrait = app_core::is_portrait(orientation);
            for sleep in [false, true] {
                let slot = proto::image::cover::CoverSlot::for_frame(portrait, sleep);
                for size in slot_sizes(slot) {
                    for title in TITLES {
                        let what = format!("{orientation:?} sleep={sleep} {size:?} {title:.5}");
                        assert_cover_has_room(request, sleep, title, size, &what);
                    }
                }
                let (box_w, box_h) = slot.box_size();
                assert_eq!(cover_rect(request, sleep, (box_w + 1, box_h)), None);
                assert_eq!(cover_rect(request, sleep, (box_w, box_h + 1)), None);
                assert_eq!(cover_rect(request, sleep, (0, box_h)), None);
            }
            state.view = AppView::Library;
            let library = state.render_request(app_core::RenderKind::Page);
            let home_box = proto::image::cover::CoverSlot::for_frame(portrait, false).box_size();
            let sleep_box = proto::image::cover::CoverSlot::for_frame(portrait, true).box_size();
            assert_eq!(cover_rect(library, false, home_box), None);
            assert!(cover_rect(library, true, sleep_box).is_some());
        }
    }

    /// Without a cover, Home and the sleep screen keep the typographic bookplate.
    #[test]
    fn without_a_cover_home_and_sleep_still_draw_title_and_author() {
        for orientation in ORIENTATIONS {
            let mut state = app_core::ReaderState::boot();
            state.orientation = orientation;
            let request = state.render_request(app_core::RenderKind::Page);
            for sleep in [false, true] {
                let mut fb_with = Framebuffer::new();
                let mut fb_empty = Framebuffer::new();
                let full = book_model("Short", None);
                let mut empty = book_model("", None);
                empty.active_book.author = "";
                if sleep {
                    render_sleep(&mut fb_with, request, &full);
                    render_sleep(&mut fb_empty, request, &empty);
                } else {
                    render_request(&mut fb_with, request, &full);
                    render_request(&mut fb_empty, request, &empty);
                }
                assert!(
                    fb_with.bytes() != fb_empty.bytes(),
                    "{orientation:?} sleep={sleep}: missing typographic fallback"
                );
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_home_shows_a_cover_for_a_book_and_opens_it_from_the_cover() {
        use crate::hit_map::{HitMap, HitResult, UiAction};
        use app_core::touch::TouchPoint;
        use app_core::TouchHomeContinue;

        for orientation in ORIENTATIONS {
            let mut state = app_core::ReaderState::boot();
            state.orientation = orientation;
            state.page = 3;
            state.sd_page_count = 12;
            state.sd_total_pages = 12;
            let mut request = state.render_request(app_core::RenderKind::Page);
            request.input_model = app_core::UiInputModel::TouchFirst;
            let slot = proto::image::cover::CoverSlot::for_frame(
                app_core::is_portrait(orientation),
                false,
            );
            for home in [TouchHomeContinue::ResumeBook, TouchHomeContinue::RetryBook] {
                request.touch_home_continue = home;
                for size in slot_sizes(slot) {
                    for title in TITLES {
                        let what = format!("{orientation:?} {home:?} {size:?} {title:.5}");
                        let rect = assert_cover_has_room(request, false, title, size, &what);
                        let model = book_model(title, Some(size));
                        let mut fb = Framebuffer::new();
                        let mut map = HitMap::EMPTY;
                        render_request_with_hit_map(&mut fb, request, &model, &mut map);
                        let middle = TouchPoint::new(rect.x + rect.w / 2, rect.y + rect.h / 2);
                        assert!(
                            matches!(
                                map.hit_test(middle),
                                HitResult::Target(target)
                                    if target.tap == Some(UiAction::OpenView(AppView::Reading))
                            ),
                            "{what}: a tap on the cover continues"
                        );
                    }
                }
            }
            // Home's other cards are not a book's, and show no cover.
            let sample = slot.box_size();
            for home in [
                TouchHomeContinue::OpenGuide,
                TouchHomeContinue::ChooseFromLibrary,
                TouchHomeContinue::Unavailable,
            ] {
                request.touch_home_continue = home;
                assert_eq!(cover_rect(request, false, sample), None, "{home:?}");
                let mut with = Framebuffer::new();
                render_request(&mut with, request, &book_model("Short", Some(sample)));
                let mut without = Framebuffer::new();
                render_request(&mut without, request, &book_model("Short", None));
                assert!(with.bytes() == without.bytes(), "{orientation:?} {home:?}");
            }
        }
    }

    /// The landscape sleep plate's title, alone on a cleared frame, and the
    /// leftmost and rightmost inked columns on the frame.
    fn sleep_title(title: &str) -> (Framebuffer, Option<(usize, usize)>) {
        let mut fb = Framebuffer::new();
        fb.set_frame(FbFrame::Landscape);
        fb.clear(true);
        draw_sleep_title(&mut fb, title, 400, 204, 720);
        let mut ink: Option<(usize, usize)> = None;
        for y in 0..fb.frame_height() {
            for x in 0..fb.frame_width() {
                if !fb.pixel(x, y) {
                    ink = Some(ink.map_or((x, x), |(l, r)| (l.min(x), r.max(x))));
                }
            }
        }
        (fb, ink)
    }

    /// A title too long for the plate ends in `...`, as on Home, rather
    /// than being cut silently: it must not draw the same as a title that
    /// is only the part it shows, the dots stay within the measure, and the
    /// trailing ink consists of exactly three dot glyphs.
    #[test]
    fn sleep_title_cut_short_ends_in_an_ellipsis() {
        let font = literata_display();
        let mut fb_dot = Framebuffer::new();
        fb_dot.set_frame(FbFrame::Landscape);
        fb_dot.clear(true);
        draw_text(&mut fb_dot, font, ".", 0, 204, false);
        let mut dot_min_x = usize::MAX;
        let mut dot_max_x = 0;
        let mut dot_min_y = usize::MAX;
        let mut dot_max_y = 0;
        for y in 0..fb_dot.frame_height() {
            for x in 0..fb_dot.frame_width() {
                if !fb_dot.pixel(x, y) {
                    dot_min_x = dot_min_x.min(x);
                    dot_max_x = dot_max_x.max(x);
                    dot_min_y = dot_min_y.min(y);
                    dot_max_y = dot_max_y.max(y);
                }
            }
        }
        let dot_width = dot_max_x - dot_min_x + 1;
        let dot_advance = measure_text(font, ".") as usize;

        let matches_dot = |fb: &Framebuffer, end_x: usize| -> bool {
            if end_x + 1 < dot_width {
                return false;
            }
            let start_x = end_x + 1 - dot_width;
            for dy in 0..=(dot_max_y - dot_min_y) {
                for dx in 0..dot_width {
                    if fb.pixel(start_x + dx, dot_min_y + dy)
                        != fb_dot.pixel(dot_min_x + dx, dot_min_y + dy)
                    {
                        return false;
                    }
                }
            }
            for dy in 1..=4 {
                for dx in 0..dot_width {
                    if !fb.pixel(start_x + dx, dot_min_y - dy)
                        || !fb.pixel(start_x + dx, dot_max_y + dy)
                    {
                        return false;
                    }
                }
            }
            true
        };

        for title in [
            "The Collected Correspondence of an Unhurried Victorian Naturalist, \
             with Notes on the Hedgerows of Three English Counties",
            "Donaudampfschifffahrtsgesellschaftskapitaenswitwenrentenversicherung",
        ] {
            let (lines, count, overflow) = crate::render::wrap_title_lines(font, title, 720, 2);
            assert!(overflow, "{title:?} should overflow the plate");
            // What the plate shows of the title, as a title of its own: it
            // fits, so it draws with no dots.
            let mut shown = [0u8; 256];
            let mut len = 0;
            for (index, line) in lines[..count].iter().enumerate() {
                if index > 0 {
                    shown[len] = b' ';
                    len += 1;
                }
                shown[len..len + line.len()].copy_from_slice(line.as_bytes());
                len += line.len();
            }
            let shown = core::str::from_utf8(&shown[..len]).expect("joined lines are UTF-8");

            let (cut, ink) = sleep_title(title);
            let (whole, _) = sleep_title(shown);
            assert_ne!(
                cut.bytes(),
                whole.bytes(),
                "{title:?} is cut with no ellipsis"
            );
            let (left, right) = ink.expect("the title draws");
            assert!(left >= 400 - 360 && right < 400 + 360, "{left}..{right}");

            let mut line_right: Option<usize> = None;
            for y in dot_min_y..=dot_max_y {
                for x in 0..cut.frame_width() {
                    if !cut.pixel(x, y) {
                        line_right = Some(line_right.map_or(x, |r| r.max(x)));
                    }
                }
            }
            let line_right = line_right.expect("last line has ink at the dot baseline");

            let mut dots = 0;
            let mut end_x = line_right;
            while matches_dot(&cut, end_x) {
                dots += 1;
                if end_x < dot_advance {
                    break;
                }
                end_x -= dot_advance;
            }
            assert_eq!(dots, 3, "{title:?} rendered with {dots} dots, expected 3");
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn the_shared_model_gives_ticks_only_from_a_whole_contents_list_with_known_pages() {
        use crate::chapter_ticks::ChapterTicks;
        let row = |chapter: u16, page: u32| UiTocItem {
            title: "",
            level: 1,
            page,
            has_subsections: false,
            expanded: false,
            is_subsection: false,
            chapter,
        };
        // Rows carry pages counted from 1.
        let rows = [row(0, 1), row(1, 4), row(2, 7), row(3, 10)];
        let model = |chapters, window_start, total| UiRenderModel {
            active_book: UiBook {
                title: "",
                author: "",
                progress_permille: 0,
                cover: None,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &[],
            library_folder: "",
            library_window_start: 0,
            chapters,
            chapters_window_start: window_start,
            chapters_total: total,
            chapter_subsections: &[],
            chapter_title: "",
            custom_font_name: "",
        };
        let whole = model(&rows, 0, 4);
        assert_eq!(
            chapter_ticks_from_ui_model(&whole, Some(12)).as_slice(),
            &[250, 500, 750]
        );
        assert_eq!(
            chapter_ticks_from_ui_model(&whole, None),
            ChapterTicks::NONE
        );

        // A window of a longer list, from its start or from further in.
        let head = model(&rows, 0, 9);
        assert_eq!(
            chapter_ticks_from_ui_model(&head, Some(12)),
            ChapterTicks::NONE
        );
        let later = model(&rows, 5, 9);
        assert_eq!(
            chapter_ticks_from_ui_model(&later, Some(12)),
            ChapterTicks::NONE
        );

        let unknown = [row(0, 1), row(1, 0), row(2, 7), row(3, 10)];
        assert_eq!(
            chapter_ticks_from_ui_model(&model(&unknown, 0, 4), Some(12)),
            ChapterTicks::NONE
        );
    }
}
