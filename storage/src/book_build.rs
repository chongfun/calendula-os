use crate::card::Card;
use crate::custom_font::MetricCache;
use crate::line_window::{End, LineWindow, Measure, Span, LINE_WINDOW_BYTES};
use display::font::{fixed_ceil, fixed_round, FontFamily, FontStyle, TypeSettings};
use embassy_time::Instant;
use embedded_sdmmc::{Block, Directory, File, Mode, TimeSource};
use heapless::String;
use proto::anchor::decode_progression;
use proto::book::BookId;
use proto::cache::{BookV2SectionRecord, ContentImageKind, CONTENT_HEADER_BYTES};
use proto::epub::{
    parse_opf_streamed, strip_fragment, CssRules, CssTableState, Epub3NavStreamParser, EpubTocSink,
    EpubZipOps, NcxStreamParser, OwnedZipEntry, ReadAt, StreamingXmlTokenizer, TocError,
    XhtmlBlockSink, XhtmlBlockStreamParser, XhtmlError, ZipInflateScratch, ZipStream,
    MAX_ENTRY_NAME_BYTES, MAX_STYLESHEET_BYTES, MAX_STYLESHEET_LINKS,
};
use proto::hyphen::{word_breaks, Hyphenation, WordBreak, MAX_WORD_BREAKS};
use proto::image::paragraph::ImageParagraphSink;
use proto::image::token::{
    decode_content_image_token, decode_content_inline_token, encode_image_token,
    encode_inline_image_token, inline_pieces, ContentImage, InlineImageToken, InlinePiece,
    INLINE_IMAGE_TOKEN_BYTES,
};
use proto::library_path::{BookRoot, LibraryPath};
use proto::nvm::AppStateRecord;
use proto::text::{TextAlign, TextMode, TextRole};
use reader_cache::files;
use reader_cache::files::{BookIndexLoadResult, CacheLoadResult};
use reader_cache::layout;
use reader_cache::publish;
use reader_cache::store::{
    BookLoadStatus, FontPackEntry, ReaderFault, ReaderStore, MAX_FONT_PACKS, MAX_READER_BLOCK_TEXT,
};
use reader_cache::{
    READER_COMPRESSED_SCRATCH, READER_CONTAINER_SCRATCH, READER_HEADER_SCRATCH, READER_OPF_SCRATCH,
    READER_TAIL_SCRATCH, READER_XHTML_SCRATCH,
};
use ui::reading::{
    body_font, justify_extra, justify_gap_count, justify_inline_extra, word_space_width,
    worth_hyphenating, InkPiece, StyledInkCursor, MAX_HYPHEN_RUN, READER_WRAP_SAFETY,
};

/// Per-call clamp on `read_at`. The FAT layer transfers single 512-byte
/// blocks either way, so this only bounds how much one embedded-sdmmc call
/// copies; matching the compressed scratch keeps an 8 KB inflate fetch to
/// one seek + one read call instead of four.
const EPUB_READ_AT_CHUNK_BYTES: usize = 8192;
const EPUB_OPEN_READ_OP_LIMIT: u32 = 65_536;
const EPUB_OPEN_READ_BYTE_LIMIT: u32 = 64 * 1024 * 1024;
const EPUB_STYLESHEET_READ_OP_LIMIT: u32 = 2_048;
const EPUB_STYLESHEET_READ_BYTE_LIMIT: u32 = 2 * 1024 * 1024;

/// How long one background build step may hold the display task before it
/// hands back to renders and page turns.
///
/// The budget is only checked at spine boundaries, so a step always runs at
/// least one spine item and a long chapter overshoots — on the measured 11.7 MB
/// book (100 sections in ~64 s) one item is already ~640 ms, so this value
/// mostly decides whether short items get batched. Lowering it does not make
/// page turns arbitrarily snappy; it just makes each step re-pay the card
/// session, zip index, and OPF parse more often.
const BACKGROUND_SLICE_MS: u64 = 400;

/// Everything a suspended progressive build needs to pick the spine walk back
/// up, minus the section records themselves — those stay in the store's table
/// (`library.book_sections`), built in place.
///
/// RAM: 32 bytes inside the `EPUB_SCRATCH` static (`.bss`), not on any stack.
/// The layout and font fields, which tell a walk which stored pagination it
/// is building, cost eight of them.
///
/// `PartialEq` is load-bearing, not derived for convenience: comparing the
/// value before and after an open is how [`build_or_load_book_cache`] tells a
/// walk that survived from one that was replaced.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BookBuildResume {
    /// Catalog row the build is walking. Re-resolved (and re-checked against
    /// `source_identity`) at every step: a rescan between steps can move a
    /// different book under the same row.
    index: u16,
    source_identity: (u32, u32),
    /// First spine item the next step must build. Always a boundary: the
    /// walk cannot suspend inside an item.
    next_spine: u16,
    section_count: u16,
    total_pages: u32,
    book_partial: bool,
    /// Decided once, from the TOC the first step parsed. A continuation never
    /// re-reads the TOC, so it cannot re-derive this.
    generate_toc_from_headings: bool,
    /// Whether CONT.BIN is still being captured, and how many spine groups it
    /// holds. Once false it stays false for the rest of the build.
    content_ok: bool,
    content_spine_count: u16,
    /// Sections already written into the on-disk index. The walk's own frontier
    /// runs ahead of this between publishes; see `publish::INDEX_PUBLISH_SECTIONS`.
    published_sections: u16,
    /// Whether an SD-font kerning table failed to read during an earlier step
    /// of this walk.
    kerning_degraded: bool,
    /// The layout this walk is paginating for.
    ///
    /// Part of what makes a resume ours, now that a book can hold a stored
    /// pagination per layout. Without it, a walk suspended while building one
    /// layout would be resumed by a step whose writers derive another, and the
    /// second copy would be overwritten a section at a time by the first.
    layout: u8,
    /// The font pack the walk measures with, as [`resume_font`] folds it.
    /// Two packs give one `layout`, and their pages break in other places.
    font: u16,
}

/// The font pack the store's layout is set in, folded to two bytes for a
/// [`BookBuildResume`]. Zero under the built-in families.
fn resume_font(library: &ReaderStore) -> u16 {
    let identity = library.custom_font_identity();
    (identity ^ (identity >> 16) ^ (identity >> 32) ^ (identity >> 48)) as u16
}

// The size the doc above quotes, checked rather than remembered: this rides in
// a static beside the EPUB scratch, and the budget there is the reason the
// number is written down at all.
const _: () = assert!(core::mem::size_of::<BookBuildResume>() == 32);

impl BookBuildResume {
    /// Whether this suspended walk is the one building the book that is *now*
    /// at catalog row `index`.
    ///
    /// The row alone is not the book. A rescan reorders rows, so a walk
    /// suspended on row 7 can find a different title there next time — and the
    /// row number matching is exactly what would license that title's own
    /// half-built index as "someone is still working on it". Nothing would be:
    /// the real walk belongs to a book that has moved, and it abandons itself
    /// the moment it checks. The reader is then left on a frontier no builder
    /// will ever raise, which is the trap `partial_index_is_usable` exists to
    /// prevent.
    ///
    /// Every predicate that decides whether a resume is still ours goes through
    /// here, so the fast path and the outcome check cannot drift apart.
    fn belongs_to(&self, index: usize, source_identity: (u32, u32), library: &ReaderStore) -> bool {
        self.index as usize == index
            && self.source_identity == source_identity
            && self.layout == library.layout_key()
            && self.font == resume_font(library)
    }
}

pub struct ReaderCacheScratch<'a> {
    pub(crate) tail: &'a mut [u8; READER_TAIL_SCRATCH],
    pub(crate) header: &'a mut [u8; READER_HEADER_SCRATCH],
    pub(crate) name: &'a mut [u8; MAX_ENTRY_NAME_BYTES],
    pub(crate) compressed: &'a mut [u8; READER_COMPRESSED_SCRATCH],
    pub(crate) container: &'a mut [u8; READER_CONTAINER_SCRATCH],
    pub(crate) opf: &'a mut [u8; READER_OPF_SCRATCH],
    pub(crate) xhtml: &'a mut [u8; READER_XHTML_SCRATCH],
    /// Borrowed, not embedded, and that is load-bearing. `ZipInflateScratch` is
    /// now ~32 KiB (primarily the 32 KB LZ77 window), while its ~10.5 KiB
    /// `DecompressorOxide` decoder is stored in a separate static cell.
    /// Historically, when the scratch held the decoder by value, the combined
    /// struct was 43,280 bytes. Embedding it by value made `ReaderCacheScratch`
    /// 43,340 bytes, and `ZipInflateScratch::new()` returned by value — so
    /// initialising the static depended entirely on LLVM forwarding the `sret`
    /// slot into `.bss` instead of building a copy on the stack. It did, until
    /// a 28-byte field pushed the struct past whatever threshold that decision
    /// hangs on; the copy reappeared, `ensure_epub_scratch` allocated 53,744 bytes
    /// on a 42,136-byte stack, and the overflow wrote through `.bss` into esp-hal's
    /// clock singleton. The next `Clocks::get()` unwrapped a `None`. Behind a
    /// reference the window can never be a stack temporary of this struct at all,
    /// so the cliff is gone rather than merely uphill.
    pub(crate) zip_inflate: &'a mut ZipInflateScratch,
    /// The suspended progressive build, if any.
    ///
    /// RAM (measured): 32 bytes, and the `Option` is free. `BookBuildResume`
    /// is 32 bytes on its own, so the four `bool`s give the discriminant a
    /// niche to live in rather than costing a tag word. This struct is 72 bytes
    /// now that the inflate window is borrowed, and lives in `EPUB_SCRATCH`, a
    /// `StaticCell` in `.bss`. Nothing is charged to the ~43 KB stack the
    /// build's deep frames run in, which is the budget that is actually tight.
    resume: Option<BookBuildResume>,
    /// How much of that walk is behind it, counted when it last suspended.
    /// Offered only while `resume` is `Some` ([`Self::build_progress`]), so it
    /// cannot outlive the walk it describes. 4 bytes, beside the 68 before it.
    progress: proto::progress::JobProgress,
}

struct TocScratch<'a> {
    header: &'a mut [u8; 46],
    name: &'a mut [u8; MAX_ENTRY_NAME_BYTES],
    compressed: &'a mut [u8; READER_COMPRESSED_SCRATCH],
    zip_inflate: &'a mut ZipInflateScratch,
}

struct LibraryTocSink<'a, 'p> {
    library: &'a mut ReaderStore,
    package: &'p proto::epub::EpubPackage<'p>,
    toc_href: &'a str,
    /// The full chapter list streams into this scratch buffer as fixed-size
    /// records, then gets written to TOC.BIN. Holds up to
    /// `buf.len() / TOC_CHAPTER_RECORD_BYTES` chapters.
    toc_buf: &'a mut [u8],
    record_count: usize,
    resident_full: bool,
}

// Keep the resident chapter/page index complete even if its 4 KiB title
// buffer fills. The full title remains available in the on-disk TOC.BIN.
fn push_resident_toc_record(
    library: &mut ReaderStore,
    title: &str,
    level: u8,
    spine_index: i16,
) -> bool {
    library.push_toc_record(title, level, spine_index)
        || (library.toc_count() < library.toc_capacity()
            && library.push_toc_record("", level, spine_index))
}

impl EpubTocSink for LibraryTocSink<'_, '_> {
    fn push_toc(&mut self, title: &str, href: &str, level: u8) -> Result<(), TocError> {
        let opf = self.package.opf_text;
        let spine_index = spine_index_for_href(
            self.package.spine.iter().map(|item| item.href.of(opf)),
            self.toc_href,
            href,
        )
        .map(|index| index as i16)
        .unwrap_or(-1);
        // Stream the full chapter list (uncapped up to the scratch buffer)
        // into fixed-size records for TOC.BIN.
        let offset = self.record_count * proto::cache::TOC_CHAPTER_RECORD_BYTES;
        if offset + proto::cache::TOC_CHAPTER_RECORD_BYTES <= self.toc_buf.len() {
            let record = proto::cache::toc_chapter_record(title, level, spine_index);
            if proto::cache::encode_toc_chapter(
                &record,
                &mut self.toc_buf[offset..offset + proto::cache::TOC_CHAPTER_RECORD_BYTES],
            )
            .is_ok()
            {
                self.record_count += 1;
            }
        }
        // The resident copy still feeds the current (capped) overview until
        // stage 2 switches it to the on-disk list.
        if !self.resident_full && !push_resident_toc_record(self.library, title, level, spine_index)
        {
            self.resident_full = true;
        }
        Ok(())
    }
}

/// A region of the reader's scratch memory as raw parts.
#[derive(Clone, Copy, Debug)]
pub struct RawParts {
    pub ptr: *mut u8,
    pub len: usize,
}

/// Every region of the reader's scratch memory. The firmware's sync session
/// loans them to the radio until the reset that ends the session.
#[derive(Clone, Copy, Debug)]
pub struct ScratchRegions {
    pub xhtml: RawParts,
    pub opf: RawParts,
    pub compressed: RawParts,
    pub container: RawParts,
    pub tail: RawParts,
    /// The zip inflate state's own allocation.
    pub inflate: RawParts,
    /// The separate decompressor allocation, empty when there is none.
    pub decoder: RawParts,
}

impl ReaderCacheScratch<'static> {
    /// Consume the scratch into the raw parts of its backing memory. Each
    /// pointer addresses a distinct `'static` allocation that only this
    /// scratch reached.
    pub fn into_raw_regions(&'static mut self) -> ScratchRegions {
        let decoder = match self.zip_inflate.take_decompressor() {
            Some(decompressor) => RawParts {
                ptr: (decompressor as *mut proto::epub::DecompressorOxide).cast::<u8>(),
                len: core::mem::size_of::<proto::epub::DecompressorOxide>(),
            },
            None => RawParts {
                ptr: core::ptr::null_mut(),
                len: 0,
            },
        };
        ScratchRegions {
            xhtml: RawParts {
                ptr: self.xhtml.as_mut_ptr(),
                len: READER_XHTML_SCRATCH,
            },
            opf: RawParts {
                ptr: self.opf.as_mut_ptr(),
                len: READER_OPF_SCRATCH,
            },
            compressed: RawParts {
                ptr: self.compressed.as_mut_ptr(),
                len: READER_COMPRESSED_SCRATCH,
            },
            container: RawParts {
                ptr: self.container.as_mut_ptr(),
                len: READER_CONTAINER_SCRATCH,
            },
            tail: RawParts {
                ptr: self.tail.as_mut_ptr(),
                len: READER_TAIL_SCRATCH,
            },
            inflate: RawParts {
                ptr: (self.zip_inflate as *mut ZipInflateScratch).cast::<u8>(),
                len: core::mem::size_of::<ZipInflateScratch>(),
            },
            decoder,
        }
    }
}

impl<'a> ReaderCacheScratch<'a> {
    #[expect(clippy::too_many_arguments)] // Caller-owned scratch buffer references wired into ReaderCacheScratch.
    pub fn new(
        tail: &'a mut [u8; READER_TAIL_SCRATCH],
        header: &'a mut [u8; READER_HEADER_SCRATCH],
        name: &'a mut [u8; MAX_ENTRY_NAME_BYTES],
        compressed: &'a mut [u8; READER_COMPRESSED_SCRATCH],
        container: &'a mut [u8; READER_CONTAINER_SCRATCH],
        opf: &'a mut [u8; READER_OPF_SCRATCH],
        xhtml: &'a mut [u8; READER_XHTML_SCRATCH],
        zip_inflate: &'a mut ZipInflateScratch,
    ) -> Self {
        Self {
            tail,
            header,
            name,
            compressed,
            container,
            opf,
            xhtml,
            zip_inflate,
            resume: None,
            progress: proto::progress::JobProgress::new(0, 0),
        }
    }

    /// How far the suspended walk has got, while there is one.
    /// What an image session borrows (see `image_decode::ImageScratch`),
    /// and the list buffer for the images it looks at: the compressed
    /// scratch split in two for ZIP input and the pack write buffer, the
    /// XHTML window for the decoders, the ZIP name scratch and the inflater,
    /// and the container scratch for the list. All idle between build
    /// slices, which is when a session runs, so decoding adds no static RAM.
    pub fn image_parts(&mut self) -> (crate::image_decode::ImageScratch<'_>, &mut [u8]) {
        let (input, stage) = self.compressed.split_at_mut(READER_COMPRESSED_SCRATCH / 2);
        (
            crate::image_decode::ImageScratch {
                input,
                stage,
                window: &mut self.xhtml[..],
                name: &mut self.name[..],
                inflate: &mut *self.zip_inflate,
            },
            &mut self.container[..],
        )
    }

    /// Idle EPUB scratch borrowed by the single-pass cover generator:
    /// `ImageScratch` for the primary slot and decoder, plus `CoverScratch`
    /// for up to three secondary downscalers, ditherers, and write buffers.
    pub fn cover_parts(
        &mut self,
    ) -> (
        crate::image_decode::ImageScratch<'_>,
        crate::image_decode::CoverScratch<'_>,
    ) {
        let (input, stage) = self.compressed.split_at_mut(READER_COMPRESSED_SCRATCH / 2);
        let (stage2, stage3) = self.tail.split_at_mut(READER_TAIL_SCRATCH / 2);
        (
            crate::image_decode::ImageScratch {
                input,
                stage,
                window: &mut self.xhtml[..],
                name: &mut self.name[..],
                inflate: &mut *self.zip_inflate,
            },
            crate::image_decode::CoverScratch {
                work: &mut self.opf[..],
                stage1: &mut self.container[..],
                stage2,
                stage3,
            },
        )
    }

    /// The buffer a page's image rows stream through as the page draws: the
    /// XHTML window, idle while no spine is being laid out.
    pub fn image_band(&mut self) -> &mut [u8] {
        &mut self.xhtml[..]
    }

    pub fn build_progress(&self) -> Option<proto::progress::JobProgress> {
        self.resume.map(|_| self.progress)
    }
}

/// What an open or extend left for the caller to schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookBuildOutcome {
    /// Nothing to schedule: served whole from cache, built to the end, or
    /// failed.
    Settled,
    /// A progressive build published this book early and owes background
    /// steps. Its index spans only the pages built so far.
    Started,
    /// A background build for this book was already running and still is —
    /// this call answered from the cache without disturbing it. The caller
    /// keeps the handle it already has.
    Carried,
}

/// Kept out of line: the storage dispatcher's frame must stay small, and the
/// EPUB open path below already runs close to the 30 KB stack region.
///
/// A [`BookBuildOutcome::Started`] or `Carried` means the caller owes this book
/// background steps through [`continue_book_build`], until that reports
/// [`BackgroundStep::Finished`].
#[inline(never)]
pub fn build_or_load_book_cache(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    requested_chapter: u16,
    target_pages: usize,
    scratch: &mut ReaderCacheScratch<'_>,
    font_metrics: &mut MetricCache,
) -> BookBuildOutcome {
    // The suspended walk as it stood on entry. Only the fast path can leave one
    // untouched — every other route clears it before its first writer runs — so
    // finding the identical value again below is exactly the statement "the
    // cache answered and the walk still owns its records".
    rebind_build_resume(library, scratch);
    let same_book = library.loaded_catalog_row_matches(index);
    if !same_book && library.loaded_index == Some(index) {
        scratch.resume = None;
    }
    let entry_resume = scratch.resume;
    slog!(
        "epub: cache open index {} chapter {} target {}",
        index,
        requested_chapter,
        target_pages
    );
    // The full chapter count from the last Contents visit names the loaded
    // book. A jump, a section extension or a reopen of that book keeps it,
    // since the resident list the open reloads is capped and would report a
    // long book short. Any other book, or a row whose file changed, drops it.
    if !same_book {
        library.clear_toc_total();
    }
    let Some(entry) = library.catalog_entry(index) else {
        library.begin_book_load();
        set_preview_error(library, ReaderFault::Missing);
        library.set_reader_status(BookLoadStatus::Error);
        scratch.resume = None;
        return BookBuildOutcome::Settled;
    };
    // Read before the load: it is the identity a surviving walk must match, and
    // the load below rewrites the store around it.
    let source_identity = (entry.source_hash, entry.byte_size);
    if same_book {
        library.begin_section_load();
    } else if entry_resume.is_some_and(|state| state.belongs_to(index, source_identity, library)) {
        library.begin_book_load_keeping_toc();
    } else {
        library.begin_book_load();
    }

    let status = card
        .with_root(|root| {
            build_or_load_book_cache_from_root(
                root,
                library,
                index,
                requested_chapter,
                target_pages,
                scratch,
                font_metrics,
            )
        })
        .unwrap_or_else(|err| {
            slog!("epub: session failed: {:?}", err);
            library.clear_toc();
            set_preview_error(library, ReaderFault::Card);
            BookLoadStatus::Error
        });

    library.finish_book_load(index, requested_chapter, status);
    // A walk only survives if it is still this book's and the open ended Ready.
    // An open of a *different* book reaches here with the resume intact — its
    // fast path never touched the records — and continuing that walk would
    // append one book's sections to another book's live index.
    let live = matches!(status, BookLoadStatus::Ready)
        && scratch
            .resume
            .is_some_and(|state| state.belongs_to(index, source_identity, library));
    if !live {
        scratch.resume = None;
        return BookBuildOutcome::Settled;
    }
    if scratch.resume == entry_resume {
        BookBuildOutcome::Carried
    } else {
        BookBuildOutcome::Started
    }
}

/// Drop any suspended walk the scratch is holding.
///
/// For callers that invalidate a book's cache without going through an open —
/// a cache clear, say. Without it the section records stay described by a
/// resume whose files may be gone, and the next open of that row would report
/// [`BookBuildOutcome::Carried`] and schedule steps over a cache that no longer
/// exists.
pub fn clear_build_resume(scratch: &mut ReaderCacheScratch<'_>) {
    scratch.resume = None;
}

/// A scan can renumber a proved loaded owner without changing its suspended
/// section table. Only that owner's walk may follow the re-bound row.
fn rebind_build_resume(library: &ReaderStore, scratch: &mut ReaderCacheScratch<'_>) {
    let Some(handle) = library.loaded_reader_handle() else {
        return;
    };
    let book_id = app_core::ReaderSource::sd(handle as u16).book_id();
    let Some(row) = library.loaded_reader_row(book_id) else {
        return;
    };
    if let Some(resume) = scratch.resume.as_mut() {
        if resume.source_identity == library.loaded_identity {
            resume.index = row as u16;
        }
    }
}

/// What one background build step left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundStep {
    /// More spine to walk; call again.
    Continued,
    /// The walk reached the end of the book. The store's totals are final and
    /// the reader's page is resident, so this is the one outcome worth
    /// announcing.
    Finished,
    /// The walk stopped without finishing, but the store came through it whole:
    /// the reader's page is resident and the resident index is the one they turn
    /// pages against. A step reaches here by growing the book and *then* failing
    /// — a refused `BOOK.BIN` write, most often — which leaves pages that are
    /// built, on the card, and reachable, behind a page count the app has not
    /// been told about. Announcing is therefore safe, and at the frontier it is
    /// necessary: see `app_core::storage_loop::stopped_announce`.
    Stopped,
    /// The walk stopped without finishing and the store did not come through it:
    /// the arena may hold whatever the builder touched last rather than the page
    /// on screen. Nothing may repaint on it at any page count. The card keeps a
    /// valid, shorter index, and its `resume_spine` marks it as a build that
    /// never came back, so the next open rebuilds rather than trusting it.
    Abandoned,
    /// The step never began — the card would not open a session, a directory,
    /// or the file — so not one record was touched and the walk is intact and
    /// re-armed. Nothing was built, so there is nothing to announce, which is
    /// exactly why the walk has to be kept: a reader already at the frontier
    /// has no page turn that would provoke a rebuild. The caller bounds how
    /// many times it comes back (`app_core::storage_loop::retry_unstarted_step`).
    Retry,
}

/// What one attempt at a step did, as distinct from how it ended.
enum StepAttempt {
    /// The walk never began. The sections table is untouched, so the resume that
    /// describes it is still true to the byte and can simply go back.
    NeverBegan(ReaderCacheError),
    /// The walk ran. Whatever it left behind, the resume the build itself set
    /// or cleared is the authority now.
    Ran(Result<(), ReaderCacheError>),
}

/// Which of the two endings a broken step earned.
///
/// The question is not which error was raised but whether the store is still
/// the reader's. [`restore_reader_page`] marks the window partial when it cannot
/// put the reader's page back, and `covers_global_page` is the very predicate a
/// page turn consults — so asking the store is both the accurate answer and the
/// same one the rest of the system will act on.
fn step_ending(library: &ReaderStore, index: usize, current_page: u32) -> BackgroundStep {
    if library.covers_global_page(index, current_page) {
        BackgroundStep::Stopped
    } else {
        BackgroundStep::Abandoned
    }
}

/// One background step of a progressive build: re-open the EPUB, skip to the
/// suspended spine cursor, and walk a slice.
///
/// Deliberately silent about the reader's status. The book has been `Ready`
/// since the first step published it, and a step that fails must leave it that
/// way — the card still holds a valid, if short, index, and the reader is
/// inside it. `current_page` is where the reader is now, not where the open
/// asked to go: each step ends by putting that page's section back in the one
/// text arena the build borrows.
#[inline(never)]
pub fn continue_book_build(
    card: &mut impl Card,
    library: &mut ReaderStore,
    current_page: u32,
    scratch: &mut ReaderCacheScratch<'_>,
    font_metrics: &mut MetricCache,
) -> BackgroundStep {
    // Taken, not borrowed: every path out of here either stores a fresh resume
    // or means the build is over, so the old one must not survive by default.
    rebind_build_resume(library, scratch);
    let Some(resume) = scratch.resume.take() else {
        // Nothing was suspended, so nothing ended here either — and with no
        // step run, there is nothing new to announce.
        return BackgroundStep::Abandoned;
    };
    let Some(entry) = library.catalog_entry(resume.index as usize) else {
        slog!("epub: build continue lost catalog entry, dropping");
        return BackgroundStep::Abandoned;
    };
    let row_is_loaded = library.loaded_reader_handle().is_some_and(|handle| {
        let book_id = app_core::ReaderSource::sd(handle as u16).book_id();
        library.loaded_reader_row(book_id) == Some(resume.index as usize)
    });
    if !row_is_loaded
        || !resume.belongs_to(
            resume.index as usize,
            (entry.source_hash, entry.byte_size),
            library,
        )
        || library.book_sections.len() != usize::from(resume.section_count)
    {
        // A rescan moved a different book under this row, or the resident section
        // table no longer matches the suspended walk. Building its spine into the
        // section table would corrupt both.
        slog!("epub: build continue entry or section table changed, dropping");
        return BackgroundStep::Abandoned;
    }
    let mut display_name = String::<64>::new();
    let _ = display_name.push_str(&entry.display_name);
    let Some((at, path)) = book_locator(library, resume.index as usize) else {
        slog!("epub: build continue lost locator, dropping");
        return BackgroundStep::Abandoned;
    };

    let step = card.with_root(|root| {
        // The file borrows the directory the walk opened, so the step runs
        // inside the walk rather than carrying a handle out of it.
        let ran = upload_store::library::with_book_at(root, at, &path, |dir, alias| {
            let file = dir.open_file_in_dir(alias, Mode::ReadOnly).ok()?;
            Some(build_or_load_epub_cache_from_file(
                file,
                root,
                &display_name,
                at,
                &path,
                resume.index,
                0,
                // The step's "requested page" is where the reader is now: it
                // is the page the step must leave resident, and the page a
                // finishing step republishes around.
                current_page as usize,
                Some(resume),
                library,
                scratch,
                font_metrics,
            ))
        });
        match ran.ok().flatten().flatten() {
            Some(outcome) => StepAttempt::Ran(outcome),
            None => {
                slog!("epub: build continue open failed");
                StepAttempt::NeverBegan(ReaderCacheError::MissingSpine)
            }
        }
    });
    match step {
        Ok(StepAttempt::Ran(Ok(()))) => {
            if scratch.resume.is_some() {
                BackgroundStep::Continued
            } else {
                BackgroundStep::Finished
            }
        }
        // The step broke rather than finished. The card keeps a shorter but
        // valid index whose `resume_spine` says a build walked away from it, so
        // the next open rebuilds. Whether the *reader* can be told anything now
        // is a separate question, and only the store can answer it.
        Ok(StepAttempt::Ran(Err(err))) => {
            slog!("epub: build continue failed: {:?}", err);
            scratch.resume = None;
            step_ending(library, resume.index as usize, current_page)
        }
        // Nothing ran, so nothing is lost by running it again — but the resume
        // was taken on the way in and has to go back, or the walk it describes
        // dies of the bookkeeping rather than the fault.
        Ok(StepAttempt::NeverBegan(err)) => {
            slog!("epub: build continue never began: {:?}", err);
            scratch.resume = Some(resume);
            BackgroundStep::Retry
        }
        Err(err) => {
            slog!("epub: build continue session failed: {:?}", err);
            scratch.resume = Some(resume);
            BackgroundStep::Retry
        }
    }
}

#[inline(never)]
pub fn build_or_load_book_cache_from_root<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &mut ReaderStore,
    index: usize,
    requested_chapter: u16,
    target_pages: usize,
    scratch: &mut ReaderCacheScratch<'_>,
    font_metrics: &mut MetricCache,
) -> BookLoadStatus
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    slog!("epub: card init begin");
    slog!("epub: open root");
    let mut display_name = String::<64>::new();
    let Some(entry) = library.catalog_entry(index) else {
        return BookLoadStatus::Error;
    };
    // Every route below trusts the row: the cache paths answer from the book
    // it describes, and the build would write that book's identity over
    // whatever file stands there now. Until a scan says what the card holds,
    // the reader is told this book cannot be read.
    if library.is_unbacked(index) {
        slog!(
            "epub: row {} is not on the card as the catalog has it",
            index
        );
        set_preview_error(library, ReaderFault::Missing);
        return BookLoadStatus::Error;
    }
    let source_identity = (entry.source_hash, entry.byte_size);
    // The row a suspended build re-resolves itself from between steps. The
    // catalog is bounded well below u16, so the clamp is a formality.
    let catalog_index = index.min(u16::MAX as usize) as u16;
    let _ = display_name.push_str(&entry.display_name);
    let located = book_locator(library, index);
    slog!(
        "epub: catalog entry display='{}' at='{}'",
        display_name,
        located.as_ref().map_or("", |(_, path)| path.as_str()),
    );
    let cache_key = proto::cache::cache_key_from(source_identity.0);
    library.set_cache_key(cache_key.as_str());
    // Nothing is owed until this open's eviction says so, and what the book
    // before this one owed says nothing about this one.
    library.set_layout_bound_unmet(false);
    library.set_kerning_degraded(false);
    // The cache is reachable only with a provable owner: the key and every
    // artifact identity are 32-bit hashes a twin can share, so a row whose
    // locator is not resident gets no cache access, only the build path.
    let owner = located.as_ref().map(|(at, path)| proto::cache::CacheOwner {
        key: cache_key.as_str(),
        root: *at,
        locator: path.as_str(),
    });
    slog!("epub: stage ResolveCatalogEntry key={}", cache_key.as_str());
    slog!(
        "epub: stage TryV2BookIndexFast page={}",
        target_pages as u32
    );
    // The fast path is the one route through here that leaves the scratch's
    // section records alone — it reads the index into a stack array and the
    // section into the text arena. That is what lets an ordinary page turn
    // across a section boundary, which arrives here as an extend, pass over a
    // suspended background build without ending it.
    //
    // It is also why the fast path has to be told whether that build exists: an
    // index published mid-walk is only readable while the walk is coming back
    // for the rest — and "this walk, for this book", not merely for this row.
    // If a suspended walk exists for a different book, clear it now so a fast
    // hit on this book cannot leave the other book's walk standing.
    if !scratch.resume.as_ref().is_some_and(|state| {
        state.belongs_to(index, source_identity, library)
            && library.book_sections.len() == usize::from(state.section_count)
    }) {
        scratch.resume = None;
    }
    let walk_is_live = scratch.resume.is_some() && !library.book_sections.is_empty();
    let fast_hit = owner.as_ref().is_some_and(|owner| {
        try_load_v2_book_cache(
            root,
            owner,
            source_identity,
            target_pages as u32,
            library,
            Instant::now(),
            "fast",
            walk_is_live,
        )
    });
    if !fast_hit {
        // Every remaining route rewrites those records, so whatever build owned
        // them is over. Cleared before the first writer runs rather than after,
        // so no failure path can leave a resume describing records that have
        // already been overwritten.
        scratch.resume = None;
        library.clear_toc();
        library.clear_book_index();
    }
    // The one moment a book gains a layout: the fast path missed, so this
    // open will write one that was not there. Anything over the bound goes
    // now, before the writers run.
    if !fast_hit {
        if let Some(owner) = owner.as_ref() {
            let within_bound = files::evict_layouts_for(root, owner, library.layout_key());
            // A refused delete, or a card that would not say what is here.
            // The open carries on and gives up the fast path instead: with
            // no index written, the next open cannot skip this question.
            library.set_layout_bound_unmet(!within_bound);
            if !within_bound {
                slog!(
                    "epub: over the layout bound and the card would not free one; no index this open"
                );
            }
        }
    }
    // Before the replay: the same book at another layout, whose sections are
    // still here.
    let reindexed = !fast_hit
        && owner.as_ref().is_some_and(|owner| {
            try_reindex_layout(
                root,
                owner,
                source_identity,
                target_pages as u32,
                library,
                scratch,
            )
        });
    let replay_outcome = if !fast_hit && !reindexed {
        owner
            .as_ref()
            .map_or(ContentReplayOutcome::FallBack, |owner| {
                try_replay_content_cache(
                    root,
                    owner,
                    source_identity,
                    target_pages as u32,
                    library,
                    scratch,
                    font_metrics,
                )
            })
    } else {
        ContentReplayOutcome::FallBack
    };
    let status = if fast_hit || reindexed || replay_outcome == ContentReplayOutcome::Ready {
        BookLoadStatus::Ready
    } else if replay_outcome == ContentReplayOutcome::NoText {
        status_for_load_result(Err(ReaderFault::NoText), library)
    } else {
        // The file borrows the directory the walk opened, so the build runs
        // inside the walk rather than carrying a handle out of it.
        let load_result = match located.as_ref() {
            None => {
                let card_fault = crate::library_sd::unlocated_row_is_card_fault(root, index);
                slog!(
                    "epub: open failed: row {} has no locator card_fault={}",
                    index,
                    card_fault
                );
                Err(if card_fault {
                    ReaderFault::Card
                } else {
                    ReaderFault::Missing
                })
            }
            Some((at, path)) => {
                let walked = upload_store::library::with_book_at(root, *at, path, |dir, alias| {
                    match dir.open_file_in_dir(alias, Mode::ReadOnly) {
                        Ok(file) => Ok(build_or_load_epub_cache_from_file(
                            file,
                            root,
                            &display_name,
                            *at,
                            path,
                            catalog_index,
                            requested_chapter,
                            target_pages,
                            None,
                            library,
                            scratch,
                            font_metrics,
                        )),
                        Err(error) => {
                            slog!("epub: open failed: {:?}", error);
                            Err(match error {
                                embedded_sdmmc::Error::DeviceError(_) => ReaderFault::Card,
                                embedded_sdmmc::Error::NotFound => ReaderFault::Missing,
                                _ => ReaderFault::Unknown,
                            })
                        }
                    }
                });
                match walked {
                    Ok(Some(built)) => built,
                    Ok(None) => {
                        slog!("epub: open failed: {} is not on the card", path.as_str());
                        Err(ReaderFault::Missing)
                    }
                    // A folder the card refused to read is a card fault, not
                    // a missing book. If several entries match the shelf name
                    // ignoring case and none matches it exactly, the shelf
                    // counts as absent, the rule `entry_in` applies to books.
                    Err(error) => {
                        slog!("epub: open failed: {:?}", error);
                        Err(match error {
                            upload_store::install::InstallError::Card => ReaderFault::Card,
                            _ => ReaderFault::Missing,
                        })
                    }
                }
            }
        };
        status_for_load_result(load_result, library)
    };
    if matches!(status, BookLoadStatus::Ready)
        && !library.title.is_empty()
        && library.title != "Untitled"
    {
        // Persist the just-learned EPUB title into the catalog record, in
        // this same session, so future Library windows and boots label the
        // book without probing its cache. Read-compare first; a reopen with
        // an unchanged title writes nothing.
        // The callback retires the proof immediately before a write. An
        // unchanged title leaves the existing proof usable.
        let title_started = Instant::now();
        let title_io = crate::sd_stats::snapshot();
        let title = library.title.clone();
        let mut overlays = library.title_overlays().clone();
        let previous_index = (!overlays.is_full())
            .then(|| library.title_index_snapshot())
            .flatten()
            .and_then(reader_cache::title_index_disk::Snapshot::from_bytes);
        let updated = crate::library_sd::update_catalog_title(
            root,
            index,
            source_identity,
            title.as_str(),
            || library.title_write_started(),
        );
        if let (Some(snapshot), crate::library_sd::CatalogTitleUpdate::Changed { row, .. }) =
            (previous_index, updated)
        {
            if let Ok(overlay) =
                reader_cache::title_index_disk::title_overlay(root, snapshot, &overlays, row)
            {
                if overlays.push(overlay).is_ok() {
                    library.set_title_overlay(snapshot.into_bytes(), overlays);
                }
            }
        }
        let io = crate::sd_stats::snapshot().since(title_io);
        bench_log!(
            "bench: title_update result={} overlays={} read_blocks={} write_blocks={} ms={} t_ms={}",
            match updated {
                crate::library_sd::CatalogTitleUpdate::Failed => "failed",
                crate::library_sd::CatalogTitleUpdate::Unchanged => "unchanged",
                crate::library_sd::CatalogTitleUpdate::Changed { .. } => "changed",
            },
            library.title_overlays().len(), io.read_blocks, io.write_blocks,
            title_started.elapsed().as_millis(), Instant::now().as_millis()
        );
    }
    status
}

