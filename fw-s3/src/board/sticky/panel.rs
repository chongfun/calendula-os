//! The Sticky's panel, behind whichever controller the boot probe named.
//!
//! The panel owns SPI2, and the card's session borrows it from here (see
//! [`media`](super::media)). Protocols and refresh state are in
//! [`display::epd::sticky`] and [`display::epd::ssd2677`]. This file runs them.
//! No SSD2677 unit has run its half.

use display::epd::ssd2677::{self, FlushStep, FrameSource, PanelState};
use display::epd::sticky::{self, ProbeRefusal, RedPlane, Ssd1677State, StickyController};
use display::epd::{ssd1677, RefreshMode, SpiOp};
use display::fb::Framebuffer;
use display::Rect;
use embassy_time::{Instant, Timer};
use esp_hal::gpio::{Input, Output};
use esp_hal::spi::master::SpiDma;
use esp_hal::Async;
use hal_ext::spi_dma::{BusyError, EpdBus};
use static_cell::ConstStaticCell;

use super::temperature;

type Bus = EpdBus<
    SpiDma<'static, Async>,
    Output<'static>,
    Output<'static>,
    Input<'static>,
    Output<'static>,
>;

/// Rows in one SSD1677 transfer, which must fit the SPI's DMA buffer.
const SSD1677_CHUNK_ROWS: usize = 20;

