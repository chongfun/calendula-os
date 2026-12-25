//! Board-specific hardware configuration, peripheral setup, and deep-sleep
//! policy selected at compile time via Cargo features.

#[cfg(not(any(feature = "x4-pro", feature = "sticky")))]
compile_error!("select an S3 board feature: `x4-pro` or `sticky`");
#[cfg(all(feature = "x4-pro", feature = "sticky"))]
compile_error!("`x4-pro` and `sticky` are different boards; build one with --no-default-features");

mod clock;
#[cfg(feature = "sticky")]
mod sticky;
#[cfg(feature = "x4-pro")]
mod x4_pro;

#[cfg(all(feature = "sticky", not(feature = "x4-pro")))]
pub use sticky::*;

#[cfg(feature = "x4-pro")]
pub use x4_pro::*;