/// Where row `index` is on the card, ready to open: the root its locator is
/// relative to, and the locator.
///
/// Only the active book has a resident locator, and every open stages its row
/// as active first, so `None` means that staging did not happen or the record
/// held nothing openable.
/// A copy whose bytes the card has not recorded, read a slice at a time.
///
/// A scan adopts a book without reading it, so for everything a computer
/// put on the card the claim beside its reading place is the only thing
/// that will say what its bytes were, and the only thing that lets a later
/// scan find the book again after a move. The whole stream has to be read
/// for the claim to say anything, and a book is megabytes: on this card
/// around 550 kB a second, so a large one is the better part of a minute.
/// That cannot stand between the reader and their first page, so it rides
/// the same background slices the spine walk uses.
///
/// Nothing depends on it finishing. A book closed halfway through is a book
/// whose bytes are recorded on some later open, and one that is never
/// opened long enough is one a move cannot find again, which is the state
/// every book was in before.
pub struct SourceEvidenceJob {
    place: EvidencePlace,
    offset: u32,
    started: Instant,
    hasher: proto::source::SourceHasher,
}

/// Which copy a reading is about: the place itself, exactly.
///
/// Not the cache directory it is filed under, whose name is 28 bits of a
/// hash of this and which two books can share. Deciding by that name would
/// leave a book unread because another one's reading had settled under it,
/// and would let a reader moving between two such books keep the reading
/// they moved away from. Not a row number either, which a rescan
/// renumbers, and not a `BookId`, which a copy the scan has left in
/// question does not have yet.
#[derive(Clone, PartialEq, Eq)]
pub struct EvidencePlace {
    at: BookRoot,
    locator: String<{ proto::library_path::MAX_PATH_BYTES }>,
    len: u32,
}

impl EvidencePlace {
    /// The cache directory this place's claim lives in.
    fn key(&self) -> String<{ proto::cache::CACHE_KEY_BYTES }> {
        proto::cache::cache_key_from(proto::cache::source_hash_at(
            self.at,
            self.locator.as_str(),
            self.len,
        ))
    }
}

/// What one slice of that reading did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceStep {
    /// More of the book to read; call again.
    Continued,
    /// The stream was read whole and the claim now says what it held, or
    /// the claim already said and nothing needed reading.
    Finished,
    /// The card would not give the book up, or gave up less of it than it
    /// said it held. Nothing is recorded from a partial read, so the job is
    /// dropped whole. The caller decides when to ask again: the display task
    /// leaves this copy alone until the reader has opened another book, or
    /// until the next session, rather than reading at a card that just
    /// refused on every page turn.
    Abandoned,
}

/// How much of a book one slice reads. Sized against the background build's
/// own slice, since it is the same reader waiting either way.
const EVIDENCE_SLICE_BYTES: u32 = 192 * 1024;

impl SourceEvidenceJob {
    /// The copy this is reading.
    pub fn place(&self) -> &EvidencePlace {
        &self.place
    }
}

/// The place the open book occupies, which is where both its reading place
/// and what it recorded of its bytes are filed.
///
/// A place rather than a row number, since a rescan renumbers rows and this
/// has to outlive one, and rather than a [`proto::identity::BookId`], since
/// a book whose adoption a scan is still deciding has no id yet and its
/// bytes are worth reading all the same.
pub fn evidence_place(library: &ReaderStore) -> Option<EvidencePlace> {
    let index = library.active_index()?;
    let len = library.catalog_entry(index)?.byte_size;
    if len == 0 {
        return None;
    }
    let (at, locator) = library.book_location(index)?;
    let mut owned = String::new();
    owned.push_str(locator).ok()?;
    Some(EvidencePlace {
        at,
        locator: owned,
        len,
    })
}

/// The job for the open book, when the store knows where it is.
///
/// No card access: whether the claim already records the bytes is the first
/// slice's business, so arming costs an open nothing.
pub fn evidence_job(library: &ReaderStore) -> Option<SourceEvidenceJob> {
    Some(SourceEvidenceJob {
        place: evidence_place(library)?,
        offset: 0,
        started: Instant::now(),
        hasher: proto::source::SourceHasher::new(),
    })
}

/// Read the next slice of a book whose bytes are not recorded yet, and
/// record them once the last slice is in.
#[inline(never)]
pub fn continue_source_evidence(card: &mut impl Card, job: &mut SourceEvidenceJob) -> EvidenceStep {
    let Ok(path) = LibraryPath::parse(job.place.locator.as_str()) else {
        return EvidenceStep::Abandoned;
    };
    let key = job.place.key();
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root: job.place.at,
        locator: job.place.locator.as_str(),
    };
    let slice = card.with_root(|root| {
        // Asked once, on the first slice: a book whose bytes are already
        // recorded is most of a library most of the time.
        if job.offset == 0
            && files::recorded_evidence(root, &owner).is_some_and(|held| held.digest.is_some())
        {
            return EvidenceStep::Finished;
        }
        let read = upload_store::library::with_book_at(root, job.place.at, &path, |dir, alias| {
            let Ok(file) = dir.open_file_in_dir(alias, Mode::ReadOnly) else {
                return None;
            };
            if file.length() != job.place.len || file.seek_from_start(job.offset).is_err() {
                // A file that is not the length the row said is not the
                // copy this job was armed for.
                return None;
            }
            let mut buffer = [0u8; 512];
            let mut taken = 0u32;
            while taken < EVIDENCE_SLICE_BYTES && job.offset + taken < job.place.len {
                let want = (job.place.len - job.offset - taken).min(buffer.len() as u32) as usize;
                match file.read(&mut buffer[..want]) {
                    Ok(0) => break,
                    Ok(read) => {
                        job.hasher.update(&buffer[..read]);
                        taken += read as u32;
                    }
                    Err(_) => return None,
                }
            }
            Some(taken)
        });
        let Ok(Some(Some(taken))) = read else {
            return EvidenceStep::Abandoned;
        };
        job.offset += taken;
        if job.offset < job.place.len {
            return if taken == 0 {
                // The card stopped giving the book up before its end, so
                // what has been read is not the stream and cannot be
                // recorded as it.
                EvidenceStep::Abandoned
            } else {
                EvidenceStep::Continued
            };
        }
        let digest =
            core::mem::replace(&mut job.hasher, proto::source::SourceHasher::new()).finish();
        match files::record_cache_evidence(root, &owner, None, Some(digest)) {
            Ok(()) => {
                bench_log!(
                    "bench: storage_evidence action=record len={} elapsed_ms={} t_ms={}",
                    job.place.len,
                    job.started.elapsed().as_millis(),
                    Instant::now().as_millis(),
                );
                EvidenceStep::Finished
            }
            // A claim that would not take it costs a later scan the chance
            // to find this copy again, and costs this reader nothing.
            Err(_) => {
                slog!("storage: could not record what this copy is");
                EvidenceStep::Abandoned
            }
        }
    });
    slice.unwrap_or(EvidenceStep::Abandoned)
}

pub(crate) fn book_locator(library: &ReaderStore, index: usize) -> Option<(BookRoot, LibraryPath)> {
    let (at, path) = library.book_location(index)?;
    Some((at, LibraryPath::parse(path).ok()?))
}

/// Row `index`'s location as its catalog record states it, checked against the
/// expected identity: the root, the locator, the display name the legacy
/// position fallback derives from, and the copy id if assigned.
///
/// Read from the card because the resident window keeps only labels and
/// identity, and only on paths already running a whole SD session. `None` when
/// the record is unreadable, names a root this build does not know, or no
/// longer carries this identity, so no keyed cache access can prove ownership.
#[inline(never)]
pub(crate) fn record_location<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    index: usize,
    identity: (u32, u32),
) -> Option<(
    BookRoot,
    String<{ proto::library_path::MAX_PATH_BYTES }>,
    String<64>,
    Option<proto::identity::BookId>,
)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let record = crate::library_sd::read_catalog_record_at(root, index)?;
    if (record.source_hash, record.byte_size) != identity {
        return None;
    }
    Some((
        record.root?,
        record.path,
        record.display_name,
        record.book_id,
    ))
}

/// Resolve a book's location by identity under the one-match rule.
///
/// Used when saving position for a book that is not resident in `library.loaded_book_snapshot()`.
/// Because row numbers are only valid within a single catalog epoch, the saved row
/// cannot be trusted after a catalog rebuild or rescan. To prevent cross-book corruption
/// in the presence of 32-bit identity collisions (legal twins), this scans the catalog
/// and resolves the record only if exactly one book matches.
#[inline(never)]
fn resolve_record_location<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    identity: (u32, u32),
) -> Option<(
    BookRoot,
    String<{ proto::library_path::MAX_PATH_BYTES }>,
    String<64>,
    Option<proto::identity::BookId>,
)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let record = crate::library_sd::find_catalog_record(root, identity.0, identity.1)?;
    Some((
        record.root?,
        record.path,
        record.display_name,
        record.book_id,
    ))
}

/// Persists a reading position to both places it lives, in one card session.
///
/// This firmware reads back the per-book records. The global record's page is
/// a best-effort mirror for MarigoldOS: a save held by a restore still mirrors
/// the landing page. See `book_position` for the read side's precedence.
pub fn store_app_state(
    card: &mut impl Card,
    library: &ReaderStore,
    record: AppStateRecord,
    may_replace_place: bool,
) -> bool {
    // A record for a book whose identity the store cannot supply is refused
    // rather than written. Restore finds a book by its source hash and size,
    // so a zeroed pair matches nothing and the record is a slot spent saying
    // nothing, over one that was saying where the reader was.
    //
    // Reachable through a rollback: an open that read nothing puts the app
    // back on the book it came from, and that book may be outside the catalog
    // window while the store's active entry is still the one that failed.
    if app_core::ReaderSource::from_book_id(record.book_id).is_sd()
        && (record.source_hash, record.source_size) == (0, 0)
    {
        slog!(
            "storage: refusing a global record with no source identity book_id={}",
            record.book_id
        );
        return false;
    }
    // The same session lands the global record and, for SD books, the
    // per-book position beside that book's cache, so switching books does
    // not abandon the previous one's place.
    let sd_index = app_core::ReaderSource::from_book_id(record.book_id).sd_index();
    card.with_root(|root| {
        let position = if library.layout_pack_lost() {
            // The page was counted in a font pack that has left its place.
            // The rescan saved the reader's place before it changed the list.
            Ok(())
        } else if library
            .loaded_book_snapshot()
            .is_some_and(|l| (record.source_hash, record.source_size) == l.identity)
        {
            files::close_out_loaded_book(root, library, record, may_replace_place)
        } else if sd_index.is_some() && !library.holds_book(record.book_id) {
            // Neither opened nor restored this session, as the scan's default
            // book is on a boot that restored nothing. Its page here is a
            // default and the position on the card is the reader's, so only
            // the state record lands: a settings change still has to.
            Ok(())
        } else if sd_index.is_some() {
            let identity = (record.source_hash, record.source_size);
            match resolve_record_location(root, identity) {
                Some((at, path, _, _)) => {
                    let key = proto::cache::cache_key_from(identity.0);
                    let owner = proto::cache::CacheOwner {
                        key: key.as_str(),
                        root: at,
                        locator: path.as_str(),
                    };
                    match files::write_position_file(root, &owner, record.chapter, record.screen) {
                        Ok(()) => Ok(()),
                        Err(files::ClaimDenied::Foreign) => {
                            slog!("storage: position write refused by a foreign claim");
                            Ok(())
                        }
                        Err(files::ClaimDenied::Fault) => Err(()),
                    }
                }
                None => Err(()),
            }
        } else {
            Ok(())
        };
        let state = files::write_state_file(root, record);
        state.and(position)
    })
    .ok()
    .is_some_and(|result| result.is_ok())
}

/// Writes only the departing book's position file, leaving the global state
/// file naming whichever book is still active.
///
/// The first step of a book-open transaction. It has to be separable from the
/// global write: until the new book is actually open there is no correct value
/// to put in the state file, and writing the old book's position through
/// [`store_app_state`] would point the next boot at a book the reader is in the
/// middle of leaving.
///
/// A book whose catalog entry cannot be resolved reports failure rather than
/// quietly writing nothing — the transaction treats a silent no-op as a lost
/// page, which is exactly what it exists to prevent. Built-in books have no
/// position file and owe nothing, so they succeed.
#[inline(never)]
pub fn store_book_position(
    card: &mut impl Card,
    library: &ReaderStore,
    record: AppStateRecord,
    may_replace_place: bool,
) -> bool {
    let Some(_) = app_core::ReaderSource::from_book_id(record.book_id).sd_index() else {
        return true;
    };
    if library.layout_pack_lost() {
        // As in `store_app_state`: the card holds the place already.
        return true;
    }
    let stored = card
        .with_root(|root| {
            if library
                .loaded_book_snapshot()
                .is_some_and(|l| (record.source_hash, record.source_size) == l.identity)
            {
                files::close_out_loaded_book(root, library, record, may_replace_place)
            } else {
                let identity = (record.source_hash, record.source_size);
                if identity == (0, 0) {
                    slog!("storage: departing book has no source identity");
                    return Err(());
                }
                let Some((at, path, _, _)) = resolve_record_location(root, identity) else {
                    slog!(
                        "storage: no single catalog record for hash={:08x} size={}",
                        identity.0,
                        identity.1
                    );
                    return Err(());
                };
                let key = proto::cache::cache_key_from(identity.0);
                let owner = proto::cache::CacheOwner {
                    key: key.as_str(),
                    root: at,
                    locator: path.as_str(),
                };
                match files::write_position_file(root, &owner, record.chapter, record.screen) {
                    Ok(()) => Ok(()),
                    Err(files::ClaimDenied::Foreign) => {
                        slog!("storage: departing position refused by a foreign claim");
                        Ok(())
                    }
                    Err(files::ClaimDenied::Fault) => Err(()),
                }
            }
        })
        .ok()
        .is_some_and(|result| result.is_ok());

    if !stored {
        slog!(
            "storage: failed to store departing position for book_id={}",
            record.book_id
        );
    }
    stored
}

/// Applies only global device and typography settings from `settings` onto
/// `record`, leaving the saved book identity and position fields untouched.
pub fn apply_global_settings(
    record: &mut AppStateRecord,
    library: &ReaderStore,
    settings: app_core::PersistedAppState,
) {
    (record.font_family, record.font_pack) = typeface_for_record(library, settings.font_family);
    record.shell_orientation = settings.shell_orientation;
    record.reading_orientation = settings.reading_orientation;
    record.refresh_policy = settings.refresh_policy;
    record.font_size = settings.font_size;
    record.line_spacing = settings.line_spacing;
    record.font_weight = settings.font_weight;
    record.front_buttons = settings.front_buttons;
    record.alignment = proto::nvm::pack_clock_format(
        proto::nvm::pack_margins(
            proto::nvm::pack_alignment_and_image_mode(settings.alignment, settings.image_mode),
            settings.margins,
        ),
        settings.clock_format,
    );
}

/// The family byte and the font pack identity a saved record keeps for a
/// typeface byte (`TypeSettings::typeface`). The record names a pack by its
/// identity, since the pack's place in the list changes with the card.
/// Literata standing in for a saved pack the scan could not read is recorded
/// as that pack.
pub fn typeface_for_record(library: &ReaderStore, typeface: u8) -> (u8, u64) {
    match (
        display::font::typeface_from_u8(typeface),
        library.unlisted_font_pack(),
    ) {
        (Some((FontFamily::Custom, pack)), _) => {
            (FontFamily::Custom as u8, library.font_pack_identity(pack))
        }
        (Some((FontFamily::Literata, _)), Some(identity)) => (FontFamily::Custom as u8, identity),
        (Some((family, _)), _) => (family as u8, 0),
        (None, _) => (typeface, 0),
    }
}

/// The typeface byte a saved record names on this card. A record from
/// before packs were told apart names the pack in `CUSTOM.FNT`, or the
/// first one in a list known to be whole. A pack the list does not hold
/// reads as Literata.
pub fn typeface_of_record(library: &ReaderStore, record: &AppStateRecord) -> u8 {
    if record.font_family != FontFamily::Custom as u8 {
        return record.font_family;
    }
    let pack = if record.font_pack == 0 {
        library
            .font_pack_with_file(proto::font_pack::FONT_PACK_FILE)
            .or((library.font_list_whole() && library.font_pack_count() > 0).then_some(0))
    } else {
        library.font_pack_index(record.font_pack)
    };
    match pack {
        Some(pack) => display::font::typeface_to_u8(FontFamily::Custom, pack),
        None => FontFamily::Literata as u8,
    }
}

/// Keep the pack a saved record names when the list lacks it and the scan
/// could not read the whole folder, so the next save does not replace the
/// reader's choice with the Literata shown meanwhile.
pub fn hold_unlisted_font_pack(library: &mut ReaderStore, record: &AppStateRecord) {
    let unlisted = !library.font_list_whole()
        && record.font_family == FontFamily::Custom as u8
        && typeface_of_record(library, record) == FontFamily::Literata as u8;
    library.set_unlisted_font_pack(unlisted.then_some(record.font_pack));
}

/// Writes only global device and typography settings to `STATEA`/`STATEB`,
/// preserving the currently saved book identity and position on disk.
///
/// Refuses to write if reading `STATEA`/`STATEB` fails or sees only one
/// generation (`Err(())`), so an incomplete card read cannot overwrite a
/// newer generation's book pointer.
#[inline(never)]
pub fn store_global_settings(
    card: &mut impl Card,
    library: &ReaderStore,
    settings: app_core::PersistedAppState,
) -> bool {
    card.with_root(|root| {
        let mut record = match files::read_state_file_whole(root) {
            Ok(Some(existing)) => existing,
            Ok(None) => AppStateRecord::new(0),
            Err(()) => return Err(()),
        };
        if record.legacy_source_identity && (record.source_hash, record.source_size) != (0, 0) {
            let Some((hash, size)) = crate::library_sd::migrate_legacy_identity(
                root,
                record.source_hash,
                record.source_size,
            ) else {
                // Writing V5 clears the legacy-identity interpretation flag;
                // refuse rather than losing resume when the legacy identity
                // cannot be migrated to the current v8 catalog identity.
                return Err(());
            };
            record.source_hash = hash;
            record.source_size = size;
            record.legacy_source_identity = false;
        }
        apply_global_settings(&mut record, library, settings);
        files::write_state_file(root, record)
    })
    .ok()
    .is_some_and(|result| result.is_ok())
}

/// Writes only the global state file: which book is active, and the reader
/// settings that travel with it.
///
/// The last step of a book-open transaction. The book's own position file was
/// already written when it was last read, and the open resolved the position
/// from it, so rewriting it here would only copy it back onto itself.
#[inline(never)]
pub fn store_global_state(card: &mut impl Card, record: AppStateRecord) -> bool {
    card.with_root(|root| files::write_state_file(root, record))
        .ok()
        .is_some_and(|result| result.is_ok())
}

/// What a copy's stored place says, before any pagination exists to resolve
/// it against.
///
/// Two shapes because two things can be stored. A place names content and has
/// to be resolved once the book is paginated for this layout, which is the
/// point of it: the page it lands on depends on the layout, and the layout is
/// adopted by the open that reads this. A legacy position names a page under
/// whatever layout wrote it, which is all an older card holds.
#[derive(Clone, Copy, Debug)]
pub enum SavedPlace {
    Place {
        anchor: proto::anchor::ContentAnchor,
        /// Whether the content the anchor was resolved against is still the
        /// content of this copy. False demotes the anchor to a guess and
        /// leaves the progression to answer instead.
        exact: bool,
        progression: Option<u16>,
    },
    Page {
        chapter: u16,
        page: u32,
    },
    /// The card would not say what is stored. Not a place, and not the
    /// absence of one: the open takes its provisional page and the settle
    /// slices read again, under the same refusal budget as any other place
    /// the card refuses.
    Unreadable,
}

impl SavedPlace {
    /// Where to open while the place is still unresolved.
    ///
    /// For a place that is the spine item's first page: the item is known
    /// from the anchor, and which page inside it needs a pagination that this
    /// open has yet to build. [`resolve_place`] refines it once there is one.
    pub fn provisional(self) -> (u16, u32) {
        match self {
            Self::Place { anchor, .. } => (anchor.spine, 0),
            Self::Page { chapter, page } => (chapter, page),
            // Nothing is known about where the reader was. Callers ask this
            // only of a place that said something; the open keeps the page it
            // came in with rather than taking this one.
            Self::Unreadable => (0, 0),
        }
    }
}

/// The stored place for a catalog entry's copy, or the page an older card
/// holds for it.
///
/// Reads the place first and falls back to the page-keyed position, so a card
/// written by earlier firmware resumes where it left off. The next save
/// publishes a place.
#[inline(never)]
pub fn load_place(card: &mut impl Card, library: &ReaderStore, index: usize) -> Option<SavedPlace> {
    let entry = library.catalog_entry(index)?;
    let identity = (entry.source_hash, entry.byte_size);
    card.with_root(|root| {
        let (at, path, display_name, cat_copy_id) = record_location(root, index, identity)?;
        let key = proto::cache::cache_key_from(identity.0);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: at,
            locator: path.as_str(),
        };
        let copy_id = library.staged_copy_id(index, identity).or(cat_copy_id);
        if let Some(id) = copy_id {
            match files::read_place(root, id) {
                files::PlaceRead::Found(place) => {
                    // Against the copy's content, so a book that moved keeps
                    // its exact place: a move changes the locator and nothing
                    // else, and the anchor exists to survive exactly that.
                    let now = files::place_source_for(entry.byte_size);
                    return Some(SavedPlace::Place {
                        anchor: place.anchor,
                        exact: place.describes(&now),
                        progression: place.progression,
                    });
                }
                // Falling through to the page-keyed position here would take
                // a layout-specific page, or nothing, over an exact place the
                // card is holding and would hand over on the next look.
                files::PlaceRead::Fault => return Some(SavedPlace::Unreadable),
                files::PlaceRead::Absent => {}
            }
        }
        files::read_position_file_or_legacy(root, &owner, display_name.as_str(), entry.byte_size)
            .map(|(chapter, page)| SavedPlace::Page { chapter, page })
    })
    // A session that would not open is the same answer as a place that would
    // not read, and the same remedy: look again on a later slice.
    .unwrap_or(Some(SavedPlace::Unreadable))
}

/// The stored display `(chapter, page)` for a catalog entry's copy, read from
/// its per-copy place or per-book position file.
///
/// Used on wake and before sleep when the book has not been opened: the
/// per-copy place carries the chapter and page it was saved from, and an
/// older card without a place carries the page-keyed position file. Returning
/// `None` only when neither per-book record yields a position keeps the
/// per-book record authoritative when the global state mirror lags behind it.
///
/// The place's page is checked against the book index, since Home divides by
/// that index's page total: see [`page_for_the_index`].
#[inline(never)]
pub fn load_position(
    card: &mut impl Card,
    library: &ReaderStore,
    index: usize,
) -> Option<(u16, u32)> {
    let entry = library.catalog_entry(index)?;
    let identity = (entry.source_hash, entry.byte_size);
    card.with_root(|root| {
        let (at, path, display_name, cat_copy_id) = record_location(root, index, identity)?;
        let key = proto::cache::cache_key_from(identity.0);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: at,
            locator: path.as_str(),
        };
        let copy_id = library.staged_copy_id(index, identity).or(cat_copy_id);
        if let Some(id) = copy_id {
            match files::read_place(root, id) {
                files::PlaceRead::Found(place) => {
                    let now = files::place_source_for(entry.byte_size);
                    if place.describes(&now) {
                        if let Some(position) = place.position {
                            let index = files::read_v2_book_pagination(root, &owner, identity);
                            return Some(page_for_the_index(position, place.progression, index));
                        }
                    }
                }
                files::PlaceRead::Fault => return None,
                files::PlaceRead::Absent => {}
            }
        }
        files::read_position_file_or_legacy(root, &owner, display_name.as_str(), entry.byte_size)
    })
    .ok()
    .flatten()
}

/// The `(chapter, page)` Home shows for a place, against the book index
/// stored for it.
///
/// The saved page stands when that index counts pages the same way, partial
/// or not: a build appends, so page numbers already counted do not move. A
/// card moved between an X4 and an X3, or an index built after a layout
/// change, counts them differently. The chapter is a TOC entry and stands
/// either way; the page becomes the place's progression through the index's
/// total when the index is complete, and zero otherwise, since a partial
/// total is a floor and not the book's length.
pub fn page_for_the_index(
    position: proto::nvm::PlacePage,
    progression: Option<u16>,
    index: Option<files::BookPagination>,
) -> (u16, u32) {
    let page = match index {
        Some(index) if index.layout == position.layout => position.page,
        Some(index) if index.complete => progression.map_or(0, |at| {
            proto::anchor::decode_progression(at, index.total_pages)
        }),
        _ => 0,
    };
    (position.chapter, page)
}

/// What a stored place asks the open to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceTarget {
    /// The page the place resolves to.
    Page(u32),
    /// The index stops before the place. Build at least this far and ask
    /// again: a progressive build stops once it covers the page it was asked
    /// for, and the page a place names is not known until the pagination
    /// holding it exists.
    Extend(u32),
    /// Nothing better than where the open already is, and looking again will
    /// not change that.
    Keep,
    /// The card would not answer. Says nothing about the place, so the place
    /// keeps waiting: a refused read is the one case where trying later is
    /// the whole remedy.
    Unavailable,
}

/// The page a stored place opens at, once the book is paginated for the
/// layout this open adopted.
///
/// Has to run after the index is resident and cannot run before: the index
/// that names sections and their start pages is the one thing that says where
/// an anchor falls, and it belongs to a layout. Resolving against the index
/// that happened to be in RAM would answer with another book's geometry, or
/// with this book's under the settings the reader just left.
#[inline(never)]
pub fn resolve_place(
    card: &mut impl Card,
    library: &ReaderStore,
    index: usize,
    place: SavedPlace,
) -> PlaceTarget {
    // The one place that reads the card again rather than resolving what it
    // was handed. The refusal budget above this bounds the asking.
    let place = match place {
        SavedPlace::Unreadable => match load_place(card, library, index) {
            Some(SavedPlace::Unreadable) | None => return PlaceTarget::Unavailable,
            Some(read) => read,
        },
        read => read,
    };
    let SavedPlace::Place {
        anchor,
        exact,
        progression,
    } = place
    else {
        return PlaceTarget::Keep;
    };
    let partial = library.book_index_is_partial();
    if !exact {
        // The content changed under the copy, so the anchor is a guess. A
        // progression is a fraction of the whole book and needs the whole
        // book's length: against a half-built index it would put the reader
        // at page 5 of 10 when it meant page 100 of 200.
        if let (Some(progression), false) = (progression, partial) {
            let total = library.advertised_page_count();
            let page = decode_progression(progression, total);
            slog!(
                "restore: the source changed; resuming near {}/{}",
                page,
                total
            );
            return PlaceTarget::Page(page);
        }
        // Publication order carries the rest. The spine item the place was in
        // survives an edit better than an offset into it does, so the reader
        // opens at the top of it rather than at the top of the book. An item
        // that renders nothing, such as the empty chapter a jump armed this
        // for, starts where the text after it does.
        return match library.first_page_at_or_after_spine(anchor.spine) {
            Some(page) => {
                slog!(
                    "restore: the source changed and no whole-book length is known; \
                     resuming at spine {}",
                    anchor.spine
                );
                PlaceTarget::Page(page)
            }
            // That item is past what this index reaches, so build toward it.
            None if partial => PlaceTarget::Extend(library.advertised_page_count()),
            // No text at or after it in the whole book: it starts on the last
            // page, as `ReaderStore::page_for_spine` answers.
            None => PlaceTarget::Page(library.advertised_page_count().saturating_sub(1)),
        };
    }
    // None of these three looked at the book. A row that is not staged yet
    // and an index with no sections in it are states that pass, so they are
    // unavailable rather than answers about the place.
    let Some(entry) = library.catalog_entry(index) else {
        return PlaceTarget::Unavailable;
    };
    let identity = (entry.source_hash, entry.byte_size);
    let Some(section) = library.section_for_anchor(anchor) else {
        return PlaceTarget::Unavailable;
    };
    let Some(record) = library.book_section(section) else {
        return PlaceTarget::Unavailable;
    };
    // When the index is partial and the anchor falls beyond the last built
    // section, extend pagination before resolving. An anchor in that
    // section's own spine item is built text unless the section was cut
    // short: the walk suspends only at spine boundaries. The section ceiling
    // cuts an item without flagging its last record; past it, the anchor
    // resolves onto that record's last page.
    if partial
        && section + 1 >= library.book_section_count()
        && (anchor.spine > record.spine || record.partial)
    {
        return PlaceTarget::Extend(library.advertised_page_count());
    }
    let resolved = card
        .with_root(|root| {
            let (at, path, _, _) = record_location(root, index, identity)?;
            let key = proto::cache::cache_key_from(identity.0);
            let owner = proto::cache::CacheOwner {
                key: key.as_str(),
                root: at,
                locator: path.as_str(),
            };
            // By section, not by spine. One spine item can hold several sections,
            // and the file is named for the section; the header checks then
            // confirm the file is this item of this copy under this layout.
            let within = files::page_of_anchor_in_section(
                root,
                &owner,
                library,
                identity,
                record.section,
                anchor,
            )?;
            Some(record.start_page.saturating_add(u32::from(within)))
        })
        .ok()
        .flatten();
    match resolved {
        Some(page) => {
            // Log successful place resolution telemetry.
            bench_log!(
                "bench: storage_place index={} spine={} offset={} section={} page={} t_ms={}",
                index,
                anchor.spine,
                anchor.offset,
                record.section,
                page,
                Instant::now().as_millis(),
            );
            PlaceTarget::Page(page)
        }
        // Section anchors could not be read; retry later.
        None => PlaceTarget::Unavailable,
    }
}

/// Load the book's full chapter list from TOC.BIN into the reader's section
/// buffer for the Chapters overview, starting at `window_start`.
#[inline(never)]
pub fn load_chapters_into_store(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    window_start: usize,
) -> bool {
    let Some(entry) = library.catalog_entry(index) else {
        return false;
    };
    let source_identity = (entry.source_hash, entry.byte_size);
    let key = proto::cache::cache_key_from(source_identity.0);
    // The chapters view opens for the loaded book, whose locator is
    // resident; a row with no resident locator has no provable directory.
    let Some((at, path)) = book_locator(library, index) else {
        return false;
    };
    card.with_root(|root| {
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: at,
            locator: path.as_str(),
        };
        files::load_v2_toc_into_text(root, &owner, source_identity, library, window_start)
    })
    .unwrap_or(false)
}

/// Load the visible rows of a collapsed Contents viewport when no single
/// 256-record interval can contain them all.
fn load_sparse_chapters_into_store(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    chapters: &[u16],
) -> bool {
    let Some(entry) = library.catalog_entry(index) else {
        return false;
    };
    let source_identity = (entry.source_hash, entry.byte_size);
    let key = proto::cache::cache_key_from(source_identity.0);
    let Some((at, path)) = book_locator(library, index) else {
        return false;
    };
    card.with_root(|root| {
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: at,
            locator: path.as_str(),
        };
        files::load_v2_toc_sparse_into_text(root, &owner, source_identity, library, chapters)
    })
    .unwrap_or(false)
}

/// The TOC viewport that a catalog scan borrows the text arena from.
pub(crate) struct CatalogTocWindow {
    start: usize,
    sparse: heapless::Vec<u16, { reader_cache::store::TOC_SPARSE_CAPACITY }>,
}

impl CatalogTocWindow {
    pub(crate) fn capture(library: &ReaderStore) -> Option<Self> {
        if !library.text_holds_toc() {
            return None;
        }
        Some(Self {
            start: library.toc_window_start(),
            sparse: heapless::Vec::from_slice(library.toc_sparse_indices()).ok()?,
        })
    }

