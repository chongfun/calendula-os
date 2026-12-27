//! Loads every TTF and OTF family on the card at boot and logs what it took
//! (`font-selftest` feature only). The reader starts as usual afterwards.

use display::font::{FontSize, FontStyle, FontWeight};
use display::gray::GrayGlyph;
use esp_hal::time::Instant;
use esp_println::println;
use storage::outline_fonts::{OutlineFonts, Tones, Want, LOADED_BYTES};

use crate::board::BoardMedia;
use crate::heap;

const STYLES: [FontStyle; 4] = [
    FontStyle::Regular,
    FontStyle::Italic,
    FontStyle::Bold,
    FontStyle::BoldItalic,
];

#[inline(never)]
pub fn run(media: &mut BoardMedia) {
    let mut fonts = OutlineFonts::new(LOADED_BYTES, Tones::WithGray);
    let start = Instant::now();
    let scanned = media.with_root(|root| fonts.scan(root));
    let families = fonts.names().len();
    println!(
        "font-test: scan={:?} families={} us={}",
        scanned,
        families,
        start.elapsed().as_micros()
    );
    for family in 0..families {
        println!(
            "font-test: family={} {:?}",
            family,
            fonts.names().nth(family)
        );
        let start = Instant::now();
        let (measured, stack) = stack_used(|| {
            let card = &mut media.card();
            fonts.measure(card, family, FontSize::Medium, FontWeight::Normal)
        });
        println!(
            "font-test: measured={:?} us={} stack={} heap={}",
            measured.map(|faces| faces.map(|face| face.kerning_count)),
            start.elapsed().as_micros(),
            stack,
            heap::reading_used()
        );
        for style in STYLES {
            let want = Want {
                size: FontSize::Medium,
                weight: FontWeight::Normal,
                style,
            };
            for text in ['!'..='O', 'P'..='~'] {
                let start = Instant::now();
                let (drawn, stack) = stack_used(|| {
                    let card = &mut media.card();
                    fonts.prepare(card, family, want, text.clone(), &mut || true)
                });
                println!(
                    "font-test: {:?} letters={} drawn={:?} us={} stack={} heap={}",
                    style,
                    text.clone().count(),
                    drawn,
                    start.elapsed().as_micros(),
                    stack,
                    heap::reading_used()
                );
            }
            let hash = ('!'..='~')
                .filter_map(|ch| fonts.letter(family, want, ch))
                .fold(0x811C_9DC5, fold);
            println!("font-test: {:?} hash={:08x}", style, hash);
        }
    }
    drop(fonts);
    println!("font-test: done heap={}", heap::reading_used());
}

fn fold(seed: u32, glyph: GrayGlyph<'_>) -> u32 {
    let shape = [
        glyph.width,
        glyph.height,
        glyph.x_offset as u8,
        glyph.y_offset as u8,
        glyph.shift_fp as u8,
    ];
    shape.iter().chain(glyph.bits).fold(seed, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

/// Runs `work` and returns the stack it used below this call.
#[allow(unsafe_code)] // Stack painting and readback below this frame.
#[inline(never)]
fn stack_used<R>(work: impl FnOnce() -> R) -> (R, usize) {
    const PAINT: u32 = 0x5AFE_57AC;
    extern "C" {
        static _stack_end_cpu0: u32;
    }
    let marker = 0u32;
    let here = (&raw const marker).addr() & !3;
    // The guard word sits at the low end.
    let low = ((&raw const _stack_end_cpu0).addr() + 1024) & !3;
    let top = here - 512;
    critical_section::with(|_| {
        for at in (low..top).step_by(4) {
            // SAFETY: free stack below this frame, with interrupts off.
            unsafe { (at as *mut u32).write_volatile(PAINT) };
        }
    });
    let result = work();
    let deepest = (low..top)
        .step_by(4)
        // SAFETY: the same words, read back.
        .find(|&at| unsafe { (at as *const u32).read_volatile() } != PAINT)
        .unwrap_or(top);
    (result, here - deepest)
}
