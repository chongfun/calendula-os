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
    let built_writes = card.disk.section_header_writes();
    assert!(built_writes > 0, "the initial build writes a section");
    let mut device = Device::wake(&card);
    open_book(&mut device, BOOK);
    check(&device.store, "loaded from the cache");
    assert_eq!(
        card.disk.section_header_writes(),
        built_writes,
        "reopening must not rebuild a section"
    );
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

/// Count the resident pages and the ones that end early, with room left
/// for the block that opens the next. Panics on a page that strands a
/// heading or a line.
fn check_resident_breaks(store: &ReaderStore, when: &str) -> (usize, usize) {
    let is_heading = |index: usize| {
        store.block(index).is_some_and(|record| {
            matches!(
                record.role,
                TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3
            )
        })
    };
    let is_body = |index: usize| {
        store
            .block(index)
            .is_some_and(|record| record.role == TextRole::Body && !record.is_image())
    };
    let opens = |index: usize| index == 0 || store.paragraph_end(index - 1);
    let page_box = store.page_box();
    let pages = store.page_count();
    let mut early = 0;
    for page in 0..pages {
        let first = store.page_first_block(page);
        assert_eq!(
            store.page_anchor(page).map(|anchor| anchor.offset),
            store.block_offset(first),
            "{when}: page {page} opens where its first line does"
        );
        if page > 0 && is_body(first) && is_body(first - 1) {
            let widow = store.paragraph_end(first) && !store.paragraph_end(first - 1);
            // A three-line paragraph keeps its widow: the line before it
            // would leave the opening line alone.
            let excused = first >= 2 && opens(first - 2);
            assert!(
                !widow || excused,
                "{when}: page {page} opens on a paragraph's last line, {:?}",
                store.block_text(first)
            );
        }
        if page + 1 == pages {
            // The section's last page ends where the section does.
            continue;
        }
        let end = store.page_first_block(page + 1);
        let last = end - 1;
        assert!(
            !is_heading(last),
            "{when}: page {page} ends on a heading, {:?}",
            store.block_text(last)
        );
        assert!(
            !(is_body(last) && opens(last) && !store.paragraph_end(last)),
            "{when}: page {page} ends on a paragraph's opening line, {:?}",
            store.block_text(last)
        );
        let used: i16 = (first..end)
            .map(|index| ui::reading::block_height(store, index))
            .sum();
        if page_box.top + used + ui::reading::block_ink_height(store, end) <= page_box.bottom {
            early += 1;
        }
    }
    (pages, early)
}

/// A built book does not strand a heading at the foot of a page or a
/// single line of a paragraph at a page edge, in any section. The pages
/// read back from the card are the pages the build laid.
#[test]
fn built_pages_strand_no_heading_and_no_single_line() {
    const BOOK: &str = "Breaks.epub";
    // Paragraphs of one to eight lines, a heading before every seventh.
    let mut body = String::new();
    let mut state = 7u32;
    for number in 0..900 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        if number % 7 == 3 {
            body.push_str(&format!("<h3>Heading {number}</h3>"));
        }
        let words = 6 + (state >> 16) as usize % 150;
        body.push_str(&format!("<p>{}</p>", short_words("Opening", words)));
    }
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Breaks", &body, 13),
    );

    let walk = |device: &mut Device, button: Button, when: &str| {
        let mut section_start = device.store.current_section_start_page;
        let (mut sections, mut pages, mut early) = (1, 0, 0);
        let first = check_resident_breaks(&device.store, when);
        pages += first.0;
        early += first.1;
        for _ in 0..600 {
            device.press(button);
            if device.store.current_section_start_page == section_start {
                continue;
            }
            section_start = device.store.current_section_start_page;
            let seen = check_resident_breaks(&device.store, when);
            sections += 1;
            pages += seen.0;
            early += seen.1;
        }
        (sections, pages, early)
    };
    let mut device = Device::wake(&card);
    open_book(&mut device, BOOK);
    let built = walk(&mut device, Button::PageNext, "as built");
    assert!(built.0 >= 3, "the book must span sections: {built:?}");
    assert!(
        built.2 * 5 >= built.1,
        "the rules must end pages early often: {built:?}"
    );

    // Read back from the card, from the place the walk reached.
    device.sleep();
    let built_writes = card.disk.section_header_writes();
    assert!(
        built_writes >= built.0 as u64,
        "the forward walk caches its sections"
    );
    let mut device = Device::wake(&card);
    open_book(&mut device, BOOK);
    let loaded = walk(&mut device, Button::PagePrevious, "loaded from the cache");
    assert!(loaded.0 >= 3, "the way back must span sections: {loaded:?}");
    assert!(loaded.2 * 5 >= loaded.1, "{loaded:?}");
    assert_eq!(
        card.disk.section_header_writes(),
        built_writes,
        "reopening and walking backward must not rebuild sections"
    );
}
