//! Host-driven bench control (`BENCH_SCENARIO=remote`, `bench-selftest`
//! builds only, and kept out of release builds with them).
//!
//! Every other bench scenario is compiled in and runs itself, because the
//! firmware read no serial and a flash was the only control channel. That
//! leaves a check nobody wrote a scenario for to a person holding the
//! device. This module is the other half: the host sends one line, the
//! `remote` scenario injects the key or touch it names through the same
//! seams the compiled scenarios use, and answers once the render settles.
//! The host can also ask for the frame the panel was last given, so a
//! check can read the screen without a camera.
//!
//! This file holds what needs no hardware: the line grammar, the touch
//! contact script, the frame encoding and the small mailboxes between the
//! tasks. The scenario loop lives in [`crate::bench_selftest`], where the
//! injection helpers are. Each board owns its serial reader and hands
//! bytes to [`LineBuffer`].
//!
//! # Wire format
//!
//! Host to device, one line, at most [`LINE_MAX`] bytes before the newline:
//!
//! ```text
//! @<seq> state               report the view, and change nothing
//! @<seq> ping                the same, and count as activity, which
//!                             pushes the idle sleep out
//! @<seq> key <name>           one raw key, as a finger would press it
//! @<seq> act <name>           a logical action, mapped through the saved
//!                             orientation and front pair (and to a touch
//!                             action on a touch-first board)
//! @<seq> hold <name> <ms>     a raw key held, with the repeats a held key sends
//! @<seq> tap <x> <y> [<ms>]   a touch contact at frame coordinates
//! @<seq> quiet [<ms>]         wait until nothing has painted for <ms>
//!                             and the app has nothing in flight
//! @<seq> fb                   dump the frame the panel was last given
//! ```
//!
//! Names are `power back confirm previous next page-previous page-next`.
//! A line that does not start with `@` is not a command and is ignored, so
//! terminal noise cannot press a key.
//!
//! Device to host, one `remote:` line per command, carrying the same `seq`:
//!
//! ```text
//! remote: seq=7 ok=1 verb=key settled=1 view=reading page=12 sel=-1 depth=0 busy=0 touch=0 t_ms=48213
//! remote: seq=8 ok=0 err=bad-argument
//! ```
//!
//! An input waits for work already in flight before it is sent, so
//! `settled=1` means a render settled after it. `busy=1` says the app still
//! has a render, a book open or storage work in flight at the reply; the
//! reader ignores input while a book opens, so send `quiet` first. A `tap`
//! reply also carries `acted=`: 0 when the contact resolved to no action,
//! in which case nothing will paint and the reply does not wait.
//!
//! A frame dump puts one `fb:` line per pixel row ahead of its reply, top
//! row first, in frame coordinates (the orientation the reader sees):
//!
//! ```text
//! fb: <seq> <row> <base64 of the packed row>
//! fb: <seq> <row> =
//! ```
//!
//! A packed row is MSB first with 1 for white, and `=` stands for "the same
//! bytes as the row above", which is most of a page of text. The reply's
//! `crc=` is the CRC-32 of every packed row in order.
//!
//! A frame that holds gray, as a reading page does on a board with a gray
//! plane, sends that plane next as `fg:` lines in the same form. A clear bit
//! there is a gray pixel, and the reply carries `gcrc=` for those rows.
//! Black hides the gray under it, so a pixel is clear in one plane at most.

#[cfg(feature = "touch-ui")]
use core::cell::Cell;

use app_core::Button;
#[cfg(feature = "touch-ui")]
use critical_section::Mutex;
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use portable_atomic::{AtomicU32, Ordering};

use crate::runtime_log;

/// Printed in the `remote: ready` line so a host can refuse a firmware it
/// does not speak.
pub const PROTOCOL_VERSION: u8 = 1;

/// Longest command line accepted, without its newline. The longest valid
/// command (`@65535 hold page-previous 10000`) is 32 bytes.
pub const LINE_MAX: usize = 48;

const HOLD_MAX_MS: u16 = 10_000;
const TAP_DEFAULT_MS: u16 = 60;
const TAP_MAX_MS: u16 = 5_000;
const QUIET_DEFAULT_MS: u16 = 1_500;
const QUIET_MAX_MS: u16 = 30_000;

