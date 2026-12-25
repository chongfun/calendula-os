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

use super::RefreshMode;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
