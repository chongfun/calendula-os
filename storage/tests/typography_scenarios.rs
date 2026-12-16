//! How a built book sets its paragraphs and breaks its pages: the lines the
//! builder stores, as the reader draws them.

mod support;

use app_core::{AppView, Button};
use proto::text::{TextAlign, TextRole};
use reader_cache::store::ReaderStore;
use support::{epub_with_body, Card, Device};
use ui::reading::{block_first_line_indent, paragraph_indent, ReadingBlocks};

fn open_book(device: &mut Device, book: &str) {
    device.open_library();
    device.point_at(book);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
}

/// The stored block whose text starts with `opening`.
fn block_starting(store: &ReaderStore, opening: &str) -> usize {
    (0..store.block_count())
        .find(|&index| store.block_text(index).starts_with(opening))
        .unwrap_or_else(|| panic!("no line opens with {opening:?}"))
}

/// Where a line's ink ends on the page, drawn at its indent.
fn line_right(store: &ReaderStore, index: usize) -> i16 {
    let record = store.block(index).expect("a stored block");
    store.page_box().x_for(record.role)
        + block_first_line_indent(store, index)
        + ui::reading::styled_text_ink_width(
            store.block_text(index),
            store.type_settings(),
            store.block_style(index),
        )
}

/// Short words only, so a line is never more than an indent short of full:
/// a line that ends within an indent of the wrap limit was wrapped at the
/// full measure.
fn short_words(first: &str, words: usize) -> String {
    let mut text = String::from(first);
    for index in 0..words {
        text.push_str([" an", " is", " to", " of", " it"][index % 5]);
    }
    text.push('.');
    text
}

/// The paragraph after a heading, a scene break or a block quote opens
/// flush left and wraps at the full measure. The one after an ordinary
/// paragraph keeps its indent. The flags survive the cache.
#[test]
fn a_paragraph_after_a_heading_a_break_or_a_quote_opens_flush_left() {
    const BOOK: &str = "Openings.epub";
    let body = format!(
        "<h3>A Heading</h3><p>{}</p><p>{}</p><p>* * *</p><p>{}</p>\
         <blockquote><p>Quoted words in a block of their own.</p></blockquote><p>{}</p><p>{}</p>",
        short_words("Headed", 120),
        short_words("Second", 120),
        short_words("Broken", 120),
        short_words("Quoted", 120),
        short_words("Last", 120),
    );
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Openings", &body, 11),
    );
    let check = |store: &ReaderStore, when: &str| {
        let indent = paragraph_indent(store.type_settings().size);
        let limit = store.page_box().right - ui::reading::READER_WRAP_SAFETY;
        for (opening, flush) in [
            ("Headed", true),
            ("Second", false),
            ("Broken", true),
            ("Quoted an", true),
            ("Last", false),
        ] {
            let index = block_starting(store, opening);
            let record = store.block(index).expect("a stored block");
            assert_eq!(record.role, TextRole::Body, "{when}: {opening}");
            assert_eq!(record.align, TextAlign::Justify, "{when}: {opening}");
            assert_eq!(
                block_first_line_indent(store, index),
                if flush { 0 } else { indent },
                "{when}: {opening}"
            );
            let right = line_right(store, index);
            assert!(right <= limit, "{when}: {opening} overflows at {right}");
            assert!(
                right + indent > limit,
                "{when}: {opening} stops at {right}, short of the measure it wraps at"
            );
        }
    };
    let mut device = Device::wake(&card);
    open_book(&mut device, BOOK);
    check(&device.store, "as built");

    // Read back from the card, not the build's RAM.
    device.sleep();
    let mut device = Device::wake(&card);
    open_book(&mut device, BOOK);
    check(&device.store, "loaded from the cache");
}

/// A section's first block cannot see the block before it, which is in the
/// section before. The builder knew it, and the opening line's stored flag
/// carries the answer: after a scene break it is flush left, and after a
/// paragraph it is indented.
#[test]
fn a_section_s_first_paragraph_remembers_the_break_before_it() {
    const BOOK: &str = "Sections.epub";
    // One-line paragraphs, a scene break before every third.
    let mut body = String::new();
    let paragraphs = 1_500;
    for number in 0..paragraphs {
        if number % 3 == 0 {
            body.push_str("<p>* * *</p>");
        }
        body.push_str(&format!("<p>Paragraph {number} is one line.</p>"));
    }
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Sections", &body, 12),
    );
    let mut device = Device::wake(&card);
    open_book(&mut device, BOOK);

    let indent = paragraph_indent(device.store.type_settings().size);
    let mut section_start = device.store.current_section_start_page;
    let (mut flush, mut indented) = (0, 0);
    for _ in 0..400 {
        device.turn(1);
        let store = &*device.store;
        if store.current_section_start_page == section_start {
            continue;
        }
        section_start = store.current_section_start_page;
        let Some(number) = store
            .block_text(0)
            .strip_prefix("Paragraph ")
            .and_then(|rest| rest.split(' ').next())
            .and_then(|number| number.parse::<usize>().ok())
        else {
            // The section opens on a scene break.
            continue;
        };
        let after_break = number % 3 == 0;
        assert_eq!(
            block_first_line_indent(store, 0),
            if after_break { 0 } else { indent },
            "paragraph {number} opens a section"
        );
        if after_break {
            flush += 1;
        } else {
            indented += 1;
        }
    }
    assert!(
        flush > 0 && indented > 0,
        "the book has to open sections both ways: {flush} flush, {indented} indented"
    );
}
