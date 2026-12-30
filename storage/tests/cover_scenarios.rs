//! A book's cover thumbnail: made once by the idle pass from the image the
//! package names, kept beside the book's cache, and drawn from the card on
//! Home and the sleep screen.

mod support;

use app_core::{AppView, Button, ImageMode, RenderRequest};
use display::fb::Framebuffer;
use proto::image::cover::{
    cover_identity, fit_cover_slots, no_cover_file, CoverFile, CoverSlot, COVER_FILE,
    COVER_HEAD_BYTES, COVER_IDENTITY_BYTES, COVER_NONE_BYTES,
};
use proto::image::index::{IMAGE_ENTRIES_AT, IMAGE_ENTRY_BYTES, IMAGE_INDEX_FILE};
use std::cell::Cell;
use storage::image_decode::CoverOutcome;
use storage::task::Host;
use support::{zip, Card, Device};

const BOOK: &str = "Covered.epub";
const HOME: &str = "BOOKS/Covered.epub";
/// 213 x 300 grayscale, fits inside the primary slot and exercises scaling.
const COVER_PNG: &[u8] = include_bytes!("../../fixtures/images/orientation-small.png");
/// 448 x 672 grayscale, fills the primary 2:3 slot and exercises all four slots.
const LARGE_COVER_PNG: &[u8] = include_bytes!("../../fixtures/images/cover.png");
/// 17 x 12 grayscale: under the smallest cover worth showing.
const MARK_PNG: &[u8] = include_bytes!("../../fixtures/images/inline-symbol.png");

/// A two-chapter EPUB with a mark inside its second chapter. `cover` is the
/// file its package names as the cover image, which no chapter shows.
fn book(cover: Option<&[u8]>) -> Vec<u8> {
    let cover_item = if cover.is_some() {
        r#"<item id="front" href="images/front.png" media-type="image/png" properties="cover-image"/>"#
    } else {
        ""
    };
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:covered</dc:identifier><dc:title>Covered</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="mark" href="images/mark.png" media-type="image/png"/>
    {cover_item}
  </manifest>
  <spine><itemref idref="ch1"/><itemref idref="ch2"/></spine>
</package>"#
    );
    let nav = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Covered</title></head>
<body><nav epub:type="toc"><ol><li><a href="ch1.xhtml">One</a></li><li><a href="ch2.xhtml">Two</a></li></ol></nav></body></html>"#;
    let chapter = |number: usize, lead: &str| -> Vec<u8> {
        let paragraphs: String = (0..12)
            .map(|p| {
                format!(
                    "<p>Paragraph {p} of chapter {number}, with enough ordinary words to \
                     wrap across several lines of the page and fill it the way a novel \
                     does, so that the chapter runs to a few pages.</p>"
                )
            })
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>{number}</title></head><body>
{lead}{paragraphs}</body></html>"#
        )
        .into_bytes()
    };
    let mut entries = vec![
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf", opf.into_bytes()),
        ("OEBPS/nav.xhtml", nav.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", chapter(1, "")),
        (
            "OEBPS/ch2.xhtml",
            chapter(
                2,
                r#"<p>A mark <img src="images/mark.png" alt="*"/> stands inside this line.</p>"#,
            ),
        ),
        ("OEBPS/images/mark.png", MARK_PNG.to_vec()),
    ];
    if let Some(cover) = cover {
        entries.push(("OEBPS/images/front.png", cover.to_vec()));
    }
    zip(&entries)
}

/// An EPUB of 520 short chapters whose package names its cover last. The
/// chapters' paths fill the reader's 16 KB package arena before the cover.
fn long_book() -> Vec<u8> {
    const CHAPTERS: usize = 520;
    let cover = format!("Images/{}.png", "front".repeat(13));
    let mut manifest = String::new();
    let mut spine = String::new();
    let mut toc = String::new();
    for n in 0..CHAPTERS {
        manifest.push_str(&format!(
            r#"<item id="ch{n}" href="Text/chapter-{n:04}.xhtml" media-type="application/xhtml+xml"/>"#
        ));
        spine.push_str(&format!(r#"<itemref idref="ch{n}"/>"#));
        toc.push_str(&format!(
            r#"<li><a href="Text/chapter-{n:04}.xhtml">{n}</a></li>"#
        ));
    }
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:long</dc:identifier><dc:title>{title}</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    {manifest}
    <item id="art" href="{cover}" media-type="image/png" properties="cover-image"/>
  </manifest>
  <spine>{spine}</spine>
</package>"#,
        title = "Long ".repeat(40),
    );
    let nav = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Long</title></head>
<body><nav epub:type="toc"><ol>{toc}</ol></nav></body></html>"#
    );
    let mut entries: Vec<(String, Vec<u8>)> = vec![
        ("mimetype".into(), b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml".into(),
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf".into(), opf.into_bytes()),
        ("OEBPS/nav.xhtml".into(), nav.into_bytes()),
        (format!("OEBPS/{cover}"), COVER_PNG.to_vec()),
    ];
    for n in 0..CHAPTERS {
        let chapter = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>{n}</title></head><body><p>Chapter {n}.</p></body></html>"#
        );
        entries.push((
            format!("OEBPS/Text/chapter-{n:04}.xhtml"),
            chapter.into_bytes(),
        ));
    }
    let entries: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.clone()))
        .collect();
    zip(&entries)
}