    #[inline(never)]
    pub(crate) fn restore(self, card: &mut impl Card, library: &mut ReaderStore) {
        if library.text_holds_toc() {
            return;
        }
        // The catalog may have reordered rows. Use the retained book owner,
        // not the new row at the old book index. A followed move updates the
        // loaded snapshot during the scan.
        let Some(book) = library.loaded_book_snapshot() else {
            return;
        };
        let Ok(path) = LibraryPath::parse(book.path) else {
            return;
        };
        let source_identity = book.identity;
        let key = proto::cache::cache_key_from(source_identity.0);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: book.root,
            locator: path.as_str(),
        };
        let restored = card
            .with_root(|root| {
                if self.sparse.is_empty() {
                    files::load_v2_toc_into_text(root, &owner, source_identity, library, self.start)
                } else {
                    files::load_v2_toc_sparse_into_text(
                        root,
                        &owner,
                        source_identity,
                        library,
                        &self.sparse,
                    )
                }
            })
            .unwrap_or(false);
        if !restored {
            slog!("storage: catalog refresh could not restore the Contents window");
        }
    }
}

/// The resident reading section that a catalog scan borrows the text arena from.
pub(crate) struct CatalogReadingSection {
    start_page: u32,
}

/// Whether a suspended progressive build still belongs to the currently loaded
/// book owner, layout, and resident section table.
pub fn build_walk_is_live(
    library: &ReaderStore,
    background_book_id: Option<u32>,
    scratch: Option<&ReaderCacheScratch<'_>>,
) -> bool {
    let Some(book_id) = background_book_id else {
        return false;
    };
    if library.loaded_reader_row(book_id).is_none() {
        return false;
    }
    let Some(book) = library.loaded_book_snapshot() else {
        return false;
    };
    let Some(resume) = scratch.and_then(|s| s.resume) else {
        return false;
    };
    resume.source_identity == book.identity
        && resume.layout == library.layout_key()
        && library.book_sections.len() == usize::from(resume.section_count)
}

impl CatalogReadingSection {
    fn capture(library: &ReaderStore) -> Option<Self> {
        if library.text_holds_toc()
            || library.reader_status() != BookLoadStatus::Ready
            || library.page_count() == 0
            || !library.book_cache_ready()
        {
            return None;
        }
        library.loaded_book_snapshot()?;
        Some(Self {
            start_page: library.current_section_start_page,
        })
    }

    #[inline(never)]
    fn restore(self, card: &mut impl Card, library: &mut ReaderStore, walk_is_live: bool) -> bool {
        // A scan that failed before borrowing the text arena (for example, an
        // unreadable card mount) leaves the resident reading section intact.
        if library.text_holds_toc()
            || library.reader_status() != BookLoadStatus::Ready
            || library.page_count() > 0
        {
            return true;
        }
        if !library.book_cache_ready() {
            return false;
        }
        // Use the retained loaded owner (which `follow_move` updates on a
        // verified move, along with any carried pagination cache).
        let Some(book) = library.loaded_book_snapshot() else {
            return false;
        };
        let Ok(path) = LibraryPath::parse(book.path) else {
            return false;
        };
        let key = proto::cache::cache_key_from(book.identity.0);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: book.root,
            locator: path.as_str(),
        };
        let check_unfinished = library.book_index_is_partial() && !walk_is_live;
        let restored = card
            .with_root(|root| {
                if check_unfinished
                    && files::v2_book_index_unfinished(root, &owner, book.identity, library)
                        != Some(false)
                {
                    return false;
                }
                matches!(
                    files::load_v2_section_by_global_page(
                        root,
                        &owner,
                        book.identity,
                        self.start_page,
                        library,
                    ),
                    CacheLoadResult::Hit { .. }
                )
            })
            .unwrap_or(false);
        if restored {
            // `load_v2_section_by_global_page` verified the directory's claim
            // for `owner`, so adopt `key` even when `follow_move` cleared it
            // after a transient claim-lookup fault during a move carry.
            library.set_cache_key(key.as_str());
        } else {
            library.clear_lines();
            slog!("storage: catalog refresh could not restore the resident reading section");
        }
        restored
    }
}

/// The Contents window or reading section that a catalog scan borrows the text arena from.
pub(crate) enum CatalogArenaState {
    Toc(CatalogTocWindow),
    Reading(CatalogReadingSection),
}

impl CatalogArenaState {
    pub(crate) fn capture(library: &ReaderStore) -> Option<Self> {
        if let Some(toc) = CatalogTocWindow::capture(library) {
            return Some(Self::Toc(toc));
        }
        CatalogReadingSection::capture(library).map(Self::Reading)
    }

    pub(crate) fn restore(
        self,
        card: &mut impl Card,
        library: &mut ReaderStore,
        walk_is_live: bool,
    ) -> bool {
        match self {
            Self::Toc(toc) => {
                toc.restore(card, library);
                true
            }
            Self::Reading(section) => section.restore(card, library, walk_is_live),
        }
    }
}

/// Resolve a chapter's TOC record independently of collapsed viewport state.
/// Unlike `ensure_toc_window`, this cannot evict the selected entry just
/// before `JumpChapter` reads its spine and page.
pub fn ensure_toc_chapter(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    chapter: usize,
) -> bool {
    // The section text arena may still contain a reading page if a jump
    // superseded LoadChapters. The full on-disk count outlives that arena;
    // overview_chapter_count() would see only the 128 resident entries.
    if !library.loaded_catalog_row_matches(index)
        || chapter >= usize::from(library.chapter_count_for_ui())
    {
        return false;
    }
    if library.toc_record_loaded(chapter) {
        return true;
    }
    let start = chapter.saturating_sub(reader_cache::store::TOC_WINDOW_CAPACITY / 2);
    load_chapters_into_store(card, library, index, start) && library.toc_record_loaded(chapter)
}

fn is_toc_chapter_visible(
    library: &ReaderStore,
    chapter: usize,
    current_parent: &mut Option<u16>,
    chapters_expanded: Option<u16>,
) -> bool {
    let is_sub = library.is_chapter_subsection(chapter);
    if !is_sub {
        *current_parent = Some(chapter as u16);
    }
    !is_sub || (chapters_expanded.is_some() && chapters_expanded == *current_parent)
}

#[expect(clippy::too_many_arguments)] // Card, store, book index, viewport range, expansion state, and totals.
fn ensure_toc_viewport_with_total(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    start_visible: usize,
    visible_rows: usize,
    chapters_expanded: Option<u16>,
    aligned: bool,
    total: usize,
    visible_total: usize,
) -> bool {
    if visible_rows > reader_cache::store::TOC_SPARSE_CAPACITY {
        return false;
    }
    if total == 0 || visible_rows == 0 || visible_total == 0 {
        return true;
    }

    let start_visible = if aligned {
        app_core::clamp_page_start(start_visible, visible_total, visible_rows)
    } else {
        start_visible.min(visible_total - 1)
    };
    let end_visible = (start_visible + visible_rows).min(visible_total);

    let mut current_visible = 0usize;
    let mut current_parent = None;
    let mut c_first = 0usize;
    let mut c_last = 0usize;
    let mut found_first = false;
    let mut visible_indices = [0u16; reader_cache::store::TOC_SPARSE_CAPACITY];
    let mut visible_len = 0usize;

    for c in 0..total {
        if is_toc_chapter_visible(library, c, &mut current_parent, chapters_expanded) {
            if current_visible >= start_visible && current_visible < end_visible {
                if !found_first {
                    c_first = c;
                    found_first = true;
                }
                c_last = c;
                if visible_len < visible_indices.len() {
                    visible_indices[visible_len] = c as u16;
                    visible_len += 1;
                }
            }
            current_visible += 1;
        }
    }

    if !found_first {
        return true;
    }

    let visible_span = c_last.saturating_sub(c_first) + 1;
    if visible_span > reader_cache::store::TOC_WINDOW_CAPACITY {
        let indices = &visible_indices[..visible_len];
        return library.toc_sparse_covers(indices)
            || load_sparse_chapters_into_store(card, library, index, indices);
    }
    if library.toc_window_covers(c_first, visible_span) {
        return true;
    }

    let target_start = if visible_span <= reader_cache::store::TOC_WINDOW_CAPACITY {
        let slack = (reader_cache::store::TOC_WINDOW_CAPACITY - visible_span) / 2;
        c_first.saturating_sub(slack)
    } else {
        c_last.saturating_sub(reader_cache::store::TOC_WINDOW_CAPACITY - 1)
    };

    load_chapters_into_store(card, library, index, target_start)
}

/// Ensure TOC records covering `start_visible..start_visible + visible_rows`
/// (taking collapsed subsections into account) are loaded into `library`.
/// When `aligned` is `true`, `start_visible` is clamped to an aligned
/// `visible_rows` boundary matching [`ui::render::render_chapters`] in
/// `TouchFirst` mode.
///
/// Requires `visible_rows <= reader_cache::store::TOC_SPARSE_CAPACITY`; requests
/// exceeding that capacity are refused (`false`) before reading the card.
pub fn ensure_toc_viewport(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    start_visible: usize,
    visible_rows: usize,
    chapters_expanded: Option<u16>,
    aligned: bool,
) -> bool {
    if !library.loaded_catalog_row_matches(index) {
        return false;
    }
    if visible_rows > reader_cache::store::TOC_SPARSE_CAPACITY {
        return false;
    }
    if library.overview_chapter_count() == 0 || visible_rows == 0 {
        return true;
    }
    let total = usize::from(library.chapter_count_for_ui());
    let mut visible_total = 0usize;
    let mut current_parent = None;
    for c in 0..total {
        if is_toc_chapter_visible(library, c, &mut current_parent, chapters_expanded) {
            visible_total += 1;
        }
    }
    ensure_toc_viewport_with_total(
        card,
        library,
        index,
        start_visible,
        visible_rows,
        chapters_expanded,
        aligned,
        total,
        visible_total,
    )
}

/// Ensures the TOC window covering the visible items around `selection` is loaded,
/// taking collapsed subsections into account. Reloads from TOC.BIN only on a miss.
pub fn ensure_toc_window(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    selection: usize,
    chapters_expanded: Option<u16>,
    portrait: bool,
) -> bool {
    if !library.loaded_catalog_row_matches(index) {
        return false;
    }
    if library.overview_chapter_count() == 0 {
        return true;
    }
    let total = usize::from(library.chapter_count_for_ui());
    let mut visible_total = 0usize;
    let mut selected_visible = 0usize;
    let mut expanded_parent_visible = None;
    let mut expanded_children = 0usize;
    let mut current_parent = None;
    for c in 0..total {
        if is_toc_chapter_visible(library, c, &mut current_parent, chapters_expanded) {
            if chapters_expanded == Some(c as u16) && !library.is_chapter_subsection(c) {
                expanded_parent_visible = Some(visible_total);
            } else if expanded_parent_visible.is_some() && current_parent == chapters_expanded {
                expanded_children += 1;
            }
            if c <= selection {
                selected_visible = visible_total;
            }
            visible_total += 1;
        }
    }
    if visible_total == 0 {
        return true;
    }

    let selected = selected_visible.min(visible_total - 1);
    let (start_visible, max_rows) = app_core::bezel_toc_viewport(
        selected,
        visible_total,
        ui::render::toc_visible_rows(portrait),
        expanded_parent_visible.map(|parent| (parent, expanded_children)),
    );
    ensure_toc_viewport_with_total(
        card,
        library,
        index,
        start_visible,
        max_rows,
        chapters_expanded,
        false,
        total,
        visible_total,
    )
}

#[inline(never)]
pub fn store_wifi_credentials(
    card: &mut impl Card,
    record: proto::nvm::WifiCredentialsRecord,
) -> bool {
    card.with_root(|root| files::write_wifi_file(root, record).is_ok())
        .unwrap_or(false)
}

#[inline(never)]
pub fn store_wifi_ap_hint(card: &mut impl Card, record: proto::nvm::WifiApHintRecord) -> bool {
    card.with_root(|root| files::write_wifi_hint_file(root, record).is_ok())
        .unwrap_or(false)
}

#[inline(never)]
pub fn load_wifi_ap_hint(card: &mut impl Card) -> Option<proto::nvm::WifiApHintRecord> {
    // Not point-free: passing the function directly fixes its `Directory`
    // lifetime to one region, and `with_root` needs a `for<'a>` caller.
    #[allow(clippy::redundant_closure)]
    card.with_root(|root| files::read_wifi_hint_file(root))
        .ok()
        .flatten()
}

#[inline(never)]
pub fn forget_wifi_credentials(card: &mut impl Card) -> bool {
    // Not point-free: passing the function directly fixes its `Directory`
    // lifetime to one region, and `with_root` needs a `for<'a>` caller.
    #[allow(clippy::redundant_closure)]
    card.with_root(|root| files::delete_wifi_file(root))
        .unwrap_or(false)
}

/// Delete one catalog row's rebuildable cache (sections, BOOK/TOC/COVER and
/// the content stream), keeping its position files and catalog entry. The
/// row's identity is checked against the cache header before anything is
/// deleted, so a stale index or a key collision clears nothing. When the
/// cleared book is the resident one, the loaded state drops with it and the
/// next open takes the ordinary cache-miss rebuild path instead of
/// answering from RAM.
#[inline(never)]
pub fn clear_book_cache(card: &mut impl Card, library: &mut ReaderStore, index: u16) -> bool {
    let index = index as usize;
    let resolved = match library.catalog_entry(index) {
        Some(entry) => Some((
            proto::cache::cache_key_from(entry.source_hash),
            entry.source_hash,
            entry.byte_size,
        )),
        // The row is neither the open book nor inside the resident list
        // window, so read it off the card directly rather than through
        // `load_active_entry`, which would publish it as the active entry and
        // evict the open book's.
        None => crate::library_sd::read_row_cache_identity(card, index),
    };
    let Some((cache_key, source_hash, source_size)) = resolved else {
        return false;
    };
    // Whether the delete ran at all, and whether it left nothing behind. The
    // two differ: a refusal touches nothing, while a partial pass can take
    // BOOK.BIN and stall on a section, and the resident state has to be
    // dropped in that case as surely as in the clean one.
    let (attempted, cleared) = card
        .with_root(|root| {
            // The row is a specific book, so its exact ownership is checkable
            // where the sweep's is not: a full 32-bit twin passes the header
            // identity test below, and without this gate the wrong row could
            // clear the claim holder's cache. Unclaimed directories fall through
            // to the identity test, which is all pre-claim caches ever had.
            if let Some((at, path, _, _)) = record_location(root, index, (source_hash, source_size))
            {
                let owner = proto::cache::CacheOwner {
                    key: cache_key.as_str(),
                    root: at,
                    locator: path.as_str(),
                };
                match files::cache_dir_claim(root, &owner) {
                    files::ClaimState::MineActive
                    | files::ClaimState::MineReleased
                    | files::ClaimState::Unclaimed => {}
                    files::ClaimState::OtherActive
                    | files::ClaimState::OtherReleased
                    | files::ClaimState::Fault => return (false, false),
                }
            }
            match files::read_cache_header(root, cache_key.as_str()) {
                files::CacheHeader::Present(header) => {
                    if header.source_hash != source_hash || header.source_size != source_size {
                        // Whatever sits under this key is not this book's cache;
                        // refuse rather than delete another book's data.
                        return (false, false);
                    }
                }
                // An index that will not read cannot say whose cache this is, and
                // a key is 28 bits of hash — a collision is a case the format
                // admits. Fail closed: a corrupt or briefly unreadable BOOK.BIN
                // belonging to another book must not be answered by deleting it.
                files::CacheHeader::Unreadable => return (false, false),
                // No index at all is different. Nothing usable is there for
                // anyone, so sweeping the shells a truncated pass left behind
                // costs the colliding book nothing it had not already lost — and
                // its position files are never swept regardless.
                files::CacheHeader::Absent => {}
            }
            //
            // The delete reports on every file it was supposed to remove, not
            // just the index: a pass that took BOOK.BIN but stalled on a section
            // has freed no space and left a directory the sweep will keep
            // tripping over, and telling the user "cache cleared" for that is a
            // lie they cannot check.
            let emptied = files::empty_cache_dir(root, cache_key.as_str());
            (
                true,
                emptied
                    && matches!(
                        files::read_cache_header(root, cache_key.as_str()),
                        files::CacheHeader::Absent
                    ),
            )
        })
        .unwrap_or((false, false));
    // Keyed on the attempt, not the verdict. A half-finished delete leaves
    // the resident sections, index, and TOC describing files that are
    // already gone, and answering the next read from that RAM would strand
    // the reader on a section crossing. The failed clear needs a rebuild anyway.
    if attempted && library.loaded_index == Some(index) {
        library.forget_loaded_book();
        library.clear_book_index();
        library.clear_lines();
        library.clear_toc();
        library.clear_toc_total();
        library.set_text_holds_toc(false);
        library.set_reader_status(BookLoadStatus::Empty);
    }
    cleared
}

#[inline(never)]
pub fn load_wifi_credentials(card: &mut impl Card) -> Option<proto::nvm::WifiCredentialsRecord> {
    // Not point-free: passing the function directly fixes its `Directory`
    // lifetime to one region, and `with_root` needs a `for<'a>` caller.
    #[allow(clippy::redundant_closure)]
    card.with_root(|root| files::read_wifi_file(root))
        .ok()
        .flatten()
}

/// Kept out of line for the same stack discipline as the store side.
#[inline(never)]
pub fn load_app_state(card: &mut impl Card) -> Option<AppStateRecord> {
    // Not point-free: the generic fn item fails the closure's HRTB check.
    #[allow(clippy::redundant_closure)]
    card.with_root(|root| files::read_state_file(root))
        .ok()
        .flatten()
}

/// Load persisted frontlight brightness and warmth, if stored on the card.
#[inline(never)]
pub fn load_frontlight(card: &mut impl Card) -> Option<proto::nvm::FrontlightRecord> {
    #[allow(clippy::redundant_closure)]
    card.with_root(|root| files::read_frontlight_file(root))
        .ok()
        .flatten()
}

/// Persist dual-channel frontlight brightness and warmth to `/READER/LIGHTA.BIN` / `LIGHTB.BIN`.
#[inline(never)]
pub fn store_frontlight(card: &mut impl Card, record: proto::nvm::FrontlightRecord) -> bool {
    card.with_root(|root| store_frontlight_in_root(root, record))
        .unwrap_or(false)
}

/// Persist dual-channel frontlight brightness and warmth inside an open root
/// directory.
pub fn store_frontlight_in_root<D: embedded_sdmmc::BlockDevice>(
    root: &crate::card::Root<'_, D>,
    record: proto::nvm::FrontlightRecord,
) -> bool {
    files::write_frontlight_file(root, record).is_ok()
}

/// List the card's font packs in the store, reading only their headers.
/// The result has a bit set for each place in the list that names the same
/// pack as before. The layout's faces stay as they are: a place that now
/// names another pack is a lost typeface, not a new one to load.
///
/// A card that refuses a read is asked once more, since a pack missed here
/// costs the reader the typeface they chose. When it still will not answer
/// for the whole folder, the list stays as it is. With no list yet, as at
/// boot, the packs it did read are better than none.
#[inline(never)]
pub fn scan_font_packs(
    card: &mut impl Card,
    library: &mut ReaderStore,
    #[cfg_attr(not(feature = "outline-fonts"), allow(unused_variables))] fonts: &mut MetricCache,
) -> u8 {
    if display::font::builtin_custom_available() {
        slog!(
            "font: builtin custom '{}' identity={:016x}",
            display::font::builtin_custom_name(),
            display::font::builtin_custom_identity()
        );
        library.set_font_list_whole(true);
        return library.set_custom_font(
            Some(display::font::builtin_custom_name()),
            display::font::builtin_custom_identity(),
            &[],
        );
    }
    let mut packs = [FontPackEntry::default(); MAX_FONT_PACKS];
    let listed = library.font_pack_count() > 0;
    #[cfg(feature = "outline-fonts")]
    let mut staged_families: Option<crate::outline_fonts::ScannedFamilies> = None;
    let scan = {
        let mut ask = || {
            #[cfg(feature = "outline-fonts")]
            {
                staged_families = None;
            }
            card.with_root(|root| {
                // Finish a font swap that lost power part way. Until it is done
                // its pack may have no name to list, which is not a removal.
                let settled = upload_store::font_slot::settle(root);
                if let Err(error) = settled {
                    slog!("font: swap not finished: {:?}", error);
                }
                let mut scan = files::scan_font_packs(root, &mut packs)?;
                scan.unread |= settled.is_err();
                // When the old list is going to stay, so must the families in it.
                #[cfg(feature = "outline-fonts")]
                if let Some(fonts) = fonts.outline_fonts().filter(|_| !scan.unread || !listed) {
                    match fonts.scan_families(root) {
                        Ok(families) => {
                            scan.unread |= families.unread();
                            scan.count = families.list_after(scan.count, &mut packs);
                            staged_families = Some(families);
                        }
                        Err(_) => scan.unread = true,
                    }
                }
                Ok(scan)
            })
            .unwrap_or(Err(()))
        };
        match ask() {
            Ok(scan) if !scan.unread => Ok(scan),
            _ => ask(),
        }
    };
    let count = match scan {
        Ok(scan) if !scan.unread || !listed => {
            #[cfg(feature = "outline-fonts")]
            if let (Some(fonts), Some(families)) = (fonts.outline_fonts(), staged_families) {
                fonts.commit_scan(families);
            }
            #[cfg(feature = "outline-fonts")]
            let left_out = fonts.outline_off();
            #[cfg(not(feature = "outline-fonts"))]
            let left_out = false;
            library.set_font_list_whole(!scan.unread && !left_out);
            scan.count
        }
        _ => {
            slog!("font: the card would not list its packs");
            return library.every_font_place();
        }
    };
    for pack in &packs[..count] {
        slog!(
            "font: pack {} identity={:016x}",
            pack.file.as_str(),
            pack.identity
        );
    }
    if count == 0 {
        slog!("font: no custom font pack");
    }
    let kept = library.set_font_packs(&packs[..count]);
    // The whole folder was read, so a held pack that is not listed is gone.
    if let Some(identity) = library.unlisted_font_pack() {
        let listed = count > 0 && (identity == 0 || library.font_pack_index(identity).is_some());
        if library.font_list_whole() && !listed {
            library.set_unlisted_font_pack(None);
        }
    }
    kept
}

/// Make the faces of the layout's pack resident when the layout is set in
/// one. A pack that cannot be read leaves the Custom typeface unavailable,
/// and pages are then measured and drawn in the built-in fallback.
#[inline(never)]
pub fn load_layout_font_pack(
    card: &mut impl Card,
    library: &mut ReaderStore,
    #[cfg_attr(not(feature = "outline-fonts"), allow(unused_variables))] fonts: &mut MetricCache,
) {
    #[cfg(feature = "outline-fonts")]
    if crate::outline_fonts::load_layout_family(card, library, fonts) {
        return;
    }
    if library.custom_font_faces_wanted().is_none() {
        return;
    }
    let loaded = card
        .with_root(|root| files::load_layout_font_pack(root, library))
        .unwrap_or(false);
    if !loaded {
        slog!("font: pack {} cannot be read", library.type_settings().pack);
    }
}

/// Adopt a reading layout, with the faces of its font pack. Every layout
/// the storage task adopts goes through here, so a page is not measured or
/// drawn with the faces of another pack.
///
/// The faces are asked for once, when the layout is set. Reading a pack
/// the card first refused on a later command would count the pages again
/// under the page number the reader holds.
pub fn adopt_layout(
    card: &mut impl Card,
    library: &mut ReaderStore,
    fonts: &mut MetricCache,
    settings: TypeSettings,
    portrait: bool,
) {
    if library.set_layout(settings, portrait) {
        load_layout_font_pack(card, library, fonts);
    }
}

/// Make the name of the pack at `pack` resident, for a view that shows it.
#[inline(never)]
pub fn load_font_pack_name(
    card: &mut impl Card,
    library: &mut ReaderStore,
    #[cfg_attr(not(feature = "outline-fonts"), allow(unused_variables))] fonts: &mut MetricCache,
    pack: u8,
) {
    if library.font_pack_name_is_for(pack) || pack >= library.font_pack_count() {
        return;
    }
    #[cfg(feature = "outline-fonts")]
    if let Some(name) = fonts
        .outline_fonts()
        .and_then(|fonts| fonts.name_of(library.font_pack_identity(pack)))
    {
        library.set_font_pack_name(pack, name);
        return;
    }
    let _ = card.with_root(|root| files::load_font_pack_name(root, library, pack));
}

/// Track the chapter for the page just rendered while reading, past the
/// reducer's 128-chapter `sd_chapter_for_page` cap. Cheap in-RAM resolve every
/// render; only touches SD (a 48-byte TOC title read) when the chapter actually
/// changes. Returns the new uncapped chapter so the caller can forward it to the
/// reducer, else `None` when nothing changed (or the chapter map is not
/// resident, e.g. a built-in book).
#[inline(never)]
pub fn track_reading_chapter(
    card: &mut impl Card,
    global_page: u32,
    library: &mut ReaderStore,
) -> Option<u16> {
    if !library.chapter_start_ready() {
        return None;
    }
    let current = library.current_chapter_for_page(global_page);
    if current == library.current_chapter() {
        return None;
    }
    let index = library.loaded_index?;
    load_chapter_title(card, index, current, library);
    Some(current)
}

/// Read a chapter's title from the book's TOC.BIN and make it the resident
/// current chapter. Used at boot restore (so wake-to-Home names the chapter
/// before the book is opened) and on reading renders when the chapter changes.
/// Tags the title with the book's source identity; a colophon shows it only for
/// that book.
#[inline(never)]
pub fn load_chapter_title(
    card: &mut impl Card,
    index: usize,
    chapter: u16,
    library: &mut ReaderStore,
) {
    let Some(entry) = library.catalog_entry(index) else {
        return;
    };
    let source_identity = (entry.source_hash, entry.byte_size);
    let cache_key = proto::cache::cache_key_from(source_identity.0);
    // A book with no locator is not found, the same as one whose title would
    // not read: either way the fallback below runs.
    let found = match book_locator(library, index) {
        Some((at, path)) => card
            .with_root(|root| {
                let owner = proto::cache::CacheOwner {
                    key: cache_key.as_str(),
                    root: at,
                    locator: path.as_str(),
                };
                files::read_v2_toc_chapter_title(root, &owner, source_identity, chapter, library)
            })
            .unwrap_or(false),
        None => false,
    };
    if !found {
        // Tag the source even on a miss so a stale title from another book is
        // never shown; the colophon falls back to a numeral for this chapter.
        library.set_current_chapter(chapter, "", source_identity);
    }
}

/// Read the book's total page count from its V2 index header at boot restore so
/// the Home progress bar has a denominator before the book is opened. Returns 0
/// if unavailable (caller leaves the bar on its fallback). The count stands
/// when it was made in the typeface `record` saved, which the store's own
/// layout does not name until the book is opened.
#[inline(never)]
pub fn restore_book_page_count(
    card: &mut impl Card,
    index: usize,
    library: &ReaderStore,
    record: &AppStateRecord,
) -> u32 {
    let font = match display::font::typeface_from_u8(typeface_of_record(library, record)) {
        Some((family, pack)) => library.custom_font_identity_for(TypeSettings {
            family,
            pack,
            ..TypeSettings::DEFAULT
        }),
        None => 0,
    };
    let Some(entry) = library.catalog_entry(index) else {
        return 0;
    };
    let source_identity = (entry.source_hash, entry.byte_size);
    let cache_key = proto::cache::cache_key_from(source_identity.0);
    let Some((at, path)) = book_locator(library, index) else {
        return 0;
    };
    card.with_root(|root| {
        let owner = proto::cache::CacheOwner {
            key: cache_key.as_str(),
            root: at,
            locator: path.as_str(),
        };
        files::read_v2_book_total_pages(root, &owner, source_identity, font)
    })
    .unwrap_or(0)
}

/// Strictly read-only check whether `index`'s target pagination layout is
/// already cached on the card (matching `BOOK.BIN` or complete section set).
#[inline(never)]
pub fn target_layout_cached(
    card: &mut impl Card,
    index: usize,
    library: &ReaderStore,
    type_settings: TypeSettings,
    portrait: bool,
) -> bool {
    let Some(entry) = library.catalog_entry(index) else {
        return false;
    };
    let source_identity = (entry.source_hash, entry.byte_size);
    let cache_key = proto::cache::cache_key_from(source_identity.0);
    let Some((at, path)) = book_locator(library, index) else {
        return false;
    };
    let custom_font_identity = library.custom_font_identity_for(type_settings);
    card.with_root(|root| {
        let owner = proto::cache::CacheOwner {
            key: cache_key.as_str(),
            root: at,
            locator: path.as_str(),
        };
        files::target_layout_is_cached(
            root,
            &owner,
            source_identity,
            type_settings,
            portrait,
            custom_font_identity,
        )
    })
    .unwrap_or(false)
}

/// Load `page` of the staged book from a complete cache, or load nothing.
/// Unlike [`build_or_load_book_cache`] this never builds, writes or needs
/// the scratch, so it is shallow enough for a shared session.
#[inline(never)]
pub(crate) fn load_cached_page(
    card: &mut impl Card,
    library: &mut ReaderStore,
    index: usize,
    chapter: u16,
    page: u32,
) -> bool {
    let Some(entry) = library.catalog_entry(index) else {
        return false;
    };
    let source_identity = (entry.source_hash, entry.byte_size);
    let Some((at, path)) = book_locator(library, index) else {
        return false;
    };
    let cache_key = proto::cache::cache_key_from(source_identity.0);
    library.clear_toc_total();
    library.begin_book_load();
    library.set_cache_key(cache_key.as_str());
    library.set_layout_bound_unmet(false);
    let hit = card
        .with_root(|root| {
            let owner = proto::cache::CacheOwner {
                key: cache_key.as_str(),
                root: at,
                locator: path.as_str(),
            };
            try_load_v2_book_cache(
                root,
                &owner,
                source_identity,
                page,
                library,
                Instant::now(),
                "wake",
                false,
            )
        })
        .unwrap_or(false);
    if hit {
        library.finish_book_load(index, chapter, BookLoadStatus::Ready);
    } else {
        forget_loaded_page(library);
    }
    hit
}

/// Leave the store with no book, as a boot starts it.
pub(crate) fn forget_loaded_page(library: &mut ReaderStore) {
    library.begin_book_load();
    library.set_reader_status(BookLoadStatus::Empty);
}

#[inline(never)]
#[expect(clippy::too_many_arguments)] // Cache identity, the page wanted, the store, and the walk the decision needs
fn try_load_v2_book_cache<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    requested_global_page: u32,
    library: &mut ReaderStore,
    started: Instant,
    label: &str,
    walk_is_live: bool,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if walk_is_live && !library.book_sections.is_empty() {
        return match files::load_v2_section_by_global_page(
            root,
            owner,
            source_identity,
            requested_global_page,
            library,
        ) {
            CacheLoadResult::Hit { pages, .. } => {
                layout::rebuild_toc_page_targets(library);
                publish::refresh_chapter_tracking(
                    root,
                    owner,
                    source_identity,
                    requested_global_page,
                    library,
                );
                slog!(
                    "epub: v2 {label} book cache ready after {} ms (total={} section_pages={} toc={})",
                    started.elapsed().as_millis(),
                    library.advertised_page_count(),
                    pages,
                    library.toc_count()
                );
                true
            }
            _ => false,
        };
    }
    let live_toc = (library.toc_count(), library.toc_text_len());
    match files::load_v2_book_index(root, owner, source_identity, library) {
        BookIndexLoadResult::Hit { unfinished }
            if !app_core::storage_loop::partial_index_is_usable(unfinished, walk_is_live) =>
        {
            // An index a build walked away from. Reading it would cap the book
            // at whatever that build reached, with no input able to raise it —
            // the reducer clamps the reader to the advertised count. Rebuild
            // instead; the rebuild is progressive, so the first page still
            // arrives in about a second.
            slog!("epub: v2 {label} book index unfinished with no build running; rebuilding");
            false
        }
        BookIndexLoadResult::Hit { unfinished } => {
            if unfinished && walk_is_live {
                library.restore_live_toc(live_toc.0, live_toc.1);
            }
            match files::load_v2_section_by_global_page(
                root,
                owner,
                source_identity,
                requested_global_page,
                library,
            ) {
                CacheLoadResult::Hit { pages, .. } => {
                    layout::rebuild_toc_page_targets(library);
                    publish::refresh_chapter_tracking(
                        root,
                        owner,
                        source_identity,
                        requested_global_page,
                        library,
                    );
                    slog!(
                        "epub: v2 {label} book cache ready after {} ms (total={} section_pages={} toc={})",
                        started.elapsed().as_millis(),
                        library.advertised_page_count(),
                        pages,
                        library.toc_count()
                    );
                    true
                }
                other => {
                    slog!("epub: {label} book index section load {:?}", other);
                    false
                }
            }
        }
        BookIndexLoadResult::Invalid => {
            slog!("epub: v2 {label} book index invalid");
            false
        }
        BookIndexLoadResult::Miss => {
            slog!("epub: v2 {label} book index miss");
            false
        }
    }
}

fn set_preview_error(library: &mut ReaderStore, fault: ReaderFault) {
    library.set_reader_fault(fault);
}

/// `Err` is a book the walk did not reach, with the reason already logged.
fn status_for_load_result(
    result: Result<Result<(), ReaderCacheError>, ReaderFault>,
    library: &mut ReaderStore,
) -> BookLoadStatus {
    match result {
        Ok(Ok(())) => BookLoadStatus::Ready,
        Ok(Err(err)) => {
            slog!("epub: load failed: {:?}", err);
            set_preview_error(library, fault_for(err));
            BookLoadStatus::Error
        }
        Err(fault) => {
            set_preview_error(library, fault);
            BookLoadStatus::Error
        }
    }
}

/// What the reader is told about a failed open. The match names every
/// variant, so a new error variant does not compile until it has an arm
/// here.
fn fault_for(error: ReaderCacheError) -> ReaderFault {
    use proto::epub::{EpubError, XhtmlError};
    match error {
        ReaderCacheError::Zip(zip) | ReaderCacheError::Epub(EpubError::Zip(zip)) => zip_fault(zip),
        ReaderCacheError::Epub(
            EpubError::Utf8
            | EpubError::MissingContainer
            | EpubError::MissingOpfPath
            | EpubError::MissingOpf,
        ) => ReaderFault::Damaged,
        ReaderCacheError::Epub(EpubError::TooManySpineItems | EpubError::MetadataTooLarge) => {
            ReaderFault::TooLarge
        }
        ReaderCacheError::Xhtml(
            XhtmlError::TooManyRuns | XhtmlError::NestingTooDeep | XhtmlError::StylesheetsWanted,
        ) => ReaderFault::TooLarge,
        ReaderCacheError::Utf8 | ReaderCacheError::MissingSpine => ReaderFault::Damaged,
        ReaderCacheError::NoBodyText => ReaderFault::NoText,
        ReaderCacheError::SectionRead | ReaderCacheError::IndexWrite => ReaderFault::Card,
        ReaderCacheError::EntryNameTooLong => ReaderFault::Unsupported,
    }
}

