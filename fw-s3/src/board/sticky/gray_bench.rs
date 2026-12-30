//! The `gray-text` bench scenario, for issue #418. It turns pages of reading
//! text with each candidate waveform, and ends on one page that shows all of
//! them side by side. That page stays on the glass until a reset.
//!
//! Every candidate is also what the bench calls it on the glass:
//!
//! - A: today's 1-bit text and fast refresh.
//! - B: FreeInk's Sticky table and its rules.
//! - C: the X4 Pro's newer stock table.
//! - D and E: C and B at the VCOM of the panel's own factory waveforms.

use core::cell::Cell;
use core::ops::Range;

use critical_section::Mutex;
use display::epd::ssd1677_text::{Hold, TextWaveform, FREEINK_STICKY, STOCK_CLEAN, STOCK_NORMAL};
use display::epd::RefreshMode;
use display::fb::{FbFrame, Framebuffer};
use display::font::{
    draw_text, family_weighted, measure_text, FontFamily, FontSize, FontStyle, FontWeight,
};
use display::gray::{gray_weighted, Face, TextPen};
use display::ROW_BYTES;
use embassy_time::{Instant, Timer};

use super::panel::{PanelError, StickyPanel};

/// Turns with one candidate, after its opening page.
const TURNS: usize = 8;
/// Turns from one cleaning turn to the next, as in the reader.
const CLEAN_EVERY: usize = 8;
const TURN_GAP_MS: u64 = 150;
/// How long each candidate's last page stays.
const HOLD_SECS: u64 = 5;
/// Turns of one band of the side-by-side page.
const BAND_TURNS: usize = 8;
const BAND_HEIGHT: usize = 160;
const MARGIN: i16 = 24;
const LINE: i16 = 32;

/// Pride and Prejudice, Jane Austen, 1813. Public domain.
const TEXT: &str = "It is a truth universally acknowledged, that a single man in possession of a \
good fortune, must be in want of a wife. However little known the feelings or views of such a man \
may be on his first entering a neighbourhood, this truth is so well fixed in the minds of the \
surrounding families, that he is considered as the rightful property of some one or other of their \
daughters. \u{201c}My dear Mr. Bennet,\u{201d} said his lady to him one day, \u{201c}have you \
heard that Netherfield Park is let at last?\u{201d} Mr. Bennet replied that he had not. \
\u{201c}But it is,\u{201d} returned she; \u{201c}for Mrs. Long has just been here, and she told me \
all about it.\u{201d} Mr. Bennet made no answer. \u{201c}Do not you want to know who has taken \
it?\u{201d} cried his wife, impatiently. \u{201c}You want to tell me, and I have no objection to \
hearing it.\u{201d} This was invitation enough.";

/// The VCOM the bench unit's panel loads from its own memory for a fast and a
/// full refresh (`bench: gray factory=`, 2026-12-29, 26 C).
const PANEL_FAST_VCOM: u8 = 0x60;
const PANEL_FULL_VCOM: u8 = 0x64;

type Frames = [&'static mut Framebuffer; 2];

static MORE_FRAMES: Mutex<Cell<Option<Frames>>> = Mutex::new(Cell::new(None));

/// Whether this build is for this scenario.
pub fn selected() -> bool {
    option_env!("BENCH_SCENARIO") == Some("gray-text")
}

/// Two frames besides the ones `lend_bench_frames` brings.
pub fn lend_more_frames(frames: Option<Frames>) {
    critical_section::with(|cs| MORE_FRAMES.borrow(cs).set(frames));
}

#[derive(Clone, Copy)]
enum Drive {
    /// The panel's own fast and full waveforms.
    Mono,
    /// A clean is a full 1-bit refresh, and then the page with nothing held.
    FreeInk {
        vcom: u8,
    },
    Stock {
        vcom: u8,
        clean_vcom: u8,
    },
}

struct Candidate {
    name: &'static str,
    label: &'static str,
    drive: Drive,
}

const CANDIDATES: [Candidate; 5] = [
    Candidate {
        name: "A",
        label: "A  1-bit, as today",
        drive: Drive::Mono,
    },
    Candidate {
        name: "B",
        label: "B  FreeInk, VCOM 30",
        drive: Drive::FreeInk {
            vcom: FREEINK_STICKY.vcom,
        },
    },
    Candidate {
        name: "C",
        label: "C  Stock X4 Pro, VCOM 08",
        drive: Drive::Stock {
            vcom: STOCK_NORMAL.vcom,
            clean_vcom: STOCK_CLEAN.vcom,
        },
    },
    Candidate {
        name: "D",
        label: "D  Stock X4 Pro, VCOM 60",
        drive: Drive::Stock {
            vcom: PANEL_FAST_VCOM,
            clean_vcom: PANEL_FULL_VCOM,
        },
    },
    Candidate {
        name: "E",
        label: "E  FreeInk, VCOM 60",
        drive: Drive::FreeInk {
            vcom: PANEL_FAST_VCOM,
        },
    },
];

#[derive(Clone, Copy, Default)]
struct Spread {
    count: u32,
    sum: u64,
    min: u64,
    max: u64,
}

impl Spread {
    fn add(&mut self, value: u64) {
        self.min = if self.count == 0 {
            value
        } else {
            self.min.min(value)
        };
        self.max = self.max.max(value);
        self.sum += value;
        self.count += 1;
    }
}

struct Bench<'a> {
    panel: &'a mut StickyPanel,
    shown: &'static mut Framebuffer,
    next: &'static mut Framebuffer,
    frame: FbFrame,
}

