//! Decoding a book's images into its packs (`proto::image::pack`): each
//! image once per orientation, at the size layout fitted it to, nearest the
//! reader first.
//!
//! A decode reads the image from the book's ZIP at the local-header offset
//! its index entry keeps, runs it through the decoder for its format (PNG
//! or JPEG) and the ditherer, and appends the 1 bpp rows to the
//! orientation's pack behind a `PackRecord` header, through a write
//! buffer. A stored image streams straight from the ZIP. A deflated JPEG
//! streams through the ZIP's inflater straight into the JPEG decoder,
//! which needs no inflater of its own. A deflated PNG is first inflated to
//! a spool file in the book's cache directory and decoded from that: the
//! PNG decoder's zlib stream needs the one inflater the ZIP read would
//! need too. Only once the decoder's `finish` succeeds and the pack's new
//! length is on the card is the index entry updated, in one write. A
//! decode that stops part way leaves an orphan tail in the pack and
//! nothing pointing at it.
//!
//! What a decode records, by how it ends (the same classes as a probe's):
//!
//! - It succeeds: the entry gets the record's offset, decoded.
//! - A content fault (a corrupt image, one the decoder does not take after
//!   all, a damaged ZIP entry, a deflated image past [`DEFLATED_MAX_BYTES`]
//!   or inflating to more than its entry says it holds) marks that
//!   orientation failed for good: the image keeps its placeholder. So does
//!   a pack that would pass `MAX_PACK_BYTES` with the records images still
//!   use; one filled mostly by orphan tails is started afresh instead (see
//!   `ImageSession::write_record`).
//! - A card I/O error, or a read budget run out, records nothing, so the
//!   image is tried again later.
//! - A press cancels it, also recording nothing. The sink asks between
//!   output rows, the feed loop between pieces of [`FEED_BYTES`], which
//!   bounds the decoder's work in between, and an inflate (to the spool or
//!   into the JPEG decoder) between pieces of compressed input and of its
//!   output.
//!
//! Every buffer comes from the EPUB scratch, idle whenever no spine is
//! being laid out (see [`ImageScratch`]), so decoding adds no static RAM.

use crate::book_images::{decoded_size, BookImages, CardFault};
use core::cell::Cell;
use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use proto::cache::BookV2SectionRecord;
use proto::epub::{
    entry_payload_at, inflate_to_sink, read_payload_at, OwnedZipEntry, ReadAt, ZipError,
    ZipInflateScratch,
};
use proto::image::cover::{
    fit_cover_slots, CoverScaler, CoverSet, CoverSlot, COVER_FILE, COVER_SLOT_COUNT,
};
use proto::image::dither::Ditherer;
use proto::image::index::{
    DecodeState, DecodeStatus, ImageEntry, ImageFormat, ImagePlace, ImageSearch, ProbeStatus,
};
use proto::image::jpeg::{decode_from_reader, JpegDecodeQuality, JpegError};
pub use proto::image::pack::SPOOL_FILE;
use proto::image::pack::{pack_file, PackRecord, MAX_PACK_BYTES};
use proto::image::png::{PngDecoder, PngError};
use proto::image::{LumaSink, SinkError};
use reader_cache::files::read_exact_file;
use reader_cache::store::ReaderStore;
use ui::reading::{fit_image, fit_inline_image, fits_inline, PageBox, ReadingBlocks};

/// Largest deflated image decoded, by its declared size: about 14 s of card
/// writes and reads to and from the spool at the X4's measured rates. Larger
/// ones are refused like an image past the decoder's pixel cap, and a stream
/// that inflates past its declared size is damage.
pub const DEFLATED_MAX_BYTES: u32 = 4 * 1024 * 1024;
/// Bytes the decoder is fed between checks for a press. Deflate expands at
/// most about 1,032 times, so one piece inflates at most about 1 MB: a few
/// hundred milliseconds even for an image scaled down so far that output
/// rows, where the sink checks too, come rarely.
pub const FEED_BYTES: usize = 1024;
/// Pages after the one on screen whose images an idle session decodes
/// first.
pub const WINDOW_AHEAD: u32 = 3;

/// What a decode borrows, all from the EPUB scratch and all idle between
/// spines and between build slices. A decode never overlaps a spine's
/// layout: image passes run in sessions of their own.
pub struct ImageScratch<'a> {
    /// ZIP reads (a stored image's bytes, a deflated one's compressed
    /// input) and the spool read back: half the compressed scratch.
    pub input: &'a mut [u8],
    /// The pack write buffer: the other half.
    pub stage: &'a mut [u8],
    /// The XHTML window: the ditherer's error rows, the packed row, and the
    /// decoder's scratch, which takes the rest; before that, the index read
    /// back a run of entries at a time.
    pub window: &'a mut [u8],
    /// The local header's name, checked against the index entry: the ZIP
    /// name scratch.
    pub name: &'a mut [u8],
    /// The ZIP inflater: a deflated JPEG's stream, or the spool's outer
    /// stream, then the PNG's zlib stream.
    pub inflate: &'a mut ZipInflateScratch,
}

/// Extra idle EPUB scratch borrowed only while generating a multi-slot
/// `COVER.BIN`: backs the shared horizontal resample row and up to three
/// secondary `CoverScaler`s, `Ditherer`s, row buffers, and write buffers.
pub struct CoverScratch<'a> {
    /// `opf` scratch (`16,384` B): `row_h` + secondary scalers, ditherers,
    /// `luma_out`, and `packed`.
    pub work: &'a mut [u8],
    /// Secondary write buffer 1 (`container`, `4,096` B).
    pub stage1: &'a mut [u8],
    /// Secondary write buffer 2 (`tail` first half, `2,048` B).
    pub stage2: &'a mut [u8],
    /// Secondary write buffer 3 (`tail` second half, `2,048` B).
    pub stage3: &'a mut [u8],
}

/// How one image's decode ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DecodeOutcome {
    /// In the pack, and the index says where.
    Decoded,
    /// A press stopped it; nothing recorded.
    Cancelled,
    /// A content fault: marked failed for this orientation.
    Failed,
    /// A card or read-budget fault: nothing recorded, tried again later.
    Retry,
}

impl DecodeOutcome {
    /// Its name in bench lines. Cut out of one string by arithmetic rather
    /// than matched: the ESP32-C3 build keeps a `match`'s lookup table in
    /// RAM.
    pub fn label(self) -> &'static str {
        const NAMES: &str = "decoded   cancelled failed    retry     ";
        let at = self as usize * 10;
        NAMES.get(at..at + 10).map_or("", str::trim_end)
    }
}

/// What a session did, for its `bench: image_session` line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Index entries looked at for a page, or picked by the rest pass.
    pub checked: u16,
    pub decoded: u16,
    pub failed: u16,
    pub cancelled: u16,
    pub retry: u16,
    /// The pack was started afresh, so decodes recorded before are gone.
    pub pack_restarted: bool,
    /// A page showed an image inside a line that had lost its inline mark,
    /// and marking it again forgot a decode at its block size.
    pub remarked: bool,
}

impl SessionStats {
    /// Decodes recorded before may be gone, so what the store noted as
    /// settled may not be.
    pub fn forgot_decodes(&self) -> bool {
        self.pack_restarted || self.remarked
    }

    fn note(&mut self, outcome: DecodeOutcome) {
        let count = match outcome {
            DecodeOutcome::Decoded => &mut self.decoded,
            DecodeOutcome::Failed => &mut self.failed,
            DecodeOutcome::Cancelled => &mut self.cancelled,
            DecodeOutcome::Retry => &mut self.retry,
        };
        *count = count.saturating_add(1);
    }
}

/// How a cover pass ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CoverOutcome {
    /// The thumbnail is in the cover file.
    Made,
    /// The book has no cover the decoders take, and the file says so.
    NoCover,
    /// A press stopped it, and nothing is kept.
    Cancelled,
    /// A card fault. Nothing is kept, and it is tried again later.
    Retry,
    /// Nothing says whether the book has a cover: its cache directory is
    /// another book's, or its image index cannot answer. Nothing is kept,
    /// and the next time the book is loaded asks again.
    Unknown,
}

impl CoverOutcome {
    /// Its name in bench lines, cut out of one string as
    /// [`DecodeOutcome::label`] is.
    pub fn label(self) -> &'static str {
        const NAMES: &str = "made      none      cancelled retry     unknown   ";
        let at = self as usize * 10;
        NAMES.get(at..at + 10).map_or("", str::trim_end)
    }

    /// Whether the pass has nothing more to do while this book is loaded.
    pub fn settled(self) -> bool {
        matches!(self, Self::Made | Self::NoCover | Self::Unknown)
    }
}

