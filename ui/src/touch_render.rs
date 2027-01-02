//! Full-measure Imprint `TouchFirst` shell renderer and semantic hit-map producer.
//!
//! Geometry is derived purely from logical framebuffer dimensions (`fb.frame_width()`,
//! `fb.frame_height()`) so both orientations and both panel geometries (X4 and X3)
//! share one proportional layout without bezel-rail or button-side assumptions.

use crate::app_render::ReadingHubModel;
use crate::render::{
    app_orientation, app_view, book_progress_permille, display_volume, draw_chapter_colophon,
    draw_end_truncated, draw_library_book_in_measure, draw_qr, draw_text_centered,
    draw_text_truncated, fit_text, fmt_numbered_chapter, font_family_label,
    frontlight_brightness_label, frontlight_warmth_label, hline, joined_title, library_action_row,
    ls_caps, ls_width, progress_rule, push_ipv4, push_str, push_usize, text_in, wrap_file_name,
    wrap_title_lines, DETAILS_LABEL_WIDTH, FOLDER_MARK_WIDTH, JOINED_TITLE_BYTES, OMISSION,
    RESCAN_NOTE, RESCAN_NOTE_PAD, RESCAN_RULE_WIDTH, TITLE_LEADING,
};
use crate::{
    UiImageMode, UiLibraryStatus, UiOrientation, UiRefreshPolicy, UiShell, UiSyncStatus, UiTocItem,
    UiView,
};
use app_core::touch::{HitMap, HitTarget, SwipePolicy, TouchModal, UiAction};
use app_core::{
    AppView, AutoWarmth, AutoWarmthField, ClockField, ClockFormat, DisplayOrientation,
    ReadingOverlay, RenderRequest, ReturnOrigin, SettingKey, SettingValue, SettingsScreen,
    TouchHomeContinue, FRONTLIGHT_LEVELS, FRONTLIGHT_WARMTHS, LIBRARY_ACTIONS,
};
use display::fb::{FbFrame, Framebuffer};
use display::font::{
    draw_text, literata, literata_display, literata_sized, literata_small, measure_text, Alignment,
    BitmapFont, FontFamily, FontSize, FontStyle, FontWeight, LineSpacing, Margins,
};
use display::render::fill_rect;
use display::Rect;

