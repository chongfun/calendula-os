//! The `panel-refresh` bench scenario. It times the panel's refreshes once, after
//! the first frame has settled. It needs PSRAM for its two frames.

use core::ops::RangeInclusive;

use display::epd::RefreshMode;
use display::fb::Framebuffer;

use super::panel::{PanelError, StickyPanel};

/// What a full waveform can plausibly take. Outside this the panel did not do
/// what it was told, and nothing more is timed.
const FULL_BUSY_MS: RangeInclusive<u64> = 500..=10_000;
const FAST_RUNS: usize = 10;
const FULL_RUNS: usize = 3;
/// Side of the black square drawn in the middle of the frame.
const SQUARE: usize = 200;

/// Whether this build is for this scenario.
pub fn selected() -> bool {
    option_env!("BENCH_SCENARIO") == Some("panel-refresh")
}

struct Spread {
    min: u64,
    max: u64,
}

impl Spread {
    const EMPTY: Self = Self {
        min: u64::MAX,
        max: 0,
    };

    fn add(&mut self, value: u64) {
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }
}

/// Draw a square over `home` and take it away again, in fast refreshes and then
/// in full ones. No init runs where the kind changes. The last refresh is a full
/// one that leaves `home` on the glass. Returns whether the timings make sense.
pub async fn time_refreshes(
    panel: &mut StickyPanel,
    home: &Framebuffer,
    frames: [&'static mut Framebuffer; 2],
) -> Result<bool, PanelError> {
    let [plain, marked] = frames;
    plain.copy_from(home);
    marked.copy_from(home);
    let left = (marked.frame_width() - SQUARE) / 2;
    let top = (marked.frame_height() - SQUARE) / 2;
    for y in top..top + SQUARE {
        marked.fill_span(left, y, SQUARE, false);
    }

    let first = panel
        .refresh(plain, plain, RefreshMode::Full, false)
        .await?;
    if first.mode != RefreshMode::Full || !FULL_BUSY_MS.contains(&first.busy_ms) {
        esp_println::println!("bench: sticky refresh result=implausible first={:?}", first);
        return Ok(false);
    }

    let mut fast = Spread::EMPTY;
    let mut full = Spread::EMPTY;
    full.add(first.busy_ms);
    let mut kept_modes = true;
    let (mut shown, mut next) = (&*plain, &*marked);
    for run in 0..FAST_RUNS + FULL_RUNS {
        let (mode, spread) = if run < FAST_RUNS {
            (RefreshMode::Fast, &mut fast)
        } else {
            (RefreshMode::Full, &mut full)
        };
        let settled = panel.refresh(next, shown, mode, false).await?;
        kept_modes &= settled.mode == mode;
        spread.add(settled.busy_ms);
        panel.prestage_frame(next).await?;
        core::mem::swap(&mut shown, &mut next);
    }
    // Time a fast refresh straight after the full ones, then draw `home` again
    // with a full one.
    let changed = panel
        .refresh(plain, shown, RefreshMode::Fast, false)
        .await?;
    kept_modes &= changed.mode == RefreshMode::Fast;
    fast.add(changed.busy_ms);
    full.add(
        panel
            .refresh(plain, plain, RefreshMode::Full, false)
            .await?
            .busy_ms,
    );

    // A fast refresh that takes as long as a full one ran a full waveform.
    let ok = kept_modes && fast.max * 2 < full.min;
    esp_println::println!(
        "bench: sticky refresh result={} full_n={} full_busy_ms={}..{} fast_n={} fast_busy_ms={}..{}",
        if ok { "ok" } else { "failed" },
        FULL_RUNS + 2,
        full.min,
        full.max,
        FAST_RUNS + 1,
        fast.min,
        fast.max,
    );
    Ok(ok)
}
