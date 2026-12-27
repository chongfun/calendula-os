//! Holds the crate to the built-in Literata, which FreeType drew.

use std::collections::BTreeSet;

use display::font::{family_weighted, BitmapFont, FontFamily, FontSize, FontStyle, FontWeight};
use display::gray::{gray_weighted, GrayFont, Tone};
use outline_font::{FontFile, Letter, Tones, Workspace};

const TTF: &[u8] = include_bytes!("../fixtures/literata.ttf");
const OTF: &[u8] = include_bytes!("../fixtures/literata.otf");
const VARIABLE: &[u8] = include_bytes!("../fixtures/literata-variable.ttf");

const SIZES: [(FontSize, u8); 3] = [
    (FontSize::Small, 19),
    (FontSize::Medium, 22),
    (FontSize::Large, 26),
];

fn built_in(size: FontSize, weight: FontWeight) -> (&'static BitmapFont, &'static GrayFont) {
    let (family, style) = (FontFamily::Literata, FontStyle::Regular);
    let gray = gray_weighted(family, size, weight, style);
    (family_weighted(family, size, weight, style), gray.unwrap())
}

/// The inked pixels, by column and row from the pen on the baseline.
type Ink = BTreeSet<(i32, i32, bool)>;

fn ink(x: i8, y: i8, width: u8, tones: impl Iterator<Item = Tone>) -> Ink {
    let mut ink = Ink::new();
    for (at, tone) in tones.enumerate() {
        let (column, row) = (at % usize::from(width), at / usize::from(width));
        if tone != Tone::White {
            let spot = (i32::from(x) + column as i32, i32::from(y) + row as i32);
            ink.insert((spot.0, spot.1, tone == Tone::Black));
        }
    }
    ink
}

fn tones(letter: &Letter) -> Vec<Tone> {
    let mut bits = letter
        .bits
        .iter()
        .flat_map(|byte| (0..8).map(move |bit| byte & (0x80 >> bit) != 0));
    let count = usize::from(letter.width) * usize::from(letter.height);
    let tones = (0..count).map(|_| match bits.next().unwrap() {
        false => Tone::White,
        true if bits.next().unwrap() => Tone::Gray,
        true => Tone::Black,
    });
    let tones = tones.collect();
    assert!(bits.count() < 8, "bytes left over");
    tones
}

#[derive(Debug, Default)]
struct Match {
    letters: usize,
    /// The part of the built-in ink that differs.
    off: f32,
    worst_shift: i32,
    worst_advance: i32,
}

fn compare(data: &[u8], weight: u16, size: (FontSize, u8), against: FontWeight) -> Match {
    let file = FontFile::open(data, weight).unwrap();
    let face = file.face(size.1).unwrap();
    let (font, gray) = built_in(size.0, against);
    let mut work = Workspace::default();
    let mut result = Match::default();
    let (mut inked, mut off) = (0, 0);
    for &codepoint in font.codepoints {
        let ch = char::from_u32(codepoint.into()).unwrap();
        let Some(letter) = face.letter(ch, Tones::WithGray, &mut work) else {
            continue;
        };
        let want = gray.glyph(font, codepoint).unwrap();
        let tones = tones(&letter).into_iter();
        let got = ink(letter.x_offset, letter.y_offset, letter.width, tones);
        let ink = ink(want.x_offset, want.y_offset, want.width, want.tones());
        let shift = i32::from(letter.shift_fp) - i32::from(want.shift_fp);
        let advance = i32::from(face.advance_fp(ch).unwrap())
            - i32::from(font.metric(codepoint).unwrap().advance_fp);
        // A pixel of the other tone is in both sets, so count spots.
        let spots: BTreeSet<_> = got
            .symmetric_difference(&ink)
            .map(|&(x, y, _)| (x, y))
            .collect();
        result.letters += 1;
        inked += ink.len();
        off += spots.len();
        result.worst_shift = result.worst_shift.max(shift.abs());
        result.worst_advance = result.worst_advance.max(advance.abs());
    }
    result.off = off as f32 / inked as f32;
    result
}

