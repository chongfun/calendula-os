//! A damaged file gives wrong letters or none. It must not panic, since that
//! resets the reader, or take long, since nothing else runs meanwhile.

use std::time::{Duration, Instant};

use outline_font::{FontFile, Tones, Workspace};

const FONTS: [&[u8]; 3] = [
    include_bytes!("../fixtures/literata.ttf"),
    include_bytes!("../fixtures/literata.otf"),
    include_bytes!("../fixtures/literata-variable.ttf"),
];

/// Far over what a whole font takes here, unoptimized and on a busy machine.
const TOO_LONG: Duration = Duration::from_secs(5);

fn use_all_of(data: &[u8], what: &str) {
    let start = Instant::now();
    if let Some(file) = FontFile::open(data, 600) {
        if let Some(face) = file.face(26) {
            let mut work = Workspace::default();
            for ch in "gW&@ e".chars() {
                let _ = face.advance_fp(ch);
                let _ = face.letter(ch, Tones::WithGray, &mut work);
            }
        }
        let _ = file.kerning().pairs(26);
    }
    let took = start.elapsed();
    assert!(took < TOO_LONG, "{what} took {took:?}");
}

/// The same numbers on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }
}

fn u16_at(data: &[u8], at: usize) -> usize {
    usize::from(u16::from_be_bytes([data[at], data[at + 1]]))
}

/// Where each table starts, and its length.
fn tables(data: &[u8]) -> Vec<(usize, usize)> {
    let long = |at| u16_at(data, at) << 16 | u16_at(data, at + 2);
    let records = (0..u16_at(data, 4)).map(|i| 12 + i * 16);
    records.map(|at| (long(at + 8), long(at + 12))).collect()
}

#[test]
fn files_that_are_not_fonts_do_not_open() {
    assert!(FontFile::open(b"", 400).is_none());
    assert!(FontFile::open(b"CALENDULA FONT PACK, NOT A TTF", 400).is_none());
    assert!(FontFile::open(&[0; 4096], 400).is_none());
}

/// Such a font would draw every page empty.
#[test]
fn a_font_with_no_units_to_the_em_does_not_open() {
    for font in FONTS {
        let head = (12..)
            .step_by(16)
            .find(|at| font[*at..].starts_with(b"head"));
        let at = head.unwrap() + 8;
        let head = u16_at(font, at) << 16 | u16_at(font, at + 2);
        let mut damaged = font.to_vec();
        damaged[head + 18..head + 20].fill(0);
        assert!(FontFile::open(font, 400).is_some());
        assert!(FontFile::open(&damaged, 400).is_none());
    }
}

#[test]
fn a_file_cut_short_does_not_panic() {
    for font in FONTS {
        for len in (0..font.len()).step_by(font.len() / 40) {
            use_all_of(&font[..len], &format!("{len} bytes"));
        }
    }
}

#[test]
fn changed_bytes_do_not_panic() {
    let runs = std::env::var("DAMAGE_RUNS").map_or(80, |runs| runs.parse().unwrap());
    let mut random = Random(0x5EED);
    for font in FONTS {
        let tables = tables(font);
        for run in 0..runs {
            let mut data = font.to_vec();
            for _ in 0..1 + random.below(6) {
                // By table, so the small ones that name sizes get their share.
                // The start of a table is where its counts and offsets are.
                let (start, len) = tables[random.below(tables.len())];
                let len = if random.below(2) == 0 {
                    len.min(64)
                } else {
                    len
                };
                let value = [0, 0xFF, 0x7F, 0x80, random.below(256) as u8][random.below(5)];
                data[start + random.below(len)] = value;
            }
            use_all_of(&data, &format!("run {run}"));
        }
    }
}
