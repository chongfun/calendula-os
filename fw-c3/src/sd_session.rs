use crate::display_flush::Epd;
use crate::upload::{
    FileChange, Listing, Outcome, ShelfPiece, UploadBegin, UploadChunk, UploadCommand, FAILED,
};
use crate::{
    DISPLAY_COMMANDS, POWER_EVENTS, SHELF_PIECES, UPLOAD_BEGINS, UPLOAD_CHUNKS, UPLOAD_RESULTS,
    UPLOAD_RETURNS, UPLOAD_STOPPED, UPLOAD_STOP_REQUESTS,
};
use app_core::{DisplayCommand, PowerEvent, SleepTrigger};
use core::sync::atomic::{AtomicU8, Ordering};
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{Operation, SpiBus as BlockingSpiBus, SpiDevice};
use embedded_sdmmc::embedded_sdmmc_types::sdcard::CardType;
use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx};
use embedded_sdmmc::{Directory, SdCard, TimeSource, VolumeIdx, VolumeManager};
use esp_hal::gpio::Output;
use esp_hal::spi::master::{Config as SpiConfig, SpiDmaBus};
use esp_hal::time::Rate;
use esp_hal::Async;
use storage::progress::{ProgressSink, Silent};

/// SD SPI-mode identification must run at 100-400 kHz; data transfer is
/// specced to 25 MHz. The shared bus otherwise runs at the active panel's
/// clock (historically the X4's 40 MHz — out of SD spec entirely, and what
/// the read-retry machinery in the EPUB path was quietly absorbing; both
/// panels now run their rated 20 MHz).
const SD_IDENT_FREQ_KHZ: u32 = 400;
const SD_DATA_FREQ_MHZ: u32 = 25;
/// Restore frequency after SD access: the active panel's SPI clock. This
/// MUST stay per-panel even though both currently rate 20 MHz — the
/// UC8253 (X3) can't decode above ~20 MHz, so restoring an out-of-spec
/// X4-style clock leaves the panel deaf to every subsequent command
/// (init included, since the boot catalog read precedes it).
const DISPLAY_FREQ_HZ: u32 = display::epd::SPI_HZ;

/// Block-level SD transaction counters for `bench:` telemetry. Single-writer
/// (all SD traffic runs on the storage/display task), so plain load+store is
/// enough on this RV32IMC core — no RMW atomics needed. Read via `snapshot`
/// deltas around a workload; never reset, so concurrent snapshots stay
/// comparable.
pub(crate) use storage::sd_stats;

/// Counts physical block transactions on their way to the SD card, so bench
/// telemetry can report exact CMD17/CMD24-level traffic per workload.
pub(crate) struct CountingDevice<B>(B);

impl<B: BlockDevice> BlockDevice for CountingDevice<B> {
    type Error = B::Error;

    fn read(&self, blocks: &mut [Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        sd_stats::bump(&sd_stats::READ_CALLS, 1);
        sd_stats::bump(&sd_stats::READ_BLOCKS, blocks.len() as u32);
        self.0.read(blocks, start_block_idx)
    }

    fn write(&self, blocks: &[Block], start_block_idx: BlockIdx) -> Result<(), Self::Error> {
        sd_stats::bump(&sd_stats::WRITE_CALLS, 1);
        sd_stats::bump(&sd_stats::WRITE_BLOCKS, blocks.len() as u32);
        self.0.write(blocks, start_block_idx)
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.0.num_blocks()
    }
}

pub(crate) use storage::card::StaticTime;

#[derive(Clone, Copy)]
pub(crate) struct SdDelay;

impl DelayNs for SdDelay {
    fn delay_ns(&mut self, ns: u32) {
        sd_spi_pace(ns.saturating_div(100).max(1));
    }
}

/// The card's end of the shared bus. It holds the whole panel bus rather
/// than its SPI half, so a repaint between card operations can reach the
/// panel's pins through the card without ending the session.
pub(crate) struct SdSpiDevice<'a> {
    pub(crate) epd: &'a mut Epd,
    pub(crate) cs: &'a mut Output<'static>,
    pub(crate) delay: SdDelay,
}

type SdSpiBus = SpiDmaBus<'static, Async>;

/// Also sizes the shared bus's RX DMA buffer in main.rs: SD traffic is the
/// only read path on SPI2 (the EPD is write-only), and the bus moves every
/// SD transfer through its DMA buffers in pieces this size. Writes also
/// bounce through one of these chunks on the way. Sized to one SD block so a 512-B
/// data read/write is a single DMA transaction instead of eight; the
/// extra ~448 B of DRAM comes out of the stack headroom build.rs asserts.
pub(crate) const SD_SPI_CHUNK_BYTES: usize = 512;

#[repr(align(4))]
struct AlignedSdChunk([u8; SD_SPI_CHUNK_BYTES]);

/// The one bounce chunk SD SPI writes share. Static rather than a
/// local so the 512-B block never lands on the reader's deep-call stack
/// (the 27 KB link-time budget in build.rs is nearly spent); as .bss it is
/// instead counted against the stack-headroom ASSERT. Sound for the same
/// reason `sd_stats` uses plain load/store: every SD transaction runs on
/// the storage/display task, and the borrows below never overlap.
struct SdBounce {
    chunk: core::cell::UnsafeCell<AlignedSdChunk>,
    /// A shared static cannot rule out overlapping borrows at compile
    /// time, so this flag turns any overlap (including reentrancy from
    /// the callback) into a panic instead of aliased `&mut`s.
    busy: portable_atomic::AtomicBool,
}
// Safety: only the single SD-owning task touches the chunk (see above),
// and `with_sd_bounce` panics on overlapping access.
#[allow(unsafe_code)]
unsafe impl Sync for SdBounce {}
static SD_BOUNCE: SdBounce = SdBounce {
    chunk: core::cell::UnsafeCell::new(AlignedSdChunk([0xFF; SD_SPI_CHUNK_BYTES])),
    busy: portable_atomic::AtomicBool::new(false),
};

/// Runs `f` with exclusive access to the shared bounce chunk. The
/// closure signature keeps the borrow from escaping.
#[allow(unsafe_code)]
fn with_sd_bounce<R>(f: impl FnOnce(&mut AlignedSdChunk) -> R) -> R {
    use portable_atomic::Ordering;
    if SD_BOUNCE.busy.swap(true, Ordering::Acquire) {
        panic!("sd bounce chunk borrowed twice");
    }
    // Safety: the busy flag above makes this the only live borrow, and
    // it cannot outlive `f`.
    let chunk = unsafe { &mut *SD_BOUNCE.chunk.get() };
    let result = f(chunk);
    SD_BOUNCE.busy.store(false, Ordering::Release);
    result
}

fn sd_spi_pace(iterations: u32) {
    for _ in 0..iterations {
        core::hint::spin_loop();
    }
}

impl embedded_hal::spi::ErrorType for SdSpiDevice<'_> {
    type Error = <SdSpiBus as embedded_hal::spi::ErrorType>::Error;
}

impl SpiDevice for SdSpiDevice<'_> {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        self.cs.set_low();
        let mut result = Ok(());

        for operation in operations {
            result = match operation {
                Operation::Read(buffer) => self.read_with_sd_clocks(buffer),
                Operation::Write(buffer) => self.write_chunked(buffer),
                Operation::Transfer(read, write) => self.transfer_chunked(read, write),
                Operation::TransferInPlace(buffer) => self.transfer_in_place_chunked(buffer),
                Operation::DelayNs(ns) => {
                    self.delay.delay_ns(*ns);
                    Ok(())
                }
            };

            if result.is_err() {
                break;
            }
        }

        let _ = BlockingSpiBus::flush(self.bus());
        self.cs.set_high();
        result
    }
}

