//! Board-specific hardware configuration, peripheral setup, and deep-sleep
//! policy selected at compile time via Cargo features.

#[cfg(not(feature = "x4-pro"))]
compile_error!("select an S3 board feature (e.g. `x4-pro`)");

mod clock;
#[cfg(feature = "x4-pro")]
mod x4_pro;

#[cfg(feature = "x4-pro")]
pub use x4_pro::*;
