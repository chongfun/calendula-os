//! The custom font pack as the firmware reaches it: the SD-card side of
//! [`ui::custom_font`], plus glyph drawing.
//!
//! Every decision about *when* the card is worth touching lives in
//! `ui::custom_font`, behind [`PackSource`] and [`PackReader`], where host
//! tests can count the opens. This module is the implementation of those
//! two traits over `embedded_sdmmc`, and the drawing that reads the glyph
//! bitmaps they point at. A family of TTF or OTF files answers the same traits
//! from memory (`crate::outline_fonts`).

use display::fb::Framebuffer;
use display::font::{
    fixed_ceil, fixed_round, Alignment, FontSize, FontStyle, FontWeight, GlyphMetric, TypeSettings,
    STYLE_MARKER,
};
use display::gray::{EvenSpacing, GrayGlyph};
use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use proto::cache::PageRecord;
use proto::font_pack::{
    FontPackFaceRecord, FONT_PACK_DIR, FONT_PACK_FACE_BOLD, FONT_PACK_FACE_BOLD_ITALIC,
    FONT_PACK_FACE_ITALIC, FONT_PACK_FACE_REGULAR, FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM,
    FONT_PACK_SIZE_SMALL,
};
use proto::image::token::{inline_pieces, InlinePiece};
use proto::text::{TextAlign, TextRole};
use reader_cache::store::ReaderStore;
use ui::custom_font::{drawn_codepoint, MetricRecord, PackReader, PackSource, RunGlyph};

/// How long one slice of letters drawn ahead may hold up a page turn, give or
/// take a letter.
#[cfg(feature = "outline-fonts")]
const LETTERS_SLICE_MS: u64 = 50;

/// The metrics and kerning of the faces in use, and the card's TTF and OTF
/// families on a board that has the memory for them. The metric cache is pure
/// RAM bookkeeping, so it lives with the measurement logic in `ui`.
#[derive(Default)]
pub struct MetricCache {
    metrics: ui::custom_font::MetricCache,
    #[cfg(feature = "outline-fonts")]
    outline: Option<crate::outline_fonts::OutlineFonts>,
    /// The board can use the families but does without them this time.
    #[cfg(feature = "outline-fonts")]
    outline_off: bool,
}

impl MetricCache {
    pub const fn new() -> Self {
        Self {
            metrics: ui::custom_font::MetricCache::new(),
            #[cfg(feature = "outline-fonts")]
            outline: None,
            #[cfg(feature = "outline-fonts")]
            outline_off: false,
        }
    }

    /// Lists the card's TTF and OTF families beside its packs from the next
    /// scan on. With `None` they are left out, and a saved choice of one is
    /// kept for a later boot.
    #[cfg(feature = "outline-fonts")]
    pub fn use_outline_fonts(&mut self, fonts: Option<crate::outline_fonts::OutlineFonts>) {
        self.outline_off = fonts.is_none();
        self.outline = fonts;
    }

    /// Whether a scan leaves out families the card may hold.
    #[cfg(feature = "outline-fonts")]
    pub(crate) fn outline_off(&self) -> bool {
        self.outline_off
    }

    /// Saves the letters drawn in a family for the next wake. Call it before
    /// memory is lost, outside a wireless session.
    #[cfg(feature = "outline-fonts")]
    pub fn save_letters(&mut self, card: &mut impl crate::card::Card) {
        if let Some(fonts) = &mut self.outline {
            fonts.save_letters(card);
        }
    }

    /// Whether a family has common letters left to draw ahead of its pages.
    #[cfg(feature = "outline-fonts")]
    pub fn letters_owed(&self) -> bool {
        let fonts = self.outline.as_ref();
        fonts.is_some_and(|fonts| fonts.letters_owed())
    }

    /// Draws some of the letters owed, for when the reader is idle. Gives way
    /// when `presses` changes. Call it as [`Self::save_letters`], outside a
    /// wireless session.
    #[cfg(feature = "outline-fonts")]
    pub fn draw_letters_ahead(&mut self, presses: impl Fn() -> u32) {
        let Some(fonts) = &mut self.outline else {
            return;
        };
        let started = embassy_time::Instant::now();
        let before = presses();
        fonts.draw_ahead(&mut || {
            presses() == before && started.elapsed().as_millis() < LETTERS_SLICE_MS
        });
        bench_log!(
            "bench: letters_ahead left={} ms={} t_ms={}",
            fonts.letters_owed(),
            started.elapsed().as_millis(),
            embassy_time::Instant::now().as_millis()
        );
    }

    #[cfg(feature = "outline-fonts")]
    pub(crate) fn outline_fonts(&mut self) -> Option<&mut crate::outline_fonts::OutlineFonts> {
        self.outline.as_mut()
    }

    /// Number of outline font families currently published.
    #[cfg(feature = "outline-fonts")]
    pub fn outline_family_count(&self) -> usize {
        self.outline.as_ref().map_or(0, |fonts| fonts.names().len())
    }
}

impl core::ops::Deref for MetricCache {
    type Target = ui::custom_font::MetricCache;

    fn deref(&self) -> &Self::Target {
        &self.metrics
    }
}

/// Glyph bitmaps read for a page draw. The firmware owns it and decides
/// whether it outlives the draw.
pub use ui::custom_font::BitmapCache as GlyphCache;

/// The font caches a card page render draws with. Without `glyphs` the
/// page is not drawn in the SD face, which spares a board that keeps the
/// glyph cache on its stack from making one for a page that has no use
/// for it.
pub struct FontCaches<'a> {
    pub metrics: &'a mut MetricCache,
    pub glyphs: Option<&'a mut GlyphCache>,
}

/// How a page draw in the SD face ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawOutcome {
    /// Every line is on the frame.
    Complete,
    /// `go_on` said no part way. The frame is incomplete.
    Aborted,
    /// The face could not draw the page. The frame may hold some lines.
    Failed,
}

/// An open font that pages are drawn from.
pub(crate) trait FaceFile {
    /// Whether a sample may show lines that overlap. A pack that has them is
    /// taken to be damaged.
    const LINES_MAY_TOUCH: bool = false;

    /// The key of the face record for a typeface setting.
    fn key(&self, size: FontSize, weight: FontWeight, style: FontStyle) -> (u8, u8) {
        face_key(size, weight, style)
    }

    /// Reads metrics and kerning, as long as `go_on` says yes. Sets `aborted`
    /// when it said no.
    fn reader<'a>(
        &'a self,
        go_on: &'a mut dyn FnMut() -> bool,
        aborted: &'a mut bool,
    ) -> impl PackReader + 'a;

    /// The shape of a letter in `face`, for a font that keeps them in memory.
    /// The others give a bitmap to [`Self::read_bitmap`].
    fn letter(&self, _face: FontPackFaceRecord, _ch: char) -> Option<GrayGlyph<'_>> {
        None
    }

    fn read_bitmap(
        &self,
        offset: u32,
        bytes: &mut [u8],
        go_on: &mut dyn FnMut() -> bool,
        aborted: &mut bool,
    ) -> Option<()>;
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize> FaceFile
    for File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn reader<'a>(
        &'a self,
        go_on: &'a mut dyn FnMut() -> bool,
        aborted: &'a mut bool,
    ) -> impl PackReader + 'a {
        DrawPackReader {
            file: self,
            go_on,
            aborted,
        }
    }

    fn read_bitmap(
        &self,
        offset: u32,
        bytes: &mut [u8],
        go_on: &mut dyn FnMut() -> bool,
        aborted: &mut bool,
    ) -> Option<()> {
        self.seek_from_start(offset).ok()?;
        read_full_while(self, bytes, go_on, aborted)
    }
}