/// Rows of an SSD2677 transfer, with both frames packed together. It is static
/// because some refresh futures run on the stack and would each hold one.
static SSD2677_CHUNK: ConstStaticCell<[u8; ssd2677::CHUNK_BYTES]> =
    ConstStaticCell::new([0; ssd2677::CHUNK_BYTES]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelError {
    Spi(esp_hal::spi::Error),
    Busy(BusyError),
}

impl From<esp_hal::spi::Error> for PanelError {
    fn from(err: esp_hal::spi::Error) -> Self {
        Self::Spi(err)
    }
}

impl From<BusyError> for PanelError {
    fn from(err: BusyError) -> Self {
        Self::Busy(err)
    }
}

enum Backend {
    Ssd1677(Ssd1677State),
    Ssd2677 {
        state: PanelState,
        chunk: &'static mut [u8; ssd2677::CHUNK_BYTES],
    },
    /// The probe named no controller, so the panel is sent nothing.
    Refused(ProbeRefusal),
}

/// A refresh that settled.
#[derive(Clone, Copy, Debug)]
pub struct Settled {
    /// The refresh that ran, which can differ from the one requested.
    pub mode: RefreshMode,
    /// How long `BUSY` was held, or zero if nothing was refreshed.
    pub busy_ms: u64,
}

pub struct StickyPanel {
    bus: Bus,
    backend: Backend,
}

impl StickyPanel {
    /// Take the bus over. This sends nothing.
    pub fn new(
        spi: SpiDma<'static, Async>,
        cs: Output<'static>,
        dc: Output<'static>,
        busy: Input<'static>,
        rst: Output<'static>,
        controller: Result<StickyController, ProbeRefusal>,
    ) -> Self {
        Self {
            bus: EpdBus::new(spi, cs, dc, busy, rst),
            backend: match controller {
                Ok(StickyController::Ssd1677) => Backend::Ssd1677(Ssd1677State::new()),
                Ok(StickyController::Ssd2677) => Backend::Ssd2677 {
                    state: PanelState::new(),
                    chunk: SSD2677_CHUNK.take(),
                },
                Err(refusal) => Backend::Refused(refusal),
            },
        }
    }

    /// The bus the card shares. The caller deselects the panel first, and puts
    /// the panel's clock back afterwards.
    pub fn spi_mut(&mut self) -> &mut SpiDma<'static, Async> {
        self.bus.spi_mut()
    }

    pub fn deselect(&mut self) {
        self.bus.deselect_display();
    }

    pub async fn init_panel(&mut self) -> Result<(), PanelError> {
        let start = Instant::now();
        let controller = match &mut self.backend {
            Backend::Ssd1677(state) => {
                *state = Ssd1677State::new();
                run_ops(
                    &mut self.bus,
                    StickyController::Ssd1677,
                    ssd1677::INIT_SEQUENCE,
                )
                .await?;
                state.initialized();
                StickyController::Ssd1677
            }
            Backend::Ssd2677 { state, .. } => {
                *state = PanelState::new();
                run_ops(
                    &mut self.bus,
                    StickyController::Ssd2677,
                    ssd2677::INIT_SEQUENCE,
                )
                .await?;
                state.initialized();
                StickyController::Ssd2677
            }
            Backend::Refused(refusal) => {
                esp_println::println!(
                    "s3-display: no panel controller ({}), nothing sent",
                    refusal.as_str()
                );
                return Ok(());
            }
        };
        esp_println::println!(
            "s3-display: {} init done busy_high={:?} t_ms={}",
            controller.as_str(),
            self.bus.busy_is_high(),
            start.elapsed().as_millis(),
        );
        Ok(())
    }

    /// Returns the refresh that ran.
    ///
    /// Without a controller the frame is dropped and reported as shown. An error
    /// would have the app repaint, and would keep the board from ever sleeping.
    pub async fn flush(
        &mut self,
        fb: &Framebuffer,
        prev_fb: &Framebuffer,
        mode: RefreshMode,
        _dark_background: bool,
        turn_off: bool,
    ) -> Result<RefreshMode, PanelError> {
        let settled = self.refresh(fb, prev_fb, mode, turn_off).await?;
        Ok(settled.mode)
    }

    pub async fn refresh(
        &mut self,
        fb: &Framebuffer,
        prev_fb: &Framebuffer,
        mode: RefreshMode,
        turn_off: bool,
    ) -> Result<Settled, PanelError> {
        let bus = &mut self.bus;
        match &mut self.backend {
            Backend::Ssd1677(state) if mode == RefreshMode::PowerDown => {
                power_down_ssd1677(bus, state).await?;
                Ok(Settled { mode, busy_ms: 0 })
            }
            Backend::Ssd1677(state) => {
                refresh_ssd1677(bus, state, fb, prev_fb, mode, turn_off).await
            }
            Backend::Ssd2677 { state, chunk } => {
                refresh_ssd2677(bus, state, chunk, fb, prev_fb, mode, turn_off).await
            }
            Backend::Refused(refusal) => {
                esp_println::println!(
                    "s3-display: no panel controller ({}), {:?} frame dropped",
                    refusal.as_str(),
                    mode
                );
                Ok(Settled { mode, busy_ms: 0 })
            }
        }
    }

    /// Give an SSD1677 the frame on the glass ahead of the next page turn. An
    /// SSD2677 takes both frames with each refresh.
    pub async fn prestage_frame(&mut self, fb: &Framebuffer) -> Result<(), PanelError> {
        if let Backend::Ssd1677(state) = &mut self.backend {
            if state.wants_red() {
                write_ssd1677_ram(&mut self.bus, ssd1677::CMD_WRITE_RAM_RED, fb).await?;
                state.red_staged();
            }
        }
        Ok(())
    }

    /// Put the controller into deep sleep. The next [`Self::init_panel`] wakes
    /// it.
    pub async fn sleep(&mut self) -> Result<(), PanelError> {
        let controller = match &mut self.backend {
            Backend::Ssd1677(state) => {
                power_down_ssd1677(&mut self.bus, state).await?;
                self.bus
                    .command(ssd1677::CMD_DEEP_SLEEP, &[sticky::SSD1677_DEEP_SLEEP])
                    .await?;
                state.slept();
                Timer::after_millis(sticky::SSD1677_SLEEP_SETTLE_MS).await;
                StickyController::Ssd1677
            }
            Backend::Ssd2677 { state, .. } => {
                let ops = state.begin_sleep();
                run_ops(&mut self.bus, StickyController::Ssd2677, ops).await?;
                state.finish_sleep();
                StickyController::Ssd2677
            }
            Backend::Refused(_) => return Ok(()),
        };
        esp_println::println!("s3-display: {} deep sleep sent", controller.as_str());
        Ok(())
    }
}