type SdSpiError = <SdSpiBus as embedded_hal::spi::ErrorType>::Error;

impl SdSpiDevice<'_> {
    fn bus(&mut self) -> &mut SdSpiBus {
        self.epd.spi_mut()
    }

    fn read_with_sd_clocks(&mut self, buffer: &mut [u8]) -> Result<(), SdSpiError> {
        if buffer.is_empty() {
            return Ok(());
        }
        // Clock the card from the caller's slice directly: fill it with 0xFF
        // idle bytes so MOSI stays high while MISO overwrites it in place.
        // The DMA bus already copies every transfer through its own buffers
        // in SD_SPI_CHUNK_BYTES pieces, so a bounce here only added a
        // block-sized fill per poll and two copies per data block.
        buffer.fill(0xFF);
        BlockingSpiBus::transfer_in_place(self.bus(), buffer)
    }

    fn write_chunked(&mut self, buffer: &[u8]) -> Result<(), SdSpiError> {
        for chunk in buffer.chunks(SD_SPI_CHUNK_BYTES) {
            with_sd_bounce(|bounce| {
                let bounce = &mut bounce.0[..chunk.len()];
                bounce.copy_from_slice(chunk);
                BlockingSpiBus::transfer_in_place(self.bus(), bounce)
            })?;
        }
        Ok(())
    }

    fn transfer_chunked(&mut self, read: &mut [u8], write: &[u8]) -> Result<(), SdSpiError> {
        let common = read.len().min(write.len());
        let (read_common, read_tail) = read.split_at_mut(common);
        let (write_common, write_tail) = write.split_at(common);

        if !read_common.is_empty() {
            read_common.copy_from_slice(write_common);
            BlockingSpiBus::transfer_in_place(self.bus(), read_common)?;
        }
        if !read_tail.is_empty() {
            self.read_with_sd_clocks(read_tail)?;
        }
        if !write_tail.is_empty() {
            self.write_chunked(write_tail)?;
        }
        Ok(())
    }

    fn transfer_in_place_chunked(&mut self, buffer: &mut [u8]) -> Result<(), SdSpiError> {
        if buffer.is_empty() {
            return Ok(());
        }
        BlockingSpiBus::transfer_in_place(self.bus(), buffer)
    }
}

type SdCardDevice<'a> = CountingDevice<SdCard<SdSpiDevice<'a>, SdDelay>>;
pub(crate) type SdRoot<'a> = Directory<'a, SdCardDevice<'a>, StaticTime, 8, 8, 1>;

pub(crate) use storage::card::SessionError as SdSessionError;

/// Paints on the panel between card operations, while a session holds the
/// bus: a rescan's progress.
pub(crate) trait SessionPainter {
    /// Show that the work is `percent` done, through `epd`, which is clocked
    /// for the panel with the card deselected for the length of the call.
    fn paint(&mut self, epd: &mut Epd, percent: u8);
}

/// The firmware's card: one SPI session per closure, the bus taken from the
/// panel for its length and handed back after.
pub(crate) struct FwCard<'a> {
    epd: &'a mut Epd,
    sd_cs: &'a mut Output<'static>,
    /// Lent the bus when the storage code reports progress mid-session.
    painter: Option<&'a mut dyn SessionPainter>,
    _awake: crate::light_sleep::SleepInhibitGuard,
}

/// The card behind the panel's bus, for the storage code.
pub(crate) fn card<'a>(epd: &'a mut Epd, sd_cs: &'a mut Output<'static>) -> FwCard<'a> {
    FwCard {
        epd,
        sd_cs,
        painter: None,
        _awake: crate::light_sleep::inhibit_light_sleep(),
    }
}

/// [`card`], with `painter` lent the bus whenever a session reports progress.
pub(crate) fn card_reporting<'a>(
    epd: &'a mut Epd,
    sd_cs: &'a mut Output<'static>,
    painter: &'a mut dyn SessionPainter,
) -> FwCard<'a> {
    FwCard {
        epd,
        sd_cs,
        painter: Some(painter),
        _awake: crate::light_sleep::inhibit_light_sleep(),
    }
}

impl storage::card::Card for FwCard<'_> {
    type Device<'a>
        = SdCardDevice<'a>
    where
        Self: 'a;

    fn with_root<R>(
        &mut self,
        f: impl for<'a> FnOnce(&SdRoot<'a>) -> R,
    ) -> Result<R, SdSessionError> {
        with_root(self.epd, self.sd_cs, f)
    }

    fn with_root_reporting<R>(
        &mut self,
        f: impl for<'a> FnOnce(&SdRoot<'a>, &mut dyn ProgressSink) -> R,
    ) -> Result<R, SdSessionError> {
        with_session(
            self.epd,
            self.sd_cs,
            reborrow(&mut self.painter),
            &|| true,
            f,
        )
    }
}

/// A shorter loan of a painter, for one session attempt of several.
fn reborrow<'s>(
    painter: &'s mut Option<&mut dyn SessionPainter>,
) -> Option<&'s mut dyn SessionPainter> {
    match painter {
        Some(painter) => Some(&mut **painter),
        None => None,
    }
}

/// The sink a painting session hands the storage code. A report borrows the
/// card's device from the volume manager to reach the bus, which leaves the
/// manager's block cache and open handles as they were.
struct LentBus<'v, 'd, 'p> {
    volume_mgr: &'v VolumeManager<SdCardDevice<'d>, StaticTime, 8, 8, 1>,
    painter: &'p mut dyn SessionPainter,
}

impl ProgressSink for LentBus<'_, '_, '_> {
    fn now_ms(&mut self) -> u64 {
        embassy_time::Instant::now().as_millis()
    }

    fn report(&mut self, percent: u8) {
        let painter = &mut *self.painter;
        // Reports come only between card operations, so the manager's
        // device is free to borrow and the card is idle. SD CS stays high
        // while the panel has the bus.
        self.volume_mgr.device(|counting| {
            counting.0.spi(|sd| {
                sd.cs.set_high();
                let _ = sd.bus().apply_config(
                    &SpiConfig::default().with_frequency(Rate::from_hz(DISPLAY_FREQ_HZ)),
                );
                painter.paint(&mut *sd.epd, percent);
                sd.epd.deselect_display();
                let _ = sd.bus().apply_config(
                    &SpiConfig::default().with_frequency(Rate::from_mhz(SD_DATA_FREQ_MHZ)),
                );
            })
        });
    }
}

/// Each per-page-turn SD access shares the SPI bus with the panel, so the
/// card is re-acquired every call. A *cold* acquire runs the SD SPI init
/// handshake (CMD0/ACMD41), specced to take up to hundreds of milliseconds
/// — far more than the section read itself. While the device stays awake
/// the card never loses power or its SPI-mode init, so after the first
/// successful acquire we remember its `CardType` and skip the handshake on
/// later sessions via `mark_card_as_init`. Deep sleep resets the chip and
/// clears this static, forcing one honest cold acquire on wake. A warm
/// acquire that can't open the volume falls back to a cold one, so a wrong
/// guess is at worst as slow as before — never a failed read.
const WARM_CARD_NONE: u8 = 0;
static WARM_CARD_CODE: AtomicU8 = AtomicU8::new(WARM_CARD_NONE);

fn remembered_card_type() -> Option<CardType> {
    match WARM_CARD_CODE.load(Ordering::Relaxed) {
        1 => Some(CardType::SD1),
        2 => Some(CardType::SD2),
        3 => Some(CardType::SdhcSdxc),
        _ => None,
    }
}

