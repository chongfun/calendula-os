//! Several SD font packs on one card. The card lists them by file name,
//! the reader's typeface names one by its place in that list, and the
//! saved state names it by the identity in its header, so the choice
//! survives the list moving and falls back when the pack is gone.

mod support;

use app_core::{AppView, Button, LibraryEvent};
use display::font::{FontFamily, TypeSettings};
use proto::font_pack::{
    FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_HEADER_BYTES, FONT_PACK_MAGIC, FONT_PACK_VERSION,
};
use support::{epub_with_body, epub_with_files, kerned_prose, literata_pack, Card, Device};

const BOOK: &str = "Packs.epub";
/// The pack that breaks lines as the built-in Literata does.
const KERNED: u64 = 0x4B45_524E_4544_0001;
/// The same faces without their kerning pairs, so lines break elsewhere.
const BARE: u64 = 0x4B45_524E_4544_0002;

/// A pack that is only a header, one empty face and a name: enough to be
/// listed and named.
fn tiny_pack(name: &str, identity: u64) -> Vec<u8> {
    let face_table = FONT_PACK_HEADER_BYTES;
    let name_offset = face_table + FONT_PACK_FACE_RECORD_BYTES;
    let total = name_offset + name.len();
    let mut out = vec![0u8; total];
    out[0..4].copy_from_slice(FONT_PACK_MAGIC);
    out[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    out[8..12].copy_from_slice(&(total as u32).to_le_bytes());
    out[12..20].copy_from_slice(&identity.to_le_bytes());
    out[20..22].copy_from_slice(&1u16.to_le_bytes());
    out[24..26].copy_from_slice(&(name.len() as u16).to_le_bytes());
    out[28..32].copy_from_slice(&(face_table as u32).to_le_bytes());
    out[32..36].copy_from_slice(&(name_offset as u32).to_le_bytes());
    out[36..40].copy_from_slice(&(name_offset as u32).to_le_bytes());
    out[40..44].copy_from_slice(&(total as u32).to_le_bytes());
    out[name_offset..].copy_from_slice(name.as_bytes());
    out
}

/// A card with the book and these files in the fonts folder.
fn card_with(files: &[(&str, Vec<u8>)]) -> Card {
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Packs", &kerned_prose(), 17),
    );
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    for (name, bytes) in files {
        card.put_short(&format!("READER/FONTS/{name}"), bytes);
    }
    card
}

/// The bare pack first and the kerned one second, by file name.
fn two_packs() -> Card {
    card_with(&[
        ("BRAVO.FNT", literata_pack("Kerned Pack", KERNED, true)),
        ("ALPHA.FNT", literata_pack("Bare Pack", BARE, false)),
    ])
}

fn listed(device: &Device) -> Vec<(String, u64)> {
    (0..device.store.font_pack_count())
        .map(|pack| {
            (
                device.store.font_pack_file(pack).unwrap_or("").to_string(),
                device.store.font_pack_identity(pack),
            )
        })
        .collect()
}

/// Open the book from the library in the typeface the app holds.
fn open_book(device: &mut Device) {
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
}

/// A device reading the book in the pack at `pack`.
fn reading_in(card: &Card, pack: u8) -> Device {
    let mut device = Device::wake(card);
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = pack;
    open_book(&mut device);
    assert_eq!(device.store.type_settings().family, FontFamily::Custom);
    assert_eq!(device.store.type_settings().pack, pack);
    assert!(device.store.custom_font_available(), "the faces are read");
    device
}

/// The blocks of the page the app is showing.
fn page_blocks(device: &Device) -> std::ops::Range<usize> {
    let store = &*device.store;
    assert!(store.holds_global_page(device.app.page));
    let page = store.local_page_for_global(device.app.page);
    let end = if page + 1 < store.page_count() {
        store.page_first_block(page + 1)
    } else {
        store.block_count()
    };
    store.page_first_block(page)..end
}

/// The lines of the page the app is showing.
fn lines(device: &Device) -> Vec<String> {
    use ui::reading::ReadingBlocks;
    page_blocks(device)
        .map(|block| device.store.block_text(block).to_string())
        .collect()
}

/// The first pages of the book as `device` paginates them.
fn pages(device: &mut Device) -> Vec<Vec<String>> {
    (0..6)
        .map(|_| {
            let page = lines(device);
            device.turn(1);
            page
        })
        .collect()
}

fn name_of(device: &mut Device, pack: u8) -> String {
    storage::book_build::load_font_pack_name(
        &mut device.card,
        &mut device.store,
        &mut device.metrics,
        pack,
    );
    device.store.font_pack_name(pack).to_string()
}

#[test]
fn the_card_lists_its_packs_by_file_name_from_their_headers() {
    let mut torn = tiny_pack("Torn", 9);
    torn.truncate(torn.len() - 1);
    let card = card_with(&[
        ("ZEBRA.FNT", tiny_pack("Zebra Serif", 3)),
        ("CUSTOM.FNT", tiny_pack("Custom Sans", 2)),
        ("ALPHA.FNT", tiny_pack("Alpha Slab", 1)),
        // What a Mac leaves beside each file it copies.
        ("_ALPHA~1.FNT", b"Mac OS X        ".to_vec()),
        ("NOTES.TXT", b"not a pack".to_vec()),
        ("TORN.FNT", torn),
        ("NOBODY.FNT", tiny_pack("No identity", 0)),
        // A second copy of a pack is the pack it copies.
        ("COPY.FNT", tiny_pack("Alpha Slab", 1)),
    ]);
    let mut device = Device::wake(&card);
    assert_eq!(
        listed(&device),
        [
            ("ALPHA.FNT".to_string(), 1),
            ("CUSTOM.FNT".to_string(), 2),
            ("ZEBRA.FNT".to_string(), 3),
        ]
    );
    assert!(device.saw(|event| matches!(event, LibraryEvent::CustomFont { count: 3, .. })));
    assert!(device.app.custom_font_available);
    assert_eq!(device.app.font_packs(), 3);
    // One name is kept, read when a view shows it.
    assert_eq!(device.store.font_pack_name(2), "");
    assert_eq!(name_of(&mut device, 2), "Zebra Serif");
    assert_eq!(name_of(&mut device, 0), "Alpha Slab");
    assert_eq!(device.store.font_pack_name(2), "");
}

#[test]
fn stray_files_do_not_hide_packs_and_the_list_stops_at_eight() {
    let mut files = Vec::new();
    // Forty files that are not packs sort ahead of every pack.
    for stray in 0..40 {
        files.push((format!("0JUNK{stray:02}.FNT"), b"junk".to_vec()));
    }
    for pack in 0..10u64 {
        files.push((
            format!("PACK{pack:02}.FNT"),
            tiny_pack(&format!("Pack {pack}"), 100 + pack),
        ));
    }
    let files: Vec<(&str, Vec<u8>)> = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.clone()))
        .collect();
    let device = Device::wake(&card_with(&files));
    let expected: Vec<(String, u64)> = (0..8u64)
        .map(|pack| (format!("PACK{pack:02}.FNT"), 100 + pack))
        .collect();
    assert_eq!(listed(&device), expected);
    assert_eq!(device.app.font_packs(), 8);
}

