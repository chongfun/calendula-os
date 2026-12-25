//! Antialiased coverage of an outline, as FreeType's smooth rasterizer counts
//! it. The ink cut sits on an exact fraction that hinted stems hit often, so
//! this counts in whole 1/256ths as FreeType does. Floating point lands on
//! either side of the cut.

use alloc::vec::Vec;

use skrifa::outline::OutlinePen;

use crate::round;

/// Positions count from the corner of the box, which keeps every product in 32
/// bits. The ESP32-S3 divides 64 in software.
type Num = i32;
const ONE: Num = 256;

#[derive(Clone, Copy, Default, PartialEq)]
struct Spot {
    x: Num,
    y: Num,
}

#[derive(Clone, Copy, Default)]
struct Cell {
    cover: Num,
    area: Num,
}

/// A pixel box with y pointing up, from `x0, y0` up to but not including
/// `x1, y1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl Bounds {
    pub fn width(&self) -> usize {
        (self.x1 - self.x0).max(0) as usize
    }

    pub fn height(&self) -> usize {
        (self.y1 - self.y0).max(0) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.width() == 0 || self.height() == 0
    }

    pub fn join(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

/// Collects an outline and answers how much of each pixel it covers.
#[derive(Default)]
pub struct Raster {
    bounds: Bounds,
    cells: Vec<Cell>,
    start: Spot,
    at: Spot,
}

impl Raster {
    /// Start over with a box that has to hold the whole outline. Ink outside it
    /// is dropped. The memory is kept.
    pub fn reset(&mut self, bounds: Bounds) {
        self.bounds = bounds;
        self.cells.clear();
        self.cells
            .resize(bounds.width() * bounds.height(), Cell::default());
        (self.start, self.at) = (Spot::default(), Spot::default());
    }

    /// Calls `ink` with the coverage of every pixel that has any, of 255.
    pub fn for_each_covered(&mut self, mut ink: impl FnMut(i32, i32, u8)) {
        self.close();
        for (row, cells) in self.cells.chunks(self.bounds.width().max(1)).enumerate() {
            let mut cover = 0;
            for (column, cell) in cells.iter().enumerate() {
                cover += cell.cover;
                // Rounded down, and one lower again for an outline that runs
                // the other way, as FreeType has it.
                let share = (cover * 2 * ONE - cell.area) >> 9;
                let share = if share < 0 { !share } else { share }.min(255);
                if share > 0 {
                    ink(
                        self.bounds.x0 + column as i32,
                        self.bounds.y0 + row as i32,
                        share as u8,
                    );
                }
            }
        }
    }

    /// Adds a stretch of line that stays in one cell. Positions are inside
    /// the cell, 0 to 256.
    fn stretch(&mut self, cell: (Num, Num), from: (Num, Num), to: (Num, Num)) {
        let (Ok(column), Ok(row)) = (usize::try_from(cell.0), usize::try_from(cell.1)) else {
            return;
        };
        let width = self.bounds.width();
        if column >= width {
            return;
        }
        if let Some(cell) = self.cells.get_mut(row * width + column) {
            cell.cover += to.1 - from.1;
            cell.area += (to.1 - from.1) * (from.0 + to.0);
        }
    }

    /// FreeType's outlines are in 1/64ths of a pixel, and its rasterizer counts
    /// in quarters of those.
    fn spot(&self, x: f32, y: f32) -> Spot {
        let fixed = |v: f32, from: i32| round(v * 64.0) * 4 - from * ONE;
        Spot {
            x: fixed(x, self.bounds.x0),
            y: fixed(y, self.bounds.y0),
        }
    }

    fn line(&mut self, to: Spot) {
        let from = core::mem::replace(&mut self.at, to);
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        if dy == 0 {
            return;
        }
        let mut cell = (from.x.div_euclid(ONE), from.y.div_euclid(ONE));
        let last = (to.x.div_euclid(ONE), to.y.div_euclid(ONE));
        let mut at = (from.x.rem_euclid(ONE), from.y.rem_euclid(ONE));
        // Which side of the line a point of the cell is on, taken at the
        // cell's lower left corner. Its sign at each corner says which edge
        // the line leaves by.
        let mut side = dx * at.1 - dy * at.0;
        while cell != last {
            let (out, next, step);
            if dx < 0 && side <= 0 && side - dx * ONE > 0 {
                out = (0, side / dx);
                (next, step) = ((ONE, out.1), (-1, 0));
                side -= dy * ONE;
            } else if dx > 0 && side + dy * ONE >= 0 && side + dy * ONE <= dx * ONE {
                side += dy * ONE;
                out = (ONE, side / dx);
                (next, step) = ((0, out.1), (1, 0));
            } else if dy > 0 {
                side -= dx * ONE;
                out = (-side / dy, ONE);
                (next, step) = ((out.0, 0), (0, 1));
            } else {
                out = (-side / dy, 0);
                side += dx * ONE;
                (next, step) = ((out.0, ONE), (0, -1));
            }
            self.stretch(cell, at, out);
            at = next;
            cell = (cell.0 + step.0, cell.1 + step.1);
        }
        self.stretch(cell, at, (to.x - last.0 * ONE, to.y - last.1 * ONE));
    }

    fn cubic(&mut self, [a, b, c, d]: [Spot; 4], depth: u8) {
        let bent = |a: Num, b: Num, c: Num, d: Num| {
            (2 * a - 3 * b + d).abs() > ONE / 2 || (a - 3 * c + 2 * d).abs() > ONE / 2
        };
        if depth == 16 || !(bent(a.x, b.x, c.x, d.x) || bent(a.y, b.y, c.y, d.y)) {
            self.line(d);
            return;
        }
        let mix = |weights: [Num; 4], shift: u32| Spot {
            x: (weights[0] * a.x + weights[1] * b.x + weights[2] * c.x + weights[3] * d.x) >> shift,
            y: (weights[0] * a.y + weights[1] * b.y + weights[2] * c.y + weights[3] * d.y) >> shift,
        };
        let middle = mix([1, 3, 3, 1], 3);
        let first = [a, mix([1, 1, 0, 0], 1), mix([1, 2, 1, 0], 2), middle];
        let second = [middle, mix([0, 1, 2, 1], 2), mix([0, 0, 1, 1], 1), d];
        self.cubic(first, depth + 1);
        self.cubic(second, depth + 1);
    }
}

impl OutlinePen for Raster {
    fn move_to(&mut self, x: f32, y: f32) {
        self.close();
        self.start = self.spot(x, y);
        self.at = self.start;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.line(self.spot(x, y));
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (a, b, c) = (self.at, self.spot(cx, cy), self.spot(x, y));
        // FreeType halves a curve until it bends by less than a quarter of a
        // pixel. That is coarse enough to see, so the same count matters.
        let mut bend = (a.x + c.x - 2 * b.x).abs().max((a.y + c.y - 2 * b.y).abs());
        let mut pieces = 1;
        while bend > ONE / 4 && pieces < 1 << 12 {
            bend >>= 2;
            pieces *= 2;
        }
        for i in 1..=pieces {
            let j = pieces - i;
            let on = |a: Num, b: Num, c: Num| {
                (j * j * a + 2 * i * j * b + i * i * c).div_euclid(pieces * pieces)
            };
            self.line(Spot {
                x: on(a.x, b.x, c.x),
                y: on(a.y, b.y, c.y),
            });
        }
    }

    fn curve_to(&mut self, bx: f32, by: f32, cx: f32, cy: f32, x: f32, y: f32) {
        let (b, c, d) = (self.spot(bx, by), self.spot(cx, cy), self.spot(x, y));
        self.cubic([self.at, b, c, d], 0);
    }

    fn close(&mut self) {
        if self.at != self.start {
            self.line(self.start);
        }
    }
}
