//! TTF and OTF families on the card: what a scan lists, and what a page loads.
#![cfg(feature = "outline-fonts")]

mod support;

use display::font::{FontSize, FontStyle, FontWeight};
use outline_font::Refused;
use storage::outline_fonts::{CardFault, OutlineFonts, Tones, Want, LOADED_BYTES};
use support::Card;

static TTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.ttf");
static OTF: &[u8] = include_bytes!("../../outline-font/fixtures/literata.otf");
static VARIABLE: &[u8] = include_bytes!("../../outline-font/fixtures/literata-variable.ttf");

const REGULAR: Want = Want {
    size: FontSize::Medium,
    weight: FontWeight::Normal,
    style: FontStyle::Regular,
};
const BOLD: Want = Want {
    style: FontStyle::Bold,
    ..REGULAR
};

/// A card with these files under the fonts folder.
fn card_with(files: &[(&str, &[u8])]) -> Card {
    let card = Card::blank();
    card.make_short_folder("READER");
    card.make_short_folder("READER/FONTS");
    for (path, bytes) in files {
        card.put(&format!("READER/FONTS/{path}"), bytes);
    }
    card
}

fn scanned(card: &Card) -> OutlineFonts {
    let mut fonts = OutlineFonts::new(LOADED_BYTES, Tones::WithGray);
    card.session(|root| fonts.scan(root)).unwrap();
    fonts
}

fn prepare(
    card: &Card,
    fonts: &mut OutlineFonts,
    family: usize,
    want: Want,
    text: &str,
) -> Result<(), Refused> {
    let card = &mut card.for_storage();
    fonts.prepare(card, family, want, text.chars(), &mut || true)
}

fn names(fonts: &OutlineFonts) -> Vec<&str> {
    fonts.names().collect()
}

#[test]
fn each_folder_of_fonts_is_a_family() {
    let card = card_with(&[
        ("Source Serif 4/SourceSerif4-Regular.otf", OTF),
        ("literata/Literata-Regular.ttf", TTF),
        ("literata/OFL.txt", b"a license"),
        ("literata/._Literata-Regular.ttf", b"a sidecar"),
        ("Empty/readme.txt", b"no fonts"),
        ("Broken/Broken.ttf", b"not a font"),
        ("Cut short/Literata.ttf", &TTF[..TTF.len() - 100]),
        ("Loose.ttf", TTF),
        ("PACK.FNT", b"a font pack"),
    ]);
    assert_eq!(names(&scanned(&card)), ["literata", "Source Serif 4"]);
    assert!(names(&scanned(&Card::blank())).is_empty());
}

#[test]
fn a_page_loads_a_file_and_draws_its_letters() {
    let card = card_with(&[("Literata/Literata-Regular.ttf", TTF)]);
    let mut fonts = scanned(&card);
    assert!(fonts.letter(0, REGULAR, 'a').is_none());
    prepare(&card, &mut fonts, 0, REGULAR, "a page").unwrap();
    let letter = fonts.letter(0, REGULAR, 'g').unwrap();
    assert!(letter.has_ink());
    let ink = letter
        .tones()
        .filter(|tone| *tone != display::gray::Tone::White);
    assert!(ink.count() > 40);
    assert!(!fonts.letter(0, REGULAR, ' ').unwrap().has_ink());

    // Everything is in memory now, so the card is left alone.
    card.disk.refuse_next_reads(1000);
    prepare(&card, &mut fonts, 0, REGULAR, "page a").unwrap();
}

#[test]
fn a_missing_style_uses_the_closest() {
    let card = card_with(&[
        ("Fixed/Regular.ttf", TTF),
        ("Variable/Variable.ttf", VARIABLE),
    ]);
    let mut fonts = scanned(&card);
    let mut shapes = |family| {
        [REGULAR, BOLD].map(|want| {
            prepare(&card, &mut fonts, family, want, "n").unwrap();
            let tones = fonts.letter(family, want, 'n').unwrap().tones();
            tones.map(|tone| tone as u8).collect::<Vec<_>>()
        })
    };
    let [regular, bold] = shapes(0);
    assert_eq!(regular, bold, "one weight stands in for both");
    let [regular, bold] = shapes(1);
    assert_ne!(regular, bold, "a variable font has a real bold");
}

#[test]
fn a_file_over_the_limit_is_left_out() {
    let card = card_with(&[("Literata/Literata.ttf", TTF)]);
    let mut fonts = OutlineFonts::new(TTF.len() - 1, Tones::WithGray);
    card.session(|root| fonts.scan(root)).unwrap();
    assert!(names(&fonts).is_empty());
}

#[test]
fn a_card_that_fails_keeps_the_list() {
    let card = card_with(&[("Literata/Literata.ttf", TTF)]);
    let mut fonts = scanned(&card);
    let mut faults = 0;
    for reads in 0..40 {
        let failed = card.session(|root| {
            card.disk.refuse_read_in(Some(reads));
            fonts.scan(root)
        });
        card.disk.refuse_read_in(None);
        faults += usize::from(failed == Err(CardFault));
        assert_eq!(names(&fonts), ["Literata"], "after {reads} reads");
    }
    assert!(faults > 3, "{faults}");

    let mut failing = card.for_storage();
    failing.refuse_read_in_after_mount(12);
    let text = "a".chars();
    let failed = fonts.prepare(&mut failing, 0, REGULAR, text, &mut || true);
    card.disk.refuse_read_in(None);
    assert_eq!(failed, Err(Refused::Unread));
    prepare(&card, &mut fonts, 0, REGULAR, "a").unwrap();
}

/// One bad file must not hide the other families at every boot.
#[test]
fn a_family_that_cannot_be_read_does_not_hide_the_others() {
    let card = card_with(&[("Bad/Bad.otf", OTF), ("Good/Good.ttf", TTF)]);
    // Fail each read in turn on a fresh scan, as a bad sector does at boot.
    let mut seen = Vec::new();
    for reads in 0..40 {
        let mut fonts = OutlineFonts::new(LOADED_BYTES, Tones::WithGray);
        let scanned = card.session(|root| {
            card.disk.refuse_read_in(Some(reads));
            fonts.scan(root)
        });
        card.disk.refuse_read_in(None);
        if scanned.is_err() {
            seen.push(names(&fonts).join(" "));
        }
    }
    assert!(seen.contains(&"Good".into()), "{seen:?}");
    assert!(seen.contains(&"Bad".into()), "{seen:?}");
}

/// Copying a folder again can put its files in another order. The family is
/// still the same one, so the same font has to be drawn.
#[test]
fn the_order_of_the_files_does_not_change_the_font() {
    // Both are upright and regular.
    let two: [(&str, &[u8]); 2] = [("Two/A.ttf", TTF), ("Two/B.otf", OTF)];
    let [there, back] = [[two[0], two[1]], [two[1], two[0]]].map(|files| {
        let card = card_with(&files);
        let mut fonts = scanned(&card);
        prepare(&card, &mut fonts, 0, REGULAR, "abcdefg").unwrap();
        "abcdefg"
            .chars()
            .map(|ch| fonts.letter(0, REGULAR, ch).unwrap().bits.to_vec())
            .collect::<Vec<_>>()
    });
    assert!(there == back);
}