#[test]
fn each_pack_sets_the_book_with_its_own_faces() {
    let card = two_packs();
    let mut built_in = Device::wake(&card);
    open_book(&mut built_in);
    let built_in = pages(&mut built_in);

    let mut kerned = reading_in(&card, 1);
    assert_eq!(kerned.store.custom_font_file(), Some("BRAVO.FNT"));
    assert_eq!(name_of(&mut kerned, 1), "Kerned Pack");
    let kerned_font = kerned.store.custom_font_identity();
    let kerned_digest = kerned.store.page_fingerprint(0);
    assert_eq!(
        pages(&mut kerned),
        built_in,
        "the kerned pack breaks lines as the built-in face does"
    );

    let mut bare = reading_in(&card, 0);
    assert_eq!(bare.store.custom_font_file(), Some("ALPHA.FNT"));
    assert_ne!(bare.store.custom_font_identity(), kerned_font);
    assert_ne!(bare.store.custom_font_identity(), 0);
    assert_ne!(
        bare.store.page_fingerprint(0),
        kerned_digest,
        "a page staged in one pack is not the page in another"
    );
    assert_ne!(pages(&mut bare), built_in, "the bare pack does not");
}

#[test]
fn a_built_in_face_is_keyed_by_no_pack() {
    let mut device = Device::wake(&two_packs());
    open_book(&mut device);
    assert_eq!(device.store.type_settings().family, FontFamily::Literata);
    assert_eq!(device.store.custom_font_identity(), 0);
    assert_eq!(device.store.custom_font_file(), None);
    let custom = TypeSettings {
        family: FontFamily::Custom,
        pack: 1,
        ..device.store.type_settings()
    };
    assert_ne!(device.store.custom_font_identity_for(custom), 0);
}

#[test]
fn the_saved_pack_is_found_again_when_the_list_has_moved() {
    let card = two_packs();
    let mut device = reading_in(&card, 1);
    device.turn(3);
    let (page, text) = (device.app.page, lines(&device));
    device.sleep();

    // A pack whose file sorts first moves the saved one down the list.
    card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
    let mut woken = Device::wake(&card);
    assert_eq!(
        listed(&woken)
            .iter()
            .map(|(file, _)| file.as_str())
            .collect::<Vec<_>>(),
        ["AARDVARK.FNT", "ALPHA.FNT", "BRAVO.FNT"]
    );
    assert_eq!(woken.app.font_family, FontFamily::Custom);
    assert_eq!(woken.app.font_pack, 2, "the place the kerned pack has now");
    open_book(&mut woken);
    assert_eq!(woken.store.custom_font_file(), Some("BRAVO.FNT"));
    assert_eq!(woken.app.page, page);
    assert_eq!(lines(&woken), text);
}

#[test]
fn a_saved_pack_that_is_gone_falls_back_and_keeps_the_place() {
    let card = two_packs();
    let mut device = reading_in(&card, 1);
    device.turn(3);
    let (page, text) = (device.app.page, lines(&device));
    device.sleep();

    card.delete("READER/FONTS/BRAVO.FNT");
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.font_packs(), 1);
    assert_eq!(woken.app.font_family, FontFamily::Literata);
    assert_eq!(woken.app.font_pack, 0);
    open_book(&mut woken);
    assert_eq!(woken.store.type_settings().family, FontFamily::Literata);
    // The kerned pack breaks lines as Literata does, so the place the
    // reader left is the same page of the same lines.
    assert_eq!(woken.app.page, page);
    assert_eq!(lines(&woken), text);
}

/// `record` as firmware wrote it before the saved state named a pack:
/// version 5, 36 bytes, its checksum over the first 32.
fn v5_payload(
    record: proto::nvm::AppStateRecord,
) -> [u8; proto::nvm::AppStateRecord::V5_ENCODED_LEN] {
    let mut out = [0u8; proto::nvm::AppStateRecord::V5_ENCODED_LEN];
    out.copy_from_slice(&record.encode()[..proto::nvm::AppStateRecord::V5_ENCODED_LEN]);
    out[4] = 5;
    let sum = proto::durable::durable_checksum(&out[..32]);
    out[32..36].copy_from_slice(&sum.to_le_bytes());
    out
}

#[test]
fn a_state_file_from_before_packs_were_told_apart_names_custom_fnt() {
    let card = card_with(&[
        ("ALPHA.FNT", literata_pack("Bare Pack", BARE, false)),
        ("CUSTOM.FNT", literata_pack("Kerned Pack", KERNED, true)),
    ]);
    let mut device = reading_in(&card, 1);
    device.turn(2);
    let (page, text) = (device.app.page, lines(&device));
    let record = storage::task::record_for_persisted(&device.store, device.app.persisted());
    assert_eq!(record.font_family, FontFamily::Custom as u8);
    assert_eq!(
        record.font_pack, KERNED,
        "the pack is saved by its identity"
    );
    device.sleep();
    let current = card.read("READER/STATEA.BIN").expect("a saved state");
    assert_eq!(
        current.len(),
        proto::nvm::AppStateRecord::ENCODED_LEN + proto::durable::DURABLE_OVERHEAD
    );

    // The same state as the earlier firmware left it on the card.
    for name in ["STATEA.BIN", "STATEB.BIN"] {
        let path = format!("READER/{name}");
        if card.read(&path).is_some() {
            card.delete(&path);
        }
    }
    let mut framed = [0u8; proto::durable::DURABLE_MAX_BYTES];
    let len = proto::durable::encode_durable_record(*b"MGST", 9, &v5_payload(record), &mut framed)
        .expect("the old record fits");
    card.put_short("READER/STATEB.BIN", &framed[..len]);

    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.font_family, FontFamily::Custom);
    assert_eq!(woken.app.font_pack, 1, "the pack in CUSTOM.FNT");
    open_book(&mut woken);
    assert_eq!(woken.store.custom_font_file(), Some("CUSTOM.FNT"));
    assert_eq!(woken.app.page, page);
    assert_eq!(lines(&woken), text);
    // The next save is in the current layout, and names the pack.
    woken.turn(1);
    woken.sleep();
    let saved = ["STATEA.BIN", "STATEB.BIN"]
        .iter()
        .filter_map(|name| card.read(&format!("READER/{name}")))
        .map(|bytes| bytes.len())
        .max();
    assert_eq!(
        saved,
        Some(proto::nvm::AppStateRecord::ENCODED_LEN + proto::durable::DURABLE_OVERHEAD)
    );
    let again = Device::wake(&card);
    assert_eq!(again.app.font_family, FontFamily::Custom);
    assert_eq!(again.app.font_pack, 1);
}

/// The generation in the frame of the state file `name`.
fn generation_of(card: &Card, name: &str) -> Option<u32> {
    let bytes = card.read(&format!("READER/{name}"))?;
    let mut payload = vec![0u8; bytes.len().checked_sub(proto::durable::DURABLE_OVERHEAD)?];
    proto::durable::decode_durable_record(*b"MGST", &bytes, &mut payload)
}

