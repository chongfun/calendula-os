//! The gray faces against the 1-bit faces they are drawn in place of. A
//! `one-bit` build has neither the faces nor the layer they are drawn on.
#![cfg(not(feature = "one-bit"))]

use display::fb::{FbFrame, Framebuffer};
use display::font::{family_weighted, BitmapFont, FontFamily, FontSize, FontStyle, FontWeight};
use display::gray::{gray_weighted, EvenSpacing, GrayFont, GrayGlyph, Tone};

struct Face {
    name: String,
    gray: &'static GrayFont,
    font: &'static BitmapFont,
}

/// Every combination of the type settings that has gray shapes.
fn faces() -> Vec<Face> {
    let mut faces = Vec::new();
    for family in [FontFamily::Literata, FontFamily::Merriweather] {
        for size in [FontSize::Small, FontSize::Medium, FontSize::Large] {
            for weight in [FontWeight::Normal, FontWeight::Heavy] {
                for style in [
                    FontStyle::Regular,
                    FontStyle::Italic,
                    FontStyle::Bold,
                    FontStyle::BoldItalic,
                ] {
                    faces.push(Face {
                        name: format!("{family:?} {size:?} {weight:?} {style:?}"),
                        gray: gray_weighted(family, size, weight, style).expect("a built-in face"),
                        font: family_weighted(family, size, weight, style),
                    });
                }
            }
        }
    }
    faces
}