const MAX_ROW_BYTES: usize = 32;
/// Whole-glyph read ceiling for the draw path: 32 row bytes x 256 rows is
/// far past any real glyph; in practice the largest size's glyphs stay
/// well under this, and an oversized claim falls back to not drawing.
const MAX_GLYPH_BYTES: usize = 512;

/// The font pack on the SD card. Opening it is a directory walk plus a
/// file open, which is exactly the cost `ui::custom_font` schedules; this
/// type touches nothing until [`PackSource::with_reader`] is called.
struct SdFontPack<
    'a,
    'volume,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    root: &'a Directory<'volume, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    /// The pack file the layout is set in.
    file: Option<&'a str>,
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize> PackSource
    for SdFontPack<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn with_reader(&self, read: &mut dyn FnMut(&mut dyn PackReader)) -> bool {
        let Ok(cache_root) = self.root.open_dir(proto::cache::CACHE_ROOT_DIR) else {
            return false;
        };
        let Ok(fonts) = cache_root.open_dir(FONT_PACK_DIR) else {
            return false;
        };
        let Some(name) = self.file else {
            return false;
        };
        let Ok(file) = fonts.open_file_in_dir(name, Mode::ReadOnly) else {
            return false;
        };
        read(&mut FilePackReader { file: &file });
        true
    }
}

/// Metric reads from an open pack file.
struct FilePackReader<
    'a,
    'volume,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    file: &'a File<'volume, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize> PackReader
    for FilePackReader<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn read_records(&mut self, offset: u32, records: &mut [MetricRecord]) -> Option<()> {
        // One seek for the whole run: metric records are contiguous.
        self.file.seek_from_start(offset).ok()?;
        for record in records.iter_mut() {
            read_full(self.file, record)?;
        }
        Some(())
    }

    fn read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Option<()> {
        self.file.seek_from_start(offset).ok()?;
        read_full(self.file, bytes)
    }
}

/// Cancellable pack reader used during page draws so cold metric fills and
/// kerning-table chunk loads stop promptly when `go_on` declines.
struct DrawPackReader<
    'a,
    'volume,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    file: &'a File<'volume, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    go_on: &'a mut dyn FnMut() -> bool,
    aborted: &'a mut bool,
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize> PackReader
    for DrawPackReader<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn read_records(&mut self, offset: u32, records: &mut [MetricRecord]) -> Option<()> {
        if !(self.go_on)() {
            *self.aborted = true;
            return None;
        }
        self.file.seek_from_start(offset).ok()?;
        for record in records.iter_mut() {
            read_full_while(self.file, record, self.go_on, self.aborted)?;
        }
        Some(())
    }

    fn read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Option<()> {
        if !(self.go_on)() {
            *self.aborted = true;
            return None;
        }
        self.file.seek_from_start(offset).ok()?;
        read_full_while(self.file, bytes, self.go_on, self.aborted)
    }
}

/// Measure a whole styled text run. Face selection is the only part the
/// firmware owns. [`ui::custom_font::for_each_metric`] owns the rest: the
/// cache-first, open-once-on-miss policy and the pair `previous` carries.
// Over the limit: size, weight and style stay separate arguments so the
// caller's cursor state is the only owner of layout context.
#[expect(clippy::too_many_arguments)] // Root dir, store, metric cache, font face selection, text run, previous glyph, and visitor.
pub fn for_each_metric<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source: &ReaderStore,
    cache: &mut MetricCache,
    size: FontSize,
    weight: FontWeight,
    default_style: FontStyle,
    text: &str,
    previous: &mut Option<u16>,
    visit: impl FnMut(FontStyle, RunGlyph),
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    #[cfg(feature = "outline-fonts")]
    if let Some(face) = crate::outline_fonts::layout_face(cache.outline.as_ref(), source) {
        return ui::custom_font::for_each_metric(
            &face,
            &mut cache.metrics,
            source.custom_font_identity(),
            |style| face_of(&face, source, size, weight, style),
            text,
            default_style,
            previous,
            visit,
        );
    }
    ui::custom_font::for_each_metric(
        &SdFontPack {
            root,
            file: source.custom_font_file(),
        },
        &mut cache.metrics,
        source.custom_font_identity(),
        |style| custom_face(source, size, weight, style),
        text,
        default_style,
        previous,
        visit,
    )
}

/// The kerning between two drawn glyphs of the face a style is set in, for
/// a join the line builder measures between words. It comes from RAM once
/// the face's table is resident. Returns `None` when a nonresident table
/// could not be opened or read.
#[expect(clippy::too_many_arguments)] // Root dir, store, metric cache, font face selection, and glyph pair.
pub fn kerning<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source: &ReaderStore,
    cache: &mut MetricCache,
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
    left: u16,
    right: u16,
) -> Option<i32>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    #[cfg(feature = "outline-fonts")]
    if let Some(face) = crate::outline_fonts::layout_face(cache.outline.as_ref(), source) {
        return ui::custom_font::kerning(
            &face,
            &mut cache.metrics,
            source.custom_font_identity(),
            face_of(&face, source, size, weight, style),
            left,
            right,
        );
    }
    ui::custom_font::kerning(
        &SdFontPack {
            root,
            file: source.custom_font_file(),
        },
        &mut cache.metrics,
        source.custom_font_identity(),
        custom_face(source, size, weight, style),
        left,
        right,
    )
}

/// Draw `page` in the SD face. `go_on` is asked before each line and before
/// each glyph read from the card, so a draw made ahead of a press gives way
/// to the press within one read.
// Keep the pack's file state out of the deeper EPUB build stack.
#[inline(never)]
#[expect(clippy::too_many_arguments)] // Root dir, framebuffer, store, caches, page record, cancellation predicate, and image drawer.
pub fn draw_reading_page_body<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    fb: &mut Framebuffer,
    source: &ReaderStore,
    cache: &mut MetricCache,
    glyphs: &mut GlyphCache,
    page: PageRecord,
    go_on: &mut dyn FnMut() -> bool,
    draw_image: impl FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
) -> DrawOutcome
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !source.custom_font_available() {
        return DrawOutcome::Failed;
    }
    if !go_on() {
        return DrawOutcome::Aborted;
    }
    #[cfg(feature = "outline-fonts")]
    if let Some(face) = crate::outline_fonts::layout_face(cache.outline.as_ref(), source) {
        let font = CustomFontFile {
            file: &face,
            source,
            identity: source.custom_font_identity(),
            cache: &mut cache.metrics,
            bitmaps: glyphs,
            go_on,
            aborted: false,
            spacing: EvenSpacing::default(),
        };
        return draw_page_in(fb, font, page, draw_image);
    }
    let Some(cache_root) = root.open_dir(proto::cache::CACHE_ROOT_DIR).ok() else {
        return DrawOutcome::Failed;
    };
    if !go_on() {
        return DrawOutcome::Aborted;
    }
    let Some(fonts) = cache_root.open_dir(FONT_PACK_DIR).ok() else {
        return DrawOutcome::Failed;
    };
    if !go_on() {
        return DrawOutcome::Aborted;
    }
    let Some(file) = source
        .custom_font_file()
        .and_then(|name| fonts.open_file_in_dir(name, Mode::ReadOnly).ok())
    else {
        return DrawOutcome::Failed;
    };
    let font = CustomFontFile {
        file: &file,
        source,
        identity: source.custom_font_identity(),
        cache: &mut cache.metrics,
        bitmaps: glyphs,
        go_on,
        aborted: false,
        spacing: EvenSpacing::default(),
    };
    draw_page_in(fb, font, page, draw_image)
}

