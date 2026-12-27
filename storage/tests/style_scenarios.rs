//! How emphasis in a book's markup reaches the lines the reader draws.

mod support;

use app_core::{AppView, Button};
use display::font::FontStyle;
use support::{epub_with_body, epub_with_files, Card, Device};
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

fn reopen_same_size(card: &Card) -> Device {
    let mut device = Device::wake(card);
    let header_writes_before = card.disk.section_header_writes();
    let reads = card.trace_book_reads(&format!("BOOKS/{BOOK}"), || open_book(&mut device));
    assert!(reads.section, "did not read section cache");
    assert!(!reads.epub, "read EPUB sectors on cached reopen");
    assert_eq!(
        card.disk.section_header_writes(),
        header_writes_before,
        "reopening at the same size rewrote the section cache header"
    );
    device
}

/// Matching text alone would also pass after a fallback to parsing the EPUB.
fn reopen_resized(card: &Card) -> Device {
    let mut device = Device::wake(card);
    device.app.font_size = display::font::FontSize::Large;
    let reads = card.trace_book_reads(&format!("BOOKS/{BOOK}"), || open_book(&mut device));
    assert!(reads.content, "did not read CONT.BIN");
    assert!(!reads.epub, "read EPUB sectors on cached reopen");
    device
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
    let device = reopen_same_size(&card);
    check(lines(&device), "loaded from the cache");
}

/// Each line's text, alignment and whether the reader indents it.
fn laid_lines(device: &Device) -> Vec<(String, proto::text::TextAlign, bool)> {
    let store = &*device.store;
    (0..store.block_count())
        .map(|i| {
            let record = store.block(i).expect("block");
            let indented = ui::reading::block_first_line_indent(store, i) != 0;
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
             <pre>\nfirst line\n    second  line\n\nlast\n*****\n**&#27;***\n</pre>\
             <p>Prose after.</p>",
            11,
        ),
    );
    let mut device = Device::wake(&card);
    let cold = card.trace_book_reads(&format!("BOOKS/{BOOK}"), || open_book(&mut device));
    assert!(cold.epub, "cold open should read the EPUB");
    assert!(
        card.disk.section_header_writes() > 0,
        "cold open should write section cache"
    );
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
        ("*****", TextAlign::Left, false),
        ("*****", TextAlign::Left, false),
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
    let device = reopen_same_size(&card);
    check(laid_lines(&device), "loaded from the cache");

    // Another size lays the captured blocks out again without the parser.
    device.sleep();
    let device = reopen_resized(&card);
    check(laid_lines(&device), "replayed at another size");
}

/// The page's lines without their style markers, each with its alignment.
fn aligned_lines(device: &Device) -> Vec<(String, proto::text::TextAlign)> {
    laid_lines(device)
        .into_iter()
        .map(|(text, align, _)| {
            let mut plain = String::new();
            let mut chars = text.chars();
            while let Some(ch) = chars.next() {
                if ch == display::font::STYLE_MARKER {
                    chars.next();
                } else {
                    plain.push(ch);
                }
            }
            (plain, align)
        })
        .collect()
}

