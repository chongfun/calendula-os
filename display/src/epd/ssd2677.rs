//! SSD2677 panel controller: 800x480 glass on newer reTerminal Sticky units.
//!
//! Sans-IO protocol following Seeed's `ssd2677.c` (OSHW-reTerminal-Sticky
//! `7b47ebec`, MIT, Copyright (c) 2026 Seeed Studio) and FreeInk's
//! `Ssd2677Driver` (freeink-sdk `4aee76c9`, MIT, Copyright (c) 2026 FreeInk).
//! Despite its name the part takes UltraChip-style commands, and none of the
//! SSD1677's. It differs from the other controllers here in three ways:
//!
//! - Both frames travel in one `0x10` transfer, two bits a pixel: the frame on
//!   the glass in the high bit and the new frame in the low bit. No earlier
//!   frame is kept in controller RAM, so there is nothing to prestage and the
//!   caller must keep a copy of the frame it last showed.
//! - The waveform comes from OTP and is latched before each frame by a code
//!   that stands for a kind of refresh at a temperature. Changing the kind takes
//!   a reset and a new init first.
//! - `BUSY` is active low, and commands that finish at once may never pull it.
//!
//! [`PanelState`] decides what each refresh sends. No SSD2677 unit has run this
//! code. The tests compare it with the command order of the two references.

use super::{RefreshMode, SpiOp};

pub const CMD_PANEL_SETTING: u8 = 0x00;
pub const CMD_POWER_OFF: u8 = 0x02;
pub const CMD_POWER_ON: u8 = 0x04;
pub const CMD_BOOSTER_SOFT_START: u8 = 0x06;
pub const CMD_DEEP_SLEEP: u8 = 0x07;
pub const CMD_WRITE_FRAME: u8 = 0x10;
pub const CMD_DISPLAY_REFRESH: u8 = 0x12;
pub const CMD_PLL: u8 = 0x30;
pub const CMD_VCOM_DATA_INTERVAL: u8 = 0x50;
pub const CMD_RESOLUTION: u8 = 0x61;
/// Named only "timing" by Seeed.
pub const CMD_TIMING: u8 = 0x62;
pub const CMD_GATE_SOURCE_START: u8 = 0x65;
pub const CMD_LOAD_WAVEFORM: u8 = 0xA5;
pub const CMD_CCSET: u8 = 0xE0;
pub const CMD_FORCE_TEMPERATURE: u8 = 0xE6;

/// Argument to [`CMD_DEEP_SLEEP`] (check code the controller requires).
pub const DEEP_SLEEP_CHECK: u8 = 0xA5;

pub const WIDTH: u16 = 800;
pub const HEIGHT: u16 = 480;
/// Gates the controller scans. Only the first [`HEIGHT`] get data.
pub const SCAN_GATES: u16 = 680;
pub const ROW_BYTES: usize = WIDTH as usize / 8;
/// One frame at one bit a pixel.
pub const FB_BYTES: usize = ROW_BYTES * HEIGHT as usize;
/// One row as sent, at two bits a pixel.
pub const PACKED_ROW_BYTES: usize = ROW_BYTES * 2;
/// Rows in one [`fill_chunk`] buffer.
pub const CHUNK_ROWS: usize = 10;
pub const CHUNK_BYTES: usize = CHUNK_ROWS * PACKED_ROW_BYTES;
/// Chunks in one [`CMD_WRITE_FRAME`] transfer.
pub const FRAME_CHUNKS: usize = HEIGHT as usize / CHUNK_ROWS;

const _: () = assert!(CHUNK_ROWS * FRAME_CHUNKS == HEIGHT as usize);

/// The clock Seeed uses for this panel, whose bus the Sticky's card shares.
pub const SPI_HZ: u32 = 10_000_000;

