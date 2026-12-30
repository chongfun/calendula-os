//! The font studio behind `web/fonts.html`: font files in, a `CUSTOM.FNT`
//! pack out, all in the browser. `docs/CUSTOM_FONTS.md` has the user's side.
//!
//! The exported functions have no wasm imports and pass numbers and pointers,
//! as the emulator's do. The page writes a file into `x4f_font_buffer`, then
//! steps a build until it answers something other than [`WORKING`].

pub mod glyph;
pub mod kerning;
pub mod pack;
pub mod preview;
mod raster;
#[cfg(test)]
mod tests;

use std::cell::RefCell;

use pack::{Build, Pack, PackError, Source, Sources};

const DONE: u32 = 0;
const NO_REGULAR: u32 = 1;
const NAME_EMPTY: u32 = 2;
const NAME_TOO_LONG: u32 = 3;
const GLYPH_TOO_LARGE: u32 = 4;
/// There is more to draw.
const WORKING: u32 = 5;

/// Longer than any name a pack takes, so the page can hand over a long one
/// and be told so.
const NAME_BUFFER: usize = 1024;

struct Studio {
    file: Vec<u8>,
    name: [u8; NAME_BUFFER],
    sources: Sources,
    build: Option<Build>,
    pack: Option<Pack>,
    preview: Vec<u8>,
    /// Style and codepoint of the glyph that did not fit.
    problem: u32,
}

thread_local! {
    static STUDIO: RefCell<Studio> = const {
        RefCell::new(Studio {
            file: Vec::new(),
            name: [0; NAME_BUFFER],
            sources: [None, None, None, None],
            build: None,
            pack: None,
            preview: Vec::new(),
            problem: 0,
        })
    };
}

fn with<T>(f: impl FnOnce(&mut Studio) -> T) -> T {
    STUDIO.with_borrow_mut(f)
}

/// Where the page writes a font file of `len` bytes.
#[no_mangle]
pub extern "C" fn x4f_font_buffer(len: usize) -> *mut u8 {
    with(|studio| {
        studio.file = vec![0; len];
        studio.file.as_mut_ptr()
    })
}

/// Uses the file in the buffer for `style`. Answers 0, or a `FontError`.
#[no_mangle]
pub extern "C" fn x4f_font_set(style: usize) -> u32 {
    with(|studio| {
        studio.build = None;
        studio.pack = None;
        let file = std::mem::take(&mut studio.file);
        let Some(slot) = studio.sources.get_mut(style) else {
            return pack::FontError::Damaged as u32;
        };
        match Source::new(file) {
            Ok(source) => {
                *slot = Some(source);
                0
            }
            Err(error) => {
                *slot = None;
                error as u32
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn x4f_font_clear(style: usize) {
    with(|studio| {
        studio.build = None;
        studio.pack = None;
        if let Some(slot) = studio.sources.get_mut(style) {
            *slot = None;
        }
    });
}

/// How many of a pack's characters the font for `style` has.
#[no_mangle]
pub extern "C" fn x4f_font_covered(style: usize) -> usize {
    with(|studio| {
        let source = studio.sources.get(style).and_then(Option::as_ref);
        source.map_or(0, Source::covered)
    })
}

#[no_mangle]
pub extern "C" fn x4f_name_buffer() -> *mut u8 {
    with(|studio| studio.name.as_mut_ptr())
}

#[no_mangle]
pub extern "C" fn x4f_name_buffer_len() -> usize {
    NAME_BUFFER
}

fn refusal(studio: &mut Studio, error: PackError) -> u32 {
    studio.build = None;
    match error {
        PackError::NoRegular => NO_REGULAR,
        PackError::NameEmpty => NAME_EMPTY,
        PackError::NameTooLong => NAME_TOO_LONG,
        PackError::GlyphTooLarge { style, codepoint } => {
            studio.problem = u32::from(style) << 16 | u32::from(codepoint);
            GLYPH_TOO_LARGE
        }
    }
}

/// Starts a pack from the chosen fonts and the first `name_len` bytes of the
/// name buffer.
#[no_mangle]
pub extern "C" fn x4f_build_start(name_len: usize) -> u32 {
    with(|studio| {
        studio.pack = None;
        let name = &studio.name[..name_len.min(NAME_BUFFER)];
        // A name the page cut in the middle of a letter is too long anyway.
        let name = String::from_utf8_lossy(name);
        match Build::new(&studio.sources, &name) {
            Ok(build) => {
                studio.build = Some(build);
                WORKING
            }
            Err(error) => refusal(studio, error),
        }
    })
}

/// Draws one of the pack's `x4f_build_steps` faces.
#[no_mangle]
pub extern "C" fn x4f_build_step() -> u32 {
    with(|studio| {
        let Some(build) = &mut studio.build else {
            return NO_REGULAR;
        };
        match build.step(&studio.sources) {
            Ok(None) => WORKING,
            Ok(pack) => {
                studio.build = None;
                studio.pack = pack;
                DONE
            }
            Err(error) => refusal(studio, error),
        }
    })
}

#[no_mangle]
pub extern "C" fn x4f_build_steps() -> usize {
    pack::FACES
}

/// The glyph that did not fit: its style times 65536, plus its codepoint.
#[no_mangle]
pub extern "C" fn x4f_problem() -> u32 {
    with(|studio| studio.problem)
}

#[no_mangle]
pub extern "C" fn x4f_pack() -> *const u8 {
    with(|studio| {
        studio
            .pack
            .as_ref()
            .map_or(std::ptr::null(), |pack| pack.bytes.as_ptr())
    })
}

#[no_mangle]
pub extern "C" fn x4f_pack_len() -> usize {
    with(|studio| studio.pack.as_ref().map_or(0, |pack| pack.bytes.len()))
}

/// Glyphs in the pack that the reader will leave out for their size.
#[no_mangle]
pub extern "C" fn x4f_pack_too_big() -> u32 {
    with(|studio| studio.pack.as_ref().map_or(0, |pack| pack.too_big.into()))
}

/// Draws a sample in `size` (0 to 2) and `style`, and answers its height. The
/// pixels are RGBA at `x4f_preview`, in rows of `x4f_preview_width`.
#[no_mangle]
pub extern "C" fn x4f_preview_draw(size: usize, style: usize) -> usize {
    with(|studio| {
        let drawn = studio.pack.as_ref().filter(|_| size < 3 && style < 4);
        studio.preview = drawn
            .and_then(|pack| preview::draw(&pack.bytes, size * 4 + style))
            .unwrap_or_default();
        studio.preview.len() / (preview::WIDTH * 4)
    })
}

#[no_mangle]
pub extern "C" fn x4f_preview() -> *const u8 {
    with(|studio| studio.preview.as_ptr())
}

#[no_mangle]
pub extern "C" fn x4f_preview_width() -> usize {
    preview::WIDTH
}
