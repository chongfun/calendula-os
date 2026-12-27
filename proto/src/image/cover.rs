//! A book's cover thumbnails on the card: `COVER.BIN` in its cache directory.
//!
//! The file opens with its book's identity, the source hash and the byte
//! size, 4 bytes each, followed by an 8-byte format tag:
//!
//! | File | Meaning |
//! |---|---|
//! | absent, another book's, or anything else | not made yet: made the next time the book is read |
//! | identity + [`COVER_NONE_MAGIC`] (16 bytes) | the book has no cover to show |
//! | identity + [`COVER_PICTURE_MAGIC`] + 4 [`PackRecord`] headers + rows | four pre-dithered thumbnails |
//!
//! Two books can share a cache directory's name, which is 28 bits of the
//! source hash, and the identity refuses a file such a book left there. Two
//! books with the same hash and size are told apart by the directory's claim.
//!
//! Each slot ([`CoverSlot`]) is fitted inside its own box and never enlarged,
//! so portrait and landscape Home and the sleep screen each blit a crisp
//! 1-bpp thumbnail without runtime rescaling. Slots that share the same
//! fitted dimensions (for instance, a small source image) share the same
//! payload offset in the file so bytes are never duplicated.

use super::fit_inside;
use super::pack::{PackRecord, PACK_RECORD_HEADER_BYTES};

/// The thumbnail's file in the book's cache directory.
pub const COVER_FILE: &str = "COVER.BIN";

/// Number of pre-dithered slots stored in a v3 cover file.
pub const COVER_SLOT_COUNT: usize = 4;

/// Maximum width across all cover slots (pixels).
pub const COVER_MAX_WIDTH: u16 = 448;

/// Maximum height across all cover slots (pixels).
pub const COVER_MAX_HEIGHT: u16 = 720;

/// A cover smaller than this on either side in [`CoverSlot::PortraitSleep`]
/// is not worth a frame, and its book counts as having no cover.
pub const COVER_MIN_SIDE: u16 = 48;

/// Bytes of the identity a cover file opens with.
pub const COVER_IDENTITY_BYTES: usize = 8;

/// Bytes of the version/state tag after the identity.
pub const COVER_MAGIC_BYTES: usize = 8;

/// Format tag for a v3 cover file carrying four pre-dithered thumbnails.
pub const COVER_PICTURE_MAGIC: [u8; COVER_MAGIC_BYTES] = *b"X4CV\x03PIC";

/// Format tag for a v3 cover file marking a book with no cover to show.
pub const COVER_NONE_MAGIC: [u8; COVER_MAGIC_BYTES] = *b"X4CV\x03NON";

/// Length of a v3 no-cover file: identity + [`COVER_NONE_MAGIC`].
pub const COVER_NONE_BYTES: usize = COVER_IDENTITY_BYTES + COVER_MAGIC_BYTES;

/// Length of a v3 picture cover header: identity + [`COVER_PICTURE_MAGIC`] +
/// four [`PackRecord`] headers.
pub const COVER_HEAD_BYTES: usize =
    COVER_IDENTITY_BYTES + COVER_MAGIC_BYTES + COVER_SLOT_COUNT * PACK_RECORD_HEADER_BYTES;

/// Which pre-dithered cover slot a frame draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum CoverSlot {
    /// Portrait sleep screen: up to 448x720 (2:3 -> 448x672).
    PortraitSleep = 0,
    /// Portrait Home screen: up to 400x520 (2:3 -> 347x520).
    PortraitHome = 1,
    /// Landscape sleep screen: up to 448x432 (2:3 -> 288x432).
    LandscapeSleep = 2,
    /// Landscape Home screen: up to 256x336 (2:3 -> 224x336).
    LandscapeHome = 3,
}

impl CoverSlot {
    /// All four slots in file-header order.
    pub const ALL: [Self; COVER_SLOT_COUNT] = [
        Self::PortraitSleep,
        Self::PortraitHome,
        Self::LandscapeSleep,
        Self::LandscapeHome,
    ];