/// One accepted command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub seq: u16,
    pub verb: Verb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    State,
    Ping,
    Key(Button),
    Act(Button),
    Hold { key: Button, ms: u16 },
    Tap { x: u16, y: u16, ms: u16 },
    Quiet { ms: u16 },
    Fb,
}

impl Verb {
    pub const fn name(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Ping => "ping",
            Self::Key(_) => "key",
            Self::Act(_) => "act",
            Self::Hold { .. } => "hold",
            Self::Tap { .. } => "tap",
            Self::Quiet { .. } => "quiet",
            Self::Fb => "fb",
        }
    }
}

/// Why a command line was refused. The word goes back to the host as
/// `err=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    BadSeq,
    UnknownVerb,
    BadArgument,
    TooLong,
    Unsupported,
    Busy,
    Timeout,
}

impl Reject {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BadSeq => "bad-seq",
            Self::UnknownVerb => "unknown-verb",
            Self::BadArgument => "bad-argument",
            Self::TooLong => "too-long",
            Self::Unsupported => "unsupported",
            Self::Busy => "busy",
            Self::Timeout => "timeout",
        }
    }
}

/// A refused command line. `seq` is absent when the line was cut short or
/// its number did not parse, so the host cannot pair the reply and has to
/// treat it as answering whatever it sent last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub seq: Option<u16>,
    pub reason: Reject,
}

pub type Parsed = Result<Command, Rejection>;

pub const fn button_name(button: Button) -> &'static str {
    match button {
        Button::Power => "power",
        Button::Back => "back",
        Button::Confirm => "confirm",
        Button::Previous => "previous",
        Button::Next => "next",
        Button::PagePrevious => "page-previous",
        Button::PageNext => "page-next",
    }
}

fn parse_button(word: &str) -> Option<Button> {
    Some(match word {
        "power" => Button::Power,
        "back" => Button::Back,
        "confirm" => Button::Confirm,
        "previous" => Button::Previous,
        "next" => Button::Next,
        "page-previous" => Button::PagePrevious,
        "page-next" => Button::PageNext,
        _ => return None,
    })
}

/// Parse one line, without its newline. `None` means the line is not a
/// command at all and gets no reply.
pub fn parse_line(line: &[u8]) -> Option<Parsed> {
    let text = core::str::from_utf8(line).ok()?.trim();
    let rest = text.strip_prefix('@')?;
    let mut words = rest.split_ascii_whitespace();
    let Some(seq) = words.next().and_then(|word| word.parse::<u16>().ok()) else {
        return Some(Err(Rejection {
            seq: None,
            reason: Reject::BadSeq,
        }));
    };
    Some(parse_verb(&mut words).map_or_else(
        |reason| {
            Err(Rejection {
                seq: Some(seq),
                reason,
            })
        },
        |verb| Ok(Command { seq, verb }),
    ))
}

fn parse_verb<'a>(words: &mut impl Iterator<Item = &'a str>) -> Result<Verb, Reject> {
    let verb = match words.next().ok_or(Reject::UnknownVerb)? {
        "state" => Verb::State,
        "ping" => Verb::Ping,
        "fb" => Verb::Fb,
        "key" => Verb::Key(button_argument(words)?),
        "act" => Verb::Act(button_argument(words)?),
        "hold" => Verb::Hold {
            key: button_argument(words)?,
            ms: number_argument(words, 1, HOLD_MAX_MS)?.ok_or(Reject::BadArgument)?,
        },
        "tap" => Verb::Tap {
            x: number_argument(words, 0, u16::MAX)?.ok_or(Reject::BadArgument)?,
            y: number_argument(words, 0, u16::MAX)?.ok_or(Reject::BadArgument)?,
            ms: number_argument(words, 1, TAP_MAX_MS)?.unwrap_or(TAP_DEFAULT_MS),
        },
        "quiet" => Verb::Quiet {
            ms: number_argument(words, 1, QUIET_MAX_MS)?.unwrap_or(QUIET_DEFAULT_MS),
        },
        _ => return Err(Reject::UnknownVerb),
    };
    // A trailing word is a typo or a newer host. Either way the command is
    // not the one this firmware would run, so it runs nothing.
    if words.next().is_some() {
        return Err(Reject::BadArgument);
    }
    Ok(verb)
}

