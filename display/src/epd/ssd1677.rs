use super::{RefreshMode, SpiOp};
use crate::{Rect, HEIGHT, WIDTH};

pub const CMD_DRIVER_OUTPUT_CONTROL: u8 = 0x01;
pub const CMD_BOOSTER_SOFT_START: u8 = 0x0C;
pub const CMD_DEEP_SLEEP: u8 = 0x10;
pub const CMD_DATA_ENTRY_MODE: u8 = 0x11;
pub const CMD_SW_RESET: u8 = 0x12;
pub const CMD_TEMP_SENSOR: u8 = 0x18;
pub const CMD_WRITE_TEMPERATURE: u8 = 0x1A;
pub const CMD_READ_TEMPERATURE: u8 = 0x1B;
pub const CMD_MASTER_ACTIVATION: u8 = 0x20;
pub const CMD_DISPLAY_UPDATE_CTRL1: u8 = 0x21;
pub const CMD_DISPLAY_UPDATE_CTRL2: u8 = 0x22;
pub const CMD_WRITE_RAM_BW: u8 = 0x24;
pub const CMD_WRITE_RAM_RED: u8 = 0x26;
pub const CMD_WRITE_LUT: u8 = 0x32;
pub const CMD_GATE_VOLTAGE: u8 = 0x03;
pub const CMD_SOURCE_VOLTAGE: u8 = 0x04;
pub const CMD_WRITE_VCOM: u8 = 0x2C;
pub const CMD_BORDER_WAVEFORM: u8 = 0x3C;
pub const CMD_SET_RAM_X_RANGE: u8 = 0x44;
pub const CMD_SET_RAM_Y_RANGE: u8 = 0x45;
pub const CMD_AUTO_WRITE_BW_RAM: u8 = 0x46;
pub const CMD_AUTO_WRITE_RED_RAM: u8 = 0x47;
pub const CMD_SET_RAM_X_COUNTER: u8 = 0x4E;
pub const CMD_SET_RAM_Y_COUNTER: u8 = 0x4F;
pub const DATA_ENTRY_X_INC_Y_DEC: u8 = 0x01;
/// Argument to `CMD_DEEP_SLEEP`: deep sleep mode 1 (RAM retained, wake via hardware reset).
pub const DEEP_SLEEP_MODE1: u8 = 0x01;

/// 90 C written to the temperature register before a FastClean activation.
/// The activation sequence skips the load-temperature bit, so the OTP LUT
/// is picked for this override instead of the sensed temperature. Same
/// trick papyrix uses on this panel for its ~1.5 s clean.
pub const FAST_CLEAN_TEMPERATURE: [u8; 2] = [0x5A, 0x00];

/// Update sequence that only re-loads the temperature register from the
/// internal sensor (enable clock + load temperature). Run after a
/// FastClean settles so later Fast partials return to sensor-accurate
/// OTP waveform timing.
pub const UPDATE_SEQUENCE_LOAD_TEMP: u8 = 0xA0;

pub const MIRROR_X: bool = true;
pub const MIRROR_Y: bool = false;
pub const REVERSE_BITS: bool = true;

/// Display SPI bus clock. 20 MHz is the SSD1677 datasheet write-mode
/// maximum ("MCU interface: SPI serial peripheral, Maximum 20MHz for
/// write") and freeink-sdk's shipping X4 value (9bd931e). This tree
/// previously ran 40 MHz, which worked on this panel but is double the
/// rated ceiling — in-margin, not in-spec.
pub const SPI_HZ: u32 = 20_000_000;