/// Draws every block of `page` in an open font.
fn draw_page_in<F: FaceFile>(
    fb: &mut Framebuffer,
    mut font: CustomFontFile<'_, F>,
    page: PageRecord,
    mut draw_image: impl FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
) -> DrawOutcome {
    let source = font.source;
    let settings = source.type_settings();
    let page_box = ui::reading::ReadingBlocks::page_box(source);
    let mut ok = true;
    ui::reading::for_each_drawable_block(source, page, |block| {
        if !(font.go_on)() {
            font.aborted = true;
            return false;
        }
        // As `ui::reading::draw_reading_page_body` draws them: an image
        // block goes to `draw_image` with its placement, its text (an image
        // token) never drawn; so do the images inside a line, where they
        // stand among its text.
        if let Some(image) = block.image {
            draw_image(fb, &image);
            return true;
        }
        if block.record.has_inline_images() {
            let images = ui::reading::InlineImages::for_line(source, block.record);
            ok = font
                .draw_inline_line(fb, &images, &block, page_box, &mut draw_image)
                .is_some();
            return ok;
        }
        if block.record.line_count != 1 {
            ok = false;
            return false;
        }
        let align = ui::reading::effective_align(block.record.align, settings);
        let x = match align {
            TextAlign::Center => {
                let Some(width) =
                    font.styled_ink_width(block.text, settings.size, settings.weight, block.style)
                else {
                    ok = false;
                    return false;
                };
                let width = width.min(page_box.right - page_box.left);
                ((page_box.left + page_box.right - width) / 2).max(page_box.left)
            }
            TextAlign::Right => {
                let Some(width) =
                    font.styled_ink_width(block.text, settings.size, settings.weight, block.style)
                else {
                    ok = false;
                    return false;
                };
                (page_box.right - width).max(page_box.x_for(block.record.role))
            }
            TextAlign::Left | TextAlign::Justify => {
                page_box.x_for(block.record.role) + block.indent
            }
        };
        let drawn = if align == TextAlign::Justify && !block.paragraph_end {
            font.draw_justified_line(
                fb,
                block.text,
                settings.size,
                settings.weight,
                block.style,
                x,
                block.y,
                page_box.right,
            )
        } else {
            font.draw_styled_line(
                fb,
                block.text,
                settings.size,
                settings.weight,
                block.style,
                x,
                block.y,
            )
        };
        if drawn.is_none() {
            ok = false;
            return false;
        }
        true
    });
    if font.aborted {
        DrawOutcome::Aborted
    } else if ok {
        DrawOutcome::Complete
    } else {
        DrawOutcome::Failed
    }
}

/// Result of attempting to draw the portrait Settings preview using `CUSTOM.FNT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CustomPreviewOutcome {
    /// Custom font unavailable or pack could not be opened; `fb` is unchanged.
    NotDrawn,
    /// Preview was cleared and drawn using the selected pack.
    Drawn,
    /// Preview area was cleared, but the pack could not draw a legible,
    /// bounded passage; caller should restore the built-in fallback.
    FailedAfterClear,
}

/// Draw `text` in the font pack or family `settings.pack` inside `bounds`. A
/// family's letters have to be ready (`views::prepare_letters`). `NotDrawn`
/// leaves `fb` untouched, and after `FailedAfterClear` the caller restores
/// the built-in face.
// Keep the pack's file state out of the caller's stack frame.
#[inline(never)]
#[expect(clippy::too_many_arguments)] // Root dir, framebuffer, store, caches, type settings, preview bounds, and sample text.
pub fn draw_settings_preview<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    fb: &mut Framebuffer,
    source: &ReaderStore,
    cache: &mut MetricCache,
    glyphs: &mut GlyphCache,
    settings: TypeSettings,
    bounds: ui::render::SettingsPreviewBounds,
    text: &str,
) -> CustomPreviewOutcome
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    #[cfg(feature = "outline-fonts")]
    if let Some(file) = crate::outline_fonts::face_in(cache.outline.as_ref(), source, settings) {
        let Some(face) = file.sample_face(settings) else {
            return CustomPreviewOutcome::NotDrawn;
        };
        let font = CustomFontFile {
            file: &file,
            source,
            identity: source.custom_font_identity_for(settings),
            cache: &mut cache.metrics,
            bitmaps: glyphs,
            go_on: &mut || true,
            aborted: false,
            spacing: EvenSpacing::default(),
        };
        return draw_preview_in(fb, font, face, settings, bounds, text);
    }
    let Some(pack) = source.font_pack_entry(settings.pack) else {
        return CustomPreviewOutcome::NotDrawn;
    };
    let Some(cache_root) = root.open_dir(proto::cache::CACHE_ROOT_DIR).ok() else {
        return CustomPreviewOutcome::NotDrawn;
    };
    let Some(fonts) = cache_root.open_dir(FONT_PACK_DIR).ok() else {
        return CustomPreviewOutcome::NotDrawn;
    };
    let Some(file) = fonts
        .open_file_in_dir(pack.file.as_str(), Mode::ReadOnly)
        .ok()
    else {
        return CustomPreviewOutcome::NotDrawn;
    };
    // The resident faces belong to the open book's pack, which need not be
    // the one Settings shows.
    let (size_px, style) = face_key(settings.size, settings.weight, FontStyle::Regular);
    let Some(face) = reader_cache::files::read_font_pack_face(&file, pack.identity, size_px, style)
    else {
        return CustomPreviewOutcome::NotDrawn;
    };

    let font = CustomFontFile {
        file: &file,
        source,
        identity: source.custom_font_identity_for(settings),
        cache: &mut cache.metrics,
        bitmaps: glyphs,
        go_on: &mut || true,
        aborted: false,
        spacing: EvenSpacing::default(),
    };
    draw_preview_in(fb, font, face, settings, bounds, text)
}