fn button_argument<'a>(words: &mut impl Iterator<Item = &'a str>) -> Result<Button, Reject> {
    words
        .next()
        .and_then(parse_button)
        .ok_or(Reject::BadArgument)
}

/// The next word as a number in `min..=max`, or `None` when the line ends.
fn number_argument<'a>(
    words: &mut impl Iterator<Item = &'a str>,
    min: u16,
    max: u16,
) -> Result<Option<u16>, Reject> {
    let Some(word) = words.next() else {
        return Ok(None);
    };
    match word.parse::<u16>() {
        Ok(value) if (min..=max).contains(&value) => Ok(Some(value)),
        _ => Err(Reject::BadArgument),
    }
}

/// Collects serial bytes into lines for [`parse_line`]. An over-long line
/// is dropped whole, up to its newline: running its first [`LINE_MAX`]
/// bytes would turn a cut `hold next 10000` into `hold next 10`.
pub struct LineBuffer {
    bytes: [u8; LINE_MAX],
    len: usize,
    overflowed: bool,
}

impl LineBuffer {
    pub const fn new() -> Self {
        Self {
            bytes: [0; LINE_MAX],
            len: 0,
            overflowed: false,
        }
    }

    /// Take one byte. Returns the parsed command when `byte` ends a
    /// command line.
    pub fn push(&mut self, byte: u8) -> Option<Parsed> {
        match byte {
            b'\n' => {
                let is_command = self.bytes[..self.len].first() == Some(&b'@');
                let parsed = if self.overflowed {
                    is_command.then_some(Err(Rejection {
                        seq: None,
                        reason: Reject::TooLong,
                    }))
                } else {
                    parse_line(&self.bytes[..self.len])
                };
                self.len = 0;
                self.overflowed = false;
                parsed
            }
            b'\r' => None,
            _ => {
                match self.bytes.get_mut(self.len) {
                    Some(slot) => {
                        *slot = byte;
                        self.len += 1;
                    }
                    None => self.overflowed = true,
                }
                None
            }
        }
    }
}

impl Default for LineBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Parsed lines on their way from a board's serial reader to the scenario.
/// The reader waits for room. The host sends one command and reads its
/// reply, so a full queue means a host that is not listening, and its
/// bytes can stay in the console's FIFO.
static COMMANDS: Channel<CriticalSectionRawMutex, Parsed, 4> = Channel::new();

/// Called by the board's serial reader for each line [`LineBuffer`] ends.
pub async fn submit(parsed: Parsed) {
    COMMANDS.send(parsed).await;
}

/// The next line the host sent.
pub async fn next_command() -> Parsed {
    COMMANDS.receive().await
}

// ---------------------------------------------------------------------
// Touch contact script
// ---------------------------------------------------------------------

/// What the input task should report for the touch panel on this poll.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticTouch {
    /// No scripted contact. Use the real controller's report.
    None,
    /// A finger is down at this frame coordinate.
    Down(app_core::touch::TouchPoint),
    /// The finger left. Reported once.
    Lift,
}

/// One scripted finger: down at a point, held, then lifted. The input task
/// feeds it to the `TouchPollController` a real GT911 report goes through,
/// so the hit map, frame fence and tap-or-hold decision are the firmware's
/// own. The point is in frame coordinates, so no mounting transform runs.
#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContactScript {
    phase: ContactPhase,
}

#[cfg(feature = "touch-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContactPhase {
    Idle,
    Armed {
        point: app_core::touch::TouchPoint,
        hold_ms: u16,
    },
    Down {
        point: app_core::touch::TouchPoint,
        hold_ms: u16,
        since_ms: u32,
    },
}

#[cfg(feature = "touch-ui")]
impl ContactScript {
    pub const fn new() -> Self {
        Self {
            phase: ContactPhase::Idle,
        }
    }

    /// Start a contact. False when one is still in progress.
    pub fn begin(&mut self, point: app_core::touch::TouchPoint, hold_ms: u16) -> bool {
        if self.phase != ContactPhase::Idle {
            return false;
        }
        self.phase = ContactPhase::Armed { point, hold_ms };
        true
    }

