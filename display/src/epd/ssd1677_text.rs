//! One-pass text with one gray level on an SSD1677, for the Sticky's
//! `gray-text` bench. Nothing in a release build uses it.
//!
//! The tables are from FreeInk (freeink-sdk a8be81a, `Ssd1677Luts.h` and
//! `X4ProTextAaLuts.h`), which took them from the X4 Pro's stock firmware. The
//! controller picks one of four drive rows per pixel from its two planes, as
//! `RED << 1 | BW`: black, hold, gray, white. Those are the codes
//! [`uc8279_text`](super::uc8279_text) uses, with `RED` as the low bit.

use core::ops::Range;

use super::uc8279_text::Tones;
use crate::fb::Framebuffer;
use crate::ROW_BYTES;

/// Bytes of a table that [`super::ssd1677::CMD_WRITE_LUT`] takes.
pub const LUT_BYTES: usize = 105;
const LEVEL_BYTES: usize = 10;
const GROUPS: usize = 10;
const HOLD_ROW: usize = 1;

/// A drive table and the voltages that go with it.
#[derive(Clone, Copy)]
pub struct TextWaveform {
    pub lut: [u8; LUT_BYTES],
    pub gate: u8,
    pub source: [u8; 3],
    pub vcom: u8,
}

/// Drive levels for black, hold, gray and white (groups 0 and 1), the frames of
/// each group's four phases, and the frame rate bytes. VCOM's row stays zero.
const fn waveform(
    levels: [[u8; 2]; 4],
    groups: &[[u8; 5]],
    rate: [u8; 5],
    vcom: u8,
) -> TextWaveform {
    let mut lut = [0; LUT_BYTES];
    let mut row = 0;
    while row < levels.len() {
        lut[row * LEVEL_BYTES] = levels[row][0];
        lut[row * LEVEL_BYTES + 1] = levels[row][1];
        row += 1;
    }
    let mut group = 0;
    while group < groups.len() {
        let mut i = 0;
        while i < 5 {
            lut[50 + group * 5 + i] = groups[group][i];
            i += 1;
        }
        group += 1;
    }
    let mut i = 0;
    while i < 5 {
        lut[100 + i] = rate[i];
        i += 1;
    }
    TextWaveform {
        lut,
        gate: 0x17,
        source: [0x41, 0xA8, 0x32],
        vcom,
    }
}

/// FreeInk's `lut_sticky_text`, 28 frames. Its hold row drives two frames toward
/// white, so use it with [`Hold::White`] only.
pub const FREEINK_STICKY: TextWaveform = waveform(
    [[0x15, 0x54], [0x00, 0x80], [0xA9, 0x40], [0x0A, 0xAA]],
    &[
        [0x03, 0x01, 0x02, 0x02, 0x00],
        [0x02, 0x08, 0x02, 0x08, 0x00],
    ],
    [0x33; 5],
    0x30,
);

/// The X4 Pro's newer stock table for a normal page, 19 frames
/// (`kTextSsd1677Normal`). Its hold row drives nothing.
pub const STOCK_NORMAL: TextWaveform = waveform(
    [[0x55, 0x00], [0x00, 0x00], [0x60, 0x00], [0xAA, 0x00]],
    &[
        [0x06, 0x02, 0x06, 0x04, 0x00],
        [0x01, 0x00, 0x00, 0x00, 0x00],
    ],
    [0x22, 0x33, 0x33, 0x33, 0x33],
    0x08,
);

/// The stock cleaning table, 38 frames (`kTextSsd1677Clean`), for
/// [`Hold::Nothing`].
pub const STOCK_CLEAN: TextWaveform = waveform(
    [[0xAA, 0x55], [0x55, 0x12], [0x55, 0x12], [0x55, 0xAA]],
    &[
        [0x06, 0x02, 0x06, 0x04, 0x00],
        [0x06, 0x04, 0x06, 0x02, 0x00],
        [0x02, 0x00, 0x00, 0x00, 0x00],
    ],
    [0x22, 0x33, 0x33, 0x33, 0x33],
    0x28,
);

impl TextWaveform {
    pub const fn with_vcom(mut self, vcom: u8) -> Self {
        self.vcom = vcom;
        self
    }

    /// The same table with held pixels at rest, for a refresh of one window.
    pub const fn with_silent_hold(mut self) -> Self {
        let mut i = 0;
        while i < LEVEL_BYTES {
            self.lut[HOLD_ROW * LEVEL_BYTES + i] = 0;
            i += 1;
        }
        self
    }

    pub const fn holds_still(&self) -> bool {
        let mut i = 0;
        while i < LEVEL_BYTES {
            if self.lut[HOLD_ROW * LEVEL_BYTES + i] != 0 {
                return false;
            }
            i += 1;
        }
        true
    }

    pub const fn frames(&self) -> u32 {
        let mut total = 0;
        let mut group = 0;
        while group < GROUPS {
            let at = 50 + group * 5;
            let mut once = 0;
            let mut phase = 0;
            while phase < 4 {
                once += self.lut[at + phase] as u32;
                phase += 1;
            }
            total += once * (self.lut[at + 4] as u32 + 1);
            group += 1;
        }
        total
    }
}

