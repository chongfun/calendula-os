//! Books with pictures: the image index built beside the cache as the book
//! opens, the open page's pictures decoded before it is announced, the rest
//! of the book's while the reader is idle, and the index and packs carried
//! with a move.

mod support;

use app_core::{AppView, Button, DisplayOrientation, LibraryEvent, StorageCommand};
use display::font::{FontSize, LineSpacing};
use proto::anchor::ContentAnchor;
use proto::image::pack::{pack_file, SPOOL_FILE};
use support::{zip, Card, Device};
use ui::reading::ReadingBlocks;

const BOOK: &str = "Pictures.epub";
const HOME: &str = "BOOKS/Pictures.epub";
const MOVED: &str = "BOOKS/Art/Pictures.epub";
/// 213 x 300 greyscale: a plate, drawn as an image block.
const PLATE_PNG: &[u8] = include_bytes!("../../fixtures/images/orientation-small.png");
/// 17 x 12 greyscale: a mark small enough to stand inside a line.
const MARK_PNG: &[u8] = include_bytes!("../../fixtures/images/inline-symbol.png");

/// 75 x 75 greyscale: an initial, shown inside a line at 64 rows and as a
/// block at its own size.
const INITIAL_PNG: &[u8] = include_bytes!("../../fixtures/images/inline-initial.png");

/// A two-chapter EPUB: a plate at the start of the first chapter, a mark
/// inside a paragraph of the second, and enough text around them to run to
/// several pages. The entries are stored, as the harness's ZIP writes them.
fn picture_book() -> Vec<u8> {
    picture_book_with(MARK_PNG)
}

/// [`picture_book`], its mark drawn from `mark`.
fn picture_book_with(mark: &[u8]) -> Vec<u8> {
    picture_book_with_prefixes(
        PLATE_PNG,
        mark,
        r#"<p><img src="images/plate.png" alt="A plate"/></p>"#,
        r#"<p>A mark <img src="images/mark.png" alt="*"/> stands inside this line of the second chapter.</p>"#,
    )
}

fn picture_book_with_prefixes(plate: &[u8], mark: &[u8], first: &str, second: &str) -> Vec<u8> {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:pictures</dc:identifier><dc:title>Pictures</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="plate" href="images/plate.png" media-type="image/png"/>
    <item id="mark" href="images/mark.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="ch1"/><itemref idref="ch2"/></spine>
</package>"#;
    let nav = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Pictures</title></head>
<body><nav epub:type="toc"><ol><li><a href="ch1.xhtml">One</a></li><li><a href="ch2.xhtml">Two</a></li></ol></nav></body></html>"#;
    let paragraphs = |chapter: usize| -> String {
        (0..12)
            .map(|p| {
                format!(
                    "<p>Paragraph {p} of chapter {chapter}, with enough ordinary words to \
                     wrap across several lines of the page and fill it the way a novel \
                     does, so that the chapter runs to a few pages.</p>"
                )
            })
            .collect()
    };
    let ch1 = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>One</title></head><body>
{first}{}</body></html>"#,
        paragraphs(1)
    );
    let ch2 = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Two</title></head><body>
{second}{}</body></html>"#,
        paragraphs(2)
    );
    zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/nav.xhtml", nav.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.into_bytes()),
        ("OEBPS/ch2.xhtml", ch2.into_bytes()),
        ("OEBPS/images/plate.png", plate.to_vec()),
        ("OEBPS/images/mark.png", mark.to_vec()),
    ])
}

/// Open the book from the library, running only what the open itself
/// queues: no background slice has run when this returns.
fn open_book(device: &mut Device) {
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
}

/// The one book's cache directory.
fn cache_dir(card: &Card) -> String {
    let keys = card.list("READER/CACHE2");
    assert_eq!(keys.len(), 1, "one cache: {keys:?}");
    format!("READER/CACHE2/{}", keys[0])
}

/// The image records in a pack: each record's `(width, height)`.
fn pack_records(pack: &[u8]) -> Vec<(u16, u16)> {
    let mut records = Vec::new();
    let mut at = 0;
    while at + 16 <= pack.len() {
        let head: &[u8; 16] = pack[at..at + 16].try_into().expect("16 bytes");
        let record = proto::image::pack::PackRecord::decode(head)
            .unwrap_or_else(|| panic!("a record header at {at}"));
        records.push((record.width, record.height));
        at += record.record_len() as usize;
    }
    assert_eq!(at, pack.len(), "the pack is whole records");
    records
}

#[test]
fn a_picture_book_indexes_its_images_and_decodes_the_open_page_first() {
    let card = Card::blank();
    card.put(HOME, &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    let store = &*device.store;
    assert!(store.book_has_images(), "the book's images are indexed");
    let first = reader_cache::layout::ReaderPagePlan::new(store, 0).page();
    assert!(
        ui::reading::page_has_images(store, first),
        "the plate opens the book"
    );
    let plate = (0..store.block_count())
        .filter_map(|i| store.block(i))
        .find(|record| record.is_image())
        .expect("an image block");
    assert!(plate.image_height > 0, "layout fitted the plate: {plate:?}");

    let dir = cache_dir(&card);
    let index = card
        .read(&format!("{dir}/IMAGES.BIN"))
        .expect("the image index beside the cache");
    assert_eq!(&index[..4], b"X4IM");
    // The open decoded the page's plate before announcing it, for the
    // orientation the page is laid out in, and noted the page settled.
    let pack = card
        .read(&format!("{dir}/{}", pack_file(store.portrait())))
        .expect("the orientation's pack");
    assert_eq!(pack_records(&pack).len(), 1, "the plate, once");
    assert!(store.images_settled(0), "the open page needs no decode");
    assert!(
        !store.book_images_settled(),
        "the mark in chapter two is still to decode"
    );

    // Idle: the walk, then the rest of the book's images.
    device.settle();
    let store = &*device.store;
    assert!(
        store.book_images_settled(),
        "every image decoded while idle: {:?}",
        device.log
    );
    let pack = card
        .read(&format!("{dir}/{}", pack_file(store.portrait())))
        .expect("the pack");
    let records = pack_records(&pack);
    assert_eq!(records.len(), 2, "the plate and the mark: {records:?}");
    assert_eq!(records[1], (17, 12), "the mark at its own size");
    assert!(
        card.read(&format!("{dir}/{}", pack_file(!store.portrait())))
            .is_none(),
        "nothing decoded for the orientation the reader is not in"
    );
    assert!(
        !device.task.background_owed(&device.store, device.frame()),
        "nothing left owed"
    );
}

#[test]
fn a_press_leaves_the_open_page_to_the_idle_pass() {
    let card = Card::blank();
    card.put(HOME, &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    let dir = cache_dir(&card);
    let portrait = device.store.portrait();
    let pack = card
        .read(&format!("{dir}/{}", pack_file(portrait)))
        .expect("the pack");
    let before = pack_records(&pack).len();
    // The reader turns the page while the book is still being laid out;
    // the next page's images are decoded ahead of the frame, and the
    // picture page behind them stays decoded.
    device.press(Button::PageNext);
    device.settle();
    assert!(device.store.book_images_settled(), "{:?}", device.log);
    let pack = card
        .read(&format!("{dir}/{}", pack_file(portrait)))
        .expect("the pack");
    assert!(pack_records(&pack).len() >= before);
    assert!(
        device
            .log
            .iter()
            .any(|event| matches!(event, LibraryEvent::Loaded { .. })),
        "the book was announced"
    );
}

/// A file name whose place in the library, at `size` bytes, has the source
/// hash `target`: a full twin of the book that hashes there. The hash is
/// FNV-1a, which runs backward as well as forward, so seven letters meet in
/// the middle.
fn twin_name(target: u32, size: u32) -> String {
    use proto::library_path::BookRoot::Library;
    const PRIME: u32 = 0x0100_0193;
    let mut inverse = PRIME;
    for _ in 0..5 {
        inverse = inverse.wrapping_mul(2u32.wrapping_sub(PRIME.wrapping_mul(inverse)));
    }
    let back = |hash: u32, byte: u8| hash.wrapping_mul(inverse) ^ u32::from(byte);
    let letters = || (b'a'..=b'z').chain(b'0'..=b'9');
    // The hash once the name's first three letters are in: the hash of
    // the name alone, with the terminator and a zero size taken back out.
    let mut heads = std::collections::HashMap::new();
    for a in letters() {
        for b in letters() {
            for c in letters() {
                let head = String::from_utf8(vec![a, b, c]).expect("letters");
                let hashed = proto::cache::source_hash_at(Library, &head, 0);
                heads.insert((0..5).fold(hashed, |hash, _| back(hash, 0)), head);
            }
        }
    }
    let mut end = size
        .to_le_bytes()
        .iter()
        .rev()
        .fold(target, |hash, byte| back(hash, *byte));
    end = back(end, 0);
    end = b".epub"
        .iter()
        .rev()
        .fold(end, |hash, byte| back(hash, *byte));
    for a in letters() {
        for b in letters() {
            for c in letters() {
                for d in letters() {
                    let tail = [a, b, c, d];
                    let met = tail.iter().rev().fold(end, |hash, byte| back(hash, *byte));
                    if let Some(head) = heads.get(&met) {
                        let name = format!("{head}{}.epub", String::from_utf8_lossy(&tail));
                        assert_eq!(proto::cache::source_hash_at(Library, &name, size), target);
                        return name;
                    }
                }
            }
        }
    }
    panic!("no seven-letter twin of {target:08x}");
}

#[test]
fn a_loaded_book_moved_onto_its_twins_cache_stays_out_of_it() {
    // The two books have one size, and the second's name hashes as the first
    // will once it has moved. They then share the source hash and the byte
    // size, the only two values the store checks on an index or a pack.
    let book = picture_book();
    let twin = picture_book_with_prefixes(
        PLATE_PNG,
        MARK_PNG,
        r#"<p><img src="images/plate.png" alt="B plate"/></p>"#,
        r#"<p>A mark <img src="images/mark.png" alt="*"/> stands inside this line of the second chapter.</p>"#,
    );
    assert_eq!(twin.len(), book.len());
    let size = book.len() as u32;
    let moved = proto::cache::source_hash_at(
        proto::library_path::BookRoot::Library,
        "Art/Pictures.epub",
        size,
    );
    let twin_file = twin_name(moved, size);
    let card = Card::blank();
    card.put(HOME, &book);
    card.put(&format!("BOOKS/{twin_file}"), &twin);

    // The twin is read first, so its claim holds the directory.
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose(&twin_file);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();
    assert!(device.store.book_images_settled());
    let twin_key = proto::cache::cache_key_from(moved);
    assert_eq!(device.store.cache_key(), twin_key.as_str());
    let dir = format!("READER/CACHE2/{twin_key}");
    let held: Vec<(String, Option<Vec<u8>>)> = card
        .list(&dir)
        .into_iter()
        .map(|name| {
            let bytes = card.read(&format!("{dir}/{name}"));
            (name, bytes)
        })
        .collect();
    device.sleep();

    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    let own_key = device.store.cache_key().to_string();
    assert_ne!(own_key, twin_key.as_str());

    card.rename(HOME, MOVED);
    device.send(StorageCommand::RefreshCatalog);
    device.run_queued();
    // The moved book is still loaded, at its new place, and the scan dropped
    // its pages. Nothing may send it to the twin's index and packs, or back
    // to its departed directory.
    let loaded = device.store.loaded_book_snapshot().expect("still loaded");
    assert_eq!(loaded.path, "Art/Pictures.epub", "{:?}", device.log);
    assert_eq!(
        device.store.cache_key(),
        "",
        "the reader kept an unverified cache key after a twin blocked the move"
    );
    device.settle();

    // The twin holds the directory, so the moved book cannot open there.
    assert!(device.store.loaded_book_snapshot().is_none());
    for (name, bytes) in &held {
        assert_eq!(
            &card.read(&format!("{dir}/{name}")),
            bytes,
            "the twin's {name}"
        );
    }
}

#[test]
fn a_moved_picture_book_adopts_its_cache_key_after_a_claim_check_fault() {
    let base = Card::blank();
    base.put(HOME, &picture_book());
    let mut setup = Device::wake(&base);
    open_book(&mut setup);
    setup.settle();
    assert!(setup.store.book_images_settled());
    let expected_hash = proto::cache::source_hash_at(
        proto::library_path::BookRoot::Library,
        "Art/Pictures.epub",
        picture_book().len() as u32,
    );
    let expected_key = proto::cache::cache_key_from(expected_hash);
    let old_key = setup.store.cache_key().to_string();
    assert_ne!(old_key, expected_key.as_str());
    setup.sleep();

    // Sweep read refusals during RefreshCatalog to hit the read where the
    // carry finishes, the follow-up claim lookup faults (so follow_move clears
    // cache_key), and the owner-checked section restore still succeeds and
    // adopts the verified new key.
    let mut hit_case = false;
    let mut finished = false;
    for refusal in 0..2000u32 {
        let trial = base.duplicate();
        let mut device = Device::wake(&trial);
        open_book(&mut device);
        device.settle();
        assert_eq!(device.store.cache_key(), old_key);

        trial.rename(HOME, MOVED);
        trial.disk.refuse_read_in(Some(refusal));
        device.send(StorageCommand::RefreshCatalog);
        device.run_queued();
        let fired = !trial.disk.read_refusal_armed();
        let refused_blocks = trial.disk.last_refused_read_blocks();
        trial.disk.refuse_read_in(None);
        if !fired {
            finished = true;
            break;
        }
        if device
            .store
            .loaded_book_snapshot()
            .is_some_and(|b| b.path == "Art/Pictures.epub")
            && device.store.page_count() > 0
            && trial
                .read(&format!("READER/CACHE2/{expected_key}/IMAGES.BIN"))
                .is_some()
        {
            assert_eq!(
                device.store.cache_key(),
                expected_key.as_str(),
                "refusal {refusal}: restored reading section must adopt verified cache key"
            );
            let claim_extents = trial.file_extents(&format!(
                "READER/CACHE2/{expected_key}/{}",
                proto::cache::CACHE_CLAIM_FILE
            ));
            let refused_claim = refused_blocks.is_some_and(|(start, count)| {
                let r0 = usize::try_from(start).unwrap_or(usize::MAX) * 512;
                let r1 = r0.saturating_add(usize::try_from(count).unwrap_or(0) * 512);
                claim_extents.iter().any(|&(e0, e1)| r0 < e1 && e0 < r1)
            });
            if refused_claim {
                hit_case = true;
            }
        }
    }
    assert!(
        finished,
        "the sweep ran out before covering every read in RefreshCatalog"
    );
    assert!(
        hit_case,
        "sweep did not hit a post-carry claim-lookup fault that restored"
    );
}

#[test]
fn a_moved_picture_book_keeps_its_index_and_its_decoded_pictures() {
    let card = Card::blank();
    card.put(HOME, &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    assert!(device.store.book_images_settled());
    let dir = cache_dir(&card);
    let portrait = device.store.portrait();
    let pack_name = pack_file(portrait);
    let index_before = card.read(&format!("{dir}/IMAGES.BIN")).expect("index");
    let pack_before = card.read(&format!("{dir}/{pack_name}")).expect("pack");
    // A spool a cut decode left, which the move does not carry: the
    // departed directory's reclaim frees it.
    card.put_short(&format!("{dir}/{SPOOL_FILE}"), b"cut short");
    device.sleep();

    card.rename(HOME, MOVED);
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Art");
    device.choose(BOOK);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();

    // The cache followed the book: one directory, under the new key, with
    // the index restamped for the new identity and the packs as they were,
    // and the departed directory reclaimed, spool and all.
    let dir = cache_dir(&card);
    let index_after = card
        .read(&format!("{dir}/IMAGES.BIN"))
        .expect("the carried index");
    assert_eq!(
        index_after[64..],
        index_before[64..],
        "the entries are the ones decoded before the move"
    );
    assert_ne!(
        index_after[8..16],
        index_before[8..16],
        "the header names the new identity"
    );
    let pack_after = card.read(&format!("{dir}/{pack_name}")).expect("pack");
    assert_eq!(pack_after, pack_before, "nothing was decoded again");
    assert!(device.store.book_has_images());
    assert!(
        device.store.book_images_settled(),
        "the carried decodes count: {:?}",
        device.log
    );
}

/// A one-chapter book holding one paragraph, `text`, beside the mark.
fn marked_paragraph_book(text: &str) -> Vec<u8> {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:marks</dc:identifier><dc:title>Marks</dc:title><dc:language>en-US</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="mark" href="images/mark.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>One</title></head><body><p>{text}</p></body></html>"#
    );
    zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.into_bytes()),
        ("OEBPS/images/mark.png", MARK_PNG.to_vec()),
    ])
}

