//! A book's cover thumbnail on the card (`proto::image::cover`): finding
//! which image the package names as the cover, and drawing the thumbnail on
//! Home and the sleep screen.
//!
//! The thumbnail is made once per book by an idle pass
//! (`image_session::make_cover_while_idle`), which decodes the cover with
//! the decoders a page's pictures use. Home and the sleep screen then read
//! finished rows and decode nothing.

use crate::book_build::{ReaderCacheScratch, SdFileReadAt};
use core::cell::Cell;
use display::fb::{Framebuffer, ImageRows};
use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use heapless::String;
use proto::epub::{EpubError, OpfCover, ZipError, ZipStream};
use proto::image::cover::{
    no_cover_file, CoverFile, CoverSlot, COVER_FILE, COVER_HEAD_BYTES, COVER_NONE_BYTES,
};
use proto::image::pack::PackRecord;
use reader_cache::files::read_exact_file;

/// Why the package could not be asked for its cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverStop {
    /// A press came first.
    Pressed,
    /// The card failed a read.
    Card,
}

/// What the cover file in the cache directory `dir` holds for the book
/// whose source hash and byte size are `source`. `Ok(None)` when it is
/// absent, another book's or not whole, and `Err` when the card fails a read.
pub fn cover_on_card<D, T, const ND: usize, const NF: usize, const NV: usize>(
    dir: &Directory<'_, D, T, ND, NF, NV>,
    source: (u32, u32),
) -> Result<Option<CoverFile>, CoverStop>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = match dir.open_file_in_dir(COVER_FILE, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::DeviceError(_)) => return Err(CoverStop::Card),
        Err(_) => return Ok(None),
    };
    let len = file.length();
    if (len as usize) < COVER_NONE_BYTES {
        return Ok(None);
    }
    let mut head = [0u8; COVER_HEAD_BYTES];
    let n = (len as usize).min(COVER_HEAD_BYTES);
    read_exact_file(&file, &mut head[..n]).map_err(|_| CoverStop::Card)?;
    Ok(CoverFile::read(&head[..n], len, source))
}

/// The path hash of the image the book's package names as its cover, as the
/// image index files it. `Ok(OpfCover::None)` when the package names none or
/// the archive is too damaged to say; `Ok(OpfCover::Unknown)` when a
/// `manifest` or `item` tag overflowed before a `cover-image` item was found.
/// Reads the container and the package through the EPUB scratch, idle while
/// no spine is being laid out.
#[inline(never)]
pub(crate) fn package_cover<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: File<'_, D, T, ND, NF, NV>,
    scratch: &mut ReaderCacheScratch<'_>,
    gives_way: &dyn Fn() -> bool,
) -> Result<OpfCover<u64>, CoverStop>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    // The reader refuses every read once a press is waiting, so the pass
    // stops between card reads and not only when the inflater has output.
    let pressed = Cell::new(false);
    let stop = || {
        if gives_way() {
            pressed.set(true);
        }
        pressed.get()
    };
    let cover = cover_in_package(SdFileReadAt::new(file).stopping_when(&stop), scratch);
    // A read the press refused looks like a card fault below this.
    if pressed.get() {
        return Err(CoverStop::Pressed);
    }
    cover
}

