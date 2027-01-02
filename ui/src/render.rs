//! The Imprint shell: the UI is typeset like a fine book. Three text
//! voices — upright body for content, italic for the book's voice,
//! letterspaced small caps for the device's voice (headings and the
//! margin keys). The four left-bezel buttons get em-dash margin notes
//! aligned beside them (KEY_YS); key order is semantic: slot 1 is the
//! screen's primary action (bold caps), slot 2 the way elsewhere/out,
//! slots 3-4 the paired browse keys. Apparatus shows battery percent
//! only — the device does not tell time.

use crate::{
    join_qr, UiImageMode, UiLibraryStatus, UiOrientation, UiRefreshPolicy, UiShell, UiSyncStatus,
    UiTocItem, UiView,
};
#[cfg(feature = "touch-ui")]
use app_core::touch::{HitMap, HitTarget, SwipePolicy, TouchModal, UiAction};
use display::fb::{FbFrame, Framebuffer};
use display::font::{
    draw_text, literata, literata_display, literata_small, measure_text, BitmapFont, FontStyle,
};
use display::render::fill_rect;
use display::{Rect, HEIGHT, WIDTH};

/// Vertical centers of the four left-bezel buttons on screen,
/// top to bottom: Back, Confirm, Previous, Next. Positioned as a fraction
/// of panel height (the X4's 480 gives the historical 120/200/280/360), so
/// the same button arrangement stays aligned on the X3's differently sized
/// panel rather than bunching toward the top.
const KEY_YS: [i16; 4] = [key_y(120), key_y(200), key_y(280), key_y(360)];

const fn key_y(x4_y: i16) -> i16 {
    (x4_y as i32 * HEIGHT as i32 / 480) as i16
}
const KEY_DASH_X: i16 = 10;
const KEY_LABEL_X: i16 = 40;
const CONTENT_X: i16 = 210;
const CONTENT_RIGHT: i16 = 740;
/// The chapter colophon is a single line with nothing to its right on that row,
/// so it may run past the wrapped-title content column out to the panel margin
/// (matching the centered sleep colophon's edge) before a long name truncates.
const COLOPHON_RIGHT: i16 = 760;
const HEADING_CX: i16 = 480;
/// Right edge for the footer battery readout. It sits in the panel corner
/// with nothing beside it, so it tucks to a 24px inset from the panel edge
/// rather than the content column's value margin — the corner then reads the
/// same in a menu as when reading. Panel-relative (the X4's historical 776).
const FOOTER_RIGHT: i16 = WIDTH as i16 - 24;
const ROW_STEP: i16 = 56;
const FIRST_ROW_Y: i16 = 118;
// Keep the portrait preview area large enough after adding the Margins row.
const SETTINGS_ROW_STEP: i16 = 40;
const LANDSCAPE_SETTINGS_ROW_STEP: i16 = 40;
#[cfg(feature = "touch-ui")]
pub(crate) const MIRRORED_RAIL_X: u16 = 620;
/// Room kept at the end of a folder row for its trailing separator, so the
/// mark that makes it a folder is never the part that gets truncated away.
pub(crate) const FOLDER_MARK_WIDTH: usize = 16;
/// Rows the Library list shows at once. Delegated to `app_core` so rendering
/// and touch hit-testing share one definition.
pub const fn library_visible_rows(portrait: bool) -> usize {
    app_core::library_visible_rows(portrait)
}

/// Footer baseline: 24px up from the panel's bottom edge (the X4's
/// historical 456). Panel-relative so the taller X3 keeps its apparatus in
/// the corner rather than floating it mid-page.
const FOOTER_Y: i16 = HEIGHT as i16 - 24;
/// Baseline-to-baseline leading for the wrapped 46px display title,
/// tighter than the face's default 62px line height as title blocks
/// conventionally are.
pub(crate) const TITLE_LEADING: i16 = 54;

#[derive(Clone, Copy)]
pub(crate) struct ShellLayout {
    mirrored: bool,
    portrait: bool,
    /// Front buttons run pages-first: the key rail's slot labels must sit
    /// beside the buttons that now carry them, so slot lookups rotate the
    /// two pairs.
    pub(crate) pages_left: bool,
    /// Drawing-frame height: the panel's long axis stands upright in
    /// portrait, so vertical furniture (footer, key rail) hangs off this
    /// rather than the panel HEIGHT constant.
    pub(crate) frame_height: i16,
    pub(crate) content_x: i16,
    pub(crate) content_right: i16,
    colophon_right: i16,
    heading_cx: i16,
}

impl ShellLayout {
    pub(crate) const fn for_orientation(orientation: UiOrientation) -> Self {
        match orientation {
            UiOrientation::LandscapeButtonsTop => Self {
                mirrored: true,
                portrait: false,
                pages_left: false,
                frame_height: HEIGHT as i16,
                content_x: WIDTH as i16 - CONTENT_RIGHT,
                content_right: WIDTH as i16 - CONTENT_X,
                colophon_right: WIDTH as i16 - (COLOPHON_RIGHT - CONTENT_RIGHT),
                heading_cx: WIDTH as i16 - HEADING_CX,
            },
            UiOrientation::PortraitButtonsLeft | UiOrientation::PortraitButtonsRight => {
                // The margin rail moves to the bottom edge beside the front
                // buttons, so content spans the frame's full (short) width.
                let width = FbFrame::Portrait.width() as i16;
                Self {
                    mirrored: false,
                    portrait: true,
                    pages_left: false,
                    frame_height: FbFrame::Portrait.height() as i16,
                    content_x: 44,
                    content_right: width - 36,
                    colophon_right: width - 24,
                    heading_cx: width / 2,
                }
            }
            _ => Self {
                mirrored: false,
                portrait: false,
                pages_left: false,
                frame_height: HEIGHT as i16,
                content_x: CONTENT_X,
                content_right: CONTENT_RIGHT,
                colophon_right: COLOPHON_RIGHT,
                heading_cx: HEADING_CX,
            },
        }
    }

    /// Physical key position for a semantic slot. With pages-left front
    /// buttons the two pairs trade places whole, so semantic slots 0-1
    /// (back, primary) draw beside physical positions 2-3 and vice versa.
    const fn key_pos(self, slot: usize) -> i16 {
        if self.pages_left {
            KEY_YS[(slot + 2) % 4]
        } else {
            KEY_YS[slot]
        }
    }

    const fn content_width(self) -> i16 {
        self.content_right - self.content_x
    }

    const fn selection_x(self) -> i16 {
        if self.mirrored {
            self.content_right + 22
        } else {
            self.content_x - 32
        }
    }

    /// Footer baseline: the panel-bottom corner line in landscape; lifted
    /// above the bottom key rail in portrait.
    const fn footer_y(self) -> i16 {
        if self.portrait {
            self.frame_height - 100
        } else {
            FOOTER_Y
        }
    }
}

fn shell_layout(shell: &UiShell<'_>) -> ShellLayout {
    let mut layout = ShellLayout::for_orientation(shell.orientation);
    layout.pages_left = shell.front_pages_left;
    layout
}

#[cfg(feature = "touch-ui")]
struct HitMapSink<'a> {
    map: &'a mut HitMap,
}

#[cfg(not(feature = "touch-ui"))]
struct HitMapSink<'a> {
    _marker: core::marker::PhantomData<&'a mut ()>,
}

#[cfg(feature = "touch-ui")]
fn reset_hit_map_for_shell(hit_map: &mut HitMap, shell: &UiShell<'_>, modal: TouchModal) {
    hit_map.reset(
        app_orientation(shell.orientation),
        app_view(shell.view),
        modal,
    );
}

#[cfg(feature = "touch-ui")]
pub(crate) const fn app_view(view: UiView) -> app_core::AppView {
    match view {
        UiView::Home => app_core::AppView::Home,
        UiView::Library => app_core::AppView::Library,
        UiView::Chapters => app_core::AppView::Chapters,
        UiView::Wireless => app_core::AppView::Wireless,
        UiView::Settings => app_core::AppView::Settings,
    }
}

#[cfg(feature = "touch-ui")]
pub(crate) const fn app_orientation(orientation: UiOrientation) -> app_core::DisplayOrientation {
    match orientation {
        UiOrientation::LandscapeButtonsBottom => {
            app_core::DisplayOrientation::LandscapeButtonsBottom
        }
        UiOrientation::LandscapeButtonsTop => app_core::DisplayOrientation::LandscapeButtonsTop,
        UiOrientation::PortraitButtonsLeft => app_core::DisplayOrientation::PortraitButtonsLeft,
        UiOrientation::PortraitButtonsRight => app_core::DisplayOrientation::PortraitButtonsRight,
    }
}

#[cfg(feature = "touch-ui")]
const fn content_x_span(layout: ShellLayout) -> (u16, u16) {
    if layout.portrait {
        (0, FbFrame::Portrait.width() as u16)
    } else if layout.mirrored {
        (0, MIRRORED_RAIL_X)
    } else {
        (180, WIDTH as u16)
    }
}

#[cfg(feature = "touch-ui")]
const fn rail_midpoint(x4_y: i16) -> u16 {
    ((x4_y as i32 * HEIGHT as i32) / 480) as u16
}

#[cfg(feature = "touch-ui")]
pub(crate) const fn portrait_rail_top(frame_height: i16) -> u16 {
    (frame_height - crate::reading::PORTRAIT_READING_SHEET_HEIGHT) as u16
}

#[cfg(feature = "touch-ui")]
pub(crate) fn push_portrait_rail_key(
    hit_map: &mut HitMap,
    frame_width: u16,
    frame_height: i16,
    pages_left: bool,
    slot: usize,
) {
    let pos = if pages_left { (slot + 2) % 4 } else { slot };
    let m0 = rail_midpoint(160);
    let m1 = rail_midpoint(240);
    let m2 = rail_midpoint(320);
    let (x0, x1) = match pos {
        0 => (0, m0),
        1 => (m0, m1),
        2 => (m1, m2),
        _ => (m2, frame_width),
    };
    let y0 = portrait_rail_top(frame_height);
    let h = crate::reading::PORTRAIT_READING_SHEET_HEIGHT as u16;
    if let Some(action) = dash_slot_action(slot) {
        hit_map.push(HitTarget::tap_only(
            Rect::new(x0, y0, x1.saturating_sub(x0), h),
            action,
        ));
    }
}

#[cfg(feature = "touch-ui")]
const fn dash_slot_action(slot: usize) -> Option<UiAction> {
    let btn = match slot {
        0 => app_core::Button::Back,
        1 => app_core::Button::Confirm,
        2 => app_core::Button::Previous,
        3 => app_core::Button::Next,
        _ => return None,
    };
    Some(UiAction::LegacyButton(btn))
}

#[cfg(feature = "touch-ui")]
const LANDSCAPE_RAIL_EDGE_INSET: u16 = 8;

#[cfg(feature = "touch-ui")]
pub(crate) fn push_landscape_rail_key(hit_map: &mut HitMap, layout: ShellLayout, slot: usize) {
    let y_center = layout.key_pos(slot);
    let top = y_center.saturating_sub(16).max(0) as u16;
    let bottom = (y_center + 33).min(layout.frame_height) as u16;
    let (x0, x1) = if layout.mirrored {
        (
            MIRRORED_RAIL_X,
            (WIDTH as u16).saturating_sub(LANDSCAPE_RAIL_EDGE_INSET - 1),
        )
    } else {
        (LANDSCAPE_RAIL_EDGE_INSET, 180)
    };
    if let Some(action) = dash_slot_action(slot) {
        hit_map.push(HitTarget::tap_only(
            Rect::new(x0, top, x1.saturating_sub(x0), bottom.saturating_sub(top)),
            action,
        ));
    }
}

#[cfg(feature = "touch-ui")]
pub(crate) fn push_horizontal_thirds(hit_map: &mut HitMap, min_x: u16, max_x: u16, y: u16, h: u16) {
    let span = max_x.saturating_sub(min_x);
    if span == 0 || h == 0 {
        return;
    }
    let split1 = min_x + span / 3;
    let split2 = min_x + ((u32::from(span) * 2) / 3) as u16;
    hit_map.push(HitTarget::tap_only(
        Rect::new(min_x, y, split1.saturating_sub(min_x), h),
        UiAction::LegacyButton(app_core::Button::Previous),
    ));
    hit_map.push(HitTarget::tap_only(
        Rect::new(split1, y, split2.saturating_sub(split1), h),
        UiAction::LegacyButton(app_core::Button::Confirm),
    ));
    hit_map.push(HitTarget::tap_only(
        Rect::new(split2, y, max_x.saturating_sub(split2), h),
        UiAction::LegacyButton(app_core::Button::Next),
    ));
}

pub fn render_shell(fb: &mut Framebuffer, shell: &UiShell<'_>) {
    let mut sink: Option<HitMapSink<'_>> = None;
    render_shell_inner(fb, shell, &mut sink);
}

#[cfg(feature = "touch-ui")]
pub fn render_shell_with_hit_map(fb: &mut Framebuffer, shell: &UiShell<'_>, hit_map: &mut HitMap) {
    reset_hit_map_for_shell(hit_map, shell, TouchModal::None);
    let mut sink = Some(HitMapSink { map: hit_map });
    render_shell_inner(fb, shell, &mut sink);
}

fn render_shell_inner(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    #[cfg(feature = "touch-ui")]
    if matches!(shell.input_model, crate::UiInputModel::TouchFirst) {
        crate::touch_render::render_shell(fb, shell, hit_map.as_mut().map(|s| &mut *s.map));
        return;
    }
    fb.clear(true);
    match shell.view {
        UiView::Home => render_home(fb, shell, hit_map),
        UiView::Library => render_library(fb, shell, hit_map),
        UiView::Chapters => render_chapters(fb, shell, hit_map),
        UiView::Wireless => render_wireless(fb, shell, hit_map),
        UiView::Settings => render_settings(fb, shell, hit_map),
    }
}

pub fn render_shell_overlay(fb: &mut Framebuffer, shell: &UiShell<'_>) {
    render_shell(fb, shell);
}

/// Space between a cover and the progress/colophon column beside it.
pub(crate) const COVER_GUTTER: i16 = 36;
/// Where a cover's top stands on the portrait bezel Home screen (below the
/// top-right battery readout at baseline 24).
const BEZEL_COVER_PORTRAIT_TOP: u16 = 48;

/// Bottom edge of the portrait bezel Home cover slot (above the progress rule).
const fn bezel_cover_portrait_bottom(frame_height: i16) -> i16 {
    let rule_y = frame_height - 130;
    rule_y - 24
}

/// Where the key boards' Home draws a cover of `size`: centered above the
/// progress rule in portrait, at the left and mid height in landscape.
pub(crate) fn home_cover_rect(layout: ShellLayout, (width, height): (u16, u16)) -> Rect {
    if layout.portrait {
        let slot_bottom = bezel_cover_portrait_bottom(layout.frame_height);
        let slot_h = (slot_bottom - BEZEL_COVER_PORTRAIT_TOP as i16).max(0) as u16;
        let x = (FbFrame::Portrait.width() as u16).saturating_sub(width) / 2;
        let y = BEZEL_COVER_PORTRAIT_TOP + slot_h.saturating_sub(height) / 2;
        return Rect::new(x, y, width, height);
    }
    let y = (layout.frame_height - height as i16).max(0) as u16 / 2;
    Rect::new(layout.content_x as u16, y, width, height)
}

/// The hairline around a cover, one pixel outside its picture.
pub(crate) fn cover_frame(fb: &mut Framebuffer, rect: Rect) {
    let (x, y) = (rect.x as i16 - 1, rect.y as i16 - 1);
    let (w, h) = (rect.w as i16 + 2, rect.h as i16 + 2);
    hline(fb, x, y, w);
    hline(fb, x, y + h - 1, w);
    fill_rect(fb, Rect::new(x as u16, y as u16, 1, h as u16), false);
    fill_rect(
        fb,
        Rect::new((x + w - 1) as u16, y as u16, 1, h as u16),
        false,
    );
}

/// Home is a title page: big title, the author in letterspaced caps,
/// the progress rule, and a colophon in chapter-and-pages terms.
fn render_home(fb: &mut Framebuffer, shell: &UiShell<'_>, hit_map: &mut Option<HitMapSink<'_>>) {
    fb.clear(true);
    let mut layout = shell_layout(shell);
    // Home direct-maps the physical key column and the reducer ignores the
    // front-pair swap there (see apply_input), so its labels stay put too.
    layout.pages_left = false;
    for (slot, label) in ["library", "continue", "wireless", "settings"]
        .into_iter()
        .enumerate()
    {
        dash_key(fb, layout, slot, label, slot == 1, hit_map);
        if layout.portrait {
            // Home's keys are its whole menu, so portrait names each one
            // above its icon, the primary one in bold as landscape sets it.
            // The other screens' icons stand alone.
            let style = if slot == 1 {
                FontStyle::Bold
            } else {
                FontStyle::Regular
            };
            draw_text_centered(
                fb,
                literata_small(style),
                label,
                layout.key_pos(slot),
                layout.frame_height - PORTRAIT_KEY_LABEL_LIFT,
            );
        }
    }
    #[cfg(feature = "touch-ui")]
    if let Some(sink) = hit_map.as_mut() {
        let (x0, x1) = content_x_span(layout);
        let height = if layout.portrait {
            portrait_rail_top(layout.frame_height)
        } else {
            layout.frame_height as u16
        };
        push_horizontal_thirds(sink.map, x0, x1, 0, height);
        sink.map.set_swipe(SwipePolicy::LEGACY_NAV);
    }

    // A cover stands centered above the progress rule in portrait and beside
    // the progress/colophon column in landscape (no duplicated title/author).
    let cover = shell
        .active_book
        .cover
        .map(|size| home_cover_rect(layout, size));
    let permille = book_progress_permille(
        shell.page,
        shell.page_count,
        shell.active_book.progress_permille,
    );
    if let Some(rect) = cover {
        cover_frame(fb, rect);
        if layout.portrait {
            let rule_w = (layout.content_width() - 60).min(300);
            let rule_y = layout.frame_height - 130;
            home_progress(
                fb,
                shell,
                layout,
                permille,
                (layout.content_x, rule_y, rule_w),
                34,
            );
        } else {
            let text_x = (rect.x + rect.w) as i16 + COVER_GUTTER;
            let rule_w = (layout.content_right - text_x - 60).min(240);
            let rule_y = layout.frame_height / 2 - 16;
            home_progress(fb, shell, layout, permille, (text_x, rule_y, rule_w), 36);
        }
        return;
    }

    let text_x = layout.content_x;
    let text_w = layout.content_right - text_x;

    // Long titles wrap to further lines that grow upward, keeping the
    // author/rule/colophon furniture (and one-line titles) fixed. The
    // portrait title page drops its block deeper into the taller leaf
    // (the same three-eighths position), keeping the block's own leading —
    // and its narrower measure gets a third line, since titles that fill
    // two landscape lines need three upright ones.
    let max_lines = if layout.portrait { 3 } else { 2 };
    let title_font = literata_display();
    let (lines, count, overflow) = wrap_title_lines(
        title_font,
        shell.active_book.title,
        text_w as u16,
        max_lines,
    );
    let title_y = if layout.portrait {
        layout.frame_height * 3 / 8
    } else {
        180
    };
    for (index, line) in lines[..count].iter().enumerate() {
        let y = title_y - TITLE_LEADING * (count - 1 - index) as i16;
        let end = draw_text(fb, title_font, line, text_x, y, false);
        if overflow && index == count - 1 {
            draw_text(fb, title_font, "...", end, y, false);
        }
    }
    if !shell.active_book.author.is_empty() {
        ls_caps(
            fb,
            literata_small(FontStyle::Regular),
            shell.active_book.author,
            text_x,
            title_y + 42,
            3,
        );
    }

    let rule_w = (text_w - 60).min(240);
    home_progress(
        fb,
        shell,
        layout,
        permille,
        (text_x, title_y + 100, rule_w),
        32,
    );
}

/// The foot of Home's book block: the progress rule at `rule`'s x, y and
/// width, the percentage beside it, the chapter colophon `colophon_drop` rows
/// under the rule, and the battery readout.
fn home_progress(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: ShellLayout,
    permille: u16,
    (x, rule_y, rule_w): (i16, i16, i16),
    colophon_drop: i16,
) {
    progress_rule(fb, x, rule_y, rule_w, permille);
    // Write the percentage beside the rule once the book has a position
    // to report. An unmeasured book draws the bare rule.
    if shell.page_count > 0 || permille > 0 {
        let mut buf = [0u8; 8];
        draw_text(
            fb,
            literata_small(FontStyle::Regular),
            percent_label(usize::from(permille.min(1000) / 10), &mut buf),
            x + rule_w + 12,
            rule_y + 5,
            false,
        );
    }

    // Colophon: the chapter name alone, in the book's italic voice.
    // Roman numeral fallback when the book has no usable chapter title.
    draw_chapter_colophon(
        fb,
        shell.chapters,
        shell.chapter,
        shell.chapter_title,
        x,
        rule_y + colophon_drop,
        layout.colophon_right - x,
    );

    draw_battery_percent(fb, layout, shell.battery_percent);
}

pub(crate) fn draw_chapter_colophon(
    fb: &mut Framebuffer,
    chapters: &[UiTocItem<'_>],
    chapter: u16,
    title_override: &str,
    x: i16,
    baseline: i16,
    max_w: i16,
) -> i16 {
    let chapter_name = colophon_chapter_name(chapters, chapter, title_override);
    if chapter_name.is_empty() {
        let mut numeral = [0u8; 16];
        let mut cursor = 0;
        push_roman(&mut numeral, &mut cursor, chapter as usize + 1);
        let numeral = core::str::from_utf8(&numeral[..cursor]).unwrap_or("");
        draw_text(
            fb,
            literata_small(FontStyle::Regular),
            numeral,
            x,
            baseline,
            false,
        )
    } else {
        let italic = literata_small(FontStyle::Italic);
        let shown = fit_text(italic, chapter_name, max_w.max(60) as u16);
        draw_text(fb, italic, shown, x, baseline, false)
    }
}

/// The chapter name the colophon shows: the firmware-resolved title when
/// present (covers the whole book), else the resident list entry.
fn colophon_chapter_name<'a>(
    chapters: &'a [UiTocItem<'a>],
    chapter: u16,
    title_override: &'a str,
) -> &'a str {
    if !title_override.is_empty() {
        return title_override;
    }
    chapters
        .get(chapter as usize)
        .map(|item| item.title)
        .unwrap_or("")
}

/// Width the colophon will occupy, for centered layouts.
pub(crate) fn chapter_colophon_width(
    chapters: &[UiTocItem<'_>],
    chapter: u16,
    title_override: &str,
    max_w: i16,
) -> i16 {
    let chapter_name = colophon_chapter_name(chapters, chapter, title_override);
    if chapter_name.is_empty() {
        let mut numeral = [0u8; 16];
        let mut cursor = 0;
        push_roman(&mut numeral, &mut cursor, chapter as usize + 1);
        let numeral = core::str::from_utf8(&numeral[..cursor]).unwrap_or("");
        measure_text(literata_small(FontStyle::Regular), numeral) as i16
    } else {
        let italic = literata_small(FontStyle::Italic);
        let shown = fit_text(italic, chapter_name, max_w.max(60) as u16);
        measure_text(italic, shown) as i16
    }
}

/// How far through the book `page` is, for the Home and sleep rules. A
/// `page_count` of 0 means the book has not been measured yet, and the
/// caller's `fallback` stands in; any other count is the book's own, one page
/// included, which is read to the end once it is open.
pub fn book_progress_permille(page: u32, page_count: u32, fallback: u16) -> u16 {
    if page_count == 0 {
        return fallback;
    }
    ((page.saturating_add(1).min(page_count) as u64 * 1000) / page_count as u64) as u16
}

/// The 1px rule with a 3px head filled to the reading position.
pub(crate) fn progress_rule(fb: &mut Framebuffer, x: i16, y: i16, w: i16, permille: u16) {
    hline(fb, x, y, w);
    let fill = ((w as i32 * permille.min(1000) as i32) / 1000) as i16;
    fill_rect(
        fb,
        Rect::new(x as u16, (y - 1) as u16, fill.max(2) as u16, 3),
        false,
    );
}

fn push_roman(buf: &mut [u8], cursor: &mut usize, value: usize) {
    const PAIRS: [(usize, &str); 9] = [
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut remaining = value.min(399);
    for (weight, glyphs) in PAIRS {
        while remaining >= weight {
            push_str(buf, cursor, glyphs);
            remaining -= weight;
        }
    }
}

/// Which line the Library footer carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibraryFooterLine {
    /// A picked action's wait or its result has something of its own to say.
    Note,
    /// A pick is waiting on a rescan of the card, which takes seconds on a
    /// large library. Said in place of the position, so the wait does not
    /// read as a hang.
    Rescanning,
    /// Just the position. The teaching line names the sheet key, and that
    /// press does something else here, or nothing.
    Position,
    /// The resting line, which teaches the sheet key.
    Hint,
}

/// What the footer may say, given what the sheet key would do.
///
/// The teaching line is the only thing here that promises a press, so it
/// only appears when that press opens the sheet. A move through the tree
/// swallows it exactly as the sheet being up already redirects it. An action
/// note takes priority, followed by a rescan notice; other waits show position.
fn library_footer_line(
    menu: app_core::LibraryMenu,
    move_pending: bool,
    rescanning: bool,
) -> LibraryFooterLine {
    match menu {
        app_core::LibraryMenu::Busy { .. } | app_core::LibraryMenu::Done { .. } => {
            LibraryFooterLine::Note
        }
        _ if rescanning => LibraryFooterLine::Rescanning,
        app_core::LibraryMenu::Sheet { .. } | app_core::LibraryMenu::Details => {
            LibraryFooterLine::Position
        }
        app_core::LibraryMenu::None if move_pending => LibraryFooterLine::Position,
        app_core::LibraryMenu::None => LibraryFooterLine::Hint,
    }
}

/// Which Library controls the reducer will honour on the next press.
///
/// The rail draws what this says and nothing else, because a label is a
/// promise: every key it names has to do what it says when pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibraryRail {
    /// The actions sheet is up and owns the keys.
    Sheet,
    /// A selected book's static details replace the listing until closed.
    Details,
    /// Something is outstanding, either a picked action or a move through the
    /// tree. The reducer swallows every press but Back, and Back leaves
    /// Library rather than going up a level, so one live key and one word.
    Held,
    /// Nothing outstanding. Back is a level inside a folder and the way out
    /// at the root, and the other three act.
    Live { back: &'static str },
}

/// What Back is called on a screen it leaves for `origin`.
fn back_label(origin: app_core::ReturnOrigin) -> &'static str {
    match origin {
        app_core::ReturnOrigin::Reading => "to book",
        app_core::ReturnOrigin::Home => "home",
    }
}

/// What the rail may offer, given what a press would actually do.
///
/// A wait outranks the sheet: while a move or an action is outstanding the
/// reducer swallows the sheet's keys too, so a rail drawn from the sheet
/// alone would name three presses that go nowhere.
fn library_rail(
    in_folder: bool,
    menu: app_core::LibraryMenu,
    move_pending: bool,
    origin: app_core::ReturnOrigin,
) -> LibraryRail {
    if move_pending || matches!(menu, app_core::LibraryMenu::Busy { .. }) {
        LibraryRail::Held
    } else if matches!(menu, app_core::LibraryMenu::Sheet { .. }) {
        LibraryRail::Sheet
    } else if menu == app_core::LibraryMenu::Details {
        LibraryRail::Details
    } else {
        LibraryRail::Live {
            back: if in_folder { "up" } else { back_label(origin) },
        }
    }
}

