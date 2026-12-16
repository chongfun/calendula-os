//! Error-diffusion dithering from gray rows to the panel's 1 bpp.
//!
//! Images are dithered once, when they are decoded, and the bits are stored,
//! so every draw of a page shows the same pattern. Rows alternate direction
//! (serpentine scanning), which keeps the diffused error from streaking to
//! one side. Output rows are packed like the framebuffer (`display/src/fb.rs`):
//! most significant bit leftmost, 1 = white, 0 = black, and the padding bits
//! after the last pixel white.
//!
//! A row goes through a [`DitherPipeline`], which is three choices: how gray
//! levels are prepared, whether they are sharpened, and which kernel spreads
//! the error. A build has one pipeline, [`DitherPipeline::BUILD`]. With no
//! `dither-*` cargo feature it is [`DitherPipeline::DEFAULT`], the white-point
//! stretch into Floyd-Steinberg, and the other choices compile out. The
//! alternatives came from marigold-os and are here to be judged on the
//! panel's glass. [`PipelineDitherer`] runs any of them on the host, for
//! the comparison tool and the tests. The kernels take the pipeline's
//! number as a const parameter, so each pipeline gets its own copy of the
//! loop with its choices already made.
//!
//! The error carried between rows lives in two rows of `i16` cells carved
//! from caller scratch, one cell per pixel plus a spare at each end so that
//! error pushed past an edge needs no branch. Both kernels fit those two
//! rows, so neither needs more scratch than the other.
//!
//! Floyd-Steinberg spreads all of a pixel's error over four neighbors. A
//! cell holds the sum of the weighted errors (7, 3, 5 and 1 sixteenths)
//! still in units of 1/16, so the only division is a rounding shift per
//! pixel. An error stays within ±127, so a cell never exceeds ±9 · 127 and
//! fits `i16`.
//!
//! Atkinson spreads six eighths of the error, an eighth to each of six
//! neighbors, and drops the rest. That raises contrast and keeps light
//! areas cleaner, and it can lose light detail such as faint hatching. One
//! of the six neighbors is two rows down. The cell a pixel reads is free as
//! soon as it is read, and its row is the next row's `below`, so the pixel
//! leaves that share there. The next row adds its shares on top, where
//! Floyd-Steinberg writes its cells, and the spare cell at each end is
//! cleared so that error pushed past an edge is dropped. A cell holds at
//! most four errors in units of 1/8.
//!
//! Before diffusion, gray levels are prepared one of two ways. The default
//! stretches them so that [`WHITE_POINT`] and everything lighter becomes
//! pure white. Scanned illustrations carry an off-white paper tone, which
//! error diffusion would otherwise render as a sparse field of black dots
//! across every background. The stretch is a multiply and a shift, so it
//! adds no division per pixel. The alternative is [`TONE_CURVE`], a table
//! lookup that clips at the same white point and also lifts shadows and
//! midtones.

/// The gray level, and every lighter one, that dithers to pure white.
/// Chosen on Rackham's plates for *Alice*: 255 left paper dots, 240 gives
/// clean backgrounds with the faintest hatching intact, 224 starts to thin it.
pub const WHITE_POINT: u8 = 240;

/// `255 / WHITE_POINT` in 8.8 fixed point, rounded up so that
/// `WHITE_POINT` itself reaches 255.
const LEVEL_SCALE: u32 = (255u32 << 8).div_ceil(WHITE_POINT as u32);

/// A gray level after the white-point stretch.
#[inline(always)]
fn level(luma: u8) -> i32 {
    ((u32::from(luma) * LEVEL_SCALE) >> 8).min(255) as i32
}

/// The tone curve from marigold-os, as a gray level for each luma. It lifts
/// shadows and midtones against dot gain. With `t = luma / 240` an entry is
/// `round(255 * (0.86 * t^0.76 + 0.14 * t^4))`, and 255 from 240 up.
/// It is a `static` of plain bytes, so it sits in flash and does not use RAM.
static TONE_CURVE: [u8; 256] = [
    0, 3, 6, 8, 10, 12, 13, 15, 17, 18, 20, 21, 23, 24, 25, 27, 28, 29, 31, 32, 33, 34, 36, 37, 38,
    39, 41, 42, 43, 44, 45, 46, 47, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 63, 64, 65,
    66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 80, 81, 82, 83, 84, 85, 86, 87, 88,
    89, 90, 91, 92, 93, 94, 95, 96, 97, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 107,
    108, 109, 110, 111, 112, 113, 114, 115, 116, 117, 117, 118, 119, 120, 121, 122, 123, 124, 125,
    125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 134, 135, 136, 137, 138, 139, 140, 141, 142,
    142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 152, 153, 154, 155, 156, 157, 158, 159,
    160, 161, 162, 163, 164, 164, 165, 166, 167, 168, 169, 170, 171, 172, 173, 174, 175, 176, 177,
    178, 179, 180, 181, 182, 183, 184, 185, 186, 187, 188, 189, 190, 191, 192, 193, 194, 195, 196,
    197, 198, 199, 200, 201, 202, 203, 204, 205, 206, 207, 208, 209, 210, 211, 212, 214, 215, 216,
    217, 218, 219, 220, 221, 222, 224, 225, 226, 227, 228, 229, 230, 232, 233, 234, 235, 236, 238,
    239, 240, 241, 242, 244, 245, 246, 247, 249, 250, 251, 252, 254, 255, 255, 255, 255, 255, 255,
    255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
];

/// What a ditherer does to a row. Each field is one choice, and any mix of
/// the three is a pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DitherPipeline {
    /// Gray levels go through [`TONE_CURVE`], not the white-point stretch.
    pub tone_curve: bool,
    /// The kernel is Atkinson's, not Floyd-Steinberg's.
    pub atkinson: bool,
    /// Levels are sharpened along the row before diffusion. A pixel moves
    /// away from its two neighbors by an eighth of how far it stands from
    /// their sum (taps of -1/8, 10/8 and -1/8), clamped to the gray range.
    /// The pixel at an edge stands in for the neighbor past it.
    pub sharpen: bool,
}

