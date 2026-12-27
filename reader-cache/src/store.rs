use app_core::browse::Browse;
use app_core::{ReaderSource, MAX_SD_CHAPTERS, MAX_SD_CHAPTER_SUBSECTIONS};
use display::font::{FontFamily, FontSize, FontStyle, FontWeight, LineSpacing, TypeSettings};
use heapless::String;
use proto::anchor::ContentAnchor;
use proto::cache::{
    BlockRecord, BookV2SectionRecord, PageRecord, TocRecord, CACHE_KEY_BYTES,
    TOC_CHAPTER_RECORD_BYTES, TOC_CHAPTER_TITLE_BYTES,
};
use proto::image::token::IMAGE_TOKEN_MAX_BYTES;
use proto::text::{TextAlign, TextRole};
pub use proto::upload::derive_catalog_label;

/// Resident slice of the on-disk catalog kept for the Library list. The full
/// catalog lives in CATALOG.BIN and is streamed a window at a time around the
/// selection, so the book count is bounded by the card, not by RAM. Sized a
/// little above `ui::render::library_visible_rows(true)` so ordinary scrolling stays
/// inside one loaded window and only crossings re-read the card.
// The 10-row portrait viewport still fits with two rows of scroll slack.
// A 16-row window plus series/volume/title tails lowered the X3 main stack
// below its 27 KiB safety floor; keeping fewer complete records preserves
// the stack without truncating physical locators or metadata.
pub const LIBRARY_WINDOW: usize = 12;
/// Listing checkpoints [`ReaderStore`] keeps for a folder, each about 150
/// bytes on the device.
const FOLDER_CHECKPOINTS: usize = 8;
pub(crate) const MAX_SD_TOC_ITEMS: usize = 128;
/// Longest current-chapter title kept resident for the Home/sleep colophon;
/// read on demand from TOC.BIN as the chapter changes.
const MAX_CURRENT_CHAPTER_TITLE: usize = 60;
pub(crate) const MAX_CUSTOM_FONT_NAME: usize = proto::font_pack::FONT_PACK_MAX_NAME_BYTES;
pub(crate) const MAX_CUSTOM_FONT_FACES: usize = 12;
/// The most SD font packs the store lists.
pub const MAX_FONT_PACKS: usize = proto::font_pack::FONT_PACK_MAX_PACKS;
const _: () = assert!(MAX_FONT_PACKS == display::font::MAX_FONT_PACKS as usize);
const _: () = assert!(MAX_FONT_PACKS <= 8, "kept packs are told in a u8 mask");
/// `custom_font_name_pack` when the name of no pack is resident.
const NO_FONT_PACK: u8 = u8::MAX;

/// A pack's file in the fonts folder, by its 8.3 name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontPackFile {
    bytes: [u8; Self::MAX_BYTES],
    len: u8,
}

impl FontPackFile {
    /// Eight, a dot and three.
    pub const MAX_BYTES: usize = 12;

    /// `None` for a name that is not ASCII or is longer than an 8.3 name.
    pub fn new(name: &str) -> Option<Self> {
        if !name.is_ascii() || name.len() > Self::MAX_BYTES {
            return None;
        }
        let mut bytes = [0u8; Self::MAX_BYTES];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        Some(Self {
            bytes,
            len: name.len() as u8,
        })
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

/// One SD font pack of the card's list: the identity its header carries and
/// the file that holds it. The built-in custom typeface has no file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontPackEntry {
    pub identity: u64,
    pub file: FontPackFile,
}
// ~14 pages per 16 KB section at the default size, so 1,024 covers ~14,000
// pages -- enough for very long books (e.g. HPMOR) to cache whole rather
// than tripping book_partial partway. Every spine item takes at least one
// section, so a book of many short files (essay collections, manuals split
// per section) needs as many sections as it has items. The table is
// resident as a compact `SectionTable`; the one stack copy is the spacing
// reflow's, on the shallow book-index load path.
//
// RAM impact:
// Raising MAX_BOOK_SECTIONS from 320 to 1,024 increases resident memory in
// `ReaderStore`:
// - `SectionTable::entries`: 1,024 × 8 B = 8,192 B (was 320 × 16 B = 5,120 B; +3,072 B).
// - `chapter_start`: [u16; 1024] = 2,048 B (was [u16; 320] = 640 B; +1,408 B).
// Total resident delta is +4,480 B (~52 KB total ReaderStore in .bss, up from ~47 KB).
// This is offset across firmware by dropping the 5.1 KB `EPUB_BOOK_SECTIONS`
// static from .bss and dropping the 3.8 KB section staging buffer from the
// build stack. On the stack, the only copy of `SectionTable` is in spacing
// reflow on the shallow book-index load path, where available stack headroom
// exceeds 30 KB.
pub const MAX_BOOK_SECTIONS: usize = 1024;
const MAX_PUBLISHED_CHAPTER_EVENTS: usize = MAX_SD_CHAPTERS;
// Titles only (hrefs/anchors are no longer stored), so 4 KB covers the full
// 128-item TOC at ~32 bytes per title and the saved RAM widens the stack
// region, which the EPUB open path runs close to.
pub(crate) const MAX_SD_TOC_TEXT_BYTES: usize = 4096;
pub(crate) const MAX_READER_BLOCKS: usize = 384;
pub(crate) const MAX_READER_PAGES: usize = 96;
pub(crate) const MAX_READER_TEXT_BYTES: usize = 16_384;
/// TOC records the `text` buffer can hold at once for the Chapters overview;
/// longer TOCs are windowed around the visible rows (HPMOR-sized lists fit
/// whole, but e.g. a 322-entry trade-book TOC does not).
pub const TOC_WINDOW_CAPACITY: usize = MAX_READER_TEXT_BYTES / TOC_CHAPTER_RECORD_BYTES;
/// Maximum sparse visible rows held in the text arena for a collapsed TOC.
/// Matches the taller portrait Contents viewport; no extra record bytes in RAM.
pub const TOC_SPARSE_CAPACITY: usize = ui::render::toc_visible_rows(true);
pub const MAX_READER_BLOCK_TEXT: usize = 768;
pub(crate) const EMPTY_BLOCK_RECORD: BlockRecord = BlockRecord {
    text_offset: 0,
    text_len: 0,
    line_count: 0,
    role: TextRole::Body,
    style: proto::text::FontStyle::Regular,
    align: TextAlign::Justify,
    image_height: 0,
};
pub(crate) const EMPTY_PAGE_RECORD: PageRecord = PageRecord {
    first_block: 0,
    block_count: 0,
};
pub(crate) const EMPTY_TOC_RECORD: TocRecord = TocRecord {
    title_offset: 0,
    title_len: 0,
    href_offset: 0,
    href_len: 0,
    anchor_offset: 0,
    anchor_len: 0,
    level: 0,
    spine_index: -1,
};
pub const EMPTY_BOOK_SECTION_RECORD: BookV2SectionRecord = BookV2SectionRecord {
    logical_offset: 0,
    section: 0,
    spine: 0,
    start_page: 0,
    page_count: 0,
    partial: false,
};

/// One book's section index as held in RAM: compact section entries instead of
/// the card record's full bytes. Sections are numbered contiguously from `base` and
/// each starts where the one before it ends (a book index is only accepted
/// that way), so ids and start pages are derived rather than stored. Walking
/// it in order yields full records; there are at most `MAX_BOOK_SECTIONS`.
#[derive(Clone, Hash)]
pub struct SectionTable {
    base: u16,
    start_page: u32,
    end_page: u32,
    len: usize,
    entries: [SectionEntry; MAX_BOOK_SECTIONS],
}

#[derive(Clone, Copy, Hash)]
struct SectionEntry {
    spine: u16,
    pages: u16,
    logical_offset: u32,
}

const SECTION_PARTIAL: u16 = 0x8000;

impl Default for SectionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SectionTable {
    pub const fn new() -> Self {
        Self {
            base: 0,
            start_page: 0,
            end_page: 0,
            len: 0,
            entries: [SectionEntry {
                spine: 0,
                pages: 0,
                logical_offset: 0,
            }; MAX_BOOK_SECTIONS],
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len == MAX_BOOK_SECTIONS
    }

    pub fn clear(&mut self) {
        self.base = 0;
        self.start_page = 0;
        self.end_page = 0;
        self.len = 0;
    }

    /// Id of the first section; later ones follow contiguously.
    pub fn base(&self) -> u16 {
        self.base
    }

    /// Appends the next section. False when the table is full or the record
    /// does not continue it: the next id, starting on the next page.
    pub fn push(&mut self, record: BookV2SectionRecord) -> bool {
        if self.is_full() || record.page_count >= SECTION_PARTIAL {
            return false;
        }
        if self.len == 0 {
            self.base = record.section;
            self.start_page = record.start_page;
            self.end_page = record.start_page;
        } else if usize::from(record.section) != usize::from(self.base) + self.len
            || record.start_page != self.end_page
        {
            return false;
        }
        let Some(end) = self.end_page.checked_add(u32::from(record.page_count)) else {
            return false;
        };
        self.entries[self.len] = SectionEntry {
            spine: record.spine,
            pages: record.page_count | if record.partial { SECTION_PARTIAL } else { 0 },
            logical_offset: record.logical_offset,
        };
        self.len += 1;
        self.end_page = end;
        true
    }

    /// Replaces the table with `records`, stopping at the first that does
    /// not continue it. False if any was left out.
    pub fn set_records(&mut self, records: &[BookV2SectionRecord]) -> bool {
        self.clear();
        records.iter().all(|record| self.push(*record))
    }

    /// Builds a table from `records`.
    pub fn from_records(records: &[BookV2SectionRecord]) -> Self {
        let mut table = Self::new();
        table.set_records(records);
        table
    }

    /// The sections in reading order, as full records.
    pub fn iter(&self) -> impl Iterator<Item = BookV2SectionRecord> + Clone + '_ {
        let base = self.base;
        self.entries[..self.len].iter().enumerate().scan(
            self.start_page,
            move |start, (index, entry)| {
                let page_count = entry.pages & !SECTION_PARTIAL;
                let record = BookV2SectionRecord {
                    section: base.wrapping_add(index as u16),
                    spine: entry.spine,
                    start_page: *start,
                    page_count,
                    partial: entry.pages & SECTION_PARTIAL != 0,
                    logical_offset: entry.logical_offset,
                };
                *start += u32::from(page_count);
                Some(record)
            },
        )
    }

    pub fn last(&self) -> Option<BookV2SectionRecord> {
        let index = self.len.checked_sub(1)?;
        let entry = self.entries[index];
        let page_count = entry.pages & !SECTION_PARTIAL;
        Some(BookV2SectionRecord {
            section: self.base.wrapping_add(index as u16),
            spine: entry.spine,
            start_page: self.end_page - u32::from(page_count),
            page_count,
            partial: entry.pages & SECTION_PARTIAL != 0,
            logical_offset: entry.logical_offset,
        })
    }
}

/// All-zero-byte stand-ins for the non-zero defaults, used only by
/// [`ReaderStore::new`]: the const value behind the ~52 KB `SD_LIBRARY`
/// static must be all zeroes so the linker places it in .bss instead of a
/// flashed-and-copied .data image. The zeroed slots are never read --
/// [`ReaderStore::init_runtime_defaults`] rewrites them to the real
/// defaults once at boot, before any use.
const ZERO_TOC_RECORD: TocRecord = TocRecord {
    title_offset: 0,
    title_len: 0,
    href_offset: 0,
    href_len: 0,
    anchor_offset: 0,
    anchor_len: 0,
    level: 0,
    spine_index: 0, // EMPTY_TOC_RECORD carries the real -1 sentinel.
};
const ZERO_BLOCK_RECORD: BlockRecord = BlockRecord {
    text_offset: 0,
    text_len: 0,
    line_count: 0,
    role: TextRole::Body,
    style: proto::text::FontStyle::Regular,
    align: TextAlign::Left, // EMPTY_BLOCK_RECORD's Justify has discriminant 2.
    image_height: 0,
};
const ZERO_TYPE_SETTINGS: TypeSettings = TypeSettings {
    size: FontSize::Small,
    spacing: LineSpacing::Compact,
    weight: FontWeight::Normal,
    family: FontFamily::Literata,
    alignment: display::font::Alignment::Justified,
    suppress_images: false,
    margins: display::font::Margins::Narrow,
    pack: 0,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LibraryScanStatus {
    NotScanned,
    Scanning,
    Ready,
    Empty,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BookLoadStatus {
    Empty,
    Loading,
    Ready,
    Error,
}

/// Why a book did not open, in terms a reader can act on.
///
/// The store keeps the kind, and the reading screen picks the wording.
/// The exact error goes to the serial log where it happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReaderFault {
    /// No reason recorded. It comes first so its discriminant is zero and
    /// [`ReaderStore::new`] stays all zeroes.
    Unknown,
    /// The file is not a readable EPUB: a broken ZIP, or a package whose
    /// parts are missing or do not decode.
    Damaged,
    /// The EPUB uses something this device does not handle, such as a
    /// compression method or an internal name past its bounds.
    Unsupported,
    /// The book exceeds a size bound the device holds every book to.
    TooLarge,
    /// The book opened and has no text to show.
    NoText,
    /// The book is not at the path the Library records for it.
    Missing,
    /// The card failed a read or a write.
    Card,
}

#[derive(Hash)]
pub struct LibraryBookEntry {
    pub display_name: String<64>,
    pub display_label: String<64>,
    pub byte_size: u32,
    pub source_hash: u32,
}

impl LibraryBookEntry {
    // No `Default`: it is only ever constructed as a const array element in
    // the catalog window, which `Default` cannot do.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self {
            display_name: String::new(),
            display_label: String::new(),
            byte_size: 0,
            source_hash: 0,
        }
    }
}

/// One row of the resident folder listing the Library screen draws.
///
/// The name is the whole component rather than a display-trimmed copy: a row
/// is what a locator gets built from, and a trimmed name would build a
/// locator naming nothing. The list truncates it at draw time like any other
/// label.
#[derive(Clone)]
pub struct FolderRow {
    pub name: String<{ proto::library_path::MAX_COMPONENT_BYTES }>,
    /// Presentation only: paths are always formed from `name` and `at`.
    pub display_label: String<64>,
    /// Presentation-only metadata; never used for lookup, sorting, or cache
    /// identity. Populated from a verified title-index catalog row.
    pub series: String<{ proto::catalog::CATALOG_SERIES_BYTES }>,
    pub title_suffix: String<{ proto::catalog::CATALOG_TITLE_SUFFIX_BYTES }>,
    pub volume: String<{ proto::catalog::CATALOG_VOLUME_BYTES }>,
    /// Saturated normalized title byte length; zero means unknown.
    pub title_len: u8,
    /// The 8.3 alias, which breaks ties between names in the listing's sort
    /// order and so lets a later page seek from this row.
    pub alias: embedded_sdmmc::ShortFileName,
    pub is_dir: bool,
    /// Bytes, from the directory entry; zero for a folder. Pairs with the
    /// locator to give a book the identity its catalog row was written under.
    pub size: u32,
    /// Which root this row's locator is relative to. The library root shows
    /// the shelf and the card root's loose books in one list, and a locator
    /// says which it belongs to only by being paired with one.
    pub at: proto::library_path::BookRoot,
}

impl core::hash::Hash for FolderRow {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.display_label.hash(state);
        self.series.hash(state);
        self.title_suffix.hash(state);
        self.volume.hash(state);
        self.title_len.hash(state);
        self.alias.base_name().hash(state);
        self.alias.extension().hash(state);
        self.is_dir.hash(state);
        self.size.hash(state);
        self.at.hash(state);
    }
}

impl FolderRow {
    // No `Default`: only ever built as a const array element, which `Default`
    // cannot do. Same reason as `LibraryBookEntry`.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self {
            name: String::new(),
            display_label: String::new(),
            series: String::new(),
            title_suffix: String::new(),
            volume: String::new(),
            title_len: 0,
            alias: embedded_sdmmc::ShortFileName::this_dir(),
            is_dir: false,
            size: 0,
            at: proto::library_path::BookRoot::Library,
        }
    }
}

/// Where browsing was before a move, from [`ReaderStore::browse_checkpoint`].
///
/// Opaque and not `Copy`: on any one path it is taken once and either dropped,
/// when the move landed, or spent restoring, which are the only two things
/// that may happen to it.
pub struct BrowseCheckpoint {
    browse: Browse,
    counts: upload_store::library::RowCounts,
    title_range: Option<(u16, u16)>,
    title_revision: u32,
}

pub struct TocItem<'a> {
    pub title: &'a str,
    pub level: u8,
    /// 1-based book page the chapter starts on; 0 when unknown.
    pub page: u32,
}

/// The lengths a trim set aside, so they can only be put back as a set.
///
/// Opaque on purpose: `block_count`, `page_count` and `text_len` describe one
/// arena and have to move together.
#[derive(Clone, Copy)]
pub struct TrimmedTail {
    blocks: usize,
    pages: usize,
    text_len: usize,
}

/// The retained snapshot of a book (either actively staged or currently loaded in the reader).
///
/// Kept apart from the catalog list window, surviving catalog rebuilds (which
/// reset `active_index`) and folder navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BookSnapshot<'a> {
    pub root: proto::library_path::BookRoot,
    pub path: &'a str,
    pub identity: (u32, u32),
    pub copy_id: Option<proto::identity::BookId>,
}

pub type ActiveBookSnapshot<'a> = BookSnapshot<'a>;
pub type LoadedBookSnapshot<'a> = BookSnapshot<'a>;

/// Which of the loaded book's images are known to need no decode in the
/// current orientation, so a page turn need not open the card to check:
/// those on pages `from..to`, or all of them. Decode state only ever moves
/// from to-decode to decoded or failed, until the image index is rebuilt,
/// so the note holds until the book, its layout, or its index changes; a
/// book that grows keeps its pages' note but may have new images.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ImageNote {
    from: u16,
    to: u16,
    book_done: bool,
}

impl ImageNote {
    const NOTHING: Self = Self {
        from: 0,
        to: 0,
        book_done: false,
    };
}

/// The FNV-1a offset basis and 64-bit prime, used word-wise by
/// [`StoreHasher`].
const STORE_HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;
const STORE_HASH_PRIME: u64 = 0x0000_0100_0000_01b3;

/// The [`ReaderStore::fingerprint`] hasher: FNV-1a over 32-bit words, with
/// a rotate so the high half of the state feeds back into the low half.
struct StoreHasher(u64);

impl StoreHasher {
    fn mix(&mut self, word: u32) {
        self.0 = (self.0 ^ u64::from(word))
            .wrapping_mul(STORE_HASH_PRIME)
            .rotate_left(29);
    }
}

impl core::hash::Hasher for StoreHasher {
    fn write(&mut self, bytes: &[u8]) {
        let (words, tail) = bytes.as_chunks::<4>();
        for word in words {
            self.mix(u32::from_le_bytes(*word));
        }
        if !tail.is_empty() {
            let mut word = [0u8; 4];
            word[..tail.len()].copy_from_slice(tail);
            // The length keeps a short tail of zeros apart from none.
            self.mix(u32::from_le_bytes(word) ^ ((tail.len() as u32) << 24));
        }
    }

    fn write_u8(&mut self, value: u8) {
        self.mix(u32::from(value));
    }

    fn write_u16(&mut self, value: u16) {
        self.mix(u32::from(value));
    }

    fn write_u32(&mut self, value: u32) {
        self.mix(value);
    }

    fn write_u64(&mut self, value: u64) {
        self.mix(value as u32);
        self.mix((value >> 32) as u32);
    }