/// Why a decode stopped short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Cancelled,
    Content,
    Io,
}

fn zip_fault(error: ZipError) -> Fault {
    match error {
        ZipError::Io => Fault::Io,
        _ => Fault::Content,
    }
}

fn png_fault(error: PngError) -> Fault {
    match error {
        PngError::Sink(SinkError::Cancelled) => Fault::Cancelled,
        PngError::Sink(SinkError::Io) => Fault::Io,
        // Including a scratch too small for the image's rows: a PNG the
        // decoder does not take after all.
        _ => Fault::Content,
    }
}

fn jpeg_fault(error: JpegError) -> Fault {
    match error {
        JpegError::Sink(SinkError::Cancelled) => Fault::Cancelled,
        JpegError::Sink(SinkError::Io) => Fault::Io,
        _ => Fault::Content,
    }
}

/// The size an image is decoded at in this orientation, when it still
/// needs decoding there: an image the decoder takes, neither decoded nor
/// failed in this orientation yet. A `DecodedFast` DC-only fallback remains
/// usable and is terminal under the current resource budget; retrying it in
/// every idle pass would continuously redo the same expensive decode.
/// Layout fitted it the same way, from the same source size and page box,
/// so this is the size its blocks draw (`decoded_size`).
pub fn pending_size(entry: &ImageEntry, portrait: bool) -> Option<(u16, u16)> {
    (entry.probe == ProbeStatus::Supported
        && entry.width > 0
        && entry.height > 0
        && entry.decode(portrait).status == DecodeStatus::NotDecoded)
        .then(|| decoded_size(entry, portrait))
}

/// Whether a page draws `entry`'s image at `drawn`, its inline size in this
/// orientation, which differs from its block size, while the entry has no
/// inline mark: only a line can have asked for that size.
fn shown_inline_unmarked(entry: &ImageEntry, drawn: (u16, u16), portrait: bool) -> bool {
    if entry.inline
        || entry.probe != ProbeStatus::Supported
        || entry.width == 0
        || entry.height == 0
    {
        return false;
    }
    let page_box = PageBox::for_portrait(portrait);
    let (width, height) = (entry.width.into(), entry.height.into());
    let inline = fit_inline_image(page_box, width, height);
    fits_inline(width, height) && drawn == inline && inline != fit_image(page_box, width, height)
}

/// The pages whose images an idle session decodes before anything else,
/// nearest first: the [`WINDOW_AHEAD`] after the one on screen, then the
/// one before it, then the one on screen (whose request decoded its images
/// unless a card fault stopped it).
pub fn window_pages(page: u32) -> impl Iterator<Item = u32> {
    (1..=WINDOW_AHEAD)
        .map(move |ahead| page.checked_add(ahead))
        .chain([page.checked_sub(1), Some(page)])
        .flatten()
}

/// Whether the store's note says every image on the pages of `page`'s
/// window that exist needs no decode, so a window pass would find nothing.
pub fn window_settled(store: &ReaderStore, page: u32) -> bool {
    window_pages(page)
        .filter(|&page| store.page_exists(page))
        .all(|page| store.images_settled(page))
}

/// What an idle step does about the open book's images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleImageStep {
    /// The window around the page on screen.
    Window,
    /// The rest of the book, once its text is laid out.
    Rest,
    /// The book's cover thumbnail, made once.
    Cover,
    /// Nothing.
    Nothing,
}

/// The idle image work done since the reader last did anything, kept in the
/// storage task's state and cleared by any reader request: whether the
/// window pass has run for the page on screen, and whether the rest pass
/// last stopped on a card fault. What is settled for good (pages, or the
/// whole book) is the store's note, which lasts across commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleImageWork {
    pub window_tried: bool,
    pub rest_stuck: bool,
    /// The cover pass last stopped on a card fault.
    pub cover_stuck: bool,
}

impl IdleImageWork {
    /// What an idle step on `page` does about images first: the window
    /// unless the note covers it, then, once the text is laid out, the cover,
    /// once per loaded book, and the rest. A book with all of it settled
    /// opens no image session after a page turn.
    pub fn next(self, store: &ReaderStore, page: u32, layout_pending: bool) -> IdleImageStep {
        if store.image_mode() != 0 {
            return IdleImageStep::Nothing;
        }
        let images_left = store.book_has_images() && !store.book_images_settled();
        if images_left && !self.window_tried && !window_settled(store, page) {
            IdleImageStep::Window
        } else if layout_pending {
            IdleImageStep::Nothing
        } else if !store.cover_settled() && !self.cover_stuck {
            IdleImageStep::Cover
        } else if images_left && !self.rest_stuck {
            IdleImageStep::Rest
        } else {
            IdleImageStep::Nothing
        }
    }
}

/// How far an image placed at `seen_at` lies from the reader at `reader`,
/// in reading order: forward to the book's end, then on from its start.
/// An image no layout has placed yet comes last.
pub fn reading_distance(seen_at: Option<ImagePlace>, reader: ImagePlace) -> u32 {
    let position = |place: ImagePlace| (u32::from(place.spine) << 16) | u32::from(place.order);
    seen_at.map_or(u32::MAX, |place| {
        position(place).wrapping_sub(position(reader))
    })
}

const NEAREST_RECORD_BYTES: usize = 8;

/// The images the rest pass decodes next: the nearest to the reader, as
/// many as its scratch holds (8 bytes each), kept as entries stream past
/// and then put in order. One read of the index picks a whole batch.
pub struct Nearest<'a> {
    records: &'a mut [[u8; NEAREST_RECORD_BYTES]],
    len: usize,
}

impl<'a> Nearest<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self {
            records: buf.as_chunks_mut::<NEAREST_RECORD_BYTES>().0,
            len: 0,
        }
    }

    fn distance(record: &[u8; NEAREST_RECORD_BYTES]) -> u32 {
        u32::from_le_bytes([record[0], record[1], record[2], record[3]])
    }

    /// Keeps `slot` if it is among the nearest so far.
    pub fn offer(&mut self, slot: u16, distance: u32) {
        let mut record = [0u8; NEAREST_RECORD_BYTES];
        record[..4].copy_from_slice(&distance.to_le_bytes());
        record[4..6].copy_from_slice(&slot.to_le_bytes());
        if self.len < self.records.len() {
            self.records[self.len] = record;
            self.len += 1;
            return;
        }
        // Full: replace the farthest, when this one is nearer.
        let farthest = self.records[..self.len]
            .iter()
            .enumerate()
            .max_by_key(|(_, kept)| Self::distance(kept))
            .map(|(index, _)| index);
        if let Some(index) = farthest {
            if distance < Self::distance(&self.records[index]) {
                self.records[index] = record;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The kept slots, nearest first.
    pub fn into_slots(self) -> impl Iterator<Item = u16> + 'a {
        let Self { records, len } = self;
        let kept = &mut records[..len];
        kept.sort_unstable_by_key(Self::distance);
        let kept: &'a [[u8; NEAREST_RECORD_BYTES]] = kept;
        kept.iter()
            .map(|record| u16::from_le_bytes([record[4], record[5]]))
    }
}

const PAGE_IMAGE_BYTES: usize = 6;

/// An image a page shows: its slot, and the size the page draws it at when
/// that is known (for a page the store holds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageImage {
    pub slot: u16,
    pub drawn: Option<(u16, u16)>,
}

/// Images a pass is to look at, in order, kept in borrowed scratch (6
/// bytes each); past its room, the rest are left for later.
pub struct PageImages<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> PageImages<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    pub fn push(&mut self, image: PageImage) -> bool {
        let Some(record) = self
            .buf
            .get_mut(self.len * PAGE_IMAGE_BYTES..(self.len + 1) * PAGE_IMAGE_BYTES)
        else {
            return false;
        };
        // No fitted image is 0 wide, so a zero width says the size is not
        // known.
        let (width, height) = image.drawn.unwrap_or((0, 0));
        record[0..2].copy_from_slice(&image.slot.to_le_bytes());
        record[2..4].copy_from_slice(&width.to_le_bytes());
        record[4..6].copy_from_slice(&height.to_le_bytes());
        self.len += 1;
        true
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<PageImage> {
        if index >= self.len {
            return None;
        }
        let record = self
            .buf
            .get(index * PAGE_IMAGE_BYTES..(index + 1) * PAGE_IMAGE_BYTES)?;
        let at = |offset: usize| u16::from_le_bytes([record[offset], record[offset + 1]]);
        let (width, height) = (at(2), at(4));
        Some(PageImage {
            slot: at(0),
            drawn: (width > 0).then_some((width, height)),
        })
    }
}

