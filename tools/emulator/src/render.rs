use display::fb::{Framebuffer, ImageRows};
#[cfg(feature = "gui")]
use display::{HEIGHT, WIDTH};
#[cfg(feature = "gui")]
use egui::{Color32, ColorImage};
use proto::image::dither::Ditherer;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use ui::{
    app_render::{
        render_request_with_hit_map as render_shared_request, render_sleep as render_shared_sleep,
        UiRenderModel,
    },
    hit_map::HitMap,
    UiBook, UiLibraryStatus, UiTocItem,
};

const DEMO_TITLE: &str = "Flowers for Algernon";
const DEMO_AUTHOR: &str = "Daniel Keyes";
const DEMO_CHAPTERS: [UiTocItem<'static>; 4] = [
    UiTocItem {
        title: "Bring Up",
        level: 1,
        page: 3,
        has_subsections: false,
        expanded: false,
        is_subsection: false,
        chapter: 0,
    },
    UiTocItem {
        title: "Architecture",
        level: 1,
        page: 9,
        has_subsections: false,
        expanded: false,
        is_subsection: false,
        chapter: 1,
    },
    UiTocItem {
        title: "Power",
        level: 1,
        page: 17,
        has_subsections: false,
        expanded: false,
        is_subsection: false,
        chapter: 2,
    },
    UiTocItem {
        title: "Next Phase",
        level: 1,
        page: 24,
        has_subsections: false,
        expanded: false,
        is_subsection: false,
        chapter: 3,
    },
];

/// A scenario's stand-in for the cover thumbnails the firmware keeps on the
/// card: one 1 bpp bitmap per [`proto::image::cover::CoverSlot`], white as 1,
/// built with the firmware's [`proto::image::cover::CoverScaler`] and
/// [`Ditherer`].
pub struct Cover {
    slots: [CoverBitmap; proto::image::cover::COVER_SLOT_COUNT],
}

struct CoverBitmap {
    size: (u16, u16),
    stride: usize,
    bits: Vec<u8>,
}

impl Cover {
    /// Reads an 8-bit gray PNG up to the primary cover slot box and builds
    /// all four pre-dithered slots using `CoverScaler` and `Ditherer`,
    /// matching firmware output.
    pub fn load(path: &Path) -> Result<Self, String> {
        use proto::image::cover::{
            fit_cover_slots, CoverScaler, CoverSlot, COVER_MAX_WIDTH, COVER_MIN_SIDE,
        };
        let file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let mut reader = png::Decoder::new(std::io::BufReader::new(file))
            .read_info()
            .map_err(|err| format!("{}: {err}", path.display()))?;
        let mut luma = vec![0u8; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut luma)
            .map_err(|err| format!("{}: {err}", path.display()))?;
        let (box_w, box_h) = CoverSlot::PortraitSleep.box_size();
        if info.color_type != png::ColorType::Grayscale
            || info.bit_depth != png::BitDepth::Eight
            || info.width < u32::from(COVER_MIN_SIDE)
            || info.height < u32::from(COVER_MIN_SIDE)
            || info.width > u32::from(box_w)
            || info.height > u32::from(box_h)
        {
            return Err(format!(
                "{}: a cover is an 8-bit gray PNG between {COVER_MIN_SIDE}x{COVER_MIN_SIDE} and {box_w}x{box_h}",
                path.display()
            ));
        }
        let src = (info.width as u16, info.height as u16);
        let sizes = fit_cover_slots(src.0, src.1)
            .ok_or_else(|| format!("{}: cover does not fit slot boxes", path.display()))?;
        let mut row_h = vec![0u32; usize::from(COVER_MAX_WIDTH)];
        let mut dither_one = |dst: (u16, u16)| -> Result<CoverBitmap, String> {
            let (dw, dh) = dst;
            let stride = usize::from(dw).div_ceil(8);
            let mut dither_scratch = vec![0u8; Ditherer::scratch_bytes(u32::from(dw))];
            let mut ditherer =
                Ditherer::new(&mut dither_scratch, u32::from(dw)).map_err(|e| format!("{e:?}"))?;
            let mut bits = vec![0u8; stride * usize::from(dh)];
            if dst == src {
                for (row, packed) in luma
                    .chunks_exact(usize::from(src.0))
                    .zip(bits.chunks_exact_mut(stride))
                {
                    ditherer.row(row, packed).map_err(|e| format!("{e:?}"))?;
                }
            } else {
                let mut scaler_scratch = vec![0u8; CoverScaler::scratch_bytes(dw)];
                let mut scaler = CoverScaler::new(&mut scaler_scratch, src, dst)
                    .ok_or_else(|| format!("{}: scaler init failed", path.display()))?;
                let mut out_luma = vec![0u8; usize::from(dw)];
                let mut row_idx = 0usize;
                for row in luma.chunks_exact(usize::from(src.0)) {
                    scaler.push_row(
                        row,
                        &mut row_h[..usize::from(dw)],
                        &mut out_luma,
                        |scaled| {
                            let packed = &mut bits[row_idx * stride..(row_idx + 1) * stride];
                            ditherer.row(scaled, packed).map_err(|e| format!("{e:?}"))?;
                            row_idx += 1;
                            Ok::<(), String>(())
                        },
                    )?;
                }
            }
            Ok(CoverBitmap {
                size: dst,
                stride,
                bits,
            })
        };
        let slots = [
            dither_one(sizes[0])?,
            dither_one(sizes[1])?,
            dither_one(sizes[2])?,
            dither_one(sizes[3])?,
        ];
        Ok(Self { slots })
    }

