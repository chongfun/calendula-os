#![no_std]
#![no_main]
#![deny(unsafe_code)]
#![deny(clippy::large_stack_arrays)]
#![deny(clippy::large_types_passed_by_value)]

extern crate alloc;

use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::Instant;
use esp_bootloader_esp_idf as _;
use esp_hal::{
    clock::CpuClock,
    interrupt::Priority,
    rng::Rng,
    rtc_cntl::{reset_reason, wakeup_cause, SocResetReason, WakeupSource},
    sha::Sha,
    system::Cpu,
    timer::timg::TimerGroup,
};
use esp_rtos::embassy::InterruptExecutor;
use static_cell::StaticCell;

#[macro_use]
mod log;

#[cfg(feature = "bench-selftest")]
pub mod bench_selftest;
mod board;
#[cfg(feature = "x4-pro")]
mod display_flush;
#[cfg(feature = "x4-pro")]
mod epd_probe;
#[cfg(feature = "x4-pro")]
mod font_guard;
#[cfg(feature = "font-selftest")]
mod font_selftest;
#[cfg(feature = "x4-pro")]
mod frontlight;
mod heap;
mod hw_sha;
mod input;
mod mmu;
mod ota_update;
mod probe_report;
mod psram;
mod sd_session;
#[cfg(feature = "x4-pro")]
mod sdmmc;
mod sleep_marker;
mod sync_mem;
mod tasks;
mod views;

pub static SYNC_LOANS: Channel<
    CriticalSectionRawMutex,
    Result<sync_mem::SyncLoan, app_core::SyncError>,
    1,
> = Channel::new();

static INPUT_EXECUTOR: StaticCell<InterruptExecutor<2>> = StaticCell::new();

static STORAGE_PLATFORM: storage::platform::Platform = storage::platform::Platform {
    with_sha256: |f| hw_sha::with_sha256(|engine| f(engine)),
    random_u32: || Rng::new().random(),
};

#[allow(unsafe_code)] // The bootloader reads this retained, immutable descriptor.
#[link_section = ".flash.appdesc"]
#[used]
#[no_mangle]
pub static _ESP_APP_DESC: fw_common::app_desc::EspAppDesc =
    fw_common::app_desc::new(env!("CARGO_PKG_VERSION"), board::BOARD_IDENTITY);

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    esp_println::println!();
    esp_println::println!("====================== PANIC ======================");
    esp_println::println!("{}", info);
    esp_println::println!();
    esp_println::println!("Backtrace:");
    let backtrace = esp_backtrace::Backtrace::capture();
    if backtrace.frames().is_empty() {
        esp_println::println!("No backtrace available.");
    } else {
        for frame in backtrace.frames() {
            esp_println::println!("{:#x}", frame.program_counter());
        }
    }
    esp_println::println!();
    let start = Instant::now();
    while start.elapsed().as_millis() < 100 {}
    esp_hal::system::software_reset()
}