fn remember_card_type(card_type: CardType) {
    let code = match card_type {
        CardType::SD1 => 1,
        CardType::SD2 => 2,
        CardType::SdhcSdxc => 3,
    };
    WARM_CARD_CODE.store(code, Ordering::Relaxed);
}

fn forget_card_warmth() {
    WARM_CARD_CODE.store(WARM_CARD_NONE, Ordering::Relaxed);
}

enum SessionAttempt<R> {
    Done(R),
    Cancelled,
    Err(SdSessionError),
}

pub(crate) fn with_root<R>(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    f: impl for<'a> FnOnce(&SdRoot<'a>) -> R,
) -> Result<R, SdSessionError> {
    with_session(epd, sd_cs, None, &|| true, |root, _| f(root))
}

/// [`with_root`] for speculative card work: checks `go_on` before taking the
/// bus, across warm-to-cold retry, and before opening the volume, root, and
/// callback. Cancellation preserves remembered card warmth and skips cold
/// retry while still restoring the panel's SPI clock.
pub(crate) fn with_root_while<R>(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    go_on: &dyn Fn() -> bool,
    f: impl for<'a> FnOnce(&SdRoot<'a>) -> R,
) -> Result<R, SdSessionError> {
    with_session(epd, sd_cs, None, go_on, |root, _| f(root))
}

/// Kept out of line: the VolumeManager/SdCard session state is multi-KB
/// and must not be pooled into every caller's frame.
#[inline(never)]
fn with_session<R>(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    mut painter: Option<&mut dyn SessionPainter>,
    go_on: &dyn Fn() -> bool,
    f: impl for<'a> FnOnce(&SdRoot<'a>, &mut dyn ProgressSink) -> R,
) -> Result<R, SdSessionError> {
    if !go_on() {
        return Err(SdSessionError::CardInit);
    }
    epd.deselect_display();
    sd_cs.set_high();
    esp_println::println!(
        "sd: session enter t_ms={}",
        embassy_time::Instant::now().as_millis()
    );

    // The callback is consumed only once the root dir is open, so a warm
    // acquire that bails before then leaves it intact for the cold retry.
    let mut pending = Some(f);
    let mut cancelled = false;
    let mut result = Err(SdSessionError::CardInit);
    if let Some(card_type) = remembered_card_type() {
        match run_sd_session(
            epd,
            sd_cs,
            Some(card_type),
            reborrow(&mut painter),
            go_on,
            &mut pending,
        ) {
            SessionAttempt::Done(value) => result = Ok(value),
            SessionAttempt::Cancelled => cancelled = true,
            SessionAttempt::Err(err) => {
                result = Err(err);
                esp_println::println!("sd: warm reuse failed, cold retry");
                forget_card_warmth();
            }
        }
    }
    if !cancelled && pending.is_some() && go_on() {
        match run_sd_session(epd, sd_cs, None, painter, go_on, &mut pending) {
            SessionAttempt::Done(value) => result = Ok(value),
            SessionAttempt::Cancelled | SessionAttempt::Err(SdSessionError::CardInit) => {
                result = Err(SdSessionError::CardInit);
            }
            SessionAttempt::Err(err) => result = Err(err),
        }
    }

    esp_println::println!("sd: session exit");
    sd_cs.set_high();
    clock_sd_idle(epd);
    let _ = epd
        .spi_mut()
        .apply_config(&SpiConfig::default().with_frequency(Rate::from_hz(DISPLAY_FREQ_HZ)));
    result
}

/// Clocks two `0xFF` bytes so the card can release its data line and go
/// idle. The SD SPI spec asks for at least 8 clocks after chip select rises.
/// Call it with both chip selects high and the bus still at a card rate,
/// before the bus returns to the panel's rate.
fn clock_sd_idle(epd: &mut Epd) {
    let spi = epd.spi_mut();
    let mut idle = [0xFFu8; 2];
    let _ = BlockingSpiBus::transfer_in_place(spi, &mut idle);
    let _ = BlockingSpiBus::flush(spi);
}

/// One SD acquire + open-root + callback. `assume_init` skips the init
/// handshake for a card known to still be warm. The callback is taken from
/// `f` only after the root dir opens, so any earlier failure returns with
/// `f` untouched for the caller to retry cold.
#[allow(unsafe_code)]
#[inline(never)]
fn run_sd_session<R, F>(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    assume_init: Option<CardType>,
    painter: Option<&mut dyn SessionPainter>,
    go_on: &dyn Fn() -> bool,
    f: &mut Option<F>,
) -> SessionAttempt<R>
where
    F: for<'a> FnOnce(&SdRoot<'a>, &mut dyn ProgressSink) -> R,
{
    if !go_on() {
        return SessionAttempt::Cancelled;
    }
    // Identification phase: 400 kHz with at least 74 wake clocks while no
    // chip select is asserted, per the SD spec and embedded-sdmmc's docs.
    // Harmless for an already-initialised card (it ignores the bus while
    // deselected), so the warm path runs it too rather than special-casing.
    {
        let spi = epd.spi_mut();
        let _ = spi
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_khz(SD_IDENT_FREQ_KHZ)));
        let mut wake = [0xFFu8; 10];
        let _ = BlockingSpiBus::transfer_in_place(spi, &mut wake);
        let _ = BlockingSpiBus::flush(spi);
    }

    let spi = SdSpiDevice {
        epd: &mut *epd,
        cs: sd_cs,
        delay: SdDelay,
    };
    let card = SdCard::new(spi, SdDelay);
    match assume_init {
        Some(card_type) => {
            // SAFETY: the card has stayed powered and in SPI mode since the
            // cold acquire that recorded this type; reads below skip
            // re-init because the type is already set. A stale guess
            // surfaces as an open_volume failure and a cold retry, so this
            // never reads with the wrong addressing mode silently.
            unsafe { card.mark_card_as_init(card_type) };
        }
        None => {
            if !go_on() {
                return SessionAttempt::Cancelled;
            }
            esp_println::println!("sd: card probe");
            if card.num_bytes().is_err() {
                return SessionAttempt::Err(SdSessionError::CardInit);
            }
            esp_println::println!("sd: card ready");
            if let Some(card_type) = card.get_card_type() {
                remember_card_type(card_type);
            }
        }
    }

    if !go_on() {
        return SessionAttempt::Cancelled;
    }
    // Card acquired: switch to the in-spec data rate for the rest of the
    // session.
    card.spi(|device| {
        let _ = device
            .bus()
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_mhz(SD_DATA_FREQ_MHZ)));
    });
    let volume_mgr: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(CountingDevice(card), StaticTime, 5000);
    // Bind the outcome so the open_volume scrutinee temporary (which borrows
    // volume_mgr) is dropped at the `;` while volume_mgr is still alive,
    // rather than racing volume_mgr's own drop at the function tail.
    let result = match volume_mgr.open_volume(VolumeIdx(0)) {
        Ok(volume) => {
            esp_println::println!("sd: volume open");
            let raw_volume = volume.to_raw_volume();
            if !go_on() {
                let _ = volume_mgr.close_volume(raw_volume);
                return SessionAttempt::Cancelled;
            }
            if let Ok(raw_root) = volume_mgr.open_root_dir(raw_volume) {
                esp_println::println!("sd: root open");
                let root = Directory::new(raw_root, &volume_mgr);
                if !go_on() {
                    drop(root);
                    let _ = volume_mgr.close_volume(raw_volume);
                    return SessionAttempt::Cancelled;
                }
                let callback = f.take().expect("sd session callback present");
                let value = match painter {
                    Some(painter) => callback(
                        &root,
                        &mut LentBus {
                            volume_mgr: &volume_mgr,
                            painter,
                        },
                    ),
                    None => callback(&root, &mut Silent),
                };
                esp_println::println!("sd: root callback done");
                drop(root);
                let _ = volume_mgr.close_volume(raw_volume);
                SessionAttempt::Done(value)
            } else {
                let _ = volume_mgr.close_volume(raw_volume);
                SessionAttempt::Err(SdSessionError::Root)
            }
        }
        Err(_) => SessionAttempt::Err(SdSessionError::Volume),
    };
    result
}

