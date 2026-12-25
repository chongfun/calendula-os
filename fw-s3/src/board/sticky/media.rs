//! The panel and the card, which share SPI2.
//!
//! [`SharedBus`] owns SPI2 through the panel, and is what a card session runs
//! over. The session's block device borrows the whole bus, so nothing can paint
//! during a session except through [`SessionProgress::report`], which hands that
//! device back.
//!
//! The card is not driven yet. Every session finds none, and the boot pads keep
//! it powered and deselected so it stays off the lines.

use core::convert::Infallible;

use app_core::DisplayCommand;
use display::epd::RefreshMode;
use display::fb::Framebuffer;
use embassy_time::Instant;
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};
use storage::card::{
    CountingDevice, NoProgress, Root, SessionError, SessionProgress, StorageTransport,
};

use super::panel::{PanelError, StickyPanel};
use super::{BoardFrontlight, BoardPanel};

storage::impl_transport_card!(pub NoCard, SharedBus, NoCardDevice);

/// SPI2, with the panel on it. Between sessions the bus is the panel's, at the
/// panel's clock.
pub struct SharedBus {
    panel: StickyPanel,
}

impl StorageTransport for SharedBus {
    type Device<'a> = NoCardDevice<'a>;

    fn is_warm(&self) -> bool {
        false
    }

    fn invalidate_card(&mut self) {}

    fn acquire_device(&mut self) -> Result<NoCardDevice<'_>, SessionError> {
        Err(SessionError::CardInit)
    }
}

/// Never exists. It stands for the card, which borrows the bus and the panel
/// with it.
pub struct NoCardDevice<'a> {
    never: Infallible,
    bus: &'a mut SharedBus,
}

impl BlockDevice for NoCardDevice<'_> {
    type Error = Infallible;

    fn read(&self, _blocks: &mut [Block], _start: BlockIdx) -> Result<(), Infallible> {
        match self.never {}
    }

    fn write(&self, _blocks: &[Block], _start: BlockIdx) -> Result<(), Infallible> {
        match self.never {}
    }

    fn num_blocks(&self) -> Result<BlockCount, Infallible> {
        match self.never {}
    }
}

pub struct RescanProgress<'a> {
    painter: &'a mut dyn crate::sd_session::DisplayPainter<BoardPanel>,
}

impl SessionProgress<SharedBus> for RescanProgress<'_> {
    fn now_ms(&mut self) -> u64 {
        Instant::now().as_millis()
    }

    fn report(&mut self, device: &mut NoCardDevice<'_>, percent: u8) {
        self.painter.paint(&mut device.bus.panel, percent);
    }
}

pub struct StickyMedia {
    bus: SharedBus,
    /// Two frames for [`panel_bench`](super::panel_bench), until it has run.
    #[cfg(feature = "bench-selftest")]
    bench_frames: Option<[&'static mut Framebuffer; 2]>,
}

impl StickyMedia {
    pub fn new(panel: StickyPanel) -> Self {
        esp_println::println!("s3-media: this build mounts no card");
        Self {
            bus: SharedBus { panel },
            #[cfg(feature = "bench-selftest")]
            bench_frames: None,
        }
    }

    #[cfg(feature = "bench-selftest")]
    pub fn lend_bench_frames(&mut self, frames: Option<[&'static mut Framebuffer; 2]>) {
        self.bench_frames = frames.filter(|_| super::panel_bench::selected());
    }

    pub fn panel_mut(&mut self) -> &mut BoardPanel {
        &mut self.bus.panel
    }

    pub fn can_show_gray(&self) -> bool {
        false
    }

    pub async fn init_panel(&mut self) -> Result<(), PanelError> {
        self.bus.panel.init_panel().await
    }

    pub async fn flush(
        &mut self,
        fb: &Framebuffer,
        prev_fb: &Framebuffer,
        mode: RefreshMode,
        dark_background: bool,
        turn_off: bool,
    ) -> Result<RefreshMode, PanelError> {
        let ran = self
            .bus
            .panel
            .flush(fb, prev_fb, mode, dark_background, turn_off)
            .await?;
        #[cfg(feature = "bench-selftest")]
        if let Some(frames) = self.bench_frames.take() {
            let timed = super::panel_bench::time_refreshes(&mut self.bus.panel, fb, frames).await;
            fw_common::bench_selftest::note_panel_timing(matches!(timed, Ok(true)));
            timed?;
        }
        Ok(ran)
    }

    pub async fn prestage_frame(&mut self, fb: &Framebuffer) -> Result<(), PanelError> {
        self.bus.panel.prestage_frame(fb).await
    }

    pub async fn sleep_panel(&mut self) -> Result<(), PanelError> {
        self.bus.panel.sleep().await
    }

    pub fn arm_sleep_holds(&mut self) {}

    pub fn release_sleep_holds(&mut self) {}

    pub fn card(&mut self) -> NoCard<'_, NoProgress> {
        NoCard::new(&mut self.bus)
    }

    pub fn with_root<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, CountingDevice<NoCardDevice<'a>>>) -> R,
    ) -> Result<R, SessionError> {
        self.card().with_root(f)
    }

    pub fn with_reporting_card<R>(
        &mut self,
        painter: &mut dyn crate::sd_session::DisplayPainter<BoardPanel>,
        f: impl FnOnce(&mut NoCard<'_, RescanProgress<'_>>) -> R,
    ) -> R {
        let mut progress = RescanProgress { painter };
        f(&mut NoCard::reporting(&mut self.bus, &mut progress))
    }

    pub async fn upload_session(
        &mut self,
        frontlight: &mut BoardFrontlight,
        frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
    ) -> Option<DisplayCommand> {
        crate::sd_session::upload_session(&mut self.bus, frontlight, frontlight_tracker).await
    }
}
