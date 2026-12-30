//! One-pass text with one gray level on the UC8279 X4-family panel.
//!
//! Ported from FreeInk's `X4ProTextAa.h` and `X4ProTextAaLuts.h` (freeink-sdk
//! c434977), whose tables come from the panel vendor's firmware. Each pixel
//! carries a two-bit code, `DTM1` the low bit and `DTM2` the high bit, that
//! picks one of four drive rows, so black, gray and white pixels all move in
//! the same refresh.
//!
//! FreeInk also keeps a charge estimate per pixel and releases some held white
//! pixels into a white drive. That is left out here, so on a normal page a
//! pixel that stays black or stays white always rests.

use super::uc8279_x4::{gate_row, GateRow, RamPlane, LUT_REGISTERS, ROW_BYTES};
use crate::fb::Framebuffer;

/// LUT option register, which FreeInk writes as zeros before the tables.
pub const CMD_LUT_OPTION: u8 = 0x2A;
pub const LUT_OPTION: [u8; 3] = [0x00; 3];

/// Bytes in each of the five tables.
pub const TABLE_LEN: usize = 49;
const GROUP_LEN: usize = 7;
const GROUPS: usize = TABLE_LEN / GROUP_LEN;

/// Tables for [`LUT_REGISTERS`] in order: VCOM, then codes 11 (white), 10
/// (hold), 01 (gray) and 00 (black). A group is `[repeat, A, B, C, D, repeat
/// AB, repeat CD]`, and a phase byte is `rail << 6 | frames`, where rail 1
/// drives toward black and rail 2 toward white.
pub struct TextLut {
    tables: [[u8; TABLE_LEN]; LUT_REGISTERS.len()],
}

const TABLE_GRAY: usize = 3;
const TABLE_HOLD: usize = 2;

const fn table(groups: &[[u8; GROUP_LEN]]) -> [u8; TABLE_LEN] {
    let mut out = [0; TABLE_LEN];
    let mut g = 0;
    while g < groups.len() {
        let mut i = 0;
        while i < GROUP_LEN {
            out[g * GROUP_LEN + i] = groups[g][i];
            i += 1;
        }
        g += 1;
    }
    out
}

const REST: [u8; GROUP_LEN] = [0x01, 0x06, 0x02, 0x06, 0x04, 0x01, 0x01];
const TO_WHITE: [u8; GROUP_LEN] = [0x01, 0x86, 0x82, 0x86, 0x84, 0x01, 0x01];
const TO_BLACK: [u8; GROUP_LEN] = [0x01, 0x46, 0x42, 0x46, 0x44, 0x01, 0x01];

const fn tail(frames: u8) -> [u8; GROUP_LEN] {
    [0x01, frames, 0x00, 0x00, 0x00, 0x01, 0x00]
}

/// The normal page waveform, 19 frames.
pub static NORMAL_LUT: TextLut = NORMAL;
const NORMAL: TextLut = TextLut {
    tables: [
        table(&[REST, tail(1)]),
        table(&[TO_WHITE, tail(1)]),
        table(&[REST, tail(1)]),
        table(&[[0x01, 0x46, 0x82, 0x06, 0x04, 0x01, 0x01], tail(1)]),
        table(&[TO_BLACK, tail(1)]),
    ],
};

/// The clean waveform, 38 frames: every pixel goes through its opposite. The
/// vendor's gray and hold rows end two frames early and then rest.
pub static CLEAN_LUT: TextLut = CLEAN;
const CLEAN: TextLut = {
    const GRAY_FROM_BLACK: [u8; GROUP_LEN] = [0x01, 0x06, 0x42, 0x06, 0x82, 0x01, 0x01];
    TextLut {
        tables: [
            table(&[REST, REST, tail(2)]),
            table(&[TO_BLACK, TO_WHITE, tail(2)]),
            table(&[TO_BLACK, GRAY_FROM_BLACK, tail(2)]),
            table(&[TO_BLACK, GRAY_FROM_BLACK, tail(2)]),
            table(&[TO_WHITE, TO_BLACK, tail(2)]),
        ],
    }
};

const _: () = assert!(NORMAL.refresh_frames() == 19 && CLEAN.refresh_frames() == 38);
// A held pixel is not driven at all on a normal page.
const _: () = assert!(NORMAL.drives(TABLE_GRAY) && !NORMAL.drives(TABLE_HOLD));

