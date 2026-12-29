//! Device-driven bench scenarios (`bench-selftest` feature only, kept out of
//! release builds).
//!
//! Thin C3 wrapper over [`fw_common::bench_selftest`].

pub use fw_common::bench_selftest::{
    note_settled, publish_view, remote_selected, SETTLED, SLEEP_WAKE_AFTER,
};

#[embassy_executor::task]
pub async fn run() {
    fw_common::bench_selftest::run_with_config(
        crate::DisplayOrientation::LandscapeButtonsBottom,
        crate::tasks::input::log_injected_input,
        fw_common::bench_selftest::HeldKey::RepeatEvents,
    )
    .await;
}

/// How often [`remote_rx`] looks for host bytes. A command is a few dozen
/// bytes and the host waits for each reply, so this adds at most one
/// period to a command and cannot drop one: a full FIFO stalls the host.
const REMOTE_RX_POLL_MS: u64 = 10;

/// Serial reader for the `remote` scenario, spawned only when the build
/// selects it. It reads the USB Serial/JTAG FIFO through its registers,
/// because the constructor of esp-hal's driver resets the peripheral that
/// esp-println logs through and drops the host's connection.
#[embassy_executor::task]
pub async fn remote_rx() {
    let regs = esp_hal::peripherals::USB_DEVICE::regs();
    let mut line = fw_common::bench_remote::LineBuffer::new();
    loop {
        embassy_time::Timer::after_millis(REMOTE_RX_POLL_MS).await;
        while regs
            .ep1_conf()
            .read()
            .serial_out_ep_data_avail()
            .bit_is_set()
        {
            let byte = regs.ep1().read().rdwr_byte().bits();
            if let Some(parsed) = line.push(byte) {
                fw_common::bench_remote::submit(parsed).await;
            }
        }
    }
}
