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
        request.front_buttons == FrontButtons::PagesLeft,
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
            request.front_buttons == FrontButtons::PagesLeft,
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
    }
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
            request.front_buttons == FrontButtons::PagesLeft,
            status,
            hit_map,
        );
    } else {
        crate::render::render_reading_sheet(
            fb,
            ui_orientation(request.orientation),
            request.front_buttons == FrontButtons::PagesLeft,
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
    layout.pages_left = request.front_buttons == FrontButtons::PagesLeft;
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
        front_pages_left: request.front_buttons == FrontButtons::PagesLeft,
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
        #[cfg(feature = "touch-ui")]
        touch_return_origin: request.touch_return_origin,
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
        clock_draft: request.clock_draft.minute_of_day(),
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
        SyncStatus::Connecting => UiSyncStatus::Connecting,
        SyncStatus::Connected(ip) => UiSyncStatus::Connected(ip),
        SyncStatus::PortalUp(psk, ssid) => UiSyncStatus::PortalUp(psk, ssid),
        SyncStatus::Serving(address) => UiSyncStatus::Serving(address),
        SyncStatus::CredentialsSaved => UiSyncStatus::CredentialsSaved,
        SyncStatus::Error(error) => UiSyncStatus::Error(sync_error_label(error)),
    }
}

fn sync_error_label(error: SyncError) -> &'static str {
    match error {
        SyncError::RadioInit => "radio failed",
        SyncError::Join => "wi-fi join failed",
        SyncError::Dhcp => "no network address",
        SyncError::Storage => "card write failed",
    }
}

/// Where a cover's top stands on the portrait sleep screen.
const SLEEP_COVER_TOP: u16 = 96;
/// From a cover's foot to the first baseline of the title under it.
const SLEEP_COVER_TITLE_DROP: i16 = 60;
/// The landscape sleep screen beside a cover: the space between the two, and
/// the width of the column the title block is centered in.
const SLEEP_COVER_GUTTER: i16 = 40;
const SLEEP_COVER_COLUMN: i16 = 360;

/// Where the sleep screen draws a cover of `size`: centered above the title in
/// portrait, at the left of a centered cover and title group in landscape.
fn sleep_cover_rect(frame_width: usize, frame_height: usize, (width, height): (u16, u16)) -> Rect {
    if frame_width < frame_height {
        let x = (frame_width as u16).saturating_sub(width) / 2;
        return Rect::new(x, SLEEP_COVER_TOP, width, height);
    }
    let group = width as i16 + SLEEP_COVER_GUTTER + SLEEP_COVER_COLUMN;
    let box_h = proto::image::cover::COVER_BOX.1;
    let y = crate::render::cover_slot_top(frame_height as i16) as u16
        + box_h.saturating_sub(height) / 2;
    Rect::new(((800 - group) / 2).max(0) as u16, y, width, height)
}

