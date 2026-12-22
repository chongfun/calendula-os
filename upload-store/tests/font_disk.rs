//! The custom font slot against a real FAT filesystem, with the power cut
//! before every write.

mod slot_card;

use embedded_sdmmc::Mode;
use proto::font_pack::{FontPackHasher, FONT_PACK_CODEPOINT_COUNT, FONT_PACK_MAGIC};
use slot_card::{new_card, open_dirs, open_mgr, CutMode, Dir};
use upload_store::font_slot::{self, FontError, FontUpload, InstallStatus, MAX_FONT_PACK_BYTES};

/// A pack with one empty face, padded to span several clusters.
fn pack(name: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0x33; len];
    out[..64 + 64].fill(0);
    out[..4].copy_from_slice(FONT_PACK_MAGIC);
    let name_at = 128u32;
    let data_at = name_at + name.len() as u32;
    for (at, value) in [
        (4, 1u16),
        (6, 64),
        (20, 1),
        (22, FONT_PACK_CODEPOINT_COUNT),
        (24, name.len() as u16),
    ] {
        out[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    for (at, value) in [
        (8, len as u32),
        (28, 64),
        (32, 128),
        (36, name_at),
        (40, data_at),
    ] {
        out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    out[128..data_at as usize].copy_from_slice(name.as_bytes());
    let mut hasher = FontPackHasher::default();
    hasher.update(&out);
    out[12..20].copy_from_slice(&hasher.finish().to_le_bytes());
    out
}

fn upload(root: &Dir<'_>, bytes: &[u8], promised: u32) -> Result<InstallStatus, FontError> {
    let mut upload = FontUpload::begin(root, promised)?;
    for chunk in bytes.chunks(4096) {
        if let Err(error) = upload.write(chunk) {
            upload.abandon();
            return Err(error);
        }
    }
    upload.install(root)
}

fn install(root: &Dir<'_>, bytes: &[u8]) -> Result<InstallStatus, FontError> {
    upload(root, bytes, bytes.len() as u32)
}

fn listing(root: &Dir<'_>) -> String {
    let mut out = [0; 128];
    let piece = font_slot::read_listing(root, &mut out).expect("listing");
    assert_eq!(piece.len as u32, piece.total);
    String::from_utf8(out[..piece.len].to_vec()).expect("text")
}

fn installed(root: &Dir<'_>) -> Option<Vec<u8>> {
    let fonts = root.open_dir("READER").ok()?.open_dir("FONTS").ok()?;
    let file = fonts.open_file_in_dir("CUSTOM.FNT", Mode::ReadOnly).ok()?;
    let mut out = vec![0; file.length() as usize];
    let mut done = 0;
    while done < out.len() {
        done += file.read(&mut out[done..]).expect("read");
    }
    Some(out)
}

fn names(root: &Dir<'_>) -> Vec<String> {
    let mut names = Vec::new();
    root.open_dir("READER")
        .and_then(|reader| reader.open_dir("FONTS"))
        .expect("fonts")
        .iterate_dir(|entry| {
            if !entry.attributes.is_directory() {
                names.push(entry.name.to_string());
            }
            core::ops::ControlFlow::Continue(())
        })
        .expect("iterate");
    names
}

const LEN: usize = 40 * 1024;

#[test]
fn a_pack_is_installed_listed_replaced_and_removed() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    assert_eq!(listing(&root), "");
    font_slot::remove(&root).expect("nothing to remove");

    let first = pack("Gentium", LEN);
    assert_eq!(install(&root, &first), Ok(InstallStatus::Installed));
    assert_eq!(installed(&root), Some(first));
    assert_eq!(listing(&root), format!("{LEN}|Gentium"));

    let second = pack("Vollkorn", LEN + 700);
    assert_eq!(install(&root, &second), Ok(InstallStatus::Installed));
    assert_eq!(installed(&root), Some(second));
    assert_eq!(names(&root), ["CUSTOM.FNT"]);

    font_slot::remove(&root).expect("remove");
    assert_eq!(installed(&root), None);
    assert_eq!(listing(&root), "");
}

#[test]
fn a_bad_pack_is_refused_and_the_installed_one_stays() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    let good = pack("Gentium", LEN);
    install(&root, &good).expect("install");

    let mut flipped = pack("Vollkorn", LEN);
    flipped[LEN - 1] ^= 1;
    let mut longer = pack("Vollkorn", LEN);
    longer.push(0);
    let whole = pack("Vollkorn", LEN);
    let refused = [
        (
            upload(&root, &whole[..LEN / 2], LEN as u32),
            FontError::NotAPack,
        ),
        (install(&root, &whole[..LEN / 2]), FontError::NotAPack),
        (install(&root, &longer), FontError::NotAPack),
        (install(&root, &flipped), FontError::NotAPack),
        (install(&root, b"PK"), FontError::NotAPack),
        (install(&root, b""), FontError::NotAPack),
        (
            upload(&root, &whole, MAX_FONT_PACK_BYTES + 1),
            FontError::TooLarge,
        ),
    ];
    for (at, (outcome, why)) in refused.into_iter().enumerate() {
        assert_eq!(outcome, Err(why), "case {at}");
    }
    let mut dropped = FontUpload::begin(&root, LEN as u32).expect("begin");
    dropped.write(&whole[..4096]).expect("write");
    dropped.abandon();

    assert_eq!(installed(&root), Some(good));
    assert_eq!(names(&root), ["CUSTOM.FNT"]);
}