/// The images page `page` shows, when the store holds it (the caller
/// checks), at the size and in the order the page draws them: image blocks
/// and the images inside its lines. Reads nothing from the card, so a page
/// without images costs a book nothing. False when the page is not held,
/// or `out` filled before its last image.
pub fn resident_page_images(store: &ReaderStore, page: u32, out: &mut PageImages<'_>) -> bool {
    if store.local_page_for_global(page) >= store.page_count() {
        return false;
    }
    let record = reader_cache::layout::ReaderPagePlan::new(store, page).page();
    let mut kept = true;
    ui::reading::for_each_page_image(store, record, |slot, width, height| {
        kept = out.push(PageImage {
            slot,
            drawn: Some((width, height)),
        });
        kept
    });
    kept
}

/// The images on the pages an idle session looks at first
/// ([`window_pages`]), in that order: from the store for the pages it
/// holds, and from their section files for the rest (a few small reads a
/// page). Reads no image. Returns the run of pages listed, the window's
/// pages that exist, or `None` when one of them could not be listed whole
/// (its section unreadable or laid out for other settings, or `out` full),
/// so a pass cannot vouch for it.
pub fn list_window_images<D, T, const ND: usize, const NF: usize, const NV: usize>(
    store: &ReaderStore,
    index: usize,
    page: u32,
    book_dir: &Directory<'_, D, T, ND, NF, NV>,
    source: (u32, u32),
    out: &mut PageImages<'_>,
) -> Option<WindowListing>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut whole = true;
    let (mut from, mut to, mut pages) = (u32::MAX, 0, 0);
    let screen = page;
    let mut screen_from = usize::MAX;
    for page in window_pages(page).filter(|&page| store.page_exists(page)) {
        if page == screen {
            screen_from = out.len();
        }
        let listed = if store.covers_global_page(index, page) {
            resident_page_images(store, page, out)
        } else {
            store.section_for_global_page(page).is_some_and(|section| {
                let mut kept = true;
                reader_cache::files::read_section_page_images(
                    book_dir,
                    source,
                    store,
                    section,
                    page,
                    |slot| {
                        kept = out.push(PageImage { slot, drawn: None });
                        kept
                    },
                ) && kept
            })
        };
        whole &= listed;
        from = from.min(page);
        to = to.max(page + 1);
        pages += 1;
    }
    // The pages that exist run on from the book's first, so the window's
    // are one run; anything else vouches for nothing.
    (whole && pages > 0 && to - from == pages).then_some(WindowListing {
        from,
        to,
        screen_from,
    })
}

/// What [`list_window_images`] listed: the run of pages, and where in the
/// list the page on screen's own images start (`usize::MAX` when it has
/// none listed; they come last).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowListing {
    pub from: u32,
    pub to: u32,
    pub screen_from: usize,
}

/// Where the reader is in the book's image order: the spine of the page on
/// screen, and the order of the first image at or after it in the sections
/// the store holds (one index read), or just past the last one before it.
/// The rest pass decodes forward from there.
pub fn reader_place<D, T, const ND: usize, const NF: usize, const NV: usize>(
    store: &ReaderStore,
    page: u32,
    images: &BookImages<'_, D, T, ND, NF, NV>,
) -> ImagePlace
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let spine = store
        .section_for_global_page(page)
        .map_or(0, |section: BookV2SectionRecord| section.spine);
    let mut place = ImagePlace { spine, order: 0 };
    if store.local_page_for_global(page) >= store.page_count() {
        return place;
    }
    let first = reader_cache::layout::ReaderPagePlan::new(store, page).page();
    // A block's first image, or its last, as a token names it.
    let slot_of = |block: usize, last: bool| {
        let record = store.block(block)?;
        let text = store.block_text(block);
        if record.is_image() {
            return proto::image::token::decode_image_token(text).map(|token| token.slot);
        }
        if !record.has_inline_images() {
            return None;
        }
        let mut tokens = proto::image::token::inline_image_tokens(text);
        if last { tokens.last() } else { tokens.next() }.map(|token| token.slot)
    };
    let first = usize::from(first.first_block);
    let ahead = (first..store.block_count())
        .find_map(|block| slot_of(block, false))
        .map(|slot| (slot, 0));
    let behind = || {
        (0..first)
            .rev()
            .find_map(|block| slot_of(block, true))
            .map(|slot| (slot, 1))
    };
    if let Some((slot, past)) = ahead.or_else(behind) {
        if let Ok(Some(Some(seen))) = images.read(slot).map(|entry| entry.map(|e| e.seen_at)) {
            if seen.spine == spine {
                place.order = seen.order.saturating_add(past);
            }
        }
    }
    place
}

/// One session's image decoding for a book: its index, its archive (opened
/// the first time an image needs reading), and the orientation's pack
/// (opened the first time one is written).
pub struct ImageSession<'s, R, O, D, T, const ND: usize, const NF: usize, const NV: usize>
where
    R: ReadAt,
    O: FnMut() -> Option<R>,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    dir: &'s Directory<'s, D, T, ND, NF, NV>,
    images: BookImages<'s, D, T, ND, NF, NV>,
    open_archive: O,
    archive: Option<R>,
    pack: Option<File<'s, D, T, ND, NF, NV>>,
    portrait: bool,
    now_ms: fn() -> u64,
    pub stats: SessionStats,
    /// A smaller cap than `MAX_PACK_BYTES`, so a test can fill a pack.
    pack_cap: u32,
}

impl<'s, R, O, D, T, const ND: usize, const NF: usize, const NV: usize>
    ImageSession<'s, R, O, D, T, ND, NF, NV>