/// A chapter takes its alignment from the stylesheets it links, found from
/// the chapter's own folder, and from its own `<style>`. Chapters that link
/// the same stylesheet, one that links another, one that links none and one
/// whose stylesheet is missing each read as their own links say.
#[test]
fn linked_stylesheets_align_each_chapter_that_links_them() {
    use proto::text::TextAlign;

    const BOOK_CSS: &str = r#"<link rel="stylesheet" type="text/css" href="../css/book.css"/>"#;
    const BODY: &str = r#"<p class="mid">Middle.</p><p class="side">Side.</p><p>Prose.</p>"#;
    let both = format!(r#"{BOOK_CSS}<link rel="stylesheet" href="../css/more%20rules.css"/>"#);
    let own = format!("{BOOK_CSS}<style>.side {{ text-align: center }}</style>");
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_files(
            "Emphasis",
            &[
                (BOOK_CSS, BODY),
                (BOOK_CSS, BODY),
                ("", BODY),
                (&both, BODY),
                (r#"<link rel="stylesheet" href="../css/gone.css"/>"#, BODY),
                (&own, BODY),
            ],
            &[
                (
                    "css/book.css",
                    "@charset \"utf-8\";\n/* The book. */\n\
                     p { text-align: justify; margin: 0 }\n\
                     .mid { text-align: center }\n.side { text-align: left }\n",
                ),
                ("css/more rules.css", "p.mid { text-align: left }"),
            ],
            23,
        ),
    );
    let styled = [
        ("Middle.", TextAlign::Center),
        ("Side.", TextAlign::Left),
        ("Prose.", TextAlign::Justify),
    ];
    let plain = [
        ("Middle.", TextAlign::Justify),
        ("Side.", TextAlign::Justify),
        ("Prose.", TextAlign::Justify),
    ];
    let more = [
        ("Middle.", TextAlign::Left),
        ("Side.", TextAlign::Left),
        ("Prose.", TextAlign::Justify),
    ];
    let own = [
        ("Middle.", TextAlign::Center),
        ("Side.", TextAlign::Center),
        ("Prose.", TextAlign::Justify),
    ];
    let chapters = [styled, styled, plain, more, plain, own];
    let check = |device: &mut Device, when: &str| {
        for (index, expected) in chapters.iter().enumerate() {
            let expected: Vec<(String, TextAlign)> = expected
                .iter()
                .map(|(text, align)| (text.to_string(), *align))
                .collect();
            assert_eq!(
                aligned_lines(device),
                expected,
                "{when}: chapter {}",
                index + 1
            );
            device.turn(1);
        }
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    check(&mut device, "as built");

    device.sleep();
    let mut device = reopen_resized(&card);
    device.settle();
    let reads = card.trace_book_reads(&format!("BOOKS/{BOOK}"), || {
        // The book opens where it was left, at its last chapter.
        for _ in 0..chapters.len() {
            device.press(Button::PagePrevious);
        }
        check(&mut device, "replayed at another size");
    });
    assert!(
        !reads.epub,
        "resized chapter navigation must not reread EPUB sectors"
    );
}

/// Classes from a stylesheet set a paragraph to the right, in italic, and
/// leave a hidden one out. A right-aligned line takes no first-line indent.
/// The lines come back the same from the card and at another size.
#[test]
fn class_styles_reach_the_page() {
    use proto::text::TextAlign;

    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_files(
            "Emphasis",
            &[(
                r#"<link rel="stylesheet" href="../book.css"/>"#,
                r#"<p>Prose.</p><p class="sig">Signed.</p><p class="gone">Hidden.</p>
                   <div class="sig"><p>Dated.</p></div><p><span class="heavy">Heavy</span> end.</p>"#,
            )],
            &[(
                "book.css",
                ".sig { text-align: right; font-style: italic }\n\
                 .gone { display: none }\n.heavy { font-weight: bold }\n",
            )],
            29,
        ),
    );
    let expected = [
        ("Prose.", TextAlign::Justify, true, FontStyle::Regular),
        ("Signed.", TextAlign::Right, false, FontStyle::Italic),
        ("Dated.", TextAlign::Right, false, FontStyle::Italic),
        ("Heavy end.", TextAlign::Justify, true, FontStyle::Bold),
    ];
    let check = |device: &Device, when: &str| {
        let styles = lines(device);
        let found: Vec<(String, TextAlign, bool, FontStyle)> = aligned_lines(device)
            .into_iter()
            .zip(laid_lines(device))
            .zip(styles)
            .map(|(((text, align), (_, _, indented)), (_, style))| (text, align, indented, style))
            .collect();
        let expected: Vec<(String, TextAlign, bool, FontStyle)> = expected
            .iter()
            .map(|(text, align, indented, style)| (text.to_string(), *align, *indented, *style))
            .collect();
        assert_eq!(found, expected, "{when}");
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "as built");

    device.sleep();
    let device = reopen_same_size(&card);
    check(&device, "loaded from the cache");

    device.sleep();
    let device = reopen_resized(&card);
    check(&device, "replayed at another size");
}

/// A stylesheet takes the indent from the paragraph that opens a scene,
/// keeps the lines of a verse, and puts a scene break where a paragraph has
/// a large margin above it. The lines come back the same from the card and
/// at another size.
#[test]
fn indents_kept_lines_and_scene_breaks_reach_the_page() {
    use proto::text::TextAlign;

    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_files(
            "Scenes",
            &[(
                r#"<link rel="stylesheet" href="../book.css"/>"#,
                "<p class=\"open\">Morning.</p><p>Prose.</p>\
                 <div class=\"verse\">One  line\n  and another</div>\
                 <p class=\"scene open\">Evening.</p><p>More.</p>",
            )],
            &[(
                "book.css",
                "p { margin: 0; text-indent: 1.2em }\n.open { text-indent: 0 }\n\
                 .scene { margin-top: 2.5em }\n.verse { white-space: pre-line }\n",
            )],
            31,
        ),
    );
    let expected = [
        ("Morning.", TextAlign::Justify, false),
        ("Prose.", TextAlign::Justify, true),
        ("One line", TextAlign::Justify, false),
        ("and another", TextAlign::Justify, false),
        ("* * *", TextAlign::Center, false),
        ("Evening.", TextAlign::Justify, false),
        ("More.", TextAlign::Justify, true),
    ];
    let check = |device: &Device, when: &str| {
        let found = laid_lines(device);
        let expected: Vec<(String, TextAlign, bool)> = expected
            .iter()
            .map(|(text, align, indented)| (text.to_string(), *align, *indented))
            .collect();
        assert_eq!(found, expected, "{when}");
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "as built");

    device.sleep();
    let device = reopen_same_size(&card);
    check(&device, "loaded from the cache");

    device.sleep();
    let device = reopen_resized(&card);
    check(&device, "replayed at another size");
}

/// A centered scene break styled with `text-indent: 0` still keeps its
/// paragraph-start flag so the body paragraph after it opens flush left.
#[test]
fn centered_scene_break_with_zero_text_indent_keeps_following_paragraph_flush_left() {
    use proto::text::TextAlign;

    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_files(
            "Breaks",
            &[(
                r#"<link rel="stylesheet" href="../book.css"/>"#,
                "<p>First paragraph.</p><p class=\"break\">* * *</p><p>After the break.</p><p>Second after.</p>",
            )],
            &[(
                "book.css",
                "p { margin: 0 }\n.break { text-align: center; text-indent: 0 }\n",
            )],
            37,
        ),
    );
    let expected = [
        ("First paragraph.", TextAlign::Justify, true),
        ("* * *", TextAlign::Center, false),
        ("After the break.", TextAlign::Justify, false),
        ("Second after.", TextAlign::Justify, true),
    ];
    let check = |device: &Device, when: &str| {
        let found = laid_lines(device);
        let expected: Vec<(String, TextAlign, bool)> = expected
            .iter()
            .map(|(text, align, indented)| (text.to_string(), *align, *indented))
            .collect();
        assert_eq!(found, expected, "{when}");
        assert!(
            device.store.paragraph_start(1),
            "{when}: scene break must retain paragraph_start"
        );
        assert_eq!(
            ui::reading::block_first_line_indent(&*device.store, 2),
            0,
            "{when}: paragraph after scene break must draw flush left"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "as built");

    device.sleep();
    let device = reopen_same_size(&card);
    check(&device, "loaded from the cache");

    device.sleep();
    let device = reopen_resized(&card);
    check(&device, "replayed at another size");
}