fn zip_fault(error: proto::epub::ZipError) -> ReaderFault {
    use proto::epub::ZipError;
    match error {
        ZipError::MissingEndOfCentralDirectory
        | ZipError::BadCentralDirectory
        | ZipError::BadLocalHeader
        | ZipError::EntryNotFound
        | ZipError::Inflate => ReaderFault::Damaged,
        ZipError::UnsupportedCompression
        | ZipError::NameTooLong
        | ZipError::EntryBufferTooSmall => ReaderFault::Unsupported,
        ZipError::OutputTooSmall | ZipError::ReadBudgetExceeded => ReaderFault::TooLarge,
        ZipError::Io => ReaderFault::Card,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReaderCacheError {
    Zip(proto::epub::ZipError),
    Epub(proto::epub::EpubError),
    Xhtml(proto::epub::XhtmlError),
    Utf8,
    MissingSpine,
    NoBodyText,
    /// The book built and its cache was written, but the requested section
    /// failed to load back from the card.
    SectionRead,
    /// The book built, but writing BOOK.BIN failed partway; the cache dir
    /// was cleared because a truncated index serves no load path.
    IndexWrite,
    EntryNameTooLong,
}

/// Print what a completed publish did. It does not touch the card or the
/// store. Publication state belongs to the publish itself, because the
/// progressive first open publishes without reporting.
#[expect(clippy::too_many_arguments)] // Telemetry glue: every argument is one field of one line.
fn report_publish(
    cache_key: &str,
    label: &str,
    open_started: Instant,
    spine_started: Instant,
    io_start: crate::sd_stats::Snapshot,
    section_write_micros: u64,
    sections: usize,
    total_pages: u32,
    book_partial: bool,
) {
    slog!("epub: stage PublishLoaded");
    slog!(
        "epub: {label} book cache ready after {} ms (total={} sections={} partial={} key {})",
        open_started.elapsed().as_millis(),
        total_pages,
        sections,
        book_partial,
        cache_key
    );
    let io = crate::sd_stats::snapshot().since(io_start);
    bench_log!(
        "bench: storage_build elapsed_ms={} spine_ms={} write_ms={} sections={} pages={} rd_calls={} rd_blocks={} wr_calls={} wr_blocks={} key={}",
        open_started.elapsed().as_millis(),
        spine_started.elapsed().as_millis(),
        section_write_micros / 1000,
        sections,
        total_pages,
        io.read_calls,
        io.read_blocks,
        io.write_calls,
        io.write_blocks,
        cache_key
    );
}

impl From<publish::PublishError> for ReaderCacheError {
    fn from(error: publish::PublishError) -> Self {
        match error {
            publish::PublishError::IndexWrite => Self::IndexWrite,
            publish::PublishError::SectionRead => Self::SectionRead,
        }
    }
}

impl From<proto::epub::ZipError> for ReaderCacheError {
    fn from(value: proto::epub::ZipError) -> Self {
        Self::Zip(value)
    }
}

impl From<proto::epub::EpubError> for ReaderCacheError {
    fn from(value: proto::epub::EpubError) -> Self {
        Self::Epub(value)
    }
}

impl From<proto::epub::XhtmlError> for ReaderCacheError {
    fn from(value: proto::epub::XhtmlError) -> Self {
        Self::Xhtml(value)
    }
}

#[inline(never)]
#[expect(clippy::too_many_arguments)] // File handle, root, book identity, build target, resume state, and caller-owned scratch.
fn build_or_load_epub_cache_from_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source_path: &str,
    at: BookRoot,
    locator: &LibraryPath,
    catalog_index: u16,
    _requested_chapter: u16,
    target_pages: usize,
    resume: Option<BookBuildResume>,
    library: &mut ReaderStore,
    scratch: &mut ReaderCacheScratch<'_>,
    font_metrics: &mut MetricCache,
) -> Result<(), ReaderCacheError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let open_started = Instant::now();
    let source_len = file.length();
    // Identity hashes where the book is and the length the file has now,
    // rather than the catalog's copy of it, so a file replaced on the card
    // re-keys instead of answering from the old book's cache. `source_path`
    // stays a label from here on.
    let source_identity = (
        proto::cache::source_hash_at(at, locator.as_str(), source_len),
        source_len,
    );
    let cache_key = proto::cache::cache_key_from(source_identity.0);
    library.set_cache_key(cache_key.as_str());
    let owner = proto::cache::CacheOwner {
        key: cache_key.as_str(),
        root: at,
        locator: locator.as_str(),
    };

    slog!("epub: stage OpenSdFile len={}", source_len);
    let requested_global_page = target_pages as u32;

    slog!("epub: zip open len={}", source_len);
    let reader = SdFileReadAt {
        file,
        len: source_len,
        read_ops: 0,
        read_bytes: 0,
        max_read_ops: EPUB_OPEN_READ_OP_LIMIT,
        max_read_bytes: EPUB_OPEN_READ_BYTE_LIMIT,
        stylesheet_read_ops: 0,
        stylesheet_read_bytes: 0,
        read_budget_exceeded: false,
        stop: None,
    };
    let zip = ZipStream::new(reader, scratch.tail)?;
    slog!(
        "epub: zip ready after {} ms",
        open_started.elapsed().as_millis()
    );

    let outcome = build_or_load_epub_cache_from_zip(
        zip,
        root,
        source_path,
        source_identity,
        &owner,
        catalog_index,
        requested_global_page,
        resume,
        open_started,
        library,
        font_metrics,
        ZipBuildScratch {
            header: scratch.header,
            name: scratch.name,
            compressed: scratch.compressed,
            container: scratch.container,
            opf: scratch.opf,
            xhtml: scratch.xhtml,
            zip_inflate: &mut *scratch.zip_inflate,
        },
    );
    // The one place the suspended build is stored, so it can never be set for
    // a walk that failed: an error carries no continuation.
    scratch.resume = match &outcome {
        Ok(next) => next.map(|(resume, _)| resume),
        Err(_) => None,
    };
    if let Ok(Some((_, progress))) = outcome {
        scratch.progress = progress;
    }
    outcome.map(|_| ())
}

struct ZipBuildScratch<'a> {
    header: &'a mut [u8; READER_HEADER_SCRATCH],
    name: &'a mut [u8; MAX_ENTRY_NAME_BYTES],
    compressed: &'a mut [u8; READER_COMPRESSED_SCRATCH],
    container: &'a mut [u8; READER_CONTAINER_SCRATCH],
    opf: &'a mut [u8; READER_OPF_SCRATCH],
    xhtml: &'a mut [u8; READER_XHTML_SCRATCH],
    zip_inflate: &'a mut ZipInflateScratch,
}

#[inline(never)]
#[expect(clippy::too_many_arguments)] // ZIP handle, root, book identity, build target, resume state, store, fonts, and scratch.
fn build_or_load_epub_cache_from_zip<
    Z,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    mut zip: Z,
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    source_path: &str,
    source_identity: (u32, u32),
    owner: &proto::cache::CacheOwner<'_>,
    catalog_index: u16,
    requested_global_page: u32,
    resume: Option<BookBuildResume>,
    open_started: Instant,
    library: &mut ReaderStore,
    font_metrics: &mut MetricCache,
    scratch: ZipBuildScratch<'_>,
) -> Result<Option<(BookBuildResume, proto::progress::JobProgress)>, ReaderCacheError>
where
    Z: EpubZipOps + StylesheetReadBudgetZip,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let io_start = crate::sd_stats::snapshot();
    let mut section_write_micros: u64 = 0;
    slog!("epub: stage ParseContainerAndOpf");
    // ~260 B stack local: copying the OPF path out releases the borrow on
    // scratch.container so the capture stage below can reuse that buffer
    // during the spine walk. Memory delta: +260 B in the EPUB-open frame;
    // both boards' release links (stack ASSERT) pass with it.
    let mut opf_path_buf = String::<256>::new();
    proto::epub::load_container_xml_and_find_opf_path(
        &mut zip,
        scratch.header,
        scratch.name,
        scratch.compressed,
        scratch.container,
        &mut *scratch.zip_inflate,
        &mut opf_path_buf,
    )
    .map_err(|err| match err {
        // Keep the pre-helper diagnostics: zip failures surface as zip
        // errors and container text failures as "UTF8", never as
        // OPF-stage labels.
        proto::epub::EpubError::Zip(zip_err) => ReaderCacheError::Zip(zip_err),
        proto::epub::EpubError::Utf8 => ReaderCacheError::Utf8,
        other => ReaderCacheError::Epub(other),
    })?;
    let opf_path = opf_path_buf.as_str();

    let opf_entry = zip.find_entry(opf_path, scratch.header, scratch.name)?;
    slog!(
        "epub: opf compressed={} uncompressed={}",
        opf_entry.compressed_size,
        opf_entry.uncompressed_size
    );
    if zip.is_forward_only() {
        return Err(ReaderCacheError::Zip(proto::epub::ZipError::Io));
    }

    // The OPF streams through the idle XHTML window (twice: spine ids, then
    // the items they name) and only the strings the package needs land in
    // the OPF arena, so an OPF of any size parses without truncation.
    let package = {
        let zip = &mut zip;
        let compressed = &mut *scratch.compressed;
        let window = &mut *scratch.xhtml;
        let inflate = &mut *scratch.zip_inflate;
        parse_opf_streamed(
            |feed| {
                zip.read_entry_to_sink(opf_entry, compressed, window, inflate, &mut |chunk| {
                    feed(chunk).map_err(|_| proto::epub::ZipError::Inflate)
                })
                .map_err(proto::epub::EpubError::from)
            },
            scratch.opf,
            BookId(2),
            source_path,
            0,
            opf_path,
        )
        .map_err(|err| match err {
            proto::epub::EpubError::Zip(zip_err) => ReaderCacheError::Zip(zip_err),
            other => ReaderCacheError::Epub(other),
        })?
    };
    slog!(
        "epub: opf parsed after {} ms (spine={} truncated={} arena={})",
        open_started.elapsed().as_millis(),
        package.spine.len(),
        package.spine_truncated,
        package.opf_text.len()
    );
    // A continuation keeps the labels, TOC, and TOC.BIN the first step
    // already resolved — they describe the book, not the range built so far —
    // and goes straight back to the remaining spine items.
    if resume.is_none() {
        library.set_book_labels(package.meta.title, package.meta.author);

        // Stream the whole chapter list into the (currently idle) xhtml
        // scratch as fixed records, then write it to TOC.BIN so the overview
        // can read it from the card instead of holding it all resident.
        let toc_record_count = load_epub_toc(
            &mut zip,
            opf_path,
            &package,
            library,
            &mut scratch.xhtml[..],
            TocScratch {
                header: scratch.header,
                name: scratch.name,
                compressed: scratch.compressed,
                zip_inflate: &mut *scratch.zip_inflate,
            },
        );
        let toc_bytes = toc_record_count
            .saturating_mul(proto::cache::TOC_CHAPTER_RECORD_BYTES)
            .min(scratch.xhtml.len());
        let wrote_toc = files::write_v2_toc_file(
            root,
            owner,
            source_identity,
            toc_record_count,
            &scratch.xhtml[..toc_bytes],
        );
        slog!(
            "epub: toc.bin wrote {} chapter(s) ok={}",
            toc_record_count,
            wrote_toc
        );
    }
    slog!(
        "epub: toc parsed after {} ms ({} item(s))",
        open_started.elapsed().as_millis(),
        library.toc_count()
    );

    slog!("epub: stage BuildV2BookCache");
    let spine_started = Instant::now();
    let mut xhtml_path = String::<MAX_ENTRY_NAME_BYTES>::new();
    // A continuation adopts the counters of the steps before it; a fresh build
    // clears the table in the store so sections append in place.
    let (mut section_count, mut total_pages, mut saw_spine, resumed_partial) = match resume {
        Some(state) => {
            library.set_kerning_degraded(state.kerning_degraded);
            (
                state.section_count as usize,
                state.total_pages,
                true,
                state.book_partial,
            )
        }
        None => {
            library.book_sections.clear();
            (0usize, 0u32, false, false)
        }
    };
    // A spine clipped at MAX_SPINE_ITEMS means the tail chapters were dropped at
    // parse, so the book is partial even if every kept section caches cleanly.
    let mut book_partial = resumed_partial || package.spine_truncated;
    let visible_page_capacity = library.page_capacity().max(1);
    // Decided once, by the step that read the TOC. A continuation has not, and
    // by now the resident TOC may hold headings this build generated, so
    // re-deriving it here would flip the answer mid-book.
    let generate_toc_from_headings = match resume {
        Some(state) => state.generate_toc_from_headings,
        None => library.toc_count() == 0,
    };
    // Items this step has committed to. `suspend_before` uses it to guarantee a
    // step always takes at least one item, however large.
    let mut walked_this_step = 0usize;
    let phase = match resume {
        Some(_) => app_core::storage_loop::BuildPhase::Background {
            slice_ms: BACKGROUND_SLICE_MS,
        },
        None => app_core::storage_loop::BuildPhase::FirstOpen {
            requested_page: requested_global_page,
        },
    };
    // Where a continuation picks the walk back up. Always a spine boundary the
    // previous step finished, so the sections already on the card end exactly
    // where this resumes.
    let resume_spine_index = resume.map_or(0, |state| state.next_spine as usize);
    // The items this book's walk builds, whichever step reaches them: every
    // spine item from the first, front matter included, less the empty and
    // navigation entries. The walk takes them from here, and so does the
    // progress a suspension reports.
    let builds = |item: &proto::epub::SpineItem| {
        !item.href.is_empty() && !spine_item_is_navigation(item, &package)
    };

    // The whole cache tree is created here, once; the capture and the
    // sections walk below only open what already exists.
    let cache_dirs_ok = files::ensure_v2_cache_dirs(root, owner).is_ok();
    if !cache_dirs_ok {
        slog!("cache: v2 ensure dirs failed key={}", owner.key);
    }
    // Capture the push_block stream into CONT.BIN alongside the build, so a
    // type-settings change can replay it without re-parsing the EPUB. The
    // capture is a pure accelerator: it disables itself on any failure and
    // never fails the build. Its directory handle outlives the whole walk
    // because the capture's file handle borrows it.
    let content_dir = if cache_dirs_ok {
        files::open_v2_book_dir(root, owner)
    } else {
        None
    };
    // One SD block of capture staging, carved from the 4 KB container
    // scratch — container.xml parsing is finished with it by now, so this
    // costs no new RAM. The FAT layer pays per-write-call overhead (block
    // lookup plus read-modify-write of partial sectors), so a full-block
    // stage batches twice the records per call compared to the earlier
    // 256 B stage.
    const CONTENT_STAGE_BYTES: usize = 512;
    // The rest of the container scratch holds the images a paragraph's start
    // waits on (`ImageParagraphSink`), idle for the same reason.
    let (stage_buf, image_pending) = scratch.container.split_at_mut(CONTENT_STAGE_BYTES);
    let hyphenation = package
        .language
        .map(Hyphenation::for_language)
        .unwrap_or_default();

    // The book's image index, in the same directory: opened, or built from
    // the ZIP's central directory, before the walk, so each chapter's images
    // resolve against it as the chapter streams. Every image is probed now
    // (`BookImages::probe_all`): the walk is one pass over the spine, so an
    // image has to be known as shown or missing the first time it is met. A
    // book without image entries, or whose index the card will not hold,
    // lays its images out as alt text, as it always did. A card fault on the
    // way stops the build to be retried: the images it left unknown would
    // stand as alt text in a cache later opens keep.
    let mut images_rebuilt = false;
    let mut images_fault = false;
    let images = (|| {
        match crate::book_images::zip_has_images(&mut zip, &mut scratch.xhtml[..]) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(crate::book_images::CardFault) => {
                images_fault = true;
                return None;
            }
        }
        // The directory was made above, and the sections are written into
        // it: one that will not open now is the card failing.
        let Some(dir) = content_dir.as_ref() else {
            images_fault = true;
            return None;
        };
        let images = match crate::book_images::open_book_images(
            dir,
            source_identity,
            &mut zip,
            &mut scratch.compressed[..],
            &mut scratch.xhtml[..],
            &mut images_rebuilt,
        ) {
            Ok(images) => images?,
            Err(crate::book_images::CardFault) => {
                images_fault = true;
                return None;
            }
        };
        let probe_started = Instant::now();
        match images.probe_all(
            &mut zip,
            &mut scratch.compressed[..],
            &mut scratch.xhtml[..],
            &mut *scratch.zip_inflate,
        ) {
            Ok(0) => {}
            Ok(probed) => bench_log!(
                "bench: image_probe images={} probed={} elapsed_ms={}",
                images.header().entry_count,
                probed,
                probe_started.elapsed().as_millis()
            ),
            Err(stop) => {
                slog!("images: probing stopped ({:?})", stop);
                images_fault = true;
            }
        }
        Some(images)
    })();
    if images_fault {
        return Err(proto::epub::ZipError::Io.into());
    }
    if images_rebuilt {
        // Nothing in a new index is decoded, whatever the store noted.
        library.forget_settled_images();
    }
    // Whether the book's images draw from an index, stamped into BOOK.BIN
    // and CONT.BIN by whichever tail runs. Set before the walk, whose lines
    // drop the mark an image token starts with only in such a book, as
    // every replay of it does.
    let has_images = images
        .as_ref()
        .is_some_and(|images| images.header().entry_count > 0)
        // A continuation that could not open the index keeps the first
        // step's answer: earlier chapters already hold image tokens.
        || (resume.is_some() && images.is_none() && library.book_has_images());
    library.set_book_has_images(has_images);
    // A continuation appends to the file the first step created; the header
    // stays incomplete until the last step finishes it, so a build abandoned
    // between steps leaves something replay refuses rather than a truncated
    // stream it would trust. Once the capture has failed it stays failed —
    // resuming an append past a hole would corrupt the record framing.
    let mut content = match resume {
        None => files::ContentCapture::begin(
            content_dir.as_ref(),
            source_identity,
            stage_buf,
            hyphenation,
        ),
        Some(state) if state.content_ok => files::ContentCapture::resume(
            content_dir.as_ref(),
            source_identity,
            stage_buf,
            state.content_spine_count,
            hyphenation,
        ),
        Some(_) => files::ContentCapture::disabled(stage_buf, source_identity),
    };

    // Which stylesheets the rule table holds, from one chapter of this step
    // to the next.
    let mut css_state = CssTableState::default();

    // The SECTIONS directory stays open for the whole spine walk; every
    // section flush is one file open instead of a four-level dir walk.
    //
    // `Ok(Some(next_spine))` means the walk suspended and owes a continuation
    // from that spine item; `Ok(None)` means it reached the end of the book.
    let walk = files::with_v2_sections_dir_for_writer(root, owner, |sections_dir| {
        for (spine_index, spine) in package
            .spine
            .iter()
            .enumerate()
            .filter(|&(index, item)| index >= resume_spine_index && builds(&item))
        {
            if library.book_sections.is_full() {
                book_partial = true;
                break;
            }
            saw_spine = true;
            resolve_epub_href(opf_path, spine.href.of(package.opf_text), &mut xhtml_path)?;
            slog!("epub: find spine {}", xhtml_path.as_str());
            let xhtml_entry = match zip.find_entry(&xhtml_path, scratch.header, scratch.name) {
                Ok(entry) => entry,
                Err(proto::epub::ZipError::Io) => return Err(proto::epub::ZipError::Io.into()),
                Err(err) => {
                    // A dangling spine reference names no content to lose;
                    // skip it (a retryable storage fault returned above).
                    slog!(
                        "epub: spine {} not found ({:?}); skipping it",
                        xhtml_path.as_str(),
                        err
                    );
                    book_partial = true;
                    continue;
                }
            };
            slog!(
                "epub: spine {} compressed={} uncompressed={}",
                xhtml_path.as_str(),
                xhtml_entry.compressed_size,
                xhtml_entry.uncompressed_size
            );
            let spine_u16 = spine_index.min(u16::MAX as usize) as u16;
            // Stop *before* this item if it would overrun the slice. The check
            // after an item cannot bound a step -- it passes under budget and
            // the next item runs for seconds, which is what made page turns
            // wait up to 3.4 s on device. Nothing has been written for this
            // item yet, so the resume points *at* it rather than past it.
            if phase.suspend_before(
                open_started.elapsed().as_millis(),
                xhtml_entry.uncompressed_size,
                walked_this_step,
            ) {
                slog!(
                    "epub: slice yields before spine {} ({} B)",
                    spine_u16,
                    xhtml_entry.uncompressed_size
                );
                return Ok(Some(spine_u16));
            }
            walked_this_step += 1;
            // The rule table sits between the two windows, where no chapter
            // of this step writes over it. A later step starts from
            // `CssTableState::default()` and loads it again.
            let (xhtml_window, rest) = scratch
                .xhtml
                .split_at_mut(READER_XHTML_SCRATCH - LINE_WINDOW_BYTES - CSS_SCRATCH_BYTES);
            let (css_scratch, line_window_scratch) = rest.split_at_mut(CSS_SCRATCH_BYTES);
            let (css_paths, css_table) = css_scratch.split_at_mut(CSS_PATH_BYTES);
            let mut css = CssRules::resume(css_table, css_state);
            let mut sink = LibraryBlockSink::begin_spine(
                &mut *library,
                root,
                sections_dir,
                source_identity,
                &mut *font_metrics,
                &mut section_count,
                &mut total_pages,
                &mut book_partial,
                &mut section_write_micros,
                spine_u16,
                visible_page_capacity,
                generate_toc_from_headings,
                hyphenation,
                line_window_scratch,
            );
            // Stream the whole member through the resumable block parser in
            // bounded windows: spine XHTML of any size decodes completely, with
            // no 24 KB prefix truncation. The parser's in-body assumption is
            // sniffed from the first decoded window, mirroring the
            // whole-document contains() check.
            let mut capture_sink = CapturingBlockSink {
                inner: &mut sink,
                capture: &mut content,
                spine_index: spine_u16,
            };
            let mut parse_error: Option<XhtmlError> = None;
            // With an image index, the chapter's images resolve against it
            // as the chapter streams, ahead of the capture: the lookup
            // resolves `src` in the ZIP name scratch, idle until the next
            // chapter is found.
            let mut lookup = images.as_ref().map(|images| {
                crate::book_images::ChapterImages::new(
                    images,
                    xhtml_path.as_str(),
                    &mut scratch.name[..],
                    spine_u16,
                )
            });
            let mut stylesheets_loaded = false;
            let (read_result, finished) = loop {
                css.begin_chapter_at(!stylesheets_loaded, xhtml_path.as_str());
                let chapter_budget = if !stylesheets_loaded {
                    zip.snapshot_read_budget()
                } else {
                    None
                };
                let outcome = match lookup.as_mut() {
                    Some(lookup) => {
                        let mut image_sink = ImageParagraphSink::new(
                            &mut capture_sink,
                            lookup,
                            &mut image_pending[..],
                        );
                        let (read, finished) = stream_chapter(
                            &mut zip,
                            xhtml_entry,
                            scratch.compressed,
                            xhtml_window,
                            &mut *scratch.zip_inflate,
                            &mut parse_error,
                            &mut css,
                            &mut image_sink,
                        );
                        if parse_error == Some(XhtmlError::StylesheetsWanted) {
                            (read, finished)
                        } else {
                            // Ends the chapter: images still held go out as
                            // blocks.
                            (read, finished.and_then(|()| image_sink.finish()))
                        }
                    }
                    None => stream_chapter(
                        &mut zip,
                        xhtml_entry,
                        scratch.compressed,
                        xhtml_window,
                        &mut *scratch.zip_inflate,
                        &mut parse_error,
                        &mut css,
                        &mut capture_sink,
                    ),
                };
                if parse_error != Some(XhtmlError::StylesheetsWanted) || stylesheets_loaded {
                    break outcome;
                }
                // The chapter stopped at its `<body>` with nothing pushed.
                // Refund the head-probe read budget before loading stylesheets
                // and starting the chapter over.
                zip.restore_read_budget(chapter_budget);
                parse_error = None;
                stylesheets_loaded = true;
                let budget = zip.enter_stylesheet_budget();
                let load_result = load_stylesheets(
                    &mut zip,
                    xhtml_path.as_str(),
                    &mut css,
                    css_paths,
                    scratch.header,
                    scratch.compressed,
                    xhtml_window,
                    &mut *scratch.zip_inflate,
                );
                zip.leave_stylesheet_budget(budget);
                load_result?;
            };
            css_state = css.state();
            if lookup.as_ref().is_some_and(|lookup| lookup.card_failed()) {
                // The image index failed to read or write: a storage fault,
                // retried as one, not the chapter's text running out.
                return Err(proto::epub::ZipError::Io.into());
            }
            if lookup.as_ref().is_some_and(|lookup| lookup.forgot_decode()) {
                capture_sink.inner.library.forget_settled_images();
            }
            match read_result {
                Ok(()) => {
                    if let Err(err) = finished {
                        if !capture_sink.inner.stopped {
                            return Err(err.into());
                        }
                    }
                }
                Err(_) if parse_error.is_some() => {
                    let err = parse_error.take().expect("parse error recorded");
                    if capture_sink.inner.stopped {
                        slog!(
                            "epub: bounded open stopped at spine {} after {} section(s): {:?}",
                            spine_index,
                            *capture_sink.inner.section_count,
                            err
                        );
                    } else {
                        return Err(err.into());
                    }
                }
                // A storage fault is worth retrying, so it still fails the
                // step. Anything else is a damaged member: keep what parsed,
                // mark the book partial, and carry on with the next chapter
                // rather than refusing to open the whole book.
                Err(proto::epub::ZipError::Io) => {
                    return Err(proto::epub::ZipError::Io.into());
                }
                Err(err) => {
                    slog!(
                        "epub: spine {} unreadable ({:?}); skipping it",
                        xhtml_path.as_str(),
                        err
                    );
                    *capture_sink.inner.book_partial = true;
                }
            }
            sink.finish_spine(false);
            content.spine_end(spine_u16);

            // The only place the walk may stop. Everything the sink held for
            // this spine item is flushed and the capture is framed, so the
            // section files on the card end exactly where `next_spine` says
            // the next step begins. Work is left only if an item the walk
            // builds is: a trailing navigation or empty entry is not one.
            let more_to_build = package
                .spine
                .iter()
                .enumerate()
                .skip(spine_index + 1)
                .any(|(_, item)| builds(&item));
            if phase.suspend_here(
                total_pages,
                section_count,
                open_started.elapsed().as_millis(),
                more_to_build,
            ) {
                return Ok(Some(spine_u16.saturating_add(1)));
            }
        }
        Ok::<Option<u16>, ReaderCacheError>(None)
    });

    // The index's file closes here, ahead of the publish, which opens files
    // of its own.
    drop(images);
    content.set_has_images(has_images);

    if let Ok(Some(next_spine)) = walk {
        // Suspending, not finishing: flush what the capture staged but leave
        // its header incomplete for the next step to append to.
        let (content_ok, content_spine_count) = content.suspend();
        // Counted from the package this step parsed anyway, since the walk's
        // start is re-derived every step; stored beside the resume.
        let mut progress = proto::progress::JobProgress::new(0, 0);
        for (index, item) in package.spine.iter().enumerate() {
            if builds(&item) {
                progress.total = progress.total.saturating_add(1);
                if index < usize::from(next_spine) {
                    progress.done = progress.done.saturating_add(1);
                }
            }
        }
        let mut state = BookBuildResume {
            index: catalog_index,
            source_identity,
            next_spine,
            // The spine holds at most MAX_SPINE_ITEMS, far below u16::MAX.
            section_count: section_count.min(u16::MAX as usize) as u16,
            total_pages,
            book_partial,
            generate_toc_from_headings,
            content_ok,
            content_spine_count,
            // Replaced below by whichever tail runs; a first open always
            // publishes, a continuation only past the batching threshold.
            published_sections: 0,
            kerning_degraded: library.kerning_degraded(),
            layout: library.layout_key(),
            font: resume_font(library),
        };
        return if resume.is_none() {
            publish::publish_first_open(
                root,
                owner,
                source_identity,
                requested_global_page,
                library,
                total_pages,
                next_spine,
            )
            .map_err(ReaderCacheError::from)
            .inspect(|()| {
                bench_log!(
                    "bench: storage_first_page elapsed_ms={} pages={} sections={} key={}",
                    open_started.elapsed().as_millis(),
                    total_pages,
                    section_count,
                    owner.key
                );
            })
            .map(|()| {
                state.published_sections = state.section_count;
                Some((state, progress))
            })
        } else {
            publish::extend_background_index(
                root,
                owner,
                source_identity,
                requested_global_page,
                next_spine,
                resume.map_or(0, |previous| previous.published_sections),
                library,
                total_pages,
            )
            .map_err(ReaderCacheError::from)
            .inspect(|published| {
                slog!(
                    "epub: build continue next_spine={} sections={} published={} pages={} step_ms={}",
                    next_spine,
                    section_count,
                    published,
                    total_pages,
                    open_started.elapsed().as_millis(),
                );
            })
            .map(|published| {
                state.published_sections = published;
                Some((state, progress))
            })
        };
    }

    // An image-only book opened first under Suppress legitimately has zero
    // rendered pages, even though the EPUB spine and its content stream were
    // read completely. Keep that valid capture for a later Display open.
    let suppressed_image_only = library.type_settings().suppress_images
        && library.book_has_images()
        && saw_spine
        && section_count == 0
        && total_pages == 0;
    // Incomplete or failed walks are never reusable, regardless of whether
    // the current mode produced visible pages.
    let content_kept = content.finish(
        content_dir.as_ref(),
        walk.is_ok()
            && !book_partial
            && ((section_count > 0 && total_pages > 0) || suppressed_image_only),
    );
    slog!("epub: content capture kept={}", content_kept);
    walk?;

    if suppressed_image_only && content_kept {
        // Replay recovers the title, author and TOC from BOOK.BIN. A normal
        // zero-page index is never loadable as reading content, but retaining
        // these labels allows a later Display open to replay CONT.BIN instead
        // of inflating and parsing the EPUB a second time.
        let metadata_kept = files::write_v2_book_index(
            root,
            owner,
            source_identity,
            0,
            &library.book_sections,
            library,
            false,
            0,
        );
        slog!(
            "epub: suppressed image-only replay metadata kept={}",
            metadata_kept
        );
    }

    if section_count > 0 && total_pages > 0 {
        // A finished continuation republishes around the page the reader is
        // actually on, not the one the original open asked for — that page is
        // long since rendered and the reader has moved.
        let continuing = resume.is_some();
        let published = publish::publish_book_cache(
            root,
            owner,
            source_identity,
            requested_global_page,
            library,
            total_pages,
            book_partial,
            // The walk reached the end of the spine, so nothing is coming back
            // for more; any remaining `book_partial` is permanent.
            0,
        );
        if published == publish::BookPublishOutcome::Ready {
            report_publish(
                owner.key,
                if continuing { "final" } else { "full" },
                open_started,
                spine_started,
                io_start,
                section_write_micros,
                section_count,
                total_pages,
                book_partial,
            );
        }
        if continuing {
            // The last step of a background walk publishes under a reader who
            // is already inside this book, on a page served from these very
            // files. That makes both failures mean something different here
            // than they do on an open, so they get their own tail rather than
            // the one below, which is written for a book nobody is holding.
            return publish::finish_background_walk(
                root,
                owner,
                source_identity,
                requested_global_page,
                published,
                library,
            )
            .map(|()| None)
            .map_err(ReaderCacheError::from);
        }
        match published {
            publish::BookPublishOutcome::Ready => Ok(None),
            publish::BookPublishOutcome::SectionReadFailed => {
                // The build and index write succeeded; only the requested
                // section failed to read back. Keep the freshly written
                // cache — the next open retries the fast path against it —
                // and report the read failure rather than a bogus content
                // diagnosis.
                Err(ReaderCacheError::SectionRead)
            }
            publish::BookPublishOutcome::IndexWriteFailed => {
                // The index write failed partway, so BOOK.BIN may be a
                // truncated file that serves neither the fast path nor
                // replay (the labels load bails on it). Clear this layout's
                // debris so the next open rebuilds it cleanly. Safe only
                // because this arm is the *open* path: the book never became
                // readable, so nothing is holding these files.
                //
                // This layout's, not the book's. Another layout's pagination
                // is finished work that this failure says nothing about, and
                // CONT.BIN is settings-independent: taking it would turn the
                // next open from a replay into a full re-parse.
                let _ = files::empty_layout_cache(root, owner, library.layout_key());
                Err(ReaderCacheError::IndexWrite)
            }
        }
    } else if saw_spine {
        Err(ReaderCacheError::NoBodyText)
    } else {
        Err(ReaderCacheError::MissingSpine)
    }
}

/// Forwards `push_block` to the build sink while recording the exact call
/// into the content capture. Wrapping at the trait seam keeps the capture
/// out of `LibraryBlockSink`'s already-wide borrow set, and guarantees the
/// captured stream is byte-for-byte what the sink consumed.
struct CapturingBlockSink<
    'w,
    'v,
    's,
    S,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    S: XhtmlBlockSink,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    inner: &'w mut S,
    capture: &'w mut files::ContentCapture<'v, 's, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    spine_index: u16,
}

impl<S, D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    XhtmlBlockSink for CapturingBlockSink<'_, '_, '_, S, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    S: XhtmlBlockSink,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn push_block(
        &mut self,
        text: &str,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        self.push_text_run(
            text,
            role,
            style,
            align,
            paragraph_end,
            TextMode::Prose,
            logical_offset,
        )
    }

    fn push_text_run(
        &mut self,
        text: &str,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        mode: TextMode,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        self.capture.push_block_record(
            self.spine_index,
            text,
            role,
            style,
            align,
            paragraph_end,
            mode,
            logical_offset,
        );
        self.inner.push_text_run(
            text,
            role,
            style,
            align,
            paragraph_end,
            mode,
            logical_offset,
        )
    }

    fn push_image_block(
        &mut self,
        image: ContentImage,
        alt: &str,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        self.capture.push_image_record(
            self.spine_index,
            ContentImageKind::Block,
            image,
            alt,
            false,
            false,
            TextMode::Prose,
            (
                TextRole::Body,
                proto::text::FontStyle::Regular,
                TextAlign::Center,
            ),
            logical_offset,
        );
        self.inner.push_image_block(image, alt, logical_offset)
    }

    fn push_inline_image(
        &mut self,
        image: ContentImage,
        leading_space: bool,
        drop_cap: bool,
        mode: TextMode,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        self.capture.push_image_record(
            self.spine_index,
            ContentImageKind::Inline,
            image,
            "",
            leading_space,
            drop_cap,
            mode,
            (role, style, align),
            logical_offset,
        );
        self.inner.push_inline_image(
            image,
            leading_space,
            drop_cap,
            mode,
            role,
            style,
            align,
            logical_offset,
        )
    }
}

