//! The studio held against `tools/build_font_pack.py` and the firmware's
//! decoder. `fixtures/make.py` made the fonts and the tool's answers.

use std::collections::BTreeMap;

use proto::font_pack::{
    check_font_pack, decode_font_pack_name, font_pack_codepoint_index, FontPackFaceRecord,
    FontPackHasher, FontPackHeader, FontPackSource, FONT_PACK_CODEPOINT_COUNT,
    FONT_PACK_FACE_RECORD_BYTES,
};

use crate::pack::{build, codepoints, FontError, Pack, PackError, Source, Sources, SIZES};
use crate::*;

struct SliceSource<'a>(&'a [u8]);

impl FontPackSource for SliceSource<'_> {
    fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<(), ()> {
        let start = offset as usize;
        let end = start.checked_add(out.len()).ok_or(())?;
        let slice = self.0.get(start..end).ok_or(())?;
        out.copy_from_slice(slice);
        Ok(())
    }
}

const HINTED: &[u8] = include_bytes!("../fixtures/hinted.ttf");
const PLAIN: &[u8] = include_bytes!("../fixtures/plain.ttf");

fn source(font: &[u8]) -> Option<Source> {
    Some(Source::new(font.to_vec()).expect("a font"))
}

fn regular(font: &[u8]) -> Sources {
    [source(font), None, None, None]
}

fn pack(sources: &Sources) -> Pack {
    build(sources, "Fixture").expect("a pack")
}

fn face(pack: &[u8], index: usize) -> FontPackFaceRecord {
    let header = FontPackHeader::decode(pack).unwrap();
    let at = header.face_table_offset as usize + index * FONT_PACK_FACE_RECORD_BYTES;
    FontPackFaceRecord::decode(&pack[at..]).unwrap()
}

/// A glyph as the pack stores it: box, advance and rows.
fn stored(pack: &[u8], face: &FontPackFaceRecord, codepoint: u16) -> ([i32; 4], u16, Vec<u8>) {
    let index = font_pack_codepoint_index(codepoint).unwrap();
    let m = &pack[face.metrics_offset as usize + index * 12..][..12];
    let offset = u32::from_le_bytes([m[0], m[1], m[2], m[3]]) as usize;
    let len = usize::from(u16::from_le_bytes([m[4], m[5]]));
    let rows = &pack[face.bitmap_offset as usize + offset..][..len];
    (
        [
            m[6].into(),
            m[7].into(),
            (m[8] as i8).into(),
            (m[9] as i8).into(),
        ],
        u16::from_le_bytes([m[10], m[11]]),
        rows.to_vec(),
    )
}

#[test]
fn the_firmware_decoder_reads_a_pack() {
    let sources = [source(HINTED), None, source(PLAIN), None];
    let Pack { bytes, too_big } = build(&sources, "  My Typeface ").unwrap();
    assert_eq!(too_big, 0);

    let header = FontPackHeader::decode(&bytes).unwrap();
    assert_eq!(header.total_len as usize, bytes.len());
    assert_eq!(header.face_count, 12);
    assert_eq!(header.codepoint_count, FONT_PACK_CODEPOINT_COUNT);
    assert_eq!(header.style_bits, 0b0101);
    let name = &bytes[header.name_offset as usize..][..header.name_len.into()];
    let name = decode_font_pack_name::<63>(header, name).unwrap();
    assert_eq!(name, "My Typeface");
    let mut hasher = FontPackHasher::default();
    hasher.update(&bytes);
    let digest = hasher.finish();
    assert_eq!(header.identity, digest);
    let mut source = SliceSource(&bytes);
    assert_eq!(
        check_font_pack(&mut source, bytes.len() as u32, digest),
        Ok(header)
    );

    let mut end = header.data_offset;
    for index in 0..12 {
        let face = face(&bytes, index);
        let style = index % 4;
        assert_eq!(
            (face.size_px, face.line_height, face.baseline),
            SIZES[index / 4]
        );
        assert_eq!(usize::from(face.style), style);
        // Italic and bold italic are borrowed.
        assert_eq!(face.flags, (style % 2) as u32);
        assert_eq!(face.metric_count, FONT_PACK_CODEPOINT_COUNT.into());
        assert_eq!(face.metrics_offset, end);
        assert_eq!(face.bitmap_offset, end + face.metric_count * 12);
        assert_eq!(face.kerning_offset, face.bitmap_offset + face.bitmap_len);
        end = face.kerning_offset + face.kerning_count * 6;
        for codepoint in codepoints() {
            let ([width, height, ..], _, rows) = stored(&bytes, &face, codepoint);
            assert_eq!(rows.len() as i32, (width + 7) / 8 * height);
        }
    }
    assert_eq!(end, header.total_len);
    // Regular lends to italic, and bold to bold italic.
    let glyph = |index| stored(&bytes, &face(&bytes, index), u16::from(b'g'));
    assert_eq!(glyph(0), glyph(1));
    assert_eq!(glyph(2), glyph(3));
    assert_ne!(glyph(0), glyph(2));
}

