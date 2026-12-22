//! UC8179 panel controller: 800x480 X4-family glass, newer production runs.
//!
//! Sans-IO protocol following FreeInk's `Uc8179Driver`. It shares the UC81xx
//! KW-mode command set, the two RAM planes and the 600-gate scan with
//! [`uc8279_x4`](super::uc8279_x4), and differs where a shared driver would
//! draw the wrong picture:
//!
//! - The visible rows are gates `0..480` in reverse row order, with the white
//!   padding after them. The UC8279 pads first and scans forward.
//! - Booster soft-start and power-saving are programmed, and the PLL is not.
//! - `CDI` takes two bytes, and goes back to an idle value after each refresh.
//! - `PSR` is rewritten before `PON`, not after it.
//! - A fast refresh enters partial mode without setting a partial window.
//!
//! No UC8179 unit has run this code. The tests compare it with the command
//! stream recorded from the reference driver.

use super::uc8279_x4::StepBuilder;
use super::{RefreshMode, SpiOp};

pub use super::uc8279_x4::{
    sleep_plan, FlushPlan, FlushStep, FrameSource, RamPlane, SleepStep, CMD_CCSET, CMD_DEEP_SLEEP,
    CMD_DISPLAY_REFRESH, CMD_DTM1, CMD_DTM2, CMD_GATE_SCAN, CMD_GATE_SOURCE_START,
    CMD_PANEL_SETTING, CMD_PARTIAL_IN, CMD_PARTIAL_OUT, CMD_PFS, CMD_POWER_OFF, CMD_POWER_ON,
    CMD_RESOLUTION, CMD_TSSET, CMD_VCOM_DATA_INTERVAL, DEEP_SLEEP_CHECK, FB_BYTES, ROW_BYTES,
    SPI_HZ, TRES_HEIGHT, VISIBLE_HEIGHT, WIDTH,
};

pub const CMD_BOOSTER_SOFT_START: u8 = 0x06;
pub const CMD_POWER_SAVE: u8 = 0xE3;

/// Panel setting at init. `SHL` (bit 2) flips columns in the controller, so
/// framebuffer bytes go out unmodified and only the row order is reversed.
pub const PSR_INIT: [u8; 2] = [0x3F, 0x0A];
/// Panel setting before each refresh: `PSR_INIT` with `REG` (bit 5) cleared,
/// which selects the built-in OTP waveforms.
pub const PSR_OTP: [u8; 2] = [0x1F, 0x0A];
pub const PFS: [u8; 1] = [0x20];
pub const BOOSTER_SOFT_START: [u8; 4] = [0x25, 0x25, 0x3C, 0x25];
pub const GATE_SCAN: [u8; 1] = [0x02];
pub const POWER_SAVE: [u8; 1] = [0x22];
pub const CCSET: [u8; 1] = [0x02];
pub const TSSET_FULL: [u8; 1] = [0x1E];
pub const TSSET_FAST: [u8; 1] = [0x5A];
/// `CDI` while a refresh runs.
pub const CDI_ACTIVE: [u8; 2] = [0x29, 0x07];
/// `CDI` between refreshes.
pub const CDI_IDLE: [u8; 2] = [0xA9, 0x07];

const _: () = assert!(PSR_OTP[0] == (PSR_INIT[0] & 0xDF));

/// Controller initialization after hardware reset
/// (`Uc8179Driver::initController`).
pub static INIT_SEQUENCE: &[SpiOp] = &[
    SpiOp::Command {
        cmd: CMD_PANEL_SETTING,
        data: &PSR_INIT,
    },
    SpiOp::Command {
        cmd: CMD_RESOLUTION,
        data: &[
            (WIDTH >> 8) as u8,
            WIDTH as u8,
            (TRES_HEIGHT >> 8) as u8,
            TRES_HEIGHT as u8,
        ],
    },
    SpiOp::Command {
        cmd: CMD_GATE_SOURCE_START,
        data: &[0x00, 0x00, 0x00, 0x00],
    },
    SpiOp::Command {
        cmd: CMD_PFS,
        data: &PFS,
    },
    SpiOp::Command {
        cmd: CMD_BOOSTER_SOFT_START,
        data: &BOOSTER_SOFT_START,
    },
    SpiOp::Command {
        cmd: CMD_GATE_SCAN,
        data: &GATE_SCAN,
    },
    SpiOp::Command {
        cmd: CMD_POWER_SAVE,
        data: &POWER_SAVE,
    },
];