    fn slot_bitmap(&self, request: app_core::RenderRequest, sleep: bool) -> &CoverBitmap {
        let slot = proto::image::cover::CoverSlot::for_frame(
            app_core::is_portrait(request.orientation),
            sleep,
        );
        &self.slots[slot.index()]
    }

    /// Where a card book's frame shows the cover, by the firmware's rule:
    /// Home or the sleep screen, while the Images setting shows pictures.
    fn place(&self, request: app_core::RenderRequest, sleep: bool) -> Option<display::Rect> {
        if request.image_mode != app_core::ImageMode::Display {
            return None;
        }
        let bitmap = self.slot_bitmap(request, sleep);
        ui::app_render::cover_rect(request, sleep, bitmap.size)
    }

    fn draw(&self, fb: &mut Framebuffer, bitmap: &CoverBitmap, at: display::Rect) {
        fb.blit(
            i32::from(at.x),
            i32::from(at.y),
            ImageRows {
                width: usize::from(bitmap.size.0),
                stride: bitmap.stride,
                first_row: 0,
                bits: &bitmap.bits,
            },
        );
    }
}

/// What a scenario says of the card's books beyond their rows: the labels
/// and the cover the firmware would read from the card.
#[derive(Default)]
pub struct CardBook {
    pub title: Option<String>,
    pub author: Option<String>,
    pub cover: Option<Cover>,
}

impl CardBook {
    /// Puts the scenario's labels and cover size into `model` when the frame
    /// is a card book's, and returns the cover with where the frame shows it.
    fn dress<'a>(
        &'a self,
        model: &mut UiRenderModel<'a>,
        request: app_core::RenderRequest,
        sleep: bool,
    ) -> Option<(&'a Cover, &'a CoverBitmap, display::Rect)> {
        if !app_core::ReaderSource::from_book_id(request.book_id).is_sd() {
            return None;
        }
        if let Some(title) = &self.title {
            model.active_book.title = title;
        }
        if let Some(author) = &self.author {
            model.active_book.author = author;
        }
        let cover = self.cover.as_ref()?;
        let bitmap = cover.slot_bitmap(request, sleep);
        let at = cover.place(request, sleep)?;
        model.active_book.cover = Some(bitmap.size);
        Some((cover, bitmap, at))
    }
}