impl TextLut {
    pub const fn table(&self, index: usize) -> &[u8; TABLE_LEN] {
        &self.tables[index]
    }

    const fn frames(&self, index: usize) -> u32 {
        let mut total = 0;
        let mut g = 0;
        while g < GROUPS {
            let mut p = 1;
            while p <= 4 {
                total += (self.tables[index][g * GROUP_LEN + p] & 0x3F) as u32;
                p += 1;
            }
            g += 1;
        }
        total
    }

    const fn drives(&self, index: usize) -> bool {
        let mut g = 0;
        while g < GROUPS {
            let mut p = 1;
            while p <= 4 {
                if self.tables[index][g * GROUP_LEN + p] >> 6 != 0 {
                    return true;
                }
                p += 1;
            }
            g += 1;
        }
        false
    }

    /// Frames in one refresh, set by the VCOM table. No row may run longer.
    pub const fn refresh_frames(&self) -> u32 {
        let frames = self.frames(0);
        let mut t = 1;
        while t < LUT_REGISTERS.len() {
            assert!(self.frames(t) <= frames, "no row outlasts VCOM");
            t += 1;
        }
        frames
    }
}

/// Which pixels of a page rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextPass {
    /// Pixels that stay black and pixels that stay white rest.
    Normal,
    /// Every pixel is driven. Does not depend on what the glass shows.
    Clean,
}

impl TextPass {
    pub const fn lut(self) -> &'static TextLut {
        match self {
            Self::Normal => &NORMAL_LUT,
            Self::Clean => &CLEAN_LUT,
        }
    }
}

/// Eight pixels of a three-tone page, one bit per pixel in each mask. A pixel
/// in neither mask is white. Black wins where the masks overlap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tones {
    pub black: u8,
    pub gray: u8,
}

impl Tones {
    const fn split(self) -> (u8, u8, u8) {
        let gray = self.gray & !self.black;
        (self.black, gray, !(self.black | gray))
    }
}

/// The `(DTM1, DTM2)` bytes that take eight pixels from `shown` to `next`.
pub const fn text_codes(pass: TextPass, shown: Tones, next: Tones) -> (u8, u8) {
    let (black, gray, white) = next.split();
    let (shown_black, _, shown_white) = shown.split();
    let (hold_black, hold_white) = match pass {
        TextPass::Normal => (black & shown_black, white & shown_white),
        TextPass::Clean => (0, 0),
    };
    (gray | (white & !hold_white), white | hold_black)
}

/// The code for gates outside the visible area: hold.
pub const PADDING_CODES: (u8, u8) = (0x00, 0xFF);