    /// Advance by one input poll. The hold is timed from the first poll
    /// that reports the contact and not from [`Self::begin`], so the
    /// firmware sees the finger for the whole of it.
    pub fn poll(&mut self, now_ms: u32) -> SyntheticTouch {
        match self.phase {
            ContactPhase::Idle => SyntheticTouch::None,
            ContactPhase::Armed { point, hold_ms } => {
                self.phase = ContactPhase::Down {
                    point,
                    hold_ms,
                    since_ms: now_ms,
                };
                SyntheticTouch::Down(point)
            }
            ContactPhase::Down {
                point,
                hold_ms,
                since_ms,
            } => {
                if now_ms.wrapping_sub(since_ms) >= u32::from(hold_ms) {
                    self.phase = ContactPhase::Idle;
                    SyntheticTouch::Lift
                } else {
                    SyntheticTouch::Down(point)
                }
            }
        }
    }
}

#[cfg(feature = "touch-ui")]
impl Default for ContactScript {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "touch-ui")]
static CONTACT: Mutex<Cell<ContactScript>> = Mutex::new(Cell::new(ContactScript::new()));

/// Signaled when the scripted finger lifts.
#[cfg(feature = "touch-ui")]
static CONTACT_LIFTED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Start a scripted contact. False when one is still in progress.
#[cfg(feature = "touch-ui")]
pub fn begin_touch(point: app_core::touch::TouchPoint, hold_ms: u16) -> bool {
    critical_section::with(|cs| {
        let cell = CONTACT.borrow(cs);
        let mut script = cell.get();
        let started = script.begin(point, hold_ms);
        cell.set(script);
        if started {
            CONTACT_LIFTED.reset();
        }
        started
    })
}

/// Abandon a contact the input task did not finish, so the next one can
/// start. The input task may be parked in a sleep handoff and not polling.
#[cfg(feature = "touch-ui")]
pub fn cancel_touch() {
    critical_section::with(|cs| CONTACT.borrow(cs).set(ContactScript::new()));
}

/// Called by the input task once per poll, before it uses the controller's
/// own report.
#[cfg(feature = "touch-ui")]
pub fn poll_touch(now_ms: u32) -> SyntheticTouch {
    let touch = critical_section::with(|cs| {
        let cell = CONTACT.borrow(cs);
        let mut script = cell.get();
        let touch = script.poll(now_ms);
        cell.set(script);
        touch
    });
    if touch == SyntheticTouch::Lift {
        CONTACT_LIFTED.signal(());
    }
    touch
}

/// Resolves once the input task has reported the scripted finger's lift.
#[cfg(feature = "touch-ui")]
pub async fn touch_lifted() {
    CONTACT_LIFTED.wait().await;
}

/// Touch actions the input task has sent to the app, real or scripted.
#[cfg(feature = "touch-ui")]
static TOUCH_ACTIONS: AtomicU32 = AtomicU32::new(0);

/// Called by the input task each time a contact resolves to an action, so
/// a scripted tap can tell "landed on nothing" from "landed, still painting".
#[cfg(feature = "touch-ui")]
pub fn note_touch_action() {
    TOUCH_ACTIONS.fetch_add(1, Ordering::Relaxed);
}

#[cfg(feature = "touch-ui")]
pub fn touch_action_count() -> u32 {
    TOUCH_ACTIONS.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------
// Frame dump
// ---------------------------------------------------------------------

/// Widest frame a dump can carry, in packed bytes per row (1,024 pixels).
/// The widest panel in the tree is 800 pixels, 100 bytes.
pub const FB_ROW_BYTES_MAX: usize = 128;

const BASE64_ROW_MAX: usize = FB_ROW_BYTES_MAX.div_ceil(3) * 4;

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding. Returns the text written to `out`, or an
/// empty string when `out` is too small for `input`.
pub fn base64_encode<'a>(input: &[u8], out: &'a mut [u8]) -> &'a str {
    let needed = input.len().div_ceil(3) * 4;
    let Some(out) = out.get_mut(..needed) else {
        return "";
    };
    for (chunk, quad) in input.chunks(3).zip(out.chunks_mut(4)) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let word = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        let sextet = |shift: u32| BASE64_ALPHABET[((word >> shift) & 0x3f) as usize];
        quad[0] = sextet(18);
        quad[1] = sextet(12);
        quad[2] = if chunk.len() > 1 { sextet(6) } else { b'=' };
        quad[3] = if chunk.len() > 2 { sextet(0) } else { b'=' };
    }
    // The alphabet and '=' are ASCII, so this cannot fail.
    core::str::from_utf8(out).unwrap_or("")
}