    fn write_usize(&mut self, value: usize) {
        // One word on the C3; enum discriminants and lengths come this way.
        self.mix(value as u32);
        if usize::BITS > u32::BITS {
            self.mix((value as u64 >> 32) as u32);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// Every field is `Hash`, so [`ReaderStore::fingerprint`] covers a new one
/// as soon as it compiles. The display task trusts a page it drew ahead of
/// a press by [`ReaderStore::page_fingerprint`], which lists its inputs.
#[derive(Hash)]
pub struct ReaderStore {
    pub status: LibraryScanStatus,
    /// Full book count across CATALOG.BIN (the source of truth), independent of
    /// what is resident.
    total: u16,
    /// Resident list window: `window[i]` is the book at absolute index
    /// `window_start + i`, for `i < window_len`.
    window: [LibraryBookEntry; LIBRARY_WINDOW],
    window_start: usize,
    window_len: usize,
    /// Bumped every time the catalog is replaced wholesale (a scan, or a load
    /// of CATALOG.BIN). Row numbers only address a book within one epoch, so
    /// commands that name a row carry the epoch they were picked in and are
    /// refused once this has moved on. Scrolling the window is not a change:
    /// the same rows still name the same books.
    catalog_epoch: u32,
    /// Validated title index header for the current catalog bytes. Cleared
    /// before any operation that can mutate those bytes, even on failure.
    title_index_snapshot: Option<[u8; crate::title_index_disk::SNAPSHOT_BYTES]>,
    title_overlays: heapless::Vec<crate::title_index_disk::TitleOverlay, LIBRARY_WINDOW>,
    title_index_revision: u32,
    title_index_requested: bool,
    /// Catalog-index range for the current folder when its membership has
    /// been checked against the live directory.
    title_folder_range: Option<(u16, u16)>,
    /// An indexed page was damaged during a paint. No filename-order row
    /// may be served until storage relists and tells the app its new cursor.
    title_fallback_pending: bool,
    title_fallback_anchor: Option<FolderRow>,
    /// The live folder and catalog disagreed; storage owes a refresh.
    title_catalog_stale: bool,
    title_refresh_requested: bool,
    /// A title write retired row addresses; the opened book must be relisted
    /// by its exact root and locator before the Library is used again.
    title_reland_owed: bool,
    /// A row the card was seen not to hold: its file was moved, deleted or
    /// replaced since the catalog was written. Its cache describes a book the
    /// card no longer backs, so no open may answer from it. Lives exactly as
    /// long as the catalog it was found in.
    unbacked_row: Option<usize>,
    /// Where the reader is in the folder tree, and the rules for moving
    /// through it. Lives here rather than in `ReaderState` because that is a
    /// `Copy` struct the reducer duplicates on every input event, and a
    /// locator plus a returning name is more than four hundred bytes to copy
    /// per keypress. The display task owns this store, and it already holds
    /// the catalog window on the same terms.
    browse: Browse,
    /// Resident folder listing: `folder_rows[i]` is row `folder_start + i` of
    /// the folder `browse` is in, for `i < folder_len`. Windowed exactly like
    /// the catalog above it, and refilled from the card before each Library
    /// render, so a folder of a thousand children costs the same as a folder
    /// of ten.
    folder_rows: [FolderRow; LIBRARY_WINDOW],
    folder_start: usize,
    folder_len: usize,
    /// Rows earlier pages of this listing ended on, so a page the resident
    /// rows are far from can still seek from somewhere near it. A ring,
    /// oldest overwritten first.
    folder_checkpoints: [Option<upload_store::library::ListingCursor>; FOLDER_CHECKPOINTS],
    folder_checkpoint_next: usize,
    /// Bumped every time browsing is repositioned by something other than a
    /// move the reader asked for, which today means a scan's forced return to
    /// the library root. Row numbers only address a row within one of these,
    /// so a command that names a row carries the generation it was picked in
    /// and is refused once this has moved on.
    ///
    /// Held apart from `catalog_epoch` because the two answer different
    /// questions. That one says whether the catalog was replaced; this one
    /// says whether the folder a row was counted in is still the folder this
    /// store is standing in. A scan that declines to rebuild, which is what
    /// an unfinished recovery leaves, moves the second without the first.
    browse_epoch: u32,
    /// How many rows of each region the current listing holds: the shelf's
    /// books, then the card root's loose ones, then the shelf's folders. The
    /// screen shows them in that order, so this is what tells a row number
    /// which region it is in.
    folder_counts: upload_store::library::RowCounts,
    /// The one book currently being opened/read. Held apart from the list
    /// window so the reading path never depends on where the Library list
    /// happens to be scrolled; `catalog_entry` returns it for `active_index`.
    active_entry: LibraryBookEntry,
    /// Where the active book is: the root its locator is relative to, and
    /// the locator. Only the active entry carries one, since list rows are
    /// labels and identity and every open stages its row here first, so
    /// paying a path's width sixteen times over for the window would buy
    /// nothing. `None` is a record this build could not place.
    active_root: Option<proto::library_path::BookRoot>,
    active_path: String<{ proto::library_path::MAX_PATH_BYTES }>,
    /// Which copy the active book is, as the library ledger knows it: the
    /// id per-copy state is addressed by, cached in the catalog row the open
    /// staged. Distinct from the `book_id` the app's views pass around,
    /// which numbers a place in the reading list.
    ///
    /// Lives exactly as long as the locator beside it, a rescan included: a
    /// locator says where the copy is and this says which copy it is, and
    /// rebuilding the catalog changes neither. `None` is a row written
    /// before the ledger adopted it.
    active_copy_id: Option<proto::identity::BookId>,
    active_index: Option<usize>,
    // App-side handle of the staged reader, distinct from its catalog row.
    active_reader_handle: Option<usize>,
    pub(crate) current_index: Option<usize>,
    /// Physical row of the resident book, in `loaded_epoch`.
    pub loaded_index: Option<usize>,
    loaded_handle: Option<usize>,
    pub(crate) loaded_epoch: u32,
    pub(crate) loaded_chapter: u16,
    pub loaded_identity: (u32, u32),
    /// The book the reader state names, as the handle the app was given for
    /// it and its identity. Set by a boot restore, which names a book without
    /// loading it, and by every Ready load. Staging another row, browsing, and
    /// rebuilds leave it alone, so a departing save can still name the book.
    reading_index: Option<usize>,
    reading_identity: (u32, u32),
    pub(crate) loaded_root: Option<proto::library_path::BookRoot>,
    pub(crate) loaded_path: String<{ proto::library_path::MAX_PATH_BYTES }>,
    pub(crate) loaded_copy_id: Option<proto::identity::BookId>,
    pub(crate) reader_status: BookLoadStatus,
    pub title: String<64>,
    pub(crate) author: String<64>,
    pub(crate) fault: ReaderFault,
    pub(crate) cache_key: String<CACHE_KEY_BYTES>,
    pub(crate) cached_spine: u16,
    pub(crate) section_partial: bool,
    pub(crate) section_ends_spine: bool,
    pub(crate) book_total_pages: u32,
    pub current_section_start_page: u32,
    pub current_section_page_count: u16,
    pub(crate) book_cache_ready: bool,
    pub(crate) book_cache_partial: bool,
    /// The loaded book has images an image index holds, as its index
    /// header or its build's look at the ZIP says.
    book_has_images: bool,
    /// What the loaded book's image decoding is known to have settled in
    /// this layout's orientation (see [`ImageNote`]).
    image_note: ImageNote,
    /// The loaded book's cover file is known to hold its thumbnail or the
    /// mark that it has none, so the idle cover pass has nothing to do.
    cover_settled: bool,
    pub(crate) layout_bound_unmet: bool,
    pub(crate) kerning_degraded: bool,
    pub book_sections: SectionTable,
    pub(crate) toc_text: [u8; MAX_SD_TOC_TEXT_BYTES],
    pub(crate) toc_text_len: usize,
    pub(crate) toc: [TocRecord; MAX_SD_TOC_ITEMS],
    /// The 0-based page each resident TOC entry jumps to, or 0 when no page
    /// starts it; [`Self::toc_page_known`] (128 B in `SD_LIBRARY`, `.bss`)
    /// records whether a page was found so [`Self::toc_item`] can leave
    /// unknown entries blank while keeping `u16::MAX` addressable.
    pub(crate) toc_page: [u16; MAX_SD_TOC_ITEMS],
    pub(crate) toc_page_known: [bool; MAX_SD_TOC_ITEMS],
    pub(crate) toc_count: usize,
    /// Full chapter count from TOC.BIN (the on-disk list), which can exceed
    /// the resident `toc_count`. The Chapters overview reads the full list.
    pub(crate) toc_total: usize,
    /// While the Chapters view is open, `text` holds the on-disk TOC records
    /// instead of section content; the reading section is reloaded on exit.
    /// The buffer fits `TOC_WINDOW_CAPACITY` records, so for longer TOCs it
    /// holds a window: `text` record `i` is chapter `toc_window_start + i`,
    /// for `i < toc_window_len`. Slid around the visible rows before each
    /// Chapters render, like the Library's catalog window.
    pub(crate) text_holds_toc: bool,
    pub(crate) toc_window_start: usize,
    pub(crate) toc_window_len: usize,
    /// Absolute indices of visible TOC records held noncontiguously in `text`.
    /// Nonzero only when a collapsed viewport spans more than 256 records.
    pub(crate) toc_sparse_indices: [u16; TOC_SPARSE_CAPACITY],
    pub(crate) toc_sparse_len: usize,
    /// Per-section chapter-start marks (`chapter + 1`, 0 = none), parallel to
    /// `book_sections` and filled once at open from TOC.BIN. Chapter start
    /// pages are always section start pages, so this section-bounded map
    /// covers a TOC of any length -- the current chapter never gets stuck at
    /// the 128-entry resident cap or a fixed per-chapter array (322-chapter
    /// trade books resolve past 255). 2,048 bytes resident.
    pub(crate) chapter_start: [u16; MAX_BOOK_SECTIONS],
    /// Whether `chapter_start` holds the current book's marks; independent of
    /// the overview's `toc_total` so the map survives a Chapters visit.
    pub(crate) chapter_start_ready: bool,
    pub(crate) chapter_start_section_count: usize,
    /// `(source_hash, source_size, font_config, custom_font_identity)` the
    /// `chapter_start` map was built for. The book index reloads every section
    /// crossing, so this token keeps the map from being re-read from disk
    /// except on a new book, a repaginating settings change, or a custom pack
    /// replacement.
    pub(crate) chapter_start_token: (u32, u32, u32, u64),
    pub(crate) chapter_subsections: [u8; MAX_SD_CHAPTER_SUBSECTIONS / 8],
    /// Current chapter and its title, resolved by the firmware from
    /// `chapter_start` + the reading page on each section load, for the
    /// Home/sleep colophon and the overview's starting selection.
    pub(crate) current_chapter: u16,
    pub(crate) current_chapter_title: String<MAX_CURRENT_CHAPTER_TITLE>,
    /// Source identity (hash, size) of the book `current_chapter_title` belongs
    /// to, so a colophon shows it only for that book -- the resolved title
    /// outlives a single load (it is also set on boot restore, before the book
    /// is opened, so wake-to-Home names the chapter without a full open).
    pub(crate) current_chapter_source: (u32, u32),
    pub(crate) text: [u8; MAX_READER_TEXT_BYTES],
    pub(crate) text_len: usize,
    pub(crate) blocks: [BlockRecord; MAX_READER_BLOCKS],
    pub(crate) block_styles: [FontStyle; MAX_READER_BLOCKS],
    pub(crate) block_spine: [u16; MAX_READER_BLOCKS],
    pub(crate) block_page_break_before: [bool; MAX_READER_BLOCKS],
    /// Where each resident line opens in its spine item's content stream.
    ///
    /// Carried from the build rather than derived from the cached text: the
    /// cached line is a rendering, with inline style markers in it and its
    /// edges trimmed, so its byte length is not the stream's.
    ///
    /// 1536 B of static RAM, the largest single cost of keeping positions as
    /// content anchors; `page_offset` below adds 384. The store is a static,
    /// so both come off the stack region rather than any frame, and
    /// `tools/stack_frames.py` prints that region beside the per-frame ceiling
    /// on every firmware gate.
    pub(crate) block_offset: [u32; MAX_READER_BLOCKS],
    pub block_paragraph_end: [bool; MAX_READER_BLOCKS],
    /// True for a block that opens a paragraph (its opening line takes the
    /// first-line indent). Persisted rather than derived so a section that
    /// carries a half-finished paragraph in at its front keeps that
    /// continuation line flush left.
    pub(crate) block_paragraph_start: [bool; MAX_READER_BLOCKS],
    pub(crate) block_count: usize,
    pub(crate) pages: [PageRecord; MAX_READER_PAGES],
    pub(crate) page_spine: [u16; MAX_READER_PAGES],
    /// Where each page starts in its spine item's logical content stream.
    /// Together with `page_spine` this is the page's `ContentAnchor`, kept
    /// as two arrays because that is how the rest of the page state is kept.
    pub(crate) page_offset: [u32; MAX_READER_PAGES],
    pub(crate) page_count: usize,
    type_settings: TypeSettings,
    /// Whether the current layout paginates into the portrait page box.
    portrait: bool,
    /// Whether `custom_font_faces` holds the faces of a pack, the one whose
    /// identity is `custom_font_identity`.
    custom_font_available: bool,
    /// Image display mode (`0 = display`, `1 = placeholder`, `2 = suppress`).
    image_mode: u8,
    custom_font_identity: u64,
    /// The name of one pack, the one at `custom_font_name_pack` in the list.
    custom_font_name: String<MAX_CUSTOM_FONT_NAME>,
    custom_font_name_pack: u8,
    custom_font_faces: [proto::font_pack::FontPackFaceRecord; MAX_CUSTOM_FONT_FACES],
    custom_font_face_count: usize,
    /// The card's packs in file name order. `TypeSettings::pack` counts
    /// into these.
    font_pack_ids: [u64; MAX_FONT_PACKS],
    font_pack_files: [FontPackFile; MAX_FONT_PACKS],
    font_pack_count: u8,
    /// Numbers the list. Moves when a place in it is lost, since a command
    /// sent before that names its pack by the list the app knew.
    font_list: u8,
    /// The places that kept their pack when `font_list` last moved.
    font_list_kept: u8,
    /// The layout's pack left its place after the layout was adopted, so
    /// page numbers counted in it name nothing the store can look up.
    layout_pack_lost: bool,
    /// The scan behind the list read every file in the folder. Until one
    /// has, a pack missing from the list may still be on the card.
    font_list_whole: bool,
    /// The identity in the saved state of a pack a partial list does not
    /// hold. Saves go on naming it while the app shows Literata.
    unlisted_font_pack: Option<u64>,
}

/// A bit for each place in a list of `count` font packs.
const fn font_places(count: u8) -> u8 {
    ((1u16 << count) - 1) as u8
}

impl ReaderStore {
    /// The boot value of the `SD_LIBRARY` static. Every byte of this const
    /// must be zero (enums by zero-discriminant variants, records by the
    /// `ZERO_*` stand-ins) so the linker keeps the ~52 KB static in .bss:
    /// one non-zero byte anywhere moves the whole struct into .data, which
    /// costs a flash image copy of the full size plus a boot-time memcpy.
    /// [`Self::init_runtime_defaults`] restores the handful of non-zero
    /// defaults in place, immediately after the cell is taken.
    // No `Default`, deliberately: this struct is ~52 KB and lives in a static
    // initialised in place. `ReaderStore::default()` would materialise it by
    // value, which is the shape that overflowed the 42 KB stack during B4.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self {
            status: LibraryScanStatus::NotScanned,
            total: 0,
            window: [const { LibraryBookEntry::new() }; LIBRARY_WINDOW],
            window_start: 0,
            window_len: 0,
            catalog_epoch: 0,
            title_index_snapshot: None,
            title_overlays: heapless::Vec::new(),
            title_index_revision: 0,
            title_index_requested: false,
            title_folder_range: None,
            title_fallback_pending: false,
            title_fallback_anchor: None,
            title_catalog_stale: false,
            title_refresh_requested: false,
            title_reland_owed: false,
            unbacked_row: None,
            browse: Browse::root(),
            folder_rows: [const { FolderRow::new() }; LIBRARY_WINDOW],
            folder_start: 0,
            folder_len: 0,
            folder_checkpoints: [const { None }; FOLDER_CHECKPOINTS],
            folder_checkpoint_next: 0,
            browse_epoch: 0,
            folder_counts: upload_store::library::RowCounts {
                shelf_books: 0,
                root_books: 0,
                shelf_folders: 0,
            },
            active_entry: LibraryBookEntry::new(),
            active_root: None,
            active_path: String::new(),
            active_copy_id: None,
            active_index: None,
            active_reader_handle: None,
            current_index: None,
            loaded_index: None,
            loaded_handle: None,
            loaded_epoch: 0,
            loaded_chapter: 0,
            loaded_identity: (0, 0),
            reading_index: None,
            reading_identity: (0, 0),
            loaded_root: None,
            loaded_path: String::new(),
            loaded_copy_id: None,
            reader_status: BookLoadStatus::Empty,
            title: String::new(),
            author: String::new(),
            fault: ReaderFault::Unknown,
            cache_key: String::new(),
            cached_spine: 0,
            section_partial: false,
            section_ends_spine: false,
            book_total_pages: 0,
            current_section_start_page: 0,
            current_section_page_count: 0,
            book_cache_ready: false,
            book_cache_partial: false,
            book_has_images: false,
            cover_settled: false,
            image_note: ImageNote::NOTHING,
            layout_bound_unmet: false,
            kerning_degraded: false,
            book_sections: SectionTable::new(),
            toc_text: [0; MAX_SD_TOC_TEXT_BYTES],
            toc_text_len: 0,
            toc: [ZERO_TOC_RECORD; MAX_SD_TOC_ITEMS],
            toc_page: [0; MAX_SD_TOC_ITEMS],
            toc_page_known: [false; MAX_SD_TOC_ITEMS],
            toc_count: 0,
            toc_total: 0,
            text_holds_toc: false,
            toc_window_start: 0,
            toc_window_len: 0,
            toc_sparse_indices: [0; TOC_SPARSE_CAPACITY],
            toc_sparse_len: 0,
            chapter_start: [0; MAX_BOOK_SECTIONS],
            chapter_start_ready: false,
            chapter_start_section_count: 0,
            chapter_start_token: (0, 0, 0, 0),
            chapter_subsections: [0; MAX_SD_CHAPTER_SUBSECTIONS / 8],
            current_chapter: 0,
            current_chapter_title: String::new(),
            current_chapter_source: (0, 0),
            text: [0; MAX_READER_TEXT_BYTES],
            text_len: 0,
            blocks: [ZERO_BLOCK_RECORD; MAX_READER_BLOCKS],
            block_styles: [FontStyle::Regular; MAX_READER_BLOCKS],
            block_spine: [0; MAX_READER_BLOCKS],
            block_page_break_before: [false; MAX_READER_BLOCKS],
            block_offset: [0; MAX_READER_BLOCKS],
            block_paragraph_end: [false; MAX_READER_BLOCKS],
            block_paragraph_start: [false; MAX_READER_BLOCKS],
            block_count: 0,
            pages: [EMPTY_PAGE_RECORD; MAX_READER_PAGES],
            page_spine: [0; MAX_READER_PAGES],
            page_offset: [0; MAX_READER_PAGES],
            page_count: 0,
            type_settings: ZERO_TYPE_SETTINGS,
            portrait: false,
            custom_font_available: false,
            image_mode: 0,
            custom_font_identity: 0,
            custom_font_name: String::new(),
            custom_font_name_pack: 0,
            custom_font_faces: [proto::font_pack::FontPackFaceRecord::EMPTY; MAX_CUSTOM_FONT_FACES],
            custom_font_face_count: 0,
            font_pack_ids: [0; MAX_FONT_PACKS],
            font_pack_files: [FontPackFile {
                bytes: [0; FontPackFile::MAX_BYTES],
                len: 0,
            }; MAX_FONT_PACKS],
            font_pack_count: 0,
            font_list: 0,
            font_list_kept: 0,
            layout_pack_lost: false,
            font_list_whole: false,
            unlisted_font_pack: None,
        }
    }

    /// Restore the non-zero defaults the all-zero [`Self::new`] const cannot
    /// carry, mutating the static in place (never a stack copy of the ~52 KB
    /// store). Called exactly once, right after `SD_LIBRARY.take()`, so no
    /// reader ever observes the `ZERO_*` stand-ins: the
    /// default type settings, the -1 spine sentinel in unused TOC slots, the
    /// Justify align of unused blocks, and the paragraph-end default that
    /// `clear_lines` also maintains.
    pub fn init_runtime_defaults(&mut self) {
        self.type_settings = TypeSettings::DEFAULT;
        self.custom_font_name_pack = NO_FONT_PACK;
        for record in self.toc.iter_mut() {
            *record = EMPTY_TOC_RECORD;
        }
        for record in self.blocks.iter_mut() {
            *record = EMPTY_BLOCK_RECORD;
        }
        for end in self.block_paragraph_end.iter_mut() {
            *end = true;
        }
    }

    /// A 64-bit digest of every byte of state the store holds: the catalog
    /// window and active entry, the loaded book's index, seed run, TOC and
    /// chapter map, the resident section's page and block records and text,
    /// the layout, the custom font pack, and the rest. Everything a reading
    /// page draws from the store is in here, and so is a good deal it never
    /// reads, so equal digests say the store has not changed in any way
    /// that could move a pixel, and unequal ones only cost a fresh render.
    ///
    /// Each 32-bit word (or smaller value) of the derived `Hash` stream
    /// steps the state through `(state ^ word) * odd`, then a rotate. For a
    /// given word that step is a bijection of the state, so two stores
    /// whose streams differ in a single word always digest differently;
    /// wider differences collide with odds near 2^-64. About 50 KB, around
    /// a millisecond or two on the C3.
    pub fn fingerprint(&self) -> u64 {
        let mut hasher = StoreHasher(STORE_HASH_SEED);
        core::hash::Hash::hash(self, &mut hasher);
        core::hash::Hasher::finish(&hasher)
    }

    /// A 64-bit digest of what a reading page with no overlay reads from the
    /// store to draw `global_page`. For a page the store could draw ahead
    /// when one digest was taken, an equal digest later means the same frame.
    /// The inputs are listed by hand: a draw that reads a new field adds it.
    pub fn page_fingerprint(&self, global_page: u32) -> u64 {
        use core::hash::Hash;
        let mut hasher = StoreHasher(STORE_HASH_SEED);
        // What decides that the page is drawn, and not a plate or an error.
        self.loaded_index.hash(&mut hasher);
        self.loaded_handle.hash(&mut hasher);
        self.reader_status.hash(&mut hasher);
        self.type_settings.hash(&mut hasher);
        self.portrait.hash(&mut hasher);
        self.text_holds_toc.hash(&mut hasher);
        self.section_partial.hash(&mut hasher);
        // What sends the draw to the card: images that are shown, and the
        // SD typeface with the faces it draws from.
        self.image_mode.hash(&mut hasher);
        self.book_has_images.hash(&mut hasher);
        self.custom_font_available.hash(&mut hasher);
        self.custom_font_identity.hash(&mut hasher);
        self.custom_font_faces[..self.custom_font_face_count.min(MAX_CUSTOM_FONT_FACES)]
            .hash(&mut hasher);
        // The pack the layout names: which one it is and the file it opens.
        self.font_pack_identity(self.type_settings.pack)
            .hash(&mut hasher);
        self.font_pack_file(self.type_settings.pack)
            .hash(&mut hasher);
        // The resident window and the page counter's chapter position.
        self.current_section_start_page.hash(&mut hasher);
        self.current_section_page_count.hash(&mut hasher);
        self.page_count.hash(&mut hasher);
        self.chapter_page_position(global_page).hash(&mut hasher);
        // The page record as `ReaderPagePlan` picks it. The book's page
        // total enters only where it clamps the page asked for.
        let total = if self.book_total_pages > 0 {
            self.book_total_pages
        } else {
            self.page_count as u32
        };
        let local = self.local_page_for_global(global_page.min(total.saturating_sub(1)));
        local.hash(&mut hasher);
        let Some(page) = self.pages[..self.page_count.min(MAX_READER_PAGES)].get(local) else {
            // A page past the records is laid out from the blocks, any of
            // which can then move it, under the book's page total.
            self.book_total_pages.hash(&mut hasher);
            self.block_count.hash(&mut hasher);
            for index in 0..self.block_count.min(MAX_READER_BLOCKS) {
                self.hash_block(index, &mut hasher);
            }
            return core::hash::Hasher::finish(&hasher);
        };
        page.hash(&mut hasher);
        let suppress_opening_indent = page.first_block > 0
            && ui::reading::suppresses_following_indent(self, usize::from(page.first_block) - 1);
        suppress_opening_indent.hash(&mut hasher);
        for offset in 0..usize::from(page.block_count) {
            // The draw stops at the first block outside the live range.
            if !self.hash_block(usize::from(page.first_block) + offset, &mut hasher) {
                break;
            }
        }
        core::hash::Hasher::finish(&hasher)
    }

    /// Everything the page draw reads of block `index`, through the
    /// accessors it reads them by. False for a block outside the live range.
    /// The draw reads nothing else about such a block.
    fn hash_block(&self, index: usize, hasher: &mut StoreHasher) -> bool {
        use core::hash::Hash;
        use ui::reading::ReadingBlocks;
        let record = self.block(index);
        record.hash(hasher);
        if record.is_none() {
            return false;
        }
        self.block_style(index).hash(hasher);
        self.page_break_before(index).hash(hasher);
        self.paragraph_end(index).hash(hasher);
        self.paragraph_start(index).hash(hasher);
        ReaderStore::block_text(self, index).hash(hasher);
        true
    }

    /// Declare one pack with its faces and name resident, or no pack. What
    /// the built-in custom typeface and a card with a lone pack come to.
    pub fn set_custom_font(
        &mut self,
        name: Option<&str>,
        identity: u64,
        faces: &[proto::font_pack::FontPackFaceRecord],
    ) -> u8 {
        let Some(name) = name else {
            return self.set_font_packs(&[]);
        };
        // The built-in custom typeface has no face records and no file.
        let file = if faces.is_empty() {
            FontPackFile::default()
        } else {
            FontPackFile::new(proto::font_pack::FONT_PACK_FILE).unwrap_or_default()
        };
        let kept = self.set_font_packs(&[FontPackEntry { identity, file }]);
        self.set_font_pack_faces(identity, faces);
        self.set_font_pack_name(0, name);
        kept
    }

    /// Replace the pack list, at most [`MAX_FONT_PACKS`] long. The result
    /// has a bit set for each place that names the same pack as before.
    /// The resident faces stay. They count only while the layout's pack is
    /// the one they came from.
    pub fn set_font_packs(&mut self, packs: &[FontPackEntry]) -> u8 {
        let count = packs.len().min(MAX_FONT_PACKS);
        let mut kept = 0u8;
        for (at, pack) in packs[..count].iter().enumerate() {
            if at < usize::from(self.font_pack_count) && self.font_pack_ids[at] == pack.identity {
                kept |= 1 << at;
            }
        }
        if kept != font_places(self.font_pack_count) {
            self.font_list = self.font_list.wrapping_add(1);
            self.font_list_kept = kept;
            let pack = self.type_settings.pack;
            self.layout_pack_lost |= self.type_settings.family == display::font::FontFamily::Custom
                && pack < self.font_pack_count
                && kept >> pack & 1 == 0;
        }
        let name_kept = usize::from(self.custom_font_name_pack) < count
            && kept & (1 << self.custom_font_name_pack) != 0;
        if !name_kept {
            self.custom_font_name.clear();
            self.custom_font_name_pack = NO_FONT_PACK;
        }
        self.font_pack_ids = [0; MAX_FONT_PACKS];
        self.font_pack_files = [FontPackFile::default(); MAX_FONT_PACKS];
        for (at, pack) in packs[..count].iter().enumerate() {
            self.font_pack_ids[at] = pack.identity;
            self.font_pack_files[at] = pack.file;
        }
        self.font_pack_count = count as u8;
        if count == 0 {
            self.clear_font_pack_faces();
        }
        kept
    }

    /// The number of the pack list, for [`Self::font_place_kept`].
    pub fn font_list(&self) -> u8 {
        self.font_list
    }

    /// Whether place `pack` in the list numbered `list` still names the pack
    /// it named there. Only the last change is known, so a place in any
    /// older list counts as lost.
    pub fn font_place_kept(&self, list: u8, pack: u8) -> bool {
        list == self.font_list
            || (list.wrapping_add(1) == self.font_list
                && usize::from(pack) < MAX_FONT_PACKS
                && self.font_list_kept >> pack & 1 != 0)
    }

    /// Whether the layout is still the one set in a pack that has since left
    /// its place. Adopting any layout ends it.
    pub fn layout_pack_lost(&self) -> bool {
        self.layout_pack_lost
    }

    /// Whether a pack missing from the list is known to be off the card.
    pub fn font_list_whole(&self) -> bool {
        self.font_list_whole
    }

    pub fn set_font_list_whole(&mut self, whole: bool) {
        self.font_list_whole = whole;
    }

    /// The saved pack that saves go on naming, though the list lacks it.
    pub fn unlisted_font_pack(&self) -> Option<u64> {
        self.unlisted_font_pack
    }

    pub fn set_unlisted_font_pack(&mut self, identity: Option<u64>) {
        self.unlisted_font_pack = identity;
    }

    /// The answer of [`Self::set_font_packs`] for a list left as it is.
    pub fn every_font_place(&self) -> u8 {
        font_places(self.font_pack_count)
    }

    /// Make `faces` the resident faces, read from the pack `identity`.
    pub fn set_font_pack_faces(
        &mut self,
        identity: u64,
        faces: &[proto::font_pack::FontPackFaceRecord],
    ) {
        let keyed = self.custom_font_identity();
        self.custom_font_available = true;
        self.custom_font_identity = identity;
        self.custom_font_face_count = faces.len().min(MAX_CUSTOM_FONT_FACES);
        self.custom_font_faces =
            [proto::font_pack::FontPackFaceRecord::EMPTY; MAX_CUSTOM_FONT_FACES];
        self.custom_font_faces[..self.custom_font_face_count]
            .copy_from_slice(&faces[..self.custom_font_face_count]);
        // Pages measured before these faces arrived are not this pack's.
        if self.custom_font_identity() != keyed {
            self.drop_page_coverage();
        }
    }

    fn clear_font_pack_faces(&mut self) {
        self.custom_font_available = false;
        self.custom_font_identity = 0;
        self.custom_font_face_count = 0;
        self.custom_font_faces =
            [proto::font_pack::FontPackFaceRecord::EMPTY; MAX_CUSTOM_FONT_FACES];
    }

    /// Keep `name` as the name of the pack at `pack`. An empty name is kept
    /// too, so a pack whose name cannot be read is not asked again.
    pub fn set_font_pack_name(&mut self, pack: u8, name: &str) {
        self.custom_font_name.clear();
        let _ = self.custom_font_name.push_str(name);
        self.custom_font_name_pack = pack;
    }

    /// Whether the resident name is the name of the pack at `pack`.
    pub fn font_pack_name_is_for(&self, pack: u8) -> bool {
        self.custom_font_name_pack == pack && pack < self.font_pack_count
    }

    /// The name of the pack at `pack`, or nothing while another pack's name
    /// is the resident one.
    pub fn font_pack_name(&self, pack: u8) -> &str {
        if self.font_pack_name_is_for(pack) {
            self.custom_font_name.as_str()
        } else {
            ""
        }
    }

    pub fn font_pack_count(&self) -> u8 {
        self.font_pack_count
    }

    /// The identity in the header of the pack at `pack`, or zero past the
    /// end of the list.
    pub fn font_pack_identity(&self, pack: u8) -> u64 {
        if pack < self.font_pack_count {
            self.font_pack_ids[usize::from(pack)]
        } else {
            0
        }
    }

    /// Where in the list the pack with this header identity is.
    pub fn font_pack_index(&self, identity: u64) -> Option<u8> {
        self.font_pack_ids[..usize::from(self.font_pack_count)]
            .iter()
            .position(|known| *known == identity && identity != 0)
            .map(|at| at as u8)
    }

    /// The pack at `pack` in the list.
    pub fn font_pack_entry(&self, pack: u8) -> Option<FontPackEntry> {
        (pack < self.font_pack_count).then(|| FontPackEntry {
            identity: self.font_pack_ids[usize::from(pack)],
            file: self.font_pack_files[usize::from(pack)],
        })
    }

    /// Where in the list the pack read from the file `name` is.
    pub fn font_pack_with_file(&self, name: &str) -> Option<u8> {
        self.font_pack_files[..usize::from(self.font_pack_count)]
            .iter()
            .position(|file| file.as_str() == name)
            .map(|at| at as u8)
    }

    /// The file of the pack at `pack`. `None` past the end of the list and
    /// for the built-in custom typeface.
    pub fn font_pack_file(&self, pack: u8) -> Option<&str> {
        let file = self.font_pack_files[..usize::from(self.font_pack_count)]
            .get(usize::from(pack))?
            .as_str();
        (!file.is_empty()).then_some(file)
    }

    /// The file the layout's typeface is read from, when it is an SD pack.
    pub fn custom_font_file(&self) -> Option<&str> {
        (self.type_settings.family == display::font::FontFamily::Custom)
            .then(|| self.font_pack_file(self.type_settings.pack))
            .flatten()
    }

    /// Whether the faces of the layout's pack are resident, so a page set
    /// in it can be measured and drawn.
    pub fn custom_font_available(&self) -> bool {
        self.custom_font_available
            && self.custom_font_identity != 0
            && self.custom_font_identity == self.font_pack_identity(self.type_settings.pack)
    }

    /// The pack whose faces the layout needs and the store does not hold.
    pub fn custom_font_faces_wanted(&self) -> Option<u8> {
        let pack = self.type_settings.pack;
        (self.type_settings.family == display::font::FontFamily::Custom
            && pack < self.font_pack_count
            && !self.custom_font_available())
        .then_some(pack)
    }

    /// The resident name, whichever pack it belongs to. See
    /// [`Self::font_pack_name`].
    pub fn custom_font_name(&self) -> &str {
        self.custom_font_name.as_str()
    }

    /// The key of stored pagination and the font caches for the layout's
    /// pack: `ui::custom_font::layout_identity` of its header identity,
    /// which moves when an SD face is measured differently. Zero under a
    /// built-in family, whose pages no pack can move, and zero while the
    /// pack's faces are not resident, so nothing measured without them is
    /// stored as the pack's.
    pub fn custom_font_identity(&self) -> u64 {
        if self.custom_font_available() {
            self.custom_font_identity_for(self.type_settings)
        } else {
            0
        }
    }

    /// What [`Self::custom_font_identity`] is once the store is in
    /// `settings` with its pack's faces read.
    pub fn custom_font_identity_for(&self, settings: TypeSettings) -> u64 {
        let raw = if settings.family == display::font::FontFamily::Custom {
            self.font_pack_identity(settings.pack)
        } else {
            0
        };
        if raw == 0 {
            0
        } else {
            ui::custom_font::layout_identity(raw)
        }
    }

    /// A face of the layout's pack. None while the resident faces are
    /// another pack's, whose offsets mean nothing in this pack's file.
    pub fn custom_font_face(
        &self,
        size_px: u8,
        style: u8,
    ) -> Option<proto::font_pack::FontPackFaceRecord> {
        if !self.custom_font_available() {
            return None;
        }
        self.custom_font_faces[..self.custom_font_face_count]
            .iter()
            .copied()
            .find(|face| face.size_px == size_px && face.style == style)
    }

    pub fn type_settings(&self) -> TypeSettings {
        self.type_settings
    }

    pub fn portrait(&self) -> bool {
        self.portrait
    }

    pub fn page_box(&self) -> ui::reading::PageBox {
        ui::reading::PageBox::for_layout(self.portrait, self.type_settings.margins)
    }

    /// Adopt a new reading layout — type settings plus the page box — and
    /// drop the in-RAM section window's page coverage, so the next
    /// open/extend reloads the section under the new layout (a size or
    /// orientation change rebuilds it from the EPUB) instead of serving
    /// pages paginated under the old one. False when the layout in hand is
    /// already this one and stays as it is.
    pub fn set_layout(&mut self, settings: TypeSettings, portrait: bool) -> bool {
        if self.type_settings == settings && self.portrait == portrait && !self.layout_pack_lost {
            return false;
        }
        self.layout_pack_lost = false;
        self.type_settings = settings;
        self.portrait = portrait;
        self.drop_page_coverage();
        true
    }

    /// Forget which pages the section window holds, so the next open or
    /// extend loads the section again.
    fn drop_page_coverage(&mut self) {
        self.forget_settled_images();
        self.page_count = 0;
        self.current_section_page_count = 0;
    }

    pub fn clear_catalog(&mut self) {
        self.invalidate_title_index();
        self.stop_title_index_request();
        self.title_fallback_pending = false;
        self.title_fallback_anchor = None;
        self.title_catalog_stale = false;
        self.title_reland_owed = false;
        self.total = 0;
        self.window_start = 0;
        self.window_len = 0;
        self.active_index = None;
        self.current_index = None;
        // The rows the reader is looking at came off the card the catalog is
        // being rebuilt from, so they are as stale as it is. Where the reader
        // is stays: a locator outlives a rescan, and a folder that went away
        // fails its next listing rather than showing another folder's rows.
        self.clear_folder_page();
        // Every catalog replacement starts here, so this is the one place the
        // epoch has to move. Wrapping is harmless: a row command in flight
        // across 2^32 catalog rebuilds is not a case worth a wider counter.
        self.catalog_epoch = self.catalog_epoch.wrapping_add(1);
        self.unbacked_row = None;
    }

    pub fn title_index_snapshot(&self) -> Option<[u8; crate::title_index_disk::SNAPSHOT_BYTES]> {
        self.title_index_snapshot
    }

    pub fn set_title_index_snapshot(
        &mut self,
        snapshot: [u8; crate::title_index_disk::SNAPSHOT_BYTES],
    ) {
        self.title_index_snapshot = Some(snapshot);
        self.title_overlays.clear();
        self.title_index_requested = false;
    }

    /// Roll back a tentative index adoption without changing the catalog
    /// revision. The new, already-built index can be retried later.
    pub fn restore_title_index_after_failed_adoption(
        &mut self,
        snapshot: Option<[u8; crate::title_index_disk::SNAPSHOT_BYTES]>,
        overlays: heapless::Vec<crate::title_index_disk::TitleOverlay, LIBRARY_WINDOW>,
    ) {
        self.title_index_snapshot = snapshot;
        self.title_overlays = overlays;
        self.title_index_requested = true;
    }

    pub fn title_overlays(
        &self,
    ) -> &heapless::Vec<crate::title_index_disk::TitleOverlay, LIBRARY_WINDOW> {
        &self.title_overlays
    }

    /// Preserve a checked old run after confirmed title-field writes.
    /// A background rebuild still owes a snapshot for the new catalog.
    pub fn set_title_overlay(
        &mut self,
        snapshot: [u8; crate::title_index_disk::SNAPSHOT_BYTES],
        overlays: heapless::Vec<crate::title_index_disk::TitleOverlay, LIBRARY_WINDOW>,
    ) {
        self.title_index_snapshot = Some(snapshot);
        self.title_overlays = overlays;
        self.title_index_requested = true;
    }

    pub fn title_index_revision(&self) -> u32 {
        self.title_index_revision
    }

    pub fn title_index_requested(&self) -> bool {
        self.title_index_requested
    }

    pub fn request_title_index(&mut self) {
        self.title_index_requested = true;
    }

    pub fn stop_title_index_request(&mut self) {
        self.title_index_requested = false;
    }

    /// Retire the cached proof before a catalog write that can have landed
    /// even when the card reports failure.
    pub fn invalidate_title_index(&mut self) {
        self.title_index_revision = self.title_index_revision.wrapping_add(1);
        self.title_index_snapshot = None;
        self.title_overlays.clear();
        self.title_folder_range = None;
    }

    /// Retire every row address before a title write can reorder the folder.
    pub fn title_write_started(&mut self) {
        self.invalidate_title_index();
        self.request_title_index();
        self.title_reland_owed = true;
        self.browse_epoch = self.browse_epoch.wrapping_add(1);
        self.clear_folder_page();
    }

    pub fn title_reland_owed(&self) -> bool {
        self.title_reland_owed
    }

    pub fn finish_title_reland(&mut self) {
        self.title_reland_owed = false;
    }

    pub fn title_fallback_pending(&self) -> bool {
        self.title_fallback_pending
    }

    pub fn title_fallback_anchor(&self) -> Option<&FolderRow> {
        self.title_fallback_anchor.as_ref()
    }

    /// The selected physical row is only an anchor if it was still resident
    /// when the proof failed. On a distant page crossing, reselect the top
    /// rather than transfer its old numeric position to another book.
    pub fn title_page_corrupt(&mut self, anchor: Option<FolderRow>) {
        self.invalidate_title_index();
        self.request_title_index();
        self.retire_browse_addresses();
        self.title_fallback_pending = true;
        self.title_fallback_anchor = anchor;
    }

    pub fn set_title_fallback_pending(&mut self, pending: bool) {
        self.title_fallback_pending = pending;
        if !pending {
            self.title_fallback_anchor = None;
        }
    }

    pub fn restore_title_fallback_after_failed_relist(&mut self, anchor: Option<FolderRow>) {
        self.title_fallback_pending = true;
        self.title_fallback_anchor = anchor;
    }

    pub fn title_folder_range(&self) -> Option<(u16, u16)> {
        self.title_folder_range
    }

    pub fn set_title_folder_range(&mut self, range: Option<(u16, u16)>) {
        self.title_folder_range = range;
    }

    pub fn title_catalog_stale(&self) -> bool {
        self.title_catalog_stale
    }

    pub fn set_title_catalog_stale(&mut self, stale: bool) {
        self.title_catalog_stale = stale;
    }

    /// Ask for one refresh per observed stale catalog. A failed scan does not
    /// repeatedly queue itself; a later successful catalog replacement resets
    /// the request marker.
    pub fn request_stale_catalog_refresh(&mut self) -> bool {
        if self.title_catalog_stale && !self.title_refresh_requested {
            self.title_refresh_requested = true;
            true
        } else {
            false
        }
    }

    pub fn finish_stale_catalog_refresh(&mut self) {
        self.title_refresh_requested = false;
    }

    pub fn stale_catalog_refresh_requested(&self) -> bool {
        self.title_refresh_requested
    }

    pub fn mark_stale_catalog_refresh_requested(&mut self) {
        self.title_refresh_requested = true;
    }

    /// Retire row addresses while retaining the physical folder and cursor.
    pub fn retire_browse_addresses(&mut self) {
        self.browse_epoch = self.browse_epoch.wrapping_add(1);
        self.clear_folder_page();
    }

    /// A freshly populated replacement page already contains the new rows.
    pub fn retire_browse_addresses_after_relist(&mut self) {
        self.browse_epoch = self.browse_epoch.wrapping_add(1);
    }

    /// Record that the card does not hold row `index`'s book, until the
    /// catalog is next replaced.
    pub fn mark_unbacked(&mut self, index: usize) {
        self.unbacked_row = Some(index);
    }

    /// Whether row `index` is one the card was seen not to hold.
    pub fn is_unbacked(&self, index: usize) -> bool {
        self.unbacked_row == Some(index)
    }

    /// The catalog generation the resident rows belong to.
    pub fn catalog_epoch(&self) -> u32 {
        self.catalog_epoch
    }

    pub fn catalog_count(&self) -> usize {
        self.total as usize
    }

    pub fn catalog_count_u16(&self) -> u16 {
        self.total
    }

    pub fn set_catalog_total(&mut self, total: u16) {
        self.total = total;
    }

    pub fn catalog_is_empty(&self) -> bool {
        self.total == 0
    }

    /// The resident list window and its absolute start, for the Library view.
    pub fn catalog_window(&self) -> &[LibraryBookEntry] {
        &self.window[..self.window_len]
    }

    /// Begin filling a fresh window at `start`; `push_window_entry` appends.
    pub fn begin_window(&mut self, start: usize) {
        self.window_start = start;
        self.window_len = 0;
    }

    pub fn push_window_entry(
        &mut self,
        display_name: &str,
        byte_size: u32,
        source_hash: u32,
        label_override: Option<&str>,
    ) {
        if self.window_len >= self.window.len() {
            return;
        }
        let slot = self.window_len;
        fill_entry(
            &mut self.window[slot],
            display_name,
            byte_size,
            source_hash,
            label_override,
        );
        self.window_len += 1;
    }

    /// Where the reader is in the folder tree.
    pub fn browse(&self) -> &Browse {
        &self.browse
    }

    pub fn browse_mut(&mut self) -> &mut Browse {
        &mut self.browse
    }

    /// The resident folder listing and its absolute start, for the Library
    /// view. Mirrors [`ReaderStore::catalog_window`].
    pub fn folder_rows(&self) -> &[FolderRow] {
        &self.folder_rows[..self.folder_len]
    }

    pub fn folder_start(&self) -> usize {
        self.folder_start
    }

    /// The generation of the position the resident rows were counted in.
    pub fn browse_epoch(&self) -> u32 {
        self.browse_epoch
    }

    /// Take browsing somewhere the reader did not ask to go, retiring every
    /// row number picked before it.
    ///
    /// Wrapping is harmless: a row command in flight across 2^32 forced
    /// repositions is not a case worth a wider counter, which is the same
    /// trade `clear_catalog` makes.
    pub fn reposition_browse(&mut self) {
        self.browse.reset();
        self.title_fallback_pending = false;
        self.title_fallback_anchor = None;
        self.title_folder_range = None;
        self.set_folder_counts(upload_store::library::RowCounts::default());
        self.clear_folder_page();
        self.browse_epoch = self.browse_epoch.wrapping_add(1);
    }

    /// Where browsing is, kept so a move that fails can be put back.
    ///
    /// A move that reports failure means standstill to everything that reads
    /// it, and the app keeps its own depth and rows on that word. A recovery
    /// that quietly left this store somewhere else would make the two halves
    /// describe different folders, with the screen naming one and every later
    /// command landing on the other. So a move either lands or comes back
    /// here.
    pub fn browse_checkpoint(&self) -> BrowseCheckpoint {
        BrowseCheckpoint {
            browse: self.browse.clone(),
            counts: self.folder_counts,
            title_range: self.title_folder_range,
            title_revision: self.title_index_revision,
        }
    }

    /// Put browsing back where [`ReaderStore::browse_checkpoint`] found it.
    ///
    /// The resident rows go rather than being restored with it: they are read
    /// again on the next render, and what has to come back is the position
    /// they are read from.
    pub fn restore_browse(&mut self, point: BrowseCheckpoint) {
        self.browse = point.browse;
        self.folder_counts = point.counts;
        // Do not restore an indexed range after its proof was retired.
        self.title_folder_range = if point.title_revision == self.title_index_revision
            && self.title_index_snapshot.is_some()
        {
            point.title_range
        } else {
            None
        };
        self.clear_folder_page();
    }

    /// A failed move rolls back its physical folder, but not any index
    /// invalidation discovered while listing the destination. If that
    /// invalidation retired browse addresses, the app still holds the old
    /// epoch: fence the rolled-back folder until a background relist
    /// publishes its new cursor and epoch. A bare RowFailed cannot do so.
    pub fn restore_browse_after_failed_move(&mut self, point: BrowseCheckpoint, prior_epoch: u32) {
        let ordering_changed = self.browse_epoch != prior_epoch;
        self.restore_browse(point);
        if ordering_changed {
            // No physical selection is known here: Browse::selection can
            // lag the app's cursor, and a filename-order rank is not a
            // title-order rank. The relist will start at the top.
            self.restore_title_fallback_after_failed_relist(None);
        }
    }

    /// How many rows of each region the current listing holds.
    pub fn folder_counts(&self) -> upload_store::library::RowCounts {
        self.folder_counts
    }

    pub fn set_folder_counts(&mut self, counts: upload_store::library::RowCounts) {
        self.folder_counts = counts;
    }

    /// True when the loaded page already covers `[start, start+len)`, so the
    /// firmware can skip a re-read while scrolling inside it.
    pub fn folder_covers(&self, start: usize, len: usize) -> bool {
        self.folder_len > 0
            && start >= self.folder_start
            && start + len <= self.folder_start + self.folder_len
    }

    /// Begin filling a fresh folder page at `start`; `push_folder_row`
    /// appends.
    pub fn begin_folder_page(&mut self, start: usize) {
        self.folder_start = start;
        self.folder_len = 0;
    }

    pub fn push_folder_row(
        &mut self,
        name: &str,
        alias: embedded_sdmmc::ShortFileName,
        is_dir: bool,
        size: u32,
        at: proto::library_path::BookRoot,
    ) {
        if self.folder_len >= self.folder_rows.len() {
            return;
        }
        let slot = &mut self.folder_rows[self.folder_len];
        slot.name.clear();
        let _ = slot.name.push_str(name);
        slot.display_label.clear();
        slot.series.clear();
        slot.title_suffix.clear();
        slot.volume.clear();
        slot.title_len = 0;
        if !is_dir {
            derive_catalog_label(name, &mut slot.display_label);
        }
        slot.alias = alias;
        slot.is_dir = is_dir;
        slot.size = size;
        slot.at = at;
        self.folder_len += 1;
    }

    /// Replace the last book's provisional filename label with its persisted
    /// title. The original filesystem name remains untouched.
    pub fn set_last_folder_label(&mut self, label: &str) {
        if let Some(slot) = self
            .folder_len
            .checked_sub(1)
            .and_then(|index| self.folder_rows.get_mut(index))
        {
            if !slot.is_dir {
                slot.display_label.clear();
                for ch in label.chars() {
                    if slot.display_label.push(ch).is_err() {
                        break;
                    }
                }
            }
        }
    }

    /// Enrich a verified, title-indexed row without ever modifying its
    /// physical address or the title-based sort key.
    pub fn set_last_folder_metadata(
        &mut self,
        series: &str,
        title_suffix: &str,
        volume: &str,
        title_len: u8,
    ) {
        if let Some(slot) = self
            .folder_len
            .checked_sub(1)
            .and_then(|index| self.folder_rows.get_mut(index))
        {
            if !slot.is_dir {
                slot.series.clear();
                slot.title_suffix.clear();
                slot.volume.clear();
                let _ = slot.series.push_str(series);
                let _ = slot.title_suffix.push_str(title_suffix);
                let _ = slot.volume.push_str(volume);
                slot.title_len = title_len;
            }
        }
    }

    /// The row at absolute index `index`, or `None` when the resident page
    /// does not reach it. A press acts through this, so a row the page never
    /// covered is a press that does nothing rather than one that acts on a
    /// neighbour.
    pub fn folder_row(&self, index: usize) -> Option<&FolderRow> {
        let offset = index.checked_sub(self.folder_start)?;
        self.folder_rows().get(offset)
    }

    /// Whether `row` of the folder being browsed is the book `book_id` names
    /// for the reader, matched by root, locator and size. The loaded book
    /// answers before the staged one, because staging another row for an
    /// open leaves the old book loaded until that open lands.
    pub fn folder_row_is_reading_book(&self, row: &FolderRow, book_id: u32) -> bool {
        if row.is_dir {
            return false;
        }
        let open = if self.loaded_book_identity(book_id).is_some() {
            self.loaded_book_snapshot()
        } else {
            self.reading_book_identity(book_id).and_then(|identity| {
                self.active_book_snapshot().filter(|staged| {
                    staged.identity == identity
                        && self.active_reader_handle == Self::selected_book_index(book_id)
                })
            })
        };
        let Some(open) = open else {
            return false;
        };
        let folder = self.browse.path().as_str();
        let in_folder = match open.path.strip_suffix(row.name.as_str()) {
            Some(rest) if folder.is_empty() => rest.is_empty(),
            Some(rest) => rest
                .strip_suffix(proto::library_path::SEPARATOR)
                .is_some_and(|rest| rest == folder),
            None => false,
        };
        in_folder && row.at == open.root && row.size == open.identity.1
    }

    /// The known row nearest the page at `start`, for the listing to seek
    /// from: a resident row or a checkpoint in the same region, before or
    /// after it. `None` when nothing is in that region, or `start` opens it.
    pub fn folder_cursor_for(&self, start: usize) -> Option<upload_store::library::ListingCursor> {
        let counts = self.folder_counts;
        let (region, offset) = counts.locate(start)?;
        if offset == 0 {
            return None;
        }
        // A row's cursor stands one past it, so within its region the seek
        // distance is `(index + 1).abs_diff(start)`.
        let resident = self
            .folder_rows()
            .iter()
            .enumerate()
            .map(|(at, row)| (self.folder_start + at, row))
            .filter(|&(index, _)| {
                counts
                    .locate(index)
                    .is_some_and(|(row_region, _)| row_region == region)
            })
            .map(|(index, row)| (index, row, (index + 1).abs_diff(start)))
            .min_by_key(|&(_, _, distance)| distance);
        let checkpoint = self
            .folder_checkpoints
            .iter()
            .flatten()
            .filter_map(|cursor| Some((cursor, cursor.distance_to(counts, start)?)))
            .min_by_key(|&(_, distance)| distance);
        match (resident, checkpoint) {
            (Some((_, _, row)), Some((cursor, at))) if at < row => Some(cursor.clone()),
            (Some((index, row, _)), _) => upload_store::library::ListingCursor::after_row(
                counts,
                index,
                row.name.as_str(),
                row.alias,
            ),
            (None, checkpoint) => checkpoint.map(|(cursor, _)| cursor.clone()),
        }
    }

    /// Record a listing checkpoint for subsequent page refills.
    pub fn record_folder_checkpoint(&mut self, cursor: upload_store::library::ListingCursor) {
        let known = self
            .folder_checkpoints
            .iter()
            .flatten()
            .any(|cp| cp.region_idx == cursor.region_idx && cp.skip == cursor.skip);
        if known {
            return;
        }
        self.folder_checkpoints[self.folder_checkpoint_next] = Some(cursor);
        self.folder_checkpoint_next =
            (self.folder_checkpoint_next + 1) % self.folder_checkpoints.len();
    }

    /// Forget the resident page, without moving where the reader is. The next
    /// Library render reads the folder again.
    pub fn clear_folder_page(&mut self) {
        self.folder_start = 0;
        self.folder_len = 0;
        self.folder_checkpoints = [const { None }; FOLDER_CHECKPOINTS];
        self.folder_checkpoint_next = 0;
    }

    /// Adopt `index` as the active book whose entry the reading path reads
    /// through `catalog_entry`. Read once from CATALOG.BIN at open/restore.
    #[expect(clippy::too_many_arguments)] // Active catalog row identity, path, label override, and BookId fields.
    pub fn set_active_entry(
        &mut self,
        index: usize,
        display_name: &str,
        root: Option<proto::library_path::BookRoot>,
        path: &str,
        byte_size: u32,
        source_hash: u32,
        label_override: Option<&str>,
        copy_id: Option<proto::identity::BookId>,
    ) {
        fill_entry(
            &mut self.active_entry,
            display_name,
            byte_size,
            source_hash,
            label_override,
        );
        self.active_root = root;
        self.active_path.clear();
        let _ = self.active_path.push_str(path);
        self.active_copy_id = copy_id;
        self.active_index = Some(index);
        self.active_reader_handle = None;
    }

    /// The app's stable reader handle, not a row in a later catalog.
    pub fn reader_handle(&self) -> Option<usize> {
        self.reading_index
    }

    pub fn loaded_reader_handle(&self) -> Option<usize> {
        self.loaded_handle.or(self.loaded_index)
    }

    pub fn loaded_reader_row(&self, book_id: u32) -> Option<usize> {
        let row = self.loaded_index?;
        (self.loaded_reader_handle() == Self::selected_book_index(book_id)
            && self.loaded_catalog_row_matches(row))
        .then_some(row)
    }

    fn staged_matches_loaded(&self) -> bool {
        self.loaded_book_snapshot()
            .zip(self.active_book_snapshot())
            .is_some_and(|(loaded, staged)| {
                loaded.identity == staged.identity
                    && loaded.root == staged.root
                    && loaded.path == staged.path
                    && (loaded.copy_id.is_none() || loaded.copy_id == staged.copy_id)
            })
    }

    /// A catalog row may only borrow resident reader records when it still
    /// identifies their owner. Check the exact staged place, not just its hash.
    pub fn loaded_catalog_row_matches(&self, row: usize) -> bool {
        self.loaded_index == Some(row)
            && self.loaded_epoch == self.catalog_epoch
            && self.loaded_identity != (0, 0)
            && (self.active_index != Some(row) || self.staged_matches_loaded())
    }

    /// The retained owner for a reader command. A staged row from a different
    /// open is not evidence about the book the app is still reading.
    pub fn retained_reader_snapshot(&self, handle: usize) -> Option<BookSnapshot<'_>> {
        if self.loaded_reader_handle() == Some(handle) && self.loaded_identity != (0, 0) {
            return self.loaded_book_snapshot();
        }
        if self.active_reader_handle == Some(handle) {
            return self.active_book_snapshot();
        }
        None
    }

