use crate::blake2s::Blake2s64;
use heapless::String;

pub const FONT_PACK_MAGIC: &[u8; 4] = b"X4FT";
pub const FONT_PACK_VERSION: u16 = 1;
pub const FONT_PACK_HEADER_BYTES: usize = 64;
pub const FONT_PACK_FACE_RECORD_BYTES: usize = 64;
pub const FONT_PACK_METRIC_BYTES: usize = 12;
pub const FONT_PACK_KERNING_BYTES: usize = 6;
pub const FONT_PACK_MAX_NAME_BYTES: usize = 63;
pub const FONT_PACK_DIR: &str = "FONTS";
pub const FONT_PACK_FILE: &str = "CUSTOM.FNT";
/// The extension of a pack file in [`FONT_PACK_DIR`], as its 8.3 name has it.
pub const FONT_PACK_EXTENSION: &str = "FNT";
/// The most packs the reader lists from one card.
pub const FONT_PACK_MAX_PACKS: usize = 8;
/// The most faces a pack carries (sizes × styles; matches `MAX_CUSTOM_FONT_FACES`).
pub const FONT_PACK_MAX_FACES: u16 = 12;
pub const FONT_PACK_FACE_REGULAR: u8 = 0;
pub const FONT_PACK_FACE_ITALIC: u8 = 1;
pub const FONT_PACK_FACE_BOLD: u8 = 2;
pub const FONT_PACK_FACE_BOLD_ITALIC: u8 = 3;
pub const FONT_PACK_SIZE_SMALL: u8 = 19;
pub const FONT_PACK_SIZE_MEDIUM: u8 = 22;
pub const FONT_PACK_SIZE_LARGE: u8 = 26;
pub const FONT_PACK_CODEPOINT_COUNT: u16 = 1631;
/// The most kerning pairs a face carries (`MAX_KERNING_ENTRIES` in
/// `tools/fontgen_common.py`). A face record claiming more has only its
/// first pairs read.
pub const FONT_PACK_MAX_KERNING_PAIRS: usize = 1024;
/// How many codepoints kern (`KERNING_CODEPOINTS` in
/// `tools/fontgen_common.py`): printable ASCII and seven marks from General
/// Punctuation.
pub const FONT_PACK_KERNING_CODEPOINTS: usize = 102;

/// The General Punctuation marks that kern, in codepoint order: the dashes,
/// the curly quotes and the ellipsis.
const KERNING_PUNCTUATION: [u16; 7] = [0x2013, 0x2014, 0x2018, 0x2019, 0x201C, 0x201D, 0x2026];

