//! The `X4FT` file, laid out as `tools/build_font_pack.py` lays it out.
//! `proto::font_pack` reads it on the device.

use std::{rc::Rc, sync::Arc};

use harfrust::font::{Blob, Font};
pub use proto::font_pack::font_pack_codepoints as codepoints;
use proto::font_pack::{
    FontPackHasher, FONT_PACK_FACE_BOLD, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_FACE_REGULAR,
    FONT_PACK_HEADER_BYTES, FONT_PACK_KERNING_BYTES, FONT_PACK_MAGIC, FONT_PACK_MAX_NAME_BYTES,
    FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL,
    FONT_PACK_VERSION,
};
use skrifa::{raw::TableProvider, FontRef, MetadataProvider};

use crate::{glyph::SizedFace, kerning::Kerning};

/// Pixel size, line height and baseline, as the built-in reading faces have
/// them.
pub const SIZES: [(u8, u8, u8); 3] = [
    (FONT_PACK_SIZE_SMALL, 26, 20),
    (FONT_PACK_SIZE_MEDIUM, 30, 23),
    (FONT_PACK_SIZE_LARGE, 36, 27),
];
/// The largest bitmap the reader draws (`MAX_GLYPH_BYTES` in
/// `storage/src/custom_font.rs`). It leaves a larger glyph out.
pub(crate) const READER_GLYPH_BYTES: usize = 512;
/// These have a place in every pack. When a font does not draw them, an empty
/// entry lets the reader raise a plain digit instead.
const SUPERSCRIPTS: [u16; 3] = [0x00B2, 0x00B3, 0x00B9];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum FontError {
    /// Not a font, or cut short.
    Damaged = 1,
    /// A web font, which is compressed.
    WebFont = 2,
    /// A font with no outlines or no letters to look up.
    NoOutlines = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackError {
    NoRegular,
    NameEmpty,
    NameTooLong,
    /// A glyph is over 255 pixels on a side.
    GlyphTooLarge {
        style: u8,
        codepoint: u16,
    },
}

/// A font file that has been looked at and can be drawn from.
pub struct Source {
    data: Arc<Vec<u8>>,
    shaping: Font,
}

impl Source {
    pub fn new(data: Vec<u8>) -> Result<Self, FontError> {
        if data.starts_with(b"wOFF") || data.starts_with(b"wOF2") {
            return Err(FontError::WebFont);
        }
        // The first face of a collection, which is the one the tool takes.
        let font = FontRef::from_index(&data, 0).map_err(|_| FontError::Damaged)?;
        let whole = font.table_directory().table_records().iter().all(|table| {
            u64::from(table.offset()) + u64::from(table.length()) <= data.len() as u64
        });
        if !whole || font.head().is_err() || font.hmtx().is_err() {
            return Err(FontError::Damaged);
        }
        if font.outline_glyphs().format().is_none() || !font.charmap().has_map() {
            return Err(FontError::NoOutlines);
        }
        let data = Arc::new(data);
        // Both crates read the same copy of the file.
        let shaping = Font::new(Blob::Shared(data.clone()), 0).ok_or(FontError::Damaged)?;
        Ok(Self { data, shaping })
    }

    fn font(&self) -> FontRef<'_> {
        FontRef::from_index(&self.data, 0).expect("read once already")
    }
}

/// The chosen files by style, in the order of the pack's style numbers:
/// regular, italic, bold, bold italic.
pub type Sources = [Option<Source>; 4];

pub struct Pack {
    pub bytes: Vec<u8>,
    /// Glyphs the reader will leave out because they are too big for it.
    pub too_big: u16,
}

#[derive(Default)]
struct Face {
    metrics: Vec<u8>,
    bitmap: Vec<u8>,
    kerning: Vec<u8>,
    too_big: u16,
}

/// The faces a pack holds, by size and then style.
pub const FACES: usize = SIZES.len() * 4;

/// A pack being made. Drawing a face can take a good part of a second, so the
/// page calls [`Build::step`] once a face and stays usable in between.
pub struct Build {
    name: String,
    faces: Vec<Rc<Face>>,
}

impl Build {
    pub fn new(sources: &Sources, name: &str) -> Result<Self, PackError> {
        let name = name.trim();
        if sources[0].is_none() {
            return Err(PackError::NoRegular);
        }
        if name.is_empty() {
            return Err(PackError::NameEmpty);
        }
        if name.len() > FONT_PACK_MAX_NAME_BYTES {
            return Err(PackError::NameTooLong);
        }
        Ok(Self {
            name: name.into(),
            faces: Vec::new(),
        })
    }

    /// Draws one more face. Answers the pack after the last one.
    pub fn step(&mut self, sources: &Sources) -> Result<Option<Pack>, PackError> {
        let (size, style) = (self.faces.len() / 4, self.faces.len() % 4);
        // A borrowed style is the same file at the same size, already drawn.
        let from = drawn_by(sources, style);
        let face =
            if from < style {
                self.faces[size * 4 + from].clone()
            } else {
                let source = sources[from].as_ref().ok_or(PackError::NoRegular)?;
                Rc::new(source.face(SIZES[size].0).map_err(|codepoint| {
                    PackError::GlyphTooLarge {
                        style: style as u8,
                        codepoint,
                    }
                })?)
            };
        self.faces.push(face);
        Ok((self.faces.len() == FACES).then(|| self.finish(sources)))
    }

