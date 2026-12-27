//! The reading faces in black, gray and white, for panels that can show gray.
//!
//! Only the shapes are here. A face goes with the [`BitmapFont`] of the same
//! family, size, weight and style, which keeps the advances, kerning and line
//! height, so gray text breaks lines and pages where 1-bit text does.
//!
//! `tools/generate_gray.py` writes the tables and describes their format.

use crate::fb::Framebuffer;
use crate::font::{
    draw_char_fp, fixed_round, BitmapFont, FontFamily, FontSize, FontStyle, FontWeight,
};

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
pub struct GrayGlyph<'a> {
    pub width: u8,
    pub height: u8,
    pub x_offset: i8,
    pub y_offset: i8,
    /// How far right of the pen this must move, in 12.4 fixed-point pixels, to
    /// sit where the letter's outline does. Hinting moves the ink off it.
    pub shift_fp: i8,
    /// The pixels, packed as [`Tones`] reads them.
    pub bits: &'a [u8],
}

impl GrayFont {
    /// The gray shape of `codepoint`. `None` when `font` lacks it, as it does
    /// the superscript digits it borrows from the small face.
    pub fn glyph(&self, font: &BitmapFont, codepoint: u16) -> Option<GrayGlyph<'static>> {
        self.glyph_at(font, font.index_of(codepoint)?)
    }

    fn glyph_at(&self, font: &BitmapFont, index: usize) -> Option<GrayGlyph<'static>> {
        let start = index * RECORD_BYTES;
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

/// The largest glyph box, in pixels a side.
const MAX_SIDE: usize = 40;

/// One tone of a glyph as [`Framebuffer::blit_bitmap`] takes it.
type Mask = [u8; MASK_BYTES];
const MASK_BYTES: usize = MAX_SIDE * MAX_SIDE / 8;

/// The whole pixels in the next eight bits of a glyph.
#[derive(Clone, Copy)]
struct Step {
    pixels: u8,
    bits: u8,
    /// Leftmost pixel in the high bit.
    black: u8,
    gray: u8,
}

/// One [`Step`] for each value of those bits.
static STEPS: [Step; 256] = {
    let mut steps = [Step {
        pixels: 0,
        bits: 0,
        black: 0,
        gray: 0,
    }; 256];
    let mut value = 0;
    while value < 256 {
        let step = &mut steps[value];
        while step.bits < 8 {
            let left = (value << step.bits) as u8;
            if left & 0x80 == 0 {
                step.bits += 1;
            } else if step.bits == 7 {
                // The pixel's second bit is in the next byte.
                break;
            } else {
                if left & 0x40 == 0 {
                    step.black |= 0x80 >> step.pixels;
                } else {
                    step.gray |= 0x80 >> step.pixels;
                }
                step.bits += 2;
            }
            step.pixels += 1;
        }
        value += 1;
    }
    steps
};

impl<'a> GrayGlyph<'a> {
    /// The black and the gray pixels. `None` for a box with no pixels or over
    /// [`MAX_SIDE`].
    fn masks(&self) -> Option<(Mask, Mask)> {
        let (width, height) = (usize::from(self.width), usize::from(self.height));
        if width == 0 || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        let stride = width.div_ceil(8);
        let (mut black, mut gray) = ([0; MASK_BYTES], [0; MASK_BYTES]);
        let mut bytes = self.bits.iter();
        // Unread bits, first one at the top.
        let (mut window, mut held) = (0u32, 0);
        let end = height * stride;
        let (mut row, mut x) = (0, 0);
        while row < end {
            if held < 8 {
                // Zeros past the end read as white.
                window |= u32::from(bytes.next().copied().unwrap_or(0)) << (24 - held);
                held += 8;
            }
            let step = &STEPS[(window >> 24) as usize];
            window <<= step.bits;
            held -= u32::from(step.bits);
            let mut left = usize::from(step.pixels);
            // The step's pixels, first one at the top of the high byte.
            let mut step_black = u16::from(step.black) << 8;
            let mut step_gray = u16::from(step.gray) << 8;
            // A step can end one row and start the next.
            while left > 0 && row < end {
                let count = left.min(width - x);
                let kept = !(u16::MAX >> count);
                let at = row + x / 8;
                for (mask, pixels) in [(&mut black, step_black), (&mut gray, step_gray)] {
                    let [high, low] = ((pixels & kept) >> (x % 8)).to_be_bytes();
                    mask[at] |= high;
                    if low != 0 {
                        mask[at + 1] |= low;
                    }
                }
                step_black <<= count;
                step_gray <<= count;
                left -= count;
                x += count;
                if x == width {
                    x = 0;
                    row += stride;
                }
            }
        }
        Some((black, gray))
    }