const _: () = assert!(FREEINK_STICKY.frames() == 28 && !FREEINK_STICKY.holds_still());
const _: () = assert!(STOCK_NORMAL.frames() == 19 && STOCK_NORMAL.holds_still());
const _: () = assert!(STOCK_CLEAN.frames() == 38);

/// Which pixels of the next page keep what the glass shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// Pixels that stay black and pixels that stay white. The table's hold row
    /// must drive nothing.
    BlackAndWhite,
    /// Pixels that stay white. The refresh drives black ones again, as FreeInk does.
    White,
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plane {
    Bw,
    Red,
}

const fn split(tones: Tones) -> (u8, u8, u8) {
    let gray = tones.gray & !tones.black;
    (tones.black, gray, !(tones.black | gray))
}

/// The `(RED, BW)` bytes that take eight pixels from `shown` to `next`.
pub const fn codes(hold: Hold, shown: Tones, next: Tones) -> (u8, u8) {
    let (black, gray, white) = split(next);
    let (shown_black, _, shown_white) = split(shown);
    let held = match hold {
        Hold::BlackAndWhite => (black & shown_black) | (white & shown_white),
        Hold::White => white & shown_white,
        Hold::Nothing => 0,
    };
    ((gray | white) & !held, white | held)
}

/// One plane of a refresh from `shown` to `next`, for the rows that start at
/// `first_row` and fill `out`. Bytes of a row outside `columns` hold.
pub fn fill_rows(
    [shown, next]: [&Framebuffer; 2],
    hold: Hold,
    columns: &Range<usize>,
    plane: Plane,
    first_row: usize,
    out: &mut [u8],
) {
    let tones = |fb: &Framebuffer, at: usize| {
        let ink = |fb: &Framebuffer| !fb.bytes().get(at).copied().unwrap_or(0xFF);
        Tones {
            black: ink(fb),
            gray: fb.gray_plane().map_or(0, ink),
        }
    };
    for (offset, out) in out.iter_mut().enumerate() {
        let at = first_row * ROW_BYTES + offset;
        let (red, bw) = if columns.contains(&(at % ROW_BYTES)) {
            codes(hold, tones(shown, at), tones(next, at))
        } else {
            (0x00, 0xFF)
        };
        *out = match plane {
            Plane::Bw => bw,
            Plane::Red => red,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epd::uc8279_text::{text_codes, TextPass};

    const ALL: [Tones; 3] = [
        Tones {
            black: 0xFF,
            gray: 0,
        },
        Tones {
            black: 0,
            gray: 0xFF,
        },
        Tones { black: 0, gray: 0 },
    ];

    /// `RED << 1 | BW`, the drive row of a byte whose pixels are all alike.
    fn row(hold: Hold, shown: Tones, next: Tones) -> u8 {
        let (red, bw) = codes(hold, shown, next);
        assert!(matches!(red, 0 | 0xFF) && matches!(bw, 0 | 0xFF));
        (red & 1) << 1 | (bw & 1)
    }

    #[test]
    fn a_driven_pixel_picks_the_row_of_its_tone() {
        for shown in ALL {
            assert_eq!(ALL.map(|next| row(Hold::Nothing, shown, next)), [0, 2, 3]);
        }
    }

    #[test]
    fn only_pixels_that_keep_their_tone_hold() {
        let [black, gray, white] = ALL;
        for hold in [Hold::BlackAndWhite, Hold::White] {
            for (shown, next) in [(black, white), (white, black), (gray, black), (gray, white)] {
                assert_ne!(row(hold, shown, next), 1);
            }
            assert_eq!(row(hold, white, white), 1);
            assert_eq!(row(hold, gray, gray), 2);
        }
        assert_eq!(row(Hold::BlackAndWhite, black, black), 1);
        // FreeInk's hold row lightens, so black must not take it.
        assert_eq!(row(Hold::White, black, black), 0);
    }

    #[test]
    fn the_codes_are_the_uc8279s() {
        for shown in ALL {
            for next in ALL {
                assert_eq!(
                    codes(Hold::BlackAndWhite, shown, next),
                    text_codes(TextPass::Normal, shown, next)
                );
                assert_eq!(
                    codes(Hold::Nothing, shown, next),
                    text_codes(TextPass::Clean, shown, next)
                );
            }
        }
    }

    #[test]
    fn bytes_outside_the_window_hold() {
        let shown = Framebuffer::new();
        let mut next = Framebuffer::new();
        next.clear(false);
        let mut out = [0u8; 2 * ROW_BYTES];
        for (plane, inside, outside) in [(Plane::Bw, 0x00, 0xFF), (Plane::Red, 0x00, 0x00)] {
            fill_rows([&shown, &next], Hold::White, &(25..50), plane, 7, &mut out);
            for (at, byte) in out.iter().enumerate() {
                let expected = if (25..50).contains(&(at % ROW_BYTES)) {
                    inside
                } else {
                    outside
                };
                assert_eq!(*byte, expected, "{plane:?} {at}");
            }
        }
    }
}
