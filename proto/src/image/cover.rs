//! A book's cover thumbnail on the card: `COVER.BIN` in its cache directory.
//!
//! The file holds one of two things. A book with a cover the decoders take
//! has one pack record ([`super::pack`]): the 16-byte header, then the
//! thumbnail's rows, 1 bit per pixel. A book with no such cover has the
//! 16-byte [`NO_COVER`] mark, so nobody looks for one again.
//!
//! | File | Meaning |
//! |---|---|
//! | absent, or anything else | not made yet: made the next time the book is read |
//! | [`NO_COVER`] and nothing more | the book has no cover to show |
//! | one pack record, exactly | the thumbnail |
//!
//! The thumbnail is fitted inside [`COVER_BOX`] and never enlarged. One size
//! serves every board and every hold: Home and the sleep screen draw it as
//! it is, turned by the framebuffer's blit like any other picture.

use super::fit_inside;
use super::pack::{PackRecord, PACK_RECORD_HEADER_BYTES};

/// The thumbnail's file in the book's cache directory.
pub const COVER_FILE: &str = "COVER.BIN";

/// The box a cover is fitted inside: two to three, and a whole number of
/// bytes wide. It is 312 rows tall so that it stands beside the title in a
/// landscape frame 480 rows tall.
pub const COVER_BOX: (u16, u16) = (208, 312);

/// A thumbnail smaller than this on either side is not worth a frame, and
/// its book counts as having no cover.
pub const COVER_MIN_SIDE: u16 = 48;

/// The whole file of a book with no cover to show.
pub const NO_COVER: [u8; PACK_RECORD_HEADER_BYTES] = *b"X4CV\x02none\0\0\0\0\0\0\0";

/// What a cover file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverFile {
    /// The book has no cover to show.
    None,
    /// The thumbnail, whose rows follow the header.
    Picture(PackRecord),
}

impl CoverFile {
    /// Reads the file's first 16 bytes, given its length. `None` for a file
    /// that is neither form whole: one cut short, one from older firmware,
    /// or a thumbnail that does not fit [`COVER_BOX`].
    pub fn read(head: &[u8; PACK_RECORD_HEADER_BYTES], file_len: u32) -> Option<Self> {
        if *head == NO_COVER {
            return (file_len as usize == NO_COVER.len()).then_some(Self::None);
        }
        let record = PackRecord::decode(head)?;
        let fits = record.width <= COVER_BOX.0 && record.height <= COVER_BOX.1;
        (fits && record.record_len() == file_len).then_some(Self::Picture(record))
    }

    /// The thumbnail's width and height.
    pub fn size(self) -> Option<(u16, u16)> {
        match self {
            Self::None => None,
            Self::Picture(record) => Some((record.width, record.height)),
        }
    }
}

/// The size a cover of `src_w x src_h` is made at, or `None` when it would
/// be under [`COVER_MIN_SIDE`] on a side.
pub fn fit_cover(src_w: u16, src_h: u16) -> Option<(u16, u16)> {
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let (width, height) = fit_inside(
        u32::from(src_w),
        u32::from(src_h),
        u32::from(COVER_BOX.0),
        u32::from(COVER_BOX.1),
    );
    // Both fit the box, so both fit u16.
    let (width, height) = (width as u16, height as u16);
    (width >= COVER_MIN_SIDE && height >= COVER_MIN_SIDE).then_some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cover_is_fitted_inside_the_box_and_never_enlarged() {
        assert_eq!(fit_cover(1600, 2400), Some((208, 312)));
        assert_eq!(fit_cover(1200, 1600), Some((208, 277)));
        assert_eq!(fit_cover(600, 1200), Some((156, 312)));
        assert_eq!(fit_cover(2000, 1000), Some((208, 104)));
        assert_eq!(fit_cover(120, 180), Some((120, 180)));
    }

    #[test]
    fn a_sliver_or_an_empty_image_is_no_cover() {
        assert_eq!(fit_cover(0, 300), None);
        assert_eq!(fit_cover(300, 0), None);
        assert_eq!(fit_cover(40, 60), None);
        assert_eq!(fit_cover(4000, 400), None);
        assert_eq!(fit_cover(48, 48), Some((48, 48)));
    }

    #[test]
    fn the_file_reads_as_a_thumbnail_only_when_whole() {
        let record = PackRecord::new(0xfeed_beef, 208, 312).expect("a size");
        let head = record.encode();
        assert_eq!(
            CoverFile::read(&head, record.record_len()),
            Some(CoverFile::Picture(record))
        );
        assert_eq!(
            CoverFile::read(&head, record.record_len()).and_then(CoverFile::size),
            Some((208, 312))
        );
        // Cut short, or with something after it.
        assert_eq!(CoverFile::read(&head, record.record_len() - 1), None);
        assert_eq!(CoverFile::read(&head, record.record_len() + 1), None);
        assert_eq!(CoverFile::read(&head, 16), None);
    }

    #[test]
    fn a_thumbnail_past_the_box_is_not_read() {
        for (width, height) in [(209, 312), (208, 313), (480, 800)] {
            let record = PackRecord::new(1, width, height).expect("a size");
            assert_eq!(CoverFile::read(&record.encode(), record.record_len()), None);
        }
    }

    #[test]
    fn the_no_cover_mark_is_the_whole_file() {
        assert_eq!(CoverFile::read(&NO_COVER, 16), Some(CoverFile::None));
        assert_eq!(
            CoverFile::read(&NO_COVER, 16).and_then(CoverFile::size),
            None
        );
        assert_eq!(CoverFile::read(&NO_COVER, 17), None);
        // The mark is not a pack record, and a record is not the mark.
        assert_eq!(PackRecord::decode(&NO_COVER), None);
    }

    #[test]
    fn the_old_sidecar_is_not_read() {
        // What the host preview tool once wrote: 12 header bytes, then
        // 202 x 303 rows with black as 1.
        let mut head = [0u8; 16];
        head[..5].copy_from_slice(b"X4CV\x01");
        head[5..7].copy_from_slice(&202u16.to_le_bytes());
        head[7..9].copy_from_slice(&303u16.to_le_bytes());
        head[9..11].copy_from_slice(&26u16.to_le_bytes());
        assert_eq!(CoverFile::read(&head, 12 + 7878), None);
        assert_eq!(CoverFile::read(&[0; 16], 16), None);
    }
}