/// [`package_cover`] over an open archive.
fn cover_in_package(
    archive: impl proto::epub::ReadAt<Error = ()>,
    scratch: &mut ReaderCacheScratch<'_>,
) -> Result<OpfCover<u64>, CoverStop> {
    // A failed read is a card fault. Any other error comes from the book.
    fn sort<V>(result: Result<V, EpubError>) -> Result<Option<V>, CoverStop> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(EpubError::Zip(ZipError::Io)) => Err(CoverStop::Card),
            Err(_) => Ok(None),
        }
    }
    let Some(mut zip) =
        sort(ZipStream::new(archive, &mut scratch.tail[..]).map_err(EpubError::from))?
    else {
        return Ok(OpfCover::None);
    };
    let mut opf_path = String::<256>::new();
    let found = proto::epub::load_container_xml_and_find_opf_path(
        &mut zip,
        scratch.header,
        &mut scratch.name[..],
        &mut scratch.compressed[..],
        &mut scratch.container[..],
        scratch.zip_inflate,
        &mut opf_path,
    );
    if sort(found)?.is_none() {
        return Ok(OpfCover::None);
    }
    let entry = zip.find_entry(opf_path.as_str(), scratch.header, &mut scratch.name[..]);
    let Some(entry) = sort(entry.map_err(EpubError::from))? else {
        return Ok(OpfCover::None);
    };
    // The cover-only scan keeps no spine, so the longest package still says
    // whether it names a cover.
    let cover = {
        let zip = &mut zip;
        let compressed = &mut scratch.compressed[..];
        let window = &mut scratch.xhtml[..];
        let inflate = &mut *scratch.zip_inflate;
        let name = &mut scratch.name[..];
        proto::epub::find_opf_cover_streamed(
            |feed| {
                zip.read_entry_to_sink(entry, compressed, window, inflate, &mut |chunk: &[u8]| {
                    feed(chunk).map_err(|_| ZipError::Inflate)
                })
                .map_err(EpubError::from)
            },
            |href| {
                proto::image::path::resolve_image_path(opf_path.as_str(), href, name)
                    .ok()
                    .map(proto::image::path::path_hash)
            },
        )
    };
    Ok(match sort(cover)? {
        Some(OpfCover::Found(Some(hash))) => OpfCover::Found(hash),
        Some(OpfCover::Unknown) => OpfCover::Unknown,
        Some(OpfCover::Found(None)) | Some(OpfCover::None) | None => OpfCover::None,
    })
}

/// Writes the whole cover file of a book with no cover to show in `dir`,
/// for the book `source`. False when the card refuses it.
pub fn mark_no_cover<D, T, const ND: usize, const NF: usize, const NV: usize>(
    dir: &Directory<'_, D, T, ND, NF, NV>,
    source: (u32, u32),
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    dir.open_file_in_dir(COVER_FILE, Mode::ReadWriteCreateOrTruncate)
        .and_then(|file| {
            file.write(&no_cover_file(source))?;
            file.flush()
        })
        .is_ok()
}

/// Runs `draw` with the cover thumbnail for `slot` in `dir`, the cache
/// directory of the book whose source hash and byte size are `source`, its
/// file positioned at the start of `slot`'s rows. `None` when `dir` has no
/// whole v3 thumbnail that names the book.
pub fn with_cover<D, T, R, const ND: usize, const NF: usize, const NV: usize>(
    dir: &Directory<'_, D, T, ND, NF, NV>,
    source: (u32, u32),
    slot: CoverSlot,
    draw: impl FnOnce(&File<'_, D, T, ND, NF, NV>, PackRecord) -> R,
) -> Option<R>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = dir.open_file_in_dir(COVER_FILE, Mode::ReadOnly).ok()?;
    let len = file.length();
    if (len as usize) < COVER_HEAD_BYTES {
        return None;
    }
    let mut head = [0u8; COVER_HEAD_BYTES];
    read_exact_file(&file, &mut head).ok()?;
    match CoverFile::read(&head, len, source)? {
        CoverFile::Picture(set) => {
            let (record, offset) = set.slot(slot);
            file.seek_from_start(offset).ok()?;
            Some(draw(&file, record))
        }
        CoverFile::None => None,
    }
}

/// Streams the thumbnail's rows from `file`, read just past its header, into
/// the frame at `(x, y)`, through `band`. False when a read fails, which may
/// leave some rows drawn.
pub fn blit_cover<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &File<'_, D, T, ND, NF, NV>,
    record: PackRecord,
    fb: &mut Framebuffer,
    (x, y): (u16, u16),
    band: &mut [u8],
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let stride = usize::from(record.stride);
    let rows_per_band = band.len() / stride;
    if rows_per_band == 0 {
        return false;
    }
    let height = usize::from(record.height);
    let mut row = 0;
    while row < height {
        let rows = rows_per_band.min(height - row);
        let bits = &mut band[..rows * stride];
        if read_exact_file(file, bits).is_err() {
            return false;
        }
        fb.blit(
            i32::from(x),
            i32::from(y),
            ImageRows {
                width: usize::from(record.width),
                stride,
                first_row: row,
                bits,
            },
        );
        row += rows;
    }
    true
}