/// Reset and configure the controller. Leaves both image RAMs as they are:
/// random after power-up, or the last frames after deep sleep mode 1. There
/// is no auto-fill (0x46, 0x47) because the first flush after an init writes
/// both RAMs in full in every mode ([`red_ram_source`]), and each fill costs
/// a BUSY wait. A flush that stops doing that has to bring the fill back.
pub static INIT_SEQUENCE: &[SpiOp] = &[
    SpiOp::Reset,
    SpiOp::Command {
        cmd: CMD_SW_RESET,
        data: &[],
    },
    SpiOp::WaitBusy,
    SpiOp::Command {
        cmd: CMD_TEMP_SENSOR,
        data: &[0x80],
    },
    SpiOp::Command {
        cmd: CMD_BOOSTER_SOFT_START,
        data: &[0xAE, 0xC7, 0xC3, 0xC0, 0x80],
    },
    SpiOp::Command {
        cmd: CMD_DRIVER_OUTPUT_CONTROL,
        data: &[
            (HEIGHT as u16 - 1) as u8,
            ((HEIGHT as u16 - 1) >> 8) as u8,
            0x02,
        ],
    },
    SpiOp::Command {
        cmd: CMD_BORDER_WAVEFORM,
        data: &[0x01],
    },
    SpiOp::Command {
        cmd: CMD_DATA_ENTRY_MODE,
        data: &[DATA_ENTRY_X_INC_Y_DEC],
    },
    SpiOp::Command {
        cmd: CMD_SET_RAM_X_RANGE,
        data: &ram_x_range(Rect::FULL),
    },
    SpiOp::Command {
        cmd: CMD_SET_RAM_Y_RANGE,
        data: &ram_y_range(Rect::FULL),
    },
    SpiOp::Command {
        cmd: CMD_DISPLAY_UPDATE_CTRL1,
        data: &update_control_1(RefreshMode::Full),
    },
    SpiOp::Command {
        cmd: CMD_DISPLAY_UPDATE_CTRL2,
        data: &[0xF7],
    },
];

pub const fn ram_x_range(rect: Rect) -> [u8; 4] {
    let start = rect.x;
    let end = rect.x + rect.w - 1;
    [start as u8, (start >> 8) as u8, end as u8, (end >> 8) as u8]
}

pub const fn ram_y_range(rect: Rect) -> [u8; 4] {
    let top = HEIGHT as u16 - rect.y - rect.h;
    let bottom = top + rect.h - 1;
    [
        bottom as u8,
        (bottom >> 8) as u8,
        top as u8,
        (top >> 8) as u8,
    ]
}

pub const fn ram_x_counter(rect: Rect) -> [u8; 2] {
    [rect.x as u8, (rect.x >> 8) as u8]
}

pub const fn ram_y_counter(rect: Rect) -> [u8; 2] {
    let bottom = HEIGHT as u16 - rect.y - 1;
    [bottom as u8, (bottom >> 8) as u8]
}

pub const fn update_control_2(mode: RefreshMode, screen_is_on: bool, turn_off: bool) -> u8 {
    let mut value = 0;
    if !screen_is_on {
        value |= 0xC0;
    }
    if turn_off {
        value |= 0x03;
    }
    match mode {
        RefreshMode::Full => value | 0x34,
        // A panel that is on carries the temperature its last update loaded.
        // One just initialised has none, and without it the OTP load picks
        // no page-turn waveform: the update powers up and ends at once,
        // drawing nothing. Powering up therefore loads the temperature too.
        RefreshMode::Fast if !screen_is_on => value | 0x3C,
        RefreshMode::Fast => value | 0x1C,
        // Load LUT (display mode 1) + display, deliberately without the
        // 0x20 load-temperature bit so the FAST_CLEAN_TEMPERATURE override
        // written via 0x1A decides which OTP waveform runs.
        RefreshMode::FastClean => value | 0x14,
        RefreshMode::PowerDown => 0x03,
    }
}

pub const fn update_control_1(mode: RefreshMode) -> [u8; 2] {
    match mode {
        RefreshMode::Fast => [0x00, 0x00],
        RefreshMode::Full | RefreshMode::FastClean | RefreshMode::PowerDown => [0x40, 0x00],
    }
}

/// Resolve the effective SSD1677 refresh mode for the current controller state.
///
/// A differential `Fast` refresh requires a known previous frame on the glass
/// (`screen_powered` or a prestaged RED plane); when the panel has just come
/// out of reset (`!screen_powered && !old_plane_valid`), promote `Fast` to
/// `Full` so unknown glass contents are cleared cleanly. `FastClean` uses
/// display mode 1 (writing both planes), so it does not require `old_plane_valid`.
pub const fn effective_refresh_mode(
    requested: RefreshMode,
    screen_powered: bool,
    old_plane_valid: bool,
) -> RefreshMode {
    match requested {
        RefreshMode::Fast if !screen_powered && !old_plane_valid => RefreshMode::Full,
        other => other,
    }
}

