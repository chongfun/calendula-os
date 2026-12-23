use crate::RenderRequest;
use display::fb::Framebuffer;
use display::render::{draw_ascii, fill_rect, stroke_rect};
use display::Rect;
use reader_cache::store::ReaderStore;

pub(crate) use storage::views::{
    custom_face_on_card, overlay_settings_custom_preview_from_root, reader_page_has_images,
    reader_page_has_pictures, reader_section_loads_quickly, reader_shows_plate, render_sleep,
    render_sleep_blank, settings_custom_preview_on_card,
};

use crate::custom_font::{FontCaches, GlyphCache, MetricCache};

/// Glyph bitmaps for pages drawn in the SD face. The X4 keeps one cache
/// resident, so a page finds the glyphs the page before it read. The X3
/// has no static RAM for that, and its cache lasts one draw on the stack.
pub(crate) struct GlyphStore {
    #[cfg(not(feature = "device-x3"))]
    resident: &'static mut GlyphCache,
}

impl GlyphStore {
    /// Claims the resident cache. The display task calls this once.
    pub(crate) fn take() -> Self {
        #[cfg(not(feature = "device-x3"))]
        {
            static GLYPHS: static_cell::ConstStaticCell<GlyphCache> =
                static_cell::ConstStaticCell::new(GlyphCache::new());
            Self {
                resident: GLYPHS.take(),
            }
        }
        #[cfg(feature = "device-x3")]
        Self {}
    }

    /// Runs `draw` with the cache.
    // Out of line: on the X3 this frame holds the cache.
    #[inline(never)]
    pub(crate) fn with<R>(&mut self, draw: impl FnOnce(&mut GlyphCache) -> R) -> R {
        #[cfg(not(feature = "device-x3"))]
        {
            draw(self.resident)
        }
        #[cfg(feature = "device-x3")]
        {
            let mut page = GlyphCache::new();
            draw(&mut page)
        }
    }
}

/// The font caches the display task owns.
pub(crate) struct Fonts<'a> {
    pub(crate) metrics: &'a mut MetricCache,
    pub(crate) glyphs: &'a mut GlyphStore,
}

const SHOW_INPUT_DEBUG: bool = false;

pub(crate) fn render(fb: &mut Framebuffer, request: RenderRequest, sd_library: &ReaderStore) {
    storage::views::render(fb, request, sd_library);
    if SHOW_INPUT_DEBUG {
        draw_input_sample(fb, request);
    }
}

pub(crate) fn render_sd_reading_while(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    go_on: impl FnMut() -> bool,
) -> bool {
    let finished = storage::views::render_sd_reading_while(fb, request, sd_library, go_on);
    if SHOW_INPUT_DEBUG {
        draw_input_sample(fb, request);
    }
    finished
}

pub(crate) fn page_can_be_staged(request: RenderRequest, sd_library: &ReaderStore) -> bool {
    !SHOW_INPUT_DEBUG && storage::views::page_can_be_staged(request, sd_library)
}

pub(crate) fn render_reader_from_root(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: FontCaches<'_>,
    root: &crate::sd_session::SdRoot<'_>,
    band: &mut [u8],
    custom: bool,
) {
    storage::views::render_reader_from_root(
        fb, request, sd_library, fonts, root, band, custom, clock_us,
    );
}

/// A text page in the SD face, drawn from the card ahead of its press.
/// False when `go_on` stopped it.
pub(crate) fn render_custom_page_while(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: FontCaches<'_>,
    root: &crate::sd_session::SdRoot<'_>,
    go_on: impl FnMut() -> bool,
) -> bool {
    storage::views::render_reader_from_root_while(
        fb,
        request,
        sd_library,
        fonts,
        root,
        &mut [],
        true,
        clock_us,
        go_on,
    )
}

fn clock_us() -> u64 {
    embassy_time::Instant::now().as_micros()
}

fn draw_input_sample(fb: &mut Framebuffer, request: RenderRequest) {
    fill_rect(fb, Rect::new(488, 104, 220, 64), true);
    stroke_rect(fb, Rect::new(488, 104, 220, 64), false);
    draw_ascii(fb, "LAST", 504, 120, false);
    draw_ascii(fb, button_label(request.last_button), 552, 120, false);
}

fn button_label(button: Option<crate::Button>) -> &'static str {
    match button {
        Some(crate::Button::Power) => "POWER",
        Some(crate::Button::Back) => "BACK",
        Some(crate::Button::Confirm) => "OK",
        Some(crate::Button::Previous) => "PREV",
        Some(crate::Button::Next) => "NEXT",
        Some(crate::Button::PagePrevious) => "PAGE-",
        Some(crate::Button::PageNext) => "PAGE+",
        None => "NONE",
    }
}
