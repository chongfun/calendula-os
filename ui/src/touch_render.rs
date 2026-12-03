//! Full-measure Imprint `TouchFirst` shell renderer and semantic hit-map producer.
//!
//! Geometry is derived purely from logical framebuffer dimensions (`fb.frame_width()`,
//! `fb.frame_height()`) so both orientations and both panel geometries (X4 and X3)
//! share one proportional layout without bezel-rail or button-side assumptions.

use crate::render::{
    app_orientation, app_view, book_progress_permille, display_volume, draw_chapter_colophon,
    draw_end_truncated, draw_library_book_in_measure, draw_qr, draw_text_centered,
    draw_text_truncated, fit_text, fmt_numbered_chapter, font_family_label, font_size_label,
    frontlight_brightness_label, frontlight_warmth_label, hline, image_mode_label, joined_title,
    library_action_row, line_spacing_label, ls_caps, ls_width, orientation_label, progress_rule,
    push_ipv4, push_str, push_usize, text_in, wrap_file_name, wrap_title_lines,
    DETAILS_LABEL_WIDTH, FOLDER_MARK_WIDTH, JOINED_TITLE_BYTES, OMISSION, RESCAN_NOTE,
    RESCAN_NOTE_PAD, RESCAN_RULE_WIDTH, TITLE_LEADING,
};
use crate::{
    UiImageMode, UiLibraryStatus, UiOrientation, UiRefreshPolicy, UiShell, UiSyncStatus, UiTocItem,
    UiView,
};
use app_core::touch::{HitMap, HitTarget, SwipePolicy, TouchModal, UiAction};
use app_core::{
    AppView, DisplayOrientation, ReadingOverlay, RenderRequest, ReturnOrigin, SettingKey,
    SettingValue, TouchHomeContinue, FRONTLIGHT_LEVELS, FRONTLIGHT_WARMTHS, LIBRARY_ACTIONS,
};
use display::fb::{FbFrame, Framebuffer};
use display::font::{
    draw_text, literata, literata_display, literata_small, measure_text, Alignment, BitmapFont,
    FontFamily, FontSize, FontStyle, FontWeight, LineSpacing,
};
use display::render::fill_rect;
use display::Rect;

const HEADER_H: i16 = 56;
const FOOTER_H: i16 = 56;
const ROW_H: i16 = 56;
const DOCK_H: i16 = 64;
const READING_OVERLAY_H: i16 = 64;
const MIN_BACK_W: i16 = 80;
const MAX_BACK_W: i16 = 160;
const BATTERY_RESERVE_W: i16 = 72;

#[derive(Clone, Copy)]
pub(crate) struct TouchLayout {
    pub portrait: bool,
    pub frame_width: i16,
    pub frame_height: i16,
    pub content_x: i16,
    pub content_right: i16,
    pub heading_cx: i16,
    pub footer_top: i16,
}

impl TouchLayout {
    pub(crate) const fn for_frame(frame_width: u16, frame_height: u16) -> Self {
        let fw = frame_width as i16;
        let fh = frame_height as i16;
        let portrait = fw < fh;
        let content_x = if portrait { 28 } else { 56 };
        let content_right = fw - content_x;
        Self {
            portrait,
            frame_width: fw,
            frame_height: fh,
            content_x,
            content_right,
            heading_cx: fw / 2,
            footer_top: fh - FOOTER_H,
        }
    }

    pub(crate) const fn for_orientation(orientation: UiOrientation) -> Self {
        let frame = match orientation {
            UiOrientation::LandscapeButtonsBottom => FbFrame::Landscape,
            UiOrientation::LandscapeButtonsTop => FbFrame::LandscapeFlipped,
            UiOrientation::PortraitButtonsLeft | UiOrientation::PortraitButtonsRight => {
                FbFrame::Portrait
            }
        };
        Self::for_frame(frame.width() as u16, frame.height() as u16)
    }

    const fn content_width(self) -> i16 {
        self.content_right - self.content_x
    }

    const fn edge_inset(self) -> i16 {
        if self.portrait {
            16
        } else {
            24
        }
    }

    const fn pager_width(self) -> u16 {
        if self.portrait {
            132
        } else {
            180
        }
    }
}

fn push_target(hit_map: &mut Option<&mut HitMap>, target: HitTarget) {
    if let Some(map) = hit_map.as_deref_mut() {
        map.push(target);
    }
}

fn set_modal(hit_map: &mut Option<&mut HitMap>, modal: TouchModal) {
    if let Some(map) = hit_map.as_deref_mut() {
        map.modal = modal;
    }
}

fn set_swipe(hit_map: &mut Option<&mut HitMap>, swipe: SwipePolicy) {
    if let Some(map) = hit_map.as_deref_mut() {
        map.set_swipe(swipe);
    }
}

fn set_outside_tap(hit_map: &mut Option<&mut HitMap>, action: Option<UiAction>) {
    if let Some(map) = hit_map.as_deref_mut() {
        map.set_outside_tap(action);
    }
}

pub(crate) fn render_shell(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    mut hit_map: Option<&mut HitMap>,
) {
    fb.clear(true);
    let layout = TouchLayout::for_frame(fb.frame_width() as u16, fb.frame_height() as u16);
    if let Some(map) = hit_map.as_deref_mut() {
        map.reset(
            app_orientation(shell.orientation),
            app_view(shell.view),
            TouchModal::None,
        );
    }
    match shell.view {
        UiView::Home => render_home(fb, shell, layout, &mut hit_map),
        UiView::Library => render_library(fb, shell, layout, &mut hit_map),
        UiView::Chapters => render_chapters(fb, shell, layout, &mut hit_map),
        UiView::Settings => render_settings(fb, shell, layout, &mut hit_map),
        UiView::Wireless => render_wireless(fb, shell, layout, &mut hit_map),
    }
}

// ------------------------------------------------------------------
// Shared Header & Folio Footer
// ------------------------------------------------------------------

fn header_back_width(layout: TouchLayout, label: &str) -> i16 {
    let small = literata_small(FontStyle::Regular);
    let arrow_w = measure_text(small, "\u{2190} ") as i16;
    let label_w = ls_width(small, label, 2);
    (layout.edge_inset() + arrow_w + label_w + 16).clamp(MIN_BACK_W, MAX_BACK_W)
}

pub(crate) fn header_back_rect(layout: TouchLayout, label: &str) -> Rect {
    Rect::new(
        0,
        0,
        header_back_width(layout, label) as u16,
        HEADER_H as u16,
    )
}

fn draw_battery(fb: &mut Framebuffer, layout: TouchLayout, percent: u8, baseline: i16) {
    let mut buf = [0u8; 8];
    let mut cursor = 0;
    push_usize(&mut buf, &mut cursor, usize::from(percent.min(100)));
    push_str(&mut buf, &mut cursor, "%");
    let label = text_in(&buf, cursor);
    let small = literata_small(FontStyle::Regular);
    let width = measure_text(small, label) as i16;
    draw_text(
        fb,
        small,
        label,
        layout.frame_width - layout.edge_inset() - width,
        baseline,
        false,
    );
}

fn draw_header(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    title: &str,
    battery_percent: u8,
    back: Option<(&str, UiAction)>,
    hit_map: &mut Option<&mut HitMap>,
) {
    let small = literata_small(FontStyle::Regular);
    let baseline = 35;
    let mut left_guard = BATTERY_RESERVE_W;
    if let Some((label, action)) = back {
        let back_rect = header_back_rect(layout, label);
        left_guard = left_guard.max(back_rect.w as i16 + 8);
        let arrow_end = draw_text(fb, small, "\u{2190} ", layout.edge_inset(), baseline, false);
        ls_caps(fb, small, label, arrow_end, baseline, 2);
        push_target(hit_map, HitTarget::tap_only(back_rect, action));
    }

    draw_battery(fb, layout, battery_percent, baseline);

    let max_heading_w = (layout.heading_cx - left_guard).max(80) * 2;
    let (shown, extra) = fit_heading_caps(small, title, max_heading_w);
    let width = ls_width(small, shown, extra);
    ls_caps(
        fb,
        small,
        shown,
        layout.heading_cx - width / 2,
        baseline,
        extra,
    );
    hline(fb, layout.content_x, HEADER_H, layout.content_width());
}

fn fit_heading_caps<'a>(font: &BitmapFont, text: &'a str, max_w: i16) -> (&'a str, i16) {
    if ls_width(font, text, 4) <= max_w {
        return (text, 4);
    }
    if ls_width(font, text, 2) <= max_w {
        return (text, 2);
    }
    let mut end = text.len();
    while end > 0 {
        if text.is_char_boundary(end) && ls_width(font, &text[..end], 2) <= max_w {
            return (&text[..end], 2);
        }
        end -= 1;
    }
    ("", 2)
}

fn draw_pager(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    start: usize,
    total: usize,
    visible_rows: usize,
    allow_paging: bool,
    hit_map: &mut Option<&mut HitMap>,
) {
    let (page, page_count) = app_core::viewport_page_info(start, total, visible_rows);
    let y_top = layout.footer_top;
    let baseline = y_top + 35;
    hline(fb, layout.content_x, y_top, layout.content_width());

    let small = literata_small(FontStyle::Regular);
    let mut buf = [0u8; 32];
    let mut cursor = 0;
    push_str(&mut buf, &mut cursor, "\u{2013} ");
    push_usize(&mut buf, &mut cursor, usize::from(page));
    push_str(&mut buf, &mut cursor, " of ");
    push_usize(&mut buf, &mut cursor, usize::from(page_count));
    push_str(&mut buf, &mut cursor, " \u{2013}");
    draw_text_centered(
        fb,
        small,
        text_in(&buf, cursor),
        layout.heading_cx,
        baseline,
    );

    if !allow_paging {
        return;
    }

    let pager_w = layout.pager_width();
    if page > 1 {
        let arrow_end = draw_text(fb, small, "\u{2190} ", layout.edge_inset(), baseline, false);
        ls_caps(fb, small, "prev", arrow_end, baseline, 2);
        push_target(
            hit_map,
            HitTarget::tap_only(
                Rect::new(0, y_top as u16, pager_w, FOOTER_H as u16),
                UiAction::ListPagePrev,
            ),
        );
    }
    if page < page_count {
        let label_w = ls_width(small, "next", 2) + measure_text(small, " \u{2192}") as i16;
        let x = layout.frame_width - layout.edge_inset() - label_w;
        ls_caps(fb, small, "next", x, baseline, 2);
        let arrow_x = x + ls_width(small, "next", 2);
        draw_text(fb, small, " \u{2192}", arrow_x, baseline, false);
        push_target(
            hit_map,
            HitTarget::tap_only(
                Rect::new(
                    (layout.frame_width as u16).saturating_sub(pager_w),
                    y_top as u16,
                    pager_w,
                    FOOTER_H as u16,
                ),
                UiAction::ListPageNext,
            ),
        );
    }
}

fn draw_centered_note(fb: &mut Framebuffer, layout: TouchLayout, text: &str) {
    let y = (layout.frame_height + HEADER_H) / 2;
    draw_centered_wrapped(fb, literata(FontStyle::Italic), text, layout, y, 28);
}

