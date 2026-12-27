//! The 8 MB of octal PSRAM inside the ESP32-S3R8.
//!
//! It is slower than internal RAM and its data is lost in deep sleep, which
//! powers it down. DMA buffers stay in internal RAM.
//!
//! The clock is 40 MHz because this esp-hal does not calibrate octal PSRAM
//! timing (`esp-hal #5323`), so 80 MHz passing on one unit says little about
//! another. ESP-IDF runs it at 80 MHz only after that calibration.
//!
//! PSRAM shares two pads with the flash the firmware runs from, so a bad start
//! can take the whole device down. [`start`] refuses a flash chip that would
//! listen to those pads, and two failed starts in a row, whether they hang,
//! crash, find no chip or fail their check, keep PSRAM off until the battery
//! runs down. Callers must work without it.

use core::mem::MaybeUninit;
use core::sync::atomic::Ordering;

use display::fb::Framebuffer;
use display::merriweather_generated::MERRIWEATHER_26_BOLD_BITMAP;
use esp_hal::flash::{Config as FlashConfig, Flash};
use esp_hal::peripherals::{FLASH, PSRAM, TIMG1};
use esp_hal::psram::{Psram, PsramConfig, PsramMode, SpiRamFreq};
use esp_hal::ram;
use esp_hal::time::{Duration, Instant};
use esp_hal::timer::timg::{MwdtStage, MwdtStageAction, TimerGroup};
use hal_ext::flash_quad::{stable_quad_enable, QuadEnable};
use portable_atomic::AtomicU32;

/// [`COUNT_TAG`] plus the starts in a row that did not finish. Counted before
/// PSRAM starts and cleared once it checks out, so it survives the reset a bad
/// start ends in.
#[allow(unsafe_code)] // #[ram] expands to the unsafe link_section attribute.
#[ram(unstable(rtc_fast, persistent))]
static UNFINISHED_STARTS: AtomicU32 = AtomicU32::new(0);

/// Only power-on clears RTC memory, so after an update this holds whatever the
/// last firmware left. A value outside the tagged range counts as zero.
const COUNT_TAG: u32 = 0x5053_5200;

/// One retry, so a single reset at the wrong moment does not count.
const MAX_UNFINISHED_STARTS: u32 = 2;

/// A start takes about 20 ms. A hang past this resets the chip.
const START_TIMEOUT: Duration = Duration::from_millis(1_000);

/// How much PSRAM the check fills and reads back.
const CHECK_BYTES: usize = 64 * 1024;
const CHECK_WORDS: usize = CHECK_BYTES / 4;