impl DitherPipeline {
    /// The pipeline of a build with no `dither-*` feature: the white-point
    /// stretch into Floyd-Steinberg, unsharpened.
    pub const DEFAULT: Self = Self::from_id(0);

    /// The pipeline this build stores pictures with, one field per cargo
    /// feature (`dither-tone-curve`, `dither-atkinson`, `dither-sharpen`).
    pub const BUILD: Self = Self {
        tone_curve: cfg!(feature = "dither-tone-curve"),
        atkinson: cfg!(feature = "dither-atkinson"),
        sharpen: cfg!(feature = "dither-sharpen"),
    };

    /// Every pipeline, in [`DitherPipeline::id`] order.
    pub const ALL: [Self; 8] = [
        Self::from_id(0),
        Self::from_id(1),
        Self::from_id(2),
        Self::from_id(3),
        Self::from_id(4),
        Self::from_id(5),
        Self::from_id(6),
        Self::from_id(7),
    ];

    /// A number for the pipeline, 0 for the default: 1 for the tone curve,
    /// plus 2 for Atkinson, plus 4 for the sharpen.
    pub const fn id(self) -> u8 {
        self.tone_curve as u8 | (self.atkinson as u8) << 1 | (self.sharpen as u8) << 2
    }

    /// Returns the pipeline whose [`DitherPipeline::id`] is `id`. Only the
    /// low three bits of `id` count.
    pub const fn from_id(id: u8) -> Self {
        Self {
            tone_curve: id & 1 != 0,
            atkinson: id & 2 != 0,
            sharpen: id & 4 != 0,
        }
    }

    /// Returns the pipeline's id in the high byte, so 0 for the default. The
    /// image index and the cache add the build's tag to their versions, so
    /// pictures on a card from a build with another pipeline are decoded again.
    pub const fn version_tag(self) -> u16 {
        (self.id() as u16) << 8
    }
}

/// Why a [`Ditherer`] refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DitherError {
    /// The width is zero.
    BadWidth,
    /// The scratch is smaller than [`Ditherer::scratch_bytes`].
    ScratchTooSmall,
    /// A luma row is not exactly the width, or the output is too short.
    BadRow,
}

/// Expands to the body of a `row` method for the pipeline whose id is the
/// constant `$id`. Every row of one image takes the same pipeline, since the
/// kernels keep different things in the cells. This is a macro because a
/// shared inlined method changes the default pipeline's register allocation.
macro_rules! dither_row {
    ($ditherer:ident, $id:expr, $luma:ident, $out:ident) => {{
        let width = $ditherer.width;
        if $luma.len() != width {
            return Err(DitherError::BadRow);
        }
        let out = $out
            .get_mut(..width.div_ceil(8))
            .ok_or(DitherError::BadRow)?;
        // `new` carved exactly two rows, so this always splits.
        let Some((first, second)) = $ditherer.cells.split_at_mut_checked(width + 2) else {
            return Err(DitherError::ScratchTooSmall);
        };
        if DitherPipeline::from_id($id).atkinson {
            if $ditherer.row & 1 == 0 {
                atkinson_rightward::<{ $id }>($luma, first, second, out);
            } else {
                atkinson_leftward::<{ $id }>($luma, second, first, out);
            }
        } else if $ditherer.row & 1 == 0 {
            floyd_steinberg_rightward::<{ $id }>($luma, first, second, out);
        } else {
            floyd_steinberg_leftward::<{ $id }>($luma, second, first, out);
        }
        $ditherer.row = $ditherer.row.wrapping_add(1);
        Ok(())
    }};
}

/// Dithers a stream of gray rows, top to bottom, into packed 1 bpp rows,
/// through the build's pipeline ([`DitherPipeline::BUILD`]).
pub struct Ditherer<'a> {
    /// Two rows of `width + 2` cells: the error arriving at the current row
    /// and the error being pushed to the next. They swap roles every row.
    cells: &'a mut [i16],
    width: usize,
    row: u32,
}

impl<'a> Ditherer<'a> {
    /// Scratch bytes a ditherer of `width` pixels needs, whatever its
    /// pipeline: two error rows of `width + 2` cells at two bytes each, plus
    /// a byte to align them.
    pub const fn scratch_bytes(width: u32) -> usize {
        1 + 4 * (width as usize + 2)
    }

    /// Bytes in one packed output row.
    pub const fn packed_len(width: u32) -> usize {
        (width as usize).div_ceil(8)
    }

    /// A ditherer for rows of `width` pixels. Clears the error rows it
    /// carves from `scratch`, so the scratch may hold anything.
    pub fn new(scratch: &'a mut [u8], width: u32) -> Result<Self, DitherError> {
        if width == 0 {
            return Err(DitherError::BadWidth);
        }
        if scratch.len() < Self::scratch_bytes(width) {
            return Err(DitherError::ScratchTooSmall);
        }
        let count = 2 * (width as usize + 2);
        let (_, aligned, _) = bytemuck::pod_align_to_mut::<u8, i16>(scratch);
        let cells = aligned
            .get_mut(..count)
            .ok_or(DitherError::ScratchTooSmall)?;
        cells.fill(0);
        Ok(Self {
            cells,
            width: width as usize,
            row: 0,
        })
    }

    /// Dithers the next row. `luma` holds exactly the width in bytes; the
    /// packed row goes to the first [`Ditherer::packed_len`] bytes of `out`.
    pub fn row(&mut self, luma: &[u8], out: &mut [u8]) -> Result<(), DitherError> {
        dither_row!(self, BUILD_ID, luma, out)
    }
}

/// The number of the build's pipeline, for the kernels' const parameter.
const BUILD_ID: u8 = DitherPipeline::BUILD.id();