/// The lines of a justified paragraph that the page would leave ragged:
/// every line but its last, set as the drawer sets it, with an inline
/// image line judged by the inline rule.
fn ragged_lines(store: &reader_cache::store::ReaderStore) -> Vec<String> {
    let settings = store.type_settings();
    let page_box = store.page_box();
    (0..store.block_count())
        .filter(|&index| !store.paragraph_end(index))
        .filter_map(|index| {
            let record = store.block(index)?;
            let text = store.block_text(index);
            let style = store.block_style(index);
            let x =
                page_box.x_for(record.role) + ui::reading::block_first_line_indent(store, index);
            let width = ui::reading::inline_line_ink_width(text, settings, style);
            let gaps = ui::reading::justify_gap_count(text);
            if x + width >= page_box.right - ui::reading::READER_WRAP_SAFETY {
                return None;
            }
            let justified = if record.has_inline_images() {
                ui::reading::justify_inline_extra(x, width, page_box.right, gaps)
            } else {
                let space = ui::reading::word_space_width(settings, style);
                ui::reading::justify_extra(x, width, page_box.right, gaps, space)
            };
            justified.is_none().then(|| text.to_owned())
        })
        .collect()
}

/// A mark inside a justified paragraph is one of the line window's words:
/// the lines around it are broken again for the best fit, and the mark
/// comes through every repair, once, on a line marked as holding it. Each
/// paragraph here keeps a ragged line when the window lets go of its
/// words at the mark.
#[test]
fn a_mark_inside_a_justified_paragraph_rides_through_line_repair() {
    let img = r#"<img src="images/mark.png" alt="*"/>"#;
    let paragraphs = [
        (
            "They were indeed a queer-looking party that assembled on the bank, the birds \
             with draggled feathers, the animals with their fur clinging close to them, and \
             all dripping wet, cross, and uncomfortable. The first question of course was, \
             how to get dry again: they had a consultation about this, and after a few \
             minutes it seemed quite natural to Alice to find herself talking familiarly \
             with them, as if she had known them all her life. Indeed, she had quite a long \
             argument with the Lory, who at last turned sulky, and would only say, I am \
             older than you, and must know better.",
            20,
        ),
        (
            "Complete the parallelogram AEBG. Draw DH and CI parallel to AG and BG \
             respectively. Join IH, and produce it; then AB, CD and IH are concurrent, and \
             the parallelogram on the diagonal is equal to the parallelogram beside it, \
             which was to be shown. The same construction serves for every pair of \
             complements about the diagonal of any parallelogram whatever, and the proof \
             is unchanged when the figure is drawn on the other side of the line.",
            2,
        ),
    ];
    for (paragraph, at) in paragraphs {
        let mut words: Vec<&str> = paragraph.split(' ').collect();
        words.insert(at, img);
        let card = Card::blank();
        card.put(HOME, &marked_paragraph_book(&words.join(" ")));
        let mut device = Device::wake(&card);
        open_book(&mut device);
        device.settle();
        let store = &*device.store;
        assert!(store.book_has_images(), "the mark is indexed");
        let lines: Vec<&str> = (0..store.block_count())
            .map(|index| store.block_text(index))
            .collect();
        let holding: Vec<usize> = (0..lines.len())
            .filter(|&index| proto::image::token::inline_image_tokens(lines[index]).count() > 0)
            .collect();
        assert_eq!(holding.len(), 1, "the mark, on one line: {lines:?}");
        assert_eq!(
            proto::image::token::inline_image_tokens(lines[holding[0]]).count(),
            1,
            "the mark, once: {lines:?}"
        );
        for (index, line) in lines.iter().enumerate() {
            let record = store.block(index).expect("a record");
            assert_eq!(
                record.has_inline_images(),
                holding.contains(&index),
                "line {index} is marked as it holds images: {line:?}"
            );
        }
        let ragged = ragged_lines(store);
        assert!(
            ragged.is_empty(),
            "lines left ragged: {ragged:?} of {lines:?}"
        );
        let offsets: Vec<u32> = (0..lines.len())
            .map(|index| store.block_offset(index).expect("an offset"))
            .collect();
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "anchors advance line by line: {offsets:?}"
        );
    }
}

/// A book with images drops a stray U+FFFC (the mark an image token starts
/// with) from its own text in the build that first indexes its images, as
/// every later layout of it does, so the only marks its lines hold start
/// tokens.
#[test]
fn a_picture_book_drops_stray_object_marks_from_its_first_build() {
    let img = r#"<img src="images/mark.png" alt="*"/>"#;
    let card = Card::blank();
    card.put(
        HOME,
        &marked_paragraph_book(&format!(
            "A stray \u{FFFC} object mark, and a picture {img} after it."
        )),
    );
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    let store = &*device.store;
    assert!(store.book_has_images(), "the mark is indexed");
    let lines: Vec<&str> = (0..store.block_count())
        .map(|index| store.block_text(index))
        .collect();
    let marks: usize = lines
        .iter()
        .map(|line| line.matches('\u{FFFC}').count())
        .sum();
    let tokens: usize = lines
        .iter()
        .map(|line| proto::image::token::inline_image_tokens(line).count())
        .sum();
    assert_eq!(tokens, 1, "the picture: {lines:?}");
    assert_eq!(marks, tokens, "no stray mark survives: {lines:?}");
}