/// CRC-32 (IEEE, the one `zlib.crc32` computes), fed in pieces. Start from
/// `0` and pass each result back in.
pub fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut crc = !crc;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// How dark the panel was told to draw a pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shade {
    White,
    Gray,
    Black,
}

impl Shade {
    /// From a frame's two planes: `white` is the black and white pixel, and
    /// `gray` says the gray plane marks it. Black hides the gray under it.
    pub const fn of(white: bool, gray: bool) -> Self {
        match (white, gray) {
            (false, _) => Self::Black,
            (true, true) => Self::Gray,
            (true, false) => Self::White,
        }
    }
}

/// Pack one row of pixels, most significant bit first, a set bit for white.
/// Bits past `width` in the last byte are set, so they read as white.
fn pack_row(row: &mut [u8], width: usize, mut pixel: impl FnMut(usize) -> bool) {
    for (index, byte) in row.iter_mut().enumerate() {
        let mut packed = 0u8;
        for bit in 0..8 {
            let x = index * 8 + bit;
            if x >= width || pixel(x) {
                packed |= 0x80 >> bit;
            }
        }
        *byte = packed;
    }
}

/// What a finished dump measured, for the reply line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSummary {
    pub width: u16,
    pub height: u16,
    /// CRC-32 over every row's packed bytes, top row first.
    pub crc: u32,
    /// CRC-32 over the gray rows, when the frame holds gray.
    pub gray_crc: Option<u32>,
}

/// Write a frame to the log as the `fb:` and `fg:` lines the module header
/// describes. `shade(x, y)` takes frame coordinates. Yields after every row.
/// `None` when the frame is wider than [`FB_ROW_BYTES_MAX`] or has no pixels.
pub async fn dump_frame(
    seq: u16,
    width: usize,
    height: usize,
    shade: impl Fn(usize, usize) -> Shade,
) -> Option<FrameSummary> {
    let row_bytes = width.div_ceil(8);
    if row_bytes == 0 || row_bytes > FB_ROW_BYTES_MAX || height == 0 {
        return None;
    }
    let summary_width = u16::try_from(width).ok()?;
    let summary_height = u16::try_from(height).ok()?;
    let mut has_gray = false;
    let crc = dump_plane("fb", seq, width, height, |x, y| {
        let shade = shade(x, y);
        has_gray |= shade == Shade::Gray;
        shade != Shade::Black
    })
    .await;
    let gray_crc = if has_gray {
        let not_gray = |x, y| shade(x, y) != Shade::Gray;
        Some(dump_plane("fg", seq, width, height, not_gray).await)
    } else {
        None
    };
    Some(FrameSummary {
        width: summary_width,
        height: summary_height,
        crc,
        gray_crc,
    })
}

/// One plane of a dump, a line per row under `tag`, and its CRC-32. `white`
/// is false for the pixels the plane marks.
async fn dump_plane(
    tag: &str,
    seq: u16,
    width: usize,
    height: usize,
    mut white: impl FnMut(usize, usize) -> bool,
) -> u32 {
    let row_bytes = width.div_ceil(8).min(FB_ROW_BYTES_MAX);
    let mut row = [0u8; FB_ROW_BYTES_MAX];
    let mut above = [0u8; FB_ROW_BYTES_MAX];
    let mut text = [0u8; BASE64_ROW_MAX];
    let mut crc = 0;
    for y in 0..height {
        let packed = &mut row[..row_bytes];
        pack_row(packed, width, |x| white(x, y));
        crc = crc32_update(crc, packed);
        if y > 0 && packed == &above[..row_bytes] {
            runtime_log!("{}: {} {} =", tag, seq, y);
        } else {
            let encoded = base64_encode(packed, &mut text);
            runtime_log!("{}: {} {} {}", tag, seq, y, encoded);
            above[..row_bytes].copy_from_slice(packed);
        }
        embassy_futures::yield_now().await;
    }
    crc
}

/// The dump the scenario is waiting for: 0 for none, else `seq + 1`.
static FB_REQUEST: AtomicU32 = AtomicU32::new(0);

