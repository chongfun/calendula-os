//! Letters drawn from a TTF or OTF file in black, gray and white.
//!
//! The shapes come out as `tools/generate_gray.py` draws the built-in faces,
//! in the format `display::gray` reads. Files come from the card, so nothing in
//! one may panic, loop for long, or take much memory.
//!
//! This needs an allocator and up to 24 KB of stack. Only boards with PSRAM
//! have room for both.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod header;
mod kerning;
mod raster;
mod shelf;

use alloc::vec::Vec;

pub use header::{closest, Header};
pub use kerning::{Kerning, Pair};
use raster::{Bounds, Raster};
pub use shelf::{Files, Measures, Refused, Shelf, Style};
use skrifa::{
    charmap::Charmap,
    instance::{Location, LocationRef, Size},
    metrics::GlyphMetrics,
    outline::{
        DrawSettings, Engine, Hinting, HintingInstance, HintingOptions, OutlineGlyph,
        OutlineGlyphCollection, OutlinePen, SmoothMode, Target,
    },
    raw::{types::Tag, TableProvider},
    FontRef, MetadataProvider,
};

/// The least coverage, of 255, that is drawn gray and black.
const GRAY_CUT: u8 = 64;
const BLACK_CUT: u8 = 192;
/// The least that is black when there is no gray.
const MONO_CUT: u8 = 128;

/// The largest letter drawn, in pixels a side.
const MAX_SIDE: i32 = 128;
/// The most points and working memory a letter may take. The most detailed one
/// in Snell Roundhand has 399 points. A damaged file can ask for megabytes.
const MAX_POINTS: usize = 8192;
const MAX_SCRATCH: usize = 256 * 1024;

/// A font file, and the weight to draw it at.
pub struct FontFile<'a> {
    font: FontRef<'a>,
    location: Location,
}

impl<'a> FontFile<'a> {
    /// `weight` runs from 100 to 900, with 400 as regular. Only a variable font
    /// can follow it. `None` when `data` is not a font with outlines.
    pub fn open(data: &'a [u8], weight: u16) -> Option<Self> {
        let font = FontRef::new(data).ok()?;
        font.outline_glyphs().format()?;
        // Its letters would have no size, and a page of them would be empty.
        if font.head().ok()?.units_per_em() == 0 {
            return None;
        }
        let weight = (Tag::new(b"wght"), f32::from(weight));
        Some(Self {
            location: font.axes().location([weight]),
            font,
        })
    }

    /// The font at `px` pixels to the em.
    pub fn face(&self, px: u8) -> Option<Face<'_>> {
        let options = HintingOptions {
            engine: Engine::Auto(None),
            target: Target::Smooth {
                mode: SmoothMode::Normal,
                symmetric_rendering: true,
                preserve_linear_metrics: false,
            },
        };
        let size = Size::new(f32::from(px));
        let outlines = self.font.outline_glyphs();
        let hinting = HintingInstance::new(&outlines, size, &self.location, options).ok()?;
        Some(self.face_with(px, Hints(hinting)))
    }

    /// [`Self::face`] without the slow part. `hints` must come from this font
    /// at the same weight and `px`.
    pub fn face_with(&self, px: u8, hints: Hints) -> Face<'_> {
        let size = Size::new(f32::from(px));
        let location = LocationRef::from(&self.location);
        Face {
            charmap: self.font.charmap(),
            outlines: self.font.outline_glyphs(),
            metrics: self.font.glyph_metrics(size, location),
            hints,
            location,
            size,
        }
    }

    pub fn kerning(&self) -> Kerning {
        Kerning::new(&self.font)
    }
}

/// What the hinter works out about a font at one size.
pub struct Hints(HintingInstance);

/// A font file at one size.
pub struct Face<'a> {
    charmap: Charmap<'a>,
    outlines: OutlineGlyphCollection<'a>,
    metrics: GlyphMetrics<'a>,
    hints: Hints,
    location: LocationRef<'a>,
    size: Size,
}

/// A letter's shape. The fields are those of `display::gray::GrayGlyph`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Letter {
    pub width: u8,
    pub height: u8,
    pub x_offset: i8,
    pub y_offset: i8,
    pub shift_fp: i8,
    /// Row by row from the top left: white is `0`, black `10` and gray `11`,
    /// high bit first.
    pub bits: Vec<u8>,
}

/// How much room a letter takes in a line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Width {
    /// How far the pen moves, in 12.4 fixed-point pixels.
    pub advance_fp: u16,
    /// The columns it takes, from the pen.
    pub x_offset: i8,
    pub width: u8,
}

/// The tones a panel can show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tones {
    #[default]
    WithGray,
    BlackOnly,
}

/// Working memory. Keep one between the letters of a page, so each does not
/// allocate anew, and drop it after. A damaged letter can leave 850 KB in it.
#[derive(Default)]
pub struct Workspace {
    raster: Raster,
    tones: Vec<Tone>,
    /// Lent to the library.
    scratch: Vec<u8>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tone {
    #[default]
    White,
    Gray,
    Black,
}

impl Tone {
    fn of(coverage: u8, tones: Tones) -> Self {
        match (tones, coverage) {
            (Tones::WithGray, BLACK_CUT..) | (Tones::BlackOnly, MONO_CUT..) => Self::Black,
            (Tones::WithGray, GRAY_CUT..) => Self::Gray,
            _ => Self::White,
        }
    }