/// Clear and draw the Library's resident rows, selection, controls, and footer.
/// Unavailable or empty listings show a status note; rows outside the resident
/// window stay blank. Action and rescan notices replace the position footer.
fn render_library(fb: &mut Framebuffer, shell: &UiShell<'_>, hit_map: &mut Option<HitMapSink<'_>>) {
    fb.clear(true);
    let layout = shell_layout(shell);
    // A relist can fence or clear the resident rows before the reducer sees
    // the replacement event. Never let Details hide the current card status.
    if shell.library_menu == app_core::LibraryMenu::Details
        && shell.library_status == UiLibraryStatus::Ready
    {
        render_library_details(fb, shell, layout, hit_map);
        return;
    }
    let in_folder = !shell.library_folder.is_empty();
    let rail = library_rail(
        in_folder,
        shell.library_menu,
        shell.library_move_pending,
        shell.return_origin,
    );
    let has_listing = shell.library_status == UiLibraryStatus::Ready && shell.library_total > 0;
    let has_entries = has_listing && !shell.library_entries.is_empty();
    let total = shell.library_total as usize;
    let selected_index = (shell.selection as usize).min(total.saturating_sub(1));
    let window_start = shell.library_window_start as usize;
    let selected_entry = if has_entries && (shell.selection as usize) < total {
        (shell.selection as usize)
            .checked_sub(window_start)
            .and_then(|offset| shell.library_entries.get(offset))
    } else {
        None
    };
    let selected_in_window = selected_entry.is_some();
    let visible_rows = library_visible_rows(layout.portrait);
    let start = library_scroll_start(selected_index, total, layout.portrait);
    let selected_visible = selected_in_window;
    let mut no_hit_map: Option<HitMapSink<'_>> = None;
    // No label may promise an action the press will not take.
    match rail {
        LibraryRail::Sheet => {
            dash_key(fb, layout, 0, "cancel", false, hit_map);
            if has_entries {
                dash_key(fb, layout, 1, "select", true, hit_map);
                dash_key(fb, layout, 2, "previous", false, hit_map);
                dash_key(fb, layout, 3, "next", false, hit_map);
            } else {
                #[cfg(feature = "touch-ui")]
                if let Some(sink) = hit_map.as_mut() {
                    sink.map.set_swipe(SwipePolicy::BACK_ONLY);
                }
            }
        }
        // Only the key that works is drawn; the rest of the rail stays bare
        // for the moment the wait takes.
        LibraryRail::Held => {
            dash_key(fb, layout, 0, "home", false, hit_map);
            #[cfg(feature = "touch-ui")]
            if let Some(sink) = hit_map.as_mut() {
                sink.map.modal = TouchModal::LibraryHeld;
                sink.map.set_swipe(SwipePolicy::BACK_ONLY);
            }
        }
        LibraryRail::Details => {
            dash_key(fb, layout, 0, "close", false, hit_map);
            #[cfg(feature = "touch-ui")]
            if let Some(sink) = hit_map.as_mut() {
                sink.map.modal = TouchModal::LibraryDetails;
                sink.map.set_swipe(SwipePolicy::DISMISS_LIBRARY_MODAL);
                sink.map
                    .set_outside_tap(Some(UiAction::DismissLibraryModal));
            }
        }
        // A settled note is dismissed by any press, and that press still
        // acts, so the ordinary rail is honest again.
        LibraryRail::Live { back } => {
            dash_key(fb, layout, 0, back, false, hit_map);
            dash_key(
                fb,
                layout,
                1,
                "open",
                true,
                if selected_visible {
                    hit_map
                } else {
                    &mut no_hit_map
                },
            );
            dash_key(
                fb,
                layout,
                2,
                "previous",
                false,
                if has_listing {
                    hit_map
                } else {
                    &mut no_hit_map
                },
            );
            dash_key(
                fb,
                layout,
                3,
                "next",
                false,
                if has_listing {
                    hit_map
                } else {
                    &mut no_hit_map
                },
            );
            #[cfg(feature = "touch-ui")]
            if let Some(sink) = hit_map.as_mut() {
                sink.map.set_swipe(if has_listing {
                    SwipePolicy::LEGACY_NAV
                } else {
                    SwipePolicy::BACK_ONLY
                });
            }
        }
    }
    // Inside a folder the screen is that folder, and Back is a level rather
    // than the way out; the rail says which so the label matches the press.
    heading(
        fb,
        layout,
        if in_folder {
            fitted_heading(shell.library_folder)
        } else {
            "Library"
        },
    );

    match shell.library_status {
        UiLibraryStatus::NotScanned | UiLibraryStatus::Scanning => {
            centered_note(fb, layout, "reading the card\u{2026}");
            finish_working_screen(fb, shell, layout);
            return;
        }
        UiLibraryStatus::Error => {
            centered_note(fb, layout, "the library is unavailable");
            finish_working_screen(fb, shell, layout);
            return;
        }
        UiLibraryStatus::Empty => {
            centered_note(fb, layout, "no books \u{2014} add EPUB files to /books");
            finish_working_screen(fb, shell, layout);
            return;
        }
        UiLibraryStatus::Ready => {}
    }
    if !has_entries {
        centered_note(fb, layout, "no books \u{2014} add EPUB files to /books");
        finish_working_screen(fb, shell, layout);
        return;
    }

    let body = literata(FontStyle::Regular);
    let _ = &mut no_hit_map;
    let mut y = FIRST_ROW_Y;
    for row in 0..visible_rows {
        let abs = start + row;
        if abs >= total {
            break;
        }
        let Some(entry) = abs
            .checked_sub(window_start)
            .and_then(|offset| shell.library_entries.get(offset))
        else {
            y += ROW_STEP;
            continue;
        };
        if abs == selected_index
            && !matches!(shell.library_menu, app_core::LibraryMenu::Sheet { .. })
        {
            selection_arrow(fb, layout, y);
        }
        // A folder wears a trailing separator, the way it does on a computer.
        // Shape rather than weight or shade: the panel is one bit deep, and a
        // reader who cannot pick out a subtle difference still reads a slash.
        if entry.is_folder {
            let drawn = draw_end_truncated(
                fb,
                body,
                entry.name,
                layout.content_x,
                y,
                (layout.content_width().max(0) as usize).saturating_sub(FOLDER_MARK_WIDTH),
            );
            draw_text_truncated(
                fb,
                body,
                "/",
                layout.content_x + drawn as i16,
                y,
                FOLDER_MARK_WIDTH,
                false,
            );
        } else {
            // The open book is set in bold, as the chapter being read is in
            // Contents. The arrow stays the mark of the selection.
            let font = if entry.open {
                literata(FontStyle::Bold)
            } else {
                body
            };
            draw_library_book(fb, font, layout, entry, shell.library_folder, y);
        }
        #[cfg(feature = "touch-ui")]
        if let Some(sink) = hit_map.as_mut() {
            if matches!(rail, LibraryRail::Live { .. }) {
                let row_idx = row as u8;
                let row_y =
                    (FIRST_ROW_Y - 8 - ROW_STEP / 2) as u16 + (row as u16) * (ROW_STEP as u16);
                let row_h = ROW_STEP as u16;
                let (content_x0, content_x1) = content_x_span(layout);
                if entry.is_folder {
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(
                            content_x0,
                            row_y,
                            content_x1.saturating_sub(content_x0),
                            row_h,
                        ),
                        UiAction::ListRow {
                            view: app_core::AppView::Library,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                } else if !layout.portrait && layout.mirrored {
                    let gut_x0 = (layout.content_right as u16).max(content_x0);
                    let gut_x1 = (layout.content_right as u16 + 40).min(content_x1);
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(content_x0, row_y, gut_x0.saturating_sub(content_x0), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Library,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(gut_x0, row_y, gut_x1.saturating_sub(gut_x0), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Library,
                            row: row_idx,
                            toggle_expand: true,
                        },
                    ));
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(gut_x1, row_y, content_x1.saturating_sub(gut_x1), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Library,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                } else {
                    let gut_x0 = (layout.content_x - 60).max(content_x0 as i16) as u16;
                    let gut_x1 = (layout.content_x as u16).min(content_x1);
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(content_x0, row_y, gut_x0.saturating_sub(content_x0), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Library,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(gut_x0, row_y, gut_x1.saturating_sub(gut_x0), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Library,
                            row: row_idx,
                            toggle_expand: true,
                        },
                    ));
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(gut_x1, row_y, content_x1.saturating_sub(gut_x1), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Library,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                }
            }
        }
        y += ROW_STEP;
    }

    // The actions sheet overlays the list; while it is open, only the sheet's
    // own cursor is shown and its heading names the selected book (the list
    // arrow reappears when the sheet closes). The footer carries a running
    // action's progress and its settled notes.
    if let app_core::LibraryMenu::Sheet { row } = shell.library_menu {
        let mut joined = [0u8; JOINED_TITLE_BYTES];
        let selected_name = selected_entry
            .map(|entry| {
                if entry.is_folder {
                    entry.name
                } else {
                    joined_title(entry, &mut joined).0
                }
            })
            .unwrap_or("this book");
        let mut no_hit_map = None;
        render_library_sheet(
            fb,
            layout,
            selected_name,
            row,
            if matches!(rail, LibraryRail::Sheet) {
                hit_map
            } else {
                &mut no_hit_map
            },
        );
    }
    let footer_line = library_footer_line(
        shell.library_menu,
        shell.library_move_pending,
        shell.library_rescanning,
    );
    let selected_is_book = selected_entry.is_some_and(|entry| !entry.is_folder);
    match footer_line {
        LibraryFooterLine::Note => match shell.library_menu {
            app_core::LibraryMenu::Busy {
                action: app_core::LibraryAction::ClearCache,
                ..
            } => footer_note(fb, layout, "clearing\u{2026}"),
            app_core::LibraryMenu::Done {
                action: app_core::LibraryAction::ClearCache,
                ok,
            } => footer_note(
                fb,
                layout,
                if ok {
                    "cache cleared"
                } else {
                    "cache not cleared"
                },
            ),
            _ => position_footer(fb, layout, selected_index + 1, total),
        },
        LibraryFooterLine::Rescanning => rescan_footer(fb, layout, shell.library_rescan_percent),
        LibraryFooterLine::Position => position_footer(fb, layout, selected_index + 1, total),
        LibraryFooterLine::Hint => {
            if selected_is_book {
                library_footer(
                    fb,
                    layout,
                    selected_index + 1,
                    total,
                    shell.frontlight_available,
                );
            } else {
                position_footer(fb, layout, selected_index + 1, total);
            }
        }
    }
    #[cfg(feature = "touch-ui")]
    if let Some(sink) = hit_map.as_mut() {
        if matches!(rail, LibraryRail::Live { .. })
            && matches!(footer_line, LibraryFooterLine::Hint)
            && selected_is_book
        {
            let (content_x0, content_x1) = content_x_span(layout);
            let hint_top = if layout.portrait {
                layout.footer_y() - 28
            } else {
                layout.footer_y() - 34
            };
            let hint_h = (layout.footer_y() + 17 - hint_top).max(0) as u16;
            sink.map.push(HitTarget::tap_only(
                Rect::new(
                    content_x0,
                    hint_top as u16,
                    content_x1.saturating_sub(content_x0),
                    hint_h,
                ),
                UiAction::OpenLibraryActionsSheet,
            ));
        }
    }
    finish_working_screen(fb, shell, layout);
}

pub(crate) const RESCAN_NOTE: &str = "updating the library\u{2026}";
pub(crate) const RESCAN_RULE_WIDTH: i16 = 200;
/// Room either side of the rescan note and rule, for italic overhang.
pub(crate) const RESCAN_NOTE_PAD: i16 = 8;

/// The note's baseline and the rule's line, straddling the footer line. The
/// redraw clears between them, so both read them from here.
const fn rescan_lines(layout: ShellLayout) -> (i16, i16) {
    (layout.footer_y() - 10, layout.footer_y() + 6)
}

// In the apparatus size, with the rule below carrying how far the scan has got.
fn rescan_footer(fb: &mut Framebuffer, layout: ShellLayout, percent: Option<u8>) {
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

/// Clear the rescan note and progress rule, as wide as the wider of the two
/// and no wider, and draw them again at `percent`. The battery shares the
/// line in landscape, so the clear stops short of the corner.
pub(crate) fn redraw_rescan_footer(
    fb: &mut Framebuffer,
    orientation: UiOrientation,
    percent: Option<u8>,
) {
    let layout = ShellLayout::for_orientation(orientation);
    let font = literata_small(FontStyle::Italic);
    let text_w = measure_text(font, RESCAN_NOTE) as i16;
    let widest = RESCAN_RULE_WIDTH.max(text_w);
    let x = layout.heading_cx - widest / 2 - RESCAN_NOTE_PAD;
    let (note_y, rule_y) = rescan_lines(layout);
    // From above the note's ascent to below the rule's 3px head.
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

/// Clear the entire footer row of any shell view (preserving the landscape
/// battery corner) and draw the rescan note and progress rule at `percent`.
/// When a BezelKeys Library actions sheet is open, position both the clear
/// and progress overlay strictly below the sheet's bottom border.
pub(crate) fn redraw_catalog_refresh_footer(
    fb: &mut Framebuffer,
    orientation: UiOrientation,
    percent: Option<u8>,
    library_touch_hint: bool,
    library_sheet_open: bool,
) {
    let layout = ShellLayout::for_orientation(orientation);
    // The landscape touch hint sits above the footer clear and can reach
    // into the mirrored battery column. Erase its exact glyphs, including
    // their full ascent, without widening the clear into the battery.
    if library_touch_hint && !library_sheet_open && !layout.portrait {
        landscape_library_touch_hint(fb, layout, true);
    }
    let font = literata_small(FontStyle::Italic);
    let (note_y, rule_y) = if library_sheet_open {
        (layout.footer_y() + 2, layout.footer_y() + 14)
    } else {
        rescan_lines(layout)
    };
    let y = if library_sheet_open {
        (note_y - font.baseline as i16).max(layout.footer_y() - 15)
    } else {
        note_y - font.baseline as i16 - 2
    };
    let h = rule_y + 5 - y;
    let (x, right) = if layout.portrait {
        (layout.content_x, layout.content_right)
    } else if layout.mirrored {
        (WIDTH as i16 - FOOTER_RIGHT + 64, WIDTH as i16 - 24)
    } else {
        (24, FOOTER_RIGHT - 64)
    };
    fill_rect(
        fb,
        Rect::new(x as u16, y as u16, (right - x) as u16, h as u16),
        true,
    );
    if library_sheet_open {
        draw_text_centered(fb, font, RESCAN_NOTE, layout.heading_cx, note_y);
        let permille = percent.map_or(0, |p| u16::from(p) * 10);
        progress_rule(
            fb,
            layout.heading_cx - RESCAN_RULE_WIDTH / 2,
            rule_y,
            RESCAN_RULE_WIDTH,
            permille,
        );
    } else {
        rescan_footer(fb, layout, percent);
    }
}

fn indexing_plate_geometry(fb: &Framebuffer) -> (i16, i16, i16) {
    let cx = fb.frame_width() as i16 / 2;
    let note_y = fb.frame_height() as i16 / 2 - 6;
    let rule_y = note_y + 16;
    (cx, note_y, rule_y)
}

fn draw_indexing_plate_content(fb: &mut Framebuffer, percent: Option<u8>) {
    let font = literata_small(FontStyle::Italic);
    let (cx, note_y, rule_y) = indexing_plate_geometry(fb);
    draw_text_centered(fb, font, RESCAN_NOTE, cx, note_y);
    let permille = percent.map_or(0, |p| u16::from(p) * 10);
    progress_rule(
        fb,
        cx - RESCAN_RULE_WIDTH / 2,
        rule_y,
        RESCAN_RULE_WIDTH,
        permille,
    );
}

/// Full-screen centered indexing plate shown when a boot-time catalog scan
/// runs before any normal screen has painted.
pub(crate) fn render_indexing_plate(fb: &mut Framebuffer, percent: Option<u8>) {
    fb.clear(true);
    draw_indexing_plate_content(fb, percent);
}

/// Clear only the centered note and progress rule on an already-painted
/// indexing plate and redraw them at `percent`.
pub(crate) fn redraw_indexing_plate_progress(fb: &mut Framebuffer, percent: Option<u8>) {
    let font = literata_small(FontStyle::Italic);
    let text_w = measure_text(font, RESCAN_NOTE) as i16;
    let widest = RESCAN_RULE_WIDTH.max(text_w);
    let (cx, note_y, rule_y) = indexing_plate_geometry(fb);
    let x = cx - widest / 2 - RESCAN_NOTE_PAD;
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
    draw_indexing_plate_content(fb, percent);
}

fn hinted_position_footer(
    fb: &mut Framebuffer,
    layout: ShellLayout,
    current: usize,
    total: usize,
    hint: &str,
) {
    let italic = literata_small(FontStyle::Italic);
    if layout.portrait {
        draw_text(fb, italic, hint, layout.content_x, layout.footer_y(), false);
        let mut buf = [0u8; 32];
        let mut cursor = 0;
        push_str(&mut buf, &mut cursor, "\u{2013} ");
        push_usize(&mut buf, &mut cursor, current);
        push_str(&mut buf, &mut cursor, " of ");
        push_usize(&mut buf, &mut cursor, total);
        push_str(&mut buf, &mut cursor, " \u{2013}");
        let label = core::str::from_utf8(&buf[..cursor]).unwrap_or("");
        let small = literata_small(FontStyle::Regular);
        let width = measure_text(small, label) as i16;
        draw_text(
            fb,
            small,
            label,
            layout.content_right - width,
            layout.footer_y(),
            false,
        );
    } else if layout.mirrored {
        let width = measure_text(italic, hint) as i16;
        draw_text(fb, italic, hint, WIDTH as i16 - 24 - width, FOOTER_Y, false);
        position_footer(fb, layout, current, total);
    } else {
        draw_text(fb, italic, hint, 24, FOOTER_Y, false);
        position_footer(fb, layout, current, total);
    }
}

/// Library's resting footer teaches the sheet key — the shell's only
/// side-key binding a label cannot sit beside — in the corner the battery
/// leaves free, naming the key by its hold-independent reading function.
/// Portrait's centered position would collide with a corner line, so the
/// line splits: hint left, position right.
fn library_footer(
    fb: &mut Framebuffer,
    layout: ShellLayout,
    current: usize,
    total: usize,
    touch_hint: bool,
) {
    let hint = if touch_hint {
        LIBRARY_TOUCH_HINT
    } else {
        "page-back opens book actions"
    };
    if !layout.portrait && touch_hint {
        // Only X4 Pro has touch controls. Keep its clickable hint in the
        // content hit-test area; preserve the existing non-touch layout and
        // its golden frames for the C3 boards.
        landscape_library_touch_hint(fb, layout, false);
        position_footer(fb, layout, current, total);
    } else {
        hinted_position_footer(fb, layout, current, total, hint);
    }
}

/// The sheet row label for an action.
pub(crate) const fn library_action_row(action: app_core::LibraryAction) -> &'static str {
    match action {
        app_core::LibraryAction::ClearCache => "Clear cache",
        app_core::LibraryAction::Details => "Book details",
    }
}

const LIBRARY_SHEET_HEADER_H: i16 = 46;
const LIBRARY_SHEET_ROW_H: i16 = 48;
const LIBRARY_SHEET_PAD: i16 = 12;

/// The per-book actions sheet: a bordered card over the lower list, headed
/// by the book it acts on, one row per action with the browse cursor.
fn render_library_sheet(
    fb: &mut Framebuffer,
    layout: ShellLayout,
    title: &str,
    row: u8,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    #[cfg(not(feature = "touch-ui"))]
    let _ = hit_map;
    let actions = app_core::LIBRARY_ACTIONS;
    // List every action. A sheet showing only the cursor's row gives no
    // sign that Previous/Next reach another one.
    let height =
        LIBRARY_SHEET_HEADER_H + LIBRARY_SHEET_ROW_H * actions.len() as i16 + LIBRARY_SHEET_PAD;
    let bottom = layout.footer_y() - 16;
    let top = bottom - height;
    let x0 = layout.content_x - 8;
    let x1 = layout.content_right + 8;
    fill_rect(
        fb,
        Rect::new(x0 as u16, top as u16, (x1 - x0) as u16, height as u16),
        true,
    );
    // A 2px frame keeps the card legible over whatever rows it covers.
    for (bx, by, bw, bh) in [
        (x0, top, x1 - x0, 2),
        (x0, bottom - 2, x1 - x0, 2),
        (x0, top, 2, height),
        (x1 - 2, top, 2, height),
    ] {
        fill_rect(
            fb,
            Rect::new(bx as u16, by as u16, bw as u16, bh as u16),
            false,
        );
    }
    let text_x = x0 + 24;
    draw_end_truncated(
        fb,
        literata_small(FontStyle::Italic),
        title,
        text_x,
        top + 29,
        (x1 - x0 - 48).max(0) as usize,
    );
    hline(fb, x0 + 12, top + LIBRARY_SHEET_HEADER_H - 1, x1 - x0 - 24);
    let cursor = row as usize % actions.len().max(1);
    for (index, action) in actions.iter().enumerate() {
        let y = top + LIBRARY_SHEET_HEADER_H + 32 + LIBRARY_SHEET_ROW_H * index as i16;
        if index == cursor {
            draw_text(
                fb,
                literata(FontStyle::Regular),
                "\u{2192}",
                text_x,
                y,
                false,
            );
        }
        draw_text(
            fb,
            literata(FontStyle::Regular),
            library_action_row(*action),
            text_x + 36,
            y,
            false,
        );
    }
    #[cfg(feature = "touch-ui")]
    if let Some(sink) = hit_map.as_mut() {
        sink.map.modal = TouchModal::LibrarySheet;
        sink.map.set_swipe(SwipePolicy::DISMISS_LIBRARY_MODAL);
        sink.map
            .set_outside_tap(Some(UiAction::DismissLibraryModal));
        let x0_u16 = x0.max(0) as u16;
        let card_w = (x1 - x0).max(0) as u16;
        let rows_top = top + LIBRARY_SHEET_HEADER_H;
        let rows_bottom = rows_top + LIBRARY_SHEET_ROW_H * actions.len() as i16;
        sink.map.push(HitTarget::swallow(Rect::new(
            x0_u16,
            top as u16,
            card_w,
            LIBRARY_SHEET_HEADER_H as u16,
        )));
        for index in 0..actions.len() {
            let ry = rows_top + LIBRARY_SHEET_ROW_H * index as i16;
            sink.map.push(HitTarget::tap_only(
                Rect::new(x0_u16, ry as u16, card_w, LIBRARY_SHEET_ROW_H as u16),
                UiAction::LibrarySheetAction { row: index as u8 },
            ));
        }
        sink.map.push(HitTarget::swallow(Rect::new(
            x0_u16,
            rows_bottom as u16,
            card_w,
            (bottom - rows_bottom).max(0) as u16,
        )));
    }
}

/// A cut moves back to a word break only when the word fragment it drops is
/// at most this fraction of the row's width (a twentieth, about two letters).
/// That avoids a one-letter stub without leaving a gap before the mark.
const WORD_SLACK_DIVISOR: u16 = 20;

/// Marks text a row or a catalog record left out: the single ellipsis
/// glyph, which Literata draws narrower than three periods.
pub(crate) const OMISSION: &str = "\u{2026}";

/// Room for a joined catalog title: the stored prefix, an omission mark,
/// and the stored ending.
pub(crate) const JOINED_TITLE_BYTES: usize = proto::catalog::CATALOG_TITLE_BYTES
    + OMISSION.len()
    + proto::catalog::CATALOG_TITLE_SUFFIX_BYTES;

/// Punctuation that dangles next to an omission mark or at the edge of a
/// stripped series name, apostrophes included ("Hitchhiker'").
fn is_join_punctuation(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ',' | ':'
                | ';'
                | '-'
                | '/'
                | '|'
                | '_'
                | '~'
                | '\''
                | '\u{2019}'
                | '\u{2013}'
                | '\u{2014}'
        )
}

/// Deduplicate only overlap proven by the normalized source-title length.
/// Coincidentally repeated text in a long title cannot prove adjacency, and
/// a row without a recorded length keeps an explicit omission mark.
fn title_suffix_continuation<'a>(
    beginning: &str,
    saved_end: &'a str,
    title_len: u8,
) -> (&'a str, bool) {
    if saved_end.is_empty() {
        return ("", false);
    }
    if title_len == 0 {
        return (saved_end, true);
    }
    let stored = beginning.len() + saved_end.len();
    let overlap = stored.saturating_sub(usize::from(title_len));
    if overlap == 0 {
        return (saved_end, usize::from(title_len) > stored);
    }
    // An ending that lies wholly inside the prefix adds nothing to it.
    if overlap <= saved_end.len()
        && saved_end.is_char_boundary(overlap)
        && beginning.ends_with(&saved_end[..overlap])
    {
        return (&saved_end[overlap..], false);
    }
    // Keep the omission mark between corrupt or ambiguous fragments.
    (saved_end, true)
}

/// Return the book's title as one string. A kept ending follows the prefix
/// past their proven overlap, or after an omission mark; the returned flag
/// says the mark is present. One string wraps a straddling word whole.
pub(crate) fn joined_title<'a>(
    book: &crate::UiLibraryRow<'a>,
    buf: &'a mut [u8; JOINED_TITLE_BYTES],
) -> (&'a str, bool) {
    let (continuation, gap) =
        title_suffix_continuation(book.name, book.title_suffix, book.title_len);
    if continuation.is_empty() {
        return (book.name, gap);
    }
    let mut len = 0;
    for part in [book.name, if gap { OMISSION } else { "" }, continuation] {
        let Some(slot) = buf.get_mut(len..len + part.len()) else {
            // The parts exceed what a catalog row holds, so show the name.
            return (book.name, gap);
        };
        slot.copy_from_slice(part.as_bytes());
        len += part.len();
    }
    let buf: &'a [u8; JOINED_TITLE_BYTES] = buf;
    // This function copies whole UTF-8 strings end to end, so the buffer
    // always decodes.
    (core::str::from_utf8(&buf[..len]).unwrap_or(book.name), gap)
}

/// Pull a cut that fell inside a word back to the last word break, when the
/// part of the word it drops measures at most `slack` pixels. A longer
/// fragment keeps the original cut, so a title fills its row.
/// Unspaced scripts keep the cut.
fn head_at_word(font: &BitmapFont, text: &str, cut: usize, slack: u16) -> usize {
    let inside_word = cut < text.len()
        && !text[cut..].starts_with(char::is_whitespace)
        && !text[..cut].ends_with(char::is_whitespace);
    match text[..cut].rfind(char::is_whitespace) {
        Some(at) if inside_word && measure_text(font, &text[at..cut]) <= slack => at,
        _ => cut,
    }
}

/// Move a tail that starts inside a word to a word start: forward to the
/// next word when the tail has one, otherwise back to its own word's start.
/// Unspaced scripts keep the cut.
fn tail_at_word(text: &str, start: usize) -> usize {
    let inside_word = start > 0
        && start < text.len()
        && !text[..start].ends_with(char::is_whitespace)
        && !text[start..].starts_with(char::is_whitespace);
    if !inside_word {
        return start;
    }
    if let Some(at) = text[start..].find(char::is_whitespace) {
        return start + at;
    }
    text[..start]
        .rfind(char::is_whitespace)
        .map_or(start, |at| at + 1)
}

/// A title's visible beginning and end, including a mark when the middle
/// has been omitted. All returned slices remain on UTF-8 boundaries. The
/// list draws through [`middle_parts`]; this form is kept for the tests.
#[cfg(test)]
fn middle_title_parts<'a>(
    font: &BitmapFont,
    beginning: &'a str,
    saved_end: &'a str,
    title_len: u8,
    width: u16,
) -> (&'a str, &'a str, bool) {
    let (continuation, missing_middle) = title_suffix_continuation(beginning, saved_end, title_len);
    middle_parts(font, beginning, continuation, missing_middle, width)
}

/// A title's visible beginning and end once its ending is known:
/// `continuation` follows `beginning` directly unless `missing_middle`. Cuts land between words
/// where the text has spaces, keeping the head the larger part.
fn middle_parts<'a>(
    font: &BitmapFont,
    beginning: &'a str,
    continuation: &'a str,
    missing_middle: bool,
    width: u16,
) -> (&'a str, &'a str, bool) {
    if !missing_middle
        && measure_text(font, beginning).saturating_add(measure_text(font, continuation)) <= width
    {
        return (beginning, continuation, false);
    }
    let room = width.saturating_sub(measure_text(font, OMISSION));
    let tail_source = if continuation.is_empty() {
        beginning
    } else {
        continuation
    };
    // Preserve more of the beginning so titles remain recognizable, but
    // give the final volume/qualifier a guaranteed part of the measure.
    let tail_budget = room * 2 / 5;
    let mut start = tail_source.len();
    for (at, _) in tail_source.char_indices().rev() {
        if measure_text(font, &tail_source[at..]) > tail_budget {
            break;
        }
        start = at;
    }
    // A word start that would take more than three fifths of the room
    // keeps the measured cut instead.
    let measured = start;
    let mut start = tail_at_word(tail_source, start);
    if measure_text(font, &tail_source[start..]) > room * 3 / 5 {
        start = measured;
    }
    let mut tail = tail_source[start..].trim_start_matches(is_join_punctuation);
    if tail.is_empty() {
        tail = &tail_source[start..];
    }
    let fitted = fit_text(
        font,
        beginning,
        room.saturating_sub(measure_text(font, tail)),
    );
    let cut = head_at_word(font, beginning, fitted.len(), room / WORD_SLACK_DIVISOR);
    let mut head = trim_cut_end(&beginning[..cut]);
    if head.is_empty() {
        head = fitted;
    }
    if continuation.is_empty() {
        // These are two slices of the same string: they cannot overlap.
        while head.len() + tail.len() > beginning.len() {
            let advance = tail.chars().next().map_or(0, char::len_utf8);
            if advance == 0 {
                break;
            }
            tail = &tail[advance..];
        }
    }
    (head, tail, true)
}

/// The end of a cut before its omission mark, without dangling punctuation
/// or a period ("story.…").
fn trim_cut_end(text: &str) -> &str {
    text.trim_end_matches(|c| is_join_punctuation(c) || c == '.')
}

/// Cut `text` to `max_w`, keeping room for an omission mark, and return
/// whether it was cut. The cut lands between words where it can.
fn end_truncated<'a>(font: &BitmapFont, text: &'a str, max_w: u16) -> (&'a str, bool) {
    if measure_text(font, text) <= max_w {
        return (text, false);
    }
    let fitted = fit_text(
        font,
        text,
        max_w.saturating_sub(measure_text(font, OMISSION)),
    );
    let cut = head_at_word(font, text, fitted.len(), max_w / WORD_SLACK_DIVISOR);
    let head = trim_cut_end(&text[..cut]);
    (if head.is_empty() { fitted } else { head }, true)
}

/// Draw `text` cut at its end to `max_w`, with an omission mark when cut,
/// and return the width drawn.
pub(crate) fn draw_end_truncated(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    x: i16,
    y: i16,
    max_w: usize,
) -> u16 {
    let (shown, cut) = end_truncated(font, text, max_w.min(u16::MAX as usize) as u16);
    let at = draw_text(fb, font, shown, x, y, false);
    if cut {
        draw_text(fb, font, OMISSION, at, y, false);
        measure_text(font, shown) + measure_text(font, OMISSION)
    } else {
        measure_text(font, shown)
    }
}

/// A volume as the Library shows it: leading zeros and a zero fraction
/// dropped, so a Calibre "1.0" or a padded "01" reads "1". The result is a
/// slice of `volume`.
pub(crate) fn display_volume(volume: &str) -> &str {
    let mut text = volume;
    if let Some((whole, fraction)) = text.split_once('.') {
        let fraction = fraction.trim_end_matches('0');
        text = if fraction.is_empty() {
            whole
        } else {
            &text[..whole.len() + 1 + fraction.len()]
        };
    }
    let zeros = text.bytes().take_while(|&b| b == b'0').count();
    let keep = if text[zeros..].starts_with(|c: char| c.is_ascii_digit()) {
        zeros
    } else {
        // "0", "0.5": the last zero of the whole part stays.
        zeros.saturating_sub(1)
    };
    &text[keep..]
}

/// The volume number at the end of `text` and where it starts: digits with
/// at most one fraction. A dot with no digits before it ("Vol.3") is not
/// part of the number.
fn trailing_number(text: &str) -> Option<(usize, &str)> {
    let digits = |s: &str| s.len() - s.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let last = digits(text);
    if last == 0 {
        return None;
    }
    let mut start = text.len() - last;
    if let Some(before) = text[..start].strip_suffix('.') {
        let whole = digits(before);
        if whole > 0 {
            start = before.len() - whole;
        }
    }
    Some((start, &text[start..]))
}

/// Strip "<marker> <number>" from the end of `text` when the number is the
/// book's volume: "Vol. 3", "vol 3", "Volume 03", "Book 3", "#3". Returns
/// the title before it, without the separator that joined them.
fn strip_volume_marker<'a>(text: &'a str, volume: &str, bracket: Option<char>) -> Option<&'a str> {
    let (start, number) = trailing_number(text)?;
    if display_volume(number) != volume {
        return None;
    }
    let before = text[..start].trim_end();
    let mut head = None;
    for marker in ["volume", "vol.", "vol", "book", "#", "no."] {
        let Some(at) = before.len().checked_sub(marker.len()) else {
            continue;
        };
        if before.is_char_boundary(at)
            && before[at..].eq_ignore_ascii_case(marker)
            && !before[..at].ends_with(char::is_alphanumeric)
        {
            head = Some(before[..at].trim_end());
            break;
        }
    }
    // Inside brackets the number may stand alone: "Title (3)".
    let head = match (head, bracket) {
        (Some(head), _) => head,
        (None, Some(_)) => before,
        (None, None) => return None,
    };
    let head = match bracket {
        Some(open) => head.strip_suffix(open)?.trim_end(),
        None => head,
    };
    let head = head.trim_end_matches(is_join_punctuation);
    head.contains(char::is_alphanumeric).then_some(head)
}

/// Remove a terminal volume marker only if its number agrees with the
/// persisted volume metadata; a bare trailing number stays. `title` must
/// run to the title's real end, as the string from [`joined_title`] does
/// even across an omission mark.
fn title_without_volume_suffix<'a>(title: &'a str, volume: &str) -> &'a str {
    let volume = display_volume(volume);
    for (close, open) in [(')', '('), (']', '[')] {
        if let Some(inner) = title.strip_suffix(close) {
            if let Some(head) = strip_volume_marker(inner.trim_end(), volume, Some(open)) {
                return head;
            }
        }
    }
    strip_volume_marker(title, volume, None).unwrap_or(title)
}

/// `text` without the bracketed notes it ends with, nested ones included:
/// "Vol. 9 (light novel) (Series (novel))" ends at "Vol. 9". An unbalanced
/// bracket stops the stripping.
fn without_trailing_notes(text: &str) -> &str {
    let mut text = text.trim_end();
    while let Some(close) = text.chars().last().filter(|c| matches!(c, ')' | ']')) {
        let open = if close == ')' { '(' } else { '[' };
        let mut depth = 0usize;
        let mut start = None;
        for (at, ch) in text.char_indices().rev() {
            if ch == close {
                depth += 1;
            } else if ch == open {
                depth -= 1;
                if depth == 0 {
                    start = Some(at);
                    break;
                }
            }
        }
        match start {
            Some(at) if at > 0 => text = text[..at].trim_end(),
            _ => break,
        }
    }
    text
}

/// Return a volume row's title without the number its column displays: a
/// matching marker at the end, before bracketed notes ("Series, Vol. 3
/// (Illustrated Edition)" reads "Series (Illustrated Edition)"), or before a
/// subtitle ("Series: Mist"). Drop notes that repeat the title too.
fn title_without_volume<'a>(
    title: &'a str,
    volume: &str,
    buf: &'a mut [u8; JOINED_TITLE_BYTES],
) -> &'a str {
    let shown = title_without_volume_suffix(title, volume);
    if shown.len() < title.len() {
        return shown;
    }
    let bare = without_trailing_notes(title);
    let head = title_without_volume_suffix(bare, volume);
    let marker_in_head = head.len() < bare.len();
    let notes = &title[bare.len()..];
    if marker_in_head || notes_hold_volume(notes, volume) {
        let mut out = TitleWriter::new(buf);
        out.push(head);
        let mut dropped_marker = marker_in_head;
        let mut rest = notes;
        while let Some((note, after)) = next_note(rest) {
            rest = after;
            // Skip the volume note, a note the omission cut off partway, and
            // a note that repeats the title; keep every other note.
            if !dropped_marker && is_volume_note(note, volume) {
                dropped_marker = true;
            } else if !note.contains(OMISSION) && !note_repeats_title(note, head) {
                out.push(" ");
                out.push(note);
            }
        }
        return out.finish().unwrap_or(title);
    }
    let volume = display_volume(volume);
    for (at, _) in title.match_indices([':', '-', '\u{2013}', '\u{2014}']) {
        let separator = title[at..].chars().next().map_or(1, char::len_utf8);
        // A dash separates a subtitle only with spaces around it.
        if !title[at..].starts_with(':')
            && !(title[..at].ends_with(' ') && title[at + separator..].starts_with(' '))
        {
            continue;
        }
        let Some(head) = strip_volume_marker(title[..at].trim_end(), volume, None) else {
            continue;
        };
        let subtitle = title[at + separator..].trim_start();
        if !subtitle.contains(char::is_alphanumeric) {
            continue;
        }
        let mut out = TitleWriter::new(buf);
        out.push(head);
        out.push(": ");
        out.push(subtitle);
        return out.finish().unwrap_or(title);
    }
    title
}

/// Writes whole strings end to end into a title buffer.
struct TitleWriter<'a> {
    buf: &'a mut [u8; JOINED_TITLE_BYTES],
    len: usize,
    fits: bool,
}

impl<'a> TitleWriter<'a> {
    fn new(buf: &'a mut [u8; JOINED_TITLE_BYTES]) -> Self {
        Self {
            buf,
            len: 0,
            fits: true,
        }
    }

    fn push(&mut self, text: &str) {
        match self.buf.get_mut(self.len..self.len + text.len()) {
            Some(slot) => {
                slot.copy_from_slice(text.as_bytes());
                self.len += text.len();
            }
            None => self.fits = false,
        }
    }

    /// Return the text written, or `None` when a part did not fit.
    fn finish(self) -> Option<&'a str> {
        let buf: &'a [u8; JOINED_TITLE_BYTES] = self.buf;
        // The writer copies in only whole UTF-8 strings, so the buffer stays
        // valid UTF-8.
        self.fits
            .then(|| core::str::from_utf8(&buf[..self.len]).ok())
            .flatten()
    }
}

/// Return the first bracketed group of `notes` and what follows it. `notes` is the
/// tail [`without_trailing_notes`] cut off: balanced groups and spaces.
fn next_note(notes: &str) -> Option<(&str, &str)> {
    let notes = notes.trim_start();
    let open = notes.chars().next()?;
    let close = match open {
        '(' => ')',
        '[' => ']',
        _ => return None,
    };
    let mut depth = 0usize;
    for (at, ch) in notes.char_indices() {
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some((&notes[..=at], &notes[at + 1..]));
            }
        }
    }
    None
}

/// Whether a bracketed group is the volume itself: "(Vol. 3)", "[3]".
fn is_volume_note(note: &str, volume: &str) -> bool {
    let inner = note[1..note.len() - 1].trim();
    let Some((start, number)) = trailing_number(inner) else {
        return false;
    };
    let before = inner[..start].trim_end();
    display_volume(number) == display_volume(volume)
        && (before.is_empty()
            || ["volume", "vol.", "vol", "book", "#", "no."]
                .iter()
                .any(|marker| before.eq_ignore_ascii_case(marker)))
}

fn notes_hold_volume(notes: &str, volume: &str) -> bool {
    let mut rest = notes;
    while let Some((note, after)) = next_note(rest) {
        if is_volume_note(note, volume) {
            return true;
        }
        rest = after;
    }
    false
}

/// Whether a note's letters and digits equal the title's, as in "Some
/// Series, Vol. 5 (Some Series)". A note with any other words, such as
/// "(Some Series Complete Edition)", names something the row should keep.
fn note_repeats_title(note: &str, title: &str) -> bool {
    let inner = &note[1..note.len() - 1];
    name_letters(inner).next().is_some() && name_letters(inner).eq(name_letters(title))
}

/// Letters and digits of `text`, ASCII case folded, for loose name matching.
fn name_letters(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
}

/// Whether a folder is named for the book's series: the two names have the
/// same letters and digits, ignoring case and punctuation ("Re-Zero" for
/// "Re:Zero"). A folder named for only the start of a series ("Star" for
/// "Star Wars") does not count.
fn folder_names_series(folder: &str, series: &str) -> bool {
    !series.is_empty() && name_letters(folder).eq(name_letters(series))
}

/// Return the title without the series name it starts with, when the book's
/// series metadata names the folder it sits in: "Ascendance of a Bookworm:
/// Part 3" reads "Part 3" under that folder's heading. A folder name alone
/// is not evidence of a series, so a book without matching series metadata
/// keeps its whole title, as does one where nothing would remain.
fn title_without_series_prefix<'a>(
    title: &'a str,
    book: &crate::UiLibraryRow<'_>,
    folder: &str,
) -> &'a str {
    if !folder_names_series(folder, book.series) {
        return title;
    }
    // The two names agree, so either spelling may be the one the title uses.
    let mut best = title;
    for name in [book.series, folder] {
        let Some(head) = title.get(..name.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(name)
            || title[name.len()..].starts_with(char::is_alphanumeric)
        {
            continue;
        }
        let rest = title[name.len()..].trim_start_matches(is_join_punctuation);
        if rest.contains(char::is_alphanumeric) && rest.len() < best.len() {
            best = rest;
        }
    }
    best
}

/// Keep this much space between a title and its volume so the two cannot
/// touch.
const LIBRARY_VOLUME_GAP: usize = 12;

/// Return the volume's own width, so a single digit takes little room from
/// the title. A cut "100…" for 1000.5 would read as another volume, so a
/// wide one stays whole.
fn library_volume_width(font: &BitmapFont, volume: &str) -> usize {
    usize::from(measure_text(font, volume))
}

/// Right-align the volume at the row's right edge and return its width.
fn draw_library_volume_at(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    content_right: i16,
    volume: &str,
    y: i16,
) -> usize {
    let width = library_volume_width(font, volume);
    draw_text(fb, font, volume, content_right - width as i16, y, false);
    width
}

/// Draw one book row of the list. With a volume, the title starts after the
/// arrow without the repeated volume marker or series name, is cut at its
/// end, and the volume sits at the right edge. With none, the title takes
/// the whole row and a middle cut keeps the ending, where a "Book 3" may sit.
fn draw_library_book(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    layout: ShellLayout,
    book: &crate::UiLibraryRow<'_>,
    folder: &str,
    y: i16,
) {
    draw_library_book_in_measure(
        fb,
        font,
        layout.content_x,
        layout.content_right,
        book,
        folder,
        y,
    );
}

pub(crate) fn draw_library_book_in_measure(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    content_x: i16,
    content_right: i16,
    book: &crate::UiLibraryRow<'_>,
    folder: &str,
    y: i16,
) {
    let width = (content_right - content_x).max(0) as usize;
    let volume = display_volume(book.volume);
    let mut joined = [0; JOINED_TITLE_BYTES];
    if volume.is_empty() {
        // A title joined across a proven overlap is cut as one string, so
        // its tail can reach back past the stored ending.
        let (title, gap) = joined_title(book, &mut joined);
        let (beginning, continuation) = if gap {
            let (continuation, _) =
                title_suffix_continuation(book.name, book.title_suffix, book.title_len);
            (book.name, continuation)
        } else {
            (title, "")
        };
        let (head, tail, omitted) = middle_parts(
            font,
            title_without_series_prefix(beginning, book, folder),
            continuation,
            gap,
            width.min(usize::from(u16::MAX)) as u16,
        );
        let mut at = draw_text(fb, font, head, content_x, y, false);
        if omitted {
            at = draw_text(fb, font, OMISSION, at, y, false);
        }
        draw_text(fb, font, tail, at, y, false);
        return;
    }
    let column = draw_library_volume_at(fb, font, content_right, volume, y) + LIBRARY_VOLUME_GAP;
    let (title, _) = joined_title(book, &mut joined);
    let mut shown = [0; JOINED_TITLE_BYTES];
    let title = title_without_volume(title, volume, &mut shown);
    draw_end_truncated(
        fb,
        font,
        title_without_series_prefix(title, book, folder),
        content_x,
        y,
        width.saturating_sub(column),
    );
}