#[test]
fn the_first_save_after_an_upgrade_keeps_the_old_state_until_it_lands() {
    use proto::nvm::AppStateRecord;
    let mut old = AppStateRecord::new(7);
    old.screen = 41;
    old.font_size = 2;
    let mut new = old;
    new.screen = 42;
    new.font_pack = KERNED;

    // The state files the earlier firmware can leave, by generation, and
    // the one that holds the newest state. A generation wraps at the end.
    for (files, live) in [
        (&[("STATEA.BIN", 1)][..], 0),
        (&[("STATEB.BIN", 9)][..], 1),
        (&[("STATEA.BIN", 9), ("STATEB.BIN", 8)][..], 0),
        (&[("STATEA.BIN", 9), ("STATEB.BIN", 10)][..], 1),
        (
            &[("STATEA.BIN", u32::MAX), ("STATEB.BIN", u32::MAX - 1)][..],
            0,
        ),
    ] {
        let names = ["STATEA.BIN", "STATEB.BIN"];
        let prepared = card_with(&[]);
        for &(name, generation) in files {
            let mut record = old;
            if name != names[live] {
                record.screen = 1;
            }
            let mut framed = [0u8; proto::durable::DURABLE_MAX_BYTES];
            let len = proto::durable::encode_durable_record(
                *b"MGST",
                generation,
                &v5_payload(record),
                &mut framed,
            )
            .expect("the old record fits");
            prepared.put_short(&format!("READER/{name}"), &framed[..len]);
        }
        let live_generation = generation_of(&prepared, names[live]).expect("the live state");
        assert_eq!(
            prepared.session(reader_cache::files::read_state_file),
            Some(old)
        );

        // Cut the first save at each write, then let one through.
        let mut writes = 0;
        loop {
            let card = prepared.duplicate();
            card.disk.fail_after_writes(writes);
            let saved = card.session(|root| reader_cache::files::write_state_file(root, new));
            let cut = card.disk.failed();
            card.disk.refuse_next_writes(0);
            let read = card.session(reader_cache::files::read_state_file);
            assert!(
                read == Some(old) || read == Some(new),
                "{files:?} cut at write {writes}: {read:?}"
            );
            if cut {
                // The next save still works, and is the one that is read.
                card.session(|root| reader_cache::files::write_state_file(root, new))
                    .expect("the card answers again");
                assert_eq!(
                    card.session(reader_cache::files::read_state_file),
                    Some(new)
                );
                writes += 1;
                continue;
            }
            saved.expect("nothing refused the save");
            assert_eq!(read, Some(new));
            assert_eq!(
                generation_of(&card, names[live]),
                Some(live_generation),
                "the old state stays until the save after this one"
            );
            assert_eq!(
                generation_of(&card, names[1 - live]),
                Some(live_generation.wrapping_add(1))
            );
            // The save after it takes the old side and is newer still.
            let mut later = new;
            later.screen = 43;
            card.session(|root| reader_cache::files::write_state_file(root, later))
                .expect("a second save");
            assert_eq!(
                card.session(reader_cache::files::read_state_file),
                Some(later)
            );
            break;
        }
        assert!(writes > 0, "a save writes the card");
    }
}

#[test]
fn a_save_is_refused_while_an_old_state_cannot_be_read() {
    let mut old = proto::nvm::AppStateRecord::new(7);
    old.screen = 41;
    let prepared = card_with(&[]);
    let mut framed = [0u8; proto::durable::DURABLE_MAX_BYTES];
    let len = proto::durable::encode_durable_record(*b"MGST", 9, &v5_payload(old), &mut framed)
        .expect("the old record fits");
    prepared.put_short("READER/STATEA.BIN", &framed[..len]);

    let mut new = old;
    new.screen = 42;
    // Refuse each read of the save in turn, until the save has none left.
    for reads in 0.. {
        let card = prepared.duplicate();
        let saved = card.session(|root| {
            card.disk.refuse_read_in(Some(reads));
            reader_cache::files::write_state_file(root, new)
        });
        let refused = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        let read = card.session(reader_cache::files::read_state_file);
        // When a save reports success, the read returns that save. A refused
        // save may still have landed, but it does not overwrite the only old
        // copy.
        assert!(
            read == Some(new) || (saved.is_err() && read == Some(old)),
            "read {reads} refused, {saved:?}: {read:?}"
        );
        assert_eq!(
            card.read("READER/STATEA.BIN").as_deref(),
            Some(&framed[..len]),
            "read {reads} refused, {saved:?}"
        );
        if !refused {
            assert_eq!(read, Some(new));
            break;
        }
    }
}

#[test]
fn an_old_state_is_read_past_a_side_the_card_refuses() {
    let card = card_with(&[]);
    let mut old = proto::nvm::AppStateRecord::new(7);
    for (name, generation) in [("STATEA.BIN", 9), ("STATEB.BIN", 10)] {
        old.screen = generation;
        let mut framed = [0u8; proto::durable::DURABLE_MAX_BYTES];
        let payload = v5_payload(old);
        let len =
            proto::durable::encode_durable_record(*b"MGST", generation, &payload, &mut framed)
                .expect("the old record fits");
        card.put_short(&format!("READER/{name}"), &framed[..len]);
    }
    // The reads it takes to reach the folder say nothing about the files.
    let to_folder = (0..)
        .find(|&reads| {
            card.session(|root| {
                card.disk.refuse_read_in(Some(reads));
                let _ = root.open_dir("READER");
            });
            let armed = card.disk.read_refusal_armed();
            card.disk.refuse_read_in(None);
            armed
        })
        .expect("the folder opens");
    for reads in to_folder.. {
        let mut refused = false;
        let mut read = |whole: bool| {
            let read = card.session(|root| {
                card.disk.refuse_read_in(Some(reads));
                if whole {
                    reader_cache::files::read_state_file_whole(root)
                } else {
                    Ok(reader_cache::files::read_state_file(root))
                }
            });
            refused = !card.disk.read_refusal_armed();
            card.disk.refuse_read_in(None);
            read
        };
        // A caller about to write it back is told the pair is incomplete.
        let whole = read(true);
        let screen = read(false).unwrap().map(|record| record.screen);
        if !refused {
            assert_eq!(screen, Some(10));
            assert_eq!(whole, Ok(Some(old)));
            break;
        }
        assert!(matches!(screen, Some(9 | 10)), "read {reads}: {screen:?}");
        assert_eq!(whole, Err(()), "read {reads}");
    }
}

/// Settings the card refused are still owed when a rescan moves the packs.
#[test]
fn settings_owed_through_a_rescan_keep_the_pack_they_named() {
    for (gone, family, identity) in [
        (false, FontFamily::Custom, BARE),
        (true, FontFamily::Literata, 0),
    ] {
        let card = two_packs();
        let mut device = Device::wake(&card);
        let mut chosen = device.app;
        chosen.font_family = FontFamily::Custom;
        chosen.font_pack = 0;
        card.disk.refuse_writes_with_magic(Some(*b"MGST"));
        device.send(app_core::StorageCommand::StoreSettings {
            state: chosen.persisted(),
        });
        device.run_queued();
        assert!(device.task.pending_settings.is_some(), "the save is owed");
        card.disk.refuse_writes_with_magic(None);

        if gone {
            card.delete("READER/FONTS/ALPHA.FNT");
        } else {
            card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
        }
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.run_queued();
        assert!(storage::task::flush_pending_settings(
            &mut device.card,
            &device.store,
            &mut device.task.pending_settings,
        ));
        let saved = card
            .session(reader_cache::files::read_state_file)
            .expect("the settings are saved");
        assert_eq!(
            (saved.font_family, saved.font_pack),
            (family as u8, identity),
            "pack gone: {gone}"
        );
    }
}

/// The page being read is set again when a rescan takes its pack away, with
/// no key pressed.
#[test]
fn a_rescan_that_drops_the_pack_being_read_sets_the_page_in_literata() {
    let card = two_packs();
    let mut device = reading_in(&card, 0);
    device.turn(4);
    card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.app.font_family, FontFamily::Literata);
    assert_eq!(device.store.type_settings(), device.app.type_settings());
    assert!(device.store.holds_global_page(device.app.page));
    assert!(!device.app.book_unreadable());
}