/// The upload phase: one SD session held open for the rest of the sync
/// session, writing browser-sent books to /BOOKS as they stream in.
/// Returns only after every open FAT handle has been dropped and the
/// display SPI clock has been restored. Sleep is re-queued for the normal
/// display shutdown path; wireless Exit receives an explicit stopped
/// acknowledgement.
pub(crate) async fn upload_session(epd: &mut Epd, sd_cs: &mut Output<'static>) {
    let _awake = crate::light_sleep::inhibit_light_sleep();
    crate::upload::set_session_state(crate::upload::SessionState::Active);
    crate::UPLOAD_SESSION_READY.signal(());
    crate::UPLOAD_INTERRUPTS.try_take();
    epd.deselect_display();
    sd_cs.set_high();
    esp_println::println!("upload: session enter");

    {
        let spi = epd.spi_mut();
        let _ = spi
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_khz(SD_IDENT_FREQ_KHZ)));
        let mut wake = [0xFFu8; 10];
        let _ = BlockingSpiBus::transfer_in_place(spi, &mut wake);
        let _ = BlockingSpiBus::flush(spi);
    }

    let spi = SdSpiDevice {
        epd: &mut *epd,
        cs: sd_cs,
        delay: SdDelay,
    };
    let card = SdCard::new(spi, SdDelay);
    if card.num_bytes().is_err() {
        esp_println::println!("upload: card init failed");
        let exit = refuse_uploads_until_exit(None).await;
        // `card` has no Drop; its borrow of the EPD bus ends at its last
        // use above, so the SPI clock restore below is free to re-borrow.
        finish_upload_session(epd, sd_cs, exit).await;
        return;
    }
    card.spi(|device| {
        let _ = device
            .bus()
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_mhz(SD_DATA_FREQ_MHZ)));
    });
    let volume_mgr: VolumeManager<_, _, 8, 8, 1> =
        VolumeManager::new_with_limits(CountingDevice(card), StaticTime, 5000);
    let Ok(volume) = volume_mgr.open_volume(VolumeIdx(0)) else {
        esp_println::println!("upload: volume open failed");
        let exit = refuse_uploads_until_exit(None).await;
        drop(volume_mgr);
        finish_upload_session(epd, sd_cs, exit).await;
        return;
    };
    let raw_volume = volume.to_raw_volume();
    let Ok(raw_root) = volume_mgr.open_root_dir(raw_volume) else {
        esp_println::println!("upload: root open failed");
        let exit = refuse_uploads_until_exit(None).await;
        let _ = volume_mgr.close_volume(raw_volume);
        drop(volume_mgr);
        finish_upload_session(epd, sd_cs, exit).await;
        return;
    };
    let root = Directory::new(raw_root, &volume_mgr);
    // Everything from here on changes the card, so it waits for something to
    // change. A session that is only looked at leaves the catalog in place,
    // and the next boot has no scan to run.
    let first = match next_change(&root).await {
        Ok(first) => first,
        Err(exit) => {
            drop(root);
            let _ = volume_mgr.close_volume(raw_volume);
            drop(volume_mgr);
            finish_upload_session(epd, sd_cs, exit).await;
            return;
        }
    };
    // New books invalidate the catalog snapshot: the next boot's cache load
    // misses and runs a full scan, which is how uploads surface.
    //
    // Proving it gone is a precondition for changing anything, not a
    // courtesy. A clean install clears its journal and a delete never writes
    // one, so afterwards nothing on the card would say the snapshot is stale:
    // it would simply be believed, listing a deleted book or missing a new
    // one.
    let catalog_cleared = upload_store::clear_cache_file(&root, proto::cache::CATALOG_FILE);
    if catalog_cleared {
        esp_println::println!("upload: catalog snapshot invalidated");
    } else {
        esp_println::println!(
            "upload: catalog snapshot could not be invalidated; refusing changes"
        );
    }
    // The books handle lives inside this block so every FAT handle is dead
    // by scope before the close-and-acknowledge tail below: UPLOAD_STOPPED
    // must not be sent (nor Sleep re-queued) while the volume is mounted,
    // which is also why a missing/uncreatable BOOKS directory refuses
    // uploads until an exit arrives instead of parking in a forever loop
    // that would acknowledge over live handles.
    let exit = {
        // Opened, not created, and the reclaim journal settled before the
        // shelf can be made. Creating a directory allocates, and a live
        // reclaim holds recorded cluster numbers that carry no ownership --
        // so an allocation before it settles can be handed one, and the
        // replay that follows frees it back out of whatever took it.
        //
        // Reachable since the OTA trigger began using the journal: a root
        // reclaim can be outstanding on a card that has never held a book,
        // and this is the one path that would create the shelf while it
        // stood. The mount scanner and the command gate already obey this
        // rule; setup did not.
        // Resolved rather than opened by name. A shelf carrying a long name
        // sits under an alias that is not its name, and missing it here would
        // make a second shelf beside the real one a moment later.
        // A card that will not answer an open is not one to respond to with a
        // metadata write, so the fault and the absence stay apart here.
        let opened = match upload_store::library::open_library_root(&root) {
            Ok(shelf) => Some(shelf),
            Err(error) => {
                // Both refuse an upload, and they refuse it for different
                // reasons: a card that would not answer, against a card
                // holding more than one plausible shelf.
                esp_println::println!("upload: the shelf would not open: {error:?}");
                None
            }
        };
        match opened {
            None => refuse_uploads_until_exit(Some(first)).await,
            Some(existing) => match upload_store::reclaim::recover(&root, existing.as_ref()) {
                Err(error) => {
                    esp_println::println!(
                        "upload: a reclaim is unfinished; refusing the session ({:?})",
                        error
                    );
                    refuse_uploads_until_exit(Some(first)).await
                }
                Ok(_) => {
                    // Settled, so the shelf may now be created if it is not
                    // there.
                    let books = match existing {
                        Some(books) => Some(books),
                        // Resolution said there is none, so this creates the
                        // only one, and is read back through the resolver so
                        // the handle is the same one every other path finds.
                        None => match root.make_dir_in_dir(upload_store::SHELF_DIR) {
                            Ok(()) => upload_store::library::open_library_root(&root)
                                .ok()
                                .flatten(),
                            Err(_) => None,
                        },
                    };
                    match books {
                        Some(books) => serve_uploads(&root, &books, catalog_cleared, first).await,
                        None => {
                            esp_println::println!("upload: BOOKS setup failed");
                            refuse_uploads_until_exit(Some(first)).await
                        }
                    }
                }
            },
        }
    };
    drop(root);
    let _ = volume_mgr.close_volume(raw_volume);
    drop(volume_mgr);
    finish_upload_session(epd, sd_cs, exit).await;
}

/// What a session has to act on.
enum SessionInput {
    Change(UploadBegin),
    #[cfg(feature = "powercut-selftest")]
    Digest(crate::powercut::DigestRequest),
}