/// A card read refused while a picture book first opens is a storage
/// fault wherever it lands, the image index's lookups included: the open
/// does not report the chapter's text as too long.
#[test]
fn a_refused_read_during_a_picture_book_open_is_not_a_full_chapter() {
    let mut refused = 0usize;
    for probe in 0..4_000 {
        let card = Card::blank();
        card.put(HOME, &picture_book());
        let mut device = Device::wake(&card);
        device.open_library();
        device.point_at(BOOK);
        card.disk.refuse_read_in(Some(probe));
        device.press_only(Button::Confirm);
        device.run_queued();
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        if !fired {
            break;
        }
        refused += 1;
        assert_ne!(
            device.store.reader_fault(),
            reader_cache::store::ReaderFault::TooLarge,
            "probe {probe}: {:?}",
            device.log
        );
    }
    assert!(refused > 100, "the sweep reached the open: {refused}");
}

/// An image a line shows smaller than its block size is decoded at the
/// line's size by the idle pass too, which no page asks for: layout marks
/// it inline as it puts it in the line.
#[test]
fn an_initial_inside_a_line_decodes_at_the_lines_size_while_idle() {
    let card = Card::blank();
    card.put(HOME, &picture_book_with(INITIAL_PNG));
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    let store = &*device.store;
    assert!(store.book_images_settled(), "{:?}", device.log);
    let dir = cache_dir(&card);
    let pack = card
        .read(&format!("{dir}/{}", pack_file(store.portrait())))
        .expect("the pack");
    let records = pack_records(&pack);
    assert_eq!(records.len(), 2, "the plate and the initial: {records:?}");
    assert_eq!(records[1], (64, 64), "the initial at the line's size");
}

/// Gives the index at `path` the page boxes of a board with another panel,
/// as that board would have written them.
fn fit_index_to_another_board(card: &Card, path: &str) {
    let mut index = card.read(path).expect("the image index");
    for at in [16, 18, 20, 22] {
        let side = u16::from_le_bytes([index[at], index[at + 1]]);
        index[at..at + 2].copy_from_slice(&(side - 24).to_le_bytes());
    }
    let fanout = 64..64 + proto::image::index::IMAGE_FANOUT_BYTES;
    let checksum = index[..60]
        .iter()
        .chain(&index[fanout])
        .fold(0x811c_9dc5_u32, |hash, &byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
    index[60..64].copy_from_slice(&checksum.to_le_bytes());
    card.delete(path);
    card.put_short(path, &index);
}

/// How the book opens on the second board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    /// From a cache already laid out here, as after an earlier visit.
    Loaded,
    /// Laid out again from `CONT.BIN`.
    Replayed,
    /// Moved on a computer between the boards.
    Moved,
}

/// A card from a board with other page boxes shows its pictures, though no
/// build runs to make the image index again.
#[test]
fn a_picture_book_from_another_board_shows_its_pictures() {
    for arrival in [Arrival::Loaded, Arrival::Replayed, Arrival::Moved] {
        let card = Card::blank();
        card.put(HOME, &picture_book_with(INITIAL_PNG));
        let mut device = Device::wake(&card);
        open_book(&mut device);
        device.settle();
        assert!(device.store.book_images_settled(), "{arrival:?}");
        let pack_name = pack_file(device.store.portrait());
        let dir = cache_dir(&card);
        let entries_before = card.read(&format!("{dir}/IMAGES.BIN")).expect("index");
        device.sleep();
        fit_index_to_another_board(&card, &format!("{dir}/IMAGES.BIN"));

        if arrival == Arrival::Moved {
            card.rename(HOME, MOVED);
        }
        let mut device = Device::wake(&card);
        match arrival {
            Arrival::Loaded => open_book(&mut device),
            Arrival::Replayed => {
                device.app.font_size = FontSize::Large;
                open_book(&mut device);
            }
            Arrival::Moved => {
                device.open_library();
                device.choose("Art");
                device.choose(BOOK);
                assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
            }
        }
        assert!(
            device.store.images_settled(0),
            "{arrival:?}: the open decoded the plate: {:?}",
            device.log
        );
        device.settle();
        assert!(
            device.store.book_images_settled(),
            "{arrival:?}: every image decoded while idle: {:?}",
            device.log
        );

        // The other board's pack is gone, and the initial decoded at its
        // line's size, by the inline mark only a build's walk sets.
        let dir = cache_dir(&card);
        let pack = card.read(&format!("{dir}/{pack_name}")).expect("the pack");
        let records = pack_records(&pack);
        assert_eq!(records.len(), 2, "{arrival:?}: {records:?}");
        assert!(records.contains(&(64, 64)), "{arrival:?}: {records:?}");
        let entries_after = card.read(&format!("{dir}/IMAGES.BIN")).expect("index");
        assert_eq!(
            entries_after[16..24],
            entries_before[16..24],
            "{arrival:?}: the index names this board's boxes"
        );

        // Once refitted, the index is this board's: the next wake decodes
        // nothing again.
        device.sleep();
        let mut device = Device::wake(&card);
        device.settle();
        assert_eq!(
            card.read(&format!("{dir}/{pack_name}")).expect("the pack"),
            pack,
            "{arrival:?}"
        );
    }
}

/// Refitting on another board refuses to touch a cache directory held by a
/// foreign claim: neither the index nor either pack is modified.
#[test]
fn a_foreign_claim_keeps_a_cross_board_index_and_packs_untouched() {
    let card = Card::blank();
    card.put(HOME, &picture_book_with(INITIAL_PNG));
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    assert!(device.store.book_images_settled());
    let pack_name = pack_file(device.store.portrait());
    let dir = cache_dir(&card);
    let index_path = format!("{dir}/IMAGES.BIN");
    let pack_path = format!("{dir}/{pack_name}");
    let claim_path = format!("{dir}/{}", proto::cache::CACHE_CLAIM_FILE);

    fit_index_to_another_board(&card, &index_path);
    let foreign_index = card.read(&index_path).expect("index");
    let foreign_pack = card.read(&pack_path).expect("pack");

    // Reassign the cache directory's claim to another book.
    let mut claim = [0u8; proto::cache::CACHE_CLAIM_MAX_BYTES];
    let len = proto::cache::encode_cache_claim(
        proto::library_path::BookRoot::Library,
        "Twin.epub",
        false,
        &proto::cache::CacheEvidence::default(),
        &mut claim,
    )
    .expect("claim");
    card.delete(&claim_path);
    card.put_short(&claim_path, &claim[..len]);

    let index = device
        .store
        .loaded_reader_row(device.app.book_id)
        .expect("loaded book");
    let page = device.app.page;
    let scratch =
        storage::task::Host::ensure_scratch(&mut device.host, &mut device.task.epub_scratch);
    device.store.forget_settled_images();
    storage::image_session::decode_page_images(
        &mut device.card,
        &mut device.store,
        index,
        page,
        scratch,
        &|| false,
    );
    storage::image_session::decode_images_while_idle(
        &mut device.card,
        &mut device.store,
        index,
        page,
        scratch,
        storage::image_session::ImagePass::Window,
        &|| false,
    );
    storage::image_session::decode_images_while_idle(
        &mut device.card,
        &mut device.store,
        index,
        page,
        scratch,
        storage::image_session::ImagePass::Rest,
        &|| false,
    );

    assert_eq!(card.read(&index_path), Some(foreign_index));
    assert_eq!(card.read(&pack_path), Some(foreign_pack));
}

/// First cluster of `name` inside `READER/CACHE2/<key>`, if present.
fn cache_file_cluster(card: &Card, key: &str, name: &str) -> Option<embedded_sdmmc::ClusterId> {
    card.session(|root| {
        let mut dir = root.open_dir("READER").ok()?;
        dir.change_dir("CACHE2").ok()?;
        dir.change_dir(key).ok()?;
        dir.find_directory_entry(name)
            .ok()
            .map(|entry| entry.cluster)
    })
}

/// Refitting on another board settles an unsettled move carry before
/// reclaiming packs, unlinking the sibling directory's twin entry rather than
/// leaving it pointing at freed clusters.
#[test]
fn refitting_on_another_board_settles_an_unsettled_carry() {
    let base = Card::blank();
    base.put(HOME, &picture_book_with(INITIAL_PNG));
    let mut setup = Device::wake(&base);
    open_book(&mut setup);
    setup.settle();
    assert!(setup.store.book_images_settled());
    let pack_name = pack_file(setup.store.portrait());
    let dir = cache_dir(&base);
    let own_key = dir.rsplit('/').next().expect("cache key").to_string();
    let other_key = "E0000001";
    let other_dir = format!("READER/CACHE2/{other_key}");
    let entries_before = base.read(&format!("{dir}/IMAGES.BIN")).expect("index");
    setup.sleep();

    // Create a sibling directory and interrupt `move_files_in_dir` between
    // linking the pack there and unlinking it from `own_key`, so both names
    // share the same FAT cluster chain.
    base.make_short_folder(&other_dir);
    let mut split = None;
    for probe in 0..16u32 {
        let trial = base.duplicate();
        trial.disk.fail_after_writes(probe);
        trial.session(|root| {
            let mut from = root.open_dir("READER").expect("READER");
            from.change_dir("CACHE2").expect("CACHE2");
            from.change_dir(own_key.as_str()).expect("own dir");
            let mut to = root.open_dir("READER").expect("READER");
            to.change_dir("CACHE2").expect("CACHE2");
            to.change_dir(other_key).expect("other dir");
            let _ = from.move_files_in_dir(&to, &[pack_name]);
        });
        let fired = trial.disk.failed();
        let clean = trial.duplicate();
        if let (Some(a), Some(b)) = (
            cache_file_cluster(&clean, &own_key, pack_name),
            cache_file_cluster(&clean, other_key, pack_name),
        ) {
            assert_eq!(a, b, "pack must share one cluster chain");
            split = Some((clean, a));
            break;
        }
        if !fired {
            break;
        }
    }
    let (card, shared_cluster) = split.expect("no cut left the pack under both keys");
    let forward_marker = format!("{dir}/{other_key}.MVD");
    let back_marker = format!("{other_dir}/{own_key}.LNK");
    card.put_short(&forward_marker, &[]);
    card.put_short(&back_marker, &[]);
    fit_index_to_another_board(&card, &format!("{dir}/IMAGES.BIN"));

    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    assert!(device.store.book_images_settled(), "{:?}", device.log);

    assert_eq!(card.read(&forward_marker), None, "forward marker settled");
    assert_eq!(card.read(&back_marker), None, "back marker settled");
    assert_eq!(
        cache_file_cluster(&card, other_key, pack_name),
        None,
        "twin pack entry unlinked before reclaiming {shared_cluster:?}"
    );
    let entries_after = card.read(&format!("{dir}/IMAGES.BIN")).expect("index");
    assert_eq!(
        entries_after[16..24],
        entries_before[16..24],
        "the index names this board's boxes"
    );
}