where
    R: ReadAt,
    O: FnMut() -> Option<R>,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    /// `dir` is the book's cache directory, which holds the index, the
    /// packs and the spool; `open_archive` opens the book's ZIP for reading
    /// at offsets. `now_ms` times the decodes for their bench lines.
    pub fn new(
        dir: &'s Directory<'s, D, T, ND, NF, NV>,
        images: BookImages<'s, D, T, ND, NF, NV>,
        open_archive: O,
        portrait: bool,
        now_ms: fn() -> u64,
    ) -> Self {
        Self {
            dir,
            images,
            open_archive,
            archive: None,
            pack: None,
            portrait,
            now_ms,
            stats: SessionStats::default(),
            pack_cap: MAX_PACK_BYTES,
        }
    }

    pub fn images(&self) -> &BookImages<'s, D, T, ND, NF, NV> {
        &self.images
    }

    /// The source identity the index was keyed for.
    pub fn source(&self) -> (u32, u32) {
        self.images.source()
    }

    /// Caps the pack at `cap` bytes instead of `MAX_PACK_BYTES`.
    pub fn with_pack_cap(mut self, cap: u32) -> Self {
        self.pack_cap = cap;
        self
    }

    /// Decodes a page's image unless it needs nothing here (see
    /// [`pending_size`]), or the page draws it in a rect too small for the
    /// size the index fits it to, which only a damaged section can say. (A
    /// block whose image layout has since shown inside a line draws that
    /// smaller decode in its larger rect.) `None` when nothing was tried.
    pub fn decode_page_image(
        &mut self,
        image: PageImage,
        scratch: &mut ImageScratch<'_>,
        gives_way: &dyn Fn() -> bool,
    ) -> Option<DecodeOutcome> {
        self.stats.checked = self.stats.checked.saturating_add(1);
        let mut entry = match self.images.read(image.slot) {
            Ok(Some(entry)) => entry,
            Ok(None) => return None,
            Err(CardFault) => {
                self.stats.note(DecodeOutcome::Retry);
                return Some(DecodeOutcome::Retry);
            }
        };
        if image
            .drawn
            .is_some_and(|drawn| shown_inline_unmarked(&entry, drawn, self.portrait))
        {
            // The page shows it inside a line, but its entry lost the mark
            // (the index was built again while the sections lasted, or a
            // torn write read back fresh): mark it again, so it decodes at
            // the size the line draws rather than never.
            let forgot = crate::book_images::mark_entry_inline(&mut entry);
            if self.images.write_state(image.slot, &entry).is_err() {
                self.stats.note(DecodeOutcome::Retry);
                return Some(DecodeOutcome::Retry);
            }
            self.stats.remarked |= forgot;
        }
        let size = pending_size(&entry, self.portrait)?;
        if image
            .drawn
            .is_some_and(|(width, height)| width < size.0 || height < size.1)
        {
            return None;
        }
        Some(self.decode(image.slot, entry, size, scratch, gives_way))
    }

    /// The rest pass: decodes the images still to decode in this
    /// orientation, nearest the reader at `reader` first, until a press,
    /// `out_of_time`, or a card fault. It reads the index a batch of
    /// `list.len() / 8` at a time through the window, giving way to a press
    /// as it reads too. True only when a read of the whole index found
    /// nothing left to decode.
    pub fn decode_nearest(
        &mut self,
        reader: ImagePlace,
        list: &mut [u8],
        scratch: &mut ImageScratch<'_>,
        gives_way: &dyn Fn() -> bool,
        out_of_time: &dyn Fn() -> bool,
    ) -> bool {
        loop {
            let mut nearest = Nearest::new(&mut *list);
            let portrait = self.portrait;
            let mut pressed = false;
            let scanned = self.images.scan(scratch.window, |slot, entry| {
                pressed = gives_way();
                if !pressed && pending_size(&entry, portrait).is_some() {
                    nearest.offer(slot, reading_distance(entry.seen_at, reader));
                }
                !pressed
            });
            if scanned.is_err() {
                self.stats.note(DecodeOutcome::Retry);
                return false;
            }
            if pressed {
                return false;
            }
            if nearest.is_empty() {
                return true;
            }
            // Each batch settles what it decodes, so the next read of the
            // index finds the next nearest; a batch that settles nothing
            // (entries that no longer read as pending) ends the pass.
            let mut settled = false;
            for slot in nearest.into_slots() {
                if gives_way() || out_of_time() {
                    return false;
                }
                match self.decode_page_image(PageImage { slot, drawn: None }, scratch, gives_way) {
                    Some(DecodeOutcome::Cancelled | DecodeOutcome::Retry) => return false,
                    Some(DecodeOutcome::Decoded | DecodeOutcome::Failed) => settled = true,
                    None => {}
                }
            }
            if !settled {
                return false;
            }
        }
    }

    /// Makes the v3 cover file of the book `source` from the image filed under
    /// `cover`: four pre-dithered thumbnails in one decode pass, or the
    /// no-cover mark when the book has no such image or the decoders do not
    /// take it. An index that cannot answer and an image not probed yet prove
    /// neither, and write nothing.
    pub fn make_cover(
        &mut self,
        cover: Option<u64>,
        source: (u32, u32),
        scratch: &mut ImageScratch<'_>,
        cover_scratch: &mut CoverScratch<'_>,
        gives_way: &dyn Fn() -> bool,
    ) -> CoverOutcome {
        let started = (self.now_ms)();
        let found = match cover.map(|hash| self.images.search(hash)) {
            Some(Ok(ImageSearch::Found(_, entry))) => Some(entry),
            Some(Ok(ImageSearch::Absent)) | None => None,
            Some(Ok(ImageSearch::Damaged)) => return CoverOutcome::Unknown,
            Some(Err(CardFault)) => return CoverOutcome::Retry,
        };
        if found.is_some_and(|entry| entry.probe == ProbeStatus::Unprobed) {
            return CoverOutcome::Unknown;
        }
        let target = found.and_then(|entry| {
            let sizes = (entry.probe == ProbeStatus::Supported)
                .then(|| fit_cover_slots(entry.width, entry.height))
                .flatten()?;
            let mut records = [PackRecord::new(entry.path_hash, 1, 1)?; COVER_SLOT_COUNT];
            for (slot, (w, h)) in CoverSlot::ALL.into_iter().zip(sizes) {
                records[slot.index()] = PackRecord::new(entry.path_hash, w, h)?;
            }
            let set = CoverSet::from_records(records)?;
            Some((entry, set))
        });
        let mut times = DecodeTimes::default();
        let outcome = match target {
            None => self.mark_no_cover(source),
            Some((entry, set)) => {
                match self.write_cover(
                    &entry,
                    set,
                    source,
                    scratch,
                    cover_scratch,
                    gives_way,
                    &mut times,
                ) {
                    Ok(()) => CoverOutcome::Made,
                    Err(Fault::Content) => self.mark_no_cover(source),
                    Err(fault) => {
                        // What was written is not a whole thumbnail. A file
                        // the card will not remove reads as not made.
                        let _ = upload_store::remove_file_reclaiming_clusters(self.dir, COVER_FILE);
                        if fault == Fault::Cancelled {
                            CoverOutcome::Cancelled
                        } else {
                            CoverOutcome::Retry
                        }
                    }
                }
            }
        };
        let (src_bytes, width, height) = target.map_or((0, 0, 0), |(entry, set)| {
            let (primary, _) = set.slot(CoverSlot::PortraitSleep);
            (entry.compressed_size, primary.width, primary.height)
        });
        bench_log!(
            "bench: cover_decode src_bytes={} out={}x{} ms={} spool_ms={} read_ms={} feed_ms={} sink_ms={} outcome={}",
            src_bytes,
            width,
            height,
            (self.now_ms)().saturating_sub(started),
            times.spool_ms,
            times.read_ms,
            times.feed_ms,
            times.sink_ms,
            outcome.label()
        );
        outcome
    }

    /// Decodes `entry` once at the primary slot's size, simultaneously
    /// downscaling and dithering all distinct secondary slots into a
    /// pre-extended `COVER.BIN`, and writes the valid v3 header last.
    #[inline(never)]
    #[expect(clippy::too_many_arguments)] // Self, entry, cover set, book id, two scratch bundles, stop check, and timing counters.
    fn write_cover(
        &mut self,
        entry: &ImageEntry,
        set: CoverSet,
        source: (u32, u32),
        scratch: &mut ImageScratch<'_>,
        cover_scratch: &mut CoverScratch<'_>,
        gives_way: &dyn Fn() -> bool,
        times: &mut DecodeTimes,
    ) -> Result<(), Fault> {
        if self.archive.is_none() {
            self.archive = (self.open_archive)();
        }
        let archive = self.archive.as_mut().ok_or(Fault::Io)?;
        let file = self
            .dir
            .open_file_in_dir(COVER_FILE, Mode::ReadWriteCreateOrTruncate)
            .map_err(|_| Fault::Io)?;
        // Pre-extend with zeros so bytes 0..COVER_HEAD_BYTES stay invalid
        // until every slot has been written and verified.
        scratch.stage.fill(0);
        let mut left = set.total_len();
        while left > 0 {
            if gives_way() {
                return Err(Fault::Cancelled);
            }
            let chunk = (left as usize).min(scratch.stage.len());
            file.write(&scratch.stage[..chunk]).map_err(|_| Fault::Io)?;
            left -= chunk as u32;
        }

        let (primary, primary_offset) = set.slot(CoverSlot::PortraitSleep);
        let src_w = u32::from(primary.width);
        let src_h = u32::from(primary.height);

        let zip = OwnedZipEntry {
            compression_method: entry.method,
            compressed_size: entry.compressed_size,
            uncompressed_size: entry.uncompressed_size,
            local_header_offset: entry.local_header_offset,
        };
        let path_hash = entry.path_hash;
        let payload = entry_payload_at(archive, zip, scratch.name, &mut |name| {
            core::str::from_utf8(name)
                .is_ok_and(|name| proto::image::path::path_hash(name) == path_hash)
        })
        .map_err(zip_fault)?;

        let run_decode = |total_len: u32,
                          read: &mut ReadPiece<'_>,
                          scratch: &mut ImageScratch<'_>,
                          cover_scratch: &mut CoverScratch<'_>,
                          times: &mut DecodeTimes|
         -> Result<(), Fault> {
            let (cells, rest) = scratch
                .window
                .split_at_mut_checked(Ditherer::scratch_bytes(src_w))
                .ok_or(Fault::Content)?;
            let (packed, decoder_scratch) = rest
                .split_at_mut_checked(usize::from(primary.stride))
                .ok_or(Fault::Content)?;
            let mut max_sec_w = 0u16;
            for i in 1..COVER_SLOT_COUNT {
                if set.is_primary(i) {
                    max_sec_w = max_sec_w.max(set.records()[i].width);
                }
            }
            let row_h_bytes = if max_sec_w > 0 {
                3 + 4 * usize::from(max_sec_w)
            } else {
                0
            };
            let (row_h_raw, mut work_rest) = cover_scratch
                .work
                .split_at_mut_checked(row_h_bytes)
                .ok_or(Fault::Content)?;
            let row_h = if max_sec_w > 0 {
                CoverScaler::row_h_from_scratch(row_h_raw, max_sec_w).ok_or(Fault::Content)?
            } else {
                &mut []
            };
            let mut stages: [Option<&mut [u8]>; 3] = [
                Some(&mut *cover_scratch.stage1),
                Some(&mut *cover_scratch.stage2),
                Some(&mut *cover_scratch.stage3),
            ];
            let mut stage_idx = 0usize;
            let mut extras: [Option<SecondaryCoverSlot<'_, '_, D, T, ND, NF, NV>>; 3] =
                [None, None, None];
            for (slot_pos, slot) in CoverSlot::ALL[1..].iter().enumerate() {
                let i = slot.index();
                if !set.is_primary(i) {
                    continue;
                }
                let (rec, offset) = set.slot(*slot);
                let (scaler_buf, r1) = work_rest
                    .split_at_mut_checked(CoverScaler::scratch_bytes(rec.width))
                    .ok_or(Fault::Content)?;
                let (dither_buf, r2) = r1
                    .split_at_mut_checked(Ditherer::scratch_bytes(u32::from(rec.width)))
                    .ok_or(Fault::Content)?;
                let (luma_out, r3) = r2
                    .split_at_mut_checked(usize::from(rec.width))
                    .ok_or(Fault::Content)?;
                let (sec_packed, r4) = r3
                    .split_at_mut_checked(usize::from(rec.stride))
                    .ok_or(Fault::Content)?;
                work_rest = r4;
                let stage_buf = stages[stage_idx].take().ok_or(Fault::Content)?;
                stage_idx += 1;
                extras[slot_pos] = Some(SecondaryCoverSlot {
                    scaler: CoverScaler::new(
                        scaler_buf,
                        (primary.width, primary.height),
                        (rec.width, rec.height),
                    )
                    .ok_or(Fault::Content)?,
                    ditherer: Ditherer::new(dither_buf, u32::from(rec.width))
                        .map_err(|_| Fault::Content)?,
                    luma_out,
                    packed: sec_packed,
                    out: SeekStaged::new(&file, stage_buf, offset),
                    expected_rows: rec.height,
                    expected_bytes: rec.rows_len(),
                });
            }

            let mut sink = CoverPackSink {
                ditherer: Ditherer::new(cells, src_w).map_err(|_| Fault::Content)?,
                packed,
                out: SeekStaged::new(&file, &mut *scratch.stage, primary_offset),
                row_h,
                extras,
                gives_way,
                height: src_h,
                rows: 0,
                now_ms: self.now_ms,
                sink_ms: 0,
            };

            if entry.format == ImageFormat::Jpeg {
                let mut read_ms = 0u64;
                let total_started = (self.now_ms)();
                let decoded = decode_from_reader(
                    decoder_scratch,
                    &mut *scratch.input,
                    total_len,
                    (src_w, src_h),
                    &mut |at, buf| {
                        if gives_way() {
                            return Err(JpegError::Sink(SinkError::Cancelled));
                        }
                        let started = (self.now_ms)();
                        let res = read(at, buf);
                        read_ms += (self.now_ms)().saturating_sub(started);
                        res.map_err(fault_to_jpeg)
                    },
                    gives_way,
                    &mut sink,
                );
                let total_ms = (self.now_ms)().saturating_sub(total_started);
                times.read_ms = read_ms;
                times.feed_ms = total_ms.saturating_sub(read_ms);
                times.sink_ms = sink.sink_ms;
                let _ = decoded.map_err(jpeg_fault)?;
            } else {
                let mut decoder =
                    PngDecoder::new(decoder_scratch, src_w, src_h).map_err(png_fault)?;
                let inflate = &mut *scratch.inflate;
                let input = &mut *scratch.input;
                let mut fed = 0u32;
                while fed < total_len && !decoder.is_complete() {
                    let len = (total_len - fed).min(input.len() as u32) as usize;
                    let piece = &mut input[..len];
                    read(fed, piece)?;
                    for bytes in piece.chunks(FEED_BYTES) {
                        if gives_way() {
                            return Err(Fault::Cancelled);
                        }
                        decoder.feed(inflate, bytes, &mut sink).map_err(png_fault)?;
                        if decoder.is_complete() {
                            break;
                        }
                    }
                    fed += len as u32;
                }
                decoder.finish(inflate, &mut sink).map_err(png_fault)?;
            }

            if sink.rows != src_h {
                return Err(Fault::Content);
            }
            sink.out.flush().map_err(|_| Fault::Io)?;
            if sink.out.written != primary.rows_len() {
                return Err(Fault::Content);
            }
            for extra in sink.extras.iter_mut().flatten() {
                extra.out.flush().map_err(|_| Fault::Io)?;
                if extra.scaler.emitted_rows() != extra.expected_rows
                    || extra.out.written != extra.expected_bytes
                {
                    return Err(Fault::Content);
                }
            }
            Ok(())
        };

        match entry.method {
            0 => {
                let mut read = |at, buf: &mut [u8]| {
                    read_payload_at(archive, payload + at, buf).map_err(zip_fault)
                };
                run_decode(
                    entry.compressed_size,
                    &mut read,
                    scratch,
                    cover_scratch,
                    times,
                )?;
            }
            8 => {
                if entry.uncompressed_size > DEFLATED_MAX_BYTES {
                    return Err(Fault::Content);
                }
                let started = (self.now_ms)();
                let spooled = spool(archive, zip, payload, self.dir, scratch, gives_way);
                times.spool_ms = (self.now_ms)().saturating_sub(started);
                let decoded = spooled.and_then(|(spool_file, len)| {
                    let mut read = |at, buf: &mut [u8]| read_spool(&spool_file, at, buf);
                    run_decode(len, &mut read, scratch, cover_scratch, times)
                });
                let _ = upload_store::remove_file_reclaiming_clusters(self.dir, SPOOL_FILE);
                decoded?;
            }
            _ => return Err(Fault::Content),
        }

        file.seek_from_start(0).map_err(|_| Fault::Io)?;
        file.write(&set.encode_header(source))
            .map_err(|_| Fault::Io)?;
        file.flush().map_err(|_| Fault::Io)
    }

    fn mark_no_cover(&self, source: (u32, u32)) -> CoverOutcome {
        if crate::cover::mark_no_cover(self.dir, source) {
            CoverOutcome::NoCover
        } else {
            CoverOutcome::Retry
        }
    }

    /// Decodes one image at `size` into the pack and records the outcome in
    /// its entry, logging a `bench: image_decode` line.
    fn decode(
        &mut self,
        slot: u16,
        mut entry: ImageEntry,
        size: (u16, u16),
        scratch: &mut ImageScratch<'_>,
        gives_way: &dyn Fn() -> bool,
    ) -> DecodeOutcome {
        let started = (self.now_ms)();
        let mut times = DecodeTimes::default();
        let written = self.write_record(&entry, size, scratch, gives_way, &mut times);
        let state = match written {
            Ok((offset, status)) => Some(DecodeState {
                status,
                pack_offset: offset,
            }),
            Err(Fault::Content) => Some(DecodeState {
                status: DecodeStatus::Failed,
                pack_offset: 0,
            }),
            Err(Fault::Cancelled | Fault::Io) => None,
        };
        let outcome = match (written, state) {
            (Err(Fault::Cancelled), _) => DecodeOutcome::Cancelled,
            (_, None) => DecodeOutcome::Retry,
            (_, Some(state)) => {
                entry.set_decode(self.portrait, state);
                // Nothing left to want here; layout in the other
                // orientation marks it again.
                entry.wanted = false;
                match self.images.write_state(slot, &entry) {
                    Ok(()) if state.status.is_decoded() => DecodeOutcome::Decoded,
                    Ok(()) => DecodeOutcome::Failed,
                    Err(CardFault) => DecodeOutcome::Retry,
                }
            }
        };
        if outcome == DecodeOutcome::Retry {
            // Reopen the pack at its end next time rather than trust where
            // a failed write left it.
            self.pack = None;
        }
        self.stats.note(outcome);
        bench_log!(
            "bench: image_decode slot={} src_bytes={} out={}x{} ms={} spool_ms={} read_ms={} feed_ms={} sink_ms={} outcome={}",
            slot,
            entry.compressed_size,
            size.0,
            size.1,
            (self.now_ms)().saturating_sub(started),
            times.spool_ms,
            times.read_ms,
            times.feed_ms,
            times.sink_ms,
            outcome.label()
        );
        outcome
    }

    /// Appends the image's record to the pack and returns its offset, once
    /// every row and the pack's length are on the card.
    #[inline(never)]
    fn write_record(
        &mut self,
        entry: &ImageEntry,
        (width, height): (u16, u16),
        scratch: &mut ImageScratch<'_>,
        gives_way: &dyn Fn() -> bool,
        times: &mut DecodeTimes,
    ) -> Result<(u32, DecodeStatus), Fault> {
        let record = PackRecord::new(entry.path_hash, width, height).ok_or(Fault::Content)?;
        if self.pack.is_none() {
            self.pack = self
                .dir
                .open_file_in_dir(pack_file(self.portrait), Mode::ReadWriteCreateOrAppend)
                .ok();
        }
        let pack_len = self.pack.as_ref().ok_or(Fault::Io)?.length();
        let fits = pack_len
            .checked_add(record.record_len())
            .is_some_and(|end| end <= self.pack_cap);
        if !fits {
            self.start_pack_afresh(record.record_len(), scratch)?;
        }
        if self.archive.is_none() {
            self.archive = (self.open_archive)();
        }
        let (Some(archive), Some(pack)) = (self.archive.as_mut(), self.pack.as_ref()) else {
            return Err(Fault::Io);
        };
        let offset = pack.length();
        pack.seek_from_end(0).map_err(|_| Fault::Io)?;
        let status = decode_entry(
            archive,
            self.dir,
            self.now_ms,
            entry,
            record,
            pack,
            scratch,
            gives_way,
            times,
        )?;
        // The index may point at the record only once the pack's directory
        // entry covers it.
        pack.flush().map_err(|_| Fault::Io)?;
        Ok((offset, status))
    }

    /// The pack cannot take a record of `needed` bytes. Records are only
    /// ever appended, so a pack fills with the orphan tails cancelled
    /// decodes leave as well as with the records images use. When those
    /// records and this one would fill no more than half of it, the rest is
    /// orphans: every decode in this orientation is forgotten (one index
    /// write each), the pack is deleted, and a new one begun, so the images
    /// decode again as they are needed. Otherwise the book's images do not
    /// fit a pack, and this one fails. Uses the window to read the index.
    fn start_pack_afresh(
        &mut self,
        needed: u32,
        scratch: &mut ImageScratch<'_>,
    ) -> Result<(), Fault> {
        let live = self
            .images
            .live_pack_bytes(self.portrait, scratch.window)
            .map_err(|_| Fault::Io)?;
        if live.saturating_add(needed) > self.pack_cap / 2 {
            return Err(Fault::Content);
        }
        // Nothing may point into the pack once it is gone, so the index
        // forgets first; a cut in between leaves orphans, as a cancel does.
        self.images
            .forget_decodes(self.portrait, scratch.window)
            .map_err(|_| Fault::Io)?;
        self.stats.pack_restarted = true;
        self.pack = None;
        let name = pack_file(self.portrait);
        let _ = upload_store::remove_file_reclaiming_clusters(self.dir, name);
        self.pack = self
            .dir
            .open_file_in_dir(name, Mode::ReadWriteCreateOrTruncate)
            .ok();
        slog!("images: pack started afresh; {} bytes were in use", live);
        self.pack.as_ref().map(|_| ()).ok_or(Fault::Io)
    }
}

