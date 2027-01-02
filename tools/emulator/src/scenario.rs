use crate::Emulator;
use app_core::{
    touch::{
        CancelReason, EdgeSide, EdgeSlideEndReason, GestureEvent, RecognizerPhase, SwipeDirection,
    },
    AppView, Button, DisplayOrientation, FrontButtons, LibraryEvent, RefreshPolicy, SyncError,
    SyncEvent, SyncStatus,
};
use display::epd::RefreshMode;
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct Scenario {
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    expect: Expect,
    /// Leave picked per-book actions in flight instead of settling them the
    /// moment they are issued. The emulated card has no cache to delete, so
    /// a clear normally answers itself instantly and `Busy` never reaches a
    /// frame — which is exactly the state whose key rail differs.
    #[serde(default)]
    hold_storage: bool,
    /// Optional scenario-wide override for `GestureConfig::edge_slide_enabled`.
    #[serde(default)]
    edge_slide: Option<bool>,
    /// Optional scenario-wide input model (`bezel-keys` | `touch-first`).
    #[serde(default)]
    input_model: Option<String>,
    /// Optional scenario-wide frontlight availability (`true` | `false`).
    #[serde(default)]
    frontlight: Option<bool>,
    /// Optional scenario-wide custom font availability (`true` | `false`).
    #[serde(default)]
    custom_font: Option<bool>,
    /// Optional chapter titles for SD book Contents rendering.
    #[serde(default)]
    chapter_titles: Vec<String>,
    /// Optional board clock: a 24-hour time such as `"9:41"`, or `"unset"`
    /// for a clock that has no time yet. Without it the board has no clock.
    #[serde(default)]
    clock: Option<String>,
    /// Optional saved clock format to start with: `"12-hour"` or
    /// `"24-hour"`. Without it the format is the default, 24-hour.
    #[serde(default)]
    clock_format: Option<String>,
    /// Optional display names of SD font packs on the card, in card order.
    #[serde(default)]
    font_packs: Vec<String>,
    /// Optional cover for the card's books: the path, from the repo root, of
    /// an 8-bit gray PNG from 48x48 to 448x720.
    #[serde(default)]
    cover: Option<String>,
    /// Optional title and author for the card's books. Without them a card
    /// book shows its row's name and no author.
    #[serde(default)]
    book_title: Option<String>,
    #[serde(default)]
    book_author: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Step {
    button: Option<String>,
    repeat_button: Option<String>,
    home_tap: Option<bool>,
    touch: Option<String>,
    x: Option<u16>,
    y: Option<u16>,
    at_ms: Option<u32>,
    advance_ms: Option<u32>,
    target: Option<[u16; 4]>,
    edge_slide: Option<bool>,
    expect_last_gesture: Option<String>,
    expect_touch_phase: Option<String>,
    library: Option<String>,
    count: Option<u16>,
    book_id: Option<u32>,
    pages: Option<u32>,
    complete: Option<bool>,
    chapters: Option<u16>,
    chapter: Option<u16>,
    page: Option<u32>,
    chapter_pages: Option<Vec<u16>>,
    chapter_subsections: Option<Vec<u16>>,
    request_tag: Option<u16>,
    sync: Option<String>,
    ip: Option<[u8; 4]>,
    error: Option<String>,
    ssid: Option<String>,
    ok: Option<bool>,
    /// Folder listing: how many of `count` rows are books, how deep the
    /// folder sits, and where the cursor lands. The folder's own name is the
    /// emulator's, since a scripted listing has no card behind it.
    books: Option<u16>,
    depth: Option<u8>,
    selection: Option<u16>,
    /// A rescan's progress repaint, as the display task paints it mid-scan.
    rescan_percent: Option<u8>,
}

#[derive(Debug, Default, Deserialize)]
struct Expect {
    view: Option<String>,
    book_id: Option<u32>,
    chapter: Option<u16>,
    page: Option<u32>,
    selection: Option<u16>,
    orientation: Option<String>,
    front_buttons: Option<String>,
    /// Whether a portrait reading page raises the key sheet before Back and
    /// Confirm act.
    key_sheet: Option<bool>,
    refresh_policy: Option<String>,
    font_size: Option<String>,
    line_spacing: Option<String>,
    font_weight: Option<String>,
    font_family: Option<String>,
    font_pack: Option<u8>,
    alignment: Option<String>,
    image_mode: Option<String>,
    margins: Option<String>,
    sleeping: Option<bool>,
    reading_sheet: Option<bool>,
    reading_overlay: Option<String>,
    library_menu: Option<String>,
    library_count: Option<u16>,
    library_rescanning: Option<bool>,
    rescan_percent: Option<u8>,
    last_button: Option<String>,
    last_refresh: Option<String>,
    /// The X3's last refresh where its panel runs another mode than the
    /// planner asked for.
    #[cfg_attr(not(feature = "device-x3"), allow(dead_code))]
    last_refresh_x3: Option<String>,
    panel_sleeping: Option<bool>,
    history_contains: Option<String>,
    pending_storage: Option<String>,
    reader_status: Option<String>,
    sync_status: Option<String>,
    last_gesture: Option<String>,
    touch_phase: Option<String>,
    touch_viewport_start: Option<u16>,
    refresh_count: Option<u64>,
    /// The board clock's reading, written as the scenario's `clock` is.
    clock: Option<String>,
    /// The time on the Set clock screen, or `"closed"` for the Settings list.
    clock_draft: Option<String>,
    /// The warmth the light has, which Auto warmth can set apart from the
    /// saved one.
    frontlight_warmth: Option<u8>,
    /// How many times the Set clock screen set the board clock.
    clock_sets: Option<u64>,
    /// How times are written: `"12-hour"` or `"24-hour"`.
    clock_format: Option<String>,
}

impl Scenario {
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let text = std::fs::read_to_string(path)?;
        Ok(toml::from_str(&text)?)
    }

    pub fn input_model(
        &self,
        fallback: app_core::UiInputModel,
    ) -> Result<app_core::UiInputModel, String> {
        match self.input_model.as_deref() {
            Some(value) => crate::parse_input_model(value),
            None => Ok(fallback),
        }
    }

    pub fn frontlight(&self, fallback: bool) -> bool {
        self.frontlight.unwrap_or(fallback)
    }

    pub fn custom_font(&self) -> Option<bool> {
        self.custom_font
    }

    /// Apply the storage-hold setting and scripted steps to the emulator,
    /// processing each step's touch/clock, button, library event, then sync event.
    ///
    /// Returns the first parsing error or missing request for a completion or
    /// rescan notice. Changes already applied remain; expectations are checked
    /// separately by [`Self::assert`].
    pub fn run(&self, emu: &mut Emulator) -> Result<(), String> {
        emu.set_hold_storage(self.hold_storage);
        emu.set_chapter_titles(self.chapter_titles.clone());
        if let Some(clock) = &self.clock {
            emu.set_wall_clock(parse_wall_clock(clock)?);
        }
        if let Some(format) = &self.clock_format {
            emu.set_clock_format(parse_clock_format(format)?);
        }
        if !self.font_packs.is_empty() {
            emu.set_font_packs(self.font_packs.clone());
        }
        let cover = match &self.cover {
            Some(cover) => {
                let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../..")
                    .join(cover);
                Some(crate::render::Cover::load(&path)?)
            }
            None => None,
        };
        emu.set_card_book(crate::render::CardBook {
            title: self.book_title.clone(),
            author: self.book_author.clone(),
            cover,
        });
        if let Some(enabled) = self.edge_slide {
            let mut cfg = emu.touch_config();
            cfg.edge_slide_enabled = enabled;
            emu.set_touch_config(cfg)
                .map_err(|err| format!("invalid touch config: {err:?}"))?;
        }
        let mut clock_ms: u32 = 0;
        for step in &self.steps {
            if let Some(at_ms) = step.at_ms {
                clock_ms = at_ms;
            } else if let Some(advance_ms) = step.advance_ms {
                clock_ms = clock_ms.wrapping_add(advance_ms);
            }
            if let Some(enabled) = step.edge_slide {
                let mut cfg = emu.touch_config();
                cfg.edge_slide_enabled = enabled;
                emu.set_touch_config(cfg)
                    .map_err(|err| format!("invalid touch config: {err:?}"))?;
            }
            if let Some(touch) = &step.touch {
                run_touch_step(emu, touch, step, clock_ms)?;
            } else if step.at_ms.is_some() || step.advance_ms.is_some() {
                emu.touch_tick(clock_ms);
            }
            if let Some(button) = &step.button {
                emu.input(parse_button(button)?);
            }
            if let Some(button) = &step.repeat_button {
                emu.repeat_button(parse_button(button)?);
            }
            if step.home_tap == Some(true) {
                emu.home_tap();
            }
            if let Some(library) = &step.library {
                // A settling event has to name the request it answers, and
                // only the emulator knows which one is in flight; the rest
                // parse from the step alone.
                let event = if library.eq_ignore_ascii_case("CacheCleared") {
                    let request_id = emu
                        .outstanding_request()
                        .ok_or("CacheCleared with no action in flight")?;
                    LibraryEvent::CacheCleared {
                        request_id,
                        ok: step.ok.unwrap_or(true),
                    }
                } else if library.eq_ignore_ascii_case("Rescanning") {
                    let request_id = emu
                        .state()
                        .library_browse
                        .request_id()
                        .ok_or("Rescanning with no pick in flight")?;
                    LibraryEvent::Rescanning { request_id }
                } else {
                    parse_library_event(
                        library,
                        step,
                        emu.state().library_browse_epoch,
                        emu.pending_reader_reply(),
                    )?
                };
                emu.library_event(event);
            }
            if let Some(sync) = &step.sync {
                emu.sync_event(parse_sync_event(sync, step)?);
            }
            if let Some(percent) = step.rescan_percent {
                if !emu.rescan_progress(percent) {
                    return Err(format!("no rescan note on the glass to show {percent}% on"));
                }
            }
            if let Some(expected) = &step.expect_last_gesture {
                let actual = gesture_name(emu.last_gesture());
                if !expected.eq_ignore_ascii_case(actual) {
                    return Err(format!(
                        "step expected last_gesture {expected:?}, got {actual:?}"
                    ));
                }
            }
            if let Some(expected) = &step.expect_touch_phase {
                let actual = touch_phase_name(emu.touch_phase());
                if !expected.eq_ignore_ascii_case(actual) {
                    return Err(format!(
                        "step expected touch_phase {expected:?}, got {actual:?}"
                    ));
                }
            }
        }
        // A scenario ends on the frame the reader would be left looking at.
        emu.settle_step_repaint();
        Ok(())
    }

    /// Check the specified expectations against the emulator without changing it.
    /// Returns the first invalid expectation or mismatch as an error message;
    /// omitted expectations impose no constraint.
    pub fn assert(&self, emu: &Emulator) -> Result<(), String> {
        let state = emu.state();
        if let Some(view) = &self.expect.view {
            let expected = parse_view(view)?;
            if state.view != expected {
                return Err(format!("expected view {expected:?}, got {:?}", state.view));
            }
        }
        if let Some(book_id) = self.expect.book_id {
            expect_eq("book_id", book_id, state.book_id)?;
        }
        if let Some(chapter) = self.expect.chapter {
            expect_eq("chapter", chapter, state.chapter)?;
        }
        if let Some(page) = self.expect.page {
            expect_eq("page", page, state.page)?;
        }
        if let Some(selection) = self.expect.selection {
            expect_eq("selection", selection, state.selection)?;
        }
        if let Some(orientation) = &self.expect.orientation {
            let expected = parse_orientation(orientation)?;
            if state.orientation != expected {
                return Err(format!(
                    "expected orientation {expected:?}, got {:?}",
                    state.orientation
                ));
            }
        }
        if let Some(reading_sheet) = self.expect.reading_sheet {
            expect_eq(
                "reading_sheet",
                reading_sheet,
                state.reading_overlay.is_bezel_sheet(),
            )?;
        }
        if let Some(expected) = &self.expect.reading_overlay {
            let actual = match state.reading_overlay {
                app_core::ReadingOverlay::None => "none",
                app_core::ReadingOverlay::BezelSheet => "bezel-sheet",
                app_core::ReadingOverlay::TouchHub => "touch-hub",
                app_core::ReadingOverlay::TouchTypeSheet => "touch-type-sheet",
            };
            if !expected.eq_ignore_ascii_case(actual) {
                return Err(format!(
                    "expected reading_overlay {expected:?}, got {actual:?}"
                ));
            }
        }
        if let Some(library_menu) = &self.expect.library_menu {
            let actual = match state.library_menu {
                app_core::LibraryMenu::None => "None",
                app_core::LibraryMenu::Sheet { .. } => "Sheet",
                app_core::LibraryMenu::Details => "Details",
                app_core::LibraryMenu::Busy { .. } => "Busy",
                app_core::LibraryMenu::Done { ok: true, .. } => "DoneOk",
                app_core::LibraryMenu::Done { ok: false, .. } => "DoneFailed",
            };
            if library_menu != actual {
                return Err(format!(
                    "expected library_menu {library_menu}, got {actual}"
                ));
            }
        }
        if let Some(front_buttons) = &self.expect.front_buttons {
            let expected = parse_front_buttons(front_buttons)?;
            if state.front_buttons != expected {
                return Err(format!(
                    "expected front buttons {expected:?}, got {:?}",
                    state.front_buttons
                ));
            }
        }
        if let Some(key_sheet) = self.expect.key_sheet {
            let actual = state.reading_keys == app_core::ReadingKeys::Sheet;
            if actual != key_sheet {
                return Err(format!("expected key_sheet {key_sheet}, got {actual}"));
            }
        }
        if let Some(policy) = &self.expect.refresh_policy {
            let expected = parse_refresh_policy(policy)?;
            if state.refresh_policy != expected {
                return Err(format!(
                    "expected refresh policy {expected:?}, got {:?}",
                    state.refresh_policy
                ));
            }
        }
        if let Some(size) = &self.expect.font_size {
            let expected = parse_font_size(size)?;
            if state.font_size != expected {
                return Err(format!(
                    "expected font size {expected:?}, got {:?}",
                    state.font_size
                ));
            }
        }
        if let Some(spacing) = &self.expect.line_spacing {
            let expected = parse_line_spacing(spacing)?;
            if state.line_spacing != expected {
                return Err(format!(
                    "expected line spacing {expected:?}, got {:?}",
                    state.line_spacing
                ));
            }
        }
        if let Some(weight) = &self.expect.font_weight {
            let expected = parse_font_weight(weight)?;
            if state.font_weight != expected {
                return Err(format!(
                    "expected font weight {expected:?}, got {:?}",
                    state.font_weight
                ));
            }
        }
        if let Some(family) = &self.expect.font_family {
            let expected = parse_font_family(family)?;
            if state.font_family != expected {
                return Err(format!(
                    "expected font family {expected:?}, got {:?}",
                    state.font_family
                ));
            }
        }
        if let Some(expected) = self.expect.font_pack {
            if state.font_pack != expected {
                return Err(format!(
                    "expected font pack {expected}, got {}",
                    state.font_pack
                ));
            }
        }
        if let Some(alignment) = &self.expect.alignment {
            let expected = parse_alignment(alignment)?;
            if state.alignment != expected {
                return Err(format!(
                    "expected alignment {expected:?}, got {:?}",
                    state.alignment
                ));
            }
        }
        if let Some(image_mode) = &self.expect.image_mode {
            let expected = parse_image_mode(image_mode)?;
            if state.image_mode != expected {
                return Err(format!(
                    "expected image mode {expected:?}, got {:?}",
                    state.image_mode
                ));
            }
        }
        if let Some(margins) = &self.expect.margins {
            let expected = parse_margins(margins)?;
            if state.margins != expected {
                return Err(format!(
                    "expected margins {expected:?}, got {:?}",
                    state.margins
                ));
            }
        }
        if let Some(sleeping) = self.expect.sleeping {
            expect_eq("sleeping", sleeping, emu.sleeping())?;
        }
        if let Some(library_count) = self.expect.library_count {
            expect_eq("library_count", library_count, state.library_count)?;
        }
        if let Some(rescanning) = self.expect.library_rescanning {
            expect_eq(
                "library_rescanning",
                rescanning,
                state.library_browse.rescanning(),
            )?;
        }
        if let Some(percent) = self.expect.rescan_percent {
            expect_eq("rescan_percent", Some(percent), emu.rescan_percent_shown())?;
        }
        if let Some(last_button) = &self.expect.last_button {
            let expected = parse_button(last_button)?;
            if state.last_button != Some(expected) {
                return Err(format!(
                    "expected last_button {expected:?}, got {:?}",
                    state.last_button
                ));
            }
        }
        #[cfg(feature = "device-x3")]
        let last_refresh = self
            .expect
            .last_refresh_x3
            .as_ref()
            .or(self.expect.last_refresh.as_ref());
        #[cfg(not(feature = "device-x3"))]
        let last_refresh = self.expect.last_refresh.as_ref();
        if let Some(last_refresh) = last_refresh {
            let expected = parse_refresh_mode(last_refresh)?;
            if emu.panel().last_refresh() != Some(expected) {
                return Err(format!(
                    "expected last_refresh {expected:?}, got {:?}",
                    emu.panel().last_refresh()
                ));
            }
        }
        if let Some(panel_sleeping) = self.expect.panel_sleeping {
            expect_eq(
                "panel_sleeping",
                panel_sleeping,
                emu.panel().is_deep_sleep(),
            )?;
        }
        if let Some(needle) = &self.expect.history_contains {
            if !emu
                .panel()
                .history()
                .iter()
                .any(|entry| entry.contains(needle))
            {
                return Err(format!("panel history does not contain {needle:?}"));
            }
        }
        if let Some(expected) = &self.expect.pending_storage {
            let actual = emu.pending_storage_name();
            if actual != Some(expected.as_str()) {
                return Err(format!(
                    "expected pending_storage {expected:?}, got {:?}",
                    actual
                ));
            }
        }
        if let Some(expected) = &self.expect.reader_status {
            let actual = emu.reader_status_name();
            if actual != expected {
                return Err(format!(
                    "expected reader_status {expected:?}, got {actual:?}"
                ));
            }
        }
        if let Some(expected) = &self.expect.sync_status {
            let actual = sync_status_name(emu.state().sync_status);
            if actual != expected {
                return Err(format!("expected sync_status {expected:?}, got {actual:?}"));
            }
        }
        if let Some(expected) = &self.expect.last_gesture {
            let actual = gesture_name(emu.last_gesture());
            if !expected.eq_ignore_ascii_case(actual) {
                return Err(format!(
                    "expected last_gesture {expected:?}, got {actual:?}"
                ));
            }
        }
        if let Some(expected) = &self.expect.touch_phase {
            let actual = touch_phase_name(emu.touch_phase());
            if !expected.eq_ignore_ascii_case(actual) {
                return Err(format!("expected touch_phase {expected:?}, got {actual:?}"));
            }
        }
        if let Some(expected) = self.expect.touch_viewport_start {
            expect_eq("touch_viewport_start", expected, state.touch_viewport_start)?;
        }
        if let Some(expected) = self.expect.refresh_count {
            expect_eq("refresh_count", expected, emu.refresh_count())?;
        }
        if let Some(expected) = &self.expect.clock {
            expect_eq("clock", parse_wall_clock(expected)?, emu.wall_clock_now())?;
        }
        if let Some(expected) = &self.expect.clock_draft {
            let expected = if expected == "closed" {
                None
            } else {
                parse_wall_clock(expected)?.minute_of_day()
            };
            expect_eq("clock_draft", expected, state.clock_draft)?;
        }
        if let Some(expected) = self.expect.frontlight_warmth {
            expect_eq("frontlight_warmth", expected, state.frontlight_warmth)?;
        }
        if let Some(expected) = self.expect.clock_sets {
            expect_eq("clock_sets", expected, emu.wall_clock_set_count())?;
        }
        if let Some(expected) = &self.expect.clock_format {
            expect_eq(
                "clock_format",
                parse_clock_format(expected)?,
                state.clock_format,
            )?;
        }
        Ok(())
    }
}