/// The frame a flush streams into RED RAM before its refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedRamSource {
    /// The frame being shown.
    Current,
    /// The frame on the glass, which a `Fast` refresh diffs against.
    Previous,
}

/// What a flush in `effective_mode` must write to RED RAM, or `None` when
/// RED RAM already holds the previous frame. BW RAM is always written, here
/// or by staging. `previous_staged` must be false after an init, so the
/// first flush always writes RED: [`INIT_SEQUENCE`] depends on it.
pub const fn red_ram_source(
    effective_mode: RefreshMode,
    previous_staged: bool,
) -> Option<RedRamSource> {
    match effective_mode {
        RefreshMode::Fast if previous_staged => None,
        RefreshMode::Fast => Some(RedRamSource::Previous),
        RefreshMode::Full | RefreshMode::FastClean | RefreshMode::PowerDown => {
            Some(RedRamSource::Current)
        }
    }
}

pub const fn is_byte_aligned(rect: Rect) -> bool {
    rect.x & 7 == 0 && rect.w & 7 == 0 && rect.w > 0 && rect.h > 0 && rect.x < WIDTH as u16
}

/// The panel's own page-turn waveform: the OTP waveform setting the
/// SSD1677 loads for display mode 2, read back from an X4's controller
/// with the undocumented command 0x33 (the register's read, between 0x32
/// Write LUT and 0x34 CRC). The same set loads at every temperature: one
/// group of phases 3, 16, 1 and 1 frames at 50 Hz (frame-rate code 2).
/// The four pixel classes are (RED << 1) | BW, with RED the previous
/// frame: black to black gets 3 frames toward black, black to white and
/// white to black 20 frames each, white to white 1 frame toward white,
/// and the last frame drives nothing.
pub const FAST_LUT: [u8; 105] = [
    0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0xA8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x54, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    0x03, 0x10, 0x01, 0x01, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x00, //
    0x00, 0x00, 0x00, 0x00, 0x01, //
    0x22, 0x22, 0x22, 0x22, 0x22,
];

/// The same OTP set's gate voltage (VGH), source voltages (VSH1, VSH2,
/// VSL) and VCOM, which a waveform written through 0x32 must set itself.
pub const FAST_GATE_VOLTAGE: u8 = 0x17;
pub const FAST_SOURCE_VOLTAGES: [u8; 3] = [0x41, 0xA8, 0x32];
pub const FAST_VCOM: u8 = 0x10;

/// Where [`FAST_LUT`] keeps the length of its main phase (group 0,
/// phase B), and that length.
const FAST_MAIN_PHASE: usize = 51;
pub const FAST_MAIN_FRAMES: u8 = 16;

/// Main-phase frames for a quick page turn at a panel temperature read at
/// boot, or `None` for the OTP waveform. The OTP gives the page turn the
/// same 20 frames of drive at every temperature, while its full refresh
/// takes 176 frames above 20 C, 232 above 15 C and 331 above 10 C: the ink
/// moves that much faster when warm. Above 20 C a blind comparison on an
/// X4 at 22.5 C could not tell an 8-frame main phase from the factory's
/// 16, so 10 frames keep a margin there; above 15 C the main phase grows
/// with the full refresh's ratio and keeps the same margin; colder panels,
/// and an unknown temperature, keep the factory waveform.
pub const fn quick_turn_frames(temp_c: Option<i8>) -> Option<u8> {
    match temp_c {
        Some(t) if t > 20 => Some(10),
        Some(t) if t > 15 => Some(13),
        _ => None,
    }
}