/// Wait for something to change on the card, answering reads of the book list
/// on the way. `Err` is Sleep or wireless Exit ending the session.
async fn next_change<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> Result<SessionInput, UploadSessionExit>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    /// What woke the wait.
    enum Woken {
        Command(UploadCommand),
        Stop,
        Display(DisplayCommand),
        #[cfg(feature = "powercut-selftest")]
        Digest(crate::powercut::DigestRequest),
    }

    /// The session's wait. A `powercut-selftest` build listens for a
    /// readback alongside the ordinary commands; a shipping build compiles
    /// to exactly the two-way wait it always had.
    async fn wake() -> Woken {
        let ordinary = async {
            match select(
                UPLOAD_BEGINS.receive(),
                select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
            )
            .await
            {
                Either::First(command) => Woken::Command(command),
                Either::Second(Either::First(())) => Woken::Stop,
                Either::Second(Either::Second(command)) => Woken::Display(command),
            }
        };
        #[cfg(feature = "powercut-selftest")]
        {
            match select(ordinary, crate::powercut::DIGEST_REQUESTS.receive()).await {
                Either::First(input) => input,
                Either::Second(request) => Woken::Digest(request),
            }
        }
        #[cfg(not(feature = "powercut-selftest"))]
        {
            ordinary.await
        }
    }

    loop {
        if render_is_due() {
            return Err(close_for_render());
        }
        match wake().await {
            Woken::Command(UploadCommand::Change(begin)) => return Ok(SessionInput::Change(begin)),
            Woken::Command(UploadCommand::File(change)) => {
                let outcome = change_file(root, change).await?;
                esp_println::println!("upload: {:?} {:?}", change, outcome);
                UPLOAD_RESULTS.send(outcome).await;
            }
            Woken::Command(UploadCommand::List {
                what,
                offset,
                buffer,
            }) => {
                let piece = match what {
                    Listing::Books => fw_common::upload::shelf_list_usable()
                        .then(|| upload_store::shelf_list::read_piece(root, offset, buffer))
                        .flatten(),
                    Listing::Font => upload_store::font_slot::read_listing(root, buffer),
                };
                SHELF_PIECES.send(ShelfPiece { buffer, piece }).await;
            }
            #[cfg(feature = "powercut-selftest")]
            Woken::Digest(request) => return Ok(SessionInput::Digest(request)),
            Woken::Stop => return Err(UploadSessionExit::Wireless),
            Woken::Display(DisplayCommand::Sleep {
                generation,
                trigger,
            }) => {
                if trigger == SleepTrigger::Idle {
                    if let Some(reason) = crate::sleep_is_cancelled(generation) {
                        esp_println::println!(
                            "upload: idle sleep generation={} cancelled ({:?}) at session input",
                            generation,
                            reason
                        );
                        continue;
                    }
                    if crate::upload::UPLOAD_IN_FLIGHT.load(portable_atomic::Ordering::SeqCst) {
                        let seq = fw_common::note_browser_power_activity();
                        let _ = POWER_EVENTS.try_send(PowerEvent::BrowserActivity(seq));
                        if wait_for_sleep_cancellation(generation).await {
                            esp_println::println!(
                                "upload: idle sleep generation={} cancelled at session input",
                                generation
                            );
                            continue;
                        }
                    }
                }
                crate::upload::set_session_state(crate::upload::SessionState::Closing);
                crate::UPLOAD_SESSION_READY.signal(());
                return Err(UploadSessionExit::Sleep {
                    generation,
                    trigger,
                });
            }
            Woken::Display(DisplayCommand::Render(request)) => {
                if crate::upload::end_for_render(request) {
                    return Err(close_for_render());
                }
                settle_undrawn_render();
            }
            Woken::Display(
                DisplayCommand::StageNext { .. } | DisplayCommand::SetFrontlight { .. },
            ) => {}
        }
    }
}

/// The serving loop of a fully set-up session: writes and deletes books as
/// begins arrive, until Sleep or wireless Exit ends the session.
async fn serve_uploads<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    books: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    catalog_cleared: bool,
    first: SessionInput,
) -> UploadSessionExit
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // Finish anything an earlier session left in flight before touching the
    // shelf. A record still on the card owns the names it describes and is
    // the only thing that knows where its files went, so this session must
    // not write over them or over it.
    //
    // Recovery changes the shelf like anything else, so it waits on the same
    // proof: it ends by clearing the record, and the record is the only thing
    // that would tell the next mount a surviving snapshot is stale.
    if !catalog_cleared {
        esp_println::println!("upload: no install is replayed while the old snapshot stands");
    } else if let Err(error) =
        upload_store::reclaim::recover(root, Some(books)).inspect(|_replayed| {
            #[cfg(feature = "powercut-selftest")]
            if *_replayed {
                esp_println::println!("powercut: recovery replayed a reclaim");
            }
        })
    {
        // Same order as at mount, and the same reason: a reclaim part way
        // through freeing a chain is the one transaction whose record
        // cannot be reconstructed, so it settles before anything else
        // allocates. A journal this build cannot read stops the session
        // rather than being written over.
        esp_println::println!(
            "upload: a reclaim is unfinished; refusing changes until it clears ({:?})",
            error
        );
    } else {
        let outcome = upload_store::install::recover_installs(root, books);
        #[cfg(feature = "powercut-selftest")]
        crate::powercut::report_recovery(&outcome);
        if !outcome.complete {
            esp_println::println!(
                "upload: an install is unfinished; refusing changes until it clears"
            );
        } else {
            // The library's intent last, once the filesystem has decided
            // what the destination holds.
            match crate::hw_sha::with_sha256(|engine| upload_store::replace::recover(root, engine))
            {
                Ok(upload_store::replace::Recovery::Nothing) => {}
                Ok(upload_store::replace::Recovery::Settled(landed)) => {
                    esp_println::println!("upload: settled a replacement in flight ({:?})", landed);
                }
                Ok(upload_store::replace::Recovery::Refused) => {
                    esp_println::println!(
                        "upload: a replacement is unresolved; refusing changes until it clears"
                    );
                }
                Err(fault) => {
                    esp_println::println!(
                        "upload: library ledger {:?}; refusing changes until it clears",
                        fault
                    );
                }
            }
        }
    }

    let mut first = Some(first);
    loop {
        let input = match first.take() {
            Some(input) => input,
            None => match next_change(root).await {
                Ok(input) => input,
                Err(exit) => return exit,
            },
        };
        #[cfg(not(feature = "powercut-selftest"))]
        let SessionInput::Change(begin) = input;
        #[cfg(feature = "powercut-selftest")]
        let begin = match input {
            // Test-only readback, served from here because this is where the
            // card's owner already holds `root` and `books` open — a digest
            // taken anywhere else would be a second task on the bus. It sits
            // in the wait rather than being polled around it, so a request
            // arriving at an idle session is answered instead of waiting for
            // some other command to wake the loop.
            SessionInput::Digest(request) => {
                let result = if request.in_books {
                    digest_book(books, &request)
                } else {
                    digest_book(root, &request)
                };
                crate::powercut::DIGEST_RESULTS
                    .send(crate::powercut::DigestReply {
                        id: request.id,
                        result,
                    })
                    .await;
                continue;
            }
            SessionInput::Change(begin) => begin,
        };
        // Asked once per command rather than once per session, because an
        // install that fails part way through leaves a record behind and
        // everything after it is in the same position as a session that
        // started with one.
        // Nothing may change while a snapshot of the old shelf might survive.
        let settled = catalog_cleared && storage_settled(root, books);
        let ok = if !settled {
            // Writes and deletes alike: a delete could remove the very book
            // an unfinished install parked, or the one it is about to
            // install over.
            // "storage recovery", not "an install": this gate now covers the
            // reclaim journal too, and a delete refused because a reclaim
            // has not settled is not an install being in flight.
            esp_println::println!("upload: refused, storage recovery is still in flight");
            // An upload's body is on its way, as it is for the refused stage
            // in `write_one_book`. Left in the buffers, the writer waits for
            // one to come back, or the next upload reads this one's bytes.
            if !begin.delete {
                if let Err(exit) = drain_until_end().await {
                    return exit;
                }
            }
            false
        } else if begin.delete {
            // Journalled: the name goes before the space, and a reset in
            // between leaves the book wholly there or wholly gone rather
            // than listed over clusters that have already been handed back.
            let place = if begin.in_books {
                upload_store::reclaim::Place::Books
            } else {
                upload_store::reclaim::Place::Root
            };
            // Test-only: the one place a cut can be timed into the reclaim
            // rather than aimed at it from outside. Last thing before the
            // call, since anything awaited after it spends the deadline.
            #[cfg(feature = "powercut-selftest")]
            crate::powercut::arm_for_reclaim().await;
            let removed = match upload_store::reclaim::reclaim_entry(
                root,
                Some(books),
                place,
                begin.name.as_str(),
            ) {
                Ok(()) => true,
                Err(error) => {
                    esp_println::println!("upload: delete refused: {:?}", error);
                    fw_common::upload::shelf_list_noted(
                        upload_store::shelf_list::note_delete_failed(root, error),
                    );
                    false
                }
            };
            if removed {
                if begin.in_books {
                    upload_store::delete_upload_sidecars(root, begin.name.as_str());
                }
                fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_removed(
                    root,
                    begin.in_books,
                    begin.name.as_str(),
                ));
            }
            removed
        } else {
            match write_one_book(root, books, &begin).await {
                UploadWrite::Finished(landed) => {
                    if let Some(landed) = &landed {
                        fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_landed(
                            root,
                            landed,
                            begin.long_name.as_str(),
                        ));
                    }
                    landed.is_some()
                }
                UploadWrite::Interrupted(exit) => return exit,
            }
        };
        esp_println::println!(
            "upload: '{}' {} ok={}",
            if begin.delete {
                begin.name.as_str()
            } else {
                begin.long_name.as_str()
            },
            if begin.delete { "delete" } else { "write" },
            ok
        );
        UPLOAD_RESULTS
            .send(if ok { Outcome::Done } else { FAILED })
            .await;
    }
}