/// Decodes the image `entry` names out of `archive` into `record`'s header
/// and rows, written to `out` from where it stands. A deflated image goes
/// through the spool in `dir`.
#[expect(clippy::too_many_arguments)] // Archive, cache dir, clock, entry, record, output file, scratch, stop check, and timing counters.
fn decode_entry<R, D, T, const ND: usize, const NF: usize, const NV: usize>(
    archive: &mut R,
    dir: &Directory<'_, D, T, ND, NF, NV>,
    now_ms: fn() -> u64,
    entry: &ImageEntry,
    record: PackRecord,
    pack: &File<'_, D, T, ND, NF, NV>,
    scratch: &mut ImageScratch<'_>,
    gives_way: &dyn Fn() -> bool,
    times: &mut DecodeTimes,
) -> Result<DecodeStatus, Fault>
where
    R: ReadAt,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let zip = OwnedZipEntry {
        compression_method: entry.method,
        compressed_size: entry.compressed_size,
        uncompressed_size: entry.uncompressed_size,
        local_header_offset: entry.local_header_offset,
    };
    let path_hash = entry.path_hash;
    let payload = entry_payload_at(archive, zip, scratch.name, &mut |name| {
        core::str::from_utf8(name)
            .is_ok_and(|name| proto::image::path::path_hash(name) == path_hash)
    })
    .map_err(zip_fault)?;
    let status = match entry.method {
        0 => {
            let read = &mut |at, buf: &mut [u8]| {
                read_payload_at(archive, payload + at, buf).map_err(zip_fault)
            };
            if entry.format == ImageFormat::Jpeg {
                decode_jpeg_reader(
                    record,
                    entry.compressed_size,
                    read,
                    pack,
                    scratch,
                    gives_way,
                    (now_ms, times),
                )?
            } else {
                decode_stream(
                    record,
                    entry.compressed_size,
                    read,
                    pack,
                    scratch,
                    gives_way,
                )?;
                DecodeStatus::Decoded
            }
        }
        8 => {
            if entry.uncompressed_size > DEFLATED_MAX_BYTES {
                return Err(Fault::Content);
            }
            let started = now_ms();
            let spooled = spool(archive, zip, payload, dir, scratch, gives_way);
            times.spool_ms = now_ms().saturating_sub(started);
            let decoded = spooled.and_then(|(spool, len)| {
                let read = &mut |at, buf: &mut [u8]| read_spool(&spool, at, buf);
                if entry.format == ImageFormat::Jpeg {
                    decode_jpeg_reader(record, len, read, pack, scratch, gives_way, (now_ms, times))
                } else {
                    decode_stream(record, len, read, pack, scratch, gives_way)?;
                    Ok(DecodeStatus::Decoded)
                }
            });
            // The spool's handle is closed by now: delete it.
            let _ = upload_store::remove_file_reclaiming_clusters(dir, SPOOL_FILE);
            decoded?
        }
        _ => return Err(Fault::Content),
    };
    Ok(status)
}

