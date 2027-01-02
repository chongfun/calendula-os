#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub use app_core::LibraryMenu;
#[cfg(feature = "touch-ui")]
pub use app_core::{ClockFormat, UiInputModel, WallClock};
use app_core::{PortalPsk, PortalSsid, ShelfAddress};

pub mod app_render;
#[cfg(feature = "touch-ui")]
pub mod chapter_ticks;
pub mod custom_font;
#[cfg(feature = "touch-ui")]
pub mod hit_map {
    pub use app_core::touch::{
        HitMap, HitResult, HitTarget, SwipePolicy, TouchModal, UiAction, MAX_HIT_TARGETS,
    };
}
pub mod icons;
pub mod join_qr;
pub mod layout;
pub mod reading;
pub mod render;
#[cfg(feature = "touch-ui")]
pub mod touch_render;
#[cfg(feature = "touch-ui")]
pub mod type_sample;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiView {
    Home,
    Library,
    Chapters,
    Wireless,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiOrientation {
    LandscapeButtonsBottom,
    LandscapeButtonsTop,
    PortraitButtonsLeft,
    PortraitButtonsRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiRefreshPolicy {
    FastOnly,
    FullOnWake,
    FullEveryTen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiImageMode {
    #[default]
    Display,
    Placeholder,
    Suppress,
}

/// Wireless screen lifecycle, mirrored from app-core so the renderer stays
/// decoupled from reducer types the way UiView mirrors AppView.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiSyncStatus {
    NotConfigured,
    Idle,
    ForgetPending,
    Starting,
    StartingHotspot,
    Connecting,
    Connected([u8; 4]),
    /// The onboarding hotspot is up; carries the session's WPA2 PSK
    /// for the join QR and manual-join text. Carried as [`PortalPsk`]
    /// rather than raw bytes so its redacted `Debug` keeps the live
    /// password out of any formatted UI state.
    PortalUp(PortalPsk, PortalSsid),
    HotspotUp(PortalPsk, PortalSsid),
    Serving(ShelfAddress),
    FirmwareReady(app_core::FirmwareVersion),
    InstallingFirmware,
    ServingError {
        reason: &'static str,
        hints: [&'static str; 2],
        retry_restart: bool,
    },
    CredentialsSaved,
    Error {
        reason: &'static str,
        retryable: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiLibraryStatus {
    NotScanned,
    Scanning,
    Ready,
    Empty,
    Error,
}

impl UiLibraryStatus {
    /// Fenced rows are awaiting a relist, not evidence of an empty library.
    pub const fn while_relisting(self, pending: bool) -> Self {
        if pending && matches!(self, Self::Ready) {
            Self::Scanning
        } else {
            self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiBook<'a> {
    pub title: &'a str,
    pub author: &'a str,
    pub progress_permille: u16,
    /// Width and height of the book's cover thumbnail, when Home and the
    /// sleep screen leave a frame for one. The caller draws its pixels.
    pub cover: Option<(u16, u16)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiTocItem<'a> {
    pub title: &'a str,
    pub level: u8,
    /// 1-based book page the chapter starts on; 0 when unknown.
    pub page: u32,
    pub has_subsections: bool,
    pub expanded: bool,
    pub is_subsection: bool,
    pub chapter: u16,
}

impl<'a> UiTocItem<'a> {
    /// Whether this chapter item is shown in the Contents view.
    /// Root chapters (not subsections) are always visible; subsections
    /// appear only when their parent chapter is expanded.
    pub const fn is_visible(&self) -> bool {
        !self.is_subsection || self.expanded
    }
}

/// One row of the Library list: a book to open, or a folder to go into.
///
/// The kind is drawn as a mark on the name rather than as any difference in
/// weight or shade, because the panel is one bit deep and a reader with low
/// vision has only shape to go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiLibraryRow<'a> {
    /// The current title-sort label or physical folder name.
    pub name: &'a str,
    pub is_folder: bool,
    /// Bounded metadata from the same catalog row as this title. Empty
    /// fields mean unknown, and a folder never has these values.
    pub series: &'a str,
    /// The trailing portion of a longer EPUB title (middle omitted).
    pub title_suffix: &'a str,
    /// Saturated normalized title length; zero means not yet recorded.
    pub title_len: u8,
    pub volume: &'a str,
    /// The book's file name on the card, for Book details; empty when the
    /// row has none to show.
    pub file_name: &'a str,
    /// The book the reader has open, which the Library marks so the way
    /// back to it is findable in a long list. Always false for a folder.
    pub open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiShell<'a> {
    pub view: UiView,
    pub orientation: UiOrientation,
    /// The front page-turn pair sits left of back/confirm instead of right
    /// of it; the key rail's labels follow the buttons.
    pub front_pages_left: bool,
    pub refresh_policy: UiRefreshPolicy,
    pub font_size: display::font::FontSize,
    pub line_spacing: display::font::LineSpacing,
    pub font_weight: display::font::FontWeight,
    pub font_family: display::font::FontFamily,
    pub alignment: display::font::Alignment,
    pub margins: display::font::Margins,
    pub image_mode: UiImageMode,
    pub custom_font_name: &'a str,
    pub frontlight_available: bool,
    pub frontlight_brightness: u8,
    pub frontlight_warmth: u8,
    pub selection: u16,
    pub chapter: u16,
    /// The current chapter's title resolved over the whole book (past the
    /// resident `chapters` cap). When non-empty the colophon prefers it over
    /// `chapters[chapter]`; empty falls back to the list or a numeral.
    pub chapter_title: &'a str,
    pub page: u32,
    pub page_count: u32,
    pub battery_percent: u8,
    pub active_book: UiBook<'a>,
    pub library_status: UiLibraryStatus,
    /// The resident slice of the current folder's listing:
    /// `library_entries[i]` is row `library_window_start + i`, and rows are
    /// the folder's books followed by its folders. The folder is read from
    /// the card a page at a time, so this holds only the rows around the
    /// selection.
    pub library_entries: &'a [UiLibraryRow<'a>],
    pub library_window_start: u16,
    /// The folder being shown, or empty at the library root. Names the
    /// screen and decides whether Back goes up a level or leaves for Home,
    /// so the rail never promises the wrong one.
    pub library_folder: &'a str,
    /// Total book count across the whole catalog, independent of the resident
    /// window — drives the "x of N" footer and the scroll math.
    pub library_total: u16,
    /// The resident slice of the on-disk TOC the Contents page draws from:
    /// `chapters[i]` is the chapter at absolute index
    /// `chapters_window_start + i`. Long TOCs are windowed like the catalog.
    pub chapters: &'a [UiTocItem<'a>],
    pub chapters_window_start: u16,
    /// Full chapter count on disk, independent of the resident window.
    pub chapters_total: u16,
    /// Currently expanded chapter index, if any.
    pub chapters_expanded: Option<u16>,
    /// Bitmask of chapter subsection statuses across the whole book.
    pub chapter_subsections: &'a [u8],
    pub sync_status: UiSyncStatus,
    /// The saved Wi-Fi network's name; empty when none is saved. Names
    /// the network on the Wireless screen's idle and forget states.
    pub wifi_ssid: &'a str,
    /// The Library per-book actions sheet's progress on the selected row:
    /// the sheet overlays the list and takes the key rail; a picked action
    /// executes on that press, and the waiting and settled states show in
    /// the footer where the position line normally sits.
    pub library_menu: app_core::LibraryMenu,
    /// Whether a move through the folder tree is outstanding. The list is
    /// held still while it is, so the rail has to stop offering the presses
    /// that wait swallows.
    pub library_move_pending: bool,
    /// The move is a pick waiting on a rescan of the card; the footer says
    /// so in place of the position line.
    pub library_rescanning: bool,
    /// How far that rescan has got, once it has said.
    pub library_rescan_percent: Option<u8>,
    #[cfg(feature = "touch-ui")]
    pub input_model: UiInputModel,
    pub return_origin: app_core::ReturnOrigin,
    #[cfg(feature = "touch-ui")]
    pub touch_home_continue: app_core::TouchHomeContinue,
    #[cfg(feature = "touch-ui")]
    pub custom_font_available: bool,
    /// Which SD font pack `font_family` names under `Custom`, and how many
    /// the Typeface control steps through.
    #[cfg(feature = "touch-ui")]
    pub font_pack: u8,
    #[cfg(feature = "touch-ui")]
    pub font_pack_count: u8,
    #[cfg(feature = "touch-ui")]
    pub touch_library_in_folder: bool,
    #[cfg(feature = "touch-ui")]
    pub touch_viewport_start: u16,
    /// The board clock's reading for this frame; see [`app_core::WallClock`].
    #[cfg(feature = "touch-ui")]
    pub clock: app_core::WallClock,
    /// The time the Set clock screen is composing, in minutes past
    /// midnight. `Some` draws that screen in place of the Settings list.
    #[cfg(feature = "touch-ui")]
    pub clock_draft: Option<u16>,
    /// How this frame writes a time: 24-hour, or 12-hour with AM and PM.
    #[cfg(feature = "touch-ui")]
    pub clock_format: app_core::ClockFormat,
    /// Whether a portrait reading page raises the key sheet before Back and
    /// Confirm act. The key boards' Settings list shows it.
    pub key_sheet: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_psk_stays_redacted_in_ui_debug_output() {
        let psk = PortalPsk::EMULATOR_DEMO;
        let status = UiSyncStatus::PortalUp(psk, PortalSsid::EMULATOR_DEMO);
        let shell = UiShell {
            view: UiView::Wireless,
            orientation: UiOrientation::PortraitButtonsRight,
            front_pages_left: false,
            refresh_policy: UiRefreshPolicy::FullEveryTen,
            font_size: Default::default(),
            line_spacing: Default::default(),
            font_weight: Default::default(),
            font_family: Default::default(),
            alignment: Default::default(),
            margins: Default::default(),
            image_mode: Default::default(),
            custom_font_name: "",
            frontlight_available: false,
            frontlight_brightness: 0,
            frontlight_warmth: 0,
            selection: 0,
            chapter: 0,
            chapter_title: "",
            page: 1,
            page_count: 0,
            battery_percent: 100,
            active_book: UiBook {
                title: "",
                author: "",
                progress_permille: 0,
                cover: None,
            },
            library_status: UiLibraryStatus::NotScanned,
            library_entries: &[],
            library_window_start: 0,
            library_folder: "",
            library_total: 0,
            chapters: &[],
            chapters_window_start: 0,
            chapters_total: 0,
            chapters_expanded: None,
            chapter_subsections: &[],
            sync_status: status,
            wifi_ssid: "",
            library_menu: app_core::LibraryMenu::None,
            library_move_pending: false,
            library_rescanning: false,
            library_rescan_percent: None,
            #[cfg(feature = "touch-ui")]
            input_model: UiInputModel::BezelKeys,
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
            clock_draft: None,
            #[cfg(feature = "touch-ui")]
            clock_format: app_core::ClockFormat::TwentyFourHour,
            key_sheet: true,
        };
        for rendered in [format!("{status:?}"), format!("{shell:?}")] {
            assert!(
                !rendered.contains(psk.as_str()),
                "debug output leaks the live PSK: {rendered}"
            );
        }
    }
}