    fn finish(&self, sources: &Sources) -> Pack {
        let codepoints: Vec<u16> = codepoints().collect();
        let name = self.name.as_bytes();
        let codepoints_at = FONT_PACK_HEADER_BYTES + FACES * FONT_PACK_FACE_RECORD_BYTES;
        let name_at = codepoints_at + codepoints.len() * 2;
        let data_at = name_at + name.len();

        let mut records = Vec::new();
        let mut data = Vec::new();
        for (index, face) in self.faces.iter().enumerate() {
            let (px, line_height, baseline) = SIZES[index / 4];
            let style = index % 4;
            records.extend([px, style as u8, line_height, baseline]);
            records.extend(u32::from(sources[style].is_none()).to_le_bytes());
            for (bytes, unit) in [
                (&face.metrics, FONT_PACK_METRIC_BYTES),
                (&face.bitmap, 1),
                (&face.kerning, FONT_PACK_KERNING_BYTES),
            ] {
                records.extend(((data_at + data.len()) as u32).to_le_bytes());
                records.extend(((bytes.len() / unit) as u32).to_le_bytes());
                data.extend_from_slice(bytes);
            }
            records.extend([0; 32]);
        }

        let total = data_at + data.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(FONT_PACK_MAGIC);
        out.extend(FONT_PACK_VERSION.to_le_bytes());
        out.extend((FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
        out.extend((total as u32).to_le_bytes());
        // The identity goes here: the hash of the file with these at zero.
        out.extend([0; 8]);
        out.extend((FACES as u16).to_le_bytes());
        out.extend((codepoints.len() as u16).to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        let own = (0..4).filter(|&style| sources[style].is_some());
        out.extend(own.map(|style| 1u16 << style).sum::<u16>().to_le_bytes());
        for at in [FONT_PACK_HEADER_BYTES, codepoints_at, name_at, data_at] {
            out.extend((at as u32).to_le_bytes());
        }
        out.resize(FONT_PACK_HEADER_BYTES, 0);
        out.extend(records);
        out.extend(codepoints.iter().flat_map(|c| c.to_le_bytes()));
        out.extend_from_slice(name);
        out.extend(data);
        let mut hasher = FontPackHasher::default();
        hasher.update(&out);
        let identity = hasher.finish().to_le_bytes();
        out[12..20].copy_from_slice(&identity);
        Pack {
            bytes: out,
            too_big: self.faces.iter().map(|face| face.too_big).sum(),
        }
    }
}

/// The style whose file draws `style`. A missing one borrows the closest.
fn drawn_by(sources: &Sources, style: usize) -> usize {
    let bold = usize::from(FONT_PACK_FACE_BOLD);
    let has = |style: usize| sources[style].is_some();
    match style {
        _ if has(style) => style,
        3 if has(bold) => bold,
        _ => usize::from(FONT_PACK_FACE_REGULAR),
    }
}

/// Draws a whole pack in one go.
pub fn build(sources: &Sources, name: &str) -> Result<Pack, PackError> {
    let mut build = Build::new(sources, name)?;
    loop {
        if let Some(pack) = build.step(sources)? {
            return Ok(pack);
        }
    }
}

impl Source {
    /// Fails with the codepoint that does not fit.
    fn face(&self, px: u8) -> Result<Face, u16> {
        let sized = SizedFace::new(&self.shaping, self.font(), px);
        let mut face = Face::default();
        for codepoint in codepoints() {
            if SUPERSCRIPTS.contains(&codepoint) && !sized.has(codepoint) {
                face.metrics.extend([0; FONT_PACK_METRIC_BYTES]);
                continue;
            }
            let glyph = sized.glyph(codepoint).map_err(|_| codepoint)?;
            let metrics = &mut face.metrics;
            metrics.extend((face.bitmap.len() as u32).to_le_bytes());
            // 255 rows of 32 bytes at most, so this always fits.
            metrics.extend((glyph.rows.len() as u16).to_le_bytes());
            metrics.extend([glyph.width, glyph.height]);
            metrics.extend([glyph.x_offset as u8, glyph.y_offset as u8]);
            metrics.extend(glyph.advance.to_le_bytes());
            face.too_big += u16::from(glyph.rows.len() > READER_GLYPH_BYTES);
            face.bitmap.extend(glyph.rows);
        }
        for pair in Kerning::new(&self.font()).pairs(px) {
            face.kerning.extend(pair.left.to_le_bytes());
            face.kerning.extend(pair.right.to_le_bytes());
            face.kerning.extend(pair.adjust.to_le_bytes());
        }
        Ok(face)
    }

    /// How many of the pack's characters this font has.
    pub fn covered(&self) -> usize {
        let font = self.font();
        let charmap = font.charmap();
        codepoints()
            .filter(|&codepoint| charmap.map(u32::from(codepoint)).is_some())
            .count()
    }
}