fn draw_centered_wrapped(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    layout: TouchLayout,
    y: i16,
    line_step: i16,
) {
    let max_w = layout.content_width().max(80) as u16;
    if measure_text(font, text) <= max_w {
        draw_text_centered(fb, font, text, layout.heading_cx, y);
        return;
    }
    let (lines, count, _) = wrap_title_lines(font, text, max_w, 2);
    for (idx, line) in lines.iter().take(count).enumerate() {
        draw_text_centered(
            fb,
            font,
            line,
            layout.heading_cx,
            y + (idx as i16) * line_step,
        );
    }
}

fn draw_left_wrapped(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    layout: TouchLayout,
    y: i16,
    line_step: i16,
) {
    let max_w = layout.content_width().max(80) as u16;
    let (lines, count, _) = wrap_title_lines(font, text, max_w, 2);
    for (idx, line) in lines.iter().take(count).enumerate() {
        draw_text(
            fb,
            font,
            line,
            layout.content_x,
            y + (idx as i16) * line_step,
            false,
        );
    }
}

fn draw_footer_note(fb: &mut Framebuffer, layout: TouchLayout, text: &str) {
    draw_text_centered(
        fb,
        literata_small(FontStyle::Italic),
        text,
        layout.heading_cx,
        layout.footer_top - 22,
    );
}

fn draw_box_button(
    fb: &mut Framebuffer,
    rect: Rect,
    font: &BitmapFont,
    label: &str,
    filled: bool,
    disabled: bool,
) {
    let x = rect.x as i16;
    let y = rect.y as i16;
    let w = rect.w as i16;
    let h = rect.h as i16;
    if filled {
        fill_rect(fb, rect, false);
    } else {
        fill_rect(fb, rect, true);
        if !disabled {
            hline(fb, x, y, w);
            hline(fb, x, y + h - 1, w);
            fill_rect(fb, Rect::new(rect.x, rect.y, 1, rect.h), false);
            fill_rect(
                fb,
                Rect::new(rect.x + rect.w.saturating_sub(1), rect.y, 1, rect.h),
                false,
            );
        }
    }
    let shown = fit_text(font, label, rect.w.saturating_sub(12));
    let text_w = measure_text(font, shown) as i16;
    let tx = x + (w - text_w) / 2;
    let ty = y + (h + font.baseline as i16) / 2 - 2;
    draw_text(fb, font, shown, tx, ty, filled);
}

// ------------------------------------------------------------------
// 1. Home
// ------------------------------------------------------------------

fn render_home(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    draw_battery(fb, layout, shell.battery_percent, 35);

    let dock_top = layout.frame_height - DOCK_H;
    hline(fb, layout.content_x, dock_top, layout.content_width());

    let dock_items = [
        ("library", AppView::Library),
        ("wireless", AppView::Wireless),
        ("settings", AppView::Settings),
    ];
    let small = literata_small(FontStyle::Regular);
    let fw = layout.frame_width as u16;
    for (idx, (label, view)) in dock_items.iter().enumerate() {
        let x0 = ((u32::from(fw) * idx as u32) / 3) as u16;
        let x1 = ((u32::from(fw) * (idx as u32 + 1)) / 3) as u16;
        if idx > 0 {
            fill_rect(
                fb,
                Rect::new(x0, (dock_top + 12) as u16, 1, (DOCK_H - 24) as u16),
                false,
            );
        }
        let w = ls_width(small, label, 2);
        let cx = x0 as i16 + ((x1 - x0) as i16) / 2;
        ls_caps(fb, small, label, cx - w / 2, dock_top + 38, 2);
        push_target(
            hit_map,
            HitTarget::tap_only(
                Rect::new(x0, dock_top as u16, x1.saturating_sub(x0), DOCK_H as u16),
                UiAction::OpenView(*view),
            ),
        );
    }

    let title_font = literata_display();
    let max_lines = if layout.portrait { 3 } else { 2 };
    let title_y = if layout.portrait {
        layout.frame_height * 5 / 16
    } else {
        152
    };

    let mut block_top = (title_y - 48).max(56) as u16;
    let action_btn_h: i16 = 56;
    let action_btn_y = if layout.portrait {
        title_y + 180
    } else {
        title_y + 148
    };
    let action_btn_w = layout.content_width().min(280) as u16;

    match shell.touch_home_continue {
        TouchHomeContinue::ResumeBook
        | TouchHomeContinue::RetryBook
        | TouchHomeContinue::OpenGuide => {
            let (lines, count, overflow) = wrap_title_lines(
                title_font,
                shell.active_book.title,
                layout.content_width() as u16,
                max_lines,
            );
            let top_line_y = title_y - TITLE_LEADING * (count - 1) as i16;
            block_top = (top_line_y - i16::from(title_font.baseline)).max(56) as u16;
            for (index, line) in lines[..count].iter().enumerate() {
                let y = title_y - TITLE_LEADING * (count - 1 - index) as i16;
                let end = draw_text(fb, title_font, line, layout.content_x, y, false);
                if overflow && index == count - 1 {
                    draw_text(fb, title_font, "...", end, y, false);
                }
            }
            if !shell.active_book.author.is_empty() {
                ls_caps(
                    fb,
                    small,
                    shell.active_book.author,
                    layout.content_x,
                    title_y + 40,
                    3,
                );
            }
            let permille = book_progress_permille(
                shell.page,
                shell.page_count,
                shell.active_book.progress_permille,
            );
            progress_rule(fb, layout.content_x, title_y + 82, 240, permille);
            draw_chapter_colophon(
                fb,
                shell.chapters,
                shell.chapter,
                shell.chapter_title,
                layout.content_x,
                title_y + 114,
                layout.content_width(),
            );
            let btn_label = match shell.touch_home_continue {
                TouchHomeContinue::RetryBook => "RETRY \u{2192}",
                TouchHomeContinue::ResumeBook => "CONTINUE \u{2192}",
                _ => "OPEN GUIDE \u{2192}",
            };
            draw_box_button(
                fb,
                Rect::new(
                    layout.content_x as u16,
                    action_btn_y as u16,
                    action_btn_w,
                    action_btn_h as u16,
                ),
                small,
                btn_label,
                false,
                false,
            );
            let total_h = ((action_btn_y + action_btn_h) - block_top as i16).max(56) as u16;
            push_target(
                hit_map,
                HitTarget::tap_only(
                    Rect::new(
                        layout.content_x as u16,
                        block_top,
                        layout.content_width() as u16,
                        total_h,
                    ),
                    UiAction::OpenView(AppView::Reading),
                ),
            );
        }
        TouchHomeContinue::ChooseFromLibrary => {
            let (lines, count, _) = wrap_title_lines(
                title_font,
                "Choose a book",
                layout.content_width() as u16,
                1,
            );
            let top_line_y = title_y;
            block_top = (top_line_y - i16::from(title_font.baseline)).max(56) as u16;
            if count > 0 {
                draw_text(fb, title_font, lines[0], layout.content_x, title_y, false);
            }
            draw_left_wrapped(
                fb,
                literata(FontStyle::Italic),
                "library changed \u{2014} select a book to read",
                layout,
                title_y + 46,
                26,
            );
            draw_box_button(
                fb,
                Rect::new(
                    layout.content_x as u16,
                    action_btn_y as u16,
                    action_btn_w,
                    action_btn_h as u16,
                ),
                small,
                "OPEN LIBRARY \u{2192}",
                false,
                false,
            );
            let total_h = ((action_btn_y + action_btn_h) - block_top as i16).max(56) as u16;
            push_target(
                hit_map,
                HitTarget::tap_only(
                    Rect::new(
                        layout.content_x as u16,
                        block_top,
                        layout.content_width() as u16,
                        total_h,
                    ),
                    UiAction::OpenView(AppView::Library),
                ),
            );
        }
        TouchHomeContinue::Unavailable => {
            let _ = block_top;
            draw_text(
                fb,
                title_font,
                "Book unavailable",
                layout.content_x,
                title_y,
                false,
            );
            draw_left_wrapped(
                fb,
                literata(FontStyle::Italic),
                "select another book from your library",
                layout,
                title_y + 46,
                26,
            );
        }
    }
    set_swipe(hit_map, SwipePolicy::NONE);
}

// ------------------------------------------------------------------
// 2. Library
// ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum LibraryTouchMode {
    Details,
    Sheet,
    HeldMove,
    HeldBusy,
    Live,
}

fn library_touch_mode(shell: &UiShell<'_>) -> LibraryTouchMode {
    let has_ready_listing = shell.library_status == UiLibraryStatus::Ready
        && shell.library_total > 0
        && !shell.library_entries.is_empty();
    if shell.library_menu == app_core::LibraryMenu::Details
        && shell.library_status == UiLibraryStatus::Ready
    {
        LibraryTouchMode::Details
    } else if shell.library_move_pending {
        LibraryTouchMode::HeldMove
    } else if matches!(shell.library_menu, app_core::LibraryMenu::Busy { .. }) {
        LibraryTouchMode::HeldBusy
    } else if matches!(shell.library_menu, app_core::LibraryMenu::Sheet { .. }) && has_ready_listing
    {
        LibraryTouchMode::Sheet
    } else {
        LibraryTouchMode::Live
    }
}