    /// The current row of a staged reader, without another card read.
    pub fn active_reader_row(&self, handle: usize) -> Option<usize> {
        self.active_index
            .filter(|_| self.active_reader_handle == Some(handle))
    }

    /// Bind a verified physical row to the handle already held by the app.
    /// A matching loaded owner keeps its TOC/index, even if its row moved.
    /// Staging a different handle (including a render ahead of an open) must
    /// leave the departing handle intact until the open closes it out.
    pub fn bind_reader_handle(&mut self, row: usize, handle: usize) {
        debug_assert_eq!(self.active_index, Some(row));
        self.active_reader_handle = Some(handle);
        if self.loaded_reader_handle() == Some(handle) && self.staged_matches_loaded() {
            self.loaded_index = Some(row);
            self.loaded_handle = Some(handle);
            self.loaded_epoch = self.catalog_epoch;
            self.loaded_copy_id = self.active_copy_id;
            self.reading_index = Some(handle);
            self.reading_identity = self.loaded_identity;
            self.set_current_index(row);
        }
    }

    /// A failed identity resolution must display an error, never read the
    /// replacement row. Keep a retained reading identity for an explicit retry.
    pub fn reader_resolution_failed(&mut self, handle: usize) {
        if self.loaded_reader_handle() != Some(handle) {
            self.begin_book_load();
            self.clear_toc_total();
            self.set_current_chapter(0, "", (0, 0));
            self.loaded_handle = Some(handle);
        }
        self.clear_lines();
        self.set_text_holds_toc(false);
        self.reader_status = BookLoadStatus::Error;
        self.fault = ReaderFault::Missing;
    }

    /// Clear any previous owner bound to `row` when a fenced Library pick fails
    /// to stage its catalog record, so an unfenced retry targets `row` rather
    /// than reopening an earlier book that reused that handle.
    pub fn row_staging_failed(&mut self, row: usize) {
        self.begin_book_load();
        self.clear_toc_total();
        self.set_current_chapter(0, "", (0, 0));
        self.set_text_holds_toc(false);
        if self.reading_index == Some(row) {
            self.reading_index = None;
            self.reading_identity = (0, 0);
        }
        if self.active_reader_handle == Some(row) {
            self.active_reader_handle = None;
        }
        self.loaded_handle = Some(row);
        self.reader_status = BookLoadStatus::Error;
        self.fault = ReaderFault::Card;
    }