fn fingerprint(hash: u64, bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(hash, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

#[test]
fn every_glyph_unpacks_to_its_whole_box() {
    for face in faces() {
        for &code in face.font.codepoints {
            let glyph = face.gray.glyph(face.font, code).expect("a listed glyph");
            let size = usize::from(glyph.width) * usize::from(glyph.height);
            assert_eq!(glyph.tones().count(), size, "{} U+{code:04X}", face.name);
            assert_eq!(
                glyph.has_ink(),
                glyph.tones().any(|tone| tone != Tone::White),
                "{} U+{code:04X}",
                face.name
            );
        }
    }
}

/// A gray face paired with the wrong 1-bit face would space its letters for
/// another weight or size. Ink within a pixel or so of the 1-bit ink on every
/// side says the two belong together.
#[test]
fn gray_letters_cover_the_same_place_as_the_1_bit_ones() {
    for face in faces() {
        for code in (b'0'..=b'z').filter(u8::is_ascii_alphanumeric) {
            let (metric, _) = face.font.glyph(code.into()).unwrap();
            let glyph = face.gray.glyph(face.font, code.into()).unwrap();
            let edges = |left: i8, top: i8, width: u8, height: u8| {
                let (left, top) = (i32::from(left), i32::from(top));
                [left, top, left + i32::from(width), top + i32::from(height)]
            };
            let bitmap = edges(
                metric.x_offset,
                metric.y_offset,
                metric.width,
                metric.height,
            );
            let gray = edges(glyph.x_offset, glyph.y_offset, glyph.width, glyph.height);
            assert!(
                bitmap.iter().zip(gray).all(|(a, b)| (a - b).abs() <= 2),
                "{} {:?}: 1-bit {bitmap:?}, gray {gray:?}",
                face.name,
                char::from(code)
            );
        }
    }
}

/// Which faces a regeneration moved. Paste the table the failure prints once
/// the pages have been looked at.
#[test]
fn the_shipped_faces_are_pinned() {
    let rows: Vec<String> = faces()
        .iter()
        .map(|face| {
            let (mut gray, mut black, mut hash) = (0u32, 0u32, 0xcbf2_9ce4_8422_2325);
            for &code in face.font.codepoints {
                let glyph = face.gray.glyph(face.font, code).unwrap();
                let box_bytes = [
                    glyph.width,
                    glyph.height,
                    glyph.x_offset as u8,
                    glyph.y_offset as u8,
                    glyph.shift_fp as u8,
                ];
                hash = fingerprint(hash, box_bytes);
                hash = fingerprint(hash, glyph.tones().map(|tone| tone as u8));
                gray += glyph.tones().filter(|&tone| tone == Tone::Gray).count() as u32;
                black += glyph.tones().filter(|&tone| tone == Tone::Black).count() as u32;
            }
            format!("{}: gray {gray}, black {black}, {hash:016x}", face.name)
        })
        .collect();
    let actual = rows.join("\n");
    assert!(actual == PINNED.trim(), "gray faces changed:\n{actual}");
}

#[test]
fn a_custom_font_has_no_gray_shapes() {
    let style = FontStyle::Regular;
    assert!(gray_weighted(
        FontFamily::Custom,
        FontSize::Medium,
        FontWeight::Normal,
        style
    )
    .is_none());
}

fn literata(code: char) -> GrayGlyph<'static> {
    let (family, size, weight, style) = (
        FontFamily::Literata,
        FontSize::Medium,
        FontWeight::Normal,
        FontStyle::Regular,
    );
    gray_weighted(family, size, weight, style)
        .unwrap()
        .glyph(family_weighted(family, size, weight, style), code as u16)
        .unwrap()
}

#[test]
fn spacing_carries_half_the_rounding_error() {
    let mut glyph = literata('n');
    glyph.shift_fp = 0;
    let mut spacing = EvenSpacing::default();
    // 10.4375 rounds down, leaving the letter 7/16 early.
    assert_eq!(spacing.place(10 * 16 + 7, &glyph), 10);
    // Alone 20.5625 rounds up. The early letter before pulls it down too.
    assert_eq!(EvenSpacing::default().place(20 * 16 + 9, &glyph), 21);
    assert_eq!(spacing.place(20 * 16 + 9, &glyph), 20);
}

#[test]
fn a_space_forgets_the_rounding_error() {
    let mut glyph = literata('n');
    glyph.shift_fp = 0;
    let mut spacing = EvenSpacing::default();
    spacing.place(10 * 16 + 7, &glyph);
    assert_eq!(spacing.place(15 * 16, &literata(' ')), 15);
    assert_eq!(spacing.place(20 * 16 + 9, &glyph), 21);
}

#[test]
fn a_letter_stays_within_a_pixel_of_where_it_belongs() {
    let mut spacing = EvenSpacing::default();
    let mut pen_fp = 0;
    for (step, code) in "Whatvillagenever".chars().cycle().take(2_000).enumerate() {
        let glyph = literata(code);
        let at = spacing.place(pen_fp, &glyph);
        let error = at * 16 - pen_fp - i32::from(glyph.shift_fp);
        assert!(
            error.abs() <= 16,
            "{code:?} at step {step} is {error}/16 px off"
        );
        pen_fp += 150 + (step as i32 * 7) % 31;
    }
}

const PINNED: &str = "
Literata Small Normal Regular: gray 15948, black 65350, 39c26e972e72aedf
Literata Small Normal Italic: gray 22574, black 57250, 0c2ecbfe1f8cee25
Literata Small Normal Bold: gray 18947, black 84959, cf34bc791143d3e3
Literata Small Normal BoldItalic: gray 28269, black 78366, b72fe83feab2f054
Literata Small Heavy Regular: gray 23300, black 75200, 32b55e35d2c92ce8
Literata Small Heavy Italic: gray 26255, black 68999, 1500c152287c8c56
Literata Small Heavy Bold: gray 18947, black 84959, cf34bc791143d3e3
Literata Small Heavy BoldItalic: gray 28269, black 78366, b72fe83feab2f054
Literata Medium Normal Regular: gray 25786, black 83869, 5292ca2acb03bbd9
Literata Medium Normal Italic: gray 33202, black 75972, 757c3efc74a1d3d3
Literata Medium Normal Bold: gray 24685, black 116757, 931afd2b02a9eb17
Literata Medium Normal BoldItalic: gray 29098, black 108359, 8023733d3a209f8a
Literata Medium Heavy Regular: gray 21627, black 106703, b02bb0a6bb512bd6
Literata Medium Heavy Italic: gray 31440, black 94575, c2d08bc2acca838d
Literata Medium Heavy Bold: gray 24685, black 116757, 931afd2b02a9eb17
Literata Medium Heavy BoldItalic: gray 29098, black 108359, 8023733d3a209f8a
Literata Large Normal Regular: gray 70709, black 110931, 4eb33ada8cb29939
Literata Large Normal Italic: gray 73873, black 102211, 54600bbc16e278c5
Literata Large Normal Bold: gray 68304, black 158489, 7fd092922e9d5e97
Literata Large Normal BoldItalic: gray 70579, black 146426, 6c390c8f6bbddac9
Literata Large Heavy Regular: gray 63880, black 141461, 7168e1ca4d89d6db
Literata Large Heavy Italic: gray 70051, black 130682, 8067465d62908bf4
Literata Large Heavy Bold: gray 68304, black 158489, 7fd092922e9d5e97
Literata Large Heavy BoldItalic: gray 70579, black 146426, 6c390c8f6bbddac9
Merriweather Small Normal Regular: gray 37707, black 121911, 8d55466c244661db
Merriweather Small Normal Italic: gray 44459, black 111182, 8d14c69db928f74b
Merriweather Small Normal Bold: gray 39434, black 140928, 434d31d8095ccf08
Merriweather Small Normal BoldItalic: gray 47100, black 126298, 9eb8c77fa552f5c2
Merriweather Small Heavy Regular: gray 39434, black 140928, 434d31d8095ccf08
Merriweather Small Heavy Italic: gray 47100, black 126298, 9eb8c77fa552f5c2
Merriweather Small Heavy Bold: gray 39434, black 140928, 434d31d8095ccf08
Merriweather Small Heavy BoldItalic: gray 47100, black 126298, 9eb8c77fa552f5c2
Merriweather Medium Normal Regular: gray 50635, black 167709, f464948b9bbd0836
Merriweather Medium Normal Italic: gray 49119, black 155507, fb8e817955eacca5
Merriweather Medium Normal Bold: gray 51076, black 193604, 7c7fe751dec04e5a
Merriweather Medium Normal BoldItalic: gray 51450, black 177439, b77c4b970167bbc0
Merriweather Medium Heavy Regular: gray 51076, black 193604, 7c7fe751dec04e5a
Merriweather Medium Heavy Italic: gray 51450, black 177439, b77c4b970167bbc0
Merriweather Medium Heavy Bold: gray 51076, black 193604, 7c7fe751dec04e5a
Merriweather Medium Heavy BoldItalic: gray 51450, black 177439, b77c4b970167bbc0
Merriweather Large Normal Regular: gray 46352, black 247231, e359ae7e5447b125
Merriweather Large Normal Italic: gray 53025, black 228591, 68bcde94690b3dcc
Merriweather Large Normal Bold: gray 40261, black 283795, df8228557cab43db
Merriweather Large Normal BoldItalic: gray 50643, black 261093, b6cb4ab2773af06d
Merriweather Large Heavy Regular: gray 40261, black 283795, df8228557cab43db
Merriweather Large Heavy Italic: gray 50643, black 261093, b6cb4ab2773af06d
Merriweather Large Heavy Bold: gray 40261, black 283795, df8228557cab43db
Merriweather Large Heavy BoldItalic: gray 50643, black 261093, b6cb4ab2773af06d
";

fn gray_frame(frame: FbFrame) -> Framebuffer {
    let mut fb = Framebuffer::new();
    fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
    fb.set_frame(frame);
    fb
}

/// A pixel of a frame, read through its drawing frame.
fn tone_at(fb: &Framebuffer, x: usize, y: usize) -> Tone {
    let (nx, ny) = fb.frame().map_to_native(x, y).expect("inside the frame");
    if !fb.native_pixel(nx, ny) {
        Tone::Black
    } else if fb
        .gray_plane()
        .is_some_and(|gray| !gray.native_pixel(nx, ny))
    {
        Tone::Gray
    } else {
        Tone::White
    }
}

/// Drawing unpacks a glyph its own faster way. Every glyph must come out as
/// `tones` describes it.
#[test]
fn every_glyph_draws_as_its_tones() {
    for frame in [FbFrame::Portrait, FbFrame::Landscape] {
        let mut fb = gray_frame(frame);
        for face in faces() {
            for &code in face.font.codepoints {
                let glyph = face.gray.glyph(face.font, code).expect("a listed glyph");
                fb.clear(true);
                glyph.draw(&mut fb, 5, 9);
                let mut tones = glyph.tones();
                for y in 0..usize::from(glyph.height) {
                    for x in 0..usize::from(glyph.width) {
                        assert_eq!(
                            tone_at(&fb, 5 + x, 9 + y),
                            tones.next().expect("a tone"),
                            "{} U+{code:04X} ({x}, {y}) {frame:?}",
                            face.name
                        );
                    }
                }
            }
        }
    }
}

/// Menus are drawn over a page, so white has to cover gray however it is drawn.
#[test]
fn white_covers_gray_and_a_clear_removes_it() {
    let solid = [0xFFu8; 100];
    let draws: [fn(&mut Framebuffer); 5] = [
        |fb| fb.set_pixel(12, 20, true),
        |fb| fb.fill_span(8, 20, 9, true),
        |fb| fb.blit_row(8, 20, &[0xFF, 0xFF], 9, true),
        |fb| fb.blit_bitmap(8, 18, &[0xFF; 8], 8, 8, true),
        |fb| {
            let rows = display::fb::ImageRows {
                bits: &[0xFF; 4],
                stride: 1,
                width: 8,
                first_row: 0,
            };
            fb.blit(8, 18, rows);
        },
    ];
    for frame in [
        FbFrame::Portrait,
        FbFrame::Landscape,
        FbFrame::LandscapeFlipped,
    ] {
        for (index, draw) in draws.iter().enumerate() {
            let mut fb = gray_frame(frame);
            fb.blit_gray(0, 0, &solid, 20, 33);
            assert_eq!(tone_at(&fb, 12, 20), Tone::Gray);
            draw(&mut fb);
            assert_eq!(tone_at(&fb, 12, 20), Tone::White, "draw {index} {frame:?}");
            assert_eq!(tone_at(&fb, 2, 20), Tone::Gray, "draw {index} {frame:?}");

            let mut copy = gray_frame(FbFrame::Native);
            copy.copy_from(&fb);
            assert!(copy.same_as(&fb));
            fb.blit_gray(12, 20, &[0x80], 1, 1);
            assert!(!copy.same_as(&fb));
            fb.clear(true);
            assert!(fb.gray_plane().is_none());
            assert!(fb.same_as(&Framebuffer::new()));
            copy.copy_from(&fb);
            assert!(copy.same_as(&fb));
        }
    }
}

/// A refresh is skipped when the next frame matches the glass, so gray that
/// nobody can see must not make two frames differ.
#[test]
fn covered_gray_does_not_make_frames_differ() {
    let mut black = gray_frame(FbFrame::Portrait);
    black.set_pixel(30, 40, false);
    let mut covered = gray_frame(FbFrame::Portrait);
    covered.blit_gray(30, 40, &[0x80], 1, 1);
    covered.set_pixel(30, 40, false);
    assert!(covered.gray_plane().is_some());
    assert!(covered.same_as(&black) && black.same_as(&covered));

    let mut erased = gray_frame(FbFrame::Portrait);
    erased.blit_gray(30, 40, &[0x80], 1, 1);
    assert!(!erased.same_as(&Framebuffer::new()) && !Framebuffer::new().same_as(&erased));
    erased.set_pixel(30, 40, true);
    assert!(erased.same_as(&Framebuffer::new()) && Framebuffer::new().same_as(&erased));
}

/// Card fonts can have letters larger than any built-in one.
#[test]
fn a_glyph_over_forty_pixels_a_side_is_drawn() {
    let (width, height) = (45u8, 60u8);
    // Black, gray and white in turn, as `10`, `11` and `0`.
    let count = usize::from(width) * usize::from(height);
    let pattern = [true, false, true, true, false];
    let bits: Vec<bool> = pattern.into_iter().cycle().take(count * 2).collect();
    let bits: Vec<u8> = bits
        .chunks(8)
        .map(|byte| byte.iter().fold(0, |all, bit| all << 1 | u8::from(*bit)) << (8 - byte.len()))
        .collect();
    let glyph = GrayGlyph {
        width,
        height,
        x_offset: 0,
        y_offset: 0,
        shift_fp: 0,
        bits: &bits,
    };
    let mut fb = Framebuffer::new();
    fb.attach_gray(Box::leak(Box::new(Framebuffer::new())));
    glyph.draw(&mut fb, 10, 20);
    let gray = fb.gray_plane().expect("a gray plane");
    for (at, tone) in glyph.tones().enumerate() {
        let (x, y) = (10 + at % usize::from(width), 20 + at / usize::from(width));
        let want = [Tone::Black, Tone::Gray, Tone::White][at % 3];
        assert_eq!(tone, want);
        assert_eq!(!fb.pixel(x, y), want == Tone::Black, "{x} {y}");
        assert_eq!(!gray.pixel(x, y), want == Tone::Gray, "{x} {y}");
    }
}