/// Paragraphs of 40 words that number `count` words from `first`.
fn numbered_paragraphs(first: usize, count: usize) -> String {
    (0..count / 40)
        .map(|paragraph| {
            let words: String = (0..40)
                .map(|word| format!("AVATo{:05}Ty ", first + paragraph * 40 + word))
                .collect();
            format!("<p>{words}</p>")
        })
        .collect()
}

/// A two-pack card whose book numbers every word.
fn numbered_words() -> Card {
    let card = two_packs();
    let body = numbered_paragraphs(0, 4800);
    card.delete(&format!("BOOKS/{BOOK}"));
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Packs", &body, 17),
    );
    card
}

/// The numbers of the words on the page the app is showing.
fn word_numbers(device: &Device) -> Vec<u32> {
    use ui::reading::ReadingBlocks;
    let text: String = page_blocks(device)
        .map(|block| device.store.block_text(block))
        .collect();
    text.split("AVATo")
        .skip(1)
        .map(|word| word[..5].parse().expect("a numbered word"))
        .collect()
}

/// An open queued behind a rescan names its pack by the old list. The book
/// is set in Literata at the reader's place, even when the card refused to
/// save that place until after the open.
#[test]
fn an_open_queued_behind_a_rescan_that_drops_its_pack_lands_in_literata() {
    for (gone, refused) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("pack gone: {gone}, saves refused: {refused}");
        let card = numbered_words();
        let mut device = reading_in(&card, 0);
        device.turn(4);
        let left_at = word_numbers(&device)[0];
        while device.app.view != AppView::Home {
            device.press(Button::Back);
        }
        if gone {
            card.delete("READER/FONTS/ALPHA.FNT");
        } else {
            card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
        }
        if refused {
            assert!(device.task.pending_progress.is_some(), "a turn is unsaved");
            card.disk.refuse_writes_with_magic(Some(*b"MGST"));
        }
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.press_only(Button::Confirm);
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.app.font_family, FontFamily::Custom);
        device.run_queued();
        card.disk.refuse_writes_with_magic(None);
        device.settle();
        if refused {
            // The card refused the corrective open too. The reader's next
            // way into the book sends it again.
            while device.app.view != AppView::Home {
                device.press(Button::Back);
            }
            device.press(Button::Confirm);
        }

        assert_eq!(device.app.view, AppView::Reading, "{case}");
        assert_eq!(device.app.font_family, FontFamily::Literata, "{case}");
        assert_eq!(
            device.store.type_settings(),
            device.app.type_settings(),
            "{case}"
        );
        let page = word_numbers(&device);
        assert!(page.contains(&left_at), "{case}: {left_at} not in {page:?}");
    }
}

/// An open sent before the app hears of a rescan names its pack by the old
/// list. Storage sets the book in Literata at the reader's place, and the
/// state it saves does not name the pack that took the place. No second open
/// is needed to put that right.
#[test]
fn an_open_sent_behind_a_rescan_does_not_save_the_pack_that_took_the_place() {
    // Reading in the pack at `chosen`. `kept` is where that pack is after
    // the rescan, when the place still names it.
    for (case, chosen, kept) in [
        ("a pack added after it", 0, Some(BARE)),
        ("the other pack gone", 0, Some(BARE)),
        ("a pack added before it", 0, None),
        ("its pack gone", 0, None),
        ("its pack moved down a place", 1, None),
    ] {
        let card = numbered_words();
        let mut device = reading_in(&card, chosen);
        device.turn(4);
        let left_at = word_numbers(&device)[0];
        match case {
            "a pack added after it" => {
                card.put_short("READER/FONTS/ZEBRA.FNT", &tiny_pack("Zebra", 78));
            }
            "the other pack gone" => card.delete("READER/FONTS/BRAVO.FNT"),
            "a pack added before it" => {
                card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
            }
            "its pack gone" | "its pack moved down a place" => {
                card.delete("READER/FONTS/ALPHA.FNT");
            }
            _ => unreachable!(),
        }
        // The open a change of settings sends for the book being read, made
        // from what the app knows before the rescan.
        let request_id = 940;
        let pointer = app_core::PointerSettings::from_persisted(device.app.persisted());
        let open =
            app_core::open_book_command(&device.app, 0, request_id, None, Some(pointer), None);
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.send(open);
        assert!(device.handle_one(), "the rescan");
        device.host.latest_request = request_id;
        assert!(device.handle_one(), "the open");

        let saved = card
            .session(reader_cache::files::read_state_file)
            .expect("the open saved the state");
        let (family, identity) = match kept {
            Some(identity) => (FontFamily::Custom, identity),
            None => (FontFamily::Literata, 0),
        };
        assert_eq!(
            (saved.font_family, saved.font_pack),
            (family as u8, identity),
            "{case}"
        );
        assert_eq!(device.store.type_settings().family, family, "{case}");
        assert_eq!(device.app.font_family, family, "{case}");
        assert_eq!(
            device.store.type_settings(),
            device.app.type_settings(),
            "{case}"
        );
        let page = word_numbers(&device);
        assert!(page.contains(&left_at), "{case}: {left_at} not in {page:?}");
    }
}

/// A pack whose faces would not read when the book opened is set in
/// Literata. The card answering later does not swap the pagination under
/// the page the reader is on. Each page still starts where the last ended.
#[test]
fn faces_the_card_gives_up_late_do_not_move_the_page_being_read() {
    let card = numbered_words();
    let mut device = Device::wake(&card);
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = 0;
    card.disk.refuse_reads_with_magic(Some(*FONT_PACK_MAGIC));
    open_book(&mut device);
    assert!(
        !device.store.custom_font_available(),
        "the faces are unread"
    );
    device.turn(40);
    card.disk.refuse_reads_with_magic(None);
    for turn in 0..12 {
        let last = *word_numbers(&device).last().expect("a page of words");
        device.turn(1);
        assert_eq!(word_numbers(&device)[0], last + 1, "turn {turn}");
    }
    assert!(
        !device.store.custom_font_available(),
        "still set in Literata"
    );

    // The next boot reads the pack and sets the book in it.
    device.sleep();
    let mut woken = Device::wake(&card);
    assert_eq!(woken.app.font_family, FontFamily::Custom);
    woken.press(Button::Confirm);
    assert_eq!(woken.app.view, AppView::Reading);
    assert!(woken.store.custom_font_available(), "the faces are read");
}

/// A page turned while the packs are being listed again is counted in a pack
/// the store no longer has at that place. The book opens in Literata at the
/// place saved before the listing, one page back at most.
#[test]
fn a_page_turned_behind_a_rescan_that_drops_its_pack_keeps_its_place() {
    for case in 0..8 {
        let [gone, back, due] = [1, 2, 4].map(|bit| case & bit != 0);
        let case = format!("pack gone: {gone}, left and came back: {back}, due: {due}");
        let card = numbered_words();
        let mut device = reading_in(&card, 0);
        device.turn(40);
        if gone {
            card.delete("READER/FONTS/ALPHA.FNT");
        } else {
            card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
        }
        device.send(app_core::StorageCommand::RefreshCatalog);
        let left_at = word_numbers(&device)[0];
        let counted = device.app.page;
        device.press_only(Button::Next);
        if due {
            // The turn is written at once and not held for a later write.
            assert!(device.handle_one());
            device.task.last_progress_write = None;
        }
        if back {
            while device.app.view != AppView::Home {
                device.press_only(Button::Back);
            }
            device.press_only(Button::Confirm);
        }
        device.run_queued();
        device.settle();
        assert_eq!(device.app.view, AppView::Reading, "{case}");
        assert_eq!(device.app.font_family, FontFamily::Literata, "{case}");
        let page = word_numbers(&device);
        assert!(page.contains(&left_at), "{case}: {left_at} not in {page:?}");
        assert_ne!(device.app.page, counted, "{case}: the page numbers differ");
    }
}

