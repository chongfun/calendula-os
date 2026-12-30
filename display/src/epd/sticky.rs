//! What the reTerminal Sticky needs beyond its controller protocols: which of
//! its two panel controllers a unit carries, and the SSD1677 settings that
//! differ from the X4's.
//!
//! Units ship with an SSD1677 or an SSD2677 behind the same glass. Seeed's
//! firmware reads one byte with command `0x70`, takes `0x07` for an SSD2677 and
//! anything else, a failed read included, for an SSD1677. That identifies only
//! the SSD2677. [`identify`] wants evidence for either one:
//!
//! - An SSD2677 answers `0x70` with `0x07` first, and its `BUSY` idles high.
//! - An SSD1677 holds `BUSY` low when idle, and answers its status read `0x2F`
//!   with chip ID `01`.
//!
//! The `0x70` byte is from Seeed (OSHW-reTerminal-Sticky `7b47ebec`). The `BUSY`
//! levels are from Seeed, FreeInk (freeink-sdk `4aee76c9`) and ESPHome
//! (`7e69d758`), which tells the two apart by `BUSY` alone. The status byte is
//! from the SSD1677 datasheet, revision 1.0, and no Sticky project reads it.
//!
//! `BUSY` alone is not enough here, because a panel without power also pulls the
//! line low. This is separate from [`probe`](super::probe), which looks for the
//! X4 family's UltraChip parts.

use super::uc8279_text::TextPass;
use super::{ssd1677, ssd2677, RefreshMode, SpiOp};

pub mod timing;

pub const CMD_READ_ID: u8 = 0x70;
pub const ID_BYTES: usize = 3;
/// First ID byte of an SSD2677. FreeInk's tests use `07 01 01` for all three.
pub const SSD2677_ID: u8 = 0x07;

/// SSD1677 "Status Bit Read". Send it only if [`needs_status`] says so: it is
/// not known what an SSD2677 does with it.
pub const CMD_READ_STATUS: u8 = 0x2F;
/// The status bits that are fixed or show an idle controller. Bits 4 and 5 are
/// not valid after a reset.
const STATUS_MASK: u8 = 0b1100_1111;
const STATUS_IDLE: u8 = 0b0000_0001;

/// Low time of the reset pulse before each pass.
pub const PROBE_RESET_LOW_MS: u64 = 20;
/// Wait after releasing reset, before [`CMD_READ_ID`].
pub const PROBE_RESET_SETTLE_MS: u64 = 10;
/// Wait after the ID read, before sampling `BUSY`.
pub const PROBE_BUSY_SETTLE_MS: u64 = 30;

/// Fastest clock for the probe's reads, from the SSD1677 datasheet.
pub const PROBE_READ_MAX_HZ: u32 = 2_500_000;

/// The clock Seeed uses to write to either controller.
pub const SPI_HZ: u32 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StickyController {
    Ssd1677,
    Ssd2677,
}

impl StickyController {
    /// Short, stable token for logs and the on-card probe report.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ssd1677 => "ssd1677",
            Self::Ssd2677 => "ssd2677",
        }
    }

    /// Low time of a reset pulse, and the wait after it, both in ms.
    ///
    /// Seeed resets an SSD1677 for 10 ms. The probe's longer pulse is the one
    /// that has run on a Sticky.
    pub const fn reset_pulse_ms(self) -> (u64, u64) {
        match self {
            Self::Ssd1677 => (PROBE_RESET_LOW_MS, PROBE_RESET_SETTLE_MS),
            Self::Ssd2677 => (ssd2677::RESET_LOW_MS, ssd2677::RESET_SETTLE_MS),
        }
    }

    /// The level `BUSY` rests at.
    pub const fn busy_idles_high(self) -> bool {
        match self {
            Self::Ssd1677 => false,
            Self::Ssd2677 => true,
        }
    }

    /// Wait after a short command before `BUSY` can be trusted to show it.
    ///
    /// Every init on the bench SSD1677 has seen `BUSY` rise within 2 ms.
    pub const fn busy_grace_ms(self) -> u64 {
        match self {
            Self::Ssd1677 => 2,
            Self::Ssd2677 => ssd2677::BUSY_GRACE_MS,
        }
    }
}

/// What one probe pass read, after its own reset pulse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeReading {
    /// The reply to [`CMD_READ_ID`], read with the data line pulled up.
    pub id: [u8; ID_BYTES],
    /// `BUSY` at rest, read with the line pulled up.
    pub busy_high: bool,
    /// The reply to [`CMD_READ_STATUS`], if [`needs_status`] asked for it.
    pub status: Option<u8>,
}

/// Why a probe named no controller. The panel must then stay untouched: each
/// driver sends commands that mean something else to the other controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeRefusal {
    /// A pass did not complete.
    Timeout,
    /// The two passes read different things.
    Unstable,
    /// The ID, `BUSY` and the status byte name different controllers.
    Conflict,
    /// The ID was all zeros, as from a line held low.
    AllZeros,
    /// The ID was all ones, as from a line nobody drives.
    AllOnes,
    /// The ID was something else that no source lists.
    UnknownId,
}

impl ProbeRefusal {
    /// Short, stable token for logs and the on-card probe report.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Unstable => "unstable",
            Self::Conflict => "conflict",
            Self::AllZeros => "all-zeros",
            Self::AllOnes => "all-ones",
            Self::UnknownId => "unknown-id",
        }
    }
}

