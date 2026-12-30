//! The panel and the card, which share SPI2.
//!
//! [`StickyBus`] is this board's half of [`storage::shared_spi`], which keeps
//! the two apart. The display task owns it, so a refresh and a card session
//! never overlap. A session holds the panel too, and paints only through
//! [`SessionProgress::report`].

use app_core::DisplayCommand;
use display::epd::sticky::SPI_HZ;
use display::epd::RefreshMode;
use display::fb::Framebuffer;
use embassy_time::Instant;
use embedded_sdmmc::embedded_sdmmc_types::sdcard::CardType;
use embedded_sdmmc::SdCard;
use esp_hal::delay::Delay;
use esp_hal::gpio::Input;
use esp_hal::spi::master::SpiDma;
use esp_hal::Async;
use storage::card::{CountingDevice, NoProgress, Root, SessionError, SessionProgress};
use storage::shared_spi::{CardSpi, SharedBus, SharedSpi, SlotWatch, SpiCard};

use super::pads::CardSelect;
use super::panel::{PanelError, StickyPanel};
use super::{spi_config, BoardFrontlight, BoardPanel};

pub type StickyCardBus = SharedBus<StickyBus>;
pub type StickyCardDevice<'a> = SpiCard<'a, StickyBus>;

storage::impl_transport_card!(pub StickyCard, StickyCardBus, StickyCardDevice);

/// SPI2 with the panel on it, and the card's select and detect lines.
pub struct StickyBus {
    panel: StickyPanel,
    card_select: CardSelect,
    /// Low while a card is in the slot. The input task reads it too.
    card_detect: &'static Input<'static>,
}

#[cfg(feature = "bench-selftest")]
impl StickyBus {
    pub fn panel_mut(&mut self) -> &mut StickyPanel {
        &mut self.panel
    }
}

impl SharedSpi for StickyBus {
    type Spi = SpiDma<'static, Async>;
    type Delay = Delay;

    const PANEL_HZ: u32 = SPI_HZ;
    /// What Seeed's own firmware runs the card at.
    const CARD_HZ: u32 = 20_000_000;

    fn spi_mut(&mut self) -> &mut Self::Spi {
        self.panel.spi_mut()
    }

    fn set_clock(&mut self, hz: u32) {
        self.panel
            .spi_mut()
            .apply_config(&spi_config(hz))
            .expect("the panel and card clocks are static and valid");
    }

    fn deselect_panel(&mut self) {
        self.panel.deselect();
    }

    fn select_card(&mut self) {
        self.card_select.select();
    }

    fn deselect_card(&mut self) {
        self.card_select.deselect();
    }

    fn card_present(&self) -> bool {
        self.card_detect.is_low()
    }

    fn slot_watch(&self) -> &SlotWatch {
        &super::CARD_SLOT
    }

    fn delay(&self) -> Delay {
        Delay::new()
    }

    #[allow(unsafe_code)] // The card driver marks this call unsafe.
    fn mark_identified(card: &SdCard<CardSpi<'_, Self>, Delay>, card_type: CardType) {
        // SAFETY: an earlier session identified the card as `card_type`, and
        // the card rail stays on until deep sleep, which ends in a reset. If the
        // card was swapped between sessions, the new one refuses to mount and
        // the session starts over.
        unsafe { card.mark_card_as_init(card_type) };
    }
}

pub struct RescanProgress<'a> {
    painter: &'a mut dyn crate::sd_session::DisplayPainter<BoardPanel>,
}

impl SessionProgress<StickyCardBus> for RescanProgress<'_> {
    fn now_ms(&mut self) -> u64 {
        Instant::now().as_millis()
    }

    fn report(&mut self, device: &mut StickyCardDevice<'_>, percent: u8) {
        device.lend_panel(|bus| self.painter.paint(&mut bus.panel, percent));
    }
}

pub struct StickyMedia {
    bus: StickyCardBus,
    /// Two frames for [`panel_bench`](super::panel_bench), until it has run.
    #[cfg(feature = "bench-selftest")]
    bench_frames: Option<[&'static mut Framebuffer; 2]>,
    /// Whether [`card_bench`](super::card_bench) still has to run.
    #[cfg(feature = "bench-selftest")]
    card_bench_due: bool,
    /// Whether PSRAM started, until [`sleep_bench`](super::sleep_bench) has run.
    #[cfg(feature = "bench-selftest")]
    sleep_bench_due: Option<bool>,
}

impl StickyMedia {
    pub fn new(
        panel: StickyPanel,
        card_select: CardSelect,
        card_detect: &'static Input<'static>,
    ) -> Self {
        Self {
            bus: SharedBus::new(StickyBus {
                panel,
                card_select,
                card_detect,
            }),
            #[cfg(feature = "bench-selftest")]
            bench_frames: None,
            #[cfg(feature = "bench-selftest")]
            card_bench_due: super::card_bench::selected(),
            #[cfg(feature = "bench-selftest")]
            sleep_bench_due: None,
        }
    }