/// Shortest low time of a reset pulse. The 2 ms pulse the other panels take is
/// too short.
pub const RESET_LOW_MS: u64 = 20;
/// Wait after releasing reset, before the first `BUSY` check. ESPHome's driver
/// notes about 5.5 ms until `BUSY` goes high.
pub const RESET_SETTLE_MS: u64 = 10;
/// Wait after a command before `BUSY` can be trusted to show it.
pub const BUSY_GRACE_MS: u64 = 1;
/// Longest wait for a refresh to pull `BUSY` low, as in FreeInk. After that the
/// refresh counts as not started.
pub const REFRESH_ASSERT_MS: u64 = 100;
/// Longest any operation may hold `BUSY`.
pub const BUSY_TIMEOUT_MS: u64 = 30_000;
/// Wait after the waveform load finishes.
pub const WAVEFORM_SETTLE_MS: u64 = 10;

/// Whether a `BUSY` level means the controller is working.
pub const fn is_busy(busy_is_high: bool) -> bool {
    !busy_is_high
}

/// Controller initialization, starting with the reset pulse.
///
/// `Reset` takes [`RESET_LOW_MS`] and [`RESET_SETTLE_MS`]. `WaitBusy` is the
/// wait described at [`FlushStep::WaitIdle`].
pub static INIT_SEQUENCE: &[SpiOp] = &[
    SpiOp::Reset,
    SpiOp::WaitBusy,
    SpiOp::Command {
        cmd: CMD_PANEL_SETTING,
        data: &[0x2F, 0x0E],
    },
    SpiOp::WaitBusy,
    SpiOp::Command {
        cmd: CMD_BOOSTER_SOFT_START,
        data: &[0x0F, 0x8B, 0x93, 0xC1],
    },
    SpiOp::Command {
        cmd: 0xE7,
        data: &[0xC1],
    },
    SpiOp::Command {
        cmd: CMD_PLL,
        data: &[0x08],
    },
    SpiOp::Command {
        cmd: CMD_VCOM_DATA_INTERVAL,
        data: &[0x77],
    },
    SpiOp::Command {
        cmd: CMD_TIMING,
        data: &[0x76, 0x76, 0x76, 0x5A, 0x9D, 0x8A, 0x76, 0x62],
    },
    SpiOp::Command {
        cmd: CMD_RESOLUTION,
        data: &[
            (WIDTH >> 8) as u8,
            WIDTH as u8,
            (SCAN_GATES >> 8) as u8,
            SCAN_GATES as u8,
        ],
    },
    SpiOp::Command {
        cmd: CMD_CCSET,
        data: &[0x10],
    },
    SpiOp::Command {
        cmd: CMD_GATE_SOURCE_START,
        data: &[0x00, 0x00, 0x00, 0x00],
    },
    SpiOp::Command {
        cmd: 0xE9,
        data: &[0x01],
    },
    SpiOp::WaitBusy,
];

/// An OTP waveform for black and white frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waveform {
    /// Drives every pixel to its level. Seeed sends it old equal to new.
    Full,
    /// Drives the pixels that differ between the two frames.
    Fast,
}

impl Waveform {
    /// The [`CMD_FORCE_TEMPERATURE`] argument that selects this waveform.
    ///
    /// An unknown temperature takes the 21 to 30 C code, as in FreeInk.
    pub const fn code(self, temp_c: Option<i8>) -> &'static [u8; 1] {
        let temp_c = match temp_c {
            Some(temp_c) => temp_c,
            None => 25,
        };
        match (self, temp_c) {
            (Self::Full, i8::MIN..=10) => &[0xE8],
            (Self::Full, 11..=20) => &[0xEB],
            (Self::Full, 21..=30) => &[0xEE],
            (Self::Full, 31..) => &[0xF1],
            (Self::Fast, i8::MIN..=10) => &[0x08],
            (Self::Fast, 11..=20) => &[0x0F],
            (Self::Fast, 21..=30) => &[0x19],
            (Self::Fast, 31..) => &[0x23],
        }
    }
}

