//! One-pass text with one gray level on an SSD1677, which the Sticky uses.
//!
//! The tables are from the X4 Pro's stock firmware, by way of FreeInk
//! (freeink-sdk a8be81a, `X4ProTextAaLuts.h`). They do what the
//! [`uc8279_text`] tables do, for the same two-bit codes, with the second
//! plane as `DTM1` and the first as `DTM2`.
//!
//! The vendor pairs them with a VCOM for its own panel. On the Sticky's that
//! looked paler than the VCOM the panel loads for its own refreshes, so
//! [`load_panel_vcom`] keeps the panel's.

use super::ssd1677;
use super::uc8279_text::{self, Glass, TextPass};
use super::uc8279_x4::RamPlane;
use crate::fb::Framebuffer;
use crate::ROW_BYTES;

/// Bytes [`ssd1677::CMD_WRITE_LUT`] takes: drive levels for black, hold, gray,
/// white and VCOM in ten groups, the frames of each group, and frame rates.
pub const LUT_BYTES: usize = 105;
const GROUPS: usize = 10;
const TIMING_AT: usize = 5 * GROUPS;
const RATE_AT: usize = 2 * TIMING_AT;
const HOLD_ROW: usize = 1;

pub const GATE_VOLTAGE: [u8; 1] = [0x17];
pub const SOURCE_VOLTAGES: [u8; 3] = [0x41, 0xA8, 0x32];
/// High impedance, so the border does not follow the table.
pub const BORDER: [u8; 1] = [0xC0];
/// Clock and analog on, then a refresh. It loads no waveform, which would
/// replace the table.
pub const UPDATE_SEQUENCE: [u8; 1] = [0xCC];

/// Argument to [`ssd1677::CMD_DISPLAY_UPDATE_CTRL2`] that has the controller
/// load the waveform it would use itself, for the temperature it measures. Our
/// table and voltages then replace the panel's, and its VCOM stays.
pub const fn load_panel_vcom(pass: TextPass) -> [u8; 1] {
    match pass {
        TextPass::Normal => [0xB8],
        TextPass::Clean => [0xB0],
    }
}

const fn lut(levels: [[u8; 2]; 4], groups: &[[u8; 5]]) -> [u8; LUT_BYTES] {
    let mut out = [0; LUT_BYTES];
    let mut row = 0;
    while row < levels.len() {
        out[row * GROUPS] = levels[row][0];
        out[row * GROUPS + 1] = levels[row][1];
        row += 1;
    }
    let mut group = 0;
    while group < groups.len() {
        let mut i = 0;
        while i < 5 {
            out[TIMING_AT + group * 5 + i] = groups[group][i];
            i += 1;
        }
        group += 1;
    }
    let rates = [0x22, 0x33, 0x33, 0x33, 0x33];
    let mut i = 0;
    while i < rates.len() {
        out[RATE_AT + i] = rates[i];
        i += 1;
    }
    out
}

/// The normal page waveform, 19 frames.
static NORMAL_LUT: [u8; LUT_BYTES] = NORMAL;
const NORMAL: [u8; LUT_BYTES] = lut(
    [[0x55, 0x00], [0x00, 0x00], [0x60, 0x00], [0xAA, 0x00]],
    &[
        [0x06, 0x02, 0x06, 0x04, 0x00],
        [0x01, 0x00, 0x00, 0x00, 0x00],
    ],
);

/// The clean waveform, 38 frames: every pixel goes through its opposite.
static CLEAN_LUT: [u8; LUT_BYTES] = CLEAN;
const CLEAN: [u8; LUT_BYTES] = lut(
    [[0xAA, 0x55], [0x55, 0x12], [0x55, 0x12], [0x55, 0xAA]],
    &[
        [0x06, 0x02, 0x06, 0x04, 0x00],
        [0x06, 0x04, 0x06, 0x02, 0x00],
        [0x02, 0x00, 0x00, 0x00, 0x00],
    ],
);

pub const fn table(pass: TextPass) -> &'static [u8; LUT_BYTES] {
    match pass {
        TextPass::Normal => &NORMAL_LUT,
        TextPass::Clean => &CLEAN_LUT,
    }
}

const fn frames(lut: &[u8; LUT_BYTES]) -> u32 {
    let mut total = 0;
    let mut group = 0;
    while group < GROUPS {
        let at = TIMING_AT + group * 5;
        let once = lut[at] as u32 + lut[at + 1] as u32 + lut[at + 2] as u32 + lut[at + 3] as u32;
        total += once * (lut[at + 4] as u32 + 1);
        group += 1;
    }
    total
}

const fn drives(lut: &[u8; LUT_BYTES], row: usize) -> bool {
    let mut group = 0;
    while group < GROUPS {
        if lut[row * GROUPS + group] != 0 {
            return true;
        }
        group += 1;
    }
    false
}