    /// Which copy the active book is, for the state that hangs from a copy
    /// rather than from a place. `None` is a book whose row carries no id,
    /// which is a card the ledger has not been over.
    pub fn active_copy_id(&self) -> Option<proto::identity::BookId> {
        self.active_copy_id
    }

    /// Where row `index` is on the card: the root its locator is relative to,
    /// and the locator.
    ///
    /// Checks the actively staged book first, then falls back to the loaded book's
    /// retained root and path when its row belongs to the current catalog epoch.
    /// A row the list merely shows has no locator resident, so `None` means neither
    /// book occupies row `index` in this epoch or the record named a root this build
    /// cannot place.
    pub fn book_location(&self, index: usize) -> Option<(proto::library_path::BookRoot, &str)> {
        if self.active_index == Some(index) && !self.active_path.is_empty() {
            let root = self.active_root?;
            return Some((root, self.active_path.as_str()));
        }
        if self.loaded_epoch == self.catalog_epoch
            && self.loaded_index == Some(index)
            && !self.loaded_path.is_empty()
        {
            let root = self.loaded_root?;
            return Some((root, self.loaded_path.as_str()));
        }
        None
    }

    /// The retained snapshot of the book currently staged as active:
    /// its root, locator path, source identity (hash, size), and copy ID.
    pub fn active_book_snapshot(&self) -> Option<BookSnapshot<'_>> {
        let root = self.active_root?;
        if self.active_path.is_empty()
            || (self.active_entry.source_hash, self.active_entry.byte_size) == (0, 0)
        {
            return None;
        }
        Some(BookSnapshot {
            root,
            path: self.active_path.as_str(),
            identity: (self.active_entry.source_hash, self.active_entry.byte_size),
            copy_id: self.active_copy_id,
        })
    }

    /// The retained snapshot of the book currently loaded in the reader:
    /// its root, locator path, source identity (hash, size), and copy ID.
    ///
    /// Preserved when another book is staged as active, and survives catalog rescans.
    pub fn loaded_book_snapshot(&self) -> Option<BookSnapshot<'_>> {
        let root = self.loaded_root?;
        if self.loaded_path.is_empty() || self.loaded_identity == (0, 0) {
            return None;
        }
        Some(BookSnapshot {
            root,
            path: self.loaded_path.as_str(),
            identity: self.loaded_identity,
            copy_id: self.loaded_copy_id,
        })
    }

    /// The copy id of the book staged at `index`, when its staged identity is
    /// `identity`: the id an open of that row reads its place under.
    ///
    /// Only the target answers. Two copies with identical bytes share a
    /// content identity and keep separate places, so a loaded book whose
    /// identity matches is no evidence that it is the copy being opened.
    pub fn staged_copy_id(
        &self,
        index: usize,
        identity: (u32, u32),
    ) -> Option<proto::identity::BookId> {
        if self.active_index != Some(index) {
            return None;
        }
        self.active_book_snapshot()
            .filter(|staged| staged.identity == identity)
            .and_then(|staged| staged.copy_id)
    }

    /// Copy the loaded book's title into the resident catalog entries for
    /// `index` -- the list window entry when it is on screen, and the active
    /// entry when it is the active book -- so the list shows the real title
    /// right after an open and keeps showing it when the cursor moves on.
    fn note_loaded_title(&mut self, index: usize) {
        if self.title.is_empty() {
            return;
        }
        if self.active_index == Some(index) {
            copy_label(&mut self.active_entry.display_label, self.title.as_str());
        }
        if index >= self.window_start {
            let offset = index - self.window_start;
            if offset < self.window_len {
                copy_label(&mut self.window[offset].display_label, self.title.as_str());
            }
        }
    }

    pub fn catalog_entry(&self, index: usize) -> Option<&LibraryBookEntry> {
        if self.active_index == Some(index) {
            return Some(&self.active_entry);
        }
        if index >= self.window_start {
            if let Some(entry) = self.window.get(index - self.window_start) {
                if index - self.window_start < self.window_len {
                    return Some(entry);
                }
            }
        }
        None
    }

    pub fn active_index(&self) -> Option<usize> {
        self.active_index
    }

    pub fn selected_book_index(book_id: u32) -> Option<usize> {
        ReaderSource::from_book_id(book_id)
            .sd_index()
            .map(|index| index as usize)
    }

    /// What row `book_id` holds in the current catalog, or `(0, 0)` when no
    /// resident entry answers.
    ///
    /// Epoch-scoped: after a rebuild the loaded book's old row names whatever
    /// the new catalog put there. Use [`Self::loaded_book_identity`] for a
    /// state known to belong to the loaded book.
    pub fn current_catalog_identity(&self, book_id: u32) -> (u32, u32) {
        let Some(index) = Self::selected_book_index(book_id) else {
            return (0, 0);
        };
        if self.active_index == Some(index) && !self.active_path.is_empty() {
            return (self.active_entry.source_hash, self.active_entry.byte_size);
        }
        if self.loaded_epoch == self.catalog_epoch
            && self.loaded_index == Some(index)
            && self.loaded_identity != (0, 0)
        {
            return self.loaded_identity;
        }
        let Some(entry) = self.catalog_entry(index) else {
            return (0, 0);
        };
        (entry.source_hash, entry.byte_size)
    }

    /// The identity of the book resident under `book_id`, when that is the
    /// handle the loaded book was loaded under.
    ///
    /// Deliberately not epoch-scoped. Use the app-side handle of the resident
    /// book, not its physical row in today's catalog. The descriptor survives
    /// rebuilds on purpose: closing out
    /// the book the reader was in must name that book however many times the
    /// catalog has been rebuilt since it opened.
    pub fn loaded_book_identity(&self, book_id: u32) -> Option<(u32, u32)> {
        let index = Self::selected_book_index(book_id)?;
        (self.loaded_reader_handle() == Some(index) && self.loaded_identity != (0, 0))
            .then_some(self.loaded_identity)
    }

    /// The identity a persisted state for `book_id` belongs to: the loaded
    /// book's when it is the one loaded under that id, else the current
    /// catalog row's.
    ///
    /// Loaded first: after a rebuild the row answers `(0, 0)` or another
    /// book's identity for the departing book, and a save keyed on that writes
    /// the departing page into the other book.
    pub fn persisted_identity(&self, book_id: u32) -> (u32, u32) {
        self.loaded_book_identity(book_id)
            .or_else(|| self.reading_book_identity(book_id))
            .unwrap_or_else(|| self.current_catalog_identity(book_id))
    }

    /// The identity of the book the reader state names, when `book_id` is the
    /// handle it was named under. Not epoch-scoped, for the same reason as
    /// [`Self::loaded_book_identity`].
    pub fn reading_book_identity(&self, book_id: u32) -> Option<(u32, u32)> {
        let index = Self::selected_book_index(book_id)?;
        (self.reading_index == Some(index) && self.reading_identity != (0, 0))
            .then_some(self.reading_identity)
    }

    /// Whether the store knows which book `book_id` names for the reader:
    /// the loaded book or the reading book. A number the app holds without
    /// either was neither opened nor restored this session.
    pub fn holds_book(&self, book_id: u32) -> bool {
        self.loaded_book_identity(book_id)
            .or_else(|| self.reading_book_identity(book_id))
            .is_some()
    }

    /// The identities a scan should report moves of: the reading book's and
    /// the loaded book's, since both name their book by place.
    pub fn identities_to_follow(&self) -> [(u32, u32); 2] {
        [self.reading_identity, self.loaded_identity]
    }

    /// Point the reading and loaded books at `locator` under `root`, identity
    /// `now`, after a scan proved the copy `copy` at `was` moved there. Otherwise
    /// a departing save would name a place no catalog row has. `holds_new_cache`
    /// says the cache directory named after `now` is claimed for the book.
    pub fn follow_move(
        &mut self,
        was: (u32, u32),
        copy: proto::identity::BookId,
        now: (u32, u32),
        root: proto::library_path::BookRoot,
        locator: &str,
        holds_new_cache: bool,
    ) {
        if was == (0, 0) {
            return;
        }
        // Another copy can share the hash and size `was` names. A book the
        // store holds under a different copy id is that other copy.
        let other_copy = |held: Option<proto::identity::BookId>| held.is_some_and(|id| id != copy);
        let active_was = self.active_reader_handle.is_some()
            && (self.active_entry.source_hash, self.active_entry.byte_size) == was;
        if (active_was && other_copy(self.active_copy_id))
            || (self.loaded_identity == was && other_copy(self.loaded_copy_id))
        {
            return;
        }
        if self.reading_identity == was {
            self.reading_identity = now;
        }
        if active_was {
            self.active_entry.source_hash = now.0;
            self.active_entry.byte_size = now.1;
            self.active_root = Some(root);
            self.active_path.clear();
            let _ = self.active_path.push_str(locator);
        }
        if self.loaded_identity == was {
            self.loaded_identity = now;
            self.loaded_root = Some(root);
            self.loaded_path.clear();
            let _ = self.loaded_path.push_str(locator);
            // The move carries the image index and packs to the directory
            // named after the new identity, and not the cover. Another book
            // can share the name and the identity, so the reader follows
            // only into a directory its own book holds; otherwise it clears
            // the key so image reads stop until an owner-checked restore
            // verifies the new directory.
            if holds_new_cache {
                self.cache_key = proto::cache::cache_key_from(now.0);
            } else {
                self.cache_key.clear();
            }
            self.cover_settled = false;
        }
    }

    /// Record that the reader state names the book staged at `index`, as a
    /// boot restore does before the book is opened. False when that row is
    /// not the staged one.
    pub fn adopt_active_as_reading_book(&mut self, index: usize) -> bool {
        let identity = (self.active_entry.source_hash, self.active_entry.byte_size);
        if self.active_index != Some(index) || identity == (0, 0) {
            return false;
        }
        self.active_reader_handle = Some(index);
        self.reading_index = Some(index);
        self.reading_identity = identity;
        true
    }

    pub fn clear_toc(&mut self) {
        self.toc_text_len = 0;
        self.toc_count = 0;
        self.chapter_subsections.fill(0);
        for (index, record) in self.toc.iter_mut().enumerate() {
            *record = EMPTY_TOC_RECORD;
            self.toc_page[index] = 0;
            self.toc_page_known[index] = false;
        }
    }

    /// Drop the overview's full chapter count. Not part of `clear_toc`,
    /// which every open of the same book runs: drop it only when the book
    /// changes or its cache goes away.
    pub fn clear_toc_total(&mut self) {
        self.toc_total = 0;
    }

    pub fn truncate_lines(&mut self, first: usize) {
        if first >= self.block_count {
            return;
        }
        self.text_len = self.blocks[first].text_offset as usize;
        self.block_count = first;
        while self.page_count > 0
            && usize::from(self.pages[self.page_count - 1].first_block) >= first
        {
            self.page_count -= 1;
        }
    }

    pub fn clear_lines(&mut self) {
        self.text_len = 0;
        self.block_count = 0;
        self.page_count = 0;
        self.section_partial = false;
        self.section_ends_spine = false;
        for (index, block) in self.blocks.iter_mut().enumerate() {
            *block = EMPTY_BLOCK_RECORD;
            self.block_styles[index] = FontStyle::Regular;
            self.block_spine[index] = 0;
            self.block_page_break_before[index] = false;
            self.block_paragraph_end[index] = true;
            self.block_paragraph_start[index] = false;
            self.block_offset[index] = 0;
        }
        for (index, page) in self.pages.iter_mut().enumerate() {
            *page = EMPTY_PAGE_RECORD;
            self.page_spine[index] = 0;
            self.page_offset[index] = 0;
        }
    }

    /// Keep only the blocks of the in-progress final page at the front of
    /// the store, rebasing their text. Lets an intermediate section flush on
    /// a whole-page boundary and carry the half-finished page into the next
    /// section, instead of writing it as a short, half-empty page the reader
    /// stops on. `first_block` is that page's first block; callers guarantee
    /// `0 < first_block < block_count`.
    pub fn carry_last_page(&mut self, first_block: usize) {
        if first_block == 0 || first_block >= self.block_count {
            return;
        }
        let text_start = self.blocks[first_block].text_offset as usize;
        let carried_blocks = self.block_count - first_block;
        let carried_text = self.text_len.saturating_sub(text_start);
        self.text.copy_within(text_start..self.text_len, 0);
        for offset in 0..carried_blocks {
            let src = first_block + offset;
            let mut record = self.blocks[src];
            record.text_offset = record.text_offset.saturating_sub(text_start as u32);
            self.blocks[offset] = record;
            self.block_styles[offset] = self.block_styles[src];
            self.block_spine[offset] = self.block_spine[src];
            self.block_page_break_before[offset] = self.block_page_break_before[src];
            self.block_paragraph_end[offset] = self.block_paragraph_end[src];
            self.block_paragraph_start[offset] = self.block_paragraph_start[src];
            // The lines move to the front of the arena; where they open in
            // the content stream moves with them.
            self.block_offset[offset] = self.block_offset[src];
        }
        for index in carried_blocks..self.block_count {
            self.blocks[index] = EMPTY_BLOCK_RECORD;
            self.block_styles[index] = FontStyle::Regular;
            self.block_spine[index] = 0;
            self.block_page_break_before[index] = false;
            self.block_paragraph_end[index] = true;
            self.block_paragraph_start[index] = false;
            self.block_offset[index] = 0;
        }
        self.block_count = carried_blocks;
        self.text_len = carried_text;
        self.page_count = 0;
        for (index, page) in self.pages.iter_mut().enumerate() {
            *page = EMPTY_PAGE_RECORD;
            self.page_spine[index] = 0;
            self.page_offset[index] = 0;
        }
    }

    pub fn clear_book_index(&mut self) {
        self.book_total_pages = 0;
        self.current_section_start_page = 0;
        self.current_section_page_count = 0;
        self.book_cache_ready = false;
        self.book_cache_partial = false;
        self.book_has_images = false;
        self.image_note = ImageNote::NOTHING;
        self.cover_settled = false;
        self.book_sections.clear();
        // `chapter_start` runs parallel to `book_sections`; marks derived from
        // the old section table must not pair with a new one.
        self.chapter_start_ready = false;
        self.chapter_start_section_count = 0;
    }

    /// Forget which book is loaded: its handle and its descriptor together.
    ///
    /// The descriptor stands for the book whose content arena is resident, so
    /// every path that stops that being true drops both. A descriptor left
    /// behind would let a close-out write a position for a book the store no
    /// longer holds.
    pub fn forget_loaded_book(&mut self) {
        self.loaded_index = None;
        self.loaded_handle = None;
        self.clear_loaded_descriptor();
    }

    fn clear_loaded_descriptor(&mut self) {
        self.loaded_epoch = 0;
        self.loaded_identity = (0, 0);
        self.loaded_root = None;
        self.loaded_path.clear();
        self.loaded_copy_id = None;
    }

    pub fn begin_book_load(&mut self) {
        self.begin_book_load_keeping_toc();
        self.title.clear();
        self.author.clear();
        self.clear_toc();
        self.clear_book_index();
    }

    /// Clear the loaded-book state for a reload while keeping the resident TOC
    /// in place, so a section load while a background walk is live does not
    /// discard headings the walk generated since the last index publish.
    pub fn begin_book_load_keeping_toc(&mut self) {
        self.forget_loaded_book();
        self.reader_status = BookLoadStatus::Loading;
        self.fault = ReaderFault::Unknown;
        self.clear_lines();
    }

    /// Clear resident lines and error for loading another section in the same book,
    /// keeping loaded book identity, title, author, TOC, and book index intact.
    pub fn begin_section_load(&mut self) {
        self.reader_status = BookLoadStatus::Loading;
        self.fault = ReaderFault::Unknown;
        self.clear_lines();
    }

    pub fn finish_book_load(&mut self, index: usize, chapter: u16, status: BookLoadStatus) {
        if matches!(status, BookLoadStatus::Ready) {
            self.set_current_index(index);
        }
        if matches!(status, BookLoadStatus::Ready | BookLoadStatus::Error) {
            // The handle is set for an error too: the reader view matches it
            // against the request to show this book's error rather than a
            // loading plate.
            self.loaded_index = Some(index);
            self.loaded_handle = Some(if self.active_index == Some(index) {
                self.active_reader_handle.unwrap_or(index)
            } else {
                index
            });
            self.loaded_chapter = chapter;
            // The descriptor is not. It stands for the book whose arena is
            // resident, and a load that failed made no book resident, so a
            // failed open leaves nothing a close-out could write under.
            self.clear_loaded_descriptor();
            if matches!(status, BookLoadStatus::Ready) {
                self.loaded_epoch = self.catalog_epoch;
                if self.active_index == Some(index) {
                    self.loaded_root = self.active_root;
                    self.loaded_path = self.active_path.clone();
                    self.loaded_identity =
                        (self.active_entry.source_hash, self.active_entry.byte_size);
                    self.loaded_copy_id = self.active_copy_id;
                } else if let Some(entry) = self.catalog_entry(index) {
                    // No locator resident for this row, so no snapshot, but
                    // the identity still names the book for a later save.
                    self.loaded_identity = (entry.source_hash, entry.byte_size);
                }
                if self.loaded_identity != (0, 0) {
                    self.reading_index = self.loaded_handle;
                    self.reading_identity = self.loaded_identity;
                }
            }
            // Bake the just-learned title into the resident list/active entries
            // so the Library keeps showing it once the cursor moves to another
            // book -- without waiting for the next window refill from the card.
            // A later refill re-reads the same title from the book's cache, so
            // the label also survives scrolling away and reboots.
            self.note_loaded_title(index);
        }
        self.reader_status = status;
    }

    /// Trim the section under construction back to a whole-page boundary at
    /// block `cut`, so the section written to the card ends on a page break.
    ///
    /// Returns what it set aside for [`Self::restore_trimmed`]. The three
    /// lengths that describe the arena move as one here, because a caller
    /// setting them separately is exactly how they come apart.
    /// Pages in the section currently in the arena. Mirrors `block_count()`:
    /// readable anywhere, writable only through the methods that keep it
    /// consistent with the records it counts.
    pub fn page_count(&self) -> usize {
        self.page_count
    }

    /// First block of `page` in the resident page index, or 0 if out of range.
    pub fn page_first_block(&self, page: usize) -> usize {
        self.pages
            .get(page)
            .map_or(0, |record| record.first_block as usize)
    }

    pub fn trim_to_page_boundary(&mut self, cut: usize, pages: usize) -> TrimmedTail {
        let tail = TrimmedTail {
            blocks: self.block_count,
            pages: self.page_count,
            text_len: self.text_len,
        };
        self.block_count = cut;
        self.page_count = pages;
        self.text_len = self.blocks[cut].text_offset as usize;
        tail
    }

    /// Put back all three counters [`Self::trim_to_page_boundary`] set aside,
    /// before the carried page is rebased.
    ///
    /// All three, not two: the trim reduces `page_count` as well, and leaving it
    /// truncated here would expose a full arena behind a short page index. The
    /// firmware happens to hide that by rebasing and rebuilding immediately
    /// afterwards, but an early return or an added assertion between the two
    /// would see it -- and relying on caller sequencing is the thing this API
    /// exists to stop.
    pub fn restore_trimmed(&mut self, tail: TrimmedTail) {
        self.block_count = tail.blocks;
        self.page_count = tail.pages;
        self.text_len = tail.text_len;
    }

    /// The TOC flag is cleared by whoever takes the text arena back for a real
    /// section; exposed as a setter so the flag cannot drift from the arena's
    /// actual contents by direct assignment.
    pub fn set_text_holds_toc(&mut self, holds: bool) {
        self.text_holds_toc = holds;
    }

    /// Whether the chapter start-page map is valid for the resident index.
    pub fn chapter_start_ready(&self) -> bool {
        self.chapter_start_ready && self.chapter_start_section_count == self.book_sections.len()
    }

    /// Whether the book index is valid for the resident book.
    pub fn book_cache_ready(&self) -> bool {
        self.book_cache_ready
    }

    /// The token identity the resident chapter start-page map was built for.
    pub fn chapter_start_token(&self) -> (u32, u32, u32, u64) {
        self.chapter_start_token
    }

    /// The text arena, borrowed as a scratch buffer while no section is loaded.
    ///
    /// The catalog sweep needs a few KB and the arena is the only buffer that
    /// size which is idle at that point. Named rather than reached through the
    /// field so the aliasing is deliberate and searchable: any caller of this is
    /// asserting no section is resident.
    pub fn arena_as_scratch(&mut self) -> &mut [u8] {
        &mut self.text
    }

    pub fn set_reader_status(&mut self, status: BookLoadStatus) {
        self.reader_status = status;
    }

    pub fn set_reader_fault(&mut self, fault: ReaderFault) {
        self.fault = fault;
    }

    pub fn set_cache_key(&mut self, key: &str) {
        if self.cache_key.as_str() != key {
            // Another book.
            self.forget_settled_images();
            self.cover_settled = false;
        }
        self.cache_key.clear();
        let _ = self.cache_key.push_str(key);
    }

    /// The loaded book's cache key: the name of its directory under
    /// `CACHE2`.
    pub fn cache_key(&self) -> &str {
        self.cache_key.as_str()
    }

    /// Whether `page` is laid out: inside the pages the index holds.
    pub fn page_exists(&self, page: u32) -> bool {
        page < self.book_total_pages && self.section_for_global_page(page).is_some()
    }

    /// Whether every image page `page` shows is known to need no decode in
    /// this orientation: decoded, failed, or one the decoder does not take.
    /// A request for such a page answers without opening the card.
    pub fn images_settled(&self, page: u32) -> bool {
        let note = self.image_note;
        note.book_done || (u32::from(note.from)..u32::from(note.to)).contains(&page)
    }

    /// Whether every image in the book is known to need no decode in this
    /// orientation, so idle image passes have nothing to do.
    pub fn book_images_settled(&self) -> bool {
        self.image_note.book_done
    }

    /// Notes that the images on pages `from..to` need no decode. Joins the
    /// pages already noted when the two runs meet; otherwise replaces them.
    pub fn note_settled_pages(&mut self, from: u32, to: u32) {
        let (Ok(from), Ok(to)) = (u16::try_from(from), u16::try_from(to)) else {
            return;
        };
        let note = &mut self.image_note;
        if from >= to {
            return;
        }
        if from <= note.to && note.from <= to && note.from < note.to {
            note.from = note.from.min(from);
            note.to = note.to.max(to);
        } else {
            note.from = from;
            note.to = to;
        }
    }

    /// Notes that no image in the book needs a decode in this orientation.
    pub fn note_book_images_settled(&mut self) {
        self.image_note.book_done = true;
    }

    /// The book grew: its new chapters may hold images still to decode. The
    /// pages already noted keep their images.
    pub fn note_book_grew(&mut self) {
        self.image_note.book_done = false;
    }

    /// Forgets what is noted: the book, its layout, or its image index
    /// changed.
    pub fn forget_settled_images(&mut self) {
        self.image_note = ImageNote::NOTHING;
    }

    /// Whether the loaded book's cover file needs nothing more: it holds the
    /// thumbnail, or the mark that the book has none.
    pub fn cover_settled(&self) -> bool {
        self.cover_settled
    }

    /// Notes that the loaded book's cover file is settled, until the book's
    /// index is cleared or another book loads.
    pub fn note_cover_settled(&mut self) {
        self.cover_settled = true;
    }

    pub fn set_book_labels(&mut self, title: &str, author: &str) {
        copy_string(&mut self.title, title);
        copy_string(&mut self.author, author);
    }

    pub fn page_capacity(&self) -> usize {
        self.pages.len()
    }

    pub fn block_capacity(&self) -> usize {
        self.blocks.len()
    }

    /// True once the section text arena has less than one max-length line of
    /// headroom left. The streaming builder flushes the section here so the
    /// next line lands in a fresh chunk; without this the arena overflows
    /// and `push_line_block` starts silently dropping the rest of the
    /// chapter (text is the tightest of the three section budgets, hit long
    /// before the page or block caps).
    pub fn text_capacity_reached(&self) -> bool {
        self.text_len + MAX_READER_BLOCK_TEXT > self.text.len()
    }

    pub fn block_count(&self) -> usize {
        self.block_count
    }

    pub(crate) fn can_hold_section(
        &self,
        page_count: usize,
        block_count: usize,
        text_bytes: usize,
    ) -> bool {
        page_count <= self.pages.len()
            && block_count <= self.blocks.len()
            && text_bytes <= self.text.len()
    }

    pub(crate) fn set_cached_page(&mut self, index: usize, page: PageRecord, spine: u16) -> bool {
        if index >= self.pages.len() {
            return false;
        }
        self.pages[index] = page;
        self.page_spine[index] = spine;
        true
    }

    /// Where a block read back from a section file starts in its item's
    /// content. Separate from [`set_cached_block`](Self::set_cached_block)
    /// because the two come off the card in separate passes.
    pub(crate) fn set_cached_block_offset(&mut self, index: usize, offset: u32) -> bool {
        if index >= self.block_offset.len() {
            return false;
        }
        self.block_offset[index] = offset;
        true
    }

    pub(crate) fn set_cached_page_offset(&mut self, index: usize, offset: u32) -> bool {
        if index >= self.page_offset.len() {
            return false;
        }
        self.page_offset[index] = offset;
        true
    }

    /// Where a block starts in its item's content.
    pub fn block_offset(&self, index: usize) -> Option<u32> {
        (index < self.block_count).then(|| self.block_offset[index])
    }

    /// The anchor a page starts at. A reading position stores this when the
    /// reader turns onto the page.
    pub fn page_anchor(&self, index: usize) -> Option<ContentAnchor> {
        if index >= self.page_count {
            return None;
        }
        Some(ContentAnchor::at(
            self.page_spine[index],
            self.page_offset[index],
        ))
    }

    /// Sets a page anchor and updates page count for testing.
    #[doc(hidden)]
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_page_anchor(&mut self, index: usize, spine: u16, offset: u32) {
        if index < self.page_offset.len() && index < self.page_spine.len() {
            self.page_spine[index] = spine;
            self.page_offset[index] = offset;
            if index >= self.page_count {
                self.page_count = index + 1;
            }
        }
    }

    /// The resident page holding `anchor`, by the rule the whole feature
    /// keeps: the last page starting at or before it. `None` when no resident
    /// page starts that early, which is a caller's cue to load the section
    /// the anchor names rather than to move the reader.
    pub fn resident_page_containing(&self, anchor: ContentAnchor) -> Option<usize> {
        let mut found = None;
        for index in 0..self.page_count {
            let start = ContentAnchor::at(self.page_spine[index], self.page_offset[index]);
            if start <= anchor {
                found = Some(index);
            } else {
                break;
            }
        }
        found
    }

    /// The section holding `anchor`, by the same rule pages follow: the last
    /// one starting at or before it.
    ///
    /// Answered from the book index alone, so resolving a stored place costs
    /// one section file rather than every section file of the item. `None`
    /// for a book whose index is not loaded.
    pub fn section_for_anchor(&self, anchor: ContentAnchor) -> Option<usize> {
        let mut found = None;
        for (index, record) in self.book_sections.iter().enumerate() {
            let start = ContentAnchor::at(record.spine, record.logical_offset);
            if start <= anchor {
                found = Some(index);
            } else {
                break;
            }
        }
        // A place before the first section is the start of the book, which
        // the first section holds.
        found.or(if !self.book_sections.is_empty() {
            Some(0)
        } else {
            None
        })
    }

    /// Which stored pagination this store's current settings name.
    pub fn layout_key(&self) -> u8 {
        ui::reading::layout_key(self.type_settings(), self.portrait())
    }

    /// Everything that decides where this store's pages break, for stamping
    /// a page number with the pagination it was counted in.
    pub fn page_layout(&self) -> proto::nvm::PageLayout {
        proto::nvm::PageLayout {
            font_config: ui::reading::reader_layout_config(self.type_settings(), self.portrait()),
            custom_font_identity: self.custom_font_identity(),
        }
    }

    /// The anchor of a global page, when that page is in the resident
    /// window. What a save stores, so the place written is the place the
    /// reader is looking at.
    pub fn anchor_for_global_page(&self, global: u32) -> Option<ContentAnchor> {
        let within = global.checked_sub(self.current_section_start_page)?;
        self.page_anchor(usize::try_from(within).ok()?)
    }

    /// Where a spine item starts, as a global page, when the index reaches
    /// it. `None` for an item a partial index has yet to walk.
    pub fn first_page_of_spine(&self, spine: u16) -> Option<u32> {
        self.book_sections
            .iter()
            .find(|record| record.spine == spine)
            .map(|record| record.start_page)
    }

    /// Where the text at or after a spine item starts, as a global page,
    /// when the index reaches it. A spine item that renders nothing (a part
    /// title that is only an image the reader skips, an empty body) has no
    /// section, and the chapter it opens starts where the next text does.
    /// Sections are in spine order, so a later section also says the walk
    /// has passed the item. `None` when nothing in the index is at or after
    /// it: a partial index has yet to walk that far, and a whole one has no
    /// text there.
    pub fn first_page_at_or_after_spine(&self, spine: u16) -> Option<u32> {
        self.book_sections
            .iter()
            .find(|record| record.spine >= spine)
            .map(|record| record.start_page)
    }

    /// How many sections the resident index describes.
    pub fn book_section_count(&self) -> usize {
        self.book_sections.len()
    }

    /// One record from the book index.
    pub fn book_section(&self, index: usize) -> Option<BookV2SectionRecord> {
        self.book_sections.iter().nth(index)
    }

    /// Record where a page just opened by the build starts. The build appends
    /// pages in order, so this always names the last one.
    pub fn set_last_page_offset(&mut self, offset: u32) {
        if let Some(last) = self.page_count.checked_sub(1) {
            if last < self.page_offset.len() {
                self.page_offset[last] = offset;
            }
        }
    }

    pub(crate) fn set_cached_block(
        &mut self,
        index: usize,
        block: BlockRecord,
        style: FontStyle,
        spine: u16,
    ) -> bool {
        if index >= self.blocks.len() {
            return false;
        }
        self.blocks[index] = block;
        self.block_styles[index] = style;
        self.block_spine[index] = spine;
        self.block_page_break_before[index] =
            should_break_before_block(block.role, self.blocks.get(index.wrapping_sub(1)));
        true
    }

    pub(crate) fn set_cached_paragraph_end(&mut self, index: usize, paragraph_end: bool) -> bool {
        let Some(slot) = self.block_paragraph_end.get_mut(index) else {
            return false;
        };
        *slot = paragraph_end;
        true
    }

    pub(crate) fn set_cached_paragraph_start(
        &mut self,
        index: usize,
        paragraph_start: bool,
    ) -> bool {
        let Some(slot) = self.block_paragraph_start.get_mut(index) else {
            return false;
        };
        *slot = paragraph_start;
        true
    }

    /// Marks the last block as a line holding inline images, the tallest
    /// `height` rows (`BlockRecord::INLINE_IMAGES`).
    pub fn mark_last_block_inline_images(&mut self, height: u16) {
        let last = self.block_count.checked_sub(1);
        if let Some(record) = last.and_then(|index| self.blocks.get_mut(index)) {
            record.image_height = BlockRecord::inline_image_field(height);
        }
    }

    pub fn book_has_images(&self) -> bool {
        self.book_has_images
    }

    pub fn set_book_has_images(&mut self, has_images: bool) {
        self.book_has_images = has_images;
    }

    /// Configured image display mode (`0 = display`, `1 = placeholder`, `2 = suppress`).
    pub fn image_mode(&self) -> u8 {
        self.image_mode
    }

    /// Updates the configured image display mode and forgets settled page
    /// notes when it changes, returning `true` if it changed. Rejects values
    /// outside the app-core modes (0..=2): a corrupt saved mode must not hide
    /// images in storage when the app rejects the same value.
    pub fn set_image_mode(&mut self, mode: u8) -> bool {
        if mode > 2 || self.image_mode == mode {
            return false;
        }
        self.image_mode = mode;
        self.forget_settled_images();
        true
    }

    pub fn mark_last_block_paragraph_end(&mut self) {
        if self.block_count > 0 {
            self.block_paragraph_end[self.block_count - 1] = true;
        }
    }

    /// Marks the last block as taking no first-line indent, though it opens
    /// a paragraph: it is drawn as a paragraph's continuation is.
    pub fn mark_last_block_unindented(&mut self) {
        let last = self.block_count.checked_sub(1);
        if let Some(start) = last.and_then(|index| self.block_paragraph_start.get_mut(index)) {
            *start = false;
        }
    }

    pub(crate) fn cached_text_mut(&mut self, text_bytes: usize) -> Option<&mut [u8]> {
        self.text.get_mut(..text_bytes)
    }

    pub(crate) fn finish_cached_section(
        &mut self,
        spine: u16,
        page_count: usize,
        block_count: usize,
        text_len: usize,
        partial: bool,
        ends_spine: bool,
    ) {
        self.page_count = page_count;
        self.block_count = block_count;
        self.text_len = text_len;
        self.cached_spine = spine;
        self.section_partial = partial;
        self.section_ends_spine = ends_spine;
        // A real section now occupies the text buffer, replacing any TOC the
        // overview had loaded there.
        self.text_holds_toc = false;
        self.current_section_page_count = page_count.min(u16::MAX as usize) as u16;
        // Read off the text rather than trusted from the record: sections built
        // before the opening style was taken from the line's start carry the
        // style of its first emphasis instead, and would draw a plain opening
        // in it.
        for index in 0..block_count.min(self.blocks.len()) {
            self.block_styles[index] = crate::layout::opening_line_style(self.block_text(index));
        }
    }

    pub fn set_section_partial(&mut self, partial: bool) {
        self.section_partial = partial;
    }

    /// Whether the section now in hand carries its spine item to the end.
    /// The build knows; a reindex has no other way to ask.
    pub fn set_section_ends_spine(&mut self, ends_spine: bool) {
        self.section_ends_spine = ends_spine;
    }

    pub fn set_cached_spine(&mut self, spine: u16) {
        self.cached_spine = spine;
    }

    pub fn commit_book_index(&mut self, total_pages: u32, partial: bool) {
        self.book_total_pages = total_pages.max(1);
        self.book_cache_ready = true;
        self.book_cache_partial = partial;
    }

    pub fn set_book_index(
        &mut self,
        total_pages: u32,
        partial: bool,
        sections: &[BookV2SectionRecord],
    ) -> bool {
        let complete = self.book_sections.set_records(sections);
        debug_assert!(complete, "book index records must be contiguous");
        self.chapter_start_ready = false;
        self.chapter_start_section_count = 0;
        self.commit_book_index(total_pages, partial);
        complete
    }

    pub(crate) fn set_current_section_range(&mut self, start_page: u32, page_count: usize) {
        self.current_section_start_page = start_page;
        self.current_section_page_count = page_count.min(u16::MAX as usize) as u16;
    }

    /// True when `global_page` of catalog entry `index` is already
    /// renderable from the loaded in-RAM section window, so an open or
    /// extend request needs no SD session at all. Partial sections keep
    /// going to SD so the bounded prefix can be regrown.
    pub fn covers_global_page(&self, index: usize, global_page: u32) -> bool {
        self.loaded_index == Some(index)
            && matches!(self.reader_status, BookLoadStatus::Ready)
            && !self.text_holds_toc
            && !self.section_partial
            && self.page_count > 0
            && global_page >= self.current_section_start_page
            && global_page
                < self
                    .current_section_start_page
                    .saturating_add(self.current_section_page_count as u32)
    }

    /// Whether the resident section holds `global_page`, so a reading page
    /// for it draws its own blocks rather than the page beside it that
    /// [`Self::local_page_for_global`] clamps to. Unlike
    /// [`Self::covers_global_page`], a partial section counts. A store with
    /// no section window yet (a first build lays its lines out in place)
    /// holds every page, as it always drew.
    pub fn holds_global_page(&self, global_page: u32) -> bool {
        let count = u32::from(self.current_section_page_count);
        count == 0
            || (global_page >= self.current_section_start_page
                && global_page < self.current_section_start_page.saturating_add(count))
    }

    /// Whether `global_page` of catalog entry `index` sits in a section the
    /// loaded book index names, so loading it reads one section file rather
    /// than building anything.
    pub fn section_indexed(&self, index: usize, global_page: u32) -> bool {
        // Not `section_for_global_page`, which answers a page past the last
        // section with that section: a page not built yet is no quick load.
        self.loaded_index == Some(index)
            && self.book_cache_ready
            && self.book_sections.iter().any(|section| {
                global_page >= section.start_page
                    && global_page
                        < section
                            .start_page
                            .saturating_add(u32::from(section.page_count))
            })
    }

    pub fn local_page_for_global(&self, global_page: u32) -> usize {
        global_page
            .saturating_sub(self.current_section_start_page)
            .min(self.current_section_page_count.saturating_sub(1) as u32) as usize
    }

    pub fn section_for_global_page(&self, global_page: u32) -> Option<BookV2SectionRecord> {
        self.book_sections
            .iter()
            .find(|section| {
                let start = section.start_page;
                let end = start.saturating_add(section.page_count.max(1) as u32);
                global_page >= start && global_page < end
            })
            .or_else(|| {
                self.book_sections
                    .last()
                    .filter(|section| global_page >= section.start_page)
            })
    }

    /// Page position within the chapter (spine item) containing
    /// `global_page`, as (one-based page in chapter, chapter page total).
    /// A long chapter now spans several cache sections, so the footer
    /// counter must aggregate every section sharing the page's spine rather
    /// than read a single section -- otherwise it resets mid-chapter at each
    /// chunk boundary. Returns None when there is no book index to aggregate
    /// (single in-RAM section), letting the caller fall back.
    pub fn chapter_page_position(&self, global_page: u32) -> Option<(u32, u32)> {
        let spine = self.section_for_global_page(global_page)?.spine;
        let mut start = u32::MAX;
        let mut total = 0u32;
        for section in self.book_sections.iter() {
            if section.spine == spine {
                start = start.min(section.start_page);
                total = total.saturating_add(section.page_count.max(1) as u32);
            }
        }
        if total == 0 {
            return None;
        }
        let current = global_page
            .saturating_sub(start)
            .saturating_add(1)
            .min(total);
        Some((current, total))
    }

    pub(crate) fn block_text(&self, index: usize) -> &str {
        let Some(record) = self.blocks.get(index) else {
            return "";
        };
        let start = record.text_offset as usize;
        let end = start.saturating_add(record.text_len as usize);
        core::str::from_utf8(self.text.get(start..end).unwrap_or(&[])).unwrap_or("")
    }

    pub(crate) fn block_record(&self, index: usize) -> Option<BlockRecord> {
        self.blocks
            .get(index)
            .copied()
            .filter(|_| index < self.block_count)
    }

    pub(crate) fn block_style(&self, index: usize) -> FontStyle {
        self.block_styles
            .get(index)
            .copied()
            .unwrap_or(FontStyle::Regular)
    }

    /// Whether the index describes only as much of the book as a build has
    /// reached so far. A page total taken while this holds is a floor, not a
    /// length, so nothing may divide by it and call the answer a fraction of
    /// the book.
    pub fn book_index_is_partial(&self) -> bool {
        self.book_cache_partial
    }

    /// `true` when the card holds more layouts of this book than the bound
    /// allows and would not free one. Publishers leave the book index unwritten
    /// while it is set, so the next open cannot fast-hit and has to run the
    /// eviction again. Set once per open, and not by `clear_book_index`.
    pub fn layout_bound_unmet(&self) -> bool {
        self.layout_bound_unmet
    }

    pub fn set_layout_bound_unmet(&mut self, unmet: bool) {
        self.layout_bound_unmet = unmet;
    }

    /// `true` when an SD-font kerning table could not be opened or read
    /// during the current build. Publishers refuse to certify `BOOK.BIN` as
    /// complete (`resume_spine == 0`) while it is set, keeping the current
    /// open readable while forcing a clean rebuild on next open/restart.
    pub fn kerning_degraded(&self) -> bool {
        self.kerning_degraded
    }

    pub fn set_kerning_degraded(&mut self, degraded: bool) {
        self.kerning_degraded = degraded;
    }

    pub fn advertised_page_count(&self) -> u32 {
        self.book_total_pages.max(self.page_count.max(1) as u32)
    }

    pub(crate) fn toc_title(&self, index: usize) -> &str {
        let Some(record) = self.toc.get(index) else {
            return "";
        };
        let start = record.title_offset as usize;
        let end = start.saturating_add(record.title_len as usize);
        core::str::from_utf8(self.toc_text.get(start..end).unwrap_or(&[])).unwrap_or("")
    }

    pub fn toc_count(&self) -> usize {
        self.toc_count
    }

    pub fn toc_total(&self) -> usize {
        self.toc_total
    }

    pub fn toc_capacity(&self) -> usize {
        self.toc.len()
    }

    pub fn toc_text_len(&self) -> usize {
        self.toc_text_len
    }

    /// Restore the TOC counts a live background walk had accumulated before
    /// `load_v2_book_index` read the shorter prefix standing in `BOOK.BIN`.
    pub fn restore_live_toc(&mut self, count: usize, text_len: usize) {
        if count > self.toc_count && text_len >= self.toc_text_len {
            self.toc_count = count.min(self.toc.len());
            self.toc_text_len = text_len.min(self.toc_text.len());
        }
    }

    pub fn toc_item(&self, index: usize) -> Option<TocItem<'_>> {
        if index >= self.toc_count {
            return None;
        }
        let page = if self.toc_page_known[index] {
            u32::from(self.toc_page[index]) + 1
        } else {
            0
        };
        Some(TocItem {
            title: self.toc_title(index),
            level: self.toc[index].level.max(1),
            page,
        })
    }

    pub fn push_toc_record(&mut self, title: &str, level: u8, spine_index: i16) -> bool {
        if self.toc_count >= self.toc.len() {
            return false;
        }
        let title_offset = self.toc_text_len;
        if !self.append_toc_text(title) {
            return false;
        }
        // The spine target is resolved before push and carried by the record,
        // so href/anchor text is never read back. The whole toc_text budget
        // goes to titles; records keep empty href/anchor ranges so the cache
        // format stays unchanged.
        let empty_offset = self.toc_text_len as u32;
        self.toc[self.toc_count] = TocRecord {
            title_offset: title_offset as u32,
            title_len: title.len().min(u16::MAX as usize) as u16,
            href_offset: empty_offset,
            href_len: 0,
            anchor_offset: empty_offset,
            anchor_len: 0,
            level,
            spine_index,
        };
        self.toc_page[self.toc_count] = 0;
        self.toc_page_known[self.toc_count] = false;
        self.toc_count += 1;
        true
    }

    /// Retire all TOC record mappings before an SD read can overwrite the
    /// shared text arena. Keep the full logical count and TOC mode so the
    /// display task can retry a failed load without losing its selection.
    /// A partially read record must never be found through an old index.
    pub(crate) fn invalidate_toc_window(&mut self) {
        self.toc_window_start = 0;
        self.toc_window_len = 0;
        self.toc_sparse_len = 0;
        self.text_holds_toc = true;
    }

    /// Mark `text` as holding a window of the on-disk TOC records, loaded for
    /// the Chapters overview: `len` records starting at absolute chapter
    /// `start`, out of `total` on disk. The reading section is reloaded on
    /// exit because its content was overwritten.
    pub(crate) fn set_toc_window(&mut self, start: usize, len: usize, total: usize) {
        self.toc_window_start = start;
        self.toc_window_len = len;
        self.toc_sparse_len = 0;
        self.toc_total = total;
        self.text_holds_toc = true;
    }

    /// The section text arena now contains only the visible absolute chapters,
    /// in ascending order, at consecutive 64-byte offsets.
    pub(crate) fn set_toc_sparse_window(&mut self, indices: &[u16], total: usize) {
        debug_assert!(!indices.is_empty() && indices.len() <= TOC_SPARSE_CAPACITY);
        self.toc_sparse_indices[..indices.len()].copy_from_slice(indices);
        self.toc_sparse_len = indices.len();
        self.toc_window_start = indices.first().copied().unwrap_or(0) as usize;
        self.toc_window_len = 0;
        self.toc_total = total;
        self.text_holds_toc = true;
    }

    pub fn toc_is_sparse(&self) -> bool {
        self.text_holds_toc && self.toc_sparse_len > 0
    }

    pub fn toc_sparse_indices(&self) -> &[u16] {
        if self.toc_is_sparse() {
            &self.toc_sparse_indices[..self.toc_sparse_len]
        } else {
            &[]
        }
    }

    pub fn toc_sparse_covers(&self, indices: &[u16]) -> bool {
        self.toc_is_sparse() && self.toc_sparse_indices() == indices
    }

    /// Test actual cached record presence, not the logical TOC total. A
    /// selected chapter may be absent from a sparse or sliding viewport.
    pub fn toc_record_loaded(&self, index: usize) -> bool {
        self.toc_record_base(index).is_some()
    }

    pub fn text_holds_toc(&self) -> bool {
        self.text_holds_toc
    }

    pub fn toc_window_start(&self) -> usize {
        self.toc_window_start
    }

    /// Whether the resident TOC window covers `need` chapters from absolute
    /// index `start` (clamped to the on-disk total).
    pub fn toc_window_covers(&self, start: usize, need: usize) -> bool {
        let end = (start + need).min(self.toc_total);
        self.text_holds_toc
            && start >= self.toc_window_start
            && end <= self.toc_window_start + self.toc_window_len
    }

    /// TOC record byte range in `text` for absolute chapter `index`, when the
    /// resident window holds it.
    fn toc_record_base(&self, index: usize) -> Option<usize> {
        if !self.text_holds_toc {
            return None;
        }
        let rel = if self.toc_sparse_len > 0 {
            let chapter = u16::try_from(index).ok()?;
            self.toc_sparse_indices[..self.toc_sparse_len]
                .binary_search(&chapter)
                .ok()?
        } else {
            let offset = index.checked_sub(self.toc_window_start)?;
            if offset >= self.toc_window_len {
                return None;
            }
            offset
        };
        let base = rel * TOC_CHAPTER_RECORD_BYTES;
        (base + TOC_CHAPTER_RECORD_BYTES <= self.text.len()).then_some(base)
    }

    /// Chapters to show in the overview: the full on-disk count when the TOC
    /// is loaded, else the resident count.
    pub fn overview_chapter_count(&self) -> usize {
        if self.text_holds_toc {
            self.toc_total
        } else {
            self.toc_count
        }
    }

    /// Title of overview chapter `index` (absolute), read straight from the
    /// TOC records in `text` (borrowed, no copy).
    pub fn overview_title_at(&self, index: usize) -> &str {
        let Some(base) = self.toc_record_base(index) else {
            return if index < self.toc_count {
                self.toc_title(index)
            } else {
                ""
            };
        };
        let title_len = (self.text[base + 3] as usize).min(TOC_CHAPTER_TITLE_BYTES);
        core::str::from_utf8(&self.text[base + 4..base + 4 + title_len]).unwrap_or("")
    }

    pub fn overview_level_at(&self, index: usize) -> u8 {
        match self.toc_record_base(index) {
            Some(base) => self.text[base + 2],
            None => {
                if index < self.toc_count {
                    self.toc[index].level
                } else {
                    1
                }
            }
        }
    }

    pub fn is_chapter_subsection(&self, chapter: usize) -> bool {
        if chapter >= MAX_SD_CHAPTER_SUBSECTIONS {
            return false;
        }
        (self.chapter_subsections[chapter / 8] & (1 << (chapter % 8))) != 0
    }

    pub fn chapter_has_subsections(&self, chapter: usize) -> bool {
        if self.is_chapter_subsection(chapter) {
            return false;
        }
        let next = chapter + 1;
        next < self.overview_chapter_count() && self.is_chapter_subsection(next)
    }

    pub fn find_parent_chapter(&self, chapter: usize) -> Option<usize> {
        if !self.is_chapter_subsection(chapter) {
            return None;
        }
        let mut cur = chapter;
        while cur > 0 {
            cur -= 1;
            if !self.is_chapter_subsection(cur) {
                return Some(cur);
            }
        }
        None
    }

    pub fn chapter_subsections(&self) -> &[u8] {
        &self.chapter_subsections
    }

    pub fn clear_chapter_subsections(&mut self) {
        self.chapter_subsections.fill(0);
    }

    pub fn set_chapter_subsection(&mut self, chapter: usize, is_sub: bool) {
        if chapter < MAX_SD_CHAPTER_SUBSECTIONS {
            if is_sub {
                self.chapter_subsections[chapter / 8] |= 1 << (chapter % 8);
            } else {
                self.chapter_subsections[chapter / 8] &= !(1 << (chapter % 8));
            }
        }
    }

    pub(crate) fn overview_spine_at(&self, index: usize) -> i16 {
        match self.toc_record_base(index) {
            Some(base) => i16::from_le_bytes([self.text[base], self.text[base + 1]]),
            None => -1,
        }
    }

    /// Global page a chapter starts on, computed from the section index by
    /// its spine -- so no resident chapter-page array is needed. A spine item
    /// that renders nothing (a part title that is only an image the reader
    /// skips, an empty body) has no section, so the chapter starts where the
    /// next text does, and after the last of it at the last page. It used to
    /// answer 0, and a jump to such a chapter went to the start of the book.
    /// A chapter a partial index has yet to reach still answers 0, which the
    /// chapter list draws as no page: the last page built is not its page.
    pub(crate) fn page_for_spine(&self, spine: u16) -> u32 {
        self.first_page_at_or_after_spine(spine).unwrap_or_else(|| {
            if self.book_cache_partial {
                0
            } else {
                self.book_total_pages.saturating_sub(1)
            }
        })
    }

    /// The page a Contents row shows for overview chapter `index`: 1-based,
    /// like [`Self::toc_item`], on the page a jump to it lands, or 0 for no
    /// spine item or one a partial index has yet to reach. The 0-based
    /// [`Self::overview_page_at`] answers 0 for those too, so it cannot be
    /// shown as is.
    pub fn overview_row_page(&self, index: usize) -> u32 {
        let Ok(spine) = u16::try_from(self.overview_spine_at(index)) else {
            return 0;
        };
        if self.book_cache_partial && self.first_page_at_or_after_spine(spine).is_none() {
            return 0;
        }
        self.page_for_spine(spine).saturating_add(1)
    }

    /// The spine item chapter `index` of the overview starts in, when the
    /// resident index does not reach it yet: a progressive build lists the
    /// whole TOC from its first step, ahead of the pages. `None` for a
    /// chapter the index already holds, one with no spine item, or an empty
    /// one the walk has passed: that chapter starts at the text after it.
    pub fn overview_spine_not_built(&self, index: usize) -> Option<u16> {
        let spine = u16::try_from(self.overview_spine_at(index)).ok()?;
        self.first_page_at_or_after_spine(spine)
            .is_none()
            .then_some(spine)
    }

    pub fn overview_page_at(&self, index: usize) -> u16 {
        let spine = self.overview_spine_at(index);
        if spine < 0 {
            return 0;
        }
        self.page_for_spine(spine as u16).min(u16::MAX as u32) as u16
    }

    /// The chapter a page falls in, resolved over the per-section chapter
    /// marks -- covers the whole on-disk TOC (chapter starts are section
    /// starts), so it keeps advancing past the 128-entry resident/event caps
    /// and past chapter 255.
    pub fn current_chapter_for_page(&self, page: u32) -> u16 {
        // Dropped marks (a cleared or rebuilt section table) must never pair
        // with the current sections, even if a caller skips the ready check.
        if !self.chapter_start_ready() {
            return 0;
        }
        let count = self.book_sections.len().min(MAX_BOOK_SECTIONS);
        proto::cache::chapter_for_page_iter(
            &self.chapter_start[..count],
            self.book_sections.iter(),
            page,
        )
    }

    /// The first page of each section that opens a chapter, counted from 0
    /// and ascending. Empty while the marks belong to another section table.
    pub fn chapter_break_pages(&self) -> impl Iterator<Item = u32> + '_ {
        let count = if self.chapter_start_ready() {
            self.book_sections.len().min(MAX_BOOK_SECTIONS)
        } else {
            0
        };
        self.chapter_start[..count]
            .iter()
            .zip(self.book_sections.iter())
            .filter(|(mark, _)| **mark != 0)
            .map(|(_, section)| section.start_page)
    }

    pub fn set_current_chapter(&mut self, chapter: u16, title: &str, source: (u32, u32)) {
        self.current_chapter = chapter;
        self.current_chapter_source = source;
        self.current_chapter_title.clear();
        for ch in title.chars() {
            if self.current_chapter_title.push(ch).is_err() {
                break;
            }
        }
    }

    /// The catalog row the reader is on, if any. Read-only from outside: the
    /// only writer is [`Self::set_current_index`], which declines an index past
    /// the catalog total, and bypassing that check is how the Library window
    /// ends up pointing at a row that does not exist.
    pub fn current_index(&self) -> Option<usize> {
        self.current_index
    }

    pub fn current_chapter(&self) -> u16 {
        self.current_chapter
    }

    pub fn current_chapter_title(&self) -> &str {
        self.current_chapter_title.as_str()
    }

    /// Source identity of the book `current_chapter_title` was resolved for.
    pub fn current_chapter_source(&self) -> (u32, u32) {
        self.current_chapter_source
    }

    fn append_toc_text(&mut self, value: &str) -> bool {
        let bytes = value.as_bytes();
        if self.toc_text_len + bytes.len() > self.toc_text.len()
            || self.toc_text_len > u16::MAX as usize
            || bytes.len() > u16::MAX as usize
        {
            return false;
        }
        self.toc_text[self.toc_text_len..self.toc_text_len + bytes.len()].copy_from_slice(bytes);
        self.toc_text_len += bytes.len();
        true
    }

    pub fn active_book_labels<'a>(
        &'a self,
        book_id: u32,
        fallback_title: &'a str,
        fallback_author: &'a str,
    ) -> (&'a str, &'a str) {
        if !ReaderSource::from_book_id(book_id).is_sd() {
            return (fallback_title, fallback_author);
        }
        if self.reader_status == BookLoadStatus::Ready
            && self.loaded_reader_handle() == Self::selected_book_index(book_id)
        {
            let title = if self.title.is_empty() {
                fallback_title
            } else {
                self.title.as_str()
            };
            let author = if self.author.is_empty() {
                fallback_author
            } else {
                self.author.as_str()
            };
            return (title, author);
        }
        Self::selected_book_index(book_id)
            .and_then(|handle| {
                self.active_reader_row(handle)
                    .or_else(|| (!self.holds_book(book_id)).then_some(handle))
            })
            .and_then(|row| self.catalog_entry(row))
            .map(|entry| (entry.display_label.as_str(), ""))
            .unwrap_or((fallback_title, fallback_author))
    }

    pub fn reader_status(&self) -> BookLoadStatus {
        self.reader_status
    }

    pub fn reader_fault(&self) -> ReaderFault {
        self.fault
    }

    pub fn chapter_count_for_ui(&self) -> u16 {
        // The full on-disk count (when known) drives the overview's
        // selection range; it can run past the 128-entry resident/event
        // caps, so only the u16 message width bounds it.
        let count = if self.toc_total > 0 {
            self.toc_total
        } else if self.toc_count > 0 {
            self.toc_count
        } else {
            self.book_section_count()
        };
        count.min(u16::MAX as usize).max(1) as u16
    }

    pub(crate) fn set_current_index(&mut self, index: usize) {
        if index < self.total as usize {
            self.current_index = Some(index);
        }
    }

    pub fn push_line_block(
        &mut self,
        line: &str,
        style: FontStyle,
        role: TextRole,
        align: TextAlign,
        paragraph_end: bool,
        at: ContentAnchor,
    ) -> bool {
        let line = line.trim_matches(|ch: char| ch.is_ascii_whitespace());
        if line.is_empty() {
            return true;
        }
        if self.block_count >= self.blocks.len() {
            return false;
        }
        let start = self.text_len;
        let bytes = line.as_bytes();
        if start + bytes.len() > self.text.len() || bytes.len() > u16::MAX as usize {
            return false;
        }
        self.text[start..start + bytes.len()].copy_from_slice(bytes);
        self.text_len += bytes.len();
        self.blocks[self.block_count] = BlockRecord {
            text_offset: start as u32,
            text_len: bytes.len() as u16,
            line_count: 1,
            role,
            style: proto_style_for_display_style(style),
            align,
            image_height: 0,
        };
        self.block_styles[self.block_count] = style;
        self.block_spine[self.block_count] = at.spine;
        self.block_offset[self.block_count] = at.offset;
        self.block_page_break_before[self.block_count] =
            should_break_before_block(role, self.blocks.get(self.block_count.wrapping_sub(1)));
        self.block_paragraph_end[self.block_count] = paragraph_end;
        // A line opens a paragraph when the previous block closed one (and the
        // first block always does). This mirrors the indent budget the build
        // wrap charged this line, so draw and pagination agree.
        self.block_paragraph_start[self.block_count] = self.block_count == 0
            || self
                .block_paragraph_end
                .get(self.block_count.wrapping_sub(1))
                .copied()
                .unwrap_or(true);
        self.block_count += 1;
        true
    }

    /// Appends an image block `height` rows tall: its own paragraph,
    /// centred, whose text is the image token `write_token` writes into the
    /// text arena (returning its length). Writing in place keeps the token
    /// off the EPUB build's deepest frames. False when the block table or
    /// the arena has no room for a whole token, so the builder flushes the
    /// section and retries, as for a line.
    pub fn push_image_block(
        &mut self,
        height: u16,
        at: ContentAnchor,
        write_token: impl FnOnce(&mut [u8]) -> Option<usize>,
    ) -> bool {
        let start = self.text_len;
        let Some(room) = self.text.get_mut(start..start + IMAGE_TOKEN_MAX_BYTES) else {
            return false;
        };
        if self.block_count >= self.blocks.len() {
            return false;
        }
        let Some(len) = write_token(room).filter(|len| (1..=IMAGE_TOKEN_MAX_BYTES).contains(len))
        else {
            return false;
        };
        self.text_len += len;
        let index = self.block_count;
        self.blocks[index] = BlockRecord {
            text_offset: start as u32,
            text_len: len as u16,
            line_count: 1,
            role: TextRole::Body,
            style: proto::text::FontStyle::Regular,
            align: TextAlign::Center,
            image_height: height,
        };
        self.block_styles[index] = FontStyle::Regular;
        self.block_spine[index] = at.spine;
        self.block_offset[index] = at.offset;
        self.block_page_break_before[index] = false;
        self.block_paragraph_end[index] = true;
        self.block_paragraph_start[index] = index == 0
            || self
                .block_paragraph_end
                .get(index - 1)
                .copied()
                .unwrap_or(true);
        self.block_count += 1;
        true
    }
}

