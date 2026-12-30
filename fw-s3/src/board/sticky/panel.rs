//! The Sticky's panel, behind whichever controller the boot probe named.
//!
//! The panel owns SPI2, and the card's session borrows it from here (see
//! [`media`](super::media)). Protocols and refresh state are in
//! [`display::epd::sticky`] and [`display::epd::ssd2677`]. This file runs them.
//! No SSD2677 unit has run its half.

use display::epd::ssd2677::{self, FlushStep, FrameSource, PanelState};
use display::epd::sticky::{
    self, ProbeRefusal, RamFrame, RefreshStep, Ssd1677State, StickyController,
};
use display::epd::uc8279_text::{Glass, TextPass};
use display::epd::uc8279_x4::RamPlane;
use display::epd::{ssd1677, ssd1677_text, RefreshMode, SpiOp};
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

/// Rows in one SSD1677 transfer. The DMA reads them straight from the frame,
/// so they need no room in the SPI's own buffer.
const SSD1677_CHUNK_ROWS: usize = 20;

type Chunk = [u8; ssd2677::CHUNK_BYTES];

/// Rows that are worked out as they are sent: an SSD2677's, with both frames
/// packed together, or an SSD1677's around a gray page. It is static because
/// some refresh futures run on the stack and would each hold one.
static CHUNK: ConstStaticCell<Chunk> = ConstStaticCell::new([0; ssd2677::CHUNK_BYTES]);
const _: () = assert!(ssd2677::CHUNK_BYTES == SSD1677_CHUNK_ROWS * display::ROW_BYTES);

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
    Ssd2677(PanelState),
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

/// The first refresh that a boot tried, for `sleep_bench`.
#[cfg(feature = "bench-selftest")]
#[derive(Clone, Copy)]
pub struct FirstFlush {
    /// The refresh that ran, or `None` if it failed.
    pub ran: Option<RefreshMode>,
    pub took_ms: u64,
    pub ended: Instant,
}