/// Inflates a deflated image to the spool, through `scratch.input` and the
/// inflater's ring, capped at its declared size (and [`DEFLATED_MAX_BYTES`]).
/// Returns the spool, rewound, and its length.
#[inline(never)]
fn spool<'d, R, D, T, const ND: usize, const NF: usize, const NV: usize>(
    archive: &mut R,
    zip: OwnedZipEntry,
    payload: u32,
    dir: &'d Directory<'d, D, T, ND, NF, NV>,
    scratch: &mut ImageScratch<'_>,
    gives_way: &dyn Fn() -> bool,
) -> Result<(File<'d, D, T, ND, NF, NV>, u32), Fault>
where
    R: ReadAt,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let declared = zip.uncompressed_size;
    if declared > DEFLATED_MAX_BYTES {
        return Err(Fault::Content);
    }
    let file = dir
        .open_file_in_dir(SPOOL_FILE, Mode::ReadWriteCreateOrTruncate)
        .map_err(|_| Fault::Io)?;
    let mut written = 0u32;
    let stop = Cell::new(None);
    let inflated = inflate_to_sink(
        // Asked before every piece of input, so a stream that never fills
        // the output (empty stored blocks, say) still gives way.
        &mut |at, buf| {
            if gives_way() {
                stop.set(Some(Fault::Cancelled));
                return Err(ZipError::OutputTooSmall);
            }
            read_payload_at(archive, payload + at, buf)
        },
        zip.compressed_size,
        scratch.input,
        scratch.window.len(),
        scratch.inflate,
        &mut |chunk| {
            let fault = if gives_way() {
                Some(Fault::Cancelled)
            } else if chunk.len() as u32 > declared - written {
                // More than the entry says it holds: damage.
                Some(Fault::Content)
            } else if file.write(chunk).is_err() {
                Some(Fault::Io)
            } else {
                None
            };
            if let Some(fault) = fault {
                stop.set(Some(fault));
                return Err(ZipError::OutputTooSmall);
            }
            written += chunk.len() as u32;
            Ok(())
        },
    );
    if let Some(fault) = stop.get() {
        return Err(fault);
    }
    inflated.map_err(zip_fault)?;
    file.seek_from_start(0).map_err(|_| Fault::Io)?;
    Ok((file, written))
}

fn read_spool<D, T, const ND: usize, const NF: usize, const NV: usize>(
    spool: &File<'_, D, T, ND, NF, NV>,
    at: u32,
    buf: &mut [u8],
) -> Result<(), Fault>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if spool.offset() != at {
        spool.seek_from_start(at).map_err(|_| Fault::Io)?;
    }
    read_exact_file(spool, buf).map_err(|_| Fault::Io)
}