/// The card refuses every write, the place included, when the packs are
/// listed again. The page the reader reached is not lost.
#[test]
fn a_rescan_over_a_card_that_refuses_the_place_keeps_the_page_reached() {
    for gone in [false, true] {
        let card = numbered_words();
        let mut device = reading_in(&card, 0);
        device.turn(4);
        let left_at = word_numbers(&device)[0];
        while device.app.view != AppView::Home {
            device.press(Button::Back);
        }
        assert!(device.task.pending_progress.is_some(), "a turn is unsaved");
        if gone {
            card.delete("READER/FONTS/ALPHA.FNT");
        } else {
            card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
        }
        card.disk.fail_after_writes(0);
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.press_only(Button::Confirm);
        device.run_queued();
        card.disk.refuse_next_writes(0);
        device.settle();
        for _ in 0..4 {
            device.step_background();
            device.settle();
        }
        if device.app.view != AppView::Reading {
            device.press(Button::Confirm);
            device.settle();
        }
        assert_eq!(device.app.view, AppView::Reading, "pack gone: {gone}");
        assert_eq!(device.app.font_family, FontFamily::Literata, "gone: {gone}");
        let page = word_numbers(&device);
        assert!(
            page.contains(&left_at),
            "pack gone: {gone}: {left_at} not in {page:?}"
        );
    }
}

/// Settings sent before the app hears about a rescan name their pack by the
/// old list. They are not saved as the pack that took the place.
#[test]
fn settings_sent_behind_a_rescan_do_not_name_the_pack_that_took_the_place() {
    for (kept, family, identity) in [
        (true, FontFamily::Custom, BARE),
        (false, FontFamily::Literata, 0),
    ] {
        let card = two_packs();
        let mut device = Device::wake(&card);
        device.app.font_family = FontFamily::Custom;
        device.app.font_pack = 0;
        let (file, pack) = if kept {
            ("READER/FONTS/ZEBRA.FNT", tiny_pack("Zebra", 78))
        } else {
            ("READER/FONTS/AARDVARK.FNT", tiny_pack("Aardvark", 77))
        };
        card.put_short(file, &pack);
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.send(app_core::StorageCommand::StoreSettings {
            state: device.app.persisted(),
        });
        device.run_queued();
        let saved = card
            .session(reader_cache::files::read_state_file)
            .expect("the settings are saved");
        assert_eq!(
            (saved.font_family, saved.font_pack),
            (family as u8, identity),
            "place kept: {kept}"
        );
    }
}

/// A card that will not answer says nothing about its packs, so the reader
/// keeps the one in use.
#[test]
fn a_rescan_the_card_does_not_answer_keeps_the_packs() {
    let card = two_packs();
    let mut device = reading_in(&card, 1);
    for reads in 0..40 {
        card.disk.refuse_read_in(Some(reads));
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.settle();
        card.disk.refuse_read_in(None);
        assert_eq!(device.app.font_packs(), 2, "read {reads}");
        assert_eq!(device.app.font_family, FontFamily::Custom, "read {reads}");
        assert_eq!(device.app.font_pack, 1, "read {reads}");
    }
    // The folder answers and the packs in it do not.
    card.disk.refuse_reads_with_magic(Some(*FONT_PACK_MAGIC));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    card.disk.refuse_reads_with_magic(None);
    assert_eq!(device.app.font_packs(), 2);
    card.disk.refuse_next_reads(u32::MAX);
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    card.disk.refuse_next_reads(0);
    assert_eq!(device.app.font_packs(), 2);
    assert_eq!(device.app.font_family, FontFamily::Custom);
}

/// One refused read at boot hides no pack. It costs the reader a saved pack
/// only where it costs them a built-in typeface too, in the state file.
#[test]
fn a_boot_that_misses_one_read_lists_every_pack() {
    let boots_that_lose = |family, pack| {
        let card = two_packs();
        let mut device = Device::wake(&card);
        device.app.font_family = family;
        device.app.font_pack = pack;
        open_book(&mut device);
        device.sleep();
        let mut lost = Vec::new();
        for reads in 0..60 {
            card.disk.refuse_read_in(Some(reads));
            let device = Device::wake(&card);
            card.disk.refuse_read_in(None);
            assert_eq!(device.app.font_packs(), 2, "read {reads}");
            if (device.app.font_family, device.app.font_pack) != (family, pack) {
                lost.push(reads);
            }
        }
        lost
    };
    assert_eq!(
        boots_that_lose(FontFamily::Custom, 1),
        boots_that_lose(FontFamily::Merriweather, 0)
    );
}

/// A boot in the pack at place 1, on a card that will read no pack's header.
/// Both tries fail, so the list is empty and the state file still reads.
fn boot_that_lists_no_pack(card: &Card) -> Device {
    let mut device = reading_in(card, 1);
    device.turn(3);
    device.sleep();
    card.disk.refuse_reads_with_magic(Some(*FONT_PACK_MAGIC));
    let device = Device::wake(card);
    card.disk.refuse_reads_with_magic(None);
    assert_eq!(device.app.font_packs(), 0);
    assert_eq!(device.app.font_family, FontFamily::Literata);
    device
}

fn save_settings(device: &mut Device) {
    let state = device.app.persisted();
    device.send(app_core::StorageCommand::StoreSettings { state });
    device.settle();
}

/// A list the card would not read says nothing about the saved pack, so what
/// is saved in that session goes on naming it.
#[test]
fn a_boot_that_cannot_list_the_packs_keeps_the_saved_one() {
    for rescanned in [false, true] {
        let card = numbered_words();
        let mut device = boot_that_lists_no_pack(&card);
        save_settings(&mut device);
        open_book(&mut device);
        device.turn(2);
        let reached = word_numbers(&device)[0];
        if rescanned {
            // The card answers now, and the pack is there.
            device.send(app_core::StorageCommand::RefreshCatalog);
            device.settle();
            assert_eq!(device.app.font_packs(), 2);
        }
        device.sleep();

        let mut woken = Device::wake(&card);
        assert_eq!(woken.app.font_family, FontFamily::Custom, "{rescanned}");
        assert_eq!(woken.app.font_pack, 1, "{rescanned}");
        open_book(&mut woken);
        let page = word_numbers(&woken);
        assert!(page.contains(&reached), "{reached} not in {page:?}");
    }
}

/// The same when the card answers nothing for a while at boot. However long
/// that lasts, a saved pack is lost only where a built-in typeface is too.
#[test]
fn a_boot_on_a_card_slow_to_answer_keeps_the_saved_pack() {
    let boots_that_lose = |family, pack| {
        let card = two_packs();
        let mut lost = Vec::new();
        let mut unlisted = 0;
        for reads in 0..24 {
            let mut device = Device::wake(&card);
            device.app.font_family = family;
            device.app.font_pack = pack;
            save_settings(&mut device);
            card.disk.refuse_next_reads(reads);
            let mut device = Device::wake(&card);
            card.disk.refuse_next_reads(0);
            unlisted += u32::from(device.app.font_packs() == 0);
            save_settings(&mut device);
            let woken = Device::wake(&card);
            if (woken.app.font_family, woken.app.font_pack) != (family, pack) {
                lost.push(reads);
            }
        }
        (lost, unlisted)
    };
    let (lost, unlisted) = boots_that_lose(FontFamily::Custom, 1);
    assert!(unlisted > 0, "some boots list no pack");
    assert_eq!(lost, boots_that_lose(FontFamily::Merriweather, 0).0);
}