/// Open the book and let the reader sit idle until nothing is owed.
fn read_until_idle(card: &Card) -> Device {
    let mut device = Device::wake(card);
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();
    device
}

/// The path of the one book's cover file.
fn cover_path(card: &Card) -> String {
    let keys = card.list("READER/CACHE2");
    assert_eq!(keys.len(), 1, "one cache: {keys:?}");
    format!("READER/CACHE2/{}/{COVER_FILE}", keys[0])
}

/// Take the cover file off the card, when it is there.
fn drop_cover(card: &Card, path: &str) {
    if card.read(path).is_some() {
        card.delete(path);
    }
}

/// Replace the bytes of the cache file at `path`.
fn rewrite(card: &Card, path: &str, bytes: &[u8]) {
    drop_cover(card, path);
    card.put_short(path, bytes);
}

/// The source hash and byte size of the book on screen.
fn source(device: &Device) -> (u32, u32) {
    device.store.persisted_identity(device.app.book_id)
}

/// A book whose source hash names the same cache directory as `own`.
fn twin_of(own: (u32, u32)) -> (u32, u32) {
    let twin = (own.0 ^ 0x1000_0000, own.1);
    assert_eq!(
        proto::cache::cache_key_from(twin.0),
        proto::cache::cache_key_from(own.0)
    );
    twin
}

/// Rewrites the claim beside the cover file at `path` to name a book at
/// another place, which then holds the cache directory.
fn claim_for_a_book_elsewhere(card: &Card, path: &str) {
    let mut claim = [0u8; proto::cache::CACHE_CLAIM_MAX_BYTES];
    let len = proto::cache::encode_cache_claim(
        proto::library_path::BookRoot::Library,
        "Twin.epub",
        false,
        &proto::cache::CacheEvidence::default(),
        &mut claim,
    )
    .expect("a claim");
    let claim_path = path.replace(COVER_FILE, proto::cache::CACHE_CLAIM_FILE);
    rewrite(card, &claim_path, &claim[..len]);
}

/// `file`, a whole cover file, as the book `source` would have written it.
fn stamped_for(file: &[u8], source: (u32, u32)) -> Vec<u8> {
    let mut out = file.to_vec();
    out[..COVER_IDENTITY_BYTES].copy_from_slice(&cover_identity(source));
    out
}

/// What a cover file's bytes hold for the book `source`, when they are its
/// whole cover file.
fn parse(bytes: &[u8], source: (u32, u32)) -> Option<CoverFile> {
    let n = bytes.len().min(COVER_HEAD_BYTES);
    CoverFile::read(bytes.get(..n)?, bytes.len() as u32, source)
}

/// Leave the book for Home, and return Home's frame.
fn go_home(device: &mut Device) -> RenderRequest {
    for _ in 0..3 {
        if device.app.view == AppView::Home {
            break;
        }
        device.press(Button::Back);
    }
    let request = device.frame().expect("a frame on screen");
    assert_eq!(request.view, AppView::Home);
    request
}

/// One cover pass for the loaded book, outside the storage task's idle
/// scheduling, with `gives_way` standing in for the press counter.
fn cover_pass(device: &mut Device, gives_way: &dyn Fn() -> bool) -> Option<CoverOutcome> {
    let index = device
        .store
        .loaded_reader_row(device.app.book_id)
        .expect("the book is loaded");
    let scratch = device.host.ensure_scratch(&mut device.task.epub_scratch);
    storage::image_session::make_cover_while_idle(
        &mut device.card,
        &mut device.store,
        index,
        scratch,
        gives_way,
    )
}

#[test]
fn a_cover_the_package_names_after_520_chapters_is_made() {
    let card = Card::blank();
    card.put(HOME, &long_book());
    let device = read_until_idle(&card);

    assert!(device.store.cover_settled(), "{:?}", device.log);
    let file = card.read(&cover_path(&card)).expect("the cover file");
    assert!(
        matches!(parse(&file, source(&device)), Some(CoverFile::Picture(_))),
        "a full package arena must not read as a book with no cover"
    );
}