/// A scenario's clock format: `"12-hour"` or `"24-hour"`.
fn parse_clock_format(text: &str) -> Result<app_core::ClockFormat, String> {
    match text {
        "12-hour" => Ok(app_core::ClockFormat::TwelveHour),
        "24-hour" => Ok(app_core::ClockFormat::TwentyFourHour),
        _ => Err(format!(
            "clock_format {text:?} is not \"12-hour\" or \"24-hour\""
        )),
    }
}

/// A scenario's clock value: `"unset"`, or a 24-hour `H:MM`.
fn parse_wall_clock(text: &str) -> Result<app_core::WallClock, String> {
    if text == "unset" {
        return Ok(app_core::WallClock::UNSET);
    }
    let parsed = text.split_once(':').and_then(|(hour, minute)| {
        let hour: u16 = hour.parse().ok()?;
        let minute: u16 = minute.parse().ok()?;
        (hour < 24 && minute < 60 && minute_digits(text)).then_some(hour * 60 + minute)
    });
    parsed
        .map(app_core::WallClock::at)
        .ok_or_else(|| format!("clock {text:?} is not \"unset\" or a 24-hour H:MM"))
}

/// Minutes are written with both digits, so `9:5` is a mistake, not 9:05.
fn minute_digits(text: &str) -> bool {
    text.split_once(':')
        .is_some_and(|(_, minute)| minute.len() == 2)
}