/// Read a book back off the card and digest the bytes that are actually
/// there (`powercut-selftest` only).
///
/// The durability campaign's oracle was the directory entry's recorded
/// length, which is metadata: an entry of the right size whose chain is
/// wrong, unreadable, or holding somebody else's clusters satisfies it. This
/// is the independent evidence — the file is opened, streamed, and hashed,
/// so what comes back describes the chain rather than the entry over it.
///
/// `None` means the book could not be opened or a read failed part way, both
/// of which the campaign treats as a book that is not there in any useful
/// sense.
#[cfg(feature = "powercut-selftest")]
fn digest_book<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    dir: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    request: &crate::powercut::DigestRequest,
) -> crate::powercut::DigestResult
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = dir
        .open_file_in_dir(request.name.as_str(), embedded_sdmmc::Mode::ReadOnly)
        .ok()?;
    let length = file.length();
    if request.from > 0 {
        file.seek_from_start(request.from).ok()?;
    }
    let mut hash = request.seed;
    let mut read_total = 0u32;
    // One sector at a time, on the session's stack. The campaign is the only
    // caller and it is waiting on the answer, so this is allowed to be slow;
    // it is not allowed to be large.
    let mut buffer = [0u8; 512];
    // No await in this loop, deliberately, and the signature is plain `fn` so
    // it cannot grow one. This once yielded every 32 sectors, on the reading
    // that a multi-second read would starve the socket carrying its answer.
    // That yield sits inside an open file read, and every session builds its
    // own volume manager over the one card, so whatever runs in the gap can
    // be holding its own handles on the same volume.
    //
    // The starvation it guarded against does not reproduce: a full span,
    // read straight through, answers correctly at every size up to the
    // `MAX_DIGEST_SPAN_BYTES` bound -- measured against the 29 MB book on a
    // real card, checked against a digest computed from an image of that
    // card rather than from the device's own reading of it. So the window
    // closes for nothing, which is the only reason to close it: no
    // corruption was ever traced to it.
    while read_total < request.len && !file.is_eof() {
        let want = (request.len - read_total).min(buffer.len() as u32) as usize;
        let read = file.read(&mut buffer[..want]).ok()?;
        if read == 0 {
            break;
        }
        hash = crate::powercut::digest_chunk(hash, &buffer[..read]);
        read_total += read as u32;
    }
    Some((length, read_total, hash))
}

/// Whether the journals leave the shelf free to change, replaying them once
/// more if they do not.
///
/// Both of them: an unsettled reclaim refuses a command as firmly as an
/// unfinished install, so the name says storage rather than installs.
///
/// A pass that could not finish may only have been the card refusing a read,
/// and a session that gave up at its first command would then refuse every
/// command after it. Cheap when there is nothing in flight: one read of the
/// journal, and no recovery pass at all.
fn storage_settled<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    books: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // The reclaim journal first, and it gates every command rather than only
    // the session's start. A reclaim this build cannot read may be part way
    // through freeing a chain, and an upload allocating over those clusters
    // is the one thing that must not happen while that is unresolved. Its
    // replay is cheap when there is nothing outstanding: one read of a
    // journal that says so.
    if upload_store::reclaim::recover(root, Some(books)).is_err() {
        return false;
    }
    if !journal_is_clear(root) {
        upload_store::install::recover_installs(root, books);
        if !journal_is_clear(root) {
            return false;
        }
    }
    // Then the library's own intent, which can outlive both journals. A
    // replacement that will not resolve owns its place, and nothing else
    // may change the shelf beside it.
    matches!(
        crate::hw_sha::with_sha256(|engine| upload_store::replace::recover(root, engine)),
        Ok(upload_store::replace::Recovery::Nothing | upload_store::replace::Recovery::Settled(_))
    )
}

/// A journal with nothing left to replay. A card that will not answer is not
/// one of those.
fn journal_is_clear<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    matches!(
        upload_store::install::read_intent(root),
        Ok(upload_store::install::IntentState::Absent
            | upload_store::install::IntentState::Truncated)
    )
}