/// What a [`CMD_WRITE_FRAME`] transfer carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameSource {
    /// The new frame in both bits.
    Current,
    /// The new frame over the one on the glass.
    CurrentOverPrevious,
    /// White over black for every pixel, whatever the frames hold.
    WhiteOverBlack,
}

impl FrameSource {
    /// Whether every chunk is the same, so that filling one is enough.
    pub const fn is_uniform(self) -> bool {
        matches!(self, Self::WhiteOverBlack)
    }
}

/// Each byte's bits spread to the even positions of a word: 512 bytes that
/// spare the page turn a loop over 768,000 bits.
const SPREAD: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut byte = 0;
    while byte < table.len() {
        let mut bit = 0;
        while bit < 8 {
            table[byte] |= ((byte as u16 >> bit) & 1) << (2 * bit);
            bit += 1;
        }
        byte += 1;
    }
    table
};

/// Two bits a pixel for eight pixels, leftmost first, `old` in the high bits.
const fn pack(old: u8, new: u8) -> [u8; 2] {
    ((SPREAD[old as usize] << 1) | SPREAD[new as usize]).to_be_bytes()
}

/// Fill the `index`th chunk of a frame transfer, bottom row first.
///
/// This puts a framebuffer the same way up as [`ssd1677`](super::ssd1677) does.
/// A chunk past the end or a framebuffer of another geometry comes out white.
pub fn fill_chunk(
    source: FrameSource,
    current: &[u8],
    previous: &[u8],
    index: usize,
    out: &mut [u8; CHUNK_BYTES],
) {
    let old = match source {
        FrameSource::WhiteOverBlack if index < FRAME_CHUNKS => {
            out.as_chunks_mut::<2>().0.fill(pack(0x00, 0xFF));
            return;
        }
        FrameSource::Current | FrameSource::WhiteOverBlack => current,
        FrameSource::CurrentOverPrevious => previous,
    };
    if current.len() != FB_BYTES || old.len() != FB_BYTES || index >= FRAME_CHUNKS {
        out.fill(0xFF);
        return;
    }
    let old_rows = old.as_chunks::<ROW_BYTES>().0.iter().rev();
    let new_rows = current.as_chunks::<ROW_BYTES>().0.iter().rev();
    let out_rows = out.as_chunks_mut::<PACKED_ROW_BYTES>().0;
    let rows = old_rows.zip(new_rows).skip(index * CHUNK_ROWS);
    for (out, (old, new)) in out_rows.iter_mut().zip(rows) {
        for (pair, (&old, &new)) in out.as_chunks_mut().0.iter_mut().zip(old.iter().zip(new)) {
            *pair = pack(old, new);
        }
    }
}

/// One controller-level operation in a refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushStep {
    /// Run [`INIT_SEQUENCE`]. This one is part of the refresh, so do not call
    /// [`PanelState::initialized`] for it.
    Init,
    Command {
        cmd: u8,
        data: &'static [u8],
    },
    /// Send [`CMD_WRITE_FRAME`] and its [`FRAME_CHUNKS`] chunks under one chip
    /// select.
    WriteFrame(FrameSource),
    /// Wait [`BUSY_GRACE_MS`], then for `BUSY` high. A command that finished at
    /// once shows no pulse, and that is not an error.
    WaitIdle,
    /// Wait for `BUSY` low and then high. No pulse means the refresh never ran,
    /// which is an error.
    WaitRefresh,
    DelayMs(u64),
}

const MAX_FLUSH_STEPS: usize = 13;

/// The steps of one refresh, from [`PanelState::begin_flush`].
///
/// Hand it to [`PanelState::finish_flush`] only once every step has succeeded.
/// Without that, the next refresh starts with an init and a full waveform.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct FlushPlan {
    /// The refresh that runs, which can differ from the one requested.
    pub effective_mode: RefreshMode,
    /// The waveform code sent to the controller, for logs. `None` without a
    /// refresh.
    pub waveform_code: Option<u8>,
    steps: [FlushStep; MAX_FLUSH_STEPS],
    len: usize,
    after: PanelState,
}