/// The saved pack is kept only until the reader picks another typeface, in
/// Settings or by opening a book in it. Literata after that is a choice too.
#[test]
fn a_typeface_picked_after_an_unlisted_boot_replaces_the_saved_pack() {
    for opened in [false, true] {
        let card = numbered_words();
        let mut device = boot_that_lists_no_pack(&card);
        device.app.font_family = FontFamily::Merriweather;
        if opened {
            open_book(&mut device);
        } else {
            save_settings(&mut device);
        }
        device.app.font_family = FontFamily::Literata;
        save_settings(&mut device);
        let woken = Device::wake(&card);
        assert_eq!(woken.app.font_packs(), 2);
        assert_eq!(woken.app.font_family, FontFamily::Literata, "{opened}");
    }
}

/// A scan that reads the whole folder settles whether the pack is there, at
/// boot or later.
#[test]
fn a_whole_scan_without_the_saved_pack_drops_it() {
    for at_boot in [false, true] {
        let card = numbered_words();
        let mut device = if at_boot {
            reading_in(&card, 1)
        } else {
            boot_that_lists_no_pack(&card)
        };
        let bravo = card.read("READER/FONTS/BRAVO.FNT").expect("the saved pack");
        if at_boot {
            device.sleep();
            card.delete("READER/FONTS/BRAVO.FNT");
            device = Device::wake(&card);
        } else {
            card.delete("READER/FONTS/BRAVO.FNT");
            device.send(app_core::StorageCommand::RefreshCatalog);
            device.settle();
        }
        assert_eq!(device.app.font_packs(), 1);
        save_settings(&mut device);
        card.put_short("READER/FONTS/BRAVO.FNT", &bravo);
        let woken = Device::wake(&card);
        assert_eq!(woken.app.font_packs(), 2);
        assert_eq!(woken.app.font_family, FontFamily::Literata, "{at_boot}");
    }
}

/// An older record names no pack. Its first-pack rule needs the whole list,
/// or it names whichever pack the card happened to read.
#[test]
fn an_older_record_does_not_take_the_first_pack_of_a_partial_list() {
    let card = two_packs();
    let mut device = Device::wake(&card);
    let mut record = storage::task::record_for_persisted(&device.store, device.app.persisted());
    record.font_family = FontFamily::Custom as u8;
    record.font_pack = 0;
    let first = display::font::typeface_to_u8(FontFamily::Custom, 0);
    let typeface_of = storage::book_build::typeface_of_record;
    assert_eq!(typeface_of(&device.store, &record), first);
    device.store.set_font_list_whole(false);
    assert_eq!(
        typeface_of(&device.store, &record),
        FontFamily::Literata as u8
    );
}

/// The chapter list is up when the pack goes. Backing out of it returns to
/// the reader's place, not to the old page number in the new typeface.
/// Choosing the chapter being read still goes to where it starts.
#[test]
fn a_rescan_under_the_chapter_list_keeps_the_place() {
    for (leave, at_start) in [(Button::Back, false), (Button::Confirm, true)] {
        let card = numbered_words();
        let mut device = reading_in(&card, 0);
        device.turn(40);
        let left_at = word_numbers(&device)[0];
        // The first press shows the key sheet, the second acts on it.
        device.press(Button::Confirm);
        device.press(Button::Confirm);
        assert_eq!(device.app.view, AppView::Chapters);
        card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.settle();
        assert_eq!(device.app.font_family, FontFamily::Literata);
        device.press(leave);
        device.settle();
        assert_eq!(device.app.view, AppView::Reading);
        assert_eq!(device.store.type_settings(), device.app.type_settings());
        let page = word_numbers(&device);
        let expected = if at_start { 0 } else { left_at };
        assert!(
            page.contains(&expected),
            "{leave:?}: {expected} not in {page:?}"
        );
    }
}

/// A chapter chosen after the pack went starts on another page in Literata
/// than it did in the pack, whether or not it is the one being read.
#[test]
fn a_chapter_chosen_after_its_pack_went_opens_where_it_starts() {
    const WORDS: usize = 4800;
    for other in [false, true] {
        let bodies: Vec<(String, String)> = (0..3)
            .map(|chapter| {
                let text = numbered_paragraphs(chapter * WORDS, WORDS);
                (format!("ch{chapter}.xhtml"), text)
            })
            .collect();
        let chapters: Vec<(&str, &str)> = bodies
            .iter()
            .map(|(name, body)| (name.as_str(), body.as_str()))
            .collect();
        let card = two_packs();
        card.delete(&format!("BOOKS/{BOOK}"));
        card.put(
            &format!("BOOKS/{BOOK}"),
            &epub_with_files("Packs", &chapters, &[], 17),
        );
        let mut device = reading_in(&card, 0);
        while word_numbers(&device)[0] < 2 * WORDS as u32 {
            device.turn(1);
        }
        let start_in_the_pack = device.app.page;
        device.turn(if other { 0 } else { 3 });
        if other {
            while word_numbers(&device)[0] >= 2 * WORDS as u32 {
                device.press(Button::Previous);
            }
        }
        device.press(Button::Confirm);
        device.press(Button::Confirm);
        assert_eq!(device.app.view, AppView::Chapters);
        if other {
            device.press(Button::Next);
        }
        assert_eq!(device.app.selection, 2);
        card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.settle();
        device.press(Button::Confirm);
        assert_eq!(device.app.view, AppView::Reading, "other: {other}");
        assert_eq!(device.app.font_family, FontFamily::Literata);
        assert_eq!(word_numbers(&device)[0], 2 * WORDS as u32, "other: {other}");
        assert_ne!(
            device.app.page, start_in_the_pack,
            "the page numbers differ"
        );
    }
}

/// An extend sent before the app hears of a rescan asks for a page counted in
/// the lost pack. It does not load that number from another pack.
#[test]
fn an_extend_behind_a_rescan_does_not_load_from_the_pack_that_took_the_place() {
    let card = numbered_words();
    let mut device = reading_in(&card, 0);
    device.turn(4);
    let reading = device.app;
    while device.app.view != AppView::Home {
        device.press(Button::Back);
    }
    card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    assert!(device.store.layout_pack_lost());
    let request = device.host.latest_request;
    let index = app_core::ReaderSource::from_book_id(reading.book_id)
        .sd_index()
        .expect("a book on the card");
    device.send(app_core::extend_section_command(&reading, index, request));
    device.run_queued();
    assert!(device.store.layout_pack_lost(), "no layout was adopted");
}