/// The identities pin the bytes on every machine that runs this, so a pack
/// does not depend on the browser that made it.
#[test]
fn the_same_fonts_give_the_same_bytes() {
    for (font, identity) in [
        (HINTED, 0xfe7d_7fb1_14bc_80be),
        (PLAIN, 0x5eab_6843_0bac_e30d),
    ] {
        let first = pack(&regular(font)).bytes;
        assert!(first == pack(&regular(font)).bytes);
        let found = FontPackHeader::decode(&first).unwrap().identity;
        assert_eq!(found, identity, "{found:#018x}");
    }
}

struct Agreement {
    glyphs: usize,
    boxes: usize,
    ink: usize,
    changed: usize,
}

/// Checks advances and kerning, which have to match, and counts the rest.
fn against_the_tool(font: &[u8], answers: &str) -> Agreement {
    let bytes = pack(&regular(font)).bytes;
    let mut found = Agreement {
        glyphs: 0,
        boxes: 0,
        ink: 0,
        changed: 0,
    };
    let mut kerning: BTreeMap<u8, Vec<[i32; 3]>> = BTreeMap::new();
    for line in answers.lines().filter(|line| !line.starts_with('#')) {
        let fields: Vec<&str> = line.split(' ').collect();
        let size: u8 = fields[0].parse().unwrap();
        let hex = |field: &str| i32::from_str_radix(field, 16).unwrap();
        if fields[1] == "kern" {
            let pair = [hex(fields[2]), hex(fields[3]), fields[4].parse().unwrap()];
            kerning.entry(size).or_default().push(pair);
            continue;
        }
        let index = SIZES.iter().position(|&(px, ..)| px == size).unwrap();
        let codepoint = hex(fields[1]) as u16;
        let (frame, advance, rows) = stored(&bytes, &face(&bytes, index * 4), codepoint);
        // A thin space the font lacks is a share of the em, and the tool
        // rounds that share after scaling it. It may be a sixteenth off.
        let off = i32::from(advance) - fields[6].parse::<i32>().unwrap();
        let slack = i32::from((0x2000..0x200B).contains(&codepoint));
        assert!(off.abs() <= slack, "{size}px U+{codepoint:04X} by {off}");
        let theirs: [i32; 4] = std::array::from_fn(|i| fields[2 + i].parse().unwrap());
        let their_rows: Vec<u8> = (0..fields[7].len() / 2)
            .map(|i| hex(&fields[7][i * 2..i * 2 + 2]) as u8)
            .collect();
        found.glyphs += 1;
        found.boxes += usize::from(frame == theirs);
        let inked = |[width, height, left, top]: [i32; 4], rows: &[u8], x: i32, y: i32| {
            let (x, y) = (x - left, y - top);
            (0..width).contains(&x)
                && (0..height).contains(&y)
                && rows[((width + 7) / 8 * y + x / 8) as usize] & (0x80 >> (x % 8)) != 0
        };
        for y in -64..64 {
            for x in -64..64 {
                let (ours, tool) = (inked(frame, &rows, x, y), inked(theirs, &their_rows, x, y));
                found.ink += usize::from(tool);
                found.changed += usize::from(ours != tool);
            }
        }
    }
    for (index, (px, ..)) in SIZES.iter().enumerate() {
        let face = face(&bytes, index * 4);
        let pairs = &bytes[face.kerning_offset as usize..][..face.kerning_count as usize * 6];
        let ours: Vec<[i32; 3]> = pairs
            .chunks(6)
            .map(|p| {
                let field = |i| u16::from_le_bytes([p[i], p[i + 1]]);
                [field(0).into(), field(2).into(), i32::from(field(4) as i16)]
            })
            .collect();
        assert_eq!(ours, kerning[px], "{px}px");
    }
    found
}

/// The hinted font runs FreeType's bytecode rules and the plain one its own
/// hinter. The ports differ a little from FreeType, by whole rows at most.
#[test]
fn glyphs_match_the_python_tool() {
    let hinted = against_the_tool(HINTED, include_str!("../fixtures/hinted.txt"));
    let plain = against_the_tool(PLAIN, include_str!("../fixtures/plain.txt"));
    for (name, found) in [("hinted", hinted), ("plain", plain)] {
        let summary = format!(
            "{name}: {} of {} boxes, {} of {} ink pixels changed",
            found.boxes, found.glyphs, found.changed, found.ink
        );
        println!("{summary}");
        assert!(found.boxes * 100 >= found.glyphs * 97, "{summary}");
        assert!(found.changed * 100 <= found.ink * 2, "{summary}");
    }
}