/// Draws the frame, and says whether it shows the card book's cover, which
/// the firmware's refresh planner treats as a picture.
#[expect(clippy::too_many_arguments)] // Framebuffer, state, request, library/TOC fixtures, font packs, card book, and hit-map sink.
pub fn render_request_with_hit_map(
    fb: &mut Framebuffer,
    state: &app_core::ReaderState,
    request: app_core::RenderRequest,
    library_entries: &[(String, bool)],
    open_row: Option<usize>,
    library_folder: &str,
    chapter_titles: &[String],
    font_packs: &[String],
    book: &CardBook,
    hit_map: &mut HitMap,
) -> bool {
    let rows = library_rows(library_entries, open_row);
    // The touch hub marks chapter breaks from the same rows Contents lists.
    let wants_chapters = request.view == app_core::AppView::Chapters
        || (request.view == app_core::AppView::Reading && request.reading_overlay.is_touch_hub());
    let sd_toc = wants_chapters
        .then(|| sd_chapter_storage(state, request, chapter_titles))
        .flatten();
    let mut model = demo_model(state, request, &rows, library_folder, &sd_toc);
    // The firmware resolves a card book's chapter title from the card. A
    // scenario that names its chapters stands in for that on the page.
    if request.view == app_core::AppView::Reading
        && app_core::ReaderSource::from_book_id(request.book_id).is_sd()
    {
        if let Some(title) = chapter_titles.get(usize::from(request.chapter)) {
            model.chapter_title = title;
        }
    }
    // A scenario that names its font packs shows the selected one's name.
    if let Some(name) = font_packs.get(usize::from(request.font_pack)) {
        model.custom_font_name = name;
    }
    let cover = book.dress(&mut model, request, false);
    render_shared_request(fb, request, &model, hit_map);
    let shows_cover = cover.is_some();
    if let Some((cover, bitmap, at)) = cover {
        cover.draw(fb, bitmap, at);
    }
    if request.view == app_core::AppView::Reading {
        if request.touch_reading_hub.type_sample() {
            // The stand-in page is already under the sheet, so the sample is
            // drawn over it, as the firmware draws a font pack's.
            ui::render::clear_settings_preview_area(
                fb,
                ui::app_render::type_sample_bounds(request),
            );
            ui::app_render::draw_type_sample(fb, request);
        } else if request.touch_reading_hub.relayout_pending() {
            ui::app_render::draw_type_relayout_notice(fb);
            // Nothing on the page can be tapped until its new type is ready.
            *hit_map = HitMap::empty_plate(request.orientation, request.view);
        }
    }
    shows_cover
}

/// The scenario's rows in the shape the shell draws them. `open_row` is the
/// row of this listing that holds the open book, when the book is in it.
fn library_rows(entries: &[(String, bool)], open_row: Option<usize>) -> Vec<ui::UiLibraryRow<'_>> {
    entries
        .iter()
        .enumerate()
        .map(|(row, (name, is_folder))| ui::UiLibraryRow {
            name: name.as_str(),
            is_folder: *is_folder,
            series: "",
            title_suffix: "",
            title_len: 0,
            volume: "",
            file_name: "",
            open: !*is_folder && open_row == Some(row),
        })
        .collect()
}

pub fn render_sleep(
    fb: &mut Framebuffer,
    state: &app_core::ReaderState,
    request: app_core::RenderRequest,
    library_entries: &[(String, bool)],
    open_row: Option<usize>,
    library_folder: &str,
    book: &CardBook,
) {
    let rows = library_rows(library_entries, open_row);
    let mut model = demo_model(state, request, &rows, library_folder, &None);
    let cover = book.dress(&mut model, request, true);
    render_shared_sleep(fb, request, &model);
    if let Some((cover, bitmap, at)) = cover {
        cover.draw(fb, bitmap, at);
    }
}

struct SdTocStorage<'a> {
    chapters: Vec<UiTocItem<'a>>,
    chapters_total: u16,
    chapter_subsections: &'a [u8],
}

