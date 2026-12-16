//! How emphasis in a book's markup reaches the lines the reader draws.

mod support;

use app_core::{AppView, Button};
use display::font::FontStyle;
use support::{epub_with_body, Card, Device};
use ui::reading::ReadingBlocks;

const BOOK: &str = "Emphasis.epub";

/// Each line's text and the style its drawing starts from, as the store holds
/// them for the page on the glass.
fn lines(device: &Device) -> Vec<(String, FontStyle)> {
    let store = &*device.store;
    (0..store.block_count())
        .map(|i| (store.block_text(i).to_string(), store.block_style(i)))
        .collect()
}

fn open_book(device: &mut Device) {
    device.open_library();
    device.point_at(BOOK);
    device.press_only(Button::Confirm);
    device.run_queued();
    device.settle();
    assert_eq!(device.app.view, AppView::Reading);
}

/// A line that opens in plain text starts its drawing in Regular, though it
/// goes on into emphasis. Taking the first marker anywhere in the line drew
/// the plain opening words in the style of the later run, and a bold run made
/// them wider than the line was measured at.
#[test]
fn a_plain_opening_is_drawn_plain_before_later_emphasis() {
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body(
            "Emphasis",
            "<p>Plain words <em>stressed</em> after.</p>\
             <p>Plain again <strong>heavy</strong> after.</p>\
             <p><em>Stressed</em> opening, then plain.</p>",
            7,
        ),
    );
    let mut device = Device::wake(&card);
    open_book(&mut device);
    let expected = [
        ("Plain words", FontStyle::Regular),
        ("Plain again", FontStyle::Regular),
        ("Stressed", FontStyle::Italic),
    ];
    let check = |built: Vec<(String, FontStyle)>, when: &str| {
        assert_eq!(built.len(), expected.len(), "{when}: {built:?}");
        for ((text, style), (words, want)) in built.iter().zip(expected) {
            assert!(text.contains(words), "{when}: {built:?}");
            assert_eq!(*style, want, "{when}: {text:?}");
        }
    };
    check(lines(&device), "as built");

    // Read back from the card, not the build's RAM.
    device.sleep();
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(lines(&device), "loaded from the cache");
}

/// Each line's text, alignment and whether it takes the first-line indent.
fn laid_lines(device: &Device) -> Vec<(String, proto::text::TextAlign, bool)> {
    let store = &*device.store;
    (0..store.block_count())
        .map(|i| {
            let record = store.block(i).expect("block");
            let indented = store.paragraph_start(i)
                && matches!(
                    record.align,
                    proto::text::TextAlign::Left | proto::text::TextAlign::Justify
                );
            (store.block_text(i).to_string(), record.align, indented)
        })
        .collect()
}

/// A `<pre>` keeps its lines and their leading spaces, ragged and without
/// the paragraph indent, and a digit in `<sup>` is stored as a superscript.
/// The same lines come back from the card.
#[test]
fn preformatted_lines_and_note_references_reach_the_page() {
    use proto::text::TextAlign;

    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body(
            "Emphasis",
            "<p>See the note<sup>14</sup> here.</p>\
             <pre>\nfirst line\n    second  line\n\nlast\n</pre>\
             <p>Prose after.</p>",
            11,
        ),
    );
    let mut device = Device::wake(&card);
    open_book(&mut device);
    let expected = [
        ("See the note\u{b9}\u{2074} here.", TextAlign::Justify, true),
        ("first line", TextAlign::Left, false),
        (
            "\u{a0}\u{a0}\u{a0}\u{a0}second \u{a0}line",
            TextAlign::Left,
            false,
        ),
        ("\u{a0}", TextAlign::Left, false),
        ("last", TextAlign::Left, false),
        ("Prose after.", TextAlign::Justify, true),
    ];
    let check = |built: Vec<(String, TextAlign, bool)>, when: &str| {
        let plain: Vec<(String, TextAlign, bool)> = built
            .into_iter()
            .map(|(text, align, indented)| {
                let mut plain = String::new();
                let mut chars = text.chars();
                while let Some(ch) = chars.next() {
                    if ch == display::font::STYLE_MARKER {
                        chars.next();
                    } else {
                        plain.push(ch);
                    }
                }
                (plain, align, indented)
            })
            .collect();
        let expected: Vec<(String, TextAlign, bool)> = expected
            .iter()
            .map(|(text, align, indented)| (text.to_string(), *align, *indented))
            .collect();
        assert_eq!(plain, expected, "{when}");
    };
    check(laid_lines(&device), "as built");

    device.sleep();
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(laid_lines(&device), "loaded from the cache");

    // Another size lays the captured blocks out again without the parser.
    device.sleep();
    let mut device = Device::wake(&card);
    device.app.font_size = display::font::FontSize::Large;
    open_book(&mut device);
    check(laid_lines(&device), "replayed at another size");
}