/// Whether a pass should also send [`CMD_READ_STATUS`].
pub const fn needs_status(id: [u8; ID_BYTES]) -> bool {
    id[0] != SSD2677_ID
}

fn classify(reading: ProbeReading) -> Result<StickyController, ProbeRefusal> {
    let ssd2677 = !needs_status(reading.id);
    let ssd1677 = reading
        .status
        .is_some_and(|status| status & STATUS_MASK == STATUS_IDLE);
    match (ssd2677, ssd1677, reading.busy_high) {
        (true, false, true) => Ok(StickyController::Ssd2677),
        (false, true, false) => Ok(StickyController::Ssd1677),
        (true, _, _) | (_, true, _) => Err(ProbeRefusal::Conflict),
        (false, false, _) => Err(match reading.id {
            [0x00, 0x00, 0x00] => ProbeRefusal::AllZeros,
            [0xFF, 0xFF, 0xFF] => ProbeRefusal::AllOnes,
            _ => ProbeRefusal::UnknownId,
        }),
    }
}

/// Name the controller from two probe passes, `None` being one that timed out.
///
/// Both passes must name the same controller from the same ID, because noise on
/// a floating line can look like an answer once.
pub fn identify(passes: [Option<ProbeReading>; 2]) -> Result<StickyController, ProbeRefusal> {
    let [Some(first), Some(second)] = passes else {
        return Err(ProbeRefusal::Timeout);
    };
    let verdict = classify(first);
    if first.id != second.id || verdict != classify(second) {
        return Err(ProbeRefusal::Unstable);
    }
    verdict
}

/// What the boot probe found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    /// The passes that decided it.
    pub passes: [ProbeReading; 2],
    pub controller: Result<StickyController, ProbeRefusal>,
    /// Why the first two passes named no controller, if a second try ran.
    pub first_refusal: Option<ProbeRefusal>,
}

/// Identify the controller from two calls of `pass`, or from two more if those
/// name none. One disturbed read would otherwise leave the screen blank until
/// the next boot.
pub fn probe(mut pass: impl FnMut() -> ProbeReading) -> Probe {
    let mut attempt = |first_refusal| {
        let passes = [pass(), pass()];
        Probe {
            passes,
            controller: identify(passes.map(Some)),
            first_refusal,
        }
    };
    let first = attempt(None);
    match first.controller {
        Ok(_) => first,
        Err(refusal) => attempt(Some(refusal)),
    }
}

/// Whether the running image may mark its slot valid.
///
/// Without a controller nobody can see what the image does. A slot left
/// unmarked lets the bootloader go back to the other one.
pub const fn may_mark_slot_valid(controller: Result<StickyController, ProbeRefusal>) -> bool {
    controller.is_ok()
}

/// The refresh a Sticky's SSD1677 runs for a requested one.
///
/// `Fast` needs the previous frame in the controller's second plane.
/// `FastClean` is `Full`, because the X4's version is unproven on this panel.
pub const fn ssd1677_refresh_mode(requested: RefreshMode, old_plane_valid: bool) -> RefreshMode {
    match requested {
        RefreshMode::Fast if !old_plane_valid => RefreshMode::Full,
        RefreshMode::FastClean => RefreshMode::Full,
        other => other,
    }
}

/// The SSD1677 update sequence for a mode from [`ssd1677_refresh_mode`].
///
/// The X4's powered fast sequence, `0x1C`, does not select a fast waveform on
/// this panel. FreeInk measured a full one instead, at about 1.7 s.
pub const fn ssd1677_update_control_2(mode: RefreshMode, turn_off: bool) -> u8 {
    let sequence = match mode {
        RefreshMode::Full | RefreshMode::FastClean => 0xF4,
        RefreshMode::Fast => 0xFC,
        RefreshMode::PowerDown => return 0x03,
    };
    if turn_off {
        sequence | 0x03
    } else {
        sequence
    }
}

/// The SSD1677 border setting to send before each refresh. The init value left
/// in place for a fast refresh draws a black ring, by FreeInk's account.
pub const fn ssd1677_border(mode: RefreshMode) -> u8 {
    match mode {
        RefreshMode::Fast => 0x80,
        RefreshMode::Full | RefreshMode::FastClean | RefreshMode::PowerDown => 0x01,
    }
}

/// Argument to [`ssd1677::CMD_DEEP_SLEEP`]: mode 2, which Seeed and FreeInk
/// both use here. It drops the controller's RAM, and only a reset wakes it.
pub const SSD1677_DEEP_SLEEP: u8 = 0x03;
/// Seeed's wait after sending [`SSD1677_DEEP_SLEEP`].
pub const SSD1677_SLEEP_SETTLE_MS: u64 = 100;

/// Whole degrees C from an SSD1677's temperature register.
///
/// A line nobody drives reads all ones, which would pass for -1 C.
pub const fn ssd1677_temperature_c(raw: [u8; 2]) -> Option<i8> {
    match (raw, raw[0] as i8) {
        ([0xFF, 0xFF], _) => None,
        (_, whole @ -30..=70) => Some(whole),
        _ => None,
    }
}

/// Hundredths of a degree C as whole degrees, rounded to nearest.
pub fn whole_degrees_c(centi_c: i16) -> i8 {
    let whole = (i32::from(centi_c) + 50).div_euclid(100);
    whole.clamp(i8::MIN.into(), i8::MAX.into()) as i8
}

/// Failed SHT40 polls in a row that the last good reading outlives. The polls are
/// about a minute apart.
pub const TEMPERATURE_HELD_POLLS: u8 = 3;

