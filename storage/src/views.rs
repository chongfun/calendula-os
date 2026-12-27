//! Shared view-model construction, SD reading page rendering, and display-task
//! plate/sleep request builders.

use crate::card::Card;
use app_core::{
    display_orientation_from_u8, refresh_policy_from_u8, AppView, DisplayOrientation, ReaderSource,
    RefreshPlanner, RenderKind, RenderRequest, StorageCommand, SyncStatus,
};
use core::fmt::Write;
use display::fb::Framebuffer;
use display::font::{draw_text, literata, measure_text, FontFamily, FontStyle};
use embedded_sdmmc::{BlockDevice, Directory, TimeSource};
use fw_common::catalog;
use heapless::String;
use proto::nvm::AppStateRecord;
use reader_cache::layout;
use reader_cache::store::{
    BookLoadStatus, LibraryScanStatus, ReaderFault, ReaderStore, LIBRARY_WINDOW,
};
use ui::{
    app_render::{self, UiRenderModel},
    UiBook, UiLibraryRow, UiLibraryStatus, UiTocItem,
};

/// Decoupled from the 128-entry event/resident caps: the overview reads the
/// full chapter list from the card, so the render window must hold it.
pub const MAX_UI_CHAPTERS: usize = 256;

/// Render `request` into `fb` from RAM.
pub fn render(fb: &mut Framebuffer, request: RenderRequest, sd_library: &ReaderStore) {
    render_inner(fb, request, sd_library, None);
}

/// Render `request` into `fb` from RAM and populate `hit_map` for that frame.
#[cfg(feature = "touch-ui")]
pub fn render_with_hit_map(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    hit_map: &mut ui::hit_map::HitMap,
) {
    render_inner(fb, request, sd_library, Some(hit_map));
}

#[cfg(feature = "touch-ui")]
type HitMapOpt<'a> = Option<&'a mut ui::hit_map::HitMap>;
#[cfg(not(feature = "touch-ui"))]
type HitMapOpt<'a> = Option<&'a mut ()>;

fn render_inner(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    hit_map: HitMapOpt<'_>,
) {
    render_inner_with_cover(fb, request, sd_library, hit_map, None);
}

/// The source hash and byte size of the card book whose cover `request`'s
/// Home shows, or its sleep screen when `sleep`. `None` for any other frame,
/// a book the store cannot name, and while the Images setting hides pictures.
fn cover_book(request: RenderRequest, sleep: bool, sd_library: &ReaderStore) -> Option<(u32, u32)> {
    if request.image_mode != app_core::ImageMode::Display
        || !ReaderSource::from_book_id(request.book_id).is_sd()
    {
        return None;
    }
    let slot = proto::image::cover::CoverSlot::for_frame(
        app_core::is_portrait(request.orientation),
        sleep,
    );
    app_render::cover_rect(request, sleep, slot.box_size())?;
    let source = sd_library.persisted_identity(request.book_id);
    (source != (0, 0)).then_some(source)
}

/// The cache directory of the book `book_id`, whose source hash and byte
/// size are `source`, when the directory's claim names the book. Two books
/// can share the hash and the size, and the claim tells them apart.
#[inline(never)]
fn cover_dir<'v, D, T, const ND: usize, const NF: usize, const NV: usize>(
    root: &'v Directory<'v, D, T, ND, NF, NV>,
    sd_library: &ReaderStore,
    book_id: u32,
    source: (u32, u32),
) -> Option<Directory<'v, D, T, ND, NF, NV>>
where
    D: BlockDevice,
    T: TimeSource,
{
    let key = proto::cache::cache_key_from(source.0);
    let open = |at, locator: &str| {
        reader_cache::files::open_v2_book_dir(
            root,
            &proto::cache::CacheOwner {
                key: key.as_str(),
                root: at,
                locator,
            },
        )
    };
    // The store keeps the place of the book the app holds, whatever row a
    // scan has moved it to. A book it does not hold is read from its catalog
    // record.
    let handle = ReaderStore::selected_book_index(book_id)?;
    let held = sd_library
        .retained_reader_snapshot(handle)
        .filter(|book| book.identity == source);
    if let Some(book) = held {
        return open(book.root, book.path);
    }
    let (at, path, _, _) = crate::book_build::record_location(root, handle, source)?;
    open(at, path.as_str())
}

/// Whether `request`'s Home, or its sleep screen when `sleep`, shows a cover
/// when the card has the book's thumbnail. Reads nothing from the card.
pub fn frame_may_show_cover(request: RenderRequest, sleep: bool, sd_library: &ReaderStore) -> bool {
    cover_book(request, sleep, sd_library).is_some()
}

/// The rows a cover streams through between the card and the frame: eight
/// at the widest cover slot's width, on the stack.
const COVER_BAND_BYTES: usize = proto::image::cover::COVER_MAX_WIDTH.div_ceil(8) as usize * 8;

/// Draws `request`'s frame with the book's cover thumbnail from the card.
/// False when the frame shows no cover, the card has no thumbnail, or a read
/// failed part way: the caller then draws the frame from RAM.
fn render_cover_frame(
    card: &mut impl Card,
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    sleep: bool,
    mut hit_map: HitMapOpt<'_>,
) -> bool {
    let Some(source) = cover_book(request, sleep, sd_library) else {
        return false;
    };
    let slot = proto::image::cover::CoverSlot::for_frame(
        app_core::is_portrait(request.orientation),
        sleep,
    );
    card.with_root(|root| {
        let dir = cover_dir(root, sd_library, request.book_id, source)?;
        crate::cover::with_cover(&dir, source, slot, |file, record| {
            let size = (record.width, record.height);
            let Some(rect) = app_render::cover_rect(request, sleep, size) else {
                return false;
            };
            if sleep {
                render_sleep_with_cover(fb, request, sd_library, Some(size));
            } else {
                render_inner_with_cover(fb, request, sd_library, hit_map.take(), Some(size));
            }
            let mut band = [0u8; COVER_BAND_BYTES];
            crate::cover::blit_cover(file, record, fb, (rect.x, rect.y), &mut band)
        })
    })
    .ok()
    .flatten()
    .unwrap_or(false)
}

/// Draws Home with the book's cover thumbnail from the card, in an SD
/// session of its own. False when it drew no cover, and [`render`] is owed.
pub fn render_home_with_cover(
    card: &mut impl Card,
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
) -> bool {
    render_cover_frame(card, fb, request, sd_library, false, None)
}

/// [`render_home_with_cover`], filling `hit_map` for the frame it draws.
/// The map is untouched when it returns false without drawing.
#[cfg(feature = "touch-ui")]
pub fn render_home_with_cover_and_hit_map(
    card: &mut impl Card,
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    hit_map: &mut ui::hit_map::HitMap,
) -> bool {
    render_cover_frame(card, fb, request, sd_library, false, Some(hit_map))
}

/// Draws the sleep screen, with the book's cover thumbnail when the card has
/// one, read in an SD session of its own.
pub fn render_sleep_from_card(
    card: &mut impl Card,
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
) {
    if !render_cover_frame(card, fb, request, sd_library, true, None) {
        render_sleep(fb, request, sd_library);
    }
}

fn render_inner_with_cover(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    hit_map: HitMapOpt<'_>,
    cover: Option<(u16, u16)>,
) {
    if request.view == AppView::Reading && ReaderSource::from_book_id(request.book_id).is_sd() {
        #[cfg(feature = "touch-ui")]
        if let Some(hit_map) = hit_map {
            render_sd_reading_while_with_hit_map(fb, request, sd_library, || true, hit_map);
            return;
        }
        #[cfg(not(feature = "touch-ui"))]
        let _ = hit_map;
        render_sd_reading_while(fb, request, sd_library, || true);
        return;
    }
    fb.set_frame(app_render::fb_frame(request.orientation));
    let mut library_entries = [UiLibraryRow {
        name: "",
        is_folder: false,
        series: "",
        title_suffix: "",
        title_len: 0,
        volume: "",
        file_name: "",
        open: false,
    }; LIBRARY_WINDOW];
    let mut chapters = [UiTocItem {
        title: "",
        level: 1,
        page: 0,
        has_subsections: false,
        expanded: false,
        is_subsection: false,
        chapter: 0,
    }; MAX_UI_CHAPTERS];
    let mut model = ui_model(request, sd_library, &mut library_entries, &mut chapters);
    model.active_book.cover = cover;
    #[cfg(feature = "touch-ui")]
    if let Some(hit_map) = hit_map {
        app_render::render_request_with_hit_map(fb, request, &model, hit_map);
    } else {
        app_render::render_request(fb, request, &model);
    }
    #[cfg(not(feature = "touch-ui"))]
    app_render::render_request(fb, request, &model);
}

/// The reading page of a card book as [`render`] draws it from RAM, asking
/// `go_on` before each line and stopping part way when it says no. False
/// when it stopped, leaving the frame incomplete. [`render`] draws every
/// such page through here, so a page drawn ahead of a press is the frame
/// the press's own render would draw.
/// That holds because the page reads nothing from `request` beyond the
/// fields of `app_core::ReadingPageKey` (keep that list current when this
/// draw starts reading another field) and nothing else outside the store.
pub fn render_sd_reading_while(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    go_on: impl FnMut() -> bool,
) -> bool {
    fb.set_frame(app_render::fb_frame(request.orientation));
    fb.clear(true);
    let outcome = draw_sd_reader_page(fb, request, sd_library, go_on);
    finish_sd_reading_overlay(fb, request, sd_library, outcome, None)
}