/// A power cut that tears sector 0 of `IMAGES.BIN` during a refit recovers
/// from `IMGREF.TMP` on the next open — including after a second interruption
/// during recovery — while `BOOK.BIN` and `CONT.BIN` stay intact. A torn
/// `IMGREF.TMP` written before sector 0 is overwritten is discarded and the
/// refit runs again.
#[test]
fn a_torn_refit_header_recovers_including_after_a_second_interruption() {
    let base = Card::blank();
    base.put(HOME, &picture_book_with(INITIAL_PNG));
    let mut setup = Device::wake(&base);
    open_book(&mut setup);
    setup.settle();
    assert!(setup.store.book_images_settled());
    let pack_name = pack_file(setup.store.portrait());
    let dir = cache_dir(&base);
    let index_path = format!("{dir}/IMAGES.BIN");
    let stage_path = format!("{dir}/{}", proto::image::index::IMAGE_REFIT_FILE);
    let pack_path = format!("{dir}/{pack_name}");
    let book_path = format!("{dir}/BOOK.BIN");
    let cont_path = format!("{dir}/CONT.BIN");
    let entries_before = base.read(&index_path).expect("index");
    let book_before = base.read(&book_path).expect("BOOK.BIN");
    let cont_before = base.read(&cont_path).expect("CONT.BIN");
    setup.sleep();

    fit_index_to_another_board(&base, &index_path);
    let old_header_index = base.read(&index_path).expect("old index");

    // Sweep write-fault points during the first refit to capture a real
    // `IMGREF.TMP` left behind before sector 0 of `IMAGES.BIN` is committed.
    let try_open = |device: &mut Device| {
        device.open_library();
        device.point_at(BOOK);
        device.press_only(Button::Confirm);
        device.run_queued();
    };
    let mut interrupted = None;
    for probe in 0..32u32 {
        let trial = base.duplicate();
        trial.disk.fail_after_writes(probe);
        let mut device = Device::wake(&trial);
        try_open(&mut device);
        let fired = trial.disk.failed();
        let clean = trial.duplicate();
        if clean
            .read(&stage_path)
            .is_some_and(|stage| stage.len() == proto::image::index::IMAGE_REFIT_BYTES)
            && clean
                .read(&index_path)
                .is_some_and(|idx| idx[16..24] != entries_before[16..24])
        {
            interrupted = Some(clean);
            break;
        }
        if !fired {
            break;
        }
    }
    let card = interrupted.expect("no write fault left a complete IMGREF.TMP before commit");
    let stage_bytes = card.read(&stage_path).expect("IMGREF.TMP");

    // Tear sector 0 of `IMAGES.BIN` (mix old bytes and corrupted bytes so the
    // header checksum fails instead of reading as `Stale`).
    let tear_sector_0 = |card: &Card| {
        let mut torn = card.read(&index_path).expect("index");
        torn[..256].copy_from_slice(&old_header_index[..256]);
        torn[0..4].copy_from_slice(b"X4\xff\x00");
        torn[16..24].fill(0xaa);
        card.delete(&index_path);
        card.put_short(&index_path, &torn);
    };
    tear_sector_0(&card);

    // First recovery attempt is interrupted by a write fault during replay;
    // `IMGREF.TMP` must remain intact so the next open can recover.
    let failed_recovery = card.duplicate();
    failed_recovery.disk.fail_after_writes(0);
    {
        let mut device = Device::wake(&failed_recovery);
        try_open(&mut device);
        assert!(failed_recovery.disk.failed());
    }
    let after_second_cut = failed_recovery.duplicate();
    assert_eq!(
        after_second_cut.read(&stage_path),
        Some(stage_bytes),
        "IMGREF.TMP survives a second interruption"
    );
    tear_sector_0(&after_second_cut);

    // Final recovery attempt succeeds with `BOOK.BIN` and `CONT.BIN` untouched.
    let mut device = Device::wake(&after_second_cut);
    open_book(&mut device);
    device.settle();
    assert!(device.store.book_images_settled(), "{:?}", device.log);
    assert_eq!(
        after_second_cut.read(&stage_path),
        None,
        "IMGREF.TMP removed"
    );
    assert_eq!(after_second_cut.read(&book_path), Some(book_before));
    assert_eq!(after_second_cut.read(&cont_path), Some(cont_before));
    let entries_after = after_second_cut.read(&index_path).expect("index");
    assert_eq!(entries_after[16..24], entries_before[16..24]);
    let pack = after_second_cut.read(&pack_path).expect("pack");
    let records = pack_records(&pack);
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(records.contains(&(64, 64)), "{records:?}");

    // A torn/truncated `IMGREF.TMP` left before sector 0 was modified is
    // discarded and the refit completes cleanly.
    let torn_stage_card = base.duplicate();
    torn_stage_card.put_short(&stage_path, b"X4IM\x04\x00torn");
    let mut device = Device::wake(&torn_stage_card);
    open_book(&mut device);
    device.settle();
    assert!(device.store.book_images_settled(), "{:?}", device.log);
    assert_eq!(torn_stage_card.read(&stage_path), None);
    let entries_after = torn_stage_card.read(&index_path).expect("index");
    assert_eq!(entries_after[16..24], entries_before[16..24]);
    let pack = torn_stage_card.read(&pack_path).expect("pack");
    let records = pack_records(&pack);
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(records.contains(&(64, 64)), "{records:?}");
}

/// Refitting checks cancellation before and during the entry walk, leaving
/// sector 0 and `IMGREF.TMP` untouched so the next pass completes the refit.
#[test]
fn refitting_gives_way_to_a_press_and_resumes_on_the_next_pass() {
    let card = Card::blank();
    card.put(HOME, &picture_book_with(INITIAL_PNG));
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    assert!(device.store.book_images_settled());
    let dir = cache_dir(&card);
    let index_path = format!("{dir}/IMAGES.BIN");
    let stage_path = format!("{dir}/{}", proto::image::index::IMAGE_REFIT_FILE);
    let entries_before = card.read(&index_path).expect("index");

    fit_index_to_another_board(&card, &index_path);
    let stale_index = card.read(&index_path).expect("stale index");

    let index = device
        .store
        .loaded_reader_row(device.app.book_id)
        .expect("loaded book");
    let page = device.app.page;
    let scratch =
        storage::task::Host::ensure_scratch(&mut device.host, &mut device.task.epub_scratch);
    device.store.forget_settled_images();

    assert!(
        !storage::image_session::decode_page_images(
            &mut device.card,
            &mut device.store,
            index,
            page,
            scratch,
            &|| true,
        ),
        "request pass yields immediately to a press"
    );
    assert_eq!(card.read(&index_path), Some(stale_index.clone()));
    assert_eq!(card.read(&stage_path), None);

    let end = storage::image_session::decode_images_while_idle(
        &mut device.card,
        &mut device.store,
        index,
        page,
        scratch,
        storage::image_session::ImagePass::Window,
        &|| true,
    );
    assert!(end.pressed && !end.finished, "{end:?}");
    assert_eq!(card.read(&index_path), Some(stale_index));
    assert_eq!(card.read(&stage_path), None);

    let end = storage::image_session::decode_images_while_idle(
        &mut device.card,
        &mut device.store,
        index,
        page,
        scratch,
        storage::image_session::ImagePass::Rest,
        &|| false,
    );
    assert!(end.finished && !end.pressed, "{end:?}");
    assert!(device.store.book_images_settled());
    assert_eq!(card.read(&stage_path), None);
    let entries_after = card.read(&index_path).expect("index");
    assert_eq!(entries_after[16..24], entries_before[16..24]);
}

/// If a refit tore sector 0 of `IMAGES.BIN` after `IMGREF.TMP` landed and the
/// user then moves the EPUB on a computer, the carry recovers `IMGREF.TMP`
/// under the departed identity before moving and restamping `IMAGES.BIN`, so
/// the moved book opens with its pictures intact.
#[test]
fn a_torn_refit_header_recovers_across_a_move() {
    let base = Card::blank();
    base.put(HOME, &picture_book_with(INITIAL_PNG));
    let mut setup = Device::wake(&base);
    open_book(&mut setup);
    setup.settle();
    assert!(setup.store.book_images_settled());
    let pack_name = pack_file(setup.store.portrait());
    let old_dir = cache_dir(&base);
    let old_index_path = format!("{old_dir}/IMAGES.BIN");
    let old_stage_path = format!("{old_dir}/{}", proto::image::index::IMAGE_REFIT_FILE);
    let entries_before = base.read(&old_index_path).expect("index");
    setup.sleep();

    fit_index_to_another_board(&base, &old_index_path);
    let old_header_index = base.read(&old_index_path).expect("old index");

    let try_open = |device: &mut Device| {
        device.open_library();
        device.point_at(BOOK);
        device.press_only(Button::Confirm);
        device.run_queued();
    };
    let mut interrupted = None;
    for probe in 0..32u32 {
        let trial = base.duplicate();
        trial.disk.fail_after_writes(probe);
        let mut device = Device::wake(&trial);
        try_open(&mut device);
        let fired = trial.disk.failed();
        let clean = trial.duplicate();
        if clean
            .read(&old_stage_path)
            .is_some_and(|stage| stage.len() == proto::image::index::IMAGE_REFIT_BYTES)
            && clean
                .read(&old_index_path)
                .is_some_and(|idx| idx[16..24] != entries_before[16..24])
        {
            interrupted = Some(clean);
            break;
        }
        if !fired {
            break;
        }
    }
    let card = interrupted.expect("no write fault left a complete IMGREF.TMP before commit");

    // Tear sector 0 of `IMAGES.BIN` so only `IMGREF.TMP` can repair it.
    let mut torn = card.read(&old_index_path).expect("index");
    torn[..256].copy_from_slice(&old_header_index[..256]);
    torn[0..4].copy_from_slice(b"X4\xff\x00");
    torn[16..24].fill(0xaa);
    card.delete(&old_index_path);
    card.put_short(&old_index_path, &torn);

    card.rename(HOME, MOVED);
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Art");
    device.choose(BOOK);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();
    assert!(device.store.book_images_settled(), "{:?}", device.log);

    assert_eq!(card.read(&old_stage_path), None, "old IMGREF.TMP cleared");
    let new_dir = format!("READER/CACHE2/{}", device.store.cache_key());
    assert_ne!(new_dir, old_dir, "move carried to a new cache dir");
    assert_eq!(
        card.read(&format!(
            "{new_dir}/{}",
            proto::image::index::IMAGE_REFIT_FILE
        )),
        None
    );
    let entries_after = card.read(&format!("{new_dir}/IMAGES.BIN")).expect("index");
    assert_eq!(entries_after[16..24], entries_before[16..24]);
    let pack = card.read(&format!("{new_dir}/{pack_name}")).expect("pack");
    let records = pack_records(&pack);
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(records.contains(&(64, 64)), "{records:?}");
}

