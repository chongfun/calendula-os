//! Builds a pack on the host, and says how it differs from another one.
//!
//! ```text
//! cargo run --release --example build -- OUT.FNT Regular.ttf [Italic.ttf Bold.ttf BoldItalic.ttf]
//! cargo run --release --example build -- --compare TOOL.FNT OUT.FNT
//! ```
//!
//! With `TOOL.FNT` from `tools/build_font_pack.py` and the same font files,
//! the second form measures how close the two rasterizers are.

use proto::font_pack::{FontPackFaceRecord, FontPackHeader, FONT_PACK_FACE_RECORD_BYTES};
use x4_web_fonts::pack::{build, codepoints, Source, Sources};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage = || {
        eprintln!(
            "usage:\n  build OUT.FNT Regular.ttf [Italic.ttf Bold.ttf BoldItalic.ttf]\n  build --compare TOOL.FNT OUT.FNT"
        );
        std::process::exit(2);
    };
    let read = |path: &String| std::fs::read(path).unwrap_or_else(|err| panic!("{path}: {err}"));
    if args.is_empty() {
        usage();
    }
    if args[0] == "--compare" {
        if args.len() != 3 {
            usage();
        }
        return compare(&read(&args[1]), &read(&args[2]));
    }
    if args.len() < 2 {
        usage();
    }
    let mut sources = Sources::default();
    for (slot, path) in sources.iter_mut().zip(&args[1..]) {
        *slot = Some(Source::new(read(path)).unwrap_or_else(|err| panic!("{path}: {err:?}")));
    }
    let pack = build(&sources, "X").unwrap_or_else(|err| panic!("{err:?}"));
    println!("{} bytes", pack.bytes.len());
    std::fs::write(&args[0], pack.bytes).unwrap();
}

struct Drawn<'a> {
    frame: [i32; 4],
    advance: u16,
    rows: &'a [u8],
}

impl Drawn<'_> {
    fn ink(&self, x: i32, y: i32) -> bool {
        let [left, top, width, height] = self.frame;
        let (x, y) = (x - left, y - top);
        (0..width).contains(&x)
            && (0..height).contains(&y)
            && self.rows[((width + 7) / 8 * y + x / 8) as usize] & (0x80 >> (x % 8)) != 0
    }
}

fn face(pack: &[u8], index: usize) -> FontPackFaceRecord {
    let header = FontPackHeader::decode(pack).unwrap();
    let at = header.face_table_offset as usize + index * FONT_PACK_FACE_RECORD_BYTES;
    FontPackFaceRecord::decode(&pack[at..]).unwrap()
}

fn drawn<'a>(pack: &'a [u8], face: &FontPackFaceRecord, index: usize) -> Drawn<'a> {
    let at = face.metrics_offset as usize + index * 12;
    let m = &pack[at..at + 12];
    let bitmap =
        face.bitmap_offset as usize + u32::from_le_bytes([m[0], m[1], m[2], m[3]]) as usize;
    Drawn {
        frame: [
            m[8] as i8 as i32,
            m[9] as i8 as i32,
            m[6].into(),
            m[7].into(),
        ],
        advance: u16::from_le_bytes([m[10], m[11]]),
        rows: &pack[bitmap..bitmap + usize::from(u16::from_le_bytes([m[4], m[5]]))],
    }
}

fn compare(tool: &[u8], ours: &[u8]) {
    let verbose = std::env::var_os("VERBOSE").is_some();
    let (mut glyphs, mut advances, mut frames, mut bitmaps) = (0, 0, 0, 0);
    let (mut ink, mut our_ink, mut changed) = (0u64, 0u64, 0u64);
    let mut kerning = 0;
    for index in 0..12 {
        let (a, b) = (face(tool, index), face(ours, index));
        let pairs = |pack: &[u8], face: &FontPackFaceRecord| {
            let at = face.kerning_offset as usize;
            pack[at..at + face.kerning_count as usize * 6].to_vec()
        };
        kerning += usize::from(pairs(tool, &a) == pairs(ours, &b));
        for (i, codepoint) in codepoints().enumerate() {
            let (x, y) = (drawn(tool, &a, i), drawn(ours, &b, i));
            let mut differs = 0;
            for row in -128..=255 {
                for column in -128..=255 {
                    let (p, q) = (x.ink(column, row), y.ink(column, row));
                    ink += u64::from(p);
                    our_ink += u64::from(q);
                    differs += u64::from(p != q);
                }
            }
            changed += differs;
            glyphs += 1;
            advances += usize::from(x.advance == y.advance);
            frames += usize::from(x.frame == y.frame);
            bitmaps += usize::from(differs == 0);
            if verbose && (x.advance != y.advance || x.frame != y.frame) {
                println!(
                    "{}px style {} U+{codepoint:04X}: advance {} {}, box {:?} {:?}, {differs} px",
                    a.size_px, a.style, x.advance, y.advance, x.frame, y.frame
                );
            }
        }
    }
    let share = |n: usize| 100.0 * n as f64 / glyphs as f64;
    println!(
        "advances {:.2}%, boxes {:.2}%, bitmaps {:.2}%, changed ink {:.2}%, ink {:.2}%, kerning {kerning}/12",
        share(advances),
        share(frames),
        share(bitmaps),
        100.0 * changed as f64 / ink as f64,
        100.0 * our_ink as f64 / ink as f64,
    );
}