/// Wakes the display task out of its idle wait to serve [`FB_REQUEST`].
static FB_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// The served dump's summary, or `None` when the frame could not be sent.
static FB_DONE: Signal<CriticalSectionRawMutex, Option<FrameSummary>> = Signal::new();

/// Ask the display task for a dump. The scenario then waits on
/// [`frame_dumped`].
pub fn request_frame(seq: u16) {
    FB_DONE.reset();
    FB_REQUEST.store(u32::from(seq) + 1, Ordering::Relaxed);
    FB_WAKE.signal(());
}

/// Drop a request the display task did not serve, so a late dump cannot
/// answer a command the host has already been told timed out.
pub fn cancel_frame_request() {
    FB_REQUEST.store(0, Ordering::Relaxed);
}

/// Runs the display task's idle wait and serves frame dumps meanwhile.
/// `shade` reads the previous-frame buffer, which then matches the panel.
/// Pass `vouched = false` while that buffer is on loan, and a request is
/// refused. `idle` is not polled during a dump, so a command waits for it.
pub async fn serving_frames<F: core::future::Future>(
    idle: F,
    vouched: bool,
    width: usize,
    height: usize,
    shade: impl Fn(usize, usize) -> Shade,
) -> F::Output {
    let mut idle = core::pin::pin!(idle);
    loop {
        match select(idle.as_mut(), FB_WAKE.wait()).await {
            Either::First(output) => return output,
            Either::Second(()) => {
                let Some(seq) = take_frame_request() else {
                    continue;
                };
                let summary = if vouched {
                    dump_frame(seq, width, height, &shade).await
                } else {
                    None
                };
                FB_DONE.signal(summary);
            }
        }
    }
}

fn take_frame_request() -> Option<u16> {
    let request = FB_REQUEST.swap(0, Ordering::Relaxed);
    let seq = request
        .checked_sub(1)
        .and_then(|seq| u16::try_from(seq).ok())?;
    Some(seq)
}

