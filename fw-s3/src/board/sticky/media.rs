//! Stand-ins for the panel and the card, so the shared tasks run before the
//! shared SPI bus exists. Nothing here touches the bus. Frames are dropped and
//! reported as shown, and every session finds no card.

use core::convert::Infallible;
use core::marker::PhantomData;

use app_core::DisplayCommand;
use display::epd::RefreshMode;
use display::fb::Framebuffer;
use embassy_time::Instant;
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};
use storage::card::{
    CountingDevice, NoProgress, Root, SessionError, SessionProgress, StorageTransport,
};

use super::{BoardFrontlight, BoardPanel};

/// What a panel on SPI2 can fail with. This stand-in always succeeds.
type PanelError = esp_hal::spi::Error;

storage::impl_transport_card!(pub NoCard, NoCardBus, NoCardDevice);

pub struct NoPanel;

impl NoPanel {
    pub async fn init_panel(&mut self) -> Result<(), PanelError> {
        Ok(())
    }

    pub async fn flush(
        &mut self,
        _fb: &Framebuffer,
        _prev_fb: &Framebuffer,
        mode: RefreshMode,
        _dark_background: bool,
        _turn_off: bool,
    ) -> Result<RefreshMode, PanelError> {
        Ok(mode)
    }

    pub async fn prestage_frame(&mut self, _fb: &Framebuffer) -> Result<(), PanelError> {
        Ok(())
    }
}

pub struct NoCardBus;

impl StorageTransport for NoCardBus {
    type Device<'a> = NoCardDevice<'a>;

    fn is_warm(&self) -> bool {
        false
    }

    fn invalidate_card(&mut self) {}

    fn acquire_device(&mut self) -> Result<NoCardDevice<'_>, SessionError> {
        Err(SessionError::CardInit)
    }
}

/// Never exists. It names the device type of a bus that has none.
pub struct NoCardDevice<'a> {
    never: Infallible,
    bus: PhantomData<&'a mut NoCardBus>,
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
    panel: &'a mut NoPanel,
    painter: &'a mut dyn crate::sd_session::DisplayPainter<BoardPanel>,
}

impl SessionProgress<NoCardBus> for RescanProgress<'_> {
    fn now_ms(&mut self) -> u64 {
        Instant::now().as_millis()
    }

    fn report(&mut self, _device: &mut NoCardDevice<'_>, percent: u8) {
        self.painter.paint(self.panel, percent);
    }
}

pub struct StickyMedia {
    panel: NoPanel,
    sd: NoCardBus,
}

impl StickyMedia {
    pub fn new() -> Self {
        esp_println::println!("s3-media: this build drives no panel and mounts no card");
        Self {
            panel: NoPanel,
            sd: NoCardBus,
        }
    }

    pub fn panel_mut(&mut self) -> &mut BoardPanel {
        &mut self.panel
    }

    pub fn can_show_gray(&self) -> bool {
        false
    }

    pub async fn init_panel(&mut self) -> Result<(), PanelError> {
        self.panel.init_panel().await
    }

    pub async fn flush(
        &mut self,
        fb: &Framebuffer,
        prev_fb: &Framebuffer,
        mode: RefreshMode,
        dark_background: bool,
        turn_off: bool,
    ) -> Result<RefreshMode, PanelError> {
        self.panel
            .flush(fb, prev_fb, mode, dark_background, turn_off)
            .await
    }

    pub async fn prestage_frame(&mut self, fb: &Framebuffer) -> Result<(), PanelError> {
        self.panel.prestage_frame(fb).await
    }

    pub async fn sleep_panel(&mut self) -> Result<(), PanelError> {
        Ok(())
    }

    pub fn arm_sleep_holds(&mut self) {}

    pub fn release_sleep_holds(&mut self) {}

    pub fn card(&mut self) -> NoCard<'_, NoProgress> {
        NoCard::new(&mut self.sd)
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
        let mut progress = RescanProgress {
            panel: &mut self.panel,
            painter,
        };
        f(&mut NoCard::reporting(&mut self.sd, &mut progress))
    }

    pub async fn upload_session(
        &mut self,
        frontlight: &mut BoardFrontlight,
        frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
    ) -> Option<DisplayCommand> {
        crate::sd_session::upload_session(&mut self.sd, frontlight, frontlight_tracker).await
    }
}