/// Where `request`'s Home, or its sleep screen when `sleep`, draws a cover of
/// `size`. `None` for a frame with no cover, or a size past the cover box.
pub fn cover_rect(request: RenderRequest, sleep: bool, size: (u16, u16)) -> Option<Rect> {
    let (box_w, box_h) = proto::image::cover::COVER_BOX;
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

/// The sleep bookplate: no key is listening, so there is no margin
/// rail — the one ceremonial centered screen. Same furniture as home
/// (caps author, progress rule, italic chapter name), centered. No
/// battery; a days-old panel image must not show stale numbers.
pub fn render_sleep(fb: &mut Framebuffer, request: RenderRequest, model: &UiRenderModel<'_>) {
    fb.set_frame(fb_frame(request.orientation));
    fb.clear(true);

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
    // A cover stands above the title in portrait and beside the block in
    // landscape. The caller draws its pixels inside the frame.
    let cover = model
        .active_book
        .cover
        .map(|size| sleep_cover_rect(fb.frame_width(), fb.frame_height(), size));
    let (cx, max_w, title_y) = match cover {
        Some(rect) => {
            crate::render::cover_frame(fb, rect);
            if portrait {
                let (_, lines, _) = crate::render::wrap_title_lines(
                    literata_display(),
                    model.active_book.title,
                    max_w as u16,
                    2,
                );
                let first = (rect.y + rect.h) as i16 + SLEEP_COVER_TITLE_DROP;
                (cx, max_w, first + 54 * lines.saturating_sub(1) as i16)
            } else {
                let column = (rect.x + rect.w) as i16 + SLEEP_COVER_GUTTER;
                (
                    column + SLEEP_COVER_COLUMN / 2,
                    SLEEP_COVER_COLUMN,
                    crate::render::cover_slot_top(fb.frame_height() as i16) + 120,
                )
            }
        }
        None => (cx, max_w, title_y),
    };

    draw_sleep_title(fb, model.active_book.title, cx, title_y, max_w as u16);
    // With a cover, a long author ends inside the measure.
    let caps = literata_small(FontStyle::Regular);
    let author = model.active_book.author;
    let author_w = if cover.is_some() { max_w } else { i16::MAX };
    let width = crate::render::ls_fitted_width(caps, author, author_w, 3);
    crate::render::ls_caps_fitted(fb, caps, author, cx - width / 2, title_y + 42, author_w, 3);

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
    /// The whole cover box, a wide cover, a narrow one, and the smallest.
    const COVER_SIZES: [(u16, u16); 4] = [(208, 312), (208, 120), (90, 312), (48, 48)];
    const TITLES: [&str; 2] = [
        "Short",
        "A Title Long Enough to Wrap Onto Every Line the Page Will Give It and Then Be Cut",
    ];

    /// Draws the frame with a cover of `size` and checks that it has room:
    /// inside the frame, nothing drawn where its pixels go, and a hairline
    /// around it.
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
        // The title block still stands on the frame, clear of the cover.
        let plain = book_model(title, None);
        let mut without = Framebuffer::new();
        if sleep {
            render_sleep(&mut without, request, &plain);
        } else {
            render_request(&mut without, request, &plain);
        }
        assert!(fb.bytes() != without.bytes(), "{what}");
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
            for size in COVER_SIZES {
                for title in TITLES {
                    for sleep in [false, true] {
                        let what = format!("{orientation:?} sleep={sleep} {size:?} {title:.5}");
                        assert_cover_has_room(request, sleep, title, size, &what);
                    }
                }
            }
            // A size the cover file cannot hold, and a frame that is not Home.
            let (box_w, box_h) = proto::image::cover::COVER_BOX;
            assert_eq!(cover_rect(request, false, (box_w + 1, box_h)), None);
            assert_eq!(cover_rect(request, true, (box_w, box_h + 1)), None);
            assert_eq!(cover_rect(request, false, (0, box_h)), None);
            state.view = AppView::Library;
            let library = state.render_request(app_core::RenderKind::Page);
            assert_eq!(cover_rect(library, false, (box_w, box_h)), None);
            assert!(cover_rect(library, true, (box_w, box_h)).is_some());
        }
    }

    /// Wider as caps than any column a cover leaves it, on both panels.
    const LONG_AUTHOR: &str = "Arthur Conan Doyle, Jules Verne and H. G. Wells";

    /// The first and last columns the author's caps ink, found by drawing
    /// the frame with the author and without one.
    fn author_ink(
        request: RenderRequest,
        sleep: bool,
        author: &'static str,
        cover: Option<(u16, u16)>,
    ) -> Option<(i16, i16)> {
        let draw = |author| {
            let mut model = book_model("Short", cover);
            model.active_book.author = author;
            let mut fb = Framebuffer::new();
            if sleep {
                render_sleep(&mut fb, request, &model);
            } else {
                render_request(&mut fb, request, &model);
            }
            fb
        };
        let (with, without) = (draw(author), draw(""));
        let mut columns = (0..with.frame_width())
            .filter(|&x| (0..with.frame_height()).any(|y| with.pixel(x, y) != without.pixel(x, y)));
        let first = columns.next()?;
        Some((first as i16, columns.next_back().unwrap_or(first) as i16))
    }

    #[test]
    fn a_long_author_ends_inside_the_column_a_cover_leaves() {
        let size = proto::image::cover::COVER_BOX;
        let whole = crate::render::ls_width(literata_small(FontStyle::Regular), LONG_AUTHOR, 3);
        for orientation in ORIENTATIONS {
            let mut state = app_core::ReaderState::boot();
            state.orientation = orientation;
            let request = state.render_request(app_core::RenderKind::Page);
            let portrait = app_core::is_portrait(orientation);
            for sleep in [false, true] {
                let what = format!("{orientation:?} sleep={sleep}");
                let rect = cover_rect(request, sleep, size).expect("a cover");
                let beside = (rect.x + rect.w) as i16;
                let (left, right) = if sleep && portrait {
                    let width = fb_frame(orientation).width() as i16;
                    (30, width - 30)
                } else if sleep {
                    let column = beside + SLEEP_COVER_GUTTER;
                    (column, column + SLEEP_COVER_COLUMN)
                } else {
                    let layout =
                        crate::render::ShellLayout::for_orientation(ui_orientation(orientation));
                    let left = if portrait {
                        layout.content_x
                    } else {
                        beside + crate::render::COVER_GUTTER
                    };
                    (left, layout.content_right)
                };
                assert!(whole > right - left, "{what}: the author is too long");
                let (first, last) =
                    author_ink(request, sleep, LONG_AUTHOR, Some(size)).expect("an author");
                assert!(
                    first >= left && last < right,
                    "{what}: ink {first}..={last} outside {left}..{right}"
                );
                // It is cut, and by no more than it has to be.
                assert!(last - first > (right - left) * 3 / 4, "{what}");

                // Without a cover the author is drawn whole, to the frame's
                // edge when it runs that far. The last column inked can stop a
                // letter gap short of the edge.
                let (first, last) =
                    author_ink(request, sleep, LONG_AUTHOR, None).expect("an author");
                let edge = fb_frame(orientation).width() as i16 - 1;
                assert!(
                    last - first > whole - 8 || last > edge - 8,
                    "{what}: {first}..={last}"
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
            for home in [TouchHomeContinue::ResumeBook, TouchHomeContinue::RetryBook] {
                request.touch_home_continue = home;
                for size in COVER_SIZES {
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
            for home in [
                TouchHomeContinue::OpenGuide,
                TouchHomeContinue::ChooseFromLibrary,
                TouchHomeContinue::Unavailable,
            ] {
                request.touch_home_continue = home;
                assert_eq!(cover_rect(request, false, (208, 312)), None, "{home:?}");
                let mut with = Framebuffer::new();
                render_request(&mut with, request, &book_model("Short", Some((208, 312))));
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
}