/// Put a book back together from the section files one layout already has.
///
/// Runs between the fast path and the replay, on the route a typography flip
/// takes: the sections for this layout are still on the card and only the
/// index naming them is gone. A header read per section, against 25 s of
/// replay or a cold build's minute.
///
/// Labels and TOC come from the index being replaced, which holds them for the
/// book rather than for a layout. Without them the replay runs instead.
#[inline(never)]
fn try_reindex_layout<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    requested_page: u32,
    library: &mut ReaderStore,
    _scratch: &mut ReaderCacheScratch<'_>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let started = Instant::now();
    // Before the labels, not after: `begin_book_load` clears the title,
    // author and TOC, and the index this rebuilds is written out of the
    // store. Clearing after the load published a book with none of them and
    // put that on the card as the authoritative index.
    library.begin_book_load();
    if !files::load_v2_book_labels_and_toc(root, owner, source_identity, library) {
        return false;
    }
    // Answers only for a set that proves it covers the whole book. Anything
    // short of that is where a build stopped, and publishing it would fence
    // the reader at that page behind an index claiming to be complete. The
    // replay below rebuilds from CONT.BIN instead.
    let Some(total_pages) =
        files::reindex_layout_from_sections(root, owner, source_identity, library)
    else {
        return false;
    };
    let published = publish::publish_book_cache(
        root,
        owner,
        source_identity,
        requested_page,
        library,
        total_pages,
        // Proven, not assumed: the reindex answers only for a set that
        // reaches the spine item the book ends on.
        false,
        // Nothing is coming back for more. A reindex reads what is already
        // written rather than walking, the same as the replay.
        0,
    );
    if published != publish::BookPublishOutcome::Ready {
        slog!("epub: reindex publish failed, falling back");
        return false;
    }
    slog!(
        "epub: reindexed {} section(s) for this layout in {} ms",
        library.book_sections.len(),
        started.elapsed().as_millis()
    );
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentReplayOutcome {
    Ready,
    FallBack,
    NoText,
}

/// Rebuild the section cache by replaying CONT.BIN — the captured
/// `push_block` stream — through the same build sink, skipping the zip
/// read, inflate, and XML parse entirely. Runs when the v2 index missed
/// (typically a type-settings change); returns `Ready` when the book
/// published, `NoText` when a valid replay under `suppress_images` produced
/// zero pages (preserving CONT.BIN for switching back to Display), or
/// `FallBack` to run the full EPUB build.
#[inline(never)]
fn try_replay_content_cache<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    owner: &proto::cache::CacheOwner<'_>,
    source_identity: (u32, u32),
    requested_global_page: u32,
    library: &mut ReaderStore,
    scratch: &mut ReaderCacheScratch<'_>,
    font_metrics: &mut MetricCache,
) -> ContentReplayOutcome
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    /// Why a replay attempt ended without publishing.
    enum ReplayFail {
        /// No usable attempt was possible (no file, or the old index's
        /// labels/TOC couldn't be recovered) — leave CONT.BIN alone.
        Bail,
        /// CONT.BIN exists but is stale, truncated, or corrupt: delete it.
        Corrupt,
    }

    let open_started = Instant::now();
    let io_start = crate::sd_stats::snapshot();
    let spine_started = Instant::now();
    library.book_sections.clear();
    let xhtml_buf = &mut scratch.xhtml[..];
    let mut section_count = 0usize;
    let mut total_pages = 0u32;
    let mut book_partial = false;
    let mut section_write_micros: u64 = 0;

    let replayed = files::with_v2_sections_dir_for_writer(root, owner, |sections_dir| {
        // One open serves both the header validation and the record
        // stream; the handle stays live for the whole replay.
        files::with_v2_content_file(root, owner, Mode::ReadOnly, |file| {
            let mut header_bytes = [0u8; CONTENT_HEADER_BYTES];
            if files::read_exact_file(file, &mut header_bytes).is_err() {
                return Err(ReplayFail::Corrupt);
            }
            let Ok(header) = proto::cache::decode_content_header(&header_bytes) else {
                return Err(ReplayFail::Corrupt);
            };
            if !header.complete
                || header.source_hash != source_identity.0
                || header.source_size != source_identity.1
            {
                // Incomplete or written for a different file under the
                // same key: dead weight.
                return Err(ReplayFail::Corrupt);
            }
            // The old BOOK.BIN is layout-invalid but its labels and TOC
            // copy are settings-independent; carry them into the rewritten
            // index. Bail to the full build when they can't be recovered —
            // it re-parses them.
            if !files::load_v2_book_labels_and_toc(root, owner, source_identity, library) {
                return Err(ReplayFail::Bail);
            }
            library.set_book_has_images(header.has_images);
            slog!("epub: stage ReplayContentCache");
            let visible_page_capacity = library.page_capacity().max(1);
            let generate_toc_from_headings = library.toc_count() == 0;
            replay_content_records(
                file,
                root,
                sections_dir,
                source_identity,
                library,
                font_metrics,
                &mut section_count,
                &mut total_pages,
                &mut book_partial,
                &mut section_write_micros,
                xhtml_buf,
                visible_page_capacity,
                generate_toc_from_headings,
                header.spine_count,
                header.content_len,
                header.hyphenation,
            )
            .map_err(|()| ReplayFail::Corrupt)
        })
        .unwrap_or(Err(ReplayFail::Bail))
    });

    match replayed {
        Err(ReplayFail::Bail) => return ContentReplayOutcome::FallBack,
        Err(ReplayFail::Corrupt) => {
            slog!("epub: content replay failed, falling back to full build");
            files::delete_v2_content_file(root, owner);
            return ContentReplayOutcome::FallBack;
        }
        Ok(()) if section_count == 0 || total_pages == 0 => {
            if library.type_settings().suppress_images && library.book_has_images() {
                slog!("epub: content replay empty under suppress_images, keeping CONT.BIN");
                return ContentReplayOutcome::NoText;
            }
            slog!("epub: content replay failed, falling back to full build");
            files::delete_v2_content_file(root, owner);
            return ContentReplayOutcome::FallBack;
        }
        Ok(()) => {}
    }
    let published = publish::publish_book_cache(
        root,
        owner,
        source_identity,
        requested_global_page,
        library,
        total_pages,
        book_partial,
        // Replay is never progressive; it always publishes a whole book.
        0,
    );
    if published == publish::BookPublishOutcome::Ready {
        report_publish(
            owner.key,
            "replay",
            open_started,
            spine_started,
            io_start,
            section_write_micros,
            section_count,
            total_pages,
            book_partial,
        );
    }
    if published != publish::BookPublishOutcome::Ready {
        // Either failure leaves this layout's cache state unusable (a
        // truncated BOOK.BIN or an unreadable section); the full build
        // rewrites it either way. Scoped to the layout: the full build that
        // follows reads CONT.BIN, and another layout's pagination is not
        // implicated in this one's failure.
        slog!("epub: content replay publishing failed, falling back to full build");
        let _ = files::empty_layout_cache(root, owner, library.layout_key());
        return ContentReplayOutcome::FallBack;
    }
    ContentReplayOutcome::Ready
}

/// Stream CONT.BIN's records into fresh `LibraryBlockSink` runs, one per
/// captured spine item, mirroring the full build's spine loop. The framing
/// discipline — marker-terminated groups, no mid-group spine change,
/// clean EOF only after every expected spine — is owned and enforced by
/// `proto::cache::replay_content_stream`, which the host regression tests
/// drive directly; this function only supplies the file reader and the
/// per-group sink runs.
#[expect(clippy::too_many_arguments)] // Intentionally retained wide signature to pass borrow-checked references and layout settings directly without struct wrapping
fn replay_content_records<
    'r,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    file: &File<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    root: &'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    sections_dir: Option<&'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
    source_identity: (u32, u32),
    library: &mut ReaderStore,
    font_metrics: &mut MetricCache,
    section_count: &mut usize,
    total_pages: &mut u32,
    book_partial: &mut bool,
    write_micros: &mut u64,
    buf: &mut [u8],
    visible_page_capacity: usize,
    generate_toc_from_headings: bool,
    expected_spines: u16,
    expected_len: u32,
    hyphenation: Hyphenation,
) -> Result<(), ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if file.length() != expected_len {
        return Err(());
    }
    if file.seek_from_start(CONTENT_HEADER_BYTES as u32).is_err() {
        return Err(());
    }
    let (read_buf, line_window_scratch) =
        buf.split_at_mut(READER_XHTML_SCRATCH - LINE_WINDOW_BYTES);
    let mut read = |dst: &mut [u8]| file.read(dst).map_err(|_| proto::cache::ContentReplayError);
    let mut on_group =
        |group_spine: u16,
         group: &mut proto::cache::ContentGroupReader<'_>|
         -> Result<proto::cache::ContentReplayFlow, proto::cache::ContentReplayError> {
            if library.book_sections.is_full() {
                *book_partial = true;
                return Ok(proto::cache::ContentReplayFlow::Stop);
            }
            let mut sink = LibraryBlockSink::begin_spine(
                &mut *library,
                root,
                sections_dir,
                source_identity,
                &mut *font_metrics,
                &mut *section_count,
                &mut *total_pages,
                &mut *book_partial,
                &mut *write_micros,
                group_spine,
                visible_page_capacity,
                generate_toc_from_headings,
                hyphenation,
                line_window_scratch,
            );
            while let Some((record, text)) = group.next_block()? {
                let pushed = match record.image {
                    ContentImageKind::None => sink.push_text_run(
                        text,
                        record.role,
                        record.style,
                        record.align,
                        record.paragraph_end,
                        record.mode,
                        record.logical_offset,
                    ),
                    ContentImageKind::Block => {
                        let token = decode_content_image_token(text)
                            .ok_or(proto::cache::ContentReplayError)?;
                        sink.push_image_block(token.image, token.alt, record.logical_offset)
                    }
                    ContentImageKind::Inline => {
                        let image = decode_content_inline_token(text)
                            .ok_or(proto::cache::ContentReplayError)?;
                        sink.push_inline_image(
                            image,
                            record.leading_space,
                            record.drop_cap,
                            record.mode,
                            record.role,
                            record.style,
                            record.align,
                            record.logical_offset,
                        )
                    }
                };
                if pushed.is_err() {
                    if sink.stopped {
                        // Section capacity exhausted at these settings — the
                        // same stop a full build takes; publish partial.
                        sink.finish_spine(false);
                        return Ok(proto::cache::ContentReplayFlow::Stop);
                    }
                    return Err(proto::cache::ContentReplayError);
                }
            }
            sink.finish_spine(false);
            Ok(proto::cache::ContentReplayFlow::Continue)
        };
    proto::cache::replay_content_stream(&mut read, read_buf, expected_spines, &mut on_group)
        .map(|_| ())
        .map_err(|_| ())
}

fn spine_item_is_navigation(
    item: &proto::epub::SpineItem,
    package: &proto::epub::EpubPackage<'_>,
) -> bool {
    let opf = package.opf_text;
    let href = item.href.of(opf);
    let lower_href = LowerAscii::<160>::new(href);
    let lower_props = LowerAscii::<96>::new(item.properties.of(opf));
    item.media_type.of(opf) == "application/x-dtbncx+xml"
        || package.nav_href.map(|nav| nav == href).unwrap_or(false)
        || package.ncx_href.map(|ncx| ncx == href).unwrap_or(false)
        || lower_props.word_eq("nav")
        || lower_href.ends_with("toc.xhtml")
        || lower_href.ends_with("toc.html")
        || lower_href.ends_with("nav.xhtml")
        || lower_href.ends_with("nav.html")
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn load_epub_toc<Z>(
    zip: &mut Z,
    opf_path: &str,
    package: &proto::epub::EpubPackage<'_>,
    library: &mut ReaderStore,
    toc_buf: &mut [u8],
    scratch: TocScratch<'_>,
) -> usize
where
    Z: EpubZipOps + StylesheetReadBudgetZip,
{
    library.clear_toc();
    // Small reusable window for inflate output. The streaming tokenizer
    // consumes these chunks incrementally and never needs the whole TOC
    // resident — so any-size book is fine.
    let mut output_window = [0u8; 512];

    for toc_href in [package.nav_href, package.ncx_href].into_iter().flatten() {
        let mut toc_path = String::<MAX_ENTRY_NAME_BYTES>::new();
        if resolve_epub_href(opf_path, toc_href, &mut toc_path).is_err() {
            continue;
        }
        let Ok(toc_entry) = zip.find_entry(&toc_path, scratch.header, scratch.name) else {
            continue;
        };
        slog!(
            "epub: toc entry {} compressed={} uncompressed={}",
            toc_path.as_str(),
            toc_entry.compressed_size,
            toc_entry.uncompressed_size
        );

        let (parse_ok, record_count, resident_full) = {
            let mut sink = LibraryTocSink {
                library: &mut *library,
                package,
                toc_href,
                toc_buf: &mut *toc_buf,
                record_count: 0,
                resident_full: false,
            };
            let mut tokenizer = StreamingXmlTokenizer::new();
            let is_ncx = toc_path.as_str().ends_with(".ncx");
            let ok = if is_ncx {
                let mut parser = NcxStreamParser::new();
                let feed_result = zip.read_entry_to_sink(
                    toc_entry,
                    scratch.compressed,
                    &mut output_window,
                    scratch.zip_inflate,
                    &mut |chunk| {
                        tokenizer
                            .feed_ncx(chunk, &mut parser, &mut sink)
                            .map_err(|_| proto::epub::ZipError::Inflate)
                    },
                );
                feed_result.is_ok() && tokenizer.finish_ncx(&mut parser, &mut sink).is_ok()
            } else {
                let mut parser = Epub3NavStreamParser::new();
                let feed_result = zip.read_entry_to_sink(
                    toc_entry,
                    scratch.compressed,
                    &mut output_window,
                    scratch.zip_inflate,
                    &mut |chunk| {
                        tokenizer
                            .feed_nav(chunk, &mut parser, &mut sink)
                            .map_err(|_| proto::epub::ZipError::Inflate)
                    },
                );
                feed_result.is_ok() && tokenizer.finish_nav(&mut parser, &mut sink).is_ok()
            };
            (ok, sink.record_count, sink.resident_full)
        };

        if parse_ok && (record_count > 0 || library.toc_count() > 0) {
            normalize_raw_toc_levels(toc_buf, record_count);
            let merged_count = merge_synthetic_spine_toc(package, record_count, toc_buf, library);
            populate_subsections_from_toc_buf(library, toc_buf, merged_count);
            let resident_full = resident_full || library.toc_count() >= library.toc_capacity();
            slog!(
                "epub: toc streamed {} chapter(s) ({} resident, {} with synthetic) from {} overflow={}",
                record_count,
                library.toc_count(),
                merged_count,
                toc_path.as_str(),
                resident_full
            );
            return merged_count;
        }
        slog!("epub: toc parse failed for {}", toc_path.as_str());
        library.clear_toc();
    }
    slog!("epub: toc unavailable, chapters fall back to spine");
    0
}

fn normalize_raw_toc_levels(toc_buf: &mut [u8], count: usize) {
    if count == 0 {
        return;
    }
    const RECORD_BYTES: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;
    let mut stack = [0u8; 8];
    let mut depth = 0usize;
    for i in 0..count {
        let base = i * RECORD_BYTES;
        if base + 2 >= toc_buf.len() {
            break;
        }
        let raw = toc_buf[base + 2];
        while depth > 0 && stack[depth - 1] >= raw {
            depth -= 1;
        }
        if depth == 0 {
            stack[0] = raw;
            depth = 1;
            toc_buf[base + 2] = 1;
        } else {
            let eff = (depth as u8 + 1).min(3);
            if depth < stack.len() {
                stack[depth] = raw;
                depth += 1;
            }
            toc_buf[base + 2] = eff;
        }
    }
}

fn populate_subsections_from_toc_buf(library: &mut ReaderStore, toc_buf: &[u8], count: usize) {
    library.clear_chapter_subsections();
    const RECORD_BYTES: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;
    let max = count.min(app_core::MAX_SD_CHAPTER_SUBSECTIONS);
    for i in 0..max {
        let base = i * RECORD_BYTES;
        if base + 2 < toc_buf.len() && toc_buf[base + 2] > 1 {
            library.set_chapter_subsection(i, true);
        }
    }
}

// Resident records must be a contiguous prefix of TOC.BIN. Otherwise
// chapter_pages_for_event indexes a different chapter than the Chapters view.
// A title that exceeds resident text capacity is represented by an empty title
// but retains its spine target, so all first 128 chapter pages stay aligned.
fn push_merged_resident_toc(
    library: &mut ReaderStore,
    record: &proto::cache::TocChapterRecord,
    disk_index: usize,
) {
    if library.toc_count() == disk_index {
        let _ = push_resident_toc_record(
            library,
            record.title_str(),
            record.level,
            record.spine_index,
        );
    }
}

struct TocMergeState<'a> {
    claimed: &'a [u8],
    seen_first_chapter: bool,
    current_parent_level: u8,
    section_counter: u32,
    merged_count: usize,
}

fn emit_synthetic_spine_item(
    package: &proto::epub::EpubPackage<'_>,
    u: usize,
    state: &mut TocMergeState<'_>,
    toc_buf: &mut [u8],
    max_out: usize,
    library: &mut ReaderStore,
) {
    const RECORD_BYTES: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;
    if (state.claimed[u / 8] & (1 << (u % 8))) != 0 {
        return;
    }
    let Some(spine_item) = package.spine.get(u) else {
        return;
    };
    if spine_item.href.is_empty() || spine_item_is_navigation(&spine_item, package) {
        return;
    }
    let level = if state.seen_first_chapter {
        state.current_parent_level.saturating_add(1).min(3)
    } else {
        1
    };
    let href = spine_item.href.of(package.opf_text);
    let stem = proto::cache::href_stem(href);
    let rel_sec = if level > 1 && proto::cache::is_generic_section_stem(stem) {
        state.section_counter = state.section_counter.saturating_add(1);
        Some(state.section_counter)
    } else {
        None
    };
    let synthetic = proto::cache::synthetic_toc_chapter_record(href, level, u as i16, rel_sec);
    let out_offset = state.merged_count * RECORD_BYTES;
    if out_offset + RECORD_BYTES <= max_out
        && proto::cache::encode_toc_chapter(
            &synthetic,
            &mut toc_buf[out_offset..out_offset + RECORD_BYTES],
        )
        .is_ok()
    {
        let disk_index = state.merged_count;
        state.merged_count += 1;
        push_merged_resident_toc(library, &synthetic, disk_index);
    }
}

fn merge_synthetic_spine_toc(
    package: &proto::epub::EpubPackage<'_>,
    raw_count: usize,
    toc_buf: &mut [u8],
    library: &mut ReaderStore,
) -> usize {
    const RECORD_BYTES: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;
    let cap = toc_buf.len() / RECORD_BYTES;
    if raw_count == 0 || raw_count > cap {
        return raw_count;
    }

    // An authored TOC can order links differently from the spine. Do not
    // interleave synthetic items in that case: preserving authored order is
    // safer than misplacing inserts and assigning them the wrong parent.
    let mut last_explicit_spine = None;
    // Track which spine items were claimed by explicit TOC records.
    let mut claimed = [0u8; proto::epub::MAX_SPINE_ITEMS / 8];
    for i in 0..raw_count {
        let offset = i * RECORD_BYTES;
        let spine_idx = proto::cache::decode_toc_chapter(&toc_buf[offset..offset + RECORD_BYTES])
            .map(|rec| rec.spine_index)
            .unwrap_or(-1);
        if spine_idx >= 0 && (spine_idx as usize) < package.spine.len() {
            let s = spine_idx as usize;
            if last_explicit_spine.is_some_and(|previous| s < previous) {
                return raw_count;
            }
            last_explicit_spine = Some(s);
            claimed[s / 8] |= 1 << (s % 8);
        }
    }

    // Check if there are any unlisted non-navigation spine items to synthesize.
    let mut has_unlisted = false;
    for (s, spine_item) in package.spine.iter().enumerate() {
        let is_claimed = (claimed[s / 8] & (1 << (s % 8))) != 0;
        if !is_claimed
            && !spine_item.href.is_empty()
            && !spine_item_is_navigation(&spine_item, package)
        {
            has_unlisted = true;
            break;
        }
    }
    if !has_unlisted {
        return raw_count;
    }

    // Move raw records to the tail of toc_buf to allow in-place merge.
    let raw_bytes = raw_count * RECORD_BYTES;
    let raw_start = toc_buf.len() - raw_bytes;
    toc_buf.copy_within(0..raw_bytes, raw_start);

    library.clear_toc();
    let mut raw_idx = 0;
    let mut next_unlisted_spine = 0;
    let mut state = TocMergeState {
        claimed: &claimed,
        seen_first_chapter: false,
        current_parent_level: 1,
        section_counter: 0,
        merged_count: 0,
    };

    while raw_idx < raw_count {
        let raw_offset = raw_start + raw_idx * RECORD_BYTES;
        let raw_record =
            match proto::cache::decode_toc_chapter(&toc_buf[raw_offset..raw_offset + RECORD_BYTES])
            {
                Ok(rec) => rec,
                Err(_) => {
                    raw_idx += 1;
                    continue;
                }
            };

        let target_spine = raw_record.spine_index;
        if target_spine >= 0 && (target_spine as usize) < package.spine.len() {
            let target_s = target_spine as usize;
            while next_unlisted_spine < target_s {
                let u = next_unlisted_spine;
                next_unlisted_spine += 1;
                let max_out = (raw_start + raw_idx * RECORD_BYTES).min(toc_buf.len());
                emit_synthetic_spine_item(package, u, &mut state, toc_buf, max_out, library);
            }
            next_unlisted_spine = next_unlisted_spine.max(target_s + 1);
        }

        state.seen_first_chapter = true;
        state.current_parent_level = raw_record.level.max(1);
        state.section_counter = 0;
        let out_offset = state.merged_count * RECORD_BYTES;
        if out_offset + RECORD_BYTES <= raw_start + (raw_idx + 1) * RECORD_BYTES
            && out_offset + RECORD_BYTES <= toc_buf.len()
            && proto::cache::encode_toc_chapter(
                &raw_record,
                &mut toc_buf[out_offset..out_offset + RECORD_BYTES],
            )
            .is_ok()
        {
            let disk_index = state.merged_count;
            state.merged_count += 1;
            push_merged_resident_toc(library, &raw_record, disk_index);
        }
        raw_idx += 1;
    }

    // Trailing unlisted spine items after the last explicit TOC record
    while next_unlisted_spine < package.spine.len() {
        let u = next_unlisted_spine;
        next_unlisted_spine += 1;
        let max_out = toc_buf.len();
        emit_synthetic_spine_item(package, u, &mut state, toc_buf, max_out, library);
    }

    state.merged_count
}

/// The spine item a TOC or guide `href` names.
///
/// Resolved against `base_href` first (the TOC entry's OPF-relative path, or
/// `""` for OPF `<guide>` links) so a navigation document in a subfolder links
/// relative to its own directory rather than the OPF root. Then tried loosest
/// last, each over the whole spine: an exact match against the resolved path,
/// one path ending in the other at a `/`, then the bare file name. Taking the
/// first item any rule accepted let `1.xhtml` claim `11.xhtml`, and a
/// same-named file in an earlier folder claim the one the href spells out.
fn spine_index_for_href<'s>(
    spine: impl Iterator<Item = &'s str> + Clone,
    base_href: &str,
    href: &str,
) -> Option<usize> {
    let raw_href = strip_fragment(href);
    if raw_href.is_empty() {
        return None;
    }
    let resolved = resolve_relative_href(base_href, raw_href);
    let target = resolved.as_deref().unwrap_or(raw_href);
    spine
        .clone()
        .position(|spine_href| spine_href == target)
        .or_else(|| {
            spine.clone().position(|spine_href| {
                ends_with_path(target, spine_href) || ends_with_path(spine_href, target)
            })
        })
        .or_else(|| {
            spine
                .clone()
                .position(|spine_href| file_name(spine_href) == file_name(target))
        })
}

fn resolve_relative_href(base_href: &str, href: &str) -> Option<String<MAX_ENTRY_NAME_BYTES>> {
    let base_dir = if href.starts_with('/') {
        ""
    } else {
        strip_fragment(base_href)
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir)
    };
    let mut out = String::<MAX_ENTRY_NAME_BYTES>::new();
    // Segments past the cap are counted rather than written, so a later `..`
    // cancels them first: `temp/../chapter.xhtml` resolves even when `temp`
    // alone would not fit.
    let mut unwritten = 0usize;
    for segment in base_dir.split('/').chain(href.split('/')) {
        match segment {
            "" | "." => {}
            ".." if unwritten > 0 => unwritten -= 1,
            ".." => {
                if let Some((parent, _)) = out.as_str().rsplit_once('/') {
                    let parent_len = parent.len();
                    out.truncate(parent_len);
                } else {
                    out.clear();
                }
            }
            _ => {
                let separator = usize::from(!out.is_empty());
                if unwritten > 0 || out.len() + separator + segment.len() > out.capacity() {
                    unwritten += 1;
                    continue;
                }
                if separator == 1 {
                    out.push('/').ok()?;
                }
                out.push_str(segment).ok()?;
            }
        }
    }
    (unwritten == 0).then_some(out)
}

/// Whether `path` ends with `tail` as whole components: `a/b.xhtml` ends with
/// `b.xhtml`, and `ab.xhtml` does not.
fn ends_with_path(path: &str, tail: &str) -> bool {
    path.len() > tail.len()
        && path.ends_with(tail)
        && path.as_bytes()[path.len() - tail.len() - 1] == b'/'
}

fn file_name(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value)
}

/// Streams one spine item through the resumable block parser in bounded
/// windows into `sink`: spine XHTML of any size decodes completely, with no
/// prefix truncation. The parser's in-body assumption is sniffed from the
/// first decoded window, mirroring the whole-document contains() check.
/// Returns how the read ended and, for a read that reached the end, how the
/// parser's finish did; a parse error on the way is left in `parse_error`
/// and the read reports `Inflate`. With stylesheet reload enabled, that
/// error is [`XhtmlError::StylesheetsWanted`] when the chapter links sheets
/// `css` does not hold. Nothing has reached `sink` then. The caller starts
/// the chapter in the CSS table first.
#[expect(clippy::too_many_arguments)] // ZIP reader, entry, caller-owned buffers, error sink, CSS rules, and block sink.
fn stream_chapter<Z: EpubZipOps, S: XhtmlBlockSink>(
    zip: &mut Z,
    entry: OwnedZipEntry,
    compressed: &mut [u8],
    window: &mut [u8],
    inflate: &mut ZipInflateScratch,
    parse_error: &mut Option<XhtmlError>,
    css: &mut CssRules<'_>,
    sink: &mut S,
) -> (Result<(), proto::epub::ZipError>, Result<(), XhtmlError>) {
    let mut tokenizer = StreamingXmlTokenizer::new();
    let mut parser: Option<XhtmlBlockStreamParser> = None;
    let read = zip.read_entry_to_sink(entry, compressed, window, inflate, &mut |chunk| {
        let parser = parser.get_or_insert_with(|| {
            let has_body = bytes_contain(chunk, b"<body") || bytes_contain(chunk, b":body");
            XhtmlBlockStreamParser::new(!has_body)
        });
        tokenizer
            .feed_xhtml_blocks(chunk, parser, Some(&mut *css), sink)
            .map_err(|err| {
                *parse_error = Some(err);
                proto::epub::ZipError::Inflate
            })
    });
    let finished = match (&read, parser.as_mut()) {
        (Ok(()), Some(parser)) => tokenizer.finish_xhtml_blocks(parser, sink),
        _ => Ok(()),
    };
    (read, finished)
}

/// What the spine walk lends the rule table out of the XHTML scratch.
const CSS_SCRATCH_BYTES: usize = 4096;
/// The head of that: a resolved stylesheet path, and the name scratch its
/// lookup compares against. The ZIP name scratch itself is the image
/// lookup's while a chapter streams.
const CSS_PATH_BYTES: usize = 2 * MAX_ENTRY_NAME_BYTES;

/// Fills `css` from the stylesheets the chapter at `chapter_path` links. A
/// stylesheet that is missing, too large or damaged is left out, and only a
/// storage fault fails the load.
#[inline(never)]
#[expect(clippy::too_many_arguments)] // ZIP reader, chapter path, CSS rules, and caller-owned decompression scratch buffers.
fn load_stylesheets<Z: EpubZipOps>(
    zip: &mut Z,
    chapter_path: &str,
    css: &mut CssRules<'_>,
    paths: &mut [u8],
    header: &mut [u8; READER_HEADER_SCRATCH],
    compressed: &mut [u8],
    window: &mut [u8],
    inflate: &mut ZipInflateScratch,
) -> Result<(), proto::epub::ZipError> {
    let (path, name) = paths.split_at_mut(paths.len() / 2);
    // The chapter has stopped. Lend part of its idle inflate window to
    // the rollback copy, leaving the rest for stylesheet decoding.
    let (backup, window) = window.split_at_mut(CSS_SCRATCH_BYTES);
    css.begin_load();
    for index in 0..MAX_STYLESHEET_LINKS {
        let Some(href) = css.linked_href(index) else {
            break;
        };
        let Ok(path) = proto::image::path::resolve_image_path(chapter_path, href, path) else {
            continue;
        };
        let entry = match zip.find_entry(path, header, name) {
            Ok(entry) => entry,
            Err(proto::epub::ZipError::Io) => return Err(proto::epub::ZipError::Io),
            Err(proto::epub::ZipError::ReadBudgetExceeded) => {
                slog!("epub: stylesheet {} budget exceeded", path);
                break;
            }
            Err(err) => {
                slog!("epub: stylesheet {} not found ({:?})", path, err);
                continue;
            }
        };
        if entry.uncompressed_size > MAX_STYLESHEET_BYTES
            || (entry.compression_method == 0 && entry.compressed_size != entry.uncompressed_size)
        {
            slog!(
                "epub: stylesheet {} skipped ({} B)",
                path,
                entry.uncompressed_size
            );
            continue;
        }
        let read = {
            css.begin_linked_sheet(index);
            css.read_linked_sheet(entry.uncompressed_size, backup, |emit| {
                zip.read_entry_to_sink(entry, compressed, window, inflate, emit)
            })
        };
        match read {
            Ok(()) => {}
            Err(proto::epub::ZipError::Io) => return Err(proto::epub::ZipError::Io),
            Err(proto::epub::ZipError::ReadBudgetExceeded) => {
                slog!("epub: stylesheet {} budget exceeded", path);
                break;
            }
            Err(err) => slog!("epub: stylesheet {} unreadable ({:?})", path, err),
        }
    }
    css.finish_load();
    slog!("epub: stylesheets loaded, {} rule(s)", css.len());
    Ok(())
}

/// A book's file on the card, read at offsets within the open's read budget.
pub(crate) struct SdFileReadAt<
    'a,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    file: File<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    len: u32,
    read_ops: u32,
    read_bytes: u32,
    max_read_ops: u32,
    max_read_bytes: u32,
    stylesheet_read_ops: u32,
    stylesheet_read_bytes: u32,
    read_budget_exceeded: bool,
    /// Asked before each read. True refuses the read, for a caller that
    /// gives way to a press.
    stop: Option<&'a dyn Fn() -> bool>,
}

struct ReadBudgetSnapshot {
    read_ops: u32,
    read_bytes: u32,
    max_read_ops: u32,
    max_read_bytes: u32,
    read_budget_exceeded: bool,
}

impl<'a, D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    SdFileReadAt<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    pub(crate) fn new(file: File<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>) -> Self {
        let len = file.length();
        Self {
            file,
            len,
            read_ops: 0,
            read_bytes: 0,
            max_read_ops: EPUB_OPEN_READ_OP_LIMIT,
            max_read_bytes: EPUB_OPEN_READ_BYTE_LIMIT,
            stylesheet_read_ops: 0,
            stylesheet_read_bytes: 0,
            read_budget_exceeded: false,
            stop: None,
        }
    }

    /// Refuse every read once `stop` answers true. The refusal reads as a
    /// failed read, so the caller keeps its own note of why it stopped.
    pub(crate) fn stopping_when(mut self, stop: &'a dyn Fn() -> bool) -> Self {
        self.stop = Some(stop);
        self
    }

    fn snapshot_read_budget(&self) -> ReadBudgetSnapshot {
        ReadBudgetSnapshot {
            read_ops: self.read_ops,
            read_bytes: self.read_bytes,
            max_read_ops: self.max_read_ops,
            max_read_bytes: self.max_read_bytes,
            read_budget_exceeded: self.read_budget_exceeded,
        }
    }

    fn restore_read_budget(&mut self, saved: ReadBudgetSnapshot) {
        self.read_ops = saved.read_ops;
        self.read_bytes = saved.read_bytes;
        self.max_read_ops = saved.max_read_ops;
        self.max_read_bytes = saved.max_read_bytes;
        self.read_budget_exceeded = saved.read_budget_exceeded;
    }

    fn enter_stylesheet_budget(&mut self) -> ReadBudgetSnapshot {
        let saved = self.snapshot_read_budget();
        self.read_ops = self.stylesheet_read_ops;
        self.read_bytes = self.stylesheet_read_bytes;
        self.max_read_ops = EPUB_STYLESHEET_READ_OP_LIMIT;
        self.max_read_bytes = EPUB_STYLESHEET_READ_BYTE_LIMIT;
        self.read_budget_exceeded = false;
        saved
    }

    fn leave_stylesheet_budget(&mut self, saved: ReadBudgetSnapshot) {
        self.stylesheet_read_ops = self.read_ops;
        self.stylesheet_read_bytes = self.read_bytes;
        self.restore_read_budget(saved);
    }

    /// An idle metadata probe gets much smaller ZIP I/O limits than a book open.
    pub(crate) fn for_metadata(file: File<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>) -> Self {
        let mut reader = Self::new(file);
        reader.max_read_ops = 2_048;
        reader.max_read_bytes = 4 * 1024 * 1024;
        reader
    }
}

trait StylesheetReadBudgetZip {
    fn snapshot_read_budget(&mut self) -> Option<ReadBudgetSnapshot> {
        None
    }

    fn restore_read_budget(&mut self, _saved: Option<ReadBudgetSnapshot>) {}

    fn enter_stylesheet_budget(&mut self) -> Option<ReadBudgetSnapshot> {
        None
    }