fn run_touch_step(
    emu: &mut Emulator,
    kind: &str,
    step: &Step,
    clock_ms: u32,
) -> Result<(), String> {
    match kind {
        "down" => {
            let x = step.x.ok_or("touch=down requires x")?;
            let y = step.y.ok_or("touch=down requires y")?;
            let fw = emu.framebuffer().frame_width() as u16;
            let fh = emu.framebuffer().frame_height() as u16;
            if x >= fw || y >= fh {
                return Err(format!(
                    "touch=down ({x}, {y}) outside logical frame {fw}x{fh}"
                ));
            }
            let target = step
                .target
                .map(|[rx, ry, rw, rh]| display::Rect::new(rx, ry, rw, rh));
            emu.touch_down(x, y, clock_ms, target);
            Ok(())
        }
        "move" => {
            let x = step.x.ok_or("touch=move requires x")?;
            let y = step.y.ok_or("touch=move requires y")?;
            emu.touch_move(x, y, clock_ms);
            Ok(())
        }
        "up" => {
            let pt = match (step.x, step.y) {
                (Some(x), Some(y)) => Some((x, y)),
                (None, None) => None,
                _ => return Err("touch=up must specify both x and y or neither".to_string()),
            };
            emu.touch_up(pt, clock_ms);
            Ok(())
        }
        "cancel" => {
            emu.touch_cancel();
            Ok(())
        }
        "error" => {
            emu.touch_error();
            Ok(())
        }
        "tick" => {
            emu.touch_tick(clock_ms);
            Ok(())
        }
        _ => Err(format!("unknown touch step: {kind}")),
    }
}