/// Preformatted lines keep leading ideographic spaces (as no-break spaces)
/// and literal spaces before punctuation across styled runs, both on first
/// build and through cache and resize replay.
#[test]
fn preformatted_ideographic_space_and_punctuation_spacing_reach_the_page() {
    use proto::text::TextAlign;

    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body(
            "PreSpacing",
            "<pre>\u{3000}x\na , b\na <em>, b</em></pre>",
            41,
        ),
    );
    let expected = [
        ("\u{a0}x", TextAlign::Left, false),
        ("a , b", TextAlign::Left, false),
        ("a , b", TextAlign::Left, false),
    ];
    let check = |device: &Device, when: &str| {
        let plain: Vec<(String, TextAlign, bool)> = laid_lines(device)
            .into_iter()
            .map(|(text, align, indented)| {
                let mut clean = String::new();
                let mut chars = text.chars();
                while let Some(ch) = chars.next() {
                    if ch == display::font::STYLE_MARKER {
                        chars.next();
                    } else {
                        clean.push(ch);
                    }
                }
                (clean, align, indented)
            })
            .collect();
        let expected: Vec<(String, TextAlign, bool)> = expected
            .iter()
            .map(|(text, align, indented)| (text.to_string(), *align, *indented))
            .collect();
        assert_eq!(plain, expected, "{when}");
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "as built");

    device.sleep();
    let device = reopen_same_size(&card);
    check(&device, "loaded from the cache");

    device.sleep();
    let device = reopen_resized(&card);
    check(&device, "replayed at another size");
}

/// A linked stylesheet whose ZIP central-directory local header offset points
/// past the end of the archive is skipped as malformed rather than aborting
/// the book build with a card I/O fault.
#[test]
fn out_of_range_stylesheet_entry_is_skipped_without_failing_book_open() {
    let mut epub = epub_with_files(
        "DamagedCss",
        &[(
            r#"<link rel="stylesheet" href="../css/bad.css"/>"#,
            "<p>Readable chapter.</p>",
        )],
        &[("css/bad.css", "p { font-style: italic }")],
        43,
    );
    // Locate the central-directory header for "OEBPS/css/bad.css" and move
    // its local_header_offset past the archive's end.
    let needle = b"OEBPS/css/bad.css";
    let eocd = epub
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .expect("EOCD");
    let cd_start = u32::from_le_bytes(epub[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    let cd_rel = epub[cd_start..eocd]
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("central directory entry for bad.css");
    let header_at = cd_start + cd_rel - 46;
    assert_eq!(&epub[header_at..header_at + 4], b"PK\x01\x02");
    let past_eof = (epub.len() as u32) + 128;
    epub[header_at + 42..header_at + 46].copy_from_slice(&past_eof.to_le_bytes());

    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);
    let mut device = Device::wake(&card);
    open_book(&mut device);
    assert_eq!(device.store.block_style(0), FontStyle::Regular);
    assert_eq!(
        aligned_lines(&device),
        vec![(
            "Readable chapter.".to_string(),
            proto::text::TextAlign::Justify
        )]
    );
}

#[test]
fn overwide_preformatted_token_wraps_within_page_bounds() {
    use display::font::{FontSize, TypeSettings};
    use proto::text::TextRole;
    use ui::reading::{styled_text_ink_width, ReadingBlocks, READER_WRAP_SAFETY};

    let hashes = "#".repeat(384);
    let body = format!("<pre>{hashes}</pre>");
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Emphasis", &body, 44),
    );

    let check = |device: &Device, font_size: FontSize, when: &str| {
        let store = &*device.store;
        let page = store.page_box();
        let settings = TypeSettings {
            size: font_size,
            ..TypeSettings::DEFAULT
        };
        let limit = page.right - page.x_for(TextRole::Body) - READER_WRAP_SAFETY;
        assert!(store.block_count() > 1, "{when}: expected wrapped lines");
        let mut joined = String::new();
        for i in 0..store.block_count() {
            let text = store.block_text(i);
            let width = styled_text_ink_width(text, settings, store.block_style(i));
            assert!(
                width <= limit,
                "{when}: line {i} width {width} exceeds {limit}"
            );
            joined.push_str(text);
        }
        assert_eq!(joined, hashes, "{when}");
    };

    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, FontSize::Medium, "initial open");

    let reopened = reopen_same_size(&card);
    check(&reopened, FontSize::Medium, "cache reload");

    let resized = reopen_resized(&card);
    check(&resized, FontSize::Large, "resized replay");
}

#[test]
fn preformatted_spaces_survive_inline_style_boundaries() {
    let body = "<pre>a <em> b</em>\na<em> </em>b</pre>";
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Emphasis", body, 45),
    );

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("a \x1b1\u{a0}b".to_string(), FontStyle::Regular),
                ("a b".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };

    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

/// A first open walks on until it has a page to show, whatever the clock says,
/// so the blank chapters and the text after them share one stylesheet budget.
/// A background step ends on time instead, and the next one starts afresh.
#[test]
fn stylesheet_read_budget_exhaustion_does_not_fail_book_open() {
    let pad = " ".repeat(160 * 1024);
    let css = format!(".late {{ font-style: italic }}\n{pad}");
    let head_a = r#"<link rel="stylesheet" href="../css/a.css"/>"#;
    let head_b = r#"<link rel="stylesheet" href="../css/b.css"/>"#;
    for (blank_chapters, expected, when) in [
        (
            1,
            ("\x1b1Late.".to_string(), FontStyle::Italic),
            "a chapter within the budget should apply its stylesheet",
        ),
        (
            14,
            ("Late.".to_string(), FontStyle::Regular),
            "a chapter past the budget must stay readable without its stylesheet",
        ),
    ] {
        let chapters: Vec<(&str, &str)> = (0..=blank_chapters)
            .map(|i| {
                let head = if i % 2 == 0 { head_a } else { head_b };
                let body = if i < blank_chapters {
                    r#"<p class="late"></p>"#
                } else {
                    r#"<p class="late">Late.</p>"#
                };
                (head, body)
            })
            .collect();
        let card = Card::blank();
        card.put(
            &format!("BOOKS/{BOOK}"),
            &epub_with_files(
                "BudgetedCss",
                &chapters,
                &[("css/a.css", &css), ("css/b.css", &css)],
                46,
            ),
        );

        let mut device = Device::wake(&card);
        open_book(&mut device);
        assert_eq!(lines(&device), vec![expected], "{when}");
    }
}