/// Fills a buffer with the image's bytes from an offset into it.
type ReadPiece<'a> = dyn FnMut(u32, &mut [u8]) -> Result<(), Fault> + 'a;

/// Decodes `total` bytes of PNG, read a piece at a time through `read`,
/// into `record`'s rows, appended to the pack after its header.
#[inline(never)]
fn decode_stream<D, T, const ND: usize, const NF: usize, const NV: usize>(
    record: PackRecord,
    total: u32,
    read: &mut ReadPiece<'_>,
    pack: &File<'_, D, T, ND, NF, NV>,
    scratch: &mut ImageScratch<'_>,
    gives_way: &dyn Fn() -> bool,
) -> Result<(), Fault>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let width = u32::from(record.width);
    let (cells, rest) = scratch
        .window
        .split_at_mut_checked(Ditherer::scratch_bytes(width))
        .ok_or(Fault::Content)?;
    let (packed, decoder_scratch) = rest
        .split_at_mut_checked(usize::from(record.stride))
        .ok_or(Fault::Content)?;
    let mut sink = PackSink {
        ditherer: Ditherer::new(cells, width).map_err(|_| Fault::Content)?,
        packed,
        out: Staged {
            pack,
            buf: &mut *scratch.stage,
            len: 0,
        },
        gives_way,
        rows: 0,
    };
    let mut decoder =
        PngDecoder::new(decoder_scratch, width, u32::from(record.height)).map_err(png_fault)?;
    sink.out.push(&record.encode()).map_err(|_| Fault::Io)?;
    let inflate = &mut *scratch.inflate;
    let input = &mut *scratch.input;
    let mut fed = 0u32;
    while fed < total && !decoder.is_complete() {
        let len = (total - fed).min(input.len() as u32) as usize;
        let piece = &mut input[..len];
        read(fed, piece)?;
        for bytes in piece.chunks(FEED_BYTES) {
            if gives_way() {
                return Err(Fault::Cancelled);
            }
            decoder.feed(inflate, bytes, &mut sink).map_err(png_fault)?;
            if decoder.is_complete() {
                break;
            }
        }
        fed += len as u32;
    }
    decoder.finish(inflate, &mut sink).map_err(png_fault)?;
    if sink.rows != u32::from(record.height) {
        return Err(Fault::Content);
    }
    sink.out.flush().map_err(|_| Fault::Io)
}

fn fault_to_jpeg(fault: Fault) -> JpegError {
    match fault {
        Fault::Cancelled => JpegError::Sink(SinkError::Cancelled),
        Fault::Io => JpegError::Sink(SinkError::Io),
        Fault::Content => JpegError::Corrupt,
    }
}

/// Decodes a JPEG in high-quality mode from a random-access byte source
/// (stored ZIP payload or inflated spool file), reconstructing multi-scan
/// progressive (`SOF2`) AC coefficients when scratch holds the scan tables.
#[inline(never)]
fn decode_jpeg_reader<D, T, const ND: usize, const NF: usize, const NV: usize>(
    record: PackRecord,
    total_len: u32,
    read: &mut impl FnMut(u32, &mut [u8]) -> Result<(), Fault>,
    pack: &File<'_, D, T, ND, NF, NV>,
    scratch: &mut ImageScratch<'_>,
    gives_way: &dyn Fn() -> bool,
    (now_ms, times): (fn() -> u64, &mut DecodeTimes),
) -> Result<DecodeStatus, Fault>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let width = u32::from(record.width);
    let height = u32::from(record.height);
    let (cells, rest) = scratch
        .window
        .split_at_mut_checked(Ditherer::scratch_bytes(width))
        .ok_or(Fault::Content)?;
    let (packed, decoder_scratch) = rest
        .split_at_mut_checked(usize::from(record.stride))
        .ok_or(Fault::Content)?;
    let mut sink = JpegPackSink {
        sink: PackSink {
            ditherer: Ditherer::new(cells, width).map_err(|_| Fault::Content)?,
            packed,
            out: Staged {
                pack,
                buf: &mut *scratch.stage,
                len: 0,
            },
            gives_way,
            rows: 0,
        },
        height,
        now_ms,
        sink_ms: 0,
    };
    sink.sink
        .out
        .push(&record.encode())
        .map_err(|_| Fault::Io)?;
    let mut read_ms = 0u64;
    let total_started = now_ms();
    let decoded = decode_from_reader(
        decoder_scratch,
        &mut *scratch.input,
        total_len,
        (width, height),
        &mut |at, buf| {
            if gives_way() {
                return Err(JpegError::Sink(SinkError::Cancelled));
            }
            let started = now_ms();
            let res = read(at, buf);
            read_ms += now_ms().saturating_sub(started);
            res.map_err(fault_to_jpeg)
        },
        gives_way,
        &mut sink,
    );
    let total_ms = now_ms().saturating_sub(total_started);
    times.read_ms = read_ms;
    times.feed_ms = total_ms.saturating_sub(read_ms);
    times.sink_ms = sink.sink_ms;
    let quality = decoded.map_err(jpeg_fault)?;
    if sink.sink.rows != height {
        return Err(Fault::Content);
    }
    sink.sink.out.flush().map_err(|_| Fault::Io)?;
    Ok(match quality {
        JpegDecodeQuality::Full => DecodeStatus::Decoded,
        JpegDecodeQuality::DcOnly => DecodeStatus::DecodedFast,
    })
}

/// Pack writes gathered into whole runs of the write buffer.
struct Staged<'a, 'f, D, T, const ND: usize, const NF: usize, const NV: usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    pack: &'f File<'f, D, T, ND, NF, NV>,
    buf: &'a mut [u8],
    len: usize,
}

impl<D, T, const ND: usize, const NF: usize, const NV: usize> Staged<'_, '_, D, T, ND, NF, NV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn push(&mut self, bytes: &[u8]) -> Result<(), ()> {
        if bytes.len() > self.buf.len() - self.len {
            self.flush()?;
        }
        match self.buf.get_mut(self.len..self.len + bytes.len()) {
            Some(room) => {
                room.copy_from_slice(bytes);
                self.len += bytes.len();
                Ok(())
            }
            None => self.pack.write(bytes).map_err(|_| ()),
        }
    }

    fn flush(&mut self) -> Result<(), ()> {
        let len = core::mem::take(&mut self.len);
        if len == 0 {
            return Ok(());
        }
        self.pack.write(&self.buf[..len]).map_err(|_| ())
    }
}

/// Where one decode's time went, in milliseconds, for its bench line.
#[derive(Default)]
struct DecodeTimes {
    /// Inflating a deflated PNG to the spool.
    spool_ms: u64,
    /// JPEG: reading the file from the card, running the decoder (the
    /// sink's rows inside it), and the sink alone (dither and pack writes).
    read_ms: u64,
    feed_ms: u64,
    sink_ms: u64,
}

/// Dithers each gray row the decoder hands over and stages it for the
/// pack, giving way to a press between rows.
struct PackSink<'a, 'f, D, T, const ND: usize, const NF: usize, const NV: usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    ditherer: Ditherer<'a>,
    packed: &'a mut [u8],
    out: Staged<'a, 'f, D, T, ND, NF, NV>,
    gives_way: &'a dyn Fn() -> bool,
    rows: u32,
}

impl<D, T, const ND: usize, const NF: usize, const NV: usize> PackSink<'_, '_, D, T, ND, NF, NV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    #[inline(always)]
    fn take_row(&mut self, luma: &[u8]) -> Result<(), SinkError> {
        if (self.gives_way)() {
            return Err(SinkError::Cancelled);
        }
        // The decoder hands over exactly the width it was built for, which
        // the ditherer was too, so this cannot fail; were it to, nothing is
        // recorded and the image is tried again.
        self.ditherer
            .row(luma, self.packed)
            .map_err(|_| SinkError::Io)?;
        self.out.push(self.packed).map_err(|_| SinkError::Io)?;
        self.rows += 1;
        Ok(())
    }
}

impl<D, T, const ND: usize, const NF: usize, const NV: usize> LumaSink
    for PackSink<'_, '_, D, T, ND, NF, NV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn row(&mut self, _y: u32, luma: &[u8]) -> Result<(), SinkError> {
        self.take_row(luma)
    }
}