/// The last good SHT40 reading, kept through a few failed polls.
///
/// Without one, an SSD2677 gets the waveform for a warm room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldTemperature {
    pub centi_c: Option<i16>,
    pub failed_polls: u8,
}

impl HeldTemperature {
    /// What to hold after a poll that read `reading`, or `None` if it failed.
    pub const fn after_poll(self, reading: Option<i16>) -> Self {
        match reading {
            Some(_) => Self {
                centi_c: reading,
                failed_polls: 0,
            },
            None if self.failed_polls < TEMPERATURE_HELD_POLLS => Self {
                centi_c: self.centi_c,
                failed_polls: self.failed_polls + 1,
            },
            None => Self {
                centi_c: None,
                failed_polls: self.failed_polls,
            },
        }
    }
}

/// What a refresh writes to the SSD1677's second plane, which a fast refresh
/// compares the new frame with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedPlane {
    /// It already holds the frame on the glass.
    Keep,
    /// The frame on the glass, for a fast refresh.
    Previous,
    /// The frame on the glass, for a fast refresh that has to drive its gray
    /// pixels too.
    LeavingGray,
    /// The new frame, for a full refresh.
    Current,
}

/// Which frame a [`RefreshStep::WriteRam`] sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamFrame {
    /// The new frame.
    Current,
    /// The frame on the glass.
    Previous,
    /// What [`fill_rows_leaving_gray`](super::ssd1677_text::fill_rows_leaving_gray)
    /// makes of both.
    LeavingGray,
}

/// One controller-level operation in an SSD1677 refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshStep<'a> {
    /// Run [`ssd1677::INIT_SEQUENCE`]. This one is part of the refresh, so do
    /// not call [`Ssd1677State::initialized`] for it.
    Init,
    /// Address the whole panel, and send a frame to the plane that `cmd` writes.
    WriteRam {
        cmd: u8,
        frame: RamFrame,
    },
    Command {
        cmd: u8,
        data: &'a [u8],
    },
    /// Wait for `BUSY` high and then low. No pulse means the refresh did not run,
    /// which is an error.
    WaitRefresh,
}

/// One SSD1677 refresh, from [`Ssd1677State::begin_refresh`].
///
/// Hand it to [`Ssd1677State::finish_refresh`] only once `BUSY` has released.
/// Without that, the next refresh starts with an init and a full waveform.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub struct Ssd1677Refresh {
    /// The refresh that runs, which can differ from the one requested.
    pub effective_mode: RefreshMode,
    /// Run [`ssd1677::INIT_SEQUENCE`] first. This one is part of the refresh,
    /// so do not call [`Ssd1677State::initialized`] for it.
    pub needs_init: bool,
    pub red: RedPlane,
    pub border: [u8; 1],
    pub update_control_1: [u8; 2],
    pub update_control_2: [u8; 1],
    after: Ssd1677State,
}

impl Ssd1677Refresh {
    /// What to send, in order.
    pub fn steps(&self) -> impl Iterator<Item = RefreshStep<'_>> {
        let red = match self.red {
            RedPlane::Keep => None,
            RedPlane::Previous => Some(RamFrame::Previous),
            RedPlane::LeavingGray => Some(RamFrame::LeavingGray),
            RedPlane::Current => Some(RamFrame::Current),
        };
        let command = |cmd, data| Some(RefreshStep::Command { cmd, data });
        [
            self.needs_init.then_some(RefreshStep::Init),
            Some(RefreshStep::WriteRam {
                cmd: ssd1677::CMD_WRITE_RAM_BW,
                frame: RamFrame::Current,
            }),
            red.map(|frame| RefreshStep::WriteRam {
                cmd: ssd1677::CMD_WRITE_RAM_RED,
                frame,
            }),
            command(ssd1677::CMD_BORDER_WAVEFORM, &self.border),
            command(ssd1677::CMD_DISPLAY_UPDATE_CTRL1, &self.update_control_1),
            command(ssd1677::CMD_DISPLAY_UPDATE_CTRL2, &self.update_control_2),
            command(ssd1677::CMD_MASTER_ACTIVATION, &[]),
            Some(RefreshStep::WaitRefresh),
        ]
        .into_iter()
        .flatten()
    }
}

const DEEP_SLEEP: SpiOp = SpiOp::Command {
    cmd: ssd1677::CMD_DEEP_SLEEP,
    data: &[SSD1677_DEEP_SLEEP],
};
/// Stop a booster that is known to run, and then sleep. FreeInk also puts the
/// border setting back before it stops the booster.
const SLEEP_BOOSTER_ON: &[SpiOp] = &[
    SpiOp::Command {
        cmd: ssd1677::CMD_BORDER_WAVEFORM,
        data: &[ssd1677_border(RefreshMode::PowerDown)],
    },
    SpiOp::Command {
        cmd: ssd1677::CMD_DISPLAY_UPDATE_CTRL2,
        data: &[ssd1677_update_control_2(RefreshMode::PowerDown, true)],
    },
    SpiOp::Command {
        cmd: ssd1677::CMD_MASTER_ACTIVATION,
        data: &[],
    },
    SpiOp::WaitBusy,
    DEEP_SLEEP,
];
const POWER_DOWN: &[SpiOp] = SLEEP_BOOSTER_ON.split_at(4).0;
/// Sleep from a state nobody knows. The reset stops the booster if it runs.
/// The update sequence that stops it is not safe here. Seeed's firmware skips
/// that sequence once the booster is off, because `BUSY` then did not drop on
/// their SSD1677 board.
const SLEEP_BOOSTER_UNKNOWN: &[SpiOp] = &[SpiOp::Reset, DEEP_SLEEP];
const SLEEP_BOOSTER_OFF: &[SpiOp] = &[DEEP_SLEEP];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Booster {
    #[default]
    Off,
    On,
    /// Something that starts or stops it did not finish.
    Unknown,
}

