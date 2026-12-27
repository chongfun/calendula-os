//! One-way memory loan for the Wi-Fi sync session.
//!
//! The radio blob wants roughly 100 KB of heap that this firmware does
//! not have while the reader pipeline owns its scratch. Sync is
//! therefore a terminal mode: the display task dismantles the EPUB
//! scratch into raw byte regions, the wifi task donates them to
//! esp-alloc, and the only way back to reading is the software reset
//! that ends the session. Nothing here may be touched by reader code
//! after the loan; the display task enforces that by refusing
//! scratch-using storage commands once it has handed the memory over.
//!
//! dram2 (the ~64.8 KB boot-loader shadow segment) used to be split
//! between a radio heap share and the previous-frame framebuffer. The
//! esp-hal 1.x migration grew .bss/.data by ~13 KB and squeezed the main
//! stack (which ends at the dram2 boundary) below the reader's ~27 KB
//! deep-call budget, corrupting .bss. The heap share is stack headroom
//! now: `fw-c3/build.rs` packs the framebuffer against the segment's top and
//! raises `_stack_start` over the freed bytes. The radio's loss is
//! compensated at runtime by the trimmed buffer config in
//! `tasks/wifi.rs`.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use esp_alloc::{HeapRegion, MemoryCapability};
// riscv32imc has no CAS; portable-atomic provides swap on single-core.
use portable_atomic::{AtomicBool, Ordering};

/// A loanable byte region described by raw parts. Heap donations use raw
/// pointers rather than slices because the scratch-struct region is
/// repurposed padding-and-all, and no safe reference to it survives.
pub struct RawRegion {
    pub ptr: *mut u8,
    pub len: usize,
}

// Raw pointers are not Send on their own.
#[allow(unsafe_code)]
// Safety: a RawRegion is a one-way transfer of exclusive ownership; the
// loaning side never touches the memory again.
unsafe impl Send for RawRegion {}

/// Everything the display task hands the wifi task: three heap regions
/// (the dismantled scratch struct, the decoder static, and the XHTML window)
/// plus initialized buffers reused directly as socket and HTTP scratch.
pub struct SyncLoan {
    pub heap_a: RawRegion,
    pub heap_b: RawRegion,
    pub heap_c: RawRegion,
    pub tcp_rx: &'static mut [u8],
    pub tcp_tx: &'static mut [u8],
    pub http_a: &'static mut [u8],
    pub http_b: &'static mut [u8],
    /// Credentials from /READER/WIFI.BIN; `None` sends the wifi task into
    /// the onboarding portal unless the build carries compile-time ones.
    pub wifi: Option<app_core::WifiCredentials>,
    /// Which AP to try first, already proven to belong to `wifi`'s network.
    /// `None` means this session joins by scanning, which is also what a
    /// stale or unreadable hint degrades to.
    pub wifi_hint: Option<app_core::WifiApHint>,
}

struct PrevFbSlot(UnsafeCell<MaybeUninit<display::fb::Framebuffer>>);

// UnsafeCell is not Sync on its own.
#[allow(unsafe_code)]
// Safety: access is gated by PREV_FB_TAKEN below.
unsafe impl Sync for PrevFbSlot {}

/// The previous-frame framebuffer lives at the top of dram2 instead of
/// .bss so the radio's static demand fits in main DRAM and the main stack
/// can claim the rest of the segment (see `fw-c3/build.rs`, which places
/// this section and asserts its size). NOLOAD, so the display task claims
/// it through here, which writes a cleared framebuffer first.
#[allow(unsafe_code)] // Linker script places this NOLOAD framebuffer in DRAM2.
#[link_section = ".dram2_prev_fb"]
static PREV_FB_SLOT: PrevFbSlot = PrevFbSlot(UnsafeCell::new(MaybeUninit::uninit()));
static PREV_FB_TAKEN: AtomicBool = AtomicBool::new(false);

/// Hands out the dram2-resident previous-frame buffer, exactly once.
#[allow(unsafe_code)] // Writes the NOLOAD slot through its UnsafeCell.
pub fn take_prev_fb() -> Option<&'static mut display::fb::Framebuffer> {
    if PREV_FB_TAKEN.swap(true, Ordering::SeqCst) {
        return None;
    }
    // Safety: the flag above makes this the only reference, and writing
    // a fresh framebuffer initializes the NOLOAD memory before any read.
    unsafe {
        let slot = &mut *PREV_FB_SLOT.0.get();
        Some(slot.write(display::fb::Framebuffer::new()))
    }
}

static HEAP_DONATED: AtomicBool = AtomicBool::new(false);

/// Donates the three loaned regions to the esp-alloc heap the radio blob
/// allocates from. Callable once; esp-alloc supports up to three regions.
#[allow(unsafe_code)] // Hands raw regions to the allocator.
pub fn donate_heap(heap_a: RawRegion, heap_b: RawRegion, heap_c: RawRegion) {
    if HEAP_DONATED.swap(true, Ordering::SeqCst) {
        return;
    }
    // Safety: each region is exclusively owned for the rest of the
    // session (the loans are a one-way handoff), 'static by construction,
    // and non-empty (if provided).
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            heap_a.ptr,
            heap_a.len,
            MemoryCapability::Internal.into(),
        ));
        esp_alloc::HEAP.add_region(HeapRegion::new(
            heap_b.ptr,
            heap_b.len,
            MemoryCapability::Internal.into(),
        ));
        if heap_c.len > 0 {
            esp_alloc::HEAP.add_region(HeapRegion::new(
                heap_c.ptr,
                heap_c.len,
                MemoryCapability::Internal.into(),
            ));
        }
    }
}

/// Tears the built scratch down into the raw regions the sync session
/// loans to the radio. One-way: the regions alias the scratch's borrowed
/// arrays, the separate inflate decoder static, and its own struct storage
/// (the inflate window is the bulk of it), so the scratch must never be used
/// as a scratch again — only the session-ending software reset brings the
/// reader pipeline back.
#[allow(unsafe_code)] // Rebuilds slices from the scratch's raw parts.
pub(crate) fn dismantle_scratch(
    scratch: &'static mut storage::book_build::ReaderCacheScratch<'static>,
) -> SyncLoan {
    let regions = scratch.into_raw_regions();
    let raw = |parts: storage::book_build::RawParts| RawRegion {
        ptr: parts.ptr,
        len: parts.len,
    };
    // SAFETY: each pointer addresses a distinct 'static allocation, reachable
    // otherwise only through the scratch struct just consumed.
    unsafe {
        SyncLoan {
            heap_a: raw(regions.inflate),
            heap_b: raw(regions.xhtml),
            heap_c: raw(regions.decoder),
            tcp_rx: core::slice::from_raw_parts_mut(regions.opf.ptr, regions.opf.len),
            tcp_tx: core::slice::from_raw_parts_mut(regions.compressed.ptr, regions.compressed.len),
            http_a: core::slice::from_raw_parts_mut(regions.container.ptr, regions.container.len),
            http_b: core::slice::from_raw_parts_mut(regions.tail.ptr, regions.tail.len),
            wifi: None,
            wifi_hint: None,
        }
    }
}