    /// Selects the slot for a frame orientation and role.
    pub const fn for_frame(portrait: bool, sleep: bool) -> Self {
        match (portrait, sleep) {
            (true, true) => Self::PortraitSleep,
            (true, false) => Self::PortraitHome,
            (false, true) => Self::LandscapeSleep,
            (false, false) => Self::LandscapeHome,
        }
    }

    /// Maximum `(width, height)` fitted into this slot.
    pub const fn box_size(self) -> (u16, u16) {
        match self {
            Self::PortraitSleep => (448, 720),
            Self::PortraitHome => (400, 520),
            Self::LandscapeSleep => (448, 432),
            Self::LandscapeHome => (256, 336),
        }
    }

    /// Array index in `0..COVER_SLOT_COUNT`.
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// The identity a cover file opens with, for the book whose source hash and
/// byte size are `source`.
pub fn cover_identity(source: (u32, u32)) -> [u8; COVER_IDENTITY_BYTES] {
    let mut out = [0u8; COVER_IDENTITY_BYTES];
    out[..4].copy_from_slice(&source.0.to_le_bytes());
    out[4..].copy_from_slice(&source.1.to_le_bytes());
    out
}

/// The whole file of the book `source` when it has no cover to show.
pub fn no_cover_file(source: (u32, u32)) -> [u8; COVER_NONE_BYTES] {
    let mut out = [0u8; COVER_NONE_BYTES];
    out[..COVER_IDENTITY_BYTES].copy_from_slice(&cover_identity(source));
    out[COVER_IDENTITY_BYTES..].copy_from_slice(&COVER_NONE_MAGIC);
    out
}

/// The size a cover of `src_w x src_h` is made at for `slot`, or `None` when
/// the source is empty or smaller than [`COVER_MIN_SIDE`] in the primary slot.
pub fn fit_cover_slot(src_w: u16, src_h: u16, slot: CoverSlot) -> Option<(u16, u16)> {
    fit_cover_slots(src_w, src_h).map(|sizes| sizes[slot.index()])
}

/// The four fitted sizes for a cover of `src_w x src_h`, ordered by
/// [`CoverSlot::ALL`]. Returns `None` if `src_w` or `src_h` is zero, or if
/// [`CoverSlot::PortraitSleep`] would be smaller than [`COVER_MIN_SIDE`] on
/// either side.
pub fn fit_cover_slots(src_w: u16, src_h: u16) -> Option<[(u16, u16); COVER_SLOT_COUNT]> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let mut out = [(0u16, 0u16); COVER_SLOT_COUNT];
    for slot in CoverSlot::ALL {
        let (max_w, max_h) = slot.box_size();
        let (w, h) = fit_inside(
            u32::from(src_w),
            u32::from(src_h),
            u32::from(max_w),
            u32::from(max_h),
        );
        let (w, h) = (w as u16, h as u16);
        if w == 0 || h == 0 {
            return None;
        }
        out[slot.index()] = (w, h);
    }
    let (primary_w, primary_h) = out[CoverSlot::PortraitSleep.index()];
    if primary_w < COVER_MIN_SIDE || primary_h < COVER_MIN_SIDE {
        return None;
    }
    Some(out)
}

/// Validated metadata for all four thumbnails in a v3 picture `COVER.BIN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverSet {
    records: [PackRecord; COVER_SLOT_COUNT],
    offsets: [u32; COVER_SLOT_COUNT],
    total_len: u32,
}