/// A rebuild in `open_book_images` fails closed (`CardFault`) if removing a
/// stale `IMGREF.TMP` fails, so no rebuilt `IMAGES.BIN` or alt-text-only
/// `BOOK.BIN` is ever published while `IMGREF.TMP` lingers on the card.
#[test]
fn a_rebuild_fails_closed_when_stale_refit_stage_cannot_be_removed() {
    let base = Card::blank();
    base.put(HOME, &picture_book_with(INITIAL_PNG));
    let mut setup = Device::wake(&base);
    open_book(&mut setup);
    setup.settle();
    assert!(setup.store.book_images_settled());
    let pack_name = pack_file(setup.store.portrait());
    let dir = cache_dir(&base);
    let index_path = format!("{dir}/IMAGES.BIN");
    let stage_path = format!("{dir}/{}", proto::image::index::IMAGE_REFIT_FILE);
    let book_path = format!("{dir}/BOOK.BIN");
    let cont_path = format!("{dir}/CONT.BIN");
    setup.sleep();

    fit_index_to_another_board(&base, &index_path);
    let try_open = |device: &mut Device| {
        device.open_library();
        device.point_at(BOOK);
        device.press_only(Button::Confirm);
        device.run_queued();
    };
    let mut staged = None;
    for probe in 0..32u32 {
        let trial = base.duplicate();
        trial.disk.fail_after_writes(probe);
        let mut device = Device::wake(&trial);
        try_open(&mut device);
        let fired = trial.disk.failed();
        let clean = trial.duplicate();
        if clean
            .read(&stage_path)
            .is_some_and(|s| s.len() == proto::image::index::IMAGE_REFIT_BYTES)
        {
            staged = Some(clean);
            break;
        }
        if !fired {
            break;
        }
    }
    let card = staged.expect("no write fault captured a valid IMGREF.TMP");

    // Force a full rebuild with a corrupt `IMAGES.BIN` and no `BOOK.BIN`/`CONT.BIN`.
    card.delete(&book_path);
    card.delete(&cont_path);
    let mut corrupt = card.read(&index_path).expect("index");
    corrupt[0..4].copy_from_slice(b"BAD!");
    card.delete(&index_path);
    card.put_short(&index_path, &corrupt);

    // The lasting fault stops the card at each write in turn. The passing one
    // lets later writes land, so a build that went on without its pictures
    // would publish `BOOK.BIN`.
    for fault in ["lasting", "passing"] {
        let mut hit_stage_gate = None;
        for probe in 0..64u32 {
            let trial = card.duplicate();
            if fault == "passing" {
                trial.disk.refuse_write_after(probe);
            } else {
                trial.disk.fail_after_writes(probe);
            }
            let mut device = Device::wake(&trial);
            try_open(&mut device);
            let fired = trial.disk.failed();
            let clean = trial.duplicate();
            let stage_present = clean.read(&stage_path).is_some();
            let index_bytes = clean.read(&index_path);
            let has_valid_magic = index_bytes
                .as_deref()
                .is_some_and(|b| b.starts_with(&proto::image::index::IMAGE_INDEX_MAGIC));
            assert!(
                !(stage_present && has_valid_magic),
                "{fault} {probe}: rebuilt IMAGES.BIN published while IMGREF.TMP still exists"
            );
            if stage_present {
                assert_eq!(
                    clean.read(&book_path),
                    None,
                    "{fault} {probe}: must not publish BOOK.BIN while IMGREF.TMP still exists"
                );
                if index_bytes.as_deref().is_some_and(|b| b.is_empty()) {
                    hit_stage_gate = Some(clean);
                }
            }
            if !fired {
                break;
            }
        }
        let gated = hit_stage_gate
            .unwrap_or_else(|| panic!("{fault}: no write fault refused the IMGREF.TMP removal"));

        // A subsequent healthy open removes `IMGREF.TMP`, rebuilds `IMAGES.BIN`,
        // and decodes all pictures.
        let mut device = Device::wake(&gated);
        open_book(&mut device);
        device.settle();
        assert!(device.store.book_images_settled(), "{:?}", device.log);
        assert_eq!(gated.read(&stage_path), None);
        let pack = gated.read(&format!("{dir}/{pack_name}")).expect("pack");
        let records = pack_records(&pack);
        assert_eq!(records.len(), 2, "{records:?}");
        assert!(records.contains(&(64, 64)), "{records:?}");
    }
}

/// Whether the book's published index says it has images.
fn book_index_has_images(card: &Card) -> bool {
    let book = card
        .read(&format!("{}/BOOK.BIN", cache_dir(card)))
        .expect("BOOK.BIN");
    let header: &[u8; proto::cache::BOOK_V2_HEADER_BYTES] = book
        [..proto::cache::BOOK_V2_HEADER_BYTES]
        .try_into()
        .expect("a header");
    proto::cache::decode_book_v2_header(header)
        .expect("a header that decodes")
        .has_images
}

/// Back to a type size whose sections are still on the card, the book is
/// put back together from them (the reindex path) and its index keeps
/// saying it has images, in the store and on the card.
#[test]
fn a_picture_book_reindexed_for_an_earlier_layout_keeps_its_images() {
    let card = Card::blank();
    card.put(HOME, &picture_book());
    for (pass, size) in [FontSize::Medium, FontSize::Large, FontSize::Medium]
        .into_iter()
        .enumerate()
    {
        let mut device = Device::wake(&card);
        device.app.font_size = size;
        open_book(&mut device);
        device.settle();
        assert!(
            device.store.book_has_images(),
            "pass {pass} {size:?}: the store says the book has images: {:?}",
            device.log
        );
        assert!(
            book_index_has_images(&card),
            "pass {pass} {size:?}: BOOK.BIN says so"
        );
        device.sleep();
    }
}

/// Use the larger orientation marker so the plate takes a page of its own
/// in landscape. Neither the plate in chapter one nor the prose and inline
/// image after a plate are at the start of their spine item.
fn picture_book_for_places() -> Vec<u8> {
    picture_book_with_prefixes(
        include_bytes!("../../fixtures/images/orientation-test.png"),
        MARK_PNG,
        r#"<p>Before the plate.</p><p><img src="images/plate.png" alt="A plate"/></p><p>After the plate.</p>"#,
        r#"<p><img src="images/plate.png" alt="A plate"/></p><p>A mark <img src="images/mark.png" alt="*"/> stands inside this line of the second chapter.</p>"#,
    )
}

#[derive(Clone, Copy, Debug)]
enum PicturePlace {
    Plate,
    AfterPlate,
    InlineMark,
}

/// Inspect only the blocks on the page actually shown, not the rest of
/// the resident section (which may contain the desired image anyway).
fn picture_place_on_page(device: &Device, place: PicturePlace) -> Option<ContentAnchor> {
    let store = &*device.store;
    let start = store.anchor_for_global_page(device.app.page)?;
    let page = reader_cache::layout::ReaderPagePlan::new(store, device.app.page).page();
    let first = usize::from(page.first_block);
    for index in first..first + usize::from(page.block_count) {
        let block = store.block(index).expect("a block on the shown page");
        let text = store.block_text(index);
        let matches = match place {
            PicturePlace::Plate => {
                start.spine == 0
                    && block.is_image()
                    && proto::image::token::decode_image_token(text)
                        .is_some_and(|token| token.alt == "A plate")
            }
            PicturePlace::AfterPlate => start.spine == 0 && text.contains("After the plate."),
            PicturePlace::InlineMark => {
                start.spine == 1
                    && block.has_inline_images()
                    && proto::image::token::inline_image_tokens(text).count() == 1
            }
        };
        if matches {
            let offset = store
                .block_offset(index)
                .expect("the block's stream offset");
            return Some(ContentAnchor::at(start.spine, offset));
        }
    }
    None
}

/// Save at each kind of picture-related place and reopen at successively
/// different layouts. A page number is not the invariant: the page must
/// contain the original logical block, even if the block no longer opens it.
#[test]
fn picture_book_places_survive_relayout() {
    // The parser counts even empty blocks at paragraph boundaries. The
    // plate follows the opening boundary, 17 bytes of prose plus its block
    // separator, and the image paragraph's opening boundary (20 bytes).
    let plate = ContentAnchor::at(0, 20);
    for (place, expected) in [
        (PicturePlace::Plate, plate),
        // One byte for the plate, then two empty paragraph boundary blocks.
        (
            PicturePlace::AfterPlate,
            ContentAnchor::at(0, plate.offset + 1 + 2),
        ),
        // One opening boundary, one byte for the plate, two more boundaries.
        (PicturePlace::InlineMark, ContentAnchor::at(1, 4)),
    ] {
        let card = Card::blank();
        card.put(HOME, &picture_book_for_places());
        let mut device = Device::wake(&card);
        device.app.font_size = FontSize::Medium;
        device.app.line_spacing = LineSpacing::Normal;
        device.app.orientation = DisplayOrientation::LandscapeButtonsBottom;
        open_book(&mut device);
        device.settle();

        // Turn from the beginning until the target opens a page, so the
        // normal progress path saves that very block rather than a nearby one.
        let mut found = false;
        for _ in 0..device.store.advertised_page_count() {
            if let Some(anchor) = picture_place_on_page(&device, place) {
                assert_eq!(anchor, expected, "{place:?}: logical stream offset");
                assert_eq!(
                    device.store.anchor_for_global_page(device.app.page),
                    Some(expected),
                    "{place:?}: the target must open its original page"
                );
                assert!(device.app.page > 0, "{place:?}: not the book's start");
                found = true;
                break;
            }
            device.turn(1);
        }
        assert!(found, "{place:?}: target page not found");
        let id = device
            .store
            .loaded_book_snapshot()
            .and_then(|loaded| loaded.copy_id)
            .expect("the book has a copy id");
        device.sleep();

        for (size, spacing, orientation) in [
            (
                FontSize::Large,
                LineSpacing::Normal,
                DisplayOrientation::LandscapeButtonsBottom,
            ),
            (
                FontSize::Large,
                LineSpacing::Relaxed,
                DisplayOrientation::LandscapeButtonsBottom,
            ),
            (
                FontSize::Large,
                LineSpacing::Relaxed,
                DisplayOrientation::PortraitButtonsLeft,
            ),
        ] {
            let saved = card
                .session(|root| reader_cache::files::read_place(root, id))
                .found()
                .expect("the saved place");
            assert_eq!(saved.anchor, expected, "{place:?}: persisted anchor");

            let mut device = Device::wake(&card);
            device.app.font_size = size;
            device.app.line_spacing = spacing;
            device.app.orientation = orientation;
            open_book(&mut device);
            device.settle();

            assert_eq!(device.app.view, AppView::Reading);
            assert!(!device.app.book_unreadable());
            assert_eq!(device.store.type_settings().size, size);
            assert_eq!(device.store.type_settings().spacing, spacing);
            assert_eq!(device.store.portrait(), app_core::is_portrait(orientation));
            assert_eq!(
                picture_place_on_page(&device, place),
                Some(expected),
                "{place:?} under {size:?}, {spacing:?}, {orientation:?}, page {}",
                device.app.page
            );
            device.sleep();
        }
    }
}