#[embassy_executor::task]
async fn app(wake_into_reading: bool) {
    let initial_ssid =
        tasks::wifi::credentials().and_then(|(ssid, _)| fw_common::WifiSsid::new(ssid));
    fw_common::app::run_with_input_model(
        initial_ssid,
        board::HAS_FRONTLIGHT,
        wake_into_reading,
        board::INPUT_MODEL,
    )
    .await;
}

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::_240MHz));
    let (mut boot, early) = board::early_boot(p);

    fw_common::log::install(|args| esp_println::println!("{}", args));
    #[cfg(feature = "bench-selftest")]
    fw_common::bench::install(&fw_common::bench::Hooks {
        note_settled: bench_selftest::note_settled,
        publish_view: bench_selftest::publish_view,
    });
    let timer = TimerGroup::new(early.timg0);
    esp_rtos::start(timer.timer0);

    // Check the recovery chord before initializing EPD, frontlight, or SD
    // peripherals so a broken app1 image can always recover back to app0.
    if boot.recovery_combo_confirmed() && ota_update::recover_to_slot0() {
        esp_hal::system::software_reset();
    }

    let gray_planes = psram::start(early.psram, early.timg1)
        .and_then(psram::gray_planes)
        .map(|(planes, rest)| {
            #[cfg(all(feature = "sticky", feature = "bench-selftest"))]
            let rest = if board::gray_bench::selected() {
                let (more, rest) = psram::gray_planes(rest).expect("PSRAM holds four frames");
                board::gray_bench::lend_more_frames(Some(more));
                rest
            } else {
                rest
            };
            heap::start_reading(rest);
            planes
        });

    let reset = reset_reason(Cpu::ProCpu);
    let wake = wakeup_cause();
    let woke_by_button = reset == Some(SocResetReason::CoreDeepSleep)
        && (wake.contains(WakeupSource::Gpio)
            || wake.contains(WakeupSource::Ext0)
            || wake.contains(WakeupSource::Ext1));
    #[cfg(feature = "bench-selftest")]
    let woke_from_sleep = woke_by_button
        || (reset == Some(SocResetReason::CoreDeepSleep) && wake.contains(WakeupSource::Timer));
    #[cfg(not(feature = "bench-selftest"))]
    let woke_from_sleep = woke_by_button;
    let sleep_screen = sleep_marker::take_sleep_screen();
    let deep_sleep_wake = sleep_screen.filter(|_| woke_from_sleep);
    esp_println::println!(
        "main: deep_sleep_wake={} (gpio={}, sleep_image={})",
        deep_sleep_wake.is_some(),
        woke_by_button,
        sleep_screen.is_some()
    );
    esp_println::println!(
        "s3-boot: reset={:?} wake={:?} deep_sleep_wake={}",
        reset,
        wake,
        deep_sleep_wake.is_some(),
    );

    // Build the EPUB scratch on the shallow boot stack before spawning tasks.
    let epub_scratch = tasks::display::init_epub_scratch();

    hw_sha::install(Sha::new(early.sha));
    storage::platform::install(&STORAGE_PLATFORM);

    let (media, probe_diag) = boot.init_display_storage();
    let frontlight = boot.init_frontlight();
    ota_update::check_running_slot();
    if probe_diag.may_mark_slot_valid() {
        ota_update::mark_running_slot_valid();
    } else {
        esp_println::println!("s3-ota: slot not marked valid, no panel controller identified");
    }
    let (input_hw, sys) = boot.finish_input_and_system();

    // Run input polling on an interrupt-priority executor (`FROM_CPU_INTR2` at
    // `Priority1`; `FROM_CPU_INTR0`/`1` are reserved by `esp-hal` for IPC) so
    // blocking storage I/O and cold EPUB indexing on the thread executor cannot
    // starve physical buttons or touch. Priority 1 sits below higher-priority
    // radio/DMA interrupts, `input::run` owns async I2C exclusively, and
    // cross-task channels use `CriticalSectionRawMutex`.
    let input_executor = INPUT_EXECUTOR.init(InterruptExecutor::new(sys.from_cpu_intr2));
    let input_spawner = input_executor.start(Priority::Priority1);
    input_spawner.spawn(input::run(input_hw).expect("input task not yet spawned"));
    let wake_into_reading = deep_sleep_wake.is_some_and(|screen| screen.reading);
    spawner.spawn(
        tasks::display::run(
            media,
            frontlight,
            deep_sleep_wake,
            probe_diag,
            epub_scratch,
            gray_planes,
        )
        .expect("display task not yet spawned"),
    );
    spawner.spawn(tasks::power::run(sys.lpwr).expect("power task not yet spawned"));
    spawner.spawn(tasks::wifi::run(spawner, sys.wifi).expect("wifi task not yet spawned"));
    spawner.spawn(app(wake_into_reading).expect("app task not yet spawned"));
    #[cfg(feature = "bench-selftest")]
    spawner.spawn(bench_selftest::run().expect("bench_selftest task not yet spawned"));
    #[cfg(feature = "bench-selftest")]
    if bench_selftest::remote_selected() {
        spawner.spawn(bench_selftest::remote_rx().expect("remote_rx task not yet spawned"));
    }

    esp_println::println!(
        "s3-boot: tasks spawned board={} chip=esp32s3",
        board::BOARD_LOG_NAME,
    );
}