/// Framebuffer row shown at `gate`, or `None` for white padding and for gates
/// outside the scan.
pub const fn visible_row(gate: u16) -> Option<u16> {
    if gate < VISIBLE_HEIGHT {
        Some(VISIBLE_HEIGHT - 1 - gate)
    } else {
        None
    }
}

/// Populate one gate row from Calendula's framebuffer.
///
/// Fill `out` with white for padding gates and for a framebuffer of another
/// geometry (such as the X3's). `invert` does not affect that white.
pub fn fill_gate_row_from_framebuffer(
    fb: &crate::fb::Framebuffer,
    gate: u16,
    invert: bool,
    out: &mut [u8; ROW_BYTES],
) {
    let bytes = fb.bytes();
    let row = if bytes.len() == FB_BYTES {
        visible_row(gate).and_then(|row| bytes.as_chunks::<ROW_BYTES>().0.get(usize::from(row)))
    } else {
        None
    };
    let Some(row) = row else {
        out.fill(0xFF);
        return;
    };
    let mask = if invert { 0xFF } else { 0x00 };
    for (dst, &byte) in out.iter_mut().zip(row) {
        *dst = byte ^ mask;
    }
}

/// The four refresh sequences this controller runs.
#[derive(Clone, Copy)]
enum Pass {
    /// Clearing waveform from an all-white baseline.
    Full,
    /// Clearing waveform from the target's complement, so every pixel is
    /// driven and none keeps charge from an earlier page.
    Scrub,
    /// Differential update against the frame in the old plane.
    Fast,
    /// Fast waveform from the target's complement, for dark pages.
    FastDark,
}

const fn build_flush_steps(
    pass: Pass,
    screen_powered: bool,
    turn_off: bool,
) -> ([FlushStep; StepBuilder::CAPACITY], usize) {
    let fast = matches!(pass, Pass::Fast | Pass::FastDark);
    let mut b = StepBuilder::new();
    b.push(FlushStep::WritePlane {
        plane: RamPlane::New,
        source: FrameSource::Current,
    });
    match pass {
        Pass::Full => b.push(FlushStep::WritePlane {
            plane: RamPlane::Old,
            source: FrameSource::White,
        }),
        Pass::Scrub | Pass::FastDark => b.push(FlushStep::WritePlane {
            plane: RamPlane::Old,
            source: FrameSource::InvertedCurrent,
        }),
        Pass::Fast => {}
    }
    b.cmd(CMD_VCOM_DATA_INTERVAL, &CDI_ACTIVE);
    b.cmd(CMD_CCSET, &CCSET);
    b.cmd(CMD_TSSET, if fast { &TSSET_FAST } else { &TSSET_FULL });
    b.cmd(CMD_PANEL_SETTING, &PSR_OTP);
    if fast {
        b.cmd(CMD_PFS, &PFS);
        b.cmd(CMD_GATE_SCAN, &GATE_SCAN);
    }
    if !screen_powered {
        b.cmd(CMD_POWER_ON, &[]);
        b.push(FlushStep::WaitBusy);
    }
    if fast {
        b.cmd(CMD_PARTIAL_IN, &[]);
    }
    b.cmd(CMD_DISPLAY_REFRESH, &[]);
    b.push(FlushStep::WaitBusy);
    if fast {
        b.cmd(CMD_PARTIAL_OUT, &[]);
    }
    b.cmd(CMD_VCOM_DATA_INTERVAL, &CDI_IDLE);
    b.push(FlushStep::WritePlane {
        plane: RamPlane::Old,
        source: FrameSource::Current,
    });
    if turn_off {
        b.cmd(CMD_POWER_OFF, &[]);
        b.push(FlushStep::WaitBusy);
    }
    b.finish()
}

macro_rules! steps {
    ($pass:expr, $powered:expr, $turn_off:expr) => {{
        const RAW: ([FlushStep; StepBuilder::CAPACITY], usize) =
            build_flush_steps($pass, $powered, $turn_off);
        const STEPS: &[FlushStep] = RAW.0.split_at(RAW.1).0;
        STEPS
    }};
}

macro_rules! steps_for {
    ($pass:expr, $powered:expr, $turn_off:expr) => {
        match ($powered, $turn_off) {
            (false, false) => steps!($pass, false, false),
            (false, true) => steps!($pass, false, true),
            (true, false) => steps!($pass, true, false),
            (true, true) => steps!($pass, true, true),
        }
    };
}

