//! Goodix GT911 capacitive touch controller, used on the Xteink X4 Pro and the
//! Seeed reTerminal Sticky.
//!
//! Uses 16-bit big-endian register addresses (`0x814E` status, `0x8150` first
//! contact record), supports both standard (`coords_at_byte0 = false`) and
//! X4 Pro coordinate-first (`coords_at_byte0 = true`) 8-byte point layouts,
//! and decodes the capacitive Home key bit (`0x814E & 0x10`). Generic over any
//! async `I2c` bus so it remains MCU-neutral and host-testable.

use embedded_hal_async::i2c::{Error, ErrorKind, I2c};

/// Primary 7-bit I2C address when INT is held LOW during reset.
pub const PRIMARY_ADDR: u8 = 0x5D;
/// Alternate 7-bit I2C address when INT is held HIGH during reset.
pub const ALT_ADDR: u8 = 0x14;

/// First register of the block that [`Gt911::read_identity`] reads: four ASCII
/// bytes of product ID, then the firmware version, the X extent and the Y extent,
/// each two bytes long with the low byte first.
pub const REG_IDENTITY: u16 = 0x8140;
/// The most contacts that the controller tracks. A larger count is not a report.
pub const MAX_CONTACTS: u8 = 5;

/// Touch status register (`bit 7`: buffer ready, `bit 4`: capacitive key,
/// `bits 3..0`: contact count).
pub const REG_STATUS: u16 = 0x814E;
/// First contact 8-byte point record register (`coords_at_byte0 = true`).
pub const REG_FIRST_POINT: u16 = 0x8150;
/// Standard GT911 first contact record register (`track_id` at byte 0).
pub const REG_STANDARD_FIRST_POINT: u16 = 0x814F;

/// Status bit indicating a fresh controller frame is ready to read.
pub const STATUS_BUFFER_READY: u8 = 0x80;
/// Status bit indicating the capacitive Home key is pressed.
pub const STATUS_HAVE_KEY: u8 = 0x10;

/// Maximum gap (ms) between releasing the capacitive Home key and pressing it
/// again to classify the pair as a double-tap instead of a single tap.
pub const HOME_DOUBLE_TAP_WINDOW_MS: u32 = 350;

/// Outcome of polling or ticking [`HomeKeyTracker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomeKeyEvent {
    None,
    SingleTap,
    DoubleTap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomeKeyPhase {
    Idle,
    FirstDown,
    WaitingSecond { expires_at_ms: u32 },
    SecondDown,
}

/// Debounced single-tap vs double-tap classifier for the capacitive Home key.
///
/// Delays emitting a single tap by `window_ms` after release so a quick
/// double-tap emits [`HomeKeyEvent::DoubleTap`] without triggering a spurious
/// single-tap `Back` navigation first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HomeKeyTracker {
    window_ms: u32,
    phase: HomeKeyPhase,
    /// The current press gives no single tap.
    ignored: bool,
}

impl Default for HomeKeyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl HomeKeyTracker {
    pub const fn new() -> Self {
        Self::with_window_ms(HOME_DOUBLE_TAP_WINDOW_MS)
    }

    pub const fn with_window_ms(window_ms: u32) -> Self {
        Self {
            window_ms,
            phase: HomeKeyPhase::Idle,
            ignored: false,
        }
    }

    const fn expired(now_ms: u32, expires_at_ms: u32) -> bool {
        now_ms.wrapping_sub(expires_at_ms) < 0x8000_0000
    }

    /// True at the start of either Home press, including the second press
    /// of a double tap. Power must see this immediately instead of waiting
    /// for the single/double-tap classification window to finish.
    pub const fn begins_press(&self, pressed: bool) -> bool {
        pressed
            && matches!(
                self.phase,
                HomeKeyPhase::Idle | HomeKeyPhase::WaitingSecond { .. }
            )
    }

    /// Whether the capacitive Home key is currently held down (`FirstDown` or
    /// `SecondDown`) and has not yet resolved.
    pub const fn is_pressed(&self) -> bool {
        matches!(
            self.phase,
            HomeKeyPhase::FirstDown | HomeKeyPhase::SecondDown
        )
    }

    /// Drops the single tap of the press that just began. A tap is known only
    /// after `window_ms`, and may then meet another page than the one pressed.
    /// A double tap still counts.
    pub const fn ignore_press(&mut self) {
        if matches!(self.phase, HomeKeyPhase::FirstDown) {
            self.ignored = true;
        }
    }

    /// What a press that turned out to be a single tap gives.
    const fn single_tap(&self) -> HomeKeyEvent {
        if self.ignored {
            HomeKeyEvent::None
        } else {
            HomeKeyEvent::SingleTap
        }
    }