/// A [`Ditherer`] for a pipeline named when it is made, whatever the build
/// selects. The host comparison tool and the tests use it to run every
/// pipeline from one build. Firmware has no use for it and links none of it.
pub struct PipelineDitherer<'a> {
    ditherer: Ditherer<'a>,
    pipeline: DitherPipeline,
}

impl<'a> PipelineDitherer<'a> {
    /// A ditherer for rows of `width` pixels through `pipeline`. Takes the
    /// same scratch as [`Ditherer::new`].
    pub fn new(
        scratch: &'a mut [u8],
        width: u32,
        pipeline: DitherPipeline,
    ) -> Result<Self, DitherError> {
        Ok(Self {
            ditherer: Ditherer::new(scratch, width)?,
            pipeline,
        })
    }

    /// Dithers the next row, as [`Ditherer::row`] does.
    pub fn row(&mut self, luma: &[u8], out: &mut [u8]) -> Result<(), DitherError> {
        // One arm per pipeline, each naming it as a constant, so each arm
        // runs the loop a build that selects that pipeline would run.
        let ditherer = &mut self.ditherer;
        match self.pipeline.id() {
            0 => dither_row!(ditherer, 0, luma, out),
            1 => dither_row!(ditherer, 1, luma, out),
            2 => dither_row!(ditherer, 2, luma, out),
            3 => dither_row!(ditherer, 3, luma, out),
            4 => dither_row!(ditherer, 4, luma, out),
            5 => dither_row!(ditherer, 5, luma, out),
            6 => dither_row!(ditherer, 6, luma, out),
            _ => dither_row!(ditherer, 7, luma, out),
        }
    }
}

/// A gray level after the pipeline's tone step.
#[inline(always)]
fn tone(pipeline: DitherPipeline, luma: u8) -> i32 {
    if pipeline.tone_curve {
        i32::from(TONE_CURVE[usize::from(luma)])
    } else {
        level(luma)
    }
}

/// The gray levels of a row's pixels, in the order a scan visits them.
/// With the sharpen, the tones of the pixel before and the pixel ahead ride
/// in registers, so each pixel still costs one tone step, and a row's first
/// and last pixels stand in for the neighbors past them.
struct Levels {
    behind: i32,
    center: i32,
}

impl Levels {
    /// Levels for a scan that starts at the pixel whose luma is `first`.
    #[inline(always)]
    fn new(pipeline: DitherPipeline, first: Option<&u8>) -> Self {
        let center = match first {
            Some(&luma) if pipeline.sharpen => tone(pipeline, luma),
            _ => 0,
        };
        Self {
            behind: center,
            center,
        }
    }

    /// The level of the pixel the scan is at, whose luma is `value`.
    /// `ahead` is the luma of the pixel it visits next, `None` at the end
    /// of the row.
    #[inline(always)]
    fn next(&mut self, pipeline: DitherPipeline, value: u8, ahead: Option<&u8>) -> i32 {
        if !pipeline.sharpen {
            return tone(pipeline, value);
        }
        let center = self.center;
        let ahead = ahead.map_or(center, |&luma| tone(pipeline, luma));
        let detail = (2 * center - self.behind - ahead) / 8;
        self.behind = center;
        self.center = ahead;
        (center + detail).clamp(0, 255)
    }
}

/// One pixel of error diffusion. `incoming` is the cell's error from the
/// rows above and `carry` the share from the pixels before it in this row,
/// both in units of `1 >> shift`. Returns whether the pixel is white and its
/// error.
#[inline(always)]
fn quantize(level: i32, incoming: i16, carry: i32, shift: u32) -> (bool, i32) {
    let value = level + ((i32::from(incoming) + carry + (1 << (shift - 1))) >> shift);
    let white = value >= 128;
    (white, if white { value - 255 } else { value })
}

/// Floyd-Steinberg's errors are carried in sixteenths.
const FLOYD_STEINBERG_SHIFT: u32 = 4;
/// Atkinson's errors are carried in eighths.
const ATKINSON_SHIFT: u32 = 3;