/// Draws a preview in the face `face` of an open font.
fn draw_preview_in<F: FaceFile>(
    fb: &mut Framebuffer,
    mut font: CustomFontFile<'_, F>,
    face: FontPackFaceRecord,
    settings: TypeSettings,
    bounds: ui::render::SettingsPreviewBounds,
    text: &str,
) -> CustomPreviewOutcome {
    ui::render::clear_settings_preview_area(fb, bounds);

    let advance = ui::reading::line_advance(settings, TextRole::Body);
    let descent = (i16::from(face.line_height).saturating_sub(i16::from(face.baseline))).max(8);
    let ascent = i16::from(face.baseline);
    let mut baseline = bounds.top + advance.max(ascent);
    let mut cursor = 0usize;
    let mut lines_drawn = 0usize;
    let mut previous_ink_bottom = None;

    loop {
        let Some(next) =
            font.next_wrapped_custom_line(text, cursor, face, bounds.left, bounds.right)
        else {
            return CustomPreviewOutcome::FailedAfterClear;
        };
        let Some((line_start, line_end, next_cursor)) = next else {
            break;
        };
        let line = &text[line_start..line_end];
        let Some(ink) = font.preview_line_metrics(line, face) else {
            return CustomPreviewOutcome::FailedAfterClear;
        };
        if ink.width() + i32::from(ui::reading::READER_WRAP_SAFETY)
            > i32::from(bounds.right - bounds.left)
        {
            return CustomPreviewOutcome::FailedAfterClear;
        }
        let (line_up, line_down) = (ink.up, ink.down);
        if lines_drawn == 0 && baseline - line_up < bounds.clip_top() {
            baseline = bounds.clip_top() + line_up;
        }
        if baseline - line_up < bounds.clip_top()
            || baseline + descent.max(line_down) > bounds.bottom
        {
            break;
        }
        // The selected baseline advance must also separate adjacent glyph
        // boxes, not just fit each line individually inside the preview.
        if !F::LINES_MAY_TOUCH
            && previous_ink_bottom.is_some_and(|bottom| baseline - line_up < bottom)
        {
            return CustomPreviewOutcome::FailedAfterClear;
        }
        let is_last_line = next_cursor >= text.len();
        let drawn = font.draw_preview_line(
            fb,
            line,
            face,
            bounds,
            baseline,
            ink,
            settings.alignment == Alignment::Justified && !is_last_line,
        );
        if drawn.is_none() {
            return CustomPreviewOutcome::FailedAfterClear;
        }
        lines_drawn += 1;
        previous_ink_bottom = Some(baseline + line_down);
        baseline += advance;
        cursor = next_cursor;
        if cursor >= text.len() {
            break;
        }
    }

    // Successful bitmap reads alone do not establish that any ink was
    // drawn: a pack may contain entirely blank glyphs.
    if lines_drawn > 0
        && (bounds.clip_top()..=bounds.bottom)
            .any(|y| (bounds.left..bounds.right).any(|x| !fb.pixel(x as usize, y as usize)))
    {
        CustomPreviewOutcome::Drawn
    } else {
        CustomPreviewOutcome::FailedAfterClear
    }
}

struct CustomFontFile<'file, F> {
    file: &'file F,
    source: &'file ReaderStore,
    /// The key of `file`'s glyphs and metrics in the caches.
    identity: u64,
    cache: &'file mut ui::custom_font::MetricCache,
    bitmaps: &'file mut GlyphCache,
    go_on: &'file mut dyn FnMut() -> bool,
    /// Set when `go_on` refused a line or a glyph read.
    aborted: bool,
    /// Where the letters of the line in hand sit, for those with a shape in
    /// memory.
    spacing: EvenSpacing,
}

