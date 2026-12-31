//! One font file at one size, drawn the way `rasterize_glyph` in
//! `tools/fontgen_common.py` draws it: shaped by HarfBuzz's rules, boxed by
//! FreeType's one-bit hinting, and inked from its antialiased render.

use std::cell::OnceCell;

use harfrust::{font::Font, Buffer, ShapeOptions, ShaperFont};
use skrifa::{
    instance::{LocationRef, Size},
    outline::{
        pen::ControlBoundsPen, Engine, HintingInstance, HintingOptions, OutlineGlyphCollection,
        SmoothMode, Target,
    },
    raw::{types::Tag, TableProvider},
    FontRef, GlyphId, MetadataProvider,
};

use crate::raster::{Bounds, Raster};

/// How much of a pixel has to be covered for it to be black, of 255.
/// `AA_INK_THRESHOLD` in `tools/fontgen_common.py` says how it was chosen.
pub const INK_CUT: u8 = 112;

/// The most a pack's one-byte box can hold.
const MAX_SIDE: i32 = 255;
/// How far a glyph's ink may lie outside its box before it is not worth
/// drawing. The tool stops at far less, and this only bounds the memory.
const MAX_CANVAS: i32 = 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Glyph {
    pub width: u8,
    pub height: u8,
    pub x_offset: i8,
    pub y_offset: i8,
    /// In sixteenths of a pixel.
    pub advance: u16,
    pub rows: Vec<u8>,
}

/// The glyph does not fit the pack's fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

pub struct SizedFace<'a> {
    font: FontRef<'a>,
    outlines: OutlineGlyphCollection<'a>,
    shaper: ShaperFont<'a, 'static>,
    boxed: Option<HintingInstance>,
    inked: Option<HintingInstance>,
    /// Font units to 1/64ths of a pixel, in 16.16 fixed point.
    scale: i64,
    /// The box drawn for a character the font lacks. Half a pack can be this
    /// one glyph.
    missing: OnceCell<Glyph>,
}

/// A glyph of the shaped text, placed on whole pixels as Pillow places it.
struct Placed {
    id: GlyphId,
    x: i32,
    y: i32,
}

impl<'a> SizedFace<'a> {
    /// `shaping` and `font` are the same file, read by the two crates.
    pub fn new(shaping: &'a Font, font: FontRef<'a>, px: u8) -> Self {
        let outlines = font.outline_glyphs();
        let engine = if wants_autohinter(&font) {
            Engine::Auto(None)
        } else {
            Engine::Interpreter
        };
        let hinting = |target| {
            HintingInstance::new(
                &outlines,
                Size::new(f32::from(px)),
                LocationRef::default(),
                HintingOptions {
                    engine: engine.clone(),
                    target,
                },
            )
            .ok()
        };
        let units = i64::from(shaping.units_per_em()).max(1);
        Self {
            // Rounded the way FreeType rounds it. HarfBuzz's own scale rounds
            // down, which moves some advances by a sixteenth.
            missing: OnceCell::new(),
            scale: ((i64::from(px) << 22) + units / 2) / units,
            boxed: hinting(Target::Mono),
            inked: hinting(Target::Smooth {
                mode: SmoothMode::Normal,
                symmetric_rendering: true,
                preserve_linear_metrics: false,
            }),
            shaper: ShaperFont::new(shaping),
            font,
            outlines,
        }
    }

    pub fn has(&self, codepoint: u16) -> bool {
        self.font.charmap().map(u32::from(codepoint)).is_some()
    }

    pub fn glyph(&self, codepoint: u16) -> Result<Glyph, TooLarge> {
        let mut text = Buffer::new();
        text.push(u32::from(codepoint), 0);
        text.guess_segment_properties();
        // Nothing here can be refused: the text has a direction and no plan.
        let _ = harfrust::shape(&self.shaper, &mut text, ShapeOptions::new());

        if let ([only], [at]) = (text.glyph_infos(), text.glyph_positions()) {
            if only.glyph_id == 0 && at.x_offset == 0 && at.y_offset == 0 {
                if let Some(glyph) = self.missing.get() {
                    return Ok(glyph.clone());
                }
                let glyph = self.place(&text)?;
                return Ok(self.missing.get_or_init(|| glyph).clone());
            }
        }
        self.place(&text)
    }