/// Run the bench. This does not return if it worked, so nothing draws over the
/// result, and the reader stays awake.
pub async fn run(
    panel: &mut StickyPanel,
    home: &Framebuffer,
    [shown, next]: Frames,
) -> Result<(), PanelError> {
    let Some([gray_shown, gray_next]) = critical_section::with(|cs| MORE_FRAMES.borrow(cs).take())
    else {
        esp_println::println!("bench: gray result=no-frames");
        fw_common::bench_selftest::note_panel_timing(false);
        return Ok(());
    };
    shown.attach_gray(gray_shown);
    next.attach_gray(gray_next);
    let mut bench = Bench {
        panel,
        shown,
        next,
        frame: home.frame(),
    };
    let outcome = bench.run_all().await;
    // Do not leave the drive voltages on behind a held page.
    let powered_down = bench
        .panel
        .refresh(bench.shown, bench.shown, RefreshMode::PowerDown, false)
        .await;
    esp_println::println!(
        "bench: gray result={} error={:?} powered_down={}",
        if outcome.is_ok() { "ok" } else { "failed" },
        outcome.err(),
        powered_down.is_ok(),
    );
    let ok = outcome.is_ok() && powered_down.is_ok();
    fw_common::bench_selftest::note_panel_timing(ok);
    if ok {
        core::future::pending::<()>().await;
    }
    // The caller's next refresh is then a full one.
    bench.panel.init_panel().await
}