    /// Updates state from a sampled `pressed` reading at `now_ms`.
    pub const fn update(&mut self, pressed: bool, now_ms: u32) -> HomeKeyEvent {
        match self.phase {
            HomeKeyPhase::Idle => {
                if pressed {
                    self.phase = HomeKeyPhase::FirstDown;
                    self.ignored = false;
                }
                HomeKeyEvent::None
            }
            HomeKeyPhase::FirstDown => {
                if !pressed {
                    self.phase = HomeKeyPhase::WaitingSecond {
                        expires_at_ms: now_ms.wrapping_add(self.window_ms),
                    };
                }
                HomeKeyEvent::None
            }
            HomeKeyPhase::WaitingSecond { expires_at_ms } => {
                let is_expired = Self::expired(now_ms, expires_at_ms);
                if pressed {
                    if is_expired {
                        let tap = self.single_tap();
                        self.phase = HomeKeyPhase::FirstDown;
                        self.ignored = false;
                        tap
                    } else {
                        self.phase = HomeKeyPhase::SecondDown;
                        HomeKeyEvent::None
                    }
                } else if is_expired {
                    self.phase = HomeKeyPhase::Idle;
                    self.single_tap()
                } else {
                    HomeKeyEvent::None
                }
            }
            HomeKeyPhase::SecondDown => {
                if !pressed {
                    self.phase = HomeKeyPhase::Idle;
                    HomeKeyEvent::DoubleTap
                } else {
                    HomeKeyEvent::None
                }
            }
        }
    }

    /// Advances only timer expiry when no fresh sample frame is available
    /// (`Gt911::poll()` returned `Ok(None)`), without synthesizing a release.
    pub const fn tick(&mut self, now_ms: u32) -> HomeKeyEvent {
        match self.phase {
            HomeKeyPhase::WaitingSecond { expires_at_ms } => {
                if Self::expired(now_ms, expires_at_ms) {
                    self.phase = HomeKeyPhase::Idle;
                    self.single_tap()
                } else {
                    HomeKeyEvent::None
                }
            }
            _ => HomeKeyEvent::None,
        }
    }

    /// Flushes a deferred single tap immediately (for example, before another
    /// button or screen tap), returning `true` when [`HomeKeyEvent::SingleTap`]
    /// was pending.
    pub const fn flush_pending(&mut self) -> bool {
        if matches!(self.phase, HomeKeyPhase::WaitingSecond { .. }) {
            self.phase = HomeKeyPhase::Idle;
            !self.ignored
        } else {
            false
        }
    }
}

/// Logical display coordinates of a decoded touch contact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchPoint {
    pub x: u16,
    pub y: u16,
}

/// One completed frame polled from the GT911 status and point registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchSample {
    pub count: u8,
    /// The number that the controller gives the first contact for as long as it
    /// stays down. `None` without a contact, and on a [`TouchTransform`] that does
    /// not read it.
    pub track_id: Option<u8>,
    pub home_key: bool,
    pub point: Option<TouchPoint>,
    pub raw_point: Option<TouchPoint>,
}

/// The coordinate range that the controller's own configuration sets. A raw
/// coordinate runs from 0 to one less than the extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchExtent {
    pub x: u16,
    pub y: u16,
}

impl TouchExtent {
    /// The GT911 has 12-bit coordinates. A chip without a configuration reports
    /// zero, and a bus without a chip can read as all ones.
    pub const fn is_plausible(self) -> bool {
        self.x >= 2 && self.y >= 2 && self.x <= 4096 && self.y <= 4096
    }

    /// Moves a raw point from this range to the range of `to`. Both ends of one
    /// range land on the ends of the other.
    pub const fn rescale(self, raw: TouchPoint, to: TouchExtent) -> TouchPoint {
        TouchPoint {
            x: rescale_axis(raw.x, self.x, to.x),
            y: rescale_axis(raw.y, self.y, to.y),
        }
    }
}

const fn rescale_axis(value: u16, from: u16, to: u16) -> u16 {
    if from < 2 || to < 2 {
        return 0;
    }
    let (from_max, to_max) = (from as u32 - 1, to as u32 - 1);
    let value = if value as u32 > from_max {
        from_max
    } else {
        value as u32
    };
    ((value * to_max + from_max / 2) / from_max) as u16
}

/// What the controller says about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    /// ASCII with trailing zeros, for example `911`.
    pub product_id: [u8; 4],
    pub firmware: u16,
    pub extent: TouchExtent,
}

impl Identity {
    /// Whether the product ID is the one that Seeed's firmware accepts. The
    /// registers of any other part could mean something else.
    pub fn is_gt911(&self) -> bool {
        self.product() == "911"
    }

    /// The product ID up to its first zero, or `?` when it is not ASCII.
    pub fn product(&self) -> &str {
        let len = self
            .product_id
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(self.product_id.len());
        match core::str::from_utf8(&self.product_id[..len]) {
            Ok(id) if id.is_ascii() => id,
            _ => "?",
        }
    }
}

/// Digitizer-to-display mounting transform and point-record layout selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchTransform {
    pub width: u16,
    pub height: u16,
    pub swap_xy: bool,
    pub flip_x: bool,
    pub flip_y: bool,
    pub coords_at_byte0: bool,
}

impl TouchTransform {
    /// Confirmed Xteink X4 Pro landscape configuration from FreeInk
    /// `BoardConfig.h`: portrait sensor (`480x800`) mounted over an `800x480`
    /// landscape panel with `swap_xy`, `flip_y`, and `coords_at_byte0`.
    /// Matches Calendula's `LandscapeButtonsTop` (`FbFrame::LandscapeFlipped`).
    pub const X4_PRO_LANDSCAPE: Self = Self {
        width: 800,
        height: 480,
        swap_xy: true,
        flip_x: false,
        flip_y: true,
        coords_at_byte0: true,
    };