/// Variant of [`render_sd_reading_while`] that populates `hit_map` when the
/// page finishes without interruption.
#[cfg(feature = "touch-ui")]
pub fn render_sd_reading_while_with_hit_map(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    go_on: impl FnMut() -> bool,
    hit_map: &mut ui::hit_map::HitMap,
) -> bool {
    fb.set_frame(app_render::fb_frame(request.orientation));
    fb.clear(true);
    let outcome = draw_sd_reader_page(fb, request, sd_library, go_on);
    finish_sd_reading_overlay(fb, request, sd_library, outcome, Some(hit_map))
}

fn finish_sd_reading_overlay(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    outcome: SdPageOutcome,
    hit_map: HitMapOpt<'_>,
) -> bool {
    let chapter_title = sd_chapter_title(request, sd_library);
    #[cfg(feature = "touch-ui")]
    {
        if request.input_model == app_core::UiInputModel::TouchFirst {
            return match outcome {
                SdPageOutcome::Plate | SdPageOutcome::Error => {
                    if let Some(hit_map) = hit_map {
                        *hit_map =
                            ui::hit_map::HitMap::empty_plate(request.orientation, request.view);
                    }
                    true
                }
                SdPageOutcome::Page => {
                    let hub = sd_reading_hub_model(request, sd_library);
                    if let Some(hit_map) = hit_map {
                        app_render::render_reading_overlay_with_model_and_hit_map(
                            fb, request, &hub, hit_map,
                        );
                    } else {
                        app_render::render_reading_overlay_with_model(fb, request, &hub);
                    }
                    true
                }
                SdPageOutcome::Interrupted => {
                    if let Some(hit_map) = hit_map {
                        *hit_map = ui::hit_map::HitMap::EMPTY;
                    }
                    false
                }
            };
        }
        match outcome {
            SdPageOutcome::Plate => {
                app_render::render_reading_sheet_overlay(fb, request, chapter_title);
                if let Some(hit_map) = hit_map {
                    *hit_map = ui::hit_map::HitMap::empty_plate(request.orientation, request.view);
                }
                true
            }
            SdPageOutcome::Page | SdPageOutcome::Error => {
                if let Some(hit_map) = hit_map {
                    app_render::render_reading_sheet_overlay_with_hit_map(
                        fb,
                        request,
                        chapter_title,
                        hit_map,
                    );
                } else {
                    app_render::render_reading_sheet_overlay(fb, request, chapter_title);
                }
                true
            }
            SdPageOutcome::Interrupted => {
                app_render::render_reading_sheet_overlay(fb, request, chapter_title);
                if let Some(hit_map) = hit_map {
                    *hit_map = ui::hit_map::HitMap::EMPTY;
                }
                false
            }
        }
    }
    #[cfg(not(feature = "touch-ui"))]
    {
        let _ = hit_map;
        app_render::render_reading_sheet_overlay(fb, request, chapter_title);
        outcome != SdPageOutcome::Interrupted
    }
}

/// Whether `request`'s page can be drawn ahead of the press that will ask
/// for it: a reading page of the loaded card book whose page is resident
/// in the store, laid out as the request says. A page set in the SD face
/// is drawn from the card ([`render_reader_from_root_while`]) and any
/// other from RAM. A page with images is left to its own render.
pub fn page_can_be_staged(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    let Some(index) = sd_library.loaded_reader_row(request.book_id) else {
        return false;
    };
    request.view == AppView::Reading
        && request.reading_overlay.is_none()
        && sd_library.covers_global_page(index, request.page)
        && reading_buffer_ready(request, sd_library)
        && !reader_page_has_images(request, sd_library)
}

/// Whether `request` shows the sample of a type choice above the Type sheet
/// in place of the book's page.
fn shows_type_sample(request: RenderRequest) -> bool {
    #[cfg(feature = "touch-ui")]
    {
        request.view == AppView::Reading
            && request.input_model == app_core::UiInputModel::TouchFirst
            && request.reading_overlay.is_touch_type_sheet()
            && request.touch_reading_hub.type_sample()
    }
    #[cfg(not(feature = "touch-ui"))]
    {
        let _ = request;
        false
    }
}

/// Whether `request` renders in a custom font read from the SD card.
pub fn custom_face_on_card(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    request.view == AppView::Reading
        && !shows_type_sample(request)
        && request.font_family == FontFamily::Custom
        && sd_library.custom_font_available()
}

/// Whether `request` previews the SD-card custom typeface, in portrait
/// BezelKeys Settings or in the sample above the Type sheet.
pub fn settings_custom_preview_on_card(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    #[cfg(feature = "touch-ui")]
    let shows_settings_preview = request.input_model != app_core::UiInputModel::TouchFirst;
    #[cfg(not(feature = "touch-ui"))]
    let shows_settings_preview = true;
    let shows_settings_preview = shows_settings_preview
        && request.view == AppView::Settings
        && app_core::is_portrait(request.orientation);
    (shows_settings_preview || shows_type_sample(request))
        && request.font_family == FontFamily::Custom
        && !display::font::builtin_custom_available()
        && request.font_pack < sd_library.font_pack_count()
}

/// Whether a render of `request` draws from the card, inside an SD session:
/// a reading page set in a custom face read from the card, or one whose
/// blocks include images. Every other render draws from RAM ([`render`]).
pub fn reader_reads_card(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    custom_face_on_card(request, sd_library) || reader_page_has_images(request, sd_library)
}

/// Whether the frame `request` asks for shows an image: a resident reading
/// page of a book with images, whose blocks include an image or a line with
/// images inside it. Reads nothing from the card.
pub fn reader_page_has_images(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    resident_image_page(request, sd_library)
        .is_some_and(|page| ui::reading::page_has_images(sd_library, page))
}

/// Whether the frame `request` asks for shows a picture: an image block,
/// which takes the full refresh. An image inside a line is a symbol or an
/// initial, too small to show the ghosting a picture does.
pub fn reader_page_has_pictures(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    resident_image_page(request, sd_library)
        .is_some_and(|page| ui::reading::page_has_image_blocks(sd_library, page))
}

/// The page `request` asks for, when it is a resident reading page of a
/// book with images.
fn resident_image_page(
    request: RenderRequest,
    sd_library: &ReaderStore,
) -> Option<proto::cache::PageRecord> {
    (request.view == AppView::Reading
        && !shows_type_sample(request)
        && ReaderSource::from_book_id(request.book_id).is_sd()
        && request.image_mode == app_core::ImageMode::Display
        && sd_library.book_has_images()
        && sd_library.reader_status() == BookLoadStatus::Ready
        && reading_buffer_ready(request, sd_library))
    .then(|| layout::ReaderPagePlan::new(sd_library, request.page).page())
}

/// The reading page `draw_sd_reader_page_with` will actually draw from the
/// store's text buffer for `request`. `None` for non-reading views, type
/// samples, loading plates, terminal errors, or while `text` holds the TOC.
#[cfg(feature = "outline-fonts")]
fn drawable_reading_page(
    request: RenderRequest,
    sd_library: &ReaderStore,
) -> Option<proto::cache::PageRecord> {
    if request.view != AppView::Reading
        || !ReaderSource::from_book_id(request.book_id).is_sd()
        || shows_type_sample(request)
        || sd_library.text_holds_toc()
    {
        return None;
    }
    #[cfg(feature = "touch-ui")]
    if request.input_model == app_core::UiInputModel::TouchFirst
        && request.touch_reading_hub.relayout_pending()
    {
        return (sd_library.loaded_reader_handle()
            == ReaderStore::selected_book_index(request.book_id)
            && sd_library.reader_status() == BookLoadStatus::Ready
            && sd_library.page_count() > 0
            && sd_library.holds_global_page(request.page))
        .then(|| layout::ReaderPagePlan::new(sd_library, request.page).page());
    }
    if loading_plate_due(request, sd_library) {
        return None;
    }
    #[cfg(feature = "touch-ui")]
    if reader_shows_terminal_error(request, sd_library) {
        return None;
    }
    if sd_library.reader_status() != BookLoadStatus::Ready {
        return None;
    }
    Some(layout::ReaderPagePlan::new(sd_library, request.page).page())
}

/// Makes the letters of the page or the type sample `request` asks for ready,
/// when it is set in a TTF or OTF family. Call it before the render, outside an
/// SD session.
#[cfg(feature = "outline-fonts")]
pub fn prepare_letters(
    card: &mut impl crate::card::Card,
    request: RenderRequest,
    sd_library: &ReaderStore,
    metrics: &mut crate::custom_font::MetricCache,
) {
    if let Some(page) = drawable_reading_page(request, sd_library) {
        crate::outline_fonts::prepare_page(card, sd_library, metrics, page);
    } else if settings_custom_preview_on_card(request, sd_library) {
        if let Some((settings, _, text)) = preview_passage(request) {
            crate::outline_fonts::prepare_sample(card, sd_library, metrics, settings, text);
        }
    }
}

