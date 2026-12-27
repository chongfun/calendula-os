//! The `panel-refresh` bench scenario. It times the panel's refreshes once, after
//! the first frame has settled. It needs PSRAM for its two frames.

use display::epd::sticky::timing::{RefreshTimes, Verdict};
use display::epd::RefreshMode;
use display::fb::Framebuffer;

use super::panel::{PanelError, StickyPanel};

const FAST_RUNS: usize = 10;
const FULL_RUNS: usize = 3;
/// Side of the black square drawn in the middle of the frame.
const SQUARE: usize = 200;

/// Whether this build is for this scenario.
pub fn selected() -> bool {
    option_env!("BENCH_SCENARIO") == Some("panel-refresh")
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

    let mut times = RefreshTimes::default();
    let first = panel
        .refresh(plain, plain, RefreshMode::Full, false)
        .await?;
    times.add(RefreshMode::Full, first.mode, first.busy_ms);
    if !times.full_is_plausible() {
        esp_println::println!("bench: sticky refresh result=implausible first={:?}", first);
        return Ok(false);
    }

    let (mut shown, mut next) = (&*plain, &*marked);
    for run in 0..FAST_RUNS + FULL_RUNS {
        let mode = if run < FAST_RUNS {
            RefreshMode::Fast
        } else {
            RefreshMode::Full
        };
        let settled = panel.refresh(next, shown, mode, false).await?;
        times.add(mode, settled.mode, settled.busy_ms);
        panel.prestage_frame(next).await?;
        core::mem::swap(&mut shown, &mut next);
    }
    // Time a fast refresh straight after the full ones, then draw `home` again
    // with a full one.
    let changed = panel
        .refresh(plain, shown, RefreshMode::Fast, false)
        .await?;
    times.add(RefreshMode::Fast, changed.mode, changed.busy_ms);
    let last = panel
        .refresh(plain, plain, RefreshMode::Full, false)
        .await?;
    times.add(RefreshMode::Full, last.mode, last.busy_ms);

    let verdict = times.verdict();
    let RefreshTimes { full, fast, .. } = times;
    esp_println::println!(
        "bench: sticky refresh result={} full_n={} full_busy_ms={}..{} fast_n={} fast_busy_ms={}..{}",
        verdict.as_str(),
        full.count,
        full.min,
        full.max,
        fast.count,
        fast.min,
        fast.max,
    );
    Ok(verdict == Verdict::Ok)
}