    /// Xteink X4 Pro upright portrait transform (`480x800`), matching
    /// `FbFrame::Portrait` where `px = raw_x` and `py = raw_y`.
    pub const X4_PRO_PORTRAIT: Self = Self {
        width: 480,
        height: 800,
        swap_xy: false,
        flip_x: false,
        flip_y: false,
        coords_at_byte0: true,
    };

    /// Xteink X4 Pro `LandscapeButtonsBottom` (`FbFrame::Landscape`, `800x480`),
    /// rotated 90° clockwise from `X4_PRO_PORTRAIT` (`lx = 799 - raw_y`,
    /// `ly = raw_x`).
    pub const X4_PRO_LANDSCAPE_BOTTOM: Self = Self {
        width: 800,
        height: 480,
        swap_xy: true,
        flip_x: true,
        flip_y: false,
        coords_at_byte0: true,
    };

    /// The coordinate range of the reTerminal Sticky's sensor, as its controller
    /// reports it.
    pub const STICKY_EXTENT: TouchExtent = TouchExtent { x: 480, y: 800 };

    /// reTerminal Sticky raw coordinates to the panel's own buffer coordinates.
    /// Raw Y runs along the long side in the direction of the buffer's X. Raw X
    /// runs along the short side against the buffer's Y.
    pub const STICKY_PANEL: Self = Self {
        width: 800,
        height: 480,
        swap_xy: true,
        flip_x: false,
        flip_y: true,
        coords_at_byte0: false,
    };

    /// reTerminal Sticky in `LandscapeButtonsBottom` (`FbFrame::Landscape`).
    pub const STICKY_LANDSCAPE_BOTTOM: Self = Self {
        flip_y: false,
        ..Self::STICKY_PANEL
    };

    /// reTerminal Sticky in `LandscapeButtonsTop` (`FbFrame::LandscapeFlipped`).
    pub const STICKY_LANDSCAPE_TOP: Self = Self {
        flip_x: true,
        ..Self::STICKY_PANEL
    };

    /// reTerminal Sticky in both portrait orientations (`FbFrame::Portrait`).
    pub const STICKY_PORTRAIT: Self = Self {
        width: 480,
        height: 800,
        swap_xy: false,
        flip_x: false,
        flip_y: true,
        coords_at_byte0: false,
    };

    /// Register address for the 8-byte primary contact record matching
    /// [`Self::coords_at_byte0`].
    pub const fn first_point_reg(&self) -> u16 {
        if self.coords_at_byte0 {
            REG_FIRST_POINT
        } else {
            REG_STANDARD_FIRST_POINT
        }
    }

    /// The track ID that a record from [`Self::first_point_reg`] starts with.
    pub const fn track_id(&self, record: &[u8; 8]) -> Option<u8> {
        if self.coords_at_byte0 {
            None
        } else {
            Some(record[0])
        }
    }

    /// Extracts raw sensor `(x, y)` coordinates from an 8-byte contact record.
    pub const fn raw_point(&self, record: &[u8; 8]) -> TouchPoint {
        let offset = if self.coords_at_byte0 { 0 } else { 1 };
        let x = u16::from_le_bytes([record[offset], record[offset + 1]]);
        let y = u16::from_le_bytes([record[offset + 2], record[offset + 3]]);
        TouchPoint { x, y }
    }

    /// Maps raw sensor `(raw_x, raw_y)` coordinates into logical display
    /// coordinates clamped to `0..width` and `0..height`.
    pub const fn map_raw(&self, raw: TouchPoint) -> TouchPoint {
        let sx = if self.swap_xy { raw.y } else { raw.x };
        let sy = if self.swap_xy { raw.x } else { raw.y };

        let max_x = self.width.saturating_sub(1);
        let max_y = self.height.saturating_sub(1);
        let mut x = if sx > max_x { max_x } else { sx };
        let mut y = if sy > max_y { max_y } else { sy };

        if self.flip_x {
            x = max_x - x;
        }
        if self.flip_y {
            y = max_y - y;
        }

        TouchPoint { x, y }
    }

    /// Decodes an 8-byte contact record from [`REG_FIRST_POINT`] into logical
    /// display coordinates clamped to `0..width` and `0..height`.
    pub const fn decode_point(&self, record: &[u8; 8]) -> TouchPoint {
        self.map_raw(self.raw_point(record))
    }
}

/// Phase within [`Gt911::poll`] where an I2C transport error occurred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollErrorPhase {
    StatusRead,
    PointRead,
    StatusClear,
}

/// Transport error returned by [`Gt911::poll`], tagged with the failing phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollError<E> {
    pub phase: PollErrorPhase,
    pub error: E,
}

impl<E> PollError<E> {
    pub const fn new(phase: PollErrorPhase, error: E) -> Self {
        Self { phase, error }
    }
}

/// Async driver for the GT911 capacitive touch controller.
pub struct Gt911<I> {
    i2c: I,
    addr: u8,
    transform: TouchTransform,
}

impl<I> Gt911<I> {
    /// Creates a driver targeting [`PRIMARY_ADDR`] with `transform`.
    pub const fn new(i2c: I, transform: TouchTransform) -> Self {
        Self::with_addr(i2c, PRIMARY_ADDR, transform)
    }