/// Break a file name over at most two lines. Names rarely have spaces, so
/// a line may also end after `_` or `-`, or before a `.` so an extension
/// moves down whole. With no such break in the line's second half, the line
/// ends where the measure ends.
pub(crate) fn wrap_file_name<'a>(
    font: &BitmapFont,
    name: &'a str,
    max_w: u16,
) -> ([&'a str; 2], usize, bool) {
    if measure_text(font, name) <= max_w {
        return ([name, ""], 1, false);
    }
    let fitted = fit_text(font, name, max_w);
    let cut = match fitted.rfind([' ', '_', '-', '.']) {
        Some(at) if fitted[at..].starts_with('.') && at * 2 >= fitted.len() => at,
        Some(at) if (at + 1) * 2 >= fitted.len() => at + 1,
        _ => fitted.len(),
    };
    let (second, overflow) = end_truncated(font, name[cut..].trim_start(), max_w);
    ([name[..cut].trim_end(), second], 2, overflow)
}

/// The label column beside Book details values in landscape.
pub(crate) const DETAILS_LABEL_WIDTH: i16 = 96;

/// Draw the read-only Book details sheet: the catalog's prefix and ending
/// joined and wrapped as one title, then the series, volume and file name
/// when the book has them. An omission mark stands in for a middle the
/// catalog could not keep.
fn render_library_details(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    layout: ShellLayout,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    // Back, Confirm and the sheet key all close it; one label says so.
    dash_key(fb, layout, 0, "close", false, hit_map);
    #[cfg(feature = "touch-ui")]
    if let Some(sink) = hit_map.as_mut() {
        sink.map.modal = TouchModal::LibraryDetails;
        sink.map.set_swipe(SwipePolicy::DISMISS_LIBRARY_MODAL);
        sink.map
            .set_outside_tap(Some(UiAction::DismissLibraryModal));
    }
    heading(fb, layout, "Book details");

    let selected = (shell.selection as usize)
        .checked_sub(shell.library_window_start as usize)
        .and_then(|offset| shell.library_entries.get(offset))
        .filter(|entry| !entry.is_folder);
    let Some(book) = selected else {
        centered_note(fb, layout, "book details unavailable");
        finish_working_screen(fb, shell, layout);
        return;
    };
    let label_font = literata_small(FontStyle::Italic);
    let body_font = literata(FontStyle::Regular);
    let x = layout.content_x;
    let width = layout.content_width().max(0);
    // Portrait stacks each label over its value. Landscape is too short for
    // that with every field present, so labels sit beside their values.
    let (value_x, label_step, line_step, field_gap) = if layout.portrait {
        (x, 32, 38, 18)
    } else {
        (x + DETAILS_LABEL_WIDTH, 0, 36, 14)
    };
    let value_width = (width - (value_x - x)).max(0) as u16;
    let mut joined = [0; JOINED_TITLE_BYTES];
    let (title, gap) = joined_title(book, &mut joined);
    let mut y = 112;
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
        footer_note(fb, layout, "long title: beginning and end shown");
    }
    finish_working_screen(fb, shell, layout);
}

/// An italic footer-line note in the position footer's place.
fn footer_note(fb: &mut Framebuffer, layout: ShellLayout, text: &str) {
    draw_text_centered(
        fb,
        literata_small(FontStyle::Italic),
        text,
        layout.heading_cx,
        layout.footer_y(),
    );
}

/// Absolute catalog index of the first visible Library row that keeps
/// `selection` on screen. Shared by the renderer and `app_core`.
pub fn library_scroll_start(selection: usize, total: usize, portrait: bool) -> usize {
    app_core::aligned_page_start(selection, total, library_visible_rows(portrait))
}

// The contents page uses tight index rows — a real table of contents,
// not a menu: title, dot leaders, the chapter's book page right-aligned.
const TOC_ROW_STEP: i16 = 36;

pub const fn toc_visible_rows(portrait: bool) -> usize {
    app_core::toc_visible_rows(portrait)
}

/// Absolute TOC index of the first visible Contents row that keeps
/// `selection` on screen, shifting down when `selection` is an expanded parent
/// so its subsections become visible.
pub const fn toc_scroll_start_with_children(
    selection: usize,
    total: usize,
    portrait: bool,
    expanded_children: usize,
) -> usize {
    app_core::toc_scroll_start_with_children(
        selection,
        total,
        toc_visible_rows(portrait),
        expanded_children,
    )
}

/// Absolute TOC index of the first visible Contents row that keeps
/// `selection` on screen. Shared by the renderer and `app_core`.
pub const fn toc_scroll_start(selection: usize, total: usize, portrait: bool) -> usize {
    toc_scroll_start_with_children(selection, total, portrait, 0)
}

fn render_chapters(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    fb.clear(true);
    let layout = shell_layout(shell);
    let mut no_hit_map: Option<HitMapSink<'_>> = None;
    dash_key(fb, layout, 0, "close", false, hit_map);
    dash_key(fb, layout, 1, "open", true, &mut no_hit_map);
    dash_key(fb, layout, 2, "previous", false, &mut no_hit_map);
    dash_key(fb, layout, 3, "next", false, &mut no_hit_map);
    #[cfg(feature = "touch-ui")]
    if let Some(sink) = hit_map.as_mut() {
        sink.map.set_swipe(SwipePolicy::BACK_ONLY);
    }
    heading(fb, layout, "Contents");

    let total = (shell.chapters_total as usize).max(shell.chapters.len());
    if total == 0 || shell.chapters.is_empty() {
        centered_note(fb, layout, "no chapters found");
        finish_working_screen(fb, shell, layout);
        return;
    }

    // The full chapter list streams off the card (~a second); until it lands
    // the resident list can be shorter than the reading position. A cursor
    // past its end must not snap back to the last resident row -- that paints
    // a wrong chapter that "jumps" forward on the first key. Hold a note until
    // the real list arrives and the selection is in range.
    if shell.selection as usize >= total {
        centered_note(fb, layout, "loading contents\u{2026}");
        finish_working_screen(fb, shell, layout);
        return;
    }

    let window_start = shell.chapters_window_start as usize;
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
                .map(|item| {
                    if !item.is_subsection {
                        *current_parent = Some(c as u16);
                    }
                    item.is_visible()
                })
                .unwrap_or(true)
        }
    };

    // First pass: count visible items across the complete logical TOC,
    // locate the selection ordinal among visible items, and detect whether
    // the selected chapter can expand/collapse via PagePrevious.
    let mut visible_total = 0usize;
    let mut selected_visible = 0usize;
    let mut expanded_parent_visible = None;
    let mut expanded_children = 0usize;
    let mut selected_is_sub = false;
    let mut selected_has_parent = false;
    let mut selected_has_subsections = false;
    let mut current_parent = None;
    let selection = shell.selection as usize;

    for c in 0..total {
        let is_sub = if !shell.chapter_subsections.is_empty() {
            is_sub_bit(c)
        } else {
            c.checked_sub(window_start)
                .and_then(|offset| shell.chapters.get(offset))
                .is_some_and(|item| item.is_subsection)
        };
        let parent_before = current_parent;
        let is_vis = is_chapter_visible(c, &mut current_parent);
        if c == selection {
            selected_is_sub = is_sub;
            selected_has_parent = is_sub && parent_before.is_some();
            selected_has_subsections = if !shell.chapter_subsections.is_empty() {
                !is_sub && c + 1 < total && is_sub_bit(c + 1)
            } else {
                !is_sub
                    && c.checked_sub(window_start)
                        .and_then(|offset| shell.chapters.get(offset))
                        .is_some_and(|item| item.has_subsections)
            };
        }
        if is_vis {
            if shell.chapters_expanded == Some(c as u16) && !is_sub {
                expanded_parent_visible = Some(visible_total);
            } else if is_sub
                && expanded_parent_visible.is_some()
                && current_parent == shell.chapters_expanded
            {
                expanded_children += 1;
            }
            if c <= selection {
                selected_visible = visible_total;
            }
            visible_total += 1;
        }
    }

    if visible_total == 0 {
        centered_note(fb, layout, "no chapters found");
        finish_working_screen(fb, shell, layout);
        return;
    }

    let selected = selected_visible.min(visible_total - 1);
    let (start_visible, max_rows) = app_core::bezel_toc_viewport(
        selected,
        visible_total,
        toc_visible_rows(layout.portrait),
        expanded_parent_visible.map(|parent| (parent, expanded_children)),
    );
    let side_hint = if (selected_is_sub && selected_has_parent)
        || (selected_has_subsections && shell.chapters_expanded == Some(shell.selection))
    {
        Some("page-back collapses sections")
    } else if selected_has_subsections {
        Some("page-back expands sections")
    } else {
        None
    };

    // Second pass: draw rows within the visible window.
    let mut current_visible = 0usize;
    let mut current_parent = None;
    let mut y = FIRST_ROW_Y;
    let mut rows_drawn = 0;
    let mut selected_chapter_drawn = false;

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
            if c == shell.selection as usize {
                selection_arrow(fb, layout, y);
                selected_chapter_drawn = true;
            }
            draw_toc_row(fb, layout, item, c, y, c == shell.chapter as usize);
            #[cfg(feature = "touch-ui")]
            if let Some(sink) = hit_map.as_mut() {
                let (content_x0, content_x1) = content_x_span(layout);
                let row_y = (FIRST_ROW_Y - 8 - TOC_ROW_STEP / 2) as u16
                    + (rows_drawn as u16) * (TOC_ROW_STEP as u16);
                let row_h = TOC_ROW_STEP as u16;
                let row_idx = rows_drawn as u8;
                if item.has_subsections {
                    let indent = layout.content_x + (item.level.saturating_sub(1) as i16 * 18);
                    let content_hi = content_x1.max(content_x0) as i16;
                    let chev_x0 = (indent - 60).clamp(content_x0 as i16, content_hi) as u16;
                    let chev_x1 = (indent + 40).clamp(chev_x0 as i16, content_hi) as u16;
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(content_x0, row_y, chev_x0.saturating_sub(content_x0), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Chapters,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(chev_x0, row_y, chev_x1.saturating_sub(chev_x0), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Chapters,
                            row: row_idx,
                            toggle_expand: true,
                        },
                    ));
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(chev_x1, row_y, content_x1.saturating_sub(chev_x1), row_h),
                        UiAction::ListRow {
                            view: app_core::AppView::Chapters,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                } else {
                    sink.map.push(HitTarget::tap_only(
                        Rect::new(
                            content_x0,
                            row_y,
                            content_x1.saturating_sub(content_x0),
                            row_h,
                        ),
                        UiAction::ListRow {
                            view: app_core::AppView::Chapters,
                            row: row_idx,
                            toggle_expand: false,
                        },
                    ));
                }
            }
            y += TOC_ROW_STEP;
            rows_drawn += 1;
        }
        current_visible += 1;
        if rows_drawn >= max_rows {
            break;
        }
    }

    let _ = &mut no_hit_map;
    #[cfg(feature = "touch-ui")]
    {
        if selected_chapter_drawn {
            push_rail_key(fb, layout, 1, hit_map);
        }
        if rows_drawn > 0 {
            push_rail_key(fb, layout, 2, hit_map);
            push_rail_key(fb, layout, 3, hit_map);
            if let Some(sink) = hit_map.as_mut() {
                sink.map.set_swipe(SwipePolicy::LEGACY_NAV);
            }
        }
    }
    #[cfg(not(feature = "touch-ui"))]
    let _ = selected_chapter_drawn;

    if let Some(hint) = side_hint {
        hinted_position_footer(fb, layout, selected + 1, visible_total, hint);
    } else {
        position_footer(fb, layout, selected + 1, visible_total);
    }
    finish_working_screen(fb, shell, layout);
}

fn render_settings(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    fb.clear(true);
    let layout = shell_layout(shell);
    let total_rows = usize::from(app_core::settings_item_count_for_model(
        shell.frontlight_available,
        false,
    ));
    let visible_rows = app_core::settings_visible_rows(layout.portrait, shell.frontlight_available);
    let selected = (shell.selection as usize).min(total_rows.saturating_sub(1));
    let start = app_core::list_scroll_start(selected, total_rows, visible_rows);
    let end = (start + visible_rows).min(total_rows);
    let selected_visible = selected >= start && selected < end;
    let mut no_hit_map: Option<HitMapSink<'_>> = None;
    let _ = &mut no_hit_map;
    dash_key(
        fb,
        layout,
        0,
        back_label(shell.return_origin),
        false,
        hit_map,
    );
    dash_key(
        fb,
        layout,
        1,
        "change",
        true,
        if selected_visible {
            hit_map
        } else {
            &mut no_hit_map
        },
    );
    dash_key(fb, layout, 2, "previous", false, hit_map);
    dash_key(fb, layout, 3, "next", false, hit_map);
    heading(fb, layout, "Settings");

    // Portrait fits all settings rows (11 without frontlight, 13 with
    // frontlight) and preserves room for the typography preview. Landscape
    // scrolls an eight-row window above the position footer.
    let row_step = if layout.portrait {
        SETTINGS_ROW_STEP
    } else {
        LANDSCAPE_SETTINGS_ROW_STEP
    };
    let mut brightness_buf = [0u8; 8];
    let mut warmth_buf = [0u8; 8];
    let rows: [(&str, &str); 13] = [
        (
            "Typeface",
            font_family_label(shell.font_family, shell.custom_font_name),
        ),
        ("Type size", font_size_label(shell.font_size)),
        ("Type weight", font_weight_label(shell.font_weight)),
        ("Line spacing", line_spacing_label(shell.line_spacing)),
        ("Alignment", alignment_label(shell.alignment)),
        ("Refresh", refresh_policy_label(shell.refresh_policy)),
        ("Orientation", orientation_label(shell.orientation)),
        ("Front buttons", front_buttons_label(shell.front_pages_left)),
        ("Images", image_mode_label(shell.image_mode)),
        ("Margins", margins_label(shell.margins)),
        (
            "Frontlight",
            frontlight_brightness_label(shell.frontlight_brightness, &mut brightness_buf),
        ),
        (
            "Warmth",
            frontlight_warmth_label(shell.frontlight_warmth, &mut warmth_buf),
        ),
        ("Key sheet", key_sheet_label(shell.key_sheet)),
    ];
    for (visible_idx, index) in (start..end).enumerate() {
        let row_index = app_core::bezel_settings_row_index(index, shell.frontlight_available);
        let (name, value) = rows[row_index];
        index_row(
            fb,
            layout,
            name,
            value,
            FIRST_ROW_Y + visible_idx as i16 * row_step,
            selected == index,
        );
        #[cfg(feature = "touch-ui")]
        if let Some(sink) = hit_map.as_mut() {
            let (content_x0, content_x1) = content_x_span(layout);
            let row_y =
                (FIRST_ROW_Y - 8 - row_step / 2) as u16 + (visible_idx as u16) * (row_step as u16);
            sink.map.push(HitTarget::tap_only(
                Rect::new(
                    content_x0,
                    row_y,
                    content_x1.saturating_sub(content_x0),
                    row_step as u16,
                ),
                UiAction::ListRow {
                    view: app_core::AppView::Settings,
                    row: visible_idx as u8,
                    toggle_expand: false,
                },
            ));
        }
    }
    #[cfg(feature = "touch-ui")]
    if let Some(sink) = hit_map.as_mut() {
        sink.map.set_swipe(SwipePolicy::LEGACY_NAV);
    }

    if let Some(bounds) = settings_preview_bounds(shell.orientation, shell.frontlight_available) {
        hline(fb, bounds.left, bounds.rule_y, bounds.right - bounds.left);
        let settings = display::font::TypeSettings {
            size: shell.font_size,
            spacing: shell.line_spacing,
            weight: shell.font_weight,
            family: shell.font_family,
            alignment: shell.alignment,
            suppress_images: false,
            margins: shell.margins,
            pack: 0,
        };
        let _ = draw_settings_preview_builtin(fb, bounds, settings);
        // The preview takes the footer, so the line sits under the heading.
        draw_text_centered(
            fb,
            literata_small(FontStyle::Italic),
            settings_hint(shell, selected, true),
            layout.heading_cx,
            SETTINGS_KEYS_HINT_Y,
        );
    } else if total_rows > visible_rows {
        let hint = settings_hint(shell, selected, layout.portrait);
        hinted_position_footer(fb, layout, selected + 1, total_rows, hint);
    }
    finish_working_screen(fb, shell, layout);
}

/// Teaches the side pair's job in Settings, the one binding there that no
/// key label sits beside. It names the keys by what they do in a book.
const SETTINGS_KEYS_HINT: &str = "page keys step the value";

/// The hint for the row under the cursor. The Key sheet row says what its
/// value does, because no other part of the screen shows it. Landscape has
/// room beside the rail for a short line, and no sheet to describe.
fn settings_hint(shell: &UiShell<'_>, selected: usize, portrait: bool) -> &'static str {
    let row = app_core::bezel_settings_row_index(selected, shell.frontlight_available);
    if row != app_core::SETTING_KEY_SHEET {
        SETTINGS_KEYS_HINT
    } else if !portrait {
        "used on portrait pages"
    } else if shell.key_sheet {
        "on: a first press shows the keys"
    } else {
        "off: one press goes home or opens contents"
    }
}

/// Baseline of the hint in portrait, between the heading rule and the rows.
const SETTINGS_KEYS_HINT_Y: i16 = 80;

/// Fixed passage rendered below the portrait BezelKeys Settings rows so the
/// reader can judge typeface, size, weight, spacing, and alignment live.
pub const SETTINGS_PREVIEW_TEXT: &str = "The morning light fell across the quiet page as the wind moved through the tall pines, turning each clear line of print into a steady rhythm for the reader.";

/// Bounded rectangle for the portrait BezelKeys Settings typography preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsPreviewBounds {
    pub rule_y: i16,
    pub left: i16,
    pub right: i16,
    pub top: i16,
    pub bottom: i16,
}

impl SettingsPreviewBounds {
    /// Highest pixel row the preview ink may occupy below the separator rule.
    pub const fn clip_top(self) -> i16 {
        self.rule_y + 2
    }
}

/// Preview bounds for `orientation` and `frontlight_available`, or `None` in
/// landscape where Settings scrolls an eight-row window.
pub const fn settings_preview_bounds(
    orientation: UiOrientation,
    frontlight_available: bool,
) -> Option<SettingsPreviewBounds> {
    let layout = ShellLayout::for_orientation(orientation);
    if !layout.portrait {
        return None;
    }
    let visible_rows = app_core::settings_visible_rows(true, frontlight_available);
    let last_row_y = FIRST_ROW_Y + (visible_rows.saturating_sub(1) as i16) * SETTINGS_ROW_STEP;
    let rule_y = last_row_y + 24;
    let top = rule_y + 10;
    let bottom = layout.frame_height - crate::reading::PORTRAIT_READING_SHEET_HEIGHT - 12;
    Some(SettingsPreviewBounds {
        rule_y,
        left: layout.content_x,
        right: layout.content_right,
        top,
        bottom,
    })
}

/// Reading type settings carried on `request` for Settings preview rendering.
pub const fn settings_preview_type(
    request: app_core::RenderRequest,
) -> display::font::TypeSettings {
    display::font::TypeSettings {
        size: request.font_size,
        spacing: request.line_spacing,
        weight: request.font_weight,
        family: request.font_family,
        alignment: request.alignment,
        suppress_images: false,
        margins: request.margins,
        pack: request.font_pack,
    }
}

/// Clear the preview text area below the separator rule back to paper.
pub fn clear_settings_preview_area(fb: &mut Framebuffer, bounds: SettingsPreviewBounds) {
    fill_rect(
        fb,
        Rect::new(
            0,
            (bounds.rule_y + 1) as u16,
            fb.frame_width() as u16,
            (bounds.bottom - bounds.rule_y) as u16,
        ),
        true,
    );
}

/// Draw the Settings preview paragraph using the built-in font tables.
pub fn draw_settings_preview_builtin(
    fb: &mut Framebuffer,
    bounds: SettingsPreviewBounds,
    settings: display::font::TypeSettings,
) -> usize {
    crate::reading::draw_preview_paragraph(
        fb,
        SETTINGS_PREVIEW_TEXT,
        settings,
        bounds.left,
        bounds.right,
        bounds.top,
        bounds.bottom,
        bounds.clip_top(),
    )
}

/// What the hotspot offer says under the network's own line.
pub(crate) const HOTSPOT_HINT: &str = "hotspot connects a phone straight to the reader";

/// What to do after joining, under a hotspot's join code.
pub(crate) const HOTSPOT_JOINED_HINT: &str = "then the address of your books appears here";

fn render_wireless(
    fb: &mut Framebuffer,
    shell: &UiShell<'_>,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    fb.clear(true);
    let layout = shell_layout(shell);
    match shell.sync_status {
        UiSyncStatus::ForgetPending => dash_key(fb, layout, 0, "cancel", false, hit_map),
        UiSyncStatus::FirmwareReady(_) => dash_key(fb, layout, 0, "not now", false, hit_map),
        // Leaving restarts the reader, which this is about to do anyway.
        UiSyncStatus::InstallingFirmware => dash_unused(fb, layout, 0),
        UiSyncStatus::ServingError { .. } => dash_key(fb, layout, 0, "done", false, hit_map),
        _ => dash_key(fb, layout, 0, "home", false, hit_map),
    }
    #[cfg(feature = "touch-ui")]
    if let Some(sink) = hit_map.as_mut() {
        sink.map.set_swipe(SwipePolicy::BACK_ONLY);
    }
    match shell.sync_status {
        UiSyncStatus::Idle => dash_key(fb, layout, 1, "connect", true, hit_map),
        UiSyncStatus::NotConfigured => dash_key(fb, layout, 1, "set up", true, hit_map),
        UiSyncStatus::ForgetPending => dash_key(fb, layout, 1, "forget", true, hit_map),
        UiSyncStatus::Error {
            retryable: true, ..
        } => dash_key(fb, layout, 1, "again", true, hit_map),
        UiSyncStatus::FirmwareReady(_) => dash_key(fb, layout, 1, "install", true, hit_map),
        UiSyncStatus::ServingError { retry_restart, .. } => {
            let label = if retry_restart { "again" } else { "continue" };
            dash_key(fb, layout, 1, label, true, hit_map);
        }
        UiSyncStatus::CredentialsSaved | UiSyncStatus::Serving(..) => {
            dash_key(fb, layout, 1, "done", true, hit_map)
        }
        _ => dash_unused(fb, layout, 1),
    }
    match shell.sync_status {
        UiSyncStatus::Idle => dash_key(fb, layout, 2, "forget", false, hit_map),
        _ => dash_unused(fb, layout, 2),
    }
    match shell.sync_status {
        UiSyncStatus::Idle | UiSyncStatus::NotConfigured => {
            dash_key(fb, layout, 3, "hotspot", false, hit_map);
            draw_text_centered(
                fb,
                literata_small(FontStyle::Italic),
                HOTSPOT_HINT,
                layout.heading_cx,
                if layout.portrait { 358 } else { 308 },
            );
        }
        _ => dash_unused(fb, layout, 3),
    }
    heading(fb, layout, "Wireless");

    let hint_y = if layout.portrait { 330 } else { 280 };
    match shell.sync_status {
        UiSyncStatus::NotConfigured => {
            centered_note(fb, layout, "no wi-fi network saved yet");
            draw_text_centered(
                fb,
                literata_small(FontStyle::Italic),
                "set up opens a hotspot your phone can configure",
                layout.heading_cx,
                hint_y,
            );
        }
        UiSyncStatus::Idle => {
            let mut buf = [0u8; 48];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "network \u{201C}");
            push_str(&mut buf, &mut cursor, shell.wifi_ssid);
            push_str(&mut buf, &mut cursor, "\u{201D}");
            centered_note(fb, layout, text_in(&buf, cursor));
            draw_text_centered(
                fb,
                literata_small(FontStyle::Italic),
                "connect to add and manage books from your browser",
                layout.heading_cx,
                hint_y,
            );
        }
        UiSyncStatus::ForgetPending => {
            let mut buf = [0u8; 48];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "forget \u{201C}");
            push_str(&mut buf, &mut cursor, shell.wifi_ssid);
            push_str(&mut buf, &mut cursor, "\u{201D}?");
            centered_note(fb, layout, text_in(&buf, cursor));
            draw_text_centered(
                fb,
                literata_small(FontStyle::Italic),
                "removes the saved wi-fi network \u{00b7} set up runs again next time",
                layout.heading_cx,
                hint_y,
            );
        }
        UiSyncStatus::Starting | UiSyncStatus::Connecting => {
            centered_note(fb, layout, "joining wi-fi \u{2026}");
        }
        UiSyncStatus::StartingHotspot => {
            centered_note(fb, layout, "starting the hotspot \u{2026}");
        }
        UiSyncStatus::Connected(ip) => {
            let mut buf = [0u8; 40];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "connected at ");
            push_ipv4(&mut buf, &mut cursor, ip);
            centered_note(fb, layout, text_in(&buf, cursor));
        }
        UiSyncStatus::PortalUp(psk, ssid) | UiSyncStatus::HotspotUp(psk, ssid) => {
            // The QR joins the WPA2 hotspot, whose PSK this session
            // minted; the captive DNS then raises the phone's sign-in
            // sheet with the credential form. The QR is encoded here at
            // render time — the PSK exists nowhere at build time — and
            // the password is printed under it for phones that cannot
            // scan.
            let psk_text = psk.as_str();
            let mut temp = [0u8; join_qr::BUFFER_LEN];
            let mut out = [0u8; join_qr::BUFFER_LEN];
            // 140 + 33 modules * 5 px + the 20 px quiet zone ends at
            // y 325; the first caption baseline at 352 keeps its
            // ascenders out of the cleared band.
            let mut ssid_buf = [0u8; app_core::PortalSsid::LEN];
            let ssid_text = ssid.write_into(&mut ssid_buf);
            if let Some(qr) = join_qr::encode(ssid_text, psk_text, &mut temp, &mut out) {
                draw_qr(fb, &qr, layout.heading_cx, 140, 5);
            }
            let mut buf = [0u8; 48];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "scan to join \u{201c}");
            push_str(&mut buf, &mut cursor, ssid_text);
            push_str(&mut buf, &mut cursor, "\u{201d}");
            draw_text_centered(
                fb,
                literata_small(FontStyle::Regular),
                text_in(&buf, cursor),
                layout.heading_cx,
                352,
            );
            let mut buf = [0u8; 32];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "password ");
            push_str(&mut buf, &mut cursor, psk_text);
            draw_text_centered(
                fb,
                literata_small(FontStyle::Regular),
                text_in(&buf, cursor),
                layout.heading_cx,
                384,
            );
            draw_text_centered(
                fb,
                literata_small(FontStyle::Italic),
                match shell.sync_status {
                    UiSyncStatus::HotspotUp(..) => HOTSPOT_JOINED_HINT,
                    _ => "then enter your wi-fi in the page that opens \u{00b7} http://192.168.4.1",
                },
                layout.heading_cx,
                416,
            );
        }
        UiSyncStatus::Serving(address) => {
            draw_shelf_address(fb, layout.heading_cx, 140, address);
        }
        UiSyncStatus::FirmwareReady(version) => {
            let mut buf = [0u8; 48];
            centered_note(fb, layout, firmware_question(&mut buf, version));
            for (at, line) in FIRMWARE_HINT.into_iter().enumerate() {
                draw_text_centered(
                    fb,
                    literata_small(FontStyle::Italic),
                    line,
                    layout.heading_cx,
                    hint_y + 28 * at as i16,
                );
            }
        }
        UiSyncStatus::InstallingFirmware => {
            centered_note(fb, layout, INSTALLING_FIRMWARE);
        }
        UiSyncStatus::ServingError { reason, hints, .. } => {
            centered_note(fb, layout, reason);
            for (at, line) in hints.into_iter().enumerate() {
                draw_text_centered(
                    fb,
                    literata_small(FontStyle::Italic),
                    line,
                    layout.heading_cx,
                    hint_y + 28 * at as i16,
                );
            }
        }
        UiSyncStatus::CredentialsSaved => {
            centered_note(fb, layout, "wi-fi saved");
            draw_text_centered(
                fb,
                literata_small(FontStyle::Italic),
                "press done to restart, then connect from this screen",
                layout.heading_cx,
                hint_y,
            );
        }
        UiSyncStatus::Error { reason, .. } => {
            let mut buf = [0u8; 64];
            let mut cursor = 0;
            push_str(&mut buf, &mut cursor, "could not connect \u{00B7} ");
            push_str(&mut buf, &mut cursor, reason);
            centered_note(fb, layout, text_in(&buf, cursor));
        }
    }

    finish_working_screen(fb, shell, layout);
}

pub(crate) const FIRMWARE_HINT: [&str; 2] = [
    "sent from the browser just now",
    "installing takes a minute and restarts the reader",
];
pub(crate) const INSTALLING_FIRMWARE: &str = "restarting to install \u{2026}";

pub(crate) fn firmware_question(buf: &mut [u8; 48], version: app_core::FirmwareVersion) -> &str {
    let mut cursor = 0;
    push_str(buf, &mut cursor, "install CalendulaOS ");
    match version {
        Some(parts) => {
            for (at, part) in parts.into_iter().enumerate() {
                if at > 0 {
                    push_str(buf, &mut cursor, ".");
                }
                push_usize(buf, &mut cursor, usize::from(part));
            }
        }
        None => push_str(buf, &mut cursor, "firmware"),
    }
    push_str(buf, &mut cursor, "?");
    text_in(buf, cursor)
}

/// Height of [`draw_shelf_address`] from `top` to its last baseline.
#[cfg(feature = "touch-ui")]
pub(crate) const SHELF_ADDRESS_HEIGHT: i16 = 272;

/// The shelf's address as a QR code and in text. The text includes the
/// scheme, because a browser may search for a bare `ip/word`. The code holds
/// the IP address, because some phones do not look `.local` names up.
pub(crate) fn draw_shelf_address(
    fb: &mut Framebuffer,
    cx: i16,
    top: i16,
    address: app_core::ShelfAddress,
) {
    const SCHEME: &str = "http://";
    let mut buf = [0u8; 32];
    let mut cursor = 0;
    push_str(&mut buf, &mut cursor, SCHEME);
    push_ipv4(&mut buf, &mut cursor, address.ip);
    push_str(&mut buf, &mut cursor, "/");
    push_str(&mut buf, &mut cursor, address.token.as_str());
    let url = text_in(&buf, cursor);

    let mut temp = [0u8; join_qr::BUFFER_LEN];
    let mut out = [0u8; join_qr::BUFFER_LEN];
    let schemeless = url.strip_prefix(SCHEME).unwrap_or(url);
    if let Some(qr) = join_qr::encode_shelf_url(schemeless, &mut temp, &mut out) {
        // At most 29 modules, so with its quiet zone the symbol ends 198 px
        // below `top`, clear of the address's ascenders.
        draw_qr(fb, &qr, cx, top, 6);
    }
    draw_text_centered(fb, literata(FontStyle::Regular), url, cx, top + 216);
    let mut below = top + 244;
    if let Some(name) = address.name {
        let mut label = [0u8; app_core::ShelfName::LEN];
        let mut buf = [0u8; 48];
        let mut cursor = 0;
        push_str(&mut buf, &mut cursor, "or ");
        push_str(&mut buf, &mut cursor, SCHEME);
        push_str(&mut buf, &mut cursor, name.write_into(&mut label));
        push_str(&mut buf, &mut cursor, ".local/");
        push_str(&mut buf, &mut cursor, address.token.as_str());
        let small = literata_small(FontStyle::Regular);
        draw_text_centered(fb, small, text_in(&buf, cursor), cx, below);
        below += 28;
    }
    draw_text_centered(
        fb,
        literata_small(FontStyle::Italic),
        "scan or type this address to add and remove books",
        cx,
        below,
    );
}

/// Blits a QR symbol centered on `cx`, `scale` pixels per module, with
/// the spec's four-module quiet zone cleared around it — regular QR
/// needs the full four on every side (two is a Micro QR allowance), and
/// marginal phone cameras punish anything less. Keep neighbors out of
/// the cleared band.
pub(crate) fn draw_qr(
    fb: &mut Framebuffer,
    qr: &qrcodegen_no_heap::QrCode<'_>,
    cx: i16,
    top: i16,
    scale: i16,
) {
    let size = qr.size() as usize;
    let edge = size as i16 * scale;
    let left = (cx - edge / 2).max(0) as u16;
    let top = top.max(0) as u16;
    let quiet = (scale * 4) as u16;
    fill_rect(
        fb,
        Rect {
            x: left.saturating_sub(quiet),
            y: top.saturating_sub(quiet),
            w: edge as u16 + quiet * 2,
            h: edge as u16 + quiet * 2,
        },
        true,
    );
    let scale = scale as u16;
    for row in 0..size {
        for col in 0..size {
            if qr.get_module(col as i32, row as i32) {
                fill_rect(
                    fb,
                    Rect {
                        x: left + col as u16 * scale,
                        y: top + row as u16 * scale,
                        w: scale,
                        h: scale,
                    },
                    false,
                );
            }
        }
    }
}

pub(crate) fn push_ipv4(buf: &mut [u8], cursor: &mut usize, ip: [u8; 4]) {
    for (index, octet) in ip.iter().enumerate() {
        if index > 0 {
            push_str(buf, cursor, ".");
        }
        push_usize(buf, cursor, *octet as usize);
    }
}

pub(crate) fn text_in(buf: &[u8], len: usize) -> &str {
    core::str::from_utf8(&buf[..len]).unwrap_or("?")
}

// ------------------------------------------------------------------
// Imprint furniture
// ------------------------------------------------------------------

#[cfg(feature = "touch-ui")]
fn push_rail_key(
    fb: &Framebuffer,
    layout: ShellLayout,
    slot: usize,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    if let Some(sink) = hit_map.as_mut() {
        if layout.portrait {
            push_portrait_rail_key(
                sink.map,
                fb.frame_width() as u16,
                layout.frame_height,
                layout.pages_left,
                slot,
            );
        } else {
            push_landscape_rail_key(sink.map, layout, slot);
        }
    }
}

/// Rows from the bottom of a portrait frame up to the top of the key strip.
/// The icons' top edge is 36 rows up, and the rows between stay clear.
pub const PORTRAIT_KEY_STRIP_LIFT: i16 = 43;

/// Rows from the bottom of a portrait frame up to the baseline of Home's
/// key labels, which sit above the key strip.
const PORTRAIT_KEY_LABEL_LIFT: i16 = 52;

/// An em-dash faces the physical button; the label is letterspaced
/// small caps, bold for the screen's one primary action.
fn dash_key(
    fb: &mut Framebuffer,
    layout: ShellLayout,
    slot: usize,
    label: &str,
    primary: bool,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    #[cfg(not(feature = "touch-ui"))]
    let _ = hit_map;
    #[cfg(feature = "touch-ui")]
    push_rail_key(fb, layout, slot, hit_map);
    if layout.portrait {
        // Portrait keys are named by a 1bpp icon centered over the button,
        // not by a letterspaced label. The icons carry no primary mark:
        // only Home says which key is primary, in its bold label.
        let glyph = crate::icons::icon_for_label(label);
        let x = layout.key_pos(slot) - crate::icons::ICON_SIZE / 2;
        crate::icons::draw_icon(
            fb,
            glyph,
            x,
            layout.frame_height - 24 - crate::icons::ICON_SIZE / 2,
        );
        return;
    }
    let style = if primary {
        FontStyle::Bold
    } else {
        FontStyle::Regular
    };
    let label_font = literata_small(style);
    let y = layout.key_pos(slot);
    let dash_font = literata(FontStyle::Regular);
    let dash = "\u{2014}";
    let dash_x = if layout.mirrored {
        WIDTH as i16 - KEY_DASH_X - measure_text(dash_font, dash) as i16
    } else {
        KEY_DASH_X
    };
    draw_text(fb, dash_font, dash, dash_x, y + 8, false);
    if layout.mirrored {
        let width = ls_width(label_font, label, 2);
        ls_caps(fb, label_font, label, dash_x - 24 - width, y + 6, 2);
    } else {
        ls_caps(fb, label_font, label, KEY_LABEL_X, y + 6, 2);
    }
}

/// An unused key keeps its bare dash: the mark stays, the word goes.
/// Portrait names keys with icons only, so an unused key shows nothing.
fn dash_unused(fb: &mut Framebuffer, layout: ShellLayout, slot: usize) {
    if layout.portrait {
        return;
    }
    let dash_font = literata(FontStyle::Regular);
    let dash = "\u{2014}";
    let dash_x = if layout.mirrored {
        WIDTH as i16 - KEY_DASH_X - measure_text(dash_font, dash) as i16
    } else {
        KEY_DASH_X
    };
    draw_text(fb, dash_font, dash, dash_x, layout.key_pos(slot) + 8, false);
}

/// The summoned reading key sheet: portrait reading stays chrome-free, and
/// a named-key press raises this white band over the page's bottom edge.
/// A hairline closes its top edge. Inside sit the status line and four
/// icons, each over the button it names. A turn on the side keys dismisses it.
pub fn render_reading_sheet(
    fb: &mut Framebuffer,
    orientation: UiOrientation,
    pages_left: bool,
    status: ReadingSheetStatus<'_>,
) {
    let mut sink: Option<HitMapSink<'_>> = None;
    render_reading_sheet_inner(fb, orientation, pages_left, status, &mut sink);
}