#[test]
fn styled_opening_word_does_not_trigger_boilerplate_drop() {
    let body = concat!(
        r#"<p><span style="font-weight:bold">English</span> was her first language.</p>"#,
        r#"<p>The word <em>title</em> appeared twice.</p>"#,
        r#"<p>She typed “<em>project</em> gutenberg ebook.”</p>"#,
        r#"<p>Visit www.<em>gutenberg</em>.org for the full catalog.</p>"#,
        r#"<p>www.<em>gutenberg</em>.org</p>"#,
        r#"<p><em>English</em></p>"#,
        r#"<p><em>Project Gutenberg</em> eBook of Pride and Prejudice</p>"#,
    );
    let card = Card::blank();
    card.put(
        &format!("BOOKS/{BOOK}"),
        &epub_with_body("Emphasis", body, 47),
    );

    let check = |device: &Device, when: &str| {
        let mut paragraphs = Vec::new();
        let mut current = String::new();
        let mut first_style = None;
        for i in 0..device.store.block_count() {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(device.store.block_text(i));
            first_style.get_or_insert(device.store.block_style(i));
            if device.store.paragraph_end(i) {
                paragraphs.push((
                    core::mem::take(&mut current),
                    first_style.take().unwrap_or(FontStyle::Regular),
                ));
            }
        }
        assert!(
            current.is_empty(),
            "{when}: trailing unterminated block left buffered: {current:?}"
        );
        assert_eq!(
            paragraphs,
            vec![
                (
                    "\x1b2English \x1b0was her first language.".to_string(),
                    FontStyle::Bold,
                ),
                (
                    "The word \x1b1title \x1b0appeared twice.".to_string(),
                    FontStyle::Regular,
                ),
                (
                    "She typed “\x1b1project \x1b0gutenberg ebook.”".to_string(),
                    FontStyle::Regular,
                ),
                (
                    "Visit www.\x1b1gutenberg\x1b0.org for the full catalog.".to_string(),
                    FontStyle::Regular,
                ),
            ],
            "{when}"
        );
    };

    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn prose_spaces_between_styled_spans_reach_the_page() {
    let epub = epub_with_files(
        "SpanSpaces",
        &[(
            "<style>.x { font-style: italic }</style>",
            r#"<p><span class="x">New</span> <span class="x">York</span></p>"#,
        )],
        &[],
        48,
    );
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            laid_lines(device),
            vec![(
                "\x1b1New York".to_string(),
                proto::text::TextAlign::Justify,
                true
            )],
            "{when}"
        );
    };

    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn unlinked_chapter_style_applies_past_full_linked_table() {
    use core::fmt::Write as _;

    let mut big_css = String::new();
    for i in 0..300 {
        let _ = writeln!(big_css, ".u{i} {{ font-style: italic }}");
    }
    let epub = epub_with_files(
        "ReclaimCss",
        &[
            ("", "<p>First.</p>"),
            (
                r#"<link rel="stylesheet" href="../css/big.css"/>"#,
                r#"<p class="u0">Second.</p>"#,
            ),
            (
                "<style>.skip { display: none }</style>",
                r#"<p class="skip">Hidden.</p><p>Visible.</p>"#,
            ),
        ],
        &[("css/big.css", &big_css)],
        49,
    );
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.turn(1);
    assert_eq!(
        lines(&device),
        vec![("\x1b1Second.".to_string(), FontStyle::Italic)],
        "chapter 2 must apply the linked stylesheet before chapter 3 evicts it"
    );
    device.turn(1);
    assert_eq!(
        lines(&device),
        vec![("Visible.".to_string(), FontStyle::Regular)]
    );
}

#[test]
fn conditional_media_query_does_not_hide_text() {
    let epub = epub_with_files(
        "MediaQuery",
        &[(
            r#"<style media="screen and (min-width: 2000px)">.x { display: none }</style>"#,
            r#"<p class="x">Readable.</p>"#,
        )],
        &[],
        50,
    );
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let mut device = Device::wake(&card);
    open_book(&mut device);
    assert_eq!(
        lines(&device),
        vec![("Readable.".to_string(), FontStyle::Regular)]
    );
}

#[test]
fn suppressed_metadata_paragraph_does_not_leak_inline_image_to_next_paragraph() {
    let epub = indexed_epub(
        r#"<p>Credits Alice and Bob and Carol and Dave and Eve and Frank and Grace and Heidi <img src="mark.png"/></p><p>After.</p>"#,
    );
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);
    let mut device = Device::wake(&card);
    open_book(&mut device);
    device.settle();
    assert_eq!(
        lines(&device),
        vec![("After.".to_string(), FontStyle::Regular)]
    );
    assert_eq!(
        proto::image::token::inline_image_tokens(device.store.block_text(0)).count(),
        0
    );
}