impl FlushPlan {
    pub fn steps(&self) -> &[FlushStep] {
        self.steps.get(..self.len).unwrap_or(&[])
    }

    const fn new(effective_mode: RefreshMode, after: PanelState) -> Self {
        Self {
            effective_mode,
            waveform_code: None,
            steps: [FlushStep::WaitIdle; MAX_FLUSH_STEPS],
            len: 0,
            after,
        }
    }

    const fn push(&mut self, step: FlushStep) {
        self.steps[self.len] = step;
        self.len += 1;
    }

    const fn cmd(&mut self, cmd: u8, data: &'static [u8]) {
        self.push(FlushStep::Command { cmd, data });
    }

    const fn power_off(&mut self) {
        self.cmd(CMD_POWER_OFF, &[0x00]);
        self.push(FlushStep::WaitIdle);
        self.after.powered = false;
    }
}

const SLEEP_POWERED: &[SpiOp] = &[
    SpiOp::Command {
        cmd: CMD_POWER_OFF,
        data: &[0x00],
    },
    SpiOp::WaitBusy,
    SpiOp::Command {
        cmd: CMD_DEEP_SLEEP,
        data: &[DEEP_SLEEP_CHECK],
    },
];
const SLEEP_UNPOWERED: &[SpiOp] = SLEEP_POWERED.split_at(2).1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Controller {
    NeedsInit,
    /// Initialized, with no waveform loaded since.
    Ready,
    Latched(Waveform),
}

/// What is known about the controller and the glass between refreshes.
///
/// Each `begin` call drops that knowledge and its `finish` call restores it, so
/// an error or a dropped future in between leaves the panel marked unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelState {
    controller: Controller,
    /// The booster may be on.
    powered: bool,
    /// The glass shows the caller's previous frame.
    glass_known: bool,
}

impl Default for PanelState {
    fn default() -> Self {
        Self::new()
    }
}

impl PanelState {
    /// The state at boot, and after the panel's supply rail has been off.
    pub const fn new() -> Self {
        Self {
            controller: Controller::NeedsInit,
            powered: false,
            glass_known: false,
        }
    }

    /// Record that the caller ran [`INIT_SEQUENCE`] on its own.
    ///
    /// The next refresh is a full one: a reset leaves the glass as it was, but a
    /// caller that resets the panel does not know what it shows.
    pub const fn initialized(&mut self) {
        *self = Self {
            controller: Controller::Ready,
            ..Self::new()
        };
    }

    /// Record that the previous frame no longer matches the glass.
    pub const fn forget_glass(&mut self) {
        self.glass_known = false;
    }

    pub const fn is_powered(&self) -> bool {
        self.powered
    }

    /// Whether a fast refresh would run as one.
    pub const fn can_refresh_fast(&self) -> bool {
        self.glass_known && !matches!(self.controller, Controller::NeedsInit)
    }

    /// Plan a refresh, or with `PowerDown` just the booster shutdown.
    ///
    /// `Fast` becomes `Full` when the panel state is unknown. `FastClean` always
    /// does, because neither reference has a shorter cleaning waveform.
    pub const fn begin_flush(
        &mut self,
        requested: RefreshMode,
        temp_c: Option<i8>,
        turn_off: bool,
    ) -> FlushPlan {
        let plan = match requested {
            RefreshMode::PowerDown => {
                let mut plan = FlushPlan::new(RefreshMode::PowerDown, *self);
                if self.powered {
                    plan.power_off();
                }
                plan
            }
            RefreshMode::Fast if self.can_refresh_fast() => self.refresh(
                RefreshMode::Fast,
                Waveform::Fast,
                FrameSource::CurrentOverPrevious,
                temp_c,
                turn_off,
            ),
            RefreshMode::Fast | RefreshMode::FastClean | RefreshMode::Full => self.refresh(
                RefreshMode::Full,
                Waveform::Full,
                FrameSource::Current,
                temp_c,
                turn_off,
            ),
        };
        self.interrupt(!matches!(requested, RefreshMode::PowerDown));
        plan
    }

