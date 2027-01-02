//! Pure single-contact touch gesture recognition shared by firmware and emulators.
//!
//! Recognizes taps, stationary long-presses, directional swipes, and optional
//! vertical outer-edge slides using explicit `u32` monotonic millisecond
//! timestamps with wrap-safe elapsed arithmetic.

pub use display::Rect;

/// Logical display coordinates of a touch contact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchPoint {
    pub x: u16,
    pub y: u16,
}

impl TouchPoint {
    pub const fn new(x: u16, y: u16) -> Self {
        Self { x, y }
    }
}

/// Thresholds and capabilities controlling gesture classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GestureConfig {
    /// Maximum drift along either axis from touch-down to remain eligible as a
    /// tap or hold.
    pub tap_drift_max_px: u16,
    /// Minimum displacement along either axis to classify release as a swipe.
    pub swipe_min_px: u16,
    /// Width in logical pixels of the left/right outer strips eligible for
    /// vertical edge slides.
    pub edge_strip_px: u16,
    /// Minimum vertical displacement to claim an outer-edge slide.
    pub edge_slide_min_px: u16,
    /// Strict vertical dominance ratio required to claim an edge slide
    /// (`|dy| > edge_slide_vertical_ratio * |dx|`).
    pub edge_slide_vertical_ratio: u16,
    /// Duration (ms) a stationary contact inside `target_bounds` must stay
    /// held to emit [`GestureEvent::LongPress`]. Must be `<= MAX_TIMING_THRESHOLD_MS`.
    pub long_press_ms: u32,
    /// Maximum stationary duration (ms) without fresh reports before a contact
    /// times out and cancels. Must be `<= MAX_TIMING_THRESHOLD_MS`.
    pub max_stationary_hold_ms: u32,
    /// Whether outer-edge vertical slides are enabled on the current surface.
    pub edge_slide_enabled: bool,
}

/// Maximum valid timing threshold (`< 2^31` ms) reachable by [`elapsed_ms`].
pub const MAX_TIMING_THRESHOLD_MS: u32 = 0x7FFF_FFFF;

/// Validation error returned when installing an invalid [`GestureConfig`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureConfigError {
    /// `long_press_ms` exceeds [`MAX_TIMING_THRESHOLD_MS`].
    LongPressOutOfRange,
    /// `max_stationary_hold_ms` exceeds [`MAX_TIMING_THRESHOLD_MS`].
    StationaryHoldOutOfRange,
}

impl GestureConfig {
    pub const DEFAULT: Self = Self {
        tap_drift_max_px: 16,
        swipe_min_px: 60,
        edge_strip_px: 56,
        edge_slide_min_px: 24,
        edge_slide_vertical_ratio: 2,
        long_press_ms: 450,
        max_stationary_hold_ms: 8_000,
        edge_slide_enabled: false,
    };

    /// Validates that timing thresholds stay within `<= MAX_TIMING_THRESHOLD_MS`
    /// (`< 2^31` ms) so [`elapsed_ms`] can reach them across clock wraparound.
    pub const fn validate(&self) -> Result<(), GestureConfigError> {
        if self.long_press_ms > MAX_TIMING_THRESHOLD_MS {
            return Err(GestureConfigError::LongPressOutOfRange);
        }
        if self.max_stationary_hold_ms > MAX_TIMING_THRESHOLD_MS {
            return Err(GestureConfigError::StationaryHoldOutOfRange);
        }
        Ok(())
    }
}

impl Default for GestureConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Cardinal direction of a recognized swipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwipeDirection {
    Left,
    Right,
    Up,
    Down,
}

/// The control a light slide started on. `Left` and `Right` are the outer
/// edge strips of a bare page. The two tracks are the reader hub's rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeSide {
    Left,
    Right,
    BrightnessTrack,
    WarmthTrack,
}

impl EdgeSide {
    /// Whether the slide is on a hub track. A track reports where the finger
    /// is along it, and an edge strip reports how far the finger has moved.
    pub const fn is_track(self) -> bool {
        matches!(self, Self::BrightnessTrack | Self::WarmthTrack)
    }

    /// Whether the slide sets warmth. The other controls set brightness.
    pub const fn drives_warmth(self) -> bool {
        matches!(self, Self::Right | Self::WarmthTrack)
    }
}

/// How far a light track's rule sits inside each end of its touch bounds.
/// A finger anywhere in that margin is on the end value.
pub const LIGHT_TRACK_INSET_PX: u16 = 12;

/// The touch bounds of the hub's two light tracks, in frame coordinates.
/// An empty rectangle means that track is not drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LightTracks {
    pub brightness: Rect,
    pub warmth: Rect,
}

impl LightTracks {
    pub const NONE: Self = Self {
        brightness: Rect::new(0, 0, 0, 0),
        warmth: Rect::new(0, 0, 0, 0),
    };

    /// The track under `point`, if one is drawn there.
    pub fn at(&self, point: TouchPoint) -> Option<(EdgeSide, Rect)> {
        if self.brightness.contains(point.x, point.y) {
            Some((EdgeSide::BrightnessTrack, self.brightness))
        } else if self.warmth.contains(point.x, point.y) {
            Some((EdgeSide::WarmthTrack, self.warmth))
        } else {
            None
        }
    }
}

impl Default for LightTracks {
    fn default() -> Self {
        Self::NONE
    }
}

/// Where `x` falls along a track's rule, from 0 at its left end to 1000 at
/// its right. A point past either end reads as that end.
pub const fn light_track_permille(bounds: Rect, x: u16) -> u16 {
    let inset = if bounds.w > LIGHT_TRACK_INSET_PX * 2 {
        LIGHT_TRACK_INSET_PX
    } else {
        0
    };
    let left = bounds.x + inset;
    let span = bounds.w - inset * 2;
    if span <= 1 || x <= left {
        return 0;
    }
    let along = (x - left) as u32;
    let last = (span - 1) as u32;
    if along >= last {
        1000
    } else {
        ((along * 1000 + last / 2) / last) as u16
    }
}

/// Why an active contact was canceled without completing a tap, hold, or swipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    Canceled,
    StationaryTimeout,
    TransportError,
    UnrecognizedMotion,
    ConflictingContact,
}

/// How an active edge slide concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeSlideEndReason {
    Released,
    Canceled(CancelReason),
}

/// Identity carried by a contact from `down` through gesture resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContactIdentity {
    pub id: u32,
    pub frame_epoch: u32,
}

/// Lifecycle phase of [`TouchRecognizer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecognizerPhase {
    Idle,
    Tracking,
    Sliding(EdgeSide),
    Consumed,
    Stale,
}

/// Outcome emitted by [`TouchRecognizer`] state transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureEvent {
    Tap {
        contact: ContactIdentity,
        start: TouchPoint,
        end: TouchPoint,
    },
    LongPress {
        contact: ContactIdentity,
        start: TouchPoint,
        current: TouchPoint,
    },
    Swipe {
        contact: ContactIdentity,
        direction: SwipeDirection,
        start: TouchPoint,
        end: TouchPoint,
    },
    /// A light slide has been claimed. `total_dy` is the vertical travel
    /// on an edge strip, and the position in permille on a hub track.
    EdgeSlideStart {
        contact: ContactIdentity,
        side: EdgeSide,
        start: TouchPoint,
        current: TouchPoint,
        total_dy: i16,
    },
    EdgeSlideUpdate {
        contact: ContactIdentity,
        side: EdgeSide,
        start: TouchPoint,
        current: TouchPoint,
        delta_y: i16,
        total_dy: i16,
    },
    EdgeSlideEnd {
        contact: ContactIdentity,
        side: EdgeSide,
        start: TouchPoint,
        end: TouchPoint,
        total_dy: i16,
        reason: EdgeSlideEndReason,
    },
    Canceled {
        contact: ContactIdentity,
        reason: CancelReason,
    },
}

impl GestureEvent {
    pub const fn contact(&self) -> ContactIdentity {
        match *self {
            Self::Tap { contact, .. }
            | Self::LongPress { contact, .. }
            | Self::Swipe { contact, .. }
            | Self::EdgeSlideStart { contact, .. }
            | Self::EdgeSlideUpdate { contact, .. }
            | Self::EdgeSlideEnd { contact, .. }
            | Self::Canceled { contact, .. } => contact,
        }
    }
}

