//! Antialiased coverage of an outline, as FreeType's smooth rasterizer counts
//! it. The ink cut sits on an exact fraction that hinted stems hit often, so
//! this counts in whole 1/256ths as FreeType does. Floating point lands on
//! either side of the cut.

use skrifa::outline::OutlinePen;

const ONE: i64 = 256;

#[derive(Clone, Copy, Default, PartialEq)]
struct Spot {
    x: i64,
    y: i64,
}

#[derive(Clone, Copy, Default)]
struct Cell {
    cover: i64,
    area: i64,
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

/// Collects an outline and answers how much of each pixel it covers.
pub struct Raster {
    bounds: Bounds,
    width: usize,
    height: usize,
    cells: Vec<Cell>,
    start: Spot,
    at: Spot,
}

impl Raster {
    /// `bounds` has to hold the whole outline. Ink outside it is dropped.
    pub fn new(bounds: Bounds) -> Self {
        let width = bounds.x1.saturating_sub(bounds.x0).max(0) as usize;
        let height = bounds.y1.saturating_sub(bounds.y0).max(0) as usize;
        Self {
            bounds,
            width,
            height,
            cells: vec![Cell::default(); width * height],
            start: Spot::default(),
            at: Spot::default(),
        }
    }

    /// Calls `ink` with every pixel covered by at least `cut` of 255.
    pub fn for_each_inked(&mut self, cut: u8, mut ink: impl FnMut(i32, i32)) {
        self.close();
        for (row, cells) in self.cells.chunks(self.width.max(1)).enumerate() {
            let mut cover = 0;
            for (column, cell) in cells.iter().enumerate() {
                cover += cell.cover;
                // Rounded down, and one lower again for an outline that runs
                // the other way, as FreeType has it.
                let share = (cover * 2 * ONE - cell.area) >> 9;
                let share = if share < 0 { !share } else { share };
                if share.min(255) >= i64::from(cut) {
                    ink(self.bounds.x0 + column as i32, self.bounds.y0 + row as i32);
                }
            }
        }
    }

    /// Adds a stretch of line that stays in one cell. Positions are inside
    /// the cell, 0 to 256.
    fn stretch(&mut self, cell: (i64, i64), from: (i64, i64), to: (i64, i64)) {
        let column = cell.0 - i64::from(self.bounds.x0);
        let row = cell.1 - i64::from(self.bounds.y0);
        if column < 0 || row < 0 || column >= self.width as i64 || row >= self.height as i64 {
            return;
        }
        if let Some(cell) = self
            .cells
            .get_mut(row as usize * self.width + column as usize)
        {
            cell.cover += to.1 - from.1;
            cell.area += (to.1 - from.1) * (from.0 + to.0);
        }
    }

    fn line(&mut self, to: Spot) {
        let from = std::mem::replace(&mut self.at, to);
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        if dy == 0 {
            return;
        }
        let min_y = i64::from(self.bounds.y0) * ONE;
        let max_y = i64::from(self.bounds.y1) * ONE;
        if (from.y <= min_y && to.y <= min_y) || (from.y >= max_y && to.y >= max_y) {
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
        let bent = |a: i64, b: i64, c: i64, d: i64| {
            (2 * a - 3 * b + d).abs() > ONE / 2 || (a - 3 * c + 2 * d).abs() > ONE / 2
        };
        if depth == 16 || !(bent(a.x, b.x, c.x, d.x) || bent(a.y, b.y, c.y, d.y)) {
            self.line(d);
            return;
        }
        let mix = |weights: [i64; 4], shift: u32| Spot {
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

/// FreeType's outlines are in 1/64ths of a pixel, and its rasterizer counts
/// in quarters of those.
fn spot(x: f32, y: f32) -> Spot {
    const MAX_PIXEL: f32 = 1_048_576.0;
    let fixed = |v: f32| {
        if !v.is_finite() {
            return 0;
        }
        ((v.clamp(-MAX_PIXEL, MAX_PIXEL) * 64.0).round() as i64) * 4
    };
    Spot {
        x: fixed(x),
        y: fixed(y),
    }
}

impl OutlinePen for Raster {
    fn move_to(&mut self, x: f32, y: f32) {
        self.close();
        self.start = spot(x, y);
        self.at = self.start;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.line(spot(x, y));
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (a, b, c) = (self.at, spot(cx, cy), spot(x, y));
        // FreeType halves a curve until it bends by less than a quarter of a
        // pixel. That is coarse enough to see, so the same count matters.
        let mut bend = (a.x + c.x - 2 * b.x).abs().max((a.y + c.y - 2 * b.y).abs());
        let mut pieces = 1;
        while bend > ONE / 4 && pieces < 1 << 12 {
            bend >>= 2;
            pieces *= 2;
        }
        for i in 1..=pieces {
            let j = i128::from(pieces - i);
            let ii = i128::from(i);
            let denom = i128::from(pieces) * i128::from(pieces);
            let on = |a: i64, b: i64, c: i64| {
                let (a, b, c) = (i128::from(a), i128::from(b), i128::from(c));
                ((j * j * a + 2 * ii * j * b + ii * ii * c).div_euclid(denom)) as i64
            };
            self.line(Spot {
                x: on(a.x, b.x, c.x),
                y: on(a.y, b.y, c.y),
            });
        }
    }

    fn curve_to(&mut self, bx: f32, by: f32, cx: f32, cy: f32, x: f32, y: f32) {
        self.cubic([self.at, spot(bx, by), spot(cx, cy), spot(x, y)], 0);
    }

    fn close(&mut self) {
        if self.at != self.start {
            self.line(self.start);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extreme_and_non_finite_coords_do_not_panic_or_hang() {
        let mut raster = Raster::new(Bounds {
            x0: 0,
            y0: 0,
            x1: 8,
            y1: 8,
        });
        raster.move_to(f32::NAN, f32::INFINITY);
        raster.line_to(f32::NEG_INFINITY, 1e12);
        raster.quad_to(-1e12, 1e12, 1e12, -1e12);
        raster.curve_to(-1e12, -1e12, 1e12, 1e12, 0.0, 20.0);
        raster.close();
        raster.for_each_inked(112, |_, _| {});

        // Out-of-bounds row must be ignored without wrapping.
        let mut tiny = Raster::new(Bounds {
            x0: 0,
            y0: 0,
            x1: 2,
            y1: 2,
        });
        tiny.stretch((0, i64::MAX), (0, 0), (0, 256));
        tiny.stretch((0, 5), (0, 0), (0, 256));
        let mut hits = 0;
        tiny.for_each_inked(1, |_, _| hits += 1);
        assert_eq!(hits, 0);
    }
}
