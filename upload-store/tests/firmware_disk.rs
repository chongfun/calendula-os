//! The firmware slot against a real FAT filesystem, with the power cut before
//! every write.

mod slot_card;

use embedded_sdmmc::Mode;
use proto::ota::{self, CHIP_ID_ESP32C3, CHIP_ID_ESP32S3};
use sha2::{Digest, Sha256};
use slot_card::{new_card, open_dirs, open_mgr, CutMode, Dir};
use upload_store::firmware_slot::{self, FirmwareError, FirmwareUpload, Target};

const X3: Target = Target {
    chip_id: CHIP_ID_ESP32C3,
    identity: ota::IDENTITY_X3,
    trigger: "FWUPDX3.BIN",
    max_bytes: 0x64_0000,
};
const X4_PRO: Target = Target {
    chip_id: CHIP_ID_ESP32S3,
    identity: ota::IDENTITY_X4_PRO,
    trigger: "FWUPDX4P.BIN",
    max_bytes: 0x7e_0000,
};
const STICKY: Target = Target {
    chip_id: CHIP_ID_ESP32S3,
    identity: ota::IDENTITY_STICKY,
    trigger: "FWUPDSTK.BIN",
    max_bytes: 0x60_0000,
};
/// Every name the updaters look for, whichever board they run on.
const TRIGGERS: [&str; 4] = [
    "FWUPDATE.BIN",
    "FWUPDX3.BIN",
    "FWUPDX4P.BIN",
    "FWUPDSTK.BIN",
];

/// An app image of one segment, sealed the way esptool seals one.
fn image(chip: u16, name: &str, version: &str) -> Vec<u8> {
    const DATA: usize = 90_000;
    let mut out = vec![0u8; 24];
    out[0] = 0xE9;
    out[1] = 1;
    out[12..14].copy_from_slice(&chip.to_le_bytes());
    out[23] = 1;
    out.extend_from_slice(&0x3C00_0020u32.to_le_bytes());
    out.extend_from_slice(&(DATA as u32).to_le_bytes());
    out.extend((0..DATA).map(|at| at as u8));
    out[0x20..0x20 + 112].fill(0);
    out[0x30..0x30 + version.len()].copy_from_slice(version.as_bytes());
    out[0x50..0x50 + name.len()].copy_from_slice(name.as_bytes());
    let checksum = out[32..].iter().fold(0xEF, |sum, byte| sum ^ byte);
    out.resize((out.len() + 16) & !15, 0);
    *out.last_mut().unwrap() = checksum;
    out.extend_from_slice(&Sha256::digest(&out));
    out
}

fn ours() -> Vec<u8> {
    image(CHIP_ID_ESP32C3, ota::IDENTITY_X3, "0.12.3")
}

fn send(root: &Dir<'_>, bytes: &[u8], promised: u32) -> Result<(), FirmwareError> {
    let mut upload = FirmwareUpload::begin(root, promised, X3)?;
    for chunk in bytes.chunks(4096) {
        if let Err(error) = upload.write(chunk) {
            upload.abandon();
            return Err(error);
        }
    }
    upload.stage()
}

fn stage(root: &Dir<'_>, bytes: &[u8]) -> Result<(), FirmwareError> {
    send(root, bytes, bytes.len() as u32)
}

fn read(dir: &Dir<'_>, name: &str) -> Option<Vec<u8>> {
    let file = dir.open_file_in_dir(name, Mode::ReadOnly).ok()?;
    let mut out = vec![0; file.length() as usize];
    let mut done = 0;
    while done < out.len() {
        done += file.read(&mut out[done..]).expect("read");
    }
    Some(out)
}

fn staged(root: &Dir<'_>) -> Option<Vec<u8>> {
    read(&root.open_dir("READER").ok()?, "FIRMWARE.TMP")
}