/// The JPEG decoder's [`PackSink`], which also drops a row past the
/// record's height (counted, so the decode then fails as content, as one
/// with too few rows does). A sink of its own, so that each decoder's
/// `row` has a single caller and LTO keeps inlining it into that decoder's
/// row loop; one shared `row` went out of line and added a frame to the
/// PNG path.
struct JpegPackSink<'a, 'f, D, T, const ND: usize, const NF: usize, const NV: usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    sink: PackSink<'a, 'f, D, T, ND, NF, NV>,
    height: u32,
    /// Time spent dithering and writing rows, for the bench line.
    now_ms: fn() -> u64,
    sink_ms: u64,
}

impl<D, T, const ND: usize, const NF: usize, const NV: usize> LumaSink
    for JpegPackSink<'_, '_, D, T, ND, NF, NV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn row(&mut self, _y: u32, luma: &[u8]) -> Result<(), SinkError> {
        if self.sink.rows >= self.height {
            self.sink.rows += 1;
            return Ok(());
        }
        let started = (self.now_ms)();
        let taken = self.sink.take_row(luma);
        self.sink_ms += (self.now_ms)().saturating_sub(started);
        taken
    }
}

/// Write buffer targeting a fixed offset range inside a pre-extended file.
struct SeekStaged<'a, 'f, D, T, const ND: usize, const NF: usize, const NV: usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    file: &'f File<'f, D, T, ND, NF, NV>,
    buf: &'a mut [u8],
    len: usize,
    file_pos: u32,
    written: u32,
}

impl<'a, 'f, D, T, const ND: usize, const NF: usize, const NV: usize>
    SeekStaged<'a, 'f, D, T, ND, NF, NV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn new(file: &'f File<'f, D, T, ND, NF, NV>, buf: &'a mut [u8], start_offset: u32) -> Self {
        Self {
            file,
            buf,
            len: 0,
            file_pos: start_offset,
            written: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), ()> {
        if bytes.len() > self.buf.len() - self.len {
            self.flush()?;
        }
        match self.buf.get_mut(self.len..self.len + bytes.len()) {
            Some(room) => {
                room.copy_from_slice(bytes);
                self.len += bytes.len();
                Ok(())
            }
            None => {
                self.file.seek_from_start(self.file_pos).map_err(|_| ())?;
                self.file.write(bytes).map_err(|_| ())?;
                let n = bytes.len() as u32;
                self.file_pos = self.file_pos.checked_add(n).ok_or(())?;
                self.written = self.written.checked_add(n).ok_or(())?;
                Ok(())
            }
        }
    }

    fn flush(&mut self) -> Result<(), ()> {
        let len = core::mem::take(&mut self.len);
        if len == 0 {
            return Ok(());
        }
        self.file.seek_from_start(self.file_pos).map_err(|_| ())?;
        self.file.write(&self.buf[..len]).map_err(|_| ())?;
        let n = len as u32;
        self.file_pos = self.file_pos.checked_add(n).ok_or(())?;
        self.written = self.written.checked_add(n).ok_or(())?;
        Ok(())
    }
}

/// One distinct secondary cover slot fed by [`CoverPackSink`].
struct SecondaryCoverSlot<'a, 'f, D, T, const ND: usize, const NF: usize, const NV: usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    scaler: CoverScaler<'a>,
    ditherer: Ditherer<'a>,
    luma_out: &'a mut [u8],
    packed: &'a mut [u8],
    out: SeekStaged<'a, 'f, D, T, ND, NF, NV>,
    expected_rows: u16,
    expected_bytes: u32,
}

/// Multi-slot sink for a single cover decode pass: dithers the primary slot
/// directly and downscales+dithers up to three distinct secondary slots into
/// their pre-extended offsets inside `COVER.BIN`.
struct CoverPackSink<'a, 'f, D, T, const ND: usize, const NF: usize, const NV: usize>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    ditherer: Ditherer<'a>,
    packed: &'a mut [u8],
    out: SeekStaged<'a, 'f, D, T, ND, NF, NV>,
    row_h: &'a mut [u32],
    extras: [Option<SecondaryCoverSlot<'a, 'f, D, T, ND, NF, NV>>; 3],
    gives_way: &'a dyn Fn() -> bool,
    height: u32,
    rows: u32,
    now_ms: fn() -> u64,
    sink_ms: u64,
}

impl<D, T, const ND: usize, const NF: usize, const NV: usize> LumaSink
    for CoverPackSink<'_, '_, D, T, ND, NF, NV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn row(&mut self, _y: u32, luma: &[u8]) -> Result<(), SinkError> {
        if self.rows >= self.height {
            self.rows += 1;
            return Ok(());
        }
        let started = (self.now_ms)();
        if (self.gives_way)() {
            return Err(SinkError::Cancelled);
        }
        self.ditherer
            .row(luma, self.packed)
            .map_err(|_| SinkError::Io)?;
        self.out.push(self.packed).map_err(|_| SinkError::Io)?;
        for extra in self.extras.iter_mut().flatten() {
            let dst_w = usize::from(extra.scaler.dst_width());
            let row_h = &mut self.row_h[..dst_w];
            let luma_out = &mut extra.luma_out[..dst_w];
            let ditherer = &mut extra.ditherer;
            let packed = &mut *extra.packed;
            let out = &mut extra.out;
            extra.scaler.push_row(luma, row_h, luma_out, |scaled| {
                ditherer.row(scaled, packed).map_err(|_| SinkError::Io)?;
                out.push(packed).map_err(|_| SinkError::Io)
            })?;
        }
        self.rows += 1;
        self.sink_ms += (self.now_ms)().saturating_sub(started);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_runs_ahead_then_back_then_the_page_itself() {
        let pages: heapless::Vec<u32, 8> = window_pages(10).collect();
        assert_eq!(pages.as_slice(), [11, 12, 13, 9, 10]);
        let pages: heapless::Vec<u32, 8> = window_pages(0).collect();
        assert_eq!(pages.as_slice(), [1, 2, 3, 0]);
        let pages: heapless::Vec<u32, 8> = window_pages(u32::MAX - 1).collect();
        assert_eq!(pages.as_slice(), [u32::MAX, u32::MAX - 2, u32::MAX - 1]);
    }

    #[test]
    fn reading_distance_runs_forward_then_round_from_the_start() {
        let reader = ImagePlace { spine: 5, order: 2 };
        let at = |spine, order| Some(ImagePlace { spine, order });
        assert_eq!(reading_distance(at(5, 2), reader), 0);
        assert_eq!(reading_distance(at(5, 3), reader), 1);
        assert_eq!(reading_distance(at(6, 0), reader), 0x1_0000 - 2);
        assert!(reading_distance(at(4, 9), reader) > reading_distance(at(9, 0), reader));
        assert_eq!(reading_distance(None, reader), u32::MAX);
    }

    #[test]
    fn the_nearest_keeps_the_closest_slots_in_order() {
        let mut buf = [0u8; 3 * NEAREST_RECORD_BYTES + 5];
        let mut nearest = Nearest::new(&mut buf);
        assert!(nearest.is_empty());
        for (slot, distance) in [(1u16, 50u32), (2, 10), (3, 40), (4, 20), (5, 60), (6, 5)] {
            nearest.offer(slot, distance);
        }
        let slots: heapless::Vec<u16, 8> = nearest.into_slots().collect();
        assert_eq!(slots.as_slice(), [6, 2, 4]);
    }

    #[test]
    fn page_image_lists_hold_their_sizes_and_fill_up() {
        let mut buf = [0u8; 2 * PAGE_IMAGE_BYTES];
        let mut list = PageImages::new(&mut buf);
        assert!(list.is_empty());
        assert!(list.push(PageImage {
            slot: 7,
            drawn: Some((17, 12))
        }));
        assert!(list.push(PageImage {
            slot: 8,
            drawn: None
        }));
        assert!(!list.push(PageImage {
            slot: 9,
            drawn: None
        }));
        assert_eq!(list.len(), 2);
        assert_eq!(
            list.get(0),
            Some(PageImage {
                slot: 7,
                drawn: Some((17, 12))
            })
        );
        assert_eq!(
            list.get(1),
            Some(PageImage {
                slot: 8,
                drawn: None
            })
        );
        assert_eq!(list.get(2), None);
    }

    #[test]
    fn outcomes_have_their_names() {
        assert_eq!(DecodeOutcome::Decoded.label(), "decoded");
        assert_eq!(DecodeOutcome::Cancelled.label(), "cancelled");
        assert_eq!(DecodeOutcome::Failed.label(), "failed");
        assert_eq!(DecodeOutcome::Retry.label(), "retry");
    }
}