/// Wrap-safe elapsed milliseconds between `since_ms` and `now_ms`.
///
/// Differences `< 2^31` are treated as forward elapsed time; backward jitter
/// saturates to `0`.
pub const fn elapsed_ms(now_ms: u32, since_ms: u32) -> u32 {
    let delta = now_ms.wrapping_sub(since_ms);
    if delta < 0x8000_0000 {
        delta
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveContact {
    contact: ContactIdentity,
    config: GestureConfig,
    start: TouchPoint,
    last: TouchPoint,
    down_ms: u32,
    last_report_ms: u32,
    hold_target: Option<Rect>,
    hold_armed: bool,
    exceeded_tap_drift: bool,
    edge_side: Option<EdgeSide>,
    /// The hub track the contact landed on. Such a contact sets the light
    /// and is not read as a swipe or a hold.
    light_track: Option<(EdgeSide, Rect)>,
}

impl ActiveContact {
    /// What a slide on `side` reports at `point`: the position along a
    /// track, or the vertical travel from the touch-down on an edge strip.
    fn slide_travel(&self, side: EdgeSide, point: TouchPoint) -> i16 {
        match self.light_track {
            Some((track, bounds)) if track == side => light_track_permille(bounds, point.x) as i16,
            _ => clamp_i16(i32::from(point.y) - i32::from(self.start.y)),
        }
    }
}

/// Single-contact gesture recognizer with stationary hold ticking, edge-slide
/// arbitration, and fail-closed stale contact suppression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchRecognizer {
    config: GestureConfig,
    light_tracks: LightTracks,
    phase: RecognizerPhase,
    contact: Option<ActiveContact>,
    next_contact_id: u32,
}

impl Default for TouchRecognizer {
    fn default() -> Self {
        Self::new()
    }
}

impl TouchRecognizer {
    pub const fn new() -> Self {
        Self {
            config: GestureConfig::DEFAULT,
            light_tracks: LightTracks::NONE,
            phase: RecognizerPhase::Idle,
            contact: None,
            next_contact_id: 0,
        }
    }

    pub const fn with_config(config: GestureConfig) -> Result<Self, GestureConfigError> {
        if let Err(err) = config.validate() {
            return Err(err);
        }
        Ok(Self {
            config,
            light_tracks: LightTracks::NONE,
            phase: RecognizerPhase::Idle,
            contact: None,
            next_contact_id: 0,
        })
    }

    pub const fn config(&self) -> GestureConfig {
        self.config
    }

    pub fn set_config(&mut self, config: GestureConfig) -> Result<(), GestureConfigError> {
        config.validate()?;
        self.config = config;
        Ok(())
    }

    /// Enables or disables outer-edge vertical slide recognition for subsequent
    /// contacts while preserving all other thresholds.
    pub fn set_edge_slide_enabled(&mut self, enabled: bool) {
        self.config.edge_slide_enabled = enabled;
    }

    /// Sets the light tracks drawn on the current surface, for the contacts
    /// that follow. A contact already down keeps the track it landed on.
    pub fn set_light_tracks(&mut self, tracks: LightTracks) {
        self.light_tracks = tracks;
    }

    /// Disarms any armed long-press on the active contact without canceling
    /// ongoing move/swipe/release tracking.
    pub fn disarm_hold(&mut self) {
        if let Some(c) = self.contact.as_mut() {
            c.hold_armed = false;
        }
    }

    pub const fn phase(&self) -> RecognizerPhase {
        self.phase
    }

    pub const fn is_idle(&self) -> bool {
        matches!(self.phase, RecognizerPhase::Idle)
    }

    pub const fn is_active(&self) -> bool {
        matches!(
            self.phase,
            RecognizerPhase::Tracking | RecognizerPhase::Sliding(_)
        )
    }

    pub const fn is_consumed(&self) -> bool {
        matches!(self.phase, RecognizerPhase::Consumed)
    }

    pub const fn is_stale(&self) -> bool {
        matches!(self.phase, RecognizerPhase::Stale)
    }

    pub const fn is_suppressed(&self) -> bool {
        matches!(
            self.phase,
            RecognizerPhase::Consumed | RecognizerPhase::Stale
        )
    }

    pub const fn active_contact(&self) -> Option<ContactIdentity> {
        match self.contact {
            Some(c) if self.is_active() => Some(c.contact),
            _ => None,
        }
    }

    pub const fn last_contact_id(&self) -> u32 {
        self.next_contact_id
    }

    /// Marks an idle recognizer as stale when a contact is first observed on an
    /// inactive or transitioning frame, suppressing actions until a clean lift.
    pub fn mark_stale(&mut self) {
        if self.phase == RecognizerPhase::Idle {
            self.phase = RecognizerPhase::Stale;
            self.contact = None;
        }
    }

    /// Begins tracking a new contact on `frame_epoch` at `now_ms`.
    ///
    /// Pass `target_bounds` when the touch-down lands on a hold-capable control;
    /// `None` (or bounds not containing `point`) keeps long-press disarmed.
    pub fn down(
        &mut self,
        point: TouchPoint,
        now_ms: u32,
        frame_epoch: u32,
        frame_width: u16,
        target_bounds: Option<Rect>,
    ) -> Option<GestureEvent> {
        match self.phase {
            RecognizerPhase::Consumed | RecognizerPhase::Stale => None,
            RecognizerPhase::Tracking | RecognizerPhase::Sliding(_) => {
                self.cancel_with(CancelReason::ConflictingContact)
            }
            RecognizerPhase::Idle => {
                let mut id = self.next_contact_id.wrapping_add(1);
                if id == 0 {
                    id = 1;
                }
                self.next_contact_id = id;
                let config = self.config;
                let light_track = self.light_tracks.at(point);
                let hold_target = target_bounds
                    .filter(|rect| light_track.is_none() && rect.contains(point.x, point.y));
                let hold_armed = hold_target.is_some();
                let edge_side = if config.edge_slide_enabled && config.edge_strip_px > 0 {
                    if point.x < config.edge_strip_px {
                        Some(EdgeSide::Left)
                    } else if point.x >= frame_width.saturating_sub(config.edge_strip_px) {
                        Some(EdgeSide::Right)
                    } else {
                        None
                    }
                } else {
                    None
                };
                self.contact = Some(ActiveContact {
                    contact: ContactIdentity { id, frame_epoch },
                    config,
                    start: point,
                    last: point,
                    down_ms: now_ms,
                    last_report_ms: now_ms,
                    hold_target,
                    hold_armed,
                    exceeded_tap_drift: false,
                    edge_side,
                    light_track,
                });
                self.phase = RecognizerPhase::Tracking;
                None
            }
        }
    }

    /// Processes a new contact sample while the finger remains down.
    pub fn move_to(&mut self, point: TouchPoint, now_ms: u32) -> Option<GestureEvent> {
        // Ignore delayed samples before changing either timing or position.
        // Equal timestamps are valid (multiple reports in one millisecond).
        if self
            .contact
            .is_some_and(|c| now_ms.wrapping_sub(c.last_report_ms) >= 0x8000_0000)
        {
            return None;
        }
        let side = match self.phase {
            RecognizerPhase::Tracking => None,
            RecognizerPhase::Sliding(side) => Some(side),
            RecognizerPhase::Consumed => {
                let Some(c) = self.contact.as_mut() else {
                    self.phase = RecognizerPhase::Stale;
                    return None;
                };
                if elapsed_ms(now_ms, c.last_report_ms) >= c.config.max_stationary_hold_ms {
                    self.phase = RecognizerPhase::Stale;
                    self.contact = None;
                } else {
                    c.last = point;
                    c.last_report_ms = now_ms;
                }
                return None;
            }
            RecognizerPhase::Idle | RecognizerPhase::Stale => {
                return None;
            }
        };
        let Some(c) = self.contact.as_mut() else {
            self.phase = RecognizerPhase::Stale;
            return None;
        };

        if elapsed_ms(now_ms, c.last_report_ms) >= c.config.max_stationary_hold_ms {
            return self.cancel_with(CancelReason::StationaryTimeout);
        }

        if let Some(side) = side {
            let total_dy = c.slide_travel(side, point);
            let delta_y = total_dy.saturating_sub(c.slide_travel(side, c.last));
            c.last = point;
            c.last_report_ms = now_ms;
            if delta_y != 0 {
                return Some(GestureEvent::EdgeSlideUpdate {
                    contact: c.contact,
                    side,
                    start: c.start,
                    current: point,
                    delta_y,
                    total_dy,
                });
            }
            return None;
        }

        c.last = point;
        c.last_report_ms = now_ms;

        let dx = i32::from(point.x) - i32::from(c.start.x);
        let dy = i32::from(point.y) - i32::from(c.start.y);
        let adx = dx.unsigned_abs();
        let ady = dy.unsigned_abs();

        let drift_max = u32::from(c.config.tap_drift_max_px);
        if adx > drift_max || ady > drift_max {
            c.exceeded_tap_drift = true;
        }
        if c.hold_armed
            && (c.exceeded_tap_drift
                || !c.hold_target.is_some_and(|r| r.contains(point.x, point.y)))
        {
            c.hold_armed = false;
        }

        if let Some((track, _)) = c.light_track {
            // The light follows the finger once it has moved sideways
            // farther than a tap may drift.
            if adx <= drift_max {
                return None;
            }
            let event = GestureEvent::EdgeSlideStart {
                contact: c.contact,
                side: track,
                start: c.start,
                current: point,
                total_dy: c.slide_travel(track, point),
            };
            self.phase = RecognizerPhase::Sliding(track);
            return Some(event);
        }

        if let Some(edge) = is_qualifying_edge_slide(c, adx, ady) {
            c.hold_armed = false;
            let contact = c.contact;
            let start = c.start;
            self.phase = RecognizerPhase::Sliding(edge);
            return Some(GestureEvent::EdgeSlideStart {
                contact,
                side: edge,
                start,
                current: point,
                total_dy: clamp_i16(dy),
            });
        }

        if c.hold_armed && elapsed_ms(now_ms, c.down_ms) >= c.config.long_press_ms {
            let contact = c.contact;
            let start = c.start;
            self.phase = RecognizerPhase::Consumed;
            return Some(GestureEvent::LongPress {
                contact,
                start,
                current: point,
            });
        }

        None
    }

    /// Advances stationary hold and timeout timers when no new sample arrived
    /// (for example GT911 `Ok(None)` or emulator `requestAnimationFrame` ticks).
    pub fn tick(&mut self, now_ms: u32) -> Option<GestureEvent> {
        match self.phase {
            RecognizerPhase::Idle | RecognizerPhase::Stale => None,
            RecognizerPhase::Consumed => {
                if let Some(c) = self.contact {
                    if elapsed_ms(now_ms, c.last_report_ms) >= c.config.max_stationary_hold_ms {
                        self.phase = RecognizerPhase::Stale;
                        self.contact = None;
                    }
                } else {
                    self.phase = RecognizerPhase::Stale;
                }
                None
            }
            RecognizerPhase::Sliding(_) => {
                let Some(c) = self.contact else {
                    self.phase = RecognizerPhase::Stale;
                    return None;
                };
                if elapsed_ms(now_ms, c.last_report_ms) >= c.config.max_stationary_hold_ms {
                    return self.cancel_with(CancelReason::StationaryTimeout);
                }
                None
            }
            RecognizerPhase::Tracking => {
                let Some(c) = self.contact else {
                    self.phase = RecognizerPhase::Stale;
                    return None;
                };
                if elapsed_ms(now_ms, c.last_report_ms) >= c.config.max_stationary_hold_ms {
                    return self.cancel_with(CancelReason::StationaryTimeout);
                }
                if c.hold_armed && elapsed_ms(now_ms, c.down_ms) >= c.config.long_press_ms {
                    self.phase = RecognizerPhase::Consumed;
                    return Some(GestureEvent::LongPress {
                        contact: c.contact,
                        start: c.start,
                        current: c.last,
                    });
                }
                None
            }
        }
    }

    /// Completes or clears the current contact on lift (`Ok(Some)` with no contact).
    pub fn up(&mut self, point: Option<TouchPoint>, now_ms: u32) -> Option<GestureEvent> {
        let phase = self.phase;
        let contact = self.contact.take();
        self.phase = RecognizerPhase::Idle;

        match phase {
            RecognizerPhase::Idle | RecognizerPhase::Consumed | RecognizerPhase::Stale => None,
            RecognizerPhase::Sliding(side) => {
                let c = contact?;
                let end = point.unwrap_or(c.last);
                if elapsed_ms(now_ms, c.last_report_ms) >= c.config.max_stationary_hold_ms {
                    return Some(GestureEvent::EdgeSlideEnd {
                        contact: c.contact,
                        side,
                        start: c.start,
                        end: c.last,
                        total_dy: c.slide_travel(side, c.last),
                        reason: EdgeSlideEndReason::Canceled(CancelReason::StationaryTimeout),
                    });
                }
                Some(GestureEvent::EdgeSlideEnd {
                    contact: c.contact,
                    side,
                    start: c.start,
                    end,
                    total_dy: c.slide_travel(side, end),
                    reason: EdgeSlideEndReason::Released,
                })
            }
            RecognizerPhase::Tracking => {
                let mut c = contact?;
                if elapsed_ms(now_ms, c.last_report_ms) >= c.config.max_stationary_hold_ms {
                    return Some(GestureEvent::Canceled {
                        contact: c.contact,
                        reason: CancelReason::StationaryTimeout,
                    });
                }
                if let Some(pt) = point {
                    let dx = i32::from(pt.x) - i32::from(c.start.x);
                    let dy = i32::from(pt.y) - i32::from(c.start.y);
                    let drift_max = u32::from(c.config.tap_drift_max_px);
                    if dx.unsigned_abs() > drift_max || dy.unsigned_abs() > drift_max {
                        c.exceeded_tap_drift = true;
                    }
                    if c.hold_armed
                        && (c.exceeded_tap_drift
                            || !c.hold_target.is_some_and(|r| r.contains(pt.x, pt.y)))
                    {
                        c.hold_armed = false;
                    }
                    c.last = pt;
                }
                let dx = i32::from(c.last.x) - i32::from(c.start.x);
                let dy = i32::from(c.last.y) - i32::from(c.start.y);
                let adx = dx.unsigned_abs();
                let ady = dy.unsigned_abs();
                let swipe_min = u32::from(c.config.swipe_min_px);
                let drift_max = u32::from(c.config.tap_drift_max_px);

                if let Some((track, _)) = c.light_track {
                    // A tap sets the value under it. A lift that is the first
                    // sample past the drift sets the value where it lifted.
                    let at = if adx > drift_max {
                        c.last
                    } else if !c.exceeded_tap_drift {
                        c.start
                    } else {
                        return Some(GestureEvent::Canceled {
                            contact: c.contact,
                            reason: CancelReason::UnrecognizedMotion,
                        });
                    };
                    return Some(GestureEvent::EdgeSlideEnd {
                        contact: c.contact,
                        side: track,
                        start: c.start,
                        end: c.last,
                        total_dy: c.slide_travel(track, at),
                        reason: EdgeSlideEndReason::Released,
                    });
                }

                if let Some(side) = is_qualifying_edge_slide(&c, adx, ady) {
                    return Some(GestureEvent::EdgeSlideEnd {
                        contact: c.contact,
                        side,
                        start: c.start,
                        end: c.last,
                        total_dy: clamp_i16(dy),
                        reason: EdgeSlideEndReason::Released,
                    });
                }

                if c.hold_armed && elapsed_ms(now_ms, c.down_ms) >= c.config.long_press_ms {
                    return Some(GestureEvent::LongPress {
                        contact: c.contact,
                        start: c.start,
                        current: c.last,
                    });
                }

                if (adx > 0 || ady > 0) && (adx >= swipe_min || ady >= swipe_min) {
                    let direction = if adx >= ady {
                        if dx < 0 {
                            SwipeDirection::Left
                        } else {
                            SwipeDirection::Right
                        }
                    } else if dy < 0 {
                        SwipeDirection::Up
                    } else {
                        SwipeDirection::Down
                    };
                    Some(GestureEvent::Swipe {
                        contact: c.contact,
                        direction,
                        start: c.start,
                        end: c.last,
                    })
                } else if !c.exceeded_tap_drift && adx <= drift_max && ady <= drift_max {
                    Some(GestureEvent::Tap {
                        contact: c.contact,
                        start: c.start,
                        end: c.last,
                    })
                } else {
                    Some(GestureEvent::Canceled {
                        contact: c.contact,
                        reason: CancelReason::UnrecognizedMotion,
                    })
                }
            }
        }
    }

    /// Cancels an active contact (e.g. frame change, pointer loss, or conflicting
    /// physical button) and suppresses stale events until clean lift.
    pub fn cancel(&mut self) -> Option<GestureEvent> {
        self.cancel_with(CancelReason::Canceled)
    }

    /// Cancels immediately due to a controller/bus error and suppresses any later
    /// stale reports until a clean lift, even if the initial down was lost.
    pub fn on_error(&mut self) -> Option<GestureEvent> {
        if self.phase == RecognizerPhase::Idle {
            self.phase = RecognizerPhase::Stale;
        }
        self.cancel_with(CancelReason::TransportError)
    }

    /// Cancels an active contact for `reason` and suppresses it until a clean lift.
    pub fn cancel_with(&mut self, reason: CancelReason) -> Option<GestureEvent> {
        match self.phase {
            RecognizerPhase::Idle | RecognizerPhase::Stale => None,
            RecognizerPhase::Consumed => {
                self.phase = RecognizerPhase::Stale;
                self.contact = None;
                None
            }
            RecognizerPhase::Tracking => {
                let c = self.contact.take();
                self.phase = RecognizerPhase::Stale;
                c.map(|c| GestureEvent::Canceled {
                    contact: c.contact,
                    reason,
                })
            }
            RecognizerPhase::Sliding(side) => {
                let c = self.contact.take();
                self.phase = RecognizerPhase::Stale;
                c.map(|c| GestureEvent::EdgeSlideEnd {
                    contact: c.contact,
                    side,
                    start: c.start,
                    end: c.last,
                    total_dy: c.slide_travel(side, c.last),
                    reason: EdgeSlideEndReason::Canceled(reason),
                })
            }
        }
    }
}

fn is_qualifying_edge_slide(c: &ActiveContact, adx: u32, ady: u32) -> Option<EdgeSide> {
    if !c.config.edge_slide_enabled {
        return None;
    }
    let edge = c.edge_side?;
    let ratio = u32::from(c.config.edge_slide_vertical_ratio);
    if ady >= u32::from(c.config.edge_slide_min_px)
        && ady > ratio.saturating_mul(adx)
        && adx < u32::from(c.config.swipe_min_px)
    {
        Some(edge)
    } else {
        None
    }
}

const fn clamp_i16(value: i32) -> i16 {
    if value < i16::MIN as i32 {
        i16::MIN
    } else if value > i16::MAX as i32 {
        i16::MAX
    } else {
        value as i16
    }
}

/// Maximum number of non-overlapping targets registered in a single [`HitMap`].
/// Maximum number of interactive targets in a single [`HitMap`].
///
/// 56 remains comfortable for worst-case `TouchFirst` layouts: Library/Contents/Settings
/// paginated lists hold at most 10 rows plus nav/page controls (~24 targets), expanded Contents
/// adds subsections within a 10-row page (well below 40), and the Reading Type sheet holds
/// segmented pills + toggles within ~36 targets. `#404` and `#407` must assert their rendered
/// worst-case configurations (including Type sheet with frontlight and dismissal targets)
/// remain `<= 56` without overflowing.
#[cfg(feature = "touch-ui")]
pub const MAX_HIT_TARGETS: usize = 56;

/// Typed frame-bound action dispatched from a rendered [`HitMap`].
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction {
    /// Logical navigation action emitted by legacy bezel rail slots, Home/Reading
    /// thirds, and swipes. Never carries [`crate::Button::Power`].
    LegacyButton(crate::Button),
    /// Direct tap on a 0-based visible row in `Library`, `Chapters`, or `Settings`.
    ListRow {
        view: crate::AppView,
        row: u8,
        toggle_expand: bool,
    },
    /// Footer hint tap in Library that opens the per-book actions sheet for the
    /// currently selected book row.
    OpenLibraryActionsSheet,
    /// Action row tap inside `LibraryMenu::Sheet`.
    LibrarySheetAction { row: u8 },
    /// Outside-card tap or dismiss swipe closing `LibraryMenu::Sheet` or `Details`.
    DismissLibraryModal,
    /// Navigate back according to screen/modal/return-origin precedence.
    Back,
    /// Return directly to Home (closing overlays or subviews).
    /// On Wireless, an active forget confirmation is cancelled first.
    Home,
    /// Step back one reading page.
    PagePrev,
    /// Advance one reading page.
    PageNext,
    /// Step back one chapter in document order from the touch reading hub.
    ChapterPrev,
    /// Advance one chapter in document order from the touch reading hub.
    ChapterNext,
    /// Step back one paginated list viewport without wrapping.
    ListPagePrev,
    /// Advance one paginated list viewport without wrapping.
    ListPageNext,
    /// Open a top-level view (`Home`, `Library`, `Reading`, `Chapters`, `Settings`, `Wireless`).
    OpenView(crate::AppView),
    /// Open a reading-surface overlay (`TouchHub`, `TouchTypeSheet`, `BezelSheet`).
    OpenReadingOverlay(crate::ReadingOverlay),
    /// Dismiss the active reading-surface overlay.
    DismissReadingOverlay,
    /// Cycle the tapped setting key.
    ActivateSetting(crate::SettingKey),
    /// Apply an explicit setting value.
    SetSetting {
        key: crate::SettingKey,
        value: crate::SettingValue,
    },
    /// Toggle frontlight brightness between 0 and remembered non-zero level.
    ToggleFrontlight,
    /// Apply an explicit frontlight brightness/warmth level.
    SetFrontlight { brightness: u8, warmth: u8 },
    /// Step brightness (or warmth) one supported level from the app's current
    /// value. Relative, so repeated taps on one drawn frame keep stepping
    /// while the repaint that shows the new value is still owed.
    StepFrontlight { warmth: bool, up: bool },
    /// Open the Set clock screen from the Settings list.
    OpenClock,
    /// Step one digit group of the time being composed. Relative, like
    /// [`UiAction::StepFrontlight`], so quick taps all count.
    StepClock { field: crate::ClockField, up: bool },
    /// Set the board's clock to the composed time and return to the list.
    SetClock,
    /// Choose how times are written, from the Set clock screen.
    SetClockFormat(crate::ClockFormat),
    /// Open the Auto warmth screen from the Warmth row.
    OpenAutoWarmth,
    /// Turn Auto warmth on or off, from its screen.
    SetAutoWarmth(bool),
    /// Step one of the Auto warmth settings. Relative, like
    /// [`UiAction::StepFrontlight`], so quick taps all count.
    StepAutoWarmth {
        field: crate::AutoWarmthField,
        up: bool,
    },
    /// Start Wireless portal/sync flow from `NotConfigured` / `Idle` / `Error`.
    StartPortal,
    /// Serve the shelf on the reader's own hotspot, from `NotConfigured` or `Idle`.
    StartHotspot,
    /// Install the firmware image the browser sent.
    InstallFirmware,
    /// Begin or confirm forgetting the saved Wi-Fi network.
    ForgetWifi,
}

/// Modal or overlay kind owning the active [`HitMap`].
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TouchModal {
    #[default]
    None,
    ReadingSheet,
    TypeSheet,
    LibrarySheet,
    LibraryDetails,
    LibraryHeld,
    Plate,
}

/// Per-surface cardinal swipe actions registered by the renderer.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwipePolicy {
    pub left: Option<UiAction>,
    pub right: Option<UiAction>,
    pub up: Option<UiAction>,
    pub down: Option<UiAction>,
}

#[cfg(feature = "touch-ui")]
impl SwipePolicy {
    pub const NONE: Self = Self {
        left: None,
        right: None,
        up: None,
        down: None,
    };

    pub const LEGACY_NAV: Self = Self {
        left: Some(UiAction::LegacyButton(crate::Button::Next)),
        right: Some(UiAction::LegacyButton(crate::Button::Previous)),
        up: Some(UiAction::LegacyButton(crate::Button::Back)),
        down: Some(UiAction::LegacyButton(crate::Button::Back)),
    };

    pub const BACK_ONLY: Self = Self {
        left: None,
        right: None,
        up: Some(UiAction::LegacyButton(crate::Button::Back)),
        down: Some(UiAction::LegacyButton(crate::Button::Back)),
    };

    pub const DISMISS_LIBRARY_MODAL: Self = Self {
        left: None,
        right: None,
        up: Some(UiAction::DismissLibraryModal),
        down: Some(UiAction::DismissLibraryModal),
    };

    pub const READING_TOUCH: Self = Self {
        left: Some(UiAction::PageNext),
        right: Some(UiAction::PagePrev),
        up: None,
        down: None,
    };

    pub const READING_HUB: Self = Self {
        left: Some(UiAction::PageNext),
        right: Some(UiAction::PagePrev),
        up: None,
        down: Some(UiAction::DismissReadingOverlay),
    };

    pub const DISMISS_READING_OVERLAY: Self = Self {
        left: None,
        right: None,
        up: None,
        down: Some(UiAction::DismissReadingOverlay),
    };

    pub const fn list_paging(has_prev: bool, has_next: bool) -> Self {
        Self {
            left: if has_next {
                Some(UiAction::ListPageNext)
            } else {
                None
            },
            right: if has_prev {
                Some(UiAction::ListPagePrev)
            } else {
                None
            },
            up: None,
            down: None,
        }
    }

    pub const fn action_for(self, direction: SwipeDirection) -> Option<UiAction> {
        match direction {
            SwipeDirection::Left => self.left,
            SwipeDirection::Right => self.right,
            SwipeDirection::Up => self.up,
            SwipeDirection::Down => self.down,
        }
    }
}

/// Interactive (or swallow-only) rectangle registered by the renderer in logical
/// frame coordinates.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HitTarget {
    pub bounds: Rect,
    pub tap: Option<UiAction>,
    pub long_press: Option<UiAction>,
}