/// Renders a reading page from inside an SD session: its pictures stream
/// from the book's pack through `band` (an empty band draws their
/// placeholders), and with `custom` its text is drawn in the custom face,
/// falling back to the built-in one when the face cannot draw a line.
// One argument over the limit: caller-supplied framebuffer, store, font caches,
// open SD root, scratch band, and clock belong to distinct owners in display_task.
#[expect(clippy::too_many_arguments)] // Framebuffer, request, store, fonts, root dir, band buffer, custom flag, and clock.
pub fn render_reader_from_root<D, T, const ND: usize, const NF: usize, const NV: usize>(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: crate::custom_font::FontCaches<'_>,
    root: &Directory<'_, D, T, ND, NF, NV>,
    band: &mut [u8],
    custom: bool,
    clock_us: fn() -> u64,
) where
    D: BlockDevice,
    T: TimeSource,
{
    render_reader_from_root_inner(
        fb,
        request,
        sd_library,
        fonts,
        root,
        band,
        custom,
        clock_us,
        &mut || true,
        false,
        None,
    );
}

/// [`render_reader_from_root`] for a page drawn ahead of its press: `go_on`
/// is asked before each line and each glyph read. False when it said no or
/// the SD face could not draw the page, leaving the frame incomplete. A
/// frame it finishes is the one the press's own render draws.
#[expect(clippy::too_many_arguments)] // Same borrow set as render_reader_from_root plus cooperative cancellation predicate.
pub fn render_reader_from_root_while<D, T, const ND: usize, const NF: usize, const NV: usize>(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: crate::custom_font::FontCaches<'_>,
    root: &Directory<'_, D, T, ND, NF, NV>,
    band: &mut [u8],
    custom: bool,
    clock_us: fn() -> u64,
    mut go_on: impl FnMut() -> bool,
) -> bool
where
    D: BlockDevice,
    T: TimeSource,
{
    render_reader_from_root_inner(
        fb, request, sd_library, fonts, root, band, custom, clock_us, &mut go_on, true, None,
    )
}

/// Variant of [`render_reader_from_root`] that populates `hit_map`.
#[cfg(feature = "touch-ui")]
#[expect(clippy::too_many_arguments)] // Same borrow set as render_reader_from_root plus touch hit-map sink.
pub fn render_reader_from_root_with_hit_map<
    D,
    T,
    const ND: usize,
    const NF: usize,
    const NV: usize,
>(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: crate::custom_font::FontCaches<'_>,
    root: &Directory<'_, D, T, ND, NF, NV>,
    band: &mut [u8],
    custom: bool,
    clock_us: fn() -> u64,
    hit_map: &mut ui::hit_map::HitMap,
) where
    D: BlockDevice,
    T: TimeSource,
{
    render_reader_from_root_inner(
        fb,
        request,
        sd_library,
        fonts,
        root,
        band,
        custom,
        clock_us,
        &mut || true,
        false,
        Some(hit_map),
    );
}

/// False when `go_on` stopped the page body part way, or when `ahead` is
/// set and the SD face failed. A page drawn ahead is not worth keeping in
/// the fallback face, which the press's render may have no need of.
#[expect(clippy::too_many_arguments)] // Shared internal renderer carrying all entry points' borrow set and optional hit map.
fn render_reader_from_root_inner<D, T, const ND: usize, const NF: usize, const NV: usize>(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: crate::custom_font::FontCaches<'_>,
    root: &Directory<'_, D, T, ND, NF, NV>,
    band: &mut [u8],
    custom: bool,
    clock_us: fn() -> u64,
    go_on: &mut dyn FnMut() -> bool,
    ahead: bool,
    hit_map: HitMapOpt<'_>,
) -> bool
where
    D: BlockDevice,
    T: TimeSource,
{
    use crate::custom_font::DrawOutcome;
    fb.set_frame(app_render::fb_frame(request.orientation));
    fb.clear(true);
    let outcome = draw_sd_reader_page_with(fb, request, sd_library, |fb, page| {
        let mut finished = true;
        crate::page_images::draw_page(
            root,
            sd_library,
            request.book_id,
            page,
            band,
            clock_us,
            |draw_image| {
                let drawn = match fonts.glyphs {
                    Some(glyphs) if custom => crate::custom_font::draw_reading_page_body(
                        root,
                        fb,
                        sd_library,
                        fonts.metrics,
                        glyphs,
                        page,
                        &mut *go_on,
                        |fb, image| draw_image(fb, image),
                    ),
                    _ => DrawOutcome::Failed,
                };
                match drawn {
                    DrawOutcome::Complete => {}
                    DrawOutcome::Aborted => finished = false,
                    DrawOutcome::Failed if ahead && custom => finished = false,
                    DrawOutcome::Failed => {
                        if custom {
                            // The custom pass can fail after drawing some
                            // lines, and the fallback draws every line, so
                            // it starts on a clean frame.
                            fb.clear(true);
                        }
                        finished = ui::reading::draw_reading_page_body_while(
                            fb,
                            sd_library,
                            page,
                            |fb, image| draw_image(fb, image),
                            &mut *go_on,
                        );
                    }
                }
            },
        );
        finished
    });
    finish_sd_reading_overlay(fb, request, sd_library, outcome, hit_map)
}

/// The type, place and text of the portrait Settings preview or the Type
/// sheet's sample.
fn preview_passage(
    request: RenderRequest,
) -> Option<(
    display::font::TypeSettings,
    ui::render::SettingsPreviewBounds,
    &'static str,
)> {
    #[cfg(feature = "touch-ui")]
    if shows_type_sample(request) {
        return Some((
            request.type_settings(),
            app_render::type_sample_bounds(request),
            app_render::TYPE_SAMPLE_TEXT,
        ));
    }
    let bounds = ui::render::settings_preview_bounds(
        app_render::ui_orientation(request.orientation),
        request.frontlight_available,
    )?;
    let settings = ui::render::settings_preview_type(request);
    Some((settings, bounds, ui::render::SETTINGS_PREVIEW_TEXT))
}

/// Replace the portrait Settings preview or the Type sheet's sample with the
/// SD pack's face when available, restoring the built-in fallback if drawing
/// fails after clearing the preview region.
pub fn overlay_settings_custom_preview_from_root<
    D,
    T,
    const ND: usize,
    const NF: usize,
    const NV: usize,
>(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    font_metrics: &mut crate::custom_font::MetricCache,
    font_glyphs: &mut crate::custom_font::GlyphCache,
    root: &Directory<'_, D, T, ND, NF, NV>,
) where
    D: BlockDevice,
    T: TimeSource,
{
    if !settings_custom_preview_on_card(request, sd_library) {
        return;
    }
    fb.set_frame(app_render::fb_frame(request.orientation));
    let Some((settings, bounds, text)) = preview_passage(request) else {
        return;
    };
    if crate::custom_font::draw_settings_preview(
        root,
        fb,
        sd_library,
        font_metrics,
        font_glyphs,
        settings,
        bounds,
        text,
    ) == crate::custom_font::CustomPreviewOutcome::FailedAfterClear
    {
        ui::render::clear_settings_preview_area(fb, bounds);
        #[cfg(feature = "touch-ui")]
        if shows_type_sample(request) {
            app_render::draw_type_sample(fb, request);
            return;
        }
        let _ = ui::render::draw_settings_preview_builtin(fb, bounds, settings);
    }
}

pub fn render_sleep(fb: &mut Framebuffer, request: RenderRequest, sd_library: &ReaderStore) {
    render_sleep_with_cover(fb, request, sd_library, None);
}

fn render_sleep_with_cover(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    cover: Option<(u16, u16)>,
) {
    let mut library_entries = [UiLibraryRow {
        name: "",
        is_folder: false,
        series: "",
        title_suffix: "",
        title_len: 0,
        volume: "",
        file_name: "",
        open: false,
    }; LIBRARY_WINDOW];
    let mut chapters = [UiTocItem {
        title: "",
        level: 1,
        page: 0,
        has_subsections: false,
        expanded: false,
        is_subsection: false,
        chapter: 0,
    }; MAX_UI_CHAPTERS];
    let mut model = ui_model(request, sd_library, &mut library_entries, &mut chapters);
    model.active_book.cover = cover;
    app_render::render_sleep(fb, request, &model);
}

pub fn render_sleep_blank(fb: &mut Framebuffer) {
    // Landscape, not Native: the X4 scans its rows bottom up, which only the
    // reader frames fold in, so a Native frame lands upside down there. On
    // the X3 the two are the same.
    fb.set_frame(display::fb::FbFrame::Landscape);
    fb.clear(true);
    draw_text_centered_truncated_local(
        fb,
        literata(FontStyle::Regular),
        "CalendulaOS",
        0,
        display::WIDTH as i16,
        display::HEIGHT as i16 / 2,
    );
}