    fn leave_stylesheet_budget(&mut self, _saved: Option<ReadBudgetSnapshot>) {}
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    StylesheetReadBudgetZip
    for ZipStream<'_, SdFileReadAt<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn snapshot_read_budget(&mut self) -> Option<ReadBudgetSnapshot> {
        Some(self.reader_mut().snapshot_read_budget())
    }

    fn restore_read_budget(&mut self, saved: Option<ReadBudgetSnapshot>) {
        if let Some(saved) = saved {
            self.reader_mut().restore_read_budget(saved);
        }
    }

    fn enter_stylesheet_budget(&mut self) -> Option<ReadBudgetSnapshot> {
        Some(self.reader_mut().enter_stylesheet_budget())
    }

    fn leave_stylesheet_budget(&mut self, saved: Option<ReadBudgetSnapshot>) {
        if let Some(saved) = saved {
            self.reader_mut().leave_stylesheet_budget(saved);
        }
    }
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize> ReadAt
    for SdFileReadAt<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    type Error = ();

    fn len(&mut self) -> Result<u32, Self::Error> {
        Ok(self.len)
    }

    fn read_budget_exceeded(&self) -> bool {
        self.read_budget_exceeded
    }

    fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<usize, Self::Error> {
        if self.stop.is_some_and(|stop| stop()) {
            return Err(());
        }
        if self.read_ops >= self.max_read_ops || self.read_bytes >= self.max_read_bytes {
            self.read_budget_exceeded = true;
            slog!(
                "epub: open read budget exceeded ops={} bytes={} at offset={} request={}",
                self.read_ops,
                self.read_bytes,
                offset,
                out.len()
            );
            return Err(());
        }
        let requested = out.len();
        let remaining_budget = self.max_read_bytes.saturating_sub(self.read_bytes) as usize;
        let read_len = requested
            .min(EPUB_READ_AT_CHUNK_BYTES)
            .min(remaining_budget);
        if read_len == 0 {
            self.read_budget_exceeded = true;
            return Err(());
        }
        // Whole blocks from a block boundary go to the card as one
        // multi-block read; through the cache each block is a command of its
        // own, which held image decodes under 1 MB/s. A head before the
        // boundary, or a tail short of a block, goes through the cache, and
        // the caller asks again for the rest.
        let into_block = offset as usize % Block::LEN;
        let (read_len, whole_blocks) = if into_block != 0 {
            (read_len.min(Block::LEN - into_block), false)
        } else if read_len >= Block::LEN {
            (read_len - read_len % Block::LEN, true)
        } else {
            (read_len, false)
        };
        let mut last_err = None;
        for attempt in 0..3 {
            if let Err(err) = self.file.seek_from_start(offset) {
                last_err = Some(err);
                continue;
            }
            let read = match whole_blocks
                .then(|| Block::slice_from_bytes_mut(&mut out[..read_len]))
                .flatten()
            {
                Some(blocks) => self.file.read_blocks(blocks),
                None => self.file.read(&mut out[..read_len]),
            };
            match read {
                Ok(count) => {
                    self.read_ops = self.read_ops.saturating_add(1);
                    self.read_bytes = self.read_bytes.saturating_add(count as u32);
                    if attempt > 0 {
                        slog!(
                            "epub: read_at recovered at {} len {} attempt {}",
                            offset,
                            read_len,
                            attempt + 1
                        );
                    }
                    return Ok(count);
                }
                Err(err) => {
                    last_err = Some(err);
                    for _ in 0..128 {
                        core::hint::spin_loop();
                    }
                }
            }
        }
        let err = last_err.expect("read_at records an error before retry exhaustion");
        slog!(
            "epub: read_at failed at {} len {}: {:?}",
            offset,
            read_len,
            err
        );
        Err(())
    }
}

fn resolve_epub_href(
    opf_path: &str,
    href: &str,
    out: &mut String<MAX_ENTRY_NAME_BYTES>,
) -> Result<(), ReaderCacheError> {
    out.clear();
    if href.starts_with('/') {
        out.push_str(href.trim_start_matches('/'))
            .map_err(|_| ReaderCacheError::EntryNameTooLong)?;
        return Ok(());
    }
    if let Some((dir, _)) = opf_path.rsplit_once('/') {
        out.push_str(dir)
            .and_then(|_| out.push('/'))
            .map_err(|_| ReaderCacheError::EntryNameTooLong)?;
    }
    let href_no_fragment = href.split('#').next().unwrap_or(href);
    out.push_str(href_no_fragment)
        .map_err(|_| ReaderCacheError::EntryNameTooLong)
}

struct LibraryBlockSink<
    'a,
    'r,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    library: &'a mut ReaderStore,
    root: &'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    /// The book's SECTIONS directory, opened once for the whole build.
    /// `None` when the cache directories could not be created — section
    /// writes then fail per section and the book publishes as partial.
    sections_dir: Option<&'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
    source_identity: (u32, u32),
    font_metrics: &'a mut MetricCache,
    section_count: &'a mut usize,
    total_pages: &'a mut u32,
    book_partial: &'a mut bool,
    /// Accumulated wall time spent writing section files, for the
    /// `bench: storage_build` line.
    write_micros: &'a mut u64,
    spine_index: u16,
    line: String<MAX_READER_BLOCK_TEXT>,
    /// Running ink width of `line`. Measurement starts in Regular and
    /// explicit markers switch subsequent runs, so the running width
    /// matches a from-scratch measure.
    line_ink: LineInkCursor,
    line_role: TextRole,
    line_align: TextAlign,
    line_style: FontStyle,
    pending_space: bool,
    dropping_paragraph: bool,
    paragraph_has_output: bool,
    paragraph_preformatted: bool,
    pub(crate) hyphenation: Hyphenation,
    pub(crate) hyphen_run: u8,
    pub(crate) line_hyphenated: bool,
    line_mid_word: bool,
    pub(crate) line_unindented: bool,
    /// Whether the block before the arena's first sets the paragraph after
    /// it flush left (`ui::reading::suppresses_following_indent`). That
    /// block is in a section already written, so a flush records the answer.
    flush_left_after_written: bool,
    stopped: bool,
    target_pages: usize,
    generate_toc_from_headings: bool,
    generated_toc_for_spine: bool,
    pending_toc_role: Option<TextRole>,
    pending_toc_title: String<{ proto::cache::TOC_CHAPTER_TITLE_BYTES }>,
    pending_toc_join_no_space: bool,
    /// Incremental page-index cursor: each appended line advances the page
    /// records in O(1) instead of triggering a full `rebuild_page_index`
    /// re-walk of every accumulated block — O(blocks²) per section before.
    /// Hard invariant: the records must stay bit-identical to a full
    /// rebuild (they persist into section files), which the shared cursor's
    /// host tests check step-by-step against the naive walk. The carry path
    /// falls back to a full rebuild and re-adopts its cursor.
    page_cursor: ui::reading::PageIndexCursor,
    /// Latched when a page record was dropped past the `pages` capacity,
    /// mirroring the full rebuild's silent drop.
    page_overflowed: bool,
    /// Start offset and length of the block in the spine item's logical stream.
    block_offset: u32,
    block_len: u32,
    /// Bytes of the block consumed by line formatting, clamped to `block_len`.
    block_consumed: u32,
    /// Logical start offset of the line in progress.
    line_offset: u32,
    pub(crate) window: LineWindow<'a>,
    /// The tallest image inside the line in hand; 0 for none.
    line_image_height: u16,
}

impl<'a, 'r, D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    LibraryBlockSink<'a, 'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    /// Fresh sink state for one spine-item run. Both the full EPUB build
    /// and the CONT.BIN replay construct their runs here, so the two paths
    /// start from identical state by construction — replay must reproduce
    /// the full build's layout exactly.
    #[expect(clippy::too_many_arguments)] // The sink's borrow set: counters and stores that must stay caller-owned references, not a wrapper struct built per spine item
    fn begin_spine(
        library: &'a mut ReaderStore,
        root: &'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
        sections_dir: Option<&'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>>,
        source_identity: (u32, u32),
        font_metrics: &'a mut MetricCache,
        section_count: &'a mut usize,
        total_pages: &'a mut u32,
        book_partial: &'a mut bool,
        write_micros: &'a mut u64,
        spine_index: u16,
        target_pages: usize,
        generate_toc_from_headings: bool,
        hyphenation: Hyphenation,
        window_buf: &'a mut [u8],
    ) -> Self {
        library.clear_lines();
        let line_ink = LineInkCursor::new(library, FontStyle::Regular);
        let page_box = library.page_box();
        Self {
            library,
            root,
            sections_dir,
            source_identity,
            font_metrics,
            section_count,
            total_pages,
            book_partial,
            write_micros,
            spine_index,
            line: String::new(),
            line_ink,
            line_role: TextRole::Body,
            line_align: TextAlign::Justify,
            line_style: FontStyle::Regular,
            pending_space: false,
            dropping_paragraph: false,
            paragraph_has_output: false,
            paragraph_preformatted: false,
            hyphenation,
            hyphen_run: 0,
            line_hyphenated: false,
            line_mid_word: false,
            line_unindented: false,
            flush_left_after_written: false,
            stopped: false,
            target_pages,
            generate_toc_from_headings,
            generated_toc_for_spine: false,
            pending_toc_role: None,
            pending_toc_title: String::new(),
            pending_toc_join_no_space: false,
            block_offset: 0,
            block_len: 0,
            block_consumed: 0,
            line_offset: 0,
            page_cursor: ui::reading::PageIndexCursor::start(page_box),
            page_overflowed: false,
            window: LineWindow::new(window_buf),
            line_image_height: 0,
        }
    }
}

#[derive(Clone, Copy)]
enum LineInkCursor {
    BuiltIn(StyledInkCursor),
    Custom(CustomLineInkCursor),
}

/// Whether lines are measured in the SD face. Only while its faces are
/// resident: without them the page is drawn in the face
/// `display::font::custom_weighted` falls back to, so it is measured in that
/// one too.
fn measures_in_sd_face(library: &ReaderStore) -> bool {
    library.type_settings().family == FontFamily::Custom
        && !display::font::builtin_custom_available()
        && library.custom_font_available()
}

impl LineInkCursor {
    fn new(library: &ReaderStore, default_style: FontStyle) -> Self {
        let settings = library.type_settings();
        if measures_in_sd_face(library) {
            Self::Custom(CustomLineInkCursor::new(settings, default_style))
        } else {
            Self::BuiltIn(StyledInkCursor::new(settings, default_style))
        }
    }

    fn width(&self) -> i16 {
        match self {
            Self::BuiltIn(cursor) => cursor.width(),
            Self::Custom(cursor) => cursor.width(),
        }
    }

    fn push_piece(&mut self, join_fp: i32, piece: &InkPiece, style: FontStyle) {
        match self {
            Self::BuiltIn(cursor) => cursor.push_piece(join_fp, piece, style),
            Self::Custom(cursor) => cursor.push_piece(join_fp, piece, style),
        }
    }

    /// An inline image `width` columns wide: exactly its width, kerning
    /// with nothing.
    fn push_object(&mut self, width: u16) {
        match self {
            Self::BuiltIn(cursor) => cursor.push_object(width),
            Self::Custom(cursor) => cursor.push_object(width),
        }
    }
}

#[derive(Clone, Copy)]
struct CustomLineInkCursor {
    advance_fp: i32,
    right: i16,
    settings: TypeSettings,
    style: FontStyle,
    /// The glyph the next one kerns against, as `InkCursor` keeps it for a
    /// built-in face.
    previous: Option<u16>,
}

impl CustomLineInkCursor {
    const fn new(settings: TypeSettings, default_style: FontStyle) -> Self {
        Self {
            advance_fp: 0,
            right: 0,
            settings,
            style: default_style,
            previous: None,
        }
    }

    /// Pushes `text` as `StyledInkCursor::push_str` pushes it in a built-in
    /// face: kerned glyph against glyph, across calls, up to a style marker.
    fn push_str<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
        &mut self,
        root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
        library: &ReaderStore,
        metrics: &mut MetricCache,
        text: &str,
    ) -> bool
    where
        D: embedded_sdmmc::BlockDevice,
        T: TimeSource,
    {
        let mut previous = self.previous;
        let start_style = self.style;
        let ok = crate::custom_font::for_each_metric(
            root,
            library,
            metrics,
            self.settings.size,
            self.settings.weight,
            start_style,
            text,
            &mut previous,
            |style, glyph| {
                self.style = style;
                self.push_glyph(glyph);
            },
        );
        // `for_each_metric` invokes the callback only for visible glyphs, so
        // a marker-only or marker-ending chunk leaves `self.style` behind.
        // Mirror `StyledInkCursor::push_str` so subsequent calls use the
        // marker's style (and `previous` was already cleared by `took_marker`).
        if text.contains(display::font::STYLE_MARKER) {
            let mut style = start_style;
            let mut chars = text.chars();
            while let Some(ch) = chars.next() {
                if ch == display::font::STYLE_MARKER {
                    if let Some(code) = chars.next() {
                        style = display::font::style_from_marker_code(code).unwrap_or(style);
                    }
                }
            }
            self.style = style;
        }
        self.previous = previous;
        ok
    }

    fn push_glyph(&mut self, glyph: ui::custom_font::RunGlyph) {
        let Some(metric) = glyph.metric else {
            self.advance_fp += 8 << 4;
            self.right = self.right.max(fixed_ceil(self.advance_fp));
            return;
        };
        self.advance_fp += glyph.kern_fp;
        let advance = fixed_round(self.advance_fp);
        let glyph_right = advance + metric.x_offset as i16 + metric.width as i16;
        self.right = self.right.max(glyph_right);
        self.advance_fp += metric.advance_fp as i32;
    }

    fn push_piece(&mut self, join_fp: i32, piece: &InkPiece, style: FontStyle) {
        let end = self.advance_fp + join_fp + piece.advance_fp;
        self.right = self.right.max(piece.right(end));
        self.advance_fp = end;
        self.style = style;
        if piece.last.is_some() {
            self.previous = piece.last;
        }
    }

    fn push_object(&mut self, width: u16) {
        let left = fixed_round(self.advance_fp);
        self.right = self.right.max(left.saturating_add(width as i16));
        self.advance_fp += i32::from(width) << 4;
        self.previous = None;
    }

    fn width(&self) -> i16 {
        self.right.max(fixed_ceil(self.advance_fp))
    }
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn reset_line_ink(&mut self) {
        self.line_ink = LineInkCursor::new(self.library, FontStyle::Regular);
    }

    fn push_line_ink_str(&mut self, text: &str) {
        Self::push_ink_str(
            self.root,
            self.library,
            self.font_metrics,
            &mut self.line_ink,
            text,
        );
    }

    fn push_line_ink_suffix(&mut self, start: usize) {
        Self::push_ink_str(
            self.root,
            self.library,
            self.font_metrics,
            &mut self.line_ink,
            &self.line[start..],
        );
    }

    fn push_ink_str(
        root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
        library: &mut ReaderStore,
        font_metrics: &mut MetricCache,
        line_ink: &mut LineInkCursor,
        text: &str,
    ) {
        match line_ink {
            LineInkCursor::BuiltIn(cursor) => cursor.push_str(text),
            LineInkCursor::Custom(cursor) => {
                if !cursor.push_str(root, library, font_metrics, text) {
                    library.set_kerning_degraded(true);
                }
            }
        }
    }

    fn line_ink_width(&self) -> i16 {
        self.line_ink.width()
    }

    fn line_takes_indent(&self) -> bool {
        !self.line_unindented
            && (self.library.block_count() == 0
                || self
                    .library
                    .block_paragraph_end
                    .get(self.library.block_count().wrapping_sub(1))
                    .copied()
                    .unwrap_or(true))
            && !self.follows_indent_suppressor()
    }

    /// Whether the line in hand follows a heading, a block quote or a scene
    /// break, after which a paragraph opens flush left. Asked of the stored
    /// block the page will ask (`ui::reading::block_first_line_indent`), so
    /// the wrap and the drawing agree.
    fn follows_indent_suppressor(&self) -> bool {
        match self.library.block_count().checked_sub(1) {
            Some(last) => ui::reading::suppresses_following_indent(&*self.library, last),
            None => self.flush_left_after_written,
        }
    }

    /// Records, before the arena gives up block `last` and those before it,
    /// what [`Self::follows_indent_suppressor`] will need of it.
    fn remember_written_tail(&mut self, last: usize) {
        self.flush_left_after_written =
            ui::reading::suppresses_following_indent(&*self.library, last);
    }

    /// Mirror the block just appended (at `block_count - 1`) into the page
    /// index through the shared incremental cursor — O(1) per line.
    fn note_block_appended(&mut self) {
        let index = self.library.block_count() - 1;
        self.page_overflowed = layout::place_appended_block(
            self.library,
            &mut self.page_cursor,
            index,
            self.page_overflowed,
        );
    }

    /// Take `source_len` bytes of a word into the line in progress, and the
    /// space after it when they end the word. A word split at a line end is
    /// taken in two: its head up to where the tail resumes (a soft hyphen
    /// there included), then the tail with the space, so the source is
    /// charged its separator once however many lines the word spans.
    fn note_word_placed(&mut self, source_len: usize, ends_word: bool, line_was_empty: bool) {
        if line_was_empty {
            self.line_offset = self.block_offset.saturating_add(self.block_consumed);
        }
        let taken = (source_len as u32).saturating_add(u32::from(ends_word));
        self.block_consumed = self
            .block_consumed
            .saturating_add(taken)
            .min(self.block_len);
    }

    /// Place the last block again after `mark_last_block_paragraph_end`
    /// grows it by its paragraph gap. A mark that makes the block a widow
    /// rebuilds the page index.
    fn note_last_block_grew(&mut self, index: usize) {
        if let Some(overflowed) =
            layout::replace_last_block(self.library, &mut self.page_cursor, index)
        {
            self.page_overflowed = overflowed;
        }
    }

    fn reset_page_cursor(&mut self) {
        self.page_cursor = ui::reading::PageIndexCursor::start(self.library.page_box());
        self.page_overflowed = false;
    }

    fn commit_pending_toc(&mut self) {
        let Some(role) = self.pending_toc_role.take() else {
            return;
        };
        if !self.generated_toc_for_spine
            && !self.pending_toc_title.is_empty()
            && self.library.push_toc_record(
                self.pending_toc_title.as_str(),
                heading_toc_level(role),
                self.spine_index as i16,
            )
        {
            self.generated_toc_for_spine = true;
        }
        self.pending_toc_title.clear();
        self.pending_toc_join_no_space = false;
    }

    fn note_generated_toc_line(&mut self, line: &str, role: TextRole) {
        let mid_word_break = core::mem::take(&mut self.line_mid_word);
        let synthetic_hyphen = self.line_hyphenated;
        if !self.generate_toc_from_headings || self.generated_toc_for_spine {
            return;
        }
        if matches!(
            role,
            TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3
        ) {
            if self.pending_toc_role.is_some_and(|prev| prev != role) {
                self.commit_pending_toc();
                if self.generated_toc_for_spine {
                    return;
                }
            }
            let mut plain = String::<160>::new();
            push_plain_styled_text(line, &mut plain);
            let trimmed = plain.as_str().trim();
            let trimmed = if synthetic_hyphen {
                trimmed.strip_suffix('-').unwrap_or(trimmed)
            } else {
                trimmed
            };
            if trimmed.is_empty() {
                self.pending_toc_join_no_space = false;
                return;
            }
            if self.pending_toc_role.is_none() {
                self.pending_toc_role = Some(role);
            } else if !self.pending_toc_title.is_empty() && !self.pending_toc_join_no_space {
                let Some(first) = trimmed.chars().next() else {
                    return;
                };
                if self.pending_toc_title.len() + 1 + first.len_utf8()
                    <= self.pending_toc_title.capacity()
                {
                    let _ = self.pending_toc_title.push(' ');
                } else {
                    self.commit_pending_toc();
                    return;
                }
            }
            for ch in trimmed.chars() {
                if self.pending_toc_title.push(ch).is_err() {
                    self.commit_pending_toc();
                    return;
                }
            }
            self.pending_toc_join_no_space = mid_word_break;
        } else {
            self.commit_pending_toc();
        }
    }

    fn finish_spine(&mut self, partial: bool) {
        flush_styled_preview_line(self, true);
        self.commit_pending_toc();
        self.flush_section(partial || self.stopped, false);
    }

    fn flush_section(&mut self, partial: bool, carry_incomplete: bool) -> bool {
        self.window.forget_lines();
        if self.library.block_count() == 0 || self.library.page_count() == 0 {
            if let Some(last) = self.library.block_count().checked_sub(1) {
                self.remember_written_tail(last);
            }
            self.library.clear_lines();
            self.reset_page_cursor();
            return true;
        }
        if self.library.book_sections.is_full() {
            *self.book_partial = true;
            self.stopped = true;
            return false;
        }
        if partial {
            *self.book_partial = true;
        }

        // Intermediate sections end on a whole page: the half-finished final
        // page carries into the next section rather than being written as a
        // short, half-empty page the reader would stop on mid-chapter. The
        // last section of a chapter (finish_spine) keeps its trailing page —
        // that is the genuine end of the text.
        let full_blocks = self.library.block_count();
        let full_pages = self.library.page_count();
        let carry_first = if carry_incomplete && full_pages > 1 {
            let cut = self.library.page_first_block(full_pages - 1);
            (cut > 0 && cut < full_blocks).then_some(cut)
        } else {
            None
        };
        let trimmed =
            carry_first.map(|cut| self.library.trim_to_page_boundary(cut, full_pages - 1));

        self.library.set_cached_spine(self.spine_index);
        // Keep `section_partial` true only when the section itself stopped
        // short, so resident pages stay usable in this open; degraded kerning
        // is persisted separately in `SectionV2Header.degraded` by
        // `write_v2_section_body` so reindex/reuse checks still reject it.
        self.library.set_section_partial(partial);
        // True if this section finishes the current spine item.
        self.library.set_section_ends_spine(!carry_incomplete);
        let section_id = (*self.section_count).min(u16::MAX as usize) as u16;
        let write_started = Instant::now();
        let wrote = match self.sections_dir {
            Some(sections) => files::write_v2_section_cache_in(
                sections,
                self.source_identity,
                section_id,
                self.library,
            ),
            None => false,
        };
        *self.write_micros += write_started.elapsed().as_micros();
        if !wrote {
            *self.book_partial = true;
        }
        if !self.library.book_sections.push(BookV2SectionRecord {
            section: section_id,
            spine: self.spine_index,
            start_page: *self.total_pages,
            page_count: self.library.page_count().min(u16::MAX as usize) as u16,
            partial,
            // Where this section opens, taken from the page that opens it.
            logical_offset: self
                .library
                .page_anchor(0)
                .map_or(0, |anchor| anchor.offset),
        }) {
            *self.book_partial = true;
            self.stopped = true;
            return false;
        }
        *self.total_pages = (*self.total_pages).saturating_add(self.library.page_count() as u32);
        *self.section_count += 1;

        match carry_first {
            Some(cut) => {
                if let Some(tail) = trimmed {
                    self.library.restore_trimmed(tail);
                }
                self.remember_written_tail(cut - 1);
                self.library.carry_last_page(cut);
                // Full rebuild on the carry path: the carried blocks were
                // rebased, so re-derive the page records and adopt the
                // walk's cursor for the appends that follow.
                let (cursor, overflowed) = layout::rebuild_page_index(self.library);
                self.page_cursor = cursor;
                self.page_overflowed = overflowed;
            }
            None => {
                self.remember_written_tail(full_blocks - 1);
                self.library.clear_lines();
                self.reset_page_cursor();
            }
        }
        true
    }

    #[expect(clippy::too_many_arguments)] // One pushed block, as the sink trait hands it over
    fn push_text_block(
        &mut self,
        text: &str,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        mode: TextMode,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        if self.stopped {
            return Err(XhtmlError::TooManyRuns);
        }
        self.flush_if_full();
        self.block_offset = logical_offset;
        self.block_len = text.len() as u32;
        self.block_consumed = 0;
        push_styled_preview_fragment(
            self,
            text,
            preview_style_for_proto_style(style, role),
            role,
            align,
            paragraph_end,
            mode,
        );
        self.flush_if_full();
        Ok(())
    }

    fn flush_if_full(&mut self) {
        if self.library.page_count() >= self.target_pages
            || self.library.block_count() >= self.library.block_capacity().saturating_sub(4)
            || self.library.text_capacity_reached()
        {
            // The line still being filled is not pushed here: the section
            // carries its unfinished last page forward, and the line keeps
            // collecting words until it wraps naturally. Pushing it early
            // ended a line mid-paragraph at most section boundaries. A
            // line awaiting repair has it first, while it can be taken
            // back.
            if self.window.repair_pending() {
                repair_window(self, End::Window);
            }
            self.flush_section(false, true);
        }
    }
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize> XhtmlBlockSink
    for LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn push_block(
        &mut self,
        text: &str,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        self.push_text_block(
            text,
            role,
            style,
            align,
            paragraph_end,
            TextMode::Prose,
            logical_offset,
        )
    }

    fn push_text_run(
        &mut self,
        text: &str,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        paragraph_end: bool,
        mode: TextMode,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        self.push_text_block(
            text,
            role,
            style,
            align,
            paragraph_end,
            mode,
            logical_offset,
        )
    }

    fn push_image_block(
        &mut self,
        image: ContentImage,
        alt: &str,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        if self.stopped {
            return Err(XhtmlError::TooManyRuns);
        }
        // The paragraph ended before the image.
        if !self.line.is_empty() {
            flush_styled_preview_line(self, true);
        }
        self.commit_pending_toc();
        self.flush_if_full();
        if self.stopped {
            return Err(XhtmlError::TooManyRuns);
        }
        if self.library.type_settings().suppress_images {
            return Ok(());
        }
        let (width, height) = ui::reading::fit_image(
            self.library.page_box(),
            u32::from(image.width),
            u32::from(image.height),
        );
        self.block_offset = logical_offset;
        self.block_len = 1;
        self.block_consumed = 0;
        self.line_offset = logical_offset;
        let at = proto::anchor::ContentAnchor::at(self.spine_index, logical_offset);
        let write =
            |out: &mut [u8]| encode_image_token(image.slot, width, Some(alt), out).map(str::len);
        if !self.library.push_image_block(height, at, write) {
            // The arena filled: flush and retry in a fresh one, as a line
            // does.
            self.flush_section(false, true);
            if self.stopped {
                return Err(XhtmlError::TooManyRuns);
            }
            if !self.library.push_image_block(height, at, write) {
                // No room even in a fresh arena: the alt text, rather than
                // nothing.
                let mut text = [0u8; proto::image::token::IMAGE_ALT_MAX_BYTES];
                let len = proto::epub::image_alt_text(Some(alt), &mut text);
                let text = core::str::from_utf8(&text[..len]).unwrap_or("");
                return self.push_block(
                    text,
                    TextRole::Body,
                    proto::text::FontStyle::Italic,
                    TextAlign::Center,
                    true,
                    logical_offset,
                );
            }
        }
        self.note_block_appended();
        self.flush_if_full();
        Ok(())
    }

    fn push_inline_image(
        &mut self,
        image: ContentImage,
        leading_space: bool,
        drop_cap: bool,
        mode: TextMode,
        role: TextRole,
        style: proto::text::FontStyle,
        align: TextAlign,
        logical_offset: u32,
    ) -> Result<(), XhtmlError> {
        if self.stopped {
            return Err(XhtmlError::TooManyRuns);
        }
        if self.dropping_paragraph {
            return Ok(());
        }
        if self.library.type_settings().suppress_images {
            if leading_space && !self.line.is_empty() {
                self.pending_space = true;
            }
            return Ok(());
        }
        let (width, height) = ui::reading::fit_inline_image(
            self.library.page_box(),
            u32::from(image.width),
            u32::from(image.height),
        );
        self.flush_if_full();
        self.block_offset = logical_offset;
        self.block_len = 1;
        self.block_consumed = 0;
        place_inline_image(
            self,
            InlineImageToken {
                slot: image.slot,
                width,
                height,
            },
            leading_space,
            drop_cap || mode != TextMode::Prose,
            role,
            preview_style_for_proto_style(style, role),
            align,
        );
        self.flush_if_full();
        Ok(())
    }
}

/// Puts an inline image on the line: one unbreakable unit of its fitted
/// width, after a space when the source had one and the line is not empty.
/// When it does not fit, the line wraps and the image starts the next; an
/// image is not split, and it fits any line on its own (its fitted width
/// allows for the widest indent). A justified paragraph's window keeps it
/// as a word. A drop cap opens its line in the indent's place. `role`,
/// `style` and `align` are its paragraph's. Out of line, like a word's
/// placement.
#[inline(never)]
fn place_inline_image<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    image: InlineImageToken,
    mut leading_space: bool,
    unindented: bool,
    role: TextRole,
    style: FontStyle,
    align: TextAlign,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let _ = style;
    // As the paragraph's text sets it, so the image joins the text's line.
    let align = ui::reading::effective_align(
        block_align_for(align, "", role),
        sink.library.type_settings(),
    );
    if !sink.line.is_empty() && (sink.line_role != role || sink.line_align != align) {
        flush_styled_preview_line(sink, false);
    }
    if sink.line.is_empty() {
        sink.line_role = role;
        sink.line_align = align;
        sink.line_style = FontStyle::Regular;
        if unindented
            && matches!(role, TextRole::Body)
            && matches!(align, TextAlign::Left | TextAlign::Justify)
        {
            sink.line_unindented = true;
        }
    }
    let page_box = sink.library.page_box();
    let x = page_box.x_for(role);
    let indent = if matches!(role, TextRole::Body)
        && matches!(align, TextAlign::Left | TextAlign::Justify)
    {
        layout::paragraph_indent(sink.library.type_settings().size)
    } else {
        0
    };
    let limit = page_box.right - layout::READER_WRAP_SAFETY;
    let mut token = [0u8; INLINE_IMAGE_TOKEN_BYTES];
    let token = encode_inline_image_token(image, &mut token);
    if role == TextRole::Body && align == TextAlign::Justify {
        // First, as it may take back the lines before it.
        let placement = WindowPlacement {
            role,
            align,
            x,
            indent,
            max_x: page_box.right,
        };
        window_image(sink, token, image, leading_space, placement);
    }
    loop {
        let line_was_empty = sink.line.is_empty();
        let kept_len = sink.line.len();
        let kept_ink = sink.line_ink;
        let space = leading_space && !line_was_empty;
        let appended = (!space || sink.line.push(' ').is_ok()) && sink.line.push_str(token).is_ok();
        if appended {
            if space {
                sink.push_line_ink_str(" ");
            }
            sink.line_ink.push_object(image.width);
            let x_eff = if sink.line_takes_indent() {
                x + indent
            } else {
                x
            };
            if line_was_empty || sink.line_ink_width() + x_eff <= limit {
                sink.line_image_height = sink.line_image_height.max(image.height);
                sink.note_word_placed(token.len(), true, line_was_empty);
                sink.pending_space = false;
                return;
            }
        }
        sink.line.truncate(kept_len);
        sink.line_ink = kept_ink;
        if line_was_empty {
            // Not even an empty line holds its token: nothing to place, and
            // the window holds what was not placed.
            sink.window.clear();
            return;
        }
        wrap_line(sink);
        if sink.dropping_paragraph {
            return;
        }
        leading_space = false;
    }
}

fn preview_style_for_proto_style(style: proto::text::FontStyle, role: TextRole) -> FontStyle {
    match style {
        proto::text::FontStyle::BoldItalic => FontStyle::BoldItalic,
        proto::text::FontStyle::Bold => FontStyle::Bold,
        proto::text::FontStyle::Italic => FontStyle::Italic,
        proto::text::FontStyle::Regular => {
            if matches!(
                role,
                TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3
            ) {
                FontStyle::Bold
            } else {
                FontStyle::Regular
            }
        }
    }
}

fn push_styled_preview_fragment<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    text: &str,
    style: FontStyle,
    role: TextRole,
    align: TextAlign,
    paragraph_end: bool,
    mode: TextMode,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if sink.dropping_paragraph {
        if paragraph_end {
            sink.dropping_paragraph = false;
            sink.paragraph_has_output = false;
            sink.paragraph_preformatted = false;
            sink.pending_space = false;
        }
        return;
    }
    let preformatted = mode == TextMode::Preformatted;
    sink.paragraph_preformatted |= preformatted;
    let mut normalized = String::<MAX_READER_BLOCK_TEXT>::new();
    // A book with images writes image tokens into its lines, so its own
    // text loses the mark a token starts with.
    let drop_object_marks = sink.library.book_has_images();
    let (starts_with_space, ends_with_space) =
        push_normalized_decoded(text, &mut normalized, drop_object_marks, preformatted);
    trim_trailing_space(&mut normalized);
    // An empty run (`</p>` after a style run, or a fragment whose only bytes
    // were dropped control characters) is not a rejected boilerplate paragraph:
    // keep its surrounding space and flush the terminator if this closes the
    // paragraph, without arming `dropping_paragraph` against the runs that
    // follow.
    if normalized.is_empty() {
        sink.pending_space |= starts_with_space || ends_with_space;
        if paragraph_end {
            if !matches!(
                role,
                TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3
            ) {
                sink.commit_pending_toc();
            }
            flush_styled_preview_line(sink, true);
        }
        return;
    }
    let whole_paragraph = !sink.paragraph_has_output && sink.line.is_empty() && paragraph_end;
    if whole_paragraph && !preformatted && !sanitize_preview_block(&mut normalized) {
        sink.paragraph_has_output = false;
        sink.paragraph_preformatted = false;
        sink.pending_space = false;
        flush_styled_preview_line(sink, true);
        return;
    }

    let align = if preformatted {
        align
    } else {
        if whole_paragraph {
            normalize_decorative_separator(&mut normalized);
        }
        block_align_for(
            align,
            if whole_paragraph {
                normalized.as_str()
            } else {
                ""
            },
            role,
        )
    };
    let align = ui::reading::effective_align(align, sink.library.type_settings());
    let page_box = sink.library.page_box();
    let x = page_box.x_for(role);
    let max_x = page_box.right;
    // Book-style first-line indent: a Body paragraph's opening line wraps
    // against a narrower column. Only Left/Justify Body takes it, matching
    // `ui::reading::block_first_line_indent`, so the built line breaks agree
    // with how the page later draws them.
    let indent = if matches!(role, TextRole::Body)
        && matches!(align, TextAlign::Left | TextAlign::Justify)
    {
        layout::paragraph_indent(sink.library.type_settings().size)
    } else {
        0
    };

    if !sink.line.is_empty() && (sink.line_role != role || sink.line_align != align) {
        flush_styled_preview_line(sink, false);
        if sink.dropping_paragraph {
            if paragraph_end {
                sink.dropping_paragraph = false;
                sink.paragraph_has_output = false;
                sink.paragraph_preformatted = false;
            }
            sink.pending_space = false;
            return;
        }
    }
    if sink.line.is_empty() {
        sink.line_role = role;
        sink.line_align = align;
        sink.line_style = FontStyle::Regular;
        if mode != TextMode::Prose
            && matches!(role, TextRole::Body)
            && matches!(align, TextAlign::Left | TextAlign::Justify)
        {
            // Store this line as a drop cap's line. It opens its paragraph
            // and is not indented. A line further in is not indented anyway.
            sink.line_unindented = true;
        }
    }

    // Hyphenation fills justified prose lines; headings, centred and ragged
    // text break only where a word is wider than the whole line.
    let justified_body = matches!(role, TextRole::Body) && align == TextAlign::Justify;
    let mut first_word = true;
    let mut raw_rest = if preformatted { text } else { "" };
    let mut words = normalized.split_ascii_whitespace().peekable();
    while let Some(word) = words.next() {
        let mut raw_piece = if preformatted {
            raw_rest = skip_normalized_spaces(raw_rest, drop_object_marks, true);
            // The previous word's separator estimate misses stripped object marks
            // and other bytes skipped between normalized words.
            sink.block_consumed = (text.len() - raw_rest.len()) as u32;
            raw_rest
        } else {
            ""
        };
        if word.chars().all(|ch| ch == SOFT_HYPHEN) {
            if !first_word || starts_with_space {
                sink.pending_space = true;
            }
            if preformatted {
                let consumed =
                    source_bytes_for_normalized(raw_piece, drop_object_marks, true, word.len());
                raw_rest = raw_piece.get(consumed..).unwrap_or("");
            }
            first_word = false;
            continue;
        }
        let spaced = sink.pending_space || !first_word || starts_with_space;
        // A paragraph's last word is never split: its tail would sit alone
        // on the last line.
        let may_hyphenate = justified_body && !(paragraph_end && words.peek().is_none());
        if justified_body {
            if preformatted && !raw_piece.starts_with(word) {
                if sink.window.repair_pending() {
                    repair_window(sink, End::Window);
                }
                sink.window.clear();
            } else {
                // First, as it may take back the lines before it.
                let space = spaced && (preformatted || !is_leading_punctuation_word(word));
                let placement = WindowPlacement {
                    role,
                    align,
                    x,
                    indent,
                    max_x,
                };
                window_word(sink, word, style, space, may_hyphenate, placement);
            }
        }
        let attach = !preformatted && is_leading_punctuation_word(word) && !sink.line.is_empty();
        let mut leading_space = !sink.line.is_empty() && !attach && spaced;
        let mut piece = word;
        while let Placement::Continue(rest, next_raw) = place_word_piece(
            sink,
            piece,
            WordPlacement {
                style,
                role,
                align,
                leading_space,
                may_hyphenate,
                preformatted,
                raw_piece,
                x,
                indent,
                max_x,
            },
        ) {
            piece = rest;
            raw_piece = next_raw;
            leading_space = false;
        }
        if preformatted {
            let consumed =
                source_bytes_for_normalized(raw_piece, drop_object_marks, true, piece.len());
            raw_rest = raw_piece.get(consumed..).unwrap_or("");
        }
        if sink.dropping_paragraph {
            break;
        }
        first_word = false;
    }
    if sink.dropping_paragraph {
        if paragraph_end {
            sink.dropping_paragraph = false;
            sink.paragraph_has_output = false;
            sink.paragraph_preformatted = false;
        }
        sink.pending_space = false;
        return;
    }

    sink.pending_space |= ends_with_space;
    if paragraph_end {
        flush_styled_preview_line(sink, true);
    }
}

