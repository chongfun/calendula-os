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
}
