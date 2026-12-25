//! What a font file is, from a few small reads.

/// The most tables looked through. Fonts have about twenty.
const MAX_TABLES: u16 = 64;
const RECORD_BYTES: usize = 16;

/// What tells the files of a family apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Stands for the contents. The table list it is made from holds a checksum
    /// of each table.
    pub identity: u64,
    pub italic: bool,
    /// The lightest and the heaviest it can be drawn. A font that is not
    /// variable has one weight.
    pub weights: (u16, u16),
}

impl Header {
    /// `read` fills its buffer from an offset in the file, and says if it could.
    /// `None` for a file that is not a TTF or OTF font, or is cut short.
    pub fn read(size: u32, mut read: impl FnMut(u32, &mut [u8]) -> bool) -> Option<Self> {
        let mut start = [0; 12];
        read(0, &mut start).then_some(())?;
        if !matches!(&start[..4], [0, 1, 0, 0] | b"OTTO" | b"true") {
            return None;
        }
        let mut identity = hash(hash(0xCBF2_9CE4_8422_2325, &size.to_le_bytes()), &start);
        let (mut style, mut axes) = (None, None);
        let count = u16_at(&start, 4);
        if count > MAX_TABLES {
            return None;
        }
        for index in 0..u32::from(count) {
            let mut record = [0; RECORD_BYTES];
            read(12 + index * RECORD_BYTES as u32, &mut record).then_some(())?;
            identity = hash(identity, &record);
            let offset = u32_at(&record, 8);
            if offset.checked_add(u32_at(&record, 12))? > size {
                return None;
            }
            match &record[..4] {
                b"OS/2" => style = Some(offset),
                b"fvar" => axes = Some(offset),
                _ => {}
            }
        }

        let mut os2 = [0; 64];
        read(style?, &mut os2).then_some(())?;
        let weight = match u16_at(&os2, 4) {
            // Some old fonts count from 1 to 9.
            weight @ 1..=9 => weight * 100,
            weight => weight.clamp(1, 1000),
        };
        // Italic, or oblique.
        let italic = u16_at(&os2, 62) & (1 | 1 << 9) != 0;
        let weights = axes.and_then(|axes| weight_axis(axes, &mut read));
        Some(Self {
            identity,
            italic,
            weights: weights.unwrap_or((weight, weight)),
        })
    }
}

/// The place in `fonts` of the one closest to a style, and the weight to draw
/// it at.
pub fn closest(
    fonts: impl Iterator<Item = Header>,
    weight: u16,
    italic: bool,
) -> Option<(usize, u16)> {
    fonts
        .map(|font| {
            let (low, high) = font.weights;
            (font.italic != italic, weight.max(low).min(high))
        })
        .enumerate()
        .min_by_key(|&(_, (slant, drawn))| (slant, drawn.abs_diff(weight)))
        .map(|(at, (_, drawn))| (at, drawn))
}

fn weight_axis(fvar: u32, read: &mut impl FnMut(u32, &mut [u8]) -> bool) -> Option<(u16, u16)> {
    let mut start = [0; 12];
    read(fvar, &mut start).then_some(())?;
    let (first, count, stride) = (
        u32::from(u16_at(&start, 4)),
        u32::from(u16_at(&start, 8).min(MAX_TABLES)),
        u32::from(u16_at(&start, 10)),
    );
    (0..count).find_map(|index| {
        let mut axis = [0; 16];
        let at = fvar.checked_add(first + index * stride)?;
        if !read(at, &mut axis) || &axis[..4] != b"wght" {
            return None;
        }
        // The whole part of a 16.16 number.
        let (low, high) = (u16_at(&axis, 4), u16_at(&axis, 12));
        (low <= high && high <= 1000).then_some((low, high))
    })
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from(u16_at(bytes, at)) << 16 | u32::from(u16_at(bytes, at + 2))
}

/// FNV-1a.
fn hash(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}