pub fn ui_model<'a>(
    request: RenderRequest,
    sd_library: &'a ReaderStore,
    library_entries: &'a mut [UiLibraryRow<'a>; LIBRARY_WINDOW],
    chapters: &'a mut [UiTocItem<'a>; MAX_UI_CHAPTERS],
) -> UiRenderModel<'a> {
    // The resident page of the folder the reader is in: `library_entries[i]`
    // is row `window_start + i`, the folder's books followed by its folders.
    // The firmware refills this page from the card before each Library
    // render.
    let window = sd_library.folder_rows();
    let window_start = sd_library.folder_start();
    let library_count = window.len().min(library_entries.len());
    for (i, row) in window.iter().take(library_count).enumerate() {
        library_entries[i] = UiLibraryRow {
            name: if row.is_dir {
                row.name.as_str()
            } else {
                row.display_label.as_str()
            },
            is_folder: row.is_dir,
            series: row.series.as_str(),
            title_suffix: row.title_suffix.as_str(),
            title_len: row.title_len,
            volume: row.volume.as_str(),
            file_name: if row.is_dir { "" } else { row.name.as_str() },
            open: sd_library.folder_row_is_reading_book(row, request.book_id),
        };
    }
    let (chapter_count, chapters_window_start, chapters_total) =
        fill_chapters(chapters, request, sd_library);

    let fallback_book = catalog::active_book(request.book_id);
    let (title, author) =
        sd_library.active_book_labels(request.book_id, fallback_book.title, fallback_book.author);

    // The firmware-resolved current-chapter title, shown only for the book it
    // was resolved for -- so a colophon never names another book's chapter.
    // Keyed on source identity (not the loaded book) so it survives boot
    // restore, where the title is read before the book is opened.
    let chapter_title = sd_chapter_title(request, sd_library);

    UiRenderModel {
        active_book: UiBook {
            title,
            author,
            progress_permille: book_progress_permille(request),
            cover: None,
        },
        library_status: ui_library_status(sd_library.status)
            .while_relisting(sd_library.title_fallback_pending()),
        library_entries: &library_entries[..library_count],
        library_folder: sd_library.browse().path().file_name().unwrap_or(""),
        library_window_start: window_start as u16,
        chapters: &chapters[..chapter_count],
        chapters_window_start: chapters_window_start as u16,
        chapters_total: chapters_total.min(u16::MAX as usize) as u16,
        chapter_subsections: sd_library.chapter_subsections(),
        chapter_title,
        custom_font_name: sd_library.font_pack_name(request.font_pack),
    }
}

/// Fill the UI chapter rows and return `(resident_len, window_start, total)`
/// — the Contents page draws absolute indices out of this resident window.
fn fill_chapters<'a>(
    chapters: &mut [UiTocItem<'a>; MAX_UI_CHAPTERS],
    request: RenderRequest,
    sd_library: &'a ReaderStore,
) -> (usize, usize, usize) {
    // The on-disk chapter list, windowed from the card into the section
    // buffer while the overview is open: row `i` is absolute chapter
    // `window_start + i`.
    if ReaderSource::from_book_id(request.book_id).is_sd() && sd_library.text_holds_toc() {
        let total = sd_library.overview_chapter_count();
        let window_start = sd_library.toc_window_start();

        // Calculate visible items across the complete logical TOC
        let mut visible_total = 0usize;
        let mut selected_visible = 0usize;
        let mut expanded_parent_visible = None;
        let mut expanded_children = 0usize;
        let mut current_parent = None;
        let selection = request.selection as usize;
        for c in 0..total {
            let is_sub = sd_library.is_chapter_subsection(c);
            if !is_sub {
                current_parent = Some(c as u16);
            }
            let is_vis = !is_sub
                || (request.chapters_expanded.is_some()
                    && request.chapters_expanded == current_parent);
            if is_vis {
                if request.chapters_expanded == Some(c as u16) && !is_sub {
                    expanded_parent_visible = Some(visible_total);
                } else if expanded_parent_visible.is_some()
                    && current_parent == request.chapters_expanded
                {
                    expanded_children += 1;
                }
                if c <= selection {
                    selected_visible = visible_total;
                }
                visible_total += 1;
            }
        }

        let portrait = app_core::is_portrait(request.orientation);
        let selected = selected_visible.min(visible_total.saturating_sub(1));
        let expanded_branch = expanded_parent_visible.map(|parent| (parent, expanded_children));
        #[cfg(feature = "touch-ui")]
        let (start_visible, max_rows) = if request.input_model == app_core::UiInputModel::TouchFirst
        {
            let rows = app_core::touch_toc_visible_rows(portrait);
            (
                app_core::clamp_page_start(
                    usize::from(request.touch_viewport_start),
                    visible_total,
                    rows,
                ),
                rows,
            )
        } else {
            app_core::bezel_toc_viewport(
                selected,
                visible_total,
                ui::render::toc_visible_rows(portrait),
                expanded_branch,
            )
        };
        #[cfg(not(feature = "touch-ui"))]
        let (start_visible, max_rows) = app_core::bezel_toc_viewport(
            selected,
            visible_total,
            ui::render::toc_visible_rows(portrait),
            expanded_branch,
        );
        let end_visible = (start_visible + max_rows).min(visible_total);

        // Find visible row range c_first..=c_last
        let mut current_visible = 0usize;
        let mut current_parent = None;
        let mut c_first = request.selection as usize;
        let mut c_last = request.selection as usize;
        let mut found_first = false;
        for c in 0..total {
            let is_sub = sd_library.is_chapter_subsection(c);
            if !is_sub {
                current_parent = Some(c as u16);
            }
            let is_vis = !is_sub
                || (request.chapters_expanded.is_some()
                    && request.chapters_expanded == current_parent);
            if is_vis {
                if current_visible >= start_visible && current_visible < end_visible {
                    if !found_first {
                        c_first = c;
                        found_first = true;
                    }
                    c_last = c;
                }
                current_visible += 1;
            }
        }

        // If the store holds a sparse viewport, every visible row is an
        // exact record even though its neighbors may be hundreds apart.
        if sd_library.toc_is_sparse() {
            let indices = sd_library.toc_sparse_indices();
            let count = indices.len().min(chapters.len());
            for (offset, &chapter) in indices.iter().take(count).enumerate() {
                let index = chapter as usize;
                let is_subsection = sd_library.is_chapter_subsection(index);
                let has_subsections = sd_library.chapter_has_subsections(index);
                let level = if is_subsection {
                    sd_library.overview_level_at(index).max(2)
                } else {
                    1
                };
                let expanded = if is_subsection {
                    sd_library
                        .find_parent_chapter(index)
                        .is_some_and(|parent| request.chapters_expanded == Some(parent as u16))
                } else {
                    request.chapters_expanded == Some(chapter)
                };
                chapters[offset] = UiTocItem {
                    title: sd_library.overview_title_at(index),
                    level,
                    page: sd_library.overview_row_page(index),
                    has_subsections,
                    expanded,
                    is_subsection,
                    chapter,
                };
            }
            return (count, indices.first().copied().unwrap_or(0) as usize, total);
        }

        // If all visible rows fit in a contiguous window starting at window_start:
        if c_last.saturating_sub(c_first) < chapters.len()
            && c_first >= window_start
            && c_last < window_start + chapters.len()
        {
            let count = total.saturating_sub(window_start).min(chapters.len());
            for (offset, item) in chapters.iter_mut().take(count).enumerate() {
                let index = window_start + offset;
                let is_subsection = sd_library.is_chapter_subsection(index);
                let has_subsections = sd_library.chapter_has_subsections(index);
                let level = if is_subsection {
                    match sd_library.overview_level_at(index) {
                        lvl if lvl > 1 => lvl,
                        _ => 2,
                    }
                } else {
                    1
                };
                let expanded = if is_subsection {
                    if let Some(parent) = sd_library.find_parent_chapter(index) {
                        request.chapters_expanded == Some(parent as u16)
                    } else {
                        false
                    }
                } else {
                    request.chapters_expanded == Some(index as u16)
                };
                *item = UiTocItem {
                    title: sd_library.overview_title_at(index),
                    level,
                    page: sd_library.overview_row_page(index),
                    has_subsections,
                    expanded,
                    is_subsection,
                    chapter: index as u16,
                };
            }
            return (count, window_start, total);
        }

        // Visible neighbors span > chapters.len() or lie outside window_start:
        // Populate chapters directly with the visible items for the viewport.
        let mut out_idx = 0;
        let mut current_visible = 0usize;
        let mut current_parent = None;
        for c in 0..total {
            let is_sub = sd_library.is_chapter_subsection(c);
            if !is_sub {
                current_parent = Some(c as u16);
            }
            let is_vis = !is_sub
                || (request.chapters_expanded.is_some()
                    && request.chapters_expanded == current_parent);
            if is_vis {
                if current_visible >= start_visible
                    && current_visible < end_visible
                    && out_idx < chapters.len()
                {
                    let is_subsection = is_sub;
                    let has_subsections = sd_library.chapter_has_subsections(c);
                    let level = if is_subsection {
                        match sd_library.overview_level_at(c) {
                            lvl if lvl > 1 => lvl,
                            _ => 2,
                        }
                    } else {
                        1
                    };
                    let expanded = if is_subsection {
                        if let Some(parent) = sd_library.find_parent_chapter(c) {
                            request.chapters_expanded == Some(parent as u16)
                        } else {
                            false
                        }
                    } else {
                        request.chapters_expanded == Some(c as u16)
                    };
                    chapters[out_idx] = UiTocItem {
                        title: sd_library.overview_title_at(c),
                        level,
                        page: sd_library.overview_row_page(c),
                        has_subsections,
                        expanded,
                        is_subsection,
                        chapter: c as u16,
                    };
                    out_idx += 1;
                }
                current_visible += 1;
            }
        }
        return (out_idx, c_first, total);
    }
    if ReaderSource::from_book_id(request.book_id).is_sd() && sd_library.toc_count() > 0 {
        let count = sd_library.toc_count().min(chapters.len());
        for (index, item) in chapters.iter_mut().take(count).enumerate() {
            if let Some(toc_item) = sd_library.toc_item(index) {
                let is_subsection = sd_library.is_chapter_subsection(index);
                let has_subsections = sd_library.chapter_has_subsections(index);
                let level = if is_subsection {
                    if toc_item.level > 1 {
                        toc_item.level
                    } else {
                        2
                    }
                } else {
                    1
                };
                let expanded = if is_subsection {
                    if let Some(parent) = sd_library.find_parent_chapter(index) {
                        request.chapters_expanded == Some(parent as u16)
                    } else {
                        false
                    }
                } else {
                    request.chapters_expanded == Some(index as u16)
                };
                *item = UiTocItem {
                    title: toc_item.title,
                    level,
                    page: toc_item.page,
                    has_subsections,
                    expanded,
                    is_subsection,
                    chapter: index as u16,
                };
            }
        }
        return (count, 0, count);
    }
    if ReaderSource::from_book_id(request.book_id).is_sd() {
        let count = sd_library
            .chapter_count_for_ui()
            .max(1)
            .min(chapters.len() as u16) as usize;
        for (index, item) in chapters.iter_mut().take(count).enumerate() {
            // Empty titles render as numbered chapters in the contents view.
            *item = UiTocItem {
                title: "",
                level: 1,
                page: 0,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: index as u16,
            };
        }
        return (count, 0, count);
    }

    let count = (catalog::chapter_count() as usize).min(chapters.len());
    for (index, item) in chapters.iter_mut().take(count).enumerate() {
        if let Some(chapter) = catalog::chapter_at(index) {
            *item = UiTocItem {
                title: chapter.title,
                level: 1,
                page: 0,
                has_subsections: false,
                expanded: false,
                is_subsection: false,
                chapter: index as u16,
            };
        }
    }
    (count, 0, count)
}