/// Whatever write the power goes at (before the write lands, or after it
/// lands while reporting failure), the next start finds one whole font: the
/// old one, or the new one.
#[test]
fn a_replacement_survives_a_cut_at_every_write() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        disk.image()
    };

    for mode in [CutMode::BeforeWrite, CutMode::AfterWrite] {
        let mut olds = 0;
        let mut news = 0;
        let mut pending = 0;
        let mut card_errors = 0;
        for cut in 1.. {
            let disk = new_card();
            disk.restore(&start);
            disk.cut_writes_from_mode(Some(cut), mode);
            let outcome = {
                let mgr = open_mgr(disk.clone());
                let (root, _books) = open_dirs(&mgr);
                install(&root, &new)
            };
            match outcome {
                Ok(InstallStatus::Pending) => pending += 1,
                Ok(InstallStatus::Installed) => {}
                Err(FontError::Card) => card_errors += 1,
                Err(other) => panic!("unexpected outcome at {mode:?} cut {cut}: {other:?}"),
            }
            let finished = disk.writes_seen() < cut;
            disk.cut_writes_from(None);

            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            font_slot::settle(&root).expect("settle");
            let found =
                installed(&root).unwrap_or_else(|| panic!("no font after a {mode:?} cut at {cut}"));
            if found == old {
                olds += 1;
            } else {
                assert!(found == new, "a mixed font after a {mode:?} cut at {cut}");
                news += 1;
            }
            // The slot is still usable, and what was left behind is not in it.
            assert_eq!(
                install(&root, &old),
                Ok(InstallStatus::Installed),
                "after a {mode:?} cut at {cut}"
            );
            assert_eq!(
                installed(&root).as_ref(),
                Some(&old),
                "after a {mode:?} cut at {cut}"
            );
            assert_eq!(
                names(&root),
                ["CUSTOM.FNT"],
                "after a {mode:?} cut at {cut}"
            );
            if finished {
                break;
            }
        }
        assert!(olds > 0 && news > 1, "{mode:?}: {olds} old, {news} new");
        assert!(
            pending > 0,
            "{mode:?}: expected at least one pending install"
        );
        assert!(
            card_errors > 0,
            "{mode:?}: expected at least one Card error"
        );
    }
}

/// Once `CUSTOM.TMP -> CUSTOM.NEW` has committed, a failure in the final
/// `settle` reports `Pending` rather than `Card` and finishes on next settle.
#[test]
fn install_reports_pending_when_settle_fails_after_ready() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        disk.image()
    };

    let mut saw_pending = false;
    for cut in 1.. {
        let disk = new_card();
        disk.restore(&start);
        disk.cut_writes_from(Some(cut));
        let outcome = {
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            install(&root, &new)
        };
        let finished = disk.writes_seen() < cut;
        disk.cut_writes_from(None);
        if outcome == Ok(InstallStatus::Pending) {
            saw_pending = true;
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            assert!(
                names(&root).iter().any(|name| name == "CUSTOM.NEW"),
                "pending install must leave CUSTOM.NEW on disk"
            );
            font_slot::settle(&root).expect("settle");
            assert_eq!(installed(&root).as_ref(), Some(&new));
            assert_eq!(names(&root), ["CUSTOM.FNT"]);
            break;
        }
        if finished {
            break;
        }
    }
    assert!(saw_pending, "never observed InstallStatus::Pending");
}