#[test]
fn oversized_print_style_tag_does_not_hide_readable_text() {
    let long_title = "a".repeat(1100);
    let head =
        format!(r#"<style media="print" title="{long_title}">.x {{ display: none }}</style>"#);
    let epub = epub_with_files(
        "OversizedStyle",
        &[(&head, r#"<p class="x">Readable.</p>"#)],
        &[],
        51,
    );
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![("Readable.".to_string(), FontStyle::Regular)],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn oversized_paragraphs_bom_sheets_commented_media_and_heading_preline_work_end_to_end() {
    use proto::text::TextAlign;

    let long_title = "a".repeat(1100);
    let head = concat!(
        r#"<link rel="stylesheet" href="../css/base.css"/>"#,
        r#"<link rel="stylesheet" href="../css/override.css"/>"#,
        r#"<style media="print /* print, screen, or audio */">.hidden { display: none }</style>"#,
    );
    let body = format!(
        concat!(
            r#"<h1>Line  one&#10;Line two</h1>"#,
            r#"<div class="hidden">Kept under comment media.</div>"#,
            r#"<p class="x">Overridden after BOM.</p>"#,
            r#"<p style="display:block" title="{title}">Kept despite overflow.</p>"#,
        ),
        title = long_title,
    );
    let epub = epub_with_files(
        "ReviewRegressions",
        &[(head, &body)],
        &[
            ("css/base.css", ".x { display: none } p { display: none }"),
            (
                "css/override.css",
                "\u{feff}/* copyright */\n\n.x { display: block } h1 { white-space: pre-line }",
            ),
        ],
        52,
    );
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            aligned_lines(device),
            vec![
                ("Line one".to_string(), TextAlign::Center),
                ("Line two".to_string(), TextAlign::Center),
                ("Kept under comment media.".to_string(), TextAlign::Justify),
                ("Overridden after BOM.".to_string(), TextAlign::Justify),
                ("Kept despite overflow.".to_string(), TextAlign::Justify),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn stylesheet_activation_and_star_separator_margins_work_end_to_end() {
    let head = concat!(
        r#"<link rel="stylesheet" disabled="disabled" href="../css/disabled.css"/>"#,
        r#"<link rel="stylesheet" type="text/xsl" href="../css/xsl.css"/>"#,
        r#"<link rel="stylesheet" href="../css/base.css"/>"#,
        r#"<link rel="style&#115;heet" type="text&#47;css; charset=utf-8" media="only&#32;screen" href="..&#47;css&#47;override&#46;css"/>"#,
        r#"<link rel="stylesheet" href="../css/a&amp;amp;b.css"/>"#,
    );
    let body = concat!(
        r#"<p class="keep1">From disabled.</p>"#,
        r#"<p class="keep2">From xsl.</p>"#,
        r#"<p class="overridden">Overridden via entities.</p>"#,
        r#"<p class="amp">Single decoded entity.</p>"#,
        r#"<p>Before.</p>"#,
        r#"<p>***</p>"#,
        r#"<p style="margin-top: 2em">After.</p>"#,
        r#"<p style="margin-bottom: 2em">Before styled.</p>"#,
        r#"<p><em>***</em></p>"#,
        r#"<p style="margin-top: 2em">After styled.</p>"#,
        r#"<p style="margin-bottom: 2em">Before multi.</p>"#,
        r#"<p><em>*</em> <strong>*</strong> *</p>"#,
        r#"<p style="margin-top: 2em">After multi.</p>"#,
    );
    let epub = epub_with_files(
        "LinkAndStars",
        &[(head, body)],
        &[
            ("css/disabled.css", ".keep1 { display: none }"),
            ("css/xsl.css", ".keep2 { display: none }"),
            ("css/base.css", ".overridden { display: none }"),
            ("css/override.css", ".overridden { display: block }"),
            ("css/a&b.css", ".amp { display: none }"),
            ("css/a&amp;b.css", ".amp { font-weight: bold }"),
        ],
        53,
    );
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("From disabled.".to_string(), FontStyle::Regular),
                ("From xsl.".to_string(), FontStyle::Regular),
                ("Overridden via entities.".to_string(), FontStyle::Regular),
                ("\u{1b}2Single decoded entity.".to_string(), FontStyle::Bold),
                ("Before.".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                ("After.".to_string(), FontStyle::Regular),
                ("Before styled.".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                ("After styled.".to_string(), FontStyle::Regular),
                ("Before multi.".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                ("After multi.".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn preline_heading_with_leading_blank_line_generates_non_empty_toc_title() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:preline-toc</dc:identifier>
    <dc:title>PrelineToc</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Ch1</title>"#,
        r#"<style>h1 { white-space: pre-line }</style></head>"#,
        "<body><h1>\nChapter\nOne\n</h1><p>Body text.</p></body></html>",
    );
    let epub = support::zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
    ]);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(device.store.toc_count(), 1, "{when}: toc_count");
        assert_eq!(
            device.store.toc_item(0).map(|item| item.title),
            Some("Chapter One"),
            "{when}: generated TOC title"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn trace_book_reads_covers_eocd_sector_and_ignores_unrelated_zip() {
    use embedded_sdmmc::{Block, BlockDevice, BlockIdx};

    let target = epub_with_files("TargetBook", &[("", "<p>Hello</p>")], &[], 54);
    let unrelated = epub_with_files("OtherZip", &[("", "<p>Other</p>")], &[], 55);
    let card = Card::blank();
    let target_path = format!("BOOKS/{BOOK}");
    let other_path = "OTHER/Extra.epub";
    card.put(&target_path, &target);
    card.put(other_path, &unrelated);

    let target_extents = card.file_extents(&target_path);
    let other_extents = card.file_extents(other_path);
    assert!(!target_extents.is_empty());
    assert!(!other_extents.is_empty());
    // The final sector of the target EPUB holds central directory / EOCD data.
    let eocd_sector = (target_extents.last().unwrap().1 - 1) / 512;
    let other_sector = other_extents[0].0 / 512;

    let mut blk = [Block::new()];
    let hit = card.trace_book_reads(&target_path, || {
        card.disk
            .read(&mut blk, BlockIdx(eocd_sector as u32))
            .expect("read EOCD sector");
    });
    assert!(hit.epub, "EOCD sector read must set reads.epub");

    let miss = card.trace_book_reads(&target_path, || {
        card.disk
            .read(&mut blk, BlockIdx(other_sector as u32))
            .expect("read unrelated ZIP sector");
    });
    assert!(!miss.epub, "unrelated ZIP read must not set reads.epub");
}

#[test]
fn wrapped_soft_hyphen_heading_omits_layout_hyphen_from_generated_toc() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:wrapped-toc</dc:identifier>
    <dc:title>WrappedToc</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Ch1</title></head>"#,
        "<body><h1>Intro\nExtraordinary\u{00AD}supercalifragilisticexpialidociousness</h1><p>Body.</p></body></html>",
    );
    let epub = support::zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
    ]);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        let rendered = lines(device);
        assert!(
            rendered.len() >= 4
                && rendered[1].0.ends_with('-')
                && rendered
                    .iter()
                    .any(|(text, _)| text.contains("supercalifragilistic")),
            "{when}: expected soft-hyphen wrap in heading lines: {rendered:?}"
        );
        assert_eq!(device.store.toc_count(), 1, "{when}: toc_count");
        assert_eq!(
            device.store.toc_item(0).map(|item| item.title),
            Some("Intro Extraordinarysupercalifragilisticexpialidociousness"),
            "{when}: generated TOC title"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn justified_preline_overwide_token_keeps_character_splits_across_repair() {
    use display::font::{FontSize, TypeSettings};
    use proto::text::TextRole;
    use ui::reading::{styled_text_ink_width, READER_WRAP_SAFETY};

    let token = "#".repeat(200);
    let body = format!(r#"<p style="white-space: pre-line; text-align: justify">{token}</p>"#);
    let epub = epub_with_files("JustifiedPrelineSplit", &[("", &body)], &[], 56);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, font_size: FontSize, when: &str| {
        let store = &*device.store;
        let count = store.block_count();
        assert!(count >= 2, "{when}: expected multi-line split");
        let page = store.page_box();
        let settings = TypeSettings {
            size: font_size,
            ..TypeSettings::DEFAULT
        };
        let limit = page.right - page.x_for(TextRole::Body) - READER_WRAP_SAFETY;
        let mut combined = String::new();
        for i in 0..count {
            let line = store.block_text(i);
            let width = styled_text_ink_width(line, settings, store.block_style(i));
            assert!(
                width <= limit,
                "{when}: line {i} width {width} exceeds limit {limit}"
            );
            combined.push_str(line);
        }
        assert_eq!(combined, token, "{when}: characters lost or altered");
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, FontSize::Medium, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, FontSize::Medium, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, FontSize::Large, "resized replay");
}

#[test]
fn consecutive_same_role_headings_generate_first_heading_toc_title() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:consec-toc</dc:identifier>
    <dc:title>ConsecutiveToc</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
  </spine>
</package>"#;
    let ch1 = "<html><body><h2>Chapter One</h2><h2>Chapter Two</h2><p>Body.</p></body></html>";
    let epub = support::zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
    ]);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(device.store.toc_count(), 1, "{when}: toc_count");
        assert_eq!(
            device.store.toc_item(0).map(|item| item.title),
            Some("Chapter One"),
            "{when}: consecutive headings must not concatenate into one TOC entry"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn invisible_star_marks_and_pre_comments_preserve_expected_lines() {
    let body = concat!(
        r#"<pre><!-- note -->&#10;CommentedPre.</pre>"#,
        r#"<p style="margin-bottom: 2em">Before.</p>"#,
        r#"<p>***&lrm;</p>"#,
        r#"<p style="margin-top: 2em">After.</p>"#,
        r#"<p>Second.</p>"#,
        r#"<p style="margin-top: 2em">***&lrm; text</p>"#,
    );
    let epub = epub_with_files("PreCommentsAndLrmStars", &[("", body)], &[], 57);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("\u{a0}".to_string(), FontStyle::Regular),
                ("CommentedPre.".to_string(), FontStyle::Regular),
                ("Before.".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                ("After.".to_string(), FontStyle::Regular),
                ("Second.".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                ("*** text".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn oversized_tag_complete_important_class_keeps_paragraph_visible() {
    let long_title = "a".repeat(1100);
    let body = format!(
        "<p class=\"show\" style=\"display:none\" title=\"{long_title}\">Visible.</p><p>After.</p>"
    );
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:oversized-important</dc:identifier>
    <dc:title>OversizedImportantClass</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <html xmlns=\"http://www.w3.org/1999/xhtml\"><head>\
         <style>.show {{ display: block !important }}</style></head>\
         <body>{body}</body></html>"
    );
    let epub = support::zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
    ]);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("Visible.".to_string(), FontStyle::Regular),
                ("After.".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn missing_image_without_index_does_not_emit_orphan_scene_break() {
    let body = r#"<p>Before.</p><p style="margin-top: 2em"><img src="gone.png" alt=""/></p>"#;
    let epub = epub_with_files("NoImageIndexBreak", &[("", body)], &[], 59);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![("Before.".to_string(), FontStyle::Regular)],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn generated_toc_joins_styled_words_wrapped_without_space() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:styled-wrap-toc</dc:identifier>
    <dc:title>StyledWrapToc</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;
    let ch1 = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>"#,
        "<h1>Un<em>expectedheadinglongtokenforcingwraponboth</em></h1>",
        "<p>Body one.</p></body></html>",
    );
    let ch2 = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>"#,
        "<h1>A <em>longheadinglongtokenforcingwraponboth</em></h1>",
        "<p>Body two.</p></body></html>",
    );
    let epub = support::zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
        ("OEBPS/ch2.xhtml", ch2.as_bytes().to_vec()),
    ]);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(device.store.toc_count(), 2, "{when}: toc_count");
        assert_eq!(
            device.store.toc_item(0).map(|item| item.title),
            Some("Unexpectedheadinglongtokenforcingwraponboth"),
            "{when}: unspaced style boundary wrap"
        );
        assert_eq!(
            device.store.toc_item(1).map(|item| item.title),
            Some("A longheadinglongtokenforcingwraponboth"),
            "{when}: spaced style boundary wrap"
        );
        let heading_lines: Vec<String> = (0..device.store.block_count())
            .filter(|&i| {
                matches!(
                    device.store.block(i).map(|b| b.role),
                    Some(proto::text::TextRole::Heading1)
                )
            })
            .map(|i| {
                let mut plain = String::new();
                let mut chars = device.store.block_text(i).chars();
                while let Some(ch) = chars.next() {
                    if ch == display::font::STYLE_MARKER {
                        let _ = chars.next();
                    } else {
                        plain.push(ch);
                    }
                }
                plain
            })
            .collect();
        assert!(
            heading_lines.len() >= 2
                && heading_lines[0] == "Un"
                && heading_lines[1].starts_with("expected"),
            "{when}: heading must actually wrap right at the style boundary: {heading_lines:?}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn preformatted_leading_invisible_marks_preserve_tabs_and_blank_lines() {
    let body = "<pre>&#x200E;\tX\n&#x200E;\nY</pre>";
    let epub = epub_with_files("PreLrmTabsAndBlank", &[("", body)], &[], 60);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("\u{a0}\u{a0}\u{a0}\u{a0}X".to_string(), FontStyle::Regular),
                ("\u{a0}".to_string(), FontStyle::Regular),
                ("Y".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn invisible_prose_paragraphs_do_not_trigger_phantom_scene_breaks() {
    let body = concat!(
        "<p>&#x200E;</p>",
        "<p>&#x200B;</p>",
        "<p>&shy;</p>",
        "<p><em>&#x200E;</em></p>",
        "<p style=\"margin-top:2em\">First.</p>",
        "<p style=\"margin-top:2em\">&#x200E;</p>",
    );
    let epub = epub_with_files("InvisibleProseParagraphs", &[("", body)], &[], 61);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![("First.".to_string(), FontStyle::Regular)],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn generated_toc_finalizes_at_first_multibyte_truncation() {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:toc-truncate-multibyte</dc:identifier>
    <dc:title>TocTruncateMultibyte</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;
    let prefix58 = "A".repeat(58);
    let prefix56 = "B".repeat(56);
    let ch1 = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <html xmlns=\"http://www.w3.org/1999/xhtml\"><head>\
         <style>h1 {{ white-space: pre-line }}</style></head>\
         <body><h1>{prefix58}\n世界\nQ</h1><p>Body one.</p></body></html>"
    );
    let ch2 = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <html xmlns=\"http://www.w3.org/1999/xhtml\"><head>\
         <style>h1 {{ white-space: pre-line }}</style></head>\
         <body><h1>{prefix56}\na世界\nQ</h1><p>Body two.</p></body></html>"
    );
    let epub = support::zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
        ("OEBPS/ch2.xhtml", ch2.as_bytes().to_vec()),
    ]);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let expected_ch2 = format!("{prefix56} a");
    let check = |device: &Device, when: &str| {
        assert_eq!(device.store.toc_count(), 2, "{when}: toc_count");
        assert_eq!(
            device.store.toc_item(0).map(|item| item.title),
            Some(prefix58.as_str()),
            "{when}: space+multibyte overflow must finalize without appending Q"
        );
        assert_eq!(
            device.store.toc_item(1).map(|item| item.title),
            Some(expected_ch2.as_str()),
            "{when}: char-loop multibyte overflow must finalize without appending Q"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn preformatted_scene_break_keeps_indentation_and_leading_shy_has_no_blank_line() {
    let body = concat!(
        "<p>Before.</p>",
        "<p style=\"margin-top:2em;white-space:pre\"> <em>Hello</em></p>",
        "<p>Between.</p>",
        "<p style=\"margin-top:2em\"><em>&shy;</em>After.</p>",
    );
    let epub = epub_with_files("PreSceneBreakIndent", &[("", body)], &[], 62);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("Before.".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                (
                    format!("{}1\u{a0}Hello", display::font::STYLE_MARKER),
                    FontStyle::Italic,
                ),
                ("Between.".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                ("After.".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn preformatted_consecutive_br_preserves_blank_lines() {
    let body = "<pre>A<br/><br/>B</pre><p style=\"white-space:pre-line\">C<br/><br/>D</p>";
    let epub = epub_with_files("PreConsecutiveBr", &[("", body)], &[], 63);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("A".to_string(), FontStyle::Regular),
                ("\u{a0}".to_string(), FontStyle::Regular),
                ("B".to_string(), FontStyle::Regular),
                ("C".to_string(), FontStyle::Regular),
                ("\u{a0}".to_string(), FontStyle::Regular),
                ("D".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn whitespace_only_preformatted_blocks_do_not_produce_phantom_scene_breaks() {
    let body = concat!(
        "<pre> </pre>",
        "<pre> <em> </em></pre>",
        "<p style=\"margin-top:2em\">First.</p>",
        "<p style=\"margin-top:2em;white-space:pre\"> </p>",
        "<p style=\"margin-top:2em;white-space:pre\"> <em> </em></p>",
        "<pre style=\"margin-top:2em\"> </pre>",
        "<pre style=\"margin-top:2em\"> <em> </em></pre>",
    );
    let epub = epub_with_files("WhitespaceOnlyPre", &[("", body)], &[], 64);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![("First.".to_string(), FontStyle::Regular)],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn overwide_ideographic_preformatted_line_advances_anchor_by_source_bytes() {
    let ideographic_prefix = "\u{3000}".repeat(20);
    let body = format!("<pre>{ideographic_prefix}{}</pre>", "X".repeat(80));
    let epub = epub_with_files("IdeographicAnchorWrap", &[("", &body)], &[], 65);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        let store = &*device.store;
        assert!(store.block_count() >= 2, "{when}: expected wrap");
        let first_len = store.block_text(0).len();
        let nbsp_count = store
            .block_text(0)
            .chars()
            .filter(|&ch| ch == '\u{00A0}')
            .count();
        assert_eq!(nbsp_count, 20, "{when}: ideographic spaces kept as NBSP");
        let offset0 = store.block_offset(0).expect("block 0");
        let offset1 = store.block_offset(1).expect("block 1");
        // Each U+3000 is 3 source bytes vs 2 normalized NBSP bytes.
        assert_eq!(
            offset1 - offset0,
            (first_len + nbsp_count) as u32,
            "{when}: second wrapped line anchor must advance by source bytes"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn hyphenated_preformatted_ideographic_line_advances_anchor_by_source_bytes() {
    let ideographic_prefix = "\u{3000}".repeat(10);
    let body = format!("<pre>{ideographic_prefix}ABCD-{}</pre>", "X".repeat(80));
    let epub = epub_with_files("IdeographicHyphenAnchorWrap", &[("", &body)], &[], 66);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        let store = &*device.store;
        assert!(store.block_count() >= 2, "{when}: expected hyphen wrap");
        let first = store.block_text(0);
        assert!(
            first.ends_with("ABCD-"),
            "{when}: expected first line to break after hyphen, got {first:?}"
        );
        let offset0 = store.block_offset(0).expect("block 0");
        let offset1 = store.block_offset(1).expect("block 1");
        // 10 * 3 bytes for U+3000 + 5 bytes for "ABCD-" = 35 source bytes.
        assert_eq!(
            offset1 - offset0,
            35,
            "{when}: hyphen-split preformatted line anchor must advance by source bytes"
        );
        if store.block_count() >= 3 {
            let second_len = store.block_text(1).len() as u32;
            let offset2 = store.block_offset(2).expect("block 2");
            assert_eq!(
                offset2 - offset1,
                second_len,
                "{when}: subsequent wrapped slice must advance from post-hyphen raw offset"
            );
        }
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn self_closing_scene_separator_matches_closed_form() {
    let body = "<p style=\"margin-top:2em\">A</p><p style=\"margin:2em\"/><p>B</p>";
    let epub = epub_with_files("SelfClosingSeparator", &[("", body)], &[], 67);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("A".to_string(), FontStyle::Regular),
                ("* * *".to_string(), FontStyle::Regular),
                ("B".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn missing_image_without_index_preserves_preformatted_indentation() {
    let body = "<pre>  <img src=\"gone.png\" alt=\"\"/>Hello</pre>";
    let epub = epub_with_files("MissingImgPreIndent", &[("", body)], &[], 68);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![("\u{a0}\u{a0}Hello".to_string(), FontStyle::Regular)],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn justified_preline_ideographic_hyphen_repair_preserves_source_anchor() {
    let ideographic_prefix = "\u{3000}".repeat(10);
    let body = format!(
        "<p style=\"white-space:pre-line;text-align:justify\">{ideographic_prefix}ABCD-{}</p>",
        "X".repeat(80)
    );
    let epub = epub_with_files("JustifiedIdeographicHyphen", &[("", &body)], &[], 69);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        let store = &*device.store;
        assert!(store.block_count() >= 2, "{when}: expected hyphen wrap");
        let first = store.block_text(0);
        assert!(
            first.ends_with("ABCD-"),
            "{when}: expected first line to break after hyphen, got {first:?}"
        );
        let offset0 = store.block_offset(0).expect("block 0");
        let offset1 = store.block_offset(1).expect("block 1");
        // 10 * 3 bytes for U+3000 + 5 bytes for "ABCD-" = 35 source bytes (not 25).
        assert_eq!(
            offset1 - offset0,
            35,
            "{when}: justified pre-line anchor must advance by source bytes"
        );
        if store.block_count() >= 3 {
            let second_len = store.block_text(1).len() as u32;
            let offset2 = store.block_offset(2).expect("block 2");
            assert_eq!(
                offset2 - offset1,
                second_len,
                "{when}: subsequent line anchor must match post-hyphen slice"
            );
        }
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

#[test]
fn invisible_missing_image_does_not_add_extra_preformatted_line() {
    let body = concat!(
        "<pre>Alpha<img src=\"gone.png\" alt=\"\"/>\nBeta</pre>",
        "<pre><em>Alpha</em><img src=\"gone.png\" alt=\"\"/>\nBeta</pre>",
    );
    let epub = epub_with_files("InvisibleImgPreLine", &[("", body)], &[], 70);
    let card = Card::blank();
    card.put(&format!("BOOKS/{BOOK}"), &epub);

    let check = |device: &Device, when: &str| {
        assert_eq!(
            lines(device),
            vec![
                ("Alpha".to_string(), FontStyle::Regular),
                ("Beta".to_string(), FontStyle::Regular),
                ("\u{1b}1Alpha".to_string(), FontStyle::Italic),
                ("Beta".to_string(), FontStyle::Regular),
            ],
            "{when}"
        );
    };
    let mut device = Device::wake(&card);
    open_book(&mut device);
    check(&device, "initial open");

    device.sleep();
    let reopened = reopen_same_size(&card);
    check(&reopened, "cache reload");

    reopened.sleep();
    let resized = reopen_resized(&card);
    check(&resized, "resized replay");
}

fn indexed_epub(body: &str) -> Vec<u8> {
    const MARK_PNG: &[u8] = include_bytes!("../../fixtures/images/inline-symbol.png");
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:credits-img</dc:identifier><dc:title>CreditsImg</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="mark" href="mark.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let nav = r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>Nav</title></head><body><nav epub:type="toc"><ol><li><a href="ch1.xhtml">Ch1</a></li></ol></nav></body></html>"#;
    let ch1 = format!(r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>{body}</body></html>"#);
    support::zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#.to_vec(),
        ),
        ("OEBPS/content.opf", opf.as_bytes().to_vec()),
        ("OEBPS/nav.xhtml", nav.as_bytes().to_vec()),
        ("OEBPS/ch1.xhtml", ch1.as_bytes().to_vec()),
        ("OEBPS/mark.png", MARK_PNG.to_vec()),
    ])
}

#[test]
fn invisible_image_fallbacks_do_not_add_scene_breaks() {
    let card = Card::blank();
    let book = indexed_epub("<p>Before.</p><p style='margin-top:2em'>***<img src='gone.png' alt=''/></p><p>After.</p><p style='margin-top:2em'><img src='gone.png' alt='&#xFFFC;'/></p>");
    card.put(&format!("BOOKS/{BOOK}"), &book);
    let mut device = Device::wake(&card);
    open_book(&mut device);
    let text: Vec<_> = lines(&device).into_iter().map(|(s, _)| s).collect();
    assert_eq!(text, ["Before.", "* * *", "After."]);
}

#[test]
fn preformatted_image_fallbacks_keep_their_own_lines() {
    let card = Card::blank();
    let book = indexed_epub("<pre><img src='gone.png' alt='&#x3000;'/>\nX\n<img src='gone.png' alt='&#x3000;'/>\nY</pre>");
    card.put(&format!("BOOKS/{BOOK}"), &book);
    let mut device = Device::wake(&card);
    open_book(&mut device);
    let check = |device: &Device| {
        let text: Vec<_> = lines(device).into_iter().map(|(s, _)| s).collect();
        let italic_space = "\u{1b}1\u{a0}";
        assert_eq!(text, [italic_space, "X", italic_space, "Y"]);
    };
    check(&device);
    device.sleep();
    check(&reopen_resized(&card));
}

#[test]
fn preformatted_word_anchor_includes_stripped_image_marks() {
    for (prefix, expected) in [("", 2), ("\u{fffc}", 5)] {
        let body = format!("<pre>A {prefix}{}</pre>", "X".repeat(80));
        let card = Card::blank();
        card.put(&format!("BOOKS/{BOOK}"), &indexed_epub(&body));
        let check = |device: &Device| {
            let store = &*device.store;
            assert_eq!(store.block_text(0), "A");
            assert!(store.block_text(1).starts_with('X'));
            assert_eq!(
                store.block_offset(1).unwrap() - store.block_offset(0).unwrap(),
                expected
            );
        };
        let mut device = Device::wake(&card);
        open_book(&mut device);
        check(&device);
        device.sleep();
        let cached = reopen_same_size(&card);
        check(&cached);
        cached.sleep();
        check(&reopen_resized(&card));
    }
}
