#![forbid(unsafe_code)]

#[cfg(not(feature = "device-x3"))]
mod panel;
#[cfg(feature = "device-x3")]
#[path = "panel_uc8253.rs"]
mod panel;
mod panel_common;
mod render;
mod scenario;

use app_core::{
    touch::{
        EdgeSlideEffect, EdgeSlideEvent, EdgeSlideSession, GestureConfig, GestureEvent,
        RecognizerPhase, TouchPoint, TouchRecognizer, UiAction,
    },
    AppView, Button, InputEvent, LibraryEvent, ReaderSource, RefreshPlanner, StorageCommand,
    UiInputModel,
};
use display::fb::FbFrame;
#[cfg(feature = "gui")]
use display::{HEIGHT, WIDTH};
#[cfg(feature = "gui")]
use eframe::egui;
use panel::PanelModel;
#[cfg(feature = "gui")]
use render::framebuffer_to_color_image;
use render::{write_png, write_presented_png};
use scenario::Scenario;
use std::env;
use std::path::{Path, PathBuf};
use ui::hit_map::HitMap;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse()?;
    if args.gui {
        run_gui(args)?;
    } else {
        run_headless(args)?;
    }
    Ok(())
}

struct Args {
    scenario: Option<PathBuf>,
    sd_root: Option<PathBuf>,
    dump: Option<PathBuf>,
    present_dump: Option<PathBuf>,
    check: Option<PathBuf>,
    gui: bool,
    input_model: UiInputModel,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut scenario = None;
        let mut sd_root = None;
        let mut dump = None;
        let mut present_dump = None;
        let mut check = None;
        let mut gui = false;
        let mut input_model = UiInputModel::BezelKeys;
        let mut iter = env::args().skip(1);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--scenario" => {
                    scenario = Some(PathBuf::from(iter.next().ok_or("--scenario needs a path")?))
                }
                "--sd-root" => {
                    sd_root = Some(PathBuf::from(iter.next().ok_or("--sd-root needs a path")?))
                }
                "--dump" => dump = Some(PathBuf::from(iter.next().ok_or("--dump needs a path")?)),
                "--present-dump" => {
                    present_dump = Some(PathBuf::from(
                        iter.next().ok_or("--present-dump needs a path")?,
                    ))
                }
                "--check" => {
                    check = Some(PathBuf::from(iter.next().ok_or("--check needs a path")?))
                }
                "--input-model" => {
                    let value = iter
                        .next()
                        .ok_or("--input-model needs bezel-keys|touch-first")?;
                    input_model = parse_input_model(&value)?;
                }
                "--gui" => gui = true,
                "--help" | "-h" => {
                    return Err(
                        "usage: x4-emulator [--gui] [--input-model bezel-keys|touch-first] [--scenario PATH] [--sd-root PATH] [--dump out.png] [--present-dump out.png] [--check golden.png]"
                            .into(),
                    );
                }
                value => return Err(format!("unknown option: {value}")),
            }
        }
        Ok(Self {
            scenario,
            sd_root,
            dump,
            present_dump,
            check,
            gui,
            input_model,
        })
    }
}

pub(crate) fn parse_input_model(value: &str) -> Result<UiInputModel, String> {
    if value.eq_ignore_ascii_case("bezel-keys") || value.eq_ignore_ascii_case("bezel_keys") {
        Ok(UiInputModel::BezelKeys)
    } else if value.eq_ignore_ascii_case("touch-first") || value.eq_ignore_ascii_case("touch_first")
    {
        Ok(UiInputModel::TouchFirst)
    } else {
        Err(format!("unknown input model: {value}"))
    }
}

fn run_headless(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let scenarios = scenario_paths(args.scenario.as_deref())?;
    if scenarios.is_empty() {
        let emu = Emulator::boot_with_options(
            args.sd_root,
            args.input_model,
            args.input_model == UiInputModel::TouchFirst,
        );
        if let Some(path) = args.dump {
            write_png(&path, emu.framebuffer())?;
        }
        if let Some(path) = args.present_dump {
            write_presented_png(&path, emu.framebuffer())?;
        }
        if let Some(path) = args.check {
            compare_png(&path, emu.framebuffer())?;
        }
        return Ok(());
    }

    for path in scenarios {
        let scenario = Scenario::load(&path)?;
        let input_model = scenario
            .input_model(args.input_model)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        let frontlight = scenario.frontlight(input_model == UiInputModel::TouchFirst);
        let mut emu = Emulator::boot_with_options(args.sd_root.clone(), input_model, frontlight);
        if let Some(custom) = scenario.custom_font() {
            emu.set_custom_font_available(custom);
        }
        scenario
            .run(&mut emu)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        scenario
            .assert(&emu)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        if let Some(dump) = &args.dump {
            let path = output_path(dump, &path)?;
            write_png(&path, emu.framebuffer())?;
            println!("dumped {}", path.display());
        }
        if let Some(dump) = &args.present_dump {
            let path = output_path(dump, &path)?;
            write_presented_png(&path, emu.framebuffer())?;
            println!("presented {}", path.display());
        }
        if let Some(check) = &args.check {
            let path = output_path(check, &path)?;
            compare_png(&path, emu.framebuffer())?;
            println!("matched {}", path.display());
        }
        println!("ok {}", path.display());
    }
    Ok(())
}

fn scenario_paths(path: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    if path.is_file() {
        return Ok(vec![path.to_owned()]);
    }
    if !path.is_dir() {
        return Err(format!("scenario path does not exist: {}", path.display()));
    }
    let mut paths = Vec::new();
    let entries = std::fs::read_dir(path).map_err(|err| format!("{}: {err}", path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| err.to_string())?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn output_path(base: &Path, scenario: &Path) -> Result<PathBuf, String> {
    let suffix = if cfg!(feature = "device-x3") {
        "-x3"
    } else {
        ""
    };
    if base.extension().is_some_and(|ext| ext == "png") {
        return Ok(base.to_owned());
    }
    let name = scenario
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("scenario has no valid file stem: {}", scenario.display()))?;
    Ok(base.join(format!("{name}{suffix}.png")))
}

fn compare_png(path: &Path, fb: &display::fb::Framebuffer) -> Result<(), String> {
    // Compare decoded pixels, strictly: encoded PNG bytes would also hinge
    // on the `png` crate's encoder, so an encoder change in a dependency
    // bump would fail every golden without any pixel differing.
    let file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("{}: {err}", path.display()))?;
    let mut expected = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut expected)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    expected.truncate(info.buffer_size());
    let matches = info.width as usize == display::WIDTH
        && info.height as usize == display::HEIGHT
        && info.color_type == png::ColorType::Grayscale
        && info.bit_depth == png::BitDepth::Eight
        && render::grayscale_pixels(fb) == expected;
    if matches {
        Ok(())
    } else {
        Err(format!("frame does not match {}", path.display()))
    }
}

fn run_gui(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(not(feature = "gui"))]
    {
        let _ = args;
        Err("--gui requires building with --features gui".into())
    }
    #[cfg(feature = "gui")]
    {
        let native_options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([1100.0, 720.0])
                .with_min_inner_size([900.0, 560.0]),
            ..Default::default()
        };
        let sd_root = args.sd_root.clone();
        let input_model = args.input_model;
        eframe::run_native(
            "Xteink X4 Emulator",
            native_options,
            Box::new(move |_cc| Ok(Box::new(EmulatorApp::new(sd_root, input_model)))),
        )?;
        Ok(())
    }
}

pub type EmulatedBaseLayout = (
    u32,
    [u16; app_core::MAX_SD_CHAPTERS],
    bool,
    display::font::TypeSettings,
    bool,
    u32,
);

pub struct Emulator {
    state: app_core::ReaderState,
    ctx: app_core::ReducerContext,
    refresh_planner: RefreshPlanner,
    panel: PanelModel,
    fb: display::fb::Framebuffer,
    prev_fb: display::fb::Framebuffer,
    prev_prestaged: bool,
    sleeping: bool,
    _sd_root: Option<PathBuf>,
    /// The Library list the scenario is showing: the name of each row and
    /// whether it is a folder, books first the way the firmware lists them.
    library_entries: Vec<(String, bool)>,
    /// Optional chapter titles for SD book Contents rendering.
    chapter_titles: Vec<String>,
    /// The display names of the scenario's SD font packs, in card order.
    font_packs: Vec<String>,
    /// The labels and cover a scenario gives its card books.
    card_book: crate::render::CardBook,
    /// The folder being shown, empty at the library root.
    library_folder: String,
    /// The listing a folder was entered from, and the row it was entered on,
    /// so leaving replays the parent rather than describing it with the
    /// child's rows.
    library_parent: Vec<(u16, u16, u16)>,
    /// The counts (count, books) of the latest depth-0 listing, used as a
    /// fallback on wake if no parent history exists.
    library_root_counts: (u16, u16),
    /// The listing the open book was picked from: its depth and the folder
    /// rows that lead to it. A book the scenario starts with is at the root.
    open_book_listing: (u8, Vec<u16>),
    /// The listing of the book an open in flight replaces. A refused open
    /// puts that book back, and this listing with it.
    open_listing_rollback: Option<(u8, Vec<u16>)>,
    last_storage: Option<StorageCommand>,
    /// Scenario-driven: leave picked per-book actions unsettled so `Busy`
    /// reaches a frame. Off for interactive use, where a clear that never
    /// answered would freeze the list for good.
    hold_storage: bool,
    sd_reader_status: EmulatedReaderStatus,
    sd_open_pending: Option<(u32, u16)>,
    sd_open_layout: Option<(u32, display::font::TypeSettings, bool)>,
    active_book_layout: Option<(u32, display::font::TypeSettings, bool)>,
    sd_open_rollback: Option<(app_core::BookOpenRollback, EmulatedReaderStatus)>,
    touch_jump_pending: Option<(u32, u16, Option<app_core::BookOpenRollback>)>,
    type_relayout_pending: Option<EmulatedTypeRelayout>,
    layout_pages: std::collections::HashMap<
        (u32, display::font::TypeSettings, bool),
        (u32, [u16; app_core::MAX_SD_CHAPTERS]),
    >,
    partial_frontiers: std::collections::HashMap<(u32, display::font::TypeSettings, bool), u32>,
    base_layout_pages: std::collections::HashMap<u32, EmulatedBaseLayout>,
    canonical_place: std::collections::HashMap<u32, EmulatedPlace>,
    pending_clear_book: Option<(u32, u32)>,
    next_reader_request_id: u32,
    canceled_jump_tags: std::collections::HashSet<u16>,
    touch: TouchRecognizer,
    touch_edge_slide_override: Option<bool>,
    edge_slide: EdgeSlideSession,
    frontlight_pwm_count: u64,
    last_frontlight_pwm: Option<(u8, u8)>,
    frontlight_save_count: u64,
    last_frontlight_save: Option<(u8, u8)>,
    frame_epoch: u32,
    /// When a Settings step control repaints its value, as the firmware's
    /// app task holds it: set by a light or clock step, cleared by any render.
    step_repaint_at_ms: Option<u32>,
    /// The latest time a touch call gave, which is the only clock there is.
    touch_now_ms: u32,
    /// The board clock: what it read when it was last set, and when that
    /// was on `touch_now_ms`. Absent until a scenario or the window gives
    /// the emulated board one.
    wall_clock: app_core::WallClock,
    wall_clock_set_at_ms: u32,
    wall_clock_set_count: u64,
    fb_revision: u64,
    displayed_hit_map: HitMap,
    down_hit_map: Option<HitMap>,
    last_gesture: Option<GestureEvent>,
    refresh_count: u64,
}

#[derive(Clone, Copy, Debug)]
enum EmulatedPlace {
    Ratio(u32, u32),
    Partial {
        page: u32,
        layout: (display::font::TypeSettings, bool),
    },
}

#[derive(Clone, Copy, Debug)]
struct EmulatedTypeRelayout {
    book_id: u32,
    request_tag: u16,
    rollback: app_core::BookOpenRollback,
    cached: bool,
    page_ratio_num: u32,
    page_ratio_den: u32,
    layout_key: (u32, display::font::TypeSettings, bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmulatedReaderStatus {
    Empty,
    Loading,
    Ready,
    Error,
}

impl Emulator {
    pub fn boot(sd_root: Option<PathBuf>) -> Self {
        Self::boot_with_options(sd_root, UiInputModel::BezelKeys, false)
    }

    pub fn boot_with_options(
        sd_root: Option<PathBuf>,
        input_model: UiInputModel,
        frontlight_available: bool,
    ) -> Self {
        let mut state = app_core::ReaderState::boot().with_input_model(input_model);
        state.frontlight_available = frontlight_available;
        let mut emu = Self {
            state,
            ctx: app_core::ReducerContext::new(1, 4),
            refresh_planner: RefreshPlanner::new(),
            panel: PanelModel::new(),
            fb: display::fb::Framebuffer::new(),
            prev_fb: display::fb::Framebuffer::new(),
            prev_prestaged: false,
            sleeping: false,
            _sd_root: sd_root,
            library_entries: Vec::new(),
            chapter_titles: Vec::new(),
            font_packs: Vec::new(),
            card_book: crate::render::CardBook::default(),
            library_folder: String::new(),
            library_parent: Vec::new(),
            open_book_listing: (0, Vec::new()),
            open_listing_rollback: None,
            library_root_counts: (0, 0),
            last_storage: None,
            hold_storage: false,
            sd_reader_status: EmulatedReaderStatus::Empty,
            sd_open_pending: None,
            sd_open_layout: None,
            active_book_layout: None,
            sd_open_rollback: None,
            touch_jump_pending: None,
            type_relayout_pending: None,
            layout_pages: std::collections::HashMap::new(),
            partial_frontiers: std::collections::HashMap::new(),
            base_layout_pages: std::collections::HashMap::new(),
            canonical_place: std::collections::HashMap::new(),
            pending_clear_book: None,
            next_reader_request_id: 1,
            canceled_jump_tags: std::collections::HashSet::new(),
            touch: TouchRecognizer::new(),
            touch_edge_slide_override: None,
            edge_slide: EdgeSlideSession::new(),
            frontlight_pwm_count: 0,
            last_frontlight_pwm: None,
            frontlight_save_count: 0,
            last_frontlight_save: None,
            frame_epoch: 0,
            step_repaint_at_ms: None,
            touch_now_ms: 0,
            wall_clock: app_core::WallClock::ABSENT,
            wall_clock_set_at_ms: 0,
            wall_clock_set_count: 0,
            fb_revision: 0,
            displayed_hit_map: HitMap::EMPTY,
            down_hit_map: None,
            last_gesture: None,
            refresh_count: 0,
        };
        emu.panel.init_sequence().expect("panel init");
        // A saved network, like the firmware's boot probe of WIFI.BIN:
        // scenarios must be able to walk the whole connect flow. The
        // no-network screen stays reachable through the forget flow (or
        // pinned by app-core unit tests).
        emu.state = emu
            .state
            .apply_sync_event(app_core::SyncEvent::NetworkSaved(
                app_core::WifiSsid::new("HOME-WIFI").unwrap(),
            ));
        emu.render(app_core::RenderKind::Boot);
        emu
    }

    pub fn set_custom_font_available(&mut self, available: bool) {
        self.state.custom_font_available = available;
    }

    /// Give the card these SD font packs, named in card order. Names past
    /// the most a card's list holds are left out, as the firmware does.
    pub fn set_font_packs(&mut self, mut names: Vec<String>) {
        names.truncate(usize::from(display::font::MAX_FONT_PACKS));
        self.state.custom_font_available = !names.is_empty();
        self.state.font_pack_count = names.len() as u8;
        self.font_packs = names;
    }

    pub fn set_chapter_titles(&mut self, titles: Vec<String>) {
        self.chapter_titles = titles;
    }

    /// Give every card book these labels and this cover thumbnail, for Home
    /// and the sleep screen to show.
    pub fn set_card_book(&mut self, book: crate::render::CardBook) {
        self.card_book = book;
    }

    pub fn set_frontlight_available(&mut self, available: bool) {
        self.cancel_active_touch_for_conflict();
        if self.state.frontlight_available != available {
            self.state.frontlight_available = available;
            if !self.sleeping
                && self.touch_jump_pending.is_none()
                && self.type_relayout_pending.is_none()
            {
                self.render(app_core::RenderKind::Page);
            }
        }
    }

    /// Give the emulated board a clock reading `clock` as of now, or take
    /// its clock away.
    pub fn set_wall_clock(&mut self, clock: app_core::WallClock) {
        self.wall_clock = clock;
        self.wall_clock_set_at_ms = self.touch_now_ms;
        self.read_wall_clock();
    }

    /// Start with `format` as the saved clock format, as a restore would.
    pub fn set_clock_format(&mut self, format: app_core::ClockFormat) {
        self.state.clock_format = format;
    }

    /// The emulated board clock's reading: the time it was set to, moved on
    /// by the emulated time since.
    pub fn wall_clock_now(&self) -> app_core::WallClock {
        match self.wall_clock.minute_of_day() {
            Some(minute_of_day) => {
                let elapsed_min =
                    self.touch_now_ms.wrapping_sub(self.wall_clock_set_at_ms) / 60_000;
                let minutes =
                    (u32::from(minute_of_day) + elapsed_min) % u32::from(app_core::MINUTES_PER_DAY);
                app_core::WallClock::at(minutes as u16)
            }
            None => self.wall_clock,
        }
    }

    /// How many times the Set clock screen has set the board clock.
    pub fn wall_clock_set_count(&self) -> u64 {
        self.wall_clock_set_count
    }

    /// Switch boards the way the window's Model control does. The touch
    /// board has a clock, so a reader without one gets a clock with no time
    /// set, as the window gives one started on that board.
    #[cfg(any(feature = "gui", test))]
    pub fn switch_board(&mut self, input_model: UiInputModel) {
        // The clock goes in first, so the switch's own frame shows it.
        if input_model == UiInputModel::TouchFirst && !self.state.clock.available() {
            self.set_wall_clock(app_core::WallClock::UNSET);
        }
        self.set_input_model(input_model);
    }

    pub fn set_input_model(&mut self, input_model: UiInputModel) {
        if self.state.input_model != input_model {
            self.cancel_active_touch_for_conflict();
            self.state = self.state.with_input_model(input_model);
            self.state.frontlight_available = input_model == UiInputModel::TouchFirst;
            if !self.sleeping
                && self.touch_jump_pending.is_none()
                && self.type_relayout_pending.is_none()
            {
                self.render(app_core::RenderKind::Page);
            }
        }
    }

    pub fn displayed_hit_map(&self) -> &HitMap {
        &self.displayed_hit_map
    }

    pub fn refresh_count(&self) -> u64 {
        self.refresh_count
    }

    pub fn frontlight_pwm_count(&self) -> u64 {
        self.frontlight_pwm_count
    }

    pub fn last_frontlight_pwm(&self) -> Option<(u8, u8)> {
        self.last_frontlight_pwm
    }

    pub fn frontlight_save_count(&self) -> u64 {
        self.frontlight_save_count
    }

    pub fn last_frontlight_save(&self) -> Option<(u8, u8)> {
        self.last_frontlight_save
    }

    /// Count what a change from `previous` does to the light: its new level,
    /// and a save when a saved setting changed. Returns whether the light
    /// itself changed.
    fn record_light_change(&mut self, previous: &app_core::ReaderState) -> bool {
        if !self.state.frontlight_available {
            return false;
        }
        let light =
            |state: &app_core::ReaderState| (state.frontlight_brightness, state.frontlight_warmth);
        let now = light(&self.state);
        let changed = light(previous) != now;
        if changed {
            self.frontlight_pwm_count += 1;
            self.last_frontlight_pwm = Some(now);
        }
        if previous.saved_light() != self.state.saved_light() {
            self.record_light_save(self.state.saved_light());
        }
        changed
    }

    fn record_light_save(&mut self, light: app_core::SavedLight) {
        self.frontlight_save_count += 1;
        self.last_frontlight_save = Some((light.brightness, light.warmth));
        self.last_storage = Some(StorageCommand::StoreFrontlight(light));
    }

    /// Bring the clock's reading into the state, which can move the light
    /// when Auto warmth is on. Returns whether it did.
    fn read_wall_clock(&mut self) -> bool {
        let previous = self.state;
        self.state = self.state.with_clock(self.wall_clock_now());
        self.record_light_change(&previous)
    }

    fn record_edge_slide_effect(&mut self, eff: EdgeSlideEffect) {
        if let Some((brightness, warmth)) = eff.pwm_changed {
            self.frontlight_pwm_count += 1;
            self.last_frontlight_pwm = Some((brightness, warmth));
        }
        if let Some(light) = eff.finalized_save {
            self.record_light_save(light);
        }
        // The knob follows the finger, so a drag repaints the hub as it goes.
        if eff.pwm_changed.is_some()
            && self.edge_slide.track_active()
            && !self.sleeping
            && self.state.touch_step_repaint_surface()
        {
            self.render(app_core::RenderKind::Page);
        }
        // A lift can change the value once more, back to where the drag
        // began included. Its repaint is due unless the hub shows that value.
        let drawn = self
            .refresh_planner
            .last_request()
            .map(|shown| (shown.frontlight_brightness, shown.frontlight_warmth));
        let current = (
            self.state.frontlight_brightness,
            self.state.frontlight_warmth,
        );
        if eff.ended && self.state.touch_step_repaint_surface() && drawn != Some(current) {
            self.step_repaint_at_ms = Some(self.touch_now_ms);
            self.settle_step_repaint();
        }
    }

    fn cancel_active_touch_for_conflict(&mut self) {
        if self.touch.is_active() {
            let down_map = self.down_hit_map.take();
            if let Some(event) = self.touch.cancel() {
                self.handle_gesture_event(event, down_map);
            }
        }
        if self.edge_slide.is_active() {
            let eff = self.edge_slide.force_finalize(&self.state);
            self.record_edge_slide_effect(eff);
        }
    }

    pub fn toggle_frontlight(&mut self) {
        self.cancel_active_touch_for_conflict();
        if self.sleeping {
            return;
        }
        let previous = self.state;
        self.state = self.state.apply_input(
            self.ctx,
            InputEvent::ToggleFrontlight {
                battery_percent: self.state.battery_percent,
            },
        );
        if self.record_light_change(&previous)
            && self.state.touch_step_repaint_surface()
            && self.touch_jump_pending.is_none()
            && self.type_relayout_pending.is_none()
        {
            self.render(app_core::RenderKind::Page);
        }
    }

    pub fn home_tap(&mut self) {
        self.cancel_active_touch_for_conflict();
        if self.sleeping {
            return;
        }
        self.apply_input_event(InputEvent::HomeTap {
            battery_percent: self.state.battery_percent,
        });
    }

    pub fn input(&mut self, button: Button) {
        self.cancel_active_touch_for_conflict();
        if button == Button::Power {
            if self.sleeping {
                self.sleeping = false;
                self.cancel_pending_sd_open();
                self.cancel_touch_jump();
                self.cancel_type_relayout();
                self.panel.init_sequence().expect("panel wake init");
                self.prev_prestaged = false;
                self.forget_what_a_boot_loses();
                self.render(app_core::RenderKind::Page);
            } else {
                // A waiting type choice closes the sheet, and the sleep
                // waits for the book's new pages.
                if self.state.type_draft.is_some() {
                    self.apply_input_event(InputEvent::Touch {
                        action: UiAction::DismissReadingOverlay,
                        frame_epoch: self.frame_epoch,
                    });
                }
                self.complete_emulated_type_relayout();
                self.sleeping = true;
                self.cancel_pending_sd_open();
                self.cancel_touch_jump();
                self.cancel_type_relayout();
                self.state.sync_status = self.state.wireless_entry_status();
                self.sleep_panel();
            }
            return;
        }
        if self.sleeping {
            return;
        }
        self.apply_input_event(InputEvent::button(button));
    }

    pub fn repeat_button(&mut self, button: Button) {
        if !self.sleeping && self.state.input_model == UiInputModel::BezelKeys {
            self.cancel_active_touch_for_conflict();
            self.apply_input_event(InputEvent::ButtonRepeat {
                button,
                battery_percent: self.state.battery_percent,
            });
        }
    }

    fn apply_input_event(&mut self, event: InputEvent) {
        // The Type sheet closed before the relayout began, so nothing on the
        // page answers until the new pages land.
        if self.type_relayout_pending.is_some() {
            return;
        }
        if self.touch_jump_pending.is_some()
            || (self.state.input_model == UiInputModel::TouchFirst && self.touch_open_pending())
        {
            return;
        }
        // As the firmware's app task does, read the board clock before the
        // reducer runs, so the Set clock screen starts from the time now.
        self.read_wall_clock();
        let previous = self.state;
        self.state = self.state.apply_input(self.ctx, event);
        if matches!(event, InputEvent::ButtonRepeat { .. }) && self.state == previous {
            return;
        }
        if app_core::touch_clock_set(event, &previous, &self.state).is_some() {
            self.wall_clock = self.state.clock;
            self.wall_clock_set_at_ms = self.touch_now_ms;
            self.wall_clock_set_count += 1;
        }
        self.retire_open_outside_reading();
        if ReaderSource::from_book_id(self.state.book_id).is_sd()
            && self.state.view == AppView::Reading
            && self.state.page != previous.page
            && self.state.book_id == previous.book_id
            && self.state.layout_stamp() == previous.layout_stamp()
        {
            let place = if self.state.sd_total_pages > 0 {
                EmulatedPlace::Ratio(self.state.page, self.state.sd_total_pages)
            } else {
                EmulatedPlace::Partial {
                    page: self.state.page,
                    layout: (
                        self.state.type_settings(),
                        app_core::is_portrait(self.state.orientation),
                    ),
                }
            };
            self.canonical_place.insert(self.state.book_id, place);
        }
        self.record_light_change(&previous);
        if self.state.input_model == UiInputModel::TouchFirst {
            let mut dispatched_any_command = false;
            let mut awaiting_jump_result = false;
            let mut relayout_started: Option<EmulatedTypeRelayout> = None;
            let req_id = self.next_reader_request_id;
            if let Some(command) =
                app_core::storage_command_for_transition(&previous, &self.state, req_id)
            {
                self.next_reader_request_id = req_id.wrapping_add(1).max(1);
                self.canceled_jump_tags
                    .remove(&app_core::loaded_request_tag(req_id));
                dispatched_any_command = true;
                let hold = app_core::open_hold(&command, &previous);
                if hold.kind == Some(app_core::OpenHoldKind::OpenBook) {
                    self.track_touch_open(&previous, &command);
                } else if hold.kind == Some(app_core::OpenHoldKind::JumpChapter) {
                    self.cancel_pending_sd_open();
                    awaiting_jump_result = true;
                    self.touch_jump_pending = hold
                        .opening_book
                        .zip(hold.opening_request_tag)
                        .map(|(book, tag)| (book, tag, hold.rollback));
                    // Invalidate the current hit map while the jump resolves.
                    self.displayed_hit_map = HitMap::EMPTY;
                } else if hold.kind == Some(app_core::OpenHoldKind::TypeRelayout) {
                    self.cancel_pending_sd_open();
                    let layout_key = (
                        self.state.book_id,
                        self.state.type_settings(),
                        app_core::is_portrait(self.state.orientation),
                    );
                    let cached = self.layout_pages.contains_key(&layout_key);
                    let known_ratio = self.canonical_place.get(&self.state.book_id).and_then(
                        |place| match *place {
                            EmulatedPlace::Ratio(num, den) => Some((num, den)),
                            EmulatedPlace::Partial { page, layout } => self
                                .layout_pages
                                .get(&(self.state.book_id, layout.0, layout.1))
                                .map(|&(total, _)| (page, total.max(1))),
                        },
                    );
                    // A previously completed layout supplies a real total,
                    // even if this reopen has indexed only a frontier. Keep
                    // that ratio for subsequent relayouts, including round
                    // trips through a layout with fewer pages.
                    if let Some((num, den)) = known_ratio {
                        self.canonical_place
                            .insert(self.state.book_id, EmulatedPlace::Ratio(num, den));
                    }
                    let keep_partial = matches!(
                        self.canonical_place.get(&self.state.book_id),
                        Some(EmulatedPlace::Partial { .. })
                    );
                    let (page_ratio_num, page_ratio_den) = match known_ratio {
                        Some((num, den)) => (num, den),
                        None if previous.sd_total_pages > 0 && !keep_partial => {
                            (previous.page, previous.sd_total_pages)
                        }
                        None => {
                            let prev_layout = (
                                previous.type_settings(),
                                app_core::is_portrait(previous.orientation),
                            );
                            let (anchor_page, anchor_layout) = match self
                                .canonical_place
                                .get(&self.state.book_id)
                            {
                                Some(&EmulatedPlace::Partial { page, layout }) => (page, layout),
                                _ => {
                                    self.canonical_place.insert(
                                        self.state.book_id,
                                        EmulatedPlace::Partial {
                                            page: previous.page,
                                            layout: prev_layout,
                                        },
                                    );
                                    (previous.page, prev_layout)
                                }
                            };
                            let prev_scale =
                                Self::relayout_scale_num(anchor_layout.0, anchor_layout.1);
                            let next_scale = Self::relayout_scale_num(layout_key.1, layout_key.2);
                            let scaled_page = ((u64::from(anchor_page) * u64::from(next_scale))
                                / u64::from(prev_scale.max(1)))
                            .min(u64::from(u32::MAX))
                                as u32;
                            (scaled_page, 0)
                        }
                    };
                    let pending = EmulatedTypeRelayout {
                        book_id: hold.opening_book.unwrap_or(self.state.book_id),
                        request_tag: hold
                            .opening_request_tag
                            .unwrap_or_else(|| app_core::loaded_request_tag(req_id)),
                        rollback: hold.rollback.expect("TypeRelayout hold includes rollback"),
                        cached,
                        page_ratio_num,
                        page_ratio_den,
                        layout_key,
                    };
                    self.type_relayout_pending = Some(pending);
                    self.state.set_touch_relayout_pending(true);
                    if cached {
                        awaiting_jump_result = true;
                        self.cancel_active_touch_for_conflict();
                        self.frame_epoch = self.frame_epoch.wrapping_add(1);
                        self.displayed_hit_map = HitMap::EMPTY;
                    }
                    relayout_started = Some(pending);
                }
                self.last_storage = Some(command);
            }
            if self.state.sync_command_since(&previous).is_some() {
                dispatched_any_command = true;
            }
            if previous.sync_status == app_core::SyncStatus::ForgetPending
                && self.state.sync_status == app_core::SyncStatus::NotConfigured
                && self.state.view == AppView::Wireless
            {
                self.last_storage = Some(StorageCommand::ForgetWifiCredentials);
                dispatched_any_command = true;
            }
            let action_cmd =
                app_core::library_action_command_for_transition(&previous, &self.state);
            let browse_cmd =
                app_core::library_browse_command_for_transition(&previous, &self.state);
            if action_cmd.is_some() || browse_cmd.is_some() {
                dispatched_any_command = true;
            }
            let frame_usable = !self.displayed_hit_map.overflowed();
            if !awaiting_jump_result
                && app_core::touch_step_defers_repaint(event, &previous, &self.state)
            {
                self.step_repaint_at_ms = Some(
                    self.touch_now_ms
                        .wrapping_add(app_core::TOUCH_STEP_REPAINT_QUIET_MS),
                );
            } else if !awaiting_jump_result
                && app_core::touch_first_input_owes_render(
                    &previous,
                    &self.state,
                    dispatched_any_command,
                    frame_usable,
                )
            {
                self.render(app_core::RenderKind::Page);
            }
            if relayout_started.is_some() && !self.hold_storage {
                self.complete_emulated_type_relayout();
            }
            if let Some(command) = action_cmd {
                self.last_storage = Some(command);
                if let StorageCommand::ClearBookCache {
                    request_id, index, ..
                } = command
                {
                    let book_id = ReaderSource::sd(index).book_id();
                    self.pending_clear_book = Some((request_id, book_id));
                    if !self.hold_storage {
                        self.library_event(LibraryEvent::CacheCleared {
                            request_id,
                            ok: true,
                        });
                    }
                }
            }
            if let Some(command) = browse_cmd {
                self.last_storage = Some(command);
                if !self.hold_storage {
                    self.answer_library_move(command);
                }
            }
            return;
        }

        self.render(app_core::RenderKind::Page);
        if let Some(command) = storage_command_for_transition(previous, self.state) {
            if matches!(command, StorageCommand::OpenBook { .. }) {
                // The bezel simulator uses untagged replies. Retire the
                // earlier TouchFirst request before dispatching its replacement.
                self.cancel_pending_sd_open();
                self.active_book_layout = None;
                self.sd_reader_status = EmulatedReaderStatus::Loading;
                self.render(app_core::RenderKind::Page);
            }
            self.last_storage = Some(command);
        }
        if let Some(command) =
            app_core::library_action_command_for_transition(&previous, &self.state)
        {
            self.last_storage = Some(command);
            // The emulated card has no real cache; the clear settles
            // instantly and always succeeds — unless a scenario is holding
            // storage, which is the only way `Busy` survives long enough to
            // be drawn.
            if let StorageCommand::ClearBookCache {
                request_id, index, ..
            } = command
            {
                let book_id = ReaderSource::sd(index).book_id();
                self.pending_clear_book = Some((request_id, book_id));
                if !self.hold_storage {
                    self.library_event(LibraryEvent::CacheCleared {
                        request_id,
                        ok: true,
                    });
                }
            }
        }
        if let Some(command) =
            app_core::library_browse_command_for_transition(&previous, &self.state)
        {
            self.last_storage = Some(command);
            // The emulated card answers a move at once, the way it answers a
            // clear: a scenario holding storage is the only way the wait
            // survives long enough to be drawn.
            if !self.hold_storage {
                self.answer_library_move(command);
            }
        }
    }

    pub fn touch_config(&self) -> GestureConfig {
        self.touch.config()
    }

    pub fn set_touch_config(
        &mut self,
        config: GestureConfig,
    ) -> Result<(), app_core::touch::GestureConfigError> {
        self.touch.set_config(config)?;
        self.touch_edge_slide_override = Some(config.edge_slide_enabled);
        Ok(())
    }

    pub fn touch_phase(&self) -> RecognizerPhase {
        self.touch.phase()
    }

    pub fn disarm_touch_hold(&mut self) {
        self.touch.disarm_hold();
    }

    pub fn last_gesture(&self) -> Option<GestureEvent> {
        self.last_gesture
    }

    pub fn fb_revision(&self) -> u64 {
        self.fb_revision
    }

    fn touch_open_pending(&self) -> bool {
        self.touch_jump_pending.is_some()
            || (self.type_relayout_pending.is_none()
                && self.state.view == AppView::Reading
                && ReaderSource::from_book_id(self.state.book_id).is_sd()
                && self.sd_reader_status == EmulatedReaderStatus::Loading)
    }

    /// Move the emulated clock, repainting a held Settings step value once
    /// its quiet window has ended. With a finger down the repaint waits,
    /// as it does on the device, where it would drop the tap in progress.
    pub fn advance_clock(&mut self, now_ms: u32) {
        self.touch_now_ms = now_ms;
        // A slide keeps the light until the finger lifts.
        if !self.sleeping
            && !self.edge_slide.is_active()
            && self.read_wall_clock()
            && self.state.touch_screen_shows_warmth()
        {
            self.step_repaint_at_ms = Some(now_ms);
        }
        let Some(at_ms) = self.step_repaint_at_ms else {
            return;
        };
        if now_ms.wrapping_sub(at_ms) > u32::MAX / 2 {
            return;
        }
        if !self.touch.is_idle() {
            self.step_repaint_at_ms =
                Some(now_ms.wrapping_add(app_core::TOUCH_STEP_REPAINT_CONTACT_RETRY_MS));
        } else {
            self.settle_step_repaint();
        }
    }

    /// Whether a Settings step's value repaint is still owed.
    #[cfg(feature = "gui")]
    pub fn step_repaint_pending(&self) -> bool {
        self.step_repaint_at_ms.is_some()
    }

    /// Draw the light labels a step left out of date, if any are. Skip a
    /// sleeping panel, because the wake paints the screen with the labels.
    /// With a finger down the repaint stays owed, as it does on the device,
    /// and a contact that was canceled counts until it lifts.
    pub fn settle_step_repaint(&mut self) {
        if !self.touch.is_idle() {
            return;
        }
        let owed = self.step_repaint_at_ms.take().is_some();
        if owed && !self.sleeping && self.state.touch_step_repaint_surface() {
            self.render(app_core::RenderKind::Page);
        }
    }

    pub fn touch_down(
        &mut self,
        x: u16,
        y: u16,
        now_ms: u32,
        target_bounds: Option<display::Rect>,
    ) -> Option<GestureEvent> {
        self.advance_clock(now_ms);
        if self.sleeping || self.touch_open_pending() {
            return None;
        }
        let frame_width = self.fb.frame_width() as u16;
        let frame_height = self.fb.frame_height() as u16;
        if x >= frame_width || y >= frame_height {
            return None;
        }
        let pt = TouchPoint::new(x, y);
        let down_map = self.displayed_hit_map;
        let effective_hold = target_bounds.or_else(|| down_map.hold_target_at(pt));
        self.touch.set_edge_slide_enabled(
            self.touch_edge_slide_override
                .unwrap_or(down_map.edge_slide_enabled),
        );
        self.touch.set_light_tracks(down_map.light_tracks());
        let event = self
            .touch
            .down(pt, now_ms, self.frame_epoch, frame_width, effective_hold);
        if self.touch.is_active() && self.down_hit_map.is_none() {
            self.down_hit_map = Some(down_map);
        }
        if let Some(ev) = event {
            let down_map = self.down_hit_map.take();
            self.handle_gesture_event(ev, down_map);
        }
        event
    }

    pub fn touch_move(&mut self, x: u16, y: u16, now_ms: u32) -> Option<GestureEvent> {
        self.advance_clock(now_ms);
        if self.sleeping {
            return None;
        }
        let pt = self.clamp_logical_point(x, y);
        let event = self.touch.move_to(pt, now_ms);
        if let Some(ev) = event {
            let down_map = if self.touch.is_active() {
                self.down_hit_map
            } else {
                self.down_hit_map.take()
            };
            self.handle_gesture_event(ev, down_map);
        }
        event
    }

    pub fn touch_up(&mut self, point: Option<(u16, u16)>, now_ms: u32) -> Option<GestureEvent> {
        self.advance_clock(now_ms);
        let pt = point.map(|(x, y)| self.clamp_logical_point(x, y));
        let event = self.touch.up(pt, now_ms);
        let down_map = self.down_hit_map.take();
        if let Some(ev) = event {
            self.handle_gesture_event(ev, down_map);
        }
        event
    }

    pub fn touch_cancel(&mut self) -> Option<GestureEvent> {
        let event = self.touch.cancel();
        let down_map = self.down_hit_map.take();
        if let Some(ev) = event {
            self.handle_gesture_event(ev, down_map);
        }
        event
    }

    pub fn touch_error(&mut self) -> Option<GestureEvent> {
        let event = self.touch.on_error();
        let down_map = self.down_hit_map.take();
        if let Some(ev) = event {
            self.handle_gesture_event(ev, down_map);
        }
        event
    }

    pub fn touch_tick(&mut self, now_ms: u32) -> Option<GestureEvent> {
        self.advance_clock(now_ms);
        if self.sleeping {
            return None;
        }
        let event = self.touch.tick(now_ms);
        if let Some(ev) = event {
            let down_map = if self.touch.is_active() {
                self.down_hit_map
            } else {
                self.down_hit_map.take()
            };
            self.handle_gesture_event(ev, down_map);
        }
        event
    }

    fn clamp_logical_point(&self, x: u16, y: u16) -> TouchPoint {
        let max_x = self.fb.frame_width().saturating_sub(1) as u16;
        let max_y = self.fb.frame_height().saturating_sub(1) as u16;
        TouchPoint::new(x.min(max_x), y.min(max_y))
    }

    fn handle_gesture_event(&mut self, event: GestureEvent, down_map: Option<HitMap>) {
        self.last_gesture = Some(event);
        if let Some(edge_ev) = EdgeSlideEvent::from_gesture(event) {
            let frame_eligible = !self.sleeping
                && !self.touch_open_pending()
                && edge_ev.contact.frame_epoch == self.frame_epoch
                && down_map.is_some_and(|map| {
                    if edge_ev.side.is_track() {
                        return map.has_light_track(edge_ev.side);
                    }
                    !map.overflowed()
                        && self
                            .touch_edge_slide_override
                            .unwrap_or(map.edge_slide_enabled)
                });
            let eff = self
                .edge_slide
                .apply_event(&mut self.state, edge_ev, frame_eligible);
            self.record_edge_slide_effect(eff);
            return;
        }
        if self.sleeping
            || self.touch_open_pending()
            || event.contact().frame_epoch != self.frame_epoch
        {
            return;
        }
        let Some(hit_map) = down_map else {
            return;
        };
        let Some(action) = hit_map.route_gesture(event) else {
            return;
        };
        if matches!(action, UiAction::LegacyButton(Button::Power)) {
            return;
        }
        self.apply_input_event(InputEvent::Touch {
            action,
            frame_epoch: self.frame_epoch,
        });
    }

    /// Stand in for the storage task's half of a move through the tree.
    ///
    /// Rows here are synthetic, so what a row *is* comes from the list the
    /// scenario built: rows below the book count are books, the rest folders.
    fn answer_library_move(&mut self, command: StorageCommand) {
        let depth = self.state.library_depth;
        match command {
            StorageCommand::ChooseLibraryRow {
                request_id, index, ..
            } => match self.library_entries.get(index as usize) {
                Some((_, true)) => {
                    // Remember the parent before its rows are replaced, so
                    // Back can put the reader back where they pressed.
                    let rows = self.library_entries.len().min(u16::MAX as usize) as u16;
                    let books = self
                        .library_entries
                        .iter()
                        .filter(|(_, is_folder)| !is_folder)
                        .count()
                        .min(u16::MAX as usize) as u16;
                    self.library_parent.push((rows, books, index));
                    self.library_event(LibraryEvent::FolderListed {
                        request_id: Some(request_id),
                        browse_epoch: self.state.library_browse_epoch,
                        depth: depth.saturating_add(1),
                        count: 4,
                        books: 3,
                        selection: 0,
                    })
                }
                // Storage answers the row and stops; the open is the app's,
                // and `library_event` dispatches it off the transition into
                // Reading, the same way a keypress into Reading does.
                Some((_, false)) => self.library_event(LibraryEvent::RowIsBook {
                    request_id,
                    index,
                    catalog_epoch: self.state.catalog_epoch,
                }),
                None => self.library_event(LibraryEvent::RowFailed { request_id }),
            },
            StorageCommand::LeaveLibraryFolder { request_id, .. } => {
                // The parent as it was, not the child described in its place:
                // the rows here belong to the folder being left.
                let (count, books, selection) = self.library_parent.pop().unwrap_or((0, 0, 0));
                self.library_event(LibraryEvent::FolderListed {
                    request_id: Some(request_id),
                    browse_epoch: self.state.library_browse_epoch,
                    depth: depth.saturating_sub(1),
                    count,
                    books,
                    selection,
                })
            }
            StorageCommand::ShowBookFolder { request_id } => {
                let Some(index) = ReaderSource::from_book_id(self.state.book_id).sd_index() else {
                    return self.library_event(LibraryEvent::RowFailed { request_id });
                };
                // Rebuild the way down to the listing the book was picked
                // from. Every folder below the root lists alike on this card.
                let (depth, picks) = self.open_book_listing.clone();
                let mut level = self.library_root_counts;
                self.library_parent.clear();
                for row in picks {
                    self.library_parent.push((level.0, level.1, row));
                    level = (4, 3);
                }
                self.library_event(LibraryEvent::FolderListed {
                    request_id: Some(request_id),
                    browse_epoch: self.state.library_browse_epoch,
                    depth,
                    count: level.0,
                    books: level.1,
                    selection: index,
                })
            }
            _ => {}
        }
    }

    /// Deep sleep does not return on the device: waking is a boot, which
    /// keeps only what was saved (the book, its place, the settings). A sheet
    /// that was up, the folder the Library was in and any Wi-Fi session are
    /// gone, and the boot's scan relists the root. Applied straight to the state, with no render
    /// of its own: the wake paints once, as the device's boot does.
    fn forget_what_a_boot_loses(&mut self) {
        let touch_config = self.touch.config();
        self.touch = TouchRecognizer::with_config(touch_config).unwrap_or_default();
        self.down_hit_map = None;
        self.edge_slide = EdgeSlideSession::new();
        self.state.view = app_core::AppView::Home;
        self.state.selection = 0;
        self.state.touch_viewport_start = 0;
        self.state.library_return_origin = app_core::ReturnOrigin::Home;
        self.state.settings_return_origin = app_core::ReturnOrigin::Home;
        self.state.reading_overlay = app_core::ReadingOverlay::None;
        self.state.set_touch_relayout_pending(false);
        self.state.library_menu = app_core::LibraryMenu::None;
        self.state.sync_status = self.state.wireless_entry_status();
        // A root listing needs no relist below, but an unanswered pick is
        // still volatile state: it cannot hold the Library after a boot.
        self.state.library_browse = app_core::LibraryBrowse::Idle;
        if self.state.library_depth == 0 {
            self.library_parent.clear();
            return;
        }
        let (count, books, _) = self.library_parent.first().copied().unwrap_or((
            self.library_root_counts.0,
            self.library_root_counts.1,
            0,
        ));
        self.library_parent.clear();
        self.state = self.state.apply_library_event(
            self.ctx,
            LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: self.state.library_browse_epoch.wrapping_add(1),
                depth: 0,
                count,
                books,
                selection: 0,
            },
        );
        self.relist_entries();
    }

    /// Which listing is shown: its depth and the folder rows that lead to it.
    fn shown_listing(&self) -> (u8, Vec<u16>) {
        let picks = self.library_parent.iter().map(|&(_, _, row)| row);
        (self.state.library_depth, picks.collect())
    }

    /// The row of the shown listing that holds the open book. The emulated
    /// card numbers a book by its row in the listing it was picked from, so
    /// the same number in another listing is a different book.
    fn open_library_row(&self) -> Option<usize> {
        let index = ReaderSource::from_book_id(self.state.book_id).sd_index()?;
        (self.shown_listing() == self.open_book_listing).then_some(index as usize)
    }

    /// The emulated card's rows for the listing the reducer last took.
    fn relist_entries(&mut self) {
        let books = self.state.library_books;
        let folders = self.state.library_count.saturating_sub(books);
        self.library_entries.clear();
        self.library_entries
            .extend((0..books).map(|index| (format!("SD Book {}", index + 1), false)));
        self.library_entries
            .extend((0..folders).map(|index| (format!("Folder {}", index + 1), true)));
        self.library_folder = if self.state.library_depth > 0 {
            "Fiction".to_string()
        } else {
            String::new()
        };
    }

    fn track_touch_open(&mut self, previous: &app_core::ReaderState, command: &StorageCommand) {
        let hold = app_core::open_hold(command, previous);
        self.cancel_pending_sd_open();
        self.sd_open_pending = hold.opening_book.zip(hold.opening_request_tag);
        self.sd_open_layout = hold.opening_book.map(|book_id| {
            (
                book_id,
                self.state.type_settings(),
                app_core::is_portrait(self.state.orientation),
            )
        });
        self.sd_open_rollback = hold
            .rollback
            .map(|rollback| (rollback, self.sd_reader_status));
        self.sd_reader_status = EmulatedReaderStatus::Loading;
    }

    fn retire_open_outside_reading(&mut self) {
        if self.sd_open_pending.is_some_and(|(book, _)| {
            self.state.book_id != book || self.state.view != AppView::Reading
        }) {
            self.cancel_pending_sd_open();
        }
    }

    fn cancel_pending_sd_open(&mut self) {
        if let Some((_, tag)) = self.sd_open_pending.take() {
            self.canceled_jump_tags.insert(tag);
        }
        self.sd_open_layout = None;
        self.sd_open_rollback = None;
        self.open_listing_rollback = None;
    }

    fn cancel_touch_jump(&mut self) {
        if let Some((_, tag, rollback)) = self.touch_jump_pending.take() {
            self.canceled_jump_tags.insert(tag);
            if let Some(rollback) = rollback {
                self.state = self.state.restore_after_failed_jump(rollback);
            }
        }
    }

    fn cancel_type_relayout(&mut self) {
        if let Some(relayout) = self.type_relayout_pending.take() {
            self.canceled_jump_tags.insert(relayout.request_tag);
            self.state.set_touch_relayout_pending(false);
            self.state = self.state.restore_after_failed_open(relayout.rollback);
        }
    }

    fn relayout_scale_num(ts: display::font::TypeSettings, portrait: bool) -> u32 {
        let size_num = match ts.size {
            display::font::FontSize::Small => 8,
            display::font::FontSize::Medium => 10,
            display::font::FontSize::Large => 13,
        };
        let space_num = match ts.spacing {
            display::font::LineSpacing::Compact => 9,
            display::font::LineSpacing::Normal => 10,
            display::font::LineSpacing::Relaxed => 12,
        };
        let orient_num = if portrait { 10 } else { 9 };
        // Count margins in tenths. Narrow does not change the count.
        let margins_num = match ts.margins {
            display::font::Margins::Narrow => 10,
            display::font::Margins::Book => 11,
            display::font::Margins::Wide => 12,
        };
        (size_num * space_num * orient_num * margins_num / 10).max(1)
    }

    fn record_loaded_layout(
        &mut self,
        book_id: u32,
        pages: u32,
        complete: bool,
        chapter_pages: [u16; app_core::MAX_SD_CHAPTERS],
        ts: display::font::TypeSettings,
        portrait: bool,
    ) {
        if !ReaderSource::from_book_id(book_id).is_sd() || pages == 0 {
            return;
        }
        if complete {
            self.layout_pages
                .insert((book_id, ts, portrait), (pages, chapter_pages));
            self.partial_frontiers.remove(&(book_id, ts, portrait));
        } else {
            self.partial_frontiers
                .entry((book_id, ts, portrait))
                .and_modify(|frontier| *frontier = (*frontier).max(pages))
                .or_insert(pages);
        }
        let scale = Self::relayout_scale_num(ts, portrait);
        let base_pages = ((u64::from(pages) * 1000) / u64::from(scale))
            .max(8)
            .min(u64::from(u32::MAX)) as u32;
        let mut base_chapters = [0u16; app_core::MAX_SD_CHAPTERS];
        for (dst, &src) in base_chapters.iter_mut().zip(chapter_pages.iter()) {
            *dst = ((u64::from(src) * u64::from(base_pages)) / u64::from(pages))
                .min(u64::from(base_pages.saturating_sub(1)))
                .min(u64::from(u16::MAX)) as u16;
        }
        let should_update_base = match self.base_layout_pages.get(&book_id) {
            None => true,
            Some(&(prev_base, prev_chapters, was_complete, prev_ts, prev_portrait, prev_pages)) => {
                (complete && !was_complete)
                    || (!was_complete
                        && !complete
                        && (base_pages > prev_base
                            || (prev_ts == ts
                                && prev_portrait == portrait
                                && (pages > prev_pages
                                    || (pages == prev_pages && base_chapters != prev_chapters)))))
            }
        };
        if should_update_base {
            self.base_layout_pages.insert(
                book_id,
                (base_pages, base_chapters, complete, ts, portrait, pages),
            );
        }
    }

    fn complete_emulated_type_relayout(&mut self) {
        let Some(pending) = self.type_relayout_pending else {
            return;
        };
        let ts = pending.layout_key.1;
        let portrait = pending.layout_key.2;
        let chapters = self.state.sd_chapter_count.max(1);
        let (new_pages, chapter_pages, complete) = if let Some(&(cached_pages, cached_chapters)) =
            self.layout_pages
                .get(&pending.layout_key)
                .filter(|_| pending.cached)
        {
            (cached_pages, cached_chapters, true)
        } else {
            let scale = Self::relayout_scale_num(ts, portrait);
            let (base_pages, base_chapters, complete, _, _, _) = self
                .base_layout_pages
                .get(&pending.book_id)
                .copied()
                .unwrap_or((
                    self.state.sd_page_count.max(12),
                    self.state.sd_chapter_pages,
                    false,
                    ts,
                    portrait,
                    self.state.sd_page_count.max(12),
                ));
            let scaled_base = ((u64::from(base_pages) * u64::from(scale)) / 1000)
                .max(8)
                .min(u64::from(u32::MAX)) as u32;
            let new_pages = if complete {
                scaled_base
            } else {
                let source_ts = display::font::TypeSettings {
                    size: pending.rollback.font_size,
                    spacing: pending.rollback.line_spacing,
                    weight: pending.rollback.font_weight,
                    family: pending.rollback.font_family,
                    alignment: pending.rollback.alignment,
                    suppress_images: pending.rollback.image_mode == app_core::ImageMode::Suppress,
                    margins: pending.rollback.margins,
                    pack: pending.rollback.font_pack,
                };
                let source_scale = Self::relayout_scale_num(
                    source_ts,
                    app_core::is_portrait(pending.rollback.orientation),
                );
                let active_frontier = if pending.rollback.sd_page_count > 0 {
                    ((u64::from(pending.rollback.sd_page_count) * u64::from(scale))
                        / u64::from(source_scale.max(1)))
                    .max(8)
                    .min(u64::from(u32::MAX)) as u32
                } else {
                    0
                };
                let remembered_frontier = self
                    .partial_frontiers
                    .get(&(pending.book_id, ts, portrait))
                    .copied()
                    .unwrap_or(0);
                scaled_base.max(active_frontier).max(remembered_frontier)
            };
            let mut mapped_chapters = [0u16; app_core::MAX_SD_CHAPTERS];
            for (dst, &src) in mapped_chapters
                .iter_mut()
                .zip(base_chapters.iter())
                .take(usize::from(chapters))
            {
                *dst = ((u64::from(src) * u64::from(new_pages)) / u64::from(base_pages.max(1)))
                    .min(u64::from(new_pages.saturating_sub(1)))
                    .min(u64::from(u16::MAX)) as u16;
            }
            (new_pages, mapped_chapters, complete)
        };
        let projected = if pending.page_ratio_den > 0 {
            ((u64::from(pending.page_ratio_num) * u64::from(new_pages))
                / u64::from(pending.page_ratio_den))
            .min(u64::from(new_pages.saturating_sub(1))) as u32
        } else {
            pending.page_ratio_num.min(new_pages.saturating_sub(1))
        };
        // Rounding the independently scaled chapter starts must not turn a
        // typography edit into a chapter jump. Stay inside the old chapter.
        let current_chapter = pending.rollback.chapter.min(chapters.saturating_sub(1));
        let chapter_index = usize::from(current_chapter);
        let start = chapter_pages
            .get(chapter_index)
            .map_or(0, |&page| u32::from(page))
            .min(new_pages.saturating_sub(1));
        let end = chapter_pages
            .get(chapter_index + 1)
            .copied()
            .filter(|&page| {
                current_chapter + 1 < chapters
                    && u32::from(page) >= start
                    && (page > 0 || new_pages <= 1)
            })
            .map_or(new_pages, u32::from)
            .saturating_sub(1)
            .max(start);
        let new_page = projected.clamp(start, end);
        self.library_event(LibraryEvent::Loaded {
            book_id: pending.book_id,
            pages: new_pages,
            complete,
            chapters,
            current_chapter,
            chapter_pages,
            chapter_subsections: self.state.sd_chapter_subsections,
            position: Some(new_page),
            text_replaced: true,
            request_tag: pending.request_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
    }

    pub fn library_event(&mut self, event: LibraryEvent) {
        if self.sleeping {
            return;
        }
        // An answer may arrive after input has abandoned the Reading
        // session. It cannot roll back the user's newer navigation.
        self.retire_open_outside_reading();
        if let LibraryEvent::Loaded { request_tag, .. }
        | LibraryEvent::BookOpenFailed { request_tag, .. }
        | LibraryEvent::BookOpenUnreadable { request_tag, .. } = event
        {
            if self.canceled_jump_tags.contains(&request_tag) {
                return;
            }
        }
        if let Some((jb, tag, _)) = self.touch_jump_pending {
            if app_core::is_stale_open_reply(&event, Some(jb), Some(tag)) {
                return;
            }
        }
        if let Some(relayout) = self.type_relayout_pending {
            if app_core::is_stale_open_reply(
                &event,
                Some(relayout.book_id),
                Some(relayout.request_tag),
            ) {
                return;
            }
        }
        if let Some((ob, tag)) = self.sd_open_pending {
            if app_core::is_stale_open_reply(&event, Some(ob), Some(tag)) {
                return;
            }
        }
        match event {
            LibraryEvent::CacheCleared { request_id, ok } => {
                if self
                    .pending_clear_book
                    .is_some_and(|(pending_id, _)| pending_id == request_id)
                {
                    let (_, book_id) = self.pending_clear_book.take().unwrap();
                    if ok {
                        self.layout_pages.retain(|&(b, _, _), _| b != book_id);
                        self.partial_frontiers.retain(|&(b, _, _), _| b != book_id);
                        self.base_layout_pages.remove(&book_id);
                        if self
                            .active_book_layout
                            .is_some_and(|(b, _, _)| b == book_id)
                        {
                            self.active_book_layout = None;
                        }
                    }
                }
            }
            LibraryEvent::Scanned {
                count,
                catalog_epoch,
            } => {
                if catalog_epoch != self.state.catalog_epoch {
                    self.pending_clear_book = None;
                    self.layout_pages.clear();
                    self.partial_frontiers.clear();
                    self.base_layout_pages.clear();
                    self.active_book_layout = None;
                    self.canonical_place.clear();
                } else {
                    let row_present = |book_id: u32| {
                        ReaderSource::from_book_id(book_id)
                            .sd_index()
                            .is_some_and(|idx| idx < count)
                    };
                    if self
                        .pending_clear_book
                        .is_some_and(|(_, book_id)| !row_present(book_id))
                    {
                        self.pending_clear_book = None;
                    }
                    self.layout_pages.retain(|&(b, _, _), _| row_present(b));
                    self.partial_frontiers
                        .retain(|&(b, _, _), _| row_present(b));
                    self.base_layout_pages.retain(|&b, _| row_present(b));
                    self.canonical_place.retain(|&b, _| row_present(b));
                    if self
                        .active_book_layout
                        .is_some_and(|(b, _, _)| !row_present(b))
                    {
                        self.active_book_layout = None;
                    }
                }
            }
            _ => {}
        }
        if let LibraryEvent::Scanned { count, .. } = event {
            // A scan puts the reader at the library root, with every
            // catalogued book as a row: the shape of a card with no folders.
            self.library_entries.clear();
            self.library_folder.clear();
            self.library_parent.clear();
            self.open_book_listing = (0, Vec::new());
            self.library_root_counts = (count, count);
            self.library_entries
                .extend((0..count).map(|index| (format!("SD Book {}", index + 1), false)));
        }
        let before = self.state;
        let matched_jump = self.touch_jump_pending.is_some_and(|(book_id, tag, _)| {
            app_core::open_answered_by(&event, Some(book_id), Some(tag))
        });
        let matched_relayout = self.type_relayout_pending.is_some_and(|relayout| {
            app_core::open_answered_by(&event, Some(relayout.book_id), Some(relayout.request_tag))
        });
        let matched_open = self.sd_open_pending.is_some_and(|(book_id, tag)| {
            app_core::open_answered_by(&event, Some(book_id), Some(tag))
        });
        if matched_relayout {
            if let LibraryEvent::Loaded {
                book_id,
                pages,
                complete,
                chapter_pages,
                place_pending: true,
                ..
            } = event
            {
                // Storage still owes the anchor for this request. Adopt the
                // provisional bounds privately, without treating that page
                // as the reader's canonical place or retiring the reply tag.
                self.state = self.state.apply_library_event(self.ctx, event);
                self.record_loaded_layout(
                    book_id,
                    pages,
                    complete,
                    chapter_pages,
                    self.state.type_settings(),
                    app_core::is_portrait(self.state.orientation),
                );
                return;
            }
        }
        if matched_relayout && matches!(event, LibraryEvent::BookOpenUnreadable { .. }) {
            if let Some(relayout) = self.type_relayout_pending.take() {
                self.canceled_jump_tags.insert(relayout.request_tag);
                self.state.set_touch_relayout_pending(false);
                self.state
                    .recover_unreadable_relayout(self.ctx, relayout.rollback);
            }
        }
        let mut canceled_relayout_on_scan = false;
        let mut removed_relayout_row = false;
        if let LibraryEvent::Scanned { count, .. } = event {
            if let Some(relayout) = self.type_relayout_pending {
                let preview = self.state.apply_library_event(self.ctx, event);
                let removed_row = ReaderSource::from_book_id(relayout.book_id)
                    .sd_index()
                    .is_some_and(|idx| idx >= count);
                if preview.view != AppView::Reading
                    || preview.has_stale_touch_sd_book()
                    || removed_row
                {
                    if let Some(relayout) = self.type_relayout_pending.take() {
                        canceled_relayout_on_scan = true;
                        removed_relayout_row = removed_row;
                        self.canceled_jump_tags.insert(relayout.request_tag);
                        self.state.set_touch_relayout_pending(false);
                        self.state = self.state.restore_after_failed_open(relayout.rollback);
                    }
                }
            }
        }
        self.state = self.state.apply_library_event(self.ctx, event);
        if removed_relayout_row {
            self.state.invalidate_stale_reading_session(self.ctx);
        }
        // A book row the reducer took opens the book from the listing shown.
        let mut listing_before_pick = None;
        if let LibraryEvent::RowIsBook {
            request_id, index, ..
        } = event
        {
            let waited = before.library_browse.request_id() == Some(request_id);
            let opened = self.state.view == AppView::Reading
                && self.state.book_id == ReaderSource::sd(index).book_id();
            if waited && opened {
                let shown = self.shown_listing();
                listing_before_pick = Some(std::mem::replace(&mut self.open_book_listing, shown));
            }
        }
        // After the reducer, and only for the book it settled on. A load
        // answering a book the reader has already left would otherwise show
        // the emulated reader as ready for the one still loading.
        if let Some((jb, tag, rollback)) = self.touch_jump_pending {
            if app_core::open_answered_by(&event, Some(jb), Some(tag)) {
                self.touch_jump_pending = None;
                self.canceled_jump_tags.insert(tag);
                if let LibraryEvent::BookOpenFailed {
                    catalog_mismatch,
                    catalog_epoch,
                    ..
                } = event
                {
                    if catalog_mismatch {
                        if let Some(epoch) = catalog_epoch {
                            if epoch != self.state.catalog_epoch {
                                self.layout_pages.clear();
                                self.partial_frontiers.clear();
                                self.base_layout_pages.clear();
                                self.active_book_layout = None;
                                self.canonical_place.clear();
                            }
                            self.state.catalog_epoch = epoch;
                        }
                    }
                    if let Some(rollback) = rollback {
                        self.state = self.state.restore_after_failed_jump(rollback);
                    }
                    if catalog_mismatch || self.state.has_stale_touch_sd_book() {
                        self.state.invalidate_stale_reading_session(self.ctx);
                    }
                } else if matches!(
                    event,
                    LibraryEvent::Loaded {
                        jump_landing: app_core::JumpLanding::OriginRestored,
                        ..
                    }
                ) {
                    if let Some(rollback) = rollback {
                        self.state = self.state.recover_jump_origin(rollback);
                        self.state = self.state.apply_library_event(self.ctx, event);
                    }
                } else if matches!(event, LibraryEvent::BookOpenUnreadable { .. }) {
                    if let Some(rollback) = rollback {
                        self.state = self.state.recover_jump_origin(rollback);
                        self.state = self.state.apply_library_event(self.ctx, event);
                    }
                    self.sd_reader_status = EmulatedReaderStatus::Error;
                }
            } else if self.state.book_id != jb
                || !matches!(self.state.view, AppView::Reading | AppView::Chapters)
            {
                self.canceled_jump_tags.insert(tag);
                self.touch_jump_pending = None;
            }
        }
        if matched_relayout {
            if let Some(relayout) = self.type_relayout_pending.take() {
                self.canceled_jump_tags.insert(relayout.request_tag);
                self.state.set_touch_relayout_pending(false);
                match event {
                    LibraryEvent::Loaded {
                        book_id,
                        pages,
                        complete,
                        chapter_pages,
                        ..
                    } => {
                        self.active_book_layout =
                            Some((book_id, relayout.layout_key.1, relayout.layout_key.2));
                        self.record_loaded_layout(
                            book_id,
                            pages,
                            complete,
                            chapter_pages,
                            relayout.layout_key.1,
                            relayout.layout_key.2,
                        );
                        self.sd_reader_status = EmulatedReaderStatus::Ready;
                    }
                    LibraryEvent::BookOpenFailed {
                        catalog_mismatch,
                        catalog_epoch,
                        ..
                    } => {
                        if catalog_mismatch {
                            if let Some(epoch) = catalog_epoch {
                                if epoch != self.state.catalog_epoch {
                                    self.layout_pages.clear();
                                    self.partial_frontiers.clear();
                                    self.base_layout_pages.clear();
                                    self.canonical_place.clear();
                                }
                                self.state.catalog_epoch = epoch;
                            }
                        }
                        self.state = self.state.restore_after_failed_open(relayout.rollback);
                        if catalog_mismatch || self.state.has_stale_touch_sd_book() {
                            self.state.invalidate_stale_reading_session(self.ctx);
                        }
                    }
                    LibraryEvent::BookOpenUnreadable { .. } => {
                        self.sd_reader_status = EmulatedReaderStatus::Error;
                    }
                    _ => {}
                }
            } else if matches!(event, LibraryEvent::BookOpenUnreadable { .. }) {
                self.sd_reader_status = EmulatedReaderStatus::Error;
            }
        }
        let matched_open_layout = if matched_open {
            self.sd_open_layout
        } else {
            None
        };
        if matched_open {
            let rollback = self.sd_open_rollback.take();
            let listing_rollback = self.open_listing_rollback.take();
            self.cancel_pending_sd_open();
            if let LibraryEvent::BookOpenFailed {
                catalog_mismatch,
                catalog_epoch,
                ..
            } = event
            {
                if let Some((rollback, status)) = rollback {
                    self.state = self.state.restore_after_failed_open(rollback);
                    self.sd_reader_status = status;
                    if let Some(listing) = listing_rollback {
                        self.open_book_listing = listing;
                    }
                } else {
                    self.sd_reader_status = EmulatedReaderStatus::Error;
                }
                if catalog_mismatch {
                    if let Some(epoch) = catalog_epoch {
                        if epoch != self.state.catalog_epoch {
                            self.layout_pages.clear();
                            self.partial_frontiers.clear();
                            self.base_layout_pages.clear();
                            self.canonical_place.clear();
                        }
                        self.state.catalog_epoch = epoch;
                    }
                    self.state.invalidate_stale_reading_session(self.ctx);
                }
            }
        } else {
            self.retire_open_outside_reading();
        }
        match event {
            LibraryEvent::Loaded {
                book_id,
                pages,
                complete,
                chapter_pages,
                position,
                ..
            } if self.sd_open_pending.is_none() && book_id == self.state.book_id => {
                self.sd_reader_status = EmulatedReaderStatus::Ready;
                if app_core::ReaderSource::from_book_id(book_id).is_sd() {
                    let producing_layout = if matched_open {
                        matched_open_layout
                            .filter(|&(open_book, _, _)| open_book == book_id)
                            .map(|(_, ts, portrait)| (ts, portrait))
                    } else {
                        self.active_book_layout
                            .filter(|&(active_book, _, _)| active_book == book_id)
                            .map(|(_, ts, portrait)| (ts, portrait))
                            .or_else(|| {
                                (self.state.view == AppView::Reading
                                    && self.type_relayout_pending.is_none()
                                    && self.active_book_layout.is_none())
                                .then(|| {
                                    (
                                        self.state.type_settings(),
                                        app_core::is_portrait(self.state.orientation),
                                    )
                                })
                            })
                    };
                    if let Some((ts, portrait)) = producing_layout {
                        self.active_book_layout = Some((book_id, ts, portrait));
                        self.record_loaded_layout(
                            book_id,
                            pages,
                            complete,
                            chapter_pages,
                            ts,
                            portrait,
                        );
                    }
                    let layout = producing_layout.unwrap_or((
                        self.state.type_settings(),
                        app_core::is_portrait(self.state.orientation),
                    ));
                    let old_place = self.canonical_place.get(&book_id).copied();
                    if complete {
                        let total = pages.max(1);
                        let keep_ratio = matches!(old_place, Some(EmulatedPlace::Ratio(num, den))
                            if matched_relayout || position.is_none()
                                || (((u64::from(num) * u64::from(total)) / u64::from(den.max(1)))
                                    .min(u64::from(total.saturating_sub(1))) as u32)
                                    == self.state.page
                                || (before.book_id == book_id
                                    && before.page == self.state.page
                                    && before.page_layout == Some(self.state.layout_stamp())));
                        let matching_partial = matches!(old_place,
                            Some(EmulatedPlace::Partial { page, layout: old_layout })
                                if old_layout == layout && page == self.state.page);
                        if !keep_ratio
                            && (position.is_some() || matching_partial || matched_relayout)
                        {
                            self.canonical_place
                                .insert(book_id, EmulatedPlace::Ratio(self.state.page, total));
                        }
                    } else if matched_relayout || position.is_some() {
                        // A frontier is not a total. If this is a reopen
                        // onto the expected page of a known complete layout,
                        // keep the original ratio rather than quantizing it
                        // again when the complete report arrives.
                        let known_total = self
                            .layout_pages
                            .get(&(book_id, layout.0, layout.1))
                            .map(|&(total, _)| total.max(1));
                        let keep_ratio = matches!(old_place, Some(EmulatedPlace::Ratio(num, den))
                        if matched_relayout
                            || (matched_open && known_total.is_some_and(|total| {
                                let projected = ((u64::from(num) * u64::from(total))
                                    / u64::from(den.max(1)))
                                .min(u64::from(total.saturating_sub(1)))
                                    as u32;
                                projected == self.state.page
                                    || (before.book_id == book_id
                                        && before.page == self.state.page
                                        && before.page_layout == Some(self.state.layout_stamp()))
                            })));
                        let keep_partial = matched_relayout
                            && matches!(old_place, Some(EmulatedPlace::Partial { .. }));
                        if !keep_ratio && !keep_partial {
                            self.canonical_place.insert(
                                book_id,
                                EmulatedPlace::Partial {
                                    page: self.state.page,
                                    layout,
                                },
                            );
                        }
                    }
                }
            }
            LibraryEvent::BookOpenUnreadable { book_id, .. }
                if !matched_jump
                    && !matched_relayout
                    && self.sd_open_pending.is_none()
                    && book_id == self.state.book_id =>
            {
                self.sd_reader_status = EmulatedReaderStatus::Error;
            }
            _ => {}
        }
        // Built from what the reducer took, not from what arrived. A listing
        // answering a press the reader has moved past is refused, and reading
        // the event directly would rewrite these rows anyway, leaving the
        // emulated card showing a folder the device would not be in.
        if matches!(event, LibraryEvent::FolderListed { .. }) && self.state != before {
            if self.state.library_depth == 0 {
                self.library_root_counts = (self.state.library_count, self.state.library_books);
            }
            self.relist_entries();
        }
        // A library event can move the reader onto a different book, which
        // owes an open exactly as a keypress into Reading does.
        let command = if matched_jump
            || matched_relayout
            || matched_open
            || canceled_relayout_on_scan
            || self.touch_jump_pending.is_some()
            || self.type_relayout_pending.is_some()
            || app_core::jump_recovery_reply(&event)
        {
            None
        } else if self.state.input_model == UiInputModel::TouchFirst {
            let req_id = self.next_reader_request_id;
            let cmd = app_core::storage_command_for_transition(&before, &self.state, req_id);
            if cmd.is_some() {
                self.next_reader_request_id = req_id.wrapping_add(1).max(1);
                self.canceled_jump_tags
                    .remove(&app_core::loaded_request_tag(req_id));
            }
            cmd
        } else {
            storage_command_for_transition(before, self.state)
        };
        if let Some(command) = command {
            if matches!(command, StorageCommand::OpenBook { .. }) {
                if self.state.input_model == UiInputModel::TouchFirst {
                    self.track_touch_open(&before, &command);
                    self.open_listing_rollback = listing_before_pick;
                } else {
                    self.cancel_pending_sd_open();
                    self.active_book_layout = None;
                    self.sd_reader_status = EmulatedReaderStatus::Loading;
                }
            }
            self.last_storage = Some(command);
        }
        if self.touch_jump_pending.is_none() && self.type_relayout_pending.is_none() {
            self.render(app_core::RenderKind::Page);
            // The firmware ends a light drag on a library redraw, the one
            // that keeps the hub's frame included.
            if self.edge_slide.is_active() {
                let eff = self.edge_slide.force_finalize(&self.state);
                self.record_edge_slide_effect(eff);
            }
        }
        // A scan says how many books the catalog holds; what the Library
        // screen shows is a folder listing, which the storage task sends
        // straight after. Mirrored here so a scripted scan leaves the same
        // state a real one does.
        if let LibraryEvent::Scanned { count, .. } = event {
            self.library_event(LibraryEvent::FolderListed {
                request_id: None,
                // A scripted scan repositions to the root, retiring the rows
                // the reader was looking at, the way a real one does.
                browse_epoch: self.state.library_browse_epoch.wrapping_add(1),
                depth: 0,
                count,
                books: count,
                selection: self.state.selection,
            });
        }
    }

    /// A rescan's progress repaint, as the firmware's display task paints it
    /// mid-scan: only the note's line is redrawn over the frame on the glass,
    /// on a fast refresh, and only while that frame is the note.
    pub fn rescan_progress(&mut self, percent: u8) -> bool {
        if self.sleeping {
            return false;
        }
        let Some(request) = self.refresh_planner.rescan_progress_frame(percent) else {
            return false;
        };
        self.fb.copy_from(&self.prev_fb);
        ui::app_render::render_library_rescan_progress(&mut self.fb, request);
        ui::app_render::rescan_plate_hit_map(request, &mut self.displayed_hit_map);
        let mode = self.refresh_planner.mode_for(request);
        let flushed = self
            .panel
            .flush(&self.fb, &self.prev_fb, mode, self.prev_prestaged)
            .expect("panel flush");
        // The X3 promotes Fast to FastClean when its charge pump is off.
        // Account for the waveform that ran, not the mode requested.
        self.refresh_planner
            .record_render(request, flushed.effective_mode);
        self.prev_fb.copy_from(&self.fb);
        self.fb_revision = self.fb_revision.wrapping_add(1);
        self.refresh_count += 1;
        // A plate: held, and no software prestage follows it. On X3 all
        // completed refreshes synchronize old RAM; X4 remains conservative.
        self.panel.settle(flushed.settle_ms).expect("panel settle");
        self.prev_prestaged = flushed.old_plane_synced;
        true
    }

    /// The percentage the frame on the glass shows, if it is a rescan note.
    pub fn rescan_percent_shown(&self) -> Option<u8> {
        self.refresh_planner
            .last_request()
            .and_then(|request| request.footer_percent)
    }

    pub fn sync_event(&mut self, event: app_core::SyncEvent) {
        if self.sleeping {
            return;
        }
        self.state = self.state.apply_sync_event(event);
        if self.touch_jump_pending.is_some() || self.type_relayout_pending.is_some() {
            return;
        }
        self.render(app_core::RenderKind::Page);
    }

    /// The request id of the per-book action currently in flight, if any.
    pub fn outstanding_request(&self) -> Option<u32> {
        match self.state.library_menu {
            app_core::LibraryMenu::Busy { request_id, .. } => Some(request_id),
            _ => None,
        }
    }

    /// Currently tracked TouchHub jump `(book_id, request_tag)` if one is pending.
    pub(crate) fn pending_touch_jump(&self) -> Option<(u32, u16)> {
        self.touch_jump_pending
            .map(|(book_id, tag, _)| (book_id, tag))
    }

    /// The active tagged reader request, for scenario events with no tag.
    pub(crate) fn pending_reader_reply(&self) -> Option<(u32, u16)> {
        self.type_relayout_pending
            .map(|relayout| (relayout.book_id, relayout.request_tag))
            .or_else(|| self.pending_touch_jump())
            .or(self.sd_open_pending)
    }

    pub fn set_hold_storage(&mut self, hold: bool) {
        self.hold_storage = hold;
    }

    pub fn state(&self) -> app_core::ReaderState {
        self.state
    }

    pub fn panel(&self) -> &PanelModel {
        &self.panel
    }

    pub fn sleeping(&self) -> bool {
        self.sleeping
    }

    pub fn framebuffer(&self) -> &display::fb::Framebuffer {
        &self.fb
    }

    pub fn pending_storage_name(&self) -> Option<&'static str> {
        match self.last_storage {
            Some(StorageCommand::LoadCatalogCache) => Some("LoadCatalogCache"),
            Some(StorageCommand::RefreshCatalog) => Some("RefreshCatalog"),
            Some(StorageCommand::OpenBook { .. }) => Some("OpenBook"),
            Some(StorageCommand::ExtendSection { .. }) => Some("ExtendSection"),
            Some(StorageCommand::StoreProgress { .. }) => Some("StoreProgress"),
            Some(StorageCommand::StoreSettings { .. }) => Some("StoreSettings"),
            Some(StorageCommand::StoreFrontlight(_)) => Some("StoreFrontlight"),
            Some(StorageCommand::LoanSyncMemory) => Some("LoanSyncMemory"),
            Some(StorageCommand::StoreWifiCredentials(_)) => Some("StoreWifiCredentials"),
            Some(StorageCommand::StoreWifiApHint { .. }) => Some("StoreWifiApHint"),
            Some(StorageCommand::ForgetWifiCredentials) => Some("ForgetWifiCredentials"),
            Some(StorageCommand::ReceiveUpload) => Some("ReceiveUpload"),
            Some(StorageCommand::LoadChapters { .. }) => Some("LoadChapters"),
            Some(StorageCommand::JumpChapter { .. }) => Some("JumpChapter"),
            Some(StorageCommand::ClearBookCache { .. }) => Some("ClearBookCache"),
            Some(StorageCommand::ChooseLibraryRow { .. }) => Some("ChooseLibraryRow"),
            Some(StorageCommand::LeaveLibraryFolder { .. }) => Some("LeaveLibraryFolder"),
            Some(StorageCommand::AdoptTitleIndex { .. }) => Some("AdoptTitleIndex"),
            Some(StorageCommand::ShowBookFolder { .. }) => Some("ShowBookFolder"),
            None => None,
        }
    }

    pub fn reader_status_name(&self) -> &'static str {
        match self.sd_reader_status {
            EmulatedReaderStatus::Empty => "Empty",
            EmulatedReaderStatus::Loading => "Loading",
            EmulatedReaderStatus::Ready => "Ready",
            EmulatedReaderStatus::Error => "Error",
        }
    }

    fn render(&mut self, kind: app_core::RenderKind) {
        // The firmware stamps the clock's reading where it sends a render.
        let clocked = self.state.with_clock(self.wall_clock_now());
        let request = clocked.render_request(kind);
        // The firmware keeps the frame through a hub repaint that changes
        // only the light, so a finger on a light track keeps its drag.
        let light_repaint = self
            .refresh_planner
            .last_request()
            .is_some_and(|shown| app_core::render_is_hub_light_repaint(&shown, &request))
            && self.displayed_hit_map.is_hub_with_light_tracks();
        let shown_map = self.displayed_hit_map;
        if !light_repaint {
            self.cancel_active_touch_for_conflict();
            self.frame_epoch = self.frame_epoch.wrapping_add(1);
        }
        self.step_repaint_at_ms = None;
        self.read_wall_clock();
        let request = self.state.render_request(kind);
        let loading_plate = request.view == AppView::Reading
            && ReaderSource::from_book_id(request.book_id).is_sd()
            && self.sd_reader_status != EmulatedReaderStatus::Ready
            && self.type_relayout_pending.is_none();
        let mut shows_cover = false;
        if loading_plate {
            // This stand-in plate has always been drawn in raw buffer
            // coordinates (the old pipeline never flipped this branch), and
            // the framebuffer now remembers the previous render's frame.
            self.fb.set_frame(display::fb::FbFrame::Native);
            self.fb.clear(true);
            let message = if self.sd_reader_status == EmulatedReaderStatus::Error {
                "EPUB UNREADABLE"
            } else {
                "OPENING EPUB"
            };
            display::render::draw_ascii(&mut self.fb, message, 20, 72, false);
            self.displayed_hit_map = HitMap::empty_plate(request.orientation, request.view);
        } else {
            let open_row = self.open_library_row();
            shows_cover = crate::render::render_request_with_hit_map(
                &mut self.fb,
                &self.state,
                request,
                &self.library_entries,
                open_row,
                &self.library_folder,
                &self.chapter_titles,
                &self.font_packs,
                &self.card_book,
                &mut self.displayed_hit_map,
            );
        }
        // The emulator matches the firmware's display task here. Home takes the
        // same refresh with a cover as without one, and the frame after a cover
        // cleans. The cover is the emulator's one picture.
        let mode = if light_repaint {
            self.refresh_planner.mode_for_light_repaint(request)
        } else if shows_cover {
            self.refresh_planner.mode_for_cover_frame(request)
        } else {
            self.refresh_planner.mode_for_frame(request, false)
        };
        // A repaint that moved a target is a new frame after all.
        if light_repaint && !shown_map.lays_out_like(&self.displayed_hit_map) {
            self.cancel_active_touch_for_conflict();
            self.frame_epoch = self.frame_epoch.wrapping_add(1);
        }
        let flushed = self
            .panel
            .flush(&self.fb, &self.prev_fb, mode, self.prev_prestaged)
            .expect("panel flush");
        // The X3 promotes Fast to FastClean when its charge pump is off.
        // Account for the waveform that ran, not the mode requested.
        if loading_plate {
            self.refresh_planner
                .record_loading_plate(request, flushed.effective_mode);
        } else if light_repaint {
            self.refresh_planner
                .record_light_repaint(request, flushed.effective_mode);
        } else {
            self.refresh_planner.record_render_showing(
                request,
                flushed.effective_mode,
                shows_cover,
            );
        }
        self.prev_fb.copy_from(&self.fb);
        self.fb_revision = self.fb_revision.wrapping_add(1);
        self.refresh_count += 1;
        // The firmware's order (`fw::tasks::display`): report the frame, then
        // hold the interval, then prestage. The model rejects a plane write
        // taken inside it, so dropping this line fails the panel tests.
        self.panel.settle(flushed.settle_ms).expect("panel settle");
        if let Some(prompt_id) = request.firmware_prompt_id() {
            self.state = self.state.apply_firmware_prompt_shown(prompt_id);
        }
        // Only flushes that explicitly synchronized the old plane can
        // omit a subsequent prestage; others need the software write.
        self.prev_prestaged =
            flushed.old_plane_synced || self.panel.prestage_previous(&self.fb).is_ok();
    }

    fn sleep_panel(&mut self) {
        self.cancel_active_touch_for_conflict();
        self.step_repaint_at_ms = None;
        self.frame_epoch = self.frame_epoch.wrapping_add(1);
        self.displayed_hit_map = HitMap::EMPTY;
        let open_row = self.open_library_row();
        crate::render::render_sleep(
            &mut self.fb,
            &self.state,
            self.state.render_request(app_core::RenderKind::Page),
            &self.library_entries,
            open_row,
            &self.library_folder,
            &self.card_book,
        );
        #[cfg(feature = "device-x3")]
        let sleep_mode = display::epd::RefreshMode::PowerDown;
        #[cfg(not(feature = "device-x3"))]
        let sleep_mode = display::epd::RefreshMode::Full;
        let flushed = self
            .panel
            .flush(&self.fb, &self.prev_fb, sleep_mode, self.prev_prestaged)
            .expect("panel sleep flush");
        self.prev_fb.copy_from(&self.fb);
        self.fb_revision = self.fb_revision.wrapping_add(1);
        self.refresh_count += 1;
        self.prev_prestaged = false;
        // Both Full and PowerDown settle between their two refreshes, not
        // after the flush. Still honor the result returned by the plan.
        self.panel
            .settle(flushed.settle_ms)
            .expect("panel sleep settle");
        self.panel.deep_sleep().expect("panel deep sleep");
        self.refresh_planner.record_sleep(true);
        // prev_fb holds the sleep screen on the panel, so the wake is a page turn.
        self.refresh_planner.hold_sleep_frame();
    }
}

fn storage_command_for_transition(
    previous: app_core::ReaderState,
    next: app_core::ReaderState,
) -> Option<StorageCommand> {
    let index = ReaderSource::from_book_id(next.book_id).sd_index()?;
    if next.view != AppView::Reading {
        return None;
    }

    if previous.book_id != next.book_id
        || previous.chapter != next.chapter
        || previous.view != AppView::Reading
    {
        return Some(StorageCommand::OpenBook {
            // The emulated shelf is one catalog that stands still, so no open
            // here is fenced to a generation it could fall out of.
            catalog_epoch: None,
            request_id: 0,
            book_id: next.book_id,
            index,
            chapter: next.chapter,
            target_pages: 5,
            type_settings: next.type_settings(),
            font_list: next.persisted().font_list,
            portrait: app_core::is_portrait(next.orientation),
            previous: (previous.book_id != next.book_id).then(|| previous.persisted()),
            pointer: None,
            // The emulator has no card, so no copy has a stored place to
            // resolve; its opens land on the page they name.
            resolve_place: false,
            resume_at_start: true,
        });
    }

    if next.page.saturating_add(2) >= next.sd_page_count {
        return Some(StorageCommand::ExtendSection {
            request_id: 0,
            book_id: next.book_id,
            index,
            catalog_epoch: None,
            chapter: next.chapter,
            target_pages: next.page.saturating_add(5).min(u16::MAX as u32) as u16,
            type_settings: next.type_settings(),
            portrait: app_core::is_portrait(next.orientation),
        });
    }

    if previous.page != next.page {
        return Some(StorageCommand::StoreProgress {
            state: next.persisted(),
            catalog_epoch: None,
        });
    }

    None
}

/// Maps a pointer position inside the displayed native panel rectangle onto
/// logical drawing-frame coordinates by inverting `FbFrame::map_to_native`
/// against `framebuffer_to_color_image`'s raw native buffer.
#[expect(clippy::too_many_arguments)] // Pointer coordinates, displayed rect bounds, frame orientation, and clamp flag.
pub fn gui_pointer_to_logical(
    pos_x: f32,
    pos_y: f32,
    rect_min_x: f32,
    rect_min_y: f32,
    rect_w: f32,
    rect_h: f32,
    frame: FbFrame,
    clamp: bool,
) -> Option<TouchPoint> {
    if !pos_x.is_finite()
        || !pos_y.is_finite()
        || !rect_w.is_finite()
        || !rect_h.is_finite()
        || rect_w <= 0.0
        || rect_h <= 0.0
    {
        return None;
    }
    let raw_u = (pos_x - rect_min_x) / rect_w;
    let raw_v = (pos_y - rect_min_y) / rect_h;
    if !clamp && (!(0.0..1.0).contains(&raw_u) || !(0.0..1.0).contains(&raw_v)) {
        return None;
    }
    let u = raw_u.clamp(0.0, 0.999_999);
    let v = raw_v.clamp(0.0, 0.999_999);
    let nx = ((u * display::WIDTH as f32).floor() as usize).min(display::WIDTH - 1);
    let ny = ((v * display::HEIGHT as f32).floor() as usize).min(display::HEIGHT - 1);
    let (lx, ly) = frame.native_to_frame(nx, ny)?;
    Some(TouchPoint::new(lx as u16, ly as u16))
}

#[cfg(feature = "gui")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CompanionSkip {
    None,
    Active,
    UnobservableRelease,
}

#[cfg(feature = "gui")]
#[derive(Default)]
struct GuiTouchBridge {
    pointer_down: bool,
    active_touch_id: Option<(egui::TouchDeviceId, egui::TouchId)>,
    last_gui_point: Option<TouchPoint>,
    last_rect: Option<egui::Rect>,
    companion_touch_id: Option<(egui::TouchDeviceId, egui::TouchId)>,
    // egui's aggregate primary_down can be cleared by a finger's release.
    // Once ambiguous, recover on a genuine release, loss, fresh press,
    // or the recognizer's stationary timeout.
    mouse_pointer_state_ambiguous: bool,
    // Independent of button state: a genuine mouse move restores the
    // backend's pointer position, but not its aggregate button state.
    mouse_position_ambiguous: bool,
    mouse_release_unobservable: bool,
    ambiguous_since_ms: Option<u32>,
    hold_test_enabled: bool,
    hold_test_recognized: bool,
}

#[cfg(feature = "gui")]
impl GuiTouchBridge {
    fn reset(&mut self) {
        self.pointer_down = false;
        self.active_touch_id = None;
        self.last_gui_point = None;
        self.mouse_pointer_state_ambiguous = false;
        self.mouse_position_ambiguous = false;
        self.mouse_release_unobservable = false;
        self.ambiguous_since_ms = None;
    }

    fn cancel_active(&mut self, emulator: &mut Emulator, now_ms: u32) {
        if self.pointer_down || emulator.touch_phase() != RecognizerPhase::Idle {
            emulator.touch_cancel();
            emulator.touch_up(None, now_ms);
            self.reset();
        }
    }

    fn note_ambiguous_mouse(&mut self, emulator: &mut Emulator, now_ms: u32) {
        self.mouse_pointer_state_ambiguous = true;
        self.mouse_position_ambiguous = true;
        if self.ambiguous_since_ms.is_none() {
            self.ambiguous_since_ms = Some(now_ms);
        }
        emulator.disarm_touch_hold();
    }

    fn expire_stale_or_ambiguous_mouse(&mut self, emulator: &mut Emulator, now_ms: u32) {
        if self.pointer_down
            && self.active_touch_id.is_none()
            && (emulator.touch_phase() == RecognizerPhase::Stale
                || self.ambiguous_since_ms.is_some_and(|since| {
                    app_core::touch::elapsed_ms(now_ms, since)
                        >= emulator.touch_config().max_stationary_hold_ms
                }))
        {
            let _ = emulator.touch_tick(now_ms);
            self.cancel_active(emulator, now_ms);
        }
    }

    fn record_hold_result(&mut self, event: Option<GestureEvent>) {
        if self.hold_test_enabled && matches!(event, Some(GestureEvent::LongPress { .. })) {
            self.hold_test_recognized = true;
        }
    }

    fn set_hold_test_enabled(&mut self, enabled: bool, emulator: &mut Emulator, now_ms: u32) {
        self.cancel_active(emulator, now_ms);
        self.hold_test_enabled = enabled;
        self.hold_test_recognized = false;
    }

    fn record_hold_if_unambiguous(&mut self, event: Option<GestureEvent>) {
        if !(self.active_touch_id.is_none() && self.mouse_pointer_state_ambiguous) {
            self.record_hold_result(event);
        }
    }

    fn handle_move(&mut self, emulator: &mut Emulator, pt: TouchPoint, now_ms: u32) {
        let event = if self.last_gui_point != Some(pt) {
            self.last_gui_point = Some(pt);
            emulator.touch_move(pt.x, pt.y, now_ms)
        } else {
            emulator.touch_tick(now_ms)
        };
        self.record_hold_if_unambiguous(event);
    }

    fn hold_target(&self, pt: TouchPoint) -> Option<display::Rect> {
        // Milestone 1 has no hold-capable legacy actions. Use the same explicit
        // test rectangle as the scripted hold scenario, only when opted in.
        let target = display::Rect::new(150, 150, 120, 120);
        (self.hold_test_enabled && target.contains(pt.x, pt.y)).then_some(target)
    }

    // egui-winit 0.31 emits Touch followed immediately by its companion
    // pointer events. Consume only that sequence, not other mouse events
    // in the batch. Track the backend's emulated pointer independently of
    // which contact owns the emulator gesture.
    fn skip_touch_companions(
        &mut self,
        events: &mut std::iter::Peekable<std::slice::Iter<'_, egui::Event>>,
        device_id: egui::TouchDeviceId,
        id: egui::TouchId,
        phase: egui::TouchPhase,
        pos: egui::Pos2,
    ) -> CompanionSkip {
        let key = (device_id, id);
        // The backend also emits move/end/cancel companions when no touch
        // owns its pointer (e.g. a second finger outlives the first).
        let may_emit = self.companion_touch_id.is_none() || self.companion_touch_id == Some(key);
        let mut skipped = false;
        match phase {
            egui::TouchPhase::Start => {
                let mut lookahead = events.clone();
                if may_emit
                    && matches!(lookahead.next(), Some(egui::Event::PointerMoved(p)) if *p == pos)
                    && matches!(
                        lookahead.next(),
                        Some(egui::Event::PointerButton {
                            pos: p,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            ..
                        }) if *p == pos
                    )
                {
                    events.next();
                    events.next();
                    self.companion_touch_id = Some(key);
                    skipped = true;
                }
            }
            egui::TouchPhase::Move if may_emit => {
                skipped = events
                    .next_if(|ev| matches!(ev, egui::Event::PointerMoved(p) if *p == pos))
                    .is_some();
            }
            egui::TouchPhase::End | egui::TouchPhase::Cancel if may_emit => {
                self.companion_touch_id = None;
                if phase == egui::TouchPhase::End {
                    // The backend uses its last pointer position for release,
                    // not necessarily the final native touch position.
                    let mut lookahead = events.clone();
                    if matches!(
                        lookahead.next(),
                        Some(egui::Event::PointerButton {
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            ..
                        })
                    ) && matches!(lookahead.next(), Some(egui::Event::PointerGone))
                    {
                        events.next();
                        skipped = true;
                    }
                }
                skipped |= events
                    .next_if(|ev| matches!(ev, egui::Event::PointerGone))
                    .is_some();
                if skipped {
                    return CompanionSkip::UnobservableRelease;
                }
            }
            _ => {}
        }
        if skipped {
            CompanionSkip::Active
        } else {
            CompanionSkip::None
        }
    }

    #[expect(clippy::too_many_arguments)] // Event batch, window focus/pointer state, panel rects, epoch, and timestamp.
    fn process_events(
        &mut self,
        emulator: &mut Emulator,
        events: &[egui::Event],
        focused: bool,
        primary_down: bool,
        rect: egui::Rect,
        admit_rect: egui::Rect,
        displayed_epoch: Option<u32>,
        now_ms: u32,
    ) {
        let rect_changed = self.last_rect.is_some_and(|prev| prev != rect);
        self.last_rect = Some(rect);
        if !focused || rect_changed {
            self.cancel_active(emulator, now_ms);
        }
        // Expire stale or timed-out ambiguous mouse ownership before processing
        // this batch so a native Touch::Start arriving right at the deadline is
        // admitted instead of rejected by stale mouse state.
        self.expire_stale_or_ambiguous_mouse(emulator, now_ms);
        let mut saw_activity = false;
        self.mouse_release_unobservable = false;
        let mut events = events.iter().peekable();
        while let Some(event) = events.next() {
            if let egui::Event::Touch {
                device_id,
                id,
                phase,
                pos,
                ..
            } = *event
            {
                match self.skip_touch_companions(&mut events, device_id, id, phase, pos) {
                    CompanionSkip::None => {}
                    CompanionSkip::Active => {
                        if self.pointer_down && self.active_touch_id.is_none() {
                            self.note_ambiguous_mouse(emulator, now_ms);
                        }
                    }
                    CompanionSkip::UnobservableRelease => {
                        if self.pointer_down && self.active_touch_id.is_none() {
                            self.note_ambiguous_mouse(emulator, now_ms);
                            self.mouse_release_unobservable = true;
                        }
                    }
                }
            }
            if !focused {
                continue;
            }
            let frame = emulator.framebuffer().frame();
            let frame_changed = displayed_epoch != Some(emulator.frame_epoch);
            match *event {
                egui::Event::Touch {
                    device_id,
                    id,
                    phase,
                    pos,
                    ..
                } => match phase {
                    egui::TouchPhase::Start => {
                        if !frame_changed
                            && !rect_changed
                            && !self.pointer_down
                            && self.active_touch_id.is_none()
                            && admit_rect.contains(pos)
                        {
                            if let Some(pt) = gui_pointer_to_logical(
                                pos.x,
                                pos.y,
                                rect.min.x,
                                rect.min.y,
                                rect.width(),
                                rect.height(),
                                frame,
                                false,
                            ) {
                                self.pointer_down = true;
                                self.active_touch_id = Some((device_id, id));
                                self.last_gui_point = Some(pt);
                                self.hold_test_recognized = false;
                                emulator.touch_down(pt.x, pt.y, now_ms, self.hold_target(pt));
                                saw_activity = true;
                            }
                        }
                    }
                    egui::TouchPhase::Move => {
                        if self.pointer_down && self.active_touch_id == Some((device_id, id)) {
                            if let Some(pt) = gui_pointer_to_logical(
                                pos.x,
                                pos.y,
                                rect.min.x,
                                rect.min.y,
                                rect.width(),
                                rect.height(),
                                frame,
                                true,
                            ) {
                                self.handle_move(emulator, pt, now_ms);
                                saw_activity = true;
                            }
                        }
                    }
                    egui::TouchPhase::End => {
                        if self.pointer_down && self.active_touch_id == Some((device_id, id)) {
                            let up_pt = gui_pointer_to_logical(
                                pos.x,
                                pos.y,
                                rect.min.x,
                                rect.min.y,
                                rect.width(),
                                rect.height(),
                                frame,
                                true,
                            );
                            let event = emulator.touch_up(up_pt.map(|p| (p.x, p.y)), now_ms);
                            self.record_hold_result(event);
                            self.reset();
                            saw_activity = true;
                        }
                    }
                    egui::TouchPhase::Cancel => {
                        if self.active_touch_id == Some((device_id, id)) {
                            self.cancel_active(emulator, now_ms);
                            saw_activity = true;
                        }
                    }
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    ..
                } => {
                    if pressed {
                        // A new genuine mouse press proves the previous mouse
                        // contact ended, even if egui dropped its release.
                        if self.pointer_down
                            && self.active_touch_id.is_none()
                            && (self.mouse_pointer_state_ambiguous
                                || emulator.touch_phase() == RecognizerPhase::Stale)
                        {
                            self.cancel_active(emulator, now_ms);
                        }
                        if !frame_changed
                            && !rect_changed
                            && !self.pointer_down
                            && self.active_touch_id.is_none()
                            && admit_rect.contains(pos)
                        {
                            if let Some(pt) = gui_pointer_to_logical(
                                pos.x,
                                pos.y,
                                rect.min.x,
                                rect.min.y,
                                rect.width(),
                                rect.height(),
                                frame,
                                false,
                            ) {
                                self.pointer_down = true;
                                self.last_gui_point = Some(pt);
                                self.hold_test_recognized = false;
                                emulator.touch_down(pt.x, pt.y, now_ms, self.hold_target(pt));
                                saw_activity = true;
                            }
                        }
                    } else if self.pointer_down && self.active_touch_id.is_none() {
                        // A touch companion can replace egui's stored pointer
                        // position. None tells the recognizer to use its last
                        // genuine mouse sample rather than the finger's point.
                        let up_pt = if self.mouse_position_ambiguous {
                            None
                        } else {
                            gui_pointer_to_logical(
                                pos.x,
                                pos.y,
                                rect.min.x,
                                rect.min.y,
                                rect.width(),
                                rect.height(),
                                frame,
                                true,
                            )
                        };
                        let event = emulator.touch_up(up_pt.map(|p| (p.x, p.y)), now_ms);
                        self.record_hold_result(event);
                        self.reset();
                        saw_activity = true;
                    }
                }
                egui::Event::PointerMoved(pos) => {
                    if self.pointer_down && self.active_touch_id.is_none() {
                        self.mouse_position_ambiguous = false;
                        // A genuine move restores egui-winit's stored pointer
                        // position, making a subsequent release observable.
                        // Button ownership itself remains ambiguous.
                        self.mouse_release_unobservable = false;
                        if let Some(pt) = gui_pointer_to_logical(
                            pos.x,
                            pos.y,
                            rect.min.x,
                            rect.min.y,
                            rect.width(),
                            rect.height(),
                            frame,
                            true,
                        ) {
                            self.handle_move(emulator, pt, now_ms);
                            saw_activity = true;
                        }
                    }
                }
                egui::Event::PointerGone => {
                    if self.active_touch_id.is_none()
                        && (self.pointer_down || emulator.touch_phase() != RecognizerPhase::Idle)
                    {
                        self.cancel_active(emulator, now_ms);
                        saw_activity = true;
                    }
                }
                egui::Event::WindowFocused(false) => {
                    self.cancel_active(emulator, now_ms);
                    saw_activity = true;
                }
                _ => {}
            }
        }
        if self.mouse_release_unobservable && self.pointer_down && self.active_touch_id.is_none() {
            // A companion Touch::End/Cancel clears egui-winit's stored pointer
            // position, making any subsequent stationary mouse release
            // unobservable across frames. Cancel rather than stranding ownership.
            self.cancel_active(emulator, now_ms);
        } else if self.pointer_down
            && self.active_touch_id.is_none()
            && !primary_down
            && !self.mouse_pointer_state_ambiguous
        {
            self.cancel_active(emulator, now_ms);
        } else if self.pointer_down && !saw_activity {
            self.record_hold_if_unambiguous(emulator.touch_tick(now_ms));
        }
        self.mouse_release_unobservable = false;
        self.expire_stale_or_ambiguous_mouse(emulator, now_ms);
    }
}

#[cfg(feature = "gui")]
#[derive(Default)]
struct FrameUploadState {
    uploaded_revision: Option<u64>,
    uploaded_epoch: Option<u32>,
}

#[cfg(feature = "gui")]
impl FrameUploadState {
    /// Records a newly rendered framebuffer if needed and returns
    /// `(needs_upload, displayed_epoch)` where `displayed_epoch` is the epoch
    /// that was already shown before this update.
    fn begin_update(
        &mut self,
        has_texture: bool,
        fb_revision: u64,
        frame_epoch: u32,
    ) -> (bool, Option<u32>) {
        let displayed_epoch = self.uploaded_epoch;
        let needs_upload = self.uploaded_revision != Some(fb_revision) || !has_texture;
        if needs_upload {
            self.uploaded_revision = Some(fb_revision);
            self.uploaded_epoch = Some(frame_epoch);
        }
        (needs_upload, displayed_epoch)
    }

    fn is_stale(&self, fb_revision: u64) -> bool {
        self.uploaded_revision != Some(fb_revision)
    }
}

#[cfg(feature = "gui")]
struct EmulatorApp {
    emulator: Emulator,
    texture: Option<egui::TextureHandle>,
    frame_upload: FrameUploadState,
    started_at: std::time::Instant,
    touch_bridge: GuiTouchBridge,
}

#[cfg(feature = "gui")]
impl EmulatorApp {
    fn new(sd_root: Option<PathBuf>, input_model: UiInputModel) -> Self {
        let mut emulator = Emulator::boot_with_options(
            sd_root,
            input_model,
            input_model == UiInputModel::TouchFirst,
        );
        // The touch board has a clock. It starts with no time, as the
        // device's does until its reader sets one in Settings.
        if input_model == UiInputModel::TouchFirst {
            emulator.set_wall_clock(app_core::WallClock::UNSET);
        }
        Self {
            emulator,
            texture: None,
            frame_upload: FrameUploadState::default(),
            started_at: std::time::Instant::now(),
            touch_bridge: GuiTouchBridge::default(),
        }
    }

    fn now_ms(&self) -> u32 {
        (self.started_at.elapsed().as_millis() & 0xFFFF_FFFF) as u32
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let bindings = [
            (egui::Key::Q, Button::Power),
            (egui::Key::Escape, Button::Back),
            (egui::Key::Enter, Button::Confirm),
            (egui::Key::ArrowLeft, Button::PagePrevious),
            (egui::Key::ArrowRight, Button::PageNext),
        ];
        let now_ms = self.now_ms();
        for (key, button) in bindings {
            if ctx.input(|input| input.key_pressed(key)) {
                self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                self.emulator.input(button);
            }
        }
    }
}

#[cfg(feature = "gui")]
impl eframe::App for EmulatorApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (needs_upload, displayed_epoch) = self.frame_upload.begin_update(
            self.texture.is_some(),
            self.emulator.fb_revision(),
            self.emulator.frame_epoch,
        );
        if needs_upload {
            let image = framebuffer_to_color_image(self.emulator.framebuffer());
            match &mut self.texture {
                Some(texture) => texture.set(image, egui::TextureOptions::NEAREST),
                None => {
                    self.texture = Some(ctx.load_texture(
                        "x4-framebuffer",
                        image,
                        egui::TextureOptions::NEAREST,
                    ));
                }
            }
        }
        // The window sleeps between events, so the emulated clock moves
        // before a key or a sidebar control draws a frame with the time.
        let now_ms = self.now_ms();
        self.emulator.advance_clock(now_ms);
        self.handle_keys(ctx);

        egui::SidePanel::right("state").show(ctx, |ui| {
            let state = self.emulator.state();
            ui.heading("X4 Emulator");
            ui.label(format!("View: {:?}", state.view));
            ui.label(format!("Book: {}", state.book_id));
            ui.label(format!("Chapter: {}", state.chapter));
            ui.label(format!("Page: {}", state.page));
            ui.label(format!("Selection: {}", state.selection));
            ui.label(format!("Battery: {}%", state.battery_percent));
            ui.label(format!(
                "Refresh: {:?}",
                self.emulator.panel().last_refresh()
            ));
            ui.separator();
            ui.label("Keys");
            ui.label("Q Power");
            ui.label("Esc Back");
            ui.label("Enter Confirm");
            ui.label("Left Page Previous");
            ui.label("Right Page Next");
            ui.horizontal(|ui| {
                if ui.button("Back").clicked() {
                    self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                    self.emulator.input(Button::Back);
                }
                if ui.button("OK").clicked() {
                    self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                    self.emulator.input(Button::Confirm);
                }
            });
            ui.horizontal(|ui| {
                if ui.button("Prev").clicked() {
                    self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                    self.emulator.input(Button::Previous);
                }
                if ui.button("Next").clicked() {
                    self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                    self.emulator.input(Button::Next);
                }
            });
            if ui.button("Power").clicked() {
                self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                self.emulator.input(Button::Power);
            }
            ui.add_space(6.0);
            if ui
                .add_sized([120.0, 44.0], egui::Button::new("Home Pad"))
                .clicked()
            {
                self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                self.emulator.home_tap();
            }
            ui.horizontal(|ui| {
                ui.label("Model:");
                let mut model = state.input_model;
                let bezel_clicked = ui
                    .selectable_value(&mut model, UiInputModel::BezelKeys, "BezelKeys")
                    .clicked();
                let touch_clicked = ui
                    .selectable_value(&mut model, UiInputModel::TouchFirst, "TouchFirst")
                    .clicked();
                if bezel_clicked || touch_clicked {
                    self.touch_bridge.cancel_active(&mut self.emulator, now_ms);
                    self.emulator.switch_board(model);
                }
            });
            ui.separator();
            let mut hold_test_enabled = self.touch_bridge.hold_test_enabled;
            if ui
                .checkbox(&mut hold_test_enabled, "Enable hold test")
                .changed()
            {
                self.touch_bridge.set_hold_test_enabled(
                    hold_test_enabled,
                    &mut self.emulator,
                    now_ms,
                );
            }
            if self.touch_bridge.hold_test_enabled {
                ui.label("Hold target: logical x/y 150..270");
                ui.label(if self.touch_bridge.hold_test_recognized {
                    "Hold recognized"
                } else {
                    "Hold not recognized"
                });
            }
            ui.separator();
            ui.label("Panel history");
            for entry in self.emulator.panel().history().iter().rev().take(12).rev() {
                ui.label(entry);
            }
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(texture) = &self.texture {
                let available = ui.available_size();
                let scale = (available.x / WIDTH as f32)
                    .min(available.y / HEIGHT as f32)
                    .max(1.0);
                let size = egui::Vec2::new(WIDTH as f32 * scale, HEIGHT as f32 * scale);
                let response = ui.add(
                    egui::Image::new((texture.id(), size)).sense(egui::Sense::click_and_drag()),
                );
                let admit_rect = response.rect.intersect(ui.clip_rect());
                let (events, focused, primary_down) =
                    ctx.input(|i| (i.events.clone(), i.focused, i.pointer.primary_down()));
                self.touch_bridge.process_events(
                    &mut self.emulator,
                    &events,
                    focused,
                    primary_down,
                    response.rect,
                    admit_rect,
                    displayed_epoch,
                    now_ms,
                );
                self.emulator.advance_clock(now_ms);
                if self.frame_upload.is_stale(self.emulator.fb_revision()) {
                    ctx.request_repaint();
                } else if self.touch_bridge.pointer_down
                    || self.emulator.touch_phase() != RecognizerPhase::Idle
                {
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                } else if self.emulator.step_repaint_pending() {
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_packs_stop_at_the_firmwares_limit() {
        let limit = usize::from(display::font::MAX_FONT_PACKS);
        let mut emu = Emulator::boot(None);
        emu.set_font_packs((0..=limit).map(|pack| format!("Pack {pack}")).collect());
        assert_eq!(usize::from(emu.state.font_packs()), limit);
        assert_eq!(emu.font_packs.len(), limit);
    }

    #[cfg(feature = "device-x3")]
    #[test]
    fn x3_wake_clean_does_not_count_toward_periodic_page_cleans() {
        use display::epd::RefreshMode;

        let mut emu = Emulator::boot(None);
        // FullOnWake is the default; explicitly exercise the fast-enabled
        // policy so this wake runs FastClean rather than deep Full.
        emu.state.refresh_policy = app_core::RefreshPolicy::FastOnly;
        emu.input(Button::Power);
        emu.input(Button::Power);
        assert_eq!(emu.panel().last_refresh(), Some(RefreshMode::FastClean));

        emu.state.refresh_policy = app_core::RefreshPolicy::FullEveryTen;
        for selection in 1..=app_core::DEFAULT_FULL_REFRESH_INTERVAL {
            emu.state.selection = u16::from(selection);
            emu.render(app_core::RenderKind::Page);
            assert_eq!(emu.panel().last_refresh(), Some(RefreshMode::Fast));
        }
        emu.state.selection += 1;
        assert_eq!(
            emu.refresh_planner
                .mode_for(emu.state.render_request(app_core::RenderKind::Page)),
            RefreshMode::FastClean
        );
    }

    #[test]
    fn touch_does_not_route_while_sd_open_is_pending() {
        let mut emu = Emulator::boot(None);
        emu.state.view = AppView::Reading;
        emu.state.book_id = ReaderSource::sd(0).book_id();
        emu.sd_reader_status = EmulatedReaderStatus::Loading;
        emu.render(app_core::RenderKind::Page);
        let before = emu.state;
        let storage = emu.last_storage;
        emu.touch_down(300, 200, 100, None);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        emu.touch_move(100, 200, 120);
        assert_eq!(emu.touch_up(None, 140), None);
        assert_eq!(emu.state, before);
        assert_eq!(emu.last_storage, storage);

        // A new contact after the open settles is recognized normally.
        emu.sd_reader_status = EmulatedReaderStatus::Ready;
        emu.render(app_core::RenderKind::Page);
        emu.touch_down(300, 200, 200, None);
        emu.touch_move(100, 200, 220);
        assert!(matches!(
            emu.touch_up(None, 240),
            Some(GestureEvent::Swipe { .. })
        ));
    }

    #[test]
    fn loading_plate_is_cleaned_before_the_first_page() {
        use display::epd::RefreshMode;

        let mut emu = Emulator::boot(None);
        emu.state.view = AppView::Reading;
        emu.state.book_id = ReaderSource::sd(0).book_id();
        emu.sd_reader_status = EmulatedReaderStatus::Loading;
        emu.render(app_core::RenderKind::Page);
        assert_eq!(emu.panel().last_refresh(), Some(RefreshMode::FastClean));

        emu.sd_reader_status = EmulatedReaderStatus::Ready;
        emu.render(app_core::RenderKind::Page);
        assert_eq!(emu.panel().last_refresh(), Some(RefreshMode::FastClean));
        emu.render(app_core::RenderKind::Page);
        assert_eq!(emu.panel().last_refresh(), Some(RefreshMode::Fast));
    }

    #[cfg(feature = "device-x3")]
    #[test]
    fn x3_sleep_scrubs_black_before_displaying_the_sleep_frame() {
        use display::epd::{RefreshMode, CDI_ABSOLUTE, CDI_FULL};

        let mut emu = Emulator::boot(None);
        emu.input(Button::Power);

        assert!(emu.sleeping());
        assert!(emu.panel().is_deep_sleep());
        assert_eq!(emu.panel().last_refresh(), Some(RefreshMode::PowerDown));
        let refreshes = emu.panel().refreshes();
        assert_eq!(refreshes.len(), 2, "sleep needs a scrub and a target pass");
        assert!(refreshes[0].displayed.iter().all(|&byte| byte == 0x00));
        assert_eq!(refreshes[0].cdi[0], CDI_ABSOLUTE);
        assert!(refreshes[0].is_half_lut());
        assert_eq!(refreshes[1].cdi[0], CDI_FULL);
        assert!(refreshes[1].is_full_lut());
        assert_eq!(
            refreshes[1].displayed.as_slice(),
            emu.framebuffer().bytes().as_slice()
        );
    }

    /// A load answers one book. One arriving late, for a book the reader
    /// has already left, would otherwise show the emulated reader as ready
    /// while the book it is actually on is still loading.
    #[test]
    fn a_late_load_for_another_book_leaves_the_reader_loading() {
        let mut emu = Emulator::boot(None);
        emu.state.book_id = app_core::ReaderSource::sd(1).book_id();
        emu.sd_reader_status = EmulatedReaderStatus::Loading;

        emu.library_event(LibraryEvent::Loaded {
            book_id: app_core::ReaderSource::sd(0).book_id(),
            pages: 10,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        assert_eq!(
            emu.sd_reader_status,
            EmulatedReaderStatus::Loading,
            "the book being waited on is not the one that answered"
        );
    }

    #[test]
    fn waking_drops_a_held_pick_at_the_library_root() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        emu.set_hold_storage(true);
        emu.input(Button::Back);
        emu.input(Button::Confirm);
        assert!(!emu.state.library_browse.is_idle());
        assert_eq!(emu.state.library_depth, 0);

        emu.input(Button::Power);
        emu.input(Button::Power);
        assert!(
            emu.state.library_browse.is_idle(),
            "a boot forgets the pick"
        );
        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        emu.input(Button::Next);
        assert_eq!(emu.state.selection, 1, "the old pick cannot hold the list");
    }

    /// A Wi-Fi session does not survive the boot either: the status is the
    /// one a boot shows, the connect offer for the saved network.
    #[test]
    fn waking_drops_the_wireless_session() {
        let mut emu = Emulator::boot(None);
        emu.input(Button::Previous);
        assert_eq!(emu.state.view, app_core::AppView::Wireless);
        emu.input(Button::Confirm);
        emu.sync_event(app_core::SyncEvent::Serving(app_core::ShelfAddress::demo(
            [192, 168, 0, 233],
        )));

        emu.input(Button::Power);
        assert_eq!(emu.state.sync_status, app_core::SyncStatus::Idle);
        // Late events while asleep are dropped without panic or mutating status.
        emu.sync_event(app_core::SyncEvent::Serving(app_core::ShelfAddress::demo(
            [192, 168, 0, 233],
        )));
        assert_eq!(emu.state.sync_status, app_core::SyncStatus::Idle);

        emu.input(Button::Power);
        assert_eq!(emu.state.view, app_core::AppView::Home);
        assert_eq!(emu.state.sync_status, app_core::SyncStatus::Idle);
    }

    /// Waking is a boot on the device: a sheet left up and the folder the
    /// Library was in do not survive it, and the Library reopens at the root.
    #[test]
    fn waking_drops_a_sheet_and_the_folder_the_library_was_in() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        // A root of three books and one folder.
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state.library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 4,
            books: 3,
            selection: 0,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        emu.input(Button::Previous);
        emu.input(Button::Confirm);
        assert_eq!(emu.state.library_depth, 1, "into the folder");
        emu.input(Button::PagePrevious);
        assert!(matches!(
            emu.state.library_menu,
            app_core::LibraryMenu::Sheet { .. }
        ));

        emu.input(Button::Power);
        emu.input(Button::Power);
        assert_eq!(emu.state.view, app_core::AppView::Home);
        assert_eq!(emu.state.library_menu, app_core::LibraryMenu::None);
        assert_eq!(
            (emu.state.library_depth, emu.state.library_count),
            (0, 4),
            "back at the root"
        );
        assert!(emu.library_folder.is_empty());

        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        assert_eq!(emu.state.library_menu, app_core::LibraryMenu::None);
        assert_eq!(emu.state.selection, 0);
    }

    /// A book picked inside a folder carries its row there as its number.
    /// The root row with the same number is another book and is not marked.
    #[test]
    fn the_open_book_is_marked_only_in_the_listing_it_was_picked_from() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        // A root of three books and one folder.
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state.library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 4,
            books: 3,
            selection: 0,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        emu.input(Button::Previous);
        emu.input(Button::Confirm);
        assert_eq!(emu.state.library_depth, 1, "into the folder");
        emu.input(Button::Confirm);
        assert_eq!(emu.state.view, app_core::AppView::Reading);
        assert_eq!(
            ReaderSource::from_book_id(emu.state.book_id).sd_index(),
            Some(0)
        );

        // The first Back raises the reading sheet, the second goes Home.
        emu.input(Button::Back);
        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Home);
        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        assert_eq!(emu.state.library_depth, 1, "back in the folder");
        assert_eq!(emu.open_library_row(), Some(0));
        emu.input(Button::Back);
        assert_eq!(emu.state.library_depth, 0, "out to the root");
        assert_eq!(emu.open_library_row(), None);
    }

    /// A rescan resets the simulated card to the root with the newly
    /// scanned books, so waking from sleep must keep those rows rather than
    /// restoring the parent listing of a folder entered before the scan.
    #[test]
    fn waking_after_rescan_in_folder_keeps_new_root_listing() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        // A root of three books and one folder.
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state.library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 4,
            books: 3,
            selection: 0,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        emu.input(Button::Previous);
        emu.input(Button::Confirm);
        assert_eq!(emu.state.library_depth, 1, "into the folder");

        // Rescan while inside the folder, discovering 6 books.
        emu.library_event(LibraryEvent::Scanned {
            count: 6,
            catalog_epoch: 2,
        });
        assert_eq!(
            (
                emu.state.library_depth,
                emu.state.library_count,
                emu.state.library_books
            ),
            (0, 6, 6),
            "rescan returns to root with new book count"
        );

        // Sleep and wake: must keep the rescanned 6 books, not restore the old 4 items.
        emu.input(Button::Power);
        emu.input(Button::Power);
        assert_eq!(emu.state.view, app_core::AppView::Home);
        assert_eq!(
            (
                emu.state.library_depth,
                emu.state.library_count,
                emu.state.library_books
            ),
            (0, 6, 6),
            "waking preserves the rescanned root counts"
        );
        assert_eq!(emu.library_entries.len(), 6);
        assert!(
            emu.library_parent.is_empty(),
            "rescan clears parent history"
        );

        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        assert_eq!(emu.state.library_count, 6);
        assert_eq!(emu.state.library_books, 6);
        assert_eq!(emu.library_entries.len(), 6);
        assert_eq!(emu.library_entries[0].0, "SD Book 1");
        assert_eq!(emu.library_entries[5].0, "SD Book 6");
    }

    /// A scenario can inject a FolderListed event at depth > 0 without
    /// navigating through a parent. Waking must restore the root counts saved
    /// from the latest depth-0 listing rather than adopting the child folder's
    /// counts.
    #[test]
    fn waking_after_unsolicited_folder_listing_restores_saved_root_counts() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 6,
            catalog_epoch: 1,
        });
        assert_eq!(emu.state.library_count, 6);
        assert_eq!(emu.state.library_depth, 0);

        // Inject an unsolicited depth-1 listing with 2 books (no parent navigation).
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state.library_browse_epoch.wrapping_add(1),
            depth: 1,
            count: 2,
            books: 2,
            selection: 0,
        });
        assert_eq!(emu.state.library_depth, 1);
        assert_eq!(emu.state.library_count, 2);
        assert!(emu.library_parent.is_empty(), "no parent was recorded");

        // Sleep and wake: must return to depth 0 with the 6 root books, not 2 books.
        emu.input(Button::Power);
        emu.input(Button::Power);
        assert_eq!(emu.state.view, app_core::AppView::Home);
        assert_eq!(
            (
                emu.state.library_depth,
                emu.state.library_count,
                emu.state.library_books
            ),
            (0, 6, 6),
            "waking restores the saved depth-0 counts"
        );
        assert_eq!(emu.library_entries.len(), 6);
    }

    /// While sleeping, late library events are dropped and cannot mutate the
    /// state or attempt to render to the sleeping panel.
    #[test]
    fn late_library_event_while_sleeping_is_dropped() {
        let mut emu = Emulator::boot(None);
        emu.input(Button::Power);
        assert!(emu.sleeping);
        let before = emu.state;

        // Scanned would normally panic on panel.flush() if not guarded.
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        assert_eq!(
            emu.state, before,
            "late library event does not mutate state or panic"
        );

        // FolderListed while sleeping is also dropped.
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state.library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 3,
            books: 3,
            selection: 0,
        });
        assert_eq!(emu.state, before);
    }

    #[test]
    fn explicit_png_output_path_is_preserved() {
        let base = Path::new("fixtures/golden/home-x3.png");
        let scenario = Path::new("fixtures/scenarios/home.toml");
        assert_eq!(output_path(base, scenario).unwrap(), base);
    }

    #[test]
    fn directory_output_path_uses_the_selected_panel_suffix() {
        let base = Path::new("fixtures/golden");
        let scenario = Path::new("fixtures/scenarios/home.toml");
        let expected = if cfg!(feature = "device-x3") {
            Path::new("fixtures/golden/home-x3.png")
        } else {
            Path::new("fixtures/golden/home.png")
        };
        assert_eq!(output_path(base, scenario).unwrap(), expected);
    }

    #[test]
    fn all_scenario_contracts_pass_for_selected_panel() {
        let scenarios = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenarios");
        for path in scenario_paths(Some(&scenarios)).expect("list scenarios") {
            let scenario = Scenario::load(&path).expect("load scenario");
            let input_model = scenario
                .input_model(UiInputModel::BezelKeys)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            let frontlight = scenario.frontlight(input_model == UiInputModel::TouchFirst);
            let mut emulator = Emulator::boot_with_options(None, input_model, frontlight);
            if let Some(custom) = scenario.custom_font() {
                emulator.set_custom_font_available(custom);
            }
            scenario
                .run(&mut emulator)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            scenario
                .assert(&emulator)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        }
    }

    #[test]
    fn all_touch_scenario_contracts_pass_for_selected_panel() {
        let scenarios =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/touch-scenarios");
        let paths = scenario_paths(Some(&scenarios)).expect("list touch scenarios");
        assert!(
            !paths.is_empty(),
            "expected at least one touch scenario fixture"
        );
        for path in paths {
            let scenario = Scenario::load(&path).expect("load touch scenario");
            let input_model = scenario
                .input_model(UiInputModel::BezelKeys)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            let frontlight = scenario.frontlight(input_model == UiInputModel::TouchFirst);
            let mut emulator = Emulator::boot_with_options(None, input_model, frontlight);
            if let Some(custom) = scenario.custom_font() {
                emulator.set_custom_font_available(custom);
            }
            scenario
                .run(&mut emulator)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            scenario
                .assert(&emulator)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        }
    }

    #[test]
    fn gui_pointer_to_logical_inverts_every_frame_orientation() {
        let rect_min_x = 120.0f32;
        let rect_min_y = 40.0f32;
        let scale = 1.5f32;
        let rect_w = display::WIDTH as f32 * scale;
        let rect_h = display::HEIGHT as f32 * scale;

        for frame in [
            FbFrame::Native,
            FbFrame::Landscape,
            FbFrame::LandscapeFlipped,
            FbFrame::Portrait,
        ] {
            let fw = frame.width();
            let fh = frame.height();
            for &(lx, ly) in &[
                (0usize, 0usize),
                (17, 29),
                (fw / 2, fh / 2),
                (fw - 1, fh - 1),
            ] {
                let mut fb = display::fb::Framebuffer::new();
                fb.set_frame(frame);
                fb.clear(true);
                fb.set_pixel(lx, ly, false);

                // Find the darkened native pixel the GUI displays in native row-major order.
                let mut found = None;
                for ny in 0..display::HEIGHT {
                    for nx in 0..display::WIDTH {
                        if !fb.native_pixel(nx, ny) {
                            found = Some((nx, ny));
                        }
                    }
                }
                let (nx, ny) = found.expect("set_pixel wrote one native pixel");
                let px = rect_min_x + (nx as f32 + 0.5) * scale;
                let py = rect_min_y + (ny as f32 + 0.5) * scale;
                assert_eq!(
                    gui_pointer_to_logical(
                        px, py, rect_min_x, rect_min_y, rect_w, rect_h, frame, false
                    ),
                    Some(TouchPoint::new(lx as u16, ly as u16)),
                    "frame {frame:?} ({lx}, {ly})"
                );
            }

            // Out-of-bounds rejected when clamp=false, clamped when clamp=true.
            assert_eq!(
                gui_pointer_to_logical(
                    rect_min_x - 1.0,
                    rect_min_y + 10.0,
                    rect_min_x,
                    rect_min_y,
                    rect_w,
                    rect_h,
                    frame,
                    false
                ),
                None
            );
            assert!(gui_pointer_to_logical(
                rect_min_x - 1.0,
                rect_min_y + 10.0,
                rect_min_x,
                rect_min_y,
                rect_w,
                rect_h,
                frame,
                true
            )
            .is_some());
        }
    }

    #[cfg(feature = "gui")]
    #[test]
    fn framebuffer_to_color_image_aligns_with_gui_pointer_to_logical() {
        let mut fb = display::fb::Framebuffer::new();
        fb.set_frame(FbFrame::Portrait);
        fb.clear(true);
        let lx = 123usize;
        let ly = 456usize;
        fb.set_pixel(lx, ly, false);

        let image = framebuffer_to_color_image(&fb);
        assert_eq!(image.size, [WIDTH, HEIGHT]);
        let (idx, _) = image
            .pixels
            .iter()
            .enumerate()
            .find(|(_, c)| **c == egui::Color32::from_rgb(22, 22, 20))
            .expect("one ink pixel in ColorImage");
        let nx = idx % WIDTH;
        let ny = idx / WIDTH;
        let mapped = gui_pointer_to_logical(
            nx as f32 + 0.5,
            ny as f32 + 0.5,
            0.0,
            0.0,
            WIDTH as f32,
            HEIGHT as f32,
            FbFrame::Portrait,
            false,
        );
        assert_eq!(mapped, Some(TouchPoint::new(lx as u16, ly as u16)));
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_touch_bridge_handles_same_frame_swipe_and_touch_cancel() {
        let mut emu = Emulator::boot(None);
        let mut bridge = GuiTouchBridge::default();
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let dev = egui::TouchDeviceId(1);
        let tid = egui::TouchId(42);

        // Press and release in one egui frame with distinct native positions
        // must preserve the start/end positions and emit a swipe rather than
        // collapsing to a tap at interact_pos().
        // In Portrait on X4/X3: native (400, 360) -> logical y ~400, native (400, 200) -> swipe left in portrait?
        // Actually native_y maps to logical x: dx >= 60 px in logical x requires |ny_end - ny_start| >= 60.
        let same_frame_swipe = [
            egui::Event::PointerButton {
                pos: egui::pos2(300.0, 350.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: egui::pos2(300.0, 150.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &same_frame_swipe,
            true,
            false,
            rect,
            rect,
            Some(epoch),
            100,
        );
        assert!(matches!(
            emu.last_gesture(),
            Some(GestureEvent::Swipe { .. })
        ));
        assert!(!bridge.pointer_down);

        // Native TouchPhase::Cancel while window remains focused must cancel the
        // active contact and allow the next TouchPhase::Start to begin cleanly.
        let touch_start = [egui::Event::Touch {
            device_id: dev,
            id: tid,
            phase: egui::TouchPhase::Start,
            pos: egui::pos2(100.0, 100.0),
            force: None,
        }];
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &touch_start,
            true,
            true,
            rect,
            rect,
            Some(epoch),
            200,
        );
        assert!(bridge.pointer_down);
        assert_eq!(bridge.active_touch_id, Some((dev, tid)));

        let touch_cancel = [egui::Event::Touch {
            device_id: dev,
            id: tid,
            phase: egui::TouchPhase::Cancel,
            pos: egui::pos2(100.0, 100.0),
            force: None,
        }];
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &touch_cancel,
            true,
            true,
            rect,
            rect,
            Some(epoch),
            220,
        );
        assert!(!bridge.pointer_down);
        assert_eq!(bridge.active_touch_id, None);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);

        // Fresh touch starts cleanly after cancel.
        let tid2 = egui::TouchId(43);
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &[
                egui::Event::Touch {
                    device_id: dev,
                    id: tid2,
                    phase: egui::TouchPhase::Start,
                    pos: egui::pos2(200.0, 200.0),
                    force: None,
                },
                egui::Event::Touch {
                    device_id: dev,
                    id: tid2,
                    phase: egui::TouchPhase::End,
                    pos: egui::pos2(200.0, 200.0),
                    force: None,
                },
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            260,
        );
        assert!(matches!(emu.last_gesture(), Some(GestureEvent::Tap { .. })));
        assert!(!bridge.pointer_down);

        // Unrelated PointerGone does not cancel an active native touch.
        let tid3 = egui::TouchId(44);
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &[
                egui::Event::Touch {
                    device_id: dev,
                    id: tid3,
                    phase: egui::TouchPhase::Start,
                    pos: egui::pos2(200.0, 200.0),
                    force: None,
                },
                egui::Event::PointerGone,
            ],
            true,
            true,
            rect,
            rect,
            Some(epoch),
            300,
        );
        assert!(bridge.pointer_down);
        assert_eq!(bridge.active_touch_id, Some((dev, tid3)));
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &[egui::Event::Touch {
                device_id: dev,
                id: tid3,
                phase: egui::TouchPhase::End,
                pos: egui::pos2(200.0, 200.0),
                force: None,
            }],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            320,
        );
        assert!(!bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);

        // Queuing two clicks in one batch must not route the second click
        // against an undisplayed frame after the first click changed frame_epoch,
        // and fb_revision advances so the GUI requests a repaint.
        let mut emu2 = Emulator::boot(None);
        let rev_before = emu2.fb_revision();
        let mut bridge2 = GuiTouchBridge::default();
        let (nx, ny) = FbFrame::Portrait.map_to_native(100, 760).unwrap();
        let p = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
        let epoch2 = emu2.frame_epoch;
        bridge2.process_events(
            &mut emu2,
            &[
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch2),
            400,
        );
        assert_eq!(emu2.state().view, AppView::Library);
        assert_ne!(emu2.fb_revision(), rev_before);

        // A contact clipped out of admit_rect or arriving after displayed_epoch
        // advanced must not start.
        let clipped_rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32 - 50.0, HEIGHT as f32),
        );
        let clipped_pos = egui::pos2(WIDTH as f32 - 10.0, 100.0);
        let epoch2 = emu2.frame_epoch;
        bridge2.process_events(
            &mut emu2,
            &[egui::Event::PointerButton {
                pos: clipped_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            true,
            rect,
            clipped_rect,
            Some(epoch2),
            450,
        );
        assert!(!bridge2.pointer_down);
        assert_eq!(emu2.touch_phase(), RecognizerPhase::Idle);

        // Stale displayed_epoch (e.g. sidebar changed frame before CentralPanel)
        // rejects new contacts.
        let stale_epoch = emu2.frame_epoch.wrapping_sub(1);
        bridge2.process_events(
            &mut emu2,
            &[egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            true,
            rect,
            rect,
            Some(stale_epoch),
            460,
        );
        assert!(!bridge2.pointer_down);

        // Hold + Escape (`cancel_active` + `input(Back)`) + subsequent release
        // returns to Idle cleanly without sticking in Stale.
        let epoch2 = emu2.frame_epoch;
        bridge2.process_events(
            &mut emu2,
            &[egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            true,
            rect,
            rect,
            Some(epoch2),
            500,
        );
        assert!(bridge2.pointer_down);
        bridge2.cancel_active(&mut emu2, 510);
        emu2.input(Button::Back);
        assert_eq!(emu2.state().view, AppView::Home);
        assert!(!bridge2.pointer_down);
        assert_eq!(emu2.touch_phase(), RecognizerPhase::Idle);
        let epoch2 = emu2.frame_epoch;
        bridge2.process_events(
            &mut emu2,
            &[egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            false,
            rect,
            rect,
            Some(epoch2),
            520,
        );
        assert_eq!(emu2.touch_phase(), RecognizerPhase::Idle);
        assert!(!bridge2.pointer_down);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_two_taps_across_separate_updates_rejects_tap_queued_before_new_frame_is_shown() {
        let mut emu = Emulator::boot(None);
        let mut upload = FrameUploadState::default();
        let mut bridge = GuiTouchBridge::default();
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let (nx, ny) = FbFrame::Portrait.map_to_native(100, 760).unwrap();
        let p = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
        let click = [
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];

        // Update 1: initial texture upload; no prior frame was shown yet, so a
        // click already queued for that update is rejected.
        let (needs_upload, displayed_epoch) =
            upload.begin_update(false, emu.fb_revision(), emu.frame_epoch);
        assert!(needs_upload);
        assert_eq!(displayed_epoch, None);
        bridge.process_events(
            &mut emu,
            &click,
            true,
            false,
            rect,
            rect,
            displayed_epoch,
            50,
        );
        assert_eq!(emu.state().view, AppView::Home);

        // Update 2: Home frame is already displayed -> tap 1 opens Library.
        let (needs_upload, displayed_epoch) =
            upload.begin_update(true, emu.fb_revision(), emu.frame_epoch);
        assert!(!needs_upload);
        bridge.process_events(
            &mut emu,
            &click,
            true,
            false,
            rect,
            rect,
            displayed_epoch,
            100,
        );
        assert_eq!(emu.state().view, AppView::Library);
        assert!(upload.is_stale(emu.fb_revision()));

        // Update 3: uploads Library frame while `displayed_epoch` is still
        // Home's epoch. A second tap queued before Library was presented is
        // rejected instead of hitting Library's Back slot.
        let (needs_upload, displayed_epoch) =
            upload.begin_update(true, emu.fb_revision(), emu.frame_epoch);
        assert!(needs_upload);
        assert_ne!(displayed_epoch, Some(emu.frame_epoch));
        bridge.process_events(
            &mut emu,
            &click,
            true,
            false,
            rect,
            rect,
            displayed_epoch,
            140,
        );
        assert_eq!(emu.state().view, AppView::Library);

        // Update 4: Library frame is now displayed -> next tap hits Back -> Home.
        let (needs_upload, displayed_epoch) =
            upload.begin_update(true, emu.fb_revision(), emu.frame_epoch);
        assert!(!needs_upload);
        bridge.process_events(
            &mut emu,
            &click,
            true,
            false,
            rect,
            rect,
            displayed_epoch,
            200,
        );
        assert_eq!(emu.state().view, AppView::Home);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_rejected_touch_companion_pointer_release_does_not_end_mouse_gesture() {
        let mut emu = Emulator::boot(None);
        let mut bridge = GuiTouchBridge::default();
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let (nx, ny) = FbFrame::Portrait.map_to_native(100, 760).unwrap();
        let library_pos = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);

        // Mouse starts owning the gesture.
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &[egui::Event::PointerButton {
                pos: library_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            true,
            rect,
            rect,
            Some(epoch),
            100,
        );
        assert!(bridge.pointer_down);
        assert_eq!(bridge.active_touch_id, None);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        // While a secondary finger starts and moves, its companion pointer
        // events do not end the active mouse gesture (even across an idle
        // frame where aggregate primary_down flickers false). Once the finger
        // lifts and companion PointerGone clears egui-winit's pointer position
        // without a same-batch mouse release, the bridge cancels the now
        // unobservable mouse contact instead of stranding ownership.
        let dev = egui::TouchDeviceId(1);
        let tid = egui::TouchId(9);
        bridge.process_events(
            &mut emu,
            &[
                egui::Event::Touch {
                    device_id: dev,
                    id: tid,
                    phase: egui::TouchPhase::Start,
                    pos: egui::pos2(200.0, 100.0),
                    force: None,
                },
                egui::Event::PointerMoved(egui::pos2(200.0, 100.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(200.0, 100.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Touch {
                    device_id: dev,
                    id: tid,
                    phase: egui::TouchPhase::Move,
                    pos: egui::pos2(400.0, 100.0),
                    force: None,
                },
                egui::Event::PointerMoved(egui::pos2(400.0, 100.0)),
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            120,
        );
        assert!(bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);
        assert_eq!(emu.state().view, AppView::Home);

        bridge.process_events(&mut emu, &[], true, false, rect, rect, Some(epoch), 136);
        assert!(bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        bridge.process_events(
            &mut emu,
            &[
                egui::Event::Touch {
                    device_id: dev,
                    id: tid,
                    phase: egui::TouchPhase::End,
                    pos: egui::pos2(400.0, 100.0),
                    force: None,
                },
                egui::Event::PointerButton {
                    pos: egui::pos2(400.0, 100.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerGone,
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            150,
        );
        assert!(!bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        assert_eq!(emu.state().view, AppView::Home);

        // Next genuine touch works immediately even if the backend dropped the
        // mouse release while pointer_pos_in_points was cleared.
        let tid2 = egui::TouchId(10);
        bridge.process_events(
            &mut emu,
            &[
                egui::Event::Touch {
                    device_id: dev,
                    id: tid2,
                    phase: egui::TouchPhase::Start,
                    pos: library_pos,
                    force: None,
                },
                egui::Event::Touch {
                    device_id: dev,
                    id: tid2,
                    phase: egui::TouchPhase::End,
                    pos: library_pos,
                    force: None,
                },
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            170,
        );
        assert_eq!(emu.state().view, AppView::Library);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_mouse_move_after_companion_end_preserves_drag_across_updates() {
        let mut emu = Emulator::boot(None);
        let mut bridge = GuiTouchBridge::default();
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let start = egui::pos2(100.0, 200.0);
        let end = egui::pos2(200.0, 200.0);
        let finger = egui::pos2(400.0, 100.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let touch = |phase| egui::Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(9),
            phase,
            pos: finger,
            force: None,
        };
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &[button(start, true)],
            true,
            true,
            rect,
            rect,
            Some(epoch),
            100,
        );
        bridge.process_events(
            &mut emu,
            &[
                touch(egui::TouchPhase::Start),
                egui::Event::PointerMoved(finger),
                button(finger, true),
                touch(egui::TouchPhase::End),
                button(finger, false),
                egui::Event::PointerGone,
                egui::Event::PointerMoved(end),
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            120,
        );
        assert!(bridge.pointer_down);
        assert!(bridge.mouse_pointer_state_ambiguous);
        assert!(!bridge.mouse_position_ambiguous);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        bridge.process_events(
            &mut emu,
            &[button(end, false)],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            140,
        );
        assert!(matches!(
            emu.last_gesture(),
            Some(GestureEvent::Swipe { .. })
        ));
        assert!(!bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_same_batch_new_mouse_press_after_resolved_companion_end_is_not_canceled() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Library);

        let mut bridge = GuiTouchBridge::default();
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let (bx, by) = FbFrame::Portrait.map_to_native(220, 735).unwrap();
        let blank_pos = egui::pos2(bx as f32 + 0.5, by as f32 + 0.5);
        let (rx, ry) = FbFrame::Portrait.map_to_native(220, 166).unwrap();
        let row1_pos = egui::pos2(rx as f32 + 0.5, ry as f32 + 0.5);
        let finger = egui::pos2(400.0, 100.0);
        let epoch = emu.frame_epoch;

        // First mouse contact starts on blank Library space (releasing it does
        // not advance frame_epoch).
        bridge.process_events(
            &mut emu,
            &[egui::Event::PointerButton {
                pos: blank_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            true,
            rect,
            rect,
            Some(epoch),
            100,
        );
        assert!(bridge.pointer_down);

        // Native Touch Start/End emits companion PointerGone (arming
        // mouse_release_unobservable), then genuine PointerMoved + release
        // resolves the first contact, and a fresh mouse press starts on row 1
        // in the same update.
        let dev = egui::TouchDeviceId(1);
        let tid = egui::TouchId(9);
        bridge.process_events(
            &mut emu,
            &[
                egui::Event::Touch {
                    device_id: dev,
                    id: tid,
                    phase: egui::TouchPhase::Start,
                    pos: finger,
                    force: None,
                },
                egui::Event::PointerMoved(finger),
                egui::Event::PointerButton {
                    pos: finger,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Touch {
                    device_id: dev,
                    id: tid,
                    phase: egui::TouchPhase::End,
                    pos: finger,
                    force: None,
                },
                egui::Event::PointerButton {
                    pos: finger,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerGone,
                egui::Event::PointerMoved(blank_pos),
                egui::Event::PointerButton {
                    pos: blank_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: row1_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
            true,
            rect,
            rect,
            Some(epoch),
            120,
        );
        assert!(bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);
        assert_eq!(emu.frame_epoch, epoch);

        bridge.process_events(
            &mut emu,
            &[egui::Event::PointerButton {
                pos: row1_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            140,
        );
        assert!(!bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        assert_eq!(emu.state().view, AppView::Reading);
        assert_eq!(emu.state().book_id, app_core::ReaderSource::sd(1).book_id());
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_mixed_batch_preserves_real_mouse_release_and_loss() {
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let (nx, ny) = FbFrame::Portrait.map_to_native(100, 760).unwrap();
        let mouse = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
        let finger = egui::pos2(200.0, 100.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let touch = |phase| egui::Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(9),
            phase,
            pos: finger,
            force: None,
        };
        for mouse_started_earlier in [false, true] {
            let mut emu = Emulator::boot(None);
            let mut bridge = GuiTouchBridge::default();
            let epoch = emu.frame_epoch;
            let mut events = vec![button(mouse, true)];
            if mouse_started_earlier {
                bridge.process_events(&mut emu, &events, true, true, rect, rect, Some(epoch), 100);
                events.clear();
            }
            events.extend([
                touch(egui::TouchPhase::Start),
                egui::Event::PointerMoved(finger),
                button(finger, true),
                touch(egui::TouchPhase::End),
                button(finger, false),
                egui::Event::PointerGone,
                button(mouse, false),
            ]);
            bridge.process_events(&mut emu, &events, true, false, rect, rect, Some(epoch), 120);
            assert_eq!(emu.state().view, AppView::Library);
            assert!(!bridge.pointer_down);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        }

        // egui-winit reports the finger's position on the real mouse
        // release unless a genuine mouse move restores the stored position.
        for mouse_moved in [false, true] {
            let mut emu = Emulator::boot(None);
            let mut bridge = GuiTouchBridge::default();
            let epoch = emu.frame_epoch;
            let mut events = vec![
                button(mouse, true),
                touch(egui::TouchPhase::Start),
                egui::Event::PointerMoved(finger),
                button(finger, true),
            ];
            let (nx, ny) = FbFrame::Portrait.map_to_native(104, 760).unwrap();
            let release = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
            if mouse_moved {
                events.push(egui::Event::PointerMoved(mouse));
                events.push(button(release, false));
            } else {
                events.push(button(finger, false));
            }
            bridge.process_events(&mut emu, &events, true, false, rect, rect, Some(epoch), 100);
            assert_eq!(emu.state().view, AppView::Library);
            assert!(!bridge.pointer_down);
            let expected = TouchPoint::new(if mouse_moved { 104 } else { 100 }, 760);
            assert!(matches!(
                emu.last_gesture(),
                Some(GestureEvent::Tap { end, .. }) if end == expected
            ));
        }

        // Real loss after a finger's companion loss still cancels the mouse.
        let mut emu = Emulator::boot(None);
        let mut bridge = GuiTouchBridge::default();
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &[
                button(mouse, true),
                touch(egui::TouchPhase::Start),
                egui::Event::PointerMoved(finger),
                button(finger, true),
                touch(egui::TouchPhase::Cancel),
                egui::Event::PointerGone,
                egui::Event::PointerGone,
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            100,
        );
        assert!(matches!(
            emu.last_gesture(),
            Some(GestureEvent::Canceled { .. })
        ));
        assert!(!bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_recovers_mouse_ownership_after_dropped_release() {
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let (nx, ny) = FbFrame::Portrait.map_to_native(100, 760).unwrap();
        let library = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
        let old_mouse = egui::pos2(200.0, 100.0);
        let finger = egui::pos2(400.0, 100.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let touch = |phase| egui::Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(9),
            phase,
            pos: finger,
            force: None,
        };
        for timeout in [false, true] {
            let mut emu = Emulator::boot(None);
            let mut bridge = GuiTouchBridge::default();
            let epoch = emu.frame_epoch;
            bridge.process_events(
                &mut emu,
                &[
                    button(old_mouse, true),
                    touch(egui::TouchPhase::Start),
                    egui::Event::PointerMoved(finger),
                    button(finger, true),
                ],
                true,
                false,
                rect,
                rect,
                Some(epoch),
                100,
            );
            assert!(bridge.pointer_down);
            assert!(bridge.mouse_pointer_state_ambiguous);
            let now = if timeout { 8_100 } else { 200 };
            bridge.process_events(&mut emu, &[], true, false, rect, rect, Some(epoch), now);
            assert_eq!(bridge.pointer_down, !timeout);
            if timeout {
                assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
                assert!(matches!(
                    emu.last_gesture(),
                    Some(GestureEvent::Canceled {
                        reason: app_core::touch::CancelReason::StationaryTimeout,
                        ..
                    })
                ));
            }
            // No real release arrived. The next press must start from the
            // Library control, not finish the old gesture from another point.
            bridge.process_events(
                &mut emu,
                &[button(library, true), button(library, false)],
                true,
                false,
                rect,
                rect,
                Some(epoch),
                now + 20,
            );
            assert_eq!(emu.state().view, AppView::Library);
            assert!(matches!(emu.last_gesture(), Some(GestureEvent::Tap { .. })));
            assert!(!bridge.pointer_down);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        }
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_hold_test_target_arms_mouse_and_native_touch() {
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        for native_touch in [false, true] {
            for (logical_x, expect_hold) in [(200, true), (300, false)] {
                let mut emu = Emulator::boot(None);
                let mut bridge = GuiTouchBridge {
                    hold_test_enabled: true,
                    ..GuiTouchBridge::default()
                };
                let (nx, ny) = FbFrame::Portrait.map_to_native(logical_x, 200).unwrap();
                let pos = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
                let event = |pressed| {
                    if native_touch {
                        egui::Event::Touch {
                            device_id: egui::TouchDeviceId(1),
                            id: egui::TouchId(1),
                            phase: if pressed {
                                egui::TouchPhase::Start
                            } else {
                                egui::TouchPhase::End
                            },
                            pos,
                            force: None,
                        }
                    } else {
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        }
                    }
                };
                let epoch = emu.frame_epoch;
                bridge.process_events(
                    &mut emu,
                    &[event(true)],
                    true,
                    true,
                    rect,
                    rect,
                    Some(epoch),
                    100,
                );
                bridge.process_events(&mut emu, &[], true, true, rect, rect, Some(epoch), 550);
                assert_eq!(bridge.hold_test_recognized, expect_hold);
                bridge.process_events(
                    &mut emu,
                    &[event(false)],
                    true,
                    false,
                    rect,
                    rect,
                    Some(epoch),
                    600,
                );
                assert_eq!(bridge.hold_test_recognized, expect_hold);
                assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);

                // The result survives lift, but not a new attempt.
                bridge.process_events(
                    &mut emu,
                    &[event(true)],
                    true,
                    true,
                    rect,
                    rect,
                    Some(epoch),
                    700,
                );
                assert!(!bridge.hold_test_recognized);
                bridge.process_events(&mut emu, &[], true, true, rect, rect, Some(epoch), 1150);
                assert_eq!(bridge.hold_test_recognized, expect_hold);
                bridge.process_events(
                    &mut emu,
                    &[event(false)],
                    true,
                    false,
                    rect,
                    rect,
                    Some(epoch),
                    1200,
                );
                bridge.set_hold_test_enabled(false, &mut emu, 1250);
                bridge.set_hold_test_enabled(true, &mut emu, 1300);
                assert!(!bridge.hold_test_recognized);
                // A previous long press is still recorded by the emulator,
                // but must not be shown as the result of the new hold test.
                if expect_hold {
                    assert!(matches!(
                        emu.last_gesture(),
                        Some(GestureEvent::LongPress { .. })
                    ));
                }
            }
        }
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_image_rect_resize_cancels_active_gesture() {
        let mut emu = Emulator::boot(None);
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Library);
        let mut bridge = GuiTouchBridge::default();
        let rect1 = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let pos = egui::pos2(300.0, 200.0);
        let epoch = emu.frame_epoch;
        bridge.process_events(
            &mut emu,
            &[egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            true,
            rect1,
            rect1,
            Some(epoch),
            100,
        );
        assert!(bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        // Window/image grows to 1.5x before release at the same screen coords:
        // the active contact cancels instead of turning into a bogus swipe.
        let rect2 = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32 * 1.5, HEIGHT as f32 * 1.5),
        );
        bridge.process_events(
            &mut emu,
            &[egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
            false,
            rect2,
            rect2,
            Some(epoch),
            140,
        );
        assert!(!bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        assert_eq!(emu.state().view, AppView::Library);

        // A new press queued in the same batch as a layout change must also
        // be rejected, even though the framebuffer epoch has not changed.
        for native_touch in [false, true] {
            let start = if native_touch {
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(1),
                    id: egui::TouchId(1),
                    phase: egui::TouchPhase::Start,
                    pos,
                    force: None,
                }
            } else {
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }
            };
            bridge.last_rect = Some(rect1);
            bridge.process_events(
                &mut emu,
                &[start],
                true,
                true,
                rect2,
                rect2,
                Some(epoch),
                160,
            );
            assert!(!bridge.pointer_down);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        }
    }

    #[test]
    fn listing_replacement_cancels_active_library_row_tap() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Library);

        emu.touch_down(220, 118, 100, None);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state().library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 2,
            books: 2,
            selection: 0,
        });
        assert_eq!(emu.touch_phase(), RecognizerPhase::Stale);
        assert_eq!(emu.touch_up(Some((220, 118)), 140), None);
        assert_eq!(emu.state().view, AppView::Library);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
    }

    #[test]
    fn stationary_hold_interrupted_by_listing_replacement_does_not_fire_on_replacement_row() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Library);

        let target = display::Rect::new(40, 80, 400, 56);
        emu.touch_down(220, 118, 100, Some(target));
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        // Storage repaint replaces rows before long_press_ms (450 ms) elapses.
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state().library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 2,
            books: 2,
            selection: 0,
        });
        assert_eq!(emu.touch_phase(), RecognizerPhase::Stale);
        assert_eq!(emu.touch_tick(600), None);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Stale);
        assert!(!matches!(
            emu.last_gesture(),
            Some(GestureEvent::LongPress { .. })
        ));
    }

    #[test]
    fn frame_change_from_portrait_to_landscape_cancels_active_touch_until_clean_lift() {
        let mut emu = Emulator::boot(None);
        assert_eq!(
            emu.state().orientation,
            app_core::DisplayOrientation::PortraitButtonsLeft
        );
        emu.touch_down(100, 300, 100, None);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        // Changing frame/view via render cancels active touch into Stale.
        emu.state.orientation = app_core::DisplayOrientation::LandscapeButtonsBottom;
        emu.render(app_core::RenderKind::Page);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Stale);

        // Lifting at a completely different logical point cannot dispatch a swipe.
        assert_eq!(emu.touch_up(Some((500, 100)), 140), None);
        assert_eq!(emu.state().view, AppView::Home);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);

        // Next clean touch works in the new landscape frame.
        emu.touch_down(60, 120, 200, None);
        assert!(matches!(
            emu.touch_up(Some((60, 120)), 240),
            Some(GestureEvent::Tap { .. })
        ));
        assert_eq!(emu.state().view, AppView::Library);
    }

    #[test]
    fn rendered_hit_map_gates_whitespace_loading_plates_and_modals() {
        let mut emu = Emulator::boot(None);
        // Home's center third preserves the legacy Continue action.
        emu.touch_down(200, 300, 100, None);
        emu.touch_up(Some((200, 300)), 140);
        assert_eq!(emu.state().view, AppView::Reading);
        let mut emu = Emulator::boot(None);

        // Home rail slot 2 opens Wireless; Wireless whitespace does nothing.
        let rail_y = (emu.fb.frame_height() - 24) as u16;
        let third_x = (emu.fb.frame_width() * 5 / 8) as u16;
        emu.touch_down(third_x, rail_y, 200, None);
        emu.touch_up(Some((third_x, rail_y)), 240);
        assert_eq!(emu.state().view, AppView::Wireless);
        let wifi_state = emu.state();
        emu.touch_down(200, 300, 300, None);
        emu.touch_up(Some((200, 300)), 340);
        assert_eq!(emu.state(), wifi_state);

        // Its slot 3 asks for the hotspot.
        let fourth_x = (emu.fb.frame_width() * 7 / 8) as u16;
        emu.touch_down(fourth_x, rail_y, 400, None);
        emu.touch_up(Some((fourth_x, rail_y)), 440);
        assert_eq!(
            emu.state().sync_status,
            app_core::SyncStatus::StartingHotspot
        );

        // Return Home and enter Library with two books and one folder.
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Home);
        emu.library_entries = vec![
            ("Book One".into(), false),
            ("Book Two".into(), false),
            ("Folder".into(), true),
        ];
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Library);

        // Book gutter opens the per-book actions sheet on the BezelKeys default row; outside tap dismisses it.
        emu.touch_down(20, 118, 500, None);
        emu.touch_up(Some((20, 118)), 540);
        assert_eq!(
            emu.state().library_menu,
            app_core::LibraryMenu::Sheet {
                row: app_core::BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
        emu.touch_down(200, 118, 600, None);
        emu.touch_up(Some((200, 118)), 640);
        assert_eq!(emu.state().library_menu, app_core::LibraryMenu::None);

        // LandscapeButtonsTop + PagesLeft: rail taps and swipes do not double-swap or invert.
        emu.state.orientation = app_core::DisplayOrientation::LandscapeButtonsTop;
        emu.state.front_buttons = app_core::FrontButtons::PagesLeft;
        emu.state.selection = 0;
        emu.render(app_core::RenderKind::Page);
        // Under PagesLeft, Next moves from visual slot 3 to visual slot 1.
        let slot1_y = (200 * display::HEIGHT / 480) as u16 + 8;
        let slot2_y = (280 * display::HEIGHT / 480) as u16 + 8;
        emu.touch_down(700, slot1_y, 700, None);
        emu.touch_up(Some((700, slot1_y)), 740);
        assert_eq!(emu.state().selection, 1);
        // Swiping Left on Library moves forward cleanly via logical Next (1 -> 2).
        emu.touch_down(400, 200, 800, None);
        emu.touch_move(250, 200, 820);
        emu.touch_up(Some((250, 200)), 840);
        assert_eq!(emu.state().selection, 2);
        // Swiping Right returns Previous -> selection 1 (whereas reversed directions would stay/wrap differently).
        emu.touch_down(250, 200, 900, None);
        emu.touch_move(400, 200, 920);
        emu.touch_up(Some((400, 200)), 940);
        assert_eq!(emu.state().selection, 1);
        // Under PagesLeft, Back (slot 0) sits at visual slot 2 on the right rail -> returns Home.
        emu.touch_down(700, slot2_y, 1000, None);
        emu.touch_up(Some((700, slot2_y)), 1040);
        assert_eq!(emu.state().view, AppView::Home);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_ambiguous_mouse_pointer_state_does_not_fire_hold_on_tick() {
        let mut emu = Emulator::boot(None);
        let mut bridge = GuiTouchBridge::default();
        bridge.set_hold_test_enabled(true, &mut emu, 50);
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let (nx, ny) = FbFrame::Portrait.map_to_native(210, 210).unwrap();
        let hold_pos = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
        let finger = egui::pos2(400.0, 100.0);
        let epoch = emu.frame_epoch;

        // Arm the mouse hold, then keep a secondary native touch active so its
        // companion pointer events leave mouse_pointer_state_ambiguous = true.
        bridge.process_events(
            &mut emu,
            &[
                egui::Event::PointerButton {
                    pos: hold_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(1),
                    id: egui::TouchId(9),
                    phase: egui::TouchPhase::Start,
                    pos: finger,
                    force: None,
                },
                egui::Event::PointerMoved(finger),
                egui::Event::PointerButton {
                    pos: finger,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            100,
        );
        assert!(bridge.mouse_pointer_state_ambiguous);

        // Idle frame past long_press_ms (450 ms) must not report "Hold recognized"
        // or consume the contact, and still cleans up after timeout.
        bridge.process_events(&mut emu, &[], true, false, rect, rect, Some(epoch), 600);
        assert!(!bridge.hold_test_recognized);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        // Even while cursor keeps moving, ambiguous ownership expires at
        // max_stationary_hold_ms instead of renewing forever.
        for t in (1_500..8_000).step_by(1_000) {
            let (sx, sy) = FbFrame::Portrait
                .map_to_native(210 + ((t / 1_000) as usize % 3), 210)
                .unwrap();
            bridge.process_events(
                &mut emu,
                &[egui::Event::PointerMoved(egui::pos2(
                    sx as f32 + 0.5,
                    sy as f32 + 0.5,
                ))],
                true,
                false,
                rect,
                rect,
                Some(epoch),
                t,
            );
            assert!(bridge.pointer_down);
        }

        // First GUI update at the deadline containing a native Touch::Start
        // expires ambiguous mouse ownership before admitting the new contact.
        bridge.process_events(
            &mut emu,
            &[
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(1),
                    id: egui::TouchId(10),
                    phase: egui::TouchPhase::Start,
                    pos: finger,
                    force: None,
                },
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(1),
                    id: egui::TouchId(10),
                    phase: egui::TouchPhase::End,
                    pos: finger,
                    force: None,
                },
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            8_100,
        );
        assert!(!bridge.hold_test_recognized);
        assert!(!bridge.pointer_down);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);
        assert!(matches!(emu.last_gesture(), Some(GestureEvent::Tap { .. })));
    }

    #[cfg(feature = "gui")]
    #[test]
    fn gui_ambiguous_mouse_move_does_not_fire_hold() {
        let mut emu = Emulator::boot(None);
        let mut bridge = GuiTouchBridge::default();
        bridge.set_hold_test_enabled(true, &mut emu, 50);
        let rect = egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        );
        let (nx, ny) = FbFrame::Portrait.map_to_native(210, 210).unwrap();
        let hold_pos = egui::pos2(nx as f32 + 0.5, ny as f32 + 0.5);
        let (mx, my) = FbFrame::Portrait.map_to_native(211, 210).unwrap();
        let moved_pos = egui::pos2(mx as f32 + 0.5, my as f32 + 0.5);
        let (sx, sy) = FbFrame::Portrait.map_to_native(110, 210).unwrap();
        let swipe_end = egui::pos2(sx as f32 + 0.5, sy as f32 + 0.5);
        let finger = egui::pos2(400.0, 100.0);
        let epoch = emu.frame_epoch;

        bridge.process_events(
            &mut emu,
            &[
                egui::Event::PointerButton {
                    pos: hold_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(1),
                    id: egui::TouchId(9),
                    phase: egui::TouchPhase::Start,
                    pos: finger,
                    force: None,
                },
                egui::Event::PointerMoved(finger),
                egui::Event::PointerButton {
                    pos: finger,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            100,
        );
        assert!(bridge.mouse_pointer_state_ambiguous);

        // Moving the mouse 1 logical px at t = 600 ms restores position, not
        // button state, and never consumes the contact as a hold so a later
        // genuine mouse drag + release completes a Swipe.
        bridge.process_events(
            &mut emu,
            &[egui::Event::PointerMoved(moved_pos)],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            600,
        );
        assert!(!bridge.hold_test_recognized);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

        bridge.process_events(
            &mut emu,
            &[
                egui::Event::PointerMoved(swipe_end),
                egui::Event::PointerButton {
                    pos: swipe_end,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
            false,
            rect,
            rect,
            Some(epoch),
            650,
        );
        assert!(!bridge.hold_test_recognized);
        assert!(matches!(
            emu.last_gesture(),
            Some(GestureEvent::Swipe {
                direction: app_core::touch::SwipeDirection::Left,
                ..
            })
        ));
    }

    #[test]
    fn sd_book_contents_draw_count_governs_row_taps() {
        // 1-chapter SD book draws only row 0, so tapping row 2 (previously
        // filled by demo chapter "Power") is ignored cleanly.
        let mut one = Emulator::boot(None);
        one.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        one.library_event(LibraryEvent::Loaded {
            book_id: app_core::ReaderSource::sd(0).book_id(),
            pages: 10,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        one.input(Button::Confirm);
        one.input(Button::Confirm);
        one.input(Button::Confirm);
        assert_eq!(one.state().view, AppView::Chapters);
        assert_eq!(
            one.displayed_hit_map
                .targets()
                .iter()
                .filter(|t| matches!(t.tap, Some(UiAction::ListRow { .. })))
                .count(),
            1
        );

        one.touch_down(220, 190, 100, None);
        one.touch_up(Some((220, 190)), 140);
        assert_eq!(one.state().view, AppView::Chapters);
        assert_eq!(one.state().chapter, 0);

        one.touch_down(220, 118, 200, None);
        one.touch_up(Some((220, 118)), 240);
        assert_eq!(one.state().view, AppView::Reading);
        assert_eq!(one.state().chapter, 0);

        // 10-chapter SD book draws all 10 chapters in portrait, so row 2 opens chapter 2
        // while undrawn row 10 below it is ignored.
        let mut ten = Emulator::boot(None);
        ten.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        ten.library_event(LibraryEvent::Loaded {
            book_id: app_core::ReaderSource::sd(0).book_id(),
            pages: 50,
            complete: true,
            chapters: 10,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        ten.input(Button::Confirm);
        ten.input(Button::Confirm);
        ten.input(Button::Confirm);
        assert_eq!(ten.state().view, AppView::Chapters);
        assert_eq!(
            ten.displayed_hit_map
                .targets()
                .iter()
                .filter(|t| matches!(t.tap, Some(UiAction::ListRow { .. })))
                .count(),
            10
        );

        ten.touch_down(220, 478, 100, None);
        ten.touch_up(Some((220, 478)), 140);
        assert_eq!(ten.state().view, AppView::Chapters);

        ten.touch_down(220, 190, 200, None);
        ten.touch_up(Some((220, 190)), 240);
        assert_eq!(ten.state().view, AppView::Reading);
        assert_eq!(ten.state().chapter, 2);
    }

    fn tap_center(emu: &mut Emulator, rect: display::Rect, clock_ms: &mut u32) {
        let x = rect.x + rect.w / 2;
        let y = rect.y + rect.h / 2;
        emu.touch_down(x, y, *clock_ms, None);
        *clock_ms += 40;
        emu.touch_up(Some((x, y)), *clock_ms);
        *clock_ms += 60;
    }

    fn find_target_rect(emu: &Emulator, action: UiAction) -> display::Rect {
        emu.displayed_hit_map()
            .targets()
            .iter()
            .find(|t| t.tap == Some(action))
            .unwrap_or_else(|| panic!("missing tap target {action:?} in {:?}", emu.state().view))
            .bounds
    }

    fn open_type_sheet(emu: &mut Emulator, clock_ms: &mut u32) {
        for overlay in [
            app_core::ReadingOverlay::TouchHub,
            app_core::ReadingOverlay::TouchTypeSheet,
        ] {
            let rect = find_target_rect(emu, UiAction::OpenReadingOverlay(overlay));
            tap_center(emu, rect, clock_ms);
        }
    }

    /// Close the Type sheet when it is open, which lays the book out in the
    /// type picked on it.
    fn close_type_sheet(emu: &mut Emulator, clock_ms: &mut u32) {
        if emu.state().reading_overlay.is_touch_type_sheet() {
            let rect = find_target_rect(emu, UiAction::DismissReadingOverlay);
            tap_center(emu, rect, clock_ms);
        }
    }

    fn has_action(emu: &Emulator, target: UiAction) -> bool {
        emu.displayed_hit_map()
            .targets()
            .iter()
            .any(|t| t.tap == Some(target))
    }

    fn find_setting_rect(
        emu: &Emulator,
        key: app_core::SettingKey,
        want_value: app_core::SettingValue,
    ) -> display::Rect {
        emu.displayed_hit_map()
            .targets()
            .iter()
            .find(|t| {
                t.tap
                    == Some(UiAction::SetSetting {
                        key,
                        value: want_value,
                    })
            })
            .unwrap_or_else(|| panic!("missing setting target {key:?} = {want_value:?}"))
            .bounds
    }

    fn assert_touch_hit_map_invariants(emu: &Emulator, label: &str) {
        let map = emu.displayed_hit_map();
        assert!(!map.overflowed(), "{label}: hit map overflowed");
        assert!(
            map.len() <= app_core::touch::MAX_HIT_TARGETS,
            "{label}: {} targets > {}",
            map.len(),
            app_core::touch::MAX_HIT_TARGETS
        );
        for (i, t) in map.targets().iter().enumerate() {
            assert!(
                t.bounds.x + t.bounds.w <= map.frame_width
                    && t.bounds.y + t.bounds.h <= map.frame_height,
                "{label}: out of bounds target {i} {:?}",
                t.bounds
            );
            if t.tap.is_some() || t.long_press.is_some() {
                assert!(
                    t.bounds.w >= 56 && t.bounds.h >= 56,
                    "{label}: target {i} {:?} < 56x56",
                    t.bounds
                );
                if t.bounds.y == 0
                    && matches!(t.tap, Some(UiAction::Back | UiAction::DismissLibraryModal))
                {
                    assert!(
                        t.bounds.w >= 64 && t.bounds.h >= 56,
                        "{label}: header back {i} {:?} < 64x56",
                        t.bounds
                    );
                }
            }
            assert!(
                !matches!(t.tap, Some(UiAction::LegacyButton(_)))
                    && !matches!(t.long_press, Some(UiAction::LegacyButton(_))),
                "{label}: target {i} used LegacyButton"
            );
            for (_j, other) in map.targets().iter().enumerate().skip(i + 1) {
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
    }

    #[test]
    fn touch_first_shell_end_to_end_flows_and_refresh_discipline() {
        let mut clock = 100u32;
        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        assert_eq!(emu.state().view, AppView::Home);
        assert_eq!(emu.state().input_model, UiInputModel::TouchFirst);
        assert_touch_hit_map_invariants(&emu, "Home initial");

        // Ignored physical keys on TouchFirst shell owe 0 refreshes even if battery changes.
        let r0 = emu.refresh_count();
        emu.apply_input_event(InputEvent::Sample {
            button: Some(Button::Confirm),
            battery_percent: 71,
        });
        emu.apply_input_event(InputEvent::Sample {
            button: Some(Button::Back),
            battery_percent: 69,
        });
        assert_eq!(
            emu.refresh_count(),
            r0,
            "ignored bezel keys must cost 0 refreshes"
        );
        assert_eq!(emu.state().view, AppView::Home);

        // Whitespace tap on Home costs 0 refreshes.
        emu.touch_down(10, 420, clock, None);
        clock += 40;
        emu.touch_up(Some((10, 420)), clock);
        clock += 60;
        assert_eq!(
            emu.refresh_count(),
            r0,
            "whitespace tap must cost 0 refreshes"
        );

        // Open Library via dock tap (costs 1 refresh).
        let lib_rect = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_rect, &mut clock);
        assert_eq!(emu.state().view, AppView::Library);
        assert_eq!(emu.refresh_count(), r0 + 1);
        assert_touch_hit_map_invariants(&emu, "Library empty");

        // Scan 12 items (10 books + 2 folders), partial page 2 has 2 items.
        emu.library_event(LibraryEvent::Scanned {
            count: 12,
            catalog_epoch: 1,
        });
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state().library_browse_epoch + 1,
            depth: 0,
            count: 12,
            books: 10,
            selection: 0,
        });
        assert_touch_hit_map_invariants(&emu, "Library p1");

        // Long-press hold on book row 1 opens Actions Sheet and consumes lift cleanly.
        let r_before_hold = emu.refresh_count();
        let row1_rect = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 1,
                toggle_expand: false,
            },
        );
        let hx = row1_rect.x + row1_rect.w / 2;
        let hy = row1_rect.y + row1_rect.h / 2;
        emu.touch_down(hx, hy, clock, None);
        clock += 520;
        emu.touch_tick(clock);
        assert!(matches!(
            emu.state().library_menu,
            app_core::LibraryMenu::Sheet { .. }
        ));
        assert_eq!(emu.refresh_count(), r_before_hold + 1);
        // Lift must NOT fire tap/sheet action.
        clock += 30;
        emu.touch_up(Some((hx, hy)), clock);
        clock += 60;
        assert!(matches!(
            emu.state().library_menu,
            app_core::LibraryMenu::Sheet { .. }
        ));
        assert_eq!(emu.refresh_count(), r_before_hold + 1);
        assert_touch_hit_map_invariants(&emu, "Library sheet");

        // Details -> Close.
        let details_rect = find_target_rect(&emu, UiAction::LibrarySheetAction { row: 1 });
        tap_center(&mut emu, details_rect, &mut clock);
        assert_eq!(emu.state().library_menu, app_core::LibraryMenu::Details);
        assert_touch_hit_map_invariants(&emu, "Library details");
        let close_rect = find_target_rect(&emu, UiAction::DismissLibraryModal);
        tap_center(&mut emu, close_rect, &mut clock);
        assert_eq!(emu.state().library_menu, app_core::LibraryMenu::None);

        // Hold again -> Busy on ClearCache with hold_storage -> Done.
        emu.set_hold_storage(true);
        let hx = row1_rect.x + row1_rect.w / 2;
        let hy = row1_rect.y + row1_rect.h / 2;
        emu.touch_down(hx, hy, clock, None);
        clock += 520;
        emu.touch_tick(clock);
        emu.touch_up(Some((hx, hy)), clock + 20);
        clock += 80;
        let clear_rect = find_target_rect(&emu, UiAction::LibrarySheetAction { row: 0 });
        tap_center(&mut emu, clear_rect, &mut clock);
        assert!(matches!(
            emu.state().library_menu,
            app_core::LibraryMenu::Busy { .. }
        ));
        let req_id = emu.outstanding_request().expect("busy request");
        emu.set_hold_storage(false);
        emu.library_event(LibraryEvent::CacheCleared {
            request_id: req_id,
            ok: true,
        });
        assert!(matches!(
            emu.state().library_menu,
            app_core::LibraryMenu::Done { ok: true, .. }
        ));

        // Page Next in Library -> partial page 2 (only row 11 exists; bottom rows are whitespace).
        let next_rect = find_target_rect(&emu, UiAction::ListPageNext);
        tap_center(&mut emu, next_rect, &mut clock);
        assert_eq!(emu.state().touch_viewport_start, 11);
        let r_partial = emu.refresh_count();
        // Tap empty row slot 5 (y ~ 372) on partial last page -> 0 refreshes.
        emu.touch_down(220, 372, clock, None);
        clock += 40;
        emu.touch_up(Some((220, 372)), clock);
        clock += 60;
        assert_eq!(
            emu.refresh_count(),
            r_partial,
            "partial last page empty slot must cost 0 refreshes"
        );
        // Boundary swipe left on last page -> 0 refreshes.
        emu.touch_down(360, 220, clock, None);
        clock += 20;
        emu.touch_move(160, 220, clock);
        clock += 20;
        emu.touch_up(Some((160, 220)), clock);
        clock += 60;
        assert_eq!(
            emu.refresh_count(),
            r_partial,
            "boundary swipe on last page must cost 0 refreshes"
        );

        // Open book row 0 on page 1 (swipe right to page 1 first).
        emu.touch_down(140, 220, clock, None);
        clock += 20;
        emu.touch_move(340, 220, clock);
        clock += 20;
        emu.touch_up(Some((340, 220)), clock);
        clock += 60;
        assert_eq!(emu.state().touch_viewport_start, 0);
        let row0_rect = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0_rect, &mut clock);
        assert_eq!(emu.state().view, AppView::Reading);
        assert_eq!(emu.reader_status_name(), "Loading");
        let opening = emu.state;
        let opening_command = emu.last_storage;
        let opening_refreshes = emu.refresh_count();
        emu.home_tap();
        emu.input(Button::PageNext);
        emu.input(Button::PagePrevious);
        assert_eq!(emu.state, opening);
        assert_eq!(emu.last_storage, opening_command);
        assert_eq!(emu.refresh_count(), opening_refreshes);
        let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_pages[..4].copy_from_slice(&[0, 3, 6, 8]);
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(1),
            text_replaced: true,
            request_tag: emu.sd_open_pending.expect("open pending").1,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_touch_hit_map_invariants(&emu, "Reading bare portrait");

        // Tap right zone to advance (from loaded page 1 to page 2), then tap center -> TouchHub.
        let right_zone = find_target_rect(&emu, UiAction::PageNext);
        tap_center(&mut emu, right_zone, &mut clock);
        assert_eq!(emu.state().page, 2);
        let hub_btn = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_btn, &mut clock);
        assert!(emu.state().reading_overlay.is_touch_hub());
        assert_touch_hit_map_invariants(&emu, "Reading TouchHub portrait");

        // Outside tap dismisses TouchHub without moving page.
        let r_sheet = emu.refresh_count();
        emu.touch_down(240, 120, clock, None);
        clock += 40;
        emu.touch_up(Some((240, 120)), clock);
        clock += 60;
        assert!(emu.state().reading_overlay.is_none());
        assert_eq!(emu.state().page, 2);
        assert_eq!(emu.refresh_count(), r_sheet + 1);

        // Open TouchHub again, press physical PageNext -> dismisses hub AND turns 1 page.
        let hub_btn = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_btn, &mut clock);
        assert!(emu.state().reading_overlay.is_touch_hub());
        emu.input(Button::PageNext);
        assert!(emu.state().reading_overlay.is_none());
        assert_eq!(emu.state().page, 3);

        // Open TouchHub -> HomeTap dismisses hub first, second HomeTap goes Home!
        let hub_btn = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_btn, &mut clock);
        assert!(emu.state().reading_overlay.is_touch_hub());
        emu.home_tap();
        assert_eq!(emu.state().view, AppView::Reading);
        assert!(emu.state().reading_overlay.is_none());
        emu.home_tap();
        assert_eq!(emu.state().view, AppView::Home);

        // Home Settings -> switch Orientation to Landscape on page 1, verify Landscape paging,
        // and return to Reading -> TouchHub works in Landscape too!
        let settings_rect = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
        tap_center(&mut emu, settings_rect, &mut clock);
        assert_eq!(emu.state().view, AppView::Settings);
        assert_touch_hit_map_invariants(&emu, "Settings p1");
        let land_rect = find_setting_rect(
            &emu,
            app_core::SettingKey::Orientation,
            app_core::SettingValue::Orientation(
                app_core::DisplayOrientation::LandscapeButtonsBottom,
            ),
        );
        tap_center(&mut emu, land_rect, &mut clock);
        assert_eq!(
            emu.state().orientation,
            app_core::DisplayOrientation::LandscapeButtonsBottom
        );
        assert_eq!(emu.state().touch_viewport_start, 5);
        assert_touch_hit_map_invariants(&emu, "Settings p2 Landscape");
        let prev_page = find_target_rect(&emu, UiAction::ListPagePrev);
        tap_center(&mut emu, prev_page, &mut clock);
        assert_eq!(emu.state().touch_viewport_start, 0);
        assert_touch_hit_map_invariants(&emu, "Settings p1 Landscape");
        // Footer Home -> Continue opens Reading in Landscape -> center tap opens TouchHub!
        let back_rect = find_target_rect(&emu, UiAction::Back);
        tap_center(&mut emu, back_rect, &mut clock);
        assert_eq!(emu.state().view, AppView::Home);
        let cont_rect = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, cont_rect, &mut clock);
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(2),
            text_replaced: true,
            request_tag: emu.sd_open_pending.expect("open pending").1,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let land_hub_btn = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, land_hub_btn, &mut clock);
        assert!(
            emu.state().reading_overlay.is_touch_hub(),
            "landscape TouchHub must open on TouchFirst"
        );
        assert_touch_hit_map_invariants(&emu, "Reading TouchHub landscape");

        // Wireless connect/forget flow from Home.
        emu.home_tap();
        emu.home_tap();
        assert_eq!(emu.state().view, AppView::Home);
        let wifi_rect = find_target_rect(&emu, UiAction::OpenView(AppView::Wireless));
        tap_center(&mut emu, wifi_rect, &mut clock);
        assert_eq!(emu.state().view, AppView::Wireless);
        assert_touch_hit_map_invariants(&emu, "Wireless idle");
        let forget_rect = find_target_rect(&emu, UiAction::ForgetWifi);
        let storage_before = emu.last_storage;
        tap_center(&mut emu, forget_rect, &mut clock);
        assert_eq!(emu.state().sync_status, app_core::SyncStatus::ForgetPending);
        assert_eq!(emu.last_storage, storage_before);
        let confirm_rect = find_target_rect(&emu, UiAction::ForgetWifi);
        tap_center(&mut emu, confirm_rect, &mut clock);
        assert_eq!(emu.state().sync_status, app_core::SyncStatus::NotConfigured);
        assert_eq!(
            emu.last_storage,
            Some(StorageCommand::ForgetWifiCredentials)
        );
        assert_touch_hit_map_invariants(&emu, "Wireless not-configured");

        // Sleep + wake preserves TouchFirst and frontlight_available.
        emu.input(Button::Power);
        assert!(emu.sleeping());
        emu.input(Button::Power);
        assert!(!emu.sleeping());
        assert_eq!(emu.state().input_model, UiInputModel::TouchFirst);
        assert!(emu.state().frontlight_available);
        assert_eq!(emu.state().view, AppView::Home);
    }

    #[test]
    fn touch_first_all_four_orientations_hit_map_invariants() {
        for orientation in [
            app_core::DisplayOrientation::PortraitButtonsLeft,
            app_core::DisplayOrientation::PortraitButtonsRight,
            app_core::DisplayOrientation::LandscapeButtonsBottom,
            app_core::DisplayOrientation::LandscapeButtonsTop,
        ] {
            let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
            emu.set_custom_font_available(true);
            emu.state.orientation = orientation;
            emu.state.view = AppView::Home;
            emu.render(app_core::RenderKind::Page);
            assert_touch_hit_map_invariants(&emu, &format!("Home {orientation:?}"));

            emu.library_event(LibraryEvent::Scanned {
                count: 14,
                catalog_epoch: 1,
            });
            emu.library_event(LibraryEvent::FolderListed {
                request_id: None,
                browse_epoch: emu.state().library_browse_epoch + 1,
                depth: 0,
                count: 14,
                books: 12,
                selection: 0,
            });
            emu.state.view = AppView::Library;
            emu.render(app_core::RenderKind::Page);
            assert_touch_hit_map_invariants(&emu, &format!("Library {orientation:?}"));

            emu.state.view = AppView::Settings;
            emu.state.touch_viewport_start = 0;
            emu.render(app_core::RenderKind::Page);
            assert_touch_hit_map_invariants(&emu, &format!("Settings p1 {orientation:?}"));
            emu.state.touch_viewport_start = 5;
            emu.render(app_core::RenderKind::Page);
            assert_touch_hit_map_invariants(&emu, &format!("Settings p2 {orientation:?}"));

            emu.state.view = AppView::Wireless;
            emu.render(app_core::RenderKind::Page);
            assert_touch_hit_map_invariants(&emu, &format!("Wireless {orientation:?}"));
        }
    }

    #[test]
    fn touch_hub_coordinate_driven_open_swallows_chapter_nav_and_render_counts() {
        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 1000u32;

        // Open built-in guide via Home Continue -> bare reading in portrait.
        let cont = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, cont, &mut clock);
        assert_eq!(emu.state().view, AppView::Reading);
        assert!(emu.state().reading_overlay.is_none());

        // Center tap opens TouchHub in 1 refresh.
        let r0 = emu.refresh_count();
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        assert_eq!(
            emu.state().reading_overlay,
            app_core::ReadingOverlay::TouchHub
        );
        assert_eq!(emu.refresh_count(), r0 + 1);
        assert_eq!(emu.displayed_hit_map.len(), 15);
        assert_touch_hit_map_invariants(&emu, "Built-in TouchHub portrait");

        // The swallow targets inside the card (header info, progress band,
        // disabled ChapterPrev at chapter 0, and the minus of each row with the
        // light off and cool) take a tap with no refresh and keep the hub
        // open. The two tracks answer a tap, so they are left out here.
        let tracks = emu.displayed_hit_map.light_tracks();
        let swallow_points: Vec<(u16, u16)> = emu
            .displayed_hit_map
            .targets()
            .iter()
            .filter(|t| t.tap.is_none() && t.long_press.is_none())
            .filter(|t| t.bounds != tracks.brightness && t.bounds != tracks.warmth)
            .map(|t| (t.bounds.x + t.bounds.w / 2, t.bounds.y + t.bounds.h / 2))
            .collect();
        assert_eq!(
            swallow_points.len(),
            5,
            "header + progress + disabled Prev + the disabled minus of each row"
        );
        let r_swallow = emu.refresh_count();
        for (x, y) in swallow_points {
            emu.touch_down(x, y, clock, None);
            clock += 40;
            emu.touch_up(Some((x, y)), clock);
            clock += 40;
            emu.touch_tick(clock);
            assert_eq!(
                emu.state().reading_overlay,
                app_core::ReadingOverlay::TouchHub
            );
            assert_eq!(emu.refresh_count(), r_swallow);
        }

        // Built-in ChapterNext jumps immediately in 1 refresh and dismisses TouchHub.
        let next_ch = find_target_rect(&emu, UiAction::ChapterNext);
        let r_ch = emu.refresh_count();
        tap_center(&mut emu, next_ch, &mut clock);
        assert_eq!(emu.state().chapter, 1);
        assert_eq!(emu.state().reading_overlay, app_core::ReadingOverlay::None);
        assert_eq!(emu.refresh_count(), r_ch + 1);

        // Reopen TouchHub -> Close button dismisses in 1 refresh without moving chapter.
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let close_btn = find_target_rect(&emu, UiAction::DismissReadingOverlay);
        let r_close = emu.refresh_count();
        tap_center(&mut emu, close_btn, &mut clock);
        assert_eq!(emu.state().reading_overlay, app_core::ReadingOverlay::None);
        assert_eq!(emu.state().chapter, 1);
        assert_eq!(emu.refresh_count(), r_close + 1);

        // SD book: hub-origin ChapterNext emits JumpChapter and holds pre-jump dismissal render until Loaded.
        emu.home_tap();
        emu.library_event(LibraryEvent::Scanned {
            count: 2,
            catalog_epoch: 1,
        });
        let lib_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_btn, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_pages[..4].copy_from_slice(&[0, 3, 6, 8]);
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: emu.sd_open_pending.expect("open pending").1,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let r_before_jump = emu.refresh_count();
        let next_sd_ch = find_target_rect(&emu, UiAction::ChapterNext);
        tap_center(&mut emu, next_sd_ch, &mut clock);
        let jump_req_id = match emu.last_storage {
            Some(StorageCommand::JumpChapter {
                request_id,
                chapter: 1,
                ..
            }) => request_id,
            other => panic!("expected JumpChapter(1), got {other:?}"),
        };
        let jump_tag = app_core::loaded_request_tag(jump_req_id);
        assert_eq!(
            emu.refresh_count(),
            r_before_jump,
            "SD hub JumpChapter must hold pre-jump dismissal render until Loaded"
        );
        // Stale reply (wrong request_tag) and sync_event must neither release the hold nor repaint.
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: false,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: false,
            request_tag: jump_tag.wrapping_add(1),
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        emu.sync_event(app_core::SyncEvent::Connected([192, 168, 1, 2]));
        emu.set_input_model(UiInputModel::BezelKeys);
        let optimistic = emu.state();
        emu.input(Button::PageNext);
        assert_eq!(emu.state(), optimistic);
        emu.set_input_model(UiInputModel::TouchFirst);
        assert!(emu.touch_open_pending());
        assert_eq!(emu.refresh_count(), r_before_jump);
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 1,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(3),
            text_replaced: true,
            request_tag: jump_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert!(!emu.touch_open_pending());
        assert_eq!(emu.refresh_count(), r_before_jump + 1);
        assert_eq!(emu.state().chapter, 1);
        assert_eq!(emu.state().page, 3);
        assert_eq!(emu.state().reading_overlay, app_core::ReadingOverlay::None);

        // Sync-refused (BookOpenFailed) reply matching request_tag rolls back to TouchHub & releases hold.
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let next_sd_ch = find_target_rect(&emu, UiAction::ChapterNext);
        tap_center(&mut emu, next_sd_ch, &mut clock);
        let fail_req_id = match emu.last_storage {
            Some(StorageCommand::JumpChapter {
                request_id,
                chapter: 2,
                ..
            }) => request_id,
            other => panic!("expected JumpChapter(2), got {other:?}"),
        };
        let fail_tag = app_core::loaded_request_tag(fail_req_id);
        // Same-layout offsets arriving during a held jump survive refusal.
        emu.library_event(LibraryEvent::ChapterPage {
            book_id: emu.state().book_id,
            chapter: 3,
            page: 9,
        });
        // Wrong-tag BookOpenFailed must be discarded without clearing the hold.
        emu.library_event(LibraryEvent::BookOpenFailed {
            book_id: emu.state().book_id,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: fail_tag.wrapping_add(1),
        });
        assert!(emu.touch_open_pending());
        emu.library_event(LibraryEvent::BookOpenFailed {
            book_id: emu.state().book_id,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: fail_tag,
        });
        assert!(!emu.touch_open_pending());
        assert_eq!(
            emu.state().reading_overlay,
            app_core::ReadingOverlay::TouchHub
        );
        assert_eq!(emu.state().chapter, 1);
        assert_eq!(emu.state().sd_chapter_pages[3], 9);
        assert!(matches!(
            emu.last_storage,
            Some(StorageCommand::JumpChapter { request_id, .. }) if request_id == fail_req_id
        ));
        // A second refusal after changing the input model restores the
        // same settled page, but cannot resurrect a TouchHub in BezelKeys.
        let settled_page = emu.state().page;
        let next_sd_ch = find_target_rect(&emu, UiAction::ChapterNext);
        tap_center(&mut emu, next_sd_ch, &mut clock);
        let (_, switched_tag) = emu.pending_touch_jump().expect("pending jump");
        emu.set_input_model(UiInputModel::BezelKeys);
        emu.library_event(LibraryEvent::BookOpenFailed {
            book_id: emu.state().book_id,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: switched_tag,
        });
        assert_eq!(emu.state().reading_overlay, app_core::ReadingOverlay::None);
        assert_eq!(emu.state().page, settled_page);
        assert_eq!(emu.state().chapter, 1);
        emu.set_input_model(UiInputModel::TouchFirst);
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        // Fresh tap works after BookOpenFailed rollback.
        let next_sd_ch = find_target_rect(&emu, UiAction::ChapterNext);
        tap_center(&mut emu, next_sd_ch, &mut clock);
        assert!(emu.touch_open_pending());
        let retry_tag = app_core::loaded_request_tag(match emu.last_storage {
            Some(StorageCommand::JumpChapter { request_id, .. }) => request_id,
            other => panic!("expected JumpChapter, got {other:?}"),
        });
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 2,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(7),
            text_replaced: true,
            request_tag: retry_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert!(!emu.touch_open_pending());
        assert_eq!(emu.state().chapter, 2);
        assert_eq!(emu.state().page, 7);
        assert!(matches!(
            emu.last_storage,
            Some(StorageCommand::JumpChapter { request_id, .. })
                if app_core::loaded_request_tag(request_id) == retry_tag
        ));
        // Reset chapter/page back to 1/3 for subsequent Contents/Library checks below.
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let prev_sd_ch = find_target_rect(&emu, UiAction::ChapterPrev);
        tap_center(&mut emu, prev_sd_ch, &mut clock);
        let prev_tag = app_core::loaded_request_tag(match emu.last_storage {
            Some(StorageCommand::JumpChapter {
                request_id,
                chapter: 1,
                ..
            }) => request_id,
            other => panic!("expected JumpChapter, got {other:?}"),
        });
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 1,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(3),
            text_replaced: true,
            request_tag: prev_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        // Sleep cancels an optimistic jump, and its late reply cannot settle
        // a new Continue open for the same book.
        let origin = emu.state();
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let next = find_target_rect(&emu, UiAction::ChapterNext);
        tap_center(&mut emu, next, &mut clock);
        let (_, canceled_tag) = emu.pending_touch_jump().expect("pending jump");
        emu.input(Button::Power);
        emu.input(Button::Power);
        assert_eq!(emu.state().view, AppView::Home);
        assert_eq!(emu.state().page, origin.page);
        assert_eq!(emu.state().chapter, origin.chapter);
        emu.apply_input_event(InputEvent::Touch {
            action: UiAction::OpenView(AppView::Reading),
            frame_epoch: 0,
        });
        let open_tag = app_core::loaded_request_tag(match emu.last_storage {
            Some(StorageCommand::OpenBook { request_id, .. }) => request_id,
            other => panic!("expected Continue OpenBook, got {other:?}"),
        });
        let late = LibraryEvent::Loaded {
            book_id: origin.book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 2,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(6),
            text_replaced: true,
            request_tag: canceled_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        };
        let r_loading = emu.refresh_count();
        emu.library_event(late);
        assert_eq!(emu.refresh_count(), r_loading);
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Loading);
        assert_eq!(emu.state().page, origin.page);
        // An explicit background announcement cannot answer the tagged Continue.
        let mut background = late;
        if let LibraryEvent::Loaded { request_tag, .. } = &mut background {
            *request_tag = 0;
        }
        let waiting = emu.state();
        emu.library_event(background);
        assert_eq!(emu.state(), waiting);
        assert_eq!(emu.refresh_count(), r_loading);
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Loading);
        assert_eq!(emu.sd_open_pending, Some((origin.book_id, open_tag)));
        // Replaying the tag from an earlier *completed* TouchHub jump (`prev_tag`) while Continue
        // is outstanding must also be rejected rather than setting Ready prematurely.
        emu.library_event(LibraryEvent::Loaded {
            book_id: origin.book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 2,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(8),
            text_replaced: true,
            request_tag: prev_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.refresh_count(), r_loading);
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Loading);
        assert_eq!(emu.state().page, origin.page);
        emu.library_event(LibraryEvent::Loaded {
            book_id: origin.book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: origin.chapter,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(origin.page),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Ready);
        let r_settled = emu.refresh_count();
        // Replaying the completed jump tag AFTER Continue has settled must also be ignored
        // rather than reaching the reducer and triggering a spurious refresh.
        emu.library_event(LibraryEvent::Loaded {
            book_id: origin.book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 2,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(8),
            text_replaced: true,
            request_tag: prev_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.refresh_count(), r_settled);
        assert_eq!(emu.state().chapter, origin.chapter);
        assert_eq!(emu.state().page, origin.page);

        // Contents selections use the same hold as direct hub steps.
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let toc_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Chapters));
        tap_center(&mut emu, toc_btn, &mut clock);
        let settled = emu.state();
        let row = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Chapters,
                row: 2,
                toggle_expand: false,
            },
        );
        let r_contents = emu.refresh_count();
        tap_center(&mut emu, row, &mut clock);
        let (_, contents_tag) = emu.pending_touch_jump().expect("Contents jump held");
        assert_eq!(emu.refresh_count(), r_contents);
        emu.library_event(LibraryEvent::Loaded {
            book_id: settled.book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: settled.chapter,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(settled.page),
            text_replaced: true,
            request_tag: contents_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::OriginRestored,
            layout_stamp: None,
        });
        assert!(emu.pending_touch_jump().is_none());
        assert_eq!(emu.state().view, AppView::Reading);
        assert!(emu.state().reading_overlay.is_none());
        assert_eq!(emu.state().page, settled.page);

        // Library & Contents buttons inside TouchHub navigate cleanly.
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let toc_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Chapters));
        tap_center(&mut emu, toc_btn, &mut clock);
        assert_eq!(emu.state().view, AppView::Chapters);
        let back_btn = find_target_rect(&emu, UiAction::Back);
        tap_center(&mut emu, back_btn, &mut clock);
        assert_eq!(emu.state().view, AppView::Reading);

        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let lib_hub_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_hub_btn, &mut clock);
        assert_eq!(emu.state().view, AppView::Library);
    }

    /// A refused open puts the previous book back. Its mark goes back to
    /// the listing that book was picked from.
    #[test]
    fn a_refused_open_inside_a_folder_leaves_the_mark_with_the_previous_book() {
        let mut clock = 1000u32;
        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        // The root holds three books and one folder.
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state.library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 4,
            books: 3,
            selection: 0,
        });
        let library_row = |row| UiAction::ListRow {
            view: AppView::Library,
            row,
            toggle_expand: false,
        };
        let lib_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_btn, &mut clock);
        let root_book = find_target_rect(&emu, library_row(0));
        tap_center(&mut emu, root_book, &mut clock);
        let (book_id, open_tag) = emu.sd_open_pending.expect("root book open");
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 10,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        emu.home_tap();
        let lib_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_btn, &mut clock);
        assert_eq!(emu.open_library_row(), Some(0), "marked at the root");
        let folder = find_target_rect(&emu, library_row(3));
        tap_center(&mut emu, folder, &mut clock);
        assert_eq!(emu.state().library_depth, 1, "into the folder");
        assert_eq!(emu.open_library_row(), None);

        let folder_book = find_target_rect(&emu, library_row(1));
        tap_center(&mut emu, folder_book, &mut clock);
        let (refused_book, refused_tag) = emu.sd_open_pending.expect("folder book open");
        assert_ne!(refused_book, book_id);
        emu.library_event(LibraryEvent::BookOpenFailed {
            book_id: refused_book,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: refused_tag,
        });
        assert_eq!(emu.state().book_id, book_id, "the root book is back");
        assert_eq!(emu.state().library_depth, 1, "still in the folder");
        assert_eq!(emu.open_library_row(), None, "its mark is not in here");
        assert_eq!(emu.open_book_listing, (0, Vec::new()));
    }

    /// A scenario that holds storage answers a pick itself. The mark follows
    /// that answer the same way it follows the emulator's own.
    #[test]
    fn a_held_pick_answered_by_hand_marks_the_book_in_its_folder() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: 1,
        });
        // The root holds three books and one folder.
        emu.library_event(LibraryEvent::FolderListed {
            request_id: None,
            browse_epoch: emu.state.library_browse_epoch.wrapping_add(1),
            depth: 0,
            count: 4,
            books: 3,
            selection: 0,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        emu.input(Button::Previous);
        emu.input(Button::Confirm);
        assert_eq!(emu.state.library_depth, 1, "into the folder");

        emu.set_hold_storage(true);
        emu.input(Button::Confirm);
        let request_id = emu
            .state
            .library_browse
            .request_id()
            .expect("the pick waits for its answer");
        emu.library_event(LibraryEvent::RowIsBook {
            request_id,
            index: 0,
            catalog_epoch: emu.state.catalog_epoch,
        });
        assert_eq!(emu.state.view, app_core::AppView::Reading);
        assert_eq!(emu.open_book_listing.0, 1);
        assert_eq!(emu.open_library_row(), Some(0));

        // A scan leaves a card with no folders, so the sheet's Library
        // lists the root and not the folder the book was picked from.
        emu.set_hold_storage(false);
        emu.library_event(LibraryEvent::Scanned {
            count: 3,
            catalog_epoch: emu.state.catalog_epoch.wrapping_add(1),
        });
        assert_eq!(emu.state.view, app_core::AppView::Reading);
        emu.input(Button::Back);
        assert!(emu.state.reading_overlay.is_bezel_sheet());
        emu.input(Button::Previous);
        assert_eq!(emu.state.view, app_core::AppView::Library);
        assert!(emu.state.library_browse.is_idle());
        assert_eq!((emu.state.library_depth, emu.state.library_count), (0, 3));
        assert_eq!(emu.open_library_row(), Some(0));
    }

    #[test]
    fn touch_first_emulator_unreadable_retry_and_scan_retires_pending_jump() {
        let mut clock = 1000u32;
        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        emu.library_event(LibraryEvent::Scanned {
            count: 2,
            catalog_epoch: 1,
        });
        let lib_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_btn, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.expect("initial open pending").1;
        let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_pages[..4].copy_from_slice(&[0, 3, 6, 8]);
        let book_id = emu.state().book_id;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        // A refused cross-book open restores the actual prior book/view,
        // rather than marking the book that never loaded as ready.
        emu.home_tap();
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let prior = emu.state();
        let row1 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 1,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row1, &mut clock);
        let (refused_book, refused_tag) = emu.sd_open_pending.expect("second book open");
        assert_ne!(refused_book, book_id);
        emu.library_event(LibraryEvent::BookOpenFailed {
            book_id: refused_book,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: refused_tag,
        });
        assert_eq!(emu.state().book_id, prior.book_id);
        assert_eq!(emu.state().view, prior.view);
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Ready);
        assert!(emu.sd_open_pending.is_none());

        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let tag = emu.sd_open_pending.expect("reopen previous book").1;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        // 1. Unreadable Hub jump -> Home -> Retry -> BookOpenUnreadable clears Loading to Error so Home works.
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let next_ch = find_target_rect(&emu, UiAction::ChapterNext);
        tap_center(&mut emu, next_ch, &mut clock);
        let hub_jump_tag = emu.touch_jump_pending.expect("hub jump pending").1;
        emu.library_event(LibraryEvent::BookOpenUnreadable {
            book_id,
            request_tag: hub_jump_tag,
        });
        assert_eq!(emu.state().view, AppView::Reading);
        assert!(emu.state().book_unreadable());
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Error);

        emu.home_tap();
        assert_eq!(emu.state().view, AppView::Home);
        let retry_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, retry_btn, &mut clock);
        let retry_tag = emu.sd_open_pending.expect("retry open pending").1;
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Loading);
        emu.library_event(LibraryEvent::BookOpenUnreadable {
            book_id,
            request_tag: retry_tag,
        });
        assert!(emu.sd_open_pending.is_none());
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Error);
        emu.home_tap();
        assert_eq!(emu.state().view, AppView::Home);

        // 2. Scanned while a TouchHub jump is pending moves to Library (same book_id) and retires
        // touch_jump_pending so input in Library is not wedged.
        let lib_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_btn, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let tag2 = emu.sd_open_pending.expect("second open pending").1;
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: tag2,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_open = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub_open, &mut clock);
        let next_ch = find_target_rect(&emu, UiAction::ChapterNext);
        tap_center(&mut emu, next_ch, &mut clock);
        let retired_tag = emu.touch_jump_pending.expect("hub jump pending").1;
        emu.library_event(LibraryEvent::Scanned {
            count: 2,
            catalog_epoch: emu.state().catalog_epoch + 1,
        });
        assert_eq!(emu.state().view, AppView::Library);
        assert!(emu.touch_jump_pending.is_none());
        assert!(emu.canceled_jump_tags.contains(&retired_tag));
        // Input works immediately in Library.
        let back_btn = find_target_rect(&emu, UiAction::Back);
        tap_center(&mut emu, back_btn, &mut clock);
        assert_eq!(emu.state().view, AppView::Home);

        // 3. Sleep+wake while an SD open is pending retires its tag so stale Loaded does not mark Ready.
        let lib_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib_btn, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let (cancelled_book_id, cancelled_open_tag) = emu
            .sd_open_pending
            .expect("pending open before power sleep");
        emu.input(Button::Power);
        emu.input(Button::Power);
        assert_eq!(emu.state().view, AppView::Home);
        assert!(emu.sd_open_pending.is_none());
        assert!(emu.canceled_jump_tags.contains(&cancelled_open_tag));
        let r_home = emu.refresh_count();
        emu.library_event(LibraryEvent::Loaded {
            book_id: cancelled_book_id,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: cancelled_open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.refresh_count(), r_home);
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Loading);

        // Start an open from Library, then leave its Reading session in
        // BezelKeys before the refusal arrives. The old rollback would
        // reopen Library over the user's newer Home navigation.
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row1 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 1,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row1, &mut clock);
        let (reopened_book, retired) = emu.sd_open_pending.expect("Library open pending");
        emu.set_input_model(UiInputModel::BezelKeys);
        emu.input(Button::Back);
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Home);
        assert!(emu.sd_open_pending.is_none());
        let home = emu.state();
        let r_home = emu.refresh_count();
        emu.library_event(LibraryEvent::BookOpenFailed {
            book_id: reopened_book,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: retired,
        });
        assert_eq!(emu.state(), home);
        assert_eq!(emu.refresh_count(), r_home);

        // A replacement's untagged bezel reply must not be filtered by the
        // retired TouchFirst request.
        emu.input(Button::Confirm);
        assert_eq!(emu.state().book_id, reopened_book);
        assert!(emu.sd_open_pending.is_none());
        assert!(emu.canceled_jump_tags.contains(&retired));
        emu.library_event(LibraryEvent::Loaded {
            book_id: reopened_book,
            pages: 10,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        emu.set_input_model(UiInputModel::TouchFirst);
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Ready);
        assert!(!emu.touch_open_pending());

        // A settled overlay must also be normalized on model changes.
        let hub = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu, hub, &mut clock);
        let page = emu.state().page;
        emu.set_input_model(UiInputModel::BezelKeys);
        assert!(emu.state().reading_overlay.is_none());
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Reading);
        assert!(emu.state().reading_overlay.is_bezel_sheet());
        emu.set_input_model(UiInputModel::TouchFirst);
        assert!(emu.state().reading_overlay.is_none());
        assert_eq!(emu.state().page, page);
    }

    #[test]
    fn coordinate_driven_edge_slides_across_orientations_lifecycle_and_toggles() {
        for orientation in [
            app_core::DisplayOrientation::PortraitButtonsLeft,
            app_core::DisplayOrientation::LandscapeButtonsBottom,
            app_core::DisplayOrientation::PortraitButtonsRight,
            app_core::DisplayOrientation::LandscapeButtonsTop,
        ] {
            let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
            emu.state.orientation = orientation;
            emu.state.view = AppView::Home;
            emu.render(app_core::RenderKind::Page);
            let mut clock = 1_000u32;

            // Home (non-Reading) disables edge slides: vertical left-edge slide does not adjust light.
            let pwm_before_home = emu.frontlight_pwm_count();
            let saves_before_home = emu.frontlight_save_count();
            emu.touch_down(15, 250, clock, None);
            emu.touch_move(15, 190, clock + 20);
            emu.touch_up(Some((15, 190)), clock + 40);
            clock += 100;
            assert_eq!(emu.frontlight_pwm_count(), pwm_before_home);
            assert_eq!(emu.frontlight_save_count(), saves_before_home);

            // Enter bare Reading via Continue target.
            let open_read = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
            tap_center(&mut emu, open_read, &mut clock);
            assert_eq!(emu.state().view, AppView::Reading);
            assert!(emu.displayed_hit_map().edge_slide_enabled);

            let fw = emu.displayed_hit_map().frame_width;
            let left_x = 15u16;
            let right_x = fw - 15;
            let start_y = 300u16;

            // 1. Right-edge warmth slide at brightness == 0 updates warmth but keeps brightness == 0.
            let page_before = emu.state().page;
            let refreshes_before = emu.refresh_count();
            emu.touch_down(right_x, start_y, clock, None);
            emu.touch_move(right_x, start_y - 80, clock + 20);
            assert_eq!(emu.state().frontlight_brightness, 0);
            assert_eq!(emu.state().frontlight_warmth, 50);
            assert_eq!(emu.refresh_count(), refreshes_before);
            assert_eq!(emu.frontlight_save_count(), saves_before_home);
            emu.touch_up(Some((right_x, start_y - 80)), clock + 40);
            clock += 100;
            assert_eq!(emu.state().page, page_before);
            assert_eq!(emu.refresh_count(), refreshes_before);
            assert_eq!(emu.frontlight_save_count(), saves_before_home + 1);
            assert_eq!(emu.last_frontlight_save(), Some((0, 50)));

            // 2. Left-edge brightness slide updates brightness + remembered level cleanly with 0 repaints.
            emu.touch_down(left_x, start_y, clock, None);
            emu.touch_move(left_x, start_y - 24, clock + 20);
            assert_eq!(emu.state().frontlight_brightness, 10);
            emu.touch_move(left_x, start_y - 136, clock + 40);
            assert_eq!(emu.state().frontlight_brightness, 50);
            assert_eq!(emu.refresh_count(), refreshes_before);
            assert_eq!(emu.frontlight_save_count(), saves_before_home + 1);
            emu.touch_up(Some((left_x, start_y - 136)), clock + 60);
            clock += 100;
            assert_eq!(emu.state().page, page_before);
            assert_eq!(emu.refresh_count(), refreshes_before);
            assert_eq!(emu.frontlight_save_count(), saves_before_home + 2);
            assert_eq!(emu.last_frontlight_pwm(), Some((50, 50)));
            assert_eq!(emu.last_frontlight_save(), Some((50, 50)));

            // Home double-tap toggles OFF (0, 50) and back ON to remembered brightness (50, 50)
            // with 0 screen refreshes on Reading.
            emu.toggle_frontlight();
            assert_eq!(emu.state().frontlight_brightness, 0);
            assert_eq!(emu.refresh_count(), refreshes_before);
            assert_eq!(emu.frontlight_save_count(), saves_before_home + 3);
            emu.toggle_frontlight();
            assert_eq!(emu.state().frontlight_brightness, 50);
            assert_eq!(emu.refresh_count(), refreshes_before);
            assert_eq!(emu.frontlight_save_count(), saves_before_home + 4);

            // 3. Unchanged slide (up then back to start) owes 0 saves.
            emu.touch_down(left_x, start_y, clock, None);
            emu.touch_move(left_x, start_y - 24, clock + 20);
            assert_eq!(emu.state().frontlight_brightness, 75);
            emu.touch_move(left_x, start_y, clock + 40);
            assert_eq!(emu.state().frontlight_brightness, 50);
            emu.touch_up(Some((left_x, start_y)), clock + 60);
            clock += 100;
            assert_eq!(emu.frontlight_save_count(), saves_before_home + 4);

            // 4. TouchHub overlay disables edge slide; frontlight_available = false disables edge slide.
            let hub = find_target_rect(
                &emu,
                UiAction::OpenReadingOverlay(app_core::ReadingOverlay::TouchHub),
            );
            tap_center(&mut emu, hub, &mut clock);
            assert!(!emu.displayed_hit_map().edge_slide_enabled);
            let pwm_hub = emu.frontlight_pwm_count();
            emu.touch_down(left_x, start_y, clock, None);
            emu.touch_move(left_x, start_y - 80, clock + 20);
            emu.touch_up(Some((left_x, start_y - 80)), clock + 40);
            clock += 100;
            assert_eq!(emu.frontlight_pwm_count(), pwm_hub);
            assert_eq!(emu.state().frontlight_brightness, 50);

            // Dismiss hub -> return to bare Reading; test 8 s stationary timeout finalization.
            let close = find_target_rect(&emu, UiAction::DismissReadingOverlay);
            tap_center(&mut emu, close, &mut clock);
            assert!(emu.displayed_hit_map().edge_slide_enabled);

            let saves_before_timeout = emu.frontlight_save_count();
            emu.touch_down(left_x, start_y, clock, None);
            emu.touch_move(left_x, start_y - 24, clock + 20);
            assert_eq!(emu.state().frontlight_brightness, 75);
            assert_eq!(emu.frontlight_save_count(), saves_before_timeout);
            emu.touch_tick(
                clock + 20 + app_core::touch::GestureConfig::DEFAULT.max_stationary_hold_ms,
            );
            assert_eq!(emu.frontlight_save_count(), saves_before_timeout + 1);
            assert_eq!(emu.last_frontlight_save(), Some((75, 50)));
            emu.touch_up(None, clock + 9_000);
            clock += 10_000;

            // Active slide interrupted by Power finalizes once before sleep.
            emu.touch_down(left_x, start_y, clock, None);
            emu.touch_move(left_x, start_y + 24, clock + 20);
            assert_eq!(emu.state().frontlight_brightness, 50);
            emu.input(Button::Power);
            assert!(emu.sleeping);
            assert_eq!(emu.frontlight_save_count(), saves_before_timeout + 2);
            assert_eq!(emu.last_frontlight_save(), Some((50, 50)));
            emu.input(Button::Power);
            assert!(!emu.sleeping);

            // frontlight_available = false disables edge slides on bare Reading.
            let open_read = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
            tap_center(&mut emu, open_read, &mut clock);
            assert_eq!(emu.state().view, AppView::Reading);
            assert!(emu.displayed_hit_map().edge_slide_enabled);
            emu.set_frontlight_available(false);
            assert!(!emu.displayed_hit_map().edge_slide_enabled);
            let pwm_nolight = emu.frontlight_pwm_count();
            emu.touch_down(left_x, start_y, clock, None);
            emu.touch_move(left_x, start_y - 80, clock + 20);
            emu.touch_up(Some((left_x, start_y - 80)), clock + 40);
            clock += 100;
            assert_eq!(emu.frontlight_pwm_count(), pwm_nolight);

            // Settings parity: re-enable frontlight -> Settings -> toggle & edit sync PWM/saves.
            emu.set_frontlight_available(true);
            emu.home_tap();
            let open_settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
            tap_center(&mut emu, open_settings, &mut clock);
            let brighter = UiAction::StepFrontlight {
                warmth: false,
                up: true,
            };
            if !has_action(&emu, brighter) {
                let next_page = find_target_rect(&emu, UiAction::ListPageNext);
                tap_center(&mut emu, next_page, &mut clock);
            }
            // Each step changes the light and saves it at once. The label
            // repaints once, after the taps have stopped.
            let r_settings = emu.refresh_count();
            let b_rect = find_target_rect(&emu, brighter);
            tap_center(&mut emu, b_rect, &mut clock);
            assert_eq!(emu.state().frontlight_brightness, 75);
            assert_eq!(emu.last_frontlight_pwm(), Some((75, 50)));
            assert_eq!(emu.last_frontlight_save(), Some((75, 50)));
            tap_center(&mut emu, b_rect, &mut clock);
            assert_eq!(emu.state().frontlight_brightness, 100);
            assert_eq!(emu.last_frontlight_pwm(), Some((100, 50)));
            assert_eq!(emu.last_frontlight_save(), Some((100, 50)));
            assert_eq!(emu.refresh_count(), r_settings, "steps hold the repaint");
            clock += app_core::TOUCH_STEP_REPAINT_QUIET_MS;
            emu.touch_tick(clock);
            assert_eq!(emu.refresh_count(), r_settings + 1, "one repaint for both");
            assert!(
                !has_action(&emu, brighter),
                "the repainted row has no step past the top level"
            );
            emu.toggle_frontlight();
            assert_eq!(emu.state().frontlight_brightness, 0);
            assert_eq!(emu.refresh_count(), r_settings + 2);
        }
    }

    /// Power can arrive inside a Settings step's quiet window. Sleep drops
    /// the held repaint, so nothing draws on the sleep frame.
    #[test]
    fn a_held_settings_step_repaint_does_not_draw_on_a_sleeping_panel() {
        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 1_000u32;
        let open_settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
        tap_center(&mut emu, open_settings, &mut clock);
        let brighter = UiAction::StepFrontlight {
            warmth: false,
            up: true,
        };
        if !has_action(&emu, brighter) {
            let next_page = find_target_rect(&emu, UiAction::ListPageNext);
            tap_center(&mut emu, next_page, &mut clock);
        }
        let step = find_target_rect(&emu, brighter);
        let level = emu.state().frontlight_brightness;
        tap_center(&mut emu, step, &mut clock);
        assert_ne!(emu.state().frontlight_brightness, level, "the step landed");

        emu.input(Button::Power);
        assert!(emu.sleeping());
        let asleep = emu.refresh_count();
        clock += app_core::TOUCH_STEP_REPAINT_QUIET_MS;
        emu.touch_tick(clock);
        emu.settle_step_repaint();
        assert!(emu.sleeping());
        assert_eq!(emu.refresh_count(), asleep, "the sleep frame stays up");
    }

    #[test]
    fn a_finger_held_at_the_settle_keeps_the_settings_step_repaint_owed() {
        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 1_000u32;
        let open_settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
        tap_center(&mut emu, open_settings, &mut clock);
        let brighter = UiAction::StepFrontlight {
            warmth: false,
            up: true,
        };
        if !has_action(&emu, brighter) {
            let next_page = find_target_rect(&emu, UiAction::ListPageNext);
            tap_center(&mut emu, next_page, &mut clock);
        }
        let step = find_target_rect(&emu, brighter);
        tap_center(&mut emu, step, &mut clock);

        // The next tap is still down when the scenario settles.
        let (x, y) = (step.x + step.w / 2, step.y + step.h / 2);
        emu.touch_down(x, y, clock, None);
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);
        let drawn = emu.refresh_count();
        emu.settle_step_repaint();
        assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);
        assert_eq!(emu.refresh_count(), drawn, "the labels wait for the lift");
        // The lift below is a step of its own and would owe a repaint
        // anyway, so check here that the first one is still owed.
        assert!(emu.step_repaint_at_ms.is_some(), "the repaint stays owed");

        clock += 40;
        emu.touch_up(Some((x, y)), clock);
        emu.settle_step_repaint();
        assert_eq!(emu.refresh_count(), drawn + 1, "one repaint after the lift");
    }

    #[test]
    fn the_window_model_switch_gives_the_touch_board_a_clock() {
        let mut emu = Emulator::boot_with_options(None, UiInputModel::BezelKeys, false);
        emu.switch_board(UiInputModel::TouchFirst);
        assert_eq!(emu.state().clock, app_core::WallClock::UNSET);

        // A clock the reader already set survives a switch away and back.
        emu.set_wall_clock(app_core::WallClock::at(600));
        emu.switch_board(UiInputModel::BezelKeys);
        emu.switch_board(UiInputModel::TouchFirst);
        assert_eq!(emu.state().clock.minute_of_day(), Some(600));

        // A scenario's own switch leaves the board without a clock.
        let mut headless = Emulator::boot_with_options(None, UiInputModel::BezelKeys, false);
        headless.set_input_model(UiInputModel::TouchFirst);
        assert!(!headless.state().clock.available());
    }

    #[test]
    fn touch_type_sheet_four_orientations_controls_cached_vs_uncached_and_recovery() {
        use app_core::{
            touch::{SwipePolicy, TouchModal},
            DisplayOrientation, ReadingOverlay, SettingKey, SettingValue,
        };
        use display::font::{Alignment, FontFamily, FontSize, FontWeight, LineSpacing};

        let orientations = [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
        ];

        for orientation in orientations {
            let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
            let mut clock = 10u32;
            emu.library_event(LibraryEvent::Scanned {
                count: 1,
                catalog_epoch: 1,
            });
            if orientation == DisplayOrientation::PortraitButtonsRight {
                // Not a selectable Settings option; inject this orientation
                // as a fixture to cover the renderer in all four holds.
                emu.state.orientation = orientation;
                emu.render(app_core::RenderKind::Page);
            } else {
                let settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
                tap_center(&mut emu, settings, &mut clock);
                emu.apply_input_event(InputEvent::Touch {
                    action: UiAction::SetSetting {
                        key: SettingKey::Orientation,
                        value: SettingValue::Orientation(orientation),
                    },
                    frame_epoch: emu.frame_epoch,
                });
                let back = find_target_rect(&emu, UiAction::Back);
                tap_center(&mut emu, back, &mut clock);
            }
            assert_eq!(emu.state().orientation, orientation);
            let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
            tap_center(&mut emu, lib, &mut clock);
            let row0 = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
            );
            tap_center(&mut emu, row0, &mut clock);
            let open_tag = emu.sd_open_pending.expect("pending sd open").1;
            let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
            ch_pages[0] = 0;
            ch_pages[1] = 6;
            ch_pages[2] = 12;
            emu.library_event(LibraryEvent::Loaded {
                book_id: emu.state().book_id,
                pages: 18,
                complete: true,
                chapters: 3,
                current_chapter: 1,
                chapter_pages: ch_pages,
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(9),
                text_replaced: true,
                request_tag: open_tag,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });
            assert_eq!(emu.state().view, AppView::Reading);
            assert_eq!(emu.state().orientation, orientation);

            // Center tap -> TouchHub -> Aa -> TouchTypeSheet.
            let hub_btn =
                find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            tap_center(&mut emu, hub_btn, &mut clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            let aa_rect = find_target_rect(
                &emu,
                UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
            );
            tap_center(&mut emu, aa_rect, &mut clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchTypeSheet);
            assert_touch_hit_map_invariants(&emu, &format!("TypeSheet {orientation:?}"));
            assert_eq!(emu.displayed_hit_map().modal, TouchModal::TypeSheet);
            assert_eq!(
                emu.displayed_hit_map().swipe,
                SwipePolicy::DISMISS_READING_OVERLAY
            );
            assert_eq!(
                emu.displayed_hit_map().outside_tap,
                Some(UiAction::DismissReadingOverlay)
            );

            // 0-refresh no-ops: active options and unavailable Custom option have no tap target.
            assert!(emu.displayed_hit_map().targets().iter().all(|t| {
                t.tap
                    != Some(UiAction::SetSetting {
                        key: SettingKey::FontFamily,
                        value: SettingValue::FontFamily(FontFamily::Literata),
                    })
                    && t.tap
                        != Some(UiAction::SetSetting {
                            key: SettingKey::FontFamily,
                            value: SettingValue::FontFamily(FontFamily::Custom),
                        })
                    && t.tap
                        != Some(UiAction::SetSetting {
                            key: SettingKey::FontSize,
                            value: SettingValue::FontSize(FontSize::Medium),
                        })
            }));
            // Tapping non-actionable sheet area (the title left of the Settings link, an active
            // segment) produces 0 refreshes.
            let close_b = find_target_rect(&emu, UiAction::DismissReadingOverlay);
            let link_b = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
            assert!(
                link_b.x + link_b.w <= close_b.x,
                "the link sits left of Close"
            );
            // Medium is the active size, between the Small and Large targets.
            let small_b = find_setting_rect(
                &emu,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Small),
            );
            let large_b = find_setting_rect(
                &emu,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Large),
            );
            let fw = emu.framebuffer().frame_width() as u16;
            let r_noop = emu.refresh_count();
            for (sx, sy) in [
                (link_b.x.saturating_sub(40), link_b.y + link_b.h / 2),
                (
                    (small_b.x + large_b.x + large_b.w) / 2,
                    small_b.y + small_b.h / 2,
                ),
            ] {
                emu.touch_down(sx, sy, clock, None);
                clock += 40;
                emu.touch_up(Some((sx, sy)), clock);
                clock += 60;
            }
            assert_eq!(emu.refresh_count(), r_noop);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchTypeSheet);

            // Tapping the exposed reading page above the sheet dismisses it without turning a page.
            let page_before_outside = emu.state().page;
            emu.touch_down(fw / 2, 40, clock, None);
            clock += 40;
            emu.touch_up(Some((fw / 2, 40)), clock);
            clock += 60;
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().page, page_before_outside);

            // Reopen TouchHub -> Aa -> TouchTypeSheet.
            let hub_btn =
                find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            tap_center(&mut emu, hub_btn, &mut clock);
            let aa_rect = find_target_rect(
                &emu,
                UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
            );
            tap_center(&mut emu, aa_rect, &mut clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchTypeSheet);

            // Picking uncached FontSize::Large costs a sample. Closing the sheet costs the
            // note over the departed page and the page in its new type.
            let r_large = emu.refresh_count();
            let large_rect = find_setting_rect(
                &emu,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Large),
            );
            tap_center(&mut emu, large_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(emu.refresh_count(), r_large + 3);
            assert_eq!(emu.state().font_size, FontSize::Large);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert!(!emu.state().touch_relayout_pending);

            // Passing over sizes costs one sample each, and coming back to the size the
            // sheet opened with lays nothing out.
            open_type_sheet(&mut emu, &mut clock);
            let r_pass = emu.refresh_count();
            let layouts = emu.layout_pages.len();
            for size in [FontSize::Small, FontSize::Medium, FontSize::Large] {
                let rect =
                    find_setting_rect(&emu, SettingKey::FontSize, SettingValue::FontSize(size));
                tap_center(&mut emu, rect, &mut clock);
                assert_eq!(emu.state().font_size, FontSize::Large);
            }
            assert_eq!(emu.refresh_count(), r_pass + 3);
            let close_rect = find_target_rect(&emu, UiAction::DismissReadingOverlay);
            tap_center(&mut emu, close_rect, &mut clock);
            assert_eq!(emu.refresh_count(), r_pass + 4);
            assert_eq!(emu.layout_pages.len(), layouts);

            // Direct non-adjacent jump Large -> Small skips intermediate Medium relayout.
            open_type_sheet(&mut emu, &mut clock);
            let small_rect = find_setting_rect(
                &emu,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Small),
            );
            tap_center(&mut emu, small_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(emu.state().font_size, FontSize::Small);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);

            // Flipping back to cached Medium takes the sample and 1 more refresh, and
            // restores exact cached pagination & page.
            open_type_sheet(&mut emu, &mut clock);
            let r_med = emu.refresh_count();
            let med_rect = find_setting_rect(
                &emu,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Medium),
            );
            tap_center(&mut emu, med_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(emu.refresh_count(), r_med + 2);
            assert_eq!(emu.state().font_size, FontSize::Medium);
            assert_eq!(emu.state().sd_total_pages, 18);
            assert_eq!(emu.state().page, 9);
            assert_eq!(emu.state().sd_chapter_pages[1], 6);
            assert_eq!(emu.state().sd_chapter_pages[2], 12);

            // Exercise the remaining 4 controls: Custom Font, FontWeight, LineSpacing, Alignment.
            emu.set_custom_font_available(true);
            for fam in [FontFamily::Merriweather, FontFamily::Custom] {
                open_type_sheet(&mut emu, &mut clock);
                let fam_rect =
                    find_setting_rect(&emu, SettingKey::FontFamily, SettingValue::FontFamily(fam));
                tap_center(&mut emu, fam_rect, &mut clock);
                close_type_sheet(&mut emu, &mut clock);
                assert_eq!(emu.state().font_family, fam);
            }

            open_type_sheet(&mut emu, &mut clock);
            let heavy_rect = find_setting_rect(
                &emu,
                SettingKey::FontWeight,
                SettingValue::FontWeight(FontWeight::Heavy),
            );
            tap_center(&mut emu, heavy_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(emu.state().font_weight, FontWeight::Heavy);

            open_type_sheet(&mut emu, &mut clock);
            let relaxed_rect = find_setting_rect(
                &emu,
                SettingKey::LineSpacing,
                SettingValue::LineSpacing(LineSpacing::Relaxed),
            );
            tap_center(&mut emu, relaxed_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(emu.state().line_spacing, LineSpacing::Relaxed);

            open_type_sheet(&mut emu, &mut clock);
            let left_rect = find_setting_rect(
                &emu,
                SettingKey::Alignment,
                SettingValue::Alignment(Alignment::Left),
            );
            tap_center(&mut emu, left_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(emu.state().alignment, Alignment::Left);

            open_type_sheet(&mut emu, &mut clock);

            // SETTINGS -> opens Settings with Reading return origin, Back returns to bare Reading (no sheet).
            let settings_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
            tap_center(&mut emu, settings_btn, &mut clock);
            assert_eq!(emu.state().view, AppView::Settings);
            assert_eq!(
                emu.state().touch_viewport_start,
                if app_core::is_portrait(orientation) {
                    0
                } else {
                    5
                }
            );
            let back_btn = find_target_rect(&emu, UiAction::Back);
            tap_center(&mut emu, back_btn, &mut clock);
            let return_tag = emu.sd_open_pending.expect("pending return open").1;
            emu.library_event(LibraryEvent::Loaded {
                book_id: emu.state().book_id,
                pages: 18,
                complete: true,
                chapters: 3,
                current_chapter: 1,
                chapter_pages: ch_pages,
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(9),
                text_replaced: true,
                request_tag: return_tag,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });
            assert_eq!(emu.state().view, AppView::Reading);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        }
    }

    #[test]
    fn touch_type_sheet_settings_opens_at_refresh_page_and_returns_to_book() {
        use app_core::{
            settings_item_count_for_model, touch::UiAction, touch_settings_visible_rows,
            viewport_page_info, DisplayOrientation, ReadingOverlay, ReturnOrigin, SettingKey,
            SettingValue,
        };

        // The two light rows step by `StepFrontlight`, not by a value.
        let has_key = |emu: &Emulator, target: SettingKey| {
            emu.displayed_hit_map()
                .targets()
                .iter()
                .any(|t| match t.tap {
                    Some(UiAction::SetSetting { key, .. }) => key == target,
                    Some(UiAction::StepFrontlight { warmth, .. }) => {
                        target
                            == if warmth {
                                SettingKey::FrontlightWarmth
                            } else {
                                SettingKey::FrontlightBrightness
                            }
                    }
                    _ => false,
                })
        };

        for orientation in [
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
            DisplayOrientation::PortraitButtonsLeft,
        ] {
            for frontlight_available in [false, true] {
                let mut emu = Emulator::boot_with_options(
                    None,
                    UiInputModel::TouchFirst,
                    frontlight_available,
                );
                let mut clock = 10u32;
                emu.library_event(LibraryEvent::Scanned {
                    count: 1,
                    catalog_epoch: 1,
                });
                if !app_core::is_portrait(orientation) {
                    let settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
                    tap_center(&mut emu, settings, &mut clock);
                    emu.apply_input_event(InputEvent::Touch {
                        action: UiAction::SetSetting {
                            key: SettingKey::Orientation,
                            value: SettingValue::Orientation(orientation),
                        },
                        frame_epoch: emu.frame_epoch,
                    });
                    let back = find_target_rect(&emu, UiAction::Back);
                    tap_center(&mut emu, back, &mut clock);
                }
                assert_eq!(emu.state().view, AppView::Home);
                assert_eq!(emu.state().orientation, orientation);

                // Home -> Settings still opens at page 1.
                let portrait = app_core::is_portrait(orientation);
                let total = usize::from(settings_item_count_for_model(frontlight_available, true));
                let visible_rows = touch_settings_visible_rows(portrait, total);
                let home_settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
                tap_center(&mut emu, home_settings, &mut clock);
                assert_eq!(emu.state().view, AppView::Settings);
                assert_eq!(emu.state().settings_return_origin, ReturnOrigin::Home);
                assert_eq!(emu.state().touch_viewport_start, 0);
                assert_eq!(
                    viewport_page_info(
                        usize::from(emu.state().touch_viewport_start),
                        total,
                        visible_rows,
                    ),
                    if portrait { (1, 1) } else { (1, 2) }
                );
                assert!(has_key(&emu, SettingKey::FontSize));
                let back_home = find_target_rect(&emu, UiAction::Back);
                tap_center(&mut emu, back_home, &mut clock);
                assert_eq!(emu.state().view, AppView::Home);

                // Open an SD book at chapter 1, page 9, then open TouchHub -> Aa -> Settings.
                let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
                tap_center(&mut emu, lib, &mut clock);
                let row0 = find_target_rect(
                    &emu,
                    UiAction::ListRow {
                        view: AppView::Library,
                        row: 0,
                        toggle_expand: false,
                    },
                );
                tap_center(&mut emu, row0, &mut clock);
                let open_tag = emu.sd_open_pending.expect("pending sd open").1;
                let book_id = emu.state().book_id;
                let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
                ch_pages[0] = 0;
                ch_pages[1] = 6;
                ch_pages[2] = 12;
                emu.library_event(LibraryEvent::Loaded {
                    book_id,
                    pages: 18,
                    complete: true,
                    chapters: 3,
                    current_chapter: 1,
                    chapter_pages: ch_pages,
                    chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                    position: Some(9),
                    text_replaced: true,
                    request_tag: open_tag,
                    place_pending: false,
                    jump_landing: app_core::JumpLanding::Chosen,
                    layout_stamp: None,
                });
                assert_eq!(emu.state().view, AppView::Reading);
                assert_eq!(emu.state().chapter, 1);
                assert_eq!(emu.state().page, 9);

                let hub_btn =
                    find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
                tap_center(&mut emu, hub_btn, &mut clock);
                let aa_rect = find_target_rect(
                    &emu,
                    UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
                );
                tap_center(&mut emu, aa_rect, &mut clock);
                let settings_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
                tap_center(&mut emu, settings_btn, &mut clock);

                assert_eq!(emu.state().view, AppView::Settings);
                assert_eq!(emu.state().settings_return_origin, ReturnOrigin::Reading);
                assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
                assert_touch_hit_map_invariants(&emu, &format!("Type->Settings {orientation:?}"));

                let expected_start = if portrait { 0 } else { 5 };
                assert_eq!(emu.state().touch_viewport_start, expected_start);
                assert_eq!(
                    viewport_page_info(
                        usize::from(emu.state().touch_viewport_start),
                        total,
                        visible_rows,
                    ),
                    if portrait { (1, 1) } else { (2, 2) }
                );
                assert!(has_key(&emu, SettingKey::RefreshPolicy));
                assert!(has_key(&emu, SettingKey::Orientation));
                assert!(has_key(&emu, SettingKey::ImageMode));
                assert_eq!(
                    has_key(&emu, SettingKey::FrontlightBrightness),
                    frontlight_available
                );
                assert_eq!(
                    has_key(&emu, SettingKey::FrontlightWarmth),
                    frontlight_available
                );

                if !portrait {
                    assert!(!has_key(&emu, SettingKey::FontSize));
                    assert!(!has_key(&emu, SettingKey::LineSpacing));
                    assert!(has_action(&emu, UiAction::ListPagePrev));
                    assert!(!has_action(&emu, UiAction::ListPageNext));

                    // Prev reaches page 1; Next returns to page 2.
                    let prev_btn = find_target_rect(&emu, UiAction::ListPagePrev);
                    tap_center(&mut emu, prev_btn, &mut clock);
                    assert_eq!(emu.state().touch_viewport_start, 0);
                    assert_eq!(
                        viewport_page_info(
                            usize::from(emu.state().touch_viewport_start),
                            total,
                            visible_rows,
                        ),
                        (1, 2)
                    );
                    assert!(has_key(&emu, SettingKey::FontSize));
                    assert!(has_key(&emu, SettingKey::LineSpacing));
                    assert!(has_key(&emu, SettingKey::Alignment));
                    assert!(!has_action(&emu, UiAction::ListPagePrev));
                    assert!(has_action(&emu, UiAction::ListPageNext));

                    let next_btn = find_target_rect(&emu, UiAction::ListPageNext);
                    tap_center(&mut emu, next_btn, &mut clock);
                    assert_eq!(emu.state().touch_viewport_start, 5);
                } else {
                    assert!(!has_action(&emu, UiAction::ListPagePrev));
                    assert!(!has_action(&emu, UiAction::ListPageNext));
                    assert!(has_key(&emu, SettingKey::FontSize));
                    assert!(has_key(&emu, SettingKey::LineSpacing));
                }

                // TO BOOK returns directly to Reading at the same position without reopening Type.
                let to_book = find_target_rect(&emu, UiAction::Back);
                tap_center(&mut emu, to_book, &mut clock);
                assert_eq!(emu.state().view, AppView::Reading);
                assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
                assert_eq!(emu.state().book_id, book_id);
                assert_eq!(emu.state().chapter, 1);
                assert_eq!(emu.state().page, 9);
                let (pending_book, return_tag) = emu.sd_open_pending.expect("pending return open");
                assert_eq!(pending_book, book_id);
                emu.library_event(LibraryEvent::Loaded {
                    book_id,
                    pages: 18,
                    complete: true,
                    chapters: 3,
                    current_chapter: 1,
                    chapter_pages: ch_pages,
                    chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                    position: Some(9),
                    text_replaced: true,
                    request_tag: return_tag,
                    place_pending: false,
                    jump_landing: app_core::JumpLanding::Chosen,
                    layout_stamp: None,
                });
                assert_eq!(emu.state().view, AppView::Reading);
                assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
                assert_eq!(emu.state().book_id, book_id);
                assert_eq!(emu.state().chapter, 1);
                assert_eq!(emu.state().page, 9);
            }
        }
    }

    #[test]
    fn touch_settings_orientation_direct_picker_keeps_row_visible_and_cancels_pre_rotation_touch() {
        use app_core::{touch::UiAction, DisplayOrientation, SettingKey, SettingValue};

        let orientation_targets = |emu: &Emulator| -> Vec<(DisplayOrientation, display::Rect)> {
            emu.displayed_hit_map()
                .targets()
                .iter()
                .filter_map(|t| match t.tap {
                    Some(UiAction::SetSetting {
                        key: SettingKey::Orientation,
                        value: SettingValue::Orientation(val),
                    }) => Some((val, t.bounds)),
                    _ => None,
                })
                .collect()
        };

        for frontlight_available in [false, true] {
            let mut emu =
                Emulator::boot_with_options(None, UiInputModel::TouchFirst, frontlight_available);
            let mut clock = 10u32;
            let settings_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
            tap_center(&mut emu, settings_btn, &mut clock);
            assert_eq!(emu.state().view, AppView::Settings);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::PortraitButtonsLeft
            );
            assert_eq!(emu.state().touch_viewport_start, 0);
            assert_touch_hit_map_invariants(&emu, "Orientation portrait");

            let initial = orientation_targets(&emu);
            assert_eq!(initial.len(), 2);
            assert!(initial
                .iter()
                .all(|(v, _)| *v != DisplayOrientation::PortraitButtonsLeft
                    && *v != DisplayOrientation::PortraitButtonsRight));

            // Tapping the active Portrait slot is a 0-refresh no-op.
            let (_, btm_rect) = initial
                .iter()
                .find(|(v, _)| *v == DisplayOrientation::LandscapeButtonsBottom)
                .copied()
                .unwrap();
            let active_portrait_x = btm_rect.x.saturating_sub(btm_rect.w / 2);
            let active_y = btm_rect.y + btm_rect.h / 2;
            let r_before_noop = emu.refresh_count();
            emu.touch_down(active_portrait_x, active_y, clock, None);
            clock += 40;
            emu.touch_up(Some((active_portrait_x, active_y)), clock);
            clock += 60;
            assert_eq!(emu.refresh_count(), r_before_noop);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::PortraitButtonsLeft
            );

            // 1-tap PortraitButtonsLeft -> LandscapeButtonsTop lands on page 2 (Orientation visible).
            let top_rect = find_setting_rect(
                &emu,
                SettingKey::Orientation,
                SettingValue::Orientation(DisplayOrientation::LandscapeButtonsTop),
            );
            tap_center(&mut emu, top_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::LandscapeButtonsTop
            );
            assert_eq!(emu.state().touch_viewport_start, 5);
            assert_touch_hit_map_invariants(&emu, "Orientation landscape-top");
            let top_targets = orientation_targets(&emu);
            assert_eq!(top_targets.len(), 2);
            assert!(top_targets
                .iter()
                .any(|(v, _)| *v == DisplayOrientation::PortraitButtonsLeft));
            assert!(top_targets
                .iter()
                .any(|(v, _)| *v == DisplayOrientation::LandscapeButtonsBottom));
            let (_, lb_rect) = top_targets
                .iter()
                .find(|(v, _)| *v == DisplayOrientation::LandscapeButtonsBottom)
                .copied()
                .unwrap();
            let active_top_x = lb_rect.x + lb_rect.w + 8 + lb_rect.w / 2;
            let r_top_noop = emu.refresh_count();
            emu.touch_down(active_top_x, lb_rect.y + lb_rect.h / 2, clock, None);
            clock += 40;
            emu.touch_up(Some((active_top_x, lb_rect.y + lb_rect.h / 2)), clock);
            clock += 60;
            assert_eq!(emu.refresh_count(), r_top_noop);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::LandscapeButtonsTop
            );

            // 1-tap LandscapeButtonsTop -> LandscapeButtonsBottom stays on page 2.
            let btm_rect = find_setting_rect(
                &emu,
                SettingKey::Orientation,
                SettingValue::Orientation(DisplayOrientation::LandscapeButtonsBottom),
            );
            tap_center(&mut emu, btm_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::LandscapeButtonsBottom
            );
            assert_eq!(emu.state().touch_viewport_start, 5);
            assert_touch_hit_map_invariants(&emu, "Orientation landscape-bottom");
            let btm_targets = orientation_targets(&emu);
            assert_eq!(btm_targets.len(), 2);
            assert!(btm_targets
                .iter()
                .any(|(v, _)| *v == DisplayOrientation::PortraitButtonsLeft));
            assert!(btm_targets
                .iter()
                .any(|(v, _)| *v == DisplayOrientation::LandscapeButtonsTop));

            // 1-tap LandscapeButtonsBottom -> PortraitButtonsLeft returns to page 1 (Orientation visible).
            let port_rect = find_setting_rect(
                &emu,
                SettingKey::Orientation,
                SettingValue::Orientation(DisplayOrientation::PortraitButtonsLeft),
            );
            tap_center(&mut emu, port_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::PortraitButtonsLeft
            );
            assert_eq!(emu.state().touch_viewport_start, 0);
            assert_touch_hit_map_invariants(&emu, "Orientation back-to-portrait");
            assert_eq!(orientation_targets(&emu).len(), 2);

            // Restored 4th hold (PortraitButtonsRight) keeps Portrait active with no 4th choice,
            // and rotates directly to LandscapeButtonsTop on page 2.
            emu.state.orientation = DisplayOrientation::PortraitButtonsRight;
            emu.render(app_core::RenderKind::Page);
            assert_touch_hit_map_invariants(&emu, "Orientation fourth-hold");
            let fourth_targets = orientation_targets(&emu);
            assert_eq!(fourth_targets.len(), 2);
            assert!(fourth_targets
                .iter()
                .all(|(v, _)| *v != DisplayOrientation::PortraitButtonsLeft
                    && *v != DisplayOrientation::PortraitButtonsRight));
            let (_, fourth_btm) = fourth_targets
                .iter()
                .find(|(v, _)| *v == DisplayOrientation::LandscapeButtonsBottom)
                .copied()
                .unwrap();
            let fourth_active_x = fourth_btm.x.saturating_sub(fourth_btm.w / 2);
            let r_fourth_noop = emu.refresh_count();
            emu.touch_down(
                fourth_active_x,
                fourth_btm.y + fourth_btm.h / 2,
                clock,
                None,
            );
            clock += 40;
            emu.touch_up(
                Some((fourth_active_x, fourth_btm.y + fourth_btm.h / 2)),
                clock,
            );
            clock += 60;
            assert_eq!(emu.refresh_count(), r_fourth_noop);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::PortraitButtonsRight
            );
            let fourth_top = find_setting_rect(
                &emu,
                SettingKey::Orientation,
                SettingValue::Orientation(DisplayOrientation::LandscapeButtonsTop),
            );
            tap_center(&mut emu, fourth_top, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::LandscapeButtonsTop
            );
            assert_eq!(emu.state().touch_viewport_start, 5);

            // A touch started before rotation cannot select another orientation after rotation.
            emu.state.orientation = DisplayOrientation::PortraitButtonsLeft;
            emu.render(app_core::RenderKind::Page);
            let pre_rot_top = find_setting_rect(
                &emu,
                SettingKey::Orientation,
                SettingValue::Orientation(DisplayOrientation::LandscapeButtonsTop),
            );
            emu.touch_down(
                pre_rot_top.x + pre_rot_top.w / 2,
                pre_rot_top.y + pre_rot_top.h / 2,
                clock,
                None,
            );
            clock += 20;
            assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);

            // Frame rotates while contact is held -> contact becomes Stale and lift does not fire.
            emu.state.orientation = DisplayOrientation::LandscapeButtonsTop;
            emu.state.touch_viewport_start = 5;
            emu.render(app_core::RenderKind::Page);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Stale);
            let post_rot_btm = find_setting_rect(
                &emu,
                SettingKey::Orientation,
                SettingValue::Orientation(DisplayOrientation::LandscapeButtonsBottom),
            );
            assert_eq!(
                emu.touch_up(
                    Some((
                        post_rot_btm.x + post_rot_btm.w / 2,
                        post_rot_btm.y + post_rot_btm.h / 2,
                    )),
                    clock + 30,
                ),
                None
            );
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::LandscapeButtonsTop
            );
            assert_eq!(emu.touch_phase(), RecognizerPhase::Idle);

            // Subsequent clean tap selects LandscapeButtonsBottom normally.
            clock += 60;
            tap_center(&mut emu, post_rot_btm, &mut clock);
            assert_eq!(
                emu.state().orientation,
                DisplayOrientation::LandscapeButtonsBottom
            );
        }
    }

    #[test]
    fn touch_type_sheet_reopen_canonical_place_and_cache_clear() {
        use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.expect("pending sd open").1;
        let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_pages[1] = 6;
        ch_pages[2] = 12;
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 18,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(9),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);
        let large_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu, large_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert_eq!(emu.state().font_size, FontSize::Large);
        let large_page = emu.state().page;
        let large_total = emu.state().sd_total_pages;

        // Home -> Continue landing at the same relaid-out page keeps canonical 9/18.
        emu.home_tap();
        let cont = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, cont, &mut clock);
        let reopen_tag = emu.sd_open_pending.expect("pending continue open").1;
        let book_id = emu.state().book_id;
        let complete_chapters = emu.state().sd_chapter_pages;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: large_page + 1,
            complete: false,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: complete_chapters,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(large_page),
            text_replaced: true,
            request_tag: reopen_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.state().page, large_page);
        assert_eq!(emu.state().sd_total_pages, 0);
        assert!(matches!(
            emu.canonical_place.get(&book_id),
            Some(EmulatedPlace::Ratio(9, 18))
        ));
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: large_total,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: complete_chapters,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.state().sd_total_pages, large_total);
        assert!(matches!(
            emu.canonical_place.get(&book_id),
            Some(EmulatedPlace::Ratio(9, 18))
        ));

        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);
        let med_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        emu.set_hold_storage(true);
        let r_cached = emu.refresh_count();
        tap_center(&mut emu, med_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        // The sample alone. A layout already on the card draws no note.
        assert_eq!(emu.refresh_count(), r_cached + 1);
        assert_eq!(emu.displayed_hit_map().len(), 0);
        emu.complete_emulated_type_relayout();
        assert_eq!(emu.refresh_count(), r_cached + 2);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        assert_eq!(emu.state().sd_total_pages, 18);
        assert_eq!(emu.state().page, 9);

        // A genuinely different reopened page must replace the ratio.
        emu.home_tap();
        let cont = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, cont, &mut clock);
        let tag = emu.sd_open_pending.expect("pending continue open").1;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 12,
            complete: false,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(7),
            text_replaced: true,
            request_tag: tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert!(matches!(
            emu.canonical_place.get(&book_id),
            Some(EmulatedPlace::Partial { page: 7, .. })
        ));
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 18,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert!(matches!(
            emu.canonical_place.get(&book_id),
            Some(EmulatedPlace::Ratio(7, 18))
        ));

        // A settings edit changes the desired layout, not the layout that
        // counted the old page. Reopening at the same numeric page under
        // a different layout must not preserve an unrelated ratio.
        for (size, complete, total, chapters) in [
            (FontSize::Large, false, large_total, complete_chapters),
            (FontSize::Medium, true, 18, ch_pages),
        ] {
            let old_stamp = emu.state().page_layout;
            emu.home_tap();
            let settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
            tap_center(&mut emu, settings, &mut clock);
            emu.apply_input_event(InputEvent::Touch {
                action: UiAction::SetSetting {
                    key: SettingKey::FontSize,
                    value: SettingValue::FontSize(size),
                },
                frame_epoch: emu.frame_epoch,
            });
            assert_eq!(emu.state().font_size, size);
            assert_eq!(emu.state().page_layout, old_stamp);
            assert_ne!(old_stamp, Some(emu.state().layout_stamp()));
            let back = find_target_rect(&emu, UiAction::Back);
            tap_center(&mut emu, back, &mut clock);
            let cont = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
            tap_center(&mut emu, cont, &mut clock);
            let tag = emu.sd_open_pending.expect("pending settings reopen").1;
            assert_eq!(emu.state().page, 7);
            emu.library_event(LibraryEvent::Loaded {
                book_id,
                pages: if complete { total } else { 12 },
                complete,
                chapters: 3,
                current_chapter: 1,
                chapter_pages: chapters,
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(7),
                text_replaced: true,
                request_tag: tag,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });
            if !complete {
                assert!(matches!(
                    emu.canonical_place.get(&book_id),
                    Some(EmulatedPlace::Partial { page: 7, .. })
                ));
                emu.library_event(LibraryEvent::Loaded {
                    book_id,
                    pages: total,
                    complete: true,
                    chapters: 3,
                    current_chapter: 1,
                    chapter_pages: chapters,
                    chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                    position: None,
                    text_replaced: false,
                    request_tag: 0,
                    place_pending: false,
                    jump_landing: app_core::JumpLanding::Chosen,
                    layout_stamp: None,
                });
            }
            assert!(matches!(
                emu.canonical_place.get(&book_id),
                Some(EmulatedPlace::Ratio(7, den)) if *den == total
            ));
        }

        // Reopen Large at a changed page with only a partial frontier,
        // but a complete Large layout still in the cache.
        emu.home_tap();
        let settings = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
        tap_center(&mut emu, settings, &mut clock);
        emu.apply_input_event(InputEvent::Touch {
            action: UiAction::SetSetting {
                key: SettingKey::FontSize,
                value: SettingValue::FontSize(FontSize::Large),
            },
            frame_epoch: emu.frame_epoch,
        });
        let back = find_target_rect(&emu, UiAction::Back);
        tap_center(&mut emu, back, &mut clock);
        let cont = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, cont, &mut clock);
        let tag = emu.sd_open_pending.expect("pending settings reopen").1;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 12,
            complete: false,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: complete_chapters,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(9),
            text_replaced: true,
            request_tag: tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.state().sd_total_pages, 0);
        assert!(matches!(
            emu.canonical_place.get(&book_id),
            Some(EmulatedPlace::Partial { page: 9, .. })
        ));
        for (size, expected_page, expected_total) in [
            (FontSize::Medium, 9 * 18 / large_total, 18),
            (FontSize::Large, 9, large_total),
        ] {
            open_type_sheet(&mut emu, &mut clock);
            let rect = find_setting_rect(&emu, SettingKey::FontSize, SettingValue::FontSize(size));
            tap_center(&mut emu, rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            let pending = emu.type_relayout_pending.expect("pending cached relayout");
            assert!(pending.cached);
            assert_eq!(
                (pending.page_ratio_num, pending.page_ratio_den),
                (9, large_total)
            );
            emu.complete_emulated_type_relayout();
            assert_eq!(emu.state().page, expected_page);
            assert_eq!(emu.state().sd_total_pages, expected_total);
            assert!(matches!(
                emu.canonical_place.get(&book_id),
                Some(EmulatedPlace::Ratio(9, den)) if *den == large_total
            ));
        }

        // CacheCleared drops cached layout metadata while preserving canonical_place
        // for the same catalog epoch.
        emu.pending_clear_book = Some((77, book_id));
        emu.library_event(LibraryEvent::CacheCleared {
            request_id: 77,
            ok: true,
        });
        assert!(!emu.layout_pages.keys().any(|&(b, _, _)| b == book_id));
        assert!(matches!(
            emu.canonical_place.get(&book_id),
            Some(EmulatedPlace::Ratio(9, den)) if *den == large_total
        ));
    }

    #[test]
    fn touch_type_sheet_partial_growth_layout_attribution() {
        use app_core::{touch::UiAction, SettingKey, SettingValue};
        use display::font::FontSize;

        let mut emu_partial = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu_partial.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu_partial, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_partial, lib, &mut clock);
        let row0 = find_target_rect(
            &emu_partial,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_partial, row0, &mut clock);
        let open_tag = emu_partial.sd_open_pending.expect("pending partial open").1;
        let book_id = emu_partial.state().book_id;
        let partial_ch = [0u16; app_core::MAX_SD_CHAPTERS];
        emu_partial.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 10,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: partial_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(2),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        emu_partial.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 100,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: partial_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(
            emu_partial
                .base_layout_pages
                .get(&book_id)
                .map(|&(p, _, complete, ..)| (p, complete)),
            Some((100, true))
        );
        assert!(matches!(
            emu_partial.canonical_place.get(&book_id),
            Some(EmulatedPlace::Ratio(2, 100))
        ));

        // Growing partial pagination refreshes the same-layout partial base,
        // and untagged complete updates record under the active producing layout.
        let mut emu_partial_grow =
            Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock_g = 10u32;
        emu_partial_grow.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_g = find_target_rect(&emu_partial_grow, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_partial_grow, lib_g, &mut clock_g);
        let row0_g = find_target_rect(
            &emu_partial_grow,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_partial_grow, row0_g, &mut clock_g);
        let open_tag_g = emu_partial_grow.sd_open_pending.expect("pending open").1;
        let book_g = emu_partial_grow.state().book_id;
        emu_partial_grow.library_event(LibraryEvent::Loaded {
            book_id: book_g,
            pages: 10,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: partial_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(2),
            text_replaced: true,
            request_tag: open_tag_g,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        emu_partial_grow.library_event(LibraryEvent::Loaded {
            book_id: book_g,
            pages: 80,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: partial_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(
            emu_partial_grow
                .base_layout_pages
                .get(&book_g)
                .map(|&(p, _, complete, ..)| (p, complete)),
            Some((80, false))
        );
        let medium_g = emu_partial_grow.state().type_settings();
        emu_partial_grow.home_tap();
        let settings_g = find_target_rect(&emu_partial_grow, UiAction::OpenView(AppView::Settings));
        tap_center(&mut emu_partial_grow, settings_g, &mut clock_g);
        let size_large_g = find_setting_rect(
            &emu_partial_grow,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_partial_grow, size_large_g, &mut clock_g);
        close_type_sheet(&mut emu_partial_grow, &mut clock_g);
        let large_g = emu_partial_grow.state().type_settings();
        emu_partial_grow.library_event(LibraryEvent::Loaded {
            book_id: book_g,
            pages: 90,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: partial_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert!(emu_partial_grow
            .layout_pages
            .contains_key(&(book_g, medium_g, true)));
        assert!(!emu_partial_grow
            .layout_pages
            .contains_key(&(book_g, large_g, true)));
        assert!(matches!(
            emu_partial_grow.canonical_place.get(&book_g),
            Some(EmulatedPlace::Ratio(2, 90))
        ));
    }

    #[test]
    fn touch_type_sheet_partial_zero_offset_clamp_and_uncached_return() {
        use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        let partial_ch = [0u16; app_core::MAX_SD_CHAPTERS];

        // Partial book whose next chapter offset is still unknown (0) must not
        // clamp a projected relayout page to 0.
        let mut emu_partial_clamp =
            Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock_c = 10u32;
        emu_partial_clamp.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_c = find_target_rect(&emu_partial_clamp, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_partial_clamp, lib_c, &mut clock_c);
        let row0_c = find_target_rect(
            &emu_partial_clamp,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_partial_clamp, row0_c, &mut clock_c);
        let open_tag_c = emu_partial_clamp.sd_open_pending.expect("pending open").1;
        emu_partial_clamp.library_event(LibraryEvent::Loaded {
            book_id: emu_partial_clamp.state().book_id,
            pages: 40,
            complete: false,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: partial_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(20),
            text_replaced: true,
            request_tag: open_tag_c,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_c = find_target_rect(
            &emu_partial_clamp,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_partial_clamp, hub_c, &mut clock_c);
        let aa_c = find_target_rect(
            &emu_partial_clamp,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_partial_clamp, aa_c, &mut clock_c);
        let large_c = find_setting_rect(
            &emu_partial_clamp,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_partial_clamp, large_c, &mut clock_c);
        close_type_sheet(&mut emu_partial_clamp, &mut clock_c);
        assert!(
            emu_partial_clamp.state().page > 0,
            "unknown next-chapter offset 0 must not clamp partial relayout page to 0"
        );

        let mut emu_partial_uncached =
            Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock2 = 10u32;
        emu_partial_uncached.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib2 = find_target_rect(&emu_partial_uncached, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_partial_uncached, lib2, &mut clock2);
        let row0_2 = find_target_rect(
            &emu_partial_uncached,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_partial_uncached, row0_2, &mut clock2);
        let open_tag2 = emu_partial_uncached
            .sd_open_pending
            .expect("pending partial open")
            .1;
        let partial_ts = emu_partial_uncached.state().type_settings();
        emu_partial_uncached.library_event(LibraryEvent::Loaded {
            book_id: emu_partial_uncached.state().book_id,
            pages: 10,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: partial_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(2),
            text_replaced: true,
            request_tag: open_tag2,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert!(!emu_partial_uncached.layout_pages.contains_key(&(
            emu_partial_uncached.state().book_id,
            partial_ts,
            true
        )));
        let hub_btn2 = find_target_rect(
            &emu_partial_uncached,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_partial_uncached, hub_btn2, &mut clock2);
        let aa_rect2 = find_target_rect(
            &emu_partial_uncached,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_partial_uncached, aa_rect2, &mut clock2);
        let large_rect2 = find_setting_rect(
            &emu_partial_uncached,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_partial_uncached, large_rect2, &mut clock2);
        close_type_sheet(&mut emu_partial_uncached, &mut clock2);
        assert_eq!(emu_partial_uncached.state().sd_total_pages, 0);
        assert!(!emu_partial_uncached.layout_pages.contains_key(&(
            emu_partial_uncached.state().book_id,
            emu_partial_uncached.state().type_settings(),
            true
        )));
        open_type_sheet(&mut emu_partial_uncached, &mut clock2);
        let med_rect2 = find_setting_rect(
            &emu_partial_uncached,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        emu_partial_uncached.set_hold_storage(true);
        let r_before = emu_partial_uncached.refresh_count();
        tap_center(&mut emu_partial_uncached, med_rect2, &mut clock2);
        close_type_sheet(&mut emu_partial_uncached, &mut clock2);
        // Returning to the earlier partial-only Medium layout still renders a pending plate.
        assert!(emu_partial_uncached.state().touch_relayout_pending);
        assert_eq!(emu_partial_uncached.refresh_count(), r_before + 2);
        assert!(
            !emu_partial_uncached
                .type_relayout_pending
                .expect("pending relayout back to partial Medium")
                .cached
        );
    }

    #[test]
    fn touch_type_sheet_pending_plate_frontlight_and_recovery() {
        use app_core::{ReadingOverlay, SettingKey, SettingValue};
        use display::font::{FontSize, LineSpacing};

        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.unwrap().1;
        let ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 16,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(4),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);

        // Hold storage so pending plate stays visible.
        emu.set_hold_storage(true);
        let r_before = emu.refresh_count();
        let large_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu, large_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert_eq!(emu.refresh_count(), r_before + 2);
        assert!(emu.state().touch_relayout_pending);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        let pending_tag = emu.pending_reader_reply().expect("pending relayout tag").1;
        let book_id = emu.state().book_id;
        let frame_epoch = emu.frame_epoch;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 3,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: pending_tag,
            place_pending: true,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.pending_reader_reply(), Some((book_id, pending_tag)));
        assert!(emu.state().touch_relayout_pending);
        assert!(emu.state().touch_place_pending);
        assert!(!emu.canceled_jump_tags.contains(&pending_tag));
        assert_eq!(emu.refresh_count(), r_before + 2);
        assert_eq!(emu.frame_epoch, frame_epoch);
        assert!(matches!(
            emu.canonical_place.get(&book_id),
            Some(EmulatedPlace::Ratio(4, 16))
        ));
        emu.input(Button::PageNext);
        assert_eq!(emu.state().page, 0);
        assert_eq!(emu.refresh_count(), r_before + 2);

        // Frontlight toggle still updates PWM/save without repainting Reading or breaking relayout.
        let pwm_before = emu.frontlight_pwm_count();
        emu.toggle_frontlight();
        assert_eq!(emu.frontlight_pwm_count(), pwm_before + 1);
        assert_eq!(emu.refresh_count(), r_before + 2);

        // HomeTap while the pages are owed is swallowed without navigating Home.
        emu.home_tap();
        assert_eq!(emu.state().view, AppView::Reading);

        // Completion lands in 1 more refresh, on the page with no sheet over it.
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 22,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(5),
            text_replaced: true,
            request_tag: pending_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.refresh_count(), r_before + 3);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        assert!(!emu.state().touch_relayout_pending);
        assert!(!emu.state().touch_place_pending);
        assert_eq!(emu.state().page, 5);
        assert!(emu.canceled_jump_tags.contains(&pending_tag));

        // Next relayout -> BookOpenFailed goes back to the old type.
        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);
        let compact_rect = find_setting_rect(
            &emu,
            SettingKey::LineSpacing,
            SettingValue::LineSpacing(LineSpacing::Compact),
        );
        tap_center(&mut emu, compact_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        let fail_tag = emu.pending_reader_reply().unwrap().1;
        emu.home_tap();
        assert_eq!(emu.state().view, AppView::Reading);
        emu.library_event(LibraryEvent::BookOpenFailed {
            book_id: emu.state().book_id,
            catalog_mismatch: false,
            catalog_epoch: None,
            request_tag: fail_tag,
        });
        assert_eq!(emu.state().line_spacing, LineSpacing::Normal);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        assert!(!emu.state().touch_relayout_pending);

        // BookOpenUnreadable recovers cleanly, rolling back type edits and clearing overlay.
        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);
        let compact_rect = find_setting_rect(
            &emu,
            SettingKey::LineSpacing,
            SettingValue::LineSpacing(LineSpacing::Compact),
        );
        tap_center(&mut emu, compact_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        let unread_tag = emu.pending_reader_reply().unwrap().1;
        emu.library_event(LibraryEvent::BookOpenUnreadable {
            book_id: emu.state().book_id,
            request_tag: unread_tag,
        });
        assert!(emu.state().book_unreadable());
        assert_eq!(emu.state().line_spacing, LineSpacing::Normal);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        assert!(!emu.state().touch_relayout_pending);

        // Power after Close has started a relayout sleeps once it is done.
        emu.home_tap();
        let cont = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, cont, &mut clock);
        let reopen_tag = emu.sd_open_pending.unwrap().1;
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 22,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(5),
            text_replaced: true,
            request_tag: reopen_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);
        let med_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu, med_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert!(emu.state().touch_relayout_pending);
        emu.input(Button::Power);
        assert!(emu.sleeping());
        assert!(emu.type_relayout_pending.is_none());
        emu.input(Button::Power);
        assert!(!emu.sleeping());
        assert!(!emu.state().touch_relayout_pending);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        assert_eq!(emu.state().font_size, FontSize::Medium);

        // Power over a choice still waiting takes it to sleep.
        let cont = find_target_rect(&emu, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu, cont, &mut clock);
        let reopen_tag = emu.sd_open_pending.unwrap().1;
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 22,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(5),
            text_replaced: true,
            request_tag: reopen_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        open_type_sheet(&mut emu, &mut clock);
        let small_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Small),
        );
        tap_center(&mut emu, small_rect, &mut clock);
        assert_eq!(emu.state().font_size, FontSize::Medium);
        emu.input(Button::Power);
        assert!(emu.sleeping());
        assert_eq!(emu.state().font_size, FontSize::Small);
        assert_eq!(emu.state().type_draft, None);
    }

    #[test]
    fn touch_type_sheet_relayout_handles_more_than_128_chapters_without_panic() {
        use app_core::{ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.expect("pending sd open").1;
        let ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 300,
            complete: true,
            chapters: 140,
            current_chapter: 135,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(250),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.state().view, AppView::Reading);
        assert_eq!(emu.state().chapter, 135);

        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);
        let large_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu, large_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);

        assert_eq!(emu.state().view, AppView::Reading);
        assert_eq!(emu.state().font_size, FontSize::Large);
        assert_eq!(emu.state().chapter, 135);
        assert!(emu.state().page < emu.state().sd_total_pages);
        assert!(!emu.state().touch_relayout_pending);
    }

    #[test]
    fn touch_type_sheet_scan_keeps_or_ends_a_pending_relayout() {
        use app_core::{ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.expect("pending sd open").1;
        let ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 16,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(4),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });

        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, &mut clock);
        let aa_rect = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa_rect, &mut clock);

        emu.set_hold_storage(true);
        let large_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu, large_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert!(emu.state().touch_relayout_pending);

        // A same-epoch Scanned keeps the valid relayout active.
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        assert!(emu.type_relayout_pending.is_some());
        emu.complete_emulated_type_relayout();
        assert_eq!(emu.state().view, AppView::Reading);
        assert_eq!(emu.state().font_size, FontSize::Large);
        assert!(!emu.state().touch_relayout_pending);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
        assert!(emu.sd_open_pending.is_none());
        assert_eq!(emu.sd_reader_status, EmulatedReaderStatus::Ready);

        // Different-epoch Scanned invalidates the active relayout and rolls back.
        open_type_sheet(&mut emu, &mut clock);
        let med_rect = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu, med_rect, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        emu.library_event(LibraryEvent::Scanned {
            count: 2,
            catalog_epoch: 2,
        });
        assert!(emu.type_relayout_pending.is_none());
        assert!(!emu.state().touch_relayout_pending);
        assert_eq!(emu.state().font_size, FontSize::Large);

        // Returning to cached Medium from a partial Large open with unknown total
        // does not treat the partial frontier (20 vs 40) as the whole-book total.
        let project_partial_large = |indexed_pages: u32| -> u32 {
            let mut emu_p = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
            let mut clk = 10u32;
            emu_p.library_event(LibraryEvent::Scanned {
                count: 1,
                catalog_epoch: 1,
            });
            let lib_p = find_target_rect(&emu_p, UiAction::OpenView(AppView::Library));
            tap_center(&mut emu_p, lib_p, &mut clk);
            let row0_p = find_target_rect(
                &emu_p,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
            );
            tap_center(&mut emu_p, row0_p, &mut clk);
            let tag_p = emu_p.sd_open_pending.expect("pending open").1;
            let ch_p = [0u16; app_core::MAX_SD_CHAPTERS];
            emu_p.library_event(LibraryEvent::Loaded {
                book_id: emu_p.state().book_id,
                pages: 100,
                complete: true,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: ch_p,
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(0),
                text_replaced: true,
                request_tag: tag_p,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });
            emu_p.home_tap();
            let settings_p = find_target_rect(&emu_p, UiAction::OpenView(AppView::Settings));
            tap_center(&mut emu_p, settings_p, &mut clk);
            emu_p.apply_input_event(InputEvent::Touch {
                action: UiAction::SetSetting {
                    key: SettingKey::FontSize,
                    value: SettingValue::FontSize(FontSize::Large),
                },
                frame_epoch: emu_p.frame_epoch,
            });
            let back_p = find_target_rect(&emu_p, UiAction::Back);
            tap_center(&mut emu_p, back_p, &mut clk);
            let cont_p = find_target_rect(&emu_p, UiAction::OpenView(AppView::Reading));
            tap_center(&mut emu_p, cont_p, &mut clk);
            let tag_re = emu_p.sd_open_pending.expect("pending large reopen").1;
            emu_p.library_event(LibraryEvent::Loaded {
                book_id: emu_p.state().book_id,
                pages: indexed_pages,
                complete: false,
                chapters: 1,
                current_chapter: 0,
                chapter_pages: ch_p,
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(11),
                text_replaced: true,
                request_tag: tag_re,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });
            let hub_p = find_target_rect(
                &emu_p,
                UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
            );
            tap_center(&mut emu_p, hub_p, &mut clk);
            let aa_p = find_target_rect(
                &emu_p,
                UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
            );
            tap_center(&mut emu_p, aa_p, &mut clk);
            let med_p = find_setting_rect(
                &emu_p,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Medium),
            );
            tap_center(&mut emu_p, med_p, &mut clk);
            close_type_sheet(&mut emu_p, &mut clk);
            emu_p.state().page
        };
        assert_eq!(project_partial_large(20), project_partial_large(40));

        // Epoch-changing Scanned cancels a held edit without discarding canonical 9/18
        // when restoring across the same epoch; here test a same-epoch scan still holds 9/18
        // and lets completion finish cleanly.
        let mut emu_scan = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock_s = 10u32;
        emu_scan.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_s = find_target_rect(&emu_scan, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_scan, lib_s, &mut clock_s);
        let row0_s = find_target_rect(
            &emu_scan,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_scan, row0_s, &mut clock_s);
        let tag_s = emu_scan.sd_open_pending.expect("pending open").1;
        let mut ch_s = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_s[1] = 6;
        ch_s[2] = 12;
        emu_scan.library_event(LibraryEvent::Loaded {
            book_id: emu_scan.state().book_id,
            pages: 18,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_s,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(9),
            text_replaced: true,
            request_tag: tag_s,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_s = find_target_rect(
            &emu_scan,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_scan, hub_s, &mut clock_s);
        let aa_s = find_target_rect(
            &emu_scan,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_scan, aa_s, &mut clock_s);
        let large_s = find_setting_rect(
            &emu_scan,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_scan, large_s, &mut clock_s);
        close_type_sheet(&mut emu_scan, &mut clock_s);
        assert_eq!(emu_scan.state().page, 11);
        // Same-epoch Scanned cancels a held edit without discarding canonical 9/18.
        emu_scan.set_hold_storage(true);
        open_type_sheet(&mut emu_scan, &mut clock_s);
        let med_s = find_setting_rect(
            &emu_scan,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu_scan, med_s, &mut clock_s);
        close_type_sheet(&mut emu_scan, &mut clock_s);
        emu_scan.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        assert!(matches!(
            emu_scan.canonical_place.get(&emu_scan.state().book_id),
            Some(EmulatedPlace::Ratio(9, 18))
        ));
        emu_scan.set_hold_storage(false);
        assert!(emu_scan.type_relayout_pending.is_some());
        emu_scan.complete_emulated_type_relayout();
        assert_eq!(emu_scan.state().page, 9);

        // Removing the active book row under a same-epoch Scanned cancels a held edit
        // so navigation is unblocked and late replies for that removed row are ignored.
        emu_scan.set_hold_storage(true);
        open_type_sheet(&mut emu_scan, &mut clock_s);
        let small_s = find_setting_rect(
            &emu_scan,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Small),
        );
        tap_center(&mut emu_scan, small_s, &mut clock_s);
        close_type_sheet(&mut emu_scan, &mut clock_s);
        let stale_tag = emu_scan.type_relayout_pending.unwrap().request_tag;
        let stale_book = emu_scan.state().book_id;
        emu_scan.library_event(LibraryEvent::Scanned {
            count: 0,
            catalog_epoch: 1,
        });
        assert!(emu_scan.type_relayout_pending.is_none());
        assert_eq!(emu_scan.state().font_size, FontSize::Medium);
        assert_eq!(emu_scan.state().view, AppView::Home);
        assert_eq!(
            emu_scan.state().reading_overlay,
            app_core::ReadingOverlay::None
        );
        assert_eq!(emu_scan.state().active_book_epoch, None);
        emu_scan.library_event(LibraryEvent::Loaded {
            book_id: stale_book,
            pages: 14,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_s,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(7),
            text_replaced: true,
            request_tag: stale_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu_scan.state().font_size, FontSize::Medium);
        assert_eq!(emu_scan.state().page, 9);
        assert_eq!(emu_scan.state().view, AppView::Home);
        emu_scan.apply_input_event(InputEvent::Touch {
            action: UiAction::SetSetting {
                key: SettingKey::FontSize,
                value: SettingValue::FontSize(FontSize::Large),
            },
            frame_epoch: emu_scan.frame_epoch,
        });
        assert!(emu_scan.type_relayout_pending.is_none());
        assert!(emu_scan.sd_open_pending.is_none());
        assert_eq!(emu_scan.state().view, AppView::Home);
    }

    #[test]
    fn touch_type_sheet_partial_anchor_round_trip_frontier_growth_and_shared_chapter_clamp() {
        use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        // 1. Typography-only round trip on a partial book (Medium 21/40 -> Small 16 -> Medium 21).
        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.expect("pending open").1;
        let book_id = emu.state().book_id;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 40,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(21),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub = find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub, &mut clock);
        let aa = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa, &mut clock);
        let small = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Small),
        );
        tap_center(&mut emu, small, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert_eq!(emu.state().page, 16);
        open_type_sheet(&mut emu, &mut clock);
        let medium = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu, medium, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert_eq!(
            emu.state().page,
            21,
            "typography-only round trip must preserve the original partial page"
        );

        // 2. Partial growth under Large (10 Medium -> Large -> 80 indexed, turn to 52 -> uncached Medium = 40).
        let mut emu_grow = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clk_g = 10u32;
        emu_grow.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_g = find_target_rect(&emu_grow, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_grow, lib_g, &mut clk_g);
        let row0_g = find_target_rect(
            &emu_grow,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_grow, row0_g, &mut clk_g);
        let open_g = emu_grow.sd_open_pending.expect("pending open").1;
        let book_g = emu_grow.state().book_id;
        emu_grow.library_event(LibraryEvent::Loaded {
            book_id: book_g,
            pages: 10,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(2),
            text_replaced: true,
            request_tag: open_g,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_g = find_target_rect(
            &emu_grow,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_grow, hub_g, &mut clk_g);
        let aa_g = find_target_rect(
            &emu_grow,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_grow, aa_g, &mut clk_g);
        let large_g = find_setting_rect(
            &emu_grow,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_grow, large_g, &mut clk_g);
        close_type_sheet(&mut emu_grow, &mut clk_g);
        emu_grow.library_event(LibraryEvent::Loaded {
            book_id: book_g,
            pages: 80,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(52),
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu_grow.state().page, 52);
        open_type_sheet(&mut emu_grow, &mut clk_g);
        let med_g = find_setting_rect(
            &emu_grow,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu_grow, med_g, &mut clk_g);
        close_type_sheet(&mut emu_grow, &mut clk_g);
        assert_eq!(
            emu_grow.state().page,
            40,
            "uncached target estimate must follow the active partial frontier"
        );

        // 3. Shared next-chapter boundary [0, 4, 4] on Small clamps chapter 1 page 13 (Large) to page 4.
        let mut emu_clamp = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clk_c = 10u32;
        emu_clamp.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_c = find_target_rect(&emu_clamp, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_clamp, lib_c, &mut clk_c);
        let row0_c = find_target_rect(
            &emu_clamp,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_clamp, row0_c, &mut clk_c);
        let open_c = emu_clamp.sd_open_pending.expect("pending open").1;
        let book_c = emu_clamp.state().book_id;
        let mut ch_c = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_c[1] = 5;
        ch_c[2] = 6;
        emu_clamp.library_event(LibraryEvent::Loaded {
            book_id: book_c,
            pages: 20,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_c,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(5),
            text_replaced: true,
            request_tag: open_c,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        emu_clamp.home_tap();
        let settings_c = find_target_rect(&emu_clamp, UiAction::OpenView(AppView::Settings));
        tap_center(&mut emu_clamp, settings_c, &mut clk_c);
        let large_c = find_setting_rect(
            &emu_clamp,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_clamp, large_c, &mut clk_c);
        close_type_sheet(&mut emu_clamp, &mut clk_c);
        emu_clamp.home_tap();
        let cont_c = find_target_rect(&emu_clamp, UiAction::OpenView(AppView::Reading));
        tap_center(&mut emu_clamp, cont_c, &mut clk_c);
        let large_open_c = emu_clamp.sd_open_pending.expect("pending Large reopen").1;
        let mut ch_large = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_large[1] = 6;
        ch_large[2] = 15;
        emu_clamp.library_event(LibraryEvent::Loaded {
            book_id: book_c,
            pages: 26,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_large,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(13),
            text_replaced: true,
            request_tag: large_open_c,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert!(matches!(
            emu_clamp.canonical_place.get(&book_c),
            Some(EmulatedPlace::Ratio(13, 26))
        ));
        let hub_c = find_target_rect(
            &emu_clamp,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_clamp, hub_c, &mut clk_c);
        let aa_c = find_target_rect(
            &emu_clamp,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_clamp, aa_c, &mut clk_c);
        let med_c = find_setting_rect(
            &emu_clamp,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu_clamp, med_c, &mut clk_c);
        close_type_sheet(&mut emu_clamp, &mut clk_c);
        open_type_sheet(&mut emu_clamp, &mut clk_c);
        let small_c = find_setting_rect(
            &emu_clamp,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Small),
        );
        tap_center(&mut emu_clamp, small_c, &mut clk_c);
        close_type_sheet(&mut emu_clamp, &mut clk_c);
        assert_eq!(emu_clamp.state().chapter, 1);
        assert_eq!(
            emu_clamp.state().page,
            4,
            "shared next-chapter boundary page 4 must clamp chapter 1 landing"
        );
    }

    #[test]
    fn touch_type_sheet_equal_partial_chapters_and_unknown_zero_offsets() {
        use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        // Equal-sized partial Loaded update with populated chapter offsets must refresh base_chapters.
        let mut emu_ch = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clk_ch = 10u32;
        emu_ch.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_ch = find_target_rect(&emu_ch, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_ch, lib_ch, &mut clk_ch);
        let row0_ch = find_target_rect(
            &emu_ch,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_ch, row0_ch, &mut clk_ch);
        let open_ch = emu_ch.sd_open_pending.expect("pending open").1;
        let book_ch = emu_ch.state().book_id;
        emu_ch.library_event(LibraryEvent::Loaded {
            book_id: book_ch,
            pages: 40,
            complete: false,
            chapters: 3,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(0),
            text_replaced: true,
            request_tag: open_ch,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let mut updated_ch = [0u16; app_core::MAX_SD_CHAPTERS];
        updated_ch[1] = 10;
        updated_ch[2] = 20;
        emu_ch.library_event(LibraryEvent::Loaded {
            book_id: book_ch,
            pages: 40,
            complete: false,
            chapters: 3,
            current_chapter: 0,
            chapter_pages: updated_ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let base_ch = emu_ch.base_layout_pages.get(&book_ch).unwrap().1;
        assert_eq!(base_ch[1], 10);
        assert_eq!(base_ch[2], 20);

        // 5. Complete book with all-zero unknown chapter offsets must not clamp ch 0 to page 0.
        let mut emu_unk = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clk_u = 10u32;
        emu_unk.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_u = find_target_rect(&emu_unk, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_unk, lib_u, &mut clk_u);
        let row0_u = find_target_rect(
            &emu_unk,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_unk, row0_u, &mut clk_u);
        let open_u = emu_unk.sd_open_pending.expect("pending open").1;
        let book_u = emu_unk.state().book_id;
        emu_unk.library_event(LibraryEvent::Loaded {
            book_id: book_u,
            pages: 100,
            complete: true,
            chapters: 4,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(20),
            text_replaced: true,
            request_tag: open_u,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_u = find_target_rect(
            &emu_unk,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_unk, hub_u, &mut clk_u);
        let aa_u = find_target_rect(
            &emu_unk,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_unk, aa_u, &mut clk_u);
        let large_u = find_setting_rect(
            &emu_unk,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_unk, large_u, &mut clk_u);
        close_type_sheet(&mut emu_unk, &mut clk_u);
        assert!(
            emu_unk.state().page > 0,
            "all-zero offsets must not clamp chapter 0 to page 0"
        );

        // 6. Same-epoch Scanned retaining the book preserves pending_clear_book so CacheCleared
        //    invalidates cached layout_pages.
        let ts_large = emu_unk.state().type_settings();
        emu_unk.layout_pages.insert(
            (book_u, ts_large, true),
            (130, [0; app_core::MAX_SD_CHAPTERS]),
        );
        emu_unk.pending_clear_book = Some((99, book_u));
        emu_unk.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: emu_unk.state().catalog_epoch,
        });
        emu_unk.library_event(LibraryEvent::CacheCleared {
            request_id: 99,
            ok: true,
        });
        assert!(!emu_unk.layout_pages.contains_key(&(book_u, ts_large, true)));
    }

    #[test]
    fn touch_type_sheet_over_128_chapters_and_intermediate_untagged_complete_round_trip() {
        use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        // Complete book with >128 chapters and all-zero offsets at chapter 0 must not panic
        // or clamp to page 0.
        let mut emu_many = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clk_m = 10u32;
        emu_many.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_m = find_target_rect(&emu_many, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_many, lib_m, &mut clk_m);
        let row0_m = find_target_rect(
            &emu_many,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_many, row0_m, &mut clk_m);
        let open_m = emu_many.sd_open_pending.expect("pending open").1;
        let book_m = emu_many.state().book_id;
        emu_many.library_event(LibraryEvent::Loaded {
            book_id: book_m,
            pages: 200,
            complete: true,
            chapters: 140,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(30),
            text_replaced: true,
            request_tag: open_m,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_m = find_target_rect(
            &emu_many,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_many, hub_m, &mut clk_m);
        let aa_m = find_target_rect(
            &emu_many,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_many, aa_m, &mut clk_m);
        let large_m = find_setting_rect(
            &emu_many,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu_many, large_m, &mut clk_m);
        close_type_sheet(&mut emu_many, &mut clk_m);
        assert!(emu_many.state().page > 0);

        // 8. Canonical Partial anchor stays authoritative even if an intermediate layout sends
        //    an untagged complete report before returning to the origin layout.
        let mut emu_rt = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clk_r = 10u32;
        emu_rt.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib_r = find_target_rect(&emu_rt, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu_rt, lib_r, &mut clk_r);
        let row0_r = find_target_rect(
            &emu_rt,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu_rt, row0_r, &mut clk_r);
        let open_r = emu_rt.sd_open_pending.expect("pending open").1;
        let book_r = emu_rt.state().book_id;
        emu_rt.library_event(LibraryEvent::Loaded {
            book_id: book_r,
            pages: 40,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(21),
            text_replaced: true,
            request_tag: open_r,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub_r = find_target_rect(
            &emu_rt,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
        );
        tap_center(&mut emu_rt, hub_r, &mut clk_r);
        let aa_r = find_target_rect(
            &emu_rt,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu_rt, aa_r, &mut clk_r);
        let small_r = find_setting_rect(
            &emu_rt,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Small),
        );
        tap_center(&mut emu_rt, small_r, &mut clk_r);
        close_type_sheet(&mut emu_rt, &mut clk_r);
        assert_eq!(emu_rt.state().page, 16);
        emu_rt.library_event(LibraryEvent::Loaded {
            book_id: book_r,
            pages: 32,
            complete: true,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: None,
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        open_type_sheet(&mut emu_rt, &mut clk_r);
        let med_r = find_setting_rect(
            &emu_rt,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu_rt, med_r, &mut clk_r);
        close_type_sheet(&mut emu_rt, &mut clk_r);
        assert_eq!(
            emu_rt.state().page,
            21,
            "canonical Partial anchor must survive intermediate untagged completion"
        );
    }

    #[test]
    fn touch_type_sheet_preserves_observed_partial_frontier_on_return() {
        use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.expect("pending open").1;
        let book_id = emu.state().book_id;
        // Start on Medium so TypeSheet opens in Medium, switch to Large and observe 21 partial pages.
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 16,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(15),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub = find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub, &mut clock);
        let aa = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa, &mut clock);
        let large = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu, large, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        // Simulate progressive Large frontier reaching 21 pages with user on page 20.
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 21,
            complete: false,
            chapters: 1,
            current_chapter: 0,
            chapter_pages: [0; app_core::MAX_SD_CHAPTERS],
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(20),
            text_replaced: false,
            request_tag: 0,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.state().page, 20);
        // Switch back to Medium (16 pages), then return to Large:
        // observed 21-page Large frontier must prevent truncation down to 20 pages / page 19.
        open_type_sheet(&mut emu, &mut clock);
        let med = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Medium),
        );
        tap_center(&mut emu, med, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert_eq!(emu.state().sd_page_count, 16);
        open_type_sheet(&mut emu, &mut clock);
        let large_again = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu, large_again, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert!(emu.state().sd_page_count >= 21);
        assert_eq!(emu.state().page, 20);
    }

    #[test]
    fn touch_type_sheet_does_not_clamp_zero_next_chapter_when_later_chapter_is_known() {
        use app_core::{touch::UiAction, ReadingOverlay, SettingKey, SettingValue};
        use display::font::FontSize;

        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        let mut clock = 10u32;
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, &mut clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, &mut clock);
        let open_tag = emu.sd_open_pending.expect("pending open").1;
        let book_id = emu.state().book_id;
        let mut ch = [0u16; app_core::MAX_SD_CHAPTERS];
        ch[0] = 0;
        ch[1] = 0;
        ch[2] = 10;
        emu.library_event(LibraryEvent::Loaded {
            book_id,
            pages: 40,
            complete: false,
            chapters: 3,
            current_chapter: 0,
            chapter_pages: ch,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(20),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        let hub = find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub, &mut clock);
        let aa = find_target_rect(
            &emu,
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
        );
        tap_center(&mut emu, aa, &mut clock);
        let large = find_setting_rect(
            &emu,
            SettingKey::FontSize,
            SettingValue::FontSize(FontSize::Large),
        );
        tap_center(&mut emu, large, &mut clock);
        close_type_sheet(&mut emu, &mut clock);
        assert!(
            emu.state().page >= 20,
            "unresolved ch[1]==0 must not clamp ch 0 down to page 0 even when ch[2]==10"
        );
    }

    #[test]
    fn touch_reading_overlays_swipe_down_dismissal_and_edge_cases() {
        use app_core::{
            touch::{RecognizerPhase, SwipePolicy, UiAction},
            DisplayOrientation, ReadingOverlay, SettingKey, SettingValue,
        };
        use display::font::FontSize;

        let swipe = |emu: &mut Emulator, clock: &mut u32, sx: u16, sy: u16, ex: u16, ey: u16| {
            emu.touch_down(sx, sy, *clock, None);
            *clock += 20;
            emu.touch_move((sx + ex) / 2, (sy + ey) / 2, *clock);
            *clock += 20;
            emu.touch_up(Some((ex, ey)), *clock);
            *clock += 60;
        };

        let open_hub = |emu: &mut Emulator, clock: &mut u32| {
            let hub_btn =
                find_target_rect(emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            tap_center(emu, hub_btn, clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
        };

        let open_type = |emu: &mut Emulator, clock: &mut u32| {
            open_hub(emu, clock);
            let aa_rect = find_target_rect(
                emu,
                UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
            );
            tap_center(emu, aa_rect, clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchTypeSheet);
        };

        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::PortraitButtonsRight,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
        ] {
            let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
            let mut clock = 10u32;
            emu.library_event(LibraryEvent::Scanned {
                count: 1,
                catalog_epoch: 1,
            });
            emu.state.orientation = orientation;
            emu.render(app_core::RenderKind::Page);

            let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
            tap_center(&mut emu, lib, &mut clock);
            let row0 = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
            );
            tap_center(&mut emu, row0, &mut clock);
            let open_tag = emu.sd_open_pending.expect("pending sd open").1;
            let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
            ch_pages[0] = 0;
            ch_pages[1] = 6;
            ch_pages[2] = 12;
            emu.library_event(LibraryEvent::Loaded {
                book_id: emu.state().book_id,
                pages: 18,
                complete: true,
                chapters: 3,
                current_chapter: 1,
                chapter_pages: ch_pages,
                chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
                position: Some(9),
                text_replaced: true,
                request_tag: open_tag,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });
            assert_eq!(emu.state().view, AppView::Reading);
            assert_eq!(emu.state().chapter, 1);
            assert_eq!(emu.state().page, 9);

            let fw = emu.framebuffer().frame_width() as u16;
            let fh = emu.framebuffer().frame_height() as u16;
            let brightness_0 = emu.state().frontlight_brightness;
            let warmth_0 = emu.state().frontlight_warmth;

            // 1. Bare Reading: downward swipe is a 0-refresh no-op; horizontal swipes turn pages.
            let r_bare = emu.refresh_count();
            swipe(&mut emu, &mut clock, fw / 2, 120, fw / 2, 220);
            assert_eq!(emu.refresh_count(), r_bare);
            assert_eq!(emu.state().page, 9);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            swipe(&mut emu, &mut clock, fw / 2 + 60, 200, fw / 2 - 60, 200);
            assert_eq!(emu.state().page, 10);
            swipe(&mut emu, &mut clock, fw / 2 - 60, 200, fw / 2 + 60, 200);
            assert_eq!(emu.state().page, 9);

            // 2. TouchHub downward swipe starting over a control (Aa) dismisses hub without opening Type.
            open_hub(&mut emu, &mut clock);
            let aa_rect = find_target_rect(
                &emu,
                UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
            );
            let r_hub_ctrl = emu.refresh_count();
            swipe(
                &mut emu,
                &mut clock,
                aa_rect.x + aa_rect.w / 2,
                aa_rect.y + 4,
                aa_rect.x + aa_rect.w / 2,
                fh - 1,
            );
            assert_eq!(emu.refresh_count(), r_hub_ctrl + 1);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().chapter, 1);
            assert_eq!(emu.state().page, 9);
            assert_eq!(emu.state().frontlight_brightness, brightness_0);
            assert_eq!(emu.state().frontlight_warmth, warmth_0);

            // 3. TouchHub downward swipe inside left edge-slide zone dismisses without starting a light slide.
            open_hub(&mut emu, &mut clock);
            let pwm_before = emu.frontlight_pwm_count();
            emu.touch_down(20, 120, clock, None);
            clock += 20;
            emu.touch_move(20, 180, clock);
            assert_ne!(
                emu.touch_phase(),
                RecognizerPhase::Sliding(app_core::touch::EdgeSide::Left)
            );
            clock += 20;
            emu.touch_up(Some((20, 220)), clock);
            clock += 60;
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().page, 9);
            assert_eq!(emu.frontlight_pwm_count(), pwm_before);
            assert_eq!(emu.state().frontlight_brightness, brightness_0);

            // 4. TouchHub diagonals, upward swipe, and preserved horizontal page turns.
            open_hub(&mut emu, &mut clock);
            // Short diagonal (> tap drift, < swipe min) -> 0-refresh no-op.
            let r_hub_noop = emu.refresh_count();
            swipe(&mut emu, &mut clock, fw / 2, 200, fw / 2 + 30, 230);
            assert_eq!(emu.refresh_count(), r_hub_noop);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            // Upward swipe -> 0-refresh no-op.
            swipe(&mut emu, &mut clock, fw / 2, 260, fw / 2, 170);
            assert_eq!(emu.refresh_count(), r_hub_noop);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            // Downward-dominant diagonal -> dismisses preserving page 9.
            swipe(&mut emu, &mut clock, fw / 2, 160, fw / 2 + 30, 250);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().page, 9);
            // Horizontal-dominant diagonal left from hub -> turns page to 10 and dismisses hub.
            open_hub(&mut emu, &mut clock);
            swipe(&mut emu, &mut clock, fw / 2 + 40, 200, fw / 2 - 50, 230);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().page, 10);
            swipe(&mut emu, &mut clock, fw / 2 - 60, 200, fw / 2 + 60, 200);
            assert_eq!(emu.state().page, 9);

            // 5. TouchHub interrupted contact and frame change before release stay on hub.
            open_hub(&mut emu, &mut clock);
            let r_hub_cancel = emu.refresh_count();
            emu.touch_down(fw / 2, 160, clock, None);
            clock += 20;
            emu.touch_move(fw / 2, 240, clock);
            emu.touch_cancel();
            emu.touch_up(Some((fw / 2, 260)), clock + 20);
            clock += 60;
            assert_eq!(emu.refresh_count(), r_hub_cancel);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);

            emu.touch_down(fw / 2, 160, clock, None);
            clock += 20;
            emu.touch_move(fw / 2, 240, clock);
            // The hub redrawn as it is keeps its frame. One that changed
            // more than its light does not.
            emu.render(app_core::RenderKind::Page);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);
            emu.state.clock_format = app_core::ClockFormat::TwelveHour;
            emu.render(app_core::RenderKind::Page);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Stale);
            assert_eq!(emu.touch_up(Some((fw / 2, 260)), clock + 20), None);
            clock += 60;
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            swipe(&mut emu, &mut clock, fw / 2, 160, fw / 2, 260);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().page, 9);

            // 6. Settled TouchTypeSheet downward swipe over control + edge zone + diagonals + inert horizontals.
            open_type(&mut emu, &mut clock);
            let large_rect = find_setting_rect(
                &emu,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Large),
            );
            let r_type_ctrl = emu.refresh_count();
            swipe(
                &mut emu,
                &mut clock,
                large_rect.x + large_rect.w / 2,
                large_rect.y + 8,
                large_rect.x + large_rect.w / 2,
                large_rect.y + 8 + 80,
            );
            assert_eq!(emu.refresh_count(), r_type_ctrl + 1);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().font_size, FontSize::Medium);
            assert_eq!(emu.state().page, 9);
            assert!(emu.sd_open_pending.is_none());

            // Right edge-zone downward swipe dismisses Type sheet without warmth slide.
            open_type(&mut emu, &mut clock);
            let pwm_type_before = emu.frontlight_pwm_count();
            emu.touch_down(fw - 20, 120, clock, None);
            clock += 20;
            emu.touch_move(fw - 20, 180, clock);
            assert_ne!(
                emu.touch_phase(),
                RecognizerPhase::Sliding(app_core::touch::EdgeSide::Right)
            );
            clock += 20;
            emu.touch_up(Some((fw - 20, 220)), clock);
            clock += 60;
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.frontlight_pwm_count(), pwm_type_before);
            assert_eq!(emu.state().frontlight_warmth, warmth_0);

            // Horizontal swipes, horizontal-dominant diagonal, short diagonal, and upward swipe stay inert in Type.
            open_type(&mut emu, &mut clock);
            let r_type_noop = emu.refresh_count();
            for (sx, sy, ex, ey) in [
                (fw / 2 + 50, 200, fw / 2 - 50, 200),
                (fw / 2 - 50, 200, fw / 2 + 50, 200),
                (fw / 2 + 50, 200, fw / 2 - 40, 230),
                (fw / 2, 200, fw / 2 + 30, 230),
                (fw / 2, 260, fw / 2, 170),
            ] {
                swipe(&mut emu, &mut clock, sx, sy, ex, ey);
            }
            assert_eq!(emu.refresh_count(), r_type_noop);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchTypeSheet);
            assert_eq!(emu.state().page, 9);

            // Downward-dominant diagonal dismisses Type sheet preserving page 9.
            swipe(&mut emu, &mut clock, fw / 2, 160, fw / 2 + 30, 250);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().page, 9);

            // Interrupted contact and frame change before release stay in Type sheet.
            open_type(&mut emu, &mut clock);
            let r_type_cancel = emu.refresh_count();
            emu.touch_down(fw / 2, 160, clock, None);
            clock += 20;
            emu.touch_move(fw / 2, 240, clock);
            emu.touch_cancel();
            emu.touch_up(Some((fw / 2, 260)), clock + 20);
            clock += 60;
            assert_eq!(emu.refresh_count(), r_type_cancel);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchTypeSheet);

            emu.touch_down(fw / 2, 160, clock, None);
            clock += 20;
            emu.touch_move(fw / 2, 240, clock);
            emu.render(app_core::RenderKind::Page);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Stale);
            assert_eq!(emu.touch_up(Some((fw / 2, 260)), clock + 20), None);
            clock += 60;
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchTypeSheet);

            // Outside tap (#430) still dismisses settled Type sheet.
            emu.touch_down(fw / 2, 40, clock, None);
            clock += 40;
            emu.touch_up(Some((fw / 2, 40)), clock);
            clock += 60;
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().page, 9);

            // 7. Pending repagination ignores both downward swipe and outside tap.
            open_type(&mut emu, &mut clock);
            emu.set_hold_storage(true);
            let large_rect = find_setting_rect(
                &emu,
                SettingKey::FontSize,
                SettingValue::FontSize(FontSize::Large),
            );
            tap_center(&mut emu, large_rect, &mut clock);
            close_type_sheet(&mut emu, &mut clock);
            assert!(emu.state().touch_relayout_pending);
            assert_eq!(emu.displayed_hit_map().swipe, SwipePolicy::NONE);
            assert_eq!(emu.displayed_hit_map().outside_tap, None);
            let r_pending = emu.refresh_count();

            // Downward swipe ignored while pending.
            swipe(&mut emu, &mut clock, fw / 2, 160, fw / 2, 260);
            assert!(emu.type_relayout_pending.is_some());
            assert_eq!(emu.refresh_count(), r_pending);

            // Outside tap ignored while pending.
            emu.touch_down(fw / 2, 40, clock, None);
            clock += 40;
            emu.touch_up(Some((fw / 2, 40)), clock);
            assert!(emu.type_relayout_pending.is_some());
            assert_eq!(emu.refresh_count(), r_pending);
        }
    }

    /// Open the hub over an SD book on a board with a light, in `orientation`.
    fn open_light_hub(orientation: app_core::DisplayOrientation, clock: &mut u32) -> Emulator {
        use app_core::ReadingOverlay;

        let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
        emu.library_event(LibraryEvent::Scanned {
            count: 1,
            catalog_epoch: 1,
        });
        emu.state.orientation = orientation;
        emu.render(app_core::RenderKind::Page);

        let lib = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
        tap_center(&mut emu, lib, clock);
        let row0 = find_target_rect(
            &emu,
            UiAction::ListRow {
                view: AppView::Library,
                row: 0,
                toggle_expand: false,
            },
        );
        tap_center(&mut emu, row0, clock);
        let open_tag = emu.sd_open_pending.expect("pending sd open").1;
        let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
        ch_pages[1] = 6;
        ch_pages[2] = 12;
        emu.library_event(LibraryEvent::Loaded {
            book_id: emu.state().book_id,
            pages: 18,
            complete: true,
            chapters: 3,
            current_chapter: 1,
            chapter_pages: ch_pages,
            chapter_subsections: [0; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8],
            position: Some(9),
            text_replaced: true,
            request_tag: open_tag,
            place_pending: false,
            jump_landing: app_core::JumpLanding::Chosen,
            layout_stamp: None,
        });
        assert_eq!(emu.state().view, AppView::Reading);
        let hub_btn =
            find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        tap_center(&mut emu, hub_btn, clock);
        assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
        emu
    }

    /// The level a hub track shows for a finger at `x`.
    fn track_level(track: display::Rect, x: u16) -> u8 {
        use app_core::touch::{light_track_level, light_track_permille};
        light_track_level(light_track_permille(track, x))
    }

    /// The refresh, light and save counts a hub light test compares.
    fn light_counts(emu: &Emulator) -> (u64, u64, u64) {
        (
            emu.refresh_count(),
            emu.frontlight_pwm_count(),
            emu.frontlight_save_count(),
        )
    }

    const ALL_ORIENTATIONS: [app_core::DisplayOrientation; 4] = [
        app_core::DisplayOrientation::PortraitButtonsLeft,
        app_core::DisplayOrientation::PortraitButtonsRight,
        app_core::DisplayOrientation::LandscapeButtonsBottom,
        app_core::DisplayOrientation::LandscapeButtonsTop,
    ];

    #[test]
    fn a_hub_track_drag_moves_the_light_and_the_knob_with_the_finger() {
        use app_core::{touch::EdgeSide, ReadingOverlay};

        for orientation in ALL_ORIENTATIONS {
            let mut clock = 10u32;
            let mut emu = open_light_hub(orientation, &mut clock);
            assert_touch_hit_map_invariants(&emu, &format!("TouchHub light {orientation:?}"));
            assert_eq!(emu.displayed_hit_map().len(), 15);
            let tracks = emu.displayed_hit_map().light_tracks();
            let page0 = emu.state().page;
            let fw = emu.displayed_hit_map().frame_width;

            // 1. A drag along the brightness track. Each new level redraws
            // the knob on the frame the finger went down on.
            let track = tracks.brightness;
            let cy = track.y + track.h / 2;
            let (x0, x1, x2) = (
                track.x + track.w / 4,
                track.x + track.w / 2,
                track.x + (track.w * 3) / 4,
            );
            let (r0, pwm0, save0) = light_counts(&emu);
            let frame = emu.frame_epoch;
            emu.touch_down(x0, cy, clock, None);
            assert_eq!(emu.touch_phase(), RecognizerPhase::Tracking);
            assert_eq!(light_counts(&emu), (r0, pwm0, save0));
            clock += 20;
            emu.touch_move(x1, cy, clock);
            assert_eq!(
                emu.touch_phase(),
                RecognizerPhase::Sliding(EdgeSide::BrightnessTrack)
            );
            assert_eq!(emu.state().frontlight_brightness, track_level(track, x1));
            assert_eq!(light_counts(&emu), (r0 + 1, pwm0 + 1, save0));
            assert_eq!(
                emu.panel().last_refresh(),
                Some(display::epd::RefreshMode::Fast)
            );
            clock += 20;
            emu.touch_move(x2, cy, clock);
            let level = track_level(track, x2);
            assert!(level > track_level(track, x1), "{orientation:?}");
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(light_counts(&emu), (r0 + 2, pwm0 + 2, save0));
            assert_eq!(emu.frame_epoch, frame, "the drag keeps its frame");
            assert_eq!(
                emu.touch_phase(),
                RecognizerPhase::Sliding(EdgeSide::BrightnessTrack)
            );
            // The lift saves. Its value is drawn already.
            clock += 20;
            emu.touch_up(None, clock);
            clock += 60;
            assert_eq!(light_counts(&emu), (r0 + 2, pwm0 + 2, save0 + 1));
            assert_eq!(emu.last_frontlight_save(), Some((level, 0)));
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(emu.state().page, page0);
            // The frame the lift drew holds the tracks for the next touch.
            assert_eq!(emu.displayed_hit_map().light_tracks(), tracks);

            // 2. A warmth drag that leaves its track: over the page above the
            // hub, past both ends, and back. The value follows the finger's
            // place along the track and stops at the ends.
            let track = tracks.warmth;
            let cy = track.y + track.h / 2;
            let (r0, pwm0, save0) = light_counts(&emu);
            emu.touch_down(track.x + track.w / 4, cy, clock, None);
            clock += 20;
            emu.touch_move(track.x + track.w / 2, cy, clock);
            assert_eq!(
                emu.touch_phase(),
                RecognizerPhase::Sliding(EdgeSide::WarmthTrack)
            );
            clock += 20;
            emu.touch_move(fw - 1, 40, clock);
            assert_eq!(emu.state().frontlight_warmth, 100);
            clock += 20;
            emu.touch_move(0, 40, clock);
            assert_eq!(emu.state().frontlight_warmth, 0);
            clock += 20;
            let x_end = track.x + (track.w * 2) / 3;
            emu.touch_move(x_end, 40, clock);
            let warmth = track_level(track, x_end);
            assert_eq!(emu.state().frontlight_warmth, warmth);
            assert!(emu.frontlight_pwm_count() >= pwm0 + 4);
            assert_eq!(
                emu.refresh_count() - r0,
                emu.frontlight_pwm_count() - pwm0,
                "each new level redraws the knob"
            );
            assert_eq!(emu.frontlight_save_count(), save0);
            let r_drag = emu.refresh_count();
            clock += 20;
            emu.touch_up(None, clock);
            clock += 60;
            assert_eq!(emu.refresh_count(), r_drag);
            assert_eq!(emu.frontlight_save_count(), save0 + 1);
            assert_eq!(emu.last_frontlight_save(), Some((level, warmth)));
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(emu.state().page, page0);
            assert_eq!(emu.state().view, AppView::Reading);

            // 3. A drag that comes back to the value it began at moves the
            // light and the knob there and back, and owes no save.
            let track = tracks.brightness;
            let cy = track.y + track.h / 2;
            let (r0, _, save0) = light_counts(&emu);
            emu.touch_down(x2, cy, clock, None);
            clock += 20;
            emu.touch_move(x0, cy, clock);
            assert_eq!(emu.state().frontlight_brightness, track_level(track, x0));
            clock += 20;
            emu.touch_move(x2, cy, clock);
            clock += 20;
            emu.touch_up(None, clock);
            clock += 60;
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(emu.refresh_count(), r0 + 2);
            assert_eq!(emu.frontlight_save_count(), save0);
            // A lift that itself comes back does the same.
            emu.touch_down(x2, cy, clock, None);
            clock += 20;
            emu.touch_move(x0, cy, clock);
            clock += 20;
            emu.touch_up(Some((x2, cy)), clock);
            clock += 60;
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(emu.refresh_count(), r0 + 4);
            assert_eq!(emu.frontlight_save_count(), save0);
            let r0 = emu.refresh_count();

            // 4. A pull straight down from a track is not the dismiss swipe.
            // Portrait only: the landscape row is too near the bottom edge.
            if app_core::is_portrait(orientation) {
                let top = tracks.brightness.y + 4;
                emu.touch_down(x1, top, clock, None);
                clock += 20;
                emu.touch_move(x1 + 4, top + 60, clock);
                clock += 20;
                emu.touch_up(Some((x1 + 4, top + 100)), clock);
                assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
                assert_eq!(emu.refresh_count(), r0);
                assert_eq!(emu.state().frontlight_brightness, level);
            }
        }
    }

    #[test]
    fn a_hub_track_tap_and_minus_and_plus_set_the_light() {
        use app_core::ReadingOverlay;

        let step = |warmth, up| UiAction::StepFrontlight { warmth, up };
        let has_target = |emu: &Emulator, action| {
            emu.displayed_hit_map()
                .targets()
                .iter()
                .any(|t| t.tap == Some(action))
        };
        for orientation in ALL_ORIENTATIONS {
            let mut clock = 10u32;
            let mut emu = open_light_hub(orientation, &mut clock);
            let tracks = emu.displayed_hit_map().light_tracks();
            let quiet = app_core::TOUCH_STEP_REPAINT_QUIET_MS;
            let st = app_core::LIGHT_BUTTON_STEP;

            // 1. A tap on a track sets the value under it with one refresh
            // and one save. A second tap on the same spot owes nothing.
            let track = tracks.warmth;
            let (x, y) = (track.x + track.w / 3, track.y + track.h / 2);
            let warmth = track_level(track, x);
            let (r0, pwm0, save0) = light_counts(&emu);
            emu.touch_down(x, y, clock, None);
            clock += 40;
            assert_eq!(light_counts(&emu), (r0, pwm0, save0));
            emu.touch_up(Some((x, y)), clock);
            clock += 60;
            assert_eq!(emu.state().frontlight_warmth, warmth);
            assert_eq!(light_counts(&emu), (r0 + 1, pwm0 + 1, save0 + 1));
            assert_eq!(emu.last_frontlight_save(), Some((0, warmth)));
            emu.touch_down(x, y, clock, None);
            clock += 40;
            emu.touch_up(Some((x, y)), clock);
            clock += 60;
            assert_eq!(light_counts(&emu), (r0 + 1, pwm0 + 1, save0 + 1));
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);

            // 2. With the light off, minus is spent and plus steps up. Three
            // quick taps move three steps and share one refresh.
            assert!(!has_target(&emu, step(false, false)));
            let plus = find_target_rect(&emu, step(false, true));
            let (r0, _, save0) = light_counts(&emu);
            for _ in 0..3 {
                tap_center(&mut emu, plus, &mut clock);
            }
            assert_eq!(emu.state().frontlight_brightness, 3 * st);
            assert_eq!(
                emu.refresh_count(),
                r0,
                "the value waits for the taps to stop"
            );
            assert_eq!(emu.frontlight_save_count(), save0 + 3);
            clock += quiet;
            emu.advance_clock(clock);
            assert_eq!(emu.refresh_count(), r0 + 1);
            let minus = find_target_rect(&emu, step(false, false));
            tap_center(&mut emu, minus, &mut clock);
            assert_eq!(emu.state().frontlight_brightness, 2 * st);
            clock += quiet;
            emu.advance_clock(clock);
            assert_eq!(emu.refresh_count(), r0 + 2);

            // 3. A tap past the right end of the rule is full brightness,
            // where plus is spent and a tap on it does nothing.
            let track = tracks.brightness;
            let cy = track.y + track.h / 2;
            emu.touch_down(track.x + track.w - 2, cy, clock, None);
            clock += 40;
            emu.touch_up(None, clock);
            clock += 60;
            assert_eq!(emu.state().frontlight_brightness, 100);
            assert!(!has_target(&emu, step(false, true)));
            let (r0, pwm0, save0) = light_counts(&emu);
            tap_center(&mut emu, plus, &mut clock);
            clock += quiet;
            emu.advance_clock(clock);
            assert_eq!(light_counts(&emu), (r0, pwm0, save0));
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);

            // Home double-tap toggles brightness from full to off and back,
            // repainting the hub so minus and plus stay matched to the light.
            emu.toggle_frontlight();
            assert_eq!(emu.state().frontlight_brightness, 0);
            assert_eq!(emu.refresh_count(), r0 + 1);
            assert!(!has_target(&emu, step(false, false)));
            assert!(has_target(&emu, step(false, true)));
            emu.toggle_frontlight();
            assert_eq!(emu.state().frontlight_brightness, 100);
            assert_eq!(emu.refresh_count(), r0 + 2);
            assert!(has_target(&emu, step(false, false)));
            assert!(!has_target(&emu, step(false, true)));

            tap_center(&mut emu, minus, &mut clock);
            assert_eq!(emu.state().frontlight_brightness, 100 - st);
            clock += quiet;
            emu.advance_clock(clock);

            // 4. Brightness to off keeps the level it came from, minus is
            // spent there, and plus brings the light back.
            emu.touch_down(track.x + track.w / 2, cy, clock, None);
            clock += 20;
            emu.touch_move(track.x + 1, cy, clock);
            clock += 20;
            emu.touch_up(None, clock);
            clock += 60;
            assert_eq!(emu.state().frontlight_brightness, 0);
            assert_eq!(emu.state().frontlight_saved_brightness, 100 - st);
            assert_eq!(emu.last_frontlight_save(), Some((0, warmth)));
            assert!(!has_target(&emu, step(false, false)));
            let (r0, pwm0, save0) = light_counts(&emu);
            tap_center(&mut emu, minus, &mut clock);
            clock += quiet;
            emu.advance_clock(clock);
            assert_eq!(light_counts(&emu), (r0, pwm0, save0));
            tap_center(&mut emu, plus, &mut clock);
            assert_eq!(emu.state().frontlight_brightness, st);
            clock += quiet;
            emu.advance_clock(clock);
            assert_eq!(emu.refresh_count(), r0 + 1);

            // 5. Warmth steps the same way and stops at warm. The tap left
            // it between two steps, and plus lands on the next one up.
            assert_ne!(warmth % st, 0);
            let warmer = find_target_rect(&emu, step(true, true));
            tap_center(&mut emu, warmer, &mut clock);
            assert_eq!(emu.state().frontlight_warmth, (warmth / st + 1) * st);
            clock += quiet;
            emu.advance_clock(clock);
            let track = tracks.warmth;
            emu.touch_down(track.x + track.w - 2, track.y + track.h / 2, clock, None);
            clock += 40;
            emu.touch_up(None, clock);
            clock += 60;
            assert_eq!(emu.state().frontlight_warmth, 100);
            assert!(!has_target(&emu, step(true, true)));
            assert!(has_target(&emu, step(true, false)));

            // 6. Closing the hub inside a step's quiet window draws the page
            // once, and the window owes nothing more.
            let cooler = find_target_rect(&emu, step(true, false));
            tap_center(&mut emu, cooler, &mut clock);
            let r0 = emu.refresh_count();
            let close = find_target_rect(&emu, UiAction::DismissReadingOverlay);
            tap_center(&mut emu, close, &mut clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.refresh_count(), r0 + 1);
            clock += quiet;
            emu.advance_clock(clock);
            assert_eq!(emu.refresh_count(), r0 + 1);
            assert_eq!(emu.state().frontlight_warmth, 100 - st);
        }
    }

    #[test]
    fn an_interrupted_hub_track_drag_keeps_the_last_value() {
        use app_core::{touch::EdgeSide, ReadingOverlay};

        for orientation in ALL_ORIENTATIONS {
            let mut clock = 10u32;
            let mut emu = open_light_hub(orientation, &mut clock);
            let tracks = emu.displayed_hit_map().light_tracks();
            let track = tracks.brightness;
            let cy = track.y + track.h / 2;
            let (x0, x1, x2) = (
                track.x + track.w / 4,
                track.x + track.w / 2,
                track.x + (track.w * 3) / 4,
            );

            // 1. Lost contact: the drag ends on the last value it reached,
            // which the hub drew as the finger got there, and saves it once.
            let (r0, _, save0) = light_counts(&emu);
            emu.touch_down(x0, cy, clock, None);
            clock += 20;
            emu.touch_move(x1, cy, clock);
            let level = track_level(track, x1);
            assert_eq!(emu.state().frontlight_brightness, level);
            assert!(emu.touch_error().is_some());
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(emu.frontlight_save_count(), save0 + 1);
            assert_eq!(emu.last_frontlight_save(), Some((level, 0)));
            assert_eq!(emu.refresh_count(), r0 + 1, "the knob followed the finger");
            // The rest of that contact moves nothing.
            clock += 20;
            emu.touch_move(x2, cy, clock);
            assert_eq!(emu.state().frontlight_brightness, level);
            clock += 20;
            emu.touch_up(None, clock);
            clock += app_core::TOUCH_STEP_REPAINT_CONTACT_RETRY_MS + 20;
            emu.advance_clock(clock);
            assert_eq!(emu.refresh_count(), r0 + 1, "nothing more to draw");
            assert_eq!(emu.frontlight_save_count(), save0 + 1);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);

            // A library redraw during a drag ends it on the value reached,
            // though the hub it draws keeps the same frame.
            let (_, _, save0) = light_counts(&emu);
            emu.touch_down(x2, cy, clock, None);
            clock += 20;
            emu.touch_move(x0, cy, clock);
            let level = track_level(track, x0);
            assert!(emu.edge_slide.track_active());
            let (r0, frame) = (emu.refresh_count(), emu.frame_epoch);
            emu.library_event(LibraryEvent::Scanned {
                count: emu.state().library_count,
                catalog_epoch: emu.state().catalog_epoch,
            });
            assert!(emu.refresh_count() > r0);
            assert_eq!(emu.frame_epoch, frame, "the hub kept its frame");
            assert!(!emu.edge_slide.is_active());
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(emu.frontlight_save_count(), save0 + 1);
            assert_eq!(emu.last_frontlight_save(), Some((level, 0)));
            clock += 20;
            emu.touch_move(x2, cy, clock);
            assert_eq!(emu.state().frontlight_brightness, level);
            clock += 20;
            emu.touch_up(None, clock);
            clock += app_core::TOUCH_STEP_REPAINT_CONTACT_RETRY_MS + 20;
            emu.advance_clock(clock);
            assert_eq!(emu.frontlight_save_count(), save0 + 1);

            // 2. The Home key during a drag: the value reached is saved, and
            // the key closes the hub as it always does.
            let (_, _, save0) = light_counts(&emu);
            emu.touch_down(x1, cy, clock, None);
            clock += 20;
            emu.touch_move(x2, cy, clock);
            assert_eq!(
                emu.touch_phase(),
                RecognizerPhase::Sliding(EdgeSide::BrightnessTrack)
            );
            let level = track_level(track, x2);
            let page0 = emu.state().page;
            emu.home_tap();
            assert_eq!(emu.state().view, AppView::Reading);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(emu.frontlight_save_count(), save0 + 1);
            assert_eq!(emu.last_frontlight_save(), Some((level, 0)));
            // The finger left on the glass does nothing to the page under it.
            let r_closed = emu.refresh_count();
            clock += 20;
            emu.touch_move(x0, cy, clock);
            clock += 20;
            emu.touch_up(None, clock);
            clock += 400;
            emu.advance_clock(clock);
            assert_eq!(emu.state().page, page0);
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(emu.refresh_count(), r_closed);
            assert_eq!(emu.frontlight_save_count(), save0 + 1);

            // 3. Sleep during a drag saves the value reached and draws nothing
            // over the sleep screen.
            let mut clock = 10u32;
            let mut emu = open_light_hub(orientation, &mut clock);
            let save0 = emu.frontlight_save_count();
            emu.touch_down(x0, cy, clock, None);
            clock += 20;
            emu.touch_move(x1, cy, clock);
            let level = track_level(track, x1);
            emu.input(Button::Power);
            assert!(emu.sleeping());
            assert_eq!(emu.state().frontlight_brightness, level);
            assert_eq!(emu.frontlight_save_count(), save0 + 1);
            let r_sleep = emu.refresh_count();
            emu.touch_up(None, clock + 20);
            emu.advance_clock(clock + 420);
            assert_eq!(emu.refresh_count(), r_sleep);
        }
    }

    #[test]
    fn the_hub_light_rows_follow_the_board_and_leave_edge_slides_to_the_page() {
        use app_core::{
            touch::{EdgeSide, LightTracks},
            ReadingOverlay,
        };

        for orientation in ALL_ORIENTATIONS {
            let mut clock = 10u32;
            let mut emu = open_light_hub(orientation, &mut clock);
            let tracks = emu.displayed_hit_map().light_tracks();
            assert!(!emu.displayed_hit_map().edge_slide_enabled);

            // An edge slide's motion over the open hub is not a light slide.
            let pwm0 = emu.frontlight_pwm_count();
            emu.touch_down(15, 140, clock, None);
            clock += 20;
            emu.touch_move(15, 100, clock);
            assert_ne!(emu.touch_phase(), RecognizerPhase::Sliding(EdgeSide::Left));
            clock += 20;
            emu.touch_up(Some((15, 60)), clock);
            clock += 60;
            assert_eq!(emu.frontlight_pwm_count(), pwm0);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);

            // Closed, the page takes edge slides again and has no tracks, so
            // a sideways drag where a track was turns the page.
            let close = find_target_rect(&emu, UiAction::DismissReadingOverlay);
            tap_center(&mut emu, close, &mut clock);
            assert!(emu.displayed_hit_map().edge_slide_enabled);
            assert_eq!(emu.displayed_hit_map().light_tracks(), LightTracks::NONE);
            emu.touch_down(15, 240, clock, None);
            emu.touch_move(15, 160, clock + 20);
            emu.touch_up(Some((15, 160)), clock + 40);
            clock += 100;
            assert_ne!(emu.state().frontlight_brightness, 0);
            let page0 = emu.state().page;
            let track = tracks.brightness;
            let cy = track.y + track.h / 2;
            let brightness = emu.state().frontlight_brightness;
            emu.touch_down(track.x + track.w - 20, cy, clock, None);
            clock += 20;
            emu.touch_move(track.x + 20, cy, clock);
            clock += 20;
            emu.touch_up(None, clock);
            clock += 60;
            assert_eq!(emu.state().page, page0 + 1);
            assert_eq!(emu.state().frontlight_brightness, brightness);

            // A board with no light has no rows and no tracks.
            emu.set_frontlight_available(false);
            let hub_btn =
                find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            tap_center(&mut emu, hub_btn, &mut clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(emu.displayed_hit_map().len(), 9);
            assert_eq!(emu.displayed_hit_map().light_tracks(), LightTracks::NONE);
            let close_btn = find_target_rect(&emu, UiAction::DismissReadingOverlay);
            tap_center(&mut emu, close_btn, &mut clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::None);

            // The light does not wait for the book, so a place still pending
            // keeps the rows.
            emu.set_frontlight_available(true);
            emu.state.touch_place_pending = true;
            emu.render(app_core::RenderKind::Page);
            let hub_btn =
                find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            tap_center(&mut emu, hub_btn, &mut clock);
            assert_eq!(emu.state().reading_overlay, ReadingOverlay::TouchHub);
            assert_eq!(emu.displayed_hit_map().len(), 15);
            assert_eq!(emu.displayed_hit_map().light_tracks(), tracks);
        }
    }

    #[test]
    fn touch_single_page_lists_hide_counts_and_dividers_preserving_cancel_and_modals() {
        use app_core::{
            touch::{HitResult, SwipePolicy, TouchPoint, UiAction},
            DisplayOrientation, ReadingOverlay,
        };

        let header_has_count = |emu: &Emulator| -> bool {
            let fb = emu.framebuffer();
            let fw = fb.frame_width();
            let fh = fb.frame_height();
            let pager_w = if fw < fh { 132usize } else { 180usize };
            (0..56usize).any(|y| (0..pager_w).any(|x| !fb.pixel(x, y)))
        };
        let footer_dividers = |emu: &Emulator| -> (bool, bool) {
            let fb = emu.framebuffer();
            let fw = fb.frame_width();
            let fh = fb.frame_height();
            let side = if fw < fh { 132usize } else { 180usize };
            let footer_top = fh - 56;
            let left_x = side;
            let right_x = fw - side - 1;
            let left = ((footer_top + 10)..(footer_top + 46)).any(|y| !fb.pixel(left_x, y));
            let right = ((footer_top + 10)..(footer_top + 46)).any(|y| !fb.pixel(right_x, y));
            (left, right)
        };
        let assert_footer_contract = |emu: &Emulator, label: &str| {
            let fw = emu.framebuffer().frame_width() as u16;
            let fh = emu.framebuffer().frame_height() as u16;
            let side = if fw < fh { 132u16 } else { 180u16 };
            let cy = fh - 28;
            let map = emu.displayed_hit_map();
            assert!(
                matches!(
                    map.hit_test(TouchPoint::new(fw / 2, cy)),
                    HitResult::Target(t) if t.tap == Some(UiAction::Back)
                ),
                "{label}: centered return target missing"
            );
            assert_eq!(
                map.hit_test(TouchPoint::new(side / 2, cy)),
                HitResult::Miss,
                "{label}: left side must stay inactive"
            );
            assert_eq!(
                map.hit_test(TouchPoint::new(fw - side / 2, cy)),
                HitResult::Miss,
                "{label}: right side must stay inactive"
            );
        };

        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
        ] {
            let mut emu = Emulator::boot_with_options(None, UiInputModel::TouchFirst, true);
            let mut clock = 10u32;
            emu.state.orientation = orientation;
            emu.render(app_core::RenderKind::Page);
            let portrait = app_core::is_portrait(orientation);
            let lib_vis = app_core::touch_library_visible_rows(portrait) as u16;
            let fw = emu.framebuffer().frame_width() as u16;
            let fh = emu.framebuffer().frame_height() as u16;
            let side = if portrait { 132u16 } else { 180u16 };

            // 1. Empty Library omits count and dividers, keeps centered return target.
            emu.library_event(LibraryEvent::Scanned {
                count: 0,
                catalog_epoch: 1,
            });
            let lib_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Library));
            tap_center(&mut emu, lib_btn, &mut clock);
            assert_eq!(emu.state().view, AppView::Library);
            assert!(!header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (false, false));
            assert_footer_contract(&emu, "Empty Library");
            let r0 = emu.refresh_count();
            tap_center(
                &mut emu,
                display::Rect::new(0, fh - 56, side, 56),
                &mut clock,
            );
            tap_center(
                &mut emu,
                display::Rect::new(fw - side, fh - 56, side, 56),
                &mut clock,
            );
            assert_eq!(emu.refresh_count(), r0);

            // 2. Single-page Library with a folder -> enter folder -> single-page folder -> rescan CANCEL -> sheet dismiss.
            emu.library_event(LibraryEvent::Scanned {
                count: 2,
                catalog_epoch: 2,
            });
            emu.library_entries = vec![
                ("Single Book".to_string(), false),
                ("Shelf".to_string(), true),
            ];
            emu.render(app_core::RenderKind::Page);
            assert!(!header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (false, false));
            assert_footer_contract(&emu, "Single-page Library");

            // Enter folder ("Shelf", row 1).
            let folder_row = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 1,
                    toggle_expand: false,
                },
            );
            tap_center(&mut emu, folder_row, &mut clock);
            assert!(emu.state().library_depth > 0);
            assert!(!header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (false, false));
            assert_footer_contract(&emu, "Single-page Folder");

            // Leave folder via centered UP.
            let back_rect = find_target_rect(&emu, UiAction::Back);
            tap_center(&mut emu, back_rect, &mut clock);
            assert_eq!(emu.state().library_depth, 0);

            // Library rescan while single-page keeps CANCEL in center and omits count/dividers.
            emu.set_hold_storage(true);
            let book_row = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
            );
            tap_center(&mut emu, book_row, &mut clock);
            let req_id = emu
                .state()
                .library_browse
                .request_id()
                .expect("pick request");
            emu.library_event(LibraryEvent::Rescanning { request_id: req_id });
            assert!(emu.state().library_browse.rescanning());
            assert!(emu.rescan_progress(40));
            assert!(!header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (false, false));
            let cancel_rect = find_target_rect(&emu, UiAction::Back);
            assert_eq!(cancel_rect.x, side);
            assert_eq!(cancel_rect.w, fw - 2 * side);
            tap_center(&mut emu, cancel_rect, &mut clock);
            assert!(!emu.state().library_browse.rescanning());
            assert!(emu.state().library_browse.request_id().is_none());
            emu.set_hold_storage(false);
            emu.library_entries = vec![
                ("Single Book".to_string(), false),
                ("Shelf".to_string(), true),
            ];
            emu.render(app_core::RenderKind::Page);

            // Long-press book row 0 -> book actions sheet -> tapping empty footer side dismisses modal cleanly.
            let row0 = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
            );
            let rx = row0.x + row0.w / 2;
            let ry = row0.y + row0.h / 2;
            emu.touch_down(rx, ry, clock, None);
            clock += 520;
            emu.touch_tick(clock);
            emu.touch_up(Some((rx, ry)), clock + 20);
            clock += 60;
            assert!(matches!(
                emu.state().library_menu,
                app_core::LibraryMenu::Sheet { .. }
            ));
            assert!(!header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (false, false));
            tap_center(
                &mut emu,
                display::Rect::new(0, fh - 56, side, 56),
                &mut clock,
            );
            assert_eq!(emu.state().library_menu, app_core::LibraryMenu::None);

            // 3. Multi-page Library keeps header count and BOTH dividers on page 1 and last page.
            emu.library_event(LibraryEvent::Scanned {
                count: lib_vis * 2,
                catalog_epoch: 4,
            });
            assert!(header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (true, true));
            let next_btn = find_target_rect(&emu, UiAction::ListPageNext);
            tap_center(&mut emu, next_btn, &mut clock);
            assert!(header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (true, true));
            assert!(emu
                .displayed_hit_map()
                .targets()
                .iter()
                .all(|t| t.tap != Some(UiAction::ListPageNext)));

            // 4. Open an SD book with subsections and expand/collapse Contents across the 1-page threshold.
            let prev_btn = find_target_rect(&emu, UiAction::ListPagePrev);
            tap_center(&mut emu, prev_btn, &mut clock);
            let row0 = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Library,
                    row: 0,
                    toggle_expand: false,
                },
            );
            tap_center(&mut emu, row0, &mut clock);
            let open_tag = emu.sd_open_pending.expect("pending sd open").1;
            let toc_vis = app_core::touch_toc_visible_rows(portrait);
            let sub_count = 4usize;
            let parent_count = toc_vis - 1;
            let total_chapters = (parent_count + sub_count) as u16;
            let mut ch_pages = [0u16; app_core::MAX_SD_CHAPTERS];
            let mut ch_subs = [0u8; app_core::MAX_SD_CHAPTER_SUBSECTIONS / 8];
            for idx in 1..=sub_count {
                ch_subs[idx / 8] |= 1 << (idx % 8);
            }
            for (i, slot) in ch_pages
                .iter_mut()
                .enumerate()
                .take(usize::from(total_chapters))
            {
                *slot = (i as u16) * 2;
            }
            emu.library_event(LibraryEvent::Loaded {
                book_id: emu.state().book_id,
                pages: u32::from(total_chapters) * 2 + 2,
                complete: true,
                chapters: total_chapters,
                current_chapter: 0,
                chapter_pages: ch_pages,
                chapter_subsections: ch_subs,
                position: Some(0),
                text_replaced: true,
                request_tag: open_tag,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });
            assert_eq!(emu.state().view, AppView::Reading);

            let hub_btn =
                find_target_rect(&emu, UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            tap_center(&mut emu, hub_btn, &mut clock);
            let contents_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Chapters));
            tap_center(&mut emu, contents_btn, &mut clock);
            assert_eq!(emu.state().view, AppView::Chapters);

            // Collapsed -> 1 page: count & dividers omitted, sides inert.
            assert!(!header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (false, false));
            assert_footer_contract(&emu, "Contents collapsed");
            assert_eq!(emu.displayed_hit_map().swipe, SwipePolicy::NONE);

            // Expand chapter 0 -> crosses to 2 pages: count & BOTH dividers appear.
            let expand_btn = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 0,
                    toggle_expand: true,
                },
            );
            tap_center(&mut emu, expand_btn, &mut clock);
            assert_eq!(emu.state().chapters_expanded, Some(0));
            assert!(header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (true, true));
            let next_toc = find_target_rect(&emu, UiAction::ListPageNext);
            tap_center(&mut emu, next_toc, &mut clock);
            assert!(header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (true, true));
            let prev_toc = find_target_rect(&emu, UiAction::ListPagePrev);
            tap_center(&mut emu, prev_toc, &mut clock);

            // Collapse chapter 0 -> back to 1 page: count & dividers disappear again.
            let collapse_btn = find_target_rect(
                &emu,
                UiAction::ListRow {
                    view: AppView::Chapters,
                    row: 0,
                    toggle_expand: true,
                },
            );
            tap_center(&mut emu, collapse_btn, &mut clock);
            assert_eq!(emu.state().chapters_expanded, None);
            assert!(!header_has_count(&emu));
            assert_eq!(footer_dividers(&emu), (false, false));
            assert_footer_contract(&emu, "Contents re-collapsed");

            // 5. Settings: portrait is single-page (omits count & dividers);
            // landscape is 2 pages (keeps count & both dividers on both pages).
            let to_book = find_target_rect(&emu, UiAction::Back);
            tap_center(&mut emu, to_book, &mut clock);
            emu.home_tap();
            let settings_btn = find_target_rect(&emu, UiAction::OpenView(AppView::Settings));
            tap_center(&mut emu, settings_btn, &mut clock);
            assert_eq!(emu.state().view, AppView::Settings);
            if portrait {
                assert!(!header_has_count(&emu));
                assert_eq!(footer_dividers(&emu), (false, false));
                assert_footer_contract(&emu, "Settings portrait");
            } else {
                assert!(header_has_count(&emu));
                assert_eq!(footer_dividers(&emu), (true, true));
                let next_set = find_target_rect(&emu, UiAction::ListPageNext);
                tap_center(&mut emu, next_set, &mut clock);
                assert!(header_has_count(&emu));
                assert_eq!(footer_dividers(&emu), (true, true));
            }
        }
    }

    #[test]
    fn bezel_library_sheet_defaults_to_details_and_preserves_selected_book_identity() {
        let mut emu = Emulator::boot(None);
        emu.library_event(LibraryEvent::Scanned {
            count: 6,
            catalog_epoch: 1,
        });
        emu.input(Button::Back);
        assert_eq!(emu.state().view, AppView::Library);
        emu.input(Button::Next);
        assert_eq!(emu.state().selection, 1);

        // Opening the sheet defaults to Book details (row 1); first Confirm opens Details.
        emu.input(Button::PagePrevious);
        assert_eq!(
            emu.state().library_menu,
            app_core::LibraryMenu::Sheet {
                row: app_core::BEZEL_LIBRARY_SHEET_DEFAULT_ROW
            }
        );
        assert_eq!(emu.state().selection, 1);
        emu.input(Button::Confirm);
        assert_eq!(emu.state().library_menu, app_core::LibraryMenu::Details);
        assert_eq!(emu.state().selection, 1);

        // Closing Details returns to the exact same book selection with no menu open.
        emu.input(Button::Back);
        assert_eq!(emu.state().library_menu, app_core::LibraryMenu::None);
        assert_eq!(emu.state().selection, 1);

        // Cancellation via Back and PagePrevious restores the original selection without issuing storage work.
        for dismiss in [Button::Back, Button::PagePrevious] {
            emu.input(Button::PagePrevious);
            assert_eq!(
                emu.state().library_menu,
                app_core::LibraryMenu::Sheet {
                    row: app_core::BEZEL_LIBRARY_SHEET_DEFAULT_ROW
                }
            );
            emu.input(dismiss);
            assert_eq!(emu.state().library_menu, app_core::LibraryMenu::None);
            assert_eq!(emu.state().selection, 1);
            assert_eq!(emu.state().view, AppView::Library);
        }

        // Explicit Clear cache selection preserves selected book identity (index 1) across completion and failure.
        emu.set_hold_storage(true);
        emu.input(Button::PagePrevious);
        emu.input(Button::Previous);
        assert_eq!(
            emu.state().library_menu,
            app_core::LibraryMenu::Sheet { row: 0 }
        );
        let expected_epoch = emu.state().library_browse_epoch;
        emu.input(Button::Confirm);
        assert_eq!(
            emu.last_storage,
            Some(app_core::StorageCommand::ClearBookCache {
                request_id: 1,
                index: 1,
                browse_epoch: expected_epoch,
            })
        );
        let req_ok = emu.outstanding_request().expect("clear request 1");
        emu.set_hold_storage(false);
        emu.library_event(LibraryEvent::CacheCleared {
            request_id: req_ok,
            ok: true,
        });
        assert_eq!(
            emu.state().library_menu,
            app_core::LibraryMenu::Done {
                action: app_core::LibraryAction::ClearCache,
                ok: true,
            }
        );
        assert_eq!(emu.state().selection, 1);

        // Failure case on the same selected book.
        emu.set_hold_storage(true);
        emu.input(Button::PagePrevious);
        emu.input(Button::Previous);
        emu.input(Button::Confirm);
        assert_eq!(
            emu.last_storage,
            Some(app_core::StorageCommand::ClearBookCache {
                request_id: 2,
                index: 1,
                browse_epoch: expected_epoch,
            })
        );
        let req_fail = emu.outstanding_request().expect("clear request 2");
        emu.set_hold_storage(false);
        emu.library_event(LibraryEvent::CacheCleared {
            request_id: req_fail,
            ok: false,
        });
        assert_eq!(
            emu.state().library_menu,
            app_core::LibraryMenu::Done {
                action: app_core::LibraryAction::ClearCache,
                ok: false,
            }
        );
        assert_eq!(emu.state().selection, 1);
    }

    #[test]
    fn bezel_contents_expand_reveals_last_row_children_and_contextual_hint() {
        use app_core::{DisplayOrientation, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS};

        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
        ] {
            let portrait = matches!(orientation, DisplayOrientation::PortraitButtonsLeft);
            let rows = if portrait { 15usize } else { 9usize };
            // Branch 0 owns subsections 1..=2 so chapter 3 has no subsections, and
            // `last_parent` lands on the final visible row when branch 0 is collapsed.
            let last_parent: u16 = if portrait { 16 } else { 10 };
            let first_child = last_parent + 1;
            let chapters: u16 = 28;
            let mut chapter_pages = [0u16; MAX_SD_CHAPTERS];
            for (idx, p) in chapter_pages[..usize::from(chapters)]
                .iter_mut()
                .enumerate()
            {
                *p = (idx * 3) as u16;
            }
            let mut chapter_subsections = [0u8; MAX_SD_CHAPTER_SUBSECTIONS / 8];
            for idx in [
                1usize,
                2,
                usize::from(first_child),
                usize::from(first_child + 1),
                usize::from(first_child + 2),
            ] {
                chapter_subsections[idx / 8] |= 1 << (idx % 8);
            }

            let mut emu = Emulator::boot_with_options(None, UiInputModel::BezelKeys, false);
            emu.state.orientation = orientation;
            emu.render(app_core::RenderKind::Page);
            emu.library_event(LibraryEvent::Scanned {
                count: 1,
                catalog_epoch: 1,
            });
            emu.library_event(LibraryEvent::Loaded {
                book_id: app_core::ReaderSource::sd(0).book_id(),
                pages: 120,
                complete: true,
                chapters,
                current_chapter: 0,
                chapter_pages,
                chapter_subsections,
                position: Some(0),
                text_replaced: true,
                request_tag: 0,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });

            let press = |emu: &mut Emulator, logical: Button| {
                let physical = app_core::orient_button(orientation, Some(logical)).unwrap();
                emu.input(physical);
            };
            let repeat = |emu: &mut Emulator, logical: Button| {
                let physical = app_core::orient_button(orientation, Some(logical)).unwrap();
                emu.repeat_button(physical);
            };

            let enter_chapters = |emu: &mut Emulator| {
                for _ in 0..4 {
                    if emu.state().view == AppView::Chapters {
                        break;
                    }
                    press(emu, Button::Confirm);
                }
                assert_eq!(emu.state().view, AppView::Chapters);
                emu.library_event(LibraryEvent::ChaptersLoaded {
                    request_id: 1,
                    book_id: app_core::ReaderSource::sd(0).book_id(),
                    pages: 120,
                    complete: true,
                    chapters,
                    current_chapter: emu.state().chapter,
                    chapter_pages,
                    chapter_subsections,
                    layout_stamp: None,
                });
            };
            enter_chapters(&mut emu);

            let (hint_x0, hint_x1, hint_y0, hint_y1) = {
                let frame_w = emu.framebuffer().frame_width();
                let frame_h = emu.framebuffer().frame_height();
                let footer_y = if portrait {
                    frame_h - 100
                } else {
                    frame_h - 24
                };
                let y0 = footer_y.saturating_sub(18);
                let y1 = (footer_y + 6).min(frame_h);
                let (x0, x1) = if portrait {
                    (44usize, 194usize)
                } else if matches!(orientation, DisplayOrientation::LandscapeButtonsTop) {
                    (frame_w - 24 - 225, frame_w - 24)
                } else {
                    (24usize, 249usize)
                };
                (x0, x1, y0, y1)
            };
            let has_hint_ink = |fb: &display::fb::Framebuffer| {
                (hint_y0..hint_y1).any(|y| (hint_x0..hint_x1).any(|x| !fb.pixel(x, y)))
            };

            let hint_pixels = |fb: &display::fb::Framebuffer| -> Vec<bool> {
                (hint_y0..hint_y1)
                    .flat_map(|y| (hint_x0..hint_x1).map(move |x| fb.pixel(x, y)))
                    .collect()
            };

            // Held repeat (#437) advances by one visible screen from row 0 before returning to 0.
            assert_eq!(emu.state().selection, 0);
            repeat(&mut emu, Button::Next);
            assert!(
                emu.state().selection > 0,
                "{orientation:?}: held Next should advance selection"
            );
            repeat(&mut emu, Button::Previous);
            assert_eq!(emu.state().selection, 0);

            // Step to the collapsed parent on the final visible row (`rows - 1`).
            for _ in 0..(rows - 1) {
                press(&mut emu, Button::Next);
            }
            assert_eq!(emu.state().selection, last_parent);
            assert_eq!(emu.state().chapters_expanded, None);
            let collapsed_bytes = emu.framebuffer().bytes().to_vec();
            let collapsed_hint = hint_pixels(emu.framebuffer());
            assert!(
                collapsed_hint.iter().any(|&px| !px),
                "{orientation:?}: collapsed parent must show expand hint"
            );

            // Expand last-row parent: selection stays `last_parent`, children become visible,
            // and hint updates to "page-back collapses sections".
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, Some(last_parent));
            assert_eq!(emu.state().selection, last_parent);
            let expanded_bytes = emu.framebuffer().bytes().to_vec();
            let expanded_hint = hint_pixels(emu.framebuffer());
            assert!(expanded_hint.iter().any(|&px| !px));
            assert_ne!(collapsed_bytes, expanded_bytes);
            assert_ne!(
                collapsed_hint, expanded_hint,
                "{orientation:?}: expand/collapse hint pixels must differ"
            );

            // A shifted page is anchored to the expanded branch, not the cursor.
            // The first two subsections are collapsed, so visible ordinals > 0
            // map to absolute chapter ordinal + 2.
            let visible_total = usize::from(chapters) - 2;
            let assert_viewport = |emu: &Emulator, start: usize, len: usize| {
                let ctx = app_core::ReducerContext::new(1, 3);
                for row in 0..rows {
                    let expected = (row < len).then(|| {
                        let ordinal = start + row;
                        if ordinal == 0 {
                            0
                        } else {
                            (ordinal + 2) as u16
                        }
                    });
                    assert_eq!(
                        emu.state().resolve_visible_chapter_row(ctx, row as u8),
                        expected,
                        "{orientation:?}: page start {start}, row {row}"
                    );
                    let rendered = emu.displayed_hit_map().targets().iter().any(|target| {
                        matches!(
                            target.tap,
                            Some(UiAction::ListRow {
                                view: AppView::Chapters,
                                row: rendered_row,
                                ..
                            }) if usize::from(rendered_row) == row
                        )
                    });
                    assert_eq!(rendered, row < len, "{orientation:?}: rendered row {row}");
                }
            };
            let body_pixels = |fb: &display::fb::Framebuffer| -> Vec<bool> {
                let (left, right) = if portrait {
                    (44, fb.frame_width() - 36)
                } else if matches!(orientation, DisplayOrientation::LandscapeButtonsTop) {
                    (fb.frame_width() - 740, fb.frame_width() - 210)
                } else {
                    (210, 740)
                };
                (100..hint_y0)
                    .flat_map(|y| (left..right).map(move |x| fb.pixel(x, y)))
                    .collect()
            };
            assert_viewport(&emu, 3, rows);
            let expanded_body = body_pixels(emu.framebuffer());
            press(&mut emu, Button::Next);
            assert_eq!(emu.state().selection, first_child);
            assert_viewport(&emu, 3, rows);
            assert_eq!(body_pixels(emu.framebuffer()), expanded_body);
            press(&mut emu, Button::Previous);
            assert_eq!(emu.state().selection, last_parent);
            assert_viewport(&emu, 3, rows);
            assert_eq!(body_pixels(emu.framebuffer()), expanded_body);

            // Previous reaches the real short preceding page and clamps the cursor.
            repeat(&mut emu, Button::Previous);
            assert_eq!(emu.state().selection, 4);
            assert_viewport(&emu, 0, 3);
            repeat(&mut emu, Button::Previous);
            assert_eq!(emu.state().selection, 4);
            repeat(&mut emu, Button::Next);
            assert_eq!(emu.state().selection, 7);
            assert_viewport(&emu, 3, rows);
            for _ in 0..rows - 6 {
                press(&mut emu, Button::Next);
            }
            assert_eq!(emu.state().selection, last_parent);

            // Next preserves the displayed cursor row, clamping a short last page.
            repeat(&mut emu, Button::Next);
            let next_ordinal = (2 * rows - 1).min(visible_total - 1);
            assert_eq!(emu.state().selection, (next_ordinal + 2) as u16);
            let next_start = 3 + rows;
            assert_viewport(&emu, next_start, rows.min(visible_total - next_start));
            repeat(&mut emu, Button::Previous);
            assert_eq!(emu.state().selection, (next_ordinal - rows + 2) as u16);
            assert_viewport(&emu, 3, rows);

            // Return to the parent, then hold forward to the terminal page.
            for _ in next_ordinal - rows..rows - 1 {
                press(&mut emu, Button::Next);
            }
            assert_eq!(emu.state().selection, last_parent);
            repeat(&mut emu, Button::Next);
            if !portrait {
                repeat(&mut emu, Button::Next);
            }
            assert_eq!(emu.state().selection, chapters - 1);
            let terminal_start = 3 + ((visible_total - 1 - 3) / rows) * rows;
            assert_viewport(&emu, terminal_start, visible_total - terminal_start);
            repeat(&mut emu, Button::Next);
            assert_eq!(emu.state().selection, chapters - 1);
            assert_viewport(&emu, terminal_start, visible_total - terminal_start);
            for _ in last_parent..chapters - 1 {
                press(&mut emu, Button::Previous);
            }
            assert_eq!(emu.state().selection, last_parent);

            // Confirm still opens the selected parent chapter cleanly.
            press(&mut emu, Button::Confirm);
            assert_eq!(emu.state().view, AppView::Reading);
            assert_eq!(emu.state().chapter, last_parent);

            // Re-enter Contents, move onto the first child, verify collapse hint and collapse back to parent.
            enter_chapters(&mut emu);
            while emu.state().selection != last_parent {
                if emu.state().selection > last_parent {
                    press(&mut emu, Button::Previous);
                } else {
                    press(&mut emu, Button::Next);
                }
            }
            if emu.state().chapters_expanded != Some(last_parent) {
                press(&mut emu, Button::PagePrevious);
            }
            press(&mut emu, Button::Next);
            assert_eq!(emu.state().selection, first_child);
            assert!(
                has_hint_ink(emu.framebuffer()),
                "{orientation:?}: selected child must keep collapse hint"
            );
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, None);
            assert_eq!(emu.state().selection, last_parent);

            // Expand branch 0, then return to `last_parent` and expand it so branch 0 closes
            // without losing `last_parent`.
            while emu.state().selection != 0 {
                press(&mut emu, Button::Previous);
            }
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, Some(0));
            while emu.state().selection != last_parent {
                press(&mut emu, Button::Next);
            }
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, Some(last_parent));
            assert_eq!(emu.state().selection, last_parent);
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, None);
            assert_eq!(emu.state().selection, last_parent);

            // Chapter 3 has no subsections: hint disappears and PagePrevious is a no-op.
            while emu.state().selection != 3 {
                press(&mut emu, Button::Previous);
            }
            assert!(
                !has_hint_ink(emu.framebuffer()),
                "{orientation:?}: chapter without subsections must omit side hint"
            );
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().selection, 3);
            assert_eq!(emu.state().chapters_expanded, None);
        }
    }

    #[test]
    fn bezel_contents_active_chapter_persists_across_cursor_collapse_scroll_back_and_confirm() {
        use app_core::{DisplayOrientation, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS};

        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
            DisplayOrientation::LandscapeButtonsTop,
        ] {
            let portrait = matches!(orientation, DisplayOrientation::PortraitButtonsLeft);
            let chapters: u16 = 24;
            let mut chapter_pages = [0u16; MAX_SD_CHAPTERS];
            for (idx, p) in chapter_pages[..usize::from(chapters)]
                .iter_mut()
                .enumerate()
            {
                *p = (idx * 4) as u16;
            }
            let mut chapter_subsections = [0u8; MAX_SD_CHAPTER_SUBSECTIONS / 8];
            // Chapter 1 is a parent owning subsections 2 and 3.
            for idx in [2usize, 3] {
                chapter_subsections[idx / 8] |= 1 << (idx % 8);
            }
            let mut chapter_titles: Vec<String> = (0..chapters)
                .map(|c| match c {
                    0 => String::from("Preface"),
                    1 => String::from("Part I: Foundations"),
                    2 => String::from("Sustained Observation"),
                    3 => String::from("Notes on Timing"),
                    4 => String::from(
                        "A Remarkably Long Chapter Title That Truncates Cleanly Before the Dot Leader",
                    ),
                    _ => format!("Chapter {}", c + 1),
                })
                .collect();

            let mut emu = Emulator::boot_with_options(None, UiInputModel::BezelKeys, false);
            emu.set_chapter_titles(core::mem::take(&mut chapter_titles));
            emu.state.orientation = orientation;
            emu.render(app_core::RenderKind::Page);
            emu.library_event(LibraryEvent::Scanned {
                count: 1,
                catalog_epoch: 1,
            });
            emu.library_event(LibraryEvent::Loaded {
                book_id: app_core::ReaderSource::sd(0).book_id(),
                pages: 120,
                complete: true,
                chapters,
                current_chapter: 2,
                chapter_pages,
                chapter_subsections,
                position: Some(15),
                text_replaced: true,
                request_tag: 0,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });

            let press = |emu: &mut Emulator, logical: Button| {
                let physical = app_core::orient_button(orientation, Some(logical)).unwrap();
                emu.input(physical);
            };
            let repeat = |emu: &mut Emulator, logical: Button| {
                let physical = app_core::orient_button(orientation, Some(logical)).unwrap();
                emu.repeat_button(physical);
            };

            let enter_chapters = |emu: &mut Emulator| {
                for _ in 0..4 {
                    if emu.state().view == AppView::Chapters {
                        break;
                    }
                    press(emu, Button::Confirm);
                }
                assert_eq!(emu.state().view, AppView::Chapters);
                emu.library_event(LibraryEvent::ChaptersLoaded {
                    request_id: 1,
                    book_id: app_core::ReaderSource::sd(0).book_id(),
                    pages: 120,
                    complete: true,
                    chapters,
                    current_chapter: emu.state().chapter,
                    chapter_pages,
                    chapter_subsections,
                    layout_stamp: None,
                });
            };

            let (content_left, content_right) = if portrait {
                (44usize, display::fb::FbFrame::Portrait.width() - 36)
            } else if matches!(orientation, DisplayOrientation::LandscapeButtonsTop) {
                (display::WIDTH - 740, display::WIDTH - 210)
            } else {
                (210usize, 740usize)
            };
            let (arrow_x0, arrow_x1) =
                if matches!(orientation, DisplayOrientation::LandscapeButtonsTop) {
                    (content_right + 2, content_right + 50)
                } else {
                    (content_left.saturating_sub(36), content_left)
                };
            let row_body_pixels = |fb: &display::fb::Framebuffer, row: usize| -> Vec<bool> {
                let baseline = 118 + row * 36;
                let y0 = baseline.saturating_sub(24);
                let y1 = baseline + 8;
                (y0..y1)
                    .flat_map(|y| (content_left..content_right).map(move |x| fb.pixel(x, y)))
                    .collect()
            };
            let row_after_chevron_pixels = |fb: &display::fb::Framebuffer,
                                            row: usize|
             -> Vec<bool> {
                let baseline = 118 + row * 36;
                let y0 = baseline.saturating_sub(24);
                let y1 = baseline + 8;
                (y0..y1)
                    .flat_map(|y| ((content_left + 24)..content_right).map(move |x| fb.pixel(x, y)))
                    .collect()
            };
            let row_has_arrow = |fb: &display::fb::Framebuffer, row: usize| -> bool {
                let baseline = 118 + row * 36;
                let y0 = baseline.saturating_sub(22);
                let y1 = baseline + 6;
                (y0..y1).any(|y| (arrow_x0..arrow_x1).any(|x| !fb.pixel(x, y)))
            };

            // 1. Open Contents while reading subsection 2: parent 1 expands,
            // both arrow and bold land on subsection 2 (row 2).
            enter_chapters(&mut emu);
            assert_eq!(emu.state().chapter, 2);
            assert_eq!(emu.state().selection, 2);
            assert_eq!(emu.state().chapters_expanded, Some(1));
            assert!(row_has_arrow(emu.framebuffer(), 2));
            let bold_sub2_row = row_body_pixels(emu.framebuffer(), 2);
            let regular_parent1_after_chevron = row_after_chevron_pixels(emu.framebuffer(), 1);
            let regular_ch4_row = row_body_pixels(emu.framebuffer(), 4);

            // 2. Move cursor to chapter 4: chapter stays 2, bold remains on row 2,
            // arrow moves to row 4 (which stays regular).
            press(&mut emu, Button::Next);
            press(&mut emu, Button::Next);
            assert_eq!(emu.state().chapter, 2);
            assert_eq!(emu.state().selection, 4);
            assert!(!row_has_arrow(emu.framebuffer(), 2));
            assert!(row_has_arrow(emu.framebuffer(), 4));
            assert_eq!(
                row_body_pixels(emu.framebuffer(), 2),
                bold_sub2_row,
                "{orientation:?}: moving cursor must leave bold reading mark on subsection 2"
            );
            assert_eq!(
                row_body_pixels(emu.framebuffer(), 4),
                regular_ch4_row,
                "{orientation:?}: selected row must stay regular"
            );

            // 3. Move back to subsection 2 and collapse parent 1:
            // chapter stays 2, parent 1 gets arrow and remains regular (not bold).
            press(&mut emu, Button::Previous);
            press(&mut emu, Button::Previous);
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, None);
            assert_eq!(emu.state().chapter, 2);
            assert_eq!(emu.state().selection, 1);
            assert!(row_has_arrow(emu.framebuffer(), 1));
            assert_eq!(
                row_after_chevron_pixels(emu.framebuffer(), 1),
                regular_parent1_after_chevron,
                "{orientation:?}: collapsing parent must not transfer bold mark to parent"
            );

            // 4. Re-expand parent 1 and page onto page 2 so subsection 2 scrolls off screen:
            // chapter stays 2 and no visible row on page 2 is bold.
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, Some(1));
            repeat(&mut emu, Button::Next);
            assert_eq!(emu.state().chapter, 2);
            let scrolled = emu.state();
            assert!(
                scrolled
                    .resolve_visible_chapter_row(emu.ctx, 0)
                    .is_some_and(|chapter| chapter > scrolled.chapter),
                "{orientation:?}: active chapter must be before the visible window"
            );

            // Render the same viewport with an out-of-range active chapter.
            // Every visible row must match, including its title and page number.
            let mut regular_frame = display::fb::Framebuffer::new();
            let mut hit_map = HitMap::EMPTY;
            let mut request = scrolled.render_request(app_core::RenderKind::Page);
            request.chapter = u16::MAX;
            crate::render::render_request_with_hit_map(
                &mut regular_frame,
                &scrolled,
                request,
                &emu.library_entries,
                emu.open_library_row(),
                &emu.library_folder,
                &emu.chapter_titles,
                &emu.font_packs,
                &crate::render::CardBook::default(),
                &mut hit_map,
            );
            assert_eq!(
                emu.framebuffer().bytes(),
                regular_frame.bytes(),
                "{orientation:?}: no visible chapter may inherit the off-screen bold mark"
            );

            // 5. Back without jump returns to Reading at chapter 2, page 15 via ExtendSection;
            // reopening Contents restores parent 1 expanded with both arrow and bold on subsection 2.
            let before_back = emu.state();
            press(&mut emu, Button::Back);
            assert_eq!(emu.state().view, AppView::Reading);
            assert_eq!(emu.state().chapter, 2);
            assert_eq!(emu.state().page, 15);
            assert!(matches!(
                app_core::storage_command_for_transition(&before_back, &emu.state(), 1),
                Some(StorageCommand::ExtendSection { chapter: 2, .. })
            ));

            enter_chapters(&mut emu);
            assert_eq!(emu.state().chapter, 2);
            assert_eq!(emu.state().selection, 2);
            assert_eq!(emu.state().chapters_expanded, Some(1));
            assert!(row_has_arrow(emu.framebuffer(), 2));
            assert_eq!(row_body_pixels(emu.framebuffer(), 2), bold_sub2_row);

            // 6. Move to chapter 4 and Confirm -> jumps to chapter 4; reopen Contents ->
            // chapter 4 has both arrow and bold, moving away keeps bold on chapter 4,
            // and expanding parent 1 shows old subsection 2 is now regular.
            press(&mut emu, Button::Next);
            press(&mut emu, Button::Next);
            assert_eq!(emu.state().selection, 4);
            let before_confirm = emu.state();
            press(&mut emu, Button::Confirm);
            assert_eq!(emu.state().view, AppView::Reading);
            assert_eq!(emu.state().chapter, 4);
            assert!(matches!(
                app_core::storage_command_for_transition(&before_confirm, &emu.state(), 2),
                Some(StorageCommand::JumpChapter {
                    chapter: 4,
                    origin_chapter: 2,
                    origin_page: 15,
                    ..
                })
            ));
            emu.library_event(LibraryEvent::Loaded {
                book_id: app_core::ReaderSource::sd(0).book_id(),
                pages: 120,
                complete: true,
                chapters,
                current_chapter: 4,
                chapter_pages,
                chapter_subsections,
                position: Some(16),
                text_replaced: true,
                request_tag: 0,
                place_pending: false,
                jump_landing: app_core::JumpLanding::Chosen,
                layout_stamp: None,
            });

            enter_chapters(&mut emu);
            assert_eq!(emu.state().chapter, 4);
            assert_eq!(emu.state().selection, 4);
            assert_eq!(emu.state().chapters_expanded, None);
            // With parent 1 collapsed, chapter 4 is at visible row 2.
            assert!(row_has_arrow(emu.framebuffer(), 2));
            let bold_ch4_row = row_body_pixels(emu.framebuffer(), 2);
            assert_ne!(
                bold_ch4_row, regular_ch4_row,
                "{orientation:?}: newly active chapter 4 must render bold"
            );

            press(&mut emu, Button::Previous);
            assert_eq!(emu.state().selection, 1);
            assert!(row_has_arrow(emu.framebuffer(), 1));
            assert!(!row_has_arrow(emu.framebuffer(), 2));
            assert_eq!(
                row_body_pixels(emu.framebuffer(), 2),
                bold_ch4_row,
                "{orientation:?}: bold mark stays on chapter 4 after cursor moves to parent 1"
            );

            // Expand parent 1: old subsection 2 is now regular, while chapter 4 shifts to row 4
            // and stays bold.
            press(&mut emu, Button::PagePrevious);
            assert_eq!(emu.state().chapters_expanded, Some(1));
            assert_ne!(
                row_body_pixels(emu.framebuffer(), 2),
                bold_sub2_row,
                "{orientation:?}: previous chapter 2 is no longer bold after jumping to chapter 4"
            );
            assert_eq!(
                row_body_pixels(emu.framebuffer(), 4),
                bold_ch4_row,
                "{orientation:?}: active chapter 4 stays bold when parent 1 expands"
            );

            // Also verify Back without jump and Confirm + reopen on the built-in book.
            let mut builtin = Emulator::boot_with_options(None, UiInputModel::BezelKeys, false);
            builtin.state.orientation = orientation;
            builtin.render(app_core::RenderKind::Page);
            let b_press = |emu: &mut Emulator, logical: Button| {
                let physical = app_core::orient_button(orientation, Some(logical)).unwrap();
                emu.input(physical);
            };
            b_press(&mut builtin, Button::Confirm); // Home -> Reading (ch 0)
            for _ in 0..4 {
                if builtin.state().view == AppView::Chapters {
                    break;
                }
                b_press(&mut builtin, Button::Confirm);
            }
            assert_eq!(builtin.state().view, AppView::Chapters);
            assert_eq!(builtin.state().chapter, 0);
            assert_eq!(builtin.state().selection, 0);
            let builtin_bold_row0 = row_body_pixels(builtin.framebuffer(), 0);
            let builtin_reg_row2 = row_body_pixels(builtin.framebuffer(), 2);

            b_press(&mut builtin, Button::Next);
            b_press(&mut builtin, Button::Next);
            assert_eq!(builtin.state().selection, 2);
            assert_eq!(builtin.state().chapter, 0);
            assert_eq!(row_body_pixels(builtin.framebuffer(), 0), builtin_bold_row0);
            assert_eq!(row_body_pixels(builtin.framebuffer(), 2), builtin_reg_row2);

            b_press(&mut builtin, Button::Back);
            assert_eq!(builtin.state().view, AppView::Reading);
            assert_eq!(builtin.state().chapter, 0);
            for _ in 0..4 {
                if builtin.state().view == AppView::Chapters {
                    break;
                }
                b_press(&mut builtin, Button::Confirm);
            }
            assert_eq!(builtin.state().view, AppView::Chapters);
            assert_eq!(builtin.state().selection, 0);
            assert_eq!(row_body_pixels(builtin.framebuffer(), 0), builtin_bold_row0);

            b_press(&mut builtin, Button::Next);
            b_press(&mut builtin, Button::Next);
            b_press(&mut builtin, Button::Confirm);
            assert_eq!(builtin.state().view, AppView::Reading);
            assert_eq!(builtin.state().chapter, 2);
            for _ in 0..4 {
                if builtin.state().view == AppView::Chapters {
                    break;
                }
                b_press(&mut builtin, Button::Confirm);
            }
            assert_eq!(builtin.state().view, AppView::Chapters);
            assert_eq!(builtin.state().selection, 2);
            assert_ne!(row_body_pixels(builtin.framebuffer(), 2), builtin_reg_row2);
            assert_ne!(row_body_pixels(builtin.framebuffer(), 0), builtin_bold_row0);
        }
    }

    #[test]
    fn bezel_landscape_settings_position_wraparound_and_portrait_rotation() {
        use app_core::{DisplayOrientation, UiInputModel};
        use display::fb::{FbFrame, Framebuffer};
        use display::font::{draw_text, literata_small, measure_text, FontStyle};
        use display::{HEIGHT, WIDTH};

        let mut emu = Emulator::boot_with_options(None, UiInputModel::BezelKeys, false);
        let press = |emu: &mut Emulator, logical: Button| {
            let physical = app_core::orient_button(emu.state().orientation, Some(logical)).unwrap();
            emu.input(physical);
        };
        let has_black_in_rect = |fb: &Framebuffer, x0: i16, y0: i16, x1: i16, y1: i16| -> bool {
            (y0.max(0)..y1.max(0))
                .any(|y| (x0.max(0)..x1.max(0)).any(|x| !fb.pixel(x as usize, y as usize)))
        };
        let landscape_content_bounds = |orientation: DisplayOrientation| -> (i16, i16, i16, bool) {
            let mirrored = matches!(orientation, DisplayOrientation::LandscapeButtonsTop);
            if mirrored {
                (
                    WIDTH as i16 - 740,
                    WIDTH as i16 - 210,
                    WIDTH as i16 - 480,
                    true,
                )
            } else {
                (210, 740, 480, false)
            }
        };
        let row_pixels = |emu: &Emulator, row_idx: i16| -> Vec<bool> {
            let (content_x, content_right, _, _) =
                landscape_content_bounds(emu.state().orientation);
            let fb = emu.framebuffer();
            let y = 118 + row_idx * 40;
            ((y - 24).max(0)..(y + 8))
                .flat_map(|py| {
                    (content_x..content_right).map(move |px| fb.pixel(px as usize, py as usize))
                })
                .collect()
        };
        let assert_landscape_footer = |emu: &Emulator, current: usize, total: usize| {
            let (content_x, content_right, heading_cx, mirrored) =
                landscape_content_bounds(emu.state().orientation);
            let footer_y = HEIGHT as i16 - 24;
            let box_x0 = heading_cx - 80;
            let box_x1 = heading_cx + 80;
            let box_y0 = footer_y - 18;
            let box_y1 = footer_y + 8;

            let label = format!("\u{2013} {current} of {total} \u{2013}");
            let font = literata_small(FontStyle::Regular);
            let mut expected = Framebuffer::new();
            expected.set_frame(FbFrame::Landscape);
            expected.clear(true);
            let text_x = heading_cx - measure_text(font, &label) as i16 / 2;
            draw_text(&mut expected, font, &label, text_x, footer_y, false);

            let fb = emu.framebuffer();
            let matches = (box_y0..box_y1).all(|y| {
                (box_x0..box_x1).all(|x| {
                    fb.pixel(x as usize, y as usize) == expected.pixel(x as usize, y as usize)
                })
            });
            assert!(
                matches,
                "{:?}: landscape Settings footer must show \"{label}\"",
                emu.state().orientation
            );
            assert!(
                has_black_in_rect(fb, box_x0, box_y0, box_x1, box_y1),
                "{:?}: footer box must contain ink",
                emu.state().orientation
            );

            // Vertical clearance below row 7 (baseline 118 + 7 * 40 = 398).
            assert!(
                !has_black_in_rect(fb, content_x, 118 + 7 * 40 + 8, content_right, box_y0),
                "{:?}: row 7 must stay clear of position footer",
                emu.state().orientation
            );

            // Horizontal clearance from battery corner and button rail.
            if mirrored {
                assert!(
                    !has_black_in_rect(fb, 72, box_y0, box_x0, box_y1),
                    "LandscapeButtonsTop: footer must clear bottom-left battery"
                );
                assert!(
                    !has_black_in_rect(fb, box_x1, box_y0, content_right, box_y1),
                    "LandscapeButtonsTop: footer must clear right button rail"
                );
            } else {
                assert!(
                    !has_black_in_rect(fb, content_x, box_y0, box_x0, box_y1),
                    "LandscapeButtonsBottom: footer must clear left button rail"
                );
                assert!(
                    !has_black_in_rect(fb, box_x1, box_y0, WIDTH as i16 - 24 - 56, box_y1),
                    "LandscapeButtonsBottom: footer must clear bottom-right battery"
                );
            }
        };
        let assert_portrait_footer_empty = |emu: &Emulator| {
            let fb = emu.framebuffer();
            let heading_cx = fb.frame_width() as i16 / 2;
            let footer_y = fb.frame_height() as i16 - 100;
            assert!(
                !has_black_in_rect(
                    fb,
                    heading_cx - 80,
                    footer_y - 18,
                    heading_cx + 80,
                    footer_y + 8,
                ),
                "{:?}: portrait Settings must omit position footer when all rows fit",
                emu.state().orientation
            );
        };

        // Home -> Settings -> Orientation (row 6) -> LandscapeButtonsBottom.
        press(&mut emu, Button::Next);
        assert_eq!(emu.state().view, AppView::Settings);
        assert_eq!(emu.state().selection, 0);
        for _ in 0..6 {
            press(&mut emu, Button::Next);
        }
        assert_eq!(emu.state().selection, 6);
        press(&mut emu, Button::Confirm);
        assert_eq!(
            emu.state().orientation,
            DisplayOrientation::LandscapeButtonsBottom
        );
        assert_eq!(emu.state().selection, 6);
        assert_landscape_footer(&emu, 7, 11);
        let top_row_typeface = row_pixels(&emu, 0);

        press(&mut emu, Button::Next);
        assert_eq!(emu.state().selection, 7);
        assert_landscape_footer(&emu, 8, 11);
        let bottom_row_front_buttons = row_pixels(&emu, 7);

        press(&mut emu, Button::Next);
        assert_eq!(emu.state().selection, 8);
        assert_landscape_footer(&emu, 9, 11);
        let bottom_row_images = row_pixels(&emu, 7);
        assert_ne!(
            bottom_row_images, bottom_row_front_buttons,
            "stepping to row 8 must scroll to reveal Images"
        );

        press(&mut emu, Button::Next);
        assert_eq!(emu.state().selection, 9);
        assert_landscape_footer(&emu, 10, 11);
        let bottom_row_margins = row_pixels(&emu, 7);
        assert_ne!(
            bottom_row_margins, bottom_row_images,
            "stepping to row 9 must scroll to reveal Margins"
        );

        // Key sheet is the last row.
        press(&mut emu, Button::Next);
        assert_eq!(emu.state().selection, 10);
        assert_landscape_footer(&emu, 11, 11);
        let bottom_row_key_sheet = row_pixels(&emu, 7);
        assert_ne!(
            bottom_row_key_sheet, bottom_row_margins,
            "stepping to row 10 must scroll to reveal Key sheet"
        );

        // Wraparound forward (10 -> 0) and backward (0 -> 10).
        press(&mut emu, Button::Next);
        assert_eq!(emu.state().selection, 0);
        assert_landscape_footer(&emu, 1, 11);
        assert_eq!(row_pixels(&emu, 0), top_row_typeface);

        press(&mut emu, Button::Previous);
        assert_eq!(emu.state().selection, 10);
        assert_landscape_footer(&emu, 11, 11);
        assert_eq!(row_pixels(&emu, 7), bottom_row_key_sheet);

        // Move back to Orientation (row 6) -> LandscapeButtonsTop.
        for _ in 0..4 {
            press(&mut emu, Button::Previous);
        }
        assert_eq!(emu.state().selection, 6);
        press(&mut emu, Button::Confirm);
        assert_eq!(
            emu.state().orientation,
            DisplayOrientation::LandscapeButtonsTop
        );
        assert_eq!(emu.state().selection, 6);
        assert_landscape_footer(&emu, 7, 11);

        for row in 7..=10 {
            press(&mut emu, Button::Next);
            assert_eq!(emu.state().selection, row);
            assert_landscape_footer(&emu, usize::from(row) + 1, 11);
        }

        // Wraparound in LandscapeButtonsTop.
        press(&mut emu, Button::Next);
        assert_eq!(emu.state().selection, 0);
        assert_landscape_footer(&emu, 1, 11);
        press(&mut emu, Button::Previous);
        assert_eq!(emu.state().selection, 10);
        assert_landscape_footer(&emu, 11, 11);

        // Rotate back to PortraitButtonsLeft and verify indicator is omitted.
        for _ in 0..4 {
            press(&mut emu, Button::Previous);
        }
        assert_eq!(emu.state().selection, 6);
        press(&mut emu, Button::Confirm);
        assert_eq!(
            emu.state().orientation,
            DisplayOrientation::PortraitButtonsLeft
        );
        assert_eq!(emu.state().selection, 6);
        assert_portrait_footer_empty(&emu);

        press(&mut emu, Button::Next);
        press(&mut emu, Button::Next);
        assert_eq!(emu.state().selection, 8);
        assert_portrait_footer_empty(&emu);
    }
}