/// Populate a catalog entry slot from a record's fields, deriving the display
/// label. Shared by the list window and the active-book entry; both are read
/// straight from CATALOG.BIN, which already carries the stored `source_hash`.
///
/// `label_override` is the EPUB title saved when the book was last opened: when
/// present it becomes the display label, so a book whose on-disk name can't
/// carry a real title (an 8.3 upload name) still reads as its title. With no
/// override the label falls back to the prettified file stem.
fn fill_entry(
    entry: &mut LibraryBookEntry,
    display_name: &str,
    byte_size: u32,
    source_hash: u32,
    label_override: Option<&str>,
) {
    entry.display_name.clear();
    entry.display_label.clear();
    let _ = entry.display_name.push_str(display_name);
    match label_override {
        Some(label) if !label.is_empty() => {
            let _ = entry.display_label.push_str(label);
        }
        _ => derive_catalog_label(display_name, &mut entry.display_label),
    }
    entry.byte_size = byte_size;
    entry.source_hash = source_hash;
}

/// Overwrite a resident entry's display label with `label`. Used to bake a
/// freshly-loaded book's title into the list without a card re-read.
fn copy_label(out: &mut String<64>, label: &str) {
    out.clear();
    let _ = out.push_str(label);
}

fn should_break_before_block(role: TextRole, previous: Option<&BlockRecord>) -> bool {
    is_major_heading(role)
        && previous
            .map(|record| !is_major_heading(record.role))
            .unwrap_or(false)
}