fn gesture_name(gesture: Option<GestureEvent>) -> &'static str {
    match gesture {
        None => "none",
        Some(GestureEvent::Tap { .. }) => "tap",
        Some(GestureEvent::LongPress { .. }) => "hold",
        Some(GestureEvent::Swipe { direction, .. }) => match direction {
            SwipeDirection::Left => "swipe-left",
            SwipeDirection::Right => "swipe-right",
            SwipeDirection::Up => "swipe-up",
            SwipeDirection::Down => "swipe-down",
        },
        Some(GestureEvent::EdgeSlideStart { side, .. }) => match side {
            EdgeSide::Left => "edge-slide-start-left",
            EdgeSide::Right => "edge-slide-start-right",
            EdgeSide::BrightnessTrack => "track-slide-start-brightness",
            EdgeSide::WarmthTrack => "track-slide-start-warmth",
        },
        Some(GestureEvent::EdgeSlideUpdate { side, .. }) => match side {
            EdgeSide::Left => "edge-slide-update-left",
            EdgeSide::Right => "edge-slide-update-right",
            EdgeSide::BrightnessTrack => "track-slide-update-brightness",
            EdgeSide::WarmthTrack => "track-slide-update-warmth",
        },
        Some(GestureEvent::EdgeSlideEnd { side, reason, .. }) => match (side, reason) {
            (EdgeSide::Left, EdgeSlideEndReason::Released) => "edge-slide-end-left",
            (EdgeSide::Right, EdgeSlideEndReason::Released) => "edge-slide-end-right",
            (EdgeSide::Left, EdgeSlideEndReason::Canceled(_)) => "edge-slide-canceled-left",
            (EdgeSide::Right, EdgeSlideEndReason::Canceled(_)) => "edge-slide-canceled-right",
            (EdgeSide::BrightnessTrack, EdgeSlideEndReason::Released) => {
                "track-slide-end-brightness"
            }
            (EdgeSide::WarmthTrack, EdgeSlideEndReason::Released) => "track-slide-end-warmth",
            (EdgeSide::BrightnessTrack, EdgeSlideEndReason::Canceled(_)) => {
                "track-slide-canceled-brightness"
            }
            (EdgeSide::WarmthTrack, EdgeSlideEndReason::Canceled(_)) => {
                "track-slide-canceled-warmth"
            }
        },
        Some(GestureEvent::Canceled { reason, .. }) => match reason {
            CancelReason::Canceled => "canceled",
            CancelReason::StationaryTimeout => "canceled-timeout",
            CancelReason::TransportError => "canceled-error",
            CancelReason::UnrecognizedMotion => "canceled-motion",
            CancelReason::ConflictingContact => "canceled-conflict",
        },
    }
}