    /// Plan a clear to white that takes every pixel for black. The next refresh
    /// is then a full one.
    ///
    /// Untested on a Sticky, where the vendor starts with a full refresh.
    pub const fn begin_clear(&mut self, temp_c: Option<i8>, turn_off: bool) -> FlushPlan {
        // The full codes overlap Seeed's gray codes, where white over black is
        // a dark gray. Only the fast waveform is known to drive it to white.
        let mut plan = self.refresh(
            RefreshMode::Fast,
            Waveform::Fast,
            FrameSource::WhiteOverBlack,
            temp_c,
            turn_off,
        );
        plan.after.glass_known = false;
        self.interrupt(true);
        plan
    }

    /// Record that every step of `plan` succeeded. After a refresh, the frame
    /// just sent is the previous frame of the next one.
    pub const fn finish_flush(&mut self, plan: FlushPlan) {
        *self = plan.after;
    }

    /// The commands that put the controller into deep sleep. Only a reset wakes
    /// it. Call [`Self::finish_sleep`] once they are sent.
    pub const fn begin_sleep(&mut self) -> &'static [SpiOp] {
        self.interrupt(false);
        if self.powered {
            SLEEP_POWERED
        } else {
            SLEEP_UNPOWERED
        }
    }

    pub const fn finish_sleep(&mut self) {
        *self = Self::new();
    }

    /// Assume the worst until the operation about to start has succeeded.
    const fn interrupt(&mut self, starts_booster: bool) {
        *self = Self {
            powered: self.powered || starts_booster,
            ..Self::new()
        };
    }

    const fn refresh(
        &self,
        effective_mode: RefreshMode,
        waveform: Waveform,
        source: FrameSource,
        temp_c: Option<i8>,
        turn_off: bool,
    ) -> FlushPlan {
        let after = Self {
            controller: Controller::Latched(waveform),
            powered: true,
            glass_known: true,
        };
        let mut plan = FlushPlan::new(effective_mode, after);
        // A new kind of waveform needs a new init, and a new temperature does
        // not. The reset stops the booster.
        let init = match (self.controller, waveform) {
            (Controller::Ready, _)
            | (Controller::Latched(Waveform::Full), Waveform::Full)
            | (Controller::Latched(Waveform::Fast), Waveform::Fast) => false,
            (Controller::NeedsInit | Controller::Latched(_), _) => true,
        };
        if init {
            plan.push(FlushStep::Init);
        }
        let code = waveform.code(temp_c);
        plan.waveform_code = Some(code[0]);
        plan.cmd(CMD_CCSET, &[0x12]);
        plan.cmd(CMD_FORCE_TEMPERATURE, code);
        plan.cmd(CMD_LOAD_WAVEFORM, &[]);
        plan.push(FlushStep::WaitIdle);
        plan.push(FlushStep::DelayMs(WAVEFORM_SETTLE_MS));
        plan.push(FlushStep::WriteFrame(source));
        if init || !self.powered {
            plan.cmd(CMD_POWER_ON, &[]);
            plan.push(FlushStep::WaitIdle);
        }
        plan.cmd(CMD_DISPLAY_REFRESH, &[0x00]);
        plan.push(FlushStep::WaitRefresh);
        if turn_off {
            plan.power_off();
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;
    use FlushStep::{Command, DelayMs, Init, WaitIdle, WaitRefresh, WriteFrame};

    const fn cmd(cmd: u8, data: &'static [u8]) -> FlushStep {
        Command { cmd, data }
    }

    /// A state that has just finished `mode` with the booster left on.
    fn settled(mode: RefreshMode) -> PanelState {
        let mut state = PanelState::new();
        state.initialized();
        for mode in [RefreshMode::Full, mode] {
            let plan = state.begin_flush(mode, None, false);
            assert_eq!(plan.effective_mode, mode);
            state.finish_flush(plan);
        }
        state
    }

    fn frame(source: FrameSource, current: &[u8], previous: &[u8]) -> Vec<u8> {
        let mut sent = Vec::new();
        for index in 0..FRAME_CHUNKS {
            let mut chunk = [0xA5; CHUNK_BYTES];
            fill_chunk(source, current, previous, index, &mut chunk);
            sent.extend_from_slice(&chunk);
        }
        sent
    }

    #[test]
    fn init_matches_the_vendor_table() {
        let command = |cmd, data| SpiOp::Command { cmd, data };
        assert_eq!(
            INIT_SEQUENCE,
            [
                SpiOp::Reset,
                SpiOp::WaitBusy,
                command(0x00, &[0x2F, 0x0E]),
                SpiOp::WaitBusy,
                command(0x06, &[0x0F, 0x8B, 0x93, 0xC1]),
                command(0xE7, &[0xC1]),
                command(0x30, &[0x08]),
                command(0x50, &[0x77]),
                command(0x62, &[0x76, 0x76, 0x76, 0x5A, 0x9D, 0x8A, 0x76, 0x62]),
                command(0x61, &[0x03, 0x20, 0x02, 0xA8]),
                command(0xE0, &[0x10]),
                command(0x65, &[0x00, 0x00, 0x00, 0x00]),
                command(0xE9, &[0x01]),
                SpiOp::WaitBusy,
            ]
        );
        assert_eq!((RESET_LOW_MS, RESET_SETTLE_MS), (20, 10));
    }

    #[test]
    fn busy_is_active_low() {
        assert!(is_busy(false));
        assert!(!is_busy(true));
    }

    #[test]
    fn waveform_codes_follow_the_vendor_temperature_steps() {
        for (temp_c, full, fast) in [
            (Some(i8::MIN), 0xE8, 0x08),
            (Some(10), 0xE8, 0x08),
            (Some(11), 0xEB, 0x0F),
            (Some(20), 0xEB, 0x0F),
            (Some(21), 0xEE, 0x19),
            (Some(30), 0xEE, 0x19),
            (Some(31), 0xF1, 0x23),
            (Some(i8::MAX), 0xF1, 0x23),
            (None, 0xEE, 0x19),
        ] {
            assert_eq!(Waveform::Full.code(temp_c), &[full], "{temp_c:?}");
            assert_eq!(Waveform::Fast.code(temp_c), &[fast], "{temp_c:?}");
        }
    }

    #[test]
    fn pixels_pack_old_over_new_with_the_bottom_row_first() {
        let current: Vec<u8> = (0..FB_BYTES).map(|i| (i * 7 + i / 256) as u8).collect();
        let previous: Vec<u8> = (0..FB_BYTES).map(|i| (i * 13 + 5) as u8).collect();
        let bit = |fb: &[u8], x: usize, y: usize| (fb[y * ROW_BYTES + x / 8] >> (7 - x % 8)) & 1;
        for (source, old) in [
            (FrameSource::Current, &current),
            (FrameSource::CurrentOverPrevious, &previous),
        ] {
            let sent = frame(source, &current, &previous);
            assert_eq!(sent.len(), 96_000);
            for y in 0..usize::from(HEIGHT) {
                for x in 0..usize::from(WIDTH) {
                    let row = usize::from(HEIGHT) - 1 - y;
                    let byte = sent[row * PACKED_ROW_BYTES + x / 4];
                    let pair = (byte >> (6 - 2 * (x % 4))) & 0b11;
                    let expected = (bit(old, x, y) << 1) | bit(&current, x, y);
                    assert_eq!(pair, expected, "{source:?} at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn a_clear_is_one_repeated_chunk() {
        let black = vec![0x00; FB_BYTES];
        let sent = frame(FrameSource::WhiteOverBlack, &black, &black);
        assert_eq!(sent, vec![0x55; 96_000]);
        assert!(FrameSource::WhiteOverBlack.is_uniform());
        assert!(!FrameSource::Current.is_uniform());
        assert!(!FrameSource::CurrentOverPrevious.is_uniform());
    }

    #[test]
    fn a_frame_of_another_size_or_a_chunk_past_the_end_is_white() {
        let black = vec![0x00; FB_BYTES];
        let short = vec![0x00; FB_BYTES - 1];
        let fast = FrameSource::CurrentOverPrevious;
        for (source, current, previous, index) in [
            (fast, &short, &black, 0),
            (fast, &black, &short, 0),
            (fast, &black, &black, FRAME_CHUNKS),
            (fast, &black, &black, usize::MAX),
            (FrameSource::WhiteOverBlack, &black, &black, FRAME_CHUNKS),
        ] {
            let mut chunk = [0x00; CHUNK_BYTES];
            fill_chunk(source, current, previous, index, &mut chunk);
            assert_eq!(chunk, [0xFF; CHUNK_BYTES]);
        }
    }

    #[test]
    fn the_first_refresh_after_init_is_full() {
        for requested in [RefreshMode::Fast, RefreshMode::FastClean, RefreshMode::Full] {
            let mut state = PanelState::new();
            state.initialized();
            let plan = state.begin_flush(requested, Some(25), true);
            assert_eq!(plan.effective_mode, RefreshMode::Full);
            assert_eq!(plan.waveform_code, Some(0xEE));
            assert_eq!(
                plan.steps(),
                [
                    cmd(0xE0, &[0x12]),
                    cmd(0xE6, &[0xEE]),
                    cmd(0xA5, &[]),
                    WaitIdle,
                    DelayMs(10),
                    WriteFrame(FrameSource::Current),
                    cmd(0x04, &[]),
                    WaitIdle,
                    cmd(0x12, &[0x00]),
                    WaitRefresh,
                    cmd(0x02, &[0x00]),
                    WaitIdle,
                ]
            );
        }
    }

    #[test]
    fn fast_after_full_runs_init_and_keeps_the_previous_frame() {
        let mut state = settled(RefreshMode::Full);
        let plan = state.begin_flush(RefreshMode::Fast, Some(25), false);
        assert_eq!(plan.effective_mode, RefreshMode::Fast);
        // The init's reset stops the booster, so it starts again.
        assert_eq!(
            plan.steps(),
            [
                Init,
                cmd(0xE0, &[0x12]),
                cmd(0xE6, &[0x19]),
                cmd(0xA5, &[]),
                WaitIdle,
                DelayMs(10),
                WriteFrame(FrameSource::CurrentOverPrevious),
                cmd(0x04, &[]),
                WaitIdle,
                cmd(0x12, &[0x00]),
                WaitRefresh,
            ]
        );
        state.finish_flush(plan);
        assert!(state.is_powered());
    }

    #[test]
    fn repeated_fast_refreshes_skip_init_and_power_on() {
        let mut state = settled(RefreshMode::Fast);
        // A new temperature changes the code and still needs no init.
        for (temp_c, code) in [(20, cmd(0xE6, &[0x0F])), (21, cmd(0xE6, &[0x19]))] {
            let plan = state.begin_flush(RefreshMode::Fast, Some(temp_c), false);
            assert_eq!(
                plan.steps(),
                [
                    cmd(0xE0, &[0x12]),
                    code,
                    cmd(0xA5, &[]),
                    WaitIdle,
                    DelayMs(10),
                    WriteFrame(FrameSource::CurrentOverPrevious),
                    cmd(0x12, &[0x00]),
                    WaitRefresh,
                ]
            );
            state.finish_flush(plan);
        }
    }

    #[test]
    fn the_longest_plan_fits() {
        let mut state = settled(RefreshMode::Fast);
        let plan = state.begin_flush(RefreshMode::Full, None, true);
        assert_eq!(plan.steps().first(), Some(&Init));
        assert_eq!(plan.steps().len(), MAX_FLUSH_STEPS);
    }

    #[test]
    fn stopping_the_booster_keeps_the_next_refresh_fast() {
        let mut state = settled(RefreshMode::Fast);
        let plan = state.begin_flush(RefreshMode::PowerDown, None, false);
        assert_eq!(plan.effective_mode, RefreshMode::PowerDown);
        assert_eq!(plan.waveform_code, None);
        assert_eq!(plan.steps(), [cmd(0x02, &[0x00]), WaitIdle]);
        state.finish_flush(plan);
        assert!(!state.is_powered());

        let plan = state.begin_flush(RefreshMode::PowerDown, None, false);
        assert_eq!(plan.steps(), []);
        state.finish_flush(plan);

        let plan = state.begin_flush(RefreshMode::Fast, None, false);
        assert_eq!(plan.effective_mode, RefreshMode::Fast);
        assert!(plan.steps().contains(&cmd(0x04, &[])));
        assert!(!plan.steps().contains(&Init));
    }

    #[test]
    fn an_unfinished_refresh_forces_init_and_full() {
        for mode in [RefreshMode::Fast, RefreshMode::Full, RefreshMode::PowerDown] {
            let mut state = settled(RefreshMode::Fast);
            drop(state.begin_flush(mode, None, true));
            assert!(state.is_powered(), "the booster may still be on");
            assert!(!state.can_refresh_fast());

            let plan = state.begin_flush(RefreshMode::Fast, None, false);
            assert_eq!(plan.effective_mode, RefreshMode::Full);
            assert_eq!(plan.steps().first(), Some(&Init));
            assert!(plan.steps().contains(&cmd(0x04, &[])));
        }
    }

    #[test]
    fn a_first_refresh_that_fails_leaves_the_booster_suspect() {
        let mut state = PanelState::new();
        state.initialized();
        drop(state.begin_flush(RefreshMode::Full, None, false));
        assert!(state.is_powered());

        // It also starts the booster when it stops it again at the end.
        let mut state = PanelState::new();
        state.initialized();
        drop(state.begin_flush(RefreshMode::Full, None, true));
        assert!(state.is_powered());
    }

    #[test]
    fn reset_supply_loss_and_unknown_glass_force_a_full_refresh() {
        let lose: [fn(&mut PanelState); 3] = [
            PanelState::initialized,
            |state| *state = PanelState::new(),
            PanelState::forget_glass,
        ];
        for lose in lose {
            let mut state = settled(RefreshMode::Fast);
            assert!(state.can_refresh_fast());
            lose(&mut state);
            let plan = state.begin_flush(RefreshMode::Fast, None, false);
            assert_eq!(plan.effective_mode, RefreshMode::Full);
            state.finish_flush(plan);
            assert!(state.can_refresh_fast());
        }
    }

    #[test]
    fn a_clear_drives_white_over_black_and_then_needs_a_full_refresh() {
        let mut state = PanelState::new();
        state.initialized();
        let plan = state.begin_clear(None, false);
        assert_eq!(plan.waveform_code, Some(0x19));
        assert!(plan
            .steps()
            .contains(&WriteFrame(FrameSource::WhiteOverBlack)));
        state.finish_flush(plan);
        assert!(state.is_powered());

        let plan = state.begin_flush(RefreshMode::Fast, None, false);
        assert_eq!(plan.effective_mode, RefreshMode::Full);
    }

    #[test]
    fn sleep_stops_the_booster_first_and_forgets_the_panel() {
        let power_off = SpiOp::Command {
            cmd: 0x02,
            data: &[0x00],
        };
        let deep_sleep = SpiOp::Command {
            cmd: 0x07,
            data: &[0xA5],
        };
        let mut state = settled(RefreshMode::Fast);
        let awake = [power_off, SpiOp::WaitBusy, deep_sleep];
        assert_eq!(state.begin_sleep(), awake);
        // A sleep that failed can be tried again, booster included.
        assert_eq!(state.begin_sleep(), awake);
        state.finish_sleep();
        assert_eq!(state, PanelState::new());
        assert_eq!(state.begin_sleep(), [deep_sleep]);
    }
}