    #[cfg(feature = "bench-selftest")]
    pub fn lend_bench_frames(&mut self, frames: Option<[&'static mut Framebuffer; 2]>) {
        self.sleep_bench_due = super::sleep_bench::selected().then_some(frames.is_some());
        self.bench_frames =
            frames.filter(|_| super::panel_bench::selected() || super::gray_bench::selected());
    }

    /// The panel for a plate, which the display task paints without `flush`.
    /// This identifies a card put in since the last session before it returns
    /// the panel, as `flush` does.
    pub fn plate_panel(&mut self) -> &mut BoardPanel {
        self.bus.identify_new_card();
        self.panel()
    }

    fn panel(&mut self) -> &mut BoardPanel {
        &mut self.bus.board_mut().panel
    }

    pub fn can_show_gray(&self) -> bool {
        false
    }

    /// This does not identify a new card first, unlike `flush`. Init and sleep
    /// send a few fixed bytes, as the boot probe of the panel does before any
    /// session can run. Each card tested was identified after that probe.
    pub async fn init_panel(&mut self) -> Result<(), PanelError> {
        self.panel().init_panel().await
    }

    pub async fn flush(
        &mut self,
        fb: &Framebuffer,
        prev_fb: &Framebuffer,
        mode: RefreshMode,
        dark_background: bool,
        turn_off: bool,
    ) -> Result<RefreshMode, PanelError> {
        // A card put in since the last session is still in SD mode, where it can
        // take panel traffic for commands.
        self.bus.identify_new_card();
        let ran = self
            .panel()
            .flush(fb, prev_fb, mode, dark_background, turn_off)
            .await;
        #[cfg(feature = "bench-selftest")]
        if let Some(psram_ready) = self.sleep_bench_due.take() {
            // A plate can have refreshed the panel before this.
            if let Some(first) = self.panel().first_flush() {
                super::sleep_bench::report(first, psram_ready).await;
            }
        }
        let ran = ran?;
        #[cfg(feature = "bench-selftest")]
        if let Some(frames) = self.bench_frames.take() {
            if super::gray_bench::selected() {
                super::gray_bench::run(self.panel(), fb, frames).await?;
                return Ok(ran);
            }
            let timed = super::panel_bench::time_refreshes(self.panel(), fb, frames).await;
            fw_common::bench_selftest::note_panel_timing(matches!(timed, Ok(true)));
            timed?;
        }
        #[cfg(feature = "bench-selftest")]
        if core::mem::take(&mut self.card_bench_due) {
            let waker = fw_common::own_waker().await;
            if !super::card_bench::time_card(&mut self.bus, fb, &waker) {
                fw_common::bench_selftest::report_card_timing_failed();
            }
        }
        Ok(ran)
    }

    pub async fn prestage_frame(&mut self, fb: &Framebuffer) -> Result<(), PanelError> {
        // A whole frame goes out here, as in `flush`.
        self.bus.identify_new_card();
        self.panel().prestage_frame(fb).await
    }

    pub async fn sleep_panel(&mut self) -> Result<(), PanelError> {
        self.panel().sleep().await
    }

    /// Nothing happens here, because a sleep can still be canceled after this.
    /// `prepare_deep_sleep` cuts the rails and sets the holds once it cannot.
    pub fn arm_sleep_holds(&mut self) {}

    /// See [`Self::arm_sleep_holds`].
    pub fn release_sleep_holds(&mut self) {}

    pub fn card(&mut self) -> StickyCard<'_, NoProgress> {
        StickyCard::new(&mut self.bus)
    }

    pub fn with_root<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, CountingDevice<StickyCardDevice<'a>>>) -> R,
    ) -> Result<R, SessionError> {
        self.card().with_root(f)
    }

    pub fn with_reporting_card<R>(
        &mut self,
        painter: &mut dyn crate::sd_session::DisplayPainter<BoardPanel>,
        f: impl FnOnce(&mut StickyCard<'_, RescanProgress<'_>>) -> R,
    ) -> R {
        let mut progress = RescanProgress { painter };
        f(&mut StickyCard::reporting(&mut self.bus, &mut progress))
    }

    pub async fn upload_session(
        &mut self,
        frontlight: &mut BoardFrontlight,
        frontlight_tracker: &mut fw_common::FrontlightHardwareTracker,
    ) -> Option<DisplayCommand> {
        crate::sd_session::upload_session(&mut self.bus, frontlight, frontlight_tracker).await
    }
}