    fn place(&self, text: &Buffer) -> Result<Glyph, TooLarge> {
        let mut pen = 0i32;
        let mut placed = Vec::new();
        for (info, at) in text.glyph_infos().iter().zip(text.glyph_positions()) {
            placed.push(Placed {
                id: GlyphId::new(info.glyph_id),
                x: pixel(pen.saturating_add(self.scaled(at.x_offset))),
                y: pixel(self.scaled(at.y_offset)),
            });
            pen = pen.saturating_add(self.scaled(at.x_advance));
        }
        let advance = (f64::from(pen) / 4.0).round_ties_even().max(16.0);
        let advance = if advance <= f64::from(u16::MAX) {
            advance as u16
        } else {
            return Err(TooLarge);
        };

        // The box always holds the pen's start and end, as Pillow's does.
        let mut frame = Bounds {
            x1: pixel(pen).max(0),
            ..Bounds::default()
        };
        for glyph in &placed {
            if let Some(ink) = self.control_box(&self.boxed, glyph)? {
                frame = join(frame, ink);
            }
        }
        let width = i64::from(frame.x1) - i64::from(frame.x0);
        let height = i64::from(frame.y1) - i64::from(frame.y0);
        let offsets = (
            i8::try_from(frame.x0),
            frame.y1.checked_neg().and_then(|v| i8::try_from(v).ok()),
        );
        let (Ok(x_offset), Some(y_offset)) = offsets else {
            return Err(TooLarge);
        };
        if width <= 0 || height <= 0 {
            return Ok(Glyph {
                x_offset,
                y_offset,
                advance,
                ..Glyph::default()
            });
        }
        if width > i64::from(MAX_SIDE) || height > i64::from(MAX_SIDE) {
            return Err(TooLarge);
        }

        let stride = (width as usize).div_ceil(8);
        let mut rows = vec![0u8; stride * height as usize];
        for glyph in &placed {
            let Some(canvas) = self.control_box(&self.inked, glyph)? else {
                continue;
            };
            if i64::from(canvas.x1) - i64::from(canvas.x0) > i64::from(MAX_CANVAS)
                || i64::from(canvas.y1) - i64::from(canvas.y0) > i64::from(MAX_CANVAS)
            {
                return Err(TooLarge);
            }
            let rel = |edge: i32, origin: i32| {
                i32::try_from(i64::from(edge) - i64::from(origin)).map_err(|_| TooLarge)
            };
            let mut raster = Raster::new(Bounds {
                x0: rel(canvas.x0, glyph.x)?,
                x1: rel(canvas.x1, glyph.x)?,
                y0: rel(canvas.y0, glyph.y)?,
                y1: rel(canvas.y1, glyph.y)?,
            });
            self.draw(&self.inked, glyph.id, &mut raster);
            raster.for_each_inked(INK_CUT, |x, y| {
                let column = i64::from(x) + i64::from(glyph.x) - i64::from(frame.x0);
                let row = i64::from(frame.y1) - 1 - (i64::from(y) + i64::from(glyph.y));
                if (0..width).contains(&column) && (0..height).contains(&row) {
                    rows[row as usize * stride + column as usize / 8] |= 0x80 >> (column % 8);
                }
            });
        }
        Ok(Glyph {
            width: width as u8,
            height: height as u8,
            x_offset,
            y_offset,
            advance,
            rows,
        })
    }

    fn scaled(&self, units: i32) -> i32 {
        let size = (i64::from(units.unsigned_abs()) * self.scale + 0x8000) >> 16;
        // Far past any glyph that fits, and small enough to add up.
        (size.min(1 << 20) as i32) * units.signum()
    }

    fn draw(
        &self,
        hinting: &Option<HintingInstance>,
        id: GlyphId,
        pen: &mut impl skrifa::outline::OutlinePen,
    ) {
        if let (Some(outline), Some(hinting)) = (self.outlines.get(id), hinting) {
            // A glyph the font describes badly draws as far as it got.
            let _ = outline.draw(hinting, pen);
        }
    }

    /// The whole pixels that hold the outline and its control points.
    fn control_box(
        &self,
        hinting: &Option<HintingInstance>,
        glyph: &Placed,
    ) -> Result<Option<Bounds>, TooLarge> {
        let mut pen = ControlBoundsPen::new();
        self.draw(hinting, glyph.id, &mut pen);
        let Some(ink) = pen.bounding_box() else {
            return Ok(None);
        };
        const MAX_COORD: f32 = 1_000_000.0;
        let coords = [ink.x_min, ink.y_min, ink.x_max, ink.y_max];
        if coords
            .iter()
            .any(|v| !v.is_finite() || !(-MAX_COORD..=MAX_COORD).contains(v))
        {
            return Err(TooLarge);
        }
        Ok(Some(Bounds {
            x0: glyph.x.saturating_add(ink.x_min.floor() as i32),
            y0: glyph.y.saturating_add(ink.y_min.floor() as i32),
            x1: glyph.x.saturating_add(ink.x_max.ceil() as i32),
            y1: glyph.y.saturating_add(ink.y_max.ceil() as i32),
        }))
    }
}

/// FreeType hints a TrueType font itself when the font has no real program of
/// its own. Many fonts carry a seven byte one that only turns hinting off.
fn wants_autohinter(font: &FontRef) -> bool {
    let len = |tag: &[u8; 4]| {
        font.data_for_tag(Tag::new(tag))
            .map_or(0, |data| data.len())
    };
    len(b"glyf") > 0 && len(b"fpgm") == 0 && len(b"prep") <= 7
}

fn pixel(sixty_fourths: i32) -> i32 {
    sixty_fourths.saturating_add(32) >> 6
}

fn join(a: Bounds, b: Bounds) -> Bounds {
    Bounds {
        x0: a.x0.min(b.x0),
        y0: a.y0.min(b.y0),
        x1: a.x1.max(b.x1),
        y1: a.y1.max(b.y1),
    }
}
