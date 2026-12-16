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
use support::{epub_with_body, kerned_prose, literata_pack, Card, Device};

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

fn lines(device: &Device) -> Vec<String> {
    use ui::reading::ReadingBlocks;
    let store = &*device.store;
    (0..store.block_count())
        .map(|i| store.block_text(i).to_string())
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
    storage::book_build::load_font_pack_name(&mut device.card, &mut device.store, pack);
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
    // Twelve files that are not packs sort ahead of every pack.
    for stray in 0..12 {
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
        device.touch(typeface(SettingValue::FontFamily(FontFamily::Merriweather)));
        assert_settled(&device, FontFamily::Merriweather, 0, None);

        device.touch(typeface(SettingValue::FontFamily(FontFamily::Custom)));
        assert_settled(&device, FontFamily::Custom, 0, Some("ALPHA.FNT"));
        let bare = (
            device.store.custom_font_identity(),
            device.store.page_fingerprint(device.app.page),
            lines(&device),
        );
        assert_eq!(bare.0, ui::custom_font::layout_identity(BARE));

        device.touch(typeface(SettingValue::FontPack(1)));
        assert_settled(&device, FontFamily::Custom, 1, Some("BRAVO.FNT"));
        assert_eq!(
            device.store.custom_font_identity(),
            ui::custom_font::layout_identity(KERNED)
        );
        assert_ne!(device.store.page_fingerprint(device.app.page), bare.1);

        // Back in the first pack, the book is set as it was.
        device.touch(typeface(SettingValue::FontFamily(FontFamily::Custom)));
        assert_settled(&device, FontFamily::Custom, 0, Some("ALPHA.FNT"));
        assert_eq!(lines(&device), bare.2);

        // The choice is what the next boot restores.
        device.touch(typeface(SettingValue::FontPack(1)));
        device.sleep();
        let woken = Device::wake(&card);
        assert_eq!(
            (woken.app.font_family, woken.app.font_pack),
            (FontFamily::Custom, 1)
        );
    }

    /// The pages of the book in the pack at `pack`, chosen with nothing
    /// else under way.
    fn settled_lines(pack: u8) -> Vec<String> {
        let mut device = on_the_type_sheet(&two_packs());
        device.touch(typeface(match pack {
            0 => SettingValue::FontFamily(FontFamily::Custom),
            pack => SettingValue::FontPack(pack),
        }));
        lines(&device)
    }

    #[test]
    fn a_pack_chosen_while_another_is_being_set_is_refused() {
        let mut device = on_the_type_sheet(&two_packs());
        // Nothing runs between the two choices: the first is still owed.
        device.touch_only(typeface(SettingValue::FontFamily(FontFamily::Custom)));
        device.touch_only(typeface(SettingValue::FontPack(1)));
        device.run_queued();
        device.settle();
        // The Type sheet takes no change while a relayout is owed, so the
        // second choice is refused and the first is the one that lands.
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