#[cfg(feature = "touch-ui")]
impl HitTarget {
    pub const EMPTY: Self = Self {
        bounds: Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
        tap: None,
        long_press: None,
    };

    pub const fn tap_only(bounds: Rect, action: UiAction) -> Self {
        Self {
            bounds,
            tap: Some(action),
            long_press: None,
        }
    }

    pub const fn swallow(bounds: Rect) -> Self {
        Self {
            bounds,
            tap: None,
            long_press: None,
        }
    }
}

/// Outcome of point hit-testing against a [`HitMap`].
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitResult {
    Disabled,
    Target(HitTarget),
    Outside(UiAction),
    Miss,
}

#[cfg(feature = "touch-ui")]
const _: () = assert!(MAX_HIT_TARGETS <= 64);

/// Bounded logical-coordinate hit map populated by the renderer for a single
/// frame. Overflow disables all screen-touch routing (including swipes) without
/// panicking.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HitMap {
    targets: [HitTarget; MAX_HIT_TARGETS],
    swipe_swallow_mask: u64,
    len: u8,
    overflowed: bool,
    light_tracks: LightTracks,
    pub edge_slide_enabled: bool,
    pub frame_width: u16,
    pub frame_height: u16,
    pub orientation: crate::DisplayOrientation,
    pub view: crate::AppView,
    pub modal: TouchModal,
    pub swipe: SwipePolicy,
    pub outside_tap: Option<UiAction>,
}

#[cfg(feature = "touch-ui")]
impl Default for HitMap {
    fn default() -> Self {
        Self::EMPTY
    }
}

#[cfg(feature = "touch-ui")]
impl HitMap {
    pub const EMPTY: Self = Self {
        targets: [HitTarget::EMPTY; MAX_HIT_TARGETS],
        swipe_swallow_mask: 0,
        len: 0,
        overflowed: false,
        light_tracks: LightTracks::NONE,
        edge_slide_enabled: false,
        frame_width: display::HEIGHT as u16,
        frame_height: display::WIDTH as u16,
        orientation: crate::DisplayOrientation::PortraitButtonsLeft,
        view: crate::AppView::Home,
        modal: TouchModal::None,
        swipe: SwipePolicy::NONE,
        outside_tap: None,
    };

    /// Creates an empty loading/placeholder plate map whose logical dimensions match
    /// `orientation`, disabling all taps and swipes until a settled view replaces it.
    pub const fn empty_plate(orientation: crate::DisplayOrientation, view: crate::AppView) -> Self {
        let (frame_width, frame_height) = frame_dimensions(orientation);
        Self {
            targets: [HitTarget::EMPTY; MAX_HIT_TARGETS],
            swipe_swallow_mask: 0,
            len: 0,
            overflowed: false,
            light_tracks: LightTracks::NONE,
            edge_slide_enabled: false,
            frame_width,
            frame_height,
            orientation,
            view,
            modal: TouchModal::Plate,
            swipe: SwipePolicy::NONE,
            outside_tap: None,
        }
    }

    /// Resets metadata for a fresh render in `orientation` and `view`.
    pub fn reset(
        &mut self,
        orientation: crate::DisplayOrientation,
        view: crate::AppView,
        modal: TouchModal,
    ) {
        let (frame_width, frame_height) = frame_dimensions(orientation);
        self.swipe_swallow_mask = 0;
        self.len = 0;
        self.overflowed = false;
        self.light_tracks = LightTracks::NONE;
        self.edge_slide_enabled = false;
        self.frame_width = frame_width;
        self.frame_height = frame_height;
        self.orientation = orientation;
        self.view = view;
        self.modal = modal;
        self.swipe = SwipePolicy::NONE;
        self.outside_tap = None;
    }

    pub const fn len(&self) -> usize {
        self.len as usize
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Whether this is the map of a reading page with nothing over it: the
    /// page-turn zones and the hub zone, the same on every page of a book
    /// held one way up.
    pub fn is_bare_reading_page(&self) -> bool {
        self.view == crate::AppView::Reading
            && self.modal == TouchModal::None
            && !self.overflowed
            && self.swipe == SwipePolicy::READING_TOUCH
    }

    /// Whether this is the reader hub with its light tracks drawn.
    pub fn is_hub_with_light_tracks(&self) -> bool {
        self.view == crate::AppView::Reading
            && self.modal == TouchModal::ReadingSheet
            && !self.overflowed
            && self.light_tracks != LightTracks::NONE
    }

    /// Whether `other` puts every target and track where this map does. The
    /// actions may differ: a minus or plus at the end of its range is inert.
    pub fn lays_out_like(&self, other: &Self) -> bool {
        self.len == other.len
            && self
                .targets()
                .iter()
                .zip(other.targets())
                .all(|(a, b)| a.bounds == b.bounds)
            && self.swipe == other.swipe
            && self.outside_tap == other.outside_tap
            && self.orientation == other.orientation
            && self.frame_width == other.frame_width
            && self.frame_height == other.frame_height
            && self.view == other.view
            && self.modal == other.modal
            && self.overflowed == other.overflowed
            && self.swipe_swallow_mask == other.swipe_swallow_mask
            && self.light_tracks == other.light_tracks
    }

    /// Whether a tap or swipe lands the same way on `other`. Edge-slide
    /// eligibility may differ, since that follows the page drawn.
    pub fn routes_like(&self, other: &Self) -> bool {
        self.targets() == other.targets()
            && self.swipe == other.swipe
            && self.outside_tap == other.outside_tap
            && self.orientation == other.orientation
            && self.frame_width == other.frame_width
            && self.frame_height == other.frame_height
            && self.view == other.view
            && self.modal == other.modal
            && self.overflowed == other.overflowed
            && self.swipe_swallow_mask == other.swipe_swallow_mask
            && self.light_tracks == other.light_tracks
    }

    pub fn targets(&self) -> &[HitTarget] {
        &self.targets[..self.len as usize]
    }

    /// Registers a non-empty target rectangle. Overflowing [`MAX_HIT_TARGETS`]
    /// marks the map overflowed and clears all targets, swipes, and outside taps.
    pub fn push(&mut self, target: HitTarget) {
        if target.bounds.w == 0 || target.bounds.h == 0 {
            return;
        }
        if self.overflowed || usize::from(self.len) >= MAX_HIT_TARGETS {
            self.fail_closed();
            return;
        }
        self.targets[usize::from(self.len)] = target;
        self.len += 1;
    }

    /// Registers a non-empty inert rectangle that swallows taps, long-presses,
    /// and swipes starting inside `bounds` without invoking `outside_tap` or
    /// `swipe`.
    pub fn push_inert(&mut self, bounds: Rect) {
        if bounds.w == 0 || bounds.h == 0 {
            return;
        }
        let idx = usize::from(self.len);
        self.push(HitTarget::swallow(bounds));
        if !self.overflowed {
            self.swipe_swallow_mask |= 1u64 << idx;
        }
    }

    /// Registers the touch bounds of a hub light track. The bounds swallow
    /// taps and swipes, and the recognizer reads a contact there as a slide.
    pub fn push_light_track(&mut self, warmth: bool, bounds: Rect) {
        self.push_inert(bounds);
        if self.overflowed || bounds.w == 0 || bounds.h == 0 {
            return;
        }
        if warmth {
            self.light_tracks.warmth = bounds;
        } else {
            self.light_tracks.brightness = bounds;
        }
    }

    /// The light tracks drawn on this frame.
    pub const fn light_tracks(&self) -> LightTracks {
        self.light_tracks
    }

    /// Whether this frame drew the hub track that `side` names.
    pub const fn has_light_track(&self, side: EdgeSide) -> bool {
        let bounds = match side {
            EdgeSide::BrightnessTrack => self.light_tracks.brightness,
            EdgeSide::WarmthTrack => self.light_tracks.warmth,
            EdgeSide::Left | EdgeSide::Right => return false,
        };
        !self.overflowed && bounds.w > 0 && bounds.h > 0
    }

    /// Returns `true` when `point` hits a target registered via [`HitMap::push_inert`].
    pub fn swallows_swipe_at(&self, point: TouchPoint) -> bool {
        if self.overflowed || point.x >= self.frame_width || point.y >= self.frame_height {
            return false;
        }
        for (idx, target) in self.targets().iter().enumerate() {
            if target.bounds.contains(point.x, point.y) {
                return (self.swipe_swallow_mask & (1u64 << idx)) != 0;
            }
        }
        false
    }

    pub fn set_swipe(&mut self, swipe: SwipePolicy) {
        if !self.overflowed {
            self.swipe = swipe;
        }
    }

    pub fn set_outside_tap(&mut self, outside_tap: Option<UiAction>) {
        if !self.overflowed {
            self.outside_tap = outside_tap;
        }
    }

    pub fn set_edge_slide_enabled(&mut self, enabled: bool) {
        if !self.overflowed {
            self.edge_slide_enabled = enabled;
        }
    }

    fn fail_closed(&mut self) {
        self.overflowed = true;
        self.light_tracks = LightTracks::NONE;
        self.edge_slide_enabled = false;
        self.swipe_swallow_mask = 0;
        self.len = 0;
        self.swipe = SwipePolicy::NONE;
        self.outside_tap = None;
    }

    pub fn hit_test(&self, point: TouchPoint) -> HitResult {
        if self.overflowed {
            return HitResult::Disabled;
        }
        if point.x >= self.frame_width || point.y >= self.frame_height {
            return HitResult::Miss;
        }
        for target in self.targets() {
            if target.bounds.contains(point.x, point.y) {
                return HitResult::Target(*target);
            }
        }
        match self.outside_tap {
            Some(action) => HitResult::Outside(action),
            None => HitResult::Miss,
        }
    }

    /// Returns the bounds of a hold-capable target at `point`, if any.
    pub fn hold_target_at(&self, point: TouchPoint) -> Option<Rect> {
        match self.hit_test(point) {
            HitResult::Target(target) if target.long_press.is_some() => Some(target.bounds),
            _ => None,
        }
    }

    /// Routes a recognized [`GestureEvent`] against this frame's metadata.
    pub fn route_gesture(&self, event: GestureEvent) -> Option<UiAction> {
        if self.overflowed {
            return None;
        }
        match event {
            GestureEvent::Tap { start, .. } => match self.hit_test(start) {
                HitResult::Target(target) => target.tap,
                HitResult::Outside(action) => Some(action),
                HitResult::Disabled | HitResult::Miss => None,
            },
            GestureEvent::LongPress { start, .. } => match self.hit_test(start) {
                HitResult::Target(target) => target.long_press,
                HitResult::Disabled | HitResult::Outside(_) | HitResult::Miss => None,
            },
            GestureEvent::Swipe {
                direction, start, ..
            } => {
                if self.swallows_swipe_at(start) {
                    None
                } else {
                    self.swipe.action_for(direction)
                }
            }
            GestureEvent::EdgeSlideStart { .. }
            | GestureEvent::EdgeSlideUpdate { .. }
            | GestureEvent::EdgeSlideEnd { .. }
            | GestureEvent::Canceled { .. } => None,
        }
    }
}

/// Minimum vertical displacement in logical pixels before an outer-edge slide
/// takes its first discrete brightness/warmth step.
#[cfg(feature = "touch-ui")]
pub const EDGE_SLIDE_CLAIM_PX: u16 = GestureConfig::DEFAULT.edge_slide_min_px;

/// Additional vertical displacement in logical pixels for each subsequent
/// discrete brightness/warmth step after the initial claim threshold.
#[cfg(feature = "touch-ui")]
pub const EDGE_SLIDE_STEP_PX: u16 = 56;

/// Maps total vertical displacement `total_dy` (`current.y - start.y`) into
/// signed discrete frontlight steps (`+` for upward slide, `-` for downward).
#[cfg(feature = "touch-ui")]
pub const fn edge_slide_steps(total_dy: i16) -> i8 {
    let mag = (total_dy as i32).unsigned_abs();
    let claim = EDGE_SLIDE_CLAIM_PX as u32;
    if mag < claim {
        return 0;
    }
    let steps = 1 + (mag - claim) / (EDGE_SLIDE_STEP_PX as u32);
    let clamped = if steps > i8::MAX as u32 {
        i8::MAX as i32
    } else {
        steps as i32
    };
    if total_dy < 0 {
        clamped as i8
    } else {
        -(clamped as i8)
    }
}

/// Steps from `start_value` along ascending `levels` by `steps` discrete
/// notches without altering `start_value` when `steps == 0` (preserving
/// non-step restored values on touch-down and dead-zone return).
#[cfg(feature = "touch-ui")]
pub fn step_frontlight_value(start_value: u8, steps: i8, levels: &[u8]) -> u8 {
    let clamped = start_value.min(100);
    if levels.is_empty() || steps == 0 {
        return clamped;
    }
    if steps > 0 {
        let Some(first_above) = levels.iter().position(|&v| v > clamped) else {
            return levels[levels.len() - 1];
        };
        let target = (first_above + (steps as usize) - 1).min(levels.len() - 1);
        levels[target]
    } else {
        let Some(last_below) = levels.iter().rposition(|&v| v < clamped) else {
            return levels[0];
        };
        let offset = (steps.unsigned_abs() as usize) - 1;
        levels[last_below.saturating_sub(offset)]
    }
}

/// Computes the target brightness (`Left`) or warmth (`Right`) from the
/// contact's captured `start_value` and cumulative vertical displacement.
#[cfg(feature = "touch-ui")]
pub fn edge_slide_target(side: EdgeSide, start_value: u8, total_dy: i16) -> u8 {
    let steps = edge_slide_steps(total_dy);
    if side.drives_warmth() {
        step_frontlight_value(start_value, steps, &crate::FRONTLIGHT_WARMTHS)
    } else {
        step_frontlight_value(start_value, steps, &crate::FRONTLIGHT_LEVELS)
    }
}

/// The light level at a position along a hub track, to the nearest percent.
#[cfg(feature = "touch-ui")]
pub const fn light_track_level(permille: u16) -> u8 {
    let permille = if permille > 1000 { 1000 } else { permille };
    ((permille + 5) / 10) as u8
}

/// The level a finger at `permille` asks for when the light sits at
/// `current`. The finger has to reach the next level's own mark to leave
/// `current`, so a finger resting between two levels does not flip them.
#[cfg(feature = "touch-ui")]
pub const fn light_track_target(current: u8, permille: u16) -> u8 {
    let current = if current > 100 { 100 } else { current };
    let permille = if permille > 1000 { 1000 } else { permille };
    if permille.abs_diff(light_level_permille(current)) < 10 {
        current
    } else {
        light_track_level(permille)
    }
}

/// Where a light level sits along a hub track, in permille.
#[cfg(feature = "touch-ui")]
pub const fn light_level_permille(level: u8) -> u16 {
    let level = if level > 100 { 100 } else { level };
    level as u16 * 10
}

/// The value a light slide asks for: a hub track gives the level under the
/// finger, and an edge strip steps from where the slide began.
#[cfg(feature = "touch-ui")]
fn light_slide_target(side: EdgeSide, start_value: u8, current: u8, travel: i16) -> u8 {
    if side.is_track() {
        light_track_target(current, travel.max(0) as u16)
    } else {
        edge_slide_target(side, start_value, travel)
    }
}

/// Lifecycle phase of an outer-edge frontlight slide event.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeSlideKind {
    Start,
    Update,
    End(EdgeSlideEndReason),
}

/// Compact edge-slide lifecycle event emitted by [`TouchRecognizer`] /
/// [`crate::touch::EdgeSlideSession`] consumers.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeSlideEvent {
    pub contact: ContactIdentity,
    pub side: EdgeSide,
    /// Vertical travel on an edge strip, and the position in permille on a
    /// hub track.
    pub total_dy: i16,
    pub kind: EdgeSlideKind,
}

#[cfg(feature = "touch-ui")]
impl EdgeSlideEvent {
    pub const fn from_gesture(event: GestureEvent) -> Option<Self> {
        match event {
            GestureEvent::EdgeSlideStart {
                contact,
                side,
                total_dy,
                ..
            } => Some(Self {
                contact,
                side,
                total_dy,
                kind: EdgeSlideKind::Start,
            }),
            GestureEvent::EdgeSlideUpdate {
                contact,
                side,
                total_dy,
                ..
            } => Some(Self {
                contact,
                side,
                total_dy,
                kind: EdgeSlideKind::Update,
            }),
            GestureEvent::EdgeSlideEnd {
                contact,
                side,
                total_dy,
                reason,
                ..
            } => Some(Self {
                contact,
                side,
                total_dy,
                kind: EdgeSlideKind::End(reason),
            }),
            GestureEvent::Tap { .. }
            | GestureEvent::LongPress { .. }
            | GestureEvent::Swipe { .. }
            | GestureEvent::Canceled { .. } => None,
        }
    }
}

/// Coalesced per-contact edge-slide record produced by bounded mailboxes when
/// multiple motion samples land before the app task drains.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeSlideBatch {
    pub contact: ContactIdentity,
    pub side: EdgeSide,
    pub saw_start: bool,
    pub latest_update_dy: Option<i16>,
    pub end: Option<(EdgeSlideEndReason, i16)>,
}