    /// Creates a driver targeting a specific 7-bit I2C address and `transform`.
    pub const fn with_addr(i2c: I, addr: u8, transform: TouchTransform) -> Self {
        Self {
            i2c,
            addr,
            transform,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn addr(&self) -> u8 {
        self.addr
    }
}

impl<I: I2c> Gt911<I> {
    /// Probes whether the controller acknowledges a read of [`REG_STATUS`] at
    /// `self.addr`. Returns `Ok(false)` on address/data NACK and propagates
    /// other bus errors.
    pub async fn probe(&mut self) -> Result<bool, I::Error> {
        let mut status = [0u8; 1];
        match self
            .i2c
            .write_read(self.addr, &REG_STATUS.to_be_bytes(), &mut status)
            .await
        {
            Ok(()) => Ok(true),
            Err(err) if matches!(err.kind(), ErrorKind::NoAcknowledge(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Reads the product ID, the firmware version and the configured extent.
    pub async fn read_identity(&mut self) -> Result<Identity, I::Error> {
        let mut block = [0u8; 10];
        self.i2c
            .write_read(self.addr, &REG_IDENTITY.to_be_bytes(), &mut block)
            .await?;
        let [i0, i1, i2, i3, fw_lo, fw_hi, x_lo, x_hi, y_lo, y_hi] = block;
        Ok(Identity {
            product_id: [i0, i1, i2, i3],
            firmware: u16::from_le_bytes([fw_lo, fw_hi]),
            extent: TouchExtent {
                x: u16::from_le_bytes([x_lo, x_hi]),
                y: u16::from_le_bytes([y_lo, y_hi]),
            },
        })
    }

    /// Drops the frame that the status register holds, if any.
    pub async fn clear_status(&mut self) -> Result<(), I::Error> {
        let [high, low] = REG_STATUS.to_be_bytes();
        self.i2c.write(self.addr, &[high, low, 0x00]).await
    }

    /// Polls [`REG_STATUS`]. When [`STATUS_BUFFER_READY`] is set, reads the
    /// primary point from [`REG_FIRST_POINT`] if `count > 0`, clears
    /// [`REG_STATUS`] to `0`, and returns the decoded [`TouchSample`].
    ///
    /// If reading [`REG_FIRST_POINT`] fails, returns the [`PollError`] without
    /// clearing [`REG_STATUS`] so the pending frame is not lost.
    pub async fn poll(&mut self) -> Result<Option<TouchSample>, PollError<I::Error>> {
        let status_reg = REG_STATUS.to_be_bytes();
        let mut status_buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &status_reg, &mut status_buf)
            .await
            .map_err(|error| PollError::new(PollErrorPhase::StatusRead, error))?;
        let status = status_buf[0];

        if (status & STATUS_BUFFER_READY) == 0 {
            return Ok(None);
        }

        let home_key = (status & STATUS_HAVE_KEY) != 0;
        let count = status & 0x0F;
        let (track_id, point, raw_point) = if count > 0 {
            let mut record = [0u8; 8];
            let point_reg = self.transform.first_point_reg().to_be_bytes();
            self.i2c
                .write_read(self.addr, &point_reg, &mut record)
                .await
                .map_err(|error| PollError::new(PollErrorPhase::PointRead, error))?;
            let raw = self.transform.raw_point(&record);
            (
                self.transform.track_id(&record),
                Some(self.transform.map_raw(raw)),
                Some(raw),
            )
        } else {
            (None, None, None)
        };

        self.clear_status()
            .await
            .map_err(|error| PollError::new(PollErrorPhase::StatusClear, error))?;

        Ok(Some(TouchSample {
            count,
            track_id,
            home_key,
            point,
            raw_point,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{block_on, I2cExpectation, MockI2cError, ScriptedI2c};
    use embedded_hal_async::i2c::{ErrorKind, NoAcknowledgeSource};
    use std::vec;

    fn make_record(coords_at_byte0: bool, raw_x: u16, raw_y: u16) -> [u8; 8] {
        let [xl, xh] = raw_x.to_le_bytes();
        let [yl, yh] = raw_y.to_le_bytes();
        if coords_at_byte0 {
            [xl, xh, yl, yh, 0x20, 0x00, 0x00, 0x00]
        } else {
            [0x03, xl, xh, yl, yh, 0x20, 0x00, 0x00]
        }
    }

    #[test]
    fn decodes_points_with_coords_at_byte0_true_and_false() {
        let byte0_rec = make_record(true, 120, 350);
        let t_byte0 = TouchTransform {
            width: 800,
            height: 480,
            swap_xy: false,
            flip_x: false,
            flip_y: false,
            coords_at_byte0: true,
        };
        assert_eq!(
            t_byte0.decode_point(&byte0_rec),
            TouchPoint { x: 120, y: 350 }
        );

        let std_rec = make_record(false, 640, 200);
        let t_std = TouchTransform {
            coords_at_byte0: false,
            flip_x: true,
            ..t_byte0
        };
        assert_eq!(
            t_std.decode_point(&std_rec),
            TouchPoint {
                x: 799 - 640,
                y: 200
            }
        );
    }

    #[test]
    fn maps_all_four_corners_of_x4_pro_landscape() {
        let t = TouchTransform::X4_PRO_LANDSCAPE;
        // Portrait sensor (0..480 x 0..800) mapped with swap_xy + flip_y to 800x480:
        // (0, 0) -> bottom-left (0, 479)
        assert_eq!(
            t.decode_point(&make_record(true, 0, 0)),
            TouchPoint { x: 0, y: 479 }
        );
        // (479, 0) -> top-left (0, 0)
        assert_eq!(
            t.decode_point(&make_record(true, 479, 0)),
            TouchPoint { x: 0, y: 0 }
        );
        // (0, 799) -> bottom-right (799, 479)
        assert_eq!(
            t.decode_point(&make_record(true, 0, 799)),
            TouchPoint { x: 799, y: 479 }
        );
        // (479, 799) -> top-right (799, 0)
        assert_eq!(
            t.decode_point(&make_record(true, 479, 799)),
            TouchPoint { x: 799, y: 0 }
        );
        // Out-of-bounds raw coordinates clamp cleanly before flipping.
        assert_eq!(
            t.decode_point(&make_record(true, 480, 800)),
            TouchPoint { x: 799, y: 0 }
        );
    }

    #[test]
    fn maps_all_four_corners_of_every_sticky_transform() {
        use TouchTransform as T;
        // The raw corners, in the order of the mapped ones below.
        let raw = [(0, 0), (479, 0), (0, 799), (479, 799)];
        for (transform, mapped) in [
            (T::STICKY_PANEL, [(0, 479), (0, 0), (799, 479), (799, 0)]),
            (
                T::STICKY_LANDSCAPE_BOTTOM,
                [(0, 0), (0, 479), (799, 0), (799, 479)],
            ),
            (
                T::STICKY_LANDSCAPE_TOP,
                [(799, 479), (799, 0), (0, 479), (0, 0)],
            ),
            (T::STICKY_PORTRAIT, [(0, 799), (479, 799), (0, 0), (479, 0)]),
        ] {
            assert_eq!(transform.first_point_reg(), REG_STANDARD_FIRST_POINT);
            for ((raw_x, raw_y), (x, y)) in raw.into_iter().zip(mapped) {
                assert_eq!(
                    transform.decode_point(&make_record(false, raw_x, raw_y)),
                    TouchPoint { x, y },
                    "{transform:?} raw ({raw_x}, {raw_y})"
                );
            }
            // One past the end lands on the last corner.
            assert_eq!(
                transform.decode_point(&make_record(false, 480, 800)),
                transform.decode_point(&make_record(false, 479, 799)),
            );
        }
    }

    #[test]
    fn clear_status_writes_zero_and_passes_a_failure_on() {
        let bus_err = MockI2cError(ErrorKind::Bus);
        let clear = |result| I2cExpectation::Write {
            addr: ALT_ADDR,
            data: vec![0x81, 0x4E, 0x00],
            result,
        };
        let mut gt = Gt911::with_addr(
            ScriptedI2c::new([clear(Ok(())), clear(Err(bus_err))]),
            ALT_ADDR,
            TouchTransform::STICKY_PANEL,
        );
        assert_eq!(block_on(gt.clear_status()), Ok(()));
        assert_eq!(block_on(gt.clear_status()), Err(bus_err));
        gt.i2c.assert_exhausted();
    }

    #[test]
    fn identity_decodes_the_register_block() {
        let bus_err = MockI2cError(ErrorKind::Bus);
        let read = |read| I2cExpectation::WriteRead {
            addr: ALT_ADDR,
            write: vec![0x81, 0x40],
            read,
        };
        let mut gt = Gt911::with_addr(
            ScriptedI2c::new([
                read(Ok(vec![
                    b'9', b'1', b'1', 0, 0x60, 0x10, 0xE0, 0x01, 0x20, 0x03,
                ])),
                read(Ok(vec![0xFF; 10])),
                read(Err(bus_err)),
            ]),
            ALT_ADDR,
            TouchTransform::STICKY_PANEL,
        );
        let id = block_on(gt.read_identity()).unwrap();
        assert_eq!(id.product(), "911");
        assert!(id.is_gt911());
        for product_id in [*b"928\0", *b"9110", [0; 4]] {
            assert!(!Identity { product_id, ..id }.is_gt911());
        }
        assert_eq!(id.firmware, 0x1060);
        assert_eq!(id.extent, TouchTransform::STICKY_EXTENT);
        assert!(id.extent.is_plausible());

        let floating = block_on(gt.read_identity()).unwrap();
        assert_eq!(floating.product(), "?");
        assert!(!floating.is_gt911());
        assert!(!floating.extent.is_plausible());
        assert!(!TouchExtent { x: 0, y: 0 }.is_plausible());
        assert!(!TouchExtent { x: 1, y: 800 }.is_plausible());
        assert!(!TouchExtent { x: 480, y: 1 }.is_plausible());
        assert!(TouchExtent { x: 2, y: 2 }.is_plausible());

        assert_eq!(block_on(gt.read_identity()), Err(bus_err));
        gt.i2c.assert_exhausted();
    }

    #[test]
    fn rescale_keeps_the_ends_of_both_axes() {
        let sensor = TouchTransform::STICKY_EXTENT;
        let point = TouchPoint { x: 123, y: 456 };
        assert_eq!(sensor.rescale(point, sensor), point);
        for (raw, kept) in [((479, 799), (479, 799)), ((480, 800), (479, 799))] {
            assert_eq!(
                sensor.rescale(TouchPoint { x: raw.0, y: raw.1 }, sensor),
                TouchPoint {
                    x: kept.0,
                    y: kept.1
                }
            );
        }

        // An axis too short to have two ends has nothing to scale.
        for short in [0, 1] {
            let flat = TouchExtent { x: short, y: 800 };
            assert_eq!(flat.rescale(point, sensor), TouchPoint { x: 0, y: 456 });
            assert_eq!(sensor.rescale(point, flat), TouchPoint { x: 0, y: 456 });
        }

        let wide = TouchExtent { x: 1024, y: 600 };
        for (raw, scaled) in [
            ((0, 0), (0, 0)),
            ((1023, 599), (479, 799)),
            // A point past the end stays on the end.
            ((1024, 600), (479, 799)),
            ((512, 300), (240, 400)),
        ] {
            assert_eq!(
                wide.rescale(TouchPoint { x: raw.0, y: raw.1 }, sensor),
                TouchPoint {
                    x: scaled.0,
                    y: scaled.1
                }
            );
        }
    }

    #[test]
    fn probe_reports_ack_nack_and_bus_errors() {
        let nack = MockI2cError(ErrorKind::NoAcknowledge(NoAcknowledgeSource::Address));
        let bus = MockI2cError(ErrorKind::Bus);

        let mut gt = Gt911::new(
            ScriptedI2c::new([
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![0x00]),
                },
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Err(nack),
                },
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Err(bus),
                },
            ]),
            TouchTransform::X4_PRO_LANDSCAPE,
        );
        assert_eq!(gt.addr(), PRIMARY_ADDR);
        assert_eq!(block_on(gt.probe()), Ok(true));
        assert_eq!(block_on(gt.probe()), Ok(false));
        assert_eq!(block_on(gt.probe()), Err(bus));
        gt.i2c.assert_exhausted();

        let alt = Gt911::with_addr(
            ScriptedI2c::new([I2cExpectation::WriteRead {
                addr: ALT_ADDR,
                write: vec![0x81, 0x4E],
                read: Ok(vec![0x00]),
            }]),
            ALT_ADDR,
            TouchTransform::X4_PRO_LANDSCAPE,
        );
        assert_eq!(alt.addr(), ALT_ADDR);
        let mut alt = alt;
        assert_eq!(block_on(alt.probe()), Ok(true));
        alt.i2c.assert_exhausted();
    }

    #[test]
    fn poll_handles_not_ready_home_key_touch_and_status_clearing() {
        let point_record = make_record(true, 479, 799); // maps to (799, 0)

        let mut gt = Gt911::new(
            ScriptedI2c::new([
                // 1. Buffer not ready (even if bit 4 set): returns None, no clear write.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_HAVE_KEY]),
                },
                // 2. Buffer ready + Home key only (count == 0): no point read, clears status.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_BUFFER_READY | STATUS_HAVE_KEY]),
                },
                I2cExpectation::Write {
                    addr: PRIMARY_ADDR,
                    data: vec![0x81, 0x4E, 0x00],
                    result: Ok(()),
                },
                // 3. Buffer ready + release (count == 0, no key): clears status.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_BUFFER_READY]),
                },
                I2cExpectation::Write {
                    addr: PRIMARY_ADDR,
                    data: vec![0x81, 0x4E, 0x00],
                    result: Ok(()),
                },
                // 4. Buffer ready + 1 contact + Home key: reads point, decodes, clears status.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_BUFFER_READY | STATUS_HAVE_KEY | 0x01]),
                },
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x50],
                    read: Ok(point_record.to_vec()),
                },
                I2cExpectation::Write {
                    addr: PRIMARY_ADDR,
                    data: vec![0x81, 0x4E, 0x00],
                    result: Ok(()),
                },
            ]),
            TouchTransform::X4_PRO_LANDSCAPE,
        );