/// Character boundaries measured for one word at a line end; a head never
/// holds more letters than a line does.
const HEAD_WIDTH_SLOTS: usize = 64;

/// Where a word piece went: onto the current line, or (its tail, or the
/// whole piece after a line break) still waiting for the next line.
enum Placement<'w> {
    Done,
    Continue(&'w str, &'w str),
}

#[derive(Clone, Copy)]
struct WordPlacement<'w> {
    style: FontStyle,
    role: TextRole,
    align: TextAlign,
    leading_space: bool,
    may_hyphenate: bool,
    preformatted: bool,
    raw_piece: &'w str,
    x: i16,
    indent: i16,
    max_x: i16,
}

/// Puts `piece` (a word, or the tail of one split at the last line end) on
/// the line. When it does not fit, a line worth hyphenating takes the
/// longest head of it that does; otherwise the line flushes and the piece
/// waits for the next. A piece wider than a whole line breaks wherever it
/// can, and overflows only when it cannot.
#[inline(never)]
fn place_word_piece<
    'w,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    piece: &'w str,
    placement: WordPlacement<'w>,
) -> Placement<'w>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let WordPlacement {
        style,
        role,
        align,
        leading_space,
        may_hyphenate,
        preformatted,
        raw_piece,
        x,
        indent,
        max_x,
    } = placement;
    let kept_len = sink.line.len();
    let kept_ink = sink.line_ink;
    let line_was_empty = sink.line.is_empty();
    let x_eff = if sink.line_takes_indent() {
        x + indent
    } else {
        x
    };
    let limit = max_x - READER_WRAP_SAFETY;
    if append_styled_word(&mut sink.line, piece, style, sink.line_style, leading_space).is_err() {
        // The line's text buffer is full: the piece starts the next line.
        sink.line.truncate(kept_len);
        if line_was_empty {
            if preformatted {
                sink.window.clear();
                if let Some((rest, next_raw)) =
                    split_preformatted_piece(sink, piece, placement, x_eff, limit)
                {
                    return Placement::Continue(rest, next_raw);
                }
            }
            return Placement::Done;
        }
        sink.line_mid_word = continues_unspaced_word(sink.line.as_str(), piece, leading_space);
        flush_styled_preview_line(sink, false);
        if sink.dropping_paragraph {
            return Placement::Done;
        }
        return Placement::Continue(piece, raw_piece);
    }
    let windowed = sink.window.keeps(role, align);
    if windowed {
        push_window_piece(sink, piece, style, leading_space, line_was_empty);
    } else {
        sink.push_line_ink_suffix(kept_len);
    }

    // The line in progress opens a paragraph while no line of it has
    // flushed yet: the previous block still closes a paragraph. Once the
    // first line flushes (as a non-end block) this goes false and the
    // continuation lines wrap at the full width.
    if sink.line_ink_width() + x_eff <= limit {
        let src_len = if preformatted && !raw_piece.starts_with(piece) {
            source_bytes_for_normalized(
                raw_piece,
                sink.library.book_has_images(),
                true,
                piece.len(),
            )
        } else {
            piece.len()
        };
        sink.note_word_placed(src_len, true, line_was_empty);
        sink.line_role = role;
        sink.line_align = align;
        sink.line_style = style;
        sink.pending_space = false;
        return Placement::Done;
    }

    let worth_splitting = line_was_empty
        || may_hyphenate && {
            let kept_width = match kept_ink {
                LineInkCursor::BuiltIn(cursor) => cursor.width(),
                LineInkCursor::Custom(cursor) => cursor.width(),
            };
            let slack = limit - (x_eff + kept_width);
            // The word's own average letter, from the width just measured: a
            // line end with room for under about three of them (two letters
            // and a hyphen) cannot take a head, so it skips the glyph-by-glyph
            // measure and the pattern lookup.
            let piece_width = sink.line_ink_width() - kept_width;
            let average = piece_width / piece.chars().count().max(1) as i16;
            slack >= 3 * average
                && worth_hyphenating(
                    slack,
                    justify_gap_count(&sink.line[..kept_len]),
                    word_space_width(sink.library.type_settings(), style),
                    sink.hyphen_run,
                )
        };
    sink.line.truncate(kept_len);
    sink.line_ink = kept_ink;
    if worth_splitting {
        if let Some((rest, next_raw)) =
            split_word_at_line_end(sink, piece, kept_len, placement, x_eff, limit)
        {
            if sink.dropping_paragraph {
                return Placement::Done;
            }
            return Placement::Continue(rest, next_raw);
        }
    }
    if line_was_empty {
        if preformatted {
            if let Some((rest, next_raw)) =
                split_preformatted_piece(sink, piece, placement, x_eff, limit)
            {
                return Placement::Continue(rest, next_raw);
            }
        }
        // Wider than any line and unbreakable: it overflows, as before.
        let _ = append_styled_word(&mut sink.line, piece, style, sink.line_style, leading_space);
        if windowed {
            push_window_piece(sink, piece, style, leading_space, true);
        } else {
            sink.push_line_ink_suffix(0);
        }
        let src_len = if preformatted && !raw_piece.starts_with(piece) {
            source_bytes_for_normalized(
                raw_piece,
                sink.library.book_has_images(),
                true,
                piece.len(),
            )
        } else {
            piece.len()
        };
        sink.note_word_placed(src_len, true, true);
        sink.line_role = role;
        sink.line_align = align;
        sink.line_style = style;
        sink.pending_space = false;
        return Placement::Done;
    }
    sink.line_mid_word = continues_unspaced_word(sink.line.as_str(), piece, leading_space);
    wrap_line(sink);
    if sink.dropping_paragraph {
        return Placement::Done;
    }
    Placement::Continue(piece, raw_piece)
}

fn continues_unspaced_word(line: &str, piece: &str, leading_space: bool) -> bool {
    !leading_space
        && !line.chars().last().is_some_and(char::is_whitespace)
        && !piece.chars().next().is_some_and(char::is_whitespace)
}

/// Measures a justified word the window keeps, `text` from where it
/// resumes, onto the line in hand after what joins it to the glyph before
/// (none when `line_was_empty`): one measure serves the line and, for a
/// whole word, the window's search.
#[inline(never)]
fn push_window_piece<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    text: &str,
    style: FontStyle,
    space: bool,
    line_was_empty: bool,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if line_was_empty {
        if let Some(piece) = sink.window.current_piece() {
            // The whole word again, moved to a new line.
            sink.line_ink.push_piece(0, &piece, style);
            return;
        }
    }
    let restyle = (style != sink.line_style).then_some(style);
    let (piece, join) = match &mut sink.line_ink {
        LineInkCursor::BuiltIn(cursor) => cursor.push_word(space, restyle, text),
        LineInkCursor::Custom(cursor) => {
            let previous_glyph = cursor.previous;
            let mut measure =
                SinkMeasure::new(sink.root, sink.library, sink.font_metrics, sink.hyphenation);
            let piece = measure.piece(text, style, false);
            let previous = (sink.line_style, previous_glyph);
            let join = match line_was_empty {
                true => 0,
                false => measure.join(previous, space, style, piece.first),
            };
            sink.line_ink.push_piece(join, &piece, style);
            (piece, join)
        }
    };
    let join = match sink.window.piece_joins() {
        // At a line's start the word joins the window's word before it.
        Some(previous) if line_was_empty => {
            let mut measure =
                SinkMeasure::new(sink.root, sink.library, sink.font_metrics, sink.hyphenation);
            measure.join(previous, sink.window.current_space(), style, piece.first)
        }
        _ => join,
    };
    sink.window.keep_measure(text.len(), &piece, join);
}

/// Ends the line with the longest head of `piece` that fits before `limit`
/// (plus its hyphen), flushes it, and returns where the piece resumes.
/// None, with the line as it was, when no break fits.
#[inline(never)]
fn split_word_at_line_end<
    'w,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    piece: &'w str,
    kept_len: usize,
    placement: WordPlacement<'w>,
    x_eff: i16,
    limit: i16,
) -> Option<(&'w str, &'w str)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let kept_ink = sink.line_ink;
    // What `append_styled_word` puts before the word: its space and, when
    // the run changes style, the style marker.
    let mut lead = String::<4>::new();
    if placement.leading_space {
        let _ = lead.push(' ');
    }
    if placement.style != sink.line_style {
        let _ = append_style_marker(&mut lead, placement.style);
    }
    sink.push_line_ink_str(lead.as_str());
    // Fit check (without and with a trailing hyphen) at each character
    // boundary that still fits; measuring `-` against each candidate cursor
    // includes kerning between the head's last glyph and `-`.
    let mut head_fits = heapless::Vec::<(u16, bool, bool), HEAD_WIDTH_SLOTS>::new();
    let mut fits_to = 0;
    let mut encoded = [0u8; 4];
    for (index, ch) in piece.char_indices() {
        let fits_plain = sink.line_ink_width() + x_eff <= limit;
        let fits_hyphen = {
            let head_ink = sink.line_ink;
            sink.push_line_ink_str("-");
            let fits = sink.line_ink_width() + x_eff <= limit;
            sink.line_ink = head_ink;
            fits
        };
        if (!fits_plain && !fits_hyphen) || head_fits.is_full() {
            break;
        }
        let _ = head_fits.push((index as u16, fits_plain, fits_hyphen));
        fits_to = index;
        if ch != SOFT_HYPHEN {
            sink.push_line_ink_str(ch.encode_utf8(&mut encoded));
        }
    }
    sink.line_ink = kept_ink;
    if piece[..fits_to]
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .count()
        < 2
    {
        // Not even a two-letter head fits: nothing to look up.
        return None;
    }
    // Every break the word has, from the window's cache when it can: those
    // whose heads do not fit have no width below.
    let mut breaks = heapless::Vec::<WordBreak, MAX_WORD_BREAKS>::new();
    {
        let mut measure =
            SinkMeasure::new(sink.root, sink.library, sink.font_metrics, sink.hyphenation);
        sink.window.cached_breaks(piece, &mut measure, &mut breaks);
        if breaks.is_full() {
            // Too many to be sure of those that fit.
            measure.breaks_to(piece, fits_to, &mut breaks);
        }
    }
    // The longest break whose head fits; a dash break draws no hyphen.
    let item = breaks.iter().rev().copied().find(|item| {
        head_fits
            .iter()
            .find(|(offset, _, _)| usize::from(*offset) == item.head_end)
            .is_some_and(|(_, fits_plain, fits_hyphen)| {
                if item.hyphen {
                    *fits_hyphen
                } else {
                    *fits_plain
                }
            })
    })?;
    if append_styled_word(
        &mut sink.line,
        &piece[..item.head_end],
        placement.style,
        sink.line_style,
        placement.leading_space,
    )
    .is_err()
        || (item.hyphen && sink.line.push('-').is_err())
    {
        sink.line.truncate(kept_len);
        return None;
    }
    let src_split =
        if placement.preformatted && !placement.raw_piece.starts_with(&piece[..item.tail_start]) {
            source_bytes_for_normalized(
                placement.raw_piece,
                sink.library.book_has_images(),
                true,
                item.tail_start,
            )
        } else {
            item.tail_start
        };
    sink.note_word_placed(src_split, false, kept_len == 0);
    sink.line_role = placement.role;
    sink.line_align = placement.align;
    sink.line_style = placement.style;
    sink.pending_space = false;
    sink.line_hyphenated = item.hyphen;
    sink.line_mid_word = true;
    sink.window.advance_piece(item.tail_start);
    wrap_line(sink);
    Some((
        &piece[item.tail_start..],
        if placement.preformatted {
            placement.raw_piece.get(src_split..).unwrap_or("")
        } else {
            placement.raw_piece
        },
    ))
}

/// Splits an overwide preformatted token on an empty line at the last
/// character boundary that fits inside `limit` and the line buffer.
#[inline(never)]
fn split_preformatted_piece<
    'w,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    piece: &'w str,
    placement: WordPlacement<'w>,
    x_eff: i16,
    limit: i16,
) -> Option<(&'w str, &'w str)>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut scratch = String::<MAX_READER_BLOCK_TEXT>::new();
    if placement.style != sink.line_style {
        append_style_marker(&mut scratch, placement.style).ok()?;
    }
    let kept_ink = sink.line_ink;
    sink.push_line_ink_str(scratch.as_str());
    let mut encoded = [0u8; 4];
    let mut split_at = 0usize;
    for (index, ch) in piece.char_indices() {
        if ch == SOFT_HYPHEN {
            split_at = index + ch.len_utf8();
            continue;
        }
        let ch_str = ch.encode_utf8(&mut encoded);
        if scratch.push_str(ch_str).is_err() {
            break;
        }
        sink.push_line_ink_str(ch_str);
        if index > 0 && sink.line_ink_width() + x_eff > limit {
            break;
        }
        split_at = index + ch.len_utf8();
    }
    sink.line_ink = kept_ink;
    if split_at == 0 || split_at >= piece.len() {
        return None;
    }
    append_styled_word(
        &mut sink.line,
        &piece[..split_at],
        placement.style,
        sink.line_style,
        false,
    )
    .ok()?;
    let src_split = if placement.raw_piece.starts_with(&piece[..split_at]) {
        split_at
    } else {
        source_bytes_for_normalized(
            placement.raw_piece,
            sink.library.book_has_images(),
            true,
            split_at,
        )
    };
    sink.note_word_placed(src_split, false, true);
    sink.line_role = placement.role;
    sink.line_align = placement.align;
    sink.line_style = placement.style;
    sink.pending_space = false;
    sink.line_mid_word = true;
    sink.window.clear();
    wrap_line(sink);
    Some((
        &piece[split_at..],
        placement.raw_piece.get(src_split..).unwrap_or(""),
    ))
}

fn append_styled_word<const N: usize>(
    line: &mut String<N>,
    word: &str,
    style: FontStyle,
    current_style: FontStyle,
    leading_space: bool,
) -> Result<(), ()> {
    if leading_space {
        line.push(' ').map_err(|_| ())?;
    }
    // Emit a style marker only when the run actually changes. Plain prose
    // (the bulk of a book) then carries no markers at all -- ~25-30% more
    // text per section and proportionally fewer chunks against the same
    // 16 KB arena. The draw and measure paths both key off the running
    // font, so a dropped redundant marker is a no-op; and because each line
    // draws from a Regular default and `current_style` is reset to Regular
    // on every flush, a continuation line still re-marks a non-Regular
    // opening word.
    if style != current_style {
        append_style_marker(line, style)?;
    }
    // Soft hyphens only mark where a word may break; the fonts would draw
    // them, so they never reach a stored line.
    for ch in word.chars().filter(|ch| *ch != SOFT_HYPHEN) {
        line.push(ch).map_err(|_| ())?;
    }
    Ok(())
}

fn append_style_marker<const N: usize>(line: &mut String<N>, style: FontStyle) -> Result<(), ()> {
    line.push(layout::STYLE_MARKER).map_err(|_| ())?;
    line.push(layout::style_marker_code(style)).map_err(|_| ())
}

/// Where the window's lines are set: as the word placement sets them.
#[derive(Clone, Copy)]
struct WindowPlacement {
    role: TextRole,
    align: TextAlign,
    x: i16,
    indent: i16,
    max_x: i16,
}

/// Keeps a justified word about to be placed in the window, taking back
/// lines that await repair first. A window starts on an empty line in
/// hand; when it has no room, its paragraph keeps the lines it is given.
#[inline(never)]
fn window_word<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    word: &str,
    style: FontStyle,
    space: bool,
    may_hyphenate: bool,
    placement: WindowPlacement,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !open_window(sink, placement) {
        return;
    }
    let source_offset = sink.block_offset.saturating_add(sink.block_consumed);
    if sink
        .window
        .push_word(word, style, space, may_hyphenate, source_offset)
    {
        return;
    }
    if sink.window.repair_pending() {
        repair_window(sink, End::Window);
        if sink
            .window
            .push_word(word, style, space, may_hyphenate, source_offset)
        {
            return;
        }
    }
    sink.window.clear();
}

/// Keeps an inline image about to be placed in the window, as a word.
#[inline(never)]
fn window_image<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    token: &str,
    image: InlineImageToken,
    space: bool,
    placement: WindowPlacement,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !open_window(sink, placement) {
        return;
    }
    let source_offset = sink.block_offset.saturating_add(sink.block_consumed);
    let (width, height) = (image.width, image.height);
    if sink
        .window
        .push_image(token, width, height, space, source_offset)
    {
        return;
    }
    if sink.window.repair_pending() {
        repair_window(sink, End::Window);
        if sink
            .window
            .push_image(token, width, height, space, source_offset)
        {
            return;
        }
    }
    sink.window.clear();
}

/// Readies the window for a piece about to be placed: repairs the lines
/// that await it once enough follow, and begins a window on an empty line
/// in hand. False when the window does not keep this line.
fn open_window<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    placement: WindowPlacement,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if sink.window.repair_due() {
        repair_window(sink, End::Window);
    }
    if sink.window.keeps(placement.role, placement.align) {
        return true;
    }
    if !sink.line.is_empty() {
        sink.window.clear();
        return false;
    }
    sink.window.begin(
        placement.role,
        placement.align,
        placement.x,
        placement.max_x,
        placement.indent,
    );
    sink.window.active()
}

/// Stores the line in hand where the word placement wrapped it, noting it
/// in the window with whether it wants repair.
#[inline(never)]
fn wrap_line<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if !sink.window.active() {
        push_line_in_hand(sink, false);
        return;
    }
    let bad = line_wants_repair(sink);
    let run_before = sink.hyphen_run;
    let unindented = sink.line_unindented;
    if push_line_in_hand(sink, false) {
        let block = sink.library.block_count() - 1;
        sink.window.note_line(block, run_before, bad, unindented);
        sink.window.trim();
    } else {
        sink.window.clear();
    }
}

/// Whether the line in hand, about to be stored, wants repair: the page
/// leaves it ragged (its gaps would open past two spaces, or it falls
/// short of two thirds of the measure), or it is a third hyphenated line
/// in a row.
fn line_wants_repair<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if sink.line_hyphenated && sink.hyphen_run >= MAX_HYPHEN_RUN {
        return true;
    }
    let (left, right) = sink.window.edges();
    let x = left
        + if sink.line_takes_indent() {
            sink.window.indent()
        } else {
            0
        };
    let width = sink.line_ink_width();
    if x + width >= right - READER_WRAP_SAFETY {
        // Full, or a word too wide to fit: nothing to repair.
        return false;
    }
    let gaps = justify_gap_count(sink.line.as_str());
    if sink.line_image_height > 0 {
        return justify_inline_extra(x, width, right, gaps).is_none();
    }
    let opening = layout::opening_line_style(sink.line.as_str());
    let space = {
        let mut measure =
            SinkMeasure::new(sink.root, sink.library, sink.font_metrics, sink.hyphenation);
        sink.window.space(&mut measure, opening)
    };
    justify_extra(x, width, right, gaps, space).is_none()
}

/// Takes back the stored lines from a few before the first that wants
/// repair, with the line in hand, and breaks their words again: all the
/// lines but the last are stored, and the last stays in hand (to go on
/// filling when `end` is `End::Window`).
#[inline(never)]
fn repair_window<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    end: End,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(root) = sink.window.take_back() else {
        return;
    };
    let root_anchor_offset = sink
        .library
        .block_offset(root.block)
        .unwrap_or(sink.line_offset);
    sink.library.truncate_lines(root.block);
    let (cursor, overflowed) = layout::rebuild_page_index(sink.library);
    sink.page_cursor = cursor;
    sink.page_overflowed = overflowed;
    sink.line_offset = root_anchor_offset;

    sink.hyphen_run = root.run_before;
    sink.line_unindented = root.unindented;
    sink.line.clear();
    sink.reset_line_ink();
    sink.line_style = FontStyle::Regular;
    sink.line_image_height = 0;
    sink.line_hyphenated = false;

    // Its first line opens a paragraph while no line of it is stored.
    let first_indent = if sink.line_takes_indent() {
        sink.window.indent()
    } else {
        0
    };
    let lines = {
        let mut measure =
            SinkMeasure::new(sink.root, sink.library, sink.font_metrics, sink.hyphenation)
                .repairing();
        sink.window.measure(&mut measure);
        sink.window.search(&mut measure, first_indent, end)
    };
    let mut node = 0;
    for index in 0..lines {
        let (span, to) = sink.window.line_from(node);
        node = to;
        sink.line_offset = sink
            .window
            .word_source_offset(span.first)
            .saturating_add(span.from as u32);
        set_window_line(sink, span);
        sink.window.set_hand_start((span.first, span.from));
        if index + 1 == lines {
            break;
        }
        let run_before = sink.hyphen_run;
        let unindented = sink.line_unindented;
        if push_line_in_hand(sink, false) {
            let block = sink.library.block_count() - 1;
            sink.window.note_line(block, run_before, false, unindented);
        }
    }
    if end == End::Window {
        remeasure_line_in_hand(sink);
    }
    sink.window.settle();
}

/// Builds the window's line `span` in hand, as the word placement would
/// have: a space where the source has one, a style marker where the run
/// changes style, soft hyphens dropped, image tokens, and a hyphen after a
/// broken head.
#[inline(never)]
fn set_window_line<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    span: Span,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    sink.line_role = sink.window.role;
    sink.line_align = sink.window.align;
    for index in span.first..=span.last {
        let word = sink.window.word(index);
        let text = sink.window.text(&word);
        let from = if index == span.first { span.from } else { 0 };
        let (to, hyphen) = match span.head {
            Some((head_end, hyphen)) if index == span.last => (head_end, hyphen),
            _ => (text.len(), false),
        };
        let lead = !sink.line.is_empty() && word.space && from == 0;
        if word.image {
            if (!lead || sink.line.push(' ').is_ok()) && sink.line.push_str(text).is_ok() {
                sink.line_image_height = sink.line_image_height.max(word.image_height());
            }
            continue;
        }
        let _ = append_styled_word(
            &mut sink.line,
            &text[from..to],
            word.style,
            sink.line_style,
            lead,
        );
        sink.line_style = word.style;
        if hyphen {
            let _ = sink.line.push('-');
        }
    }
    sink.line_hyphenated = matches!(span.head, Some((_, true)));
    sink.pending_space = false;
}

/// Measures the line in hand again, for word placement to go on filling
/// it after a repair left it there: its text, and each inline image as an
/// object of its width.
#[inline(never)]
fn remeasure_line_in_hand<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    sink.reset_line_ink();
    let mut measure =
        SinkMeasure::new(sink.root, sink.library, sink.font_metrics, sink.hyphenation);
    for piece in inline_pieces(sink.line.as_str()) {
        match piece {
            InlinePiece::Text(run) => measure.push(&mut sink.line_ink, run),
            InlinePiece::Image(image) => sink.line_ink.push_object(image.width),
        }
    }
}

/// Measures and looks up for the window as the line builder does: a
/// built-in face through its glyph and kerning tables, or the SD font
/// through its metric cache (which never kerns).
struct SinkMeasure<
    'm,
    'r,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
> where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    root: &'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    library: &'m mut ReaderStore,
    metrics: &'m mut MetricCache,
    settings: TypeSettings,
    hyphenation: Hyphenation,
    custom: bool,
    /// An SD font's space advance by style, once measured, and the glyph
    /// drawn for it, which the word after kerns against.
    space_advances: [i32; 4],
    space_glyphs: [u16; 4],
    /// Its pieces count as the window's own measuring (a repair's), not
    /// the builder's (which measures every word it places).
    repairing: bool,
}

impl<'m, 'r, D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize>
    SinkMeasure<'m, 'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn new(
        root: &'r Directory<'r, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
        library: &'m mut ReaderStore,
        metrics: &'m mut MetricCache,
        hyphenation: Hyphenation,
    ) -> Self {
        let settings = library.type_settings();
        let custom = measures_in_sd_face(library);
        Self {
            root,
            library,
            metrics,
            settings,
            hyphenation,
            custom,
            space_advances: [0; 4],
            space_glyphs: [b' ' as u16; 4],
            repairing: false,
        }
    }

    /// The kerning between two drawn glyphs of the SD face `style` is set
    /// in. Marks `kerning_degraded` on the store when a nonresident table
    /// cannot be opened or read.
    fn kerning(&mut self, style: FontStyle, left: u16, right: u16) -> i32 {
        match crate::custom_font::kerning(
            self.root,
            self.library,
            &mut *self.metrics,
            self.settings.size,
            self.settings.weight,
            style,
            left,
            right,
        ) {
            Some(adjust) => adjust,
            None => {
                self.library.set_kerning_degraded(true);
                0
            }
        }
    }

    /// One for a repair, whose pieces the bench counts.
    fn repairing(mut self) -> Self {
        self.repairing = true;
        self
    }

    /// Pushes `text` into a line's running measure, as the builder
    /// measures the line in hand.
    fn push(&mut self, ink: &mut LineInkCursor, text: &str) {
        match ink {
            LineInkCursor::BuiltIn(cursor) => cursor.push_str(text),
            LineInkCursor::Custom(cursor) => {
                if !cursor.push_str(self.root, self.library, &mut *self.metrics, text) {
                    self.library.set_kerning_degraded(true);
                }
            }
        }
    }

    /// Where `word` may break with a head of at most `max_head` bytes.
    fn breaks_to(
        &mut self,
        word: &str,
        max_head: usize,
        out: &mut heapless::Vec<WordBreak, MAX_WORD_BREAKS>,
    ) {
        word_breaks(word, self.hyphenation, max_head, out);
    }
}

impl<D, T, const MAX_DIRS: usize, const MAX_FILES: usize, const MAX_VOLUMES: usize> Measure
    for SinkMeasure<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn piece(&mut self, text: &str, style: FontStyle, hyphen: bool) -> InkPiece {
        let mut piece = InkPiece::default();
        if self.custom {
            // The word's glyphs kern against each other across its soft
            // hyphens and into its hyphen, as `InkPiece::push_char` kerns
            // them in a built-in face.
            let mut previous = None;
            for run in text.split(SOFT_HYPHEN).chain(hyphen.then_some("-")) {
                if !crate::custom_font::for_each_metric(
                    self.root,
                    self.library,
                    &mut *self.metrics,
                    self.settings.size,
                    self.settings.weight,
                    style,
                    run,
                    &mut previous,
                    |_, glyph| {
                        match glyph.metric {
                            Some(metric) => {
                                piece.advance_fp += glyph.kern_fp;
                                piece.push_metric(&metric);
                            }
                            None => piece.push_fallback(),
                        }
                        piece.first.get_or_insert(glyph.drawn);
                        piece.last = Some(glyph.drawn);
                    },
                ) {
                    self.library.set_kerning_degraded(true);
                }
            }
        } else {
            let font = body_font(self.settings, style);
            let chars = text.chars().filter(|ch| *ch != SOFT_HYPHEN);
            for ch in chars.chain(hyphen.then_some('-')) {
                piece.push_char(font, ch);
            }
        }
        piece
    }

    fn join(
        &mut self,
        (previous_style, previous): (FontStyle, Option<u16>),
        space: bool,
        style: FontStyle,
        first: Option<u16>,
    ) -> i32 {
        if !self.custom {
            return InkPiece::join_fp(self.settings, previous_style, previous, space, style, first);
        }
        // Join the way `InkPiece::join_fp` does in a built-in face. Add the
        // space in the style before it, kerned against the glyph before,
        // then the kerning into the piece when no style marker intervenes.
        let mut join = 0;
        let mut left = previous;
        if space {
            let index =
                usize::from(display::font::style_marker_code(previous_style) as u8 - b'0') & 3;
            if self.space_advances[index] == 0 {
                let gap = self.piece(" ", previous_style, false);
                self.space_advances[index] = gap.advance_fp.max(1);
                self.space_glyphs[index] = gap.last.unwrap_or(b' ' as u16);
            }
            let gap_glyph = self.space_glyphs[index];
            if let Some(left) = left {
                join += self.kerning(previous_style, left, gap_glyph);
            }
            join += self.space_advances[index];
            left = Some(gap_glyph);
        }
        if style == previous_style {
            if let (Some(left), Some(right)) = (left, first) {
                join += self.kerning(previous_style, left, right);
            }
        }
        join
    }

    fn space(&mut self, style: FontStyle) -> i16 {
        if !self.custom {
            return word_space_width(self.settings, style);
        }
        // As the SD font's justified drawing takes it.
        let width = |piece: InkPiece| {
            piece
                .right(piece.advance_fp)
                .max(fixed_ceil(piece.advance_fp))
        };
        let wide = self.piece(" x", style, false);
        let narrow = self.piece("x", style, false);
        width(wide).saturating_sub(width(narrow))
    }

    fn breaks(&mut self, word: &str, out: &mut heapless::Vec<WordBreak, MAX_WORD_BREAKS>) {
        self.breaks_to(word, word.len(), out);
    }
}

/// Stores the line in hand (or, when it is empty, marks the paragraph's
/// end on the last block stored); true when it stored a line.
#[inline(never)]
fn push_line_in_hand<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    paragraph_end: bool,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if sink.line.is_empty() {
        if paragraph_end {
            sink.hyphen_run = 0;
            sink.paragraph_has_output = false;
            sink.paragraph_preformatted = false;
            let count = sink.library.block_count();
            let changed = count > 0 && !sink.library.block_paragraph_end[count - 1];
            sink.library.mark_last_block_paragraph_end();
            if changed {
                // The mark grew the last block after it was placed and
                // may have made it a widow, so place that block again.
                sink.note_last_block_grew(count - 1);
            }
        }
        return false;
    }

    if !sink.paragraph_has_output && !sink.paragraph_preformatted && sink.line_image_height == 0 {
        let mut drop = false;
        let mut decorative = false;
        {
            let mut plain = String::<160>::new();
            push_plain_styled_text(sink.line.as_str(), &mut plain);
            trim_trailing_space(&mut plain);
            trim_leading_space(&mut plain);
            if paragraph_end {
                let is_decor = is_decorative_separator(plain.as_str())
                    || decorative_prefix_rest(plain.as_str()).is_some_and(|rest| rest.is_empty());
                if !sanitize_preview_block(&mut plain) {
                    drop = true;
                } else {
                    decorative = is_decor;
                }
            } else if !plain.is_empty() && line_is_boilerplate_prefix(plain.as_str()) {
                sink.dropping_paragraph = true;
                drop = true;
            }
        }
        if drop {
            sink.line.clear();
            sink.reset_line_ink();
            sink.line_style = FontStyle::Regular;
            sink.pending_space = false;
            sink.line_unindented = false;
            sink.line_hyphenated = false;
            sink.line_mid_word = false;
            sink.line_image_height = 0;
            sink.hyphen_run = 0;
            sink.paragraph_has_output = false;
            if paragraph_end {
                sink.paragraph_preformatted = false;
            }
            return false;
        }
        if decorative {
            sink.line.clear();
            let _ = sink.line.push_str("* * *");
            sink.line_align =
                ui::reading::effective_align(TextAlign::Center, sink.library.type_settings());
        }
    }

    let line = core::mem::take(&mut sink.line);
    let role = sink.line_role;
    let align = sink.line_align;
    let style = layout::opening_line_style(line.as_str());
    // Asked before the push, which may flush the block it asks about.
    let flush_left = matches!(role, TextRole::Body)
        && matches!(align, TextAlign::Left | TextAlign::Justify)
        && sink.follows_indent_suppressor();
    sink.note_generated_toc_line(line.as_str(), role);
    let mut appended_from = sink.library.block_count();
    let mut pushed = sink.library.push_line_block(
        line.as_str(),
        style,
        role,
        align,
        paragraph_end,
        proto::anchor::ContentAnchor::at(sink.spine_index, sink.line_offset),
    );
    if !pushed {
        // The section arena (text bytes or the block table) just filled.
        // Flush what we have to a section file and retry the line into a
        // fresh arena, so a long chapter chunks and continues instead of
        // losing its tail. (At the book-wide section ceiling flush_section
        // refuses and sets book_partial; the line is then genuinely
        // dropped, which is the separate whole-book limit.)
        sink.flush_section(false, true);
        appended_from = sink.library.block_count();
        pushed = sink.library.push_line_block(
            line.as_str(),
            style,
            role,
            align,
            paragraph_end,
            proto::anchor::ContentAnchor::at(sink.spine_index, sink.line_offset),
        );
    }
    let appended = pushed && sink.library.block_count() > appended_from;
    if appended {
        // The line's images mark the record before the page cursor
        // measures it: a line holding images is taller.
        if sink.line_image_height > 0 {
            sink.library
                .mark_last_block_inline_images(sink.line_image_height);
        }
        // push_line_block can also no-op (empty trim, full block table), so
        // only an actual append advances the page cursor.
        sink.note_block_appended();
    }
    if sink.line_unindented || flush_left {
        // Only a line that was stored: after a push that stored nothing the
        // last block is an earlier line.
        if appended {
            sink.library.mark_last_block_unindented();
        }
        sink.line_unindented = false;
    }
    sink.hyphen_run = if sink.line_hyphenated && !paragraph_end {
        sink.hyphen_run.saturating_add(1)
    } else {
        0
    };
    sink.line_hyphenated = false;
    sink.line_mid_word = false;
    sink.reset_line_ink();
    sink.line_style = FontStyle::Regular;
    sink.pending_space = false;
    sink.line_image_height = 0;
    sink.paragraph_has_output = !paragraph_end;
    if paragraph_end {
        sink.paragraph_preformatted = false;
    }
    pushed
}