#[test]
fn a_pack_swapped_under_the_list_is_not_read_as_the_listed_one() {
    let card = two_packs();
    let mut device = Device::wake(&card);
    // The file changes with no scan between, as no card on a device does.
    card.delete("READER/FONTS/BRAVO.FNT");
    card.put_short(
        "READER/FONTS/BRAVO.FNT",
        &literata_pack("Another Pack", 0xABCD, false),
    );
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = 1;
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert!(
        !device.store.custom_font_available(),
        "the faces of another pack are not taken for the listed one"
    );
    // The book opens in the built-in face the draw falls back to, and what
    // is measured that way is not stored as the listed pack's.
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(device.store.custom_font_identity(), 0);
    let fallback = pages(&mut device);
    let mut built_in = Device::wake(&two_packs());
    open_book(&mut built_in);
    assert_eq!(
        fallback,
        pages(&mut built_in),
        "a page drawn in Literata is measured in Literata"
    );
    device.sleep();

    // The next boot lists the pack that is there, and the choice is gone
    // with the pack it named.
    let mut woken = Device::wake(&card);
    assert_eq!(listed(&woken)[1], ("BRAVO.FNT".to_string(), 0xABCD));
    assert_eq!(woken.app.font_family, FontFamily::Literata);
    woken.app.font_family = FontFamily::Custom;
    woken.app.font_pack = 1;
    open_book(&mut woken);
    assert!(woken.store.custom_font_available());
    assert_ne!(
        pages(&mut woken),
        fallback,
        "the pack sets the book itself, not from what the fallback stored"
    );
}

#[test]
fn a_rescan_that_moves_the_chosen_pack_drops_to_a_built_in_face() {
    let card = two_packs();
    let mut device = Device::wake(&card);
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = 1;
    // The chosen place names another pack after this rescan.
    card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.settle();
    assert_eq!(device.app.font_packs(), 3);
    assert_eq!(device.app.font_family, FontFamily::Literata);
    assert_eq!(device.app.font_pack, 0);

    // A rescan that leaves the place alone leaves the choice alone.
    device.app.font_family = FontFamily::Custom;
    device.app.font_pack = 2;
    card.put_short("READER/FONTS/ZEBRA.FNT", &tiny_pack("Zebra", 78));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.settle();
    assert_eq!(device.app.font_packs(), 4);
    assert_eq!(device.app.font_family, FontFamily::Custom);
    assert_eq!(device.app.font_pack, 2);
}

/// The touch shell changes the typeface over an open book, from the Type
/// sheet.
#[cfg(feature = "touch-ui")]
mod type_sheet {
    use super::*;
    use app_core::touch::UiAction;
    use app_core::{ReadingOverlay, SettingKey, SettingValue, UiInputModel};

    /// A touch device reading the book a few pages in, the Type sheet open.
    fn on_the_type_sheet(card: &Card) -> Device {
        let mut device = Device::wake(card);
        device.app = device.app.with_input_model(UiInputModel::TouchFirst);
        device.app.frontlight_available = true;
        device.touch(UiAction::OpenView(AppView::Library));
        device.touch(UiAction::ListRow {
            view: AppView::Library,
            row: 0,
            toggle_expand: false,
        });
        assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
        device.turn(3);
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
        device
    }

    fn typeface(value: SettingValue) -> UiAction {
        UiAction::SetSetting {
            key: SettingKey::FontFamily,
            value,
        }
    }

    /// The page's pack goes while another typeface is picked. The rescan also
    /// numbers the books again, so the reader lands in the Library, and the
    /// book opens there in the typeface they picked.
    #[test]
    fn a_rescan_that_drops_the_pages_pack_keeps_the_picked_typeface() {
        let card = two_packs();
        let mut device = on_the_type_sheet(&card);
        device.choose_type(typeface(SettingValue::FontPack(0)));
        assert_eq!(device.store.type_settings().family, FontFamily::Custom);
        device.sample_type(typeface(SettingValue::FontFamily(FontFamily::Merriweather)));
        assert_eq!(device.app.font_family, FontFamily::Custom);

        card.put_short("READER/FONTS/AARDVARK.FNT", &tiny_pack("Aardvark", 77));
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.settle();
        assert_eq!(device.app.view, AppView::Library);
        assert_eq!(device.app.font_family, FontFamily::Merriweather);

        device.touch(UiAction::ListRow {
            view: AppView::Library,
            row: 0,
            toggle_expand: false,
        });
        assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
        assert_eq!(device.store.type_settings(), device.app.type_settings());
        assert_eq!(
            device.store.type_settings().family,
            FontFamily::Merriweather
        );
    }

    /// The store is in the typeface the app shows, with that pack's faces.
    fn assert_settled(device: &Device, family: FontFamily, pack: u8, file: Option<&str>) {
        assert!(!device.app.touch_relayout_pending, "{:?}", device.log);
        assert_eq!(
            (device.app.font_family, device.app.font_pack),
            (family, pack)
        );
        assert_eq!(device.store.type_settings(), device.app.type_settings());
        assert_eq!(device.store.custom_font_file(), file);
        assert_eq!(
            device.store.custom_font_available(),
            family == FontFamily::Custom
        );
    }

    #[test]
    fn changing_the_pack_mid_book_sets_the_book_again_in_it() {
        let card = two_packs();
        let mut device = on_the_type_sheet(&card);
        device.choose_type(typeface(SettingValue::FontFamily(FontFamily::Merriweather)));
        assert_settled(&device, FontFamily::Merriweather, 0, None);

        device.choose_type(typeface(SettingValue::FontFamily(FontFamily::Custom)));
        assert_settled(&device, FontFamily::Custom, 0, Some("ALPHA.FNT"));
        let bare = (
            device.store.custom_font_identity(),
            device.store.page_fingerprint(device.app.page),
            lines(&device),
        );
        assert_eq!(bare.0, ui::custom_font::layout_identity(BARE));

        device.choose_type(typeface(SettingValue::FontPack(1)));
        assert_settled(&device, FontFamily::Custom, 1, Some("BRAVO.FNT"));
        assert_eq!(
            device.store.custom_font_identity(),
            ui::custom_font::layout_identity(KERNED)
        );
        assert_ne!(device.store.page_fingerprint(device.app.page), bare.1);

        // Back in the first pack, the book is set as it was.
        device.choose_type(typeface(SettingValue::FontFamily(FontFamily::Custom)));
        assert_settled(&device, FontFamily::Custom, 0, Some("ALPHA.FNT"));
        assert_eq!(lines(&device), bare.2);

        // The choice is what the next boot restores.
        device.choose_type(typeface(SettingValue::FontPack(1)));
        device.sleep();
        let woken = Device::wake(&card);
        assert_eq!(
            (woken.app.font_family, woken.app.font_pack),
            (FontFamily::Custom, 1)
        );
    }

    /// Literata picked on the sheet after another typeface is a choice, even
    /// when the boot could not list the saved pack.
    #[test]
    fn literata_picked_after_an_unlisted_boot_is_saved() {
        let card = two_packs();
        let mut device = on_the_type_sheet(&card);
        device.choose_type(typeface(SettingValue::FontPack(1)));
        device.sleep();
        card.disk.refuse_reads_with_magic(Some(*FONT_PACK_MAGIC));
        let mut device = on_the_type_sheet(&card);
        card.disk.refuse_reads_with_magic(None);
        assert_settled(&device, FontFamily::Literata, 0, None);
        for family in [FontFamily::Merriweather, FontFamily::Literata] {
            device.choose_type(typeface(SettingValue::FontFamily(family)));
            assert_settled(&device, family, 0, None);
        }
        device.sleep();
        let woken = Device::wake(&card);
        assert_eq!(woken.app.font_packs(), 2);
        assert_eq!(woken.app.font_family, FontFamily::Literata);
    }

    /// The pages of the book in the pack at `pack`, chosen with nothing
    /// else under way.
    fn settled_lines(pack: u8) -> Vec<String> {
        let mut device = on_the_type_sheet(&two_packs());
        device.choose_type(typeface(match pack {
            0 => SettingValue::FontFamily(FontFamily::Custom),
            pack => SettingValue::FontPack(pack),
        }));
        lines(&device)
    }