/// The planes, and the memory they leave.
pub type GrayPlanes = ([&'static mut Framebuffer; 2], &'static mut [u8]);

/// What [`start`] found in [`UNFINISHED_STARTS`], before a clean start clears it.
#[cfg(all(feature = "bench-selftest", feature = "sticky"))]
static FOUND_UNFINISHED: AtomicU32 = AtomicU32::new(0);

/// The starts in a row that had not finished when this boot began.
#[cfg(all(feature = "bench-selftest", feature = "sticky"))]
pub fn unfinished_before_this_boot() -> u32 {
    FOUND_UNFINISHED.load(Ordering::Relaxed)
}

/// The starts in a row that did not finish, which a clean start clears.
fn unfinished_starts() -> u32 {
    match UNFINISHED_STARTS
        .load(Ordering::Relaxed)
        .wrapping_sub(COUNT_TAG)
    {
        count @ 0..=MAX_UNFINISHED_STARTS => count,
        _ => 0,
    }
}

/// Start PSRAM and return all of it, holding leftover bytes. `None` when the
/// device has to do without. Call once, early in boot.
pub fn start(psram: PSRAM<'static>, timer: TIMG1<'static>) -> Option<&'static mut [u8]> {
    let unfinished = unfinished_starts();
    #[cfg(all(feature = "bench-selftest", feature = "sticky"))]
    FOUND_UNFINISHED.store(unfinished, Ordering::Relaxed);
    if unfinished >= MAX_UNFINISHED_STARTS {
        esp_println::println!("s3-psram: off, {} starts did not finish", unfinished);
        return None;
    }
    let chip_id = flash_chip_id();
    let Some(quad) = stable_quad_enable(chip_id) else {
        esp_println::println!("s3-psram: off, flash chip {:06x} is not supported", chip_id);
        return None;
    };
    let status = read_flash_status(quad);
    if !status.is_some_and(|status| quad.is_set(status)) {
        esp_println::println!(
            "s3-psram: off, flash chip {:06x} has Quad Enable clear (status {:x?})",
            chip_id,
            status
        );
        return None;
    }

    let started = Instant::now();
    let flash_before = flash_hash();
    let mut watchdog = TimerGroup::new(timer).wdt;
    watchdog.set_timeout(MwdtStage::Stage0, START_TIMEOUT);
    watchdog.set_stage_action(MwdtStage::Stage0, MwdtStageAction::ResetSystem);
    watchdog.enable();
    UNFINISHED_STARTS.store(COUNT_TAG + unfinished + 1, Ordering::Relaxed);

    let psram = Psram::new(
        psram,
        PsramConfig {
            mode: PsramMode::OctalSpi,
            ram_frequency: SpiRamFreq::Freq40m,
            ..Default::default()
        },
    );
    let (base, bytes) = psram.raw_parts();
    if bytes < CHECK_BYTES {
        // esp-hal slowed the flash to 20 MHz to ask, and only restores it for a
        // chip that answers. A restart also restores the flash speed.
        esp_println::println!("s3-psram: no chip answered, restarting");
        esp_hal::system::software_reset();
    }
    #[allow(unsafe_code)] // Wraps the mapped PSRAM region returned by esp-hal.
    // SAFETY: esp-hal maps `bytes` at `base` once, for the life of the program,
    // and this function is the only one that hands it out. Any bytes are valid
    // `u8`s.
    let memory = unsafe { core::slice::from_raw_parts_mut(base, bytes) };
    let holds = holds_data(memory);
    let flash_same = flash_hash() == flash_before;
    if !holds || !flash_same {
        // Restart rather than go on: flash cannot be trusted while PSRAM has
        // the shared pads.
        esp_println::println!(
            "s3-psram: check failed (memory={} flash={}), restarting",
            holds,
            flash_same
        );
        esp_hal::system::software_reset();
    }
    watchdog.disable();
    UNFINISHED_STARTS.store(COUNT_TAG, Ordering::Relaxed);
    esp_println::println!(
        "s3-psram: {} KB ready in {} us, flash chip {:06x}",
        bytes / 1024,
        started.elapsed().as_micros(),
        chip_id
    );
    Some(memory)
}

/// Two planes from the start of `memory` for the gray pixels of the frame being
/// drawn and of the frame on the glass, and the memory after them.
#[allow(unsafe_code)] // Aligns raw PSRAM slice to MaybeUninit<Framebuffer> slots.
pub fn gray_planes(memory: &'static mut [u8]) -> Option<GrayPlanes> {
    const BYTES: usize = 2 * size_of::<Framebuffer>() + align_of::<Framebuffer>();
    let (planes, rest) = memory.split_at_mut_checked(BYTES)?;
    // SAFETY: any bytes are a valid `MaybeUninit`.
    let (_, slots, _) = unsafe { planes.align_to_mut::<MaybeUninit<Framebuffer>>() };
    let [drawn, shown, ..] = slots else {
        return None;
    };
    let planes = [drawn, shown].map(|slot| slot.write(Framebuffer::new()));
    Some((planes, rest))
}

/// The flash chip's JEDEC ID, or 0 when the driver does not know it.
#[allow(unsafe_code)] // Steals FLASH peripheral once at boot to query JEDEC ID.
fn flash_chip_id() -> u32 {
    // SAFETY: this runs at boot on the only started core, before anything else
    // holds a flash handle, and it only reads an ID the ROM cached.
    let flash = unsafe { FLASH::steal() };
    Flash::new(flash, FlashConfig::default()).map_or(0, |flash| flash.chip_info().chip_id)
}