/// Clearing a picture book's cache from the Library's actions sheet takes
/// its image index, both packs and a spool an interrupted decode left,
/// with the rest of the cache.
#[test]
fn clearing_a_picture_books_cache_takes_its_image_files() {
    let card = Card::blank();
    card.put(HOME, &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    let dir = cache_dir(&card);
    let portrait = device.store.portrait();
    assert!(
        card.read(&format!("{dir}/IMAGES.BIN")).is_some(),
        "an index"
    );
    assert!(
        card.read(&format!("{dir}/{}", pack_file(portrait)))
            .is_some(),
        "a pack"
    );
    card.put_short(&format!("{dir}/{SPOOL_FILE}"), b"cut short");
    // The other orientation's pack, as reading turned would leave it.
    card.put_short(&format!("{dir}/{}", pack_file(!portrait)), b"X4PK");
    device.sleep();

    let mut device = Device::wake(&card);
    device.open_library();
    device.point_at(BOOK);
    device.press(Button::PagePrevious);
    device.press(Button::Previous);
    device.press(Button::Confirm);
    device.settle();

    let left: Vec<String> = card
        .list("READER/CACHE2")
        .iter()
        .flat_map(|key| card.list(&format!("READER/CACHE2/{key}")))
        .collect();
    assert!(
        !left
            .iter()
            .any(|file| file.starts_with("IMG") || file.starts_with("SPOOL")),
        "image files survived the clear: {left:?}"
    );
    assert!(
        !left.iter().any(|file| file == "BOOK.BIN"),
        "the cache was cleared: {left:?} {:?}",
        device.log
    );
}

/// A card read refused anywhere in a picture book's first open, probing
/// its images included, costs that open and nothing after it: opened
/// again on a sound card, the book shows its mark as an image, not as the
/// alt text a cache built around the fault would keep for good.
#[test]
fn a_refused_read_during_the_first_open_leaves_no_alt_text_behind() {
    let img = r#"<img src="images/mark.png" alt="ALT"/>"#;
    let book = marked_paragraph_book(&format!("A mark {img} inside a line of text."));
    let mut refused = 0usize;
    for probe in 0..4_000 {
        let card = Card::blank();
        card.put(HOME, &book);
        let mut device = Device::wake(&card);
        device.open_library();
        device.point_at(BOOK);
        card.disk.refuse_read_in(Some(probe));
        device.press_only(Button::Confirm);
        device.run_queued();
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        if !fired {
            break;
        }
        refused += 1;
        device.settle();
        device.sleep();

        let mut device = Device::wake(&card);
        open_book(&mut device);
        device.settle();
        let store = &*device.store;
        let lines: Vec<&str> = (0..store.block_count())
            .map(|index| store.block_text(index))
            .collect();
        let tokens: usize = lines
            .iter()
            .map(|line| proto::image::token::inline_image_tokens(line).count())
            .sum();
        assert_eq!(tokens, 1, "probe {probe}: the mark as an image: {lines:?}");
        assert!(
            !lines.iter().any(|line| line.contains("ALT")),
            "probe {probe}: no alt text: {lines:?}"
        );
    }
    assert!(refused > 50, "the sweep reached the open: {refused}");
}

/// 64×64 multi-scan progressive (`SOF2`) JPEG: DC = 0 across all blocks, AC[1] = +15 * 32.
/// In `Fast` mode (DC-only) it decodes as flat mid-gray; in `High` mode (multi-scan AC
/// reconstruction) every 8×8 block gets strong horizontal white-to-black bars.
const PROGRESSIVE_BARS_JPG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x08, 0x20, 0x08, 0x08, 0x08, 0x08, 0x08,
    0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08,
    0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08,
    0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08,
    0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0xFF, 0xC2, 0x00, 0x0B, 0x08, 0x00, 0x40,
    0x00, 0x40, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xC4, 0x00, 0x15,
    0x10, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x04, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00,
    0x08, 0x01, 0x01, 0x10, 0x01, 0x3F, 0x00, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C,
    0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C,
    0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C,
    0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C,
    0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0x7C, 0xFF, 0xD9,
];

fn progressive_jpg_book() -> Vec<u8> {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/dc/elements/1.1/" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:prog-bars</dc:identifier><dc:title>Bars</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="bars" href="images/bars.jpg" media-type="image/jpeg"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>One</title></head><body>
<p><img src="images/bars.jpg" alt="BARS"/></p></body></html>"#;
    zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.to_vec()),
        ("OEBPS/images/bars.jpg", PROGRESSIVE_BARS_JPG.to_vec()),
    ])
}

fn cycle_images_setting(device: &mut Device, expected: app_core::ImageMode) {
    while device.app.view != AppView::Home {
        device.press(Button::Back);
    }
    device.press(Button::Next);
    assert_eq!(
        device.app.view,
        AppView::Settings,
        "Home Next opens Settings"
    );
    for _ in 0..8 {
        device.press(Button::Next);
    }
    assert_eq!(device.app.selection, 8, "row 8 is Images");
    device.press(Button::Confirm);
    assert_eq!(device.app.image_mode, expected);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Home);
}

fn cycle_margins_setting(device: &mut Device, expected: display::font::Margins) {
    while device.app.view != AppView::Home {
        device.press(Button::Back);
    }
    device.press(Button::Next);
    assert_eq!(device.app.view, AppView::Settings);
    for _ in 0..9 {
        device.press(Button::Next);
    }
    assert_eq!(device.app.selection, 9, "row 9 is Margins");
    device.press(Button::Confirm);
    assert_eq!(device.app.margins, expected);
    device.press(Button::Back);
    assert_eq!(device.app.view, AppView::Home);
}