fn library_back_label(shell: &UiShell<'_>, mode: LibraryTouchMode) -> &'static str {
    match mode {
        LibraryTouchMode::Details => "close",
        LibraryTouchMode::HeldMove => "cancel",
        LibraryTouchMode::HeldBusy => match shell.touch_return_origin {
            ReturnOrigin::Reading => "back",
            ReturnOrigin::Home => "home",
        },
        LibraryTouchMode::Sheet => "cancel",
        LibraryTouchMode::Live => {
            if shell.touch_library_in_folder || !shell.library_folder.is_empty() {
                "up"
            } else {
                match shell.touch_return_origin {
                    ReturnOrigin::Reading => "back",
                    ReturnOrigin::Home => "home",
                }
            }
        }
    }
}

fn render_library(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    let mode = library_touch_mode(shell);
    if mode == LibraryTouchMode::Details {
        render_library_details(fb, shell, layout, hit_map);
        return;
    }

    let in_folder = shell.touch_library_in_folder || !shell.library_folder.is_empty();
    let title = if in_folder && !shell.library_folder.is_empty() {
        shell.library_folder
    } else {
        "Library"
    };
    let back_label = library_back_label(shell, mode);
    let mut no_hit_map: Option<&mut HitMap> = None;
    let header_sink = if mode == LibraryTouchMode::Sheet {
        &mut no_hit_map
    } else {
        &mut *hit_map
    };
    draw_header(
        fb,
        layout,
        title,
        shell.battery_percent,
        Some((back_label, UiAction::Back)),
        header_sink,
    );

    if matches!(
        mode,
        LibraryTouchMode::HeldMove | LibraryTouchMode::HeldBusy
    ) {
        set_modal(hit_map, TouchModal::LibraryHeld);
        set_swipe(hit_map, SwipePolicy::NONE);
    }

    match shell.library_status {
        UiLibraryStatus::NotScanned | UiLibraryStatus::Scanning => {
            draw_centered_note(fb, layout, "reading the card\u{2026}");
            return;
        }
        UiLibraryStatus::Error => {
            draw_centered_note(fb, layout, "the library is unavailable");
            return;
        }
        UiLibraryStatus::Empty => {
            draw_centered_note(fb, layout, "no books \u{2014} add EPUB files to /books");
            return;
        }
        UiLibraryStatus::Ready => {}
    }

    let has_listing = shell.library_total > 0 && !shell.library_entries.is_empty();
    if !has_listing {
        draw_centered_note(
            fb,
            layout,
            if shell.library_total == 0 {
                "no books \u{2014} add EPUB files to /books"
            } else {
                "reading the card\u{2026}"
            },
        );
        if shell.library_rescanning {
            rescan_footer(fb, layout, shell.library_rescan_percent);
        }
        if shell.library_total == 0 || mode != LibraryTouchMode::Live {
            return;
        }
        let total = usize::from(shell.library_total);
        let visible_rows = app_core::touch_library_visible_rows(layout.portrait);
        let start =
            app_core::clamp_page_start(usize::from(shell.touch_viewport_start), total, visible_rows);
        draw_pager(fb, layout, start, total, visible_rows, true, hit_map);
        let (page, page_count) = app_core::viewport_page_info(start, total, visible_rows);
        set_swipe(
            hit_map,
            SwipePolicy::list_paging(page > 1, page < page_count),
        );
        return;
    }

    let total = usize::from(shell.library_total);
    let visible_rows = app_core::touch_library_visible_rows(layout.portrait);
    let start =
        app_core::clamp_page_start(usize::from(shell.touch_viewport_start), total, visible_rows);
    let window_start = usize::from(shell.library_window_start);
    let body = literata(FontStyle::Regular);
    let row_y0 = 64i16;
    let mut any_visible_book = false;

    for row in 0..visible_rows {
        let abs = start + row;
        if abs >= total {
            break;
        }
        let Some(entry) = abs
            .checked_sub(window_start)
            .and_then(|offset| shell.library_entries.get(offset))
        else {
            continue;
        };
        let row_top = row_y0 + (row as i16) * ROW_H;
        let baseline = row_top + 36;
        if entry.is_folder {
            let drawn = draw_end_truncated(
                fb,
                body,
                entry.name,
                layout.content_x,
                baseline,
                (layout.content_width().max(0) as usize).saturating_sub(FOLDER_MARK_WIDTH),
            );
            draw_text_truncated(
                fb,
                body,
                "/",
                layout.content_x + drawn as i16,
                baseline,
                FOLDER_MARK_WIDTH,
                false,
            );
        } else {
            any_visible_book = true;
            draw_library_book_in_measure(
                fb,
                body,
                layout.content_x,
                layout.content_right,
                entry,
                shell.library_folder,
                baseline,
            );
        }
        if mode == LibraryTouchMode::Live {
            let rect = Rect::new(
                layout.content_x as u16,
                row_top as u16,
                layout.content_width() as u16,
                ROW_H as u16,
            );
            let tap = Some(UiAction::ListRow {
                view: AppView::Library,
                row: row as u8,
                toggle_expand: false,
            });
            let long_press = if entry.is_folder {
                None
            } else {
                Some(UiAction::ListRow {
                    view: AppView::Library,
                    row: row as u8,
                    toggle_expand: true,
                })
            };
            push_target(
                hit_map,
                HitTarget {
                    bounds: rect,
                    tap,
                    long_press,
                },
            );
        }
    }

    if shell.library_rescanning {
        rescan_footer(fb, layout, shell.library_rescan_percent);
    } else {
        match shell.library_menu {
            app_core::LibraryMenu::Busy {
                action: app_core::LibraryAction::ClearCache,
                ..
            } => draw_footer_note(fb, layout, "clearing\u{2026}"),
            app_core::LibraryMenu::Done {
                action: app_core::LibraryAction::ClearCache,
                ok,
            } => draw_footer_note(
                fb,
                layout,
                if ok {
                    "cache cleared"
                } else {
                    "cache not cleared"
                },
            ),
            _ if mode == LibraryTouchMode::Live && any_visible_book => {
                draw_footer_note(fb, layout, "Hold a book for actions");
            }
            _ => {}
        }
    }

    let allow_paging = mode == LibraryTouchMode::Live;
    let pager_sink = if allow_paging {
        &mut *hit_map
    } else {
        &mut no_hit_map
    };
    draw_pager(
        fb,
        layout,
        start,
        total,
        visible_rows,
        allow_paging,
        pager_sink,
    );

    if mode == LibraryTouchMode::Live {
        let (page, page_count) = app_core::viewport_page_info(start, total, visible_rows);
        set_swipe(
            hit_map,
            SwipePolicy::list_paging(page > 1, page < page_count),
        );
    }

    if mode == LibraryTouchMode::Sheet {
        let selected_name = usize::from(shell.selection)
            .checked_sub(window_start)
            .and_then(|offset| shell.library_entries.get(offset))
            .map(|entry| entry.name)
            .unwrap_or("this book");
        render_library_sheet(fb, layout, selected_name, hit_map);
    }
}

const fn rescan_lines(layout: TouchLayout) -> (i16, i16) {
    (layout.footer_top - 30, layout.footer_top - 12)
}

fn rescan_footer(fb: &mut Framebuffer, layout: TouchLayout, percent: Option<u8>) {
    let font = literata_small(FontStyle::Italic);
    let (note_y, rule_y) = rescan_lines(layout);
    draw_text_centered(fb, font, RESCAN_NOTE, layout.heading_cx, note_y);
    let permille = percent.map_or(0, |p| u16::from(p) * 10);
    progress_rule(
        fb,
        layout.heading_cx - RESCAN_RULE_WIDTH / 2,
        rule_y,
        RESCAN_RULE_WIDTH,
        permille,
    );
}

pub(crate) fn redraw_rescan_footer(
    fb: &mut Framebuffer,
    orientation: UiOrientation,
    percent: Option<u8>,
) {
    let layout = TouchLayout::for_orientation(orientation);
    let font = literata_small(FontStyle::Italic);
    let text_w = measure_text(font, RESCAN_NOTE) as i16;
    let widest = RESCAN_RULE_WIDTH.max(text_w);
    let x = layout.heading_cx - widest / 2 - RESCAN_NOTE_PAD;
    let (note_y, rule_y) = rescan_lines(layout);
    let y = note_y - font.baseline as i16 - 2;
    let h = rule_y + 5 - y;
    fill_rect(
        fb,
        Rect::new(
            x as u16,
            y as u16,
            (widest + 2 * RESCAN_NOTE_PAD) as u16,
            h as u16,
        ),
        true,
    );
    rescan_footer(fb, layout, percent);
}

pub(crate) fn rescan_plate_hit_map(request: RenderRequest, hit_map: &mut HitMap) {
    let layout =
        TouchLayout::for_orientation(crate::app_render::ui_orientation(request.orientation));
    hit_map.reset(
        request.orientation,
        AppView::Library,
        TouchModal::LibraryHeld,
    );
    hit_map.push(HitTarget::tap_only(
        header_back_rect(layout, "cancel"),
        UiAction::Back,
    ));
    hit_map.set_swipe(SwipePolicy::NONE);
}

fn render_library_sheet(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    title: &str,
    hit_map: &mut Option<&mut HitMap>,
) {
    set_modal(hit_map, TouchModal::LibrarySheet);
    set_swipe(hit_map, SwipePolicy::DISMISS_LIBRARY_MODAL);
    set_outside_tap(hit_map, Some(UiAction::DismissLibraryModal));

    let actions = LIBRARY_ACTIONS;
    let sheet_hdr_h = ROW_H;
    let pad_h = 12i16;
    let height = sheet_hdr_h + ROW_H * actions.len() as i16 + pad_h;
    let card_w = layout.content_width().min(500);
    let x0 = layout.heading_cx - card_w / 2;
    let x1 = x0 + card_w;
    let bottom = layout.footer_top - 16;
    let top = bottom - height;

    fill_rect(
        fb,
        Rect::new(x0 as u16, top as u16, card_w as u16, height as u16),
        true,
    );
    for (bx, by, bw, bh) in [
        (x0, top, card_w, 2),
        (x0, bottom - 2, card_w, 2),
        (x0, top, 2, height),
        (x1 - 2, top, 2, height),
    ] {
        fill_rect(
            fb,
            Rect::new(bx as u16, by as u16, bw as u16, bh as u16),
            false,
        );
    }

    let close_w = 96i16;
    let close_rect = Rect::new(
        (x1 - close_w) as u16,
        top as u16,
        close_w as u16,
        ROW_H as u16,
    );
    let small = literata_small(FontStyle::Regular);
    let close_label_w = ls_width(small, "close", 2);
    ls_caps(fb, small, "close", x1 - 16 - close_label_w, top + 35, 2);
    draw_text_truncated(
        fb,
        literata_small(FontStyle::Italic),
        title,
        x0 + 20,
        top + 35,
        (card_w - close_w - 28).max(40) as usize,
        false,
    );
    hline(fb, x0 + 12, top + sheet_hdr_h - 1, card_w - 24);

    push_target(
        hit_map,
        HitTarget::swallow(Rect::new(
            x0 as u16,
            top as u16,
            (card_w - close_w) as u16,
            ROW_H as u16,
        )),
    );
    push_target(
        hit_map,
        HitTarget::tap_only(close_rect, UiAction::DismissLibraryModal),
    );

    let body = literata(FontStyle::Regular);
    let rows_top = top + sheet_hdr_h;
    for (index, action) in actions.iter().enumerate() {
        let ry = rows_top + ROW_H * index as i16;
        draw_text(
            fb,
            body,
            library_action_row(*action),
            x0 + 24,
            ry + 36,
            false,
        );
        push_target(
            hit_map,
            HitTarget::tap_only(
                Rect::new(x0 as u16, ry as u16, card_w as u16, ROW_H as u16),
                UiAction::LibrarySheetAction { row: index as u8 },
            ),
        );
    }

    let rows_bottom = rows_top + ROW_H * actions.len() as i16;
    push_target(
        hit_map,
        HitTarget::swallow(Rect::new(
            x0 as u16,
            rows_bottom as u16,
            card_w as u16,
            (bottom - rows_bottom).max(0) as u16,
        )),
    );
}

fn render_library_details(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    draw_header(
        fb,
        layout,
        "Book details",
        shell.battery_percent,
        Some(("close", UiAction::DismissLibraryModal)),
        hit_map,
    );
    set_modal(hit_map, TouchModal::LibraryDetails);
    set_swipe(hit_map, SwipePolicy::DISMISS_LIBRARY_MODAL);

    let selected = usize::from(shell.selection)
        .checked_sub(usize::from(shell.library_window_start))
        .and_then(|offset| shell.library_entries.get(offset))
        .filter(|entry| !entry.is_folder);
    let Some(book) = selected else {
        draw_centered_note(fb, layout, "book details unavailable");
        return;
    };

    let label_font = literata_small(FontStyle::Italic);
    let body_font = literata(FontStyle::Regular);
    let x = layout.content_x;
    let width = layout.content_width().max(0);
    let (value_x, label_step, line_step, field_gap) = if layout.portrait {
        (x, 30, 38, 18)
    } else {
        (x + DETAILS_LABEL_WIDTH, 0, 36, 14)
    };
    let value_width = (width - (value_x - x)).max(0) as u16;
    let mut joined = [0; JOINED_TITLE_BYTES];
    let (title, gap) = joined_title(book, &mut joined);
    let mut y = 104;
    for (label, value, lines) in [
        ("TITLE", title, 3),
        ("SERIES", book.series, 1),
        ("VOLUME", display_volume(book.volume), 1),
        ("FILE", book.file_name, 0),
    ] {
        if value.is_empty() {
            continue;
        }
        draw_text(fb, label_font, label, x, y, false);
        y += label_step;
        let (rows, count, overflow) = if lines == 0 {
            let ([first, second], count, overflow) = wrap_file_name(body_font, value, value_width);
            ([first, second, ""], count, overflow)
        } else {
            wrap_title_lines(body_font, value, value_width, lines)
        };
        for (index, row) in rows[..count].iter().enumerate() {
            let at = draw_text(fb, body_font, row, value_x, y, false);
            if overflow && index + 1 == count {
                draw_text(fb, body_font, OMISSION, at, y, false);
            }
            y += line_step;
        }
        y += field_gap;
    }
    if gap {
        draw_footer_note(fb, layout, "long title: beginning and end shown");
    }
}

// ------------------------------------------------------------------
// 3. Contents
// ------------------------------------------------------------------

fn render_chapters(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    draw_header(
        fb,
        layout,
        "Contents",
        shell.battery_percent,
        Some(("back", UiAction::Back)),
        hit_map,
    );

    let total = (shell.chapters_total as usize).max(shell.chapters.len());
    if total == 0 || shell.chapters.is_empty() {
        draw_centered_note(fb, layout, "no chapters found");
        return;
    }
    if usize::from(shell.selection) >= total {
        draw_centered_note(fb, layout, "loading contents\u{2026}");
        return;
    }

    let window_start = usize::from(shell.chapters_window_start);
    let is_sub_bit = |idx: usize| {
        idx < shell.chapter_subsections.len() * 8
            && (shell.chapter_subsections[idx / 8] & (1 << (idx % 8))) != 0
    };
    let is_chapter_visible = |c: usize, current_parent: &mut Option<u16>| -> bool {
        if !shell.chapter_subsections.is_empty() {
            let is_sub = is_sub_bit(c);
            if !is_sub {
                *current_parent = Some(c as u16);
            }
            !is_sub
                || (shell.chapters_expanded.is_some() && shell.chapters_expanded == *current_parent)
        } else {
            c.checked_sub(window_start)
                .and_then(|offset| shell.chapters.get(offset))
                .map(|item| item.is_visible())
                .unwrap_or(true)
        }
    };

    let mut visible_total = 0usize;
    let mut current_parent = None;
    for c in 0..total {
        if is_chapter_visible(c, &mut current_parent) {
            visible_total += 1;
        }
    }
    if visible_total == 0 {
        draw_centered_note(fb, layout, "no chapters found");
        return;
    }

    let max_rows = app_core::touch_toc_visible_rows(layout.portrait);
    let start_visible = app_core::clamp_page_start(
        usize::from(shell.touch_viewport_start),
        visible_total,
        max_rows,
    );

    let row_y0 = if layout.portrait { 64i16 } else { 72i16 };
    let mut current_visible = 0usize;
    let mut current_parent = None;
    let mut rows_drawn = 0usize;

    for c in 0..total {
        if !is_chapter_visible(c, &mut current_parent) {
            continue;
        }
        if current_visible >= start_visible && rows_drawn < max_rows {
            let fallback_item;
            let item = if let Some(item) = c
                .checked_sub(window_start)
                .and_then(|offset| shell.chapters.get(offset))
                .filter(|item| item.chapter == c as u16)
                .or_else(|| shell.chapters.iter().find(|item| item.chapter == c as u16))
            {
                item
            } else {
                let is_sub = !shell.chapter_subsections.is_empty() && is_sub_bit(c);
                let has_subsections = !shell.chapter_subsections.is_empty()
                    && !is_sub
                    && c + 1 < total
                    && is_sub_bit(c + 1);
                fallback_item = UiTocItem {
                    title: "",
                    level: if is_sub { 2 } else { 1 },
                    page: 0,
                    has_subsections,
                    expanded: has_subsections && shell.chapters_expanded == Some(c as u16),
                    is_subsection: is_sub,
                    chapter: c as u16,
                };
                &fallback_item
            };

            let row_top = row_y0 + (rows_drawn as i16) * ROW_H;
            let baseline = row_top + 36;
            let is_active = c == usize::from(shell.chapter);
            draw_touch_toc_row(fb, layout, item, c, row_top, baseline, is_active);

            let row_idx = rows_drawn as u8;
            if item.has_subsections {
                let disc_w = ROW_H as u16;
                push_target(
                    hit_map,
                    HitTarget::tap_only(
                        Rect::new(
                            layout.content_x as u16,
                            row_top as u16,
                            disc_w,
                            ROW_H as u16,
                        ),
                        UiAction::ListRow {
                            view: AppView::Chapters,
                            row: row_idx,
                            toggle_expand: true,
                        },
                    ),
                );
                push_target(
                    hit_map,
                    HitTarget::tap_only(
                        Rect::new(
                            (layout.content_x + ROW_H) as u16,
                            row_top as u16,
                            (layout.content_width() - ROW_H).max(0) as u16,
                            ROW_H as u16,
                        ),
                        UiAction::ListRow {
                            view: AppView::Chapters,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ),
                );
            } else {
                push_target(
                    hit_map,
                    HitTarget::tap_only(
                        Rect::new(
                            layout.content_x as u16,
                            row_top as u16,
                            layout.content_width() as u16,
                            ROW_H as u16,
                        ),
                        UiAction::ListRow {
                            view: AppView::Chapters,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ),
                );
            }

            rows_drawn += 1;
        }
        current_visible += 1;
        if rows_drawn >= max_rows {
            break;
        }
    }

    draw_pager(
        fb,
        layout,
        start_visible,
        visible_total,
        max_rows,
        true,
        hit_map,
    );
    let (page, page_count) = app_core::viewport_page_info(start_visible, visible_total, max_rows);
    set_swipe(
        hit_map,
        SwipePolicy::list_paging(page > 1, page < page_count),
    );
}

fn draw_touch_toc_row(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    item: &UiTocItem<'_>,
    index: usize,
    row_top: i16,
    baseline: i16,
    active: bool,
) {
    let style = match (active, item.is_subsection) {
        (true, true) => FontStyle::BoldItalic,
        (true, false) => FontStyle::Bold,
        (false, true) => FontStyle::Italic,
        (false, false) => FontStyle::Regular,
    };
    let body = literata(style);
    if item.has_subsections {
        let chevron = if item.expanded {
            "\u{25bc}"
        } else {
            "\u{25b6}"
        };
        let cw = measure_text(literata(FontStyle::Regular), chevron) as i16;
        draw_text(
            fb,
            literata(FontStyle::Regular),
            chevron,
            layout.content_x + (ROW_H - cw) / 2,
            baseline,
            false,
        );
    }
    let title_x = if item.has_subsections {
        layout.content_x + ROW_H
    } else if item.is_subsection {
        layout.content_x + ROW_H + 18
    } else {
        layout.content_x + (item.level.saturating_sub(1) as i16 * 18)
    };
    let _ = row_top;

    let mut numbered = [0u8; 32];
    let title = if item.title.is_empty() {
        fmt_numbered_chapter(index + 1, &mut numbered)
    } else {
        item.title
    };

    if item.page == 0 {
        draw_text_truncated(
            fb,
            body,
            title,
            title_x,
            baseline,
            (layout.content_right - title_x).max(0) as usize,
            false,
        );
        return;
    }

    let mut page_buf = [0u8; 16];
    let mut cursor = 0;
    push_usize(&mut page_buf, &mut cursor, item.page as usize);
    let page = text_in(&page_buf, cursor);
    let page_w = measure_text(body, page) as i16;

    let title_max = (layout.content_right - title_x - page_w - 40).max(40) as u16;
    let shown = fit_text(body, title, title_max);
    let end_x = draw_text(fb, body, shown, title_x, baseline, false);
    let mut dx = end_x + 16;
    while dx < layout.content_right - page_w - 14 {
        fill_rect(fb, Rect::new(dx as u16, (baseline - 2) as u16, 1, 1), false);
        dx += 8;
    }
    draw_text(
        fb,
        body,
        page,
        layout.content_right - page_w,
        baseline,
        false,
    );
}

// ------------------------------------------------------------------
// 4. Settings
// ------------------------------------------------------------------

fn render_settings(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    let back_label = match shell.touch_return_origin {
        ReturnOrigin::Reading => "back",
        ReturnOrigin::Home => "home",
    };
    draw_header(
        fb,
        layout,
        "Settings",
        shell.battery_percent,
        Some((back_label, UiAction::Back)),
        hit_map,
    );

    let total_rows = usize::from(app_core::settings_item_count_for_model(
        shell.frontlight_available,
        true,
    ));
    let visible_rows = app_core::touch_settings_visible_rows(layout.portrait);
    let start = app_core::clamp_page_start(
        usize::from(shell.touch_viewport_start),
        total_rows,
        visible_rows,
    );
    let end = (start + visible_rows).min(total_rows);

    let row_y0 = 64i16;
    let row_step = if layout.portrait { 128i16 } else { 68i16 };

    for (visible_idx, index) in (start..end).enumerate() {
        let row_index = app_core::settings_row_index(index, true);
        let Some(key) = app_core::setting_key_for_row(row_index, shell.frontlight_available) else {
            continue;
        };
        let row_top = row_y0 + (visible_idx as i16) * row_step;
        let ctrl_rect = if layout.portrait {
            let label_y = row_top + 28;
            draw_text(
                fb,
                literata(FontStyle::Regular),
                setting_row_label(key),
                layout.content_x,
                label_y,
                false,
            );
            if visible_idx + 1 < end - start {
                hline(fb, layout.content_x, row_top + 118, layout.content_width());
            }
            Rect::new(
                layout.content_x as u16,
                (row_top + 48) as u16,
                layout.content_width() as u16,
                ROW_H as u16,
            )
        } else {
            draw_text(
                fb,
                literata(FontStyle::Regular),
                setting_row_label(key),
                layout.content_x,
                row_top + 40,
                false,
            );
            let ctrl_w = match key {
                SettingKey::RefreshPolicy => 436,
                SettingKey::FontWeight | SettingKey::Alignment => 272,
                _ => 344,
            };
            Rect::new(
                (layout.content_right - ctrl_w) as u16,
                (row_top + 6) as u16,
                ctrl_w as u16,
                ROW_H as u16,
            )
        };
        draw_setting_control(fb, shell, key, ctrl_rect, hit_map);
    }

    draw_pager(fb, layout, start, total_rows, visible_rows, true, hit_map);
    let (page, page_count) = app_core::viewport_page_info(start, total_rows, visible_rows);
    set_swipe(
        hit_map,
        SwipePolicy::list_paging(page > 1, page < page_count),
    );
}

const fn setting_row_label(key: SettingKey) -> &'static str {
    match key {
        SettingKey::FontFamily => "Typeface",
        SettingKey::FontSize => "Type size",
        SettingKey::FontWeight => "Type weight",
        SettingKey::LineSpacing => "Line spacing",
        SettingKey::Alignment => "Alignment",
        SettingKey::RefreshPolicy => "Refresh",
        SettingKey::Orientation => "Orientation",
        SettingKey::FrontButtons => "Front buttons",
        SettingKey::ImageMode => "Images",
        SettingKey::FrontlightBrightness => "Frontlight",
        SettingKey::FrontlightWarmth => "Warmth",
    }
}

fn draw_setting_control(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    key: SettingKey,
    rect: Rect,
    hit_map: &mut Option<&mut HitMap>,
) {
    match key {
        SettingKey::FontWeight => {
            let options = [
                (
                    "Regular",
                    SettingValue::FontWeight(FontWeight::Normal),
                    shell.font_weight == FontWeight::Normal,
                ),
                (
                    "Heavier",
                    SettingValue::FontWeight(FontWeight::Heavy),
                    shell.font_weight == FontWeight::Heavy,
                ),
            ];
            draw_segments(fb, rect, key, &options, hit_map);
        }
        SettingKey::Alignment => {
            let options = [
                (
                    "Justified",
                    SettingValue::Alignment(Alignment::Justified),
                    shell.alignment == Alignment::Justified,
                ),
                (
                    "Left",
                    SettingValue::Alignment(Alignment::Left),
                    shell.alignment == Alignment::Left,
                ),
            ];
            draw_segments(fb, rect, key, &options, hit_map);
        }
        SettingKey::RefreshPolicy => {
            let options = [
                (
                    "Fast only",
                    SettingValue::RefreshPolicy(RefreshPolicyAlias::FastOnly.into_core()),
                    shell.refresh_policy == UiRefreshPolicy::FastOnly,
                ),
                (
                    "Full on wake",
                    SettingValue::RefreshPolicy(RefreshPolicyAlias::FullOnWake.into_core()),
                    shell.refresh_policy == UiRefreshPolicy::FullOnWake,
                ),
                (
                    "Every ten",
                    SettingValue::RefreshPolicy(RefreshPolicyAlias::FullEveryTen.into_core()),
                    shell.refresh_policy == UiRefreshPolicy::FullEveryTen,
                ),
            ];
            draw_segments(fb, rect, key, &options, hit_map);
        }
        SettingKey::FontFamily => {
            let (prev, next) = family_neighbors(shell.font_family, shell.custom_font_available);
            let label = font_family_label(shell.font_family, shell.custom_font_name);
            draw_stepper(
                fb,
                rect,
                key,
                label,
                prev.map(SettingValue::FontFamily),
                next.map(SettingValue::FontFamily),
                hit_map,
            );
        }
        SettingKey::FontSize => {
            let (prev, next) = slice_neighbors(
                shell.font_size,
                &[FontSize::Small, FontSize::Medium, FontSize::Large],
            );
            draw_stepper(
                fb,
                rect,
                key,
                font_size_label(shell.font_size),
                prev.map(SettingValue::FontSize),
                next.map(SettingValue::FontSize),
                hit_map,
            );
        }
        SettingKey::LineSpacing => {
            let (prev, next) = slice_neighbors(
                shell.line_spacing,
                &[
                    LineSpacing::Compact,
                    LineSpacing::Normal,
                    LineSpacing::Relaxed,
                ],
            );
            draw_stepper(
                fb,
                rect,
                key,
                line_spacing_label(shell.line_spacing),
                prev.map(SettingValue::LineSpacing),
                next.map(SettingValue::LineSpacing),
                hit_map,
            );
        }
        SettingKey::Orientation => {
            let normalized = match shell.orientation {
                UiOrientation::PortraitButtonsLeft | UiOrientation::PortraitButtonsRight => {
                    DisplayOrientation::PortraitButtonsLeft
                }
                UiOrientation::LandscapeButtonsBottom => DisplayOrientation::LandscapeButtonsBottom,
                UiOrientation::LandscapeButtonsTop => DisplayOrientation::LandscapeButtonsTop,
            };
            let (prev, next) = slice_neighbors(
                normalized,
                &[
                    DisplayOrientation::PortraitButtonsLeft,
                    DisplayOrientation::LandscapeButtonsBottom,
                    DisplayOrientation::LandscapeButtonsTop,
                ],
            );
            draw_stepper(
                fb,
                rect,
                key,
                orientation_label(shell.orientation),
                prev.map(SettingValue::Orientation),
                next.map(SettingValue::Orientation),
                hit_map,
            );
        }
        SettingKey::ImageMode => {
            let current = match shell.image_mode {
                UiImageMode::Display => app_core::ImageMode::Display,
                UiImageMode::Placeholder => app_core::ImageMode::Placeholder,
                UiImageMode::Suppress => app_core::ImageMode::Suppress,
            };
            let (prev, next) = slice_neighbors(
                current,
                &[
                    app_core::ImageMode::Display,
                    app_core::ImageMode::Placeholder,
                    app_core::ImageMode::Suppress,
                ],
            );
            draw_stepper(
                fb,
                rect,
                key,
                image_mode_label(shell.image_mode),
                prev.map(SettingValue::ImageMode),
                next.map(SettingValue::ImageMode),
                hit_map,
            );
        }
        SettingKey::FrontlightBrightness => {
            let mut buf = [0u8; 8];
            let (prev, next) = u8_step_neighbors(shell.frontlight_brightness, &FRONTLIGHT_LEVELS);
            draw_stepper(
                fb,
                rect,
                key,
                frontlight_brightness_label(shell.frontlight_brightness, &mut buf),
                prev.map(SettingValue::FrontlightBrightness),
                next.map(SettingValue::FrontlightBrightness),
                hit_map,
            );
        }
        SettingKey::FrontlightWarmth => {
            let mut buf = [0u8; 8];
            let (prev, next) = u8_step_neighbors(shell.frontlight_warmth, &FRONTLIGHT_WARMTHS);
            draw_stepper(
                fb,
                rect,
                key,
                frontlight_warmth_label(shell.frontlight_warmth, &mut buf),
                prev.map(SettingValue::FrontlightWarmth),
                next.map(SettingValue::FrontlightWarmth),
                hit_map,
            );
        }
        SettingKey::FrontButtons => {}
    }
}

enum RefreshPolicyAlias {
    FastOnly,
    FullOnWake,
    FullEveryTen,
}

impl RefreshPolicyAlias {
    const fn into_core(self) -> app_core::RefreshPolicy {
        match self {
            Self::FastOnly => app_core::RefreshPolicy::FastOnly,
            Self::FullOnWake => app_core::RefreshPolicy::FullOnWake,
            Self::FullEveryTen => app_core::RefreshPolicy::FullEveryTen,
        }
    }
}

fn slice_neighbors<T: Copy + PartialEq>(current: T, choices: &[T]) -> (Option<T>, Option<T>) {
    let Some(idx) = choices.iter().position(|item| *item == current) else {
        return (None, None);
    };
    let prev = idx.checked_sub(1).and_then(|i| choices.get(i).copied());
    let next = choices.get(idx + 1).copied();
    (prev, next)
}

fn family_neighbors(
    current: FontFamily,
    custom_available: bool,
) -> (Option<FontFamily>, Option<FontFamily>) {
    if custom_available {
        slice_neighbors(
            current,
            &[
                FontFamily::Literata,
                FontFamily::Merriweather,
                FontFamily::Custom,
            ],
        )
    } else if current == FontFamily::Custom {
        (Some(FontFamily::Merriweather), None)
    } else {
        slice_neighbors(current, &[FontFamily::Literata, FontFamily::Merriweather])
    }
}

fn u8_step_neighbors(current: u8, steps: &[u8]) -> (Option<u8>, Option<u8>) {
    let prev = steps.iter().copied().rfind(|&step| step < current);
    let next = steps.iter().copied().find(|&step| step > current);
    (prev, next)
}

fn draw_segments(
    fb: &mut Framebuffer,
    rect: Rect,
    key: SettingKey,
    options: &[(&str, SettingValue, bool)],
    hit_map: &mut Option<&mut HitMap>,
) {
    let gap = 8u16;
    let n = options.len() as u16;
    let total_gap = gap * n.saturating_sub(1);
    let seg_w = (rect.w.saturating_sub(total_gap)) / n.max(1);
    let font = literata_small(FontStyle::Regular);
    for (idx, &(label, value, active)) in options.iter().enumerate() {
        let sx = rect.x + (seg_w + gap) * idx as u16;
        let w = if idx + 1 == options.len() {
            (rect.x + rect.w).saturating_sub(sx)
        } else {
            seg_w
        };
        let seg_rect = Rect::new(sx, rect.y, w, rect.h);
        draw_box_button(fb, seg_rect, font, label, active, false);
        if !active {
            push_target(
                hit_map,
                HitTarget::tap_only(seg_rect, UiAction::SetSetting { key, value }),
            );
        }
    }
}

fn draw_stepper(
    fb: &mut Framebuffer,
    rect: Rect,
    key: SettingKey,
    value_label: &str,
    prev: Option<SettingValue>,
    next: Option<SettingValue>,
    hit_map: &mut Option<&mut HitMap>,
) {
    let btn_w = 64u16;
    let gap = 8u16;
    let prev_rect = Rect::new(rect.x, rect.y, btn_w, rect.h);
    let next_rect = Rect::new(
        (rect.x + rect.w).saturating_sub(btn_w),
        rect.y,
        btn_w,
        rect.h,
    );
    let val_x = rect.x + btn_w + gap;
    let val_w = next_rect.x.saturating_sub(val_x + gap);

    let small = literata_small(FontStyle::Regular);
    draw_box_button(
        fb,
        prev_rect,
        small,
        if prev.is_some() {
            "\u{2190}"
        } else {
            "\u{2013}"
        },
        false,
        prev.is_none(),
    );
    if let Some(value) = prev {
        push_target(
            hit_map,
            HitTarget::tap_only(prev_rect, UiAction::SetSetting { key, value }),
        );
    }

    let val_font = literata(FontStyle::Italic);
    let shown = fit_text(val_font, value_label, val_w);
    let tw = measure_text(val_font, shown) as i16;
    let tx = val_x as i16 + (val_w as i16 - tw) / 2;
    draw_text(fb, val_font, shown, tx, rect.y as i16 + 36, false);

    draw_box_button(
        fb,
        next_rect,
        small,
        if next.is_some() {
            "\u{2192}"
        } else {
            "\u{2013}"
        },
        false,
        next.is_none(),
    );
    if let Some(value) = next {
        push_target(
            hit_map,
            HitTarget::tap_only(next_rect, UiAction::SetSetting { key, value }),
        );
    }
}

// ------------------------------------------------------------------
// 5. Wireless
// ------------------------------------------------------------------

fn render_wireless(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    let back_label = match shell.sync_status {
        UiSyncStatus::ForgetPending
        | UiSyncStatus::Starting
        | UiSyncStatus::Connecting
        | UiSyncStatus::Connected(_)
        | UiSyncStatus::PortalUp(_, _) => "cancel",
        UiSyncStatus::CredentialsSaved | UiSyncStatus::Serving(_) => "done",
        UiSyncStatus::NotConfigured | UiSyncStatus::Idle | UiSyncStatus::Error(_) => "home",
    };
    draw_header(
        fb,
        layout,
        "Wireless",
        shell.battery_percent,
        Some((back_label, UiAction::Back)),
        hit_map,
    );
    set_swipe(hit_map, SwipePolicy::NONE);

    let note_y = if layout.portrait { 260 } else { 188 };
    let hint_y = note_y + 38;
    let btn_y = if layout.portrait { 380 } else { 286 };
    let body = literata(FontStyle::Italic);
    let small_italic = literata_small(FontStyle::Italic);
    let btn_font = literata_small(FontStyle::Regular);

    match shell.sync_status {
        UiSyncStatus::NotConfigured => {
            draw_text_centered(
                fb,
                body,
                "no wi-fi network saved yet",
                layout.heading_cx,
                note_y,
            );
            draw_centered_wrapped(
                fb,
                small_italic,
                "set up opens a hotspot your phone can configure",
                layout,
                hint_y,
                26,
            );
            let rect = centered_button_rect(layout, btn_y, 200);
            draw_box_button(fb, rect, btn_font, "Set up", true, false);
            push_target(hit_map, HitTarget::tap_only(rect, UiAction::StartPortal));
        }
        UiSyncStatus::Idle => {
            let mut buf = [0u8; 48];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "network \u{201C}");
            push_str(&mut buf, &mut cursor, shell.wifi_ssid);
            push_str(&mut buf, &mut cursor, "\u{201D}");
            draw_text_centered(fb, body, text_in(&buf, cursor), layout.heading_cx, note_y);
            draw_centered_wrapped(
                fb,
                small_italic,
                "connect to add and manage books from your browser",
                layout,
                hint_y,
                26,
            );
            let (left, right) = paired_button_rects(layout, btn_y);
            draw_box_button(fb, left, btn_font, "Connect", true, false);
            draw_box_button(fb, right, btn_font, "Forget", false, false);
            push_target(hit_map, HitTarget::tap_only(left, UiAction::StartPortal));
            push_target(hit_map, HitTarget::tap_only(right, UiAction::ForgetWifi));
        }
        UiSyncStatus::ForgetPending => {
            let mut buf = [0u8; 48];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "forget \u{201C}");
            push_str(&mut buf, &mut cursor, shell.wifi_ssid);
            push_str(&mut buf, &mut cursor, "\u{201D}?");
            draw_text_centered(fb, body, text_in(&buf, cursor), layout.heading_cx, note_y);
            draw_centered_wrapped(
                fb,
                small_italic,
                "removes the saved wi-fi network \u{00b7} set up runs again next time",
                layout,
                hint_y,
                26,
            );
            let (left, right) = paired_button_rects(layout, btn_y);
            draw_box_button(fb, left, btn_font, "Confirm forget", true, false);
            draw_box_button(fb, right, btn_font, "Cancel", false, false);
            push_target(hit_map, HitTarget::tap_only(left, UiAction::ForgetWifi));
            push_target(hit_map, HitTarget::tap_only(right, UiAction::Back));
        }
        UiSyncStatus::Starting | UiSyncStatus::Connecting => {
            draw_centered_note(fb, layout, "joining wi-fi \u{2026}");
        }
        UiSyncStatus::Connected(ip) => {
            let mut buf = [0u8; 40];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "connected at ");
            push_ipv4(&mut buf, &mut cursor, ip);
            draw_centered_note(fb, layout, text_in(&buf, cursor));
        }
        UiSyncStatus::PortalUp(psk, ssid) => {
            let psk_text = psk.as_str();
            let mut temp = [0u8; crate::join_qr::BUFFER_LEN];
            let mut out = [0u8; crate::join_qr::BUFFER_LEN];
            let mut ssid_buf = [0u8; app_core::PortalSsid::LEN];
            let ssid_text = ssid.write_into(&mut ssid_buf);
            let qr_top = if layout.portrait { 156 } else { 104 };
            if let Some(qr) = crate::join_qr::encode(ssid_text, psk_text, &mut temp, &mut out) {
                draw_qr(fb, &qr, layout.heading_cx, qr_top, 5);
            }
            let cap_y = qr_top + 206;
            let mut buf = [0u8; 48];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "scan to join \u{201c}");
            push_str(&mut buf, &mut cursor, ssid_text);
            push_str(&mut buf, &mut cursor, "\u{201d}");
            let small_reg = literata_small(FontStyle::Regular);
            draw_text_centered(
                fb,
                small_reg,
                text_in(&buf, cursor),
                layout.heading_cx,
                cap_y,
            );

            let mut pbuf = [0u8; 32];
            let mut pcursor = 0;
            push_str(&mut pbuf, &mut pcursor, "password ");
            push_str(&mut pbuf, &mut pcursor, psk_text);
            draw_text_centered(
                fb,
                small_reg,
                text_in(&pbuf, pcursor),
                layout.heading_cx,
                cap_y + 32,
            );

            let full_hint =
                "then enter your wi-fi in the page that opens \u{00b7} http://192.168.4.1";
            if measure_text(small_italic, full_hint) as i16 <= layout.content_width() {
                draw_text_centered(fb, small_italic, full_hint, layout.heading_cx, cap_y + 64);
            } else {
                draw_text_centered(
                    fb,
                    small_italic,
                    "then enter your wi-fi in the page that opens",
                    layout.heading_cx,
                    cap_y + 64,
                );
                draw_text_centered(
                    fb,
                    small_italic,
                    "http://192.168.4.1",
                    layout.heading_cx,
                    cap_y + 90,
                );
            }
        }
        UiSyncStatus::Serving(ip) => {
            let mut buf = [0u8; 56];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "visit ");
            push_ipv4(&mut buf, &mut cursor, ip);
            push_str(&mut buf, &mut cursor, " to add and remove books");
            draw_text_centered(fb, body, text_in(&buf, cursor), layout.heading_cx, note_y);
            let rect = centered_button_rect(layout, btn_y, 200);
            draw_box_button(fb, rect, btn_font, "Done", true, false);
            push_target(hit_map, HitTarget::tap_only(rect, UiAction::Back));
        }
        UiSyncStatus::CredentialsSaved => {
            draw_text_centered(fb, body, "wi-fi saved", layout.heading_cx, note_y);
            draw_centered_wrapped(
                fb,
                small_italic,
                "tap done to restart, then connect from this screen",
                layout,
                hint_y,
                26,
            );
            let rect = centered_button_rect(layout, btn_y, 200);
            draw_box_button(fb, rect, btn_font, "Done", true, false);
            push_target(hit_map, HitTarget::tap_only(rect, UiAction::Back));
        }
        UiSyncStatus::Error(reason) => {
            let mut buf = [0u8; 64];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "could not connect \u{00B7} ");
            push_str(&mut buf, &mut cursor, reason);
            draw_text_centered(fb, body, text_in(&buf, cursor), layout.heading_cx, note_y);
            let rect = centered_button_rect(layout, btn_y, 200);
            draw_box_button(fb, rect, btn_font, "Retry", true, false);
            push_target(hit_map, HitTarget::tap_only(rect, UiAction::StartPortal));
        }
    }
}