const FONT_PACK_RANGES: &[(u16, u16)] = &[
    (0x0020, 0x007E),
    (0x00A0, 0x024F),
    (0x0370, 0x03FF),
    (0x0400, 0x04FF),
    (0x1E00, 0x1EFF),
    (0x2000, 0x206F),
    (0x20A0, 0x20CF),
    (0x2100, 0x214F),
    (0x2190, 0x21FF),
    (0x25A0, 0x25FF),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontPackError {
    BufferTooSmall,
    BadMagic,
    BadVersion,
    BadLength,
    BadHash,
    Utf8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontPackHeader {
    pub total_len: u32,
    pub identity: u64,
    pub face_count: u16,
    pub codepoint_count: u16,
    pub name_len: u16,
    pub style_bits: u16,
    pub face_table_offset: u32,
    pub codepoints_offset: u32,
    pub name_offset: u32,
    pub data_offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontPackFaceRecord {
    pub size_px: u8,
    pub style: u8,
    pub line_height: u8,
    pub baseline: u8,
    pub flags: u32,
    pub metrics_offset: u32,
    pub metric_count: u32,
    pub bitmap_offset: u32,
    pub bitmap_len: u32,
    pub kerning_offset: u32,
    pub kerning_count: u32,
}

impl FontPackHeader {
    pub fn decode(input: &[u8]) -> Result<Self, FontPackError> {
        if input.len() < FONT_PACK_HEADER_BYTES {
            return Err(FontPackError::BufferTooSmall);
        }
        if &input[..4] != FONT_PACK_MAGIC {
            return Err(FontPackError::BadMagic);
        }
        let version = read_u16(input, 4)?;
        if version != FONT_PACK_VERSION {
            return Err(FontPackError::BadVersion);
        }
        let header_len = read_u16(input, 6)?;
        if header_len as usize != FONT_PACK_HEADER_BYTES {
            return Err(FontPackError::BadLength);
        }
        let header = Self {
            total_len: read_u32(input, 8)?,
            identity: read_u64(input, 12)?,
            face_count: read_u16(input, 20)?,
            codepoint_count: read_u16(input, 22)?,
            name_len: read_u16(input, 24)?,
            style_bits: read_u16(input, 26)?,
            face_table_offset: read_u32(input, 28)?,
            codepoints_offset: read_u32(input, 32)?,
            name_offset: read_u32(input, 36)?,
            data_offset: read_u32(input, 40)?,
        };
        // The face records and the name are what the reader reads by these
        // offsets. A header that counts more of either than the file holds
        // is not a pack.
        let face_table_end = u64::from(header.face_table_offset)
            + u64::from(header.face_count) * FONT_PACK_FACE_RECORD_BYTES as u64;
        let name_end = u64::from(header.name_offset) + u64::from(header.name_len);
        if header.name_len as usize > FONT_PACK_MAX_NAME_BYTES
            || header.face_table_offset < FONT_PACK_HEADER_BYTES as u32
            || header.codepoints_offset < header.face_table_offset
            || header.name_offset < header.codepoints_offset
            || header.data_offset < header.name_offset
            || header.total_len < header.data_offset
            || u64::from(header.total_len) < face_table_end
            || u64::from(header.total_len) < name_end
        {
            return Err(FontPackError::BadLength);
        }
        Ok(header)
    }
}

impl FontPackFaceRecord {
    pub const EMPTY: Self = Self {
        size_px: 0,
        style: 0,
        line_height: 0,
        baseline: 0,
        flags: 0,
        metrics_offset: 0,
        metric_count: 0,
        bitmap_offset: 0,
        bitmap_len: 0,
        kerning_offset: 0,
        kerning_count: 0,
    };

    pub fn decode(input: &[u8]) -> Result<Self, FontPackError> {
        if input.len() < FONT_PACK_FACE_RECORD_BYTES {
            return Err(FontPackError::BufferTooSmall);
        }
        Ok(Self {
            size_px: input[0],
            style: input[1],
            line_height: input[2],
            baseline: input[3],
            flags: read_u32(input, 4)?,
            metrics_offset: read_u32(input, 8)?,
            metric_count: read_u32(input, 12)?,
            bitmap_offset: read_u32(input, 16)?,
            bitmap_len: read_u32(input, 20)?,
            kerning_offset: read_u32(input, 24)?,
            kerning_count: read_u32(input, 28)?,
        })
    }
}

/// Every codepoint a pack can hold, in the order of its metrics.
pub fn font_pack_codepoints() -> impl Iterator<Item = u16> {
    FONT_PACK_RANGES
        .iter()
        .flat_map(|&(start, end)| start..=end)
}

/// Where the pack's own digest sits. It counts as zeros in the digest.
const IDENTITY_AT: core::ops::Range<u32> = 12..20;

/// Checks a pack's digest as its bytes go by.
#[derive(Default)]
pub struct FontPackHasher {
    hash: Blake2s64,
    at: u32,
}

impl FontPackHasher {
    pub fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let identity = IDENTITY_AT.contains(&self.at);
            let until = if identity {
                IDENTITY_AT.end - self.at
            } else if self.at < IDENTITY_AT.start {
                IDENTITY_AT.start - self.at
            } else {
                u32::MAX
            };
            let (now, rest) = bytes.split_at(bytes.len().min(until as usize));
            if identity {
                self.hash.update(&[0; 8][..now.len()]);
            } else {
                self.hash.update(now);
            }
            self.at = self.at.saturating_add(now.len() as u32);
            bytes = rest;
        }
    }

    pub fn finish(self) -> u64 {
        u64::from_le_bytes(self.hash.finish())
    }
}

/// Somewhere a whole pack can be read from.
pub trait FontPackSource {
    #[expect(clippy::result_unit_err)] // The caller only needs to know the read failed.
    fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<(), ()>;
}

/// Check everything a pack says about itself, given its real length and the
/// digest of its bytes. A pack that passes can be drawn from without reading
/// past its end.
pub fn check_font_pack(
    source: &mut impl FontPackSource,
    len: u32,
    digest: u64,
) -> Result<FontPackHeader, FontPackError> {
    let short = |()| FontPackError::BufferTooSmall;
    let mut bytes = [0; FONT_PACK_HEADER_BYTES];
    source.read_at(0, &mut bytes).map_err(short)?;
    let header = FontPackHeader::decode(&bytes)?;
    if header.total_len != len
        || header.face_count == 0
        || header.face_count > FONT_PACK_MAX_FACES
        || header.codepoint_count != FONT_PACK_CODEPOINT_COUNT
    {
        return Err(FontPackError::BadLength);
    }
    if header.identity != digest {
        return Err(FontPackError::BadHash);
    }
    let ends_by = |at: u32, count: u32, size: usize, end: u32| {
        u64::from(at) + u64::from(count) * size as u64 <= u64::from(end)
    };
    if !ends_by(
        header.face_table_offset,
        header.face_count.into(),
        FONT_PACK_FACE_RECORD_BYTES,
        header.codepoints_offset,
    ) || !ends_by(header.name_offset, header.name_len.into(), 1, len)
    {
        return Err(FontPackError::BadLength);
    }
    for index in 0..u32::from(header.face_count) {
        let mut bytes = [0; FONT_PACK_FACE_RECORD_BYTES];
        let at = header.face_table_offset + index * FONT_PACK_FACE_RECORD_BYTES as u32;
        source.read_at(at, &mut bytes).map_err(short)?;
        let face = FontPackFaceRecord::decode(&bytes)?;
        if face.metric_count > u32::from(FONT_PACK_CODEPOINT_COUNT)
            || !ends_by(
                face.metrics_offset,
                face.metric_count,
                FONT_PACK_METRIC_BYTES,
                len,
            )
            || !ends_by(face.bitmap_offset, face.bitmap_len, 1, len)
            || !ends_by(
                face.kerning_offset,
                face.kerning_count,
                FONT_PACK_KERNING_BYTES,
                len,
            )
        {
            return Err(FontPackError::BadLength);
        }
        // Check every glyph's bitmap slice fits inside this face's own bitmap
        // region so drawing never reads past EOF or into another section.
        const METRIC_BATCH_RECORDS: usize = 32;
        let mut metrics = [0u8; METRIC_BATCH_RECORDS * FONT_PACK_METRIC_BYTES];
        let mut remaining = face.metric_count;
        let mut metric_at = face.metrics_offset;
        while remaining > 0 {
            let take = remaining.min(METRIC_BATCH_RECORDS as u32) as usize;
            let byte_len = take * FONT_PACK_METRIC_BYTES;
            source
                .read_at(metric_at, &mut metrics[..byte_len])
                .map_err(short)?;
            for record in metrics[..byte_len].as_chunks::<FONT_PACK_METRIC_BYTES>().0 {
                let offset = u32::from_le_bytes([record[0], record[1], record[2], record[3]]);
                let glyph_len = u16::from_le_bytes([record[4], record[5]]);
                if !ends_by(offset, u32::from(glyph_len), 1, face.bitmap_len) {
                    return Err(FontPackError::BadLength);
                }
            }
            remaining -= take as u32;
            metric_at += byte_len as u32;
        }
    }
    let mut name = [0; FONT_PACK_MAX_NAME_BYTES];
    let name = &mut name[..usize::from(header.name_len)];
    source.read_at(header.name_offset, name).map_err(short)?;
    core::str::from_utf8(name).map_err(|_| FontPackError::Utf8)?;
    Ok(header)
}

pub fn font_pack_codepoint_index(codepoint: u16) -> Option<usize> {
    let mut offset = 0usize;
    for &(start, end) in FONT_PACK_RANGES {
        if (start..=end).contains(&codepoint) {
            return Some(offset + usize::from(codepoint - start));
        }
        offset += usize::from(end - start) + 1;
    }
    None
}

/// A kerning codepoint's place among the codepoints that kern, in codepoint
/// order, so a table sorted by codepoint is sorted by this too. `None` for a
/// codepoint that kerns with nothing.
pub fn font_pack_kerning_index(codepoint: u16) -> Option<u8> {
    if (0x20..=0x7E).contains(&codepoint) {
        return Some((codepoint - 0x20) as u8);
    }
    KERNING_PUNCTUATION
        .iter()
        .position(|&mark| mark == codepoint)
        .map(|at| (95 + at) as u8)
}

/// One kerning pair as a face stores it: both codepoints and the adjustment
/// in 12.4 fixed-point pixels. A face's pairs are sorted by left codepoint,
/// then right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FontPackKerningRecord {
    pub left: u16,
    pub right: u16,
    pub adjust_fp: i16,
}

