//! The reader the site opens a visitor's own EPUB in: the firmware's app
//! task, storage task and renderer over a card in memory, behind the same raw
//! ABI as `tools/web-emulator` so the page can put either on its canvas.
//!
//! The page starts a new instance for each book. Copy the name and the bytes
//! in through `x4_file_buffer`, then call `x4_open_step` until it answers.

#![deny(unsafe_code)]

#[path = "../../web-emulator/src/canvas.rs"]
mod canvas;
mod card;
mod device;
mod display;

pub use card::RamCard;
pub use device::{Device, Opening};

use app_core::touch::TouchPoint;
use app_core::{Button, UiInputModel};
use reader_cache::store::ReaderFault;
use std::cell::RefCell;

/// How much of a file crosses at a time, so the page never holds a second
/// whole copy in this module's memory.
const FILE_BUFFER_BYTES: usize = 1 << 20;

struct Module {
    card: RamCard,
    /// The book's short name on the card, once it has one.
    book: Option<String>,
    buffer: Vec<u8>,
    input_model: UiInputModel,
    frontlight: bool,
    device: Option<Device>,
    snapshot: [u32; 11],
}

thread_local! {
    static MODULE: RefCell<Module> = RefCell::new(Module {
        card: RamCard::blank(),
        book: None,
        buffer: vec![0; FILE_BUFFER_BYTES],
        input_model: UiInputModel::BezelKeys,
        frontlight: false,
        device: None,
        snapshot: [0; 11],
    });
}

fn module<R>(f: impl FnOnce(&mut Module) -> R) -> R {
    MODULE.with(|module| f(&mut module.borrow_mut()))
}

/// Run `f` on the device, or answer the default before there is one.
fn device<R: Default>(f: impl FnOnce(&mut Device) -> R) -> R {
    module(|module| module.device.as_mut().map(f).unwrap_or_default())
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_set_input_model(model: u32) {
    module(|module| {
        module.input_model = if model == 1 {
            UiInputModel::TouchFirst
        } else {
            UiInputModel::BezelKeys
        };
    });
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_set_frontlight_available(available: u32) {
    module(|module| module.frontlight = available != 0);
}

/// Where the page puts the file's name and then its bytes.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_file_buffer() -> *mut u8 {
    module(|module| module.buffer.as_mut_ptr())
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_file_buffer_len() -> u32 {
    FILE_BUFFER_BYTES as u32
}

/// Start the book on the card, under the UTF-8 name in the buffer's first
/// `len` bytes. Zero when the card would not take it.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_file_create(len: u32) -> u32 {
    module(|module| {
        let name = module.buffer.get(..len as usize).unwrap_or_default();
        let name = String::from_utf8_lossy(name).into_owned();
        module.book = module.card.create_book(&name);
        u32::from(module.book.is_some())
    })
}

/// Add the buffer's first `len` bytes to the book. Zero when the card would
/// not take them.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_file_append(len: u32) -> u32 {
    module(|module| {
        let bytes = module.buffer.get(..len as usize);
        let done = module
            .book
            .as_deref()
            .zip(bytes)
            .and_then(|(book, bytes)| module.card.append_book(book, bytes));
        u32::from(done.is_some())
    })
}

/// Do a little of the work of opening the book, switching the device on the
/// first time. 0 is still working, 1 is open, 2 is given up, and 16 and up
/// are the reader's reasons for refusing the book, which its panel also shows.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_open_step() -> u32 {
    let opening = module(|module| {
        let (card, model, light) = (&module.card, module.input_model, module.frontlight);
        module
            .device
            .get_or_insert_with(|| Device::switch_on(card.clone(), model, light))
            .open_step()
    });
    match opening {
        Opening::Working => 0,
        Opening::Open => 1,
        Opening::GaveUp => 2,
        Opening::Refused(ReaderFault::Unknown | ReaderFault::Missing) => 16,
        Opening::Refused(ReaderFault::Damaged) => 17,
        Opening::Refused(ReaderFault::Unsupported) => 18,
        Opening::Refused(ReaderFault::TooLarge) => 19,
        Opening::Refused(ReaderFault::NoText) => 20,
        Opening::Refused(ReaderFault::Card) => 21,
    }
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_toggle_frontlight() {
    device(Device::toggle_frontlight);
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frontlight_brightness() -> u32 {
    device(|device| u32::from(device.panel().frontlight.0))
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frontlight_warmth() -> u32 {
    device(|device| u32::from(device.panel().frontlight.1))
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_home_tap(now_ms: f64) {
    device(|device| device.home_tap(now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_key(button: u32, now_ms: f64) {
    let button = match button {
        0 => Button::Power,
        1 => Button::Back,
        2 => Button::Confirm,
        3 => Button::Previous,
        4 => Button::Next,
        5 => Button::PagePrevious,
        _ => Button::PageNext,
    };
    device(|device| device.key(button, now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_tick(now_ms: f64) {
    device(|device| device.tick(now_ms));
}

fn point(x: u32, y: u32) -> TouchPoint {
    TouchPoint::new(x as u16, y as u16)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_down(x: u32, y: u32, now_ms: f64) {
    device(|device| device.contact(Some(point(x, y)), now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_move(x: u32, y: u32, now_ms: f64) {
    device(|device| device.moved(point(x, y), now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_up(x: u32, y: u32, now_ms: f64) {
    device(|device| {
        device.moved(point(x, y), now_ms);
        device.contact(None, now_ms);
    });
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_touch_cancel(now_ms: f64) {
    device(|device| device.touch_cancel(now_ms));
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_canvas_to_logical(u: f32, v: f32, orientation: u32, clamp: u32) -> u32 {
    canvas::packed_point(u, v, orientation, clamp != 0)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frame_ptr() -> *const u8 {
    module(|module| {
        module
            .device
            .as_ref()
            .map_or(core::ptr::null(), |device| device.panel().rgba.as_ptr())
    })
}

/// Changes whenever there is a frame for the page to present.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_present_seq() -> u32 {
    device(|device| device.panel().present_seq)
}

/// The touch epoch of the frame to present. A frame that keeps it has the
/// layout of the one before, so a finger on the glass stays live through it.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_frame_seq() -> u32 {
    device(|device| device.panel().frame_seq)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_last_refresh() -> u32 {
    device(|device| device.panel().last_refresh)
}

// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_sleeping() -> u32 {
    device(|device| u32::from(device.panel().asleep))
}

/// The emulator's snapshot, filled in only where the page reads it to turn
/// the drawn device. Nothing here is saved.
// Exported wasm C ABI symbol.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn x4_snapshot_ptr() -> *const u32 {
    module(|module| {
        if let Some(orientation) = module.device.as_ref().and_then(|d| d.panel().orientation) {
            module.snapshot[3] = orientation as u32;
        }
        module.snapshot.as_ptr()
    })
}

#[cfg(test)]
mod tests;