#[test]
fn files_that_are_not_usable_fonts_are_refused() {
    let refused = |data: &[u8]| Source::new(data.to_vec()).err();
    assert_eq!(refused(b""), Some(FontError::Damaged));
    assert_eq!(refused(b"%PDF-1.7 not a font"), Some(FontError::Damaged));
    assert_eq!(refused(b"wOF2 and more"), Some(FontError::WebFont));
    assert_eq!(refused(b"wOFF and more"), Some(FontError::WebFont));
    let half = &HINTED[..HINTED.len() / 2];
    assert_eq!(refused(half), Some(FontError::Damaged));
    // A table directory that holds nothing.
    assert_eq!(
        refused(&[0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        Some(FontError::Damaged)
    );
}

/// A scrambled font is refused, or drawn as far as it goes. It never panics,
/// which would stop the page's module.
#[test]
fn a_broken_font_never_stops_the_studio() {
    for step in [7, 31, 97, 401] {
        for offset in 0..6 {
            let mut font = PLAIN.to_vec();
            for at in (300 + offset * step / 6..font.len()).step_by(step) {
                font[at] ^= 0xA5;
            }
            if let Ok(source) = Source::new(font) {
                let _ = build(&[Some(source), None, None, None], "Scrambled");
            }
        }
    }
}

#[test]
fn a_pack_needs_a_regular_font_and_a_short_name() {
    let error = |sources: &Sources, name: &str| build(sources, name).err();
    let sources = regular(PLAIN);
    assert_eq!(
        error(&[None, source(PLAIN), None, None], "X"),
        Some(PackError::NoRegular)
    );
    assert_eq!(error(&sources, "  "), Some(PackError::NameEmpty));
    // The limit is in bytes, and these are two each.
    let name = "\u{E9}".repeat(32);
    assert_eq!(error(&sources, &name), Some(PackError::NameTooLong));
    assert_eq!(error(&sources, &name[..62]), None);
}

/// The calls the page makes, in its order.
#[test]
fn the_page_can_build_a_pack_and_preview_it() {
    let choose = |style: usize, font: &[u8]| {
        x4f_font_buffer(font.len());
        with(|studio| studio.file.copy_from_slice(font));
        x4f_font_set(style)
    };
    let start = |name: &str| {
        with(|studio| studio.name[..name.len()].copy_from_slice(name.as_bytes()));
        x4f_build_start(name.len())
    };
    assert_eq!(start("Fixture"), NO_REGULAR);
    assert_eq!(choose(0, b"nonsense"), FontError::Damaged as u32);
    assert_eq!(choose(0, HINTED), 0);
    assert_eq!(x4f_font_covered(0), 108);
    assert_eq!(choose(2, PLAIN), 0);
    x4f_font_clear(2);
    assert_eq!(x4f_font_covered(2), 0);
    assert_eq!(start(""), NAME_EMPTY);
    assert_eq!(start(&"n".repeat(64)), NAME_TOO_LONG);

    assert_eq!(x4f_pack_len(), 0);
    assert_eq!(x4f_preview_draw(0, 0), 0);
    assert_eq!(start("Fixture"), WORKING);
    let steps = (1..).find(|_| x4f_build_step() != WORKING);
    assert_eq!(steps, Some(x4f_build_steps()));
    assert_eq!(x4f_build_step(), NO_REGULAR);

    let expected = pack(&regular(HINTED)).bytes;
    assert!(with(
        |studio| studio.pack.as_ref().unwrap().bytes == expected
    ));
    assert_eq!(x4f_pack_len(), expected.len());
    let heights = [0, 1, 2].map(|size| x4f_preview_draw(size, 0));
    assert!(heights.is_sorted() && heights[0] > 60, "{heights:?}");
    let dark = with(|studio| studio.preview.chunks(4).filter(|px| px[0] < 128).count());
    assert!(dark > 2000, "{dark}");
    assert_eq!(x4f_preview_draw(3, 0), 0);
    assert_eq!(x4f_preview_draw(12, 0), 0);

    // A damaged replacement clears the previous slot and drops the old pack.
    assert_eq!(choose(0, b"nonsense"), FontError::Damaged as u32);
    assert_eq!(x4f_font_covered(0), 0);
    assert_eq!(x4f_pack_len(), 0);
    assert_eq!(start("Fixture"), NO_REGULAR);
}