fn waiting_for_the_updater(root: &Dir<'_>) -> Vec<&'static str> {
    TRIGGERS
        .into_iter()
        .filter(|name| root.find_directory_entry(*name).is_ok())
        .collect()
}

#[test]
fn an_image_waits_out_of_the_updaters_sight_until_it_is_armed() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    assert_eq!(firmware_slot::arm(&root, X3), Err(FirmwareError::Card));

    stage(&root, &ours()).expect("stage");
    assert_eq!(staged(&root), Some(ours()));
    assert_eq!(waiting_for_the_updater(&root), [""; 0]);
    assert_eq!(firmware_slot::staged_version(&root, X3), Some([0, 12, 3]));

    firmware_slot::arm(&root, X3).expect("arm");
    assert_eq!(staged(&root), None);
    assert_eq!(waiting_for_the_updater(&root), [X3.trigger]);
    assert_eq!(read(&root, X3.trigger), Some(ours()));
}

#[test]
fn a_declined_image_is_dropped() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    firmware_slot::discard(&root, X3).expect("nothing to drop");
    stage(&root, &ours()).expect("stage");
    firmware_slot::discard(&root, X3).expect("discard");
    assert_eq!(staged(&root), None);
    assert_eq!(waiting_for_the_updater(&root), [""; 0]);
}

#[test]
fn a_wrong_or_damaged_image_is_refused() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    let good = ours();
    let mut flipped = good.clone();
    flipped[60_000] ^= 1;
    let mut longer = good.clone();
    longer.push(0);
    let mut no_hash = good[..good.len() - 32].to_vec();
    no_hash[23] = 0;
    let other = |chip, name| image(chip, name, "0.12.3");
    use FirmwareError::*;
    let refused = [
        (
            stage(&root, &other(CHIP_ID_ESP32S3, ota::IDENTITY_X3)),
            WrongReader,
        ),
        (
            stage(&root, &other(CHIP_ID_ESP32C3, ota::IDENTITY_X4)),
            WrongReader,
        ),
        (
            stage(&root, &other(CHIP_ID_ESP32S3, ota::IDENTITY_X4_PRO)),
            WrongReader,
        ),
        (
            stage(&root, &other(CHIP_ID_ESP32C3, "CalendulaOS X3 u1")),
            WrongReader,
        ),
        (
            stage(&root, &other(CHIP_ID_ESP32C3, "arduino-lib-builder")),
            NotFirmware,
        ),
        (stage(&root, &no_hash), NotFirmware),
        (stage(&root, b"PK\x03\x04 a book by mistake"), NotFirmware),
        (stage(&root, b""), NotFirmware),
        (stage(&root, &good[..good.len() / 2]), Damaged),
        (
            send(&root, &good[..good.len() / 2], good.len() as u32),
            Damaged,
        ),
        (stage(&root, &longer), Damaged),
        (stage(&root, &flipped), Damaged),
        (send(&root, &good, X3.max_bytes + 1), TooLarge),
    ];
    for (at, (outcome, why)) in refused.into_iter().enumerate() {
        assert_eq!(outcome, Err(why), "case {at}");
    }
    assert_eq!(staged(&root), None);
    assert_eq!(waiting_for_the_updater(&root), [""; 0]);
}

#[test]
fn upload_limit_follows_the_target_slot_size() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    for target in [X3, X4_PRO, STICKY] {
        let upload = FirmwareUpload::begin(&root, target.max_bytes, target)
            .expect("exact slot size accepted");
        upload.abandon();
        assert!(matches!(
            FirmwareUpload::begin(&root, target.max_bytes + 1, target),
            Err(FirmwareError::TooLarge)
        ));
    }
    // `stage` enforces `target.max_bytes` even if `begin` was given a smaller limit.
    let good = ours();
    let tight = Target {
        max_bytes: good.len() as u32 - 1,
        ..X3
    };
    let mut upload = FirmwareUpload::begin(&root, tight.max_bytes, tight).expect("begin");
    for chunk in good.chunks(4096) {
        upload.write(chunk).expect("write");
    }
    assert_eq!(upload.stage(), Err(FirmwareError::Damaged));
    assert_eq!(staged(&root), None);
}