        assert_eq!(block_on(gt.poll()), Ok(None));
        assert_eq!(
            block_on(gt.poll()),
            Ok(Some(TouchSample {
                count: 0,
                track_id: None,
                home_key: true,
                point: None,
                raw_point: None,
            }))
        );
        assert_eq!(
            block_on(gt.poll()),
            Ok(Some(TouchSample {
                count: 0,
                track_id: None,
                home_key: false,
                point: None,
                raw_point: None,
            }))
        );
        assert_eq!(
            block_on(gt.poll()),
            Ok(Some(TouchSample {
                count: 1,
                track_id: None,
                home_key: true,
                point: Some(TouchPoint { x: 799, y: 0 }),
                raw_point: Some(TouchPoint { x: 479, y: 799 }),
            }))
        );
        gt.i2c.assert_exhausted();
    }

    #[test]
    fn poll_leaves_status_intact_if_point_read_fails() {
        let bus_err = MockI2cError(ErrorKind::Bus);
        let mut gt = Gt911::new(
            ScriptedI2c::new([
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_BUFFER_READY | 0x01]),
                },
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x50],
                    read: Err(bus_err),
                },
            ]),
            TouchTransform::X4_PRO_LANDSCAPE,
        );
        assert_eq!(
            block_on(gt.poll()),
            Err(PollError::new(PollErrorPhase::PointRead, bus_err))
        );
        gt.i2c.assert_exhausted();
    }

    #[test]
    fn poll_tags_status_read_point_retry_and_status_clear_errors() {
        let bus_err = MockI2cError(ErrorKind::Bus);
        let nak_err = MockI2cError(ErrorKind::NoAcknowledge(NoAcknowledgeSource::Data));
        let point_record = make_record(true, 120, 350);
        let mut gt = Gt911::new(
            ScriptedI2c::new([
                // 1. StatusRead fails before checking buffer ready.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Err(bus_err),
                },
                // 2. Retry finds ready status, fails on PointRead without clearing 0x814E.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_BUFFER_READY | 0x01]),
                },
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x50],
                    read: Err(nak_err),
                },
                // 3. Successful retry reads same retained point and clears status.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_BUFFER_READY | 0x01]),
                },
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x50],
                    read: Ok(point_record.to_vec()),
                },
                I2cExpectation::Write {
                    addr: PRIMARY_ADDR,
                    data: vec![0x81, 0x4E, 0x00],
                    result: Ok(()),
                },
                // 4. Subsequent poll sees StatusClear error after point read.
                I2cExpectation::WriteRead {
                    addr: PRIMARY_ADDR,
                    write: vec![0x81, 0x4E],
                    read: Ok(vec![STATUS_BUFFER_READY]),
                },
                I2cExpectation::Write {
                    addr: PRIMARY_ADDR,
                    data: vec![0x81, 0x4E, 0x00],
                    result: Err(bus_err),
                },
            ]),
            TouchTransform::X4_PRO_LANDSCAPE,
        );

        let err1 = block_on(gt.poll()).unwrap_err();
        assert_eq!(err1, PollError::new(PollErrorPhase::StatusRead, bus_err));

        let err2 = block_on(gt.poll()).unwrap_err();
        assert_eq!(err2, PollError::new(PollErrorPhase::PointRead, nak_err));

        let sample = block_on(gt.poll()).unwrap().unwrap();
        assert_eq!(sample.raw_point, Some(TouchPoint { x: 120, y: 350 }));

        let err3 = block_on(gt.poll()).unwrap_err();
        assert_eq!(err3, PollError::new(PollErrorPhase::StatusClear, bus_err));

        gt.i2c.assert_exhausted();
    }

    #[test]
    fn home_key_press_is_observable_before_tap_classification() {
        let mut key = HomeKeyTracker::with_window_ms(350);
        assert!(!key.is_pressed());
        assert!(!key.begins_press(false));
        assert!(key.begins_press(true));
        assert_eq!(key.update(true, 100), HomeKeyEvent::None);
        assert!(key.is_pressed());
        assert!(!key.begins_press(true));
        assert_eq!(key.update(false, 140), HomeKeyEvent::None);
        assert!(!key.is_pressed());

        // While a single tap is pending (and no Back action has emitted),
        // the original press was already observable; a second is distinct.
        assert!(!key.begins_press(false));
        assert!(key.begins_press(true));
        assert_eq!(key.update(true, 220), HomeKeyEvent::None);
        assert!(key.is_pressed());
        assert!(!key.begins_press(true));
        assert_eq!(key.update(false, 250), HomeKeyEvent::DoubleTap);
        assert!(!key.is_pressed());

        // The same rule applies even if the second press is too late to
        // classify as a double tap.
        assert!(key.begins_press(true));
        assert_eq!(key.update(true, 1000), HomeKeyEvent::None);
        assert!(key.is_pressed());
        assert_eq!(key.update(false, 1020), HomeKeyEvent::None);
        assert!(!key.is_pressed());
        assert!(key.begins_press(true));
        assert_eq!(key.update(true, 1400), HomeKeyEvent::SingleTap);
        assert!(key.is_pressed());
        assert_eq!(key.update(false, 1440), HomeKeyEvent::None);
        assert!(!key.is_pressed());
        assert_eq!(key.tick(1800), HomeKeyEvent::SingleTap);
        assert!(!key.is_pressed());
    }

    /// The page can change between a press and the moment its tap is known.
    #[test]
    fn an_ignored_home_press_gives_no_single_tap() {
        let press = |key: &mut HomeKeyTracker, at, ignored| {
            let event = key.update(true, at);
            if ignored {
                key.ignore_press();
            }
            assert_eq!(key.update(false, at + 40), HomeKeyEvent::None);
            event
        };

        // However the wait ends, and only for that press.
        let mut key = HomeKeyTracker::with_window_ms(350);
        press(&mut key, 0, true);
        assert_eq!(key.tick(390), HomeKeyEvent::None);
        press(&mut key, 1000, true);
        assert_eq!(key.update(false, 1390), HomeKeyEvent::None);
        press(&mut key, 2000, true);
        assert!(!key.flush_pending());
        press(&mut key, 3000, false);
        assert_eq!(key.tick(3390), HomeKeyEvent::SingleTap);

        // A press that ends the wait of the one before it.
        press(&mut key, 4000, false);
        assert_eq!(press(&mut key, 4400, true), HomeKeyEvent::SingleTap);
        assert_eq!(press(&mut key, 4800, false), HomeKeyEvent::None);
        assert_eq!(key.tick(5190), HomeKeyEvent::SingleTap);

        // A double tap still counts.
        press(&mut key, 6000, true);
        assert_eq!(key.update(true, 6100), HomeKeyEvent::None);
        key.ignore_press();
        assert_eq!(key.update(false, 6140), HomeKeyEvent::DoubleTap);
        press(&mut key, 7000, false);
        assert_eq!(key.tick(7390), HomeKeyEvent::SingleTap);
    }

    #[test]
    fn home_key_tracker_distinguishes_single_and_double_tap() {
        let mut tracker = HomeKeyTracker::with_window_ms(350);

        // Single tap: press + release stays silent until the 350 ms window elapses.
        assert_eq!(tracker.update(true, 100), HomeKeyEvent::None);
        assert_eq!(tracker.update(false, 140), HomeKeyEvent::None);
        assert_eq!(tracker.tick(489), HomeKeyEvent::None);
        assert_eq!(tracker.tick(490), HomeKeyEvent::SingleTap);
        assert_eq!(tracker.tick(600), HomeKeyEvent::None);

        // Quick double tap: even if the second press is held past the window,
        // release emits DoubleTap and never SingleTap.
        assert_eq!(tracker.update(true, 1000), HomeKeyEvent::None);
        assert_eq!(tracker.update(false, 1050), HomeKeyEvent::None);
        assert_eq!(tracker.update(true, 1200), HomeKeyEvent::None);
        assert_eq!(tracker.tick(1500), HomeKeyEvent::None);
        assert_eq!(tracker.update(false, 1550), HomeKeyEvent::DoubleTap);
        assert_eq!(tracker.tick(2000), HomeKeyEvent::None);

        // Slow second press after window expiry flushes SingleTap and arms a new FirstDown.
        assert_eq!(tracker.update(true, 3000), HomeKeyEvent::None);
        assert_eq!(tracker.update(false, 3020), HomeKeyEvent::None);
        assert_eq!(tracker.update(true, 3400), HomeKeyEvent::SingleTap);
        assert_eq!(tracker.update(false, 3440), HomeKeyEvent::None);
        assert_eq!(tracker.tick(3790), HomeKeyEvent::SingleTap);

        // flush_pending resolves WaitingSecond immediately, and ignores FirstDown.
        assert_eq!(tracker.update(true, 4000), HomeKeyEvent::None);
        assert!(!tracker.flush_pending());
        assert_eq!(tracker.update(false, 4030), HomeKeyEvent::None);
        assert!(tracker.flush_pending());
        assert!(!tracker.flush_pending());

        // Wraparound across u32::MAX preserves double-tap detection and expiry.
        assert_eq!(tracker.update(true, u32::MAX - 200), HomeKeyEvent::None);
        assert_eq!(tracker.update(false, u32::MAX - 100), HomeKeyEvent::None);
        assert_eq!(tracker.tick(248), HomeKeyEvent::None);
        assert_eq!(tracker.tick(249), HomeKeyEvent::SingleTap);
    }

    #[test]
    fn poll_reads_standard_point_register_and_decodes_coordinates() {
        let transform = TouchTransform {
            width: 800,
            height: 480,
            swap_xy: false,
            flip_x: false,
            flip_y: false,
            coords_at_byte0: false,
        };
        assert_eq!(transform.first_point_reg(), REG_STANDARD_FIRST_POINT);

        // Standard layout starts at 0x814F: [track_id, x_lo, x_hi, y_lo, y_hi, ...].
        let status_reg = REG_STATUS.to_be_bytes().to_vec();
        let point_reg = REG_STANDARD_FIRST_POINT.to_be_bytes().to_vec();
        let x: u16 = 120;
        let y: u16 = 350;
        let record = vec![
            0x03,
            x.to_le_bytes()[0],
            x.to_le_bytes()[1],
            y.to_le_bytes()[0],
            y.to_le_bytes()[1],
            0x20,
            0x00,
            0x00,
        ];
        let mut clear_cmd = status_reg.clone();
        clear_cmd.push(0x00);

        let i2c = ScriptedI2c::new([
            I2cExpectation::WriteRead {
                addr: PRIMARY_ADDR,
                write: status_reg,
                read: Ok(vec![STATUS_BUFFER_READY | 1]),
            },
            I2cExpectation::WriteRead {
                addr: PRIMARY_ADDR,
                write: point_reg,
                read: Ok(record),
            },
            I2cExpectation::Write {
                addr: PRIMARY_ADDR,
                data: clear_cmd,
                result: Ok(()),
            },
        ]);
        let mut touch = Gt911::new(i2c, transform);
        let sample = block_on(touch.poll()).unwrap().unwrap();
        assert_eq!(sample.track_id, Some(3));
        assert_eq!(sample.raw_point, Some(TouchPoint { x: 120, y: 350 }));
        assert_eq!(sample.point, Some(TouchPoint { x: 120, y: 350 }));
        touch.i2c.assert_exhausted();
    }
}