fn is_major_heading(role: TextRole) -> bool {
    matches!(role, TextRole::Heading1 | TextRole::Heading2)
}

fn copy_string<const N: usize>(out: &mut String<N>, value: &str) {
    out.clear();
    for ch in value.chars() {
        if out.push(ch).is_err() {
            break;
        }
    }
}

fn proto_style_for_display_style(style: FontStyle) -> proto::text::FontStyle {
    match style {
        FontStyle::Regular => proto::text::FontStyle::Regular,
        FontStyle::Italic => proto::text::FontStyle::Italic,
        FontStyle::Bold => proto::text::FontStyle::Bold,
        FontStyle::BoldItalic => proto::text::FontStyle::BoldItalic,
    }
}

impl ui::reading::ReadingBlocks for ReaderStore {
    fn block_count(&self) -> usize {
        self.block_count
    }

    fn block(&self, index: usize) -> Option<BlockRecord> {
        self.block_record(index)
    }

    fn block_text(&self, index: usize) -> &str {
        ReaderStore::block_text(self, index)
    }

    fn block_style(&self, index: usize) -> FontStyle {
        ReaderStore::block_style(self, index)
    }

    fn page_break_before(&self, index: usize) -> bool {
        self.block_page_break_before
            .get(index)
            .copied()
            .unwrap_or(false)
    }

    fn paragraph_end(&self, index: usize) -> bool {
        self.block_paragraph_end.get(index).copied().unwrap_or(true)
    }

    fn paragraph_start(&self, index: usize) -> bool {
        self.block_paragraph_start
            .get(index)
            .copied()
            .unwrap_or(false)
    }

    fn type_settings(&self) -> TypeSettings {
        self.type_settings
    }

    fn page_box(&self) -> ui::reading::PageBox {
        ReaderStore::page_box(self)
    }
}

pub fn chapter_pages_for_event(store: &ReaderStore) -> [u16; MAX_SD_CHAPTERS] {
    let mut pages = [0u16; MAX_SD_CHAPTERS];
    if store.toc_count > 0 {
        let count = store
            .toc_count
            .min(MAX_SD_TOC_ITEMS)
            .min(MAX_PUBLISHED_CHAPTER_EVENTS)
            .min(u8::MAX as usize);
        pages[..count].copy_from_slice(&store.toc_page[..count]);
    } else {
        let count = store
            .book_sections
            .len()
            .min(MAX_SD_TOC_ITEMS)
            .min(MAX_PUBLISHED_CHAPTER_EVENTS)
            .min(u8::MAX as usize);
        for (page, section) in pages.iter_mut().zip(store.book_sections.iter().take(count)) {
            *page = section.start_page.min(u16::MAX as u32) as u16;
        }
    }
    pages
}