impl<F: FaceFile> CustomFontFile<'_, F> {
    fn face(
        &self,
        size: FontSize,
        weight: FontWeight,
        style: FontStyle,
    ) -> Option<FontPackFaceRecord> {
        face_of(self.file, self.source, size, weight, style)
    }

    #[expect(clippy::too_many_arguments)] // Framebuffer, text run, font selection, and baseline coordinates.
    fn draw_styled_line(
        &mut self,
        fb: &mut Framebuffer,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
        x: i16,
        baseline_y: i16,
    ) -> Option<i16> {
        self.spacing = EvenSpacing::default();
        let mut cursor_fp = i32::from(x) << 4;
        let mut style = default_style;
        let mut previous = None;
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    previous = None;
                    style = display::font::style_from_marker_code(code).unwrap_or(style);
                }
                continue;
            }
            let face = self.face(size, weight, style)?;
            let metric = self.metric_for_char(face, ch)?;
            let drawn = drawn_codepoint(face, ch);
            if let Some(left) = previous {
                cursor_fp += self.kerning(face, left, drawn)?;
            }
            self.draw_glyph(fb, face, ch, metric, cursor_fp, baseline_y)?;
            cursor_fp += i32::from(metric.advance_fp);
            previous = Some(drawn);
        }
        Some(fixed_round(cursor_fp))
    }

    /// Justified counterpart of `draw_styled_line`, spreading the leftover
    /// width over inter-word spaces exactly as `ui::reading` does for the
    /// built-in faces.
    #[expect(clippy::too_many_arguments)] // Framebuffer, text run, font selection, and justified baseline span.
    fn draw_justified_line(
        &mut self,
        fb: &mut Framebuffer,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
        x: i16,
        baseline_y: i16,
        right: i16,
    ) -> Option<i16> {
        let gaps = ui::reading::justify_gap_count(text);
        let natural = self.styled_ink_width(text, size, weight, default_style)?;
        let space = self
            .styled_ink_width(" x", size, weight, default_style)?
            .saturating_sub(self.styled_ink_width("x", size, weight, default_style)?);
        let overhang = self.hanging_overhang(text, size, weight, default_style)?;
        let Some(extra) = ui::reading::hung_justify_extra(
            ui::reading::justify_extra(x, natural, right, gaps, space),
            x + natural,
            right,
            gaps,
            overhang,
        ) else {
            return self.draw_styled_line(fb, text, size, weight, default_style, x, baseline_y);
        };
        self.draw_fractional_justified_line(
            fb,
            text,
            size,
            weight,
            default_style,
            x,
            baseline_y,
            gaps,
            extra,
            None,
            &mut |_, _| {},
        )
    }

    /// A line holding inline images, aligned as its record says: justified
    /// as a text line is, at natural spacing from the margin, or centred,
    /// as the built-in draw does, in this face. `None` when the face cannot
    /// draw a run of its text.
    fn draw_inline_line(
        &mut self,
        fb: &mut Framebuffer,
        images: &ui::reading::InlineImages,
        block: &ui::reading::ReaderDrawableBlock<'_>,
        page_box: ui::reading::PageBox,
        draw_image: &mut dyn FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    ) -> Option<i16> {
        let settings = self.source.type_settings();
        let (size, weight) = (settings.size, settings.weight);
        let align = ui::reading::effective_align(block.record.align, settings);
        let x = match align {
            TextAlign::Center => {
                let width = self
                    .inline_ink_width(block.text, size, weight, block.style)?
                    .min(page_box.right - page_box.left);
                ((page_box.left + page_box.right - width) / 2).max(page_box.left)
            }
            TextAlign::Right => {
                let width = self.inline_ink_width(block.text, size, weight, block.style)?;
                (page_box.right - width).max(page_box.x_for(block.record.role))
            }
            TextAlign::Left | TextAlign::Justify => {
                page_box.x_for(block.record.role) + block.indent
            }
        };
        if align == TextAlign::Justify && !block.paragraph_end {
            return self.draw_justified_inline_line(
                fb,
                images,
                block.text,
                size,
                weight,
                block.style,
                x,
                block.y,
                page_box.right,
                draw_image,
            );
        }
        self.draw_inline_styled_line(
            fb,
            images,
            block.text,
            size,
            weight,
            block.style,
            x,
            block.y,
            draw_image,
        )
    }

    /// `draw_justified_line` for a line holding inline images, an image
    /// counting as a word.
    #[expect(clippy::too_many_arguments)] // Framebuffer, images, text run, font selection, justified span, and image callback.
    fn draw_justified_inline_line(
        &mut self,
        fb: &mut Framebuffer,
        images: &ui::reading::InlineImages,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
        x: i16,
        baseline_y: i16,
        right: i16,
        draw_image: &mut dyn FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    ) -> Option<i16> {
        let gaps = ui::reading::justify_gap_count(text);
        let natural = self.inline_ink_width(text, size, weight, default_style)?;
        let overhang = self.hanging_overhang(text, size, weight, default_style)?;
        let Some(extra) = ui::reading::hung_justify_extra(
            ui::reading::justify_inline_extra(x, natural, right, gaps),
            x + natural,
            right,
            gaps,
            overhang,
        ) else {
            return self.draw_inline_styled_line(
                fb,
                images,
                text,
                size,
                weight,
                default_style,
                x,
                baseline_y,
                draw_image,
            );
        };
        self.draw_fractional_justified_line(
            fb,
            text,
            size,
            weight,
            default_style,
            x,
            baseline_y,
            gaps,
            extra,
            Some(images),
            draw_image,
        )
    }

    /// Draw the same glyph advances that CustomInkCursor measures. Keep
    /// the subpixel pen through spaces, style changes and inline objects;
    /// rounding each word separately can exceed the page's hanging reserve.
    #[expect(clippy::too_many_arguments)] // Framebuffer, text run, font selection, baseline, slack distribution, and optional images.
    fn draw_fractional_justified_line(
        &mut self,
        fb: &mut Framebuffer,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        mut style: FontStyle,
        x: i16,
        baseline_y: i16,
        gaps: usize,
        extra: i16,
        images: Option<&ui::reading::InlineImages>,
        draw_image: &mut dyn FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    ) -> Option<i16> {
        self.spacing = EvenSpacing::default();
        let mut pen = i32::from(x) << 4;
        let mut previous = None;
        let per_gap = extra / gaps as i16;
        let mut remainder = extra % gaps as i16;
        let mut offset = 0;
        for piece in inline_pieces(text) {
            let run = match piece {
                InlinePiece::Image(token) => {
                    let image = images?.place(token, fixed_round(pen), baseline_y);
                    draw_image(fb, &image);
                    pen += i32::from(image.width) << 4;
                    previous = None;
                    offset += proto::image::token::INLINE_IMAGE_TOKEN_BYTES;
                    continue;
                }
                InlinePiece::Text(run) => run,
            };
            let mut chars = run.char_indices();
            while let Some((index, ch)) = chars.next() {
                if ch == STYLE_MARKER {
                    if let Some((_, code)) = chars.next() {
                        previous = None;
                        style = display::font::style_from_marker_code(code).unwrap_or(style);
                    }
                    continue;
                }
                let face = self.face(size, weight, style)?;
                let metric = self.metric_for_char(face, ch)?;
                let drawn = drawn_codepoint(face, ch);
                if let Some(left) = previous {
                    pen += self.kerning(face, left, drawn)?;
                }
                self.draw_glyph(fb, face, ch, metric, pen, baseline_y)?;
                pen += i32::from(metric.advance_fp);
                previous = Some(drawn);
                if ui::reading::closes_word_gap(text.as_bytes(), offset + index) {
                    let slack = per_gap + i16::from(remainder > 0);
                    remainder = (remainder - 1).max(0);
                    pen += i32::from(slack) << 4;
                }
            }
            offset += run.len();
        }
        Some(fixed_round(pen))
    }

    /// `draw_styled_line` for a line holding inline images: the style
    /// carries on past each image, and each image goes to `draw_image`
    /// where it stands, its bottom row just above the baseline.
    #[expect(clippy::too_many_arguments)] // Framebuffer, images, text run, font selection, baseline coordinates, and image callback.
    fn draw_inline_styled_line(
        &mut self,
        fb: &mut Framebuffer,
        images: &ui::reading::InlineImages,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
        x: i16,
        baseline_y: i16,
        draw_image: &mut dyn FnMut(&mut Framebuffer, &ui::reading::ReaderImage<'_>),
    ) -> Option<i16> {
        self.spacing = EvenSpacing::default();
        let mut cursor_fp = i32::from(x) << 4;
        let mut style = default_style;
        let mut previous = None;
        for piece in inline_pieces(text) {
            let run = match piece {
                InlinePiece::Image(token) => {
                    let image = images.place(token, fixed_round(cursor_fp), baseline_y);
                    draw_image(fb, &image);
                    cursor_fp = cursor_fp.saturating_add(i32::from(image.width) << 4);
                    previous = None;
                    continue;
                }
                InlinePiece::Text(run) => run,
            };
            let mut chars = run.chars();
            while let Some(ch) = chars.next() {
                if ch == STYLE_MARKER {
                    if let Some(code) = chars.next() {
                        previous = None;
                        style = display::font::style_from_marker_code(code).unwrap_or(style);
                    }
                    continue;
                }
                let face = self.face(size, weight, style)?;
                let metric = self.metric_for_char(face, ch)?;
                let drawn = drawn_codepoint(face, ch);
                if let Some(left) = previous {
                    cursor_fp += self.kerning(face, left, drawn)?;
                }
                self.draw_glyph(fb, face, ch, metric, cursor_fp, baseline_y)?;
                cursor_fp += i32::from(metric.advance_fp);
                previous = Some(drawn);
            }
        }
        Some(fixed_round(cursor_fp))
    }

    /// `styled_ink_width` for a line holding inline images, each image
    /// measuring its width.
    fn inline_ink_width(
        &mut self,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
    ) -> Option<i16> {
        let mut ink = CustomInkCursor::new();
        let mut style = default_style;
        for piece in inline_pieces(text) {
            let run = match piece {
                InlinePiece::Image(token) => {
                    ink.push_object(token.width);
                    continue;
                }
                InlinePiece::Text(run) => run,
            };
            let mut chars = run.chars();
            while let Some(ch) = chars.next() {
                if ch == STYLE_MARKER {
                    if let Some(code) = chars.next() {
                        ink.reset_pair();
                        style = display::font::style_from_marker_code(code).unwrap_or(style);
                    }
                    continue;
                }
                let face = self.face(size, weight, style)?;
                ink.push_char(self, face, ch)?;
            }
        }
        Some(ink.width())
    }

    /// `ui::reading::hanging_overhang` in this face: the pixels the line's
    /// last mark hangs past the wrap limit when the line is justified.
    fn hanging_overhang(
        &mut self,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
    ) -> Option<i16> {
        let Some((ch, style)) = ui::reading::hanging_tail(text, default_style) else {
            return Some(0);
        };
        let face = self.face(size, weight, style)?;
        let metric = self.metric_for_char(face, ch)?;
        let advance = fixed_round(metric.advance_fp as i32);
        Some(ui::reading::hanging_overhang_for_advance(ch, advance))
    }

    fn styled_ink_width(
        &mut self,
        text: &str,
        size: FontSize,
        weight: FontWeight,
        default_style: FontStyle,
    ) -> Option<i16> {
        let mut ink = CustomInkCursor::new();
        let mut style = default_style;
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    ink.reset_pair();
                    style = display::font::style_from_marker_code(code).unwrap_or(style);
                }
                continue;
            }
            let face = self.face(size, weight, style)?;
            ink.push_char(self, face, ch)?;
        }
        Some(ink.width())
    }

    fn draw_glyph(
        &mut self,
        fb: &mut Framebuffer,
        face: FontPackFaceRecord,
        ch: char,
        metric: GlyphMetric,
        pen_fp: i32,
        baseline_y: i16,
    ) -> Option<()> {
        if metric.offset == ui::custom_font::RAISED_DIGIT_OFFSET {
            self.spacing = EvenSpacing::default();
            draw_raised_digit(fb, face, ch, fixed_round(pen_fp), baseline_y);
            Some(())
        } else if let Some(letter) = self.file.letter(face, ch) {
            letter.draw(
                fb,
                self.spacing.place(pen_fp, &letter) + i32::from(letter.x_offset),
                i32::from(baseline_y) + i32::from(letter.y_offset),
            );
            Some(())
        } else {
            self.draw_glyph_bitmap(fb, face, metric, fixed_round(pen_fp), baseline_y)
        }
    }

    /// The kerning between two drawn glyphs of `face`, reading its table
    /// from the open pack when it is not resident. Checks `go_on` before
    /// each chunk read; returns `None` when cancelled or the table read
    /// fails.
    fn kerning(&mut self, face: FontPackFaceRecord, left: u16, right: u16) -> Option<i32> {
        let identity = self.identity;
        if let Some(adjust) = self.cache.kerning(identity, face, left, right) {
            return Some(adjust);
        }
        let Self {
            file,
            cache,
            go_on,
            aborted,
            ..
        } = self;
        let mut reader = file.reader(*go_on, aborted);
        cache.load_and_kern(&mut reader, identity, face, left, right)
    }

    fn metric_for_char(&mut self, face: FontPackFaceRecord, ch: char) -> Option<GlyphMetric> {
        let identity = self.identity;
        if let Some(metric) = self.cache.lookup(identity, face, ch) {
            return Some(metric);
        }
        // The pack is already open for drawing, so a miss here costs a read
        // rather than the open `for_each_metric` schedules. Check cancellation
        // before reading from the card.
        let Self {
            file,
            cache,
            go_on,
            aborted,
            ..
        } = self;
        let mut reader = file.reader(*go_on, aborted);
        match cache.fill_and_lookup(&mut reader, identity, face, ch) {
            ui::custom_font::MetricLookup::Found(metric) => Some(metric),
            ui::custom_font::MetricLookup::Missing | ui::custom_font::MetricLookup::IoError => None,
        }
    }

    fn draw_glyph_bitmap(
        &mut self,
        fb: &mut Framebuffer,
        face: FontPackFaceRecord,
        metric: GlyphMetric,
        x: i16,
        baseline_y: i16,
    ) -> Option<()> {
        let row_bytes = (metric.width as usize).div_ceil(8);
        if row_bytes > MAX_ROW_BYTES {
            return None;
        }
        let glyph_x = x + metric.x_offset as i16;
        let glyph_y = baseline_y + metric.y_offset as i16;
        let glyph_len = row_bytes.checked_mul(metric.height as usize)?;
        if glyph_len > MAX_GLYPH_BYTES || glyph_len > metric.len as usize {
            return None;
        }
        let offset = face.bitmap_offset.checked_add(metric.offset)?;
        let identity = self.identity;
        let Self {
            file,
            bitmaps,
            go_on,
            aborted,
            ..
        } = self;
        let bitmap = bitmaps.get_or_load(identity, offset, glyph_len, |bytes| {
            // A glyph already in RAM costs no read, so only a miss asks.
            if !go_on() {
                *aborted = true;
                return None;
            }
            file.read_bitmap(offset, bytes, *go_on, aborted)
        })?;
        // Same whole-glyph blit the built-in faces take: it batches the
        // portrait column writes eight rows at a time instead of paying a
        // coordinate transform per lit pixel.
        fb.blit_bitmap(
            glyph_x as i32,
            glyph_y as i32,
            bitmap,
            metric.width as usize,
            metric.height as usize,
            false,
        );
        Some(())
    }

    fn next_wrapped_custom_line(
        &mut self,
        text: &str,
        mut cursor: usize,
        face: FontPackFaceRecord,
        x: i16,
        max_x: i16,
    ) -> Option<Option<(usize, usize, usize)>> {
        let bytes = text.as_bytes();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return Some(None);
        }

        let mut ink = PreviewInk::default();
        let mut measured_to = cursor;
        let mut scan = cursor;
        let mut best_end = cursor;
        let mut best_next = cursor;
        while scan < bytes.len() {
            while scan < bytes.len() && !bytes[scan].is_ascii_whitespace() {
                scan += 1;
            }
            let word_end = scan;
            for ch in text[measured_to..word_end].chars() {
                self.push_preview_ink(&mut ink, face, ch)?;
            }
            measured_to = word_end;
            if ink.width() + i32::from(ui::reading::READER_WRAP_SAFETY) > i32::from(max_x - x) {
                // Unlike a reading page, a preview must never draw an overwide word.
                if best_end == cursor {
                    return None;
                }
                return Some(Some((cursor, best_end, best_next)));
            }
            best_end = word_end;
            while scan < bytes.len() && bytes[scan].is_ascii_whitespace() {
                scan += 1;
            }
            best_next = scan;
        }

        Some(Some((cursor, best_end, best_next.max(best_end))))
    }

    fn preview_line_metrics(&mut self, line: &str, face: FontPackFaceRecord) -> Option<PreviewInk> {
        let mut ink = PreviewInk::default();
        for ch in line.chars() {
            self.push_preview_ink(&mut ink, face, ch)?;
        }
        Some(ink)
    }

    /// The metric and horizontal origin `ch` is drawn with at `pen_fp`.
    fn preview_glyph_at(
        &mut self,
        face: FontPackFaceRecord,
        ch: char,
        pen_fp: i32,
        spacing: &mut EvenSpacing,
    ) -> Option<(GlyphMetric, i32)> {
        let mut metric = self.metric_for_char(face, ch)?;
        if metric.offset != ui::custom_font::RAISED_DIGIT_OFFSET {
            if let Some(letter) = self.file.letter(face, ch) {
                (
                    metric.x_offset,
                    metric.y_offset,
                    metric.width,
                    metric.height,
                ) = (
                    letter.x_offset,
                    letter.y_offset,
                    letter.width,
                    letter.height,
                );
                return Some((metric, spacing.place(pen_fp, &letter)));
            }
        }
        *spacing = EvenSpacing::default();
        Some((metric, (pen_fp + 8) >> 4))
    }

    fn push_preview_ink(
        &mut self,
        ink: &mut PreviewInk,
        face: FontPackFaceRecord,
        ch: char,
    ) -> Option<()> {
        let drawn = drawn_codepoint(face, ch);
        if let Some(left) = ink.previous.replace(drawn) {
            ink.advance_fp += self.kerning(face, left, drawn)?;
        }
        let (metric, at) = self.preview_glyph_at(face, ch, ink.advance_fp, &mut ink.spacing)?;
        ink.push(at, metric);
        Some(())
    }

    #[expect(clippy::too_many_arguments)] // Framebuffer, preview line, face record, bounds, baseline, ink, and justification flag.
    fn draw_preview_line(
        &mut self,
        fb: &mut Framebuffer,
        line: &str,
        face: FontPackFaceRecord,
        bounds: ui::render::SettingsPreviewBounds,
        baseline_y: i16,
        ink: PreviewInk,
        justified: bool,
    ) -> Option<()> {
        let gap_count = (0..line.len())
            .filter(|index| ui::reading::closes_word_gap(line.as_bytes(), *index))
            .count();
        let extra = if justified {
            let space = fixed_ceil(i32::from(self.metric_for_char(face, ' ')?.advance_fp));
            ui::reading::justify_extra(
                bounds.left,
                i16::try_from(ink.width()).ok()?,
                bounds.right,
                gap_count,
                space,
            )
            .unwrap_or(0)
        } else {
            0
        };
        let extra_per_gap = if gap_count == 0 {
            0
        } else {
            extra / gap_count as i16
        };
        let mut slack = ui::reading::GapSlack::new(extra, gap_count);
        // Preserve the fractional pen across words: rounding each word and
        // space independently can overrun the measured right edge.
        let mut cursor_fp = (i32::from(bounds.left) - ink.left) << 4;
        let mut previous = None;
        self.spacing = EvenSpacing::default();
        for (index, ch) in line.char_indices() {
            let drawn = drawn_codepoint(face, ch);
            if let Some(left) = previous.replace(drawn) {
                cursor_fp += self.kerning(face, left, drawn)?;
            }
            let _ = i16::try_from((cursor_fp + 8) >> 4).ok()?;
            let mut probe = self.spacing;
            let (metric, x) = self.preview_glyph_at(face, ch, cursor_fp, &mut probe)?;
            if metric.width > 0 && metric.height > 0 {
                let left = x + i32::from(metric.x_offset);
                let right = left + i32::from(metric.width);
                if left < i32::from(bounds.left) || right > i32::from(bounds.right) {
                    return None;
                }
            }
            self.draw_glyph(fb, face, ch, metric, cursor_fp, baseline_y)?;
            cursor_fp += i32::from(metric.advance_fp);
            if ui::reading::closes_word_gap(line.as_bytes(), index) {
                cursor_fp += i32::from(extra_per_gap + slack.step()) << 4;
            }
        }
        Some(())
    }
}