fn sd_chapter_storage<'a>(
    state: &'a app_core::ReaderState,
    request: app_core::RenderRequest,
    chapter_titles: &'a [String],
) -> Option<SdTocStorage<'a>> {
    if !app_core::ReaderSource::from_book_id(request.book_id).is_sd() {
        return None;
    }
    let count = usize::from(state.sd_chapter_count);
    let mut chapters = Vec::with_capacity(count);
    for c in 0..count {
        let ch = c as u16;
        let is_subsection = state.is_chapter_subsection(ch);
        let has_subsections = state.chapter_has_subsections(ch);
        let page = state
            .sd_chapter_pages
            .get(c)
            .copied()
            .map(|p| u32::from(p) + 1)
            .unwrap_or(0);
        chapters.push(UiTocItem {
            title: chapter_titles.get(c).map(String::as_str).unwrap_or(""),
            level: if is_subsection { 2 } else { 1 },
            page,
            has_subsections,
            expanded: has_subsections && state.chapters_expanded == Some(ch),
            is_subsection,
            chapter: ch,
        });
    }
    Some(SdTocStorage {
        chapters,
        chapters_total: state.sd_chapter_count,
        chapter_subsections: &state.sd_chapter_subsections,
    })
}

#[cfg(feature = "gui")]
pub fn framebuffer_to_color_image(fb: &Framebuffer) -> ColorImage {
    let mut pixels = Vec::with_capacity(WIDTH * HEIGHT);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            pixels.push(if fb.native_pixel(x, y) {
                Color32::from_rgb(238, 236, 226)
            } else {
                Color32::from_rgb(22, 22, 20)
            });
        }
    }
    ColorImage {
        size: [WIDTH, HEIGHT],
        pixels,
    }
}

pub fn write_png(path: &Path, fb: &Framebuffer) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    encode_png(&mut writer, fb)?;
    Ok(())
}

pub fn write_presented_png(
    path: &Path,
    fb: &Framebuffer,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    encode_presented_png(&mut writer, fb)?;
    Ok(())
}

pub fn encode_png<W: Write>(writer: W, fb: &Framebuffer) -> Result<(), png::EncodingError> {
    let mut encoder = png::Encoder::new(writer, display::WIDTH as u32, display::HEIGHT as u32);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&grayscale_pixels(fb))
}

/// The framebuffer as the 8-bit grayscale pixel rows encode_png writes;
/// golden checks compare these decoded pixels, not encoded PNG bytes.
pub fn grayscale_pixels(fb: &Framebuffer) -> Vec<u8> {
    let mut data = Vec::with_capacity(display::WIDTH * display::HEIGHT);
    for y in 0..display::HEIGHT {
        for x in 0..display::WIDTH {
            data.push(if fb.native_pixel(x, y) { 0xEE } else { 0x18 });
        }
    }
    data
}

