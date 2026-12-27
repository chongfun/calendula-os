//! The firmware's two heaps.
//!
//! Card fonts are kept in PSRAM while reading. A wireless session has its own
//! heap in internal RAM (`esp_alloc::HEAP`), which the radio takes from by
//! name. From the moment that one is lent, Rust code allocates there too, so
//! nothing of the session's ends up in the slower memory.

use core::alloc::{GlobalAlloc, Layout};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

use esp_alloc::{EspHeap, HeapRegion, MemoryCapability};

/// Where the chip maps flash and PSRAM. Internal RAM is above it.
const EXTERNAL: Range<usize> = 0x3C00_0000..0x3E00_0000;

static READING: EspHeap = EspHeap::empty();
static WIRELESS: AtomicBool = AtomicBool::new(false);

#[global_allocator]
static ALLOCATOR: Heaps = Heaps;

struct Heaps;

// GlobalAlloc is an unsafe trait.
#[allow(unsafe_code)]
// SAFETY: each call goes to a heap that is itself a `GlobalAlloc`, and memory
// goes back to the heap it came from, as only `READING` has any in `EXTERNAL`.
unsafe impl GlobalAlloc for Heaps {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let heap = if WIRELESS.load(Ordering::Relaxed) {
            &esp_alloc::HEAP
        } else {
            &READING
        };
        // SAFETY: the caller keeps the contract, which is the same one.
        unsafe { GlobalAlloc::alloc(heap, layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let heap = if EXTERNAL.contains(&ptr.addr()) {
            &READING
        } else {
            &esp_alloc::HEAP
        };
        // SAFETY: as above, and `ptr` came from this heap.
        unsafe { GlobalAlloc::dealloc(heap, ptr, layout) }
    }
}

/// Lets card fonts allocate from `psram`. Call once.
#[allow(unsafe_code)] // Adds the statically owned PSRAM slice to the reading heap.
pub fn start_reading(psram: &'static mut [u8]) {
    debug_assert!(EXTERNAL.contains(&psram.as_ptr().addr()));
    // SAFETY: the memory is handed over for good.
    unsafe {
        READING.add_region(HeapRegion::new(
            psram.as_mut_ptr(),
            psram.len(),
            MemoryCapability::External.into(),
        ));
    }
}

/// The bytes allocated for card fonts.
#[cfg(feature = "font-selftest")]
pub fn reading_used() -> usize {
    READING.used()
}

/// Sends every later allocation to the wireless session's heap. The session
/// ends in a reset, so there is no way back.
pub fn start_wireless() {
    WIRELESS.store(true, Ordering::Relaxed);
}