/// The preview handles card-supplied metrics without narrowing coordinates
/// until the line has been checked against the preview rectangle.
#[derive(Default)]
struct PreviewInk {
    /// The last codepoint drawn, which the next one kerns against.
    previous: Option<u16>,
    spacing: EvenSpacing,
    advance_fp: i32,
    left: i32,
    right: i32,
    up: i16,
    down: i16,
}

impl PreviewInk {
    fn push(&mut self, at: i32, metric: GlyphMetric) {
        let x = at + i32::from(metric.x_offset);
        if metric.width > 0 && metric.height > 0 {
            self.left = self.left.min(x);
            self.right = self.right.max(x + i32::from(metric.width));
            self.up = self.up.max(-i16::from(metric.y_offset));
            self.down = self
                .down
                .max(i16::from(metric.y_offset) + i16::from(metric.height));
        }
        self.advance_fp += i32::from(metric.advance_fp);
    }

    fn width(&self) -> i32 {
        self.right.max((self.advance_fp + 15) >> 4) - self.left
    }
}

/// The built-in digit that stands in for a superscript digit the pack
/// lacks, where its metric said it would be.
fn draw_raised_digit(
    fb: &mut Framebuffer,
    face: FontPackFaceRecord,
    ch: char,
    x: i16,
    baseline_y: i16,
) {
    let Ok(codepoint) = u16::try_from(ch as u32) else {
        return;
    };
    let Some((metric, bitmap)) = display::font::raised_digit(codepoint, face.baseline) else {
        return;
    };
    fb.blit_bitmap(
        i32::from(x) + i32::from(metric.x_offset),
        i32::from(baseline_y) + i32::from(metric.y_offset),
        bitmap,
        metric.width as usize,
        metric.height as usize,
        false,
    );
}