#[test]
fn an_overflowed_manifest_or_item_tag_leaves_no_mark() {
    let pad = "x".repeat(1200);
    let make_book = |manifest_open: &str, cover_item: &str| {
        let opf = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:overflow</dc:identifier><dc:title>Overflow</dc:title><dc:language>en</dc:language>
  </metadata>
  {manifest_open}
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    {cover_item}
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#
        );
        let nav = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Overflow</title></head>
<body><nav epub:type="toc"><ol><li><a href="ch1.xhtml">One</a></li></ol></nav></body></html>"#;
        let ch1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>1</title></head>
<body><p><img src="images/front.png" alt="cover"/> Body text.</p></body></html>"#;
        let mark_item =
            r#"<item id="mark" href="images/mark.png" media-type="image/png"/>"#.to_string();
        let ch2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>2</title></head>
<body><p><img src="images/mark.png" alt="*"/> Body text.</p></body></html>"#;
        // Pad the chapter text so the book exceeds one page and builds an image index.
        let ch1 = ch1.replace(
            "Body text.",
            &"Body text with enough words to fill a page. ".repeat(40),
        );
        let opf = opf.replace(
            r#"<item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>"#,
            &format!(
                r#"<item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
    {mark_item}"#
            ),
        );
        let opf = opf.replace(
            r#"<spine><itemref idref="ch1"/></spine>"#,
            r#"<spine><itemref idref="ch1"/><itemref idref="ch2"/></spine>"#,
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
            ("OEBPS/content.opf", opf.into_bytes()),
            ("OEBPS/nav.xhtml", nav.as_bytes().to_vec()),
            ("OEBPS/ch1.xhtml", ch1.into_bytes()),
            ("OEBPS/ch2.xhtml", ch2.as_bytes().to_vec()),
            ("OEBPS/images/front.png", COVER_PNG.to_vec()),
            ("OEBPS/images/mark.png", MARK_PNG.to_vec()),
        ])
    };
    let cases = [
        (
            "overflowed item",
            "<manifest>".to_string(),
            format!(
                r#"<item id="front" data-pad="{pad}" href="images/front.png" media-type="image/png" properties="cover-image"/>"#
            ),
        ),
        (
            "overflowed manifest",
            format!(r#"<manifest data-pad="{pad}">"#),
            r#"<item id="front" href="images/front.png" media-type="image/png" properties="cover-image"/>"#.to_string(),
        ),
    ];
    // Test 1: overflowed <item> carrying cover-image opens normally, runs the
    // idle cover pass, returns CoverOutcome::Unknown (so the session settles
    // in memory without looping this open), and writes no COVER.BIN mark.
    let (name, manifest_open, cover_item) = &cases[0];
    let card = Card::blank();
    card.put(HOME, &make_book(manifest_open, cover_item));
    let mut device = read_until_idle(&card);
    assert!(
        device.store.book_has_images(),
        "{name}: test book must have images so cover pass scans OPF"
    );
    assert!(device.store.cover_settled(), "{name}");
    assert_eq!(
        card.read(&cover_path(&card)),
        None,
        "{name}: no mark written"
    );
    let outcome = cover_pass(&mut device, &|| false);
    assert_eq!(outcome, Some(CoverOutcome::Unknown), "{name}");
    assert_eq!(card.read(&cover_path(&card)), None, "{name}: still no mark");

    // Test 2: an overflowed <manifest> start tag is rejected by the OPF parser
    // at open time and leaves no cover mark; `proto::epub::tests::
    // the_cover_scan_reports_unknown_on_manifest_or_item_overflow` exercises
    // the scanner directly.
    let (name, manifest_open, cover_item) = &cases[1];
    let card = Card::blank();
    card.put(HOME, &make_book(manifest_open, cover_item));
    let device = read_until_idle(&card);
    assert!(
        device.store.loaded_reader_row(device.app.book_id).is_none(),
        "{name}: overflowed <manifest> is rejected at open time"
    );
    assert_eq!(
        card.read(&cover_path(&card)),
        None,
        "{name}: no mark written"
    );
}

#[test]
fn the_idle_pass_makes_the_cover_and_home_and_sleep_draw_it() {
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let mut device = read_until_idle(&card);
    assert!(device.store.cover_settled(), "{:?}", device.log);
    assert!(
        !device.task.background_owed(&device.store, device.frame()),
        "nothing left owed"
    );

    let file = card.read(&cover_path(&card)).expect("the cover file");
    let Some(CoverFile::Picture(set)) = parse(&file, source(&device)) else {
        panic!("a whole v3 thumbnail set: {} bytes", file.len());
    };
    let expected = fit_cover_slots(213, 300).expect("fits");
    for slot in CoverSlot::ALL {
        let (record, _) = set.slot(slot);
        assert_eq!(
            (record.width, record.height),
            expected[slot.index()],
            "{slot:?}"
        );
    }
    let home_slot = CoverSlot::for_frame(
        app_core::is_portrait(go_home(&mut device).orientation),
        false,
    );
    let (record, offset) = set.slot(home_slot);
    let rows = &file[offset as usize..offset as usize + record.rows_len() as usize];
    let stride = usize::from(record.stride);

    // Home reads the thumbnail from the card and draws it where the layout
    // left room for it, pixel for pixel.
    let request = go_home(&mut device);
    let mut plain = Framebuffer::new();
    storage::views::render(&mut plain, request, &device.store);
    let mut home = Framebuffer::new();
    assert!(storage::views::render_home_with_cover(
        &mut card.for_storage(),
        &mut home,
        request,
        &device.store
    ));
    assert_ne!(home.bytes(), plain.bytes(), "the cover changes Home");
    let at = ui::app_render::cover_rect(request, false, (record.width, record.height))
        .expect("Home shows a cover");
    for y in 0..usize::from(record.height) {
        for x in 0..usize::from(record.width) {
            let white = rows[y * stride + x / 8] & (0x80 >> (x % 8)) != 0;
            assert_eq!(
                home.pixel(usize::from(at.x) + x, usize::from(at.y) + y),
                white,
                "cover pixel ({x}, {y})"
            );
        }
    }

    // The sleep screen shows it too.
    let mut plain_sleep = Framebuffer::new();
    storage::views::render_sleep(&mut plain_sleep, request, &device.store);
    let mut sleep = Framebuffer::new();
    storage::views::render_sleep_from_card(
        &mut card.for_storage(),
        &mut sleep,
        request,
        &device.store,
    );
    assert_ne!(
        sleep.bytes(),
        plain_sleep.bytes(),
        "the cover changes the sleep screen"
    );

    // With pictures turned off, both frames are the plain ones.
    let mut hidden = request;
    hidden.image_mode = ImageMode::Placeholder;
    assert!(!storage::views::frame_may_show_cover(
        hidden,
        false,
        &device.store
    ));
    let mut frame = Framebuffer::new();
    assert!(!storage::views::render_home_with_cover(
        &mut card.for_storage(),
        &mut frame,
        hidden,
        &device.store
    ));
}