impl Bench<'_> {
    async fn run_all(&mut self) -> Result<(), PanelError> {
        for candidate in &CANDIDATES {
            self.full_pages(candidate).await?;
        }
        self.side_by_side().await
    }

    /// Reset the controller, so no voltage carries over, and clear the glass.
    async fn clear(&mut self) -> Result<(), PanelError> {
        self.panel.init_panel().await?;
        self.shown.set_frame(self.frame);
        self.next.set_frame(self.frame);
        self.shown.clear(true);
        self.panel
            .refresh(self.shown, self.shown, RefreshMode::Full, false)
            .await?;
        Ok(())
    }

    async fn full_pages(&mut self, candidate: &Candidate) -> Result<(), PanelError> {
        self.clear().await?;
        let mut turns = Spread::default();
        let mut cleans = Spread::default();
        let mut busy = Spread::default();
        for turn in 0..=TURNS {
            let last = turn == TURNS;
            self.next.clear(true);
            // The last page is the same text for each, and blank below, so
            // residue shows there.
            let (first_word, bottom) = if last {
                (0, 560)
            } else {
                (turn * 23 + 11, 790)
            };
            draw_label(self.next, candidate.label, 40);
            draw_body(self.next, candidate.drive, first_word, 84, bottom);
            // The last turn comes just before the next clean is due.
            let clean = turn == 0 || turn == TURNS - CLEAN_EVERY;
            let started = Instant::now();
            let busy_ms = self.turn(candidate.drive, clean, &(0..ROW_BYTES)).await?;
            let took_ms = started.elapsed().as_millis();
            if clean {
                cleans.add(took_ms);
            } else {
                turns.add(took_ms);
                busy.add(busy_ms);
            }
            Timer::after_millis(TURN_GAP_MS).await;
        }
        esp_println::println!(
            "bench: gray candidate={} turns={} turn_ms={}..{} mean={} busy_ms={}..{} cleans={} clean_ms={}..{}",
            candidate.name,
            turns.count,
            turns.min,
            turns.max,
            turns.sum / u64::from(turns.count.max(1)),
            busy.min,
            busy.max,
            cleans.count,
            cleans.min,
            cleans.max,
        );
        Timer::after_secs(HOLD_SECS).await;
        Ok(())
    }

    /// One band for each candidate, turned with its own waveform while the other
    /// bands rest. The 1-bit band goes first, because its waveform nudges every
    /// pixel. FreeInk's own hold row has to rest here, so this page does not show
    /// what that row does for residue.
    async fn side_by_side(&mut self) -> Result<(), PanelError> {
        self.clear().await?;
        for (band, candidate) in CANDIDATES.iter().enumerate() {
            let top = band * BAND_HEIGHT;
            let columns = native_columns(self.frame, top..top + BAND_HEIGHT);
            for turn in 1..=BAND_TURNS {
                self.next.copy_from(self.shown);
                for y in top..top + BAND_HEIGHT {
                    self.next.fill_span(0, y, self.frame.width(), true);
                }
                let top = top as i16;
                let last = turn == BAND_TURNS;
                let (first_word, bottom) = if last {
                    (0, top + 124)
                } else {
                    (turn * 23 + 11, top + 154)
                };
                draw_label(self.next, candidate.label, top + 26);
                draw_body(self.next, candidate.drive, first_word, top + 60, bottom);
                self.turn(candidate.drive, false, &columns).await?;
                Timer::after_millis(TURN_GAP_MS).await;
            }
        }
        Ok(())
    }

    /// Show `next`, and return how long `BUSY` was held.
    async fn turn(
        &mut self,
        drive: Drive,
        clean: bool,
        columns: &Range<usize>,
    ) -> Result<u64, PanelError> {
        let window = columns.len() < ROW_BYTES;
        let busy_ms = match drive {
            Drive::Mono => {
                let mode = if clean {
                    RefreshMode::Full
                } else {
                    RefreshMode::Fast
                };
                self.panel
                    .refresh(self.next, self.shown, mode, false)
                    .await?
                    .busy_ms
            }
            Drive::FreeInk { vcom } => {
                let mut hold = Hold::White;
                let mut before = 0;
                if clean {
                    before = self
                        .panel
                        .refresh(self.next, self.shown, RefreshMode::Full, false)
                        .await?
                        .busy_ms;
                    hold = Hold::Nothing;
                }
                let mut waveform = FREEINK_STICKY.with_vcom(vcom);
                if window {
                    waveform = waveform.with_silent_hold();
                }
                before + self.text(&waveform, hold, columns).await?
            }
            Drive::Stock { clean_vcom, .. } if clean => {
                let waveform = STOCK_CLEAN.with_vcom(clean_vcom);
                self.text(&waveform, Hold::Nothing, columns).await?
            }
            Drive::Stock { vcom, .. } => {
                let waveform = STOCK_NORMAL.with_vcom(vcom);
                self.text(&waveform, Hold::BlackAndWhite, columns).await?
            }
        };
        core::mem::swap(&mut self.shown, &mut self.next);
        if matches!(drive, Drive::Mono) {
            self.panel.prestage_frame(self.shown).await?;
        }
        Ok(busy_ms)
    }

    async fn text(
        &mut self,
        waveform: &TextWaveform,
        hold: Hold,
        columns: &Range<usize>,
    ) -> Result<u64, PanelError> {
        self.panel
            .refresh_text([self.shown, self.next], waveform, hold, columns)
            .await
    }
}

/// The bytes of a native row that rows `ys` of a portrait frame lie in.
fn native_columns(frame: FbFrame, ys: Range<usize>) -> Range<usize> {
    let byte = |y| {
        frame
            .map_to_native(0, y)
            .map_or(0, |(x, _)| ROW_BYTES - 1 - x / 8)
    };
    let (a, b) = (byte(ys.start), byte(ys.end - 1));
    a.min(b)..a.max(b) + 1
}

fn draw_label(fb: &mut Framebuffer, label: &str, baseline: i16) {
    let font = family_weighted(
        FontFamily::Literata,
        FontSize::Small,
        FontWeight::Normal,
        FontStyle::Bold,
    );
    draw_text(fb, font, label, MARGIN, baseline, false);
}

/// Fill lines from `baseline` down to `bottom`, starting at a word of [`TEXT`]
/// and going around.
fn draw_body(fb: &mut Framebuffer, drive: Drive, first_word: usize, baseline: i16, bottom: i16) {
    let (family, size) = (FontFamily::Literata, FontSize::Medium);
    let (weight, style) = (FontWeight::Normal, FontStyle::Regular);
    let font = family_weighted(family, size, weight, style);
    let gray = match drive {
        Drive::Mono => None,
        Drive::FreeInk { .. } | Drive::Stock { .. } => gray_weighted(family, size, weight, style),
    };
    let face = Face { font, gray };
    let right = fb.frame_width() as i16 - MARGIN;
    let mut y = baseline;
    let mut pen = TextPen::new(MARGIN);
    for word in TEXT.split(' ').cycle().skip(first_word) {
        if pen.x() + measure_text(font, word) as i16 > right {
            y += LINE;
            pen = TextPen::new(MARGIN);
        }
        if y > bottom {
            return;
        }
        for ch in word.chars().chain([' ']) {
            pen.draw(fb, face, ch, y);
        }
    }
}
