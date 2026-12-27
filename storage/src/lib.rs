//! The storage half of the firmware's display task: the library scan, book
//! open and cache, saved reader state, and the commands that drive them.
//!
//! It lives outside `fw` so it can run on the host: `fw` implements
//! [`card::Card`] over its SPI session, and the tests over an in-memory FAT
//! image. The panel, the radio and the scratch loaned to it stay in `fw`.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "outline-fonts")]
extern crate alloc;

#[macro_use]
mod log;

pub mod book_build;
pub mod book_images;
pub mod card;
pub mod cover;
pub mod custom_font;
pub mod image_decode;
pub mod image_session;
pub mod library_sd;
pub mod line_window;
pub mod metadata;
#[cfg(feature = "outline-fonts")]
pub mod outline_fonts;
pub mod page_images;
pub mod platform;
pub mod progress;
#[cfg(feature = "outline-fonts")]
mod saved_fonts;
pub mod sd_stats;
pub mod shared_spi;
pub mod task;
pub mod views;
pub use reader_cache::{title_browse, title_index, title_index_disk};