fn ui_library_status(status: LibraryScanStatus) -> UiLibraryStatus {
    match status {
        LibraryScanStatus::NotScanned => UiLibraryStatus::NotScanned,
        LibraryScanStatus::Scanning => UiLibraryStatus::Scanning,
        LibraryScanStatus::Ready => UiLibraryStatus::Ready,
        LibraryScanStatus::Empty => UiLibraryStatus::Empty,
        LibraryScanStatus::Error => UiLibraryStatus::Error,
    }
}

/// Whether the store holds the page `request` asks for, laid out as the
/// request wants it.
fn reading_buffer_ready(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    reading_layout_ready(request, sd_library)
        && sd_library.page_count() > 0
        && sd_library.holds_global_page(request.page)
}

/// Whether the store holds the book `request` reads, laid out as the
/// request wants it, whichever of its sections is resident.
fn reading_layout_ready(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    let layout_current = sd_library.type_settings() == request.type_settings();
    layout_current
        && sd_library.portrait() == app_core::is_portrait(request.orientation)
        && sd_library.loaded_reader_handle() == ReaderStore::selected_book_index(request.book_id)
        && !sd_library.text_holds_toc()
}

#[cfg(feature = "touch-ui")]
fn sd_reading_hub_model<'a>(
    request: RenderRequest,
    sd_library: &'a ReaderStore,
) -> app_render::ReadingHubModel<'a> {
    let fallback = catalog::active_book(request.book_id);
    let (book_title, _) =
        sd_library.active_book_labels(request.book_id, fallback.title, fallback.author);
    let chapter_title = sd_chapter_title(request, sd_library);
    let caps = request.touch_reading_hub;
    let place_pending = caps.place_pending();
    let authoritative_toc = sd_library.toc_total() > 0
        || sd_library.toc_count() > 0
        || !sd_library.book_index_is_partial();
    let chapter_count = (!place_pending && caps.chapter_count_known() && authoritative_toc)
        .then(|| sd_library.chapter_count_for_ui());
    let (page_current, page_total) =
        if !place_pending && request.page_count > 0 && request.page < request.page_count {
            (
                Some(request.page.saturating_add(1)),
                Some(request.page_count),
            )
        } else {
            (None, None)
        };
    app_render::ReadingHubModel {
        book_title,
        chapter_title,
        custom_font_name: sd_library.font_pack_name(request.font_pack),
        chapter_index: request.chapter,
        chapter_count,
        page_current,
        page_total,
        can_prev_chapter: !place_pending && caps.can_prev_chapter(),
        can_next_chapter: !place_pending && caps.can_next_chapter(),
        place_pending,
        build_percent: request.footer_percent,
        chapter_ticks: reading_hub_chapter_ticks(request, sd_library),
    }
}

/// The chapter breaks the reading hub marks on its progress rule for
/// `request`. Empty unless the store holds this book's whole index in the
/// request's layout, because a break's page is exact only then.
#[cfg(feature = "touch-ui")]
pub fn reading_hub_chapter_ticks(
    request: RenderRequest,
    sd_library: &ReaderStore,
) -> ui::chapter_ticks::ChapterTicks {
    use ui::chapter_ticks::ChapterTicks;
    let measured = !request.touch_reading_hub.place_pending()
        && request.page_count > 0
        && request.page < request.page_count;
    let whole_index = sd_library.book_cache_ready()
        && !sd_library.book_index_is_partial()
        && sd_library.chapter_start_ready()
        && reading_layout_ready(request, sd_library)
        && sd_library.advertised_page_count() == request.page_count;
    if !measured || !whole_index {
        return ChapterTicks::NONE;
    }
    ChapterTicks::from_start_pages(sd_library.chapter_break_pages(), request.page_count)
}