#[test]
fn a_ttf_draws_the_built_in_letters() {
    for size in SIZES {
        let result = compare(TTF, 400, size, FontWeight::Normal);
        assert_eq!(result.letters, 104);
        assert!(result.off < 0.001, "{result:?}");
        assert!(result.worst_shift <= 1, "{result:?}");
        // The built-in advances are whole pixels, and these are not.
        assert!(result.worst_advance <= 8, "{result:?}");
    }
}

/// FreeType hints the curves of the two files apart by as much.
#[test]
fn an_otf_draws_nearly_the_built_in_letters() {
    for size in SIZES {
        let result = compare(OTF, 400, size, FontWeight::Normal);
        assert_eq!(result.letters, 104);
        assert!(result.off < 0.05, "{result:?}");
        assert!(result.worst_advance <= 8, "{result:?}");
    }
}

#[test]
fn a_variable_font_follows_the_weight() {
    for size in SIZES {
        for (weight, against) in [(400, FontWeight::Normal), (600, FontWeight::Heavy)] {
            let result = compare(VARIABLE, weight, size, against);
            assert_eq!(result.letters, 37);
            assert!(result.off < 0.06, "{result:?}");
            assert!(result.worst_advance <= 8, "{result:?}");
        }
        let result = compare(VARIABLE, 400, size, FontWeight::Heavy);
        assert!(result.off > 0.3, "{result:?}");
    }
}

#[test]
fn a_weight_past_the_end_of_the_axis_is_the_last_one() {
    let shape = |weight| {
        let file = FontFile::open(VARIABLE, weight).unwrap();
        let face = file.face(22).unwrap();
        face.letter('g', Tones::WithGray, &mut Workspace::default())
            .unwrap()
    };
    assert_eq!(shape(u16::MAX), shape(900));
    assert_eq!(shape(0), shape(200));
    assert_ne!(shape(900), shape(200));
}

#[test]
fn the_kerning_is_the_built_in_kerning() {
    for data in [TTF, OTF] {
        let kerning = FontFile::open(data, 400).unwrap().kerning();
        for (size, px) in SIZES {
            let want = built_in(size, FontWeight::Normal).0.kerning.iter();
            let want: Vec<_> = want
                .map(|pair| (pair.left, pair.right, pair.adjust_fp))
                .collect();
            let got = kerning.pairs(px).into_iter();
            let got: Vec<_> = got
                .map(|pair| (pair.left, pair.right, pair.adjust))
                .collect();
            assert!(got.len() > 900);
            assert_eq!(got, want);
        }
    }
}

#[test]
fn a_space_has_a_width_and_no_pixels() {
    let file = FontFile::open(TTF, 400).unwrap();
    let face = file.face(22).unwrap();
    let space = face.letter(' ', Tones::WithGray, &mut Workspace::default());
    assert_eq!(space, Some(Letter::default()));
    assert!(face.advance_fp(' ').unwrap() > 16);
}

#[test]
fn a_letter_the_font_lacks_is_none() {
    let file = FontFile::open(TTF, 400).unwrap();
    let face = file.face(22).unwrap();
    assert_eq!(
        face.letter('\u{3042}', Tones::WithGray, &mut Workspace::default()),
        None
    );
    assert_eq!(face.advance_fp('\u{3042}'), None);
}

/// A letter must not depend on what was drawn before it.
#[test]
fn a_used_workspace_draws_the_same() {
    let file = FontFile::open(TTF, 400).unwrap();
    let face = file.face(26).unwrap();
    let mut used = Workspace::default();
    for ch in ('!'..='~').chain('!'..='~') {
        let fresh = face.letter(ch, Tones::WithGray, &mut Workspace::default());
        assert_eq!(face.letter(ch, Tones::WithGray, &mut used), fresh, "{ch}");
    }
}