/// The record of the face an open font sets a style in.
fn face_of(
    file: &impl FaceFile,
    source: &ReaderStore,
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> Option<FontPackFaceRecord> {
    let (size_px, style) = file.key(size, weight, style);
    source.custom_font_face(size_px, style)
}

fn custom_face(
    source: &ReaderStore,
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> Option<FontPackFaceRecord> {
    let (size_px, style) = face_key(size, weight, style);
    source.custom_font_face(size_px, style)
}

/// The size and style a pack's face record carries for a typeface setting.
fn face_key(size: FontSize, weight: FontWeight, style: FontStyle) -> (u8, u8) {
    let size_px = match size {
        FontSize::Small => FONT_PACK_SIZE_SMALL,
        FontSize::Medium => FONT_PACK_SIZE_MEDIUM,
        FontSize::Large => FONT_PACK_SIZE_LARGE,
    };
    let style = match (weight, style) {
        (FontWeight::Normal, FontStyle::Regular) => FONT_PACK_FACE_REGULAR,
        (FontWeight::Normal, FontStyle::Italic) => FONT_PACK_FACE_ITALIC,
        (FontWeight::Normal, FontStyle::Bold) => FONT_PACK_FACE_BOLD,
        (FontWeight::Normal, FontStyle::BoldItalic) => FONT_PACK_FACE_BOLD_ITALIC,
        (FontWeight::Heavy, FontStyle::Regular | FontStyle::Bold) => FONT_PACK_FACE_BOLD,
        (FontWeight::Heavy, FontStyle::Italic | FontStyle::BoldItalic) => {
            FONT_PACK_FACE_BOLD_ITALIC
        }
    };
    (size_px, style)
}

fn read_full<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    mut buf: &mut [u8],
) -> Option<()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    while !buf.is_empty() {
        let read = file.read(buf).ok()?;
        if read == 0 {
            return None;
        }
        let tmp = buf;
        buf = &mut tmp[read..];
    }
    Some(())
}

/// As [`read_full`], checking `go_on` before every `File::read` call,
/// including partial-read retries.
fn read_full_while<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    mut buf: &mut [u8],
    go_on: &mut dyn FnMut() -> bool,
    aborted: &mut bool,
) -> Option<()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    while !buf.is_empty() {
        if !go_on() {
            *aborted = true;
            return None;
        }
        let read = file.read(buf).ok()?;
        if read == 0 {
            return None;
        }
        let tmp = buf;
        buf = &mut tmp[read..];
    }
    Some(())
}

#[derive(Clone, Copy, Debug, Default)]
struct CustomInkCursor {
    advance_fp: i32,
    right: i16,
    /// The glyph the next one kerns against.
    previous: Option<u16>,
}