    /// Draw with the top left of the box at frame (`x`, `y`).
    pub fn draw(&self, fb: &mut Framebuffer, x: i32, y: i32) {
        let (width, height) = (usize::from(self.width), usize::from(self.height));
        if width == 0 || height == 0 {
            return;
        }
        let Some((black, gray)) = self.masks() else {
            return self.draw_rows(fb, x, y);
        };
        fb.blit_bitmap(x, y, &black, width, height, false);
        fb.blit_gray(x, y, &gray, width, height);
    }

    /// Draws a glyph of any size, one row at a time.
    #[cold]
    fn draw_rows(&self, fb: &mut Framebuffer, x: i32, y: i32) {
        let width = usize::from(self.width);
        let mut tones = self.tones();
        for row in 0..i32::from(self.height) {
            let (mut black, mut gray) = ([0u8; 32], [0u8; 32]);
            for (column, tone) in tones.by_ref().take(width).enumerate() {
                let bit = 0x80 >> (column % 8);
                match tone {
                    Tone::White => {}
                    Tone::Black => black[column / 8] |= bit,
                    Tone::Gray => gray[column / 8] |= bit,
                }
            }
            fb.blit_bitmap(x, y + row, &black, width, 1, false);
            fb.blit_gray(x, y + row, &gray, width, 1);
        }
    }

    pub fn has_ink(&self) -> bool {
        self.width != 0
    }

    /// Every pixel of the box, row by row from the top left.
    pub fn tones(&self) -> Tones<'a> {
        Tones {
            bits: self.bits,
            at: 0,
            left: usize::from(self.width) * usize::from(self.height),
        }
    }
}

/// Unpacks a glyph: white is `0`, black `10` and gray `11`, high bit first.
pub struct Tones<'a> {
    bits: &'a [u8],
    at: usize,
    left: usize,
}

impl Tones<'_> {
    fn bit(&mut self) -> Option<bool> {
        let byte = self.bits.get(self.at / 8)?;
        let bit = byte & (0x80 >> (self.at % 8)) != 0;
        self.at += 1;
        Some(bit)
    }
}

impl Iterator for Tones<'_> {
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
    pub fn place(&mut self, pen_fp: i32, glyph: &GrayGlyph<'_>) -> i32 {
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

/// A 1-bit face, and its gray shapes when the frame can show them.
#[derive(Clone, Copy)]
pub struct Face {
    pub font: &'static BitmapFont,
    pub gray: Option<&'static GrayFont>,
}

/// Draws the characters of one line, black on white.
///
/// The pen moves by the 1-bit face's advances whichever shapes are drawn, so
/// measured widths hold for both.
pub struct TextPen {
    /// Where the next character starts, in 12.4 fixed-point pixels.
    pub x_fp: i32,
    previous: Option<u16>,
    spacing: EvenSpacing,
}

impl TextPen {
    pub fn new(x: i16) -> Self {
        Self {
            x_fp: i32::from(x) << 4,
            previous: None,
            spacing: EvenSpacing::default(),
        }
    }

    pub fn x(&self) -> i16 {
        fixed_round(self.x_fp)
    }

    /// Do not kern the next character against the last one.
    pub fn break_pair(&mut self) {
        self.previous = None;
    }

    pub fn draw(&mut self, fb: &mut Framebuffer, face: Face, ch: char, baseline_y: i16) {
        if self.draw_gray(fb, face, ch, baseline_y).is_none() {
            self.spacing = EvenSpacing::default();
            draw_char_fp(
                fb,
                face.font,
                ch,
                &mut self.x_fp,
                &mut self.previous,
                baseline_y,
                false,
            );
        }
    }

    /// `None`, with nothing moved or drawn, when `ch` has no gray shape.
    fn draw_gray(
        &mut self,
        fb: &mut Framebuffer,
        face: Face,
        ch: char,
        baseline_y: i16,
    ) -> Option<()> {
        let gray = face.gray?;
        let codepoint = u16::try_from(u32::from(ch)).ok()?;
        let index = face.font.index_of(codepoint)?;
        let glyph = gray.glyph_at(face.font, index)?;
        let advance_fp = face.font.metrics.get(index)?.advance_fp;
        if let Some(left) = self.previous {
            self.x_fp += i32::from(face.font.kerning_adjust_fp(left, codepoint));
        }
        let x = self.spacing.place(self.x_fp, &glyph);
        glyph.draw(
            fb,
            x + i32::from(glyph.x_offset),
            i32::from(baseline_y) + i32::from(glyph.y_offset),
        );
        self.x_fp += i32::from(advance_fp);
        self.previous = Some(codepoint);
        Some(())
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