impl CoverSet {
    /// Builds a [`CoverSet`] from four slot records, validating box bounds,
    /// minimum primary dimensions, shared path hash check, and computing
    /// deduplicated payload offsets starting at [`COVER_HEAD_BYTES`].
    pub fn from_records(records: [PackRecord; COVER_SLOT_COUNT]) -> Option<Self> {
        let path_check = records[0].path_check;
        for slot in CoverSlot::ALL {
            let i = slot.index();
            let rec = records[i];
            let (max_w, max_h) = slot.box_size();
            if rec.path_check != path_check
                || rec.width == 0
                || rec.height == 0
                || rec.width > max_w
                || rec.height > max_h
            {
                return None;
            }
        }
        let primary = records[CoverSlot::PortraitSleep.index()];
        if primary.width < COVER_MIN_SIDE || primary.height < COVER_MIN_SIDE {
            return None;
        }

        let mut offsets = [0u32; COVER_SLOT_COUNT];
        let mut cursor = COVER_HEAD_BYTES as u32;
        for i in 0..COVER_SLOT_COUNT {
            let mut shared = None;
            for j in 0..i {
                if records[j].width == records[i].width && records[j].height == records[i].height {
                    shared = Some(offsets[j]);
                    break;
                }
            }
            if let Some(off) = shared {
                offsets[i] = off;
            } else {
                offsets[i] = cursor;
                cursor = cursor.checked_add(records[i].rows_len())?;
            }
        }
        Some(Self {
            records,
            offsets,
            total_len: cursor,
        })
    }

    /// Encodes the 80-byte v3 header for `source`.
    pub fn encode_header(&self, source: (u32, u32)) -> [u8; COVER_HEAD_BYTES] {
        let mut out = [0u8; COVER_HEAD_BYTES];
        out[..COVER_IDENTITY_BYTES].copy_from_slice(&cover_identity(source));
        let magic_end = COVER_IDENTITY_BYTES + COVER_MAGIC_BYTES;
        out[COVER_IDENTITY_BYTES..magic_end].copy_from_slice(&COVER_PICTURE_MAGIC);
        for (i, record) in self.records.iter().enumerate() {
            let start = magic_end + i * PACK_RECORD_HEADER_BYTES;
            out[start..start + PACK_RECORD_HEADER_BYTES].copy_from_slice(&record.encode());
        }
        out
    }

    /// Returns the record and byte offset in `COVER.BIN` for `slot`.
    pub fn slot(&self, slot: CoverSlot) -> (PackRecord, u32) {
        let i = slot.index();
        (self.records[i], self.offsets[i])
    }

    /// Returns all four records in [`CoverSlot::ALL`] order.
    pub fn records(&self) -> &[PackRecord; COVER_SLOT_COUNT] {
        &self.records
    }

    /// True when slot `index` owns its own stored payload (no earlier slot
    /// shares its dimensions and byte offset).
    pub fn is_primary(&self, index: usize) -> bool {
        if index >= COVER_SLOT_COUNT {
            return false;
        }
        for j in 0..index {
            if self.offsets[j] == self.offsets[index] {
                return false;
            }
        }
        true
    }

    /// Total expected length of the v3 `COVER.BIN` file in bytes.
    pub fn total_len(&self) -> u32 {
        self.total_len
    }
}

/// What a cover file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverFile {
    /// The book has no cover to show.
    None,
    /// Four pre-dithered thumbnails whose rows follow the header.
    Picture(CoverSet),
}

impl CoverFile {
    /// Reads the leading bytes of `COVER.BIN`, given its total length, for
    /// the book `source`. `None` for any file that is not a whole v3 file for
    /// `source` (including absent, truncated, overlong, wrong book, v2, v1,
    /// or zeroed header bytes).
    pub fn read(head: &[u8], file_len: u32, source: (u32, u32)) -> Option<Self> {
        if head.len() < COVER_NONE_BYTES {
            return None;
        }
        if head[..COVER_IDENTITY_BYTES] != cover_identity(source) {
            return None;
        }
        let magic = &head[COVER_IDENTITY_BYTES..COVER_IDENTITY_BYTES + COVER_MAGIC_BYTES];
        if magic == COVER_NONE_MAGIC {
            return (file_len == COVER_NONE_BYTES as u32).then_some(Self::None);
        }
        if magic != COVER_PICTURE_MAGIC || head.len() < COVER_HEAD_BYTES {
            return None;
        }
        let dummy = PackRecord::new(1, 1, 1)?;
        let mut records = [dummy; COVER_SLOT_COUNT];
        let base = COVER_IDENTITY_BYTES + COVER_MAGIC_BYTES;
        for (i, slot) in records.iter_mut().enumerate() {
            let start = base + i * PACK_RECORD_HEADER_BYTES;
            let bytes: &[u8; PACK_RECORD_HEADER_BYTES] = head
                .get(start..start + PACK_RECORD_HEADER_BYTES)?
                .try_into()
                .ok()?;
            *slot = PackRecord::decode(bytes)?;
        }
        let set = CoverSet::from_records(records)?;
        (set.total_len() == file_len).then_some(Self::Picture(set))
    }