async fn run_ops(
    bus: &mut Bus,
    controller: StickyController,
    ops: &[SpiOp],
) -> Result<(), PanelError> {
    for op in ops {
        match (op, controller) {
            // Seeed uses the probe's pulse with both controllers.
            (SpiOp::Reset, StickyController::Ssd1677) => {
                bus.reset_for(sticky::PROBE_RESET_LOW_MS, sticky::PROBE_RESET_SETTLE_MS)
                    .await;
            }
            (SpiOp::Reset, StickyController::Ssd2677) => {
                bus.reset_for(ssd2677::RESET_LOW_MS, ssd2677::RESET_SETTLE_MS)
                    .await;
            }
            (SpiOp::WaitBusy, StickyController::Ssd1677) => bus.wait_ready().await?,
            (SpiOp::WaitBusy, StickyController::Ssd2677) => {
                bus.wait_idle_high_after(ssd2677::BUSY_GRACE_MS).await?;
            }
            (SpiOp::Command { cmd, data }, _) => bus.command(*cmd, data).await?,
        }
    }
    Ok(())
}

async fn refresh_ssd1677(
    bus: &mut Bus,
    state: &mut Ssd1677State,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    requested: RefreshMode,
    turn_off: bool,
) -> Result<Settled, PanelError> {
    let start = Instant::now();
    let plan = state.begin_refresh(requested, turn_off);
    if plan.needs_init {
        run_ops(bus, StickyController::Ssd1677, ssd1677::INIT_SEQUENCE).await?;
    }
    write_ssd1677_ram(bus, ssd1677::CMD_WRITE_RAM_BW, fb).await?;
    match plan.red {
        RedPlane::Keep => {}
        RedPlane::Previous => {
            write_ssd1677_ram(bus, ssd1677::CMD_WRITE_RAM_RED, prev_fb).await?;
        }
        RedPlane::Current => write_ssd1677_ram(bus, ssd1677::CMD_WRITE_RAM_RED, fb).await?,
    }
    bus.command(ssd1677::CMD_BORDER_WAVEFORM, &plan.border)
        .await?;
    bus.command(ssd1677::CMD_DISPLAY_UPDATE_CTRL1, &plan.update_control_1)
        .await?;
    let busy_ms = activate_ssd1677(bus, &plan.update_control_2).await?;

    let settled = Settled {
        mode: plan.effective_mode,
        busy_ms,
    };
    state.finish_refresh(plan);
    esp_println::println!(
        "s3-display: ssd1677 refresh mode={:?} asked={:?} busy_ms={} total_ms={} temp=internal panel_boot_c={:?} sht40_centi_c={:?}",
        settled.mode,
        requested,
        busy_ms,
        start.elapsed().as_millis(),
        temperature::panel_at_boot_c(),
        temperature::sht40_centi_c(),
    );
    log_refresh(settled, false, start, state.is_powered());
    Ok(settled)
}

/// Run an update sequence, and return how long `BUSY` was held.
async fn activate_ssd1677(bus: &mut Bus, sequence: &[u8; 1]) -> Result<u64, PanelError> {
    bus.command(ssd1677::CMD_DISPLAY_UPDATE_CTRL2, sequence)
        .await?;
    bus.command(ssd1677::CMD_MASTER_ACTIVATION, &[]).await?;
    let start = Instant::now();
    bus.wait_ready().await?;
    Ok(start.elapsed().as_millis())
}

async fn power_down_ssd1677(bus: &mut Bus, state: &mut Ssd1677State) -> Result<(), PanelError> {
    if !state.begin_power_down() {
        return Ok(());
    }
    // FreeInk also puts the border setting back before it powers down.
    let border = sticky::ssd1677_border(RefreshMode::PowerDown);
    bus.command(ssd1677::CMD_BORDER_WAVEFORM, &[border]).await?;
    let sequence = sticky::ssd1677_update_control_2(RefreshMode::PowerDown, true);
    activate_ssd1677(bus, &[sequence]).await?;
    state.finish_power_down();
    Ok(())
}

