use display::fb::Framebuffer;
use fw_common::RenderRequest;
use reader_cache::store::ReaderStore;

pub(crate) use storage::views::{
    custom_face_on_card, overlay_settings_custom_preview_from_root, pending_type_plate_reads_card,
    reader_page_has_images, reader_page_has_pictures, reader_section_loads_quickly,
    reader_shows_plate, render_sleep, render_sleep_blank, settings_custom_preview_on_card,
};

pub(crate) fn render_with_hit_map(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    hit_map: &mut ui::hit_map::HitMap,
) {
    storage::views::render_with_hit_map(fb, request, sd_library, hit_map);
}

#[expect(clippy::too_many_arguments)] // Framebuffer, request, store, fonts, root, band buffer, custom flag, and hit map; fires in every S3 build.
pub(crate) fn render_reader_from_root_with_hit_map<D: embedded_sdmmc::BlockDevice>(
    fb: &mut Framebuffer,
    request: RenderRequest,
    sd_library: &ReaderStore,
    fonts: storage::custom_font::FontCaches<'_>,
    root: &storage::card::Root<'_, D>,
    band: &mut [u8],
    custom: bool,
    hit_map: &mut ui::hit_map::HitMap,
) {
    storage::views::render_reader_from_root_with_hit_map(
        fb, request, sd_library, fonts, root, band, custom, clock_us, hit_map,
    );
}

fn clock_us() -> u64 {
    embassy_time::Instant::now().as_micros()
}
