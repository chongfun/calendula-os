//! How many card reads the reader's everyday operations make, and how many of
//! those only follow a file's cluster chain. The card is FAT32 with 16 KB
//! clusters.

mod support;

use app_core::{AppView, Button, StorageCommand};
use display::fb::{FbFrame, Framebuffer};
use display::font::{FontFamily, FontStyle, TypeSettings};
use proto::anchor::ContentAnchor;
use proto::cache::PageRecord;
use proto::font_pack::{
    FONT_PACK_CODEPOINT_COUNT, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_HEADER_BYTES,
    FONT_PACK_MAGIC, FONT_PACK_METRIC_BYTES, FONT_PACK_VERSION,
};
use proto::text::{TextAlign, TextRole};
use storage::card::Card as _;
use storage::custom_font::{DrawOutcome, GlyphCache, MetricCache};
use support::{epub, zip, Card, Device, ReadSplit};

const PLATE_PNG: &[u8] = include_bytes!("../../fixtures/images/orientation-small.png");
const PLATES: usize = 6;

/// An illustrated EPUB of `chapters` chapters and `filler` bytes of entries
/// the reader never opens, spread between the chapters the way unread
/// pictures are.
fn illustrated(chapters: usize, filler: usize) -> Vec<u8> {
    let mut manifest = String::new();
    let mut spine = String::new();
    let mut toc = String::new();
    for n in 1..=chapters {
        manifest.push_str(&format!(
            r#"<item id="ch{n}" href="ch{n}.xhtml" media-type="application/xhtml+xml"/>"#
        ));
        spine.push_str(&format!(r#"<itemref idref="ch{n}"/>"#));
        toc.push_str(&format!(
            r#"<li><a href="ch{n}.xhtml">Chapter {n}</a></li>"#
        ));
    }
    for n in 1..=PLATES {
        manifest.push_str(&format!(
            r#"<item id="p{n}" href="p{n}.png" media-type="image/png"/>"#
        ));
    }
    let opf = format!(
        r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">urn:test:plates</dc:identifier><dc:title>Plates</dc:title><dc:language>en</dc:language></metadata><manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>{manifest}</manifest><spine>{spine}</spine></package>"#
    );
    let nav = format!(
        r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><body><nav epub:type="toc"><ol>{toc}</ol></nav></body></html>"#
    );
    let mut entries: Vec<(String, Vec<u8>)> = vec![
        ("mimetype".into(), b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml".into(),
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf".into(), opf.into_bytes()),
        ("OEBPS/nav.xhtml".into(), nav.into_bytes()),
    ];
    for n in 1..=chapters {
        let plate = if n <= PLATES {
            format!(r#"<p><img src="p{n}.png" alt="Plate"/></p>"#)
        } else {
            String::new()
        };
        let text: String = (0..60)
            .map(|p| {
                format!(
                    "<p>Paragraph {p} of chapter {n}, with enough ordinary words to wrap \
                     across several lines of the page and fill it the way a novel does.</p>"
                )
            })
            .collect();
        entries.push((
            format!("OEBPS/ch{n}.xhtml"),
            format!(
                r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><body><h1>Chapter {n}</h1>{plate}{text}</body></html>"#
            )
            .into_bytes(),
        ));
        entries.push((format!("OEBPS/x{n}.bin"), vec![0x55; filler / chapters]));
    }
    for n in 1..=PLATES {
        entries.push((format!("OEBPS/p{n}.png"), PLATE_PNG.to_vec()));
    }
    let entries: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(name, body)| (name.as_str(), body.clone()))
        .collect();
    zip(&entries)
}

/// A pack the size `tools/build_font_pack.py` writes: three sizes of four
/// styles, every code point, one kind of glyph.
fn font_pack() -> Vec<u8> {
    const GLYPH: usize = 2 * 15;
    let count = usize::from(FONT_PACK_CODEPOINT_COUNT);
    let mut faces = Vec::new();
    for size in [19u8, 22, 26] {
        for style in 0..4u8 {
            faces.push((size, style));
        }
    }
    let table_at = FONT_PACK_HEADER_BYTES;
    let name_at = table_at + faces.len() * FONT_PACK_FACE_RECORD_BYTES;
    let data_at = name_at + 4;
    let metrics_len = count * FONT_PACK_METRIC_BYTES;
    let face_len = metrics_len + count * GLYPH;
    let mut records = Vec::new();
    let mut data = Vec::new();
    for (face, (size, style)) in faces.iter().enumerate() {
        let metrics_at = data_at + face * face_len;
        let mut record = [0u8; FONT_PACK_FACE_RECORD_BYTES];
        record[..4].copy_from_slice(&[*size, *style, 26, 20]);
        record[8..12].copy_from_slice(&(metrics_at as u32).to_le_bytes());
        record[12..16].copy_from_slice(&(count as u32).to_le_bytes());
        record[16..20].copy_from_slice(&((metrics_at + metrics_len) as u32).to_le_bytes());
        record[20..24].copy_from_slice(&((count * GLYPH) as u32).to_le_bytes());
        records.extend_from_slice(&record);
        for glyph in 0..count {
            let mut metric = [0u8; FONT_PACK_METRIC_BYTES];
            metric[..4].copy_from_slice(&((glyph * GLYPH) as u32).to_le_bytes());
            metric[4..6].copy_from_slice(&(GLYPH as u16).to_le_bytes());
            metric[6] = 9;
            metric[7] = 15;
            metric[9] = (-15i8) as u8;
            metric[10..12].copy_from_slice(&(10u16 << 4).to_le_bytes());
            data.extend_from_slice(&metric);
        }
        data.resize(data.len() + count * GLYPH, 0xFF);
    }
    let mut out = vec![0u8; FONT_PACK_HEADER_BYTES];
    out[..4].copy_from_slice(FONT_PACK_MAGIC);
    out[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    out[8..12].copy_from_slice(&((data_at + data.len()) as u32).to_le_bytes());
    out[12..20].copy_from_slice(&7u64.to_le_bytes());
    out[20..22].copy_from_slice(&(faces.len() as u16).to_le_bytes());
    out[22..24].copy_from_slice(&FONT_PACK_CODEPOINT_COUNT.to_le_bytes());
    out[24..26].copy_from_slice(&4u16.to_le_bytes());
    out[26..28].copy_from_slice(&0b1111u16.to_le_bytes());
    out[28..32].copy_from_slice(&(table_at as u32).to_le_bytes());
    out[32..36].copy_from_slice(&(name_at as u32).to_le_bytes());
    out[36..40].copy_from_slice(&(name_at as u32).to_le_bytes());
    out[40..44].copy_from_slice(&(data_at as u32).to_le_bytes());
    out.extend_from_slice(&records);
    out.extend_from_slice(b"Test");
    out.extend_from_slice(&data);
    out
}

/// Each operation's reads on one card.
#[derive(Default)]
struct Reads {
    first_open: ReadSplit,
    build_rest: ReadSplit,
    reopen: ReadSplit,
    turns: ReadSplit,
    picture_page: ReadSplit,
    folder_pages: ReadSplit,
    rescan: ReadSplit,
    first_font_page: ReadSplit,
    font_page: ReadSplit,
}

impl Reads {
    fn print(&self, card: &str) {
        for (what, reads) in [
            ("first open", self.first_open),
            ("rest of the build", self.build_rest),
            ("open again after a wake", self.reopen),
            ("60 page turns", self.turns),
            ("page with a picture", self.picture_page),
            ("folder of 40, opened and paged", self.folder_pages),
            ("rescan", self.rescan),
            ("first custom-font page", self.first_font_page),
            ("later custom-font page", self.font_page),
        ] {
            println!(
                "{card} | {what} | {} commands | {} for the FAT",
                reads.calls(),
                reads.fat
            );
        }
    }
}

fn open_book(device: &mut Device) {
    device.open_library();
    device.point_at("Plates.epub");
    device.press_only(Button::Confirm);
    device.run_queued();
    assert_eq!(device.app.view, AppView::Reading, "{:?}", device.log);
}

/// Run every operation on a card where one cluster in `one_free_in` is free,
/// with a book padded by `filler` bytes.
fn measure(one_free_in: u32, filler: usize) -> Reads {
    let mut reads = Reads::default();
    let card = Card::blank_fat32(one_free_in);
    card.put("BOOKS/Plates.epub", &illustrated(24, filler));
    for n in 0..40 {
        card.put(
            &format!("BOOKS/Shelf/Volume {n:02}.epub"),
            &epub(&format!("Volume {n:02}"), 2, n),
        );
    }
    let disk = card.disk.clone();

    let mut device = Device::wake(&card);
    device.open_library();
    device.point_at("Plates.epub");
    reads.first_open = disk.count_reads(|| open_book(&mut device));
    reads.build_rest = disk.count_reads(|| device.settle());
    device.turn(3);
    device.sleep();

    let mut device = Device::wake(&card);
    if device.app.view != AppView::Reading {
        device.open_library();
        device.point_at("Plates.epub");
        reads.reopen = disk.count_reads(|| open_book(&mut device));
    }
    device.settle();
    reads.turns = disk.count_reads(|| device.turn(60));

    // The first page holds the first plate.
    while device.app.page > 0 || device.app.chapter > 0 {
        let before = (device.app.chapter, device.app.page);
        device.press(Button::PagePrevious);
        if before == (device.app.chapter, device.app.page) {
            break;
        }
    }
    let page = reader_cache::layout::ReaderPagePlan::new(&device.store, device.app.page).page();
    let book = device.app.book_id;
    let mut fb = Framebuffer::new();
    fb.set_frame(FbFrame::Portrait);
    let mut band = [0u8; 4096];
    let mut pictures = 0;
    let store = &*device.store;
    let session = &mut device.card;
    reads.picture_page = disk.count_reads(|| {
        session
            .with_root(|root| {
                storage::page_images::draw_page(
                    root,
                    store,
                    book,
                    page,
                    &mut band,
                    || 0,
                    |draw| {
                        ui::reading::draw_reading_page_body(&mut fb, store, page, |fb, image| {
                            pictures += 1;
                            draw(fb, image)
                        });
                    },
                );
            })
            .expect("the card mounts");
    });
    assert!(pictures > 0, "the page shows a picture");

    // Portrait: the first Back shows the key sheet, the second acts on it.
    device.press(Button::Back);
    device.press(Button::Back);
    device.open_library();
    device.point_at("Shelf");
    reads.folder_pages = disk.count_reads(|| {
        device.press(Button::Confirm);
        for _ in 0..39 {
            device.press(Button::Next);
        }
    });
    reads.rescan = disk.count_reads(|| {
        device.send(StorageCommand::RefreshCatalog);
        device.settle();
    });
    device.sleep();

    card.make_short_folder("READER/FONTS");
    card.put_short("READER/FONTS/CUSTOM.FNT", &font_pack());
    let mut device = Device::wake(&card);
    storage::book_build::adopt_layout(
        &mut device.card,
        &mut device.store,
        &mut device.metrics,
        TypeSettings {
            family: FontFamily::Custom,
            ..TypeSettings::DEFAULT
        },
        true,
    );
    assert!(device.store.custom_font_available());
    device.store.clear_lines();
    let lines = [
        "It was the best of times, it was the worst",
        "of times, it was the age of wisdom, it was",
        "the age of foolishness, it was the epoch of",
        "belief, it was the epoch of incredulity, it",
        "was the season of Light, it was the season",
        "of Darkness, it was the spring of hope, it",
        "was the winter of despair. We had everything",
        "before us; we had nothing before us.",
    ];
    for n in 0..24 {
        assert!(device.store.push_line_block(
            lines[n % lines.len()],
            if n % 6 == 3 {
                FontStyle::Italic
            } else {
                FontStyle::Regular
            },
            TextRole::Body,
            TextAlign::Left,
            false,
            ContentAnchor::at(0, n as u32),
        ));
    }
    let mut metrics = MetricCache::new();
    let store = &*device.store;
    let mut fb = Framebuffer::new();
    fb.set_frame(FbFrame::Portrait);
    // The first page also fills the metric cache. Each draw starts with an
    // empty glyph cache (like X3), so `font_page` still reads glyph bitmaps
    // from the card instead of serving the identical lines from RAM.
    let mut draw = || {
        let mut glyphs = GlyphCache::new();
        let mut outcome = DrawOutcome::Failed;
        let reads = disk.count_reads(|| {
            outcome = card.session(|root| {
                storage::custom_font::draw_reading_page_body(
                    root,
                    &mut fb,
                    store,
                    &mut metrics,
                    &mut glyphs,
                    PageRecord {
                        first_block: 0,
                        block_count: 24,
                    },
                    &mut || true,
                    |_, _| {},
                )
            });
        });
        assert_eq!(outcome, DrawOutcome::Complete, "the pack draws the page");
        reads
    };
    reads.first_font_page = draw();
    reads.font_page = draw();
    reads
}

/// Reading a file and following its cluster chain take turns, and the driver
/// keeps a sector for each. When they shared one, a custom-font page read its
/// FAT sector 33 times and a first open read the FAT 18 times.
#[test]
fn following_a_file_does_not_reread_its_fat_sector() {
    let reads = measure(1, 1 << 20);
    reads.print("1 MB book");
    let most = |what: &str, reads: ReadSplit, fat: u32| {
        assert!(
            reads.fat <= fat,
            "{what}: {reads:?}, at most {fat} expected"
        );
    };
    most("custom-font page", reads.first_font_page, 2);
    most("custom-font page", reads.font_page, 2);
    most("first open", reads.first_open, 10);
    most("rest of the build", reads.build_rest, 75);
    most("rescan", reads.rescan, 65);
    most("page turns", reads.turns, 2);
    most("page with a picture", reads.picture_page, 2);
    most("folder", reads.folder_pages, 2);
}

/// A file's chain crosses many FAT sectors when the file is large or badly
/// fragmented. The driver's seek checkpoints keep a jump back from following
/// it from the start again. Without them these counts were 30, 25 and 38.
#[test]
fn a_jump_back_does_not_follow_the_whole_chain_again() {
    let large = measure(1, 12 << 20);
    large.print("12 MB book");
    assert!(large.first_open.fat <= 18, "{:?}", large.first_open);

    let scattered = measure(8, 1 << 20);
    scattered.print("1 MB book, one cluster in 8 free");
    assert!(scattered.first_open.fat <= 18, "{:?}", scattered.first_open);
    assert!(scattered.font_page.fat <= 6, "{:?}", scattered.font_page);
}

/// The figures behind the driver's caching, for larger books and cards with
/// little room left. Run with `--ignored --nocapture`.
#[test]
#[ignore = "prints figures and checks nothing"]
fn print_the_reads_on_other_cards() {
    for (card, one_free_in, filler) in [
        ("1 MB book", 1, 1 << 20),
        ("12 MB book", 1, 12 << 20),
        ("64 MB book", 1, 64 << 20),
        ("12 MB book, every other cluster free", 2, 12 << 20),
        ("1 MB book, one cluster in 8 free", 8, 1 << 20),
        ("12 MB book, one cluster in 8 free", 8, 12 << 20),
    ] {
        measure(one_free_in, filler).print(card);
    }
}