    /// The Type sheet over a book in the pack `BRAVO.FNT`, the only one on
    /// the card, with a new size chosen and its relayout still owed.
    fn relayout_owed_in_bravo(value: UiAction) -> (Card, Device) {
        let card = card_with(&[("BRAVO.FNT", literata_pack("Kerned Pack", KERNED, true))]);
        card.delete(&format!("BOOKS/{BOOK}"));
        card.put(&format!("BOOKS/{BOOK}"), &support::epub("Packs", 24, 424));
        let mut device = Device::wake(&card);
        device.app.font_family = FontFamily::Custom;
        device.app = device.app.with_input_model(UiInputModel::TouchFirst);
        device.app.frontlight_available = true;
        device.touch(UiAction::OpenView(AppView::Library));
        device.touch(UiAction::ListRow {
            view: AppView::Library,
            row: 0,
            toggle_expand: false,
        });
        for _ in 0..8 {
            device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
            device.touch(UiAction::ChapterNext);
        }
        assert_eq!(device.store.custom_font_file(), Some("BRAVO.FNT"));
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub));
        device.touch(UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet));
        let cache_dir = format!("READER/CACHE2/{}", card.list("READER/CACHE2")[0]);
        card.delete(&format!("{cache_dir}/CONT.BIN"));
        device.choose_type_only(value);
        device.run_queued();
        assert!(
            device
                .task
                .type_relayout_place_pending(device.host.type_relayout_request_id),
            "{:?}",
            device.log
        );
        (card, device)
    }

    /// Neither side ends up in the pack that took the old one's place.
    fn assert_not_in_alpha(device: &Device) {
        assert!(!device.app.touch_relayout_pending, "{:?}", device.log);
        assert_eq!(
            (device.app.font_family, device.app.font_pack),
            (FontFamily::Literata, 0),
            "{:?}",
            device.log
        );
        assert_ne!(device.store.custom_font_file(), Some("ALPHA.FNT"));
        assert!(!device.store.custom_font_available());
    }

    #[test]
    fn a_relayout_does_not_roll_back_into_the_pack_that_took_its_place() {
        let (card, mut device) = relayout_owed_in_bravo(UiAction::SetSetting {
            key: SettingKey::FontSize,
            value: SettingValue::FontSize(display::font::FontSize::Large),
        });
        card.put_short(
            "READER/FONTS/ALPHA.FNT",
            &literata_pack("Bare Pack", BARE, false),
        );
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.settle();
        assert_eq!(device.app.font_packs(), 2);
        assert_not_in_alpha(&device);
        assert_eq!(device.app.font_size, display::font::FontSize::Medium);

        // The book opens again in the face the app shows.
        device.touch(UiAction::Home);
        device.touch(UiAction::OpenView(AppView::Library));
        device.touch(UiAction::ListRow {
            view: AppView::Library,
            row: 0,
            toggle_expand: false,
        });
        assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
        assert!(!device.app.book_unreadable());
        assert_settled(&device, FontFamily::Literata, 0, None);
    }

    /// Put `pack` on the card and scan while the relayout is owed and the
    /// position will not save, so the refresh stops after the packs are
    /// listed and the relayout goes on. Then have the relayout fail.
    fn scan_and_fail_the_relayout(card: &Card, device: &mut Device, file: &str, pack: &[u8]) {
        let owed = |device: &Device| {
            device
                .task
                .type_relayout_place_pending(device.host.type_relayout_request_id)
        };
        card.put_short(&format!("READER/FONTS/{file}"), pack);
        let record = storage::task::record_for_persisted(&device.store, device.app.persisted());
        device.task.pending_progress = Some(record);
        device.task.pending_progress_global_only = true;
        card.disk.refuse_writes_with_magic(Some(*b"MGST"));
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.run_queued();
        assert_eq!(device.app.font_packs(), 2);
        assert_eq!(device.app.font_family, FontFamily::Merriweather);
        assert!(owed(device), "{:?}", device.log);
        for _ in 0..8 {
            if !owed(device) {
                break;
            }
            card.disk.refuse_read_in(Some(0));
            device.step_background();
        }
        card.disk.refuse_read_in(None);
        assert!(!owed(device), "{:?}", device.log);
        card.disk.refuse_writes_with_magic(None);
    }

    #[test]
    fn a_relayout_out_of_a_pack_that_moved_does_not_fail_back_into_another() {
        let (card, mut device) =
            relayout_owed_in_bravo(typeface(SettingValue::FontFamily(FontFamily::Merriweather)));
        scan_and_fail_the_relayout(
            &card,
            &mut device,
            "ALPHA.FNT",
            &literata_pack("Bare Pack", BARE, false),
        );
        assert_not_in_alpha(&device);
        assert!(device.app.book_unreadable(), "the reader is asked to retry");
    }

    #[test]
    fn a_relayout_rolls_back_into_its_pack_when_the_scan_kept_its_place() {
        let (card, mut device) =
            relayout_owed_in_bravo(typeface(SettingValue::FontFamily(FontFamily::Merriweather)));
        scan_and_fail_the_relayout(&card, &mut device, "ZEBRA.FNT", &tiny_pack("Zebra", 78));
        assert_settled(&device, FontFamily::Custom, 0, Some("BRAVO.FNT"));
        assert!(!device.app.book_unreadable());
    }

    /// A refresh that reaches the catalog scan ends the relayout itself, and
    /// the app puts its own rollback back.
    #[test]
    fn a_rescan_that_ends_a_relayout_does_not_restore_another_pack() {
        let (card, mut device) =
            relayout_owed_in_bravo(typeface(SettingValue::FontFamily(FontFamily::Merriweather)));
        card.put_short(
            "READER/FONTS/ALPHA.FNT",
            &literata_pack("Bare Pack", BARE, false),
        );
        device.send(app_core::StorageCommand::RefreshCatalog);
        device.settle();
        assert_eq!(device.app.font_packs(), 2);
        assert!(!device.app.touch_relayout_pending);
        assert_eq!(
            (device.app.font_family, device.app.font_pack),
            (FontFamily::Literata, 0)
        );
    }

    #[test]
    fn the_type_sheet_stays_shut_while_a_pack_is_being_set() {
        use app_core::ReadingOverlay;

        let mut device = on_the_type_sheet(&two_packs());
        device.choose_type_only(typeface(SettingValue::FontFamily(FontFamily::Custom)));
        // Storage runs nothing here, so the relayout is owed throughout.
        for action in [
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchHub),
            UiAction::OpenReadingOverlay(ReadingOverlay::TouchTypeSheet),
            typeface(SettingValue::FontPack(1)),
        ] {
            assert!(device.app.touch_relayout_pending);
            device.touch_only(action);
            assert!(device.app.touch_relayout_pending, "{action:?}");
            assert_eq!(device.app.reading_overlay, ReadingOverlay::None);
            assert_eq!(device.app.type_draft, None);
        }
        device.run_queued();
        device.settle();
        let pack = device.app.font_pack;
        assert_eq!(pack, 0, "one relayout at a time");
        assert_settled(
            &device,
            FontFamily::Custom,
            pack,
            Some(["ALPHA.FNT", "BRAVO.FNT"][usize::from(pack)]),
        );
        assert_eq!(
            lines(&device),
            settled_lines(pack),
            "the pages are that pack's, as if it had been chosen alone"
        );
    }
}
