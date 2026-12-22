//! The `X4FT` file, laid out as `tools/build_font_pack.py` lays it out.
//! `proto::font_pack` reads it on the device.

use std::{rc::Rc, sync::Arc};

use harfrust::font::{Blob, Font};
use proto::font_pack::{
    font_pack_codepoint_index, FONT_PACK_FACE_BOLD, FONT_PACK_FACE_RECORD_BYTES,
    FONT_PACK_FACE_REGULAR, FONT_PACK_HEADER_BYTES, FONT_PACK_KERNING_BYTES, FONT_PACK_MAGIC,
    FONT_PACK_MAX_NAME_BYTES, FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM,
    FONT_PACK_SIZE_SMALL, FONT_PACK_VERSION,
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
const READER_GLYPH_BYTES: usize = 512;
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

pub fn codepoints() -> impl Iterator<Item = u16> {
    (0..=u16::MAX).filter(|&codepoint| font_pack_codepoint_index(codepoint).is_some())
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
        let identity = blake2s_64(&out);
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

/// BLAKE2s with an 8 byte digest and no key (RFC 7693). The one hash a pack
/// needs is short enough to keep here.
pub(crate) fn blake2s_64(data: &[u8]) -> [u8; 8] {
    const IV: [u32; 8] = [
        0x6A09_E667,
        0xBB67_AE85,
        0x3C6E_F372,
        0xA54F_F53A,
        0x510E_527F,
        0x9B05_688C,
        0x1F83_D9AB,
        0x5BE0_CD19,
    ];
    const ORDER: [[usize; 16]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
        [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
        [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
        [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
        [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
        [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
        [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
        [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
        [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    ];
    const MIX: [[usize; 4]; 8] = [
        [0, 4, 8, 12],
        [1, 5, 9, 13],
        [2, 6, 10, 14],
        [3, 7, 11, 15],
        [0, 5, 10, 15],
        [1, 6, 11, 12],
        [2, 7, 8, 13],
        [3, 4, 9, 14],
    ];
    let mut state = IV;
    state[0] ^= 0x0101_0000 | 8;
    let blocks = data.len().div_ceil(64).max(1);
    for index in 0..blocks {
        let chunk = &data[index * 64..data.len().min(index * 64 + 64)];
        let mut block = [0u8; 64];
        block[..chunk.len()].copy_from_slice(chunk);
        let word = |i: usize| u32::from_le_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        let read = (index * 64 + chunk.len()) as u64;
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(&state);
        v[8..].copy_from_slice(&IV);
        v[12] ^= read as u32;
        v[13] ^= (read >> 32) as u32;
        if index + 1 == blocks {
            v[14] = !v[14];
        }
        for order in &ORDER {
            for (pair, &[a, b, c, d]) in order.chunks(2).zip(&MIX) {
                v[a] = v[a].wrapping_add(v[b]).wrapping_add(word(pair[0]));
                v[d] = (v[d] ^ v[a]).rotate_right(16);
                v[c] = v[c].wrapping_add(v[d]);
                v[b] = (v[b] ^ v[c]).rotate_right(12);
                v[a] = v[a].wrapping_add(v[b]).wrapping_add(word(pair[1]));
                v[d] = (v[d] ^ v[a]).rotate_right(8);
                v[c] = v[c].wrapping_add(v[d]);
                v[b] = (v[b] ^ v[c]).rotate_right(7);
            }
        }
        for i in 0..8 {
            state[i] ^= v[i] ^ v[i + 8];
        }
    }
    let mut digest = [0; 8];
    digest[..4].copy_from_slice(&state[0].to_le_bytes());
    digest[4..].copy_from_slice(&state[1].to_le_bytes());
    digest
}
