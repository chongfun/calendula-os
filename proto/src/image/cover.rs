//! A book's cover thumbnail on the card: `COVER.BIN` in its cache directory.
//!
//! The file opens with its book's identity, the source hash and the byte
//! size, 4 bytes each. One of two things follows. A book with a cover the
//! decoders take has one pack record ([`super::pack`]): the 16-byte header,
//! then the thumbnail's rows, 1 bit per pixel. A book with no such cover has
//! the 16-byte [`NO_COVER`] mark, so nobody looks for one again.
//!
//! | File | Meaning |
//! |---|---|
//! | absent, another book's, or anything else | not made yet: made the next time the book is read |
//! | the identity and [`NO_COVER`] | the book has no cover to show |
//! | the identity and one pack record, exactly | the thumbnail |
//!
//! Two books can share a cache directory's name, which is 28 bits of the
//! source hash, and the identity refuses a file such a book left there. Two
//! books with the same hash and size are told apart by the directory's claim.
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

/// What follows the identity in the file of a book with no cover to show.
pub const NO_COVER: [u8; PACK_RECORD_HEADER_BYTES] = *b"X4CV\x02none\0\0\0\0\0\0\0";

/// Bytes of the identity a cover file opens with.
pub const COVER_IDENTITY_BYTES: usize = 8;

/// The bytes that say what a cover file holds: the identity, then the mark
/// or a pack record's header.
pub const COVER_HEAD_BYTES: usize = COVER_IDENTITY_BYTES + PACK_RECORD_HEADER_BYTES;

/// The identity a cover file opens with, for the book whose source hash and
/// byte size are `source`.
pub fn cover_identity(source: (u32, u32)) -> [u8; COVER_IDENTITY_BYTES] {
    let mut out = [0u8; COVER_IDENTITY_BYTES];
    out[..4].copy_from_slice(&source.0.to_le_bytes());
    out[4..].copy_from_slice(&source.1.to_le_bytes());
    out
}

/// The whole file of the book `source` when it has no cover to show.
pub fn no_cover_file(source: (u32, u32)) -> [u8; COVER_HEAD_BYTES] {
    let mut out = [0u8; COVER_HEAD_BYTES];
    out[..COVER_IDENTITY_BYTES].copy_from_slice(&cover_identity(source));
    out[COVER_IDENTITY_BYTES..].copy_from_slice(&NO_COVER);
    out
}

/// What a cover file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverFile {
    /// The book has no cover to show.
    None,
    /// The thumbnail, whose rows follow the header.
    Picture(PackRecord),
}