/// A second power cut during recovery (`font_slot::settle`) still converges to
/// the new whole font and a usable slot.
#[test]
fn interrupted_recovery_still_finishes_cleanly() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let pending_image = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        let fonts = root
            .open_dir("READER")
            .expect("READER")
            .open_dir("FONTS")
            .expect("FONTS");
        let file = fonts
            .open_file_in_dir("CUSTOM.NEW", Mode::ReadWriteCreate)
            .expect("create CUSTOM.NEW");
        file.write(&new).expect("write CUSTOM.NEW");
        file.close().expect("close CUSTOM.NEW");
        disk.image()
    };

    for mode in [CutMode::BeforeWrite, CutMode::AfterWrite] {
        let mut saw_failure = false;
        for cut in 1.. {
            let disk = new_card();
            disk.restore(&pending_image);
            disk.cut_writes_from_mode(Some(cut), mode);
            let outcome = {
                let mgr = open_mgr(disk.clone());
                let (root, _books) = open_dirs(&mgr);
                font_slot::settle(&root)
            };
            let finished = disk.writes_seen() < cut;
            disk.cut_writes_from(None);
            if outcome.is_err() {
                saw_failure = true;
            }

            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            font_slot::settle(&root).expect("recovery settle");
            assert_eq!(
                installed(&root).as_ref(),
                Some(&new),
                "{mode:?} recovery cut at {cut}"
            );
            assert_eq!(
                names(&root),
                ["CUSTOM.FNT"],
                "{mode:?} recovery cut at {cut}"
            );
            assert_eq!(
                install(&root, &old),
                Ok(InstallStatus::Installed),
                "{mode:?} recovery cut at {cut}"
            );
            if finished {
                break;
            }
        }
        assert!(saw_failure, "{mode:?}: expected at least one failed settle");
    }
}

#[test]
fn sub_header_upload_is_refused_without_touching_card() {
    let disk = new_card();
    let mgr = open_mgr(disk.clone());
    let (root, _books) = open_dirs(&mgr);
    disk.cut_writes_from(None);
    for len in [0, proto::font_pack::FONT_PACK_HEADER_BYTES as u32 - 1] {
        assert_eq!(
            FontUpload::begin(&root, len).err(),
            Some(FontError::NotAPack)
        );
    }
    assert_eq!(disk.writes_seen(), 0);
}

#[test]
fn settle_refuses_while_reclaim_journal_is_unsettled() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let disk = new_card();
    let mgr = open_mgr(disk.clone());
    let (root, _books) = open_dirs(&mgr);
    assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));

    // Write a two-slot unreadable RECLAIM.JNL under /READER so
    // `reclaim::settle` refuses recovery rather than treating it as an
    // interrupted bootstrap.
    let reader = root.open_dir("READER").expect("READER");
    let jnl = reader
        .open_file_in_dir(upload_store::reclaim::JOURNAL_FILE, Mode::ReadWriteCreate)
        .expect("create RECLAIM.JNL");
    jnl.write(&[0xEE; upload_store::reclaim::JOURNAL_BYTES])
        .expect("write RECLAIM.JNL");
    jnl.close().expect("close RECLAIM.JNL");

    // Fast path: with no CUSTOM.NEW present, settle does not touch RECLAIM.JNL.
    assert_eq!(font_slot::settle(&root), Ok(()));

    // Stage CUSTOM.NEW directly to simulate an interrupted swap.
    let fonts = reader.open_dir("FONTS").expect("FONTS");
    let ready = fonts
        .open_file_in_dir("CUSTOM.NEW", Mode::ReadWriteCreate)
        .expect("create CUSTOM.NEW");
    ready.write(&new).expect("write CUSTOM.NEW");
    ready.close().expect("close CUSTOM.NEW");

    assert_eq!(font_slot::settle(&root), Err(FontError::Busy));
    assert!(names(&root).iter().any(|name| name == "CUSTOM.NEW"));
    assert_eq!(installed(&root).as_ref(), Some(&old));
    let mut buf = [0; 128];
    assert!(font_slot::read_listing(&root, &mut buf).is_none());
}

#[test]
fn install_reports_card_error_on_verification_read_failure() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        disk.image()
    };

    let mut saw_card_error = false;
    for cut in 1.. {
        let disk = new_card();
        disk.restore(&start);
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        let mut upload = FontUpload::begin(&root, new.len() as u32).expect("begin");
        for chunk in new.chunks(4096) {
            upload.write(chunk).expect("write");
        }
        disk.cut_reads_from(Some(cut));
        let outcome = upload.install(&root);
        let finished = disk.reads_seen() < cut;
        disk.cut_reads_from(None);
        match outcome {
            Err(FontError::Card) => saw_card_error = true,
            Err(other) => panic!("expected FontError::Card at read cut {cut}, got {other:?}"),
            Ok(InstallStatus::Installed) => assert!(finished, "expected fault at cut {cut}"),
            Ok(InstallStatus::Pending) => {
                // Read fault hit during final settle after CUSTOM.NEW committed.
                font_slot::settle(&root).expect("settle");
            }
        }
        if finished {
            break;
        }
    }
    assert!(
        saw_card_error,
        "never observed FontError::Card on read fault"
    );
}