/// What the reading key sheet says about the book, on the line above its
/// keys. The reading page itself shows only the page within the chapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadingSheetStatus<'a> {
    /// Empty when the chapter has no title to show.
    pub chapter_title: &'a str,
    /// How far through the book the page is, or `None` for a book that has
    /// not been measured.
    pub progress_permille: Option<u16>,
    pub battery_percent: u8,
}

/// The sheet's status line: the progress rule and its percentage, then the
/// chapter, in Home's order, with the battery in the corner as on the
/// other screens.
fn draw_reading_sheet_status(
    fb: &mut Framebuffer,
    top: i16,
    width: i16,
    status: ReadingSheetStatus<'_>,
) {
    const INSET: i16 = 16;
    const RULE_W: i16 = 72;
    let small = literata_small(FontStyle::Regular);
    let baseline = top + 21;

    let mut buf = [0u8; 8];
    let battery = percent_label(usize::from(status.battery_percent.min(100)), &mut buf);
    let battery_x = width - INSET - measure_text(small, battery) as i16;
    draw_text(fb, small, battery, battery_x, baseline, false);

    let mut title_x = INSET;
    if let Some(permille) = status.progress_permille {
        progress_rule(fb, INSET, baseline - 5, RULE_W, permille);
        let mut buf = [0u8; 8];
        let percent = percent_label(usize::from(permille.min(1000) / 10), &mut buf);
        title_x = draw_text(fb, small, percent, INSET + RULE_W + 8, baseline, false) + 16;
    }
    if !status.chapter_title.is_empty() {
        draw_end_truncated(
            fb,
            literata_small(FontStyle::Italic),
            status.chapter_title,
            title_x,
            baseline,
            (battery_x - 24 - title_x).max(0) as usize,
        );
    }
}

/// `value` followed by a percent sign.
fn percent_label(value: usize, buf: &mut [u8; 8]) -> &str {
    let mut cursor = 0;
    push_usize(buf, &mut cursor, value);
    push_str(buf, &mut cursor, "%");
    core::str::from_utf8(&buf[..cursor]).unwrap_or("")
}

#[cfg(feature = "touch-ui")]
pub(crate) fn populate_reading_sheet_hit_map(
    orientation: UiOrientation,
    pages_left: bool,
    hit_map: &mut HitMap,
) {
    let layout = ShellLayout::for_orientation(orientation);
    let frame_width = FbFrame::Portrait.width() as u16;
    hit_map.reset(
        app_orientation(orientation),
        app_core::AppView::Reading,
        TouchModal::ReadingSheet,
    );
    push_horizontal_thirds(
        hit_map,
        0,
        frame_width,
        0,
        portrait_rail_top(layout.frame_height),
    );
    hit_map.set_swipe(SwipePolicy::LEGACY_NAV);
    for slot in 0..4 {
        push_portrait_rail_key(hit_map, frame_width, layout.frame_height, pages_left, slot);
    }
}

#[cfg(feature = "touch-ui")]
pub fn render_reading_sheet_with_hit_map(
    fb: &mut Framebuffer,
    orientation: UiOrientation,
    pages_left: bool,
    status: ReadingSheetStatus<'_>,
    hit_map: &mut HitMap,
) {
    populate_reading_sheet_hit_map(orientation, pages_left, hit_map);
    render_reading_sheet(fb, orientation, pages_left, status);
}

fn render_reading_sheet_inner(
    fb: &mut Framebuffer,
    orientation: UiOrientation,
    pages_left: bool,
    status: ReadingSheetStatus<'_>,
    hit_map: &mut Option<HitMapSink<'_>>,
) {
    let mut layout = ShellLayout::for_orientation(orientation);
    layout.pages_left = pages_left;
    // The reducer only holds the sheet up in portrait; landscape callers
    // never reach here.
    debug_assert!(layout.portrait);
    let height = crate::reading::PORTRAIT_READING_SHEET_HEIGHT
        + crate::reading::PORTRAIT_READING_SHEET_STATUS_HEIGHT;
    let top = layout.frame_height - height;
    let width = fb.frame_width() as u16;
    fill_rect(fb, Rect::new(0, top as u16, width, height as u16), true);
    hline(fb, 0, top, width as i16);
    draw_reading_sheet_status(fb, top, width as i16, status);
    dash_key(fb, layout, 0, "home", false, hit_map);
    dash_key(fb, layout, 1, "contents", true, hit_map);
    dash_key(fb, layout, 2, "library", false, hit_map);
    dash_key(fb, layout, 3, "settings", false, hit_map);
}

/// Width of the rule under a heading, and so the width a heading has.
const HEADING_RULE_W: i16 = 320;

fn heading(fb: &mut Framebuffer, layout: ShellLayout, text: &str) {
    let small = literata_small(FontStyle::Regular);
    let width = ls_width(small, text, 5);
    ls_caps(fb, small, text, layout.heading_cx - width / 2, 42, 5);
    hline(
        fb,
        layout.heading_cx - HEADING_RULE_W / 2,
        56,
        HEADING_RULE_W,
    );
}

/// The longest prefix of `text` that fits under the rule.
///
/// Headings are a fixed word until a folder name becomes one, and a name is
/// whatever a reader called a directory. Measured with the letterspacing the
/// draw uses, or the fit would be computed for a narrower string than the one
/// that lands.
fn fitted_heading(text: &str) -> &str {
    let small = literata_small(FontStyle::Regular);
    let mut end = text.len();
    while end > 0 {
        if text.is_char_boundary(end) && ls_width(small, &text[..end], 5) <= HEADING_RULE_W {
            return &text[..end];
        }
        end -= 1;
    }
    ""
}

/// Letterspaced all-caps, the small-caps stand-in for this bitmap set.
pub(crate) fn ls_caps(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    x: i16,
    baseline: i16,
    extra: i16,
) {
    let mut cursor = x;
    for ch in text.chars() {
        let upper = ch.to_ascii_uppercase();
        let mut buf = [0u8; 4];
        let glyph = upper.encode_utf8(&mut buf);
        cursor = draw_text(fb, font, glyph, cursor, baseline, false) + extra;
    }
}

pub(crate) fn ls_width(font: &BitmapFont, text: &str, extra: i16) -> i16 {
    let mut width = 0i16;
    let mut count = 0i16;
    for ch in text.chars() {
        let upper = ch.to_ascii_uppercase();
        let mut buf = [0u8; 4];
        let glyph = upper.encode_utf8(&mut buf);
        width += measure_text(font, glyph) as i16;
        count += 1;
    }
    width + (count - 1).max(0) * extra
}

/// Name, dot leaders, italic value right-aligned: the index pattern
/// shared by every list screen.
fn index_row(
    fb: &mut Framebuffer,
    layout: ShellLayout,
    name: &str,
    value: &str,
    y: i16,
    selected: bool,
) {
    if selected {
        selection_arrow(fb, layout, y);
    }
    let body = literata(FontStyle::Regular);
    let end_x = draw_text(fb, body, name, layout.content_x, y, false);
    let value_font = literata(FontStyle::Italic);
    let value_w = measure_text(value_font, value) as i16;
    let mut dx = end_x + 16;
    while dx < layout.content_right - value_w - 14 {
        fill_rect(fb, Rect::new(dx as u16, (y - 2) as u16, 1, 1), false);
        dx += 8;
    }
    draw_text(
        fb,
        value_font,
        value,
        layout.content_right - value_w,
        y,
        false,
    );
}

fn draw_toc_row(
    fb: &mut Framebuffer,
    layout: ShellLayout,
    item: &UiTocItem<'_>,
    index: usize,
    y: i16,
    active: bool,
) {
    let body = literata(if active {
        FontStyle::Bold
    } else {
        FontStyle::Regular
    });
    let indent = layout.content_x + (item.level.saturating_sub(1) as i16 * 18);
    let mut title_x = indent;
    if item.has_subsections {
        let chevron = if item.expanded {
            "\u{25bc} "
        } else {
            "\u{25b6} "
        };
        title_x = draw_text(fb, literata(FontStyle::Regular), chevron, indent, y, false);
    }
    let mut numbered = [0u8; 32];
    let title = if item.title.is_empty() {
        fmt_numbered_chapter(index + 1, &mut numbered)
    } else {
        item.title
    };

    if item.page == 0 {
        draw_end_truncated(
            fb,
            body,
            title,
            title_x,
            y,
            (layout.content_right - title_x).max(0) as usize,
        );
        return;
    }

    let mut page_buf = [0u8; 16];
    let mut cursor = 0;
    push_usize(&mut page_buf, &mut cursor, item.page as usize);
    let page = core::str::from_utf8(&page_buf[..cursor]).unwrap_or("");
    let page_w = measure_text(body, page) as i16;

    let title_max = (layout.content_right - title_x - page_w - 40).max(40) as usize;
    let (shown, cut) = end_truncated(body, title, title_max as u16);
    let mut end_x = draw_text(fb, body, shown, title_x, y, false);
    if cut {
        end_x = draw_text(fb, body, OMISSION, end_x, y, false);
    }
    let mut dx = end_x + 16;
    while dx < layout.content_right - page_w - 14 {
        fill_rect(fb, Rect::new(dx as u16, (y - 2) as u16, 1, 1), false);
        dx += 8;
    }
    draw_text(fb, body, page, layout.content_right - page_w, y, false);
}

fn selection_arrow(fb: &mut Framebuffer, layout: ShellLayout, y: i16) {
    let arrow = if layout.mirrored {
        "\u{2190}"
    } else {
        "\u{2192}"
    };
    draw_text(
        fb,
        literata(FontStyle::Regular),
        arrow,
        layout.selection_x(),
        y,
        false,
    );
}

fn centered_note(fb: &mut Framebuffer, layout: ShellLayout, text: &str) {
    // The taller portrait page carries its note a little further down to
    // keep it in the same optical position under the heading rule.
    let y = if layout.portrait { 280 } else { 230 };
    draw_text_centered(fb, literata(FontStyle::Italic), text, layout.heading_cx, y);
}

const LIBRARY_TOUCH_HINT: &str = "tap gutter or here for book actions";

fn landscape_library_touch_hint(fb: &mut Framebuffer, layout: ShellLayout, white: bool) {
    let font = literata_small(FontStyle::Italic);
    let label = fit_text(font, LIBRARY_TOUCH_HINT, layout.content_width() as u16);
    draw_text(fb, font, label, layout.content_x, FOOTER_Y - 20, white);
}

/// "– n of m –" centered on the content column.
fn position_footer(fb: &mut Framebuffer, layout: ShellLayout, current: usize, total: usize) {
    let mut buf = [0u8; 32];
    let mut cursor = 0;
    push_str(&mut buf, &mut cursor, "\u{2013} ");
    push_usize(&mut buf, &mut cursor, current);
    push_str(&mut buf, &mut cursor, " of ");
    push_usize(&mut buf, &mut cursor, total);
    push_str(&mut buf, &mut cursor, " \u{2013}");
    let label = core::str::from_utf8(&buf[..cursor]).unwrap_or("");
    draw_text_centered(
        fb,
        literata_small(FontStyle::Regular),
        label,
        layout.heading_cx,
        layout.footer_y(),
    );
}

fn draw_battery_percent(fb: &mut Framebuffer, layout: ShellLayout, percent: u8) {
    let mut buf = [0u8; 8];
    let mut cursor = 0;
    push_usize(&mut buf, &mut cursor, percent.min(100) as usize);
    push_str(&mut buf, &mut cursor, "%");
    let label = core::str::from_utf8(&buf[..cursor]).unwrap_or("");
    let small = literata_small(FontStyle::Regular);
    if layout.portrait {
        // The battery percentage sits tucked in the top-right corner,
        // above the heading area to avoid overlapping.
        let width = measure_text(small, label) as i16;
        let frame_width = fb.frame_width() as i16;
        draw_text(fb, small, label, frame_width - 16 - width, 24, false);
    } else if layout.mirrored {
        draw_text(
            fb,
            small,
            label,
            WIDTH as i16 - FOOTER_RIGHT,
            FOOTER_Y,
            false,
        );
    } else {
        let width = measure_text(small, label) as i16;
        draw_text(fb, small, label, FOOTER_RIGHT - width, FOOTER_Y, false);
    }
}

fn finish_working_screen(fb: &mut Framebuffer, shell: &UiShell<'_>, layout: ShellLayout) {
    draw_battery_percent(fb, layout, shell.battery_percent);
}

pub(crate) fn hline(fb: &mut Framebuffer, x: i16, y: i16, w: i16) {
    fill_rect(fb, Rect::new(x as u16, y as u16, w as u16, 1), false);
}

pub(crate) fn draw_text_centered(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    cx: i16,
    y: i16,
) {
    let x = cx - measure_text(font, text) as i16 / 2;
    draw_text(fb, font, text, x, y, false);
}

pub(crate) fn fmt_numbered_chapter(number: usize, buf: &mut [u8; 32]) -> &str {
    let mut cursor = 0;
    push_str(buf, &mut cursor, "Chapter ");
    push_usize(buf, &mut cursor, number);
    core::str::from_utf8(&buf[..cursor]).unwrap_or("Chapter")
}

/// Draws `text` clipped to `max_w`, and reports the width it actually took,
/// so a caller can put something immediately after it.
pub(crate) fn draw_text_truncated(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    x: i16,
    y: i16,
    max_w: usize,
    white: bool,
) -> u16 {
    let text = fit_text(font, text, max_w.min(u16::MAX as usize) as u16);
    draw_text(fb, font, text, x, y, white);
    measure_text(font, text)
}

/// Greedy two-line word wrap for the display-face title. Returns the
/// title's two lines; the second is empty when one line fits. The
/// second line is glyph-truncated if the remainder still overflows,
/// and a single unbreakable overlong word truncates on line one. The
/// screens draw through [`wrap_title_lines`], whose overflow flag says when
/// to add `...`; this two-line view is kept for the tests.
#[cfg(test)]
pub(crate) fn wrap_title<'a>(font: &BitmapFont, text: &'a str, max_w: u16) -> (&'a str, &'a str) {
    let (lines, _, _) = wrap_title_lines(font, text, max_w, 2);
    (lines[0], lines[1])
}

/// Break a title into up to `max_lines` lines at word boundaries, each
/// within the measure. The final line is cut to the measure when the title
/// still overflows, with room reserved for the caller's `...`; the returned
/// flag says whether that happened.
pub(crate) fn wrap_title_lines<'a>(
    font: &BitmapFont,
    text: &'a str,
    max_w: u16,
    max_lines: usize,
) -> ([&'a str; 3], usize, bool) {
    let max_lines = max_lines.clamp(1, 3);
    let mut lines = [""; 3];
    let mut count = 0;
    let mut rest = text;
    while count < max_lines - 1 && measure_text(font, rest) > max_w {
        let (line, tail) = split_title_line(font, rest, max_w);
        if tail.is_empty() {
            // An unbreakable over-wide word: the cut line is final, and the
            // caller's `...` goes on it, so it is cut to leave that room.
            let dots = measure_text(font, "...");
            lines[count] = fit_text(font, line, max_w.saturating_sub(dots));
            return (lines, count + 1, true);
        }
        lines[count] = line;
        count += 1;
        rest = tail;
    }
    if measure_text(font, rest) <= max_w {
        lines[count] = rest;
        return (lines, count + 1, false);
    }
    let dots = measure_text(font, "...");
    lines[count] = fit_text(font, rest, max_w.saturating_sub(dots));
    (lines, count + 1, true)
}

/// One title line at the widest word boundary within the measure, plus the
/// untrimmed remainder. An over-wide first word cannot break: it comes back
/// cut to the measure with an empty remainder.
fn split_title_line<'a>(font: &BitmapFont, text: &'a str, max_w: u16) -> (&'a str, &'a str) {
    let mut split = 0usize;
    for (index, _) in text.match_indices(' ') {
        if measure_text(font, &text[..index]) <= max_w {
            split = index;
        } else {
            break;
        }
    }
    if split == 0 {
        return (fit_text(font, text, max_w), "");
    }
    (&text[..split], text[split + 1..].trim_start())
}

pub(crate) fn fit_text<'a>(font: &BitmapFont, text: &'a str, max_w: u16) -> &'a str {
    if measure_text(font, text) <= max_w {
        return text;
    }
    let mut end = 0usize;
    for (index, _) in text.char_indices() {
        let candidate = &text[..index];
        if !candidate.is_empty() && measure_text(font, candidate) > max_w {
            break;
        }
        end = index;
    }
    text[..end].trim_end()
}

pub(crate) fn push_str(buf: &mut [u8], cursor: &mut usize, value: &str) {
    for byte in value.bytes() {
        if *cursor >= buf.len() {
            return;
        }
        buf[*cursor] = byte;
        *cursor += 1;
    }
}

pub(crate) fn push_usize(buf: &mut [u8], cursor: &mut usize, value: usize) {
    let mut digits = [0u8; 20];
    let mut len = 0;
    let mut value = value;
    if value == 0 {
        digits[0] = b'0';
        len = 1;
    }
    while value > 0 && len < digits.len() {
        digits[len] = b'0' + (value % 10) as u8;
        value /= 10;
        len += 1;
    }
    for index in (0..len).rev() {
        if *cursor >= buf.len() {
            return;
        }
        buf[*cursor] = digits[index];
        *cursor += 1;
    }
}

pub(crate) fn refresh_policy_label(policy: UiRefreshPolicy) -> &'static str {
    match policy {
        UiRefreshPolicy::FastOnly => "fast only",
        UiRefreshPolicy::FullOnWake => "full on wake",
        UiRefreshPolicy::FullEveryTen => "full every ten",
    }
}

pub(crate) fn image_mode_label(mode: UiImageMode) -> &'static str {
    match mode {
        UiImageMode::Display => "display",
        UiImageMode::Placeholder => "placeholder",
        UiImageMode::Suppress => "suppress",
    }
}

pub(crate) fn orientation_label(orientation: UiOrientation) -> &'static str {
    match orientation {
        UiOrientation::LandscapeButtonsBottom => "buttons down",
        UiOrientation::LandscapeButtonsTop => "buttons up",
        UiOrientation::PortraitButtonsLeft | UiOrientation::PortraitButtonsRight => "portrait",
    }
}

fn key_sheet_label(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

fn front_buttons_label(pages_left: bool) -> &'static str {
    if pages_left {
        "pages left"
    } else {
        "pages right"
    }
}

fn format_percent(pct: u8, buf: &mut [u8; 8]) -> &str {
    let mut cursor = 0;
    push_usize(buf, &mut cursor, usize::from(pct.min(100)));
    push_str(buf, &mut cursor, "%");
    core::str::from_utf8(&buf[..cursor]).unwrap_or("0%")
}

pub(crate) fn frontlight_brightness_label(pct: u8, buf: &mut [u8; 8]) -> &str {
    if pct == 0 {
        "off"
    } else {
        format_percent(pct, buf)
    }
}

pub(crate) fn frontlight_warmth_label(pct: u8, buf: &mut [u8; 8]) -> &str {
    match pct.min(100) {
        0 => "cool",
        100 => "warm",
        other => format_percent(other, buf),
    }
}

pub(crate) fn font_size_label(size: display::font::FontSize) -> &'static str {
    match size {
        display::font::FontSize::Small => "small",
        display::font::FontSize::Medium => "medium",
        display::font::FontSize::Large => "large",
    }
}

pub(crate) fn line_spacing_label(spacing: display::font::LineSpacing) -> &'static str {
    match spacing {
        display::font::LineSpacing::Compact => "compact",
        display::font::LineSpacing::Normal => "normal",
        display::font::LineSpacing::Relaxed => "relaxed",
    }
}

pub(crate) fn font_weight_label(weight: display::font::FontWeight) -> &'static str {
    match weight {
        display::font::FontWeight::Normal => "regular",
        display::font::FontWeight::Heavy => "heavier",
    }
}

pub(crate) fn margins_label(margins: display::font::Margins) -> &'static str {
    match margins {
        display::font::Margins::Narrow => "narrow",
        display::font::Margins::Book => "book",
        display::font::Margins::Wide => "wide",
    }
}

pub(crate) fn alignment_label(alignment: display::font::Alignment) -> &'static str {
    match alignment {
        display::font::Alignment::Justified => "justified",
        display::font::Alignment::Left => "left",
    }
}