/// What the glass shows before a refresh.
#[derive(Clone, Copy)]
pub enum Glass<'a> {
    Frame(&'a Framebuffer),
    /// This frame's black and white pixels, with its gray ones white.
    BlackOf(&'a Framebuffer),
}

/// Three-tone pixels of one panel row, eight to an item.
fn row_tones(glass: Glass<'_>, row: u16) -> impl Iterator<Item = Tones> + '_ {
    let start = usize::from(row) * ROW_BYTES;
    let (fb, gray) = match glass {
        Glass::Frame(fb) => (fb, fb.gray_plane()),
        Glass::BlackOf(fb) => (fb, None),
    };
    let bytes =
        move |fb: &Framebuffer, at: usize| !fb.bytes().get(start + at).copied().unwrap_or(0xFF);
    (0..ROW_BYTES).map(move |at| Tones {
        black: bytes(fb, at),
        gray: gray.map_or(0, |gray| bytes(gray, at)),
    })
}

/// One gate's codes for `plane`, turning the glass from `shown` to `next`.
pub fn fill_gate(
    shown: Glass<'_>,
    next: &Framebuffer,
    pass: TextPass,
    plane: RamPlane,
    gate: u16,
    out: &mut [u8; ROW_BYTES],
) {
    match gate_row(gate) {
        Some(GateRow::Visible(row)) => fill_row(shown, next, pass, plane, row, out),
        _ => out.fill(pick_plane(plane, PADDING_CODES)),
    }
}

const fn pick_plane(plane: RamPlane, (old, new): (u8, u8)) -> u8 {
    match plane {
        RamPlane::Old => old,
        RamPlane::New => new,
    }
}

/// [`fill_gate`] for a row of the frame.
pub(super) fn fill_row(
    shown: Glass<'_>,
    next: &Framebuffer,
    pass: TextPass,
    plane: RamPlane,
    row: u16,
    out: &mut [u8],
) {
    let next = row_tones(Glass::Frame(next), row);
    for (out, (shown, next)) in out.iter_mut().zip(row_tones(shown, row).zip(next)) {
        *out = pick_plane(plane, text_codes(pass, shown, next));
    }
}

/// One gate of the `DTM1` plane an ordinary Fast refresh needs to turn gray
/// glass into the 1-bit frame `next`. The panel's own waveform drives only
/// pixels that differ between the planes, so a gray pixel is given as the
/// opposite of what it becomes.
pub fn fill_gate_leaving_gray(
    shown: &Framebuffer,
    next: &Framebuffer,
    gate: u16,
    out: &mut [u8; ROW_BYTES],
) {
    match gate_row(gate) {
        Some(GateRow::Visible(row)) => fill_row_leaving_gray(shown, next, row, out),
        _ => out.fill(0xFF),
    }
}

/// [`fill_gate_leaving_gray`] for a row of the frame.
pub(super) fn fill_row_leaving_gray(
    shown: &Framebuffer,
    next: &Framebuffer,
    row: u16,
    out: &mut [u8],
) {
    let next = row_tones(Glass::BlackOf(next), row);
    for (out, (shown, next)) in out
        .iter_mut()
        .zip(row_tones(Glass::Frame(shown), row).zip(next))
    {
        let (black, gray, _) = shown.split();
        *out = !((black & !gray) | (gray & !next.black));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLACK: Tones = Tones {
        black: 0xFF,
        gray: 0,
    };
    const GRAY: Tones = Tones {
        black: 0,
        gray: 0xFF,
    };
    const WHITE: Tones = Tones { black: 0, gray: 0 };
    const CODE_BLACK: (u8, u8) = (0x00, 0x00);
    const CODE_GRAY: (u8, u8) = (0xFF, 0x00);
    const CODE_HOLD: (u8, u8) = (0x00, 0xFF);
    const CODE_WHITE: (u8, u8) = (0xFF, 0xFF);

    #[test]
    fn a_normal_page_rests_only_unchanged_black_and_white() {
        for (shown, next, expected) in [
            (BLACK, BLACK, CODE_HOLD),
            (WHITE, WHITE, CODE_HOLD),
            (GRAY, GRAY, CODE_GRAY),
            (WHITE, BLACK, CODE_BLACK),
            (GRAY, BLACK, CODE_BLACK),
            (BLACK, WHITE, CODE_WHITE),
            (GRAY, WHITE, CODE_WHITE),
            (WHITE, GRAY, CODE_GRAY),
            (BLACK, GRAY, CODE_GRAY),
        ] {
            assert_eq!(
                text_codes(TextPass::Normal, shown, next),
                expected,
                "{shown:?} to {next:?}"
            );
        }
    }

    #[test]
    fn a_clean_page_drives_every_pixel_whatever_was_shown() {
        for shown in [BLACK, GRAY, WHITE] {
            assert_eq!(text_codes(TextPass::Clean, shown, BLACK), CODE_BLACK);
            assert_eq!(text_codes(TextPass::Clean, shown, GRAY), CODE_GRAY);
            assert_eq!(text_codes(TextPass::Clean, shown, WHITE), CODE_WHITE);
        }
    }

    #[test]
    fn codes_are_chosen_per_pixel_and_black_wins_an_overlap() {
        let shown = Tones {
            black: 0b1100_0000,
            gray: 0,
        };
        let next = Tones {
            black: 0b1010_0000,
            gray: 0b1001_0000,
        };
        // Hold, white, black, gray, then four held whites.
        assert_eq!(
            text_codes(TextPass::Normal, shown, next),
            (0b0101_0000, 0b1100_1111)
        );
    }

    // X4 geometry, on frames with a gray layer.
    #[cfg(not(any(feature = "device-x3", feature = "one-bit")))]
    mod frames {
        extern crate std;
        use super::super::super::uc8279_x4::{fill_gate_row_from_framebuffer, TRES_HEIGHT};
        use super::*;
        use crate::fb::FbFrame;
        use std::boxed::Box;

        fn frame() -> Framebuffer {
            let mut fb = Framebuffer::new();
            fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
            fb.set_frame(FbFrame::Portrait);
            fb
        }

        /// Bands of black, gray and white that differ between frames, so
        /// every pair of tones meets somewhere.
        fn page(step: usize) -> Framebuffer {
            let mut fb = frame();
            for y in 0..fb.frame_height() {
                match y / step % 3 {
                    0 => fb.fill_span(0, y, 480, false),
                    1 => fb.blit_gray(3, y as i32, &[0xFF; 50], 400, 1),
                    _ => {}
                }
            }
            fb
        }

        fn gates(fill: impl Fn(u16, &mut [u8; ROW_BYTES])) -> std::vec::Vec<u8> {
            let mut all = std::vec::Vec::new();
            for gate in 0..TRES_HEIGHT {
                let mut row = [0x55; ROW_BYTES];
                fill(gate, &mut row);
                all.extend(row);
            }
            all
        }

        #[test]
        fn a_turn_lands_every_pixel_on_the_new_page() {
            let (shown, next) = (page(7), page(5));
            for pass in [TextPass::Normal, TextPass::Clean] {
                let [low, high] = [RamPlane::Old, RamPlane::New].map(|plane| {
                    gates(|gate, out| {
                        fill_gate(Glass::Frame(&shown), &next, pass, plane, gate, out)
                    })
                });
                let visible = 120 * ROW_BYTES;
                assert!(low[..visible].iter().all(|&b| b == PADDING_CODES.0));
                assert!(high[..visible].iter().all(|&b| b == PADDING_CODES.1));
                for at in 0..480 * ROW_BYTES {
                    let (low, high) = (low[visible + at], high[visible + at]);
                    let gray = |fb: &Framebuffer| !fb.gray_plane().expect("gray").bytes()[at];
                    let hold = high & !low;
                    let black = (!high & !low) | (hold & !shown.bytes()[at]);
                    let gray_now = (low & !high) | (hold & gray(&shown));
                    assert_eq!(black, !next.bytes()[at], "{pass:?} byte {at}");
                    assert_eq!(gray_now, gray(&next), "{pass:?} byte {at}");
                    assert!(pass == TextPass::Normal || hold == 0);
                }
            }
        }

        /// After an ordinary flush showed only the black pixels, the gray pass
        /// drives the gray ones and nothing else.
        #[test]
        fn gray_added_to_a_black_page_moves_only_gray_pixels() {
            let next = page(5);
            let gray = next.gray_plane().expect("gray");
            for gate in 120..TRES_HEIGHT {
                let (mut low, mut high) = ([0; ROW_BYTES], [0; ROW_BYTES]);
                for (plane, out) in [(RamPlane::Old, &mut low), (RamPlane::New, &mut high)] {
                    fill_gate(
                        Glass::BlackOf(&next),
                        &next,
                        TextPass::Normal,
                        plane,
                        gate,
                        out,
                    );
                }
                let start = usize::from(gate - 120) * ROW_BYTES;
                for at in 0..ROW_BYTES {
                    assert_eq!(low[at], !gray.bytes()[start + at]);
                    assert_eq!(high[at], gray.bytes()[start + at]);
                }
            }
        }

        /// The panel's waveform moves a pixel only where the planes differ.
        #[test]
        fn leaving_gray_moves_every_changed_and_every_gray_pixel() {
            let shown = page(7);
            let mut next = frame();
            for y in (0..800).step_by(2) {
                next.fill_span(0, y, 300, false);
            }
            let old = gates(|gate, out| fill_gate_leaving_gray(&shown, &next, gate, out));
            let new = gates(|gate, out| fill_gate_row_from_framebuffer(&next, gate, false, out));
            let visible = 120 * ROW_BYTES;
            assert_eq!(old[..visible], new[..visible]);
            for at in 0..480 * ROW_BYTES {
                let moved = old[visible + at] ^ new[visible + at];
                let gray = !shown.gray_plane().expect("gray").bytes()[at];
                assert_eq!(
                    moved,
                    gray | (shown.bytes()[at] ^ next.bytes()[at]),
                    "byte {at}"
                );
            }
        }
    }
}
