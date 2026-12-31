//! A sample of a finished pack, read back through the firmware's own decoder.

use proto::font_pack::{
    font_pack_codepoint_index, FontPackFaceRecord, FontPackHeader, FONT_PACK_FACE_RECORD_BYTES,
    FONT_PACK_KERNING_BYTES, FONT_PACK_METRIC_BYTES,
};

use crate::pack::READER_GLYPH_BYTES;

/// The width of an X4 page, so lines break about where a reader's would.
pub const WIDTH: usize = 480;
const MARGIN: i32 = 12;
const PAPER: [u8; 4] = [238, 236, 226, 255];
const INK: [u8; 4] = [22, 22, 20, 255];
const SAMPLE: &str = "\u{201C}How quickly daft jumping zebras vex!\u{201D} It was 9:45, and \
                      the fox had 1,206 reasons to go home: a caf\u{E9}, na\u{EF}ve hope, \
                      and an old letter.";

/// Looks up the kerning adjustment (in sixteenths of a pixel) between two
/// characters in a face's sorted 6-byte pair table.
fn kerning_adjust(pairs: &[u8], left: char, right: char) -> i32 {
    let (Ok(left), Ok(right)) = (
        u16::try_from(u32::from(left)),
        u16::try_from(u32::from(right)),
    ) else {
        return 0;
    };
    let count = pairs.len() / FONT_PACK_KERNING_BYTES;
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let rec = &pairs[mid * FONT_PACK_KERNING_BYTES..][..FONT_PACK_KERNING_BYTES];
        let key = (
            u16::from_le_bytes([rec[0], rec[1]]),
            u16::from_le_bytes([rec[2], rec[3]]),
        );
        match key.cmp(&(left, right)) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                return i32::from(i16::from_le_bytes([rec[4], rec[5]]));
            }
        }
    }
    0
}

/// Draws the sample in one face of the pack, as RGBA rows of [`WIDTH`].
pub fn draw(pack: &[u8], face: usize) -> Option<Vec<u8>> {
    let header = FontPackHeader::decode(pack).ok()?;
    if face >= usize::from(header.face_count) {
        return None;
    }
    let at = (header.face_table_offset as usize)
        .checked_add(face.checked_mul(FONT_PACK_FACE_RECORD_BYTES)?)?;
    let face = FontPackFaceRecord::decode(pack.get(at..)?).ok()?;
    let metric = |letter: char| -> Option<&[u8]> {
        let index = font_pack_codepoint_index(u16::try_from(u32::from(letter)).ok()?)?;
        let at = (face.metrics_offset as usize)
            .checked_add(index.checked_mul(FONT_PACK_METRIC_BYTES)?)?;
        pack.get(at..at.checked_add(FONT_PACK_METRIC_BYTES)?)
    };
    let kern_len = (face.kerning_count as usize).checked_mul(FONT_PACK_KERNING_BYTES)?;
    let kern_start = face.kerning_offset as usize;
    let kern_end = kern_start.checked_add(kern_len)?;
    let pairs = pack.get(kern_start..kern_end).unwrap_or(&[]);
    // In sixteenths of a pixel.
    let advance = |letter| metric(letter).map_or(0, |m| i32::from(m[10]) | i32::from(m[11]) << 8);
    let run_width = |text: &str| {
        let mut width = 0;
        let mut prev = None;
        for ch in text.chars() {
            if let Some(p) = prev {
                width += kerning_adjust(pairs, p, ch);
            }
            width += advance(ch);
            prev = Some(ch);
        }
        width
    };

    let max_line = (WIDTH as i32 - 2 * MARGIN) * 16;
    let mut lines: Vec<String> = vec![String::new()];
    for word in SAMPLE.split(' ') {
        let current = lines.last_mut()?;
        if current.is_empty() {
            current.push_str(word);
            continue;
        }
        let mut candidate = current.clone();
        candidate.push(' ');
        candidate.push_str(word);
        if run_width(&candidate) > max_line {
            lines.push(word.to_string());
        } else {
            *current = candidate;
        }
    }

    let line_height = i32::from(face.line_height);
    let height = lines.len() * usize::from(face.line_height) + 2 * MARGIN as usize;
    let mut out = PAPER.repeat(WIDTH * height);
    for (row, line) in lines.iter().enumerate() {
        let baseline = MARGIN + row as i32 * line_height + i32::from(face.baseline);
        let mut pen = MARGIN * 16;
        let mut prev = None;
        for letter in line.chars() {
            if let Some(p) = prev {
                pen += kerning_adjust(pairs, p, letter);
            }
            prev = Some(letter);
            let Some(m) = metric(letter) else { continue };
            let rel = u32::from_le_bytes([m[0], m[1], m[2], m[3]]) as usize;
            let bitmap_len = usize::from(u16::from_le_bytes([m[4], m[5]]));
            let bitmap = (face.bitmap_offset as usize).checked_add(rel)?;
            let (width, rows) = (usize::from(m[6]), usize::from(m[7]));
            let row_bytes = width.div_ceil(8);
            let glyph_len = row_bytes.checked_mul(rows)?;
            let left = (pen + 8) / 16 + i32::from(m[8] as i8);
            let top = baseline + i32::from(m[9] as i8);
            if glyph_len <= READER_GLYPH_BYTES && glyph_len <= bitmap_len {
                for y in 0..rows {
                    for x in 0..width {
                        let at = bitmap.checked_add(y * row_bytes + x / 8)?;
                        let byte = pack.get(at)?;
                        let (px, py) = (left + x as i32, top + y as i32);
                        let inside =
                            (0..WIDTH as i32).contains(&px) && (0..height as i32).contains(&py);
                        if inside && byte & (0x80 >> (x % 8)) != 0 {
                            let at = (py as usize * WIDTH + px as usize) * 4;
                            out[at..at + 4].copy_from_slice(&INK);
                        }
                    }
                }
            }
            pen += advance(letter);
        }
    }
    Some(out)
}
