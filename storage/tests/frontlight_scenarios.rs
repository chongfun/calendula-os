//! Real-FAT persistence and crash-recovery scenarios for `READER/LIGHTA.BIN` /
//! `READER/LIGHTB.BIN` driven through `StorageTask`.

mod support;

use app_core::{AutoWarmth, LibraryEvent, SavedLight, StorageCommand, SyncSession};
use support::{epub, Card, Device};

#[test]
fn store_frontlight_writes_light_files_without_touching_state_and_falls_back_on_torn_newer_generation(
) {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 2, 1));

    // 1. Fresh wake + StoreFrontlight generation 1 -> writes LIGHTA.BIN without STATEA/STATEB.
    let mut device = Device::wake(&card);
    for state_name in ["STATEA.BIN", "STATEB.BIN", "STATE.BIN"] {
        assert!(
            card.read(&format!("READER/{state_name}")).is_none(),
            "fresh boot must not create {state_name}"
        );
    }

    device.send(StorageCommand::StoreFrontlight(SavedLight {
        brightness: 25,
        warmth: 50,
        auto_warmth: AutoWarmth::OFF,
    }));
    device.settle();
    for state_name in ["STATEA.BIN", "STATEB.BIN", "STATE.BIN"] {
        assert!(
            card.read(&format!("READER/{state_name}")).is_none(),
            "StoreFrontlight must not create or touch {state_name}"
        );
    }
    assert!(card.read("READER/LIGHTA.BIN").is_some());
    assert!(card.read("READER/LIGHTB.BIN").is_none());

    // 2. Generation 2 -> writes LIGHTB.BIN without touching STATEA/B.
    device.send(StorageCommand::StoreFrontlight(SavedLight {
        brightness: 75,
        warmth: 100,
        auto_warmth: AutoWarmth::OFF,
    }));
    device.settle();
    assert!(card.read("READER/LIGHTB.BIN").is_some());
    for state_name in ["STATEA.BIN", "STATEB.BIN", "STATE.BIN"] {
        assert!(card.read(&format!("READER/{state_name}")).is_none());
    }
    drop(device);

    // Confirm wake restores generation 2 (75, 100).
    let device2 = Device::wake(&card);
    assert!(device2.saw(|ev| matches!(
        ev,
        LibraryEvent::FrontlightRestored(SavedLight {
            brightness: 75,
            warmth: 100,
            auto_warmth: AutoWarmth::OFF
        })
    )));
    drop(device2);

    // 3. Corrupt newer generation (LIGHTB.BIN) -> wake falls back to LIGHTA.BIN (25, 50).
    card.delete("READER/LIGHTB.BIN");
    card.put("READER/LIGHTB.BIN", &[0x5Au8; 16]);
    let device3 = Device::wake(&card);
    assert!(device3.saw(|ev| matches!(
        ev,
        LibraryEvent::FrontlightRestored(SavedLight {
            brightness: 25,
            warmth: 50,
            auto_warmth: AutoWarmth::OFF
        })
    )));
}

#[test]
fn failed_frontlight_write_retains_pending_refuses_sync_loan_suppresses_stale_restore_and_retries()
{
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 2, 1));

    // Seed generation 1 (10, 0) cleanly on card.
    let mut device = Device::wake(&card);
    device.send(StorageCommand::StoreFrontlight(SavedLight {
        brightness: 10,
        warmth: 0,
        auto_warmth: AutoWarmth::OFF,
    }));
    device.settle();
    device.sleep();

    // Wake and arm write failures when storing (50, 75).
    let mut device = Device::wake(&card);
    card.disk.refuse_next_writes(100);
    device.send(StorageCommand::StoreFrontlight(SavedLight {
        brightness: 50,
        warmth: 75,
        auto_warmth: AutoWarmth::OFF,
    }));
    device.run_queued();

    // Failed write must refuse LoanSyncMemory (does NOT call grant_sync_loan).
    device.send(StorageCommand::LoanSyncMemory);
    device.run_queued();
    assert_eq!(device.sync, SyncSession::Idle);

    // Late explicit restore request (if LoadCatalogCache / rescan probes card) while pending
    // must not overwrite the pending (50, 75) with stale (10, 0).
    let before_events = device.log.len();
    device.send(StorageCommand::LoadCatalogCache);
    device.run_queued();
    assert!(
        !device.log[before_events..].iter().any(|ev| matches!(
            ev,
            LibraryEvent::FrontlightRestored(SavedLight {
                brightness: 10,
                warmth: 0,
                auto_warmth: AutoWarmth::OFF
            })
        )),
        "pending unsaved frontlight must suppress stale card restore: {:?}",
        &device.log[before_events..]
    );

    // Touch-board sleep must refuse a still-failing light-only write even
    // when no reader position is owed. The same live task retains the pair.
    #[cfg(feature = "touch-ui")]
    {
        assert_eq!(
            device.power_pressed(),
            Some(app_core::storage_loop::SleepRefusal::ProgressUnwritten)
        );
        assert_eq!(
            device.power_pressed(),
            Some(app_core::storage_loop::SleepRefusal::ProgressUnwritten)
        );
    }

    // Lift write fault and flush on sleep -> pending (50, 75) lands cleanly.
    card.disk.refuse_next_writes(0);
    device.sleep();

    let woken = Device::wake(&card);
    assert!(woken.saw(|ev| matches!(
        ev,
        LibraryEvent::FrontlightRestored(SavedLight {
            brightness: 50,
            warmth: 75,
            auto_warmth: AutoWarmth::OFF
        })
    )));
}

#[test]
fn auto_warmth_settings_survive_a_wake_and_an_older_record_has_them_off() {
    let card = Card::blank();
    card.put("BOOKS/Alpha.epub", &epub("Alpha", 2, 1));
    let light = SavedLight {
        brightness: 50,
        warmth: 20,
        auto_warmth: AutoWarmth::OFF.with_on(true),
    };
    let mut device = Device::wake(&card);
    device.send(StorageCommand::StoreFrontlight(light));
    device.settle();
    // The same settings again leave the card alone.
    device.send(StorageCommand::StoreFrontlight(light));
    device.settle();
    assert!(card.read("READER/LIGHTB.BIN").is_none());
    drop(device);
    let device = Device::wake(&card);
    assert!(device.saw(|ev| *ev == LibraryEvent::FrontlightRestored(light)));
    drop(device);

    // Firmware without the setting writes zero in its byte.
    let older = SavedLight {
        auto_warmth: AutoWarmth::from_u8(0),
        ..light
    };
    let mut device = Device::wake(&card);
    device.send(StorageCommand::StoreFrontlight(older));
    device.settle();
    drop(device);
    let device = Device::wake(&card);
    assert!(device.saw(|ev| matches!(
        ev,
        LibraryEvent::FrontlightRestored(light) if !light.auto_warmth.is_on()
    )));
}