fn centered_button_rect(layout: TouchLayout, y: i16, width: i16) -> Rect {
    let w = width.min(layout.content_width());
    Rect::new(
        (layout.heading_cx - w / 2) as u16,
        y as u16,
        w as u16,
        ROW_H as u16,
    )
}

fn paired_button_rects(layout: TouchLayout, y: i16) -> (Rect, Rect) {
    let gap = 20i16;
    let btn_w = ((layout.content_width() - gap) / 2).min(200);
    let total_w = btn_w * 2 + gap;
    let x0 = layout.heading_cx - total_w / 2;
    let x1 = x0 + btn_w + gap;
    (
        Rect::new(x0 as u16, y as u16, btn_w as u16, ROW_H as u16),
        Rect::new(x1 as u16, y as u16, btn_w as u16, ROW_H as u16),
    )
}

// ------------------------------------------------------------------
// 6. Transitional Reading Surface (until #405)
// ------------------------------------------------------------------

pub(crate) fn render_reading_nav_overlay(fb: &mut Framebuffer, orientation: UiOrientation) {
    let layout = TouchLayout::for_orientation(orientation);
    let top = layout.frame_height - READING_OVERLAY_H;
    let fw = layout.frame_width as u16;
    fill_rect(
        fb,
        Rect::new(0, top as u16, fw, READING_OVERLAY_H as u16),
        true,
    );
    hline(fb, 0, top, layout.frame_width);
    let small = literata_small(FontStyle::Regular);
    let items = ["home", "library", "contents", "close"];
    for (idx, label) in items.iter().enumerate() {
        let x0 = ((u32::from(fw) * idx as u32) / 4) as u16;
        let x1 = ((u32::from(fw) * (idx as u32 + 1)) / 4) as u16;
        if idx > 0 {
            fill_rect(
                fb,
                Rect::new(x0, (top + 12) as u16, 1, (READING_OVERLAY_H - 24) as u16),
                false,
            );
        }
        let w = ls_width(small, label, 2);
        let cx = x0 as i16 + ((x1 - x0) as i16) / 2;
        ls_caps(fb, small, label, cx - w / 2, top + 38, 2);
    }
}