impl FontPackKerningRecord {
    pub fn decode(bytes: &[u8; FONT_PACK_KERNING_BYTES]) -> Self {
        Self {
            left: u16::from_le_bytes([bytes[0], bytes[1]]),
            right: u16::from_le_bytes([bytes[2], bytes[3]]),
            adjust_fp: i16::from_le_bytes([bytes[4], bytes[5]]),
        }
    }
}

pub fn decode_font_pack_name<const N: usize>(
    header: FontPackHeader,
    bytes: &[u8],
) -> Result<String<N>, FontPackError> {
    if bytes.len() != header.name_len as usize {
        return Err(FontPackError::BadLength);
    }
    let text = core::str::from_utf8(bytes).map_err(|_| FontPackError::Utf8)?;
    String::try_from(text).map_err(|_| FontPackError::BadLength)
}

fn read_u16(input: &[u8], offset: usize) -> Result<u16, FontPackError> {
    let bytes = input
        .get(offset..offset + 2)
        .ok_or(FontPackError::BufferTooSmall)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(input: &[u8], offset: usize) -> Result<u32, FontPackError> {
    let bytes = input
        .get(offset..offset + 4)
        .ok_or(FontPackError::BufferTooSmall)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64(input: &[u8], offset: usize) -> Result<u64, FontPackError> {
    let bytes = input
        .get(offset..offset + 8)
        .ok_or(FontPackError::BufferTooSmall)?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kerning_indexes_follow_codepoint_order() {
        assert_eq!(font_pack_kerning_index(0x20), Some(0));
        assert_eq!(font_pack_kerning_index(0x7E), Some(94));
        assert_eq!(font_pack_kerning_index(0x7F), None);
        assert_eq!(font_pack_kerning_index(0x00E9), None);
        let mut last = font_pack_kerning_index(0x7E).unwrap();
        for mark in KERNING_PUNCTUATION {
            let index = font_pack_kerning_index(mark).expect("the mark kerns");
            assert!(index > last, "indexes must rise with the codepoint");
            last = index;
        }
        assert_eq!(usize::from(last) + 1, FONT_PACK_KERNING_CODEPOINTS);
    }

    #[test]
    fn kerning_record_decodes_a_signed_adjustment() {
        let record = FontPackKerningRecord::decode(&[0x41, 0x00, 0x19, 0x20, 0xF0, 0xFF]);
        assert_eq!(
            record,
            FontPackKerningRecord {
                left: 0x41,
                right: 0x2019,
                adjust_fp: -16,
            }
        );
    }

    fn header_bytes() -> [u8; FONT_PACK_HEADER_BYTES] {
        let mut out = [0u8; FONT_PACK_HEADER_BYTES];
        out[..4].copy_from_slice(FONT_PACK_MAGIC);
        out[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
        out[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
        out[8..12].copy_from_slice(&8192u32.to_le_bytes());
        out[12..20].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        out[20..22].copy_from_slice(&12u16.to_le_bytes());
        out[22..24].copy_from_slice(&1631u16.to_le_bytes());
        out[24..26].copy_from_slice(&8u16.to_le_bytes());
        out[26..28].copy_from_slice(&0b1111u16.to_le_bytes());
        out[28..32].copy_from_slice(&64u32.to_le_bytes());
        out[32..36].copy_from_slice(&832u32.to_le_bytes());
        out[36..40].copy_from_slice(&4094u32.to_le_bytes());
        out[40..44].copy_from_slice(&4102u32.to_le_bytes());
        out
    }

    #[test]
    fn decodes_header() {
        let header = FontPackHeader::decode(&header_bytes()).unwrap();
        assert_eq!(header.identity, 0x1122_3344_5566_7788);
        assert_eq!(header.face_count, 12);
        assert_eq!(header.name_len, 8);
        assert_eq!(header.style_bits, 0b1111);
    }

    #[test]
    fn rejects_bad_magic() {
        let mut bytes = header_bytes();
        bytes[0] = b'Y';
        assert_eq!(FontPackHeader::decode(&bytes), Err(FontPackError::BadMagic));
    }

    /// A header that counts more face records or name bytes than the file
    /// holds is refused, so the list does not take a file whose faces
    /// cannot be read.
    #[test]
    fn rejects_faces_and_a_name_past_the_end_of_the_file() {
        // A file that is only a header, with every table at its end.
        let bare = |faces: u16, name_len: u16| {
            let mut bytes = header_bytes();
            bytes[8..12].copy_from_slice(&64u32.to_le_bytes());
            bytes[20..22].copy_from_slice(&faces.to_le_bytes());
            bytes[24..26].copy_from_slice(&name_len.to_le_bytes());
            for at in [28, 32, 36, 40] {
                bytes[at..at + 4].copy_from_slice(&64u32.to_le_bytes());
            }
            FontPackHeader::decode(&bytes)
        };
        assert!(bare(0, 0).is_ok(), "nothing counted, nothing missing");
        assert_eq!(bare(12, 0), Err(FontPackError::BadLength), "faces");
        assert_eq!(bare(0, 8), Err(FontPackError::BadLength), "name");

        // The face table of a whole pack may run up to the end of the file.
        let mut bytes = header_bytes();
        bytes[8..12].copy_from_slice(&4102u32.to_le_bytes());
        assert!(FontPackHeader::decode(&bytes).is_ok());
        bytes[20..22].copy_from_slice(&64u16.to_le_bytes());
        assert_eq!(
            FontPackHeader::decode(&bytes),
            Err(FontPackError::BadLength)
        );
    }

    #[test]
    fn decodes_name() {
        let header = FontPackHeader::decode(&header_bytes()).unwrap();
        let name: String<16> = decode_font_pack_name(header, b"FontName").unwrap();
        assert_eq!(name.as_str(), "FontName");
    }

    #[test]
    fn maps_codepoints_to_pack_indices() {
        assert_eq!(font_pack_codepoint_index(0x0020), Some(0));
        assert_eq!(font_pack_codepoint_index(0x007E), Some(94));
        assert_eq!(font_pack_codepoint_index(0x00A0), Some(95));
        assert_eq!(font_pack_codepoint_index(0x25FF), Some(1630));
        assert_eq!(font_pack_codepoint_index(0x007F), None);
    }

    struct Whole<'a>(&'a [u8]);

    impl FontPackSource for Whole<'_> {
        fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<(), ()> {
            let from = self.0.get(offset as usize..).ok_or(())?;
            out.copy_from_slice(from.get(..out.len()).ok_or(())?);
            Ok(())
        }
    }

    const PACK_BYTES: usize = 512;

    /// One face with two metrics, a bitmap and a kerning pair.
    fn pack() -> [u8; PACK_BYTES] {
        let mut out = [0x5A; PACK_BYTES];
        let mut header = header_bytes();
        header[8..12].copy_from_slice(&(PACK_BYTES as u32).to_le_bytes());
        header[20..22].copy_from_slice(&1u16.to_le_bytes());
        for (at, value) in [(28, 64u32), (32, 128), (36, 140), (40, 148)] {
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        out[..64].copy_from_slice(&header);
        out[64..128].fill(0);
        for (at, value) in [
            (72, 148u32),
            (76, 2),
            (80, 172),
            (84, 334),
            (88, 506),
            (92, 1),
        ] {
            out[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        out[140..148].copy_from_slice(b"FontName");
        out[148..172].fill(0);
        out[148..152].copy_from_slice(&0u32.to_le_bytes());
        out[152..154].copy_from_slice(&16u16.to_le_bytes());
        out[160..164].copy_from_slice(&16u32.to_le_bytes());
        out[164..166].copy_from_slice(&318u16.to_le_bytes());
        seal(&mut out);
        out
    }

    fn digest(bytes: &[u8], step: usize) -> u64 {
        let mut hasher = FontPackHasher::default();
        for piece in bytes.chunks(step) {
            hasher.update(piece);
        }
        hasher.finish()
    }

    fn seal(bytes: &mut [u8]) {
        let digest = digest(bytes, 512);
        bytes[12..20].copy_from_slice(&digest.to_le_bytes());
    }

    fn check(bytes: &[u8]) -> Result<FontPackHeader, FontPackError> {
        check_font_pack(&mut Whole(bytes), bytes.len() as u32, digest(bytes, 100))
    }

    #[test]
    fn a_whole_pack_passes_however_it_arrives() {
        let bytes = pack();
        assert_eq!(check(&bytes).unwrap().face_count, 1);
        for step in [1, 7, 13, 512] {
            assert_eq!(digest(&bytes, step), digest(&bytes, 512));
        }
    }

    #[test]
    fn every_cut_and_every_changed_byte_is_refused() {
        let bytes = pack();
        for len in 0..bytes.len() {
            assert!(check(&bytes[..len]).is_err(), "cut to {len}");
        }
        for at in 0..bytes.len() {
            let mut bytes = bytes;
            bytes[at] ^= 1;
            assert!(check(&bytes).is_err(), "byte {at}");
        }
    }

    #[test]
    fn a_face_that_reaches_past_the_end_is_refused() {
        // Each count is one more than fits, and the digest is right.
        for (at, value) in [(76, 31u32), (84, 341), (92, 2), (88, u32::MAX)] {
            let mut bytes = pack();
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
            seal(&mut bytes);
            assert_eq!(check(&bytes), Err(FontPackError::BadLength), "field {at}");
        }
    }

    #[test]
    fn a_glyph_that_reaches_past_its_face_bitmap_is_refused() {
        // Face bounds are valid and offset + len still sits inside PACK_BYTES,
        // but past face.bitmap_len (334).
        for (offset, glyph_len) in [(330u32, 5u16), (334, 1), (u32::MAX, 1)] {
            let mut bytes = pack();
            bytes[148..152].copy_from_slice(&offset.to_le_bytes());
            bytes[152..154].copy_from_slice(&glyph_len.to_le_bytes());
            seal(&mut bytes);
            assert_eq!(
                check(&bytes),
                Err(FontPackError::BadLength),
                "offset={offset} len={glyph_len}"
            );
        }

        // More than one batch of metrics (35 > 32): valid pack passes, and an
        // out-of-range record in the second batch is refused.
        const METRIC_COUNT: usize = 35;
        const METRICS_AT: usize = 148;
        const BITMAP_AT: usize = METRICS_AT + METRIC_COUNT * FONT_PACK_METRIC_BYTES;
        const BITMAP_LEN: usize = 64;
        const TOTAL: usize = BITMAP_AT + BITMAP_LEN;
        let mut big = [0u8; TOTAL];
        let mut header = header_bytes();
        header[8..12].copy_from_slice(&(TOTAL as u32).to_le_bytes());
        header[20..22].copy_from_slice(&1u16.to_le_bytes());
        for (at, value) in [(28, 64u32), (32, 128), (36, 140), (40, 148)] {
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        big[..64].copy_from_slice(&header);
        for (at, value) in [
            (72, METRICS_AT as u32),
            (76, METRIC_COUNT as u32),
            (80, BITMAP_AT as u32),
            (84, BITMAP_LEN as u32),
            (88, TOTAL as u32),
            (92, 0),
        ] {
            big[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        big[140..148].copy_from_slice(b"FontName");
        seal(&mut big);
        assert_eq!(check(&big).unwrap().face_count, 1);

        let last = METRICS_AT + (METRIC_COUNT - 1) * FONT_PACK_METRIC_BYTES;
        big[last..last + 4].copy_from_slice(&(BITMAP_LEN as u32).to_le_bytes());
        big[last + 4..last + 6].copy_from_slice(&1u16.to_le_bytes());
        seal(&mut big);
        assert_eq!(check(&big), Err(FontPackError::BadLength));
    }

    struct CountingSource<'a> {
        bytes: &'a [u8],
        reads: usize,
    }

    impl FontPackSource for CountingSource<'_> {
        fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<(), ()> {
            self.reads += 1;
            let from = self.bytes.get(offset as usize..).ok_or(())?;
            out.copy_from_slice(from.get(..out.len()).ok_or(())?);
            Ok(())
        }
    }

    #[test]
    fn unsupported_face_or_metric_counts_are_refused_before_reading_metrics() {
        extern crate std;
        // Case 1: 13 faces sharing one metric table (> FONT_PACK_MAX_FACES).
        const TOO_MANY_FACES: usize = FONT_PACK_MAX_FACES as usize + 1;
        const FACE_TABLE_AT: usize = FONT_PACK_HEADER_BYTES;
        const CP_AT: usize = FACE_TABLE_AT + TOO_MANY_FACES * FONT_PACK_FACE_RECORD_BYTES;
        const NAME_AT: usize = CP_AT;
        const SHARED_METRICS_AT: usize = NAME_AT + 8;
        const TOTAL_FACES: usize = SHARED_METRICS_AT + 2 * FONT_PACK_METRIC_BYTES;
        let mut many_faces = [0u8; TOTAL_FACES];
        let mut header = header_bytes();
        header[8..12].copy_from_slice(&(TOTAL_FACES as u32).to_le_bytes());
        header[20..22].copy_from_slice(&(TOO_MANY_FACES as u16).to_le_bytes());
        for (at, value) in [
            (28, FACE_TABLE_AT as u32),
            (32, CP_AT as u32),
            (36, NAME_AT as u32),
            (40, SHARED_METRICS_AT as u32),
        ] {
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        many_faces[..64].copy_from_slice(&header);
        for index in 0..TOO_MANY_FACES {
            let rec = FACE_TABLE_AT + index * FONT_PACK_FACE_RECORD_BYTES;
            many_faces[rec + 8..rec + 12]
                .copy_from_slice(&(SHARED_METRICS_AT as u32).to_le_bytes());
            many_faces[rec + 12..rec + 16].copy_from_slice(&2u32.to_le_bytes());
            many_faces[rec + 16..rec + 20].copy_from_slice(&(TOTAL_FACES as u32).to_le_bytes());
            many_faces[rec + 24..rec + 28].copy_from_slice(&(TOTAL_FACES as u32).to_le_bytes());
        }
        many_faces[NAME_AT..NAME_AT + 8].copy_from_slice(b"FontName");
        seal(&mut many_faces);
        let mut src = CountingSource {
            bytes: &many_faces,
            reads: 0,
        };
        assert_eq!(
            check_font_pack(&mut src, many_faces.len() as u32, digest(&many_faces, 256)),
            Err(FontPackError::BadLength)
        );
        assert_eq!(src.reads, 1, "should fail after reading header");

        // Case 2: 1 face with metric_count = FONT_PACK_CODEPOINT_COUNT + 1.
        const TOO_MANY_METRICS: usize = FONT_PACK_CODEPOINT_COUNT as usize + 1;
        const ONE_METRICS_AT: usize = 148;
        const TOTAL_METRICS: usize = ONE_METRICS_AT + TOO_MANY_METRICS * FONT_PACK_METRIC_BYTES;
        let mut many_metrics = std::vec![0u8; TOTAL_METRICS];
        let mut header = header_bytes();
        header[8..12].copy_from_slice(&(TOTAL_METRICS as u32).to_le_bytes());
        header[20..22].copy_from_slice(&1u16.to_le_bytes());
        for (at, value) in [(28, 64u32), (32, 128), (36, 140), (40, 148)] {
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        many_metrics[..64].copy_from_slice(&header);
        for (at, value) in [
            (72, ONE_METRICS_AT as u32),
            (76, TOO_MANY_METRICS as u32),
            (80, TOTAL_METRICS as u32),
            (84, 0),
            (88, TOTAL_METRICS as u32),
            (92, 0),
        ] {
            many_metrics[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        many_metrics[140..148].copy_from_slice(b"FontName");
        seal(&mut many_metrics);
        let mut src = CountingSource {
            bytes: &many_metrics,
            reads: 0,
        };
        assert_eq!(
            check_font_pack(
                &mut src,
                many_metrics.len() as u32,
                digest(&many_metrics, 256)
            ),
            Err(FontPackError::BadLength)
        );
        assert_eq!(src.reads, 2, "should fail after header and face record");

        // Case 3: 4 faces sharing one valid metric table pass.
        const VALID_FACES: usize = 4;
        const VALID_CP_AT: usize = FACE_TABLE_AT + VALID_FACES * FONT_PACK_FACE_RECORD_BYTES;
        const VALID_NAME_AT: usize = VALID_CP_AT;
        const VALID_METRICS_AT: usize = VALID_NAME_AT + 8;
        const VALID_TOTAL: usize = VALID_METRICS_AT + 2 * FONT_PACK_METRIC_BYTES;
        let mut shared = [0u8; VALID_TOTAL];
        let mut header = header_bytes();
        header[8..12].copy_from_slice(&(VALID_TOTAL as u32).to_le_bytes());
        header[20..22].copy_from_slice(&(VALID_FACES as u16).to_le_bytes());
        for (at, value) in [
            (28, FACE_TABLE_AT as u32),
            (32, VALID_CP_AT as u32),
            (36, VALID_NAME_AT as u32),
            (40, VALID_METRICS_AT as u32),
        ] {
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        shared[..64].copy_from_slice(&header);
        for index in 0..VALID_FACES {
            let rec = FACE_TABLE_AT + index * FONT_PACK_FACE_RECORD_BYTES;
            shared[rec + 8..rec + 12].copy_from_slice(&(VALID_METRICS_AT as u32).to_le_bytes());
            shared[rec + 12..rec + 16].copy_from_slice(&2u32.to_le_bytes());
            shared[rec + 16..rec + 20].copy_from_slice(&(VALID_TOTAL as u32).to_le_bytes());
            shared[rec + 24..rec + 28].copy_from_slice(&(VALID_TOTAL as u32).to_le_bytes());
        }
        shared[VALID_NAME_AT..VALID_NAME_AT + 8].copy_from_slice(b"FontName");
        seal(&mut shared);
        assert_eq!(check(&shared).unwrap().face_count, VALID_FACES as u16);
    }
}