/// Dithers left to right. Pixel `x` reads cell `x + 1` of `above` and
/// finishes cell `x` of `below`. The cells below the current pixel and the
/// next one are still collecting error, so they ride in registers (`here`
/// and `ahead`) and each cell is written exactly once, which also means
/// `below` needs no clearing first.
fn floyd_steinberg_rightward<const ID: u8>(
    luma: &[u8],
    above: &[i16],
    below: &mut [i16],
    out: &mut [u8],
) {
    let pipeline = DitherPipeline::from_id(ID);
    let width = luma.len();
    let (Some(incoming), Some((finished, tail))) =
        (above.get(1..=width), below.split_at_mut_checked(width))
    else {
        return;
    };
    let mut outs = out.iter_mut();
    let mut levels = Levels::new(pipeline, luma.first());
    let (mut carry, mut here, mut ahead) = (0i32, 0i32, 0i32);
    let mut bits = 0u32;
    for (x, ((&value, &error), cell)) in luma
        .iter()
        .zip(incoming)
        .zip(finished.iter_mut())
        .enumerate()
    {
        let level = levels.next(pipeline, value, luma.get(x + 1));
        let (white, e) = quantize(level, error, carry, FLOYD_STEINBERG_SHIFT);
        *cell = (here + 3 * e) as i16;
        here = ahead + 5 * e;
        ahead = e;
        carry = 7 * e;
        bits = (bits << 1) | u32::from(white);
        if x & 7 == 7 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let [below_last, past_edge, ..] = tail {
        *below_last = here as i16;
        *past_edge = ahead as i16;
    }
    let partial = width & 7;
    if partial != 0 {
        let pad = 8 - partial;
        if let Some(byte) = outs.next() {
            *byte = ((bits << pad) | ((1 << pad) - 1)) as u8;
        }
    }
}

/// Dithers right to left, as the mirror image of
/// [`floyd_steinberg_rightward`]. Pixel `x` finishes cell `x + 2` of
/// `below`, and bytes fill from the last one, which starts with its padding
/// bits already white.
fn floyd_steinberg_leftward<const ID: u8>(
    luma: &[u8],
    above: &[i16],
    below: &mut [i16],
    out: &mut [u8],
) {
    let pipeline = DitherPipeline::from_id(ID);
    let width = luma.len();
    let (Some(incoming), Some((head, finished))) =
        (above.get(1..=width), below.split_at_mut_checked(2))
    else {
        return;
    };
    let mut outs = out.iter_mut().rev();
    let mut levels = Levels::new(pipeline, luma.last());
    let (mut carry, mut here, mut ahead) = (0i32, 0i32, 0i32);
    let mut bits = match width & 7 {
        0 => 0,
        partial => 0xFFu32 >> partial,
    };
    for (x, ((&value, &error), cell)) in luma
        .iter()
        .zip(incoming)
        .zip(finished.iter_mut())
        .enumerate()
        .rev()
    {
        let level = levels.next(pipeline, value, luma.get(x.wrapping_sub(1)));
        let (white, e) = quantize(level, error, carry, FLOYD_STEINBERG_SHIFT);
        *cell = (here + 3 * e) as i16;
        here = ahead + 5 * e;
        ahead = e;
        carry = 7 * e;
        bits |= u32::from(white) << (7 - (x & 7));
        if x & 7 == 0 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let [past_edge, below_first] = head {
        *below_first = here as i16;
        *past_edge = ahead as i16;
    }
}

/// Diffuses one row with Atkinson's kernel, left to right. Pixel `x` reads
/// cell `x + 1` of `above` and then leaves its own error there, for the row
/// two down. `below` already holds the errors the previous row left for it,
/// so this row adds to the cells of `below` and clears its two spare cells.
fn atkinson_rightward<const ID: u8>(
    luma: &[u8],
    above: &mut [i16],
    below: &mut [i16],
    out: &mut [u8],
) {
    let pipeline = DitherPipeline::from_id(ID);
    let width = luma.len();
    let (Some(incoming), Some((finished, tail))) =
        (above.get_mut(1..=width), below.split_at_mut_checked(width))
    else {
        return;
    };
    let mut outs = out.iter_mut();
    let mut levels = Levels::new(pipeline, luma.first());
    // `carry` holds the shares of the two pixels before this one, and
    // `carry_next` the share the previous pixel leaves for the next one.
    let (mut carry, mut carry_next) = (0i32, 0i32);
    let (mut here, mut ahead) = (0i32, 0i32);
    let mut bits = 0u32;
    for (x, ((&value, error), cell)) in luma
        .iter()
        .zip(incoming.iter_mut())
        .zip(finished.iter_mut())
        .enumerate()
    {
        let level = levels.next(pipeline, value, luma.get(x + 1));
        let (white, e) = quantize(level, *error, carry, ATKINSON_SHIFT);
        *error = e as i16;
        *cell = cell.wrapping_add((here + e) as i16);
        here = ahead + e;
        ahead = e;
        carry = carry_next + e;
        carry_next = e;
        bits = (bits << 1) | u32::from(white);
        if x & 7 == 7 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let Some(past_left_edge) = finished.first_mut() {
        *past_left_edge = 0;
    }
    if let [below_last, past_right_edge, ..] = tail {
        *below_last = below_last.wrapping_add(here as i16);
        *past_right_edge = 0;
    }
    let partial = width & 7;
    if partial != 0 {
        let pad = 8 - partial;
        if let Some(byte) = outs.next() {
            *byte = ((bits << pad) | ((1 << pad) - 1)) as u8;
        }
    }
}

/// Diffuses one row with Atkinson's kernel, right to left, as the mirror
/// image of [`atkinson_rightward`]. Pixel `x` adds to cell `x + 2` of
/// `below`, and bytes fill from the last one, which starts with its padding
/// bits already white.
fn atkinson_leftward<const ID: u8>(
    luma: &[u8],
    above: &mut [i16],
    below: &mut [i16],
    out: &mut [u8],
) {
    let pipeline = DitherPipeline::from_id(ID);
    let width = luma.len();
    let (Some(incoming), Some((head, finished))) =
        (above.get_mut(1..=width), below.split_at_mut_checked(2))
    else {
        return;
    };
    let mut outs = out.iter_mut().rev();
    let mut levels = Levels::new(pipeline, luma.last());
    let (mut carry, mut carry_next) = (0i32, 0i32);
    let (mut here, mut ahead) = (0i32, 0i32);
    let mut bits = match width & 7 {
        0 => 0,
        partial => 0xFFu32 >> partial,
    };
    for (x, ((&value, error), cell)) in luma
        .iter()
        .zip(incoming.iter_mut())
        .zip(finished.iter_mut())
        .enumerate()
        .rev()
    {
        let level = levels.next(pipeline, value, luma.get(x.wrapping_sub(1)));
        let (white, e) = quantize(level, *error, carry, ATKINSON_SHIFT);
        *error = e as i16;
        *cell = cell.wrapping_add((here + e) as i16);
        here = ahead + e;
        ahead = e;
        carry = carry_next + e;
        carry_next = e;
        bits |= u32::from(white) << (7 - (x & 7));
        if x & 7 == 0 {
            if let Some(byte) = outs.next() {
                *byte = bits as u8;
            }
            bits = 0;
        }
    }
    if let Some(past_right_edge) = finished.last_mut() {
        *past_right_edge = 0;
    }
    if let [past_left_edge, below_first] = head {
        *below_first = below_first.wrapping_add(here as i16);
        *past_left_edge = 0;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec;
    use std::vec::Vec;

    /// Dithers `rows` through `pipeline`, checking the carried error after
    /// every row. A cell holds at most nine errors' worth under
    /// Floyd-Steinberg (weights 3, 5 and 1) and four under Atkinson, and an
    /// error is within ±127.
    fn dither_as(pipeline: DitherPipeline, width: u32, rows: &[Vec<u8>], fill: u8) -> Vec<Vec<u8>> {
        let mut scratch = vec![fill; Ditherer::scratch_bytes(width)];
        let mut ditherer = PipelineDitherer::new(&mut scratch, width, pipeline).unwrap();
        let bound = if pipeline.atkinson { 4 * 127 } else { 9 * 127 };
        rows.iter()
            .map(|row| {
                let mut out = vec![0x5A; Ditherer::packed_len(width)];
                ditherer.row(row, &mut out).unwrap();
                let worst = ditherer.ditherer.cells.iter().map(|cell| cell.abs()).max();
                assert!(worst <= Some(bound), "{pipeline:?} carries {worst:?}");
                out
            })
            .collect()
    }

    /// Dithers `rows` as firmware does, through the build's pipeline.
    fn dither(width: u32, rows: &[Vec<u8>], fill: u8) -> Vec<Vec<u8>> {
        let mut scratch = vec![fill; Ditherer::scratch_bytes(width)];
        let mut ditherer = Ditherer::new(&mut scratch, width).unwrap();
        rows.iter()
            .map(|row| {
                let mut out = vec![0x5A; Ditherer::packed_len(width)];
                ditherer.row(row, &mut out).unwrap();
                out
            })
            .collect()
    }

    /// The level of pixel `x` worked out from the whole row at once: its
    /// tone, then the sharpen from the tones on both sides.
    fn reference_level(pipeline: DitherPipeline, row: &[u8], x: usize) -> i32 {
        let tone = |x: usize| {
            if pipeline.tone_curve {
                i32::from(TONE_CURVE[usize::from(row[x])])
            } else {
                level(row[x])
            }
        };
        let center = tone(x);
        if !pipeline.sharpen {
            return center;
        }
        let left = tone(x.saturating_sub(1));
        let right = tone((x + 1).min(row.len() - 1));
        (center + (2 * center - left - right) / 8).clamp(0, 255)
    }

    /// The textbook algorithms with whole-image error arrays, for
    /// comparison.
    fn reference(pipeline: DitherPipeline, width: usize, rows: &[Vec<u8>]) -> Vec<Vec<u8>> {
        // Two spare cells at each end and two spare rows take what either
        // kernel pushes past an edge.
        let mut errors = vec![vec![0i32; width + 4]; rows.len() + 2];
        let (shift, half) = if pipeline.atkinson { (3, 4) } else { (4, 8) };
        let mut out = Vec::new();
        for (y, row) in rows.iter().enumerate() {
            let mut packed = vec![0xFFu8; width.div_ceil(8)];
            let order: Vec<usize> = if y % 2 == 0 {
                (0..width).collect()
            } else {
                (0..width).rev().collect()
            };
            let step: isize = if y % 2 == 0 { 1 } else { -1 };
            for x in order {
                let cell = x + 2;
                let value = reference_level(pipeline, row, x) + ((errors[y][cell] + half) >> shift);
                let white = value >= 128;
                let e = value - if white { 255 } else { 0 };
                assert!((-127..=127).contains(&e), "{pipeline:?} error {e}");
                if !white {
                    packed[x / 8] &= !(0x80 >> (x % 8));
                }
                let at = |steps: isize| (cell as isize + steps * step) as usize;
                if pipeline.atkinson {
                    errors[y][at(1)] += e;
                    errors[y][at(2)] += e;
                    errors[y + 1][at(-1)] += e;
                    errors[y + 1][cell] += e;
                    errors[y + 1][at(1)] += e;
                    errors[y + 2][cell] += e;
                } else {
                    errors[y][at(1)] += 7 * e;
                    errors[y + 1][at(-1)] += 3 * e;
                    errors[y + 1][cell] += 5 * e;
                    errors[y + 1][at(1)] += e;
                }
            }
            out.push(packed);
        }
        out
    }

    /// Rows that mix noise, a ramp, hatching on off-white paper and a
    /// diagonal gradient, the same for every run.
    fn sample_rows(width: usize, height: usize) -> Vec<Vec<u8>> {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        match y % 4 {
                            0 => seed as u8,
                            1 => (x * 255 / width) as u8,
                            2 if (x + y) % 8 == 0 => 155,
                            2 => 240 + (seed % 16) as u8,
                            _ => ((x * 3 + y * 5) % 256) as u8,
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// FNV-1a over the packed rows of [`sample_rows`] at eight widths, each
    /// row's length mixed in.
    fn sample_digest(dither: impl Fn(u32, &[Vec<u8>]) -> Vec<Vec<u8>>) -> u64 {
        let mut digest = 0xCBF2_9CE4_8422_2325u64;
        for width in [1usize, 7, 8, 9, 33, 100, 528, 792] {
            for row in dither(width as u32, &sample_rows(width, 61)) {
                for &byte in row.iter().chain(&[row.len() as u8]) {
                    digest = (digest ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
                }
            }
        }
        digest
    }

    fn white_percent(pipeline: DitherPipeline, gray: u8) -> u32 {
        let (width, height) = (64u32, 64usize);
        let rows = dither_as(
            pipeline,
            width,
            &vec![vec![gray; width as usize]; height],
            0xA5,
        );
        let white: u32 = rows.iter().flatten().map(|b| b.count_ones()).sum();
        white * 100 / (width * height as u32)
    }

    #[test]
    fn the_default_pipeline_stores_the_bits_main_stored() {
        // The digest of main at 075f2843, taken with this function over
        // `Ditherer::new`.
        const MAIN: u64 = 0xF508_C779_92F6_3FE0;
        assert_eq!(DitherPipeline::default(), DitherPipeline::DEFAULT);
        assert_eq!(DitherPipeline::DEFAULT.id(), 0);
        assert_eq!(
            sample_digest(|width, rows| dither_as(DitherPipeline::DEFAULT, width, rows, 0xA5)),
            MAIN
        );
        if DitherPipeline::BUILD == DitherPipeline::DEFAULT {
            assert_eq!(sample_digest(|width, rows| dither(width, rows, 0xA5)), MAIN);
        }
    }

    #[test]
    fn the_tone_curve_pipelines_store_the_bits_marigold_stores() {
        // Digests of marigold-os 5c3de2d0, whose ditherer always applies
        // the tone curve, over the same rows: its Floyd-Steinberg and its
        // Atkinson, each without and with its sharpen.
        for (id, marigold) in [
            (1u8, 0x2FE1_9336_3085_65CCu64),
            (3, 0xE6BE_970E_FFF7_7CC1),
            (5, 0x0B12_E01A_92B9_7DF4),
            (7, 0xDB7B_9E81_7C24_8313),
        ] {
            let pipeline = DitherPipeline::from_id(id);
            assert!(pipeline.tone_curve);
            assert_eq!(
                sample_digest(|width, rows| dither_as(pipeline, width, rows, 0xA5)),
                marigold,
                "{pipeline:?}"
            );
        }
    }

    #[test]
    fn the_build_ditherer_runs_the_build_pipeline() {
        for width in [1usize, 9, 100] {
            let rows = sample_rows(width, 13);
            assert_eq!(
                dither(width as u32, &rows, 0xA5),
                dither_as(DitherPipeline::BUILD, width as u32, &rows, 0xA5),
                "width {width}"
            );
        }
    }

    #[test]
    fn pipelines_number_themselves_and_tag_versions_apart() {
        for (id, pipeline) in DitherPipeline::ALL.into_iter().enumerate() {
            assert_eq!(usize::from(pipeline.id()), id);
            assert_eq!(DitherPipeline::from_id(id as u8), pipeline);
            // The tag leaves a version's low byte alone and is zero only
            // for the default.
            assert_eq!(pipeline.version_tag() & 0xFF, 0);
            assert_eq!(usize::from(pipeline.version_tag() >> 8), id);
        }
        assert_eq!(DitherPipeline::DEFAULT.version_tag(), 0);
        assert_eq!(
            DitherPipeline::BUILD,
            DitherPipeline {
                tone_curve: cfg!(feature = "dither-tone-curve"),
                atkinson: cfg!(feature = "dither-atkinson"),
                sharpen: cfg!(feature = "dither-sharpen"),
            }
        );
    }

    #[test]
    fn white_stays_white_and_black_stays_black() {
        for pipeline in DitherPipeline::ALL {
            for width in [1u32, 7, 8, 9, 16, 33, 800] {
                let white = dither_as(pipeline, width, &vec![vec![255; width as usize]; 5], 0xA5);
                assert!(
                    white.iter().flatten().all(|&b| b == 0xFF),
                    "{pipeline:?} width {width}"
                );

                let black = dither_as(pipeline, width, &vec![vec![0; width as usize]; 5], 0xA5);
                let partial = width % 8;
                for row in &black {
                    let (last, full) = row.split_last().unwrap();
                    assert!(full.iter().all(|&b| b == 0), "{pipeline:?} width {width}");
                    // Padding bits past the last pixel are white.
                    let expected = if partial == 0 { 0 } else { 0xFF >> partial };
                    assert_eq!(*last, expected, "{pipeline:?} width {width}");
                }
            }
        }
    }

    #[test]
    fn the_white_point_and_lighter_dither_to_pure_white() {
        assert_eq!(level(WHITE_POINT), 255);
        assert_eq!(level(255), 255);
        assert_eq!(level(0), 0);
        assert!(level(WHITE_POINT - 1) < 255);
        // Monotonic, so no tone is ever darkened past a darker one.
        for luma in 1..=255u8 {
            assert!(level(luma) >= level(luma - 1), "{luma}");
        }
        let width = 64u32;
        for pipeline in DitherPipeline::ALL {
            for gray in WHITE_POINT..=255 {
                let rows = dither_as(pipeline, width, &vec![vec![gray; width as usize]; 8], 0xA5);
                assert!(
                    rows.iter().flatten().all(|&b| b == 0xFF),
                    "{pipeline:?} gray {gray}"
                );
            }
            // Off-white paper that varies from pixel to pixel stays clean
            // too, the sharpen included, since it runs after the tone step.
            let paper: Vec<Vec<u8>> = (0..8)
                .map(|y| {
                    (0..width as usize)
                        .map(|x| WHITE_POINT + ((x * 7 + y * 11) % 16) as u8)
                        .collect()
                })
                .collect();
            let rows = dither_as(pipeline, width, &paper, 0xA5);
            assert!(rows.iter().flatten().all(|&b| b == 0xFF), "{pipeline:?}");
        }
    }

    #[test]
    fn the_tone_curve_keeps_its_ends_and_lifts_shadows() {
        let curve = |luma: u8| i32::from(TONE_CURVE[usize::from(luma)]);
        assert_eq!(curve(0), 0);
        assert_eq!(curve(WHITE_POINT), 255);
        assert_eq!(curve(255), 255);
        assert!(curve(WHITE_POINT - 1) < 255);
        // Monotonic, so no tone is ever darkened past a darker one.
        for luma in 1..=255u8 {
            assert!(curve(luma) >= curve(luma - 1), "{luma}");
        }
        // The curve lifts two dark tones and keeps a highlight off white.
        assert_eq!(curve(40), 56);
        assert_eq!(curve(128), 139);
        assert_eq!(curve(200), 208);
        // Where it stands against the white-point stretch.
        for luma in 0..=255u8 {
            let (curve, stretch) = (curve(luma), level(luma));
            match luma {
                0 | 144..=155 | 235..=238 | WHITE_POINT..=255 => assert_eq!(curve, stretch),
                1..=143 => assert!(curve > stretch && curve <= stretch + 15, "{luma}"),
                156..=234 => assert!(curve < stretch && curve >= stretch - 4, "{luma}"),
                239 => assert_eq!(curve, stretch + 1),
            }
        }
    }

    #[test]
    fn the_tone_curve_is_its_formula() {
        for luma in 0..=255u8 {
            let exact = if luma >= WHITE_POINT {
                255.0
            } else {
                let t = f64::from(luma) / f64::from(WHITE_POINT);
                255.0 * (0.86 * t.powf(0.76) + 0.14 * t.powi(4))
            };
            assert_eq!(TONE_CURVE[usize::from(luma)], exact.round() as u8, "{luma}");
            // No entry sits near enough to a half for a libm to round it
            // the other way.
            let from_half = ((exact - exact.floor()) - 0.5).abs();
            assert!(luma >= WHITE_POINT || from_half > 1e-3, "{luma}");
        }
    }

    #[test]
    fn mid_gray_is_about_half_black() {
        // The stretch puts 128 at 136 and the curve at 139, a little over
        // half white. Atkinson drops a quarter of the error, which pulls a
        // flat gray toward the nearer end.
        for pipeline in DitherPipeline::ALL {
            let white = white_percent(pipeline, 128);
            assert!((45..=62).contains(&white), "{pipeline:?} {white}% white");
        }
        let white = white_percent(DitherPipeline::DEFAULT, 128);
        assert!((50..=55).contains(&white), "{white}% white");
    }

    #[test]
    fn a_lighter_gray_is_never_dithered_darker() {
        for pipeline in DitherPipeline::ALL {
            let whites: Vec<u32> = [0u8, 20, 40, 80, 128, 160, 200, 230, 240]
                .into_iter()
                .map(|gray| white_percent(pipeline, gray))
                .collect();
            assert!(whites.is_sorted(), "{pipeline:?} {whites:?}");
            assert_eq!(whites.first(), Some(&0), "{pipeline:?}");
            assert_eq!(whites.last(), Some(&100), "{pipeline:?}");
        }
        // The ramp marigold-os checks for its own pipeline, all three on.
        let all = DitherPipeline::from_id(7);
        for (gray, range) in [
            (40u8, 10..=22),
            (80, 28..=42),
            (128, 50..=62),
            (160, 64..=78),
            (200, 84..=95),
        ] {
            let white = white_percent(all, gray);
            assert!(range.contains(&white), "gray {gray} is {white}% white");
        }
    }

    #[test]
    fn packs_msb_first_with_white_padding() {
        // Pure black and white carry no error, and the sharpen leaves both
        // where they are, so the bits are exact in every pipeline.
        let row = vec![255, 0, 255, 0, 0, 0, 0, 0, 0, 255];
        for pipeline in DitherPipeline::ALL {
            let out = dither_as(pipeline, 10, &[row.clone(), row.clone()], 0);
            assert_eq!(out[0], vec![0b1010_0000, 0b0111_1111], "{pipeline:?}");
            // The second row runs right to left and must pack identically.
            assert_eq!(out[1], vec![0b1010_0000, 0b0111_1111], "{pipeline:?}");

            assert_eq!(
                dither_as(pipeline, 3, &[vec![0, 255, 0]], 0),
                vec![vec![0b0101_1111]]
            );
            assert_eq!(
                dither_as(pipeline, 1, &[vec![0]], 0),
                vec![vec![0b0111_1111]]
            );
            assert_eq!(
                dither_as(pipeline, 8, &[vec![0, 0, 0, 0, 0, 0, 0, 255]], 0),
                vec![vec![0b0000_0001]]
            );
        }
    }

    #[test]
    fn matches_the_textbook_algorithms_and_ignores_dirty_scratch() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for width in [1usize, 2, 3, 7, 8, 9, 31, 33, 100] {
            // Eleven rows, so Atkinson's share two rows down lands in both
            // scan directions several times.
            let rows: Vec<Vec<u8>> = (0..11)
                .map(|_| (0..width).map(|_| next() as u8).collect())
                .collect();
            for pipeline in DitherPipeline::ALL {
                let expected = reference(pipeline, width, &rows);
                for fill in [0u8, 0xA5, 0xFF] {
                    assert_eq!(
                        dither_as(pipeline, width as u32, &rows, fill),
                        expected,
                        "{pipeline:?} width {width} fill {fill:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_carried_error_stays_in_range_on_the_harshest_rows() {
        // `dither_as` checks the cells after every row. These rows push the
        // error as far as it goes: levels just under and just over the
        // threshold, and black against white for the sharpen to overshoot.
        let width = 67usize;
        let harsh: [fn(usize, usize) -> u8; 5] = [
            |_, _| 120,
            |_, _| 121,
            |x, _| if x % 2 == 0 { 0 } else { 255 },
            |x, y| if (x + y) % 2 == 0 { 120 } else { 121 },
            |x, y| if (x / 3 + y / 2) % 2 == 0 { 1 } else { 239 },
        ];
        for pipeline in DitherPipeline::ALL {
            for pixel in harsh {
                let rows: Vec<Vec<u8>> = (0..200)
                    .map(|y| (0..width).map(|x| pixel(x, y)).collect())
                    .collect();
                assert_eq!(
                    dither_as(pipeline, width as u32, &rows, 0xA5),
                    reference(pipeline, width, &rows),
                    "{pipeline:?}"
                );
            }
        }
    }

    /// The levels [`Levels`] hands a scan, put back in pixel order.
    fn scanned_levels(pipeline: DitherPipeline, row: &[u8], rightward: bool) -> Vec<i32> {
        let mut out = vec![0; row.len()];
        if rightward {
            let mut levels = Levels::new(pipeline, row.first());
            for (x, &value) in row.iter().enumerate() {
                out[x] = levels.next(pipeline, value, row.get(x + 1));
            }
        } else {
            let mut levels = Levels::new(pipeline, row.last());
            for (x, &value) in row.iter().enumerate().rev() {
                out[x] = levels.next(pipeline, value, row.get(x.wrapping_sub(1)));
            }
        }
        out
    }

    #[test]
    fn the_sharpen_takes_an_edge_pixel_for_the_neighbor_past_it() {
        let sharpen = DitherPipeline {
            sharpen: true,
            ..DitherPipeline::DEFAULT
        };
        // Stretched, 60, 180 and 120 are 63, 191 and 127. The first pixel
        // has itself on its left: 63 + (126 - 63 - 191) / 8. The last has
        // itself on its right: 127 + (254 - 191 - 127) / 8.
        for rightward in [true, false] {
            assert_eq!(
                scanned_levels(sharpen, &[60, 180, 120], rightward),
                [47, 215, 119]
            );
            // One pixel is its own neighbor on both sides, and so unmoved.
            assert_eq!(scanned_levels(sharpen, &[60], rightward), [63]);
            // An overshoot stops at black and at white.
            assert_eq!(
                scanned_levels(sharpen, &[0, 255, 0], rightward),
                [0, 255, 0]
            );
            assert_eq!(scanned_levels(sharpen, &[8, 232], rightward), [0, 255]);
        }
        // Both scan directions agree with the whole-row formula, at every
        // width from one pixel up, with and without the tone curve.
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        for width in 1..=17usize {
            let row: Vec<u8> = (0..width)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            for pipeline in DitherPipeline::ALL {
                let expected: Vec<i32> = (0..width)
                    .map(|x| reference_level(pipeline, &row, x))
                    .collect();
                assert!(expected.iter().all(|level| (0..=255).contains(level)));
                assert_eq!(scanned_levels(pipeline, &row, true), expected);
                assert_eq!(scanned_levels(pipeline, &row, false), expected);
            }
        }
    }

    #[test]
    fn the_sharpen_leaves_flat_rows_and_single_columns_alone() {
        for id in 0..4u8 {
            let plain = DitherPipeline::from_id(id);
            let sharp = DitherPipeline {
                sharpen: true,
                ..plain
            };
            for gray in [0u8, 37, 128, 200, 239, 255] {
                let rows = vec![vec![gray; 50]; 9];
                assert_eq!(
                    dither_as(sharp, 50, &rows, 0),
                    dither_as(plain, 50, &rows, 0),
                    "{plain:?} gray {gray}"
                );
            }
            let column = sample_rows(1, 40);
            assert_eq!(
                dither_as(sharp, 1, &column, 0),
                dither_as(plain, 1, &column, 0),
                "{plain:?}"
            );
        }
    }

    #[test]
    fn the_sharpen_keeps_more_ink_in_fine_hatching() {
        // Off-white paper with one-pixel mid-gray hatching, as an engraving
        // has. Marigold-os checks this for Atkinson over the tone curve.
        let width = 64u32;
        let rows: Vec<Vec<u8>> = (0..16)
            .map(|y| {
                (0..width as usize)
                    .map(|x| {
                        if (x + y) % 8 == 0 {
                            155
                        } else {
                            240 + ((x * 3 + y) % 16) as u8
                        }
                    })
                    .collect()
            })
            .collect();
        let black = |pipeline: DitherPipeline| -> u32 {
            let out = dither_as(pipeline, width, &rows, 0xA5);
            let white: u32 = out.iter().flatten().map(|b| b.count_ones()).sum();
            width * out.len() as u32 - white
        };
        for id in 0..4u8 {
            let plain = DitherPipeline::from_id(id);
            let sharp = DitherPipeline {
                sharpen: true,
                ..plain
            };
            assert!(
                black(sharp) > black(plain),
                "{plain:?}: {} sharpened, {} not",
                black(sharp),
                black(plain)
            );
        }
    }

    #[test]
    fn is_deterministic() {
        let rows: Vec<Vec<u8>> = (0..20)
            .map(|y| (0..50).map(|x| ((x * 5 + y * 3) % 256) as u8).collect())
            .collect();
        assert_eq!(dither(50, &rows, 0xA5), dither(50, &rows, 0x00));
    }

    #[test]
    fn works_on_misaligned_scratch() {
        let rows: Vec<Vec<u8>> = (0..4).map(|y| vec![60 + y * 20; 21]).collect();
        let expected = dither(21, &rows, 0);
        let mut backing = vec![0xA5u8; Ditherer::scratch_bytes(21) + 1];
        for offset in 0..2 {
            let scratch = &mut backing[offset..offset + Ditherer::scratch_bytes(21)];
            let mut ditherer = Ditherer::new(scratch, 21).unwrap();
            for (row, want) in rows.iter().zip(&expected) {
                let mut out = [0u8; 3];
                ditherer.row(row, &mut out).unwrap();
                assert_eq!(&out[..], &want[..]);
            }
        }
    }

    #[test]
    fn rejects_bad_arguments() {
        let mut scratch = vec![0u8; Ditherer::scratch_bytes(10)];
        assert_eq!(
            Ditherer::new(&mut scratch, 0).err(),
            Some(DitherError::BadWidth)
        );
        assert_eq!(
            Ditherer::new(&mut scratch[1..], 10).err(),
            Some(DitherError::ScratchTooSmall)
        );
        let mut ditherer = Ditherer::new(&mut scratch, 10).unwrap();
        let mut out = [0u8; 2];
        assert_eq!(ditherer.row(&[0; 9], &mut out), Err(DitherError::BadRow));
        assert_eq!(
            ditherer.row(&[0; 10], &mut out[..1]),
            Err(DitherError::BadRow)
        );
        assert_eq!(ditherer.row(&[0; 10], &mut out), Ok(()));

        for pipeline in DitherPipeline::ALL {
            assert_eq!(
                PipelineDitherer::new(&mut scratch, 0, pipeline).err(),
                Some(DitherError::BadWidth)
            );
            assert_eq!(
                PipelineDitherer::new(&mut scratch[1..], 10, pipeline).err(),
                Some(DitherError::ScratchTooSmall)
            );
            let mut ditherer = PipelineDitherer::new(&mut scratch, 10, pipeline).unwrap();
            assert_eq!(ditherer.row(&[0; 9], &mut out), Err(DitherError::BadRow));
            assert_eq!(
                ditherer.row(&[0; 10], &mut out[..1]),
                Err(DitherError::BadRow)
            );
            assert_eq!(ditherer.row(&[0; 10], &mut out), Ok(()));
        }
    }
}