fn touch_phase_name(phase: RecognizerPhase) -> &'static str {
    match phase {
        RecognizerPhase::Idle => "idle",
        RecognizerPhase::Tracking => "tracking",
        RecognizerPhase::Sliding(EdgeSide::Left) => "sliding-left",
        RecognizerPhase::Sliding(EdgeSide::Right) => "sliding-right",
        RecognizerPhase::Sliding(EdgeSide::BrightnessTrack) => "sliding-brightness-track",
        RecognizerPhase::Sliding(EdgeSide::WarmthTrack) => "sliding-warmth-track",
        RecognizerPhase::Consumed => "consumed",
        RecognizerPhase::Stale => "stale",
    }
}

fn parse_sync_event(kind: &str, step: &Step) -> Result<SyncEvent, String> {
    match kind {
        "Connecting" | "connecting" => Ok(SyncEvent::Connecting),
        "Connected" | "connected" => Ok(SyncEvent::Connected(step.ip.unwrap_or([192, 168, 1, 2]))),
        // The fixed demo PSK stands in for the per-session one the
        // firmware mints, so the join QR renders deterministically for
        // the goldens.
        "PortalUp" | "portal-up" => Ok(SyncEvent::PortalUp(
            app_core::PortalPsk::EMULATOR_DEMO,
            app_core::PortalSsid::EMULATOR_DEMO,
        )),
        "HotspotUp" | "hotspot-up" => Ok(SyncEvent::HotspotUp(
            app_core::PortalPsk::EMULATOR_DEMO,
            app_core::PortalSsid::EMULATOR_DEMO,
        )),
        "Serving" | "serving" => Ok(SyncEvent::Serving(app_core::ShelfAddress::demo(
            step.ip.unwrap_or([192, 168, 0, 233]),
        ))),
        "FirmwareReady" | "firmware-ready" => Ok(SyncEvent::FirmwareReady(Some([0, 12, 0]))),
        "NetworkSaved" | "network-saved" => Ok(SyncEvent::NetworkSaved(
            app_core::WifiSsid::new(step.ssid.as_deref().unwrap_or("HOME-WIFI"))
                .ok_or_else(|| "bad ssid".to_string())?,
        )),
        "CredentialsSaved" | "credentials-saved" => Ok(SyncEvent::CredentialsSaved(
            app_core::WifiSsid::new(step.ssid.as_deref().unwrap_or("HOME-WIFI"))
                .ok_or_else(|| "bad ssid".to_string())?,
        )),
        // No default: `SyncError` has no variant a scenario could mean
        // without saying, and the one this used to fall back to was removed.
        "Failed" | "failed" => Ok(SyncEvent::Failed(parse_sync_error(
            step.error
                .as_deref()
                .ok_or("a Failed step names its error: radio, join, dhcp or storage")?,
        )?)),
        _ => Err(format!("unknown sync event: {kind}")),
    }
}

fn parse_sync_error(value: &str) -> Result<SyncError, String> {
    match value {
        "radio" => Ok(SyncError::RadioInit),
        "join" => Ok(SyncError::Join),
        "dhcp" => Ok(SyncError::Dhcp),
        "storage" => Ok(SyncError::Storage),
        _ => Err(format!("unknown sync error: {value}")),
    }
}