/// Stores what is in hand as its paragraph ends, or as something else ends
/// its lines: the window's lines first, repaired when one awaits it, then
/// the line in hand. The window keeps nothing past it.
fn flush_styled_preview_line<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    sink: &mut LibraryBlockSink<'_, '_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    paragraph_end: bool,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if sink.window.repair_pending() {
        repair_window(
            sink,
            End::Final {
                paragraph: paragraph_end,
            },
        );
    }
    sink.window.clear();
    push_line_in_hand(sink, paragraph_end);
}

fn heading_toc_level(role: TextRole) -> u8 {
    match role {
        TextRole::Heading1 => 1,
        TextRole::Heading2 => 2,
        TextRole::Heading3 => 3,
        TextRole::Body | TextRole::BlockQuote => 1,
    }
}

/// A stored line's text as a generated chapter title: style markers and
/// inline image tokens dropped, without the doubled space an image leaves.
fn push_plain_styled_text<const N: usize>(styled: &str, out: &mut String<N>) {
    for piece in inline_pieces(styled) {
        let InlinePiece::Text(run) = piece else {
            continue;
        };
        let mut skip_style_code = false;
        for ch in run.chars() {
            if skip_style_code {
                skip_style_code = false;
                continue;
            }
            if ch == layout::STYLE_MARKER {
                skip_style_code = true;
                continue;
            }
            if ch == ' ' && (out.is_empty() || out.ends_with(' ')) {
                continue;
            }
            let _ = out.push(ch);
        }
    }
}

fn is_leading_punctuation_word(word: &str) -> bool {
    word.chars()
        .next()
        .map(|ch| {
            matches!(
                ch,
                ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\u{2019}' | '\u{201D}'
            )
        })
        .unwrap_or(false)
}

fn block_align_for(run_align: TextAlign, block: &str, role: TextRole) -> TextAlign {
    if run_align == TextAlign::Center
        || matches!(
            role,
            TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3
        )
        || is_decorative_separator(block)
    {
        TextAlign::Center
    } else {
        run_align
    }
}

fn normalize_decorative_separator<const N: usize>(block: &mut String<N>) {
    if !is_decorative_separator(block.as_str()) {
        return;
    }
    block.clear();
    let _ = block.push_str("* * *");
}

fn is_decorative_separator(text: &str) -> bool {
    let mut saw_mark = false;
    let mut mark_count = 0u8;
    for ch in text.chars() {
        if ch == '*' {
            saw_mark = true;
            mark_count = mark_count.saturating_add(1);
            continue;
        }
        if ch.is_whitespace() {
            continue;
        }
        return false;
    }
    saw_mark && mark_count >= 3
}

/// Collapse ASCII whitespace and drop control and invisible format characters.
/// Entities were already decoded by the XHTML parser; decoding again here
/// turned literal text such as `&lt;` (from `&amp;lt;`) into markup characters.
fn skip_normalized_spaces(raw: &str, drop_object_marks: bool, preformatted: bool) -> &str {
    for (idx, raw_ch) in raw.char_indices() {
        let ch = if raw_ch == '\u{3000}' {
            if preformatted {
                '\u{00A0}'
            } else {
                ' '
            }
        } else {
            raw_ch
        };
        if (drop_object_marks && ch == proto::image::token::IMAGE_TOKEN_MARK)
            || ch.is_ascii_whitespace()
            || ((ch.is_ascii_control() || proto::text::is_invisible_format_char(ch))
                && ch != SOFT_HYPHEN)
        {
            continue;
        }
        return &raw[idx..];
    }
    ""
}

fn source_bytes_for_normalized(
    raw: &str,
    drop_object_marks: bool,
    preformatted: bool,
    norm_len: usize,
) -> usize {
    if norm_len == 0 {
        return 0;
    }
    let mut emitted = 0usize;
    for (idx, raw_ch) in raw.char_indices() {
        let ch = if raw_ch == '\u{3000}' {
            if preformatted {
                '\u{00A0}'
            } else {
                ' '
            }
        } else {
            raw_ch
        };
        if drop_object_marks && ch == proto::image::token::IMAGE_TOKEN_MARK {
            continue;
        }
        if ch.is_ascii_whitespace() {
            return idx;
        }
        if ch == SOFT_HYPHEN {
            emitted += ch.len_utf8();
        } else if ch.is_ascii_control() || proto::text::is_invisible_format_char(ch) {
            continue;
        } else if ch as u32 <= u16::MAX as u32 {
            emitted += ch.len_utf8();
        } else {
            emitted += 1;
        }
        if emitted >= norm_len {
            return idx + raw_ch.len_utf8();
        }
    }
    raw.len()
}

fn push_normalized_decoded<const N: usize>(
    text: &str,
    out: &mut String<N>,
    drop_object_marks: bool,
    preformatted: bool,
) -> (bool, bool) {
    let mut previous_space = true;
    let mut starts_with_space = false;
    let mut ends_with_space = false;
    for raw_ch in text.chars() {
        let ch = if raw_ch == '\u{3000}' {
            if preformatted {
                '\u{00A0}'
            } else {
                ' '
            }
        } else {
            raw_ch
        };
        if drop_object_marks && ch == proto::image::token::IMAGE_TOKEN_MARK {
            continue;
        }
        if ch.is_ascii_whitespace() {
            if out.is_empty() {
                starts_with_space = true;
            }
            if !previous_space && out.push(' ').is_err() {
                break;
            }
            previous_space = true;
            ends_with_space = true;
        } else if ch == SOFT_HYPHEN {
            // Kept inside words as a break hint; stripped when stored.
            if out.push(ch).is_err() {
                break;
            }
        } else if ch.is_ascii_control() || proto::text::is_invisible_format_char(ch) {
            // Not text, and ESC is the cached line's own style marker
            // (`STYLE_MARKER` plus a digit). One left in book text would be
            // read back as a style switch, or swallow the character after
            // it when drawn while the word-at-a-time measure did not. Drop
            // it without touching the spacing around it.
        } else if push_normalized_char(ch, out).is_err() {
            break;
        } else {
            previous_space = false;
            ends_with_space = false;
        }
    }
    (starts_with_space, ends_with_space)
}

const SOFT_HYPHEN: char = '\u{00AD}';

fn push_normalized_char<const N: usize>(ch: char, out: &mut String<N>) -> Result<(), ()> {
    match ch {
        ch if ch as u32 <= u16::MAX as u32 => out.push(ch).map_err(|_| ()),
        _ => out.push('?').map_err(|_| ()),
    }
}

fn is_epub_boilerplate_prefix(text: &str) -> bool {
    let lower = LowerAscii::<128>::new(text);
    lower.starts_with(": ")
        || lower.starts_with("most recently updated")
        || lower.starts_with("other information")
        || lower.starts_with("other formats")
        || lower.starts_with("credits")
        || lower.starts_with("produced by")
        || lower.starts_with("transcribed from")
        || lower.starts_with("project gutenberg")
        || lower.starts_with("the project gutenberg")
}

fn is_epub_titlepage_label(text: &str) -> bool {
    let lower = LowerAscii::<128>::new(text);
    lower.eq("title")
        || lower.eq("author")
        || lower.eq("creator")
        || lower.eq("language")
        || lower.eq("english")
        || lower.eq("english:")
        || lower.eq("release date")
        || lower.eq("original publication")
        || is_epub_boilerplate_prefix(text)
}

fn line_is_boilerplate_prefix(text: &str) -> bool {
    is_epub_boilerplate_prefix(text)
        || contains_gutenberg_metadata(text)
        || decorative_prefix_rest(text).is_some_and(|rest| {
            !rest.is_empty()
                && (is_epub_boilerplate_prefix(rest) || contains_gutenberg_metadata(rest))
        })
}

fn sanitize_preview_block<const N: usize>(block: &mut String<N>) -> bool {
    trim_trailing_space(block);
    trim_leading_space(block);
    if block.is_empty() {
        return false;
    }
    if is_epub_titlepage_label(block) || contains_gutenberg_metadata(block.as_str()) {
        return false;
    }
    if is_decorative_separator(block.as_str()) {
        normalize_decorative_separator(block);
        return true;
    }
    if let Some(rest) = decorative_prefix_rest(block.as_str()) {
        if rest.is_empty() {
            normalize_decorative_separator(block);
            return true;
        }
        if is_epub_titlepage_label(rest) || contains_gutenberg_metadata(rest) {
            return false;
        }
    }
    true
}

fn decorative_prefix_rest(text: &str) -> Option<&str> {
    let mut mark_count = 0u8;
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        if ch == '*' {
            mark_count = mark_count.saturating_add(1);
            end = index + ch.len_utf8();
            continue;
        }
        if ch.is_whitespace() {
            end = index + ch.len_utf8();
            continue;
        }
        break;
    }
    if mark_count >= 3 {
        Some(text[end..].trim())
    } else {
        None
    }
}

fn contains_gutenberg_metadata(text: &str) -> bool {
    let lower = LowerAscii::<160>::new(text);
    lower.contains("most recently updated")
        || lower.starts_with("project gutenberg ebook")
        || lower.starts_with("the project gutenberg ebook")
        || lower.contains("start of the project gutenberg")
        || lower.contains("end of the project gutenberg")
        || lower.contains("other information and formats")
        || lower.contains("this ebook is for the use of anyone")
        || lower.contains("project gutenberg license")
        || lower.eq("www.gutenberg.org")
        || lower.contains("laws of the country where you are located")
}

fn trim_trailing_space<const N: usize>(text: &mut String<N>) {
    while text.as_str().as_bytes().last().copied() == Some(b' ') {
        text.pop();
    }
}

fn trim_leading_space<const N: usize>(text: &mut String<N>) {
    let trim_len = text
        .as_str()
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_whitespace())
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    if trim_len == 0 {
        return;
    }
    let mut trimmed = String::<N>::new();
    let _ = trimmed.push_str(&text.as_str()[trim_len..]);
    *text = trimmed;
}

struct LowerAscii<const N: usize> {
    text: String<N>,
}

impl<const N: usize> LowerAscii<N> {
    fn new(input: &str) -> Self {
        let mut text = String::new();
        for byte in input.bytes() {
            if text.push((byte as char).to_ascii_lowercase()).is_err() {
                break;
            }
        }
        Self { text }
    }

    fn eq(&self, other: &str) -> bool {
        self.text.as_str() == other
    }

    fn starts_with(&self, other: &str) -> bool {
        self.text.as_str().starts_with(other)
    }

    fn ends_with(&self, other: &str) -> bool {
        self.text.as_str().ends_with(other)
    }

    fn contains(&self, other: &str) -> bool {
        self.text.as_str().contains(other)
    }

    fn word_eq(&self, other: &str) -> bool {
        self.text
            .as_str()
            .split_ascii_whitespace()
            .any(|word| word == other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use display::font::StyledChars;

    fn index_in(spine: &[&str], href: &str) -> Option<usize> {
        spine_index_for_href(spine.iter().copied(), "", href)
    }

    fn index_from(spine: &[&str], base_href: &str, href: &str) -> Option<usize> {
        spine_index_for_href(spine.iter().copied(), base_href, href)
    }

    /// A ZIP error met while reading the package tells the reader the same
    /// thing as the ZIP error met directly. A card read refused inside the
    /// OPF still maps to a card fault, not a damaged book.
    #[test]
    fn a_zip_error_inside_the_package_reads_as_the_zip_error() {
        use proto::epub::{EpubError, ZipError};
        for zip in [
            ZipError::Io,
            ZipError::BadCentralDirectory,
            ZipError::UnsupportedCompression,
            ZipError::OutputTooSmall,
        ] {
            assert_eq!(
                fault_for(ReaderCacheError::Epub(EpubError::Zip(zip))),
                fault_for(ReaderCacheError::Zip(zip)),
                "{zip:?}"
            );
        }
        assert_eq!(
            fault_for(ReaderCacheError::Epub(EpubError::Zip(ZipError::Io))),
            ReaderFault::Card
        );
    }

    /// Bare numbered files: `11.xhtml` ends in `1.xhtml`, and is not it.
    #[test]
    fn a_numbered_file_matches_itself_not_a_shorter_suffix() {
        let spine = [
            "1.xhtml", "2.xhtml", "3.xhtml", "4.xhtml", "5.xhtml", "6.xhtml", "7.xhtml", "8.xhtml",
            "9.xhtml", "10.xhtml", "11.xhtml", "12.xhtml",
        ];
        assert_eq!(index_in(&spine, "11.xhtml"), Some(10));
        assert_eq!(index_in(&spine, "12.xhtml#start"), Some(11));
        assert_eq!(index_in(&spine, "1.xhtml"), Some(0));
    }

    /// The same file name in two folders: the href that spells one out gets it.
    #[test]
    fn a_full_path_beats_a_file_name_in_another_folder() {
        let spine = ["a/ch1.xhtml", "b/ch1.xhtml"];
        assert_eq!(index_in(&spine, "b/ch1.xhtml"), Some(1));
        assert_eq!(index_in(&spine, "a/ch1.xhtml"), Some(0));
    }

    /// Links in a navigation document in a subfolder resolve against that
    /// document before matching spine paths, so `chapter.xhtml` from
    /// `nav/nav.xhtml` targets `nav/chapter.xhtml` while `../chapter.xhtml`
    /// targets the OPF-root `chapter.xhtml`, regardless of spine order.
    #[test]
    fn nav_in_subfolder_resolves_against_its_own_directory_first() {
        let nav_first = ["nav/chapter.xhtml", "chapter.xhtml"];
        assert_eq!(
            index_from(&nav_first, "nav/nav.xhtml", "chapter.xhtml"),
            Some(0)
        );
        assert_eq!(
            index_from(&nav_first, "nav/nav.xhtml", "../chapter.xhtml"),
            Some(1)
        );
        assert_eq!(index_from(&nav_first, "", "chapter.xhtml"), Some(1));

        let root_first = ["chapter.xhtml", "nav/chapter.xhtml"];
        assert_eq!(
            index_from(&root_first, "nav/nav.xhtml", "chapter.xhtml#s1"),
            Some(1)
        );
        assert_eq!(
            index_from(&root_first, "nav/nav.xhtml", "../chapter.xhtml#s1"),
            Some(0)
        );
    }

    /// A detour that only passes the cap before its `..` cancels it still
    /// resolves to the chapter beside the TOC, not a same-named one at the
    /// root found by file name.
    #[test]
    fn a_detour_past_the_cap_resolves_once_its_dot_dot_cancels() {
        let chapter = "chapter.xhtml";
        let mut dir = String::<MAX_ENTRY_NAME_BYTES>::new();
        while dir.len() + 1 + chapter.len() < MAX_ENTRY_NAME_BYTES {
            dir.push('d').unwrap();
        }
        let mut nested = dir.clone();
        nested.push('/').unwrap();
        nested.push_str(chapter).unwrap();
        assert_eq!(nested.len(), MAX_ENTRY_NAME_BYTES);
        let mut nav = dir.clone();
        nav.push_str("/nav.xhtml").unwrap();

        let spine = [chapter, nested.as_str()];
        assert_eq!(
            index_from(&spine, &nav, "temporary-folder/../chapter.xhtml"),
            Some(1)
        );
        assert_eq!(index_from(&spine, &nav, "../chapter.xhtml"), Some(0));
    }

    /// The looser rules still find what only they can: a TOC beside the text
    /// naming files by name alone, one in another folder reaching back with
    /// `..`, and a lone file name from anywhere.
    #[test]
    fn the_looser_rules_still_resolve_relative_hrefs() {
        let spine = ["Text/cover.xhtml", "Text/ch1.xhtml", "Text/ch2.xhtml"];
        assert_eq!(index_in(&spine, "ch2.xhtml"), Some(2));
        assert_eq!(index_in(&spine, "../Text/ch1.xhtml#p3"), Some(1));
        assert_eq!(index_in(&spine, "elsewhere/ch2.xhtml"), Some(2));
        assert_eq!(index_in(&spine, "missing.xhtml"), None);
        assert_eq!(index_from(&spine, "nav/nav.xhtml", "#frag"), None);
    }

    #[test]
    fn generated_titles_drop_inline_image_tokens() {
        let mut token = [0u8; INLINE_IMAGE_TOKEN_BYTES];
        let token = encode_inline_image_token(
            InlineImageToken {
                slot: 3,
                width: 40,
                height: 40,
            },
            &mut token,
        );
        let joined = |parts: &[&str]| {
            let mut line = String::<64>::new();
            for part in parts {
                let _ = line.push_str(part);
            }
            line
        };
        for (line, title) in [
            (joined(&[token, " Chapter One"]), "Chapter One"),
            (joined(&["Chapter ", token, " One"]), "Chapter One"),
            (joined(&["Chapter One ", token]), "Chapter One "),
            (joined(&["\u{1b}2Bold\u{1b}0 plain"]), "Bold plain"),
        ] {
            let mut out = String::<64>::new();
            push_plain_styled_text(&line, &mut out);
            assert_eq!(out.as_str(), title, "{line:?}");
        }
    }

    fn normalized(text: &str) -> String<128> {
        let mut out = String::new();
        push_normalized_decoded(text, &mut out, false, false);
        out
    }

    /// Book text is the only thing the cached line format cannot trust: the
    /// builder writes its own style changes as ESC plus a digit, so an ESC
    /// that came from the book would be read back as one of them.
    #[test]
    fn book_text_cannot_carry_a_style_marker() {
        // A word ending in ESC, an ESC before a style digit, the same two
        // after XHTML entity decoding, and the other ASCII controls, none of
        // them text.
        let out = normalized("end\u{1b} of \u{1b}1forged \u{1b}2bold \u{1b}x a\u{0}\u{7}\u{7f}b");
        assert!(!out.contains(layout::STYLE_MARKER), "{out:?}");
        assert_eq!(out.as_str(), "end of 1forged 2bold x ab");
        // A dropped control between spaces leaves one space, not two.
        assert_eq!(normalized("a \u{1b} b").as_str(), "a b");
        // Controls and invisible format chars at fragment boundaries do not
        // hide adjacent inter-run spaces or turn a control-only run into a
        // non-empty block.
        let mut out = String::<32>::new();
        assert_eq!(
            push_normalized_decoded("\u{1b} word", &mut out, false, false),
            (true, false)
        );
        assert_eq!(out.as_str(), "word");
        out.clear();
        assert_eq!(
            push_normalized_decoded("word \u{1b}", &mut out, false, false),
            (false, true)
        );
        out.clear();
        assert_eq!(
            push_normalized_decoded(" \u{1b} ", &mut out, false, false),
            (true, true)
        );
        assert!(out.is_empty());
        assert_eq!(
            push_normalized_decoded("\u{1b}", &mut out, false, false),
            (false, false)
        );
        assert!(out.is_empty());
        assert_eq!(
            push_normalized_decoded("\u{200B}\u{200E}\u{200F}\u{FEFF}", &mut out, false, false),
            (false, false)
        );
        assert!(out.is_empty());
        // Already-decoded entity literals (&lt; from &amp;lt;) are not decoded
        // a second time, and non-breaking spaces are preserved.
        assert_eq!(
            normalized("&lt;tag&gt; Mr.\u{00A0}Darcy co\u{00AD}operate").as_str(),
            "&lt;tag&gt; Mr.\u{00A0}Darcy co\u{00AD}operate"
        );
        // Directional marks (LRM and RLM, as produced by &lrm; and &rlm;) are dropped.
        assert_eq!(normalized("A\u{200E}B\u{200F}C").as_str(), "ABC");
        // Ideographic space (U+3000) converts to a supported space.
        assert_eq!(normalized("A\u{3000}B").as_str(), "A B");
    }

    /// The build measures a line one word at a time and the page draws it
    /// whole, so both have to read the same characters out of it. A word
    /// that ends in ESC made the draw swallow the space after it (or the
    /// next word's style marker, drawing its digit) while the measure,
    /// ending the fragment there, dropped the ESC alone.
    #[test]
    fn a_word_ending_in_escape_measures_as_it_draws() {
        let settings = TypeSettings::DEFAULT;
        for next_style in [FontStyle::Regular, FontStyle::Italic] {
            let text = normalized("end\u{1b} of");
            let mut line = String::<64>::new();
            let mut ink = StyledInkCursor::new(settings, FontStyle::Regular);
            let mut current = FontStyle::Regular;
            for (index, word) in text.split_whitespace().enumerate() {
                let style = if index == 0 {
                    FontStyle::Regular
                } else {
                    next_style
                };
                let kept = line.len();
                append_styled_word(&mut line, word, style, current, index > 0).expect("line fits");
                ink.push_str(&line[kept..]);
                current = style;
            }
            let drawn: String<64> = StyledChars::new(line.as_str(), FontStyle::Regular)
                .map(|(_, ch)| ch)
                .collect();
            assert_eq!(drawn.as_str(), "end of", "{next_style:?}");
            assert_eq!(
                ink.width(),
                ui::reading::styled_text_ink_width(line.as_str(), settings, FontStyle::Regular),
                "{next_style:?}"
            );
        }
    }

    #[test]
    fn merge_synthetic_spine_toc_interleaves_unlisted_items() {
        let opf_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
  </metadata>
  <manifest>
    <item id="cover" href="Text/cover.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1" href="Text/chapter1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ins1" href="Text/insert1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1_1" href="Text/chapter1_1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ins2" href="Text/insert2.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="Text/chapter2.xhtml" media-type="application/xhtml+xml"/>
    <item id="toc" href="Text/toc.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="blank" href="" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="cover"/>
    <itemref idref="ch1"/>
    <itemref idref="ins1"/>
    <itemref idref="ch1_1"/>
    <itemref idref="ins2"/>
    <itemref idref="ch2"/>
    <itemref idref="toc"/>
    <itemref idref="blank"/>
  </spine>
</package>"#;
        let mut arena = [0u8; 4096];
        let package = proto::epub::parse_opf(
            opf_xml,
            &mut arena,
            proto::book::BookId(1),
            "test.epub",
            opf_xml.len() as u32,
            "content.opf",
        )
        .unwrap();
        // This manifest item resolves to an empty href; it is not buildable
        // and should not become a synthetic TOC row.
        assert_eq!(package.spine.len(), 8);
        assert!(package.spine.get(7).unwrap().href.is_empty());

        let mut library = ReaderStore::new();
        let mut toc_buf = [0u8; 24576];
        const REC_LEN: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;

        // Raw TOC has 3 entries: Cover (spine 0), Chapter 1 (spine 1), Chapter 2 (spine 5)
        let rec0 = proto::cache::toc_chapter_record("Cover", 1, 0);
        let rec1 = proto::cache::toc_chapter_record("Chapter 1", 1, 1);
        let rec2 = proto::cache::toc_chapter_record("Chapter 2", 1, 5);

        proto::cache::encode_toc_chapter(&rec0, &mut toc_buf[0..REC_LEN]).unwrap();
        proto::cache::encode_toc_chapter(&rec1, &mut toc_buf[REC_LEN..2 * REC_LEN]).unwrap();
        proto::cache::encode_toc_chapter(&rec2, &mut toc_buf[2 * REC_LEN..3 * REC_LEN]).unwrap();

        let merged = merge_synthetic_spine_toc(&package, 3, &mut toc_buf, &mut library);
        assert_eq!(merged, 6);

        let expected = [
            ("Cover", 1, 0),
            ("Chapter 1", 1, 1),
            ("Illustration 1", 2, 2),
            ("Section 1", 2, 3),
            ("Illustration 2", 2, 4),
            ("Chapter 2", 1, 5),
        ];

        for (i, &(exp_title, exp_level, exp_spine)) in expected.iter().enumerate() {
            let rec =
                proto::cache::decode_toc_chapter(&toc_buf[i * REC_LEN..(i + 1) * REC_LEN]).unwrap();
            assert_eq!(rec.title_str(), exp_title);
            assert_eq!(rec.level, exp_level);
            assert_eq!(rec.spine_index, exp_spine);

            let item = library.toc_item(i).unwrap();
            assert_eq!(item.title, exp_title);
            assert_eq!(item.level, exp_level);
        }

        assert_eq!(library.toc_count(), 6);

        // Authored navigation may use a different order from the OPF spine.
        // In that case leave both the serialized and resident TOC unchanged.
        let out_of_order = [
            proto::cache::toc_chapter_record("Chapter 2", 1, 5),
            proto::cache::toc_chapter_record("Chapter 1", 1, 1),
        ];
        library.clear_toc();
        for (i, record) in out_of_order.iter().enumerate() {
            proto::cache::encode_toc_chapter(record, &mut toc_buf[i * REC_LEN..(i + 1) * REC_LEN])
                .unwrap();
            assert!(library.push_toc_record(record.title_str(), record.level, record.spine_index));
        }
        let mut original = [0u8; 2 * REC_LEN];
        original.copy_from_slice(&toc_buf[..2 * REC_LEN]);
        assert_eq!(
            merge_synthetic_spine_toc(&package, 2, &mut toc_buf, &mut library),
            2
        );
        assert_eq!(&toc_buf[..2 * REC_LEN], &original);
        assert_eq!(library.toc_count(), 2);
        for (i, record) in out_of_order.iter().enumerate() {
            assert_eq!(library.toc_item(i).unwrap().title, record.title_str());
        }

        // A full resident TOC with an early synthetic item must reflect
        // the first 128 ON-DISK positions, not skip inserts to retain authored
        // entries at the tail. The chapter-page event uses these same indices.
        library.clear_toc();
        for i in 0..128 {
            let record = match i {
                0 => rec0,
                1 => rec1,
                _ => rec2,
            };
            proto::cache::encode_toc_chapter(&record, &mut toc_buf[i * REC_LEN..(i + 1) * REC_LEN])
                .unwrap();
            assert!(push_resident_toc_record(
                &mut library,
                record.title_str(),
                record.level,
                record.spine_index,
            ));
        }
        assert_eq!(
            merge_synthetic_spine_toc(&package, 128, &mut toc_buf, &mut library),
            131
        );
        assert_eq!(library.toc_count(), 128);
        for spine in 0..6u16 {
            assert!(library
                .book_sections
                .push(proto::cache::BookV2SectionRecord {
                    logical_offset: 0,
                    section: spine,
                    spine,
                    start_page: u32::from(spine) * 5,
                    page_count: 5,
                    partial: false,
                }));
        }
        reader_cache::layout::rebuild_toc_page_targets(&mut library);
        let pages = reader_cache::store::chapter_pages_for_event(&library);
        for (i, &page) in pages.iter().enumerate() {
            let record =
                proto::cache::decode_toc_chapter(&toc_buf[i * REC_LEN..(i + 1) * REC_LEN]).unwrap();
            assert_eq!(
                library.toc_item(i).unwrap().title,
                record.title_str(),
                "entry {i}"
            );
            assert_eq!(
                library.toc_item(i).unwrap().level,
                record.level,
                "entry {i}"
            );
            assert_eq!(
                u32::from(page),
                u32::from(record.spine_index as u16) * 5,
                "page for entry {i}"
            );
        }
        assert_eq!(library.toc_item(2).unwrap().title, "Illustration 1");
        assert_eq!(library.toc_item(5).unwrap().title, "Chapter 2");

        // Long titles can exhaust the 4 KiB resident text buffer before the
        // 128-record limit. Keep those records' spine targets and event pages
        // even when their resident titles must be empty.
        const LONG_TITLE: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGH";
        library.clear_toc();
        for i in 0..80 {
            let record = match i {
                0 => rec0,
                1 => rec1,
                _ => proto::cache::toc_chapter_record(LONG_TITLE, 1, 5),
            };
            proto::cache::encode_toc_chapter(&record, &mut toc_buf[i * REC_LEN..(i + 1) * REC_LEN])
                .unwrap();
            assert!(push_resident_toc_record(
                &mut library,
                record.title_str(),
                record.level,
                record.spine_index,
            ));
        }
        assert!(library.toc_item(79).unwrap().title.is_empty());
        assert_eq!(
            merge_synthetic_spine_toc(&package, 80, &mut toc_buf, &mut library),
            83
        );
        assert_eq!(library.toc_count(), 83);
        reader_cache::layout::rebuild_toc_page_targets(&mut library);
        let pages = reader_cache::store::chapter_pages_for_event(&library);
        for (i, &page) in pages.iter().take(83).enumerate() {
            let record =
                proto::cache::decode_toc_chapter(&toc_buf[i * REC_LEN..(i + 1) * REC_LEN]).unwrap();
            let resident = library.toc_item(i).unwrap();
            if !resident.title.is_empty() {
                assert_eq!(resident.title, record.title_str(), "entry {i}");
            }
            assert_eq!(resident.level, record.level, "entry {i}");
            assert_eq!(
                u32::from(page),
                u32::from(record.spine_index as u16) * 5,
                "page for entry {i}"
            );
        }
        assert!(library.toc_item(82).unwrap().title.is_empty());
    }

    #[test]
    fn merge_synthetic_spine_toc_autoincrement_sections() {
        let opf_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Spellblades Test</dc:title>
  </metadata>
  <manifest>
    <item id="ch3_plate" href="Text/chapter014a.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch3_txt" href="Text/chapter014.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch3_img" href="Text/chapter015.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch3_cont" href="Text/chapter016.xhtml" media-type="application/xhtml+xml"/>
    <item id="epi" href="Text/chapter020.xhtml" media-type="application/xhtml+xml"/>
    <item id="epi_img" href="Text/chapter021.xhtml" media-type="application/xhtml+xml"/>
    <item id="epi_cont" href="Text/chapter022.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch3_plate"/>
    <itemref idref="ch3_txt"/>
    <itemref idref="ch3_img"/>
    <itemref idref="ch3_cont"/>
    <itemref idref="epi"/>
    <itemref idref="epi_img"/>
    <itemref idref="epi_cont"/>
  </spine>
</package>"#;
        let mut arena = [0u8; 4096];
        let package = proto::epub::parse_opf(
            opf_xml,
            &mut arena,
            proto::book::BookId(1),
            "test.epub",
            opf_xml.len() as u32,
            "content.opf",
        )
        .unwrap();

        let mut library = ReaderStore::new();
        let mut toc_buf = [0u8; 24576];
        const REC_LEN: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;

        // Raw TOC points to chapter014a (spine 0, "Chapter 3") and chapter020 (spine 4, "Epilogue")
        let rec0 = proto::cache::toc_chapter_record("Chapter 3", 1, 0);
        let rec1 = proto::cache::toc_chapter_record("Epilogue", 1, 4);

        proto::cache::encode_toc_chapter(&rec0, &mut toc_buf[0..REC_LEN]).unwrap();
        proto::cache::encode_toc_chapter(&rec1, &mut toc_buf[REC_LEN..2 * REC_LEN]).unwrap();

        let merged = merge_synthetic_spine_toc(&package, 2, &mut toc_buf, &mut library);
        assert_eq!(merged, 7);

        let expected = [
            ("Chapter 3", 1, 0),
            ("Section 1", 2, 1), // chapter014
            ("Section 2", 2, 2), // chapter015
            ("Section 3", 2, 3), // chapter016
            ("Epilogue", 1, 4),  // chapter020
            ("Section 1", 2, 5), // chapter021
            ("Section 2", 2, 6), // chapter022
        ];

        for (i, &(exp_title, exp_level, exp_spine)) in expected.iter().enumerate() {
            let rec =
                proto::cache::decode_toc_chapter(&toc_buf[i * REC_LEN..(i + 1) * REC_LEN]).unwrap();
            assert_eq!(rec.title_str(), exp_title);
            assert_eq!(rec.level, exp_level);
            assert_eq!(rec.spine_index, exp_spine);

            let item = library.toc_item(i).unwrap();
            assert_eq!(item.title, exp_title);
            assert_eq!(item.level, exp_level);
        }
    }

    #[test]
    fn epub3_nav_unlinked_parent_heading_normalizes_to_visible_roots() {
        use proto::epub::{parse_epub3_nav_to_sink, EpubTocSink, TocError};
        struct Sink<'a> {
            buf: &'a mut [u8],
            count: usize,
        }
        impl<'a> EpubTocSink for Sink<'a> {
            fn push_toc(&mut self, title: &str, _href: &str, level: u8) -> Result<(), TocError> {
                const REC_LEN: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;
                let offset = self.count * REC_LEN;
                if offset + REC_LEN <= self.buf.len() {
                    let record = proto::cache::toc_chapter_record(title, level, self.count as i16);
                    proto::cache::encode_toc_chapter(
                        &record,
                        &mut self.buf[offset..offset + REC_LEN],
                    )
                    .map_err(|_| TocError::TooManyItems)?;
                    self.count += 1;
                }
                Ok(())
            }
        }

        let nav = r#"<?xml version="1.0" encoding="utf-8"?>
        <!DOCTYPE html>
        <html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
        <body>
          <nav epub:type="toc">
            <ol>
              <li><a href="map.xhtml">Map</a></li>
              <li>
                <span>Part One</span>
                <ol>
                  <li><a href="c1.xhtml">Chapter 1</a></li>
                  <li><a href="c2.xhtml">Chapter 2</a></li>
                </ol>
              </li>
            </ol>
          </nav>
        </body>
        </html>"#;

        let mut toc_buf = [0u8; 1024];
        let count = {
            let mut sink = Sink {
                buf: &mut toc_buf,
                count: 0,
            };
            parse_epub3_nav_to_sink(nav, &mut sink).expect("nav parses");
            sink.count
        };
        assert_eq!(count, 3);

        const REC_LEN: usize = proto::cache::TOC_CHAPTER_RECORD_BYTES;
        // Parser emits level 1 because unlinked <li><span>Part One</span>... has no linked entry
        let rec0 = proto::cache::decode_toc_chapter(&toc_buf[0..REC_LEN]).unwrap();
        assert_eq!(rec0.level, 1);
        assert_eq!(rec0.title_str(), "Map");

        let rec1 = proto::cache::decode_toc_chapter(&toc_buf[REC_LEN..2 * REC_LEN]).unwrap();
        assert_eq!(rec1.level, 1);
        assert_eq!(rec1.title_str(), "Chapter 1");

        let rec2 = proto::cache::decode_toc_chapter(&toc_buf[2 * REC_LEN..3 * REC_LEN]).unwrap();
        assert_eq!(rec2.level, 1);
        assert_eq!(rec2.title_str(), "Chapter 2");

        // Normalization preserves level 1 roots
        normalize_raw_toc_levels(&mut toc_buf, count);

        let norm0 = proto::cache::decode_toc_chapter(&toc_buf[0..REC_LEN]).unwrap();
        assert_eq!(norm0.level, 1, "Map remains level 1 root");

        let norm1 = proto::cache::decode_toc_chapter(&toc_buf[REC_LEN..2 * REC_LEN]).unwrap();
        assert_eq!(
            norm1.level, 1,
            "Chapter 1 remains level 1 root and is not nested under Map"
        );

        let norm2 = proto::cache::decode_toc_chapter(&toc_buf[2 * REC_LEN..3 * REC_LEN]).unwrap();
        assert_eq!(
            norm2.level, 1,
            "Chapter 2 remains level 1 root and is not nested under Map"
        );

        let mut library = ReaderStore::new();
        populate_subsections_from_toc_buf(&mut library, &toc_buf, count);
        assert!(!library.is_chapter_subsection(0));
        assert!(!library.is_chapter_subsection(1));
        assert!(!library.is_chapter_subsection(2));
        assert!(
            !library.chapter_has_subsections(0),
            "Map must not have subsections"
        );
    }
}