/// Canonical light-state side effects returned by [`EdgeSlideSession`].
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdgeSlideEffect {
    /// New `(brightness, warmth)` pair to push to PWM immediately, if changed.
    pub pwm_changed: Option<(u8, u8)>,
    /// Final `(brightness, warmth)` pair to persist once, if the gesture actually
    /// altered the accepted setting before ending.
    pub finalized_save: Option<crate::SavedLight>,
    /// Which edge channel (`Left` = brightness, `Right` = warmth) produced `finalized_save`.
    pub finalized_side: Option<EdgeSide>,
    /// Whether the gesture reached a terminal boundary (`End` or forced finalize).
    pub ended: bool,
}

#[cfg(feature = "touch-ui")]
impl EdgeSlideEffect {
    pub const NONE: Self = Self {
        pwm_changed: None,
        finalized_save: None,
        finalized_side: None,
        ended: false,
    };
}

#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveEdgeSlide {
    contact: ContactIdentity,
    side: EdgeSide,
    start_value: u8,
    start_remembered_brightness: u8,
    changed: bool,
}

/// Single-owner reducer-side lifecycle for active outer-edge frontlight slides.
///
/// Captures the canonical start brightness/warmth from [`crate::ReaderState`]
/// when the gesture begins, applies relative step updates while the frame
/// remains eligible, suppresses duplicate/no-op PWM updates, and emits at most
/// one finalized save when the gesture ends.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdgeSlideSession {
    active: Option<ActiveEdgeSlide>,
    last_finalized: Option<ContactIdentity>,
}

#[cfg(feature = "touch-ui")]
impl EdgeSlideSession {
    pub const fn new() -> Self {
        Self {
            active: None,
            last_finalized: None,
        }
    }

    pub const fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Whether a slide on a hub track is in progress.
    pub const fn track_active(&self) -> bool {
        match self.active {
            Some(slide) => slide.side.is_track(),
            None => false,
        }
    }

    pub const fn active_contact(&self) -> Option<ContactIdentity> {
        match self.active {
            Some(slide) => Some(slide.contact),
            None => None,
        }
    }

    /// Whether `state` still shows the control the active slide began on.
    /// With no slide active there is nothing to outlast.
    pub fn surface_holds(&self, state: &crate::ReaderState) -> bool {
        self.active
            .is_none_or(|slide| state.touch_light_slide_eligible(slide.side))
    }

    fn begin(&mut self, state: &crate::ReaderState, event: EdgeSlideEvent) {
        self.active = Some(ActiveEdgeSlide {
            contact: event.contact,
            side: event.side,
            start_value: if event.side.drives_warmth() {
                state.frontlight_warmth
            } else {
                state.frontlight_brightness
            },
            start_remembered_brightness: state.frontlight_saved_brightness,
            changed: false,
        });
    }

    /// Processes one [`EdgeSlideEvent`] against `state` and `frame_eligible`.
    ///
    /// Stale/ineligible `Start`/`Update` events are rejected without mutating
    /// `state`. A matching `End` for an already-accepted slide always finalizes
    /// its last accepted setting even if the frame is no longer active.
    pub fn apply_event(
        &mut self,
        state: &mut crate::ReaderState,
        event: EdgeSlideEvent,
        frame_eligible: bool,
    ) -> EdgeSlideEffect {
        if self.last_finalized == Some(event.contact) {
            return EdgeSlideEffect::NONE;
        }
        let eligible = frame_eligible && state.touch_light_slide_eligible(event.side);

        if let Some(active) = self.active {
            if active.contact != event.contact {
                // Only finalize a prior contact here; callers normally drain
                // one contact at a time, so force-finalize preserves its save.
                let mut effect = self.force_finalize(state);
                let next = self.apply_event(state, event, frame_eligible);
                Self::merge_effect(&mut effect, next);
                return effect;
            }
        }

        match event.kind {
            EdgeSlideKind::Start => {
                if !eligible {
                    return EdgeSlideEffect::NONE;
                }
                if self.active.is_none() {
                    self.begin(state, event);
                }
                let pwm_changed = self.apply_motion(state, event.total_dy);
                EdgeSlideEffect {
                    pwm_changed,
                    finalized_save: None,
                    finalized_side: None,
                    ended: false,
                }
            }
            EdgeSlideKind::Update => {
                if !eligible {
                    return EdgeSlideEffect::NONE;
                }
                let Some(_) = self.active else {
                    return EdgeSlideEffect::NONE;
                };
                let pwm_changed = self.apply_motion(state, event.total_dy);
                EdgeSlideEffect {
                    pwm_changed,
                    finalized_save: None,
                    finalized_side: None,
                    ended: false,
                }
            }
            EdgeSlideKind::End(reason) => {
                let mut pwm_changed = None;
                if self.active.is_none() {
                    if !eligible || !matches!(reason, EdgeSlideEndReason::Released) {
                        self.last_finalized = Some(event.contact);
                        return EdgeSlideEffect {
                            pwm_changed: None,
                            finalized_save: None,
                            finalized_side: None,
                            ended: true,
                        };
                    }
                    self.begin(state, event);
                }
                if eligible && matches!(reason, EdgeSlideEndReason::Released) {
                    pwm_changed = self.apply_motion(state, event.total_dy);
                }
                let slide = self.active.take();
                self.last_finalized = Some(event.contact);
                let finalized_slide = slide.filter(|s| s.changed);
                let finalized_save = finalized_slide.map(|_| state.saved_light());
                let finalized_side = finalized_slide.map(|s| s.side);
                EdgeSlideEffect {
                    pwm_changed,
                    finalized_save,
                    finalized_side,
                    ended: true,
                }
            }
        }
    }

    /// Processes a coalesced [`EdgeSlideBatch`] in strict
    /// `(start / latest valid update) -> end` order.
    pub fn apply_batch(
        &mut self,
        state: &mut crate::ReaderState,
        batch: EdgeSlideBatch,
        frame_eligible: bool,
    ) -> EdgeSlideEffect {
        if self.last_finalized == Some(batch.contact) {
            return EdgeSlideEffect::NONE;
        }
        let entry_pair = (state.frontlight_brightness, state.frontlight_warmth);
        let mut combined = EdgeSlideEffect::NONE;
        if let Some(active) = self.active {
            if active.contact != batch.contact {
                let prior = self.force_finalize(state);
                Self::merge_effect(&mut combined, prior);
            }
        }
        if batch.saw_start {
            let eff = self.apply_event(
                state,
                EdgeSlideEvent {
                    contact: batch.contact,
                    side: batch.side,
                    total_dy: batch.latest_update_dy.unwrap_or(0),
                    kind: EdgeSlideKind::Start,
                },
                frame_eligible,
            );
            Self::merge_effect(&mut combined, eff);
        } else if let Some(dy) = batch.latest_update_dy {
            let eff = self.apply_event(
                state,
                EdgeSlideEvent {
                    contact: batch.contact,
                    side: batch.side,
                    total_dy: dy,
                    kind: EdgeSlideKind::Update,
                },
                frame_eligible,
            );
            Self::merge_effect(&mut combined, eff);
        }
        if let Some((reason, total_dy)) = batch.end {
            let eff = self.apply_event(
                state,
                EdgeSlideEvent {
                    contact: batch.contact,
                    side: batch.side,
                    total_dy,
                    kind: EdgeSlideKind::End(reason),
                },
                frame_eligible,
            );
            Self::merge_effect(&mut combined, eff);
        }
        if (state.frontlight_brightness, state.frontlight_warmth) == entry_pair {
            combined.pwm_changed = None;
        }
        combined
    }

    /// Finalizes any currently active slide immediately (for example when a
    /// conflicting physical button or view transition arrives ahead of a
    /// recognizer terminal).
    pub fn force_finalize(&mut self, state: &crate::ReaderState) -> EdgeSlideEffect {
        let Some(slide) = self.active.take() else {
            return EdgeSlideEffect::NONE;
        };
        self.last_finalized = Some(slide.contact);
        EdgeSlideEffect {
            pwm_changed: None,
            finalized_save: slide.changed.then(|| state.saved_light()),
            finalized_side: slide.changed.then_some(slide.side),
            ended: true,
        }
    }

    fn apply_motion(&mut self, state: &mut crate::ReaderState, total_dy: i16) -> Option<(u8, u8)> {
        let slide = self.active.as_mut()?;
        let warmth = slide.side.drives_warmth();
        let before = (state.frontlight_brightness, state.frontlight_warmth);
        let current = if warmth { before.1 } else { before.0 };
        let target = light_slide_target(slide.side, slide.start_value, current, total_dy);
        let mut updated = if warmth {
            state.set_frontlight_warmth(target)
        } else {
            state.set_frontlight_brightness(target)
        };
        if !warmth && updated.frontlight_brightness == 0 {
            if slide.start_value == 0 {
                updated.frontlight_saved_brightness = slide.start_remembered_brightness;
            } else if slide.side.is_track() {
                // A track passes every level on its way down, so off keeps
                // the level the drag began at and not the last one passed.
                updated.frontlight_saved_brightness = slide.start_value;
            }
        }
        let after = (updated.frontlight_brightness, updated.frontlight_warmth);
        if after == before {
            return None;
        }
        *state = updated;
        let channel_after = if warmth {
            updated.frontlight_warmth
        } else {
            updated.frontlight_brightness
        };
        slide.changed = channel_after != slide.start_value;
        Some(after)
    }

    fn merge_effect(dst: &mut EdgeSlideEffect, src: EdgeSlideEffect) {
        if let Some(pwm) = src.pwm_changed {
            dst.pwm_changed = Some(pwm);
        }
        if let Some(save) = src.finalized_save {
            dst.finalized_save = Some(save);
        }
        if let Some(side) = src.finalized_side {
            dst.finalized_side = Some(side);
        }
        dst.ended |= src.ended;
    }
}