pub(crate) fn font_family_label(family: display::font::FontFamily, custom_name: &str) -> &str {
    match family {
        display::font::FontFamily::Literata => "literata",
        display::font::FontFamily::Merriweather => "merriweather",
        display::font::FontFamily::Custom => {
            if custom_name.is_empty() {
                "custom"
            } else {
                custom_name
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUSY: app_core::LibraryMenu = app_core::LibraryMenu::Busy {
        action: app_core::LibraryAction::ClearCache,
        index: 0,
        request_id: 1,
    };

    /// The Home and sleep rule takes a book's own measure only once there is
    /// one. A card book restored with no saved count has none, and the
    /// caller's fallback stands; one measured at a single page is read to the
    /// end, which a count of 1 standing for "unknown" used to hide.
    ///
    /// Provisional pagination (e.g. first spine item completed while background
    /// build continues) provides navigation bounds, but leaves whole-book
    /// progress unknown until indexing finishes.
    #[test]
    fn the_home_rule_tells_an_unmeasured_book_from_a_one_page_one() {
        const FALLBACK: u16 = 777;
        let ctx = app_core::ReducerContext::new(1, 3);
        let book_id = app_core::ReaderSource::sd(0).book_id();
        let rule = |state: app_core::ReaderState| {
            let request = state.render_request(app_core::RenderKind::Page);
            book_progress_permille(request.page, request.page_count, FALLBACK)
        };

        let restored = app_core::ReaderState::boot().apply_library_event(
            ctx,
            app_core::LibraryEvent::Restored {
                book_id,
                catalog_epoch: 0,
                chapter: 3,
                page: 0,
                page_count: 0,
                reading_orientation: 0,
                refresh_policy: 0,
                font_size: 0,
                line_spacing: 0,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(rule(restored), FALLBACK, "not measured yet");

        let provisional = restored.apply_library_event(
            ctx,
            app_core::LibraryEvent::Loaded {
                book_id,
                pages: 1,
                complete: false,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            },
        );
        assert_eq!(
            rule(provisional),
            FALLBACK,
            "provisional index while pagination is unfinished leaves progress unknown"
        );

        let finished = provisional.apply_library_event(
            ctx,
            app_core::LibraryEvent::Loaded {
                book_id,
                pages: 40,
                complete: true,
                chapters: 2,
                current_chapter: 0,
                chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: false,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            },
        );
        assert_eq!(
            rule(finished),
            25,
            "once pagination completes, whole-book progress is calculated (page 1 of 40 = 25‰)"
        );

        let one_page_finished = restored.apply_library_event(
            ctx,
            app_core::LibraryEvent::Loaded {
                book_id,
                pages: 1,
                complete: true,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            },
        );
        assert_eq!(
            rule(one_page_finished),
            1000,
            "a genuinely measured one-page book that is complete reads 1000‰"
        );

        let book_b = app_core::ReaderSource::sd(1).book_id();
        let restored_b = finished.apply_library_event(
            ctx,
            app_core::LibraryEvent::Restored {
                book_id: book_b,
                catalog_epoch: 0,
                chapter: 1,
                page: 10,
                page_count: 0,
                reading_orientation: 0,
                refresh_policy: 0,
                font_size: 0,
                line_spacing: 0,
                font_weight: 0,
                font_family: 0,
                front_buttons: 0,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(
            rule(restored_b),
            FALLBACK,
            "restoring book B with an unknown count leaves progress unknown"
        );

        assert_eq!(book_progress_permille(0, 2, FALLBACK), 500);
    }

    /// Every label is a promise. Both kinds of wait swallow every press but
    /// Back, and Back then leaves Library rather than going up a level, so
    /// the rail offers one key and calls it home.
    #[test]
    fn a_wait_leaves_one_live_key_whatever_the_depth() {
        for in_folder in [true, false] {
            assert_eq!(
                library_rail(in_folder, BUSY, false, app_core::ReturnOrigin::Home),
                LibraryRail::Held,
                "a picked action, in_folder={in_folder}"
            );
            assert_eq!(
                library_rail(
                    in_folder,
                    app_core::LibraryMenu::None,
                    true,
                    app_core::ReturnOrigin::Home
                ),
                LibraryRail::Held,
                "a move through the tree, in_folder={in_folder}"
            );
        }
    }

    /// The teaching line names the sheet key, so it may only show when that
    /// press opens the sheet. A move through the tree swallows it, and that
    /// wait has no note of its own, so the plain position stands in exactly
    /// as it does while the sheet is up.
    #[test]
    fn a_pending_move_drops_the_line_that_teaches_a_swallowed_key() {
        assert_eq!(
            library_footer_line(app_core::LibraryMenu::None, true, false),
            LibraryFooterLine::Position
        );
        assert_eq!(
            library_footer_line(app_core::LibraryMenu::None, false, false),
            LibraryFooterLine::Hint,
            "at rest the key it names works"
        );
        assert_eq!(
            library_footer_line(app_core::LibraryMenu::Sheet { row: 0 }, false, false),
            LibraryFooterLine::Position
        );
        assert_eq!(
            library_footer_line(BUSY, false, false),
            LibraryFooterLine::Note,
            "a picked action says what it is doing"
        );
    }

    /// A pick waiting on a rescan says so where the position sits, since the
    /// wait runs to seconds and a bare footer reads as a hang.
    #[test]
    fn a_pick_waiting_on_a_rescan_says_so() {
        assert_eq!(
            library_footer_line(app_core::LibraryMenu::None, true, true),
            LibraryFooterLine::Rescanning
        );
        assert_eq!(
            library_rail(
                false,
                app_core::LibraryMenu::None,
                true,
                app_core::ReturnOrigin::Home
            ),
            LibraryRail::Held,
            "and the rail still offers only home"
        );
    }

    /// A move outstanding swallows the sheet's keys too, so a rail drawn
    /// from the sheet alone would name three presses that go nowhere.
    #[test]
    fn a_move_outranks_the_sheet() {
        let sheet = app_core::LibraryMenu::Sheet { row: 0 };
        assert_eq!(
            library_rail(true, sheet, false, app_core::ReturnOrigin::Home),
            LibraryRail::Sheet
        );
        assert_eq!(
            library_rail(true, sheet, true, app_core::ReturnOrigin::Home),
            LibraryRail::Held
        );
    }

    /// With nothing outstanding the whole rail acts, and Back is a level
    /// inside a folder and the way out at the root.
    #[test]
    fn an_idle_library_offers_the_rail_it_can_keep() {
        let home = app_core::ReturnOrigin::Home;
        let page = app_core::ReturnOrigin::Reading;
        let none = app_core::LibraryMenu::None;
        assert_eq!(
            library_rail(true, none, false, home),
            LibraryRail::Live { back: "up" }
        );
        assert_eq!(
            library_rail(false, none, false, home),
            LibraryRail::Live { back: "home" }
        );
        // A Library the key sheet opened leaves for the page at its root.
        assert_eq!(
            library_rail(true, none, false, page),
            LibraryRail::Live { back: "up" }
        );
        assert_eq!(
            library_rail(false, none, false, page),
            LibraryRail::Live { back: "to book" }
        );
        // A wait leaves for Home whichever way the reader came in.
        assert_eq!(library_rail(false, none, true, page), LibraryRail::Held);
    }

    #[test]
    fn middle_truncation_keeps_start_and_numeric_tail_on_utf8_boundaries() {
        let font = literata(FontStyle::Regular);
        let start = "異世界の物語 and an extraordinarily long title";
        let suffix = " Volume 12.5";
        let (head, tail, omitted) = middle_title_parts(font, start, suffix, 0, 190);
        assert!(omitted);
        assert!(start.starts_with(head));
        assert!(suffix.ends_with(tail));
        assert!(tail.ends_with("12.5"), "{tail:?}");
        assert!(
            measure_text(font, head) + measure_text(font, OMISSION) + measure_text(font, tail)
                <= 190
        );

        let (head, tail, omitted) = middle_title_parts(font, "Dune", "", 0, 190);
        assert_eq!((head, tail, omitted), ("Dune", "", false));
        let (head, tail, omitted) = middle_title_parts(font, start, "", 0, 190);
        assert!(omitted);
        assert!(start.starts_with(head));
        assert!(start.ends_with(tail));
        assert!(head.len() + tail.len() <= start.len());
    }

    #[test]
    fn overlapping_catalog_title_parts_render_as_one_continuous_title() {
        // A v13 title between 65 and 87 bytes retains some of the same
        // characters in its 64-byte prefix and 24-byte suffix.
        let title = "An Adventurer's Guide to the Distant Lands and Other Remarkable Vol2";
        assert!(title.len() > 64 && title.len() < 88);
        let beginning = &title[..64];
        let saved_end = &title[title.len() - 24..];
        let (continuation, missing_middle) =
            title_suffix_continuation(beginning, saved_end, title.len() as u8);
        assert!(!missing_middle);
        assert_eq!(format!("{beginning}{continuation}"), title);
        assert_eq!(continuation, "Vol2");

        let font = literata(FontStyle::Regular);
        let (head, tail, omitted) =
            middle_title_parts(font, beginning, saved_end, title.len() as u8, 2000);
        assert!(!omitted);
        assert_eq!(format!("{head}{tail}"), title);
        let (head, tail, omitted) =
            middle_title_parts(font, beginning, saved_end, title.len() as u8, 220);
        assert!(omitted);
        assert!(title.starts_with(head));
        assert!(title.ends_with(tail));
        assert!(head.len() + tail.len() <= title.len());

        let (tail, gap) = title_suffix_continuation("A", "Unrelated last chapter", 100);
        assert!(gap);
        assert_eq!(tail, "Unrelated last chapter");
        // Keep UTF-8 boundaries when a multibyte character straddles the
        // stored prefix/tail overlap.
        let utf8 = format!("{}物語巻末続編", "A".repeat(59));
        let prefix = &utf8[..62];
        let suffix = &utf8[utf8.len() - 24..];
        let (end, gap) = title_suffix_continuation(prefix, suffix, utf8.len() as u8);
        assert!(!gap);
        assert_eq!(format!("{prefix}{end}"), utf8);
    }

    #[test]
    fn repeated_title_fragments_do_not_hide_an_unstored_middle() {
        // The first and last 24 bytes match, but the title has 40 unseen
        // middle bytes. A textual overlap is not evidence of contiguity.
        let full = format!("{}{}{}", "A".repeat(64), "B".repeat(40), "A".repeat(24));
        let prefix = &full[..64];
        let suffix = &full[full.len() - 24..];
        let (tail, missing_middle) = title_suffix_continuation(prefix, suffix, full.len() as u8);
        assert!(missing_middle);
        assert_eq!(tail, suffix);

        // v13 rows without a saved title length must also be conservative.
        let (tail, unknown_gap) = title_suffix_continuation(prefix, suffix, 0);
        assert!(unknown_gap);
        assert_eq!(tail, suffix);

        let font = literata(FontStyle::Regular);
        let (head, tail, omitted) =
            middle_title_parts(font, prefix, suffix, full.len() as u8, 2000);
        assert!(omitted);
        assert_eq!(head, prefix);
        assert_eq!(tail, suffix);
    }

    #[test]
    fn volumes_take_only_their_own_width_and_stay_whole() {
        let font = literata(FontStyle::Regular);
        for number in ["1", "10", "12.5", "100", "1000.5", "1234567890123456"] {
            assert_eq!(
                library_volume_width(font, number),
                usize::from(measure_text(font, number)),
                "{number}"
            );
        }
        assert!(library_volume_width(font, "9") < library_volume_width(font, "10"));
    }

    /// A cut title leaves at most a twentieth of its row, plus one glyph, empty
    /// before the mark. The cut moves back to a word break only within that.
    #[test]
    fn cut_titles_fill_their_row() {
        let font = literata(FontStyle::Regular);
        for title in [
            "Sentenced to Be a Hero: The Prison Records of Penal Hero Unit 9004",
            "86\u{2014}EIGHTY-SIX: Gun Smoke on the Water",
            "Mushoku Tensei: Jobless Reincarnation",
            "Zilbagias the Demon Prince: How the Seventh Prince Brought Down the Kingdom",
        ] {
            for width in [180u16, 240, 300, 360, 420] {
                let (shown, cut) = end_truncated(font, title, width);
                if !cut {
                    continue;
                }
                let used = measure_text(font, shown) + measure_text(font, OMISSION);
                assert!(used <= width, "{title} at {width}");
                assert!(
                    width - used <= width / WORD_SLACK_DIVISOR + 24,
                    "{title} at {width}: {shown:?} leaves {} px",
                    width - used
                );
            }
        }
    }

    #[test]
    fn cut_titles_carry_an_omission_mark() {
        let font = literata(FontStyle::Regular);
        let title = "Mushoku Tensei: Jobless Reincarnation";
        assert_eq!(end_truncated(font, title, 2000), (title, false));
        let (shown, cut) = end_truncated(font, title, 200);
        assert!(cut);
        assert!(title.starts_with(shown) && shown.len() < title.len());
        assert!(measure_text(font, shown) + measure_text(font, OMISSION) <= 200);
    }

    #[test]
    fn an_ending_inside_the_prefix_adds_nothing_and_marks_no_gap() {
        // A 64-byte title followed by a newline in the OPF overflows the
        // prefix by the whitespace alone. A row may hold the title's last
        // 23 bytes as an ending; recorded length 64 shows the prefix is the
        // whole title.
        let title = "A".repeat(64);
        let ending = &title[41..];
        assert_eq!(title_suffix_continuation(&title, ending, 64), ("", false));
        let font = literata(FontStyle::Regular);
        let (head, tail, omitted) = middle_title_parts(font, &title, ending, 64, u16::MAX);
        assert_eq!((head, tail, omitted), (title.as_str(), "", false));
        let book = crate::UiLibraryRow {
            name: &title,
            is_folder: false,
            series: "",
            title_suffix: ending,
            title_len: 64,
            volume: "",
            file_name: "",
            open: false,
        };
        let mut buf = [0; JOINED_TITLE_BYTES];
        assert_eq!(joined_title(&book, &mut buf), (title.as_str(), false));
    }

    #[test]
    fn volumes_display_without_padding_or_a_zero_fraction() {
        for (stored, shown) in [
            ("1", "1"),
            ("01", "1"),
            ("1.0", "1"),
            ("1.50", "1.5"),
            ("2.05", "2.05"),
            ("100.0", "100"),
            ("10", "10"),
            ("0", "0"),
            ("00", "0"),
            ("0.5", "0.5"),
            ("00.5", "0.5"),
            ("0.0", "0"),
        ] {
            assert_eq!(display_volume(stored), shown, "{stored}");
        }
    }

    #[test]
    fn the_omission_mark_is_one_narrower_glyph() {
        let font = literata(FontStyle::Regular);
        assert!(font.glyph(0x2026).is_some());
        assert!(measure_text(font, OMISSION) < measure_text(font, "..."));
    }

    #[test]
    fn cuts_land_between_words_when_the_dropped_fragment_is_short() {
        let font = literata(FontStyle::Regular);
        // A cut inside a word keeps the fragment only when the fragment is
        // wider than the slack; otherwise the cut moves back to a word break.
        let check = |text: &str, head: &str, room: u16| {
            if text[head.len()..].starts_with(|c: char| !c.is_alphanumeric()) {
                return;
            }
            let fragment = head.rfind(' ').map_or(head, |at| &head[at..]);
            assert!(
                measure_text(font, fragment) > room / WORD_SLACK_DIVISOR,
                "{room}: {head:?} kept a short fragment"
            );
        };
        let title = "Mushoku Tensei: Jobless Reincarnation";
        for width in [150, 200, 250, 300] {
            let (shown, cut) = end_truncated(font, title, width);
            assert!(cut, "{width}");
            check(title, shown, width);
            assert!(!shown.ends_with(':'), "{width}: {shown:?}");
        }
        let long = "The Hitchhiker's Guide to the Galaxy: The Original Radio Scripts";
        for width in [260, 300, 340, 380, 420] {
            let (head, tail, omitted) = middle_title_parts(font, long, "", 0, width);
            assert!(omitted);
            check(
                long,
                head,
                width.saturating_sub(measure_text(font, OMISSION)),
            );
            assert!(!head.ends_with('\''), "{width}: {head:?}");
            let start = long.len() - tail.len();
            assert!(long[..start].ends_with(' '), "{width}: {tail:?}");
        }
        let adventurer = "An Adventurer's Guide to the Distant Lands and Other Remarkable Places";
        for width in [300, 360, 400] {
            let (_, tail, _) = middle_title_parts(font, adventurer, "", 0, width);
            let start = adventurer.len() - tail.len();
            assert!(adventurer[..start].ends_with(' '), "{width}: {tail:?}");
        }
        // Without spaces the cut stays where the measure put it.
        let unspaced = "異世界の物語とその続きの長い長い題名です";
        let (shown, cut) = end_truncated(font, unspaced, 120);
        assert!(cut && !shown.is_empty() && unspaced.starts_with(shown));
    }

    #[test]
    fn file_names_wrap_at_underscores_and_dots() {
        let font = literata(FontStyle::Regular);
        let name = "Spellblades_v03_collectors_edition.epub";
        let ([first, second], count, overflow) = wrap_file_name(font, name, 300);
        assert_eq!(count, 2);
        assert!(!overflow, "{first:?} {second:?}");
        assert_eq!(
            (first, second),
            ("Spellblades_v03_collectors_", "edition.epub")
        );
        // With the dot in reach the extension moves down whole.
        let ([first, second], _, _) = wrap_file_name(font, name, 400);
        assert_eq!(
            (first, second),
            ("Spellblades_v03_collectors_edition", ".epub")
        );
        // A name too long for two lines has its second line cut, with no
        // period left against the mark.
        let longer = "Spellblades_v03_collectors_edition_with_bonus_story.epub";
        let ([_, second], _, overflow) = wrap_file_name(font, longer, 300);
        assert!(overflow && !second.ends_with('.'), "{second:?}");
        assert_eq!(
            wrap_file_name(font, "Dune.epub", 300),
            (["Dune.epub", ""], 1, false)
        );
    }

    /// A no-volume title joined across a proven overlap is cut as one
    /// string: its tail reaches back past the 3-byte stored ending.
    #[test]
    fn a_joined_title_is_cut_in_the_middle_as_one_string() {
        let full = "The Complete Works of William Shakespeare in One Volume, with Notes";
        assert!(full.len() > 64 && full.len() < 88);
        let stored = crate::UiLibraryRow {
            name: &full[..64],
            is_folder: false,
            series: "",
            title_suffix: &full[full.len() - 24..],
            title_len: full.len() as u8,
            volume: "",
            file_name: "",
            open: false,
        };
        let whole = crate::UiLibraryRow {
            name: full,
            title_suffix: "",
            ..stored
        };
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::PortraitButtonsRight,
        ] {
            let draw = |row: crate::UiLibraryRow<'_>| {
                let rows = [row];
                let mut fb = Framebuffer::new();
                fb.set_frame(frame_for(orientation));
                render_shell(
                    &mut fb,
                    &UiShell {
                        selection: 0,
                        library_entries: &rows,
                        library_total: 1,
                        library_move_pending: false,
                        library_rescanning: false,
                        library_menu: app_core::LibraryMenu::None,
                        ..rescan_shell(orientation, None)
                    },
                );
                fb
            };
            assert_eq!(draw(stored).bytes(), draw(whole).bytes(), "{orientation:?}");
        }
    }

    #[test]
    fn series_folders_drop_the_series_name_their_titles_repeat() {
        let book = |series, volume| crate::UiLibraryRow {
            name: "",
            is_folder: false,
            series,
            title_suffix: "",
            title_len: 0,
            volume,
            file_name: "",
            open: false,
        };
        let strip = |title, row: &crate::UiLibraryRow<'_>, folder| {
            title_without_series_prefix(title, row, folder)
        };
        let bookworm = book("Ascendance of a Bookworm", "2.5");
        let title = "Ascendance of a Bookworm: Part 3";
        assert_eq!(
            strip(title, &bookworm, "Ascendance of a Bookworm"),
            "Part 3"
        );
        // Case and punctuation may differ between folder and series.
        assert_eq!(
            strip(title, &bookworm, "ascendance of a bookworm"),
            "Part 3"
        );
        let rezero = book("Re:Zero", "4");
        assert_eq!(
            strip("Re:Zero - Truth of Zero", &rezero, "Re-Zero"),
            "Truth of Zero"
        );
        // The title stays whole when nothing would remain, at the root, or in
        // a folder of other books.
        let mushoku = book("Mushoku Tensei: Jobless Reincarnation", "1");
        let whole = "Mushoku Tensei: Jobless Reincarnation";
        assert_eq!(
            strip(whole, &mushoku, "Mushoku Tensei: Jobless Reincarnation"),
            whole
        );
        assert_eq!(strip(title, &bookworm, ""), title);
        assert_eq!(strip(title, &bookworm, "Light Novels"), title);
        // A folder name alone is not evidence of a series. A book whose title
        // starts with the folder's name keeps it unless its series metadata
        // names that folder: no series, an unrelated series, or a series the
        // folder names only the start of.
        let new_hope = "Star Wars: A New Hope";
        assert_eq!(strip(new_hope, &book("", "4"), "Star"), new_hope);
        assert_eq!(
            strip(new_hope, &book("Original Trilogy", "1"), "Star"),
            new_hope
        );
        assert_eq!(strip(new_hope, &book("Star Wars", "4"), "Star"), new_hope);
        assert_eq!(
            strip(title, &book("", "3"), "Ascendance of a Bookworm"),
            title
        );
        assert_eq!(strip(whole, &mushoku, "Mushoku Tensei"), whole);
        // The series name must end at a word break in the title.
        assert_eq!(
            strip("Dunes of Arrakis", &book("Dune", "1"), "Dune"),
            "Dunes of Arrakis"
        );
    }

    /// These titles come from a real card and from common edition and
    /// completion notes.
    #[test]
    fn volume_rows_drop_only_the_volume_marker() {
        for (title, volume, expected) in [
            // The full trailing note repeats the title and adds "novel", so
            // it stays like any other note with more words.
            (
                "Reign of the Seven Spellblades, Vol. 9 (light novel) (Reign of the Seven \
                 Spellblades (novel))",
                "9",
                "Reign of the Seven Spellblades (light novel) (Reign of the Seven \
                 Spellblades (novel))",
            ),
            (
                "Stuck in a Time Loop Volume 2 [Complete]",
                "2",
                "Stuck in a Time Loop [Complete]",
            ),
            (
                "Some Series, Vol. 3 (Illustrated Edition)",
                "3",
                "Some Series (Illustrated Edition)",
            ),
            (
                "Some Series, Vol. 4 (Omnibus Edition) [Complete]",
                "4",
                "Some Series (Omnibus Edition) [Complete]",
            ),
            ("Story (Vol. 3) [Complete]", "3", "Story [Complete]"),
            ("Story [Complete] (Vol. 2)", "2", "Story [Complete]"),
            ("Story [3] (Deluxe)", "3", "Story (Deluxe)"),
            ("Some Series, Vol. 5 (Some Series)", "5", "Some Series"),
            ("Some Series, Vol. 5 (some series)", "5", "Some Series"),
            (
                "Some Series, Vol. 5 (Some Series (Manga))",
                "5",
                "Some Series (Some Series (Manga))",
            ),
            // A note that repeats the title with more words names an edition.
            (
                "Some Series, Vol. 3 (Some Series Illustrated Edition)",
                "3",
                "Some Series (Some Series Illustrated Edition)",
            ),
            (
                "Some Series, Vol. 3 (Some Series Complete Edition)",
                "3",
                "Some Series (Some Series Complete Edition)",
            ),
            (
                "Some Series, Vol. 3 (Some Series (Collector's Edition))",
                "3",
                "Some Series (Some Series (Collector's Edition))",
            ),
            // The card keeps this title's first 64 and last 24 bytes, so the
            // joined title has an omission inside its last note.
            (
                "Reign of the Seven Spellblades, Vol. 9 (light novel) (Reign of t\u{2026}\
                 Seven Spellblades (novel))",
                "9",
                "Reign of the Seven Spellblades (light novel)",
            ),
            (
                "86\u{2014}EIGHTY-SIX, Vol. 7: Mist",
                "07",
                "86\u{2014}EIGHTY-SIX: Mist",
            ),
            (
                "Series, Vol. 7: Mist (Special Edition)",
                "7",
                "Series: Mist (Special Edition)",
            ),
            (
                "Sentenced to Be a Hero, Vol. 1: The Prison Records",
                "1",
                "Sentenced to Be a Hero: The Prison Records",
            ),
            ("Series Vol. 4 - The Return", "4", "Series: The Return"),
            (
                "Series Vol. 4 \u{2014} The Return",
                "4",
                "Series: The Return",
            ),
            // Unchanged: another volume, a dash inside a word, no marker,
            // a note that is not the volume, or nothing before the marker.
            (
                "86\u{2014}EIGHTY-SIX, Vol. 7: Mist",
                "8",
                "86\u{2014}EIGHTY-SIX, Vol. 7: Mist",
            ),
            ("Re-Zero Vol. 4-Truth", "4", "Re-Zero Vol. 4-Truth"),
            ("A Tale (light novel)", "1", "A Tale (light novel)"),
            ("A Tale (Part 3)", "3", "A Tale (Part 3)"),
            ("Volume 3: Origins", "3", "Volume 3: Origins"),
            ("Story (Vol. 3)", "3", "Story"),
        ] {
            let mut buf = [0; JOINED_TITLE_BYTES];
            assert_eq!(
                title_without_volume(title, volume, &mut buf),
                expected,
                "{title}"
            );
        }
    }

    #[test]
    fn known_volume_removes_only_matching_terminal_title_marker() {
        for (title, volume, expected) in [
            (
                "Reign of the Seven Spellblades, Vol. 1",
                "1",
                "Reign of the Seven Spellblades",
            ),
            (
                "Reign of the Seven Spellblades, Vol. 10",
                "10",
                "Reign of the Seven Spellblades",
            ),
            ("Another Story Volume 12.5", "12.5", "Another Story"),
            ("Another Story (Volume 2)", "2", "Another Story"),
            ("Another Story Vol.3", "3", "Another Story"),
            ("Volume 2", "2", "Volume 2"),
            ("My Story Volume 2", "3", "My Story Volume 2"),
            ("Story 2", "2", "Story 2"),
            ("Story: Book 2", "2", "Story"),
            ("Story vol 3", "3", "Story"),
            ("Story VOLUME 3", "3", "Story"),
            ("Story, Vol. 03", "3", "Story"),
            ("Story Vol. 3", "3.0", "Story"),
            ("Story #3", "3", "Story"),
            ("Story (3)", "3", "Story"),
            ("Story [Vol. 3]", "3", "Story"),
            ("Story - Volume 2.5", "2.50", "Story"),
            ("Story Vol. 31", "3", "Story Vol. 31"),
            ("Story Revol 3", "3", "Story Revol 3"),
            ("Story Vol.", "3", "Story Vol."),
        ] {
            assert_eq!(
                title_without_volume_suffix(title, volume),
                expected,
                "{title}"
            );
        }
        assert_eq!(
            title_without_volume_suffix("異世界物語 Vol. 12", "12"),
            "異世界物語"
        );
    }

    #[test]
    fn library_titles_keep_their_width_when_a_hidden_volume_enters_the_window() {
        // A loaded 11-row slice spans both viewports, but its last row is
        // offscreen in either orientation. Its metadata must not change the
        // width or truncation of the visible book titles.
        let book = crate::UiLibraryRow {
            name: concat!(
                "A Very Long Book Title with an Unusually Detailed Subtitle That Goes On ",
                "for Several More Sentences and Ends with Volume Eleven"
            ),
            is_folder: false,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "",
            open: false,
        };
        let rows_without_volume = [book; 11];
        let mut rows_with_hidden_volume = rows_without_volume;
        rows_with_hidden_volume[10].volume = "11";

        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            let base = UiShell {
                selection: 0,
                library_entries: &rows_without_volume,
                library_total: 11,
                library_move_pending: false,
                library_rescanning: false,
                library_menu: app_core::LibraryMenu::None,
                ..rescan_shell(orientation, None)
            };
            let mut first = Framebuffer::new();
            first.set_frame(frame_for(orientation));
            render_shell(&mut first, &base);
            let changed = UiShell {
                library_entries: &rows_with_hidden_volume,
                ..base
            };
            let mut second = Framebuffer::new();
            second.set_frame(frame_for(orientation));
            render_shell(&mut second, &changed);
            assert_eq!(
                first.bytes(),
                second.bytes(),
                "{orientation:?}: an offscreen volume must not reflow visible titles"
            );
        }
    }

    /// The catalog keeps a long title as a 64-byte prefix and a 24-byte
    /// ending, which overlap for a title under 88 bytes. Joined and wrapped
    /// as one string, it must draw exactly as the whole title would, in the
    /// list and in Book details. A word across the join stays in one piece.
    #[test]
    fn stored_title_fragments_draw_as_the_whole_title() {
        let full = "Reign of the Seven Spellblades: The Complete and Unabridged \
                    Collector's Edition, Vol. 3";
        assert!(full.len() > 64 && full.len() < 88);
        let stored = crate::UiLibraryRow {
            name: &full[..64],
            is_folder: false,
            series: "Reign of the Seven Spellblades",
            title_suffix: &full[full.len() - 24..],
            title_len: full.len() as u8,
            volume: "3",
            file_name: "",
            open: false,
        };
        let whole = crate::UiLibraryRow {
            name: full,
            title_suffix: "",
            ..stored
        };
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            for menu in [app_core::LibraryMenu::None, app_core::LibraryMenu::Details] {
                let draw = |row: crate::UiLibraryRow<'_>| {
                    let rows = [row];
                    let mut fb = Framebuffer::new();
                    fb.set_frame(frame_for(orientation));
                    render_shell(
                        &mut fb,
                        &UiShell {
                            selection: 0,
                            library_entries: &rows,
                            library_total: 1,
                            library_move_pending: false,
                            library_rescanning: false,
                            library_menu: menu,
                            ..rescan_shell(orientation, None)
                        },
                    );
                    fb
                };
                assert_eq!(
                    draw(stored).bytes(),
                    draw(whole).bytes(),
                    "{orientation:?} {menu:?}"
                );
            }
        }
    }

    #[test]
    fn details_cannot_mask_unreadable_or_relisting_library_status() {
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            let details = UiShell {
                library_menu: app_core::LibraryMenu::Details,
                library_entries: &[],
                library_total: 0,
                ..rescan_shell(orientation, None)
            };
            let scanning = UiShell {
                library_status: UiLibraryStatus::Scanning,
                ..details
            };
            let error = UiShell {
                library_status: UiLibraryStatus::Error,
                ..details
            };
            let mut loading_frame = Framebuffer::new();
            loading_frame.set_frame(frame_for(orientation));
            render_shell(&mut loading_frame, &scanning);
            let mut error_frame = Framebuffer::new();
            error_frame.set_frame(frame_for(orientation));
            render_shell(&mut error_frame, &error);
            assert_ne!(
                loading_frame.bytes(),
                error_frame.bytes(),
                "{orientation:?}: a stale Details view must not mask the status note"
            );
        }
    }

    #[test]
    fn details_screen_is_static_and_does_not_draw_the_underlying_list() {
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            let rows = [crate::UiLibraryRow {
                name: "An Adventurer's Guide to the Distant Lands and Other Remarkable Places",
                is_folder: false,
                series: "The Wanderer's Library",
                title_suffix: "Volume 12.5",
                title_len: 0,
                volume: "12.5",
                file_name: "",
                open: false,
            }];
            let normal = UiShell {
                selection: 0,
                library_entries: &rows,
                library_total: 1,
                library_move_pending: false,
                library_rescanning: false,
                library_menu: app_core::LibraryMenu::None,
                ..rescan_shell(orientation, None)
            };
            let mut list = Framebuffer::new();
            list.set_frame(frame_for(orientation));
            render_shell(&mut list, &normal);
            let details = UiShell {
                library_menu: app_core::LibraryMenu::Details,
                ..normal
            };
            let mut first = Framebuffer::new();
            first.set_frame(frame_for(orientation));
            render_shell(&mut first, &details);
            let mut again = Framebuffer::new();
            again.set_frame(frame_for(orientation));
            render_shell(&mut again, &details);
            assert_eq!(first.bytes(), again.bytes(), "{orientation:?}");
            assert_ne!(first.bytes(), list.bytes(), "{orientation:?}");

            // Changing any persisted metadata field must change the Details
            // frame, in both portrait and landscape. This also ensures the
            // trailing title and volume are not accidentally omitted.
            let variants = [
                (
                    "title",
                    crate::UiLibraryRow {
                        name: "A Different Book",
                        ..rows[0]
                    },
                ),
                (
                    "series",
                    crate::UiLibraryRow {
                        series: "Another Series",
                        ..rows[0]
                    },
                ),
                (
                    "title suffix",
                    crate::UiLibraryRow {
                        title_suffix: "Volume 13.5",
                        ..rows[0]
                    },
                ),
                (
                    "volume",
                    crate::UiLibraryRow {
                        volume: "13.5",
                        ..rows[0]
                    },
                ),
                (
                    "file name",
                    crate::UiLibraryRow {
                        file_name: "Adventurer's Guide 12.5.epub",
                        open: false,
                        ..rows[0]
                    },
                ),
            ];
            for (field, row) in variants {
                let changed_rows = [row];
                let changed = UiShell {
                    library_entries: &changed_rows,
                    ..details
                };
                let mut frame = Framebuffer::new();
                frame.set_frame(frame_for(orientation));
                render_shell(&mut frame, &changed);
                assert_ne!(
                    first.bytes(),
                    frame.bytes(),
                    "{orientation:?}: changing {field} should affect Details"
                );
            }
        }
    }

    #[test]
    fn wrap_title_lines_fits_alice_on_three_portrait_lines() {
        // The portrait content measure (444 - 44). Two lines cut this title
        // mid-word; the third line lets it render whole.
        let font = literata_display();
        let title = "Alice's Adventures in Wonderland";
        let (lines, count, overflow) = wrap_title_lines(font, title, 400, 3);
        assert_eq!(&lines[..count], &["Alice's", "Adventures in", "Wonderland"]);
        assert!(!overflow);
        for line in &lines[..count] {
            assert!(measure_text(font, line) <= 400);
        }
    }

    #[test]
    fn wrap_title_lines_flags_overflow_and_reserves_ellipsis_room() {
        let font = literata_display();
        let title = "The Collected Correspondence of an Unhurried Victorian Naturalist";
        let (lines, count, overflow) = wrap_title_lines(font, title, 400, 3);
        assert_eq!(count, 3);
        assert!(overflow);
        let dots = measure_text(font, "...");
        assert!(measure_text(font, lines[2]) + dots <= 400);
    }

    #[test]
    fn wrap_title_keeps_short_titles_on_one_line() {
        let font = literata_display();
        let (first, second) = wrap_title(font, "Dune", 530);
        assert_eq!(first, "Dune");
        assert!(second.is_empty());
    }

    #[test]
    fn wrap_title_breaks_long_titles_at_a_word_boundary() {
        let font = literata_display();
        let title = "Harry Potter and the Methods of Rationality";
        let (first, second) = wrap_title(font, title, 530);
        assert!(!second.is_empty());
        assert!(measure_text(font, first) <= 530);
        assert!(measure_text(font, second) <= 530);
        // The break consumes the separating space and loses no words up
        // to the second line's own truncation point.
        assert!(title.starts_with(first));
        assert!(title[first.len() + 1..].starts_with(second));
    }

    #[test]
    fn wrap_title_truncates_an_unbreakable_word() {
        let font = literata_display();
        let title = "Donaudampfschifffahrtsgesellschaftskapitaen";
        let (first, second) = wrap_title(font, title, 200);
        assert!(measure_text(font, first) <= 200);
        assert!(second.is_empty());
        // The cut is final and the caller draws `...` after it, so the two
        // together stay within the measure, as on the last line of a
        // breakable title.
        let (lines, count, overflow) = wrap_title_lines(font, title, 200, 2);
        assert!(overflow);
        assert_eq!(count, 1);
        assert!(
            measure_text(font, lines[0]) + measure_text(font, "...") <= 200,
            "{:?} plus the dots overruns",
            lines[0]
        );
        assert!(!lines[0].is_empty());
    }

    /// The rule carries the percent: it reads empty until the scan says, it
    /// grows with the percent, and it stops at full.
    #[test]
    fn the_rescan_rule_carries_its_percent() {
        let footer = |percent: Option<u8>| {
            let mut fb = Framebuffer::new();
            fb.set_frame(FbFrame::Landscape);
            fb.clear(true);
            rescan_footer(
                &mut fb,
                ShellLayout::for_orientation(UiOrientation::LandscapeButtonsBottom),
                percent,
            );
            fb.bytes().to_vec()
        };
        assert_eq!(footer(None), footer(Some(0)));
        assert_ne!(footer(Some(0)), footer(Some(40)));
        assert_ne!(footer(Some(40)), footer(Some(100)));
        assert_eq!(footer(Some(250)), footer(Some(100)));
    }

    fn rescan_shell(orientation: UiOrientation, percent: Option<u8>) -> UiShell<'static> {
        const ROWS: [crate::UiLibraryRow<'static>; 3] = [
            crate::UiLibraryRow {
                name: "Shelf",
                is_folder: true,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
            crate::UiLibraryRow {
                name: "A Very Long Book Title That Runs Past The Column",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
            crate::UiLibraryRow {
                name: "Added",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
        ];
        UiShell {
            view: UiView::Library,
            orientation,
            front_pages_left: false,
            refresh_policy: UiRefreshPolicy::FullOnWake,
            font_size: Default::default(),
            line_spacing: Default::default(),
            font_weight: Default::default(),
            font_family: Default::default(),
            alignment: Default::default(),
            image_mode: UiImageMode::Display,
            margins: display::font::Margins::Narrow,
            custom_font_name: "",
            frontlight_available: false,
            frontlight_brightness: 0,
            frontlight_warmth: 0,
            selection: 2,
            chapter: 0,
            chapter_title: "",
            page: 0,
            page_count: 0,
            // Three digits: the widest corner the clear has to stop short of.
            battery_percent: 100,
            active_book: crate::UiBook {
                title: "",
                author: "",
                progress_permille: 0,
                cover: None,
            },
            library_status: UiLibraryStatus::Ready,
            library_entries: &ROWS,
            library_window_start: 0,
            library_folder: "",
            library_total: 3,
            chapters: &[],
            chapters_window_start: 0,
            chapters_total: 0,
            chapters_expanded: None,
            chapter_subsections: &[],
            sync_status: UiSyncStatus::NotConfigured,
            wifi_ssid: "",
            library_menu: app_core::LibraryMenu::None,
            library_move_pending: true,
            library_rescanning: true,
            library_rescan_percent: percent,
            #[cfg(feature = "touch-ui")]
            input_model: crate::UiInputModel::BezelKeys,
            return_origin: app_core::ReturnOrigin::Home,
            #[cfg(feature = "touch-ui")]
            touch_home_continue: app_core::TouchHomeContinue::OpenGuide,
            #[cfg(feature = "touch-ui")]
            custom_font_available: false,
            #[cfg(feature = "touch-ui")]
            font_pack: 0,
            #[cfg(feature = "touch-ui")]
            font_pack_count: 0,
            #[cfg(feature = "touch-ui")]
            touch_library_in_folder: false,
            #[cfg(feature = "touch-ui")]
            touch_viewport_start: 0,
            #[cfg(feature = "touch-ui")]
            clock: app_core::WallClock::ABSENT,
            #[cfg(feature = "touch-ui")]
            settings_screen: app_core::SettingsScreen::LIST,
            #[cfg(feature = "touch-ui")]
            clock_format: app_core::ClockFormat::TwentyFourHour,
            key_sheet: true,
        }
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

    /// The portrait key strip draws bare icons, with nothing between the
    /// top of the strip and the icons for any key.
    #[test]
    fn portrait_key_icons_carry_no_mark() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let layout = ShellLayout::for_orientation(orientation);
        for view in [UiView::Library, UiView::Settings, UiView::Home] {
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            let shell = UiShell {
                view,
                library_move_pending: false,
                library_rescanning: false,
                ..rescan_shell(orientation, None)
            };
            render_shell(&mut fb, &shell);
            let strip_top = layout.frame_height - PORTRAIT_KEY_STRIP_LIFT;
            let icon_top = layout.frame_height - 36;
            for slot in 0..4 {
                let x = layout.key_pos(slot);
                assert!(
                    !has_black_pixel_in_rect(&fb, x - 12, strip_top, x + 12, icon_top),
                    "{view:?} slot {slot}"
                );
                assert!(
                    has_black_pixel_in_rect(&fb, x - 12, icon_top, x + 12, icon_top + 24),
                    "{view:?} slot {slot} has its icon"
                );
            }
        }
    }

    /// Portrait Home names its four keys above their icons. Landscape
    /// already spells them out beside the buttons.
    #[test]
    fn portrait_home_names_its_keys() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let layout = ShellLayout::for_orientation(orientation);
        let band = |view: UiView| {
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            let shell = UiShell {
                view,
                library_move_pending: false,
                library_rescanning: false,
                ..rescan_shell(orientation, None)
            };
            render_shell(&mut fb, &shell);
            let top = layout.frame_height - PORTRAIT_KEY_LABEL_LIFT - 14;
            let bottom = layout.frame_height - PORTRAIT_KEY_STRIP_LIFT;
            [0usize, 1, 2, 3].map(|slot| {
                let x = layout.key_pos(slot);
                has_black_pixel_in_rect(&fb, x - 40, top, x + 40, bottom)
            })
        };
        assert_eq!(band(UiView::Home), [true; 4]);
        assert_eq!(band(UiView::Settings), [false; 4]);
    }

    /// Home writes the progress as a number beside its rule once the book
    /// has been measured, and draws the bare rule before that.
    #[test]
    fn home_numbers_its_progress_rule_for_a_measured_book() {
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::PortraitButtonsLeft,
        ] {
            let layout = ShellLayout::for_orientation(orientation);
            let beside_rule = |page_count: u32| {
                let mut fb = Framebuffer::new();
                fb.set_frame(frame_for(orientation));
                let shell = UiShell {
                    view: UiView::Home,
                    page: 37,
                    page_count,
                    active_book: crate::UiBook {
                        title: "Short",
                        author: "",
                        progress_permille: 0,
                        cover: None,
                    },
                    ..rescan_shell(orientation, None)
                };
                render_shell(&mut fb, &shell);
                // Right of the rule and above the key strip nothing else
                // on Home reaches, so any ink there is the number.
                let x = layout.content_x + 240 + 8;
                has_black_pixel_in_rect(&fb, x, 60, x + 50, fb.frame_height() as i16 - 100)
            };
            assert!(
                beside_rule(90),
                "{orientation:?}: a measured book shows its percent"
            );
            assert!(
                !beside_rule(0),
                "{orientation:?}: an unmeasured book shows the bare rule"
            );
        }
    }

    /// The reading sheet's status line draws the progress rule and the
    /// chapter only when it has them, and a long chapter title stops short
    /// of the battery.
    #[test]
    fn reading_sheet_status_shows_what_it_has_and_keeps_clear_of_the_battery() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let layout = ShellLayout::for_orientation(orientation);
        let width = FbFrame::Portrait.width() as i16;
        let top = layout.frame_height
            - crate::reading::PORTRAIT_READING_SHEET_HEIGHT
            - crate::reading::PORTRAIT_READING_SHEET_STATUS_HEIGHT;
        let rail_top = layout.frame_height - PORTRAIT_KEY_STRIP_LIFT;
        let draw = |status: ReadingSheetStatus<'_>| {
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            fb.clear(false);
            render_reading_sheet(&mut fb, orientation, false, status);
            fb
        };
        let small = literata_small(FontStyle::Regular);
        let battery_x = width - 16 - measure_text(small, "100%") as i16;

        let bare = draw(ReadingSheetStatus {
            chapter_title: "",
            progress_permille: None,
            battery_percent: 100,
        });
        assert!(
            !has_black_pixel_in_rect(&bare, 0, top + 1, battery_x - 1, rail_top),
            "an unmeasured book with no chapter title shows the battery alone"
        );
        assert!(has_black_pixel_in_rect(
            &bare,
            battery_x,
            top + 1,
            width,
            rail_top
        ));

        let full = draw(ReadingSheetStatus {
            chapter_title:
                "A Remarkably Long Chapter Title That Runs On Well Past The Battery Corner",
            progress_permille: Some(420),
            battery_percent: 100,
        });
        assert!(
            has_black_pixel_in_rect(&full, 16, top + 1, 16 + 72, rail_top),
            "a measured book draws its progress rule"
        );
        assert!(
            has_black_pixel_in_rect(&full, 160, top + 1, battery_x - 24, rail_top),
            "the chapter title follows the percentage"
        );
        assert!(
            !has_black_pixel_in_rect(&full, battery_x - 23, top + 1, battery_x - 1, rail_top),
            "a long chapter title stops short of the battery"
        );
        assert!(
            (0..width).all(|x| !full.pixel(x as usize, top as usize)),
            "the hairline closes the sheet's top edge"
        );
    }

    /// The Library sets the open book in bold on the key boards too, with
    /// the selection arrow free to sit on another row.
    #[test]
    fn bezel_library_sets_the_open_book_in_bold() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let layout = ShellLayout::for_orientation(orientation);
        let row = |name, open| crate::UiLibraryRow {
            name,
            is_folder: false,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "",
            open,
        };
        let draw = |open: bool| {
            let entries = [row("First Book", false), row("Second Book", open)];
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            let shell = UiShell {
                selection: 0,
                library_entries: &entries,
                library_total: 2,
                library_move_pending: false,
                library_rescanning: false,
                ..rescan_shell(orientation, None)
            };
            render_shell(&mut fb, &shell);
            fb
        };
        let (plain, marked) = (draw(false), draw(true));
        let second_y = FIRST_ROW_Y + ROW_STEP;
        let ink = |fb: &Framebuffer, y: i16| {
            (y - 24..y + 8)
                .flat_map(|py| (layout.content_x..layout.content_right).map(move |px| (px, py)))
                .filter(|&(px, py)| !fb.pixel(px as usize, py as usize))
                .count()
        };
        assert!(
            ink(&marked, second_y) > ink(&plain, second_y),
            "the open book's row carries more ink in bold"
        );
        assert_eq!(
            ink(&marked, FIRST_ROW_Y),
            ink(&plain, FIRST_ROW_Y),
            "the other row is unchanged"
        );
    }

    #[test]
    fn pending_relist_draws_reading_the_card_instead_of_an_empty_library() {
        let orientation = UiOrientation::LandscapeButtonsBottom;
        let draw = |status: UiLibraryStatus| {
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            render_shell(
                &mut fb,
                &UiShell {
                    library_status: status,
                    library_entries: &[],
                    library_total: 2,
                    ..rescan_shell(orientation, None)
                },
            );
            fb
        };
        let pending = draw(UiLibraryStatus::Ready.while_relisting(true));
        let reading_card = draw(UiLibraryStatus::Scanning);
        let no_books = draw(UiLibraryStatus::Empty);
        assert_eq!(pending.bytes(), reading_card.bytes());
        assert_ne!(pending.bytes(), no_books.bytes());
        assert_eq!(
            UiLibraryStatus::Error.while_relisting(true),
            UiLibraryStatus::Error
        );
        assert_eq!(
            UiLibraryStatus::Empty.while_relisting(false),
            UiLibraryStatus::Empty
        );
    }

    /// Home draws the progress rule from a restored page before any open
    /// has clamped it to the count. A page at the top of the range draws the
    /// full rule, as the last page does.
    #[test]
    fn home_progress_from_a_restored_page_at_the_top_is_full() {
        let orientation = UiOrientation::LandscapeButtonsBottom;
        let home = |page| {
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            render_shell(
                &mut fb,
                &UiShell {
                    view: UiView::Home,
                    page,
                    page_count: 500,
                    ..rescan_shell(orientation, None)
                },
            );
            fb
        };
        assert!(home(u32::MAX).bytes() == home(499).bytes());
        assert!(home(499).bytes() != home(0).bytes());
    }

    /// The firmware's progress repaint redraws only the note, over a frame
    /// whose rows it cannot read mid-scan. What it leaves must be exactly the
    /// frame a full render draws, in every orientation, and the battery in
    /// the corner of the same line must survive it.
    #[test]
    fn a_progress_redraw_is_the_full_frame_at_that_percent() {
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            for (from, to) in [
                (None, Some(40)),
                (Some(40), Some(87)),
                (Some(9), Some(100)),
                (Some(100), Some(1)),
            ] {
                let mut redrawn = Framebuffer::new();
                redrawn.set_frame(frame_for(orientation));
                render_shell(&mut redrawn, &rescan_shell(orientation, from));
                redraw_rescan_footer(&mut redrawn, orientation, to);

                let mut full = Framebuffer::new();
                full.set_frame(frame_for(orientation));
                render_shell(&mut full, &rescan_shell(orientation, to));
                assert!(
                    redrawn.bytes() == full.bytes(),
                    "{orientation:?}: {from:?} redrawn as {to:?}"
                );
            }
        }
    }

    #[test]
    fn indexing_plate_progress_redraw_matches_fresh_plate() {
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            for (from, to) in [(None, Some(25)), (Some(25), Some(78)), (Some(78), Some(99))] {
                let mut redrawn = Framebuffer::new();
                redrawn.set_frame(frame_for(orientation));
                render_indexing_plate(&mut redrawn, from);
                redraw_indexing_plate_progress(&mut redrawn, to);

                let mut fresh = Framebuffer::new();
                fresh.set_frame(frame_for(orientation));
                render_indexing_plate(&mut fresh, to);
                assert!(
                    redrawn.bytes() == fresh.bytes(),
                    "{orientation:?}: plate {from:?} redrawn as {to:?}"
                );
            }
        }
    }

    #[test]
    fn catalog_refresh_footer_replaces_resting_library_footer_cleanly() {
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            for frontlight_available in [false, true] {
                let resting = UiShell {
                    frontlight_available,
                    library_move_pending: false,
                    library_rescanning: false,
                    library_rescan_percent: None,
                    ..rescan_shell(orientation, None)
                };
                let mut overlaid = Framebuffer::new();
                overlaid.set_frame(frame_for(orientation));
                render_shell(&mut overlaid, &resting);
                redraw_catalog_refresh_footer(
                    &mut overlaid,
                    orientation,
                    Some(45),
                    frontlight_available,
                    false,
                );

                let mut expected = Framebuffer::new();
                expected.set_frame(frame_for(orientation));
                render_shell(
                    &mut expected,
                    &UiShell {
                        frontlight_available,
                        library_move_pending: false,
                        ..rescan_shell(orientation, Some(45))
                    },
                );
                assert!(
                    overlaid.bytes() == expected.bytes(),
                    "{orientation:?}, touch={frontlight_available}: catalog refresh footer should cleanly replace resting library footer"
                );
            }
        }
    }

    #[test]
    fn catalog_refresh_footer_preserves_open_library_actions_sheet() {
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            let layout = ShellLayout::for_orientation(orientation);
            let sheet_bottom = (layout.footer_y() - 16) as usize;
            for frontlight_available in [false, true] {
                let open_sheet = UiShell {
                    frontlight_available,
                    library_move_pending: false,
                    library_rescanning: false,
                    library_rescan_percent: None,
                    library_menu: app_core::LibraryMenu::Sheet { row: 0 },
                    ..rescan_shell(orientation, None)
                };
                let mut base = Framebuffer::new();
                base.set_frame(frame_for(orientation));
                render_shell(&mut base, &open_sheet);

                let mut overlaid = Framebuffer::new();
                overlaid.set_frame(frame_for(orientation));
                overlaid.copy_from(&base);
                redraw_catalog_refresh_footer(
                    &mut overlaid,
                    orientation,
                    Some(25),
                    frontlight_available,
                    true,
                );

                let mut updated = Framebuffer::new();
                updated.set_frame(frame_for(orientation));
                updated.copy_from(&overlaid);
                redraw_catalog_refresh_footer(
                    &mut updated,
                    orientation,
                    Some(75),
                    frontlight_available,
                    true,
                );

                let mut direct = Framebuffer::new();
                direct.set_frame(frame_for(orientation));
                direct.copy_from(&base);
                redraw_catalog_refresh_footer(
                    &mut direct,
                    orientation,
                    Some(75),
                    frontlight_available,
                    true,
                );

                assert_eq!(
                    updated.bytes(),
                    direct.bytes(),
                    "{orientation:?}, touch={frontlight_available}: sheet progress update should match fresh overlay"
                );
                for y in 0..sheet_bottom {
                    for x in 0..base.frame_width() {
                        assert_eq!(
                            overlaid.pixel(x, y),
                            base.pixel(x, y),
                            "open sheet pixel modified at ({x}, {y}) for {orientation:?}, touch={frontlight_available}"
                        );
                    }
                }
                if !layout.portrait {
                    let (bat_x0, bat_x1) = if layout.mirrored {
                        (0usize, (WIDTH as i16 - FOOTER_RIGHT + 64) as usize)
                    } else {
                        ((FOOTER_RIGHT - 64) as usize, WIDTH)
                    };
                    for y in sheet_bottom..HEIGHT {
                        for x in bat_x0..bat_x1 {
                            assert_eq!(
                                overlaid.pixel(x, y),
                                base.pixel(x, y),
                                "landscape battery corner modified at ({x}, {y}) for {orientation:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn contents_322_entry_windowed_list_reports_correct_footer_position() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let layout = ShellLayout::for_orientation(orientation);

        // A 322-entry book whose resident window covers entries 173..322.
        // Entry 301 is selected.
        let mut chapters = [UiTocItem {
            title: "Chapter",
            level: 1,
            page: 1,
            has_subsections: false,
            expanded: false,
            is_subsection: false,
            chapter: 0,
        }; 149];
        for (i, item) in chapters.iter_mut().enumerate() {
            item.page = (174 + i) as u32;
            item.chapter = (173 + i) as u16;
        }

        let chapter_subsections = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
        let shell = UiShell {
            view: UiView::Chapters,
            selection: 301,
            chapters: &chapters,
            chapters_window_start: 173,
            chapters_total: 322,
            chapters_expanded: None,
            chapter_subsections: &chapter_subsections,
            ..rescan_shell(orientation, None)
        };

        let mut fb = Framebuffer::new();
        fb.set_frame(frame_for(orientation));
        render_shell(&mut fb, &shell);

        let mut fb_expected_footer = Framebuffer::new();
        fb_expected_footer.set_frame(frame_for(orientation));
        fb_expected_footer.clear(true);
        position_footer(&mut fb_expected_footer, layout, 302, 322);

        let mut fb_buggy_footer = Framebuffer::new();
        fb_buggy_footer.set_frame(frame_for(orientation));
        fb_buggy_footer.clear(true);
        position_footer(&mut fb_buggy_footer, layout, 129, 149);

        let footer_y = layout.footer_y() as usize;
        let y_min = footer_y.saturating_sub(15);
        let y_max = footer_y + 10;
        let width = if layout.portrait {
            display::WIDTH
        } else {
            display::HEIGHT
        };

        let mut expected_ink = 0usize;
        let mut matching_ink = 0usize;
        for y in y_min..=y_max {
            for x in 0..width {
                if !fb_expected_footer.pixel(x, y) {
                    expected_ink += 1;
                    if !fb.pixel(x, y) {
                        matching_ink += 1;
                    }
                }
            }
        }
        assert!(expected_ink > 0, "expected footer must have drawn ink");
        assert_eq!(
            matching_ink, expected_ink,
            "all ink pixels of '302 of 322' must be present on screen"
        );

        let mut buggy_ink_mismatch = 0usize;
        for y in y_min..=y_max {
            for x in 0..width {
                if !fb_buggy_footer.pixel(x, y) && fb.pixel(x, y) {
                    buggy_ink_mismatch += 1;
                }
            }
        }
        assert!(
            buggy_ink_mismatch > 0,
            "rendered screen must not match '129 of 149'"
        );
    }

    #[test]
    fn contents_orphaned_level2_entries_remain_visible_roots() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let chapters = [
            UiTocItem {
                title: "Chapter 1",
                level: 2,
                page: 1,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            },
            UiTocItem {
                title: "Chapter 2",
                level: 2,
                page: 10,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 1,
            },
        ];

        let chapter_subsections = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
        let shell = UiShell {
            view: UiView::Chapters,
            selection: 0,
            chapters: &chapters,
            chapters_window_start: 0,
            chapters_total: 2,
            chapters_expanded: None,
            chapter_subsections: &chapter_subsections,
            ..rescan_shell(orientation, None)
        };

        let mut fb = Framebuffer::new();
        fb.set_frame(frame_for(orientation));
        render_shell(&mut fb, &shell);

        let mut fb_empty = Framebuffer::new();
        fb_empty.set_frame(frame_for(orientation));
        render_shell(
            &mut fb_empty,
            &UiShell {
                view: UiView::Chapters,
                selection: 0,
                chapters: &[],
                chapters_window_start: 0,
                chapters_total: 0,
                chapters_expanded: None,
                chapter_subsections: &[],
                ..rescan_shell(orientation, None)
            },
        );

        assert_ne!(
            fb.bytes(),
            fb_empty.bytes(),
            "orphaned entries must remain visible and not display 'no chapters found'"
        );
    }

    #[test]
    fn contents_collapsed_subsections_do_not_skip_visible_parent_rows() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let layout = ShellLayout::for_orientation(orientation);

        // A 322-entry book:
        // Chapter 0: parent
        // Chapters 1..239: collapsed subsections (239 collapsed entries)
        // Chapters 240..321: parents
        // Selection: 240 (second visible item)
        // Even when chapters holds a window anchored at 240 where chapter 0
        // is outside window_start, chapter 0 must be drawn on row 0 and
        // chapter 240 on row 1 (selected).
        let mut chapter_subsections = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
        for c in 1..240 {
            chapter_subsections[c / 8] |= 1 << (c % 8);
        }

        let mut chapters = [UiTocItem {
            title: "Parent Chapter",
            level: 1,
            page: 100,
            has_subsections: false,
            expanded: false,
            is_subsection: false,
            chapter: 0,
        }; 82];
        for (i, item) in chapters.iter_mut().enumerate() {
            item.chapter = (240 + i) as u16;
            item.page = (240 + i) as u32;
        }

        let shell = UiShell {
            view: UiView::Chapters,
            selection: 240,
            chapters: &chapters,
            chapters_window_start: 240,
            chapters_total: 322,
            chapters_expanded: None,
            chapter_subsections: &chapter_subsections,
            ..rescan_shell(orientation, None)
        };

        let mut fb = Framebuffer::new();
        fb.set_frame(frame_for(orientation));
        render_shell(&mut fb, &shell);

        let mut fb_expected_footer = Framebuffer::new();
        fb_expected_footer.set_frame(frame_for(orientation));
        fb_expected_footer.clear(true);
        position_footer(&mut fb_expected_footer, layout, 2, 83);

        let footer_y = layout.footer_y() as usize;
        let y_min = footer_y.saturating_sub(15);
        let y_max = footer_y + 10;
        let width = if layout.portrait {
            display::WIDTH
        } else {
            display::HEIGHT
        };

        let mut expected_ink = 0usize;
        let mut matching_ink = 0usize;
        for y in y_min..=y_max {
            for x in 0..width {
                if !fb_expected_footer.pixel(x, y) {
                    expected_ink += 1;
                    if !fb.pixel(x, y) {
                        matching_ink += 1;
                    }
                }
            }
        }
        assert!(expected_ink > 0);
        assert_eq!(matching_ink, expected_ink, "footer must display '2 of 83'");

        let row0_y = FIRST_ROW_Y as usize;
        let row1_y = (FIRST_ROW_Y + TOC_ROW_STEP) as usize;
        let mut row0_ink = 0usize;
        let mut row1_ink = 0usize;
        for y in (row0_y - 20)..=(row0_y + 20) {
            for x in 0..width {
                if !fb.pixel(x, y) {
                    row0_ink += 1;
                }
            }
        }
        for y in (row1_y - 20)..=(row1_y + 20) {
            for x in 0..width {
                if !fb.pixel(x, y) {
                    row1_ink += 1;
                }
            }
        }
        assert!(row0_ink > 0, "row 0 must have drawn ink for chapter 0");
        assert!(row1_ink > 0, "row 1 must have drawn ink for chapter 240");
    }

    #[test]
    fn contents_collapsed_subsections_spanning_over_256_records() {
        let orientation = UiOrientation::PortraitButtonsLeft;

        // A book with 300 chapters:
        // Chapter 0: parent
        // Chapters 1..260: collapsed subsections (260 collapsed entries, spanning > 256 physical records)
        // Chapter 261: parent (selected)
        let mut chapter_subsections = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
        for c in 1..=260 {
            chapter_subsections[c / 8] |= 1 << (c % 8);
        }

        // chapters populated with visible rows (chapter 0 and chapter 261)
        let chapters = [
            UiTocItem {
                title: "Chapter 0 Root",
                level: 1,
                page: 1,
                has_subsections: true,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            },
            UiTocItem {
                title: "Chapter 261 Next Root",
                level: 1,
                page: 300,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 261,
            },
        ];

        let shell = UiShell {
            view: UiView::Chapters,
            selection: 261,
            chapters: &chapters,
            chapters_window_start: 0,
            chapters_total: 300,
            chapters_expanded: None,
            chapter_subsections: &chapter_subsections,
            ..rescan_shell(orientation, None)
        };

        let mut fb = Framebuffer::new();
        fb.set_frame(frame_for(orientation));
        render_shell(&mut fb, &shell);

        let row0_y = FIRST_ROW_Y as usize;
        let row1_y = (FIRST_ROW_Y + TOC_ROW_STEP) as usize;
        let width = display::WIDTH;
        let mut row0_ink = 0usize;
        let mut row1_ink = 0usize;
        for y in (row0_y - 20)..=(row0_y + 20) {
            for x in 0..width {
                if !fb.pixel(x, y) {
                    row0_ink += 1;
                }
            }
        }
        for y in (row1_y - 20)..=(row1_y + 20) {
            for x in 0..width {
                if !fb.pixel(x, y) {
                    row1_ink += 1;
                }
            }
        }
        assert!(row0_ink > 0, "row 0 must have drawn ink for chapter 0");
        assert!(row1_ink > 0, "row 1 must have drawn ink for chapter 261");
    }

    #[test]
    fn settings_frontlight_rows_render_when_enabled() {
        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::LandscapeButtonsBottom,
        ] {
            let base = UiShell {
                view: UiView::Settings,
                selection: 0,
                frontlight_available: false,
                ..rescan_shell(orientation, None)
            };
            let with_fl_off = UiShell {
                frontlight_available: true,
                frontlight_brightness: 0,
                frontlight_warmth: 0,
                ..base
            };
            let with_fl_sel9 = UiShell {
                selection: 9,
                frontlight_brightness: 50,
                frontlight_warmth: 75,
                ..with_fl_off
            };
            let with_img_display = UiShell {
                selection: 8,
                image_mode: UiImageMode::Display,
                ..base
            };
            let with_img_placeholder = UiShell {
                selection: 8,
                image_mode: UiImageMode::Placeholder,
                ..base
            };

            let mut fb_base = Framebuffer::new();
            fb_base.set_frame(frame_for(orientation));
            render_shell(&mut fb_base, &base);

            let mut fb_img_display = Framebuffer::new();
            fb_img_display.set_frame(frame_for(orientation));
            render_shell(&mut fb_img_display, &with_img_display);

            let mut fb_img = Framebuffer::new();
            fb_img.set_frame(frame_for(orientation));
            render_shell(&mut fb_img, &with_img_placeholder);
            assert_ne!(
                fb_img_display.bytes(),
                fb_img.bytes(),
                "changing image mode must update rendered settings in {orientation:?}"
            );

            let mut fb_sel9 = Framebuffer::new();
            fb_sel9.set_frame(frame_for(orientation));
            render_shell(&mut fb_sel9, &with_fl_sel9);

            assert_ne!(
                fb_base.bytes(),
                fb_sel9.bytes(),
                "selecting frontlight rows must update rendered settings in {orientation:?}"
            );
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn render_shell_with_hit_map_matches_pixels_and_covers_all_views() {
        let pt = |x, y| app_core::touch::TouchPoint::new(x, y);
        let tap = |map: &HitMap, x, y| {
            map.route_gesture(app_core::touch::GestureEvent::Tap {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                start: pt(x, y),
                end: pt(x, y),
            })
        };
        let swipe = |map: &HitMap, direction| {
            map.route_gesture(app_core::touch::GestureEvent::Swipe {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                direction,
                start: pt(200, 200),
                end: pt(100, 200),
            })
        };

        let chapters = [
            UiTocItem {
                title: "Parent",
                level: 1,
                page: 1,
                has_subsections: true,
                expanded: true,
                is_subsection: false,
                chapter: 0,
            },
            UiTocItem {
                title: "Nested",
                level: 4,
                page: 2,
                has_subsections: true,
                expanded: true,
                is_subsection: true,
                chapter: 1,
            },
            UiTocItem {
                title: "Leaf",
                level: 1,
                page: 3,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 2,
            },
        ];

        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            let mut entries = [crate::UiLibraryRow {
                name: "Book A",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "a.epub",
                open: false,
            }; 3];
            entries[1].name = "Folder B";
            entries[1].is_folder = true;
            entries[2].name = "Book C";

            for view in [
                UiView::Home,
                UiView::Library,
                UiView::Chapters,
                UiView::Wireless,
                UiView::Settings,
            ] {
                let mut shell = rescan_shell(orientation, None);
                shell.view = view;
                shell.library_status = UiLibraryStatus::Ready;
                shell.library_entries = &entries;
                shell.library_total = 3;
                shell.chapters = &chapters;
                shell.chapters_total = 3;

                let mut fb_plain = Framebuffer::new();
                fb_plain.set_frame(frame_for(orientation));
                render_shell(&mut fb_plain, &shell);

                let mut fb_hit = Framebuffer::new();
                fb_hit.set_frame(frame_for(orientation));
                let mut map = HitMap::EMPTY;
                render_shell_with_hit_map(&mut fb_hit, &shell, &mut map);
                assert_eq!(fb_plain.bytes(), fb_hit.bytes(), "{view:?} {orientation:?}");
                assert!(!map.overflowed(), "{view:?} {orientation:?}");
            }
        }

        // Home preserves content thirds; Wireless omits inactive slots and horizontal swipes.
        let mut home_map = HitMap::EMPTY;
        let mut fb = Framebuffer::new();
        let mut home_shell = rescan_shell(UiOrientation::PortraitButtonsLeft, None);
        home_shell.view = UiView::Home;
        home_shell.library_move_pending = false;
        home_shell.library_rescanning = false;
        fb.set_frame(frame_for(UiOrientation::PortraitButtonsLeft));
        render_shell_with_hit_map(&mut fb, &home_shell, &mut home_map);
        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            home_shell.orientation = orientation;
            fb.set_frame(frame_for(orientation));
            render_shell_with_hit_map(&mut fb, &home_shell, &mut home_map);
            let (x0, x1) = content_x_span(ShellLayout::for_orientation(orientation));
            assert_eq!(
                tap(&home_map, x0 + 1, 200),
                Some(UiAction::LegacyButton(app_core::Button::Previous))
            );
            assert_eq!(
                tap(&home_map, x0 + (x1 - x0) / 2, 200),
                Some(UiAction::LegacyButton(app_core::Button::Confirm))
            );
            assert_eq!(
                tap(&home_map, x1 - 1, 200),
                Some(UiAction::LegacyButton(app_core::Button::Next))
            );
            assert_eq!(
                swipe(&home_map, app_core::touch::SwipeDirection::Left),
                Some(UiAction::LegacyButton(app_core::Button::Next))
            );
        }
        home_shell.orientation = UiOrientation::PortraitButtonsLeft;
        fb.set_frame(frame_for(home_shell.orientation));
        render_shell_with_hit_map(&mut fb, &home_shell, &mut home_map);
        assert_eq!(
            tap(&home_map, 200, (WIDTH - 24) as u16),
            Some(UiAction::LegacyButton(app_core::Button::Confirm))
        );

        let mut wifi_connecting = rescan_shell(UiOrientation::LandscapeButtonsBottom, None);
        wifi_connecting.view = UiView::Wireless;
        wifi_connecting.sync_status = UiSyncStatus::Connecting;
        let mut wifi_map = HitMap::EMPTY;
        fb.set_frame(frame_for(UiOrientation::LandscapeButtonsBottom));
        render_shell_with_hit_map(&mut fb, &wifi_connecting, &mut wifi_map);
        assert_eq!(wifi_map.len(), 1, "Connecting Wireless has only slot 0");
        assert_eq!(
            tap(&wifi_map, 80, (HEIGHT / 4) as u16),
            Some(UiAction::LegacyButton(app_core::Button::Back))
        );
        assert_eq!(tap(&wifi_map, 80, (HEIGHT * 2 / 4) as u16), None);
        assert_eq!(tap(&wifi_map, 400, 240), None);
        assert_eq!(
            swipe(&wifi_map, app_core::touch::SwipeDirection::Left),
            None
        );

        use app_core::touch::SwipeDirection;
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            fb.set_frame(frame_for(orientation));
            wifi_connecting.orientation = orientation;
            for status in [UiSyncStatus::Idle, UiSyncStatus::ForgetPending] {
                wifi_connecting.sync_status = status;
                render_shell_with_hit_map(&mut fb, &wifi_connecting, &mut wifi_map);
                for direction in [SwipeDirection::Up, SwipeDirection::Down] {
                    assert_eq!(
                        swipe(&wifi_map, direction),
                        Some(UiAction::LegacyButton(app_core::Button::Back))
                    );
                }
                for direction in [SwipeDirection::Left, SwipeDirection::Right] {
                    assert_eq!(swipe(&wifi_map, direction), None);
                }
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn hit_map_library_gutter_folder_sheet_and_modals() {
        let tap = |map: &HitMap, x, y| {
            map.route_gesture(app_core::touch::GestureEvent::Tap {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                start: app_core::touch::TouchPoint::new(x, y),
                end: app_core::touch::TouchPoint::new(x, y),
            })
        };
        let swipe = |map: &HitMap, direction| {
            map.route_gesture(app_core::touch::GestureEvent::Swipe {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                direction,
                start: app_core::touch::TouchPoint::new(300, 300),
                end: app_core::touch::TouchPoint::new(300, 200),
            })
        };

        let entries = [
            crate::UiLibraryRow {
                name: "First Book",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "a.epub",
                open: false,
            },
            crate::UiLibraryRow {
                name: "Folder",
                is_folder: true,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "folder",
                open: false,
            },
        ];

        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
        ] {
            let mut shell = rescan_shell(orientation, None);
            shell.view = UiView::Library;
            shell.library_status = UiLibraryStatus::Ready;
            shell.library_entries = &entries;
            shell.library_total = 2;
            shell.selection = 0;
            shell.library_move_pending = false;
            shell.library_rescanning = false;
            shell.frontlight_available = true;
            let layout = ShellLayout::for_orientation(orientation);
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            let mut map = HitMap::EMPTY;
            render_shell_with_hit_map(&mut fb, &shell, &mut map);

            if !layout.portrait && layout.mirrored {
                assert_eq!(
                    tap(&map, (layout.content_right + 15) as u16, 118),
                    Some(UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 0,
                        toggle_expand: true,
                    })
                );
                assert_eq!(
                    tap(&map, 75, 118),
                    Some(UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 0,
                        toggle_expand: false,
                    })
                );
            } else {
                assert_eq!(
                    tap(&map, (layout.content_x + 20) as u16, 118),
                    Some(UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 0,
                        toggle_expand: false,
                    })
                );
                assert_eq!(
                    tap(&map, (layout.content_x - 15) as u16, 118),
                    Some(UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 0,
                        toggle_expand: true,
                    })
                );
            }
            // Folder row never splits into a book-actions gutter.
            assert_eq!(
                tap(&map, (layout.content_x - 15) as u16, 118 + ROW_STEP as u16),
                Some(UiAction::ListRow {
                    view: app_core::AppView::Library,
                    row: 1,
                    toggle_expand: false,
                })
            );
            // Footer hint band triggers the actions sheet.
            assert_eq!(
                tap(
                    &map,
                    (layout.content_x + 20) as u16,
                    (layout.footer_y() - 20) as u16
                ),
                Some(UiAction::OpenLibraryActionsSheet)
            );
        }

        // Sheet modal swallows header/padding, hits actions, dismisses outside, leaves rail active.
        let mut sheet_shell = rescan_shell(UiOrientation::PortraitButtonsLeft, None);
        sheet_shell.view = UiView::Library;
        sheet_shell.library_status = UiLibraryStatus::Ready;
        sheet_shell.library_entries = &entries;
        sheet_shell.library_total = 2;
        sheet_shell.selection = 0;
        sheet_shell.library_move_pending = false;
        sheet_shell.library_rescanning = false;
        sheet_shell.library_menu = app_core::LibraryMenu::Sheet { row: 0 };
        let mut fb = Framebuffer::new();
        fb.set_frame(frame_for(UiOrientation::PortraitButtonsLeft));
        let mut map = HitMap::EMPTY;
        render_shell_with_hit_map(&mut fb, &sheet_shell, &mut map);
        assert_eq!(map.modal, TouchModal::LibrarySheet);
        let layout = ShellLayout::for_orientation(UiOrientation::PortraitButtonsLeft);
        let sheet_h = LIBRARY_SHEET_HEADER_H
            + LIBRARY_SHEET_ROW_H * app_core::LIBRARY_ACTIONS.len() as i16
            + LIBRARY_SHEET_PAD;
        let sheet_bottom = layout.footer_y() - 16;
        let sheet_top = sheet_bottom - sheet_h;
        let rows_top = sheet_top + LIBRARY_SHEET_HEADER_H;
        assert_eq!(tap(&map, 150, (sheet_top + 10) as u16), None);
        assert_eq!(
            tap(&map, 150, (rows_top + LIBRARY_SHEET_ROW_H / 2) as u16),
            Some(UiAction::LibrarySheetAction { row: 0 })
        );
        assert_eq!(
            tap(&map, 150, (rows_top + LIBRARY_SHEET_ROW_H + 10) as u16),
            Some(UiAction::LibrarySheetAction { row: 1 })
        );
        assert_eq!(
            tap(&map, 150, 120),
            Some(UiAction::DismissLibraryModal),
            "tapping rows behind the open sheet must dismiss the sheet instead of opening a book"
        );
        assert_eq!(
            swipe(&map, app_core::touch::SwipeDirection::Up),
            Some(UiAction::DismissLibraryModal)
        );
        // Empty/NotScanned Library exposes only Back and Back swipe; slots 1..=3 stay inactive.
        sheet_shell.library_menu = app_core::LibraryMenu::None;
        sheet_shell.library_status = UiLibraryStatus::Empty;
        sheet_shell.library_entries = &[];
        sheet_shell.library_total = 0;
        render_shell_with_hit_map(&mut fb, &sheet_shell, &mut map);
        assert_eq!(tap(&map, 150, 118), None);
        assert_eq!(swipe(&map, app_core::touch::SwipeDirection::Left), None);
        assert_eq!(
            swipe(&map, app_core::touch::SwipeDirection::Up),
            Some(UiAction::LegacyButton(app_core::Button::Back))
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn library_rail_and_swipe_match_content_availability_matrix() {
        let tap = |map: &HitMap, x, y| {
            map.route_gesture(app_core::touch::GestureEvent::Tap {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                start: app_core::touch::TouchPoint::new(x, y),
                end: app_core::touch::TouchPoint::new(x, y),
            })
        };
        let swipe = |map: &HitMap, direction| {
            map.route_gesture(app_core::touch::GestureEvent::Swipe {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                direction,
                start: app_core::touch::TouchPoint::new(300, 300),
                end: app_core::touch::TouchPoint::new(300, 200),
            })
        };
        let entries = [crate::UiLibraryRow {
            name: "First Book",
            is_folder: false,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "a.epub",
            open: false,
        }];
        let rail_point = |layout: ShellLayout, fb: &Framebuffer, slot: usize| -> (u16, u16) {
            if layout.portrait {
                let pos = if layout.pages_left {
                    match slot {
                        0 => 2,
                        1 => 3,
                        2 => 0,
                        _ => 1,
                    }
                } else {
                    slot
                };
                let fw = fb.frame_width() as u16;
                let x = match pos {
                    0 => rail_midpoint(160) / 2,
                    1 => (rail_midpoint(160) + rail_midpoint(240)) / 2,
                    2 => (rail_midpoint(240) + rail_midpoint(320)) / 2,
                    _ => (rail_midpoint(320) + fw) / 2,
                };
                (x, (layout.frame_height - 24) as u16)
            } else {
                let x = if layout.mirrored {
                    MIRRORED_RAIL_X + 20
                } else {
                    40
                };
                (x, layout.key_pos(slot) as u16)
            }
        };

        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            for pages_left in [false, true] {
                let mut fb = Framebuffer::new();
                fb.set_frame(frame_for(orientation));
                let mut map = HitMap::EMPTY;
                let mut base = rescan_shell(orientation, None);
                base.view = UiView::Library;
                base.front_pages_left = pages_left;
                base.library_move_pending = false;
                base.library_rescanning = false;
                let mut layout = ShellLayout::for_orientation(orientation);
                layout.pages_left = pages_left;

                let p0 = rail_point(layout, &fb, 0);
                let p1 = rail_point(layout, &fb, 1);
                let p2 = rail_point(layout, &fb, 2);
                let p3 = rail_point(layout, &fb, 3);

                // 1. Unavailable statuses & logically empty lists preserve Back + Back swipe only.
                for (status, total, list) in [
                    (UiLibraryStatus::NotScanned, 0, &[][..]),
                    (UiLibraryStatus::Scanning, 0, &[][..]),
                    (UiLibraryStatus::Error, 0, &[][..]),
                    (UiLibraryStatus::Empty, 0, &[][..]),
                    (UiLibraryStatus::Ready, 0, &[][..]),
                ] {
                    let shell = UiShell {
                        library_status: status,
                        library_total: total,
                        library_entries: list,
                        library_menu: app_core::LibraryMenu::None,
                        ..base
                    };
                    render_shell_with_hit_map(&mut fb, &shell, &mut map);
                    assert_eq!(
                        tap(&map, p0.0, p0.1),
                        Some(UiAction::LegacyButton(app_core::Button::Back))
                    );
                    assert_eq!(tap(&map, p1.0, p1.1), None);
                    assert_eq!(tap(&map, p2.0, p2.1), None);
                    assert_eq!(tap(&map, p3.0, p3.1), None);
                    assert_eq!(
                        swipe(&map, app_core::touch::SwipeDirection::Up),
                        Some(UiAction::LegacyButton(app_core::Button::Back))
                    );
                    assert_eq!(swipe(&map, app_core::touch::SwipeDirection::Left), None);

                    // Stale Sheet on unavailable/empty listing never draws/registers Select, Prev/Next,
                    // LibrarySheetAction targets, or outside-tap dismissal.
                    let stale_sheet = UiShell {
                        library_menu: app_core::LibraryMenu::Sheet { row: 0 },
                        ..shell
                    };
                    render_shell_with_hit_map(&mut fb, &stale_sheet, &mut map);
                    assert_eq!(map.modal, TouchModal::None);
                    assert_eq!(
                        tap(&map, p0.0, p0.1),
                        Some(UiAction::LegacyButton(app_core::Button::Back))
                    );
                    assert_eq!(tap(&map, p1.0, p1.1), None);
                    assert_eq!(tap(&map, p2.0, p2.1), None);
                    assert_eq!(tap(&map, p3.0, p3.1), None);
                    assert_eq!(tap(&map, 200, 200), None);
                    assert!(!map.targets().iter().any(|t| matches!(
                        t.tap,
                        Some(UiAction::LibrarySheetAction { .. } | UiAction::DismissLibraryModal)
                    )));
                    assert_eq!(
                        swipe(&map, app_core::touch::SwipeDirection::Up),
                        Some(UiAction::LegacyButton(app_core::Button::Back))
                    );
                    assert_eq!(swipe(&map, app_core::touch::SwipeDirection::Left), None);

                    // Verify rail slots 1..=3 remain visually blank (no Select/Previous/Next
                    // artwork or labels) when the stale sheet hides controls.
                    for slot in 1..=3 {
                        let mut slot_map = HitMap::EMPTY;
                        if layout.portrait {
                            push_portrait_rail_key(
                                &mut slot_map,
                                fb.frame_width() as u16,
                                layout.frame_height,
                                layout.pages_left,
                                slot,
                            );
                        } else {
                            push_landscape_rail_key(&mut slot_map, layout, slot);
                        }
                        let rect = slot_map.targets()[0].bounds;
                        let has_ink = (rect.y..rect.y + rect.h).any(|y| {
                            (rect.x..rect.x + rect.w).any(|x| !fb.pixel(x as usize, y as usize))
                        });
                        assert!(
                            !has_ink,
                            "stale sheet must leave inactive rail slot {slot} blank ({orientation:?} pages_left={pages_left})"
                        );
                    }
                }

                // 1b. Ready non-empty folder whose page read failed (`library_entries` empty) keeps
                // Previous/Next + LEGACY_NAV active for touch retry while disabling Open and stale Sheet.
                let failed_page_shell = UiShell {
                    library_status: UiLibraryStatus::Ready,
                    library_total: 1,
                    library_entries: &[][..],
                    library_menu: app_core::LibraryMenu::None,
                    ..base
                };
                render_shell_with_hit_map(&mut fb, &failed_page_shell, &mut map);
                assert_eq!(
                    tap(&map, p0.0, p0.1),
                    Some(UiAction::LegacyButton(app_core::Button::Back))
                );
                assert_eq!(tap(&map, p1.0, p1.1), None);
                assert_eq!(
                    tap(&map, p2.0, p2.1),
                    Some(UiAction::LegacyButton(app_core::Button::Previous))
                );
                assert_eq!(
                    tap(&map, p3.0, p3.1),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );
                assert_eq!(
                    swipe(&map, app_core::touch::SwipeDirection::Left),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );
                let failed_page_sheet = UiShell {
                    library_menu: app_core::LibraryMenu::Sheet { row: 0 },
                    ..failed_page_shell
                };
                render_shell_with_hit_map(&mut fb, &failed_page_sheet, &mut map);
                assert_eq!(map.modal, TouchModal::None);
                assert_eq!(tap(&map, p1.0, p1.1), None);
                assert_eq!(tap(&map, p2.0, p2.1), None);
                assert_eq!(tap(&map, p3.0, p3.1), None);
                assert!(!map.targets().iter().any(|t| matches!(
                    t.tap,
                    Some(UiAction::LibrarySheetAction { .. } | UiAction::DismissLibraryModal)
                )));

                let book_and_folder = [
                    entries[0],
                    crate::UiLibraryRow {
                        name: "Folder A",
                        is_folder: true,
                        series: "",
                        title_suffix: "",
                        title_len: 0,
                        volume: "",
                        file_name: "",
                        open: false,
                    },
                ];
                let hint_pt = (
                    (layout.content_x + 20) as u16,
                    (layout.footer_y() - 20) as u16,
                );
                let gutter_pt = (
                    if !layout.portrait && layout.mirrored {
                        (layout.content_right + 15) as u16
                    } else {
                        (layout.content_x - 15) as u16
                    },
                    FIRST_ROW_Y as u16,
                );

                // 2. Ready list with missing selected entry in nonempty window keeps Nav + row gutters,
                // but disables Open and omits the book-actions footer hint and target.
                let missing_selected = UiShell {
                    library_status: UiLibraryStatus::Ready,
                    library_entries: &entries,
                    library_window_start: 1,
                    library_total: 2,
                    selection: 0,
                    frontlight_available: true,
                    ..base
                };
                render_shell_with_hit_map(&mut fb, &missing_selected, &mut map);
                let mut fb_no_fl = Framebuffer::new();
                fb_no_fl.set_frame(frame_for(orientation));
                render_shell(
                    &mut fb_no_fl,
                    &UiShell {
                        frontlight_available: false,
                        ..missing_selected
                    },
                );
                assert_eq!(
                    fb.bytes(),
                    fb_no_fl.bytes(),
                    "off-window selection uses plain position footer without book-actions hint"
                );
                assert_eq!(
                    tap(&map, p0.0, p0.1),
                    Some(UiAction::LegacyButton(app_core::Button::Back))
                );
                assert_eq!(tap(&map, p1.0, p1.1), None);
                assert_eq!(
                    tap(&map, p2.0, p2.1),
                    Some(UiAction::LegacyButton(app_core::Button::Previous))
                );
                assert_eq!(
                    tap(&map, p3.0, p3.1),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );
                assert_eq!(tap(&map, hint_pt.0, hint_pt.1), None);
                assert_eq!(
                    tap(&map, gutter_pt.0, (FIRST_ROW_Y + ROW_STEP) as u16),
                    Some(UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 1,
                        toggle_expand: true,
                    })
                );
                assert_eq!(
                    swipe(&map, app_core::touch::SwipeDirection::Left),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );

                // 3. Ready + valid selected book restores full rail, footer hint + target, nav swipes, and sheet.
                let valid = UiShell {
                    library_status: UiLibraryStatus::Ready,
                    library_entries: &book_and_folder,
                    library_window_start: 0,
                    library_total: 2,
                    selection: 0,
                    frontlight_available: true,
                    ..base
                };
                render_shell_with_hit_map(&mut fb, &valid, &mut map);
                render_shell(
                    &mut fb_no_fl,
                    &UiShell {
                        frontlight_available: false,
                        ..valid
                    },
                );
                assert_ne!(
                    fb.bytes(),
                    fb_no_fl.bytes(),
                    "selected resident book draws touch-specific footer hint when frontlight_available"
                );
                assert_eq!(
                    tap(&map, p1.0, p1.1),
                    Some(UiAction::LegacyButton(app_core::Button::Confirm))
                );
                assert_eq!(
                    tap(&map, hint_pt.0, hint_pt.1),
                    Some(UiAction::OpenLibraryActionsSheet)
                );

                // Selecting a folder keeps Back, Open, and book-row gutters, but omits both the
                // book-actions footer hint and OpenLibraryActionsSheet target.
                let folder_selected = UiShell {
                    selection: 1,
                    frontlight_available: true,
                    ..valid
                };
                render_shell_with_hit_map(&mut fb, &folder_selected, &mut map);
                render_shell(
                    &mut fb_no_fl,
                    &UiShell {
                        frontlight_available: false,
                        ..folder_selected
                    },
                );
                assert_eq!(
                    fb.bytes(),
                    fb_no_fl.bytes(),
                    "folder selection uses plain position footer without book-actions hint"
                );
                assert_eq!(
                    tap(&map, p0.0, p0.1),
                    Some(UiAction::LegacyButton(app_core::Button::Back))
                );
                assert_eq!(
                    tap(&map, p1.0, p1.1),
                    Some(UiAction::LegacyButton(app_core::Button::Confirm))
                );
                assert_eq!(
                    tap(&map, gutter_pt.0, gutter_pt.1),
                    Some(UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 0,
                        toggle_expand: true,
                    })
                );
                assert_eq!(tap(&map, hint_pt.0, hint_pt.1), None);

                let visible_sheet = UiShell {
                    library_menu: app_core::LibraryMenu::Sheet { row: 0 },
                    ..valid
                };
                render_shell_with_hit_map(&mut fb, &visible_sheet, &mut map);
                assert_eq!(map.modal, TouchModal::LibrarySheet);
                for slot in 1..=3 {
                    let mut slot_map = HitMap::EMPTY;
                    if layout.portrait {
                        push_portrait_rail_key(
                            &mut slot_map,
                            fb.frame_width() as u16,
                            layout.frame_height,
                            layout.pages_left,
                            slot,
                        );
                    } else {
                        push_landscape_rail_key(&mut slot_map, layout, slot);
                    }
                    let rect = slot_map.targets()[0].bounds;
                    let has_ink = (rect.y..rect.y + rect.h).any(|y| {
                        (rect.x..rect.x + rect.w).any(|x| !fb.pixel(x as usize, y as usize))
                    });
                    assert!(
                        has_ink,
                        "visible sheet must draw rail slot {slot} ({orientation:?} pages_left={pages_left})"
                    );
                }
                assert_eq!(
                    tap(&map, p1.0, p1.1),
                    Some(UiAction::LegacyButton(app_core::Button::Confirm))
                );
                assert_eq!(
                    swipe(&map, app_core::touch::SwipeDirection::Up),
                    Some(UiAction::DismissLibraryModal)
                );
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn hit_map_chapters_settings_and_reading_sheet() {
        let tap = |map: &HitMap, x, y| {
            map.route_gesture(app_core::touch::GestureEvent::Tap {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                start: app_core::touch::TouchPoint::new(x, y),
                end: app_core::touch::TouchPoint::new(x, y),
            })
        };

        // 15 deep expandable chapter rows in Portrait must fit inside MAX_HIT_TARGETS without overflow.
        let deep_chapters = [UiTocItem {
            title: "Deep Parent",
            level: 5,
            page: 1,
            has_subsections: true,
            expanded: false,
            is_subsection: false,
            chapter: 0,
        }; 15];
        let mut indexed = deep_chapters;
        for (idx, item) in indexed.iter_mut().enumerate() {
            item.chapter = idx as u16;
        }
        let mut shell = rescan_shell(UiOrientation::PortraitButtonsLeft, None);
        shell.view = UiView::Chapters;
        shell.selection = 0;
        shell.library_move_pending = false;
        shell.library_rescanning = false;
        shell.chapters = &indexed;
        shell.chapters_total = 15;
        let mut fb = Framebuffer::new();
        fb.set_frame(frame_for(UiOrientation::PortraitButtonsLeft));
        let mut map = HitMap::EMPTY;
        render_shell_with_hit_map(&mut fb, &shell, &mut map);
        assert!(!map.overflowed());
        assert_eq!(
            tap(&map, 200, 118 + 7 * TOC_ROW_STEP as u16),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 7,
                toggle_expand: false,
            })
        );
        // Level 5 chevron center sits at 44 + 4*18 = 116 -> [56, 156) toggles, <56 & >=156 open.
        assert_eq!(
            tap(&map, 116, 118),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 0,
                toggle_expand: true,
            })
        );
        assert_eq!(
            tap(&map, 20, 118),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 0,
                toggle_expand: false,
            })
        );
        assert_eq!(
            tap(&map, 200, 118),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 0,
                toggle_expand: false,
            })
        );

        // Extreme nesting level in LandscapeButtonsTop must clip row hit boxes to `content_x_span`
        // rather than spilling into blank rail space.
        let mut extreme = [indexed[0], indexed[1]];
        extreme[1].level = 40;
        let mut ls_shell = shell;
        ls_shell.orientation = UiOrientation::LandscapeButtonsTop;
        ls_shell.chapters = &extreme;
        ls_shell.chapters_total = 2;
        fb.set_frame(frame_for(UiOrientation::LandscapeButtonsTop));
        render_shell_with_hit_map(&mut fb, &ls_shell, &mut map);
        let ls_layout = ShellLayout::for_orientation(UiOrientation::LandscapeButtonsTop);
        let (_, ls_x1) = content_x_span(ls_layout);
        let row1_y = (FIRST_ROW_Y + TOC_ROW_STEP) as u16;
        assert_eq!(
            tap(&map, ls_x1.saturating_sub(2), row1_y),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 1,
                toggle_expand: false,
            })
        );
        assert_eq!(tap(&map, ls_x1 + 10, row1_y), None);
        fb.set_frame(frame_for(UiOrientation::PortraitButtonsLeft));

        // Portrait Settings exposes 11 rows without frontlight and 13 with
        // frontlight. The last one is the Key sheet row.
        shell.view = UiView::Settings;
        shell.frontlight_available = false;
        render_shell_with_hit_map(&mut fb, &shell, &mut map);
        assert_eq!(
            tap(&map, 200, (118 + 10 * SETTINGS_ROW_STEP) as u16),
            Some(UiAction::ListRow {
                view: app_core::AppView::Settings,
                row: 10,
                toggle_expand: false,
            })
        );
        assert_eq!(tap(&map, 200, (118 + 11 * SETTINGS_ROW_STEP) as u16), None);
        shell.frontlight_available = true;
        render_shell_with_hit_map(&mut fb, &shell, &mut map);
        assert_eq!(
            tap(&map, 200, (118 + 12 * SETTINGS_ROW_STEP) as u16),
            Some(UiAction::ListRow {
                view: app_core::AppView::Settings,
                row: 12,
                toggle_expand: false,
            })
        );
        assert_eq!(tap(&map, 200, (118 + 13 * SETTINGS_ROW_STEP) as u16), None);

        // Landscape BezelKeys Settings uses LANDSCAPE_SETTINGS_ROW_STEP and keeps row 7 above the footer.
        let mut ls_settings = shell;
        ls_settings.orientation = UiOrientation::LandscapeButtonsBottom;
        ls_settings.frontlight_available = false;
        fb.set_frame(frame_for(UiOrientation::LandscapeButtonsBottom));
        render_shell_with_hit_map(&mut fb, &ls_settings, &mut map);
        assert_eq!(
            tap(
                &map,
                300,
                (FIRST_ROW_Y + 7 * LANDSCAPE_SETTINGS_ROW_STEP) as u16,
            ),
            Some(UiAction::ListRow {
                view: app_core::AppView::Settings,
                row: 7,
                toggle_expand: false,
            })
        );
        assert_eq!(tap(&map, 480, FOOTER_Y as u16), None);
        fb.set_frame(frame_for(UiOrientation::PortraitButtonsLeft));

        // Portrait reading sheet tracks `pages_left` front-pair swap and reading thirds above the band.
        render_reading_sheet_with_hit_map(
            &mut fb,
            UiOrientation::PortraitButtonsLeft,
            true,
            ReadingSheetStatus::default(),
            &mut map,
        );
        assert_eq!(map.modal, TouchModal::ReadingSheet);
        let sheet_y = (fb.frame_height() - 24) as u16;
        assert_eq!(
            tap(&map, rail_midpoint(120), sheet_y),
            Some(UiAction::LegacyButton(app_core::Button::Previous))
        );
        assert_eq!(
            tap(&map, rail_midpoint(280), sheet_y),
            Some(UiAction::LegacyButton(app_core::Button::Back))
        );
        assert_eq!(
            tap(&map, fb.frame_width() as u16 / 2, 100),
            Some(UiAction::LegacyButton(app_core::Button::Confirm))
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn chapters_hit_map_gates_open_on_selectable_chapter() {
        let tap = |map: &HitMap, x, y| {
            map.route_gesture(app_core::touch::GestureEvent::Tap {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                start: app_core::touch::TouchPoint::new(x, y),
                end: app_core::touch::TouchPoint::new(x, y),
            })
        };
        let swipe = |map: &HitMap, direction| {
            map.route_gesture(app_core::touch::GestureEvent::Swipe {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                direction,
                start: app_core::touch::TouchPoint::new(300, 300),
                end: app_core::touch::TouchPoint::new(300, 200),
            })
        };
        let rail_point = |layout: ShellLayout, fb: &Framebuffer, slot: usize| -> (u16, u16) {
            if layout.portrait {
                let pos = if layout.pages_left {
                    match slot {
                        0 => 2,
                        1 => 3,
                        2 => 0,
                        _ => 1,
                    }
                } else {
                    slot
                };
                let fw = fb.frame_width() as u16;
                let x = match pos {
                    0 => rail_midpoint(160) / 2,
                    1 => (rail_midpoint(160) + rail_midpoint(240)) / 2,
                    2 => (rail_midpoint(240) + rail_midpoint(320)) / 2,
                    _ => (rail_midpoint(320) + fw) / 2,
                };
                (x, (layout.frame_height - 24) as u16)
            } else {
                let x = if layout.mirrored {
                    MIRRORED_RAIL_X + 20
                } else {
                    40
                };
                (x, layout.key_pos(slot) as u16)
            }
        };

        let sample_chapters = [
            UiTocItem {
                title: "Chapter 1",
                level: 1,
                page: 1,
                has_subsections: true,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            },
            UiTocItem {
                title: "Section 1.1",
                level: 2,
                page: 3,
                has_subsections: false,
                expanded: false,
                is_subsection: true,
                chapter: 1,
            },
        ];
        let hidden_only = [sample_chapters[1]];

        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::PortraitButtonsRight,
        ] {
            for pages_left in [false, true] {
                let mut fb = Framebuffer::new();
                fb.set_frame(frame_for(orientation));
                let mut fb_plain = Framebuffer::new();
                fb_plain.set_frame(frame_for(orientation));
                let mut map = HitMap::EMPTY;

                let mut base = rescan_shell(orientation, None);
                base.view = UiView::Chapters;
                base.front_pages_left = pages_left;
                base.library_move_pending = false;
                base.library_rescanning = false;
                let mut layout = ShellLayout::for_orientation(orientation);
                layout.pages_left = pages_left;

                let p0 = rail_point(layout, &fb, 0);
                let p1 = rail_point(layout, &fb, 1);
                let p2 = rail_point(layout, &fb, 2);
                let p3 = rail_point(layout, &fb, 3);

                // 1. Empty TOC, selection past total, and zero visible chapters keep only Close + Back swipe.
                for (chapters, total, selection) in [
                    (&[][..], 0u16, 0u16),
                    (&sample_chapters[..], 2u16, 5u16),
                    (&hidden_only[..], 1u16, 0u16),
                ] {
                    let shell = UiShell {
                        chapters,
                        chapters_total: total,
                        selection,
                        ..base
                    };
                    render_shell(&mut fb_plain, &shell);
                    render_shell_with_hit_map(&mut fb, &shell, &mut map);
                    assert_eq!(fb.bytes(), fb_plain.bytes());
                    assert_eq!(
                        tap(&map, p0.0, p0.1),
                        Some(UiAction::LegacyButton(app_core::Button::Back))
                    );
                    assert_eq!(tap(&map, p1.0, p1.1), None);
                    assert_eq!(tap(&map, p2.0, p2.1), None);
                    assert_eq!(tap(&map, p3.0, p3.1), None);
                    assert_eq!(
                        swipe(&map, app_core::touch::SwipeDirection::Up),
                        Some(UiAction::LegacyButton(app_core::Button::Back))
                    );
                    assert_eq!(swipe(&map, app_core::touch::SwipeDirection::Left), None);
                }

                // 2. Selection pointing at a hidden collapsed subsection keeps Nav/Close, disables Open.
                let hidden_selection = UiShell {
                    chapters: &sample_chapters,
                    chapters_total: 2,
                    selection: 1,
                    chapters_expanded: None,
                    ..base
                };
                render_shell(&mut fb_plain, &hidden_selection);
                render_shell_with_hit_map(&mut fb, &hidden_selection, &mut map);
                assert_eq!(fb.bytes(), fb_plain.bytes());
                assert_eq!(
                    tap(&map, p0.0, p0.1),
                    Some(UiAction::LegacyButton(app_core::Button::Back))
                );
                assert_eq!(tap(&map, p1.0, p1.1), None);
                assert_eq!(
                    tap(&map, p2.0, p2.1),
                    Some(UiAction::LegacyButton(app_core::Button::Previous))
                );
                assert_eq!(
                    tap(&map, p3.0, p3.1),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );
                assert_eq!(
                    swipe(&map, app_core::touch::SwipeDirection::Left),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );

                // 3. Visible selectable chapter registers all four rail keys including Open.
                let valid = UiShell {
                    chapters: &sample_chapters,
                    chapters_total: 2,
                    selection: 0,
                    ..base
                };
                render_shell(&mut fb_plain, &valid);
                render_shell_with_hit_map(&mut fb, &valid, &mut map);
                assert_eq!(fb.bytes(), fb_plain.bytes());
                assert_eq!(
                    tap(&map, p0.0, p0.1),
                    Some(UiAction::LegacyButton(app_core::Button::Back))
                );
                assert_eq!(
                    tap(&map, p1.0, p1.1),
                    Some(UiAction::LegacyButton(app_core::Button::Confirm))
                );
                assert_eq!(
                    tap(&map, p2.0, p2.1),
                    Some(UiAction::LegacyButton(app_core::Button::Previous))
                );
                assert_eq!(
                    tap(&map, p3.0, p3.1),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );
                assert_eq!(
                    swipe(&map, app_core::touch::SwipeDirection::Left),
                    Some(UiAction::LegacyButton(app_core::Button::Next))
                );
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn fallback_chapter_row_derives_subsection_chevron_target_from_bitset() {
        let orientation = UiOrientation::PortraitButtonsLeft;
        let layout = ShellLayout::for_orientation(orientation);
        let mut chapter_subsections = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
        for c in 1..240 {
            chapter_subsections[c / 8] |= 1 << (c % 8);
        }
        let mut chapters = [UiTocItem {
            title: "Parent Chapter",
            level: 1,
            page: 100,
            has_subsections: false,
            expanded: false,
            is_subsection: false,
            chapter: 0,
        }; 82];
        for (i, item) in chapters.iter_mut().enumerate() {
            item.chapter = (240 + i) as u16;
            item.page = (240 + i) as u32;
        }
        let shell = UiShell {
            view: UiView::Chapters,
            selection: 240,
            chapters: &chapters,
            chapters_window_start: 240,
            chapters_total: 322,
            chapters_expanded: None,
            chapter_subsections: &chapter_subsections,
            ..rescan_shell(orientation, None)
        };

        let mut fb = Framebuffer::new();
        fb.set_frame(frame_for(orientation));
        let mut map = HitMap::EMPTY;
        render_shell_with_hit_map(&mut fb, &shell, &mut map);

        let tap = |x, y| {
            map.route_gesture(app_core::touch::GestureEvent::Tap {
                contact: app_core::touch::ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                start: app_core::touch::TouchPoint::new(x, y),
                end: app_core::touch::TouchPoint::new(x, y),
            })
        };
        assert_eq!(
            tap(layout.content_x as u16, FIRST_ROW_Y as u16),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 0,
                toggle_expand: true,
            })
        );
        assert_eq!(
            tap(layout.content_right as u16 - 20, FIRST_ROW_Y as u16),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 0,
                toggle_expand: false,
            })
        );
        assert_eq!(
            tap(layout.content_x as u16, (FIRST_ROW_Y + TOC_ROW_STEP) as u16),
            Some(UiAction::ListRow {
                view: app_core::AppView::Chapters,
                row: 1,
                toggle_expand: false,
            })
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_list_viewports_window_and_hit_targets_match_capacities() {
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        let sample_chapters = [UiTocItem {
            title: "Chapter",
            level: 1,
            page: 1,
            has_subsections: false,
            expanded: false,
            is_subsection: false,
            chapter: 0,
        }; 15];
        let mut numbered_chapters = sample_chapters;
        for (i, item) in numbered_chapters.iter_mut().enumerate() {
            item.chapter = i as u16;
            item.page = i as u32 + 1;
        }
        let lib_entries = [crate::UiLibraryRow {
            name: "Book",
            is_folder: false,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "",
            open: false,
        }; 15];

        // Landscape Library shows 6 rows/page at viewport start 6 (6 rows total on page 2).
        let lib_shell = UiShell {
            view: UiView::Library,
            input_model: crate::UiInputModel::TouchFirst,
            touch_viewport_start: 6,
            library_entries: &lib_entries[6..],
            library_window_start: 6,
            library_total: 15,
            library_move_pending: false,
            library_rescanning: false,
            library_menu: app_core::LibraryMenu::None,
            ..rescan_shell(UiOrientation::LandscapeButtonsBottom, None)
        };
        render_shell_with_hit_map(&mut fb, &lib_shell, &mut map);
        let lib_rows: Vec<u8> = map
            .targets()
            .iter()
            .filter_map(|t| match t.tap {
                Some(UiAction::ListRow {
                    view: app_core::AppView::Library,
                    row,
                    toggle_expand: false,
                }) => Some(row),
                _ => None,
            })
            .collect();
        assert_eq!(lib_rows, vec![0, 1, 2, 3, 4, 5]);

        // Deliver the rendered first-row tap action to ReaderState with inherited
        // selection = 2 and verify TouchFirst resolves against touch_viewport_start = 6.
        let first_action = map
            .targets()
            .iter()
            .find_map(|t| match t.tap {
                Some(
                    action @ UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 0,
                        toggle_expand: false,
                    },
                ) => Some(action),
                _ => None,
            })
            .expect("first Library row target");
        let mut lib_state = app_core::ReaderState::boot();
        lib_state.input_model = app_core::UiInputModel::TouchFirst;
        lib_state.orientation = app_core::DisplayOrientation::LandscapeButtonsBottom;
        lib_state.view = app_core::AppView::Library;
        lib_state.library_count = 15;
        lib_state.library_books = 15;
        lib_state.selection = 2;
        lib_state.touch_viewport_start = 6;
        let chosen = lib_state.apply_input(
            app_core::ReducerContext::new(1, 3),
            app_core::InputEvent::Touch {
                action: first_action,
                frame_epoch: 1,
            },
        );
        assert_eq!(chosen.selection, 6);
        let previous = map
            .targets()
            .iter()
            .find_map(|target| {
                target
                    .tap
                    .filter(|action| *action == UiAction::ListPagePrev)
            })
            .expect("touch Library previous-page rail");
        let paged = lib_state.apply_input(
            app_core::ReducerContext::new(1, 3),
            app_core::InputEvent::Touch {
                action: previous,
                frame_epoch: 1,
            },
        );
        assert_eq!(paged.touch_viewport_start, 0);

        // With 15 resident entries (window_start = 0) and TouchFirst viewport at 10,
        // rows 10..14 are rendered regardless of stale selection = 2.
        let lib_offscreen = UiShell {
            view: UiView::Library,
            input_model: crate::UiInputModel::TouchFirst,
            touch_viewport_start: 10,
            selection: 2,
            library_entries: &lib_entries,
            library_window_start: 0,
            library_total: 15,
            library_move_pending: false,
            library_rescanning: false,
            library_menu: app_core::LibraryMenu::None,
            ..rescan_shell(UiOrientation::LandscapeButtonsBottom, None)
        };
        render_shell_with_hit_map(&mut fb, &lib_offscreen, &mut map);
        assert!(
            !map.targets()
                .iter()
                .any(|t| matches!(t.tap, Some(UiAction::LegacyButton(_)))),
            "TouchFirst Library must not emit LegacyButton targets"
        );
        assert!(
            map.targets().iter().any(|t| {
                t.tap
                    == Some(UiAction::ListRow {
                        view: app_core::AppView::Library,
                        row: 0,
                        toggle_expand: false,
                    })
            }),
            "Row 0 target must be present in TouchFirst Library"
        );

        // Landscape Chapters shows 6 rows/page starting at viewport start 6.
        let toc_shell = UiShell {
            view: UiView::Chapters,
            input_model: crate::UiInputModel::TouchFirst,
            touch_viewport_start: 6,
            chapters: &numbered_chapters[6..],
            chapters_window_start: 6,
            chapters_total: 15,
            chapters_expanded: None,
            chapter_subsections: &[],
            library_move_pending: false,
            library_rescanning: false,
            ..rescan_shell(UiOrientation::LandscapeButtonsBottom, None)
        };
        fb.set_frame(display::fb::FbFrame::Landscape);
        render_shell_with_hit_map(&mut fb, &toc_shell, &mut map);
        let toc_rows: Vec<u8> = map
            .targets()
            .iter()
            .filter_map(|t| match t.tap {
                Some(UiAction::ListRow {
                    view: app_core::AppView::Chapters,
                    row,
                    ..
                }) => Some(row),
                _ => None,
            })
            .collect();
        assert_eq!(toc_rows, vec![0, 1, 2, 3, 4, 5]);

        // Deep portrait Chapters with collapsed earlier subsection (5) + expanded chapter 128
        // at touch_viewport_start = 132 aligns rendered row 1 with physical chapter 134.
        let mut deep_subs = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
        deep_subs[0] |= 1 << 5;
        deep_subs[129 / 8] |= 1 << (129 % 8);
        deep_subs[130 / 8] |= 1 << (130 % 8);
        deep_subs[131 / 8] |= 1 << (131 % 8);
        let mut deep_items = [UiTocItem {
            title: "",
            level: 1,
            page: 1,
            has_subsections: false,
            expanded: false,
            is_subsection: false,
            chapter: 0,
        }; 12];
        for (idx, item) in deep_items.iter_mut().enumerate() {
            let phys = 127 + idx;
            item.chapter = phys as u16;
            item.level = if (129..=131).contains(&phys) { 2 } else { 1 };
            item.is_subsection = (129..=131).contains(&phys);
            item.has_subsections = phys == 128;
            item.expanded = phys == 128;
            item.page = phys as u32;
        }
        let deep_toc_shell = UiShell {
            view: UiView::Chapters,
            input_model: crate::UiInputModel::TouchFirst,
            touch_viewport_start: 132,
            selection: 134,
            chapters: &deep_items,
            chapters_window_start: 127,
            chapters_total: 150,
            chapters_expanded: Some(128),
            chapter_subsections: &deep_subs,
            library_move_pending: false,
            library_rescanning: false,
            ..rescan_shell(UiOrientation::PortraitButtonsLeft, None)
        };
        fb.set_frame(display::fb::FbFrame::Portrait);
        render_shell_with_hit_map(&mut fb, &deep_toc_shell, &mut map);
        assert!(
            !map.targets()
                .iter()
                .any(|t| matches!(t.tap, Some(UiAction::LegacyButton(_)))),
            "TouchFirst Contents must not emit LegacyButton targets"
        );
        let row1_action = map
            .targets()
            .iter()
            .find_map(|t| match t.tap {
                Some(
                    action @ UiAction::ListRow {
                        view: app_core::AppView::Chapters,
                        row: 1,
                        toggle_expand: false,
                    },
                ) => Some(action),
                _ => None,
            })
            .expect("deep chapter row 1 target");
        let mut toc_state = app_core::ReaderState::boot();
        toc_state.input_model = app_core::UiInputModel::TouchFirst;
        toc_state.view = app_core::AppView::Chapters;
        toc_state.book_id = app_core::FIRST_SD_BOOK_ID;
        toc_state.active_book_epoch = Some(toc_state.catalog_epoch);
        toc_state.sd_chapter_count = 150;
        toc_state.sd_chapter_subsections = deep_subs;
        toc_state.chapters_expanded = Some(128);
        toc_state.selection = 134;
        toc_state.touch_viewport_start = 132;
        let jumped = toc_state.apply_input(
            app_core::ReducerContext::new(1, 3),
            app_core::InputEvent::Touch {
                action: row1_action,
                frame_epoch: 1,
            },
        );
        assert_eq!(jumped.chapter, 134);

        // Landscape Settings page 2 shows five semantic controls, skipping Front buttons.
        let settings_shell = UiShell {
            view: UiView::Settings,
            input_model: crate::UiInputModel::TouchFirst,
            touch_viewport_start: 5,
            frontlight_available: true,
            library_move_pending: false,
            library_rescanning: false,
            ..rescan_shell(UiOrientation::LandscapeButtonsBottom, None)
        };
        fb.set_frame(display::fb::FbFrame::Landscape);
        render_shell_with_hit_map(&mut fb, &settings_shell, &mut map);
        let mut settings_keys: Vec<app_core::SettingKey> = map
            .targets()
            .iter()
            .filter_map(|t| match t.tap {
                Some(UiAction::SetSetting { key, .. }) => Some(key),
                Some(UiAction::StepFrontlight { warmth: false, .. }) => {
                    Some(app_core::SettingKey::FrontlightBrightness)
                }
                Some(UiAction::StepFrontlight { warmth: true, .. }) => {
                    Some(app_core::SettingKey::FrontlightWarmth)
                }
                _ => None,
            })
            .collect();
        settings_keys.dedup();
        let previous = map
            .targets()
            .iter()
            .find_map(|target| {
                target
                    .tap
                    .filter(|action| *action == UiAction::ListPagePrev)
            })
            .expect("touch Settings previous-page footer");
        let mut state = app_core::ReaderState::boot();
        state.input_model = app_core::UiInputModel::TouchFirst;
        state.orientation = app_core::DisplayOrientation::LandscapeButtonsBottom;
        state.view = app_core::AppView::Settings;
        state.frontlight_available = true;
        state.touch_viewport_start = 5;
        let paged = state.apply_input(
            app_core::ReducerContext::new(1, 3),
            app_core::InputEvent::Touch {
                action: previous,
                frame_epoch: 1,
            },
        );
        assert_eq!(paged.touch_viewport_start, 0);
        assert_eq!(
            settings_keys,
            vec![
                app_core::SettingKey::RefreshPolicy,
                app_core::SettingKey::Orientation,
                app_core::SettingKey::ImageMode,
                app_core::SettingKey::FrontlightBrightness,
                app_core::SettingKey::FrontlightWarmth,
            ]
        );
        assert!(
            !map.targets()
                .iter()
                .any(|t| matches!(t.tap, Some(UiAction::LegacyButton(_)))),
            "TouchFirst Settings must not emit LegacyButton targets"
        );

        // Portrait Settings fits all 10 semantic controls (9 without Frontlight, plus
        // FrontButtons when Frontlight is off, or 10 with Frontlight on).
        let portrait_settings = UiShell {
            view: UiView::Settings,
            input_model: crate::UiInputModel::TouchFirst,
            touch_viewport_start: 0,
            frontlight_available: true,
            library_move_pending: false,
            library_rescanning: false,
            ..rescan_shell(UiOrientation::PortraitButtonsLeft, None)
        };
        fb.set_frame(display::fb::FbFrame::Portrait);
        render_shell_with_hit_map(&mut fb, &portrait_settings, &mut map);
        let mut portrait_keys: Vec<app_core::SettingKey> = map
            .targets()
            .iter()
            .filter_map(|t| match t.tap {
                Some(UiAction::SetSetting { key, .. }) => Some(key),
                Some(UiAction::StepFrontlight { warmth: false, .. }) => {
                    Some(app_core::SettingKey::FrontlightBrightness)
                }
                Some(UiAction::StepFrontlight { warmth: true, .. }) => {
                    Some(app_core::SettingKey::FrontlightWarmth)
                }
                _ => None,
            })
            .collect();
        portrait_keys.dedup();
        assert_eq!(portrait_keys.len(), 10);
        assert!(!map
            .targets()
            .iter()
            .any(|t| matches!(t.tap, Some(UiAction::ListPagePrev | UiAction::ListPageNext))));
    }

    fn has_black_pixel_in_rect(fb: &Framebuffer, x0: i16, y0: i16, x1: i16, y1: i16) -> bool {
        (y0.max(0)..y1.max(0))
            .any(|y| (x0.max(0)..x1.max(0)).any(|x| !fb.pixel(x as usize, y as usize)))
    }

    #[test]
    fn library_sheet_hides_background_arrow_selects_details_and_restores_list_arrow() {
        let entries = [
            crate::UiLibraryRow {
                name: "Book One",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
            crate::UiLibraryRow {
                name: "Selected Book",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
            crate::UiLibraryRow {
                name: "Book Three",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
            crate::UiLibraryRow {
                name: "Book Four",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
            crate::UiLibraryRow {
                name: "Book Five",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
            crate::UiLibraryRow {
                name: "Book Six",
                is_folder: false,
                series: "",
                title_suffix: "",
                title_len: 0,
                volume: "",
                file_name: "",
                open: false,
            },
        ];

        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            let layout = ShellLayout::for_orientation(orientation);
            let row1_y = FIRST_ROW_Y + ROW_STEP;
            let arrow_x = layout.selection_x();
            let base = UiShell {
                view: UiView::Library,
                library_status: UiLibraryStatus::Ready,
                library_entries: &entries,
                library_total: entries.len() as u16,
                selection: 1,
                library_move_pending: false,
                library_rescanning: false,
                library_menu: app_core::LibraryMenu::None,
                ..rescan_shell(orientation, None)
            };

            let mut fb_none = Framebuffer::new();
            fb_none.set_frame(frame_for(orientation));
            render_shell(&mut fb_none, &base);
            assert!(
                has_black_pixel_in_rect(&fb_none, arrow_x, row1_y - 20, arrow_x + 20, row1_y + 4),
                "{orientation:?}: resting Library must draw the selection arrow on row 1"
            );

            let with_sheet = UiShell {
                library_menu: app_core::LibraryMenu::Sheet {
                    row: app_core::BEZEL_LIBRARY_SHEET_DEFAULT_ROW,
                },
                ..base
            };
            let mut fb_sheet = Framebuffer::new();
            fb_sheet.set_frame(frame_for(orientation));
            render_shell(&mut fb_sheet, &with_sheet);
            assert!(
                !has_black_pixel_in_rect(&fb_sheet, arrow_x, row1_y - 20, arrow_x + 20, row1_y + 4),
                "{orientation:?}: open sheet must hide the background Library selection arrow"
            );

            // Only sheet row 1 (Book details) carries the cursor; row 0 (Clear cache) is blank.
            let sheet_h = LIBRARY_SHEET_HEADER_H
                + LIBRARY_SHEET_ROW_H * app_core::LIBRARY_ACTIONS.len() as i16
                + LIBRARY_SHEET_PAD;
            let sheet_bottom = layout.footer_y() - 16;
            let sheet_top = sheet_bottom - sheet_h;
            let sheet_text_x = (layout.content_x - 8) + 24;
            let row0_y = sheet_top + LIBRARY_SHEET_HEADER_H + 32;
            let row1_sheet_y = row0_y + LIBRARY_SHEET_ROW_H;
            assert!(
                !has_black_pixel_in_rect(
                    &fb_sheet,
                    sheet_text_x,
                    row0_y - 18,
                    sheet_text_x + 24,
                    row0_y + 4
                ),
                "{orientation:?}: Clear cache row must not show the cursor on open"
            );
            assert!(
                has_black_pixel_in_rect(
                    &fb_sheet,
                    sheet_text_x,
                    row1_sheet_y - 18,
                    sheet_text_x + 24,
                    row1_sheet_y + 4
                ),
                "{orientation:?}: Book details row must show the sheet cursor on open"
            );
            assert!(
                has_black_pixel_in_rect(
                    &fb_sheet,
                    sheet_text_x,
                    sheet_top + 10,
                    layout.content_right,
                    sheet_top + LIBRARY_SHEET_HEADER_H - 6
                ),
                "{orientation:?}: sheet heading must draw the selected book name"
            );

            let mut fb_restored = Framebuffer::new();
            fb_restored.set_frame(frame_for(orientation));
            render_shell(&mut fb_restored, &base);
            assert_eq!(
                fb_restored.bytes(),
                fb_none.bytes(),
                "{orientation:?}: dismissing the sheet must restore the original list selection frame"
            );
        }
    }

    #[test]
    fn library_sheet_heading_draws_joined_title_and_ellipsis() {
        // Wide glyphs force an overflow even in landscape. The short split
        // title exercises suffix reconstruction without any display truncation.
        let long_title = "W".repeat(64);
        let split_title = "The Typographical Journey";
        let cases = [
            (
                crate::UiLibraryRow {
                    name: &long_title,
                    is_folder: false,
                    series: "",
                    title_suffix: "",
                    title_len: 64,
                    volume: "",
                    file_name: "",
                    open: false,
                },
                long_title.as_str(),
                true,
            ),
            (
                crate::UiLibraryRow {
                    name: "The Typographical",
                    is_folder: false,
                    series: "",
                    title_suffix: "cal Journey",
                    title_len: split_title.len() as u8,
                    volume: "",
                    file_name: "",
                    open: false,
                },
                split_title,
                false,
            ),
        ];
        let font = literata_small(FontStyle::Italic);
        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            let layout = ShellLayout::for_orientation(orientation);
            let sheet_h = LIBRARY_SHEET_HEADER_H
                + LIBRARY_SHEET_ROW_H * app_core::LIBRARY_ACTIONS.len() as i16
                + LIBRARY_SHEET_PAD;
            let top = layout.footer_y() - 16 - sheet_h;
            let x0 = layout.content_x - 8;
            let x1 = layout.content_right + 8;
            let max_w = (x1 - x0 - 48) as u16;
            let divider_y = top + LIBRARY_SHEET_HEADER_H - 1;

            for (entry, title, should_cut) in &cases {
                let shell = UiShell {
                    view: UiView::Library,
                    library_status: UiLibraryStatus::Ready,
                    library_entries: core::slice::from_ref(entry),
                    library_total: 1,
                    selection: 0,
                    library_move_pending: false,
                    library_rescanning: false,
                    library_menu: app_core::LibraryMenu::Sheet {
                        row: app_core::BEZEL_LIBRARY_SHEET_DEFAULT_ROW,
                    },
                    ..rescan_shell(orientation, None)
                };
                let mut actual = Framebuffer::new();
                actual.set_frame(frame_for(orientation));
                render_shell(&mut actual, &shell);

                // Build the expected heading from the known complete title,
                // not joined_title or render_library_sheet. Draw the omission
                // glyph explicitly so a silent glyph cut cannot pass.
                let (shown, cut) = end_truncated(font, title, max_w);
                assert_eq!(
                    cut, *should_cut,
                    "{orientation:?}: fixture must exercise its intended path"
                );
                let mut expected = Framebuffer::new();
                expected.set_frame(frame_for(orientation));
                expected.clear(true);
                let end = draw_text(&mut expected, font, shown, x0 + 24, top + 29, false);
                if *should_cut {
                    draw_text(&mut expected, font, OMISSION, end, top + 29, false);
                }

                // Compare just the heading interior: no sheet borders,
                // divider, underlying list, or action cursor.
                for y in top + 2..divider_y {
                    for x in x0 + 2..x1 - 2 {
                        assert_eq!(
                            actual.pixel(x as usize, y as usize),
                            expected.pixel(x as usize, y as usize),
                            "{orientation:?}: heading for {title:?} differs at ({x}, {y})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn library_sheet_header_spacing_and_long_title_truncation() {
        let entries = [crate::UiLibraryRow {
            name: "The Extraordinary Typographical Journey of Pergamon, Geography, and",
            is_folder: false,
            series: "",
            title_suffix: "and Mythmaking",
            title_len: 80,
            volume: "",
            file_name: "",
            open: false,
        }];

        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            let layout = ShellLayout::for_orientation(orientation);
            let shell = UiShell {
                view: UiView::Library,
                library_status: UiLibraryStatus::Ready,
                library_entries: &entries,
                library_total: 1,
                selection: 0,
                library_move_pending: false,
                library_rescanning: false,
                library_menu: app_core::LibraryMenu::Sheet {
                    row: app_core::BEZEL_LIBRARY_SHEET_DEFAULT_ROW,
                },
                ..rescan_shell(orientation, None)
            };
            let mut fb = Framebuffer::new();
            fb.set_frame(frame_for(orientation));
            render_shell(&mut fb, &shell);

            let sheet_h = LIBRARY_SHEET_HEADER_H
                + LIBRARY_SHEET_ROW_H * app_core::LIBRARY_ACTIONS.len() as i16
                + LIBRARY_SHEET_PAD;
            let sheet_bottom = layout.footer_y() - 16;
            let top = sheet_bottom - sheet_h;
            let x0 = layout.content_x - 8;
            let x1 = layout.content_right + 8;
            let text_x = x0 + 24;
            let text_end = x1 - 24;
            let divider_y = top + LIBRARY_SHEET_HEADER_H - 1;

            // Title ink stays within [top + 12, divider_y - 10] (room above and below descenders),
            // and leaves a clean right margin before the border.
            assert!(
                has_black_pixel_in_rect(&fb, text_x, top + 12, text_end, divider_y - 9),
                "{orientation:?}: long title should render inside the header area"
            );
            assert!(
                !has_black_pixel_in_rect(&fb, x0 + 2, top + 2, x1 - 2, top + 12),
                "{orientation:?}: header needs clear breathing room below top border"
            );
            assert!(
                !has_black_pixel_in_rect(&fb, x0 + 2, divider_y - 9, x1 - 2, divider_y),
                "{orientation:?}: header needs clear breathing room above divider (even with descenders)"
            );
            assert!(
                has_black_pixel_in_rect(&fb, x0 + 12, divider_y, x1 - 12, divider_y + 1),
                "{orientation:?}: header divider line should render at expected y"
            );
            assert!(
                !has_black_pixel_in_rect(&fb, x0 + 2, divider_y + 1, x1 - 2, divider_y + 12),
                "{orientation:?}: action rows need clear breathing room below divider"
            );
            assert!(
                !has_black_pixel_in_rect(&fb, text_end, top + 2, x1 - 2, divider_y),
                "{orientation:?}: truncated long title must preserve right inner margin"
            );
        }
    }

    #[test]
    fn bezel_contents_last_row_expansion_reveals_children_and_contextual_side_hint() {
        let mut portrait_subs = [0u8; 8];
        for idx in 15..=17 {
            portrait_subs[idx / 8] |= 1 << (idx % 8);
        }
        let mut landscape_subs = [0u8; 8];
        for idx in 9..=10 {
            landscape_subs[idx / 8] |= 1 << (idx % 8);
        }
        let mut many_subs = [0u8; 8];
        for idx in 15..=30 {
            many_subs[idx / 8] |= 1 << (idx % 8);
        }

        let make_chapters = |sub_bits: &[u8; 8], total: usize| -> Vec<UiTocItem<'static>> {
            (0..total)
                .map(|c| {
                    let is_sub = (sub_bits[c / 8] & (1 << (c % 8))) != 0;
                    let has_subs = !is_sub
                        && c + 1 < total
                        && (sub_bits[(c + 1) / 8] & (1 << ((c + 1) % 8))) != 0;
                    UiTocItem {
                        title: "",
                        level: if is_sub { 2 } else { 1 },
                        page: (c + 1) as u32,
                        has_subsections: has_subs,
                        expanded: false,
                        is_subsection: is_sub,
                        chapter: c as u16,
                    }
                })
                .collect()
        };

        let portrait_items = make_chapters(&portrait_subs, 25);
        let landscape_items = make_chapters(&landscape_subs, 20);
        let many_items = make_chapters(&many_subs, 35);

        let mut fb_collapsed = Framebuffer::new();
        let mut fb_expanded = Framebuffer::new();
        let mut fb_child = Framebuffer::new();
        let mut fb_plain = Framebuffer::new();

        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            let layout = ShellLayout::for_orientation(orientation);
            let frame = match orientation {
                UiOrientation::PortraitButtonsLeft => FbFrame::Portrait,
                UiOrientation::LandscapeButtonsBottom => FbFrame::Landscape,
                UiOrientation::LandscapeButtonsTop => FbFrame::LandscapeFlipped,
                UiOrientation::PortraitButtonsRight => FbFrame::Portrait,
            };
            for fb in [
                &mut fb_collapsed,
                &mut fb_expanded,
                &mut fb_child,
                &mut fb_plain,
            ] {
                fb.set_frame(frame);
            }

            let (items, sub_bits, last_parent) = if layout.portrait {
                (&portrait_items, &portrait_subs, 14u16)
            } else {
                (&landscape_items, &landscape_subs, 8u16)
            };

            // 1. Collapsed parent on last visible row shows "page-back expands sections".
            let collapsed_shell = UiShell {
                view: UiView::Chapters,
                battery_percent: 100,
                selection: last_parent,
                chapters: items,
                chapters_total: items.len() as u16,
                chapters_expanded: None,
                chapter_subsections: sub_bits,
                ..rescan_shell(orientation, None)
            };
            render_shell(&mut fb_collapsed, &collapsed_shell);

            // 2. Expanding that last-row parent reveals both parent and children on screen,
            // and switches the hint to "page-back collapses sections".
            let expanded_shell = UiShell {
                chapters_expanded: Some(last_parent),
                ..collapsed_shell
            };
            render_shell(&mut fb_expanded, &expanded_shell);

            let last_row_idx = toc_visible_rows(layout.portrait) - 1;
            let last_row_y = FIRST_ROW_Y + (last_row_idx as i16) * TOC_ROW_STEP;
            let bottom_row_ink = ((last_row_y - 16) as usize..(last_row_y + 4) as usize).any(|y| {
                (layout.content_x as usize..layout.content_right as usize)
                    .any(|x| !fb_expanded.pixel(x, y))
            });
            assert!(
                bottom_row_ink,
                "{orientation:?}: expanded children must render in the revealed bottom rows"
            );
            assert_ne!(
                fb_collapsed.bytes(),
                fb_expanded.bytes(),
                "{orientation:?}: expanding last row must reveal children and update hint"
            );

            // 3. Selecting a child keeps "page-back collapses sections".
            let child_shell = UiShell {
                selection: last_parent + 1,
                ..expanded_shell
            };
            render_shell(&mut fb_child, &child_shell);

            // 4. A chapter without subsections shows NO side-button hint (hint area stays blank).
            let plain_shell = UiShell {
                selection: 0,
                chapters_expanded: None,
                ..collapsed_shell
            };
            render_shell(&mut fb_plain, &plain_shell);

            let hint_y0 = (layout.footer_y() - 18).max(0) as usize;
            let hint_y1 = (layout.footer_y() + 6).min(layout.frame_height) as usize;
            let (hint_x0, hint_x1) = if layout.portrait {
                (layout.content_x as usize, (layout.content_x + 150) as usize)
            } else if layout.mirrored {
                (
                    (WIDTH as i16 - 24 - 225) as usize,
                    (WIDTH as i16 - 24) as usize,
                )
            } else {
                (24usize, 249usize)
            };

            let plain_has_hint_ink =
                (hint_y0..hint_y1).any(|y| (hint_x0..hint_x1).any(|x| !fb_plain.pixel(x, y)));
            assert!(
                !plain_has_hint_ink,
                "{orientation:?}: chapter without children must omit side-button hint"
            );
            for (label, fb) in [
                ("collapsed parent", &fb_collapsed),
                ("expanded parent", &fb_expanded),
                ("selected child", &fb_child),
            ] {
                let has_hint_ink =
                    (hint_y0..hint_y1).any(|y| (hint_x0..hint_x1).any(|x| !fb.pixel(x, y)));
                assert!(
                    has_hint_ink,
                    "{orientation:?} {label}: expected side-button hint ink"
                );
            }
            let hint_differs = (hint_y0..hint_y1).any(|y| {
                (hint_x0..hint_x1).any(|x| fb_collapsed.pixel(x, y) != fb_expanded.pixel(x, y))
            });
            assert!(
                hint_differs,
                "{orientation:?}: collapsed and expanded hints must differ"
            );

            // 5. >screenful children on portrait last row keeps parent visible at row 0
            // and fills the rest of the screen with children.
            if layout.portrait {
                let mut fb_many = Framebuffer::new();
                fb_many.set_frame(FbFrame::Portrait);
                let many_shell = UiShell {
                    view: UiView::Chapters,
                    selection: 14,
                    chapters: &many_items,
                    chapters_total: many_items.len() as u16,
                    chapters_expanded: Some(14),
                    chapter_subsections: &many_subs,
                    ..rescan_shell(orientation, None)
                };
                render_shell(&mut fb_many, &many_shell);
                let arrow_at_row0 = ((FIRST_ROW_Y - 12) as usize..FIRST_ROW_Y as usize)
                    .any(|y| (10usize..layout.content_x as usize).any(|x| !fb_many.pixel(x, y)));
                assert!(
                    arrow_at_row0,
                    "parent with >screenful children must stay visible at row 0 with selection arrow"
                );
            }

            // 6. Orphaned leading subsection (c == 0 with is_subsection && no parent) omits the
            // collapse hint because PagePrevious has no parent to collapse back to.
            let mut orphan_subs = [0u8; 8];
            orphan_subs[0] |= 1;
            let orphan_items = make_chapters(&orphan_subs, 3);
            let mut fb_orphan = Framebuffer::new();
            fb_orphan.set_frame(frame);
            let orphan_shell = UiShell {
                view: UiView::Chapters,
                selection: 0,
                chapters: &orphan_items,
                chapters_total: orphan_items.len() as u16,
                chapter_subsections: &orphan_subs,
                ..rescan_shell(orientation, None)
            };
            render_shell(&mut fb_orphan, &orphan_shell);
            let orphan_has_hint_ink =
                (hint_y0..hint_y1).any(|y| (hint_x0..hint_x1).any(|x| !fb_orphan.pixel(x, y)));
            assert!(
                !orphan_has_hint_ink,
                "orphaned leading subsection must omit collapse hint in {:?}",
                orientation
            );
        }
    }

    #[test]
    fn bezel_contents_marks_active_chapter_bold_independently_of_cursor() {
        let mut sub_bits = [0u8; 8];
        for idx in [2usize, 3] {
            sub_bits[idx / 8] |= 1 << (idx % 8);
        }
        let chapters = [
            UiTocItem {
                title: "Preface",
                level: 1,
                page: 1,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 0,
            },
            UiTocItem {
                title: "Part I: Foundations",
                level: 1,
                page: 5,
                has_subsections: true,
                expanded: false,
                is_subsection: false,
                chapter: 1,
            },
            UiTocItem {
                title: "Sustained Observation",
                level: 2,
                page: 14,
                has_subsections: false,
                expanded: false,
                is_subsection: true,
                chapter: 2,
            },
            UiTocItem {
                title: "Notes on Timing",
                level: 2,
                page: 22,
                has_subsections: false,
                expanded: false,
                is_subsection: true,
                chapter: 3,
            },
            UiTocItem {
                title:
                    "A Remarkably Long Chapter Title That Truncates Cleanly Before the Dot Leader",
                level: 1,
                page: 35,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 4,
            },
            UiTocItem {
                title: "Epilogue Without Page",
                level: 1,
                page: 0,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: 5,
            },
        ];

        let row_rect_matches = |a: &Framebuffer, b: &Framebuffer, x0: i16, x1: i16, y: i16| {
            let y0 = (y - 24).max(0) as usize;
            let y1 = (y + 8).max(0) as usize;
            let x0 = x0.max(0) as usize;
            let x1 = x1.max(0) as usize;
            (y0..y1).all(|py| (x0..x1).all(|px| a.pixel(px, py) == b.pixel(px, py)))
        };
        let row_arrow_bounds = |layout: ShellLayout| -> (i16, i16) {
            if layout.mirrored {
                (layout.content_right + 2, layout.content_right + 50)
            } else {
                ((layout.selection_x() - 4).max(0), layout.content_x)
            }
        };

        for orientation in [
            UiOrientation::PortraitButtonsLeft,
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            let layout = ShellLayout::for_orientation(orientation);
            let frame = frame_for(orientation);
            let (arrow_x0, arrow_x1) = row_arrow_bounds(layout);
            let mut fb = Framebuffer::new();
            let mut fb_ref = Framebuffer::new();
            fb.set_frame(frame);
            fb_ref.set_frame(frame);

            // 1. Coinciding active and selected (chapter == selection == 0):
            // row 0 has both selection arrow and bold text; row 1 stays regular.
            let coinciding = UiShell {
                view: UiView::Chapters,
                chapter: 0,
                selection: 0,
                chapters: &chapters,
                chapters_total: chapters.len() as u16,
                chapters_expanded: None,
                chapter_subsections: &sub_bits,
                ..rescan_shell(orientation, None)
            };
            render_shell(&mut fb, &coinciding);
            assert!(
                has_black_pixel_in_rect(&fb, arrow_x0, FIRST_ROW_Y - 22, arrow_x1, FIRST_ROW_Y + 6),
                "{orientation:?}: coinciding row must draw selection arrow"
            );

            fb_ref.clear(true);
            draw_toc_row(&mut fb_ref, layout, &chapters[0], 0, FIRST_ROW_Y, true);
            assert!(
                row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    FIRST_ROW_Y
                ),
                "{orientation:?}: coinciding active row must render bold"
            );

            fb_ref.clear(true);
            draw_toc_row(&mut fb_ref, layout, &chapters[0], 0, FIRST_ROW_Y, false);
            assert!(
                !row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    FIRST_ROW_Y
                ),
                "{orientation:?}: bold active row must differ from regular row"
            );

            fb_ref.clear(true);
            draw_toc_row(
                &mut fb_ref,
                layout,
                &chapters[1],
                1,
                FIRST_ROW_Y + TOC_ROW_STEP,
                false,
            );
            assert!(
                row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    FIRST_ROW_Y + TOC_ROW_STEP,
                ),
                "{orientation:?}: inactive row must remain regular"
            );

            // 2. Distinct active and selected (active chapter 0, cursor on chapter 4):
            // chapter 0 is bold without arrow; chapter 4 (visible row 2) has arrow and regular ink.
            let distinct = UiShell {
                chapter: 0,
                selection: 4,
                ..coinciding
            };
            render_shell(&mut fb, &distinct);
            assert!(
                !has_black_pixel_in_rect(
                    &fb,
                    arrow_x0,
                    FIRST_ROW_Y - 22,
                    arrow_x1,
                    FIRST_ROW_Y + 6
                ),
                "{orientation:?}: active-only row must not draw selection arrow"
            );
            fb_ref.clear(true);
            draw_toc_row(&mut fb_ref, layout, &chapters[0], 0, FIRST_ROW_Y, true);
            assert!(
                row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    FIRST_ROW_Y
                ),
                "{orientation:?}: active-only row must remain bold when cursor moves away"
            );
            let row2_y = FIRST_ROW_Y + 2 * TOC_ROW_STEP;
            assert!(
                has_black_pixel_in_rect(&fb, arrow_x0, row2_y - 22, arrow_x1, row2_y + 6),
                "{orientation:?}: selected row must draw selection arrow"
            );
            fb_ref.clear(true);
            draw_toc_row(&mut fb_ref, layout, &chapters[4], 4, row2_y, false);
            assert!(
                row_rect_matches(&fb, &fb_ref, layout.content_x, layout.content_right, row2_y),
                "{orientation:?}: selected-only row must stay regular weight"
            );

            // 3. Active subsection (chapter == 2, parent 1 expanded, cursor on chapter 4):
            // parent 1 keeps ▼ in regular weight; subsection 2 is indented +18px and bold;
            // selected row 4 keeps arrow and regular weight.
            let mut expanded_chapters = chapters;
            expanded_chapters[1].expanded = true;
            let active_sub = UiShell {
                chapter: 2,
                selection: 4,
                chapters: &expanded_chapters,
                chapters_expanded: Some(1),
                ..coinciding
            };
            render_shell(&mut fb, &active_sub);
            let parent_y = FIRST_ROW_Y + TOC_ROW_STEP;
            let sub_y = FIRST_ROW_Y + 2 * TOC_ROW_STEP;
            let row4_y = FIRST_ROW_Y + 4 * TOC_ROW_STEP;
            fb_ref.clear(true);
            draw_toc_row(
                &mut fb_ref,
                layout,
                &expanded_chapters[1],
                1,
                parent_y,
                false,
            );
            assert!(
                row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    parent_y
                ),
                "{orientation:?}: expanded parent of active subsection must stay regular"
            );
            assert!(
                !has_black_pixel_in_rect(
                    &fb,
                    layout.content_x,
                    sub_y - 22,
                    layout.content_x + 17,
                    sub_y + 6
                ),
                "{orientation:?}: active subsection must preserve +18px indentation"
            );
            fb_ref.clear(true);
            draw_toc_row(&mut fb_ref, layout, &chapters[2], 2, sub_y, true);
            assert!(
                row_rect_matches(&fb, &fb_ref, layout.content_x, layout.content_right, sub_y),
                "{orientation:?}: active subsection must render bold with dot leader and bold page"
            );
            assert!(
                has_black_pixel_in_rect(&fb, arrow_x0, row4_y - 22, arrow_x1, row4_y + 6),
                "{orientation:?}: selected row after expanded branch must draw selection arrow"
            );

            // 4. Collapsed parent of active subsection (chapter == 2, chapters_expanded == None):
            // parent 1 keeps ▶ and regular weight (does not inherit bold from hidden child).
            let collapsed_parent = UiShell {
                chapter: 2,
                selection: 1,
                chapters_expanded: None,
                ..coinciding
            };
            render_shell(&mut fb, &collapsed_parent);
            fb_ref.clear(true);
            draw_toc_row(&mut fb_ref, layout, &chapters[1], 1, parent_y, false);
            assert!(
                row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    parent_y
                ),
                "{orientation:?}: collapsed parent of active subsection must not inherit bold"
            );

            // 5. Active parent with subsections (collapsed and expanded):
            // chevron uses regular metrics/glyphs while title and page are bold.
            for expanded in [false, true] {
                let slice = if expanded {
                    &expanded_chapters
                } else {
                    &chapters
                };
                let active_parent = UiShell {
                    chapter: 1,
                    selection: 0,
                    chapters: slice,
                    chapters_expanded: expanded.then_some(1),
                    ..coinciding
                };
                render_shell(&mut fb, &active_parent);
                let chevron = if expanded { "\u{25bc} " } else { "\u{25b6} " };
                let chev_w = measure_text(literata(FontStyle::Regular), chevron) as i16;
                fb_ref.clear(true);
                draw_text(
                    &mut fb_ref,
                    literata(FontStyle::Regular),
                    chevron,
                    layout.content_x,
                    parent_y,
                    false,
                );
                assert!(
                    row_rect_matches(
                        &fb,
                        &fb_ref,
                        layout.content_x,
                        layout.content_x + chev_w - 2,
                        parent_y,
                    ),
                    "{orientation:?}: active parent chevron (expanded={expanded}) must stay Regular"
                );
                fb_ref.clear(true);
                draw_toc_row(&mut fb_ref, layout, &slice[1], 1, parent_y, true);
                assert!(
                    row_rect_matches(&fb, &fb_ref, layout.content_x, layout.content_right, parent_y),
                    "{orientation:?}: active parent title and page must be bold (expanded={expanded})"
                );
            }

            // 6. Long title on active row and active subsection + page == 0 active row:
            // truncation uses bold metrics, preserves dot-leader gap, and emits no ink past content_right.
            let long_active = UiShell {
                chapter: 4,
                selection: 0,
                chapters_expanded: None,
                ..coinciding
            };
            render_shell(&mut fb, &long_active);
            let row_long_y = FIRST_ROW_Y + 2 * TOC_ROW_STEP;
            let bold = literata(FontStyle::Bold);
            let page_str = "35";
            let page_w = measure_text(bold, page_str) as i16;
            let title_max = (layout.content_right - layout.content_x - page_w - 40).max(40) as u16;
            let (shown, cut) = end_truncated(bold, chapters[4].title, title_max);
            let shown_w = (measure_text(bold, shown) + measure_text(bold, OMISSION)) as i16;
            assert!(cut, "{orientation:?}: test title must actually truncate");
            assert!(
                shown_w <= title_max as i16,
                "{orientation:?}: the cut title and its ellipsis must fit the title's measure"
            );
            assert!(
                has_black_pixel_in_rect(
                    &fb,
                    layout.content_x + measure_text(bold, shown) as i16,
                    row_long_y - 6,
                    layout.content_x + shown_w,
                    row_long_y + 2,
                ),
                "{orientation:?}: a cut title must end in an ellipsis"
            );
            assert!(
                !has_black_pixel_in_rect(
                    &fb,
                    layout.content_x + shown_w + 1,
                    row_long_y - 22,
                    layout.content_x + shown_w + 15,
                    row_long_y + 6,
                ),
                "{orientation:?}: bold long title must leave clean gap before dot leaders"
            );
            assert!(
                !has_black_pixel_in_rect(
                    &fb,
                    layout.content_right - page_w - 13,
                    row_long_y - 22,
                    layout.content_right - page_w - 1,
                    row_long_y + 6,
                ),
                "{orientation:?}: dot leaders must stop cleanly before bold page number"
            );
            assert!(
                !has_black_pixel_in_rect(
                    &fb,
                    layout.content_right + 1,
                    row_long_y - 22,
                    layout.content_right + 20,
                    row_long_y + 6,
                ),
                "{orientation:?}: active row must not overflow past content_right"
            );

            // Long active subsection (indented +18px) and page == 0 active row.
            let long_sub = [
                UiTocItem {
                    title: "Parent",
                    level: 1,
                    page: 1,
                    has_subsections: true,
                    expanded: true,
                    is_subsection: false,
                    chapter: 0,
                },
                UiTocItem {
                    title: "A Remarkably Long Active Subsection Title That Truncates Cleanly Before the Dot Leader",
                    level: 2,
                    page: 14,
                    has_subsections: false,
                    expanded: false,
                    is_subsection: true,
                    chapter: 1,
                },
                UiTocItem {
                    title: "Epilogue Without Page That Also Has Plenty Of Words To Clip Cleanly At Right Edge",
                    level: 1,
                    page: 0,
                    has_subsections: false,
                    expanded: false,
                    is_subsection: false,
                    chapter: 2,
                },
            ];
            let long_sub_bits = [0b0000_0010u8];
            let long_sub_shell = UiShell {
                chapter: 1,
                selection: 0,
                chapters: &long_sub,
                chapters_total: long_sub.len() as u16,
                chapters_expanded: Some(0),
                chapter_subsections: &long_sub_bits,
                ..coinciding
            };
            render_shell(&mut fb, &long_sub_shell);
            fb_ref.clear(true);
            draw_toc_row(
                &mut fb_ref,
                layout,
                &long_sub[1],
                1,
                FIRST_ROW_Y + TOC_ROW_STEP,
                true,
            );
            assert!(
                row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    FIRST_ROW_Y + TOC_ROW_STEP,
                ),
                "{orientation:?}: long active subsection must match bold indented row"
            );
            assert!(
                !has_black_pixel_in_rect(
                    &fb,
                    layout.content_right + 1,
                    FIRST_ROW_Y + TOC_ROW_STEP - 22,
                    layout.content_right + 20,
                    FIRST_ROW_Y + TOC_ROW_STEP + 6,
                ),
                "{orientation:?}: long active subsection must not overflow content_right"
            );

            let page_zero_shell = UiShell {
                chapter: 2,
                selection: 0,
                chapters_expanded: None,
                ..long_sub_shell
            };
            render_shell(&mut fb, &page_zero_shell);
            fb_ref.clear(true);
            draw_toc_row(
                &mut fb_ref,
                layout,
                &long_sub[2],
                2,
                FIRST_ROW_Y + TOC_ROW_STEP,
                true,
            );
            assert!(
                row_rect_matches(
                    &fb,
                    &fb_ref,
                    layout.content_x,
                    layout.content_right,
                    FIRST_ROW_Y + TOC_ROW_STEP,
                ),
                "{orientation:?}: active page==0 row must render bold truncated title"
            );

            // 7. Active chapter scrolled off screen: no visible row is bold.
            let many_chapters: Vec<UiTocItem<'static>> = (0..24)
                .map(|c| UiTocItem {
                    title: "",
                    level: 1,
                    page: (c + 1) as u32,
                    has_subsections: false,
                    expanded: false,
                    is_subsection: false,
                    chapter: c as u16,
                })
                .collect();
            let scrolled_off = UiShell {
                view: UiView::Chapters,
                chapter: 0,
                selection: 18,
                chapters: &many_chapters,
                chapters_total: many_chapters.len() as u16,
                chapters_expanded: None,
                chapter_subsections: &[],
                ..rescan_shell(orientation, None)
            };
            let mut fb_none_active = Framebuffer::new();
            fb_none_active.set_frame(frame);
            render_shell(
                &mut fb_none_active,
                &UiShell {
                    chapter: u16::MAX,
                    ..scrolled_off
                },
            );
            render_shell(&mut fb, &scrolled_off);
            assert_eq!(
                fb.bytes(),
                fb_none_active.bytes(),
                "{orientation:?}: when active chapter scrolls off screen, no visible row becomes bold"
            );
        }
    }

    #[test]
    fn the_key_sheet_hint_fits_beside_the_landscape_rail() {
        let layout = ShellLayout::for_orientation(UiOrientation::LandscapeButtonsBottom);
        let mut shell = rescan_shell(UiOrientation::LandscapeButtonsBottom, None);
        shell.view = UiView::Settings;
        let row = app_core::settings_item_count(false) as usize;
        let italic = literata_small(FontStyle::Italic);
        for key_sheet in [true, false] {
            shell.key_sheet = key_sheet;
            let hint = settings_hint(&shell, row, false);
            assert_ne!(hint, SETTINGS_KEYS_HINT);
            assert!(24 + measure_text(italic, hint) as i16 <= layout.content_x);
            // Portrait says what each value does.
            assert_ne!(settings_hint(&shell, row, true), hint);
        }
        assert_eq!(settings_hint(&shell, 0, true), SETTINGS_KEYS_HINT);
    }

    #[test]
    fn settings_position_footer_shows_when_overflowing_and_omits_when_all_rows_fit() {
        for frontlight_available in [false, true] {
            let total = usize::from(app_core::settings_item_count_for_model(
                frontlight_available,
                false,
            ));
            let selections = [0usize, 6, total - 1];

            for orientation in [
                UiOrientation::LandscapeButtonsBottom,
                UiOrientation::LandscapeButtonsTop,
                UiOrientation::PortraitButtonsLeft,
                UiOrientation::PortraitButtonsRight,
            ] {
                let layout = ShellLayout::for_orientation(orientation);
                let frame = frame_for(orientation);
                let mut fb = Framebuffer::new();
                fb.set_frame(frame);
                let mut fb_expected = Framebuffer::new();
                fb_expected.set_frame(frame);

                for &sel in &selections {
                    let shell = UiShell {
                        view: UiView::Settings,
                        selection: sel as u16,
                        frontlight_available,
                        frontlight_brightness: 50,
                        frontlight_warmth: 25,
                        ..rescan_shell(orientation, None)
                    };
                    render_shell(&mut fb, &shell);

                    let footer_y = layout.footer_y();
                    let box_x0 = layout.heading_cx - 80;
                    let box_x1 = layout.heading_cx + 80;
                    let box_y0 = footer_y - 18;
                    let box_y1 = footer_y + 8;

                    if layout.portrait {
                        // Portrait uses this region for the typography preview,
                        // so compare against the preview alone, not blank paper.
                        fb_expected.clear(true);
                        let bounds = settings_preview_bounds(orientation, frontlight_available)
                            .expect("portrait Settings has preview bounds");
                        let settings = display::font::TypeSettings {
                            size: shell.font_size,
                            spacing: shell.line_spacing,
                            weight: shell.font_weight,
                            family: shell.font_family,
                            alignment: shell.alignment,
                            suppress_images: false,
                            margins: shell.margins,
                            pack: 0,
                        };
                        hline(
                            &mut fb_expected,
                            bounds.left,
                            bounds.rule_y,
                            bounds.right - bounds.left,
                        );
                        let _ = draw_settings_preview_builtin(&mut fb_expected, bounds, settings);
                        assert!(
                            (box_y0..box_y1).all(|y| {
                                (box_x0..box_x1).all(|x| {
                                    fb.pixel(x as usize, y as usize)
                                        == fb_expected.pixel(x as usize, y as usize)
                                })
                            }),
                            "{orientation:?} (frontlight={frontlight_available}, sel={sel}): portrait Settings must omit position footer"
                        );
                        continue;
                    }

                    // Landscape Settings overflows (10 or 12 rows vs 8 visible) and shows "– n of m –".
                    fb_expected.clear(true);
                    position_footer(&mut fb_expected, layout, sel + 1, total);

                    let footer_matches = (box_y0..box_y1).all(|y| {
                        (box_x0..box_x1).all(|x| {
                            fb.pixel(x as usize, y as usize)
                                == fb_expected.pixel(x as usize, y as usize)
                        })
                    });
                    assert!(
                        footer_matches,
                        "{orientation:?} (frontlight={frontlight_available}, sel={sel}): footer must match `position_footer` for {} of {total}",
                        sel + 1
                    );
                    assert!(
                        has_black_pixel_in_rect(&fb, box_x0, box_y0, box_x1, box_y1),
                        "{orientation:?} (frontlight={frontlight_available}, sel={sel}): position footer must draw ink"
                    );

                    // Vertical clearance: row 7 max descent must stay well above the footer top.
                    let row7_bottom = FIRST_ROW_Y + 7 * LANDSCAPE_SETTINGS_ROW_STEP + 8;
                    assert!(
                        !has_black_pixel_in_rect(
                            &fb,
                            layout.content_x,
                            row7_bottom,
                            layout.content_right,
                            box_y0,
                        ),
                        "{orientation:?} (frontlight={frontlight_available}, sel={sel}): last row must stay clear of position footer"
                    );

                    // Horizontal clearance from battery corner and button rail in both holds.
                    if layout.mirrored {
                        assert!(
                            !has_black_pixel_in_rect(&fb, 72, box_y0, box_x0, box_y1),
                            "{orientation:?}: position footer must clear bottom-left battery"
                        );
                        assert!(
                            !has_black_pixel_in_rect(
                                &fb,
                                box_x1,
                                box_y0,
                                layout.content_right,
                                box_y1,
                            ),
                            "{orientation:?}: position footer must clear right button rail"
                        );
                    } else {
                        assert!(
                            !has_black_pixel_in_rect(&fb, layout.content_x, box_y0, box_x0, box_y1),
                            "{orientation:?}: position footer must clear left button rail"
                        );
                        assert!(
                            !has_black_pixel_in_rect(
                                &fb,
                                box_x1,
                                box_y0,
                                FOOTER_RIGHT - 56,
                                box_y1,
                            ),
                            "{orientation:?}: position footer must clear bottom-right battery"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn settings_preview_updates_with_typography_and_stays_bounded() {
        let preview_slice = |fb: &Framebuffer, bounds: SettingsPreviewBounds| -> Vec<bool> {
            let w = fb.frame_width();
            let mut pixels = Vec::new();
            for y in (bounds.rule_y + 1) as usize..=bounds.bottom as usize {
                for x in 0..w {
                    pixels.push(fb.pixel(x, y));
                }
            }
            pixels
        };

        let key_strip_slice = |fb: &Framebuffer| -> Vec<bool> {
            let w = fb.frame_width();
            let h = fb.frame_height();
            let y0 = h - crate::reading::PORTRAIT_READING_SHEET_HEIGHT as usize;
            let mut pixels = Vec::new();
            for y in y0..h {
                for x in 0..w {
                    pixels.push(fb.pixel(x, y));
                }
            }
            pixels
        };

        for frontlight in [false, true] {
            for pages_left in [false, true] {
                let bounds =
                    settings_preview_bounds(UiOrientation::PortraitButtonsLeft, frontlight)
                        .expect("portrait Settings has preview bounds");
                let visible_rows = app_core::settings_visible_rows(true, frontlight);
                let last_row_y =
                    FIRST_ROW_Y + (visible_rows.saturating_sub(1) as i16) * SETTINGS_ROW_STEP;

                let base = UiShell {
                    view: UiView::Settings,
                    frontlight_available: frontlight,
                    front_pages_left: pages_left,
                    font_family: display::font::FontFamily::Literata,
                    font_size: display::font::FontSize::Medium,
                    font_weight: display::font::FontWeight::Normal,
                    line_spacing: display::font::LineSpacing::Normal,
                    alignment: display::font::Alignment::Justified,
                    ..rescan_shell(UiOrientation::PortraitButtonsLeft, None)
                };

                let mut fb_base = Framebuffer::new();
                fb_base.set_frame(FbFrame::Portrait);
                render_shell(&mut fb_base, &base);

                // Separator rule present at `bounds.rule_y` and clean gap above/below.
                assert!(
                    has_black_pixel_in_rect(
                        &fb_base,
                        bounds.left,
                        bounds.rule_y,
                        bounds.right,
                        bounds.rule_y + 1
                    ),
                    "separator rule missing (frontlight={frontlight})"
                );
                assert!(
                    !has_black_pixel_in_rect(
                        &fb_base,
                        0,
                        last_row_y + 10,
                        fb_base.frame_width() as i16,
                        bounds.rule_y,
                    ),
                    "ink leaked between last row and separator rule (frontlight={frontlight})"
                );
                assert!(
                    !has_black_pixel_in_rect(
                        &fb_base,
                        0,
                        bounds.bottom + 1,
                        fb_base.frame_width() as i16,
                        fb_base.frame_height() as i16 - PORTRAIT_KEY_STRIP_LIFT,
                    ),
                    "ink leaked below preview bottom (frontlight={frontlight})"
                );

                // Every typography axis changes the preview pixels without touching the key rail.
                let variants = [
                    UiShell {
                        font_family: display::font::FontFamily::Merriweather,
                        ..base
                    },
                    UiShell {
                        font_size: display::font::FontSize::Small,
                        ..base
                    },
                    UiShell {
                        font_size: display::font::FontSize::Large,
                        ..base
                    },
                    UiShell {
                        font_weight: display::font::FontWeight::Heavy,
                        ..base
                    },
                    UiShell {
                        line_spacing: display::font::LineSpacing::Compact,
                        ..base
                    },
                    UiShell {
                        line_spacing: display::font::LineSpacing::Relaxed,
                        ..base
                    },
                    UiShell {
                        alignment: display::font::Alignment::Left,
                        ..base
                    },
                ];
                let base_preview = preview_slice(&fb_base, bounds);
                let base_rail = key_strip_slice(&fb_base);
                for (idx, variant) in variants.iter().enumerate() {
                    let mut fb_var = Framebuffer::new();
                    fb_var.set_frame(FbFrame::Portrait);
                    render_shell(&mut fb_var, variant);
                    assert_ne!(
                        preview_slice(&fb_var, bounds),
                        base_preview,
                        "variant {idx} did not change preview (frontlight={frontlight})"
                    );
                    assert_eq!(
                        key_strip_slice(&fb_var),
                        base_rail,
                        "variant {idx} leaked into key rail (frontlight={frontlight}, pages_left={pages_left})"
                    );
                    assert!(
                        !has_black_pixel_in_rect(
                            &fb_var,
                            0,
                            last_row_y + 10,
                            fb_var.frame_width() as i16,
                            bounds.rule_y,
                        ),
                        "variant {idx} leaked above separator"
                    );
                    assert!(
                        !has_black_pixel_in_rect(
                            &fb_var,
                            0,
                            bounds.bottom + 1,
                            fb_var.frame_width() as i16,
                            fb_var.frame_height() as i16 - PORTRAIT_KEY_STRIP_LIFT,
                        ),
                        "variant {idx} leaked below preview bottom"
                    );
                }

                // Small + Compact wraps >= 3 lines and shows justification vs left.
                let small_just = display::font::TypeSettings {
                    size: display::font::FontSize::Small,
                    spacing: display::font::LineSpacing::Compact,
                    weight: display::font::FontWeight::Normal,
                    family: display::font::FontFamily::Literata,
                    alignment: display::font::Alignment::Justified,
                    suppress_images: false,
                    margins: display::font::Margins::Narrow,
                    pack: 0,
                };
                let small_left = display::font::TypeSettings {
                    alignment: display::font::Alignment::Left,
                    ..small_just
                };
                let mut fb_sj = Framebuffer::new();
                fb_sj.set_frame(FbFrame::Portrait);
                render_shell(
                    &mut fb_sj,
                    &UiShell {
                        font_size: small_just.size,
                        line_spacing: small_just.spacing,
                        alignment: small_just.alignment,
                        ..base
                    },
                );
                let mut fb_sl = Framebuffer::new();
                fb_sl.set_frame(FbFrame::Portrait);
                render_shell(
                    &mut fb_sl,
                    &UiShell {
                        font_size: small_left.size,
                        line_spacing: small_left.spacing,
                        alignment: small_left.alignment,
                        ..base
                    },
                );
                assert_ne!(
                    preview_slice(&fb_sj, bounds),
                    preview_slice(&fb_sl, bounds),
                    "Small Compact Justified vs Left must differ"
                );
                assert!(
                    draw_settings_preview_builtin(&mut fb_sj, bounds, small_just) >= 3,
                    "Small Compact preview should show at least 3 lines"
                );

                // Largest relaxed Merriweather Heavy fits bounded lines cleanly.
                let large_relaxed = display::font::TypeSettings {
                    size: display::font::FontSize::Large,
                    spacing: display::font::LineSpacing::Relaxed,
                    weight: display::font::FontWeight::Heavy,
                    family: display::font::FontFamily::Merriweather,
                    alignment: display::font::Alignment::Justified,
                    suppress_images: false,
                    margins: display::font::Margins::Narrow,
                    pack: 0,
                };
                let mut fb_lr = Framebuffer::new();
                fb_lr.set_frame(FbFrame::Portrait);
                let lr_shell = UiShell {
                    font_size: large_relaxed.size,
                    line_spacing: large_relaxed.spacing,
                    font_weight: large_relaxed.weight,
                    font_family: large_relaxed.family,
                    alignment: large_relaxed.alignment,
                    ..base
                };
                render_shell(&mut fb_lr, &lr_shell);
                assert!(
                    draw_settings_preview_builtin(&mut fb_lr, bounds, large_relaxed) >= 2,
                    "Large Relaxed preview should show at least 2 lines (frontlight={frontlight})"
                );
                assert!(
                    !has_black_pixel_in_rect(
                        &fb_lr,
                        0,
                        bounds.bottom + 1,
                        fb_lr.frame_width() as i16,
                        fb_lr.frame_height() as i16 - PORTRAIT_KEY_STRIP_LIFT,
                    ),
                    "Large Relaxed leaked below preview bottom (frontlight={frontlight})"
                );
            }
        }

        // Landscape Settings does not draw a preview.
        for orientation in [
            UiOrientation::LandscapeButtonsBottom,
            UiOrientation::LandscapeButtonsTop,
        ] {
            assert_eq!(settings_preview_bounds(orientation, false), None);
            assert_eq!(settings_preview_bounds(orientation, true), None);
        }

        // TouchFirst portrait Settings uses touch_render rather than the BezelKeys preview.
        #[cfg(feature = "touch-ui")]
        {
            let mut touch_fb = Framebuffer::new();
            touch_fb.set_frame(FbFrame::Portrait);
            let touch_shell = UiShell {
                view: UiView::Settings,
                input_model: crate::UiInputModel::TouchFirst,
                frontlight_available: true,
                ..rescan_shell(UiOrientation::PortraitButtonsLeft, None)
            };
            render_shell(&mut touch_fb, &touch_shell);

            let mut direct_fb = Framebuffer::new();
            direct_fb.set_frame(FbFrame::Portrait);
            crate::touch_render::render_shell(&mut direct_fb, &touch_shell, None);
            assert_eq!(touch_fb.bytes(), direct_fb.bytes());
        }
    }
}