/// Select the controller operation stream for one refresh.
///
/// `Fast` becomes `Full` without a valid old plane. `FastClean` does not,
/// because it writes both planes itself.
pub const fn flush_plan(
    requested_mode: RefreshMode,
    screen_powered: bool,
    old_plane_valid: bool,
    dark_background: bool,
    turn_off: bool,
) -> FlushPlan {
    let effective_mode = match requested_mode {
        RefreshMode::Fast if !old_plane_valid => RefreshMode::Full,
        other => other,
    };
    let steps = match effective_mode {
        RefreshMode::Full | RefreshMode::PowerDown => {
            steps_for!(Pass::Full, screen_powered, turn_off)
        }
        RefreshMode::FastClean => steps_for!(Pass::Scrub, screen_powered, turn_off),
        RefreshMode::Fast if dark_background => {
            steps_for!(Pass::FastDark, screen_powered, turn_off)
        }
        RefreshMode::Fast => steps_for!(Pass::Fast, screen_powered, turn_off),
    };
    FlushPlan {
        requested_mode,
        effective_mode,
        steps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One entry of the reference command stream. A plane write records which
    /// image it carries, not its 60,000 bytes.
    #[derive(Debug, PartialEq, Eq)]
    enum Sent {
        Cmd(u8, &'static [u8]),
        Plane(u8, FrameSource),
        Wait,
    }
    use FrameSource::{Current, InvertedCurrent, White};
    use Sent::{Cmd, Plane, Wait};

    fn sent(plan: &FlushPlan) -> Vec<Sent> {
        plan.steps
            .iter()
            .map(|step| match *step {
                FlushStep::WritePlane { plane, source } => Plane(plane.cmd(), source),
                FlushStep::Command { cmd, data } => Cmd(cmd, data),
                FlushStep::WaitBusy => Wait,
            })
            .collect()
    }

    // The expected streams below match
    // `x4pro-uc8179-single.trace.xz`, recorded from the reference driver
    // (crust-reader 81857729f, test/display_trace/goldens).

    #[test]
    fn init_matches_the_recorded_begin_step() {
        let expected: &[(u8, &[u8])] = &[
            (0x00, &[0x3F, 0x0A]),
            (0x61, &[0x03, 0x20, 0x02, 0x58]),
            (0x65, &[0x00, 0x00, 0x00, 0x00]),
            (0x03, &[0x20]),
            (0x06, &[0x25, 0x25, 0x3C, 0x25]),
            (0xE1, &[0x02]),
            (0xE3, &[0x22]),
        ];
        let actual: Vec<_> = INIT_SEQUENCE
            .iter()
            .map(|op| match *op {
                SpiOp::Command { cmd, data } => (cmd, data),
                other => panic!("unexpected init op {other:?}"),
            })
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn full_matches_the_recorded_first_display() {
        let plan = flush_plan(RefreshMode::Full, false, false, false, false);
        assert_eq!(plan.effective_mode, RefreshMode::Full);
        assert_eq!(
            sent(&plan),
            [
                Plane(0x13, Current),
                Plane(0x10, White),
                Cmd(0x50, &[0x29, 0x07]),
                Cmd(0xE0, &[0x02]),
                Cmd(0xE5, &[0x1E]),
                Cmd(0x00, &[0x1F, 0x0A]),
                Cmd(0x04, &[]),
                Wait,
                Cmd(0x12, &[]),
                Wait,
                Cmd(0x50, &[0xA9, 0x07]),
                Plane(0x10, Current),
            ]
        );
    }

    #[test]
    fn fast_clean_matches_the_recorded_half_refresh() {
        // The scrub writes its own baseline, so an invalid old plane does not
        // turn it into a Full.
        for old_plane_valid in [false, true] {
            let plan = flush_plan(RefreshMode::FastClean, true, old_plane_valid, false, false);
            assert_eq!(plan.effective_mode, RefreshMode::FastClean);
            assert_eq!(
                sent(&plan),
                [
                    Plane(0x13, Current),
                    Plane(0x10, InvertedCurrent),
                    Cmd(0x50, &[0x29, 0x07]),
                    Cmd(0xE0, &[0x02]),
                    Cmd(0xE5, &[0x1E]),
                    Cmd(0x00, &[0x1F, 0x0A]),
                    Cmd(0x12, &[]),
                    Wait,
                    Cmd(0x50, &[0xA9, 0x07]),
                    Plane(0x10, Current),
                ]
            );
        }
    }

    #[test]
    fn fast_matches_the_recorded_fast_refresh() {
        let plan = flush_plan(RefreshMode::Fast, true, true, false, false);
        assert_eq!(plan.effective_mode, RefreshMode::Fast);
        assert_eq!(
            sent(&plan),
            [
                Plane(0x13, Current),
                Cmd(0x50, &[0x29, 0x07]),
                Cmd(0xE0, &[0x02]),
                Cmd(0xE5, &[0x5A]),
                Cmd(0x00, &[0x1F, 0x0A]),
                Cmd(0x03, &[0x20]),
                Cmd(0xE1, &[0x02]),
                Cmd(0x91, &[]),
                Cmd(0x12, &[]),
                Wait,
                Cmd(0x92, &[]),
                Cmd(0x50, &[0xA9, 0x07]),
                Plane(0x10, Current),
            ]
        );
    }

    #[test]
    fn dark_fast_adds_only_the_complement_baseline() {
        let light = sent(&flush_plan(RefreshMode::Fast, true, true, false, false));
        let mut dark = sent(&flush_plan(RefreshMode::Fast, true, true, true, false));
        assert_eq!(dark.remove(1), Plane(0x10, InvertedCurrent));
        assert_eq!(dark, light);
    }

    #[test]
    fn fast_without_a_baseline_becomes_full() {
        for dark in [false, true] {
            let plan = flush_plan(RefreshMode::Fast, true, false, dark, false);
            assert_eq!(plan.requested_mode, RefreshMode::Fast);
            assert_eq!(plan.effective_mode, RefreshMode::Full);
            assert_eq!(
                plan.steps,
                flush_plan(RefreshMode::Full, true, false, dark, false).steps
            );
        }
    }

    #[test]
    fn power_steps_appear_only_when_needed_in_every_mode() {
        for mode in [RefreshMode::Full, RefreshMode::FastClean, RefreshMode::Fast] {
            for dark in [false, true] {
                let base = sent(&flush_plan(mode, true, true, dark, false));

                let mut turning_off = sent(&flush_plan(mode, true, true, dark, true));
                assert_eq!(turning_off.split_off(base.len()), [Cmd(0x02, &[]), Wait]);
                assert_eq!(turning_off, base);

                let mut powering_on = sent(&flush_plan(mode, false, true, dark, false));
                let pon = powering_on
                    .iter()
                    .position(|s| *s == Cmd(0x04, &[]))
                    .expect("an unpowered panel is powered on");
                assert_eq!(powering_on[pon + 1], Wait);
                powering_on.drain(pon..pon + 2);
                assert_eq!(powering_on, base);
            }
        }
    }

    #[test]
    fn rows_are_reversed_and_padding_follows_them() {
        assert_eq!(visible_row(0), Some(479));
        assert_eq!(visible_row(479), Some(0));
        assert_eq!(visible_row(480), None);
        assert_eq!(visible_row(599), None);
        assert_eq!(visible_row(u16::MAX), None);
    }

    #[cfg(not(feature = "device-x3"))]
    #[test]
    fn framebuffer_rows_are_streamed_unmodified_in_reverse() {
        let mut fb = crate::fb::Framebuffer::new();
        fb.set_frame(crate::fb::FbFrame::Portrait);
        fb.clear(true);
        // Native (799, 479) maps to byte 0 of the last row, and native (0, 0)
        // maps to byte 99 of the first. `uc8279_x4` pins the same mapping.
        fb.set_pixel(0, 0, false);
        fb.set_pixel(479, 799, false);

        let mut out = [0u8; ROW_BYTES];
        let mut planes = [Vec::new(), Vec::new()];
        for (plane, invert) in planes.iter_mut().zip([false, true]) {
            for gate in 0..TRES_HEIGHT {
                fill_gate_row_from_framebuffer(&fb, gate, invert, &mut out);
                plane.extend_from_slice(&out);
            }
        }
        let [plain, inverted] = planes;

        assert_eq!(plain.len(), 60_000);
        let mut expected: Vec<u8> = fb
            .bytes()
            .as_chunks::<ROW_BYTES>()
            .0
            .iter()
            .rev()
            .flatten()
            .copied()
            .collect();
        expected.resize(60_000, 0xFF);
        assert_eq!(plain, expected);
        assert_eq!(plain[0], 0x7F, "top-left pixel lands on gate 0");
        assert_eq!(plain[479 * ROW_BYTES + 99], 0xFE);

        for (i, (&a, &b)) in plain.iter().zip(&inverted).enumerate() {
            let want = if i < FB_BYTES { !a } else { 0xFF };
            assert_eq!(b, want, "inverted byte {i}");
        }
    }

    #[cfg(feature = "device-x3")]
    #[test]
    fn mismatched_geometry_is_sent_white() {
        let mut fb = crate::fb::Framebuffer::new();
        fb.clear(false);
        let mut out = [0u8; ROW_BYTES];
        fill_gate_row_from_framebuffer(&fb, 0, true, &mut out);
        assert_eq!(out, [0xFF; ROW_BYTES]);
    }
}