#[cfg(feature = "touch-ui")]
const fn frame_dimensions(orientation: crate::DisplayOrientation) -> (u16, u16) {
    if crate::is_portrait(orientation) {
        (display::HEIGHT as u16, display::WIDTH as u16)
    } else {
        (display::WIDTH as u16, display::HEIGHT as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "touch-ui")]
    fn saved_light(brightness: u8, warmth: u8) -> crate::SavedLight {
        crate::SavedLight {
            brightness,
            warmth,
            ..Default::default()
        }
    }

    fn pt(x: u16, y: u16) -> TouchPoint {
        TouchPoint::new(x, y)
    }

    #[test]
    fn default_config_matches_spec() {
        let cfg = GestureConfig::DEFAULT;
        assert_eq!(cfg.tap_drift_max_px, 16);
        assert_eq!(cfg.swipe_min_px, 60);
        assert_eq!(cfg.edge_strip_px, 56);
        assert_eq!(cfg.edge_slide_min_px, 24);
        assert_eq!(cfg.edge_slide_vertical_ratio, 2);
        assert_eq!(cfg.long_press_ms, 450);
        assert_eq!(cfg.max_stationary_hold_ms, 8_000);
        assert!(!cfg.edge_slide_enabled);
    }

    #[test]
    fn short_tap_and_drift_boundary() {
        let mut rec = TouchRecognizer::new();
        assert!(rec.is_idle());
        assert_eq!(rec.down(pt(200, 300), 100, 7, 480, None), None);
        assert!(rec.is_active());
        assert_eq!(
            rec.active_contact(),
            Some(ContactIdentity {
                id: 1,
                frame_epoch: 7
            })
        );

        // Exactly tap_drift_max_px (16 px) remains a valid tap.
        assert_eq!(rec.move_to(pt(216, 284), 120), None);
        assert_eq!(
            rec.up(Some(pt(216, 284)), 140),
            Some(GestureEvent::Tap {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 7
                },
                start: pt(200, 300),
                end: pt(216, 284),
            })
        );
        assert!(rec.is_idle());

        // Drift of 17 px (< swipe_min_px = 60) becomes UnrecognizedMotion even if
        // the finger returns to the start point before lift.
        assert_eq!(rec.down(pt(200, 300), 200, 8, 480, None), None);
        assert_eq!(rec.move_to(pt(217, 300), 220), None);
        assert_eq!(rec.move_to(pt(200, 300), 240), None);
        assert_eq!(
            rec.up(Some(pt(200, 300)), 260),
            Some(GestureEvent::Canceled {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 8
                },
                reason: CancelReason::UnrecognizedMotion,
            })
        );
        assert!(rec.is_idle());
    }

    #[test]
    fn stationary_no_report_hold_and_consumed_release() {
        let mut rec = TouchRecognizer::new();
        let target = Rect::new(40, 100, 400, 56);
        assert_eq!(rec.down(pt(120, 128), 1_000, 3, 480, Some(target)), None);

        // Stationary hold with no move_to reports: tick at 449 ms stays Tracking.
        assert_eq!(rec.tick(1_449), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);

        // At 450 ms emits LongPress once and enters Consumed.
        assert_eq!(
            rec.tick(1_450),
            Some(GestureEvent::LongPress {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 3
                },
                start: pt(120, 128),
                current: pt(120, 128),
            })
        );
        assert!(rec.is_consumed());
        assert!(rec.is_suppressed());
        assert!(!rec.is_active());

        // Further ticks and moves while held refresh keepalive without re-emitting;
        // release is consumed.
        assert_eq!(rec.move_to(pt(125, 130), 5_000), None);
        assert!(rec.is_consumed());
        assert_eq!(rec.tick(9_000), None);
        assert!(rec.is_consumed());
        // Stopping reports past max_stationary_hold_ms still transitions Consumed -> Stale.
        assert_eq!(rec.tick(13_000), None);
        assert!(rec.is_stale());
        assert_eq!(rec.up(Some(pt(125, 130)), 13_100), None);
        assert!(rec.is_idle());

        // Stationary lift just after long_press_ms (455 ms after 449 ms tick)
        // resolves as LongPress rather than falling back to Tap.
        assert_eq!(rec.down(pt(120, 128), 14_000, 3, 480, Some(target)), None);
        assert_eq!(rec.tick(14_449), None);
        assert_eq!(
            rec.up(Some(pt(120, 128)), 14_455),
            Some(GestureEvent::LongPress {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 3
                },
                start: pt(120, 128),
                current: pt(120, 128),
            })
        );
        assert!(rec.is_idle());

        // Lifting outside the target after 455 ms does not emit LongPress.
        let small_target = Rect::new(115, 120, 12, 12);
        assert_eq!(
            rec.down(pt(120, 128), 15_000, 3, 480, Some(small_target)),
            None
        );
        assert_eq!(rec.tick(15_449), None);
        assert_eq!(
            rec.up(Some(pt(130, 128)), 15_455),
            Some(GestureEvent::Tap {
                contact: ContactIdentity {
                    id: 3,
                    frame_epoch: 3
                },
                start: pt(120, 128),
                end: pt(130, 128),
            })
        );

        // Next touch starts a fresh contact.
        assert_eq!(rec.down(pt(120, 128), 16_100, 4, 480, Some(target)), None);
        assert_eq!(
            rec.up(Some(pt(120, 128)), 16_150),
            Some(GestureEvent::Tap {
                contact: ContactIdentity {
                    id: 4,
                    frame_epoch: 4
                },
                start: pt(120, 128),
                end: pt(120, 128),
            })
        );
    }

    #[test]
    fn hold_requires_target_and_is_disarmed_by_exit_or_drift() {
        let mut rec = TouchRecognizer::new();

        // None target bounds never arms hold.
        assert_eq!(rec.down(pt(100, 100), 0, 1, 480, None), None);
        assert_eq!(rec.tick(600), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        assert!(matches!(rec.up(None, 650), Some(GestureEvent::Tap { .. })));

        // Target exit and re-entry permanently disarms hold.
        let small_target = Rect::new(95, 95, 20, 20);
        assert_eq!(
            rec.down(pt(105, 105), 1_000, 1, 480, Some(small_target)),
            None
        );
        // Move outside target (within tap_drift_max_px = 16: dx=12) then back in.
        assert_eq!(rec.move_to(pt(117, 105), 1_100), None);
        assert_eq!(rec.move_to(pt(105, 105), 1_200), None);
        assert_eq!(rec.tick(1_700), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        // Release back inside still yields a tap because drift never exceeded 16 px.
        assert!(matches!(
            rec.up(Some(pt(105, 105)), 1_750),
            Some(GestureEvent::Tap { .. })
        ));

        // Exceeding tap_drift_max_px inside a large target also disarms hold permanently.
        let large_target = Rect::new(50, 50, 300, 200);
        assert_eq!(
            rec.down(pt(100, 100), 2_000, 1, 480, Some(large_target)),
            None
        );
        assert_eq!(rec.move_to(pt(120, 100), 2_100), None);
        assert_eq!(rec.move_to(pt(100, 100), 2_200), None);
        assert_eq!(rec.tick(3_000), None);
        assert_eq!(
            rec.up(Some(pt(100, 100)), 3_050),
            Some(GestureEvent::Canceled {
                contact: ContactIdentity {
                    id: 3,
                    frame_epoch: 1
                },
                reason: CancelReason::UnrecognizedMotion,
            })
        );
    }

    #[test]
    fn horizontal_and_vertical_swipes() {
        let mut rec = TouchRecognizer::new();
        let cases = [
            (pt(200, 200), pt(140, 210), SwipeDirection::Left),
            (pt(200, 200), pt(260, 190), SwipeDirection::Right),
            (pt(200, 200), pt(210, 140), SwipeDirection::Up),
            (pt(200, 200), pt(190, 260), SwipeDirection::Down),
            // Diagonal tie goes to horizontal.
            (pt(200, 200), pt(260, 260), SwipeDirection::Right),
        ];

        for (i, (start, end, dir)) in cases.into_iter().enumerate() {
            let t = (i as u32) * 100;
            assert_eq!(rec.down(start, t, 1, 480, None), None);
            assert_eq!(rec.move_to(end, t + 20), None);
            assert_eq!(
                rec.up(Some(end), t + 40),
                Some(GestureEvent::Swipe {
                    contact: ContactIdentity {
                        id: (i + 1) as u32,
                        frame_epoch: 1
                    },
                    direction: dir,
                    start,
                    end,
                })
            );
        }
    }

    #[test]
    fn edge_slide_arbitration_enabled_and_disabled() {
        let mut rec = TouchRecognizer::with_config(GestureConfig {
            edge_slide_enabled: true,
            ..GestureConfig::DEFAULT
        })
        .unwrap();

        // Left outer edge (x = 20 < 56): vertical motion 24 px with dx = 0 claims slide.
        assert_eq!(rec.down(pt(20, 400), 100, 5, 480, None), None);
        assert_eq!(
            rec.move_to(pt(20, 376), 120),
            Some(GestureEvent::EdgeSlideStart {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 5
                },
                side: EdgeSide::Left,
                start: pt(20, 400),
                current: pt(20, 376),
                total_dy: -24,
            })
        );
        assert_eq!(rec.phase(), RecognizerPhase::Sliding(EdgeSide::Left));
        // Further vertical drag emits incremental deltas; even > 60 px never swipes.
        assert_eq!(
            rec.move_to(pt(22, 320), 140),
            Some(GestureEvent::EdgeSlideUpdate {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 5
                },
                side: EdgeSide::Left,
                start: pt(20, 400),
                current: pt(22, 320),
                delta_y: -56,
                total_dy: -80,
            })
        );
        assert_eq!(
            rec.up(Some(pt(22, 320)), 160),
            Some(GestureEvent::EdgeSlideEnd {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 5
                },
                side: EdgeSide::Left,
                start: pt(20, 400),
                end: pt(22, 320),
                total_dy: -80,
                reason: EdgeSlideEndReason::Released,
            })
        );
        assert!(rec.is_idle());

        // Right outer edge (x = 424 >= 480 - 56): horizontal swipe from edge stays Swipe.
        assert_eq!(rec.down(pt(430, 300), 200, 5, 480, None), None);
        assert_eq!(rec.move_to(pt(370, 300), 220), None);
        assert!(matches!(
            rec.up(Some(pt(370, 300)), 240),
            Some(GestureEvent::Swipe {
                direction: SwipeDirection::Left,
                ..
            })
        ));

        // Exact 2:1 (|dy| == 2 * |dx|) is NOT strictly > 2 * |dx|, so does not claim.
        assert_eq!(rec.down(pt(20, 300), 300, 5, 480, None), None);
        assert_eq!(rec.move_to(pt(32, 276), 320), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        assert_eq!(
            rec.up(Some(pt(32, 276)), 340),
            Some(GestureEvent::Canceled {
                contact: ContactIdentity {
                    id: 3,
                    frame_epoch: 5
                },
                reason: CancelReason::UnrecognizedMotion,
            })
        );

        // Interior touch does not claim edge slide.
        assert_eq!(rec.down(pt(200, 300), 400, 5, 480, None), None);
        assert_eq!(rec.move_to(pt(200, 260), 420), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        assert!(matches!(
            rec.up(Some(pt(200, 240)), 440),
            Some(GestureEvent::Swipe {
                direction: SwipeDirection::Up,
                ..
            })
        ));

        // When edge_slide_enabled = false, edge-strip vertical drag falls through.
        rec.set_config(GestureConfig::DEFAULT).unwrap();
        assert_eq!(rec.down(pt(20, 400), 500, 5, 480, None), None);
        assert_eq!(rec.move_to(pt(20, 370), 520), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        assert_eq!(
            rec.up(Some(pt(20, 340)), 540),
            Some(GestureEvent::Swipe {
                contact: ContactIdentity {
                    id: 5,
                    frame_epoch: 5
                },
                direction: SwipeDirection::Up,
                start: pt(20, 400),
                end: pt(20, 340),
            })
        );
    }

    #[test]
    fn stationary_timeout_and_stale_suppression() {
        let mut rec = TouchRecognizer::new();
        assert_eq!(rec.down(pt(100, 100), 1_000, 2, 480, None), None);
        assert_eq!(rec.tick(8_999), None);
        assert!(rec.is_active());

        assert_eq!(
            rec.tick(9_000),
            Some(GestureEvent::Canceled {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 2
                },
                reason: CancelReason::StationaryTimeout,
            })
        );
        assert!(rec.is_stale());
        assert!(rec.is_suppressed());

        // Stale contact suppresses down/move/tick until clean lift.
        assert_eq!(rec.move_to(pt(100, 100), 9_100), None);
        assert_eq!(rec.tick(9_200), None);
        assert_eq!(rec.down(pt(100, 100), 9_300, 2, 480, None), None);
        assert_eq!(rec.up(Some(pt(100, 100)), 9_400), None);
        assert!(rec.is_idle());

        // Timeout during an active edge slide ends the slide cleanly.
        rec.set_config(GestureConfig {
            edge_slide_enabled: true,
            ..GestureConfig::DEFAULT
        })
        .unwrap();
        assert_eq!(rec.down(pt(10, 300), 10_000, 3, 480, None), None);
        assert!(matches!(
            rec.move_to(pt(10, 270), 10_020),
            Some(GestureEvent::EdgeSlideStart { .. })
        ));
        assert_eq!(
            rec.tick(18_020),
            Some(GestureEvent::EdgeSlideEnd {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 3
                },
                side: EdgeSide::Left,
                start: pt(10, 300),
                end: pt(10, 270),
                total_dy: -30,
                reason: EdgeSlideEndReason::Canceled(CancelReason::StationaryTimeout),
            })
        );
        assert!(rec.is_stale());
        assert_eq!(rec.up(None, 18_100), None);
        assert!(rec.is_idle());
    }

    #[test]
    fn on_error_and_cancel_suppress_later_lift() {
        let mut rec = TouchRecognizer::new();
        assert_eq!(rec.cancel(), None);
        assert!(rec.is_idle());
        assert_eq!(rec.on_error(), None);
        assert!(rec.is_stale());
        assert_eq!(rec.down(pt(120, 200), 10, 9, 480, None), None);
        assert_eq!(rec.move_to(pt(120, 200), 20), None);
        assert!(rec.is_stale());
        assert_eq!(rec.up(None, 30), None);
        assert!(rec.is_idle());

        assert_eq!(rec.down(pt(120, 200), 40, 9, 480, None), None);
        assert!(matches!(rec.up(None, 50), Some(GestureEvent::Tap { .. })));

        let mut rec = TouchRecognizer::new();
        assert_eq!(rec.down(pt(120, 200), 100, 9, 480, None), None);
        assert_eq!(
            rec.on_error(),
            Some(GestureEvent::Canceled {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 9
                },
                reason: CancelReason::TransportError,
            })
        );
        assert!(rec.is_stale());
        // Later lift cannot dispatch a stale tap.
        assert_eq!(rec.up(Some(pt(120, 200)), 150), None);
        assert!(rec.is_idle());

        // Active edge slide interrupted by error ends with TransportError.
        rec.set_config(GestureConfig {
            edge_slide_enabled: true,
            ..GestureConfig::DEFAULT
        })
        .unwrap();
        assert_eq!(rec.down(pt(12, 300), 200, 10, 480, None), None);
        assert!(matches!(
            rec.move_to(pt(12, 260), 220),
            Some(GestureEvent::EdgeSlideStart { .. })
        ));
        assert_eq!(
            rec.on_error(),
            Some(GestureEvent::EdgeSlideEnd {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 10
                },
                side: EdgeSide::Left,
                start: pt(12, 300),
                end: pt(12, 260),
                total_dy: -40,
                reason: EdgeSlideEndReason::Canceled(CancelReason::TransportError),
            })
        );
        assert!(rec.is_stale());
        assert_eq!(rec.up(None, 240), None);
        assert!(rec.is_idle());
    }

    #[test]
    fn u32_timestamp_wraparound() {
        let mut rec = TouchRecognizer::new();
        let target = Rect::new(0, 0, 100, 100);
        let start_ms = u32::MAX - 200;
        assert_eq!(rec.down(pt(50, 50), start_ms, 1, 480, Some(target)), None);

        // 449 ms across wrap -> no hold yet.
        assert_eq!(rec.tick(start_ms.wrapping_add(449)), None);
        // 450 ms across wrap -> LongPress fires.
        assert_eq!(
            rec.tick(start_ms.wrapping_add(450)),
            Some(GestureEvent::LongPress {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 1
                },
                start: pt(50, 50),
                current: pt(50, 50),
            })
        );
        assert_eq!(rec.up(None, start_ms.wrapping_add(500)), None);

        // Stationary timeout across u32 wraparound.
        let t0 = u32::MAX - 1000;
        assert_eq!(rec.down(pt(50, 50), t0, 2, 480, None), None);
        assert_eq!(rec.tick(t0.wrapping_add(7_999)), None);
        assert_eq!(
            rec.tick(t0.wrapping_add(8_000)),
            Some(GestureEvent::Canceled {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 2
                },
                reason: CancelReason::StationaryTimeout,
            })
        );
        assert_eq!(rec.up(None, t0.wrapping_add(8_100)), None);
    }

    #[test]
    fn delayed_move_does_not_replace_latest_position() {
        let mut rec = TouchRecognizer::new();
        rec.down(pt(200, 300), 1_000, 1, 480, None);
        rec.move_to(pt(260, 300), 1_020);
        assert_eq!(rec.move_to(pt(200, 300), 1_010), None);
        // A second sample with the same timestamp must still be accepted.
        rec.move_to(pt(280, 300), 1_020);
        assert_eq!(rec.move_to(pt(200, 300), 1_010), None);
        assert!(matches!(
            rec.up(None, 1_040),
            Some(GestureEvent::Swipe {
                direction: SwipeDirection::Right,
                end,
                ..
            }) if end == pt(280, 300)
        ));

        rec.set_config(GestureConfig {
            edge_slide_enabled: true,
            ..GestureConfig::DEFAULT
        })
        .unwrap();
        rec.down(pt(10, 300), u32::MAX - 10, 1, 480, None);
        assert!(matches!(
            rec.move_to(pt(10, 260), 5),
            Some(GestureEvent::EdgeSlideStart { .. })
        ));
        assert_eq!(rec.move_to(pt(10, 300), u32::MAX), None);
        assert!(matches!(
            rec.move_to(pt(10, 250), 5),
            Some(GestureEvent::EdgeSlideUpdate { delta_y: -10, .. })
        ));
        assert!(matches!(
            rec.up(None, 20),
            Some(GestureEvent::EdgeSlideEnd { total_dy: -50, .. })
        ));
    }

    #[test]
    fn backward_sample_timestamps_never_shorten_stationary_timeout() {
        let mut rec = TouchRecognizer::new();
        assert_eq!(rec.down(pt(200, 300), 1_000, 1, 480, None), None);
        // Out-of-order delayed sample stamped 990 ms must not pull last_report_ms backward.
        assert_eq!(rec.move_to(pt(260, 300), 990), None);
        // 8_000 ms after 1_000 is 9_000; at 8_999 the contact must still be active.
        assert_eq!(rec.tick(8_999), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        assert_eq!(
            rec.tick(9_000),
            Some(GestureEvent::Canceled {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 1
                },
                reason: CancelReason::StationaryTimeout,
            })
        );
    }

    #[test]
    fn edge_slide_priority_applies_when_lift_supplies_qualifying_movement() {
        let mut rec = TouchRecognizer::with_config(GestureConfig {
            edge_slide_enabled: true,
            ..GestureConfig::DEFAULT
        })
        .unwrap();

        // Vertical edge lift with no intermediate move sample emits EdgeSlideEnd
        // instead of falling through to Swipe::Up.
        assert_eq!(rec.down(pt(20, 400), 100, 1, 480, None), None);
        assert_eq!(
            rec.up(Some(pt(20, 320)), 140),
            Some(GestureEvent::EdgeSlideEnd {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                side: EdgeSide::Left,
                start: pt(20, 400),
                end: pt(20, 320),
                total_dy: -80,
                reason: EdgeSlideEndReason::Released,
            })
        );

        // Horizontal lift from the edge strip does not qualify as an edge slide
        // and still emits Swipe::Right.
        assert_eq!(rec.down(pt(20, 200), 200, 2, 480, None), None);
        assert_eq!(
            rec.up(Some(pt(120, 200)), 240),
            Some(GestureEvent::Swipe {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 2,
                },
                direction: SwipeDirection::Right,
                start: pt(20, 200),
                end: pt(120, 200),
            })
        );
    }

    #[test]
    fn timing_thresholds_at_or_above_half_wrap_are_rejected() {
        let mut rec = TouchRecognizer::new();
        assert_eq!(
            TouchRecognizer::with_config(GestureConfig {
                long_press_ms: MAX_TIMING_THRESHOLD_MS + 1,
                ..GestureConfig::DEFAULT
            }),
            Err(GestureConfigError::LongPressOutOfRange)
        );
        assert_eq!(
            TouchRecognizer::with_config(GestureConfig {
                max_stationary_hold_ms: MAX_TIMING_THRESHOLD_MS + 1,
                ..GestureConfig::DEFAULT
            }),
            Err(GestureConfigError::StationaryHoldOutOfRange)
        );
        assert_eq!(
            rec.set_config(GestureConfig {
                long_press_ms: MAX_TIMING_THRESHOLD_MS + 1,
                ..GestureConfig::DEFAULT
            }),
            Err(GestureConfigError::LongPressOutOfRange)
        );
        assert_eq!(rec.config(), GestureConfig::DEFAULT);

        let boundary = GestureConfig {
            long_press_ms: MAX_TIMING_THRESHOLD_MS,
            max_stationary_hold_ms: MAX_TIMING_THRESHOLD_MS,
            ..GestureConfig::DEFAULT
        };
        assert!(TouchRecognizer::with_config(boundary).is_ok());
        assert_eq!(rec.set_config(boundary), Ok(()));
    }

    #[test]
    fn edge_slide_beats_hold_when_release_qualifies_at_long_press_time() {
        let mut rec = TouchRecognizer::with_config(GestureConfig {
            edge_slide_enabled: true,
            edge_slide_min_px: 8,
            ..GestureConfig::DEFAULT
        })
        .unwrap();
        let target = Rect::new(0, 350, 80, 100);

        // 10 px vertical lift inside edge hold target at long_press_ms emits EdgeSlideEnd,
        // matching move_to priority rather than firing LongPress.
        assert_eq!(rec.down(pt(20, 400), 100, 1, 480, Some(target)), None);
        assert_eq!(
            rec.up(Some(pt(20, 390)), 550),
            Some(GestureEvent::EdgeSlideEnd {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                side: EdgeSide::Left,
                start: pt(20, 400),
                end: pt(20, 390),
                total_dy: -10,
                reason: EdgeSlideEndReason::Released,
            })
        );

        // Stationary lift inside the edge hold target at long_press_ms still emits LongPress.
        assert_eq!(rec.down(pt(20, 400), 600, 2, 480, Some(target)), None);
        assert_eq!(
            rec.up(Some(pt(20, 400)), 1_050),
            Some(GestureEvent::LongPress {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 2,
                },
                start: pt(20, 400),
                current: pt(20, 400),
            })
        );
    }

    #[test]
    fn zero_swipe_threshold_keeps_stationary_release_as_tap() {
        let mut rec = TouchRecognizer::with_config(GestureConfig {
            swipe_min_px: 0,
            ..GestureConfig::DEFAULT
        })
        .unwrap();

        assert_eq!(rec.down(pt(200, 300), 100, 1, 480, None), None);
        assert_eq!(
            rec.up(Some(pt(200, 300)), 140),
            Some(GestureEvent::Tap {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 1,
                },
                start: pt(200, 300),
                end: pt(200, 300),
            })
        );

        // Moving contact with swipe_min_px == 0 still classifies as a swipe.
        assert_eq!(rec.down(pt(200, 300), 200, 2, 480, None), None);
        assert_eq!(rec.move_to(pt(201, 300), 210), None);
        assert_eq!(
            rec.up(Some(pt(201, 300)), 220),
            Some(GestureEvent::Swipe {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 2,
                },
                direction: SwipeDirection::Right,
                start: pt(200, 300),
                end: pt(201, 300),
            })
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn hit_map_overflow_fails_closed_and_ignores_empty_targets() {
        let mut map = HitMap::EMPTY;
        map.reset(
            crate::DisplayOrientation::PortraitButtonsLeft,
            crate::AppView::Library,
            TouchModal::None,
        );
        map.push(HitTarget::tap_only(
            Rect::new(0, 0, 0, 20),
            UiAction::OpenLibraryActionsSheet,
        ));
        assert!(map.is_empty());

        for idx in 0..MAX_HIT_TARGETS {
            map.push(HitTarget::tap_only(
                Rect::new(idx as u16, 0, 1, 10),
                UiAction::LibrarySheetAction { row: idx as u8 },
            ));
        }
        assert_eq!(map.len(), MAX_HIT_TARGETS);
        assert!(!map.overflowed());
        map.set_swipe(SwipePolicy::LEGACY_NAV);
        map.set_outside_tap(Some(UiAction::DismissLibraryModal));

        // Pushing one more valid target overflows and clears everything safely.
        map.push(HitTarget::tap_only(
            Rect::new(100, 100, 10, 10),
            UiAction::DismissLibraryModal,
        ));
        assert!(map.overflowed());
        assert_eq!(map.len(), 0);
        assert_eq!(map.hit_test(pt(0, 5)), HitResult::Disabled);
        assert_eq!(map.hit_test(pt(400, 400)), HitResult::Disabled);
        assert_eq!(
            map.route_gesture(GestureEvent::Tap {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 1
                },
                start: pt(0, 5),
                end: pt(0, 5),
            }),
            None
        );
        assert_eq!(
            map.route_gesture(GestureEvent::Swipe {
                contact: ContactIdentity {
                    id: 1,
                    frame_epoch: 1
                },
                direction: SwipeDirection::Left,
                start: pt(100, 100),
                end: pt(10, 100),
            }),
            None
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn hit_map_routes_tap_swallow_outside_hold_and_swipe() {
        let mut map = HitMap::EMPTY;
        map.reset(
            crate::DisplayOrientation::LandscapeButtonsBottom,
            crate::AppView::Library,
            TouchModal::LibrarySheet,
        );
        map.push(HitTarget::swallow(Rect::new(200, 100, 200, 40)));
        map.push(HitTarget {
            bounds: Rect::new(200, 140, 200, 40),
            tap: Some(UiAction::LibrarySheetAction { row: 0 }),
            long_press: Some(UiAction::OpenLibraryActionsSheet),
        });
        map.set_swipe(SwipePolicy::DISMISS_LIBRARY_MODAL);
        map.set_outside_tap(Some(UiAction::DismissLibraryModal));

        let id = ContactIdentity {
            id: 1,
            frame_epoch: 2,
        };
        assert_eq!(
            map.route_gesture(GestureEvent::Tap {
                contact: id,
                start: pt(250, 110),
                end: pt(250, 110),
            }),
            None
        );
        assert_eq!(
            map.route_gesture(GestureEvent::Tap {
                contact: id,
                start: pt(250, 150),
                end: pt(250, 150),
            }),
            Some(UiAction::LibrarySheetAction { row: 0 })
        );
        assert_eq!(
            map.hold_target_at(pt(250, 150)),
            Some(Rect::new(200, 140, 200, 40))
        );
        assert_eq!(map.hold_target_at(pt(250, 110)), None);
        assert_eq!(
            map.route_gesture(GestureEvent::LongPress {
                contact: id,
                start: pt(250, 150),
                current: pt(250, 150),
            }),
            Some(UiAction::OpenLibraryActionsSheet)
        );
        assert_eq!(
            map.route_gesture(GestureEvent::Tap {
                contact: id,
                start: pt(50, 50),
                end: pt(50, 50),
            }),
            Some(UiAction::DismissLibraryModal)
        );
        assert_eq!(
            map.route_gesture(GestureEvent::Swipe {
                contact: id,
                direction: SwipeDirection::Up,
                start: pt(300, 300),
                end: pt(300, 200),
            }),
            Some(UiAction::DismissLibraryModal)
        );
        assert_eq!(
            map.route_gesture(GestureEvent::Swipe {
                contact: id,
                direction: SwipeDirection::Left,
                start: pt(300, 300),
                end: pt(200, 300),
            }),
            None
        );

        let plate = HitMap::empty_plate(
            crate::DisplayOrientation::PortraitButtonsLeft,
            crate::AppView::Reading,
        );
        assert_eq!(plate.modal, TouchModal::Plate);
        assert_eq!(plate.frame_width, display::HEIGHT as u16);
        assert_eq!(plate.frame_height, display::WIDTH as u16);
        assert_eq!(
            plate.route_gesture(GestureEvent::Tap {
                contact: id,
                start: pt(100, 100),
                end: pt(100, 100),
            }),
            None
        );
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn edge_slide_geometry_step_thresholds_and_boundaries() {
        // Strip boundaries: width = 480 -> left is x < 56 (0..=55), right is x >= 424 (424..=479).
        // Vertical dominance: ady >= 24 && ady > adx * 2.
        let mut rec = TouchRecognizer::with_config(GestureConfig {
            edge_slide_enabled: true,
            ..GestureConfig::DEFAULT
        })
        .unwrap();

        // x = 55 claims Left; x = 56 is interior and produces a vertical Swipe.
        assert_eq!(rec.down(pt(55, 300), 10, 1, 480, None), None);
        assert!(matches!(
            rec.move_to(pt(55, 276), 20),
            Some(GestureEvent::EdgeSlideStart {
                side: EdgeSide::Left,
                total_dy: -24,
                ..
            })
        ));
        assert!(matches!(
            rec.up(Some(pt(55, 276)), 30),
            Some(GestureEvent::EdgeSlideEnd {
                side: EdgeSide::Left,
                total_dy: -24,
                reason: EdgeSlideEndReason::Released,
                ..
            })
        ));

        assert_eq!(rec.down(pt(56, 300), 40, 1, 480, None), None);
        assert_eq!(rec.move_to(pt(56, 276), 50), None);
        assert_eq!(
            rec.up(Some(pt(56, 230)), 60),
            Some(GestureEvent::Swipe {
                contact: ContactIdentity {
                    id: 2,
                    frame_epoch: 1
                },
                direction: SwipeDirection::Up,
                start: pt(56, 300),
                end: pt(56, 230),
            })
        );

        // Portrait width = 800 -> right strip starts at 800 - 56 = 744.
        assert_eq!(rec.down(pt(743, 300), 70, 2, 800, None), None);
        assert_eq!(rec.move_to(pt(743, 276), 80), None);
        assert!(matches!(
            rec.up(Some(pt(743, 230)), 90),
            Some(GestureEvent::Swipe {
                direction: SwipeDirection::Up,
                ..
            })
        ));

        assert_eq!(rec.down(pt(744, 300), 100, 2, 800, None), None);
        assert!(matches!(
            rec.move_to(pt(744, 276), 110),
            Some(GestureEvent::EdgeSlideStart {
                side: EdgeSide::Right,
                total_dy: -24,
                ..
            })
        ));
        assert!(matches!(
            rec.up(None, 120),
            Some(GestureEvent::EdgeSlideEnd {
                side: EdgeSide::Right,
                ..
            })
        ));

        // 16 px drift inside edge strip -> Tap; 23 px -> UnrecognizedMotion; 24 px -> EdgeSlide.
        assert_eq!(rec.down(pt(20, 300), 200, 2, 480, None), None);
        assert_eq!(rec.move_to(pt(20, 284), 210), None);
        assert!(matches!(
            rec.up(Some(pt(20, 284)), 220),
            Some(GestureEvent::Tap { .. })
        ));

        assert_eq!(rec.down(pt(20, 300), 230, 2, 480, None), None);
        assert_eq!(rec.move_to(pt(20, 277), 240), None);
        assert!(matches!(
            rec.up(Some(pt(20, 277)), 250),
            Some(GestureEvent::Canceled {
                reason: CancelReason::UnrecognizedMotion,
                ..
            })
        ));

        // Exact vertical dominance boundaries: (adx=11, ady=24) claims; (12, 24) fails; (12, 25) claims.
        assert_eq!(rec.down(pt(20, 300), 300, 2, 480, None), None);
        assert!(matches!(
            rec.move_to(pt(31, 276), 310),
            Some(GestureEvent::EdgeSlideStart { .. })
        ));
        assert!(matches!(
            rec.up(None, 320),
            Some(GestureEvent::EdgeSlideEnd { .. })
        ));

        assert_eq!(rec.down(pt(20, 300), 330, 2, 480, None), None);
        assert_eq!(rec.move_to(pt(32, 276), 340), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        assert!(matches!(
            rec.move_to(pt(32, 275), 350),
            Some(GestureEvent::EdgeSlideStart { total_dy: -25, .. })
        ));
        assert!(matches!(
            rec.up(None, 360),
            Some(GestureEvent::EdgeSlideEnd { .. })
        ));

        // Horizontal 60 px swipe starting inside edge strip stays Swipe::Right.
        assert_eq!(rec.down(pt(10, 300), 400, 2, 480, None), None);
        assert_eq!(rec.move_to(pt(70, 300), 410), None);
        assert!(matches!(
            rec.up(Some(pt(70, 300)), 420),
            Some(GestureEvent::Swipe {
                direction: SwipeDirection::Right,
                ..
            })
        ));

        // Step mapping boundaries: 23->0, 24->1, 79->1, 80->2, 135->2, 136->3.
        for (dy, expected) in [
            (0, 0),
            (-23, 0),
            (-24, 1),
            (-79, 1),
            (-80, 2),
            (-135, 2),
            (-136, 3),
            (23, 0),
            (24, -1),
            (79, -1),
            (80, -2),
            (135, -2),
            (136, -3),
        ] {
            assert_eq!(edge_slide_steps(dy), expected, "dy={dy}");
        }

        // Non-step restored values (e.g. 30 brightness, 40 warmth) preserve in dead zone,
        // advance cleanly to next step above/below, and return to exact start in dead zone.
        assert_eq!(edge_slide_target(EdgeSide::Left, 30, 0), 30);
        assert_eq!(edge_slide_target(EdgeSide::Left, 30, -23), 30);
        assert_eq!(edge_slide_target(EdgeSide::Left, 30, -24), 50);
        assert_eq!(edge_slide_target(EdgeSide::Left, 30, -80), 75);
        assert_eq!(edge_slide_target(EdgeSide::Left, 30, 24), 25);
        assert_eq!(edge_slide_target(EdgeSide::Left, 30, 80), 10);
        assert_eq!(edge_slide_target(EdgeSide::Right, 40, -10), 40);
        assert_eq!(edge_slide_target(EdgeSide::Right, 40, -24), 50);
        assert_eq!(edge_slide_target(EdgeSide::Right, 40, 24), 25);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn edge_slide_session_reversals_clamps_zero_brightness_and_batch_replay() {
        let mut state = crate::ReaderState::boot()
            .with_input_model(crate::UiInputModel::TouchFirst)
            .with_frontlight_available(true)
            .set_frontlight(30, 50);
        state.view = crate::AppView::Reading;

        let mut session = EdgeSlideSession::new();
        let c1 = ContactIdentity {
            id: 1,
            frame_epoch: 10,
        };

        // Start + up 80 (+2 steps from 30 -> 50 -> 75), then clamp at 100 (duplicates return None),
        // then reverse into dead zone (-10 -> restores exact 30), then down (-1 step -> 25).
        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::Left,
                total_dy: -24,
                kind: EdgeSlideKind::Start,
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((50, 50)));
        assert_eq!(eff.finalized_save, None);

        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::Left,
                total_dy: -80,
                kind: EdgeSlideKind::Update,
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((75, 50)));

        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::Left,
                total_dy: -300,
                kind: EdgeSlideKind::Update,
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((100, 50)));

        // Further upward motion while clamped must not emit duplicate PWM updates.
        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::Left,
                total_dy: -400,
                kind: EdgeSlideKind::Update,
            },
            true,
        );
        assert_eq!(eff.pwm_changed, None);

        // Return to dead zone restores non-step start value (30).
        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::Left,
                total_dy: -10,
                kind: EdgeSlideKind::Update,
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((30, 50)));

        // Dragging down 24 px steps from 30 -> 25 and release finalizes once.
        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c1,
                side: EdgeSide::Left,
                total_dy: 24,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((25, 50)));
        assert_eq!(eff.finalized_save, Some(saved_light(25, 50)));
        assert!(eff.ended);
        assert!(!session.is_active());

        // No-op slide (moves out then returns to start before lift) emits 0 finalized save
        // and suppresses redundant PWM publication when entry == exit!
        let c2 = ContactIdentity {
            id: 2,
            frame_epoch: 10,
        };
        let eff = session.apply_batch(
            &mut state,
            EdgeSlideBatch {
                contact: c2,
                side: EdgeSide::Left,
                saw_start: true,
                latest_update_dy: Some(-24),
                end: Some((EdgeSlideEndReason::Released, 0)),
            },
            true,
        );
        assert_eq!(eff.pwm_changed, None);
        assert_eq!(eff.finalized_save, None);
        assert!(eff.ended);
        assert_eq!(state.frontlight_brightness, 25);

        // Starting from Off (0%) with remembered 75%, stepping up to 10% and returning
        // to 0% before lift must preserve remembered brightness = 75%.
        state = state
            .set_frontlight_brightness(75)
            .set_frontlight_brightness(0);
        assert_eq!(state.frontlight_saved_brightness, 75);
        let c2b = ContactIdentity {
            id: 12,
            frame_epoch: 10,
        };
        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c2b,
                side: EdgeSide::Left,
                total_dy: -24,
                kind: EdgeSlideKind::Start,
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((10, 50)));
        assert_eq!(state.frontlight_saved_brightness, 10);
        let eff = session.apply_event(
            &mut state,
            EdgeSlideEvent {
                contact: c2b,
                side: EdgeSide::Left,
                total_dy: 0,
                kind: EdgeSlideKind::End(EdgeSlideEndReason::Released),
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((0, 50)));
        assert_eq!(eff.finalized_save, None);
        assert_eq!(state.frontlight_brightness, 0);
        assert_eq!(state.frontlight_saved_brightness, 75);

        // Warming when brightness == 0 updates warmth but keeps brightness == 0 (never turns light on).
        state = state.set_frontlight(0, 25);
        assert_eq!(state.frontlight_brightness, 0);
        let c3 = ContactIdentity {
            id: 3,
            frame_epoch: 10,
        };
        let eff = session.apply_batch(
            &mut state,
            EdgeSlideBatch {
                contact: c3,
                side: EdgeSide::Right,
                saw_start: true,
                latest_update_dy: Some(-80),
                end: Some((EdgeSlideEndReason::Released, -80)),
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((0, 75)));
        assert_eq!(eff.finalized_save, Some(saved_light(0, 75)));
        assert_eq!(state.frontlight_brightness, 0);
        assert_eq!(state.frontlight_warmth, 75);

        // Stale batch with frame_eligible = false does not mutate state even on Start.
        let c4 = ContactIdentity {
            id: 4,
            frame_epoch: 9,
        };
        let eff = session.apply_batch(
            &mut state,
            EdgeSlideBatch {
                contact: c4,
                side: EdgeSide::Right,
                saw_start: true,
                latest_update_dy: Some(-24),
                end: Some((EdgeSlideEndReason::Released, -24)),
            },
            false,
        );
        assert_eq!(eff.pwm_changed, None);
        assert_eq!(eff.finalized_save, None);
        assert!(eff.ended);
        assert_eq!(state.frontlight_warmth, 75);
    }

    #[test]
    fn touch_and_mailbox_type_sizes_stay_within_budget() {
        assert!(core::mem::size_of::<crate::InputEvent>() <= 8);
        #[cfg(feature = "touch-ui")]
        assert!(core::mem::size_of::<UiAction>() <= 4);
        assert_eq!(core::mem::size_of::<crate::StorageCommand>(), 100);
        #[cfg(feature = "touch-ui")]
        assert_eq!(core::mem::size_of::<crate::RenderRequest>(), 128);
        #[cfg(not(feature = "touch-ui"))]
        assert_eq!(core::mem::size_of::<crate::RenderRequest>(), 120);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn reading_overlay_swipe_policies_and_recognizer_routing() {
        assert_eq!(
            SwipePolicy::READING_HUB.action_for(SwipeDirection::Left),
            Some(UiAction::PageNext)
        );
        assert_eq!(
            SwipePolicy::READING_HUB.action_for(SwipeDirection::Right),
            Some(UiAction::PagePrev)
        );
        assert_eq!(
            SwipePolicy::READING_HUB.action_for(SwipeDirection::Up),
            None
        );
        assert_eq!(
            SwipePolicy::READING_HUB.action_for(SwipeDirection::Down),
            Some(UiAction::DismissReadingOverlay)
        );

        assert_eq!(
            SwipePolicy::DISMISS_READING_OVERLAY.action_for(SwipeDirection::Left),
            None
        );
        assert_eq!(
            SwipePolicy::DISMISS_READING_OVERLAY.action_for(SwipeDirection::Right),
            None
        );
        assert_eq!(
            SwipePolicy::DISMISS_READING_OVERLAY.action_for(SwipeDirection::Up),
            None
        );
        assert_eq!(
            SwipePolicy::DISMISS_READING_OVERLAY.action_for(SwipeDirection::Down),
            Some(UiAction::DismissReadingOverlay)
        );

        for (policy, modal) in [
            (SwipePolicy::READING_HUB, TouchModal::ReadingSheet),
            (SwipePolicy::DISMISS_READING_OVERLAY, TouchModal::TypeSheet),
        ] {
            let mut map = HitMap::EMPTY;
            map.reset(
                crate::DisplayOrientation::PortraitButtonsLeft,
                crate::AppView::Reading,
                modal,
            );
            let control_rect = Rect::new(80, 400, 120, 60);
            let close_rect = Rect::new(368, 352, 96, 56);
            map.push(HitTarget::tap_only(
                control_rect,
                UiAction::OpenView(crate::AppView::Library),
            ));
            map.push(HitTarget::tap_only(
                close_rect,
                UiAction::DismissReadingOverlay,
            ));
            map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
            map.set_swipe(policy);
            map.set_edge_slide_enabled(false);

            let mut rec = TouchRecognizer::new();
            rec.set_edge_slide_enabled(map.edge_slide_enabled);

            // 1. Downward swipe starting directly over a tap control dismisses without activating control.
            let start = TouchPoint::new(120, 420);
            assert_eq!(
                rec.down(start, 10, 1, map.frame_width, Some(control_rect)),
                None
            );
            assert_eq!(rec.move_to(TouchPoint::new(120, 500), 30), None);
            let ev = rec
                .up(Some(TouchPoint::new(120, 500)), 50)
                .expect("down swipe");
            assert_eq!(
                ev,
                GestureEvent::Swipe {
                    contact: ContactIdentity {
                        id: 1,
                        frame_epoch: 1,
                    },
                    direction: SwipeDirection::Down,
                    start,
                    end: TouchPoint::new(120, 500),
                }
            );
            assert_eq!(map.route_gesture(ev), Some(UiAction::DismissReadingOverlay));

            // 2. Downward-dominant diagonal (ady > adx, ady >= swipe_min) -> DismissReadingOverlay.
            let diag_down_start = TouchPoint::new(200, 300);
            rec.down(diag_down_start, 100, 1, map.frame_width, None);
            rec.move_to(TouchPoint::new(230, 380), 120);
            let diag_down = rec.up(Some(TouchPoint::new(230, 380)), 140).unwrap();
            assert_eq!(
                map.route_gesture(diag_down),
                Some(UiAction::DismissReadingOverlay)
            );

            // 3. Horizontal-dominant diagonal (adx >= ady) -> PageNext on hub, None on Type sheet.
            let diag_left_start = TouchPoint::new(250, 300);
            rec.down(diag_left_start, 200, 1, map.frame_width, None);
            rec.move_to(TouchPoint::new(160, 330), 220);
            let diag_left = rec.up(Some(TouchPoint::new(160, 330)), 240).unwrap();
            assert_eq!(
                map.route_gesture(diag_left),
                if modal == TouchModal::ReadingSheet {
                    Some(UiAction::PageNext)
                } else {
                    None
                }
            );

            // 4. Short diagonal (> tap_drift_max_px, < swipe_min_px) -> Canceled -> None.
            let short_start = TouchPoint::new(200, 300);
            rec.down(short_start, 300, 1, map.frame_width, None);
            rec.move_to(TouchPoint::new(230, 330), 320);
            let short_ev = rec.up(Some(TouchPoint::new(230, 330)), 340).unwrap();
            assert_eq!(
                short_ev,
                GestureEvent::Canceled {
                    contact: ContactIdentity {
                        id: 4,
                        frame_epoch: 1,
                    },
                    reason: CancelReason::UnrecognizedMotion,
                }
            );
            assert_eq!(map.route_gesture(short_ev), None);

            // 5. Edge-zone downward swipe with edge_slide_enabled == false emits Swipe(Down), never EdgeSlideStart.
            let edge_start = TouchPoint::new(20, 300);
            rec.down(edge_start, 400, 1, map.frame_width, None);
            assert_eq!(rec.move_to(TouchPoint::new(20, 380), 420), None);
            let edge_ev = rec.up(Some(TouchPoint::new(20, 380)), 440).unwrap();
            assert!(matches!(
                edge_ev,
                GestureEvent::Swipe {
                    direction: SwipeDirection::Down,
                    ..
                }
            ));
            assert_eq!(
                map.route_gesture(edge_ev),
                Some(UiAction::DismissReadingOverlay)
            );

            // 6. Interrupted contact (cancel before lift) suppresses lift.
            rec.down(TouchPoint::new(200, 300), 500, 1, map.frame_width, None);
            rec.move_to(TouchPoint::new(200, 370), 520);
            assert!(matches!(
                rec.cancel(),
                Some(GestureEvent::Canceled {
                    reason: CancelReason::Canceled,
                    ..
                })
            ));
            assert_eq!(rec.up(Some(TouchPoint::new(200, 380)), 540), None);
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn hit_map_push_inert_swallows_taps_holds_and_all_swipes_starting_inside() {
        let mut map = HitMap::EMPTY;
        map.reset(
            crate::DisplayOrientation::PortraitButtonsLeft,
            crate::AppView::Reading,
            TouchModal::ReadingSheet,
        );
        let control = Rect::new(40, 500, 180, 60);
        let normal_swallow = Rect::new(40, 420, 400, 60);
        let inert = Rect::new(40, 680, 400, 64);
        map.push(HitTarget::tap_only(
            control,
            UiAction::OpenView(crate::AppView::Library),
        ));
        map.push(HitTarget::swallow(normal_swallow));
        map.push_inert(inert);
        map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
        map.set_swipe(SwipePolicy::READING_HUB);

        let id = ContactIdentity {
            id: 1,
            frame_epoch: 1,
        };
        let inert_pt = pt(120, 710);
        assert!(map.swallows_swipe_at(inert_pt));
        assert!(!map.swallows_swipe_at(pt(120, 520)));
        assert!(!map.swallows_swipe_at(pt(120, 450)));
        assert!(!map.swallows_swipe_at(pt(120, 40)));

        // Taps and holds inside the inert rect route to None (not outside_tap).
        assert_eq!(
            map.route_gesture(GestureEvent::Tap {
                contact: id,
                start: inert_pt,
                end: inert_pt,
            }),
            None
        );
        assert_eq!(
            map.route_gesture(GestureEvent::LongPress {
                contact: id,
                start: inert_pt,
                current: inert_pt,
            }),
            None
        );

        // Swipes in all 4 directions starting inside the inert rect route to None.
        for (dir, end) in [
            (SwipeDirection::Up, pt(120, 600)),
            (SwipeDirection::Down, pt(120, 790)),
            (SwipeDirection::Left, pt(20, 710)),
            (SwipeDirection::Right, pt(260, 710)),
        ] {
            assert_eq!(
                map.route_gesture(GestureEvent::Swipe {
                    contact: id,
                    direction: dir,
                    start: inert_pt,
                    end,
                }),
                None,
                "inert target must swallow {dir:?} swipe"
            );
        }

        // Swipes starting outside the inert rect still route through SwipePolicy,
        // even when dragging into the inert rect.
        assert_eq!(
            map.route_gesture(GestureEvent::Swipe {
                contact: id,
                direction: SwipeDirection::Down,
                start: pt(120, 520),
                end: inert_pt,
            }),
            Some(UiAction::DismissReadingOverlay)
        );
        assert_eq!(
            map.route_gesture(GestureEvent::Swipe {
                contact: id,
                direction: SwipeDirection::Down,
                start: pt(120, 450),
                end: inert_pt,
            }),
            Some(UiAction::DismissReadingOverlay)
        );
        assert_eq!(
            map.route_gesture(GestureEvent::Swipe {
                contact: id,
                direction: SwipeDirection::Left,
                start: pt(300, 450),
                end: pt(100, 450),
            }),
            Some(UiAction::PageNext)
        );

        // Empty inert rect is a no-op; reset and overflow clear swipe_swallow_mask.
        let prev_len = map.len();
        map.push_inert(Rect::new(0, 0, 0, 10));
        assert_eq!(map.len(), prev_len);

        map.reset(
            crate::DisplayOrientation::PortraitButtonsLeft,
            crate::AppView::Reading,
            TouchModal::TypeSheet,
        );
        assert!(!map.swallows_swipe_at(inert_pt));
        map.push(HitTarget::tap_only(
            Rect::new(368, 352, 96, 56),
            UiAction::DismissReadingOverlay,
        ));
        map.push_inert(inert);
        assert!(map.swallows_swipe_at(inert_pt));
        // Overflowing via push_inert fails closed.
        for i in map.len()..MAX_HIT_TARGETS {
            map.push(HitTarget::swallow(Rect::new(0, i as u16, 10, 1)));
        }
        assert!(!map.overflowed());
        map.push_inert(inert);
        assert!(map.overflowed());
        assert!(!map.swallows_swipe_at(inert_pt));
    }

    const BRIGHTNESS_TRACK: Rect = Rect::new(88, 600, 304, 64);
    const WARMTH_TRACK: Rect = Rect::new(88, 664, 304, 64);

    /// A recognizer on a frame with both hub tracks. Each rule runs from
    /// x 100 to x 379, so x 170, 240 and 310 read 251, 502 and 753.
    fn track_recognizer() -> TouchRecognizer {
        let mut rec = TouchRecognizer::new();
        rec.set_light_tracks(LightTracks {
            brightness: BRIGHTNESS_TRACK,
            warmth: WARMTH_TRACK,
        });
        rec
    }

    fn track_contact(id: u32) -> ContactIdentity {
        ContactIdentity { id, frame_epoch: 9 }
    }

    #[test]
    fn a_track_position_runs_from_one_end_of_the_rule_to_the_other() {
        assert_eq!(light_track_permille(BRIGHTNESS_TRACK, 100), 0);
        assert_eq!(light_track_permille(BRIGHTNESS_TRACK, 379), 1000);
        assert_eq!(light_track_permille(BRIGHTNESS_TRACK, 240), 502);
        // The margins at both ends, and anything past them, read as the end.
        for x in [0, 88, 99] {
            assert_eq!(light_track_permille(BRIGHTNESS_TRACK, x), 0, "x {x}");
        }
        for x in [380, 391, 479] {
            assert_eq!(light_track_permille(BRIGHTNESS_TRACK, x), 1000, "x {x}");
        }
        // Positions never run backward as the finger moves right.
        let mut last = 0;
        for x in 88..392 {
            let at = light_track_permille(BRIGHTNESS_TRACK, x);
            assert!(at >= last, "x {x}");
            last = at;
        }
        // A track too narrow for its margins uses its whole width.
        let narrow = Rect::new(10, 0, 20, 64);
        assert_eq!(light_track_permille(narrow, 10), 0);
        assert_eq!(light_track_permille(narrow, 29), 1000);
        assert_eq!(light_track_permille(Rect::new(10, 0, 0, 64), 10), 0);
    }

    #[test]
    fn a_drag_on_a_light_track_follows_the_finger() {
        let mut rec = track_recognizer();
        assert_eq!(rec.down(pt(170, 632), 0, 9, 480, None), None);
        // Up to the tap drift the contact can still be a tap.
        assert_eq!(rec.move_to(pt(186, 640), 20), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);

        assert_eq!(
            rec.move_to(pt(240, 640), 40),
            Some(GestureEvent::EdgeSlideStart {
                contact: track_contact(1),
                side: EdgeSide::BrightnessTrack,
                start: pt(170, 632),
                current: pt(240, 640),
                total_dy: 502,
            })
        );
        assert_eq!(
            rec.phase(),
            RecognizerPhase::Sliding(EdgeSide::BrightnessTrack)
        );
        assert_eq!(
            rec.move_to(pt(310, 650), 60),
            Some(GestureEvent::EdgeSlideUpdate {
                contact: track_contact(1),
                side: EdgeSide::BrightnessTrack,
                start: pt(170, 632),
                current: pt(310, 650),
                delta_y: 251,
                total_dy: 753,
            })
        );
        // Moving up or down alone changes nothing.
        assert_eq!(rec.move_to(pt(310, 610), 80), None);
        assert_eq!(
            rec.up(None, 100),
            Some(GestureEvent::EdgeSlideEnd {
                contact: track_contact(1),
                side: EdgeSide::BrightnessTrack,
                start: pt(170, 632),
                end: pt(310, 610),
                total_dy: 753,
                reason: EdgeSlideEndReason::Released,
            })
        );
        assert!(rec.is_idle());
    }

    #[test]
    fn a_drag_that_leaves_the_track_keeps_following_and_stops_at_the_ends() {
        let mut rec = track_recognizer();
        rec.down(pt(170, 696), 0, 9, 480, None);
        assert!(matches!(
            rec.move_to(pt(240, 696), 20),
            Some(GestureEvent::EdgeSlideStart {
                side: EdgeSide::WarmthTrack,
                total_dy: 502,
                ..
            })
        ));
        // Far above the hub and past the right end of the rule.
        assert!(matches!(
            rec.move_to(pt(470, 120), 40),
            Some(GestureEvent::EdgeSlideUpdate {
                side: EdgeSide::WarmthTrack,
                total_dy: 1000,
                ..
            })
        ));
        // Over the other track and past the left end.
        assert!(matches!(
            rec.move_to(pt(20, 632), 60),
            Some(GestureEvent::EdgeSlideUpdate {
                side: EdgeSide::WarmthTrack,
                total_dy: 0,
                ..
            })
        ));
        assert!(matches!(
            rec.up(None, 80),
            Some(GestureEvent::EdgeSlideEnd {
                side: EdgeSide::WarmthTrack,
                total_dy: 0,
                reason: EdgeSlideEndReason::Released,
                ..
            })
        ));
    }

    #[test]
    fn a_tap_on_a_light_track_sets_the_value_under_it() {
        let mut rec = track_recognizer();
        rec.down(pt(310, 632), 0, 9, 480, None);
        assert_eq!(
            rec.up(None, 60),
            Some(GestureEvent::EdgeSlideEnd {
                contact: track_contact(1),
                side: EdgeSide::BrightnessTrack,
                start: pt(310, 632),
                end: pt(310, 632),
                total_dy: 753,
                reason: EdgeSlideEndReason::Released,
            })
        );

        // A tap that drifts keeps the value it landed on.
        rec.down(pt(310, 632), 100, 9, 480, None);
        assert_eq!(rec.move_to(pt(322, 640), 120), None);
        assert!(matches!(
            rec.up(None, 140),
            Some(GestureEvent::EdgeSlideEnd {
                total_dy: 753,
                reason: EdgeSlideEndReason::Released,
                ..
            })
        ));

        // A lift that is the first sample past the drift sets the value there.
        rec.down(pt(170, 632), 200, 9, 480, None);
        assert!(matches!(
            rec.up(Some(pt(240, 632)), 240),
            Some(GestureEvent::EdgeSlideEnd {
                total_dy: 502,
                reason: EdgeSlideEndReason::Released,
                ..
            })
        ));
    }

    #[test]
    fn a_contact_on_a_light_track_is_never_a_swipe_or_a_hold() {
        // A hold target under the track does not arm a long press.
        let mut rec = track_recognizer();
        rec.down(pt(240, 632), 0, 9, 480, Some(BRIGHTNESS_TRACK));
        assert_eq!(rec.tick(1_000), None);
        assert_eq!(rec.phase(), RecognizerPhase::Tracking);
        let _ = rec.up(None, 1_100);

        // Straight down off the hub would be a dismiss swipe anywhere else.
        rec.down(pt(240, 632), 2_000, 9, 480, None);
        assert_eq!(rec.move_to(pt(244, 760), 2_040), None);
        assert_eq!(
            rec.up(None, 2_080),
            Some(GestureEvent::Canceled {
                contact: track_contact(2),
                reason: CancelReason::UnrecognizedMotion,
            })
        );

        // The same motion beside the tracks is still a swipe.
        rec.down(pt(40, 500), 3_000, 9, 480, None);
        assert_eq!(rec.move_to(pt(44, 628), 3_040), None);
        assert!(matches!(
            rec.up(None, 3_080),
            Some(GestureEvent::Swipe {
                direction: SwipeDirection::Down,
                ..
            })
        ));
    }

    #[test]
    fn a_canceled_track_drag_ends_at_the_last_position() {
        let mut rec = track_recognizer();
        rec.down(pt(170, 632), 0, 9, 480, None);
        rec.move_to(pt(310, 632), 20);
        assert_eq!(
            rec.cancel(),
            Some(GestureEvent::EdgeSlideEnd {
                contact: track_contact(1),
                side: EdgeSide::BrightnessTrack,
                start: pt(170, 632),
                end: pt(310, 632),
                total_dy: 753,
                reason: EdgeSlideEndReason::Canceled(CancelReason::Canceled),
            })
        );
        assert!(rec.is_stale());

        // A finger that stops for the stationary limit ends the drag too.
        let mut rec = track_recognizer();
        rec.down(pt(170, 632), 0, 9, 480, None);
        rec.move_to(pt(240, 632), 20);
        assert!(matches!(
            rec.tick(20 + GestureConfig::DEFAULT.max_stationary_hold_ms),
            Some(GestureEvent::EdgeSlideEnd {
                total_dy: 502,
                reason: EdgeSlideEndReason::Canceled(CancelReason::StationaryTimeout),
                ..
            })
        ));
    }

    #[test]
    fn a_frame_without_tracks_reads_the_same_contact_as_before() {
        let mut rec = TouchRecognizer::new();
        rec.down(pt(170, 632), 0, 9, 480, None);
        rec.move_to(pt(310, 632), 20);
        assert!(matches!(
            rec.up(None, 40),
            Some(GestureEvent::Swipe {
                direction: SwipeDirection::Right,
                ..
            })
        ));

        // Tracks set for the next frame do not change a contact already down.
        rec.down(pt(170, 632), 100, 9, 480, None);
        rec.set_light_tracks(LightTracks {
            brightness: BRIGHTNESS_TRACK,
            warmth: WARMTH_TRACK,
        });
        rec.move_to(pt(310, 632), 120);
        assert!(matches!(
            rec.up(None, 140),
            Some(GestureEvent::Swipe { .. })
        ));
    }

    #[cfg(feature = "touch-ui")]
    fn hub_light_state(brightness: u8, warmth: u8) -> crate::ReaderState {
        let mut state = crate::ReaderState::boot()
            .with_input_model(crate::UiInputModel::TouchFirst)
            .with_frontlight_available(true)
            .set_frontlight(brightness, warmth);
        state.view = crate::AppView::Reading;
        state.reading_overlay = crate::ReadingOverlay::TouchHub;
        state
    }

    #[cfg(feature = "touch-ui")]
    fn track_event(id: u32, side: EdgeSide, permille: i16, kind: EdgeSlideKind) -> EdgeSlideEvent {
        EdgeSlideEvent {
            contact: track_contact(id),
            side,
            total_dy: permille,
            kind,
        }
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn track_levels_round_to_the_nearest_percent_and_back() {
        assert_eq!(light_track_level(0), 0);
        assert_eq!(light_track_level(4), 0);
        assert_eq!(light_track_level(5), 1);
        assert_eq!(light_track_level(502), 50);
        assert_eq!(light_track_level(994), 99);
        assert_eq!(light_track_level(995), 100);
        assert_eq!(light_track_level(1000), 100);
        assert_eq!(light_track_level(u16::MAX), 100);
        // Every level a track can show reads back as itself.
        for level in 0..=100 {
            assert_eq!(light_track_level(light_level_permille(level)), level);
            assert_eq!(
                light_track_target(level, light_level_permille(level)),
                level
            );
        }
        assert_eq!(light_level_permille(200), 1000);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_finger_resting_between_two_levels_does_not_flip_them() {
        // Leaving a level takes the next level's own mark, either way.
        assert_eq!(light_track_target(50, 509), 50);
        assert_eq!(light_track_target(50, 510), 51);
        assert_eq!(light_track_target(50, 491), 50);
        assert_eq!(light_track_target(50, 490), 49);
        // So a finger wavering around 505 keeps whichever level it came to.
        for permille in [504, 506, 503, 507, 505] {
            assert_eq!(light_track_target(50, permille), 50);
            assert_eq!(light_track_target(51, permille), 51);
        }
        // A jump lands on the nearest percent, and both ends are reachable.
        assert_eq!(light_track_target(50, 753), 75);
        assert_eq!(light_track_target(1, 0), 0);
        assert_eq!(light_track_target(99, 1000), 100);
        assert_eq!(light_track_target(200, u16::MAX), 100);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_track_drag_sets_the_level_under_the_finger_and_saves_once() {
        let mut state = hub_light_state(50, 50);
        let mut session = EdgeSlideSession::new();
        let side = EdgeSide::BrightnessTrack;

        // The drag starts on the level already set, so nothing changes yet.
        let eff = session.apply_event(
            &mut state,
            track_event(1, side, 502, EdgeSlideKind::Start),
            true,
        );
        assert_eq!(eff, EdgeSlideEffect::NONE);
        assert!(session.is_active());

        let eff = session.apply_event(
            &mut state,
            track_event(1, side, 753, EdgeSlideKind::Update),
            true,
        );
        assert_eq!(eff.pwm_changed, Some((75, 50)));
        assert_eq!(eff.finalized_save, None);
        // A move short of the next percent sends nothing.
        let eff = session.apply_event(
            &mut state,
            track_event(1, side, 758, EdgeSlideKind::Update),
            true,
        );
        assert_eq!(eff, EdgeSlideEffect::NONE);

        let eff = session.apply_event(
            &mut state,
            track_event(
                1,
                side,
                1000,
                EdgeSlideKind::End(EdgeSlideEndReason::Released),
            ),
            true,
        );
        assert_eq!(eff.pwm_changed, Some((100, 50)));
        assert_eq!(eff.finalized_save, Some(saved_light(100, 50)));
        assert_eq!(eff.finalized_side, Some(side));
        assert!(eff.ended);
        assert!(!session.is_active());
        assert_eq!(state.frontlight_brightness, 100);
        assert_eq!(state.frontlight_warmth, 50);

        // A late event for the finished contact is ignored.
        let eff = session.apply_event(
            &mut state,
            track_event(1, side, 0, EdgeSlideKind::Update),
            true,
        );
        assert_eq!(eff, EdgeSlideEffect::NONE);
        assert_eq!(state.frontlight_brightness, 100);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_tap_on_a_track_and_a_coalesced_drag_each_save_once() {
        let mut state = hub_light_state(50, 50);
        let mut session = EdgeSlideSession::new();

        // A tap arrives as a release with no start before it.
        let eff = session.apply_event(
            &mut state,
            track_event(
                1,
                EdgeSide::WarmthTrack,
                251,
                EdgeSlideKind::End(EdgeSlideEndReason::Released),
            ),
            true,
        );
        assert_eq!(eff.pwm_changed, Some((50, 25)));
        assert_eq!(eff.finalized_save, Some(saved_light(50, 25)));
        assert_eq!(eff.finalized_side, Some(EdgeSide::WarmthTrack));
        assert!(eff.ended && !session.is_active());

        // A tap on the level already set saves nothing.
        let eff = session.apply_event(
            &mut state,
            track_event(
                2,
                EdgeSide::WarmthTrack,
                251,
                EdgeSlideKind::End(EdgeSlideEndReason::Released),
            ),
            true,
        );
        assert_eq!(eff.pwm_changed, None);
        assert_eq!(eff.finalized_save, None);
        assert!(eff.ended);

        // A whole drag that the mailbox folded into one batch.
        let eff = session.apply_batch(
            &mut state,
            EdgeSlideBatch {
                contact: track_contact(3),
                side: EdgeSide::BrightnessTrack,
                saw_start: true,
                latest_update_dy: Some(753),
                end: Some((EdgeSlideEndReason::Released, 200)),
            },
            true,
        );
        assert_eq!(eff.pwm_changed, Some((20, 25)));
        assert_eq!(eff.finalized_save, Some(saved_light(20, 25)));
        assert_eq!(state.frontlight_brightness, 20);
    }

    /// The hub keeps its frame through a light repaint when every target
    /// and track stays put, whatever its minus and plus do.
    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_hub_map_lays_out_like_itself_at_another_light_level() {
        let step = UiAction::StepFrontlight {
            warmth: false,
            up: false,
        };
        let minus = Rect::new(40, 600, 56, 56);
        let hub = |live: bool, track: Rect| {
            let mut map = HitMap::EMPTY;
            map.reset(
                crate::DisplayOrientation::PortraitButtonsLeft,
                crate::AppView::Reading,
                TouchModal::ReadingSheet,
            );
            map.push(if live {
                HitTarget::tap_only(minus, step)
            } else {
                HitTarget::swallow(minus)
            });
            map.push_light_track(false, track);
            map.set_outside_tap(Some(UiAction::DismissReadingOverlay));
            map
        };
        let track = Rect::new(96, 600, 288, 56);
        let lit = hub(true, track);
        assert!(lit.is_hub_with_light_tracks());
        assert!(lit.lays_out_like(&hub(false, track)));
        assert!(!lit.lays_out_like(&hub(true, Rect::new(96, 600, 280, 56))));
        let mut more = hub(true, track);
        more.push(HitTarget::swallow(Rect::new(0, 0, 10, 10)));
        assert!(!lit.lays_out_like(&more));
        let mut plain = hub(true, track);
        plain.set_outside_tap(None);
        assert!(!lit.lays_out_like(&plain));

        // A hub with no light rows, and a sheet that is not the hub's, are
        // not carried.
        let mut dark = HitMap::EMPTY;
        dark.reset(
            crate::DisplayOrientation::PortraitButtonsLeft,
            crate::AppView::Reading,
            TouchModal::ReadingSheet,
        );
        assert!(!dark.is_hub_with_light_tracks());
        assert!(!HitMap::EMPTY.is_hub_with_light_tracks());

        // A slide on a track says so until it ends.
        let mut state = hub_light_state(50, 50);
        let mut session = EdgeSlideSession::new();
        assert!(!session.track_active());
        session.apply_event(
            &mut state,
            track_event(1, EdgeSide::BrightnessTrack, 502, EdgeSlideKind::Start),
            true,
        );
        assert!(session.track_active());
        session.apply_event(
            &mut state,
            track_event(
                1,
                EdgeSide::BrightnessTrack,
                502,
                EdgeSlideKind::End(EdgeSlideEndReason::Released),
            ),
            true,
        );
        assert!(!session.track_active());
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn dragging_brightness_to_off_remembers_the_level_the_drag_began_at() {
        let mut state = hub_light_state(50, 50);
        let mut session = EdgeSlideSession::new();
        let side = EdgeSide::BrightnessTrack;

        session.apply_event(
            &mut state,
            track_event(1, side, 400, EdgeSlideKind::Start),
            true,
        );
        assert_eq!(state.frontlight_brightness, 40);
        session.apply_event(
            &mut state,
            track_event(1, side, 100, EdgeSlideKind::Update),
            true,
        );
        assert_eq!(state.frontlight_saved_brightness, 10);
        let eff = session.apply_event(
            &mut state,
            track_event(1, side, 0, EdgeSlideKind::End(EdgeSlideEndReason::Released)),
            true,
        );
        assert_eq!(eff.finalized_save, Some(saved_light(0, 50)));
        assert_eq!(state.frontlight_brightness, 0);
        assert_eq!(state.frontlight_saved_brightness, 50);

        // From off, up and back to off keeps that level and saves nothing.
        session.apply_event(
            &mut state,
            track_event(2, side, 200, EdgeSlideKind::Start),
            true,
        );
        assert_eq!(state.frontlight_brightness, 20);
        assert_eq!(state.frontlight_saved_brightness, 20);
        let eff = session.apply_event(
            &mut state,
            track_event(2, side, 0, EdgeSlideKind::End(EdgeSlideEndReason::Released)),
            true,
        );
        assert_eq!(eff.pwm_changed, Some((0, 50)));
        assert_eq!(eff.finalized_save, None);
        assert_eq!(state.frontlight_saved_brightness, 50);

        // The Home double tap brings the remembered level back.
        let lit = state.apply_input(
            crate::ReducerContext::new(1, 3),
            crate::InputEvent::ToggleFrontlight {
                battery_percent: 80,
            },
        );
        assert_eq!(lit.frontlight_brightness, 50);

        // Warmth has no off, and dragging it at brightness 0 leaves the light off.
        let eff = session.apply_event(
            &mut state,
            track_event(
                3,
                EdgeSide::WarmthTrack,
                1000,
                EdgeSlideKind::End(EdgeSlideEndReason::Released),
            ),
            true,
        );
        assert_eq!(eff.finalized_save, Some(saved_light(0, 100)));
        assert_eq!(state.frontlight_brightness, 0);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn an_interrupted_track_drag_keeps_the_last_accepted_value() {
        let side = EdgeSide::BrightnessTrack;

        // A canceled end carries a position, and that position is not applied.
        let mut state = hub_light_state(50, 50);
        let mut session = EdgeSlideSession::new();
        session.apply_event(
            &mut state,
            track_event(1, side, 753, EdgeSlideKind::Start),
            true,
        );
        let eff = session.apply_event(
            &mut state,
            track_event(
                1,
                side,
                0,
                EdgeSlideKind::End(EdgeSlideEndReason::Canceled(CancelReason::Canceled)),
            ),
            true,
        );
        assert_eq!(eff.pwm_changed, None);
        assert_eq!(eff.finalized_save, Some(saved_light(75, 50)));
        assert_eq!(state.frontlight_brightness, 75);

        // The hub closing under the finger stops the drag where it was.
        let mut state = hub_light_state(50, 50);
        let mut session = EdgeSlideSession::new();
        session.apply_event(
            &mut state,
            track_event(2, side, 753, EdgeSlideKind::Start),
            true,
        );
        assert!(session.surface_holds(&state));
        state.reading_overlay = crate::ReadingOverlay::None;
        assert!(!session.surface_holds(&state));
        let eff = session.apply_event(
            &mut state,
            track_event(2, side, 1000, EdgeSlideKind::Update),
            true,
        );
        assert_eq!(eff, EdgeSlideEffect::NONE);
        let eff = session.force_finalize(&state);
        assert_eq!(eff.finalized_save, Some(saved_light(75, 50)));
        assert_eq!(eff.finalized_side, Some(side));
        assert!(session.surface_holds(&state), "nothing is left to outlast");

        // A frame that is no longer the one touched refuses the release.
        let mut state = hub_light_state(50, 50);
        let mut session = EdgeSlideSession::new();
        session.apply_event(
            &mut state,
            track_event(3, side, 753, EdgeSlideKind::Start),
            true,
        );
        let eff = session.apply_event(
            &mut state,
            track_event(
                3,
                side,
                1000,
                EdgeSlideKind::End(EdgeSlideEndReason::Released),
            ),
            false,
        );
        assert_eq!(eff.pwm_changed, None);
        assert_eq!(eff.finalized_save, Some(saved_light(75, 50)));
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_track_drag_needs_the_hub_and_an_edge_slide_needs_a_bare_page() {
        let hub = hub_light_state(50, 50);
        let mut bare = hub;
        bare.reading_overlay = crate::ReadingOverlay::None;
        assert!(hub.touch_light_slide_eligible(EdgeSide::BrightnessTrack));
        assert!(hub.touch_light_slide_eligible(EdgeSide::WarmthTrack));
        assert!(!hub.touch_light_slide_eligible(EdgeSide::Left));
        assert!(bare.touch_light_slide_eligible(EdgeSide::Left));
        assert!(!bare.touch_light_slide_eligible(EdgeSide::WarmthTrack));
        assert!(!hub
            .with_frontlight_available(false)
            .touch_light_slide_eligible(EdgeSide::BrightnessTrack));

        // A track event against a bare page changes nothing.
        let mut state = bare;
        let mut session = EdgeSlideSession::new();
        for kind in [
            EdgeSlideKind::Start,
            EdgeSlideKind::Update,
            EdgeSlideKind::End(EdgeSlideEndReason::Released),
        ] {
            let eff = session.apply_event(
                &mut state,
                track_event(1, EdgeSide::BrightnessTrack, 1000, kind),
                true,
            );
            assert_eq!(eff.pwm_changed, None);
            assert_eq!(eff.finalized_save, None);
        }
        assert_eq!(state, bare);
    }

    #[cfg(feature = "touch-ui")]
    #[test]
    fn a_hit_map_holds_its_light_tracks_until_reset_or_overflow() {
        let mut map = HitMap::EMPTY;
        map.reset(
            crate::DisplayOrientation::PortraitButtonsLeft,
            crate::AppView::Reading,
            TouchModal::ReadingSheet,
        );
        assert_eq!(map.light_tracks(), LightTracks::NONE);
        assert!(!map.has_light_track(EdgeSide::BrightnessTrack));

        map.push_light_track(false, BRIGHTNESS_TRACK);
        map.push_light_track(true, WARMTH_TRACK);
        map.push_light_track(true, Rect::new(0, 0, 0, 64));
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.light_tracks(),
            LightTracks {
                brightness: BRIGHTNESS_TRACK,
                warmth: WARMTH_TRACK,
            }
        );
        assert!(map.has_light_track(EdgeSide::BrightnessTrack));
        assert!(map.has_light_track(EdgeSide::WarmthTrack));
        assert!(!map.has_light_track(EdgeSide::Left));
        assert_eq!(
            map.light_tracks().at(pt(240, 700)),
            Some((EdgeSide::WarmthTrack, WARMTH_TRACK))
        );
        assert_eq!(map.light_tracks().at(pt(40, 700)), None);
        // The bounds swallow a tap and a swipe that starts on them.
        assert!(map.swallows_swipe_at(pt(240, 632)));
        assert_eq!(
            map.hit_test(pt(240, 632)),
            HitResult::Target(HitTarget::swallow(BRIGHTNESS_TRACK))
        );

        // A map with other tracks does not route like this one.
        let mut other = map;
        other.reset(
            crate::DisplayOrientation::PortraitButtonsLeft,
            crate::AppView::Reading,
            TouchModal::ReadingSheet,
        );
        other.push_inert(BRIGHTNESS_TRACK);
        other.push_inert(WARMTH_TRACK);
        assert_eq!(other.light_tracks(), LightTracks::NONE);
        assert!(!map.routes_like(&other));

        for i in map.len()..=MAX_HIT_TARGETS {
            map.push(HitTarget::swallow(Rect::new(0, i as u16, 10, 1)));
        }
        assert!(map.overflowed());
        assert_eq!(map.light_tracks(), LightTracks::NONE);
        assert!(!map.has_light_track(EdgeSide::BrightnessTrack));
    }
}