/// The title of the chapter being read, or empty when the store's title
/// belongs to another book or the chapter has none.
fn sd_chapter_title(request: RenderRequest, sd_library: &ReaderStore) -> &str {
    if sd_library.current_chapter_source() == sd_library.persisted_identity(request.book_id) {
        sd_library.current_chapter_title()
    } else {
        ""
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SdPageOutcome {
    Plate,
    Error,
    Page,
    Interrupted,
}

/// False when `go_on` stopped the page body part way.
fn draw_sd_reader_page(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    go_on: impl FnMut() -> bool,
) -> SdPageOutcome {
    draw_sd_reader_page_with(fb, request, sd_library, |fb, page| {
        ui::reading::draw_reading_page_body_while(
            fb,
            sd_library,
            page,
            ui::reading::draw_image_placeholder,
            go_on,
        )
    })
}

#[cfg(feature = "touch-ui")]
fn reader_shows_terminal_error(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    request.book_unreadable()
        && sd_library.loaded_reader_handle() == ReaderStore::selected_book_index(request.book_id)
        && (sd_library.reader_status() == BookLoadStatus::Error
            || (sd_library.type_settings().family == FontFamily::Custom
                && !sd_library.custom_font_available()))
}

/// Whether the reading page `request` asks for draws the loading plate:
/// the store does not yet hold it as the request wants it, and a render of
/// the page follows once it does.
fn loading_plate_due(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    if shows_type_sample(request) {
        return false;
    }
    #[cfg(feature = "touch-ui")]
    if reader_shows_terminal_error(request, sd_library) {
        return false;
    }
    let status = sd_library.reader_status();
    !reading_layout_ready(request, sd_library)
        || matches!(status, BookLoadStatus::Empty | BookLoadStatus::Loading)
        // A page outside the resident section, rendered before its section
        // loads, would draw the section's nearest page instead: the plate
        // holds until the load lands, as the storage task's own plate does.
        // A load that failed shows its error instead.
        || (status != BookLoadStatus::Error
            && (sd_library.page_count() == 0 || !sd_library.holds_global_page(request.page)))
}

/// Whether a render of `request` draws a card book's loading plate rather
/// than its page, for the bench: such a frame answers no turn.
pub fn reader_shows_plate(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    request.view == AppView::Reading
        && ReaderSource::from_book_id(request.book_id).is_sd()
        && loading_plate_due(request, sd_library)
}

/// Whether the page `request` asks for, though not resident, sits in a
/// section the loaded book index names: its load reads one section file and
/// lands in tens of milliseconds, so no loading plate is worth flashing for
/// it. The load's own render draws the page.
pub fn reader_section_loads_quickly(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    let Some(index) = sd_library.loaded_reader_row(request.book_id) else {
        return false;
    };
    request.view == AppView::Reading
        && request.reading_overlay.is_none()
        && reading_layout_ready(request, sd_library)
        && sd_library.reader_status() == BookLoadStatus::Ready
        && !sd_library.holds_global_page(request.page)
        && sd_library.section_indexed(index, request.page)
}

/// The reading page: its plate while the page is not ready, else `body`
/// drawing the page's blocks and the footer after it. False when `body`
/// stopped part way, before the footer.
fn draw_sd_reader_page_with(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    body: impl FnOnce(&mut Framebuffer, proto::cache::PageRecord) -> bool,
) -> SdPageOutcome {
    #[cfg(feature = "touch-ui")]
    if shows_type_sample(request) {
        app_render::draw_type_sample(fb, request);
        return SdPageOutcome::Page;
    }
    #[cfg(feature = "touch-ui")]
    if request.input_model == app_core::UiInputModel::TouchFirst
        && request.touch_reading_hub.relayout_pending()
    {
        if sd_library.loaded_reader_handle() == ReaderStore::selected_book_index(request.book_id)
            && sd_library.reader_status() == BookLoadStatus::Ready
            && sd_library.page_count() > 0
            && sd_library.holds_global_page(request.page)
        {
            let plan = layout::ReaderPagePlan::new(sd_library, request.page);
            let page_count = plan.page_count().max(1);
            if !body(fb, plan.page()) {
                return SdPageOutcome::Interrupted;
            }
            draw_reader_footer(fb, request, sd_library, page_count);
            app_render::draw_type_relayout_notice(fb);
        } else {
            // The departed page is gone, so this is an ordinary loading plate.
            draw_sd_reader_loading(fb, request, sd_library);
        }
        return SdPageOutcome::Plate;
    }
    if loading_plate_due(request, sd_library) {
        draw_sd_reader_loading(fb, request, sd_library);
        return SdPageOutcome::Plate;
    }
    #[cfg(feature = "touch-ui")]
    if reader_shows_terminal_error(request, sd_library) {
        draw_sd_reader_error(fb, request, sd_library);
        return SdPageOutcome::Error;
    }
    match sd_library.reader_status() {
        BookLoadStatus::Error => {
            draw_sd_reader_error(fb, request, sd_library);
            SdPageOutcome::Error
        }
        _ => {
            let plan = layout::ReaderPagePlan::new(sd_library, request.page);
            let page_count = plan.page_count().max(1);
            if !body(fb, plan.page()) {
                return SdPageOutcome::Interrupted;
            }
            draw_reader_footer(fb, request, sd_library, page_count);
            SdPageOutcome::Page
        }
    }
}

/// The reading page is full bleed; its only resident furniture is the
/// page-in-chapter counter, set in the 16px apparatus size.
fn draw_reader_footer(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    page_count: u32,
) {
    // Page within the chapter (spine item), aggregated across its cache
    // sections. Falls back to the current section, then the whole book, when
    // no book index is loaded to aggregate from.
    let (chapter_current, chapter_total) = sd_library
        .chapter_page_position(request.page)
        .unwrap_or_else(|| {
            let total = if sd_library.current_section_page_count > 0 {
                sd_library.current_section_page_count as u32
            } else {
                page_count
            }
            .max(1);
            let current = if sd_library.current_section_page_count > 0 {
                request
                    .page
                    .saturating_sub(sd_library.current_section_start_page)
                    .saturating_add(1)
            } else {
                request.page.saturating_add(1)
            }
            .min(total);
            (current, total)
        });

    let mut label = String::<32>::new();
    let _ = write!(label, "{}/{}", chapter_current, chapter_total);
    ui::reading::draw_reading_page_counter_with_progress(
        fb,
        label.as_str(),
        request.orientation == DisplayOrientation::LandscapeButtonsTop,
        request.footer_percent,
    );
}

fn draw_sd_reader_loading(fb: &mut Framebuffer, request: RenderRequest, sd_library: &ReaderStore) {
    let title_font = literata(FontStyle::Bold);
    let author_font = literata(FontStyle::Italic);
    let fallback = catalog::active_book(request.book_id);
    let (title, author) =
        sd_library.active_book_labels(request.book_id, fallback.title, fallback.author);

    // Vertically center title + author block within the reader page region
    // (frame-relative, so the X3's taller page and the portrait hold both
    // carry the plate to their own middle).
    let left = 8;
    let right = fb.frame_width() as i16 - 8;
    let title_y = fb.frame_height() as i16 / 2 - 8;
    let author_y = title_y + 36;
    draw_text_centered_truncated_local(fb, title_font, title, left, right, title_y);
    if !author.is_empty() {
        draw_text_centered_truncated_local(fb, author_font, author, left, right, author_y);
    }
}

fn draw_sd_reader_error(fb: &mut Framebuffer, request: RenderRequest, sd_library: &ReaderStore) {
    let title_font = literata(FontStyle::Bold);
    let body_font = literata(FontStyle::Regular);
    let fallback = catalog::active_book(request.book_id);
    let (title, _) = sd_library.active_book_labels(request.book_id, fallback.title, "");

    let left = 8;
    let right = fb.frame_width() as i16 - 8;
    let title_y = fb.frame_height() as i16 / 2 - 16;
    let message_y = title_y + 40;
    draw_text_centered_truncated_local(fb, title_font, title, left, right, title_y);
    let (message, next_step) = reader_fault_message(sd_library.reader_fault());
    draw_text_centered_truncated_local(fb, body_font, message, left, right, message_y);
    if let Some(next_step) = next_step {
        let next_y = message_y + i16::from(body_font.line_height);
        draw_text_centered_truncated_local(fb, body_font, next_step, left, right, next_y);
    }
}

/// What the reading screen says about a book that did not open: what went
/// wrong, then a next step when there is one. Each part fits on one line
/// in portrait on both boards.
fn reader_fault_message(fault: ReaderFault) -> (&'static str, Option<&'static str>) {
    match fault {
        ReaderFault::Unknown => ("Can't open this book.", None),
        ReaderFault::Damaged => (
            "This book's file is damaged.",
            Some("Copy it to the card again."),
        ),
        ReaderFault::Unsupported => ("This book's format isn't supported.", None),
        ReaderFault::TooLarge => ("This book is too large to open.", None),
        ReaderFault::NoText => ("This book has no text to show.", None),
        ReaderFault::Missing => ("Can't find this book on the card.", None),
        ReaderFault::Card => (
            "There was a problem with the card.",
            Some("Try opening the book again."),
        ),
    }
}

fn draw_text_centered_truncated_local(
    fb: &mut Framebuffer,
    font: &'static display::font::BitmapFont,
    text: &str,
    left: i16,
    right: i16,
    y: i16,
) {
    let max_width = (right - left).max(0);
    if max_width == 0 {
        return;
    }
    let width = measure_text(font, text) as i16;
    if width <= max_width {
        draw_text(fb, font, text, left + (max_width - width) / 2, y, false);
        return;
    }

    let mut end = text.len();
    while end > 0 {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = &text[..end];
        let candidate_width = measure_text(font, candidate) as i16;
        let ellipsis_width = measure_text(font, "...") as i16;
        if candidate_width + ellipsis_width <= max_width {
            let x = left + (max_width - candidate_width - ellipsis_width) / 2;
            draw_text(fb, font, candidate, x, y, false);
            draw_text(fb, font, "...", x + candidate_width, y, false);
            return;
        }
        end = end.saturating_sub(1);
    }
}

/// The Home and sleep progress when the request's page count is 0: a card
/// book not yet measured, or the built-in guide. The guide's chapter count
/// says nothing about a card book, so that reads as unknown.
fn book_progress_permille(request: RenderRequest) -> u16 {
    if ReaderSource::from_book_id(request.book_id).is_sd() {
        return 0;
    }
    let chapters = catalog::chapter_count().max(1) as u32;
    ((request.chapter as u32 * 1000) / chapters.saturating_sub(1).max(1)) as u16
}

/// Build a sleep-screen request and load its book metadata from the card.
/// A pending position outranks saved state; otherwise the book's own position
/// takes precedence over the global record. Returns `None` when no usable
/// record or unambiguous catalog match can be read. Invalid settings use defaults.
pub fn sleep_request_from_saved_state(
    card: &mut impl crate::card::Card,
    library: &mut ReaderStore,
    pending_progress: Option<&AppStateRecord>,
    frontlight_available: bool,
) -> Option<RenderRequest> {
    // A coalesced record is state the card has not seen yet, so it outranks
    // both stored copies; only a record read back from the card has to defer
    // to the book's own position file.
    let (record, unflushed) = match pending_progress {
        Some(&record) => (record, true),
        None => (crate::book_build::load_app_state(card)?, false),
    };
    let index = crate::library_sd::find_index_by_identity(
        card,
        record.source_hash,
        record.source_size,
        record.legacy_source_identity,
    )?;
    crate::library_sd::load_active_entry(card, library, usize::from(index));
    let (chapter, screen) = if unflushed {
        (record.chapter, record.screen)
    } else {
        crate::task::book_position(card, library, index, record)
    };
    crate::book_build::load_chapter_title(card, usize::from(index), chapter, library);
    let page_count =
        crate::book_build::restore_book_page_count(card, usize::from(index), library, &record);
    let typeface =
        display::font::typeface_from_u8(crate::book_build::typeface_of_record(library, &record))
            .unwrap_or((FontFamily::Literata, 0));
    Some(RenderRequest {
        kind: RenderKind::Page,
        // The sleep frame is not queued and answers no press.
        requested_at_ms: 0,
        view: AppView::Home,
        page: screen,
        page_count,
        chapter,
        selection: 0,
        book_id: ReaderSource::sd(index).book_id(),
        orientation: display_orientation_from_u8(record.reading_orientation)
            .unwrap_or(DisplayOrientation::PortraitButtonsLeft),
        front_buttons: app_core::front_buttons_from_u8(record.front_buttons)
            .unwrap_or(app_core::FrontButtons::PagesRight),
        reading_overlay: app_core::ReadingOverlay::None,
        library_menu: app_core::LibraryMenu::None,
        library_move_pending: false,
        library_rescanning: false,
        footer_percent: None,
        refresh_policy: refresh_policy_from_u8(record.refresh_policy)
            .unwrap_or(app_core::RefreshPolicy::FullOnWake),
        font_size: display::font::FontSize::from_u8(record.font_size)
            .unwrap_or(display::font::FontSize::Medium),
        line_spacing: display::font::LineSpacing::from_u8(record.line_spacing)
            .unwrap_or(display::font::LineSpacing::Normal),
        font_weight: display::font::FontWeight::from_u8(record.font_weight)
            .unwrap_or(display::font::FontWeight::Normal),
        font_family: typeface.0,
        font_pack: typeface.1,
        alignment: display::font::Alignment::from_u8(
            proto::nvm::unpack_alignment_and_image_mode(record.alignment).0,
        )
        .unwrap_or(display::font::Alignment::Justified),
        margins: display::font::Margins::from_u8(proto::nvm::unpack_margins(record.alignment))
            .unwrap_or(display::font::Margins::Narrow),
        image_mode: app_core::image_mode_from_u8(
            proto::nvm::unpack_alignment_and_image_mode(record.alignment).1,
        )
        .unwrap_or(app_core::ImageMode::Display),
        frontlight_available,
        frontlight_brightness: 0,
        frontlight_warmth: 0,
        last_button: None,
        battery_percent: 100,
        library_count: library.catalog_count_u16(),
        chapters_expanded: None,
        #[cfg(feature = "touch-ui")]
        input_model: app_core::UiInputModel::BezelKeys,
        #[cfg(feature = "touch-ui")]
        touch_return_origin: app_core::ReturnOrigin::Home,
        #[cfg(feature = "touch-ui")]
        touch_home_continue: app_core::TouchHomeContinue::OpenGuide,
        #[cfg(feature = "touch-ui")]
        custom_font_available: library.font_pack_count() > 0,
        #[cfg(feature = "touch-ui")]
        font_pack_count: library.font_pack_count(),
        #[cfg(feature = "touch-ui")]
        touch_library_in_folder: false,
        #[cfg(feature = "touch-ui")]
        touch_reading_hub: app_core::TouchReadingHubCaps::EMPTY,
        #[cfg(feature = "touch-ui")]
        touch_viewport_start: 0,
        // The sleep frame is drawn before the device stops, so a time on it
        // would be wrong for as long as it shows.
        #[cfg(feature = "touch-ui")]
        clock: app_core::WallClock::ABSENT,
        #[cfg(feature = "touch-ui")]
        clock_draft: app_core::ClockDraft::NONE,
        #[cfg(feature = "touch-ui")]
        clock_format: app_core::ClockFormat::TwentyFourHour,
        sync_status: SyncStatus::NotConfigured,
        wifi_ssid: [0; 32],
        wifi_ssid_len: 0,
    })
}

/// The reader-view render to paint as a loading plate before an open/extend
/// that cannot be answered from the already loaded RAM section. The app sends
/// a normal Reading render around the same time, but the storage receiver can
/// win that race; painting here keeps a first cache build from looking frozen
/// on the previous screen.
pub fn open_loading_plate_request(
    command: &StorageCommand,
    sd_library: &ReaderStore,
    refresh_planner: &RefreshPlanner,
) -> Option<RenderRequest> {
    let (book_id, index, catalog_epoch, target_pages, type_settings, portrait) = match *command {
        StorageCommand::OpenBook {
            book_id,
            index,
            catalog_epoch,
            target_pages,
            type_settings,
            portrait,
            ..
        } => (
            book_id,
            index,
            catalog_epoch,
            target_pages,
            type_settings,
            portrait,
        ),
        StorageCommand::ExtendSection {
            book_id,
            index,
            catalog_epoch,
            target_pages,
            type_settings,
            portrait,
            ..
        } => (
            book_id,
            index,
            catalog_epoch,
            target_pages,
            type_settings,
            portrait,
        ),
        _ => return None,
    };
    if catalog_epoch.is_some_and(|named| named != sd_library.catalog_epoch()) {
        return None;
    }
    // Only SD books re-paginate and route to the reader loading plate; the
    // built-in book renders from embedded content and never rebuilds.
    if !ReaderSource::from_book_id(book_id).is_sd() {
        return None;
    }
    if sd_library.type_settings() == type_settings
        && sd_library.portrait() == portrait
        && sd_library.loaded_reader_row(book_id).is_some_and(|row| {
            let row_open = matches!(
                command,
                StorageCommand::OpenBook {
                    catalog_epoch: Some(_),
                    ..
                }
            );
            (!row_open || row == usize::from(index))
                && (sd_library.covers_global_page(row, u32::from(target_pages))
                    // A section the book index names loads in one file read:
                    // the plate would flash for tens of milliseconds of work.
                    || sd_library.section_indexed(row, u32::from(target_pages)))
        })
    {
        return None;
    }
    refresh_planner.reading_plate_frame(book_id, target_pages as u32, type_settings)
}

#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenPlate {
    None,
    BookOpen(RenderRequest),
    /// The page the reader left, under a note that the book is laid out again.
    TypeRelayout(RenderRequest),
}

#[cfg(feature = "touch-ui")]
pub fn open_loading_plate_request_for_touch_display(
    command: &StorageCommand,
    card: &mut impl crate::card::Card,
    sd_library: &ReaderStore,
    refresh_planner: &RefreshPlanner,
) -> OpenPlate {
    if let StorageCommand::OpenBook {
        book_id,
        index,
        catalog_epoch,
        type_settings,
        portrait,
        previous: Some(_),
        resolve_place: true,
        ..
    } = *command
    {
        if let Some(last) = refresh_planner.last_request() {
            // The sheet closes as the open is sent, and the page that follows
            // waits for the open, so the panel still shows the sheet.
            let is_type_relayout = last.input_model == app_core::UiInputModel::TouchFirst
                && last.view == AppView::Reading
                && last.reading_overlay.is_touch_type_sheet()
                && last.book_id == book_id
                && ReaderSource::from_book_id(book_id).is_sd()
                && catalog_epoch.is_none_or(|named| named == sd_library.catalog_epoch());
            if is_type_relayout {
                if (sd_library.type_settings() == type_settings
                    && sd_library.portrait() == portrait)
                    || crate::book_build::target_layout_cached(
                        card,
                        sd_library
                            .loaded_reader_row(book_id)
                            .unwrap_or(usize::from(index)),
                        sd_library,
                        type_settings,
                        portrait,
                    )
                {
                    return OpenPlate::None;
                }
                return OpenPlate::TypeRelayout(RenderRequest {
                    font_size: type_settings.size,
                    line_spacing: type_settings.spacing,
                    font_weight: type_settings.weight,
                    font_family: type_settings.family,
                    alignment: type_settings.alignment,
                    margins: type_settings.margins,
                    font_pack: type_settings.pack,
                    reading_overlay: app_core::ReadingOverlay::None,
                    touch_reading_hub: last
                        .touch_reading_hub
                        .with_type_sample(false)
                        .with_relayout_pending(true)
                        .with_book_unreadable(false),
                    ..last
                });
            }
        }
    }
    match open_loading_plate_request(command, sd_library, refresh_planner) {
        Some(request) => OpenPlate::BookOpen(request),
        None => OpenPlate::None,
    }
}

/// Whether the active departed section in RAM reads a custom font or image from
/// card when drawing an [`OpenPlate::TypeRelayout`] page.
#[cfg(feature = "touch-ui")]
pub fn pending_type_plate_reads_card(
    request: RenderRequest,
    sd_library: &ReaderStore,
) -> (bool, bool) {
    let loaded_settings = sd_library.type_settings();
    let custom = loaded_settings.family == FontFamily::Custom && sd_library.custom_font_available();
    let loaded_req = RenderRequest {
        font_size: loaded_settings.size,
        line_spacing: loaded_settings.spacing,
        font_weight: loaded_settings.weight,
        font_family: loaded_settings.family,
        alignment: loaded_settings.alignment,
        margins: loaded_settings.margins,
        font_pack: loaded_settings.pack,
        ..request
    };
    (
        custom,
        custom || reader_page_has_images(loaded_req, sd_library),
    )
}

/// The Library frame to paint before a pick's rescan: the one on the glass,
/// with the note. None when the screen is off or shows something else.
pub fn rescan_plate_request(refresh_planner: &RefreshPlanner) -> Option<RenderRequest> {
    if !refresh_planner.screen_on() {
        return None;
    }
    let mut request = refresh_planner.last_request()?;
    if request.view != AppView::Library {
        return None;
    }
    request.library_move_pending = true;
    request.library_rescanning = true;
    Some(request)
}

#[cfg(all(test, feature = "touch-ui"))]
mod tests {
    use super::*;
    use app_core::touch::{HitMap, HitResult, SwipePolicy, TouchModal, TouchPoint};

    #[test]
    fn pr416_sd_loading_plate_replaces_touch_targets_even_with_reading_sheet() {
        let store = ReaderStore::new();
        let mut state = app_core::ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = app_core::FIRST_SD_BOOK_ID;
        state.reading_overlay = app_core::ReadingOverlay::BezelSheet;
        state.orientation = DisplayOrientation::PortraitButtonsRight;
        let request = state.render_request(RenderKind::Page);
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;
        app_render::populate_reading_hit_map(request, &mut map);
        let sheet_point = TouchPoint::new(map.frame_width / 8, map.frame_height - 1);
        assert!(matches!(map.hit_test(sheet_point), HitResult::Target(_)));

        assert!(render_sd_reading_while_with_hit_map(
            &mut fb,
            request,
            &store,
            || panic!("the loading plate must not attempt to draw reading lines"),
            &mut map,
        ));

        assert_eq!(map.modal, TouchModal::Plate);
        assert_eq!(map.orientation, request.orientation);
        assert_eq!(map.view, AppView::Reading);
        assert_eq!(usize::from(map.frame_width), fb.frame_width());
        assert_eq!(usize::from(map.frame_height), fb.frame_height());
        assert!(map.is_empty());
        assert_eq!(map.hit_test(sheet_point), HitResult::Miss);
        assert_eq!(map.swipe, SwipePolicy::NONE);
    }

    #[test]
    fn touch_first_sd_loading_plate_and_error_suppress_hub_and_publish_empty_plate() {
        let mut store = ReaderStore::new();
        let mut state =
            app_core::ReaderState::boot().with_input_model(app_core::UiInputModel::TouchFirst);
        state.view = AppView::Reading;
        state.book_id = app_core::FIRST_SD_BOOK_ID;
        state.active_book_epoch = Some(state.catalog_epoch);
        state.reading_overlay = app_core::ReadingOverlay::TouchHub;
        state.orientation = DisplayOrientation::PortraitButtonsRight;
        state.sd_page_count = 10;
        state.sd_total_pages = 10;
        state.sd_chapter_count = 3;
        let request = state.render_request(RenderKind::Page);
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;

        // Loading plate does not draw hub pixels and publishes an empty Plate hit map.
        let mut bare_fb = Framebuffer::new();
        bare_fb.set_frame(app_render::fb_frame(request.orientation));
        bare_fb.clear(true);
        draw_sd_reader_loading(&mut bare_fb, request, &store);
        assert!(render_sd_reading_while_with_hit_map(
            &mut fb,
            request,
            &store,
            || panic!("plate must not draw reading lines"),
            &mut map,
        ));
        assert_eq!(map.modal, TouchModal::Plate);
        assert!(map.is_empty());
        assert_eq!(map.swipe, SwipePolicy::NONE);
        assert_eq!(fb.bytes(), bare_fb.bytes());

        // Error state returns SdPageOutcome::Error, draws error without hub, and publishes empty Plate.
        store.set_layout(
            request.type_settings(),
            app_core::is_portrait(request.orientation),
        );
        store.finish_book_load(0, 0, BookLoadStatus::Error);
        let mut error_fb = Framebuffer::new();
        error_fb.set_frame(app_render::fb_frame(request.orientation));
        error_fb.clear(true);
        draw_sd_reader_error(&mut error_fb, request, &store);
        assert_eq!(
            draw_sd_reader_page_with(&mut Framebuffer::new(), request, &store, |_, _| true),
            SdPageOutcome::Error
        );
        assert!(render_sd_reading_while_with_hit_map(
            &mut fb,
            request,
            &store,
            || panic!("error screen must not draw reading lines"),
            &mut map,
        ));
        assert_eq!(map.modal, TouchModal::Plate);
        assert!(map.is_empty());
        assert_eq!(map.swipe, SwipePolicy::NONE);
        assert_eq!(fb.bytes(), error_fb.bytes());
    }

    #[test]
    fn touch_first_sd_interrupted_and_ready_pages_publish_expected_hit_maps_and_hub_model() {
        let mut store = ReaderStore::new();
        let mut state =
            app_core::ReaderState::boot().with_input_model(app_core::UiInputModel::TouchFirst);
        state.view = AppView::Reading;
        state.book_id = app_core::FIRST_SD_BOOK_ID;
        state.active_book_epoch = Some(state.catalog_epoch);
        state.reading_overlay = app_core::ReadingOverlay::TouchHub;
        state.orientation = DisplayOrientation::PortraitButtonsRight;
        state.page = 0;
        state.sd_page_count = 12;
        state.sd_total_pages = 12;
        state.sd_chapter_count = 3;
        state.chapter = 1;

        let request = state.render_request(RenderKind::Page);
        store.set_layout(
            request.type_settings(),
            app_core::is_portrait(request.orientation),
        );
        assert!(store.push_line_block(
            "Hello world paragraph",
            FontStyle::Regular,
            proto::text::TextRole::Body,
            proto::text::TextAlign::Left,
            true,
            proto::anchor::ContentAnchor::at(0, 0),
        ));
        let _ = layout::rebuild_page_index(&mut store);
        assert!(store.push_toc_record("One", 1, 0));
        assert!(store.push_toc_record("Chapter Two", 1, 0));
        assert!(store.push_toc_record("Three", 1, 0));
        store.finish_book_load(0, 0, BookLoadStatus::Ready);
        store.commit_book_index(12, false);
        let id = store.current_catalog_identity(app_core::FIRST_SD_BOOK_ID);
        store.set_current_chapter(1, "Chapter Two", id);
        let mut fb = Framebuffer::new();
        let mut map = HitMap::EMPTY;

        // Ready page renders the hub and populates all 9 hub hit targets.
        assert!(render_sd_reading_while_with_hit_map(
            &mut fb,
            request,
            &store,
            || true,
            &mut map,
        ));
        assert_eq!(map.modal, TouchModal::ReadingSheet);
        assert_eq!(map.len(), 9);
        assert_eq!(map.swipe, SwipePolicy::READING_HUB);

        // Interrupted render returns false and clears hit_map to HitMap::EMPTY.
        assert!(!render_sd_reading_while_with_hit_map(
            &mut fb,
            request,
            &store,
            || false,
            &mut map,
        ));
        assert_eq!(map.modal, TouchModal::None);
        assert!(map.is_empty());

        assert_eq!(map.swipe, SwipePolicy::NONE);

        let model = sd_reading_hub_model(request, &store);
        assert_eq!(model.chapter_title, "Chapter Two");
        assert_eq!(model.chapter_count, Some(3));
        assert_eq!(model.page_current, Some(1));
        assert_eq!(model.page_total, Some(12));
        assert!(model.can_prev_chapter);
        assert!(model.can_next_chapter);
        assert!(!model.place_pending);

        // Pending place suppresses page total and chapter buttons even when TOC is built.
        state.touch_place_pending = true;
        let pending_req = state.render_request(RenderKind::Page);
        let pending_model = sd_reading_hub_model(pending_req, &store);
        assert!(pending_model.place_pending);
        assert_eq!(pending_model.chapter_count, None);
        assert_eq!(pending_model.page_current, None);
        assert_eq!(pending_model.page_total, None);
        assert!(!pending_model.can_prev_chapter);
        assert!(!pending_model.can_next_chapter);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn terminal_unreadable_relayout_draws_error_even_when_store_staged_new_layout() {
        let mut store = ReaderStore::new();
        let mut staged = app_core::ReaderState::boot().type_settings();
        staged.size = display::font::FontSize::Large;
        store.set_layout(staged, true);
        store.finish_book_load(0, 0, BookLoadStatus::Error);

        let mut state = app_core::ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = app_core::FIRST_SD_BOOK_ID;
        state.font_size = display::font::FontSize::Medium;
        let pending_req = state.render_request(RenderKind::Page);
        assert!(reader_shows_plate(pending_req, &store));

        state.unreadable_book = Some(state.book_id);
        let err_req = state.render_request(RenderKind::Page);
        assert!(err_req.book_unreadable());
        assert!(!reader_shows_plate(err_req, &store));
        let mut fb = Framebuffer::new();
        let outcome = draw_sd_reader_page_with(&mut fb, err_req, &store, |_, _| {
            panic!("error frame must not draw page body")
        });
        assert!(matches!(outcome, SdPageOutcome::Error));

        // Also when pre-stage refusal leaves ReaderStore Ready under unavailable Custom font.
        let mut custom_store = ReaderStore::new();
        let mut custom_ts = app_core::ReaderState::boot().type_settings();
        custom_ts.family = FontFamily::Custom;
        custom_store.set_layout(custom_ts, true);
        custom_store.set_custom_font(None, 0, &[]);
        custom_store.finish_book_load(0, 0, BookLoadStatus::Ready);
        state.font_size = display::font::FontSize::Medium;
        state.font_family = FontFamily::Literata;
        let mismatch_req = state.render_request(RenderKind::Page);
        assert!(!reader_shows_plate(mismatch_req, &custom_store));
        let mismatch_outcome =
            draw_sd_reader_page_with(&mut fb, mismatch_req, &custom_store, |_, _| {
                panic!("mismatched unavailable custom font error must not draw page body")
            });
        assert!(matches!(mismatch_outcome, SdPageOutcome::Error));
    }
}