fn sync_status_name(status: SyncStatus) -> &'static str {
    match status {
        SyncStatus::NotConfigured => "not-configured",
        SyncStatus::Idle => "idle",
        SyncStatus::ForgetPending => "forget-pending",
        SyncStatus::Starting => "starting",
        SyncStatus::StartingHotspot => "starting-hotspot",
        SyncStatus::Connecting => "connecting",
        SyncStatus::Connected(_) => "connected",
        SyncStatus::PortalUp(..) => "portal-up",
        SyncStatus::HotspotUp(..) => "hotspot-up",
        SyncStatus::Serving(..) => "serving",
        SyncStatus::FirmwareReady { .. } => "firmware-ready",
        SyncStatus::InstallingFirmware(_) => "installing-firmware",
        SyncStatus::ServingError(..) => "serving-error",
        SyncStatus::CredentialsSaved => "credentials-saved",
        SyncStatus::Error(_) => "error",
    }
}

/// `browse_epoch` is the position generation the state holds, which a
/// scripted listing names: the emulated card has one position to be in.
fn parse_library_event(
    kind: &str,
    step: &Step,
    browse_epoch: u32,
    pending_reader: Option<(u32, u16)>,
) -> Result<LibraryEvent, String> {
    match kind {
        "Scanned" | "scanned" => Ok(LibraryEvent::Scanned {
            count: step.count.unwrap_or(0),
            // The emulated card has no catalog to reorder, so every scripted
            // scan reports the same epoch; nothing here can go stale.
            catalog_epoch: 1,
        }),
        "Loaded" | "loaded" => {
            let book_id = step.book_id.unwrap_or(2);
            let request_tag = step.request_tag.unwrap_or(match pending_reader {
                Some((jb, tag)) if jb == book_id => tag,
                _ => 0,
            });
            let mut chapter_pages = [0u16; app_core::MAX_SD_CHAPTERS];
            if let Some(pages) = &step.chapter_pages {
                if pages.len() > app_core::MAX_SD_CHAPTERS {
                    return Err(format!(
                        "chapter_pages length {} exceeds MAX_SD_CHAPTERS ({})",
                        pages.len(),
                        app_core::MAX_SD_CHAPTERS
                    ));
                }
                chapter_pages[..pages.len()].copy_from_slice(pages);
            }
            let mut chapter_subsections = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
            if let Some(subs) = &step.chapter_subsections {
                for &idx in subs {
                    let idx = usize::from(idx);
                    if idx >= app_core::MAX_SD_CHAPTER_SUBSECTIONS {
                        return Err(format!(
                            "chapter_subsections index {idx} exceeds MAX_SD_CHAPTER_SUBSECTIONS ({})",
                            app_core::MAX_SD_CHAPTER_SUBSECTIONS
                        ));
                    }
                    chapter_subsections[idx / 8] |= 1 << (idx % 8);
                }
            }
            Ok(LibraryEvent::Loaded {
                book_id,
                pages: step.pages.unwrap_or(1),
                complete: step.complete.unwrap_or(true),
                chapters: step.chapters.unwrap_or(1),
                current_chapter: step.chapter.unwrap_or(0),
                chapter_pages,
                chapter_subsections,
                // A scenario that names a page stands in for a resume or a chapter
                // jump, where the storage task picks where the reader lands;
                // otherwise the scripted state's own page stands.
                position: step.page,
                // A scripted load stands for one that read a section: scenarios are
                // written to put a frame on the panel, and the RAM-hit answer is
                // the one that deliberately does not.
                text_replaced: true,
                request_tag,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            })
        }
        "ChapterPage" | "chapter-page" | "chapter_page" => Ok(LibraryEvent::ChapterPage {
            book_id: step.book_id.unwrap_or(2),
            chapter: step.chapter.unwrap_or(0),
            page: step.page.unwrap_or(0),
        }),
        "FolderListed" | "folder-listed" | "folder_listed" => Ok(LibraryEvent::FolderListed {
            // A scripted listing always answers the scenario, never a press
            // that is still out; the app has nothing in flight here.
            request_id: None,
            // The emulated card has one position to be in, so every scripted
            // listing names the generation the state is already holding. A
            // fixed 0 read as a newer scan once any `Scanned` had moved the
            // state on, and ended a pick a `hold_storage` scenario held.
            browse_epoch,
            depth: step.depth.unwrap_or(0),
            count: step.count.unwrap_or(0),
            // A listing cannot hold more books than rows, which is what
            // `reader_cache::browse::list_here` guarantees on the device.
            books: step
                .books
                .unwrap_or_else(|| step.count.unwrap_or(0))
                .min(step.count.unwrap_or(0)),
            selection: step.selection.unwrap_or(0),
        }),
        _ => Err(format!("unknown library event: {kind}")),
    }
}

fn parse_button(value: &str) -> Result<Button, String> {
    match value {
        "Power" | "power" => Ok(Button::Power),
        "Back" | "back" => Ok(Button::Back),
        "Confirm" | "confirm" | "Ok" | "ok" => Ok(Button::Confirm),
        "Previous" | "previous" | "prev" => Ok(Button::Previous),
        "Next" | "next" => Ok(Button::Next),
        "PagePrevious" | "page-previous" | "page-prev" => Ok(Button::PagePrevious),
        "PageNext" | "page-next" => Ok(Button::PageNext),
        _ => Err(format!("unknown button: {value}")),
    }
}

fn parse_view(value: &str) -> Result<AppView, String> {
    match value {
        "Home" | "home" => Ok(AppView::Home),
        "Library" | "library" => Ok(AppView::Library),
        "Reading" | "reading" => Ok(AppView::Reading),
        "Chapters" | "chapters" => Ok(AppView::Chapters),
        "Wireless" | "wireless" | "Sync" | "sync" => Ok(AppView::Wireless),
        "Settings" | "settings" => Ok(AppView::Settings),
        _ => Err(format!("unknown view: {value}")),
    }
}