/// The text of the page on screen, its blocks joined by spaces.
fn page_text(device: &Device) -> String {
    let store: &reader_cache::store::ReaderStore = &device.store;
    let page = reader_cache::layout::ReaderPagePlan::new(store, device.app.page).page();
    (page.first_block as usize..page.first_block as usize + page.block_count as usize)
        .map(|index| store.block_text(index))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The widest line in the resident section, measured as the page draws it.
fn widest_line(store: &reader_cache::store::ReaderStore) -> i16 {
    let settings = store.type_settings();
    let page_box = store.page_box();
    (0..store.block_count())
        .filter(|&index| !store.block(index).expect("block").is_image())
        .map(|index| {
            let record = store.block(index).expect("block");
            let x =
                page_box.x_for(record.role) + ui::reading::block_first_line_indent(store, index);
            let text = store.block_text(index);
            let style = store.block_style(index);
            x + ui::reading::inline_line_ink_width(text, settings, style) - page_box.left
        })
        .max()
        .unwrap_or(0)
}

/// The pictures on the page on screen: each one's slot and drawn size.
fn page_pictures(device: &Device) -> Vec<(u16, u16, u16)> {
    let store: &reader_cache::store::ReaderStore = &device.store;
    let page = reader_cache::layout::ReaderPagePlan::new(store, device.app.page).page();
    let mut pictures = Vec::new();
    ui::reading::for_each_page_image(store, page, |slot, width, height| {
        pictures.push((slot, width, height));
        true
    });
    pictures
}

/// A margin change re-wraps the book under the same layout key, from the
/// captured content and not from the EPUB. The place holds, the pictures
/// keep their size and their decoded pack, and Narrow comes back as it was.
#[test]
fn a_margin_change_rewraps_in_place_and_keeps_the_place_and_the_pictures() {
    use display::font::Margins;
    use ui::reading::PageBox;

    let card = Card::blank();
    card.put(HOME, &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    let portrait = device.store.portrait();
    let key = device.store.layout_key();
    let narrow_pages = device.store.advertised_page_count();
    let narrow_widest = widest_line(&device.store);
    let narrow_plates = page_pictures(&device);
    assert_eq!(narrow_plates.len(), 1, "chapter 1 opens on its plate");
    let dir = cache_dir(&card);
    let sections = format!("{dir}/SECTIONS");
    let files = card.list(&sections);
    assert!(!files.is_empty());
    let pack_path = format!("{dir}/{}", pack_file(portrait));
    let pack = card.read(&pack_path).expect("decoded pictures");

    while !page_text(&device).contains("Paragraph 0 of chapter 2") {
        assert!(device.app.page + 1 < narrow_pages, "chapter 2 prose found");
        device.press(Button::Next);
        device.settle();
    }

    // The EPUB starts with a ZIP local header. Refusing that read fails any
    // build that goes back to the book.
    card.disk.refuse_reads_with_magic(Some(*b"PK\x03\x04"));

    let mut pages = narrow_pages;
    let mut widest = narrow_widest;
    for margins in [Margins::Book, Margins::Wide] {
        cycle_margins_setting(&mut device, margins);
        device.press(Button::Confirm);
        device.settle();
        assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
        assert_eq!(device.store.type_settings().margins, margins);
        let page_box = PageBox::for_layout(portrait, margins);
        assert_eq!(device.store.page_box(), page_box);
        assert_eq!(device.store.layout_key(), key);
        assert_eq!(
            card.list(&sections),
            files,
            "the layout's files are rebuilt in place"
        );
        assert!(
            page_text(&device).contains("Paragraph 0 of chapter 2"),
            "{margins:?} keeps the place: {}",
            page_text(&device)
        );

        let now = device.store.advertised_page_count();
        assert!(now >= pages, "{margins:?}: {now} pages after {pages}");
        pages = now;
        let now_widest = widest_line(&device.store);
        assert!(now_widest <= page_box.right - page_box.left);
        assert!(now_widest < widest, "{margins:?} shortens the line");
        widest = now_widest;
    }

    assert!(pages > narrow_pages, "{pages} pages after {narrow_pages}");

    // The plate on the first page keeps its size and its decoded bytes.
    while device.app.page > 0 {
        device.press(Button::Previous);
        device.settle();
    }
    assert_eq!(page_pictures(&device), narrow_plates);
    assert_eq!(card.read(&pack_path).as_ref(), Some(&pack));

    cycle_margins_setting(&mut device, Margins::Narrow);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(device.store.page_box(), PageBox::for_portrait(portrait));
    assert_eq!(device.store.layout_key(), key);
    assert_eq!(device.store.advertised_page_count(), narrow_pages);
    assert_eq!(card.list(&sections), files);
    assert_eq!(card.read(&pack_path).as_ref(), Some(&pack));
    card.disk.refuse_reads_with_magic(None);
}

/// Margins saved with the settings come back on the next wake.
#[test]
fn saved_margins_come_back_on_wake() {
    use display::font::Margins;

    let card = Card::blank();
    card.put(HOME, &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    cycle_margins_setting(&mut device, Margins::Book);
    cycle_margins_setting(&mut device, Margins::Wide);
    device.press(Button::Confirm);
    device.settle();
    let wide_pages = device.store.advertised_page_count();
    device.sleep();

    let mut device = Device::wake(&card);
    assert_eq!(device.app.margins, Margins::Wide);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    assert_eq!(device.store.type_settings().margins, Margins::Wide);
    assert_eq!(device.store.advertised_page_count(), wide_pages);
}

/// A background build finishing under the previous margins after the reader
/// selected Book in Settings must not stamp Book onto the old page number:
/// Continue must still resolve the saved content anchor under Book margins.
#[test]
fn background_loaded_after_margin_change_still_resolves_saved_anchor() {
    use display::font::Margins;

    let card = Card::blank();
    card.put(HOME, &support::epub("Background Margins", 10, 41));
    let mut device = Device::wake(&card);
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading);
    assert!(
        device.store.book_index_is_partial(),
        "initial open must stay partial so a background build runs later"
    );

    // Move deep enough into Chapter 1 that Book margins shift the page number.
    for _ in 0..6 {
        device.press_only(Button::Next);
        device.run_queued();
    }
    let narrow_page = device.app.page;
    assert_eq!(narrow_page, 6);
    let anchor_first_block = reader_cache::layout::ReaderPagePlan::new(&device.store, narrow_page)
        .page()
        .first_block as usize;
    let anchor_line = device.store.block_text(anchor_first_block).to_owned();
    let marker = anchor_line
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(!marker.is_empty());
    let narrow_stamp =
        app_core::LayoutStamp::for_settings(device.store.type_settings(), device.store.portrait())
            .raw();
    assert_eq!(device.app.page_layout, Some(narrow_stamp));

    // Back to Home -> Settings -> change Margins to Book, staying in Settings
    // without running background slices yet.
    while device.app.view != AppView::Home {
        device.press_only(Button::Back);
        device.run_queued();
    }
    device.press_only(Button::Next);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Settings);
    for _ in 0..9 {
        device.press_only(Button::Next);
        device.run_queued();
    }
    assert_eq!(device.app.selection, 9);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.margins, Margins::Book);
    assert_eq!(device.app.page_layout, Some(narrow_stamp));

    // Finish the background build under Narrow while Settings holds Book.
    for _ in 0..500 {
        if !device.store.book_index_is_partial() {
            break;
        }
        device.step_background();
    }
    assert!(
        !device.store.book_index_is_partial(),
        "background build completed"
    );
    assert!(device.app.sd_total_pages > 0);
    assert_eq!(device.app.page, narrow_page);
    assert_eq!(
        device.app.page_layout,
        Some(narrow_stamp),
        "background Loaded from Narrow must not stamp Book"
    );
    let app_core::StorageCommand::OpenBook { resolve_place, .. } =
        app_core::open_book_command(&device.app, 0, 1, None, None, None)
    else {
        panic!("expected OpenBook");
    };
    assert!(
        resolve_place,
        "Continue must resolve the saved content anchor under Book margins"
    );

    // Return Home and press Continue: storage rebuilds under Book and lands
    // on the page holding the same text, not literal Narrow page 6.
    device.press_only(Button::Back);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Home);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.store.type_settings().margins, Margins::Book);
    let book_stamp =
        app_core::LayoutStamp::for_settings(device.store.type_settings(), device.store.portrait())
            .raw();
    assert_eq!(device.app.page_layout, Some(book_stamp));
    assert_ne!(
        device.app.page, narrow_page,
        "Book margins should move the anchor off literal page {narrow_page}"
    );
    let landed_text = page_text(&device);
    assert!(
        landed_text.contains(&marker),
        "resolved Book page {} should hold text from Narrow page {narrow_page} ({marker:?}), got {landed_text:?}",
        device.app.page
    );
}

fn read_single_image_status(device: &mut Device, path: &str) -> proto::image::index::DecodeStatus {
    use storage::card::Card as _;
    let portrait = device.store.portrait();
    let index = device.store.loaded_index.expect("loaded index");
    let entry = device.store.catalog_entry(index).expect("catalog entry");
    let source = (entry.source_hash, entry.byte_size);
    let key = device.store.cache_key();
    let hash = proto::image::path::path_hash(path);
    device
        .card
        .with_root(|root| {
            let dir = storage::book_images::book_cache_dir(root, key).expect("cache dir");
            let images = storage::book_images::open_existing_book_images(
                &dir,
                source,
                embedded_sdmmc::Mode::ReadOnly,
            )
            .expect("image index");
            let mut found = None;
            let mut scratch = [0u8; 4096];
            images
                .scan(&mut scratch, |_slot, entry| {
                    if entry.path_hash == hash {
                        found = Some(entry);
                        false
                    } else {
                        true
                    }
                })
                .expect("scan image index");
            found.expect("image entry present").decode(portrait).status
        })
        .expect("card root")
}

fn render_page_bytes(device: &mut Device, page_num: u32) -> Vec<u8> {
    use storage::card::Card as _;
    let mut fb = display::fb::Framebuffer::new();
    fb.set_frame(display::fb::FbFrame::Portrait);
    fb.clear(true);
    let page = reader_cache::layout::ReaderPagePlan::new(&device.store, page_num).page();
    let book_id = device.app.book_id;
    let mut band = [0u8; 4096];
    let store = &*device.store;
    device
        .card
        .with_root(|root| {
            storage::page_images::draw_page(
                root,
                store,
                book_id,
                page,
                &mut band,
                || 0,
                |draw_img| {
                    ui::reading::draw_reading_page_body(&mut fb, store, page, |fb, image| {
                        draw_img(fb, image)
                    });
                },
            );
        })
        .expect("card root");
    fb.bytes().to_vec()
}

#[test]
fn image_mode_display_uses_progressive_ac_and_placeholder_skips_decode() {
    let book = progressive_jpg_book();
    let card = Card::blank();
    card.put(HOME, &book);
    let mut device = Device::wake(&card);
    assert_eq!(device.app.image_mode, app_core::ImageMode::Display);

    // 1. Default Display mode: progressive JPEG decodes straight to Decoded
    // via multi-scan AC reconstruction.
    open_book(&mut device);
    device.settle();
    assert_eq!(device.store.image_mode(), 0);
    assert_eq!(
        read_single_image_status(&mut device, "OEBPS/images/bars.jpg"),
        proto::image::index::DecodeStatus::Decoded
    );
    let dir = cache_dir(&card);
    let pack = card
        .read(&format!("{dir}/{}", pack_file(device.store.portrait())))
        .expect("display pack");
    assert!(!pack.is_empty());
    let display_fb = render_page_bytes(&mut device, 0);
    let display_pages = device.store.advertised_page_count();

    // 2. Switch Display -> Placeholder: keeps identical pagination and layout
    // key, skips decoding/reading the pack, and renders a placeholder instead
    // of the decoded bitmap.
    cycle_images_setting(&mut device, app_core::ImageMode::Placeholder);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.store.image_mode(), 1);
    assert_eq!(device.store.advertised_page_count(), display_pages);
    let placeholder_fb = render_page_bytes(&mut device, 0);
    assert_ne!(
        placeholder_fb, display_fb,
        "Placeholder mode must draw placeholder outline instead of decoded pack bitmap"
    );

    // 3. Fresh card opened under Placeholder skips decoding altogether.
    let card_ph = Card::blank();
    card_ph.put(HOME, &book);
    let mut device_ph = Device::wake(&card_ph);
    cycle_images_setting(&mut device_ph, app_core::ImageMode::Placeholder);
    open_book(&mut device_ph);
    device_ph.settle();
    assert_eq!(device_ph.store.image_mode(), 1);
    assert_eq!(
        read_single_image_status(&mut device_ph, "OEBPS/images/bars.jpg"),
        proto::image::index::DecodeStatus::NotDecoded
    );
    let dir_ph = cache_dir(&card_ph);
    assert!(
        card_ph
            .read(&format!(
                "{dir_ph}/{}",
                pack_file(device_ph.store.portrait())
            ))
            .is_none(),
        "Placeholder mode must not decode an image pack"
    );

    // 4. DC-only fallbacks remain usable and do not requeue indefinitely
    // when the full AC reconstruction exceeds fixed resource limits.
    let mut entry = proto::image::index::ImageEntry {
        probe: proto::image::index::ProbeStatus::Supported,
        width: 64,
        height: 64,
        ..Default::default()
    };
    entry.portrait.status = proto::image::index::DecodeStatus::DecodedFast;
    assert!(storage::image_decode::pending_size(&entry, true).is_none());
    entry.portrait.status = proto::image::index::DecodeStatus::NotDecoded;
    assert!(storage::image_decode::pending_size(&entry, true).is_some());
    entry.portrait.status = proto::image::index::DecodeStatus::Decoded;
    assert!(storage::image_decode::pending_size(&entry, true).is_none());
}