/// The summary of the dump [`request_frame`] asked for.
pub async fn frame_dumped() -> Option<FrameSummary> {
    FB_DONE.wait().await
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::string::String;
    use std::vec::Vec;

    fn command(line: &str) -> Parsed {
        parse_line(line.as_bytes()).expect("a command line")
    }

    fn rejected(line: &str) -> Rejection {
        command(line).expect_err("the line should be refused")
    }

    #[test]
    fn every_verb_parses_with_its_arguments() {
        assert_eq!(
            command("@1 state"),
            Ok(Command {
                seq: 1,
                verb: Verb::State
            })
        );
        assert_eq!(command("@2 fb").unwrap().verb, Verb::Fb);
        assert_eq!(command("@2 ping").unwrap().verb, Verb::Ping);
        assert_eq!(
            command("@3 key page-next").unwrap().verb,
            Verb::Key(Button::PageNext)
        );
        assert_eq!(
            command("@4 act confirm").unwrap().verb,
            Verb::Act(Button::Confirm)
        );
        assert_eq!(
            command("@5 hold back 800").unwrap().verb,
            Verb::Hold {
                key: Button::Back,
                ms: 800
            }
        );
        assert_eq!(
            command("@6 tap 240 678").unwrap().verb,
            Verb::Tap {
                x: 240,
                y: 678,
                ms: TAP_DEFAULT_MS
            }
        );
        assert_eq!(
            command("@7 tap 240 678 900").unwrap().verb,
            Verb::Tap {
                x: 240,
                y: 678,
                ms: 900
            }
        );
        assert_eq!(
            command("@8 quiet").unwrap().verb,
            Verb::Quiet {
                ms: QUIET_DEFAULT_MS
            }
        );
        assert_eq!(
            command("@65535 quiet 2500").unwrap(),
            Command {
                seq: 65535,
                verb: Verb::Quiet { ms: 2500 }
            }
        );
    }

    #[test]
    fn every_button_name_round_trips() {
        for button in [
            Button::Power,
            Button::Back,
            Button::Confirm,
            Button::Previous,
            Button::Next,
            Button::PagePrevious,
            Button::PageNext,
        ] {
            assert_eq!(parse_button(button_name(button)), Some(button));
        }
    }

    #[test]
    fn a_line_without_the_sentinel_is_not_a_command() {
        assert_eq!(parse_line(b"key next"), None);
        assert_eq!(parse_line(b""), None);
        assert_eq!(parse_line(b"bench: input button=Some(Next)"), None);
        // Bytes that are not UTF-8 are noise, not a refused command.
        assert_eq!(parse_line(&[b'@', 0xff, 0xfe]), None);
    }

    #[test]
    fn a_refusal_names_the_command_it_refuses_when_it_can() {
        assert_eq!(
            rejected("@x key next"),
            Rejection {
                seq: None,
                reason: Reject::BadSeq
            }
        );
        assert_eq!(
            rejected("@70000 state"),
            Rejection {
                seq: None,
                reason: Reject::BadSeq
            }
        );
        assert_eq!(
            rejected("@9"),
            Rejection {
                seq: Some(9),
                reason: Reject::UnknownVerb
            }
        );
        assert_eq!(rejected("@9 press next").reason, Reject::UnknownVerb);
        assert_eq!(rejected("@9 key").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 key Next").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 hold next").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 hold next 0").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 hold next 10001").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 tap 10").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 tap 10 -4").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 quiet 0").reason, Reject::BadArgument);
    }

    #[test]
    fn a_trailing_word_refuses_the_whole_command() {
        assert_eq!(rejected("@9 state now").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 key next next").reason, Reject::BadArgument);
        assert_eq!(rejected("@9 tap 1 2 3 4").reason, Reject::BadArgument);
    }

    fn feed(buffer: &mut LineBuffer, bytes: &[u8]) -> Vec<Parsed> {
        bytes.iter().filter_map(|&byte| buffer.push(byte)).collect()
    }

    #[test]
    fn the_line_buffer_splits_commands_and_drops_noise() {
        let mut buffer = LineBuffer::new();
        let parsed = feed(
            &mut buffer,
            b"hello\r\n@1 state\r\n\n@2 key next\n@3 nope\n",
        );
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].unwrap().verb, Verb::State);
        assert_eq!(parsed[1].unwrap().verb, Verb::Key(Button::Next));
        assert_eq!(parsed[2].unwrap_err().reason, Reject::UnknownVerb);
    }

    #[test]
    fn a_command_split_across_reads_is_one_command() {
        let mut buffer = LineBuffer::new();
        assert!(feed(&mut buffer, b"@7 hold ne").is_empty());
        let parsed = feed(&mut buffer, b"xt 400\n");
        assert_eq!(
            parsed,
            [Ok(Command {
                seq: 7,
                verb: Verb::Hold {
                    key: Button::Next,
                    ms: 400
                }
            })]
        );
    }

    #[test]
    fn an_over_long_command_is_refused_whole_and_the_next_one_runs() {
        let mut buffer = LineBuffer::new();
        // Long enough to overflow, and a valid command if cut at LINE_MAX.
        let mut line = String::from("@1 hold next 10");
        while line.len() <= LINE_MAX {
            line.push('0');
        }
        line.push('\n');
        let parsed = feed(&mut buffer, line.as_bytes());
        assert_eq!(
            parsed,
            [Err(Rejection {
                seq: None,
                reason: Reject::TooLong
            })]
        );
        let parsed = feed(&mut buffer, b"@2 state\n");
        assert_eq!(parsed[0].unwrap().seq, 2);
    }

    #[test]
    fn over_long_noise_gets_no_reply() {
        let mut buffer = LineBuffer::new();
        let noise = [b'x'; LINE_MAX * 3];
        assert!(feed(&mut buffer, &noise).is_empty());
        assert!(feed(&mut buffer, b"\n").is_empty());
        assert_eq!(feed(&mut buffer, b"@4 fb\n")[0].unwrap().verb, Verb::Fb);
    }

    #[test]
    fn the_longest_valid_command_fits_the_line_buffer() {
        let longest = "@65535 hold page-previous 10000";
        assert!(longest.len() <= LINE_MAX);
        let mut buffer = LineBuffer::new();
        let mut bytes = Vec::from(longest.as_bytes());
        bytes.push(b'\n');
        assert!(feed(&mut buffer, &bytes)[0].is_ok());
    }

    #[test]
    fn base64_matches_the_rfc_vectors() {
        let mut out = [0u8; 16];
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes(), &mut out), expected);
        }
        // Too small an output is refused, not truncated.
        assert_eq!(base64_encode(b"foobar", &mut [0u8; 7]), "");
    }

    #[test]
    fn base64_fits_the_widest_row() {
        let mut out = [0u8; BASE64_ROW_MAX];
        let row = [0xa5u8; FB_ROW_BYTES_MAX];
        assert_eq!(base64_encode(&row, &mut out).len(), BASE64_ROW_MAX);
    }

    #[test]
    fn crc32_matches_the_standard_check_value_fed_in_pieces() {
        assert_eq!(crc32_update(0, b"123456789"), 0xCBF4_3926);
        let first = crc32_update(0, b"1234");
        assert_eq!(crc32_update(first, b"56789"), 0xCBF4_3926);
        assert_eq!(crc32_update(0, b""), 0);
    }

    #[test]
    fn a_row_packs_most_significant_bit_first_with_white_padding() {
        // Ten pixels: only x = 0 and x = 9 are black.
        let mut row = [0u8; 2];
        pack_row(&mut row, 10, |x| x != 0 && x != 9);
        assert_eq!(row, [0b0111_1111, 0b1011_1111]);
    }

    #[test]
    fn black_hides_the_gray_under_it() {
        assert_eq!(Shade::of(true, false), Shade::White);
        assert_eq!(Shade::of(true, true), Shade::Gray);
        assert_eq!(Shade::of(false, true), Shade::Black);
        assert_eq!(Shade::of(false, false), Shade::Black);
    }

    #[test]
    fn only_a_frame_with_gray_sends_the_gray_plane() {
        // Eight by two: black at the top left, gray one pixel in on row 1.
        let shade = |x, y| match (x, y) {
            (0, 0) => Shade::Black,
            (1, 1) => Shade::Gray,
            _ => Shade::White,
        };
        let summary = embassy_futures::block_on(dump_frame(1, 8, 2, shade)).unwrap();
        assert_eq!(summary.crc, crc32_update(0, &[0x7f, 0xff]));
        assert_eq!(summary.gray_crc, Some(crc32_update(0, &[0xff, 0xbf])));

        let no_gray = |x, y| Shade::of((x, y) != (0, 0), false);
        let plain = embassy_futures::block_on(dump_frame(1, 8, 2, no_gray)).unwrap();
        assert_eq!(plain.crc, summary.crc);
        assert_eq!(plain.gray_crc, None);
    }

    #[cfg(feature = "touch-ui")]
    mod contact {
        use super::super::*;
        use app_core::touch::TouchPoint;

        #[test]
        fn a_contact_is_down_for_its_hold_then_lifts_once() {
            let point = TouchPoint::new(240, 678);
            let mut script = ContactScript::new();
            assert_eq!(script.poll(1_000), SyntheticTouch::None);
            assert!(script.begin(point, 60));
            // The hold counts from the first reported poll, not from begin.
            assert_eq!(script.poll(5_000), SyntheticTouch::Down(point));
            assert_eq!(script.poll(5_015), SyntheticTouch::Down(point));
            assert_eq!(script.poll(5_059), SyntheticTouch::Down(point));
            assert_eq!(script.poll(5_060), SyntheticTouch::Lift);
            assert_eq!(script.poll(5_075), SyntheticTouch::None);
        }

        #[test]
        fn a_second_contact_waits_for_the_first_to_lift() {
            let mut script = ContactScript::new();
            assert!(script.begin(TouchPoint::new(1, 2), 30));
            assert!(!script.begin(TouchPoint::new(3, 4), 30));
            assert_eq!(script.poll(0), SyntheticTouch::Down(TouchPoint::new(1, 2)));
            assert!(!script.begin(TouchPoint::new(3, 4), 30));
            assert_eq!(script.poll(30), SyntheticTouch::Lift);
            assert!(script.begin(TouchPoint::new(3, 4), 30));
        }

        #[test]
        fn the_hold_survives_the_millisecond_clock_wrapping() {
            let point = TouchPoint::new(5, 5);
            let mut script = ContactScript::new();
            assert!(script.begin(point, 100));
            assert_eq!(script.poll(u32::MAX - 20), SyntheticTouch::Down(point));
            assert_eq!(script.poll(10), SyntheticTouch::Down(point));
            assert_eq!(script.poll(79), SyntheticTouch::Lift);
        }
    }
}