fn parse_orientation(value: &str) -> Result<DisplayOrientation, String> {
    match value {
        "LandscapeButtonsBottom" | "landscape-bottom" => {
            Ok(DisplayOrientation::LandscapeButtonsBottom)
        }
        "LandscapeButtonsTop" | "landscape-top" => Ok(DisplayOrientation::LandscapeButtonsTop),
        "PortraitButtonsLeft" | "portrait-left" => Ok(DisplayOrientation::PortraitButtonsLeft),
        "PortraitButtonsRight" | "portrait-right" => Ok(DisplayOrientation::PortraitButtonsRight),
        _ => Err(format!("unknown orientation: {value}")),
    }
}

fn parse_front_buttons(value: &str) -> Result<FrontButtons, String> {
    match value {
        "PagesRight" | "pages-right" => Ok(FrontButtons::PagesRight),
        "PagesLeft" | "pages-left" => Ok(FrontButtons::PagesLeft),
        _ => Err(format!("unknown front buttons: {value}")),
    }
}

fn parse_refresh_policy(value: &str) -> Result<RefreshPolicy, String> {
    match value {
        "FastOnly" | "fast" => Ok(RefreshPolicy::FastOnly),
        "FullOnWake" | "wake" => Ok(RefreshPolicy::FullOnWake),
        "FullEveryTen" | "ten" => Ok(RefreshPolicy::FullEveryTen),
        _ => Err(format!("unknown refresh policy: {value}")),
    }
}

fn parse_font_size(value: &str) -> Result<display::font::FontSize, String> {
    match value {
        "Small" | "small" => Ok(display::font::FontSize::Small),
        "Medium" | "medium" => Ok(display::font::FontSize::Medium),
        "Large" | "large" => Ok(display::font::FontSize::Large),
        _ => Err(format!("unknown font size: {value}")),
    }
}

fn parse_line_spacing(value: &str) -> Result<display::font::LineSpacing, String> {
    match value {
        "Compact" | "compact" => Ok(display::font::LineSpacing::Compact),
        "Normal" | "normal" => Ok(display::font::LineSpacing::Normal),
        "Relaxed" | "relaxed" => Ok(display::font::LineSpacing::Relaxed),
        _ => Err(format!("unknown line spacing: {value}")),
    }
}

fn parse_font_weight(value: &str) -> Result<display::font::FontWeight, String> {
    match value {
        "Normal" | "normal" => Ok(display::font::FontWeight::Normal),
        "Heavy" | "heavy" => Ok(display::font::FontWeight::Heavy),
        _ => Err(format!("unknown font weight: {value}")),
    }
}

fn parse_alignment(value: &str) -> Result<display::font::Alignment, String> {
    match value {
        "Justified" | "justified" => Ok(display::font::Alignment::Justified),
        "Left" | "left" => Ok(display::font::Alignment::Left),
        _ => Err(format!("unknown alignment: {value}")),
    }
}

fn parse_margins(value: &str) -> Result<display::font::Margins, String> {
    match value {
        "Narrow" | "narrow" => Ok(display::font::Margins::Narrow),
        "Book" | "book" => Ok(display::font::Margins::Book),
        "Wide" | "wide" => Ok(display::font::Margins::Wide),
        _ => Err(format!("unknown margins: {value}")),
    }
}

fn parse_image_mode(value: &str) -> Result<app_core::ImageMode, String> {
    match value {
        "Display" | "display" => Ok(app_core::ImageMode::Display),
        "Placeholder" | "placeholder" => Ok(app_core::ImageMode::Placeholder),
        "Suppress" | "suppress" => Ok(app_core::ImageMode::Suppress),
        _ => Err(format!("unknown image mode: {value}")),
    }
}

fn parse_font_family(value: &str) -> Result<display::font::FontFamily, String> {
    match value {
        "Literata" | "literata" => Ok(display::font::FontFamily::Literata),
        "Merriweather" | "merriweather" => Ok(display::font::FontFamily::Merriweather),
        "Custom" | "custom" => Ok(display::font::FontFamily::Custom),
        _ => Err(format!("unknown font family: {value}")),
    }
}

fn parse_refresh_mode(value: &str) -> Result<RefreshMode, String> {
    match value {
        "Full" | "full" => Ok(RefreshMode::Full),
        "Fast" | "fast" => Ok(RefreshMode::Fast),
        "FastClean" | "fast-clean" | "fastclean" => Ok(RefreshMode::FastClean),
        "PowerDown" | "power-down" | "powerdown" => Ok(RefreshMode::PowerDown),
        _ => Err(format!("unknown refresh mode: {value}")),
    }
}