#[test]
fn image_mode_suppress_omits_images_reflows_and_preserves_anchor() {
    let book = picture_book();
    let card = Card::blank();
    card.put(HOME, &book);
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();

    let display_pages = device.store.advertised_page_count();
    let illustrated_layout = device.store.layout_key();

    // Advance into chapter 2 so a saved place exists after the chapter-1 plate.
    let mut found_ch2_para = false;
    while device.app.page + 1 < display_pages {
        device.press(Button::Next);
        device.settle();
        let store: &reader_cache::store::ReaderStore = &device.store;
        let p = reader_cache::layout::ReaderPagePlan::new(store, device.app.page).page();
        let page_text: String = (p.first_block as usize
            ..p.first_block as usize + p.block_count as usize)
            .map(|i| store.block_text(i))
            .collect::<Vec<_>>()
            .join(" ");
        if page_text.contains("Paragraph 0 of chapter 2") {
            found_ch2_para = true;
            break;
        }
    }
    assert!(found_ch2_para, "located chapter 2 prose page under Display");

    // Display -> Placeholder keeps identical total pages and layout key.
    cycle_images_setting(&mut device, app_core::ImageMode::Placeholder);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.store.advertised_page_count(), display_pages);
    assert_eq!(device.store.layout_key(), illustrated_layout);

    // Placeholder -> Suppress removes images from layout, reduces total pages,
    // reflows text without placeholders or U+FFFC tokens, and preserves the
    // chapter-2 anchor on the active page.
    cycle_images_setting(&mut device, app_core::ImageMode::Suppress);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
    assert_eq!(device.store.image_mode(), 2);
    assert!(device.store.type_settings().suppress_images);
    let suppressed_layout = device.store.layout_key();
    assert_ne!(suppressed_layout, illustrated_layout);
    assert_ne!(suppressed_layout & 0x80, 0);
    let suppress_pages = device.store.advertised_page_count();
    assert!(
        suppress_pages < display_pages,
        "omitting PLATE_PNG must reduce total pages: suppress={suppress_pages} display={display_pages}"
    );
    let store: &reader_cache::store::ReaderStore = &device.store;
    let active_page = reader_cache::layout::ReaderPagePlan::new(store, device.app.page).page();
    assert!(!ui::reading::page_has_images(store, active_page));
    let active_text: String = (active_page.first_block as usize
        ..active_page.first_block as usize + active_page.block_count as usize)
        .map(|i| store.block_text(i))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        active_text.contains("Paragraph 0 of chapter 2"),
        "ContentAnchor restore must keep chapter 2 prose on screen after Display -> Suppress; got: {active_text}"
    );

    // Inspect all loaded blocks across every page under Suppress: no image
    // blocks, no inline image tokens, and inline image word separation is
    // preserved ("A mark stands inside").
    let mut saw_clean_inline_prose = false;
    while device.app.page > 0 {
        device.press(Button::Previous);
        device.settle();
    }
    loop {
        let store: &reader_cache::store::ReaderStore = &device.store;
        for i in 0..store.block_count() {
            let block = store.block(i).expect("block");
            assert!(!block.is_image(), "no image blocks under Suppress");
            assert!(
                !block.has_inline_images(),
                "no inline image blocks under Suppress"
            );
            let text = store.block_text(i);
            assert!(
                !text.contains('\u{FFFC}'),
                "no U+FFFC tokens under Suppress: {text:?}"
            );
            if text.contains("A mark stands inside") {
                saw_clean_inline_prose = true;
            }
        }
        if device.app.page + 1 >= suppress_pages {
            break;
        }
        device.press(Button::Next);
        device.settle();
    }
    assert!(
        saw_clean_inline_prose,
        "suppressed inline image must preserve surrounding space between 'A mark' and 'stands inside'"
    );

    // Switching Suppress -> Display restores the full illustrated pagination cleanly.
    cycle_images_setting(&mut device, app_core::ImageMode::Display);
    device.press(Button::Confirm);
    device.settle();
    assert_eq!(device.store.advertised_page_count(), display_pages);
    assert_eq!(device.store.layout_key(), illustrated_layout);

    // Fresh card opened under Suppress skips image decoding and writes no pack.
    let card_sup = Card::blank();
    card_sup.put(HOME, &book);
    let mut device_sup = Device::wake(&card_sup);
    cycle_images_setting(&mut device_sup, app_core::ImageMode::Placeholder);
    cycle_images_setting(&mut device_sup, app_core::ImageMode::Suppress);
    open_book(&mut device_sup);
    device_sup.settle();
    assert_eq!(device_sup.store.image_mode(), 2);
    assert_eq!(
        read_single_image_status(&mut device_sup, "OEBPS/images/plate.png"),
        proto::image::index::DecodeStatus::NotDecoded
    );
    let dir_sup = cache_dir(&card_sup);
    assert!(
        card_sup
            .read(&format!(
                "{dir_sup}/{}",
                pack_file(device_sup.store.portrait())
            ))
            .is_none(),
        "Suppress mode must not decode an image pack"
    );
}

#[test]
fn image_mode_suppress_preserves_content_cache_for_image_only_book() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:images-only</dc:identifier><dc:title>Images Only</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="plate" href="images/plate.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>One</title></head><body>
<p><img src="images/plate.png" alt="A plate"/></p></body></html>"#;
    let book = zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
        ("OEBPS/images/plate.png", PLATE_PNG.to_vec()),
    ]);

    let card = Card::blank();
    card.put(HOME, &book);
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    assert!(!device.app.book_unreadable());
    let display_pages = device.store.advertised_page_count();
    assert!(display_pages >= 1);

    let dir = cache_dir(&card);
    let cont_path = format!("{dir}/CONT.BIN");
    let cont_before = card
        .read(&cont_path)
        .expect("CONT.BIN captured in Display mode");

    // Switching to Suppress leaves zero pages (NoText), but must preserve
    // CONT.BIN rather than treating the empty suppressed replay as corruption.
    cycle_images_setting(&mut device, app_core::ImageMode::Placeholder);
    cycle_images_setting(&mut device, app_core::ImageMode::Suppress);
    device.press(Button::Confirm);
    device.settle();
    assert!(device.app.book_unreadable());
    assert_eq!(
        card.read(&cont_path).as_deref(),
        Some(cont_before.as_slice()),
        "CONT.BIN must remain intact after empty suppressed replay"
    );

    // Switching back to Display restores the image-only book cleanly.
    cycle_images_setting(&mut device, app_core::ImageMode::Display);
    device.press(Button::Confirm);
    device.settle();
    assert!(!device.app.book_unreadable());
    assert_eq!(device.store.advertised_page_count(), display_pages);

    // First opening an image-only EPUB in Suppress must also keep its entire
    // captured content and metadata. The existing test above enters Suppress
    // only after Display had already written both files.
    let fresh_card = Card::blank();
    fresh_card.put(HOME, &book);
    let mut fresh = Device::wake(&fresh_card);
    cycle_images_setting(&mut fresh, app_core::ImageMode::Placeholder);
    cycle_images_setting(&mut fresh, app_core::ImageMode::Suppress);
    open_book(&mut fresh);
    fresh.settle();
    assert!(fresh.app.book_unreadable());

    let fresh_dir = cache_dir(&fresh_card);
    let fresh_cont_path = format!("{fresh_dir}/CONT.BIN");
    let fresh_cont = fresh_card
        .read(&fresh_cont_path)
        .expect("fresh suppressed image-only capture preserved");
    let cont_header = proto::cache::decode_content_header(&fresh_cont).unwrap();
    assert!(
        cont_header.complete,
        "only a whole spine capture may replay"
    );
    assert!(cont_header.has_images);
    assert_eq!(cont_header.spine_count, 1);

    let metadata = fresh_card
        .read(&format!("{fresh_dir}/BOOK.BIN"))
        .expect("replay metadata retained when suppression produces no pages");
    let book_header = proto::cache::decode_book_v2_header(&metadata).unwrap();
    assert_eq!(book_header.section_count, 0);
    assert_eq!(book_header.total_pages, 0);
    assert!(book_header.title_text_bytes > 0);
    assert!(book_header.has_images);

    cycle_images_setting(&mut fresh, app_core::ImageMode::Display);
    fresh.press(Button::Confirm);
    fresh.settle();
    assert!(!fresh.app.book_unreadable());
    assert_eq!(fresh.store.advertised_page_count(), display_pages);
    assert_eq!(
        fresh_card.read(&fresh_cont_path).as_deref(),
        Some(fresh_cont.as_slice()),
        "returning to Display reuses the complete capture"
    );
}

#[test]
fn invalid_persisted_image_mode_cannot_disable_images_in_storage() {
    let card = Card::blank();
    let mut device = Device::wake(&card);
    assert_eq!(device.store.image_mode(), 0);
    assert!(!device.store.set_image_mode(3));
    assert_eq!(device.store.image_mode(), 0);
    assert!(device.store.set_image_mode(2));
    assert!(!device.store.set_image_mode(3));
    assert_eq!(device.store.image_mode(), 2);
    assert!(device.store.set_image_mode(0));
    assert_eq!(device.store.image_mode(), 0);
}

#[test]
fn illustrated_pages_keep_their_pictures_after_catalog_reordering() {
    let card = Card::blank();
    card.put("BOOKS/Shelf/Pictures.epub", &picture_book());
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();

    assert_eq!(
        read_single_image_status(&mut device, "OEBPS/images/plate.png"),
        proto::image::index::DecodeStatus::Decoded
    );
    let initial_row = device.store.loaded_index.expect("loaded book row");
    let initial_book_id = device.app.book_id;
    assert_eq!(device.app.page, 0);
    let before_fb = render_page_bytes(&mut device, 0);

    // Insert a book at /BOOKS root so BOOKS/Shelf/Pictures.epub shifts rows.
    card.put("BOOKS/A.epub", &support::epub("A", 2, 3));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    assert_ne!(
        device.store.loaded_index,
        Some(initial_row),
        "expected catalog reordering to move the loaded book row"
    );
    assert_eq!(device.app.book_id, initial_book_id);
    assert!(device.store.loaded_reader_row(initial_book_id).is_some());

    device.turn(1);
    assert!(device.app.page > 0);
    while device.app.page > 0 {
        device.press(Button::Previous);
    }
    assert_eq!(device.app.page, 0);
    let after_fb = render_page_bytes(&mut device, 0);
    assert_eq!(
        after_fb, before_fb,
        "illustrated page must still draw its decoded picture after catalog reordering"
    );
}

/// A page with a picture draws from the card through the image band, which
/// staging does not hold, so it is left to its own render. The text pages
/// around it are staged.
#[test]
fn a_page_with_images_is_not_drawn_ahead() {
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    let (mut with_images, mut text_only) = (0, 0);
    for _ in 0..6 {
        let request = device.frame().expect("a frame is up");
        let has_images = storage::views::reader_page_has_images(request, &device.store);
        assert_eq!(
            storage::views::page_can_be_staged(request, &device.store),
            !has_images,
            "page {}",
            request.page
        );
        if has_images {
            with_images += 1;
        } else {
            text_only += 1;
        }
        device.turn(1);
    }
    assert!(with_images > 0 && text_only > 0);
}

/// While a book is laid out again, the page the reader left keeps its
/// pictures, whichever typeface was chosen.
#[cfg(feature = "touch-ui")]
#[test]
fn a_page_left_for_another_typeface_still_reads_its_pictures() {
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &picture_book());
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    let left = device.frame().expect("a frame is up");
    assert!(storage::views::reader_page_has_images(left, &device.store));
    for font_pack in [0, 1] {
        let plate = app_core::RenderRequest {
            font_family: display::font::FontFamily::Custom,
            font_pack,
            ..left
        };
        assert_eq!(
            storage::views::pending_type_plate_reads_card(plate, &device.store),
            (false, true),
            "pack {font_pack}"
        );
    }
}