async fn write_ssd1677_ram(
    bus: &mut Bus,
    ram_command: u8,
    fb: &Framebuffer,
) -> Result<(), PanelError> {
    let rect = Rect::FULL;
    bus.command(ssd1677::CMD_SET_RAM_X_RANGE, &ssd1677::ram_x_range(rect))
        .await?;
    bus.command(ssd1677::CMD_SET_RAM_Y_RANGE, &ssd1677::ram_y_range(rect))
        .await?;
    bus.command(
        ssd1677::CMD_SET_RAM_X_COUNTER,
        &ssd1677::ram_x_counter(rect),
    )
    .await?;
    bus.command(
        ssd1677::CMD_SET_RAM_Y_COUNTER,
        &ssd1677::ram_y_counter(rect),
    )
    .await?;

    bus.begin_ram_write(ram_command).await?;
    let mut result = Ok(());
    for y in (0..display::HEIGHT).step_by(SSD1677_CHUNK_ROWS) {
        result = bus.ram_chunk(fb.band(y, SSD1677_CHUNK_ROWS)).await;
        if result.is_err() {
            break;
        }
    }
    bus.end_ram_write();
    Ok(result?)
}

async fn refresh_ssd2677(
    bus: &mut Bus,
    state: &mut PanelState,
    chunk: &mut [u8; ssd2677::CHUNK_BYTES],
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    requested: RefreshMode,
    turn_off: bool,
) -> Result<Settled, PanelError> {
    let start = Instant::now();
    let sht40_c = temperature::sht40_c();
    let plan = state.begin_flush(requested, sht40_c, turn_off);
    let mut busy_ms = 0;
    for step in plan.steps() {
        match *step {
            FlushStep::Init => {
                run_ops(bus, StickyController::Ssd2677, ssd2677::INIT_SEQUENCE).await?;
            }
            FlushStep::Command { cmd, data } => bus.command(cmd, data).await?,
            FlushStep::WriteFrame(source) => {
                write_ssd2677_frame(bus, chunk, source, fb, prev_fb).await?;
            }
            FlushStep::WaitIdle => {
                bus.wait_idle_high_after(ssd2677::BUSY_GRACE_MS).await?;
            }
            FlushStep::WaitRefresh => busy_ms = bus.wait_uc_idle_high_asserted().await?,
            FlushStep::DelayMs(ms) => Timer::after_millis(ms).await,
        }
    }
    let settled = Settled {
        mode: plan.effective_mode,
        busy_ms,
    };
    let waveform = plan.waveform_code;
    state.finish_flush(plan);
    esp_println::println!(
        "s3-display: ssd2677 refresh mode={:?} asked={:?} busy_ms={} total_ms={} temp={} sht40_centi_c={:?} waveform={:02X?}",
        settled.mode,
        requested,
        busy_ms,
        start.elapsed().as_millis(),
        if sht40_c.is_some() { "sht40" } else { "default" },
        temperature::sht40_centi_c(),
        waveform,
    );
    log_refresh(settled, true, start, state.is_powered());
    Ok(settled)
}

async fn write_ssd2677_frame(
    bus: &mut Bus,
    chunk: &mut [u8; ssd2677::CHUNK_BYTES],
    source: FrameSource,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
) -> Result<(), PanelError> {
    bus.begin_ram_write(ssd2677::CMD_WRITE_FRAME).await?;
    let mut result = Ok(());
    for index in 0..ssd2677::FRAME_CHUNKS {
        if index == 0 || !source.is_uniform() {
            ssd2677::fill_chunk(source, fb.bytes(), prev_fb.bytes(), index, chunk);
        }
        result = bus.ram_chunk(chunk).await;
        if result.is_err() {
            break;
        }
    }
    bus.end_ram_write();
    Ok(result?)
}

/// The line `tools/bench` reads refreshes from.
fn log_refresh(settled: Settled, busy_low: bool, start: Instant, screen_on: bool) {
    bench_log!(
        "bench: refresh mode={:?} busy_ms={} busy_low={} elapsed_ms={} screen_on={} t_ms={}",
        settled.mode,
        settled.busy_ms,
        busy_low,
        start.elapsed().as_millis(),
        screen_on,
        Instant::now().as_millis(),
    );
}
