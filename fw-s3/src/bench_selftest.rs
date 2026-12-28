//! Device-driven bench scenarios for `fw-s3` (`bench-selftest` feature only,
//! kept out of production releases).
//!
//! Thin S3 wrapper over [`fw_common::bench_selftest`].

pub use fw_common::bench_selftest::{
    note_settled, publish_view, remote_selected, SETTLED, SLEEP_WAKE_AFTER,
};

#[embassy_executor::task]
pub async fn run() {
    #[cfg(feature = "sticky")]
    let held_key = fw_common::bench_selftest::HeldKey::PressesWithConfirmPower;
    #[cfg(not(feature = "sticky"))]
    let held_key = fw_common::bench_selftest::HeldKey::Presses;
    fw_common::bench_selftest::run_with_config(
        fw_common::DisplayOrientation::PortraitButtonsLeft,
        crate::input::log_injected_input,
        held_key,
    )
    .await;
}

/// How often [`remote_rx`] looks for host bytes. A command is a few dozen
/// bytes and the host waits for each reply, so this adds at most one
/// period to a command, and the console's FIFO holds a whole command.
const REMOTE_RX_POLL_MS: u64 = 10;

/// Serial reader for the `remote` scenario, spawned only when the build
/// selects it. The board reads its own console, see `console_rx_byte`.
#[embassy_executor::task]
pub async fn remote_rx() {
    let mut line = fw_common::bench_remote::LineBuffer::new();
    loop {
        embassy_time::Timer::after_millis(REMOTE_RX_POLL_MS).await;
        while let Some(byte) = crate::board::console_rx_byte() {
            if let Some(parsed) = line.push(byte) {
                fw_common::bench_remote::submit(parsed).await;
            }
        }
    }
}