impl CoverFile {
    /// Reads the file's first [`COVER_HEAD_BYTES`], given its length, for the
    /// book `source`. `None` for a file that is neither form whole: another
    /// book's, one cut short, one from older firmware, or a thumbnail that
    /// does not fit [`COVER_BOX`].
    pub fn read(head: &[u8; COVER_HEAD_BYTES], file_len: u32, source: (u32, u32)) -> Option<Self> {
        let (identity, rest) = head.split_at(COVER_IDENTITY_BYTES);
        if identity != cover_identity(source) {
            return None;
        }
        let rest: &[u8; PACK_RECORD_HEADER_BYTES] = rest.try_into().ok()?;
        let body_len = file_len.checked_sub(COVER_IDENTITY_BYTES as u32)?;
        if *rest == NO_COVER {
            return (body_len as usize == NO_COVER.len()).then_some(Self::None);
        }
        let record = PackRecord::decode(rest)?;
        let fits = record.width <= COVER_BOX.0 && record.height <= COVER_BOX.1;
        (fits && record.record_len() == body_len).then_some(Self::Picture(record))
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

    const BOOK: (u32, u32) = (0x0bad_cafe, 734_003);

    /// A cover file's head for `BOOK`: its identity, then `rest`.
    fn head(rest: [u8; PACK_RECORD_HEADER_BYTES]) -> [u8; COVER_HEAD_BYTES] {
        let mut out = [0u8; COVER_HEAD_BYTES];
        out[..COVER_IDENTITY_BYTES].copy_from_slice(&cover_identity(BOOK));
        out[COVER_IDENTITY_BYTES..].copy_from_slice(&rest);
        out
    }

    #[test]
    fn the_file_reads_as_a_thumbnail_only_when_whole() {
        let record = PackRecord::new(0xfeed_beef, 208, 312).expect("a size");
        let head = head(record.encode());
        let whole = COVER_IDENTITY_BYTES as u32 + record.record_len();
        assert_eq!(
            CoverFile::read(&head, whole, BOOK),
            Some(CoverFile::Picture(record))
        );
        assert_eq!(
            CoverFile::read(&head, whole, BOOK).and_then(CoverFile::size),
            Some((208, 312))
        );
        // Cut short, or with something after it.
        assert_eq!(CoverFile::read(&head, whole - 1, BOOK), None);
        assert_eq!(CoverFile::read(&head, whole + 1, BOOK), None);
        assert_eq!(CoverFile::read(&head, 24, BOOK), None);
        assert_eq!(CoverFile::read(&head, 7, BOOK), None);
    }

    #[test]
    fn another_books_file_is_not_read() {
        let record = PackRecord::new(0xfeed_beef, 208, 312).expect("a size");
        let whole = COVER_IDENTITY_BYTES as u32 + record.record_len();
        // The same directory name, from the hash's low 28 bits, and the
        // same hash at another size.
        for other in [(BOOK.0 ^ 0x1000_0000, BOOK.1), (BOOK.0, BOOK.1 + 1)] {
            assert_eq!(
                proto_key(other.0),
                proto_key(BOOK.0),
                "the two share a directory"
            );
            assert_eq!(CoverFile::read(&head(record.encode()), whole, other), None);
            assert_eq!(CoverFile::read(&no_cover_file(BOOK), 24, other), None);
        }
    }

    fn proto_key(source_hash: u32) -> heapless::String<{ crate::cache::CACHE_KEY_BYTES }> {
        crate::cache::cache_key_from(source_hash)
    }

    #[test]
    fn a_thumbnail_past_the_box_is_not_read() {
        for (width, height) in [(209, 312), (208, 313), (480, 800)] {
            let record = PackRecord::new(1, width, height).expect("a size");
            let whole = COVER_IDENTITY_BYTES as u32 + record.record_len();
            assert_eq!(CoverFile::read(&head(record.encode()), whole, BOOK), None);
        }
    }

    #[test]
    fn the_no_cover_mark_is_the_whole_file() {
        let file = no_cover_file(BOOK);
        assert_eq!(file, head(NO_COVER));
        assert_eq!(CoverFile::read(&file, 24, BOOK), Some(CoverFile::None));
        assert_eq!(
            CoverFile::read(&file, 24, BOOK).and_then(CoverFile::size),
            None
        );
        assert_eq!(CoverFile::read(&file, 25, BOOK), None);
        // The mark is not a pack record, and a record is not the mark.
        assert_eq!(PackRecord::decode(&NO_COVER), None);
    }

    #[test]
    fn the_old_sidecar_is_not_read() {
        // What the host preview tool once wrote: 12 header bytes, then
        // 202 x 303 rows with black as 1.
        let mut old = [0u8; COVER_HEAD_BYTES];
        old[..5].copy_from_slice(b"X4CV\x01");
        old[5..7].copy_from_slice(&202u16.to_le_bytes());
        old[7..9].copy_from_slice(&303u16.to_le_bytes());
        old[9..11].copy_from_slice(&26u16.to_le_bytes());
        assert_eq!(CoverFile::read(&old, 12 + 7878, BOOK), None);
        // An older file is refused even when its first bytes match the
        // book's identity.
        let spelled = (
            u32::from_le_bytes([old[0], old[1], old[2], old[3]]),
            u32::from_le_bytes([old[4], old[5], old[6], old[7]]),
        );
        assert_eq!(CoverFile::read(&old, 12 + 7878, spelled), None);
        assert_eq!(CoverFile::read(&[0; COVER_HEAD_BYTES], 24, (0, 0)), None);
    }
}