    /// The `(width, height)` for `slot`, if this file holds pictures.
    pub fn size(self, slot: CoverSlot) -> Option<(u16, u16)> {
        match self {
            Self::None => None,
            Self::Picture(set) => {
                let (record, _) = set.slot(slot);
                Some((record.width, record.height))
            }
        }
    }
}

/// Pure-integer exact area-averaging streaming grayscale downscaler.
///
/// Consumes `src_h` source rows of length `src_w` and emits `dst_h` output
/// rows of length `dst_w`. Caller supplies the per-call horizontal buffer
/// `row_h` (length `>= dst_w`) and output buffer `out_luma` (length `>= dst_w`)
/// so multiple scalers sharing one source row reuse a single `row_h`.
pub struct CoverScaler<'a> {
    accum: &'a mut [u32],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    need_y: u32,
    emitted_y: u16,
}

impl<'a> CoverScaler<'a> {
    /// Bytes required for the caller-supplied `u32` accumulator backing a
    /// destination width of `dst_w`, including up to 3 bytes for alignment.
    pub const fn scratch_bytes(dst_w: u16) -> usize {
        3 + 4 * dst_w as usize
    }

    /// Carves an aligned `u32` horizontal resample buffer of length `width`
    /// from caller-supplied byte scratch.
    pub fn row_h_from_scratch(scratch: &mut [u8], width: u16) -> Option<&mut [u32]> {
        let (_, aligned, _) = bytemuck::pod_align_to_mut::<u8, u32>(scratch);
        aligned.get_mut(..usize::from(width))
    }

    /// Creates a scaler from `src` down to `dst`, carving its aligned
    /// accumulator from `scratch`. Returns `None` for invalid dimensions or
    /// insufficient scratch.
    pub fn new(scratch: &'a mut [u8], src: (u16, u16), dst: (u16, u16)) -> Option<Self> {
        let (src_w, src_h) = src;
        let (dst_w, dst_h) = dst;
        if dst_w == 0
            || dst_h == 0
            || dst_w > src_w
            || dst_h > src_h
            || src_w > COVER_MAX_WIDTH
            || src_h > COVER_MAX_HEIGHT
        {
            return None;
        }
        let (_, aligned, _) = bytemuck::pod_align_to_mut::<u8, u32>(scratch);
        let accum = aligned.get_mut(..usize::from(dst_w))?;
        accum.fill(0);
        Some(Self {
            accum,
            src_w: u32::from(src_w),
            src_h: u32::from(src_h),
            dst_w: u32::from(dst_w),
            dst_h: u32::from(dst_h),
            need_y: u32::from(src_h),
            emitted_y: 0,
        })
    }

    /// Output row count emitted so far.
    pub fn emitted_rows(&self) -> u16 {
        self.emitted_y
    }

    /// Destination width in pixels.
    pub fn dst_width(&self) -> u16 {
        self.dst_w as u16
    }