/// Restore the display's SPI clock, clear the session-active flag, and hand
/// control to whichever consumer forced the exit: Sleep re-queues the
/// display command for the normal shutdown path (progress flush, sleep
/// frame, panel power-down); wireless Exit gets its stopped
/// acknowledgement so the reset proceeds over a closed filesystem.
async fn finish_upload_session(
    epd: &mut Epd,
    sd_cs: &mut Output<'static>,
    exit: UploadSessionExit,
) {
    sd_cs.set_high();
    clock_sd_idle(epd);
    let _ = epd
        .spi_mut()
        .apply_config(&SpiConfig::default().with_frequency(Rate::from_hz(DISPLAY_FREQ_HZ)));
    crate::upload::set_session_state(crate::upload::SessionState::Inactive);
    crate::UPLOAD_SESSION_READY.signal(());
    match exit {
        // The re-queued Sleep keeps its generation so the power task's
        // handshake still recognizes the eventual acknowledgement as its own.
        UploadSessionExit::Sleep {
            generation,
            trigger,
        } => {
            // A wireless Exit racing this Sleep may have sent its stop
            // request after the writer stopped listening (the active flag
            // clears only above, so exit_after_uploads still saw a live
            // session). Answer it here — the volume is already closed —
            // or that task waits forever on an ack no one would send. No
            // await separates the flag store from this drain, and none
            // separates the exit task's flag load from its send, so on
            // this single-threaded executor a request is either drained
            // here or never sent.
            if UPLOAD_STOP_REQUESTS.try_receive().is_ok() {
                UPLOAD_STOPPED.send(true).await;
            }
            // The book server may be stranded mid-request (blocked on a
            // returned buffer or a result that will never come). Every
            // loaned buffer is back in the channels by now — the writer
            // recycles each chunk before receiving the next — so the
            // server can fail the request and reclaim them.
            //
            // Always notify the pipeline that this writer has exited, even
            // if sleep was cancelled in the meantime: the SD session and
            // its staged file are already abandoned, and any stranded HTTP
            // request must abort and reclaim its pipeline so
            // ensure_upload_session() can establish a fresh session for
            // the next request.
            crate::UPLOAD_INTERRUPTS.signal(());
            if trigger == SleepTrigger::Idle && crate::sleep_is_cancelled(generation).is_some() {
                esp_println::println!(
                    "upload: idle sleep generation={} cancelled before re-queuing",
                    generation
                );
                return;
            }
            DISPLAY_COMMANDS
                .send(DisplayCommand::Sleep {
                    generation,
                    trigger,
                })
                .await
        }
        UploadSessionExit::Wireless => UPLOAD_STOPPED.send(true).await,
        UploadSessionExit::Render => {
            if UPLOAD_STOP_REQUESTS.try_receive().is_ok() {
                UPLOAD_STOPPED.send(true).await;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum UploadSessionExit {
    /// Carries the interrupting Sleep's generation and trigger for the re-queue.
    Sleep {
        generation: u32,
        trigger: SleepTrigger,
    },
    Wireless,
    /// The display loop has a screen to draw. The browser's next request
    /// opens a session again.
    Render,
}

enum UploadWrite {
    /// `Some` carries the landing: the alias the book answers to and the
    /// identity of its bytes. A rollback or a refused install has none.
    Finished(Option<upload_store::install::Landed>),
    Interrupted(UploadSessionExit),
}

async fn write_one_book<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    books: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    begin: &UploadBegin,
) -> UploadWrite
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // The book streams into scratch space outside /BOOKS, so nothing here
    // can leave a partial file on the shelf. Choosing the alias, retiring
    // whatever held the name, and surviving a reset mid-swap all belong to
    // the installer in upload-store, where the host tests exercise them.
    let mut staged = match upload_store::install::StagedUpload::begin(
        root,
        books,
        begin.long_name.as_str(),
        begin.legacy.clone(),
    ) {
        Ok(staged) => staged,
        Err(error) => {
            // Busy is the ordinary one: an earlier install is still owed
            // work, and until it clears nothing else may touch the shelf.
            esp_println::println!("upload: cannot stage '{}': {:?}", begin.long_name, error);
            return match drain_until_end().await {
                Ok(()) => UploadWrite::Finished(None),
                Err(exit) => UploadWrite::Interrupted(exit),
            };
        }
    };
    let mut failed = false;
    let mut aborted = false;
    loop {
        let chunk = match next_upload_chunk().await {
            Ok(chunk) => chunk,
            Err(exit) => {
                // Nothing has been published, so abandoning is just
                // reclaiming the scratch file. Whatever holds this name on
                // the shelf never knew about this upload.
                staged.abandon(root);
                return UploadWrite::Interrupted(exit);
            }
        };
        if !failed && !chunk.abort {
            if let Some(buffer) = &chunk.buffer {
                // One blocking whole-chunk write, on purpose. Pacing this
                // as 512-B slices with a yield between them (to keep
                // net_task fed under the theory that the 10-30 ms write
                // starves TCP) was tried and measured on hardware
                // 2026-07-11: it cost ~1 s per 3.2 MB upload and bought
                // nothing — TCP rides out the stall via buffering. Don't
                // reintroduce pacing without a timed upload A/B.
                if staged
                    .write(&buffer[..chunk.len.min(buffer.len())])
                    .is_err()
                {
                    failed = true;
                }
            }
        }
        let last = chunk.last;
        aborted |= chunk.abort;
        recycle(chunk).await;
        if last || aborted {
            break;
        }
    }
    if failed || aborted {
        staged.abandon(root);
        return UploadWrite::Finished(None);
    }
    // Test-only: the one place a cut can be timed into the install rather
    // than aimed at it from outside. Must be the last thing before the call
    // — anything awaited after it spends the deadline it just armed.
    #[cfg(feature = "powercut-selftest")]
    crate::powercut::arm_for_install().await;
    // install closes the file first: a book the card has not finished
    // writing is never published. From the moment the intent is durable the
    // swap completes here or at the next mount, never half way.
    let rng = esp_hal::rng::Rng::new();
    match staged.install(root, books, &mut || rng.random()) {
        Ok(Some(landed)) => UploadWrite::Finished(Some(landed)),
        Ok(None) => {
            fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_install_failed(
                root, None,
            ));
            UploadWrite::Finished(None)
        }
        Err(error) => {
            // Worth naming: from the outside every one of these is the same
            // silent `ok=false`, and they call for different things — Card is
            // the card, Busy is a record this session must wait out.
            esp_println::println!("upload: '{}' not installed: {:?}", begin.long_name, error);
            fw_common::upload::shelf_list_noted(upload_store::shelf_list::note_install_failed(
                root,
                Some(error),
            ));
            UploadWrite::Finished(None)
        }
    }
}

/// Make a change that is not to a book. `Err` is Sleep or wireless Exit ending
/// the session part way, which leaves what was installed in place.
async fn change_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    change: FileChange,
) -> Result<Outcome, UploadSessionExit>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use upload_store::firmware_slot::{self, FirmwareUpload};
    use upload_store::font_slot::{self, FontUpload};
    const TARGET: firmware_slot::Target = crate::ota_update::UPLOAD_TARGET;
    match change {
        FileChange::InstallFont { len } => {
            let upload = FontUpload::begin(root, len).map_err(|e| e.reason());
            receive_file(root, upload).await
        }
        FileChange::RemoveFont => Ok(font_slot::remove(root).map_err(|e| e.reason()).into()),
        FileChange::StageFirmware { len } => {
            let upload = FirmwareUpload::begin(root, len, TARGET).map_err(|e| e.reason());
            let outcome = receive_file(root, upload).await?;
            if outcome.is_done() {
                fw_common::wifi_server::send_event(fw_common::SyncEvent::FirmwareReady(
                    firmware_slot::staged_version(root, TARGET),
                ));
            }
            Ok(outcome)
        }
        FileChange::ArmFirmware => Ok(match firmware_slot::arm(root, TARGET) {
            Ok(()) => Outcome::Done,
            Err(firmware_slot::FirmwareError::ArmUncertain) => Outcome::Uncertain,
            Err(e) => Outcome::Failed(e.reason()),
        }),
        FileChange::DiscardFirmware => Ok(firmware_slot::discard(root, TARGET)
            .map_err(|e| e.reason())
            .into()),
    }
}

