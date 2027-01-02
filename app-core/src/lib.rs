#![no_std]
#![forbid(unsafe_code)]

use display::epd::RefreshMode;
use display::font::{
    Alignment, FontFamily, FontSize, FontWeight, LineSpacing, Margins, TypeSettings,
};

/// The evening warmth schedule and the byte its settings are saved in.
pub mod auto_warmth;
/// The X4's battery estimate: an ADC voltage filtered and mapped to a charge.
pub mod battery;
/// Where the reader is in the library's folder tree.
pub mod browse;
/// The resistive button ladders, shared by the input task and the boot-time
/// recovery-combo check.
pub mod buttons;
/// The storage/display task's command loop, as sequences a host test can drive.
pub mod storage_loop;
/// Pure single-contact touch gesture recognizer shared by firmware and emulators.
pub mod touch;

pub use auto_warmth::{AutoWarmth, AutoWarmthField, AUTO_WARMTH_MORNING_HOUR};

pub const SETTINGS_ITEMS: u8 = 10;
pub const SETTINGS_ITEMS_WITH_FRONTLIGHT: u8 = 12;

/// Discrete frontlight brightness percentages cycled on row 10 of Settings
/// when the board provides a frontlight.
pub const FRONTLIGHT_LEVELS: [u8; 6] = [0, 10, 25, 50, 75, 100];
/// Brightness percentage used when toggling the frontlight on from `0` if no
/// prior non-zero level has been remembered in this session.
pub const DEFAULT_FRONTLIGHT_TOGGLE_BRIGHTNESS: u8 = 25;
/// Discrete frontlight warmth percentages cycled on row 11 of Settings
/// when the board provides a frontlight (`0` = cool, `100` = warm).
pub const FRONTLIGHT_WARMTHS: [u8; 5] = [0, 25, 50, 75, 100];
/// The reader hub's minus and plus buttons move brightness and warmth to the
/// next multiple of this many percent. A track sets any whole percent.
pub const LIGHT_BUTTON_STEP: u8 = 10;

pub const fn settings_item_count(frontlight_available: bool) -> u8 {
    if frontlight_available {
        SETTINGS_ITEMS_WITH_FRONTLIGHT
    } else {
        SETTINGS_ITEMS
    }
}

/// Number of Library rows that fit on screen in portrait vs landscape.
pub const fn library_visible_rows(portrait: bool) -> usize {
    if portrait {
        10
    } else {
        6
    }
}

/// Number of Contents rows that fit on screen in portrait vs landscape.
pub const fn toc_visible_rows(portrait: bool) -> usize {
    if portrait {
        15
    } else {
        9
    }
}

/// Number of Settings rows that fit on screen in portrait vs landscape.
pub const fn settings_visible_rows(portrait: bool, frontlight_available: bool) -> usize {
    if portrait {
        settings_item_count_for_model(frontlight_available, false) as usize
    } else {
        8
    }
}

/// First visible list index that keeps `selection` on screen within a `rows`-high window.
pub const fn list_scroll_start(selection: usize, total: usize, rows: usize) -> usize {
    let start = if selection >= rows {
        selection + 1 - rows
    } else {
        0
    };
    let max_start = total.saturating_sub(rows);
    if start < max_start {
        start
    } else {
        max_start
    }
}

/// Number of Library rows shown per aligned page under [`UiInputModel::TouchFirst`].
pub const fn touch_library_visible_rows(portrait: bool) -> usize {
    if portrait {
        11
    } else {
        6
    }
}

/// Number of Contents rows shown per aligned page under [`UiInputModel::TouchFirst`].
pub const fn touch_toc_visible_rows(portrait: bool) -> usize {
    if portrait {
        11
    } else {
        6
    }
}

/// The most rows the `TouchFirst` Settings list holds at its roomy spacing
/// with a whole number of pages either way up: one portrait page, two
/// landscape ones.
pub const TOUCH_SETTINGS_ROOMY_ROWS: usize = 10;

/// Number of Settings rows shown per aligned page under [`UiInputModel::TouchFirst`].
/// A list longer than [`TOUCH_SETTINGS_ROOMY_ROWS`] closes up its rows to
/// seat one more per page, which keeps the page counts where they were.
pub const fn touch_settings_visible_rows(portrait: bool, total_rows: usize) -> usize {
    let roomy = if portrait { 10 } else { 5 };
    if total_rows > TOUCH_SETTINGS_ROOMY_ROWS {
        roomy + 1
    } else {
        roomy
    }
}

/// Number of settings offered by the selected interaction model.
pub const fn settings_item_count_for_model(frontlight_available: bool, touch_first: bool) -> u8 {
    if touch_first {
        settings_item_count(frontlight_available) - 2
    } else {
        // The key boards end their list with the Key sheet row.
        settings_item_count(frontlight_available) + 1
    }
}

/// The stable index of the Key sheet setting. Only the key boards list it,
/// as their last row.
pub const SETTING_KEY_SHEET: usize = 12;

/// Map a displayed Settings row of a key board to its stable index. The
/// last row is the Key sheet, whether or not light rows come before it.
pub const fn bezel_settings_row_index(row: usize, frontlight_available: bool) -> usize {
    if row == settings_item_count(frontlight_available) as usize {
        SETTING_KEY_SHEET
    } else {
        row
    }
}

/// Map a displayed Settings row to its stable legacy/semantic key index.
/// TouchFirst omits Front buttons without renumbering the persisted settings.
/// It omits Margins too: its Type sheet has them, and its portrait list is
/// full without them.
pub const fn settings_row_index(row: usize, touch_first: bool) -> usize {
    if touch_first && row >= 8 {
        row + 2
    } else if touch_first && row >= 7 {
        row + 1
    } else {
        row
    }
}

/// Move to the same row on an adjacent page, clamping a short final page.
/// A held key stops on the terminal page, while short presses still wrap.
fn bezel_repeat_index(selection: usize, total: usize, rows: usize, forward: bool) -> usize {
    if selection >= total {
        return selection;
    }
    let start = aligned_page_start(selection, total, rows);
    let target = if forward {
        step_page_next(start, total, rows)
    } else {
        step_page_prev(start, total, rows)
    };
    if target == start {
        selection
    } else {
        (target + (selection - start)).min(total - 1)
    }
}

/// Snap `anchor` to the aligned `rows`-sized page boundary inside `0..total`.
pub const fn aligned_page_start(anchor: usize, total: usize, rows: usize) -> usize {
    if total == 0 || rows == 0 {
        return 0;
    }
    let clamped = if anchor < total { anchor } else { total - 1 };
    (clamped / rows) * rows
}

/// Starting visible ordinal for a BezelKeys Contents viewport.
///
/// Normally snaps to an aligned `rows`-sized page containing `selection`.
/// When `selection` is an expanded parent with `expanded_children > 0`,
/// shifts down just enough to reveal its children (up to `rows - 1` so the
/// selected parent stays visible).
pub const fn toc_scroll_start_with_children(
    selection: usize,
    total: usize,
    rows: usize,
    expanded_children: usize,
) -> usize {
    let base = aligned_page_start(selection, total, rows);
    if expanded_children == 0 || total == 0 || rows <= 1 {
        return base;
    }
    let clamped = if selection < total {
        selection
    } else {
        total - 1
    };
    let reveal_children = if expanded_children < rows - 1 {
        expanded_children
    } else {
        rows - 1
    };
    let last_wanted = clamped + reveal_children;
    let last_clamped = if last_wanted < total {
        last_wanted
    } else {
        total - 1
    };
    let min_start = (last_clamped + 1).saturating_sub(rows);
    if min_start > base {
        min_start
    } else {
        base
    }
}

/// Return the start and actual row count of the BezelKeys Contents page.
/// The expanded branch anchors the shifted page for as long as it is open.
/// Keep earlier pages aligned, shortening the page just before the shifted
/// one if necessary. Subsequent pages follow the shifted boundary, so moving
/// within any displayed page does not change its rows.
/// The branch tuple contains its visible parent ordinal and child count.
pub fn bezel_toc_viewport(
    selection: usize,
    total: usize,
    rows: usize,
    expanded_branch: Option<(usize, usize)>,
) -> (usize, usize) {
    if total == 0 || rows == 0 {
        return (0, 0);
    }
    let selection = selection.min(total - 1);
    let anchor = expanded_branch
        .map(|(parent, children)| toc_scroll_start_with_children(parent, total, rows, children))
        .unwrap_or(0);
    if selection < anchor {
        let start = aligned_page_start(selection, total, rows);
        return (start, rows.min(anchor - start));
    }
    let start = anchor + aligned_page_start(selection - anchor, total - anchor, rows);
    (start, rows.min(total - start))
}

fn bezel_toc_repeat_index(
    selection: usize,
    total: usize,
    rows: usize,
    expanded_branch: Option<(usize, usize)>,
    forward: bool,
) -> usize {
    if selection >= total || rows == 0 {
        return selection;
    }
    let (start, len) = bezel_toc_viewport(selection, total, rows, expanded_branch);
    let adjacent = if forward {
        if start + len >= total {
            return selection;
        }
        start + len
    } else if start > 0 {
        start - 1
    } else {
        return selection;
    };
    let (target, target_len) = bezel_toc_viewport(adjacent, total, rows, expanded_branch);
    target + (selection - start).min(target_len - 1)
}

/// Clamp `start` to a valid aligned `rows`-sized page boundary inside `0..total`.
pub const fn clamp_page_start(start: usize, total: usize, rows: usize) -> usize {
    if total == 0 || rows == 0 {
        return 0;
    }
    let last_start = ((total - 1) / rows) * rows;
    let aligned = (start / rows) * rows;
    if aligned < last_start {
        aligned
    } else {
        last_start
    }
}

/// Advance to the next `rows`-sized page without wrapping past the end.
pub const fn step_page_next(start: usize, total: usize, rows: usize) -> usize {
    let current = clamp_page_start(start, total, rows);
    let next = current.saturating_add(rows);
    if next < total {
        next
    } else {
        current
    }
}

/// Retreat to the previous `rows`-sized page without wrapping before 0.
pub const fn step_page_prev(start: usize, total: usize, rows: usize) -> usize {
    let current = clamp_page_start(start, total, rows);
    current.saturating_sub(rows)
}

/// One-based `(page, page_count)` indicator for an aligned list viewport.
pub const fn viewport_page_info(start: usize, total: usize, rows: usize) -> (u16, u16) {
    if total == 0 || rows == 0 {
        return (1, 1);
    }
    let page_count = (total - 1) / rows + 1;
    let clamped = clamp_page_start(start, total, rows);
    let page = clamped / rows + 1;
    (page as u16, page_count as u16)
}

fn next_step(current: u8, steps: &[u8]) -> u8 {
    let mut i = 0;
    while i < steps.len() {
        if current < steps[i] {
            return steps[i];
        }
        if current == steps[i] {
            return steps[(i + 1) % steps.len()];
        }
        i += 1;
    }
    steps[0]
}

/// The step below `current`, wrapping from the lowest to the highest. A
/// value between two steps moves down to the lower one.
fn previous_step(current: u8, steps: &[u8]) -> u8 {
    let mut i = steps.len();
    while i > 0 {
        i -= 1;
        if current > steps[i] {
            return steps[i];
        }
    }
    steps[steps.len() - 1]
}

pub const MAX_SD_CHAPTERS: usize = 128;
pub const MAX_SD_CHAPTER_SUBSECTIONS: usize = 1024;
pub const FIRST_SD_BOOK_ID: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderSource {
    BuiltIn { book_id: u32 },
    Sd { index: u16 },
}

impl ReaderSource {
    pub fn from_book_id(book_id: u32) -> Self {
        if book_id >= FIRST_SD_BOOK_ID {
            Self::Sd {
                index: book_id
                    .saturating_sub(FIRST_SD_BOOK_ID)
                    .min(u16::MAX as u32) as u16,
            }
        } else {
            Self::BuiltIn { book_id }
        }
    }

    pub const fn sd(index: u16) -> Self {
        Self::Sd { index }
    }

    pub const fn book_id(self) -> u32 {
        match self {
            Self::BuiltIn { book_id } => book_id,
            Self::Sd { index } => FIRST_SD_BOOK_ID + index as u32,
        }
    }

    pub const fn sd_index(self) -> Option<u16> {
        match self {
            Self::BuiltIn { .. } => None,
            Self::Sd { index } => Some(index),
        }
    }

    pub const fn is_sd(self) -> bool {
        matches!(self, Self::Sd { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Power,
    Back,
    Confirm,
    Previous,
    Next,
    PagePrevious,
    PageNext,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Sample {
        button: Option<Button>,
        battery_percent: u8,
    },
    /// A raw physical key still held after the input task's repeat delay.
    ButtonRepeat { button: Button, battery_percent: u8 },
    /// Frame-fenced touchscreen action routed from renderer hit-map metadata.
    #[cfg(feature = "touch-ui")]
    Touch {
        action: touch::UiAction,
        frame_epoch: u32,
    },
    /// Shortcut event (for example double-tapping the capacitive Home key)
    /// that toggles the board frontlight between `0` and its remembered
    /// non-zero brightness.
    ToggleFrontlight { battery_percent: u8 },
    /// Single capacitive Home tap in `TouchFirst` mode, routed by screen context.
    #[cfg(feature = "touch-ui")]
    HomeTap { battery_percent: u8 },
    /// The idle time ran out over a type choice that waits in the Type sheet.
    /// The app task closes the sheet for it, unless there is activity newer
    /// than `activity`. It is not a press, so it does not count as activity.
    #[cfg(feature = "touch-ui")]
    IdleTimeout { activity: u32 },
}

impl InputEvent {
    pub const fn button(button: Button) -> Self {
        Self::Sample {
            button: Some(button),
            battery_percent: 77,
        }
    }

    #[cfg(feature = "touch-ui")]
    pub const fn home_tap(battery_percent: u8) -> Self {
        Self::HomeTap { battery_percent }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderKind {
    Boot,
    Page,
    Battery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayOrientation {
    LandscapeButtonsBottom,
    LandscapeButtonsTop,
    PortraitButtonsLeft,
    PortraitButtonsRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppView {
    Home,
    Library,
    Reading,
    Chapters,
    Wireless,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomeAction {
    Read,
    Files,
    Wireless,
    Settings,
}

/// Where the front page-turn pair sits. The front row is two pairs —
/// back/confirm and previous/next. `PagesLeft` exchanges the pairs whole,
/// keeping each pair's internal order, for readers whose thumb rests on
/// the other end of the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontButtons {
    PagesRight,
    PagesLeft,
}

/// What Back and Confirm do on a portrait reading page of a key board.
/// Landscape acts on the first press either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingKeys {
    /// The first press raises the key sheet and the second acts.
    Sheet,
    /// The first press acts: Back goes Home and Confirm opens Contents.
    Direct,
}

/// The two front-key settings in one byte, as a frame carries them and as
/// they are saved: bit 0 puts the page pair on the left and bit 1 turns the
/// key sheet off. Firmware from before the Key sheet setting saved 0 or 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontKeys(u8);

impl FrontKeys {
    /// The settings a new reader starts with.
    pub const DEFAULT: Self = Self::new(FrontButtons::PagesRight, ReadingKeys::Sheet);

    pub const fn new(front_buttons: FrontButtons, reading_keys: ReadingKeys) -> Self {
        Self(front_buttons as u8 | (reading_keys as u8) << 1)
    }

    /// `None` for a byte no firmware writes.
    pub const fn from_u8(value: u8) -> Option<Self> {
        if value < 4 {
            Some(Self(value))
        } else {
            None
        }
    }

    pub const fn as_u8(self) -> u8 {
        self.0
    }

    pub const fn front_buttons(self) -> FrontButtons {
        if self.0 & 1 == 0 {
            FrontButtons::PagesRight
        } else {
            FrontButtons::PagesLeft
        }
    }

    pub const fn reading_keys(self) -> ReadingKeys {
        if self.0 & 2 == 0 {
            ReadingKeys::Sheet
        } else {
            ReadingKeys::Direct
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshPolicy {
    FastOnly,
    FullOnWake,
    FullEveryTen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ImageMode {
    #[default]
    Display = 0,
    Placeholder = 1,
    Suppress = 2,
}

pub const fn image_mode_from_u8(value: u8) -> Option<ImageMode> {
    match value {
        0 => Some(ImageMode::Display),
        1 => Some(ImageMode::Placeholder),
        2 => Some(ImageMode::Suppress),
        _ => None,
    }
}

pub const DEFAULT_FULL_REFRESH_INTERVAL: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshPlanner {
    screen_on: bool,
    fast_refreshes: u8,
    last_request: Option<RenderRequest>,
    fast_refresh_enabled: bool,
    full_refresh_interval: u8,
    panel_shows_sleep_screen: bool,
    sleep_frame_held: bool,
    /// A loading plate shares a book/view with the page that replaces it,
    /// but it still needs a clean refresh to avoid leaving plate ghosts.
    panel_shows_loading_plate: bool,
    /// The frame on the glass shows a picture: an image block, a halftone
    /// field large enough to ghost, not an image inside a line.
    last_showed_picture: bool,
    /// A boot indexing plate ran `FastClean` over the sleep screen before the
    /// user's refresh policy was restored. Keep the wake `Full` obligation
    /// until the first non-plate render honors or declines it.
    wake_full_pending: bool,
    /// True when `last_request` is a synthetic boot indexing plate rather than
    /// a real application frame, so sleep falls back to saved state instead of
    /// retaining the synthetic Library plate.
    last_is_boot_plate: bool,
    /// An application frame has reached the panel since boot or the last
    /// sleep. A failed flush forgets the glass but not this, so a catalog
    /// refresh after it is not mistaken for a boot scan.
    shown_app_frame: bool,
}

/// Per-scan display state. A failed shell flush must not turn the scan into
/// a boot scan merely because the planner no longer knows the glass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogRefreshProgress {
    boot_scan: bool,
    attempted: bool,
}

impl CatalogRefreshProgress {
    /// A boot scan is one with no frame to restore and no application frame
    /// shown yet. Unknown glass after a failed flush is not a boot.
    pub const fn new(initial_request: Option<RenderRequest>, planner: &RefreshPlanner) -> Self {
        Self {
            boot_scan: initial_request.is_none() && !planner.shown_app_frame,
            attempted: false,
        }
    }

    pub const fn boot_scan(&self) -> bool {
        self.boot_scan
    }

    pub const fn attempted(&self) -> bool {
        self.attempted
    }

    /// After a shell flush fails, stop painting until the normal render path
    /// can recover the panel. A real boot scan can retry its initial plate.
    pub fn next_frame(&mut self, planner: &RefreshPlanner, percent: u8) -> Option<RenderRequest> {
        let frame = if self.boot_scan && planner.last_request().is_none() {
            Some(planner.catalog_refresh_boot_frame(percent))
        } else {
            planner.catalog_refresh_progress_frame(percent)
        }?;
        self.attempted = true;
        Some(frame)
    }

    /// A changed Library catalog is repainted by the app using its new row
    /// addresses. Other views need a synthetic restore even if painting failed.
    pub fn restore_request(
        &self,
        original: Option<RenderRequest>,
        catalog_changed: bool,
    ) -> Option<RenderRequest> {
        original.filter(|request| {
            self.attempted && (request.view != AppView::Library || !catalog_changed)
        })
    }
}

impl Default for RefreshPlanner {
    fn default() -> Self {
        Self::new()
    }
}

impl RefreshPlanner {
    pub const fn new() -> Self {
        Self {
            screen_on: false,
            fast_refreshes: 0,
            last_request: None,
            fast_refresh_enabled: true,
            full_refresh_interval: DEFAULT_FULL_REFRESH_INTERVAL,
            panel_shows_sleep_screen: false,
            sleep_frame_held: false,
            panel_shows_loading_plate: false,
            last_showed_picture: false,
            wake_full_pending: false,
            last_is_boot_plate: false,
            shown_app_frame: false,
        }
    }

    pub const fn with_fast_refresh_enabled(mut self, enabled: bool) -> Self {
        self.fast_refresh_enabled = enabled;
        self
    }

    /// Seeds a fresh planner with the knowledge that the panel already shows
    /// a settled sleep screen. Its pixels are known, so the first wake paint
    /// takes a one-flicker `FastClean` rather than the deep `Full`, unless
    /// `FullOnWake` was requested. A matching digest cannot bypass that
    /// clean without risking sleep-screen ghosting. Only seed after a real
    /// deep-sleep wake and a successful sleep-frame flush; other resets or
    /// interrupted flushes require `Full`.
    pub const fn with_panel_shows_sleep_screen(mut self, shows_sleep_screen: bool) -> Self {
        self.panel_shows_sleep_screen = shows_sleep_screen;
        self
    }

    pub const fn screen_on(&self) -> bool {
        self.screen_on
    }

    pub const fn last_request(&self) -> Option<RenderRequest> {
        self.last_request
    }

    /// The last genuine application frame, excluding a synthetic boot
    /// indexing plate so sleep prefers saved reader context over it.
    pub const fn last_app_request(&self) -> Option<RenderRequest> {
        if self.last_is_boot_plate {
            None
        } else {
            self.last_request
        }
    }

    pub const fn shown_app_frame(&self) -> bool {
        self.shown_app_frame
    }

    /// Whether the panel shows the sleep screen and nothing has been drawn
    /// over it yet.
    pub const fn panel_shows_sleep_screen(&self) -> bool {
        self.panel_shows_sleep_screen
    }

    /// Whether the previous-frame buffer holds the sleep screen on the panel.
    pub const fn sleep_frame_held(&self) -> bool {
        self.sleep_frame_held
    }

    pub fn mode_for(&self, request: RenderRequest) -> RefreshMode {
        let Some(last) = self.last_request else {
            // Cold boot leaves unknown pixels on the panel, requiring the
            // deep Full waveform. After a successful sleep, the panel still
            // shows our known sleep screen; a one-flicker FastClean clears it
            // without leaving the sleep image ghosted over the new page.
            // FullOnWake intentionally retains the deep Full waveform.
            return if !self.fast_refresh_enabled
                || !self.panel_shows_sleep_screen
                || request.refresh_policy == RefreshPolicy::FullOnWake
            {
                RefreshMode::Full
            } else {
                RefreshMode::FastClean
            };
        };
        if !self.fast_refresh_enabled || !self.screen_on {
            return RefreshMode::Full;
        }
        if self.wake_full_pending && request.refresh_policy == RefreshPolicy::FullOnWake {
            return RefreshMode::Full;
        }
        // A type-settings or orientation change redraws whole text columns;
        // the clean pass avoids fast-diff ghosting across the page.
        if request.orientation != last.orientation
            || request.font_size != last.font_size
            || request.line_spacing != last.line_spacing
            || request.font_weight != last.font_weight
            || request.font_family != last.font_family
            || request.font_pack != last.font_pack
            || request.alignment != last.alignment
            || request.margins != last.margins
            || request.image_mode != last.image_mode
        {
            return RefreshMode::FastClean;
        }
        // A fast diff after a full-screen context change can leave the old
        // view, book, or loading plate visible. Clean irrespective of the
        // number of preceding fast turns.
        if request.view != last.view
            || request.book_id != last.book_id
            || self.panel_shows_loading_plate
            || Self::needs_clean_library_refresh(request, last)
        {
            return RefreshMode::FastClean;
        }
        if request.refresh_policy == RefreshPolicy::FullEveryTen
            && self.fast_refreshes >= self.full_refresh_interval
        {
            RefreshMode::FastClean
        } else {
            RefreshMode::Fast
        }
    }

    /// [`Self::mode_for`], for a frame that shows a picture (`shows_picture`,
    /// an image block) or follows one. A halftoned image is a field of isolated pixels: the
    /// one-flicker clean leaves the text it replaces ghosted over it, seen on
    /// the X3, so a frame that shows one takes the full refresh. The frame
    /// after it takes the clean, where the fast diff would leave ghosts of
    /// the halftone in the text. Policies that never fast-refresh are
    /// unchanged.
    pub fn mode_for_frame(&self, request: RenderRequest, shows_picture: bool) -> RefreshMode {
        let mode = self.mode_for(request);
        if shows_picture && mode != RefreshMode::Full {
            RefreshMode::Full
        } else if mode == RefreshMode::Fast && self.last_showed_picture {
            RefreshMode::FastClean
        } else {
            mode
        }
    }

    /// Returns the refresh mode for a Home that shows its book's cover. The cover is a picture,
    /// but Home takes [`Self::mode_for`]'s answer with or without one. The full refresh a picture
    /// page takes costs 1.7 s on the X3 where the clean costs 0.5 s, and Home is passed through.
    /// The one exception is a cover that arrives over a Home drawn without it, which cleans.
    pub fn mode_for_cover_frame(&self, request: RenderRequest) -> RefreshMode {
        let mode = self.mode_for(request);
        // The cover moves the whole layout, which a fast diff would leave
        // ghosted.
        if mode == RefreshMode::Fast && !self.last_showed_picture {
            RefreshMode::FastClean
        } else {
            mode
        }
    }

    /// Returns the mode for a hub repaint that changes only the light rows. Nothing else on
    /// the glass moves, so it skips the periodic clean and the rules for pictures. A drag
    /// repaints the rows about twice a second, and a clean in the middle would flash the page.
    pub fn mode_for_light_repaint(&self, request: RenderRequest) -> RefreshMode {
        let mut rested = *self;
        rested.fast_refreshes = 0;
        rested.mode_for(request)
    }

    /// The mode for a frame with gray text, given [`Self::mode_for_frame`]'s
    /// answer. Gray turns leave a residue that builds up, so every
    /// `full_refresh_interval` turns one cleans, whatever the refresh policy.
    pub fn mode_for_gray(&self, mode: RefreshMode) -> RefreshMode {
        if mode == RefreshMode::Fast && self.fast_refreshes >= self.full_refresh_interval {
            RefreshMode::FastClean
        } else {
            mode
        }
    }

    /// Returns the mode for a frame with gray text. A gray page after a picture page takes a
    /// normal turn, where [`Self::mode_for_frame`] asks for the clean. The gray clean inverts
    /// the whole page, and on the X4 Pro the normal turn left no ghost of the picture.
    pub fn mode_for_gray_frame(&self, request: RenderRequest, shows_picture: bool) -> RefreshMode {
        let mode = if shows_picture {
            self.mode_for_frame(request, true)
        } else {
            self.mode_for(request)
        };
        self.mode_for_gray(mode)
    }

    /// Whether the frame last recorded shows a picture.
    pub fn last_showed_picture(&self) -> bool {
        self.last_showed_picture
    }

    /// [`Self::record_render`], saying whether the frame shows a picture,
    /// for the next frame's [`Self::mode_for_frame`].
    pub fn record_render_showing(
        &mut self,
        request: RenderRequest,
        mode: RefreshMode,
        shows_picture: bool,
    ) {
        self.record_render_inner(request, mode, Some(shows_picture), false, false);
    }

    /// The frame a rescan's progress repaint draws: the rescan note on the
    /// glass, now reading `percent`. None unless the glass shows that note
    /// and the repaint is a fast refresh, or the one-flicker clean a
    /// FullEveryTen policy has come due for. A full waveform every two
    /// seconds would cost more than the number tells.
    pub fn rescan_progress_frame(&self, percent: u8) -> Option<RenderRequest> {
        let last = self.last_request?;
        if last.view != AppView::Library || !last.library_rescanning {
            return None;
        }
        if last.footer_percent.is_some_and(|shown| shown >= percent) {
            return None;
        }
        let frame = RenderRequest {
            footer_percent: Some(percent),
            ..last
        };
        // The due clean is let through: refusing it records nothing, so the
        // clean would stay due and refuse every later update too.
        matches!(
            self.mode_for(frame),
            RefreshMode::Fast | RefreshMode::FastClean
        )
        .then_some(frame)
    }

    /// The full-screen indexing plate shown when a boot-time `RefreshCatalog`
    /// runs long enough to report progress before the first normal render.
    ///
    /// Uses `FastOnly` so a deep-sleep wake with a known sleep screen takes
    /// `FastClean`, while a cold boot with unknown pixels still takes `Full`.
    pub fn catalog_refresh_boot_frame(&self, percent: u8) -> RenderRequest {
        RenderRequest {
            view: AppView::Library,
            orientation: DisplayOrientation::PortraitButtonsLeft,
            refresh_policy: RefreshPolicy::FastOnly,
            library_rescanning: true,
            footer_percent: Some(percent),
            ..ReaderState::boot().render_request(RenderKind::Page)
        }
    }

    /// The progress frame a `RefreshCatalog` scan draws over an active shell
    /// screen or an already-painted boot indexing plate. None while the panel
    /// is off, while showing a Reading page (whose text arena the scan
    /// borrows), when `percent` has not risen past what is shown, or when
    /// flushing would require a full waveform.
    pub fn catalog_refresh_progress_frame(&self, percent: u8) -> Option<RenderRequest> {
        let last = self.last_request?;
        if last.view == AppView::Reading {
            return None;
        }
        if last.library_rescanning && last.footer_percent.is_some_and(|shown| shown >= percent) {
            return None;
        }
        let frame = RenderRequest {
            library_rescanning: true,
            footer_percent: Some(percent),
            ..last
        };
        matches!(
            self.mode_for(frame),
            RefreshMode::Fast | RefreshMode::FastClean
        )
        .then_some(frame)
    }

    /// Mark the current panel contents as a transient plate so the next normal
    /// render takes at least `FastClean`, even if it lands on the same view.
    pub fn mark_loading_plate(&mut self) {
        if self.screen_on {
            self.panel_shows_loading_plate = true;
        }
    }

    /// The Reading frame a plate paints ahead of an open or extend: the frame
    /// on the glass, moved to `page` under `type_settings`. None until a frame
    /// has been shown.
    ///
    /// It keeps the build progress the glass shows, not the store's: a plate
    /// over the page in front of the reader has to stay byte-identical to it,
    /// or its skipped flush becomes a real one. Another view's or book's frame
    /// shows no rule of this book's to keep.
    pub fn reading_plate_frame(
        &self,
        book_id: u32,
        page: u32,
        type_settings: TypeSettings,
    ) -> Option<RenderRequest> {
        let last = self.last_request?;
        let footer_percent = last
            .footer_percent
            .filter(|_| last.view == AppView::Reading && last.book_id == book_id);
        Some(RenderRequest {
            view: AppView::Reading,
            book_id,
            page,
            reading_overlay: ReadingOverlay::None,
            font_size: type_settings.size,
            line_spacing: type_settings.spacing,
            font_weight: type_settings.weight,
            font_family: type_settings.family,
            font_pack: type_settings.pack,
            alignment: type_settings.alignment,
            margins: type_settings.margins,
            footer_percent,
            #[cfg(feature = "touch-ui")]
            touch_reading_hub: last
                .touch_reading_hub
                .with_type_sample(false)
                .with_relayout_pending(false)
                .with_book_unreadable(false),
            ..last
        })
    }

    pub fn record_render(&mut self, request: RenderRequest, mode: RefreshMode) {
        self.record_render_inner(request, mode, None, false, false);
    }

    /// Records a boot-time indexing plate rendered before the first genuine
    /// shell frame. Tracks boot-plate provenance explicitly so a later shell
    /// rescan overlay is never mistaken for a boot plate, and preserves an
    /// owed full-on-wake refresh until the first real render honors it.
    pub fn record_boot_plate(&mut self, request: RenderRequest, mode: RefreshMode) {
        let woke_on_boot_plate = self.last_request.is_none() && self.panel_shows_sleep_screen;
        let keep_wake_full =
            mode != RefreshMode::Full && (woke_on_boot_plate || self.wake_full_pending);
        self.record_render_inner(request, mode, Some(false), true, keep_wake_full);
    }

    fn record_render_inner(
        &mut self,
        request: RenderRequest,
        mode: RefreshMode,
        showed_picture: Option<bool>,
        is_boot_plate: bool,
        keep_wake_full: bool,
    ) {
        self.screen_on = true;
        self.last_request = Some(request);
        self.panel_shows_sleep_screen = false;
        self.sleep_frame_held = false;
        self.panel_shows_loading_plate = false;
        self.wake_full_pending = keep_wake_full;
        self.last_is_boot_plate = is_boot_plate;
        self.shown_app_frame |= !is_boot_plate;
        if let Some(shows_picture) = showed_picture {
            self.last_showed_picture = shows_picture;
        }
        if mode == RefreshMode::Fast {
            self.fast_refreshes = self.fast_refreshes.saturating_add(1);
        } else {
            self.fast_refreshes = 0;
        }
    }

    /// A loading plate shares the requested Reading view and book with its
    /// eventual page, but must be cleared before that page is displayed.
    /// Preserve an owed wake `Full` until a `Full` refresh or non-plate render
    /// settles it.
    pub fn record_loading_plate(&mut self, request: RenderRequest, mode: RefreshMode) {
        let keep_wake_full = mode != RefreshMode::Full && self.wake_full_pending;
        self.record_render_inner(request, mode, Some(false), false, keep_wake_full);
        self.panel_shows_loading_plate = true;
    }

    /// Records a render the flush seam skipped because the frame already
    /// matched the glass.
    ///
    /// Deliberately not a `record_render` with a different mode: no waveform
    /// ran, so `fast_refreshes` must not move, or `FullEveryTen`'s cleans
    /// drift earlier for refreshes nothing drove. `screen_on` is left alone
    /// because the skip predicate already requires it.
    pub fn record_skipped_render(&mut self, request: RenderRequest) {
        self.last_request = Some(request);
        self.panel_shows_sleep_screen = false;
        self.sleep_frame_held = false;
        self.panel_shows_loading_plate = false;
        if !request.library_rescanning {
            self.wake_full_pending = false;
            self.last_is_boot_plate = false;
            self.shown_app_frame = true;
        }
    }

    /// Records a hub repaint that changed only the light rows. A fast one leaves the count
    /// toward the next clean where it was, since the page under the hub did not turn.
    pub fn record_light_repaint(&mut self, request: RenderRequest, mode: RefreshMode) {
        if mode == RefreshMode::Fast {
            self.record_skipped_render(request);
        } else {
            self.record_render(request, mode);
        }
    }

    /// Records the panel powering down at the end of the sleep handshake.
    /// Clearing `last_request` is what makes the next render re-init the
    /// panel, so this must run whenever the panel actually slept — even if
    /// the sleep-frame flush failed. `panel_shows_sleep_screen` carries that
    /// flush outcome: `true` lets the wake render take the one-flicker
    /// clean, `false` (stale pixels under a failed flush) keeps the deep
    /// full waveform that unknown panel contents require.
    pub fn record_sleep(&mut self, panel_shows_sleep_screen: bool) {
        self.screen_on = false;
        self.fast_refreshes = 0;
        self.last_request = None;
        self.panel_shows_sleep_screen = panel_shows_sleep_screen;
        self.sleep_frame_held = false;
        self.panel_shows_loading_plate = false;
        self.last_showed_picture = false;
        self.wake_full_pending = false;
        self.last_is_boot_plate = false;
        self.shown_app_frame = false;
    }

    /// The previous-frame buffer matches the panel's retained sleep image.
    /// Kept for digest diagnostics, not to bypass the wake clean.
    pub fn hold_sleep_frame(&mut self) {
        self.sleep_frame_held = self.panel_shows_sleep_screen;
    }

    /// Records a failed panel transition (SPI transfer or BUSY handshake).
    /// A flush or sleep that errored may have run partially, so the panel's
    /// RAM, waveform, and power state are all unknown: forget the screen
    /// contents so the next render re-inits the panel and pays the deep
    /// full waveform instead of fast-diffing against a frame that may never
    /// have landed. Configuration (fast-refresh enablement, interval)
    /// describes policy, not panel state, and survives.
    pub fn record_failure(&mut self) {
        self.screen_on = false;
        self.fast_refreshes = 0;
        self.last_request = None;
        self.panel_shows_sleep_screen = false;
        self.sleep_frame_held = false;
        self.panel_shows_loading_plate = false;
        self.wake_full_pending = false;
        self.last_is_boot_plate = false;
    }

    fn needs_clean_library_refresh(request: RenderRequest, last: RenderRequest) -> bool {
        // Only the library list actually redraws when these move; other views
        // repaint identical pixels and can ride the partial.
        if request.view != AppView::Library {
            return false;
        }
        // The actions sheet is a bordered card drawn over the lower rows, and
        // every step of it uncovers or covers text: the card appearing and
        // going away, the key rail relabelling beside it, the footer turning
        // from the position line into the wait and then the note. A fast diff
        // leaves the rows underneath ghosted through it.
        request.library_count != last.library_count || request.library_menu != last.library_menu
    }
}

/// What a finished sleep transition left behind in the retained sleep marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SleepScreen {
    /// [`frame_digest`] of the sleep screen on the panel.
    pub digest: u32,
    /// The reader was on a reading page when the sleep began.
    pub reading: bool,
}

/// Retained word layout: the digest's high 30 bits, then `SLEEP_SCREEN_MARKED`,
/// then `SLEEP_SCREEN_READING`. A zeroed register (cold power-on or cleared)
/// has `SLEEP_SCREEN_MARKED == 0`.
const SLEEP_SCREEN_MARKED: u32 = 1 << 1;
const SLEEP_SCREEN_READING: u32 = 1 << 0;
const SLEEP_SCREEN_DIGEST_MASK: u32 = !(SLEEP_SCREEN_MARKED | SLEEP_SCREEN_READING);

/// A digest of a frame's pixels. The retained marker keeps 30 bits of it, so
/// another frame passes for the sleep screen with odds near 2^-30.
pub fn frame_digest(fb: &display::fb::Framebuffer) -> u32 {
    let mut digest = 0x9E37_79B9u32;
    let (chunks, remainder) = fb.bytes().as_chunks::<4>();
    for &chunk in chunks {
        let word = u32::from_le_bytes(chunk);
        digest = (digest ^ word).wrapping_mul(0x85EB_CA6B).rotate_left(13);
    }
    for &byte in remainder {
        digest = (digest ^ u32::from(byte))
            .wrapping_mul(0x85EB_CA6B)
            .rotate_left(13);
    }
    digest
}

impl SleepScreen {
    /// Whether `fb` is the sleep screen `self` was taken from.
    pub fn matches(self, fb: &display::fb::Framebuffer) -> bool {
        self.digest & SLEEP_SCREEN_DIGEST_MASK == frame_digest(fb) & SLEEP_SCREEN_DIGEST_MASK
    }

    /// Pack a settled sleep screen into a non-zero 32-bit retention word, or
    /// `0` when the panel holds anything else.
    pub const fn encode(screen: Option<Self>) -> u32 {
        match screen {
            Some(screen) => {
                (screen.digest & SLEEP_SCREEN_DIGEST_MASK)
                    | SLEEP_SCREEN_MARKED
                    | if screen.reading {
                        SLEEP_SCREEN_READING
                    } else {
                        0
                    }
            }
            None => 0,
        }
    }

    /// Unpack a 32-bit retention word written by [`Self::encode`].
    pub const fn decode(stored: u32) -> Option<Self> {
        if stored & SLEEP_SCREEN_MARKED != 0 {
            Some(Self {
                digest: stored & SLEEP_SCREEN_DIGEST_MASK,
                reading: stored & SLEEP_SCREEN_READING != 0,
            })
        } else {
            None
        }
    }
}

/// Input routing and navigation paradigm for the active build.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum UiInputModel {
    #[default]
    BezelKeys = 0,
    TouchFirst = 1,
}

/// The screen Back returns to from Library or Settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ReturnOrigin {
    #[default]
    Home = 0,
    Reading = 1,
}

/// Authoritative Home primary-action capability for `TouchFirst` rendering.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TouchHomeContinue {
    ResumeBook = 0,
    #[default]
    OpenGuide = 1,
    ChooseFromLibrary = 2,
    Unavailable = 3,
    RetryBook = 4,
}

/// Typed identifier for a setting row in Settings / Reading Type sheet.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SettingKey {
    FontFamily = 0,
    FontSize = 1,
    FontWeight = 2,
    LineSpacing = 3,
    Alignment = 4,
    RefreshPolicy = 5,
    Orientation = 6,
    FrontButtons = 7,
    ImageMode = 8,
    Margins = 9,
    FrontlightBrightness = 10,
    FrontlightWarmth = 11,
}

/// Explicit target value for a [`SettingKey`].
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingValue {
    /// A built-in family, or the first SD font pack for `Custom`.
    FontFamily(FontFamily),
    /// The SD font pack at this place in the card's list.
    FontPack(u8),
    FontSize(FontSize),
    FontWeight(FontWeight),
    LineSpacing(LineSpacing),
    Alignment(Alignment),
    RefreshPolicy(RefreshPolicy),
    Orientation(DisplayOrientation),
    FrontButtons(FrontButtons),
    ImageMode(ImageMode),
    Margins(Margins),
    FrontlightBrightness(u8),
    FrontlightWarmth(u8),
}

/// Map a 0-based Settings list row index to its typed [`SettingKey`].
#[cfg(feature = "touch-ui")]
pub const fn setting_key_for_row(row: usize, frontlight_available: bool) -> Option<SettingKey> {
    match row {
        0 => Some(SettingKey::FontFamily),
        1 => Some(SettingKey::FontSize),
        2 => Some(SettingKey::FontWeight),
        3 => Some(SettingKey::LineSpacing),
        4 => Some(SettingKey::Alignment),
        5 => Some(SettingKey::RefreshPolicy),
        6 => Some(SettingKey::Orientation),
        7 => Some(SettingKey::FrontButtons),
        8 => Some(SettingKey::ImageMode),
        9 => Some(SettingKey::Margins),
        10 if frontlight_available => Some(SettingKey::FrontlightBrightness),
        11 if frontlight_available => Some(SettingKey::FrontlightWarmth),
        _ => None,
    }
}

/// Rows in the `TouchFirst` Settings list: its settings, then the Clock row
/// on a board that has a clock.
#[cfg(feature = "touch-ui")]
pub const fn touch_settings_row_count(frontlight_available: bool, clock: WallClock) -> usize {
    settings_item_count_for_model(frontlight_available, true) as usize + clock.available() as usize
}

/// Find the 0-based displayed row index of `target` in `TouchFirst` Settings.
#[cfg(feature = "touch-ui")]
pub const fn touch_settings_row_for_key(
    target: SettingKey,
    frontlight_available: bool,
) -> Option<usize> {
    let total = settings_item_count_for_model(frontlight_available, true) as usize;
    let mut row = 0;
    while row < total {
        if let Some(key) = setting_key_for_row(settings_row_index(row, true), frontlight_available)
        {
            if key as u8 == target as u8 {
                return Some(row);
            }
        }
        row += 1;
    }
    None
}

/// Derive the aligned `TouchFirst` Settings viewport start showing `target`.
#[cfg(feature = "touch-ui")]
pub const fn touch_settings_page_start_for_key(
    target: SettingKey,
    frontlight_available: bool,
    clock: WallClock,
    portrait: bool,
) -> usize {
    let total = touch_settings_row_count(frontlight_available, clock);
    let rows = touch_settings_visible_rows(portrait, total);
    match touch_settings_row_for_key(target, frontlight_available) {
        Some(row) => aligned_page_start(row, total, rows),
        None => 0,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ReadingOverlay {
    #[default]
    None = 0,
    BezelSheet = 1,
    TouchHub = 2,
    TouchTypeSheet = 3,
}

impl ReadingOverlay {
    /// Returns `true` when no reading overlay is open.
    pub const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    /// Returns `true` when the bezel portrait key sheet is open.
    pub const fn is_bezel_sheet(self) -> bool {
        matches!(self, Self::BezelSheet)
    }

    /// Returns `true` when the touch-first reader hub overlay is open.
    pub const fn is_touch_hub(self) -> bool {
        matches!(self, Self::TouchHub)
    }

    /// Returns `true` when the touch-first reading type sheet is open.
    pub const fn is_touch_type_sheet(self) -> bool {
        matches!(self, Self::TouchTypeSheet)
    }

    /// Keep only a reading overlay that this input model can operate.
    #[cfg(feature = "touch-ui")]
    const fn for_input_model(self, model: UiInputModel) -> Self {
        match (model, self) {
            (UiInputModel::BezelKeys, Self::BezelSheet)
            | (UiInputModel::TouchFirst, Self::TouchHub | Self::TouchTypeSheet) => self,
            _ => Self::None,
        }
    }
}

/// Compact 1-byte capability mask describing the touch-first reading hub's
/// authoritative chapter boundaries and pending-place state.
#[cfg(feature = "touch-ui")]
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchReadingHubCaps(u8);

#[cfg(feature = "touch-ui")]
impl TouchReadingHubCaps {
    pub const CAN_PREV_CHAPTER: u8 = 1 << 0;
    pub const CAN_NEXT_CHAPTER: u8 = 1 << 1;
    pub const CHAPTER_COUNT_KNOWN: u8 = 1 << 2;
    pub const PLACE_PENDING: u8 = 1 << 3;
    pub const READING_SURFACE_USABLE: u8 = 1 << 4;
    pub const RELAYOUT_PENDING: u8 = 1 << 5;
    /// Terminal unreadable failure latched on the current reading book.
    pub const BOOK_UNREADABLE: u8 = 1 << 6;
    /// The request's type settings are choices the book is not laid out in
    /// yet, so the frame shows a sample passage in place of the page.
    pub const TYPE_SAMPLE: u8 = 1 << 7;

    pub const EMPTY: Self = Self(0);

    pub const fn new(
        can_prev_chapter: bool,
        can_next_chapter: bool,
        chapter_count_known: bool,
        place_pending: bool,
    ) -> Self {
        let mut bits = 0u8;
        if can_prev_chapter {
            bits |= Self::CAN_PREV_CHAPTER;
        }
        if can_next_chapter {
            bits |= Self::CAN_NEXT_CHAPTER;
        }
        if chapter_count_known {
            bits |= Self::CHAPTER_COUNT_KNOWN;
        }
        if place_pending {
            bits |= Self::PLACE_PENDING;
        }
        Self(bits)
    }

    pub const fn with_reading_surface_usable(mut self, usable: bool) -> Self {
        if usable {
            self.0 |= Self::READING_SURFACE_USABLE;
        } else {
            self.0 &= !Self::READING_SURFACE_USABLE;
        }
        self
    }

    pub const fn with_relayout_pending(mut self, pending: bool) -> Self {
        if pending {
            self.0 |= Self::RELAYOUT_PENDING;
        } else {
            self.0 &= !Self::RELAYOUT_PENDING;
        }
        self
    }

    pub const fn with_type_sample(mut self, sample: bool) -> Self {
        if sample {
            self.0 |= Self::TYPE_SAMPLE;
        } else {
            self.0 &= !Self::TYPE_SAMPLE;
        }
        self
    }

    pub const fn type_sample(self) -> bool {
        (self.0 & Self::TYPE_SAMPLE) != 0
    }

    pub const fn relayout_pending(self) -> bool {
        (self.0 & Self::RELAYOUT_PENDING) != 0
    }

    pub const fn with_book_unreadable(mut self, unreadable: bool) -> Self {
        if unreadable {
            self.0 |= Self::BOOK_UNREADABLE;
        } else {
            self.0 &= !Self::BOOK_UNREADABLE;
        }
        self
    }

    pub const fn book_unreadable(self) -> bool {
        (self.0 & Self::BOOK_UNREADABLE) != 0
    }

    pub const fn can_prev_chapter(self) -> bool {
        (self.0 & Self::CAN_PREV_CHAPTER) != 0
    }

    pub const fn can_next_chapter(self) -> bool {
        (self.0 & Self::CAN_NEXT_CHAPTER) != 0
    }

    pub const fn chapter_count_known(self) -> bool {
        (self.0 & Self::CHAPTER_COUNT_KNOWN) != 0
    }

    pub const fn place_pending(self) -> bool {
        (self.0 & Self::PLACE_PENDING) != 0
    }

    pub const fn reading_surface_usable(self) -> bool {
        (self.0 & Self::READING_SURFACE_USABLE) != 0
    }
}

/// How a time of day is written: 24-hour, or 12-hour with AM and PM.
///
/// The format is saved with the other settings. Every board carries it, so
/// a card that visits a board with no clock comes back with the choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ClockFormat {
    #[default]
    TwentyFourHour = 0,
    TwelveHour = 1,
}

impl ClockFormat {
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::TwentyFourHour),
            1 => Some(Self::TwelveHour),
            _ => None,
        }
    }
}

/// Minutes in a day, the range of a [`WallClock`] reading.
#[cfg(feature = "touch-ui")]
pub const MINUTES_PER_DAY: u16 = 24 * 60;

/// The time of day as the board's clock last reported it, to the minute.
///
/// `app-core` keeps no time of its own. The firmware copies the clock's
/// reading in before each input and stamps it on each render.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClock(u16);

#[cfg(feature = "touch-ui")]
impl WallClock {
    /// The board has no clock, so nothing offers one.
    pub const ABSENT: Self = Self(u16::MAX);
    /// The board has a clock with no time to give: it has not been set, or
    /// it lost power since.
    pub const UNSET: Self = Self(u16::MAX - 1);

    /// A clock reading `minute_of_day` minutes past midnight.
    pub const fn at(minute_of_day: u16) -> Self {
        Self(minute_of_day % MINUTES_PER_DAY)
    }

    pub const fn available(self) -> bool {
        self.0 != Self::ABSENT.0
    }

    pub const fn minute_of_day(self) -> Option<u16> {
        if self.0 < MINUTES_PER_DAY {
            Some(self.0)
        } else {
            None
        }
    }
}

/// Which screen Settings shows: its list, or one of the two it opens.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsScreen {
    /// The list. Its Warmth row shows whether Auto warmth is on.
    List(AutoWarmth),
    /// The Set clock screen, with the time being composed.
    SetClock(u16),
    AutoWarmth(AutoWarmth),
}

#[cfg(feature = "touch-ui")]
impl SettingsScreen {
    /// The list, with Auto warmth off.
    pub const LIST: Self = Self::List(AutoWarmth::OFF);
}

/// A [`SettingsScreen`] as a frame carries it, in two bytes so that
/// [`RenderRequest`] stays inside its size budget. Values below
/// [`MINUTES_PER_DAY`] are a time being composed. The others hold the Auto
/// warmth settings in the low byte.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackedSettingsScreen(u16);

#[cfg(feature = "touch-ui")]
impl PackedSettingsScreen {
    const LIST: u16 = 1 << 14;
    const AUTO_WARMTH: u16 = 1 << 15;

    pub const fn new(screen: SettingsScreen) -> Self {
        match screen {
            SettingsScreen::List(auto) => Self(Self::LIST | auto.as_u8() as u16),
            SettingsScreen::SetClock(minute) => Self(minute % MINUTES_PER_DAY),
            SettingsScreen::AutoWarmth(auto) => Self(Self::AUTO_WARMTH | auto.as_u8() as u16),
        }
    }

    pub const fn screen(self) -> SettingsScreen {
        if self.0 < MINUTES_PER_DAY {
            return SettingsScreen::SetClock(self.0);
        }
        let auto = AutoWarmth::from_u8(self.0 as u8);
        if self.0 & Self::AUTO_WARMTH != 0 {
            SettingsScreen::AutoWarmth(auto)
        } else {
            SettingsScreen::List(auto)
        }
    }
}

/// One digit group on the Set clock screen.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ClockField {
    Hour = 0,
    MinuteTens = 1,
    MinuteOnes = 2,
    /// AM or PM, on a 12-hour clock. A step either way is the other half
    /// of the day.
    Meridiem = 3,
}

/// Where the Set clock screen starts when the clock has no time to offer.
#[cfg(feature = "touch-ui")]
pub const CLOCK_DRAFT_START: u16 = 12 * 60;

/// Step one digit group of a time of day. Each group wraps on its own and
/// leaves the others alone, like the wheels of a travel clock. On a 12-hour
/// clock the hour turns through its own half of the day, and AM or PM is a
/// group of its own.
#[cfg(feature = "touch-ui")]
pub const fn step_clock_minutes(
    minute_of_day: u16,
    field: ClockField,
    up: bool,
    format: ClockFormat,
) -> u16 {
    let minute_of_day = minute_of_day % MINUTES_PER_DAY;
    let (hour, minute) = (minute_of_day / 60, minute_of_day % 60);
    let (tens, ones) = (minute / 10, minute % 10);
    const fn wrap(value: u16, count: u16, up: bool) -> u16 {
        if up {
            (value + 1) % count
        } else {
            (value + count - 1) % count
        }
    }
    match field {
        ClockField::Hour => {
            let hour = match format {
                ClockFormat::TwentyFourHour => wrap(hour, 24, up),
                ClockFormat::TwelveHour => hour / 12 * 12 + wrap(hour % 12, 12, up),
            };
            hour * 60 + minute
        }
        ClockField::MinuteTens => hour * 60 + wrap(tens, 6, up) * 10 + ones,
        ClockField::MinuteOnes => hour * 60 + tens * 10 + wrap(ones, 10, up),
        ClockField::Meridiem => (minute_of_day + MINUTES_PER_DAY / 2) % MINUTES_PER_DAY,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderRequest {
    pub kind: RenderKind,
    pub view: AppView,
    pub page: u32,
    pub page_count: u32,
    pub chapter: u16,
    pub selection: u16,
    pub book_id: u32,
    pub orientation: DisplayOrientation,
    /// The front-key settings. One byte for both, because the struct has
    /// none spare under `touch-ui`.
    pub front_keys: FrontKeys,
    /// Reading-surface transient overlay (bezel portrait key sheet or touch hub/type sheet).
    pub reading_overlay: ReadingOverlay,
    /// The Library per-book actions sheet's progress; renderers draw the
    /// sheet, relabel the key rail, and show the wait or its note.
    pub library_menu: LibraryMenu,
    /// Whether a move through the folder tree is outstanding. The list is
    /// held still until the card answers, and the reducer swallows every
    /// press but Back, so the rail has to stop offering the rest.
    pub library_move_pending: bool,
    /// The pick in flight is waiting on a rescan of the card, which takes
    /// seconds on a large library; the footer says so.
    pub library_rescanning: bool,
    /// How far the footer rule's job has got, in percent, set only by the
    /// display task: a Library frame's rescan, or a Reading frame's background
    /// build ([`RefreshPlanner::reading_plate_frame`] keeps the glass's value).
    /// One field for both: the struct had one byte spare.
    pub footer_percent: Option<u8>,
    pub refresh_policy: RefreshPolicy,
    pub font_size: FontSize,
    pub line_spacing: LineSpacing,
    pub font_weight: FontWeight,
    pub font_family: FontFamily,
    /// Which SD font pack `FontFamily::Custom` names. See
    /// [`ReaderState::font_pack`].
    pub font_pack: u8,
    pub alignment: Alignment,
    pub margins: Margins,
    pub image_mode: ImageMode,
    pub frontlight_available: bool,
    pub frontlight_brightness: u8,
    pub frontlight_warmth: u8,
    pub last_button: Option<Button>,
    pub battery_percent: u8,
    pub library_count: u16,
    /// Physical index of the currently expanded chapter in the Contents
    /// overview, or `None` when all authored chapters are collapsed.
    pub chapters_expanded: Option<u16>,
    #[cfg(feature = "touch-ui")]
    pub input_model: UiInputModel,
    pub return_origin: ReturnOrigin,
    #[cfg(feature = "touch-ui")]
    pub touch_home_continue: TouchHomeContinue,
    #[cfg(feature = "touch-ui")]
    pub custom_font_available: bool,
    /// How many SD font packs the Typeface control steps through.
    #[cfg(feature = "touch-ui")]
    pub font_pack_count: u8,
    #[cfg(feature = "touch-ui")]
    pub touch_library_in_folder: bool,
    /// Transient capability flags for `TouchHub` rendering (fits in existing alignment padding).
    #[cfg(feature = "touch-ui")]
    pub touch_reading_hub: TouchReadingHubCaps,
    /// Aligned first-row index of the current paginated list view (`TouchFirst`).
    #[cfg(feature = "touch-ui")]
    pub touch_viewport_start: u16,
    /// The time of day this frame shows, where it shows one.
    #[cfg(feature = "touch-ui")]
    pub clock: WallClock,
    /// Which of its screens Settings shows, and what is on it.
    #[cfg(feature = "touch-ui")]
    pub settings_screen: PackedSettingsScreen,
    /// How this frame writes a time.
    #[cfg(feature = "touch-ui")]
    pub clock_format: ClockFormat,
    pub sync_status: SyncStatus,
    /// Saved network name for the Wireless screen; len 0 when none.
    pub wifi_ssid: [u8; 32],
    pub wifi_ssid_len: u8,
    /// Device uptime in milliseconds at the instant this request's state was
    /// frozen, or 0 when nothing stamped it.
    ///
    /// `u64` to match `Instant::as_millis()` and every other timestamp in the
    /// telemetry. A `u32` would have been four bytes cheaper and wrapped after
    /// 49.7 days of unbroken uptime, which a reboot or deep sleep normally
    /// resets long before -- but a long soak is exactly where durable
    /// measurement telemetry should not carry an arbitrary horizon, and past
    /// the wrap the pairing would silently stop answering presses.
    ///
    /// This is the boundary the bench pairs button presses against: a press
    /// later than this cannot be reflected in the frame, so crediting it with
    /// the frame's settle time reports a page turn that never happened. It
    /// must be stamped by the *producer*, as the request is built. The display
    /// task dequeues it an unbounded time later -- behind a flush, a prestage,
    /// a storage command or a background build step -- and every press landing
    /// in that window is already too late for this frame.
    ///
    /// `app-core` has no clock, so this stays 0 here and the firmware's single
    /// send site fills it in. 0 reads as "unstamped" downstream; the only
    /// request that could legitimately carry 0 is one frozen in the first
    /// millisecond after boot, which is the boot paint and has no press to
    /// pair with.
    pub requested_at_ms: u64,
}

impl RenderRequest {
    /// Whether the active reading book hit a terminal unreadable failure.
    #[cfg(feature = "touch-ui")]
    pub const fn book_unreadable(&self) -> bool {
        self.touch_reading_hub.book_unreadable()
    }

    /// The reader type settings this frame was requested under.
    pub fn type_settings(&self) -> TypeSettings {
        TypeSettings {
            size: self.font_size,
            spacing: self.line_spacing,
            weight: self.font_weight,
            family: self.font_family,
            alignment: self.alignment,
            suppress_images: self.image_mode == ImageMode::Suppress,
            margins: self.margins,
            pack: self.font_pack,
        }
    }

    /// The request fields a reading page from the card is drawn from, or
    /// `None` for any other render (see [`ReadingPageKey`]).
    pub fn reading_page_key(&self) -> Option<ReadingPageKey> {
        (self.view == AppView::Reading
            && self.reading_overlay.is_none()
            && ReaderSource::from_book_id(self.book_id).is_sd())
        .then(|| ReadingPageKey {
            book_id: self.book_id,
            page: self.page,
            orientation: self.orientation,
            type_settings: self.type_settings(),
            image_mode: self.image_mode,
            footer_percent: self.footer_percent,
        })
    }

    /// The firmware question id this frame draws, if it shows one.
    pub const fn firmware_prompt_id(&self) -> Option<u8> {
        if let (AppView::Wireless, SyncStatus::FirmwareReady { prompt_id, .. }) =
            (self.view, self.sync_status)
        {
            Some(prompt_id)
        } else {
            None
        }
    }
}

/// Every field of a [`RenderRequest`] that the firmware's reading page for
/// a card book reads (`fw::views::draw_sd_reader_page` and the helpers it
/// calls): the book, to find it in the store; the page; the orientation,
/// which picks the drawing frame and which side the page counter sits on;
/// the type settings, which must match the store's layout before the
/// page is drawn at all; and `footer_percent`, which paints the build
/// progress rule alongside the page-in-chapter counter. Everything else on
/// the page comes from the reader store. The other request fields are
/// never read there: `kind` and `refresh_policy` only steer the refresh;
/// `chapter`, `selection`, `page_count`, `front_buttons`, battery and library
/// counts, the firmware and sync fields and the Wi-Fi name belong to other
/// views. `last_button` is used by the built-in reader and disabled debug
/// overlay. Per-press fields and timestamps can differ between two requests
/// for the same page, so the display task
/// compares this key, not whole requests, when it decides that a page it
/// drew ahead of a press is the page the press asks for. A field the
/// reading page starts to read belongs here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadingPageKey {
    pub book_id: u32,
    pub page: u32,
    pub orientation: DisplayOrientation,
    pub type_settings: TypeSettings,
    pub image_mode: ImageMode,
    pub footer_percent: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepTrigger {
    Explicit,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepResume {
    Activity(AppView),
    PowerButton,
    BrowserActivity,
}

impl SleepResume {
    /// Returns true if this resume reason requires restoring the prior display frame.
    ///
    /// When sleep is cancelled during settling, restoring the prior display frame ensures
    /// the display does not remain stuck showing the sleep image while the device is awake.
    /// For view-changing activity where a replacement render was immediately queued,
    /// `sleep_resume_restore_render` checks `has_pending_render` and suppresses this
    /// synthetic restore; but if no render was queued (such as PowerButton, BrowserActivity,
    /// or Activity awaiting a background storage response), the prior frame must be restored.
    pub const fn restores_display_frame(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayCommand {
    Render(RenderRequest),
    /// The render a Next press is expected to send while reading, offered
    /// once the page on screen has settled and nothing else is in flight,
    /// so the display task can draw it and load it into the panel ahead of
    /// the press. `presses` is the firmware's button-press count
    /// when the app predicted it: any later press makes it stale.
    StageNext {
        request: RenderRequest,
        presses: u32,
    },
    /// `generation` names this sleep request: the display task echoes it in
    /// `PowerEvent::DisplayAsleep`/`DisplaySleepFailed` so the power task's
    /// handshake can tell its own sleep's acknowledgement from a stale one
    /// left by an earlier sleep it abandoned on `Activity`. The command
    /// channel holds four slots, so two sleep requests can be in flight.
    /// `trigger` identifies whether this sleep was requested by an explicit
    /// power button press or by an idle timeout.
    Sleep {
        generation: u32,
        trigger: SleepTrigger,
    },
    /// Update frontlight PWM output directly without triggering a panel refresh.
    SetFrontlight {
        brightness: u8,
        warmth: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageCommand {
    LoadCatalogCache,
    RefreshCatalog,
    /// Open a book, and — when this is a book change — close out the one being
    /// left in the same command.
    ///
    /// Opening is one transaction the storage task owns end to end: it writes
    /// `previous`'s position file, opens this book, and only then points the
    /// global state file here, at the position the open actually landed on.
    /// Carrying the departing state rather than sending it as a second command
    /// is what makes the pair impossible to separate — there is no interleaving
    /// for a queue to reorder, and no half-finished switch to represent.
    OpenBook {
        request_id: u32,
        book_id: u32,
        index: u16,
        /// The catalog the row was resolved in, when this open came from
        /// resolving one. A catalog index is only a book inside the catalog
        /// that produced it, and this open crosses a queue: the row is
        /// resolved, the answer goes to the app, the app comes back with the
        /// open, and a rebuild in that window leaves a different book sitting
        /// under the same number. The storage task refuses rather than opens
        /// it.
        ///
        /// `None` for every other open, whose index came from the app's own
        /// active book rather than from a row just looked up. Those cross the
        /// same window, and fencing them here would refuse a boot restore
        /// whose `Scanned` the app has not folded yet; the index they carry
        /// is Milestone 4's problem, where a book stops being a row number.
        catalog_epoch: Option<u32>,
        chapter: u16,
        target_pages: u16,
        type_settings: TypeSettings,
        /// The list of font packs `type_settings.pack` names a place in, by
        /// the `list` of [`LibraryEvent::CustomFont`]. Zero under a built-in
        /// family. Storage sets the book in Literata when the place has
        /// changed hands since.
        font_list: u8,
        /// Paginate into the portrait page box. Rides beside the type
        /// settings because it changes wrap points the same way.
        portrait: bool,
        /// The departing book's final position, when this open must close out a
        /// departing book before staging the new one. `None` when re-opening
        /// the already-active book or when departing close-out must be skipped
        /// (e.g. leaving an unreadable or invalidated `TouchFirst` book).
        previous: Option<PersistedAppState>,
        /// Non-typography settings for updating the global state pointer
        /// (`STATEA`/`STATEB`) when this open completes, decoupled from
        /// departing close-out (`previous`). `Some` on book switches and
        /// in-place relayouts; `None` when re-opening the active book.
        pointer: Option<PointerSettings>,
        /// Resolve the copy's stored place rather than opening at the page
        /// this command carries.
        ///
        /// Set when the app's page was counted under another layout, which a
        /// typography change leaves behind: the number still reads like a
        /// page and names content that moved. The place is content, so it
        /// answers where the reader was in the pagination this open builds.
        resolve_place: bool,
        /// On an otherwise exact open at chapter/page zero, consult the saved
        /// position. False for a return to an existing reading session.
        resume_at_start: bool,
    },
    ExtendSection {
        request_id: u32,
        book_id: u32,
        index: u16,
        catalog_epoch: Option<u32>,
        chapter: u16,
        target_pages: u16,
        type_settings: TypeSettings,
        portrait: bool,
    },
    /// Load the full chapter list (TOC.BIN) into the reader's section buffer
    /// for the Chapters overview. The reading section reloads on exit.
    LoadChapters {
        request_id: u32,
        book_id: u32,
        index: u16,
        catalog_epoch: Option<u32>,
    },
    /// Jump to a chapter from the overview. The display task resolves the
    /// chapter's start page from the on-disk TOC (the reducer's chapter-page
    /// map is capped at 128) and loads that section.
    JumpChapter {
        request_id: u32,
        book_id: u32,
        index: u16,
        catalog_epoch: Option<u32>,
        chapter: u16,
        /// Previous reading position, restored if the selected TOC record
        /// cannot be loaded. The app has already optimistically left Contents.
        origin_chapter: u16,
        origin_page: u32,
        type_settings: TypeSettings,
        portrait: bool,
    },
    /// Persist the active book's position/settings.
    ///
    /// Under `TouchFirst`, SD book writes carry `catalog_epoch: Some(epoch)` so
    /// storage drops stale progress records queued before a dropped `Scanned`
    /// invalidates the session. `None` for built-in books and unfenced paths.
    StoreProgress {
        state: PersistedAppState,
        catalog_epoch: Option<u32>,
    },
    /// Persist global device and reader settings to STATEA/B without touching
    /// any book position or overwriting an invalidated SD book's saved identity.
    StoreSettings {
        state: PersistedAppState,
    },
    /// Save frontlight settings without touching STATEA/B or any book position.
    /// Safe during an unresolved open or before saved reader state is restored.
    StoreFrontlight(SavedLight),
    /// Hand the EPUB scratch to the wifi task as sync-session heap. One
    /// way: after this the display task refuses scratch-using commands
    /// until the session's software reset reboots the reader.
    LoanSyncMemory,
    /// Persist the credentials captured by the onboarding portal to
    /// /READER/WIFI.BIN. Allowed during a sync session: it is the portal
    /// that sends it.
    StoreWifiCredentials(WifiCredentials),
    /// Record which AP a join actually landed on, keyed to the network it
    /// was for. Fire-and-forget: nothing waits on it and a failed write
    /// only costs the next session a scan.
    StoreWifiApHint {
        ssid: WifiSsid,
        hint: WifiApHint,
    },
    /// Delete /READER/WIFI.BIN. Sent when the user confirms "forget" on
    /// the Wireless screen, which is only reachable before the radio
    /// starts, so it never runs during a sync session.
    ForgetWifiCredentials,
    /// Enter the upload session: the display task parks on the upload
    /// channels and writes browser-sent books to /BOOKS until the
    /// session's reset. Sent by the wifi task at the first upload.
    ReceiveUpload,
    /// Delete one book's rebuildable cache (BOOK/TOC/COVER/CONT.BIN and
    /// SECTIONS/), keeping the position files and the catalog entry. Sent
    /// when the user confirms "Clear cache?" on a Library row.
    ///
    /// A row number alone is not a book. This command can be parked, and the
    /// storage task resolves the row against whatever folder it is standing
    /// in when the command finally runs, which a scan in between may have
    /// taken back to the library root, putting a different book under the
    /// same row. `browse_epoch` is the position the *screen* was listing when
    /// the user picked; the storage task refuses the clear unless it is still
    /// standing there, so a stale row deletes nothing instead of deleting the
    /// wrong book. Identity is then checked a second time against the cache
    /// header, which catches a key collision the generation cannot see.
    ///
    /// `request_id` is what the answering `LibraryEvent::CacheCleared` echoes
    /// back; the epoch guards which book gets deleted, not which wait the
    /// reply belongs to.
    ClearBookCache {
        request_id: u32,
        index: u16,
        browse_epoch: u32,
    },
    /// Say what the Library row at `index` is, and act on it: a folder is
    /// entered and its children listed back, a book is resolved to the
    /// catalog row that opens it.
    ///
    /// The app holds a row count, not a listing, so only the card can tell
    /// the two apart. `browse_epoch` travels because a parked command runs
    /// against whatever folder the storage task is standing in by then, and a
    /// row picked in another one names a different child of a different
    /// place. The catalog's own epoch cannot answer that: a scan whose
    /// recovery is unfinished declines to rebuild the catalog and takes
    /// browsing back to the root anyway.
    ChooseLibraryRow {
        request_id: u32,
        index: u16,
        browse_epoch: u32,
    },
    /// Go up one folder and list the parent, so Back below the library root
    /// zooms out a level rather than leaving for Home.
    ///
    /// Carries no row: the folder being left is the one the storage task is
    /// already in, and naming it again from the app would be the app's copy
    /// of a position storage owns. It carries the generation of that position
    /// for the same reason [`StorageCommand::ChooseLibraryRow`] does.
    LeaveLibraryFolder {
        request_id: u32,
        browse_epoch: u32,
    },
    /// Adopt a completed title index while preserving the selected physical
    /// row. The app freezes the selection until the listing answers.
    AdoptTitleIndex {
        request_id: u32,
        browse_epoch: u32,
        selection: Option<u16>,
    },
    /// Take browsing to the folder that holds the loaded book and list it
    /// with the cursor on that book. Storage knows where the book is, so
    /// this carries no row. A refusal leaves browsing where it was.
    ShowBookFolder {
        request_id: u32,
    },
}

/// Compact nonzero 16-bit tag derived from a reader command `request_id` so
/// `LibraryEvent::Loaded` fits its existing 408-byte size budget while
/// distinguishing an active `OpenBook` reply from an earlier `ExtendSection`.
pub const fn loaded_request_tag(request_id: u32) -> u16 {
    if request_id == 0 {
        0
    } else {
        ((request_id.wrapping_sub(1) % 65_535) + 1) as u16
    }
}

/// Which kind of reader command armed an in-flight [`OpenHold`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenHoldKind {
    OpenBook,
    #[cfg(feature = "touch-ui")]
    JumpChapter,
    #[cfg(feature = "touch-ui")]
    TypeRelayout,
}

/// What the app holds while a dispatched command is in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenHold {
    /// The book whose open is outstanding, and whose answer settles it.
    /// `None` for a command that opens nothing.
    pub opening_book: Option<u32>,
    /// Tag correlating the outstanding `OpenBook` or `JumpChapter` request with `Loaded`.
    pub opening_request_tag: Option<u16>,
    /// Where to put the reader back if that open is refused rather than
    /// answered. `None` when it cannot be refused.
    pub rollback: Option<BookOpenRollback>,
    /// Kind of held command (`OpenBook` vs `TouchFirst` `JumpChapter`).
    pub kind: Option<OpenHoldKind>,
}

/// What to hold while `command` is in flight, dispatched from `previous`.
///
/// Both halves live here rather than at the dispatch site because the second
/// was got wrong there once: rollback was armed for an open that closes out
/// another book, which stopped covering everything the moment a catalog
/// fence could refuse an open that closes out nobody. Deciding it beside
/// [`StorageCommand::open_may_refuse`] keeps the two from parting again, and
/// lets a test walk the whole sequence.
pub fn open_hold(command: &StorageCommand, previous: &ReaderState) -> OpenHold {
    match command {
        StorageCommand::OpenBook {
            request_id,
            book_id,
            #[cfg(feature = "touch-ui")]
            resolve_place,
            ..
        } => {
            #[cfg(feature = "touch-ui")]
            let kind = Some(
                if *resolve_place
                    && previous.input_model == UiInputModel::TouchFirst
                    && previous.view == AppView::Reading
                    && previous.reading_overlay == ReadingOverlay::TouchTypeSheet
                    && previous.book_id == *book_id
                {
                    OpenHoldKind::TypeRelayout
                } else {
                    OpenHoldKind::OpenBook
                },
            );
            #[cfg(not(feature = "touch-ui"))]
            let kind = Some(OpenHoldKind::OpenBook);
            OpenHold {
                opening_book: Some(*book_id),
                opening_request_tag: Some(loaded_request_tag(*request_id)),
                rollback: command.open_may_refuse().then(|| previous.open_rollback()),
                kind,
            }
        }
        #[cfg(feature = "touch-ui")]
        StorageCommand::JumpChapter {
            request_id,
            book_id,
            ..
        } if previous.input_model == UiInputModel::TouchFirst => OpenHold {
            opening_book: Some(*book_id),
            opening_request_tag: Some(loaded_request_tag(*request_id)),
            rollback: Some(previous.open_rollback()),
            kind: Some(OpenHoldKind::JumpChapter),
        },
        _ => OpenHold {
            opening_book: None,
            opening_request_tag: None,
            rollback: None,
            kind: None,
        },
    }
}

impl StorageCommand {
    /// Whether this open can end without landing on its book, so its caller
    /// has to keep a way back to where the reader was.
    ///
    /// Every open can. It may close out another book, and a refusal then
    /// leaves the reader between two; it may name the catalog its row came
    /// from, which storage refuses once that catalog is replaced; and while
    /// the Wi-Fi session holds the reader's memory storage refuses any open
    /// at all. Each was added after the one before, and the arming that reads
    /// this lagged each time: a row open for the book already being read was
    /// refused with no way back, and later so was Read from Home under the
    /// loan. The reader stayed on the reading screen over text that never
    /// loaded. Answering per open kind invited that, so every open answers yes.
    pub fn open_may_refuse(&self) -> bool {
        matches!(self, StorageCommand::OpenBook { .. })
    }
}

/// Slots for storage commands the channel could not take yet.
///
/// Two is what a single input transition can produce: one navigation command
/// (open, extend, chapter list, jump) and one deferred write — progress or a
/// credentials forget, never both, since a transition that moves the saved
/// position is not the Wireless-screen confirm.
pub const PARKED_STORAGE_SLOTS: usize = 2;

/// What became of a storage command handed to [`ParkedStorage::dispatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageDispatch {
    /// Straight into the channel.
    Sent,
    /// Held for the next drain, behind anything already waiting.
    Parked,
    /// Neither, and the caller must cope. Only ever returned for a command
    /// the queue could not make room for without losing something it is not
    /// allowed to lose.
    Rejected,
}

/// Storage commands the channel could not take yet, in arrival order.
///
/// Nothing may overtake what is parked: the storage task applies commands in
/// the order it receives them, so a progress record that slipped past a parked
/// open would land after the new book was opened and point the global state
/// file back at the book the reader had just left.
///
/// Most of what parks here is replaceable — a dropped progress record is
/// reissued by the next page turn. An `OpenBook` is not. It is the only carrier
/// of the departing book's close-out position, and the app arms an input lock
/// waiting for the event it will produce, so silently dropping one strands both
/// the page and the reader. `dispatch` therefore never drops an open: it makes
/// room, or says so.
///
/// A frontlight-only update has a separate latest-value slot. It cannot
/// consume space reserved for an irreplaceable book open, and repeated toggles
/// coalesce even if the general queue is full. Its slot is offered only after
/// the ordered general queue drains, so no reader-position command is overtaken.
///
/// RAM: `PARKED_STORAGE_SLOTS` × a 100-byte `Option<StorageCommand>`, a
/// frontlight-only `Option<StorageCommand>`, and the length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParkedStorage {
    queue: [Option<StorageCommand>; PARKED_STORAGE_SLOTS],
    len: usize,
    latest_frontlight: Option<StorageCommand>,
}

impl Default for ParkedStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl ParkedStorage {
    pub const fn new() -> Self {
        Self {
            queue: [None; PARKED_STORAGE_SLOTS],
            len: 0,
            latest_frontlight: None,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0 && self.latest_frontlight.is_none()
    }

    pub const fn len(&self) -> usize {
        self.len
            + if self.latest_frontlight.is_some() {
                1
            } else {
                0
            }
    }

    /// Sends `command` if nothing is waiting and the channel takes it, parks it
    /// otherwise, and only reports [`StorageDispatch::Rejected`] when it can do
    /// neither without dropping something irreplaceable.
    pub fn dispatch(
        &mut self,
        command: StorageCommand,
        try_send: impl FnOnce(StorageCommand) -> bool,
    ) -> StorageDispatch {
        if matches!(command, StorageCommand::StoreFrontlight(_)) {
            // Unlike an OpenBook or StoreProgress, a frontlight request
            // supersedes every earlier unsent frontlight request. Keep it
            // outside the two ordered slots so saturation cannot drop the
            // current brightness/warmth.
            if self.is_empty() && try_send(command) {
                return StorageDispatch::Sent;
            }
            self.latest_frontlight = Some(command);
            return StorageDispatch::Parked;
        }
        // A newer extend or chapter jump for the same book supersedes a parked
        // extend, which the storage task would skip as stale anyway. Held,
        // the older one could cost the newer its place: a full queue refused
        // the extend for the page on screen, and the page stayed on its
        // loading plate.
        if let StorageCommand::ExtendSection { book_id, .. }
        | StorageCommand::JumpChapter { book_id, .. } = command
        {
            if let Some(slot) = self.parked_extend_for(book_id) {
                self.remove(slot);
            }
        }
        if self.is_empty() && try_send(command) {
            return StorageDispatch::Sent;
        }
        if self.push_back(command) {
            return StorageDispatch::Parked;
        }
        // Full. An open may still displace a write it has already subsumed:
        // it carries the departing book's position in `previous`, so a parked
        // `StoreProgress` for that same book is recording something this
        // command will write anyway.
        if let Some(slot) = self.subsumed_by(command) {
            self.remove(slot);
            let _ = self.push_back(command);
            return StorageDispatch::Parked;
        }
        StorageDispatch::Rejected
    }

    /// The parked extend for `book_id`, if any.
    fn parked_extend_for(&self, book_id: u32) -> Option<usize> {
        self.queue[..self.len].iter().position(|parked| {
            matches!(
                parked,
                Some(StorageCommand::ExtendSection { book_id: parked_book, .. })
                    if *parked_book == book_id
            )
        })
    }

    /// The parked write `command` makes redundant, if any.
    fn subsumed_by(&self, command: StorageCommand) -> Option<usize> {
        let StorageCommand::OpenBook {
            previous: Some(departing),
            ..
        } = command
        else {
            return None;
        };
        self.queue[..self.len].iter().position(|parked| {
            matches!(
                parked,
                Some(StorageCommand::StoreProgress { state: record, .. })
                    if record.book_id == departing.book_id
            )
        })
    }

    pub fn push_back(&mut self, command: StorageCommand) -> bool {
        if self.len == PARKED_STORAGE_SLOTS {
            return false;
        }
        self.queue[self.len] = Some(command);
        self.len += 1;
        true
    }

    /// The command at the front, left where it is.
    ///
    /// Lets a drain offer a command to a queue that may refuse it without
    /// having to put it back afterwards: nothing is taken until it has landed,
    /// so the parked order cannot be disturbed by a refusal.
    pub fn front(&self) -> Option<StorageCommand> {
        if self.len > 0 {
            self.queue[0]
        } else {
            self.latest_frontlight
        }
    }

    pub fn pop_front(&mut self) -> Option<StorageCommand> {
        if self.len == 0 {
            return self.latest_frontlight.take();
        }
        let command = self.queue[0].take()?;
        self.queue.copy_within(1..self.len, 0);
        self.len -= 1;
        self.queue[self.len] = None;
        Some(command)
    }

    fn remove(&mut self, slot: usize) {
        if slot >= self.len {
            return;
        }
        self.queue.copy_within(slot + 1..self.len, slot);
        self.len -= 1;
        self.queue[self.len] = None;
    }

    /// Remove a queued open/jump matching `(book_id, loaded_request_tag(request_id) == request_tag)`.
    ///
    /// Preserves unrelated parked commands, `latest_frontlight`, and queue order.
    pub fn cancel_open(&mut self, book_id: u32, request_tag: u16) -> bool {
        let Some(slot) = self.queue[..self.len].iter().position(|parked| {
            matches!(
                parked,
                Some(
                    StorageCommand::OpenBook {
                        request_id,
                        book_id: queued_book,
                        ..
                    } | StorageCommand::JumpChapter {
                        request_id,
                        book_id: queued_book,
                        ..
                    },
                ) if *queued_book == book_id && loaded_request_tag(*request_id) == request_tag
            )
        }) else {
            return false;
        };
        self.remove(slot);
        true
    }
}

/// Holds a Power press until the app has nothing left to hand the storage task.
///
/// Deep sleep is terminal — waking is a fresh boot — so whatever the app is
/// still holding when the panel sleeps is simply gone. The display task does
/// flush before it sleeps, but only its own coalesced record: it cannot see a
/// command parked in the app, and its command channels are separate, so a
/// `Sleep` is picked up ahead of an `OpenBook` already queued behind it.
///
/// A book open is the costly thing to lose that way. It carries the departing
/// book's only close-out position, and nothing reissues it: the reader has
/// already left that book, and the transaction deliberately suppresses the
/// progress record that used to follow. So the press waits for the open to
/// resolve — either outcome will do — rather than racing it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SleepGate {
    deferred: bool,
}

/// What the app still owes before the panel may sleep.
///
/// All three have to be clear. The first two are durability — work that has not
/// reached the storage task cannot survive a terminal sleep. The third is what
/// the panel keeps showing: the sleep screen is drawn from the last frame that
/// reached it, so sleeping between an open answering and its frame settling
/// leaves the reader looking at a book they are no longer in, for as long as
/// the device stays off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SleepBlockers {
    /// A book open was accepted and has not answered yet.
    pub open_unresolved: bool,
    /// Commands are parked, waiting on the next drain to send them.
    pub parked_storage: bool,
    /// An open answered, but the frame resolving it has not settled.
    pub awaiting_open_frame: bool,
    /// An active or queued touch edge slide has not yet finalized/dispatched.
    #[cfg(feature = "touch-ui")]
    pub edge_slide_pending: bool,
}

impl SleepBlockers {
    pub const fn any(self) -> bool {
        #[cfg(feature = "touch-ui")]
        {
            self.open_unresolved
                || self.parked_storage
                || self.awaiting_open_frame
                || self.edge_slide_pending
        }
        #[cfg(not(feature = "touch-ui"))]
        {
            self.open_unresolved || self.parked_storage || self.awaiting_open_frame
        }
    }
}

impl SleepGate {
    pub const fn new() -> Self {
        Self { deferred: false }
    }

    /// A Power press. Returns whether the sleep request goes out now. One
    /// that goes out answers any press held back before it, so that one may
    /// not fire later on its own: left set, it slept the device at the next
    /// settled frame, after whatever press came next.
    pub fn press(&mut self, blockers: SleepBlockers) -> bool {
        if blockers.any() {
            self.deferred = true;
            return false;
        }
        self.deferred = false;
        true
    }

    /// A display cycle ended, or the parked commands went out without one.
    /// Returns whether a press that was held back should go out now; only ever
    /// true once per press.
    pub fn release(&mut self, blockers: SleepBlockers) -> bool {
        if self.deferred && !blockers.any() {
            self.deferred = false;
            return true;
        }
        false
    }

    pub const fn is_deferred(&self) -> bool {
        self.deferred
    }
}

/// Whether a `Loaded` is worth the panel refresh that folding it would cost.
///
/// Every `Loaded` the app renders on costs a full refresh — measured at ~405 ms
/// of panel time on the X3. A page turn used to pay two of them: one when the
/// page changes and the app renders optimistically, and one when storage
/// answers the extend. Measured on device: 31 `view=Reading` renders for 16 page
/// turns, 14.4 s of refresh in a 48.5 s window.
///
/// The second is redundant when the event moves nothing the reader can see. In
/// Reading that is a short list, because the page counter is chapter-relative
/// and drawn from the storage task's own store at render time, not from the
/// numbers in here: the text and the page. `pages`, `chapters`, `chapter_pages`
/// and `current_chapter` are navigation bounds and persistence state — the
/// reducer clamps against them and the chapter overview lists them, and it
/// reloads that list on entry.
///
/// `chapter` is not a visible input to the SD Reading compositor. The firmware
/// selects the body using `request.page`, and the footer derives its
/// chapter-relative counter from `sd_library.chapter_page_position(request.page)`;
/// the SD path bypasses the generic UI model entirely. The
/// [`ReaderState::apply_chapter_cursor`] contract says the same thing:
/// correcting `ReaderState::chapter` is silent because Reading does not display
/// that value. Home, the sleep screen, Chapters, and the persisted position
/// pick the corrected value up when next used.
///
/// The event is *always folded*, and that is the load-bearing half. The
/// background index walk raises the store's page count as it goes and stays
/// deliberately silent about it while the reader is behind its frontier, so the
/// count the app holds is only as fresh as the last event it was handed. Skip
/// the fold and the reader walks to their stale last page, where Next clamps to
/// a no-op: no state change, no command, no repaint, and a walk that will not
/// announce because by its own test the reader is nowhere near *its* frontier.
/// A dead button until the build finishes. So nothing is withheld from the app,
/// and only the repaint is optional.
///
/// Outside Reading the answer is always yes. The saving is a reading-path one,
/// and the other views draw enough of the store (Home's colophon, the chapter
/// overview) that the cost of reasoning about each is worth more than the
/// refresh it would save.
pub const fn loaded_repaints(reading: bool, text_replaced: bool, page_moved: bool) -> bool {
    !reading || text_replaced || page_moved
}

/// The book an open transaction has finished with, whatever it finished as.
///
/// Every ending belongs here. A caller holds the open's bookkeeping, the input
/// gate and the sleep block on this answer, so an ending it does not recognize
/// holds all three until the device reboots. Watch the ending that carries no
/// navigation metadata: it reads like an event about nothing and is exactly as
/// final as the others.
pub const fn open_answered_for(event: &LibraryEvent) -> Option<u32> {
    match *event {
        LibraryEvent::Loaded { book_id, .. }
        | LibraryEvent::BookOpenUnreadable { book_id, .. }
        | LibraryEvent::BookOpenFailed { book_id, .. } => Some(book_id),
        _ => None,
    }
}

/// Whether a terminal reader reply belongs to an earlier request for the
/// same book (including a background failure) while an open is outstanding.
pub const fn is_stale_open_reply(
    event: &LibraryEvent,
    opening_book: Option<u32>,
    opening_request_tag: Option<u16>,
) -> bool {
    match (*event, opening_book, opening_request_tag) {
        (
            LibraryEvent::Loaded {
                book_id,
                request_tag,
                ..
            }
            | LibraryEvent::BookOpenUnreadable {
                book_id,
                request_tag,
            }
            | LibraryEvent::BookOpenFailed {
                book_id,
                request_tag,
                ..
            },
            Some(waiting),
            Some(expected),
        ) => book_id == waiting && request_tag != expected,
        _ => false,
    }
}

/// Whether `event` answers the currently tracked open `(opening_book, opening_request_tag)`.
pub const fn open_answered_by(
    event: &LibraryEvent,
    opening_book: Option<u32>,
    opening_request_tag: Option<u16>,
) -> bool {
    let Some(waiting) = opening_book else {
        return false;
    };
    match *event {
        LibraryEvent::Loaded {
            book_id,
            request_tag,
            ..
        }
        | LibraryEvent::BookOpenUnreadable {
            book_id,
            request_tag,
        }
        | LibraryEvent::BookOpenFailed {
            book_id,
            request_tag,
            ..
        } => {
            book_id == waiting
                && match opening_request_tag {
                    Some(expected) => request_tag == expected,
                    None => true,
                }
        }
        _ => false,
    }
}

/// Whether the input gate an open took may be lifted now.
///
/// A dispatched `OpenBook` shuts input off until the open has both *answered*
/// and *landed on the panel*, so a press cannot be read against a screen that
/// still shows the book being left. Two things therefore have to be true, and
/// the gate is lifted by whichever of them finishes last:
///
/// - the open answered — `Loaded` or `BookOpenFailed` cleared `opening_book`;
/// - no frame is in flight for it.
///
/// Reading the second one as "a render cycle just ended" is the trap. It holds
/// for every open that repaints, which is nearly all of them, and it is how the
/// gate was lifted for a long time — but `loaded_repaints` can answer an open
/// with no repaint at all (re-entering Reading on the resident book, at the page
/// it was already on), and that event ends no cycle. Nothing else is coming: the
/// open is over, the panel is already correct, and a gate waiting on a frame
/// nobody owes stays shut for good — every press ignored, sleep deferred, until
/// the battery goes. So the test is whether a frame is *in flight*, which an
/// event arriving between cycles can answer as well as a cycle ending can.
pub const fn open_gate_may_lift(gated: bool, open_unresolved: bool, frame_in_flight: bool) -> bool {
    gated && !open_unresolved && !frame_in_flight
}

/// One repaint owed to the reader after a panel transition that failed.
///
/// A failed flush may have run partially, so the panel is showing the old page,
/// a torn one, or nothing — while the app has moved on regardless: the press was
/// reduced, the page advanced, and the progress record went to the card. The
/// display task answers a failure by forgetting its model of the panel so that
/// the *next* render re-inits and takes the full waveform. This is what makes
/// sure there is a next render: without it the next one is whatever the reader
/// presses, and that press advances the page again — so the page they never saw
/// looks like one the device skipped.
///
/// Until the page-turn announce was suppressed, the extend's `Loaded` arrived
/// just behind the failure and re-rendered. That was recovery by accident of
/// event order, and only for turns storage answered with an event; the repaint
/// is owed either way, so the app asks for it here rather than depending on
/// there.
///
/// Bounded at one per frame that reaches the panel. A panel that fails its retry
/// is not coming back this cycle, and repainting into it on every failure would
/// spend the display task and the battery on a reader who can still press their
/// way out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepaintRetry {
    spent: bool,
}

impl RepaintRetry {
    pub const fn new() -> Self {
        Self { spent: false }
    }

    /// A panel transition failed. Returns whether the app repaints current
    /// state now; only ever true once until a frame settles.
    pub fn failed(&mut self) -> bool {
        if self.spent {
            return false;
        }
        self.spent = true;
        true
    }

    /// A frame reached the panel. The next failure is a fresh one, so it gets
    /// its own retry.
    pub fn settled(&mut self) {
        self.spent = false;
    }
}

/// Where the reader sits before a book-open transaction, so an abort can put
/// it back. Held by the app task, which is the only place that still knows.
///
/// Carries the departing book's navigation bounds as well as its position. The
/// Library confirm that starts an open resets those bounds to a one-page book,
/// and no `Loaded` ever arrives to correct them for a switch that did not
/// happen — so restoring the page alone would leave the reader on the right
/// page of a book the reducer believes is one page long, and the next page turn
/// would clamp them to the start and persist it.
///
/// RAM: `sd_chapter_pages` (128 entries) makes this 276 bytes rather than 20,
/// held in one `Option` in the app task's arena while an open is inflight. The
/// alternative — not clobbering the bounds until the open is accepted — would
/// have to move that decision out of the reducer, which is where the shape of a
/// freshly selected book belongs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BookOpenRollback {
    pub book_id: u32,
    pub chapter: u16,
    pub page: u32,
    /// The layout `page` was counted under. Restored with the page it
    /// describes: a page carrying the wrong stamp reads as current, and the
    /// next open of this book resumes at a number that means something else
    /// rather than resolving the stored place.
    pub page_layout: Option<u16>,
    pub view: AppView,
    pub selection: u16,
    pub sd_page_count: u32,
    pub sd_total_pages: u32,
    pub sd_chapter_count: u16,
    pub sd_chapter_pages: [u16; MAX_SD_CHAPTERS],
    pub sd_chapter_subsections: [u8; MAX_SD_CHAPTER_SUBSECTIONS / 8],
    pub chapters_expanded: Option<u16>,
    #[cfg(feature = "touch-ui")]
    pub touch_viewport_start: u16,
    #[cfg(feature = "touch-ui")]
    pub library_browse_epoch: u32,
    #[cfg(feature = "touch-ui")]
    pub catalog_epoch: u32,
    #[cfg(feature = "touch-ui")]
    pub active_book_epoch: Option<u32>,
    #[cfg(feature = "touch-ui")]
    pub library_return_origin: ReturnOrigin,
    #[cfg(feature = "touch-ui")]
    pub settings_return_origin: ReturnOrigin,
    #[cfg(feature = "touch-ui")]
    pub reading_overlay: ReadingOverlay,
    #[cfg(feature = "touch-ui")]
    pub touch_place_pending: bool,
    #[cfg(feature = "touch-ui")]
    pub orientation: DisplayOrientation,
    #[cfg(feature = "touch-ui")]
    pub font_size: FontSize,
    #[cfg(feature = "touch-ui")]
    pub line_spacing: LineSpacing,
    #[cfg(feature = "touch-ui")]
    pub font_weight: FontWeight,
    #[cfg(feature = "touch-ui")]
    pub font_family: FontFamily,
    #[cfg(feature = "touch-ui")]
    pub font_pack: u8,
    #[cfg(feature = "touch-ui")]
    pub alignment: Alignment,
    #[cfg(feature = "touch-ui")]
    pub margins: Margins,
    #[cfg(feature = "touch-ui")]
    pub image_mode: ImageMode,
}

impl BookOpenRollback {
    /// Fold a font pack rescan ([`LibraryEvent::CustomFont`]) that arrives
    /// while the open is in flight. The rollback names its pack by place, so
    /// one whose place now holds another pack is lost, and restoring falls
    /// back as it does for a pack the card no longer has.
    pub fn font_packs_rescanned(&mut self, kept: u8) {
        self.page_layout = self
            .page_layout
            .map(|stamp| stamp_after_font_rescan(stamp, kept));
        #[cfg(feature = "touch-ui")]
        if self.font_family == FontFamily::Custom && !font_pack_kept(kept, self.font_pack) {
            self.font_pack = display::font::LOST_FONT_PACK;
        }
    }
}

/// Whether the place `pack` names the same font pack it did before a rescan,
/// by the `kept` bits of [`LibraryEvent::CustomFont`].
pub const fn font_pack_kept(kept: u8, pack: u8) -> bool {
    pack < display::font::MAX_FONT_PACKS && kept >> pack & 1 != 0
}

/// Whether a font pack rescan took the typeface away from the page being
/// read. The storage task still holds the book in that typeface, so the app
/// owes the open that sets it again, and the frame that goes with it.
pub fn reading_typeface_lost(before: &ReaderState, after: &ReaderState) -> bool {
    before.view == AppView::Reading
        && after.view == AppView::Reading
        && before.font_family == FontFamily::Custom
        && after.font_family != FontFamily::Custom
}

/// Returns the open to send after `event`, the answer to the awaited open,
/// when a font pack rescan took the typeface away while it was in flight.
/// It carries no departing record: the book landed in whatever pack took the
/// place, and saving that page would replace the reader's own.
pub fn reopen_after_lost_typeface(
    event: &LibraryEvent,
    state: &ReaderState,
    request_id: u32,
) -> Option<StorageCommand> {
    let LibraryEvent::Loaded {
        book_id,
        layout_stamp: Some(stamp),
        ..
    } = *event
    else {
        return None;
    };
    let landed = display::font::typeface_from_u8(stamped_typeface(stamp.raw()));
    if book_id != state.book_id
        || state.view != AppView::Reading
        || state.font_family == FontFamily::Custom
        || !matches!(landed, Some((FontFamily::Custom, _)))
    {
        return None;
    }
    let index = ReaderSource::from_book_id(book_id).sd_index()?;
    let fence = active_book_fence(state);
    #[cfg(feature = "touch-ui")]
    if state.input_model == UiInputModel::TouchFirst && fence.is_none() {
        return None;
    }
    let pointer = Some(PointerSettings::from_persisted(state.persisted()));
    Some(open_book_command(
        state, index, request_id, None, pointer, fence,
    ))
}

/// How a book-open transaction ended.
///
/// The policy is deliberately strict, and the strictness is what removes the
/// need to queue partially finished switches: the reader either completes the
/// move or stays wholly on the book it started from, so there is never a
/// half-applied switch for a later command to reconcile.
///
/// A book that will not open is deliberately not an outcome here. By that
/// point the card has been read over and the previous book is no longer
/// resident, so "keep the old book" would mean showing its title with nothing
/// behind it; the reader is better served by the load error on the book it
/// actually asked for. The departing page is safe either way — step one wrote
/// it before the open was attempted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookOpenOutcome {
    /// Departing position written, book opened, global pointer moved.
    Opened,
    /// The departing book's position never reached the card, so the open was
    /// not attempted. The reader stays where it was and owes that position.
    KeptBookPositionUnwritten,
    /// The book is open and readable, but the global pointer still names the
    /// old one, so a reboot before the retry returns there. Recoverable: the
    /// new record is owed to the card and rides the next flush.
    OpenedPointerOwed,
}

/// Resolves a book-open transaction from which of its two writes landed.
///
/// `pointer_stored` is only meaningful once `previous_stored` holds: the
/// transaction stops at the first failure, and the ordering here mirrors that.
pub const fn book_open_outcome(previous_stored: bool, pointer_stored: bool) -> BookOpenOutcome {
    if !previous_stored {
        BookOpenOutcome::KeptBookPositionUnwritten
    } else if !pointer_stored {
        BookOpenOutcome::OpenedPointerOwed
    } else {
        BookOpenOutcome::Opened
    }
}

impl BookOpenOutcome {
    /// Whether the reader ends up on the book the open asked for.
    pub const fn book_changed(self) -> bool {
        matches!(self, Self::Opened | Self::OpenedPointerOwed)
    }
}

/// The storage command a reader-state transition owes, if any.
///
/// Lives here rather than in the firmware task so the dispatch rules are
/// host-testable — above all that a book change produces exactly one command,
/// carrying the departing book's position, rather than an open plus a
/// separate write that a full channel could separate them.
///
/// `request_id` is supplied by the caller because the firmware's counter is a
/// task-owned atomic; the value only has to be the one the storage task will
/// compare against `LATEST_READER_REQUEST_ID`.
fn library_return_without_open(previous: &ReaderState, next: &ReaderState) -> bool {
    #[cfg(feature = "touch-ui")]
    let touch_return = previous.input_model == UiInputModel::TouchFirst
        && previous.library_return_origin == ReturnOrigin::Reading;
    #[cfg(not(feature = "touch-ui"))]
    let touch_return = false;
    previous.view == AppView::Library
        && next.view == AppView::Reading
        && (touch_return || previous.page_return)
        && previous.book_id == next.book_id
        && previous.library_browse.is_idle()
        && next.library_browse.is_idle()
}

fn settings_return_to_reading(previous: &ReaderState, next: &ReaderState) -> bool {
    #[cfg(feature = "touch-ui")]
    let touch_return = previous.input_model == UiInputModel::TouchFirst
        && previous.settings_return_origin == ReturnOrigin::Reading;
    #[cfg(not(feature = "touch-ui"))]
    let touch_return = false;
    previous.view == AppView::Settings
        && next.view == AppView::Reading
        && (touch_return || previous.page_return)
        && previous.book_id == next.book_id
}

/// Active-book catalog fence for `TouchFirst` SD reader commands so any index
/// reused across a catalog rebuild is rejected by storage rather than silently
/// addressing another book.
#[cfg(feature = "touch-ui")]
fn active_book_fence(state: &ReaderState) -> Option<u32> {
    if state.input_model == UiInputModel::TouchFirst {
        state.active_book_epoch
    } else {
        None
    }
}

#[cfg(not(feature = "touch-ui"))]
const fn active_book_fence(_state: &ReaderState) -> Option<u32> {
    None
}

#[cfg(feature = "touch-ui")]
fn has_stale_touch_sd_book(state: &ReaderState) -> bool {
    state.has_stale_touch_sd_book()
}

#[cfg(not(feature = "touch-ui"))]
const fn has_stale_touch_sd_book(_state: &ReaderState) -> bool {
    false
}

#[cfg(feature = "touch-ui")]
fn has_epoch_mismatched_touch_sd_book(previous: &ReaderState, next: &ReaderState) -> bool {
    previous.input_model == UiInputModel::TouchFirst
        && ReaderSource::from_book_id(previous.book_id).is_sd()
        && next.catalog_epoch != 0
        && previous.active_book_epoch != Some(next.catalog_epoch)
}

#[cfg(not(feature = "touch-ui"))]
const fn has_epoch_mismatched_touch_sd_book(_previous: &ReaderState, _next: &ReaderState) -> bool {
    false
}

pub fn storage_command_for_transition(
    previous: &ReaderState,
    next: &ReaderState,
    request_id: u32,
) -> Option<StorageCommand> {
    #[cfg(feature = "touch-ui")]
    let touch_first = next.input_model == UiInputModel::TouchFirst;
    #[cfg(not(feature = "touch-ui"))]
    let touch_first = false;
    let index = ReaderSource::from_book_id(next.book_id).sd_index()?;
    // Entering the overview loads the full chapter list into the section
    // buffer; the reading section reloads on exit.
    if next.view == AppView::Chapters && previous.view != AppView::Chapters {
        let fence = active_book_fence(previous).or_else(|| active_book_fence(next));
        if touch_first && fence.is_none() {
            return None;
        }
        return Some(StorageCommand::LoadChapters {
            request_id,
            book_id: next.book_id,
            index,
            catalog_epoch: fence,
        });
    }
    if next.view != AppView::Reading {
        return None;
    }

    // Leaving Library for a book is the row-open path, whether or not the row
    // names the book already being read: storage resolved it against a
    // catalog and answered with its number, and a scan between that answer
    // and this open would leave the number naming something else. Returning
    // from Library or Settings to the active Reading session via Back/HomeTap
    // in `TouchFirst` mode skips the `row_open` close-out while still fencing
    // the open against the catalog epoch that established `book_id`.
    //
    // Read from the diff, which cannot tell a row naming the current book
    // from staying put. Firmware holds the answering event and stamps the
    // epoch from it, overriding this; see `dispatch_transition_storage`.
    let library_return = library_return_without_open(previous, next);
    let settings_return = settings_return_to_reading(previous, next);
    let row_open = previous.view == AppView::Library && !library_return;
    let fence = if row_open {
        Some(next.catalog_epoch)
    } else if library_return || settings_return {
        let fence = active_book_fence(previous);
        if touch_first && fence.is_none() {
            return None;
        }
        fence
    } else {
        let fence = active_book_fence(next).or_else(|| active_book_fence(previous));
        if touch_first && fence.is_none() {
            return None;
        }
        fence
    };
    // A row open closes out the book in hand even when the row carries the
    // same number: after a rescan that number can name another book, and only
    // storage can tell. Storage writes nothing for a book it holds nothing
    // under, so a number the app was merely defaulted to costs no write.
    if previous.book_id != next.book_id || row_open {
        // The cases that close out the book being left. Everything the
        // switch owes rides in this command.
        //
        // Unless the book being left could not be read or its `TouchFirst`
        // session was already invalidated after a catalog change (or lags the
        // arriving catalog epoch). Its real position was already flushed before
        // the catalog rebuild; writing a speculative position accumulated after
        // a dropped `Scanned` would overwrite the saved position on disk. Still
        // carry `pointer` so the newly selected book updates STATEA/B.
        let skip_departing = previous.book_unreadable()
            || has_stale_touch_sd_book(previous)
            || has_epoch_mismatched_touch_sd_book(previous, next);
        let departing = (!skip_departing).then(|| departing_record(previous, next));
        let pointer = Some(PointerSettings::from_persisted(next.persisted()));
        return Some(open_book_command(
            next, index, request_id, departing, pointer, fence,
        ));
    }

    if previous.view != AppView::Reading {
        if previous.view == AppView::Chapters {
            let chapters_fence = active_book_fence(previous).or_else(|| active_book_fence(next));
            if touch_first && chapters_fence.is_none() {
                return None;
            }
            // The buffer held the TOC, so the section always reloads. A new
            // chapter selection resolves its page from the on-disk TOC; a
            // plain back-out just reloads the page we left. A chapter past
            // the resident page table has no page the app could name, so
            // the TOC resolves it whether or not it is the one being read:
            // an extend there would ask for page 0 and write it as progress.
            // Confirm replaces the page with its TOC placeholder; Back
            // keeps the reading page even if the list cursor moved.
            let past_table =
                usize::from(next.chapter) >= MAX_SD_CHAPTERS && next.page != previous.page;
            // A font pack rescan took the typeface away under the list, so
            // the page left is a number in a layout that is gone.
            let layout_gone = next
                .page_layout
                .is_some_and(|counted| counted != next.layout_stamp());
            let picked_under_it = layout_gone && next.page != previous.page;
            return if next.chapter != previous.chapter || past_table || picked_under_it {
                Some(StorageCommand::JumpChapter {
                    request_id,
                    book_id: next.book_id,
                    index,
                    catalog_epoch: chapters_fence,
                    chapter: next.chapter,
                    origin_chapter: previous.chapter,
                    origin_page: previous.page,
                    type_settings: next.type_settings(),
                    portrait: is_portrait(next.orientation),
                })
            } else if layout_gone {
                // The storage task saved the place before it listed the packs.
                let pointer = Some(PointerSettings::from_persisted(next.persisted()));
                Some(open_book_command(
                    next,
                    index,
                    request_id,
                    None,
                    pointer,
                    chapters_fence,
                ))
            } else {
                Some(extend_section_command(next, index, request_id))
            };
        }
        // An unchanged book id no longer proves the store holds its
        // pages: boot restore and the scan default set the active book
        // without loading anything. Entering Reading always requests
        // the section; an already-loaded book answers from RAM without
        // an SD session.
        let mut command = open_book_command(next, index, request_id, None, None, fence);
        if library_return || settings_return {
            if let StorageCommand::OpenBook {
                ref mut resume_at_start,
                ..
            } = command
            {
                *resume_at_start = false;
            }
        }
        return Some(command);
    }

    if previous.layout_stamp() != next.layout_stamp() {
        // In-place layout changes while Reading (such as the TouchTypeSheet)
        // must save the departing content anchor under the OLD layout first
        // and then reopen with `resolve_place: true` under the new layout.
        // Passing `previous.persisted()` keeps the departing state intact on
        // refused close-out while `OpenSequence::pointer_record` applies
        // `next.type_settings()` to the global state pointer on success.
        let departing = (!previous.book_unreadable()).then(|| previous.persisted());
        let pointer = Some(PointerSettings::from_persisted(next.persisted()));
        let relayout_fence = active_book_fence(previous);
        if touch_first && relayout_fence.is_none() {
            return None;
        }
        return Some(open_book_command(
            next,
            index,
            request_id,
            departing,
            pointer,
            relayout_fence,
        ));
    }

    #[cfg(feature = "touch-ui")]
    if touch_first
        && previous.view == AppView::Reading
        && next.touch_chapter_jump_seq != previous.touch_chapter_jump_seq
    {
        let jump_fence = active_book_fence(previous).or_else(|| active_book_fence(next))?;
        return Some(StorageCommand::JumpChapter {
            request_id,
            book_id: next.book_id,
            index,
            catalog_epoch: Some(jump_fence),
            chapter: next.chapter,
            origin_chapter: previous.chapter,
            origin_page: previous.page,
            type_settings: next.type_settings(),
            portrait: is_portrait(next.orientation),
        });
    }

    if previous.page != next.page || previous.chapter != next.chapter {
        if touch_first && active_book_fence(next).is_none() {
            return None;
        }
        return Some(extend_section_command(next, index, request_id));
    }

    None
}

/// Confirming a row on the Library actions sheet owes storage one command:
/// the transition out of `Sheet` into `Busy` is the pick. Back and the
/// summoning key dismiss to `None`, which owes nothing — the two exits
/// are distinct states, so the transition cannot be mistaken for a cancel.
pub fn library_action_command_for_transition(
    previous: &ReaderState,
    next: &ReaderState,
) -> Option<StorageCommand> {
    let (
        LibraryMenu::Sheet { .. },
        LibraryMenu::Busy {
            action,
            index,
            request_id,
        },
    ) = (previous.library_menu, next.library_menu)
    else {
        return None;
    };
    // Exhaustive over the action on purpose. Every `Busy` is a promise that
    // some command is on its way to settle it, so an action added without a
    // command here would hang the Library list on "…" forever. Naming the
    // variants makes that a build failure instead.
    Some(match action {
        LibraryAction::Details => return None, // Details never transitions to Busy.
        LibraryAction::ClearCache => StorageCommand::ClearBookCache {
            request_id,
            // The row and the listing it was a row *in*, together: neither
            // half means anything without the other by the time the storage
            // task gets to it.
            index,
            browse_epoch: next.library_browse_epoch,
        },
    })
}

/// Moving through the folder tree owes storage one command: the transition
/// into a new wait is the press.
///
/// Same shape as [`library_action_command_for_transition`], and for the same
/// reason: a wait the app enters is a promise that some command is on its way
/// to end it, and deriving the command from the transition is what keeps the
/// two from being added apart.
pub fn library_browse_command_for_transition(
    previous: &ReaderState,
    next: &ReaderState,
) -> Option<StorageCommand> {
    // A wait keeps its id for as long as it lasts, so a new id is a new
    // wait, whether it began from `Idle` or took the place of an older one.
    if next.library_browse.request_id() == previous.library_browse.request_id() {
        return None;
    }
    // Exhaustive on purpose, like the actions sheet's: a wait added without a
    // command here would hold the Library rail forever.
    match next.library_browse {
        LibraryBrowse::Idle => None,
        LibraryBrowse::Choosing {
            index,
            request_id,
            browse_epoch,
            ..
        } => Some(StorageCommand::ChooseLibraryRow {
            request_id,
            index,
            browse_epoch,
        }),
        LibraryBrowse::Leaving {
            request_id,
            browse_epoch,
        } => Some(StorageCommand::LeaveLibraryFolder {
            request_id,
            browse_epoch,
        }),
        LibraryBrowse::Relisting {
            request_id,
            browse_epoch,
            selection,
        } => Some(StorageCommand::AdoptTitleIndex {
            request_id,
            browse_epoch,
            selection,
        }),
        LibraryBrowse::Locating { request_id, .. } => {
            Some(StorageCommand::ShowBookFolder { request_id })
        }
    }
}

/// An open of `state`'s book, closing out `previous` when this changes books.
///
/// `catalog_epoch` names the catalog `index` was resolved in, for an open
/// whose index came from somewhere other than the catalog being opened
/// against. Storage refuses one whose catalog has since been replaced, since
/// the number would name a different book. `None` for an open that resolves
/// its own index against the catalog in hand, which has nothing to be stale
/// against.
/// The departing book's record as an open carries it: the book, place and
/// identity being left, under the settings the reader has now. The close-out
/// reads only the book and place; the new pointer takes these settings, so
/// they must be the arriving state's when a switch also changes them.
fn departing_record(previous: &ReaderState, next: &ReaderState) -> PersistedAppState {
    let now = next.persisted();
    PersistedAppState {
        shell_orientation: now.shell_orientation,
        reading_orientation: now.reading_orientation,
        refresh_policy: now.refresh_policy,
        font_size: now.font_size,
        line_spacing: now.line_spacing,
        font_weight: now.font_weight,
        font_family: now.font_family,
        front_buttons: now.front_buttons,
        alignment: now.alignment,
        margins: now.margins,
        clock_format: now.clock_format,
        font_list: now.font_list,
        image_mode: now.image_mode,
        frontlight_available: now.frontlight_available,
        frontlight_brightness: now.frontlight_brightness,
        frontlight_warmth: now.frontlight_warmth,
        ..previous.persisted()
    }
}

pub fn open_book_command(
    state: &ReaderState,
    index: u16,
    request_id: u32,
    previous: Option<PersistedAppState>,
    pointer: Option<PointerSettings>,
    catalog_epoch: Option<u32>,
) -> StorageCommand {
    StorageCommand::OpenBook {
        request_id,
        book_id: state.book_id,
        index,
        catalog_epoch,
        chapter: state.chapter,
        target_pages: state.page.min(u16::MAX as u32) as u16,
        type_settings: state.type_settings(),
        font_list: state.persisted().font_list,
        portrait: is_portrait(state.orientation),
        previous,
        pointer,
        // The page in hand was counted under another layout, so it names
        // nothing in the one this open adopts. The stored place is the only
        // thing that still means where the reader was.
        resolve_place: state.page_layout != Some(state.layout_stamp()),
        resume_at_start: true,
    }
}

pub fn extend_section_command(state: &ReaderState, index: u16, request_id: u32) -> StorageCommand {
    StorageCommand::ExtendSection {
        request_id,
        book_id: state.book_id,
        index,
        catalog_epoch: active_book_fence(state),
        chapter: state.chapter,
        target_pages: state.page.min(u16::MAX as u32) as u16,
        type_settings: state.type_settings(),
        portrait: is_portrait(state.orientation),
    }
}

/// Persists `state`'s progress, fenced with `active_book_epoch` for
/// `TouchFirst` SD books so stale pre-invalidation writes are dropped on disk.
/// When the current `TouchFirst` SD session is already stale, persists only
/// global settings via `StoreSettings` without touching book identity/position.
pub fn store_progress_command(state: &ReaderState) -> StorageCommand {
    let is_sd = ReaderSource::from_book_id(state.book_id).is_sd();
    if has_stale_touch_sd_book(state)
        || (is_sd && state.view == AppView::Settings && active_book_fence(state).is_some())
    {
        return StorageCommand::StoreSettings {
            state: state.persisted(),
        };
    }
    let catalog_epoch = if is_sd {
        active_book_fence(state)
    } else {
        None
    };
    StorageCommand::StoreProgress {
        state: state.persisted(),
        catalog_epoch,
    }
}

/// The sync session's storage-admission rules. Granting the loan is one-way:
/// the EPUB scratch becomes radio heap, so every scratch-using storage command
/// is refused from then on and only the session-ending software reset brings
/// the reader pipeline back. Progress writes stay alive (they are cheap and
/// harmless), the portal stores credentials, and uploads only make sense
/// while the browser shelf is being served.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SyncSession {
    /// The reader pipeline owns the scratch; ordinary storage work runs.
    #[default]
    Idle,
    /// The scratch is loaned to the radio until the session-ending reset.
    Loaned,
}

impl SyncSession {
    /// Whether a storage command may run in the current session state.
    pub fn admits(&self, command: &StorageCommand) -> bool {
        match self {
            // Uploads arrive from the browser shelf, which only exists once
            // the session is serving; outside it the command is a stray.
            SyncSession::Idle => !matches!(command, StorageCommand::ReceiveUpload),
            SyncSession::Loaned => matches!(
                command,
                StorageCommand::StoreProgress { .. }
                    | StorageCommand::StoreSettings { .. }
                    | StorageCommand::StoreFrontlight(_)
                    | StorageCommand::StoreWifiCredentials(_)
                    // Learned at the moment of joining, which is inside the
                    // session; refusing it here would drop every hint.
                    | StorageCommand::StoreWifiApHint { .. }
                    | StorageCommand::ReceiveUpload
            ),
        }
    }

    /// Whether the session is running, i.e. the loan has been granted.
    /// Render-path catalog reads stop once this is true: the browser shelf
    /// may be rewriting the card underneath, and the visible surface is the
    /// Sync screen anyway.
    pub fn active(&self) -> bool {
        matches!(self, SyncSession::Loaned)
    }

    /// One-way transition: the display task has dismantled the scratch and
    /// shipped it to the wifi task.
    pub fn loan_granted(&mut self) {
        *self = SyncSession::Loaned;
    }
}

/// Station credentials as a bounded Copy message: what the onboarding
/// portal captures and what `/READER/WIFI.BIN` stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiCredentials {
    pub ssid: [u8; 32],
    pub ssid_len: u8,
    pub password: [u8; 64],
    pub password_len: u8,
}

impl WifiCredentials {
    /// Decode the onboarding form before publishing any saved credentials.
    /// Every field it reads must decode within its UTF-8 byte budget. An
    /// invalid typed name must not fall back to the dropdown, nor a bad
    /// password to empty. The form sends all three fields, including
    /// explicitly empty values; the dropdown is read only for a blank name.
    pub fn from_portal_form(body: &[u8]) -> Option<Self> {
        let mut ssid_buf = [0u8; 32];
        let mut custom_ssid_buf = [0u8; 32];
        let mut pass_buf = [0u8; 64];
        let custom = proto::captive::form_value(body, "ssid_custom", &mut custom_ssid_buf)?;
        // A valid typed name takes precedence, so the dropdown is read only
        // when the name is blank: a scanned SSID the browser re-encodes past
        // 32 bytes (it submits a bare LF as CRLF) must not refuse a typed one.
        let ssid = if custom.is_empty() {
            proto::captive::form_value(body, "ssid", &mut ssid_buf)?
        } else {
            custom
        };
        let password = proto::captive::form_value(body, "pass", &mut pass_buf)?;
        Self::from_strs(ssid, password)
    }

    pub fn from_strs(ssid: &str, password: &str) -> Option<Self> {
        if ssid.is_empty() || ssid.len() > 32 || password.len() > 64 {
            return None;
        }
        let mut record = Self {
            ssid: [0; 32],
            ssid_len: ssid.len() as u8,
            password: [0; 64],
            password_len: password.len() as u8,
        };
        record.ssid[..ssid.len()].copy_from_slice(ssid.as_bytes());
        record.password[..password.len()].copy_from_slice(password.as_bytes());
        Some(record)
    }

    pub fn ssid(&self) -> &str {
        core::str::from_utf8(&self.ssid[..self.ssid_len.min(32) as usize]).unwrap_or("")
    }

    pub fn password(&self) -> &str {
        core::str::from_utf8(&self.password[..self.password_len.min(64) as usize]).unwrap_or("")
    }

    pub fn ssid_message(&self) -> WifiSsid {
        WifiSsid {
            bytes: self.ssid,
            len: self.ssid_len,
        }
    }
}

/// Which access point the station last associated through, for a directed
/// join that skips the all-channel sweep.
///
/// A hint and nothing more: the join falls back to a full scan whenever it
/// is missing, stale, or simply does not answer. Keyed to an SSID on disk
/// (see `proto::nvm::WifiApHintRecord`), but by the time one reaches here
/// the storage task has already proven it belongs to the network being
/// joined, so this carries only the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiApHint {
    pub bssid: [u8; 6],
    /// 1-14, never zero — the storage side refuses anything else.
    pub channel: u8,
}

/// A network name alone, as a bounded Copy message: what the Wireless
/// screen shows. Events carry this instead of `WifiCredentials` so the
/// password never travels further than the radio and the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiSsid {
    pub bytes: [u8; 32],
    pub len: u8,
}

impl WifiSsid {
    pub fn new(ssid: &str) -> Option<Self> {
        if ssid.is_empty() || ssid.len() > 32 {
            return None;
        }
        let mut message = Self {
            bytes: [0; 32],
            len: ssid.len() as u8,
        };
        message.bytes[..ssid.len()].copy_from_slice(ssid.as_bytes());
        Some(message)
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len.min(32) as usize]).unwrap_or("")
    }
}

/// The onboarding hotspot's SSID, built from this device's MAC address.
///
/// Per device rather than per board. Two readers running this firmware raise
/// two hotspots, and a name that only said which model it was would leave a
/// pair of the same model indistinguishable in a Wi-Fi list — where some
/// clients collapse identical SSIDs into one row and give no way to pick. The
/// screen names the network the join QR points at, so whatever is on screen
/// has to match exactly one entry in the list.
///
/// Stored as the three MAC bytes it varies by, not as the finished string: this
/// rides `SyncEvent::PortalUp` into a `RenderRequest` that sits four deep in a
/// channel, and ten of the sixteen characters are a prefix that never
/// changes. [`Self::write_into`] spells it out into a caller's buffer, which
/// costs a stack frame rather than `.bss`.
///
/// It travels from the firmware because that is the only layer that can read a
/// MAC. Nothing here is keyed on the board, so a new one inherits it with
/// nothing to remember.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PortalSsid {
    tail: [u8; 3],
}

impl PortalSsid {
    /// `CALENDULA-` plus six hex digits.
    pub const LEN: usize = 16;
    const PREFIX: &'static [u8] = b"CALENDULA-";

    /// Fixed value for the emulators' synthetic portal flow, so golden frames
    /// render deterministically. Never used on hardware, where the tail comes
    /// from the MAC.
    pub const EMULATOR_DEMO: Self = Self {
        tail: [0xDE, 0x11, 0x0A],
    };

    /// The name for a device whose MAC ends in these three bytes.
    ///
    /// Three because that is the widest device-specific part a MAC is sure to
    /// carry: no IEEE allocation block holds more than 2^24 addresses, so
    /// within any one block the low three bytes are distinct. Two readers
    /// whose MACs come from the same block cannot share a name.
    ///
    /// Between blocks they can, and one vendor may hold several — so "same
    /// silicon" does not settle it either. There is no single likelihood to
    /// quote for that: a 24-bit allocation prefix leaves all three bytes
    /// varying, a 36-bit one leaves twelve bits, so how much of the tail is
    /// really free depends on how the blocks were handed out. This is a
    /// discriminator, not an identifier.
    ///
    /// Mixing the whole 48-bit address down to three bytes would buy a
    /// uniform chance instead of that ragged one, at the cost of a suffix
    /// nobody can read off a MAC — which is worth more when two devices are
    /// on the bench than the difference between unlikely and unlikelier.
    pub const fn from_mac_tail(tail: [u8; 3]) -> Self {
        Self { tail }
    }

    /// Spell the name into `buf` and borrow it back.
    pub fn write_into<'a>(&self, buf: &'a mut [u8; Self::LEN]) -> &'a str {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        buf[..Self::PREFIX.len()].copy_from_slice(Self::PREFIX);
        let at = Self::PREFIX.len();
        buf[at] = HEX[usize::from(self.tail[0] >> 4)];
        buf[at + 1] = HEX[usize::from(self.tail[0] & 0x0F)];
        buf[at + 2] = HEX[usize::from(self.tail[1] >> 4)];
        buf[at + 3] = HEX[usize::from(self.tail[1] & 0x0F)];
        buf[at + 4] = HEX[usize::from(self.tail[2] >> 4)];
        buf[at + 5] = HEX[usize::from(self.tail[2] & 0x0F)];
        // Prefix and hex digits alike are ASCII by construction.
        core::str::from_utf8(buf).unwrap_or("")
    }
}

/// The onboarding hotspot's WPA2 PSK, minted fresh from the hardware RNG
/// each time the portal starts. It rides `SyncEvent::PortalUp` into
/// `SyncStatus` so the Wireless screen can render the join QR and the
/// manual-join password text — the display is the only channel that
/// carries it, so nothing secret lives in the repo or the release binary.
/// Always exactly [`PortalPsk::LEN`] ASCII characters from
/// [`PSK_ALPHABET`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PortalPsk {
    bytes: [u8; PortalPsk::LEN],
}

impl core::fmt::Debug for PortalPsk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PortalPsk")
            .field("bytes", &"[REDACTED]")
            .finish()
    }
}

/// Alphabet for the per-session portal PSK: ASCII alphanumerics minus
/// the hand-typing-ambiguous 0/O/1/I/l/i/o (phones that cannot scan
/// type it from the screen) and nothing the `WIFI:` QR payload needs
/// escaped (`\ ; , : "`). 55 characters. Lives here rather than in the
/// firmware's minting code so [`PortalPsk::EMULATOR_DEMO`] is
/// host-testable against it.
pub const PSK_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghjkmnpqrstuvwxyz";

impl PortalPsk {
    pub const LEN: usize = 16;

    /// Fixed value for the emulators' synthetic portal flow, so golden
    /// frames render deterministically. Sixteen characters from the same
    /// unambiguous alphabet the firmware mints from; never used on
    /// hardware.
    pub const EMULATOR_DEMO: Self = Self {
        bytes: *b"emudemqpsk234567",
    };

    /// Constructs a PSK, refusing any byte outside [`PSK_ALPHABET`] —
    /// which also rules out non-ASCII bytes and the characters the
    /// `WIFI:` QR payload would need escaped.
    pub fn new(bytes: [u8; Self::LEN]) -> Option<Self> {
        if bytes.iter().all(|b| PSK_ALPHABET.contains(b)) {
            Some(Self { bytes })
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        // PSK_ALPHABET is pure ASCII, so validated bytes are always UTF-8.
        core::str::from_utf8(&self.bytes).unwrap_or("")
    }

    pub const fn bytes(&self) -> [u8; Self::LEN] {
        self.bytes
    }
}

/// The secret in one serving session's address, `http://<ip>/<token>`.
///
/// Every shelf route sits behind it, so a device that only shares the
/// network cannot list, add or delete books. It is minted per session and
/// leaves the reader only on its screen: no page may repeat it.
/// Six characters of [`SHELF_TOKEN_ALPHABET`] are about 29 bits, short
/// enough to type, and guesses can only be made against the live server.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ShelfToken {
    bytes: [u8; ShelfToken::LEN],
}

impl core::fmt::Debug for ShelfToken {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ShelfToken")
            .field("bytes", &"[REDACTED]")
            .finish()
    }
}

/// Alphabet for [`ShelfToken`]: digits and lowercase letters without the
/// look-alikes 0/1/i/l/o. One case only, since a phone keyboard makes mixed
/// case slow to type. Nothing here needs escaping in a URL.
pub const SHELF_TOKEN_ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";

impl ShelfToken {
    pub const LEN: usize = 6;

    /// Fixed value for the emulators and for `powercut-selftest` builds,
    /// whose host script cannot read the screen. A shipping build mints its
    /// own.
    pub const DEMO: Self = Self { bytes: *b"k7mfqx" };

    /// Constructs a token, refusing any byte outside
    /// [`SHELF_TOKEN_ALPHABET`].
    pub fn new(bytes: [u8; Self::LEN]) -> Option<Self> {
        bytes
            .iter()
            .all(|byte| SHELF_TOKEN_ALPHABET.contains(byte))
            .then_some(Self { bytes })
    }

    pub fn as_str(&self) -> &str {
        // SHELF_TOKEN_ALPHABET is pure ASCII, so this is always UTF-8.
        core::str::from_utf8(&self.bytes).unwrap_or("")
    }

    /// The length of the leading `/<token>` of a request path, or `None`
    /// for a request the session must refuse. The token is only accepted as
    /// the whole first segment. Letter case is ignored, because a keyboard
    /// may capitalize what a person types.
    pub fn strip_path_prefix(&self, path: &[u8]) -> Option<usize> {
        let rest = path.strip_prefix(b"/")?;
        let end = rest
            .iter()
            .position(|byte| matches!(byte, b'/' | b'?'))
            .unwrap_or(rest.len());
        let segment = rest.get(..end)?;
        if segment.len() != Self::LEN {
            return None;
        }
        // Folded over the whole length, so how long a refusal takes does
        // not say how much of a guess was right.
        let mut diff = 0u8;
        for (expected, given) in self.bytes.iter().zip(segment) {
            diff |= expected ^ given.to_ascii_lowercase();
        }
        (diff == 0).then_some(1 + end)
    }
}

/// The name the shelf answers to on the local network, without its `.local`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShelfName {
    /// `calendula`.
    Shared,
    /// `calendula-` and the last three bytes of the MAC, as in the hotspot's
    /// name, for a reader that found another device using the short one.
    Device([u8; 3]),
}

impl ShelfName {
    pub const LEN: usize = PortalSsid::LEN;

    pub fn write_into<'a>(&self, buf: &'a mut [u8; Self::LEN]) -> &'a str {
        let len = match self {
            Self::Shared => PortalSsid::PREFIX.len() - 1,
            Self::Device(_) => Self::LEN,
        };
        let tail = match self {
            Self::Shared => [0; 3],
            Self::Device(tail) => *tail,
        };
        PortalSsid::from_mac_tail(tail).write_into(buf);
        buf.make_ascii_lowercase();
        core::str::from_utf8(&buf[..len]).unwrap_or("")
    }
}

/// Major, minor and patch of a firmware image, or `None` for one that numbers
/// itself some other way.
pub type FirmwareVersion = Option<[u8; 3]>;

/// Where a browser finds the shelf: `http://<ip>/<token>`, or the same with
/// a name in place of the address when the network gave the reader one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ShelfAddress {
    pub ip: [u8; 4],
    pub token: ShelfToken,
    pub name: Option<ShelfName>,
}

impl ShelfAddress {
    /// For the emulators' synthetic session.
    pub const fn demo(ip: [u8; 4]) -> Self {
        Self {
            ip,
            token: ShelfToken::DEMO,
            name: Some(ShelfName::Shared),
        }
    }
}

/// The reader's true chapter for the page just shown.
///
/// The reducer's page map is capped at [`MAX_SD_CHAPTERS`], so past that cap
/// its own idea of the chapter goes stale; only the loaded SD reader has the
/// uncapped map. The display task reads the real one off the page it just
/// rendered and sends it back with the acknowledgement.
///
/// It names the page as well as the book because it is an answer about one
/// particular frame, and the reader need not still be on that frame when the
/// answer lands: input is applied while a render is in flight, and only the
/// repaint waits. Applied without the page check, a correction for the page
/// left behind would pair that chapter with the page moved to — and
/// [`extend_section_command`] reads the two together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChapterCursor {
    pub book_id: u32,
    pub page: u32,
    pub current_chapter: u16,
}

// Bounded Copy messages by design: chapter_pages rides inside the event
// because firmware has no heap to box large variants into.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayEvent {
    /// The frame reached the panel and the render cycle is over.
    ///
    /// Carries the chapter correction for the page just shown, when there is
    /// one. It rides here rather than travelling as its own event because the
    /// app must apply it *before* it clears the render lock — clearing the
    /// lock is what lets the next navigation read `chapter` — and no pair of
    /// separate messages can promise that. They were separate once: the
    /// correction went down whichever channel had room, and the two could be
    /// split across channels the app selects on independently, or the
    /// correction dropped outright while the acknowledgement survived. One
    /// message cannot arrive in the wrong order or half-arrive.
    Settled {
        chapter_cursor: Option<ChapterCursor>,
        /// The firmware question whose frame finished drawing, or `None` when
        /// the render did not draw a question (including undrawn settles).
        firmware_prompt: Option<u8>,
    },
    /// A held-restore frame finished drawing a firmware question after the
    /// upload session closed. Does not clear `rendering` or touch power timers.
    FirmwarePromptShown(u8),
    /// The panel completed a sleep transition. Informational for the app:
    /// like `SleepFailed`, it does not end a render cycle, and the sleep's
    /// handshake may already have been abandoned with render/open work
    /// queued behind the Sleep command — the app must not reset any
    /// bookkeeping on it. Renders are acknowledged individually by
    /// `Settled`/`RefreshFailed` regardless of interleaved sleeps.
    Asleep,
    /// A panel refresh (render flush or wake init) did not complete: the
    /// SPI transfer failed or the BUSY handshake never finished. The
    /// panel's contents are unknown and the frame must not be treated as
    /// shown; this ends the render cycle, so the app clears its render
    /// lock and runs the failed-render recovery.
    RefreshFailed,
    /// A sleep transition failed (progress flush or panel handshake).
    /// Distinct from `RefreshFailed` because it does not end a render
    /// cycle: a render queued behind the sleep command is still pending,
    /// so the app must not clear its render lock over it.
    SleepFailed,
}

/// Outcome of a touch-fenced chapter jump that produced readable text.
/// Recovery pages are not newly chosen reading places.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum JumpLanding {
    Chosen,
    OriginRestored,
    Fallback,
}

/// Everything that moves a page boundary, packed into one number.
///
/// Line spacing is in, unlike the pagination cache's own layout key: a
/// spacing change re-walks the same wrap points, which leaves the stored
/// pagination valid and still moves which page a given place falls on.
pub const fn layout_stamp_for(type_settings: TypeSettings, portrait: bool) -> u16 {
    // Two packs are two typefaces, though both are `Custom`. The typeface
    // byte ends at `Custom` plus the last pack, which fits in four bits.
    (type_settings.typeface() as u16)
        | ((type_settings.size as u16) << 4)
        | ((type_settings.weight as u16) << 6)
        | ((type_settings.spacing as u16) << 8)
        | ((portrait as u16) << 11)
        | ((type_settings.alignment as u16) << 12)
        | ((type_settings.suppress_images as u16) << 13)
        | ((type_settings.margins as u16) << 14)
}

/// The typeface byte ([`TypeSettings::typeface`]) in a [`layout_stamp_for`].
const fn stamped_typeface(stamp: u16) -> u8 {
    (stamp & 0xF) as u8
}

/// A page's layout stamp after a font pack rescan. A stamp names its pack by
/// place, so one whose place now holds another pack is marked lost. No layout
/// has the lost place, so the page number is not taken for the new pack's,
/// and the stamp still reads as another typeface's.
fn stamp_after_font_rescan(stamp: u16, kept: u8) -> u16 {
    match display::font::typeface_from_u8(stamped_typeface(stamp)) {
        Some((FontFamily::Custom, pack)) if !font_pack_kept(kept, pack) => {
            let lost =
                display::font::typeface_to_u8(FontFamily::Custom, display::font::LOST_FONT_PACK);
            (stamp & !0xF) | lost as u16
        }
        _ => stamp,
    }
}

/// Compact non-zero encoding of a 16-bit reader layout stamp
/// ([`layout_stamp_for`]), stored inverted (`!raw`) so `Option<LayoutStamp>`
/// is 2 bytes and [`LibraryEvent`] stays 412 bytes on both C3 and S3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutStamp(core::num::NonZeroU16);

impl LayoutStamp {
    /// Layout stamp for the given reading settings and orientation.
    pub const fn for_settings(type_settings: TypeSettings, portrait: bool) -> Self {
        Self::from_raw(layout_stamp_for(type_settings, portrait))
    }

    /// Wrap a raw 16-bit stamp from [`layout_stamp_for`].
    pub const fn from_raw(raw: u16) -> Self {
        debug_assert!(raw != u16::MAX);
        match core::num::NonZeroU16::new(!raw) {
            Some(nz) => Self(nz),
            // Bits 4 and 5 (`font_size`, max 2) are not both set in valid stamps;
            // fall back without panicking if ever called with `u16::MAX`.
            None => Self(core::num::NonZeroU16::MIN),
        }
    }

    /// Recover the 16-bit stamp matching [`ReaderState::layout_stamp`].
    pub const fn raw(self) -> u16 {
        !self.0.get()
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryEvent {
    Scanned {
        count: u16,
        /// Bumped by the storage task every time it replaces its catalog.
        /// Row numbers only mean something within one epoch, so a command
        /// that names a row carries the epoch it was picked in; see
        /// [`StorageCommand::ClearBookCache`].
        catalog_epoch: u32,
    },
    /// A section load finished: the book's shape, and where the reader now is.
    ///
    /// This is the only event an open produces. It used to be followed by a
    /// second `Restored` whenever the storage task resumed the book somewhere
    /// other than the requested page, which meant the app rendered the wrong
    /// page first and then corrected it — two panel refreshes and a visible
    /// flash. The landing position rides here instead, so one event settles
    /// the open and one render draws it.
    Loaded {
        book_id: u32,
        pages: u32,
        /// Whether pagination over the whole book is complete.
        /// `false` while background indexing is still in progress;
        /// a positive `pages` bound allows navigation up to the frontier,
        /// but whole-book progress remains unknown until complete.
        complete: bool,
        chapters: u16,
        /// The chapter the reading page currently sits in, computed by the
        /// firmware over the whole book. Unlike `chapter_pages` (capped at
        /// `MAX_SD_CHAPTERS`), this tracks position into a long book so the
        /// colophon and chapter cursor do not stick past the cap.
        current_chapter: u16,
        chapter_pages: [u16; MAX_SD_CHAPTERS],
        /// A bitmask of whether each chapter has TOC level > 1 (i.e. is a
        /// subsection of an authored chapter), covering up to [`MAX_SD_CHAPTER_SUBSECTIONS`].
        chapter_subsections: [u8; MAX_SD_CHAPTER_SUBSECTIONS / 8],
        /// The page the storage task landed on, when it chose it rather than
        /// the app: a per-book resume, or a chapter jump resolved from the
        /// on-disk TOC. `None` means the load answered the page that was
        /// asked for, and the app's own page stands — adopting a page from
        /// every load would rubber-band the reader back onto an in-flight
        /// request during quick page turns.
        position: Option<u32>,
        /// Whether this load put different text under the reader.
        ///
        /// The one thing in here the app cannot work out for itself. Every
        /// other field it can compare against what it already holds, but the
        /// text is drawn straight from the storage task's own buffer at render
        /// time, so a load that replaced it leaves the panel showing a frame
        /// that no state of the app's disagrees with. `false` is the page turn
        /// answered out of the resident section window: no card session, no new
        /// text, and — when nothing else moved either — no repaint.
        ///
        /// Note what this is deliberately *not*: "the announced fields
        /// changed". A section really read from the card can leave every field
        /// identical and still have replaced the text, which is what a chapter
        /// spanning two cache sections does — both halves report the same
        /// chapter. See [`loaded_repaints`].
        text_replaced: bool,
        /// Nonzero 16-bit request tag correlating an `OpenBook` answer with
        /// its in-flight hold (`0` for unsolicited or background announcements).
        request_tag: u16,
        /// Layout stamp the storage store actually counted `pages` and
        /// `current_chapter` under, or `None` for synthetic/scripted events.
        layout_stamp: Option<LayoutStamp>,
        /// Under `touch-ui`, whether storage currently holds an active
        /// `PendingPlace` waiting on an unbuilt spine for this book.
        #[cfg(feature = "touch-ui")]
        place_pending: bool,
        /// A readable recovery is not a successful jump to a chosen place.
        #[cfg(feature = "touch-ui")]
        jump_landing: JumpLanding,
    },
    /// The full chapter list requested by [`StorageCommand::LoadChapters`] landed.
    ///
    /// Carries the command's `request_id` so touch fencing correlates the
    /// reply with the active Chapters entry rather than an earlier page load or
    /// abandoned chapter visit, while folding the same navigation bounds as
    /// [`Loaded`](Self::Loaded).
    ChaptersLoaded {
        request_id: u32,
        book_id: u32,
        pages: u32,
        complete: bool,
        chapters: u16,
        current_chapter: u16,
        chapter_pages: [u16; MAX_SD_CHAPTERS],
        chapter_subsections: [u8; MAX_SD_CHAPTER_SUBSECTIONS / 8],
        /// Layout stamp the storage store counted `pages` under, or `None`
        /// for synthetic/scripted events.
        layout_stamp: Option<LayoutStamp>,
    },
    /// A book-open transaction refused to complete, so the book was never
    /// opened and the reader must go back to the one it was reading.
    ///
    /// Sent when the departing book's position could not be written: opening
    /// on top of that failure would strand a page that nothing else will
    /// rewrite, because the reader has already left the book that owns it.
    BookOpenFailed {
        book_id: u32,
        catalog_mismatch: bool,
        /// Authoritative catalog epoch from storage when `catalog_mismatch` is
        /// true (`None` for non-mismatch refusals such as departing-book
        /// close-out write failure or sync-session loan refusal). Adopting this
        /// epoch lets the app recover from a dropped `Scanned` event so a fresh
        /// `RowIsBook` from Library is accepted.
        catalog_epoch: Option<u32>,
        request_tag: u16,
    },
    /// An open ran to its end and left no readable section behind it.
    ///
    /// Separate from [`Loaded`](Self::Loaded) because that event is
    /// navigation metadata the app acts on, and a store with nothing in it
    /// reports one page. Folding that would clamp the reader's page to zero
    /// and the ordinary post-event comparison would then write it to the card,
    /// which is the durable position this book still has and the open failed
    /// to improve on.
    ///
    /// The request tag distinguishes a terminal open reply from a stale
    /// extend, jump or background failure. A matching reply lifts the open
    /// gate and repaints without writing a speculative position to the card.
    BookOpenUnreadable { book_id: u32, request_tag: u16 },
    ChapterPage {
        book_id: u32,
        chapter: u16,
        page: u32,
    },
    /// The card's SD font packs were listed. `kept` has a bit set for each
    /// place in the list that names the same pack as before the listing.
    /// `list` numbers the list, and moves when a place in it is lost.
    CustomFont { count: u8, kept: u8, list: u8 },
    Restored {
        book_id: u32,
        catalog_epoch: u32,
        chapter: u16,
        page: u32,
        /// The book's total page count, read from the cache index header at
        /// restore so the Home progress bar has a denominator before the book
        /// is opened. 0 when unavailable (the bar keeps its fallback).
        page_count: u32,
        reading_orientation: u8,
        refresh_policy: u8,
        font_size: u8,
        line_spacing: u8,
        font_weight: u8,
        font_family: u8,
        front_buttons: u8,
        alignment: u8,
        image_mode: u8,
        margins: u8,
        clock_format: u8,
    },
    /// The saved reading settings, sent when the saved book is no longer in
    /// the catalog. Without them the next save writes the defaults over the
    /// reader's settings.
    SettingsRestored {
        reading_orientation: u8,
        refresh_policy: u8,
        font_size: u8,
        line_spacing: u8,
        font_weight: u8,
        font_family: u8,
        front_buttons: u8,
        alignment: u8,
        image_mode: u8,
        margins: u8,
        clock_format: u8,
    },
    /// The saved light settings, loaded from `/READER/LIGHTA.BIN` /
    /// `LIGHTB.BIN`.
    FrontlightRestored(SavedLight),
    /// A `ClearBookCache` settled. `ok` is false when the row was stale (the
    /// catalog changed under it), could not be resolved, its identity did not
    /// match the cache on card, or something rebuildable survived the delete.
    ///
    /// `request_id` echoes the command this answers, and is the only thing
    /// that identifies it. The row cannot serve: leaving Library drops the
    /// wait but not the command, so the same row can be cleared twice with
    /// both in flight, and then a row match would let the first answer settle
    /// the second wait — showing a stale-epoch refusal as the outcome of a
    /// clear that is still running. The reducer shows the note only if the
    /// user is still waiting on the Library screen for this exact request.
    CacheCleared { request_id: u32, ok: bool },
    /// A folder was listed: entered through `ChooseLibraryRow`, or arrived at
    /// by `LeaveLibraryFolder`. Carries everything the list is drawn from, so
    /// one event settles a move.
    ///
    /// `selection` is where the cursor lands, which the storage task decides:
    /// going in starts at the top, and coming out returns to the row the
    /// folder was entered from, found by name.
    FolderListed {
        /// The move this answers, or `None` for a listing nobody asked for:
        /// a scan replaces the catalog and relists wherever the reader is,
        /// with no press behind it.
        request_id: Option<u32>,
        /// The position generation this listing was taken in. An unsolicited
        /// listing outranks a move issued in an older one, because the scan
        /// has already taken the storage task back to the root and the move
        /// can only come back refused, or worse land on a row number that now
        /// names a different child of a different place. Without this the two
        /// would end up browsing different folders, with the screen describing
        /// one and every later command landing on the other.
        browse_epoch: u32,
        depth: u8,
        count: u16,
        /// How many of `count` are books; the rest are folders, below them.
        books: u16,
        selection: u16,
    },
    /// A checked title index is ready; ask storage to adopt it with the
    /// app's current selection, rather than using an older rendered frame.
    TitleIndexReady { browse_epoch: u32 },
    /// The chosen row was a book, and it is the catalog's row `index` in the
    /// catalog named by `catalog_epoch`.
    ///
    /// Storage answers and stops there. Opening is the app's, because an open
    /// is more than the command: it commits the reader request id the storage
    /// task checks a later open against, arms the gate that keeps input off
    /// the panel until the book lands, and keeps the rollback that puts the
    /// reader back on the previous book if the command is refused. A storage
    /// task opening on its own initiative has none of that, and its command
    /// carries an id from the wrong counter besides.
    RowIsBook {
        request_id: u32,
        index: u16,
        catalog_epoch: u32,
    },
    /// The chosen row could not be acted on: gone since the listing, deeper
    /// than a locator can name, or absent from the catalog because the card
    /// changed under the scan. Nothing moves, and the wait ends.
    RowFailed { request_id: u32 },
    /// The chosen row is a book the catalog does not know yet, and the scan
    /// that finds it is about to start. A refresh: the pick's own answer
    /// settles the wait, so a dropped one costs only the note.
    Rescanning { request_id: u32 },
    /// The library could not be listed at all: the card answered the scan and
    /// then stopped answering for the rows. Carries the position generation
    /// the failed relist moved to, for the reason
    /// [`LibraryEvent::FolderListed`] does.
    ///
    /// Distinct from a listing of zero rows, which is a card that answered and
    /// had nothing to show. The reader is at the root either way, and with
    /// nothing loaded either way; what differs is whether the screen offers to
    /// add books or says the library is unavailable, and that is a lie the
    /// count alone cannot avoid telling.
    LibraryUnreadable { browse_epoch: u32 },
}

/// Slots in the library-event channel. Lives here because the eviction walk
/// below is written against it and the two must not drift; the firmware sizes
/// the channel from this.
pub const LIBRARY_EVENT_SLOTS: usize = 8;

/// Making room in a full library-event channel for an event that must be
/// delivered, without discarding another one that must be delivered.
///
/// The channel is a ring the sender cannot look into: the only way to see
/// what is queued is to take it off the front. So making room is a walk —
/// take the head, and either drop it (a refresh, which the next event or the
/// next render makes good) or put it back behind the others and look at the
/// next one. Requeuing moves that event behind whatever was after it, which
/// is the price of not losing it; a full channel is already a degraded moment
/// and order among refreshes is not what the app is waiting on.
///
/// The walk stops once it has been all the way round. Every slot holding a
/// settling event means there is none that can be freed honestly, so the walk
/// ends with nothing spent and the newcomer still in the caller's hands — to
/// hold and retry, not to drop, since it is awaited exactly like the eight it
/// could not displace. Stopping *before* the repeat rather than after it is
/// what leaves the ring exactly as the walk found it: each slot has been
/// requeued once, which is a full rotation.
///
/// RAM: two usizes, beside the one `LibraryEvent` the caller already holds
/// while it decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvictionWalk {
    inspected: usize,
    capacity: usize,
}

/// What the caller does with the event it just took off the front.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictionStep {
    /// Only a refresh: drop it, and the slot it frees is the newcomer's.
    Discard,
    /// It settles a wait too. Put it back and take the next one.
    Requeue,
}

impl EvictionWalk {
    pub const fn new(capacity: usize) -> Self {
        Self {
            inspected: 0,
            capacity,
        }
    }

    /// Whether the walk has been all the way round. Checked before taking
    /// another event, so a walk that finds nothing to spend never disturbs
    /// the ring it gave up on.
    pub const fn exhausted(&self) -> bool {
        self.inspected >= self.capacity
    }

    /// How many elements originally behind the inspected ones remain uninspected.
    /// When an element is discarded, rotating this many remaining elements
    /// restores the original FIFO order of all surviving elements in the ring.
    pub const fn remaining(&self) -> usize {
        self.capacity.saturating_sub(self.inspected)
    }

    /// Decide what to do with `head`, the event just taken off the front.
    pub fn inspect(&mut self, head: &LibraryEvent) -> EvictionStep {
        self.inspected += 1;
        if head.must_be_delivered() {
            EvictionStep::Requeue
        } else {
            EvictionStep::Discard
        }
    }
}

/// Slots in the display-event channel. Lives here so the firmware and the
/// model test below size the same channel.
pub const DISPLAY_EVENT_SLOTS: usize = 8;

/// The render acknowledgement that had nowhere to go, waiting for room.
///
/// The display-event channel used to be made room in by walking it, the way
/// [`EvictionWalk`] walks the library channel. There is nothing here worth
/// spending: the informational events take the lossy path, and everything
/// else is either an acknowledgement the app is waiting on or a library event
/// carrying its own rule. A walk would also have to put back what it may not
/// spend, at the tail, behind everything it has not inspected — and this queue
/// is the one the app reads its render acknowledgements from in order.
///
/// So the queue is left alone and the acknowledgement waits instead, placed by
/// a branch of the display task's select once the app drains a slot — the same
/// answer as [`LibraryEventHolder`], for the same reason.
///
/// Unlike that one, this holder gates nothing. The producer of
/// acknowledgements is the render arm of the display loop, and refusing
/// renders while one is held would deadlock: the app blocks on handing over a
/// render, and servicing renders is exactly what frees the app to drain the
/// channel this event is waiting for.
///
/// RAM: one `Option<DisplayEvent>` plus one `Option<u8>` for a standalone
/// `FirmwarePromptShown` so a held prompt notification can never occupy or
/// drop a terminal render acknowledgement (`Settled` / `RefreshFailed`), and
/// vice versa. Sits in the firmware's `.bss`, not on a stack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayEventHolder {
    held: Option<DisplayEvent>,
    held_prompt: Option<u8>,
}

/// What [`DisplayEventHolder::hold`] did with the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayHoldOutcome {
    /// Taken. The caller's placing branch delivers it once there is room.
    Held,
    /// Not an acknowledgement the app is waiting on. Send it the lossy way.
    NotRequired,
    /// Occupied by an acknowledgement that has been waiting longer. Both end
    /// the render cycle and the app clears its render lock on either, so the
    /// one already waiting is enough and the newcomer may be the loss.
    Occupied,
}

impl DisplayEventHolder {
    pub const fn new() -> Self {
        Self {
            held: None,
            held_prompt: None,
        }
    }

    /// The acknowledgement awaiting a slot, if any. Peeking, not taking: it
    /// stays held until [`Self::placed_event`] says it landed, so a cancelled
    /// send cannot lose it.
    ///
    /// Terminal render acknowledgements (`held`) take priority over a
    /// standalone `FirmwarePromptShown` so the app's render lock clears first.
    pub const fn pending(&self) -> Option<DisplayEvent> {
        if let Some(event) = self.held {
            Some(event)
        } else if let Some(prompt_id) = self.held_prompt {
            Some(DisplayEvent::FirmwarePromptShown(prompt_id))
        } else {
            None
        }
    }

    /// Take responsibility for an acknowledgement the channel refused.
    ///
    /// `FirmwarePromptShown` uses its own slot so neither ordering with
    /// `Settled` / `RefreshFailed` can block, mutate, or drop the other.
    pub fn hold(&mut self, event: &DisplayEvent) -> DisplayHoldOutcome {
        if !event.must_be_delivered() {
            return DisplayHoldOutcome::NotRequired;
        }
        match *event {
            DisplayEvent::FirmwarePromptShown(prompt_id) => {
                if self.held_prompt.is_some() {
                    return DisplayHoldOutcome::Occupied;
                }
                self.held_prompt = Some(prompt_id);
                DisplayHoldOutcome::Held
            }
            DisplayEvent::Settled { .. } | DisplayEvent::RefreshFailed => {
                if self.held.is_some() {
                    return DisplayHoldOutcome::Occupied;
                }
                self.held = Some(*event);
                DisplayHoldOutcome::Held
            }
            DisplayEvent::Asleep | DisplayEvent::SleepFailed => DisplayHoldOutcome::NotRequired,
        }
    }

    /// Clear the slot matching the event that actually finished sending, so a
    /// terminal acknowledgement arriving while a `FirmwarePromptShown` send was
    /// suspended is never cleared by mistake.
    pub fn placed_event(&mut self, sent: DisplayEvent) -> Option<DisplayEvent> {
        if self.held == Some(sent) {
            self.held.take()
        } else if let (Some(held_id), DisplayEvent::FirmwarePromptShown(sent_id)) =
            (self.held_prompt, sent)
        {
            if held_id == sent_id {
                self.held_prompt
                    .take()
                    .map(DisplayEvent::FirmwarePromptShown)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// The held event reached the channel.
    pub fn placed(&mut self) -> Option<DisplayEvent> {
        self.pending().and_then(|event| self.placed_event(event))
    }
}

impl DisplayEvent {
    /// Whether dropping this would strand the app rather than cost it a log
    /// line.
    ///
    /// `Settled` and `RefreshFailed` end the render cycle: the app clears its
    /// render lock on them, drains its parked storage and releases a deferred
    /// sleep. Nothing reissues them, so a dropped one leaves every later state
    /// change merely pending, with no render left to be acknowledged.
    ///
    /// `Asleep` and `SleepFailed` are notifications. The handshake the power
    /// task actually waits on travels over its own channel and is sent beside
    /// each of these; the app only logs them. Dropping one costs the log line.
    pub const fn must_be_delivered(&self) -> bool {
        match self {
            Self::Settled { .. } | Self::FirmwarePromptShown(_) | Self::RefreshFailed => true,
            Self::Asleep | Self::SleepFailed => false,
        }
    }
}

/// The one settling event that had nowhere to go, and the standing orders the
/// display task owes it while it waits.
///
/// When [`EvictionWalk`] finds nothing it may honestly spend, the event is
/// neither queued nor dropped — it is held here until the app drains a slot.
/// That single occupied slot then constrains the whole task, because the way
/// it empties is the app receiving from a channel the display task is not
/// currently feeding:
///
/// - **Storage stands down.** Storage is where settling events come from, and
///   there is one slot; applying another command could produce a second with
///   nowhere to go.
/// - **Sleep waits.** Sleep is terminal here — waking is a fresh boot — so
///   going down with an event held would take it along and strand the wait it
///   was going to settle.
/// - **Library events stay in the display-event channel.** Moving one across
///   to make room is only free while the holder can catch it; occupied, the
///   move would arrive with nowhere to go.
///
/// Those are three readings of one rule, which is why they live together: they
/// were three separate `if`s in the task before this type, and two of them had
/// already drifted out of agreement by the time a reviewer noticed. The fourth
/// rule is [`Self::hold`]'s own — it accepts only what it is for.
///
/// RAM: one `Option<LibraryEvent>` — 276 bytes, sized by the `Loaded`
/// variant's chapter-page map. Sits in the firmware's `.bss`, not on a stack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LibraryEventHolder {
    held: Option<LibraryEvent>,
}

/// What [`LibraryEventHolder::hold`] did with the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldOutcome {
    /// Taken. The caller's placing branch delivers it once there is room.
    Held,
    /// A refresh, which the next event or the next render makes good. It was
    /// never the holder's to protect, and letting one in would close every
    /// gate above on an event nothing is waiting for. Send it the lossy way.
    NotSettling,
    /// Occupied by an event that has been waiting longer. Every producer is
    /// gated on the holder, so reaching here means one storage command
    /// produced two settling events. The newcomer gets a last try at the
    /// channel and is the loss if that fails — the older wait survives.
    Occupied,
}

impl LibraryEventHolder {
    pub const fn new() -> Self {
        Self { held: None }
    }

    /// The event awaiting a slot, if any. Peeking, not taking: it stays held
    /// until [`Self::placed`] says it actually landed, so a cancelled send
    /// cannot lose it.
    pub const fn pending(&self) -> Option<LibraryEvent> {
        self.held
    }

    /// May the task apply another storage command?
    pub const fn storage_may_run(&self) -> bool {
        self.held.is_none()
    }

    /// May the task sleep, or keep draining storage on the way down?
    pub const fn sleep_may_proceed(&self) -> bool {
        self.held.is_none()
    }

    /// May a library event be moved out of the display-event channel to make
    /// room there?
    pub const fn library_event_may_move(&self) -> bool {
        self.held.is_none()
    }

    /// Take responsibility for an event the library channel refused.
    pub fn hold(&mut self, event: &LibraryEvent) -> HoldOutcome {
        if !event.must_be_delivered() {
            return HoldOutcome::NotSettling;
        }
        if self.held.is_some() {
            return HoldOutcome::Occupied;
        }
        self.held = Some(*event);
        HoldOutcome::Held
    }

    /// The held event reached the channel. Returns it so a caller can log
    /// what it placed; the holder is empty either way.
    pub fn placed(&mut self) -> Option<LibraryEvent> {
        self.held.take()
    }
}

impl LibraryEvent {
    /// Whether dropping this event would strand the app rather than cost it a
    /// repaint.
    ///
    /// The library-event channel is small and lossy on purpose: most of what
    /// crosses it is a refresh, and a dropped one is made good by the next
    /// event or the next render. The ones named here are not. Most
    /// release a lock the app took when it handed the work over, and nothing
    /// reissues them — the storage task has already done the work and moved
    /// on, so a dropped one leaves the app waiting for the rest of the visit:
    ///
    /// - `Loaded`, `BookOpenFailed` and `BookOpenUnreadable` are the three
    ///   ways an open ends, and the app suppresses input until one of them
    ///   arrives. The third carries no navigation metadata, which makes it
    ///   look droppable and makes it exactly as final as the other two:
    ///   losing it leaves input suppressed and sleep blocked until reboot.
    /// - `CacheCleared` settles a per-book action's `LibraryMenu::Busy`, which
    ///   holds the whole Library list still while it waits.
    /// - `Restored` is what the boot render waits for before drawing.
    ///   `SettingsRestored` replaces it when the saved book is gone.
    /// - `CustomFont` holds no lock, but it says which places in the font
    ///   pack list changed since the one before it. The next one does not
    ///   repeat that, so a dropped one leaves the app naming another pack.
    ///
    /// The senders route on this, so an event that settles something is
    /// protected by naming it here rather than by every call site
    /// remembering which function to reach for.
    pub const fn must_be_delivered(&self) -> bool {
        matches!(
            self,
            Self::Loaded { .. }
                | Self::ChaptersLoaded { .. }
                | Self::BookOpenFailed { .. }
                | Self::BookOpenUnreadable { .. }
                | Self::CacheCleared { .. }
                | Self::Restored { .. }
                | Self::SettingsRestored { .. }
                | Self::FrontlightRestored(_)
                | Self::TitleIndexReady { .. }
                // The three that settle a `LibraryBrowse`. Dropping one
                // leaves the Library rail waiting on a move that already
                // happened, with no second press able to start another.
                | Self::FolderListed { .. }
                | Self::RowIsBook { .. }
                | Self::RowFailed { .. }
                | Self::LibraryUnreadable { .. }
                | Self::CustomFont { .. }
        )
    }
}

/// The Library's per-book actions sheet and its follow-through, one step
/// at a time: the side browse key opens the sheet on the selected row,
/// the browse keys move its cursor, Confirm executes the action, and the
/// settled result lingers as a note until the next press. Picking a row
/// on the sheet is itself the deliberate step, so recoverable actions run
/// on that one Confirm; an irreversible action (deletion, when it joins)
/// adds its own per-action confirm stage. One state, because at most one
/// of these is ever on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LibraryMenu {
    #[default]
    None,
    /// The actions sheet is up; `row` is its cursor into [`LIBRARY_ACTIONS`].
    Sheet { row: u8 },
    /// Static details of the selected resident book. Unlike an action this
    /// owns no storage command and Back/Confirm returns to the same list row.
    Details,
    /// `action`'s storage command is in flight for catalog row `index`; the
    /// `LibraryEvent` echoing `request_id` settles it.
    ///
    /// The request id is what matches the answer to the question. Leaving
    /// Library drops `Busy` but not the command it launched, so a second
    /// action can be started — on the same row as the first, even — with both
    /// still in flight; only an id distinguishes them. `index` rides along
    /// because the note is about a book, not because it identifies anything.
    /// While `Busy` is up the Library list is frozen (see `apply_input`), so
    /// at most one action per visit can be launched.
    Busy {
        action: LibraryAction,
        index: u16,
        request_id: u32,
    },
    /// Transient result note; the next press dismisses it.
    Done { action: LibraryAction, ok: bool },
}

/// Per-book actions the Library sheet offers. Slice 1 of the
/// file-management PRD ships cache-clearing; delete and move join here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryAction {
    ClearCache,
    /// Opens the selected resident row's already-loaded metadata, with no
    /// card access or background command.
    Details,
}

/// A Library row press waiting on the card.
///
/// A row is a book or a folder, and only the card knows which: the app holds
/// a count, not a listing. So a press asks, and the answer decides what
/// happens. Both waits look the same from the app's side, which is why they
/// are one type: something is in flight, the rail says so, and no second
/// press starts another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryBrowse {
    /// Nothing in flight.
    Idle,
    /// This row was chosen, and storage is resolving it.
    Choosing {
        index: u16,
        request_id: u32,
        /// The position the rows were counted in when the press happened. A
        /// scan in between takes the storage task back to the library root,
        /// and a listing from the newer position outranks a move from the
        /// older one, whose row number now means something else.
        browse_epoch: u32,
        /// The row is a book the catalog does not know yet, and the card is
        /// being rescanned to find it. Set by `Rescanning`, cleared by
        /// `Scanned`.
        rescanning: bool,
    },
    /// Back was pressed below the root, and storage is listing the parent.
    Leaving { request_id: u32, browse_epoch: u32 },
    Relisting {
        request_id: u32,
        browse_epoch: u32,
        selection: Option<u16>,
    },
    /// The key sheet opened Library, and storage is listing the folder that
    /// holds the open book.
    Locating { request_id: u32, browse_epoch: u32 },
}

impl LibraryBrowse {
    /// The id of the command this is waiting on, if any.
    pub const fn request_id(self) -> Option<u32> {
        match self {
            Self::Idle => None,
            Self::Choosing { request_id, .. }
            | Self::Leaving { request_id, .. }
            | Self::Relisting { request_id, .. }
            | Self::Locating { request_id, .. } => Some(request_id),
        }
    }

    /// The position generation this move was issued against, if any.
    pub const fn browse_epoch(self) -> Option<u32> {
        match self {
            Self::Idle => None,
            Self::Choosing { browse_epoch, .. }
            | Self::Leaving { browse_epoch, .. }
            | Self::Relisting { browse_epoch, .. }
            | Self::Locating { browse_epoch, .. } => Some(browse_epoch),
        }
    }

    pub const fn is_idle(self) -> bool {
        matches!(self, Self::Idle)
    }

    /// Whether the pick in flight is waiting on a rescan of the card.
    pub const fn rescanning(self) -> bool {
        matches!(
            self,
            Self::Choosing {
                rescanning: true,
                ..
            }
        )
    }
}

/// The sheet's rows, top to bottom.
pub const LIBRARY_ACTIONS: &[LibraryAction] = &[LibraryAction::ClearCache, LibraryAction::Details];

/// Default cursor row when opening the per-book actions sheet under `BezelKeys`:
/// selects [`LibraryAction::Details`] first so an immediate Confirm shows
/// metadata rather than clearing the cache. `TouchFirst` keeps its existing
/// action order and row-0 default.
pub const BEZEL_LIBRARY_SHEET_DEFAULT_ROW: u8 = 1;

const _: () = {
    assert!(matches!(LIBRARY_ACTIONS[0], LibraryAction::ClearCache));
    assert!(matches!(
        LIBRARY_ACTIONS[BEZEL_LIBRARY_SHEET_DEFAULT_ROW as usize],
        LibraryAction::Details
    ));
};

/// Wi-Fi session lifecycle as shown on the Wireless screen. The wifi task
/// owns the radio and reports transitions back as `SyncEvent`s; the reducer
/// only records what the screen should say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    /// No Wi-Fi network is saved; Confirm starts the onboarding hotspot.
    NotConfigured,
    /// A network is saved and the radio is untouched; Confirm connects.
    Idle,
    /// "Forget this network" awaits its confirmation: Confirm deletes the
    /// saved credentials, Back cancels. Only reachable from Idle, so the
    /// radio is still untouched.
    ForgetPending,
    /// Confirm was pressed: the app shell must emit `SyncCommand::Start`.
    Starting,
    /// The hotspot was chosen over the saved network: the app shell must
    /// emit `SyncCommand::StartHotspot`.
    StartingHotspot,
    Connecting,
    /// Joined and DHCP-configured with this IPv4 address.
    Connected([u8; 4]),
    /// The onboarding hotspot is up; the screen renders the join QR and
    /// manual-join password from this session's PSK.
    PortalUp(PortalPsk, PortalSsid),
    /// The same hotspot, raised to carry books rather than to ask for a
    /// network. `Serving` follows once a phone has joined it.
    HotspotUp(PortalPsk, PortalSsid),
    /// Connected and the book server answers at this address until the
    /// session ends.
    Serving(ShelfAddress),
    /// The browser sent a checked firmware image, and it installs only if the
    /// person holding the reader says so after its frame finishes drawing. The
    /// shelf is still up behind this.
    FirmwareReady {
        address: ShelfAddress,
        version: FirmwareVersion,
        prompt_id: u8,
    },
    /// Install was chosen. The session restarts the reader once the image is
    /// where the boot-time updater looks.
    InstallingFirmware(ShelfAddress),
    /// A card error hit while the shelf was already open. Retains the address
    /// so Continue returns to Serving and re-upload can recover.
    ServingError(ShelfAddress, SyncError),
    /// The portal captured and stored credentials; a fresh session will
    /// use them after the reset.
    CredentialsSaved,
    Error(SyncError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncError {
    RadioInit,
    Join,
    Dhcp,
    /// The pre-loan flush of the coalesced reading position failed, so the
    /// display task refused to dismantle the reader scratch over an unsaved
    /// position. Nothing was loaned; Confirm retries the session.
    Storage,
    /// Arming a firmware image failed and rollback could not confirm the
    /// trigger is absent, so the next restart may still install it.
    FirmwareUncertain,
    /// Arming succeeded so the trigger is on the card, but the exit durability
    /// barrier failed to save frontlight settings before restart.
    FirmwareArmed,
}

impl SyncError {
    /// Whether Confirm / Retry on the Wireless error screen can re-arm the
    /// session. `RadioInit` parks the wifi task until `SyncCommand::Exit`
    /// resets the reader, so only leaving the screen recovers from it.
    pub const fn is_retryable(self) -> bool {
        !matches!(self, Self::RadioInit)
    }
}

/// wifi task -> app task progress reports for the Wireless screen. The
/// display task also sends `NetworkSaved` once at boot, after reading
/// /READER/WIFI.BIN, so the screen can name the saved network before any
/// session starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncEvent {
    /// A saved network exists (on the card or compiled in); the screen
    /// shows its name and offers connect/forget.
    NetworkSaved(WifiSsid),
    Connecting,
    Connected([u8; 4]),
    /// The onboarding hotspot is up, secured with this session's PSK.
    PortalUp(PortalPsk, PortalSsid),
    /// The book hotspot is up and waiting for a phone.
    HotspotUp(PortalPsk, PortalSsid),
    Serving(ShelfAddress),
    /// A checked firmware image waits for its answer.
    FirmwareReady(FirmwareVersion),
    CredentialsSaved(WifiSsid),
    Failed(SyncError),
}

/// app task -> wifi task session control. Starting a session loans reader
/// memory to the radio irrevocably; Exit therefore maps to a software reset
/// on hardware once a session has started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncCommand {
    /// Join the saved network, or ask for one when there is none.
    Start,
    /// Serve the shelf on the reader's own hotspot, saved network or not.
    StartHotspot,
    /// Install the waiting firmware image, then restart.
    InstallFirmware,
    /// Retry the exit barrier and restart into the already-armed trigger.
    RestartForFirmware,
    /// Drop the waiting firmware image and go on serving.
    DiscardFirmware,
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    /// Activity carries the resulting view and the sequence assigned at
    /// emission, so stale queued notifications cannot double-count or
    /// absorb newer producer-side activity.
    Activity(AppView, u32),
    /// Browser activity and its sequence. Extends the Wireless idle leash
    /// and cancels idle sleep, but does not override explicit Power sleep.
    BrowserActivity(u32),
    DisplaySettled,
    /// The panel completed the sleep handshake for the identified
    /// `DisplayCommand::Sleep` generation; only the matching handshake may
    /// cut power on it.
    DisplayAsleep(u32),
    /// A panel refresh (render flush or wake init) did not complete. A
    /// refresh failure can belong to a render queued ahead of a Sleep
    /// command, and the sleep handshake must not be abandoned over
    /// someone else's frame.
    DisplayRefreshFailed,
    /// The display task could not complete the identified sleep request
    /// (progress flush or panel handshake failed); the power task must
    /// stay awake — never cut power behind a failed sleep handshake. The
    /// generation lets a later handshake ignore a stale failure from a
    /// sleep it abandoned on `Activity`.
    DisplaySleepFailed(u32),
    /// Explicit sleep captures producer activity when the request is issued,
    /// rather than when the power task eventually dequeues it.
    SleepNow {
        ui_seq: u32,
        browser_seq: u32,
    },
}

/// Keep the display and power acknowledgements for a panel refresh paired.
/// A failed transfer must never advance the app render queue or authorize a
/// later power transition as though the panel had settled.
pub const fn display_refresh_outcome(
    success: bool,
    chapter_cursor: Option<ChapterCursor>,
    firmware_prompt: Option<u8>,
) -> (DisplayEvent, PowerEvent) {
    if success {
        (
            DisplayEvent::Settled {
                chapter_cursor,
                firmware_prompt,
            },
            PowerEvent::DisplaySettled,
        )
    } else {
        // A frame that never landed corrects nothing: the cursor is read from
        // the page that was shown, and an undrawn question must not unlock.
        (
            DisplayEvent::RefreshFailed,
            PowerEvent::DisplayRefreshFailed,
        )
    }
}

/// What activity notification, if any, is owed when a state transition completes.
///
/// Moving views updates the power task's idle leash (e.g. from the Library's
/// short shell timeout to Reading's long idle timeout). Evaluated after storage
/// dispatch so a rejected open that rolls the reader back to where it started
/// does not report the refused view.
#[must_use]
pub fn view_change_activity_event(before: &ReaderState, after: &ReaderState) -> Option<PowerEvent> {
    if after.view != before.view {
        Some(PowerEvent::Activity(after.view, 0))
    } else {
        None
    }
}

/// Idle time with no input before the device enters deep sleep, tiered by view.
/// Reading keeps the long leash (10 min) for slow readers; shell views sleep
/// much sooner (3 min) to save power. Wireless keeps the long leash for transfers.
pub const READING_IDLE_SECS: u64 = 600;
pub const SHELL_IDLE_SECS: u64 = 180;

pub const fn idle_timeout_secs(view: AppView) -> u64 {
    match view {
        AppView::Reading | AppView::Wireless => READING_IDLE_SECS,
        AppView::Home | AppView::Library | AppView::Chapters | AppView::Settings => SHELL_IDLE_SECS,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepSettleDecision {
    Cancel { idle_secs: u64, resume: SleepResume },
    Ignore,
}

/// Evaluates a power event arriving during the post-sleep discharge settle window.
///
/// User navigation activity, a Power-button press, and (for idle sleep) browser traffic
/// abort the sleep transition and keep the device awake; other events do not shorten
/// the required settling interval.
/// Check the physical page-button levels at the final sleep poll.
/// A raw press is activity even before the button's second debounce sample.
pub const fn sleep_fence_page_pressed(left_low: bool, right_low: bool) -> bool {
    left_low || right_low
}

pub const fn sleep_settle_decision(
    event: PowerEvent,
    trigger: SleepTrigger,
    fallback_idle_secs: u64,
) -> SleepSettleDecision {
    match event {
        PowerEvent::Activity(view, _) => SleepSettleDecision::Cancel {
            idle_secs: idle_timeout_secs(view),
            resume: SleepResume::Activity(view),
        },
        PowerEvent::SleepNow { .. } => SleepSettleDecision::Cancel {
            idle_secs: fallback_idle_secs,
            resume: SleepResume::PowerButton,
        },
        PowerEvent::BrowserActivity(_) if matches!(trigger, SleepTrigger::Idle) => {
            SleepSettleDecision::Cancel {
                idle_secs: idle_timeout_secs(AppView::Wireless),
                resume: SleepResume::BrowserActivity,
            }
        }
        PowerEvent::BrowserActivity(_)
        | PowerEvent::DisplaySettled
        | PowerEvent::DisplayAsleep(_)
        | PowerEvent::DisplayRefreshFailed
        | PowerEvent::DisplaySleepFailed(_) => SleepSettleDecision::Ignore,
    }
}

/// What to do after one sample of the key that wakes the chip, taken while the
/// device goes to sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeKeyStep {
    /// Sample again after [`WakeKeyGate::POLL_MS`].
    Wait,
    /// The key has settled in its released state.
    Released,
    /// The press asks for the device back.
    Cancel,
}

/// Decides when the wake key lets deep sleep start. The key wakes the chip by its
/// level, so a contact that bounces as the key is let go would wake it at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakeKeyGate {
    trigger: SleepTrigger,
    released_polls: u8,
}

impl WakeKeyGate {
    pub const POLL_MS: u64 = 10;
    /// Released samples in a row. The first and the last are 60 ms apart.
    pub const RELEASED_POLLS: u8 = 7;

    pub const fn new(trigger: SleepTrigger) -> Self {
        Self {
            trigger,
            released_polls: 0,
        }
    }

    /// Take one sample. A press after an idle timeout is somebody who wants the
    /// device, and the input task cannot see it while the key is on loan. After an
    /// explicit request the press is the request itself.
    pub fn sample(&mut self, pressed: bool) -> WakeKeyStep {
        if pressed {
            self.released_polls = 0;
            return match self.trigger {
                SleepTrigger::Idle => WakeKeyStep::Cancel,
                SleepTrigger::Explicit => WakeKeyStep::Wait,
            };
        }
        self.released_polls = self.released_polls.saturating_add(1);
        if self.released_polls < Self::RELEASED_POLLS {
            WakeKeyStep::Wait
        } else {
            WakeKeyStep::Released
        }
    }
}

/// Determines what render action, if any, the display task should take when sleep is cancelled
/// after the panel has already drawn the sleep image.
///
/// If a newer render command is already pending or queued (for example, from a user navigation
/// button press that arrived immediately after sleep cancellation), that newer render will
/// restore the display, so no synthetic restore render should be generated (`None`).
///
/// Otherwise, any resume reason (Power button, background browser activity, or navigation activity
/// that does not immediately queue a render, such as an action awaiting background storage) must
/// restore the last active screen (`Some(last_request)`) so the display does not remain stuck
/// showing the sleep image.
pub const fn sleep_resume_restore_render(
    resume: SleepResume,
    last_request: Option<RenderRequest>,
    has_pending_render: bool,
) -> Option<RenderRequest> {
    if has_pending_render {
        return None;
    }
    if resume.restores_display_frame() {
        last_request
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersistedAppState {
    pub book_id: u32,
    pub chapter: u16,
    pub screen: u32,
    pub shell_orientation: u8,
    pub reading_orientation: u8,
    pub refresh_policy: u8,
    pub font_size: u8,
    pub line_spacing: u8,
    pub font_weight: u8,
    pub font_family: u8,
    /// A [`FrontKeys`] byte: the page pair's side and the Key sheet setting.
    pub front_buttons: u8,
    pub alignment: u8,
    pub image_mode: u8,
    pub margins: u8,
    pub clock_format: u8,
    /// The list of font packs `font_family` names a place in, by the `list`
    /// of [`LibraryEvent::CustomFont`]. Zero under a built-in family.
    pub font_list: u8,
    pub frontlight_available: bool,
    pub frontlight_brightness: u8,
    pub frontlight_warmth: u8,
    pub source_hash: u32,
    pub source_size: u32,
}

/// The light settings the card keeps: the brightness, the warmth the reader
/// set by day, and the Auto warmth settings. What the schedule itself does
/// to the light is not among them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SavedLight {
    pub brightness: u8,
    pub warmth: u8,
    pub auto_warmth: AutoWarmth,
}

impl SavedLight {
    /// The record the card keeps, with its levels held to 100.
    pub const fn record(self) -> proto::nvm::FrontlightRecord {
        const fn level(value: u8) -> u8 {
            if value > 100 {
                100
            } else {
                value
            }
        }
        proto::nvm::FrontlightRecord {
            brightness: level(self.brightness),
            warmth: level(self.warmth),
            auto_warmth: self.auto_warmth.as_u8(),
        }
    }

    pub const fn from_record(record: proto::nvm::FrontlightRecord) -> Self {
        Self {
            brightness: record.brightness,
            warmth: record.warmth,
            auto_warmth: AutoWarmth::from_u8(record.auto_warmth),
        }
    }
}

/// Non-typography device settings carried by [`StorageCommand::OpenBook`]
/// when a successful open must point the global state file (`STATEA`/`STATEB`)
/// at the newly opened book, separate from departing-book close-out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerSettings {
    pub shell_orientation: u8,
    pub reading_orientation: u8,
    pub refresh_policy: u8,
    pub front_buttons: u8,
    pub image_mode: u8,
    pub clock_format: u8,
    pub frontlight_available: bool,
    pub frontlight_brightness: u8,
    pub frontlight_warmth: u8,
}

impl PointerSettings {
    pub const fn from_persisted(state: PersistedAppState) -> Self {
        Self {
            shell_orientation: state.shell_orientation,
            reading_orientation: state.reading_orientation,
            refresh_policy: state.refresh_policy,
            front_buttons: state.front_buttons,
            image_mode: state.image_mode,
            clock_format: state.clock_format,
            frontlight_available: state.frontlight_available,
            frontlight_brightness: state.frontlight_brightness,
            frontlight_warmth: state.frontlight_warmth,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReducerContext {
    pub builtin_book_count: u8,
    pub builtin_chapter_count: u8,
}

impl ReducerContext {
    pub const fn new(builtin_book_count: u8, builtin_chapter_count: u8) -> Self {
        Self {
            builtin_book_count,
            builtin_chapter_count,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReaderState {
    pub view: AppView,
    pub page: u32,
    /// The layout `page` was counted under, or `None` for a page this app did
    /// not count.
    ///
    /// An open compares it against the layout in hand to tell whether the
    /// number still describes a pagination that exists. A settings round trip
    /// back to where it started keeps its page: the stamp matches again.
    ///
    /// `None` rather than a reserved number: the stamp packs settings into
    /// bits and a real one can be zero. The boot restore takes its page off
    /// the card, so it starts here and the first open resolves the stored
    /// place rather than trusting the number.
    pub page_layout: Option<u16>,
    /// A book that was selected and could not be read.
    ///
    /// The reader chose it, so it stays chosen and shows its error. What it
    /// does not get is the durable record, which is where a reboot comes back
    /// to: that keeps naming the last book that had a page until this one
    /// produces one.
    pub unreadable_book: Option<u32>,
    pub selection: u16,
    pub chapter: u16,
    pub book_id: u32,
    pub orientation: DisplayOrientation,
    pub front_buttons: FrontButtons,
    pub reading_keys: ReadingKeys,
    /// The key whose press or repeat last changed the screen, or asked
    /// storage for a change. Its later repeats do nothing, because the same
    /// key can mean something else on the screen it opened.
    pub held_key_spent: Option<Button>,
    /// The key sheet opened this Library or Settings, so Back there returns
    /// to the page. Only the key boards set it.
    pub page_return: bool,
    pub refresh_policy: RefreshPolicy,
    pub font_size: FontSize,
    pub line_spacing: LineSpacing,
    pub font_weight: FontWeight,
    pub font_family: FontFamily,
    /// Which SD font pack `FontFamily::Custom` names, as its place in the
    /// card's list. Zero under the built-in families.
    pub font_pack: u8,
    /// Which list of the card's packs `font_pack` counts in, by the `list`
    /// of [`LibraryEvent::CustomFont`].
    pub font_list: u8,
    pub alignment: Alignment,
    pub margins: Margins,
    /// How a time is written, on a board that shows one.
    pub clock_format: ClockFormat,
    pub image_mode: ImageMode,
    /// Whether the card has an SD font pack. See [`Self::font_packs`] for
    /// how many.
    pub custom_font_available: bool,
    pub font_pack_count: u8,
    pub frontlight_available: bool,
    pub frontlight_brightness: u8,
    pub frontlight_saved_brightness: u8,
    pub frontlight_warmth: u8,
    pub last_button: Option<Button>,
    pub battery_percent: u8,
    pub library_count: u16,
    /// Physical index of the currently expanded chapter in the Contents
    /// overview, or `None` when all authored chapters are collapsed.
    pub chapters_expanded: Option<u16>,
    /// How many of `library_count` are books. The Library list shows a
    /// folder's books above its folders, so this one number says which kind
    /// any row is, without the app holding a row-by-row copy of a listing
    /// that slides as the reader scrolls.
    pub library_books: u16,
    /// How far below the library root the list is. Zero is the root, where
    /// Back leaves for Home rather than going up.
    pub library_depth: u8,
    /// Selection from an unsolicited relist while another view owns the
    /// shared cursor. Applied the next time the Library opens.
    pub library_return_selection: Option<u16>,
    /// A Library row press waiting on storage to say what it was.
    pub library_browse: LibraryBrowse,
    /// The position the resident rows were counted in, as reported by the
    /// last listing. Row-addressed browse commands carry it so the storage
    /// task can tell a row picked where it is standing from one picked
    /// somewhere it has since left.
    pub library_browse_epoch: u32,
    /// The catalog the Library list is currently drawn from, as reported by
    /// the last [`LibraryEvent::Scanned`]. Row-addressed storage commands
    /// carry it so the storage task can tell a live row from a stale one.
    pub catalog_epoch: u32,
    /// How many pages the open book has, or 0 until `Loaded` or a
    /// `Restored` count says. 0 turns pages exactly as 1 does; it lets the
    /// Home and sleep rules tell a book not yet measured from a one-page one.
    pub sd_page_count: u32,
    /// How many pages the book has in full, or 0 until pagination is known to
    /// have completed. Navigation clamps to `sd_page_count` as pages are built,
    /// but whole-book progress on Home and sleep divides by this total only
    /// once complete; while pagination remains unfinished in the background,
    /// it stays 0 so progress reads as unknown.
    pub sd_total_pages: u32,
    pub sd_chapter_count: u16,
    pub sd_chapter_pages: [u16; MAX_SD_CHAPTERS],
    pub sd_chapter_subsections: [u8; MAX_SD_CHAPTER_SUBSECTIONS / 8],
    pub read_request_pending: bool,
    /// Reading-surface overlay currently open (bezel key sheet or touch hub/type sheet).
    pub reading_overlay: ReadingOverlay,
    /// The Library per-book actions sheet's progress on the selected row.
    pub library_menu: LibraryMenu,
    /// Ids handed to per-book actions, one per pick. Lives beside the menu
    /// rather than inside it because it has to outlive the wait it named:
    /// `Busy` is dropped whenever the reader leaves Library, and the next
    /// pick must still not reuse the id of a command that is out there
    /// unanswered.
    pub library_request_seq: u32,
    pub sync_status: SyncStatus,
    /// Whether the active or most recently failed Wireless session asked for
    /// the book hotspot, so retrying an error keeps `StartingHotspot` rather
    /// than switching the UI to station-join wording.
    pub sync_hotspot: bool,
    /// Non-zero sequence number handed to each `FirmwareReady` prompt so a
    /// stale draw acknowledgement cannot unlock a newer image.
    pub firmware_prompt_seq: u8,
    /// Whether the active `FirmwareReady` prompt's own frame finished drawing.
    pub firmware_prompt_shown: bool,
    /// The saved Wi-Fi network's name; len 0 means none is saved. Fed by
    /// `SyncEvent::NetworkSaved` at boot and `CredentialsSaved` from the
    /// portal, cleared by the forget flow.
    pub wifi_ssid: [u8; 32],
    pub wifi_ssid_len: u8,
    #[cfg(feature = "touch-ui")]
    pub input_model: UiInputModel,
    #[cfg(feature = "touch-ui")]
    pub touch_viewport_start: u16,
    #[cfg(feature = "touch-ui")]
    pub active_book_epoch: Option<u32>,
    #[cfg(feature = "touch-ui")]
    pub abandoned_folder_selection: Option<u16>,
    #[cfg(feature = "touch-ui")]
    pub library_return_origin: ReturnOrigin,
    #[cfg(feature = "touch-ui")]
    pub settings_return_origin: ReturnOrigin,
    #[cfg(feature = "touch-ui")]
    pub touch_place_pending: bool,
    #[cfg(feature = "touch-ui")]
    pub touch_relayout_pending: bool,
    /// The type choices made in `TouchTypeSheet` for a card book, held until
    /// the sheet closes. `None` while they match the page's own settings.
    #[cfg(feature = "touch-ui")]
    pub type_draft: Option<TypeSettings>,
    #[cfg(feature = "touch-ui")]
    pub touch_chapter_jump_seq: u16,
    #[cfg(feature = "touch-ui")]
    pub builtin_chapter_count: u8,
    /// The board clock's reading as of the last input.
    #[cfg(feature = "touch-ui")]
    pub clock: WallClock,
    /// The time being composed on the Set clock screen, which Settings shows
    /// while there is one.
    #[cfg(feature = "touch-ui")]
    pub clock_draft: Option<u16>,
    /// Whether Settings shows its Auto warmth screen.
    #[cfg(feature = "touch-ui")]
    pub auto_warmth_open: bool,
    #[cfg(feature = "touch-ui")]
    pub auto_warmth: AutoWarmth,
    /// The warmth the reader set by day, which is the one saved. The light
    /// itself is at [`frontlight_warmth`](Self::frontlight_warmth).
    #[cfg(feature = "touch-ui")]
    pub day_warmth: u8,
    /// The evening step the reader changed the warmth in by hand. The change
    /// lasts until the schedule gets to another step.
    #[cfg(feature = "touch-ui")]
    pub warmth_held_step: Option<u8>,
}

impl ReaderState {
    /// Everything that moves a page boundary, packed into one number.
    ///
    /// Line spacing is in, unlike the pagination cache's own layout key: a
    /// spacing change re-walks the same wrap points, which leaves the stored
    /// pagination valid and still moves which page a given place falls on.
    pub const fn layout_stamp(&self) -> u16 {
        layout_stamp_for(
            TypeSettings {
                size: self.font_size,
                spacing: self.line_spacing,
                weight: self.font_weight,
                family: self.font_family,
                alignment: self.alignment,
                suppress_images: matches!(self.image_mode, ImageMode::Suppress),
                margins: self.margins,
                pack: self.font_pack,
            },
            // The page box, not which way up the device is. Both
            // landscapes share one box and both portraits the other, so
            // turning it around moves no page boundary and leaves the page in
            // hand describing the pagination it was counted under. The same
            // predicate the open sends as its `portrait` field.
            is_portrait(self.orientation),
        )
    }

    /// How many SD font packs the Typeface setting steps through.
    pub const fn font_packs(&self) -> u8 {
        match (self.custom_font_available, self.font_pack_count) {
            (false, _) => 0,
            (true, 0) => 1,
            (true, count) => count,
        }
    }

    /// Set the typeface, falling back to Literata for a pack the card does
    /// not have.
    fn set_typeface(&mut self, family: FontFamily, pack: u8) {
        (self.font_family, self.font_pack) = match family {
            FontFamily::Custom if pack < self.font_packs() => (FontFamily::Custom, pack),
            FontFamily::Custom => (FontFamily::Literata, 0),
            family => (family, 0),
        };
    }

    /// Record that `page` was counted under the settings in hand.
    pub const fn stamp_page_layout(&mut self) {
        self.page_layout = Some(self.layout_stamp());
    }

    /// Whether the book on screen is one that could not be read.
    ///
    /// Its page is whatever the app last held and names nothing loaded, so a
    /// save carrying it would make an unreadable book the place a reboot
    /// returns to. Cleared by the book changing or by a load that works.
    pub fn book_unreadable(&self) -> bool {
        self.unreadable_book == Some(self.book_id)
    }

    pub const fn boot() -> Self {
        Self {
            view: AppView::Home,
            page: 0,
            page_layout: None,
            unreadable_book: None,
            selection: 0,
            chapter: 0,
            book_id: 1,
            // Calendula boots into the portrait hold. It is the same
            // `PortraitButtonsLeft` the settings cycle offers, not the
            // format-only buttons-above variant, so the first Change press
            // leaves for landscape and the cycle can return here.
            orientation: DisplayOrientation::PortraitButtonsLeft,
            front_buttons: FrontButtons::PagesRight,
            reading_keys: ReadingKeys::Sheet,
            held_key_spent: None,
            page_return: false,
            refresh_policy: RefreshPolicy::FullOnWake,
            font_size: FontSize::Medium,
            line_spacing: LineSpacing::Normal,
            font_weight: FontWeight::Normal,
            font_family: FontFamily::Literata,
            font_pack: 0,
            font_list: 0,
            alignment: Alignment::Justified,
            margins: Margins::Narrow,
            clock_format: ClockFormat::TwentyFourHour,
            image_mode: ImageMode::Display,
            custom_font_available: false,
            font_pack_count: 0,
            frontlight_available: false,
            frontlight_brightness: 0,
            frontlight_saved_brightness: DEFAULT_FRONTLIGHT_TOGGLE_BRIGHTNESS,
            frontlight_warmth: 0,
            last_button: None,
            battery_percent: 100,
            library_count: 0,
            chapters_expanded: None,
            library_books: 0,
            library_depth: 0,
            library_return_selection: None,
            library_browse: LibraryBrowse::Idle,
            library_browse_epoch: 0,
            catalog_epoch: 0,
            sd_page_count: 0,
            sd_total_pages: 0,
            sd_chapter_count: 1,
            sd_chapter_pages: [0; MAX_SD_CHAPTERS],
            sd_chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            read_request_pending: false,
            reading_overlay: ReadingOverlay::None,
            library_menu: LibraryMenu::None,
            library_request_seq: 0,
            sync_status: SyncStatus::NotConfigured,
            sync_hotspot: false,
            firmware_prompt_seq: 0,
            firmware_prompt_shown: false,
            wifi_ssid: [0; 32],
            wifi_ssid_len: 0,
            #[cfg(feature = "touch-ui")]
            input_model: UiInputModel::BezelKeys,
            #[cfg(feature = "touch-ui")]
            touch_viewport_start: 0,
            #[cfg(feature = "touch-ui")]
            active_book_epoch: None,
            #[cfg(feature = "touch-ui")]
            abandoned_folder_selection: None,
            #[cfg(feature = "touch-ui")]
            library_return_origin: ReturnOrigin::Home,
            #[cfg(feature = "touch-ui")]
            settings_return_origin: ReturnOrigin::Home,
            #[cfg(feature = "touch-ui")]
            touch_place_pending: false,
            #[cfg(feature = "touch-ui")]
            touch_relayout_pending: false,
            #[cfg(feature = "touch-ui")]
            type_draft: None,
            #[cfg(feature = "touch-ui")]
            touch_chapter_jump_seq: 0,
            #[cfg(feature = "touch-ui")]
            builtin_chapter_count: 0,
            #[cfg(feature = "touch-ui")]
            clock: WallClock::ABSENT,
            #[cfg(feature = "touch-ui")]
            clock_draft: None,
            #[cfg(feature = "touch-ui")]
            auto_warmth_open: false,
            #[cfg(feature = "touch-ui")]
            auto_warmth: AutoWarmth::OFF,
            #[cfg(feature = "touch-ui")]
            day_warmth: 0,
            #[cfg(feature = "touch-ui")]
            warmth_held_step: None,
        }
    }

    /// [`boot`](Self::boot) for a wake from a sleep that began on a reading
    /// page: the saved position opens that page again instead of Home.
    pub const fn boot_into_reading() -> Self {
        let mut state = Self::boot();
        state.read_request_pending = true;
        state
    }

    /// Enables or disables board frontlight controls in Settings.
    pub const fn with_frontlight_available(mut self, available: bool) -> Self {
        self.frontlight_available = available;
        self
    }

    /// Copies in the board clock's latest reading, and moves the warmth to
    /// the step Auto warmth has for that time. The Set clock screen's draft
    /// is the reader's own and does not follow the clock.
    #[cfg(feature = "touch-ui")]
    pub const fn with_clock(mut self, clock: WallClock) -> Self {
        self.clock = clock;
        self.follow_auto_warmth()
    }

    #[cfg(feature = "touch-ui")]
    const fn auto_warmth_step(&self) -> auto_warmth::WarmthStep {
        self.auto_warmth
            .at(self.clock.minute_of_day(), self.day_warmth)
    }

    /// Gives the light the scheduled warmth, unless the reader changed it by
    /// hand in this same step.
    #[cfg(feature = "touch-ui")]
    const fn follow_auto_warmth(mut self) -> Self {
        if !self.frontlight_available {
            return self;
        }
        let now = self.auto_warmth_step();
        if let Some(held) = self.warmth_held_step {
            if held == now.step {
                return self;
            }
        }
        self.warmth_held_step = None;
        self.frontlight_warmth = now.warmth;
        self
    }

    /// Changes the Auto warmth settings. The light takes the warmth they ask
    /// for at once, over a change made by hand.
    #[cfg(feature = "touch-ui")]
    const fn set_auto_warmth(mut self, settings: AutoWarmth) -> Self {
        if !self.frontlight_available {
            return self;
        }
        self.auto_warmth = settings;
        self.warmth_held_step = None;
        self.follow_auto_warmth()
    }

    /// The light settings to save. A step of the schedule changes none of
    /// them, and neither does a change by hand that lasts only until the
    /// next step.
    pub const fn saved_light(&self) -> SavedLight {
        SavedLight {
            brightness: self.frontlight_brightness,
            #[cfg(feature = "touch-ui")]
            warmth: self.day_warmth,
            #[cfg(not(feature = "touch-ui"))]
            warmth: self.frontlight_warmth,
            #[cfg(feature = "touch-ui")]
            auto_warmth: self.auto_warmth,
            #[cfg(not(feature = "touch-ui"))]
            auto_warmth: AutoWarmth::OFF,
        }
    }

    /// Takes the saved light settings, and puts the light at the warmth they
    /// give for the time in hand.
    pub const fn with_saved_light(mut self, saved: SavedLight) -> Self {
        self = self.set_frontlight_brightness(saved.brightness);
        #[cfg(not(feature = "touch-ui"))]
        return self.set_frontlight_warmth(saved.warmth);
        #[cfg(feature = "touch-ui")]
        {
            self.day_warmth = if saved.warmth > 100 {
                100
            } else {
                saved.warmth
            };
            self.set_auto_warmth(saved.auto_warmth)
        }
    }

    /// Takes the saved light settings after the reader has changed the light,
    /// and puts what they changed on top. Until the settings load, a warmth
    /// other than zero was set by hand.
    #[cfg(feature = "touch-ui")]
    pub const fn with_late_saved_light(self, saved: SavedLight, keep_brightness: bool) -> Self {
        let next = self.with_saved_light(SavedLight {
            brightness: if keep_brightness {
                self.frontlight_brightness
            } else {
                saved.brightness
            },
            warmth: saved.warmth,
            auto_warmth: if self.auto_warmth.as_u8() == AutoWarmth::OFF.as_u8() {
                saved.auto_warmth
            } else {
                self.auto_warmth
            },
        });
        if self.frontlight_warmth == 0 {
            next
        } else {
            next.set_frontlight_warmth(self.frontlight_warmth)
        }
    }

    /// Puts back the light settings `before` had, so the two can be compared
    /// for everything else.
    pub const fn with_light_of(mut self, before: &Self) -> Self {
        self.frontlight_brightness = before.frontlight_brightness;
        self.frontlight_warmth = before.frontlight_warmth;
        #[cfg(feature = "touch-ui")]
        {
            self.day_warmth = before.day_warmth;
            self.auto_warmth = before.auto_warmth;
            self.warmth_held_step = before.warmth_held_step;
        }
        self
    }

    /// Whether the screen shows the light's warmth, so a scheduled step owes
    /// it a repaint: the reader hub, or the Settings page with the Warmth row.
    #[cfg(feature = "touch-ui")]
    pub fn touch_screen_shows_warmth(&self) -> bool {
        if self.touch_hub_light_eligible() {
            return true;
        }
        if self.input_model != UiInputModel::TouchFirst
            || self.view != AppView::Settings
            || !matches!(self.settings_screen(), SettingsScreen::List(_))
        {
            return false;
        }
        let total = touch_settings_row_count(self.frontlight_available, self.clock);
        let rows = touch_settings_visible_rows(is_portrait(self.orientation), total);
        let start = clamp_page_start(usize::from(self.touch_viewport_start), total, rows);
        touch_settings_row_for_key(SettingKey::FrontlightWarmth, self.frontlight_available)
            .is_some_and(|row| (start..start + rows).contains(&row))
    }

    #[cfg(feature = "touch-ui")]
    const fn settings_screen(&self) -> SettingsScreen {
        match self.clock_draft {
            Some(draft) => SettingsScreen::SetClock(draft),
            None if self.auto_warmth_open => SettingsScreen::AutoWarmth(self.auto_warmth),
            None => SettingsScreen::List(self.auto_warmth),
        }
    }

    /// Selects the board-fixed [`UiInputModel`] before boot render or restore.
    /// Emulators may switch models on a live reading page.
    #[cfg(feature = "touch-ui")]
    pub const fn with_input_model(mut self, input_model: UiInputModel) -> Self {
        self.input_model = input_model;
        self.reading_overlay = self.reading_overlay.for_input_model(input_model);
        if !matches!(input_model, UiInputModel::TouchFirst) {
            self.touch_relayout_pending = false;
            self.type_draft = None;
        }
        self
    }

    #[cfg(feature = "touch-ui")]
    pub fn set_touch_relayout_pending(&mut self, pending: bool) {
        self.touch_relayout_pending = pending;
    }

    /// The saved network's name; empty when none is saved.
    pub fn wifi_ssid(&self) -> &str {
        core::str::from_utf8(&self.wifi_ssid[..self.wifi_ssid_len.min(32) as usize]).unwrap_or("")
    }

    pub fn wifi_network_saved(&self) -> bool {
        self.wifi_ssid_len > 0
    }

    /// Return the state after recording a sample and applying its button to
    /// the current view. Library picks enter a wait for storage; Back leaves
    /// that wait for Home. The caller dispatches the resulting work.
    pub fn apply_input(self, ctx: ReducerContext, event: InputEvent) -> Self {
        #[cfg_attr(not(feature = "touch-ui"), allow(unused_mut))]
        let mut next = match event {
            InputEvent::Sample {
                button: raw_button,
                battery_percent,
            } => {
                #[cfg(feature = "touch-ui")]
                if self.input_model == UiInputModel::TouchFirst {
                    let button = orient_button(self.orientation, raw_button);
                    self.apply_touch_first_sample(ctx, button, battery_percent)
                } else {
                    let button = orient_button(
                        self.orientation,
                        swap_front_pairs(self.front_buttons, raw_button),
                    );
                    // Home is positional, not grammatical: its four actions direct-map
                    // the physical key column, with the ordering itself ranked (continue
                    // second from the top). The front-pair swap moves roles to the
                    // resting thumb, but Home has no roles to move -- riding the swap
                    // would demote continue to the far end and put wireless and settings
                    // on the comfortable pair. So Home maps from the un-swapped keys and
                    // reads the same for every user.
                    let home_button = orient_button(self.orientation, raw_button);
                    self.apply_sample(ctx, button, home_button, battery_percent)
                }
                #[cfg(not(feature = "touch-ui"))]
                {
                    let button = orient_button(
                        self.orientation,
                        swap_front_pairs(self.front_buttons, raw_button),
                    );
                    let home_button = orient_button(self.orientation, raw_button);
                    self.apply_sample(ctx, button, home_button, battery_percent)
                }
            }
            InputEvent::ButtonRepeat {
                button,
                battery_percent,
            } => self.apply_button_repeat(ctx, button, battery_percent),
            #[cfg(feature = "touch-ui")]
            InputEvent::Touch { action, .. } => self.apply_touch_action(ctx, action),
            InputEvent::ToggleFrontlight { battery_percent } => {
                let mut next = self;
                next.battery_percent = battery_percent;
                next.apply_frontlight_toggle()
            }
            #[cfg(feature = "touch-ui")]
            InputEvent::HomeTap { battery_percent } => self.apply_home_tap(ctx, battery_percent),
            #[cfg(feature = "touch-ui")]
            InputEvent::IdleTimeout { .. } => self,
        };
        match event {
            InputEvent::Sample {
                button: Some(button),
                ..
            } => {
                // A pick changes the screen when storage answers, so the
                // press that starts a move through the Library counts too.
                let moved = self.library_browse.is_idle() && !next.library_browse.is_idle();
                next.held_key_spent = (next.view != self.view || moved).then_some(button);
            }
            InputEvent::ButtonRepeat { button, .. } if next.view != self.view => {
                next.held_key_spent = Some(button);
            }
            _ => {}
        }
        #[cfg(feature = "touch-ui")]
        {
            if next.view != AppView::Reading {
                next.touch_relayout_pending = false;
            }
            // The Set clock and Auto warmth screens live inside Settings.
            // Any input that opens or leaves Settings closes them.
            if self.view != AppView::Settings || next.view != AppView::Settings {
                next.clock_draft = None;
                next.auto_warmth_open = false;
            }
            next.settle_type_draft();
            if !ReaderSource::from_book_id(next.book_id).is_sd() {
                next.touch_place_pending = false;
            }
            if next != self {
                next.builtin_chapter_count = ctx.builtin_chapter_count;
            }
        }
        next
    }

    pub const fn set_frontlight_brightness(mut self, brightness: u8) -> Self {
        if self.frontlight_available {
            let clamped = if brightness > 100 { 100 } else { brightness };
            self.frontlight_brightness = clamped;
            if clamped > 0 {
                self.frontlight_saved_brightness = clamped;
            }
        }
        self
    }

    /// Set the warmth by hand. By day, or with Auto warmth off, it is the
    /// warmth the light keeps. In the evening it lasts until the schedule's
    /// next step, and the daytime warmth stays as it was.
    pub const fn set_frontlight_warmth(mut self, warmth: u8) -> Self {
        if self.frontlight_available {
            self.frontlight_warmth = if warmth > 100 { 100 } else { warmth };
            #[cfg(feature = "touch-ui")]
            {
                let step = self.auto_warmth_step().step;
                if step == 0 {
                    self.day_warmth = self.frontlight_warmth;
                    self.warmth_held_step = None;
                } else {
                    self.warmth_held_step = Some(step);
                }
            }
        }
        self
    }

    /// Set both channels by hand. A warmth the light already has is not a
    /// change, so it leaves the schedule as it was.
    pub const fn set_frontlight(self, brightness: u8, warmth: u8) -> Self {
        let next = self.set_frontlight_brightness(brightness);
        if warmth == next.frontlight_warmth {
            next
        } else {
            next.set_frontlight_warmth(warmth)
        }
    }

    fn apply_frontlight_toggle(mut self) -> Self {
        if self.frontlight_available {
            if self.frontlight_brightness > 0 {
                self.frontlight_saved_brightness = self.frontlight_brightness;
                self.frontlight_brightness = 0;
            } else {
                let target = if self.frontlight_saved_brightness > 0 {
                    self.frontlight_saved_brightness
                } else {
                    DEFAULT_FRONTLIGHT_TOGGLE_BRIGHTNESS
                };
                self = self.set_frontlight_brightness(target);
            }
        }
        self
    }

    fn turn_backward(mut self, ctx: ReducerContext) -> Self {
        if ReaderSource::from_book_id(self.book_id).is_sd() {
            if self.page > 0 {
                self.page -= 1;
            }
            self.chapter = self.sd_chapter_for_page(self.page);
            self.selection = self.chapter;
        } else {
            self.chapter = wrap_prev(self.chapter, (ctx.builtin_chapter_count as u16).max(1));
            self.selection = self.chapter;
            self.page = 0;
        }
        self
    }

    #[cfg(feature = "touch-ui")]
    fn apply_touch_first_sample(
        self,
        ctx: ReducerContext,
        button: Option<Button>,
        battery_percent: u8,
    ) -> Self {
        let mut next = self;
        next.battery_percent = battery_percent;
        next.last_button = button;
        match button {
            Some(Button::PageNext) => match self.view {
                AppView::Reading => {
                    if next.has_stale_touch_sd_book() {
                        next.invalidate_stale_reading_session(ctx);
                        return next;
                    }
                    if next.book_unreadable()
                        || next.read_request_pending
                        || next.touch_relayout_pending
                    {
                        return next;
                    }
                    match self.reading_overlay {
                        ReadingOverlay::None | ReadingOverlay::TouchHub => {
                            next.reading_overlay = ReadingOverlay::None;
                            next = next.turn_forward(ctx);
                            if next.page != self.page {
                                next.touch_place_pending = false;
                            }
                            next
                        }
                        // The page is about to be laid out again, so the
                        // key closes the sheet and turns nothing.
                        ReadingOverlay::TouchTypeSheet => {
                            next.reading_overlay = ReadingOverlay::None;
                            next
                        }
                        ReadingOverlay::BezelSheet => next,
                    }
                }
                AppView::Library | AppView::Chapters | AppView::Settings => {
                    next.step_touch_list_page(ctx, true)
                }
                AppView::Home | AppView::Wireless => next,
            },
            Some(Button::PagePrevious) => match self.view {
                AppView::Reading => {
                    if next.has_stale_touch_sd_book() {
                        next.invalidate_stale_reading_session(ctx);
                        return next;
                    }
                    if next.book_unreadable()
                        || next.read_request_pending
                        || next.touch_relayout_pending
                    {
                        return next;
                    }
                    match self.reading_overlay {
                        ReadingOverlay::None | ReadingOverlay::TouchHub => {
                            next.reading_overlay = ReadingOverlay::None;
                            next = next.turn_backward(ctx);
                            if next.page != self.page {
                                next.touch_place_pending = false;
                            }
                            next
                        }
                        // The page is about to be laid out again, so the
                        // key closes the sheet and turns nothing.
                        ReadingOverlay::TouchTypeSheet => {
                            next.reading_overlay = ReadingOverlay::None;
                            next
                        }
                        ReadingOverlay::BezelSheet => next,
                    }
                }
                AppView::Library | AppView::Chapters | AppView::Settings => {
                    next.step_touch_list_page(ctx, false)
                }
                AppView::Home | AppView::Wireless => next,
            },
            Some(Button::Back)
                if self.view == AppView::Reading
                    && self.reading_overlay.is_touch_type_sheet()
                    && !self.touch_relayout_pending =>
            {
                next.reading_overlay = ReadingOverlay::None;
                next
            }
            _ => next,
        }
    }

    #[cfg(feature = "touch-ui")]
    fn apply_home_tap(self, ctx: ReducerContext, battery_percent: u8) -> Self {
        if self.input_model == UiInputModel::BezelKeys {
            return self.apply_input(
                ctx,
                InputEvent::Sample {
                    button: Some(Button::Back),
                    battery_percent,
                },
            );
        }
        let mut next = self;
        next.battery_percent = battery_percent;
        next.last_button = None;
        if next.view == AppView::Reading {
            if !next.reading_overlay.is_none() {
                next.reading_overlay = ReadingOverlay::None;
                return next;
            }
            if next.touch_relayout_pending {
                return next;
            }
            next.view = AppView::Home;
            next.selection = 0;
            next.touch_viewport_start = 0;
            next.library_return_origin = ReturnOrigin::Home;
            next.settings_return_origin = ReturnOrigin::Home;
            next.read_request_pending = false;
            return next;
        }
        next.apply_touch_back(ctx)
    }

    #[cfg(feature = "touch-ui")]
    fn apply_touch_back(mut self, ctx: ReducerContext) -> Self {
        match self.view {
            AppView::Home => self,
            AppView::Reading => {
                match self.reading_overlay {
                    ReadingOverlay::TouchTypeSheet
                    | ReadingOverlay::TouchHub
                    | ReadingOverlay::BezelSheet => {
                        self.reading_overlay = ReadingOverlay::None;
                    }
                    ReadingOverlay::None => {
                        if self.touch_relayout_pending {
                            return self;
                        }
                        self.view = AppView::Home;
                        self.selection = 0;
                        self.touch_viewport_start = 0;
                        self.library_return_origin = ReturnOrigin::Home;
                        self.settings_return_origin = ReturnOrigin::Home;
                        self.read_request_pending = false;
                    }
                }
                self
            }
            AppView::Chapters => {
                if self.has_stale_touch_sd_book() {
                    self.invalidate_stale_reading_session(ctx);
                    return self;
                }
                self.view = AppView::Reading;
                self.selection = self.chapter;
                self.reading_overlay = ReadingOverlay::None;
                self.touch_viewport_start = 0;
                self
            }
            AppView::Library => {
                if matches!(self.library_menu, LibraryMenu::Done { .. }) {
                    self.library_menu = LibraryMenu::None;
                }
                if !self.library_browse.is_idle() {
                    if let LibraryBrowse::Relisting {
                        selection: Some(selection),
                        ..
                    } = self.library_browse
                    {
                        self.selection = selection.min(self.library_count.saturating_sub(1));
                    }
                    self.library_browse = LibraryBrowse::Idle;
                    self.read_request_pending = false;
                    self.apply_abandoned_folder_landing();
                    return self;
                }
                if matches!(
                    self.library_menu,
                    LibraryMenu::Sheet { .. } | LibraryMenu::Details
                ) {
                    self.library_menu = LibraryMenu::None;
                    return self;
                }
                let held = matches!(self.library_menu, LibraryMenu::Busy { .. });
                if self.library_depth > 0 && !held {
                    self.library_request_seq = self.library_request_seq.wrapping_add(1);
                    self.library_browse = LibraryBrowse::Leaving {
                        request_id: self.library_request_seq,
                        browse_epoch: self.library_browse_epoch,
                    };
                    return self;
                }
                self.library_menu = LibraryMenu::None;
                self.abandoned_folder_selection = None;
                self.library_return_selection = Some(self.selection);
                let mut return_view = match self.library_return_origin {
                    ReturnOrigin::Home => AppView::Home,
                    ReturnOrigin::Reading => AppView::Reading,
                };
                if return_view == AppView::Reading && self.has_stale_touch_sd_book() {
                    self.invalidate_stale_reading_session(ctx);
                    return_view = AppView::Home;
                }
                self.library_return_origin = ReturnOrigin::Home;
                self.view = return_view;
                self.selection = if return_view == AppView::Reading {
                    self.chapter
                } else {
                    0
                };
                self.touch_viewport_start = 0;
                self.read_request_pending = false;
                self.reading_overlay = ReadingOverlay::None;
                self
            }
            AppView::Settings => {
                if self.clock_draft.is_some() {
                    // Leaving the Set clock screen drops its draft. The
                    // clock keeps the time it had.
                    self.clock_draft = None;
                    return self;
                }
                #[cfg(feature = "touch-ui")]
                if self.auto_warmth_open {
                    self.auto_warmth_open = false;
                    return self;
                }
                let mut return_view = match self.settings_return_origin {
                    ReturnOrigin::Home => AppView::Home,
                    ReturnOrigin::Reading => AppView::Reading,
                };
                if return_view == AppView::Reading && self.has_stale_touch_sd_book() {
                    self.invalidate_stale_reading_session(ctx);
                    return_view = AppView::Home;
                }
                self.settings_return_origin = ReturnOrigin::Home;
                self.view = return_view;
                self.selection = if return_view == AppView::Reading {
                    self.chapter
                } else {
                    0
                };
                self.touch_viewport_start = 0;
                self.reading_overlay = ReadingOverlay::None;
                self
            }
            AppView::Wireless => {
                if self.sync_status == SyncStatus::ForgetPending {
                    self.sync_status = SyncStatus::Idle;
                } else if let SyncStatus::FirmwareReady { address, .. } = self.sync_status {
                    if self.firmware_prompt_shown {
                        self.sync_status = SyncStatus::Serving(address);
                        self.firmware_prompt_shown = false;
                    }
                } else if matches!(self.sync_status, SyncStatus::InstallingFirmware(_)) {
                    // Wait for the staged image to be armed before resetting.
                } else {
                    self.view = AppView::Home;
                    self.selection = 0;
                    self.touch_viewport_start = 0;
                    self.reset_wireless_session();
                }
                self
            }
        }
    }

    fn apply_button_repeat(self, ctx: ReducerContext, raw: Button, battery_percent: u8) -> Self {
        #[cfg(feature = "touch-ui")]
        if self.input_model == UiInputModel::TouchFirst {
            return self;
        }

        if self.held_key_spent == Some(raw) {
            return self;
        }

        let button = orient_button(
            self.orientation,
            swap_front_pairs(self.front_buttons, Some(raw)),
        );
        if !matches!(self.view, AppView::Library | AppView::Chapters) {
            // Step a value only on a press. Each step repaints the screen,
            // so a held side key does not repeat.
            if self.view == AppView::Settings
                && matches!(button, Some(Button::PagePrevious | Button::PageNext))
            {
                return self;
            }
            // Preserve the original physical repeat keys outside the two lists.
            if matches!(
                raw,
                Button::Previous | Button::Next | Button::PagePrevious | Button::PageNext
            ) {
                let home_button = orient_button(self.orientation, Some(raw));
                return self.apply_sample(ctx, button, home_button, battery_percent);
            }
            return self;
        }

        let forward = match button {
            Some(Button::Next | Button::PageNext) => true,
            Some(Button::Previous) => false,
            _ => return self,
        };
        let portrait = is_portrait(self.orientation);
        let selection = if self.view == AppView::Library {
            if !self.library_browse.is_idle() {
                return self;
            }
            match self.library_menu {
                LibraryMenu::Sheet { .. } => {
                    return self.apply_sample(ctx, button, button, battery_percent);
                }
                LibraryMenu::Busy { .. } | LibraryMenu::Details => return self,
                LibraryMenu::None | LibraryMenu::Done { .. } => {}
            }
            bezel_repeat_index(
                usize::from(self.selection),
                usize::from(self.library_count),
                library_visible_rows(portrait),
                forward,
            ) as u16
        } else {
            let (total, ordinal) = self.visible_chapters_info(ctx, self.selection);
            let target = bezel_toc_repeat_index(
                ordinal,
                total,
                toc_visible_rows(portrait),
                self.expanded_toc_branch(ctx),
                forward,
            );
            if target == ordinal {
                return self;
            }
            self.nth_visible_chapter(ctx, target)
                .unwrap_or(self.selection)
        };
        let mut next = self;
        if matches!(next.library_menu, LibraryMenu::Done { .. }) {
            next.library_menu = LibraryMenu::None;
        }
        if selection != self.selection || next.library_menu != self.library_menu {
            next.selection = selection;
            next.last_button = button;
            next.battery_percent = battery_percent;
        }
        next
    }

    fn apply_sample(
        self,
        ctx: ReducerContext,
        button: Option<Button>,
        home_button: Option<Button>,
        battery_percent: u8,
    ) -> Self {
        let mut next = self;
        next.last_button = button;
        next.battery_percent = battery_percent;

        // A portrait page shows no keys, so the first Back or Confirm raises
        // the key sheet and the next press acts on an icon it shows. With the
        // sheet up, the front pair opens Library and Settings. Without it
        // that pair turns pages, as the side pair does either way.
        if self.view == AppView::Reading
            && is_portrait(self.orientation)
            && self.reading_keys == ReadingKeys::Sheet
        {
            let sheet_up = self.reading_overlay.is_bezel_sheet();
            match button {
                Some(Button::Confirm | Button::Back) if self.reading_overlay.is_none() => {
                    next.reading_overlay = ReadingOverlay::BezelSheet;
                    return next;
                }
                Some(Button::Previous) if sheet_up => {
                    return apply_home_action(next, HomeAction::Files)
                        .returning_to_page()
                        .locating_open_book();
                }
                Some(Button::Next) if sheet_up => {
                    return apply_home_action(next, HomeAction::Settings).returning_to_page();
                }
                Some(Button::Power) | None => {}
                Some(_) => next.reading_overlay = ReadingOverlay::None,
            }
        }

        // A settled per-book-action note lingers until the next press
        // acknowledges it; the press itself still acts normally.
        if matches!(self.library_menu, LibraryMenu::Done { .. }) {
            next.library_menu = LibraryMenu::None;
        }

        // The Library actions sheet and the wait that follows a pick run
        // their own grammar: while either is up, no press may fall through
        // to move the cursor or open a book — the same press must never
        // both answer the sheet and act on the list beneath it, and none
        // may disturb a row the storage task is working on.
        if self.view == AppView::Library {
            if let LibraryMenu::Sheet { row } = self.library_menu {
                match button {
                    // Opening the sheet and confirming a labeled row is the
                    // deliberate two-step; the pick executes. Irreversible
                    // actions add their own confirm stage when they join.
                    Some(Button::Confirm) if self.selection < self.library_count => {
                        return self.confirm_library_sheet_action(next, row);
                    }
                    Some(Button::Next | Button::PageNext) => {
                        let row = wrap_next(row as u16, LIBRARY_ACTIONS.len().max(1) as u16) as u8;
                        next.library_menu = LibraryMenu::Sheet { row };
                        return next;
                    }
                    Some(Button::Previous) => {
                        let row = wrap_prev(row as u16, LIBRARY_ACTIONS.len().max(1) as u16) as u8;
                        next.library_menu = LibraryMenu::Sheet { row };
                        return next;
                    }
                    Some(Button::Power) | None => {}
                    // Back and the summoning side key both dismiss.
                    Some(_) => {
                        next.library_menu = LibraryMenu::None;
                        return next;
                    }
                }
            }
            // Metadata details are a read-only, full-page view. Keep the
            // selected row fixed: no input may fall through to the underlying
            // list or open a book. Back, Confirm and the sheet key close it.
            if self.library_menu == LibraryMenu::Details {
                match button {
                    Some(Button::Back | Button::Confirm | Button::PagePrevious) => {
                        next.library_menu = LibraryMenu::None;
                    }
                    Some(Button::Power) | None => {}
                    Some(_) => {}
                }
                return next;
            }
            // A picked action holds the list still until it settles. The
            // storage task is mid-operation on the selected row: a press
            // that fell through here could move the cursor off the row the
            // note will name, open a book whose cache is being deleted, or
            // pick a second action while the first is unanswered. Back is
            // the deliberate exception — leaving Library is always allowed,
            // and it drops the claim to the answer along with the state.
            if matches!(self.library_menu, LibraryMenu::Busy { .. }) {
                match button {
                    Some(Button::Back) | Some(Button::Power) | None => {}
                    Some(_) => return next,
                }
            }
            // A move through the tree holds the list still for the same
            // reason: the rows are about to be replaced, so a press against
            // the ones on screen would act on a listing that is already
            // gone. Back is the same deliberate exception, and it leaves
            // Library outright rather than stacking a second move: the
            // `library_browse` reset below drops the claim to the answer.
            if !self.library_browse.is_idle() {
                match button {
                    Some(Button::Back) => {
                        if let LibraryBrowse::Relisting {
                            selection: Some(selection),
                            ..
                        } = self.library_browse
                        {
                            next.library_return_selection = Some(selection);
                        }
                        next.library_browse = LibraryBrowse::Idle;
                        next.view = AppView::Home;
                        next.selection = 0;
                        next.read_request_pending = false;
                        next.page_return = false;
                        return next;
                    }
                    Some(Button::Power) | None => {}
                    Some(_) => return next,
                }
            }
        }

        match (self.view, button) {
            (_, None) => {}
            (_, Some(Button::Power)) => {}
            (AppView::Home, Some(_)) => {
                if let Some(home_button) = home_button {
                    next = apply_home_action(next, home_action_for_button(home_button));
                }
            }
            (AppView::Library, Some(Button::Next | Button::PageNext)) => {
                next.selection = wrap_next(self.selection, self.library_item_count(ctx));
            }
            (AppView::Library, Some(Button::Previous)) => {
                next.selection = wrap_prev(self.selection, self.library_item_count(ctx));
            }
            // The side browse key is a navigation alias everywhere else; in
            // Library it opens the per-book actions sheet instead, the same
            // key that arms "forget" on the Wireless screen. Only a real
            // catalog row has actions.
            (AppView::Library, Some(Button::PagePrevious)) => {
                // Books have actions; a folder is a place, not a book, and
                // "clear cache" means nothing on it.
                if self.selection < self.library_books {
                    next.library_menu = LibraryMenu::Sheet {
                        row: self.default_library_sheet_row(),
                    };
                }
            }
            // Imprint key grammar: Back always zooms out one level,
            // Confirm always affirms the screen's primary action.
            (AppView::Library, Some(Button::Confirm)) => {
                if self.selection < self.library_count {
                    next = self.choose_library_entry(next, self.selection);
                }
            }
            (AppView::Library, Some(Button::Back)) => {
                // A picked action holds every other press, and Back is the
                // one way out of that wait. Inside a folder it would
                // otherwise spend itself on the folder and leave the reader
                // held with nothing that answers.
                let held = matches!(self.library_menu, LibraryMenu::Busy { .. });
                if self.library_depth > 0 && !held {
                    // Back zooms out one level, and below the root a level is
                    // a folder rather than the whole screen.
                    next.library_request_seq = self.library_request_seq.wrapping_add(1);
                    next.library_browse = LibraryBrowse::Leaving {
                        request_id: next.library_request_seq,
                        browse_epoch: self.library_browse_epoch,
                    };
                } else {
                    next.library_return_selection = Some(self.selection);
                    next.read_request_pending = false;
                    // The way out of a wait is Home, as its one key says.
                    next.page_return &= !held;
                    next = next.leave_to_origin();
                }
            }
            (AppView::Reading, Some(Button::Next | Button::PageNext)) => {
                next = next.turn_forward(ctx);
            }
            (AppView::Reading, Some(Button::Previous | Button::PagePrevious)) => {
                next = next.turn_backward(ctx);
            }
            (AppView::Reading, Some(Button::Confirm)) => {
                next.view = AppView::Chapters;
                // `chapter` already tracks the reading position (kept current
                // by the firmware's Loaded event, un-capped); opening the list
                // lands the cursor there rather than on the saturated guess.
                next.selection = self.chapter;
                if next.is_chapter_subsection(self.chapter) {
                    next.chapters_expanded = next.find_parent_chapter(self.chapter);
                } else {
                    next.chapters_expanded = None;
                }
            }
            (AppView::Reading, Some(Button::Back)) => {
                next.view = AppView::Home;
                next.selection = 0;
            }
            (AppView::Chapters, Some(Button::Next | Button::PageNext)) => {
                next.selection = self.next_visible_chapter(self.selection, ctx);
            }
            (AppView::Chapters, Some(Button::Previous)) => {
                next.selection = self.prev_visible_chapter(self.selection, ctx);
            }
            (AppView::Chapters, Some(Button::PagePrevious)) => {
                next = next.toggle_chapter_expansion();
            }
            (AppView::Chapters, Some(Button::Confirm)) => {
                next = self.activate_chapter(next, self.selection);
            }
            (AppView::Chapters, Some(Button::Back)) => {
                next.view = AppView::Reading;
            }
            (AppView::Wireless, Some(Button::Confirm)) => match self.sync_status {
                // NotConfigured starts too: with no stored or built-in
                // credentials the wifi task answers with the onboarding
                // portal instead of a station join.
                SyncStatus::NotConfigured
                | SyncStatus::Idle
                | SyncStatus::Error(_)
                | SyncStatus::ServingError(..) => {
                    next = next.start_or_retry_sync();
                }
                // Confirm affirms the forget: the app shell deletes
                // /READER/WIFI.BIN on this transition.
                SyncStatus::ForgetPending => {
                    next.wifi_ssid = [0; 32];
                    next.wifi_ssid_len = 0;
                    next.sync_status = SyncStatus::NotConfigured;
                }
                SyncStatus::FirmwareReady { .. } => next = next.install_firmware(),
                SyncStatus::CredentialsSaved | SyncStatus::Serving(..) => {
                    next.view = AppView::Home;
                    next.selection = 0;
                    next.reset_wireless_session();
                }
                // An in-flight session ignores Confirm until it lands in
                // Serving, CredentialsSaved, or Error.
                _ => {}
            },
            (AppView::Wireless, Some(Button::Back)) => {
                // Back zooms out one level: a pending forget falls back to
                // the idle screen rather than leaving the view.
                if self.sync_status == SyncStatus::ForgetPending {
                    next.sync_status = SyncStatus::Idle;
                } else if let SyncStatus::FirmwareReady { address, .. } = self.sync_status {
                    if self.firmware_prompt_shown {
                        next.sync_status = SyncStatus::Serving(address);
                        next.firmware_prompt_shown = false;
                    }
                } else if matches!(self.sync_status, SyncStatus::InstallingFirmware(_)) {
                    // Wait for the staged image to be armed before resetting.
                } else {
                    // Leaving after the radio started maps to
                    // SyncCommand::Exit in the app shell, which resets the
                    // device; the reducer still returns Home so the
                    // emulator stays navigable.
                    next.view = AppView::Home;
                    next.selection = 0;
                    next.reset_wireless_session();
                }
            }
            (AppView::Wireless, Some(Button::Previous | Button::PagePrevious)) => {
                // The browse key doubles as "forget" while idle; the
                // destructive step still needs its Confirm.
                if self.sync_status == SyncStatus::Idle {
                    next.sync_status = SyncStatus::ForgetPending;
                }
            }
            (AppView::Wireless, Some(Button::Next | Button::PageNext)) => {
                next = next.start_hotspot();
            }
            (AppView::Settings, Some(Button::Next)) => {
                next.selection = wrap_next(
                    self.selection,
                    settings_item_count_for_model(self.frontlight_available, false) as u16,
                );
            }
            (AppView::Settings, Some(Button::Previous)) => {
                next.selection = wrap_prev(
                    self.selection,
                    settings_item_count_for_model(self.frontlight_available, false) as u16,
                );
            }
            // The side pair steps the selected value, back and forward, so
            // a value one step behind is one press away. The front pair
            // keeps moving between rows.
            (AppView::Settings, Some(Button::PageNext)) => {
                next = step_setting_by_row(next, self.bezel_setting_row(), true);
            }
            (AppView::Settings, Some(Button::PagePrevious)) => {
                next = step_setting_by_row(next, self.bezel_setting_row(), false);
            }
            (AppView::Settings, Some(Button::Confirm)) => {
                next = apply_setting(next);
            }
            (AppView::Settings, Some(Button::Back)) => {
                next = next.leave_to_origin();
            }
        }

        // The sheet is a reading-surface state; leaving the page (or the
        // posture that summons it) always drops it.
        if next.view != AppView::Reading
            || (next.reading_overlay.is_bezel_sheet() && !is_portrait(next.orientation))
        {
            next.reading_overlay = ReadingOverlay::None;
        }
        // The way back to the page belongs to the Library or Settings the
        // sheet opened, and goes when the reader leaves it.
        if !matches!(next.view, AppView::Library | AppView::Settings) {
            next.page_return = false;
        }
        // The actions sheet is a Library-surface state; leaving the screen
        // drops it (an in-flight Busy settles silently — the note only
        // shows to someone still looking at Library).
        if next.view != AppView::Library {
            next.library_menu = LibraryMenu::None;
            // And so is a move through the tree. The command is still out
            // there and its answer still comes back; dropping the wait here
            // is what makes that answer land on nobody, which is what the
            // request id in every reply is for.
            next.library_browse = LibraryBrowse::Idle;
            #[cfg(feature = "touch-ui")]
            {
                next.abandoned_folder_selection = None;
            }
        }

        next
    }

    /// Adopt the firmware's uncapped chapter for the page just shown.
    ///
    /// Silent: the Reading view shows page-within-chapter, not the chapter
    /// itself, so no repaint is owed — Home, the sleep screen, Chapters and
    /// the persisted position pick the corrected value up when next used.
    /// That is also why it can ride with the acknowledgement instead of
    /// forcing a render of its own.
    ///
    /// Applied before the render lock is cleared, since clearing it is what
    /// lets the next navigation read [`Self::chapter`].
    ///
    /// Only onto the frame it describes. A press lands while its render is
    /// still in flight — the reducer runs and only the repaint is held back —
    /// so an acknowledgement can arrive for a page the reader has already left,
    /// and adopting its chapter there would pair one page's number with
    /// another's chapter. Nothing is lost by declining: the page moved to has
    /// its own render coming, with its own correction.
    pub fn apply_chapter_cursor(mut self, cursor: ChapterCursor) -> Self {
        if self.book_id == cursor.book_id && self.page == cursor.page {
            self.chapter = cursor.current_chapter;
        }
        self
    }

    /// Adopt the saved reading settings, skipping any that do not decode.
    #[allow(clippy::too_many_arguments)] // One per setting the record carries, decoded here and nowhere else.
    fn adopt_saved_settings(
        &mut self,
        reading_orientation: u8,
        refresh_policy: u8,
        font_size: u8,
        line_spacing: u8,
        font_weight: u8,
        font_family: u8,
        front_buttons: u8,
        alignment: u8,
        image_mode: u8,
        margins: u8,
        clock_format: u8,
    ) {
        if let Some(orientation) = display_orientation_from_u8(reading_orientation) {
            self.orientation = orientation;
        }
        if let Some(policy) = refresh_policy_from_u8(refresh_policy) {
            self.refresh_policy = policy;
        }
        if let Some(size) = FontSize::from_u8(font_size) {
            self.font_size = size;
        }
        if let Some(spacing) = LineSpacing::from_u8(line_spacing) {
            self.line_spacing = spacing;
        }
        if let Some(weight) = FontWeight::from_u8(font_weight) {
            self.font_weight = weight;
        }
        // The saved typeface byte names the pack as well as the family.
        if let Some((family, pack)) = display::font::typeface_from_u8(font_family) {
            self.set_typeface(family, pack);
        }
        if let Some(keys) = FrontKeys::from_u8(front_buttons) {
            self.front_buttons = keys.front_buttons();
            self.reading_keys = keys.reading_keys();
        }
        if let Some(align) = Alignment::from_u8(alignment) {
            self.alignment = align;
        }
        if let Some(mode) = image_mode_from_u8(image_mode) {
            self.image_mode = mode;
        }
        if let Some(margins) = Margins::from_u8(margins) {
            self.margins = margins;
        }
        if let Some(format) = ClockFormat::from_u8(clock_format) {
            self.clock_format = format;
        }
    }

    /// Fold a storage event into the reader state and clamp the Library cursor.
    ///
    /// Rescan notices affect only the matching pending pick. A scan clears
    /// its rescan notice but leaves the pick waiting for its row answer.
    /// The caller handles book-open rollback, storage dispatch, and repainting.
    pub fn apply_library_event(mut self, ctx: ReducerContext, event: LibraryEvent) -> Self {
        #[cfg(feature = "touch-ui")]
        let before = self;
        match event {
            LibraryEvent::Scanned {
                count,
                catalog_epoch,
            } => {
                self.library_count = count;
                // A rescan that replaces the catalog can renumber book indices,
                // so pending `Library/Settings -> Reading` shortcuts must fall
                // back to Home when they refer to an SD book rather than
                // reopening a shifted index. Keep them when the built-in guide
                // is active.
                #[cfg(feature = "touch-ui")]
                if self.catalog_epoch != catalog_epoch
                    && ReaderSource::from_book_id(self.book_id).is_sd()
                {
                    self.library_return_origin = ReturnOrigin::Home;
                    self.settings_return_origin = ReturnOrigin::Home;
                }
                // Row numbers are only meaningful inside one epoch; adopt it
                // so anything the user picks from this list is tagged with
                // the catalog the list was drawn from.
                self.catalog_epoch = catalog_epoch;
                // Boot points at the built-in demo book until the scan
                // proves the card has real books; the title page then
                // adopts the first catalog entry instead of the
                // placeholder. Saved progress (Restored) arrives after
                // and overrides this default, and a demo book that is
                // actually open stays put.
                #[cfg(feature = "touch-ui")]
                let reader_origin = self.input_model == UiInputModel::TouchFirst
                    && ((self.view == AppView::Library
                        && self.library_return_origin == ReturnOrigin::Reading)
                        || (self.view == AppView::Settings
                            && self.settings_return_origin == ReturnOrigin::Reading));
                #[cfg(not(feature = "touch-ui"))]
                let reader_origin = false;
                let reader_origin = reader_origin || self.return_origin() == ReturnOrigin::Reading;
                if count > 0
                    && !ReaderSource::from_book_id(self.book_id).is_sd()
                    && !matches!(self.view, AppView::Reading | AppView::Chapters)
                    && !reader_origin
                {
                    self.book_id = ReaderSource::sd(0).book_id();
                    self.chapter = 0;
                    self.page = 0;
                    self.stamp_page_layout();
                    #[cfg(feature = "touch-ui")]
                    {
                        self.active_book_epoch = Some(catalog_epoch);
                    }
                }
                #[cfg(feature = "touch-ui")]
                if matches!(self.view, AppView::Reading | AppView::Chapters)
                    && self.has_stale_touch_sd_book()
                {
                    self.invalidate_stale_reading_session(ctx);
                }
                if count == 0 {
                    self.read_request_pending = false;
                }
                if self.view == AppView::Library {
                    if count == 0 {
                        self.selection = 0;
                    } else if self.selection >= count {
                        self.selection = count - 1;
                    }
                    if self.read_request_pending {
                        self.read_request_pending = false;
                    }
                }
                // A fresh scan can reorder rows; an open sheet must not
                // carry over to whatever now sits at the cursor.
                if matches!(
                    self.library_menu,
                    LibraryMenu::Sheet { .. } | LibraryMenu::Details
                ) {
                    self.library_menu = LibraryMenu::None;
                }
                // The scan a pick was waiting on is over. The pick itself
                // still waits for its answer.
                if let LibraryBrowse::Choosing { rescanning, .. } = &mut self.library_browse {
                    *rescanning = false;
                }
            }
            LibraryEvent::Loaded {
                book_id,
                pages,
                complete,
                chapters,
                current_chapter,
                chapter_pages,
                chapter_subsections,
                position,
                layout_stamp,
                #[cfg(feature = "touch-ui")]
                place_pending,
                // Routing, repaint, and recovery disposition are owned by
                // the app task, which folds the bounds regardless.
                ..
            } => {
                self.apply_loaded_metadata(
                    book_id,
                    pages,
                    complete,
                    chapters,
                    current_chapter,
                    chapter_pages,
                    chapter_subsections,
                    position,
                    layout_stamp,
                    #[cfg(feature = "touch-ui")]
                    Some(place_pending),
                    true,
                );
            }
            LibraryEvent::ChaptersLoaded {
                request_id: _,
                book_id,
                pages,
                complete,
                chapters,
                current_chapter,
                chapter_pages,
                chapter_subsections,
                layout_stamp,
            } => {
                #[cfg(feature = "touch-ui")]
                let old_anchor_page = (self.input_model == UiInputModel::TouchFirst
                    && self.view == AppView::Chapters)
                    .then(|| {
                        let visible_rows = touch_toc_visible_rows(is_portrait(self.orientation));
                        let (visible_total, selected_visible) =
                            self.visible_chapters_info(ctx, self.selection);
                        aligned_page_start(selected_visible, visible_total, visible_rows) as u16
                    });
                #[cfg(feature = "touch-ui")]
                let old_first = old_anchor_page.and_then(|_| {
                    self.nth_visible_chapter(ctx, usize::from(self.touch_viewport_start))
                });
                self.apply_loaded_metadata(
                    book_id,
                    pages,
                    complete,
                    chapters,
                    current_chapter,
                    chapter_pages,
                    chapter_subsections,
                    None,
                    layout_stamp,
                    #[cfg(feature = "touch-ui")]
                    None,
                    false,
                );
                if self.view == AppView::Chapters
                    && self.book_id == book_id
                    && !self.book_unreadable()
                    && bezel_chapter_selection_follows_load(&self)
                {
                    if self.selection >= self.sd_chapter_count {
                        self.selection = self.chapter.min(self.sd_chapter_count.saturating_sub(1));
                    }
                    if self.is_chapter_subsection(self.selection) {
                        self.chapters_expanded = self.find_parent_chapter(self.selection);
                    }
                }
                #[cfg(feature = "touch-ui")]
                if self.input_model == UiInputModel::TouchFirst && self.view == AppView::Chapters {
                    let old_selection = self.selection;
                    let old_expanded = self.chapters_expanded;
                    if ReaderSource::from_book_id(self.book_id).is_sd() {
                        if self.selection >= self.sd_chapter_count {
                            self.selection =
                                self.chapter.min(self.sd_chapter_count.saturating_sub(1));
                        }
                        if self.is_chapter_subsection(self.selection) {
                            self.chapters_expanded = self.find_parent_chapter(self.selection);
                        }
                    }
                    let visible_rows = touch_toc_visible_rows(is_portrait(self.orientation));
                    let (visible_total, selected_visible) =
                        self.visible_chapters_info(ctx, self.selection);
                    let new_anchor_page =
                        aligned_page_start(selected_visible, visible_total, visible_rows) as u16;
                    let followed_selection = old_anchor_page == Some(self.touch_viewport_start);
                    if followed_selection
                        && (self.selection != old_selection
                            || self.chapters_expanded != old_expanded
                            || new_anchor_page != self.touch_viewport_start)
                    {
                        self.reanchor_touch_viewport(ctx);
                    } else if let Some(first) = old_first {
                        let (_, ordinal) = self.visible_chapters_info(ctx, first);
                        self.touch_viewport_start =
                            aligned_page_start(ordinal, visible_total, visible_rows) as u16;
                    } else {
                        self.touch_viewport_start = clamp_page_start(
                            usize::from(self.touch_viewport_start),
                            visible_total,
                            visible_rows,
                        ) as u16;
                    }
                }
            }
            LibraryEvent::BookOpenFailed { .. } => {
                // The app task owns the rollback: it is the only place that
                // still remembers which book the reader was on before the
                // open, so it applies `restore_after_failed_open` itself.
            }
            LibraryEvent::BookOpenUnreadable { book_id, .. } => {
                // Mark the book unreadable without altering page or chapter,
                // keeping it selected while preventing progress saves.
                if self.book_id == book_id {
                    self.unreadable_book = Some(book_id);
                    self.read_request_pending = false;
                    self.reading_overlay = ReadingOverlay::None;
                    #[cfg(feature = "touch-ui")]
                    {
                        self.type_draft = None;
                        self.touch_place_pending = false;
                        self.touch_relayout_pending = false;
                    }
                }
            }
            LibraryEvent::ChapterPage {
                book_id,
                chapter,
                page,
            } => {
                if self.book_id == book_id {
                    if let Some(slot) = self.sd_chapter_pages.get_mut(chapter as usize) {
                        *slot = page.min(u16::MAX as u32) as u16;
                    }
                }
            }
            LibraryEvent::CustomFont { count, kept, list } => {
                self.custom_font_available = count > 0;
                self.font_pack_count = count;
                self.font_list = list;
                self.page_layout = self
                    .page_layout
                    .map(|stamp| stamp_after_font_rescan(stamp, kept));
                // The place the reader chose may now name another pack.
                let gone = |family, pack| {
                    family == FontFamily::Custom && (pack >= count || !font_pack_kept(kept, pack))
                };
                let page_font_gone = gone(self.font_family, self.font_pack);
                if page_font_gone {
                    self.set_typeface(FontFamily::Literata, 0);
                }
                #[cfg(feature = "touch-ui")]
                {
                    // A picked pack that is gone gives way to the page's own
                    // typeface. The other choices stay.
                    let current = self.type_settings();
                    self.type_draft = self
                        .type_draft
                        .map(|mut draft| {
                            if gone(draft.family, draft.pack) {
                                (draft.family, draft.pack) = (current.family, current.pack);
                            }
                            draft
                        })
                        .filter(|draft| *draft != current);
                    // The page has to be laid out again, and no sheet is open
                    // during a relayout, so the choices are taken now.
                    if page_font_gone && self.drafts_type_settings() {
                        self.reading_overlay = ReadingOverlay::None;
                        self.settle_type_draft();
                    }
                }
            }
            LibraryEvent::CacheCleared { request_id, ok } => {
                // Only someone still waiting on the Library screen sees the
                // note; leaving the screen dropped `Busy` and with it any
                // claim to the answer. The id has to match too: a clear
                // started, walked away from, and started again leaves an
                // older answer still in flight, and it reports on a command
                // this wait never issued — possibly one the storage task
                // refused as stale, which would read here as "cache not
                // cleared" for a clear that is still running.
                if let LibraryMenu::Busy {
                    action,
                    request_id: outstanding,
                    ..
                } = self.library_menu
                {
                    // Exhaustive for the same reason the command side is: an
                    // action added without a settle arm here would match no
                    // pattern and leave its wait up for good. Every action
                    // this event can answer has to be named.
                    let settles = match action {
                        LibraryAction::ClearCache => true,
                        LibraryAction::Details => false, // Details has no storage reply.
                    };
                    if settles && outstanding == request_id {
                        self.library_menu = LibraryMenu::Done { action, ok };
                    }
                }
            }
            // The three answers to a move. Each checks the id for the reason
            // `CacheCleared` does: a move walked away from leaves an older
            // answer in flight, and it describes a folder this wait never
            // asked about.
            LibraryEvent::TitleIndexReady { browse_epoch } => {
                if browse_epoch == self.library_browse_epoch
                    && self.library_browse.is_idle()
                    && !matches!(self.library_menu, LibraryMenu::Busy { .. })
                {
                    self.library_request_seq = self.library_request_seq.wrapping_add(1);
                    self.library_browse = LibraryBrowse::Relisting {
                        request_id: self.library_request_seq,
                        browse_epoch,
                        selection: if self.view == AppView::Library {
                            Some(self.selection)
                        } else {
                            self.library_return_selection
                        },
                    };
                    self.library_menu = LibraryMenu::None;
                }
            }
            LibraryEvent::FolderListed {
                request_id,
                browse_epoch,
                depth,
                count,
                books,
                selection,
            } => {
                // A move the reader walked away from was still carried out,
                // so its rows are taken, or the app and storage browse
                // different folders, even with a newer move out, which storage
                // resolves from here and may answer with no rows. Nobody waits
                // on this answer, so not its cursor.
                let abandoned =
                    request_id.is_some() && self.library_browse.request_id() != request_id;
                if abandoned {
                    self.library_browse_epoch = browse_epoch;
                    self.library_depth = depth;
                    self.library_count = count;
                    self.library_books = books.min(count);
                    if self.view != AppView::Library {
                        self.library_return_selection =
                            Some(selection.min(count.saturating_sub(1)));
                        #[cfg(feature = "touch-ui")]
                        {
                            self.abandoned_folder_selection = None;
                        }
                    } else {
                        #[cfg(feature = "touch-ui")]
                        if self.input_model == UiInputModel::TouchFirst {
                            let landed = selection.min(count.saturating_sub(1));
                            if self.library_browse.is_idle() {
                                self.abandoned_folder_selection = None;
                                self.selection = landed;
                                self.library_return_selection = None;
                                self.reanchor_touch_viewport(ctx);
                            } else {
                                self.abandoned_folder_selection = Some(landed);
                            }
                        }
                    }
                }
                // Storage finds the open book's folder from wherever browsing
                // is, so no listing dooms that move. An unasked one brings
                // its rows, and the wait stays for the folder's own answer.
                let locating = request_id.is_none()
                    && matches!(self.library_browse, LibraryBrowse::Locating { .. });
                let mine = match request_id {
                    Some(id) => self.library_browse.request_id() == Some(id),
                    // Adopted when nothing is in flight, and over a move issued
                    // from a position this listing has left: that move is
                    // already doomed, and holding the old rows until its
                    // refusal arrives would leave the screen naming a folder
                    // the storage task is not in.
                    None => match self.library_browse.browse_epoch() {
                        None => true,
                        Some(issued_in) => locating || issued_in != browse_epoch,
                    },
                };
                if mine {
                    if !locating {
                        self.library_browse = LibraryBrowse::Idle;
                    }
                    #[cfg(feature = "touch-ui")]
                    {
                        self.abandoned_folder_selection = None;
                    }
                    self.library_browse_epoch = browse_epoch;
                    self.library_depth = depth;
                    self.library_count = count;
                    self.library_books = books.min(count);
                    // Where the storage task put the cursor: the top on the
                    // way in, and on the way out the row the folder was
                    // entered from, found by name. `selection` is shared by
                    // every view, so only the Library takes it: an unasked
                    // listing can land on a Settings row or in the chapter
                    // list, where the cursor picks what Confirm does next.
                    if self.view == AppView::Library {
                        self.selection = selection.min(count.saturating_sub(1));
                        self.library_return_selection = None;
                        #[cfg(feature = "touch-ui")]
                        if self.input_model == UiInputModel::TouchFirst {
                            self.reanchor_touch_viewport(ctx);
                        }
                    } else if request_id.is_none() {
                        self.library_return_selection =
                            Some(selection.min(count.saturating_sub(1)));
                    }
                }
                // An open action sheet names a row in the old folder. A late
                // move (or unsolicited relist) may replace that row with another
                // book, so Confirm must not clear the replacement's cache.
                if (abandoned || mine)
                    && matches!(
                        self.library_menu,
                        LibraryMenu::Sheet { .. } | LibraryMenu::Details
                    )
                {
                    self.library_menu = LibraryMenu::None;
                }
            }
            LibraryEvent::RowIsBook {
                request_id,
                index,
                catalog_epoch,
            } => {
                // The row was resolved against storage's current catalog. A
                // response from an older epoch (prior to a rebuild the app has
                // already folded) is stale and rejected, whereas a matching
                // response at the same or newer epoch (e.g. when `Scanned` was
                // dropped while browsing Library) synchronizes `catalog_epoch`.
                // The OpenBook that follows still carries `catalog_epoch` so
                // storage can refuse any rebuild that lands afterward.
                let fresh = (catalog_epoch.wrapping_sub(self.catalog_epoch) as i32) >= 0;
                // Both readings answer one request, so both check that it is
                // the one still being waited on. A stale answer to a press
                // the reader has already moved past would otherwise end a
                // newer move, and the response to that move arrives to find
                // nothing waiting for it.
                let mine = self.library_browse.request_id() == Some(request_id);
                if !fresh && mine {
                    self.library_browse = LibraryBrowse::Idle;
                }
                if fresh && mine {
                    self.catalog_epoch = catalog_epoch;
                    self.library_browse = LibraryBrowse::Idle;
                    #[cfg(feature = "touch-ui")]
                    {
                        self.abandoned_folder_selection = None;
                        self.active_book_epoch = Some(catalog_epoch);
                        self.library_return_origin = ReturnOrigin::Home;
                        self.touch_place_pending = false;
                        self.touch_relayout_pending = false;
                    }
                    // What Confirm used to do the moment it was pressed, now
                    // that the row has a catalog number. The transition into
                    // Reading is what owes the open, and the caller dispatches
                    // it the same way it dispatches one from a keypress.
                    self.library_return_selection = Some(self.selection);
                    self.book_id = ReaderSource::sd(index).book_id();
                    self.view = AppView::Reading;
                    self.chapter = 0;
                    self.selection = 0;
                    self.page = 0;
                    self.stamp_page_layout();
                    self.sd_page_count = 0;
                    self.sd_total_pages = 0;
                    self.sd_chapter_count = 1;
                    self.sd_chapter_pages = [0; MAX_SD_CHAPTERS];
                    self.sd_chapter_subsections = [0; MAX_SD_CHAPTER_SUBSECTIONS / 8];
                    self.chapters_expanded = None;
                    self.read_request_pending = false;
                }
            }
            LibraryEvent::LibraryUnreadable { browse_epoch } => {
                // Nobody pressed anything, so this is read the way an
                // unsolicited listing is: adopted when nothing is in flight,
                // and over a move issued from the position this scan left.
                let mine = match self.library_browse.browse_epoch() {
                    None => true,
                    Some(issued_in) => issued_in != browse_epoch,
                };
                if mine {
                    self.library_browse = LibraryBrowse::Idle;
                    #[cfg(feature = "touch-ui")]
                    {
                        self.abandoned_folder_selection = None;
                    }
                    self.library_browse_epoch = browse_epoch;
                    self.library_depth = 0;
                    self.library_count = 0;
                    self.library_books = 0;
                    self.library_return_selection = None;
                    self.read_request_pending = false;
                    // The accepted unreadable report invalidates the row
                    // currently named by an open sheet or Details view.
                    // Do not dismiss a Busy command that still owes a reply.
                    if matches!(
                        self.library_menu,
                        LibraryMenu::Sheet { .. } | LibraryMenu::Details
                    ) {
                        self.library_menu = LibraryMenu::None;
                    }
                    // The cursor is the Library's only when the Library is
                    // up; see `FolderListed`.
                    if self.view == AppView::Library {
                        self.selection = 0;
                    }
                }
            }
            LibraryEvent::Rescanning { request_id } => {
                // Only for the pick still waiting: one walked away from has
                // nobody to tell.
                if let LibraryBrowse::Choosing {
                    request_id: outstanding,
                    rescanning,
                    ..
                } = &mut self.library_browse
                {
                    if *outstanding == request_id && !*rescanning {
                        *rescanning = true;
                    }
                }
            }
            LibraryEvent::RowFailed { request_id } => {
                if self.library_browse.request_id() == Some(request_id) {
                    // Nothing moved. The rows on screen are the rows that are
                    // there, and the repaint puts the rail back.
                    self.library_browse = LibraryBrowse::Idle;
                    #[cfg(feature = "touch-ui")]
                    self.apply_abandoned_folder_landing();
                }
            }
            LibraryEvent::Restored {
                book_id,
                catalog_epoch,
                chapter,
                page,
                page_count,
                reading_orientation,
                refresh_policy,
                font_size,
                line_spacing,
                font_weight,
                font_family,
                front_buttons,
                alignment,
                image_mode,
                margins,
                clock_format,
            } => {
                self.book_id = book_id;
                #[cfg(feature = "touch-ui")]
                {
                    self.active_book_epoch = ReaderSource::from_book_id(book_id)
                        .is_sd()
                        .then_some(catalog_epoch);
                    self.touch_place_pending = false;
                    self.touch_relayout_pending = false;
                }
                if self.catalog_epoch == 0 && catalog_epoch != 0 {
                    self.catalog_epoch = catalog_epoch;
                }
                self.chapter = chapter;
                self.page = page;
                // The restored page was counted on a previous boot; clear any
                // layout stamp (e.g. from an earlier `Scanned`) so the next
                // open resolves the stored content place.
                self.page_layout = None;
                // Give the Home progress bar a real denominator on wake, before
                // the book opens; the Loaded event refreshes it once read.
                self.sd_page_count = page_count;
                self.sd_total_pages = page_count;
                if self.read_request_pending && ReaderSource::from_book_id(book_id).is_sd() {
                    // As Home's continue key: the page is drawn once the
                    // open resolves it.
                    self.view = AppView::Reading;
                    self.selection = chapter;
                } else if self.view == AppView::Chapters {
                    // Home/Settings keep their own key selection; only the
                    // chapter list tracks the restored chapter cursor.
                    self.selection = chapter;
                }
                self.read_request_pending = false;
                self.adopt_saved_settings(
                    reading_orientation,
                    refresh_policy,
                    font_size,
                    line_spacing,
                    font_weight,
                    font_family,
                    front_buttons,
                    alignment,
                    image_mode,
                    margins,
                    clock_format,
                );
            }
            LibraryEvent::SettingsRestored {
                reading_orientation,
                refresh_policy,
                font_size,
                line_spacing,
                font_weight,
                font_family,
                front_buttons,
                alignment,
                image_mode,
                margins,
                clock_format,
            } => {
                self.read_request_pending = false;
                self.adopt_saved_settings(
                    reading_orientation,
                    refresh_policy,
                    font_size,
                    line_spacing,
                    font_weight,
                    font_family,
                    front_buttons,
                    alignment,
                    image_mode,
                    margins,
                    clock_format,
                );
            }
            LibraryEvent::FrontlightRestored(saved) => {
                if self.frontlight_available {
                    self = self.with_saved_light(saved);
                } else {
                    let clamped = saved.brightness.min(100);
                    self.frontlight_brightness = clamped;
                    if clamped > 0 {
                        self.frontlight_saved_brightness = clamped;
                    }
                    self.frontlight_warmth = saved.warmth.min(100);
                }
            }
        }
        if self.view == AppView::Library {
            self.selection = self
                .selection
                .min(self.library_item_count(ctx).saturating_sub(1));
            #[cfg(feature = "touch-ui")]
            if self.input_model == UiInputModel::TouchFirst {
                self.touch_viewport_start = clamp_page_start(
                    usize::from(self.touch_viewport_start),
                    usize::from(self.library_count),
                    touch_library_visible_rows(is_portrait(self.orientation)),
                ) as u16;
            }
        }
        #[cfg(feature = "touch-ui")]
        {
            if !ReaderSource::from_book_id(self.book_id).is_sd() {
                self.touch_place_pending = false;
            }
            if self != before {
                self.builtin_chapter_count = ctx.builtin_chapter_count;
            }
        }
        self
    }

    #[expect(clippy::too_many_arguments)] // Loaded book metadata fields passed directly to avoid a single-use wrapper struct.
    fn apply_loaded_metadata(
        &mut self,
        book_id: u32,
        pages: u32,
        complete: bool,
        chapters: u16,
        current_chapter: u16,
        chapter_pages: [u16; MAX_SD_CHAPTERS],
        chapter_subsections: [u8; MAX_SD_CHAPTER_SUBSECTIONS / 8],
        position: Option<u32>,
        layout_stamp: Option<LayoutStamp>,
        #[cfg(feature = "touch-ui")] place_pending: Option<bool>,
        clear_unreadable: bool,
    ) {
        if self.book_id != book_id {
            return;
        }
        let current_layout = self.layout_stamp();
        let event_layout = layout_stamp.map(LayoutStamp::raw);
        if let Some(stamp) = event_layout {
            if stamp != current_layout && self.page_layout.is_some_and(|existing| existing != stamp)
            {
                return;
            }
        }
        #[cfg(feature = "touch-ui")]
        if let Some(pending) = place_pending {
            self.touch_place_pending = pending;
        }
        if clear_unreadable {
            // Whatever this book could not do before, it has a page
            // now, so it may hold the durable record again.
            self.unreadable_book = None;
        } else if self.book_unreadable() {
            // A chapter-list completion (including a failed or sync-refused
            // TOC load) did not open a readable page; keep the unreadable
            // fence and preserved page intact.
            return;
        }
        self.sd_page_count = pages.max(1);
        self.sd_total_pages = if complete { pages.max(1) } else { 0 };
        self.sd_chapter_count = chapters.max(1);
        self.sd_chapter_pages = chapter_pages;
        self.sd_chapter_subsections = chapter_subsections;
        // A landing page the storage task chose (resume, chapter
        // jump) replaces the page that was asked for; otherwise
        // the app's own page stands and is only clamped to the
        // book it now knows the length of.
        self.page = position
            .unwrap_or(self.page)
            .min(self.sd_page_count.saturating_sub(1));
        // Counted under the layout this event ran with, which is what makes
        // the number comparable later. Background updates from an earlier
        // layout leave the old stamp in place so Continue resolves the place.
        self.page_layout = Some(event_layout.unwrap_or(current_layout));
        // The firmware owns the true current chapter over the whole
        // book; adopt it so the cursor tracks past the cap that the
        // page-turn recompute (sd_chapter_for_page) saturates at.
        self.chapter = current_chapter;
    }

    /// Mark the active firmware question as drawn when `prompt_id` matches it.
    pub fn apply_firmware_prompt_shown(mut self, prompt_id: u8) -> Self {
        if self.view == AppView::Wireless
            && matches!(
                self.sync_status,
                SyncStatus::FirmwareReady {
                    prompt_id: current, ..
                } if current == prompt_id
            )
        {
            self.firmware_prompt_shown = true;
        }
        self
    }

    pub fn apply_sync_event(mut self, event: SyncEvent) -> Self {
        self.sync_status = match event {
            // The boot-time probe names the saved network without touching
            // the session; it only upgrades an untouched screen.
            SyncEvent::NetworkSaved(ssid) => {
                self.wifi_ssid = ssid.bytes;
                self.wifi_ssid_len = ssid.len;
                match self.sync_status {
                    SyncStatus::NotConfigured => SyncStatus::Idle,
                    status => status,
                }
            }
            SyncEvent::Connecting => {
                self.firmware_prompt_shown = false;
                SyncStatus::Connecting
            }
            SyncEvent::Connected(ip) => {
                self.firmware_prompt_shown = false;
                SyncStatus::Connected(ip)
            }
            SyncEvent::PortalUp(psk, ssid) => {
                self.firmware_prompt_shown = false;
                SyncStatus::PortalUp(psk, ssid)
            }
            SyncEvent::HotspotUp(psk, ssid) => {
                self.firmware_prompt_shown = false;
                SyncStatus::HotspotUp(psk, ssid)
            }
            SyncEvent::Serving(address) => {
                self.firmware_prompt_shown = false;
                SyncStatus::Serving(address)
            }
            SyncEvent::FirmwareReady(version) => match self.sync_status {
                SyncStatus::Serving(address) | SyncStatus::FirmwareReady { address, .. } => {
                    self.firmware_prompt_seq = self.firmware_prompt_seq.wrapping_add(1).max(1);
                    self.firmware_prompt_shown = false;
                    SyncStatus::FirmwareReady {
                        address,
                        version,
                        prompt_id: self.firmware_prompt_seq,
                    }
                }
                SyncStatus::ServingError(address, error) if error != SyncError::FirmwareArmed => {
                    self.firmware_prompt_seq = self.firmware_prompt_seq.wrapping_add(1).max(1);
                    self.firmware_prompt_shown = false;
                    SyncStatus::FirmwareReady {
                        address,
                        version,
                        prompt_id: self.firmware_prompt_seq,
                    }
                }
                status => status,
            },
            SyncEvent::CredentialsSaved(ssid) => {
                self.firmware_prompt_shown = false;
                self.wifi_ssid = ssid.bytes;
                self.wifi_ssid_len = ssid.len;
                SyncStatus::CredentialsSaved
            }
            SyncEvent::Failed(error) => {
                self.firmware_prompt_shown = false;
                match self.sync_status {
                    SyncStatus::Serving(address)
                    | SyncStatus::FirmwareReady { address, .. }
                    | SyncStatus::InstallingFirmware(address)
                    | SyncStatus::ServingError(address, _) => {
                        SyncStatus::ServingError(address, error)
                    }
                    _ => SyncStatus::Error(error),
                }
            }
        };
        self
    }

    /// Ask for the book hotspot, from a Wireless screen with no session yet.
    /// Not from an error: the radio may already be set up to join a network,
    /// and only the reset on leaving the screen undoes that.
    fn start_hotspot(mut self) -> Self {
        if self.view == AppView::Wireless
            && matches!(
                self.sync_status,
                SyncStatus::NotConfigured | SyncStatus::Idle
            )
        {
            self.sync_hotspot = true;
            self.sync_status = SyncStatus::StartingHotspot;
        }
        self
    }

    fn start_or_retry_sync(mut self) -> Self {
        if self.view == AppView::Wireless {
            match self.sync_status {
                SyncStatus::NotConfigured | SyncStatus::Idle => {
                    self.sync_hotspot = false;
                    self.sync_status = SyncStatus::Starting;
                }
                SyncStatus::ServingError(address, SyncError::FirmwareArmed) => {
                    self.sync_status = SyncStatus::InstallingFirmware(address);
                }
                SyncStatus::ServingError(address, _) => {
                    self.sync_status = SyncStatus::Serving(address);
                }
                SyncStatus::Error(error) if error.is_retryable() => {
                    self.sync_status = if self.sync_hotspot {
                        SyncStatus::StartingHotspot
                    } else {
                        SyncStatus::Starting
                    };
                }
                _ => {}
            }
        }
        self
    }

    fn install_firmware(mut self) -> Self {
        if self.view == AppView::Wireless && self.firmware_prompt_shown {
            if let SyncStatus::FirmwareReady { address, .. } = self.sync_status {
                self.sync_status = SyncStatus::InstallingFirmware(address);
                self.firmware_prompt_shown = false;
            }
        }
        self
    }

    fn reset_wireless_session(&mut self) {
        self.firmware_prompt_shown = false;
        if matches!(
            self.sync_status,
            SyncStatus::ServingError(_, SyncError::FirmwareArmed)
        ) {
            return;
        }
        self.sync_status = self.wireless_entry_status();
        self.sync_hotspot = false;
    }

    /// Return the session command that `self` requests and `previous`
    /// did not.
    pub fn sync_command_since(&self, previous: &Self) -> Option<SyncCommand> {
        if self.sync_status == previous.sync_status {
            return None;
        }
        match self.sync_status {
            SyncStatus::Starting => Some(SyncCommand::Start),
            SyncStatus::StartingHotspot => Some(SyncCommand::StartHotspot),
            SyncStatus::InstallingFirmware(_)
                if matches!(
                    previous.sync_status,
                    SyncStatus::ServingError(_, SyncError::FirmwareArmed)
                ) =>
            {
                Some(SyncCommand::RestartForFirmware)
            }
            SyncStatus::InstallingFirmware(_) => Some(SyncCommand::InstallFirmware),
            SyncStatus::Serving(_)
                if matches!(previous.sync_status, SyncStatus::FirmwareReady { .. }) =>
            {
                Some(SyncCommand::DiscardFirmware)
            }
            _ => None,
        }
    }

    /// What the Wireless screen shows on entry, before any session: the
    /// connect offer when a network is saved, the set-up offer otherwise.
    pub fn wireless_entry_status(&self) -> SyncStatus {
        if self.wifi_network_saved() {
            SyncStatus::Idle
        } else {
            SyncStatus::NotConfigured
        }
    }

    /// Snapshot the current view, reading settings, and Library waits for a
    /// render. `requested_at_ms` is zero until the sender stamps the request.
    pub fn render_request(self, kind: RenderKind) -> RenderRequest {
        let type_settings = self.shown_type_settings();
        RenderRequest {
            kind,
            view: self.view,
            page: self.page,
            page_count: self.sd_total_pages,
            chapter: self.chapter,
            selection: self.selection,
            book_id: self.book_id,
            orientation: self.orientation,
            front_keys: self.front_keys(),
            reading_overlay: self.reading_overlay,
            library_menu: self.library_menu,
            library_move_pending: !self.library_browse.is_idle(),
            library_rescanning: self.library_browse.rescanning(),
            footer_percent: None,
            refresh_policy: self.refresh_policy,
            font_size: type_settings.size,
            line_spacing: type_settings.spacing,
            font_weight: type_settings.weight,
            font_family: type_settings.family,
            font_pack: type_settings.pack,
            alignment: type_settings.alignment,
            margins: type_settings.margins,
            image_mode: self.image_mode,
            frontlight_available: self.frontlight_available,
            frontlight_brightness: self.frontlight_brightness,
            frontlight_warmth: self.frontlight_warmth,
            // The producer stamps this at the send site; app-core has no clock.
            requested_at_ms: 0,
            last_button: self.last_button,
            battery_percent: self.battery_percent,
            library_count: self.library_count,
            chapters_expanded: self.chapters_expanded,
            #[cfg(feature = "touch-ui")]
            input_model: self.input_model,
            return_origin: self.return_origin(),
            #[cfg(feature = "touch-ui")]
            touch_home_continue: self.touch_home_continue(),
            #[cfg(feature = "touch-ui")]
            custom_font_available: self.custom_font_available,
            #[cfg(feature = "touch-ui")]
            font_pack_count: self.font_packs(),
            #[cfg(feature = "touch-ui")]
            touch_library_in_folder: self.library_depth > 0,
            #[cfg(feature = "touch-ui")]
            touch_reading_hub: {
                let caps = if self.view == AppView::Reading
                    && self.input_model == UiInputModel::TouchFirst
                {
                    self.touch_reading_hub_caps()
                } else {
                    TouchReadingHubCaps::EMPTY
                };
                caps.with_book_unreadable(self.book_unreadable())
                    .with_type_sample(self.type_draft.is_some())
            },
            #[cfg(feature = "touch-ui")]
            touch_viewport_start: self.touch_viewport_start,
            #[cfg(feature = "touch-ui")]
            clock: self.clock,
            #[cfg(feature = "touch-ui")]
            settings_screen: PackedSettingsScreen::new(self.settings_screen()),
            #[cfg(feature = "touch-ui")]
            clock_format: self.clock_format,
            sync_status: self.sync_status,
            wifi_ssid: self.wifi_ssid,
            wifi_ssid_len: self.wifi_ssid_len,
        }
    }

    /// The two front-key settings as one byte.
    pub const fn front_keys(&self) -> FrontKeys {
        FrontKeys::new(self.front_buttons, self.reading_keys)
    }

    /// Marks the Library or Settings just opened as one the key sheet
    /// opened, so Back there returns to the page.
    fn returning_to_page(mut self) -> Self {
        self.page_return = true;
        self.reading_overlay = ReadingOverlay::None;
        self
    }

    /// Asks storage to list the folder that holds the open book, for the
    /// Library the key sheet just opened. A book on the card has a folder.
    /// This drops the wait for a relist still out, as Back does for a move,
    /// and the folder's rows replace the ones the relist's answer brings.
    fn locating_open_book(mut self) -> Self {
        if self.view == AppView::Library && ReaderSource::from_book_id(self.book_id).is_sd() {
            self.library_request_seq = self.library_request_seq.wrapping_add(1);
            self.library_browse = LibraryBrowse::Locating {
                request_id: self.library_request_seq,
                browse_epoch: self.library_browse_epoch,
            };
        }
        self
    }

    /// Leaves Library or Settings for the page the key sheet was raised
    /// over, or for Home when the reader came from there.
    fn leave_to_origin(mut self) -> Self {
        if self.page_return {
            self.view = AppView::Reading;
            self.selection = self.chapter;
        } else {
            self.view = AppView::Home;
            self.selection = 0;
        }
        self.page_return = false;
        self
    }

    /// Where Back leads from the Library or Settings on screen.
    pub fn return_origin(&self) -> ReturnOrigin {
        #[cfg(feature = "touch-ui")]
        if self.input_model == UiInputModel::TouchFirst {
            return self.touch_effective_return_origin();
        }
        if self.page_return && matches!(self.view, AppView::Library | AppView::Settings) {
            ReturnOrigin::Reading
        } else {
            ReturnOrigin::Home
        }
    }

    /// The stable index of the Settings row the key boards' cursor is on.
    fn bezel_setting_row(&self) -> u16 {
        bezel_settings_row_index(usize::from(self.selection), self.frontlight_available) as u16
    }

    pub fn persisted(self) -> PersistedAppState {
        PersistedAppState {
            book_id: self.book_id,
            chapter: self.chapter,
            screen: self.page,
            shell_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
            reading_orientation: self.orientation as u8,
            refresh_policy: self.refresh_policy as u8,
            font_size: self.font_size as u8,
            line_spacing: self.line_spacing as u8,
            font_weight: self.font_weight as u8,
            font_family: self.type_settings().typeface(),
            front_buttons: self.front_keys().as_u8(),
            alignment: self.alignment as u8,
            image_mode: self.image_mode as u8,
            margins: self.margins as u8,
            clock_format: self.clock_format as u8,
            font_list: if self.font_family == FontFamily::Custom {
                self.font_list
            } else {
                0
            },
            frontlight_available: self.frontlight_available,
            frontlight_brightness: self.frontlight_brightness,
            frontlight_warmth: self.saved_light().warmth,
            source_hash: 0,
            source_size: 0,
        }
    }

    /// The type settings to show: the choices waiting in the Type sheet, or
    /// else the ones the page is set in.
    fn shown_type_settings(self) -> TypeSettings {
        #[cfg(feature = "touch-ui")]
        if let Some(draft) = self.type_draft {
            return draft;
        }
        self.type_settings()
    }

    /// Take `settings` as the reader's own. Images are not a type choice, so
    /// `suppress_images` is left alone.
    #[cfg(feature = "touch-ui")]
    fn set_type_settings(&mut self, settings: TypeSettings) {
        self.font_size = settings.size;
        self.line_spacing = settings.spacing;
        self.font_weight = settings.weight;
        self.set_typeface(settings.family, settings.pack);
        self.alignment = settings.alignment;
        self.margins = settings.margins;
    }

    /// Apply a change made in the Type sheet over a card book to the draft.
    /// The book keeps its layout until the sheet closes.
    #[cfg(feature = "touch-ui")]
    fn draft_type_setting(mut self, change: impl FnOnce(Self) -> Self) -> Self {
        let mut shown = self;
        shown.set_type_settings(self.shown_type_settings());
        let chosen = change(shown).type_settings();
        self.type_draft = (chosen != self.type_settings()).then_some(chosen);
        self
    }

    /// Whether a type change now belongs in the draft. The built-in guide is
    /// laid out in memory, so it follows each tap itself.
    #[cfg(feature = "touch-ui")]
    fn drafts_type_settings(&self) -> bool {
        self.view == AppView::Reading
            && self.reading_overlay.is_touch_type_sheet()
            && ReaderSource::from_book_id(self.book_id).is_sd()
    }

    /// Once the sheet is gone, take its draft as the reader's settings. A
    /// reading session that ended under the sheet drops the draft instead.
    #[cfg(feature = "touch-ui")]
    fn settle_type_draft(&mut self) {
        if self.type_draft.is_none() || self.drafts_type_settings() {
            return;
        }
        if let Some(draft) = self.type_draft.take() {
            if self.active_book_epoch.is_some() && !self.book_unreadable() {
                self.set_type_settings(draft);
            }
        }
    }

    pub fn type_settings(self) -> TypeSettings {
        TypeSettings {
            size: self.font_size,
            spacing: self.line_spacing,
            weight: self.font_weight,
            family: self.font_family,
            alignment: self.alignment,
            suppress_images: self.image_mode == ImageMode::Suppress,
            margins: self.margins,
            pack: self.font_pack,
        }
    }

    fn turn_forward(mut self, ctx: ReducerContext) -> Self {
        if ReaderSource::from_book_id(self.book_id).is_sd() {
            if self.page.saturating_add(1) < self.sd_page_count {
                self.page = self.page.saturating_add(1);
            } else {
                self.page = self.sd_page_count.saturating_sub(1);
            }
            self.chapter = self.sd_chapter_for_page(self.page);
        } else {
            self.chapter = wrap_next(self.chapter, (ctx.builtin_chapter_count as u16).max(1));
            self.page = 0;
        }
        self.selection = self.chapter;
        self
    }

    /// The render a Next press would lead to from here: the following page
    /// of the card book being read. Compare it with that render by
    /// [`RenderRequest::reading_page_key`]; the per-press fields differ.
    /// `None` outside Reading, for the built-in book, while a turn already
    /// waits for its page, on the last page.
    pub fn next_page_request(self, ctx: ReducerContext) -> Option<RenderRequest> {
        #[cfg(feature = "touch-ui")]
        let relayout_pending = self.touch_relayout_pending;
        #[cfg(not(feature = "touch-ui"))]
        let relayout_pending = false;
        if self.view != AppView::Reading
            || !self.reading_overlay.is_none()
            || !ReaderSource::from_book_id(self.book_id).is_sd()
            || self.read_request_pending
            || relayout_pending
        {
            return None;
        }
        let next = self.turn_forward(ctx);
        (next.page > self.page).then(|| next.render_request(RenderKind::Page))
    }

    /// Where the reader sits before an open, so an aborted transaction can put
    /// it back. Taken before the state that requests the open, never after.
    pub fn open_rollback(self) -> BookOpenRollback {
        BookOpenRollback {
            book_id: self.book_id,
            chapter: self.chapter,
            page: self.page,
            page_layout: self.page_layout,
            view: self.view,
            selection: self.selection,
            sd_page_count: self.sd_page_count,
            sd_total_pages: self.sd_total_pages,
            sd_chapter_count: self.sd_chapter_count,
            sd_chapter_pages: self.sd_chapter_pages,
            sd_chapter_subsections: self.sd_chapter_subsections,
            chapters_expanded: self.chapters_expanded,
            #[cfg(feature = "touch-ui")]
            touch_viewport_start: self.touch_viewport_start,
            #[cfg(feature = "touch-ui")]
            library_browse_epoch: self.library_browse_epoch,
            #[cfg(feature = "touch-ui")]
            catalog_epoch: self.catalog_epoch,
            #[cfg(feature = "touch-ui")]
            active_book_epoch: self.active_book_epoch,
            #[cfg(feature = "touch-ui")]
            library_return_origin: self.library_return_origin,
            #[cfg(feature = "touch-ui")]
            settings_return_origin: self.settings_return_origin,
            // Closing the Type sheet starts a relayout, so a refused one goes
            // back to the page.
            #[cfg(feature = "touch-ui")]
            reading_overlay: if self.reading_overlay.is_touch_type_sheet() {
                ReadingOverlay::None
            } else {
                self.reading_overlay
            },
            #[cfg(feature = "touch-ui")]
            touch_place_pending: self.touch_place_pending,
            #[cfg(feature = "touch-ui")]
            orientation: self.orientation,
            #[cfg(feature = "touch-ui")]
            font_size: self.font_size,
            #[cfg(feature = "touch-ui")]
            line_spacing: self.line_spacing,
            #[cfg(feature = "touch-ui")]
            font_weight: self.font_weight,
            #[cfg(feature = "touch-ui")]
            font_family: self.font_family,
            #[cfg(feature = "touch-ui")]
            font_pack: self.font_pack,
            #[cfg(feature = "touch-ui")]
            alignment: self.alignment,
            #[cfg(feature = "touch-ui")]
            margins: self.margins,
            #[cfg(feature = "touch-ui")]
            image_mode: self.image_mode,
        }
    }

    /// Puts the reader back on the book it was reading when a book-open
    /// transaction aborted.
    ///
    /// Position and navigation bounds together. Nothing reloads the old book
    /// after a switch that never happened, so this is the only chance to undo
    /// what selecting the new one overwrote; see [`BookOpenRollback`].
    pub fn restore_after_failed_open(mut self, rollback: BookOpenRollback) -> Self {
        self.book_id = rollback.book_id;
        self.chapter = rollback.chapter;
        self.page = rollback.page;
        self.page_layout = rollback.page_layout;
        self.view = rollback.view;
        self.selection = rollback.selection;
        self.sd_page_count = rollback.sd_page_count;
        self.sd_total_pages = rollback.sd_total_pages;
        self.sd_chapter_count = rollback.sd_chapter_count;
        self.sd_chapter_pages = rollback.sd_chapter_pages;
        self.sd_chapter_subsections = rollback.sd_chapter_subsections;
        self.chapters_expanded = rollback.chapters_expanded;
        #[cfg(feature = "touch-ui")]
        {
            self.orientation = rollback.orientation;
            if self.view == AppView::Library
                && rollback.library_browse_epoch != self.library_browse_epoch
            {
                let landed = self
                    .library_return_selection
                    .take()
                    .unwrap_or(0)
                    .min(self.library_count.saturating_sub(1));
                self.selection = landed;
                self.touch_viewport_start = if self.input_model == UiInputModel::TouchFirst {
                    aligned_page_start(
                        usize::from(self.selection),
                        usize::from(self.library_count),
                        touch_library_visible_rows(is_portrait(self.orientation)),
                    ) as u16
                } else {
                    0
                };
            } else {
                self.touch_viewport_start = rollback.touch_viewport_start;
            }
            self.active_book_epoch = rollback.active_book_epoch;
            let same_epoch = rollback.catalog_epoch == self.catalog_epoch;
            self.library_return_origin = if same_epoch {
                rollback.library_return_origin
            } else {
                ReturnOrigin::Home
            };
            self.settings_return_origin = if same_epoch {
                rollback.settings_return_origin
            } else {
                ReturnOrigin::Home
            };
            self.reading_overlay = rollback.reading_overlay.for_input_model(self.input_model);
            self.touch_place_pending = rollback.touch_place_pending;
            self.touch_relayout_pending = false;
            if self.input_model == UiInputModel::TouchFirst && self.view == AppView::Library {
                self.selection = self.selection.min(self.library_count.saturating_sub(1));
                self.touch_viewport_start = clamp_page_start(
                    usize::from(self.touch_viewport_start),
                    usize::from(self.library_count),
                    touch_library_visible_rows(is_portrait(self.orientation)),
                ) as u16;
            }
            self.font_size = rollback.font_size;
            self.line_spacing = rollback.line_spacing;
            self.font_weight = rollback.font_weight;
            self.set_typeface(rollback.font_family, rollback.font_pack);
            self.alignment = rollback.alignment;
            self.margins = rollback.margins;
            self.image_mode = rollback.image_mode;
            let layout_lost = rollback.page_layout.is_some_and(|stamp| {
                stamped_typeface(stamp)
                    == display::font::typeface_to_u8(
                        FontFamily::Custom,
                        display::font::LOST_FONT_PACK,
                    )
            });
            if (layout_lost
                || rollback.font_family == FontFamily::Custom
                    && self.font_family != FontFamily::Custom)
                && self.view == AppView::Reading
                && ReaderSource::from_book_id(self.book_id).is_sd()
            {
                // The resident SD section was built for Custom and cannot be
                // drawn under Literata without a reload; latch terminal retry
                // so usability guards and the renderer do not trust it. A lost
                // stamp stays, to turn away pages still built in that pack.
                if !layout_lost {
                    self.page_layout = None;
                }
                self.unreadable_book = Some(self.book_id);
                self.reading_overlay = ReadingOverlay::None;
            }
        }
        self
    }

    /// Where a refused open goes back to when `self` is a font pack rescan
    /// folded over `before`. The typeface it took away cannot come back, so
    /// the type settings and the lost layout are the ones in hand.
    #[cfg(feature = "touch-ui")]
    pub fn font_rescan_origin(&self, before: &Self) -> Self {
        let mut origin = *before;
        origin.custom_font_available = self.custom_font_available;
        origin.font_pack_count = self.font_pack_count;
        origin.font_list = self.font_list;
        origin.set_type_settings(self.type_settings());
        origin.page_layout = self.page_layout;
        origin.type_draft = None;
        origin
    }

    /// Restore a refused same-layout chapter step without losing offsets
    /// discovered by storage while the step was outstanding.
    #[cfg(feature = "touch-ui")]
    pub fn restore_after_failed_jump(self, mut rollback: BookOpenRollback) -> Self {
        if self.book_id == rollback.book_id && self.page_layout == rollback.page_layout {
            rollback.sd_chapter_pages = self.sd_chapter_pages;
        }
        // The shared rollback also normalizes the overlay for the current
        // input model, which an emulator can change while storage works.
        self.restore_after_failed_open(rollback)
    }

    /// The origin was reloaded after a jump failed. Unlike a refusal before
    /// storage touched its buffer, this leaves readable page text resident,
    /// not the chapter overview. Reopen the hub if that was the origin.
    #[cfg(feature = "touch-ui")]
    pub fn recover_jump_origin(self, rollback: BookOpenRollback) -> Self {
        let mut restored = self.restore_after_failed_jump(rollback);
        restored.view = AppView::Reading;
        restored
    }

    /// An in-place relayout may have replaced the storage buffer before failing.
    /// Restore the previous settings and place, but retain an unreadable error
    /// frame until the reader explicitly retries from Home or selects a book.
    #[cfg(feature = "touch-ui")]
    pub fn recover_unreadable_relayout(&mut self, ctx: ReducerContext, rollback: BookOpenRollback) {
        if self.input_model != UiInputModel::TouchFirst
            || rollback.view != AppView::Reading
            || self.book_id != rollback.book_id
        {
            return;
        }
        *self = self.restore_after_failed_open(rollback);
        self.page_layout = None;
        self.reading_overlay = ReadingOverlay::None;
        self.unreadable_book = Some(self.book_id);
        self.read_request_pending = false;
        self.touch_relayout_pending = false;
        if self.has_stale_touch_sd_book() {
            self.invalidate_stale_reading_session(ctx);
        }
    }

    /// Authoritative `TouchHub` chapter-navigation and progress capability flags.
    #[cfg(feature = "touch-ui")]
    pub fn touch_reading_hub_caps(&self) -> TouchReadingHubCaps {
        let relayout_pending = self.view == AppView::Reading && self.touch_relayout_pending;
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            let usable = !self.book_unreadable()
                && !self.read_request_pending
                && !self.touch_relayout_pending;
            let has_next = self.builtin_chapter_count == 0
                || self.chapter + 1 < u16::from(self.builtin_chapter_count);
            return TouchReadingHubCaps::new(
                usable && self.chapter > 0,
                usable && has_next,
                true,
                false,
            )
            .with_reading_surface_usable(usable)
            .with_relayout_pending(relayout_pending);
        }
        let surface_usable = !self.book_unreadable()
            && !self.has_mismatched_touch_sd_layout()
            && !self.has_stale_touch_sd_book()
            && self.active_book_epoch.is_some()
            && !self.read_request_pending
            && !self.touch_place_pending
            && !self.touch_relayout_pending
            && self.sd_page_count > 0;
        let usable =
            surface_usable && self.sd_chapter_count > 0 && self.chapter < self.sd_chapter_count;
        TouchReadingHubCaps::new(
            usable && self.chapter > 0,
            usable && self.chapter + 1 < self.sd_chapter_count,
            usable,
            self.touch_place_pending,
        )
        .with_reading_surface_usable(surface_usable)
        .with_relayout_pending(relayout_pending)
    }

    #[cfg(feature = "touch-ui")]
    fn has_mismatched_touch_sd_layout(&self) -> bool {
        self.input_model == UiInputModel::TouchFirst
            && self.view == AppView::Reading
            && ReaderSource::from_book_id(self.book_id).is_sd()
            && self.page_layout.is_some_and(|stamp| {
                stamped_typeface(stamp)
                    != display::font::typeface_to_u8(self.font_family, self.font_pack)
                    || (self.font_family == FontFamily::Custom
                        && self.font_pack >= self.font_packs())
            })
    }

    /// Whether `self` currently permits vertical outer-edge frontlight slides
    /// on a bare `TouchFirst` reading page.
    #[cfg(feature = "touch-ui")]
    pub fn touch_edge_slide_eligible(&self) -> bool {
        self.input_model == UiInputModel::TouchFirst
            && self.frontlight_available
            && self.view == AppView::Reading
            && self.reading_overlay.is_none()
            && !self.read_request_pending
            && !self.book_unreadable()
            && !self.touch_place_pending
            && !self.touch_relayout_pending
            && (!ReaderSource::from_book_id(self.book_id).is_sd()
                || (!self.has_stale_touch_sd_book()
                    && !self.has_mismatched_touch_sd_layout()
                    && self.sd_page_count > 0))
    }

    /// Whether the reader hub is up with its brightness and warmth rows.
    #[cfg(feature = "touch-ui")]
    pub fn touch_hub_light_eligible(&self) -> bool {
        self.input_model == UiInputModel::TouchFirst
            && self.frontlight_available
            && self.view == AppView::Reading
            && self.reading_overlay == ReadingOverlay::TouchHub
    }

    /// Whether `self` still shows the control a light slide on `side` uses:
    /// the hub's rows for a track, and a bare page for an edge strip.
    #[cfg(feature = "touch-ui")]
    pub fn touch_light_slide_eligible(&self, side: touch::EdgeSide) -> bool {
        if side.is_track() {
            self.touch_hub_light_eligible()
        } else {
            self.touch_edge_slide_eligible()
        }
    }

    /// Whether the view has step controls whose repaint can wait for the
    /// taps to stop: the Settings list, or the hub's light rows.
    #[cfg(feature = "touch-ui")]
    pub fn touch_step_repaint_surface(&self) -> bool {
        self.view == AppView::Settings || self.touch_hub_light_eligible()
    }

    /// Direct previous/next chapter step in document order (including
    /// subsections, without wrapping) from `ReadingOverlay::TouchHub`.
    #[cfg(feature = "touch-ui")]
    fn step_touch_hub_chapter(self, ctx: ReducerContext, forward: bool) -> Self {
        if self.input_model != UiInputModel::TouchFirst
            || self.view != AppView::Reading
            || self.reading_overlay != ReadingOverlay::TouchHub
        {
            return self;
        }
        if self.has_stale_touch_sd_book() {
            let mut next = self;
            next.invalidate_stale_reading_session(ctx);
            return next;
        }
        let is_sd = ReaderSource::from_book_id(self.book_id).is_sd();
        if self.book_unreadable()
            || self.read_request_pending
            || self.touch_relayout_pending
            || (is_sd && self.touch_place_pending)
        {
            return self;
        }
        let target = if is_sd {
            if self.sd_page_count == 0
                || self.sd_chapter_count <= 1
                || self.chapter >= self.sd_chapter_count
            {
                None
            } else if forward {
                (self.chapter + 1 < self.sd_chapter_count).then_some(self.chapter + 1)
            } else {
                self.chapter.checked_sub(1)
            }
        } else {
            let total = u16::from(ctx.builtin_chapter_count);
            if total <= 1 || self.chapter >= total {
                None
            } else if forward {
                (self.chapter + 1 < total).then_some(self.chapter + 1)
            } else {
                self.chapter.checked_sub(1)
            }
        };
        let Some(target) = target else {
            return self;
        };
        let mut next = self;
        next.reading_overlay = ReadingOverlay::None;
        next = self.activate_chapter(next, target);
        next.touch_viewport_start = 0;
        next.touch_chapter_jump_seq = self.touch_chapter_jump_seq.wrapping_add(1);
        next
    }

    /// Authoritative Home primary-action capability for `TouchFirst` rendering.
    #[cfg(feature = "touch-ui")]
    pub fn touch_home_continue(&self) -> TouchHomeContinue {
        let sd_book = ReaderSource::from_book_id(self.book_id).is_sd();
        let stale = self.has_stale_touch_sd_book();
        if sd_book && !stale {
            if self.book_unreadable() {
                TouchHomeContinue::RetryBook
            } else {
                TouchHomeContinue::ResumeBook
            }
        } else if self.library_count > 0 {
            TouchHomeContinue::ChooseFromLibrary
        } else if self.book_unreadable() {
            TouchHomeContinue::Unavailable
        } else {
            TouchHomeContinue::OpenGuide
        }
    }

    /// Authoritative return destination for `TouchFirst` subview Back headers.
    #[cfg(feature = "touch-ui")]
    pub fn touch_effective_return_origin(&self) -> ReturnOrigin {
        match self.view {
            AppView::Library => {
                if self.library_return_origin == ReturnOrigin::Reading
                    && !self.has_stale_touch_sd_book()
                {
                    ReturnOrigin::Reading
                } else {
                    ReturnOrigin::Home
                }
            }
            AppView::Settings => {
                if self.settings_return_origin == ReturnOrigin::Reading
                    && !self.has_stale_touch_sd_book()
                {
                    ReturnOrigin::Reading
                } else {
                    ReturnOrigin::Home
                }
            }
            AppView::Chapters => {
                if self.has_stale_touch_sd_book() {
                    ReturnOrigin::Home
                } else {
                    ReturnOrigin::Reading
                }
            }
            AppView::Home | AppView::Reading | AppView::Wireless => ReturnOrigin::Home,
        }
    }

    /// Whether the currently selected SD book under [`UiInputModel::TouchFirst`]
    /// no longer matches [`Self::catalog_epoch`], so its numeric index cannot
    /// be trusted to address the same book.
    #[cfg(feature = "touch-ui")]
    pub fn has_stale_touch_sd_book(&self) -> bool {
        self.input_model == UiInputModel::TouchFirst
            && ReaderSource::from_book_id(self.book_id).is_sd()
            && match self.active_book_epoch {
                Some(epoch) => self.catalog_epoch != 0 && epoch != self.catalog_epoch,
                None => true,
            }
    }

    /// Invalidates a stale [`UiInputModel::TouchFirst`] SD Reading/Chapters session,
    /// clearing its active epoch and return shortcuts and routing out of
    /// Reading/Chapters so the reader picks a fresh book from Library.
    #[cfg(feature = "touch-ui")]
    pub fn invalidate_stale_reading_session(&mut self, ctx: ReducerContext) {
        if self.input_model != UiInputModel::TouchFirst
            || !ReaderSource::from_book_id(self.book_id).is_sd()
        {
            return;
        }
        self.active_book_epoch = None;
        self.library_return_origin = ReturnOrigin::Home;
        self.settings_return_origin = ReturnOrigin::Home;
        self.reading_overlay = ReadingOverlay::None;
        self.type_draft = None;
        self.touch_place_pending = false;
        self.touch_relayout_pending = false;
        self.read_request_pending = false;
        if matches!(self.view, AppView::Reading | AppView::Chapters) {
            self.library_menu = LibraryMenu::None;
            self.library_browse = LibraryBrowse::Idle;
            self.abandoned_folder_selection = None;
            if self.library_count > 0 {
                self.view = AppView::Library;
                self.selection = self
                    .library_return_selection
                    .take()
                    .unwrap_or(0)
                    .min(self.library_count.saturating_sub(1));
                self.reanchor_touch_viewport(ctx);
            } else {
                self.view = AppView::Home;
                self.selection = 0;
                self.touch_viewport_start = 0;
            }
        }
    }

    /// Settles a move through the folder tree whose command never left the
    /// app, as the standstill it is.
    ///
    /// A non-idle `library_browse` holds the list still while it waits, and
    /// the wait is a promise that some command is on its way to end it. A
    /// command the queue refused breaks that promise, and only the caller
    /// that saw the refusal knows. Nothing moved, so nothing changes but the
    /// wait ending and the rail coming back.
    pub fn library_browse_rejected(mut self) -> Self {
        if !self.library_browse.is_idle() {
            self.library_browse = LibraryBrowse::Idle;
            #[cfg(feature = "touch-ui")]
            self.apply_abandoned_folder_landing();
        }
        self
    }

    #[cfg(feature = "touch-ui")]
    fn apply_abandoned_folder_landing(&mut self) {
        if let Some(landed) = self.abandoned_folder_selection.take() {
            if self.input_model == UiInputModel::TouchFirst && self.view == AppView::Library {
                self.selection = landed.min(self.library_count.saturating_sub(1));
                self.library_return_selection = None;
                let visible_rows = touch_library_visible_rows(is_portrait(self.orientation));
                self.touch_viewport_start = aligned_page_start(
                    usize::from(self.selection),
                    usize::from(self.library_count),
                    visible_rows,
                ) as u16;
            }
        }
    }

    /// Settles a picked Library action whose storage command never left the
    /// app, as the failure it is.
    ///
    /// `Busy` waits on an event that only the storage task can send, so a
    /// command the queue refused would leave the screen saying "clearing…"
    /// with nothing on its way to answer — until the battery ran out. The
    /// caller that saw the refusal is the only one who knows, so it says so
    /// here.
    pub fn library_action_rejected(mut self) -> Self {
        if let LibraryMenu::Busy { action, .. } = self.library_menu {
            self.library_menu = LibraryMenu::Done { action, ok: false };
        }
        self
    }

    pub fn library_item_count(self, ctx: ReducerContext) -> u16 {
        self.library_count.max(ctx.builtin_book_count as u16).max(1)
    }

    pub fn chapter_item_count(self, ctx: ReducerContext) -> u16 {
        if ReaderSource::from_book_id(self.book_id).is_sd() {
            self.sd_chapter_count.max(1)
        } else {
            u16::from(ctx.builtin_chapter_count.max(1))
        }
    }

    pub fn sd_chapter_for_page(self, page: u32) -> u16 {
        let mut selected = 0u16;
        for index in 0..self.sd_chapter_count.min(MAX_SD_CHAPTERS as u16) {
            if u32::from(self.sd_chapter_pages[index as usize]) <= page {
                selected = index;
            } else {
                break;
            }
        }
        selected
    }

    pub fn is_chapter_subsection(&self, chapter: u16) -> bool {
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            return false;
        }
        let index = chapter as usize;
        if index >= MAX_SD_CHAPTER_SUBSECTIONS || index >= self.sd_chapter_count as usize {
            return false;
        }
        (self.sd_chapter_subsections[index / 8] & (1 << (index % 8))) != 0
    }

    pub fn chapter_has_subsections(&self, chapter: u16) -> bool {
        if self.is_chapter_subsection(chapter) {
            return false;
        }
        let Some(next) = chapter.checked_add(1) else {
            return false;
        };
        next < self.sd_chapter_count && self.is_chapter_subsection(next)
    }

    pub fn find_parent_chapter(&self, chapter: u16) -> Option<u16> {
        if !self.is_chapter_subsection(chapter) {
            return None;
        }
        let mut cur = chapter;
        while cur > 0 {
            cur -= 1;
            if !self.is_chapter_subsection(cur) {
                return Some(cur);
            }
        }
        None
    }

    pub fn is_chapter_visible(&self, chapter: u16) -> bool {
        if chapter >= self.sd_chapter_count {
            return false;
        }
        if !self.is_chapter_subsection(chapter) {
            return true;
        }
        match self.chapters_expanded {
            Some(parent) => self.find_parent_chapter(chapter) == Some(parent),
            None => false,
        }
    }

    pub fn next_visible_chapter(&self, current: u16, ctx: ReducerContext) -> u16 {
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            return wrap_next(current, self.chapter_item_count(ctx));
        }
        let total = self.sd_chapter_count;
        if total <= 1 {
            return 0;
        }
        let start = if current >= total {
            0
        } else {
            (current + 1) % total
        };
        for step in 0..total {
            let candidate = ((start as u32 + step as u32) % total as u32) as u16;
            if self.is_chapter_visible(candidate) {
                return candidate;
            }
        }
        current
    }

    pub fn prev_visible_chapter(&self, current: u16, ctx: ReducerContext) -> u16 {
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            return wrap_prev(current, self.chapter_item_count(ctx));
        }
        let total = self.sd_chapter_count;
        if total <= 1 {
            return 0;
        }
        let start = if current == 0 || current >= total {
            total - 1
        } else {
            current - 1
        };
        for step in 0..total {
            let candidate = ((start as u32 + total as u32 - (step as u32 % total as u32))
                % total as u32) as u16;
            if self.is_chapter_visible(candidate) {
                return candidate;
            }
        }
        current
    }

    pub fn expanded_children_at(&self, chapter: u16) -> usize {
        if !ReaderSource::from_book_id(self.book_id).is_sd()
            || self.chapters_expanded != Some(chapter)
            || self.is_chapter_subsection(chapter)
        {
            return 0;
        }
        let mut count = 0usize;
        let mut c = usize::from(chapter) + 1;
        while c < usize::from(self.sd_chapter_count) && self.is_chapter_subsection(c as u16) {
            count += 1;
            c += 1;
        }
        count
    }

    fn expanded_toc_branch(&self, ctx: ReducerContext) -> Option<(usize, usize)> {
        let parent = self.chapters_expanded?;
        let children = self.expanded_children_at(parent);
        if children == 0 {
            return None;
        }
        let (_, ordinal) = self.visible_chapters_info(ctx, parent);
        Some((ordinal, children))
    }

    pub fn toggle_chapter_expansion(mut self) -> Self {
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            return self;
        }
        let selection = self.selection;
        if self.is_chapter_subsection(selection) {
            if let Some(parent) = self.find_parent_chapter(selection) {
                self.chapters_expanded = None;
                self.selection = parent;
            }
        } else if self.chapter_has_subsections(selection) {
            if self.chapters_expanded == Some(selection) {
                self.chapters_expanded = None;
            } else {
                self.chapters_expanded = Some(selection);
            }
        }
        self
    }

    fn choose_library_entry(&self, mut next: Self, index: u16) -> Self {
        next.selection = index;
        // The app holds a row count, not a listing, so the card decides what
        // this row is and acts on it. A fresh id per press, never reused, so an
        // answer to a press the reader walked away from cannot settle this one.
        next.library_request_seq = self.library_request_seq.wrapping_add(1);
        next.library_browse = LibraryBrowse::Choosing {
            index,
            request_id: next.library_request_seq,
            browse_epoch: self.library_browse_epoch,
            rescanning: false,
        };
        next
    }

    fn activate_chapter(&self, mut next: Self, chapter: u16) -> Self {
        next.selection = chapter;
        next.chapter = chapter;
        next.page = if ReaderSource::from_book_id(self.book_id).is_sd() {
            u32::from(
                self.sd_chapter_pages
                    .get(chapter as usize)
                    .copied()
                    .unwrap_or(0),
            )
        } else {
            0
        };
        next.view = AppView::Reading;
        next
    }

    fn visible_chapters_info(&self, ctx: ReducerContext, anchor: u16) -> (usize, usize) {
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            let total = usize::from(ctx.builtin_chapter_count);
            if total == 0 {
                return (0, 0);
            }
            return (total, usize::from(anchor).min(total - 1));
        }
        let total = usize::from(self.sd_chapter_count);
        let anchor_idx = usize::from(anchor);
        let mut visible_total = 0usize;
        let mut anchor_visible = 0usize;
        let mut current_parent = None;
        for c in 0..total {
            let ch = c as u16;
            let is_sub = self.is_chapter_subsection(ch);
            if !is_sub {
                current_parent = Some(ch);
            }
            let visible = !is_sub
                || (self.chapters_expanded.is_some() && self.chapters_expanded == current_parent);
            if visible {
                if c <= anchor_idx {
                    anchor_visible = visible_total;
                }
                visible_total += 1;
            }
        }
        (visible_total, anchor_visible)
    }

    fn nth_visible_chapter(&self, ctx: ReducerContext, target_visible: usize) -> Option<u16> {
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            let total = usize::from(ctx.builtin_chapter_count);
            return (target_visible < total).then_some(target_visible as u16);
        }
        let total = usize::from(self.sd_chapter_count);
        let mut current_visible = 0usize;
        let mut current_parent = None;
        for c in 0..total {
            let ch = c as u16;
            let is_sub = self.is_chapter_subsection(ch);
            if !is_sub {
                current_parent = Some(ch);
            }
            let visible = !is_sub
                || (self.chapters_expanded.is_some() && self.chapters_expanded == current_parent);
            if visible {
                if current_visible == target_visible {
                    return Some(ch);
                }
                current_visible += 1;
            }
        }
        None
    }

    #[cfg(feature = "touch-ui")]
    fn reanchor_touch_viewport(&mut self, ctx: ReducerContext) {
        let portrait = is_portrait(self.orientation);
        self.touch_viewport_start = match self.view {
            AppView::Library => aligned_page_start(
                usize::from(self.selection),
                usize::from(self.library_count),
                touch_library_visible_rows(portrait),
            ) as u16,
            AppView::Chapters => {
                let (visible_total, anchor_visible) =
                    self.visible_chapters_info(ctx, self.selection);
                aligned_page_start(
                    anchor_visible,
                    visible_total,
                    touch_toc_visible_rows(portrait),
                ) as u16
            }
            AppView::Settings => {
                let total = touch_settings_row_count(self.frontlight_available, self.clock);
                clamp_page_start(
                    usize::from(self.touch_viewport_start),
                    total,
                    touch_settings_visible_rows(portrait, total),
                ) as u16
            }
            AppView::Home | AppView::Reading | AppView::Wireless => 0,
        };
    }

    #[cfg(feature = "touch-ui")]
    fn reanchor_after_touch_setting(
        &mut self,
        ctx: ReducerContext,
        key: SettingKey,
        prev_orientation: DisplayOrientation,
    ) {
        if self.input_model != UiInputModel::TouchFirst {
            return;
        }
        if self.view == AppView::Settings
            && key == SettingKey::Orientation
            && self.orientation != prev_orientation
        {
            self.touch_viewport_start = touch_settings_page_start_for_key(
                SettingKey::Orientation,
                self.frontlight_available,
                self.clock,
                is_portrait(self.orientation),
            ) as u16;
        } else if is_portrait(self.orientation) != is_portrait(prev_orientation) {
            self.reanchor_touch_viewport(ctx);
        }
    }

    #[cfg(feature = "touch-ui")]
    fn step_touch_list_page(mut self, ctx: ReducerContext, forward: bool) -> Self {
        let portrait = is_portrait(self.orientation);
        match self.view {
            AppView::Library => {
                if !self.library_browse.is_idle()
                    || matches!(
                        self.library_menu,
                        LibraryMenu::Sheet { .. } | LibraryMenu::Details | LibraryMenu::Busy { .. }
                    )
                {
                    return self;
                }
                if matches!(self.library_menu, LibraryMenu::Done { .. }) {
                    self.library_menu = LibraryMenu::None;
                }
                let total = usize::from(self.library_count);
                let rows = touch_library_visible_rows(portrait);
                let cur = usize::from(self.touch_viewport_start);
                let start = if forward {
                    step_page_next(cur, total, rows)
                } else {
                    step_page_prev(cur, total, rows)
                };
                if start == cur {
                    return self;
                }
                self.touch_viewport_start = start as u16;
                if total > 0 {
                    self.selection = (start as u16).min((total - 1) as u16);
                }
                self
            }
            AppView::Chapters => {
                let (visible_total, _) = self.visible_chapters_info(ctx, self.selection);
                let rows = touch_toc_visible_rows(portrait);
                let cur = usize::from(self.touch_viewport_start);
                let start = if forward {
                    step_page_next(cur, visible_total, rows)
                } else {
                    step_page_prev(cur, visible_total, rows)
                };
                self.touch_viewport_start = start as u16;
                self
            }
            AppView::Settings => {
                if self.clock_draft.is_some() || self.auto_warmth_open {
                    return self;
                }
                let total = touch_settings_row_count(self.frontlight_available, self.clock);
                let rows = touch_settings_visible_rows(portrait, total);
                let cur = usize::from(self.touch_viewport_start);
                let start = if forward {
                    step_page_next(cur, total, rows)
                } else {
                    step_page_prev(cur, total, rows)
                };
                self.touch_viewport_start = start as u16;
                self
            }
            AppView::Home | AppView::Reading | AppView::Wireless => self,
        }
    }

    #[cfg(feature = "touch-ui")]
    fn enter_chapters(mut self, ctx: ReducerContext) -> Self {
        if self.has_stale_touch_sd_book() {
            self.invalidate_stale_reading_session(ctx);
            return self;
        }
        self.view = AppView::Chapters;
        self.selection = self.chapter;
        if ReaderSource::from_book_id(self.book_id).is_sd()
            && self.is_chapter_subsection(self.chapter)
        {
            self.chapters_expanded = self.find_parent_chapter(self.chapter);
        } else {
            self.chapters_expanded = None;
        }
        if self.input_model == UiInputModel::TouchFirst {
            self.reanchor_touch_viewport(ctx);
        } else {
            self.touch_viewport_start = 0;
        }
        self
    }

    #[cfg(feature = "touch-ui")]
    fn open_touch_view(self, ctx: ReducerContext, target: AppView) -> Self {
        if self.view == AppView::Reading && self.input_model == UiInputModel::TouchFirst {
            if self.touch_relayout_pending {
                return self;
            }
            if self.reading_overlay == ReadingOverlay::TouchTypeSheet {
                if self.has_stale_touch_sd_book() {
                    let mut invalidated = self;
                    invalidated.invalidate_stale_reading_session(ctx);
                    return invalidated;
                }
                if target != AppView::Settings
                    || self.book_unreadable()
                    || self.read_request_pending
                {
                    return self;
                }
            }
        }
        let mut next = self;
        let from_reading = self.view == AppView::Reading;
        let from_type_sheet = from_reading
            && self.input_model == UiInputModel::TouchFirst
            && self.reading_overlay == ReadingOverlay::TouchTypeSheet;
        next.reading_overlay = ReadingOverlay::None;
        next.library_menu = LibraryMenu::None;
        next.library_browse = LibraryBrowse::Idle;
        next.abandoned_folder_selection = None;
        next.read_request_pending = false;
        match target {
            AppView::Home => {
                if self.view == AppView::Wireless {
                    next.reset_wireless_session();
                }
                next.view = AppView::Home;
                next.selection = 0;
                next.touch_viewport_start = 0;
                next.library_return_origin = ReturnOrigin::Home;
                next.settings_return_origin = ReturnOrigin::Home;
                next
            }
            AppView::Reading => {
                let origin = ReturnOrigin::Home;
                next.library_return_origin = origin;
                next.settings_return_origin = origin;
                let sd_book = ReaderSource::from_book_id(next.book_id).is_sd();
                // A catalog index alone cannot identify the same book after
                // a rescan. Require a fresh Library selection rather than
                // reopening a potentially different book from Home.
                let stale = next.has_stale_touch_sd_book();
                if sd_book && !stale {
                    next.view = AppView::Reading;
                    next.selection = next.chapter;
                    next.touch_viewport_start = 0;
                    next
                } else if next.library_count > 0 {
                    next.view = AppView::Library;
                    next.selection = next.library_return_selection.take().unwrap_or(0);
                    next.reanchor_touch_viewport(ctx);
                    next
                } else {
                    next.view = AppView::Reading;
                    next.book_id = 1;
                    if sd_book {
                        next.chapter = 0;
                        next.page = 0;
                        next.active_book_epoch = None;
                        next.sd_page_count = 0;
                        next.sd_total_pages = 0;
                    }
                    next.selection = next.chapter;
                    next.touch_viewport_start = 0;
                    next
                }
            }
            AppView::Library => {
                let can_return_reading = from_reading
                    && (!ReaderSource::from_book_id(next.book_id).is_sd()
                        || next.active_book_epoch == Some(next.catalog_epoch));
                next.library_return_origin = if can_return_reading {
                    ReturnOrigin::Reading
                } else {
                    ReturnOrigin::Home
                };
                next.view = AppView::Library;
                next.selection = next.library_return_selection.take().unwrap_or(0);
                next.reanchor_touch_viewport(ctx);
                next
            }
            AppView::Chapters => next.enter_chapters(ctx),
            AppView::Settings => {
                let can_return_reading = from_reading
                    && (!ReaderSource::from_book_id(next.book_id).is_sd()
                        || next.active_book_epoch == Some(next.catalog_epoch));
                next.settings_return_origin = if can_return_reading {
                    ReturnOrigin::Reading
                } else {
                    ReturnOrigin::Home
                };
                next.view = AppView::Settings;
                next.selection = 0;
                next.touch_viewport_start = if from_type_sheet {
                    touch_settings_page_start_for_key(
                        SettingKey::RefreshPolicy,
                        next.frontlight_available,
                        next.clock,
                        is_portrait(next.orientation),
                    ) as u16
                } else {
                    0
                };
                next
            }
            AppView::Wireless => {
                next.view = AppView::Wireless;
                next.selection = 0;
                next.touch_viewport_start = 0;
                next.reset_wireless_session();
                next
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    fn can_adjust_touch_setting(&self, key: SettingKey) -> bool {
        let frontlight_allowed = !matches!(
            key,
            SettingKey::FrontlightBrightness | SettingKey::FrontlightWarmth
        ) || self.frontlight_available;
        if self.view == AppView::Settings {
            return frontlight_allowed
                && (self.input_model != UiInputModel::TouchFirst
                    || !matches!(key, SettingKey::FrontButtons | SettingKey::Margins));
        }
        if self.view == AppView::Reading && self.reading_overlay == ReadingOverlay::TouchTypeSheet {
            let sd_ok = !ReaderSource::from_book_id(self.book_id).is_sd()
                || (!self.has_stale_touch_sd_book()
                    && !self.has_mismatched_touch_sd_layout()
                    && self.active_book_epoch.is_some()
                    && !self.touch_place_pending
                    && self.sd_page_count > 0);
            return self.input_model == UiInputModel::TouchFirst
                && !self.book_unreadable()
                && !self.read_request_pending
                && !self.touch_relayout_pending
                && sd_ok
                && matches!(
                    key,
                    SettingKey::FontFamily
                        | SettingKey::FontSize
                        | SettingKey::FontWeight
                        | SettingKey::LineSpacing
                        | SettingKey::Alignment
                        | SettingKey::Margins
                );
        }
        false
    }

    /// Map a visible Contents row to its absolute chapter identity.
    #[cfg(feature = "touch-ui")]
    pub fn resolve_visible_chapter_row(&self, ctx: ReducerContext, row: u8) -> Option<u16> {
        let touch_first = self.input_model == UiInputModel::TouchFirst;
        let portrait = is_portrait(self.orientation);
        let visible_rows = if touch_first {
            touch_toc_visible_rows(portrait)
        } else {
            toc_visible_rows(portrait)
        };
        if usize::from(row) >= visible_rows {
            return None;
        }
        if !ReaderSource::from_book_id(self.book_id).is_sd() {
            let total = usize::from(ctx.builtin_chapter_count);
            if total == 0 || (!touch_first && usize::from(self.selection) >= total) {
                return None;
            }
            let start = if touch_first {
                clamp_page_start(usize::from(self.touch_viewport_start), total, visible_rows)
            } else {
                aligned_page_start(usize::from(self.selection), total, visible_rows)
            };
            let target = start + usize::from(row);
            return (target < total).then_some(target as u16);
        }
        let total = usize::from(self.sd_chapter_count);
        if total == 0 || (!touch_first && usize::from(self.selection) >= total) {
            return None;
        }
        let anchor = self.selection.min(self.sd_chapter_count.saturating_sub(1));
        let (visible_total, selected_visible) = self.visible_chapters_info(ctx, anchor);
        if visible_total == 0 {
            return None;
        }
        let (start_visible, rows_on_page) = if touch_first {
            (
                clamp_page_start(
                    usize::from(self.touch_viewport_start),
                    visible_total,
                    visible_rows,
                ),
                visible_rows,
            )
        } else {
            bezel_toc_viewport(
                selected_visible,
                visible_total,
                visible_rows,
                self.expanded_toc_branch(ctx),
            )
        };
        if usize::from(row) >= rows_on_page {
            return None;
        }
        let target_visible = start_visible + usize::from(row);
        if target_visible >= visible_total {
            return None;
        }
        self.nth_visible_chapter(ctx, target_visible)
    }

    /// Default cursor row when opening the Library per-book actions sheet.
    /// `BezelKeys` lands on `Book details` so a first Confirm inspects
    /// metadata; `TouchFirst` keeps row 0 (`Clear cache`) and its sheet order.
    const fn default_library_sheet_row(self) -> u8 {
        #[cfg(feature = "touch-ui")]
        if matches!(self.input_model, UiInputModel::TouchFirst) {
            return 0;
        }
        BEZEL_LIBRARY_SHEET_DEFAULT_ROW
    }

    fn confirm_library_sheet_action(&self, mut next: Self, row: u8) -> Self {
        if next.selection >= next.library_count {
            return next;
        }
        // A sheet with no actions has nothing to pick, and
        // the modulo and the index would both abort on the
        // way to finding that out. Not reachable while
        // LIBRARY_ACTIONS is a fixed non-empty const, but
        // this is a release build that aborts on panic.
        let Some(&action) = LIBRARY_ACTIONS.get(row as usize % LIBRARY_ACTIONS.len().max(1)) else {
            return next;
        };
        if action == LibraryAction::Details {
            next.library_menu = LibraryMenu::Details;
            return next;
        }
        // A fresh id per storage pick, never reused, so an
        // answer to an abandoned clear cannot settle this one.
        next.library_request_seq = self.library_request_seq.wrapping_add(1);
        next.library_menu = LibraryMenu::Busy {
            action,
            index: next.selection,
            request_id: next.library_request_seq,
        };
        next
    }

    #[cfg(feature = "touch-ui")]
    fn apply_touch_action(self, ctx: ReducerContext, action: touch::UiAction) -> Self {
        // The Set clock screen owns Settings while it is up. Only its own
        // controls and the ways out act, whatever a stale frame or a swipe
        // sends.
        if self.view == AppView::Settings
            && self.clock_draft.is_some()
            && !matches!(
                action,
                touch::UiAction::StepClock { .. }
                    | touch::UiAction::SetClock
                    | touch::UiAction::SetClockFormat(_)
                    | touch::UiAction::Back
                    | touch::UiAction::Home
                    | touch::UiAction::LegacyButton(Button::Back)
            )
        {
            return self;
        }
        // The Auto warmth screen owns Settings in the same way.
        if self.view == AppView::Settings
            && self.auto_warmth_open
            && !matches!(
                action,
                touch::UiAction::SetAutoWarmth(_)
                    | touch::UiAction::StepAutoWarmth { .. }
                    | touch::UiAction::Back
                    | touch::UiAction::Home
                    | touch::UiAction::LegacyButton(Button::Back)
            )
        {
            return self;
        }
        match action {
            touch::UiAction::LegacyButton(button) => {
                if button == Button::Power {
                    return self;
                }
                if self.input_model == UiInputModel::TouchFirst
                    && self.view == AppView::Home
                    && button == Button::Confirm
                {
                    return self.open_touch_view(ctx, AppView::Reading);
                }
                if self.input_model == UiInputModel::TouchFirst
                    && matches!(
                        self.view,
                        AppView::Library | AppView::Chapters | AppView::Settings
                    )
                {
                    if button == Button::Back {
                        return self.apply_touch_back(ctx);
                    }
                    if !matches!(self.library_menu, LibraryMenu::Sheet { .. })
                        && matches!(button, Button::Previous | Button::Next)
                    {
                        return self.step_touch_list_page(ctx, button == Button::Next);
                    }
                }
                self.apply_sample(ctx, Some(button), Some(button), self.battery_percent)
            }
            touch::UiAction::ListRow {
                view,
                row,
                toggle_expand,
            } => self.apply_list_row_tap(ctx, view, row, toggle_expand),
            touch::UiAction::OpenLibraryActionsSheet => {
                let mut next = self;
                if self.view != AppView::Library
                    || !matches!(
                        self.library_menu,
                        LibraryMenu::None | LibraryMenu::Done { .. }
                    )
                    || !self.library_browse.is_idle()
                    || self.library_count == 0
                {
                    return next;
                }
                next.library_menu = LibraryMenu::None;
                if self.selection < self.library_books {
                    next.library_menu = LibraryMenu::Sheet {
                        row: self.default_library_sheet_row(),
                    };
                }
                next
            }
            touch::UiAction::LibrarySheetAction { row } => {
                let mut next = self;
                if self.view == AppView::Library
                    && matches!(self.library_menu, LibraryMenu::Sheet { .. })
                    && usize::from(row) < LIBRARY_ACTIONS.len()
                {
                    next.library_menu = LibraryMenu::Sheet { row };
                    return self.confirm_library_sheet_action(next, row);
                }
                next
            }
            touch::UiAction::DismissLibraryModal => {
                let mut next = self;
                if self.view == AppView::Library
                    && matches!(
                        self.library_menu,
                        LibraryMenu::Sheet { .. } | LibraryMenu::Details
                    )
                {
                    next.library_menu = LibraryMenu::None;
                }
                next
            }
            touch::UiAction::Back => {
                if self.input_model == UiInputModel::BezelKeys {
                    self.apply_sample(
                        ctx,
                        Some(Button::Back),
                        Some(Button::Back),
                        self.battery_percent,
                    )
                } else {
                    self.apply_touch_back(ctx)
                }
            }
            touch::UiAction::Home => {
                let mut next = self;
                if next.view == AppView::Reading
                    && (next.reading_overlay.is_touch_type_sheet() || next.touch_relayout_pending)
                {
                    if next.reading_overlay.is_touch_type_sheet() {
                        next.reading_overlay = ReadingOverlay::None;
                    }
                    return next;
                }
                if next.view == AppView::Wireless && next.sync_status == SyncStatus::ForgetPending {
                    next.sync_status = SyncStatus::Idle;
                    return next;
                }
                if next.view == AppView::Wireless
                    && matches!(next.sync_status, SyncStatus::InstallingFirmware(_))
                {
                    return next;
                }
                if next.view == AppView::Wireless {
                    next.reset_wireless_session();
                }
                next.view = AppView::Home;
                next.selection = 0;
                next.touch_viewport_start = 0;
                next.reading_overlay = ReadingOverlay::None;
                next.library_menu = LibraryMenu::None;
                next.library_browse = LibraryBrowse::Idle;
                next.library_return_origin = ReturnOrigin::Home;
                next.settings_return_origin = ReturnOrigin::Home;
                next.read_request_pending = false;
                next
            }
            touch::UiAction::PagePrev => {
                if self.view == AppView::Reading {
                    if self.has_stale_touch_sd_book() {
                        let mut next = self;
                        next.invalidate_stale_reading_session(ctx);
                        return next;
                    }
                    let overlay_ok = match self.input_model {
                        UiInputModel::TouchFirst => {
                            (self.reading_overlay.is_none() || self.reading_overlay.is_touch_hub())
                                && !self.book_unreadable()
                                && !self.read_request_pending
                                && !self.touch_relayout_pending
                        }
                        UiInputModel::BezelKeys => self.reading_overlay.is_none(),
                    };
                    if overlay_ok {
                        let mut next = self;
                        next.reading_overlay = ReadingOverlay::None;
                        next = next.turn_backward(ctx);
                        if next.page != self.page {
                            next.touch_place_pending = false;
                        }
                        next
                    } else {
                        self
                    }
                } else {
                    self
                }
            }
            touch::UiAction::PageNext => {
                if self.view == AppView::Reading {
                    if self.has_stale_touch_sd_book() {
                        let mut next = self;
                        next.invalidate_stale_reading_session(ctx);
                        return next;
                    }
                    let overlay_ok = match self.input_model {
                        UiInputModel::TouchFirst => {
                            (self.reading_overlay.is_none() || self.reading_overlay.is_touch_hub())
                                && !self.book_unreadable()
                                && !self.read_request_pending
                                && !self.touch_relayout_pending
                        }
                        UiInputModel::BezelKeys => self.reading_overlay.is_none(),
                    };
                    if overlay_ok {
                        let mut next = self;
                        next.reading_overlay = ReadingOverlay::None;
                        next = next.turn_forward(ctx);
                        if next.page != self.page {
                            next.touch_place_pending = false;
                        }
                        next
                    } else {
                        self
                    }
                } else {
                    self
                }
            }
            touch::UiAction::ChapterPrev => self.step_touch_hub_chapter(ctx, false),
            touch::UiAction::ChapterNext => self.step_touch_hub_chapter(ctx, true),
            touch::UiAction::ListPagePrev => self.step_touch_list_page(ctx, false),
            touch::UiAction::ListPageNext => self.step_touch_list_page(ctx, true),
            touch::UiAction::OpenView(target) => self.open_touch_view(ctx, target),
            touch::UiAction::OpenReadingOverlay(overlay) => {
                if self.has_stale_touch_sd_book() {
                    let mut next = self;
                    next.invalidate_stale_reading_session(ctx);
                    return next;
                }
                let mut next = self;
                if self.view == AppView::Reading {
                    let allowed = match self.input_model {
                        UiInputModel::TouchFirst => match overlay {
                            ReadingOverlay::TouchHub => {
                                !self.book_unreadable()
                                    && !self.read_request_pending
                                    && !self.touch_relayout_pending
                            }
                            ReadingOverlay::TouchTypeSheet => {
                                self.reading_overlay == ReadingOverlay::TouchHub
                                    && self.touch_reading_hub_caps().reading_surface_usable()
                            }
                            ReadingOverlay::None | ReadingOverlay::BezelSheet => false,
                        },
                        UiInputModel::BezelKeys => {
                            overlay == ReadingOverlay::BezelSheet && is_portrait(self.orientation)
                        }
                    };
                    if allowed {
                        next.reading_overlay = overlay;
                    }
                }
                next
            }
            touch::UiAction::DismissReadingOverlay => {
                let mut next = self;
                if self.view == AppView::Reading {
                    next.reading_overlay = ReadingOverlay::None;
                }
                next
            }
            touch::UiAction::ActivateSetting(key) => {
                let mut next = self;
                if next.view == AppView::Reading && next.has_stale_touch_sd_book() {
                    next.invalidate_stale_reading_session(ctx);
                    return next;
                }
                if next.can_adjust_touch_setting(key) {
                    let prev_orientation = next.orientation;
                    next = if next.drafts_type_settings() {
                        next.draft_type_setting(|state| apply_setting_key(state, key))
                    } else {
                        apply_setting_key(next, key)
                    };
                    next.reanchor_after_touch_setting(ctx, key, prev_orientation);
                }
                next
            }
            touch::UiAction::SetSetting { key, value } => {
                let mut next = self;
                if next.view == AppView::Reading && next.has_stale_touch_sd_book() {
                    next.invalidate_stale_reading_session(ctx);
                    return next;
                }
                if next.can_adjust_touch_setting(key) {
                    let prev_orientation = next.orientation;
                    next = if next.drafts_type_settings() {
                        next.draft_type_setting(|state| apply_setting_value(state, key, value))
                    } else {
                        apply_setting_value(next, key, value)
                    };
                    next.reanchor_after_touch_setting(ctx, key, prev_orientation);
                }
                next
            }
            touch::UiAction::ToggleFrontlight => self.apply_frontlight_toggle(),
            touch::UiAction::SetFrontlight { brightness, warmth } => {
                self.set_frontlight(brightness, warmth)
            }
            touch::UiAction::StepFrontlight { warmth, up } => {
                let key = if warmth {
                    SettingKey::FrontlightWarmth
                } else {
                    SettingKey::FrontlightBrightness
                };
                let on_hub = self.touch_hub_light_eligible();
                if !self.frontlight_available || !(on_hub || self.can_adjust_touch_setting(key)) {
                    return self;
                }
                let (current, steps): (u8, &[u8]) = if warmth {
                    (self.frontlight_warmth, &FRONTLIGHT_WARMTHS)
                } else {
                    (self.frontlight_brightness, &FRONTLIGHT_LEVELS)
                };
                // The hub steps along its track, finer than the Settings rows.
                let target = if on_hub {
                    light_track_neighbor(current, up)
                } else if up {
                    steps.iter().copied().find(|&step| step > current)
                } else {
                    steps.iter().copied().rfind(|&step| step < current)
                };
                match target {
                    Some(value) if warmth => self.set_frontlight_warmth(value),
                    Some(value) => self.set_frontlight_brightness(value),
                    None => self,
                }
            }
            touch::UiAction::OpenClock => {
                let mut next = self;
                if self.input_model == UiInputModel::TouchFirst
                    && self.view == AppView::Settings
                    && self.clock.available()
                {
                    next.clock_draft =
                        Some(self.clock.minute_of_day().unwrap_or(CLOCK_DRAFT_START));
                }
                next
            }
            touch::UiAction::StepClock { field, up } => {
                let mut next = self;
                // AM and PM exist only on a 12-hour clock. A 24-hour screen
                // offers no such step, so one from a stale frame does nothing.
                let offered =
                    field != ClockField::Meridiem || self.clock_format == ClockFormat::TwelveHour;
                if self.view == AppView::Settings && offered {
                    if let Some(draft) = self.clock_draft {
                        next.clock_draft =
                            Some(step_clock_minutes(draft, field, up, self.clock_format));
                    }
                }
                next
            }
            touch::UiAction::SetClockFormat(format) => {
                let mut next = self;
                // The format is a setting, so it holds at once and is saved
                // with the others. The time being composed stays as it is.
                if self.view == AppView::Settings && self.clock_draft.is_some() {
                    next.clock_format = format;
                }
                next
            }
            touch::UiAction::SetClock => {
                let mut next = self;
                if self.view == AppView::Settings && self.clock.available() {
                    if let Some(draft) = self.clock_draft {
                        // The firmware sees the draft close on this action
                        // and writes the time to the board's clock.
                        next = next.with_clock(WallClock::at(draft));
                        next.clock_draft = None;
                    }
                }
                next
            }
            touch::UiAction::OpenAutoWarmth => {
                let mut next = self;
                if self.input_model == UiInputModel::TouchFirst
                    && self.view == AppView::Settings
                    && self.frontlight_available
                    && self.clock.available()
                {
                    next.auto_warmth_open = true;
                }
                next
            }
            touch::UiAction::SetAutoWarmth(on) => {
                if self.view != AppView::Settings || !self.auto_warmth_open {
                    return self;
                }
                self.set_auto_warmth(self.auto_warmth.with_on(on))
            }
            touch::UiAction::StepAutoWarmth { field, up } => {
                if self.view != AppView::Settings || !self.auto_warmth_open {
                    return self;
                }
                match self.auto_warmth.stepped(field, up) {
                    Some(settings) => self.set_auto_warmth(settings),
                    None => self,
                }
            }
            touch::UiAction::StartPortal => self.start_or_retry_sync(),
            touch::UiAction::StartHotspot => self.start_hotspot(),
            touch::UiAction::InstallFirmware => self.install_firmware(),
            touch::UiAction::ForgetWifi => {
                let mut next = self;
                if next.view == AppView::Wireless {
                    match next.sync_status {
                        SyncStatus::Idle => next.sync_status = SyncStatus::ForgetPending,
                        SyncStatus::ForgetPending => {
                            next.wifi_ssid = [0; 32];
                            next.wifi_ssid_len = 0;
                            next.sync_status = SyncStatus::NotConfigured;
                        }
                        _ => {}
                    }
                }
                next
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    fn apply_list_row_tap(
        self,
        ctx: ReducerContext,
        view: AppView,
        row: u8,
        toggle_expand: bool,
    ) -> Self {
        let mut next = self;
        let touch_first = self.input_model == UiInputModel::TouchFirst;
        let portrait = is_portrait(self.orientation);

        if self.view != view {
            return next;
        }

        match view {
            AppView::Chapters => {
                if touch_first && self.has_stale_touch_sd_book() {
                    next.invalidate_stale_reading_session(ctx);
                    return next;
                }
                if matches!(self.library_menu, LibraryMenu::Done { .. }) {
                    next.library_menu = LibraryMenu::None;
                }
                let Some(target) = self.resolve_visible_chapter_row(ctx, row) else {
                    return next;
                };
                if toggle_expand && self.chapter_has_subsections(target) {
                    next.selection = target;
                    next = next.toggle_chapter_expansion();
                    if touch_first {
                        next.reanchor_touch_viewport(ctx);
                    }
                } else {
                    next = self.activate_chapter(next, target);
                    next.reading_overlay = ReadingOverlay::None;
                    next.touch_viewport_start = 0;
                }
            }
            AppView::Library => {
                match self.library_menu {
                    LibraryMenu::Details => {
                        if !touch_first {
                            next.library_menu = LibraryMenu::None;
                        }
                        return next;
                    }
                    LibraryMenu::Done { .. } => {
                        next.library_menu = LibraryMenu::None;
                    }
                    LibraryMenu::Busy { .. } => {
                        return next;
                    }
                    LibraryMenu::Sheet { .. } => {
                        if touch_first {
                            return next;
                        }
                        if toggle_expand {
                            if usize::from(row) < LIBRARY_ACTIONS.len() {
                                next.library_menu = LibraryMenu::Sheet { row };
                                return self.confirm_library_sheet_action(next, row);
                            }
                            return next;
                        }
                        next.library_menu = LibraryMenu::None;
                        return next;
                    }
                    LibraryMenu::None => {}
                }
                if !self.library_browse.is_idle() || self.library_count == 0 {
                    return next;
                }
                let total = usize::from(self.library_count);
                let visible_rows = if touch_first {
                    touch_library_visible_rows(portrait)
                } else {
                    library_visible_rows(portrait)
                };
                if usize::from(row) >= visible_rows {
                    return next;
                }
                let start = if touch_first {
                    clamp_page_start(usize::from(self.touch_viewport_start), total, visible_rows)
                } else {
                    let selected = usize::from(self.selection).min(total - 1);
                    aligned_page_start(selected, total, visible_rows)
                };
                let target = start + usize::from(row);
                if target < total {
                    if toggle_expand && (target as u16) < self.library_books {
                        next.selection = target as u16;
                        next.library_menu = LibraryMenu::Sheet {
                            row: self.default_library_sheet_row(),
                        };
                    } else {
                        next = self.choose_library_entry(next, target as u16);
                    }
                }
            }
            AppView::Settings => {
                if matches!(self.library_menu, LibraryMenu::Done { .. }) {
                    next.library_menu = LibraryMenu::None;
                }
                let total = usize::from(settings_item_count_for_model(
                    self.frontlight_available,
                    touch_first,
                ));
                let visible_rows = if touch_first {
                    touch_settings_visible_rows(
                        portrait,
                        touch_settings_row_count(self.frontlight_available, self.clock),
                    )
                } else {
                    settings_visible_rows(portrait, self.frontlight_available)
                };
                if total == 0 || usize::from(row) >= visible_rows {
                    return next;
                }
                let start = if touch_first {
                    clamp_page_start(usize::from(self.touch_viewport_start), total, visible_rows)
                } else {
                    let selected = usize::from(self.selection).min(total - 1);
                    list_scroll_start(selected, total, visible_rows)
                };
                let target = start + usize::from(row);
                if target < total {
                    if touch_first {
                        if let Some(key) = setting_key_for_row(
                            settings_row_index(target, true),
                            self.frontlight_available,
                        ) {
                            return next
                                .apply_touch_action(ctx, touch::UiAction::ActivateSetting(key));
                        }
                    } else {
                        next.selection = target as u16;
                        next = apply_setting(next);
                    }
                }
            }
            AppView::Home | AppView::Reading | AppView::Wireless => {}
        }
        next
    }
}

/// Whether a `TouchFirst` input transition requires a panel refresh when a
/// settled, non-overflowed frame is already displayed.
#[cfg(feature = "touch-ui")]
pub fn touch_first_input_owes_render(
    previous: &ReaderState,
    next: &ReaderState,
    dispatched_any_command: bool,
    frame_usable: bool,
) -> bool {
    if !frame_usable {
        return true;
    }
    if previous.input_model != UiInputModel::TouchFirst
        || next.input_model != UiInputModel::TouchFirst
    {
        return true;
    }
    if dispatched_any_command {
        return true;
    }
    let mut prev_req = previous.render_request(RenderKind::Page);
    let mut next_req = next.render_request(RenderKind::Page);
    prev_req.last_button = None;
    next_req.last_button = None;
    prev_req.battery_percent = 0;
    next_req.battery_percent = 0;
    prev_req != next_req
}

/// The next multiple of [`LIGHT_BUTTON_STEP`] above or below `current`, or
/// `None` at the end of the track.
#[cfg(feature = "touch-ui")]
pub const fn light_track_neighbor(current: u8, up: bool) -> Option<u8> {
    let current = if current > 100 { 100 } else { current };
    if up {
        if current >= 100 {
            return None;
        }
        let next = (current / LIGHT_BUTTON_STEP + 1) * LIGHT_BUTTON_STEP;
        Some(if next > 100 { 100 } else { next })
    } else if current == 0 {
        None
    } else {
        Some(((current - 1) / LIGHT_BUTTON_STEP) * LIGHT_BUTTON_STEP)
    }
}

/// How long a Settings step control stays quiet after a tap before its
/// value repaints. Long enough that unhurried taps fall inside one window,
/// since a tap that lands during the refresh is dropped.
#[cfg(feature = "touch-ui")]
pub const TOUCH_STEP_REPAINT_QUIET_MS: u32 = 750;

/// How long that repaint waits again when its window ends with a finger on
/// the glass. Starting a refresh then would drop the tap in progress.
#[cfg(feature = "touch-ui")]
pub const TOUCH_STEP_REPAINT_CONTACT_RETRY_MS: u32 = 200;

/// Whether an input was a step whose repaint can wait for the taps to stop:
/// a light row in Settings or the reader hub, a digit on the Set clock
/// screen, or an hour or level on the Auto warmth screen. The steps are relative, so each tap counts before the frame shows
/// the last one. If the step changed anything else, the repaint does not wait.
#[cfg(feature = "touch-ui")]
pub fn touch_step_defers_repaint(
    event: InputEvent,
    previous: &ReaderState,
    next: &ReaderState,
) -> bool {
    let InputEvent::Touch { action, .. } = event else {
        return false;
    };
    if next.input_model != UiInputModel::TouchFirst || !next.touch_step_repaint_surface() {
        return false;
    }
    let stepped = match action {
        touch::UiAction::StepFrontlight { .. }
            if next.frontlight_available
                && (previous.frontlight_brightness != next.frontlight_brightness
                    || previous.frontlight_warmth != next.frontlight_warmth) =>
        {
            previous.set_frontlight(next.frontlight_brightness, next.frontlight_warmth)
        }
        touch::UiAction::StepClock { .. }
            if previous.clock_draft.is_some()
                && next.clock_draft.is_some()
                && previous.clock_draft != next.clock_draft =>
        {
            let mut stepped = *previous;
            stepped.clock_draft = next.clock_draft;
            stepped
        }
        touch::UiAction::StepAutoWarmth { .. } if previous.auto_warmth != next.auto_warmth => {
            previous.set_auto_warmth(next.auto_warmth)
        }
        _ => return false,
    };
    stepped.render_request(RenderKind::Page) == next.render_request(RenderKind::Page)
}

/// The time an input set the board's clock to, in minutes past midnight: the
/// Set clock screen's Set, taken with a draft open. The reducer has no clock
/// to write, so whoever applied the input writes this to the board's.
#[cfg(feature = "touch-ui")]
pub fn touch_clock_set(
    event: InputEvent,
    previous: &ReaderState,
    next: &ReaderState,
) -> Option<u16> {
    let InputEvent::Touch {
        action: touch::UiAction::SetClock,
        ..
    } = event
    else {
        return None;
    };
    match (previous.clock_draft, next.clock_draft) {
        (Some(draft), None) if next.clock.minute_of_day() == Some(draft) => Some(draft),
        _ => None,
    }
}

/// Whether drawing `next` over `shown` is a page turn: one reading page of a
/// book replacing another with nothing over either, held the same way up.
/// The tap zones are the same on both, so the display keeps them live
/// through the refresh and a tap during it turns another page.
#[cfg(feature = "touch-ui")]
pub fn render_is_touch_page_turn(shown: &RenderRequest, next: &RenderRequest) -> bool {
    let bare_page = |request: &RenderRequest| {
        request.input_model == UiInputModel::TouchFirst
            && request.view == AppView::Reading
            && request.reading_overlay.is_none()
    };
    bare_page(shown)
        && bare_page(next)
        && shown.book_id == next.book_id
        && shown.orientation == next.orientation
}

/// Whether drawing `next` over `shown` repaints the reader hub with nothing
/// changed but the light. The hub's targets stay where they are, so the
/// display keeps them live and a finger on a light track keeps its drag.
#[cfg(feature = "touch-ui")]
pub fn render_is_hub_light_repaint(shown: &RenderRequest, next: &RenderRequest) -> bool {
    // The time, the battery, the send stamp and the build progress the
    // display fills in move no target either.
    let mut relit = *shown;
    relit.footer_percent = next.footer_percent;
    relit.kind = next.kind;
    relit.last_button = next.last_button;
    relit.frontlight_brightness = next.frontlight_brightness;
    relit.frontlight_warmth = next.frontlight_warmth;
    relit.settings_screen = next.settings_screen;
    relit.clock = next.clock;
    relit.battery_percent = next.battery_percent;
    relit.requested_at_ms = next.requested_at_ms;
    next.input_model == UiInputModel::TouchFirst
        && next.view == AppView::Reading
        && next.reading_overlay.is_touch_hub()
        && next.frontlight_available
        && relit == *next
}

#[cfg(feature = "touch-ui")]
fn settings_only_persisted_change(previous: &ReaderState, next: &ReaderState) -> bool {
    previous.book_id == next.book_id
        && previous.chapter == next.chapter
        && previous.page == next.page
        && previous.persisted() != next.persisted()
}

#[cfg(feature = "touch-ui")]
fn touch_settings_persist_when_unreadable(
    previous: &ReaderState,
    next: &ReaderState,
    dispatched: Option<&StorageCommand>,
) -> bool {
    dispatched.is_none()
        && next.view == AppView::Settings
        && next.input_model == UiInputModel::TouchFirst
        && ReaderSource::from_book_id(next.book_id).is_sd()
        && active_book_fence(next).is_some()
        && settings_only_persisted_change(previous, next)
}

#[cfg(not(feature = "touch-ui"))]
const fn touch_settings_persist_when_unreadable(
    _previous: &ReaderState,
    _next: &ReaderState,
    _dispatched: Option<&StorageCommand>,
) -> bool {
    false
}

/// Whether a Loaded event is a readable recovery rather than a new place.
/// This also fences unsolicited recovery replies from transition dispatch.
pub const fn jump_recovery_reply(event: &LibraryEvent) -> bool {
    #[cfg(feature = "touch-ui")]
    {
        matches!(
            event,
            LibraryEvent::Loaded {
                jump_landing: JumpLanding::OriginRestored | JumpLanding::Fallback,
                ..
            }
        )
    }
    #[cfg(not(feature = "touch-ui"))]
    {
        let _ = event;
        false
    }
}

/// A matched chapter-jump reply owns the actual landing, not the app's
/// optimistic page. Compare it with the settled origin even when the reply
/// exactly matches the optimistic state. A provisional or refused landing
/// must not replace the old durable place.
#[cfg(feature = "touch-ui")]
pub fn jump_landing_progress_owed(
    origin: Option<(u32, u16, u32)>,
    state: &ReaderState,
    event: &LibraryEvent,
) -> bool {
    let LibraryEvent::Loaded {
        book_id,
        position: Some(page),
        place_pending: false,
        jump_landing: JumpLanding::Chosen,
        ..
    } = *event
    else {
        return false;
    };
    state.view == AppView::Reading
        && state.book_id == book_id
        && state.page == page
        && !state.book_unreadable()
        && !state.has_stale_touch_sd_book()
        && origin.is_some_and(|(origin_book, chapter, origin_page)| {
            origin_book == book_id && (chapter, origin_page) != (state.chapter, state.page)
        })
}

/// Whether a state transition requires persisting a progress record to storage.
///
/// Returns `false` for open commands, chapter jumps, book switches, rollbacks,
/// or unreadable books. Otherwise returns `true` if persisted state changed.
pub fn progress_owed(
    previous: &ReaderState,
    next: &ReaderState,
    dispatched: Option<&StorageCommand>,
) -> bool {
    #[cfg(feature = "touch-ui")]
    if has_stale_touch_sd_book(next) {
        return dispatched.is_none()
            && next.view == AppView::Settings
            && settings_only_persisted_change(previous, next);
    }
    match dispatched {
        Some(StorageCommand::OpenBook { .. } | StorageCommand::JumpChapter { .. }) => false,
        None if previous.book_id != next.book_id => false,
        _ => {
            previous.persisted() != next.persisted()
                && (!next.book_unreadable()
                    || touch_settings_persist_when_unreadable(previous, next, dispatched))
        }
    }
}

/// Whether an orientation stands the panel's long axis upright. The two
/// portrait variants share one page geometry, so layout keys read off this
/// rather than off the exact variant.
pub const fn is_portrait(orientation: DisplayOrientation) -> bool {
    matches!(
        orientation,
        DisplayOrientation::PortraitButtonsLeft | DisplayOrientation::PortraitButtonsRight
    )
}

pub fn display_orientation_from_u8(value: u8) -> Option<DisplayOrientation> {
    match value {
        0 => Some(DisplayOrientation::LandscapeButtonsBottom),
        1 => Some(DisplayOrientation::LandscapeButtonsTop),
        2 => Some(DisplayOrientation::PortraitButtonsLeft),
        3 => Some(DisplayOrientation::PortraitButtonsRight),
        _ => None,
    }
}

pub fn refresh_policy_from_u8(value: u8) -> Option<RefreshPolicy> {
    match value {
        0 => Some(RefreshPolicy::FastOnly),
        1 => Some(RefreshPolicy::FullOnWake),
        2 => Some(RefreshPolicy::FullEveryTen),
        _ => None,
    }
}

fn wrap_next(value: u16, len: u16) -> u16 {
    // The chapter list opens on the chapter a restored record named, which
    // can sit at the top of the range.
    if value.saturating_add(1) >= len {
        0
    } else {
        value + 1
    }
}

fn wrap_prev(value: u16, len: u16) -> u16 {
    if value == 0 {
        len - 1
    } else {
        value - 1
    }
}

fn home_action_for_button(button: Button) -> HomeAction {
    match button {
        // Home direct-maps the left-edge key column (top to bottom:
        // Back, Confirm, Previous, Next). Back zooms out of the book
        // onto the shelf; Confirm affirms continuing to read.
        Button::Back => HomeAction::Files,
        Button::Confirm => HomeAction::Read,
        Button::Previous | Button::PagePrevious => HomeAction::Wireless,
        Button::Next | Button::PageNext | Button::Power => HomeAction::Settings,
    }
}

fn apply_home_action(mut state: ReaderState, action: HomeAction) -> ReaderState {
    state.selection = 0;
    state.read_request_pending = false;
    state.page_return = false;
    match action {
        HomeAction::Read => {
            if ReaderSource::from_book_id(state.book_id).is_sd() {
                state.view = AppView::Reading;
                state.selection = state.chapter;
            } else if state.library_count > 0 {
                state.view = AppView::Library;
                state.selection = state.library_return_selection.take().unwrap_or(0);
            } else {
                state.view = AppView::Reading;
                state.book_id = 1;
            }
        }
        HomeAction::Files => {
            state.view = AppView::Library;
            state.selection = state.library_return_selection.take().unwrap_or(0);
        }
        HomeAction::Wireless => {
            state.view = AppView::Wireless;
            state.reset_wireless_session();
        }
        HomeAction::Settings => {
            state.view = AppView::Settings;
        }
    }
    state
}

/// Positional button semantics: after the device rotates, the button
/// sitting where Back used to be still acts as Back. The 180-degree flip
/// reverses both the front column and the side pair. The quarter turn to
/// portrait keeps everything: the front column reads left-to-right along
/// the bottom bezel in its natural order, and the side pair stands on end
/// with the forward key already at its natural end (hardware-walked
/// July 9 2026 — a swap here came out inverted on the device).
/// `PagesLeft` exchanges the two front pairs whole (back/confirm with
/// previous/next) before the orientation map, so the swap is a fact about
/// the physical buttons rather than the current hold. The side page rail
/// is untouched.
fn swap_front_pairs(front_buttons: FrontButtons, button: Option<Button>) -> Option<Button> {
    if front_buttons == FrontButtons::PagesRight {
        return button;
    }
    Some(match button? {
        Button::Back => Button::Previous,
        Button::Confirm => Button::Next,
        Button::Previous => Button::Back,
        Button::Next => Button::Confirm,
        other => other,
    })
}

/// The physical key that reaches `action` under these settings.
///
/// `apply_input` runs a raw key through the front-pair swap and then the
/// orientation before the reducer sees it, so the key a hand presses and the
/// action it performs are only the same thing on the default settings.
/// `PagesLeft` turns a raw `Next` into `Confirm`, and `LandscapeButtonsTop`
/// turns it into `Back`. Anything that synthesises input rather than reading
/// the ADC has to send the key that produces the action it means, or it does
/// whatever the reader last saved in Settings.
///
/// Brute force over the seven keys rather than a hand-written inverse: both
/// maps are small, `orient_button`'s is not an involution, and a second table
/// would drift from the ones it inverts without anything failing loudly.
///
/// `view` matters because Home skips the front-pair swap. See [`arrives_as`].
///
/// `None` means no key reaches that action here, which no current mapping
/// produces (both are permutations) but is the honest answer if one stops
/// being one.
pub fn physical_key_for(
    view: AppView,
    orientation: DisplayOrientation,
    front_buttons: FrontButtons,
    action: Button,
) -> Option<Button> {
    const KEYS: [Button; 7] = [
        Button::Power,
        Button::Back,
        Button::Confirm,
        Button::Previous,
        Button::Next,
        Button::PagePrevious,
        Button::PageNext,
    ];
    KEYS.into_iter()
        .find(|&raw| arrives_as(view, orientation, front_buttons, raw) == Some(action))
}

/// What a raw key arrives as in `view`, mirroring `apply_input`'s two maps.
///
/// The view is part of the question because Home is positional rather than
/// grammatical: it direct-maps the physical key column and deliberately
/// skips the front-pair swap, so the same raw key means one thing at Home
/// and another everywhere else. Inverting both maps regardless put the
/// selftest on the wrong Home row under `PagesLeft`, asking for Confirm
/// (continue reading) and landing on Settings.
fn arrives_as(
    view: AppView,
    orientation: DisplayOrientation,
    front_buttons: FrontButtons,
    raw: Button,
) -> Option<Button> {
    if view == AppView::Home {
        orient_button(orientation, Some(raw))
    } else {
        orient_button(orientation, swap_front_pairs(front_buttons, Some(raw)))
    }
}

pub fn orient_button(orientation: DisplayOrientation, button: Option<Button>) -> Option<Button> {
    let button = button?;
    Some(match orientation {
        DisplayOrientation::LandscapeButtonsTop => match button {
            Button::Power => Button::Power,
            Button::Back => Button::Next,
            Button::Confirm => Button::Previous,
            Button::Previous => Button::Confirm,
            Button::Next => Button::Back,
            Button::PagePrevious => Button::PageNext,
            Button::PageNext => Button::PagePrevious,
        },
        _ => button,
    })
}

fn apply_setting_by_row(state: ReaderState, row: u16) -> ReaderState {
    step_setting_by_row(state, row, true)
}

/// Move the setting on `row` one value along its cycle, forward or back,
/// wrapping at both ends. Rows run top to bottom: the type block from
/// broadest choice to finest (typeface, size, weight, spacing), then the
/// set-and-forget display rows.
fn step_setting_by_row(mut state: ReaderState, row: u16, forward: bool) -> ReaderState {
    match row {
        0 => {
            (state.font_family, state.font_pack) = if forward {
                next_typeface(state.font_family, state.font_pack, state.font_packs())
            } else {
                previous_typeface(state.font_family, state.font_pack, state.font_packs())
            };
        }
        1 => {
            state.font_size = match (state.font_size, forward) {
                (FontSize::Small, true) | (FontSize::Large, false) => FontSize::Medium,
                (FontSize::Medium, true) | (FontSize::Small, false) => FontSize::Large,
                (FontSize::Large, true) | (FontSize::Medium, false) => FontSize::Small,
            };
        }
        2 => {
            state.font_weight = match state.font_weight {
                FontWeight::Normal => FontWeight::Heavy,
                FontWeight::Heavy => FontWeight::Normal,
            };
        }
        3 => {
            state.line_spacing = match (state.line_spacing, forward) {
                (LineSpacing::Compact, true) | (LineSpacing::Relaxed, false) => LineSpacing::Normal,
                (LineSpacing::Normal, true) | (LineSpacing::Compact, false) => LineSpacing::Relaxed,
                (LineSpacing::Relaxed, true) | (LineSpacing::Normal, false) => LineSpacing::Compact,
            };
        }
        4 => {
            state.alignment = match state.alignment {
                Alignment::Justified => Alignment::Left,
                Alignment::Left => Alignment::Justified,
            };
        }
        5 => {
            state.refresh_policy = match (state.refresh_policy, forward) {
                (RefreshPolicy::FastOnly, true) | (RefreshPolicy::FullEveryTen, false) => {
                    RefreshPolicy::FullOnWake
                }
                (RefreshPolicy::FullOnWake, true) | (RefreshPolicy::FastOnly, false) => {
                    RefreshPolicy::FullEveryTen
                }
                (RefreshPolicy::FullEveryTen, true) | (RefreshPolicy::FullOnWake, false) => {
                    RefreshPolicy::FastOnly
                }
            };
        }
        6 => {
            // Three holds are offered: the two landscapes and the one
            // portrait (front buttons below the screen). The buttons-above
            // portrait variant stays in the enum for the persistence format
            // but has no use case, so the cycle skips it.
            state.orientation = match (state.orientation, forward) {
                (DisplayOrientation::LandscapeButtonsBottom, true)
                | (DisplayOrientation::PortraitButtonsLeft, false) => {
                    DisplayOrientation::LandscapeButtonsTop
                }
                (DisplayOrientation::LandscapeButtonsTop, true)
                | (DisplayOrientation::LandscapeButtonsBottom, false) => {
                    DisplayOrientation::PortraitButtonsLeft
                }
                _ => DisplayOrientation::LandscapeButtonsBottom,
            };
        }
        7 => {
            state.front_buttons = match state.front_buttons {
                FrontButtons::PagesRight => FrontButtons::PagesLeft,
                FrontButtons::PagesLeft => FrontButtons::PagesRight,
            };
        }
        8 => {
            state.image_mode = match (state.image_mode, forward) {
                (ImageMode::Display, true) | (ImageMode::Suppress, false) => ImageMode::Placeholder,
                (ImageMode::Placeholder, true) | (ImageMode::Display, false) => ImageMode::Suppress,
                (ImageMode::Suppress, true) | (ImageMode::Placeholder, false) => ImageMode::Display,
            };
        }
        9 => {
            state.margins = match (state.margins, forward) {
                (Margins::Narrow, true) | (Margins::Wide, false) => Margins::Book,
                (Margins::Book, true) | (Margins::Narrow, false) => Margins::Wide,
                (Margins::Wide, true) | (Margins::Book, false) => Margins::Narrow,
            };
        }
        10 if state.frontlight_available => {
            let brightness = if forward {
                next_step(state.frontlight_brightness, &FRONTLIGHT_LEVELS)
            } else {
                previous_step(state.frontlight_brightness, &FRONTLIGHT_LEVELS)
            };
            state = state.set_frontlight_brightness(brightness);
        }
        11 if state.frontlight_available => {
            let warmth = if forward {
                next_step(state.frontlight_warmth, &FRONTLIGHT_WARMTHS)
            } else {
                previous_step(state.frontlight_warmth, &FRONTLIGHT_WARMTHS)
            };
            state = state.set_frontlight_warmth(warmth);
        }
        row if usize::from(row) == SETTING_KEY_SHEET => {
            state.reading_keys = match state.reading_keys {
                ReadingKeys::Sheet => ReadingKeys::Direct,
                ReadingKeys::Direct => ReadingKeys::Sheet,
            };
        }
        _ => {}
    }
    state
}

fn bezel_chapter_selection_follows_load(_state: &ReaderState) -> bool {
    #[cfg(feature = "touch-ui")]
    return _state.input_model == UiInputModel::BezelKeys;
    #[cfg(not(feature = "touch-ui"))]
    true
}

fn apply_setting(state: ReaderState) -> ReaderState {
    let row = state.bezel_setting_row();
    apply_setting_by_row(state, row)
}

#[cfg(feature = "touch-ui")]
fn apply_setting_key(state: ReaderState, key: SettingKey) -> ReaderState {
    apply_setting_by_row(state, key as u16)
}

#[cfg(feature = "touch-ui")]
fn apply_setting_value(
    mut state: ReaderState,
    key: SettingKey,
    value: SettingValue,
) -> ReaderState {
    match (key, value) {
        (SettingKey::FontFamily, SettingValue::FontFamily(family)) => {
            if family != FontFamily::Custom || state.custom_font_available {
                state.set_typeface(family, 0);
            }
        }
        (SettingKey::FontFamily, SettingValue::FontPack(pack)) => {
            if pack < state.font_packs() {
                state.set_typeface(FontFamily::Custom, pack);
            }
        }
        (SettingKey::FontSize, SettingValue::FontSize(size)) => state.font_size = size,
        (SettingKey::FontWeight, SettingValue::FontWeight(weight)) => state.font_weight = weight,
        (SettingKey::LineSpacing, SettingValue::LineSpacing(spacing)) => {
            state.line_spacing = spacing;
        }
        (SettingKey::Alignment, SettingValue::Alignment(alignment)) => {
            state.alignment = alignment;
        }
        (SettingKey::RefreshPolicy, SettingValue::RefreshPolicy(policy)) => {
            state.refresh_policy = policy;
        }
        (SettingKey::Orientation, SettingValue::Orientation(orientation))
            if orientation != DisplayOrientation::PortraitButtonsRight =>
        {
            state.orientation = orientation;
        }
        (SettingKey::FrontButtons, SettingValue::FrontButtons(front_buttons)) => {
            state.front_buttons = front_buttons;
        }
        (SettingKey::ImageMode, SettingValue::ImageMode(image_mode)) => {
            state.image_mode = image_mode;
        }
        (SettingKey::Margins, SettingValue::Margins(margins)) => state.margins = margins,
        (SettingKey::FrontlightBrightness, SettingValue::FrontlightBrightness(b))
            if state.frontlight_available =>
        {
            state = state.set_frontlight_brightness(b);
        }
        (SettingKey::FrontlightWarmth, SettingValue::FrontlightWarmth(w))
            if state.frontlight_available =>
        {
            state = state.set_frontlight_warmth(w);
        }
        _ => {}
    }
    state
}

/// The typeface after this one in the Settings cycle: the built-in
/// families, then each SD font pack in the card's order, then round again.
fn next_typeface(family: FontFamily, pack: u8, packs: u8) -> (FontFamily, u8) {
    match family {
        FontFamily::Literata => (FontFamily::Merriweather, 0),
        FontFamily::Merriweather if packs > 0 => (FontFamily::Custom, 0),
        FontFamily::Custom if pack.saturating_add(1) < packs => (FontFamily::Custom, pack + 1),
        FontFamily::Merriweather | FontFamily::Custom => (FontFamily::Literata, 0),
    }
}

/// The typeface before this one in the Settings cycle: the reverse of
/// [`next_typeface`].
fn previous_typeface(family: FontFamily, pack: u8, packs: u8) -> (FontFamily, u8) {
    match family {
        FontFamily::Literata if packs > 0 => (FontFamily::Custom, packs - 1),
        FontFamily::Literata => (FontFamily::Merriweather, 0),
        FontFamily::Merriweather => (FontFamily::Literata, 0),
        FontFamily::Custom if pack > 0 && packs > 0 => (FontFamily::Custom, pack.min(packs) - 1),
        FontFamily::Custom => (FontFamily::Merriweather, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTX: ReducerContext = ReducerContext::new(1, 3);

    #[test]
    fn the_shelf_token_admits_only_its_own_first_segment() {
        let token = ShelfToken::DEMO;
        let prefix = 1 + ShelfToken::LEN;
        for (path, rest) in [
            (&b"/k7mfqx"[..], &b""[..]),
            (b"/k7mfqx/", b"/"),
            (b"/k7mfqx/list", b"/list"),
            (b"/k7mfqx?x=1", b"?x=1"),
            (
                b"/k7mfqx/upload?name=a%2Fb.epub",
                b"/upload?name=a%2Fb.epub",
            ),
            (b"/K7MFQX/list", b"/list"),
        ] {
            assert_eq!(token.strip_path_prefix(path), Some(prefix));
            assert_eq!(&path[prefix..], rest);
        }
        for refused in [
            &b""[..],
            b"/",
            b"//",
            b"/list",
            b"/upload?name=book.epub",
            b"/delete?name=BOOK.EPU&token=k7mfqx",
            b"/favicon.ico",
            b"k7mfqx/list",
            b"/k7mfqy/list",
            b"/k7mfq/list",
            b"/k7mfqxx/list",
            b"/upload/k7mfqx",
            b"//k7mfqx/list",
            b"/k7mfqx%2Flist",
        ] {
            assert_eq!(token.strip_path_prefix(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn a_shelf_token_takes_only_bytes_a_url_and_a_reader_can_carry() {
        assert_eq!(ShelfToken::new(*b"k7mfqx"), Some(ShelfToken::DEMO));
        for byte in SHELF_TOKEN_ALPHABET {
            assert!(ShelfToken::new([*byte; ShelfToken::LEN]).is_some());
        }
        for bad in [
            *b"k7mf/x", *b"k7mf?x", *b"k7mf x", *b"k7mfq0", *b"k7mfql", *b"K7mfqx",
        ] {
            assert_eq!(ShelfToken::new(bad), None);
        }
    }

    #[test]
    fn a_sent_firmware_image_installs_only_on_confirm() {
        let press = |button| InputEvent::Sample {
            button: Some(button),
            battery_percent: 77,
        };
        let ctx = ReducerContext::new(1, 3);
        let mut serving = ReaderState::boot();
        serving.view = AppView::Wireless;
        let version = Some([0, 12, 0]);
        // No session is serving, so there is no question to answer.
        assert_eq!(
            serving.apply_sync_event(SyncEvent::FirmwareReady(version)),
            serving
        );

        let address = ShelfAddress::demo([10, 0, 0, 2]);
        serving.sync_status = SyncStatus::Serving(address);
        let asked = serving.apply_sync_event(SyncEvent::FirmwareReady(version));
        let SyncStatus::FirmwareReady {
            address: asked_address,
            version: asked_version,
            prompt_id,
        } = asked.sync_status
        else {
            panic!("expected FirmwareReady, got {:?}", asked.sync_status);
        };
        assert_eq!(asked_address, address);
        assert_eq!(asked_version, version);
        assert_ne!(prompt_id, 0);
        assert!(!asked.firmware_prompt_shown);
        assert_eq!(asked.sync_command_since(&serving), None);

        // Before the question's own frame finishes drawing, Install and Not now
        // do nothing.
        for button in [
            Button::Confirm,
            Button::Back,
            Button::Next,
            Button::Previous,
        ] {
            let same = asked.apply_input(ctx, press(button));
            assert_eq!(same.view, AppView::Wireless);
            assert_eq!(same.sync_status, asked.sync_status);
            assert_eq!(same.sync_command_since(&asked), None);
        }

        // A stale/wrong prompt id must not unlock the question.
        let wrong_ack = asked.apply_firmware_prompt_shown(prompt_id.wrapping_add(1).max(1));
        assert!(!wrong_ack.firmware_prompt_shown);
        assert_eq!(
            wrong_ack
                .apply_input(ctx, press(Button::Confirm))
                .sync_status,
            asked.sync_status
        );

        // Once the matching frame is drawn, Confirm installs and Back declines.
        let shown = asked.apply_firmware_prompt_shown(prompt_id);
        assert!(shown.firmware_prompt_shown);
        for button in [Button::Next, Button::Previous] {
            let same = shown.apply_input(ctx, press(button));
            assert_eq!(same.sync_status, shown.sync_status);
            assert_eq!(same.sync_command_since(&shown), None);
        }
        let install = shown.apply_input(ctx, press(Button::Confirm));
        assert_eq!(install.sync_status, SyncStatus::InstallingFirmware(address));
        assert_eq!(
            install.sync_command_since(&shown),
            Some(SyncCommand::InstallFirmware)
        );
        // Back while arming must not leave Wireless and race the reset.
        let held = install.apply_input(ctx, press(Button::Back));
        assert_eq!(held.view, AppView::Wireless);
        assert_eq!(held.sync_status, SyncStatus::InstallingFirmware(address));
        assert_eq!(held.sync_command_since(&install), None);
        let declined = shown.apply_input(ctx, press(Button::Back));
        assert_eq!(declined.view, AppView::Wireless);
        assert_eq!(declined.sync_status, SyncStatus::Serving(address));
        assert_eq!(
            declined.sync_command_since(&shown),
            Some(SyncCommand::DiscardFirmware)
        );
    }

    #[test]
    fn failed_arm_or_discard_keeps_the_shelf_open_for_retry_and_reupload() {
        let press = |button| InputEvent::Sample {
            button: Some(button),
            battery_percent: 77,
        };
        let ctx = ReducerContext::new(1, 3);
        let address = ShelfAddress::demo([10, 0, 0, 2]);
        let mut serving = ReaderState::boot();
        serving.view = AppView::Wireless;
        serving.sync_status = SyncStatus::Serving(address);

        let asked = serving.apply_sync_event(SyncEvent::FirmwareReady(Some([0, 12, 0])));
        let SyncStatus::FirmwareReady {
            prompt_id: first_id,
            ..
        } = asked.sync_status
        else {
            panic!("expected FirmwareReady");
        };
        let shown = asked.apply_firmware_prompt_shown(first_id);
        let installing = shown.apply_input(ctx, press(Button::Confirm));
        assert_eq!(
            installing.sync_status,
            SyncStatus::InstallingFirmware(address)
        );

        for error in [SyncError::Storage, SyncError::FirmwareUncertain] {
            let failed = installing.apply_sync_event(SyncEvent::Failed(error));
            assert_eq!(failed.sync_status, SyncStatus::ServingError(address, error));
            assert!(!failed.firmware_prompt_shown);

            // Continue/Retry returns to Serving without re-starting the radio.
            let resumed = failed.apply_input(ctx, press(Button::Confirm));
            assert_eq!(resumed.view, AppView::Wireless);
            assert_eq!(resumed.sync_status, SyncStatus::Serving(address));
            assert_eq!(resumed.sync_command_since(&failed), None);

            // A successful re-upload directly from ServingError asks again with
            // a new prompt id that must finish drawing before Install acts.
            let reuploaded = failed.apply_sync_event(SyncEvent::FirmwareReady(Some([0, 13, 0])));
            let SyncStatus::FirmwareReady {
                address: next_addr,
                version: next_version,
                prompt_id: next_id,
            } = reuploaded.sync_status
            else {
                panic!("expected FirmwareReady after ServingError");
            };
            assert_eq!(next_addr, address);
            assert_eq!(next_version, Some([0, 13, 0]));
            assert_ne!(next_id, first_id);
            assert!(!reuploaded.firmware_prompt_shown);
            assert_eq!(
                reuploaded
                    .apply_input(ctx, press(Button::Confirm))
                    .sync_command_since(&reuploaded),
                None
            );
            let re_shown = reuploaded.apply_firmware_prompt_shown(next_id);
            assert_eq!(
                re_shown
                    .apply_input(ctx, press(Button::Confirm))
                    .sync_command_since(&re_shown),
                Some(SyncCommand::InstallFirmware)
            );

            // Back leaves Wireless so the shell resets the active session.
            let exited = failed.apply_input(ctx, press(Button::Back));
            assert_eq!(exited.view, AppView::Home);
            assert_eq!(exited.sync_status, SyncStatus::NotConfigured);
        }

        // A failed discard while Serving also stays in ServingError.
        let discard_failed = serving.apply_sync_event(SyncEvent::Failed(SyncError::Storage));
        assert_eq!(
            discard_failed.sync_status,
            SyncStatus::ServingError(address, SyncError::Storage)
        );

        // If arming succeeded and the exit barrier blocked restart, keep the
        // armed state, ignore new uploads, and retry restart on Confirm.
        let armed_blocked =
            installing.apply_sync_event(SyncEvent::Failed(SyncError::FirmwareArmed));
        assert_eq!(
            armed_blocked.sync_status,
            SyncStatus::ServingError(address, SyncError::FirmwareArmed)
        );
        assert_eq!(
            armed_blocked.apply_sync_event(SyncEvent::FirmwareReady(Some([0, 14, 0]))),
            armed_blocked
        );
        let retry_restart = armed_blocked.apply_input(ctx, press(Button::Confirm));
        assert_eq!(
            retry_restart.sync_status,
            SyncStatus::InstallingFirmware(address)
        );
        assert_eq!(
            retry_restart.sync_command_since(&armed_blocked),
            Some(SyncCommand::RestartForFirmware)
        );
        // Leaving Wireless keeps the armed notice until reset succeeds, even
        // if a second exit barrier fails while Home is active.
        let exited = armed_blocked.apply_input(ctx, press(Button::Back));
        assert_eq!(exited.view, AppView::Home);
        assert_eq!(
            exited.sync_status,
            SyncStatus::ServingError(address, SyncError::FirmwareArmed)
        );
        let failed_again = exited.apply_sync_event(SyncEvent::Failed(SyncError::FirmwareArmed));
        assert_eq!(
            failed_again.sync_status,
            SyncStatus::ServingError(address, SyncError::FirmwareArmed)
        );
        let reentered = failed_again.apply_input(ctx, press(Button::Previous));
        assert_eq!(reentered.view, AppView::Wireless);
        assert_eq!(
            reentered.sync_status,
            SyncStatus::ServingError(address, SyncError::FirmwareArmed)
        );
        let retry_after_reentry = reentered.apply_input(ctx, press(Button::Confirm));
        assert_eq!(
            retry_after_reentry.sync_status,
            SyncStatus::InstallingFirmware(address)
        );
        assert_eq!(
            retry_after_reentry.sync_command_since(&reentered),
            Some(SyncCommand::RestartForFirmware)
        );
    }

    /// "Not now" and Install on a touch board require the question frame first.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn declining_a_sent_firmware_image_by_touch_keeps_the_shelf_open() {
        let mut serving = ReaderState::boot();
        serving.input_model = UiInputModel::TouchFirst;
        serving.view = AppView::Wireless;
        let address = ShelfAddress::demo([10, 0, 0, 2]);
        serving.sync_status = SyncStatus::Serving(address);
        let asked = serving.apply_sync_event(SyncEvent::FirmwareReady(Some([0, 12, 0])));
        let SyncStatus::FirmwareReady { prompt_id, .. } = asked.sync_status else {
            panic!("expected FirmwareReady");
        };
        let tap = |state: ReaderState, action| {
            state.apply_input(
                ReducerContext::new(1, 3),
                InputEvent::Touch {
                    action,
                    frame_epoch: 0,
                },
            )
        };
        // Before the draw ack, touch Install and Not now are ignored.
        for action in [touch::UiAction::InstallFirmware, touch::UiAction::Back] {
            let same = tap(asked, action);
            assert_eq!(same.view, AppView::Wireless);
            assert_eq!(same.sync_status, asked.sync_status);
            assert_eq!(same.sync_command_since(&asked), None);
        }

        let shown = asked.apply_firmware_prompt_shown(prompt_id);
        let declined = tap(shown, touch::UiAction::Back);
        assert_eq!(declined.view, AppView::Wireless);
        assert_eq!(declined.sync_status, SyncStatus::Serving(address));
        assert_eq!(
            declined.sync_command_since(&shown),
            Some(SyncCommand::DiscardFirmware)
        );
        let install = tap(shown, touch::UiAction::InstallFirmware);
        assert_eq!(install.sync_status, SyncStatus::InstallingFirmware(address));
        assert_eq!(
            install.sync_command_since(&shown),
            Some(SyncCommand::InstallFirmware)
        );
        let held = tap(install, touch::UiAction::Back);
        assert_eq!(held.view, AppView::Wireless);
        assert_eq!(held.sync_status, SyncStatus::InstallingFirmware(address));
        let held_home = tap(install, touch::UiAction::Home);
        assert_eq!(held_home.view, AppView::Wireless);
        assert_eq!(
            held_home.sync_status,
            SyncStatus::InstallingFirmware(address)
        );

        // Touch Continue from ServingError returns to Serving without Start.
        let failed = install.apply_sync_event(SyncEvent::Failed(SyncError::Storage));
        assert_eq!(
            failed.sync_status,
            SyncStatus::ServingError(address, SyncError::Storage)
        );
        let resumed = tap(failed, touch::UiAction::StartPortal);
        assert_eq!(resumed.sync_status, SyncStatus::Serving(address));
        assert_eq!(resumed.sync_command_since(&failed), None);

        // Touch Retry from FirmwareArmed retries restart instead of re-arming.
        let armed_blocked = install.apply_sync_event(SyncEvent::Failed(SyncError::FirmwareArmed));
        assert_eq!(
            armed_blocked.sync_status,
            SyncStatus::ServingError(address, SyncError::FirmwareArmed)
        );
        let retry_restart = tap(armed_blocked, touch::UiAction::StartPortal);
        assert_eq!(
            retry_restart.sync_status,
            SyncStatus::InstallingFirmware(address)
        );
        assert_eq!(
            retry_restart.sync_command_since(&armed_blocked),
            Some(SyncCommand::RestartForFirmware)
        );

        // Leaving and re-entering Wireless by touch preserves FirmwareArmed
        // even across a second restart-barrier failure on Home.
        let exited = tap(armed_blocked, touch::UiAction::Back);
        assert_eq!(exited.view, AppView::Home);
        assert_eq!(
            exited.sync_status,
            SyncStatus::ServingError(address, SyncError::FirmwareArmed)
        );
        let failed_again = exited.apply_sync_event(SyncEvent::Failed(SyncError::FirmwareArmed));
        let reentered = tap(failed_again, touch::UiAction::OpenView(AppView::Wireless));
        assert_eq!(reentered.view, AppView::Wireless);
        assert_eq!(
            reentered.sync_status,
            SyncStatus::ServingError(address, SyncError::FirmwareArmed)
        );
        let retry_after_reentry = tap(reentered, touch::UiAction::StartPortal);
        assert_eq!(
            retry_after_reentry.sync_status,
            SyncStatus::InstallingFirmware(address)
        );
        assert_eq!(
            retry_after_reentry.sync_command_since(&reentered),
            Some(SyncCommand::RestartForFirmware)
        );
    }

    #[test]
    fn the_hotspot_starts_only_from_an_unused_wireless_screen() {
        let press = |button| InputEvent::Sample {
            button: Some(button),
            battery_percent: 77,
        };
        let ctx = ReducerContext::new(1, 3);
        let mut idle = ReaderState::boot();
        idle.view = AppView::Wireless;
        for (status, starts) in [
            (SyncStatus::NotConfigured, true),
            (SyncStatus::Idle, true),
            (SyncStatus::ForgetPending, false),
            (SyncStatus::Starting, false),
            (SyncStatus::Connecting, false),
            (SyncStatus::Error(SyncError::Join), false),
        ] {
            idle.sync_status = status;
            let next = idle.apply_input(ctx, press(Button::Next));
            let command = starts.then_some(SyncCommand::StartHotspot);
            assert_eq!(next.sync_command_since(&idle), command, "{status:?}");
            assert_eq!(next.view, AppView::Wireless);
        }
        // The saved network is still there for the next session.
        idle.sync_status = SyncStatus::Idle;
        idle.wifi_ssid_len = 4;
        let next = idle.apply_input(ctx, press(Button::Next));
        assert!(next.wifi_network_saved());
        let (psk, ssid) = (PortalPsk::EMULATOR_DEMO, PortalSsid::EMULATOR_DEMO);
        let next = next.apply_sync_event(SyncEvent::HotspotUp(psk, ssid));
        assert_eq!(next.sync_status, SyncStatus::HotspotUp(psk, ssid));
        let home = next.apply_input(ctx, press(Button::Back));
        assert_eq!(
            (home.view, home.sync_status),
            (AppView::Home, SyncStatus::Idle)
        );
    }

    #[test]
    fn retrying_a_failed_hotspot_keeps_hotspot_status_and_command() {
        let press = |button| InputEvent::Sample {
            button: Some(button),
            battery_percent: 77,
        };
        let ctx = ReducerContext::new(1, 3);
        let mut idle = ReaderState::boot();
        idle.view = AppView::Wireless;
        idle.wifi_ssid_len = 4;
        idle.sync_status = SyncStatus::Idle;

        let started = idle.apply_input(ctx, press(Button::Next));
        assert_eq!(started.sync_status, SyncStatus::StartingHotspot);
        assert_eq!(
            started.sync_command_since(&idle),
            Some(SyncCommand::StartHotspot)
        );

        let failed = started.apply_sync_event(SyncEvent::Failed(SyncError::Storage));
        assert_eq!(failed.sync_status, SyncStatus::Error(SyncError::Storage));

        let retried = failed.apply_input(ctx, press(Button::Confirm));
        assert_eq!(retried.sync_status, SyncStatus::StartingHotspot);
        assert_eq!(
            retried.sync_command_since(&failed),
            Some(SyncCommand::StartHotspot)
        );

        #[cfg(feature = "touch-ui")]
        {
            let touch_retried = failed.apply_input(
                ctx,
                InputEvent::Touch {
                    action: touch::UiAction::StartPortal,
                    frame_epoch: 1,
                },
            );
            assert_eq!(touch_retried.sync_status, SyncStatus::StartingHotspot);
            assert_eq!(
                touch_retried.sync_command_since(&failed),
                Some(SyncCommand::StartHotspot)
            );
        }

        // Leaving and re-entering Wireless resets the hotspot retry flag.
        let home = failed.apply_input(ctx, press(Button::Back));
        assert_eq!(home.view, AppView::Home);
        assert!(!home.sync_hotspot);
        let reentered = home.apply_input(ctx, press(Button::Previous));
        assert_eq!(reentered.view, AppView::Wireless);
        let station = reentered.apply_input(ctx, press(Button::Confirm));
        assert_eq!(station.sync_status, SyncStatus::Starting);
        assert_eq!(
            station.sync_command_since(&reentered),
            Some(SyncCommand::Start)
        );
    }

    #[test]
    fn radio_init_error_is_exit_only_for_hotspot_and_station() {
        let press = |button| InputEvent::Sample {
            button: Some(button),
            battery_percent: 77,
        };
        let ctx = ReducerContext::new(1, 3);
        let mut idle = ReaderState::boot();
        idle.view = AppView::Wireless;
        idle.wifi_ssid_len = 4;
        idle.sync_status = SyncStatus::Idle;

        for (start_button, expected_cmd) in [
            (Button::Next, SyncCommand::StartHotspot),
            (Button::Confirm, SyncCommand::Start),
        ] {
            let started = idle.apply_input(ctx, press(start_button));
            assert_eq!(started.sync_command_since(&idle), Some(expected_cmd));

            let failed = started.apply_sync_event(SyncEvent::Failed(SyncError::RadioInit));
            assert_eq!(failed.sync_status, SyncStatus::Error(SyncError::RadioInit));
            assert!(!SyncError::RadioInit.is_retryable());

            let ignored = failed.apply_input(ctx, press(Button::Confirm));
            assert_eq!(ignored.sync_status, SyncStatus::Error(SyncError::RadioInit));
            assert_eq!(ignored.sync_command_since(&failed), None);

            #[cfg(feature = "touch-ui")]
            {
                let touch_ignored = failed.apply_input(
                    ctx,
                    InputEvent::Touch {
                        action: touch::UiAction::StartPortal,
                        frame_epoch: 1,
                    },
                );
                assert_eq!(
                    touch_ignored.sync_status,
                    SyncStatus::Error(SyncError::RadioInit)
                );
                assert_eq!(touch_ignored.sync_command_since(&failed), None);
            }

            let home = failed.apply_input(ctx, press(Button::Back));
            assert_eq!(home.view, AppView::Home);
            assert!(!home.sync_hotspot);
        }

        // Dhcp and Join remain retryable on station sessions.
        for error in [SyncError::Join, SyncError::Dhcp] {
            assert!(error.is_retryable());
            let started = idle.apply_input(ctx, press(Button::Confirm));
            let failed = started.apply_sync_event(SyncEvent::Failed(error));
            let retried = failed.apply_input(ctx, press(Button::Confirm));
            assert_eq!(retried.sync_status, SyncStatus::Starting);
            assert_eq!(
                retried.sync_command_since(&failed),
                Some(SyncCommand::Start)
            );
        }
    }

    #[test]
    fn the_shelf_name_is_the_hotspots_in_lowercase() {
        let mut buf = [0u8; ShelfName::LEN];
        assert_eq!(ShelfName::Shared.write_into(&mut buf), "calendula");
        assert_eq!(
            ShelfName::Device([0xDE, 0x11, 0x0A]).write_into(&mut buf),
            "calendula-de110a"
        );
    }

    #[test]
    fn a_shelf_token_stays_out_of_debug_output() {
        extern crate std;
        let shown = std::format!(
            "{:?}",
            SyncStatus::Serving(ShelfAddress::demo([10, 0, 0, 2]))
        );
        assert!(!shown.contains(ShelfToken::DEMO.as_str()), "{shown}");
    }

    #[test]
    fn emulator_demo_psk_stays_within_the_mintable_alphabet() {
        let bytes = PortalPsk::EMULATOR_DEMO.bytes();
        assert_eq!(bytes.len(), PortalPsk::LEN);
        for b in bytes {
            assert!(
                PSK_ALPHABET.contains(&b),
                "EMULATOR_DEMO byte {:?} is outside PSK_ALPHABET",
                b as char
            );
        }
    }

    #[test]
    fn portal_psk_construction_refuses_bytes_outside_the_alphabet() {
        let valid = PortalPsk::EMULATOR_DEMO.bytes();
        assert_eq!(PortalPsk::new(valid), Some(PortalPsk::EMULATOR_DEMO));
        for bad in [b'0', b';', 0xFF] {
            let mut bytes = valid;
            bytes[0] = bad;
            assert_eq!(
                PortalPsk::new(bytes),
                None,
                "byte {bad:#04x} must be refused"
            );
        }
    }

    fn press(state: ReaderState, button: Button) -> ReaderState {
        state.apply_input(CTX, InputEvent::button(button))
    }

    /// A reader parked in a book, as if it had been opened and read into.
    fn reading(book_index: u16, chapter: u16, page: u32) -> ReaderState {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(book_index).book_id();
        state.chapter = chapter;
        state.page = page;
        state.library_count = 4;
        state.sd_page_count = 500;
        state.sd_total_pages = 500;
        state.sd_chapter_count = 20;
        #[cfg(feature = "touch-ui")]
        {
            state.active_book_epoch = Some(state.catalog_epoch);
        }
        state
    }

    fn loaded(book_id: u32, position: Option<u32>) -> LibraryEvent {
        LibraryEvent::Loaded {
            book_id,
            pages: 500,
            complete: true,
            chapters: 20,
            current_chapter: 3,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position,
            text_replaced: true,
            request_tag: 0,
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: JumpLanding::Chosen,
            layout_stamp: None,
        }
    }

    /// What a page turn served out of the resident section window answers with:
    /// no new text, no landing position, and whatever shape the store has
    /// reached by now — which a background index walk may have grown since the
    /// app was last told anything.
    fn extend_answered_from_ram(book_id: u32, pages: u32, current_chapter: u16) -> LibraryEvent {
        LibraryEvent::Loaded {
            book_id,
            pages,
            complete: false,
            chapters: 20,
            current_chapter,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: JumpLanding::Chosen,
            layout_stamp: None,
        }
    }

    /// A storage channel that is already full, so every send fails and the
    /// parking slots are the only thing standing between a command and the bin.
    fn full_channel(_: StorageCommand) -> bool {
        false
    }

    fn progress_for(book_index: u16, page: u32) -> StorageCommand {
        StorageCommand::StoreProgress {
            state: reading(book_index, 0, page).persisted(),
            catalog_epoch: None,
        }
    }

    fn open_closing(previous: &ReaderState, next: &ReaderState) -> StorageCommand {
        storage_command_for_transition(previous, next, 1).expect("a book change owes an open")
    }

    /// The app owes nothing: no open outstanding, nothing parked, and the
    /// frame that resolves the last open has settled.
    const NOTHING_OWED: SleepBlockers = SleepBlockers {
        open_unresolved: false,
        parked_storage: false,
        awaiting_open_frame: false,
        #[cfg(feature = "touch-ui")]
        edge_slide_pending: false,
    };

    /// An open is parked or inflight.
    const OPEN_UNRESOLVED: SleepBlockers = SleepBlockers {
        open_unresolved: true,
        parked_storage: false,
        awaiting_open_frame: true,
        #[cfg(feature = "touch-ui")]
        edge_slide_pending: false,
    };

    /// The open answered, but the frame it produced has not reached the panel.
    const AWAITING_FRAME: SleepBlockers = SleepBlockers {
        open_unresolved: false,
        parked_storage: false,
        awaiting_open_frame: true,
        #[cfg(feature = "touch-ui")]
        edge_slide_pending: false,
    };

    /// A held press, then one that goes out: the sleep that went out answers
    /// both, so nothing is left to release when the next frame settles.
    #[test]
    fn a_press_that_goes_out_answers_one_held_before_it() {
        let blocked = SleepBlockers {
            parked_storage: true,
            ..SleepBlockers::default()
        };
        let clear = SleepBlockers::default();
        let mut gate = SleepGate::new();
        assert!(!gate.press(blocked), "held while storage is parked");
        assert!(gate.press(clear), "the second press goes out");
        assert!(!gate.release(clear), "and nothing is left to fire later");
    }

    #[test]
    fn power_sleeps_immediately_when_nothing_is_owed() {
        let mut gate = SleepGate::new();
        assert!(gate.press(NOTHING_OWED));
        assert!(!gate.is_deferred());
        // Nothing was held back, so a later resting point sends nothing.
        assert!(!gate.release(NOTHING_OWED));
    }

    #[test]
    fn a_deferred_press_waits_for_the_frame_that_resolves_the_open() {
        // Power pressed while opening Book B, which then loads at its restored
        // page. The library event clears the open, but the frame showing that
        // page has not been drawn: the sleep screen is taken from whatever last
        // reached the panel, so sleeping here would leave Book B's provisional
        // page frozen on it for as long as the reader is away.
        let mut gate = SleepGate::new();
        assert!(!gate.press(OPEN_UNRESOLVED));

        // Loaded arrives. Not a resting point — the render is still to come.
        assert!(
            !gate.release(AWAITING_FRAME),
            "the library event alone must not release the press"
        );
        assert!(gate.is_deferred());

        // The render settles and the suppression lifts.
        assert!(gate.release(NOTHING_OWED));
        assert!(!gate.is_deferred());
    }

    #[test]
    fn a_deferred_press_waits_for_the_rollback_frame_too() {
        // Same, for the open that fails: BookOpenFailed puts the reader back on
        // Book A, and sleeping before that frame lands would strand the panel
        // showing Book B — a book the reader is not in and did not open.
        let mut gate = SleepGate::new();
        assert!(!gate.press(OPEN_UNRESOLVED));
        assert!(
            !gate.release(AWAITING_FRAME),
            "the rollback event alone must not release the press"
        );
        assert!(gate.release(NOTHING_OWED));
    }

    #[test]
    fn power_during_a_parked_open_waits_for_the_drain_and_the_frame() {
        // The open has not reached the storage task at all: it sits in the
        // app's parking slots until a render settles.
        let mut gate = SleepGate::new();
        let parked = SleepBlockers {
            open_unresolved: false,
            parked_storage: true,
            awaiting_open_frame: true,
            #[cfg(feature = "touch-ui")]
            edge_slide_pending: false,
        };
        assert!(!gate.press(parked));
        assert!(!gate.release(parked));

        // The drain sends it; now it is inflight, still not a resting point.
        assert!(!gate.release(OPEN_UNRESOLVED));
        assert!(gate.release(NOTHING_OWED));
    }

    #[test]
    fn a_deferred_sleep_is_sent_once() {
        // release() runs at every display cycle, so it has to be idempotent or
        // the power task would field a burst of requests.
        let mut gate = SleepGate::new();
        assert!(!gate.press(OPEN_UNRESOLVED));
        assert!(gate.release(NOTHING_OWED));
        assert!(!gate.release(NOTHING_OWED));
        assert!(!gate.release(OPEN_UNRESOLVED));
    }

    /// The ordering that strands the reader if the gate waits on a render
    /// cycle. The open is dispatched with its optimistic render; the display
    /// task takes render commands ahead of storage work, so that render settles
    /// while the open is still queued -- too early to lift anything. The open is
    /// then answered out of the resident window at the page the reader was
    /// already on, which repaints nothing and ends no cycle. If that event does
    /// not lift the gate, nothing ever will.
    #[test]
    fn an_open_answered_between_cycles_still_lifts_the_gate() {
        // The optimistic render settles first: the open has not answered, so
        // there is nothing to lift yet.
        assert!(!open_gate_may_lift(true, true, false));

        // Its `Loaded` arrives with no repaint owed and no frame in flight.
        assert!(open_gate_may_lift(true, false, false));
    }

    #[test]
    fn a_frame_in_flight_keeps_the_gate_shut() {
        // The open answered while its render was still on the panel's way. That
        // frame's own acknowledgement lifts the gate; lifting it here would let
        // a press -- or a deferred sleep -- overtake the frame it is waiting on.
        assert!(!open_gate_may_lift(true, false, true));
    }

    #[test]
    fn an_ungated_app_lifts_nothing() {
        // Every library event reaches this test, and all but an open's are
        // arriving with the gate already open.
        assert!(!open_gate_may_lift(false, false, false));
    }

    /// The regression this was written for. A book is opened while its index is
    /// still being built: the app is told the shape reached so far, the walk
    /// keeps growing the store, and it stays silent about that growth because
    /// by its own test the reader is nowhere near *its* frontier. Every page
    /// turn in between is answered out of the resident window.
    ///
    /// The reader walks to the last page the app knows about. If those answers
    /// were withheld to save the refresh, this is where the device looks
    /// broken: Next clamps to a no-op, so no state changes, no command goes
    /// out, and nothing repaints -- until the whole build finishes.
    #[test]
    fn a_book_growing_in_the_background_never_traps_the_reader() {
        let mut state = reading(0, 0, 0);
        let book_id = state.book_id;
        // What the first publish told the app: one section's worth of pages.
        state = state.apply_library_event(
            CTX,
            LibraryEvent::Loaded {
                book_id,
                pages: 20,
                complete: false,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            },
        );
        assert_eq!(state.sd_page_count, 20);
        assert_eq!(state.sd_total_pages, 0);

        // Read to the last page the app knows about. Every turn is a RAM hit,
        // and the walk has been growing the book the whole way.
        let mut grown = 20;
        while state.page < 19 {
            let before = state.page;
            state = press(state, Button::Next);
            assert_eq!(state.page, before + 1, "the turn moves inside the window");
            grown += 40;
            state = state
                .apply_library_event(CTX, extend_answered_from_ram(book_id, grown, state.chapter));
        }

        assert_eq!(state.sd_page_count, grown, "the bound tracks the store");
        assert_eq!(
            state.sd_total_pages, 0,
            "the whole-book total remains unknown"
        );

        let next = press(state, Button::Next);
        assert_eq!(next.page, 20, "Next still moves at the old frontier");
    }

    /// The saving, at the same time: those answers cost no panel refresh. The
    /// counter on screen is chapter-relative and drawn from the store, so a
    /// grown page count moves nothing the reader can see.
    #[test]
    fn a_page_turn_answered_from_ram_does_not_repaint_twice() {
        let state = reading(0, 3, 120);
        let folded =
            state.apply_library_event(CTX, extend_answered_from_ram(state.book_id, 900, 3));

        assert_ne!(folded.sd_page_count, state.sd_page_count, "the bound moved");
        assert!(
            !loaded_repaints(
                state.view == AppView::Reading,
                false,
                folded.page != state.page,
            ),
            "nothing the reader can see changed"
        );
    }

    /// A section really read from the card replaced the text under the reader,
    /// and can leave every announced field identical while doing it -- a chapter
    /// spanning two cache sections reports the same chapter from both halves.
    #[test]
    fn a_section_read_from_the_card_always_repaints() {
        assert!(loaded_repaints(true, true, false));
    }

    /// A landing position the storage task resolved moves the reader; that is
    /// on screen.
    #[test]
    fn a_load_that_moves_the_page_repaints() {
        assert!(loaded_repaints(true, false, true));
    }

    /// A chapter-only correction is invisible in Reading — the compositor
    /// derives its chapter-relative counter from the store, not from
    /// `ReaderState::chapter` — so it owes no refresh. The corrected chapter
    /// is still folded for persistence, Home, sleep, and the chapter list.
    #[test]
    fn a_chapter_only_correction_does_not_repaint() {
        assert!(!loaded_repaints(true, false, false));
    }

    /// Outside Reading the saving is not claimed: the other views draw enough of
    /// the store that reasoning about each costs more than the refresh saves.
    #[test]
    fn a_load_outside_reading_always_repaints() {
        assert!(loaded_repaints(false, false, false));
    }

    /// The sequence this exists for: a page turn is reduced and rendered, the
    /// flush fails, and the extend behind it is answered from RAM -- which since
    /// `announce_is_owed` sends no `Loaded`, so no event repaints the frame. The
    /// repaint has to come from the failure itself, with no second press.
    #[test]
    fn a_failed_page_turn_repaints_without_another_press() {
        let mut retry = RepaintRetry::new();
        // The turn before it settled normally, which is the ordinary state a
        // reader arrives in.
        retry.settled();

        assert!(
            retry.failed(),
            "the reader is looking at the page before this one; nothing else redraws it"
        );
    }

    #[test]
    fn a_failed_repaint_is_not_retried_again() {
        // A panel that fails the retry is not coming back this cycle. Repainting
        // into it on every failure would spend the display task and the battery
        // in a loop the reader cannot interrupt.
        let mut retry = RepaintRetry::new();
        assert!(retry.failed());
        assert!(!retry.failed());
        assert!(!retry.failed());
    }

    #[test]
    fn a_frame_that_reaches_the_panel_restores_the_retry() {
        // The budget is per display cycle, not per boot: a failure a hundred
        // page turns later is a fresh one and owes the reader the same repaint.
        let mut retry = RepaintRetry::new();
        assert!(retry.failed());
        assert!(!retry.failed());

        retry.settled();

        assert!(
            retry.failed(),
            "the next cycle's failure gets its own retry"
        );
    }

    #[test]
    fn every_blocker_holds_the_press_on_its_own() {
        for blocker in [
            SleepBlockers {
                open_unresolved: true,
                ..NOTHING_OWED
            },
            SleepBlockers {
                parked_storage: true,
                ..NOTHING_OWED
            },
            SleepBlockers {
                awaiting_open_frame: true,
                ..NOTHING_OWED
            },
        ] {
            let mut gate = SleepGate::new();
            assert!(!gate.press(blocker), "{blocker:?} must hold the press");
            assert!(!gate.release(blocker));
            assert!(gate.release(NOTHING_OWED));
        }
    }

    #[test]
    fn frontlight_survives_full_parked_queue_and_coalesces_latest_value() {
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        let extend = extend_section_command(&reader, 0, 1);
        let progress = progress_for(0, 120);
        assert_eq!(
            parked.dispatch(extend, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(progress, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(parked.len(), PARKED_STORAGE_SLOTS);

        let first = StorageCommand::StoreFrontlight(SavedLight {
            brightness: 25,
            warmth: 0,
            auto_warmth: AutoWarmth::OFF,
        });
        let newest = StorageCommand::StoreFrontlight(SavedLight {
            brightness: 75,
            warmth: 50,
            auto_warmth: AutoWarmth::OFF,
        });
        assert_eq!(
            parked.dispatch(first, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(newest, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(parked.len(), PARKED_STORAGE_SLOTS + 1);
        assert!(!parked.is_empty());

        // Keep reader commands in order; do not write the obsolete light value.
        assert_eq!(parked.pop_front(), Some(extend));
        assert_eq!(parked.pop_front(), Some(progress));
        assert_eq!(parked.front(), Some(newest));
        assert_eq!(parked.pop_front(), Some(newest));
        assert!(parked.is_empty());
    }

    #[test]
    fn pending_frontlight_does_not_displace_a_book_open_or_release_sleep_gate() {
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        let change = StorageCommand::StoreFrontlight(SavedLight {
            brightness: 100,
            warmth: 75,
            auto_warmth: AutoWarmth::OFF,
        });
        assert_eq!(
            parked.dispatch(change, full_channel),
            StorageDispatch::Parked
        );

        let open = open_closing(&reader, &reading(1, 0, 0));
        assert_eq!(parked.dispatch(open, full_channel), StorageDispatch::Parked);
        assert_eq!(parked.front(), Some(open));
        assert_eq!(parked.pop_front(), Some(open));
        assert_eq!(parked.pop_front(), Some(change));
        assert!(parked.is_empty());
    }

    #[test]
    fn a_saturated_queue_still_takes_the_open() {
        // Both slots spoken for: a navigation command and a progress record
        // for the book being read, which is the state a busy storage task
        // leaves behind after a page turn against a full channel.
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        assert_eq!(
            parked.dispatch(extend_section_command(&reader, 0, 1), full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(progress_for(0, 120), full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(parked.len(), PARKED_STORAGE_SLOTS);

        // Selecting another book must not be the thing that gets dropped: it
        // carries the departing book's only close-out record, and the app arms
        // an input lock waiting on the event it produces.
        let open = open_closing(&reader, &reading(1, 0, 0));
        assert_eq!(parked.dispatch(open, full_channel), StorageDispatch::Parked);

        // The progress record gave up its slot, not the extend that came first
        // and not the open. Nothing is lost: the open carries book 0's page.
        let drained = [parked.pop_front(), parked.pop_front(), parked.pop_front()];
        assert!(
            matches!(drained[0], Some(StorageCommand::ExtendSection { .. })),
            "arrival order must hold, got {:?}",
            drained[0]
        );
        assert_eq!(drained[1], Some(open));
        assert_eq!(drained[2], None);
    }

    #[test]
    fn an_open_with_nothing_to_displace_is_refused_not_dropped() {
        // Two navigation commands, neither of them redundant. There is no safe
        // room to make, so the queue has to say so rather than quietly bin the
        // open and leave the app waiting for an event that cannot come.
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        assert_eq!(
            parked.dispatch(extend_section_command(&reader, 0, 1), full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(
                StorageCommand::LoadChapters {
                    request_id: 2,
                    book_id: reader.book_id,
                    index: 0,
                    catalog_epoch: None,
                },
                full_channel
            ),
            StorageDispatch::Parked
        );

        let open = open_closing(&reader, &reading(1, 0, 0));
        assert_eq!(
            parked.dispatch(open, full_channel),
            StorageDispatch::Rejected
        );
        assert_eq!(parked.len(), PARKED_STORAGE_SLOTS);
    }

    #[test]
    fn a_refused_open_leaves_the_reader_where_it_was() {
        // What the app task does with a Rejected open: the state has already
        // moved to the new book, and putting it back is what keeps input alive
        // instead of locked behind an open that never happened.
        let before = reading(0, 4, 120);
        let committed = reading(1, 0, 0);
        let recovered = committed.restore_after_failed_open(before.open_rollback());

        assert_eq!(recovered.book_id, before.book_id);
        assert_eq!(recovered.page, 120);
        // Nothing left to persist, so no progress record names the book the
        // reader never reached.
        assert_eq!(recovered.persisted(), before.persisted());
    }

    #[test]
    fn a_progress_record_for_another_book_is_never_displaced() {
        // Only the departing book's own record is subsumed by the open. A
        // record for any other book is still the only copy of that page.
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        assert_eq!(
            parked.dispatch(progress_for(2, 77), full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(extend_section_command(&reader, 0, 1), full_channel),
            StorageDispatch::Parked
        );

        let open = open_closing(&reader, &reading(1, 0, 0));
        assert_eq!(
            parked.dispatch(open, full_channel),
            StorageDispatch::Rejected
        );
        assert_eq!(parked.pop_front(), Some(progress_for(2, 77)));
    }

    #[test]
    fn a_newer_extend_takes_the_place_of_a_parked_one() {
        // The X3 bench case: an extend and a progress record parked behind a
        // busy storage task, then the extend for the page on screen. It used
        // to be refused, and that page never loaded.
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        let stale = extend_section_command(&reader, 0, 7);
        assert_eq!(
            parked.dispatch(stale, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(progress_for(0, 121), full_channel),
            StorageDispatch::Parked
        );
        let latest = extend_section_command(&reading(0, 4, 122), 0, 8);
        assert_eq!(
            parked.dispatch(latest, full_channel),
            StorageDispatch::Parked
        );
        // The progress record keeps its place ahead of the newer extend.
        assert_eq!(parked.pop_front(), Some(progress_for(0, 121)));
        assert_eq!(parked.pop_front(), Some(latest));
        assert_eq!(parked.pop_front(), None);

        // Another book's extend is not superseded.
        let mut parked = ParkedStorage::new();
        let other = extend_section_command(&reading(1, 0, 3), 1, 9);
        assert_eq!(
            parked.dispatch(other, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(latest, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(parked.len(), 2);
    }

    #[test]
    fn an_empty_queue_sends_straight_through() {
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        assert_eq!(
            parked.dispatch(extend_section_command(&reader, 0, 1), |_| true),
            StorageDispatch::Sent
        );
        assert!(parked.is_empty());
    }

    #[test]
    fn nothing_overtakes_a_parked_command() {
        // The channel frees up while something is parked. The next command
        // still queues behind it: the storage task applies what it receives in
        // order, and a progress record that landed after a later open would
        // point the global state file back at the book just left.
        let mut parked = ParkedStorage::new();
        let reader = reading(0, 4, 120);
        let extend = extend_section_command(&reader, 0, 1);
        assert_eq!(
            parked.dispatch(extend, full_channel),
            StorageDispatch::Parked
        );
        assert_eq!(
            parked.dispatch(progress_for(0, 121), |_| true),
            StorageDispatch::Parked
        );
        assert_eq!(parked.pop_front(), Some(extend));
    }

    #[test]
    fn a_book_change_carries_the_departing_position_in_its_open() {
        let previous = reading(0, 4, 120);
        let next = reading(1, 0, 0);

        let command = storage_command_for_transition(&previous, &next, 7)
            .expect("a book change owes an open");

        match command {
            StorageCommand::OpenBook {
                book_id,
                index,
                previous: Some(departing),
                ..
            } => {
                assert_eq!(book_id, ReaderSource::sd(1).book_id());
                assert_eq!(index, 1);
                // The page the reader actually left, not the one it is going
                // to: writing the arriving book's state here is what used to
                // erase its saved position.
                assert_eq!(departing.book_id, ReaderSource::sd(0).book_id());
                assert_eq!(departing.chapter, 4);
                assert_eq!(departing.screen, 120);
            }
            other => panic!("expected an open closing out the old book, got {other:?}"),
        }
    }

    #[test]
    fn staying_in_one_book_owes_no_departing_position() {
        let previous = reading(0, 4, 120);
        let mut next = previous;
        next.page = 121;

        let command = storage_command_for_transition(&previous, &next, 7);
        assert!(
            matches!(command, Some(StorageCommand::ExtendSection { .. })),
            "a page turn extends the loaded section, got {command:?}"
        );

        // Re-entering a book that never changed opens without closing anything
        // out, so nothing else is written on the way in.
        let mut from_home = reading(0, 4, 120);
        from_home.view = AppView::Home;
        assert!(matches!(
            storage_command_for_transition(&from_home, &previous, 7),
            Some(StorageCommand::OpenBook { previous: None, .. })
        ));
    }

    #[test]
    fn a_resumed_open_lands_the_reader_in_one_event() {
        // The book was chosen from the shelf, so the app starts it at page 0
        // and the storage task resolves the real position from the card.
        let state = reading(1, 0, 0);
        let landed = state.apply_library_event(CTX, loaded(state.book_id, Some(184)));

        assert_eq!(landed.page, 184);
        assert_eq!(landed.chapter, 3);
        // One event carried both the book's shape and where to be in it, so
        // there is no second update for the app to render a stale page from.
        assert_eq!(landed.sd_page_count, 500);
    }

    #[test]
    fn a_load_without_a_position_leaves_the_reader_where_it_is() {
        // An extend answering an in-flight request must not drag the reader
        // back to the page that request was issued for.
        let state = reading(1, 3, 260);
        let landed = state.apply_library_event(CTX, loaded(state.book_id, None));

        assert_eq!(landed.page, 260);
    }

    #[test]
    fn a_load_position_is_clamped_to_the_book_it_describes() {
        let state = reading(1, 0, 0);
        let landed = state.apply_library_event(CTX, loaded(state.book_id, Some(9_000)));

        assert_eq!(landed.page, 499);
    }

    #[test]
    fn an_aborted_open_puts_the_reader_back_on_the_book_it_left() {
        let before = reading(0, 4, 120);
        let rollback = before.open_rollback();

        // The app has already moved to the new book by the time the storage
        // task refuses the switch.
        let committed = reading(1, 0, 0);
        let recovered = committed.restore_after_failed_open(rollback);

        assert_eq!(recovered.book_id, ReaderSource::sd(0).book_id());
        assert_eq!(recovered.chapter, 4);
        assert_eq!(recovered.page, 120);
        assert_eq!(recovered.view, AppView::Reading);
    }

    /// Boot takes its page off the card, so the first open resolves the stored
    /// place rather than trusting the number. The lowest of every setting
    /// packs to a stamp of zero, so a zero meaning "unstamped" would read as
    /// counted under exactly those settings, and a reader on them would reboot
    /// to the page mirror instead of where they were.
    #[test]
    fn a_boot_resolves_its_place_even_on_the_settings_that_pack_to_zero() {
        let state = ReaderState::boot();
        assert_eq!(state.page_layout, None, "boot counted no page");

        let restored = state.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(2).book_id(),
                catalog_epoch: 0,
                chapter: 13,
                page: 302,
                page_count: 400,
                reading_orientation: DisplayOrientation::LandscapeButtonsBottom as u8,
                refresh_policy: RefreshPolicy::FullOnWake as u8,
                font_size: FontSize::Small as u8,
                line_spacing: LineSpacing::Compact as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(
            restored.layout_stamp(),
            0,
            "the fixture needs the settings whose stamp is zero"
        );
        assert_eq!(
            restored.page_layout, None,
            "and the restore adopts a page it did not count"
        );

        match open_book_command(&restored, 2, 1, None, None, None) {
            StorageCommand::OpenBook { resolve_place, .. } => assert!(
                resolve_place,
                "the page came off the card, so the place decides where to open"
            ),
            other => panic!("expected an open, got {other:?}"),
        }
    }

    /// The stamp says whether the page in hand still describes a pagination
    /// that exists, so it tracks what pagination depends on: the page box.
    /// Both landscapes share one box and both portraits the other. A stamp
    /// that moved when the device was turned around would send the next open
    /// to the stored place instead, which is the last place saved rather than
    /// the page the reader is on, so a turn inside the save interval would
    /// cost them the pages since.
    #[test]
    fn turning_the_device_around_keeps_the_page_it_was_counted_under() {
        let mut state = reading(2, 0, 40);

        state.orientation = DisplayOrientation::PortraitButtonsLeft;
        state.stamp_page_layout();
        state.orientation = DisplayOrientation::PortraitButtonsRight;
        assert_eq!(
            state.page_layout,
            Some(state.layout_stamp()),
            "both portraits paginate into the same box"
        );

        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.stamp_page_layout();
        state.orientation = DisplayOrientation::LandscapeButtonsTop;
        assert_eq!(
            state.page_layout,
            Some(state.layout_stamp()),
            "and so do both landscapes"
        );

        // The box itself changing is the thing the stamp is for.
        state.orientation = DisplayOrientation::PortraitButtonsLeft;
        assert_ne!(
            state.page_layout,
            Some(state.layout_stamp()),
            "landscape to portrait moves every page boundary"
        );

        // And the stamp agrees with what the open tells storage.
        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
        ] {
            state.orientation = orientation;
            state.stamp_page_layout();
            let portrait_bit = (state.page_layout.expect("just stamped") >> 11) & 1 == 1;
            assert_eq!(
                portrait_bit,
                is_portrait(orientation),
                "the stamp and the open's portrait field are one answer"
            );
        }
    }

    /// Who owes a progress record: whoever decided where the reader lands.
    /// Asking instead whether the open carried a departing book, or whether
    /// the book changed, answers a neighboring question and gets the cases
    /// below wrong.
    #[test]
    fn only_a_move_the_app_decided_owes_a_progress_record() {
        let reading_a = reading(1, 3, 88);
        let turned = reading(1, 3, 89);
        let arriving = reading(2, 0, 0);
        let extend = extend_section_command(&turned, 1, 1);
        let open = open_book_command(&arriving, 2, 1, Some(reading_a.persisted()), None, None);
        let jump = StorageCommand::JumpChapter {
            request_id: 1,
            book_id: reading_a.book_id,
            index: 1,
            catalog_epoch: None,
            chapter: 7,
            origin_chapter: reading_a.chapter,
            origin_page: reading_a.page,
            type_settings: reading_a.type_settings(),
            portrait: is_portrait(reading_a.orientation),
        };

        // The app turned a page and told storage to fetch it. It knows where
        // the reader is.
        assert!(progress_owed(&reading_a, &turned, Some(&extend)));
        assert!(progress_owed(&reading_a, &turned, None));

        // Nothing moved.
        assert!(!progress_owed(&reading_a, &reading_a, None));

        // A switch. The open closes out the book being left and reports where
        // the arriving one landed.
        assert!(!progress_owed(&reading_a, &arriving, Some(&open)));

        // The same book, selected again from the Library. The row-open path
        // resets the page to zero and asks storage to resume it, so the page
        // in hand is provisional and writing it would overwrite the place the
        // open is about to resolve.
        let reselected = reading(1, 0, 0);
        let reopen = open_book_command(&reselected, 1, 1, None, None, None);
        assert!(
            !progress_owed(&reading_a, &reselected, Some(&reopen)),
            "an open owns its landing whether or not the book changed"
        );

        // And a chapter jump, which storage resolves against the on-disk TOC.
        let jumped = ReaderState {
            chapter: 7,
            ..reading_a
        };
        assert!(
            !progress_owed(&reading_a, &jumped, Some(&jump)),
            "a jump owns its landing too"
        );

        // A rollback: the book changed and nothing was dispatched.
        assert!(!progress_owed(&arriving, &reading_a, None));

        // And a book that could not be read holds no page worth keeping.
        let unreadable = reading_a.apply_library_event(
            CTX,
            LibraryEvent::BookOpenUnreadable {
                book_id: reading_a.book_id,
                request_tag: 0,
            },
        );
        let deeper = ReaderState {
            page: 99,
            ..unreadable
        };
        assert!(!progress_owed(&unreadable, &deeper, None));
    }

    /// Transition logic interprets a rollback as a book switch; the app task
    /// must bypass it when applying rollbacks to avoid overwriting state.
    #[test]
    fn a_rollback_read_as_a_switch_would_close_out_the_book_that_failed() {
        // Selecting book 2 put the app on it at page zero; the open was
        // refused and the rollback puts book 1 back at page 88.
        let failed = reading(2, 0, 0);
        let restored = reading(1, 3, 88);

        match storage_command_for_transition(&failed, &restored, 1) {
            Some(StorageCommand::OpenBook {
                book_id, previous, ..
            }) => {
                assert_eq!(
                    book_id, restored.book_id,
                    "an open for the book coming back"
                );
                let departing = previous.expect("and a close-out for the one it left");
                assert_eq!(departing.book_id, failed.book_id);
                assert_eq!(
                    departing.screen, 0,
                    "at a page nothing ever loaded, over whatever that book really had"
                );
            }
            other => panic!("expected an open, got {other:?}"),
        }
    }

    /// A refused open restores the prior layout stamp alongside the page.
    #[test]
    fn an_aborted_open_puts_back_the_layout_the_page_was_counted_under() {
        // Book A, read at page 120 under settings the reader has since left.
        let mut before = reading(0, 4, 120);
        before.stamp_page_layout();
        before.font_size = FontSize::Large;
        assert_ne!(
            before.page_layout,
            Some(before.layout_stamp()),
            "the fixture needs a page the current layout did not count"
        );
        let rollback = before.open_rollback();

        // Book B is selected, which stamps page zero with the layout in hand,
        // and the storage task refuses the switch.
        let mut committed = reading(1, 0, 0);
        committed.font_size = FontSize::Large;
        committed.stamp_page_layout();
        let recovered = committed.restore_after_failed_open(rollback);

        assert_eq!(recovered.page, 120);
        assert_eq!(
            recovered.page_layout, before.page_layout,
            "the page came back, so the layout that counted it has to as well"
        );
        assert_ne!(
            recovered.page_layout,
            Some(recovered.layout_stamp()),
            "and the next open of this book resolves the place rather than \
             trusting the number"
        );
    }

    #[test]
    fn an_aborted_open_leaves_the_reader_able_to_turn_the_page() {
        // Selecting a book from the shelf resets the reader's idea of how long
        // the book is, because the new one has not been measured yet. Nothing
        // reloads the old book when the switch is refused, so a rollback that
        // restored only the page would leave the reader on page 120 of a book
        // the reducer thinks is one page long -- and the next page turn clamps
        // to sd_page_count - 1, putting them at the start and persisting it.
        let before = reading(0, 4, 120);
        let rollback = before.open_rollback();

        let mut committed = ReaderState::boot();
        committed.view = AppView::Library;
        committed.library_count = 4;
        committed.selection = 1;
        let committed = press(committed, Button::Confirm);
        assert_eq!(committed.sd_page_count, 0, "the shelf resets the bounds");
        assert_eq!(committed.sd_total_pages, 0);

        let recovered = committed.restore_after_failed_open(rollback);
        assert_eq!(recovered.sd_page_count, before.sd_page_count);
        assert_eq!(recovered.sd_total_pages, before.sd_total_pages);
        assert_eq!(recovered.sd_chapter_count, before.sd_chapter_count);

        let turned = press(recovered, Button::Next);
        assert_eq!(turned.page, 121, "the reader must keep reading forward");
    }

    #[test]
    fn the_open_transaction_never_leaves_a_book_half_switched() {
        // Losing the departing page means the switch does not happen at all,
        // so that page is still the reader's and still owed to the card.
        assert_eq!(
            book_open_outcome(false, false),
            BookOpenOutcome::KeptBookPositionUnwritten
        );
        assert!(!book_open_outcome(false, false).book_changed());

        // Open and readable, pointer not yet moved. The reader is in the new
        // book; only a reboot before the retry goes back to the old one.
        assert_eq!(
            book_open_outcome(true, false),
            BookOpenOutcome::OpenedPointerOwed
        );
        assert!(book_open_outcome(true, false).book_changed());

        assert_eq!(book_open_outcome(true, true), BookOpenOutcome::Opened);
        assert!(book_open_outcome(true, true).book_changed());
    }

    #[test]
    fn closing_out_a_book_does_not_widen_the_storage_command() {
        // `OpenBook` now carries a `PersistedAppState`, but the enum is sized
        // by `StoreWifiCredentials` (a 32-byte SSID and a 64-byte password),
        // which is still far wider. Folding the departing state into the open
        // therefore costs the four-deep command channel nothing at all — the
        // separate command it replaced was the same 100 bytes.
        assert_eq!(core::mem::size_of::<StorageCommand>(), 100);
    }

    #[test]
    fn stamping_the_render_request_costs_one_word() {
        // `requested_at_ms` is what lets the bench pair a press against the
        // frame that could reflect it. It is a `u64` to match every other
        // logged timestamp; measured, that is 108 -> 112 bytes with no
        // alignment padding, so the four-deep DISPLAY_COMMANDS channel pays
        // 16 bytes and the planner's stored request four. Recorded because
        // `.bss` trades one-for-one against the main stack region on this
        // target, so a struct in a channel is never free.
        //
        // 112 -> 120 when the portal SSID joined the PSK in
        // `SyncStatus::PortalUp`: three bytes of payload landing either side
        // of an alignment boundary, so the channel pays 32 and the planner 8.
        // Storing the three MAC bytes rather than the sixteen-character name
        // is what keeps it to that -- the finished string would have cost 16
        // and 64 (see `PortalSsid`).
        //
        // 120 -> 128 when chapters_expanded (Option<u16>) joined RenderRequest
        // to pass the currently expanded chapter to the renderer. Across the
        // four-deep DISPLAY_COMMANDS channel (32 bytes) and the planner's
        // stored request (8 bytes), this costs 40 bytes of BSS.
        // In LibraryEvent::Loaded, chapter_subsections is a 1024-bit mask (128 bytes)
        // covering chapters up to MAX_SD_CHAPTER_SUBSECTIONS (matching MAX_SPINE_ITEMS).
        // Removing the inline Library variant from DisplayEvent recovers ~2.5 KB of
        // static DRAM across the DISPLAY_EVENTS channel, leaving ample headroom
        // for the X3's 27 KiB main-stack budget.
        // Removing the four unused u16 input fields and the eight-byte dirty
        // rectangle brings the request back down to 112 bytes on C3.
        //
        // Under `touch-ui` (S3), adding `input_model: UiInputModel` and
        // `touch_viewport_start: u16` increases `RenderRequest` by one 8-byte
        // alignment word (112 -> 120 bytes), while keeping C3 at 112 bytes.
        //
        // The one byte of `margins` starts a new word on both: 112 -> 120 on
        // C3 and 120 -> 128 under `touch-ui`. The channel pays 32 bytes and
        // the planner 8.
        //
        // `font_pack` takes one of the spare bytes in that word. Under
        // `touch-ui` the clock, its two-byte draft and the clock format fill
        // the rest of it, so the next field starts a new word.
        #[cfg(not(feature = "touch-ui"))]
        assert_eq!(core::mem::size_of::<RenderRequest>(), 120);
        #[cfg(feature = "touch-ui")]
        assert_eq!(core::mem::size_of::<RenderRequest>(), 128);
        assert!(
            core::mem::size_of::<PersistedAppState>() < core::mem::size_of::<WifiCredentials>(),
            "the departing state has outgrown the credentials variant",
        );
    }

    #[test]
    fn home_navigation_opens_primary_views() {
        assert_eq!(
            press(ReaderState::boot(), Button::Confirm).view,
            AppView::Reading
        );
        assert_eq!(
            press(ReaderState::boot(), Button::Back).view,
            AppView::Library
        );
        assert_eq!(
            press(ReaderState::boot(), Button::Previous).view,
            AppView::Wireless
        );
        assert_eq!(
            press(ReaderState::boot(), Button::Next).view,
            AppView::Settings
        );
    }

    fn with_saved_network(state: ReaderState) -> ReaderState {
        state.apply_sync_event(SyncEvent::NetworkSaved(
            WifiSsid::new("latent.space").unwrap(),
        ))
    }

    #[test]
    fn wireless_without_saved_network_starts_the_portal_flow() {
        let state = press(ReaderState::boot(), Button::Previous);
        assert_eq!(state.view, AppView::Wireless);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        let state = press(state, Button::Confirm);
        assert_eq!(state.sync_status, SyncStatus::Starting);
        let state = state.apply_sync_event(SyncEvent::PortalUp(
            PortalPsk::EMULATOR_DEMO,
            PortalSsid::EMULATOR_DEMO,
        ));
        assert_eq!(
            state.sync_status,
            SyncStatus::PortalUp(PortalPsk::EMULATOR_DEMO, PortalSsid::EMULATOR_DEMO)
        );
        // Confirm is inert while the portal serves.
        let state = press(state, Button::Confirm);
        assert_eq!(
            state.sync_status,
            SyncStatus::PortalUp(PortalPsk::EMULATOR_DEMO, PortalSsid::EMULATOR_DEMO)
        );
        let state = state.apply_sync_event(SyncEvent::CredentialsSaved(
            WifiSsid::new("latent.space").unwrap(),
        ));
        assert_eq!(state.sync_status, SyncStatus::CredentialsSaved);
        // The portal's capture names the network for the rest of the boot.
        assert_eq!(state.wifi_ssid(), "latent.space");
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Home);
    }

    #[test]
    fn sync_serving_state_follows_connect_and_back_exits() {
        let state = with_saved_network(ReaderState::boot());
        let state = press(press(state, Button::Previous), Button::Confirm)
            .apply_sync_event(SyncEvent::Connected([192, 168, 0, 233]))
            .apply_sync_event(SyncEvent::Serving(ShelfAddress::demo([192, 168, 0, 233])));
        assert_eq!(
            state.sync_status,
            SyncStatus::Serving(ShelfAddress::demo([192, 168, 0, 233]))
        );
        // The screen labels Confirm "done" while serving, so it must exit
        // exactly like Back does (the wifi task defers the reset past any
        // in-flight transfer either way).
        let confirmed = press(state, Button::Confirm);
        assert_eq!(confirmed.view, AppView::Home);
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Home);
    }

    #[test]
    fn boot_network_probe_names_the_saved_network() {
        let state = with_saved_network(ReaderState::boot());
        assert_eq!(state.wifi_ssid(), "latent.space");
        let state = press(state, Button::Previous);
        assert_eq!(state.view, AppView::Wireless);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn boot_network_probe_upgrades_an_open_wireless_screen() {
        // The probe races screen entry only when the user opens Wireless
        // within the first seconds of boot; the screen upgrades in place.
        let state = press(ReaderState::boot(), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        let state = with_saved_network(state);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn forget_needs_its_confirm_and_clears_the_network() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        let state = press(state, Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::ForgetPending);
        // Back cancels without leaving the screen or the network.
        let cancelled = press(state, Button::Back);
        assert_eq!(cancelled.view, AppView::Wireless);
        assert_eq!(cancelled.sync_status, SyncStatus::Idle);
        assert!(cancelled.wifi_network_saved());
        // Confirm forgets: the screen falls back to the set-up offer.
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Wireless);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        assert!(!state.wifi_network_saved());
    }

    /// A reader parked on a Library row, as if it had scanned real books.
    /// At the library root with `count` rows, all of them books: the shape a
    /// card with no folders on it has, and the one every test here predates
    /// folders by assuming.
    fn in_library(selection: u16, count: u16) -> ReaderState {
        let mut state = ReaderState::boot();
        state.view = AppView::Library;
        state.library_count = count;
        state.library_books = count;
        state.catalog_epoch = EPOCH;
        state.library_browse_epoch = EPOCH;
        state.selection = selection;
        state
    }

    /// The same, one folder down, with `books` of the rows being books and
    /// the rest folders below them.
    fn in_folder(selection: u16, books: u16, folders: u16) -> ReaderState {
        let mut state = in_library(selection, books + folders);
        state.library_books = books;
        state.library_depth = 1;
        state
    }

    fn repeat(state: ReaderState, button: Button) -> ReaderState {
        state.apply_input(
            CTX,
            InputEvent::ButtonRepeat {
                button,
                battery_percent: state.battery_percent,
            },
        )
    }

    #[test]
    fn bezel_library_repeats_follow_mapped_keys_and_stop_on_terminal_pages() {
        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
        ] {
            for front_buttons in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
                let rows = library_visible_rows(is_portrait(orientation)) as u16;
                let mut state = in_library(rows - 2, 2 * rows + 2);
                state.orientation = orientation;
                state.front_buttons = front_buttons;
                let key = |action| {
                    physical_key_for(AppView::Library, orientation, front_buttons, action).unwrap()
                };
                let next = key(Button::Next);
                let previous = key(Button::Previous);

                let state = press(state, next);
                assert_eq!(state.selection, rows - 1);
                let state = repeat(state, next);
                assert_eq!(state.selection, 2 * rows - 1);
                let end = repeat(state, next);
                assert_eq!(end.selection, 2 * rows + 1);
                assert_eq!(repeat(end, next), end);
                let start = press(end, next);
                assert_eq!(start.selection, 0);
                assert_eq!(repeat(start, previous), start);
                assert_eq!(press(start, previous).selection, end.selection);

                let sheet = press(state, key(Button::PagePrevious));
                assert_eq!(
                    sheet.library_menu,
                    LibraryMenu::Sheet {
                        row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
                    }
                );
                assert_eq!(repeat(sheet, key(Button::PagePrevious)), sheet);
                assert_eq!(repeat(sheet, key(Button::Confirm)), sheet);
                assert_eq!(
                    repeat(sheet, next).library_menu,
                    LibraryMenu::Sheet { row: 0 }
                );
                assert_eq!(repeat(sheet, next).selection, state.selection);
            }
        }
    }

    #[test]
    fn bezel_repeat_uses_visible_chapter_ordinals_and_respects_expansion() {
        let mut state = reading(0, 0, 0);
        state.view = AppView::Chapters;
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.sd_chapter_count = 217;
        for index in 0..usize::from(state.sd_chapter_count) {
            if index % 18 != 0 {
                state.sd_chapter_subsections[index / 8] |= 1 << (index % 8);
            }
        }

        state.selection = 36;
        let moved = repeat(state, Button::Next);
        assert_eq!(moved.selection, 198);
        assert_eq!(repeat(moved, Button::PageNext), moved);
        assert_eq!(repeat(moved, Button::Previous).selection, 36);

        state.selection = 144;
        let end = repeat(state, Button::PageNext);
        assert_eq!(end.selection, 216);
        assert_eq!(press(end, Button::Next).selection, 0);

        state.selection = 0;
        let expanded = press(state, Button::PagePrevious);
        assert_eq!(expanded.chapters_expanded, Some(0));
        assert_eq!(repeat(expanded, Button::PagePrevious), expanded);
        let subsection = press(expanded, Button::Next);
        assert_eq!(subsection.selection, 1);
        let moved = repeat(subsection, Button::Next);
        assert_eq!(moved.selection, 10);
        let collapsed = press(moved, Button::PagePrevious);
        assert_eq!(collapsed.selection, 0);
        assert_eq!(collapsed.chapters_expanded, None);

        let reading = reading(0, 0, 10);
        assert_eq!(repeat(reading, Button::PageNext).page, 11);
    }

    #[test]
    fn bezel_library_repeat_waits_for_folder_return() {
        let state = in_folder(3, 20, 0);
        let leaving = press(state, Button::Back);
        assert_eq!(repeat(leaving, Button::Next), leaving);
        let returned = leaving.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(1),
                browse_epoch: EPOCH + 1,
                depth: 0,
                count: 40,
                books: 20,
                selection: 19,
            },
        );
        assert_eq!(returned.selection, 19);
        assert_eq!(repeat(returned, Button::Next).selection, 29);
    }

    const CLEAR: LibraryAction = LibraryAction::ClearCache;
    /// A catalog epoch that is deliberately not the boot default, so a
    /// command that forgot to carry one shows up as a mismatch.
    const EPOCH: u32 = 7;

    /// The id of the action `state` is waiting on.
    fn outstanding(state: ReaderState) -> u32 {
        match state.library_menu {
            LibraryMenu::Busy { request_id, .. } => request_id,
            other => panic!("no action in flight: {other:?}"),
        }
    }

    #[test]
    fn library_sheet_opens_picks_and_settles() {
        let state = press(in_library(1, 4), Button::PagePrevious);
        assert_eq!(
            state.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
        assert_eq!(state.selection, 1, "opening must not move the cursor");

        // Confirm on the explicitly selected Clear cache row executes —
        // the sheet was the deliberate step; recoverable actions ask no
        // second question.
        let selected_clear = press(state, Button::Previous);
        assert_eq!(selected_clear.library_menu, LibraryMenu::Sheet { row: 0 });
        let previous = selected_clear;
        let state = press(selected_clear, Button::Confirm);
        assert_eq!(
            state.library_menu,
            LibraryMenu::Busy {
                action: CLEAR,
                index: 1,
                request_id: 1
            }
        );
        assert_eq!(
            state.view,
            AppView::Library,
            "confirm must not open the book"
        );
        assert_eq!(
            library_action_command_for_transition(&previous, &state),
            Some(StorageCommand::ClearBookCache {
                request_id: 1,
                index: 1,
                browse_epoch: EPOCH
            })
        );

        let state = state.apply_library_event(
            CTX,
            LibraryEvent::CacheCleared {
                request_id: 1,
                ok: true,
            },
        );
        assert_eq!(
            state.library_menu,
            LibraryMenu::Done {
                action: CLEAR,
                ok: true
            }
        );
        // The next press dismisses the note and still acts.
        let state = press(state, Button::Next);
        assert_eq!(state.library_menu, LibraryMenu::None);
        assert_eq!(state.selection, 2);
    }

    #[test]
    fn book_details_open_without_storage_and_hold_the_selected_row() {
        let sheet = press(in_library(1, 4), Button::PagePrevious);
        assert_eq!(
            sheet.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
        let details = press(sheet, Button::Confirm);
        assert_eq!(details.library_menu, LibraryMenu::Details);
        assert_eq!(details.view, AppView::Library);
        assert_eq!(details.selection, 1);
        assert_eq!(details.library_request_seq, 0, "details issues no request");
        assert_eq!(
            library_action_command_for_transition(&sheet, &details),
            None
        );
        for button in [Button::Next, Button::Previous, Button::PageNext] {
            let held = press(details, button);
            assert_eq!(held.library_menu, LibraryMenu::Details);
            assert_eq!(held.selection, 1);
            assert_eq!(library_action_command_for_transition(&details, &held), None);
        }
        for button in [Button::Back, Button::Confirm, Button::PagePrevious] {
            let closed = press(details, button);
            assert_eq!(closed.view, AppView::Library);
            assert_eq!(closed.selection, 1);
            assert_eq!(closed.library_menu, LibraryMenu::None);
            assert_eq!(
                library_action_command_for_transition(&details, &closed),
                None
            );
        }
        let rescanned = details.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(rescanned.library_menu, LibraryMenu::None);
    }

    #[test]
    fn unreadable_library_dismisses_stale_sheet_and_details() {
        let sheet = press(in_library(1, 4), Button::PagePrevious);
        let details = press(sheet, Button::Confirm);
        assert_eq!(details.library_menu, LibraryMenu::Details);

        for state in [sheet, details] {
            let unreadable = state.apply_library_event(
                CTX,
                LibraryEvent::LibraryUnreadable {
                    browse_epoch: EPOCH + 1,
                },
            );
            assert_eq!(unreadable.library_menu, LibraryMenu::None);
            assert_eq!(unreadable.view, AppView::Library);
            assert_eq!(unreadable.library_count, 0);
            assert_eq!(unreadable.selection, 0);
        }
    }

    #[test]
    fn library_sheet_browse_moves_its_cursor_not_the_list() {
        let sheet = press(in_library(1, 4), Button::PagePrevious);
        for button in [Button::Next, Button::Previous, Button::PageNext] {
            let moved = press(sheet, button);
            assert!(
                matches!(moved.library_menu, LibraryMenu::Sheet { .. }),
                "{button:?} must stay on the sheet"
            );
            assert_eq!(moved.selection, 1, "{button:?} must not move the list");
        }
        // Back and the summoning key dismiss without acting.
        for button in [Button::Back, Button::PagePrevious] {
            let dismissed = press(sheet, button);
            assert_eq!(dismissed.library_menu, LibraryMenu::None);
            assert_eq!(
                dismissed.view,
                AppView::Library,
                "{button:?} must only dismiss"
            );
            assert_eq!(dismissed.selection, 1);
        }
    }

    #[test]
    fn library_sheet_dismissal_emits_nothing() {
        let sheet = press(in_library(1, 4), Button::PagePrevious);
        for button in [Button::Back, Button::PagePrevious] {
            let dismissed = press(sheet, button);
            assert_eq!(dismissed.library_menu, LibraryMenu::None);
            assert_eq!(
                library_action_command_for_transition(&sheet, &dismissed),
                None,
                "{button:?} must not owe storage anything"
            );
        }
        // Moving the sheet cursor owes nothing either.
        let moved = press(sheet, Button::Next);
        assert_eq!(library_action_command_for_transition(&sheet, &moved), None);
    }

    #[test]
    fn library_sheet_never_opens_off_the_catalog() {
        // The built-in fallback row has no per-book actions.
        let state = press(in_library(0, 0), Button::PagePrevious);
        assert_eq!(state.library_menu, LibraryMenu::None);
    }

    /// A folder move that was abandoned can finish after the reader reopened
    /// Library and opened the actions sheet on a row from the old folder.
    /// That sheet must not turn Confirm into a clear of the new folder's row.
    #[test]
    fn a_late_folder_move_dismisses_an_open_action_sheet() {
        let mut root = in_library(1, 2);
        root.library_books = 1; // Book at row 0, folder at row 1.
        let entering = press(root, Button::Confirm);
        let request_id = entering.library_browse.request_id().expect("enter is out");
        let home = press(entering, Button::Back);
        assert_eq!(home.view, AppView::Home);
        let reopened = press(home, Button::Back);
        assert_eq!(reopened.view, AppView::Library);
        let sheet = press(reopened, Button::PagePrevious);
        assert_eq!(
            sheet.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );

        let listed = sheet.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(request_id),
                browse_epoch: EPOCH,
                depth: 1,
                count: 2,
                books: 2,
                selection: 0,
            },
        );
        assert_eq!(listed.library_menu, LibraryMenu::None);
        assert_eq!((listed.library_depth, listed.library_count), (1, 2));
        assert_eq!(
            listed.selection, sheet.selection,
            "an abandoned move has no cursor"
        );

        let confirmed = press(listed, Button::Confirm);
        assert!(matches!(
            confirmed.library_browse,
            LibraryBrowse::Choosing { .. }
        ));
        assert_eq!(
            library_action_command_for_transition(&listed, &confirmed),
            None,
            "Confirm must not clear a book from the new folder"
        );
    }

    /// A rescan's Scanned notice can be dropped; its required relist still
    /// replaces rows and must invalidate an action sheet from the old list.
    #[test]
    fn an_unsolicited_relist_also_dismisses_an_open_action_sheet() {
        let sheet = press(in_library(0, 2), Button::PagePrevious);
        let listed = sheet.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH + 1,
                depth: 0,
                count: 2,
                books: 2,
                selection: 0,
            },
        );
        assert_eq!(listed.library_menu, LibraryMenu::None);
        assert_eq!(listed.library_browse_epoch, EPOCH + 1);
        let confirmed = press(listed, Button::Confirm);
        assert_eq!(
            library_action_command_for_transition(&listed, &confirmed),
            None
        );
    }

    #[test]
    fn library_sheet_does_not_survive_scans_or_leaving() {
        let sheet = press(in_library(1, 4), Button::PagePrevious);
        let state = sheet.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(
            state.library_menu,
            LibraryMenu::None,
            "a rescan may reorder rows; the sheet must not carry over"
        );
        assert_eq!(
            state.catalog_epoch,
            EPOCH + 1,
            "the list now belongs to the new catalog"
        );

        // Leaving the screen while the clear is in flight drops the claim to
        // the answer: a late settle event shows no note.
        let busy = press(press(sheet, Button::Previous), Button::Confirm);
        assert_eq!(
            busy.library_menu,
            LibraryMenu::Busy {
                action: CLEAR,
                index: 1,
                request_id: 1
            }
        );
        let away = press(busy, Button::Back);
        assert_ne!(away.view, AppView::Library);
        assert_eq!(away.library_menu, LibraryMenu::None);
        let settled = away.apply_library_event(
            CTX,
            LibraryEvent::CacheCleared {
                request_id: 1,
                ok: true,
            },
        );
        assert_eq!(settled.library_menu, LibraryMenu::None);
    }

    #[test]
    fn clear_cache_failure_shows_the_failed_note() {
        let busy = press(
            press(
                press(in_library(2, 4), Button::PagePrevious),
                Button::Previous,
            ),
            Button::Confirm,
        );
        let state = busy.apply_library_event(
            CTX,
            LibraryEvent::CacheCleared {
                request_id: outstanding(busy),
                ok: false,
            },
        );
        assert_eq!(
            state.library_menu,
            LibraryMenu::Done {
                action: CLEAR,
                ok: false
            }
        );
    }

    /// A rescan dismisses the sheet but not the wait, and the asymmetry is
    /// deliberate: the sheet is a question that a reordered list invalidates,
    /// while the wait belongs to a command already handed over. Dropping it
    /// would leave the answer with nothing to settle. The answer is a refusal
    /// here — the storage task compares the command's epoch against the
    /// catalog it now holds and will not delete against a stale row — and the
    /// note has to report that, not silently vanish.
    #[test]
    fn a_rescan_keeps_the_wait_it_cannot_cancel() {
        let busy = press(
            press(
                press(in_library(1, 4), Button::PagePrevious),
                Button::Previous,
            ),
            Button::Confirm,
        );
        let request_id = outstanding(busy);

        let rescanned = busy.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(
            rescanned.library_menu, busy.library_menu,
            "the command is already out; the wait must survive to receive it"
        );
        assert_eq!(rescanned.catalog_epoch, EPOCH + 1);

        // The storage task refused the now-stale row, and the note says so.
        let settled = rescanned.apply_library_event(
            CTX,
            LibraryEvent::CacheCleared {
                request_id,
                ok: false,
            },
        );
        assert_eq!(
            settled.library_menu,
            LibraryMenu::Done {
                action: CLEAR,
                ok: false
            }
        );
    }

    /// While the storage task is deleting a row's cache, the list under it is
    /// frozen: nothing may start a second action, open the book being worked
    /// on, or walk the cursor off the row the note is about.
    #[test]
    fn library_busy_freezes_the_list() {
        let busy = press(
            press(
                press(in_library(1, 4), Button::PagePrevious),
                Button::Previous,
            ),
            Button::Confirm,
        );
        for button in [
            Button::Confirm,
            Button::Next,
            Button::Previous,
            Button::PageNext,
            Button::PagePrevious,
        ] {
            let pressed = press(busy, button);
            assert_eq!(
                pressed.library_menu, busy.library_menu,
                "{button:?} must not disturb the action in flight"
            );
            assert_eq!(pressed.selection, 1, "{button:?} must not move the list");
            assert_eq!(pressed.view, AppView::Library, "{button:?} must not leave");
            assert_eq!(
                library_action_command_for_transition(&busy, &pressed),
                None,
                "{button:?} must not start a second action"
            );
        }
        // Back is the way out, and leaving drops the wait.
        let away = press(busy, Button::Back);
        assert_eq!(away.view, AppView::Home);
        assert_eq!(away.library_menu, LibraryMenu::None);
    }

    /// Two clears can only ever be in flight across a visit to another screen —
    /// and the second may well be the *same row* the reader gave up on, so the
    /// row cannot tell the answers apart. Only the request id can.
    #[test]
    fn clear_cache_settles_only_its_own_request() {
        let first = press(
            press(
                press(in_library(3, 4), Button::PagePrevious),
                Button::Previous,
            ),
            Button::Confirm,
        );
        // Walk away mid-clear, come back, and clear the very same row again.
        // Home's Back key returns to the same Library selection.
        let returned = press(press(first, Button::Back), Button::Back);
        assert_eq!(returned.view, AppView::Library);
        assert_eq!(returned.selection, 3);
        let second = press(
            press(press(returned, Button::PagePrevious), Button::Previous),
            Button::Confirm,
        );
        assert_ne!(
            outstanding(second),
            outstanding(first),
            "a second pick must not reuse an outstanding id"
        );
        assert_eq!(
            second.library_menu,
            LibraryMenu::Busy {
                action: CLEAR,
                index: 3,
                request_id: outstanding(second)
            }
        );

        // The abandoned first clear lands now — a stale-epoch refusal, say.
        // It answers a command this wait never issued.
        let intruder = second.apply_library_event(
            CTX,
            LibraryEvent::CacheCleared {
                request_id: outstanding(first),
                ok: false,
            },
        );
        assert_eq!(
            intruder.library_menu, second.library_menu,
            "an abandoned clear's outcome is not this clear's answer"
        );

        let mine = intruder.apply_library_event(
            CTX,
            LibraryEvent::CacheCleared {
                request_id: outstanding(second),
                ok: true,
            },
        );
        assert_eq!(
            mine.library_menu,
            LibraryMenu::Done {
                action: CLEAR,
                ok: true
            }
        );
    }

    /// A command the storage queue refused produces no event, so the app has
    /// to settle the wait itself rather than sit on "clearing…" forever.
    #[test]
    fn rejected_library_action_settles_as_failed() {
        let busy = press(
            press(
                press(in_library(1, 4), Button::PagePrevious),
                Button::Previous,
            ),
            Button::Confirm,
        );
        let settled = busy.library_action_rejected();
        assert_eq!(
            settled.library_menu,
            LibraryMenu::Done {
                action: CLEAR,
                ok: false
            }
        );
        // Nothing in flight, nothing to settle.
        let resting = in_library(1, 4);
        assert_eq!(resting.library_action_rejected(), resting);
    }

    /// Events that release a lock the app took when it handed work over.
    fn settling_events() -> [LibraryEvent; 10] {
        [
            LibraryEvent::CacheCleared {
                request_id: 1,
                ok: true,
            },
            LibraryEvent::BookOpenFailed {
                book_id: 2,
                catalog_mismatch: false,
                catalog_epoch: None,
                request_tag: 0,
            },
            // The third way an open ends, and the one that looks droppable
            // because it carries nothing. Losing it holds the input gate and
            // the sleep block until the device reboots.
            LibraryEvent::BookOpenUnreadable {
                book_id: 2,
                request_tag: 0,
            },
            LibraryEvent::Loaded {
                book_id: 2,
                pages: 1,
                complete: true,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            },
            LibraryEvent::Restored {
                book_id: 2,
                catalog_epoch: 0,
                chapter: 0,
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
            // The browse answers. Each settles a `LibraryBrowse` wait, and a
            // dropped one leaves the Library rail held on a press nothing
            // will ever answer.
            LibraryEvent::FolderListed {
                request_id: Some(1),
                browse_epoch: EPOCH,
                depth: 1,
                count: 3,
                books: 2,
                selection: 0,
            },
            LibraryEvent::RowIsBook {
                request_id: 1,
                index: 0,
                catalog_epoch: EPOCH,
            },
            LibraryEvent::RowFailed { request_id: 1 },
            LibraryEvent::LibraryUnreadable {
                browse_epoch: EPOCH,
            },
            LibraryEvent::CustomFont {
                count: 1,
                kept: 1,
                list: 0,
            },
        ]
    }

    /// The rest: the next event or the next render makes a dropped one good.
    fn refresh_events() -> [LibraryEvent; 3] {
        [
            LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: EPOCH,
            },
            LibraryEvent::ChapterPage {
                book_id: 2,
                chapter: 0,
                page: 0,
            },
            // The pick's own answer settles its wait; this only says why
            // the wait is long.
            LibraryEvent::Rescanning { request_id: 1 },
        ]
    }

    /// Events that settle an in-flight wait must never be dropped.
    #[test]
    fn events_that_settle_a_wait_are_not_droppable() {
        for event in settling_events() {
            assert!(
                event.must_be_delivered(),
                "{event:?} releases a lock the app is holding"
            );
        }
        for event in refresh_events() {
            assert!(!event.must_be_delivered(), "{event:?} is only a refresh");
        }
    }

    /// One of the task's channels, as far as a sender can see it: push to the
    /// back, take from the front, no looking inside. Only this plumbing is
    /// modelled — the walks driven over it below are the ones the firmware
    /// runs.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Ring<T: Copy + PartialEq, const N: usize> {
        slots: [Option<T>; N],
        head: usize,
        len: usize,
    }

    type LibraryRing = Ring<LibraryEvent, LIBRARY_EVENT_SLOTS>;
    type DisplayRing = Ring<DisplayEvent, DISPLAY_EVENT_SLOTS>;

    impl<T: Copy + PartialEq, const N: usize> Ring<T, N> {
        fn new() -> Self {
            Self {
                slots: [None; N],
                head: 0,
                len: 0,
            }
        }

        fn try_send(&mut self, event: T) -> bool {
            if self.len == N {
                return false;
            }
            self.slots[(self.head + self.len) % N] = Some(event);
            self.len += 1;
            true
        }

        fn try_receive(&mut self) -> Option<T> {
            let event = self.slots[self.head].take()?;
            self.head = (self.head + 1) % N;
            self.len -= 1;
            Some(event)
        }

        /// Everything queued, front to back — the order the app would see.
        fn drained(mut self) -> [Option<T>; N] {
            let mut out = [None; N];
            for slot in out.iter_mut() {
                *slot = self.try_receive();
            }
            out
        }

        fn holds(self, event: T) -> bool {
            self.drained().contains(&Some(event))
        }
    }

    impl LibraryRing {
        fn refreshes(self) -> usize {
            self.drained()
                .iter()
                .filter(|queued| queued.is_some_and(|event| !event.must_be_delivered()))
                .count()
        }
    }

    /// The firmware's `send_required_library_event`, over the modelled ring:
    /// try the channel, then the walk, then the holder — in that order, which
    /// is the order the task uses.
    fn send_required(
        queue: &mut LibraryRing,
        holder: &mut LibraryEventHolder,
        event: LibraryEvent,
    ) {
        if queue.try_send(event) {
            return;
        }
        let mut walk = EvictionWalk::new(LIBRARY_EVENT_SLOTS);
        while !walk.exhausted() {
            let Some(head) = queue.try_receive() else {
                break;
            };
            match walk.inspect(&head) {
                EvictionStep::Discard => {
                    for _ in 0..walk.remaining() {
                        if let Some(item) = queue.try_receive() {
                            queue.try_send(item);
                        }
                    }
                    queue.try_send(event);
                    return;
                }
                EvictionStep::Requeue => {
                    queue.try_send(head);
                }
            }
        }
        if holder.hold(&event) != HoldOutcome::Held {
            // The firmware's last try at a slot that may have freed since,
            // and then the drop it reports.
            queue.try_send(event);
        }
    }

    /// The main loop's placing branch, which runs once the app has drained a
    /// slot. Only ever called where the model has made room, matching the
    /// firmware's `LIBRARY_EVENTS.send().await`.
    fn place_held(queue: &mut LibraryRing, holder: &mut LibraryEventHolder) {
        let Some(event) = holder.pending() else {
            return;
        };
        assert!(queue.try_send(event), "the placing branch waits for room");
        assert_eq!(holder.placed(), Some(event));
    }

    /// The firmware's `send_display_event`, over the modelled channel: the
    /// queue, then the holder for an acknowledgement, and the lossy path for
    /// anything else. Returns whether the event was queued outright.
    fn send_display(
        queue: &mut DisplayRing,
        holder: &mut DisplayEventHolder,
        event: DisplayEvent,
    ) -> bool {
        if queue.try_send(event) {
            return true;
        }
        if holder.hold(&event) != DisplayHoldOutcome::Held {
            // The firmware's last try at a slot that may have freed since,
            // and then the drop it reports.
            queue.try_send(event);
        }
        false
    }

    /// The main loop's placing branch for a held acknowledgement.
    fn place_held_ack(queue: &mut DisplayRing, holder: &mut DisplayEventHolder) {
        let Some(event) = holder.pending() else {
            return;
        };
        assert!(queue.try_send(event), "the placing branch waits for room");
        assert_eq!(holder.placed(), Some(event));
    }

    fn display_filled(events: impl IntoIterator<Item = DisplayEvent>) -> DisplayRing {
        let mut ring = DisplayRing::new();
        for event in events {
            assert!(ring.try_send(event));
        }
        assert_eq!(ring.len, DISPLAY_EVENT_SLOTS, "the channel starts full");
        ring
    }

    /// The three questions the display task asks the holder, from three
    /// unrelated places: the main loop's storage branch, the pre-sleep drain,
    /// and the display-event sender.
    fn gates(holder: &LibraryEventHolder) -> [bool; 3] {
        [
            holder.storage_may_run(),
            holder.sleep_may_proceed(),
            holder.library_event_may_move(),
        ]
    }

    /// A plain acknowledgement with no chapter correction riding along.
    fn settled() -> DisplayEvent {
        DisplayEvent::Settled {
            chapter_cursor: None,
            firmware_prompt: None,
        }
    }

    fn cleared(request_id: u32) -> LibraryEvent {
        LibraryEvent::CacheCleared {
            request_id,
            ok: true,
        }
    }

    fn filled(events: impl IntoIterator<Item = LibraryEvent>) -> LibraryRing {
        let mut ring = LibraryRing::new();
        for event in events {
            assert!(ring.try_send(event));
        }
        assert_eq!(ring.len, LIBRARY_EVENT_SLOTS, "the channel starts full");
        ring
    }

    /// Making room for one settling event must never be paid for with
    /// another. An abandoned clear leaves its completion in flight while a
    /// second clear runs, so two of these really can be queued at once — and
    /// evicting the head unread would drop the first, stranding the visit it
    /// belongs to on "clearing…" with nothing left to settle it.
    #[test]
    fn making_room_never_spends_an_awaited_event() {
        // The completion is at the front, exactly where the old sender took
        // from, with refreshes behind it.
        let mut queue =
            filled(
                core::iter::once(cleared(1)).chain((0..7).map(|count| LibraryEvent::Scanned {
                    count,
                    catalog_epoch: EPOCH,
                })),
            );

        send_required(&mut queue, &mut LibraryEventHolder::new(), cleared(2));

        assert!(
            queue.holds(cleared(1)),
            "the queued completion must survive the newcomer"
        );
        assert!(queue.holds(cleared(2)), "the newcomer must land");
        assert_eq!(queue.len, LIBRARY_EVENT_SLOTS);
        assert_eq!(
            queue.refreshes(),
            6,
            "exactly one refresh paid for the slot"
        );
        let drained = queue.drained();
        assert_eq!(
            drained[0],
            Some(cleared(1)),
            "the older required event stays ahead"
        );
        assert_eq!(
            drained[7],
            Some(cleared(2)),
            "the newcomer is queued at the tail"
        );
    }

    /// Making room for a required event preserves FIFO delivery order among all
    /// surviving events. If an older required event was requeued while
    /// searching for a droppable refresh, discarding that refresh must not leave
    /// newer required events ahead of the older one.
    ///
    /// Specifically: if storage moved into folder A (`FolderListed(Some(A))`) and
    /// later returned to the root (`FolderListed(None)`), evicting an intervening
    /// refresh under queue pressure must preserve delivery of folder A before root,
    /// so the reducer ends up at the root where storage currently sits.
    #[test]
    fn eviction_walk_preserves_fifo_order_and_reducer_browsing_state() {
        let folder_a = LibraryEvent::FolderListed {
            request_id: Some(1),
            browse_epoch: EPOCH,
            depth: 1,
            count: 5,
            books: 5,
            selection: 0,
        };
        let scan_refresh = LibraryEvent::Scanned {
            count: 10,
            catalog_epoch: EPOCH,
        };
        let root_listing = LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: EPOCH,
            depth: 0,
            count: 10,
            books: 2,
            selection: 0,
        };
        // Channel starts full: folder A, a droppable scan refresh, root listing,
        // and 5 additional refresh events.
        let mut queue = filled([folder_a, scan_refresh, root_listing].into_iter().chain(
            (0..5).map(|page| LibraryEvent::ChapterPage {
                book_id: 2,
                chapter: 0,
                page,
            }),
        ));

        let newcomer = LibraryEvent::CacheCleared {
            request_id: 99,
            ok: true,
        };
        send_required(&mut queue, &mut LibraryEventHolder::new(), newcomer);

        // 1. Verify queue order: folder_a must precede root_listing.
        let drained = queue.drained();
        assert_eq!(
            drained[0],
            Some(folder_a),
            "folder A must precede root listing"
        );
        assert_eq!(
            drained[1],
            Some(root_listing),
            "root listing must follow folder A"
        );
        assert_eq!(
            drained[7],
            Some(newcomer),
            "newcomer must be queued at the tail"
        );

        // 2. Verify reducer state when draining the queue:
        // A reader that walked away to Home receives folder A first, then root_listing,
        // correctly leaving the app at root depth 0 where storage is.
        let mut state = ReaderState::boot();
        for event in drained.into_iter().flatten() {
            state = state.apply_library_event(CTX, event);
        }
        assert_eq!(
            state.library_depth, 0,
            "reducer must reflect the latest storage position (root), not the older folder"
        );
        assert_eq!(state.library_count, 10);
    }

    /// Every discard position across the entire capacity preserves FIFO ordering
    /// for all surviving events.
    #[test]
    fn eviction_walk_preserves_fifo_order_for_any_discard_position() {
        for discard_index in 0..LIBRARY_EVENT_SLOTS {
            let mut events = [None; LIBRARY_EVENT_SLOTS];
            let mut expected = [None; LIBRARY_EVENT_SLOTS];
            let mut exp_i = 0;
            for (i, slot) in events.iter_mut().enumerate() {
                if i == discard_index {
                    *slot = Some(LibraryEvent::Scanned {
                        count: i as u16,
                        catalog_epoch: EPOCH,
                    });
                } else {
                    let req = LibraryEvent::CacheCleared {
                        request_id: i as u32,
                        ok: true,
                    };
                    *slot = Some(req);
                    expected[exp_i] = Some(req);
                    exp_i += 1;
                }
            }
            let newcomer = LibraryEvent::CacheCleared {
                request_id: 999,
                ok: true,
            };
            expected[LIBRARY_EVENT_SLOTS - 1] = Some(newcomer);

            let mut queue = filled(events.into_iter().flatten());
            send_required(&mut queue, &mut LibraryEventHolder::new(), newcomer);
            assert_eq!(
                queue.drained(),
                expected,
                "FIFO order must be preserved when discarding at index {discard_index}"
            );
        }
    }

    /// Every slot already awaited: nothing may be spent, so the walk places
    /// nothing and leaves the ring exactly as it found it. The newcomer is not
    /// lost either — it goes to the holder, and reaches the app once the
    /// consumer has drained a slot.
    #[test]
    fn a_channel_of_awaited_events_refuses_the_newcomer() {
        let before = filled((0..LIBRARY_EVENT_SLOTS as u32).map(cleared));
        let mut queue = before;
        let mut holder = LibraryEventHolder::new();

        send_required(&mut queue, &mut holder, cleared(99));

        assert!(
            !queue.holds(cleared(99)),
            "nothing could be spent, so the walk placed nothing"
        );
        assert_eq!(
            queue.drained(),
            before.drained(),
            "a refused walk disturbs nothing, order included"
        );
        assert_eq!(
            holder.pending(),
            Some(cleared(99)),
            "the newcomer is held, not dropped"
        );

        // The app takes one, which is what the placing branch waits for.
        queue.try_receive();
        place_held(&mut queue, &mut holder);
        assert!(queue.holds(cleared(99)), "the held event still arrives");
        assert_eq!(
            gates(&holder),
            [true; 3],
            "placing it lifts the standing orders"
        );
    }

    /// The correction used to travel as its own event down whichever channel
    /// had room. It could arrive after the acknowledgement it was supposed to
    /// precede -- the app selects the two channels independently -- or be
    /// dropped as a refresh while the acknowledgement it belonged to survived.
    /// Riding inside `Settled` makes both unrepresentable: one message cannot
    /// arrive in the wrong order or half-arrive, and the acknowledgement's own
    /// protection now covers the correction.
    #[test]
    fn the_chapter_correction_rides_with_the_acknowledgement() {
        let cursor = ChapterCursor {
            book_id: 2,
            page: 120,
            current_chapter: 900,
        };

        let (event, power) = display_refresh_outcome(true, Some(cursor), None);

        assert_eq!(
            event,
            DisplayEvent::Settled {
                chapter_cursor: Some(cursor),
                firmware_prompt: None,
            }
        );
        assert_eq!(power, PowerEvent::DisplaySettled);
        assert!(
            event.must_be_delivered(),
            "a carried correction is protected exactly as its acknowledgement is"
        );
        let mut holder = DisplayEventHolder::new();
        assert_eq!(holder.hold(&event), DisplayHoldOutcome::Held);
        assert_eq!(
            holder.pending(),
            Some(event),
            "it waits for room with its correction intact"
        );

        // A frame that never reached the panel corrects nothing: the cursor is
        // read off the page that was shown.
        assert_eq!(
            display_refresh_outcome(false, Some(cursor), Some(7)).0,
            DisplayEvent::RefreshFailed
        );
    }

    /// Past `MAX_SD_CHAPTERS` the reducer's own page map saturates, which is
    /// what the correction is for. It names its book, because an
    /// acknowledgement can outlive the book it was rendered for.
    #[test]
    fn the_chapter_correction_applies_only_to_the_book_still_open() {
        let state = reading(0, 3, 120);
        let book_id = state.book_id;
        let page = state.page;

        let corrected = state.apply_chapter_cursor(ChapterCursor {
            book_id,
            page,
            current_chapter: 900,
        });

        assert_eq!(
            corrected.chapter, 900,
            "the uncapped chapter is adopted past the reducer's own map"
        );
        assert_eq!(
            corrected
                .render_request(RenderKind::Page)
                .reading_page_key(),
            state.render_request(RenderKind::Page).reading_page_key(),
            "Reading shows page-within-chapter, so the correction does not change its page key"
        );

        let elsewhere = corrected.apply_chapter_cursor(ChapterCursor {
            book_id: book_id.wrapping_add(1),
            page,
            current_chapter: 5,
        });

        assert_eq!(
            elsewhere.chapter, 900,
            "a correction for another book is not this book's"
        );
    }

    /// A press is applied while its render is still in flight -- the reducer
    /// runs and only the repaint waits -- so the acknowledgement for the page
    /// left behind arrives after the reader has moved on. Adopting its chapter
    /// then would pair one page's number with another's chapter, and
    /// `extend_section_command` reads the two together.
    #[test]
    fn a_late_correction_does_not_land_on_the_page_moved_to() {
        let state = reading(0, 3, 120);
        let rendering_page = state.page;
        let chapter_of_that_page = state.chapter;

        // Page P is on the panel; the press for Q lands before its
        // acknowledgement does.
        let moved_on = press(state, Button::Next);
        assert_ne!(moved_on.page, rendering_page, "the reader turned the page");

        let settled = moved_on.apply_chapter_cursor(ChapterCursor {
            book_id: moved_on.book_id,
            page: rendering_page,
            current_chapter: chapter_of_that_page.wrapping_add(7),
        });

        assert_eq!(
            settled.chapter, moved_on.chapter,
            "the correction belongs to the page that was rendered, not this one"
        );

        // Q's own render answers for Q.
        let settled = settled.apply_chapter_cursor(ChapterCursor {
            book_id: settled.book_id,
            page: settled.page,
            current_chapter: 900,
        });

        assert_eq!(settled.chapter, 900, "the matching correction still lands");
    }

    /// The channel is never made room in: a full queue leaves the
    /// acknowledgement waiting rather than rearranging what is already
    /// queued, so every event in this list stays exactly where it was.
    #[test]
    fn a_full_queue_holds_the_acknowledgement_and_keeps_its_order() {
        let before = display_filled([
            settled(),
            DisplayEvent::Asleep,
            settled(),
            settled(),
            DisplayEvent::SleepFailed,
            DisplayEvent::SleepFailed,
            settled(),
            DisplayEvent::Asleep,
        ]);
        let mut queue = before;
        let mut holder = DisplayEventHolder::new();

        let queued = send_display(&mut queue, &mut holder, DisplayEvent::RefreshFailed);

        assert!(!queued, "a full channel takes nothing");
        assert_eq!(
            queue.drained(),
            before.drained(),
            "the queue is left alone, order included"
        );
        assert_eq!(
            holder.pending(),
            Some(DisplayEvent::RefreshFailed),
            "the acknowledgement is held, not dropped"
        );

        // The app takes one, which is what the placing branch waits for.
        queue.try_receive();
        place_held_ack(&mut queue, &mut holder);
        assert!(queue.holds(DisplayEvent::RefreshFailed));
        assert_eq!(holder.pending(), None);
    }

    /// The two sleep notifications are informational -- the handshake the
    /// power task waits on travels beside them over its own channel, and the
    /// app only logs these. Protecting them the way an acknowledgement is
    /// protected would get the priority backwards: they would occupy the
    /// holder that the event ending the app's render cycle needs.
    #[test]
    fn only_a_render_acknowledgement_may_take_the_holder() {
        for event in [settled(), DisplayEvent::RefreshFailed] {
            let mut holder = DisplayEventHolder::new();
            assert!(event.must_be_delivered(), "{event:?} ends the render cycle");
            assert_eq!(holder.hold(&event), DisplayHoldOutcome::Held);
            assert_eq!(holder.pending(), Some(event));
        }
        for event in [DisplayEvent::Asleep, DisplayEvent::SleepFailed] {
            let mut holder = DisplayEventHolder::new();
            assert!(
                !event.must_be_delivered(),
                "{event:?} is only a notification"
            );
            assert_eq!(holder.hold(&event), DisplayHoldOutcome::NotRequired);
            assert_eq!(holder.pending(), None);
        }
    }

    /// Two acknowledgements with the app draining neither. Both end the render
    /// cycle and the app clears its lock on either, so the one already waiting
    /// answers for the newcomer too -- but it must be the newcomer that gives
    /// way, not the event that has been waiting longer.
    #[test]
    fn an_occupied_acknowledgement_holder_keeps_the_older_one() {
        let mut holder = DisplayEventHolder::new();
        assert_eq!(holder.hold(&settled()), DisplayHoldOutcome::Held);

        assert_eq!(
            holder.hold(&DisplayEvent::RefreshFailed),
            DisplayHoldOutcome::Occupied
        );

        assert_eq!(holder.pending(), Some(settled()));
    }

    #[test]
    fn holder_keeps_firmware_prompt_and_render_ack_independently() {
        // 1. Settled held first, then FirmwarePromptShown: both stay deliverable.
        let mut holder = DisplayEventHolder::new();
        let initial = settled();
        assert_eq!(holder.hold(&initial), DisplayHoldOutcome::Held);
        assert_eq!(
            holder.hold(&DisplayEvent::FirmwarePromptShown(4)),
            DisplayHoldOutcome::Held
        );
        // Second prompt does not overwrite the held prompt slot.
        assert_eq!(
            holder.hold(&DisplayEvent::FirmwarePromptShown(5)),
            DisplayHoldOutcome::Occupied
        );
        assert_eq!(holder.pending(), Some(initial));
        assert_eq!(holder.placed_event(initial), Some(initial));
        assert_eq!(holder.pending(), Some(DisplayEvent::FirmwarePromptShown(4)));
        assert_eq!(
            holder.placed_event(DisplayEvent::FirmwarePromptShown(4)),
            Some(DisplayEvent::FirmwarePromptShown(4))
        );
        assert_eq!(holder.pending(), None);

        // 2. FirmwarePromptShown held first, then Settled: Settled is NOT
        //    dropped and takes priority; completing a suspended prompt send
        //    does not clear Settled.
        assert_eq!(
            holder.hold(&DisplayEvent::FirmwarePromptShown(7)),
            DisplayHoldOutcome::Held
        );
        assert_eq!(holder.hold(&initial), DisplayHoldOutcome::Held);
        assert_eq!(holder.pending(), Some(initial));
        assert_eq!(
            holder.placed_event(DisplayEvent::FirmwarePromptShown(7)),
            Some(DisplayEvent::FirmwarePromptShown(7))
        );
        assert_eq!(holder.pending(), Some(initial));
        assert_eq!(holder.placed_event(initial), Some(initial));
        assert_eq!(holder.pending(), None);

        // 3. FirmwarePromptShown held first, then RefreshFailed: both survive.
        assert_eq!(
            holder.hold(&DisplayEvent::FirmwarePromptShown(9)),
            DisplayHoldOutcome::Held
        );
        assert_eq!(
            holder.hold(&DisplayEvent::RefreshFailed),
            DisplayHoldOutcome::Held
        );
        assert_eq!(holder.pending(), Some(DisplayEvent::RefreshFailed));
        assert_eq!(
            holder.placed_event(DisplayEvent::RefreshFailed),
            Some(DisplayEvent::RefreshFailed)
        );
        assert_eq!(holder.pending(), Some(DisplayEvent::FirmwarePromptShown(9)));
        assert_eq!(
            holder.placed_event(DisplayEvent::FirmwarePromptShown(9)),
            Some(DisplayEvent::FirmwarePromptShown(9))
        );
        assert_eq!(holder.pending(), None);
    }

    /// The gates are one rule read from three unrelated places, and the
    /// failure they prevent needs all three to agree. Two of them had already
    /// drifted apart when they were three separate `if`s in the task, so
    /// assert they move together.
    #[test]
    fn a_held_event_closes_every_gate_until_it_is_placed() {
        let mut holder = LibraryEventHolder::new();
        assert_eq!(
            gates(&holder),
            [true; 3],
            "an empty holder constrains nothing"
        );

        assert_eq!(holder.hold(&cleared(1)), HoldOutcome::Held);
        assert_eq!(
            gates(&holder),
            [false; 3],
            "storage, sleep and the display-event sender all stand down together"
        );

        assert_eq!(holder.placed(), Some(cleared(1)));
        assert_eq!(holder.pending(), None);
        assert_eq!(gates(&holder), [true; 3]);
    }

    /// The holder protects settling events; a refresh taking it would shut
    /// storage, sleep and the display-event sender down for an event nothing
    /// is waiting on — and the display-event sender standing down is exactly
    /// what strands the acknowledgement behind it. One caller really did route
    /// refreshes here, so the refusal belongs in the holder rather than in
    /// each sender.
    #[test]
    fn only_a_settling_event_may_take_the_holder() {
        for event in refresh_events() {
            let mut holder = LibraryEventHolder::new();
            assert_eq!(
                holder.hold(&event),
                HoldOutcome::NotSettling,
                "{event:?} is a refresh and belongs on the lossy path"
            );
            assert_eq!(holder.pending(), None);
            assert_eq!(gates(&holder), [true; 3], "{event:?} constrained the task");
        }
        for event in settling_events() {
            let mut holder = LibraryEventHolder::new();
            assert_eq!(holder.hold(&event), HoldOutcome::Held);
            assert_eq!(holder.pending(), Some(event));
        }
    }

    /// Two settling events out of one storage command is the only way to
    /// reach an occupied holder, every producer being gated on it. The one
    /// already waiting has waited longer and has the older wait behind it, so
    /// it is the one that survives.
    #[test]
    fn an_occupied_holder_keeps_the_older_wait() {
        let mut holder = LibraryEventHolder::new();
        assert_eq!(holder.hold(&cleared(1)), HoldOutcome::Held);

        assert_eq!(holder.hold(&cleared(2)), HoldOutcome::Occupied);

        assert_eq!(
            holder.pending(),
            Some(cleared(1)),
            "the newcomer must not displace the event already waiting"
        );
    }

    /// End to end, at the worst moment the firmware can reach: the channel is
    /// full of settling events and one more arrives. It must still be the
    /// case that nothing awaited is lost.
    #[test]
    fn a_settling_event_survives_a_channel_with_nothing_to_spend() {
        let mut queue = filled((0..LIBRARY_EVENT_SLOTS as u32).map(cleared));
        let mut holder = LibraryEventHolder::new();

        send_required(&mut queue, &mut holder, cleared(99));

        let mut delivered = [None; LIBRARY_EVENT_SLOTS + 1];
        let mut count = 0;
        // The app drains the channel, which is what the placing branch is
        // waiting for; then the branch runs and the held event goes in.
        drain_ids_into(&mut queue, &mut delivered, &mut count);
        place_held(&mut queue, &mut holder);
        drain_ids_into(&mut queue, &mut delivered, &mut count);

        let mut expected = [None; LIBRARY_EVENT_SLOTS + 1];
        for (slot, id) in expected.iter_mut().zip(0..LIBRARY_EVENT_SLOTS as u32) {
            *slot = Some(id);
        }
        expected[LIBRARY_EVENT_SLOTS] = Some(99);
        assert_eq!(
            delivered, expected,
            "every settling event reaches the app, oldest first"
        );
    }

    /// Empties `queue`, appending the request id of every `CacheCleared` it
    /// yields — the order the app would see them in.
    fn drain_ids_into(queue: &mut LibraryRing, out: &mut [Option<u32>], next: &mut usize) {
        while let Some(event) = queue.try_receive() {
            if let LibraryEvent::CacheCleared { request_id, .. } = event {
                out[*next] = Some(request_id);
                *next += 1;
            }
        }
    }

    #[test]
    fn forget_is_unreachable_without_a_saved_network() {
        let state = press(ReaderState::boot(), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
        let state = press(state, Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::NotConfigured);
    }

    #[test]
    fn portal_form_preserves_selected_and_typed_credentials() {
        let selected =
            WifiCredentials::from_portal_form(b"ssid=Caf%C3%A9&ssid_custom=&pass=a%26b+c%2F9")
                .unwrap();
        assert_eq!(selected.ssid(), "Café");
        assert_eq!(selected.password(), "a&b c/9");
        let typed =
            WifiCredentials::from_portal_form(b"ssid=Nearby&ssid_custom=Hidden&pass=").unwrap();
        assert_eq!(typed.ssid(), "Hidden");
        assert_eq!(
            typed.password(),
            "",
            "an explicitly empty password is allowed"
        );
    }

    #[test]
    fn portal_form_typed_name_ignores_an_oversized_dropdown_value() {
        extern crate std;
        // A 32-byte scanned SSID holding a bare LF arrives as 33 bytes.
        let dropdown = std::format!("{}%0D%0A", "a".repeat(31));
        let typed = WifiCredentials::from_portal_form(
            std::format!("ssid={dropdown}&ssid_custom=Hidden&pass=secret").as_bytes(),
        )
        .expect("a typed name does not depend on the dropdown");
        assert_eq!(typed.ssid(), "Hidden");
        assert!(
            WifiCredentials::from_portal_form(
                std::format!("ssid={dropdown}&ssid_custom=&pass=secret").as_bytes(),
            )
            .is_none(),
            "a blank typed name still needs a valid dropdown value"
        );
    }

    #[test]
    fn portal_form_refuses_invalid_fields_instead_of_saving_fallbacks() {
        extern crate std;
        for body in [
            // Browser maxlength counts characters, but the record budgets bytes.
            std::format!("ssid=Nearby&ssid_custom={}&pass=secret", "é".repeat(17)),
            std::format!("ssid=Nearby&ssid_custom=&pass={}", "é".repeat(33)),
            "ssid=Nearby&ssid_custom=Hidden%ZZ&pass=secret".into(),
            "ssid=Nearby&ssid_custom=&pass=secret%".into(),
            "ssid=Nearby&ssid_custom=&pass=%FF".into(),
            "ssid=Nearby&ssid_custom=".into(),
        ] {
            assert!(
                WifiCredentials::from_portal_form(body.as_bytes()).is_none(),
                "{body}"
            );
        }
    }

    #[test]
    fn wifi_credentials_round_trip_strs() {
        let creds = WifiCredentials::from_strs("latent.space", "a&b c/9").unwrap();
        assert_eq!(creds.ssid(), "latent.space");
        assert_eq!(creds.password(), "a&b c/9");
        assert!(WifiCredentials::from_strs("", "x").is_none());
        assert!(WifiCredentials::from_strs("123456789012345678901234567890123", "x").is_none());
    }

    #[test]
    fn sync_with_saved_network_starts_on_confirm_and_tracks_events() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        assert_eq!(state.sync_status, SyncStatus::Idle);
        let state = press(state, Button::Confirm);
        assert_eq!(state.sync_status, SyncStatus::Starting);

        let state = state.apply_sync_event(SyncEvent::Connecting);
        assert_eq!(state.sync_status, SyncStatus::Connecting);
        // In-flight Confirm presses are ignored.
        let held = press(state, Button::Confirm);
        assert_eq!(held.sync_status, SyncStatus::Connecting);
        let state = state.apply_sync_event(SyncEvent::Connected([192, 168, 1, 23]));
        assert_eq!(state.sync_status, SyncStatus::Connected([192, 168, 1, 23]));
        let state =
            state.apply_sync_event(SyncEvent::Serving(ShelfAddress::demo([192, 168, 1, 23])));

        // The done press returns Home with the entry status restored.
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Home);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn sync_error_can_be_retried_with_confirm() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        let state =
            press(state, Button::Confirm).apply_sync_event(SyncEvent::Failed(SyncError::Join));
        assert_eq!(state.sync_status, SyncStatus::Error(SyncError::Join));
        let state = press(state, Button::Confirm);
        assert_eq!(state.sync_status, SyncStatus::Starting);
    }

    #[test]
    fn sync_back_returns_home_and_resets_status() {
        let state = press(with_saved_network(ReaderState::boot()), Button::Previous);
        let state = press(state, Button::Confirm).apply_sync_event(SyncEvent::Connecting);
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Home);
        assert_eq!(state.sync_status, SyncStatus::Idle);
    }

    #[test]
    fn reader_source_maps_sd_catalog_indices_to_book_ids() {
        assert_eq!(
            ReaderSource::from_book_id(1),
            ReaderSource::BuiltIn { book_id: 1 }
        );
        assert_eq!(ReaderSource::sd(0).book_id(), 2);
        assert_eq!(ReaderSource::sd(7).book_id(), 9);
        assert_eq!(ReaderSource::from_book_id(9).sd_index(), Some(7));
    }

    #[test]
    fn library_open_key_opens_sd_book() {
        let state = in_library(0, 2);
        let previous = state;
        // A row is a book or a folder, and the app holds a count rather than
        // a listing, so the press asks the card instead of opening blind.
        let state = press(press(state, Button::Next), Button::Confirm);
        assert_eq!(state.selection, 1);
        assert_eq!(
            state.library_browse,
            LibraryBrowse::Choosing {
                index: 1,
                request_id: 1,
                browse_epoch: EPOCH,
                rescanning: false
            }
        );
        assert_eq!(
            state.view,
            AppView::Library,
            "the screen holds until the card answers"
        );
        assert!(matches!(
            library_browse_command_for_transition(&previous, &state),
            Some(StorageCommand::ChooseLibraryRow {
                request_id: 1,
                index: 1,
                browse_epoch: EPOCH,
                ..
            })
        ));

        // A book, at that catalog row. The open is already running on the
        // storage side, which is why folding this dispatches nothing.
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 1,
                index: 1,
                catalog_epoch: EPOCH,
            },
        );
        assert_eq!(state.view, AppView::Reading);
        assert_eq!(state.book_id, ReaderSource::sd(1).book_id());
        assert!(state.library_browse.is_idle());
    }

    /// Confirm on a folder row lists it instead of opening anything, and the
    /// cursor lands where the storage task put it.
    #[test]
    fn confirming_a_folder_row_enters_it() {
        // Two books above one folder, and the cursor on the folder.
        let state = in_library(2, 3);
        let mut state = state;
        state.library_books = 2;
        let entered = press(state, Button::Confirm);
        assert_eq!(
            entered.library_browse,
            LibraryBrowse::Choosing {
                index: 2,
                request_id: 1,
                browse_epoch: EPOCH,
                rescanning: false
            }
        );

        let listed = entered.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(1),
                browse_epoch: EPOCH,
                depth: 1,
                count: 4,
                books: 3,
                selection: 0,
            },
        );
        assert_eq!(listed.view, AppView::Library, "entering opens no book");
        assert_eq!(listed.library_depth, 1);
        assert_eq!((listed.library_count, listed.library_books), (4, 3));
        assert_eq!(listed.selection, 0, "a folder is entered at its top");
        assert!(listed.library_browse.is_idle());
    }

    /// A pick whose book the catalog does not know yet waits on a rescan,
    /// and the Library says so until the scan lands.
    #[test]
    fn a_pick_waiting_on_a_rescan_says_so_until_the_scan_lands() {
        let picked = press(in_library(0, 2), Button::Confirm);
        assert!(!picked.render_request(RenderKind::Page).library_rescanning);

        let rescanning =
            picked.apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 1 });
        assert!(rescanning.library_browse.rescanning());
        let frame = rescanning.render_request(RenderKind::Page);
        assert!(
            frame.library_rescanning,
            "the footer says the card is being read"
        );
        assert!(frame.library_move_pending, "and the list is still held");
        assert_eq!(rescanning.view, AppView::Library);

        // The scan is over; the pick still waits for its answer.
        let scanned = rescanning.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert!(!scanned.library_browse.rescanning());
        assert!(!scanned.render_request(RenderKind::Page).library_rescanning);
        assert_eq!(scanned.library_browse.request_id(), Some(1));

        let reading = scanned.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 1,
                index: 2,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(reading.view, AppView::Reading);
        assert!(!reading.render_request(RenderKind::Page).library_rescanning);
    }

    /// A pick refused after its rescan clears the note with the wait.
    #[test]
    fn a_refused_pick_after_a_rescan_clears_the_note() {
        let rescanning = press(in_library(0, 2), Button::Confirm)
            .apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 1 });
        let refused =
            rescanning.apply_library_event(CTX, LibraryEvent::RowFailed { request_id: 1 });
        assert!(refused.library_browse.is_idle());
        assert!(!refused.render_request(RenderKind::Page).library_rescanning);
    }

    /// A rescan announced for a pick nobody is waiting on any more changes
    /// nothing: not after Back, and not for an older press.
    #[test]
    fn a_rescan_for_a_pick_walked_away_from_changes_nothing() {
        let picked = press(in_library(0, 2), Button::Confirm);
        let home = press(picked, Button::Back);
        assert_eq!(
            home.apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 1 }),
            home
        );
        assert_eq!(
            picked.apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 7 }),
            picked,
            "another press's rescan"
        );
        // Nor does a folder being left.
        let leaving = press(in_folder(0, 2, 0), Button::Back);
        assert!(matches!(
            leaving.library_browse,
            LibraryBrowse::Leaving { .. }
        ));
        assert_eq!(
            leaving.apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 1 }),
            leaving
        );
    }

    /// The whole sequence, because pinning only the classification let the
    /// arming be reverted without a test noticing.
    ///
    /// A reader on book B enters Library and picks B's own row. The open
    /// closes out the book in hand, since only storage can tell whether the
    /// row still names it, and it carries the catalog the row was resolved
    /// in. If that catalog is replaced before
    /// the open runs, storage refuses it. Without a rollback the reader stays
    /// in Reading over a row number that now names another book, and the next
    /// page turn extends by that index off a RAM window that checks the index
    /// rather than which book the text came from.
    #[test]
    fn a_refused_row_open_for_the_current_book_puts_the_reader_back() {
        let mut library = in_library(2, 3);
        library.book_id = ReaderSource::sd(2).book_id();
        library.library_browse = LibraryBrowse::Choosing {
            index: 2,
            request_id: 4,
            browse_epoch: EPOCH,
            rescanning: false,
        };

        let reading = library.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 4,
                index: 2,
                catalog_epoch: EPOCH,
            },
        );
        assert_eq!(reading.view, AppView::Reading);
        assert_eq!(
            reading.book_id, library.book_id,
            "the same book, by its row"
        );

        let command = storage_command_for_transition(&library, &reading, 1)
            .expect("entering Reading owes an open");
        assert!(
            matches!(
                command,
                StorageCommand::OpenBook {
                    previous: Some(departing),
                    catalog_epoch: Some(EPOCH),
                    ..
                } if departing == library.persisted()
            ),
            "closes out the book in hand, and names the catalog it was resolved in: {command:?}"
        );

        let hold = open_hold(&command, &library);
        assert_eq!(hold.opening_book, Some(reading.book_id));
        let rollback = hold
            .rollback
            .expect("an open that can be refused keeps a way back");

        // Storage refuses it, the catalog having moved on.
        let landed = reading.restore_after_failed_open(rollback);
        assert_eq!(
            landed.view,
            AppView::Library,
            "back where the row was picked"
        );
        assert_eq!(landed.book_id, library.book_id);
        assert_eq!(landed.chapter, library.chapter);
        assert_eq!(landed.page, library.page);
    }

    /// Read from Home re-opens the book in hand: nothing to close out and no
    /// catalog named. Storage still refuses it while the Wi-Fi session holds
    /// the reader's memory, and the reader can reach Home while a join is
    /// running. Without a rollback the refusal lifts the gate and leaves the
    /// reader in Reading over a section that was never loaded.
    #[test]
    fn a_refused_open_from_home_puts_the_reader_back_on_home() {
        let mut home = reading(0, 4, 120);
        home.view = AppView::Home;
        let next = press(home, Button::Confirm);
        assert_eq!(next.view, AppView::Reading);

        let command =
            storage_command_for_transition(&home, &next, 1).expect("entering Reading owes an open");
        assert!(
            matches!(
                command,
                StorageCommand::OpenBook {
                    previous: None,
                    catalog_epoch: None,
                    ..
                }
            ),
            "{command:?}"
        );

        let rollback = open_hold(&command, &home)
            .rollback
            .expect("the loan refuses any open, so every open keeps a way back");
        let landed = next.restore_after_failed_open(rollback);
        assert_eq!(landed.view, AppView::Home, "back where Read was pressed");
        assert_eq!(landed.book_id, home.book_id);
        assert_eq!(landed.page, home.page);
    }

    /// Picking a book in Library resolves to `RowIsBook` and folds into `Reading`.
    /// If storage queues are full and reject the transition's `OpenBook` command,
    /// `dispatch_transition_storage` restores state from `before.open_rollback()`.
    /// The reader ends up back in Library, and comparing `before.view` against the
    /// final state view confirms no view change occurred so no `Activity(Reading)`
    /// event is sent to give Library the 600-second Reading idle timeout.
    #[test]
    fn a_rejected_open_following_row_is_book_leaves_the_view_unchanged() {
        let library = press(in_library(1, 3), Button::Confirm);
        let request_id = library
            .library_browse
            .request_id()
            .expect("Confirm sets up a move request");
        let folded = library.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id,
                index: 2,
                catalog_epoch: EPOCH,
            },
        );
        assert_eq!(folded.view, AppView::Reading);

        // Before dispatch rejection, the view change would owe an Activity(Reading)
        // event.
        assert_eq!(
            view_change_activity_event(&library, &folded),
            Some(PowerEvent::Activity(AppView::Reading, 0))
        );

        let command = storage_command_for_transition(&library, &folded, 1)
            .expect("entering Reading owes an open");
        assert!(matches!(command, StorageCommand::OpenBook { .. }));

        // Fill parked storage with unrelated commands so the open cannot be parked
        // or subsume anything, forcing StorageDispatch::Rejected.
        let mut parked = ParkedStorage::new();
        for book in 0..PARKED_STORAGE_SLOTS as u16 {
            // Different books, so neither extend supersedes the other.
            assert_eq!(
                parked.dispatch(
                    extend_section_command(&reading(98 + book, 0, 0), 98 + book, 1),
                    full_channel
                ),
                StorageDispatch::Parked
            );
        }
        assert_eq!(
            parked.dispatch(command, full_channel),
            StorageDispatch::Rejected
        );

        // When storage dispatch rejects, the app restores state using open_rollback.
        let restored = folded.restore_after_failed_open(library.open_rollback());
        assert_eq!(restored.view, AppView::Library);
        assert_eq!(restored.view, library.view, "back where the row was picked");
        assert_eq!(restored.book_id, library.book_id);
        assert_eq!(restored.page, library.page);

        // Crucial invariant: evaluating the activity event decision after storage
        // dispatch sees no view change, preventing an errant Activity(Reading)
        // timeout from being sent on rejection.
        assert_eq!(view_change_activity_event(&library, &restored), None);
    }

    /// When storage dispatch succeeds following `RowIsBook`, the state stays
    /// in `Reading` and `view_change_activity_event` emits `Activity(Reading)`
    /// so the power task applies the Reading view's idle timeout.
    #[test]
    fn an_accepted_open_following_row_is_book_emits_activity_for_reading() {
        let library = press(in_library(1, 3), Button::Confirm);
        let request_id = library
            .library_browse
            .request_id()
            .expect("Confirm sets up a move request");
        let folded = library.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id,
                index: 2,
                catalog_epoch: EPOCH,
            },
        );
        assert_eq!(folded.view, AppView::Reading);

        let command = storage_command_for_transition(&library, &folded, 1)
            .expect("entering Reading owes an open");
        assert!(matches!(command, StorageCommand::OpenBook { .. }));

        let mut parked = ParkedStorage::new();
        assert_eq!(parked.dispatch(command, |_| true), StorageDispatch::Sent);

        assert_eq!(
            view_change_activity_event(&library, &folded),
            Some(PowerEvent::Activity(AppView::Reading, 0))
        );
    }

    /// A rescan can put another book under the row number the reader is
    /// holding. Picking that row then looks like reselecting the same book,
    /// and the open must still close out the book being read, or its latest
    /// position is left behind when the new book replaces it.
    #[test]
    fn a_row_reused_by_a_rescan_closes_out_the_book_being_read() {
        let mut library = in_library(4, 6);
        library.book_id = ReaderSource::sd(4).book_id();
        library.chapter = 3;
        library.page = 88;
        let rescanned = library.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 6,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(
            rescanned.book_id, library.book_id,
            "a scan keeps the number"
        );
        let mut choosing = rescanned;
        choosing.library_browse = LibraryBrowse::Choosing {
            index: 4,
            request_id: 4,
            browse_epoch: EPOCH,
            rescanning: false,
        };

        let reading = choosing.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 4,
                index: 4,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(reading.book_id, choosing.book_id);

        let command = storage_command_for_transition(&choosing, &reading, 1)
            .expect("entering Reading owes an open");
        let StorageCommand::OpenBook {
            previous: Some(departing),
            catalog_epoch,
            ..
        } = command
        else {
            panic!("the book being read is closed out: {command:?}");
        };
        assert_eq!(catalog_epoch, Some(EPOCH + 1));
        assert_eq!((departing.chapter, departing.screen), (3, 88));
    }

    /// An open that can be refused needs somewhere to land when it is.
    ///
    /// The row open for a book already being read is the case this exists
    /// for: it closes out nobody, so the older reading of "can this abort"
    /// said no, while the catalog fence could refuse it all the same. What
    /// followed was worse than a bad screen. The reader stayed in Reading
    fn resolves_place(command: &StorageCommand) -> bool {
        matches!(
            command,
            StorageCommand::OpenBook {
                resolve_place: true,
                ..
            }
        )
    }

    /// The flow the place record exists for. Read to a page, change the type
    /// size, come back: the page in hand was counted under a pagination that
    /// no longer exists, so the open has to resolve the stored place instead
    /// of opening at a number that now names other content.
    #[test]
    fn a_typography_change_makes_the_next_open_resolve_the_stored_place() {
        let mut state = reading(0, 3, 120);
        state.stamp_page_layout();
        assert!(
            !resolves_place(&open_book_command(&state, 0, 1, None, None, None)),
            "nothing has changed, so the page in hand still counts"
        );

        state.selection = 1;
        state.view = AppView::Settings;
        let changed = apply_setting(state);
        assert_ne!(
            changed.font_size, state.font_size,
            "the fixture changed one"
        );
        assert_eq!(changed.page, 120, "the app still holds the old number");
        assert!(
            resolves_place(&open_book_command(&changed, 0, 1, None, None, None)),
            "and the open must not open at it"
        );
    }

    /// Spacing moves page boundaries without moving wrap points, so the
    /// pagination cache keeps one copy for both and the page number still
    /// changes. The open has to resolve for that too.
    #[test]
    fn a_spacing_change_counts_as_a_layout_change_for_the_page_in_hand() {
        let mut state = reading(0, 3, 120);
        state.stamp_page_layout();
        state.selection = 3;
        state.view = AppView::Settings;
        let changed = apply_setting(state);
        assert_ne!(changed.line_spacing, state.line_spacing);
        assert!(resolves_place(&open_book_command(
            &changed, 0, 1, None, None, None
        )));
    }

    /// A Settings screen with the cursor on `row`, three font packs on the
    /// card and a frontlight, so every row has its full cycle.
    fn settings_on_row(row: u16) -> ReaderState {
        let mut state = ReaderState::boot().with_frontlight_available(true);
        state.view = AppView::Settings;
        state.selection = row;
        state.custom_font_available = true;
        state.font_pack_count = 3;
        state.battery_percent = CTX_BATTERY;
        state
    }

    /// The battery reading a test press carries.
    const CTX_BATTERY: u8 = 77;

    /// A press of the key that sits where `button` does in the state's
    /// hold, with the record of which key it was cleared, so two states
    /// reached by different keys compare by what they hold.
    fn stepped(state: ReaderState, button: Button) -> ReaderState {
        let key = orient_button(state.orientation, Some(button)).unwrap_or(button);
        let mut next = press(state, key);
        next.last_button = None;
        next
    }

    /// The side pair steps the selected value both ways and leaves the
    /// cursor alone. The front pair keeps moving between rows.
    #[test]
    fn the_side_keys_step_a_setting_back_and_forward() {
        let state = settings_on_row(1);
        assert_eq!(state.font_size, FontSize::Medium);

        let forward = stepped(state, Button::PageNext);
        assert_eq!(forward.font_size, FontSize::Large);
        assert_eq!(forward.selection, 1);
        assert_eq!(forward.view, AppView::Settings);

        let back = stepped(state, Button::PagePrevious);
        assert_eq!(back.font_size, FontSize::Small);
        assert_eq!(back.selection, 1);

        assert_eq!(stepped(state, Button::Confirm), forward, "Confirm steps on");
        assert_eq!(press(state, Button::Next).selection, 2);
        assert_eq!(press(state, Button::Previous).selection, 0);
        assert_eq!(press(state, Button::Next).font_size, state.font_size);
    }

    /// On every row a step back undoes a step forward, and stepping back
    /// goes round the same cycle the other way and comes home.
    #[test]
    fn a_step_back_undoes_a_step_forward_on_every_settings_row() {
        // Every value a Settings row holds. The level the light's toggle
        // remembers follows the last lit level, so it is not one of them.
        let value = |state: ReaderState| {
            (
                (state.font_family, state.font_pack, state.font_size),
                (state.font_weight, state.line_spacing, state.alignment),
                (state.refresh_policy, state.orientation, state.front_buttons),
                (state.image_mode, state.margins, state.reading_keys),
                (state.frontlight_brightness, state.frontlight_warmth),
            )
        };
        let rows = u16::from(settings_item_count_for_model(true, false));
        for row in 0..rows {
            let start = settings_on_row(row);
            let mut forward = [start; 16];
            let mut len = 0;
            let mut state = start;
            loop {
                let next = stepped(state, Button::PageNext);
                assert_ne!(value(next), value(state), "row {row}: a step must move");
                assert_eq!(
                    value(stepped(next, Button::PagePrevious)),
                    value(state),
                    "row {row}: a step back must undo the step forward"
                );
                state = next;
                if value(state) == value(start) {
                    break;
                }
                assert!(len < forward.len(), "row {row}: the cycle must close");
                forward[len] = state;
                len += 1;
            }

            let mut state = start;
            for expected in forward[..len].iter().rev() {
                state = stepped(state, Button::PagePrevious);
                assert_eq!(
                    value(state),
                    value(*expected),
                    "row {row}: back runs the cycle in reverse"
                );
            }
            assert_eq!(
                value(stepped(state, Button::PagePrevious)),
                value(start),
                "row {row}"
            );
        }
    }

    /// A typeface from a pack the card no longer has steps back without
    /// reaching below the first pack.
    #[test]
    fn a_step_back_from_a_missing_font_pack_stays_in_range() {
        assert_eq!(
            previous_typeface(FontFamily::Custom, 5, 2),
            (FontFamily::Custom, 1)
        );
        assert_eq!(
            previous_typeface(FontFamily::Custom, 2, 0),
            (FontFamily::Merriweather, 0)
        );
        assert_eq!(
            previous_typeface(FontFamily::Literata, 0, 0),
            (FontFamily::Merriweather, 0)
        );
    }

    /// A light level between two steps moves down to the lower one, and the
    /// lowest wraps to the highest.
    #[test]
    fn a_step_down_lands_on_the_level_below() {
        assert_eq!(previous_step(60, &FRONTLIGHT_LEVELS), 50);
        assert_eq!(previous_step(50, &FRONTLIGHT_LEVELS), 25);
        assert_eq!(previous_step(0, &FRONTLIGHT_LEVELS), 100);
        assert_eq!(previous_step(100, &FRONTLIGHT_WARMTHS), 75);
    }

    /// Holding a side key in Settings does not run through the values. A
    /// held front key still walks the rows.
    #[test]
    fn a_held_side_key_does_not_spin_a_setting() {
        let state = settings_on_row(1);
        for button in [Button::PageNext, Button::PagePrevious] {
            assert_eq!(repeat(state, button), state);
        }
        assert_eq!(repeat(state, Button::Next).selection, 2);
        assert_eq!(repeat(state, Button::Previous).selection, 0);
    }

    /// Cycling a setting back to where it started leaves the page valid, so
    /// the open keeps it. The stamp compares layouts, not edits.
    #[test]
    fn a_settings_round_trip_keeps_the_page_it_started_with() {
        let mut state = reading(0, 3, 120);
        state.stamp_page_layout();
        state.selection = 2;
        state.view = AppView::Settings;
        let there = apply_setting(state);
        assert!(resolves_place(&open_book_command(
            &there, 0, 1, None, None, None
        )));
        let back = apply_setting(there);
        assert_eq!(back.font_weight, state.font_weight, "back where it started");
        assert!(
            !resolves_place(&open_book_command(&back, 0, 1, None, None, None)),
            "so the page counted under that layout is good again"
        );
    }

    /// Switching away from an unreadable book emits no close-out position record.
    #[test]
    fn leaving_an_unreadable_book_closes_nothing_out() {
        let unreadable = ReaderSource::sd(2).book_id();
        let next_book = ReaderSource::sd(3).book_id();

        // The reader is on a book that would not open.
        let mut stuck = reading(2, 0, 0);
        stuck = stuck.apply_library_event(
            CTX,
            LibraryEvent::BookOpenUnreadable {
                book_id: unreadable,
                request_tag: 0,
            },
        );
        assert!(stuck.book_unreadable());

        // They pick another one.
        let mut moving_on = stuck;
        moving_on.book_id = next_book;
        moving_on.page = 0;
        moving_on.chapter = 0;
        match storage_command_for_transition(&stuck, &moving_on, 1) {
            Some(StorageCommand::OpenBook { previous, .. }) => assert!(
                previous.is_none(),
                "the book that would not open has no position to close out"
            ),
            other => panic!("expected an open, got {other:?}"),
        }

        // A book that did open still closes out, which is the ordinary case.
        let reading_fine = reading(2, 1, 44);
        let mut switching = reading_fine;
        switching.book_id = next_book;
        switching.page = 0;
        switching.chapter = 0;
        match storage_command_for_transition(&reading_fine, &switching, 1) {
            Some(StorageCommand::OpenBook { previous, .. }) => {
                let departing = previous.expect("a readable book carries its place");
                assert_eq!(departing.screen, 44);
            }
            other => panic!("expected an open, got {other:?}"),
        }
    }

    /// An unreadable book remains selected in the UI but is excluded from
    /// progress writes until content is successfully loaded.
    #[test]
    fn a_book_that_would_not_open_stays_selected_and_off_the_card() {
        let unreadable = ReaderSource::sd(2).book_id();
        let attempting = reading(2, 0, 0);
        assert_eq!(attempting.book_id, unreadable);

        let settled = attempting.apply_library_event(
            CTX,
            LibraryEvent::BookOpenUnreadable {
                book_id: unreadable,
                request_tag: 0,
            },
        );
        assert_eq!(
            settled.book_id, unreadable,
            "the reader asked for this book, so it is still the book"
        );
        assert!(
            settled.book_unreadable(),
            "and it is the one that could not be read"
        );
        assert!(
            !settled.read_request_pending,
            "with the open gate lifted, or the reader is stuck"
        );

        // A load that works settles it, and the book may hold the record
        // again.
        let readable = settled.apply_library_event(
            CTX,
            LibraryEvent::Loaded {
                book_id: unreadable,
                pages: 40,
                complete: true,
                chapters: 2,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(3),
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            },
        );
        assert!(
            !readable.book_unreadable(),
            "a page arrived, so the book is readable after all"
        );
        assert_eq!(readable.page, 3);
    }

    /// An unreadable book leaves the previous durable progress record intact.
    #[test]
    fn a_book_that_would_not_open_leaves_the_durable_record_alone() {
        let readable = ReaderSource::sd(1).book_id();
        let unreadable = ReaderSource::sd(2).book_id();
        let on_a = reading(1, 3, 88);
        assert_eq!(on_a.persisted().book_id, readable);

        let mut attempting_b = on_a;
        attempting_b.book_id = unreadable;
        attempting_b.page = 0;
        attempting_b.chapter = 0;
        let settled = attempting_b.apply_library_event(
            CTX,
            LibraryEvent::BookOpenUnreadable {
                book_id: unreadable,
                request_tag: 0,
            },
        );

        // The app names B, the book the reader chose. The write that would
        // carry B is the one held back: `book_unreadable` is the
        // gate the task checks before sending a progress record.
        assert_eq!(settled.book_id, unreadable);
        assert!(
            settled.book_unreadable(),
            "so no progress write leaves for it, and the card keeps naming A"
        );
    }

    /// Every terminal open event unblocks the open gate.
    #[test]
    fn every_ending_of_an_open_answers_for_it() {
        let book_id = ReaderSource::sd(3).book_id();

        // It landed.
        assert_eq!(
            open_answered_for(&LibraryEvent::Loaded {
                book_id,
                pages: 40,
                complete: true,
                chapters: 2,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(9),
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            }),
            Some(book_id)
        );
        // It refused before it began.
        assert_eq!(
            open_answered_for(&LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch: false,
                catalog_epoch: None,
                request_tag: 0,
            }),
            Some(book_id)
        );
        // It ran to its end and read nothing. The one that carries no
        // navigation metadata, and just as final as the other two.
        assert_eq!(
            open_answered_for(&LibraryEvent::BookOpenUnreadable {
                book_id,
                request_tag: 0,
            }),
            Some(book_id)
        );
        // And events that are not an open ending answer for nothing.
        assert_eq!(
            open_answered_for(&LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: 1,
            }),
            None
        );
        assert_eq!(
            open_answered_for(&LibraryEvent::CustomFont {
                count: 1,
                kept: 1,
                list: 0
            }),
            None
        );
    }

    /// The open gate remains closed while an open is in flight.
    #[test]
    fn the_open_gate_waits_for_that_answer() {
        assert!(!open_gate_may_lift(true, true, false), "open unresolved");
        assert!(!open_gate_may_lift(true, false, true), "a frame in flight");
        assert!(open_gate_may_lift(true, false, false), "answered and idle");
    }

    /// An unreadable open preserves existing page and chapter state, preventing
    /// spurious page clamping and progress writes.
    #[test]
    fn an_unreadable_open_moves_nothing_a_save_would_follow() {
        let at_page = reading(0, 4, 120);
        let book_id = at_page.book_id;
        let before = at_page.persisted();

        // What the storage task would have sent before: an empty store reports
        // one page, and the clamp takes the reader to the top of the book.
        let as_loaded = at_page.apply_library_event(
            CTX,
            LibraryEvent::Loaded {
                book_id,
                pages: 1,
                complete: true,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            },
        );
        assert_eq!(as_loaded.page, 0, "the clamp against an empty store");
        assert_ne!(
            as_loaded.persisted().screen,
            before.screen,
            "which the ordinary post-event save would then write to the card"
        );

        // What it sends now.
        let as_unreadable = at_page.apply_library_event(
            CTX,
            LibraryEvent::BookOpenUnreadable {
                book_id,
                request_tag: 0,
            },
        );
        assert_eq!(as_unreadable.page, 120, "the reader's page is untouched");
        assert_eq!(as_unreadable.chapter, 4, "and so is their chapter");
        assert_eq!(
            as_unreadable.persisted(),
            before,
            "so nothing follows the failure to the card"
        );
        assert!(
            !as_unreadable.read_request_pending,
            "and the open gate lifts, or the reader is stuck"
        );
    }

    /// Every open command is refusable: it may close out a departing book,
    /// fence on a catalog epoch, or meet the Wi-Fi loan. Nothing else is.
    #[test]
    fn an_open_that_can_be_refused_says_so() {
        let state = in_library(0, 3);
        let plain = open_book_command(&state, 0, 1, None, None, None);
        assert!(
            plain.open_may_refuse(),
            "nothing to close out and no catalog named, and the Wi-Fi loan still refuses it"
        );
        assert!(
            open_book_command(&state, 0, 1, Some(state.persisted()), None, None).open_may_refuse(),
            "a switch leaves the reader between two books"
        );
        assert!(
            open_book_command(&state, 0, 1, None, None, Some(EPOCH)).open_may_refuse(),
            "a named catalog can be refused for having been replaced"
        );
        assert!(
            !StorageCommand::ExtendSection {
                request_id: 1,
                book_id: state.book_id,
                index: 0,
                catalog_epoch: None,
                chapter: 0,
                target_pages: 0,
                type_settings: state.type_settings(),
                portrait: is_portrait(state.orientation),
            }
            .open_may_refuse(),
            "only an open is an open"
        );
    }

    /// A row number means something only inside the catalog that produced
    /// it. Storage answers a press with a number, the app opens on it, and a
    /// scan landing between the two would leave that number naming another
    /// book. The open says which catalog it means so storage can refuse it.
    #[test]
    fn a_row_open_names_the_catalog_the_row_came_from() {
        let mut state = in_library(1, 3);
        state.library_browse = LibraryBrowse::Choosing {
            index: 1,
            request_id: 4,
            browse_epoch: EPOCH,
            rescanning: false,
        };
        let opened = state.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 4,
                index: 2,
                catalog_epoch: EPOCH,
            },
        );
        assert_eq!(opened.view, AppView::Reading);
        let command = storage_command_for_transition(&state, &opened, 1);
        assert!(
            matches!(
                command,
                Some(StorageCommand::OpenBook {
                    catalog_epoch: Some(EPOCH),
                    ..
                })
            ),
            "the row open carries its catalog, got {command:?}"
        );

        // A switch that did not come from a row resolves its own index, so
        // it has nothing to be stale against, and naming an epoch there
        // would refuse a good open after any rescan.
        let mut from_home = in_library(0, 3);
        from_home.view = AppView::Home;
        from_home.book_id = ReaderSource::sd(0).book_id();
        let mut reading = from_home;
        reading.view = AppView::Reading;
        reading.book_id = ReaderSource::sd(1).book_id();
        assert!(
            matches!(
                storage_command_for_transition(&from_home, &reading, 1),
                Some(StorageCommand::OpenBook {
                    catalog_epoch: None,
                    ..
                })
            ),
            "a non-row open stays unfenced"
        );
    }

    /// An answer names the press it answers. A row resolved against a
    /// catalog the app has since been told was replaced is refused, and the
    /// refusal has to end that press and no other: a reader who moved on to
    /// a folder is waiting on a newer command, and ending its wait leaves
    /// the response to arrive with nothing expecting it.
    #[test]
    fn a_stale_row_answer_does_not_end_a_newer_move() {
        let mut state = in_folder(1, 2, 1);
        state.library_browse = LibraryBrowse::Leaving {
            request_id: 9,
            browse_epoch: EPOCH,
        };
        let after = state.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 4,
                index: 0,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(
            after.library_browse,
            LibraryBrowse::Leaving {
                request_id: 9,
                browse_epoch: EPOCH
            },
            "the move it did not answer is still being waited on"
        );
        assert_eq!(after.view, AppView::Library, "and nothing opened");
    }

    /// A picked action holds every other press, and Back is documented as
    /// the deliberate exception. Inside a folder Back was spending itself on
    /// the folder instead, so a reader waiting on an action that no answer
    /// was coming for had no press that left.
    #[test]
    fn back_leaves_a_held_library_from_inside_a_folder() {
        let mut state = in_folder(1, 2, 1);
        state.library_menu = LibraryMenu::Busy {
            action: CLEAR,
            index: 1,
            request_id: 3,
        };
        let out = press(state, Button::Back);
        assert_eq!(out.view, AppView::Home, "one press, and it leaves");
        assert_eq!(
            out.library_menu,
            LibraryMenu::None,
            "leaving Library drops the claim to the answer"
        );
        assert!(
            out.library_browse.is_idle(),
            "and asks the card for nothing on the way out"
        );
    }

    /// Back zooms out one level, which below the root is a folder rather
    /// than the whole screen.
    #[test]
    fn back_leaves_a_folder_before_it_leaves_library() {
        let state = in_folder(1, 2, 1);
        let previous = state;
        let leaving = press(state, Button::Back);
        assert_eq!(
            leaving.view,
            AppView::Library,
            "at depth, Back is a level, not the screen"
        );
        assert_eq!(
            leaving.library_browse,
            LibraryBrowse::Leaving {
                request_id: 1,
                browse_epoch: EPOCH
            }
        );
        assert_eq!(
            library_browse_command_for_transition(&previous, &leaving),
            Some(StorageCommand::LeaveLibraryFolder {
                request_id: 1,
                browse_epoch: EPOCH
            })
        );

        // Back at the root is still the way out of Library.
        let out = leaving.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(1),
                browse_epoch: EPOCH,
                depth: 0,
                count: 3,
                books: 2,
                selection: 2,
            },
        );
        assert_eq!(out.library_depth, 0);
        assert_eq!(out.selection, 2, "returning lands on the row left from");
        assert_eq!(press(out, Button::Back).view, AppView::Home);
    }

    /// A move holds the list still: the rows are about to be replaced, so a
    /// press against the ones on screen would act on a listing already gone.
    /// Back is the exception, and it leaves rather than stacking a move.
    #[test]
    fn a_move_in_flight_holds_the_list() {
        let waiting = press(in_folder(1, 2, 1), Button::Confirm);
        assert!(!waiting.library_browse.is_idle());

        assert_eq!(
            press(waiting, Button::Next).selection,
            waiting.selection,
            "the cursor cannot move off the rows being replaced"
        );
        assert_eq!(
            press(waiting, Button::Confirm).library_browse,
            waiting.library_browse,
            "and no second move starts"
        );
        assert_eq!(
            press(waiting, Button::PagePrevious).library_menu,
            LibraryMenu::None,
            "nor does the actions sheet"
        );

        let left = press(waiting, Button::Back);
        assert_eq!(left.view, AppView::Home);
        assert!(
            left.library_browse.is_idle(),
            "leaving drops the claim to the answer"
        );
    }

    /// The answer to a move nobody is waiting on any more settles on nobody:
    /// the reader stays where they went and keeps their cursor. Storage did
    /// move, though, so the rows are the folder it is in.
    #[test]
    fn a_move_walked_away_from_settles_on_nobody() {
        let waiting = press(in_folder(1, 2, 1), Button::Confirm);
        let left = press(waiting, Button::Back);
        let late = left.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(1),
                browse_epoch: EPOCH,
                depth: 4,
                count: 9,
                books: 9,
                selection: 8,
            },
        );
        assert_eq!(late.view, AppView::Home);
        assert!(late.library_browse.is_idle());
        assert_eq!(late.selection, left.selection);
        assert_eq!((late.library_depth, late.library_count), (4, 9));
    }

    /// Back while a Leave is out walks the reader Home, and storage still
    /// leaves the folder. Its answer has nobody waiting, but it says where
    /// storage is, so the rows follow it: the Library reopens at the root
    /// storage is in, not in the folder it left.
    #[test]
    fn a_leave_walked_away_from_still_moves_the_rows() {
        let leaving = press(in_folder(1, 2, 1), Button::Back);
        let outstanding = leaving.library_browse.request_id().expect("a leave is out");
        let home = press(leaving, Button::Back);
        assert_eq!(home.view, AppView::Home);
        assert!(home.library_browse.is_idle());

        let listed = home.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(outstanding),
                browse_epoch: EPOCH,
                depth: 0,
                count: 7,
                books: 0,
                selection: 4,
            },
        );
        assert_eq!(listed.view, AppView::Home);
        assert_eq!(
            (
                listed.library_depth,
                listed.library_count,
                listed.library_books
            ),
            (0, 7, 0)
        );
        assert_eq!(listed.selection, home.selection, "no cursor of its own");
    }

    /// The same for an Enter: storage went into the folder, so the app is in
    /// it too, and Back from the Library leaves it rather than going Home.
    #[test]
    fn an_enter_walked_away_from_still_moves_the_rows() {
        let choosing = press(in_library(3, 4), Button::Confirm);
        let outstanding = choosing.library_browse.request_id().expect("a pick is out");
        let home = press(choosing, Button::Back);
        assert_eq!(home.view, AppView::Home);

        let listed = home.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(outstanding),
                browse_epoch: EPOCH,
                depth: 1,
                count: 14,
                books: 14,
                selection: 0,
            },
        );
        assert_eq!(
            (
                listed.library_depth,
                listed.library_count,
                listed.library_books
            ),
            (1, 14, 14)
        );
        let library = press(listed, Button::Back);
        assert_eq!(library.view, AppView::Library);
        let up = press(library, Button::Back);
        assert!(
            matches!(up.library_browse, LibraryBrowse::Leaving { .. }),
            "Back in the folder leaves it: {:?}",
            up.library_browse
        );
    }

    /// A move replaced by a newer one before its answer came still moved
    /// storage, and the newer one is resolved from there. A Leave that finds
    /// storage at the root is refused with no rows, so the rows follow the
    /// older answer while the newer wait stands.
    #[test]
    fn an_answer_to_a_replaced_move_still_moves_the_rows() {
        let leaving = press(in_folder(1, 2, 1), Button::Back);
        let first = leaving.library_browse.request_id().expect("a leave is out");
        let home = press(leaving, Button::Back);
        let library = press(home, Button::Back);
        assert_eq!((library.view, library.library_depth), (AppView::Library, 1));
        let again = press(library, Button::Back);
        let second = again
            .library_browse
            .request_id()
            .expect("a second leave is out");
        assert_ne!(first, second);

        let listed = again.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(first),
                browse_epoch: EPOCH,
                depth: 0,
                count: 7,
                books: 0,
                selection: 4,
            },
        );
        assert_eq!(
            (
                listed.library_depth,
                listed.library_count,
                listed.library_books
            ),
            (0, 7, 0)
        );
        assert_eq!(
            listed.library_browse, again.library_browse,
            "the newer wait stands"
        );
        assert_eq!(listed.selection, again.selection, "no cursor of its own");

        let refused =
            listed.apply_library_event(CTX, LibraryEvent::RowFailed { request_id: second });
        assert!(refused.library_browse.is_idle());
        assert_eq!(press(refused, Button::Back).view, AppView::Home);
    }

    /// A relist nobody asked for, which a scan produces, is adopted only
    /// when nothing is in flight.
    #[test]
    fn an_unsolicited_listing_yields_to_a_move() {
        let unsolicited = LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: EPOCH,
            depth: 0,
            count: 5,
            books: 4,
            selection: 0,
        };

        let idle = in_folder(1, 2, 1).apply_library_event(CTX, unsolicited);
        assert_eq!((idle.library_count, idle.library_books), (5, 4));
        assert_eq!(idle.library_depth, 0);

        let waiting = press(in_folder(1, 2, 1), Button::Confirm);
        let held = waiting.apply_library_event(CTX, unsolicited);
        assert_eq!(
            (held.library_count, held.library_books),
            (waiting.library_count, waiting.library_books),
            "a move still resolving is not overwritten by a relist",
        );
        assert!(!held.library_browse.is_idle());
    }

    /// A card that answered the scan and then would not answer for the rows
    /// is not a card with no books on it. The reader is at the root with
    /// nothing loaded either way; what the screen says about it differs, and
    /// the count alone cannot carry that.
    #[test]
    fn an_unreadable_library_is_not_an_empty_one() {
        let listed = in_library(2, 5).apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH,
                depth: 0,
                count: 0,
                books: 0,
                selection: 0,
            },
        );
        let unreadable = in_library(2, 5).apply_library_event(
            CTX,
            LibraryEvent::LibraryUnreadable {
                browse_epoch: EPOCH,
            },
        );
        assert_eq!(
            (listed.library_count, listed.library_depth),
            (unreadable.library_count, unreadable.library_depth),
            "both leave the reader at the root with nothing loaded",
        );
        assert_eq!(unreadable.selection, 0);
        assert!(unreadable.library_browse.is_idle());
    }

    /// A move is doomed by the storage task being repositioned, not by the
    /// catalog being replaced. The two come apart: a scan whose recovery is
    /// unfinished declines to rebuild the catalog, so its epoch stands, and
    /// goes back to the library root anyway. A move issued in the folder that
    /// scan just left would be read against the root if it were allowed to
    /// run, where the same row number names a different child of a different
    /// place.
    #[test]
    fn an_unreadable_library_overrules_a_move_from_the_position_it_left() {
        let mut at = in_folder(1, 2, 1);
        at.library_browse_epoch = EPOCH;
        let moving = press(at, Button::Confirm);
        assert_eq!(moving.library_browse.browse_epoch(), Some(EPOCH));

        let newer = moving.apply_library_event(
            CTX,
            LibraryEvent::LibraryUnreadable {
                browse_epoch: EPOCH + 1,
            },
        );
        assert!(
            newer.library_browse.is_idle(),
            "the move was issued somewhere the storage task is not any more",
        );
        assert_eq!(newer.library_depth, 0);
        assert_eq!(newer.library_count, 0);
        assert_eq!(newer.library_browse_epoch, EPOCH + 1);

        // A report from the position the move was issued in leaves it alone,
        // because it can still land there.
        let same = moving.apply_library_event(
            CTX,
            LibraryEvent::LibraryUnreadable {
                browse_epoch: EPOCH,
            },
        );
        assert!(!same.library_browse.is_idle());
        assert_eq!(same.library_depth, moving.library_depth);
    }

    /// The whole sequence, with the catalog deliberately held still: a move
    /// pressed in a folder, a scan that rebuilds nothing but repositions to
    /// the root, and the move's own refusal arriving afterwards. Both ends
    /// have to finish at the root.
    #[test]
    fn a_scan_that_only_repositions_still_dooms_a_move() {
        let mut at = in_folder(1, 2, 1);
        at.library_browse_epoch = EPOCH;
        let moving = press(at, Button::Confirm);
        let outstanding = moving.library_browse.request_id().expect("a move is out");

        // The catalog is untouched, so `Scanned` carries the epoch it always
        // had. It settles nothing on its own.
        let scanned = moving.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: EPOCH,
            },
        );
        assert!(!scanned.library_browse.is_idle());

        let relisted = scanned.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH + 1,
                depth: 0,
                count: 4,
                books: 4,
                selection: 0,
            },
        );
        assert!(
            relisted.library_browse.is_idle(),
            "the reposition doomed the move even though the catalog stood still",
        );
        assert_eq!(relisted.library_depth, 0);

        // And the doomed move's refusal lands on nobody.
        let refused = relisted.apply_library_event(
            CTX,
            LibraryEvent::RowFailed {
                request_id: outstanding,
            },
        );
        assert_eq!(refused.library_depth, 0);
        assert_eq!(refused.library_count, 4);
        assert_eq!(refused.library_browse_epoch, EPOCH + 1);
    }

    /// A row picked in one folder cannot be spent in another: the command
    /// carries the position it was picked in, which is what lets the storage
    /// task refuse it.
    #[test]
    fn a_browse_command_carries_the_position_its_row_was_picked_in() {
        let mut at = in_folder(1, 2, 1);
        at.library_browse_epoch = EPOCH + 3;
        let previous = at;
        let pressed = press(at, Button::Confirm);
        assert!(matches!(
            library_browse_command_for_transition(&previous, &pressed),
            Some(StorageCommand::ChooseLibraryRow { browse_epoch: e, .. }) if e == EPOCH + 3
        ));

        let leaving = press(at, Button::Back);
        assert!(matches!(
            library_browse_command_for_transition(&previous, &leaving),
            Some(StorageCommand::LeaveLibraryFolder { browse_epoch: e, .. }) if e == EPOCH + 3
        ));
    }

    /// A row resolved in a catalog the app has since been told was replaced
    /// opens nothing. This is the half of the fence that catches the ordering
    /// where the scan's `Scanned` overtakes the resolution; the other half is
    /// on the storage side, for the ordering where it does not.
    #[test]
    fn a_row_resolved_in_a_replaced_catalog_opens_nothing() {
        let waiting = press(in_library(1, 3), Button::Confirm);
        let outstanding = waiting.library_browse.request_id().expect("a move is out");
        let rebuilt = waiting.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: EPOCH + 1,
            },
        );

        let answered = rebuilt.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: outstanding,
                index: 1,
                catalog_epoch: EPOCH,
            },
        );
        assert_eq!(
            answered.view,
            AppView::Library,
            "the row number was resolved in a catalog that is gone",
        );
        assert_eq!(
            answered.book_id, rebuilt.book_id,
            "and the reader is left on the book they were already on",
        );
        assert!(answered.library_browse.is_idle(), "and the wait ends");

        // Resolved in the catalog the app holds, it opens as usual.
        let fresh = rebuilt.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: outstanding,
                index: 1,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(fresh.view, AppView::Reading);
        assert_eq!(fresh.book_id, ReaderSource::sd(1).book_id());
    }

    /// Picking a book the catalog lacks makes storage rescan, answer with the
    /// book's new row, then relist the folder. The folder keeps its own row
    /// count, not the catalog total `Scanned` carried.
    #[test]
    fn a_book_picked_before_a_rescan_opens_and_its_folder_keeps_its_rows() {
        let waiting = press(in_folder(0, 1, 0), Button::Confirm);
        let outstanding = waiting.library_browse.request_id().expect("a move is out");
        let rebuilt = waiting.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 56,
                catalog_epoch: EPOCH + 1,
            },
        );
        let opened = rebuilt.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: outstanding,
                index: 7,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert_eq!(opened.view, AppView::Reading);
        assert_eq!(opened.book_id, ReaderSource::sd(7).book_id());
        assert!(opened.library_browse.is_idle());

        let listed = opened.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH,
                depth: 1,
                count: 1,
                books: 1,
                selection: 0,
            },
        );
        assert_eq!(listed.view, AppView::Reading, "the book stays open");
        assert_eq!(listed.book_id, opened.book_id);
        assert_eq!(
            (
                listed.library_depth,
                listed.library_count,
                listed.library_books
            ),
            (1, 1, 1),
            "the folder's own rows, not the catalog total"
        );
    }

    /// A press before the restore lands puts the reader in the built-in guide
    /// with boot settings. `Restored` then switches to the saved book with the
    /// saved settings, and the open that switch owes writes the pointer from
    /// the record it carries: the settings there have to be the restored ones,
    /// or the next boot comes back on boot defaults.
    #[test]
    fn a_switch_made_by_restore_carries_the_restored_settings() {
        let booted = ReaderState::boot();
        let guide = press(booted, Button::Confirm);
        assert_eq!(guide.view, AppView::Reading);
        assert!(!ReaderSource::from_book_id(guide.book_id).is_sd());
        let restored = guide.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(1).book_id(),
                catalog_epoch: 0,
                chapter: 2,
                page: 30,
                page_count: 0,
                reading_orientation: DisplayOrientation::LandscapeButtonsBottom as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: FontSize::Large as u8,
                line_spacing: LineSpacing::Relaxed as u8,
                font_weight: FontWeight::Heavy as u8,
                font_family: FontFamily::Merriweather as u8,
                front_buttons: FrontButtons::PagesLeft as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(restored.font_size, FontSize::Large);
        let Some(StorageCommand::OpenBook {
            previous: Some(departing),
            ..
        }) = storage_command_for_transition(&guide, &restored, 1)
        else {
            panic!("the switch owes an open that closes the guide out");
        };
        let now = restored.persisted();
        assert_eq!(departing.book_id, guide.book_id, "the book being left");
        assert_eq!(
            (
                departing.reading_orientation,
                departing.refresh_policy,
                departing.font_size,
                departing.line_spacing,
                departing.font_weight,
                departing.font_family,
                departing.front_buttons,
            ),
            (
                now.reading_orientation,
                now.refresh_policy,
                now.font_size,
                now.line_spacing,
                now.font_weight,
                now.font_family,
                now.front_buttons,
            ),
            "the restored settings"
        );
    }

    /// The listing a scan sends unasked arrives wherever the reader is. On
    /// a Settings row it brings the folder's rows but leaves the cursor,
    /// which there picks the setting the next Confirm changes.
    #[test]
    fn an_unsolicited_listing_leaves_a_settings_cursor_alone() {
        let mut state = in_library(0, 4);
        state.view = AppView::Settings;
        state.selection = 4;
        let listed = state.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH + 1,
                depth: 0,
                count: 9,
                books: 7,
                selection: 0,
            },
        );
        assert_eq!(listed.view, AppView::Settings);
        assert_eq!(listed.selection, 4, "the Settings row stays put");
        assert_eq!(
            (
                listed.library_count,
                listed.library_books,
                listed.library_browse_epoch
            ),
            (9, 7, EPOCH + 1),
            "the rows are adopted for the next visit"
        );

        let mut state = in_library(0, 4);
        state.view = AppView::Settings;
        state.selection = 4;
        let unreadable = state.apply_library_event(
            CTX,
            LibraryEvent::LibraryUnreadable {
                browse_epoch: EPOCH + 1,
            },
        );
        assert_eq!(unreadable.selection, 4);
        assert_eq!(unreadable.library_count, 0);
    }

    /// In the chapter list the cursor is a chapter; a scan finishing in the
    /// background must not move it to chapter 0, where Confirm would jump
    /// the reader to the start of the book.
    #[test]
    fn an_unsolicited_listing_leaves_a_chapter_cursor_alone() {
        let mut state = reading(2, 5, 120);
        // Landscape, so Confirm opens the list at once instead of first
        // summoning the portrait key sheet.
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        let state = press(state, Button::Confirm);
        assert_eq!((state.view, state.selection), (AppView::Chapters, 5));
        let listed = state.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH + 1,
                depth: 0,
                count: 9,
                books: 9,
                selection: 0,
            },
        );
        assert_eq!(listed.selection, 5, "the chapter cursor stays put");
        let back = press(listed, Button::Confirm);
        assert_eq!((back.view, back.chapter), (AppView::Reading, 5));
    }

    /// In the Library the listing's cursor is the one to take: storage put
    /// it on the row the reader was on, found by name.
    #[test]
    fn an_unsolicited_listing_moves_the_library_cursor() {
        let listed = in_library(3, 4).apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH + 1,
                depth: 0,
                count: 9,
                books: 9,
                selection: 6,
            },
        );
        assert_eq!(listed.selection, 6);
        assert_eq!(listed.render_request(RenderKind::Page).selection, 6);
    }

    /// The book, place and view stay as they were.
    #[test]
    fn saved_settings_restore_without_their_book() {
        let before = in_library(0, 3);
        let restored = before.apply_library_event(
            CTX,
            LibraryEvent::SettingsRestored {
                reading_orientation: 1,
                refresh_policy: 2,
                font_size: 2,
                line_spacing: 2,
                font_weight: 1,
                font_family: 1,
                front_buttons: 1,
                alignment: 1,
                image_mode: 1,
                margins: 0,
                clock_format: 0,
            },
        );
        // Every field differs from the boot default, or adopting it proves nothing.
        assert_ne!(before.orientation, restored.orientation);
        assert_ne!(before.refresh_policy, restored.refresh_policy);
        assert_ne!(before.font_size, restored.font_size);
        assert_ne!(before.line_spacing, restored.line_spacing);
        assert_ne!(before.font_weight, restored.font_weight);
        assert_ne!(before.font_family, restored.font_family);
        assert_ne!(before.front_buttons, restored.front_buttons);
        assert_ne!(before.alignment, restored.alignment);
        assert_ne!(before.image_mode, restored.image_mode);
        assert_eq!(
            restored.orientation,
            DisplayOrientation::LandscapeButtonsTop
        );
        assert_eq!(restored.front_buttons, FrontButtons::PagesLeft);
        assert_eq!(restored.font_size, FontSize::Large);
        assert_eq!(restored.font_family, FontFamily::Merriweather);
        assert_eq!(restored.line_spacing, LineSpacing::Relaxed);
        assert_eq!(restored.font_weight, FontWeight::Heavy);
        assert_eq!(restored.refresh_policy, RefreshPolicy::FullEveryTen);
        assert_eq!(restored.alignment, Alignment::Left);
        assert_eq!(restored.image_mode, ImageMode::Placeholder);
        assert_eq!(
            (
                restored.book_id,
                restored.chapter,
                restored.page,
                restored.view
            ),
            (before.book_id, before.chapter, before.page, before.view),
            "no book came back, so none is named"
        );
        assert!(LibraryEvent::SettingsRestored {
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
        }
        .must_be_delivered());
    }

    /// A row that cannot be acted on ends the wait and moves nothing.
    #[test]
    fn a_row_that_fails_leaves_the_list_alone() {
        let waiting = press(in_folder(1, 2, 1), Button::Confirm);
        let failed = waiting.apply_library_event(CTX, LibraryEvent::RowFailed { request_id: 1 });
        assert!(failed.library_browse.is_idle());
        assert_eq!(failed.view, AppView::Library);
        assert_eq!(failed.selection, waiting.selection);
        assert_eq!(failed.library_count, waiting.library_count);
    }

    /// A move the storage queue refused settles here, or the list stays
    /// frozen on rows nothing is coming to replace.
    #[test]
    fn a_move_whose_command_never_left_settles_as_a_standstill() {
        let waiting = press(in_folder(1, 2, 1), Button::Confirm);
        assert!(!waiting.library_browse.is_idle());

        let settled = waiting.library_browse_rejected();
        assert!(settled.library_browse.is_idle());
        assert_eq!(settled.view, AppView::Library, "nothing moved");
        assert_eq!(settled.selection, waiting.selection);
        assert_eq!(settled.library_count, waiting.library_count);
        // And the list takes presses again.
        assert_eq!(
            press(settled, Button::Next).selection,
            waiting.selection + 1
        );
    }

    /// A rescan landing on top of a move: the scan replaces the catalog and
    /// puts the storage task back at the root, so its relist outranks a move
    /// issued against the catalog it replaced. Without that, the move can
    /// only come back refused, and the screen would keep describing a folder
    /// the storage task has already left while every later command landed on
    /// the root it is actually in.
    #[test]
    fn a_rescan_takes_the_screen_back_from_a_move_it_doomed() {
        let moving = press(in_folder(1, 2, 1), Button::Confirm);
        assert_eq!(moving.library_browse.browse_epoch(), Some(EPOCH));

        let scanned = moving.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 4,
                catalog_epoch: EPOCH + 1,
            },
        );
        assert!(
            !scanned.library_browse.is_idle(),
            "the scan alone does not settle the wait",
        );

        let relisted = scanned.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: EPOCH + 1,
                depth: 0,
                count: 4,
                books: 4,
                selection: 0,
            },
        );
        assert!(
            relisted.library_browse.is_idle(),
            "the newer listing cancels the move it doomed",
        );
        assert_eq!(relisted.library_depth, 0);
        assert_eq!((relisted.library_count, relisted.library_books), (4, 4));

        // The doomed move's refusal then lands on nobody, and the screen
        // still describes the root the storage task is in.
        let refused = relisted.apply_library_event(CTX, LibraryEvent::RowFailed { request_id: 1 });
        assert_eq!(refused.library_depth, 0);
        assert_eq!((refused.library_count, refused.library_books), (4, 4));
        assert!(refused.library_browse.is_idle());
    }

    /// A folder is a place, not a book: the per-book actions sheet does not
    /// open on one.
    #[test]
    fn the_actions_sheet_does_not_open_on_a_folder_row() {
        let on_book = in_folder(1, 2, 1);
        assert_eq!(
            press(on_book, Button::PagePrevious).library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );

        let on_folder = in_folder(2, 2, 1);
        assert_eq!(
            press(on_folder, Button::PagePrevious).library_menu,
            LibraryMenu::None,
        );
    }

    #[test]
    fn library_back_key_returns_home_without_opening() {
        let state = press(ReaderState::boot(), Button::Back).apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 2,
                catalog_epoch: 0,
            },
        );
        let state = press(press(state, Button::Next), Button::Back);
        assert_eq!(state.view, AppView::Home);
        // Browsing did not open anything: the active book is still the
        // scan-time default (first catalog entry), not the browsed row.
        assert_eq!(state.book_id, ReaderSource::sd(0).book_id());
    }

    #[test]
    fn reading_next_previous_bounds_sd_pages() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = 2;
        state.sd_page_count = 2;
        assert_eq!(press(state, Button::Next).page, 1);
        assert_eq!(press(press(state, Button::Next), Button::Next).page, 1);
        assert_eq!(press(press(state, Button::Next), Button::Previous).page, 0);
    }

    #[test]
    fn chapter_selection_changes_reading_chapter() {
        let mut state = ReaderState::boot();
        // Chapter grammar, not orientation: landscape so Confirm acts at
        // once instead of first summoning the portrait key sheet.
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.view = AppView::Reading;
        state.book_id = 1;
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Chapters);
        let state = press(press(state, Button::Next), Button::Confirm);
        assert_eq!(state.view, AppView::Reading);
        assert_eq!(state.chapter, 1);
    }

    /// A restored place is adopted as the card holds it, and the Reading
    /// view opens before the book's own count arrives. A page at the top of
    /// the range steps to the last page the count allows, not past it.
    #[test]
    fn a_page_turn_from_a_restored_page_past_the_count_clamps_to_the_last() {
        let mut state = reading(2, 0, u32::MAX);
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        let turned = press(state, Button::Next);
        assert_eq!(turned.page, 499);
        let turned = press(reading(2, 0, 7_000), Button::PageNext);
        assert_eq!(turned.page, 499);
    }

    /// The chapter list opens on the reader's chapter, which a restored
    /// record names as the card holds it. One at the top of the range wraps
    /// to the first chapter on Next, as any chapter past the count does.
    #[test]
    fn a_chapter_list_from_a_restored_chapter_at_the_top_wraps_to_the_first() {
        let mut state = reading(2, u16::MAX, 0);
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        let list = press(state, Button::Confirm);
        assert_eq!((list.view, list.selection), (AppView::Chapters, u16::MAX));
        assert_eq!(press(list, Button::Next).selection, 0);
    }

    #[test]
    fn sd_chapter_selection_uses_toc_page_target() {
        let mut state = ReaderState::boot();
        // Chapter grammar, not orientation: landscape so Confirm acts at
        // once instead of first summoning the portrait key sheet.
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_page_count = 40;
        state.sd_chapter_count = 3;
        state.sd_chapter_pages[0] = 0;
        state.sd_chapter_pages[1] = 12;
        state.sd_chapter_pages[2] = 24;

        let state = press(state, Button::Confirm);
        let state = press(press(state, Button::Next), Button::Confirm);

        assert_eq!(state.view, AppView::Reading);
        assert_eq!(state.chapter, 1);
        assert_eq!(state.page, 12);
    }

    #[test]
    fn backing_out_of_a_chapter_past_the_page_table_keeps_the_reading_page() {
        let mut state = reading(2, 200, 3000);
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.sd_page_count = 4000;
        state.sd_chapter_count = 322;
        let listed = press(state, Button::Confirm);
        for listed in [listed, press(listed, Button::Next)] {
            let back = press(listed, Button::Back);
            assert_eq!((back.chapter, back.page), (200, 3000));
            let command = storage_command_for_transition(&listed, &back, 1);
            assert!(
                matches!(
                    command,
                    Some(StorageCommand::ExtendSection {
                        chapter: 200,
                        target_pages: 3000,
                        ..
                    })
                ),
                "{command:?}"
            );
            assert!(!progress_owed(&listed, &back, command.as_ref()));
        }
    }

    /// Confirming the chapter being read, in a book with more chapters than
    /// the resident page table holds: the app has no page for it, so the
    /// TOC resolves the jump. An extend would have named page 0 and had it
    /// written as the reader's progress.
    #[test]
    fn confirming_the_current_chapter_past_the_page_table_jumps_by_toc() {
        let mut state = reading(2, 200, 3000);
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.sd_page_count = 4000;
        state.sd_chapter_count = 322;
        let listed = press(state, Button::Confirm);
        assert_eq!((listed.view, listed.selection), (AppView::Chapters, 200));
        let back = press(listed, Button::Confirm);
        assert_eq!((back.view, back.chapter), (AppView::Reading, 200));

        let command = storage_command_for_transition(&listed, &back, 1);
        assert!(
            matches!(
                command,
                Some(StorageCommand::JumpChapter {
                    chapter: 200,
                    origin_chapter: 200,
                    origin_page: 3000,
                    ..
                })
            ),
            "{command:?}"
        );
        assert!(!progress_owed(&listed, &back, command.as_ref()));

        // Inside the table the chapter's page is known, and the same press
        // reloads it directly as before.
        let mut state = reading(2, 5, 120);
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.sd_chapter_pages[5] = 100;
        let listed = press(state, Button::Confirm);
        let back = press(listed, Button::Confirm);
        assert_eq!(back.page, 100);
        assert!(matches!(
            storage_command_for_transition(&listed, &back, 1),
            Some(StorageCommand::ExtendSection {
                chapter: 5,
                target_pages: 100,
                ..
            })
        ));
    }

    #[test]
    fn long_toc_selection_keeps_u16_indices() {
        let ctx = ReducerContext::new(1, 1);
        for chapter_count in [255u16, 256, 257, 322] {
            let mut state = ReaderState::boot();
            state.book_id = ReaderSource::sd(0).book_id();
            state.view = AppView::Chapters;
            state.sd_chapter_count = chapter_count;
            state.selection = chapter_count - 1;
            let state = press(state, Button::Confirm);
            assert_eq!(state.chapter, chapter_count - 1);
            assert_eq!(state.chapter_item_count(ctx), chapter_count);
        }
    }

    #[test]
    fn sd_page_navigation_tracks_chapter_without_wrapping_pages() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 11;
        state.sd_page_count = 40;
        state.sd_chapter_count = 3;
        state.sd_chapter_pages[0] = 0;
        state.sd_chapter_pages[1] = 12;
        state.sd_chapter_pages[2] = 24;

        let state = press(state, Button::Next);

        assert_eq!(state.page, 12);
        assert_eq!(state.chapter, 1);
    }

    #[test]
    fn sd_page_navigation_tracks_chapters_past_first_screen() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_page_count = 400;
        state.sd_chapter_count = 40;
        for (index, page) in state.sd_chapter_pages.iter_mut().take(40).enumerate() {
            *page = (index as u16) * 10;
        }
        state.page = 249;
        state.chapter = 23;

        let state = press(state, Button::Next);

        assert_eq!(state.page, 250);
        assert_eq!(state.chapter, 25);
        assert_eq!(state.selection, 25);
    }

    #[test]
    fn catalog_scan_does_not_auto_open_from_files() {
        let state = press(ReaderState::boot(), Button::Back);
        assert_eq!(state.view, AppView::Library);
        assert!(!state.read_request_pending);

        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 2,
                catalog_epoch: 0,
            },
        );
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.library_count, 2);
        assert!(!state.read_request_pending);
    }

    #[test]
    fn scan_defaults_home_to_first_sd_book_until_restore() {
        let state = ReaderState::boot();
        assert_eq!(state.book_id, 1);

        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: 0,
            },
        );
        assert_eq!(state.book_id, ReaderSource::sd(0).book_id());
        assert_eq!(state.chapter, 0);
        assert_eq!(state.page, 0);

        // Saved progress arriving after the scan wins over the default.
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(2).book_id(),
                catalog_epoch: 0,
                chapter: 4,
                page: 12,
                page_count: 0,
                reading_orientation: DisplayOrientation::LandscapeButtonsBottom as u8,
                refresh_policy: RefreshPolicy::FullOnWake as u8,
                font_size: FontSize::Medium as u8,
                line_spacing: LineSpacing::Normal as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(state.book_id, ReaderSource::sd(2).book_id());

        // A later rescan must not yank the restored book back.
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: 0,
            },
        );
        assert_eq!(state.book_id, ReaderSource::sd(2).book_id());
    }

    #[test]
    fn scan_keeps_an_open_builtin_book() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 3,
                catalog_epoch: 0,
            },
        );
        assert_eq!(state.book_id, 1);
    }

    #[test]
    fn restore_keeps_home_key_selection() {
        let state = ReaderState::boot();
        let home_selection = state.selection;
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(1).book_id(),
                catalog_epoch: 0,
                chapter: 9,
                page: 70,
                page_count: 0,
                reading_orientation: DisplayOrientation::LandscapeButtonsBottom as u8,
                refresh_policy: RefreshPolicy::FullOnWake as u8,
                font_size: FontSize::Medium as u8,
                line_spacing: LineSpacing::Normal as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(state.selection, home_selection);
        assert_eq!(state.chapter, 9);
        assert_eq!(state.page, 70);
    }

    #[test]
    fn library_open_before_scan_stays_in_files() {
        let state = press(ReaderState::boot(), Button::Back);
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.book_id, 1);

        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 2,
                catalog_epoch: 0,
            },
        );
        assert_eq!(state.view, AppView::Library);
        assert_eq!(state.library_count, 2);
    }

    #[test]
    fn settings_change_key_cycles_refresh_policy() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state.selection = 5;
        let state = press(state, Button::Confirm);
        assert_eq!(state.refresh_policy, RefreshPolicy::FullEveryTen);
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Home);
    }

    #[test]
    fn settings_change_key_cycles_the_type_rows() {
        let state = press(ReaderState::boot(), Button::Next);
        assert_eq!(state.selection, 0);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Merriweather);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Literata);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 1);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_size, FontSize::Large);
        let state = press(press(state, Button::Confirm), Button::Confirm);
        assert_eq!(state.font_size, FontSize::Medium);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 2);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_weight, FontWeight::Heavy);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_weight, FontWeight::Normal);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 3);
        let state = press(state, Button::Confirm);
        assert_eq!(state.line_spacing, LineSpacing::Relaxed);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 4);
        let state = press(state, Button::Confirm);
        assert_eq!(state.alignment, Alignment::Left);
        assert_eq!(state.type_settings().alignment, Alignment::Left);
        let state = press(state, Button::Confirm);
        assert_eq!(state.alignment, Alignment::Justified);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 5);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 6);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 7);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 8);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 9);
        assert_eq!(state.margins, Margins::Narrow);
        let state = press(state, Button::Confirm);
        assert_eq!(state.margins, Margins::Book);
        assert_eq!(state.type_settings().margins, Margins::Book);
        let state = press(state, Button::Confirm);
        assert_eq!(state.margins, Margins::Wide);
        let state = press(state, Button::Confirm);
        assert_eq!(state.margins, Margins::Narrow);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 10, "the Key sheet row ends the list");
        assert_eq!(state.reading_keys, ReadingKeys::Sheet);
        let state = press(state, Button::Confirm);
        assert_eq!(state.reading_keys, ReadingKeys::Direct);
        let state = press(state, Button::Confirm);
        assert_eq!(state.reading_keys, ReadingKeys::Sheet);
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 0, "selection wraps after the last row");
    }

    #[test]
    fn settings_frontlight_rows_gate_on_board_capability() {
        let mut state = ReaderState::boot().with_frontlight_available(true);
        state.view = AppView::Settings;
        state.selection = 9;

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 10);
        let state = press(state, Button::Confirm);
        assert_eq!(state.frontlight_brightness, 10);
        let state = press(state, Button::Confirm);
        assert_eq!(state.frontlight_brightness, 25);

        let state = press(state, Button::Next);
        assert_eq!(state.selection, 11);
        let state = press(state, Button::Confirm);
        assert_eq!(state.frontlight_warmth, 25);
        let state = press(state, Button::Confirm);
        assert_eq!(state.frontlight_warmth, 50);

        let req = state.render_request(RenderKind::Page);
        assert!(req.frontlight_available);
        assert_eq!(req.frontlight_brightness, 25);
        assert_eq!(req.frontlight_warmth, 50);

        let persisted = state.persisted();
        assert!(persisted.frontlight_available);
        assert_eq!(persisted.frontlight_brightness, 25);
        assert_eq!(persisted.frontlight_warmth, 50);

        // The Key sheet row comes after the light rows, and steps both ways.
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 12);
        let warmth = state.frontlight_warmth;
        let direct = press(state, Button::PageNext);
        assert_eq!(direct.reading_keys, ReadingKeys::Direct);
        assert_eq!(direct.frontlight_warmth, warmth);
        assert_eq!(
            press(direct, Button::PagePrevious).reading_keys,
            ReadingKeys::Sheet
        );
        let state = press(state, Button::Next);
        assert_eq!(state.selection, 0, "wraps after row 12");

        let restored = state.apply_library_event(
            CTX,
            LibraryEvent::FrontlightRestored(SavedLight {
                brightness: 75,
                warmth: 100,
                auto_warmth: AutoWarmth::OFF,
            }),
        );
        assert_eq!(restored.frontlight_brightness, 75);
        assert_eq!(restored.frontlight_warmth, 100);
    }

    #[test]
    fn settings_change_key_toggles_front_buttons() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state.selection = 7;

        let state = press(state, Button::Confirm);
        assert_eq!(state.front_buttons, FrontButtons::PagesLeft);

        // With the pairs swapped, the physical Next key (second key of the
        // pair now holding back/confirm) carries Confirm's change action,
        // and toggles the setting back.
        let state = press(state, Button::Next);
        assert_eq!(state.front_buttons, FrontButtons::PagesRight);
    }

    #[test]
    fn pages_left_swaps_the_front_pairs_whole() {
        let mut state = ReaderState::boot();
        state.front_buttons = FrontButtons::PagesLeft;
        // The swap is the subject: landscape keeps every press direct, so a
        // summoned portrait key sheet cannot absorb the first one.
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.view = AppView::Reading;

        // Reading: the physical back/confirm pair now turns pages (order
        // kept within the pair), and the old page pair carries back/confirm.
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_page_count = 10;
        state.page = 5;
        assert_eq!(press(state, Button::Back).page, 4);
        assert_eq!(press(state, Button::Confirm).page, 6);
        assert_eq!(press(state, Button::Previous).view, AppView::Home);
        assert_eq!(press(state, Button::Next).view, AppView::Chapters);

        // The side page rail is untouched.
        assert_eq!(press(state, Button::PageNext).page, 6);
    }

    #[test]
    fn home_ignores_the_front_pair_swap() {
        // Home is positional: the same physical key opens the same view
        // whether or not the pairs are swapped, so the title page reads
        // identically for every user.
        let mut state = ReaderState::boot();
        state.front_buttons = FrontButtons::PagesLeft;

        assert_eq!(press(state, Button::Back).view, AppView::Library);
        assert_eq!(press(state, Button::Confirm).view, AppView::Reading);
        assert_eq!(press(state, Button::Previous).view, AppView::Wireless);
        assert_eq!(press(state, Button::Next).view, AppView::Settings);
    }

    #[test]
    fn settings_change_key_cycles_the_three_offered_orientations() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state.selection = 6;

        // Portrait is the boot hold and keeps the front column's order, so
        // Confirm stays Confirm and the first change leaves for landscape.
        let state = press(state, Button::Confirm);
        assert_eq!(
            state.orientation,
            DisplayOrientation::LandscapeButtonsBottom
        );

        let state = press(state, Button::Confirm);
        assert_eq!(state.orientation, DisplayOrientation::LandscapeButtonsTop);

        // Rotated 180 degrees, the physical Previous key sits where Confirm
        // was, so it carries the change action. The cycle wraps back to the
        // boot hold, skipping the unoffered buttons-above portrait.
        let state = press(state, Button::Previous);
        assert_eq!(state.orientation, DisplayOrientation::PortraitButtonsLeft);
    }

    #[test]
    fn portrait_keeps_all_physical_buttons() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::PortraitButtonsLeft;

        assert_eq!(press(state, Button::Back).view, AppView::Library);
        assert_eq!(press(state, Button::Confirm).view, AppView::Reading);

        // The side pair keeps its physical sense: the hardware walk showed
        // the forward key already lands at its natural end in portrait.
        // In Library the side-back key is repurposed: it opens the per-book
        // actions sheet instead of scrolling (the front pair scrolls both
        // ways and side-forward wraps, so navigation survives).
        let mut library = press(state, Button::Back);
        library.library_count = 3;
        library.library_books = 3;
        let next = press(library, Button::PageNext);
        assert_eq!(next.selection, 1);
        let asked = press(next, Button::PagePrevious);
        assert_eq!(asked.selection, 1);
        assert_eq!(
            asked.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
    }

    #[test]
    fn portrait_reading_summons_the_sheet_before_acting() {
        let mut state = press(ReaderState::boot(), Button::Confirm);
        assert_eq!(state.view, AppView::Reading);
        state.orientation = DisplayOrientation::PortraitButtonsLeft;

        // First named-key press summons; the second acts on its label.
        let state = press(state, Button::Confirm);
        assert!(state.reading_overlay.is_bezel_sheet());
        assert_eq!(state.view, AppView::Reading, "summoning is not an action");
        let state = press(state, Button::Confirm);
        assert!(state.reading_overlay.is_none());
        assert_eq!(state.view, AppView::Chapters);

        // Back out of Chapters returns to a sheetless page; Back then
        // summons, and a second Back leaves for Home.
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Reading);
        assert!(state.reading_overlay.is_none());
        let state = press(state, Button::Back);
        assert!(state.reading_overlay.is_bezel_sheet());
        let state = press(state, Button::Back);
        assert_eq!(state.view, AppView::Home);
        assert!(state.reading_overlay.is_none());
    }

    #[test]
    fn portrait_page_turns_never_wait_on_the_sheet() {
        let mut state = press(ReaderState::boot(), Button::Confirm);
        state.orientation = DisplayOrientation::PortraitButtonsLeft;

        // The browse pair pages immediately — no summon toll.
        let chapter_before = state.chapter;
        let state = press(state, Button::Next);
        assert!(state.reading_overlay.is_none());
        assert_ne!(state.chapter, chapter_before, "next paged immediately");

        // And a turn on the side pair dismisses an up sheet.
        let state = press(state, Button::Confirm);
        assert!(state.reading_overlay.is_bezel_sheet());
        let state = press(state, Button::PageNext);
        assert!(state.reading_overlay.is_none());
        assert_eq!(state.view, AppView::Reading);
    }

    /// A portrait page with the key sheet raised over it.
    fn sheet_page(front: FrontButtons) -> (ReaderState, impl Fn(AppView, Button) -> Button) {
        let mut page = reading(0, 2, 17);
        page.orientation = DisplayOrientation::PortraitButtonsLeft;
        page.front_buttons = front;
        let key = move |view, action| {
            physical_key_for(view, DisplayOrientation::PortraitButtonsLeft, front, action).unwrap()
        };
        let sheet = press(page, key(AppView::Reading, Button::Back));
        assert!(sheet.reading_overlay.is_bezel_sheet());
        (sheet, key)
    }

    /// Storage's answer to the sheet's Library: the open book's folder, at
    /// `depth`, with the cursor on the book.
    fn book_folder_listed(library: ReaderState, depth: u8) -> ReaderState {
        let LibraryBrowse::Locating { request_id, .. } = library.library_browse else {
            return library;
        };
        library.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(request_id),
                browse_epoch: library.library_browse_epoch,
                depth,
                count: 9,
                books: 9,
                selection: 4,
            },
        )
    }

    #[test]
    fn the_sheets_library_asks_storage_for_the_open_books_folder() {
        let (sheet, key) = sheet_page(FrontButtons::PagesRight);
        let opened = press(sheet, key(AppView::Reading, Button::Previous));
        let LibraryBrowse::Locating { request_id, .. } = opened.library_browse else {
            panic!("no folder asked for: {:?}", opened.library_browse);
        };
        assert_eq!(
            library_browse_command_for_transition(&sheet, &opened),
            Some(StorageCommand::ShowBookFolder { request_id })
        );
        // The rows are about to change, so only Back acts, as on any move.
        let held = press(opened, Button::Next);
        assert_eq!(
            (held.view, held.selection, held.library_browse),
            (AppView::Library, opened.selection, opened.library_browse)
        );
        assert_eq!(press(opened, Button::Back).view, AppView::Home);

        let listed = book_folder_listed(opened, 1);
        assert!(listed.library_browse.is_idle());
        assert_eq!((listed.library_depth, listed.selection), (1, 4));
        assert_eq!(listed.return_origin(), ReturnOrigin::Reading);

        // A refusal ends the wait on the folder browsing was already in.
        let refused = opened.apply_library_event(CTX, LibraryEvent::RowFailed { request_id });
        assert!(refused.library_browse.is_idle());
        assert_eq!(
            (refused.view, refused.library_depth),
            (AppView::Library, opened.library_depth)
        );
        assert_eq!(refused.return_origin(), ReturnOrigin::Reading);

        // Settings has no folder to find, and neither has a built-in book.
        let settings = press(sheet, key(AppView::Reading, Button::Next));
        assert!(settings.library_browse.is_idle());
        let mut built_in = sheet;
        built_in.book_id = 0;
        let library = press(built_in, key(AppView::Reading, Button::Previous));
        assert_eq!(library.view, AppView::Library);
        assert!(library.library_browse.is_idle());
    }

    #[test]
    fn the_sheets_library_finds_the_book_over_a_relist_still_out() {
        let (sheet, key) = sheet_page(FrontButtons::PagesRight);
        let relisting = sheet.apply_library_event(
            CTX,
            LibraryEvent::TitleIndexReady {
                browse_epoch: sheet.library_browse_epoch,
            },
        );
        let Some(relist) = relisting.library_browse.request_id() else {
            panic!("no relist out: {:?}", relisting.library_browse);
        };

        let opened = press(relisting, key(AppView::Reading, Button::Previous));
        let LibraryBrowse::Locating { request_id, .. } = opened.library_browse else {
            panic!("no folder asked for: {:?}", opened.library_browse);
        };
        assert_ne!(request_id, relist);
        assert_eq!(
            library_browse_command_for_transition(&relisting, &opened),
            Some(StorageCommand::ShowBookFolder { request_id })
        );

        // Storage answers an adoption with an unasked listing under a newer
        // epoch. One already on its way brings its rows and cursor, and the
        // wait stays for the folder's own answer.
        let relisted = opened.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: opened.library_browse_epoch.wrapping_add(1),
                depth: 0,
                count: 3,
                books: 1,
                selection: 2,
            },
        );
        assert_eq!(relisted.library_browse, opened.library_browse);
        assert_eq!((relisted.library_count, relisted.selection), (3, 2));
        assert_eq!(
            relisted.library_browse_epoch,
            opened.library_browse_epoch.wrapping_add(1)
        );
        assert_eq!(
            library_browse_command_for_transition(&opened, &relisted),
            None
        );
        let listed = book_folder_listed(relisted, 1);
        assert!(listed.library_browse.is_idle());
        assert_eq!((listed.library_depth, listed.selection), (1, 4));

        // An adoption storage had not started is refused, and the index is
        // announced again once the folder has answered.
        let refused =
            opened.apply_library_event(CTX, LibraryEvent::RowFailed { request_id: relist });
        let waiting = refused.apply_library_event(
            CTX,
            LibraryEvent::TitleIndexReady {
                browse_epoch: refused.library_browse_epoch,
            },
        );
        assert_eq!(waiting.library_browse, opened.library_browse);
        let listed = book_folder_listed(waiting, 1);
        assert_eq!((listed.library_depth, listed.selection), (1, 4));
        let adopting = listed.apply_library_event(
            CTX,
            LibraryEvent::TitleIndexReady {
                browse_epoch: listed.library_browse_epoch,
            },
        );
        assert!(matches!(
            adopting.library_browse,
            LibraryBrowse::Relisting {
                selection: Some(4),
                ..
            }
        ));
    }

    #[test]
    fn the_key_sheet_opens_settings_and_library_and_back_returns_to_the_page() {
        for front in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
            let (sheet, key) = sheet_page(front);
            for (action, view) in [
                (Button::Next, AppView::Settings),
                (Button::Previous, AppView::Library),
            ] {
                let opened = book_folder_listed(press(sheet, key(AppView::Reading, action)), 0);
                assert_eq!(opened.view, view, "{front:?}");
                assert!(opened.reading_overlay.is_none());
                assert_eq!(opened.return_origin(), ReturnOrigin::Reading);
                assert_eq!(
                    opened.render_request(RenderKind::Page).return_origin,
                    ReturnOrigin::Reading
                );

                let back = press(opened, key(view, Button::Back));
                assert_eq!(
                    (back.view, back.book_id, back.chapter, back.page),
                    (AppView::Reading, sheet.book_id, 2, 17),
                    "{front:?} {view:?}"
                );
                assert!(back.reading_overlay.is_none());
                assert!(!back.page_return);

                // The return opens the book in hand and closes nothing out.
                match storage_command_for_transition(&opened, &back, 9) {
                    Some(StorageCommand::OpenBook {
                        book_id,
                        chapter,
                        target_pages,
                        previous,
                        pointer,
                        resume_at_start,
                        ..
                    }) => {
                        assert_eq!((book_id, chapter, target_pages), (sheet.book_id, 2, 17));
                        assert_eq!((previous, pointer), (None, None));
                        assert!(!resume_at_start);
                    }
                    other => panic!("expected an open of the book in hand, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn the_front_pair_turns_pages_until_the_sheet_is_up() {
        let (sheet, key) = sheet_page(FrontButtons::PagesRight);
        let mut page = sheet;
        page.reading_overlay = ReadingOverlay::None;
        for (action, to) in [(Button::Next, 18), (Button::Previous, 16)] {
            let turned = press(page, key(AppView::Reading, action));
            assert_eq!((turned.view, turned.page), (AppView::Reading, to));
        }
        // The side pair still turns with the sheet up, and closes it.
        for (action, to) in [(Button::PageNext, 18), (Button::PagePrevious, 16)] {
            let turned = press(sheet, key(AppView::Reading, action));
            assert_eq!((turned.view, turned.page), (AppView::Reading, to));
            assert!(turned.reading_overlay.is_none());
        }
    }

    #[test]
    fn the_way_back_to_the_page_ends_with_the_screen_the_sheet_opened() {
        let (sheet, key) = sheet_page(FrontButtons::PagesRight);

        // Settings opened from Home returns Home, after one the sheet opened.
        let settings = press(sheet, key(AppView::Reading, Button::Next));
        let page = press(settings, Button::Back);
        let mut page = page;
        page.reading_keys = ReadingKeys::Direct;
        let home = press(page, Button::Back);
        assert_eq!(home.view, AppView::Home);
        for action in [Button::Next, Button::Back] {
            let opened = press(home, action);
            assert_eq!(opened.return_origin(), ReturnOrigin::Home);
            assert_eq!(press(opened, Button::Back).view, AppView::Home);
        }

        // A refused return leaves a Settings whose Back goes Home.
        let returned = press(settings, Button::Back);
        let refused = returned.restore_after_failed_open(settings.open_rollback());
        assert_eq!(refused.view, AppView::Settings);
        assert_eq!(refused.return_origin(), ReturnOrigin::Home);
        assert_eq!(press(refused, Button::Back).view, AppView::Home);

        // Below the library root, Back goes up a folder and keeps the way.
        let folder = book_folder_listed(press(sheet, key(AppView::Reading, Button::Previous)), 1);
        let leaving = press(folder, Button::Back);
        assert_eq!(leaving.view, AppView::Library);
        assert!(!leaving.library_browse.is_idle());
        assert!(leaving.page_return);
    }

    #[test]
    fn a_book_picked_in_the_sheets_library_is_a_row_open() {
        let (sheet, key) = sheet_page(FrontButtons::PagesRight);
        let library = book_folder_listed(press(sheet, key(AppView::Reading, Button::Previous)), 1);
        assert_eq!(library.view, AppView::Library);
        let mut choosing = library;
        choosing.library_browse = LibraryBrowse::Choosing {
            index: 0,
            request_id: 4,
            browse_epoch: library.library_browse_epoch,
            rescanning: false,
        };
        let mut picked = choosing;
        picked.view = AppView::Reading;
        picked.library_browse = LibraryBrowse::Idle;
        // The same book id, picked from its row, still closes the book out.
        match storage_command_for_transition(&choosing, &picked, 9) {
            Some(StorageCommand::OpenBook { previous, .. }) => assert!(previous.is_some()),
            other => panic!("expected a row open, got {other:?}"),
        }
    }

    /// A portrait page with the Key sheet off, and the raw key that arrives
    /// as `action` on `view` under its front-key settings.
    fn direct_page(front: FrontButtons) -> (ReaderState, impl Fn(AppView, Button) -> Button) {
        let mut page = reading(0, 2, 17);
        page.orientation = DisplayOrientation::PortraitButtonsLeft;
        page.front_buttons = front;
        page.reading_keys = ReadingKeys::Direct;
        let key = move |view, action| {
            physical_key_for(view, DisplayOrientation::PortraitButtonsLeft, front, action).unwrap()
        };
        (page, key)
    }

    #[test]
    fn direct_reading_keys_act_on_the_first_portrait_press() {
        for front in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
            let (page, key) = direct_page(front);

            let home = press(page, key(AppView::Reading, Button::Back));
            assert_eq!(home.view, AppView::Home, "{front:?}");
            assert!(home.reading_overlay.is_none());

            let contents = press(page, key(AppView::Reading, Button::Confirm));
            assert_eq!(contents.view, AppView::Chapters, "{front:?}");
            assert!(contents.reading_overlay.is_none());

            // Closing Contents lands on the page it was opened from.
            let back = press(contents, key(AppView::Chapters, Button::Back));
            assert_eq!(
                (back.view, back.chapter, back.page),
                (AppView::Reading, 2, 17)
            );
            assert!(back.reading_overlay.is_none());

            // The front pair and the side pair both turn pages with the sheet off.
            for (action, to) in [
                (Button::Next, 18),
                (Button::Previous, 16),
                (Button::PageNext, 18),
                (Button::PagePrevious, 16),
            ] {
                let turned = press(page, key(AppView::Reading, action));
                assert_eq!((turned.view, turned.page), (AppView::Reading, to));
                assert!(turned.reading_overlay.is_none());
            }
        }
    }

    #[test]
    fn a_held_direct_key_does_not_act_again_where_it_lands() {
        let held = |state: ReaderState, button| {
            state.apply_input(
                CTX,
                InputEvent::ButtonRepeat {
                    button,
                    battery_percent: CTX_BATTERY,
                },
            )
        };
        for front in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
            let (page, key) = direct_page(front);
            for action in [Button::Back, Button::Confirm] {
                let raw = key(AppView::Reading, action);
                let landed = press(page, raw);
                assert_ne!(landed.view, AppView::Reading);
                let mut after = landed;
                for _ in 0..5 {
                    after = held(after, raw);
                }
                assert_eq!(after, landed, "{front:?} {action:?}");
            }
        }
    }

    #[test]
    fn a_held_key_stops_at_the_screen_it_opens() {
        let held = |state: ReaderState, button| {
            state.apply_input(
                CTX,
                InputEvent::ButtonRepeat {
                    button,
                    battery_percent: CTX_BATTERY,
                },
            )
        };

        // Home's Wireless key is the Wireless screen's forget key.
        let wireless = press(with_saved_network(ReaderState::boot()), Button::Previous);
        assert_eq!(
            (wireless.view, wireless.sync_status),
            (AppView::Wireless, SyncStatus::Idle)
        );
        assert_eq!(held(wireless, Button::Previous), wireless);
        // A new press of the same key acts as usual.
        assert_eq!(
            press(wireless, Button::Previous).sync_status,
            SyncStatus::ForgetPending
        );

        // With the sheet on and the pairs swapped, a held Back raises the
        // sheet, goes Home and stops there.
        let mut page = reading(0, 2, 17);
        page.orientation = DisplayOrientation::PortraitButtonsLeft;
        page.front_buttons = FrontButtons::PagesLeft;
        let back = physical_key_for(
            AppView::Reading,
            page.orientation,
            page.front_buttons,
            Button::Back,
        )
        .unwrap();
        let mut state = press(page, back);
        assert!(state.reading_overlay.is_bezel_sheet());
        for _ in 0..4 {
            state = held(state, back);
        }
        assert_eq!(state.view, AppView::Home);

        // A held page key still turns page after page.
        let mut state = press(page, Button::PageNext);
        for _ in 0..3 {
            state = held(state, Button::PageNext);
        }
        assert_eq!((state.view, state.page), (AppView::Reading, 21));

        // Only the key that changed the screen is stopped. Another key held
        // on the new screen repeats as usual.
        let mut contents = reading(0, 2, 17);
        contents.orientation = DisplayOrientation::LandscapeButtonsBottom;
        let confirm = physical_key_for(
            AppView::Reading,
            contents.orientation,
            contents.front_buttons,
            Button::Confirm,
        )
        .unwrap();
        let contents = press(contents, confirm);
        assert_eq!(contents.view, AppView::Chapters);
        assert_eq!(held(contents, confirm), contents);
        let next = physical_key_for(
            AppView::Chapters,
            contents.orientation,
            contents.front_buttons,
            Button::Next,
        )
        .unwrap();
        assert_ne!(held(contents, next).selection, contents.selection);
    }

    #[test]
    fn a_key_held_through_a_library_pick_stops_at_the_book() {
        // With the pairs swapped, the key that picks a row is a repeat key,
        // and on a page it opens Contents.
        for keys in [ReadingKeys::Sheet, ReadingKeys::Direct] {
            let (mut library, key) = direct_page(FrontButtons::PagesLeft);
            library.reading_keys = keys;
            library.view = AppView::Library;
            library.library_books = 4;
            library.selection = 1;
            let confirm = key(AppView::Library, Button::Confirm);

            let picking = press(library, confirm);
            let Some(request_id) = picking.library_browse.request_id() else {
                panic!("no pick out: {:?}", picking.library_browse);
            };
            let opened = picking.apply_library_event(
                CTX,
                LibraryEvent::RowIsBook {
                    request_id,
                    index: 1,
                    catalog_epoch: picking.catalog_epoch,
                },
            );
            assert_eq!(opened.view, AppView::Reading);

            let held = opened.apply_input(
                CTX,
                InputEvent::ButtonRepeat {
                    button: confirm,
                    battery_percent: CTX_BATTERY,
                },
            );
            assert_eq!(held, opened, "{keys:?}");
            // A new press of the same key acts as usual.
            assert_ne!(press(opened, confirm), opened, "{keys:?}");
        }
    }

    #[test]
    fn the_key_sheet_setting_leaves_the_other_holds_and_the_default_alone() {
        assert_eq!(ReaderState::boot().reading_keys, ReadingKeys::Sheet);

        // Landscape acts on the first press under either value.
        for keys in [ReadingKeys::Sheet, ReadingKeys::Direct] {
            for orientation in [
                DisplayOrientation::LandscapeButtonsBottom,
                DisplayOrientation::LandscapeButtonsTop,
            ] {
                let mut page = reading(0, 2, 17);
                page.orientation = orientation;
                page.reading_keys = keys;
                let key = |action| {
                    physical_key_for(AppView::Reading, orientation, page.front_buttons, action)
                        .unwrap()
                };
                assert_eq!(press(page, key(Button::Back)).view, AppView::Home);
                assert_eq!(press(page, key(Button::Confirm)).view, AppView::Chapters);
            }
        }

        // With the sheet on, portrait still asks first.
        let mut page = reading(0, 2, 17);
        page.orientation = DisplayOrientation::PortraitButtonsLeft;
        let asked = press(page, Button::Back);
        assert_eq!(asked.view, AppView::Reading);
        assert!(asked.reading_overlay.is_bezel_sheet());
    }

    #[test]
    fn the_key_sheet_setting_is_saved_beside_the_front_pair_side() {
        let saved = |front_buttons| LibraryEvent::SettingsRestored {
            reading_orientation: 0,
            refresh_policy: 0,
            font_size: FontSize::Medium as u8,
            line_spacing: LineSpacing::Normal as u8,
            font_weight: 0,
            font_family: 0,
            front_buttons,
            alignment: 0,
            image_mode: 0,
            margins: 0,
            clock_format: 0,
        };
        for front in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
            for keys in [ReadingKeys::Sheet, ReadingKeys::Direct] {
                let mut state = ReaderState::boot();
                state.front_buttons = front;
                state.reading_keys = keys;
                let byte = state.persisted().front_buttons;
                assert_eq!(byte, front as u8 | (keys as u8) << 1);
                assert_eq!(
                    state.render_request(RenderKind::Page).front_keys.as_u8(),
                    byte
                );
                assert_eq!(
                    PointerSettings::from_persisted(state.persisted()).front_buttons,
                    byte
                );

                let restored = ReaderState::boot().apply_library_event(CTX, saved(byte));
                assert_eq!(
                    (restored.front_buttons, restored.reading_keys),
                    (front, keys)
                );
                // A byte no firmware writes changes neither setting.
                let kept = restored.apply_library_event(CTX, saved(8));
                assert_eq!((kept.front_buttons, kept.reading_keys), (front, keys));
            }
        }
        // Firmware from before the setting saved 0 or 1, which keep the sheet.
        for byte in [0, 1] {
            let old = ReaderState::boot().apply_library_event(CTX, saved(byte));
            assert_eq!(old.reading_keys, ReadingKeys::Sheet);
            assert_eq!(old.front_buttons as u8, byte);
        }
        assert_eq!(FrontKeys::DEFAULT.as_u8(), 0);
        assert_eq!(FrontKeys::from_u8(4), None);
    }

    #[test]
    fn landscape_reading_keeps_direct_key_mappings() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Reading);

        // No sheet in landscape: Confirm opens Chapters on the first press.
        let state = press(state, Button::Confirm);
        assert_eq!(state.view, AppView::Chapters, "no sheet in landscape");
        assert!(state.reading_overlay.is_none());
    }

    #[test]
    fn landscape_top_rotates_front_button_mapping() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::LandscapeButtonsTop;

        assert_eq!(press(state, Button::Back).view, AppView::Settings);
        assert_eq!(press(state, Button::Confirm).view, AppView::Wireless);
        assert_eq!(press(state, Button::Previous).view, AppView::Reading);
        assert_eq!(press(state, Button::Next).view, AppView::Library);
    }

    #[test]
    fn landscape_top_swaps_page_buttons() {
        let mut state = press(ReaderState::boot(), Button::Back);
        state.library_count = 3;
        state.library_books = 3;
        state.orientation = DisplayOrientation::LandscapeButtonsTop;

        let next = press(state, Button::PagePrevious);
        assert_eq!(next.selection, 1);

        // The physically-lower key maps to logical side-back, which in
        // Library opens the per-book actions sheet (see the portrait test
        // above for the repurpose rationale).
        let asked = press(next, Button::PageNext);
        assert_eq!(asked.selection, 1);
        assert_eq!(
            asked.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
    }

    #[test]
    fn settings_typeface_cycles_custom_only_when_available() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state = state.apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 1,
                kept: 1,
                list: 0,
            },
        );
        assert_eq!(state.selection, 0);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Merriweather);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Custom);
        let state = press(state, Button::Confirm);
        assert_eq!(state.font_family, FontFamily::Literata);
    }

    #[test]
    fn removing_custom_font_falls_back_to_literata() {
        let mut state = ReaderState::boot();
        state.custom_font_available = true;
        state.font_family = FontFamily::Custom;
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 0,
                kept: 0,
                list: 0,
            },
        );
        assert_eq!(state.font_family, FontFamily::Literata);
        assert!(!state.custom_font_available);
    }

    #[test]
    fn settings_typeface_cycles_through_every_pack_on_the_card() {
        let mut state = press(ReaderState::boot(), Button::Next);
        state = state.apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 3,
                kept: 0,
                list: 0,
            },
        );
        let mut seen = [(FontFamily::Literata, 0); 6];
        for typeface in &mut seen {
            state = press(state, Button::Confirm);
            *typeface = (state.font_family, state.font_pack);
        }
        assert_eq!(
            seen,
            [
                (FontFamily::Merriweather, 0),
                (FontFamily::Custom, 0),
                (FontFamily::Custom, 1),
                (FontFamily::Custom, 2),
                (FontFamily::Literata, 0),
                (FontFamily::Merriweather, 0),
            ]
        );
    }

    #[test]
    fn a_pack_list_that_moves_the_chosen_pack_falls_back_to_literata() {
        let mut state = ReaderState::boot().apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 3,
                kept: 0,
                list: 0,
            },
        );
        state.font_family = FontFamily::Custom;
        state.font_pack = 2;
        let typeface = |event| {
            let next = state.apply_library_event(CTX, event);
            (next.font_family, next.font_pack)
        };
        let same = LibraryEvent::CustomFont {
            count: 4,
            kept: 0b0111,
            list: 0,
        };
        assert_eq!(typeface(same), (FontFamily::Custom, 2));
        // Place 2 names another pack now.
        let moved = LibraryEvent::CustomFont {
            count: 3,
            kept: 0b011,
            list: 0,
        };
        assert_eq!(typeface(moved), (FontFamily::Literata, 0));
        let shorter = LibraryEvent::CustomFont {
            count: 2,
            kept: 0b111,
            list: 0,
        };
        assert_eq!(typeface(shorter), (FontFamily::Literata, 0));
    }

    /// A page counted in a pack is not taken for a page of the pack that
    /// takes its place, in the state and in a rollback alike.
    #[test]
    fn a_page_counted_in_a_lost_pack_is_not_current_in_the_next_one() {
        let mut state = ReaderState::boot().apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 3,
                kept: 0,
                list: 0,
            },
        );
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = 5;
        state.font_family = FontFamily::Custom;
        state.font_pack = 1;
        state.stamp_page_layout();
        let counted = state.page_layout;
        let resolves = |state: &ReaderState| {
            let command = open_book_command(state, 0, 1, None, None, None);
            matches!(
                command,
                StorageCommand::OpenBook {
                    resolve_place: true,
                    ..
                }
            )
        };
        for (kept, current) in [(0b010, true), (0b101, false)] {
            let mut rollback = state.open_rollback();
            rollback.font_packs_rescanned(kept);
            let mut next = state.apply_library_event(
                CTX,
                LibraryEvent::CustomFont {
                    count: 3,
                    kept,
                    list: 0,
                },
            );
            assert_eq!(reading_typeface_lost(&state, &next), !current);
            assert_eq!(rollback.page_layout, next.page_layout);
            assert_eq!(next.page_layout == counted, current);
            // The reader chooses the pack that is at that place now.
            next.font_family = FontFamily::Custom;
            next.font_pack = 1;
            assert_eq!(resolves(&next), !current, "{kept:#b}");
        }
    }

    /// An open says which pack list its place counts in, as a saved state
    /// does, so storage can tell a place that changed hands on the way.
    #[test]
    fn an_open_names_the_pack_list_its_place_counts_in() {
        let mut state = ReaderState::boot().apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 3,
                kept: 0,
                list: 5,
            },
        );
        state.book_id = ReaderSource::sd(0).book_id();
        let list_of = |state: &ReaderState| match open_book_command(state, 0, 1, None, None, None) {
            StorageCommand::OpenBook { font_list, .. } => font_list,
            other => panic!("expected an open, got {other:?}"),
        };
        assert_eq!(list_of(&state), 0, "a built-in family names no list");
        state.font_family = FontFamily::Custom;
        state.font_pack = 2;
        assert_eq!(list_of(&state), 5);
        assert_eq!(list_of(&state), state.persisted().font_list);
    }

    #[test]
    fn the_saved_typeface_names_the_pack_as_well_as_the_family() {
        let with_packs = |count| {
            ReaderState::boot().apply_library_event(
                CTX,
                LibraryEvent::CustomFont {
                    count,
                    kept: 0,
                    list: 0,
                },
            )
        };
        let mut state = with_packs(3);
        state.font_family = FontFamily::Custom;
        state.font_pack = 2;
        let saved = state.persisted().font_family;
        assert_eq!(saved, 4);
        assert_eq!(state.type_settings().pack, 2);
        assert_eq!(state.render_request(RenderKind::Page).font_pack, 2);
        let restored = |count| {
            let next = with_packs(count).apply_library_event(
                CTX,
                LibraryEvent::SettingsRestored {
                    reading_orientation: 0,
                    refresh_policy: 0,
                    font_size: 0,
                    line_spacing: 0,
                    font_weight: 0,
                    font_family: saved,
                    front_buttons: 0,
                    alignment: 0,
                    image_mode: 0,
                    margins: 0,
                    clock_format: 0,
                },
            );
            (next.font_family, next.font_pack)
        };
        assert_eq!(restored(3), (FontFamily::Custom, 2));
        // A pack past the end of the card's list is no typeface.
        assert_eq!(restored(2), (FontFamily::Literata, 0));

        // Two packs are two layouts. A built-in family is one, whatever
        // pack was chosen before it.
        let stamp = state.layout_stamp();
        state.font_pack = 1;
        assert_ne!(state.layout_stamp(), stamp);
        state.set_typeface(FontFamily::Merriweather, 1);
        assert_eq!(state.font_pack, 0);
    }

    #[test]
    fn library_restore_updates_progress_and_preferences() {
        let state = ReaderState::boot().apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: 2,
                catalog_epoch: 0,
                chapter: 4,
                page: 12,
                page_count: 0,
                reading_orientation: DisplayOrientation::PortraitButtonsRight as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: FontSize::Large as u8,
                line_spacing: LineSpacing::Compact as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(state.book_id, 2);
        assert_eq!(state.chapter, 4);
        assert_eq!(state.page, 12);
        assert_eq!(state.orientation, DisplayOrientation::PortraitButtonsRight);
        assert_eq!(state.refresh_policy, RefreshPolicy::FastOnly);
        assert_eq!(state.font_size, FontSize::Large);
        assert_eq!(state.line_spacing, LineSpacing::Compact);
    }

    #[test]
    fn restore_with_unknown_page_count_clears_previous_book_bounds() {
        let book_a = ReaderSource::sd(0).book_id();
        let book_b = ReaderSource::sd(1).book_id();

        // Book A is active and loads completely with 200 pages.
        let mut state = ReaderState::boot();
        state.book_id = book_a;
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Loaded {
                book_id: book_a,
                pages: 200,
                complete: true,
                chapters: 10,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: None,
                text_replaced: true,
                request_tag: 0,
                #[cfg(feature = "touch-ui")]
                place_pending: false,
                #[cfg(feature = "touch-ui")]
                jump_landing: JumpLanding::Chosen,
                layout_stamp: None,
            },
        );
        assert_eq!(state.sd_page_count, 200);
        assert_eq!(state.sd_total_pages, 200);

        // Later, book B is restored with an unknown page count (0).
        let state = state.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: book_b,
                catalog_epoch: 0,
                chapter: 3,
                page: 50,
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
        assert_eq!(state.book_id, book_b);
        assert_eq!(state.page, 50);
        assert_eq!(
            state.sd_page_count, 0,
            "previous book's page bound must not leak"
        );
        assert_eq!(
            state.sd_total_pages, 0,
            "previous book's total pages must not leak"
        );
    }

    #[test]
    fn refresh_plan_fully_refreshes_a_frame_with_a_picture_and_cleans_the_one_after_it() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        let request = state.render_request(RenderKind::Page);
        planner.record_render_showing(request, RefreshMode::Full, false);

        // A page turn inside the book is a fast diff, as it always was.
        state.page = 1;
        let text = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(text, false), RefreshMode::Fast);
        planner.record_render_showing(text, RefreshMode::Fast, false);

        // The page with a picture takes the full refresh, and so does a
        // second in a row. The page of text that replaces them takes the
        // clean; the one after that is a fast diff again.
        state.page = 2;
        let picture = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(picture, true), RefreshMode::Full);
        planner.record_render_showing(picture, RefreshMode::Full, true);
        assert!(planner.last_showed_picture());
        state.page = 3;
        let second = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(second, true), RefreshMode::Full);
        planner.record_render_showing(second, RefreshMode::Full, true);
        state.page = 4;
        let after = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(after, false), RefreshMode::FastClean);
        planner.record_render_showing(after, RefreshMode::FastClean, false);
        assert!(!planner.last_showed_picture());
        state.page = 5;
        let later = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(later, false), RefreshMode::Fast);
    }

    #[test]
    fn refresh_plan_gives_home_the_same_refresh_with_a_cover_as_without() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        let page = state.render_request(RenderKind::Page);
        planner.record_render_showing(page, RefreshMode::Full, false);

        // Home takes the clean after a page of text, cover or no cover. A
        // page with a picture would take the full refresh.
        state.view = AppView::Home;
        let home = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(home, false), RefreshMode::FastClean);
        assert_eq!(planner.mode_for_frame(home, true), RefreshMode::Full);
        assert_eq!(planner.mode_for_cover_frame(home), RefreshMode::FastClean);
        planner.record_render_showing(home, RefreshMode::FastClean, true);

        // Moving the selection repaints Home over the same cover, so it
        // takes a fast diff where the frame after a picture page cleans.
        state.selection = 1;
        let moved = state.render_request(RenderKind::Page);
        assert_eq!(moved.view, AppView::Home);
        assert_eq!(planner.mode_for_frame(moved, false), RefreshMode::FastClean);
        assert_eq!(planner.mode_for_cover_frame(moved), RefreshMode::Fast);
        planner.record_render_showing(moved, RefreshMode::Fast, true);

        // A Home drawn without its cover, as during a wireless session, has
        // another layout. The cover that arrives over it cleans.
        let mut bare = planner;
        bare.record_render_showing(moved, RefreshMode::Fast, false);
        assert_eq!(bare.mode_for_frame(moved, false), RefreshMode::Fast);
        assert_eq!(bare.mode_for_cover_frame(moved), RefreshMode::FastClean);

        // Turned to another hold, the cover stands somewhere else and the
        // whole frame is redrawn, which cleans.
        let mut turned = moved;
        turned.orientation = DisplayOrientation::LandscapeButtonsTop;
        assert_ne!(turned.orientation, moved.orientation);
        assert_eq!(planner.mode_for_cover_frame(turned), RefreshMode::FastClean);

        // The frame that replaces Home is another view, which cleans.
        state.view = AppView::Library;
        let library = state.render_request(RenderKind::Page);
        assert_eq!(
            planner.mode_for_frame(library, false),
            RefreshMode::FastClean
        );

        // The first frame after a sleep follows the wake rule, whose answer
        // depends on the refresh setting, and a cold boot refreshes fully.
        planner.record_sleep(true);
        assert_eq!(planner.mode_for_cover_frame(home), planner.mode_for(home));
        let mut clean_wake = home;
        clean_wake.refresh_policy = RefreshPolicy::FullEveryTen;
        assert_eq!(
            planner.mode_for_cover_frame(clean_wake),
            RefreshMode::FastClean
        );
        assert_eq!(
            RefreshPlanner::new().mode_for_cover_frame(home),
            RefreshMode::Full
        );
    }

    #[test]
    fn refresh_plan_picture_rule_leaves_policies_without_fast_refresh_alone() {
        let mut full_only = RefreshPlanner::new().with_fast_refresh_enabled(false);
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.refresh_policy = RefreshPolicy::FastOnly;
        let request = state.render_request(RenderKind::Page);
        full_only.record_render_showing(request, RefreshMode::Full, false);
        state.page = 1;
        let picture = state.render_request(RenderKind::Page);
        assert_eq!(full_only.mode_for_frame(picture, true), RefreshMode::Full);

        // A sleep forgets the picture: the wake render's rule stands alone,
        // and the page turn after it is a fast diff.
        let mut planner = RefreshPlanner::new();
        planner.record_render_showing(request, RefreshMode::Full, true);
        planner.record_sleep(true);
        assert_eq!(
            planner.mode_for_frame(request, false),
            RefreshMode::FastClean
        );
        planner.record_render(request, RefreshMode::FastClean);
        state.page = 2;
        let turned = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(turned, false), RefreshMode::Fast);

        // A picture is the wake render: the full refresh, not the clean the
        // wake alone would take.
        let mut planner = RefreshPlanner::new();
        planner.record_sleep(true);
        assert_eq!(
            planner.mode_for_frame(picture, false),
            RefreshMode::FastClean
        );
        assert_eq!(planner.mode_for_frame(picture, true), RefreshMode::Full);
    }

    #[test]
    fn refresh_plan_cleans_after_type_settings_change() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        state.font_size = FontSize::Large;
        assert_eq!(
            planner.mode_for(state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );

        state.alignment = Alignment::Left;
        assert_eq!(
            planner.mode_for(state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn refresh_plan_cleans_after_orientation_change() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        state.orientation = DisplayOrientation::LandscapeButtonsTop;
        assert_eq!(
            planner.mode_for(state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn a_wake_into_reading_opens_the_restored_book_as_continue_would() {
        let restored = LibraryEvent::Restored {
            book_id: ReaderSource::sd(1).book_id(),
            catalog_epoch: 0,
            chapter: 9,
            page: 70,
            page_count: 300,
            reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
            refresh_policy: RefreshPolicy::FastOnly as u8,
            font_size: FontSize::Medium as u8,
            line_spacing: LineSpacing::Normal as u8,
            font_weight: FontWeight::Normal as u8,
            font_family: FontFamily::Literata as u8,
            front_buttons: FrontButtons::PagesRight as u8,
            alignment: 0,
            image_mode: 0,
            margins: 0,
            clock_format: 0,
        };
        let woken = ReaderState::boot_into_reading().apply_library_event(CTX, restored);
        assert_eq!(woken.view, AppView::Reading);
        assert!(!woken.read_request_pending);

        let home = ReaderState::boot().apply_library_event(CTX, restored);
        assert_eq!(home.view, AppView::Home);
        let continued = apply_home_action(home, HomeAction::Read);
        assert!(continued == woken);

        // A key pressed on Home before the position arrives takes over.
        let state = press(ReaderState::boot_into_reading(), Button::Back);
        assert!(!state.read_request_pending);

        // With no card book to open, the wake lands on Home.
        let builtin = ReaderState::boot_into_reading().apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: 1,
                catalog_epoch: 0,
                chapter: 0,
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
        assert_eq!(builtin.view, AppView::Home);
        assert!(!builtin.read_request_pending);

        // An empty scan or unreadable card (e.g. SD card removed while asleep)
        // also clears the wake-into-reading intent and lands on Home.
        let empty_scan = ReaderState::boot_into_reading().apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 1,
            },
        );
        assert_eq!(empty_scan.view, AppView::Home);
        assert!(!empty_scan.read_request_pending);

        let unreadable = ReaderState::boot_into_reading()
            .apply_library_event(CTX, LibraryEvent::LibraryUnreadable { browse_epoch: 1 });
        assert_eq!(unreadable.view, AppView::Home);
        assert!(!unreadable.read_request_pending);

        // A positive scan before restore stamps page_layout for its provisional
        // page; Restored must clear that stamp so the automatic wake open still
        // resolves the stored content place.
        let scanned = ReaderState::boot_into_reading().apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 2,
                catalog_epoch: 1,
            },
        );
        assert!(scanned.page_layout.is_some());
        let woken_after_scan = scanned.apply_library_event(CTX, restored);
        assert_eq!(woken_after_scan.view, AppView::Reading);
        assert_eq!(woken_after_scan.page_layout, None);
        assert!(matches!(
            storage_command_for_transition(&scanned, &woken_after_scan, 1),
            Some(StorageCommand::OpenBook {
                resolve_place: true,
                ..
            })
        ));
    }

    #[test]
    fn wake_cleans_even_with_a_matching_sleep_frame() {
        let mut planner = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let mut request = ReaderState::boot().render_request(RenderKind::Boot);
        request.refresh_policy = RefreshPolicy::FastOnly;
        // A matching digest is useful for diagnosing the panel state, but
        // must not permit a differential wake that ghosts the sleep image.
        planner.hold_sleep_frame();
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);

        request.kind = RenderKind::Page;
        request.page = 1;
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
        planner.record_render(request, RefreshMode::Fast);

        request.view = AppView::Settings;
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        request.view = AppView::Home;
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
    }

    #[test]
    fn refresh_plan_always_cleans_view_book_and_loading_plate_changes() {
        let mut planner = RefreshPlanner::new();
        let mut request = ReaderState::boot().render_request(RenderKind::Boot);
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
        planner.record_render(request, RefreshMode::Full);

        request.kind = RenderKind::Page;
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
        request.view = AppView::Settings;
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);

        // Same-view moves remain fast, even if the FastOnly streak is due.
        for selection in 1..=DEFAULT_FULL_REFRESH_INTERVAL {
            request.selection = u16::from(selection);
            assert_eq!(planner.mode_for(request), RefreshMode::Fast);
            planner.record_render(request, RefreshMode::Fast);
        }
        request.book_id = request.book_id.wrapping_add(1);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);

        // A loading plate and the eventual page have identical view/book
        // keys, but the page must still remove the plate with a clean.
        planner.record_loading_plate(request, RefreshMode::Fast);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);

        // Skipped paints also clear any old plate bookkeeping.
        planner.record_loading_plate(request, RefreshMode::Fast);
        planner.record_skipped_render(request);
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    #[test]
    fn full_on_wake_policy_keeps_the_deep_full_waveform() {
        let mut request = ReaderState::boot().render_request(RenderKind::Boot);
        request.refresh_policy = RefreshPolicy::FullOnWake;
        let mut planner = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        planner.hold_sleep_frame();
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
        planner.record_render(request, RefreshMode::Full);
        request.kind = RenderKind::Page;
        request.page = 1;
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    #[test]
    fn panel_refresh_failure_is_never_acknowledged_as_settled() {
        assert_eq!(
            display_refresh_outcome(true, None, None),
            (settled(), PowerEvent::DisplaySettled)
        );
        assert_eq!(
            display_refresh_outcome(false, None, None),
            (
                DisplayEvent::RefreshFailed,
                PowerEvent::DisplayRefreshFailed
            )
        );
    }

    #[test]
    fn final_sleep_fence_counts_first_raw_page_press_before_debounce() {
        // A fresh button press has only one sample here; the normal
        // two-sample debouncer has not yet emitted a page-turn event.
        assert!(!sleep_fence_page_pressed(false, false));
        assert!(sleep_fence_page_pressed(true, false));
        assert!(sleep_fence_page_pressed(false, true));
        assert!(sleep_fence_page_pressed(true, true));
    }

    #[test]
    fn a_sleep_waits_until_the_wake_key_has_stopped_bouncing() {
        let mut gate = WakeKeyGate::new(SleepTrigger::Explicit);
        // The hold that asked for the sleep, however long it lasts.
        for _ in 0..1000 {
            assert_eq!(gate.sample(true), WakeKeyStep::Wait);
        }
        // The contact bounces on its way up, once on the last sample.
        for _ in 0..2 {
            for _ in 1..WakeKeyGate::RELEASED_POLLS {
                assert_eq!(gate.sample(false), WakeKeyStep::Wait);
            }
            assert_eq!(gate.sample(true), WakeKeyStep::Wait);
        }
        let polls = (1..100)
            .find(|_| gate.sample(false) == WakeKeyStep::Released)
            .expect("a released key lets the sleep start");
        assert_eq!((polls - 1) * WakeKeyGate::POLL_MS, 60);
    }

    #[test]
    fn a_press_of_the_wake_key_cancels_only_an_idle_sleep() {
        let mut idle = WakeKeyGate::new(SleepTrigger::Idle);
        assert_eq!(idle.sample(true), WakeKeyStep::Cancel);

        // A press that begins while the released key is being counted, and one
        // that begins after the count.
        let mut idle = WakeKeyGate::new(SleepTrigger::Idle);
        assert_eq!(idle.sample(false), WakeKeyStep::Wait);
        assert_eq!(idle.sample(true), WakeKeyStep::Cancel);
        while idle.sample(false) != WakeKeyStep::Released {}
        assert_eq!(idle.sample(true), WakeKeyStep::Cancel);

        let mut explicit = WakeKeyGate::new(SleepTrigger::Explicit);
        assert_eq!(explicit.sample(false), WakeKeyStep::Wait);
        assert_eq!(explicit.sample(true), WakeKeyStep::Wait);
    }

    #[test]
    fn an_explicit_sleep_waits_out_a_press_that_follows_the_release() {
        let mut gate = WakeKeyGate::new(SleepTrigger::Explicit);
        while gate.sample(false) != WakeKeyStep::Released {}
        assert_eq!(gate.sample(false), WakeKeyStep::Released);
        assert_eq!(gate.sample(true), WakeKeyStep::Wait);
        for _ in 1..WakeKeyGate::RELEASED_POLLS {
            assert_eq!(gate.sample(false), WakeKeyStep::Wait);
        }
        assert_eq!(gate.sample(false), WakeKeyStep::Released);
    }

    #[test]
    fn sleep_settle_decision_cancels_on_activity_and_power_button() {
        // Navigation / view activity aborts sleep and adopts that view's idle timeout.
        assert_eq!(
            sleep_settle_decision(
                PowerEvent::Activity(AppView::Reading, 0),
                SleepTrigger::Idle,
                180
            ),
            SleepSettleDecision::Cancel {
                idle_secs: 600,
                resume: SleepResume::Activity(AppView::Reading),
            }
        );
        assert_eq!(
            sleep_settle_decision(
                PowerEvent::Activity(AppView::Library, 0),
                SleepTrigger::Explicit,
                600
            ),
            SleepSettleDecision::Cancel {
                idle_secs: 180,
                resume: SleepResume::Activity(AppView::Library),
            }
        );

        // Power button (SleepNow) aborts sleep, preserves the active view's idle timeout,
        // and signals PowerButton resume so the prior display frame is restored.
        assert_eq!(
            sleep_settle_decision(
                PowerEvent::SleepNow {
                    ui_seq: 0,
                    browser_seq: 0
                },
                SleepTrigger::Idle,
                600
            ),
            SleepSettleDecision::Cancel {
                idle_secs: 600,
                resume: SleepResume::PowerButton,
            }
        );
        assert_eq!(
            sleep_settle_decision(
                PowerEvent::SleepNow {
                    ui_seq: 0,
                    browser_seq: 0
                },
                SleepTrigger::Explicit,
                180
            ),
            SleepSettleDecision::Cancel {
                idle_secs: 180,
                resume: SleepResume::PowerButton,
            }
        );

        // BrowserActivity aborts idle-initiated sleep only.
        assert_eq!(
            sleep_settle_decision(PowerEvent::BrowserActivity(0), SleepTrigger::Idle, 180),
            SleepSettleDecision::Cancel {
                idle_secs: 600,
                resume: SleepResume::BrowserActivity,
            }
        );
        assert_eq!(
            sleep_settle_decision(PowerEvent::BrowserActivity(0), SleepTrigger::Explicit, 180),
            SleepSettleDecision::Ignore
        );

        // Other events (display acknowledgements / refresh failures) do not abort settling.
        assert_eq!(
            sleep_settle_decision(PowerEvent::DisplaySettled, SleepTrigger::Idle, 600),
            SleepSettleDecision::Ignore
        );
        assert_eq!(
            sleep_settle_decision(PowerEvent::DisplayAsleep(1), SleepTrigger::Idle, 600),
            SleepSettleDecision::Ignore
        );
        assert_eq!(
            sleep_settle_decision(PowerEvent::DisplayRefreshFailed, SleepTrigger::Idle, 600),
            SleepSettleDecision::Ignore
        );
        assert_eq!(
            sleep_settle_decision(PowerEvent::DisplaySleepFailed(1), SleepTrigger::Idle, 600),
            SleepSettleDecision::Ignore
        );
    }

    #[test]
    fn sleep_resume_restore_render_restores_for_power_button_and_browser() {
        let dummy_request = ReaderState::boot().render_request(RenderKind::Page);

        // PowerButton, BrowserActivity, and Activity must restore the previous display frame when no newer render is pending
        assert_eq!(
            sleep_resume_restore_render(SleepResume::PowerButton, Some(dummy_request), false),
            Some(dummy_request)
        );
        assert_eq!(
            sleep_resume_restore_render(SleepResume::BrowserActivity, Some(dummy_request), false),
            Some(dummy_request)
        );
        assert_eq!(
            sleep_resume_restore_render(
                SleepResume::Activity(AppView::Reading),
                Some(dummy_request),
                false
            ),
            Some(dummy_request)
        );

        // When a newer render is already pending, synthetic restore must be suppressed for all resume types
        assert_eq!(
            sleep_resume_restore_render(SleepResume::PowerButton, Some(dummy_request), true),
            None
        );
        assert_eq!(
            sleep_resume_restore_render(SleepResume::BrowserActivity, Some(dummy_request), true),
            None
        );
        assert_eq!(
            sleep_resume_restore_render(
                SleepResume::Activity(AppView::Reading),
                Some(dummy_request),
                true
            ),
            None
        );

        // If no prior request existed (e.g., blank sleep), None is returned
        assert_eq!(
            sleep_resume_restore_render(SleepResume::PowerButton, None, false),
            None
        );
    }

    #[test]
    fn sleep_cancellation_followed_by_navigation_suppresses_restore_render() {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_page_count = 10;
        state.page = 5;
        let reading_request = state.render_request(RenderKind::Page);

        // 1. Sleep cancelled by PowerButton with NO subsequent navigation:
        // Synthetic restore MUST be emitted to redraw the reading page over the sleep frame.
        let restore =
            sleep_resume_restore_render(SleepResume::PowerButton, Some(reading_request), false);
        assert_eq!(restore, Some(reading_request));

        // 2. Sleep cancelled by PowerButton, but user immediately turns page before display wakes:
        // App advances state to page 6 and queues a newer render.
        let next_state = press(state, Button::PageNext);
        assert_eq!(next_state.page, 6);
        let next_request = next_state.render_request(RenderKind::Page);
        assert_ne!(reading_request.page, next_request.page);

        // Because a newer render is already pending, synthetic restore of page 5 MUST be suppressed
        // so that page 5 does not overwrite page 6.
        let restore_with_competing_render =
            sleep_resume_restore_render(SleepResume::PowerButton, Some(reading_request), true);
        assert_eq!(
            restore_with_competing_render, None,
            "competing navigation render must supersede synthetic restore of old frame"
        );
    }

    #[test]
    fn refresh_plan_keeps_library_selection_fast() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Library;
        state.library_count = 3;
        let mut request = state.render_request(RenderKind::Page);

        planner.record_render(request, RefreshMode::Full);
        request.selection = 1;

        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    /// The rescan note swaps only the footer line under a held list, so it
    /// rides a fast refresh: it is painted while the reader waits.
    #[test]
    fn refresh_plan_keeps_the_rescan_note_fast() {
        let mut planner = RefreshPlanner::new();
        let picked = press(in_library(1, 4), Button::Confirm);
        planner.record_render(picked.render_request(RenderKind::Page), RefreshMode::Full);

        let note = picked
            .apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 1 })
            .render_request(RenderKind::Page);
        assert!(note.library_rescanning);
        assert_eq!(planner.mode_for(note), RefreshMode::Fast);
    }

    /// A plate over the page in front of the reader is the frame on the glass,
    /// rule and all, however far the build has got since: the store's value is
    /// not asked for, so the identical-frame skip still holds.
    #[test]
    fn a_reading_plate_keeps_the_build_progress_on_the_glass() {
        let state = reading(0, 0, 9);
        let shown = RenderRequest {
            footer_percent: Some(33),
            ..state.render_request(RenderKind::Page)
        };
        let mut planner = RefreshPlanner::new();
        assert_eq!(
            planner.reading_plate_frame(shown.book_id, 9, state.type_settings()),
            None,
            "nothing shown yet"
        );
        planner.record_render(shown, RefreshMode::Fast);

        let plate = planner
            .reading_plate_frame(shown.book_id, 9, state.type_settings())
            .expect("a frame is up");
        assert_eq!(plate, shown, "the same frame");

        // Another book's frame has no rule to keep.
        let other = planner
            .reading_plate_frame(shown.book_id + 1, 0, state.type_settings())
            .expect("a frame is up");
        assert_eq!(other.footer_percent, None);

        // Nor has the Library's, whatever the request it drew carried.
        let mut library = state;
        library.view = AppView::Library;
        planner.record_render(
            RenderRequest {
                footer_percent: shown.footer_percent,
                ..library.render_request(RenderKind::Page)
            },
            RefreshMode::FastClean,
        );
        let from_library = planner
            .reading_plate_frame(shown.book_id, 9, state.type_settings())
            .expect("a frame is up");
        assert_eq!(from_library.footer_percent, None);
    }

    /// A rescan's progress repaints the note on the glass with a rising
    /// percentage, on a fast refresh, and nothing else.
    #[test]
    fn a_rescan_progress_frame_is_the_note_with_its_percent() {
        let picked = press(in_library(1, 4), Button::Confirm);
        let note = picked
            .apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 1 })
            .render_request(RenderKind::Page);
        assert_eq!(note.footer_percent, None, "the reducer's frames carry none");
        let mut planner = RefreshPlanner::new();
        planner.record_render(picked.render_request(RenderKind::Page), RefreshMode::Full);
        assert_eq!(
            planner.rescan_progress_frame(40),
            None,
            "not before the note is up"
        );
        planner.record_render(note, RefreshMode::Fast);

        let frame = planner.rescan_progress_frame(40).expect("over the note");
        assert_eq!(
            frame,
            RenderRequest {
                footer_percent: Some(40),
                ..note
            }
        );
        planner.record_render(frame, RefreshMode::Fast);
        assert_eq!(planner.rescan_progress_frame(40), None, "only rising");
        assert_eq!(planner.rescan_progress_frame(12), None);
        assert_eq!(
            planner
                .rescan_progress_frame(55)
                .and_then(|frame| frame.footer_percent),
            Some(55)
        );

        // A press served before the scan left the note: no repaint over it.
        let home = press(picked, Button::Back).render_request(RenderKind::Page);
        planner.record_render(home, RefreshMode::FastClean);
        assert_eq!(planner.rescan_progress_frame(60), None);

        // Nor where the repaint would flash.
        let mut full_only = RefreshPlanner::new().with_fast_refresh_enabled(false);
        full_only.record_render(note, RefreshMode::Full);
        assert_eq!(full_only.rescan_progress_frame(60), None);
        let mut off = RefreshPlanner::new();
        off.record_render(note, RefreshMode::Fast);
        off.record_failure();
        assert_eq!(off.rescan_progress_frame(60), None);
    }

    /// Under FullEveryTen the periodic clean comes due partway through a long
    /// rescan. The due clean is painted and recorded like any other, and the
    /// updates after it are fast again, rather than every later percentage
    /// being refused behind a clean nobody records.
    #[test]
    fn a_due_clean_does_not_stop_the_rescan_progress() {
        let mut state = in_library(1, 4);
        state.refresh_policy = RefreshPolicy::FullEveryTen;
        let picked = press(state, Button::Confirm);
        let note = picked
            .apply_library_event(CTX, LibraryEvent::Rescanning { request_id: 1 })
            .render_request(RenderKind::Page);
        let mut planner = RefreshPlanner::new();
        planner.record_render(picked.render_request(RenderKind::Page), RefreshMode::Full);
        // One fast refresh short of the clean.
        for _ in 1..DEFAULT_FULL_REFRESH_INTERVAL {
            planner.record_render(note, RefreshMode::Fast);
        }
        let mut cleans = 0;
        let mut after_clean = None;
        for step in 1..=(2 * DEFAULT_FULL_REFRESH_INTERVAL) {
            let frame = planner
                .rescan_progress_frame(step * 4)
                .unwrap_or_else(|| panic!("update {step} painted"));
            let mode = planner.mode_for(frame);
            if after_clean == Some(step) {
                assert_eq!(mode, RefreshMode::Fast, "fast again after the clean");
            }
            if mode == RefreshMode::FastClean {
                cleans += 1;
                after_clean = Some(step + 1);
            }
            planner.record_render(frame, mode);
        }
        assert!(cleans >= 2, "the clean came due and was recorded: {cleans}");
    }

    #[test]
    fn catalog_refresh_boot_frame_cleans_wake_and_full_refreshes_cold_boot() {
        let mut wake_planner = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let boot_frame = wake_planner.catalog_refresh_boot_frame(15);
        assert_eq!(boot_frame.footer_percent, Some(15));
        assert!(boot_frame.library_rescanning);
        assert_eq!(wake_planner.mode_for(boot_frame), RefreshMode::FastClean);
        wake_planner.record_boot_plate(boot_frame, RefreshMode::FastClean);

        // Subsequent progress ticks are fast and strictly rising.
        assert_eq!(wake_planner.catalog_refresh_progress_frame(15), None);
        assert_eq!(wake_planner.catalog_refresh_progress_frame(10), None);
        let next = wake_planner
            .catalog_refresh_progress_frame(42)
            .expect("rising tick");
        assert_eq!(wake_planner.mode_for(next), RefreshMode::Fast);
        wake_planner.record_boot_plate(next, RefreshMode::Fast);

        // Marking the finished boot plate ensures the real boot render cleans it
        // under FastOnly, and still pays Full when the restored policy is FullOnWake.
        wake_planner.mark_loading_plate();
        let real_library = in_library(0, 0).render_request(RenderKind::Page);
        assert_eq!(real_library.refresh_policy, RefreshPolicy::FullOnWake);
        assert_eq!(wake_planner.mode_for(real_library), RefreshMode::Full);
        let fast_library = RenderRequest {
            refresh_policy: RefreshPolicy::FastOnly,
            ..real_library
        };
        assert_eq!(wake_planner.mode_for(fast_library), RefreshMode::FastClean);

        // Cold boot with unknown glass still gets a Full refresh for the plate.
        let cold_planner = RefreshPlanner::new();
        assert_eq!(
            cold_planner.mode_for(cold_planner.catalog_refresh_boot_frame(15)),
            RefreshMode::Full
        );
    }

    #[test]
    fn slow_wake_catalog_scan_honors_full_on_wake_on_first_real_render() {
        // 1. FullOnWake still gets Full after a slow wake boot indexing plate.
        let mut wake_full = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let boot_15 = wake_full.catalog_refresh_boot_frame(15);
        assert_eq!(wake_full.mode_for(boot_15), RefreshMode::FastClean);
        wake_full.record_boot_plate(boot_15, RefreshMode::FastClean);

        let boot_42 = wake_full
            .catalog_refresh_progress_frame(42)
            .expect("rising tick");
        assert_eq!(wake_full.mode_for(boot_42), RefreshMode::Fast);
        wake_full.record_boot_plate(boot_42, RefreshMode::Fast);

        wake_full.mark_loading_plate();
        let home_full = RenderRequest {
            refresh_policy: RefreshPolicy::FullOnWake,
            ..ReaderState::boot().render_request(RenderKind::Page)
        };
        assert_eq!(wake_full.mode_for(home_full), RefreshMode::Full);
        wake_full.record_render(home_full, RefreshMode::Full);
        assert_eq!(wake_full.mode_for(home_full), RefreshMode::Fast);

        // 2. FastOnly gets FastClean and clears the wake obligation.
        let mut wake_fast = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let plate = wake_fast.catalog_refresh_boot_frame(15);
        assert_eq!(wake_fast.mode_for(plate), RefreshMode::FastClean);
        wake_fast.record_boot_plate(plate, RefreshMode::FastClean);
        wake_fast.mark_loading_plate();
        let home_fast = RenderRequest {
            refresh_policy: RefreshPolicy::FastOnly,
            ..ReaderState::boot().render_request(RenderKind::Page)
        };
        assert_eq!(wake_fast.mode_for(home_fast), RefreshMode::FastClean);
        wake_fast.record_render(home_fast, RefreshMode::FastClean);
        assert_eq!(wake_fast.mode_for(home_full), RefreshMode::Fast);

        // 3. Cold boot already paid Full for the indexing plate; Home only cleans it.
        let mut cold = RefreshPlanner::new();
        let cold_plate = cold.catalog_refresh_boot_frame(15);
        assert_eq!(cold.mode_for(cold_plate), RefreshMode::Full);
        cold.record_boot_plate(cold_plate, RefreshMode::Full);
        cold.mark_loading_plate();
        assert_eq!(cold.mode_for(home_full), RefreshMode::FastClean);
    }

    #[test]
    fn loading_plate_after_slow_wake_boot_plate_preserves_full_on_wake() {
        let reading_full = RenderRequest {
            view: AppView::Reading,
            book_id: 10,
            refresh_policy: RefreshPolicy::FullOnWake,
            ..ReaderState::boot().render_request(RenderKind::Page)
        };

        // Non-Full loading plate keeps wake_full_pending for the real Reading frame.
        let mut planner = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let boot_15 = planner.catalog_refresh_boot_frame(15);
        assert_eq!(planner.mode_for(boot_15), RefreshMode::FastClean);
        planner.record_boot_plate(boot_15, RefreshMode::FastClean);
        planner.mark_loading_plate();

        planner.record_loading_plate(reading_full, RefreshMode::FastClean);
        assert_eq!(planner.mode_for(reading_full), RefreshMode::Full);
        planner.record_render(reading_full, RefreshMode::Full);
        assert_eq!(planner.mode_for(reading_full), RefreshMode::Fast);

        // A Full loading plate already satisfied FullOnWake, so the real frame
        // only needs FastClean to clear the plate.
        let mut full_plate = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let boot = full_plate.catalog_refresh_boot_frame(15);
        full_plate.record_boot_plate(boot, RefreshMode::FastClean);
        full_plate.mark_loading_plate();
        full_plate.record_loading_plate(reading_full, RefreshMode::Full);
        assert_eq!(full_plate.mode_for(reading_full), RefreshMode::FastClean);
    }

    #[test]
    fn boot_indexing_plate_is_excluded_from_last_app_request_but_real_rescan_is_kept() {
        let mut planner = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let plate = planner.catalog_refresh_boot_frame(15);
        planner.record_boot_plate(plate, RefreshMode::FastClean);
        assert_eq!(planner.last_request(), Some(plate));
        assert_eq!(planner.last_app_request(), None);

        let tick = planner
            .catalog_refresh_progress_frame(42)
            .expect("progress tick");
        planner.record_boot_plate(tick, RefreshMode::Fast);
        assert_eq!(planner.last_request(), Some(tick));
        assert_eq!(planner.last_app_request(), None);

        // A genuine Library rescan recorded via record_render right after a boot
        // plate is never mistaken for a boot plate.
        let after_boot_rescan = RenderRequest {
            library_rescanning: true,
            footer_percent: Some(50),
            ..in_library(0, 3).render_request(RenderKind::Page)
        };
        planner.record_render(after_boot_rescan, RefreshMode::Fast);
        assert_eq!(planner.last_app_request(), Some(after_boot_rescan));

        // A genuine Library rescan recorded as the very first frame (no prior
        // boot plate) is also preserved as last_app_request.
        let mut fresh = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let first_rescan = RenderRequest {
            library_rescanning: true,
            footer_percent: Some(25),
            ..in_library(0, 3).render_request(RenderKind::Page)
        };
        fresh.record_render(first_rescan, RefreshMode::FastClean);
        assert_eq!(fresh.last_app_request(), Some(first_rescan));

        // Once a genuine app frame renders, sleep selects it.
        let library = in_library(0, 3).render_request(RenderKind::Page);
        planner.record_render(library, RefreshMode::FastClean);
        assert_eq!(planner.last_app_request(), Some(library));

        // A real Library rescan frame after a real app frame remains selectable.
        let rescan = planner
            .catalog_refresh_progress_frame(50)
            .expect("rescan overlay");
        planner.record_render(rescan, RefreshMode::Fast);
        assert_eq!(planner.last_app_request(), Some(rescan));
    }

    #[test]
    fn catalog_refresh_progress_frame_overlays_shell_views_and_skips_reading() {
        let mut planner = RefreshPlanner::new();
        let home = ReaderState::boot().render_request(RenderKind::Page);
        planner.record_render(home, RefreshMode::Full);

        let first = planner
            .catalog_refresh_progress_frame(20)
            .expect("overlay over Home");
        assert_eq!(first.view, AppView::Home);
        assert!(first.library_rescanning);
        assert_eq!(first.footer_percent, Some(20));
        assert_eq!(planner.mode_for(first), RefreshMode::Fast);
        planner.record_render(first, RefreshMode::Fast);

        assert_eq!(planner.catalog_refresh_progress_frame(20), None);
        assert_eq!(
            planner
                .catalog_refresh_progress_frame(65)
                .and_then(|f| f.footer_percent),
            Some(65)
        );

        // Reading is skipped so prose isn't overwritten while the text arena is borrowed.
        let reading = press(ReaderState::boot(), Button::Confirm).render_request(RenderKind::Page);
        assert_eq!(reading.view, AppView::Reading);
        planner.record_render(reading, RefreshMode::FastClean);
        assert_eq!(planner.catalog_refresh_progress_frame(70), None);
    }

    #[test]
    fn failed_catalog_shell_progress_still_owes_a_restore() {
        let mut planner = RefreshPlanner::new();
        let home = ReaderState::boot().render_request(RenderKind::Page);
        planner.record_render(home, RefreshMode::Full);
        let mut progress = CatalogRefreshProgress::new(planner.last_request(), &planner);
        assert_eq!(progress.restore_request(Some(home), false), None);
        assert!(progress.next_frame(&planner, 20).is_some());

        // The first flush failed, and the next tick must not paint a boot plate.
        planner.record_failure();
        assert!(!progress.boot_scan());
        assert_eq!(progress.next_frame(&planner, 40), None);
        assert_eq!(progress.restore_request(Some(home), true), Some(home));

        // The synthetic restore uses the normal render path: unknown glass
        // needs reinitialization and a full waveform.
        assert_eq!(planner.mode_for(home), RefreshMode::Full);
    }

    #[test]
    fn catalog_refresh_completion_restores_shell_but_not_stale_library_rows() {
        let mut planner = RefreshPlanner::new();
        let library = in_library(0, 3).render_request(RenderKind::Page);
        planner.record_render(library, RefreshMode::Full);
        let mut progress = CatalogRefreshProgress::new(planner.last_request(), &planner);
        assert!(progress.next_frame(&planner, 20).is_some());
        assert_eq!(
            progress.restore_request(Some(library), false),
            Some(library)
        );
        assert_eq!(progress.restore_request(Some(library), true), None);

        let mut planner = RefreshPlanner::new();
        let mut boot = CatalogRefreshProgress::new(None, &planner);
        planner.record_failure();
        assert!(boot.next_frame(&planner, 20).is_some());
        planner.record_failure();
        assert!(boot.next_frame(&planner, 40).is_some());
        assert!(boot.boot_scan());
        assert_eq!(boot.restore_request(None, true), None);
    }

    #[test]
    fn a_refresh_after_a_failed_flush_mid_session_is_not_a_boot_scan() {
        let mut planner = RefreshPlanner::new();
        let reading = press(ReaderState::boot(), Button::Confirm).render_request(RenderKind::Page);
        planner.record_render(reading, RefreshMode::FastClean);
        // A later page's flush failed: the glass is unknown and nothing is
        // held to restore.
        planner.record_failure();
        let initial = planner.last_app_request();
        assert_eq!(initial, None);
        let mut progress = CatalogRefreshProgress::new(initial, &planner);
        assert!(!progress.boot_scan());
        assert_eq!(progress.next_frame(&planner, 40), None);
        assert!(!progress.attempted());

        // A sleep ends the session, so a refresh before the next frame is a
        // boot scan again.
        planner.record_sleep(true);
        assert!(CatalogRefreshProgress::new(None, &planner).boot_scan());
    }

    #[test]
    fn consecutive_catalog_refreshes_preserve_original_shell_request() {
        let mut planner = RefreshPlanner::new();
        let library = in_library(0, 3).render_request(RenderKind::Page);
        planner.record_render(library, RefreshMode::Full);

        // First refresh paints a progress frame and holds the original shell request.
        let mut held: Option<RenderRequest> = None;
        let first_initial = held.or_else(|| planner.last_request());
        let mut first = CatalogRefreshProgress::new(first_initial, &planner);
        let first_progress = first.next_frame(&planner, 25).expect("first progress");
        planner.record_render(first_progress, RefreshMode::FastClean);
        held = first.restore_request(first_initial, false);
        assert_eq!(held, Some(library));

        // Second refresh before the held restore renders must reuse `held`,
        // not the planner's `library_rescanning` progress frame.
        let second_initial = held.or_else(|| planner.last_request());
        let mut second = CatalogRefreshProgress::new(second_initial, &planner);
        assert!(second.next_frame(&planner, 50).is_some());
        let restored = second
            .restore_request(second_initial, false)
            .expect("second restore");
        assert_eq!(restored, library);
        assert!(!restored.library_rescanning);
        assert_eq!(restored.footer_percent, None);

        // If the second refresh changed the catalog on Library, the held
        // request is discarded instead of restoring stale row addresses.
        assert_eq!(second.restore_request(second_initial, true), None);
    }

    #[test]
    fn consecutive_boot_catalog_refreshes_preserve_boot_plate_provenance() {
        let mut planner = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        let held: Option<RenderRequest> = None;

        let first_initial = held.or_else(|| planner.last_app_request());
        assert_eq!(first_initial, None);
        let mut first = CatalogRefreshProgress::new(first_initial, &planner);
        assert!(first.boot_scan());
        let first_frame = first.next_frame(&planner, 15).expect("boot plate 15%");
        assert_eq!(planner.mode_for(first_frame), RefreshMode::FastClean);
        planner.record_boot_plate(first_frame, RefreshMode::FastClean);
        assert_eq!(first.restore_request(first_initial, false), None);
        planner.mark_loading_plate();

        let second_initial = held.or_else(|| planner.last_app_request());
        assert_eq!(second_initial, None);
        let mut second = CatalogRefreshProgress::new(second_initial, &planner);
        assert!(second.boot_scan());
        let second_frame = second.next_frame(&planner, 42).expect("boot plate 42%");
        assert_eq!(planner.mode_for(second_frame), RefreshMode::FastClean);
        planner.record_boot_plate(second_frame, RefreshMode::FastClean);
        assert_eq!(second.restore_request(second_initial, false), None);
        assert_eq!(planner.last_app_request(), None);
        planner.mark_loading_plate();

        let home_full = RenderRequest {
            refresh_policy: RefreshPolicy::FullOnWake,
            ..ReaderState::boot().render_request(RenderKind::Page)
        };
        assert_eq!(planner.mode_for(home_full), RefreshMode::Full);
    }

    /// Every step of the actions sheet covers or uncovers list rows, so each
    /// one counts as a context change that takes a due one-flicker clean.
    #[test]
    fn refresh_plan_cleans_for_every_library_menu_step() {
        let mut planner = RefreshPlanner::new();
        let mut state = in_library(1, 4);
        let mut last = state.render_request(RenderKind::Page);
        planner.record_render(last, RefreshMode::Full);

        let build_up_ghosting = |planner: &mut RefreshPlanner, req: RenderRequest| {
            for _ in 0..DEFAULT_FULL_REFRESH_INTERVAL {
                planner.record_render(req, RefreshMode::Fast);
            }
        };

        for button in [
            Button::PagePrevious, // None -> Sheet(Details): the card covers the rows
            Button::Previous,     // Sheet(Details) -> Sheet(ClearCache): cursor moves
            Button::Confirm,      // Sheet -> Busy: rail and footer change
        ] {
            build_up_ghosting(&mut planner, last);
            state = press(state, button);
            let request = state.render_request(RenderKind::Page);
            assert_ne!(request.library_menu, last.library_menu);
            assert_eq!(
                planner.mode_for(request),
                RefreshMode::FastClean,
                "{:?} -> {:?} redraws the list area",
                last.library_menu,
                request.library_menu
            );
            planner.record_render(request, RefreshMode::FastClean);
            last = request;
        }

        // Settling swaps the footer note in place...
        build_up_ghosting(&mut planner, last);
        let settled = state.apply_library_event(
            CTX,
            LibraryEvent::CacheCleared {
                request_id: outstanding(state),
                ok: true,
            },
        );
        let request = settled.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);

        // ...and the next press takes the whole card back off the rows.
        build_up_ghosting(&mut planner, request);
        let dismissed = press(settled, Button::Next).render_request(RenderKind::Page);
        assert_eq!(dismissed.library_menu, LibraryMenu::None);
        assert_eq!(planner.mode_for(dismissed), RefreshMode::FastClean);
    }

    #[test]
    fn refresh_plan_keeps_chapter_selection_fast() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Chapters;
        let mut request = state.render_request(RenderKind::Page);

        planner.record_render(request, RefreshMode::Full);
        request.selection = 1;

        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    #[test]
    fn refresh_plan_counts_fast_refreshes_and_resets_on_sleep() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.refresh_policy = RefreshPolicy::FullEveryTen;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        for _ in 0..DEFAULT_FULL_REFRESH_INTERVAL {
            assert_eq!(planner.mode_for(request), RefreshMode::Fast);
            planner.record_render(request, RefreshMode::Fast);
        }
        // Periodic mid-reading cleanup uses the one-flicker clean instead
        // of the jarring multi-flash full waveform.
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);

        // After a display sleep the panel shows the sleep screen the
        // firmware drew, so wake needs at most the one-flicker clean, and
        // the count starts again.
        planner.record_sleep(true);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);
    }

    /// The hub repainted for its light alone is told apart from any other
    /// frame, turns fast, and leaves the count toward the next clean alone.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_hub_light_repaint_is_told_apart_and_never_cleans_on_the_count() {
        let mut hub = ReaderState::boot()
            .with_frontlight_available(true)
            .set_frontlight(50, 50);
        hub.input_model = UiInputModel::TouchFirst;
        hub.view = AppView::Reading;
        hub.reading_overlay = ReadingOverlay::TouchHub;
        let shown = hub.render_request(RenderKind::Page);
        let mut relit = hub.set_frontlight(60, 40).render_request(RenderKind::Page);
        relit.requested_at_ms = 9;
        relit.battery_percent = shown.battery_percent.saturating_sub(1);
        assert!(render_is_hub_light_repaint(&shown, &relit));
        assert!(render_is_hub_light_repaint(&shown, &shown));
        // The display stamps build progress on the frame it draws and the
        // app sends none, so the shown frame may carry any and the next none.
        let mut building = shown;
        building.footer_percent = Some(40);
        assert!(render_is_hub_light_repaint(&building, &relit));
        assert!(render_is_hub_light_repaint(&building, &shown));
        let mut further = relit;
        further.footer_percent = Some(41);
        assert!(render_is_hub_light_repaint(&building, &further));

        // A page turned under the hub, another sheet, a bare page and a
        // board with no light are each some other frame.
        let mut turned = relit;
        turned.page += 1;
        assert!(!render_is_hub_light_repaint(&shown, &turned));
        let mut sheet = relit;
        sheet.reading_overlay = ReadingOverlay::TouchTypeSheet;
        assert!(!render_is_hub_light_repaint(&shown, &sheet));
        assert!(!render_is_hub_light_repaint(&sheet, &sheet));
        let mut bare = relit;
        bare.reading_overlay = ReadingOverlay::None;
        assert!(!render_is_hub_light_repaint(&bare, &bare));
        let mut dark = relit;
        dark.frontlight_available = false;
        assert!(!render_is_hub_light_repaint(&dark, &dark));

        // Past the interval a gray page cleans. The hub's light rows do not,
        // however many times a drag repaints them, and the page's count
        // stands when the hub closes.
        let mut planner = RefreshPlanner::new();
        planner.record_render_showing(shown, RefreshMode::Full, false);
        for _ in 0..DEFAULT_FULL_REFRESH_INTERVAL {
            planner.record_render_showing(shown, RefreshMode::Fast, false);
        }
        assert_eq!(
            planner.mode_for_gray_frame(relit, false),
            RefreshMode::FastClean
        );
        for _ in 0..3 * DEFAULT_FULL_REFRESH_INTERVAL {
            assert_eq!(planner.mode_for_light_repaint(relit), RefreshMode::Fast);
            planner.record_light_repaint(relit, RefreshMode::Fast);
        }
        assert_eq!(planner.last_request(), Some(relit));
        assert_eq!(
            planner.mode_for_gray_frame(relit, false),
            RefreshMode::FastClean
        );
        // A clean that did run starts the count over.
        planner.record_light_repaint(relit, RefreshMode::FastClean);
        assert_eq!(planner.mode_for_gray_frame(relit, false), RefreshMode::Fast);
        // A hub over a picture page repaints its rows fast too.
        planner.record_render_showing(shown, RefreshMode::Full, true);
        assert_eq!(planner.mode_for_frame(relit, true), RefreshMode::Full);
        assert_eq!(planner.mode_for_light_repaint(relit), RefreshMode::Fast);
        planner.record_light_repaint(relit, RefreshMode::Fast);
        assert!(planner.last_showed_picture());
    }

    #[test]
    fn a_gray_page_after_a_picture_page_takes_a_normal_turn() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        let text = state.render_request(RenderKind::Page);
        planner.record_render_showing(text, RefreshMode::Full, false);

        // The picture page takes the full refresh, gray text or not.
        state.page = 1;
        let picture = state.render_request(RenderKind::Page);
        assert_eq!(
            planner.mode_for_gray_frame(picture, true),
            RefreshMode::Full
        );
        planner.record_render_showing(picture, RefreshMode::Full, true);

        // A 1-bit page after a picture page takes the clean. A gray page turns
        // as any other does.
        state.page = 2;
        let after = state.render_request(RenderKind::Page);
        assert_eq!(planner.mode_for_frame(after, false), RefreshMode::FastClean);
        assert_eq!(planner.mode_for_gray_frame(after, false), RefreshMode::Fast);
        planner.record_render_showing(after, RefreshMode::Fast, false);

        // Leaving the reader still cleans, and so does every eighth turn.
        state.view = AppView::Home;
        let home = state.render_request(RenderKind::Page);
        assert_eq!(
            planner.mode_for_gray_frame(home, false),
            RefreshMode::FastClean
        );
        for _ in 1..DEFAULT_FULL_REFRESH_INTERVAL {
            assert_eq!(planner.mode_for_gray_frame(after, false), RefreshMode::Fast);
            planner.record_render_showing(after, RefreshMode::Fast, false);
        }
        assert_eq!(
            planner.mode_for_gray_frame(after, false),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn gray_text_is_cleaned_under_every_refresh_policy() {
        for policy in [
            RefreshPolicy::FastOnly,
            RefreshPolicy::FullOnWake,
            RefreshPolicy::FullEveryTen,
        ] {
            let mut planner = RefreshPlanner::new();
            let mut state = ReaderState::boot();
            state.refresh_policy = policy;
            let request = state.render_request(RenderKind::Page);
            planner.record_render(request, RefreshMode::Full);
            for _ in 0..2 {
                for _ in 0..DEFAULT_FULL_REFRESH_INTERVAL {
                    let mode = planner.mode_for_gray(planner.mode_for(request));
                    assert_eq!(mode, RefreshMode::Fast, "{policy:?}");
                    planner.record_render(request, mode);
                }
                let mode = planner.mode_for_gray(planner.mode_for(request));
                assert_eq!(mode, RefreshMode::FastClean, "{policy:?}");
                planner.record_render(request, mode);
            }
            assert_eq!(
                planner.mode_for_gray(RefreshMode::Full),
                RefreshMode::Full,
                "a deeper refresh stands"
            );
        }
    }

    #[test]
    fn waking_cleans_even_when_the_sleep_screen_is_in_hand() {
        let mut planner = RefreshPlanner::new();
        let state = ReaderState::boot();
        let mut request = state.render_request(RenderKind::Page);
        request.refresh_policy = RefreshPolicy::FastOnly;

        // Nothing says the panel shows the sleep screen: holding a frame
        // changes nothing.
        planner.hold_sleep_frame();
        assert_eq!(planner.mode_for(request), RefreshMode::Full);

        planner.record_sleep(true);
        assert!(planner.panel_shows_sleep_screen());
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.hold_sleep_frame();
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);

        // The frame is spent by the paint over it, and a later sleep has to
        // hand over its own.
        planner.record_render(request, RefreshMode::FastClean);
        assert!(!planner.panel_shows_sleep_screen());
        planner.record_sleep(true);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);

        // A sleep that failed part way holds nothing.
        planner.hold_sleep_frame();
        planner.record_failure();
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
    }

    #[test]
    fn sleep_screen_digest_and_retention_word_round_trip() {
        let mut fb = display::fb::Framebuffer::new();
        fb.clear(true);
        let screen = SleepScreen {
            digest: frame_digest(&fb),
            reading: true,
        };
        assert!(screen.matches(&fb));

        let word = SleepScreen::encode(Some(screen));
        assert_ne!(word, 0);
        let decoded = SleepScreen::decode(word).expect("marked word decodes");
        assert!(decoded.reading);
        assert!(decoded.matches(&fb));

        let non_reading = SleepScreen {
            digest: screen.digest,
            reading: false,
        };
        let decoded_home =
            SleepScreen::decode(SleepScreen::encode(Some(non_reading))).expect("marked");
        assert!(!decoded_home.reading);
        assert!(decoded_home.matches(&fb));

        fb.set_pixel(10, 10, false);
        assert!(!decoded.matches(&fb));
        assert_eq!(SleepScreen::encode(None), 0);
        assert_eq!(SleepScreen::decode(0), None);
        assert_eq!(SleepScreen::decode(1), None);
    }

    #[test]
    fn a_skipped_render_updates_what_is_displayed_without_counting_a_refresh() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        state.refresh_policy = RefreshPolicy::FullEveryTen;
        let request = state.render_request(RenderKind::Page);
        planner.record_render(request, RefreshMode::Full);

        // One short of the clean, so the next counted Fast would trip it.
        for _ in 0..DEFAULT_FULL_REFRESH_INTERVAL - 1 {
            planner.record_render(request, RefreshMode::Fast);
        }
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);

        // A skip drove no waveform, so it leaves the count where it was.
        // Any number of them do.
        for _ in 0..20 {
            planner.record_skipped_render(request);
            assert_eq!(
                planner.mode_for(request),
                RefreshMode::Fast,
                "a skipped render must not drift the clean earlier",
            );
        }

        // And the next real Fast still trips it on schedule.
        planner.record_render(request, RefreshMode::Fast);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
    }

    #[test]
    fn a_skipped_render_still_says_what_the_panel_shows() {
        let mut planner = RefreshPlanner::new();
        let mut state = ReaderState::boot();
        let boot = state.render_request(RenderKind::Boot);
        planner.record_render(boot, RefreshMode::Full);

        state.selection = 1;
        let moved = state.render_request(RenderKind::Page);
        planner.record_skipped_render(moved);
        assert_eq!(
            planner.last_request(),
            Some(moved),
            "the planner models the frame the seam settled on, flushed or not",
        );
        assert!(planner.screen_on(), "a skip leaves the screen lit");
        // Not a cold boot afterwards: the panel's contents are known, so the
        // next render keeps its ordinary mode rather than the deep waveform.
        assert_ne!(planner.mode_for(moved), RefreshMode::Full);
    }

    #[test]
    fn refresh_plan_keeps_deep_full_for_cold_boot_only() {
        let mut planner = RefreshPlanner::new();
        let mut request = ReaderState::boot().render_request(RenderKind::Boot);
        request.refresh_policy = RefreshPolicy::FastOnly;

        // Cold boot: unknown panel contents, deep full waveform.
        assert_eq!(planner.mode_for(request), RefreshMode::Full);
        planner.record_render(request, RefreshMode::Full);

        // Wake after sleep: known sleep-screen contents, one-flicker clean.
        planner.record_sleep(true);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);
        planner.record_render(request, RefreshMode::FastClean);
        planner.record_sleep(true);

        // A sleep whose final flush failed still powers the panel down, so
        // the screen is off and the next render re-inits — but the pixels
        // underneath are stale, and the wake render must pay the deep full
        // waveform instead of fast-cleaning over them.
        let mut failed_flush = RefreshPlanner::new();
        failed_flush.record_render(request, RefreshMode::Full);
        failed_flush.record_sleep(false);
        assert!(!failed_flush.screen_on());
        assert_eq!(failed_flush.last_request(), None);
        assert_eq!(failed_flush.mode_for(request), RefreshMode::Full);

        // Disabling fast refresh falls back to the deep full everywhere.
        let conservative = RefreshPlanner::new().with_fast_refresh_enabled(false);
        assert_eq!(conservative.mode_for(request), RefreshMode::Full);
    }

    #[test]
    fn refresh_plan_seeded_deep_sleep_wake_uses_fast_clean() {
        let mut request = ReaderState::boot().render_request(RenderKind::Boot);
        request.refresh_policy = RefreshPolicy::FastOnly;

        // A deep-sleep wake is a cold boot with a fresh planner, but the
        // panel still shows the sleep screen the firmware drew before
        // powering down; the seed lets the wake render take the one-flicker
        // clean instead of the multi-flash full waveform.
        let mut planner = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        assert_eq!(planner.mode_for(request), RefreshMode::FastClean);

        // The seed is consumed by the first render: from here the planner
        // behaves exactly like an in-session one — the panel was just
        // cleaned, so same-context turns ride the fast differential.
        planner.record_render(request, RefreshMode::FastClean);
        let mut page = request;
        page.kind = RenderKind::Page;
        assert_eq!(planner.mode_for(page), RefreshMode::Fast);
        planner.record_render(page, RefreshMode::Fast);
        page.selection = 1;
        assert_eq!(planner.mode_for(page), RefreshMode::Fast);

        // An unseeded cold boot (battery pull, crash, software reset) still
        // pays the deep full waveform — panel contents are unknown.
        assert_eq!(
            RefreshPlanner::new()
                .with_panel_shows_sleep_screen(false)
                .mode_for(request),
            RefreshMode::Full
        );

        // With fast refresh disabled the seed is ignored.
        let conservative = RefreshPlanner::new()
            .with_panel_shows_sleep_screen(true)
            .with_fast_refresh_enabled(false);
        assert_eq!(conservative.mode_for(request), RefreshMode::Full);
    }

    #[test]
    fn refresh_plan_failure_forces_reinit_and_full_waveform() {
        let mut request = ReaderState::boot().render_request(RenderKind::Page);

        // A failed flush or sleep handshake leaves the panel's RAM and
        // waveform state unknown: the planner forgets the screen, so the
        // next render hits the init guard (screen off, no last request)
        // and pays the deep full waveform instead of fast-diffing against
        // a frame that may never have landed.
        let mut planner = RefreshPlanner::new();
        planner.record_render(request, RefreshMode::Full);
        planner.record_failure();
        assert!(!planner.screen_on());
        assert_eq!(planner.last_request(), None);
        assert_eq!(planner.mode_for(request), RefreshMode::Full);

        // The failure clears panel state, not policy: after one successful
        // render, same-context turns ride the fast differential again.
        planner.record_render(request, RefreshMode::Full);
        request.selection = 1;
        assert_eq!(planner.mode_for(request), RefreshMode::Fast);

        // A failure also revokes a deep-sleep wake seed — the sleep screen
        // can no longer be assumed to be on the panel.
        let mut seeded = RefreshPlanner::new().with_panel_shows_sleep_screen(true);
        seeded.record_failure();
        assert_eq!(seeded.mode_for(request), RefreshMode::Full);

        // Disabled fast refresh stays disabled through a failure.
        let mut conservative = RefreshPlanner::new().with_fast_refresh_enabled(false);
        conservative.record_render(request, RefreshMode::Full);
        conservative.record_failure();
        conservative.record_render(request, RefreshMode::Full);
        assert_eq!(conservative.mode_for(request), RefreshMode::Full);
    }

    /// One of every StorageCommand variant, so the admission table below is
    /// exhaustive by construction: a new variant fails the count assertion
    /// until it is classified here.
    fn every_storage_command() -> [StorageCommand; 12] {
        let persisted = PersistedAppState {
            book_id: 0,
            chapter: 0,
            screen: 0,
            shell_orientation: 0,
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
            font_list: 0,
            frontlight_available: false,
            frontlight_brightness: 0,
            frontlight_warmth: 0,
            source_hash: 0,
            source_size: 0,
        };
        let credentials = WifiCredentials::from_strs("ssid", "pass").unwrap();
        [
            StorageCommand::LoadCatalogCache,
            StorageCommand::RefreshCatalog,
            StorageCommand::OpenBook {
                request_id: 1,
                book_id: 1,
                index: 0,
                catalog_epoch: None,
                chapter: 0,
                target_pages: 0,
                type_settings: TypeSettings::DEFAULT,
                font_list: 0,
                portrait: false,
                previous: None,
                pointer: None,
                resolve_place: false,
                resume_at_start: true,
            },
            StorageCommand::ExtendSection {
                request_id: 1,
                book_id: 1,
                index: 0,
                catalog_epoch: None,
                chapter: 0,
                target_pages: 0,
                type_settings: TypeSettings::DEFAULT,
                portrait: false,
            },
            StorageCommand::LoadChapters {
                request_id: 1,
                book_id: 1,
                index: 0,
                catalog_epoch: None,
            },
            StorageCommand::JumpChapter {
                request_id: 1,
                book_id: 1,
                index: 0,
                catalog_epoch: None,
                chapter: 0,
                origin_chapter: 0,
                origin_page: 0,
                type_settings: TypeSettings::DEFAULT,
                portrait: false,
            },
            StorageCommand::StoreProgress {
                state: persisted,
                catalog_epoch: None,
            },
            StorageCommand::StoreSettings { state: persisted },
            StorageCommand::LoanSyncMemory,
            StorageCommand::StoreWifiCredentials(credentials),
            StorageCommand::ForgetWifiCredentials,
            StorageCommand::ClearBookCache {
                request_id: 1,
                index: 0,
                browse_epoch: 0,
            },
        ]
    }

    #[test]
    fn idle_sync_session_admits_everything_but_upload() {
        let session = SyncSession::Idle;
        assert!(!session.active());
        for command in every_storage_command() {
            assert!(session.admits(&command), "refused idle: {command:?}");
        }
        // Uploads only exist while the browser shelf is being served.
        assert!(!session.admits(&StorageCommand::ReceiveUpload));
    }

    #[test]
    fn physical_key_reaches_the_action_it_names_under_every_setting() {
        use DisplayOrientation::*;
        use FrontButtons::*;
        let orientations = [
            LandscapeButtonsBottom,
            LandscapeButtonsTop,
            PortraitButtonsLeft,
            PortraitButtonsRight,
        ];
        let actions = [
            Button::Power,
            Button::Back,
            Button::Confirm,
            Button::Previous,
            Button::Next,
            Button::PagePrevious,
            Button::PageNext,
        ];
        let views = [
            AppView::Home,
            AppView::Library,
            AppView::Reading,
            AppView::Chapters,
            AppView::Wireless,
            AppView::Settings,
        ];
        for view in views {
            for orientation in orientations {
                for front in [PagesRight, PagesLeft] {
                    for action in actions {
                        let key = physical_key_for(view, orientation, front, action)
                            .unwrap_or_else(|| {
                                panic!(
                                    "no key reaches {action:?} in {view:?} on {orientation:?}/{front:?}"
                                )
                            });
                        // The point of the inverse: pressing what it returns
                        // has to arrive as what was asked for, through the
                        // maps that view actually applies.
                        assert_eq!(
                            arrives_as(view, orientation, front, key),
                            Some(action),
                            "{key:?} did not reach {action:?} in {view:?} on {orientation:?}/{front:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn swapped_front_pair_moves_a_page_turn_off_the_next_key() {
        // The concrete case the bench injector kept getting wrong: on
        // PagesLeft a raw Next arrives as Confirm, so a scenario that sent
        // Next to turn a page opened the chapter list instead.
        assert_eq!(
            orient_button(
                DisplayOrientation::PortraitButtonsLeft,
                swap_front_pairs(FrontButtons::PagesLeft, Some(Button::Next))
            ),
            Some(Button::Confirm)
        );
        assert_eq!(
            physical_key_for(
                AppView::Reading,
                DisplayOrientation::PortraitButtonsLeft,
                FrontButtons::PagesLeft,
                Button::Next
            ),
            Some(Button::Confirm)
        );
    }

    #[test]
    fn home_continue_reading_survives_either_front_pair() {
        // Home is positional and skips the front-pair swap, so inverting
        // both maps put the selftest on the wrong row: asking for Confirm
        // (continue reading) under PagesLeft produced raw Next, which Home
        // reads as Settings. Driven through the reducer rather than the
        // action table, so it tests the path the device takes.
        // The invariant the fix rests on, asserted before the walk so a
        // regression names itself: Home ignores the front pair, so the key
        // that continues reading there cannot depend on it. Inverting the
        // swap made these two differ, which is the whole defect.
        let orientation = ReaderState::boot().orientation;
        assert_eq!(
            physical_key_for(
                AppView::Home,
                orientation,
                FrontButtons::PagesRight,
                Button::Confirm
            ),
            physical_key_for(
                AppView::Home,
                orientation,
                FrontButtons::PagesLeft,
                Button::Confirm
            ),
        );

        for front in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
            let mut state = ReaderState::boot();
            state.view = AppView::Home;
            state.front_buttons = front;
            // An SD book is already current, so continuing goes straight to
            // Reading rather than by way of the shelf.
            state.book_id = FIRST_SD_BOOK_ID;
            let key = physical_key_for(state.view, state.orientation, front, Button::Confirm)
                .expect("a key reaches Confirm at Home");
            state = state.apply_input(CTX, InputEvent::button(key));
            assert_eq!(
                state.view,
                AppView::Reading,
                "{key:?} did not continue reading at Home on {front:?}"
            );
        }
    }

    #[test]
    fn loaned_sync_session_admits_only_loan_safe_commands() {
        let mut session = SyncSession::default();
        session.loan_granted();
        assert!(session.active());
        let mut admitted = 0;
        for command in every_storage_command() {
            let loan_safe = matches!(
                command,
                StorageCommand::StoreProgress { .. }
                    | StorageCommand::StoreSettings { .. }
                    | StorageCommand::StoreWifiCredentials(_)
            );
            assert_eq!(
                session.admits(&command),
                loan_safe,
                "wrong admission while loaned: {command:?}"
            );
            admitted += usize::from(loan_safe);
        }
        assert_eq!(admitted, 3);
        assert!(session.admits(&StorageCommand::ReceiveUpload));
        // Notably refused: a second loan of memory that is already gone.
        assert!(!session.admits(&StorageCommand::LoanSyncMemory));
    }

    /// Page 4 of a ten-page card book whose chapters start on pages 0, 3
    /// and 5, so the next page opens a chapter.
    fn reading_card_book() -> ReaderState {
        let mut state = reading(0, 1, 4);
        state.sd_page_count = 10;
        state.sd_total_pages = 10;
        state.sd_chapter_count = 3;
        state.sd_chapter_pages[0] = 0;
        state.sd_chapter_pages[1] = 3;
        state.sd_chapter_pages[2] = 5;
        state.selection = 1;
        state.battery_percent = 64;
        state
    }

    #[test]
    fn battery_only_sample_reaches_render_request() {
        let state = ReaderState::boot().apply_input(
            CTX,
            InputEvent::Sample {
                button: None,
                battery_percent: 43,
            },
        );
        assert_eq!(state.view, AppView::Home);
        let request = state.render_request(RenderKind::Battery);
        assert_eq!(request.battery_percent, 43);
        assert_eq!(request.last_button, None);
    }

    #[test]
    fn predicted_next_page_matches_the_render_any_forward_press_sends() {
        let state = reading_card_book();
        let predicted = state.next_page_request(CTX).unwrap();
        assert_eq!(predicted.view, AppView::Reading);
        assert_eq!(predicted.page, 5);
        assert_eq!(predicted.chapter, 2);
        assert_eq!(predicted.selection, 2);
        assert_eq!(predicted.reading_page_key().unwrap().page, 5);

        for orientation in [
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
        ] {
            for front_buttons in [FrontButtons::PagesLeft, FrontButtons::PagesRight] {
                let mut forward_keys = 0;
                for button in [
                    Button::PageNext,
                    Button::PagePrevious,
                    Button::Previous,
                    Button::Next,
                    Button::Back,
                    Button::Confirm,
                ] {
                    let mut s = state;
                    s.orientation = orientation;
                    s.front_buttons = front_buttons;
                    let predicted = s.next_page_request(CTX).unwrap();
                    let pressed = s.apply_input(
                        CTX,
                        InputEvent::Sample {
                            button: Some(button),
                            battery_percent: 41,
                        },
                    );
                    if pressed.view != AppView::Reading || pressed.page != 5 {
                        continue;
                    }
                    forward_keys += 1;
                    let rendered = pressed.render_request(RenderKind::Page);
                    assert!(rendered.reading_page_key().is_some());
                    assert_eq!(rendered.battery_percent, 41);
                    assert_eq!(rendered.last_button, pressed.last_button);
                    assert_eq!(
                        rendered.reading_page_key(),
                        predicted.reading_page_key(),
                        "{orientation:?} {front_buttons:?} {button:?}"
                    );
                    // The press's own sample rides in the request, which
                    // is why staging compares keys and not requests.
                    assert_ne!(rendered, predicted);
                }
                assert_eq!(forward_keys, 2, "{orientation:?} {front_buttons:?}");
            }
        }
    }

    #[test]
    fn no_next_page_is_predicted_past_the_end_or_outside_reading() {
        let mut last = reading_card_book();
        last.page = 9;
        assert_eq!(last.next_page_request(CTX), None);
        assert_eq!(press(last, Button::Next).page, 9);

        let mut waiting = reading_card_book();
        waiting.read_request_pending = true;
        assert_eq!(waiting.next_page_request(CTX), None);

        for view in [
            AppView::Home,
            AppView::Library,
            AppView::Chapters,
            AppView::Wireless,
            AppView::Settings,
        ] {
            let mut elsewhere = reading_card_book();
            elsewhere.view = view;
            assert_eq!(elsewhere.next_page_request(CTX), None, "{view:?}");
            let request = elsewhere.render_request(RenderKind::Page);
            assert_eq!(request.reading_page_key(), None);
        }

        let mut built_in = reading_card_book();
        built_in.book_id = 0; // Built-in book
        assert_eq!(built_in.next_page_request(CTX), None);
        assert_eq!(
            built_in.render_request(RenderKind::Page).reading_page_key(),
            None
        );
    }

    #[test]
    fn reading_page_key_tracks_what_the_page_draws_from() {
        let request = reading_card_book().render_request(RenderKind::Page);
        let key = request.reading_page_key().unwrap();
        let mut pressed = request;
        pressed.kind = RenderKind::Battery;
        pressed.chapter = 2;
        pressed.selection = 2;
        pressed.page_count = 0;
        pressed.last_button = Some(Button::PageNext);
        pressed.battery_percent = 12;
        pressed.refresh_policy = RefreshPolicy::FullEveryTen;
        pressed.front_keys = FrontKeys::new(FrontButtons::PagesLeft, ReadingKeys::Direct);
        assert_eq!(pressed.reading_page_key(), Some(key));
        let mut other_page = request;
        other_page.page = 5;
        let mut flipped = request;
        flipped.orientation = DisplayOrientation::LandscapeButtonsTop;
        let mut heavier = request;
        heavier.font_weight = FontWeight::Heavy;
        let mut other_book = request;
        other_book.book_id += 1;
        let mut with_progress = request;
        with_progress.footer_percent = Some(42);
        for changed in [other_page, flipped, heavier, other_book, with_progress] {
            assert_ne!(changed.reading_page_key(), Some(key));
        }
    }

    #[test]
    fn reading_page_key_distinguishes_predicted_none_from_actual_footer_percent() {
        let state = reading_card_book();
        let predicted = state.next_page_request(CTX).unwrap();
        assert_eq!(predicted.footer_percent, None);
        let predicted_key = predicted.reading_page_key().unwrap();
        assert_eq!(predicted_key.footer_percent, None);

        // When the real render arrives, the display task attaches the background
        // build's progress before consulting the staging cache.
        let mut actual = predicted;
        actual.footer_percent = Some(45);
        let actual_key = actual.reading_page_key().unwrap();
        assert_eq!(actual_key.footer_percent, Some(45));

        assert_ne!(
            actual_key, predicted_key,
            "staged frame without progress rule must not hit for a render with progress"
        );
    }

    #[test]
    fn chapters_view_hides_subsections_by_default() {
        let mut state = ReaderState::boot();
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_chapter_count = 6;
        // Chapters 1, 2, 5 are subsections (bits 1, 2, 5 set)
        state.sd_chapter_subsections[0] = (1 << 1) | (1 << 2) | (1 << 5);

        assert!(!state.is_chapter_subsection(0));
        assert!(state.is_chapter_subsection(1));
        assert!(state.is_chapter_subsection(2));
        assert!(!state.is_chapter_subsection(3));
        assert!(!state.is_chapter_subsection(4));
        assert!(state.is_chapter_subsection(5));

        assert!(state.chapter_has_subsections(0));
        assert!(!state.chapter_has_subsections(1));
        assert!(!state.chapter_has_subsections(2));
        assert!(!state.chapter_has_subsections(3));
        assert!(state.chapter_has_subsections(4));
        assert!(!state.chapter_has_subsections(5));

        assert_eq!(state.find_parent_chapter(1), Some(0));
        assert_eq!(state.find_parent_chapter(2), Some(0));
        assert_eq!(state.find_parent_chapter(5), Some(4));
        assert_eq!(state.find_parent_chapter(0), None);
        assert_eq!(state.find_parent_chapter(3), None);

        // With chapters_expanded = None, only top-level chapters (0, 3, 4) are visible
        assert_eq!(state.chapters_expanded, None);
        assert!(state.is_chapter_visible(0));
        assert!(!state.is_chapter_visible(1));
        assert!(!state.is_chapter_visible(2));
        assert!(state.is_chapter_visible(3));
        assert!(state.is_chapter_visible(4));
        assert!(!state.is_chapter_visible(5));

        // Forward navigation across visible chapters only
        assert_eq!(state.next_visible_chapter(0, CTX), 3);
        assert_eq!(state.next_visible_chapter(3, CTX), 4);
        assert_eq!(state.next_visible_chapter(4, CTX), 0);

        // Backward navigation across visible chapters only
        assert_eq!(state.prev_visible_chapter(0, CTX), 4);
        assert_eq!(state.prev_visible_chapter(4, CTX), 3);
        assert_eq!(state.prev_visible_chapter(3, CTX), 0);
    }

    #[test]
    fn chapters_view_page_previous_toggles_expansion() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.view = AppView::Chapters;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_chapter_count = 6;
        state.sd_chapter_pages[0] = 0;
        state.sd_chapter_pages[1] = 5;
        state.sd_chapter_pages[2] = 10;
        state.sd_chapter_pages[3] = 15;
        state.sd_chapter_pages[4] = 20;
        state.sd_chapter_pages[5] = 25;
        // Chapters 1, 2, 5 are subsections
        state.sd_chapter_subsections[0] = (1 << 1) | (1 << 2) | (1 << 5);
        state.selection = 0;

        // Pressing PagePrevious on chapter 0 expands it
        let expanded = press(state, Button::PagePrevious);
        assert_eq!(expanded.chapters_expanded, Some(0));
        assert_eq!(expanded.selection, 0);

        // Subsections 1 and 2 are now visible, but 5 (child of 4) is still hidden
        assert!(expanded.is_chapter_visible(1));
        assert!(expanded.is_chapter_visible(2));
        assert!(!expanded.is_chapter_visible(5));

        // Forward navigation visits expanded subsections
        let at_1 = press(expanded, Button::Next);
        assert_eq!(at_1.selection, 1);
        let at_2 = press(at_1, Button::Next);
        assert_eq!(at_2.selection, 2);
        let at_3 = press(at_2, Button::Next);
        assert_eq!(at_3.selection, 3);

        // Pressing PagePrevious on child subsection collapses parent and focuses parent
        let collapsed_from_child = press(at_1, Button::PagePrevious);
        assert_eq!(collapsed_from_child.chapters_expanded, None);
        assert_eq!(collapsed_from_child.selection, 0);

        // Pressing PagePrevious on parent chapter collapses it
        let collapsed_from_parent = press(expanded, Button::PagePrevious);
        assert_eq!(collapsed_from_parent.chapters_expanded, None);
        assert_eq!(collapsed_from_parent.selection, 0);

        // Pressing PagePrevious on chapter 3 (no subsections) is a no-op
        let mut on_chapter_3 = state;
        on_chapter_3.selection = 3;
        let press_on_3 = press(on_chapter_3, Button::PagePrevious);
        assert_eq!(press_on_3.chapters_expanded, None);
        assert_eq!(press_on_3.selection, 3);
    }

    #[test]
    fn reading_view_confirm_auto_expands_if_in_subsection() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_chapter_count = 6;
        state.sd_chapter_subsections[0] = (1 << 1) | (1 << 2) | (1 << 5);

        // In subsection 2 (child of chapter 0)
        state.chapter = 2;
        let opened = press(state, Button::Confirm);
        assert_eq!(opened.view, AppView::Chapters);
        assert_eq!(opened.selection, 2);
        assert_eq!(opened.chapters_expanded, Some(0));

        // In top-level chapter 3
        state.chapter = 3;
        let opened_3 = press(state, Button::Confirm);
        assert_eq!(opened_3.view, AppView::Chapters);
        assert_eq!(opened_3.selection, 3);
        assert_eq!(opened_3.chapters_expanded, None);
    }

    #[test]
    fn chapters_view_supports_subsections_past_128_entries() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.view = AppView::Chapters;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_chapter_count = 200;
        // Chapter 150 is parent; 151 and 152 are subsections past index 128
        state.sd_chapter_subsections[151 / 8] |= 1 << (151 % 8);
        state.sd_chapter_subsections[152 / 8] |= 1 << (152 % 8);
        state.selection = 150;

        assert!(!state.is_chapter_subsection(150));
        assert!(state.chapter_has_subsections(150));
        assert!(state.is_chapter_subsection(151));
        assert!(state.is_chapter_subsection(152));
        assert_eq!(state.find_parent_chapter(151), Some(150));
        assert_eq!(state.find_parent_chapter(152), Some(150));

        // Subsections past 128 are collapsed by default
        assert!(!state.is_chapter_visible(151));
        assert!(!state.is_chapter_visible(152));
        assert_eq!(state.next_visible_chapter(150, CTX), 153);

        // Pressing PagePrevious on chapter 150 expands it
        let expanded = press(state, Button::PagePrevious);
        assert_eq!(expanded.chapters_expanded, Some(150));
        assert!(expanded.is_chapter_visible(151));
        assert!(expanded.is_chapter_visible(152));
        assert_eq!(expanded.next_visible_chapter(150, CTX), 151);

        // In Reading view inside chapter 151, confirm auto-expands chapter 150
        let mut reading_state = state;
        reading_state.view = AppView::Reading;
        reading_state.chapter = 151;
        let opened = press(reading_state, Button::Confirm);
        assert_eq!(opened.view, AppView::Chapters);
        assert_eq!(opened.selection, 151);
        assert_eq!(opened.chapters_expanded, Some(150));
    }

    #[test]
    fn chapters_view_supports_subsections_past_256_entries() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::LandscapeButtonsBottom;
        state.view = AppView::Chapters;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_chapter_count = 350;
        // Chapter 300 is parent; 301 and 302 are subsections past index 256
        state.sd_chapter_subsections[301 / 8] |= 1 << (301 % 8);
        state.sd_chapter_subsections[302 / 8] |= 1 << (302 % 8);
        state.selection = 300;

        assert!(!state.is_chapter_subsection(300));
        assert!(state.chapter_has_subsections(300));
        assert!(state.is_chapter_subsection(301));
        assert!(state.is_chapter_subsection(302));
        assert_eq!(state.find_parent_chapter(301), Some(300));
        assert_eq!(state.find_parent_chapter(302), Some(300));

        // Subsections past 256 are collapsed by default
        assert!(!state.is_chapter_visible(301));
        assert!(!state.is_chapter_visible(302));
        assert_eq!(state.next_visible_chapter(300, CTX), 303);

        // Pressing PagePrevious on chapter 300 expands it
        let expanded = press(state, Button::PagePrevious);
        assert_eq!(expanded.chapters_expanded, Some(300));
        assert!(expanded.is_chapter_visible(301));
        assert!(expanded.is_chapter_visible(302));
        assert_eq!(expanded.next_visible_chapter(300, CTX), 301);

        // In Reading view inside chapter 301, confirm auto-expands chapter 300
        let mut reading_state = state;
        reading_state.view = AppView::Reading;
        reading_state.chapter = 301;
        let opened = press(reading_state, Button::Confirm);
        assert_eq!(opened.view, AppView::Chapters);
        assert_eq!(opened.selection, 301);
        assert_eq!(opened.chapters_expanded, Some(300));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn chapters_row_tap_opens_target_or_toggles_subsections() {
        let mut state = ReaderState::boot();
        state.orientation = DisplayOrientation::PortraitButtonsLeft;
        state.view = AppView::Chapters;
        state.book_id = ReaderSource::sd(0).book_id();
        state.sd_chapter_count = 23;
        for ch in 0..23u16 {
            state.sd_chapter_pages[ch as usize] = ch * 10 + 1;
        }
        // Make chapter 3 have subsection 4
        state.sd_chapter_subsections[0] |= 1 << 4;
        state.selection = 0;

        // Visible rows when collapsed: 0, 1, 2, 3, 5, 6, 7, ...
        // Row 6 -> chapter 7!
        let tapped = state.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 6,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(tapped.view, AppView::Reading);
        assert_eq!(tapped.chapter, 7);
        assert_eq!(tapped.selection, 7);
        assert_eq!(tapped.page, 71);

        // Tapping disclosure zone on chapter WITHOUT subsections still opens it.
        let opened_leaf = state.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 6,
                    toggle_expand: true,
                },
            },
        );
        assert_eq!(opened_leaf.view, AppView::Reading);
        assert_eq!(opened_leaf.chapter, 7);

        // Tapping disclosure zone on parent chapter 3 toggles expansion and stays in Chapters.
        let expanded = state.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 3,
                    toggle_expand: true,
                },
            },
        );
        assert_eq!(expanded.view, AppView::Chapters);
        assert_eq!(expanded.selection, 3);
        assert_eq!(expanded.chapters_expanded, Some(3));

        // Now row 4 is subsection 4! Tapping it opens chapter 4.
        let sub = expanded.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 4,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(sub.view, AppView::Reading);
        assert_eq!(sub.chapter, 4);
        assert_eq!(sub.page, 41);

        // Selection 22 is visible ordinal 21. The second portrait page
        // starts at ordinal 15, which skips subsection 4 and opens chapter 16.
        let mut scrolled = state;
        scrolled.selection = 22;
        let jumped = scrolled.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 0,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(jumped.view, AppView::Reading);
        assert_eq!(jumped.chapter, 16);
        assert_eq!(jumped.page, 161);

        // Out-of-bounds row on a short TOC and mismatched view are ignored cleanly.
        let mut short = state;
        short.sd_chapter_count = 3;
        let unchanged = short.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 5,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(unchanged.view, AppView::Chapters);
        assert_eq!(unchanged.selection, 0);

        let stale_view = state.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 1,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(stale_view.view, AppView::Chapters);
        assert_eq!(stale_view.selection, 0);
    }

    #[test]
    fn toc_scroll_start_with_children_reveals_expanded_subsections_keeping_parent_visible() {
        // Without expanded children, matches aligned_page_start.
        assert_eq!(toc_scroll_start_with_children(14, 30, 15, 0), 0);
        assert_eq!(toc_scroll_start_with_children(29, 40, 15, 0), 15);

        // Last row of portrait page (row 14) with 1 child shifts by 1 so parent + child are visible.
        assert_eq!(toc_scroll_start_with_children(14, 30, 15, 1), 1);
        // Last row with 4 children shifts by 4 (rows 4..=18: parent at 14, children 15..=18).
        assert_eq!(toc_scroll_start_with_children(14, 30, 15, 4), 4);
        // Last row with more children than rows - 1 keeps the parent at row 0 and shows 14 children.
        assert_eq!(toc_scroll_start_with_children(14, 40, 15, 20), 14);
        // Second page last row (row 29, aligned base 15) with 3 children shifts to 18.
        assert_eq!(toc_scroll_start_with_children(29, 40, 15, 3), 18);
        // Mid-page parent whose children already fit stays at aligned page base.
        assert_eq!(toc_scroll_start_with_children(10, 30, 15, 4), 0);
        // Mid-page parent whose children spill past bottom shifts just enough to show them.
        assert_eq!(toc_scroll_start_with_children(12, 30, 15, 4), 2);
        // Landscape (9 rows): last row (8) with 2 children shifts to 2.
        assert_eq!(toc_scroll_start_with_children(8, 20, 9, 2), 2);
    }

    #[test]
    fn bezel_expanded_toc_pages_partition_rows_and_repeat_from_displayed_cursor() {
        for rows in [9, 15] {
            let parent = rows - 1;
            let total = rows * 2 + 1;
            let branch = Some((parent, 3));
            assert_eq!(bezel_toc_viewport(0, total, rows, branch), (0, 3));
            for selection in 3..3 + rows {
                assert_eq!(
                    bezel_toc_viewport(selection, total, rows, branch),
                    (3, rows)
                );
            }
            assert_eq!(
                bezel_toc_viewport(3 + rows, total, rows, branch),
                (3 + rows, rows - 2)
            );
            assert_eq!(
                bezel_toc_repeat_index(parent, total, rows, branch, false),
                2
            );
            let next = bezel_toc_repeat_index(parent, total, rows, branch, true);
            assert_eq!(next, 2 * rows - 1);
            assert_eq!(
                bezel_toc_repeat_index(next, total, rows, branch, false),
                parent
            );
            assert_eq!(
                bezel_toc_repeat_index(next, total, rows, branch, true),
                next
            );
            assert_eq!(
                bezel_toc_viewport(parent, rows + 3, rows, branch),
                (3, rows)
            );
            assert_eq!(
                bezel_toc_repeat_index(parent, rows + 3, rows, branch, true),
                parent
            );

            // Expanding a later parent leaves preceding full pages aligned.
            let later_parent = 2 * rows - 1;
            let later_branch = Some((later_parent, 3));
            let later_total = 4 * rows;
            assert_eq!(
                bezel_toc_viewport(0, later_total, rows, later_branch),
                (0, rows)
            );
            assert_eq!(
                bezel_toc_viewport(rows, later_total, rows, later_branch),
                (rows, 3)
            );
            assert_eq!(
                bezel_toc_viewport(later_parent, later_total, rows, later_branch),
                (rows + 3, rows)
            );
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn bezel_resolve_visible_chapter_row_accounts_for_expanded_last_row_shift() {
        let mut state = reading(2, 14, 0);
        state.sd_chapter_count = 20;
        // Parent 14 has 3 subsections (15, 16, 17).
        state.sd_chapter_subsections[15 / 8] |= 1 << (15 % 8);
        state.sd_chapter_subsections[16 / 8] |= 1 << (16 % 8);
        state.sd_chapter_subsections[17 / 8] |= 1 << (17 % 8);
        state.view = AppView::Chapters;
        state.selection = 14;
        state = state.toggle_chapter_expansion();
        assert_eq!(state.chapters_expanded, Some(14));
        assert_eq!(state.expanded_children_at(14), 3);

        // With 15 portrait rows, start shifts to 3, so row 11 is parent 14 and rows 12..=14 are 15..=17.
        assert_eq!(state.resolve_visible_chapter_row(CTX, 11), Some(14));
        assert_eq!(state.resolve_visible_chapter_row(CTX, 12), Some(15));
        assert_eq!(state.resolve_visible_chapter_row(CTX, 14), Some(17));
        state.selection = 15;
        assert_eq!(state.resolve_visible_chapter_row(CTX, 0), Some(3));
        assert_eq!(state.resolve_visible_chapter_row(CTX, 14), Some(17));
        state.selection = 2;
        assert_eq!(state.resolve_visible_chapter_row(CTX, 2), Some(2));
        assert_eq!(state.resolve_visible_chapter_row(CTX, 3), None);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn library_and_settings_row_taps_select_and_activate_rows() {
        let mut lib = ReaderState::boot();
        lib.view = AppView::Library;
        lib.library_count = 4;
        lib.library_books = 3;
        lib.selection = 0;

        let chosen = lib.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 2,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(chosen.selection, 2);
        assert!(matches!(
            chosen.library_browse,
            LibraryBrowse::Choosing { index: 2, .. }
        ));

        // Modal sheet fences list row taps underneath it: outside tap dismisses it.
        let mut with_sheet = lib;
        with_sheet.library_menu = LibraryMenu::Sheet { row: 0 };
        let dismissed = with_sheet.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::DismissLibraryModal,
            },
        );
        assert!(dismissed.library_browse.is_idle());
        assert_eq!(dismissed.selection, 0);
        assert_eq!(dismissed.library_menu, LibraryMenu::None);

        // Leading-gutter tap on a book row selects it and opens the BezelKeys default row.
        let gutter_open = lib.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 1,
                    toggle_expand: true,
                },
            },
        );
        assert_eq!(gutter_open.selection, 1);
        assert_eq!(
            gutter_open.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
        assert!(gutter_open.library_browse.is_idle());

        // Footer hint tap opens the BezelKeys default row on the selected book row.
        let footer_open = lib.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::OpenLibraryActionsSheet,
            },
        );
        assert_eq!(footer_open.selection, 0);
        assert_eq!(
            footer_open.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );

        // Tapping sheet row 1 opens Book details; outside tap dismisses Details.
        let details = gutter_open.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::LibrarySheetAction { row: 1 },
            },
        );
        assert_eq!(details.library_menu, LibraryMenu::Details);
        let details_closed = details.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::DismissLibraryModal,
            },
        );
        assert_eq!(details_closed.library_menu, LibraryMenu::None);

        // Tapping sheet row 0 executes Clear cache (Busy).
        let busy = gutter_open.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::LibrarySheetAction { row: 0 },
            },
        );
        assert_eq!(
            busy.library_menu,
            LibraryMenu::Busy {
                action: LibraryAction::ClearCache,
                index: 1,
                request_id: gutter_open.library_request_seq.wrapping_add(1),
            }
        );

        // LibraryMenu::Done clears the footer note and still opens the tapped row
        // on the very same tap, matching physical key input.
        let mut done = lib;
        done.library_menu = LibraryMenu::Done {
            action: LibraryAction::ClearCache,
            ok: true,
        };
        let opened_after_done = done.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 1,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(opened_after_done.library_menu, LibraryMenu::None);
        assert_eq!(opened_after_done.selection, 1);
        assert!(matches!(
            opened_after_done.library_browse,
            LibraryBrowse::Choosing { index: 1, .. }
        ));

        let mut settings = ReaderState::boot().with_frontlight_available(true);
        settings.orientation = DisplayOrientation::PortraitButtonsLeft;
        settings.view = AppView::Settings;
        settings.frontlight_brightness = 0;
        let placeholder = settings.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Settings,
                    row: 8,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(placeholder.selection, 8);
        assert_eq!(placeholder.image_mode, ImageMode::Placeholder);

        let lit = placeholder.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Settings,
                    row: 10,
                    toggle_expand: false,
                },
            },
        );
        assert_eq!(lit.selection, 10);
        assert_eq!(lit.frontlight_brightness, 10);
    }

    #[test]
    fn frontlight_toggle_preserves_nonzero_brightness_and_defaults_when_off() {
        // Boot starts with brightness = 0 and default toggle brightness (25%).
        let state = ReaderState::boot().with_frontlight_available(true);
        assert_eq!(state.frontlight_brightness, 0);

        let on_default = state.apply_input(
            CTX,
            InputEvent::ToggleFrontlight {
                battery_percent: 90,
            },
        );
        assert_eq!(
            on_default.frontlight_brightness,
            DEFAULT_FRONTLIGHT_TOGGLE_BRIGHTNESS
        );
        assert_eq!(on_default.battery_percent, 90);

        // Selecting 75% in Settings (row 10 = Frontlight) remembers 75% across toggle off -> on.
        let mut settings = on_default;
        settings.view = AppView::Settings;
        settings.selection = 10;
        let bright = press(press(settings, Button::Confirm), Button::Confirm);
        assert_eq!(bright.frontlight_brightness, 75);

        let dimmed = bright.apply_input(
            CTX,
            InputEvent::ToggleFrontlight {
                battery_percent: 90,
            },
        );
        assert_eq!(dimmed.frontlight_brightness, 0);

        let restored = dimmed.apply_input(
            CTX,
            InputEvent::ToggleFrontlight {
                battery_percent: 90,
            },
        );
        assert_eq!(restored.frontlight_brightness, 75);

        // Unavailable frontlight ignores ToggleFrontlight.
        let c3 = ReaderState::boot().with_frontlight_available(false);
        let c3_after = c3.apply_input(
            CTX,
            InputEvent::ToggleFrontlight {
                battery_percent: 90,
            },
        );
        assert_eq!(c3_after.frontlight_brightness, 0);
    }

    #[test]
    fn settings_image_mode_cycles_and_round_trips() {
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        state.selection = 8;
        assert_eq!(state.image_mode, ImageMode::Display);
        let display_stamp = state.layout_stamp();

        let placeholder = press(state, Button::Confirm);
        assert_eq!(placeholder.image_mode, ImageMode::Placeholder);
        assert_eq!(
            placeholder.persisted().image_mode,
            ImageMode::Placeholder as u8
        );
        assert_eq!(
            placeholder.render_request(RenderKind::Page).image_mode,
            ImageMode::Placeholder
        );
        assert_eq!(
            placeholder.layout_stamp(),
            display_stamp,
            "Display <-> Placeholder keeps identical layout_stamp"
        );
        assert!(!placeholder.type_settings().suppress_images);

        let suppress = press(placeholder, Button::Confirm);
        assert_eq!(suppress.image_mode, ImageMode::Suppress);
        assert_eq!(suppress.persisted().image_mode, ImageMode::Suppress as u8);
        assert_ne!(
            suppress.layout_stamp(),
            display_stamp,
            "Suppress must flip layout_stamp so cached pages repaginate and resolve_place runs"
        );
        assert!(suppress.type_settings().suppress_images);

        let display = press(suppress, Button::Confirm);
        assert_eq!(display.image_mode, ImageMode::Display);
        assert_eq!(display.layout_stamp(), display_stamp);

        // Changing image mode while reading triggers a FastClean refresh.
        let mut planner = RefreshPlanner::new();
        let mut reading_state = reading(0, 0, 1);
        let req_display = reading_state.render_request(RenderKind::Page);
        planner.record_render(req_display, RefreshMode::Full);
        reading_state.image_mode = ImageMode::Suppress;
        assert_eq!(
            planner.mode_for(reading_state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn margins_setting_cycles_persists_restores_and_changes_the_layout() {
        let mut state = ReaderState::boot();
        state.view = AppView::Settings;
        state.selection = 9;
        let narrow_stamp = state.layout_stamp();
        assert_eq!(state.margins, Margins::Narrow);
        assert_eq!(state.persisted().margins, Margins::Narrow as u8);

        let book = press(state, Button::Confirm);
        assert_eq!(book.margins, Margins::Book);
        assert_eq!(book.persisted().margins, Margins::Book as u8);
        assert_eq!(book.render_request(RenderKind::Page).margins, Margins::Book);
        assert_eq!(book.type_settings().margins, Margins::Book);
        let wide = press(book, Button::Confirm);
        assert_eq!(wide.margins, Margins::Wide);
        assert_eq!(wide.persisted().margins, Margins::Wide as u8);

        // Each value repaginates, so each has its own stamp.
        assert_ne!(book.layout_stamp(), narrow_stamp);
        assert_ne!(wide.layout_stamp(), narrow_stamp);
        assert_ne!(wide.layout_stamp(), book.layout_stamp());
        let narrow = press(wide, Button::Confirm);
        assert_eq!(narrow.margins, Margins::Narrow);
        assert_eq!(narrow.layout_stamp(), narrow_stamp);

        let saved = |margins| LibraryEvent::SettingsRestored {
            reading_orientation: 0,
            refresh_policy: 0,
            font_size: FontSize::Medium as u8,
            line_spacing: LineSpacing::Normal as u8,
            font_weight: 0,
            font_family: 0,
            front_buttons: 0,
            alignment: 0,
            image_mode: 0,
            margins,
            clock_format: 0,
        };
        let restored = ReaderState::boot().apply_library_event(CTX, saved(Margins::Wide as u8));
        assert_eq!(restored.margins, Margins::Wide);
        // A value this build does not know leaves the setting alone.
        assert_eq!(
            restored.apply_library_event(CTX, saved(3)).margins,
            Margins::Wide
        );

        let mut planner = RefreshPlanner::new();
        let mut reading_state = reading(0, 0, 1);
        planner.record_render(
            reading_state.render_request(RenderKind::Page),
            RefreshMode::Full,
        );
        reading_state.margins = Margins::Book;
        assert_eq!(
            planner.mode_for(reading_state.render_request(RenderKind::Page)),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn a_margin_change_in_settings_reopens_the_book_at_its_place() {
        let mut home = reading(0, 3, 120);
        home.stamp_page_layout();
        home.view = AppView::Home;
        home.selection = 0;
        // The current page was counted under Narrow, then Settings set Wide.
        home.margins = Margins::Wide;

        let back = press(home, Button::Confirm);
        assert_eq!(back.view, AppView::Reading);
        match storage_command_for_transition(&home, &back, 17) {
            Some(StorageCommand::OpenBook {
                resolve_place,
                type_settings,
                ..
            }) => {
                assert!(resolve_place);
                assert_eq!(type_settings.margins, Margins::Wide);
            }
            other => panic!("expected an open that resolves the place, got {other:?}"),
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_type_sheet_sets_margins_and_touch_settings_leaves_them_out() {
        let mut state = reading(0, 3, 120);
        state.input_model = UiInputModel::TouchFirst;
        state.reading_overlay = ReadingOverlay::TouchTypeSheet;
        state.stamp_page_layout();
        assert!(state.can_adjust_touch_setting(SettingKey::Margins));

        let set = |state: ReaderState, margins| {
            choose_type(state, SettingKey::Margins, SettingValue::Margins(margins))
        };
        let wide = set(state, Margins::Wide);
        assert_eq!(wide.view, AppView::Reading);
        assert_eq!(wide.margins, Margins::Wide);
        assert_eq!(wide.page, 120);
        match storage_command_for_transition(&state, &wide, 17) {
            Some(StorageCommand::OpenBook {
                previous: Some(departing),
                resolve_place,
                type_settings,
                ..
            }) => {
                assert_eq!(departing.margins, Margins::Narrow as u8);
                assert!(resolve_place);
                assert_eq!(type_settings.margins, Margins::Wide);
            }
            other => panic!("expected an open that resolves the place, got {other:?}"),
        }
        // A reopen that fails puts the margins back.
        let rolled_back = wide.restore_after_failed_open(state.open_rollback());
        assert_eq!(rolled_back.margins, Margins::Narrow);

        // The touch Settings list has no Margins row and takes no change.
        let mut settings = state;
        settings.view = AppView::Settings;
        settings.reading_overlay = ReadingOverlay::None;
        assert!(!settings.can_adjust_touch_setting(SettingKey::Margins));
        assert_eq!(set(settings, Margins::Wide).margins, Margins::Narrow);
        for frontlight in [false, true] {
            assert_eq!(
                touch_settings_row_for_key(SettingKey::Margins, frontlight),
                None
            );
            let rows = usize::from(settings_item_count_for_model(frontlight, true));
            for row in 0..rows {
                let key = setting_key_for_row(settings_row_index(row, true), frontlight);
                assert!(key.is_some());
                assert!(!matches!(
                    key,
                    Some(SettingKey::Margins | SettingKey::FrontButtons)
                ));
            }
        }
    }

    #[test]
    fn settings_visible_rows_covers_all_items_in_portrait() {
        // The key boards' list ends with the Key sheet row.
        assert_eq!(
            settings_visible_rows(true, false),
            usize::from(SETTINGS_ITEMS) + 1
        );
        assert_eq!(
            settings_visible_rows(true, true),
            usize::from(SETTINGS_ITEMS_WITH_FRONTLIGHT) + 1
        );
        assert_eq!(settings_visible_rows(false, false), 8);
        assert_eq!(settings_visible_rows(false, true), 8);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn portrait_settings_pages_left_legacy_back_tap_returns_home() {
        let mut settings = ReaderState::boot();
        settings.orientation = DisplayOrientation::PortraitButtonsLeft;
        settings.front_buttons = FrontButtons::PagesLeft;
        settings.view = AppView::Settings;
        settings.selection = 2;

        let next = settings.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::LegacyButton(Button::Back),
            },
        );
        assert_eq!(next.view, AppView::Home);
        assert_eq!(next.selection, 0);
    }

    #[test]
    fn chapters_loaded_metadata_and_size_contract() {
        let book_id = ReaderSource::sd(0).book_id();
        let mut chapter_pages = [0u16; MAX_SD_CHAPTERS];
        chapter_pages[1] = 12;
        let mut chapter_subsections = [0u8; MAX_SD_CHAPTER_SUBSECTIONS / 8];
        chapter_subsections[0] = 0b0100;
        let event = LibraryEvent::ChaptersLoaded {
            request_id: 42,
            book_id,
            pages: 50,
            complete: true,
            chapters: 4,
            current_chapter: 2,
            chapter_pages,
            chapter_subsections,
            layout_stamp: None,
        };
        assert!(event.must_be_delivered());
        assert_eq!(open_answered_for(&event), None);
        // Under `not(touch-ui)` (C3), adding `layout_stamp: Option<LayoutStamp>`
        // (2 bytes) grows `LibraryEvent` by 4 aligned bytes (408 -> 412).
        // Under `touch-ui` (S3), it fits into the existing 2 bytes of tail
        // padding after `place_pending` and `jump_landing`, staying 412 bytes.
        assert_eq!(
            core::mem::size_of::<LibraryEvent>(),
            412,
            "LibraryEvent stays within its 412-byte budget on both C3 and S3"
        );

        let mut reading = ReaderState::boot();
        reading.book_id = book_id;
        reading.view = AppView::Chapters;
        reading.page = 17;
        let folded = reading.apply_library_event(CTX, event);
        assert_eq!(folded.sd_page_count, 50);
        assert_eq!(folded.sd_total_pages, 50);
        assert_eq!(folded.sd_chapter_count, 4);
        assert_eq!(folded.chapter, 2);
        assert_eq!(folded.page, 17);
        assert_eq!(folded.sd_chapter_pages[1], 12);
        assert_eq!(folded.sd_chapter_subsections[0], 0b0100);
    }

    #[test]
    fn chapters_loaded_does_not_clear_unreadable_book_or_clamp_page() {
        let unreadable = ReaderSource::sd(2).book_id();
        let next_book = ReaderSource::sd(3).book_id();

        let state = reading(2, 1, 42).apply_library_event(
            CTX,
            LibraryEvent::BookOpenUnreadable {
                book_id: unreadable,
                request_tag: 0,
            },
        );
        assert!(state.book_unreadable());
        assert_eq!(state.page, 42);

        let after_chapters = state.apply_library_event(
            CTX,
            LibraryEvent::ChaptersLoaded {
                request_id: 9,
                book_id: unreadable,
                pages: 1,
                complete: false,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                layout_stamp: None,
            },
        );
        assert!(after_chapters.book_unreadable());
        assert_eq!(after_chapters.page, 42);

        let mut moving_on = after_chapters;
        moving_on.book_id = next_book;
        moving_on.page = 0;
        moving_on.chapter = 0;
        match storage_command_for_transition(&after_chapters, &moving_on, 1) {
            Some(StorageCommand::OpenBook { previous, .. }) => assert!(
                previous.is_none(),
                "leaving a still-unreadable book after ChaptersLoaded must not emit close-out position"
            ),
            other => panic!("expected an open, got {other:?}"),
        }
    }

    #[test]
    fn touch_viewport_paging_helpers_cover_capacities_and_boundaries() {
        assert_eq!(touch_library_visible_rows(true), 11);
        assert_eq!(touch_library_visible_rows(false), 6);
        assert_eq!(touch_toc_visible_rows(true), 11);
        assert_eq!(touch_toc_visible_rows(false), 6);
        assert_eq!(touch_settings_visible_rows(true, 10), 10);
        assert_eq!(touch_settings_visible_rows(false, 10), 5);
        // One row more than the roomy list holds closes the rows up
        // instead of adding a page for it.
        assert_eq!(touch_settings_visible_rows(true, 11), 11);
        assert_eq!(touch_settings_visible_rows(false, 11), 6);

        // Empty list stays at page 1 of 1 with start 0.
        assert_eq!(aligned_page_start(4, 0, 10), 0);
        assert_eq!(clamp_page_start(10, 0, 10), 0);
        assert_eq!(step_page_next(0, 0, 10), 0);
        assert_eq!(step_page_prev(0, 0, 10), 0);
        assert_eq!(viewport_page_info(0, 0, 10), (1, 1));

        // Exact-multiple and partial-last-page alignment + no-wrap bounds.
        assert_eq!(aligned_page_start(0, 23, 10), 0);
        assert_eq!(aligned_page_start(9, 23, 10), 0);
        assert_eq!(aligned_page_start(10, 23, 10), 10);
        assert_eq!(aligned_page_start(22, 23, 10), 20);
        assert_eq!(aligned_page_start(99, 23, 10), 20);
        assert_eq!(clamp_page_start(15, 23, 10), 10);
        assert_eq!(clamp_page_start(30, 23, 10), 20);
        assert_eq!(clamp_page_start(20, 20, 10), 10);

        assert_eq!(step_page_next(0, 23, 10), 10);
        assert_eq!(step_page_next(10, 23, 10), 20);
        assert_eq!(step_page_next(20, 23, 10), 20);
        assert_eq!(step_page_prev(20, 23, 10), 10);
        assert_eq!(step_page_prev(10, 23, 10), 0);
        assert_eq!(step_page_prev(0, 23, 10), 0);
        assert_eq!(viewport_page_info(0, 23, 10), (1, 3));
        assert_eq!(viewport_page_info(10, 23, 10), (2, 3));
        assert_eq!(viewport_page_info(20, 23, 10), (3, 3));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_library_pagination_nested_folder_and_reanchor() {
        let mut state = in_library(0, 24);
        state.input_model = UiInputModel::TouchFirst;
        state.library_books = 20;
        state.orientation = DisplayOrientation::PortraitButtonsLeft;
        state.touch_viewport_start = 0;

        // Paging advances 0 -> 11 -> 22 and does not wrap past 22.
        let p2 = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(p2.touch_viewport_start, 11);
        assert_eq!(p2.selection, 11);
        let p3 = p2.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(p3.touch_viewport_start, 22);
        let clamped_end = p3.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(clamped_end.touch_viewport_start, 22);

        // A restored folder row is not necessarily the first row on its page.
        let mut anchored = p3;
        anchored.selection = 23;
        let unchanged = anchored.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(unchanged, anchored);

        // Tap folder row 1 on page 3 (22 + 1 = index 23, which is a folder).
        let entering = p3.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 1,
                    toggle_expand: false,
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(entering.selection, 23);
        let req_id = entering.library_browse.request_id().expect("choosing");
        let in_subfolder = entering.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(req_id),
                browse_epoch: 2,
                depth: 1,
                count: 18,
                books: 18,
                selection: 14,
            },
        );
        assert_eq!(in_subfolder.library_depth, 1);
        assert_eq!(in_subfolder.selection, 14);
        assert_eq!(
            in_subfolder.touch_viewport_start, 11,
            "FolderListed re-anchors TouchFirst viewport to selection"
        );

        // Rotating to landscape (6 rows/page) re-anchors 14 -> 12.
        let mut flipped = in_subfolder;
        flipped.selection = 14;
        let flipped = flipped.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 0,
            },
        );
        assert_eq!(flipped.view, AppView::Settings);

        // Up from nested folder via HomeTap leaves subfolder.
        let leaving = in_subfolder.apply_input(CTX, InputEvent::home_tap(80));
        assert!(matches!(
            leaving.library_browse,
            LibraryBrowse::Leaving { .. }
        ));
        assert_eq!(leaving.view, AppView::Library);

        // Verify reanchor helper when switching portrait <-> landscape in Library (6 rows/page).
        let mut lnd = in_subfolder;
        lnd.orientation = DisplayOrientation::LandscapeButtonsBottom;
        lnd.selection = 7;
        lnd.reanchor_touch_viewport(CTX);
        assert_eq!(lnd.touch_viewport_start, 6);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_library_shrink_and_unreadable_clamp_viewport() {
        let mut state = in_library(22, 24);
        state.input_model = UiInputModel::TouchFirst;
        state.orientation = DisplayOrientation::PortraitButtonsLeft;
        state.touch_viewport_start = 22;

        let shrunk = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 14,
                catalog_epoch: 2,
            },
        );
        assert_eq!(shrunk.selection, 13);
        assert_eq!(shrunk.touch_viewport_start, 11);
        let next = InputEvent::Touch {
            action: touch::UiAction::ListPageNext,
            frame_epoch: 0,
        };
        assert_eq!(shrunk.apply_input(CTX, next), shrunk);

        let empty = shrunk.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 3,
            },
        );
        let unreadable = shrunk.apply_library_event(
            CTX,
            LibraryEvent::LibraryUnreadable {
                browse_epoch: shrunk.library_browse_epoch.wrapping_add(1),
            },
        );
        for state in [empty, unreadable] {
            assert_eq!(state.library_count, 0);
            assert_eq!(state.selection, 0);
            assert_eq!(state.touch_viewport_start, 0);
            assert_eq!(state.apply_input(CTX, next), state);
            assert_eq!(
                state.apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::ListPagePrev,
                        frame_epoch: 0,
                    },
                ),
                state
            );
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_deep_toc_expand_collapse_and_row_activation() {
        let mut state = reading(0, 128, 300);
        state.input_model = UiInputModel::TouchFirst;
        state.orientation = DisplayOrientation::PortraitButtonsLeft;
        state.sd_chapter_count = 150;
        // Mark 129..=131 as subsections under parent chapter 128.
        state.sd_chapter_subsections[129 / 8] |= 1 << (129 % 8);
        state.sd_chapter_subsections[130 / 8] |= 1 << (130 % 8);
        state.sd_chapter_subsections[131 / 8] |= 1 << (131 % 8);

        let toc = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Chapters),
                frame_epoch: 0,
            },
        );
        assert_eq!(toc.view, AppView::Chapters);
        assert_eq!(toc.selection, 128);
        // Chapters 129..131 are collapsed, so visible indices before 128 are 0..128 (128 items -> 121..132).
        assert_eq!(toc.touch_viewport_start, 121);

        // Tap chevron on row 7 (visible 121 + 7 = physical 128) to expand subsections.
        let expanded = toc.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 7,
                    toggle_expand: true,
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(expanded.chapters_expanded, Some(128));
        assert_eq!(expanded.touch_viewport_start, 121);

        // Advance to next TOC page (132): row 0 is physical 132, row 1 is physical 133.
        let paged = expanded.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(paged.touch_viewport_start, 132);
        let jumped = paged.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 1,
                    toggle_expand: false,
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(jumped.view, AppView::Reading);
        assert_eq!(jumped.chapter, 133);

        // Collapsing while anchored past chapter 128 re-anchors cleanly.
        let collapsed = expanded.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 7,
                    toggle_expand: true,
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(collapsed.chapters_expanded, None);
        assert_eq!(collapsed.touch_viewport_start, 121);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_library_modal_and_busy_precedence() {
        let mut base = in_library(0, 15);
        base.input_model = UiInputModel::TouchFirst;
        base.library_books = 15;

        // While Sheet or Details is open, background row taps and paging are refused.
        let mut with_sheet = base;
        with_sheet.library_menu = LibraryMenu::Sheet { row: 0 };
        let ignored_row = with_sheet.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 2,
                    toggle_expand: false,
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(ignored_row, with_sheet);
        let ignored_page = with_sheet.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(ignored_page, with_sheet);

        // Back dismisses Sheet and stays in Library.
        let dismissed = with_sheet.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        assert_eq!(dismissed.view, AppView::Library);
        assert_eq!(dismissed.library_menu, LibraryMenu::None);

        // Done clears when paging or tapping another row.
        let mut with_done = base;
        with_done.library_menu = LibraryMenu::Done {
            action: LibraryAction::ClearCache,
            ok: true,
        };
        let paged_after_done = with_done.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(paged_after_done.library_menu, LibraryMenu::None);
        assert_eq!(paged_after_done.touch_viewport_start, 11);

        // Active LibraryBrowse wait blocks row taps & sheet, but HomeTap/Back cancels to Idle in Library.
        let mut browsing = base;
        browsing.library_browse = LibraryBrowse::Choosing {
            index: 1,
            request_id: 9,
            browse_epoch: EPOCH,
            rescanning: true,
        };
        assert_eq!(
            browsing.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::ListPageNext,
                    frame_epoch: 0,
                },
            ),
            browsing
        );
        let canceled = browsing.apply_input(CTX, InputEvent::home_tap(75));
        assert_eq!(canceled.view, AppView::Library);
        assert_eq!(canceled.library_browse, LibraryBrowse::Idle);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn bezel_and_touch_first_library_sheet_defaults() {
        assert_eq!(
            LIBRARY_ACTIONS,
            &[LibraryAction::ClearCache, LibraryAction::Details]
        );

        let bezel = in_library(2, 6);
        let bezel_sheet = press(bezel, Button::PagePrevious);
        assert_eq!(
            bezel_sheet.library_menu,
            LibraryMenu::Sheet {
                row: BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
        assert_eq!(bezel_sheet.selection, 2);

        // First Confirm in BezelKeys opens Book details without clearing cache.
        let details = press(bezel_sheet, Button::Confirm);
        assert_eq!(details.library_menu, LibraryMenu::Details);
        assert_eq!(details.selection, 2);
        assert_eq!(
            library_action_command_for_transition(&bezel_sheet, &details),
            None
        );

        // Closing Details restores the original selection with no sheet open.
        let closed = press(details, Button::Back);
        assert_eq!(closed.library_menu, LibraryMenu::None);
        assert_eq!(closed.selection, 2);

        // Explicit Previous or Next selects Clear cache, and Confirm clears the selected book.
        for move_key in [Button::Previous, Button::Next] {
            let reopened = press(closed, Button::PagePrevious);
            let clear_row = press(reopened, move_key);
            assert_eq!(clear_row.library_menu, LibraryMenu::Sheet { row: 0 });
            let clearing = press(clear_row, Button::Confirm);
            assert_eq!(
                clearing.library_menu,
                LibraryMenu::Busy {
                    action: CLEAR,
                    index: 2,
                    request_id: 1,
                }
            );
            assert_eq!(
                library_action_command_for_transition(&clear_row, &clearing),
                Some(StorageCommand::ClearBookCache {
                    request_id: 1,
                    index: 2,
                    browse_epoch: EPOCH,
                })
            );
        }

        // Cancelling the sheet via Back or PagePrevious preserves selection and emits nothing.
        for dismiss in [Button::Back, Button::PagePrevious] {
            let dismissed = press(bezel_sheet, dismiss);
            assert_eq!(dismissed.library_menu, LibraryMenu::None);
            assert_eq!(dismissed.selection, 2);
            assert_eq!(
                library_action_command_for_transition(&bezel_sheet, &dismissed),
                None
            );
        }

        // TouchFirst preserves row-0 default when opened via TouchFirst actions.
        let mut touch_lib = in_library(2, 6);
        touch_lib.input_model = UiInputModel::TouchFirst;
        let touch_sheet = touch_lib.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::OpenLibraryActionsSheet,
            },
        );
        assert_eq!(touch_sheet.library_menu, LibraryMenu::Sheet { row: 0 });
        assert_eq!(touch_sheet.selection, 2);

        let touch_gutter = touch_lib.apply_input(
            CTX,
            InputEvent::Touch {
                frame_epoch: 0,
                action: touch::UiAction::ListRow {
                    view: AppView::Library,
                    row: 1,
                    toggle_expand: true,
                },
            },
        );
        assert_eq!(touch_gutter.library_menu, LibraryMenu::Sheet { row: 0 });
        assert_eq!(touch_gutter.selection, 1);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_return_origins_and_storage_command_contract() {
        let mut state = reading(2, 4, 33);
        state.input_model = UiInputModel::TouchFirst;
        state.stamp_page_layout();

        // Reading -> Library -> Back returns to Reading with NO row_open / close-out,
        // fenced to the active catalog epoch so storage refuses stale indices.
        let in_lib = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        assert_eq!(in_lib.view, AppView::Library);
        assert_eq!(in_lib.library_return_origin, ReturnOrigin::Reading);

        let returned = in_lib.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        assert_eq!(returned.view, AppView::Reading);
        assert_eq!(returned.book_id, state.book_id);
        assert_eq!(returned.page, 33);
        assert_eq!(returned.library_return_origin, ReturnOrigin::Home);
        match storage_command_for_transition(&in_lib, &returned, 7) {
            Some(StorageCommand::OpenBook {
                previous,
                catalog_epoch,
                resolve_place,
                ..
            }) => {
                assert!(previous.is_none());
                assert_eq!(catalog_epoch, Some(in_lib.catalog_epoch));
                assert!(!resolve_place);
            }
            other => panic!("expected fenced reopen, got {other:?}"),
        }

        // Choosing the same book row (RowIsBook) STILL dispatches fenced row_open with departing close-out.
        let mut picking = in_lib;
        picking.library_count = 4;
        picking.library_books = 4;
        picking.selection = 2;
        picking.catalog_epoch = 12;
        picking.active_book_epoch = Some(12);
        picking.library_browse = LibraryBrowse::Choosing {
            index: 2,
            request_id: 5,
            browse_epoch: EPOCH,
            rescanning: false,
        };
        let picked = picking.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 5,
                index: 2,
                catalog_epoch: 12,
            },
        );
        match storage_command_for_transition(&picking, &picked, 8) {
            Some(StorageCommand::OpenBook {
                previous: Some(_),
                catalog_epoch: Some(12),
                ..
            }) => {}
            other => panic!("expected fenced row open, got {other:?}"),
        }

        // Reading -> Settings -> change font size -> HomeTap returns to Reading needing resolve_place.
        let in_settings = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 0,
            },
        );
        assert_eq!(in_settings.settings_return_origin, ReturnOrigin::Reading);
        let resized = in_settings.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::FontSize,
                    value: SettingValue::FontSize(FontSize::Large),
                },
                frame_epoch: 0,
            },
        );
        let back_to_reading = resized.apply_input(CTX, InputEvent::home_tap(85));
        assert_eq!(back_to_reading.view, AppView::Reading);
        match storage_command_for_transition(&resized, &back_to_reading, 9) {
            Some(StorageCommand::OpenBook { resolve_place, .. }) => assert!(resolve_place),
            other => panic!("expected layout-resolved open, got {other:?}"),
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_injected_side_keys_turn_in_the_requested_direction() {
        for orientation in [
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
        ] {
            for front in [FrontButtons::PagesRight, FrontButtons::PagesLeft] {
                let mut state = reading(2, 0, 10);
                state.input_model = UiInputModel::TouchFirst;
                state.orientation = orientation;
                state.front_buttons = front;
                for (action, expected) in [(Button::PageNext, 11), (Button::PagePrevious, 9)] {
                    let key = physical_key_for(
                        AppView::Reading,
                        orientation,
                        FrontButtons::PagesRight,
                        action,
                    )
                    .unwrap();
                    let turned = state.apply_input(CTX, InputEvent::button(key));
                    assert_eq!(turned.page, expected);
                }
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_unchanged_returns_preserve_page_zero() {
        use crate::storage_loop::{OpenAction, OpenSequence};

        let mut state = reading(2, 0, 0);
        state.input_model = UiInputModel::TouchFirst;
        state.catalog_epoch = 7;
        state.active_book_epoch = Some(7);
        state.stamp_page_layout();

        for view in [AppView::Library, AppView::Settings] {
            let away = state.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::OpenView(view),
                    frame_epoch: 0,
                },
            );
            let returned = away.apply_input(CTX, InputEvent::home_tap(100));
            assert_eq!(returned.view, AppView::Reading);
            let command = storage_command_for_transition(&away, &returned, 9).unwrap();
            assert!(matches!(
                command,
                StorageCommand::OpenBook {
                    previous: None,
                    pointer: None,
                    catalog_epoch: Some(7),
                    resolve_place: false,
                    resume_at_start: false,
                    ..
                }
            ));
            assert!(!progress_owed(&away, &returned, Some(&command)));
            let mut sequence = OpenSequence::begin(&command, 9, 7).unwrap();
            assert!(matches!(sequence.next(), OpenAction::StageBook { .. }));
            sequence.staged();
            // Even if the card still has page 3 (page 0's write is pending),
            // an exact return must not consult that older saved position.
            assert!(matches!(
                sequence.next(),
                OpenAction::LoadSection {
                    chapter: 0,
                    page: 0,
                    ..
                }
            ));
            sequence.section_loaded();
            assert!(matches!(
                sequence.next(),
                OpenAction::Announce { position: None, .. }
            ));
        }

        // A cold Continue retains the old saved-position behavior.
        let mut home = state;
        home.view = AppView::Home;
        home.page_layout = None;
        let continued = home.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Reading),
                frame_epoch: 0,
            },
        );
        let command = storage_command_for_transition(&home, &continued, 10).unwrap();
        let mut sequence = OpenSequence::begin(&command, 10, 7).unwrap();
        sequence.staged();
        assert!(matches!(
            sequence.next(),
            OpenAction::LoadSavedPosition { .. }
        ));
        sequence.saved_position(Some((0, 3)));
        assert!(matches!(
            sequence.next(),
            OpenAction::LoadSection {
                chapter: 0,
                page: 3,
                ..
            }
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn switching_input_models_dismisses_only_incompatible_reading_overlays() {
        let mut state = reading(0, 3, 10).with_input_model(UiInputModel::TouchFirst);
        state.orientation = DisplayOrientation::PortraitButtonsLeft;
        state.reading_overlay = ReadingOverlay::TouchHub;
        let page = state.page;
        assert_eq!(
            state
                .with_input_model(UiInputModel::TouchFirst)
                .reading_overlay,
            ReadingOverlay::TouchHub
        );
        let mut type_sheet = state;
        type_sheet.reading_overlay = ReadingOverlay::TouchTypeSheet;
        assert_eq!(
            type_sheet
                .with_input_model(UiInputModel::TouchFirst)
                .reading_overlay,
            ReadingOverlay::TouchTypeSheet
        );
        assert_eq!(
            type_sheet
                .with_input_model(UiInputModel::BezelKeys)
                .reading_overlay,
            ReadingOverlay::None
        );
        let bezel = state.with_input_model(UiInputModel::BezelKeys);
        assert_eq!(bezel.reading_overlay, ReadingOverlay::None);
        assert_eq!(bezel.page, page);
        let sheet = bezel.apply_input(CTX, InputEvent::button(Button::Back));
        assert_eq!(sheet.view, AppView::Reading);
        assert_eq!(sheet.reading_overlay, ReadingOverlay::BezelSheet);
        let touch = sheet.with_input_model(UiInputModel::TouchFirst);
        assert_eq!(touch.reading_overlay, ReadingOverlay::None);
        assert_eq!(touch.page, page);
        assert_eq!(touch.view, AppView::Reading);
    }

    /// Light steps are relative to the app's value, so taps sent against one
    /// drawn frame each move a level, stop at the ends, and act only where
    /// the light rows are shown.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_light_steps_walk_the_levels_from_the_current_value() {
        let step = |state: ReaderState, warmth: bool, up: bool| {
            state.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::StepFrontlight { warmth, up },
                    frame_epoch: 0,
                },
            )
        };
        let mut state = ReaderState::boot().with_frontlight_available(true);
        state.input_model = UiInputModel::TouchFirst;
        state.view = AppView::Settings;
        state = state.set_frontlight(0, 0);

        // The same frame's "raise" target, tapped past the last level.
        for expected in [10, 25, 50, 75, 100, 100] {
            state = step(state, false, true);
            assert_eq!(state.frontlight_brightness, expected);
        }
        assert_eq!(state.frontlight_warmth, 0);

        for expected in [75, 50, 25, 10, 0, 0] {
            state = step(state, false, false);
            assert_eq!(state.frontlight_brightness, expected);
        }

        state = step(step(state, true, true), true, true);
        assert_eq!(state.frontlight_warmth, 50);
        state = step(state, true, false);
        assert_eq!(state.frontlight_warmth, 25);
        assert_eq!(state.frontlight_brightness, 0);

        // A value between levels, as an edge slide can leave, steps to the
        // nearest level in the direction asked.
        state = state.set_frontlight(40, 60);
        assert_eq!(step(state, false, true).frontlight_brightness, 50);
        assert_eq!(step(state, false, false).frontlight_brightness, 25);
        assert_eq!(step(state, true, true).frontlight_warmth, 75);
        assert_eq!(step(state, true, false).frontlight_warmth, 50);

        // No light, or a screen that does not show the rows: nothing moves.
        let mut dark = state;
        dark.frontlight_available = false;
        assert_eq!(step(dark, false, true), dark);
        let mut home = state;
        home.view = AppView::Home;
        assert_eq!(step(home, false, true), home);
    }

    /// The hub's minus and plus move one track step, finer than the Settings
    /// rows, and hold their repaint as a Settings step does.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn hub_light_steps_move_one_track_step_and_hold_their_repaint() {
        use touch::UiAction;
        let event = |action| InputEvent::Touch {
            action,
            frame_epoch: 0,
        };
        let step = |warmth, up| UiAction::StepFrontlight { warmth, up };
        let mut hub = ReaderState::boot()
            .with_frontlight_available(true)
            .set_frontlight(50, 50);
        hub.input_model = UiInputModel::TouchFirst;
        hub.view = AppView::Reading;
        hub.reading_overlay = ReadingOverlay::TouchHub;
        assert!(hub.touch_hub_light_eligible());
        assert!(hub.touch_step_repaint_surface());

        let brighter = touch_action(hub, step(false, true));
        assert_eq!(brighter.frontlight_brightness, 60);
        assert_eq!(brighter.frontlight_warmth, 50);
        assert!(touch_step_defers_repaint(
            event(step(false, true)),
            &hub,
            &brighter
        ));
        let cooler = touch_action(hub, step(true, false));
        assert_eq!(
            (cooler.frontlight_brightness, cooler.frontlight_warmth),
            (50, 40)
        );
        assert!(touch_step_defers_repaint(
            event(step(true, false)),
            &hub,
            &cooler
        ));

        // A saved value can sit between steps. Minus and plus move it to
        // the nearest track step.
        let odd = hub.set_frontlight(37, 98);
        assert_eq!(
            touch_action(odd, step(false, true)).frontlight_brightness,
            40
        );
        assert_eq!(
            touch_action(odd, step(false, false)).frontlight_brightness,
            30
        );
        assert_eq!(touch_action(odd, step(true, true)).frontlight_warmth, 100);
        assert_eq!(touch_action(odd, step(true, false)).frontlight_warmth, 90);

        // Each end refuses the step past it, and a refused step owes nothing.
        let ends = hub.set_frontlight(100, 0);
        assert_eq!(touch_action(ends, step(false, true)), ends);
        assert_eq!(touch_action(ends, step(true, false)), ends);
        assert!(!touch_step_defers_repaint(
            event(step(false, true)),
            &ends,
            &ends
        ));

        // Minus takes brightness to off, and plus brings it back.
        let low = hub.set_frontlight(LIGHT_BUTTON_STEP, 50);
        let off = touch_action(low, step(false, false));
        assert_eq!(off.frontlight_brightness, 0);
        assert_eq!(off.frontlight_saved_brightness, LIGHT_BUTTON_STEP);
        assert_eq!(touch_action(off, step(false, false)), off);
        assert_eq!(
            touch_action(off, step(false, true)).frontlight_brightness,
            LIGHT_BUTTON_STEP
        );

        // Without a light, or with the Type sheet up, nothing steps.
        let dark = hub.with_frontlight_available(false);
        assert!(!dark.touch_hub_light_eligible());
        assert_eq!(touch_action(dark, step(false, true)), dark);
        let mut sheet = hub;
        sheet.reading_overlay = ReadingOverlay::TouchTypeSheet;
        assert!(!sheet.touch_hub_light_eligible());
        assert_eq!(touch_action(sheet, step(false, true)), sheet);
        let mut bare = hub;
        bare.reading_overlay = ReadingOverlay::None;
        assert!(!bare.touch_step_repaint_surface());

        for (current, up, expected) in [
            (0, true, Some(10)),
            (0, false, None),
            (9, false, Some(0)),
            (10, false, Some(0)),
            (11, false, Some(10)),
            (96, true, Some(100)),
            (100, true, None),
            (100, false, Some(90)),
            (250, true, None),
        ] {
            assert_eq!(
                light_track_neighbor(current, up),
                expected,
                "{current} {up}"
            );
        }
    }

    #[cfg(feature = "touch-ui")]
    fn touch_action(state: ReaderState, action: touch::UiAction) -> ReaderState {
        state.apply_input(
            CTX,
            InputEvent::Touch {
                action,
                frame_epoch: 0,
            },
        )
    }

    /// Make one choice in the Type sheet, then close it.
    #[cfg(feature = "touch-ui")]
    fn choose_type(sheet: ReaderState, key: SettingKey, value: SettingValue) -> ReaderState {
        let chosen = touch_action(sheet, touch::UiAction::SetSetting { key, value });
        touch_action(chosen, touch::UiAction::DismissReadingOverlay)
    }

    #[cfg(feature = "touch-ui")]
    fn touch_settings_with_clock(clock: WallClock) -> ReaderState {
        let mut state = ReaderState::boot()
            .with_frontlight_available(true)
            .with_clock(clock);
        state.input_model = UiInputModel::TouchFirst;
        state.view = AppView::Settings;
        state
    }

    /// A reader with Auto warmth on from 19:00 to 22:00 up to 75%, who keeps
    /// the light at 50% and 0% warm by day.
    #[cfg(feature = "touch-ui")]
    fn auto_warmth_reader(hour: u16, minute: u16) -> ReaderState {
        touch_settings_with_clock(WallClock::at(hour * 60 + minute)).with_saved_light(SavedLight {
            brightness: 50,
            warmth: 0,
            auto_warmth: AutoWarmth::OFF.with_on(true),
        })
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn auto_warmth_moves_the_light_and_nothing_it_saves() {
        let day = auto_warmth_reader(18, 59);
        assert_eq!(day.frontlight_warmth, 0);
        for (hour, minute, warmth) in [
            (19, 0, 25),
            (20, 30, 50),
            (22, 0, 75),
            (3, 0, 75),
            (7, 0, 0),
        ] {
            let now = day.with_clock(WallClock::at(hour * 60 + minute));
            assert_eq!(now.frontlight_warmth, warmth, "{hour}:{minute:02}");
            assert_eq!(now.saved_light(), day.saved_light());
            assert_eq!(now.persisted(), day.persisted());
            // A wake at this time restores straight to the same warmth.
            let woken = auto_warmth_reader(hour, minute);
            assert_eq!(woken.frontlight_warmth, warmth);
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_warmth_set_by_hand_lasts_until_the_schedule_moves() {
        let evening = auto_warmth_reader(19, 10);
        assert_eq!(evening.frontlight_warmth, 25);
        let by_hand = evening.set_frontlight_warmth(90);
        let later = by_hand.with_clock(WallClock::at(20 * 60 + 29));
        assert_eq!(later.frontlight_warmth, 90);
        assert_eq!(later.saved_light(), evening.saved_light());
        let stepped = later.with_clock(WallClock::at(20 * 60 + 30));
        assert_eq!(stepped.frontlight_warmth, 50);
        // Brightness is not part of the schedule and does not hold it.
        let brighter = evening.set_frontlight(80, 25);
        assert_eq!(
            brighter
                .with_clock(WallClock::at(20 * 60 + 30))
                .frontlight_warmth,
            50
        );

        // By day a change by hand is the daytime warmth, and it is kept.
        let day = auto_warmth_reader(12, 0).set_frontlight_warmth(30);
        assert_eq!(day.saved_light().warmth, 30);
        let evening = day.with_clock(WallClock::at(19 * 60));
        assert_eq!(evening.frontlight_warmth, 50);
        let morning = evening.with_clock(WallClock::at(7 * 60));
        assert_eq!(morning.frontlight_warmth, 30);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn auto_warmth_waits_for_a_clock_with_a_time() {
        let evening = auto_warmth_reader(22, 0);
        let lost = evening.with_clock(WallClock::UNSET);
        assert_eq!(lost.frontlight_warmth, 0);
        // With no time to go by, a change by hand is the daytime warmth.
        let by_hand = lost.set_frontlight_warmth(25);
        assert_eq!(by_hand.saved_light().warmth, 25);
        let set = by_hand.with_clock(WallClock::at(22 * 60));
        assert_eq!(set.frontlight_warmth, 75);

        // Setting the clock from Settings moves the light in the same input.
        let mut state = touch_action(lost, touch::UiAction::OpenClock);
        state.clock_draft = Some(20 * 60 + 30);
        let set = touch_action(state, touch::UiAction::SetClock);
        assert_eq!(set.frontlight_warmth, 50);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn the_auto_warmth_screen_changes_the_schedule_at_once() {
        use touch::UiAction;
        let list = touch_settings_with_clock(WallClock::at(22 * 60)).set_frontlight(50, 10);
        let step = |field, up| UiAction::StepAutoWarmth { field, up };
        // The list itself does not take the screen's actions.
        assert_eq!(touch_action(list, UiAction::SetAutoWarmth(true)), list);

        let open = touch_action(list, UiAction::OpenAutoWarmth);
        assert!(open.auto_warmth_open);
        assert_eq!(
            touch_action(open, UiAction::OpenClock),
            open,
            "a tap meant for the list does nothing behind the screen"
        );
        let on = touch_action(open, UiAction::SetAutoWarmth(true));
        assert_eq!(on.frontlight_warmth, 75);
        assert_eq!(on.saved_light().warmth, 10);

        let warmer = touch_action(on, step(AutoWarmthField::Warmest, true));
        assert_eq!(warmer.frontlight_warmth, 100);
        let event = |action| InputEvent::Touch {
            action,
            frame_epoch: 0,
        };
        assert!(touch_step_defers_repaint(
            event(step(AutoWarmthField::Warmest, true)),
            &on,
            &warmer
        ));
        // At the end of its range the step changes nothing.
        assert_eq!(
            touch_action(warmer, step(AutoWarmthField::Warmest, true)),
            warmer
        );

        // A change to the schedule goes over a warmth set by hand.
        let held = warmer.set_frontlight_warmth(40);
        let off = touch_action(held, UiAction::SetAutoWarmth(false));
        assert_eq!(off.frontlight_warmth, 10);
        assert_eq!(off.saved_light().auto_warmth.warmest(), 100);

        let back = touch_action(off, UiAction::Back);
        assert!(!back.auto_warmth_open);
        assert_eq!(back.view, AppView::Settings);
        let home = touch_action(open, UiAction::Home);
        assert!(!home.auto_warmth_open);

        // No light or no clock leaves no way in.
        let absent = touch_settings_with_clock(WallClock::ABSENT);
        assert!(!touch_action(absent, UiAction::OpenAutoWarmth).auto_warmth_open);
        let unlit = list.with_frontlight_available(false);
        assert!(!touch_action(unlit, UiAction::OpenAutoWarmth).auto_warmth_open);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_change_made_before_the_saved_light_loads_goes_on_top_of_it() {
        let saved = SavedLight {
            brightness: 75,
            warmth: 10,
            auto_warmth: AutoWarmth::OFF.with_on(true),
        };
        let evening = touch_settings_with_clock(WallClock::at(22 * 60));
        let brighter = evening
            .set_frontlight_brightness(30)
            .with_late_saved_light(saved, true);
        assert_eq!(brighter.frontlight_warmth, 75);
        assert_eq!(
            brighter.saved_light(),
            SavedLight {
                brightness: 30,
                ..saved
            }
        );
        let warmer = evening
            .set_frontlight_warmth(40)
            .with_late_saved_light(saved, false);
        assert_eq!(warmer.frontlight_warmth, 40);
        assert_eq!(warmer.saved_light(), saved);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn only_a_screen_with_the_warmth_on_it_owes_a_scheduled_step_a_repaint() {
        let list = auto_warmth_reader(22, 0);
        let row = touch_settings_row_for_key(SettingKey::FrontlightWarmth, true).unwrap();
        let total = touch_settings_row_count(true, list.clock);
        let rows = touch_settings_visible_rows(is_portrait(list.orientation), total);
        assert_eq!(list.touch_screen_shows_warmth(), row < rows);
        let mut scrolled = list;
        scrolled.touch_viewport_start = row as u16;
        assert!(scrolled.touch_screen_shows_warmth());
        let clock = touch_action(scrolled, touch::UiAction::OpenClock);
        assert!(!clock.touch_screen_shows_warmth());
        let auto = touch_action(scrolled, touch::UiAction::OpenAutoWarmth);
        assert!(!auto.touch_screen_shows_warmth());
        let mut home = list;
        home.view = AppView::Home;
        assert!(!home.touch_screen_shows_warmth());
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_frame_carries_every_settings_screen_in_two_bytes() {
        for byte in 0..=u8::MAX {
            let auto = AutoWarmth::from_u8(byte);
            for screen in [SettingsScreen::List(auto), SettingsScreen::AutoWarmth(auto)] {
                assert_eq!(PackedSettingsScreen::new(screen).screen(), screen);
            }
        }
        for minute in 0..MINUTES_PER_DAY {
            let screen = SettingsScreen::SetClock(minute);
            assert_eq!(PackedSettingsScreen::new(screen).screen(), screen);
        }
        assert_eq!(core::mem::size_of::<PackedSettingsScreen>(), 2);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn clock_digit_groups_wrap_on_their_own() {
        use ClockField::{Hour, Meridiem, MinuteOnes, MinuteTens};
        let at = |hour: u16, minute: u16| hour * 60 + minute;
        let step =
            |from, field, up| step_clock_minutes(from, field, up, ClockFormat::TwentyFourHour);
        assert_eq!(step(at(9, 41), Hour, true), at(10, 41));
        assert_eq!(step(at(23, 41), Hour, true), at(0, 41));
        assert_eq!(step(at(0, 41), Hour, false), at(23, 41));
        assert_eq!(step(at(9, 41), MinuteTens, true), at(9, 51));
        assert_eq!(step(at(9, 51), MinuteTens, true), at(9, 1));
        assert_eq!(step(at(9, 1), MinuteTens, false), at(9, 51));
        assert_eq!(step(at(9, 49), MinuteOnes, true), at(9, 40));
        assert_eq!(step(at(9, 40), MinuteOnes, false), at(9, 49));
        // The last minute of the day stays inside the day whichever way.
        assert_eq!(step(at(23, 59), MinuteOnes, true), at(23, 50));
        assert_eq!(step(at(23, 59), MinuteTens, true), at(23, 9));

        // On a 12-hour clock the hour turns through its own half of the day:
        // 11 AM goes up to 12 AM and 12 PM goes down to 11 PM.
        let step12 = |from, field, up| step_clock_minutes(from, field, up, ClockFormat::TwelveHour);
        assert_eq!(step12(at(9, 41), Hour, true), at(10, 41));
        assert_eq!(step12(at(11, 41), Hour, true), at(0, 41));
        assert_eq!(step12(at(0, 41), Hour, false), at(11, 41));
        assert_eq!(step12(at(23, 41), Hour, true), at(12, 41));
        assert_eq!(step12(at(12, 41), Hour, false), at(23, 41));
        // AM or PM is its own group. A step in either direction switches
        // to the other half of the day.
        for up in [true, false] {
            assert_eq!(step12(at(9, 41), Meridiem, up), at(21, 41));
            assert_eq!(step12(at(21, 41), Meridiem, up), at(9, 41));
            assert_eq!(step12(at(0, 5), Meridiem, up), at(12, 5));
        }
        // The minutes step the same way on either clock.
        assert_eq!(step12(at(23, 59), MinuteOnes, true), at(23, 50));
        assert_eq!(step12(at(23, 59), MinuteTens, true), at(23, 9));
        assert_eq!(WallClock::at(MINUTES_PER_DAY + 5).minute_of_day(), Some(5));
        assert!(WallClock::UNSET.available());
        assert_eq!(WallClock::UNSET.minute_of_day(), None);
        assert!(!WallClock::ABSENT.available());
    }

    /// The 12-hour or 24-hour choice is made on the Set clock screen, holds
    /// at once, and is a saved setting. It does not touch the time.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn clock_format_is_chosen_on_the_set_clock_screen_and_saved_as_a_setting() {
        use touch::UiAction;
        let list = touch_settings_with_clock(WallClock::at(9 * 60 + 41));
        assert_eq!(list.clock_format, ClockFormat::TwentyFourHour);
        assert_eq!(list.persisted().clock_format, 0);
        // The list offers no format control, so one from a stale frame does
        // nothing there.
        let twelve = UiAction::SetClockFormat(ClockFormat::TwelveHour);
        assert_eq!(touch_action(list, twelve), list);

        let open = touch_action(list, UiAction::OpenClock);
        let chosen = touch_action(open, twelve);
        assert_eq!(chosen.clock_format, ClockFormat::TwelveHour);
        assert_eq!(chosen.clock_draft, open.clock_draft);
        assert_eq!(chosen.clock, open.clock);
        assert_eq!(
            chosen.render_request(RenderKind::Page).clock_format,
            ClockFormat::TwelveHour
        );
        // Choosing a format writes nothing to the board's clock.
        let tap = |action| InputEvent::Touch {
            action,
            frame_epoch: 0,
        };
        assert_eq!(touch_clock_set(tap(twelve), &open, &chosen), None);

        // It is saved like any setting, whichever record carries it.
        assert_eq!(chosen.persisted().clock_format, 1);
        assert!(progress_owed(&open, &chosen, None));
        assert_eq!(
            PointerSettings::from_persisted(chosen.persisted()).clock_format,
            1
        );
        assert_eq!(departing_record(&open, &chosen).clock_format, 1);
        // Choosing the current format again does not trigger a save.
        assert!(!progress_owed(&chosen, &touch_action(chosen, twelve), None));

        // AM and PM are a group of their own on the 12-hour clock, and the
        // hour turns inside its half of the day.
        let meridiem = UiAction::StepClock {
            field: ClockField::Meridiem,
            up: true,
        };
        let evening = touch_action(chosen, meridiem);
        assert_eq!(evening.clock_draft, Some(21 * 60 + 41));
        let hour_up = UiAction::StepClock {
            field: ClockField::Hour,
            up: true,
        };
        let mut late = evening;
        for _ in 0..3 {
            late = touch_action(late, hour_up);
        }
        assert_eq!(late.clock_draft, Some(12 * 60 + 41));
        // The 24-hour screen has no AM or PM to step.
        assert_eq!(touch_action(open, meridiem), open);

        // Leaving the screen, or setting the time, keeps the format.
        assert_eq!(
            touch_action(evening, UiAction::Back).clock_format,
            ClockFormat::TwelveHour
        );
        let set = touch_action(evening, UiAction::SetClock);
        assert_eq!(set.clock_format, ClockFormat::TwelveHour);
        assert_eq!(set.clock, WallClock::at(21 * 60 + 41));
        // Reopen the screen and switch back to the 24-hour clock.
        let reopened = touch_action(set, UiAction::OpenClock);
        let back_to_24 = touch_action(
            reopened,
            UiAction::SetClockFormat(ClockFormat::TwentyFourHour),
        );
        assert_eq!(back_to_24.clock_format, ClockFormat::TwentyFourHour);
        assert_eq!(back_to_24.clock_draft, Some(21 * 60 + 41));

        // A restore brings the saved format back. A value this firmware does
        // not know leaves the format as it was.
        let saved = |clock_format| LibraryEvent::SettingsRestored {
            reading_orientation: 0,
            refresh_policy: 0,
            font_size: FontSize::Medium as u8,
            line_spacing: LineSpacing::Normal as u8,
            font_weight: 0,
            font_family: 0,
            front_buttons: 0,
            alignment: 0,
            image_mode: 0,
            margins: 0,
            clock_format,
        };
        let restored = ReaderState::boot().apply_library_event(CTX, saved(1));
        assert_eq!(restored.clock_format, ClockFormat::TwelveHour);
        assert_eq!(
            restored.apply_library_event(CTX, saved(2)).clock_format,
            ClockFormat::TwelveHour
        );
        assert_eq!(
            restored.apply_library_event(CTX, saved(0)).clock_format,
            ClockFormat::TwentyFourHour
        );
    }

    /// The Set clock screen composes a time apart from the running clock and
    /// writes it only on Set. Every other way out leaves the clock alone.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn set_clock_screen_composes_a_draft_and_sets_it_only_on_set() {
        use touch::UiAction;
        let running = WallClock::at(9 * 60 + 41);
        let list = touch_settings_with_clock(running);

        let open = touch_action(list, UiAction::OpenClock);
        assert_eq!(open.clock_draft, Some(9 * 60 + 41));
        assert_eq!(open.view, AppView::Settings);

        // A minute passing does not move the draft under the reader's taps.
        let later = open.with_clock(WallClock::at(9 * 60 + 42));
        let stepped = touch_action(
            touch_action(
                later,
                UiAction::StepClock {
                    field: ClockField::Hour,
                    up: true,
                },
            ),
            UiAction::StepClock {
                field: ClockField::MinuteOnes,
                up: false,
            },
        );
        assert_eq!(stepped.clock_draft, Some(10 * 60 + 40));
        assert_eq!(stepped.clock, WallClock::at(9 * 60 + 42));

        let set = touch_action(stepped, UiAction::SetClock);
        assert_eq!(set.clock, WallClock::at(10 * 60 + 40));
        assert_eq!(set.clock_draft, None);
        assert_eq!(set.view, AppView::Settings);

        // Only that Set tells the firmware to write the board's clock.
        let tap = |action| InputEvent::Touch {
            action,
            frame_epoch: 0,
        };
        assert_eq!(
            touch_clock_set(tap(UiAction::SetClock), &stepped, &set),
            Some(10 * 60 + 40)
        );
        assert_eq!(touch_clock_set(tap(UiAction::SetClock), &set, &set), None);
        assert_eq!(touch_clock_set(tap(UiAction::Back), &stepped, &set), None);
        let step = UiAction::StepClock {
            field: ClockField::Hour,
            up: true,
        };
        assert_eq!(touch_clock_set(tap(step), &later, &stepped), None);
        assert_eq!(
            touch_clock_set(InputEvent::home_tap(80), &stepped, &set),
            None
        );

        // The footer's way back, the Home key and the Home action all drop
        // the draft.
        let back = touch_action(stepped, UiAction::Back);
        assert_eq!(back.clock_draft, None);
        assert_eq!(back.view, AppView::Settings);
        assert_eq!(back.clock, stepped.clock);
        let home_key = stepped.apply_input(CTX, InputEvent::home_tap(80));
        assert_eq!(home_key.clock_draft, None);
        assert_eq!(home_key.clock, stepped.clock);
        let home = touch_action(stepped, UiAction::Home);
        assert_eq!((home.view, home.clock_draft), (AppView::Home, None));
        // Coming back to Settings shows the list.
        let again = touch_action(home, UiAction::OpenView(AppView::Settings));
        assert_eq!((again.view, again.clock_draft), (AppView::Settings, None));

        // While the screen is up, nothing behind it acts.
        for behind in [
            UiAction::ListPageNext,
            UiAction::OpenClock,
            UiAction::StepFrontlight {
                warmth: false,
                up: true,
            },
            UiAction::SetSetting {
                key: SettingKey::FontWeight,
                value: SettingValue::FontWeight(FontWeight::Heavy),
            },
            UiAction::OpenView(AppView::Library),
        ] {
            assert_eq!(touch_action(stepped, behind), stepped, "{behind:?}");
        }

        // A clock with no time starts the draft at noon, and Set gives it one.
        let unset = touch_action(
            touch_settings_with_clock(WallClock::UNSET),
            UiAction::OpenClock,
        );
        assert_eq!(unset.clock_draft, Some(CLOCK_DRAFT_START));
        assert_eq!(
            touch_action(unset, UiAction::SetClock).clock,
            WallClock::at(CLOCK_DRAFT_START)
        );

        // Nothing opens or sets the clock on a board without one, or from
        // another screen.
        let absent = touch_settings_with_clock(WallClock::ABSENT);
        assert_eq!(touch_action(absent, UiAction::OpenClock), absent);
        assert_eq!(touch_action(list, UiAction::SetClock), list);
        assert_eq!(
            touch_action(
                list,
                UiAction::StepClock {
                    field: ClockField::Hour,
                    up: true
                }
            ),
            list
        );
        let mut library = list;
        library.view = AppView::Library;
        assert_eq!(touch_action(library, UiAction::OpenClock).clock_draft, None);
    }

    /// The Clock row is one more row than the roomy list holds, so the list
    /// seats it by closing up: still one portrait page and two landscape.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn clock_row_joins_the_settings_list_without_adding_a_page() {
        let clock = WallClock::UNSET;
        assert_eq!(touch_settings_row_count(true, WallClock::ABSENT), 10);
        assert_eq!(touch_settings_row_count(true, clock), 11);
        assert_eq!(touch_settings_row_count(false, clock), 9);
        for (portrait, pages) in [(true, 1), (false, 2)] {
            let total = touch_settings_row_count(true, clock);
            let rows = touch_settings_visible_rows(portrait, total);
            assert_eq!(viewport_page_info(0, total, rows).1, pages);
        }
        // The Type sheet's jump still lands on the page that holds Refresh.
        assert_eq!(
            touch_settings_page_start_for_key(SettingKey::RefreshPolicy, true, clock, false),
            0
        );
        assert_eq!(
            touch_settings_page_start_for_key(SettingKey::Orientation, true, clock, false),
            6
        );

        let mut state = touch_settings_with_clock(clock);
        state.orientation = DisplayOrientation::LandscapeButtonsTop;
        let second = touch_action(state, touch::UiAction::ListPageNext);
        assert_eq!(second.touch_viewport_start, 6);
        assert_eq!(
            touch_action(second, touch::UiAction::ListPageNext).touch_viewport_start,
            6
        );
    }

    /// A digit step on the Set clock screen holds its repaint like a light
    /// step does. Opening, setting and leaving repaint at once.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn clock_digit_steps_hold_their_repaint() {
        use touch::UiAction;
        let event = |action| InputEvent::Touch {
            action,
            frame_epoch: 0,
        };
        let step = UiAction::StepClock {
            field: ClockField::MinuteTens,
            up: true,
        };
        let list = touch_settings_with_clock(WallClock::at(600));
        let open = touch_action(list, UiAction::OpenClock);
        assert!(!touch_step_defers_repaint(
            event(UiAction::OpenClock),
            &list,
            &open
        ));
        let stepped = touch_action(open, step);
        assert!(touch_step_defers_repaint(event(step), &open, &stepped));
        // A step the reducer refused changes nothing and owes nothing.
        assert!(!touch_step_defers_repaint(event(step), &list, &list));
        let set = touch_action(stepped, UiAction::SetClock);
        assert!(!touch_step_defers_repaint(
            event(UiAction::SetClock),
            &stepped,
            &set
        ));
        let back = touch_action(stepped, UiAction::Back);
        assert!(!touch_step_defers_repaint(
            event(UiAction::Back),
            &stepped,
            &back
        ));
        // The frame carries the clock and the draft to the renderer.
        let request = stepped.render_request(RenderKind::Page);
        assert_eq!(request.clock, WallClock::at(600));
        assert_eq!(
            request.settings_screen.screen(),
            SettingsScreen::SetClock(610)
        );
        assert_eq!(
            back.render_request(RenderKind::Page)
                .settings_screen
                .screen(),
            SettingsScreen::LIST
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_overlays_settings_wireless_shortcuts_and_sizes() {
        assert!(core::mem::size_of::<touch::UiAction>() <= 4);
        assert!(core::mem::size_of::<InputEvent>() <= 8);

        let mut state = reading(0, 1, 10).with_frontlight_available(true);
        state.input_model = UiInputModel::TouchFirst;
        state.orientation = DisplayOrientation::LandscapeButtonsTop;

        // TouchFirst rejects BezelSheet; TouchHub opens cleanly and TouchTypeSheet opens from TouchHub.
        let bezel_rejected = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::BezelSheet),
                frame_epoch: 0,
            },
        );
        assert_eq!(bezel_rejected.reading_overlay, ReadingOverlay::None);
        // TouchTypeSheet cannot open directly from bare Reading without TouchHub.
        assert_eq!(
            state
                .apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
                        frame_epoch: 0,
                    },
                )
                .reading_overlay,
            ReadingOverlay::None
        );
        let hub = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                frame_epoch: 0,
            },
        );
        assert_eq!(hub.reading_overlay, ReadingOverlay::TouchHub);
        let sheet = hub.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
                frame_epoch: 0,
            },
        );
        assert_eq!(sheet.reading_overlay, ReadingOverlay::TouchTypeSheet);

        // Overlay dismissal precedence for TouchTypeSheet:
        // Back / HomeTap / DismissReadingOverlay all dismiss straight to bare Reading (None).
        for dismiss in [
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
            InputEvent::Touch {
                action: touch::UiAction::DismissReadingOverlay,
                frame_epoch: 0,
            },
            InputEvent::home_tap(90),
        ] {
            let dismissed = sheet.apply_input(CTX, dismiss);
            assert_eq!(dismissed.view, AppView::Reading);
            assert_eq!(dismissed.reading_overlay, ReadingOverlay::None);
        }
        let bare = sheet.apply_input(CTX, InputEvent::home_tap(90));
        assert_eq!(
            bare.apply_input(CTX, InputEvent::home_tap(90)).view,
            AppView::Home
        );

        // In TouchTypeSheet, unavailable Custom font is rejected, while frontlight updates are outside the sheet contract.
        let custom_rejected = sheet.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::FontFamily,
                    value: SettingValue::FontFamily(FontFamily::Custom),
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(custom_rejected.font_family, FontFamily::Literata);

        // The Typeface control names a pack by its place in the card's
        // list, and a place the list does not have is refused.
        let two_packs = sheet.apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 2,
                kept: 0,
                list: 0,
            },
        );
        let set_pack = |pack| {
            let next = choose_type(
                two_packs,
                SettingKey::FontFamily,
                SettingValue::FontPack(pack),
            );
            (next.font_family, next.font_pack)
        };
        assert_eq!(set_pack(1), (FontFamily::Custom, 1));
        assert_eq!(set_pack(2), (FontFamily::Literata, 0));

        // LandscapeButtonsTop rotates PagePrevious -> PageNext.
        let turned = bare.apply_input(CTX, InputEvent::button(Button::PagePrevious));
        assert_eq!(turned.page, 11);
        // The hub dismisses and turns. The Type sheet closes and stays put.
        let hub_next = hub.apply_input(CTX, InputEvent::button(Button::PagePrevious));
        assert_eq!(hub_next.page, 11);
        assert_eq!(hub_next.reading_overlay, ReadingOverlay::None);
        let hub_prev = hub.apply_input(CTX, InputEvent::button(Button::PageNext));
        assert_eq!(hub_prev.page, 9);
        assert_eq!(hub_prev.reading_overlay, ReadingOverlay::None);
        for button in [Button::PagePrevious, Button::PageNext] {
            let closed = sheet.apply_input(CTX, InputEvent::button(button));
            assert_eq!(closed.page, 10);
            assert_eq!(closed.reading_overlay, ReadingOverlay::None);
        }
        // Legacy bezel buttons are ignored in TouchFirst Sample path.
        assert_eq!(
            bare.apply_input(CTX, InputEvent::button(Button::Confirm))
                .view,
            AppView::Reading
        );

        // Wireless StartPortal + ForgetWifi + Home.
        let wireless = with_saved_network(state).apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Wireless),
                frame_epoch: 0,
            },
        );
        assert_eq!(wireless.sync_status, SyncStatus::Idle);
        let confirm_forget = wireless.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ForgetWifi,
                frame_epoch: 0,
            },
        );
        assert_eq!(confirm_forget.sync_status, SyncStatus::ForgetPending);
        let forgot = confirm_forget.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ForgetWifi,
                frame_epoch: 0,
            },
        );
        assert_eq!(forgot.sync_status, SyncStatus::NotConfigured);
        assert!(!forgot.wifi_network_saved());
        let started = forgot.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::StartPortal,
                frame_epoch: 0,
            },
        );
        assert_eq!(started.sync_status, SyncStatus::Starting);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_settings_omit_front_buttons_and_page_without_wrapping() {
        for available in [false, true] {
            let mut state = ReaderState::boot().with_frontlight_available(available);
            state.input_model = UiInputModel::TouchFirst;
            state.view = AppView::Settings;
            let tap = |state: ReaderState, action| {
                state.apply_input(
                    CTX,
                    InputEvent::Touch {
                        action,
                        frame_epoch: 0,
                    },
                )
            };
            assert_eq!(
                settings_item_count_for_model(available, true),
                if available { 10 } else { 8 }
            );
            // Portrait fits all 8/10 controls on page 1 without wrapping.
            assert_eq!(tap(state, touch::UiAction::ListPageNext), state);
            assert_eq!(
                tap(
                    state,
                    touch::UiAction::ActivateSetting(SettingKey::FrontButtons)
                ),
                state
            );

            // Landscape shows 5 settings/page so page 2 starts at index 5.
            state.orientation = DisplayOrientation::LandscapeButtonsBottom;
            let paged = tap(state, touch::UiAction::ListPageNext);
            assert_eq!(paged.touch_viewport_start, 5);
            assert_eq!(tap(paged, touch::UiAction::ListPageNext), paged);
            let unchanged = tap(
                paged,
                touch::UiAction::ActivateSetting(SettingKey::FrontButtons),
            );
            assert_eq!(unchanged, paged);
            let unchanged = tap(
                paged,
                touch::UiAction::SetSetting {
                    key: SettingKey::FrontButtons,
                    value: SettingValue::FrontButtons(FrontButtons::PagesLeft),
                },
            );
            assert_eq!(unchanged, paged);
            let images = tap(
                paged,
                touch::UiAction::ListRow {
                    view: AppView::Settings,
                    row: 2,
                    toggle_expand: false,
                },
            );
            assert_ne!(images.image_mode, paged.image_mode);
            assert_eq!(images.front_buttons, paged.front_buttons);
            assert_eq!(images.touch_viewport_start, 5);
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_open_rollback_restores_viewport_origin_and_type_sheet() {
        let mut reading_state = reading(2, 3, 44);
        reading_state.input_model = UiInputModel::TouchFirst;
        reading_state.stamp_page_layout();

        // Reading -> Library -> page 2 -> Back -> failed open restores viewport & ReturnOrigin::Reading.
        let in_lib = reading_state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        let mut paged = in_lib;
        paged.library_count = 20;
        paged.library_books = 20;
        let paged = paged.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        assert_eq!(paged.touch_viewport_start, 11);
        assert_eq!(paged.library_return_origin, ReturnOrigin::Reading);

        let rollback = paged.open_rollback();
        let returning = paged.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        assert_eq!(returning.view, AppView::Reading);
        assert_eq!(returning.touch_viewport_start, 0);
        assert_eq!(returning.library_return_origin, ReturnOrigin::Home);

        let restored = returning.restore_after_failed_open(rollback);
        assert_eq!(restored.view, AppView::Library);
        assert_eq!(restored.touch_viewport_start, 11);
        assert_eq!(restored.library_return_origin, ReturnOrigin::Reading);

        // Retrying Back after rollback still returns to Reading.
        let retried = restored.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        assert_eq!(retried.view, AppView::Reading);

        // Reading (Landscape) -> Settings -> page 2 -> refused reopen restores SettingsReturnOrigin::Reading.
        let mut landscape_reading = reading_state;
        landscape_reading.orientation = DisplayOrientation::LandscapeButtonsBottom;
        let in_settings = landscape_reading.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 0,
            },
        );
        let mut settings_page2 = in_settings.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 0,
            },
        );
        settings_page2.font_size = FontSize::Large;
        let settings_rb = settings_page2.open_rollback();
        let leaving_settings = settings_page2.apply_input(CTX, InputEvent::home_tap(80));
        let restored_settings = leaving_settings.restore_after_failed_open(settings_rb);
        assert_eq!(restored_settings.view, AppView::Settings);
        assert_eq!(restored_settings.touch_viewport_start, 5);
        assert_eq!(
            restored_settings.settings_return_origin,
            ReturnOrigin::Reading
        );
        assert_eq!(restored_settings.font_size, FontSize::Large);
    }

    /// A card book open in the Type sheet, with two font packs on the card.
    #[cfg(feature = "touch-ui")]
    fn type_sheet_over_card_book() -> ReaderState {
        let mut state = reading(0, 3, 120);
        state.input_model = UiInputModel::TouchFirst;
        state.reading_overlay = ReadingOverlay::TouchTypeSheet;
        state.custom_font_available = true;
        state.font_pack_count = 2;
        state.stamp_page_layout();
        state
    }

    #[cfg(feature = "touch-ui")]
    fn step_typeface(state: ReaderState, value: SettingValue) -> ReaderState {
        touch_action(
            state,
            touch::UiAction::SetSetting {
                key: SettingKey::FontFamily,
                value,
            },
        )
    }

    /// Passing a typeface on the way to another one costs nothing. The book
    /// is laid out once, for the choice the sheet closes with.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn type_choices_wait_for_the_sheet_to_close() {
        let sheet = type_sheet_over_card_book();
        let mut state = sheet;
        for value in [
            SettingValue::FontFamily(FontFamily::Merriweather),
            SettingValue::FontPack(0),
            SettingValue::FontPack(1),
        ] {
            let next = step_typeface(state, value);
            assert_eq!(storage_command_for_transition(&state, &next, 17), None);
            assert!(!progress_owed(&state, &next, None));
            assert_eq!(next.type_settings(), sheet.type_settings());
            assert_eq!(next.reading_overlay, ReadingOverlay::TouchTypeSheet);
            assert!(touch_first_input_owes_render(&state, &next, false, true));
            assert!(next
                .render_request(RenderKind::Page)
                .touch_reading_hub
                .type_sample());
            state = next;
        }
        let shown = state.render_request(RenderKind::Page);
        assert_eq!(
            (shown.font_family, shown.font_pack),
            (FontFamily::Custom, 1)
        );

        let closed = touch_action(state, touch::UiAction::DismissReadingOverlay);
        assert_eq!(
            (closed.font_family, closed.font_pack),
            (FontFamily::Custom, 1)
        );
        assert!(!closed
            .render_request(RenderKind::Page)
            .touch_reading_hub
            .type_sample());
        let command = storage_command_for_transition(&state, &closed, 18);
        match command {
            Some(StorageCommand::OpenBook {
                previous: Some(departing),
                type_settings,
                resolve_place: true,
                ..
            }) => {
                assert_eq!(departing, sheet.persisted());
                assert_eq!(type_settings, closed.type_settings());
            }
            other => panic!("expected one resolve_place OpenBook, got {other:?}"),
        }
        let hold = open_hold(&command.unwrap(), &state);
        assert_eq!(hold.kind, Some(OpenHoldKind::TypeRelayout));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn type_choices_that_end_where_they_began_cost_nothing() {
        let sheet = type_sheet_over_card_book();
        let away = step_typeface(sheet, SettingValue::FontPack(1));
        let back = step_typeface(away, SettingValue::FontFamily(FontFamily::Literata));
        assert_eq!(back.type_draft, None);
        assert!(!back
            .render_request(RenderKind::Page)
            .touch_reading_hub
            .type_sample());
        let closed = touch_action(back, touch::UiAction::DismissReadingOverlay);
        assert_eq!(closed.type_settings(), sheet.type_settings());
        assert_eq!(storage_command_for_transition(&back, &closed, 17), None);
        assert!(!progress_owed(&back, &closed, None));
    }

    /// Every way out of the sheet keeps the choice.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn leaving_the_type_sheet_any_way_applies_the_choice() {
        let chosen = step_typeface(type_sheet_over_card_book(), SettingValue::FontPack(1));
        let touch = |action| InputEvent::Touch {
            action,
            frame_epoch: 0,
        };
        for event in [
            touch(touch::UiAction::DismissReadingOverlay),
            touch(touch::UiAction::Back),
            touch(touch::UiAction::Home),
            InputEvent::HomeTap {
                battery_percent: 80,
            },
            InputEvent::button(Button::Back),
            InputEvent::button(Button::PageNext),
            InputEvent::button(Button::PagePrevious),
        ] {
            let left = chosen.apply_input(CTX, event);
            assert_eq!(left.view, AppView::Reading, "{event:?}");
            assert_eq!(left.page, chosen.page, "{event:?}");
            assert_eq!(left.reading_overlay, ReadingOverlay::None, "{event:?}");
            assert_eq!(left.type_draft, None, "{event:?}");
            assert!(
                matches!(
                    storage_command_for_transition(&chosen, &left, 17),
                    Some(StorageCommand::OpenBook { type_settings, .. })
                        if (type_settings.family, type_settings.pack) == (FontFamily::Custom, 1)
                ),
                "{event:?}"
            );
        }

        // Settings shows the choice, and the book is laid out on the way back.
        let settings = touch_action(chosen, touch::UiAction::OpenView(AppView::Settings));
        assert_eq!(settings.view, AppView::Settings);
        assert_eq!(
            (settings.font_family, settings.font_pack),
            (FontFamily::Custom, 1)
        );
        assert_eq!(storage_command_for_transition(&chosen, &settings, 17), None);
        let back = touch_action(settings, touch::UiAction::Back);
        assert_eq!(back.view, AppView::Reading);
        let command = storage_command_for_transition(&settings, &back, 18);
        assert!(matches!(
            command,
            Some(StorageCommand::OpenBook { type_settings, .. })
                if type_settings == settings.type_settings()
        ));

        // A refused open goes back to Settings with the choice still set, not
        // to the page, and leaving Settings asks for the new type again.
        let rollback = open_hold(&command.unwrap(), &settings).rollback.unwrap();
        let refused = back.restore_after_failed_open(rollback);
        assert_eq!(refused.view, AppView::Settings);
        assert_eq!(refused.type_settings(), settings.type_settings());
        assert_eq!(refused.page_layout, chosen.page_layout);
        let again = touch_action(refused, touch::UiAction::Back);
        assert!(matches!(
            storage_command_for_transition(&refused, &again, 19),
            Some(StorageCommand::OpenBook { type_settings, .. })
                if type_settings == settings.type_settings()
        ));
    }

    /// Only an emulator changes models with a book open. The sheet goes, and
    /// no storage request would follow a choice it left behind.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn leaving_the_touch_model_drops_the_type_choice() {
        let sheet = type_sheet_over_card_book();
        let chosen = step_typeface(sheet, SettingValue::FontPack(1));
        assert_eq!(chosen.with_input_model(UiInputModel::TouchFirst), chosen);

        let bezel = chosen.with_input_model(UiInputModel::BezelKeys);
        assert_eq!(bezel.reading_overlay, ReadingOverlay::None);
        assert_eq!(bezel.type_draft, None);
        let shown = bezel.render_request(RenderKind::Page);
        assert_eq!(shown.type_settings(), sheet.type_settings());
        assert!(!shown.touch_reading_hub.type_sample());
    }

    /// A rescan that takes the chosen pack away leaves the page's own type.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_rescan_drops_a_choice_whose_pack_is_gone() {
        let sheet = type_sheet_over_card_book();
        let chosen = step_typeface(sheet, SettingValue::FontPack(1));
        let rescan = |count, kept| {
            chosen.apply_library_event(
                CTX,
                LibraryEvent::CustomFont {
                    count,
                    kept,
                    list: 0,
                },
            )
        };
        assert!(rescan(2, 0b11).type_draft.is_some());
        assert_eq!(rescan(2, 0b01).type_draft, None);
        assert_eq!(rescan(1, 0b11).type_draft, None);
        assert_eq!(rescan(0, 0).type_settings(), sheet.type_settings());
    }

    /// A rescan can take away the pack the page is set in, or the one picked.
    /// Whatever else the reader picked is kept.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_rescan_keeps_the_rest_of_a_type_choice() {
        let larger = touch::UiAction::SetSetting {
            key: SettingKey::FontSize,
            value: SettingValue::FontSize(FontSize::Large),
        };
        let rescan = |state: ReaderState| {
            state.apply_library_event(
                CTX,
                LibraryEvent::CustomFont {
                    count: 2,
                    kept: 0b01,
                    list: 0,
                },
            )
        };
        let mut on_lost_pack = type_sheet_over_card_book();
        on_lost_pack.set_typeface(FontFamily::Custom, 1);
        on_lost_pack.stamp_page_layout();
        let lost = SettingValue::FontPack(1);
        for (value, family, pack) in [
            (
                SettingValue::FontFamily(FontFamily::Merriweather),
                FontFamily::Merriweather,
                0,
            ),
            (SettingValue::FontPack(0), FontFamily::Custom, 0),
            (lost, FontFamily::Literata, 0),
        ] {
            let chosen = touch_action(step_typeface(on_lost_pack, value), larger);
            let next = rescan(chosen);
            assert_eq!(next.reading_overlay, ReadingOverlay::None);
            assert_eq!(next.type_draft, None);
            assert_eq!((next.font_family, next.font_pack), (family, pack));
            assert_eq!(next.font_size, FontSize::Large);
        }

        // A refused open keeps the choices. The old page cannot be drawn in
        // them, so the book has to be opened again.
        let before = step_typeface(
            on_lost_pack,
            SettingValue::FontFamily(FontFamily::Merriweather),
        );
        let after = rescan(before);
        let command = storage_command_for_transition(&before, &after, 5).expect("OpenBook");
        let origin = after.font_rescan_origin(&before);
        let hold = open_hold(&command, &origin);
        assert_eq!(hold.kind, Some(OpenHoldKind::TypeRelayout));
        let refused = after.restore_after_failed_open(hold.rollback.unwrap());
        assert_eq!(refused.font_family, FontFamily::Merriweather);
        assert_eq!(refused.reading_overlay, ReadingOverlay::None);
        assert!(refused.book_unreadable());

        // Pages the storage task was still building in the lost pack do not
        // make the book readable again.
        let late = refused.apply_library_event(
            CTX,
            LibraryEvent::Loaded {
                book_id: before.book_id,
                pages: 300,
                complete: true,
                chapters: 5,
                current_chapter: 2,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(9),
                text_replaced: false,
                request_tag: 0,
                place_pending: false,
                jump_landing: JumpLanding::Chosen,
                layout_stamp: Some(LayoutStamp::for_settings(
                    before.type_settings(),
                    is_portrait(before.orientation),
                )),
            },
        );
        assert!(late.book_unreadable());
        assert_eq!(
            (late.page, late.sd_page_count),
            (refused.page, refused.sd_page_count)
        );

        // The page's own typeface is still there, so the sheet stays open.
        let chosen = touch_action(step_typeface(type_sheet_over_card_book(), lost), larger);
        let next = rescan(chosen);
        assert_eq!(next.reading_overlay, ReadingOverlay::TouchTypeSheet);
        assert_eq!(next.type_settings(), chosen.type_settings());
        let draft = next.type_draft.expect("the size is still picked");
        assert_eq!(draft.family, chosen.font_family);
        assert_eq!(draft.size, FontSize::Large);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_in_place_type_sheet_relayout_emits_resolve_place_open() {
        let mut state = reading(0, 3, 120);
        state.input_model = UiInputModel::TouchFirst;
        state.reading_overlay = ReadingOverlay::TouchTypeSheet;
        state.stamp_page_layout();

        let resized = choose_type(
            state,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        assert_eq!(resized.view, AppView::Reading);
        assert_eq!(resized.font_size, FontSize::Large);
        assert_eq!(resized.page, 120);

        let cmd = storage_command_for_transition(&state, &resized, 17);
        match cmd {
            Some(StorageCommand::OpenBook {
                previous: Some(departing),
                catalog_epoch: Some(0),
                resolve_place,
                type_settings,
                ..
            }) => {
                assert_eq!(departing.font_size, FontSize::Medium as u8);
                assert_eq!(departing.screen, 120);
                assert!(resolve_place);
                assert_eq!(type_settings.size, FontSize::Large);
            }
            other => panic!("expected resolve_place OpenBook, got {other:?}"),
        }
        assert!(
            !progress_owed(&state, &resized, cmd.as_ref()),
            "must not write stale page 120 under new layout"
        );

        // A failed reopen restores the font size and leaves the sheet closed.
        let rolled_back = resized.restore_after_failed_open(state.open_rollback());
        assert_eq!(rolled_back.font_size, FontSize::Medium);
        assert_eq!(rolled_back.reading_overlay, ReadingOverlay::None);

        // A load failure is not a clean refusal: the prior buffer may be gone.
        let mut failed = resized;
        failed.recover_unreadable_relayout(CTX, state.open_rollback());
        assert!(failed.book_unreadable());
        assert_eq!(failed.font_size, FontSize::Medium);
        assert_eq!(failed.page, 120);
        assert_eq!(failed.reading_overlay, ReadingOverlay::None);
        assert!(!progress_owed(&resized, &failed, None));
        let home = failed.apply_touch_back(CTX);
        let retry = home.open_touch_view(CTX, AppView::Reading);
        assert!(matches!(
            storage_command_for_transition(&home, &retry, 18),
            Some(StorageCommand::OpenBook {
                resolve_place: true,
                ..
            })
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_guide_reader_origin_survives_scan_and_fallback_clears_totals() {
        let mut guide = ReaderState::boot();
        guide.input_model = UiInputModel::TouchFirst;
        guide.view = AppView::Reading;
        guide.chapter = 2;
        for view in [AppView::Library, AppView::Settings] {
            let visiting = guide.open_touch_view(CTX, view);
            let scanned = visiting.apply_library_event(
                CTX,
                LibraryEvent::Scanned {
                    count: 3,
                    catalog_epoch: 4,
                },
            );
            assert_eq!(scanned.book_id, guide.book_id);
            let returned =
                scanned.apply_touch_action(CTX, touch::UiAction::LegacyButton(Button::Back));
            assert_eq!(returned.view, AppView::Reading);
            assert_eq!(returned.chapter, 2);
        }

        let mut stale = reading(0, 3, 120);
        stale.input_model = UiInputModel::TouchFirst;
        stale.view = AppView::Home;
        stale.library_count = 0;
        stale.active_book_epoch = None;
        let fallback = stale.open_touch_view(CTX, AppView::Reading);
        assert!(!ReaderSource::from_book_id(fallback.book_id).is_sd());
        assert_eq!(fallback.sd_page_count, 0);
        assert_eq!(fallback.sd_total_pages, 0);
        assert_eq!(fallback.chapter, 0);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_type_sheet_rejects_non_sheet_settings() {
        let mut state = reading(0, 1, 10);
        state.input_model = UiInputModel::TouchFirst;
        state.reading_overlay = ReadingOverlay::TouchTypeSheet;

        let after_orient = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::Orientation,
                    value: SettingValue::Orientation(DisplayOrientation::LandscapeButtonsBottom),
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(after_orient.orientation, state.orientation);

        let after_buttons = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::FrontButtons,
                    value: SettingValue::FrontButtons(FrontButtons::PagesLeft),
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(after_buttons.front_buttons, state.front_buttons);

        let after_images = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::ImageMode,
                    value: SettingValue::ImageMode(ImageMode::Suppress),
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(after_images.image_mode, state.image_mode);

        let after_refresh = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::RefreshPolicy,
                    value: SettingValue::RefreshPolicy(RefreshPolicy::FullEveryTen),
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(after_refresh.refresh_policy, state.refresh_policy);

        state.frontlight_available = true;
        assert!(!state.can_adjust_touch_setting(SettingKey::FrontlightBrightness));
        assert!(!state.can_adjust_touch_setting(SettingKey::FrontlightWarmth));
        let mut settings_view = state;
        settings_view.view = AppView::Settings;
        assert!(settings_view.can_adjust_touch_setting(SettingKey::FrontlightBrightness));
        assert!(settings_view.can_adjust_touch_setting(SettingKey::FrontlightWarmth));
        for key in [
            SettingKey::FontFamily,
            SettingKey::FontSize,
            SettingKey::FontWeight,
            SettingKey::LineSpacing,
            SettingKey::Alignment,
            SettingKey::Margins,
        ] {
            assert!(state.can_adjust_touch_setting(key));
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn rescan_changing_catalog_epoch_resets_library_return_origin_to_home() {
        let mut state = reading(1, 2, 15);
        state.input_model = UiInputModel::TouchFirst;
        state.catalog_epoch = 4;
        state.active_book_epoch = Some(4);

        let in_library = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        assert_eq!(in_library.library_return_origin, ReturnOrigin::Reading);

        // Same-epoch rescan preserves the Reading shortcut.
        let same_epoch = in_library.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 5,
                catalog_epoch: 4,
            },
        );
        assert_eq!(same_epoch.library_return_origin, ReturnOrigin::Reading);

        // New-epoch rescan may renumber catalog indices, so Back returns Home.
        let shifted = same_epoch.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 6,
                catalog_epoch: 5,
            },
        );
        assert_eq!(shifted.library_return_origin, ReturnOrigin::Home);
        assert_eq!(shifted.catalog_epoch, 5);
        let after_back = shifted.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        assert_eq!(after_back.view, AppView::Home);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn rollback_after_new_catalog_epoch_does_not_restore_reading_return_origin() {
        let mut state = reading(1, 2, 15);
        state.input_model = UiInputModel::TouchFirst;
        state.catalog_epoch = 4;
        state.active_book_epoch = Some(4);

        let in_library = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        let rollback = in_library.open_rollback();
        let returning = in_library.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        assert_eq!(returning.view, AppView::Reading);

        // If storage sends a new catalog epoch before BookOpenFailed arrives,
        // rollback must not reinstate the stale Reading shortcut.
        let rescanned = returning.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 5,
                catalog_epoch: 5,
            },
        );
        let rolled_back = rescanned.restore_after_failed_open(rollback);
        assert_eq!(rolled_back.view, AppView::Library);
        assert_eq!(rolled_back.library_return_origin, ReturnOrigin::Home);
        assert_eq!(rolled_back.catalog_epoch, 5);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_cancelled_folder_move_adopts_landing_viewport_when_idle() {
        let mut lib = reading(1, 0, 5);
        lib.input_model = UiInputModel::TouchFirst;
        lib = lib.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        lib.library_count = 35;
        lib.library_books = 20;
        lib.selection = 22;
        lib.touch_viewport_start = 22;

        // Start opening a folder, then cancel via HomeTap so Library stays open and Idle.
        lib.library_request_seq = 10;
        lib.library_browse = LibraryBrowse::Choosing {
            index: 22,
            request_id: 10,
            browse_epoch: 1,
            rescanning: false,
        };
        let cancelled = lib.apply_input(CTX, InputEvent::home_tap(80));
        assert_eq!(cancelled.view, AppView::Library);
        assert!(cancelled.library_browse.is_idle());
        assert_eq!(cancelled.touch_viewport_start, 22);

        // Late FolderListed for the cancelled move lands in a 35-row folder at selection 0.
        let landed = cancelled.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(10),
                browse_epoch: 2,
                depth: 1,
                count: 35,
                books: 35,
                selection: 0,
            },
        );
        assert!(landed.library_browse.is_idle());
        assert_eq!(landed.library_depth, 1);
        assert_eq!(landed.library_count, 35);
        assert_eq!(landed.selection, 0);
        assert_eq!(landed.touch_viewport_start, 0);

        // If a newer move is already in flight, a late abandoned reply must not settle
        // it or overwrite its cursor/viewport.
        let mut newer = landed;
        newer.selection = 15;
        newer.touch_viewport_start = 11;
        newer.library_browse = LibraryBrowse::Leaving {
            request_id: 11,
            browse_epoch: 2,
        };
        let ignored = newer.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(9),
                browse_epoch: 3,
                depth: 0,
                count: 25,
                books: 25,
                selection: 0,
            },
        );
        assert!(!ignored.library_browse.is_idle());
        assert_eq!(ignored.selection, 15);
        assert_eq!(ignored.touch_viewport_start, 11);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_chapters_loaded_reanchors_stale_selection_and_row_tap() {
        let mut state = reading(0, 12, 50);
        state.input_model = UiInputModel::TouchFirst;
        state.sd_chapter_count = 16;

        let in_chapters = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Chapters),
                frame_epoch: 0,
            },
        );
        assert_eq!(in_chapters.selection, 12);
        assert_eq!(in_chapters.touch_viewport_start, 11);

        // Matching ChaptersLoaded shrinks chapter count to 4 and corrects chapter to 2.
        let loaded = in_chapters.apply_library_event(
            CTX,
            LibraryEvent::ChaptersLoaded {
                request_id: 1,
                book_id: state.book_id,
                pages: 40,
                complete: true,
                chapters: 4,
                current_chapter: 2,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                layout_stamp: None,
            },
        );
        assert_eq!(loaded.selection, 2);
        assert_eq!(loaded.touch_viewport_start, 0);

        // Even if selection were out-of-range before arrival, TouchFirst row taps still resolve.
        let mut stale_sel = loaded;
        stale_sel.selection = 12;
        let tapped = stale_sel.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 2,
                    toggle_expand: false,
                },
                frame_epoch: 0,
            },
        );
        assert_eq!(tapped.view, AppView::Reading);
        assert_eq!(tapped.chapter, 2);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn rescan_while_reading_prevents_library_and_settings_stale_index_return() {
        let mut state = reading(2, 1, 15);
        state.input_model = UiInputModel::TouchFirst;
        state.catalog_epoch = 4;
        state.active_book_epoch = Some(4);

        // A rescan bumping catalog_epoch to 5 while in TouchFirst Reading
        // invalidates the active session immediately to Library.
        let after_scan = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 6,
                catalog_epoch: 5,
            },
        );
        assert_eq!(after_scan.view, AppView::Library);
        assert_eq!(after_scan.catalog_epoch, 5);
        assert_eq!(after_scan.active_book_epoch, None);
        assert_eq!(after_scan.library_return_origin, ReturnOrigin::Home);
        assert_eq!(after_scan.settings_return_origin, ReturnOrigin::Home);

        // A Settings transition entered before `Scanned` still fences its return
        // on `active_book_epoch` (`4`), and a subsequent `Scanned(5)` clears both
        // the shortcut and `active_book_epoch`.
        let mut settings_from_reading = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 0,
            },
        );
        assert_eq!(
            settings_from_reading.settings_return_origin,
            ReturnOrigin::Reading
        );
        let back_to_reading = settings_from_reading.apply_input(CTX, InputEvent::home_tap(90));
        assert_eq!(back_to_reading.view, AppView::Reading);
        match storage_command_for_transition(&settings_from_reading, &back_to_reading, 19) {
            Some(StorageCommand::OpenBook {
                catalog_epoch,
                previous,
                ..
            }) => {
                assert_eq!(catalog_epoch, Some(4));
                assert!(previous.is_none());
            }
            other => panic!("expected fenced Settings return, got {other:?}"),
        }
        settings_from_reading = settings_from_reading.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 6,
                catalog_epoch: 5,
            },
        );
        assert_eq!(
            settings_from_reading.settings_return_origin,
            ReturnOrigin::Home
        );
        assert!(settings_from_reading.has_stale_touch_sd_book());
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_abandoned_folder_landing_restored_when_newer_pick_fails() {
        let mut lib = reading(1, 0, 5);
        lib.input_model = UiInputModel::TouchFirst;
        lib = lib.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        lib.library_count = 35;
        lib.library_books = 20;
        lib.selection = 22;
        lib.touch_viewport_start = 22;

        // Open folder (req 10), cancel with HomeTap, then start pick (req 11).
        lib.library_request_seq = 10;
        lib.library_browse = LibraryBrowse::Choosing {
            index: 22,
            request_id: 10,
            browse_epoch: 1,
            rescanning: false,
        };
        let cancelled = lib.apply_input(CTX, InputEvent::home_tap(80));
        assert!(cancelled.library_browse.is_idle());
        let mut picking = cancelled;
        picking.library_browse = LibraryBrowse::Choosing {
            index: 23,
            request_id: 11,
            browse_epoch: 1,
            rescanning: false,
        };

        // Folder move 10 landed (depth 1, 35 rows, selection 0) while 11 is in flight.
        let adopted = picking.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(10),
                browse_epoch: 2,
                depth: 1,
                count: 35,
                books: 35,
                selection: 0,
            },
        );
        assert!(!adopted.library_browse.is_idle());
        assert_eq!(adopted.selection, 22);
        assert_eq!(adopted.touch_viewport_start, 22);

        // Pick 11 fails: RowFailed adopts the landed folder's cursor 0 and viewport 0.
        let failed = adopted.apply_library_event(CTX, LibraryEvent::RowFailed { request_id: 11 });
        assert!(failed.library_browse.is_idle());
        assert_eq!(failed.library_depth, 1);
        assert_eq!(failed.selection, 0);
        assert_eq!(failed.touch_viewport_start, 0);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn open_hold_correlates_loaded_request_tag_and_ignores_stale_extend() {
        let mut state = reading(0, 2, 10);
        state.input_model = UiInputModel::TouchFirst;
        state.reading_overlay = ReadingOverlay::TouchTypeSheet;
        state.stamp_page_layout();

        let resized = choose_type(
            state,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        let cmd = storage_command_for_transition(&state, &resized, 42).expect("OpenBook command");
        let hold = open_hold(&cmd, &state);
        assert_eq!(hold.opening_book, Some(state.book_id));
        assert_eq!(hold.opening_request_tag, Some(loaded_request_tag(42)));
        assert!(hold.rollback.is_some());

        let stale_extend = LibraryEvent::Loaded {
            book_id: state.book_id,
            pages: 100,
            complete: true,
            chapters: 5,
            current_chapter: 2,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: loaded_request_tag(41),
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: JumpLanding::Chosen,
            layout_stamp: None,
        };
        assert!(is_stale_open_reply(
            &stale_extend,
            hold.opening_book,
            hold.opening_request_tag
        ));
        assert!(!open_answered_by(
            &stale_extend,
            hold.opening_book,
            hold.opening_request_tag
        ));

        let matching_open = LibraryEvent::Loaded {
            book_id: state.book_id,
            pages: 140,
            complete: true,
            chapters: 5,
            current_chapter: 2,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(15),
            text_replaced: true,
            request_tag: loaded_request_tag(42),
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: JumpLanding::Chosen,
            layout_stamp: None,
        };
        assert!(!is_stale_open_reply(
            &matching_open,
            hold.opening_book,
            hold.opening_request_tag
        ));
        assert!(open_answered_by(
            &matching_open,
            hold.opening_book,
            hold.opening_request_tag
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn restored_sd_book_epoch_mismatch_withholds_shortcut_and_fences_relayout() {
        let mut state = ReaderState::boot_into_reading().apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(1).book_id(),
                catalog_epoch: 4,
                chapter: 2,
                page: 30,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: FontSize::Medium as u8,
                line_spacing: LineSpacing::Normal as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        state.input_model = UiInputModel::TouchFirst;
        state.library_count = 6;
        state.sd_page_count = 100;
        state.sd_chapter_count = 10;
        state.stamp_page_layout();
        assert_eq!(state.active_book_epoch, Some(4));

        // Before `Scanned(5)` is folded, every TouchFirst reader command fences on
        // `active_book_epoch` (4): relayout OpenBook, ExtendSection, LoadChapters,
        // JumpChapter, and Chapters -> Back ExtendSection.
        let mut sheet_state = state;
        sheet_state.reading_overlay = ReadingOverlay::TouchTypeSheet;
        let resized = choose_type(
            sheet_state,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        assert!(matches!(
            storage_command_for_transition(&sheet_state, &resized, 77),
            Some(StorageCommand::OpenBook {
                catalog_epoch: Some(4),
                resolve_place: true,
                ..
            })
        ));

        let turned = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::PageNext,
                frame_epoch: 0,
            },
        );
        assert!(matches!(
            storage_command_for_transition(&state, &turned, 78),
            Some(StorageCommand::ExtendSection {
                catalog_epoch: Some(4),
                ..
            })
        ));

        let chapters = state.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Chapters),
                frame_epoch: 0,
            },
        );
        assert!(matches!(
            storage_command_for_transition(&state, &chapters, 79),
            Some(StorageCommand::LoadChapters {
                catalog_epoch: Some(4),
                ..
            })
        ));

        let jumped = chapters.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 5,
                    toggle_expand: false,
                },
                frame_epoch: 0,
            },
        );
        assert!(matches!(
            storage_command_for_transition(&chapters, &jumped, 80),
            Some(StorageCommand::JumpChapter {
                catalog_epoch: Some(4),
                chapter: 5,
                ..
            })
        ));

        let back_reading = chapters.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 0,
            },
        );
        assert!(matches!(
            storage_command_for_transition(&chapters, &back_reading, 81),
            Some(StorageCommand::ExtendSection {
                catalog_epoch: Some(4),
                ..
            })
        ));

        // Once Scanned(5) arrives, the stale Reading session is invalidated to
        // Library and active_book_epoch is cleared.
        let scanned = state.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 6,
                catalog_epoch: 5,
            },
        );
        assert_eq!(scanned.view, AppView::Library);
        assert_eq!(scanned.active_book_epoch, None);
        assert_eq!(scanned.catalog_epoch, 5);
        assert_eq!(scanned.library_return_origin, ReturnOrigin::Home);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn scanned_invalidates_touch_first_reading_and_chapters_but_preserves_builtin_and_matching_wake(
    ) {
        // Stale scan while Reading -> Library when count > 0, or Home when count == 0.
        let mut sd_reading = reading(1, 2, 10);
        sd_reading.input_model = UiInputModel::TouchFirst;
        sd_reading.catalog_epoch = 4;
        sd_reading.active_book_epoch = Some(4);
        let to_lib = sd_reading.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 5,
                catalog_epoch: 5,
            },
        );
        assert_eq!(to_lib.view, AppView::Library);
        assert_eq!(to_lib.active_book_epoch, None);
        let to_home = sd_reading.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 5,
            },
        );
        assert_eq!(to_home.view, AppView::Home);
        assert_eq!(to_home.active_book_epoch, None);

        // Stale scan while in Chapters -> Library when count > 0.
        let mut sd_chapters = sd_reading;
        sd_chapters.view = AppView::Chapters;
        let ch_to_lib = sd_chapters.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 5,
                catalog_epoch: 5,
            },
        );
        assert_eq!(ch_to_lib.view, AppView::Library);
        assert_eq!(ch_to_lib.active_book_epoch, None);

        // Matching-epoch Scanned after wake-into-reading preserves Reading.
        let restored = sd_reading.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 5,
                catalog_epoch: 4,
            },
        );
        assert_eq!(restored.view, AppView::Reading);
        assert_eq!(restored.active_book_epoch, Some(4));

        // Built-in book open in Reading stays put across Scanned.
        let mut builtin = ReaderState::boot();
        builtin.input_model = UiInputModel::TouchFirst;
        builtin.view = AppView::Reading;
        let builtin_after = builtin.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 5,
                catalog_epoch: 5,
            },
        );
        assert_eq!(builtin_after.view, AppView::Reading);
        assert_eq!(builtin_after.book_id, 1);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn chapters_loaded_touch_first_preserves_paged_viewport_when_anchor_unchanged() {
        let mut state = reading(0, 1, 20);
        state.input_model = UiInputModel::TouchFirst;
        state.sd_chapter_count = 30;
        state.view = AppView::Chapters;
        state.selection = 1;
        state.touch_viewport_start = 11;

        // ChaptersLoaded arrives with the same selection/expansion but total rows expanded:
        // paged viewport at 11 must stay at 11 rather than snapping back to selection 1.
        let updated = state.apply_library_event(
            CTX,
            LibraryEvent::ChaptersLoaded {
                request_id: 0,
                book_id: state.book_id,
                pages: 600,
                complete: true,
                chapters: 35,
                current_chapter: 1,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                layout_stamp: None,
            },
        );
        assert_eq!(updated.touch_viewport_start, 11);

        // If the visible chapter list shrinks so viewport start 10 is past the end,
        // clamp_page_start clamps it to the last valid aligned start (0 for 8 chapters).
        let shrunk = updated.apply_library_event(
            CTX,
            LibraryEvent::ChaptersLoaded {
                request_id: 0,
                book_id: state.book_id,
                pages: 100,
                complete: true,
                chapters: 8,
                current_chapter: 1,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                layout_stamp: None,
            },
        );
        assert_eq!(shrunk.touch_viewport_start, 0);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn abandoned_folder_listed_outside_library_updates_library_return_selection() {
        let mut state = ReaderState::boot();
        state.input_model = UiInputModel::TouchFirst;
        state.view = AppView::Home;
        state.library_browse = LibraryBrowse::Idle;

        let after = state.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(9),
                browse_epoch: 12,
                depth: 1,
                count: 25,
                books: 20,
                selection: 17,
            },
        );
        assert_eq!(after.library_browse_epoch, 12);
        assert_eq!(after.library_return_selection, Some(17));
        assert_eq!(after.abandoned_folder_selection, None);

        // Returning to Library consumes library_return_selection and aligns viewport to 11..22.
        let lib = after.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 0,
            },
        );
        assert_eq!(lib.view, AppView::Library);
        assert_eq!(lib.selection, 17);
        assert_eq!(lib.touch_viewport_start, 11);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn restore_after_failed_open_reconciles_stale_library_browse_epoch() {
        let mut origin = ReaderState::boot();
        origin.input_model = UiInputModel::TouchFirst;
        origin.view = AppView::Library;
        origin.library_browse_epoch = 3;
        origin.library_count = 30;
        origin.selection = 24;
        origin.touch_viewport_start = 22;
        let rollback = origin.open_rollback();

        // While opening a book, an abandoned FolderListed arrives from outside Library
        // moving the folder to epoch 4 with 18 rows and landing selection 14.
        let mut opening = origin;
        opening.view = AppView::Reading;
        let updated = opening.apply_library_event(
            CTX,
            LibraryEvent::FolderListed {
                request_id: Some(5),
                browse_epoch: 4,
                depth: 0,
                count: 18,
                books: 18,
                selection: 14,
            },
        );
        assert_eq!(updated.library_browse_epoch, 4);
        assert_eq!(updated.library_return_selection, Some(14));

        let restored = updated.restore_after_failed_open(rollback);
        assert_eq!(restored.view, AppView::Library);
        assert_eq!(restored.selection, 14);
        assert_eq!(restored.touch_viewport_start, 11);
        assert_eq!(restored.library_return_selection, None);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn restore_after_failed_open_clamps_shrunk_library_in_restored_orientation() {
        let mut origin = in_library(24, 30);
        origin.input_model = UiInputModel::TouchFirst;
        origin.orientation = DisplayOrientation::PortraitButtonsLeft;
        origin.touch_viewport_start = 22;
        let rollback = origin.open_rollback();

        for count in [14, 0] {
            let mut opening = origin;
            opening.view = AppView::Reading;
            opening.orientation = DisplayOrientation::LandscapeButtonsBottom;
            let updated = opening.apply_library_event(
                CTX,
                LibraryEvent::Scanned {
                    count,
                    catalog_epoch: origin.catalog_epoch,
                },
            );
            assert_eq!(updated.library_browse_epoch, origin.library_browse_epoch);
            let restored = updated.restore_after_failed_open(rollback);
            assert_eq!(restored.view, AppView::Library);
            assert_eq!(restored.orientation, origin.orientation);
            assert_eq!(restored.selection, count.saturating_sub(1));
            assert_eq!(
                restored.touch_viewport_start,
                if count == 0 { 0 } else { 11 }
            );
            assert_eq!(
                restored.apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::ListPageNext,
                        frame_epoch: 0,
                    },
                ),
                restored
            );
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn restore_after_failed_open_does_not_restore_unavailable_custom_font() {
        let mut state = reading(0, 2, 10);
        state.input_model = UiInputModel::TouchFirst;
        state.custom_font_available = true;
        state.font_family = FontFamily::Custom;
        state.reading_overlay = ReadingOverlay::TouchTypeSheet;
        state.stamp_page_layout();
        let rollback = state.open_rollback();

        let resized = choose_type(
            state,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        // Custom font becomes unavailable while the failed open is in flight.
        let unavailable = resized.apply_library_event(
            CTX,
            LibraryEvent::CustomFont {
                count: 0,
                kept: 0,
                list: 0,
            },
        );
        assert!(!unavailable.custom_font_available);
        assert_eq!(unavailable.font_family, FontFamily::Literata);

        let rolled_back = unavailable.restore_after_failed_open(rollback);
        assert_eq!(rolled_back.font_size, FontSize::Medium);
        assert!(!rolled_back.custom_font_available);
        assert_eq!(rolled_back.font_family, FontFamily::Literata);
        assert_eq!(
            rolled_back.render_request(RenderKind::Page).font_family,
            FontFamily::Literata
        );
        assert!(rolled_back.book_unreadable());
        assert!(!rolled_back
            .touch_reading_hub_caps()
            .reading_surface_usable());
        assert_eq!(rolled_back.reading_overlay, ReadingOverlay::None);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_continue_requires_a_fresh_catalog_identity() {
        let mut home = reading(1, 2, 30);
        home.view = AppView::Home;
        home.input_model = UiInputModel::TouchFirst;
        home.catalog_epoch = 4;
        home.active_book_epoch = Some(4);
        home.stamp_page_layout();

        let tap = |state: ReaderState, action| {
            state.apply_input(
                CTX,
                InputEvent::Touch {
                    action,
                    frame_epoch: 0,
                },
            )
        };

        // Even if storage has rescanned and the Scanned notice is delayed,
        // the fresh Continue request must carry the old identity's epoch.
        let continued = tap(home, touch::UiAction::OpenView(AppView::Reading));
        assert_eq!(continued.view, AppView::Reading);
        assert!(matches!(
            storage_command_for_transition(&home, &continued, 1),
            Some(StorageCommand::OpenBook {
                catalog_epoch: Some(4),
                previous: None,
                ..
            })
        ));

        // A rescan may reuse the same numeric index for another book.
        let scanned = home.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 6,
                catalog_epoch: 5,
            },
        );
        assert_eq!(scanned.active_book_epoch, Some(4));
        for action in [
            touch::UiAction::OpenView(AppView::Reading),
            touch::UiAction::LegacyButton(Button::Confirm),
        ] {
            let library = tap(scanned, action);
            assert_eq!(library.view, AppView::Library);
            assert_eq!(library.library_return_origin, ReturnOrigin::Home);
            assert_eq!(library.book_id, scanned.book_id);
            assert_eq!(library.page, scanned.page);
            assert!(storage_command_for_transition(&scanned, &library, 2).is_none());
            assert!(!progress_owed(&scanned, &library, None));
        }

        let mut picking = tap(scanned, touch::UiAction::OpenView(AppView::Reading));
        picking.library_browse = LibraryBrowse::Choosing {
            index: 3,
            request_id: 7,
            browse_epoch: EPOCH,
            rescanning: false,
        };
        let picked = picking.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 7,
                index: 3,
                catalog_epoch: 5,
            },
        );
        assert_eq!(picked.book_id, ReaderSource::sd(3).book_id());
        assert_eq!(picked.active_book_epoch, Some(5));
        assert!(matches!(
            storage_command_for_transition(&picking, &picked, 3),
            Some(StorageCommand::OpenBook {
                catalog_epoch: Some(5),
                ..
            })
        ));

        let home_again = tap(picked, touch::UiAction::Home);
        let continued = tap(home_again, touch::UiAction::OpenView(AppView::Reading));
        assert_eq!(continued.view, AppView::Reading);
        assert_eq!(continued.book_id, picked.book_id);
        assert!(matches!(
            storage_command_for_transition(&home_again, &continued, 4),
            Some(StorageCommand::OpenBook {
                catalog_epoch: Some(5),
                ..
            })
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_wake_open_uses_restored_epoch_before_scanned() {
        let mut boot = ReaderState::boot_into_reading();
        boot.input_model = UiInputModel::TouchFirst;
        let restored = boot.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(1).book_id(),
                catalog_epoch: 4,
                chapter: 2,
                page: 30,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: FontSize::Medium as u8,
                line_spacing: LineSpacing::Normal as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(restored.view, AppView::Reading);
        assert_eq!(restored.active_book_epoch, Some(4));
        assert_eq!(restored.catalog_epoch, 4);
        assert!(!restored.has_stale_touch_sd_book());
        assert!(matches!(
            storage_command_for_transition(&boot, &restored, 1),
            Some(StorageCommand::OpenBook {
                catalog_epoch: Some(4),
                ..
            })
        ));

        // If a non-zero catalog_epoch was already observed (e.g. 7 > 4), Restored
        // preserves it so the stale mismatch remains detectable and Continue routes
        // through Library instead of reopening the old index.
        let mut stale_boot = ReaderState::boot();
        stale_boot.input_model = UiInputModel::TouchFirst;
        stale_boot.catalog_epoch = 7;
        let stale_restored = stale_boot.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: ReaderSource::sd(1).book_id(),
                catalog_epoch: 4,
                chapter: 2,
                page: 30,
                page_count: 100,
                reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                refresh_policy: RefreshPolicy::FastOnly as u8,
                font_size: FontSize::Medium as u8,
                line_spacing: LineSpacing::Normal as u8,
                font_weight: FontWeight::Normal as u8,
                font_family: FontFamily::Literata as u8,
                front_buttons: FrontButtons::PagesRight as u8,
                alignment: 0,
                image_mode: 0,
                margins: 0,
                clock_format: 0,
            },
        );
        assert_eq!(stale_restored.catalog_epoch, 7);
        assert_eq!(stale_restored.active_book_epoch, Some(4));
        assert!(stale_restored.has_stale_touch_sd_book());

        // When Scanned was dropped at boot (catalog_epoch initialized to 4 from
        // Restored), Home -> Continue and Library return shortcuts treat the
        // restored SD book as live.
        let home_restored = {
            let mut s = ReaderState::boot();
            s.input_model = UiInputModel::TouchFirst;
            s.apply_library_event(
                CTX,
                LibraryEvent::Restored {
                    book_id: ReaderSource::sd(1).book_id(),
                    catalog_epoch: 4,
                    chapter: 2,
                    page: 30,
                    page_count: 100,
                    reading_orientation: DisplayOrientation::PortraitButtonsLeft as u8,
                    refresh_policy: RefreshPolicy::FastOnly as u8,
                    font_size: FontSize::Medium as u8,
                    line_spacing: LineSpacing::Normal as u8,
                    font_weight: FontWeight::Normal as u8,
                    font_family: FontFamily::Literata as u8,
                    front_buttons: FrontButtons::PagesRight as u8,
                    alignment: 0,
                    image_mode: 0,
                    margins: 0,
                    clock_format: 0,
                },
            )
        };
        let continued = home_restored.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Reading),
                frame_epoch: 1,
            },
        );
        assert_eq!(continued.view, AppView::Reading);
        assert_eq!(continued.book_id, ReaderSource::sd(1).book_id());
        assert!(matches!(
            storage_command_for_transition(&home_restored, &continued, 2),
            Some(StorageCommand::OpenBook {
                catalog_epoch: Some(4),
                ..
            })
        ));
        let library = continued.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Library),
                frame_epoch: 1,
            },
        );
        assert_eq!(library.library_return_origin, ReturnOrigin::Reading);

        // Even before Scanned sets a non-zero catalog_epoch, a restored book
        // with active_book_epoch keeps Continue aligned with has_stale_touch_sd_book
        // and preserves its restored epoch on OpenBook for storage validation.
        let mut pre_scan_home = home_restored;
        pre_scan_home.catalog_epoch = 0;
        let pre_scan_continued = pre_scan_home.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Reading),
                frame_epoch: 1,
            },
        );
        assert_eq!(pre_scan_continued.view, AppView::Reading);
        assert_eq!(pre_scan_continued.book_id, ReaderSource::sd(1).book_id());
        assert!(matches!(
            storage_command_for_transition(&pre_scan_home, &pre_scan_continued, 3),
            Some(StorageCommand::OpenBook {
                catalog_epoch: Some(4),
                ..
            })
        ));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_store_progress_fencing_and_invalidated_session_guards() {
        let mut active = reading(1, 2, 15);
        active.input_model = UiInputModel::TouchFirst;
        active.catalog_epoch = 4;
        active.active_book_epoch = Some(4);

        assert!(matches!(
            store_progress_command(&active),
            StorageCommand::StoreProgress {
                catalog_epoch: Some(4),
                ..
            }
        ));

        // Even while the TouchFirst SD session is still considered live, edits in
        // Settings route through StoreSettings (unfenced) so a dropped Scanned
        // cannot discard preference changes.
        let mut live_settings = active;
        live_settings.view = AppView::Settings;
        live_settings.refresh_policy = RefreshPolicy::FullEveryTen;
        assert!(matches!(
            store_progress_command(&live_settings),
            StorageCommand::StoreSettings { state }
                if state.refresh_policy == RefreshPolicy::FullEveryTen as u8
        ));

        // Settings edits also stay durable via StoreSettings when the active SD
        // book is marked unreadable at the current epoch, while Reading changes
        // remain blocked.
        let mut unreadable_sd = active;
        unreadable_sd.unreadable_book = Some(active.book_id);
        let mut unreadable_reading = unreadable_sd;
        unreadable_reading.page = 16;
        assert!(!progress_owed(&unreadable_sd, &unreadable_reading, None));
        let in_unreadable_settings = unreadable_sd.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 1,
            },
        );
        let updated_unreadable_settings = in_unreadable_settings.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::RefreshPolicy,
                    value: SettingValue::RefreshPolicy(RefreshPolicy::FullEveryTen),
                },
                frame_epoch: 1,
            },
        );
        assert!(progress_owed(
            &in_unreadable_settings,
            &updated_unreadable_settings,
            None
        ));
        assert!(matches!(
            store_progress_command(&updated_unreadable_settings),
            StorageCommand::StoreSettings { state }
                if state.refresh_policy == RefreshPolicy::FullEveryTen as u8
        ));

        // Folding an empty scan while the built-in guide is active keeps
        // Library/Settings return-to-Reading shortcuts pointing at the guide.
        let mut guide = ReaderState::boot();
        guide.input_model = UiInputModel::TouchFirst;
        guide.book_id = 1;
        guide.view = AppView::Reading;
        guide.chapter = 2;
        guide.catalog_epoch = 4;
        let guide_settings = guide.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 1,
            },
        );
        assert_eq!(guide_settings.settings_return_origin, ReturnOrigin::Reading);
        let after_empty_scan = guide_settings.apply_library_event(
            CTX,
            LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 5,
            },
        );
        assert_eq!(
            after_empty_scan.settings_return_origin,
            ReturnOrigin::Reading
        );
        let returned_to_guide = after_empty_scan.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 1,
            },
        );
        assert_eq!(returned_to_guide.view, AppView::Reading);
        assert_eq!(returned_to_guide.book_id, 1);
        assert_eq!(returned_to_guide.chapter, 2);

        let mut bezel = active;
        bezel.input_model = UiInputModel::BezelKeys;
        assert!(matches!(
            store_progress_command(&bezel),
            StorageCommand::StoreProgress {
                catalog_epoch: None,
                ..
            }
        ));

        let mut builtin = active;
        builtin.book_id = ReaderSource::BuiltIn { book_id: 1 }.book_id();
        assert!(matches!(
            store_progress_command(&builtin),
            StorageCommand::StoreProgress {
                catalog_epoch: None,
                ..
            }
        ));

        // After session invalidation (or catalog_epoch mismatch), progress_owed
        // stays false and switching to a newly picked book drops departing close-out.
        let mut stale = active;
        stale.catalog_epoch = 5;
        let mut speculative = stale;
        speculative.page = 16;
        assert!(!progress_owed(&stale, &speculative, None));

        let mut invalidated = speculative;
        invalidated.invalidate_stale_reading_session(CTX);
        assert_eq!(invalidated.active_book_epoch, None);
        assert!(invalidated.has_stale_touch_sd_book());

        let mut next_pick = invalidated;
        next_pick.view = AppView::Reading;
        next_pick.book_id = ReaderSource::sd(0).book_id();
        next_pick.chapter = 0;
        next_pick.page = 0;
        next_pick.active_book_epoch = Some(5);
        assert!(matches!(
            storage_command_for_transition(&invalidated, &next_pick, 9),
            Some(StorageCommand::OpenBook {
                previous: None,
                pointer: Some(_),
                ..
            })
        ));

        // Global Settings edits remain durable via StoreSettings even while
        // the TouchFirst SD session is stale, without emitting StoreProgress.
        let in_settings = invalidated.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 1,
            },
        );
        assert_eq!(in_settings.view, AppView::Settings);
        assert!(in_settings.has_stale_touch_sd_book());
        let updated_settings = in_settings.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::RefreshPolicy,
                    value: SettingValue::RefreshPolicy(RefreshPolicy::FullEveryTen),
                },
                frame_epoch: 1,
            },
        );
        assert_eq!(updated_settings.refresh_policy, RefreshPolicy::FullEveryTen);
        assert!(progress_owed(&in_settings, &updated_settings, None));
        assert!(matches!(
            store_progress_command(&updated_settings),
            StorageCommand::StoreSettings { state }
                if state.refresh_policy == RefreshPolicy::FullEveryTen as u8
        ));

        // When the last SD book disappears (library_count == 0) after session
        // invalidation, Home -> Continue falls back to the built-in reader cleanly.
        let mut emptied = invalidated;
        emptied.library_count = 0;
        emptied.library_books = 0;
        let home_emptied = emptied.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Home,
                frame_epoch: 1,
            },
        );
        let fallback_builtin = home_emptied.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Reading),
                frame_epoch: 1,
            },
        );
        assert_eq!(fallback_builtin.view, AppView::Reading);
        assert_eq!(fallback_builtin.book_id, 1);
        assert_eq!(fallback_builtin.chapter, 0);
        assert_eq!(fallback_builtin.page, 0);
        assert_eq!(fallback_builtin.active_book_epoch, None);

        // Continuing an already-open built-in book with library_count == 0
        // preserves its current chapter rather than resetting to chapter 0.
        let mut builtin_ch2 = fallback_builtin;
        builtin_ch2.chapter = 2;
        builtin_ch2.selection = 2;
        let builtin_home = builtin_ch2.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Home,
                frame_epoch: 1,
            },
        );
        let builtin_continued = builtin_home.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Reading),
                frame_epoch: 1,
            },
        );
        assert_eq!(builtin_continued.view, AppView::Reading);
        assert_eq!(builtin_continued.book_id, 1);
        assert_eq!(builtin_continued.chapter, 2);
        assert_eq!(builtin_continued.selection, 2);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_chapters_loaded_reanchors_when_subsection_collapse_shifts_anchor_page() {
        let mut base = reading(0, 12, 5);
        base.input_model = UiInputModel::TouchFirst;
        base.orientation = DisplayOrientation::PortraitButtonsLeft;
        base.sd_chapter_count = 30;
        base.active_book_epoch = Some(base.catalog_epoch);

        // Provisional flat TOC places chapter 12 on page 1 (rows 11..22 of 30).
        let opened = base.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Chapters),
                frame_epoch: 1,
            },
        );
        assert_eq!(opened.view, AppView::Chapters);
        assert_eq!(opened.touch_viewport_start, 11);

        // ChaptersLoaded identifies 1..=5 as collapsed subsections, shifting chapter 12
        // to visible ordinal 7 on page 0. Because viewport was still at old anchor 11,
        // it reanchors to 0.
        let mut subs = [0u8; MAX_SD_CHAPTER_SUBSECTIONS / 8];
        for c in 1..=5 {
            subs[c / 8] |= 1 << (c % 8);
        }
        let reanchored = opened.apply_library_event(
            CTX,
            LibraryEvent::ChaptersLoaded {
                request_id: 1,
                book_id: opened.book_id,
                pages: 100,
                complete: true,
                chapters: 30,
                current_chapter: 12,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: subs,
                layout_stamp: None,
            },
        );
        assert_eq!(reanchored.touch_viewport_start, 0);

        // If the user explicitly paged away from the initial anchor page before
        // ChaptersLoaded arrived, preserve the first visible chapter rather than the old ordinal.
        let paged = opened.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ListPageNext,
                frame_epoch: 1,
            },
        );
        assert_eq!(paged.touch_viewport_start, 22);
        let kept_paged = paged.apply_library_event(
            CTX,
            LibraryEvent::ChaptersLoaded {
                request_id: 2,
                book_id: paged.book_id,
                pages: 100,
                complete: true,
                chapters: 30,
                current_chapter: 12,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: subs,
                layout_stamp: None,
            },
        );
        assert_eq!(kept_paged.touch_viewport_start, 11);
    }

    #[test]
    fn row_is_book_accepts_newer_epoch_after_dropped_scanned_and_rejects_older() {
        let base = press(in_library(1, 3), Button::Confirm);
        let req = base.library_browse.request_id().expect("a move is out");
        assert_eq!(base.catalog_epoch, EPOCH);

        // An older epoch response is rejected and clears LibraryBrowse::Idle.
        let older = base.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: req,
                index: 1,
                catalog_epoch: EPOCH - 1,
            },
        );
        assert_eq!(older.view, AppView::Library);
        assert_eq!(older.catalog_epoch, EPOCH);
        assert!(older.library_browse.is_idle());

        // An unmatched request_id response never mutates catalog_epoch or opens.
        let unmatched = base.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: req.wrapping_add(1),
                index: 1,
                catalog_epoch: EPOCH + 5,
            },
        );
        assert_eq!(unmatched.view, AppView::Library);
        assert_eq!(unmatched.catalog_epoch, EPOCH);
        assert_eq!(unmatched.library_browse, base.library_browse);

        // A matching newer epoch response (when `Scanned` was dropped) adopts
        // the authoritative epoch and opens the selected book cleanly.
        #[cfg(feature = "touch-ui")]
        let mut touch_base = base;
        #[cfg(feature = "touch-ui")]
        {
            touch_base.input_model = UiInputModel::TouchFirst;
            touch_base.library_return_origin = ReturnOrigin::Reading;
        }
        #[cfg(not(feature = "touch-ui"))]
        let touch_base = base;

        let newer = touch_base.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: req,
                index: 2,
                catalog_epoch: EPOCH + 3,
            },
        );
        assert_eq!(newer.view, AppView::Reading);
        assert_eq!(newer.book_id, ReaderSource::sd(2).book_id());
        assert_eq!(newer.catalog_epoch, EPOCH + 3);
        assert!(newer.library_browse.is_idle());
        #[cfg(feature = "touch-ui")]
        {
            assert_eq!(newer.active_book_epoch, Some(EPOCH + 3));
            assert_eq!(newer.library_return_origin, ReturnOrigin::Home);
        }

        // Wraparound across u32::MAX -> 0 is treated as forward progress.
        let mut wrap_base = in_library(1, 3);
        wrap_base.catalog_epoch = u32::MAX;
        wrap_base.library_browse = LibraryBrowse::Choosing {
            index: 1,
            request_id: 42,
            browse_epoch: EPOCH,
            rescanning: false,
        };
        let wrapped = wrap_base.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 42,
                index: 0,
                catalog_epoch: 0,
            },
        );
        assert_eq!(wrapped.view, AppView::Reading);
        assert_eq!(wrapped.catalog_epoch, 0);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_first_home_continue_return_origin_and_transitional_reading_contracts() {
        assert!(core::mem::size_of::<touch::UiAction>() <= 4);
        assert!(core::mem::size_of::<InputEvent>() <= 8);

        let mut guide = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        assert_eq!(guide.touch_home_continue(), TouchHomeContinue::OpenGuide);
        guide.library_count = 3;
        assert_eq!(
            guide.touch_home_continue(),
            TouchHomeContinue::ChooseFromLibrary
        );
        guide.library_count = 0;
        guide.unreadable_book = Some(guide.book_id);
        assert_eq!(guide.touch_home_continue(), TouchHomeContinue::Unavailable);

        let mut sd = reading(0, 1, 10).with_input_model(UiInputModel::TouchFirst);
        sd.view = AppView::Home;
        assert_eq!(sd.touch_home_continue(), TouchHomeContinue::ResumeBook);
        sd.unreadable_book = Some(sd.book_id);
        assert_eq!(sd.touch_home_continue(), TouchHomeContinue::RetryBook);
        sd.library_count = 0;
        assert_eq!(sd.touch_home_continue(), TouchHomeContinue::RetryBook);
        sd.active_book_epoch = None;
        assert_eq!(sd.touch_home_continue(), TouchHomeContinue::Unavailable);
        sd.unreadable_book = None;
        sd.active_book_epoch = None;
        assert_eq!(sd.touch_home_continue(), TouchHomeContinue::OpenGuide);
        sd.library_count = 2;
        assert_eq!(
            sd.touch_home_continue(),
            TouchHomeContinue::ChooseFromLibrary
        );

        // Return origin metadata reflects effective Reading vs Home and folder depth.
        let mut reading_sd = reading(0, 1, 10).with_input_model(UiInputModel::TouchFirst);
        let lib_from_reading = reading_sd.open_touch_view(CTX, AppView::Library);
        let lib_req = lib_from_reading.render_request(RenderKind::Page);
        assert_eq!(lib_req.return_origin, ReturnOrigin::Reading);
        assert!(!lib_req.touch_library_in_folder);
        let mut in_folder = lib_from_reading;
        in_folder.library_depth = 1;
        assert!(
            in_folder
                .render_request(RenderKind::Page)
                .touch_library_in_folder
        );
        in_folder.catalog_epoch = in_folder.catalog_epoch.wrapping_add(1);
        assert_eq!(
            in_folder.render_request(RenderKind::Page).return_origin,
            ReturnOrigin::Home
        );

        // TouchHub opens on both portrait and landscape; BezelSheet is rejected.
        // Physical PageNext/PagePrevious and touch PageNext/PagePrev dismiss TouchHub AND turn one page.
        reading_sd.orientation = DisplayOrientation::LandscapeButtonsBottom;
        assert_eq!(
            reading_sd
                .apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::BezelSheet),
                        frame_epoch: 1,
                    },
                )
                .reading_overlay,
            ReadingOverlay::None
        );
        let overlay_open = reading_sd.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                frame_epoch: 1,
            },
        );
        assert_eq!(overlay_open.reading_overlay, ReadingOverlay::TouchHub);
        let turned = overlay_open.apply_input(CTX, InputEvent::button(Button::PageNext));
        assert_eq!(turned.reading_overlay, ReadingOverlay::None);
        assert_eq!(turned.page, 11);
        for (action, expected_page) in [
            (touch::UiAction::PageNext, 11),
            (touch::UiAction::PagePrev, 9),
        ] {
            let turned = overlay_open.apply_input(
                CTX,
                InputEvent::Touch {
                    action,
                    frame_epoch: 1,
                },
            );
            assert_eq!(turned.reading_overlay, ReadingOverlay::None);
            assert_eq!(turned.page, expected_page);
        }

        // BezelKeys rejects TouchHub and TouchTypeSheet.
        let mut bezel_portrait = reading(0, 1, 10);
        bezel_portrait.orientation = DisplayOrientation::PortraitButtonsLeft;
        for disallowed in [ReadingOverlay::TouchHub, ReadingOverlay::TouchTypeSheet] {
            assert_eq!(
                bezel_portrait
                    .apply_input(
                        CTX,
                        InputEvent::Touch {
                            action: touch::UiAction::OpenReadingOverlay(disallowed),
                            frame_epoch: 1,
                        },
                    )
                    .reading_overlay,
                ReadingOverlay::None
            );
        }

        // PortraitButtonsRight cannot be selected through SetSetting.
        let settings = reading_sd.open_touch_view(CTX, AppView::Settings);
        let rejected = settings.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::Orientation,
                    value: SettingValue::Orientation(DisplayOrientation::PortraitButtonsRight),
                },
                frame_epoch: 1,
            },
        );
        assert_eq!(rejected.orientation, settings.orientation);

        // No-op inputs with changed battery_percent / last_button owe zero renders.
        let mut home = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        home.battery_percent = 80;
        let ignored = home.apply_input(
            CTX,
            InputEvent::Sample {
                button: Some(Button::Confirm),
                battery_percent: 79,
            },
        );
        assert!(!touch_first_input_owes_render(&home, &ignored, false, true));
        assert!(touch_first_input_owes_render(&home, &ignored, false, false));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_hub_chapter_steps_emit_jump_chapter_without_wrap_and_preserve_staging_gates() {
        let mut sd = reading(0, 1, 12).with_input_model(UiInputModel::TouchFirst);
        sd.sd_page_count = 100;
        sd.sd_total_pages = 100;
        sd.sd_chapter_count = 5;
        sd.sd_chapter_pages[..5].copy_from_slice(&[0, 10, 20, 30, 40]);
        // Chapter 2 is a subsection of chapter 1, even when chapters_expanded is None.
        sd.sd_chapter_subsections[0] = 0b00100;
        sd.chapters_expanded = None;

        // ChapterPrev/ChapterNext do nothing outside TouchHub.
        assert_eq!(
            sd.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::ChapterNext,
                    frame_epoch: 1,
                },
            ),
            sd
        );

        let hub = sd.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                frame_epoch: 1,
            },
        );
        assert_eq!(hub.reading_overlay, ReadingOverlay::TouchHub);
        assert!(hub
            .render_request(RenderKind::Page)
            .reading_page_key()
            .is_none());
        assert_eq!(hub.next_page_request(CTX), None);
        let caps = hub.touch_reading_hub_caps();
        assert!(caps.can_prev_chapter());
        assert!(caps.can_next_chapter());
        assert!(caps.chapter_count_known());
        assert!(!caps.place_pending());

        // Forward step enters subsection chapter 2 in document order and emits JumpChapter.
        let next_ch = hub.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ChapterNext,
                frame_epoch: 1,
            },
        );
        assert_eq!(next_ch.reading_overlay, ReadingOverlay::None);
        assert_eq!(next_ch.chapter, 2);
        assert_eq!(next_ch.page, 20);
        let jump_cmd = storage_command_for_transition(&hub, &next_ch, 55);
        assert!(matches!(
            jump_cmd,
            Some(StorageCommand::JumpChapter {
                request_id: 55,
                book_id,
                chapter: 2,
                origin_chapter: 1,
                origin_page: 12,
                catalog_epoch: Some(0),
                ..
            }) if book_id == sd.book_id
        ));
        assert!(!progress_owed(&hub, &next_ch, jump_cmd.as_ref()));
        let hold = open_hold(jump_cmd.as_ref().unwrap(), &hub);
        assert_eq!(hold.opening_book, Some(sd.book_id));
        assert_eq!(hold.opening_request_tag, Some(loaded_request_tag(55)));
        assert_eq!(hold.kind, Some(OpenHoldKind::JumpChapter));
        assert_eq!(
            hold.rollback
                .map(|r| (r.reading_overlay, r.chapter, r.page)),
            Some((ReadingOverlay::TouchHub, 1, 12))
        );

        // Ordinary cross-chapter page turn still emits ExtendSection, NOT JumpChapter.
        let mut at_boundary = sd;
        at_boundary.page = 19;
        at_boundary.chapter = 1;
        let turned_into_ch2 = at_boundary.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::PageNext,
                frame_epoch: 1,
            },
        );
        assert_eq!(turned_into_ch2.chapter, 2);
        assert!(matches!(
            storage_command_for_transition(&at_boundary, &turned_into_ch2, 56),
            Some(StorageCommand::ExtendSection { .. })
        ));

        // Boundary chapter 0 -> ChapterPrev is a no-op keeping TouchHub open (0 renders).
        let mut at_first = sd;
        at_first.chapter = 0;
        at_first.page = 0;
        at_first.reading_overlay = ReadingOverlay::TouchHub;
        assert!(!at_first.touch_reading_hub_caps().can_prev_chapter());
        assert!(at_first.touch_reading_hub_caps().can_next_chapter());
        let stay_first = at_first.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ChapterPrev,
                frame_epoch: 1,
            },
        );
        assert_eq!(stay_first, at_first);
        assert!(!touch_first_input_owes_render(
            &at_first,
            &stay_first,
            false,
            true
        ));

        // Boundary last chapter -> ChapterNext is a no-op keeping TouchHub open (no wrap!).
        let mut at_last = sd;
        at_last.chapter = 4;
        at_last.page = 40;
        at_last.reading_overlay = ReadingOverlay::TouchHub;
        assert!(at_last.touch_reading_hub_caps().can_prev_chapter());
        assert!(!at_last.touch_reading_hub_caps().can_next_chapter());
        let stay_last = at_last.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ChapterNext,
                frame_epoch: 1,
            },
        );
        assert_eq!(stay_last, at_last);

        // PagePrev at page 0 on bare Reading is a no-op (0 renders), whereas from TouchHub it dismisses (1 render).
        let mut bare_zero = sd;
        bare_zero.chapter = 0;
        bare_zero.page = 0;
        let bare_prev = bare_zero.apply_input(CTX, InputEvent::button(Button::PagePrevious));
        assert!(!touch_first_input_owes_render(
            &bare_zero, &bare_prev, false, true
        ));
        let mut hub_zero = bare_zero;
        hub_zero.reading_overlay = ReadingOverlay::TouchHub;
        let hub_prev = hub_zero.apply_input(CTX, InputEvent::button(Button::PagePrevious));
        assert_eq!(hub_prev.reading_overlay, ReadingOverlay::None);
        assert_eq!(hub_prev.page, 0);
        assert!(touch_first_input_owes_render(
            &hub_zero, &hub_prev, false, true
        ));

        // Pending place blocks chapter steps and disables hub chapter caps until settled;
        // a deliberate page turn cancels touch_place_pending.
        let mut provisional = hub;
        provisional.touch_place_pending = true;
        let p_caps = provisional.touch_reading_hub_caps();
        assert!(!p_caps.can_prev_chapter());
        assert!(!p_caps.can_next_chapter());
        assert!(p_caps.place_pending());
        assert_eq!(
            provisional.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::ChapterNext,
                    frame_epoch: 1,
                },
            ),
            provisional
        );
        let turned_away = provisional.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::PageNext,
                frame_epoch: 1,
            },
        );
        assert_eq!(turned_away.page, 13);
        assert!(!turned_away.touch_place_pending);

        // Built-in guide chapter step updates chapter without emitting any SD command,
        // clears any leftover SD `touch_place_pending`, and disables next on the last chapter.
        let mut guide = ReaderState::boot().with_input_model(UiInputModel::TouchFirst);
        guide.view = AppView::Reading;
        guide.reading_overlay = ReadingOverlay::TouchHub;
        guide.touch_place_pending = true;
        assert!(guide.touch_reading_hub_caps().can_next_chapter());
        assert!(!guide.touch_reading_hub_caps().place_pending());
        let guide_next = guide.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::ChapterNext,
                frame_epoch: 1,
            },
        );
        assert_eq!(guide_next.chapter, 1);
        assert_eq!(guide_next.builtin_chapter_count, 3);
        assert!(!guide_next.touch_place_pending);
        assert_eq!(guide_next.reading_overlay, ReadingOverlay::None);
        assert_eq!(
            storage_command_for_transition(&guide, &guide_next, 99),
            None
        );
        let mut guide_last = guide_next;
        guide_last.chapter = 2;
        guide_last.reading_overlay = ReadingOverlay::TouchHub;
        assert!(guide_last.touch_reading_hub_caps().can_prev_chapter());
        assert!(!guide_last.touch_reading_hub_caps().can_next_chapter());

        // JumpChapter supersedes a parked ExtendSection for the same book.
        let mut parked = ParkedStorage::new();
        let ext = extend_section_command(&sd, 0, 10);
        let jmp = jump_cmd.unwrap();
        assert_eq!(parked.dispatch(ext, full_channel), StorageDispatch::Parked);
        assert_eq!(parked.dispatch(jmp, full_channel), StorageDispatch::Parked);
        assert_eq!(parked.len(), 1);
        assert!(matches!(
            parked.pop_front(),
            Some(StorageCommand::JumpChapter { request_id: 55, .. })
        ));

        // Loading plate clears any reading_overlay from last_request.
        let mut planner = RefreshPlanner::new();
        planner.record_render(hub.render_request(RenderKind::Page), RefreshMode::Fast);
        let plate = planner
            .reading_plate_frame(sd.book_id, 12, sd.type_settings())
            .unwrap();
        assert_eq!(plate.reading_overlay, ReadingOverlay::None);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_type_sheet_entry_hold_pending_fence_and_recovery_contracts() {
        // TouchTypeSheet requires TouchHub AND a usable reading surface.
        let mut sd_hub = reading(0, 2, 12).with_input_model(UiInputModel::TouchFirst);
        sd_hub.reading_overlay = ReadingOverlay::TouchHub;
        assert!(sd_hub.touch_reading_hub_caps().reading_surface_usable());
        assert_eq!(
            sd_hub
                .apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
                        frame_epoch: 1,
                    },
                )
                .reading_overlay,
            ReadingOverlay::TouchTypeSheet
        );

        // Unusable conditions reject TouchTypeSheet entry.
        let bare = ReaderState {
            reading_overlay: ReadingOverlay::None,
            ..sd_hub
        };
        assert_eq!(
            bare.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
                    frame_epoch: 1,
                },
            )
            .reading_overlay,
            ReadingOverlay::None
        );

        let mut missing_epoch = sd_hub;
        missing_epoch.active_book_epoch = None;
        let mut stale_epoch = sd_hub;
        stale_epoch.catalog_epoch = stale_epoch.catalog_epoch.wrapping_add(1);
        let mut unreadable = sd_hub;
        unreadable.unreadable_book = Some(unreadable.book_id);
        let mut place_pending = sd_hub;
        place_pending.touch_place_pending = true;
        let mut read_pending = sd_hub;
        read_pending.read_request_pending = true;
        let mut relayout_pending = sd_hub;
        relayout_pending.touch_relayout_pending = true;
        for stale in [missing_epoch, stale_epoch] {
            assert!(!stale.touch_reading_hub_caps().reading_surface_usable());
            let after = stale.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
                    frame_epoch: 1,
                },
            );
            assert_ne!(after.reading_overlay, ReadingOverlay::TouchTypeSheet);
            assert_eq!(after.view, AppView::Library);
        }
        for blocked in [unreadable, place_pending, read_pending, relayout_pending] {
            assert!(!blocked.touch_reading_hub_caps().reading_surface_usable());
            assert_eq!(
                blocked
                    .apply_input(
                        CTX,
                        InputEvent::Touch {
                            action: touch::UiAction::OpenReadingOverlay(
                                ReadingOverlay::TouchTypeSheet
                            ),
                            frame_epoch: 1,
                        },
                    )
                    .reading_overlay,
                ReadingOverlay::TouchHub
            );
        }

        // open_hold classifies in-place TouchTypeSheet resolve_place OpenBook as TypeRelayout,
        // while ordinary OpenBook (from Library/Home/Settings return) remains OpenBook.
        let mut sheet = sd_hub;
        sheet.reading_overlay = ReadingOverlay::TouchTypeSheet;
        sheet.stamp_page_layout();
        let closed = sheet.apply_input(CTX, InputEvent::button(Button::Back));
        assert_eq!(closed.view, AppView::Reading);
        assert_eq!(closed.reading_overlay, ReadingOverlay::None);
        let resized = choose_type(
            sheet,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        let relayout_cmd = storage_command_for_transition(&sheet, &resized, 33).unwrap();
        let relayout_hold = open_hold(&relayout_cmd, &sheet);
        assert_eq!(relayout_hold.kind, Some(OpenHoldKind::TypeRelayout));

        let mut from_home = sd_hub;
        from_home.view = AppView::Home;
        from_home.reading_overlay = ReadingOverlay::None;
        let resumed = from_home.open_touch_view(CTX, AppView::Reading);
        let resume_cmd = storage_command_for_transition(&from_home, &resumed, 34).unwrap();
        assert_eq!(
            open_hold(&resume_cmd, &from_home).kind,
            Some(OpenHoldKind::OpenBook)
        );

        // touch_relayout_pending sets RELAYOUT_PENDING bit 5 without changing RenderRequest size,
        // blocks edits/Settings/turns/edge slides/staging even when each action's hosting surface
        // would normally accept it, and keeps HomeTap/Back from leaving the page while pending.
        let mut bare_light = resized.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::DismissReadingOverlay,
                frame_epoch: 1,
            },
        );
        bare_light.frontlight_available = true;
        let p0 = bare_light.page;
        assert!(bare_light.touch_edge_slide_eligible());
        assert!(bare_light.next_page_request(CTX).is_some());
        assert_eq!(
            bare_light
                .apply_input(CTX, InputEvent::button(Button::PageNext))
                .page,
            p0 + 1
        );
        bare_light.set_touch_relayout_pending(true);
        assert!(!bare_light.touch_edge_slide_eligible());
        assert_eq!(bare_light.next_page_request(CTX), None);
        assert_eq!(
            bare_light
                .apply_input(CTX, InputEvent::button(Button::PageNext))
                .page,
            p0
        );

        bare_light.set_touch_relayout_pending(false);
        let mut hub_open = bare_light.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                frame_epoch: 1,
            },
        );
        let ch0 = hub_open.chapter;
        assert_eq!(
            hub_open
                .apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::ChapterNext,
                        frame_epoch: 1,
                    },
                )
                .chapter,
            ch0 + 1
        );
        hub_open.set_touch_relayout_pending(true);
        assert_eq!(
            hub_open
                .apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::ChapterNext,
                        frame_epoch: 1,
                    },
                )
                .chapter,
            ch0
        );

        let mut pending = resized;
        pending.set_touch_relayout_pending(true);
        let pending_caps = pending.touch_reading_hub_caps();
        assert!(pending_caps.relayout_pending());
        assert!(!pending_caps.reading_surface_usable());
        assert_eq!(
            pending.render_request(RenderKind::Page).touch_reading_hub,
            pending_caps
        );
        assert!(!pending.touch_edge_slide_eligible());
        assert_eq!(pending.next_page_request(CTX), None);
        assert!(!pending.can_adjust_touch_setting(SettingKey::FontSize));

        let no_edit = pending.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::SetSetting {
                    key: SettingKey::Alignment,
                    value: SettingValue::Alignment(Alignment::Left),
                },
                frame_epoch: 1,
            },
        );
        assert_eq!(no_edit.alignment, pending.alignment);
        let no_settings = pending.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 1,
            },
        );
        assert_eq!(no_settings.view, AppView::Reading);
        let no_hub = pending.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
                frame_epoch: 1,
            },
        );
        assert_eq!(no_hub.reading_overlay, ReadingOverlay::None);

        for action in [
            InputEvent::Touch {
                action: touch::UiAction::DismissReadingOverlay,
                frame_epoch: 1,
            },
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 1,
            },
            InputEvent::home_tap(50),
            InputEvent::Touch {
                action: touch::UiAction::Home,
                frame_epoch: 1,
            },
        ] {
            let after = pending.apply_input(CTX, action);
            assert_eq!(after.view, AppView::Reading);
            assert_eq!(after.reading_overlay, ReadingOverlay::None);
            assert!(after.touch_relayout_pending);
            assert_eq!(after.next_page_request(CTX), None);
        }

        // Settings opened from TouchTypeSheet sets settings_return_origin = Reading and returns to bare Reading.
        let settings = sheet.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::OpenView(AppView::Settings),
                frame_epoch: 1,
            },
        );
        assert_eq!(settings.view, AppView::Settings);
        assert_eq!(settings.settings_return_origin, ReturnOrigin::Reading);
        assert_eq!(settings.reading_overlay, ReadingOverlay::None);
        let returned_from_settings = settings.apply_input(
            CTX,
            InputEvent::Touch {
                action: touch::UiAction::Back,
                frame_epoch: 2,
            },
        );
        assert_eq!(returned_from_settings.view, AppView::Reading);
        assert_eq!(returned_from_settings.reading_overlay, ReadingOverlay::None);

        // Pending flag clears cleanly across failure, unreadable, stale invalidation, model switch, and restore.
        let rb = sheet.open_rollback();
        assert!(!pending.restore_after_failed_open(rb).touch_relayout_pending);
        let mut unreadable_relayout = pending;
        unreadable_relayout.recover_unreadable_relayout(CTX, rb);
        assert!(!unreadable_relayout.touch_relayout_pending);
        let mut invalidated = pending;
        invalidated.invalidate_stale_reading_session(CTX);
        assert!(!invalidated.touch_relayout_pending);
        assert!(
            !pending
                .with_input_model(UiInputModel::BezelKeys)
                .touch_relayout_pending
        );
        let unreadable_ev = pending.apply_library_event(
            CTX,
            LibraryEvent::BookOpenUnreadable {
                book_id: pending.book_id,
                request_tag: 0,
            },
        );
        assert!(!unreadable_ev.touch_relayout_pending);
        let mut choosing = pending;
        choosing.view = AppView::Library;
        choosing.library_browse = LibraryBrowse::Choosing {
            index: 0,
            request_id: 91,
            browse_epoch: choosing.library_browse_epoch,
            rescanning: false,
        };
        let row_is_book = choosing.apply_library_event(
            CTX,
            LibraryEvent::RowIsBook {
                request_id: 91,
                index: 0,
                catalog_epoch: choosing.catalog_epoch,
            },
        );
        assert!(!row_is_book.touch_relayout_pending);
        let restored = pending.apply_library_event(
            CTX,
            LibraryEvent::Restored {
                book_id: pending.book_id,
                catalog_epoch: pending.catalog_epoch,
                chapter: 0,
                page: 0,
                page_count: 100,
                reading_orientation: pending.orientation as u8,
                refresh_policy: pending.refresh_policy as u8,
                font_size: pending.font_size as u8,
                line_spacing: pending.line_spacing as u8,
                font_weight: pending.font_weight as u8,
                font_family: pending.font_family as u8,
                front_buttons: pending.front_buttons as u8,
                alignment: pending.alignment as u8,
                image_mode: pending.image_mode as u8,
                margins: 0,
                clock_format: 0,
            },
        );
        assert!(!restored.touch_relayout_pending);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_settings_from_type_sheet_lands_on_refresh_page() {
        assert_eq!(
            touch_settings_row_for_key(SettingKey::RefreshPolicy, false),
            Some(5)
        );
        assert_eq!(
            touch_settings_row_for_key(SettingKey::RefreshPolicy, true),
            Some(5)
        );
        assert_eq!(
            touch_settings_row_for_key(SettingKey::FrontButtons, true),
            None
        );
        assert_eq!(
            touch_settings_row_for_key(SettingKey::FrontlightBrightness, false),
            None
        );
        assert_eq!(
            touch_settings_row_for_key(SettingKey::FrontlightBrightness, true),
            Some(8)
        );
        assert_eq!(
            touch_settings_page_start_for_key(
                SettingKey::RefreshPolicy,
                false,
                WallClock::ABSENT,
                false
            ),
            5
        );
        assert_eq!(
            touch_settings_page_start_for_key(
                SettingKey::RefreshPolicy,
                true,
                WallClock::ABSENT,
                false
            ),
            5
        );
        assert_eq!(
            touch_settings_page_start_for_key(
                SettingKey::RefreshPolicy,
                true,
                WallClock::ABSENT,
                true
            ),
            0
        );
        assert_eq!(
            touch_settings_page_start_for_key(
                SettingKey::FrontButtons,
                true,
                WallClock::ABSENT,
                false
            ),
            0
        );
        assert_eq!(
            touch_settings_page_start_for_key(
                SettingKey::FrontlightBrightness,
                false,
                WallClock::ABSENT,
                false
            ),
            0
        );
        assert_eq!(
            touch_settings_page_start_for_key(
                SettingKey::FrontlightBrightness,
                true,
                WallClock::ABSENT,
                false
            ),
            5
        );
        assert_eq!(
            touch_settings_page_start_for_key(
                SettingKey::FrontlightBrightness,
                true,
                WallClock::ABSENT,
                true
            ),
            0
        );

        for orientation in [
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
            DisplayOrientation::PortraitButtonsLeft,
        ] {
            for frontlight_available in [false, true] {
                let mut home = ReaderState::boot()
                    .with_input_model(UiInputModel::TouchFirst)
                    .with_frontlight_available(frontlight_available);
                home.orientation = orientation;
                let from_home = home.apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::OpenView(AppView::Settings),
                        frame_epoch: 1,
                    },
                );
                assert_eq!(from_home.view, AppView::Settings);
                assert_eq!(from_home.touch_viewport_start, 0);
                assert_eq!(from_home.settings_return_origin, ReturnOrigin::Home);

                let mut reading = home;
                reading.view = AppView::Reading;
                reading.book_id = FIRST_SD_BOOK_ID;
                reading.active_book_epoch = Some(reading.catalog_epoch);
                reading.sd_page_count = 20;
                reading.sd_total_pages = 20;
                reading.sd_chapter_count = 3;
                reading.chapter = 1;
                reading.page = 7;
                reading.reading_overlay = ReadingOverlay::TouchTypeSheet;

                let from_type = reading.apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::OpenView(AppView::Settings),
                        frame_epoch: 1,
                    },
                );
                let expected_start = if is_portrait(orientation) { 0 } else { 5 };
                assert_eq!(from_type.view, AppView::Settings);
                assert_eq!(from_type.settings_return_origin, ReturnOrigin::Reading);
                assert_eq!(from_type.reading_overlay, ReadingOverlay::None);
                assert_eq!(from_type.touch_viewport_start, expected_start);

                if !is_portrait(orientation) {
                    let page_one = from_type.apply_input(
                        CTX,
                        InputEvent::Touch {
                            action: touch::UiAction::ListPagePrev,
                            frame_epoch: 2,
                        },
                    );
                    assert_eq!(page_one.touch_viewport_start, 0);
                    let page_two = page_one.apply_input(
                        CTX,
                        InputEvent::Touch {
                            action: touch::UiAction::ListPageNext,
                            frame_epoch: 3,
                        },
                    );
                    assert_eq!(page_two.touch_viewport_start, 5);
                }

                let back_to_book = from_type.apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::Back,
                        frame_epoch: 4,
                    },
                );
                assert_eq!(back_to_book.view, AppView::Reading);
                assert_eq!(back_to_book.reading_overlay, ReadingOverlay::None);
                assert_eq!(back_to_book.chapter, 1);
                assert_eq!(back_to_book.page, 7);
            }
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn touch_settings_orientation_keeps_orientation_row_visible() {
        for frontlight_available in [false, true] {
            let mut settings = ReaderState::boot()
                .with_input_model(UiInputModel::TouchFirst)
                .with_frontlight_available(frontlight_available);
            settings.view = AppView::Settings;
            assert_eq!(settings.touch_viewport_start, 0);

            // PortraitButtonsLeft -> LandscapeButtonsTop in one step lands on Orientation's page (5).
            let landscape_top = settings.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::SetSetting {
                        key: SettingKey::Orientation,
                        value: SettingValue::Orientation(DisplayOrientation::LandscapeButtonsTop),
                    },
                    frame_epoch: 1,
                },
            );
            assert_eq!(
                landscape_top.orientation,
                DisplayOrientation::LandscapeButtonsTop
            );
            assert_eq!(landscape_top.touch_viewport_start, 5);

            // LandscapeButtonsTop -> LandscapeButtonsBottom stays on page 2 (5).
            let landscape_bottom = landscape_top.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::SetSetting {
                        key: SettingKey::Orientation,
                        value: SettingValue::Orientation(
                            DisplayOrientation::LandscapeButtonsBottom,
                        ),
                    },
                    frame_epoch: 2,
                },
            );
            assert_eq!(
                landscape_bottom.orientation,
                DisplayOrientation::LandscapeButtonsBottom
            );
            assert_eq!(landscape_bottom.touch_viewport_start, 5);

            // LandscapeButtonsBottom -> PortraitButtonsLeft returns to page 1 (0).
            let portrait = landscape_bottom.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::SetSetting {
                        key: SettingKey::Orientation,
                        value: SettingValue::Orientation(DisplayOrientation::PortraitButtonsLeft),
                    },
                    frame_epoch: 3,
                },
            );
            assert_eq!(
                portrait.orientation,
                DisplayOrientation::PortraitButtonsLeft
            );
            assert_eq!(portrait.touch_viewport_start, 0);

            // Restored 4th hold (PortraitButtonsRight) cannot be selected, and rotates cleanly
            // in one tap to either landscape hold while keeping Orientation visible on page 2.
            let mut fourth = settings;
            fourth.orientation = DisplayOrientation::PortraitButtonsRight;
            let unchanged = fourth.apply_input(
                CTX,
                InputEvent::Touch {
                    action: touch::UiAction::SetSetting {
                        key: SettingKey::Orientation,
                        value: SettingValue::Orientation(DisplayOrientation::PortraitButtonsRight),
                    },
                    frame_epoch: 4,
                },
            );
            assert_eq!(
                unchanged.orientation,
                DisplayOrientation::PortraitButtonsRight
            );
            assert_eq!(unchanged.touch_viewport_start, 0);

            for target in [
                DisplayOrientation::LandscapeButtonsBottom,
                DisplayOrientation::LandscapeButtonsTop,
            ] {
                let rotated = fourth.apply_input(
                    CTX,
                    InputEvent::Touch {
                        action: touch::UiAction::SetSetting {
                            key: SettingKey::Orientation,
                            value: SettingValue::Orientation(target),
                        },
                        frame_epoch: 5,
                    },
                );
                assert_eq!(rotated.orientation, target);
                assert_eq!(rotated.touch_viewport_start, 5);
            }
        }
    }

    fn loaded_with_stamp(
        book_id: u32,
        pages: u32,
        complete: bool,
        current_chapter: u16,
        position: Option<u32>,
        layout_stamp: Option<LayoutStamp>,
    ) -> LibraryEvent {
        LibraryEvent::Loaded {
            book_id,
            pages,
            complete,
            chapters: 4,
            current_chapter,
            chapter_pages: [0; MAX_SD_CHAPTERS],
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position,
            text_replaced: true,
            request_tag: 0,
            layout_stamp,
            #[cfg(feature = "touch-ui")]
            place_pending: false,
            #[cfg(feature = "touch-ui")]
            jump_landing: JumpLanding::Chosen,
        }
    }

    #[test]
    fn layout_stamp_round_trips_every_setting_combination() {
        extern crate std;
        let mut seen = std::collections::BTreeSet::new();
        let last_pack = FontFamily::Custom as u8 + display::font::MAX_FONT_PACKS;
        for (family, pack) in (0..last_pack).filter_map(display::font::typeface_from_u8) {
            for size in [FontSize::Small, FontSize::Medium, FontSize::Large] {
                for weight in [FontWeight::Normal, FontWeight::Heavy] {
                    for spacing in [
                        LineSpacing::Compact,
                        LineSpacing::Normal,
                        LineSpacing::Relaxed,
                    ] {
                        for alignment in [Alignment::Justified, Alignment::Left] {
                            for suppress_images in [false, true] {
                                for margins in [Margins::Narrow, Margins::Book, Margins::Wide] {
                                    for portrait in [false, true] {
                                        let settings = TypeSettings {
                                            size,
                                            spacing,
                                            weight,
                                            family,
                                            alignment,
                                            suppress_images,
                                            margins,
                                            pack,
                                        };
                                        let raw = layout_stamp_for(settings, portrait);
                                        assert_ne!(raw, u16::MAX);
                                        assert_eq!(stamped_typeface(raw), settings.typeface());
                                        assert!(seen.insert(raw), "{settings:?} shares a stamp");
                                        assert_eq!(
                                            LayoutStamp::for_settings(settings, portrait).raw(),
                                            raw
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn background_loaded_from_previous_layout_preserves_old_stamp_until_new_open_succeeds() {
        let book_id = ReaderSource::sd(0).book_id();
        let mut base = ReaderState::boot();
        base.view = AppView::Reading;
        base.book_id = book_id;
        let old_stamp =
            LayoutStamp::for_settings(base.type_settings(), is_portrait(base.orientation));
        base = base.apply_library_event(
            CTX,
            loaded_with_stamp(book_id, 200, false, 1, Some(120), Some(old_stamp)),
        );
        assert_eq!(base.page, 120);
        assert_eq!(base.page_layout, Some(old_stamp.raw()));

        // Change each repaginating setting in Settings (Margins, size, spacing, alignment).
        let changed_states = [
            ReaderState {
                margins: Margins::Book,
                view: AppView::Settings,
                ..base
            },
            ReaderState {
                font_size: FontSize::Large,
                view: AppView::Settings,
                ..base
            },
            ReaderState {
                line_spacing: LineSpacing::Relaxed,
                view: AppView::Settings,
                ..base
            },
            ReaderState {
                alignment: Alignment::Left,
                view: AppView::Settings,
                ..base
            },
        ];

        for state in changed_states {
            let new_stamp =
                LayoutStamp::for_settings(state.type_settings(), is_portrait(state.orientation));
            assert_ne!(old_stamp, new_stamp);

            // Background build finishing under the old layout updates bounds but keeps the old stamp.
            let after_bg = state.apply_library_event(
                CTX,
                loaded_with_stamp(book_id, 500, true, 1, None, Some(old_stamp)),
            );
            assert_eq!(after_bg.sd_page_count, 500);
            assert_eq!(after_bg.sd_total_pages, 500);
            assert_eq!(after_bg.page, 120);
            assert_eq!(after_bg.page_layout, Some(old_stamp.raw()));

            let StorageCommand::OpenBook { resolve_place, .. } =
                open_book_command(&after_bg, 0, 7, None, None, None)
            else {
                panic!("expected OpenBook");
            };
            assert!(
                resolve_place,
                "Continue must resolve the saved anchor after an old-layout background Loaded"
            );

            // Opening under the new layout stamps the new layout once it succeeds.
            let after_new_open = after_bg.apply_library_event(
                CTX,
                loaded_with_stamp(book_id, 540, true, 2, Some(145), Some(new_stamp)),
            );
            assert_eq!(after_new_open.page, 145);
            assert_eq!(after_new_open.sd_page_count, 540);
            assert_eq!(after_new_open.page_layout, Some(new_stamp.raw()));
            let StorageCommand::OpenBook { resolve_place, .. } =
                open_book_command(&after_new_open, 0, 8, None, None, None)
            else {
                panic!("expected OpenBook");
            };
            assert!(!resolve_place);
        }
    }

    #[test]
    fn same_layout_background_loaded_applies_counts_and_keeps_stamp() {
        let book_id = ReaderSource::sd(0).book_id();
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = book_id;
        let stamp =
            LayoutStamp::for_settings(state.type_settings(), is_portrait(state.orientation));
        state = state.apply_library_event(
            CTX,
            loaded_with_stamp(book_id, 180, false, 0, Some(40), Some(stamp)),
        );
        let updated = state.apply_library_event(
            CTX,
            loaded_with_stamp(book_id, 420, true, 0, None, Some(stamp)),
        );
        assert_eq!(updated.sd_page_count, 420);
        assert_eq!(updated.sd_total_pages, 420);
        assert_eq!(updated.page, 40);
        assert_eq!(updated.page_layout, Some(stamp.raw()));
    }

    #[test]
    fn stale_layout_loaded_after_new_open_is_ignored() {
        let book_id = ReaderSource::sd(0).book_id();
        let mut state = ReaderState::boot();
        let narrow_stamp =
            LayoutStamp::for_settings(state.type_settings(), is_portrait(state.orientation));
        state.margins = Margins::Book;
        state.view = AppView::Reading;
        state.book_id = book_id;
        let book_stamp =
            LayoutStamp::for_settings(state.type_settings(), is_portrait(state.orientation));
        state = state.apply_library_event(
            CTX,
            loaded_with_stamp(book_id, 540, true, 3, Some(145), Some(book_stamp)),
        );

        #[cfg_attr(not(feature = "touch-ui"), allow(unused_mut))]
        let mut stale = loaded_with_stamp(book_id, 500, true, 1, None, Some(narrow_stamp));
        #[cfg(feature = "touch-ui")]
        if let LibraryEvent::Loaded { place_pending, .. } = &mut stale {
            *place_pending = true;
        }
        let folded = state.apply_library_event(CTX, stale);
        assert_eq!(folded.page, 145);
        assert_eq!(folded.sd_page_count, 540);
        assert_eq!(folded.chapter, 3);
        assert_eq!(folded.page_layout, Some(book_stamp.raw()));
        #[cfg(feature = "touch-ui")]
        assert!(!folded.touch_place_pending);
    }

    #[test]
    fn chapters_loaded_from_previous_layout_preserves_old_stamp() {
        let book_id = ReaderSource::sd(0).book_id();
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = book_id;
        let narrow_stamp =
            LayoutStamp::for_settings(state.type_settings(), is_portrait(state.orientation));
        state = state.apply_library_event(
            CTX,
            loaded_with_stamp(book_id, 200, false, 1, Some(90), Some(narrow_stamp)),
        );
        state.margins = Margins::Book;
        state.view = AppView::Chapters;

        let folded = state.apply_library_event(
            CTX,
            LibraryEvent::ChaptersLoaded {
                request_id: 9,
                book_id,
                pages: 500,
                complete: true,
                chapters: 6,
                current_chapter: 1,
                chapter_pages: [0; MAX_SD_CHAPTERS],
                chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
                layout_stamp: Some(narrow_stamp),
            },
        );
        assert_eq!(folded.sd_page_count, 500);
        assert_eq!(folded.sd_total_pages, 500);
        assert_eq!(folded.page_layout, Some(narrow_stamp.raw()));
    }
}