/// Whichever write the power cut stops, the updater finds nothing or the whole
/// image, and deleting the trigger afterwards takes no other file's clusters.
#[test]
fn arming_survives_a_cut_at_every_write() {
    arm_with_cuts(CutMode::BeforeWrite);
}

/// The same when the last write lands and the card reports it as failed.
#[test]
fn arming_survives_a_write_that_lands_and_reports_failure() {
    arm_with_cuts(CutMode::AfterWrite);
}

fn arm_with_cuts(mode: CutMode) {
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        stage(&root, &ours()).expect("stage");
        disk.image()
    };
    let (mut waiting, mut armed, mut uncertain) = (0, 0, 0);
    for cut in 1.. {
        let disk = new_card();
        disk.restore(&start);
        disk.cut_writes_from_mode(Some(cut), mode);
        let arm_outcome = {
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            firmware_slot::arm(&root, X3)
        };
        let finished = disk.writes_seen() < cut;
        disk.cut_writes_from(None);

        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        // The updater's order: settle, install, delete.
        let has_trigger = firmware_slot::settle(&root, X3.trigger).expect("settle");
        match arm_outcome {
            Ok(()) => assert!(has_trigger, "Ok must leave trigger (cut at {cut})"),
            Err(FirmwareError::Card) => {
                assert!(
                    !has_trigger,
                    "Card must not leave trigger (cut at {cut}, mode {mode:?})"
                );
            }
            Err(FirmwareError::ArmUncertain) => {
                uncertain += 1;
            }
            Err(other) => panic!("unexpected arm error {other:?} (cut at {cut})"),
        }
        if has_trigger {
            assert_eq!(read(&root, X3.trigger), Some(ours()), "cut at {cut}");
            assert_eq!(staged(&root), None, "cut at {cut}");
            upload_store::reclaim::settle(&root).expect("reclaim");
            upload_store::reclaim::reclaim_entry(
                &root,
                None,
                upload_store::reclaim::Place::Root,
                X3.trigger,
            )
            .expect("remove trigger");
            armed += 1;
        } else {
            assert_eq!(staged(&root), Some(ours()), "cut at {cut}");
            waiting += 1;
        }
        let next = image(CHIP_ID_ESP32C3, ota::IDENTITY_X3, "0.13.0");
        stage(&root, &next).unwrap_or_else(|why| panic!("{why:?} after a cut at {cut}"));
        assert_eq!(staged(&root), Some(next), "after a cut at {cut}");
        if finished {
            break;
        }
    }
    assert!(
        waiting > 0 && armed > 1 && uncertain > 0,
        "{waiting} waiting, {armed} armed, {uncertain} uncertain ({mode:?})"
    );
}

#[test]
fn arm_reports_uncertain_when_rollback_cannot_read_trigger() {
    let disk = new_card();
    let baseline = {
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        stage(&root, &ours()).expect("stage");
        assert_eq!(read(&root, X3.trigger), None);
        disk.image()
    };
    disk.restore(&baseline);
    // On a staged-only card with no pending reclaim journal, `arm` performs no
    // writes before `move_file_in_dir`. Cut write #1 and fail reads only after
    // that write cut fires, so `ArmUncertain` can only come from the rollback
    // lookup in `confirm_trigger_absent`.
    let outcome = {
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        disk.cut_writes_from_mode(Some(1), CutMode::BeforeWrite);
        disk.fail_reads_after_write_cut(true);
        firmware_slot::arm(&root, X3)
    };
    let writes_seen = disk.writes_seen();
    disk.cut_writes_from(None);
    disk.fail_reads_after_write_cut(false);

    assert_eq!(
        writes_seen, 1,
        "expected exactly the failed move write (no pre-move writes or rollback unlink)"
    );
    assert_eq!(
        outcome,
        Err(FirmwareError::ArmUncertain),
        "expected ArmUncertain when the rollback lookup cannot read the trigger"
    );
    let mgr = open_mgr(disk.clone());
    let (root, _books) = open_dirs(&mgr);
    assert_eq!(read(&root, X3.trigger), None);
    assert_eq!(staged(&root), Some(ours()));
}