/// The margin bar beside the Library row of the book that is open.
const OPEN_BOOK_BAR_W: i16 = 4;
const OPEN_BOOK_BAR_GAP: i16 = 10;
const HEADER_H: i16 = 56;
const FOOTER_H: i16 = 56;
const ROW_H: i16 = 56;
const DOCK_H: i16 = 64;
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

    const fn return_rect(self) -> Rect {
        let side = self.pager_width();
        Rect::new(
            side,
            self.footer_top as u16,
            self.frame_width as u16 - 2 * side,
            FOOTER_H as u16,
        )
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

fn draw_heading(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    title: &str,
    battery_percent: u8,
    left_guard: i16,
) {
    let small = literata_small(FontStyle::Regular);
    let baseline = 35;
    draw_battery(fb, layout, battery_percent, baseline);
    let left_guard = left_guard.max(BATTERY_RESERVE_W);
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

fn draw_ls_caps_fitted(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    x: i16,
    baseline: i16,
    max_w: i16,
    spacing: i16,
) {
    if max_w <= 0 || text.is_empty() {
        return;
    }
    if ls_width(font, text, spacing) <= max_w {
        ls_caps(fb, font, text, x, baseline, spacing);
        return;
    }
    let ellipsis = "...";
    let ellipsis_w = ls_width(font, ellipsis, spacing);
    let mut end = text.len();
    while end > 0 {
        if text.is_char_boundary(end) {
            let prefix = &text[..end];
            let prefix_w = ls_width(font, prefix, spacing);
            let total_w = prefix_w + spacing + ellipsis_w;
            if total_w <= max_w {
                ls_caps(fb, font, prefix, x, baseline, spacing);
                ls_caps(
                    fb,
                    font,
                    ellipsis,
                    x + prefix_w + spacing,
                    baseline,
                    spacing,
                );
                return;
            }
        }
        end -= 1;
    }
    if ellipsis_w <= max_w {
        ls_caps(fb, font, ellipsis, x, baseline, spacing);
    }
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

/// The heading band and the footer every shell screen shares. The way back
/// is always the center of the footer, whatever the screen calls it.
fn draw_list_navigation(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    title: &str,
    battery_percent: u8,
    (return_label, return_action): (&str, UiAction),
    pages: Option<(u16, u16)>,
    hit_map: &mut Option<&mut HitMap>,
) {
    let multi_page = pages.is_some_and(|(_, count)| count > 1);
    let mut left_guard = 0;
    if let Some((page, count)) = pages.filter(|&(_, count)| count > 1) {
        let mut buf = [0u8; 32];
        let mut cursor = 0;
        push_usize(&mut buf, &mut cursor, usize::from(page));
        push_str(&mut buf, &mut cursor, " of ");
        push_usize(&mut buf, &mut cursor, usize::from(count));
        let small = literata_small(FontStyle::Regular);
        left_guard = draw_text(
            fb,
            small,
            text_in(&buf, cursor),
            layout.edge_inset(),
            35,
            false,
        ) + 16;
    }
    draw_heading(fb, layout, title, battery_percent, left_guard);

    let rect = layout.return_rect();
    hline(
        fb,
        layout.content_x,
        layout.footer_top,
        layout.content_width(),
    );
    if multi_page {
        for x in [rect.x, rect.x + rect.w - 1] {
            fill_rect(fb, Rect::new(x, rect.y + 10, 1, rect.h - 20), false);
        }
    }
    draw_centered_small_caps_control(fb, rect, "", return_label, "", true);
    push_target(hit_map, HitTarget::tap_only(rect, return_action));
}

fn draw_pager(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    (page, page_count): (u16, u16),
    hit_map: &mut Option<&mut HitMap>,
) {
    set_swipe(
        hit_map,
        SwipePolicy::list_paging(page > 1, page < page_count),
    );
    let center = layout.return_rect();
    if page > 1 {
        let prev = Rect::new(0, center.y, layout.pager_width(), center.h);
        draw_centered_small_caps_control(fb, prev, "\u{2190} ", "prev", "", true);
        push_target(hit_map, HitTarget::tap_only(prev, UiAction::ListPagePrev));
    }
    if page < page_count {
        let next = Rect::new(
            center.x + center.w,
            center.y,
            layout.pager_width(),
            center.h,
        );
        draw_centered_small_caps_control(fb, next, "", "next", " \u{2192}", true);
        push_target(hit_map, HitTarget::tap_only(next, UiAction::ListPageNext));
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
    let offset = if layout.portrait { 22 } else { 10 };
    draw_text_centered(
        fb,
        literata_small(FontStyle::Italic),
        text,
        layout.heading_cx,
        layout.footer_top - offset,
    );
}

fn draw_box_frame(fb: &mut Framebuffer, rect: Rect, filled: bool, disabled: bool) {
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
    draw_box_frame(fb, rect, filled, disabled);
    let shown = fit_text(font, label, rect.w.saturating_sub(12));
    let text_w = measure_text(font, shown) as i16;
    let tx = x + (w - text_w) / 2;
    let ty = y + (h + font.baseline as i16) / 2 - 2;
    draw_text(fb, font, shown, tx, ty, filled);
}

// ------------------------------------------------------------------
// 1. Home
// ------------------------------------------------------------------

fn format_home_progress(page: u32, page_count: u32, permille: u16, out: &mut [u8; 40]) -> &str {
    let mut c = 0;
    if page_count > 0 {
        let cur = page.saturating_add(1).min(page_count);
        push_str(out, &mut c, "Page ");
        push_usize(out, &mut c, cur as usize);
        push_str(out, &mut c, " of ");
        push_usize(out, &mut c, page_count as usize);
        let pct = (u32::from(permille.min(1000)) + 5) / 10;
        push_str(out, &mut c, " \u{00b7} ");
        push_usize(out, &mut c, pct as usize);
        push_str(out, &mut c, "%");
    } else if permille > 0 {
        let pct = (u32::from(permille.min(1000)) + 5) / 10;
        push_usize(out, &mut c, pct as usize);
        push_str(out, &mut c, "% read");
    }
    text_in(out, c)
}

/// The top of Home's body, under the eyebrow line.
const HOME_BODY_TOP: i16 = 64;
/// Top of the cover slot in portrait touch Home (below the eyebrow/battery line).
const TOUCH_COVER_PORTRAIT_TOP: i16 = 52;
/// Top of the cover slot in landscape touch Home (tight below the eyebrow line).
const TOUCH_COVER_LANDSCAPE_TOP: i16 = 52;
const HOME_ACTION_H: i16 = 60;

/// Bottom edge of the portrait touch Home cover slot (above the progress rule).
const fn touch_cover_portrait_bottom(frame_height: i16) -> i16 {
    let dock_top = frame_height - DOCK_H;
    let action_btn_y = dock_top - 20 - HOME_ACTION_H;
    let rule_y = action_btn_y - 54;
    rule_y - 22
}

/// Where the touch Home draws a cover of `size`: centered in the portrait
/// slot above the progress rule, or left-aligned and vertically centered in
/// the landscape body.
pub(crate) fn home_cover_rect(layout: TouchLayout, (width, height): (u16, u16)) -> Rect {
    if layout.portrait {
        let slot_bottom = touch_cover_portrait_bottom(layout.frame_height);
        let slot_h = (slot_bottom - TOUCH_COVER_PORTRAIT_TOP).max(0) as u16;
        let x = (layout.frame_width as u16).saturating_sub(width) / 2;
        let y = TOUCH_COVER_PORTRAIT_TOP as u16 + slot_h.saturating_sub(height) / 2;
        return Rect::new(x, y, width, height);
    }
    let dock_top = layout.frame_height - DOCK_H;
    let body = dock_top - TOUCH_COVER_LANDSCAPE_TOP;
    let y = (TOUCH_COVER_LANDSCAPE_TOP + (body - height as i16) / 2).max(0) as u16;
    Rect::new(layout.content_x as u16, y, width, height)
}

/// Whether Home's title block is the book's, which is when its cover shows.
pub(crate) const fn home_shows_book(home: TouchHomeContinue) -> bool {
    matches!(
        home,
        TouchHomeContinue::ResumeBook | TouchHomeContinue::RetryBook
    )
}

/// Landscape Home for a book with a cover: large cover at the left and the
/// progress rule, chapter/page line, and Continue bar vertically centered
/// beside it (no duplicated title or author).
fn render_home_landscape_cover(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    cover: Rect,
    hit_map: &mut Option<&mut HitMap>,
) {
    let small = literata_small(FontStyle::Regular);
    let (_, box_h) = proto::image::cover::CoverSlot::LandscapeHome.box_size();
    let slot_top = home_cover_rect(layout, (1, box_h)).y as i16;
    crate::render::cover_frame(fb, cover);

    let x = (cover.x + cover.w) as i16 + crate::render::COVER_GUTTER;
    let w = (layout.content_right - x).max(80);
    let dock_top = layout.frame_height - DOCK_H;
    let block_h = 122;
    let block_y = (TOUCH_COVER_LANDSCAPE_TOP + dock_top - block_h) / 2;
    let permille = book_progress_permille(
        shell.page,
        shell.page_count,
        shell.active_book.progress_permille,
    );
    progress_rule(fb, x, block_y, w, permille);
    let mut prog_buf = [0u8; 40];
    let prog_label = format_home_progress(shell.page, shell.page_count, permille, &mut prog_buf);
    let prog_w = if prog_label.is_empty() {
        0
    } else {
        let label_w = measure_text(small, prog_label) as i16;
        draw_text(fb, small, prog_label, x + w - label_w, block_y + 34, false);
        label_w + 16
    };
    draw_chapter_colophon(
        fb,
        shell.chapters,
        shell.chapter,
        shell.chapter_title,
        x,
        block_y + 34,
        (w - prog_w).max(40),
    );
    let btn_label = match shell.touch_home_continue {
        TouchHomeContinue::RetryBook => "RETRY \u{2192}",
        _ => "CONTINUE \u{2192}",
    };
    draw_box_button(
        fb,
        Rect::new(
            x as u16,
            (block_y + 62) as u16,
            w as u16,
            HOME_ACTION_H as u16,
        ),
        small,
        btn_label,
        true,
        false,
    );
    // The cover and the Continue column are one target.
    push_target(
        hit_map,
        HitTarget::tap_only(
            Rect::new(
                layout.content_x as u16,
                slot_top as u16,
                layout.content_width() as u16,
                box_h,
            ),
            UiAction::OpenView(AppView::Reading),
        ),
    );
}

fn render_home(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    let small = literata_small(FontStyle::Regular);
    let eyebrow = match shell.touch_home_continue {
        TouchHomeContinue::ResumeBook | TouchHomeContinue::RetryBook => "now reading",
        TouchHomeContinue::OpenGuide => "getting started",
        TouchHomeContinue::ChooseFromLibrary => "library",
        TouchHomeContinue::Unavailable => "book unavailable",
    };
    ls_caps(fb, small, eyebrow, layout.content_x, 35, 2);
    draw_battery(fb, layout, shell.battery_percent, 35);

    let dock_top = layout.frame_height - DOCK_H;
    hline(fb, layout.content_x, dock_top, layout.content_width());

    let dock_items = [
        ("library", AppView::Library),
        ("wireless", AppView::Wireless),
        ("settings", AppView::Settings),
    ];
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
    let max_lines = 3;
    let body_top = HOME_BODY_TOP;
    let action_btn_h: i16 = HOME_ACTION_H;
    // The caller draws the cover's pixels inside the frame drawn here.
    let cover = shell
        .active_book
        .cover
        .filter(|_| home_shows_book(shell.touch_home_continue))
        .map(|size| home_cover_rect(layout, size));

    if layout.portrait {
        let title_y = layout.frame_height * 3 / 8;
        let mut block_top = (title_y - 48).max(56) as u16;
        let action_btn_y = dock_top - 28 - action_btn_h;
        let action_btn_w = layout.content_width().max(56) as u16;

        match shell.touch_home_continue {
            TouchHomeContinue::ResumeBook
            | TouchHomeContinue::RetryBook
            | TouchHomeContinue::OpenGuide => {
                // With a cover the title and author are not drawn, and the rule,
                // the chapter line and the bar stand at the foot of the body.
                let (action_btn_y, rule_y, meta_y) = if let Some(rect) = cover {
                    crate::render::cover_frame(fb, rect);
                    block_top = rect.y.min(TOUCH_COVER_PORTRAIT_TOP as u16);
                    let bar_y = dock_top - 20 - action_btn_h;
                    (bar_y, bar_y - 54, bar_y - 22)
                } else {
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
                        draw_ls_caps_fitted(
                            fb,
                            small,
                            shell.active_book.author,
                            layout.content_x,
                            title_y + 42,
                            layout.content_width(),
                            3,
                        );
                    }
                    (action_btn_y, title_y + 90, title_y + 124)
                };
                let permille = book_progress_permille(
                    shell.page,
                    shell.page_count,
                    shell.active_book.progress_permille,
                );
                progress_rule(
                    fb,
                    layout.content_x,
                    rule_y,
                    layout.content_width(),
                    permille,
                );
                let mut prog_buf = [0u8; 40];
                let prog_label =
                    format_home_progress(shell.page, shell.page_count, permille, &mut prog_buf);
                let prog_w = if prog_label.is_empty() {
                    0
                } else {
                    let w = measure_text(small, prog_label) as i16;
                    draw_text(
                        fb,
                        small,
                        prog_label,
                        layout.content_right - w,
                        meta_y,
                        false,
                    );
                    w + 16
                };
                draw_chapter_colophon(
                    fb,
                    shell.chapters,
                    shell.chapter,
                    shell.chapter_title,
                    layout.content_x,
                    meta_y,
                    (layout.content_width() - prog_w).max(40),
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
                    true,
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
                block_top = (title_y - i16::from(title_font.baseline)).max(56) as u16;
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
                    true,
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
    } else if let Some(rect) = cover {
        render_home_landscape_cover(fb, shell, layout, rect, hit_map);
    } else {
        // Balanced two-column spread across landscape measure.
        let left_w = (i32::from(layout.content_width()) * 58 / 100) as i16;
        let div_x = layout.content_x + left_w + 24;
        let right_x = div_x + 24;
        let right_w = (layout.content_right - right_x).max(80);
        let mid_y = (body_top + dock_top) / 2;
        let title_y = mid_y - 16;
        let cta_y = mid_y - 12;

        fill_rect(
            fb,
            Rect::new(
                div_x as u16,
                (body_top + 24) as u16,
                1,
                (dock_top - body_top - 48).max(0) as u16,
            ),
            false,
        );

        let mut block_top = (title_y - 48).max(body_top) as u16;
        match shell.touch_home_continue {
            TouchHomeContinue::ResumeBook
            | TouchHomeContinue::RetryBook
            | TouchHomeContinue::OpenGuide => {
                let (lines, count, overflow) = wrap_title_lines(
                    title_font,
                    shell.active_book.title,
                    left_w as u16,
                    max_lines,
                );
                let top_line_y = title_y - TITLE_LEADING * (count - 1) as i16;
                block_top = (top_line_y - i16::from(title_font.baseline)).max(body_top) as u16;
                for (index, line) in lines[..count].iter().enumerate() {
                    let y = title_y - TITLE_LEADING * (count - 1 - index) as i16;
                    let end = draw_text(fb, title_font, line, layout.content_x, y, false);
                    if overflow && index == count - 1 {
                        draw_text(fb, title_font, "...", end, y, false);
                    }
                }
                if !shell.active_book.author.is_empty() {
                    draw_ls_caps_fitted(
                        fb,
                        small,
                        shell.active_book.author,
                        layout.content_x,
                        title_y + 38,
                        left_w,
                        3,
                    );
                }
                let permille = book_progress_permille(
                    shell.page,
                    shell.page_count,
                    shell.active_book.progress_permille,
                );
                progress_rule(fb, layout.content_x, title_y + 78, left_w, permille);
                draw_chapter_colophon(
                    fb,
                    shell.chapters,
                    shell.chapter,
                    shell.chapter_title,
                    layout.content_x,
                    title_y + 108,
                    left_w,
                );

                let mut prog_buf = [0u8; 40];
                let prog_label =
                    format_home_progress(shell.page, shell.page_count, permille, &mut prog_buf);
                if !prog_label.is_empty() {
                    let shown = fit_text(small, prog_label, right_w as u16);
                    let tw = measure_text(small, shown) as i16;
                    draw_text(
                        fb,
                        small,
                        shown,
                        right_x + (right_w - tw) / 2,
                        cta_y - 22,
                        false,
                    );
                }
                let btn_label = match shell.touch_home_continue {
                    TouchHomeContinue::RetryBook => "RETRY \u{2192}",
                    TouchHomeContinue::ResumeBook => "CONTINUE \u{2192}",
                    _ => "OPEN GUIDE \u{2192}",
                };
                draw_box_button(
                    fb,
                    Rect::new(
                        right_x as u16,
                        cta_y as u16,
                        right_w as u16,
                        action_btn_h as u16,
                    ),
                    small,
                    btn_label,
                    true,
                    false,
                );
                let top = block_top.min(cta_y as u16);
                let bottom = ((title_y + 118).max(cta_y + action_btn_h)).min(dock_top - 12) as u16;
                push_target(
                    hit_map,
                    HitTarget::tap_only(
                        Rect::new(
                            layout.content_x as u16,
                            top,
                            layout.content_width() as u16,
                            bottom.saturating_sub(top).max(56),
                        ),
                        UiAction::OpenView(AppView::Reading),
                    ),
                );
            }
            TouchHomeContinue::ChooseFromLibrary => {
                let (lines, count, _) =
                    wrap_title_lines(title_font, "Choose a book", left_w as u16, 1);
                block_top = (title_y - i16::from(title_font.baseline)).max(body_top) as u16;
                if count > 0 {
                    draw_text(fb, title_font, lines[0], layout.content_x, title_y, false);
                }
                let (note_lines, note_count, _) = wrap_title_lines(
                    literata(FontStyle::Italic),
                    "library changed \u{2014} select a book to read",
                    left_w as u16,
                    2,
                );
                for (idx, line) in note_lines.iter().take(note_count).enumerate() {
                    draw_text(
                        fb,
                        literata(FontStyle::Italic),
                        line,
                        layout.content_x,
                        title_y + 46 + (idx as i16) * 26,
                        false,
                    );
                }
                draw_box_button(
                    fb,
                    Rect::new(
                        right_x as u16,
                        cta_y as u16,
                        right_w as u16,
                        action_btn_h as u16,
                    ),
                    small,
                    "OPEN LIBRARY \u{2192}",
                    true,
                    false,
                );
                let top = block_top.min(cta_y as u16);
                let bottom = (cta_y + action_btn_h).min(dock_top - 12) as u16;
                push_target(
                    hit_map,
                    HitTarget::tap_only(
                        Rect::new(
                            layout.content_x as u16,
                            top,
                            layout.content_width() as u16,
                            bottom.saturating_sub(top).max(56),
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
                let (note_lines, note_count, _) = wrap_title_lines(
                    literata(FontStyle::Italic),
                    "select another book from your library",
                    left_w as u16,
                    2,
                );
                for (idx, line) in note_lines.iter().take(note_count).enumerate() {
                    draw_text(
                        fb,
                        literata(FontStyle::Italic),
                        line,
                        layout.content_x,
                        title_y + 46 + (idx as i16) * 26,
                        false,
                    );
                }
            }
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

fn return_label(origin: ReturnOrigin) -> &'static str {
    match origin {
        ReturnOrigin::Reading => "to book",
        ReturnOrigin::Home => "home",
    }
}

fn library_back_label(shell: &UiShell<'_>, mode: LibraryTouchMode) -> &'static str {
    match mode {
        LibraryTouchMode::Details => "close",
        LibraryTouchMode::HeldMove | LibraryTouchMode::Sheet => "cancel",
        LibraryTouchMode::Live
            if shell.touch_library_in_folder || !shell.library_folder.is_empty() =>
        {
            "up"
        }
        LibraryTouchMode::Live | LibraryTouchMode::HeldBusy => return_label(shell.return_origin),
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
    let total = usize::from(shell.library_total);
    let visible_rows = app_core::touch_library_visible_rows(layout.portrait);
    let start =
        app_core::clamp_page_start(usize::from(shell.touch_viewport_start), total, visible_rows);
    let pages = (shell.library_status == UiLibraryStatus::Ready && total > 0)
        .then(|| app_core::viewport_page_info(start, total, visible_rows));
    let mut no_hit_map = None;
    let nav_sink = if mode == LibraryTouchMode::Sheet {
        &mut no_hit_map
    } else {
        &mut *hit_map
    };
    draw_list_navigation(
        fb,
        layout,
        title,
        shell.battery_percent,
        (library_back_label(shell, mode), UiAction::Back),
        pages,
        nav_sink,
    );
    if mode == LibraryTouchMode::Live {
        if let Some(pages) = pages {
            draw_pager(fb, layout, pages, hit_map);
        }
    }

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
        return;
    }

    let window_start = usize::from(shell.library_window_start);
    let body = literata(FontStyle::Regular);
    let row_y0 = if layout.portrait { 64i16 } else { 58i16 };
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
            // The open book is set in bold with a bar in the margin, so the
            // mark is a shape as well as a weight.
            let font = if entry.open {
                fill_rect(
                    fb,
                    Rect::new(
                        (layout.content_x - OPEN_BOOK_BAR_GAP - OPEN_BOOK_BAR_W).max(0) as u16,
                        (row_top + 14) as u16,
                        OPEN_BOOK_BAR_W as u16,
                        (ROW_H - 28) as u16,
                    ),
                    false,
                );
                literata(FontStyle::Bold)
            } else {
                body
            };
            draw_library_book_in_measure(
                fb,
                font,
                layout.content_x,
                layout.content_right,
                entry,
                shell.library_folder,
                baseline,
            );
        }
        if row + 1 < visible_rows && abs + 1 < total {
            hline(
                fb,
                layout.content_x,
                row_top + ROW_H - 1,
                layout.content_width(),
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

pub(crate) fn redraw_catalog_refresh_footer(
    fb: &mut Framebuffer,
    orientation: UiOrientation,
    view: AppView,
    percent: Option<u8>,
) {
    let layout = TouchLayout::for_orientation(orientation);
    let font = literata_small(FontStyle::Italic);
    let permille = percent.map_or(0, |p| u16::from(p) * 10);
    match view {
        AppView::Home => {
            let dock_top = layout.frame_height - DOCK_H;
            fill_rect(
                fb,
                Rect::new(
                    0,
                    (dock_top + 1) as u16,
                    layout.frame_width as u16,
                    (DOCK_H - 1) as u16,
                ),
                true,
            );
            draw_text_centered(fb, font, RESCAN_NOTE, layout.heading_cx, dock_top + 26);
            progress_rule(
                fb,
                layout.heading_cx - RESCAN_RULE_WIDTH / 2,
                dock_top + 44,
                RESCAN_RULE_WIDTH,
                permille,
            );
        }
        _ => {
            fill_rect(
                fb,
                Rect::new(
                    0,
                    (layout.footer_top + 1) as u16,
                    layout.frame_width as u16,
                    (FOOTER_H - 1) as u16,
                ),
                true,
            );
            draw_text_centered(
                fb,
                font,
                RESCAN_NOTE,
                layout.heading_cx,
                layout.footer_top + 22,
            );
            progress_rule(
                fb,
                layout.heading_cx - RESCAN_RULE_WIDTH / 2,
                layout.footer_top + 40,
                RESCAN_RULE_WIDTH,
                permille,
            );
        }
    }
}

pub(crate) fn rescan_plate_hit_map(request: RenderRequest, hit_map: &mut HitMap) {
    let layout =
        TouchLayout::for_orientation(crate::app_render::ui_orientation(request.orientation));
    hit_map.reset(
        request.orientation,
        AppView::Library,
        TouchModal::LibraryHeld,
    );
    hit_map.push(HitTarget::tap_only(layout.return_rect(), UiAction::Back));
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

    draw_text_truncated(
        fb,
        literata_small(FontStyle::Italic),
        title,
        x0 + 20,
        top + 35,
        (card_w - 40).max(40) as usize,
        false,
    );
    hline(fb, x0 + 12, top + sheet_hdr_h - 1, card_w - 24);

    push_target(
        hit_map,
        HitTarget::swallow(Rect::new(
            x0 as u16,
            top as u16,
            card_w as u16,
            ROW_H as u16,
        )),
    );

    let body = literata(FontStyle::Regular);
    let rows_top = top + sheet_hdr_h;
    let arrow_w = measure_text(body, "\u{2192}") as i16;
    for (index, action) in actions.iter().enumerate() {
        let ry = rows_top + ROW_H * index as i16;
        if index > 0 {
            hline(fb, x0 + 16, ry, card_w - 32);
        }
        draw_text(
            fb,
            body,
            library_action_row(*action),
            x0 + 24,
            ry + 36,
            false,
        );
        if matches!(action, app_core::LibraryAction::Details) {
            draw_text(fb, body, "\u{2192}", x1 - 24 - arrow_w, ry + 36, false);
        }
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
    draw_list_navigation(
        fb,
        layout,
        "Book details",
        shell.battery_percent,
        ("close", UiAction::DismissLibraryModal),
        None,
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
    let pages = render_chapter_rows(fb, shell, layout, hit_map);
    draw_list_navigation(
        fb,
        layout,
        "Contents",
        shell.battery_percent,
        ("to book", UiAction::Back),
        pages,
        hit_map,
    );
    if let Some(pages) = pages {
        draw_pager(fb, layout, pages, hit_map);
    }
}

fn render_chapter_rows(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) -> Option<(u16, u16)> {
    let total = (shell.chapters_total as usize).max(shell.chapters.len());
    if total == 0 || shell.chapters.is_empty() {
        draw_centered_note(fb, layout, "no chapters found");
        return None;
    }
    if usize::from(shell.selection) >= total {
        draw_centered_note(fb, layout, "loading contents\u{2026}");
        return None;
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
        return None;
    }

    let max_rows = app_core::touch_toc_visible_rows(layout.portrait);
    let start_visible = app_core::clamp_page_start(
        usize::from(shell.touch_viewport_start),
        visible_total,
        max_rows,
    );

    let row_y0 = if layout.portrait { 64i16 } else { 60i16 };
    let row_step = if layout.portrait { 60i16 } else { ROW_H };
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

            let row_top = row_y0 + (rows_drawn as i16) * row_step;
            let baseline = row_top + if layout.portrait { 38 } else { 36 };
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
                            row_step as u16,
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
                            row_step as u16,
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
                            row_step as u16,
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

    Some(app_core::viewport_page_info(
        start_visible,
        visible_total,
        max_rows,
    ))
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

/// Where the Settings rows sit. The roomy spacing holds the ten settings.
/// With the Clock row the list closes up, so the row still fits the page.
#[derive(Clone, Copy)]
struct SettingsRowMetrics {
    first_top: i16,
    step: i16,
    control_top: i16,
    label_baseline: i16,
    /// The portrait rule under a row, between its control and the next.
    rule: i16,
}

impl SettingsRowMetrics {
    fn control_width(layout: TouchLayout) -> i16 {
        (layout.content_width() - 144).min(344)
    }

    /// Where the control of the row at `index` sits, at the right edge.
    fn control_rect(self, layout: TouchLayout, index: usize, width: i16) -> Rect {
        Rect::new(
            (layout.content_right - width) as u16,
            (self.first_top + index as i16 * self.step + self.control_top) as u16,
            width as u16,
            ROW_H as u16,
        )
    }

    const fn for_list(portrait: bool, total_rows: usize) -> Self {
        let dense = total_rows > app_core::TOUCH_SETTINGS_ROOMY_ROWS;
        match (portrait, dense) {
            (true, false) => Self {
                first_top: 64,
                step: 66,
                control_top: 4,
                label_baseline: 38,
                rule: 63,
            },
            (true, true) => Self {
                first_top: 60,
                step: 62,
                control_top: 3,
                label_baseline: 37,
                rule: 61,
            },
            (false, false) => Self {
                first_top: 64,
                step: 68,
                control_top: 6,
                label_baseline: 40,
                rule: 65,
            },
            (false, true) => Self {
                first_top: 60,
                step: 60,
                control_top: 2,
                label_baseline: 36,
                rule: 59,
            },
        }
    }
}

fn render_settings(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    hit_map: &mut Option<&mut HitMap>,
) {
    match shell.settings_screen {
        SettingsScreen::SetClock(draft) => {
            render_clock_set(fb, shell, layout, draft, hit_map);
            return;
        }
        SettingsScreen::AutoWarmth(settings) => {
            render_auto_warmth(fb, shell, layout, settings, hit_map);
            return;
        }
        SettingsScreen::List(_) => {}
    }
    let total_rows = app_core::touch_settings_row_count(shell.frontlight_available, shell.clock);
    let visible_rows = app_core::touch_settings_visible_rows(layout.portrait, total_rows);
    let start = app_core::clamp_page_start(
        usize::from(shell.touch_viewport_start),
        total_rows,
        visible_rows,
    );
    let end = (start + visible_rows).min(total_rows);
    let rows = SettingsRowMetrics::for_list(layout.portrait, total_rows);
    let setting_rows = usize::from(app_core::settings_item_count_for_model(
        shell.frontlight_available,
        true,
    ));

    for (visible_idx, index) in (start..end).enumerate() {
        // The Clock row follows the settings. It opens a screen of its own
        // and is not one of the keyed settings.
        let key = if index < setting_rows {
            let row_index = app_core::settings_row_index(index, true);
            match app_core::setting_key_for_row(row_index, shell.frontlight_available) {
                Some(key) => Some(key),
                None => continue,
            }
        } else {
            None
        };
        let row_top = rows.first_top + (visible_idx as i16) * rows.step;
        draw_text(
            fb,
            literata(FontStyle::Regular),
            key.map_or("Clock", setting_row_label),
            layout.content_x,
            row_top + rows.label_baseline,
            false,
        );
        if layout.portrait && visible_idx + 1 < end - start {
            hline(
                fb,
                layout.content_x,
                row_top + rows.rule,
                layout.content_width(),
            );
        }
        let ctrl_w = match key {
            Some(SettingKey::RefreshPolicy) => (layout.content_width() - 96).min(436),
            // The Auto button stands beside the stepper where there is room,
            // and takes some of the stepper's width where there is not.
            Some(SettingKey::FrontlightWarmth) if shell.clock.available() => {
                let stepper = SettingsRowMetrics::control_width(layout);
                (layout.content_width() - 144).min(stepper + AUTO_BUTTON_W + AUTO_BUTTON_GAP)
            }
            _ => SettingsRowMetrics::control_width(layout),
        };
        let ctrl_rect = rows.control_rect(layout, visible_idx, ctrl_w);
        match key {
            Some(key) => draw_setting_control(fb, shell, key, ctrl_rect, hit_map),
            None => {
                let mut buf = [0u8; 8];
                let value = match shell.clock.minute_of_day() {
                    Some(minute_of_day) => {
                        format_clock(minute_of_day, shell.clock_format, &mut buf)
                    }
                    None => "not set",
                };
                draw_stepper(fb, ctrl_rect, value, StepperEnds::opens_clock(), hit_map);
            }
        }
    }

    let pages = app_core::viewport_page_info(start, total_rows, visible_rows);
    draw_list_navigation(
        fb,
        layout,
        "Settings",
        shell.battery_percent,
        (return_label(shell.return_origin), UiAction::Back),
        Some(pages),
        hit_map,
    );
    draw_pager(fb, layout, pages, hit_map);
}

/// A time of day as the reader sees it, the hour unpadded: `21:41` on the
/// 24-hour clock, `9:41 PM` on the 12-hour one.
fn format_clock(minute_of_day: u16, format: ClockFormat, out: &mut [u8; 8]) -> &str {
    let minute_of_day = minute_of_day % app_core::MINUTES_PER_DAY;
    let (hour, minute) = (minute_of_day / 60, minute_of_day % 60);
    let mut cursor = 0;
    push_usize(out, &mut cursor, usize::from(clock_hour(hour, format)));
    push_str(out, &mut cursor, ":");
    push_usize(out, &mut cursor, usize::from(minute / 10));
    push_usize(out, &mut cursor, usize::from(minute % 10));
    if format == ClockFormat::TwelveHour {
        push_str(out, &mut cursor, " ");
        push_str(out, &mut cursor, meridiem_label(hour));
    }
    text_in(out, cursor)
}

/// The hour a clock face shows for an hour of the day. The 12-hour clock
/// counts 12, 1, 2 and on to 11 in each half.
const fn clock_hour(hour: u16, format: ClockFormat) -> u16 {
    match format {
        ClockFormat::TwentyFourHour => hour,
        ClockFormat::TwelveHour => (hour + 11) % 12 + 1,
    }
}

const fn meridiem_label(hour: u16) -> &'static str {
    if hour < 12 {
        "AM"
    } else {
        "PM"
    }
}

/// The Set clock screen's geometry: the digit groups, each with a plus above
/// and a minus below, the choice of clock, then the button that sets it.
#[derive(Clone, Copy)]
struct ClockSetLayout {
    /// Left edge and width of the hour, minute tens, minute ones, and the
    /// AM or PM group a 12-hour clock adds.
    columns: [(i16, i16); 4],
    colon_cx: i16,
    plus_top: i16,
    button_h: i16,
    digits_baseline: i16,
    minus_top: i16,
    /// The 12-hour and 24-hour choices, in that order.
    formats: [Rect; 2],
    set: Rect,
    note_baseline: i16,
}

impl ClockSetLayout {
    const HOUR_W: i16 = 96;
    const DIGIT_W: i16 = 64;
    const COLON_GAP: i16 = 40;
    const DIGIT_GAP: i16 = 8;
    const MERIDIEM_GAP: i16 = 16;
    const MERIDIEM_W: i16 = 80;
    const SET_H: i16 = 56;
    const FORMAT_H: i16 = 56;
    const FORMAT_GAP: i16 = 8;

    const fn for_layout(layout: TouchLayout, format: ClockFormat) -> Self {
        let digits_w = Self::HOUR_W + Self::COLON_GAP + Self::DIGIT_W * 2 + Self::DIGIT_GAP;
        let total_w = match format {
            ClockFormat::TwentyFourHour => digits_w,
            ClockFormat::TwelveHour => digits_w + Self::MERIDIEM_GAP + Self::MERIDIEM_W,
        };
        let x0 = layout.heading_cx - total_w / 2;
        let tens_x = x0 + Self::HOUR_W + Self::COLON_GAP;
        let ones_x = tens_x + Self::DIGIT_W + Self::DIGIT_GAP;
        let meridiem_x = x0 + digits_w + Self::MERIDIEM_GAP;
        // Portrait spaces the stack out. Landscape fits the same stack
        // between the heading and the footer with little to spare.
        let (plus_top, button_h, digits_h, set_gap, note_gap) = if layout.portrait {
            (HEADER_H + 120, 64, 112, 64, 52)
        } else {
            (HEADER_H + 14, 56, 72, 22, 34)
        };
        let minus_top = plus_top + button_h + digits_h;
        let set_top = minus_top + button_h + set_gap;
        let set_w = if layout.content_width() < 400 {
            layout.content_width()
        } else {
            400
        };
        // The choice of clock sits above the digits in portrait. Landscape
        // has no row to give it, so it stands beside them at the right edge.
        let formats = if layout.portrait {
            let w = 148;
            let x = layout.heading_cx - w - Self::FORMAT_GAP / 2;
            let y = HEADER_H + 16;
            [
                Rect::new(x as u16, y as u16, w as u16, Self::FORMAT_H as u16),
                Rect::new(
                    (x + w + Self::FORMAT_GAP) as u16,
                    y as u16,
                    w as u16,
                    Self::FORMAT_H as u16,
                ),
            ]
        } else {
            let w = 128;
            let x = layout.content_right - w;
            let stack_h = Self::FORMAT_H * 2 + Self::FORMAT_GAP;
            let y = plus_top + (minus_top + button_h - plus_top - stack_h) / 2;
            [
                Rect::new(x as u16, y as u16, w as u16, Self::FORMAT_H as u16),
                Rect::new(
                    x as u16,
                    (y + Self::FORMAT_H + Self::FORMAT_GAP) as u16,
                    w as u16,
                    Self::FORMAT_H as u16,
                ),
            ]
        };
        Self {
            columns: [
                (x0, Self::HOUR_W),
                (tens_x, Self::DIGIT_W),
                (ones_x, Self::DIGIT_W),
                (meridiem_x, Self::MERIDIEM_W),
            ],
            colon_cx: x0 + Self::HOUR_W + Self::COLON_GAP / 2,
            plus_top,
            button_h,
            digits_baseline: plus_top + button_h + digits_h / 2 + 17,
            minus_top,
            formats,
            set: Rect::new(
                (layout.heading_cx - set_w / 2) as u16,
                set_top as u16,
                set_w as u16,
                Self::SET_H as u16,
            ),
            note_baseline: set_top + Self::SET_H + note_gap,
        }
    }

    const fn step_rect(self, column: usize, up: bool) -> Rect {
        let top = if up { self.plus_top } else { self.minus_top };
        let (x, w) = self.columns[column];
        Rect::new(x as u16, top as u16, w as u16, self.button_h as u16)
    }
}

const CLOCK_FIELDS: [ClockField; 4] = [
    ClockField::Hour,
    ClockField::MinuteTens,
    ClockField::MinuteOnes,
    ClockField::Meridiem,
];

const CLOCK_FORMATS: [(&str, ClockFormat); 2] = [
    ("12-hour", ClockFormat::TwelveHour),
    ("24-hour", ClockFormat::TwentyFourHour),
];

/// The Set clock screen, drawn in place of the Settings list while a time is
/// being composed. Nothing reaches the board's clock until Set. The footer's
/// way back leaves the clock as it was. The choice of clock is a setting and
/// holds as soon as it is tapped.
fn render_clock_set(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    draft: u16,
    hit_map: &mut Option<&mut HitMap>,
) {
    let format = shell.clock_format;
    let draft = draft % app_core::MINUTES_PER_DAY;
    let (hour, minute) = (draft / 60, draft % 60);
    let digits = [clock_hour(hour, format), minute / 10, minute % 10];
    let geometry = ClockSetLayout::for_layout(layout, format);
    let small = literata_small(FontStyle::Regular);
    let display = literata_display();
    let groups = match format {
        ClockFormat::TwentyFourHour => 3,
        ClockFormat::TwelveHour => 4,
    };

    for (column, field) in CLOCK_FIELDS.into_iter().take(groups).enumerate() {
        for (up, glyph) in [(true, "+"), (false, "\u{2013}")] {
            let rect = geometry.step_rect(column, up);
            draw_box_button(fb, rect, small, glyph, false, false);
            push_target(
                hit_map,
                HitTarget::tap_only(rect, UiAction::StepClock { field, up }),
            );
        }
        let (x, w) = geometry.columns[column];
        match digits.get(column) {
            Some(&value) => {
                let mut buf = [0u8; 8];
                let mut cursor = 0;
                push_usize(&mut buf, &mut cursor, usize::from(value));
                draw_text_centered(
                    fb,
                    display,
                    text_in(&buf, cursor),
                    x + w / 2,
                    geometry.digits_baseline,
                );
            }
            // AM or PM, set smaller on the digits' baseline.
            None => draw_text_centered(
                fb,
                literata_sized(FontSize::Large, FontStyle::Regular),
                meridiem_label(hour),
                x + w / 2,
                geometry.digits_baseline,
            ),
        }
    }
    draw_text_centered(
        fb,
        display,
        ":",
        geometry.colon_cx,
        geometry.digits_baseline,
    );

    for (rect, (label, choice)) in geometry.formats.into_iter().zip(CLOCK_FORMATS) {
        let chosen = choice == format;
        draw_box_button(fb, rect, small, label, chosen, false);
        if !chosen {
            push_target(
                hit_map,
                HitTarget::tap_only(rect, UiAction::SetClockFormat(choice)),
            );
        }
    }

    draw_box_button(fb, geometry.set, small, "SET CLOCK", true, false);
    push_target(
        hit_map,
        HitTarget::tap_only(geometry.set, UiAction::SetClock),
    );
    draw_text_centered(
        fb,
        literata_small(FontStyle::Italic),
        "The seconds start from zero when you set it.",
        layout.heading_cx,
        geometry.note_baseline,
    );

    draw_list_navigation(
        fb,
        layout,
        "Set clock",
        shell.battery_percent,
        ("cancel", UiAction::Back),
        None,
        hit_map,
    );
}

/// The button on the Warmth row that opens the Auto warmth screen.
const AUTO_BUTTON_W: i16 = 64;
const AUTO_BUTTON_GAP: i16 = 8;

/// The rows of the Auto warmth screen under its On and Off choice.
const AUTO_WARMTH_ROWS: [(&str, AutoWarmthField); 3] = [
    ("Starts at", AutoWarmthField::Start),
    ("Warmest by", AutoWarmthField::Peak),
    ("Up to", AutoWarmthField::Warmest),
];

/// The Auto warmth screen, drawn in place of the Settings list. Each choice
/// holds as soon as it is tapped, and the footer goes back to the list.
fn render_auto_warmth(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: TouchLayout,
    settings: AutoWarmth,
    hit_map: &mut Option<&mut HitMap>,
) {
    let row_count = 1 + AUTO_WARMTH_ROWS.len();
    let rows = SettingsRowMetrics::for_list(layout.portrait, row_count);
    let ctrl_w = SettingsRowMetrics::control_width(layout);
    let labels = core::iter::once("Schedule").chain(AUTO_WARMTH_ROWS.map(|(label, _)| label));
    for (index, label) in labels.enumerate() {
        let row_top = rows.first_top + index as i16 * rows.step;
        draw_text(
            fb,
            literata(FontStyle::Regular),
            label,
            layout.content_x,
            row_top + rows.label_baseline,
            false,
        );
        if layout.portrait && index + 1 < row_count {
            hline(
                fb,
                layout.content_x,
                row_top + rows.rule,
                layout.content_width(),
            );
        }
    }

    let switch = rows.control_rect(layout, 0, ctrl_w);
    let gap = 8;
    let half = (switch.w - gap) / 2;
    for (index, (label, on)) in [("Off", false), ("On", true)].into_iter().enumerate() {
        let x = switch.x + index as u16 * (half + gap);
        let rect = Rect::new(x, switch.y, half, switch.h);
        let chosen = settings.is_on() == on;
        draw_box_button(
            fb,
            rect,
            literata_small(FontStyle::Regular),
            label,
            chosen,
            false,
        );
        if !chosen {
            push_target(
                hit_map,
                HitTarget::tap_only(rect, UiAction::SetAutoWarmth(on)),
            );
        }
    }

    for (index, (_, field)) in AUTO_WARMTH_ROWS.into_iter().enumerate() {
        let mut buf = [0u8; 8];
        let on_the_hour = |hour: u8| u16::from(hour) * 60;
        let value = match field {
            AutoWarmthField::Start => format_clock(
                on_the_hour(settings.start_hour()),
                shell.clock_format,
                &mut buf,
            ),
            AutoWarmthField::Peak => format_clock(
                on_the_hour(settings.peak_hour()),
                shell.clock_format,
                &mut buf,
            ),
            AutoWarmthField::Warmest => frontlight_warmth_label(settings.warmest(), &mut buf),
        };
        draw_stepper(
            fb,
            rows.control_rect(layout, index + 1, ctrl_w),
            value,
            StepperEnds::auto_warmth(settings, field),
            hit_map,
        );
    }

    let mut morning = [0u8; 64];
    let mut cursor = 0;
    push_str(&mut morning, &mut cursor, "At ");
    let mut hour = [0u8; 8];
    push_str(
        &mut morning,
        &mut cursor,
        format_clock(
            u16::from(app_core::AUTO_WARMTH_MORNING_HOUR) * 60,
            shell.clock_format,
            &mut hour,
        ),
    );
    push_str(
        &mut morning,
        &mut cursor,
        " it goes back to your daytime warmth.",
    );
    let notes = if shell.clock.minute_of_day().is_some() {
        [
            "The light warms in steps between these hours.",
            text_in(&morning, cursor),
        ]
    } else {
        [
            "The clock is not set, so this does nothing yet.",
            "Set the clock at the end of Settings.",
        ]
    };
    let notes_top = rows.first_top + row_count as i16 * rows.step;
    for (line, note) in notes.into_iter().enumerate() {
        draw_text_centered(
            fb,
            literata_small(FontStyle::Italic),
            note,
            layout.heading_cx,
            notes_top + 36 + line as i16 * 32,
        );
    }

    draw_list_navigation(
        fb,
        layout,
        "Auto warmth",
        shell.battery_percent,
        ("settings", UiAction::Back),
        None,
        hit_map,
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
        SettingKey::Margins => "Margins",
        SettingKey::FrontlightBrightness => "Frontlight",
        SettingKey::FrontlightWarmth => "Warmth",
    }
}

fn margins_options(current: Margins) -> [(&'static str, SettingValue, bool); 3] {
    [
        ("Narrow", Margins::Narrow),
        ("Book", Margins::Book),
        ("Wide", Margins::Wide),
    ]
    .map(|(label, margins)| (label, SettingValue::Margins(margins), current == margins))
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
        SettingKey::Margins => {
            draw_segments(fb, rect, key, &margins_options(shell.margins), hit_map);
        }
        SettingKey::FontFamily => {
            let packs = font_pack_steps(shell.custom_font_available, shell.font_pack_count);
            let (prev, next) = typeface_neighbors(shell.font_family, shell.font_pack, packs);
            let label = font_family_label(shell.font_family, shell.custom_font_name);
            draw_stepper(
                fb,
                rect,
                label,
                StepperEnds::choices(key, prev, next, |value| value),
                hit_map,
            );
        }
        SettingKey::FontSize => {
            draw_font_size_picker_impl(Some(fb), rect, shell.font_size, false, hit_map);
        }
        SettingKey::LineSpacing => {
            draw_line_spacing_picker_impl(Some(fb), rect, shell.line_spacing, false, hit_map);
        }
        SettingKey::Orientation => {
            draw_orientation_picker_impl(Some(fb), rect, shell.orientation, false, hit_map);
        }
        SettingKey::ImageMode => {
            let current = match shell.image_mode {
                UiImageMode::Display => app_core::ImageMode::Display,
                UiImageMode::Placeholder => app_core::ImageMode::Placeholder,
                UiImageMode::Suppress => app_core::ImageMode::Suppress,
            };
            let options = [
                ("Display", app_core::ImageMode::Display),
                ("Placeholder", app_core::ImageMode::Placeholder),
                ("Suppress", app_core::ImageMode::Suppress),
            ]
            .map(|(label, mode)| (label, SettingValue::ImageMode(mode), current == mode));
            draw_segments(fb, rect, key, &options, hit_map);
        }
        SettingKey::FrontlightBrightness => {
            let mut buf = [0u8; 8];
            let (prev, next) = u8_step_neighbors(shell.frontlight_brightness, &FRONTLIGHT_LEVELS);
            draw_stepper(
                fb,
                rect,
                frontlight_brightness_label(shell.frontlight_brightness, &mut buf),
                StepperEnds::light(false, prev.is_some(), next.is_some()),
                hit_map,
            );
        }
        SettingKey::FrontlightWarmth => {
            // The schedule needs a clock, so a board without one has no way
            // in to its screen. The button is filled while the schedule is on.
            let rect = if shell.clock.available() {
                let auto_on =
                    matches!(shell.settings_screen, SettingsScreen::List(auto) if auto.is_on());
                let button = Rect::new(rect.x, rect.y, AUTO_BUTTON_W as u16, rect.h);
                let small = literata_small(FontStyle::Regular);
                draw_box_button(fb, button, small, "Auto", auto_on, false);
                push_target(
                    hit_map,
                    HitTarget::tap_only(button, UiAction::OpenAutoWarmth),
                );
                let taken = button.w + AUTO_BUTTON_GAP as u16;
                Rect::new(rect.x + taken, rect.y, rect.w - taken, rect.h)
            } else {
                rect
            };
            let mut buf = [0u8; 8];
            let (prev, next) = u8_step_neighbors(shell.frontlight_warmth, &FRONTLIGHT_WARMTHS);
            draw_stepper(
                fb,
                rect,
                frontlight_warmth_label(shell.frontlight_warmth, &mut buf),
                StepperEnds::light(true, prev.is_some(), next.is_some()),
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

/// How many SD font packs the Typeface control steps through. A model
/// that says only that the card has a pack has one.
fn font_pack_steps(custom_available: bool, count: u8) -> u8 {
    if custom_available {
        count.max(1)
    } else {
        0
    }
}

/// The typefaces on either side of the current one in the Typeface
/// control: the built-in families, then each SD font pack in the card's
/// order. A typeface the card no longer has steps back to the last one.
fn typeface_neighbors(
    family: FontFamily,
    pack: u8,
    packs: u8,
) -> (Option<SettingValue>, Option<SettingValue>) {
    let value = |step: u8| match step {
        0 => SettingValue::FontFamily(FontFamily::Literata),
        1 => SettingValue::FontFamily(FontFamily::Merriweather),
        2 => SettingValue::FontFamily(FontFamily::Custom),
        step => SettingValue::FontPack(step - 2),
    };
    let steps = 2 + packs;
    let at = match family {
        FontFamily::Literata => 0,
        FontFamily::Merriweather => 1,
        FontFamily::Custom => pack.saturating_add(2),
    };
    let prev = at.min(steps).checked_sub(1).map(value);
    let next = (at.saturating_add(1) < steps).then(|| value(at + 1));
    (prev, next)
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
    draw_segments_impl(Some(fb), rect, key, options, false, hit_map);
}

fn draw_segments_impl(
    mut fb: Option<&mut Framebuffer>,
    rect: Rect,
    key: SettingKey,
    options: &[(&str, SettingValue, bool)],
    swallow_inactive: bool,
    hit_map: &mut Option<&mut HitMap>,
) {
    let gap = if rect.w < 360 { 4u16 } else { 8u16 };
    let n = options.len() as u16;
    let total_gap = gap * n.saturating_sub(1);
    let avail = rect.w.saturating_sub(total_gap);
    let equal_w = avail / n.max(1);
    let font = literata_small(FontStyle::Regular);
    let max_label_w = options
        .iter()
        .map(|&(label, _, _)| measure_text(font, label))
        .max()
        .unwrap_or(0);

    let mut widths = [equal_w; 4];
    if max_label_w + 12 > equal_w && options.len() <= widths.len() {
        let mut sum_w = 0u16;
        for (idx, &(label, _, _)) in options.iter().enumerate() {
            let min_w = (measure_text(font, label) + 16).max(56);
            widths[idx] = min_w;
            sum_w = sum_w.saturating_add(min_w);
        }
        let extra = avail.saturating_sub(sum_w) / n.max(1);
        for w in widths.iter_mut().take(options.len()) {
            *w = (*w + extra).max(56);
        }
    }

    let mut sx = rect.x;
    for (idx, &(label, value, active)) in options.iter().enumerate() {
        let seg_w = if idx + 1 == options.len() {
            (rect.x + rect.w).saturating_sub(sx)
        } else {
            widths.get(idx).copied().unwrap_or(equal_w)
        };
        let seg_rect = Rect::new(sx, rect.y, seg_w, rect.h);
        if let Some(fb) = fb.as_deref_mut() {
            draw_box_button(fb, seg_rect, font, label, active, false);
        }
        if !active {
            push_target(
                hit_map,
                HitTarget::tap_only(seg_rect, UiAction::SetSetting { key, value }),
            );
        } else if swallow_inactive {
            push_target(hit_map, HitTarget::swallow(seg_rect));
        }
        if idx + 1 < options.len() && swallow_inactive {
            push_target(
                hit_map,
                HitTarget::swallow(Rect::new(sx.saturating_add(seg_w), rect.y, gap, rect.h)),
            );
        }
        sx = sx.saturating_add(seg_w + gap);
    }
}

fn three_segment_rects(rect: Rect) -> ([Rect; 3], [Rect; 2]) {
    let gap = if rect.w < 360 { 4u16 } else { 8u16 };
    let avail = rect.w.saturating_sub(gap * 2);
    let base_w = avail / 3;
    let w0 = base_w;
    let w1 = base_w;
    let w2 = rect.w.saturating_sub(w0 + w1 + gap * 2);
    let x0 = rect.x;
    let g0 = x0 + w0;
    let x1 = g0 + gap;
    let g1 = x1 + w1;
    let x2 = g1 + gap;
    (
        [
            Rect::new(x0, rect.y, w0, rect.h),
            Rect::new(x1, rect.y, w1, rect.h),
            Rect::new(x2, rect.y, w2, rect.h),
        ],
        [
            Rect::new(g0, rect.y, gap, rect.h),
            Rect::new(g1, rect.y, gap, rect.h),
        ],
    )
}

fn push_three_segment_targets(
    segs: [Rect; 3],
    gaps: [Rect; 2],
    key: SettingKey,
    values: [(SettingValue, bool); 3],
    swallow_inactive: bool,
    hit_map: &mut Option<&mut HitMap>,
) {
    for (idx, (seg_rect, (value, active))) in segs.into_iter().zip(values).enumerate() {
        if !active {
            push_target(
                hit_map,
                HitTarget::tap_only(seg_rect, UiAction::SetSetting { key, value }),
            );
        } else if swallow_inactive {
            push_target(hit_map, HitTarget::swallow(seg_rect));
        }
        if swallow_inactive && idx < gaps.len() {
            push_target(hit_map, HitTarget::swallow(gaps[idx]));
        }
    }
}

fn draw_font_size_picker_impl(
    fb: Option<&mut Framebuffer>,
    rect: Rect,
    current: FontSize,
    swallow_inactive: bool,
    hit_map: &mut Option<&mut HitMap>,
) {
    let (segs, gaps) = three_segment_rects(rect);
    let options = [
        (FontSize::Small, literata_small(FontStyle::Regular)),
        (FontSize::Medium, literata(FontStyle::Regular)),
        (
            FontSize::Large,
            literata_sized(FontSize::Large, FontStyle::Regular),
        ),
    ];
    if let Some(fb) = fb {
        let max_cap_h = options[2]
            .1
            .metric(b'A' as u16)
            .map_or(19, |m| i16::from(m.height));
        let baseline = rect.y as i16 + (rect.h as i16 + max_cap_h) / 2;
        for (seg_rect, (size, font)) in segs.into_iter().zip(options) {
            let active = current == size;
            draw_box_frame(fb, seg_rect, active, false);
            let aw = measure_text(font, "A") as i16;
            let ax = seg_rect.x as i16 + (seg_rect.w as i16 - aw) / 2;
            draw_text(fb, font, "A", ax, baseline, active);
        }
    }
    push_three_segment_targets(
        segs,
        gaps,
        SettingKey::FontSize,
        [
            (
                SettingValue::FontSize(FontSize::Small),
                current == FontSize::Small,
            ),
            (
                SettingValue::FontSize(FontSize::Medium),
                current == FontSize::Medium,
            ),
            (
                SettingValue::FontSize(FontSize::Large),
                current == FontSize::Large,
            ),
        ],
        swallow_inactive,
        hit_map,
    );
}

fn draw_line_spacing_picker_impl(
    fb: Option<&mut Framebuffer>,
    rect: Rect,
    current: LineSpacing,
    swallow_inactive: bool,
    hit_map: &mut Option<&mut HitMap>,
) {
    let (segs, gaps) = three_segment_rects(rect);
    let options = [
        (LineSpacing::Compact, 5u16),
        (LineSpacing::Normal, 8u16),
        (LineSpacing::Relaxed, 11u16),
    ];
    if let Some(fb) = fb {
        const LINES: u16 = 4;
        const LINE_H: u16 = 2;
        for (seg_rect, (spacing, pitch)) in segs.into_iter().zip(options) {
            let active = current == spacing;
            draw_box_frame(fb, seg_rect, active, false);
            let total_h = (LINES - 1) * pitch + LINE_H;
            let top_y = seg_rect.y + seg_rect.h.saturating_sub(total_h) / 2;
            let full_w = 32u16.min(seg_rect.w.saturating_sub(20));
            let last_w = (full_w * 5) / 8;
            let x0 = seg_rect.x + seg_rect.w.saturating_sub(full_w) / 2;
            for line in 0..LINES {
                let lw = if line + 1 == LINES { last_w } else { full_w };
                fill_rect(fb, Rect::new(x0, top_y + line * pitch, lw, LINE_H), active);
            }
        }
    }
    push_three_segment_targets(
        segs,
        gaps,
        SettingKey::LineSpacing,
        [
            (
                SettingValue::LineSpacing(LineSpacing::Compact),
                current == LineSpacing::Compact,
            ),
            (
                SettingValue::LineSpacing(LineSpacing::Normal),
                current == LineSpacing::Normal,
            ),
            (
                SettingValue::LineSpacing(LineSpacing::Relaxed),
                current == LineSpacing::Relaxed,
            ),
        ],
        swallow_inactive,
        hit_map,
    );
}

fn draw_orientation_glyph(
    fb: &mut Framebuffer,
    seg_rect: Rect,
    option: DisplayOrientation,
    active: bool,
) {
    draw_box_frame(fb, seg_rect, active, false);
    let fg = active;
    let bg = !active;
    let (w, h) = match option {
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            (24u16, 34u16)
        }
        DisplayOrientation::LandscapeButtonsBottom | DisplayOrientation::LandscapeButtonsTop => {
            (34u16, 24u16)
        }
    };
    let x = seg_rect.x + seg_rect.w.saturating_sub(w) / 2;
    let y = seg_rect.y + seg_rect.h.saturating_sub(h) / 2;

    // 1px device outline.
    for edge in [
        Rect::new(x, y, w, 1),
        Rect::new(x, y + h - 1, w, 1),
        Rect::new(x, y, 1, h),
        Rect::new(x + w - 1, y, 1, h),
    ] {
        fill_rect(fb, edge, fg);
    }

    match option {
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight => {
            fill_rect(fb, Rect::new(x, y, 6, h), fg);
            for dy in [9u16, 16, 23] {
                fill_rect(fb, Rect::new(x + 2, y + dy, 2, 2), bg);
            }
            for (dy, lw) in [(11u16, 9u16), (16, 9), (21, 6)] {
                fill_rect(fb, Rect::new(x + 10, y + dy, lw, 1), fg);
            }
        }
        DisplayOrientation::LandscapeButtonsBottom => {
            fill_rect(fb, Rect::new(x, y + 18, w, 6), fg);
            for dx in [9u16, 16, 23] {
                fill_rect(fb, Rect::new(x + dx, y + 20, 2, 2), bg);
            }
            for (dy, lw) in [(7u16, 20u16), (11, 14)] {
                fill_rect(fb, Rect::new(x + 7, y + dy, lw, 1), fg);
            }
        }
        DisplayOrientation::LandscapeButtonsTop => {
            fill_rect(fb, Rect::new(x, y, w, 6), fg);
            for dx in [9u16, 16, 23] {
                fill_rect(fb, Rect::new(x + dx, y + 2, 2, 2), bg);
            }
            for (dy, lw) in [(12u16, 20u16), (16, 14)] {
                fill_rect(fb, Rect::new(x + 7, y + dy, lw, 1), fg);
            }
        }
    }
}

fn draw_orientation_picker_impl(
    fb: Option<&mut Framebuffer>,
    rect: Rect,
    current: UiOrientation,
    swallow_inactive: bool,
    hit_map: &mut Option<&mut HitMap>,
) {
    let normalized = match current {
        UiOrientation::PortraitButtonsLeft | UiOrientation::PortraitButtonsRight => {
            DisplayOrientation::PortraitButtonsLeft
        }
        UiOrientation::LandscapeButtonsBottom => DisplayOrientation::LandscapeButtonsBottom,
        UiOrientation::LandscapeButtonsTop => DisplayOrientation::LandscapeButtonsTop,
    };
    let options = [
        DisplayOrientation::PortraitButtonsLeft,
        DisplayOrientation::LandscapeButtonsBottom,
        DisplayOrientation::LandscapeButtonsTop,
    ];
    let (segs, gaps) = three_segment_rects(rect);
    if let Some(fb) = fb {
        for (seg_rect, option) in segs.into_iter().zip(options) {
            draw_orientation_glyph(fb, seg_rect, option, normalized == option);
        }
    }
    push_three_segment_targets(
        segs,
        gaps,
        SettingKey::Orientation,
        [
            (
                SettingValue::Orientation(DisplayOrientation::PortraitButtonsLeft),
                normalized == DisplayOrientation::PortraitButtonsLeft,
            ),
            (
                SettingValue::Orientation(DisplayOrientation::LandscapeButtonsBottom),
                normalized == DisplayOrientation::LandscapeButtonsBottom,
            ),
            (
                SettingValue::Orientation(DisplayOrientation::LandscapeButtonsTop),
                normalized == DisplayOrientation::LandscapeButtonsTop,
            ),
        ],
        swallow_inactive,
        hit_map,
    );
}

/// What the two ends of a stepper do, and the glyphs that say so. An end with
/// no action has nothing further in that direction: it is left blank and takes
/// no taps.
#[derive(Clone, Copy)]
struct StepperEnds {
    prev: Option<UiAction>,
    next: Option<UiAction>,
    prev_glyph: &'static str,
    next_glyph: &'static str,
}

impl StepperEnds {
    /// Arrows through a list of named choices, each end set to its neighbor.
    fn choices<T>(
        key: SettingKey,
        prev: Option<T>,
        next: Option<T>,
        value: impl Fn(T) -> SettingValue,
    ) -> Self {
        let set = |choice: Option<T>| {
            choice.map(|choice| UiAction::SetSetting {
                key,
                value: value(choice),
            })
        };
        Self {
            prev: set(prev),
            next: set(next),
            prev_glyph: "\u{2190}",
            next_glyph: "\u{2192}",
        }
    }

    /// Minus and plus for a light level. The steps are relative to the app's
    /// value, so quick taps keep stepping before this frame is redrawn.
    const fn light(warmth: bool, can_lower: bool, can_raise: bool) -> Self {
        Self {
            prev: if can_lower {
                Some(UiAction::StepFrontlight { warmth, up: false })
            } else {
                None
            },
            next: if can_raise {
                Some(UiAction::StepFrontlight { warmth, up: true })
            } else {
                None
            },
            prev_glyph: "\u{2013}",
            next_glyph: "+",
        }
    }

    /// Minus and plus for an hour or the level on the Auto warmth screen.
    fn auto_warmth(settings: AutoWarmth, field: AutoWarmthField) -> Self {
        let step = |up| {
            settings
                .stepped(field, up)
                .map(|_| UiAction::StepAutoWarmth { field, up })
        };
        Self {
            prev: step(false),
            next: step(true),
            prev_glyph: "\u{2013}",
            next_glyph: "+",
        }
    }

    /// The Clock row: its value, and one button to the screen that sets it.
    const fn opens_clock() -> Self {
        Self {
            prev: None,
            next: Some(UiAction::OpenClock),
            prev_glyph: "",
            next_glyph: "Set",
        }
    }
}

fn draw_stepper(
    fb: &mut Framebuffer,
    rect: Rect,
    value_label: &str,
    ends: StepperEnds,
    hit_map: &mut Option<&mut HitMap>,
) {
    draw_stepper_impl(Some(fb), rect, value_label, ends, false, false, hit_map);
}

fn draw_stepper_impl(
    mut fb: Option<&mut Framebuffer>,
    rect: Rect,
    value_label: &str,
    ends: StepperEnds,
    compact_value: bool,
    swallow_inactive: bool,
    hit_map: &mut Option<&mut HitMap>,
) {
    let btn_w = if rect.w < 320 { 56u16 } else { 64u16 };
    let gap = if rect.w < 320 { 6u16 } else { 8u16 };
    let prev_rect = Rect::new(rect.x, rect.y, btn_w, rect.h);
    let next_rect = Rect::new(
        (rect.x + rect.w).saturating_sub(btn_w),
        rect.y,
        btn_w,
        rect.h,
    );
    let val_x = rect.x + btn_w + gap;
    let val_w = next_rect.x.saturating_sub(val_x + gap);

    let draw_end = |fb: &mut Option<&mut Framebuffer>,
                    hit_map: &mut Option<&mut HitMap>,
                    end_rect: Rect,
                    action: Option<UiAction>,
                    glyph: &str| {
        if let (Some(fb), Some(_)) = (fb.as_deref_mut(), action) {
            let small = literata_small(FontStyle::Regular);
            draw_box_button(fb, end_rect, small, glyph, false, false);
        }
        match action {
            Some(action) => {
                push_target(hit_map, HitTarget::tap_only(end_rect, action));
            }
            _ if swallow_inactive => push_target(hit_map, HitTarget::swallow(end_rect)),
            _ => {}
        }
    };

    draw_end(&mut fb, hit_map, prev_rect, ends.prev, ends.prev_glyph);

    if swallow_inactive {
        let center_x = prev_rect.x + prev_rect.w;
        let center_w = next_rect.x.saturating_sub(center_x);
        push_target(
            hit_map,
            HitTarget::swallow(Rect::new(center_x, rect.y, center_w, rect.h)),
        );
    }

    if let Some(fb) = fb.as_deref_mut() {
        let (val_font, ty) = if compact_value {
            let font = if val_w < 120 {
                literata_small(FontStyle::Italic)
            } else {
                literata(FontStyle::Italic)
            };
            (
                font,
                rect.y as i16 + (rect.h as i16 + font.baseline as i16) / 2 - 2,
            )
        } else {
            (literata(FontStyle::Italic), rect.y as i16 + 36)
        };
        let shown = fit_text(val_font, value_label, val_w);
        let tw = measure_text(val_font, shown) as i16;
        let tx = val_x as i16 + (val_w as i16 - tw) / 2;
        draw_text(fb, val_font, shown, tx, ty, false);
    }

    draw_end(&mut fb, hit_map, next_rect, ends.next, ends.next_glyph);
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
        | UiSyncStatus::StartingHotspot
        | UiSyncStatus::HotspotUp(_, _)
        | UiSyncStatus::PortalUp(_, _) => "cancel",
        UiSyncStatus::FirmwareReady(_) => "not now",
        UiSyncStatus::CredentialsSaved
        | UiSyncStatus::Serving(..)
        | UiSyncStatus::InstallingFirmware
        | UiSyncStatus::ServingError { .. } => "done",
        UiSyncStatus::NotConfigured | UiSyncStatus::Idle | UiSyncStatus::Error { .. } => "home",
    };
    draw_list_navigation(
        fb,
        layout,
        "Wireless",
        shell.battery_percent,
        (back_label, UiAction::Back),
        None,
        hit_map,
    );
    set_swipe(hit_map, SwipePolicy::NONE);

    let note_y = if layout.portrait { 260 } else { 188 };
    let hint_y = note_y + 38;
    let btn_y = if layout.portrait { 380 } else { 286 };
    // The idle and setup screens stack a second button and its hint below
    // the primary row, which pushes the hint onto the footer in 480 px
    // landscape unless the whole block starts higher.
    let (offer_note_y, offer_btn_y) = if layout.portrait {
        (note_y, btn_y)
    } else {
        (136, 220)
    };
    let offer_hint_y = offer_note_y + 38;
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
                offer_note_y,
            );
            draw_centered_wrapped(
                fb,
                small_italic,
                "set up opens a hotspot your phone can configure",
                layout,
                offer_hint_y,
                26,
            );
            let rect = centered_button_rect(layout, offer_btn_y, 200);
            draw_box_button(fb, rect, btn_font, "Set up", true, false);
            push_target(hit_map, HitTarget::tap_only(rect, UiAction::StartPortal));
            draw_hotspot_offer(fb, layout, offer_btn_y + 72, hit_map);
        }
        UiSyncStatus::Idle => {
            let mut buf = [0u8; 48];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "network \u{201C}");
            push_str(&mut buf, &mut cursor, shell.wifi_ssid);
            push_str(&mut buf, &mut cursor, "\u{201D}");
            draw_text_centered(
                fb,
                body,
                text_in(&buf, cursor),
                layout.heading_cx,
                offer_note_y,
            );
            draw_centered_wrapped(
                fb,
                small_italic,
                "connect to add and manage books from your browser",
                layout,
                offer_hint_y,
                26,
            );
            let (left, right) = paired_button_rects(layout, offer_btn_y);
            draw_box_button(fb, left, btn_font, "Connect", true, false);
            draw_box_button(fb, right, btn_font, "Forget", false, false);
            push_target(hit_map, HitTarget::tap_only(left, UiAction::StartPortal));
            push_target(hit_map, HitTarget::tap_only(right, UiAction::ForgetWifi));
            draw_hotspot_offer(fb, layout, offer_btn_y + 72, hit_map);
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
        UiSyncStatus::StartingHotspot => {
            draw_centered_note(fb, layout, "starting the hotspot \u{2026}");
        }
        UiSyncStatus::Connected(ip) => {
            let mut buf = [0u8; 40];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "connected at ");
            push_ipv4(&mut buf, &mut cursor, ip);
            draw_centered_note(fb, layout, text_in(&buf, cursor));
        }
        UiSyncStatus::PortalUp(psk, ssid) | UiSyncStatus::HotspotUp(psk, ssid) => {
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
            if matches!(shell.sync_status, UiSyncStatus::HotspotUp(..)) {
                draw_text_centered(
                    fb,
                    small_italic,
                    crate::render::HOTSPOT_JOINED_HINT,
                    layout.heading_cx,
                    cap_y + 64,
                );
            } else if measure_text(small_italic, full_hint) as i16 <= layout.content_width() {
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
        UiSyncStatus::Serving(address) => {
            let top = if layout.portrait { 156 } else { 104 };
            crate::render::draw_shelf_address(fb, layout.heading_cx, top, address);
            // Landscape has no room for a button between the address and the
            // footer, whose Done does the same thing.
            if layout.portrait {
                let below = top + crate::render::SHELF_ADDRESS_HEIGHT + 16;
                let rect = centered_button_rect(layout, below, 200);
                draw_box_button(fb, rect, btn_font, "Done", true, false);
                push_target(hit_map, HitTarget::tap_only(rect, UiAction::Back));
            }
        }
        UiSyncStatus::FirmwareReady(version) => {
            let mut buf = [0u8; 48];
            draw_text_centered(
                fb,
                body,
                crate::render::firmware_question(&mut buf, version),
                layout.heading_cx,
                note_y,
            );
            for (at, line) in crate::render::FIRMWARE_HINT.into_iter().enumerate() {
                draw_text_centered(
                    fb,
                    small_italic,
                    line,
                    layout.heading_cx,
                    hint_y + 26 * at as i16,
                );
            }
            let (left, right) = paired_button_rects(layout, btn_y);
            draw_box_button(fb, left, btn_font, "Install", true, false);
            draw_box_button(fb, right, btn_font, "Not now", false, false);
            push_target(
                hit_map,
                HitTarget::tap_only(left, UiAction::InstallFirmware),
            );
            push_target(hit_map, HitTarget::tap_only(right, UiAction::Back));
        }
        UiSyncStatus::InstallingFirmware => {
            draw_centered_note(fb, layout, crate::render::INSTALLING_FIRMWARE);
        }
        UiSyncStatus::ServingError {
            reason,
            hints,
            retry_restart,
        } => {
            draw_text_centered(fb, body, reason, layout.heading_cx, note_y);
            for (at, line) in hints.into_iter().enumerate() {
                draw_text_centered(
                    fb,
                    small_italic,
                    line,
                    layout.heading_cx,
                    hint_y + 26 * at as i16,
                );
            }
            let rect = centered_button_rect(layout, btn_y, 200);
            let label = if retry_restart { "Retry" } else { "Continue" };
            draw_box_button(fb, rect, btn_font, label, true, false);
            push_target(hit_map, HitTarget::tap_only(rect, UiAction::StartPortal));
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
        UiSyncStatus::Error { reason, retryable } => {
            let mut buf = [0u8; 64];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "could not connect \u{00B7} ");
            push_str(&mut buf, &mut cursor, reason);
            draw_text_centered(fb, body, text_in(&buf, cursor), layout.heading_cx, note_y);
            if retryable {
                let rect = centered_button_rect(layout, btn_y, 200);
                draw_box_button(fb, rect, btn_font, "Retry", true, false);
                push_target(hit_map, HitTarget::tap_only(rect, UiAction::StartPortal));
            }
        }
    }
}

/// Draw the hotspot offer below the buttons that need a network.
fn draw_hotspot_offer(
    fb: &mut Framebuffer,
    layout: TouchLayout,
    y: i16,
    hit_map: &mut Option<&mut HitMap>,
) {
    let rect = centered_button_rect(layout, y, 200);
    let font = literata_small(FontStyle::Regular);
    draw_box_button(fb, rect, font, "Use hotspot", false, false);
    push_target(hit_map, HitTarget::tap_only(rect, UiAction::StartHotspot));
    draw_text_centered(
        fb,
        literata_small(FontStyle::Italic),
        crate::render::HOTSPOT_HINT,
        layout.heading_cx,
        y + 56 + 30,
    );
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
// 6. Reading Surface & Imprint Reader Hub
// ------------------------------------------------------------------

const fn reading_page_supports_light_slides(
    request: RenderRequest,
    hub: &ReadingHubModel<'_>,
) -> bool {
    matches!(request.input_model, app_core::UiInputModel::TouchFirst)
        && matches!(request.view, AppView::Reading)
        && request.frontlight_available
        && !hub.place_pending
        && request.touch_reading_hub.reading_surface_usable()
}

/// Whether the hub draws its brightness and warmth rows. The reducer's
/// `touch_hub_light_eligible` is the same rule for the state.
const fn hub_shows_light_rows(request: RenderRequest) -> bool {
    matches!(request.input_model, app_core::UiInputModel::TouchFirst)
        && matches!(request.view, AppView::Reading)
        && request.frontlight_available
}

/// One light row of the hub: minus, a track to drag, and plus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HubLightRow {
    band: Rect,
    minus: Rect,
    plus: Rect,
    /// The touch bounds of the track. Its rule is drawn inside them.
    track: Rect,
}

impl HubLightRow {
    const fn in_band(band: Rect) -> Self {
        let end_w = if band.w >= ReadingHubLayout::LIGHT_END_W * 3 {
            ReadingHubLayout::LIGHT_END_W
        } else {
            band.w / 3
        };
        Self {
            band,
            minus: Rect::new(band.x, band.y, end_w, band.h),
            plus: Rect::new(band.x + band.w - end_w, band.y, end_w, band.h),
            track: Rect::new(band.x + end_w, band.y, band.w - end_w * 2, band.h),
        }
    }

    /// Returns the row's touch bounds. A side of the row that lies on the
    /// card's edge reaches to the frame's edge there, so a finger that lands
    /// in the margin beside or below the row still works the row.
    const fn reach(&self, card: Rect, fw: u16, fh: u16) -> Self {
        let bottom = if self.band.y + self.band.h == card.y + card.h {
            fh
        } else {
            self.band.y + self.band.h
        };
        let h = bottom - self.band.y;
        let left = if self.band.x == card.x {
            0
        } else {
            self.minus.x
        };
        let plus_end = self.plus.x + self.plus.w;
        let right = if plus_end == card.x + card.w {
            fw
        } else {
            plus_end
        };
        Self {
            band: Rect::new(left, self.band.y, right - left, h),
            minus: Rect::new(left, self.minus.y, self.minus.x + self.minus.w - left, h),
            plus: Rect::new(self.plus.x, self.plus.y, right - self.plus.x, h),
            track: Rect::new(self.track.x, self.track.y, self.track.w, h),
        }
    }

    /// The x of the rule's first pixel and its width, where the touch
    /// recognizer reads positions from.
    const fn rule(&self) -> (i16, i16) {
        let inset = app_core::touch::LIGHT_TRACK_INSET_PX;
        if self.track.w > inset * 2 {
            (
                (self.track.x + inset) as i16,
                (self.track.w - inset * 2) as i16,
            )
        } else {
            (self.track.x as i16, self.track.w as i16)
        }
    }
}

#[derive(Clone, Copy)]
struct ReadingHubLayout {
    portrait: bool,
    card: Rect,
    header_info: Rect,
    close: Rect,
    progress_band: Rect,
    prev_chapter: Rect,
    next_chapter: Rect,
    actions: [Rect; 4],
    /// The light section, then its brightness and warmth rows.
    light: Option<(Rect, [HubLightRow; 2])>,
}

impl ReadingHubLayout {
    const HEADER_H: u16 = 56;
    const CHAPTER_H: u16 = 56;
    const ACTION_H_PORTRAIT: u16 = 60;
    const ACTION_H_LANDSCAPE: u16 = 56;
    const LIGHT_ROW_H: u16 = 56;
    const LIGHT_END_W: u16 = 64;
    const CLOSE_W: u16 = 96;

    const fn for_frame(fw: u16, fh: u16, show_light_rows: bool) -> Self {
        let portrait = fw < fh;
        let card_w = if portrait {
            let avail = fw.saturating_sub(32);
            if avail < 496 {
                avail
            } else {
                496
            }
        } else {
            let avail = fw.saturating_sub(48);
            if avail < 752 {
                avail
            } else {
                752
            }
        };
        let x0 = (fw.saturating_sub(card_w)) / 2;
        let progress_h: u16 = if portrait { 92 } else { 64 };
        let action_h = if portrait {
            Self::ACTION_H_PORTRAIT
        } else {
            Self::ACTION_H_LANDSCAPE
        };
        let actions_h: u16 = if portrait { action_h * 2 } else { action_h };
        // Portrait stacks the two rows, and landscape sets them side by side.
        let light_h: u16 = if !show_light_rows {
            0
        } else if portrait {
            Self::LIGHT_ROW_H * 2
        } else {
            Self::LIGHT_ROW_H
        };
        let card_h = Self::HEADER_H + progress_h + Self::CHAPTER_H + actions_h + light_h;
        let bottom_margin: u16 = if portrait { 28 } else { 16 };
        let top = fh.saturating_sub(bottom_margin + card_h);

        let card = Rect::new(x0, top, card_w, card_h);
        let close_w = if Self::CLOSE_W < card_w {
            Self::CLOSE_W
        } else {
            card_w / 2
        };
        let header_info = Rect::new(x0, top, card_w - close_w, Self::HEADER_H);
        let close = Rect::new(x0 + card_w - close_w, top, close_w, Self::HEADER_H);

        let progress_top = top + Self::HEADER_H;
        let progress_band = Rect::new(x0, progress_top, card_w, progress_h);

        let chapter_top = progress_top + progress_h;
        let half_w = card_w / 2;
        let prev_chapter = Rect::new(x0, chapter_top, half_w, Self::CHAPTER_H);
        let next_chapter = Rect::new(x0 + half_w, chapter_top, card_w - half_w, Self::CHAPTER_H);

        let actions_top = chapter_top + Self::CHAPTER_H;
        let actions = if portrait {
            [
                Rect::new(x0, actions_top, half_w, action_h),
                Rect::new(x0 + half_w, actions_top, card_w - half_w, action_h),
                Rect::new(x0, actions_top + action_h, half_w, action_h),
                Rect::new(
                    x0 + half_w,
                    actions_top + action_h,
                    card_w - half_w,
                    action_h,
                ),
            ]
        } else {
            let c0 = x0;
            let c1 = x0 + card_w / 4;
            let c2 = x0 + card_w / 2;
            let c3 = x0 + (card_w * 3) / 4;
            let c4 = x0 + card_w;
            [
                Rect::new(c0, actions_top, c1 - c0, action_h),
                Rect::new(c1, actions_top, c2 - c1, action_h),
                Rect::new(c2, actions_top, c3 - c2, action_h),
                Rect::new(c3, actions_top, c4 - c3, action_h),
            ]
        };
        let light = if show_light_rows {
            let light_top = actions_top + actions_h;
            let section = Rect::new(x0, light_top, card_w, light_h);
            let (brightness, warmth) = if portrait {
                (
                    Rect::new(x0, light_top, card_w, Self::LIGHT_ROW_H),
                    Rect::new(x0, light_top + Self::LIGHT_ROW_H, card_w, Self::LIGHT_ROW_H),
                )
            } else {
                (
                    Rect::new(x0, light_top, half_w, Self::LIGHT_ROW_H),
                    Rect::new(x0 + half_w, light_top, card_w - half_w, Self::LIGHT_ROW_H),
                )
            };
            Some((
                section,
                [
                    HubLightRow::in_band(brightness),
                    HubLightRow::in_band(warmth),
                ],
            ))
        } else {
            None
        };

        Self {
            portrait,
            card,
            header_info,
            close,
            progress_band,
            prev_chapter,
            next_chapter,
            actions,
            light,
        }
    }
}

/// The height of the knob that marks a light track's value.
const LIGHT_KNOB_H: i16 = 17;
/// The width of that knob.
const LIGHT_KNOB_W: i16 = 5;

/// The length of each stroke of a hub light row's minus and plus.
const LIGHT_SIGN_LEN: u16 = 15;

/// Draw a minus or plus of a hub light row, dimmed at the end of its track.
fn draw_hub_light_end(fb: &mut Framebuffer, rect: Rect, plus: bool, enabled: bool) {
    let cx = rect.x + rect.w / 2;
    let cy = rect.y + rect.h / 2;
    let half = LIGHT_SIGN_LEN / 2;
    let sign = Rect::new(
        cx.saturating_sub(half),
        cy.saturating_sub(half),
        LIGHT_SIGN_LEN,
        LIGHT_SIGN_LEN,
    );
    fill_rect(fb, Rect::new(sign.x, cy - 1, LIGHT_SIGN_LEN, 2), false);
    if plus {
        fill_rect(fb, Rect::new(cx - 1, sign.y, 2, LIGHT_SIGN_LEN), false);
    }
    if !enabled {
        mute_rect(fb, sign);
    }
}

/// Draw one light row: its name and value over a rule, with a knob at the
/// value and a fill up to it.
fn draw_hub_light_row(
    fb: &mut Framebuffer,
    row: &HubLightRow,
    name: &str,
    value_label: &str,
    level: u8,
) {
    let small = literata_small(FontStyle::Regular);
    let (rule_x, rule_w) = row.rule();
    let top = row.band.y as i16;
    let text_y = top + 23;
    ls_caps(fb, small, name, rule_x, text_y, 2);
    let value_w = measure_text(small, value_label) as i16;
    draw_text(
        fb,
        small,
        value_label,
        rule_x + rule_w - value_w,
        text_y,
        false,
    );

    let rule_y = top + 40;
    hline(fb, rule_x, rule_y, rule_w);
    let permille = i32::from(app_core::touch::light_level_permille(level));
    let knob_x = rule_x + ((i32::from(rule_w - 1) * permille) / 1000) as i16;
    let fill_w = knob_x - rule_x;
    if fill_w > 0 {
        fill_rect(
            fb,
            Rect::new(rule_x as u16, (rule_y - 1) as u16, fill_w as u16, 3),
            false,
        );
    }
    fill_rect(
        fb,
        Rect::new(
            (knob_x - LIGHT_KNOB_W / 2).max(row.track.x as i16) as u16,
            (rule_y - LIGHT_KNOB_H / 2) as u16,
            LIGHT_KNOB_W as u16,
            LIGHT_KNOB_H as u16,
        ),
        false,
    );

    draw_hub_light_end(fb, row.minus, false, level > 0);
    draw_hub_light_end(fb, row.plus, true, level < 100);
}

fn mute_rect(fb: &mut Framebuffer, rect: Rect) {
    let x_end = (rect.x + rect.w) as usize;
    let y_end = (rect.y + rect.h) as usize;
    for y in rect.y as usize..y_end {
        for x in rect.x as usize..x_end {
            if (x + y).is_multiple_of(2) {
                fb.set_pixel(x, y, true);
            }
        }
    }
}

fn draw_indeterminate_track(fb: &mut Framebuffer, x: i16, y: i16, w: i16) {
    if w <= 0 {
        return;
    }
    let mut cur = x;
    let end = x + w;
    while cur < end {
        let seg = (end - cur).min(6);
        fill_rect(fb, Rect::new(cur as u16, y as u16, seg as u16, 1), false);
        cur += 12;
    }
}

/// How far a chapter tick reaches above and below the progress rule. The
/// fill is 3 px tall, so a tick shows 2 px clear of it on both sides.
const CHAPTER_TICK_REACH: i16 = 3;
/// The least distance in pixels between two ticks, and between a tick and
/// either end of the rule. A closer tick is left out.
const CHAPTER_TICK_MIN_GAP: i16 = 4;

/// Mark chapter breaks on a progress rule drawn at `(x, y)` over `w` pixels.
/// `ticks` is ascending permille, placed with [`progress_rule`]'s rounding.
fn draw_chapter_ticks(fb: &mut Framebuffer, x: i16, y: i16, w: i16, ticks: &[u16]) {
    if w <= 0 {
        return;
    }
    let end = x + w;
    let mut last = x;
    for &permille in ticks {
        let at = x + ((w as i32 * i32::from(permille.min(1000))) / 1000) as i16;
        if at - last < CHAPTER_TICK_MIN_GAP || end - at < CHAPTER_TICK_MIN_GAP {
            continue;
        }
        fill_rect(
            fb,
            Rect::new(
                at as u16,
                (y - CHAPTER_TICK_REACH).max(0) as u16,
                1,
                (CHAPTER_TICK_REACH * 2 + 1) as u16,
            ),
            false,
        );
        last = at;
    }
}

fn draw_centered_small_caps_control(
    fb: &mut Framebuffer,
    rect: Rect,
    prefix: &str,
    caps_label: &str,
    suffix: &str,
    enabled: bool,
) {
    let small = literata_small(FontStyle::Regular);
    let prefix_w = measure_text(small, prefix) as i16;
    let caps_w = ls_width(small, caps_label, 2);
    let suffix_w = measure_text(small, suffix) as i16;
    let total_w = prefix_w + caps_w + suffix_w;
    let cx = rect.x as i16 + (rect.w as i16) / 2;
    let x0 = cx - total_w / 2;
    let baseline = rect.y as i16 + 35;

    let mut cursor = x0;
    if !prefix.is_empty() {
        cursor = draw_text(fb, small, prefix, cursor, baseline, false);
    }
    ls_caps(fb, small, caps_label, cursor, baseline, 2);
    cursor += caps_w;
    if !suffix.is_empty() {
        draw_text(fb, small, suffix, cursor, baseline, false);
    }
    if !enabled {
        mute_rect(
            fb,
            Rect::new(
                (x0 - 2).max(rect.x as i16 + 2) as u16,
                rect.y + 8,
                (total_w + 4).min(rect.w as i16 - 4).max(0) as u16,
                rect.h.saturating_sub(16),
            ),
        );
    }
}

pub(crate) fn render_reading_hub(
    fb: &mut Framebuffer,
    request: RenderRequest,
    hub: &ReadingHubModel<'_>,
) {
    if !request.reading_overlay.is_touch_hub() {
        return;
    }
    let layout = ReadingHubLayout::for_frame(
        fb.frame_width() as u16,
        fb.frame_height() as u16,
        hub_shows_light_rows(request),
    );
    let card = layout.card;
    let x0 = card.x as i16;
    let y0 = card.y as i16;
    let w = card.w as i16;
    let h = card.h as i16;
    let x1 = x0 + w;
    let y1 = y0 + h;

    // Opaque white card with 2px Imprint border.
    fill_rect(fb, card, true);
    for (bx, by, bw, bh) in [
        (x0, y0, w, 2),
        (x0, y1 - 2, w, 2),
        (x0, y0, 2, h),
        (x1 - 2, y0, 2, h),
    ] {
        fill_rect(
            fb,
            Rect::new(bx as u16, by as u16, bw as u16, bh as u16),
            false,
        );
    }

    let small = literata_small(FontStyle::Regular);
    let bold = literata(FontStyle::Bold);
    let italic = literata_small(FontStyle::Italic);

    // 1. Header row: truncated book title + battery on left, Close button on right.
    let mut bat_buf = [0u8; 8];
    let mut bat_cur = 0;
    push_usize(
        &mut bat_buf,
        &mut bat_cur,
        usize::from(request.battery_percent.min(100)),
    );
    push_str(&mut bat_buf, &mut bat_cur, "%");
    let bat_label = text_in(&bat_buf, bat_cur);
    let bat_w = measure_text(small, bat_label) as i16;
    let bat_x = layout.close.x as i16 - 16 - bat_w;
    draw_text(fb, small, bat_label, bat_x, y0 + 35, false);

    // The time sits beside the battery. A clock that has not been set
    // shows nothing here. The Clock row in Settings shows that it is unset.
    let mut clock_buf = [0u8; 8];
    let info_x = match request.clock.minute_of_day() {
        Some(minute_of_day) => {
            let clock_label = format_clock(minute_of_day, request.clock_format, &mut clock_buf);
            let clock_x = bat_x - 16 - measure_text(small, clock_label) as i16;
            draw_text(fb, small, clock_label, clock_x, y0 + 35, false);
            clock_x
        }
        None => bat_x,
    };

    let title = if hub.book_title.is_empty() {
        "Untitled"
    } else {
        hub.book_title
    };
    let title_x = x0 + 20;
    let title_max_w = (info_x - 14 - title_x).max(24) as usize;
    draw_end_truncated(fb, bold, title, title_x, y0 + 36, title_max_w);

    fill_rect(
        fb,
        Rect::new(layout.close.x, (y0 + 10) as u16, 1, 36),
        false,
    );
    draw_centered_small_caps_control(fb, layout.close, "", "close", "", true);
    hline(fb, x0 + 16, layout.progress_band.y as i16, w - 32);

    // 2. Chapter label, truthful progress text, and non-interactive track.
    let prog_top = layout.progress_band.y as i16;
    let pad_x = 20i16;
    let inner_w = (w - pad_x * 2).max(40);

    let mut ch_buf = [0u8; 32];
    let ch_text = if hub.place_pending {
        "Resolving chapter\u{2026}"
    } else if !hub.chapter_title.is_empty() {
        hub.chapter_title
    } else {
        let mut c = 0;
        push_str(&mut ch_buf, &mut c, "Chapter ");
        push_usize(&mut ch_buf, &mut c, usize::from(hub.chapter_index) + 1);
        text_in(&ch_buf, c)
    };
    let mut prog_buf = [0u8; 96];
    let prog_text = format_reading_hub_progress(hub, &mut prog_buf);

    let track_y = if layout.portrait {
        let ch_y = prog_top + 26;
        let prog_y = ch_y + 24;
        draw_end_truncated(fb, italic, ch_text, x0 + pad_x, ch_y, inner_w as usize);
        draw_end_truncated(fb, small, prog_text, x0 + pad_x, prog_y, inner_w as usize);
        prog_y + 20
    } else {
        let text_y = prog_top + 26;
        let prog_max_w = (inner_w / 2).max(120);
        let prog_shown = fit_text(small, prog_text, prog_max_w as u16);
        let prog_w = measure_text(small, prog_shown) as i16;
        let prog_x = x1 - pad_x - prog_w;
        draw_text(fb, small, prog_shown, prog_x, text_y, false);
        let ch_max_w = (prog_x - 16 - (x0 + pad_x)).max(40) as usize;
        draw_end_truncated(fb, italic, ch_text, x0 + pad_x, text_y, ch_max_w);
        prog_top + 46
    };

    if !hub.place_pending {
        if let (Some(cur), Some(tot)) = (hub.page_current, hub.page_total) {
            if tot > 0 {
                let permille = ((cur.min(tot) as u64 * 1000) / tot as u64).min(1000) as u16;
                progress_rule(fb, x0 + pad_x, track_y, inner_w, permille);
                // Ticks mark pages, so the chapter-count rule and the
                // indeterminate track below get none.
                draw_chapter_ticks(
                    fb,
                    x0 + pad_x,
                    track_y,
                    inner_w,
                    hub.chapter_ticks.as_slice(),
                );
            } else {
                draw_indeterminate_track(fb, x0 + pad_x, track_y, inner_w);
            }
        } else if let Some(total) = hub
            .chapter_count
            .filter(|&t| t > 1 && hub.chapter_index < t)
        {
            let permille =
                (((u64::from(hub.chapter_index) + 1) * 1000) / u64::from(total)).min(1000) as u16;
            progress_rule(fb, x0 + pad_x, track_y, inner_w, permille);
        } else {
            draw_indeterminate_track(fb, x0 + pad_x, track_y, inner_w);
        }
    } else {
        draw_indeterminate_track(fb, x0 + pad_x, track_y, inner_w);
    }

    hline(fb, x0 + 16, layout.prev_chapter.y as i16, w - 32);

    // 3. Chapter navigation row: <- PREV CHAPTER | NEXT CHAPTER ->
    draw_centered_small_caps_control(
        fb,
        layout.prev_chapter,
        "\u{2190} ",
        "prev chapter",
        "",
        hub.can_prev_chapter,
    );
    fill_rect(
        fb,
        Rect::new(layout.next_chapter.x, layout.prev_chapter.y + 12, 1, 32),
        false,
    );
    draw_centered_small_caps_control(
        fb,
        layout.next_chapter,
        "",
        "next chapter",
        " \u{2192}",
        hub.can_next_chapter,
    );

    hline(fb, x0 + 16, layout.actions[0].y as i16, w - 32);

    // 4. Primary navigation actions: Library | Contents | Aa | Home
    draw_centered_small_caps_control(fb, layout.actions[0], "", "library", "", true);
    draw_centered_small_caps_control(fb, layout.actions[1], "", "contents", "", true);

    let aa_enabled = request.touch_reading_hub.reading_surface_usable();
    let aa_rect = layout.actions[2];
    let aa_font = literata(FontStyle::Regular);
    let aa_w = measure_text(aa_font, "Aa") as i16;
    let aa_x = aa_rect.x as i16 + (aa_rect.w as i16 - aa_w) / 2;
    let aa_y = aa_rect.y as i16 + (aa_rect.h as i16 + 16) / 2;
    draw_text(fb, aa_font, "Aa", aa_x, aa_y, false);
    if !aa_enabled {
        mute_rect(
            fb,
            Rect::new(
                (aa_x - 2).max(aa_rect.x as i16 + 2) as u16,
                aa_rect.y + 10,
                (aa_w + 4).min(aa_rect.w as i16 - 4).max(0) as u16,
                aa_rect.h.saturating_sub(20),
            ),
        );
    }

    draw_centered_small_caps_control(fb, layout.actions[3], "", "home", "", true);

    if layout.portrait {
        hline(fb, x0 + 16, layout.actions[2].y as i16, w - 32);
        fill_rect(
            fb,
            Rect::new(layout.actions[1].x, layout.actions[0].y + 12, 1, 36),
            false,
        );
        fill_rect(
            fb,
            Rect::new(layout.actions[3].x, layout.actions[2].y + 12, 1, 36),
            false,
        );
    } else {
        for idx in 1..4 {
            fill_rect(
                fb,
                Rect::new(layout.actions[idx].x, layout.actions[0].y + 12, 1, 36),
                false,
            );
        }
    }

    // 5. Brightness and warmth: minus, a track to drag, and plus.
    if let Some((section, [brightness, warmth])) = layout.light {
        hline(fb, x0 + 16, section.y as i16, w - 32);
        if layout.portrait {
            hline(fb, x0 + 16, warmth.band.y as i16, w - 32);
        } else {
            fill_rect(
                fb,
                Rect::new(warmth.band.x, section.y + 12, 1, section.h - 24),
                false,
            );
        }
        let mut buf = [0u8; 8];
        let level = request.frontlight_brightness.min(100);
        draw_hub_light_row(
            fb,
            &brightness,
            "brightness",
            frontlight_brightness_label(level, &mut buf),
            level,
        );
        let level = request.frontlight_warmth.min(100);
        draw_hub_light_row(
            fb,
            &warmth,
            "warmth",
            frontlight_warmth_label(level, &mut buf),
            level,
        );
    }
}

const TYPE_SHEET_KEYS: [SettingKey; 6] = [
    SettingKey::FontFamily,
    SettingKey::FontSize,
    SettingKey::FontWeight,
    SettingKey::LineSpacing,
    SettingKey::Alignment,
    SettingKey::Margins,
];

#[derive(Clone, Copy)]
struct ReadingTypeSheetLayout {
    portrait: bool,
    card: Rect,
    close: Rect,
    rows_top: u16,
    row_h: u16,
    controls: [Rect; 6],
    /// The link to Settings, in the header left of Close.
    settings: Rect,
}

impl ReadingTypeSheetLayout {
    const HEADER_H: u16 = 56;
    const CLOSE_W: u16 = 96;
    const HEADER_SETTINGS_W: u16 = 152;
    const PORTRAIT_ROWS: u16 = TYPE_SHEET_KEYS.len() as u16;
    const CTRL_H: u16 = 56;
    const PORTRAIT_ROW_H: u16 = 64;
    const LANDSCAPE_ROW_H: u16 = 101;

    const fn landscape_cell_rect(rows_top: u16, col_x: u16, col_end: u16, row: u16) -> Rect {
        let cw = col_end.saturating_sub(col_x);
        let cy = rows_top + row * Self::LANDSCAPE_ROW_H;
        Rect::new(col_x + 12, cy + 36, cw.saturating_sub(24), Self::CTRL_H)
    }

    const fn for_frame(fw: u16, fh: u16) -> Self {
        let portrait = fw < fh;
        let card_w = if portrait {
            let avail = fw.saturating_sub(32);
            if avail < 496 {
                avail
            } else {
                496
            }
        } else {
            let avail = fw.saturating_sub(48);
            if avail < 752 {
                avail
            } else {
                752
            }
        };
        let x0 = (fw.saturating_sub(card_w)) / 2;
        let card_h: u16 = if portrait {
            Self::HEADER_H + Self::PORTRAIT_ROW_H * Self::PORTRAIT_ROWS
        } else {
            Self::HEADER_H + Self::LANDSCAPE_ROW_H * 2
        };
        let bottom_margin: u16 = 16;
        let top = fh.saturating_sub(bottom_margin + card_h);
        let card = Rect::new(x0, top, card_w, card_h);
        let close_w = if Self::CLOSE_W < card_w {
            Self::CLOSE_W
        } else {
            card_w / 2
        };
        let close = Rect::new(x0 + card_w - close_w, top, close_w, Self::HEADER_H);
        let settings_w = if Self::HEADER_SETTINGS_W < close.x - x0 {
            Self::HEADER_SETTINGS_W
        } else {
            (close.x - x0) / 2
        };
        let settings = Rect::new(close.x - settings_w, top, settings_w, Self::HEADER_H);
        let rows_top = top + Self::HEADER_H;

        if portrait {
            let ctrl_x = x0 + 158;
            let ctrl_w = card_w.saturating_sub(174);
            let controls = [
                Rect::new(ctrl_x, rows_top + 4, ctrl_w, Self::CTRL_H),
                Rect::new(
                    ctrl_x,
                    rows_top + Self::PORTRAIT_ROW_H + 4,
                    ctrl_w,
                    Self::CTRL_H,
                ),
                Rect::new(
                    ctrl_x,
                    rows_top + Self::PORTRAIT_ROW_H * 2 + 4,
                    ctrl_w,
                    Self::CTRL_H,
                ),
                Rect::new(
                    ctrl_x,
                    rows_top + Self::PORTRAIT_ROW_H * 3 + 4,
                    ctrl_w,
                    Self::CTRL_H,
                ),
                Rect::new(
                    ctrl_x,
                    rows_top + Self::PORTRAIT_ROW_H * 4 + 4,
                    ctrl_w,
                    Self::CTRL_H,
                ),
                Rect::new(
                    ctrl_x,
                    rows_top + Self::PORTRAIT_ROW_H * 5 + 4,
                    ctrl_w,
                    Self::CTRL_H,
                ),
            ];
            Self {
                portrait,
                card,
                close,
                rows_top,
                row_h: Self::PORTRAIT_ROW_H,
                controls,
                settings,
            }
        } else {
            let c0 = x0;
            let c1 = x0 + card_w / 3;
            let c2 = x0 + (card_w * 2) / 3;
            let c3 = x0 + card_w;
            let controls = [
                Self::landscape_cell_rect(rows_top, c0, c1, 0),
                Self::landscape_cell_rect(rows_top, c1, c2, 0),
                Self::landscape_cell_rect(rows_top, c2, c3, 0),
                Self::landscape_cell_rect(rows_top, c0, c1, 1),
                Self::landscape_cell_rect(rows_top, c1, c2, 1),
                Self::landscape_cell_rect(rows_top, c2, c3, 1),
            ];
            Self {
                portrait,
                card,
                close,
                rows_top,
                row_h: Self::LANDSCAPE_ROW_H,
                controls,
                settings,
            }
        }
    }
}

/// Top Y coordinate (in logical frame pixels) of the `TouchTypeSheet` card
/// for `orientation`, leaving the region `0..card_top` visible above the sheet.
pub fn reading_type_sheet_card_top(orientation: DisplayOrientation) -> u16 {
    let frame = TouchLayout::for_orientation(crate::app_render::ui_orientation(orientation));
    ReadingTypeSheetLayout::for_frame(frame.frame_width as u16, frame.frame_height as u16)
        .card
        .y
}

/// Draw the note in the middle of the page while the book is laid out again
/// in the type the closed sheet chose.
pub fn draw_type_relayout_notice(fb: &mut Framebuffer) {
    let notice = "Repaginating book\u{2026}";
    let font = literata_small(FontStyle::Italic);
    let text_w = measure_text(font, notice);
    let pill_w = (text_w + 28).min((fb.frame_width() as u16).saturating_sub(32));
    let pill_h = 34u16;
    let pill_x = ((fb.frame_width() as u16).saturating_sub(pill_w)) / 2;
    let pill_y = (fb.frame_height() as u16).saturating_sub(pill_h) / 2;
    let rect = Rect::new(pill_x, pill_y, pill_w, pill_h);
    fill_rect(fb, rect, true);
    fill_rect(fb, Rect::new(pill_x, pill_y, pill_w, 1), false);
    fill_rect(fb, Rect::new(pill_x, pill_y + pill_h - 1, pill_w, 1), false);
    fill_rect(fb, Rect::new(pill_x, pill_y, 1, pill_h), false);
    fill_rect(fb, Rect::new(pill_x + pill_w - 1, pill_y, 1, pill_h), false);
    let tx = pill_x as i16 + (pill_w as i16 - text_w as i16) / 2;
    let ty = pill_y as i16 + (pill_h as i16 + font.baseline as i16) / 2 - 2;
    draw_text(fb, font, notice, tx, ty, false);
}

fn render_or_map_type_sheet_control(
    fb: Option<&mut Framebuffer>,
    request: RenderRequest,
    custom_font_name: &str,
    swallow_inactive: bool,
    key: SettingKey,
    rect: Rect,
    hit_map: &mut Option<&mut HitMap>,
) {
    match key {
        SettingKey::FontFamily => {
            let packs = font_pack_steps(request.custom_font_available, request.font_pack_count);
            let (prev, next) = typeface_neighbors(request.font_family, request.font_pack, packs);
            let label = font_family_label(request.font_family, custom_font_name);
            draw_stepper_impl(
                fb,
                rect,
                label,
                StepperEnds::choices(key, prev, next, |value| value),
                true,
                swallow_inactive,
                hit_map,
            );
        }
        SettingKey::FontSize => {
            draw_font_size_picker_impl(fb, rect, request.font_size, swallow_inactive, hit_map);
        }
        SettingKey::FontWeight => {
            let options = [
                (
                    "Regular",
                    SettingValue::FontWeight(FontWeight::Normal),
                    request.font_weight == FontWeight::Normal,
                ),
                (
                    "Heavier",
                    SettingValue::FontWeight(FontWeight::Heavy),
                    request.font_weight == FontWeight::Heavy,
                ),
            ];
            draw_segments_impl(fb, rect, key, &options, swallow_inactive, hit_map);
        }
        SettingKey::LineSpacing => {
            draw_line_spacing_picker_impl(
                fb,
                rect,
                request.line_spacing,
                swallow_inactive,
                hit_map,
            );
        }
        SettingKey::Alignment => {
            let options = [
                (
                    "Justified",
                    SettingValue::Alignment(Alignment::Justified),
                    request.alignment == Alignment::Justified,
                ),
                (
                    "Left",
                    SettingValue::Alignment(Alignment::Left),
                    request.alignment == Alignment::Left,
                ),
            ];
            draw_segments_impl(fb, rect, key, &options, swallow_inactive, hit_map);
        }
        SettingKey::Margins => {
            let options = margins_options(request.margins);
            draw_segments_impl(fb, rect, key, &options, swallow_inactive, hit_map);
        }
        _ => {}
    }
}

pub(crate) fn render_reading_type_sheet(
    fb: &mut Framebuffer,
    request: RenderRequest,
    hub: &ReadingHubModel<'_>,
) {
    if !request.reading_overlay.is_touch_type_sheet() {
        return;
    }
    let layout =
        ReadingTypeSheetLayout::for_frame(fb.frame_width() as u16, fb.frame_height() as u16);
    let card = layout.card;
    let x0 = card.x as i16;
    let y0 = card.y as i16;
    let w = card.w as i16;
    let h = card.h as i16;
    let x1 = x0 + w;
    let y1 = y0 + h;

    // Opaque white card with 2px Imprint border.
    fill_rect(fb, card, true);
    for (bx, by, bw, bh) in [
        (x0, y0, w, 2),
        (x0, y1 - 2, w, 2),
        (x0, y0, 2, h),
        (x1 - 2, y0, 2, h),
    ] {
        fill_rect(
            fb,
            Rect::new(bx as u16, by as u16, bw as u16, bh as u16),
            false,
        );
    }

    let header_font = literata(FontStyle::Bold);
    let label_font = if layout.portrait {
        literata(FontStyle::Regular)
    } else {
        literata_small(FontStyle::Regular)
    };
    let title_max_w = (layout.settings.x as i16 - 14 - (x0 + 20)).max(24) as usize;
    draw_end_truncated(fb, header_font, "Type", x0 + 20, y0 + 36, title_max_w);

    fill_rect(
        fb,
        Rect::new(layout.close.x, (y0 + 10) as u16, 1, 36),
        false,
    );
    draw_centered_small_caps_control(fb, layout.close, "", "close", "", true);
    hline(fb, x0 + 16, layout.rows_top as i16, w - 32);

    let mut no_map = None;
    for (idx, key) in TYPE_SHEET_KEYS.iter().copied().enumerate() {
        let ctrl_rect = layout.controls[idx];
        let label = setting_row_label(key);
        if layout.portrait {
            let row_y = layout.rows_top as i16 + (idx as i16) * (layout.row_h as i16);
            draw_end_truncated(fb, label_font, label, x0 + 16, row_y + 40, 134);
        } else {
            let col = idx % 3;
            let row = idx / 3;
            let col_x = match col {
                0 => x0,
                1 => x0 + w / 3,
                _ => x0 + (w * 2) / 3,
            };
            let cell_y = layout.rows_top as i16 + (row as i16) * (layout.row_h as i16);
            draw_text(fb, label_font, label, col_x + 14, cell_y + 24, false);
        }
        render_or_map_type_sheet_control(
            Some(fb),
            request,
            hub.custom_font_name,
            false,
            key,
            ctrl_rect,
            &mut no_map,
        );
    }

    fill_rect(
        fb,
        Rect::new(layout.settings.x, (y0 + 10) as u16, 1, 36),
        false,
    );
    draw_centered_small_caps_control(fb, layout.settings, "", "settings", " \u{2192}", true);
}

pub(crate) fn populate_reading_hit_map(
    request: RenderRequest,
    hub: &ReadingHubModel<'_>,
    hit_map: &mut HitMap,
) {
    let layout =
        TouchLayout::for_orientation(crate::app_render::ui_orientation(request.orientation));
    let fw = layout.frame_width as u16;
    let fh = layout.frame_height as u16;

    if request.reading_overlay.is_touch_hub() {
        let hub_layout = ReadingHubLayout::for_frame(fw, fh, hub_shows_light_rows(request));
        hit_map.reset(
            request.orientation,
            AppView::Reading,
            TouchModal::ReadingSheet,
        );
        hit_map.push(HitTarget::swallow(hub_layout.header_info));
        hit_map.push(HitTarget::tap_only(
            hub_layout.close,
            UiAction::DismissReadingOverlay,
        ));
        hit_map.push(HitTarget::swallow(hub_layout.progress_band));
        hit_map.push(if hub.can_prev_chapter {
            HitTarget::tap_only(hub_layout.prev_chapter, UiAction::ChapterPrev)
        } else {
            HitTarget::swallow(hub_layout.prev_chapter)
        });
        hit_map.push(if hub.can_next_chapter {
            HitTarget::tap_only(hub_layout.next_chapter, UiAction::ChapterNext)
        } else {
            HitTarget::swallow(hub_layout.next_chapter)
        });
        hit_map.push(HitTarget::tap_only(
            hub_layout.actions[0],
            UiAction::OpenView(AppView::Library),
        ));
        hit_map.push(HitTarget::tap_only(
            hub_layout.actions[1],
            UiAction::OpenView(AppView::Chapters),
        ));
        hit_map.push(if request.touch_reading_hub.reading_surface_usable() {
            HitTarget::tap_only(
                hub_layout.actions[2],
                UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
            )
        } else {
            HitTarget::swallow(hub_layout.actions[2])
        });
        hit_map.push(HitTarget::tap_only(hub_layout.actions[3], UiAction::Home));
        // The ends and the track of each row tile the light section and the
        // margin under and beside it, so no tap there falls through to the
        // dismiss.
        if let Some((_, rows)) = hub_layout.light {
            let levels = [request.frontlight_brightness, request.frontlight_warmth];
            for (idx, row) in rows.iter().enumerate() {
                let row = row.reach(hub_layout.card, fw, fh);
                let warmth = idx == 1;
                let level = levels[idx].min(100);
                for (bounds, up, live) in
                    [(row.minus, false, level > 0), (row.plus, true, level < 100)]
                {
                    hit_map.push(if live {
                        HitTarget::tap_only(bounds, UiAction::StepFrontlight { warmth, up })
                    } else {
                        HitTarget::swallow(bounds)
                    });
                }
                hit_map.push_light_track(warmth, row.track);
            }
        }

        hit_map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
        hit_map.set_swipe(SwipePolicy::READING_HUB);
        return;
    }

    if request.reading_overlay.is_touch_type_sheet() {
        let sheet_layout = ReadingTypeSheetLayout::for_frame(fw, fh);
        hit_map.reset(request.orientation, AppView::Reading, TouchModal::TypeSheet);
        hit_map.push(HitTarget::tap_only(
            sheet_layout.close,
            UiAction::DismissReadingOverlay,
        ));
        let card = sheet_layout.card;
        let rows_top = sheet_layout.rows_top;
        hit_map.push(HitTarget::swallow(Rect::new(
            card.x,
            card.y,
            sheet_layout.settings.x.saturating_sub(card.x),
            ReadingTypeSheetLayout::HEADER_H,
        )));
        let mut map_opt = Some(hit_map);
        if sheet_layout.portrait {
            let ctrl_x = sheet_layout.controls[0].x;
            let ctrl_w = sheet_layout.controls[0].w;
            let rows_h =
                ReadingTypeSheetLayout::PORTRAIT_ROW_H * ReadingTypeSheetLayout::PORTRAIT_ROWS;
            let last = TYPE_SHEET_KEYS.len() - 1;
            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(
                    card.x,
                    rows_top,
                    ctrl_x.saturating_sub(card.x),
                    rows_h,
                )),
            );
            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(
                    ctrl_x + ctrl_w,
                    rows_top,
                    (card.x + card.w).saturating_sub(ctrl_x + ctrl_w),
                    rows_h,
                )),
            );
            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(ctrl_x, rows_top, ctrl_w, 4)),
            );
            for (idx, key) in TYPE_SHEET_KEYS.iter().copied().enumerate() {
                render_or_map_type_sheet_control(
                    None,
                    request,
                    hub.custom_font_name,
                    true,
                    key,
                    sheet_layout.controls[idx],
                    &mut map_opt,
                );
                if idx < last {
                    push_target(
                        &mut map_opt,
                        HitTarget::swallow(Rect::new(
                            ctrl_x,
                            sheet_layout.controls[idx].y + ReadingTypeSheetLayout::CTRL_H,
                            ctrl_w,
                            ReadingTypeSheetLayout::PORTRAIT_ROW_H - ReadingTypeSheetLayout::CTRL_H,
                        )),
                    );
                }
            }
            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(
                    ctrl_x,
                    sheet_layout.controls[last].y + ReadingTypeSheetLayout::CTRL_H,
                    ctrl_w,
                    ReadingTypeSheetLayout::PORTRAIT_ROW_H - 4 - ReadingTypeSheetLayout::CTRL_H,
                )),
            );
        } else {
            let c0 = card.x;
            let c1 = card.x + card.w / 3;
            let c2 = card.x + (card.w * 2) / 3;
            let c3 = card.x + card.w;
            let row0_ctrl_y = rows_top + 36;
            let row1_ctrl_y = rows_top + ReadingTypeSheetLayout::LANDSCAPE_ROW_H + 36;

            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(card.x, rows_top, card.w, 36)),
            );
            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(
                    c0,
                    row0_ctrl_y,
                    12,
                    ReadingTypeSheetLayout::CTRL_H,
                )),
            );
            for (idx, key) in TYPE_SHEET_KEYS[..3].iter().copied().enumerate() {
                render_or_map_type_sheet_control(
                    None,
                    request,
                    hub.custom_font_name,
                    true,
                    key,
                    sheet_layout.controls[idx],
                    &mut map_opt,
                );
                let gutter_x = match idx {
                    0 => c1 - 12,
                    1 => c2 - 12,
                    _ => c3 - 12,
                };
                let gutter_w = if idx < 2 { 24 } else { 12 };
                push_target(
                    &mut map_opt,
                    HitTarget::swallow(Rect::new(
                        gutter_x,
                        row0_ctrl_y,
                        gutter_w,
                        ReadingTypeSheetLayout::CTRL_H,
                    )),
                );
            }

            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(
                    card.x,
                    row0_ctrl_y + ReadingTypeSheetLayout::CTRL_H,
                    card.w,
                    ReadingTypeSheetLayout::LANDSCAPE_ROW_H - ReadingTypeSheetLayout::CTRL_H,
                )),
            );

            push_target(
                &mut map_opt,
                HitTarget::swallow(Rect::new(
                    c0,
                    row1_ctrl_y,
                    12,
                    ReadingTypeSheetLayout::CTRL_H,
                )),
            );
            for (offset, key) in TYPE_SHEET_KEYS[3..].iter().copied().enumerate() {
                let idx = 3 + offset;
                render_or_map_type_sheet_control(
                    None,
                    request,
                    hub.custom_font_name,
                    true,
                    key,
                    sheet_layout.controls[idx],
                    &mut map_opt,
                );
                // The last cell ends at the card edge, covered below.
                if offset < 2 {
                    let gutter_x = if offset == 0 { c1 - 12 } else { c2 - 12 };
                    push_target(
                        &mut map_opt,
                        HitTarget::swallow(Rect::new(
                            gutter_x,
                            row1_ctrl_y,
                            24,
                            ReadingTypeSheetLayout::CTRL_H,
                        )),
                    );
                }
            }
        }
        if let Some(map) = map_opt {
            map.push(HitTarget::tap_only(
                sheet_layout.settings,
                UiAction::OpenView(AppView::Settings),
            ));
            if !sheet_layout.portrait {
                let c3 = card.x + card.w;
                let row1_ctrl_y = rows_top + ReadingTypeSheetLayout::LANDSCAPE_ROW_H + 36;
                map.push(HitTarget::swallow(Rect::new(
                    c3 - 12,
                    row1_ctrl_y,
                    12,
                    ReadingTypeSheetLayout::CTRL_H,
                )));
                map.push(HitTarget::swallow(Rect::new(
                    card.x,
                    row1_ctrl_y + ReadingTypeSheetLayout::CTRL_H,
                    card.w,
                    ReadingTypeSheetLayout::LANDSCAPE_ROW_H - 36 - ReadingTypeSheetLayout::CTRL_H,
                )));
            }
            map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
            map.set_swipe(SwipePolicy::DISMISS_READING_OVERLAY);
            map.set_edge_slide_enabled(false);
        }
        return;
    }

    if !request.reading_overlay.is_none() {
        // Non-rendered overlays on TouchFirst must never expose dead controls.
        *hit_map = HitMap::empty_plate(request.orientation, AppView::Reading);
        return;
    }

    hit_map.reset(request.orientation, AppView::Reading, TouchModal::None);
    for (bounds, action) in reading_tap_zones(fw, fh) {
        hit_map.push(HitTarget::tap_only(bounds, action));
    }
    hit_map.set_swipe(SwipePolicy::READING_TOUCH);
    hit_map.set_edge_slide_enabled(
        request.reading_overlay.is_none() && reading_page_supports_light_slides(request, hub),
    );
}

/// Tap zones of a bare reading page. The left quarter turns back. The hub
/// opens from the middle of the page only, so a tap that strays toward the
/// top or bottom turns the page and does not cost two refreshes to open and
/// close a card. Everything else turns forward, which is the common tap.
pub(crate) const fn reading_tap_zones(fw: u16, fh: u16) -> [(Rect, UiAction); 5] {
    let prev_w = fw / 4;
    let next_x = fw - fw / 4;
    let mid_w = next_x - prev_w;
    let hub_y = fh / 4;
    let hub_bottom = fh - fh / 4;
    [
        (Rect::new(0, 0, prev_w, fh), UiAction::PagePrev),
        (
            Rect::new(prev_w, hub_y, mid_w, hub_bottom - hub_y),
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        ),
        (Rect::new(prev_w, 0, mid_w, hub_y), UiAction::PageNext),
        (
            Rect::new(prev_w, hub_bottom, mid_w, fh - hub_bottom),
            UiAction::PageNext,
        ),
        (Rect::new(next_x, 0, fw - next_x, fh), UiAction::PageNext),
    ]
}

fn format_reading_hub_progress<'a>(hub: &ReadingHubModel<'_>, out: &'a mut [u8; 96]) -> &'a str {
    let mut pc = 0;
    if hub.place_pending {
        if let Some(pct) = hub.build_percent {
            push_str(out, &mut pc, "Indexing ");
            push_usize(out, &mut pc, usize::from(pct.min(100)));
            push_str(out, &mut pc, "% \u{00b7} loading chapter\u{2026}");
        } else {
            push_str(out, &mut pc, "Loading chapter\u{2026}");
        }
        return text_in(out, pc);
    }
    push_str(out, &mut pc, "Chapter ");
    push_usize(out, &mut pc, usize::from(hub.chapter_index) + 1);
    let known_total = hub.chapter_count.filter(|&t| hub.chapter_index < t);
    if let Some(total) = known_total {
        push_str(out, &mut pc, " of ");
        push_usize(out, &mut pc, usize::from(total));
    }
    if let Some((cur, tot)) = hub.page_current.zip(hub.page_total).filter(|&(_, t)| t > 0) {
        push_str(out, &mut pc, " \u{00b7} Page ");
        push_usize(out, &mut pc, cur.min(tot) as usize);
        push_str(out, &mut pc, " of ");
        push_usize(out, &mut pc, tot as usize);
    } else if let Some(pct) = hub.build_percent {
        push_str(out, &mut pc, " \u{00b7} Indexing ");
        push_usize(out, &mut pc, usize::from(pct.min(100)));
        push_str(out, &mut pc, "%");
    } else if known_total.is_none() {
        push_str(out, &mut pc, " \u{00b7} Progress unknown");
    }
    text_in(out, pc)
}

#[cfg(test)]
mod tests {
    /// The Typeface control's neighbors over the built-in families and
    /// three packs, end to end, and from a pack the card no longer has.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn the_typeface_control_steps_through_the_packs_without_wrapping() {
        use display::font::FontFamily::{Custom, Literata, Merriweather};
        let family = |family| Some(app_core::SettingValue::FontFamily(family));
        let pack = |pack| Some(app_core::SettingValue::FontPack(pack));
        assert_eq!(
            super::typeface_neighbors(Literata, 0, 3),
            (None, family(Merriweather))
        );
        assert_eq!(
            super::typeface_neighbors(Merriweather, 0, 3),
            (family(Literata), family(Custom))
        );
        assert_eq!(
            super::typeface_neighbors(Custom, 0, 3),
            (family(Merriweather), pack(1))
        );
        assert_eq!(
            super::typeface_neighbors(Custom, 1, 3),
            (family(Custom), pack(2))
        );
        assert_eq!(super::typeface_neighbors(Custom, 2, 3), (pack(1), None));
        assert_eq!(
            super::typeface_neighbors(Merriweather, 0, 0),
            (family(Literata), None)
        );
        // The pack is gone: the only way is back to the last typeface.
        assert_eq!(
            super::typeface_neighbors(Custom, 0, 0),
            (family(Merriweather), None)
        );
        assert_eq!(super::typeface_neighbors(Custom, 5, 2), (pack(1), None));
        assert_eq!(super::font_pack_steps(true, 0), 1);
        assert_eq!(super::font_pack_steps(false, 4), 0);
    }

    use super::*;
    use crate::{UiBook, UiInputModel, UiLibraryRow};
    use app_core::touch::{HitResult, TouchPoint, MAX_HIT_TARGETS};
    use app_core::{LibraryAction, LibraryMenu, PortalPsk, PortalSsid, WallClock};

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
            margins: display::font::Margins::Narrow,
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
            return_origin: ReturnOrigin::Home,
            touch_home_continue: TouchHomeContinue::ResumeBook,
            custom_font_available: false,
            font_pack: 0,
            font_pack_count: 0,
            touch_library_in_folder: false,
            touch_viewport_start: 0,
            clock: WallClock::ABSENT,
            settings_screen: SettingsScreen::LIST,
            clock_format: ClockFormat::TwentyFourHour,
            key_sheet: true,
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
                if t.tap == Some(UiAction::Back) {
                    assert!(
                        t.bounds.w >= 64 && t.bounds.h >= 56,
                        "{label}: back target {i} {:?} smaller than 64x56",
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

    fn plain_book_rows<'a>() -> [UiLibraryRow<'a>; 4] {
        [UiLibraryRow {
            name: "Middlemarch",
            is_folder: false,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "middlemarch.epub",
            open: false,
        }; 4]
    }

    fn ink_in(fb: &Framebuffer, rect: Rect) -> usize {
        (rect.y..rect.y + rect.h)
            .flat_map(|y| (rect.x..rect.x + rect.w).map(move |x| (x, y)))
            .filter(|&(x, y)| !fb.pixel(usize::from(x), usize::from(y)))
            .count()
    }

    /// The open book's row carries a bar in the margin and a heavier title,
    /// and no other row does. The mark is drawn only: the targets are the same.
    #[test]
    fn library_marks_the_open_book_with_a_margin_bar_and_heavier_title() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        let mut plain_map = HitMap::EMPTY;
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let plain = plain_book_rows();
            let mut marked = plain;
            marked[2].open = true;
            let mut shell = base_touch_shell(orientation);
            shell.view = UiView::Library;
            shell.library_status = UiLibraryStatus::Ready;
            shell.library_total = 4;

            let row_y0 = if layout.portrait { 64 } else { 58 };
            let margin = |row: i16| {
                Rect::new(
                    0,
                    (row_y0 + row * ROW_H) as u16,
                    layout.content_x as u16,
                    ROW_H as u16,
                )
            };
            let title = |row: i16| {
                Rect::new(
                    layout.content_x as u16,
                    (row_y0 + row * ROW_H) as u16,
                    layout.content_width() as u16,
                    ROW_H as u16 - 2,
                )
            };

            shell.library_entries = &plain;
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut plain_map);
            let plain_title_ink = ink_in(&fb, title(2));
            for row in 0..4 {
                assert_eq!(ink_in(&fb, margin(row)), 0, "unmarked row {row}");
            }

            shell.library_entries = &marked;
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            for row in 0..4 {
                assert_eq!(ink_in(&fb, margin(row)) > 0, row == 2, "row {row}");
            }
            assert!(ink_in(&fb, title(2)) > plain_title_ink);
            assert_eq!(ink_in(&fb, title(1)), ink_in(&fb, title(3)));
            assert_eq!(map.targets(), plain_map.targets());
        }
    }

    /// A stepper end is blank and ignores taps when the value cannot go
    /// further that way.
    #[test]
    fn stepper_end_with_nothing_further_is_blank_and_inert() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let mut shell = base_touch_shell(orientation);
            shell.view = UiView::Settings;
            shell.frontlight_available = true;
            shell.frontlight_brightness = 0;
            shell.frontlight_warmth = 100;
            shell.touch_viewport_start = if layout.portrait { 0 } else { 5 };
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);

            let step = |warmth: bool, up: bool| {
                map.targets()
                    .iter()
                    .find(|t| t.tap == Some(UiAction::StepFrontlight { warmth, up }))
                    .map(|t| t.bounds)
            };
            // Off cannot go lower and full warmth cannot go higher.
            let raise = step(false, true).expect("brightness can be raised from off");
            let cool = step(true, false).expect("warmth can be lowered from warm");
            assert_eq!(step(false, false), None);
            assert_eq!(step(true, true), None);
            assert!(ink_in(&fb, raise) > 0);
            assert!(ink_in(&fb, cool) > 0);

            // The missing ends mirror the drawn ones across each control.
            let lower_end = Rect::new(cool.x, raise.y, raise.w, raise.h);
            let warmer_end = Rect::new(raise.x, cool.y, cool.w, cool.h);
            for (end, name) in [(lower_end, "lower"), (warmer_end, "warmer")] {
                assert_eq!(ink_in(&fb, end), 0, "{name} end is blank");
                let center = TouchPoint::new(end.x + end.w / 2, end.y + end.h / 2);
                assert_eq!(map.hit_test(center), HitResult::Miss, "{name} end is inert");
            }

            // The light rows do not carry absolute values, because the drawn
            // level can be out of date while a repaint is owed.
            assert!(!map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::FrontlightBrightness | SettingKey::FrontlightWarmth,
                    ..
                })
            )));
        }
    }

    /// Auto warmth needs a light and a clock. Its button stands on the Warmth
    /// row, and its screen has one target for each way a setting can move.
    #[test]
    fn auto_warmth_has_a_button_on_the_warmth_row_and_a_screen_of_its_own() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        let bounds = |map: &HitMap, action: UiAction| {
            let found: Vec<Rect> = map
                .targets()
                .iter()
                .filter(|t| t.tap == Some(action))
                .map(|t| t.bounds)
                .collect();
            assert!(found.len() <= 1, "{action:?} has one target");
            found.first().copied()
        };
        let warmer = UiAction::StepFrontlight {
            warmth: true,
            up: true,
        };
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let mut shell = base_touch_shell(orientation);
            shell.view = UiView::Settings;
            shell.frontlight_available = true;
            if !layout.portrait {
                shell.touch_viewport_start = 6;
            }
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert!(bounds(&map, warmer).is_some());
            assert_eq!(bounds(&map, UiAction::OpenAutoWarmth), None);

            shell.clock = WallClock::at(20 * 60);
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert_map_invariants(&map, "settings with Auto warmth");
            let button = bounds(&map, UiAction::OpenAutoWarmth).unwrap();
            assert_eq!(button.y, bounds(&map, warmer).unwrap().y);
            let off_ink = ink_in(&fb, button);
            let schedule = AutoWarmth::OFF.with_on(true);
            shell.settings_screen = SettingsScreen::List(schedule);
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert!(ink_in(&fb, button) > off_ink * 2, "on fills the button");

            let step = |field, up| UiAction::StepAutoWarmth { field, up };
            let fields = [
                AutoWarmthField::Start,
                AutoWarmthField::Peak,
                AutoWarmthField::Warmest,
            ];
            for clock in [WallClock::at(20 * 60), WallClock::UNSET] {
                for format in [ClockFormat::TwentyFourHour, ClockFormat::TwelveHour] {
                    shell.clock = clock;
                    shell.clock_format = format;
                    shell.settings_screen = SettingsScreen::AutoWarmth(schedule);
                    crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
                    assert_map_invariants(&map, "auto warmth");
                    assert!(bounds(&map, UiAction::SetAutoWarmth(false)).is_some());
                    assert_eq!(bounds(&map, UiAction::SetAutoWarmth(true)), None);
                    assert!(bounds(&map, UiAction::Back).is_some());
                    for field in fields {
                        let minus = bounds(&map, step(field, false)).unwrap();
                        let plus = bounds(&map, step(field, true)).unwrap();
                        assert_eq!(minus.y, plus.y);
                        // The label ends before the control begins.
                        let gap = Rect::new(minus.x - 12, minus.y, 10, minus.h);
                        assert_eq!(ink_in(&fb, gap), 0, "{orientation:?} {field:?}");
                    }
                }
            }

            // A setting at the end of its range offers only the way back.
            let mut latest = schedule;
            while let Some(next) = latest.stepped(AutoWarmthField::Warmest, true) {
                latest = next;
            }
            shell.settings_screen = SettingsScreen::AutoWarmth(latest);
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert_eq!(bounds(&map, step(AutoWarmthField::Warmest, true)), None);
            assert!(bounds(&map, step(AutoWarmthField::Warmest, false)).is_some());
        }
    }

    /// A board with a clock gets one more Settings row. The rows close up to
    /// hold it, so portrait stays one page and every target keeps its size.
    #[test]
    fn clock_row_joins_settings_only_on_a_board_with_a_clock() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        let opens_clock = |map: &HitMap| {
            map.targets()
                .iter()
                .filter(|t| t.tap == Some(UiAction::OpenClock))
                .count()
        };
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let mut shell = base_touch_shell(orientation);
            shell.view = UiView::Settings;
            shell.frontlight_available = true;
            shell.custom_font_available = true;

            // A board without a clock has no Clock row on any page.
            for start in [0, 5] {
                shell.touch_viewport_start = start;
                crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
                assert_eq!(opens_clock(&map), 0, "{orientation:?} start {start}");
            }

            // The row shows the time, or says the clock has none, and opens
            // the Set clock screen either way.
            for clock in [WallClock::at(9 * 60 + 41), WallClock::UNSET] {
                shell.clock = clock;
                shell.touch_viewport_start = 0;
                crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
                assert_map_invariants(&map, "settings with clock, first page");
                if layout.portrait {
                    assert_eq!(opens_clock(&map), 1);
                    assert!(
                        !map.targets().iter().any(|t| matches!(
                            t.tap,
                            Some(UiAction::ListPagePrev | UiAction::ListPageNext)
                        )),
                        "eleven rows fit one portrait page"
                    );
                } else {
                    assert_eq!(opens_clock(&map), 0);
                    shell.touch_viewport_start = 6;
                    crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
                    assert_map_invariants(&map, "settings with clock, second page");
                    assert_eq!(opens_clock(&map), 1);
                }
            }
        }
    }

    /// A time reads `21:41` on the 24-hour clock and `9:41 PM` on the
    /// 12-hour one, where midnight and noon are both 12.
    #[test]
    fn times_are_written_in_the_chosen_clock_format() {
        let at = |hour: u16, minute: u16| hour * 60 + minute;
        let write = |minute_of_day, format| {
            let mut buf = [0u8; 8];
            String::from(format_clock(minute_of_day, format, &mut buf))
        };
        for (minute_of_day, twenty_four, twelve) in [
            (at(0, 0), "0:00", "12:00 AM"),
            (at(0, 5), "0:05", "12:05 AM"),
            (at(9, 41), "9:41", "9:41 AM"),
            (at(11, 59), "11:59", "11:59 AM"),
            (at(12, 0), "12:00", "12:00 PM"),
            (at(13, 7), "13:07", "1:07 PM"),
            (at(21, 41), "21:41", "9:41 PM"),
            (at(23, 59), "23:59", "11:59 PM"),
        ] {
            assert_eq!(
                write(minute_of_day, ClockFormat::TwentyFourHour),
                twenty_four
            );
            assert_eq!(write(minute_of_day, ClockFormat::TwelveHour), twelve);
        }
    }

    /// The Set clock screen steps each digit group both ways, offers the
    /// other clock format, sets on one button and leaves by the footer.
    /// Nothing else on it answers a tap. The 12-hour clock adds AM or PM as
    /// a group of its own.
    #[test]
    fn set_clock_screen_offers_digit_steps_set_and_cancel() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let mut shell = base_touch_shell(orientation);
            shell.view = UiView::Settings;
            shell.frontlight_available = true;
            shell.clock = WallClock::UNSET;
            shell.settings_screen = SettingsScreen::SetClock(app_core::CLOCK_DRAFT_START);
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert_map_invariants(&map, "set clock");

            for field in [
                ClockField::Hour,
                ClockField::MinuteTens,
                ClockField::MinuteOnes,
            ] {
                for up in [true, false] {
                    assert_eq!(
                        map.targets()
                            .iter()
                            .filter(|t| t.tap == Some(UiAction::StepClock { field, up }))
                            .count(),
                        1,
                        "{orientation:?} {field:?} up={up}"
                    );
                }
            }
            let plus = |field| {
                map.targets()
                    .iter()
                    .find(|t| t.tap == Some(UiAction::StepClock { field, up: true }))
                    .unwrap()
                    .bounds
            };
            let minus = |field| {
                map.targets()
                    .iter()
                    .find(|t| t.tap == Some(UiAction::StepClock { field, up: false }))
                    .unwrap()
                    .bounds
            };
            // Plus sits over its digit and minus under it, hours leftmost.
            assert!(plus(ClockField::Hour).y < minus(ClockField::Hour).y);
            assert_eq!(plus(ClockField::Hour).x, minus(ClockField::Hour).x);
            assert!(plus(ClockField::Hour).x < plus(ClockField::MinuteTens).x);
            assert!(plus(ClockField::MinuteTens).x < plus(ClockField::MinuteOnes).x);

            let taps: Vec<UiAction> = map.targets().iter().filter_map(|t| t.tap).collect();
            assert_eq!(taps.len(), 9, "{orientation:?}: {taps:?}");
            assert!(taps.contains(&UiAction::SetClock));
            assert!(taps.contains(&UiAction::Back));
            // The format in use is drawn as chosen. Only the other one is
            // offered.
            assert!(taps.contains(&UiAction::SetClockFormat(ClockFormat::TwelveHour)));
            assert_eq!(map.swipe.left, None);
            assert_eq!(map.swipe.right, None);

            // A step redraws the digits and leaves the targets where they were.
            let before = map;
            let digits = Rect::new(
                0,
                plus(ClockField::Hour).y + plus(ClockField::Hour).h,
                map.frame_width,
                minus(ClockField::Hour).y - plus(ClockField::Hour).y - plus(ClockField::Hour).h,
            );
            let noon_ink = ink_in(&fb, digits);
            shell.settings_screen = SettingsScreen::SetClock(11 * 60 + 11);
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert_eq!(map, before);
            assert_ne!(ink_in(&fb, digits), noon_ink);

            // The 12-hour clock: AM or PM steps like a digit group, to the
            // right of the minutes, and the 24-hour clock is the one offered.
            shell.clock_format = ClockFormat::TwelveHour;
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert_map_invariants(&map, "set clock, 12-hour");
            let step = |field, up| {
                let found: Vec<Rect> = map
                    .targets()
                    .iter()
                    .filter(|t| t.tap == Some(UiAction::StepClock { field, up }))
                    .map(|t| t.bounds)
                    .collect();
                assert_eq!(found.len(), 1, "{orientation:?} {field:?} up={up}");
                found[0]
            };
            for field in [
                ClockField::Hour,
                ClockField::MinuteTens,
                ClockField::MinuteOnes,
                ClockField::Meridiem,
            ] {
                assert!(step(field, true).y < step(field, false).y);
                assert_eq!(step(field, true).x, step(field, false).x);
            }
            let ones = step(ClockField::MinuteOnes, true);
            assert!(ones.x + ones.w <= step(ClockField::Meridiem, true).x);
            let taps: Vec<UiAction> = map.targets().iter().filter_map(|t| t.tap).collect();
            assert_eq!(taps.len(), 11, "{orientation:?}: {taps:?}");
            assert!(taps.contains(&UiAction::SetClockFormat(ClockFormat::TwentyFourHour)));
            assert!(!taps.contains(&UiAction::SetClockFormat(ClockFormat::TwelveHour)));

            // 11:11 in the morning and at night differ only in AM and PM.
            let before = map;
            let morning_ink = ink_in(&fb, digits);
            shell.settings_screen = SettingsScreen::SetClock(23 * 60 + 11);
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            assert_eq!(map, before);
            assert_ne!(ink_in(&fb, digits), morning_ink);
        }
    }

    /// The reading hub's header shows the time beside the battery on a board
    /// whose clock is set, and is the frame it was without one.
    #[test]
    fn reading_hub_header_shows_the_time_only_when_the_clock_is_set() {
        let hub = ReadingHubModel {
            book_title: "Middlemarch",
            chapter_title: "Chapter 2",
            custom_font_name: "",
            chapter_index: 1,
            chapter_count: Some(4),
            page_current: Some(4),
            page_total: Some(12),
            can_prev_chapter: true,
            can_next_chapter: true,
            place_pending: false,
            build_percent: None,
            chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
        };
        for orientation in ALL_ORIENTATIONS {
            let mut state =
                app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
            state.book_id = app_core::FIRST_SD_BOOK_ID;
            state.active_book_epoch = Some(state.catalog_epoch);
            state.sd_page_count = 12;
            state.sd_chapter_count = 4;
            state.orientation = app_orientation(orientation);
            state.view = AppView::Reading;
            state.reading_overlay = ReadingOverlay::TouchHub;

            let draw_as = |clock: WallClock, format: ClockFormat| {
                let mut fb = Framebuffer::new();
                let mut map = HitMap::EMPTY;
                let mut state = state.with_clock(clock);
                state.clock_format = format;
                let request = state.render_request(app_core::RenderKind::Page);
                fb.set_frame(crate::app_render::fb_frame(request.orientation));
                fb.clear(true);
                crate::app_render::render_reading_overlay_with_model_and_hit_map(
                    &mut fb, request, &hub, &mut map,
                );
                (fb, map)
            };
            let draw = |clock: WallClock| draw_as(clock, ClockFormat::TwentyFourHour);
            let (absent, absent_map) = draw(WallClock::ABSENT);
            let (unset, unset_map) = draw(WallClock::UNSET);
            let (set, set_map) = draw(WallClock::at(9 * 60 + 41));
            assert_map_invariants(&set_map, "hub with clock");
            assert_eq!(absent_map, set_map);
            assert_eq!(absent_map, unset_map);

            let close = set_map
                .targets()
                .iter()
                .find(|t| t.tap == Some(UiAction::DismissReadingOverlay))
                .unwrap()
                .bounds;
            let mut time_pixels = 0usize;
            for y in 0..set_map.frame_height {
                for x in 0..set_map.frame_width {
                    let at = (usize::from(x), usize::from(y));
                    assert_eq!(
                        absent.pixel(at.0, at.1),
                        unset.pixel(at.0, at.1),
                        "{orientation:?}: an unset clock draws nothing"
                    );
                    if absent.pixel(at.0, at.1) != set.pixel(at.0, at.1) {
                        time_pixels += 1;
                        assert!(
                            y >= close.y && y < close.y + close.h && x < close.x,
                            "{orientation:?}: the time changed ({x},{y}) outside the header"
                        );
                    }
                }
            }
            assert!(time_pixels > 0, "{orientation:?}: no time drawn");

            // The 12-hour clock writes a longer time. It still stays inside
            // the header, left of the close control, and moves no target.
            let evening = WallClock::at(21 * 60 + 41);
            let (twenty_four, _) = draw(evening);
            let (twelve, twelve_map) = draw_as(evening, ClockFormat::TwelveHour);
            assert_eq!(absent_map, twelve_map);
            let mut differs = false;
            for y in 0..twelve_map.frame_height {
                for x in 0..twelve_map.frame_width {
                    let at = (usize::from(x), usize::from(y));
                    differs |= twenty_four.pixel(at.0, at.1) != twelve.pixel(at.0, at.1);
                    if absent.pixel(at.0, at.1) != twelve.pixel(at.0, at.1) {
                        assert!(
                            y >= close.y && y < close.y + close.h && x < close.x,
                            "{orientation:?}: the 12-hour time changed ({x},{y}) outside the header"
                        );
                    }
                }
            }
            assert!(differs, "{orientation:?}: 21:41 and 9:41 PM drew alike");
        }
    }

    /// Images has three values, so each is one tap like its neighbors.
    #[test]
    fn images_setting_offers_each_value_directly() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let mut shell = base_touch_shell(orientation);
            shell.view = UiView::Settings;
            shell.image_mode = UiImageMode::Placeholder;
            shell.touch_viewport_start = if layout.portrait { 0 } else { 5 };
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
            let offered: Vec<app_core::ImageMode> = map
                .targets()
                .iter()
                .filter_map(|t| match t.tap {
                    Some(UiAction::SetSetting {
                        key: SettingKey::ImageMode,
                        value: SettingValue::ImageMode(mode),
                    }) => Some(mode),
                    _ => None,
                })
                .collect();
            assert_eq!(
                offered,
                [app_core::ImageMode::Display, app_core::ImageMode::Suppress]
            );
            for target in map.targets() {
                assert!(target.bounds.w >= 56 && target.bounds.h >= 56);
            }
        }
    }

    /// The book actions sheet has one way out, the footer's Cancel, and only
    /// the row that opens another screen carries an arrow.
    #[test]
    fn book_sheet_has_one_way_out_and_arrows_only_the_row_that_opens_a_screen() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let rows = plain_book_rows();
            let mut shell = base_touch_shell(orientation);
            shell.view = UiView::Library;
            shell.library_status = UiLibraryStatus::Ready;
            shell.library_entries = &rows;
            shell.library_total = 4;
            shell.library_menu = LibraryMenu::Sheet { row: 1 };
            crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);

            assert!(!map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::DismissLibraryModal)));
            let footer = TouchPoint::new(
                layout.frame_width as u16 / 2,
                layout.frame_height as u16 - 28,
            );
            assert_eq!(
                map.hit_test(footer),
                HitResult::Outside(UiAction::DismissLibraryModal)
            );

            let arrow_end = |action: app_core::LibraryAction| {
                let row = app_core::LIBRARY_ACTIONS
                    .iter()
                    .position(|a| *a == action)
                    .expect("action is on the sheet") as u8;
                let bounds = map
                    .targets()
                    .iter()
                    .find(|t| t.tap == Some(UiAction::LibrarySheetAction { row }))
                    .expect("action row target")
                    .bounds;
                Rect::new(bounds.x + bounds.w - 64, bounds.y + 4, 56, bounds.h - 8)
            };
            assert_eq!(
                ink_in(&fb, arrow_end(app_core::LibraryAction::ClearCache)),
                0
            );
            assert!(ink_in(&fb, arrow_end(app_core::LibraryAction::Details)) > 0);
        }
    }

    /// Wireless and Book details return from the footer's center like every
    /// list, and leave the header corner to the heading.
    #[test]
    fn wireless_and_details_return_from_the_footer() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let footer = TouchPoint::new(
                layout.frame_width as u16 / 2,
                layout.frame_height as u16 - 28,
            );
            let header = TouchPoint::new(40, 28);
            let header_corner = Rect::new(0, 0, 120, HEADER_H as u16 - 2);

            let rows = plain_book_rows();
            let mut details = base_touch_shell(orientation);
            details.view = UiView::Library;
            details.library_status = UiLibraryStatus::Ready;
            details.library_entries = &rows;
            details.library_total = 4;
            details.library_menu = LibraryMenu::Details;
            crate::render::render_shell_with_hit_map(&mut fb, &details, &mut map);
            assert!(matches!(
                map.hit_test(footer),
                HitResult::Target(t) if t.tap == Some(UiAction::DismissLibraryModal)
            ));
            assert!(!matches!(map.hit_test(header), HitResult::Target(_)));
            assert_eq!(ink_in(&fb, header_corner), 0);

            for status in [
                UiSyncStatus::NotConfigured,
                UiSyncStatus::Idle,
                UiSyncStatus::ForgetPending,
                UiSyncStatus::Starting,
                UiSyncStatus::CredentialsSaved,
                UiSyncStatus::Error {
                    reason: "timeout",
                    retryable: true,
                },
            ] {
                let mut wifi = base_touch_shell(orientation);
                wifi.view = UiView::Wireless;
                wifi.sync_status = status;
                crate::render::render_shell_with_hit_map(&mut fb, &wifi, &mut map);
                assert!(matches!(
                    map.hit_test(footer),
                    HitResult::Target(t) if t.tap == Some(UiAction::Back)
                ));
                assert_eq!(map.hit_test(header), HitResult::Miss);
                assert_eq!(ink_in(&fb, header_corner), 0);
                let back = map
                    .targets()
                    .iter()
                    .find(|t| t.bounds.y >= layout.frame_height as u16 - FOOTER_H as u16)
                    .expect("footer return target");
                assert!(back.bounds.w >= 64 && back.bounds.h >= 56);
            }
        }
    }

    #[test]
    fn list_return_stays_between_the_page_controls() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let mut shell = base_touch_shell(orientation);
            let layout = TouchLayout::for_orientation(orientation);
            let y = layout.frame_height as u16 - 28;
            let center = TouchPoint::new(layout.frame_width as u16 / 2, y);
            let header = TouchPoint::new(40, 28);
            for view in [UiView::Library, UiView::Chapters, UiView::Settings] {
                shell.view = view;
                crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
                assert_eq!(map.hit_test(header), HitResult::Miss);
                assert!(
                    matches!(map.hit_test(center), HitResult::Target(t) if t.tap == Some(UiAction::Back))
                );
            }

            shell.view = UiView::Library;
            let rows = app_core::touch_library_visible_rows(layout.portrait) as u16;
            shell.library_total = 3 * rows;
            for page in 0..3 {
                shell.touch_viewport_start = page * rows;
                crate::render::render_shell_with_hit_map(&mut fb, &shell, &mut map);
                assert_eq!(map.hit_test(header), HitResult::Miss);
                let left = layout.pager_width();
                let right = map.frame_width - left;
                for (x, action) in [
                    (left - 1, (page > 0).then_some(UiAction::ListPagePrev)),
                    (left, Some(UiAction::Back)),
                    (right - 1, Some(UiAction::Back)),
                    (right, (page < 2).then_some(UiAction::ListPageNext)),
                ] {
                    let hit = map.hit_test(TouchPoint::new(x, y));
                    match action {
                        Some(a) => assert!(matches!(hit, HitResult::Target(t) if t.tap == Some(a))),
                        None => assert_eq!(hit, HitResult::Miss),
                    }
                }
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
            open: false,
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
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::ListPageNext)));
            assert!(!map
                .targets()
                .iter()
                .any(|t| matches!(t.tap, Some(UiAction::ListRow { .. }))));
            missing.library_move_pending = true;
            crate::render::render_shell_with_hit_map(&mut fb, &missing, &mut map);
            assert_eq!(map.swipe, SwipePolicy::NONE);
            assert_eq!(map.len(), 1);

            // 2. Library live, nested folder, partial last page, sheet, details, busy, rescan
            let layout = TouchLayout::for_orientation(orientation);
            let mut lib = base_touch_shell(orientation);
            lib.view = UiView::Library;
            lib.library_entries = &lib_rows;
            lib.library_total = 12;
            lib.touch_viewport_start = if layout.portrait { 11 } else { 6 };
            lib.library_window_start = 0;
            lib.touch_library_in_folder = true;
            lib.library_folder = "Long Nested Folder Name";
            crate::render::render_shell_with_hit_map(&mut fb, &lib, &mut map);
            assert_map_invariants(&map, "Library partial");
            max_targets = max_targets.max(map.len());
            // Last page has 1 row in portrait (row 11) or 6 rows in landscape (rows 6..11)
            // plus footer Up and Prev, with Next disabled.
            let expected_targets = if layout.portrait { 3 } else { 8 };
            assert_eq!(map.len(), expected_targets);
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
            lib.return_origin = ReturnOrigin::Reading;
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
                UiSyncStatus::StartingHotspot,
                UiSyncStatus::HotspotUp(psk, ssid),
                UiSyncStatus::Serving(app_core::ShelfAddress::demo([255; 4])),
                UiSyncStatus::FirmwareReady(Some([255; 3])),
                UiSyncStatus::InstallingFirmware,
                UiSyncStatus::ServingError {
                    reason: "card write failed",
                    hints: [
                        "the shelf is still open",
                        "send the file again once the card is ready",
                    ],
                    retry_restart: false,
                },
                UiSyncStatus::ServingError {
                    reason: "update state unknown",
                    hints: [
                        "card failed while cancelling the update",
                        "the next restart may still install it",
                    ],
                    retry_restart: false,
                },
                UiSyncStatus::ServingError {
                    reason: "update ready \u{00B7} restart failed",
                    hints: [
                        "settings could not be saved to the card",
                        "retry to restart and install the update",
                    ],
                    retry_restart: true,
                },
                UiSyncStatus::CredentialsSaved,
                UiSyncStatus::Error {
                    reason: "wi-fi join failed",
                    retryable: true,
                },
                UiSyncStatus::Error {
                    reason: "radio failed",
                    retryable: false,
                },
            ] {
                let mut wifi = base_touch_shell(orientation);
                wifi.view = UiView::Wireless;
                wifi.sync_status = status;
                crate::render::render_shell_with_hit_map(&mut fb, &wifi, &mut map);
                assert_map_invariants(&map, "Wireless");
                if let UiSyncStatus::Error { retryable, .. } = status {
                    let has_retry = map
                        .targets()
                        .iter()
                        .any(|t| t.tap == Some(UiAction::StartPortal));
                    assert_eq!(has_retry, retryable);
                }
                max_targets = max_targets.max(map.len());
            }

            // 6. TouchFirst Reading (None and TouchHub)
            let mut req_state =
                app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
            req_state.book_id = app_core::FIRST_SD_BOOK_ID;
            req_state.active_book_epoch = Some(req_state.catalog_epoch);
            req_state.sd_page_count = 100;
            req_state.sd_total_pages = 100;
            req_state.sd_chapter_count = 10;
            req_state.chapter = 3;
            req_state.page = 24;
            req_state.orientation = app_orientation(orientation);
            req_state.view = AppView::Reading;
            let req_none = req_state.render_request(app_core::RenderKind::Page);
            crate::app_render::populate_reading_hit_map(req_none, &mut map);
            assert_map_invariants(&map, "Reading None");
            assert_eq!(map.len(), 5);
            assert_eq!(map.swipe, SwipePolicy::READING_TOUCH);
            // The zones tile the page: a quarter back, the middle of the
            // page for the hub, and the rest forward.
            let (fw, fh) = (map.frame_width, map.frame_height);
            let zone_area: u32 = map
                .targets()
                .iter()
                .map(|t| u32::from(t.bounds.w) * u32::from(t.bounds.h))
                .sum();
            assert_eq!(zone_area, u32::from(fw) * u32::from(fh));
            let tap_at = |x: u16, y: u16| match map.hit_test(app_core::touch::TouchPoint::new(x, y))
            {
                app_core::touch::HitResult::Target(target) => target.tap,
                _ => None,
            };
            let hub = Some(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            assert_eq!(tap_at(fw / 8, fh / 2), Some(UiAction::PagePrev));
            assert_eq!(tap_at(fw / 4 - 1, fh - 1), Some(UiAction::PagePrev));
            assert_eq!(tap_at(fw / 2, fh / 2), hub);
            assert_eq!(tap_at(fw / 4, fh / 4), hub);
            assert_eq!(tap_at(fw / 2, fh / 8), Some(UiAction::PageNext));
            assert_eq!(tap_at(fw / 2, fh - fh / 8), Some(UiAction::PageNext));
            assert_eq!(tap_at(fw - fw / 8, fh / 2), Some(UiAction::PageNext));
            assert_eq!(tap_at(fw - fw / 4, 0), Some(UiAction::PageNext));
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub))));

            req_state.reading_overlay = ReadingOverlay::TouchHub;
            let req_hub = req_state.render_request(app_core::RenderKind::Page);
            let hub_model = ReadingHubModel {
                book_title: "Middlemarch",
                chapter_title: "Miss Brooke",
                custom_font_name: "",
                chapter_index: 3,
                chapter_count: Some(10),
                page_current: Some(25),
                page_total: Some(100),
                can_prev_chapter: true,
                can_next_chapter: true,
                place_pending: false,
                build_percent: None,
                chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
            };
            fb.set_frame(crate::app_render::fb_frame(req_hub.orientation));
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb, req_hub, &hub_model, &mut map,
            );
            assert_map_invariants(&map, "Reading TouchHub");
            assert_eq!(map.modal, TouchModal::ReadingSheet);
            assert_eq!(map.len(), 9);
            assert_eq!(map.outside_tap, Some(UiAction::DismissReadingOverlay));
            assert_eq!(map.swipe, SwipePolicy::READING_HUB);
            max_targets = max_targets.max(map.len());
            // Tapping outside the card dismisses without turning.
            assert_eq!(
                map.hit_test(TouchPoint::new(map.frame_width / 2, 20)),
                HitResult::Outside(UiAction::DismissReadingOverlay)
            );
            // Close target meets >= 64x56 header invariant.
            let close_target = map
                .targets()
                .iter()
                .find(|t| t.tap == Some(UiAction::DismissReadingOverlay))
                .expect("Close target present");
            assert!(close_target.bounds.w >= 64 && close_target.bounds.h >= 56);
        }

        assert!(max_targets <= MAX_HIT_TARGETS);
    }

    #[test]
    fn settings_button_labels_do_not_clip_and_rescan_redraw_matches_initial_frame() {
        let small = literata_small(FontStyle::Regular);
        let label_font = literata(FontStyle::Regular);

        // X4 Portrait (content_width = 432) single-row label clearance and pill widths.
        for (label, min_room) in [
            ("Refresh", 96u16),
            ("Type weight", 144u16),
            ("Line spacing", 144u16),
        ] {
            let lw = measure_text(label_font, label);
            assert!(
                lw + 12 <= min_room,
                "label {label:?} width {lw} does not leave 12px clearance in {min_room}px"
            );
        }

        let stepper_val_font = literata(FontStyle::Italic);
        let stepper_val_w = 288u16 - 2 * 56 - 2 * 6; // 164px on X4 Portrait
        for val in [
            "merriweather",
            "buttons down",
            "buttons right",
            "placeholder",
            "suppress",
        ] {
            let vw = measure_text(stepper_val_font, val);
            assert!(
                vw <= stepper_val_w,
                "stepper value {val:?} width {vw} exceeds X4 Portrait slot {stepper_val_w}"
            );
        }

        // RefreshPolicy on X4 Portrait (ctrl_w = 432 - 96 = 336, gap = 4) distributes
        // proportional widths so every label fits with >= 12px horizontal padding.
        let mut fb = Framebuffer::new();
        fb.set_frame(display::fb::FbFrame::Portrait);
        let mut refresh_map = HitMap::EMPTY;
        draw_setting_control(
            &mut fb,
            &base_touch_shell(UiOrientation::PortraitButtonsLeft),
            SettingKey::RefreshPolicy,
            Rect::new(120, 400, 336, ROW_H as u16),
            &mut Some(&mut refresh_map),
        );
        // Active pill ("Full on wake") is not in refresh_map; active width = 336 - 2*4 - inactive_sum.
        let inactive_w: u16 = refresh_map.targets().iter().map(|t| t.bounds.w).sum();
        let active_w = 336u16.saturating_sub(8 + inactive_w);
        assert!(active_w >= 56);
        let full_on_wake_w = measure_text(small, "Full on wake");
        assert!(
            full_on_wake_w <= active_w.saturating_sub(12),
            "Full on wake width {full_on_wake_w} exceeds pill room {}",
            active_w.saturating_sub(12)
        );
        for t in refresh_map.targets() {
            assert!(t.bounds.w >= 56);
        }

        let two_seg_w = (288u16 - 4) / 2; // FontWeight / Alignment on X4 Portrait: 142px
        for label in ["Regular", "Heavier", "Justified", "Left"] {
            let w = measure_text(small, label);
            assert!(
                w <= two_seg_w.saturating_sub(12),
                "label {label:?} width {w} exceeds segment room {}",
                two_seg_w - 12
            );
        }
        let min_seg_w = 136u16; // Wireless full-width control strip
        for label in [
            "Fast only",
            "Every ten",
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

        // Long Home author in Landscape must stay strictly left of the column divider (`div_x`).
        let mut home_land = base_touch_shell(UiOrientation::LandscapeButtonsBottom);
        home_land.view = UiView::Home;
        home_land.active_book.author = "William Wordsworth and Samuel Taylor Coleridge";
        let mut home_fb = Framebuffer::new();
        home_fb.set_frame(display::fb::FbFrame::Landscape);
        let mut home_map = HitMap::EMPTY;
        crate::render::render_shell_with_hit_map(&mut home_fb, &home_land, &mut home_map);
        let land_layout = TouchLayout::for_orientation(UiOrientation::LandscapeButtonsBottom);
        let left_w = (i32::from(land_layout.content_width()) * 58 / 100) as i16;
        let div_x = land_layout.content_x + left_w + 24;
        let mid_y = (64 + (land_layout.frame_height - DOCK_H)) / 2;
        let author_y = (mid_y - 16) + 38;
        let small_font = literata_small(FontStyle::Regular);
        let gap_top = (author_y - i16::from(small_font.baseline)) as u16;
        let gap_bottom = author_y as u16;
        for y in gap_top..=gap_bottom {
            for x in (land_layout.content_x + left_w + 1) as u16..div_x as u16 {
                assert!(
                    home_fb.pixel(usize::from(x), usize::from(y)),
                    "Home landscape author leaked into divider gap at ({x}, {y})"
                );
            }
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
                open: false,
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
            open: false,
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
        let counter_differs = (0..HEADER_H as usize).any(|y| {
            (0..layout.pager_width() as usize)
                .any(|x| fb_held_multi.pixel(x, y) != fb_held_single.pixel(x, y))
        });
        assert!(
            counter_differs,
            "Held multi-page Library keeps page number (1 of 2 vs omitted on single page)"
        );
        let single_has_header_count = (0..HEADER_H as usize)
            .any(|y| (0..layout.pager_width() as usize).any(|x| !fb_held_single.pixel(x, y)));
        assert!(
            !single_has_header_count,
            "Held single-page Library omits header page count"
        );
        let rect = layout.return_rect();
        let divider_y0 = (rect.y + 10) as usize;
        let divider_y1 = (rect.y + rect.h - 10) as usize;
        let single_has_dividers = (divider_y0..divider_y1).any(|y| {
            !fb_held_single.pixel(rect.x as usize, y)
                || !fb_held_single.pixel((rect.x + rect.w - 1) as usize, y)
        });
        assert!(
            !single_has_dividers,
            "Held single-page Library omits footer vertical dividers"
        );
    }

    #[test]
    fn touch_hub_covers_boundaries_long_utf8_titles_unknown_progress_and_modal_isolation() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;

        for orientation in ALL_ORIENTATIONS {
            let mut state =
                app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
            state.book_id = app_core::FIRST_SD_BOOK_ID;
            state.active_book_epoch = Some(state.catalog_epoch);
            state.sd_page_count = 40;
            state.sd_total_pages = 0;
            state.sd_chapter_count = 4;
            state.orientation = app_orientation(orientation);
            state.view = AppView::Reading;
            state.reading_overlay = ReadingOverlay::TouchHub;

            // Boundary 1: First chapter, long multi-byte UTF-8 title, partial/unknown total pages.
            state.chapter = 0;
            let req_first = state.render_request(app_core::RenderKind::Page);
            let first_hub = ReadingHubModel {
                book_title: "Über die Entwicklung der Naturwissenschaften — Band I: Einführung in die Botanik",
                chapter_title: "Kapitel 1: Vorwort mit außergewöhnlich langem Titel für den Umbruch",
                custom_font_name: "",
                chapter_index: 0,
                chapter_count: Some(4),
                page_current: None,
                page_total: None,
                can_prev_chapter: false,
                can_next_chapter: true,
                place_pending: false,
                build_percent: Some(35),
                chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
            };
            fb.set_frame(crate::app_render::fb_frame(req_first.orientation));
            fb.clear(true);
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb, req_first, &first_hub, &mut map,
            );
            assert_map_invariants(&map, "TouchHub first chapter");
            assert!(!map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::ChapterPrev)));
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::ChapterNext)));
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::OpenView(AppView::Library))));
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::OpenView(AppView::Chapters))));
            assert!(map.targets().iter().any(|t| t.tap == Some(UiAction::Home)));
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::DismissReadingOverlay)));

            // Modal isolation: progress band, header info, and disabled ChapterPrev swallow;
            // Aa is active on a usable SD surface!
            let hub_layout = ReadingHubLayout::for_frame(
                map.frame_width,
                map.frame_height,
                super::hub_shows_light_rows(req_first),
            );
            let aa_pt = TouchPoint::new(
                hub_layout.actions[2].x + hub_layout.actions[2].w / 2,
                hub_layout.actions[2].y + hub_layout.actions[2].h / 2,
            );
            assert!(matches!(
                map.hit_test(aa_pt),
                HitResult::Target(t)
                    if t.tap == Some(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet))
            ));
            for swallow_rect in [
                hub_layout.header_info,
                hub_layout.progress_band,
                hub_layout.prev_chapter,
            ] {
                let pt = TouchPoint::new(
                    swallow_rect.x + swallow_rect.w / 2,
                    swallow_rect.y + swallow_rect.h / 2,
                );
                assert!(
                    matches!(
                        map.hit_test(pt),
                        HitResult::Target(t) if t.tap.is_none() && t.long_press.is_none()
                    ),
                    "{orientation:?}: {swallow_rect:?} must swallow taps, got {:?}",
                    map.hit_test(pt)
                );
            }
            // No bare-page left/right thirds underneath!
            assert_eq!(
                map.hit_test(TouchPoint::new(10, 10)),
                HitResult::Outside(UiAction::DismissReadingOverlay)
            );
            assert_eq!(
                map.hit_test(TouchPoint::new(map.frame_width - 10, 10)),
                HitResult::Outside(UiAction::DismissReadingOverlay)
            );

            // Boundary 2: Last chapter, missing book/chapter titles, place_pending = true (Aa swallowed).
            state.chapter = 3;
            state.touch_place_pending = true;
            let req_last = state.render_request(app_core::RenderKind::Page);
            let pending_hub = ReadingHubModel {
                book_title: "",
                chapter_title: "",
                custom_font_name: "",
                chapter_index: 3,
                chapter_count: None,
                page_current: None,
                page_total: None,
                can_prev_chapter: false,
                can_next_chapter: false,
                place_pending: true,
                build_percent: None,
                chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
            };
            fb.clear(true);
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb,
                req_last,
                &pending_hub,
                &mut map,
            );
            assert_map_invariants(&map, "TouchHub place_pending");
            assert!(!map
                .targets()
                .iter()
                .any(|t| matches!(t.tap, Some(UiAction::ChapterPrev | UiAction::ChapterNext))));

            assert!(matches!(
                map.hit_test(aa_pt),
                HitResult::Target(t) if t.tap.is_none() && t.long_press.is_none()
            ));

            // Non-rendered overlays on TouchFirst expose no targets (empty plate).
            state.touch_place_pending = false;
            state.reading_overlay = ReadingOverlay::BezelSheet;
            let req_disallowed = state.render_request(app_core::RenderKind::Page);
            fb.clear(true);
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb,
                req_disallowed,
                &first_hub,
                &mut map,
            );
            assert!(
                map.is_empty(),
                "BezelSheet must produce empty map on TouchFirst"
            );
            assert_eq!(map.modal, TouchModal::Plate);
        }

        // Built-in guide suppresses BACK RETURNS HOME and last_button in TouchFirst, preserves in BezelKeys.
        let mut guide_touch =
            app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        guide_touch.view = AppView::Reading;
        guide_touch.last_button = Some(app_core::Button::Confirm);
        let mut guide_bezel = app_core::ReaderState::boot();
        guide_bezel.view = AppView::Reading;
        guide_bezel.last_button = Some(app_core::Button::Confirm);
        let guide_chapters = [
            UiTocItem {
                title: "Welcome",
                level: 1,
                page: 0,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            },
            UiTocItem {
                title: "Navigation",
                level: 1,
                page: 0,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 1,
            },
        ];
        let guide_model = crate::app_render::UiRenderModel {
            active_book: UiBook {
                title: "About This Reader",
                author: "CalendulaOS",
                progress_permille: 0,
                cover: None,
            },
            library_status: UiLibraryStatus::Empty,
            library_entries: &[],
            library_folder: "",
            library_window_start: 0,
            chapters: &guide_chapters,
            chapters_window_start: 0,
            chapters_total: 2,
            chapter_subsections: &[],
            chapter_title: "",
            custom_font_name: "",
        };
        let mut fb_touch = Framebuffer::new();
        let mut fb_bezel = Framebuffer::new();
        crate::app_render::render_request_with_hit_map(
            &mut fb_touch,
            guide_touch.render_request(app_core::RenderKind::Page),
            &guide_model,
            &mut map,
        );
        crate::app_render::render_request(
            &mut fb_bezel,
            guide_bezel.render_request(app_core::RenderKind::Page),
            &guide_model,
        );
        assert_ne!(fb_touch.bytes(), fb_bezel.bytes());
        assert_eq!(map.len(), 5);
        // BezelKeys debug region (y=176 and y=280) has ink on BezelKeys and none on TouchFirst.
        let bezel_hint_ink = (176..196).any(|y| (64..320).any(|x| !fb_bezel.pixel(x, y)));
        let touch_hint_ink = (176..190).any(|y| (64..320).any(|x| !fb_touch.pixel(x, y)));
        assert!(bezel_hint_ink);
        assert!(!touch_hint_ink);

        // Built-in guide TouchHub respects chapters_total from model for can_next_chapter.
        guide_touch.reading_overlay = ReadingOverlay::TouchHub;
        guide_touch.chapter = 1;
        crate::app_render::render_request_with_hit_map(
            &mut fb_touch,
            guide_touch.render_request(app_core::RenderKind::Page),
            &guide_model,
            &mut map,
        );
        assert_map_invariants(&map, "Built-in guide last chapter TouchHub");
        assert!(map
            .targets()
            .iter()
            .any(|t| t.tap == Some(UiAction::ChapterPrev)));
        assert!(!map
            .targets()
            .iter()
            .any(|t| t.tap == Some(UiAction::ChapterNext)));
    }

    #[test]
    fn reading_hub_progress_shows_known_page_count_even_without_chapter_total() {
        let mut buf = [0u8; 96];
        let known_pages_unknown_chapters = ReadingHubModel {
            book_title: "Book",
            chapter_title: "",
            custom_font_name: "",
            chapter_index: 2,
            chapter_count: None,
            page_current: Some(3),
            page_total: Some(12),
            can_prev_chapter: true,
            can_next_chapter: false,
            place_pending: false,
            build_percent: Some(40),
            chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
        };
        assert_eq!(
            super::format_reading_hub_progress(&known_pages_unknown_chapters, &mut buf),
            "Chapter 3 \u{00b7} Page 3 of 12"
        );

        let indexing_only = ReadingHubModel {
            page_current: None,
            page_total: None,
            ..known_pages_unknown_chapters
        };
        assert_eq!(
            super::format_reading_hub_progress(&indexing_only, &mut buf),
            "Chapter 3 \u{00b7} Indexing 40%"
        );

        let unknown_all = ReadingHubModel {
            build_percent: None,
            chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
            ..indexing_only
        };
        assert_eq!(
            super::format_reading_hub_progress(&unknown_all, &mut buf),
            "Chapter 3 \u{00b7} Progress unknown"
        );

        let pending = ReadingHubModel {
            place_pending: true,
            ..indexing_only
        };
        assert_eq!(
            super::format_reading_hub_progress(&pending, &mut buf),
            "Indexing 40% \u{00b7} loading chapter\u{2026}"
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn reading_edge_slide_eligibility_gates_views_overlays_plates_and_orientations() {
        use app_core::{
            AppView, DisplayOrientation, ReaderState, ReadingOverlay, TouchReadingHubCaps,
            UiInputModel,
        };

        let mut map = HitMap::EMPTY;
        let mut fb = Framebuffer::new();
        let empty_model = crate::app_render::UiRenderModel {
            active_book: UiBook {
                title: "Book",
                author: "Author",
                progress_permille: 0,
                cover: None,
            },
            library_status: UiLibraryStatus::Empty,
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
        let orientations = [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::PortraitButtonsRight,
            DisplayOrientation::LandscapeButtonsTop,
        ];

        // 1. Bare Reading on TouchFirst + light available + usable surface enables edge slides across all 4 orientations;
        //    frontlight_available = false disables it; TouchHub / TouchTypeSheet / BezelSheet / place_pending / unreadable disable it.
        for orientation in orientations {
            let mut state = ReaderState::boot()
                .with_input_model(UiInputModel::TouchFirst)
                .with_frontlight_available(true);
            state.orientation = orientation;
            state.view = AppView::Reading;

            let bare_req = state.render_request(app_core::RenderKind::Page);
            fb.set_frame(crate::app_render::fb_frame(bare_req.orientation));
            crate::app_render::render_request_with_hit_map(
                &mut fb,
                bare_req,
                &empty_model,
                &mut map,
            );
            assert!(
                map.edge_slide_enabled,
                "bare Reading with frontlight must enable edge slide in {orientation:?}"
            );

            // frontlight_available = false disables edge slide.
            let no_light = state.with_frontlight_available(false);
            crate::app_render::render_request_with_hit_map(
                &mut fb,
                no_light.render_request(app_core::RenderKind::Page),
                &empty_model,
                &mut map,
            );
            assert!(
                !map.edge_slide_enabled,
                "Reading without frontlight must disable edge slide in {orientation:?}"
            );

            // Overlays disable edge slide.
            for overlay in [
                ReadingOverlay::TouchHub,
                ReadingOverlay::TouchTypeSheet,
                ReadingOverlay::BezelSheet,
            ] {
                let mut over = state;
                over.reading_overlay = overlay;
                crate::app_render::render_request_with_hit_map(
                    &mut fb,
                    over.render_request(app_core::RenderKind::Page),
                    &empty_model,
                    &mut map,
                );
                assert!(
                    !map.edge_slide_enabled,
                    "{overlay:?} must disable edge slide in {orientation:?}"
                );
            }

            // SD book touch_place_pending or unreadable surface disables edge slide.
            let mut pending = state;
            pending.book_id = app_core::ReaderSource::sd(0).book_id();
            pending.touch_place_pending = true;
            crate::app_render::render_request_with_hit_map(
                &mut fb,
                pending.render_request(app_core::RenderKind::Page),
                &empty_model,
                &mut map,
            );
            assert!(!map.edge_slide_enabled);

            let mut unreadable = state;
            unreadable.book_id = app_core::ReaderSource::sd(0).book_id();
            unreadable.unreadable_book = Some(unreadable.book_id);
            crate::app_render::render_request_with_hit_map(
                &mut fb,
                unreadable.render_request(app_core::RenderKind::Page),
                &empty_model,
                &mut map,
            );
            assert!(!map.edge_slide_enabled);

            let mut req_unusable = bare_req;
            req_unusable.touch_reading_hub =
                TouchReadingHubCaps::EMPTY.with_reading_surface_usable(false);
            let model = ReadingHubModel {
                book_title: "Book",
                chapter_title: "",
                custom_font_name: "",
                chapter_index: 0,
                chapter_count: None,
                page_current: Some(1),
                page_total: Some(1),
                can_prev_chapter: false,
                can_next_chapter: false,
                place_pending: false,
                build_percent: None,
                chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
            };
            super::populate_reading_hit_map(req_unusable, &model, &mut map);
            assert!(!map.edge_slide_enabled);
        }

        // 2. Non-Reading views and BezelKeys never enable edge slides, and HitMap overflow clears it.
        for view in [
            AppView::Home,
            AppView::Library,
            AppView::Chapters,
            AppView::Settings,
            AppView::Wireless,
        ] {
            let mut state = ReaderState::boot()
                .with_input_model(UiInputModel::TouchFirst)
                .with_frontlight_available(true);
            state.view = view;
            let req = state.render_request(app_core::RenderKind::Page);
            fb.set_frame(crate::app_render::fb_frame(req.orientation));
            crate::app_render::render_request_with_hit_map(&mut fb, req, &empty_model, &mut map);
            assert!(
                !map.edge_slide_enabled,
                "non-Reading view {view:?} must disable edge slide"
            );
        }

        let mut bezel = ReaderState::boot().with_frontlight_available(true);
        bezel.view = AppView::Reading;
        let req_bezel = bezel.render_request(app_core::RenderKind::Page);
        fb.set_frame(crate::app_render::fb_frame(req_bezel.orientation));
        crate::app_render::render_request_with_hit_map(&mut fb, req_bezel, &empty_model, &mut map);
        assert!(!map.edge_slide_enabled);

        // Overflowed HitMap must force edge_slide_enabled = false.
        let mut overflow = HitMap::EMPTY;
        overflow.reset(
            DisplayOrientation::PortraitButtonsLeft,
            AppView::Reading,
            TouchModal::None,
        );
        overflow.set_edge_slide_enabled(true);
        assert!(overflow.edge_slide_enabled);
        for i in 0..=app_core::touch::MAX_HIT_TARGETS {
            overflow.push(HitTarget::tap_only(
                Rect::new(i as u16, 0, 1, 8),
                UiAction::PageNext,
            ));
        }
        assert!(overflow.overflowed());
        assert!(!overflow.edge_slide_enabled);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn reading_type_sheet_geometry_custom_font_and_pending_hit_map_invariants() {
        use app_core::{AppView, ReaderState, ReadingOverlay, UiInputModel};
        use display::font::{Alignment, FontFamily, FontSize, FontWeight, LineSpacing};

        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;

        for orientation in ALL_ORIENTATIONS {
            let mut state = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
            state.book_id = app_core::FIRST_SD_BOOK_ID;
            state.active_book_epoch = Some(state.catalog_epoch);
            state.sd_page_count = 120;
            state.sd_total_pages = 120;
            state.sd_chapter_count = 10;
            state.orientation = app_orientation(orientation);
            state.view = AppView::Reading;
            state.reading_overlay = ReadingOverlay::TouchTypeSheet;

            let card_top = super::reading_type_sheet_card_top(state.orientation);
            if app_core::is_portrait(state.orientation) {
                assert!(
                    card_top >= 344,
                    "portrait card_top {card_top} must leave >= 344px preview"
                );
            } else {
                assert!(
                    card_top >= 206,
                    "landscape card_top {card_top} must leave >= 206px preview"
                );
            }

            // Boundary / default selection:
            // FontFamily = Literata (no Custom available), FontSize = Medium, FontWeight = Normal,
            // LineSpacing = Normal, Alignment = Justified.
            let model_no_custom = ReadingHubModel {
                book_title: "Middlemarch",
                chapter_title: "Miss Brooke",
                custom_font_name: "",
                chapter_index: 0,
                chapter_count: Some(10),
                page_current: Some(1),
                page_total: Some(120),
                can_prev_chapter: false,
                can_next_chapter: true,
                place_pending: false,
                build_percent: None,
                chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
            };
            let req = state.render_request(app_core::RenderKind::Page);
            fb.set_frame(crate::app_render::fb_frame(req.orientation));
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb,
                req,
                &model_no_custom,
                &mut map,
            );
            assert_map_invariants(&map, "TouchTypeSheet default");
            assert_eq!(map.modal, TouchModal::TypeSheet);
            assert_eq!(map.swipe, SwipePolicy::DISMISS_READING_OVERLAY);
            assert_eq!(map.outside_tap, Some(UiAction::DismissReadingOverlay));
            assert!(!map.edge_slide_enabled);

            // Exact partition of the card: every target stays inside card and covers 100% of card area.
            let sheet_layout =
                super::ReadingTypeSheetLayout::for_frame(map.frame_width, map.frame_height);
            let card = sheet_layout.card;
            let total_area: u32 = map
                .targets()
                .iter()
                .map(|t| {
                    assert!(
                        t.bounds.x >= card.x
                            && t.bounds.y >= card.y
                            && t.bounds.x + t.bounds.w <= card.x + card.w
                            && t.bounds.y + t.bounds.h <= card.y + card.h,
                        "TypeSheet target {:?} escaped card {:?}",
                        t.bounds,
                        card
                    );
                    u32::from(t.bounds.w) * u32::from(t.bounds.h)
                })
                .sum();
            assert_eq!(
                total_area,
                u32::from(card.w) * u32::from(card.h),
                "TypeSheet card must be completely covered with no dismissal gaps"
            );

            // Tapping exposed reading page outside card dismisses the sheet.
            assert_eq!(
                map.hit_test(TouchPoint::new(map.frame_width / 2, card_top / 2)),
                HitResult::Outside(UiAction::DismissReadingOverlay)
            );
            // Tapping non-interactive header area inside card is swallowed.
            // The Settings link sits in the header beside Close.
            assert_eq!(sheet_layout.settings.y, card.y);
            assert_eq!(
                sheet_layout.settings.x + sheet_layout.settings.w,
                sheet_layout.close.x
            );
            let header_controls_x = sheet_layout.settings.x;
            assert_eq!(
                map.hit_test(TouchPoint::new(card.x + 12, card.y + 12)),
                HitResult::Target(HitTarget::swallow(Rect::new(
                    card.x,
                    card.y,
                    header_controls_x - card.x,
                    super::ReadingTypeSheetLayout::HEADER_H,
                )))
            );
            assert_eq!(
                map.hit_test(TouchPoint::new(
                    sheet_layout.settings.x + sheet_layout.settings.w / 2,
                    sheet_layout.settings.y + sheet_layout.settings.h / 2,
                )),
                HitResult::Target(HitTarget::tap_only(
                    sheet_layout.settings,
                    UiAction::OpenView(AppView::Settings),
                ))
            );
            // Margins has a target for each value but the one in use.
            for (margins, offered) in [
                (Margins::Narrow, false),
                (Margins::Book, true),
                (Margins::Wide, true),
            ] {
                assert_eq!(
                    map.targets().iter().any(|t| t.tap
                        == Some(UiAction::SetSetting {
                            key: SettingKey::Margins,
                            value: SettingValue::Margins(margins),
                        })),
                    offered,
                    "{margins:?}"
                );
            }

            // Check that Close, Settings, and only non-selected / non-boundary options register targets.
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::DismissReadingOverlay)));
            assert!(map
                .targets()
                .iter()
                .any(|t| t.tap == Some(UiAction::OpenView(AppView::Settings))));
            assert!(!map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::FontFamily,
                    value: SettingValue::FontFamily(FontFamily::Custom),
                })
            )));
            assert!(!map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::FontWeight,
                    value: SettingValue::FontWeight(FontWeight::Normal),
                })
            )));
            assert!(map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::FontWeight,
                    value: SettingValue::FontWeight(FontWeight::Heavy),
                })
            )));
            assert!(!map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::Alignment,
                    value: SettingValue::Alignment(Alignment::Justified),
                })
            )));
            assert!(map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::Alignment,
                    value: SettingValue::Alignment(Alignment::Left),
                })
            )));
            // Stepping to Merriweather is valid; no prev on Literata.
            assert_eq!(
                map.targets()
                    .iter()
                    .filter(|t| matches!(
                        t.tap,
                        Some(UiAction::SetSetting {
                            key: SettingKey::FontFamily,
                            ..
                        })
                    ))
                    .count(),
                1
            );

            // The control steps through every pack: at the first of three,
            // back is Merriweather and on is the second pack.
            let mut at_first_pack = state;
            at_first_pack.custom_font_available = true;
            at_first_pack.font_pack_count = 3;
            at_first_pack.font_family = FontFamily::Custom;
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb,
                at_first_pack.render_request(app_core::RenderKind::Page),
                &model_no_custom,
                &mut map,
            );
            assert_map_invariants(&map, "TouchTypeSheet first pack");
            for value in [
                SettingValue::FontFamily(FontFamily::Merriweather),
                SettingValue::FontPack(1),
            ] {
                assert!(map.targets().iter().any(|t| t.tap
                    == Some(UiAction::SetSetting {
                        key: SettingKey::FontFamily,
                        value,
                    })));
            }

            // At boundary FontSize::Small and Merriweather with Custom font enabled.
            let mut at_merriweather = state;
            at_merriweather.custom_font_available = true;
            at_merriweather.font_family = FontFamily::Merriweather;
            at_merriweather.font_size = FontSize::Small;
            at_merriweather.line_spacing = LineSpacing::Relaxed;
            let req_custom = at_merriweather.render_request(app_core::RenderKind::Page);
            let mut model_custom = model_no_custom;
            model_custom.custom_font_name = "Bitter Pro";
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb,
                req_custom,
                &model_custom,
                &mut map,
            );
            assert_map_invariants(&map, "TouchTypeSheet custom");
            assert!(map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::FontFamily,
                    value: SettingValue::FontFamily(FontFamily::Custom),
                })
            )));
            assert!(map.targets().iter().any(|t| matches!(
                t.tap,
                Some(UiAction::SetSetting {
                    key: SettingKey::FontFamily,
                    value: SettingValue::FontFamily(FontFamily::Literata),
                })
            )));
            assert_eq!(
                map.targets()
                    .iter()
                    .filter(|t| matches!(
                        t.tap,
                        Some(UiAction::SetSetting {
                            key: SettingKey::FontSize,
                            ..
                        })
                    ))
                    .count(),
                2
            );
            assert_eq!(
                map.targets()
                    .iter()
                    .filter(|t| matches!(
                        t.tap,
                        Some(UiAction::SetSetting {
                            key: SettingKey::LineSpacing,
                            ..
                        })
                    ))
                    .count(),
                2
            );

            // Settings exposes the same direct 3-option pickers for FontSize and LineSpacing.
            let mut settings_shell = base_touch_shell(orientation);
            settings_shell.view = UiView::Settings;
            settings_shell.font_size = FontSize::Small;
            settings_shell.line_spacing = LineSpacing::Relaxed;
            settings_shell.touch_viewport_start = 0;
            crate::render::render_shell_with_hit_map(&mut fb, &settings_shell, &mut map);
            assert_map_invariants(&map, "Settings direct pickers");
            assert_eq!(
                map.targets()
                    .iter()
                    .filter(|t| matches!(
                        t.tap,
                        Some(UiAction::SetSetting {
                            key: SettingKey::FontSize,
                            ..
                        })
                    ))
                    .count(),
                2
            );
            assert_eq!(
                map.targets()
                    .iter()
                    .filter(|t| matches!(
                        t.tap,
                        Some(UiAction::SetSetting {
                            key: SettingKey::LineSpacing,
                            ..
                        })
                    ))
                    .count(),
                2
            );

            // Settings exposes three direct Orientation choices (even when restored in PortraitButtonsRight).
            settings_shell.touch_viewport_start = if app_core::is_portrait(state.orientation) {
                0
            } else {
                5
            };
            crate::render::render_shell_with_hit_map(&mut fb, &settings_shell, &mut map);
            assert_map_invariants(&map, "Settings direct orientation");
            let orient_targets: Vec<DisplayOrientation> = map
                .targets()
                .iter()
                .filter_map(|t| match t.tap {
                    Some(UiAction::SetSetting {
                        key: SettingKey::Orientation,
                        value: SettingValue::Orientation(val),
                    }) => Some(val),
                    _ => None,
                })
                .collect();
            assert_eq!(orient_targets.len(), 2);
            let expected_active = match orientation {
                UiOrientation::PortraitButtonsLeft | UiOrientation::PortraitButtonsRight => {
                    DisplayOrientation::PortraitButtonsLeft
                }
                UiOrientation::LandscapeButtonsBottom => DisplayOrientation::LandscapeButtonsBottom,
                UiOrientation::LandscapeButtonsTop => DisplayOrientation::LandscapeButtonsTop,
            };
            assert!(!orient_targets.contains(&expected_active));
            assert!(!orient_targets.contains(&DisplayOrientation::PortraitButtonsRight));
        }
    }

    #[test]
    fn touch_hub_light_rows_gating_layout_and_targets() {
        use app_core::touch::{
            ContactIdentity, EdgeSide, GestureEvent, LightTracks, SwipeDirection,
        };

        let mut fb = Framebuffer::new();
        let mut fb_no_light = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        let mut bare_map = HitMap::EMPTY;

        let contact = ContactIdentity {
            id: 1,
            frame_epoch: 1,
        };

        for orientation in ALL_ORIENTATIONS {
            for (long_titles, place_pending) in [(false, false), (true, false), (true, true)] {
                let mut base = app_core::ReaderState::boot()
                    .with_input_model(UiInputModel::TouchFirst)
                    .with_frontlight_available(true)
                    .set_frontlight(25, 50);
                base.book_id = app_core::FIRST_SD_BOOK_ID;
                base.active_book_epoch = Some(base.catalog_epoch);
                base.sd_page_count = 40;
                base.sd_total_pages = 40;
                base.sd_chapter_count = 6;
                base.chapter = 2;
                base.page = 11;
                base.orientation = app_orientation(orientation);
                base.view = AppView::Reading;
                base.touch_place_pending = place_pending;

                let hub_model = ReadingHubModel {
                    book_title: if long_titles {
                        "Über die Entwicklung der Naturwissenschaften — Band I: Einführung in die Botanik"
                    } else {
                        "Middlemarch"
                    },
                    chapter_title: if long_titles {
                        "Kapitel 3: Ein außergewöhnlich langer Kapiteltitel für alle Layouts"
                    } else {
                        "Chapter 3"
                    },
                    custom_font_name: "",
                    chapter_index: 2,
                    chapter_count: Some(6),
                    page_current: if place_pending { None } else { Some(12) },
                    page_total: if place_pending { None } else { Some(40) },
                    can_prev_chapter: !place_pending,
                    can_next_chapter: !place_pending,
                    place_pending,
                    build_percent: if place_pending { Some(42) } else { None },
                    chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
                };

                // 1. Bare page keeps edge_slide_enabled == !place_pending and draws no hint.
                base.reading_overlay = ReadingOverlay::None;
                let bare_req = base.render_request(app_core::RenderKind::Page);
                fb.set_frame(crate::app_render::fb_frame(bare_req.orientation));
                fb.clear(true);
                crate::app_render::render_reading_overlay_with_model_and_hit_map(
                    &mut fb,
                    bare_req,
                    &hub_model,
                    &mut bare_map,
                );
                assert_eq!(bare_map.edge_slide_enabled, !place_pending);
                assert!(
                    (0..bare_map.frame_height as usize)
                        .all(|y| (0..bare_map.frame_width as usize).all(|x| fb.pixel(x, y))),
                    "{orientation:?}: bare reading overlay path must leave reading surface clear"
                );

                // 2. TouchHub with frontlight_available = true vs false.
                base.reading_overlay = ReadingOverlay::TouchHub;
                let req_light = base.render_request(app_core::RenderKind::Page);
                let req_no_light = base
                    .with_frontlight_available(false)
                    .render_request(app_core::RenderKind::Page);

                fb.clear(true);
                crate::app_render::render_reading_overlay_with_model_and_hit_map(
                    &mut fb, req_light, &hub_model, &mut map,
                );
                assert_map_invariants(&map, "TouchHub light on");
                assert!(!map.edge_slide_enabled);

                // The hub at any light level lays its targets out the same
                // way, spent minus and plus included, so a repaint for the
                // light keeps the frame a finger is on.
                assert!(map.is_hub_with_light_tracks());
                for (brightness, warmth) in [(0, 0), (100, 100), (60, 30)] {
                    let relit = base
                        .set_frontlight(brightness, warmth)
                        .render_request(app_core::RenderKind::Page);
                    assert!(app_core::render_is_hub_light_repaint(&req_light, &relit));
                    let mut relit_map = HitMap::EMPTY;
                    fb_no_light.set_frame(crate::app_render::fb_frame(relit.orientation));
                    fb_no_light.clear(true);
                    crate::app_render::render_reading_overlay_with_model_and_hit_map(
                        &mut fb_no_light,
                        relit,
                        &hub_model,
                        &mut relit_map,
                    );
                    assert!(
                        map.lays_out_like(&relit_map),
                        "{orientation:?}: {brightness} {warmth}"
                    );
                }

                let mut map_no_light = HitMap::EMPTY;
                fb_no_light.set_frame(crate::app_render::fb_frame(req_no_light.orientation));
                fb_no_light.clear(true);
                crate::app_render::render_reading_overlay_with_model_and_hit_map(
                    &mut fb_no_light,
                    req_no_light,
                    &hub_model,
                    &mut map_no_light,
                );
                assert_map_invariants(&map_no_light, "TouchHub light off");
                assert_eq!(map_no_light.len(), 9);
                assert!(!map_no_light.edge_slide_enabled);
                assert_eq!(map_no_light.light_tracks(), LightTracks::NONE);

                let layout_no_light =
                    ReadingHubLayout::for_frame(map.frame_width, map.frame_height, false);
                assert!(layout_no_light.light.is_none());

                // The light does not depend on the book, so a pending place
                // keeps the rows: two ends and a track each.
                assert_eq!(map.len(), 15);
                let layout_light =
                    ReadingHubLayout::for_frame(map.frame_width, map.frame_height, true);
                let (section, rows) = layout_light.light.expect("light rows present");
                // The touch bounds reach past the card to the frame's edges.
                let reach =
                    rows.map(|row| row.reach(layout_light.card, map.frame_width, map.frame_height));
                assert_eq!(
                    map.light_tracks(),
                    LightTracks {
                        brightness: reach[0].track,
                        warmth: reach[1].track,
                    }
                );
                for (row, reach) in rows.iter().zip(reach.iter()) {
                    assert_eq!((reach.track.x, reach.track.w), (row.track.x, row.track.w));
                }
                // The margin under the card and beside the rows works the
                // rows. Nothing there dismisses the hub.
                let bottom = map.frame_height - 1;
                // Landscape sets the rows side by side, brightness on the left.
                let left_row = usize::from(rows[0].band.y != rows[1].band.y);
                let under = [(1, false), (map.frame_width - 2, true)];
                for (x, up) in under {
                    let pt = TouchPoint::new(x, bottom);
                    let warmth = up || left_row == 1;
                    assert_eq!(
                        map.route_gesture(GestureEvent::Tap {
                            contact,
                            start: pt,
                            end: pt,
                        }),
                        Some(UiAction::StepFrontlight { warmth, up }),
                        "{orientation:?}: {pt:?}"
                    );
                }
                let under_track = TouchPoint::new(rows[1].track.x + 8, bottom);
                assert_eq!(
                    map.light_tracks().at(under_track),
                    Some((EdgeSide::WarmthTrack, reach[1].track))
                );

                // The nine targets above the rows keep their sizes.
                assert_eq!(
                    layout_light.progress_band.h,
                    layout_no_light.progress_band.h
                );
                for (a, b) in map
                    .targets()
                    .iter()
                    .take(9)
                    .zip(map_no_light.targets().iter())
                {
                    assert_eq!(a.tap, b.tap);
                    assert_eq!(a.bounds.w, b.bounds.w);
                    assert_eq!(a.bounds.h, b.bounds.h);
                }

                // The rows draw inside the section and stay clear of the
                // card's bottom border.
                let border_y0 = (layout_light.card.y + layout_light.card.h - 2) as usize;
                let x_min = (layout_light.card.x + 2) as usize;
                let x_max = (layout_light.card.x + layout_light.card.w - 2) as usize;
                assert_eq!(
                    section.y + section.h,
                    layout_light.card.y + layout_light.card.h
                );
                // The ends and the track tile each row, and the rows tile the section.
                let tiled: u32 = rows
                    .iter()
                    .flat_map(|row| [row.minus, row.track, row.plus])
                    .map(|rect| u32::from(rect.w) * u32::from(rect.h))
                    .sum();
                assert_eq!(tiled, u32::from(section.w) * u32::from(section.h));
                assert!(
                    ((section.y as usize + 2)..(border_y0 - 1))
                        .any(|y| (x_min..x_max).any(|x| !fb.pixel(x, y))),
                    "{orientation:?}: expected light rows inside {section:?}"
                );
                assert!(
                    ((border_y0 - 2)..border_y0).all(|y| (x_min..x_max).all(|x| fb.pixel(x, y))),
                    "{orientation:?}: a light row came too close to the card border"
                );

                for (idx, row) in rows.iter().enumerate() {
                    let warmth = idx == 1;
                    // Every control is at least a 56 px target.
                    for rect in [row.minus, row.plus, row.track] {
                        assert!(rect.w >= 56 && rect.h >= 56, "{orientation:?}: {rect:?}");
                    }
                    let center =
                        |rect: Rect| TouchPoint::new(rect.x + rect.w / 2, rect.y + rect.h / 2);
                    let tap = |pt: TouchPoint| {
                        map.route_gesture(GestureEvent::Tap {
                            contact,
                            start: pt,
                            end: pt,
                        })
                    };
                    // The state is at 25 and 50, so neither row is at an end.
                    assert_eq!(
                        tap(center(row.minus)),
                        Some(UiAction::StepFrontlight { warmth, up: false })
                    );
                    assert_eq!(
                        tap(center(row.plus)),
                        Some(UiAction::StepFrontlight { warmth, up: true })
                    );

                    // A tap on the track does not return an action. The recognizer
                    // reads a contact there as a slide, and no swipe starts.
                    for px in [
                        row.track.x,
                        row.track.x + row.track.w / 2,
                        row.track.x + row.track.w - 1,
                    ] {
                        let pt = TouchPoint::new(px, row.track.y + row.track.h / 2);
                        let expected = if warmth {
                            EdgeSide::WarmthTrack
                        } else {
                            EdgeSide::BrightnessTrack
                        };
                        assert_eq!(
                            map.light_tracks().at(pt),
                            Some((expected, reach[idx].track))
                        );
                        assert!(map.swallows_swipe_at(pt));
                        assert_eq!(tap(pt), None);
                        assert_eq!(
                            map.route_gesture(GestureEvent::LongPress {
                                contact,
                                start: pt,
                                current: pt,
                            }),
                            None
                        );
                        for dir in [
                            SwipeDirection::Up,
                            SwipeDirection::Down,
                            SwipeDirection::Left,
                            SwipeDirection::Right,
                        ] {
                            assert_eq!(
                                map.route_gesture(GestureEvent::Swipe {
                                    contact,
                                    direction: dir,
                                    start: pt,
                                    end: pt,
                                }),
                                None
                            );
                        }
                    }
                }
            }

            // A book that cannot be read still leaves the light to set.
            let mut unusable = app_core::ReaderState::boot()
                .with_input_model(UiInputModel::TouchFirst)
                .with_frontlight_available(true);
            unusable.book_id = app_core::FIRST_SD_BOOK_ID;
            unusable.active_book_epoch = Some(unusable.catalog_epoch);
            unusable.sd_page_count = 40;
            unusable.sd_chapter_count = 4;
            unusable.orientation = app_orientation(orientation);
            unusable.view = AppView::Reading;
            unusable.reading_overlay = ReadingOverlay::TouchHub;
            unusable.unreadable_book = Some(unusable.book_id);
            let req_unusable = unusable.render_request(app_core::RenderKind::Page);
            let usable_hub = ReadingHubModel {
                book_title: "Unreadable",
                chapter_title: "",
                custom_font_name: "",
                chapter_index: 0,
                chapter_count: Some(4),
                page_current: None,
                page_total: None,
                can_prev_chapter: false,
                can_next_chapter: false,
                place_pending: false,
                build_percent: None,
                chapter_ticks: crate::chapter_ticks::ChapterTicks::NONE,
            };
            fb.set_frame(crate::app_render::fb_frame(req_unusable.orientation));
            fb.clear(true);
            crate::app_render::render_reading_overlay_with_model_and_hit_map(
                &mut fb,
                req_unusable,
                &usable_hub,
                &mut map,
            );
            assert_eq!(map.len(), 15);
            assert!(!map.edge_slide_enabled);
        }
    }

    #[test]
    fn single_page_touch_lists_omit_page_counts_and_dividers_while_multi_page_keeps_them() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;

        let has_header_count_ink = |fb: &Framebuffer, layout: TouchLayout| -> bool {
            (0..HEADER_H as usize)
                .any(|y| (0..layout.pager_width() as usize).any(|x| !fb.pixel(x, y)))
        };
        let has_divider_ink = |fb: &Framebuffer, rect: Rect| -> (bool, bool) {
            let y0 = (rect.y + 10) as usize;
            let y1 = (rect.y + rect.h - 10) as usize;
            let left = (y0..y1).any(|y| !fb.pixel(rect.x as usize, y));
            let right = (y0..y1).any(|y| !fb.pixel((rect.x + rect.w - 1) as usize, y));
            (left, right)
        };
        let has_footer_rule_and_label =
            |fb: &Framebuffer, layout: TouchLayout, rect: Rect| -> bool {
                let rule_ok = (layout.content_x as usize..layout.content_right as usize)
                    .any(|x| !fb.pixel(x, layout.footer_top as usize));
                let label_ok = ((rect.y + 12) as usize..(rect.y + rect.h - 12) as usize).any(|y| {
                    ((rect.x + 12) as usize..(rect.x + rect.w - 12) as usize)
                        .any(|x| !fb.pixel(x, y))
                });
                rule_ok && label_ok
            };
        let assert_footer_sides_inactive = |map: &HitMap, rect: Rect, label: &str| {
            let cy = rect.y + rect.h / 2;
            let cx = rect.x + rect.w / 2;
            assert!(
                matches!(map.hit_test(TouchPoint::new(cx, cy)), HitResult::Target(t) if t.tap == Some(UiAction::Back)),
                "{label}: center return target missing"
            );
            assert_eq!(
                map.hit_test(TouchPoint::new(rect.x / 2, cy)),
                HitResult::Miss,
                "{label}: left side should be inactive"
            );
            assert_eq!(
                map.hit_test(TouchPoint::new(rect.x + rect.w + rect.x / 2, cy)),
                HitResult::Miss,
                "{label}: right side should be inactive"
            );
        };

        let lib_rows = [crate::UiLibraryRow {
            name: "Book",
            is_folder: false,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "",
            open: false,
        }; 12];

        for orientation in ALL_ORIENTATIONS {
            fb.set_frame(frame_for(orientation));
            let layout = TouchLayout::for_orientation(orientation);
            let rect = layout.return_rect();

            // 1. Library: empty, scanning, single-page root, single-page folder, multi-page first/last,
            // rescan (both single-page and multi-page), and book actions sheet.
            for status in [UiLibraryStatus::Empty, UiLibraryStatus::Scanning] {
                let mut empty_lib = base_touch_shell(orientation);
                empty_lib.view = UiView::Library;
                empty_lib.library_status = status;
                crate::render::render_shell_with_hit_map(&mut fb, &empty_lib, &mut map);
                assert!(!has_header_count_ink(&fb, layout));
                assert_eq!(has_divider_ink(&fb, rect), (false, false));
                assert!(has_footer_rule_and_label(&fb, layout, rect));
                assert_footer_sides_inactive(&map, rect, "Library empty");
                assert_eq!(map.swipe, SwipePolicy::NONE);
            }

            let lib_vis = app_core::touch_library_visible_rows(layout.portrait);
            let mut single_lib = base_touch_shell(orientation);
            single_lib.view = UiView::Library;
            single_lib.library_entries = &lib_rows[..lib_vis];
            single_lib.library_total = lib_vis as u16;
            crate::render::render_shell_with_hit_map(&mut fb, &single_lib, &mut map);
            assert!(!has_header_count_ink(&fb, layout));
            assert_eq!(has_divider_ink(&fb, rect), (false, false));
            assert!(has_footer_rule_and_label(&fb, layout, rect));
            assert_footer_sides_inactive(&map, rect, "Library single root");
            assert_eq!(map.swipe, SwipePolicy::NONE);

            // Folder single-page ("UP" label in center, count and dividers omitted).
            let mut single_folder = single_lib;
            single_folder.touch_library_in_folder = true;
            single_folder.library_folder = "Short Folder";
            crate::render::render_shell_with_hit_map(&mut fb, &single_folder, &mut map);
            assert!(!has_header_count_ink(&fb, layout));
            assert_eq!(has_divider_ink(&fb, rect), (false, false));
            assert!(has_footer_rule_and_label(&fb, layout, rect));
            assert_footer_sides_inactive(&map, rect, "Library single folder");

            // Book actions sheet on a single-page library keeps count/dividers hidden and preserves modal dismissal.
            let mut sheet_lib = single_lib;
            sheet_lib.library_menu = LibraryMenu::Sheet { row: 0 };
            crate::render::render_shell_with_hit_map(&mut fb, &sheet_lib, &mut map);
            assert!(!has_header_count_ink(&fb, layout));
            assert_eq!(has_divider_ink(&fb, rect), (false, false));
            assert!(has_footer_rule_and_label(&fb, layout, rect));
            assert_eq!(
                map.hit_test(TouchPoint::new(rect.x + rect.w / 2, rect.y + rect.h / 2)),
                HitResult::Outside(UiAction::DismissLibraryModal)
            );
            assert_eq!(
                map.hit_test(TouchPoint::new(rect.x / 2, rect.y + rect.h / 2)),
                HitResult::Outside(UiAction::DismissLibraryModal)
            );

            // Rescan on single-page vs multi-page keeps CANCEL in return_rect and matches progressive redraw.
            for (total, expect_multi) in [(lib_vis as u16, false), ((lib_vis * 2) as u16, true)] {
                let mut rescan = base_touch_shell(orientation);
                rescan.view = UiView::Library;
                rescan.library_entries = &lib_rows[..usize::from(total.min(12))];
                rescan.library_total = total;
                rescan.library_rescanning = true;
                rescan.library_move_pending = true;
                rescan.library_rescan_percent = Some(40);
                crate::render::render_shell_with_hit_map(&mut fb, &rescan, &mut map);
                assert_eq!(has_header_count_ink(&fb, layout), expect_multi);
                assert_eq!(
                    has_divider_ink(&fb, rect),
                    (expect_multi, expect_multi),
                    "Library rescan dividers mismatch (multi={expect_multi})"
                );
                assert!(has_footer_rule_and_label(&fb, layout, rect));
                assert_footer_sides_inactive(&map, rect, "Library rescan");
            }

            // Multi-page Library (first page and last page keep count and BOTH dividers).
            let mut multi_lib = base_touch_shell(orientation);
            multi_lib.view = UiView::Library;
            multi_lib.library_entries = &lib_rows;
            multi_lib.library_total = (lib_vis * 2) as u16;
            for (vp, has_prev, has_next) in [(0u16, false, true), (lib_vis as u16, true, false)] {
                multi_lib.touch_viewport_start = vp;
                crate::render::render_shell_with_hit_map(&mut fb, &multi_lib, &mut map);
                assert!(has_header_count_ink(&fb, layout));
                assert_eq!(has_divider_ink(&fb, rect), (true, true));
                assert!(has_footer_rule_and_label(&fb, layout, rect));
                assert_eq!(
                    map.targets()
                        .iter()
                        .any(|t| t.tap == Some(UiAction::ListPagePrev)),
                    has_prev
                );
                assert_eq!(
                    map.targets()
                        .iter()
                        .any(|t| t.tap == Some(UiAction::ListPageNext)),
                    has_next
                );
            }

            // 2. Contents: empty, single-page, and expanding/collapsing across the 1-page threshold.
            let mut empty_toc = base_touch_shell(orientation);
            empty_toc.view = UiView::Chapters;
            empty_toc.chapters_total = 0;
            crate::render::render_shell_with_hit_map(&mut fb, &empty_toc, &mut map);
            assert!(!has_header_count_ink(&fb, layout));
            assert_eq!(has_divider_ink(&fb, rect), (false, false));
            assert!(has_footer_rule_and_label(&fb, layout, rect));
            assert_footer_sides_inactive(&map, rect, "Contents empty");

            // Build a TOC whose top-level chapters fit on 1 page (`max_rows - 1`),
            // and expanding chapter 0 adds 4 subsections -> crosses to 2 pages.
            let toc_vis = app_core::touch_toc_visible_rows(layout.portrait);
            let mut toc_rows = [UiTocItem {
                title: "Part",
                level: 1,
                page: 1,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            }; 16];
            let sub_count = 4usize;
            let parent_count = toc_vis - 1;
            let total_chapters = parent_count + sub_count;
            let mut sub_bits = [0u8; 4];
            let mut c_idx = 0usize;
            // Chapter 0 has subsections 1..=sub_count.
            toc_rows[0].has_subsections = true;
            c_idx += 1;
            for s in 0..sub_count {
                toc_rows[c_idx] = UiTocItem {
                    title: "Sub",
                    level: 2,
                    page: (s + 2) as u32,
                    has_subsections: false,
                    expanded: false,
                    is_subsection: true,
                    chapter: c_idx as u16,
                };
                sub_bits[c_idx / 8] |= 1 << (c_idx % 8);
                c_idx += 1;
            }
            while c_idx < total_chapters {
                toc_rows[c_idx].chapter = c_idx as u16;
                toc_rows[c_idx].page = (c_idx + 1) as u32;
                c_idx += 1;
            }

            let mut toc = base_touch_shell(orientation);
            toc.view = UiView::Chapters;
            toc.chapters = &toc_rows[..total_chapters];
            toc.chapters_total = total_chapters as u16;
            toc.chapter_subsections = &sub_bits;

            // Collapsed -> 1 page: count & dividers omitted.
            toc.chapters_expanded = None;
            crate::render::render_shell_with_hit_map(&mut fb, &toc, &mut map);
            assert!(!has_header_count_ink(&fb, layout));
            assert_eq!(has_divider_ink(&fb, rect), (false, false));
            assert!(has_footer_rule_and_label(&fb, layout, rect));
            assert_footer_sides_inactive(&map, rect, "Contents collapsed");

            // Expanded -> 2 pages: page 1 and page 2 both keep count and BOTH dividers.
            toc.chapters_expanded = Some(0);
            for (vp, has_prev, has_next) in [(0u16, false, true), (toc_vis as u16, true, false)] {
                toc.touch_viewport_start = vp;
                crate::render::render_shell_with_hit_map(&mut fb, &toc, &mut map);
                assert!(has_header_count_ink(&fb, layout));
                assert_eq!(has_divider_ink(&fb, rect), (true, true));
                assert!(has_footer_rule_and_label(&fb, layout, rect));
                assert_eq!(
                    map.targets()
                        .iter()
                        .any(|t| t.tap == Some(UiAction::ListPagePrev)),
                    has_prev
                );
                assert_eq!(
                    map.targets()
                        .iter()
                        .any(|t| t.tap == Some(UiAction::ListPageNext)),
                    has_next
                );
            }

            // Collapsed again -> 1 page: count & dividers disappear again.
            toc.chapters_expanded = None;
            toc.touch_viewport_start = 0;
            crate::render::render_shell_with_hit_map(&mut fb, &toc, &mut map);
            assert!(!has_header_count_ink(&fb, layout));
            assert_eq!(has_divider_ink(&fb, rect), (false, false));
            assert_footer_sides_inactive(&map, rect, "Contents re-collapsed");

            // 3. Settings: Portrait is single-page (omits count & dividers);
            // Landscape is 2 pages (keeps count & both dividers on page 1 and page 2).
            for fl in [false, true] {
                let mut set = base_touch_shell(orientation);
                set.view = UiView::Settings;
                set.frontlight_available = fl;
                if layout.portrait {
                    crate::render::render_shell_with_hit_map(&mut fb, &set, &mut map);
                    assert!(!has_header_count_ink(&fb, layout));
                    assert_eq!(has_divider_ink(&fb, rect), (false, false));
                    assert!(has_footer_rule_and_label(&fb, layout, rect));
                    assert_footer_sides_inactive(&map, rect, "Settings portrait");
                    assert_eq!(map.swipe, SwipePolicy::NONE);
                } else {
                    for (vp, has_prev, has_next) in [(0u16, false, true), (5u16, true, false)] {
                        set.touch_viewport_start = vp;
                        crate::render::render_shell_with_hit_map(&mut fb, &set, &mut map);
                        assert!(has_header_count_ink(&fb, layout));
                        assert_eq!(has_divider_ink(&fb, rect), (true, true));
                        assert!(has_footer_rule_and_label(&fb, layout, rect));
                        assert_eq!(
                            map.targets()
                                .iter()
                                .any(|t| t.tap == Some(UiAction::ListPagePrev)),
                            has_prev
                        );
                        assert_eq!(
                            map.targets()
                                .iter()
                                .any(|t| t.tap == Some(UiAction::ListPageNext)),
                            has_next
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn touch_catalog_refresh_footer_replaces_library_footer_cleanly() {
        for orientation in ALL_ORIENTATIONS {
            let layout = TouchLayout::for_orientation(orientation);
            let rows = [crate::UiLibraryRow {
                name: "Agpy Book",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            }; 12];
            let model = crate::app_render::UiRenderModel {
                active_book: UiBook {
                    title: "Agpy Book",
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

            for menu in [
                app_core::LibraryMenu::None,
                app_core::LibraryMenu::Sheet { row: 0 },
            ] {
                let mut state =
                    app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
                state.orientation = app_orientation(orientation);
                state.view = AppView::Library;
                state.library_count = 15;
                state.library_books = 15;
                state.library_menu = menu;

                let mut base = Framebuffer::new();
                let base_req = state.render_request(app_core::RenderKind::Page);
                crate::app_render::render_request(&mut base, base_req, &model);

                let mut overlaid = Framebuffer::new();
                overlaid.set_frame(base.frame());
                overlaid.copy_from(&base);
                let mut req_25 = base_req;
                req_25.library_rescanning = true;
                req_25.footer_percent = Some(25);
                crate::app_render::render_catalog_refresh_footer(&mut overlaid, req_25);

                let mut updated = Framebuffer::new();
                updated.set_frame(overlaid.frame());
                updated.copy_from(&overlaid);
                let mut req_75 = req_25;
                req_75.footer_percent = Some(75);
                crate::app_render::render_catalog_refresh_footer(&mut updated, req_75);

                let mut expected = Framebuffer::new();
                crate::app_render::render_request(&mut expected, base_req, &model);
                crate::app_render::render_catalog_refresh_footer(&mut expected, req_75);
                assert_eq!(
                    updated.bytes(),
                    expected.bytes(),
                    "TouchFirst Library catalog refresh footer update mismatch for {orientation:?} {menu:?}"
                );

                // Everything at or above footer_top (6th-row descenders, open
                // actions sheet, and pager hairline) must stay untouched.
                let y_top = layout.footer_top as usize;
                for y in 0..=y_top {
                    for x in 0..layout.frame_width as usize {
                        assert_eq!(
                            overlaid.pixel(x, y),
                            base.pixel(x, y),
                            "content/hairline pixel modified at ({x}, {y}) for {orientation:?} {menu:?}"
                        );
                    }
                }

                // Everything below footer_top must match a clean footer overlay
                // with no leftover pager arrows or page number.
                let mut footer_only = Framebuffer::new();
                footer_only.set_frame(overlaid.frame());
                footer_only.clear(true);
                crate::app_render::render_catalog_refresh_footer(&mut footer_only, req_25);
                for y in (y_top + 1)..layout.frame_height as usize {
                    for x in 0..layout.frame_width as usize {
                        assert_eq!(
                            overlaid.pixel(x, y),
                            footer_only.pixel(x, y),
                            "leftover pager pixel at ({x}, {y}) for {orientation:?} {menu:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn touch_catalog_refresh_footer_replaces_home_and_shell_footers_cleanly() {
        let model = crate::app_render::UiRenderModel {
            active_book: UiBook {
                title: "Book",
                author: "Author",
                progress_permille: 0,
                cover: None,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &[],
            library_folder: "",
            library_window_start: 0,
            chapters: &[crate::UiTocItem {
                title: "Chapter 1",
                level: 0,
                page: 0,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            }],
            chapters_window_start: 0,
            chapters_total: 1,
            chapter_subsections: &[],
            chapter_title: "",
            custom_font_name: "",
        };

        for orientation in ALL_ORIENTATIONS {
            let layout = TouchLayout::for_orientation(orientation);
            for view in [
                AppView::Home,
                AppView::Chapters,
                AppView::Settings,
                AppView::Wireless,
            ] {
                let mut state =
                    app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
                state.orientation = app_orientation(orientation);
                state.view = view;
                let base_req = state.render_request(app_core::RenderKind::Page);

                let mut base = Framebuffer::new();
                crate::app_render::render_request(&mut base, base_req, &model);

                let mut overlaid = Framebuffer::new();
                overlaid.set_frame(base.frame());
                overlaid.copy_from(&base);
                let mut req_25 = base_req;
                req_25.library_rescanning = true;
                req_25.footer_percent = Some(25);
                crate::app_render::render_catalog_refresh_footer(&mut overlaid, req_25);

                let mut updated = Framebuffer::new();
                updated.set_frame(overlaid.frame());
                updated.copy_from(&overlaid);
                let mut req_80 = req_25;
                req_80.footer_percent = Some(80);
                crate::app_render::render_catalog_refresh_footer(&mut updated, req_80);

                let mut expected = Framebuffer::new();
                crate::app_render::render_request(&mut expected, base_req, &model);
                crate::app_render::render_catalog_refresh_footer(&mut expected, req_80);
                assert_eq!(
                    updated.bytes(),
                    expected.bytes(),
                    "TouchFirst {view:?} catalog refresh footer update mismatch for {orientation:?}"
                );

                // Verify the hairline and everything above it stay intact on views that draw one.
                if matches!(view, AppView::Home | AppView::Chapters | AppView::Settings) {
                    let y_line = if view == AppView::Home {
                        (layout.frame_height - DOCK_H) as usize
                    } else {
                        layout.footer_top as usize
                    };
                    assert!(
                        (layout.content_x as usize..layout.content_right as usize)
                            .all(|x| !overlaid.pixel(x, y_line)),
                        "hairline above footer/dock must stay intact for {view:?} {orientation:?}"
                    );
                    for y in 0..=y_line {
                        for x in 0..layout.frame_width as usize {
                            assert_eq!(
                                overlaid.pixel(x, y),
                                base.pixel(x, y),
                                "content/hairline pixel modified at ({x}, {y}) for {view:?} {orientation:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A hub on page 4 of a 12-page book in four chapters, marking `ticks`.
    #[cfg(feature = "touch-ui")]
    fn ticked_hub(ticks: crate::chapter_ticks::ChapterTicks) -> ReadingHubModel<'static> {
        ReadingHubModel {
            book_title: "Book",
            chapter_title: "Two",
            custom_font_name: "",
            chapter_index: 1,
            chapter_count: Some(4),
            page_current: Some(4),
            page_total: Some(12),
            can_prev_chapter: true,
            can_next_chapter: true,
            place_pending: false,
            build_percent: None,
            chapter_ticks: ticks,
        }
    }

    #[cfg(feature = "touch-ui")]
    fn hub_frame(request: RenderRequest, hub: &ReadingHubModel<'_>) -> Framebuffer {
        let mut fb = Framebuffer::new();
        fb.set_frame(crate::app_render::fb_frame(request.orientation));
        fb.clear(true);
        crate::app_render::render_reading_overlay_with_model(&mut fb, request, hub);
        fb
    }

    #[cfg(feature = "touch-ui")]
    fn hub_request(orientation: UiOrientation) -> RenderRequest {
        let mut state = app_core::ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        state.book_id = app_core::FIRST_SD_BOOK_ID;
        state.active_book_epoch = Some(state.catalog_epoch);
        state.sd_page_count = 12;
        state.sd_total_pages = 12;
        state.sd_chapter_count = 4;
        state.chapter = 1;
        state.page = 3;
        state.orientation = app_orientation(orientation);
        state.view = AppView::Reading;
        state.reading_overlay = ReadingOverlay::TouchHub;
        state.render_request(app_core::RenderKind::Page)
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn the_hub_marks_each_chapter_break_on_the_page_rule_and_nowhere_else() {
        use crate::chapter_ticks::ChapterTicks;
        let ticks = ChapterTicks::from_start_pages([0, 3, 6, 9], 12);
        for orientation in ALL_ORIENTATIONS {
            let request = hub_request(orientation);
            let plain = hub_frame(request, &ticked_hub(ChapterTicks::NONE));
            let ticked = hub_frame(request, &ticked_hub(ticks));

            let layout = ReadingHubLayout::for_frame(
                plain.frame_width() as u16,
                plain.frame_height() as u16,
                hub_shows_light_rows(request),
            );
            let x = layout.card.x as usize + 20;
            let w = layout.card.w as usize - 40;
            let expected: Vec<usize> = [250usize, 500, 750]
                .iter()
                .map(|permille| x + w * permille / 1000)
                .collect();

            let mut changed: Vec<(usize, usize)> = Vec::new();
            for y in 0..plain.frame_height() {
                for px in 0..plain.frame_width() {
                    if plain.pixel(px, y) != ticked.pixel(px, y) {
                        changed.push((px, y));
                    }
                }
            }
            let mut columns: Vec<usize> = changed.iter().map(|&(px, _)| px).collect();
            columns.dedup();
            columns.sort_unstable();
            columns.dedup();
            assert_eq!(columns, expected, "tick columns for {orientation:?}");

            // Page 4 of 12 fills a third of the rule: past the first break
            // and short of the second.
            let fill_end = x + w * 333 / 1000;
            assert!(expected[0] < fill_end && fill_end < expected[1]);
            let rows = |column: usize| changed.iter().filter(|&&(px, _)| px == column).count();
            // A 7 px tick shows 4 new pixels over the 3 px fill and 6 over
            // the 1 px rule.
            assert_eq!(rows(expected[0]), 4, "tick on the fill for {orientation:?}");
            assert_eq!(rows(expected[1]), 6, "tick on the rule for {orientation:?}");
            assert_eq!(rows(expected[2]), 6, "tick on the rule for {orientation:?}");
            let (top, bottom) = changed
                .iter()
                .fold((usize::MAX, 0), |(top, bottom), &(_, y)| {
                    (top.min(y), bottom.max(y))
                });
            assert_eq!(bottom - top, 6, "ticks span 7 rows for {orientation:?}");
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn the_hub_draws_no_ticks_without_a_page_total_or_with_the_place_pending() {
        use crate::chapter_ticks::ChapterTicks;
        let ticks = ChapterTicks::from_start_pages([0, 3, 6, 9], 12);
        let request = hub_request(UiOrientation::PortraitButtonsLeft);

        // The rule filled by chapter count is not measured in pages.
        let by_chapter = |ticks| ReadingHubModel {
            page_current: None,
            page_total: None,
            ..ticked_hub(ticks)
        };
        assert_eq!(
            hub_frame(request, &by_chapter(ticks)).bytes(),
            hub_frame(request, &by_chapter(ChapterTicks::NONE)).bytes()
        );

        let pending = |ticks| ReadingHubModel {
            place_pending: true,
            ..ticked_hub(ticks)
        };
        assert_eq!(
            hub_frame(request, &pending(ticks)).bytes(),
            hub_frame(request, &pending(ChapterTicks::NONE)).bytes()
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_tick_meets_the_fill_on_the_last_page_of_a_chapter() {
        let (x, y, w) = (20i16, 40i16, 344i16);
        let ticks = crate::chapter_ticks::ChapterTicks::from_start_pages([0, 7], 13);
        // Page 7 of 13 is the last page before the break at page index 7.
        let permille = (7u32 * 1000 / 13) as u16;
        let mut fb = Framebuffer::new();
        fb.set_frame(display::fb::FbFrame::Portrait);
        fb.clear(true);
        progress_rule(&mut fb, x, y, w, permille);
        super::draw_chapter_ticks(&mut fb, x, y, w, ticks.as_slice());

        let fill_end = (x + (w as i32 * i32::from(permille) / 1000) as i16) as usize;
        let above = (y - 2) as usize;
        assert!(
            !fb.pixel(fill_end - 1, (y - 1) as usize),
            "the fill's last column"
        );
        assert!(fb.pixel(fill_end - 1, above), "no tick inside the fill");
        assert!(
            !fb.pixel(fill_end, above),
            "the tick stands against the fill"
        );
        assert!(fb.pixel(fill_end + 1, above));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn crowded_ticks_and_ticks_at_the_ends_are_left_out() {
        // 400 px wide, so a permille is 0.4 px.
        let (x, y, w) = (0i16, 10i16, 400i16);
        let draw = |ticks: &[u16]| {
            let mut fb = Framebuffer::new();
            fb.set_frame(display::fb::FbFrame::Portrait);
            fb.clear(true);
            super::draw_chapter_ticks(&mut fb, x, y, w, ticks);
            (0..fb.frame_width())
                .filter(|&px| !fb.pixel(px, (y - 3) as usize))
                .collect::<Vec<usize>>()
        };

        // 3 px after a tick is dropped and 4 px is drawn, each measured from
        // the last tick drawn.
        assert_eq!(draw(&[500, 508, 510, 518, 520]), vec![200, 204, 208]);

        // Either end of the rule keeps the same clearance.
        assert_eq!(draw(&[0, 9, 10, 500, 990, 991, 1000]), vec![4, 200, 396]);
    }
}