pub(crate) fn populate_reading_hit_map(request: RenderRequest, hit_map: &mut HitMap) {
    let layout =
        TouchLayout::for_orientation(crate::app_render::ui_orientation(request.orientation));
    let fw = layout.frame_width as u16;
    let fh = layout.frame_height as u16;

    if request.reading_overlay.is_bezel_sheet() {
        hit_map.reset(
            request.orientation,
            AppView::Reading,
            TouchModal::ReadingSheet,
        );
        let top = (layout.frame_height - READING_OVERLAY_H) as u16;
        let actions = [
            UiAction::Home,
            UiAction::OpenView(AppView::Library),
            UiAction::OpenView(AppView::Chapters),
            UiAction::DismissReadingOverlay,
        ];
        for (idx, action) in actions.iter().enumerate() {
            let x0 = ((u32::from(fw) * idx as u32) / 4) as u16;
            let x1 = ((u32::from(fw) * (idx as u32 + 1)) / 4) as u16;
            hit_map.push(HitTarget::tap_only(
                Rect::new(x0, top, x1.saturating_sub(x0), READING_OVERLAY_H as u16),
                *action,
            ));
        }
        hit_map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
        hit_map.set_swipe(SwipePolicy::READING_TOUCH);
        return;
    }

    if !request.reading_overlay.is_none() {
        hit_map.reset(
            request.orientation,
            AppView::Reading,
            TouchModal::ReadingSheet,
        );
        hit_map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
        hit_map.set_swipe(SwipePolicy::NONE);
        return;
    }

    hit_map.reset(request.orientation, AppView::Reading, TouchModal::None);
    let split1 = fw / 3;
    let split2 = ((u32::from(fw) * 2) / 3) as u16;
    hit_map.push(HitTarget::tap_only(
        Rect::new(0, 0, split1, fh),
        UiAction::PagePrev,
    ));
    hit_map.push(HitTarget::tap_only(
        Rect::new(split1, 0, split2.saturating_sub(split1), fh),
        UiAction::OpenReadingOverlay(ReadingOverlay::BezelSheet),
    ));
    hit_map.push(HitTarget::tap_only(
        Rect::new(split2, 0, fw.saturating_sub(split2), fh),
        UiAction::PageNext,
    ));
    hit_map.set_swipe(SwipePolicy::READING_TOUCH);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UiBook, UiInputModel, UiLibraryRow};
    use app_core::touch::{HitResult, TouchPoint, MAX_HIT_TARGETS};
    use app_core::{LibraryAction, LibraryMenu, PortalPsk, PortalSsid};

    const ALL_ORIENTATIONS: [UiOrientation; 4] = [
        UiOrientation::LandscapeButtonsBottom,
        UiOrientation::LandscapeButtonsTop,
        UiOrientation::PortraitButtonsLeft,
        UiOrientation::PortraitButtonsRight,
    ];

    fn base_touch_shell<'a>(orientation: UiOrientation) -> UiShell<'a> {
        UiShell {
            view: UiView::Home,
            orientation,
            front_pages_left: false,
            refresh_policy: UiRefreshPolicy::FullOnWake,
            font_size: FontSize::Medium,
            line_spacing: LineSpacing::Normal,
            font_weight: FontWeight::Normal,
            font_family: FontFamily::Literata,
            alignment: Alignment::Justified,
            image_mode: UiImageMode::Display,
            custom_font_name: "",
            frontlight_available: false,
            frontlight_brightness: 0,
            frontlight_warmth: 0,
            selection: 0,
            chapter: 0,
            chapter_title: "",
            page: 0,
            page_count: 100,
            battery_percent: 88,
            active_book: UiBook {
                title: "A Very Long Victorian Naturalist Title Spanning Multiple Lines",
                author: "Charles Darwin",
                progress_permille: 420,
                cover: None,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &[],
            library_window_start: 0,
            library_folder: "",
            library_total: 0,
            chapters: &[],
            chapters_window_start: 0,
            chapters_total: 0,
            chapters_expanded: None,
            chapter_subsections: &[],
            sync_status: UiSyncStatus::NotConfigured,
            wifi_ssid: "HOME-WIFI",
            library_menu: LibraryMenu::None,
            library_move_pending: false,
            library_rescanning: false,
            library_rescan_percent: None,
            input_model: UiInputModel::TouchFirst,
            touch_return_origin: ReturnOrigin::Home,
            touch_home_continue: TouchHomeContinue::ResumeBook,
            custom_font_available: false,
            touch_library_in_folder: false,
            touch_viewport_start: 0,
        }
    }

    fn rects_overlap(a: Rect, b: Rect) -> bool {
        let ax1 = a.x.saturating_add(a.w);
        let ay1 = a.y.saturating_add(a.h);
        let bx1 = b.x.saturating_add(b.w);
        let by1 = b.y.saturating_add(b.h);
        a.x < bx1 && ax1 > b.x && a.y < by1 && ay1 > b.y
    }

    fn assert_map_invariants(map: &HitMap, label: &str) {
        assert!(!map.overflowed(), "{label}: hit map overflowed");
        assert!(
            map.len() <= MAX_HIT_TARGETS,
            "{label}: target count {} exceeded {MAX_HIT_TARGETS}",
            map.len()
        );
        let targets = map.targets();
        for (i, t) in targets.iter().enumerate() {
            assert!(
                t.bounds.x.saturating_add(t.bounds.w) <= map.frame_width
                    && t.bounds.y.saturating_add(t.bounds.h) <= map.frame_height,
                "{label}: target {i} {:?} out of bounds {}x{}",
                t.bounds,
                map.frame_width,
                map.frame_height
            );
            if t.tap.is_some() || t.long_press.is_some() {
                assert!(
                    t.bounds.w >= 56 && t.bounds.h >= 56,
                    "{label}: target {i} {:?} smaller than 56x56",
                    t.bounds
                );
                if t.bounds.y == 0 && t.tap == Some(UiAction::Back) {
                    assert!(
                        t.bounds.w >= 64 && t.bounds.h >= 56,
                        "{label}: header back target {i} {:?} smaller than 64x56",
                        t.bounds
                    );
                }
            }
            assert!(
                !matches!(t.tap, Some(UiAction::LegacyButton(_)))
                    && !matches!(t.long_press, Some(UiAction::LegacyButton(_))),
                "{label}: target {i} must not use LegacyButton: {t:?}"
            );
            for (j, other) in targets.iter().enumerate().skip(i + 1) {
                assert!(
                    !rects_overlap(t.bounds, other.bounds),
                    "{label}: targets {i} {:?} and {j} {:?} overlap",
                    t.bounds,
                    other.bounds
                );
            }
        }
        assert!(
            !matches!(map.swipe.left, Some(UiAction::LegacyButton(_)))
                && !matches!(map.swipe.right, Some(UiAction::LegacyButton(_)))
                && !matches!(map.swipe.up, Some(UiAction::LegacyButton(_)))
                && !matches!(map.swipe.down, Some(UiAction::LegacyButton(_))),
            "{label}: swipe policy must not use LegacyButton"
        );
    }

    fn frame_for(orientation: UiOrientation) -> FbFrame {
        match orientation {
            UiOrientation::LandscapeButtonsBottom => FbFrame::Landscape,
            UiOrientation::LandscapeButtonsTop => FbFrame::LandscapeFlipped,
            UiOrientation::PortraitButtonsLeft | UiOrientation::PortraitButtonsRight => {
                FbFrame::Portrait
            }
        }
    }

    #[test]
    fn all_screens_and_orientations_satisfy_geometry_and_target_invariants() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;

        let mut lib_rows = [UiLibraryRow {
            name: "Example Volume Book",
            is_folder: false,
            series: "Foundation",
            title_suffix: "Part Two",
            title_len: 40,
            volume: "01.0",
            file_name: "foundation_book_01.epub",
        }; 12];
        lib_rows[9].is_folder = true;
        lib_rows[9].name = "Science Fiction";
        lib_rows[9].volume = "";

        let mut toc_rows = [UiTocItem {
            title: "Chapter Title",
            level: 1,
            page: 12,
            has_subsections: true,
            expanded: false,
            is_subsection: false,
            chapter: 0,
        }; 12];
        for (i, item) in toc_rows.iter_mut().enumerate() {
            item.chapter = i as u16;
            item.page = (i as u32 + 1) * 5;
        }
        toc_rows[1].is_subsection = true;
        toc_rows[1].has_subsections = false;
        toc_rows[1].level = 2;
        toc_rows[0].expanded = true;

        let mut max_targets = 0usize;

        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));

            // 1. Home states
            for cont in [
                TouchHomeContinue::ResumeBook,
                TouchHomeContinue::RetryBook,
                TouchHomeContinue::OpenGuide,
                TouchHomeContinue::ChooseFromLibrary,
                TouchHomeContinue::Unavailable,
            ] {
                let mut shell = base_touch_shell(orientation);
                shell.view = UiView::Home;
                shell.touch_home_continue = cont;
                crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
                assert_map_invariants(&map, "Home");
                max_targets = max_targets.max(map.len());
                let expected_count = if cont == TouchHomeContinue::Unavailable {
                    3
                } else {
                    4
                };
                assert_eq!(map.len(), expected_count);
            }

            // A ready listing can temporarily have no resident rows.
            let mut missing = base_touch_shell(orientation);
            missing.view = UiView::Library;
            missing.library_status = UiLibraryStatus::Ready;
            missing.library_total = 12;
            crate::render::render_shell_with_hit_map(&mut fb, &missing, &mut map);
            assert_map_invariants(&map, "Library missing rows");
            assert_eq!(map.swipe, SwipePolicy::list_paging(false, true));
            assert!(
                map.targets()
                    .iter()
                    .any(|t| t.tap == Some(UiAction::ListPageNext))
            );
            assert!(
                !map.targets()
                    .iter()
                    .any(|t| matches!(t.tap, Some(UiAction::ListRow { .. })))
            );
            missing.library_move_pending = true;
            crate::render::render_shell_with_hit_map(&mut fb, &missing, &mut map);
            assert_eq!(map.swipe, SwipePolicy::NONE);
            assert_eq!(map.len(), 1);

            // 2. Library live, nested folder, partial last page, sheet, details, busy, rescan
            let mut lib = base_touch_shell(orientation);
            lib.view = UiView::Library;
            lib.library_entries = &lib_rows;
            lib.library_total = 12;
            lib.touch_viewport_start = 10;
            lib.library_window_start = 0;
            lib.touch_library_in_folder = true;
            lib.library_folder = "Long Nested Folder Name";
            crate::render::render_shell_with_hit_map(&mut fb, &lib, &mut map);
            assert_map_invariants(&map, "Library partial");
            max_targets = max_targets.max(map.len());
            // Page 2 has 2 rows (10, 11) + header Up + Prev = 4 targets, Next disabled.
            assert_eq!(map.len(), 4);
            assert!(map
                .targets()
                .iter()
                .all(|t| t.tap != Some(UiAction::ListPageNext)));

            lib.touch_viewport_start = 0;
            crate::render::render_shell_with_hit_map(&mut fb, &lib, &mut map);
            assert_map_invariants(&map, "Library page 1");
            max_targets = max_targets.max(map.len());
            // Folder row 9 must not have long_press.
            let folder_target = map.targets().iter().find(|t| {
                t.tap
                    == Some(UiAction::ListRow {
                        view: AppView::Library,
                        row: 9,
                        toggle_expand: false,
                    })
            });
            if TouchLayout::for_orientation(orientation).portrait {
                assert!(folder_target.is_some_and(|t| t.long_press.is_none()));
            }

            // Actions sheet isolation
            lib.library_menu = LibraryMenu::Sheet { row: 0 };
            crate::render::render_shell_with_hit_map(&mut fb, &lib, &mut map);
            assert_map_invariants(&map, "Library sheet");
            assert_eq!(map.modal, TouchModal::LibrarySheet);
            assert_eq!(map.outside_tap, Some(UiAction::DismissLibraryModal));
            assert!(map
                .targets()
                .iter()
                .all(|t| !matches!(t.tap, Some(UiAction::ListRow { .. }))));

            // Details isolation
            lib.library_menu = LibraryMenu::Details;
            crate::render::render_shell_with_hit_map(&mut fb, &lib, &mut map);
            assert_map_invariants(&map, "Library details");
            assert_eq!(map.modal, TouchModal::LibraryDetails);
            assert_eq!(map.len(), 1);

            // Busy isolation
            lib.library_menu = LibraryMenu::Busy {
                action: LibraryAction::ClearCache,
                index: 0,
                request_id: 1,
            };
            lib.touch_return_origin = ReturnOrigin::Reading;
            crate::render::render_shell_with_hit_map(&mut fb, &lib, &mut map);
            assert_map_invariants(&map, "Library busy");
            assert_eq!(map.modal, TouchModal::LibraryHeld);
            assert_eq!(map.len(), 1);
            assert_eq!(map.targets()[0].tap, Some(UiAction::Back));

            // 3. Contents with subsections
            let mut toc = base_touch_shell(orientation);
            toc.view = UiView::Chapters;
            toc.chapters = &toc_rows;
            toc.chapters_total = 12;
            toc.chapter = 1;
            toc.chapters_expanded = Some(0);
            crate::render::render_shell_with_hit_map(&mut fb, &toc, &mut map);
            assert_map_invariants(&map, "Contents");
            max_targets = max_targets.max(map.len());
            assert!(map.targets().iter().any(|t| {
                t.tap
                    == Some(UiAction::ListRow {
                        view: AppView::Chapters,
                        row: 0,
                        toggle_expand: true,
                    })
                    && t.bounds.w >= 56
                    && t.bounds.h >= 56
            }));

            // 4. Settings pages 1 & 2 with frontlight & custom font
            for (vp, fl, custom) in [(0, false, false), (0, true, true), (5, true, true)] {
                let mut set = base_touch_shell(orientation);
                set.view = UiView::Settings;
                set.touch_viewport_start = vp;
                set.frontlight_available = fl;
                set.custom_font_available = custom;
                set.custom_font_name = "Custom Sans";
                crate::render::render_shell_with_hit_map(&mut fb, &set, &mut map);
                assert_map_invariants(&map, "Settings");
                max_targets = max_targets.max(map.len());
            }

            // 5. Wireless all statuses
            let psk = PortalPsk::EMULATOR_DEMO;
            let ssid = PortalSsid::EMULATOR_DEMO;
            for status in [
                UiSyncStatus::NotConfigured,
                UiSyncStatus::Idle,
                UiSyncStatus::ForgetPending,
                UiSyncStatus::Starting,
                UiSyncStatus::Connecting,
                UiSyncStatus::Connected([192, 168, 1, 20]),
                UiSyncStatus::PortalUp(psk, ssid),
                UiSyncStatus::Serving([192, 168, 1, 20]),
                UiSyncStatus::CredentialsSaved,
                UiSyncStatus::Error("radio failed"),
            ] {
                let mut wifi = base_touch_shell(orientation);
                wifi.view = UiView::Wireless;
                wifi.sync_status = status;
                crate::render::render_shell_with_hit_map(&mut fb, &wifi, &mut map);
                assert_map_invariants(&map, "Wireless");
                max_targets = max_targets.max(map.len());
            }

            // 6. Transitional Reading (None and BezelSheet)
            let mut req_state =
                app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
            req_state.orientation = app_orientation(orientation);
            req_state.view = AppView::Reading;
            let req_none = req_state.render_request(app_core::RenderKind::Page);
            populate_reading_hit_map(req_none, &mut map);
            assert_map_invariants(&map, "Reading None");
            assert_eq!(map.len(), 3);
            assert_eq!(map.swipe, SwipePolicy::READING_TOUCH);

            req_state.reading_overlay = ReadingOverlay::BezelSheet;
            let req_sheet = req_state.render_request(app_core::RenderKind::Page);
            crate::app_render::render_reading_sheet_overlay_with_hit_map(
                &mut fb, req_sheet, &mut map,
            );
            assert_map_invariants(&map, "Reading BezelSheet");
            assert_eq!(map.modal, TouchModal::ReadingSheet);
            assert_eq!(map.len(), 4);
            assert_eq!(map.outside_tap, Some(UiAction::DismissReadingOverlay));
            assert_eq!(map.swipe, SwipePolicy::READING_TOUCH);
            // Tapping outside the bottom 64px strip dismisses without turning.
            assert_eq!(
                map.hit_test(TouchPoint::new(map.frame_width / 2, 100)),
                HitResult::Outside(UiAction::DismissReadingOverlay)
            );
        }

        assert!(max_targets <= MAX_HIT_TARGETS);
    }

    #[test]
    fn settings_button_labels_do_not_clip_and_rescan_redraw_matches_initial_frame() {
        let small = literata_small(FontStyle::Regular);
        let min_seg_w = 136u16; // portrait 480: (424 - 16) / 3 = 136 px
        for label in [
            "Fast only",
            "Full on wake",
            "Every ten",
            "Regular",
            "Heavier",
            "Justified",
            "Left",
            "Set up",
            "Connect",
            "Forget",
            "Confirm forget",
            "Cancel",
            "Done",
            "Retry",
        ] {
            let w = measure_text(small, label);
            assert!(
                w <= min_seg_w.saturating_sub(12),
                "label {label:?} width {w} exceeds segment room {}",
                min_seg_w - 12
            );
        }

        // Verify TouchFirst rescan progress redraw matches full render at 50% and hit map matches.
        for orientation in ALL_ORIENTATIONS {
            let mut state =
                app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
            state.orientation = app_orientation(orientation);
            state.view = AppView::Library;
            state.library_count = 3;
            state.library_books = 3;
            state.library_browse = app_core::LibraryBrowse::Choosing {
                index: 0,
                request_id: 9,
                browse_epoch: 1,
                rescanning: true,
            };

            let rows = [crate::UiLibraryRow {
                name: "Book",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
            }; 3];
            let model = crate::app_render::UiRenderModel {
                active_book: UiBook {
                    title: "Book",
                    author: "",
                    progress_permille: 0,
                    cover: None,
                },
                library_status: UiLibraryStatus::Ready,
                library_entries: &rows,
                library_folder: "",
                library_window_start: 0,
                chapters: &[],
                chapters_window_start: 0,
                chapters_total: 0,
                chapter_subsections: &[],
                chapter_title: "",
                custom_font_name: "",
            };

            let mut full = Framebuffer::new();
            let mut full_req = state.render_request(app_core::RenderKind::Page);
            full_req.footer_percent = Some(50);
            let mut full_map = HitMap::EMPTY;
            crate::app_render::render_request_with_hit_map(
                &mut full,
                full_req,
                &model,
                &mut full_map,
            );

            let mut redrawn = Framebuffer::new();
            let mut start_req = state.render_request(app_core::RenderKind::Page);
            start_req.footer_percent = None;
            let mut plate_map = HitMap::EMPTY;
            crate::app_render::render_request_with_hit_map(
                &mut redrawn,
                start_req,
                &model,
                &mut plate_map,
            );
            crate::app_render::render_library_rescan_progress(&mut redrawn, full_req);
            crate::app_render::rescan_plate_hit_map(full_req, &mut plate_map);

            assert_eq!(
                full.bytes(),
                redrawn.bytes(),
                "rescan progress pixel mismatch for {orientation:?}"
            );
            assert_eq!(
                full_map, plate_map,
                "rescan plate hit map mismatch for {orientation:?}"
            );

            // Empty window while library_total > 0 shows the loading note and still keeps the
            // rescan plate identical between full render and progressive footer redraw.
            let empty_window = crate::app_render::UiRenderModel {
                library_entries: &[],
                ..model
            };
            let mut full_loading = Framebuffer::new();
            let mut full_loading_map = HitMap::EMPTY;
            crate::app_render::render_request_with_hit_map(
                &mut full_loading,
                full_req,
                &empty_window,
                &mut full_loading_map,
            );
            let mut redrawn_loading = Framebuffer::new();
            let mut plate_loading_map = HitMap::EMPTY;
            crate::app_render::render_request_with_hit_map(
                &mut redrawn_loading,
                start_req,
                &empty_window,
                &mut plate_loading_map,
            );
            crate::app_render::render_library_rescan_progress(&mut redrawn_loading, full_req);
            crate::app_render::rescan_plate_hit_map(full_req, &mut plate_loading_map);
            assert_eq!(
                full_loading.bytes(),
                redrawn_loading.bytes(),
                "rescan loading fallback pixel mismatch for {orientation:?}"
            );
            assert_eq!(
                full_loading_map, plate_loading_map,
                "rescan loading fallback hit map mismatch for {orientation:?}"
            );
        }
    }

    #[test]
    fn held_multi_page_library_hides_pager_arrows_while_keeping_page_number() {
        let mut fb_held_multi = Framebuffer::new();
        let mut fb_held_single = Framebuffer::new();
        let mut fb_live_multi = Framebuffer::new();
        for fb in [&mut fb_held_multi, &mut fb_held_single, &mut fb_live_multi] {
            fb.set_frame(FbFrame::Portrait);
        }
        let mut map = HitMap::EMPTY;

        let rows = [crate::UiLibraryRow {
            name: "Book",
            is_folder: false,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "",
        }; 12];

        let mut live = base_touch_shell(UiOrientation::PortraitButtonsLeft);
        live.view = UiView::Library;
        live.library_entries = &rows;
        live.library_total = 12;
        live.library_window_start = 0;

        crate::render::render_shell_with_hit_map(&mut fb_live_multi, &live, &mut map);
        assert!(map
            .targets()
            .iter()
            .any(|t| t.tap == Some(UiAction::ListPageNext)));

        let mut held = live;
        held.library_move_pending = true;
        crate::render::render_shell_with_hit_map(&mut fb_held_multi, &held, &mut map);
        assert!(map
            .targets()
            .iter()
            .all(|t| !matches!(t.tap, Some(UiAction::ListPagePrev | UiAction::ListPageNext))));

        let mut held_single = held;
        held_single.library_entries = &rows[..5];
        held_single.library_total = 5;
        crate::render::render_shell_with_hit_map(&mut fb_held_single, &held_single, &mut map);

        let layout = TouchLayout::for_orientation(UiOrientation::PortraitButtonsLeft);
        let arrow_x0 = (layout.frame_width as usize).saturating_sub(layout.pager_width() as usize);
        let arrow_y0 = layout.footer_top as usize + 1;
        let live_has_ink = (arrow_y0..layout.frame_height as usize)
            .any(|y| (arrow_x0..layout.frame_width as usize).any(|x| !fb_live_multi.pixel(x, y)));
        let held_has_ink = (arrow_y0..layout.frame_height as usize)
            .any(|y| (arrow_x0..layout.frame_width as usize).any(|x| !fb_held_multi.pixel(x, y)));
        let single_has_ink = (arrow_y0..layout.frame_height as usize)
            .any(|y| (arrow_x0..layout.frame_width as usize).any(|x| !fb_held_single.pixel(x, y)));
        assert!(live_has_ink, "Live multi-page Library draws Next arrow");
        assert!(
            !held_has_ink && !single_has_ink,
            "Held multi-page Library hides Next arrow"
        );
        let counter_differs = (arrow_y0..layout.frame_height as usize).any(|y| {
            (layout.pager_width() as usize..arrow_x0)
                .any(|x| fb_held_multi.pixel(x, y) != fb_held_single.pixel(x, y))
        });
        assert!(
            counter_differs,
            "Held multi-page Library keeps page number (1 of 2 vs 1 of 1)"
        );
    }
}