    /// How dark it is. White has none.
    fn weight(self) -> i32 {
        match self {
            Self::White => 0,
            Self::Gray => 1,
            Self::Black => 2,
        }
    }
}

impl Face<'_> {
    pub fn into_hints(self) -> Hints {
        self.hints
    }

    /// How far the pen moves, in 12.4 fixed-point pixels. `None` when the font
    /// lacks `ch`.
    pub fn advance_fp(&self, ch: char) -> Option<u16> {
        let width = self.metrics.advance_width(self.charmap.map(ch)?)?;
        Some(((width * 16.0 + 0.5) as u16).max(16))
    }

    /// `None` when the font lacks `ch` or its outline cannot be drawn. Kerning
    /// is separate.
    ///
    /// Only Latin letters and punctuation give the columns their outline
    /// touches. Working that out for every letter of a font takes too long, so
    /// the others give the columns the pen passes.
    pub fn width(&self, ch: char, work: &mut Workspace) -> Option<Width> {
        let advance_fp = self.advance_fp(ch)?;
        if !matches!(ch, '\0'..='\u{17F}' | '\u{2010}'..='\u{2044}') {
            return Some(Width {
                advance_fp,
                x_offset: 0,
                width: u8::try_from(advance_fp.div_ceil(16)).ok()?,
            });
        }
        let outline = self.outline(ch, work)?;
        let bounds = self.extent(&outline, Hinting::None, work)?;
        Some(Width {
            advance_fp,
            x_offset: i8::try_from(bounds.x0).ok()?,
            width: u8::try_from(bounds.width()).ok()?,
        })
    }

    /// The outline of `ch`, with `work` made large enough to draw it.
    fn outline(&self, ch: char, work: &mut Workspace) -> Option<OutlineGlyph<'_>> {
        let outline = self.outlines.get(self.charmap.map(ch)?)?;
        // The library asks for some slack to align what it keeps here.
        let scratch = outline.draw_memory_size(Hinting::None) + 64;
        if scratch > MAX_SCRATCH {
            return None;
        }
        if work.scratch.len() < scratch {
            work.scratch.resize(scratch, 0);
        }
        Some(outline)
    }

    /// `None` when the font lacks `ch` or its outline cannot be drawn. A space
    /// is a letter with no pixels.
    pub fn letter(&self, ch: char, tones: Tones, work: &mut Workspace) -> Option<Letter> {
        let outline = self.outline(ch, work)?;
        // Hinting moves the ink sideways, so this finds where it sits without.
        // It also comes first because it takes no memory for the points.
        if self.cover(&outline, Hinting::None, work)?.is_empty() {
            return Some(Letter::default());
        }
        let (mut want, mut total) = (0, 0);
        work.raster.for_each_covered(|x, _, coverage| {
            want += i32::from(coverage) * (2 * x + 1);
            total += i32::from(coverage);
        });
        let want = if total > 0 {
            Some(want as f32 / total as f32)
        } else {
            None
        };

        let bounds = self.cover(&outline, Hinting::Embedded, work)?;
        let mut letter = trace(bounds, tones, &mut work.raster, &mut work.tones)?;
        if let (Some(want), Some(got)) = (want, letter.center) {
            letter.shape.shift_fp = round(8.0 * (want - got)).clamp(-128, 127) as i8;
        }
        Some(letter.shape)
    }

    /// Rasters the outline into `work`, and returns the box it is in.
    fn cover(
        &self,
        outline: &OutlineGlyph,
        hinting: Hinting,
        work: &mut Workspace,
    ) -> Option<Bounds> {
        let bounds = self.extent(outline, hinting, work)?;
        work.raster.reset(bounds);
        let settings = self.settings(hinting, &mut work.scratch);
        outline.draw(settings, &mut work.raster).ok()?;
        Some(bounds)
    }

    /// The box around the outline.
    fn extent(
        &self,
        outline: &OutlineGlyph,
        hinting: Hinting,
        work: &mut Workspace,
    ) -> Option<Bounds> {
        let mut extent = Extent::default();
        let settings = self.settings(hinting, &mut work.scratch);
        outline.draw(settings, &mut extent).ok()?;
        extent.bounds()
    }

    fn settings<'s>(&'s self, hinting: Hinting, scratch: &'s mut [u8]) -> DrawSettings<'s> {
        match hinting {
            Hinting::None => DrawSettings::unhinted(self.size, self.location),
            Hinting::Embedded => DrawSettings::hinted(&self.hints.0, false),
        }
        .with_memory(Some(scratch))
    }
}

struct Traced {
    shape: Letter,
    /// The middle of the ink, in half pixels from the pen.
    center: Option<f32>,
}