#[test]
fn listing_returns_none_on_card_read_error_but_lists_corrupt_file() {
    let old = pack("Gentium", LEN);
    let disk = new_card();
    let mgr = open_mgr(disk.clone());
    let (root, _books) = open_dirs(&mgr);
    assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));

    let mut saw_none = false;
    let mut out = [0; 128];
    for cut in 1.. {
        disk.cut_reads_from(Some(cut));
        let result = font_slot::read_listing(&root, &mut out);
        let finished = disk.reads_seen() < cut;
        disk.cut_reads_from(None);
        match result {
            None => saw_none = true,
            Some(piece) => {
                let text = core::str::from_utf8(&out[..piece.len]).expect("utf8");
                assert_eq!(
                    text,
                    format!("{LEN}|Gentium"),
                    "read fault at {cut} must not mislabel valid font"
                );
            }
        }
        if finished {
            break;
        }
    }
    assert!(saw_none, "never observed None on read fault");

    // A genuinely corrupt/unusable file is still listed with an empty name so
    // the browser offers removal.
    let corrupt = b"not a pack";
    let fonts = root
        .open_dir("READER")
        .expect("READER")
        .open_dir("FONTS")
        .expect("FONTS");
    fonts
        .unlink_entry_in_dir("CUSTOM.FNT")
        .expect("unlink CUSTOM.FNT");
    let file = fonts
        .open_file_in_dir("CUSTOM.FNT", Mode::ReadWriteCreate)
        .expect("create corrupt CUSTOM.FNT");
    file.write(corrupt).expect("write corrupt");
    file.close().expect("close corrupt");
    assert_eq!(listing(&root), format!("{}|", corrupt.len()));
}

/// If `move_file_in_dir(SCRATCH, READY)` reports an error after `CUSTOM.NEW`
/// actually landed on disk, `install` reports `Pending` rather than `Card`.
#[test]
fn ambiguous_ready_move_reports_pending_when_ready_exists() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        disk.image()
    };

    for cut in 1.. {
        let disk = new_card();
        disk.restore(&start);
        disk.cut_writes_from_mode(Some(cut), CutMode::AfterWrite);
        let outcome = {
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            install(&root, &new)
        };
        let finished = disk.writes_seen() < cut;
        disk.cut_writes_from(None);

        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        let ready_exists = names(&root).iter().any(|name| name == "CUSTOM.NEW");
        if ready_exists {
            assert_eq!(
                outcome,
                Ok(InstallStatus::Pending),
                "cut {cut} left CUSTOM.NEW on disk but reported {outcome:?}"
            );
        }
        font_slot::settle(&root).expect("settle");
        if finished {
            break;
        }
    }
}

/// Once `delete_entry_in_dir` unlinks `CUSTOM.FNT`, a later write error while
/// freeing clusters must still report `Ok(())` so callers record the delete
/// token and do not claim an already-removed font is still present.
#[test]
fn remove_reports_ok_once_entry_is_unlinked() {
    let old = pack("Gentium", LEN);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        disk.image()
    };

    for mode in [CutMode::BeforeWrite, CutMode::AfterWrite] {
        let mut saw_pre_unlink_err = false;
        let mut saw_post_unlink_ok = false;
        for cut in 1.. {
            let disk = new_card();
            disk.restore(&start);
            disk.cut_writes_from_mode(Some(cut), mode);
            let outcome = {
                let mgr = open_mgr(disk.clone());
                let (root, _books) = open_dirs(&mgr);
                font_slot::remove(&root)
            };
            let finished = disk.writes_seen() < cut;
            disk.cut_writes_from(None);

            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            match installed(&root) {
                None => {
                    assert_eq!(
                        outcome,
                        Ok(()),
                        "{mode:?} cut {cut} unlinked CUSTOM.FNT but reported {outcome:?}"
                    );
                    if !finished {
                        saw_post_unlink_ok = true;
                    }
                }
                Some(found) => {
                    assert_eq!(found, old, "{mode:?} cut {cut}");
                    assert_eq!(
                        outcome,
                        Err(FontError::Card),
                        "{mode:?} cut {cut} kept CUSTOM.FNT but reported {outcome:?}"
                    );
                    saw_pre_unlink_err = true;
                }
            }
            if finished {
                break;
            }
        }
        assert!(saw_post_unlink_ok, "{mode:?}: expected post-unlink Ok(())");
        if mode == CutMode::BeforeWrite {
            assert!(
                saw_pre_unlink_err,
                "{mode:?}: expected pre-unlink Err(Card)"
            );
        }
    }
}