pub fn chapter_subsections_for_event(store: &ReaderStore) -> [u8; MAX_SD_CHAPTER_SUBSECTIONS / 8] {
    store.chapter_subsections
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::boxed::Box;

    #[test]
    fn sparse_toc_retains_exact_titles_and_pages_for_distant_visible_chapters() {
        let mut store = Box::new(ReaderStore::new());
        let indices = [0u16, 261u16];
        let records = [
            proto::cache::toc_chapter_record("First parent", 1, 0),
            proto::cache::toc_chapter_record("Later parent", 1, 261),
        ];
        for (slot, record) in records.iter().enumerate() {
            let base = slot * TOC_CHAPTER_RECORD_BYTES;
            assert!(proto::cache::encode_toc_chapter(
                record,
                store
                    .cached_text_mut(indices.len() * TOC_CHAPTER_RECORD_BYTES)
                    .unwrap()
                    .get_mut(base..base + TOC_CHAPTER_RECORD_BYTES)
                    .unwrap(),
            )
            .is_ok());
        }
        assert!(store.book_sections.push(BookV2SectionRecord {
            logical_offset: 0,
            section: 0,
            spine: 0,
            start_page: 0,
            page_count: 10,
            partial: false,
        }));
        assert!(store.book_sections.push(BookV2SectionRecord {
            logical_offset: 0,
            section: 1,
            spine: 261,
            start_page: 10,
            page_count: 31,
            partial: false,
        }));

        store.set_toc_sparse_window(&indices, 300);
        assert!(store.toc_is_sparse());
        assert!(store.toc_sparse_covers(&indices));
        assert_eq!(store.toc_sparse_indices(), &indices);
        assert_eq!(store.overview_chapter_count(), 300);
        assert_eq!(store.overview_title_at(0), "First parent");
        assert_eq!(store.overview_title_at(261), "Later parent");
        assert_eq!(store.overview_row_page(0), 1);
        assert_eq!(store.overview_row_page(261), 11);
        assert!(store.toc_record_loaded(261));
        assert!(!store.toc_record_loaded(5));
        assert!(!store.toc_sparse_covers(&[0, 262]));

        // A chapter jump must not derive the target from the viewport's
        // presence: chapter 5 is absent even though the TOC has 300 chapters.
        // After loading a contiguous interval, sparse indices no longer map
        // into unrelated records at the same text offsets.
        store.set_toc_window(5, 20, 300);
        assert!(!store.toc_is_sparse());
        assert!(store.toc_record_loaded(5));
        assert!(!store.toc_record_loaded(261));
    }

    /// The open book's copy id is what per-copy state is addressed by, so it
    /// has to be resident for as long as the place beside it: a rescan
    /// rebuilds the catalog, which says where copies are, and changes
    /// nothing about which copy is which.
    #[test]
    fn the_active_book_carries_the_copy_id_its_row_was_adopted_under() {
        let mut store = Box::new(ReaderStore::new());
        assert_eq!(store.active_copy_id(), None, "nothing is open yet");
        let id = proto::identity::BookId::from_bytes([3u8; 16]).expect("an id");
        store.set_active_entry(
            4,
            "/books/Dune.epub",
            Some(proto::library_path::BookRoot::Library),
            "Dune.epub",
            3_000,
            0x1234_5678,
            None,
            Some(id),
        );
        assert_eq!(store.active_copy_id(), Some(id));
        assert_eq!(
            store.book_location(4),
            Some((proto::library_path::BookRoot::Library, "Dune.epub"))
        );

        store.clear_catalog();
        assert_eq!(
            store.active_copy_id(),
            Some(id),
            "a rescan does not change which copy the reader has open"
        );

        // A card whose ledger has not been over this row yet says so, rather
        // than leaving the last book's id standing.
        store.set_active_entry(
            5,
            "/books/Emma.epub",
            Some(proto::library_path::BookRoot::Library),
            "Emma.epub",
            2_000,
            0x9abc_def0,
            None,
            None,
        );
        assert_eq!(store.active_copy_id(), None);
    }

    /// The active book's snapshot, location, and source identity survive a
    /// catalog rebuild: the catalog row number may change or become invalid,
    /// but the open book's identity, locator path, and copy id remain intact.
    #[test]
    fn active_book_snapshot_and_identity_survive_catalog_rebuild() {
        let mut store = Box::new(ReaderStore::new());
        assert_eq!(store.active_book_snapshot(), None, "nothing is open yet");
        let id = proto::identity::BookId::from_bytes([7u8; 16]).expect("an id");
        let book_id = app_core::ReaderSource::sd(4).book_id();

        store.set_active_entry(
            4,
            "/books/Dune.epub",
            Some(proto::library_path::BookRoot::Library),
            "Dune.epub",
            3_000,
            0x1234_5678,
            None,
            Some(id),
        );
        store.finish_book_load(4, 0, BookLoadStatus::Ready);

        let snap = store.active_book_snapshot().expect("snapshot present");
        assert_eq!(snap.root, proto::library_path::BookRoot::Library);
        assert_eq!(snap.path, "Dune.epub");
        assert_eq!(snap.identity, (0x1234_5678, 3_000));
        assert_eq!(snap.copy_id, Some(id));
        assert_eq!(
            store.current_catalog_identity(book_id),
            (0x1234_5678, 3_000)
        );
        assert_eq!(
            store.book_location(4),
            Some((proto::library_path::BookRoot::Library, "Dune.epub"))
        );

        // A catalog rescan clears catalog window and resets active_index to None.
        store.clear_catalog();
        assert_eq!(store.active_index(), None);

        // Row-based APIs must not resolve the stale row from the old epoch:
        assert_eq!(store.book_location(4), None);
        assert_eq!(store.current_catalog_identity(book_id), (0, 0));
        // but a state for the loaded book still names it.
        assert_eq!(
            store.loaded_book_identity(book_id),
            Some((0x1234_5678, 3_000))
        );
        assert_eq!(store.persisted_identity(book_id), (0x1234_5678, 3_000));

        // Retained snapshots survive the catalog rebuild!
        let snap_after = store
            .active_book_snapshot()
            .expect("active snapshot survives rebuild");
        assert_eq!(snap_after.root, proto::library_path::BookRoot::Library);
        assert_eq!(snap_after.path, "Dune.epub");
        assert_eq!(snap_after.identity, (0x1234_5678, 3_000));
        assert_eq!(snap_after.copy_id, Some(id));

        let loaded_after = store
            .loaded_book_snapshot()
            .expect("loaded snapshot survives rebuild");
        assert_eq!(loaded_after.root, proto::library_path::BookRoot::Library);
        assert_eq!(loaded_after.path, "Dune.epub");
        assert_eq!(loaded_after.identity, (0x1234_5678, 3_000));
        assert_eq!(loaded_after.copy_id, Some(id));
    }

    /// A rebuild that puts another book at the loaded book's old row changes
    /// what the row says, and not what a state for the loaded book names.
    #[test]
    fn loaded_book_identity_outlives_its_row_being_reused() {
        let mut store = Box::new(ReaderStore::new());
        let book_id = app_core::ReaderSource::sd(0).book_id();
        store.set_active_entry(
            0,
            "Dune.epub",
            Some(proto::library_path::BookRoot::Library),
            "Dune.epub",
            3_000,
            0x1234_5678,
            None,
            None,
        );
        store.finish_book_load(0, 0, BookLoadStatus::Ready);

        store.clear_catalog();
        store.begin_window(0);
        store.push_window_entry("Emma.epub", 2_000, 0x9abc_def0, None);

        assert_eq!(
            store.current_catalog_identity(book_id),
            (0x9abc_def0, 2_000)
        );
        assert_eq!(
            store.loaded_book_identity(book_id),
            Some((0x1234_5678, 3_000))
        );
        assert_eq!(store.persisted_identity(book_id), (0x1234_5678, 3_000));
        // Another handle is not the loaded book's, so it gets the row.
        let other = app_core::ReaderSource::sd(1).book_id();
        assert_eq!(store.loaded_book_identity(other), None);
    }

    /// The Library marks the open book by root, locator and size, so a file
    /// of the same name in another folder or root, or of another size, is
    /// not it. Staging a different row for an open leaves the mark where the
    /// loaded book is.
    #[test]
    fn folder_row_is_the_reading_book_only_at_its_own_place() {
        use proto::library_path::BookRoot;
        let mut store = Box::new(ReaderStore::new());
        let alias = embedded_sdmmc::ShortFileName::this_dir();
        let book_id = app_core::ReaderSource::sd(0).book_id();
        store.set_active_entry(
            0,
            "Dune.epub",
            Some(BookRoot::Library),
            "Herbert/Dune.epub",
            3_000,
            0x1234_5678,
            None,
            None,
        );
        store.finish_book_load(0, 0, BookLoadStatus::Ready);
        assert!(store.loaded_book_identity(book_id).is_some());

        let marks = |store: &ReaderStore| -> std::vec::Vec<bool> {
            store
                .folder_rows()
                .iter()
                .map(|row| store.folder_row_is_reading_book(row, book_id))
                .collect()
        };

        // At the library root the same file name is another book.
        store.begin_folder_page(0);
        store.push_folder_row("Dune.epub", alias, false, 3_000, BookRoot::Library);
        store.push_folder_row("Herbert", alias, true, 0, BookRoot::Library);
        assert_eq!(marks(&store), [false, false]);

        // In its own folder: the row with its root and size, and no other.
        let _ = store
            .browse_mut()
            .choose(1, "Herbert", app_core::browse::Row::Folder);
        assert_eq!(store.browse().path().as_str(), "Herbert");
        store.begin_folder_page(0);
        store.push_folder_row("Dune.epub", alias, false, 3_000, BookRoot::Library);
        store.push_folder_row("Dune.epub", alias, false, 3_001, BookRoot::Library);
        store.push_folder_row("Dune.epub", alias, false, 3_000, BookRoot::CardRoot);
        store.push_folder_row("Messiah Dune.epub", alias, false, 3_000, BookRoot::Library);
        store.push_folder_row("Dune.epub", alias, true, 3_000, BookRoot::Library);
        assert_eq!(marks(&store), [true, false, false, false, false]);

        // Another handle does not match any row here.
        let other = app_core::ReaderSource::sd(1).book_id();
        assert!(!store.folder_row_is_reading_book(&store.folder_rows()[0], other));

        // A row staged ahead of its open does not take the mark.
        store.set_active_entry(
            1,
            "Messiah Dune.epub",
            Some(BookRoot::Library),
            "Herbert/Messiah Dune.epub",
            3_000,
            0x0bad_cafe,
            None,
            None,
        );
        assert_eq!(marks(&store), [true, false, false, false, false]);
    }

    /// A failed open keeps the handle, so the reader view shows this book's
    /// error, and leaves no descriptor, so no close-out writes under a book
    /// that never became resident.
    #[test]
    fn a_store_holds_only_the_pages_of_its_section() {
        let mut store = Box::new(ReaderStore::new());
        // No window yet: every page draws as it always did.
        assert!(store.holds_global_page(7));
        store.set_current_section_range(3, 2);
        assert!(!store.holds_global_page(2));
        assert!(store.holds_global_page(3));
        assert!(store.holds_global_page(4));
        assert!(!store.holds_global_page(5));
        // A partial section still holds its pages, unlike `covers`.
        store.set_section_partial(true);
        assert!(store.holds_global_page(4));
    }

    #[test]
    fn a_page_is_indexed_only_in_a_section_the_loaded_book_names() {
        let mut store = Box::new(ReaderStore::new());
        let sections = [
            BookV2SectionRecord {
                section: 0,
                start_page: 0,
                page_count: 4,
                ..EMPTY_BOOK_SECTION_RECORD
            },
            BookV2SectionRecord {
                section: 1,
                start_page: 4,
                page_count: 1,
                ..EMPTY_BOOK_SECTION_RECORD
            },
        ];
        assert!(store.set_book_index(5, false, &sections));
        // No book loaded under that row: nothing is indexed for it.
        assert!(!store.section_indexed(3, 4));
        store.loaded_index = Some(3);
        assert!(store.section_indexed(3, 0));
        assert!(store.section_indexed(3, 4));
        // Past the last section, or another row.
        assert!(!store.section_indexed(3, 5));
        assert!(!store.section_indexed(2, 4));
    }

    #[test]
    fn a_failed_load_leaves_no_loaded_descriptor() {
        let mut store = Box::new(ReaderStore::new());
        let book_id4 = app_core::ReaderSource::sd(4).book_id();
        let book_id5 = app_core::ReaderSource::sd(5).book_id();
        store.set_active_entry(
            4,
            "Book4.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book4.epub",
            4_000,
            0x4444_4444,
            None,
            None,
        );
        store.finish_book_load(4, 0, BookLoadStatus::Ready);
        assert!(store.loaded_book_snapshot().is_some());

        store.set_active_entry(
            5,
            "Book5.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book5.epub",
            5_000,
            0x5555_5555,
            None,
            None,
        );
        store.begin_book_load();
        store.finish_book_load(5, 0, BookLoadStatus::Error);
        assert_eq!(store.loaded_index, Some(5));
        assert_eq!(store.loaded_book_snapshot(), None);
        assert_eq!(store.loaded_book_identity(book_id5), None);
        assert_eq!(store.loaded_book_identity(book_id4), None);
        // A save for the failed book falls back to what its row says.
        assert_eq!(store.persisted_identity(book_id5), (0x5555_5555, 5_000));

        // Even an error reported without a fresh begin drops the old book's
        // descriptor, rather than pairing book 4's identity with handle 5.
        store.finish_book_load(4, 0, BookLoadStatus::Ready);
        store.finish_book_load(5, 0, BookLoadStatus::Error);
        assert_eq!(store.loaded_book_snapshot(), None);
        assert_eq!(store.loaded_book_identity(book_id5), None);
    }

    /// A restored book is named by the reader state but never loaded, and
    /// staging the row under the Library cursor replaces it as the active
    /// entry. A departing save for it must still name it.
    #[test]
    fn a_restored_book_keeps_its_identity_once_another_row_is_staged() {
        let mut store = Box::new(ReaderStore::new());
        let restored = app_core::ReaderSource::sd(40).book_id();
        store.set_active_entry(
            40,
            "Dune.epub",
            Some(proto::library_path::BookRoot::Library),
            "Dune.epub",
            3_000,
            0x1234_5678,
            None,
            None,
        );
        assert!(store.adopt_active_as_reading_book(40));
        assert!(
            !store.adopt_active_as_reading_book(41),
            "not the staged row"
        );

        store.set_active_entry(
            33,
            "Emma.epub",
            Some(proto::library_path::BookRoot::Library),
            "Emma.epub",
            2_000,
            0x9abc_def0,
            None,
            None,
        );
        store.clear_folder_page();
        assert_eq!(store.current_catalog_identity(restored), (0, 0));
        assert_eq!(store.persisted_identity(restored), (0x1234_5678, 3_000));

        store.clear_catalog();
        assert_eq!(store.persisted_identity(restored), (0x1234_5678, 3_000));
        assert!(store.holds_book(restored));
        assert!(
            !store.holds_book(app_core::ReaderSource::sd(33).book_id()),
            "staged for the cursor, not named by the reader"
        );
    }

    /// A Ready load makes its book the reading book; a failed one leaves the
    /// book the reader rolls back to.
    #[test]
    fn only_a_ready_load_moves_the_reading_book() {
        let mut store = Box::new(ReaderStore::new());
        let book_id4 = app_core::ReaderSource::sd(4).book_id();
        let book_id5 = app_core::ReaderSource::sd(5).book_id();
        store.set_active_entry(
            4,
            "Book4.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book4.epub",
            4_000,
            0x4444_4444,
            None,
            None,
        );
        store.begin_book_load();
        store.finish_book_load(4, 0, BookLoadStatus::Ready);
        store.set_active_entry(
            5,
            "Book5.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book5.epub",
            5_000,
            0x5555_5555,
            None,
            None,
        );
        store.begin_book_load();
        store.finish_book_load(5, 0, BookLoadStatus::Error);
        store.set_active_entry(
            6,
            "Book6.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book6.epub",
            6_000,
            0x6666_6666,
            None,
            None,
        );
        assert_eq!(store.loaded_book_identity(book_id4), None);
        assert_eq!(
            store.reading_book_identity(book_id4),
            Some((0x4444_4444, 4_000))
        );
        assert_eq!(store.persisted_identity(book_id4), (0x4444_4444, 4_000));
        assert_eq!(store.reading_book_identity(book_id5), None);
    }

    /// The id the moves in these tests report for the copy that moved.
    const MOVED_COPY: proto::identity::BookId = match proto::identity::BookId::from_bytes([7; 16]) {
        Some(id) => id,
        None => panic!("a copy id"),
    };

    /// The restored and the loaded book both follow a proven move, so a
    /// departing save names the new place. Other books' moves change nothing.
    #[test]
    fn the_reading_and_loaded_books_follow_a_proven_move() {
        let mut store = Box::new(ReaderStore::new());
        let restored = app_core::ReaderSource::sd(0).book_id();
        let was = (0x9509_62c5, 11_716_929);
        let now = (0x2888_b329, 11_716_929);
        store.set_active_entry(
            0,
            "86 - Volume 02.epub",
            Some(proto::library_path::BookRoot::Library),
            "86/86 - Volume 02.epub",
            was.1,
            was.0,
            None,
            None,
        );
        assert!(store.adopt_active_as_reading_book(0));
        assert_eq!(store.identities_to_follow()[0], was);

        store.follow_move(
            (0x1234_5678, 99),
            MOVED_COPY,
            (0x8765_4321, 99),
            proto::library_path::BookRoot::Library,
            "Elsewhere.epub",
            true,
        );
        assert_eq!(
            store.reading_book_identity(restored),
            Some(was),
            "another book's move"
        );

        store.follow_move(
            was,
            MOVED_COPY,
            now,
            proto::library_path::BookRoot::Library,
            "86/MOVED/86 - Volume 02.epub",
            true,
        );
        assert_eq!(store.reading_book_identity(restored), Some(now));
        assert_eq!(store.persisted_identity(restored), now);
        let retained = store
            .retained_reader_snapshot(0)
            .expect("adopted reading snapshot survives move");
        assert_eq!(retained.identity, now);
        assert_eq!(retained.root, proto::library_path::BookRoot::Library);
        assert_eq!(retained.path, "86/MOVED/86 - Volume 02.epub");

        // A loaded book takes the new place along with the identity.
        store.begin_book_load();
        store.finish_book_load(0, 0, BookLoadStatus::Ready);
        let loaded = store.loaded_book_snapshot().expect("loaded").identity;
        store.follow_move(
            loaded,
            MOVED_COPY,
            (0x0bad_cafe, loaded.1),
            proto::library_path::BookRoot::CardRoot,
            "Moved Again.epub",
            true,
        );
        let snapshot = store.loaded_book_snapshot().expect("still loaded");
        assert_eq!(snapshot.identity, (0x0bad_cafe, loaded.1));
        assert_eq!(snapshot.path, "Moved Again.epub");
        assert_eq!(snapshot.root, proto::library_path::BookRoot::CardRoot);
    }

    #[test]
    fn a_loaded_books_move_renames_its_cache_and_owes_a_cover() {
        let mut store = ReaderStore::new();
        store.set_active_entry(
            0,
            "Dune.epub",
            Some(proto::library_path::BookRoot::Library),
            "Dune.epub",
            734_003,
            0x0123_4567,
            None,
            None,
        );
        store.set_cache_key(proto::cache::cache_key_from(0x0123_4567).as_str());
        store.begin_book_load();
        store.finish_book_load(0, 0, BookLoadStatus::Ready);
        store.note_cover_settled();
        let loaded = store.loaded_book_snapshot().expect("loaded").identity;

        // Another book's move changes nothing here.
        store.follow_move(
            (0x1234_5678, 99),
            MOVED_COPY,
            (0x8765_4321, 99),
            proto::library_path::BookRoot::Library,
            "Elsewhere.epub",
            true,
        );
        assert_eq!(store.cache_key(), "E1234567");
        assert!(store.cover_settled());

        // The cover is not carried, so the new directory has none yet.
        store.follow_move(
            loaded,
            MOVED_COPY,
            (0x0bad_cafe, loaded.1),
            proto::library_path::BookRoot::Library,
            "Shelf/Dune.epub",
            true,
        );
        assert_eq!(store.cache_key(), "EBADCAFE");
        assert!(!store.cover_settled());

        // The store does not follow into a directory another book holds,
        // clears the departed image directory key, and still owes the cover.
        store.note_cover_settled();
        let loaded = store.loaded_book_snapshot().expect("loaded").identity;
        store.follow_move(
            loaded,
            MOVED_COPY,
            (0x0fee_d123, loaded.1),
            proto::library_path::BookRoot::Library,
            "Attic/Dune.epub",
            false,
        );
        let snapshot = store.loaded_book_snapshot().expect("still loaded");
        assert_eq!(snapshot.identity, (0x0fee_d123, loaded.1));
        assert_eq!(snapshot.path, "Attic/Dune.epub");
        assert_eq!(store.cache_key(), "");
        assert!(!store.cover_settled());
    }

    /// Two copies can share a source hash and a byte size. The store follows
    /// the move of the copy it holds, and no other.
    #[test]
    fn a_twin_copys_move_leaves_the_loaded_book_where_it_is() {
        let held = proto::identity::BookId::from_bytes([3; 16]).expect("a copy id");
        let mut store = ReaderStore::new();
        store.set_active_entry(
            0,
            "Dune.epub",
            Some(proto::library_path::BookRoot::Library),
            "Dune.epub",
            734_003,
            0x0123_4567,
            None,
            Some(held),
        );
        store.set_cache_key(proto::cache::cache_key_from(0x0123_4567).as_str());
        assert!(store.adopt_active_as_reading_book(0));
        store.begin_book_load();
        store.finish_book_load(0, 0, BookLoadStatus::Ready);
        store.note_cover_settled();
        let loaded = store.loaded_book_snapshot().expect("loaded").identity;
        let book_id = app_core::ReaderSource::sd(0).book_id();

        store.follow_move(
            loaded,
            MOVED_COPY,
            (0x0bad_cafe, loaded.1),
            proto::library_path::BookRoot::Library,
            "Shelf/Twin.epub",
            true,
        );
        let snapshot = store.loaded_book_snapshot().expect("still loaded");
        assert_eq!(snapshot.identity, loaded);
        assert_eq!(snapshot.path, "Dune.epub");
        assert_eq!(store.reading_book_identity(book_id), Some(loaded));
        assert_eq!(store.cache_key(), "E1234567");
        assert!(store.cover_settled());

        // Its own copy's move is followed.
        store.follow_move(
            loaded,
            held,
            (0x0bad_cafe, loaded.1),
            proto::library_path::BookRoot::Library,
            "Shelf/Dune.epub",
            true,
        );
        let snapshot = store.loaded_book_snapshot().expect("still loaded");
        assert_eq!(snapshot.identity, (0x0bad_cafe, loaded.1));
        assert_eq!(snapshot.path, "Shelf/Dune.epub");
        assert_eq!(store.cache_key(), "EBADCAFE");
    }

    #[test]
    fn forgetting_the_loaded_book_drops_its_descriptor() {
        let mut store = Box::new(ReaderStore::new());
        let book_id = app_core::ReaderSource::sd(4).book_id();
        store.set_active_entry(
            4,
            "Book4.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book4.epub",
            4_000,
            0x4444_4444,
            None,
            None,
        );
        store.finish_book_load(4, 0, BookLoadStatus::Ready);
        store.forget_loaded_book();
        assert_eq!(store.loaded_index, None);
        assert_eq!(store.loaded_book_snapshot(), None);
        assert_eq!(store.loaded_book_identity(book_id), None);
    }

    /// When book 4 is loaded and book 5 is later staged as active (e.g. while
    /// navigating or preparing to open book 5), book_location(4) and
    /// source_identity(4) must not return book 5's path or identity.
    #[test]
    fn staged_active_book_does_not_mask_or_alias_loaded_book() {
        let mut store = Box::new(ReaderStore::new());
        let id4 = proto::identity::BookId::from_bytes([4u8; 16]).expect("an id");
        let id5 = proto::identity::BookId::from_bytes([5u8; 16]).expect("an id");
        let book_id4 = app_core::ReaderSource::sd(4).book_id();
        let book_id5 = app_core::ReaderSource::sd(5).book_id();

        // 1. Stage and finish loading Book 4
        store.set_active_entry(
            4,
            "/books/Book4.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book4.epub",
            4_000,
            0x4444_4444,
            None,
            Some(id4),
        );
        store.finish_book_load(4, 0, BookLoadStatus::Ready);

        assert_eq!(
            store.book_location(4),
            Some((proto::library_path::BookRoot::Library, "Book4.epub"))
        );
        assert_eq!(
            store.current_catalog_identity(book_id4),
            (0x4444_4444, 4_000)
        );

        // 2. Stage Book 5 as active (before Book 5 finishes loading, Book 4 is still loaded)
        store.set_active_entry(
            5,
            "/books/Book5.epub",
            Some(proto::library_path::BookRoot::Library),
            "Book5.epub",
            5_000,
            0x5555_5555,
            None,
            Some(id5),
        );

        // Book 5 is active: book_location(5) and source_identity(5) return Book 5's data.
        assert_eq!(
            store.book_location(5),
            Some((proto::library_path::BookRoot::Library, "Book5.epub"))
        );
        assert_eq!(
            store.current_catalog_identity(book_id5),
            (0x5555_5555, 5_000)
        );

        // Book 4 is still loaded: book_location(4), source_identity(4), and loaded_book_snapshot
        // must continue to return Book 4's data, completely isolated from Book 5.
        assert_eq!(
            store.book_location(4),
            Some((proto::library_path::BookRoot::Library, "Book4.epub"))
        );
        assert_eq!(
            store.current_catalog_identity(book_id4),
            (0x4444_4444, 4_000)
        );
        let snap4 = store.loaded_book_snapshot().expect("loaded snapshot");
        assert_eq!(snap4.path, "Book4.epub");
        assert_eq!(snap4.identity, (0x4444_4444, 4_000));
        assert_eq!(snap4.copy_id, Some(id4));
    }

    /// Invariant: a move that fails leaves browsing exactly where it was.
    ///
    /// The failure word every reader of it takes to mean standstill is only
    /// honest if this holds. Without it the app keeps a depth and a row set
    /// for one folder while the store sits in another, and every later
    /// command lands somewhere the screen is not describing.
    #[test]
    fn a_restored_checkpoint_puts_browsing_back_exactly() {
        let mut store = Box::new(ReaderStore::new());
        store.set_folder_counts(upload_store::library::RowCounts {
            shelf_books: 2,
            root_books: 1,
            shelf_folders: 3,
        });
        store.browse_mut().set_count(6);
        store
            .browse_mut()
            .choose(4, "Dune.epub", app_core::browse::Row::Book);
        store.begin_folder_page(0);
        store.push_folder_row(
            "Dune.epub",
            embedded_sdmmc::ShortFileName::this_dir(),
            false,
            12,
            proto::library_path::BookRoot::Library,
        );

        let point = store.browse_checkpoint();
        let was = (
            store.browse().path().clone(),
            store.browse().selection(),
            store.browse().count(),
            store.folder_counts(),
        );

        // Descend, and list the folder that was entered.
        assert_eq!(
            store
                .browse_mut()
                .choose(5, "Fiction", app_core::browse::Row::Folder),
            app_core::browse::Chosen::Entered
        );
        store.set_folder_counts(upload_store::library::RowCounts {
            shelf_books: 9,
            root_books: 0,
            shelf_folders: 0,
        });
        store.browse_mut().set_count(9);
        assert_ne!(store.browse().path().as_str(), was.0.as_str());

        // The listing fails, so the move is undone.
        store.restore_browse(point);
        assert_eq!(store.browse().path().as_str(), was.0.as_str());
        assert_eq!(store.browse().selection(), was.1);
        assert_eq!(store.browse().count(), was.2);
        assert_eq!(store.folder_counts(), was.3);
        assert!(
            store.folder_rows().is_empty(),
            "the rows are read again from the position that came back",
        );
    }

    /// Leaving is undone the same way, trail included: a return that could
    /// not list its parent must not have spent the row it was going back to.
    #[test]
    fn a_restored_checkpoint_puts_a_departure_back_too() {
        let mut store = Box::new(ReaderStore::new());
        store.browse_mut().set_count(4);
        assert_eq!(
            store
                .browse_mut()
                .choose(2, "Fiction", app_core::browse::Row::Folder),
            app_core::browse::Chosen::Entered
        );
        store.browse_mut().set_count(3);
        store
            .browse_mut()
            .choose(1, "Dune.epub", app_core::browse::Row::Book);

        let point = store.browse_checkpoint();
        let inside = store.browse().path().clone();
        assert!(store.browse_mut().leave());
        assert!(store.browse().is_root());

        store.restore_browse(point);
        assert_eq!(store.browse().path().as_str(), inside.as_str());
        assert_eq!(store.browse().selection(), 1);
        // And leaving still works afterwards, landing on the row it was
        // entered from: the trail came back with the path.
        assert!(store.browse_mut().leave());
        assert!(store.browse().is_root());
        store.browse_mut().set_count(4);
        assert_eq!(store.browse().selection(), 2);
    }

    /// Invariant: a trim/restore round trip returns all three arena counters.
    ///
    /// A unit test rather than an integration one because the counters are
    /// crate-private -- which is the point of them -- and this asserts the
    /// property directly rather than through a caller that happens to rebuild
    /// the page index straight afterwards and mask a partial restore.
    #[test]
    fn a_trim_and_restore_round_trip_returns_all_three_counters() {
        let mut store = Box::new(ReaderStore::new());
        store.block_count = 40;
        store.page_count = 5;
        store.text_len = 900;

        let tail = store.trim_to_page_boundary(30, 4);
        assert_eq!(store.block_count, 30, "the trim should cut the blocks");
        assert_eq!(store.page_count, 4, "the trim should drop the partial page");
        assert_eq!(
            store.text_len, 0,
            "the trim should follow the cut block's text offset"
        );

        store.restore_trimmed(tail);
        assert_eq!(
            (store.block_count, store.page_count, store.text_len),
            (40, 5, 900),
            "all three counters describe one arena and must come back together"
        );
    }

    /// Push one line of body text at a chosen place in the content stream,
    /// the way the build does.
    fn push_line(store: &mut ReaderStore, spine: u16, line: &str, offset: u32) {
        assert!(store.push_line_block(
            line,
            FontStyle::Regular,
            TextRole::Body,
            TextAlign::Left,
            true,
            ContentAnchor::at(spine, offset),
        ));
    }

    /// A resident Contents row numbers its chapter from 1, and shows no number
    /// when no page starts it. The jump to either one still goes to page 0, and
    /// a chapter at `u16::MAX` keeps that target and shows page 65,536.
    #[test]
    fn resident_rows_show_one_for_the_first_page_and_nothing_for_an_unbuilt_chapter() {
        let mut store = Box::new(ReaderStore::new());
        // Spine 0 opens the book, spine 3 starts on page 7, spine 4 starts at
        // the last representable u16 target, spine 5 has no built section, and
        // -1 is a nav entry that resolved to no spine.
        let spines: [i16; 5] = [0, 3, 4, 5, -1];
        for spine in spines {
            assert!(store.push_toc_record("", 1, spine));
        }
        let mut sec_id = 0;
        let mut section = |spine, start_page, page_count| {
            let r = BookV2SectionRecord {
                section: sec_id,
                spine,
                start_page,
                page_count,
                ..EMPTY_BOOK_SECTION_RECORD
            };
            sec_id += 1;
            r
        };
        store.set_book_index(
            u32::from(u16::MAX) + 7,
            true,
            &[
                section(0, 0, 7),
                section(3, 7, 30_000),
                section(3, 30_007, 30_000),
                section(3, 60_007, 5_528),
                section(4, u32::from(u16::MAX), 7),
            ],
        );
        crate::layout::rebuild_toc_page_targets(&mut store);

        let rows: std::vec::Vec<u32> = (0..spines.len())
            .map(|index| store.toc_item(index).expect("a resident row").page)
            .collect();
        assert_eq!(rows, [1, 8, u32::from(u16::MAX) + 1, 0, 0]);
        assert_eq!(
            chapter_pages_for_event(&store)[..spines.len()],
            [0, 7, u16::MAX, 0, 0]
        );
    }

    /// A long chapter flushes on a page boundary and carries its unfinished
    /// last page into the next section, where it becomes page zero. That page
    /// keeps its place in the content stream: the section record written for
    /// the next section is taken from it, and a saved place resolves through
    /// those records to find which section holds it.
    #[test]
    fn a_carried_page_keeps_where_it_opens() {
        let mut store = Box::new(ReaderStore::new());
        for index in 0..4u32 {
            push_line(&mut store, 5, "a line of body text", 100 + index * 20);
        }
        assert!(store.set_cached_page(
            0,
            PageRecord {
                first_block: 0,
                block_count: 2
            },
            5,
        ));
        assert!(store.set_cached_page(
            1,
            PageRecord {
                first_block: 2,
                block_count: 2
            },
            5,
        ));
        store.page_count = 2;
        crate::layout::rebuild_page_offsets(&mut store);
        assert_eq!(store.page_anchor(1), Some(ContentAnchor::at(5, 140)));

        store.carry_last_page(2);
        crate::layout::rebuild_page_index(&mut store);
        assert_eq!(
            store.page_anchor(0),
            Some(ContentAnchor::at(5, 140)),
            "the carried page opens where it opened before it moved"
        );
    }

    /// A spacing change re-walks heights over the same wrap points, so the
    /// pages move while the lines stay put. Page offsets that came in with the
    /// old breaks describe pages that are gone.
    #[test]
    fn a_repagination_moves_the_offsets_with_the_pages() {
        let mut store = Box::new(ReaderStore::new());
        for index in 0..4u32 {
            push_line(&mut store, 2, "a line of body text", 40 + index * 9);
        }

        // As loaded: two pages of two lines.
        assert!(store.set_cached_page(
            0,
            PageRecord {
                first_block: 0,
                block_count: 2
            },
            2,
        ));
        assert!(store.set_cached_page(
            1,
            PageRecord {
                first_block: 2,
                block_count: 2
            },
            2,
        ));
        store.page_count = 2;
        crate::layout::rebuild_page_offsets(&mut store);

        // The breaks move: every line opens a page now. Driven through the
        // real walk rather than by writing page records, so the call that
        // re-derives the offsets is on the path this covers.
        store.block_page_break_before[1..4].fill(true);
        crate::layout::rebuild_page_index(&mut store);
        assert_eq!(store.page_count, 4, "one line per page now");

        assert_eq!(
            (0..4)
                .map(|page| store.page_anchor(page).map(|anchor| anchor.offset))
                .collect::<heapless::Vec<_, 4>>()
                .as_slice(),
            &[Some(40), Some(49), Some(58), Some(67)],
            "each page opens where its own first line opens"
        );
    }

    /// Style markers and formatting bytes in a cached line do not advance the
    /// content offset.
    #[test]
    fn a_styled_line_does_not_move_the_stream_by_its_rendered_length() {
        let mut store = Box::new(ReaderStore::new());
        // "an ", then italic "italic", then " word": two markers, four bytes
        // of rendering that are not content.
        let mut styled = heapless::String::<32>::new();
        let _ = styled.push_str("an ");
        let _ = styled.push(display::font::STYLE_MARKER);
        let _ = styled.push('1');
        let _ = styled.push_str("italic");
        let _ = styled.push(display::font::STYLE_MARKER);
        let _ = styled.push('0');
        let _ = styled.push_str(" word");
        let plain = "an italic word";
        assert_eq!(
            styled.len(),
            plain.len() + 4,
            "the fixture has to carry markers for this to be about them"
        );

        push_line(&mut store, 1, &styled, 1_000);
        push_line(&mut store, 1, "the line after it", 1_015);

        store.block_page_break_before[1] = true;
        crate::layout::rebuild_page_index(&mut store);
        assert_eq!(store.page_count, 2);
        assert_eq!(
            store.page_anchor(0),
            Some(ContentAnchor::at(1, 1_000)),
            "the first page opens where the build said"
        );
        assert_eq!(
            store.page_anchor(1),
            Some(ContentAnchor::at(1, 1_015)),
            "and the next one 15 on, the content's length plus its separator, \
             not the 19 bytes the rendering takes"
        );
    }

    /// The layout rebuilds the page index when the last block's placement
    /// changes late, and a page the block opens adopts the line's offset.
    /// A paragraph gap alone cannot open a page (the gap is not ink), so
    /// the late change here is a forced break.
    #[test]
    fn a_block_moved_by_a_late_break_takes_its_offset_along() {
        let mut store = Box::new(ReaderStore::new());
        push_line(&mut store, 4, "the first line", 500);
        push_line(&mut store, 4, "the second line", 515);

        let (mut cursor, _) = crate::layout::rebuild_page_index(&mut store);
        assert_eq!(store.page_count, 1, "both lines start on one page");

        // The break pushes the last block off the page it had joined.
        store.block_page_break_before[1] = true;
        crate::layout::replace_last_block(&mut store, &mut cursor, 1);

        assert_eq!(store.page_count, 2, "the block moved to a page of its own");
        assert_eq!(
            store.page_anchor(1),
            Some(ContentAnchor::at(4, 515)),
            "and the page opens where that line opens"
        );
    }

    /// A line named a paragraph's last after it opened a page is a widow.
    /// The line before it moves to that page, and the page opens where the
    /// moved line does.
    #[test]
    fn a_line_marked_last_after_it_opened_a_page_takes_the_line_before_along() {
        let mut store = Box::new(ReaderStore::new());
        let mut cursor = ui::reading::PageIndexCursor::start(store.page_box());
        // Push one paragraph a line at a time until a line opens a page.
        let mut lines = 0usize;
        while store.page_count < 2 {
            assert!(store.push_line_block(
                "a line of the paragraph",
                FontStyle::Regular,
                TextRole::Body,
                TextAlign::Left,
                false,
                ContentAnchor::at(4, 100 * lines as u32),
            ));
            crate::layout::place_appended_block(&mut store, &mut cursor, lines, false);
            lines += 1;
        }
        let last = lines - 1;
        assert_eq!(store.page_first_block(1), last, "the line opened the page");
        assert_eq!(
            store.page_anchor(1),
            Some(ContentAnchor::at(4, 100 * last as u32))
        );

        store.mark_last_block_paragraph_end();
        assert_eq!(
            crate::layout::replace_last_block(&mut store, &mut cursor, last),
            Some(false),
            "the placement changed and the index was rebuilt"
        );
        assert_eq!(store.page_count, 2);
        assert_eq!(
            store.page_first_block(1),
            last - 1,
            "two lines open the page"
        );
        assert_eq!(store.pages[0].block_count as usize, last - 1);
        assert_eq!(
            store.page_anchor(1),
            Some(ContentAnchor::at(4, 100 * (last as u32 - 1)))
        );
        // The same mark on a line that stays put rebuilds nothing.
        assert!(store.push_line_block(
            "the next paragraph",
            FontStyle::Regular,
            TextRole::Body,
            TextAlign::Left,
            false,
            ContentAnchor::at(4, 100 * lines as u32),
        ));
        crate::layout::place_appended_block(&mut store, &mut cursor, lines, false);
        store.mark_last_block_paragraph_end();
        assert_eq!(
            crate::layout::replace_last_block(&mut store, &mut cursor, lines),
            None
        );
        let pages = store.pages[..store.page_count].to_vec();
        crate::layout::rebuild_page_index(&mut store);
        assert_eq!(&store.pages[..store.page_count], &pages[..]);
    }

    #[test]
    fn incremental_appends_do_not_change_recorded_pages_after_overflow() {
        let mut store = Box::new(ReaderStore::new());
        let mut cursor = ui::reading::PageIndexCursor::start(store.page_box());
        let mut overflowed = false;
        // Fill the page table with forced one-line pages, then open an
        // unrecorded page without exhausting the block arena.
        for index in 0..=MAX_READER_PAGES {
            push_line(&mut store, 4, "short page", index as u32 * 100);
            store.block_page_break_before[index] = index > 0;
            overflowed =
                crate::layout::place_appended_block(&mut store, &mut cursor, index, overflowed);
        }
        assert!(overflowed);
        assert_eq!(store.page_count, MAX_READER_PAGES);
        let recorded = store.pages.to_vec();
        let offsets = store.page_offset;

        // Fill the unrecorded page with a paragraph. On overflow name the
        // incoming line its last: it must pull the preceding line along.
        let mut pulled = false;
        for index in MAX_READER_PAGES + 1..store.blocks.len() {
            assert!(store.push_line_block(
                "a line of the paragraph",
                FontStyle::Regular,
                TextRole::Body,
                TextAlign::Left,
                false,
                ContentAnchor::at(4, index as u32 * 100),
            ));
            let mut probe = cursor;
            if matches!(
                probe.place_next_block(&*store, index),
                ui::reading::BlockPlacement::NewPage { .. }
            ) {
                store.mark_last_block_paragraph_end();
                probe = cursor;
                pulled = matches!(
                    probe.place_next_block(&*store, index),
                    ui::reading::BlockPlacement::NewPage { pulled: 1 }
                );
            }
            overflowed =
                crate::layout::place_appended_block(&mut store, &mut cursor, index, overflowed);
            assert!(overflowed);
            assert_eq!(&store.pages[..], &recorded[..]);
            assert_eq!(store.page_offset, offsets);
            if pulled {
                break;
            }
        }
        assert!(pulled, "the test must exercise a pull past the page table");
        assert!(crate::layout::rebuild_page_index(&mut store).1);
        assert_eq!(&store.pages[..], &recorded[..]);
        assert_eq!(store.page_offset, offsets);
    }

    /// Lay a book out as pages, the way a build does: each entry is one
    /// page's first line and where that line begins in the spine item's
    /// content. Two layouts of one book differ only in where the breaks
    /// fall, so these tests vary that and nothing else.
    fn lay_out(store: &mut ReaderStore, spine: u16, starts: &[u32]) {
        for (index, offset) in starts.iter().enumerate() {
            assert!(store.set_cached_page(
                index,
                PageRecord {
                    first_block: index as u16,
                    block_count: 1,
                },
                spine,
            ));
            assert!(store.set_cached_page_offset(index, *offset));
        }
        store.page_count = starts.len();
    }

    #[test]
    fn a_page_reports_the_anchor_it_starts_at() {
        let mut store = Box::new(ReaderStore::new());
        lay_out(&mut store, 3, &[0, 512, 1_024]);
        assert_eq!(store.page_anchor(0), Some(ContentAnchor::at(3, 0)));
        assert_eq!(store.page_anchor(2), Some(ContentAnchor::at(3, 1_024)));
        assert_eq!(store.page_anchor(3), None, "past the resident pages");
    }

    #[test]
    fn a_place_resolves_to_the_page_that_holds_it() {
        let mut store = Box::new(ReaderStore::new());
        lay_out(&mut store, 0, &[0, 512, 1_024]);
        assert_eq!(
            store.resident_page_containing(ContentAnchor::at(0, 0)),
            Some(0),
            "a page owns its own start"
        );
        assert_eq!(
            store.resident_page_containing(ContentAnchor::at(0, 511)),
            Some(0),
            "and everything up to the next start"
        );
        assert_eq!(
            store.resident_page_containing(ContentAnchor::at(0, 512)),
            Some(1),
            "which the next page owns"
        );
        assert_eq!(
            store.resident_page_containing(ContentAnchor::at(0, 9_999)),
            Some(2),
            "a place past the last break is on the last page"
        );
    }

    #[test]
    fn a_place_before_the_resident_window_asks_for_a_load() {
        let mut store = Box::new(ReaderStore::new());
        lay_out(&mut store, 4, &[0, 512]);
        assert_eq!(
            store.resident_page_containing(ContentAnchor::at(2, 800)),
            None,
            "an earlier spine item is not in this window"
        );
        assert_eq!(
            store.resident_page_containing(ContentAnchor::at(9, 0)),
            Some(1),
            "a later one resolves to the last page, which is where reading \
             continues while the next section loads"
        );
    }

    /// Re-laying out the same content with different typography preserves
    /// the content anchor even when page boundaries shift.
    #[test]
    fn the_same_place_survives_a_relayout() {
        let place = ContentAnchor::at(1, 700);

        // A larger font: fewer words per page, so breaks come often.
        let mut large = Box::new(ReaderStore::new());
        lay_out(&mut large, 1, &[0, 240, 480, 720, 960]);
        let on_large = large
            .resident_page_containing(place)
            .expect("the place is on a page");

        // A smaller font over the same content: the same text, broken later.
        let mut small = Box::new(ReaderStore::new());
        lay_out(&mut small, 1, &[0, 600, 1_200]);
        let on_small = small
            .resident_page_containing(place)
            .expect("the place is on a page here too");

        assert_ne!(on_large, on_small, "the page number is not the same");
        for (store, page) in [(&large, on_large), (&small, on_small)] {
            let start = store.page_anchor(page).expect("a start");
            assert!(start <= place, "and each page begins at or before it");
            if let Some(next) = store.page_anchor(page + 1) {
                assert!(place < next, "and ends before the next one begins");
            }
        }
    }

    #[test]
    fn reader_store_folder_rows_and_checkpoints_default_empty() {
        let store = Box::new(ReaderStore::new());
        assert!(store.folder_checkpoints.iter().all(|c| c.is_none()));
        assert_eq!(store.folder_checkpoint_next, 0);
        for row in store.folder_rows.iter() {
            assert_eq!(row.alias, embedded_sdmmc::ShortFileName::this_dir());
            assert_eq!(row.name.len(), 0);
            assert_eq!(row.size, 0);
            assert!(!row.is_dir);
        }
    }

    #[test]
    fn resident_book_metadata_is_replaced_and_cleared_with_its_page() {
        let mut store = Box::new(ReaderStore::new());
        let alias = embedded_sdmmc::ShortFileName::this_dir();
        let at = proto::library_path::BookRoot::Library;
        store.begin_folder_page(0);
        store.push_folder_row("first.epub", alias, false, 123, at);
        store.set_last_folder_label("First Book");
        store.set_last_folder_metadata("Galaxy Tales", " Volume 3", "3", 75);
        let row = &store.folder_rows()[0];
        assert_eq!(row.name.as_str(), "first.epub");
        assert_eq!(row.display_label.as_str(), "First Book");
        assert_eq!(row.series.as_str(), "Galaxy Tales");
        assert_eq!(row.title_suffix.as_str(), " Volume 3");
        assert_eq!(row.volume.as_str(), "3");
        assert_eq!(row.title_len, 75);

        store.begin_folder_page(0);
        store.push_folder_row("folder", alias, true, 0, at);
        let folder = &store.folder_rows()[0];
        assert_eq!(folder.name.as_str(), "folder");
        assert!(folder.display_label.is_empty());
        assert!(folder.series.is_empty());
        assert!(folder.title_suffix.is_empty());
        assert!(folder.volume.is_empty());

        store.begin_folder_page(0);
        store.push_folder_row("new.epub", alias, false, 456, at);
        let plain = &store.folder_rows()[0];
        assert_eq!(plain.name.as_str(), "new.epub");
        assert!(plain.series.is_empty());
        assert!(plain.title_suffix.is_empty());
        assert!(
            plain.volume.is_empty(),
            "a new book cannot inherit an old volume"
        );
    }

    /// A Contents row off the card numbers its chapter from 1, and shows no
    /// number when no built section starts it. The jump target answers 0 for
    /// both the first page and an unknown chapter, so it cannot stand in.
    #[test]
    fn overview_rows_show_one_for_the_first_page_and_nothing_for_an_unbuilt_chapter() {
        let mut store = Box::new(ReaderStore::new());
        // Spine 0 opens the book, spine 3 starts on page 7, spine 5 is past
        // where the walk has reached, and -1 is a nav entry that resolved to
        // no spine. The index is partial: in a whole one, spine 5 with no
        // section would be an empty chapter at the end of the book.
        let spines: [i16; 4] = [0, 3, 5, -1];
        for (index, spine) in spines.iter().enumerate() {
            let record = proto::cache::TocChapterRecord {
                spine_index: *spine,
                level: 1,
                title_len: 0,
                title: [0; TOC_CHAPTER_TITLE_BYTES],
            };
            let base = index * TOC_CHAPTER_RECORD_BYTES;
            proto::cache::encode_toc_chapter(&record, &mut store.text[base..])
                .expect("a record fits the text buffer");
        }
        store.set_toc_window(0, spines.len(), spines.len());
        let mut sec_id = 0;
        let mut section = |spine, start_page| {
            let r = BookV2SectionRecord {
                section: sec_id,
                spine,
                start_page,
                page_count: 7,
                ..EMPTY_BOOK_SECTION_RECORD
            };
            sec_id += 1;
            r
        };
        store.set_book_index(20, true, &[section(0, 0), section(3, 7)]);

        let rows: std::vec::Vec<u32> = (0..spines.len())
            .map(|index| store.overview_row_page(index))
            .collect();
        assert_eq!(rows, [1, 8, 0, 0]);
        assert_eq!(store.overview_page_at(0), 0, "the first page is page 0");
        assert_eq!(store.overview_page_at(2), 0, "and so is an unbuilt one");
    }

    /// An empty chapter's row, off the card or resident, shows the page a
    /// jump to it lands on: where the next text starts, or the last page.
    #[test]
    fn an_empty_chapter_row_shows_the_page_its_jump_lands_on() {
        let mut store = Box::new(ReaderStore::new());
        // Spines 1 and 3 render nothing, so only 0 and 2 have sections.
        let spines: [i16; 4] = [0, 1, 2, 3];
        for (index, spine) in spines.iter().enumerate() {
            let record = proto::cache::TocChapterRecord {
                spine_index: *spine,
                level: 1,
                title_len: 0,
                title: [0; TOC_CHAPTER_TITLE_BYTES],
            };
            let base = index * TOC_CHAPTER_RECORD_BYTES;
            proto::cache::encode_toc_chapter(&record, &mut store.text[base..])
                .expect("a record fits the text buffer");
        }
        store.set_toc_window(0, spines.len(), spines.len());
        let mut sec_id = 0;
        let mut section = |spine, start_page| {
            let r = BookV2SectionRecord {
                section: sec_id,
                spine,
                start_page,
                page_count: 7,
                ..EMPTY_BOOK_SECTION_RECORD
            };
            sec_id += 1;
            r
        };
        store.set_book_index(20, false, &[section(0, 0), section(2, 7)]);

        let jumps: std::vec::Vec<u32> = (0..spines.len())
            .map(|index| u32::from(store.overview_page_at(index)))
            .collect();
        assert_eq!(jumps, [0, 7, 7, 19]);
        let rows: std::vec::Vec<u32> = (0..spines.len())
            .map(|index| store.overview_row_page(index))
            .collect();
        assert_eq!(rows, [1, 8, 8, 20]);

        for spine in spines {
            assert!(store.push_toc_record("Chapter", 1, spine));
        }
        crate::layout::rebuild_toc_page_targets(&mut store);
        let resident: std::vec::Vec<u32> = (0..spines.len())
            .map(|index| store.toc_item(index).expect("resident row").page)
            .collect();
        assert_eq!(resident, rows);
    }

    /// The overview's full count outlives the resident list, which every
    /// open clears, a jump within the same book included; only
    /// `clear_toc_total` drops it.
    #[test]
    fn the_contents_count_outlives_the_resident_list() {
        let mut store = Box::new(ReaderStore::new());
        store.set_toc_window(0, 200, 200);
        store.set_text_holds_toc(false);

        store.begin_book_load();
        for title in ["One", "Two", "Three"] {
            assert!(store.push_toc_record(title, 1, 0));
        }
        assert_eq!(store.chapter_count_for_ui(), 200);

        store.clear_toc_total();
        assert_eq!(store.chapter_count_for_ui(), 3);
        assert_eq!(store.overview_chapter_count(), 3);
    }

    #[test]
    fn push_line_block_reports_full_block_capacity_and_preserves_nbsp() {
        let mut store = Box::new(ReaderStore::new());
        assert!(store.push_line_block(
            "\u{00A0}— Bonjour",
            FontStyle::Regular,
            TextRole::Body,
            TextAlign::Left,
            true,
            ContentAnchor::at(0, 0),
        ));
        assert_eq!(store.block_count(), 1);
        assert_eq!(store.block_text(0), "\u{00A0}— Bonjour");

        store.block_count = store.blocks.len();
        assert!(
            !store.push_line_block(
                "overflow line",
                FontStyle::Regular,
                TextRole::Body,
                TextAlign::Left,
                true,
                ContentAnchor::at(0, 20),
            ),
            "full block table must report false so the section flushes instead of dropping lines",
        );
        assert!(
            store.push_line_block(
                "   ",
                FontStyle::Regular,
                TextRole::Body,
                TextAlign::Left,
                true,
                ContentAnchor::at(0, 20),
            ),
            "an empty line still succeeds as a no-op",
        );
    }

    #[test]
    fn begin_book_load_clears_title_author_toc_and_sections() {
        let mut store = Box::new(ReaderStore::new());
        let _ = store.title.push_str("Old Title");
        let _ = store.author.push_str("Old Author");
        assert!(store.push_toc_record("Chapter 1", 1, 0));
        assert!(store.book_sections.push(BookV2SectionRecord {
            section: 0,
            spine: 0,
            start_page: 0,
            page_count: 5,
            logical_offset: 0,
            partial: false,
        }));
        store.book_total_pages = 5;

        store.begin_book_load();

        assert!(store.title.is_empty());
        assert!(store.author.is_empty());
        assert_eq!(store.toc_count(), 0);
        assert!(store.book_sections.is_empty());
        assert_eq!(store.book_total_pages, 0);
    }

    #[test]
    fn begin_book_load_keeping_toc_preserves_toc_and_sections() {
        let mut store = Box::new(ReaderStore::new());
        let _ = store.title.push_str("Title");
        assert!(store.push_toc_record("Chapter 1", 1, 0));
        assert!(store.book_sections.push(BookV2SectionRecord {
            section: 0,
            spine: 0,
            start_page: 0,
            page_count: 5,
            logical_offset: 0,
            partial: false,
        }));
        store.book_total_pages = 5;

        store.begin_book_load_keeping_toc();

        assert_eq!(store.toc_count(), 1);
        assert_eq!(store.book_sections.len(), 1);
        assert_eq!(store.book_total_pages, 5);
    }

    #[test]
    fn commit_book_index_preserves_chapter_start_ready_state() {
        let mut store = Box::new(ReaderStore::new());
        store.chapter_start_ready = true;
        store.commit_book_index(10, false);
        assert!(store.chapter_start_ready);
        assert_eq!(store.book_total_pages, 10);
    }

    /// A book open on its first chapter: three pages of two lines each,
    /// resident, in a book whose index names two chapters.
    fn store_reading_three_pages() -> Box<ReaderStore> {
        let mut store = Box::new(ReaderStore::new());
        store.init_runtime_defaults();
        for index in 0..6u32 {
            push_line(&mut store, 0, "a line of body text", index * 20);
        }
        for page in 0..3u16 {
            let record = PageRecord {
                first_block: page * 2,
                block_count: 2,
            };
            assert!(store.set_cached_page(usize::from(page), record, 0));
        }
        store.page_count = 3;
        store.loaded_index = Some(0);
        store.reader_status = BookLoadStatus::Ready;
        store.current_section_start_page = 0;
        store.current_section_page_count = 3;
        store.book_total_pages = 8;
        for (section, spine, start_page, page_count) in [(0, 0, 0, 3), (1, 1, 3, 5)] {
            assert!(store.book_sections.push(BookV2SectionRecord {
                logical_offset: 0,
                section,
                spine,
                start_page,
                page_count,
                partial: false,
            }));
        }
        assert!(store.covers_global_page(0, 1));
        store
    }

    /// Every input the page draw reads moves the page's digest. Each change
    /// here is to page 1, the page the digest is taken for, or to state the
    /// whole page hangs on.
    #[test]
    fn each_input_a_page_draw_reads_moves_its_digest() {
        type Change = (&'static str, fn(&mut ReaderStore));
        let changes: &[Change] = &[
            ("another book", |s| s.loaded_index = Some(1)),
            ("another book handle", |s| s.loaded_handle = Some(1)),
            ("no book", |s| s.loaded_index = None),
            ("a load under way", |s| {
                s.reader_status = BookLoadStatus::Loading
            }),
            ("a failed load", |s| s.reader_status = BookLoadStatus::Error),
            ("the type size", |s| {
                s.type_settings.size = display::font::FontSize::Large
            }),
            ("the typeface", |s| {
                s.type_settings.family = display::font::FontFamily::Custom
            }),
            ("the margins", |s| {
                s.type_settings.margins = display::font::Margins::Wide
            }),
            ("the orientation", |s| s.portrait = !s.portrait),
            ("the contents list in the text buffer", |s| {
                s.text_holds_toc = true
            }),
            ("a section still being built", |s| s.section_partial = true),
            ("the image mode", |s| s.image_mode = 1),
            ("a book with images", |s| s.book_has_images = true),
            ("the pack the layout names", |s| s.type_settings.pack = 1),
            ("the pack listed at the layout's place", |s| {
                s.font_pack_count = 1;
                s.font_pack_ids[0] = 9;
            }),
            ("the file of the layout's pack", |s| {
                s.font_pack_count = 1;
                s.font_pack_files[0] = FontPackFile::new("A.FNT").unwrap();
            }),
            ("a font pack arriving", |s| s.custom_font_available = true),
            ("another font pack", |s| s.custom_font_identity = 7),
            ("a face of the pack", |s| {
                s.custom_font_face_count = 1;
                s.custom_font_faces[0].size_px = 22;
            }),
            ("where the section starts", |s| {
                s.current_section_start_page = 1
            }),
            ("how many pages the section has", |s| {
                s.current_section_page_count = 2
            }),
            ("how many page records are resident", |s| s.page_count = 2),
            ("a longer chapter, for the page counter", |s| {
                assert!(s.book_sections.push(BookV2SectionRecord {
                    logical_offset: 0,
                    section: 2,
                    spine: 0,
                    start_page: 8,
                    page_count: 4,
                    partial: false,
                }));
            }),
            ("a book total that clamps the page", |s| {
                s.book_total_pages = 1
            }),
            ("the page's first block", |s| s.pages[1].first_block = 1),
            ("the page's block count", |s| s.pages[1].block_count = 1),
            ("a heading before the page", |s| {
                s.blocks[1].role = TextRole::Heading1
            }),
            ("a block's record", |s| s.blocks[2].line_count = 2),
            ("a block's role", |s| s.blocks[3].role = TextRole::Heading1),
            ("a block's alignment", |s| {
                s.blocks[3].align = TextAlign::Center
            }),
            ("a block's style", |s| s.block_styles[2] = FontStyle::Italic),
            ("a page break before a block", |s| {
                s.block_page_break_before[3] = true
            }),
            ("a paragraph end", |s| {
                s.block_paragraph_end[2] = !s.block_paragraph_end[2]
            }),
            ("a paragraph start", |s| {
                s.block_paragraph_start[3] = !s.block_paragraph_start[3]
            }),
            ("a byte of a block's text", |s| {
                let at = s.blocks[3].text_offset as usize;
                s.text[at] = b'A';
            }),
            ("the live block range ending inside the page", |s| {
                s.block_count = 3
            }),
        ];
        let base = store_reading_three_pages();
        let digest = base.page_fingerprint(1);
        for (what, change) in changes {
            let mut store = store_reading_three_pages();
            assert_eq!(store.page_fingerprint(1), digest, "the fixture is fixed");
            change(&mut store);
            assert_ne!(store.page_fingerprint(1), digest, "{what}");
        }
    }

    fn pack(identity: u64, file: &str) -> FontPackEntry {
        FontPackEntry {
            identity,
            file: FontPackFile::new(file).expect("an 8.3 name"),
        }
    }

    fn custom(pack: u8) -> TypeSettings {
        TypeSettings {
            family: display::font::FontFamily::Custom,
            pack,
            ..TypeSettings::DEFAULT
        }
    }

    /// The faces count for the pack they were read from and for no other,
    /// and pages are keyed by a pack only while its faces are the ones held.
    #[test]
    fn resident_faces_serve_only_the_pack_they_were_read_from() {
        let mut store = Box::new(ReaderStore::new());
        assert_eq!(
            store.set_font_packs(&[pack(11, "A.FNT"), pack(22, "B.FNT")]),
            0,
            "nothing was listed before"
        );
        let face = proto::font_pack::FontPackFaceRecord {
            size_px: 22,
            ..proto::font_pack::FontPackFaceRecord::EMPTY
        };
        store.set_layout(custom(1), true);
        assert_eq!(store.custom_font_faces_wanted(), Some(1));
        assert!(!store.custom_font_available());
        assert_eq!(store.custom_font_identity(), 0, "no faces, no key");
        assert_eq!(store.custom_font_file(), Some("B.FNT"));

        store.set_font_pack_faces(22, &[face]);
        assert!(store.custom_font_available());
        assert_eq!(store.custom_font_faces_wanted(), None);
        assert_eq!(
            store.custom_font_identity(),
            ui::custom_font::layout_identity(22)
        );
        assert!(store.custom_font_face(22, 0).is_some());

        // The other pack's layout finds the same faces resident and does
        // not take them for its own.
        store.set_layout(custom(0), true);
        assert!(!store.custom_font_available());
        assert_eq!(store.custom_font_faces_wanted(), Some(0));
        assert!(store.custom_font_face(22, 0).is_none());
        assert_eq!(store.custom_font_identity(), 0);
        assert_eq!(
            store.custom_font_identity_for(custom(1)),
            ui::custom_font::layout_identity(22),
            "what the other layout is keyed by, once it is adopted"
        );

        // A built-in family is keyed by no pack, and wants no faces.
        store.set_layout(TypeSettings::DEFAULT, true);
        assert_eq!(store.custom_font_identity(), 0);
        assert_eq!(store.custom_font_faces_wanted(), None);
        assert_eq!(store.custom_font_file(), None);
        // A place past the end of the list names no pack.
        store.set_layout(custom(2), true);
        assert_eq!(store.custom_font_faces_wanted(), None);
        assert_eq!(store.custom_font_identity_for(custom(2)), 0);
    }

    /// A new list says which places still name the pack they named, and the
    /// one resident name follows its pack or is dropped.
    #[test]
    fn a_new_pack_list_says_which_places_kept_their_pack() {
        let mut store = Box::new(ReaderStore::new());
        store.set_font_packs(&[pack(11, "A.FNT"), pack(22, "B.FNT"), pack(33, "C.FNT")]);
        store.set_font_pack_name(1, "Bravo");
        assert_eq!(store.font_pack_name(1), "Bravo");
        assert_eq!(store.font_pack_name(0), "", "one name is resident");
        assert_eq!(store.font_pack_index(33), Some(2));
        assert_eq!(store.font_pack_index(0), None);
        assert_eq!(store.font_pack_with_file("C.FNT"), Some(2));

        // The third pack is replaced and a fourth is added.
        let kept = store.set_font_packs(&[
            pack(11, "A.FNT"),
            pack(22, "B.FNT"),
            pack(44, "C.FNT"),
            pack(55, "D.FNT"),
        ]);
        assert_eq!(kept, 0b0011);
        assert_eq!(store.font_pack_name(1), "Bravo");
        let list = store.font_list();
        assert!(store.font_place_kept(list, 2));
        assert!(store.font_place_kept(list - 1, 1));
        assert!(!store.font_place_kept(list - 1, 2), "replaced");
        assert!(
            !store.font_place_kept(list.wrapping_sub(2), 0),
            "older than is known"
        );

        // A pack that sorts first moves every place.
        let kept = store.set_font_packs(&[pack(5, "0.FNT"), pack(11, "A.FNT"), pack(22, "B.FNT")]);
        assert_eq!(kept, 0);
        assert_eq!(store.font_pack_name(1), "", "the name was the other pack's");
        assert_eq!(store.font_pack_count(), 3);
        assert_eq!(store.font_pack_identity(3), 0);

        // The faces of a pack that left the list serve no layout.
        store.set_layout(custom(2), true);
        store.set_font_pack_faces(22, &[]);
        assert!(store.custom_font_available());
        assert!(!store.layout_pack_lost());
        store.set_font_packs(&[pack(5, "0.FNT"), pack(11, "A.FNT"), pack(22, "B.FNT")]);
        assert!(!store.layout_pack_lost());
        store.set_font_packs(&[pack(5, "0.FNT")]);
        assert!(!store.custom_font_available());
        assert!(store.layout_pack_lost());
        store.set_layout(custom(2), true);
        assert!(!store.layout_pack_lost(), "the layout was adopted again");
        store.set_font_packs(&[]);
        assert_eq!(store.font_pack_count(), 0);
    }

    #[test]
    fn chapter_break_pages_follow_the_marked_sections() {
        let mut store = Box::new(ReaderStore::new());
        let section = |section: u16, start_page: u32, page_count: u16| BookV2SectionRecord {
            logical_offset: 0,
            section,
            spine: section,
            start_page,
            page_count,
            partial: false,
        };
        // Spine 1 runs over two sections, so only its first one is marked.
        for record in [
            section(0, 0, 3),
            section(1, 3, 9),
            section(2, 12, 6),
            section(3, 18, 2),
        ] {
            assert!(store.book_sections.push(record));
        }
        store.chapter_start[..4].copy_from_slice(&[1, 2, 0, 3]);
        assert_eq!(
            store.chapter_break_pages().count(),
            0,
            "marks not loaded yet"
        );

        store.chapter_start_ready = true;
        store.chapter_start_section_count = 4;
        let pages: std::vec::Vec<u32> = store.chapter_break_pages().collect();
        assert_eq!(pages, [0, 3, 18]);

        // A section added after the marks were read leaves them stale.
        assert!(store.book_sections.push(section(4, 20, 5)));
        assert_eq!(store.chapter_break_pages().count(), 0);
    }

    /// What a background build of later chapters changes leaves the digest
    /// alone, as does everything a reading page never reads. The whole-store
    /// digest moves for each of them.
    #[test]
    fn what_a_page_draw_does_not_read_leaves_its_digest_alone() {
        type Change = (&'static str, fn(&mut ReaderStore));
        let changes: &[Change] = &[
            ("a later chapter built", |s| {
                s.book_total_pages = 20;
                assert!(s.book_sections.push(BookV2SectionRecord {
                    logical_offset: 0,
                    section: 2,
                    spine: 2,
                    start_page: 8,
                    page_count: 12,
                    partial: false,
                }));
            }),
            ("the book index finished", |s| {
                s.book_cache_ready = true;
                s.book_cache_partial = false;
            }),
            ("a contents row's page", |s| {
                s.toc_page[0] = 3;
                s.toc_page_known[0] = true;
            }),
            ("the chapter map", |s| {
                s.chapter_start[1] = 3;
                s.chapter_start_ready = true;
            }),
            ("another page's record", |s| s.pages[2].block_count = 1),
            ("another page's text", |s| {
                let at = s.blocks[5].text_offset as usize;
                s.text[at] = b'A';
            }),
            ("another page's block", |s| {
                s.blocks[0].align = TextAlign::Center
            }),
            ("the title", |s| {
                let _ = s.title.push_str("Title");
            }),
            ("the catalog", |s| s.catalog_epoch += 1),
            ("the name of the font pack", |s| {
                let _ = s.custom_font_name.push_str("Name");
            }),
            ("a degraded kerning build flag", |s| {
                s.kerning_degraded = true
            }),
        ];
        let base = store_reading_three_pages();
        let (digest, whole) = (base.page_fingerprint(1), base.fingerprint());
        for (what, change) in changes {
            let mut store = store_reading_three_pages();
            change(&mut store);
            assert_eq!(store.page_fingerprint(1), digest, "{what}");
            assert_ne!(store.fingerprint(), whole, "{what}");
        }
    }

    /// Each page has its own digest, and a page outside the resident section
    /// has one too.
    #[test]
    fn pages_of_one_section_digest_apart() {
        let store = store_reading_three_pages();
        let digests: std::vec::Vec<u64> = (0..5).map(|page| store.page_fingerprint(page)).collect();
        for (at, digest) in digests.iter().enumerate() {
            assert!(!digests[..at].contains(digest), "page {at}");
        }
    }
}