/// Cuts the raster to tones and packs the box that has any.
fn trace(
    bounds: Bounds,
    shown: Tones,
    raster: &mut Raster,
    tones: &mut Vec<Tone>,
) -> Option<Traced> {
    let width = bounds.width();
    tones.clear();
    tones.resize(width * bounds.height(), Tone::White);
    let mut ink: Option<Bounds> = None;
    raster.for_each_covered(|x, y, coverage| {
        let tone = Tone::of(coverage, shown);
        if tone == Tone::White {
            return;
        }
        let pixel = Bounds {
            x0: x,
            y0: y,
            x1: x + 1,
            y1: y + 1,
        };
        ink = Some(ink.map_or(pixel, |ink| ink.join(pixel)));
        // Rows go down the page and the raster's y goes up.
        let (column, row) = (x - bounds.x0, bounds.y1 - 1 - y);
        tones[row as usize * width + column as usize] = tone;
    });
    let Some(ink) = ink else {
        return Some(Traced {
            shape: Letter::default(),
            center: None,
        });
    };

    let mut bits = Bits::default();
    let (mut sum, mut total) = (0, 0);
    for y in (ink.y0..ink.y1).rev() {
        let row = (bounds.y1 - 1 - y) as usize * width;
        for x in ink.x0..ink.x1 {
            let tone = tones[row + (x - bounds.x0) as usize];
            sum += tone.weight() * (2 * x + 1);
            total += tone.weight();
            bits.push(tone);
        }
    }
    Some(Traced {
        shape: Letter {
            width: u8::try_from(ink.width()).ok()?,
            height: u8::try_from(ink.height()).ok()?,
            x_offset: i8::try_from(ink.x0).ok()?,
            y_offset: i8::try_from(-ink.y1).ok()?,
            shift_fp: 0,
            bits: bits.finish(),
        },
        center: Some(sum as f32 / total as f32),
    })
}

/// Packs tones, first one in the high bit.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    unwritten: u32,
    held: u32,
}

impl Bits {
    fn push(&mut self, tone: Tone) {
        let (code, len) = match tone {
            Tone::White => (0b0, 1),
            Tone::Gray => (0b11, 2),
            Tone::Black => (0b10, 2),
        };
        self.unwritten = self.unwritten << len | code;
        self.held += len;
        if self.held >= 8 {
            self.held -= 8;
            self.bytes.push((self.unwritten >> self.held) as u8);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.held > 0 {
            self.bytes.push((self.unwritten << (8 - self.held)) as u8);
        }
        self.bytes
    }
}

/// Finds the box around an outline's points, and counts them.
struct Extent {
    points: usize,
    x: (f32, f32),
    y: (f32, f32),
}

impl Default for Extent {
    fn default() -> Self {
        let nothing = (f32::INFINITY, f32::NEG_INFINITY);
        Self {
            points: 0,
            x: nothing,
            y: nothing,
        }
    }
}

impl Extent {
    fn add(&mut self, x: f32, y: f32) {
        self.points += 1;
        self.x = (self.x.0.min(x), self.x.1.max(x));
        self.y = (self.y.0.min(y), self.y.1.max(y));
    }

    /// Whole pixels. `None` when the letter is too large or too detailed.
    fn bounds(&self) -> Option<Bounds> {
        if self.points == 0 {
            return Some(Bounds::default());
        }
        let bounds = Bounds {
            x0: floor(self.x.0),
            y0: floor(self.y.0),
            x1: ceil(self.x.1),
            y1: ceil(self.y.1),
        };
        let near = |at: i32| (-MAX_SIDE..=MAX_SIDE).contains(&at);
        let fits = near(bounds.x0) && near(bounds.y0) && near(bounds.x1) && near(bounds.y1);
        (fits && self.points <= MAX_POINTS).then_some(bounds)
    }
}

impl OutlinePen for Extent {
    fn move_to(&mut self, x: f32, y: f32) {
        self.add(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.add(x, y);
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.add(cx, cy);
        self.add(x, y);
    }

    fn curve_to(&mut self, bx: f32, by: f32, cx: f32, cy: f32, x: f32, y: f32) {
        self.add(bx, by);
        self.add(cx, cy);
        self.add(x, y);
    }

    fn close(&mut self) {}
}

fn floor(v: f32) -> i32 {
    let whole = v as i32;
    // Past the ends of an i32 the cast stops there, so this must not step on.
    whole.saturating_sub(i32::from(v < whole as f32))
}

fn ceil(v: f32) -> i32 {
    // The least i32 has no opposite.
    floor(-v).saturating_neg()
}

/// Halves go away from zero.
fn round(v: f32) -> i32 {
    (if v < 0.0 { v - 0.5 } else { v + 0.5 }) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nested composites multiply their scales, so a damaged file gets here.
    #[test]
    fn a_letter_too_large_for_whole_numbers_has_no_bounds() {
        for far in [2_147_483_648.0, 1e30, f32::INFINITY] {
            for (x, y) in [(far, 0.0), (0.0, far), (-far, 0.0), (0.0, -far)] {
                let mut extent = Extent::default();
                extent.add(0.0, 0.0);
                extent.add(x, y);
                assert_eq!(extent.bounds(), None, "{x} {y}");
            }
        }
    }
}