pub fn encode_presented_png<W: Write>(
    writer: W,
    fb: &Framebuffer,
) -> Result<(), png::EncodingError> {
    let mut encoder = png::Encoder::new(writer, display::WIDTH as u32, display::HEIGHT as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let mut data = Vec::with_capacity(display::WIDTH * display::HEIGHT * 4);
    for y in 0..display::HEIGHT {
        for x in 0..display::WIDTH {
            if fb.native_pixel(x, y) {
                data.extend_from_slice(&[238, 236, 226, 255]);
            } else {
                data.extend_from_slice(&[22, 22, 20, 255]);
            }
        }
    }
    writer.write_image_data(&data)
}

fn demo_model<'a>(
    state: &app_core::ReaderState,
    request: app_core::RenderRequest,
    library_entries: &'a [ui::UiLibraryRow<'a>],
    library_folder: &'a str,
    sd_toc: &'a Option<SdTocStorage<'a>>,
) -> UiRenderModel<'a> {
    // SD books take their title from the scanned entry, mirroring the
    // firmware's catalog labels; the built-in demo book keeps its own.
    let sd_entry = app_core::ReaderSource::from_book_id(request.book_id)
        .sd_index()
        .and_then(|index| library_entries.get(index as usize))
        .map(|row| row.name);
    let (title, author) = match sd_entry {
        Some(entry) => (entry, ""),
        None => (DEMO_TITLE, DEMO_AUTHOR),
    };
    let (chapters, chapters_total, chapter_subsections) = if let Some(toc) = sd_toc.as_ref() {
        (
            toc.chapters.as_slice(),
            toc.chapters_total,
            toc.chapter_subsections,
        )
    } else if app_core::ReaderSource::from_book_id(request.book_id).is_sd() {
        (&[][..], state.sd_chapter_count, &[][..])
    } else {
        (
            DEMO_CHAPTERS.as_slice(),
            DEMO_CHAPTERS.len() as u16,
            &[][..],
        )
    };
    let chapter_title = if request.view == app_core::AppView::Reading
        && !app_core::ReaderSource::from_book_id(request.book_id).is_sd()
    {
        DEMO_CHAPTERS
            .get(usize::from(request.chapter))
            .map(|c| c.title)
            .unwrap_or("")
    } else {
        ""
    };
    UiRenderModel {
        active_book: UiBook {
            title,
            author,
            progress_permille: progress_permille(request),
            cover: None,
        },
        library_status: if library_entries.is_empty() {
            UiLibraryStatus::Empty
        } else {
            UiLibraryStatus::Ready
        },
        library_entries,
        library_folder,
        // The emulator keeps the whole listing resident, so the window is the
        // full list starting at row 0.
        library_window_start: 0,
        chapters,
        chapters_window_start: 0,
        chapters_total,
        chapter_subsections,
        chapter_title,
        custom_font_name: if state.custom_font_available {
            "Custom Sans"
        } else {
            ""
        },
    }
}

fn progress_permille(request: app_core::RenderRequest) -> u16 {
    let total = if app_core::ReaderSource::from_book_id(request.book_id).is_sd() {
        24
    } else {
        4
    };
    (((request.page + request.chapter as u32) * 1000) / total).min(1000) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sd_contents_model_matches_loaded_chapter_count() {
        let mut state = app_core::ReaderState::boot();
        state = state.apply_library_event(
            app_core::ReducerContext::new(1, 4),
            app_core::LibraryEvent::Scanned {
                count: 1,
                catalog_epoch: 1,
            },
        );
        state = state.apply_library_event(
            app_core::ReducerContext::new(1, 4),
            app_core::LibraryEvent::Loaded {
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
            },
        );
        state.view = app_core::AppView::Chapters;

        let mut fb = Framebuffer::new();
        let mut hit_map = HitMap::EMPTY;
        render_request_with_hit_map(
            &mut fb,
            &state,
            state.render_request(app_core::RenderKind::Page),
            &[(String::from("SD Book 1"), false)],
            None,
            "",
            &[],
            &[],
            &CardBook::default(),
            &mut hit_map,
        );
        assert_eq!(
            hit_map
                .targets()
                .iter()
                .filter(|t| matches!(t.tap, Some(app_core::touch::UiAction::ListRow { .. })))
                .count(),
            1
        );

        // Synthetic chapters beyond 16 use empty titles so ui::render numbers them
        // dynamically (Chapter 17, Chapter 18, ...).
        state.sd_chapter_count = 18;
        let request = state.render_request(app_core::RenderKind::Page);
        let toc = sd_chapter_storage(&state, request, &[]).expect("sd chapters");
        assert_eq!(toc.chapters.len(), 18);
        assert!(toc.chapters[16].title.is_empty());
        assert!(toc.chapters[17].title.is_empty());

        // Offset zero means page one, but a chapter outside the offset
        // cache has no known page number.
        state.sd_chapter_count = (app_core::MAX_SD_CHAPTERS + 1) as u16;
        state.sd_chapter_pages[1] = 9;
        let request = state.render_request(app_core::RenderKind::Page);
        let toc = sd_chapter_storage(&state, request, &[]).expect("sd chapters");
        assert_eq!(toc.chapters[0].page, 1);
        assert_eq!(toc.chapters[1].page, 10);
        assert_eq!(toc.chapters[app_core::MAX_SD_CHAPTERS].page, 0);
    }
}