/// What is known about a Sticky's SSD1677 and its glass between refreshes.
///
/// Each `begin` call drops that knowledge and its `finish` call restores it, so
/// an error or a dropped future in between leaves the panel marked unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ssd1677State {
    ready: bool,
    /// The booster and the clock, which run together.
    booster: Booster,
    /// The glass shows the caller's previous frame.
    glass_known: bool,
    /// The second plane holds that frame too.
    red_staged: bool,
    /// That frame has gray in it.
    gray: bool,
}

impl Ssd1677State {
    /// The state at boot, and after the panel's supply rail has been off.
    pub const fn new() -> Self {
        Self {
            ready: false,
            booster: Booster::Off,
            glass_known: false,
            red_staged: false,
            gray: false,
        }
    }

    /// Record that the caller ran [`ssd1677::INIT_SEQUENCE`] on its own. The
    /// next refresh is a full one.
    pub const fn initialized(&mut self) {
        *self = Self {
            ready: true,
            ..Self::new()
        };
    }

    /// Whether the booster may be on.
    pub const fn is_powered(&self) -> bool {
        !matches!(self.booster, Booster::Off)
    }

    /// Plan a refresh. For `PowerDown`, use [`Self::begin_power_down`].
    pub const fn begin_refresh(
        &mut self,
        requested: RefreshMode,
        turn_off: bool,
    ) -> Ssd1677Refresh {
        let mode = ssd1677_refresh_mode(requested, self.ready && self.glass_known);
        let fast = matches!(mode, RefreshMode::Fast);
        let plan = Ssd1677Refresh {
            effective_mode: mode,
            needs_init: !self.ready,
            red: match (fast, self.gray, self.red_staged) {
                (true, true, _) => RedPlane::LeavingGray,
                (true, false, true) => RedPlane::Keep,
                (true, false, false) => RedPlane::Previous,
                (false, _, _) => RedPlane::Current,
            },
            border: [ssd1677_border(mode)],
            update_control_1: ssd1677::update_control_1(mode),
            update_control_2: [ssd1677_update_control_2(mode, turn_off)],
            after: Self {
                ready: true,
                booster: if turn_off { Booster::Off } else { Booster::On },
                glass_known: true,
                red_staged: !fast,
                gray: false,
            },
        };
        self.interrupt();
        plan
    }

    /// Record that the refresh settled. The next refresh treats the frame just
    /// sent as the previous one.
    pub const fn finish_refresh(&mut self, plan: Ssd1677Refresh) {
        *self = plan.after;
    }

    /// The waveform that turns the glass to a frame with gray, or `None` if an
    /// ordinary full refresh has to show the rest of that frame first.
    pub const fn gray_pass(&self, requested: RefreshMode) -> Option<TextPass> {
        match requested {
            RefreshMode::Fast if self.glass_known => Some(TextPass::Normal),
            RefreshMode::FastClean if self.glass_known => Some(TextPass::Clean),
            _ => None,
        }
    }

    /// Start a refresh to a frame with gray. Call [`Self::finish_gray`] once
    /// `BUSY` has released.
    pub const fn begin_gray(&mut self) {
        self.interrupt();
    }

    /// Record that the gray refresh settled. Its drive codes fill both planes,
    /// so nothing is staged.
    pub const fn finish_gray(&mut self) {
        *self = Self {
            ready: true,
            booster: Booster::On,
            glass_known: true,
            red_staged: false,
            gray: true,
        };
    }

    /// Whether the frame on the glass should now be written to the second
    /// plane, so the next fast refresh need not. Call [`Self::red_staged`] after.
    /// False for a gray frame, because the next refresh writes that plane itself.
    pub const fn wants_red(&self) -> bool {
        self.ready && self.glass_known && !self.red_staged && !self.gray
    }

    pub const fn red_staged(&mut self) {
        self.red_staged = self.glass_known;
    }