impl CustomInkCursor {
    const fn new() -> Self {
        Self {
            advance_fp: 0,
            right: 0,
            previous: None,
        }
    }

    fn push_char(
        &mut self,
        font: &mut CustomFontFile<'_, impl FaceFile>,
        face: FontPackFaceRecord,
        ch: char,
    ) -> Option<()> {
        let metric = font.metric_for_char(face, ch)?;
        let drawn = drawn_codepoint(face, ch);
        if let Some(left) = self.previous {
            self.advance_fp += font.kerning(face, left, drawn)?;
        }
        let advance = fixed_round(self.advance_fp);
        let glyph_right = advance + metric.x_offset as i16 + metric.width as i16;
        self.right = self.right.max(glyph_right);
        self.advance_fp += metric.advance_fp as i32;
        self.previous = Some(drawn);
        Some(())
    }

    /// An object `width` columns wide standing in the line, as an inline
    /// image does: it advances the pen by its width, with no bearing.
    fn push_object(&mut self, width: u16) {
        self.advance_fp += i32::from(width) << 4;
        self.right = self.right.max(fixed_ceil(self.advance_fp));
        self.previous = None;
    }

    fn reset_pair(&mut self) {
        self.previous = None;
    }

    fn width(&self) -> i16 {
        self.right.max(fixed_ceil(self.advance_fp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ui::custom_font::{MetricRecord, PackReader};

    struct MockReader {
        metric: MetricRecord,
    }

    impl PackReader for MockReader {
        fn read_records(&mut self, _offset: u32, records: &mut [MetricRecord]) -> Option<()> {
            records.fill(self.metric);
            Some(())
        }

        fn read_bytes(&mut self, _offset: u32, bytes: &mut [u8]) -> Option<()> {
            bytes.fill(0);
            Some(())
        }
    }

    struct MockGrayFace {
        metric: MetricRecord,
        width: u8,
        height: u8,
        x_offset: i8,
        y_offset: i8,
        shift_fp: i8,
        bits: [u8; 32],
    }

    impl FaceFile for MockGrayFace {
        const LINES_MAY_TOUCH: bool = true;

        fn reader<'a>(
            &'a self,
            _go_on: &'a mut dyn FnMut() -> bool,
            _aborted: &'a mut bool,
        ) -> impl PackReader + 'a {
            MockReader {
                metric: self.metric,
            }
        }

        fn letter(&self, _face: FontPackFaceRecord, ch: char) -> Option<GrayGlyph<'_>> {
            if ch == ' ' {
                return None;
            }
            let pixels = usize::from(self.width) * usize::from(self.height);
            let bytes = (pixels * 2).div_ceil(8);
            Some(GrayGlyph {
                width: self.width,
                height: self.height,
                x_offset: self.x_offset,
                y_offset: self.y_offset,
                shift_fp: self.shift_fp,
                bits: &self.bits[..bytes],
            })
        }

        fn read_bitmap(
            &self,
            _offset: u32,
            _bytes: &mut [u8],
            _go_on: &mut dyn FnMut() -> bool,
            _aborted: &mut bool,
        ) -> Option<()> {
            None
        }
    }

    fn metric_record(width: u8, x_offset: i8, advance_fp: u16) -> MetricRecord {
        let [adv_lo, adv_hi] = advance_fp.to_le_bytes();
        // offset=0, len=1 (present), width, height=1, x_offset, y_offset=0, advance_fp
        [
            0,
            0,
            0,
            0,
            1,
            0,
            width,
            1,
            x_offset as u8,
            0,
            adv_lo,
            adv_hi,
        ]
    }

    fn black_bits() -> [u8; 32] {
        // 0b10 per pixel draws black in GrayGlyph encoding.
        [0xAA; 32]
    }

    #[test]
    fn preview_checks_stored_letter_horizontal_extent() {
        let face = FontPackFaceRecord {
            size_px: 20,
            style: 0,
            line_height: 24,
            baseline: 18,
            metrics_offset: 0,
            metric_count: proto::font_pack::FONT_PACK_CODEPOINT_COUNT as u32,
            kerning_offset: 0,
            kerning_count: 0,
            ..FontPackFaceRecord::EMPTY
        };
        let settings = TypeSettings {
            family: display::font::FontFamily::Custom,
            size: FontSize::Medium,
            weight: FontWeight::Normal,
            alignment: Alignment::Left,
            spacing: display::font::LineSpacing::Normal,
            suppress_images: false,
            margins: display::font::Margins::default(),
            pack: 0,
        };
        let bounds = ui::render::SettingsPreviewBounds {
            rule_y: 36,
            left: 100,
            right: 120,
            top: 40,
            bottom: 90,
        };
        let source = ReaderStore::new();
        let mut glyphs = GlyphCache::new();
        let mut cache = MetricCache::new();

        // The pack metric reports width 4 and x_offset 0, but the rasterized
        // letter is 10 px wide with negative x_offset -2 and +8/16 px shift_fp.
        // Without measuring the stored letter's horizontal placement, ink would
        // spill left of bounds.left (100).
        let wide_fit = MockGrayFace {
            metric: metric_record(4, 0, 4 << 4),
            width: 10,
            height: 2,
            x_offset: -2,
            y_offset: -2,
            shift_fp: 8,
            bits: black_bits(),
        };
        let mut fb = Framebuffer::new();
        let outcome = draw_preview_in(
            &mut fb,
            CustomFontFile {
                file: &wide_fit,
                source: &source,
                identity: 1,
                cache: &mut cache.metrics,
                bitmaps: &mut glyphs,
                go_on: &mut || true,
                aborted: false,
                spacing: EvenSpacing::default(),
            },
            face,
            settings,
            bounds,
            "A",
        );
        assert_eq!(outcome, CustomPreviewOutcome::Drawn);
        for y in 0..fb.frame_height() {
            for x in 0..fb.frame_width() {
                if x < bounds.left as usize || x >= bounds.right as usize {
                    assert!(
                        fb.pixel(x, y),
                        "ink escaped horizontal bounds at ({x}, {y})"
                    );
                }
            }
        }

        // An 18 px wide letter plus READER_WRAP_SAFETY exceeds the 20 px box,
        // even though the unhinted pack metric claims width 4.
        let too_wide = MockGrayFace {
            metric: metric_record(4, 0, 4 << 4),
            width: 18,
            height: 2,
            x_offset: 0,
            y_offset: -2,
            shift_fp: 0,
            bits: black_bits(),
        };
        let mut fb = Framebuffer::new();
        let outcome = draw_preview_in(
            &mut fb,
            CustomFontFile {
                file: &too_wide,
                source: &source,
                identity: 2,
                cache: &mut cache.metrics,
                bitmaps: &mut glyphs,
                go_on: &mut || true,
                aborted: false,
                spacing: EvenSpacing::default(),
            },
            face,
            settings,
            bounds,
            "A",
        );
        assert_eq!(outcome, CustomPreviewOutcome::FailedAfterClear);
        for y in 0..fb.frame_height() {
            for x in 0..fb.frame_width() {
                if x < bounds.left as usize || x >= bounds.right as usize {
                    assert!(
                        fb.pixel(x, y),
                        "failed preview drew out of bounds at ({x}, {y})"
                    );
                }
            }
        }
    }
}