#[test]
fn home_shows_the_cover_after_a_wake_before_the_book_is_opened() {
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let mut device = read_until_idle(&card);
    go_home(&mut device);
    device.sleep();

    let mut device = Device::wake(&card);
    let request = go_home(&mut device);
    let mut home = Framebuffer::new();
    assert!(
        storage::views::render_home_with_cover(
            &mut card.for_storage(),
            &mut home,
            request,
            &device.store
        ),
        "the saved book's cover, by its identity alone"
    );
}

#[test]
fn a_scan_that_moves_the_saved_books_row_keeps_its_cover() {
    let card = Card::blank();
    card.put("BOOKS/Shelf/Covered.epub", &book(Some(COVER_PNG)));
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose(BOOK);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();
    assert!(device.store.cover_settled(), "{:?}", device.log);
    go_home(&mut device);
    device.sleep();

    let mut device = Device::wake(&card);
    go_home(&mut device);
    let row = device.store.active_index().expect("the saved book's row");

    // A book in the folder above takes the row. The app still holds the
    // saved book by the number it woke with.
    card.put("BOOKS/Aardvark.epub", &support::epub("Aardvark", 2, 3));
    device.send(app_core::StorageCommand::RefreshCatalog);
    device.run_queued();
    assert_ne!(device.store.active_index(), Some(row), "the row moved");

    let request = go_home(&mut device);
    let mut home = Framebuffer::new();
    assert!(storage::views::render_home_with_cover(
        &mut card.for_storage(),
        &mut home,
        request,
        &device.store
    ));
    let mut plain_sleep = Framebuffer::new();
    storage::views::render_sleep(&mut plain_sleep, request, &device.store);
    let mut sleep = Framebuffer::new();
    storage::views::render_sleep_from_card(
        &mut card.for_storage(),
        &mut sleep,
        request,
        &device.store,
    );
    assert_ne!(sleep.bytes(), plain_sleep.bytes(), "the sleep screen");
}

#[test]
fn a_book_the_store_does_not_hold_is_placed_by_its_catalog_record() {
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    card.put("BOOKS/Other.epub", &support::epub("Other", 2, 7));
    let mut device = read_until_idle(&card);
    assert!(device.store.cover_settled(), "{:?}", device.log);
    let covered = device.app.book_id;

    // Open the other book, so the store holds that one and not the first.
    go_home(&mut device);
    device.open_library();
    device.point_at("Other.epub");
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();
    assert_ne!(device.app.book_id, covered);
    let handle = app_core::ReaderSource::from_book_id(covered)
        .sd_index()
        .expect("a card book") as usize;
    assert!(device.store.retained_reader_snapshot(handle).is_none());

    let mut request = go_home(&mut device);
    request.book_id = covered;
    let mut home = Framebuffer::new();
    assert!(storage::views::render_home_with_cover(
        &mut card.for_storage(),
        &mut home,
        request,
        &device.store
    ));
}

#[test]
fn a_book_without_a_cover_is_marked_once_and_shows_the_plain_frames() {
    for (name, bytes) in [
        ("no cover named", book(None)),
        ("a cover too small to show", book(Some(MARK_PNG))),
        ("a cover the decoders refuse", book(Some(b"not a picture"))),
        ("no pictures at all", support::epub("Plain", 2, 7)),
    ] {
        let card = Card::blank();
        card.put(HOME, &bytes);
        let mut device = read_until_idle(&card);
        assert!(device.store.cover_settled(), "{name}: {:?}", device.log);
        let path = cover_path(&card);
        let mark = no_cover_file(source(&device));
        assert_eq!(
            card.read(&path).as_deref(),
            Some(&mark[..]),
            "{name}: the mark is the whole file"
        );

        let request = go_home(&mut device);
        let mut plain = Framebuffer::new();
        storage::views::render(&mut plain, request, &device.store);
        let mut home = Framebuffer::new();
        assert!(
            !storage::views::render_home_with_cover(
                &mut card.for_storage(),
                &mut home,
                request,
                &device.store
            ),
            "{name}"
        );
        let mut plain_sleep = Framebuffer::new();
        storage::views::render_sleep(&mut plain_sleep, request, &device.store);
        let mut sleep = Framebuffer::new();
        storage::views::render_sleep_from_card(
            &mut card.for_storage(),
            &mut sleep,
            request,
            &device.store,
        );
        assert_eq!(
            sleep.bytes(),
            plain_sleep.bytes(),
            "{name}: the plain sleep screen"
        );

        // The next time the book is read, the mark answers without a decode.
        device.sleep();
        let device = read_until_idle(&card);
        assert!(device.store.cover_settled(), "{name}");
        assert_eq!(card.read(&path).as_deref(), Some(&mark[..]), "{name}");
    }
}