    /// The commands that stop the booster and clock, or none if they are off.
    /// Call [`Self::finish_power_down`] once they are sent.
    pub const fn begin_power_down(&mut self) -> &'static [SpiOp] {
        let ops: &[SpiOp] = match self.booster {
            Booster::Off => return &[],
            Booster::On => POWER_DOWN,
            // An init starts with a reset, which stops the booster too.
            Booster::Unknown => ssd1677::INIT_SEQUENCE,
        };
        self.interrupt();
        ops
    }

    /// Record that the booster is off. The next refresh is a full one, unless
    /// there was nothing to send.
    pub const fn finish_power_down(&mut self) {
        if self.is_powered() {
            self.initialized();
        }
    }

    /// The commands that put the controller into deep sleep. Call
    /// [`Self::finish_sleep`] once they are sent. If one fails, call this again,
    /// and the new list starts with a reset.
    pub const fn begin_sleep(&mut self) -> &'static [SpiOp] {
        let ops = match self.booster {
            Booster::Off => SLEEP_BOOSTER_OFF,
            Booster::On => SLEEP_BOOSTER_ON,
            Booster::Unknown => SLEEP_BOOSTER_UNKNOWN,
        };
        self.interrupt();
        ops
    }

    pub const fn finish_sleep(&mut self) {
        *self = Self::new();
    }

    /// Assume nothing until the operation about to start has succeeded.
    const fn interrupt(&mut self) {
        *self = Self {
            booster: Booster::Unknown,
            ..Self::new()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const SSD2677: ProbeReading = ProbeReading {
        id: [0x07, 0x01, 0x01],
        busy_high: true,
        status: None,
    };
    /// The ID is a guess: no source gives an SSD1677's reply to `0x70`.
    const SSD1677: ProbeReading = ProbeReading {
        id: [0xFF; ID_BYTES],
        busy_high: false,
        status: Some(0x01),
    };

    fn twice(reading: ProbeReading) -> Result<StickyController, ProbeRefusal> {
        identify([Some(reading), Some(reading)])
    }

    #[test]
    fn each_controller_is_named_from_its_own_evidence() {
        assert_eq!(twice(SSD2677), Ok(StickyController::Ssd2677));
        assert_eq!(twice(SSD1677), Ok(StickyController::Ssd1677));
    }

    #[test]
    fn a_later_ssd2677_revision_is_still_one() {
        // Seeed reads the first byte only.
        let id = [0x07, 0x02, 0x00];
        assert_eq!(
            twice(ProbeReading { id, ..SSD2677 }),
            Ok(StickyController::Ssd2677)
        );
    }

    #[test]
    fn the_status_byte_is_read_unless_the_id_settles_it() {
        assert!(!needs_status([0x07, 0x01, 0x01]));
        assert!(needs_status([0x00; ID_BYTES]));
        assert!(needs_status([0xFF; ID_BYTES]));
        assert!(needs_status([0x01, 0x07, 0x07]));
    }

    #[test]
    fn a_failed_read_names_no_controller() {
        for (id, refusal) in [
            ([0x00; ID_BYTES], ProbeRefusal::AllZeros),
            ([0xFF; ID_BYTES], ProbeRefusal::AllOnes),
            ([0x00, 0x00, 0x01], ProbeRefusal::UnknownId),
        ] {
            for busy_high in [false, true] {
                // An idle SSD1677 has chip ID 01 and its other fixed bits clear.
                for status in [
                    None,
                    Some(0x00),
                    Some(0xFF),
                    Some(0x02),
                    Some(0x05),
                    Some(0x81),
                ] {
                    let reading = ProbeReading {
                        id,
                        busy_high,
                        status,
                    };
                    assert_eq!(twice(reading), Err(refusal), "{reading:?}");
                }
            }
        }
    }

    #[test]
    fn status_bits_that_a_reset_leaves_invalid_are_ignored() {
        for status in [0x01, 0x11, 0x21, 0x31] {
            assert_eq!(
                twice(ProbeReading {
                    status: Some(status),
                    ..SSD1677
                }),
                Ok(StickyController::Ssd1677)
            );
        }
    }

    #[test]
    fn evidence_for_both_controllers_is_refused() {
        for reading in [
            ProbeReading {
                busy_high: false,
                ..SSD2677
            },
            ProbeReading {
                status: Some(0x01),
                ..SSD2677
            },
            ProbeReading {
                busy_high: true,
                ..SSD1677
            },
        ] {
            assert_eq!(twice(reading), Err(ProbeRefusal::Conflict), "{reading:?}");
        }
    }

    #[test]
    fn a_missing_or_different_pass_is_refused() {
        for good in [SSD1677, SSD2677] {
            for passes in [[None, None], [Some(good), None], [None, Some(good)]] {
                assert_eq!(identify(passes), Err(ProbeRefusal::Timeout));
            }
        }
        let other_revision = ProbeReading {
            id: [0x07, 0x01, 0x02],
            ..SSD2677
        };
        let silent = ProbeReading {
            status: None,
            ..SSD1677
        };
        for (first, second) in [
            (SSD1677, SSD2677),
            (SSD2677, SSD1677),
            (SSD2677, other_revision),
            (SSD1677, silent),
            (silent, SSD1677),
        ] {
            assert_eq!(
                identify([Some(first), Some(second)]),
                Err(ProbeRefusal::Unstable)
            );
        }
    }

    /// Run the probe over `readings`, and count the passes it took.
    fn probe_over(readings: &[ProbeReading]) -> (Probe, usize) {
        let mut left = readings.iter();
        let probe = probe(|| *left.next().expect("the probe took too many passes"));
        (probe, readings.len() - left.len())
    }

    #[test]
    fn a_refused_probe_is_tried_once_more() {
        let conflict = ProbeReading {
            busy_high: true,
            ..SSD1677
        };

        let (good, passes) = probe_over(&[SSD1677; 4]);
        assert_eq!(passes, 2);
        assert_eq!(good.controller, Ok(StickyController::Ssd1677));
        assert_eq!(good.first_refusal, None);

        // The second try is judged alone, so it needs two good passes itself.
        for (first, refusal) in [
            ([conflict, SSD1677], ProbeRefusal::Unstable),
            ([conflict, conflict], ProbeRefusal::Conflict),
        ] {
            let (second, passes) = probe_over(&[first[0], first[1], SSD1677, SSD1677]);
            assert_eq!(passes, 4);
            assert_eq!(second.controller, Ok(StickyController::Ssd1677));
            assert_eq!(second.passes, [SSD1677; 2]);
            assert_eq!(second.first_refusal, Some(refusal));
        }

        let (refused, passes) = probe_over(&[conflict, conflict, SSD1677, conflict, SSD1677]);
        assert_eq!(passes, 4);
        assert_eq!(refused.controller, Err(ProbeRefusal::Unstable));
        assert_eq!(refused.first_refusal, Some(ProbeRefusal::Conflict));
    }

    #[test]
    fn a_slot_is_marked_valid_only_with_a_controller() {
        for controller in [StickyController::Ssd1677, StickyController::Ssd2677] {
            assert!(may_mark_slot_valid(Ok(controller)));
        }
        for refusal in [
            ProbeRefusal::Timeout,
            ProbeRefusal::Unstable,
            ProbeRefusal::Conflict,
            ProbeRefusal::AllZeros,
            ProbeRefusal::AllOnes,
            ProbeRefusal::UnknownId,
        ] {
            assert!(!may_mark_slot_valid(Err(refusal)));
        }
    }

    #[test]
    fn each_controller_has_its_own_reset_and_busy_line() {
        let ssd1677 = StickyController::Ssd1677;
        assert_eq!(ssd1677.reset_pulse_ms(), (20, 10));
        assert!(!ssd1677.busy_idles_high());
        assert_eq!(ssd1677.busy_grace_ms(), 2);

        let ssd2677 = StickyController::Ssd2677;
        assert_eq!(ssd2677.reset_pulse_ms(), (20, 10));
        assert!(ssd2677.busy_idles_high());
        assert_eq!(ssd2677.busy_grace_ms(), 1);
    }

    #[test]
    fn ssd1677_updates_match_the_vendor_sequences() {
        assert_eq!(ssd1677_update_control_2(RefreshMode::Full, false), 0xF4);
        assert_eq!(ssd1677_update_control_2(RefreshMode::Full, true), 0xF7);
        assert_eq!(ssd1677_update_control_2(RefreshMode::Fast, false), 0xFC);
        assert_eq!(ssd1677_update_control_2(RefreshMode::Fast, true), 0xFF);
        for turn_off in [false, true] {
            assert_eq!(
                ssd1677_update_control_2(RefreshMode::PowerDown, turn_off),
                0x03
            );
        }
        assert_eq!(ssd1677_border(RefreshMode::Full), 0x01);
        assert_eq!(ssd1677_border(RefreshMode::Fast), 0x80);
        assert_eq!(ssd1677_border(RefreshMode::PowerDown), 0x01);
    }

    #[test]
    fn ssd1677_reports_the_refresh_it_runs() {
        use RefreshMode::{Fast, FastClean, Full, PowerDown};
        for (requested, old_plane_valid, effective) in [
            (Fast, true, Fast),
            (Fast, false, Full),
            (FastClean, true, Full),
            (FastClean, false, Full),
            (Full, true, Full),
            (Full, false, Full),
            (PowerDown, true, PowerDown),
        ] {
            assert_eq!(ssd1677_refresh_mode(requested, old_plane_valid), effective);
        }
    }

    /// A state that has just finished a full refresh with the booster on.
    fn settled() -> Ssd1677State {
        let mut state = Ssd1677State::new();
        state.initialized();
        let plan = state.begin_refresh(RefreshMode::Full, false);
        state.finish_refresh(plan);
        state
    }

    const fn command<'a>(cmd: u8, data: &'a [u8]) -> RefreshStep<'a> {
        RefreshStep::Command { cmd, data }
    }

    const NEW_TO_BW: RefreshStep = RefreshStep::WriteRam {
        cmd: 0x24,
        frame: RamFrame::Current,
    };
    const NEW_TO_RED: RefreshStep = RefreshStep::WriteRam {
        cmd: 0x26,
        frame: RamFrame::Current,
    };
    const OLD_TO_RED: RefreshStep = RefreshStep::WriteRam {
        cmd: 0x26,
        frame: RamFrame::Previous,
    };

    fn assert_steps(plan: &Ssd1677Refresh, expected: &[RefreshStep]) {
        let steps: Vec<_> = plan.steps().collect();
        assert_eq!(steps, expected);
    }

    #[test]
    fn a_full_refresh_sends_the_new_frame_to_both_planes() {
        for (turn_off, sequence) in [(false, 0xF4), (true, 0xF7)] {
            let plan = settled().begin_refresh(RefreshMode::Full, turn_off);
            assert_steps(
                &plan,
                &[
                    NEW_TO_BW,
                    NEW_TO_RED,
                    command(0x3C, &[0x01]),
                    command(0x21, &[0x40, 0x00]),
                    command(0x22, &[sequence]),
                    command(0x20, &[]),
                    RefreshStep::WaitRefresh,
                ],
            );
        }
    }

    #[test]
    fn a_fast_refresh_sends_the_old_frame_only_if_it_is_not_staged() {
        for (turn_off, sequence) in [(false, [0xFC]), (true, [0xFF])] {
            let mut state = settled();
            let plan = state.begin_refresh(RefreshMode::Fast, turn_off);
            let tail = [
                command(0x3C, &[0x80]),
                command(0x21, &[0x00, 0x00]),
                command(0x22, &sequence),
                command(0x20, &[]),
                RefreshStep::WaitRefresh,
            ];
            assert_steps(&plan, &[&[NEW_TO_BW], &tail[..]].concat());
            state.finish_refresh(plan);
            assert_eq!(state.is_powered(), !turn_off);

            let plan = state.begin_refresh(RefreshMode::Fast, turn_off);
            assert_steps(&plan, &[&[NEW_TO_BW, OLD_TO_RED], &tail[..]].concat());
        }
    }

    #[test]
    fn a_refresh_of_an_unknown_panel_starts_with_an_init() {
        let plan = Ssd1677State::new().begin_refresh(RefreshMode::Fast, false);
        assert_steps(
            &plan,
            &[
                RefreshStep::Init,
                NEW_TO_BW,
                NEW_TO_RED,
                command(0x3C, &[0x01]),
                command(0x21, &[0x40, 0x00]),
                command(0x22, &[0xF4]),
                command(0x20, &[]),
                RefreshStep::WaitRefresh,
            ],
        );
    }

    #[test]
    fn the_first_refresh_after_an_init_is_full() {
        for requested in [RefreshMode::Fast, RefreshMode::FastClean, RefreshMode::Full] {
            let mut state = Ssd1677State::new();
            state.initialized();
            let plan = state.begin_refresh(requested, false);
            assert_eq!(plan.effective_mode, RefreshMode::Full);
            assert!(!plan.needs_init);
            assert_eq!(plan.red, RedPlane::Current);
            assert_eq!(plan.border, [0x01]);
            assert_eq!(plan.update_control_1, [0x40, 0x00]);
            assert_eq!(plan.update_control_2, [0xF4]);
        }
    }

    #[test]
    fn a_fast_refresh_gets_the_previous_frame_once() {
        let mut state = settled();
        assert!(!state.wants_red());
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert_eq!(plan.effective_mode, RefreshMode::Fast);
        assert_eq!(plan.red, RedPlane::Keep);
        assert_eq!(plan.border, [0x80]);
        assert_eq!(plan.update_control_1, [0x00, 0x00]);
        assert_eq!(plan.update_control_2, [0xFC]);
        state.finish_refresh(plan);

        let mut unstaged = state;
        assert!(unstaged.wants_red());
        let plan = unstaged.begin_refresh(RefreshMode::Fast, false);
        assert_eq!(plan.red, RedPlane::Previous);

        state.red_staged();
        assert!(!state.wants_red());
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert_eq!(plan.red, RedPlane::Keep);
    }

    const LEAVING_GRAY_TO_RED: RefreshStep = RefreshStep::WriteRam {
        cmd: 0x26,
        frame: RamFrame::LeavingGray,
    };

    #[test]
    fn gray_needs_glass_that_is_known() {
        use RefreshMode::{Fast, FastClean, Full, PowerDown};
        let mut fresh = Ssd1677State::new();
        fresh.initialized();
        for mode in [Fast, FastClean, Full, PowerDown] {
            assert_eq!(fresh.gray_pass(mode), None);
        }
        let state = settled();
        assert_eq!(state.gray_pass(Fast), Some(TextPass::Normal));
        assert_eq!(state.gray_pass(FastClean), Some(TextPass::Clean));
        assert_eq!(state.gray_pass(Full), None);
        assert_eq!(state.gray_pass(PowerDown), None);
    }

    #[test]
    fn a_fast_refresh_from_gray_drives_the_gray_pixels_once() {
        let mut state = settled();
        state.begin_gray();
        state.finish_gray();
        assert!(state.is_powered() && !state.wants_red());
        assert_eq!(state.gray_pass(RefreshMode::Fast), Some(TextPass::Normal));

        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert!(!plan.needs_init);
        let steps: Vec<_> = plan.steps().take(2).collect();
        assert_eq!(steps, [NEW_TO_BW, LEAVING_GRAY_TO_RED]);
        state.finish_refresh(plan);

        assert!(state.wants_red());
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert_eq!(plan.red, RedPlane::Previous);
    }

    #[test]
    fn a_gray_refresh_that_never_settled_forgets_the_glass() {
        let mut state = settled();
        state.begin_gray();
        assert_eq!(state.gray_pass(RefreshMode::Fast), None);
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert!(plan.needs_init);
        assert_eq!(plan.effective_mode, RefreshMode::Full);
    }

    #[test]
    fn a_refresh_that_never_settled_costs_an_init_and_a_full_one() {
        for interrupted in [RefreshMode::Fast, RefreshMode::Full] {
            let mut state = settled();
            let _ = state.begin_refresh(interrupted, false);
            // The booster may be running, so a sleep has to stop it.
            assert!(state.is_powered());
            assert!(!state.wants_red());
            // A late staging call must change nothing.
            let unknown = state;
            state.red_staged();
            assert_eq!(state, unknown);
            let plan = state.begin_refresh(RefreshMode::Fast, false);
            assert!(plan.needs_init);
            assert_eq!(plan.effective_mode, RefreshMode::Full);
            assert_eq!(plan.red, RedPlane::Current);
        }
    }

    #[test]
    fn an_init_from_outside_forgets_the_glass() {
        let mut state = settled();
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        state.finish_refresh(plan);
        assert!(state.wants_red());
        state.initialized();
        assert!(!state.wants_red());
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert_eq!(plan.effective_mode, RefreshMode::Full);
        assert_eq!(plan.red, RedPlane::Current);
        assert!(!plan.needs_init);
    }

    #[test]
    fn nothing_is_staged_before_the_first_refresh() {
        let mut state = Ssd1677State::new();
        assert!(!state.wants_red());
        state.initialized();
        assert!(!state.wants_red());
    }

    const fn op(cmd: u8, data: &'static [u8]) -> SpiOp {
        SpiOp::Command { cmd, data }
    }

    #[test]
    fn power_down_is_sent_once_and_then_a_full_refresh_follows() {
        let mut state = settled();
        assert_eq!(
            state.begin_power_down(),
            [
                op(0x3C, &[0x01]),
                op(0x22, &[0x03]),
                op(0x20, &[]),
                SpiOp::WaitBusy,
            ]
        );
        state.finish_power_down();
        assert_eq!(state.begin_power_down(), []);
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert_eq!(plan.effective_mode, RefreshMode::Full);
        assert!(!plan.needs_init);

        let mut state = settled();
        let plan = state.begin_refresh(RefreshMode::Full, true);
        assert_eq!(plan.update_control_2, [0xF7]);
        state.finish_refresh(plan);
        // Nothing is sent, so nothing that is known changes.
        for mut off in [state, Ssd1677State::new()] {
            let before = off;
            assert_eq!(off.begin_power_down(), []);
            off.finish_power_down();
            assert_eq!(off, before);
        }
    }

    #[test]
    fn a_power_down_that_never_settled_costs_an_init_and_a_full_one() {
        let mut state = settled();
        let _ = state.begin_power_down();
        let mut again = state;
        let plan = state.begin_refresh(RefreshMode::Fast, false);
        assert!(plan.needs_init);
        assert_eq!(plan.effective_mode, RefreshMode::Full);
        assert_eq!(plan.red, RedPlane::Current);

        // The second try does not repeat the sequence that failed.
        assert_eq!(again.begin_power_down(), ssd1677::INIT_SEQUENCE);
        assert_eq!(ssd1677::INIT_SEQUENCE.first(), Some(&SpiOp::Reset));
        again.finish_power_down();
        assert!(!again.is_powered());
        assert!(!again.begin_refresh(RefreshMode::Fast, false).needs_init);
    }

    #[test]
    fn deep_sleep_needs_a_new_init() {
        let mut state = settled();
        assert_eq!(
            state.begin_sleep(),
            [
                op(0x3C, &[0x01]),
                op(0x22, &[0x03]),
                op(0x20, &[]),
                SpiOp::WaitBusy,
                op(0x10, &[0x03]),
            ]
        );
        state.finish_sleep();
        assert_eq!(state, Ssd1677State::new());
        assert!(state.begin_refresh(RefreshMode::Fast, false).needs_init);
    }

    #[test]
    fn a_sleep_with_the_booster_off_sends_one_command() {
        let mut state = settled();
        let plan = state.begin_refresh(RefreshMode::Full, true);
        state.finish_refresh(plan);
        assert_eq!(state.begin_sleep(), [op(0x10, &[0x03])]);
    }

    #[test]
    fn a_sleep_from_an_unknown_state_resets_and_still_sleeps() {
        let reset_and_sleep = [SpiOp::Reset, op(0x10, &[0x03])];

        // The sleep frame did not settle.
        let mut state = settled();
        let _ = state.begin_refresh(RefreshMode::Full, true);
        assert_eq!(state.begin_sleep(), reset_and_sleep);

        // The booster did not stop, whether for the sleep or before.
        let mut state = settled();
        let _ = state.begin_sleep();
        assert_eq!(state.begin_sleep(), reset_and_sleep);
        let mut state = settled();
        let _ = state.begin_power_down();
        assert_eq!(state.begin_sleep(), reset_and_sleep);
        assert_eq!(state.begin_sleep(), reset_and_sleep);
    }

    #[test]
    fn a_temperature_outlives_three_failed_polls() {
        let mut held = HeldTemperature::default().after_poll(None);
        assert_eq!(held.centi_c, None);
        held = held.after_poll(Some(-350));
        for poll in 1..=3 {
            held = held.after_poll(None);
            assert_eq!(held.centi_c, Some(-350), "failed poll {poll}");
        }
        for _ in 0..300 {
            held = held.after_poll(None);
            assert_eq!(held.centi_c, None);
        }

        // A good poll starts the count again.
        held = held.after_poll(Some(410)).after_poll(None).after_poll(None);
        held = held.after_poll(Some(420));
        for _ in 0..3 {
            held = held.after_poll(None);
        }
        assert_eq!(held.centi_c, Some(420));
    }

    #[test]
    fn hundredths_round_to_the_nearest_degree() {
        for (centi_c, whole) in [
            (2_049, 20),
            (2_050, 21),
            (-49, 0),
            (-51, -1),
            (12_500, 125),
            (i16::MAX, i8::MAX),
            (i16::MIN, i8::MIN),
        ] {
            assert_eq!(whole_degrees_c(centi_c), whole, "{centi_c}");
        }
    }

    #[test]
    fn a_floating_or_absurd_temperature_is_unknown() {
        assert_eq!(ssd1677_temperature_c([0x17, 0x80]), Some(23));
        assert_eq!(ssd1677_temperature_c([0xFF, 0x00]), Some(-1));
        assert_eq!(ssd1677_temperature_c([0xFF, 0xFF]), None);
        assert_eq!(ssd1677_temperature_c([0x7F, 0xF0]), None);
        assert_eq!(ssd1677_temperature_c([0x80, 0x00]), None);
        for (whole, celsius) in [(70, Some(70)), (71, None), (-30, Some(-30)), (-31, None)] {
            assert_eq!(ssd1677_temperature_c([whole as u8, 0x00]), celsius);
        }
    }
}