/// [`FAST_LUT`] with its main phase cut to `main_frames`. Black to white
/// and white to black shorten together, so their drives stay equal and
/// opposite, and every other byte is the panel's own.
pub const fn quick_turn_lut(main_frames: u8) -> [u8; 105] {
    let mut lut = FAST_LUT;
    lut[FAST_MAIN_PHASE] = main_frames;
    lut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_length_quick_turn_is_the_otp_waveform() {
        assert_eq!(quick_turn_lut(FAST_MAIN_FRAMES), FAST_LUT);
    }

    #[test]
    fn a_quick_turn_changes_only_the_main_phase() {
        let lut = quick_turn_lut(10);
        for (index, (&quick, &otp)) in lut.iter().zip(FAST_LUT.iter()).enumerate() {
            if index == FAST_MAIN_PHASE {
                assert_eq!((quick, otp), (10, FAST_MAIN_FRAMES));
            } else {
                assert_eq!(quick, otp, "byte {index}");
            }
        }
    }

    #[test]
    fn cold_or_unknown_panels_keep_the_otp_waveform() {
        assert_eq!(quick_turn_frames(None), None);
        assert_eq!(quick_turn_frames(Some(-5)), None);
        assert_eq!(quick_turn_frames(Some(15)), None);
        assert_eq!(quick_turn_frames(Some(16)), Some(13));
        assert_eq!(quick_turn_frames(Some(20)), Some(13));
        assert_eq!(quick_turn_frames(Some(21)), Some(10));
        assert_eq!(quick_turn_frames(Some(40)), Some(10));
    }

    #[test]
    fn effective_refresh_mode_promotes_cold_fast_only() {
        assert_eq!(
            effective_refresh_mode(RefreshMode::Fast, false, false),
            RefreshMode::Full
        );
        assert_eq!(
            effective_refresh_mode(RefreshMode::Fast, true, false),
            RefreshMode::Fast
        );
        assert_eq!(
            effective_refresh_mode(RefreshMode::Fast, false, true),
            RefreshMode::Fast
        );
        assert_eq!(
            effective_refresh_mode(RefreshMode::Fast, true, true),
            RefreshMode::Fast
        );
        for mode in [
            RefreshMode::Full,
            RefreshMode::FastClean,
            RefreshMode::PowerDown,
        ] {
            for screen_powered in [false, true] {
                for old_plane_valid in [false, true] {
                    assert_eq!(
                        effective_refresh_mode(mode, screen_powered, old_plane_valid),
                        mode
                    );
                }
            }
        }
    }

    #[test]
    fn first_flush_after_init_writes_red_in_every_mode() {
        for mode in [
            RefreshMode::Full,
            RefreshMode::Fast,
            RefreshMode::FastClean,
            RefreshMode::PowerDown,
        ] {
            // The C3 path refreshes in the requested mode, the S3 path in
            // the promoted one.
            for effective in [mode, effective_refresh_mode(mode, false, false)] {
                assert!(red_ram_source(effective, false).is_some(), "{mode:?}");
            }
        }
        assert_eq!(red_ram_source(RefreshMode::Fast, true), None);
    }

    #[test]
    fn init_does_not_fill_the_image_rams() {
        assert!(INIT_SEQUENCE.iter().all(|op| !matches!(
            op,
            SpiOp::Command {
                cmd: CMD_AUTO_WRITE_BW_RAM | CMD_AUTO_WRITE_RED_RAM,
                ..
            }
        )));
    }

    #[test]
    fn deep_sleep_and_update_controls_match_datasheet_bits() {
        assert_eq!(DEEP_SLEEP_MODE1, 0x01);
        assert_eq!(update_control_2(RefreshMode::Full, false, false), 0xF4);
        assert_eq!(update_control_2(RefreshMode::Full, false, true), 0xF7);
        assert_eq!(update_control_2(RefreshMode::Full, true, true), 0x37);
        assert_eq!(update_control_2(RefreshMode::Fast, false, false), 0xFC);
        assert_eq!(update_control_2(RefreshMode::Fast, true, false), 0x1C);
        assert_eq!(update_control_2(RefreshMode::FastClean, false, false), 0xD4);
        assert_eq!(update_control_2(RefreshMode::PowerDown, true, false), 0x03);
    }
}