#[allow(unsafe_code)] // Calls RAM-resident read_flash_register with interrupts off.
fn read_flash_status(quad: QuadEnable) -> Option<u32> {
    let mut status = 0;
    let result = critical_section::with(|_| {
        // SAFETY: interrupts are off and the other core is not running, so no
        // code needs flash until this returns.
        unsafe { read_flash_register(&mut status, quad.read_command) }
    });
    (result == 0).then_some(status)
}

/// Read a status register with the caches off, as the flash bus is shared.
///
/// # Safety
/// Nothing may run from flash meanwhile, on either core.
#[allow(unsafe_code)] // Suspends flash caches via ROM calls while reading status register.
#[ram]
unsafe fn read_flash_register(status: &mut u32, command: u8) -> i32 {
    unsafe extern "C" {
        fn Cache_Suspend_ICache() -> u32;
        fn Cache_Resume_ICache(autoload: u32);
        fn Cache_Suspend_DCache() -> u32;
        fn Cache_Resume_DCache(autoload: u32);
        fn esp_rom_spiflash_read_user_cmd(status: *mut u32, command: u8) -> i32;
    }
    // SAFETY: these are ROM functions. This function is in RAM, its stack is in
    // internal RAM, and the caller keeps other code out of flash.
    unsafe {
        let icache = Cache_Suspend_ICache();
        let dcache = Cache_Suspend_DCache();
        let result = esp_rom_spiflash_read_user_cmd(status, command);
        Cache_Resume_DCache(dcache);
        Cache_Resume_ICache(icache);
        result
    }
}

/// Write the data cache back and empty it, so the next reads come from the
/// chips.
#[allow(unsafe_code)] // Calls ROM cache writeback/invalidate functions from RAM.
#[ram]
fn empty_data_cache() {
    unsafe extern "C" {
        fn Cache_WriteBack_All();
        fn Cache_Invalidate_DCache_All();
    }
    // SAFETY: these are ROM functions and this one is in RAM. With interrupts
    // off, nothing can dirty a line between the two calls.
    critical_section::with(|_| unsafe {
        Cache_WriteBack_All();
        Cache_Invalidate_DCache_All();
    });
}

/// Hash the largest built-in font, about 64 KB of flash.
#[allow(unsafe_code)] // Reinterprets font bytes as u32 words for volatile reads.
fn flash_hash() -> u32 {
    // SAFETY: every bit pattern is a valid `u32`.
    let (_, words, _) = unsafe { MERRIWEATHER_26_BOLD_BITMAP.align_to::<u32>() };
    words.iter().fold(0x811C_9DC5, |hash, word| {
        // SAFETY: a shared reference is valid to read. Volatile, or the compiler
        // may use the bytes it already knows.
        let word = unsafe { core::ptr::from_ref(word).read_volatile() };
        (hash ^ word).wrapping_mul(0x0100_0193)
    })
}

/// Whether PSRAM keeps a sample of what is written to it: one word at every
/// power of two, which a stuck address line would fold together, and
/// [`CHECK_BYTES`] of mixed bits. Leaves the data cache without the flash that
/// was in it before.
#[allow(unsafe_code)] // Volatile pointer accesses to verify mapped PSRAM words.
fn holds_data(memory: &mut [u8]) -> bool {
    let words = memory.len() / 4;
    let base = memory.as_mut_ptr().cast::<u32>();
    let mixed = |index: usize| (index as u32).wrapping_mul(0x9E37_79B9) ^ 0xA5A5_5A5A;
    // The sweep covers the low lines, so check only those past it.
    let far = || {
        (0..usize::BITS)
            .map(|bit| 1_usize << bit)
            .filter(move |&at| (CHECK_WORDS..words).contains(&at))
    };
    // SAFETY: every index is below `words`, and `Psram` maps whole pages, so
    // `base` is aligned.
    unsafe {
        for at in far() {
            base.add(at).write_volatile(!mixed(at));
        }
        for at in 0..CHECK_WORDS {
            base.add(at).write_volatile(mixed(at));
        }
        empty_data_cache();
        far().all(|at| base.add(at).read_volatile() == !mixed(at))
            && (0..CHECK_WORDS).all(|at| base.add(at).read_volatile() == mixed(at))
    }
}