#[test]
fn arm_reports_uncertain_on_read_failures_with_existing_trigger() {
    let first = ours();
    let next = image(CHIP_ID_ESP32C3, ota::IDENTITY_X3, "0.13.0");

    // 1. Both an existing trigger (A) and a staged image (B) are on disk.
    let with_trigger = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        stage(&root, &first).expect("stage first");
        firmware_slot::arm(&root, X3).expect("arm first");
        stage(&root, &next).expect("stage next");
        assert_eq!(read(&root, X3.trigger), Some(first.clone()));
        assert_eq!(staged(&root), Some(next.clone()));
        disk.image()
    };

    let (mut ok, mut uncertain_with_trigger, mut uncertain_without) = (0, 0, 0);
    for read_cut in 1.. {
        let disk = new_card();
        disk.restore(&with_trigger);
        let outcome = {
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            disk.cut_reads_from(Some(read_cut));
            firmware_slot::arm(&root, X3)
        };
        let finished = disk.reads_seen() < read_cut;
        disk.cut_reads_from(None);

        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        let has_trigger = firmware_slot::settle(&root, X3.trigger).expect("settle");
        match outcome {
            Ok(()) => {
                assert!(has_trigger, "Ok must leave trigger (read_cut {read_cut})");
                assert_eq!(read(&root, X3.trigger), Some(next.clone()));
                ok += 1;
            }
            Err(FirmwareError::Card | FirmwareError::Busy) => {
                assert!(
                    !has_trigger,
                    "{outcome:?} must not leave trigger (read_cut {read_cut})"
                );
            }
            Err(FirmwareError::ArmUncertain) => {
                if has_trigger {
                    uncertain_with_trigger += 1;
                } else {
                    uncertain_without += 1;
                }
            }
            Err(other) => panic!("unexpected arm error {other:?} (read_cut {read_cut})"),
        }
        if finished {
            break;
        }
    }
    assert!(
        ok > 0 && uncertain_with_trigger > 0,
        "{ok} ok, {uncertain_with_trigger} uncertain with trigger, {uncertain_without} uncertain without"
    );

    // 2. Only a staged image is on disk (no existing trigger).
    let staged_only = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        stage(&root, &next).expect("stage next");
        assert_eq!(read(&root, X3.trigger), None);
        disk.image()
    };

    let (mut ok, mut uncertain) = (0, 0);
    for read_cut in 1.. {
        let disk = new_card();
        disk.restore(&staged_only);
        let outcome = {
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            disk.cut_reads_from(Some(read_cut));
            firmware_slot::arm(&root, X3)
        };
        let finished = disk.reads_seen() < read_cut;
        disk.cut_reads_from(None);

        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        let has_trigger = firmware_slot::settle(&root, X3.trigger).expect("settle");
        match outcome {
            Ok(()) => {
                assert!(has_trigger, "Ok must leave trigger (read_cut {read_cut})");
                ok += 1;
            }
            Err(FirmwareError::Card | FirmwareError::Busy) => {
                assert!(
                    !has_trigger,
                    "{outcome:?} must not leave trigger (read_cut {read_cut})"
                );
            }
            Err(FirmwareError::ArmUncertain) => {
                uncertain += 1;
            }
            Err(other) => panic!("unexpected arm error {other:?} (read_cut {read_cut})"),
        }
        if finished {
            break;
        }
    }
    assert!(ok > 0 && uncertain > 0, "{ok} ok, {uncertain} uncertain");
}