    /// Feeds one grayscale source row (`luma.len() == src_w`) and calls `emit`
    /// for each completed destination row (0 or 1 row since `dst_h <= src_h`).
    pub fn push_row<E>(
        &mut self,
        luma: &[u8],
        row_h: &mut [u32],
        out_luma: &mut [u8],
        mut emit: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let dst_w = self.dst_w as usize;
        let src_w = self.src_w;
        debug_assert_eq!(luma.len(), src_w as usize);
        debug_assert!(row_h.len() >= dst_w);
        debug_assert!(out_luma.len() >= dst_w);
        if luma.len() != src_w as usize || row_h.len() < dst_w || out_luma.len() < dst_w {
            return Ok(());
        }

        // Horizontal exact area resample: each source pixel has weight dst_w,
        // each output pixel collects weight src_w.
        let mut dx = 0usize;
        let mut need_x = src_w;
        let mut sum = 0u32;
        for &byte in luma {
            let p = u32::from(byte);
            let mut rem_x = self.dst_w;
            while rem_x > 0 && dx < dst_w {
                let take = rem_x.min(need_x);
                sum += p * take;
                need_x -= take;
                rem_x -= take;
                if need_x == 0 {
                    row_h[dx] = sum;
                    dx += 1;
                    sum = 0;
                    need_x = src_w;
                }
            }
        }

        // Vertical exact area resample: each source row has weight dst_h,
        // each output row collects weight src_h. Total weight per output
        // pixel is src_w * src_h (<= 448 * 720 = 322,560).
        let denom = self.src_w * self.src_h;
        let half = denom / 2;
        let mut rem_y = self.dst_h;
        while rem_y > 0 {
            let take_y = rem_y.min(self.need_y);
            for (acc, &h) in self.accum.iter_mut().zip(&row_h[..dst_w]) {
                *acc += h * take_y;
            }
            self.need_y -= take_y;
            rem_y -= take_y;
            if self.need_y == 0 {
                let out = &mut out_luma[..dst_w];
                for (px, acc) in out.iter_mut().zip(self.accum.iter_mut()) {
                    *px = ((*acc + half) / denom) as u8;
                    *acc = 0;
                }
                self.emitted_y = self.emitted_y.saturating_add(1);
                self.need_y = self.src_h;
                emit(out)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOK: (u32, u32) = (0x0bad_cafe, 734_003);

    fn sample_records(sizes: [(u16, u16); COVER_SLOT_COUNT]) -> [PackRecord; COVER_SLOT_COUNT] {
        sizes.map(|(w, h)| PackRecord::new(0xfeed_beef, w, h).expect("valid size"))
    }

    #[test]
    fn fits_all_four_slots_for_common_and_extreme_aspects() {
        assert_eq!(
            fit_cover_slots(1600, 2400),
            Some([(448, 672), (346, 520), (288, 432), (224, 336)])
        );
        assert_eq!(
            fit_cover_slots(120, 180),
            Some([(120, 180), (120, 180), (120, 180), (120, 180)])
        );
        assert_eq!(fit_cover_slots(0, 300), None);
        assert_eq!(fit_cover_slots(300, 0), None);
        assert_eq!(fit_cover_slots(40, 60), None);
        assert_eq!(fit_cover_slots(4000, 400), None);
        assert_eq!(
            fit_cover_slots(48, 48),
            Some([(48, 48), (48, 48), (48, 48), (48, 48)])
        );
    }

    #[test]
    fn secondary_slots_never_exceed_primary_and_fit_their_boxes() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..5_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let sw = 1 + (seed % 3000) as u16;
            let sh = 1 + ((seed >> 16) % 3000) as u16;
            let Some(sizes) = fit_cover_slots(sw, sh) else {
                continue;
            };
            let (pw, ph) = sizes[CoverSlot::PortraitSleep.index()];
            assert!(pw >= COVER_MIN_SIDE && ph >= COVER_MIN_SIDE);
            for slot in CoverSlot::ALL {
                let (w, h) = sizes[slot.index()];
                let (bw, bh) = slot.box_size();
                assert!(w >= 1 && h >= 1 && w <= bw && h <= bh);
                assert!(
                    w <= pw && h <= ph,
                    "src=({sw},{sh}) {slot:?} ({w},{h}) > ({pw},{ph})"
                );
            }
        }
    }

    #[test]
    fn picture_file_reads_only_when_whole_and_deduplicates_identical_sizes() {
        let sizes = fit_cover_slots(1600, 2400).expect("fits");
        let set = CoverSet::from_records(sample_records(sizes)).expect("valid set");
        let head = set.encode_header(BOOK);
        let len = set.total_len();
        let expected_rows: u32 = set.records().iter().map(PackRecord::rows_len).sum();
        assert_eq!(len, COVER_HEAD_BYTES as u32 + expected_rows);
        assert_eq!(
            CoverFile::read(&head, len, BOOK),
            Some(CoverFile::Picture(set))
        );
        assert_eq!(
            CoverFile::read(&head, len, BOOK).and_then(|f| f.size(CoverSlot::LandscapeHome)),
            Some((224, 336))
        );
        for i in 0..COVER_SLOT_COUNT {
            assert!(set.is_primary(i));
        }

        // Wrong length or truncated header.
        assert_eq!(CoverFile::read(&head, len - 1, BOOK), None);
        assert_eq!(CoverFile::read(&head, len + 1, BOOK), None);
        assert_eq!(
            CoverFile::read(&head[..COVER_HEAD_BYTES - 1], len, BOOK),
            None
        );

        // Identical sizes share payload offsets and store only once.
        let small_sizes = fit_cover_slots(120, 180).expect("fits");
        let small_set = CoverSet::from_records(sample_records(small_sizes)).expect("valid set");
        let (_, off0) = small_set.slot(CoverSlot::PortraitSleep);
        assert_eq!(off0, COVER_HEAD_BYTES as u32);
        assert!(small_set.is_primary(0));
        for slot in &CoverSlot::ALL[1..] {
            let (_, off) = small_set.slot(*slot);
            assert_eq!(off, off0);
            assert!(!small_set.is_primary(slot.index()));
        }
        assert_eq!(
            small_set.total_len(),
            COVER_HEAD_BYTES as u32 + small_set.records()[0].rows_len()
        );
    }

    #[test]
    fn another_books_file_or_out_of_box_or_older_format_is_rejected() {
        let sizes = fit_cover_slots(1600, 2400).expect("fits");
        let set = CoverSet::from_records(sample_records(sizes)).expect("valid set");
        let head = set.encode_header(BOOK);
        let len = set.total_len();
        for other in [(BOOK.0 ^ 0x1000_0000, BOOK.1), (BOOK.0, BOOK.1 + 1)] {
            assert_eq!(CoverFile::read(&head, len, other), None);
            assert_eq!(
                CoverFile::read(&no_cover_file(BOOK), COVER_NONE_BYTES as u32, other),
                None
            );
        }

        // Out-of-box secondary slot is rejected.
        let mut bad = sample_records(sizes);
        bad[CoverSlot::LandscapeHome.index()] = PackRecord::new(0xfeed_beef, 257, 336).expect("ok");
        assert_eq!(CoverSet::from_records(bad), None);

        // Mismatched path hash across slots is rejected.
        let mut bad_hash = sample_records(sizes);
        bad_hash[1] = PackRecord::new(0x1234_5678, sizes[1].0, sizes[1].1).expect("ok");
        assert_eq!(CoverSet::from_records(bad_hash), None);

        // Zeroed header (interrupted write).
        assert_eq!(CoverFile::read(&[0; COVER_HEAD_BYTES], len, BOOK), None);

        // v2 picture and v2 none headers.
        let mut v2_pic = [0u8; COVER_HEAD_BYTES];
        v2_pic[..8].copy_from_slice(&cover_identity(BOOK));
        v2_pic[8..24].copy_from_slice(&PackRecord::new(1, 208, 312).expect("ok").encode());
        assert_eq!(CoverFile::read(&v2_pic, 24 + 26 * 312, BOOK), None);

        let mut v2_none = [0u8; 24];
        v2_none[..8].copy_from_slice(&cover_identity(BOOK));
        v2_none[8..24].copy_from_slice(b"X4CV\x02none\0\0\0\0\0\0\0");
        assert_eq!(CoverFile::read(&v2_none, 24, BOOK), None);

        // v1 sidecar.
        let mut v1 = [0u8; COVER_HEAD_BYTES];
        v1[..5].copy_from_slice(b"X4CV\x01");
        assert_eq!(CoverFile::read(&v1, 12 + 7878, BOOK), None);
    }

    #[test]
    fn the_no_cover_mark_is_the_whole_file() {
        let file = no_cover_file(BOOK);
        assert_eq!(file.len(), COVER_NONE_BYTES);
        assert_eq!(
            CoverFile::read(&file, COVER_NONE_BYTES as u32, BOOK),
            Some(CoverFile::None)
        );
        assert_eq!(
            CoverFile::read(&file, COVER_NONE_BYTES as u32, BOOK)
                .and_then(|f| f.size(CoverSlot::PortraitSleep)),
            None
        );
        assert_eq!(
            CoverFile::read(&file, COVER_NONE_BYTES as u32 + 1, BOOK),
            None
        );
        assert_eq!(
            CoverFile::read(&file[..COVER_NONE_BYTES - 1], COVER_NONE_BYTES as u32, BOOK),
            None
        );
    }

    #[test]
    fn scaler_handles_identity_flat_box_and_non_integer_ratios() {
        // Identity.
        let src: [u8; 4] = [10, 80, 160, 240];
        let mut scratch = [0u8; CoverScaler::scratch_bytes(4)];
        let mut row_h = [0u32; 4];
        let mut out_luma = [0u8; 4];
        let mut scaler = CoverScaler::new(&mut scratch, (4, 2), (4, 2)).expect("scaler");
        let mut emitted = [[0u8; 4]; 2];
        let mut count = 0usize;
        for _ in 0..2 {
            scaler
                .push_row::<()>(&src, &mut row_h, &mut out_luma, |row| {
                    emitted[count].copy_from_slice(row);
                    count += 1;
                    Ok(())
                })
                .expect("ok");
        }
        assert_eq!(count, 2);
        assert_eq!(emitted, [src, src]);

        // Exact 2x2 box average.
        let r0 = [0u8, 100, 200, 255];
        let r1 = [100, 200, 0, 100];
        let mut scratch = [0u8; CoverScaler::scratch_bytes(2)];
        let mut row_h = [0u32; 2];
        let mut out_luma = [0u8; 2];
        let mut scaler = CoverScaler::new(&mut scratch, (4, 2), (2, 1)).expect("scaler");
        let mut emitted = [[0u8; 2]; 1];
        let mut count = 0usize;
        scaler
            .push_row::<()>(&r0, &mut row_h, &mut out_luma, |row| {
                emitted[count].copy_from_slice(row);
                count += 1;
                Ok(())
            })
            .expect("ok");
        assert_eq!(count, 0);
        scaler
            .push_row::<()>(&r1, &mut row_h, &mut out_luma, |row| {
                emitted[count].copy_from_slice(row);
                count += 1;
                Ok(())
            })
            .expect("ok");
        assert_eq!(count, 1);
        assert_eq!(emitted[0], [100, 139]); // (0+100+100+200)/4=100, (200+255+0+100)/4=138.75->139

        // Non-integer real cover ratios + flat gray invariance.
        for &(dw, dh) in &[(346u16, 520u16), (288, 432), (224, 336)] {
            let mut scratch = [0u8; CoverScaler::scratch_bytes(COVER_MAX_WIDTH)];
            let mut row_h = [0u32; COVER_MAX_WIDTH as usize];
            let mut out_luma = [0u8; COVER_MAX_WIDTH as usize];
            let mut scaler = CoverScaler::new(&mut scratch, (448, 672), (dw, dh)).expect("scaler");
            let flat = [173u8; 448];
            let mut rows = 0u16;
            for _ in 0..672 {
                scaler
                    .push_row::<()>(&flat, &mut row_h, &mut out_luma, |row| {
                        assert!(row.iter().all(|&p| p == 173));
                        rows += 1;
                        Ok(())
                    })
                    .expect("ok");
            }
            assert_eq!(rows, dh);
            assert_eq!(scaler.emitted_rows(), dh);
        }
    }
}