#[test]
fn a_press_during_the_decode_leaves_no_file_and_the_next_pass_makes_it() {
    press_sweep(COVER_PNG, 1);
}

/// The four sizes are written to four places in the file by turns, so a press
/// can land with any of them part written.
#[test]
fn a_press_while_four_sizes_are_written_leaves_no_file() {
    press_sweep(LARGE_COVER_PNG, 23);
}

/// Presses once the pass has asked `step` times more than in the try before,
/// until a pass ends with no press.
fn press_sweep(cover: &[u8], step: usize) {
    let card = Card::blank();
    card.put(HOME, &book(Some(cover)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let made = card.read(&path).expect("the cover file");

    let mut cancelled = 0;
    let mut finished = false;
    for presses_after in (0..40_000u32).step_by(step) {
        drop_cover(&card, &path);
        let asked = Cell::new(0u32);
        let gives_way = || {
            asked.set(asked.get() + 1);
            asked.get() > presses_after
        };
        let outcome = cover_pass(&mut device, &gives_way);
        if outcome == Some(CoverOutcome::Made) {
            assert_eq!(
                card.read(&path).as_ref(),
                Some(&made),
                "after {presses_after}"
            );
            finished = true;
            break;
        }
        assert_eq!(
            outcome,
            Some(CoverOutcome::Cancelled),
            "after {presses_after}"
        );
        assert_eq!(
            card.read(&path),
            None,
            "after {presses_after}: nothing kept"
        );
        cancelled += 1;

        // The next pass, with nobody pressing, makes the whole file.
        assert_eq!(
            cover_pass(&mut device, &|| false),
            Some(CoverOutcome::Made),
            "after {presses_after}"
        );
        assert_eq!(
            card.read(&path).as_ref(),
            Some(&made),
            "after {presses_after}"
        );
    }
    assert!(cancelled > 0, "some press landed inside the pass");
    assert!(finished, "the sweep ran out before a pass went unpressed");
    let spool = path.replace(COVER_FILE, proto::image::pack::SPOOL_FILE);
    assert_eq!(card.read(&spool), None, "no spool left behind");
}

#[test]
fn a_file_that_is_not_a_whole_cover_is_made_again() {
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let made = card.read(&path).expect("the cover file");

    // The formats before this one (v1, v2 pic, v2 none), a zeroed header
    // (interrupted write), a cut record, a mark with a tail, and the
    // thumbnail and the mark of another book under the same name.
    let own = source(&device);
    let mut old_v1 = b"X4CV\x01\0\0\0".to_vec();
    old_v1.resize(40, 0xA5);
    let mut old_v2_pic = cover_identity(own).to_vec();
    old_v2_pic.extend_from_slice(
        &proto::image::pack::PackRecord::new(1, 208, 312)
            .expect("ok")
            .encode(),
    );
    old_v2_pic.resize(24 + 26 * 312, 0xFF);
    let mut old_v2_none = cover_identity(own).to_vec();
    old_v2_none.extend_from_slice(b"X4CV\x02none\0\0\0\0\0\0\0");
    let zeroed = vec![0u8; made.len()];
    let cut = made[..made.len() - 1].to_vec();
    let mut long_mark = no_cover_file(own).to_vec();
    long_mark.push(0);
    let twin = twin_of(own);
    let theirs = stamped_for(&made, twin);
    let their_mark = no_cover_file(twin).to_vec();
    for stale in [
        old_v1,
        old_v2_pic,
        old_v2_none,
        zeroed,
        cut,
        long_mark,
        theirs,
        their_mark,
    ] {
        drop_cover(&card, &path);
        card.put_short(&path, &stale);
        assert_eq!(
            cover_pass(&mut device, &|| false),
            Some(CoverOutcome::Made),
            "{} stale bytes",
            stale.len()
        );
        assert_eq!(card.read(&path).as_ref(), Some(&made));
    }
}

#[test]
fn a_card_fault_in_the_cover_pass_leaves_a_whole_file_or_none() {
    fault_sweep(COVER_PNG, 1);
}

/// A write that starts or ends inside a block reads the block first, so a
/// refused read can also stop the pass between two sizes' rows.
#[test]
fn a_card_fault_while_four_sizes_are_written_leaves_a_whole_file_or_none() {
    fault_sweep(LARGE_COVER_PNG, 7);
}

/// Refuses the pass's card read number `step` times further on than in the
/// try before, until a pass reads without a fault.
fn fault_sweep(cover: &[u8], step: usize) {
    let card = Card::blank();
    card.put(HOME, &book(Some(cover)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let made = card.read(&path).expect("the cover file");

    let mut faults = 0;
    let mut finished = false;
    for refusal in (0..40_000).step_by(step) {
        drop_cover(&card, &path);
        card.disk.refuse_read_in(Some(refusal));
        let outcome = cover_pass(&mut device, &|| false);
        let fired = !card.disk.read_refusal_armed();
        card.disk.refuse_read_in(None);
        if !fired {
            assert_eq!(outcome, Some(CoverOutcome::Made));
            assert_eq!(card.read(&path).as_ref(), Some(&made));
            finished = true;
            break;
        }
        match card.read(&path) {
            None => assert_ne!(outcome, Some(CoverOutcome::Made), "refusal {refusal}"),
            Some(file) => assert_eq!(file, made, "refusal {refusal}: {outcome:?}"),
        }
        // A book the fault hid a cover from must not be marked as having none.
        assert_ne!(outcome, Some(CoverOutcome::NoCover), "refusal {refusal}");
        faults += 1;
    }
    assert!(faults > 0, "some refused read landed inside the pass");
    assert!(
        finished,
        "the sweep ran out before a pass read without a fault"
    );
}

/// The header is the last thing written, so a card that stops taking writes
/// partway through leaves a file that reads as not made.
#[test]
fn a_card_that_stops_taking_writes_leaves_no_cover_that_reads_as_made() {
    let card = Card::blank();
    card.put(HOME, &book(Some(LARGE_COVER_PNG)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let own = source(&device);
    let made = card.read(&path).expect("the cover file");

    let mut cut = 0;
    let mut finished = false;
    for landed in (0..40_000u32).step_by(13) {
        drop_cover(&card, &path);
        card.disk.fail_after_writes(landed);
        let outcome = cover_pass(&mut device, &|| false);
        let stopped = card.disk.failed();
        card.disk.refuse_next_writes(0);
        if !stopped {
            assert_eq!(outcome, Some(CoverOutcome::Made));
            assert_eq!(card.read(&path).as_ref(), Some(&made));
            finished = true;
            break;
        }
        assert_ne!(outcome, Some(CoverOutcome::NoCover), "after {landed}");
        let file = card.read(&path);
        if outcome == Some(CoverOutcome::Made) {
            // Only a write after the cover's last one was refused.
            assert_eq!(file.as_ref(), Some(&made), "after {landed}");
        }
        if let Some(file) = file {
            assert!(
                file == made || parse(&file, own).is_none(),
                "after {landed}: {} bytes read as a cover",
                file.len()
            );
        }
        cut += 1;

        // With the card taking writes again, the next pass makes the file.
        assert_eq!(
            cover_pass(&mut device, &|| false),
            Some(CoverOutcome::Made),
            "after {landed}"
        );
        assert_eq!(card.read(&path).as_ref(), Some(&made), "after {landed}");
    }
    assert!(cut > 0, "some write was refused inside the pass");
    assert!(finished, "the sweep ran out before a pass wrote it all");
}

#[test]
fn another_books_cover_under_the_same_name_is_not_drawn() {
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let made = card.read(&path).expect("the cover file");
    let twin = twin_of(source(&device));

    let request = go_home(&mut device);
    let mut plain = Framebuffer::new();
    storage::views::render(&mut plain, request, &device.store);
    let mut plain_sleep = Framebuffer::new();
    storage::views::render_sleep(&mut plain_sleep, request, &device.store);
    for (name, theirs) in [
        ("thumbnail", stamped_for(&made, twin)),
        ("mark", no_cover_file(twin).to_vec()),
    ] {
        rewrite(&card, &path, &theirs);
        let mut home = Framebuffer::new();
        assert!(
            !storage::views::render_home_with_cover(
                &mut card.for_storage(),
                &mut home,
                request,
                &device.store
            ),
            "{name}"
        );
        let mut sleep = Framebuffer::new();
        storage::views::render_sleep_from_card(
            &mut card.for_storage(),
            &mut sleep,
            request,
            &device.store,
        );
        assert_eq!(sleep.bytes(), plain_sleep.bytes(), "{name}");
    }

    // Restore the book's own cover file, and Home draws it.
    rewrite(&card, &path, &made);
    let mut home = Framebuffer::new();
    assert!(storage::views::render_home_with_cover(
        &mut card.for_storage(),
        &mut home,
        request,
        &device.store
    ));
    assert_ne!(home.bytes(), plain.bytes());
}

#[test]
fn a_cover_whose_directory_another_book_holds_is_not_drawn() {
    // Two books at different places can share the source hash and the byte
    // size. The cover file then names both, and only the claim tells whose
    // directory it is.
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let request = go_home(&mut device);
    claim_for_a_book_elsewhere(&card, &path);

    let draws_no_cover = |device: &Device, request: RenderRequest, what: &str| {
        let store = &device.store;
        let mut home = Framebuffer::new();
        assert!(
            !storage::views::render_home_with_cover(
                &mut card.for_storage(),
                &mut home,
                request,
                store
            ),
            "{what}"
        );
        let mut plain_sleep = Framebuffer::new();
        storage::views::render_sleep(&mut plain_sleep, request, store);
        let mut sleep = Framebuffer::new();
        storage::views::render_sleep_from_card(&mut card.for_storage(), &mut sleep, request, store);
        assert_eq!(sleep.bytes(), plain_sleep.bytes(), "{what}");
    };
    // The store holds the loaded book's place.
    draws_no_cover(&device, request, "loaded");
    device.sleep();
    // After a wake, the store holds the place of the book it restored.
    let mut device = Device::wake(&card);
    let request = go_home(&mut device);
    draws_no_cover(&device, request, "after a wake");
    assert!(
        card.read(&path).is_some_and(|file| matches!(
            parse(&file, source(&device)),
            Some(CoverFile::Picture(_))
        )),
        "the file still names this book's hash and size"
    );
}

#[test]
fn a_cache_directory_another_book_holds_gets_no_cover_written() {
    for (name, bytes) in [
        ("a cover", book(Some(COVER_PNG))),
        ("no pictures at all", support::epub("Plain", 2, 7)),
    ] {
        let card = Card::blank();
        card.put(HOME, &bytes);
        let mut device = read_until_idle(&card);
        let path = cover_path(&card);
        let made = card.read(&path).expect("the cover file");
        let twin = twin_of(source(&device));

        claim_for_a_book_elsewhere(&card, &path);

        for theirs in [None, Some(stamped_for(&made, twin))] {
            drop_cover(&card, &path);
            if let Some(theirs) = &theirs {
                card.put_short(&path, theirs);
            }
            assert_eq!(
                cover_pass(&mut device, &|| false),
                Some(CoverOutcome::Unknown),
                "{name}"
            );
            assert_eq!(card.read(&path), theirs, "{name}: the holder's file");
        }
    }
}

#[test]
fn an_index_that_cannot_answer_leaves_no_mark() {
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let made = card.read(&path).expect("the cover file");
    let index_path = path.replace(COVER_FILE, IMAGE_INDEX_FILE);
    let sound = card.read(&index_path).expect("the image index");
    let entries = IMAGE_ENTRIES_AT as usize;
    let count = (sound.len() - entries) / IMAGE_ENTRY_BYTES;
    assert!(count >= 2, "the mark and the cover: {count}");

    // Every entry's hash fails its check, so no search can be trusted. Then
    // every entry's probe byte is out of range, which reads as not probed.
    let mut damaged = sound.clone();
    let mut unprobed = sound.clone();
    for slot in 0..count {
        let at = entries + slot * IMAGE_ENTRY_BYTES;
        damaged[at] ^= 0x01;
        unprobed[at + 25] = 4;
    }
    for (name, index) in [("damaged", damaged), ("unprobed", unprobed)] {
        drop_cover(&card, &path);
        rewrite(&card, &index_path, &index);
        assert_eq!(
            cover_pass(&mut device, &|| false),
            Some(CoverOutcome::Unknown),
            "{name}"
        );
        assert_eq!(card.read(&path), None, "{name}: nothing is kept");
    }

    // With the index sound again the cover is made.
    rewrite(&card, &index_path, &sound);
    assert_eq!(cover_pass(&mut device, &|| false), Some(CoverOutcome::Made));
    assert_eq!(card.read(&path).as_ref(), Some(&made));
}

#[test]
fn a_moved_books_cover_is_made_again_under_its_new_name() {
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let device = read_until_idle(&card);
    let path_before = cover_path(&card);
    let before = card.read(&path_before).expect("the cover file");
    let source_before = source(&device);
    device.sleep();

    card.rename(HOME, "BOOKS/Shelf/Covered.epub");
    let mut device = Device::wake(&card);
    device.open_library();
    device.choose("Shelf");
    device.choose(BOOK);
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
    device.settle();

    // The move carries the rest of the cache and not the cover. The idle
    // pass makes it again, for the book's new identity.
    assert!(device.store.cover_settled(), "{:?}", device.log);
    let path = cover_path(&card);
    assert_ne!(path, path_before, "one cache, under the new name");
    let after = card.read(&path).expect("the cover file");
    let now = source(&device);
    assert_ne!(now, source_before);
    assert!(matches!(parse(&after, now), Some(CoverFile::Picture(_))));
    assert_eq!(parse(&after, source_before), None);
    assert_eq!(
        after[COVER_IDENTITY_BYTES..],
        before[COVER_IDENTITY_BYTES..],
        "the same thumbnail"
    );

    let request = go_home(&mut device);
    let mut home = Framebuffer::new();
    assert!(storage::views::render_home_with_cover(
        &mut card.for_storage(),
        &mut home,
        request,
        &device.store
    ));
}

#[test]
fn large_cover_builds_all_four_distinct_slots_and_blits_each() {
    let card = Card::blank();
    card.put(HOME, &book(Some(LARGE_COVER_PNG)));
    let mut device = read_until_idle(&card);
    assert!(device.store.cover_settled(), "{:?}", device.log);

    let file = card.read(&cover_path(&card)).expect("the cover file");
    let Some(CoverFile::Picture(set)) = parse(&file, source(&device)) else {
        panic!("expected valid v3 picture cover, got {} bytes", file.len());
    };
    let expected = [
        (CoverSlot::PortraitSleep, (448, 672)),
        (CoverSlot::PortraitHome, (346, 520)),
        (CoverSlot::LandscapeSleep, (288, 432)),
        (CoverSlot::LandscapeHome, (224, 336)),
    ];
    for (slot, size) in expected {
        let (rec, _) = set.slot(slot);
        assert_eq!((rec.width, rec.height), size, "{slot:?}");
        assert!(set.is_primary(slot.index()), "{slot:?} should be distinct");
    }

    let base = go_home(&mut device);
    for orientation in [
        app_core::DisplayOrientation::PortraitButtonsLeft,
        app_core::DisplayOrientation::LandscapeButtonsBottom,
    ] {
        let mut req = base;
        req.orientation = orientation;
        for sleep in [false, true] {
            let slot = CoverSlot::for_frame(app_core::is_portrait(orientation), sleep);
            let (rec, offset) = set.slot(slot);
            let rows = &file[offset as usize..offset as usize + rec.rows_len() as usize];
            let stride = usize::from(rec.stride);
            let at = ui::app_render::cover_rect(req, sleep, (rec.width, rec.height))
                .expect("slot fits frame");
            let mut fb = Framebuffer::new();
            if sleep {
                storage::views::render_sleep_from_card(
                    &mut card.for_storage(),
                    &mut fb,
                    req,
                    &device.store,
                );
            } else {
                assert!(storage::views::render_home_with_cover(
                    &mut card.for_storage(),
                    &mut fb,
                    req,
                    &device.store,
                ));
            }
            for y in 0..usize::from(rec.height) {
                for x in 0..usize::from(rec.width) {
                    let white = rows[y * stride + x / 8] & (0x80 >> (x % 8)) != 0;
                    assert_eq!(
                        fb.pixel(usize::from(at.x) + x, usize::from(at.y) + y),
                        white,
                        "{orientation:?} sleep={sleep} pixel ({x}, {y})"
                    );
                }
            }
        }
    }
    assert_eq!(COVER_NONE_BYTES, 16);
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
    rewrite(card, path, &index);
}

/// A cross-board `IMAGES.BIN` is refitted by the cover pass itself when it
/// runs before any decode pass, as well as across wake/settle and a move.
#[test]
fn a_picture_book_from_another_board_makes_its_cover() {
    // Direct cover pass against a stale cross-board index.
    let card = Card::blank();
    card.put(HOME, &book(Some(COVER_PNG)));
    let mut device = read_until_idle(&card);
    let path = cover_path(&card);
    let index_path = path.replace(COVER_FILE, IMAGE_INDEX_FILE);
    let index_before = card.read(&index_path).expect("index");
    let expected_cover = card.read(&path).expect("cover");

    drop_cover(&card, &path);
    fit_index_to_another_board(&card, &index_path);
    let stale_index = card.read(&index_path).expect("stale index");
    let stage_path = path.replace(COVER_FILE, proto::image::index::IMAGE_REFIT_FILE);
    assert_eq!(
        cover_pass(&mut device, &|| true),
        Some(CoverOutcome::Cancelled)
    );
    assert_eq!(card.read(&index_path), Some(stale_index));
    assert_eq!(card.read(&path), None);
    assert_eq!(card.read(&stage_path), None);
    assert_eq!(cover_pass(&mut device, &|| false), Some(CoverOutcome::Made));
    assert_eq!(card.read(&path).as_ref(), Some(&expected_cover));
    assert_eq!(card.read(&stage_path), None);
    let index_after = card.read(&index_path).expect("index");
    assert_eq!(index_after[16..24], index_before[16..24]);

    // End-to-end wake/settle in place and after a move on a computer.
    for moved in [false, true] {
        let card = Card::blank();
        card.put(HOME, &book(Some(COVER_PNG)));
        let device = read_until_idle(&card);
        let path = cover_path(&card);
        let index_path = path.replace(COVER_FILE, IMAGE_INDEX_FILE);
        let index_before = card.read(&index_path).expect("index");
        let expected_cover = card.read(&path).expect("cover");
        device.sleep();

        drop_cover(&card, &path);
        fit_index_to_another_board(&card, &index_path);
        if moved {
            card.rename(HOME, "BOOKS/Shelf/Covered.epub");
        }
        let mut device = Device::wake(&card);
        if moved {
            device.open_library();
            device.choose("Shelf");
            device.choose(BOOK);
        } else {
            device.open_library();
            device.point_at(BOOK);
            device.press_only(Button::Confirm);
            device.run_queued();
        }
        assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
        device.settle();
        assert!(
            device.store.cover_settled(),
            "moved={moved}: {:?}",
            device.log
        );
        assert!(
            device.store.book_images_settled(),
            "moved={moved}: {:?}",
            device.log
        );

        let path = cover_path(&card);
        let index_path = path.replace(COVER_FILE, IMAGE_INDEX_FILE);
        let made = card.read(&path).expect("cover");
        assert_eq!(
            made[COVER_IDENTITY_BYTES..],
            expected_cover[COVER_IDENTITY_BYTES..],
            "moved={moved}"
        );
        let index_after = card.read(&index_path).expect("index");
        assert_eq!(index_after[16..24], index_before[16..24], "moved={moved}");
    }
}