/// Take a file's bytes off the channel and put them on the card.
async fn receive_file<
    D,
    T,
    U,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    upload: Result<U, &'static str>,
) -> Result<Outcome, UploadSessionExit>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
    U: upload_store::Incoming<D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
{
    let mut upload = match upload {
        Ok(upload) => upload,
        Err(error) => {
            drain_until_end().await?;
            return Ok(Outcome::Failed(error));
        }
    };
    loop {
        let chunk = match next_upload_chunk().await {
            Ok(chunk) => chunk,
            Err(exit) => {
                upload.abandon();
                return Err(exit);
            }
        };
        let wrote = match &chunk.buffer {
            Some(buffer) if !chunk.abort => upload.write(&buffer[..chunk.len.min(buffer.len())]),
            _ => Ok(()),
        };
        let (last, abort) = (chunk.last, chunk.abort);
        recycle(chunk).await;
        if abort {
            upload.abandon();
            return Ok(FAILED);
        }
        if let Err(error) = wrote {
            upload.abandon();
            if !last {
                drain_until_end().await?;
            }
            return Ok(Outcome::Failed(error));
        }
        if last {
            return Ok(match upload.finish(root) {
                Ok(None) => Outcome::Done,
                Ok(Some(note)) => Outcome::Pending(note),
                Err(reason) => Outcome::Failed(reason),
            });
        }
    }
}

/// Consumes one file's worth of chunks without a file to write into.
async fn drain_until_end() -> Result<(), UploadSessionExit> {
    loop {
        let chunk = next_upload_chunk().await?;
        let done = chunk.last || chunk.abort;
        recycle(chunk).await;
        if done {
            return Ok(());
        }
    }
}

/// Wait for the power task to acknowledge cancellation of an idle-triggered sleep.
/// A short timeout prevents stalling if the sleep was promoted to explicit.
async fn wait_for_sleep_cancellation(generation: u32) -> bool {
    if crate::sleep_is_cancelled(generation).is_some() {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match select(crate::DISPLAY_RESUME.wait(), Timer::at(deadline)).await {
            Either::First(()) => {
                if crate::sleep_is_cancelled(generation).is_some() {
                    return true;
                }
            }
            Either::Second(_) => return false,
        }
    }
}

/// One upload chunk, or the session-ending interrupt that arrived instead.
async fn next_upload_chunk() -> Result<UploadChunk, UploadSessionExit> {
    loop {
        match select(
            UPLOAD_CHUNKS.receive(),
            select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
        )
        .await
        {
            Either::First(chunk) => return Ok(chunk),
            Either::Second(Either::First(())) => return Err(UploadSessionExit::Wireless),
            Either::Second(Either::Second(DisplayCommand::Sleep {
                generation,
                trigger,
            })) => {
                if trigger == SleepTrigger::Idle {
                    if let Some(reason) = crate::sleep_is_cancelled(generation) {
                        esp_println::println!(
                            "upload: idle sleep generation={} cancelled ({:?}) during chunk transfer",
                            generation,
                            reason
                        );
                        continue;
                    }
                    // An upload is actively streaming chunks. Notify the power
                    // task of browser activity, and give it a chance to cancel
                    // this idle-initiated sleep before tearing down the session.
                    let seq = fw_common::note_browser_power_activity();
                    let _ = POWER_EVENTS.try_send(PowerEvent::BrowserActivity(seq));
                    if wait_for_sleep_cancellation(generation).await {
                        esp_println::println!(
                            "upload: idle sleep generation={} cancelled by active transfer",
                            generation
                        );
                        continue;
                    }
                }
                crate::upload::set_session_state(crate::upload::SessionState::Closing);
                crate::UPLOAD_SESSION_READY.signal(());
                return Err(UploadSessionExit::Sleep {
                    generation,
                    trigger,
                });
            }
            // Keep the screen and draw it when the transfer is over.
            Either::Second(Either::Second(DisplayCommand::Render(request))) => {
                crate::upload::owe_render(&request);
                settle_undrawn_render();
            }
            Either::Second(Either::Second(
                DisplayCommand::StageNext { .. } | DisplayCommand::SetFrontlight { .. },
            )) => {}
        }
    }
}

/// Whether a screen kept from a transfer can be drawn now. A request that is
/// already waiting goes first.
fn render_is_due() -> bool {
    crate::upload::render_is_owed() && UPLOAD_BEGINS.is_empty()
}

/// End the session so the display loop can draw. Nothing may be awaited
/// between finding no request waiting and this, or one could be stranded.
fn close_for_render() -> UploadSessionExit {
    crate::upload::set_session_state(crate::upload::SessionState::Closing);
    crate::UPLOAD_SESSION_READY.signal(());
    UploadSessionExit::Render
}

/// The app sends no further render until the last is answered for.
fn settle_undrawn_render() {
    crate::send_display_event(&app_core::DisplayEvent::Settled {
        chapter_cursor: None,
        firmware_prompt: None,
    });
}

async fn recycle(chunk: UploadChunk) {
    if let Some(buffer) = chunk.buffer {
        UPLOAD_RETURNS.send(buffer).await;
    }
}

/// Session setup stalled short of an upload-capable BOOKS directory:
/// answer every upload attempt with failure until Sleep or wireless Exit
/// ends the session, and report which one did. Touches no SD state — the
/// caller closes whatever handles it still holds before acknowledging.
async fn refuse_uploads_until_exit(first: Option<SessionInput>) -> UploadSessionExit {
    if let Some(SessionInput::Change(begin)) = first {
        if let Err(exit) = refuse_change(&begin).await {
            return exit;
        }
    }
    loop {
        if render_is_due() {
            return close_for_render();
        }
        match select(
            UPLOAD_BEGINS.receive(),
            select(UPLOAD_STOP_REQUESTS.receive(), DISPLAY_COMMANDS.receive()),
        )
        .await
        {
            Either::First(UploadCommand::Change(begin)) => {
                if let Err(exit) = refuse_change(&begin).await {
                    return exit;
                }
            }
            Either::First(UploadCommand::File(change)) => {
                if change.has_body() {
                    if let Err(exit) = drain_until_end().await {
                        return exit;
                    }
                }
                UPLOAD_RESULTS.send(FAILED).await;
            }
            Either::First(UploadCommand::List { buffer, .. }) => {
                SHELF_PIECES
                    .send(ShelfPiece {
                        buffer,
                        piece: None,
                    })
                    .await
            }
            Either::Second(Either::First(())) => return UploadSessionExit::Wireless,
            Either::Second(Either::Second(DisplayCommand::Sleep {
                generation,
                trigger,
            })) => {
                if trigger == SleepTrigger::Idle && crate::sleep_is_cancelled(generation).is_some()
                {
                    esp_println::println!(
                        "upload: idle sleep generation={} cancelled during refused uploads",
                        generation
                    );
                    continue;
                }
                crate::upload::set_session_state(crate::upload::SessionState::Closing);
                crate::UPLOAD_SESSION_READY.signal(());
                return UploadSessionExit::Sleep {
                    generation,
                    trigger,
                };
            }
            Either::Second(Either::Second(DisplayCommand::Render(request))) => {
                if crate::upload::end_for_render(request) {
                    return close_for_render();
                }
                settle_undrawn_render();
            }
            Either::Second(Either::Second(
                DisplayCommand::StageNext { .. } | DisplayCommand::SetFrontlight { .. },
            )) => {}
        }
    }
}

/// Turn one change down, taking the body of an upload off the channel first.
async fn refuse_change(begin: &UploadBegin) -> Result<(), UploadSessionExit> {
    if !begin.delete {
        drain_until_end().await?;
    }
    UPLOAD_RESULTS.send(FAILED).await;
    Ok(())
}