const _: () = assert!(frames(&NORMAL) == 19 && frames(&CLEAN) == 38);
// A held pixel is not driven at all on a normal page.
const _: () = assert!(!drives(&NORMAL, HOLD_ROW));

/// The command that writes a plane.
pub const fn ram_command(plane: RamPlane) -> u8 {
    match plane {
        RamPlane::Old => ssd1677::CMD_WRITE_RAM_RED,
        RamPlane::New => ssd1677::CMD_WRITE_RAM_BW,
    }
}

/// Codes for the rows from `first_row` that fill `out`, turning the glass from
/// `shown` to `next`.
pub fn fill_rows(
    shown: Glass<'_>,
    next: &Framebuffer,
    pass: TextPass,
    plane: RamPlane,
    first_row: u16,
    out: &mut [u8],
) {
    for (row, out) in (first_row..).zip(out.as_chunks_mut::<ROW_BYTES>().0) {
        uc8279_text::fill_row(shown, next, pass, plane, row, out);
    }
}

/// Rows of the second plane that an ordinary fast refresh needs to turn gray
/// glass into the 1-bit frame `next`. See [`uc8279_text::fill_gate_leaving_gray`].
pub fn fill_rows_leaving_gray(
    shown: &Framebuffer,
    next: &Framebuffer,
    first_row: u16,
    out: &mut [u8],
) {
    for (row, out) in (first_row..).zip(out.as_chunks_mut::<ROW_BYTES>().0) {
        uc8279_text::fill_row_leaving_gray(shown, next, row, out);
    }
}

#[cfg(all(test, not(any(feature = "device-x3", feature = "one-bit"))))]
mod tests {
    use super::*;
    use std::boxed::Box;

    /// Black, gray and white columns, each a byte wide and repeating from
    /// `offset`.
    fn page(offset: usize) -> Framebuffer {
        let mut fb = Framebuffer::new();
        fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
        fb.clear(true);
        for at in 0..ROW_BYTES {
            let x = (at * 8) as i32;
            match (at + offset) % 3 {
                0 => fb.blit_bitmap(x, 3, &[0xFF], 8, 1, false),
                1 => fb.blit_gray(x, 3, &[0xFF], 8, 1),
                _ => {}
            }
        }
        fb
    }

    fn tone(fb: &Framebuffer, at: usize) -> u8 {
        let ink = |fb: &Framebuffer| fb.bytes()[3 * ROW_BYTES + at] == 0;
        match (ink(fb), fb.gray_plane().is_some_and(ink)) {
            (true, _) => 0,
            (false, true) => 2,
            (false, false) => 3,
        }
    }

    #[test]
    fn each_pixel_picks_the_drive_row_of_its_tone_or_holds() {
        let shown = page(0);
        for offset in 0..3 {
            let next = page(offset);
            for pass in [TextPass::Normal, TextPass::Clean] {
                let mut red = [0; 2 * ROW_BYTES];
                let mut bw = [0; 2 * ROW_BYTES];
                let glass = Glass::Frame(&shown);
                fill_rows(glass, &next, pass, RamPlane::Old, 2, &mut red);
                fill_rows(glass, &next, pass, RamPlane::New, 2, &mut bw);
                for at in 0..ROW_BYTES {
                    let row = (red[ROW_BYTES + at] & 1) << 1 | (bw[ROW_BYTES + at] & 1);
                    let (from, to) = (tone(&shown, at), tone(&next, at));
                    let rests = pass == TextPass::Normal && from == to && to != 2;
                    assert_eq!(row, if rests { 1 } else { to }, "{pass:?} {from} to {to}");
                }
            }
        }
    }

    #[test]
    fn a_fast_refresh_drives_every_pixel_that_was_gray() {
        let shown = page(1);
        let mut next = Framebuffer::new();
        next.clear(true);
        next.blit_bitmap(0, 3, &[0xFF; ROW_BYTES / 2], 400, 1, false);
        let mut old = [0; ROW_BYTES];
        fill_rows_leaving_gray(&shown, &next, 3, &mut old);
        for (at, old) in old.into_iter().enumerate() {
            let new = next.bytes()[3 * ROW_BYTES + at];
            let expected = match tone(&shown, at) {
                0 => 0x00,
                2 => !new,
                _ => 0xFF,
            };
            assert_eq!(old, expected, "{at}");
        }
    }

    #[test]
    fn the_planes_and_sequences_are_the_controllers() {
        assert_eq!(ram_command(RamPlane::Old), 0x26);
        assert_eq!(ram_command(RamPlane::New), 0x24);
        // Neither loads a waveform and refreshes with it in one go.
        for pass in [TextPass::Normal, TextPass::Clean] {
            assert_eq!(load_panel_vcom(pass)[0] & 0x04, 0);
        }
        assert_eq!(UPDATE_SEQUENCE[0] & 0x10, 0);
    }
}