pub struct StickyPanel {
    bus: Bus,
    backend: Backend,
    chunk: &'static mut Chunk,
    /// The first [`Self::flush`] of this boot.
    #[cfg(feature = "bench-selftest")]
    first_flush: Option<FirstFlush>,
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
                Ok(StickyController::Ssd2677) => Backend::Ssd2677(PanelState::new()),
                Err(refusal) => Backend::Refused(refusal),
            },
            chunk: CHUNK.take(),
            #[cfg(feature = "bench-selftest")]
            first_flush: None,
        }
    }

    #[cfg(feature = "bench-selftest")]
    pub fn first_flush(&self) -> Option<FirstFlush> {
        self.first_flush
    }

    /// Only the SSD1677 has a gray waveform.
    pub fn can_show_gray(&self) -> bool {
        matches!(self.backend, Backend::Ssd1677(_))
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
            Backend::Ssd2677(state) => {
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
        #[cfg(feature = "bench-selftest")]
        let started = Instant::now();
        let ran = self.refresh(fb, prev_fb, mode, turn_off).await;
        #[cfg(feature = "bench-selftest")]
        self.first_flush.get_or_insert_with(|| FirstFlush {
            ran: ran.as_ref().ok().map(|settled| settled.mode),
            took_ms: started.elapsed().as_millis(),
            ended: Instant::now(),
        });
        Ok(ran?.mode)
    }

    pub async fn refresh(
        &mut self,
        fb: &Framebuffer,
        prev_fb: &Framebuffer,
        mode: RefreshMode,
        turn_off: bool,
    ) -> Result<Settled, PanelError> {
        let bus = &mut self.bus;
        let chunk = &mut *self.chunk;
        match &mut self.backend {
            Backend::Ssd1677(state) if mode == RefreshMode::PowerDown => {
                run_ops(bus, StickyController::Ssd1677, state.begin_power_down()).await?;
                state.finish_power_down();
                Ok(Settled { mode, busy_ms: 0 })
            }
            Backend::Ssd1677(state) if fb.gray_plane().is_some() => {
                refresh_ssd1677_gray(bus, state, chunk, fb, prev_fb, mode, turn_off).await
            }
            Backend::Ssd1677(state) => {
                refresh_ssd1677(bus, state, chunk, fb, prev_fb, mode, turn_off).await
            }
            Backend::Ssd2677(state) => {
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
                let controller = StickyController::Ssd1677;
                let sent = run_ops(&mut self.bus, controller, state.begin_sleep()).await;
                if let Err(err) = sent {
                    esp_println::println!(
                        "s3-display: ssd1677 sleep err={:?}, trying again after a reset",
                        err
                    );
                    run_ops(&mut self.bus, controller, state.begin_sleep()).await?;
                }
                state.finish_sleep();
                Timer::after_millis(sticky::SSD1677_SLEEP_SETTLE_MS).await;
                StickyController::Ssd1677
            }
            Backend::Ssd2677(state) => {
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
        match op {
            SpiOp::Reset => {
                let (low_ms, settle_ms) = controller.reset_pulse_ms();
                bus.reset_for(low_ms, settle_ms).await;
            }
            SpiOp::WaitBusy if controller.busy_idles_high() => {
                bus.wait_idle_high_after(controller.busy_grace_ms()).await?;
            }
            SpiOp::WaitBusy => {
                bus.wait_idle_low_after(controller.busy_grace_ms()).await?;
            }
            SpiOp::Command { cmd, data } => bus.command(*cmd, data).await?,
        }
    }
    Ok(())
}

/// Show a frame with gray in it.
///
/// A full refresh has no gray. When one is due it shows the rest of the page,
/// and the second pass moves only the gray pixels.
async fn refresh_ssd1677_gray(
    bus: &mut Bus,
    state: &mut Ssd1677State,
    chunk: &mut Chunk,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    requested: RefreshMode,
    turn_off: bool,
) -> Result<Settled, PanelError> {
    let settled = if let Some(pass) = state.gray_pass(requested) {
        let busy_ms = send_ssd1677_gray(bus, state, chunk, Glass::Frame(prev_fb), fb, pass).await?;
        Settled {
            mode: requested,
            busy_ms,
        }
    } else {
        let full = RefreshMode::Full;
        let shown = refresh_ssd1677(bus, state, chunk, fb, prev_fb, full, false).await?;
        let pass = TextPass::Normal;
        let gray_ms = send_ssd1677_gray(bus, state, chunk, Glass::BlackOf(fb), fb, pass).await?;
        Settled {
            mode: shown.mode,
            busy_ms: shown.busy_ms + gray_ms,
        }
    };
    if turn_off {
        run_ops(bus, StickyController::Ssd1677, state.begin_power_down()).await?;
        state.finish_power_down();
    }
    Ok(settled)
}

/// Turn the glass from `shown` to the three tones of `next` in one refresh, and
/// return how long `BUSY` was held for it. An ordinary refresh loads the
/// panel's own waveform and voltages again.
async fn send_ssd1677_gray(
    bus: &mut Bus,
    state: &mut Ssd1677State,
    chunk: &mut Chunk,
    shown: Glass<'_>,
    next: &Framebuffer,
    pass: TextPass,
) -> Result<u64, PanelError> {
    let start = Instant::now();
    state.begin_gray();
    for (cmd, data) in [
        (
            ssd1677::CMD_DISPLAY_UPDATE_CTRL2,
            &ssd1677_text::load_panel_vcom(pass)[..],
        ),
        (ssd1677::CMD_MASTER_ACTIVATION, &[]),
    ] {
        bus.command(cmd, data).await?;
    }
    bus.wait_idle_low_after(StickyController::Ssd1677.busy_grace_ms())
        .await?;
    let loaded_ms = start.elapsed().as_millis();

    for plane in [RamPlane::New, RamPlane::Old] {
        let command = ssd1677_text::ram_command(plane);
        stream_ssd1677_ram(bus, chunk, command, |row, out| {
            ssd1677_text::fill_rows(shown, next, pass, plane, row, out);
        })
        .await?;
    }
    for (cmd, data) in [
        (ssd1677::CMD_WRITE_LUT, &ssd1677_text::table(pass)[..]),
        (ssd1677::CMD_GATE_VOLTAGE, &ssd1677_text::GATE_VOLTAGE),
        (ssd1677::CMD_SOURCE_VOLTAGE, &ssd1677_text::SOURCE_VOLTAGES),
        (ssd1677::CMD_BORDER_WAVEFORM, &ssd1677_text::BORDER),
        (
            ssd1677::CMD_DISPLAY_UPDATE_CTRL1,
            &ssd1677::update_control_1(RefreshMode::Fast),
        ),
        (
            ssd1677::CMD_DISPLAY_UPDATE_CTRL2,
            &ssd1677_text::UPDATE_SEQUENCE,
        ),
        (ssd1677::CMD_MASTER_ACTIVATION, &[]),
    ] {
        bus.command(cmd, data).await?;
    }
    let sent_ms = start.elapsed().as_millis();
    let activated = Instant::now();
    bus.wait_ready().await?;
    let busy_ms = activated.elapsed().as_millis();
    state.finish_gray();
    bench_log!(
        "bench: refresh mode={:?} gray=true busy_ms={} send_ms={} load_ms={} elapsed_ms={} screen_on=true t_ms={}",
        match pass {
            TextPass::Normal => RefreshMode::Fast,
            TextPass::Clean => RefreshMode::FastClean,
        },
        busy_ms,
        sent_ms,
        loaded_ms,
        start.elapsed().as_millis(),
        Instant::now().as_millis(),
    );
    Ok(busy_ms)
}

/// Send one plane of the SSD1677, each run of rows worked out by `fill`.
async fn stream_ssd1677_ram(
    bus: &mut Bus,
    chunk: &mut Chunk,
    ram_command: u8,
    fill: impl Fn(u16, &mut Chunk),
) -> Result<(), PanelError> {
    begin_ssd1677_ram(bus, ram_command).await?;
    let mut result = Ok(());
    for row in (0..display::HEIGHT).step_by(SSD1677_CHUNK_ROWS) {
        fill(row as u16, chunk);
        result = bus.ram_chunk(chunk).await;
        if result.is_err() {
            break;
        }
    }
    bus.end_ram_write();
    Ok(result?)
}

async fn refresh_ssd1677(
    bus: &mut Bus,
    state: &mut Ssd1677State,
    chunk: &mut Chunk,
    fb: &Framebuffer,
    prev_fb: &Framebuffer,
    requested: RefreshMode,
    turn_off: bool,
) -> Result<Settled, PanelError> {
    let start = Instant::now();
    let plan = state.begin_refresh(requested, turn_off);
    let mut busy_ms = 0;
    for step in plan.steps() {
        match step {
            RefreshStep::Init => {
                run_ops(bus, StickyController::Ssd1677, ssd1677::INIT_SEQUENCE).await?;
            }
            RefreshStep::WriteRam { cmd, frame } => match frame {
                RamFrame::Current => write_ssd1677_ram(bus, cmd, fb).await?,
                RamFrame::Previous => write_ssd1677_ram(bus, cmd, prev_fb).await?,
                RamFrame::LeavingGray => {
                    stream_ssd1677_ram(bus, chunk, cmd, |row, out| {
                        ssd1677_text::fill_rows_leaving_gray(prev_fb, fb, row, out);
                    })
                    .await?;
                }
            },
            RefreshStep::Command { cmd, data } => bus.command(cmd, data).await?,
            RefreshStep::WaitRefresh => {
                let activated = Instant::now();
                bus.wait_ready().await?;
                busy_ms = activated.elapsed().as_millis();
            }
        }
    }

    let settled = Settled {
        mode: plan.effective_mode,
        busy_ms,
    };
    state.finish_refresh(plan);
    bench_log!(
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

async fn write_ssd1677_ram(
    bus: &mut Bus,
    ram_command: u8,
    fb: &Framebuffer,
) -> Result<(), PanelError> {
    begin_ssd1677_ram(bus, ram_command).await?;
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

/// Address the whole panel, and start a write to the plane `ram_command` names.
async fn begin_ssd1677_ram(bus: &mut Bus, ram_command: u8) -> Result<(), PanelError> {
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

    Ok(bus.begin_ram_write(ram_command).await?)
}

async fn refresh_ssd2677(
    bus: &mut Bus,
    state: &mut PanelState,
    chunk: &mut Chunk,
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
            FlushStep::WaitRefresh => {
                busy_ms = bus
                    .wait_idle_high_asserted(ssd2677::REFRESH_ASSERT_MS)
                    .await?;
            }
            FlushStep::DelayMs(ms) => Timer::after_millis(ms).await,
        }
    }
    let settled = Settled {
        mode: plan.effective_mode,
        busy_ms,
    };
    let waveform = plan.waveform_code;
    state.finish_flush(plan);
    bench_log!(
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
    chunk: &mut Chunk,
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