fn expect_eq<T: core::fmt::Debug + PartialEq>(
    name: &str,
    expected: T,
    actual: T,
) -> Result<(), String> {
    if expected == actual {
        Ok(())
    } else {
        Err(format!("expected {name} {expected:?}, got {actual:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario(text: &str) -> Scenario {
        toml::from_str(text).expect("scenario parses")
    }

    /// A scripted listing names the generation the state holds, so while a
    /// held pick is out it is not taken for a newer scan and the wait stays.
    #[test]
    fn a_scripted_listing_does_not_end_a_held_pick() {
        let mut emu = Emulator::boot(None);
        scenario(
            r#"
            hold_storage = true
            [[steps]]
            button = "Back"
            [[steps]]
            library = "Scanned"
            count = 3
            [[steps]]
            button = "Confirm"
            [[steps]]
            library = "FolderListed"
            count = 3
            "#,
        )
        .run(&mut emu)
        .expect("runs");
        assert!(
            emu.state().library_browse.request_id().is_some(),
            "the pick is still held"
        );
        assert_eq!(emu.state().library_browse_epoch, 1);
    }

    /// A failed sync step says which failure it stands for.
    #[test]
    fn a_failed_sync_step_without_an_error_says_what_to_name() {
        let mut emu = Emulator::boot(None);
        let error = scenario(
            r#"
            [[steps]]
            sync = "Failed"
            "#,
        )
        .run(&mut emu)
        .expect_err("refused");
        assert!(error.contains("names its error"), "{error}");
    }

    #[test]
    fn advance_ms_only_step_ticks_and_enforces_step_expectations() {
        let mut emu = Emulator::boot(None);
        scenario(
            r#"
            [[steps]]
            touch = "down"
            x = 200
            y = 200
            at_ms = 1000
            target = [150, 150, 120, 120]
            [[steps]]
            advance_ms = 450
            expect_last_gesture = "hold"
            expect_touch_phase = "consumed"
            "#,
        )
        .run(&mut emu)
        .expect("advance_ms ticks and sees hold/consumed");

        let mut emu_bad = Emulator::boot(None);
        let err = scenario(
            r#"
            [[steps]]
            touch = "down"
            x = 200
            y = 200
            at_ms = 1000
            target = [150, 150, 120, 120]
            [[steps]]
            advance_ms = 450
            expect_last_gesture = "tap"
            "#,
        )
        .run(&mut emu_bad)
        .expect_err("step expectation must reject tap when hold fired");
        assert!(err.contains("step expected last_gesture"), "{err}");
    }

    #[test]
    fn touch_hub_sd_jump_settled_by_scripted_loaded() {
        fn tap_coords(emu: &Emulator, action: app_core::touch::UiAction) -> (u16, u16) {
            let bounds = emu
                .displayed_hit_map()
                .targets()
                .iter()
                .find(|t| t.tap == Some(action))
                .unwrap_or_else(|| panic!("missing tap target {action:?}"))
                .bounds;
            (bounds.x + bounds.w / 2, bounds.y + bounds.h / 2)
        }

        fn run_and_assert(emu: &mut Emulator, toml: &str, label: &str) {
            let sc = scenario(toml);
            sc.run(emu)
                .unwrap_or_else(|e| panic!("{label} run failed: {e}"));
            sc.assert(emu)
                .unwrap_or_else(|e| panic!("{label} assert failed: {e}"));
        }

        let mut emu = Emulator::boot_with_options(None, app_core::UiInputModel::TouchFirst, false);
        run_and_assert(
            &mut emu,
            r#"
            [[steps]]
            home_tap = true
            [[steps]]
            library = "Scanned"
            count = 1
            [expect]
            view = "Home"
            library_count = 1
            "#,
            "scan SD book",
        );

        let (lx, ly) = tap_coords(&emu, app_core::touch::UiAction::OpenView(AppView::Library));
        run_and_assert(
            &mut emu,
            &format!(
                r#"
                [[steps]]
                touch = "down"
                x = {lx}
                y = {ly}
                at_ms = 100
                [[steps]]
                touch = "up"
                x = {lx}
                y = {ly}
                at_ms = 130
                [expect]
                view = "Library"
                "#
            ),
            "open Library",
        );

        let (rx, ry) = tap_coords(
            &emu,
            app_core::touch::UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        run_and_assert(
            &mut emu,
            &format!(
                r#"
                [[steps]]
                touch = "down"
                x = {rx}
                y = {ry}
                at_ms = 250
                [[steps]]
                touch = "up"
                x = {rx}
                y = {ry}
                at_ms = 280
                [[steps]]
                library = "Loaded"
                book_id = 2
                pages = 12
                chapters = 4
                chapter = 0
                page = 0
                [expect]
                view = "Reading"
                book_id = 2
                chapter = 0
                page = 0
                "#
            ),
            "open SD book",
        );

        let (hx, hy) = tap_coords(
            &emu,
            app_core::touch::UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        run_and_assert(
            &mut emu,
            &format!(
                r#"
                [[steps]]
                touch = "down"
                x = {hx}
                y = {hy}
                at_ms = 400
                [[steps]]
                touch = "up"
                x = {hx}
                y = {hy}
                at_ms = 430
                [expect]
                reading_overlay = "touch-hub"
                "#
            ),
            "open TouchHub",
        );

        let hub_before = emu.refresh_count();
        let (nx, ny) = tap_coords(&emu, app_core::touch::UiAction::ChapterNext);
        run_and_assert(
            &mut emu,
            &format!(
                r#"
                [[steps]]
                touch = "down"
                x = {nx}
                y = {ny}
                at_ms = 600
                [[steps]]
                touch = "up"
                x = {nx}
                y = {ny}
                at_ms = 630
                [expect]
                pending_storage = "JumpChapter"
                refresh_count = {hub_before}
                "#
            ),
            "dispatch TouchHub ChapterNext",
        );
        assert!(emu.touch_open_pending());

        // Explicit request_tag = 0 simulates a stale same-book Loaded reply and must leave the jump pending.
        run_and_assert(
            &mut emu,
            &format!(
                r#"
                [[steps]]
                library = "Loaded"
                book_id = 2
                pages = 12
                chapters = 4
                chapter = 0
                page = 0
                request_tag = 0
                [expect]
                refresh_count = {hub_before}
                "#
            ),
            "stale request_tag=0 Loaded keeps jump pending",
        );
        assert!(emu.touch_open_pending());

        // Omitting request_tag infers the active jump's tag and settles cleanly.
        let after = hub_before + 1;
        run_and_assert(
            &mut emu,
            &format!(
                r#"
                [[steps]]
                library = "Loaded"
                book_id = 2
                pages = 12
                chapters = 4
                chapter = 1
                page = 3
                [expect]
                view = "Reading"
                chapter = 1
                page = 3
                reading_overlay = "none"
                refresh_count = {after}
                "#
            ),
            "scripted Loaded settles TouchHub jump",
        );
        assert!(!emu.touch_open_pending());

        // Subsequent tap reopens TouchHub cleanly (hold released).
        run_and_assert(
            &mut emu,
            &format!(
                r#"
                [[steps]]
                touch = "down"
                x = {hx}
                y = {hy}
                at_ms = 800
                [[steps]]
                touch = "up"
                x = {hx}
                y = {hy}
                at_ms = 830
                [expect]
                reading_overlay = "touch-hub"
                "#
            ),
            "reopen TouchHub after hold release",
        );
    }
}
