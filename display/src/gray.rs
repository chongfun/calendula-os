//! The reading faces in black, gray and white, for panels that can show gray.
//!
//! Only the shapes are here. A face goes with the [`BitmapFont`] of the same
//! family, size, weight and style, which keeps the advances, kerning and line
//! height, so gray text breaks lines and pages where 1-bit text does.
//!
//! `tools/generate_gray.py` writes the tables and describes their format.

use crate::font::{BitmapFont, FontFamily, FontSize, FontStyle, FontWeight};

const RECORD_BYTES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    White,
    Gray,
    Black,
}

/// One glyph record for each codepoint of the matching [`BitmapFont`], then
/// the packed pixels.
pub struct GrayFont {
    data: &'static [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrayGlyph {
    pub width: u8,
    pub height: u8,
    pub x_offset: i8,
    pub y_offset: i8,
    /// How far right of the pen this must move, in 12.4 fixed-point pixels, to
    /// sit where the letter's outline does. Hinting moves the ink off it.
    pub shift_fp: i8,
    bits: &'static [u8],
}

impl GrayFont {
    /// The gray shape of `codepoint`. `None` when `font` lacks it, as it does
    /// the superscript digits it borrows from the small face.
    pub fn glyph(&self, font: &BitmapFont, codepoint: u16) -> Option<GrayGlyph> {
        let start = font.index_of(codepoint)? * RECORD_BYTES;
        let record = self.data.get(start..start + RECORD_BYTES)?;
        let offset = u32::from_le_bytes([record[0], record[1], record[2], 0]) as usize;
        let pixels = font.codepoints.len() * RECORD_BYTES;
        Some(GrayGlyph {
            width: record[3],
            height: record[4],
            x_offset: record[5] as i8,
            y_offset: record[6] as i8,
            shift_fp: record[7] as i8,
            bits: self.data.get(pixels + offset..)?,
        })
    }
}

impl GrayGlyph {
    pub fn has_ink(&self) -> bool {
        self.width != 0
    }

    /// Every pixel of the box, row by row from the top left.
    pub fn tones(&self) -> Tones {
        Tones {
            bits: self.bits,
            at: 0,
            left: usize::from(self.width) * usize::from(self.height),
        }
    }
}

/// Unpacks a glyph: white is `0`, black `10` and gray `11`, high bit first.
pub struct Tones {
    bits: &'static [u8],
    at: usize,
    left: usize,
}

impl Tones {
    fn bit(&mut self) -> Option<bool> {
        let byte = self.bits.get(self.at / 8)?;
        let bit = byte & (0x80 >> (self.at % 8)) != 0;
        self.at += 1;
        Some(bit)
    }
}

impl Iterator for Tones {
    type Item = Tone;

    fn next(&mut self) -> Option<Tone> {
        self.left = self.left.checked_sub(1)?;
        Some(if !self.bit()? {
            Tone::White
        } else if self.bit()? {
            Tone::Gray
        } else {
            Tone::Black
        })
    }
}

/// Places the letters of a line on whole pixels so the gaps look even.
///
/// Rounding each letter alone lets one land early and the next late. Half of
/// each letter's rounding error carries to the next, so neighbors round the
/// same way. Start a new one for each line.
#[derive(Clone, Copy, Debug, Default)]
pub struct EvenSpacing {
    error_fp: i32,
}

impl EvenSpacing {
    /// The whole pixel to draw `glyph` from, for a pen at `pen_fp` in 12.4
    /// fixed-point pixels. The pen itself must not move.
    pub fn place(&mut self, pen_fp: i32, glyph: &GrayGlyph) -> i32 {
        if !glyph.has_ink() {
            self.error_fp = 0;
            return (pen_fp + 8) >> 4;
        }
        let want_fp = pen_fp + i32::from(glyph.shift_fp);
        let at = (2 * want_fp + self.error_fp + 16) >> 5;
        self.error_fp = at * 16 - want_fp;
        at
    }
}

macro_rules! face {
    ($name:literal) => {{
        static FACE: GrayFont = GrayFont {
            data: include_bytes!(concat!("gray/", $name, ".bin")),
        };
        &FACE
    }};
}

/// The gray shapes that go with [`crate::font::family_weighted`]'s face for
/// the same settings. `None` for a custom font, which has only 1-bit shapes.
pub fn gray_weighted(
    family: FontFamily,
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> Option<&'static GrayFont> {
    use {FontSize::*, FontStyle::*, FontWeight::*};
    Some(match family {
        FontFamily::Literata => match (size, weight, style) {
            (Small, Normal, Regular) => face!("literata_19_regular"),
            (Small, Normal, Italic) => face!("literata_19_italic"),
            (Small, Heavy, Regular) => face!("literata_19_semibold"),
            (Small, Heavy, Italic) => face!("literata_19_semibold_italic"),
            (Small, _, Bold) => face!("literata_19_bold"),
            (Small, _, BoldItalic) => face!("literata_19_bold_italic"),
            (Medium, Normal, Regular) => face!("literata_22_regular"),
            (Medium, Normal, Italic) => face!("literata_22_italic"),
            (Medium, Heavy, Regular) => face!("literata_22_semibold"),
            (Medium, Heavy, Italic) => face!("literata_22_semibold_italic"),
            (Medium, _, Bold) => face!("literata_22_bold"),
            (Medium, _, BoldItalic) => face!("literata_22_bold_italic"),
            (Large, Normal, Regular) => face!("literata_26_regular"),
            (Large, Normal, Italic) => face!("literata_26_italic"),
            (Large, Heavy, Regular) => face!("literata_26_semibold"),
            (Large, Heavy, Italic) => face!("literata_26_semibold_italic"),
            (Large, _, Bold) => face!("literata_26_bold"),
            (Large, _, BoldItalic) => face!("literata_26_bold_italic"),
        },
        // Merriweather has no semibold, so heavy text is bold.
        FontFamily::Merriweather => match (size, weight, style) {
            (Small, Normal, Regular) => face!("merriweather_19_regular"),
            (Small, Normal, Italic) => face!("merriweather_19_italic"),
            (Small, _, Regular | Bold) => face!("merriweather_19_bold"),
            (Small, _, Italic | BoldItalic) => face!("merriweather_19_bold_italic"),
            (Medium, Normal, Regular) => face!("merriweather_22_regular"),
            (Medium, Normal, Italic) => face!("merriweather_22_italic"),
            (Medium, _, Regular | Bold) => face!("merriweather_22_bold"),
            (Medium, _, Italic | BoldItalic) => face!("merriweather_22_bold_italic"),
            (Large, Normal, Regular) => face!("merriweather_26_regular"),
            (Large, Normal, Italic) => face!("merriweather_26_italic"),
            (Large, _, Regular | Bold) => face!("merriweather_26_bold"),
            (Large, _, Italic | BoldItalic) => face!("merriweather_26_bold_italic"),
        },
        FontFamily::Custom => return None,
    })
}
