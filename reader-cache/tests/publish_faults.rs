//! Fault-injection tests for the publish tail, against a real embedded-sdmmc
//! FAT16 filesystem on an in-memory card that can fail the Nth read or write.
//!
//! These exist because of what B4 cost. Six review rounds, six defects, every
//! one of them in the code below, and every one the same shape: a write fails
//! *after* the store has already been updated, and the cleanup gets it wrong.
//! Deleting the cache the reader is reading out of. Returning before putting
//! their page back in the shared text arena. Reporting a walk finished when its
//! index never landed. None of it was subtle, and none of it was caught,
//! because the code lived in a `#![no_main]` firmware binary that no test could
//! reach.
//!
//! So each test below arms a fault at a specific write or read and asserts what
//! must survive it. The card model — `FaultyDisk`, `FaultPlan`, the MBR + FAT16
//! image — is copied from `upload-store/tests/transaction.rs` rather than shared:
//! integration tests cannot import each other, and exporting a harness from
//! `upload-store`'s public API to avoid ~120 duplicated lines would put test
//! scaffolding in a shipped crate. If a third crate ever needs it, that is the
//! point to extract it into a dev-only crate of its own.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use display::font::{FontSize, FontStyle, LineSpacing, TypeSettings};
use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, Directory, Mode, TimeSource, Timestamp, VolumeIdx,
    VolumeManager,
};
use proto::cache::{BookV2SectionRecord, CACHE_COVER_FILE};
use proto::source::CachedSourceDigest;
use proto::text::{TextAlign, TextRole};
use reader_cache::files::CacheLoadResult;
use reader_cache::layout;
use reader_cache::publish::{BookPublishOutcome, PublishError};
use reader_cache::store::{BookLoadStatus, ReaderStore, MAX_BOOK_SECTIONS};

mod files {
    use super::*;
    pub use reader_cache::files::*;

    #[allow(clippy::too_many_arguments)] // Test adapter mirrors the parameter set under test.
    pub fn write_v2_book_index<D, T, const ND: usize, const NF: usize, const NV: usize>(
        root: &embedded_sdmmc::Directory<'_, D, T, ND, NF, NV>,
        owner: &proto::cache::CacheOwner<'_>,
        source_identity: (u32, u32),
        total_pages: u32,
        sections: &[BookV2SectionRecord],
        library: &ReaderStore,
        partial: bool,
        resume_spine: u16,
    ) -> bool
    where
        D: embedded_sdmmc::BlockDevice,
        T: embedded_sdmmc::TimeSource,
    {
        let table = reader_cache::store::SectionTable::from_records(sections);
        reader_cache::files::write_v2_book_index(
            root,
            owner,
            source_identity,
            total_pages,
            &table,
            library,
            partial,
            resume_spine,
        )
    }
}

mod publish {
    use super::*;
    pub use reader_cache::publish::*;

    #[allow(clippy::too_many_arguments)] // Test adapter mirrors the parameter set under test.
    pub fn publish_book_cache<D, T, const ND: usize, const NF: usize, const NV: usize>(
        root: &embedded_sdmmc::Directory<'_, D, T, ND, NF, NV>,
        cache_key: &proto::cache::CacheOwner<'_>,
        source_identity: (u32, u32),
        requested_global_page: u32,
        library: &mut ReaderStore,
        sections: &[BookV2SectionRecord],
        total_pages: u32,
        book_partial: bool,
        resume_spine: u16,
    ) -> reader_cache::publish::BookPublishOutcome
    where
        D: embedded_sdmmc::BlockDevice,
        T: embedded_sdmmc::TimeSource,
    {
        library.book_sections = reader_cache::store::SectionTable::from_records(sections);
        reader_cache::publish::publish_book_cache(
            root,
            cache_key,
            source_identity,
            requested_global_page,
            library,
            total_pages,
            book_partial,
            resume_spine,
        )
    }

    #[allow(clippy::too_many_arguments)] // Test adapter mirrors the parameter set under test.
    pub fn publish_first_open<D, T, const ND: usize, const NF: usize, const NV: usize>(
        root: &embedded_sdmmc::Directory<'_, D, T, ND, NF, NV>,
        cache_key: &proto::cache::CacheOwner<'_>,
        source_identity: (u32, u32),
        requested_global_page: u32,
        library: &mut ReaderStore,
        sections: &[BookV2SectionRecord],
        total_pages: u32,
        next_spine: u16,
    ) -> Result<(), reader_cache::publish::PublishError>
    where
        D: embedded_sdmmc::BlockDevice,
        T: embedded_sdmmc::TimeSource,
    {
        library.book_sections = reader_cache::store::SectionTable::from_records(sections);
        reader_cache::publish::publish_first_open(
            root,
            cache_key,
            source_identity,
            requested_global_page,
            library,
            total_pages,
            next_spine,
        )
    }

    #[allow(clippy::too_many_arguments)] // Test adapter mirrors the parameter set under test.
    pub fn extend_background_index<D, T, const ND: usize, const NF: usize, const NV: usize>(
        root: &embedded_sdmmc::Directory<'_, D, T, ND, NF, NV>,
        cache_key: &proto::cache::CacheOwner<'_>,
        source_identity: (u32, u32),
        reader_page: u32,
        next_spine: u16,
        published_sections: u16,
        library: &mut ReaderStore,
        sections: &[BookV2SectionRecord],
        total_pages: u32,
    ) -> Result<u16, reader_cache::publish::PublishError>
    where
        D: embedded_sdmmc::BlockDevice,
        T: embedded_sdmmc::TimeSource,
    {
        library.book_sections = reader_cache::store::SectionTable::from_records(sections);
        reader_cache::publish::extend_background_index(
            root,
            cache_key,
            source_identity,
            reader_page,
            next_spine,
            published_sections,
            library,
            total_pages,
        )
    }
}

const BLOCK_BYTES: usize = 512;
/// One FAT directory entry.
const DIR_ENTRY_BYTES: usize = 32;
/// 16 MiB card: big enough that fatfs picks FAT16 and small enough to stay fast.
const DISK_BLOCKS: u32 = 32 * 1024;
const PART_START_BLOCK: u32 = 64;

/// The book under test. The key is what names its cache directory; the identity
/// pair is the (source_hash, byte_size) every cache file is stamped with, and
/// the thing a mismatched file is rejected on.
const KEY: &str = "TESTBOOK";
const IDENTITY: (u32, u32) = (0xABCD_1234, 4096);
/// The owner every keyed access proves itself against; the claim gate is
/// exercised on its own in the twin tests below.
const OWNER: proto::cache::CacheOwner<'static> = proto::cache::CacheOwner {
    key: KEY,
    root: proto::library_path::BookRoot::Library,
    locator: "Fiction/Test.epub",
};

// ---------------------------------------------------------------------------
// Fault-injecting in-memory block device
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskError;

impl core::fmt::Display for DiskError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "injected disk error")
    }
}

impl std::error::Error for DiskError {}

/// Arms exactly-once faults: `fail_write_in = Some(n)` fails the (n+1)th
/// subsequent write, then disarms. Exactly-once is the point — the cleanup
/// paths under test issue their *own* I/O after the fault, and a sticky fault
/// would conflate "this write failed" with "the card is gone", which is a
/// different scenario with different correct behaviour.
#[derive(Default)]
struct FaultPlan {
    fail_write_in: Cell<Option<u32>>,
    fail_read_in: Cell<Option<u32>>,
    /// Land this many bytes of the next write's first sector, then fail.
    ///
    /// A clean write fault leaves the sector entirely old. An interrupted
    /// in-place overwrite half-covers the record instead, and this is the
    /// only way to put that mixture on the card.
    tear_write_after: Cell<Option<usize>>,
    /// Reads to fail after the armed one, so a test can ask what an operation
    /// does when the card answers none of the reads it makes rather than one
    /// of them. Zero by default, which is the exactly-once model above.
    extra_read_faults: Cell<u32>,
    /// Fail every write from this one on, counted from the card's first write.
    /// This is power loss: recovery writes fail too, and a remount sees the result.
    fail_writes_from: Cell<Option<u32>>,
    /// Tear the (n+1)th write to a reader cache header sector after
    /// `tear_write_after` bytes, and lose every later write. Counting only header
    /// sectors aims the tear at the identity rewrites, not at directory entries.
    tear_header_write_in: Cell<Option<u32>>,
    /// Tear the write with this number, counted from the card's first, after
    /// `tear_write_after` bytes, and lose every later write. A dry run with
    /// `log_writes` on numbers the writes, so a tear can be aimed at the
    /// directory sectors the carry fills, which the header tear leaves alone.
    tear_write_at: Cell<Option<u32>>,
    /// Refuse every write to these blocks while they are listed, so one directory
    /// can refuse an update another accepts.
    fail_writes_to: RefCell<Vec<u32>>,
}

impl FaultPlan {
    fn take_fault(counter: &Cell<Option<u32>>) -> bool {
        match counter.get() {
            Some(0) => {
                counter.set(None);
                true
            }
            Some(n) => {
                counter.set(Some(n - 1));
                false
            }
            None => false,
        }
    }
}

struct FaultyDisk {
    data: RefCell<Vec<u8>>,
    fault: FaultPlan,
    writes: Cell<u32>,
    reads: Cell<u32>,
    /// Blocks asked for, as the firmware's `sd_stats` counts them.
    read_blocks: Cell<u32>,
    write_blocks: Cell<u32>,
    /// While on, record each write's number, first block, which of the
    /// block's sixteen 32-byte slots it changed, and whether it is a new
    /// directory's first block, `.` and `..` over free slots.
    log_writes: Cell<bool>,
    write_log: RefCell<Vec<(u32, u32, u16, bool)>>,
    /// Whether the last `tear_write_at` landed a sector part new and part
    /// old: the state neither a whole write nor a refused one produces.
    tear_was_partial: Cell<bool>,
}

/// The test holds one `Rc` handle for arming faults while the `VolumeManager`
/// owns another. The newtype exists because the orphan rule forbids
/// implementing the foreign `BlockDevice` for `Rc<_>`.
#[derive(Clone)]
struct SharedDisk(Rc<FaultyDisk>);

impl std::ops::Deref for SharedDisk {
    type Target = FaultyDisk;
    fn deref(&self) -> &FaultyDisk {
        &self.0
    }
}

impl BlockDevice for SharedDisk {
    type Error = DiskError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), DiskError> {
        self.reads.set(self.reads.get() + 1);
        self.read_blocks
            .set(self.read_blocks.get() + blocks.len() as u32);
        if FaultPlan::take_fault(&self.fault.fail_read_in) {
            let extra = self.fault.extra_read_faults.get();
            if extra > 0 {
                self.fault.extra_read_faults.set(extra - 1);
                self.fault.fail_read_in.set(Some(0));
            }
            return Err(DiskError);
        }
        let data = self.data.borrow();
        for (i, block) in blocks.iter_mut().enumerate() {
            let at = (start.0 as usize + i) * BLOCK_BYTES;
            block.copy_from_slice(&data[at..at + BLOCK_BYTES]);
        }
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), DiskError> {
        let index = self.writes.get();
        self.writes.set(index + 1);
        self.write_blocks
            .set(self.write_blocks.get() + blocks.len() as u32);
        if self
            .fault
            .fail_writes_from
            .get()
            .is_some_and(|from| index >= from)
        {
            return Err(DiskError);
        }
        if self
            .fault
            .fail_writes_to
            .borrow()
            .iter()
            .any(|block| (start.0..start.0 + blocks.len() as u32).contains(block))
        {
            return Err(DiskError);
        }
        if self.log_writes.get() {
            let data = self.data.borrow();
            let at = start.0 as usize * BLOCK_BYTES;
            let mut mask = 0u16;
            for slot in 0..BLOCK_BYTES / DIR_ENTRY_BYTES {
                let from = slot * DIR_ENTRY_BYTES;
                let to = from + DIR_ENTRY_BYTES;
                if data[at + from..at + to] != blocks[0][from..to] {
                    mask |= 1 << slot;
                }
            }
            let makes_dir = blocks[0][0] == b'.' && (data[at] == 0 || data[at] == 0xE5);
            drop(data);
            self.write_log
                .borrow_mut()
                .push((index, start.0, mask, makes_dir));
        }
        if self.fault.tear_write_at.get() == Some(index) {
            self.fault.tear_write_at.set(None);
            let bytes = self
                .fault
                .tear_write_after
                .take()
                .unwrap_or(0)
                .min(BLOCK_BYTES);
            let mut data = self.data.borrow_mut();
            let at = start.0 as usize * BLOCK_BYTES;
            let old = &data[at..at + BLOCK_BYTES];
            self.tear_was_partial
                .set(old[..bytes] != blocks[0][..bytes] && old[bytes..] != blocks[0][bytes..]);
            data[at..at + bytes].copy_from_slice(&blocks[0][..bytes]);
            self.fault.fail_writes_from.set(Some(index + 1));
            return Err(DiskError);
        }
        if self.fault.tear_header_write_in.get().is_some() {
            let header = proto::cache::decode_book_v2_header(&blocks[0][..56]).is_ok()
                || proto::cache::decode_section_v2_header(&blocks[0][..56]).is_ok()
                || proto::cache::decode_content_header(&blocks[0][..24]).is_ok()
                || proto::cache::decode_toc_file_header(&blocks[0][..16]).is_ok();
            if header && FaultPlan::take_fault(&self.fault.tear_header_write_in) {
                let bytes = self.fault.tear_write_after.take().unwrap_or(0);
                let mut data = self.data.borrow_mut();
                let at = start.0 as usize * BLOCK_BYTES;
                let landed = bytes.min(BLOCK_BYTES);
                data[at..at + landed].copy_from_slice(&blocks[0][..landed]);
                self.fault.fail_writes_from.set(Some(index + 1));
                return Err(DiskError);
            }
        } else if self.fault.tear_write_at.get().is_none() {
            // An armed `tear_write_at` keeps the byte count for its write.
            if let Some(bytes) = self.fault.tear_write_after.take() {
                let mut data = self.data.borrow_mut();
                let at = start.0 as usize * BLOCK_BYTES;
                let landed = bytes.min(BLOCK_BYTES);
                data[at..at + landed].copy_from_slice(&blocks[0][..landed]);
                return Err(DiskError);
            }
        }
        if FaultPlan::take_fault(&self.fault.fail_write_in) {
            return Err(DiskError);
        }
        let mut data = self.data.borrow_mut();
        for (i, block) in blocks.iter().enumerate() {
            let at = (start.0 as usize + i) * BLOCK_BYTES;
            data[at..at + BLOCK_BYTES].copy_from_slice(&block[..]);
        }
        Ok(())
    }

    fn num_blocks(&self) -> Result<BlockCount, DiskError> {
        Ok(BlockCount(DISK_BLOCKS))
    }
}

// ---------------------------------------------------------------------------
// FAT16 image: MBR partition table + fatfs-formatted partition
// ---------------------------------------------------------------------------

fn format_disk() -> Vec<u8> {
    let mut disk = vec![0u8; DISK_BLOCKS as usize * BLOCK_BYTES];
    let part_blocks = DISK_BLOCKS - PART_START_BLOCK;

    let mut partition = vec![0u8; part_blocks as usize * BLOCK_BYTES];
    fatfs::format_volume(
        std::io::Cursor::new(partition.as_mut_slice()),
        fatfs::FormatVolumeOptions::new().fat_type(fatfs::FatType::Fat16),
    )
    .expect("format FAT16 partition");
    disk[PART_START_BLOCK as usize * BLOCK_BYTES..].copy_from_slice(&partition);

    let entry = 446;
    disk[entry] = 0x00;
    disk[entry + 4] = 0x06;
    disk[entry + 8..entry + 12].copy_from_slice(&PART_START_BLOCK.to_le_bytes());
    disk[entry + 12..entry + 16].copy_from_slice(&part_blocks.to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;
    disk
}

struct StaticTime;

impl TimeSource for StaticTime {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp {
            year_since_1970: 56,
            zero_indexed_month: 4,
            zero_indexed_day: 19,
            hours: 0,
            minutes: 0,
            seconds: 0,
        }
    }
}

type Mgr = VolumeManager<SharedDisk, StaticTime, 8, 8, 1>;
type Dir<'a> = Directory<'a, SharedDisk, StaticTime, 8, 8, 1>;

fn new_card() -> SharedDisk {
    SharedDisk(Rc::new(FaultyDisk {
        data: RefCell::new(format_disk()),
        fault: FaultPlan::default(),
        writes: Cell::new(0),
        reads: Cell::new(0),
        read_blocks: Cell::new(0),
        write_blocks: Cell::new(0),
        log_writes: Cell::new(false),
        write_log: RefCell::new(Vec::new()),
        tear_was_partial: Cell::new(false),
    }))
}

fn open_mgr(disk: &SharedDisk) -> Mgr {
    VolumeManager::new_with_limits(disk.clone(), StaticTime, 5000)
}

fn open_root(mgr: &Mgr) -> Dir<'_> {
    let volume = mgr.open_volume(VolumeIdx(0)).expect("open volume");
    let raw_root = mgr
        .open_root_dir(volume.to_raw_volume())
        .expect("open root");
    Directory::new(raw_root, mgr)
}

// ---------------------------------------------------------------------------
// A book on the card, built the way the firmware builds one
// ---------------------------------------------------------------------------

/// `ReaderStore` is ~52 KB, so it is boxed here for the same reason the
/// firmware keeps it in a static: nobody should be moving it through a stack
/// frame. (See the crate root on why it has no `Default`.)
fn new_store() -> Box<ReaderStore> {
    let mut store = Box::new(ReaderStore::new());
    store.set_cache_key(KEY);
    // A one-book catalog. `set_current_index` silently declines an index past
    // the catalog total, so without this a load would leave no current row.
    store.set_catalog_total(1);
    store
}

/// Fill the store's line buffer with one section's worth of body text and
/// paginate it, leaving the store exactly as a finished spine item leaves it.
fn fill_section(store: &mut ReaderStore, spine: u16, lines: usize) {
    fill_section_at(store, spine, 0, lines);
}

fn fill_section_at(store: &mut ReaderStore, spine: u16, start_offset: u32, lines: usize) {
    store.clear_lines();
    let mut offset = start_offset;
    for n in 0..lines {
        let line = format!("section {spine} line {n} with enough words to occupy a row");
        assert!(
            store.push_line_block(
                &line,
                FontStyle::Regular,
                TextRole::Body,
                TextAlign::Left,
                true,
                proto::anchor::ContentAnchor::at(spine, offset),
            ),
            "line buffer should hold the fixture text"
        );
        // Plain fixture text, so the stream advances by the line plus its
        // separator. Real lines carry style markers the stream does not.
        offset += line.len() as u32 + 1;
    }
    layout::rebuild_page_index(store);
    assert!(
        store.page_count() > 0,
        "fixture must paginate to real pages"
    );
}

/// Write one section file, returning the index record describing it.
fn write_section(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    section: u16,
    start_page: u32,
) -> BookV2SectionRecord {
    write_section_with_offset(root, store, section, section, 0, start_page)
}

fn write_section_with_offset(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    section: u16,
    spine: u16,
    start_offset: u32,
    start_page: u32,
) -> BookV2SectionRecord {
    write_section_of_lines(root, store, section, spine, start_offset, start_page, 6)
}

fn write_section_of_lines(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    section: u16,
    spine: u16,
    start_offset: u32,
    start_page: u32,
    lines: usize,
) -> BookV2SectionRecord {
    fill_section_at(store, spine, start_offset, lines);
    // The section file records `cached_spine`, and the load rejects a file whose
    // spine disagrees with the index record pointing at it. Without this every
    // section is written as spine 0, which happens to match for section 0 and
    // silently fails for every other — a fixture flaw a mutation check caught
    // only once a test reached past the first section.
    store.set_cached_spine(spine);
    store.set_section_ends_spine(true);
    let page_count = store.page_count().min(u16::MAX as usize) as u16;
    let logical_offset = store.page_anchor(0).map_or(start_offset, |a| a.offset);
    let wrote = files::with_v2_sections_dir(root, &OWNER, |sections| {
        let sections = sections.expect("sections dir should exist");
        files::write_v2_section_cache_in(sections, IDENTITY, section, store)
    });
    assert!(wrote, "section {section} should write");
    BookV2SectionRecord {
        section,
        spine,
        start_page,
        page_count,
        partial: false,
        logical_offset,
    }
}

/// A book whose cache directory and section files exist on the card, with the
/// store holding the last section written. Returns the section records.
fn build_book(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    sections: usize,
) -> Vec<BookV2SectionRecord> {
    files::ensure_v2_cache_dirs(root, &OWNER).expect("cache dirs");
    let mut records = Vec::new();
    let mut start_page = 0;
    for n in 0..sections {
        let record = write_section(root, store, n as u16, start_page);
        start_page += u32::from(record.page_count);
        records.push(record);
    }
    records
}

fn total_pages(records: &[BookV2SectionRecord]) -> u32 {
    records.iter().map(|r| u32::from(r.page_count)).sum::<u32>()
}

/// Whether the book's cache directory still holds its section files. This is
/// the question the round-2 finding turned on: a failing publish must not take
/// the files out from under a reader who is reading them.
fn sections_still_on_card(root: &Dir<'_>, count: usize) -> bool {
    (0..count).all(|n| file_in_sections_dir(root, &section_name(n as u16)))
}

/// The name a section file takes under the store's default layout, which is
/// the layout every test in this file builds under.
fn section_name(section: u16) -> String {
    let mut name = heapless::String::<{ proto::cache::CACHE_SECTION_FILE_BYTES }>::new();
    proto::cache::section_file_name(default_layout_key(), section, &mut name);
    name.as_str().into()
}

/// Taken from a store rather than assumed, so the fixture and the writer
/// cannot disagree about which layout named the files.
fn default_layout_key() -> u8 {
    new_store().layout_key()
}

/// Whether one named file exists in the book's `SECTIONS/` directory.
fn file_in_sections_dir(root: &Dir<'_>, name: &str) -> bool {
    files::with_v2_sections_dir(root, &OWNER, |sections| {
        let Some(sections) = sections else {
            return false;
        };
        sections
            .open_file_in_dir(name, embedded_sdmmc::Mode::ReadOnly)
            .is_ok()
    })
}

/// Put a file that is not one of ours into `SECTIONS/`, to prove the prune
/// deletes by parsed ordinal rather than by "everything that is here".
fn write_stray_file(root: &Dir<'_>, name: &str) {
    files::with_v2_sections_dir(root, &OWNER, |sections| {
        let sections = sections.expect("sections dir should exist");
        let file = sections
            .open_file_in_dir(name, embedded_sdmmc::Mode::ReadWriteCreateOrTruncate)
            .expect("stray file should create");
        file.write(b"not a section").expect("stray write");
    });
}

/// Lay down a whole COVER.BIN for the book, as the idle cover pass does. A
/// carry does not move one, and the book's cache clears it with the rest.
fn write_cover(root: &Dir<'_>) {
    let dir = files::open_v2_book_dir(root, &OWNER).expect("book cache dir");
    let file = dir
        .open_file_in_dir(
            CACHE_COVER_FILE,
            embedded_sdmmc::Mode::ReadWriteCreateOrTruncate,
        )
        .expect("create COVER.BIN");
    let (width, height) = proto::image::cover::CoverSlot::PortraitSleep.box_size();
    let record = proto::image::pack::PackRecord::new(7, width, height).expect("a cover size");
    file.write(&record.encode()).expect("write cover header");
    file.write(&vec![0xA5u8; record.rows_len() as usize])
        .expect("write cover bits");
    file.flush().expect("flush cover");
}

/// Lay down a landscape picture pack of opaque bytes: a book-level file a
/// carry moves with the batch before the index, and whose header it does not
/// re-bind.
fn write_picture_pack(root: &Dir<'_>) {
    let dir = files::open_v2_book_dir(root, &OWNER).expect("book cache dir");
    let file = dir
        .open_file_in_dir(
            proto::image::pack::LANDSCAPE_PACK_FILE,
            embedded_sdmmc::Mode::ReadWriteCreateOrTruncate,
        )
        .expect("create the picture pack");
    file.write(&[0xA5u8; 8 * 1024]).expect("write pack bytes");
    file.flush().expect("flush pack");
}

// ---------------------------------------------------------------------------
// The regressions
// ---------------------------------------------------------------------------

/// Invariant: a background step whose final index write fails must not delete
/// the cache, and must put the reader's page back in the shared text arena.
///
/// This is review round 2, plus the promise `finish_background_walk` documents:
/// the builder drives the sink through the same arena the reading view renders
/// from, so between its last write and this call the arena holds the *builder's*
/// section, not the reader's page. Every exit has to restore it.
///
/// The fixture therefore models a reader who is already open on a page in one
/// section while the builder has left a later one resident — without that, the
/// restore is unguarded, and deleting the `restore_reader_page` call passes.
#[test]
fn a_failed_final_index_write_restores_the_reader_and_keeps_their_sections() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 3);
    let pages = total_pages(&records);
    // A page in the middle section, so "restored" cannot be confused with
    // "never moved" or "always page zero".
    let reader_page = records[1].start_page;
    let reader_section_start = records[1].start_page;
    let builder_page = records[2].start_page;
    assert_ne!(reader_page, 0, "the reader must not sit on page zero");
    assert_ne!(reader_page, builder_page);

    // An open reader on their page.
    store.begin_book_load();
    store.set_book_index(pages, false, &records);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);
    assert!(matches!(
        files::load_v2_section_by_global_page(&root, &OWNER, IDENTITY, reader_page, &mut store),
        CacheLoadResult::Hit { .. }
    ));
    assert!(store.covers_global_page(0, reader_page));
    assert_eq!(store.current_section_start_page, reader_section_start);

    // The builder borrows the arena for a later section, which is the state a
    // step is in when its final publish runs.
    assert!(matches!(
        files::load_v2_section_by_global_page(&root, &OWNER, IDENTITY, builder_page, &mut store),
        CacheLoadResult::Hit { .. }
    ));
    assert_eq!(
        store.current_section_start_page, builder_page,
        "the arena should now hold the builder's section, not the reader's"
    );

    // Fail the very next write, which is BOOK.BIN's.
    disk.fault.fail_write_in.set(Some(0));
    let outcome = publish::publish_book_cache(
        &root,
        &OWNER,
        IDENTITY,
        reader_page,
        &mut store,
        &records,
        pages,
        false,
        0,
    );
    assert_eq!(outcome, BookPublishOutcome::IndexWriteFailed);

    let tail =
        publish::finish_background_walk(&root, &OWNER, IDENTITY, reader_page, outcome, &mut store);
    assert_eq!(
        tail,
        Err(PublishError::IndexWrite),
        "the walk must report the failure rather than claim it finished"
    );
    assert!(
        sections_still_on_card(&root, 3),
        "the reader's section files must survive a failed index write"
    );
    assert_eq!(
        store.current_section_start_page, reader_section_start,
        "the reader's page must be back in the arena, not the builder's section"
    );
    assert!(
        store.covers_global_page(0, reader_page),
        "the restored window must cover the page the reader is on"
    );
}

/// Invariant: the same failure on the *open* path does clear the cache. Pinning
/// both halves together is the point — the asymmetry is deliberate, and a future
/// refactor that unifies the two tails would silently break one of them.
#[test]
fn a_failed_first_open_index_write_clears_the_cache_nobody_is_holding() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 3);
    let pages = total_pages(&records);

    disk.fault.fail_write_in.set(Some(0));
    let result = publish::publish_first_open(
        &root, &OWNER, IDENTITY, 0, &mut store, &records, pages,
        // A provisional publish carries a non-zero cursor.
        1,
    );
    assert_eq!(result, Err(PublishError::IndexWrite));
    assert!(
        !sections_still_on_card(&root, 3),
        "an open that never became readable should leave no debris"
    );
}

/// Invariant: a step that cannot put the reader's page back must not report
/// success, and must leave the window unusable rather than half-loaded.
///
/// This is review round 1's third finding and round 4's subject: the difference
/// between a walk that *ended* and one that *broke*, which the caller decides
/// entirely on whether the store came through coherent.
///
/// Proves both directions in one test on purpose. The first half establishes
/// that this fixture really can produce a covered window — without it the
/// negative assertion below passes for the wrong reason, which is exactly what
/// a mutation check caught here on the first attempt.
#[test]
fn a_section_that_will_not_read_back_marks_the_window_unusable() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 2);
    let pages = total_pages(&records);
    assert!(files::write_v2_book_index(
        &root, &OWNER, IDENTITY, pages, &records, &store, false, 0,
    ));

    // Put the store in the state a completed open leaves it. The order is the
    // firmware's and it matters: `begin_book_load` clears the resident index, so
    // adopting it has to happen after the open begins and before it finishes --
    // which is exactly where `publish_book_cache` does it.
    store.begin_book_load();
    store.set_book_index(pages, false, &records);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    // Baseline: a clean load covers the page.
    assert!(
        matches!(
            files::load_v2_section_by_global_page(&root, &OWNER, IDENTITY, 0, &mut store),
            CacheLoadResult::Hit { .. }
        ),
        "fixture must be able to load a section, or the negative case below is vacuous"
    );
    assert!(
        store.covers_global_page(0, 0),
        "a clean load must leave the page renderable from RAM"
    );

    // Now drive the publish tail itself with the read armed to fail, so the
    // orchestration is what gets pinned rather than the loader beneath it.
    // `extend_background_index` adopts the grown index, then restores the
    // reader's page; that restore is what must fail and be reported.
    disk.fault.fail_read_in.set(Some(0));
    let extended = publish::extend_background_index(
        &root, &OWNER, IDENTITY, 1, 2, 0, &mut store, &records, pages,
    );
    assert_eq!(
        extended,
        Err(PublishError::SectionRead),
        "a step that cannot put the reader's page back must report it, not claim success"
    );
    assert!(
        !store.covers_global_page(0, 1),
        "a window that could not be loaded must not be advertised as covering the page"
    );
}

/// Invariant: an index a build walked away from is refused when no walk is
/// live, and accepted while one is.
///
/// The trap this closes: reading a partial index with nobody building caps the
/// book at whatever that build reached, and the reducer clamps the reader to the
/// advertised count, so no input can provoke the rebuild that would fix it. The
/// policy is `app_core::storage_loop::partial_index_is_usable`; what this test
/// pins is that `resume_spine` survives a write/read round trip, because the
/// policy is worthless if the flag does not.
#[test]
fn an_index_a_build_abandoned_is_recognisable_as_one() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 2);
    let pages = total_pages(&records);

    // A provisional publish stamps the cursor it will resume from.
    assert!(files::write_v2_book_index(
        &root, &OWNER, IDENTITY, pages, &records, &store, true, 7,
    ));
    let loaded = files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut store);
    assert!(
        matches!(loaded, files::BookIndexLoadResult::Hit { unfinished: true }),
        "an index stamped with a resume cursor must read back as unfinished, got {loaded:?}"
    );
    assert!(
        !app_core::storage_loop::partial_index_is_usable(true, false),
        "unfinished with no walk live must be refused"
    );
    assert!(
        app_core::storage_loop::partial_index_is_usable(true, true),
        "unfinished with its own walk live must be accepted"
    );

    // A completed publish stamps zero, which is what says the missing pages --
    // if any -- are missing for good.
    assert!(files::write_v2_book_index(
        &root, &OWNER, IDENTITY, pages, &records, &store, false, 0,
    ));
    assert!(
        matches!(
            files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut store),
            files::BookIndexLoadResult::Hit { unfinished: false }
        ),
        "a finished index must not read back as unfinished"
    );
}

#[test]
fn an_index_with_non_monotonic_section_anchors_is_rejected() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let mut records = build_book(&root, &mut store, 2);
    let pages = total_pages(&records);

    // Corrupt section anchors so that section 1 starts earlier than section 0 (decreasing spine).
    records[0].spine = 1;
    records[0].logical_offset = 100;
    records[1].spine = 0;
    records[1].logical_offset = 200;

    assert!(files::write_v2_book_index(
        &root, &OWNER, IDENTITY, pages, &records, &store, false, 0,
    ));

    let mut fresh_store = new_store();
    let loaded = files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store);
    assert_eq!(
        loaded,
        files::BookIndexLoadResult::Invalid,
        "decreasing spine across sections must be rejected as invalid"
    );
    assert_eq!(fresh_store.book_section_count(), 0);
    assert_eq!(fresh_store.advertised_page_count(), 1);

    // Also verify decreasing logical_offset within the same spine is rejected.
    records[0].spine = 1;
    records[0].logical_offset = 100;
    records[1].spine = 1;
    records[1].logical_offset = 50;

    assert!(files::write_v2_book_index(
        &root, &OWNER, IDENTITY, pages, &records, &store, false, 0,
    ));

    let mut fresh_store2 = new_store();
    let loaded2 = files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store2);
    assert_eq!(
        loaded2,
        files::BookIndexLoadResult::Invalid,
        "decreasing offset within same spine must be rejected as invalid"
    );
    assert_eq!(fresh_store2.book_section_count(), 0);
    assert_eq!(fresh_store2.advertised_page_count(), 1);
}

#[test]
fn an_index_with_corrupted_section_ordinal_is_rejected() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let mut records = build_book(&root, &mut store, 2);
    let pages = total_pages(&records);

    // Corrupt record 0's ordinal to 1 (mismatched slot).
    records[0].section = 1;

    assert!(files::write_v2_book_index(
        &root, &OWNER, IDENTITY, pages, &records, &store, false, 0,
    ));

    let mut fresh_store = new_store();
    let loaded = files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store);
    assert_eq!(
        loaded,
        files::BookIndexLoadResult::Invalid,
        "mismatched section ordinal must be rejected as invalid"
    );
    assert_eq!(fresh_store.book_section_count(), 0);

    // Also verify non-contiguous start_page is rejected.
    records[0].section = 0;
    records[1].start_page += 5;

    assert!(files::write_v2_book_index(
        &root, &OWNER, IDENTITY, pages, &records, &store, false, 0,
    ));

    let mut fresh_store2 = new_store();
    let loaded2 = files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store2);
    assert_eq!(
        loaded2,
        files::BookIndexLoadResult::Invalid,
        "mismatched start_page must be rejected as invalid"
    );
    assert_eq!(fresh_store2.book_section_count(), 0);
}

#[test]
fn an_index_with_mismatched_total_pages_is_rejected() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 2);
    let pages = total_pages(&records);

    // Header total below sum of section page_counts
    assert!(files::write_v2_book_index(
        &root,
        &OWNER,
        IDENTITY,
        pages.saturating_sub(1),
        &records,
        &store,
        false,
        0,
    ));
    let mut fresh_store = new_store();
    assert_eq!(
        files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store),
        files::BookIndexLoadResult::Invalid,
        "header total below sum of section page_counts must be rejected as invalid"
    );
    assert_eq!(fresh_store.book_section_count(), 0);

    // Header total above sum of section page_counts
    assert!(files::write_v2_book_index(
        &root,
        &OWNER,
        IDENTITY,
        pages + 1,
        &records,
        &store,
        false,
        0,
    ));
    let mut fresh_store2 = new_store();
    assert_eq!(
        files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store2),
        files::BookIndexLoadResult::Invalid,
        "header total above sum of section page_counts must be rejected as invalid"
    );
    assert_eq!(fresh_store2.book_section_count(), 0);
}

/// Invariant: section logical offset in BOOK.BIN must match page 0 in the section file.
#[test]
fn an_anchor_cannot_resolve_when_section_start_disagrees_with_section_file() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    // Build section 0 (spine 0, offset 0) and section 1 (spine 0, offset 1000)
    let sec0 = write_section_with_offset(&root, &mut store, 0, 0, 0, 0);
    let sec1 = write_section_with_offset(&root, &mut store, 1, 0, 1000, sec0.page_count as u32);
    let pages = sec0.page_count as u32 + sec1.page_count as u32;

    // Corrupt section 1's logical_offset in BOOK.BIN from 1000 to 500
    let mut corrupted_records = [sec0, sec1];
    corrupted_records[1].logical_offset = 500;

    assert!(files::write_v2_book_index(
        &root,
        &OWNER,
        IDENTITY,
        pages,
        &corrupted_records,
        &store,
        false,
        0,
    ));

    let mut fresh_store = new_store();
    let loaded = files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store);
    assert!(matches!(loaded, files::BookIndexLoadResult::Hit { .. }));

    // In the corrupted index, anchor 700 maps to section 1 because 500 <= 700
    let selected_section = fresh_store.section_for_anchor(proto::anchor::ContentAnchor::at(0, 700));
    assert_eq!(selected_section, Some(1));

    // But section 1's actual file starts at offset 1000, so exact resolution must reject it (None)
    let resolved = files::page_of_anchor_in_section(
        &root,
        &OWNER,
        &fresh_store,
        IDENTITY,
        1,
        proto::anchor::ContentAnchor::at(0, 700),
    );
    assert_eq!(
        resolved, None,
        "an anchor that falls before the section's actual page 0 or disagrees with BOOK.BIN must be refused"
    );

    // Now write the uncorrupted index with logical_offset = 1000
    let valid_records = [sec0, sec1];
    assert!(files::write_v2_book_index(
        &root,
        &OWNER,
        IDENTITY,
        pages,
        &valid_records,
        &store,
        false,
        0,
    ));
    let mut valid_store = new_store();
    assert!(matches!(
        files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut valid_store),
        files::BookIndexLoadResult::Hit { .. }
    ));

    // Anchor 700 belongs to section 0
    assert_eq!(
        valid_store.section_for_anchor(proto::anchor::ContentAnchor::at(0, 700)),
        Some(0)
    );
    // Section 0 resolves anchor 700 successfully while verifying section 1 on disk
    assert!(files::page_of_anchor_in_section(
        &root,
        &OWNER,
        &valid_store,
        IDENTITY,
        0,
        proto::anchor::ContentAnchor::at(0, 700)
    )
    .is_some());
    // And page_of_anchor_in_section on section 1 for anchor 700 is refused because 700 < 1000
    assert_eq!(
        files::page_of_anchor_in_section(
            &root,
            &OWNER,
            &valid_store,
            IDENTITY,
            1,
            proto::anchor::ContentAnchor::at(0, 700)
        ),
        None
    );
    // Anchor 1050 belongs to section 1 and resolves successfully to page 0
    assert_eq!(
        valid_store.section_for_anchor(proto::anchor::ContentAnchor::at(0, 1050)),
        Some(1)
    );
    assert_eq!(
        files::page_of_anchor_in_section(
            &root,
            &OWNER,
            &valid_store,
            IDENTITY,
            1,
            proto::anchor::ContentAnchor::at(0, 1050)
        ),
        Some(0)
    );
}

/// Invariant: resolving an anchor in section N checks the true start of section N + 1.
#[test]
fn an_anchor_cannot_resolve_when_next_section_start_is_corrupted_upward() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    // Build section 0 (spine 0, offset 0) and section 1 (spine 0, offset 1000)
    let sec0 = write_section_with_offset(&root, &mut store, 0, 0, 0, 0);
    let sec1 = write_section_with_offset(&root, &mut store, 1, 0, 1000, sec0.page_count as u32);
    let pages = sec0.page_count as u32 + sec1.page_count as u32;

    // Corrupt section 1's logical_offset in BOOK.BIN upward from 1000 to 1500
    let mut corrupted_records = [sec0, sec1];
    corrupted_records[1].logical_offset = 1500;

    assert!(files::write_v2_book_index(
        &root,
        &OWNER,
        IDENTITY,
        pages,
        &corrupted_records,
        &store,
        false,
        0,
    ));

    let mut fresh_store = new_store();
    let loaded = files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut fresh_store);
    assert!(matches!(loaded, files::BookIndexLoadResult::Hit { .. }));

    // In the corrupted index, anchor 1200 maps to section 0 because 1200 < 1500
    let anchor = proto::anchor::ContentAnchor::at(0, 1200);
    let selected_section = fresh_store.section_for_anchor(anchor);
    assert_eq!(selected_section, Some(0));

    // But section 1's actual file starts at offset 1000, so page_of_anchor_in_section
    // on section 0 must detect that section 1 begins at 1000 (which disagrees with
    // BOOK.BIN's 1500, and also bounds section 0 strictly below 1200), rejecting resolution (None)
    let resolved =
        files::page_of_anchor_in_section(&root, &OWNER, &fresh_store, IDENTITY, 0, anchor);
    assert_eq!(
        resolved, None,
        "an anchor past the actual start of section 1 or where section 1 disagrees with BOOK.BIN must be refused"
    );

    // Now write the uncorrupted index with logical_offset = 1000
    let valid_records = [sec0, sec1];
    assert!(files::write_v2_book_index(
        &root,
        &OWNER,
        IDENTITY,
        pages,
        &valid_records,
        &store,
        false,
        0,
    ));
    let mut valid_store = new_store();
    assert!(matches!(
        files::load_v2_book_index(&root, &OWNER, IDENTITY, &mut valid_store),
        files::BookIndexLoadResult::Hit { .. }
    ));

    // Anchor 1200 belongs to section 1
    assert_eq!(valid_store.section_for_anchor(anchor), Some(1));
    // And section 0 refuses anchor 1200 because 1200 >= next section start (1000)
    assert_eq!(
        files::page_of_anchor_in_section(&root, &OWNER, &valid_store, IDENTITY, 0, anchor,),
        None
    );
    // While section 1 resolves anchor 1200 successfully
    assert!(
        files::page_of_anchor_in_section(&root, &OWNER, &valid_store, IDENTITY, 1, anchor,)
            .is_some()
    );
}

/// Invariant: a clean publish leaves the reader on the page it was asked for.
/// The baseline the fault cases are measured against — if this fails, the
/// assertions above are proving nothing.
///
/// Requests a non-zero page in a later section on purpose, so it catches both
/// "nothing was loaded" and "page zero is always loaded" regressions.
#[test]
fn a_clean_publish_leaves_the_requested_page_resident() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 3);
    let pages = total_pages(&records);
    let requested = records[2].start_page;
    assert_ne!(requested, 0, "the fixture must exercise a non-zero page");

    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root, &OWNER, IDENTITY, requested, &mut store, &records, pages, false, 0,
    );
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    assert_eq!(store.advertised_page_count(), pages);
    assert_eq!(
        store.current_section_start_page, requested,
        "the publish must leave the requested page's section resident"
    );
    assert!(
        store.covers_global_page(0, requested),
        "the requested page must be renderable from RAM after a clean publish"
    );
    assert!(
        sections_still_on_card(&root, 3),
        "a clean publish must not delete anything"
    );
}

/// Invariant: a rebuild that produces fewer sections than the one before it
/// takes the stranded tail with it.
///
/// Section files are keyed by a dense section ordinal, so a rebuild producing
/// fewer of them rewrites `S000..S(new-1)` and leaves `S(new)..S(old-1)` on the
/// card referenced by nothing — `load_v2_section_by_global_page` indexes off
/// BOOK.BIN. Type-size and orientation changes do not cause this (sections are
/// content-bounded; see `prune_orphan_sections_in`), so the shrink is
/// constructed here rather than driven through a setting.
#[test]
fn a_rebuild_with_fewer_sections_prunes_the_stranded_tail() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let wide = build_book(&root, &mut store, 5);
    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root,
        &OWNER,
        IDENTITY,
        0,
        &mut store,
        &wide,
        total_pages(&wide),
        false,
        0,
    );
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);
    assert!(sections_still_on_card(&root, 5));

    // A completed rebuild over the same content with a smaller final section
    // set, as a change to the capacity constants would produce: it rewrites
    // S000..S002 and leaves S003 and S004 behind.
    let narrow = &wide[..3];
    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root,
        &OWNER,
        IDENTITY,
        0,
        &mut store,
        narrow,
        total_pages(narrow),
        false,
        0,
    );
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    assert!(
        sections_still_on_card(&root, 3),
        "the sections the new index names must survive"
    );
    assert!(
        !file_in_sections_dir(&root, &section_name(3))
            && !file_in_sections_dir(&root, &section_name(4)),
        "the sections the new index no longer names must be gone"
    );
}

/// Invariant: a suspended walk is never pruned against.
///
/// This is the one that makes the prune safe to have at all. A progressive
/// first open publishes a provisional index spanning only the sections written
/// so far, then keeps walking. Pruning against that frontier would delete the
/// sections the walk is about to need — turning a cheap continuation into a
/// full rebuild, and doing it to a reader who is mid-book. `resume_spine` is
/// the gate: non-zero means someone is coming back.
#[test]
fn a_suspended_walk_keeps_the_sections_past_its_frontier() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let all = build_book(&root, &mut store, 5);
    let frontier = &all[..2];

    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root,
        &OWNER,
        IDENTITY,
        0,
        &mut store,
        frontier,
        total_pages(frontier),
        true,
        // Non-zero: this walk is suspended at spine 2 and will resume.
        2,
    );
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    assert!(
        sections_still_on_card(&root, 5),
        "a provisional publish must leave every section the walk will resume into"
    );
}

/// Invariant: the prune deletes by parsed section ordinal, not by "whatever is
/// in the directory". `SECTIONS/` lives on removable media, so anything whose
/// name is not one of ours is somebody else's problem and must be left alone.
#[test]
fn the_prune_leaves_names_it_does_not_recognise() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let wide = build_book(&root, &mut store, 4);
    write_stray_file(&root, "NOTES.TXT");
    // Two digits, so not a name this code ever writes.
    write_stray_file(&root, "S12.BIN");

    let narrow = &wide[..1];
    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root,
        &OWNER,
        IDENTITY,
        0,
        &mut store,
        narrow,
        total_pages(narrow),
        false,
        0,
    );
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    assert!(
        !file_in_sections_dir(&root, &section_name(1)),
        "the orphaned section should still go"
    );
    assert!(
        file_in_sections_dir(&root, "NOTES.TXT") && file_in_sections_dir(&root, "S12.BIN"),
        "names this code does not write must be left alone"
    );
}

/// Invariant: one refused delete does not strand the orphans behind it.
///
/// `remove_file_reclaiming_clusters` opens, truncates, closes and deletes, so a
/// fault in any of those fails one particular file. An earlier version read
/// that as "the card is refusing deletes" and returned, which left every later
/// orphan on the card — and because the prune only runs after a *completed*
/// rebuild, the next attempt needs another full rebuild, cache clear, or the
/// book leaving the card. For the capacity-constant change this feature exists
/// for, that may never come.
///
/// Exactly-once is the card model on purpose (see `FaultPlan`): a sticky fault
/// is a different scenario. This arms one refused write, which lands on the
/// first orphan's truncate, and asserts the rest still go.
#[test]
fn a_refused_delete_does_not_strand_the_orphans_behind_it() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    // Five sections, of which S002..S004 are about to become orphans. All
    // three land in one listing batch (SECTION_SWEEP_BATCH is 16), so this
    // exercises "kept going after the failure", not "picked it up next pass".
    build_book(&root, &mut store, 5);
    assert!(sections_still_on_card(&root, 5));

    disk.fault.fail_write_in.set(Some(0));
    let removed = files::prune_orphan_sections(&root, &OWNER, default_layout_key(), 2);

    assert!(
        file_in_sections_dir(&root, &section_name(0))
            && file_in_sections_dir(&root, &section_name(1)),
        "the sections the index still names must survive"
    );
    assert_eq!(
        removed, 3,
        "every orphan must come off the card, including the one behind the refused write"
    );
    assert!(
        !file_in_sections_dir(&root, &section_name(2))
            && !file_in_sections_dir(&root, &section_name(3))
            && !file_in_sections_dir(&root, &section_name(4)),
        "a refused delete must not strand the orphans after it"
    );
}

/// Invariant: a progressive first open resolves its chapters, like every
/// other successful publish. This fails if a step of the publish tail moves to
/// a helper that runs on the final publish only.
#[test]
fn a_progressive_first_open_resolves_its_chapters() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 3);

    // The chapter list an open writes before its walk begins: one chapter per
    // spine item, in TOC.BIN and resident.
    const TITLES: [&str; 3] = ["One", "Two", "Three"];
    let mut toc = [[0u8; proto::cache::TOC_CHAPTER_RECORD_BYTES]; 3];
    for (spine, (title, slot)) in TITLES.iter().zip(toc.iter_mut()).enumerate() {
        let record = proto::cache::toc_chapter_record(title, 1, spine as i16);
        proto::cache::encode_toc_chapter(&record, slot).expect("encode chapter");
    }
    assert!(files::write_v2_toc_file(
        &root,
        &OWNER,
        IDENTITY,
        TITLES.len(),
        toc.as_flattened()
    ));

    // Only the first two sections are published, as a suspended walk would
    // leave them, and the reader asks for a page in the second.
    let reached = &records[..2];
    let pages = total_pages(reached);
    let requested = records[1].start_page;
    assert_ne!(
        requested, 0,
        "the second chapter must not start on page zero"
    );

    store.begin_book_load();
    for (spine, title) in TITLES.iter().enumerate() {
        assert!(store.push_toc_record(title, 1, spine as i16));
    }
    let result = publish::publish_first_open(
        &root, &OWNER, IDENTITY, requested, &mut store, reached, pages,
        // Non-zero: the walk is coming back for the rest.
        2,
    );
    assert_eq!(result, Ok(()), "the provisional publish should succeed");
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    assert!(
        store.covers_global_page(0, requested),
        "the requested page must be resident after a provisional publish"
    );
    assert_eq!(
        store.toc_item(1).map(|item| item.page),
        Some(requested + 1),
        "a chapter the walk has reached must show its page before the walk finishes"
    );
    assert_eq!(
        store.toc_item(2).map(|item| item.page),
        Some(0),
        "a chapter past the frontier has no page yet"
    );
    assert_eq!(
        (store.current_chapter(), store.current_chapter_title()),
        (1, "Two"),
        "the reader's chapter must be named before the walk finishes"
    );
}

/// Invariant: once a background walk has grown past the batching threshold, the
/// step that rewrites BOOK.BIN reports the new published frontier — and if that
/// write fails, it still must not delete the cache the reader is reading from.
///
/// The other `extend_background_index` test stays under
/// `INDEX_PUBLISH_SECTIONS`, so it only ever exercises the restore read and the
/// index write never happens. This one crosses the threshold, which is the only
/// way to reach the `published_now` advance and the refused-write branch beside
/// it.
#[test]
fn a_step_past_the_batching_threshold_publishes_and_survives_a_refused_write() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    // Enough sections that `grown` clears INDEX_PUBLISH_SECTIONS in one step.
    let sections = 17;
    let records = build_book(&root, &mut store, sections);
    let pages = total_pages(&records);
    let reader_page = records[1].start_page;

    store.begin_book_load();
    store.set_book_index(pages, false, &records);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    // A clean step: the index lands, so the frontier advances to every section
    // the walk has built.
    let published = publish::extend_background_index(
        &root,
        &OWNER,
        IDENTITY,
        reader_page,
        // The spine cursor the resume would carry.
        sections as u16,
        0,
        &mut store,
        &records,
        pages,
    );
    assert_eq!(
        published,
        Ok(sections as u16),
        "crossing the threshold must advance the published frontier to every built section"
    );

    // The same step with the index write refused. The reader is inside these
    // files, so a truncated BOOK.BIN is the correct cost -- never a deleted
    // cache.
    disk.fault.fail_write_in.set(Some(0));
    let refused = publish::extend_background_index(
        &root,
        &OWNER,
        IDENTITY,
        reader_page,
        sections as u16,
        0,
        &mut store,
        &records,
        pages,
    );
    assert_eq!(
        refused,
        Err(PublishError::IndexWrite),
        "a refused index write must be reported, not swallowed"
    );
    assert!(
        sections_still_on_card(&root, sections),
        "a refused index write must not take the reader's sections with it"
    );
    assert!(
        store.covers_global_page(0, reader_page),
        "the reader's page must still be resident after the refused write"
    );
}

// ---------------------------------------------------------------------------
// Layout bound and durable place
// ---------------------------------------------------------------------------

/// How many layouts the card says this book has. Panics when the card would
/// not say, which no test here arranges except on purpose.
fn resident_count(root: &Dir<'_>) -> usize {
    files::resident_layouts(root, &OWNER)
        .expect("the card answers")
        .len()
}

/// Leave the store in a layout that is neither of the two `write_section_under`
/// reaches, so a test can be about a third one arriving. Portrait and
/// landscape are the only two that flag reaches; the type size is the next
/// thing the key is made of.
fn set_third_layout(store: &mut ReaderStore) -> u8 {
    let base = store.type_settings();
    let size = match base.size {
        FontSize::Large => FontSize::Small,
        _ => FontSize::Large,
    };
    store.set_layout(TypeSettings { size, ..base }, false);
    store.layout_key()
}

/// Write one section file under a layout that is not the store's, by moving
/// the store to those settings for the write and back afterwards. Stands in
/// for the reader having used that configuration earlier.
fn write_section_under(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    portrait: bool,
    section: u16,
) -> u8 {
    let settings = store.type_settings();
    let was_portrait = store.portrait();
    store.set_layout(settings, portrait);
    let key = store.layout_key();
    write_section(root, store, section, 0);
    store.set_layout(settings, was_portrait);
    key
}

/// The flow the milestone exists for: A, then B, then back to A, with A's
/// pagination still on the card.
#[test]
fn a_second_layout_does_not_take_the_first_ones_pagination() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    let landscape = write_section_under(&root, &mut store, false, 0);
    let portrait = write_section_under(&root, &mut store, true, 0);
    assert_ne!(landscape, portrait, "the page box names a layout apart");

    let mut resident = files::resident_layouts(&root, &OWNER).expect("the card answers");
    resident.sort_unstable();
    let mut expected = [landscape, portrait];
    expected.sort_unstable();
    assert_eq!(
        resident.as_slice(),
        &expected[..],
        "both layouts keep their own pagination"
    );
}

/// The bound is on stored layouts, and a third arriving evicts one.
/// Nothing evicts merely because a layout stopped being current.
#[test]
fn a_third_layout_evicts_one_and_only_then() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    let first = write_section_under(&root, &mut store, false, 0);
    let second = write_section_under(&root, &mut store, true, 0);
    assert_eq!(resident_count(&root), 2);

    // Re-opening one of the two evicts nothing: it is already resident.
    assert!(files::evict_layouts_for(&root, &OWNER, first));
    assert_eq!(
        resident_count(&root),
        2,
        "a layout already on the card costs nothing to open"
    );

    // A third makes room, and the one that goes is not the one arriving.
    // The book index is one file for the book, so the eviction leaves it for
    // the layout that stays: without it a reindex has no labels or TOC to
    // rebuild from and the open falls back to re-parsing the EPUB.
    let index_before = files::read_cache_header(&root, KEY);
    let third = first.wrapping_add(64).max(1);
    assert!(files::evict_layouts_for(&root, &OWNER, third));
    assert_eq!(
        files::read_cache_header(&root, KEY),
        index_before,
        "the book index survives a layout eviction"
    );
    let left = files::resident_layouts(&root, &OWNER).expect("the card answers");
    assert_eq!(left.len(), 1, "one of the two was evicted");
    assert!(
        left.contains(&first) || left.contains(&second),
        "and the survivor is one of the two that were there"
    );
    assert!(!left.contains(&third), "the arriving layout writes its own");
}

/// A card that refuses a read on the way down to the sections has deleted
/// nothing, and the caller has to hear that. Reporting success drops the
/// layout from the resident list. Once a layout is counted as gone while its
/// files are still there, nothing looks again and the bound is lost rather
/// than delayed.
#[test]
fn a_refused_read_on_the_way_to_the_sections_is_not_an_eviction() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    let victim = write_section_under(&root, &mut store, false, 0);
    assert_eq!(resident_count(&root), 1);

    disk.fault.fail_read_in.set(Some(0));
    assert!(
        !files::evict_layout_sections(&root, KEY, victim),
        "a refused read is the card saying no, not a cache that is already gone"
    );
    assert_eq!(
        files::resident_layouts(&root, &OWNER).expect("the card answers"),
        heapless::Vec::<u8, 64>::from_slice(&[victim]).expect("one layout"),
        "and the sections are still there to be counted next time"
    );
}

/// Compare actual FAT block traffic with the previous 512-byte capture
/// flushes, which started 24 bytes into a sector and straddled two sectors.
#[test]
fn content_capture_writes_aligned_sectors() {
    use proto::cache::{
        decode_content_header, decode_content_record_header, CACHE_CONTENT_FILE,
        CONTENT_HEADER_BYTES, CONTENT_RECORD_HEADER_BYTES,
    };

    const RECORDS: u32 = 64;
    let text = "x".repeat(BLOCK_BYTES - CONTENT_RECORD_HEADER_BYTES);

    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");
    let dir = files::open_v2_book_dir(&root, &OWNER).expect("book dir");
    let (reads, writes) = (disk.read_blocks.get(), disk.write_blocks.get());
    let mut stage = [0; BLOCK_BYTES];
    let mut capture = files::ContentCapture::begin(
        Some(&dir),
        IDENTITY,
        &mut stage,
        proto::hyphen::Hyphenation::None,
    );
    for n in 0..RECORDS {
        capture.push_block_record(
            0,
            &text,
            TextRole::Body,
            proto::text::FontStyle::Regular,
            TextAlign::Left,
            true,
            proto::text::TextMode::Prose,
            n * (text.len() as u32 + 1),
        );
    }
    capture.spine_end(0);
    assert!(capture.finish(Some(&dir), true));
    let aligned_reads = disk.read_blocks.get() - reads;
    let aligned_writes = disk.write_blocks.get() - writes;

    let file = dir
        .open_file_in_dir(CACHE_CONTENT_FILE, Mode::ReadOnly)
        .expect("captured content");
    let mut bytes = vec![0; file.length() as usize];
    files::read_exact_file(&file, &mut bytes).expect("read captured content");
    let header = decode_content_header(&bytes).expect("valid content header");
    assert!(header.complete);
    assert_eq!(header.spine_count, 1);
    assert_eq!(header.content_len as usize, bytes.len());
    let payload = &bytes[CONTENT_HEADER_BYTES..];
    assert_eq!(
        payload.len(),
        RECORDS as usize * BLOCK_BYTES + CONTENT_RECORD_HEADER_BYTES
    );
    for (n, record) in payload.as_chunks::<BLOCK_BYTES>().0.iter().enumerate() {
        let record_header = decode_content_record_header(record).expect("record header");
        assert_eq!(
            record_header.logical_offset,
            n as u32 * (text.len() as u32 + 1)
        );
        assert_eq!(record_header.text_len as usize, text.len());
        assert_eq!(&record[CONTENT_RECORD_HEADER_BYTES..], text.as_bytes());
    }
    assert!(
        decode_content_record_header(&payload[RECORDS as usize * BLOCK_BYTES..])
            .expect("spine end")
            .spine_end
    );

    // Replay the same bytes on a fresh card with the previous write boundaries.
    // Directory creation and the final header rewrite are identical overhead.
    let old_disk = new_card();
    let old_mgr = open_mgr(&old_disk);
    let old_root = open_root(&old_mgr);
    files::ensure_v2_cache_dirs(&old_root, &OWNER).expect("cache dirs");
    let old_dir = files::open_v2_book_dir(&old_root, &OWNER).expect("book dir");
    let (reads, writes) = (old_disk.read_blocks.get(), old_disk.write_blocks.get());
    let old = old_dir
        .open_file_in_dir(CACHE_CONTENT_FILE, Mode::ReadWriteCreateOrTruncate)
        .expect("legacy file");
    old.write(&bytes[..CONTENT_HEADER_BYTES]).expect("header");
    for chunk in payload.chunks(BLOCK_BYTES) {
        old.write(chunk).expect("legacy flush");
    }
    old.seek_from_start(0).expect("rewind");
    old.write(&bytes[..CONTENT_HEADER_BYTES])
        .expect("final header");
    drop(old);
    let old_reads = old_disk.read_blocks.get() - reads;
    let old_writes = old_disk.write_blocks.get() - writes;
    eprintln!(
        "CONT.BIN blocks: legacy reads={old_reads} writes={old_writes}; aligned reads={aligned_reads} writes={aligned_writes}"
    );
    assert!(aligned_writes + RECORDS / 2 <= old_writes);
    assert!(aligned_reads < old_reads);
}

/// Write a CONT.BIN for this book covering spine items `0..=last`, marked
/// complete, exactly as a walk that reached the end of the book leaves one.
fn capture_through_spine(root: &Dir<'_>, last: u16) {
    files::ensure_v2_cache_dirs(root, &OWNER).expect("cache dirs");
    let dir = files::open_v2_book_dir(root, &OWNER).expect("book dir");
    let mut stage = [0u8; 512];
    let mut capture = files::ContentCapture::begin(
        Some(&dir),
        IDENTITY,
        &mut stage,
        proto::hyphen::Hyphenation::None,
    );
    for spine in 0..=last {
        capture.push_block_record(
            spine,
            "body text",
            TextRole::Body,
            proto::text::FontStyle::Regular,
            TextAlign::Left,
            true,
            proto::text::TextMode::Prose,
            0,
        );
        capture.spine_end(spine);
    }
    assert!(capture.finish(Some(&dir), true), "the capture completes");
}

/// One section per spine item, for the layout the store is in.
fn write_section_for_spine(root: &Dir<'_>, store: &mut ReaderStore, spine: u16) {
    write_section(root, store, spine, 0);
}

/// A section at a chosen ordinal holding a chosen spine item, so a fixture can
/// give one item several sections the way a long chapter does. The build
/// stamps `ends_spine` on the flush that finishes an item.
fn write_section_at(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    section: u16,
    spine: u16,
    ends_spine: bool,
) {
    fill_section(store, section, 6);
    store.set_cached_spine(spine);
    store.set_section_ends_spine(ends_spine);
    let wrote = files::with_v2_sections_dir(root, &OWNER, |sections| {
        files::write_v2_section_cache_in(sections.expect("sections dir"), IDENTITY, section, store)
    });
    assert!(wrote, "section {section} should write");
}

/// A TOC carries its navigation in the records, not the text: each one holds
/// the spine item it targets, and the text is only the label. A book whose
/// headings are all empty therefore has a TOC worth keeping and no text at
/// all, and every entry has to survive the read back.
#[test]
fn a_toc_with_no_title_text_still_comes_back() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let book = build_book(&root, &mut store, 2);
    assert!(store.push_toc_record("", 0, 0), "first chapter");
    assert!(store.push_toc_record("", 0, 1), "second chapter");
    assert_eq!(store.toc_count(), 2);

    assert!(
        files::write_v2_book_index(
            &root,
            &OWNER,
            IDENTITY,
            total_pages(&book),
            &book,
            &store,
            false,
            0,
        ),
        "the index writes"
    );

    // A fresh open of the same book, as a flip back does before it reindexes.
    store.begin_book_load();
    assert_eq!(store.toc_count(), 0, "the open starts from nothing");
    assert!(files::load_v2_book_labels_and_toc(
        &root, &OWNER, IDENTITY, &mut store
    ));
    assert_eq!(
        store.toc_count(),
        2,
        "both chapters come back, labels or no labels"
    );
}

/// The flip back: a walk that suspends between spine items leaves a
/// clean final section, so nothing in the section files says more was coming.
/// The index that knew is gone, overwritten when the other layout published.
/// Reindexing that prefix would fence the reader at the page the walk happened
/// to reach, behind an index claiming the book ends there.
#[test]
fn a_walk_that_suspended_between_spine_items_does_not_reindex_as_a_whole_book() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    // The book runs to spine 4, and the capture that finished says so.
    capture_through_spine(&root, 4);

    // This layout's walk got through spine 2 and suspended before 3. Its last
    // section is an ordinary finished one.
    for spine in 0..=2u16 {
        write_section_for_spine(&root, &mut store, spine);
    }

    assert!(
        files::reindex_layout_from_sections(&root, &OWNER, IDENTITY, &mut store).is_none(),
        "a prefix of the spine is where a build stopped, not a book"
    );

    // The rest of the walk lands, and the same set now reindexes.
    for spine in 3..=4u16 {
        write_section_for_spine(&root, &mut store, spine);
    }
    let total_pages = files::reindex_layout_from_sections(&root, &OWNER, IDENTITY, &mut store)
        .expect("a set that reaches the end of the book");
    assert_eq!(
        store.book_section_count(),
        5,
        "every spine item of the book"
    );
    assert!(total_pages > 0);
}

/// A section's header goes down before the body it describes, `ends_spine`
/// with it. A write that tears partway through therefore leaves a file
/// claiming to finish a chapter whose text is not there, and the scan reads
/// only the header and one anchor, so it would take that claim at face value.
#[test]
fn a_section_torn_partway_through_does_not_certify_a_layout() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    capture_through_spine(&root, 1);
    write_section_at(&root, &mut store, 0, 0, true);
    write_section_at(&root, &mut store, 1, 1, true);

    assert!(
        files::reindex_layout_from_sections(&root, &OWNER, IDENTITY, &mut store).is_some(),
        "the whole set reindexes before the tear"
    );

    // Keep the header, the page records and the first page anchor, which is
    // everything the scan reads, and drop the rest as a failed write would.
    let mut name = heapless::String::<16>::new();
    proto::cache::section_file_name(store.layout_key(), 1, &mut name);
    let mut prefix = [0u8; 512];
    let kept = files::with_v2_sections_dir(&root, &OWNER, |dir| {
        let dir = dir.expect("sections dir");
        let file = dir
            .open_file_in_dir(name.as_str(), Mode::ReadOnly)
            .expect("the section opens");
        let mut header_bytes = [0u8; proto::cache::SECTION_V2_HEADER_BYTES];
        files::read_exact_file(&file, &mut header_bytes).expect("the header reads");
        let header =
            proto::cache::decode_section_v2_header(&header_bytes).expect("the header decodes");
        let keep = proto::cache::SECTION_V2_HEADER_BYTES
            + header.page_count as usize * proto::cache::PAGE_RECORD_BYTES
            + proto::cache::PAGE_ANCHOR_BYTES;
        assert!(
            keep < file.length() as usize && keep <= prefix.len(),
            "the tear has to drop something"
        );
        file.seek_from_start(0).expect("rewind");
        files::read_exact_file(&file, &mut prefix[..keep]).expect("the prefix reads");
        keep
    });

    let rewritten = files::with_v2_sections_dir(&root, &OWNER, |dir| {
        let dir = dir.expect("sections dir");
        let file = dir
            .open_file_in_dir(name.as_str(), Mode::ReadWriteCreateOrTruncate)
            .expect("the section reopens");
        file.write(&prefix[..kept]).is_ok()
    });
    assert!(rewritten, "the fixture tears the section");

    assert!(
        files::reindex_layout_from_sections(&root, &OWNER, IDENTITY, &mut store).is_none(),
        "a section that is shorter than its own header says is not a whole one"
    );
}

/// Reaching the book's last spine item is not reaching the end of it. A long
/// chapter spans several sections, and the write of its final one can fail
/// with nothing behind the gap to give it away: the scan stops where the files
/// stop, the spine matches, and the file count agrees. Only the flag the build
/// stamps on the flush that finishes an item tells the two apart.
#[test]
fn a_set_that_stops_inside_the_last_chapter_is_not_a_whole_book() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    // Two spine items; the second needs two sections.
    capture_through_spine(&root, 1);
    write_section_at(&root, &mut store, 0, 0, true);
    write_section_at(&root, &mut store, 1, 1, false);

    assert!(
        files::reindex_layout_from_sections(&root, &OWNER, IDENTITY, &mut store).is_none(),
        "the last chapter is only half here"
    );

    // The section that finishes the chapter lands, and the set is a book.
    write_section_at(&root, &mut store, 2, 1, true);
    let total_pages = files::reindex_layout_from_sections(&root, &OWNER, IDENTITY, &mut store)
        .expect("a set that carries the last chapter to its end");
    assert_eq!(store.book_section_count(), 3);
    assert!(total_pages > 0);
}

/// The scan stops at the first ordinal it cannot open, and a hole looks the
/// same from the inside. A section that failed to write mid-build leaves one,
/// with the rest of the book still on the card behind it.
#[test]
fn a_hole_in_the_section_files_is_not_the_end_of_the_book() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    // A book of three spine items whose last one is long enough to need three
    // sections, so a hole can sit inside it without shortening the spine the
    // set reaches.
    capture_through_spine(&root, 2);
    write_section_at(&root, &mut store, 0, 0, true);
    write_section_at(&root, &mut store, 1, 1, true);
    write_section_at(&root, &mut store, 2, 2, false);
    write_section_at(&root, &mut store, 3, 2, false);
    write_section_at(&root, &mut store, 4, 2, true);

    // Section 3 never made it to the card, and 4 is sitting behind the gap.
    let mut name = heapless::String::<16>::new();
    proto::cache::section_file_name(store.layout_key(), 3, &mut name);
    let removed = files::with_v2_sections_dir(&root, &OWNER, |sections| {
        sections
            .expect("sections dir")
            .delete_entry_in_dir(name.as_str())
            .is_ok()
    });
    assert!(removed, "the fixture removes one section file");

    assert!(
        files::reindex_layout_from_sections(&root, &OWNER, IDENTITY, &mut store).is_none(),
        "the scan stopped at the hole, and the book continues past it"
    );
}

/// Resolving a place walks a section's page anchors looking for the last one
/// at or before it. A read that stops partway has seen some of them, and the
/// page it had reached is not an answer about the place: it is an earlier page
/// that would load, and the open would settle there as though the anchor had
/// resolved. Saying so sends the open down the retry path instead.
#[test]
fn an_anchor_table_that_stops_short_is_not_the_page_it_got_to() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    fill_section(&mut store, 0, 60);
    let pages = store.page_count();
    assert!(pages > 2, "the walk needs several anchors to get through");
    store.set_cached_spine(0);
    let wrote = files::with_v2_sections_dir(&root, &OWNER, |sections| {
        files::write_v2_section_cache_in(sections.expect("sections dir"), IDENTITY, 0, &store)
    });
    assert!(wrote, "the section writes");

    // The place is on the last page, so a walk that stops early is left
    // holding an earlier page it could report instead.
    let last = store
        .page_anchor(pages - 1)
        .expect("the last page has an anchor");
    let layout = store.layout_key();
    assert_eq!(
        files::page_of_anchor_in_section(&root, &OWNER, &store, IDENTITY, 0, last),
        Some(pages as u16 - 1),
        "the place is on the last page while the whole table is there"
    );

    // Cut the file after the first two anchors, as a torn write leaves it.
    let mut name = heapless::String::<16>::new();
    proto::cache::section_file_name(layout, 0, &mut name);
    let mut prefix = [0u8; 2048];
    let kept = files::with_v2_sections_dir(&root, &OWNER, |dir| {
        let dir = dir.expect("sections dir");
        let file = dir
            .open_file_in_dir(name.as_str(), Mode::ReadOnly)
            .expect("the section opens");
        let keep = proto::cache::SECTION_V2_HEADER_BYTES
            + pages * proto::cache::PAGE_RECORD_BYTES
            + 2 * proto::cache::PAGE_ANCHOR_BYTES;
        assert!(keep <= prefix.len(), "the fixture buffer has to hold it");
        files::read_exact_file(&file, &mut prefix[..keep]).expect("the prefix reads");
        keep
    });
    let rewritten = files::with_v2_sections_dir(&root, &OWNER, |dir| {
        let dir = dir.expect("sections dir");
        let file = dir
            .open_file_in_dir(name.as_str(), Mode::ReadWriteCreateOrTruncate)
            .expect("the section reopens");
        file.write(&prefix[..kept]).is_ok()
    });
    assert!(rewritten, "the fixture cuts the anchor table short");

    assert_eq!(
        files::page_of_anchor_in_section(&root, &OWNER, &store, IDENTITY, 0, last),
        None,
        "a table that stops short is no answer, not the page the walk reached"
    );
}

/// Invariant: page anchors within a section must be monotonically nondecreasing.
/// A corrupted table with a descending page offset must be refused by both
/// `page_of_anchor_in_section` (returning `None`) and `load_v2_section_by_global_page`
/// (returning `CacheLoadResult::Invalid`), rather than settling on the wrong page.
#[test]
fn a_page_anchor_table_with_descending_offsets_is_rejected() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    fill_section(&mut store, 0, 60);
    let pages = store.page_count();
    assert!(pages >= 3, "the fixture needs at least 3 pages");
    store.set_cached_spine(0);
    let wrote = files::with_v2_sections_dir(&root, &OWNER, |sections| {
        files::write_v2_section_cache_in(sections.expect("sections dir"), IDENTITY, 0, &store)
    });
    assert!(wrote, "the section writes");

    let layout = store.layout_key();
    let mut name = heapless::String::<16>::new();
    proto::cache::section_file_name(layout, 0, &mut name);

    // Read the section file into a buffer so we can corrupt the page anchor table.
    let mut file_bytes = files::with_v2_sections_dir(&root, &OWNER, |dir| {
        let dir = dir.expect("sections dir");
        let file = dir
            .open_file_in_dir(name.as_str(), Mode::ReadOnly)
            .expect("the section opens");
        let len = file.length() as usize;
        let mut buf = vec![0u8; len];
        files::read_exact_file(&file, &mut buf).expect("read file");
        buf
    });

    // Page anchors start at SECTION_V2_HEADER_BYTES + pages * PAGE_RECORD_BYTES
    let anchor_start =
        proto::cache::SECTION_V2_HEADER_BYTES + pages * proto::cache::PAGE_RECORD_BYTES;
    let page1_anchor_pos = anchor_start + proto::cache::PAGE_ANCHOR_BYTES;
    let page2_anchor_pos = anchor_start + 2 * proto::cache::PAGE_ANCHOR_BYTES;
    // Set page 1 offset to 100, page 2 offset to 50 (descending offset)
    file_bytes[page1_anchor_pos..page1_anchor_pos + 4].copy_from_slice(&100u32.to_le_bytes());
    file_bytes[page2_anchor_pos..page2_anchor_pos + 4].copy_from_slice(&50u32.to_le_bytes());

    let rewritten = files::with_v2_sections_dir(&root, &OWNER, |dir| {
        let dir = dir.expect("sections dir");
        let file = dir
            .open_file_in_dir(name.as_str(), Mode::ReadWriteCreateOrTruncate)
            .expect("the section reopens");
        file.write(&file_bytes).is_ok()
    });
    assert!(
        rewritten,
        "the section rewrites with descending page offset"
    );

    // page_of_anchor_in_section must refuse the section rather than return a page
    let anchor = proto::anchor::ContentAnchor::at(0, 75);
    assert_eq!(
        files::page_of_anchor_in_section(&root, &OWNER, &store, IDENTITY, 0, anchor),
        None,
        "a descending page anchor table must be refused by page_of_anchor_in_section"
    );

    // Full-section load via load_v2_section_by_global_page must also reject as Invalid
    let mut fresh_store = new_store();
    let records = [proto::cache::BookV2SectionRecord {
        section: 0,
        spine: 0,
        start_page: 0,
        page_count: pages as u16,
        partial: false,
        logical_offset: 0,
    }];
    fresh_store.set_book_index(pages as u32, false, &records);
    let loaded =
        files::load_v2_section_by_global_page(&root, &OWNER, IDENTITY, 0, &mut fresh_store);
    assert_eq!(
        loaded,
        CacheLoadResult::Invalid,
        "a descending page anchor table must be rejected as Invalid when loading section"
    );
}

/// A refused read of a stored place is not the absence of one. Collapsing the
/// two hands the open a page-keyed fallback, or nothing, over an exact place
/// the card is holding and would give up on the next look, and the retry path
/// is reached only through the difference.
#[test]
fn a_refused_place_read_is_not_an_absent_place() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id = book_id(21);
    let anchor = proto::anchor::ContentAnchor::at(3, 640);
    files::write_place(&root, id, anchor, source(), Some(900)).expect("the place stores");

    assert!(
        matches!(files::read_place(&root, id), files::PlaceRead::Found(place) if place.anchor == anchor),
        "the place reads back while the card answers"
    );

    // A book with no place of its own, which is the durable absence.
    assert!(
        matches!(
            files::read_place(&root, book_id(22)),
            files::PlaceRead::Absent
        ),
        "nothing stored reads as absent"
    );

    // Sweep the fault across the reads the lookup makes. Every answer has to
    // be the real place or a fault, and the sweep has to feel at least one.
    let before = disk.reads.get();
    let _ = files::read_place(&root, id);
    let reads = disk.reads.get() - before;
    assert!(reads > 0, "the lookup reads the card");
    let mut faulted = 0;
    for nth in 0..reads {
        disk.fault.fail_read_in.set(Some(nth));
        match files::read_place(&root, id) {
            files::PlaceRead::Found(place) => assert_eq!(
                place.anchor, anchor,
                "a fault at read {nth} produced a place the card did not hold"
            ),
            files::PlaceRead::Fault => faulted += 1,
            files::PlaceRead::Absent => {
                panic!("a fault at read {nth} read as no place stored")
            }
        }
        disk.fault.fail_read_in.set(None);
    }
    assert!(faulted > 0, "the sweep has to reach the lookup's own reads");
}

/// A write cannot step over the ownership question while the card is
/// declining to answer it: the directory is shared by hash, so the write has
/// to know whose it is. Nothing readable is nothing known, and the write
/// refuses rather than publishing into a directory that may be another
/// copy's.
#[test]
fn a_place_write_refuses_while_ownership_is_unreadable() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id = book_id(31);
    let anchor = proto::anchor::ContentAnchor::at(1, 64);
    files::write_place(&root, id, anchor, source(), None).expect("the place stores");

    let later = proto::anchor::ContentAnchor::at(1, 128);
    let before = disk.reads.get();
    let _ = files::read_place(&root, id);
    let reads = disk.reads.get() - before;

    // A run of refusals long enough to take both generations, swept across
    // the reads the lookup makes. Wherever it lands, the write either knows
    // the owner and stores, or knows nothing and refuses; what it must not do
    // is report success while the card told it nothing.
    let mut refused = 0;
    for nth in 0..reads {
        disk.fault.extra_read_faults.set(3);
        disk.fault.fail_read_in.set(Some(nth));
        let wrote = files::write_place(&root, id, later, source(), None);
        disk.fault.fail_read_in.set(None);
        disk.fault.extra_read_faults.set(0);

        match wrote {
            Err(files::PlaceDenied::Fault) => refused += 1,
            Ok(()) => assert_eq!(
                place_anchor(&root, id),
                Some(later),
                "a write that reported success at read {nth} has to be the one stored"
            ),
            Err(other) => panic!("unexpected refusal at read {nth}: {other:?}"),
        }
    }
    assert!(
        refused > 0,
        "a write whose ownership check could read neither side has to refuse"
    );
}

/// A place refuses a record it cannot prove is the newest, because it has a
/// better move than taking it.
///
/// The open lands provisionally and the settle slices ask again, and while
/// they do, the waiting place holds the card's copy against the save that
/// would write the older record back over the newer one. Taking the older one
/// instead puts the reader behind where they were and makes that the position
/// the next save publishes.
#[test]
fn a_place_refuses_the_older_side_while_the_newer_one_is_unread() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id = book_id(32);
    let older = proto::anchor::ContentAnchor::at(1, 64);
    let newest = proto::anchor::ContentAnchor::at(1, 96);
    files::write_place(&root, id, older, source(), None).expect("the place stores");
    files::write_place(&root, id, newest, source(), None).expect("and the other generation");

    // The lookup's last read is the second generation's, so faulting it
    // leaves the first readable and nothing else disturbed.
    let before = disk.reads.get();
    assert_eq!(place_anchor(&root, id), Some(newest), "both sides readable");
    let reads = disk.reads.get() - before;
    assert!(reads > 1, "the lookup reads both generations");

    disk.fault.fail_read_in.set(Some(reads - 1));
    let answer = files::read_place(&root, id);
    disk.fault.fail_read_in.set(None);
    assert!(
        matches!(answer, files::PlaceRead::Fault),
        "the older side is not an answer while the newer one is unread"
    );

    // And the card recovering hands over the newest, which is the whole
    // reason refusing was worth it.
    assert_eq!(place_anchor(&root, id), Some(newest));
}

/// The records with an older file behind them take the opposite trade. A
/// position that misses here falls through to the pre-durable single file, so
/// one readable generation beats the fallback.
#[test]
fn a_position_takes_the_readable_side_rather_than_its_legacy_file() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    files::write_position_file(&root, &OWNER, 2, 40).expect("the position stores");
    files::write_position_file(&root, &OWNER, 3, 88).expect("and the other generation");

    let before = disk.reads.get();
    assert_eq!(
        files::read_position_file(&root, &OWNER),
        Some((3, 88)),
        "both sides readable"
    );
    let reads = disk.reads.get() - before;
    assert!(reads > 1);

    disk.fault.fail_read_in.set(Some(reads - 1));
    let answer = files::read_position_file(&root, &OWNER);
    disk.fault.fail_read_in.set(None);
    assert_eq!(
        answer,
        Some((2, 40)),
        "the side that still reads answers, rather than the fallback below it"
    );
}

/// The durable pair's contract, as one property: a write that reports success
/// is the write a healthy read returns. The pair numbers its generations from
/// what it can read of the two sides, and with both refused it has no basis
/// for a number, so one it picks can lose to whatever the refused side holds
/// while verifying against its own target and reporting success.
#[test]
fn a_place_write_that_reports_success_is_the_one_that_reads_back() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id = book_id(41);
    let first = proto::anchor::ContentAnchor::at(0, 10);
    let second = proto::anchor::ContentAnchor::at(0, 20);
    // Two writes, so the pair holds a generation on each side.
    files::write_place(&root, id, first, source(), None).expect("the first place stores");
    files::write_place(&root, id, second, source(), None).expect("the second place stores");

    let wanted = proto::anchor::ContentAnchor::at(7, 4_096);
    let before = disk.reads.get();
    let _ = files::read_place(&root, id);
    let reads = disk.reads.get() - before;
    assert!(reads > 0, "the lookup reads the card");

    // Fault a run of reads from each starting point, so the sweep covers the
    // pair's two generation probes failing together as well as singly.
    let mut reported_ok = 0;
    for extra in 0..2u32 {
        for nth in 0..reads + 2 {
            // Put the pair back the way it started before each attempt.
            files::write_place(&root, id, first, source(), None).expect("the reset stores");
            files::write_place(&root, id, second, source(), None).expect("the reset stores");

            disk.fault.extra_read_faults.set(extra);
            disk.fault.fail_read_in.set(Some(nth));
            let wrote = files::write_place(&root, id, wanted, source(), None);
            disk.fault.fail_read_in.set(None);
            disk.fault.extra_read_faults.set(0);

            if wrote.is_ok() {
                reported_ok += 1;
                assert_eq!(
                    place_anchor(&root, id),
                    Some(wanted),
                    "{} refused reads from read {nth} reported a write the card does not serve",
                    extra + 1
                );
            }
        }
    }
    assert!(
        reported_ok > 0,
        "the sweep has to get at least one write through"
    );
}

/// A section file's name carries the layout key, which is six bits of the
/// config: line spacing and the wrap-rule version are outside it, so a section
/// paginated under either shares the name. The per-page anchors inside
/// describe breaks that move with both, so resolving a place against the wrong
/// one answers with a page that means something else, and the save that
/// follows writes that page's anchor back. The resolver asks the header rather
/// than trusting whatever named the file.
#[test]
fn a_section_from_another_layout_says_nothing_about_a_place() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    fill_section(&mut store, 0, 60);
    let pages = store.page_count();
    assert!(pages > 1, "the fixture needs more than one page of anchors");
    store.set_cached_spine(0);
    let wrote = files::with_v2_sections_dir(&root, &OWNER, |sections| {
        files::write_v2_section_cache_in(sections.expect("sections dir"), IDENTITY, 0, &store)
    });
    assert!(wrote, "the section writes");

    let last = store
        .page_anchor(pages - 1)
        .expect("the last page has an anchor");
    let settings = store.type_settings();
    let key = store.layout_key();
    assert_eq!(
        files::page_of_anchor_in_section(&root, &OWNER, &store, IDENTITY, 0, last),
        Some(pages as u16 - 1),
        "its own layout resolves the place"
    );

    // Same file, different line spacing.
    store.set_layout(
        TypeSettings {
            spacing: LineSpacing::Relaxed,
            ..settings
        },
        false,
    );
    assert_eq!(
        store.layout_key(),
        key,
        "the fixture depends on spacing staying out of the name"
    );
    assert_eq!(
        files::page_of_anchor_in_section(&root, &OWNER, &store, IDENTITY, 0, last),
        None,
        "another spacing paginates elsewhere, so its anchors are not these"
    );

    // And a section belonging to another copy under the same key.
    store.set_layout(settings, false);
    assert_eq!(
        files::page_of_anchor_in_section(
            &root,
            &OWNER,
            &store,
            (IDENTITY.0, IDENTITY.1 + 1),
            0,
            last
        ),
        None,
        "and a section written for another copy is not this copy's pagination"
    );
}

/// The whole operation. Two layouts are resident, a third arrives, and
/// the card will not free a slot. The reader still gets the book, and the
/// bound is not quietly abandoned. The layout is left without an index, so
/// the next open has to ask the card again rather than fast-hitting past the
/// question.
#[test]
fn a_third_layout_the_card_would_not_make_room_for_stays_off_the_fast_path() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    let first = write_section_under(&root, &mut store, false, 0);
    let second = write_section_under(&root, &mut store, true, 0);
    assert_eq!(resident_count(&root), 2);

    // A third layout arrives. The delete is refused, so the eviction reports
    // that the bound is not met.
    let third = set_third_layout(&mut store);
    assert!(
        third != first && third != second,
        "the fixture has to reach a layout the first two do not: {first} {second} {third}"
    );
    disk.fault.fail_write_in.set(Some(0));
    let within_bound = files::evict_layouts_for(&root, &OWNER, third);
    assert!(
        !within_bound,
        "a refused delete leaves the layout counted, and the caller has to know"
    );

    // What the firmware does with that answer: open the book anyway, and
    // publish without an index.
    store.set_layout_bound_unmet(!within_bound);
    let book = build_book(&root, &mut store, 3);
    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root,
        &OWNER,
        IDENTITY,
        0,
        &mut store,
        &book,
        total_pages(&book),
        false,
        0,
    );
    store.finish_book_load(0, 0, BookLoadStatus::Ready);
    assert_eq!(
        outcome,
        BookPublishOutcome::Ready,
        "the reader asked for this book and gets it"
    );
    assert!(
        matches!(
            files::read_cache_header(&root, KEY),
            files::CacheHeader::Absent
        ),
        "and it is left off the fast path, so the next open cannot skip the eviction"
    );

    // The next open. Nothing to fast-hit, so the eviction runs again, and
    // this time the card cooperates.
    assert_eq!(resident_count(&root), 3, "three until the retry lands");
    assert!(files::evict_layouts_for(&root, &OWNER, store.layout_key()));
    let left = files::resident_layouts(&root, &OWNER).expect("the card answers");
    assert_eq!(left.len(), 2, "the retry brought it back under the bound");
    assert!(
        left.contains(&store.layout_key()),
        "and the layout the reader is on is one of the two"
    );
}

/// The other way the bound goes: a card that will not say what is stored. An
/// empty answer and a refused one look the same to a caller that cannot tell
/// them apart, and it writes one more layout on top of however many are
/// really there.
#[test]
fn a_card_that_will_not_say_what_is_stored_is_not_an_empty_cache() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    let first = write_section_under(&root, &mut store, false, 0);
    write_section_under(&root, &mut store, true, 0);
    assert_eq!(resident_count(&root), 2);

    disk.fault.fail_read_in.set(Some(0));
    assert!(
        files::resident_layouts(&root, &OWNER).is_none(),
        "a refused read is not a list of no layouts"
    );

    disk.fault.fail_read_in.set(Some(0));
    let third = set_third_layout(&mut store);
    assert!(third != first);
    assert!(
        !files::evict_layouts_for(&root, &OWNER, third),
        "and an eviction that cannot see the card refuses rather than waving a third layout through"
    );
    assert_eq!(resident_count(&root), 2, "nothing was deleted on a guess");
}

/// Pagination is derived and a place is not. Evicting every layout of a
/// book leaves the reader's place where it was.
#[test]
fn evicting_pagination_leaves_the_place_alone() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    let id = book_id(11);
    let anchor = proto::anchor::ContentAnchor::at(2, 900);
    files::write_place(&root, id, anchor, source(), Some(0)).expect("the place stores");

    let layout = write_section_under(&root, &mut store, false, 0);
    assert!(files::empty_layout_cache(&root, &OWNER, layout));
    assert_eq!(resident_count(&root), 0);
    assert_eq!(
        place_anchor(&root, id),
        Some(anchor),
        "the place is not pagination and does not go with it"
    );
}

/// The content a test writes its places against: a length, and no recorded
/// hash unless the test is about one.
fn source() -> proto::nvm::PlaceSource {
    proto::nvm::PlaceSource {
        byte_size: IDENTITY.1,
    }
}

fn place_anchor(
    root: &Dir<'_>,
    id: proto::identity::BookId,
) -> Option<proto::anchor::ContentAnchor> {
    files::read_place(root, id)
        .found()
        .map(|place| place.anchor)
}

fn book_id(seed: u8) -> proto::identity::BookId {
    proto::identity::BookId::from_bytes([seed; 16]).expect("a non-zero id")
}

/// The case the anchor exists for, and the one a locator-derived source
/// identity would have thrown away: a proven move keeps the copy's id and
/// changes nothing about its content, so the place stays exact.
#[test]
fn a_move_leaves_a_place_exact() {
    let was = proto::nvm::PlaceSource {
        byte_size: 8_123_456,
    };
    // Same bytes, somewhere else on the card. Nothing about content moved.
    assert!(was.describes(&was), "a move is not a source change");

    // A replacement announces itself by length, which is the whole witness
    // the device has without reading the file.
    let replaced = proto::nvm::PlaceSource {
        byte_size: 8_127_552,
    };
    assert!(!was.describes(&replaced), "a different length settles it");

    // And the limit, stated rather than papered over: a replacement of the
    // same length at the same place reads as the same source. That is the
    // identity rule, and closing it needs a witness of the
    // bytes as they are now, which nothing here holds.
    let same_length = proto::nvm::PlaceSource {
        byte_size: 8_123_456,
    };
    assert!(was.describes(&same_length));
}

/// A place with no trustworthy fraction is still a place. The anchor is the
/// valuable half and it is exact; the progression is the guess for a source
/// that changed.
#[test]
fn a_place_stores_its_anchor_before_it_knows_the_books_length() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let id = book_id(31);
    let anchor = proto::anchor::ContentAnchor::at(6, 1_200);

    files::write_place(&root, id, anchor, source(), None).expect("the place stores");
    let place = files::read_place(&root, id).found().expect("it reads back");
    assert_eq!(place.anchor, anchor, "the anchor is there");
    assert_eq!(
        place.progression, None,
        "and the fraction is honestly absent"
    );
}

/// A place written against other bytes keeps its progression,
/// and says plainly that the anchor is no longer evidence.
#[test]
fn a_place_survives_a_replacement_without_claiming_to_be_exact() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let id = book_id(21);
    let anchor = proto::anchor::ContentAnchor::at(4, 2_048);
    // Two thirds of the way through: the part of a place that survives an edit.
    let progression = (u16::MAX / 3) * 2;

    files::write_place(&root, id, anchor, source(), Some(progression)).expect("the place stores");
    let place = files::read_place(&root, id).found().expect("it reads back");
    assert!(
        place.describes(&source()),
        "against the bytes it was written for"
    );
    assert_eq!(place.anchor, anchor, "so the anchor is exact");

    // A managed replacement keeps the id and changes the bytes, which shows
    // up in the length whatever else it changes.
    let replaced = proto::nvm::PlaceSource {
        byte_size: IDENTITY.1 + 4_096,
    };
    assert!(
        !place.describes(&replaced),
        "the same place against other bytes is a guess"
    );
    assert_eq!(
        place.progression,
        Some(progression),
        "and the guess is made from the progression"
    );
    assert_eq!(
        place.id, id,
        "the copy is the same copy; only what it holds changed"
    );
}

#[test]
fn a_place_belongs_to_the_copy_rather_than_to_a_file() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let id = book_id(7);
    let anchor = proto::anchor::ContentAnchor::at(3, 4_096);

    assert_eq!(place_anchor(&root, id), None, "nothing stored yet");
    files::write_place(&root, id, anchor, source(), Some(0)).expect("the place stores");
    assert_eq!(place_anchor(&root, id), Some(anchor));

    // Nothing about where the book's file sits reached that write, so nothing
    // about its locator can invalidate it. A second copy keeps its own.
    let twin = book_id(9);
    assert_eq!(place_anchor(&root, twin), None, "a twin starts fresh");
    let twin_anchor = proto::anchor::ContentAnchor::at(0, 12);
    files::write_place(&root, twin, twin_anchor, source(), Some(0))
        .expect("the twin stores its own");
    assert_eq!(
        place_anchor(&root, id),
        Some(anchor),
        "and not over this one"
    );
    assert_eq!(place_anchor(&root, twin), Some(twin_anchor));
}

#[test]
fn a_place_is_rewritten_in_place_and_survives_the_write() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let id = book_id(4);
    for page in 0..6u32 {
        let anchor = proto::anchor::ContentAnchor::at(1, page * 700);
        files::write_place(&root, id, anchor, source(), Some(0)).expect("saves");
        assert_eq!(
            place_anchor(&root, id),
            Some(anchor),
            "each save reads back, so the two generations alternate cleanly"
        );
    }
}

/// A place written by a build whose content stream differs cannot be read as
/// content, and opening at the start beats opening somewhere wrong.
#[test]
fn a_place_from_another_content_stream_is_not_believed() {
    let mut bytes = proto::nvm::PlaceRecord {
        id: book_id(2),
        anchor: proto::anchor::ContentAnchor::at(5, 50),
        source: source(),
        progression: Some(0),
        position: None,
    }
    .encode();
    assert!(proto::nvm::PlaceRecord::decode(&bytes).is_some());
    bytes[5] = bytes[5].wrapping_add(1);
    assert_eq!(
        proto::nvm::PlaceRecord::decode(&bytes),
        None,
        "a stream version this build does not index the same way"
    );

    let mut torn = proto::nvm::PlaceRecord {
        id: book_id(2),
        anchor: proto::anchor::ContentAnchor::at(5, 50),
        source: source(),
        progression: Some(0),
        position: None,
    }
    .encode();
    torn[12] ^= 0xFF;
    assert_eq!(
        proto::nvm::PlaceRecord::decode(&torn),
        None,
        "and a torn one fails its checksum"
    );
}

#[test]
fn colliding_copy_cannot_claim_place_dir_held_by_prior_stream_version() {
    fn fnv1a_32(bytes: &[u8]) -> u32 {
        let mut hash = 0x811C_9DC5u32;
        for &byte in bytes {
            hash ^= byte as u32;
            hash = hash.wrapping_mul(0x0100_0193);
        }
        hash
    }

    let owner_id = proto::identity::BookId::from_bytes([
        112, 239, 193, 132, 109, 35, 224, 128, 0, 0, 0, 0, 0, 0, 0, 0,
    ])
    .unwrap();
    let intruder_id = proto::identity::BookId::from_bytes([
        125, 184, 246, 108, 126, 177, 30, 216, 0, 0, 0, 0, 0, 0, 0, 0,
    ])
    .unwrap();
    assert_eq!(
        fnv1a_32(&owner_id.to_bytes()),
        fnv1a_32(&intruder_id.to_bytes()),
        "colliding place directory hashes"
    );
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    files::write_place(
        &root,
        owner_id,
        proto::anchor::ContentAnchor::at(1, 200),
        source(),
        Some(10),
    )
    .expect("seed owner place");

    // Re-stamp the stored record as an older stream generation with a valid
    // checksum (as left on the card from before a firmware stream bump).
    let cache = root.open_dir("READER").unwrap();
    let places = cache.open_dir("PLACES").unwrap();
    let dir_name = {
        let hash = fnv1a_32(&owner_id.to_bytes());
        let mut s = String::new();
        for shift in (0..8).rev() {
            let nibble = (hash >> (shift * 4)) & 0xF;
            s.push(char::from_digit(nibble, 16).unwrap());
        }
        s
    };
    let copy_dir = places.open_dir(dir_name.as_str()).unwrap();
    let mut payload = proto::nvm::PlaceRecord {
        id: owner_id,
        anchor: proto::anchor::ContentAnchor::at(1, 200),
        source: source(),
        progression: Some(10),
        position: None,
    }
    .encode();
    payload[5] = proto::anchor::CONTENT_STREAM_VERSION.saturating_sub(1);
    let tail = payload.len() - 4;
    let sum = fnv1a_32(&payload[..tail]);
    payload[tail..].copy_from_slice(&sum.to_le_bytes());
    assert_eq!(proto::nvm::PlaceRecord::decode(&payload), None);
    assert_eq!(
        proto::nvm::PlaceRecord::decode_owner(&payload),
        Some(owner_id)
    );
    let mut durable = [0u8; proto::durable::DURABLE_MAX_BYTES];
    let len = proto::durable::encode_durable_record(*b"X4PL", 1, &payload, &mut durable).unwrap();
    let posa = copy_dir
        .open_file_in_dir("POSA.BIN", embedded_sdmmc::Mode::ReadWriteCreateOrTruncate)
        .unwrap();
    posa.write(&durable[..len]).unwrap();
    posa.close().unwrap();

    // Verify `read_place` treats the retired-stream record as Absent while
    // `write_place` refuses the colliding intruder and allows the original
    // owner to upgrade it.
    assert!(matches!(
        files::read_place(&root, owner_id),
        files::PlaceRead::Absent
    ));
    assert_eq!(
        files::write_place(
            &root,
            intruder_id,
            proto::anchor::ContentAnchor::at(0, 5),
            source(),
            None,
        ),
        Err(files::PlaceDenied::Taken),
    );
    files::write_place(
        &root,
        owner_id,
        proto::anchor::ContentAnchor::at(2, 50),
        source(),
        None,
    )
    .expect("owning copy upgrades its own place directory");
    assert_eq!(
        place_anchor(&root, owner_id),
        Some(proto::anchor::ContentAnchor::at(2, 50))
    );
}

#[test]
fn a_position_saved_under_the_old_key_survives_the_re_key() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    // What old firmware left behind: a position under the display-path key.
    // Seeded through the current writer, whose claim the legacy reader
    // ignores the way it ignores everything pre-claim firmware did not
    // write.
    let display = "/books/dune.epub";
    let size = 4_096u32;
    let old_key = proto::cache::legacy_position_cache_key(display, size)
        .expect("a direct shelf book has a legacy key");
    let old_owner = proto::cache::CacheOwner {
        key: old_key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "dune.epub",
    };
    files::write_position_file(&root, &old_owner, 17, 3).expect("seed the old position");

    // The book's current key holds nothing yet; the lookup must fall back.
    let owner = proto::cache::CacheOwner {
        key: "E0000001",
        root: proto::library_path::BookRoot::Library,
        locator: "dune.epub",
    };
    assert_eq!(
        files::read_position_file_or_legacy(&root, &owner, display, size),
        Some((17, 3)),
        "an upgrade must not strand the reader's place under the old key"
    );

    // The next ordinary save lands under the current key, which then wins.
    files::write_position_file(&root, &owner, 21, 9).expect("save under the current key");
    assert_eq!(
        files::read_position_file_or_legacy(&root, &owner, display, size),
        Some((21, 9)),
        "a position saved under the current key must shadow the legacy one"
    );

    // A nested display shape has no legacy key: old firmware could not have
    // written one, and a lookalike must not adopt the flat book's position.
    let nested = proto::cache::CacheOwner {
        key: "E0000002",
        root: proto::library_path::BookRoot::Library,
        locator: "fiction/dune.epub",
    };
    assert_eq!(
        files::read_position_file_or_legacy(&root, &nested, "/books/fiction/dune.epub", size),
        None,
        "a nested book must not inherit a flat book's old position"
    );
}

/// A full-hash twin shares the key, the identity, and therefore every
/// `(hash, size)` check, so the directory claim is the only thing keeping
/// it out of the other book's cache. The pair is the verified same-domain
/// collision from `proto::catalog`'s tests.
#[test]
fn a_full_hash_twin_cannot_touch_the_other_books_cache() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let size = 1_234_567u32;
    let hash = proto::cache::source_hash_at(
        proto::library_path::BookRoot::Library,
        "Fiction/zIx6RBhQEK.epub",
        size,
    );
    assert_eq!(
        hash,
        proto::cache::source_hash_at(
            proto::library_path::BookRoot::Library,
            "Fiction/nTfOyBwYzX.epub",
            size,
        ),
        "the collision this test exists for",
    );
    let key = proto::cache::cache_key_from(hash);
    let owner_a = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/zIx6RBhQEK.epub",
    };
    let twin_b = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/nTfOyBwYzX.epub",
    };

    files::ensure_v2_cache_dirs(&root, &owner_a).expect("A claims its directory");
    files::write_position_file(&root, &owner_a, 5, 7).expect("A writes its position");

    // Every hash agrees for B; the claim alone must hold the line, in both
    // directions.
    assert!(
        files::ensure_v2_cache_dirs(&root, &twin_b).is_err(),
        "the twin cannot claim the directory"
    );
    assert!(
        files::write_position_file(&root, &twin_b, 9, 9).is_err(),
        "the twin cannot write into it"
    );
    assert!(
        files::open_v2_book_dir(&root, &twin_b).is_none(),
        "the twin cannot open it, so no artifact under it can load"
    );
    assert_eq!(
        files::read_position_file(&root, &twin_b),
        None,
        "the twin reads no position from it"
    );

    // The owner is untouched by the refusals.
    assert!(files::open_v2_book_dir(&root, &owner_a).is_some());
    assert_eq!(files::read_position_file(&root, &owner_a), Some((5, 7)));
}

/// Clearing a book's cache keeps its position, so it must keep the claim
/// that proves whose position it is: with the claim gone, the surviving
/// place would read as anyone's, and the full-hash twin would inherit it.
#[test]
fn a_cleared_cache_keeps_its_claim_with_its_position() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let size = 1_234_567u32;
    let hash = proto::cache::source_hash_at(
        proto::library_path::BookRoot::Library,
        "Fiction/zIx6RBhQEK.epub",
        size,
    );
    let key = proto::cache::cache_key_from(hash);
    let owner_a = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/zIx6RBhQEK.epub",
    };
    let twin_b = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/nTfOyBwYzX.epub",
    };

    files::ensure_v2_cache_dirs(&root, &owner_a).expect("A claims");
    files::write_position_file(&root, &owner_a, 5, 7).expect("A writes its position");
    files::empty_cache_dir(&root, key.as_str());

    // The ordinary supported clear ran; the twin still gets nothing.
    assert_eq!(
        files::read_position_file(&root, &twin_b),
        None,
        "the cleared cache must not surrender A's position to the twin"
    );
    assert!(
        files::write_position_file(&root, &twin_b, 9, 9).is_err(),
        "nor may the twin adopt the directory"
    );
    // A itself still owns the place it kept.
    assert_eq!(files::read_position_file(&root, &owner_a), Some((5, 7)));
}

/// The sweep releases a departed owner's claim rather than leaving it armed
/// or deleting it. The evidence keeps naming the owner: the owner returning
/// resumes its position, while a twin adopting the key knows the surviving
/// place is not its own and starts clean.
#[test]
fn a_released_claim_lets_the_owner_resume_and_a_twin_adopt_clean() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let size = 1_234_567u32;
    let hash = proto::cache::source_hash_at(
        proto::library_path::BookRoot::Library,
        "Fiction/zIx6RBhQEK.epub",
        size,
    );
    let key = proto::cache::cache_key_from(hash);
    let owner_a = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/zIx6RBhQEK.epub",
    };
    let twin_b = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/nTfOyBwYzX.epub",
    };

    // The owner-returns half: release, then the owner comes back.
    files::ensure_v2_cache_dirs(&root, &owner_a).expect("A claims");
    files::write_position_file(&root, &owner_a, 5, 7).expect("A writes its position");
    assert!(files::release_book_dir_claim(&root, key.as_str()));
    assert_eq!(
        files::read_position_file(&root, &owner_a),
        Some((5, 7)),
        "a released claim still names A, so A still reads its place"
    );
    files::ensure_v2_cache_dirs(&root, &owner_a).expect("A reactivates its released claim");
    assert_eq!(files::read_position_file(&root, &owner_a), Some((5, 7)));

    // The twin-adopts half: release again, then the twin takes the key.
    assert!(files::release_book_dir_claim(&root, key.as_str()));
    files::ensure_v2_cache_dirs(&root, &twin_b).expect("a released key is adoptable");
    assert_eq!(
        files::read_position_file(&root, &twin_b),
        None,
        "the adopted directory starts clean: A's place was provably not B's"
    );
    files::write_position_file(&root, &twin_b, 9, 9).expect("B owns the key now");
    assert_eq!(files::read_position_file(&root, &twin_b), Some((9, 9)));
    // And A is the refused twin from here on.
    assert!(files::ensure_v2_cache_dirs(&root, &owner_a).is_err());
}

/// Put a file of more than two clusters where `key`'s empty `SECTIONS`
/// directory was, and return its chain.
fn a_file_at_sections(
    disk: &SharedDisk,
    root: &Dir<'_>,
    key: &str,
) -> Vec<embedded_sdmmc::ClusterId> {
    let book = book_dir_by_key(root, key).expect("the book directory");
    book.delete_entry_in_dir(proto::cache::CACHE_SECTIONS_DIR)
        .expect("the empty SECTIONS goes");
    let file = book
        .open_file_in_dir(proto::cache::CACHE_SECTIONS_DIR, Mode::ReadWriteCreate)
        .expect("a file at SECTIONS");
    file.write(&vec![0x5A; legacy_file_bytes(disk)])
        .expect("write the file");
    file.close().expect("close the file");
    let first = cluster_of(&book, proto::cache::CACHE_SECTIONS_DIR).expect("the file");
    let chain = chain_from(root, first);
    assert!(chain.len() > 2, "the file spans more than two clusters");
    chain
}

/// A file at `SECTIONS` is cleared for the directory, and its clusters go
/// with it: a bare entry delete would leave the whole chain allocated under
/// no name.
#[test]
fn a_file_at_sections_is_cleared_with_its_clusters() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");
    let chain = a_file_at_sections(&disk, &root, KEY);

    files::ensure_v2_cache_dirs(&root, &OWNER).expect("the directory replaces the file");
    let book = book_dir_by_key(&root, KEY).expect("the book directory");
    book.open_dir(proto::cache::CACHE_SECTIONS_DIR)
        .expect("SECTIONS is a directory again");
    // The new directory takes one cluster, which may be one the file freed.
    let made = cluster_of(&book, proto::cache::CACHE_SECTIONS_DIR);
    for cluster in chain.into_iter().filter(|cluster| Some(*cluster) != made) {
        assert!(
            !chain_is_allocated(&root, cluster),
            "cluster {cluster:?} of the cleared file leaked"
        );
    }
}

/// The same file in a directory with no claim: the claim empties the
/// directory before taking it, and the file is cleared there with its
/// clusters, rather than refusing the claim and with it every open.
#[test]
fn a_file_at_sections_in_an_unclaimed_directory_is_cleared_for_the_claim() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");
    let chain = a_file_at_sections(&disk, &root, KEY);
    let book = book_dir_by_key(&root, KEY).expect("the book directory");
    assert_eq!(
        upload_store::remove_file_reclaiming_clusters(&book, proto::cache::CACHE_CLAIM_FILE),
        upload_store::RemoveStatus::Removed,
        "the claim goes"
    );
    drop(book);

    files::ensure_v2_cache_dirs(&root, &OWNER).expect("the claim clears the file");
    let book = book_dir_by_key(&root, KEY).expect("the book directory");
    book.open_dir(proto::cache::CACHE_SECTIONS_DIR)
        .expect("SECTIONS is a directory again");
    let made = cluster_of(&book, proto::cache::CACHE_SECTIONS_DIR);
    for cluster in chain.into_iter().filter(|cluster| Some(*cluster) != made) {
        assert!(
            !chain_is_allocated(&root, cluster),
            "cluster {cluster:?} of the cleared file leaked"
        );
    }
}

/// Failing to read WHO.BIN is not evidence that there is no owner: a
/// transient card error must refuse the writer rather than authorize it to
/// erase and adopt a directory somebody may hold.
#[test]
fn an_unreadable_claim_refuses_adoption_rather_than_granting_it() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let size = 1_234_567u32;
    let hash = proto::cache::source_hash_at(
        proto::library_path::BookRoot::Library,
        "Fiction/zIx6RBhQEK.epub",
        size,
    );
    let key = proto::cache::cache_key_from(hash);
    let owner_a = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/zIx6RBhQEK.epub",
    };
    let twin_b = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/nTfOyBwYzX.epub",
    };
    files::ensure_v2_cache_dirs(&root, &owner_a).expect("A claims");
    files::write_position_file(&root, &owner_a, 5, 7).expect("A writes its position");

    // Every read from here on fails, wherever in the claim path it lands.
    disk.fault.fail_read_in.set(Some(0));
    assert!(
        files::write_position_file(&root, &twin_b, 9, 9).is_err(),
        "a card that would not answer authorizes nothing"
    );
    disk.fault.fail_read_in.set(None);

    // A's ownership and place survived the twin's faulted attempt.
    assert_eq!(files::read_position_file(&root, &owner_a), Some((5, 7)));
    assert!(files::open_v2_book_dir(&root, &owner_a).is_some());
}

// ---------------------------------------------------------------------------
// Moving through the folder tree, against a card that stops answering.
//
// The whole contract is one sentence: a move either lands with a page of rows
// in front of the reader, or browsing is exactly where it was. The app keeps
// its own depth and rows on that word, so a move that reported success after
// a read it could not make would leave the two halves describing different
// folders, with the screen naming one and every later command landing on the
// other.

/// Descend by long name, since making a directory hands back nothing to
/// descend through and the alias need not be the name.
fn open_child<'a>(dir: &Dir<'a>, name: &str) -> Dir<'a> {
    let entry = upload_store::library::entry_in(dir, name)
        .expect("read")
        .expect("present");
    dir.open_dir(entry.alias).expect("open")
}

/// A shelf with `Fiction/` under it, holding `books` books.
fn seed_shelf(root: &Dir<'_>, books: usize) {
    root.make_dir_in_dir("BOOKS").expect("mkdir");
    let shelf = open_child(root, "BOOKS");
    let top = shelf.create_file_in_dir_lfn("Top.epub").expect("create");
    top.write(b"top").expect("write");
    top.close().expect("close");
    shelf.make_dir_in_dir_lfn("Fiction").expect("mkdir");
    let fiction = open_child(&shelf, "Fiction");
    for index in 0..books {
        let file = fiction
            .create_file_in_dir_lfn(&std::format!("Book {index:03}.epub"))
            .expect("create");
        file.write(b"x").expect("write");
        file.close().expect("close");
    }
}

/// At the library root with its listing loaded, which is where every move
/// below starts.
fn at_library_root(root: &Dir<'_>) -> Box<ReaderStore> {
    let mut store = Box::new(ReaderStore::new());
    reader_cache::browse::list_here(&mut store, root, true).expect("the root lists");
    store
}

/// A store browsing the last row of the library root, which is a folder.
fn in_last_folder(root: &Dir<'_>) -> Box<ReaderStore> {
    let mut store = at_library_root(root);
    let folder = store.browse().count() - 1;
    assert!(matches!(
        reader_cache::browse::choose_row(&mut store, root, folder, true),
        reader_cache::browse::RowChoice::Entered(_)
    ));
    store
}

/// `BOOKS/Fiction` holding `Book 000.epub` onward, written out of name order
/// so a page that skipped by card order would show the wrong names. `books`
/// must not be a multiple of 7, or the order repeats.
fn seed_shuffled_books(root: &Dir<'_>, books: usize) {
    root.make_dir_in_dir("BOOKS").expect("mkdir");
    let shelf = open_child(root, "BOOKS");
    shelf.make_dir_in_dir_lfn("Fiction").expect("mkdir");
    let fiction = open_child(&shelf, "Fiction");
    for index in 0..books {
        let file = fiction
            .create_file_in_dir_lfn(&std::format!("Book {:03}.epub", index * 7 % books))
            .expect("create");
        file.write(b"x").expect("write");
        file.close().expect("close");
    }
}

/// `BOOKS/Shelves` holding folders `Shelf 000` onward, written out of name
/// order as [`seed_shuffled_books`] writes its books, and handed back for a
/// test to add to.
fn seed_shuffled_shelves<'a>(root: &Dir<'a>, folders: usize) -> Dir<'a> {
    root.make_dir_in_dir("BOOKS").expect("mkdir");
    let shelf = open_child(root, "BOOKS");
    shelf.make_dir_in_dir_lfn("Shelves").expect("mkdir");
    let shelves = open_child(&shelf, "Shelves");
    for index in 0..folders {
        shelves
            .make_dir_in_dir_lfn(&std::format!("Shelf {:03}", index * 7 % folders))
            .expect("mkdir");
    }
    shelves
}

/// The move that motivated the checkpoint. Every read the move makes is
/// failed in turn, and each outcome has to be one of exactly two things: the
/// move landed with the page it was supposed to validate itself against, or
/// browsing is where it started. The middle case is the bug: a count that
/// answered, a page that did not, and both halves committed to a folder with
/// no rows in it.
#[test]
fn a_move_either_lands_with_its_rows_or_does_not_move() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shelf(&root, 4);

    let folder = {
        let store = at_library_root(&root);
        let folder = store.browse().count() - 1;
        assert_eq!(
            store.folder_row(folder as usize).map(|row| row.is_dir),
            Some(true),
            "the last row is the folder"
        );
        folder
    };

    let mut refusals = 0usize;
    let mut arrivals = 0usize;
    for probe in 0..64 {
        let mut attempt = at_library_root(&root);
        let was_at = attempt.browse().path().clone();
        let was_count = attempt.browse().count();

        disk.fault.fail_read_in.set(Some(probe));
        let outcome = reader_cache::browse::choose_row(&mut attempt, &root, folder, true);
        disk.fault.fail_read_in.set(None);

        match outcome {
            reader_cache::browse::RowChoice::Entered(listing) => {
                arrivals += 1;
                assert_eq!(attempt.browse().path().as_str(), "Fiction");
                assert!(listing.count > 0, "probe {probe}: the folder has books");
                assert!(
                    !attempt.folder_rows().is_empty(),
                    "probe {probe}: entered a folder whose page was never read",
                );
            }
            reader_cache::browse::RowChoice::Failed => {
                refusals += 1;
                assert_eq!(
                    attempt.browse().path().as_str(),
                    was_at.as_str(),
                    "probe {probe}: a refused move moved anyway",
                );
                assert_eq!(attempt.browse().count(), was_count, "probe {probe}");
            }
            other => panic!("probe {probe}: {other:?}"),
        }
    }
    assert!(refusals > 0, "no read in the move could be failed");
    assert!(arrivals > 0, "no read in the move was survivable");
}

/// The same sweep for Back, which finds the folder it left in the walk that
/// counts the parent. A departure that lands has to have counted the whole
/// parent: one that stopped early could pass over the very name the cursor
/// was going back to, and report a shorter folder than the card holds.
#[test]
fn a_departure_either_counts_the_whole_parent_or_does_not_move() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    // More books than one page holds, so the parent walk takes several.
    seed_shelf(&root, 40);

    let (folder, root_rows) = {
        let store = at_library_root(&root);
        (store.browse().count() - 1, store.browse().count())
    };

    let mut refusals = 0usize;
    let mut arrivals = 0usize;
    for probe in 0..96 {
        let mut attempt = at_library_root(&root);
        assert!(matches!(
            reader_cache::browse::choose_row(&mut attempt, &root, folder, true),
            reader_cache::browse::RowChoice::Entered(_)
        ));
        let inside = attempt.browse().path().clone();
        let inside_count = attempt.browse().count();

        disk.fault.fail_read_in.set(Some(probe));
        let left = reader_cache::browse::leave_folder(&mut attempt, &root, true);
        disk.fault.fail_read_in.set(None);

        match left {
            Some(listing) => {
                arrivals += 1;
                assert!(attempt.browse().is_root(), "probe {probe}");
                assert_eq!(
                    listing.count, root_rows,
                    "probe {probe}: a departure that landed walked a short parent",
                );
                assert_eq!(
                    listing.selection,
                    root_rows - 1,
                    "probe {probe}: and lost the folder it was going back to",
                );
            }
            None => {
                refusals += 1;
                assert_eq!(
                    attempt.browse().path().as_str(),
                    inside.as_str(),
                    "probe {probe}: a refused departure left anyway",
                );
                assert_eq!(attempt.browse().count(), inside_count, "probe {probe}");
            }
        }
    }
    assert!(refusals > 0, "no read in the departure could be failed");
    assert!(arrivals > 0, "no read in the departure was survivable");
}

/// The relist a scan owes, under the same oracle as a move. A card that
/// answered the scan and then would not answer for the rows must not come
/// back looking like a card with no books on it: those are different states,
/// and the row count alone cannot tell them apart.
#[test]
fn a_post_scan_relist_either_lists_or_reports_it_could_not() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shelf(&root, 4);

    // What the root really holds, read cleanly.
    let truth = {
        let mut store = Box::new(ReaderStore::new());
        reader_cache::browse::relist_root(&mut store, &root, true).expect("a readable root lists")
    };
    assert!(truth.count > 0, "the card has books and a folder on it");

    let mut refusals = 0usize;
    let mut arrivals = 0usize;
    for probe in 0..64 {
        let mut store = Box::new(ReaderStore::new());
        // Somewhere else entirely, the way a scan finds browsing.
        reader_cache::browse::list_here(&mut store, &root, true).expect("root lists");
        let folder = store.browse().count() - 1;
        assert!(matches!(
            reader_cache::browse::choose_row(&mut store, &root, folder, true),
            reader_cache::browse::RowChoice::Entered(_)
        ));

        disk.fault.fail_read_in.set(Some(probe));
        let listed = reader_cache::browse::relist_root(&mut store, &root, true);
        disk.fault.fail_read_in.set(None);

        match listed {
            Some(listing) => {
                arrivals += 1;
                assert_eq!(
                    listing, truth,
                    "probe {probe}: a relist that landed described a different root",
                );
                assert!(
                    !store.folder_rows().is_empty(),
                    "probe {probe}: listed a root whose page was never read",
                );
            }
            None => {
                refusals += 1;
                assert!(
                    store.browse().is_root(),
                    "probe {probe}: a scan puts browsing at the root either way",
                );
                assert_eq!(
                    store.browse().count(),
                    0,
                    "probe {probe}: a root that could not be read holds no rows",
                );
                assert!(store.folder_rows().is_empty(), "probe {probe}");
            }
        }
    }
    assert!(refusals > 0, "no read in the relist could be failed");
    assert!(arrivals > 0, "no read in the relist was survivable");
}

/// The relist retires every row number picked before it, whether or not the
/// catalog moved. A scan whose recovery is unfinished rebuilds nothing, so
/// the catalog epoch stands, and browsing goes back to the root anyway: a row
/// A page the card would not read leaves no rows behind.
///
/// `ensure_page` runs before every Library paint and slides the resident
/// page over the rows about to be drawn. It is best-effort by contract: a
/// card that stalls costs that paint its rows. What it must not do is keep
/// serving the page the reader has just scrolled off, so both ways of
/// failing, the folder that would not open and the page that would not
/// read, have to leave the same nothing behind.
///
/// Both ways end in the same empty page, so the sweep alone cannot say
/// which one it exercised, and a later change that made resolution cost
/// more reads could leave it testing only the open. Each probe is therefore
/// run twice on two freshly built cards, once through `open_listing` alone
/// to learn whether that probe faults the opening, and once through
/// `ensure_page`. A fresh card per run makes the read sequence after the
/// arming point identical between the two, so the first run is an oracle
/// for the second, and the count below is of failures proven to be inside
/// the paging.
#[test]
fn a_page_that_would_not_read_leaves_no_rows_behind() {
    /// Build a card, enter the seeded folder, and hand the caller the disk,
    /// the card root, the store and the last row number.
    fn in_the_folder(f: impl FnOnce(&SharedDisk, &Dir<'_>, Box<ReaderStore>, u16)) {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        seed_shelf(&root, 40);
        let store = in_last_folder(&root);
        let far = store.browse().count() - 1;
        f(&disk, &root, store, far);
    }

    let mut page_failures = 0usize;
    let mut open_failures = 0usize;
    for probe in 0..48 {
        // The oracle: with this probe armed, does the opening survive?
        let mut opened = false;
        in_the_folder(|disk, root, store, _| {
            let path = store.browse().path().clone();
            disk.fault.fail_read_in.set(Some(probe));
            opened = matches!(
                upload_store::library::open_listing(root, &path),
                Ok(Some(_))
            );
            disk.fault.fail_read_in.set(None);
        });

        in_the_folder(|disk, root, mut store, far| {
            assert!(
                store.folder_row(0).is_some(),
                "the folder came with its first page",
            );
            disk.fault.fail_read_in.set(Some(probe));
            let touched = reader_cache::browse::ensure_page(&mut store, root, far, true);
            disk.fault.fail_read_in.set(None);
            if !touched || store.folder_row(far as usize).is_some() {
                // Either no read was owed, or the read got through despite
                // the armed fault. Neither is this test's case.
                return;
            }
            if opened {
                page_failures += 1;
            } else {
                open_failures += 1;
            }
            assert_eq!(
                store.folder_rows().len(),
                0,
                "a page the card would not read leaves the resident page \
                 empty, not holding the rows the reader scrolled away from",
            );
        });
    }
    assert!(
        page_failures > 0,
        "the sweep has to have failed at least one read inside the paging, \
         not only inside the opening ({open_failures} of those)",
    );
}

/// picked in the folder it left names a different child of a different place.
#[test]
fn a_relist_retires_the_rows_picked_before_it() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shelf(&root, 4);

    let mut store = Box::new(ReaderStore::new());
    reader_cache::browse::list_here(&mut store, &root, true).expect("root lists");
    let before = store.browse_epoch();
    let catalog_before = store.catalog_epoch();

    let folder = store.browse().count() - 1;
    assert!(matches!(
        reader_cache::browse::choose_row(&mut store, &root, folder, true),
        reader_cache::browse::RowChoice::Entered(_)
    ));
    assert_eq!(
        store.browse_epoch(),
        before,
        "a move the reader asked for is not a reposition",
    );

    reader_cache::browse::relist_root(&mut store, &root, true).expect("root lists");
    assert!(store.browse().is_root());
    assert_ne!(
        store.browse_epoch(),
        before,
        "the reposition retires the rows the reader was looking at",
    );
    assert_eq!(
        store.catalog_epoch(),
        catalog_before,
        "and it does so without the catalog having moved at all",
    );
}

/// A failed relist retires them too: it has left the folder either way, so a
/// row picked there is just as stale.
#[test]
fn a_relist_that_could_not_read_still_retires_them() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shelf(&root, 4);

    let mut refused = 0usize;
    for probe in 0..64 {
        let mut store = Box::new(ReaderStore::new());
        reader_cache::browse::list_here(&mut store, &root, true).expect("root lists");
        let folder = store.browse().count() - 1;
        assert!(matches!(
            reader_cache::browse::choose_row(&mut store, &root, folder, true),
            reader_cache::browse::RowChoice::Entered(_)
        ));
        let before = store.browse_epoch();

        disk.fault.fail_read_in.set(Some(probe));
        let listed = reader_cache::browse::relist_root(&mut store, &root, true);
        disk.fault.fail_read_in.set(None);

        assert_ne!(
            store.browse_epoch(),
            before,
            "probe {probe}: the folder was left whether or not the root read",
        );
        if listed.is_none() {
            refused += 1;
        }
    }
    assert!(refused > 0, "no read in the relist could be failed");
}

// ---------------------------------------------------------------------------
// Recognising a moved book.
//
// A cache key is derived from the locator, so a reader who tidies a book into
// a folder re-keys it away from its own position. The position survives on
// the card and becomes unreachable. The claim records what the file *is* so
// the sweep can put the two back together.

/// A digest of real bytes. `SourceDigest` is only constructible by hashing a
/// stream, which is the point of it: the writers below take that type
/// precisely so a caller cannot reach them with a value read off a card.
fn hashed(bytes: &[u8]) -> proto::source::SourceDigest {
    let mut hasher = proto::source::SourceHasher::new();
    hasher.update(bytes);
    hasher.finish()
}

/// A book at `locator`, keyed as the firmware keys it, so the tests move real
/// keys rather than made-up ones.
fn moved_owner(locator: &str, size: u32) -> (String, proto::library_path::BookRoot) {
    let hash = proto::cache::source_hash_at(proto::library_path::BookRoot::Library, locator, size);
    (
        proto::cache::cache_key_from(hash).as_str().to_string(),
        proto::library_path::BookRoot::Library,
    )
}

/// A listing far longer than any number of batches somebody might write
/// down, walked one name at a time.
///
/// The point is the count of batches, so the batch is one and the listing is
/// thousands: what ends the walk has to be the end of the listing. A test
/// that merely runs deeper than one batch proves only that the ceiling is
/// higher than the test, which is how the ceiling this replaces survived
/// its own regression.
#[test]
fn no_number_of_batches_is_what_ends_the_walk() {
    let listing: Vec<String> = (0..4_000).map(|i| std::format!("E{i:07x}")).collect();
    let mut seen: Vec<String> = Vec::new();
    let mut batches = 0usize;

    files::walk_in_batches(
        1,
        |skip, want, keys| {
            for name in listing.iter().skip(skip).take(want) {
                keys.push(heapless::String::try_from(name.as_str()).expect("8 bytes"))
                    .expect("within the batch");
            }
        },
        |_| true,
        |keys| {
            batches += 1;
            for key in keys {
                seen.push(key.as_str().to_string());
            }
        },
    );

    assert_eq!(
        batches,
        listing.len(),
        "one name per batch, and all of them"
    );
    assert_eq!(seen, listing, "in order, none skipped");
}

/// A listing that keeps naming an entry it reports as gone would be handed
/// over forever. The walk stops instead, on the batch that neither moved the
/// cursor nor changed the name it starts with.
#[test]
fn a_listing_that_contradicts_itself_stops_the_walk() {
    let listing: Vec<String> = (0..8).map(|i| std::format!("E{i:07x}")).collect();
    let mut handed = 0usize;

    files::walk_in_batches(
        2,
        |skip, want, keys| {
            for name in listing.iter().skip(skip).take(want) {
                keys.push(heapless::String::try_from(name.as_str()).expect("8 bytes"))
                    .expect("within the batch");
            }
        },
        // Everything is reported gone, and nothing leaves the listing.
        |_| false,
        |keys| {
            handed += keys.len();
            // Without the guard this walk does not end. Say so as a failure
            // rather than as a test run that hangs.
            assert!(
                handed <= 8,
                "the walk is handing the same names over forever"
            );
        },
    );

    assert_eq!(
        handed, 4,
        "two batches of the same names, and then it gives up",
    );
}

/// A folder with more rows than a cursor can address is refused, not
/// truncated. Clamping would publish a listing that stops at 65,535 and
/// leave every child after it unreachable, which is the failure the catalog
/// refuses an oversized library to avoid. Folders count their
/// subdirectories as rows, so a card whose catalog is comfortably legal can
/// still hold a folder past this.
#[test]
fn a_folder_past_the_cursor_is_refused_rather_than_shortened() {
    assert_eq!(reader_cache::browse::addressable_rows(0), Some(0));
    assert_eq!(
        reader_cache::browse::addressable_rows(u16::MAX as usize),
        Some(u16::MAX),
        "exactly full still lists"
    );
    assert_eq!(
        reader_cache::browse::addressable_rows(u16::MAX as usize + 1),
        None,
        "one past it hides a child, so it refuses"
    );
}

/// Every cache directory is reached, including the ones past a batch.
///
/// The walk holds a few dozen names at a time and has to restart
/// enumeration for each batch, because files cannot be opened while a
/// directory iteration holds the lock. Without a cursor it hands over the
/// same first names on every scan, and the sweep that consumes it is what
/// reconciles a moved book: a directory sitting past the first batch behind
/// perfectly healthy ones would be reconciled on no scan at all, and its
/// reader's place would stay stranded under the old key for the life of the
/// card.
#[test]
fn the_walk_reaches_past_its_first_batch() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    // Several batches deep, not one. A walk capped at any fixed number of
    // batches is the same starvation further out, so what this pins is that
    // the count of batches is not what stops it.
    let wanted = files::CACHE_SWEEP_BATCH * 5 + 1;
    let mut made: Vec<String> = Vec::new();
    for index in 0..wanted {
        let locator = std::format!("Book {index:03}.epub");
        let (key, book_root) = moved_owner(&locator, 4096);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: book_root,
            locator: &locator,
        };
        // A position makes the directory one nothing reclaims, which is the
        // shape that starves the walk: healthy directories that stay.
        files::write_position_file(&root, &owner, 1, 1).expect("seed");
        made.push(key);
    }

    let mut seen: Vec<String> = Vec::new();
    let mut batches = 0;
    files::for_each_cache_dir(&root, files::CACHE_SWEEP_BATCH, |keys| {
        batches += 1;
        for key in keys {
            seen.push(key.as_str().to_string());
        }
    });

    assert!(batches > 1, "the point is that it took more than one batch");
    seen.sort();
    made.sort();
    assert_eq!(seen.len(), wanted, "every directory was handed over once");
    assert_eq!(seen, made, "and they were the ones on the card");
}

/// A caller that reclaims directories shortens the listing behind it. The
/// cursor counts what survived rather than what it asked about, or the
/// entries that moved up into the gap would be stepped over.
#[test]
fn reclaiming_inside_the_walk_does_not_skip_what_moves_up() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let wanted = files::CACHE_SWEEP_BATCH + 3;
    for index in 0..wanted {
        let locator = std::format!("Book {index:03}.epub");
        let (key, book_root) = moved_owner(&locator, 4096);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: book_root,
            locator: &locator,
        };
        // A claim and no place to keep, so reclaiming takes the whole
        // directory rather than leaving one behind for its position.
        files::record_cache_evidence(&root, &owner, Some(9), Some(hashed(b"x"))).expect("seed");
    }

    // Reclaim each directory as it is handed over, the way the sweep does
    // for a cache whose book is gone. Every one leaves the listing, so a
    // cursor counting what it asked about rather than what survived would
    // walk straight past the entries that moved up.
    let mut seen = 0usize;
    files::for_each_cache_dir(&root, files::CACHE_SWEEP_BATCH, |keys| {
        seen += keys.len();
        for key in keys {
            assert!(
                files::empty_cache_dir(&root, key.as_str()),
                "a claim-only directory is reclaimable"
            );
            assert!(
                !files::book_dir_exists(&root, key.as_str()),
                "and it left the listing"
            );
        }
    });

    assert_eq!(
        seen, wanted,
        "every directory was handed over even as the listing shrank under the walk",
    );
}

/// A book that is sitting right there, probed through a card that stumbles.
///
/// This answer decides whether a directory enters move reconciliation, and
/// reconciliation ends by retiring a claim. Worse, the search that follows
/// excludes the owner's own locator, so a live book falsely called gone
/// cannot be found again; what can be found is a byte-identical copy
/// somewhere else, which is the state merge this layer exists to refuse. So
/// no read fault may turn a book that is present into one that left.
#[test]
fn a_read_fault_cannot_report_a_present_book_as_departed() {
    let mut stumbled = 0;
    // The probe costs three reads. The range runs well past that so a change
    // that adds one is still covered; the extra rounds fault nothing and
    // assert the clean answer.
    for probe in 0..24 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        seed_shelf(&root, 1);

        let locator = "Fiction/Book 000.epub";
        let size = 1;
        let key = proto::cache::cache_key_from(proto::cache::source_hash_at(
            proto::library_path::BookRoot::Library,
            locator,
            size,
        ));

        // With no fault at all it is plainly there, or the probe below
        // proves nothing about faults.
        assert_eq!(
            files::claimant_place(
                &root,
                proto::library_path::BookRoot::Library,
                locator,
                key.as_str()
            ),
            files::ClaimantPlace::Live,
            "the seeded book reads as present",
        );

        disk.fault.fail_read_in.set(Some(probe));
        let seen = files::claimant_place(
            &root,
            proto::library_path::BookRoot::Library,
            locator,
            key.as_str(),
        );
        disk.fault.fail_read_in.set(None);

        assert_ne!(
            seen,
            files::ClaimantPlace::Gone,
            "probe {probe}: a book on the card reported as departed",
        );
        if seen == files::ClaimantPlace::Unreadable {
            stumbled += 1;
        }
    }
    assert!(
        stumbled > 0,
        "no probe made the card stumble, so this proves nothing",
    );
}

/// A book that really is not there is not a card that stumbled. Reclaiming
/// a deleted book's cache depends on saying so.
#[test]
fn a_book_that_is_gone_reads_as_gone() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shelf(&root, 1);

    assert_eq!(
        files::claimant_place(
            &root,
            proto::library_path::BookRoot::Library,
            "Fiction/Not Here.epub",
            "E0000000"
        ),
        files::ClaimantPlace::Gone,
    );
}

/// A move whose destination lands on the departed book's own cache key.
///
/// A key is 28 bits of a hash of a place, so two locators can share one, and
/// `proto` carries a pair that collide outright. Then the place the reader
/// left is already in the directory the moved book will use, and there is
/// nothing to carry: what is wrong is the claim, which still names a locator
/// that is gone. Left alone, the next open reads that claim as another
/// book's, adopts the directory, and clears the position on the way in.
///
/// So the carry re-attributes in place. The gate that would refuse this,
/// seeing a stranger, is the one the confirmed digest exists to answer.
#[test]
fn a_move_onto_its_own_key_keeps_the_place_by_changing_whose_it_is() {
    let size = 1_234_567;
    let from_locator = "Fiction/zIx6RBhQEK.epub";
    let to_locator = "Fiction/nTfOyBwYzX.epub";
    let (from_key, book_root) = moved_owner(from_locator, size);
    let (to_key, _) = moved_owner(to_locator, size);
    assert_eq!(
        from_key, to_key,
        "the collision this test exists for; proto pins the pair"
    );

    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let from = proto::cache::CacheOwner {
        key: from_key.as_str(),
        root: book_root,
        locator: from_locator,
    };
    let to = proto::cache::CacheOwner {
        key: to_key.as_str(),
        root: book_root,
        locator: to_locator,
    };
    files::write_position_file(&root, &from, 12, 340).expect("a place to keep");

    assert_eq!(
        files::carry_position(&root, &from, &to, hashed(b"the book"), Some(9)),
        Ok(true),
    );

    assert_eq!(
        files::read_position_file(&root, &to),
        Some((12, 340)),
        "the moved book reads the place it left",
    );
    match files::read_book_dir_claimant(&root, to_key.as_str()) {
        files::DirClaimant::Claimed {
            locator, released, ..
        } => {
            assert_eq!(
                locator.as_str(),
                to_locator,
                "the directory is the new one's"
            );
            assert!(!released, "and it is held, not retired");
        }
        other => panic!("the directory should be claimed by the mover, got {other:?}"),
    }

    // The evidence goes with it, or the next move has no witness.
    let files::DirClaimant::Claimed { evidence, .. } =
        files::read_book_dir_claimant(&root, to_key.as_str())
    else {
        unreachable!()
    };
    assert!(evidence.digest.is_some(), "a witness for the next move");
}

/// The repair, end to end: a position written under one locator is readable
/// under the other, and the evidence goes with it so a second move still has
/// a witness. Losing that on the first carry is how this works once and then
/// silently stops.
#[test]
fn a_carried_position_arrives_with_the_evidence_that_found_it() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let (from_key, book_root) = moved_owner("Dune.epub", 4096);
    let (to_key, _) = moved_owner("Fiction/Dune.epub", 4096);
    let from = proto::cache::CacheOwner {
        key: from_key.as_str(),
        root: book_root,
        locator: "Dune.epub",
    };
    let to = proto::cache::CacheOwner {
        key: to_key.as_str(),
        root: book_root,
        locator: "Fiction/Dune.epub",
    };
    assert_ne!(
        from.key, to.key,
        "a move re-keys the book, which is the bug"
    );

    files::write_position_file(&root, &from, 12, 340).expect("seed a position");
    let digest = hashed(b"the bytes this copy holds");
    assert!(files::carry_position(&root, &from, &to, digest, Some(77)).expect("carry"));
    assert_eq!(
        files::read_position_file(&root, &to),
        Some((12, 340)),
        "the reader resumes where they left off, under the new key",
    );

    match files::read_book_dir_claimant(&root, to.key) {
        files::DirClaimant::Claimed {
            locator, evidence, ..
        } => {
            assert_eq!(locator.as_str(), "Fiction/Dune.epub");
            assert_eq!(evidence.cluster, Some(77));
            assert_eq!(
                evidence.digest,
                Some(CachedSourceDigest::new(digest)),
                "a second move still has a witness"
            );
        }
        other => panic!("the carried directory must be claimed: {other:?}"),
    }
}

/// A departed directory with nothing in it is the ordinary case, and it is
/// not a failure. Reporting one as carried would have the sweep believe it
/// repaired something.
#[test]
fn a_departed_directory_with_no_position_carries_nothing() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let (from_key, book_root) = moved_owner("Dune.epub", 4096);
    let (to_key, _) = moved_owner("Fiction/Dune.epub", 4096);
    let from = proto::cache::CacheOwner {
        key: from_key.as_str(),
        root: book_root,
        locator: "Dune.epub",
    };
    let to = proto::cache::CacheOwner {
        key: to_key.as_str(),
        root: book_root,
        locator: "Fiction/Dune.epub",
    };
    assert!(!files::carry_position(&root, &from, &to, hashed(b"anything"), None).expect("carry"));
    assert_eq!(files::read_position_file(&root, &to), None);
}

/// Evidence arrives in two pieces at two different times: the chain when the
/// book is resolved, the digest when it is read. Recording one must not erase
/// the other, and neither must an ordinary position write.
#[test]
fn evidence_accumulates_and_ordinary_writes_leave_it_alone() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    files::record_cache_evidence(&root, &OWNER, Some(512), None).expect("chain first");
    let digest = hashed(b"some other bytes");
    files::record_cache_evidence(&root, &OWNER, None, Some(digest)).expect("digest after");

    let held = match files::read_book_dir_claimant(&root, OWNER.key) {
        files::DirClaimant::Claimed { evidence, .. } => evidence,
        other => panic!("claimed: {other:?}"),
    };
    assert_eq!(
        held.cluster,
        Some(512),
        "the digest did not erase the chain"
    );
    assert_eq!(held.digest, Some(CachedSourceDigest::new(digest)));

    // A position write re-claims the directory. It is about ownership, not
    // about what the file is, and must carry the evidence through untouched.
    files::write_position_file(&root, &OWNER, 4, 9).expect("position");
    let after = match files::read_book_dir_claimant(&root, OWNER.key) {
        files::DirClaimant::Claimed { evidence, .. } => evidence,
        other => panic!("claimed: {other:?}"),
    };
    assert_eq!(after, held, "an ordinary claim write is not an erasure");
}

/// The release is where the evidence has to survive. The sweep releases a
/// departed owner's claim, and that release rewrites the claim: if it wrote
/// an empty record it would destroy the witness in the very pass that needs
/// it, and a book that moved twice would be unrecognisable the second time.
#[test]
fn releasing_a_claim_keeps_the_evidence_the_sweep_reads() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let digest = hashed(b"bytes worth recognising later");
    files::record_cache_evidence(&root, &OWNER, Some(4_211), Some(digest)).expect("record");
    files::write_position_file(&root, &OWNER, 8, 100).expect("position");

    assert!(files::release_book_dir_claim(&root, OWNER.key), "release");

    match files::read_book_dir_claimant(&root, OWNER.key) {
        files::DirClaimant::Claimed {
            released, evidence, ..
        } => {
            assert!(released, "the sweep released it");
            assert_eq!(evidence.cluster, Some(4_211), "and kept what the file is");
            assert_eq!(evidence.digest, Some(CachedSourceDigest::new(digest)));
        }
        other => panic!("a released claim still names its owner: {other:?}"),
    }
    assert_eq!(
        files::read_position_file(&root, &OWNER),
        Some((8, 100)),
        "and the place it was protecting",
    );
}

/// A read fault during the release must not be read as a claim that had no
/// evidence. The release rewrites the claim in the very pass that wants to
/// recognise a move, so one unanswered read there would destroy the witness
/// on the way past, and the rewrite would report success having done it.
#[test]
fn a_read_fault_during_release_cannot_erase_the_evidence() {
    let digest = hashed(b"bytes worth recognising later");
    for probe in 0..30 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        files::record_cache_evidence(&root, &OWNER, Some(4_211), Some(digest)).expect("record");

        disk.fault.fail_read_in.set(Some(probe));
        let released = files::release_book_dir_claim(&root, OWNER.key);
        disk.fault.fail_read_in.set(None);

        // A fault can tear the claim mid-write, and a torn claim is not a
        // claim: the sweep reads it as unclaimed and nothing inherits from
        // it. What must not happen is a well-formed claim that survived with
        // its evidence stripped, because that reads as authoritative.
        if let files::DirClaimant::Claimed { evidence, .. } =
            files::read_book_dir_claimant(&root, OWNER.key)
        {
            assert_eq!(
                (evidence.cluster, evidence.digest),
                (Some(4_211), Some(CachedSourceDigest::new(digest))),
                "probe {probe}: released={released} left a valid claim with no witness",
            );
        }
    }
}

/// A departed book coming back reactivates its released claim, and that
/// rewrite is the one that has to re-read the evidence rather than being
/// handed it. A read fault there must refuse, not write a well-formed active
/// claim with the witness stripped out.
#[test]
fn a_returning_owner_does_not_reactivate_over_its_own_evidence() {
    let digest = hashed(b"the bytes this copy holds");
    for probe in 0..30 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        files::record_cache_evidence(&root, &OWNER, Some(4_211), Some(digest)).expect("record");
        assert!(files::release_book_dir_claim(&root, OWNER.key), "depart");

        // Coming back: the position write reclaims, which reactivates.
        disk.fault.fail_read_in.set(Some(probe));
        let back = files::write_position_file(&root, &OWNER, 3, 4);
        disk.fault.fail_read_in.set(None);

        if let files::DirClaimant::Claimed { evidence, .. } =
            files::read_book_dir_claimant(&root, OWNER.key)
        {
            assert_eq!(
                (evidence.cluster, evidence.digest),
                (Some(4_211), Some(CachedSourceDigest::new(digest))),
                "probe {probe}: back={back:?} reactivated over the witness",
            );
        }
    }
}

/// Adding one half of the evidence must not erase the other when the read of
/// what is already there fails.
#[test]
fn a_read_fault_while_accumulating_refuses_rather_than_forgets() {
    let digest = hashed(b"the second half");
    for probe in 0..30 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        files::record_cache_evidence(&root, &OWNER, Some(4_211), None).expect("chain");

        disk.fault.fail_read_in.set(Some(probe));
        let added = files::record_cache_evidence(&root, &OWNER, None, Some(digest));
        disk.fault.fail_read_in.set(None);

        if let files::DirClaimant::Claimed { evidence, .. } =
            files::read_book_dir_claimant(&root, OWNER.key)
        {
            assert_eq!(
                evidence.cluster,
                Some(4_211),
                "probe {probe}: added={added:?} left a valid claim missing the chain \
                 it was adding to",
            );
        }
    }
}

/// The readback has to prove the transition, not merely the evidence. A
/// release keeps its evidence identical by design, so a verifier comparing
/// evidence alone cannot tell whether the released bit ever landed.
#[test]
fn a_release_that_does_not_land_is_not_reported_as_landed() {
    let digest = hashed(b"unchanged across the release");
    for probe in 0..30 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        files::record_cache_evidence(&root, &OWNER, Some(7), Some(digest)).expect("record");

        disk.fault.fail_write_in.set(Some(probe));
        let released = files::release_book_dir_claim(&root, OWNER.key);
        disk.fault.fail_write_in.set(None);

        if released {
            match files::read_book_dir_claimant(&root, OWNER.key) {
                files::DirClaimant::Claimed {
                    released: on_card, ..
                } => assert!(
                    on_card,
                    "probe {probe}: reported a release the card did not take",
                ),
                other => panic!("probe {probe}: reported a release, card says {other:?}"),
            }
        }
    }
}

/// The presence question asks the directory, not the claim over it, and has
/// to answer in both directions: a built book that has not been read to a
/// place yet is a directory a carry may write, and one that remembers a
/// place is not.
#[test]
fn a_directory_holds_a_position_only_once_one_is_written() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let (key, book_root) = moved_owner("Dune.epub", 4096);
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root: book_root,
        locator: "Dune.epub",
    };

    assert_eq!(
        files::book_dir_position_presence(&root, key.as_str()),
        files::PositionPresence::Absent,
        "no directory at all"
    );

    files::record_cache_evidence(&root, &owner, Some(9), Some(hashed(b"the book")))
        .expect("claim the directory");
    assert_eq!(
        files::book_dir_position_presence(&root, key.as_str()),
        files::PositionPresence::Absent,
        "claimed, and nothing yet to lose"
    );

    files::write_position_file(&root, &owner, 12, 340).expect("a place to keep");
    assert_eq!(
        files::book_dir_position_presence(&root, key.as_str()),
        files::PositionPresence::Present,
        "a place a carry would destroy"
    );
}

/// A generation the card hands over whole, that is not a valid record, is
/// no place to return to. It reads as absent so a carry may clear it, which
/// is what lets a destination whose own carry tore half way be carried to
/// again. Only a card that would not answer is kept apart from absence.
#[test]
fn a_generation_that_reads_but_does_not_decode_is_no_place() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let (key, book_root) = moved_owner("Dune.epub", 4096);
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root: book_root,
        locator: "Dune.epub",
    };
    files::write_position_file(&root, &owner, 12, 340).expect("a place to keep");
    assert_eq!(
        files::book_dir_position_presence(&root, key.as_str()),
        files::PositionPresence::Present,
    );

    // Rewrite the generation at its own length, so it is whole and wrong
    // rather than short. A write fault leaves the short kind; this is the
    // kind a write fault cannot make.
    {
        let mut book = root.open_dir("READER").expect("reader dir");
        book.change_dir("CACHE2").expect("cache dir");
        book.change_dir(key.as_str()).expect("book dir");
        let len = book
            .open_file_in_dir("POSA.BIN", embedded_sdmmc::Mode::ReadOnly)
            .expect("the generation just written")
            .length() as usize;
        let file = book
            .open_file_in_dir("POSA.BIN", embedded_sdmmc::Mode::ReadWriteCreateOrTruncate)
            .expect("rewrite it");
        file.write(&vec![0xAA; len])
            .expect("same length, no record");
    }

    assert_eq!(
        files::book_dir_position_presence(&root, key.as_str()),
        files::PositionPresence::Absent,
        "whole, and not a record anyone can return to",
    );
}

/// The two-generation writer overwrites its record in place once the file is
/// the right length, so the A/B alternation has to keep working over a file
/// whose clusters are no longer freed and reallocated between writes.
///
/// Ten saves, each read back: any generation the alternation got wrong, or
/// any stale byte an in-place write failed to cover, shows up as an older
/// position surviving a newer one.
#[test]
fn saving_a_position_over_and_over_keeps_returning_the_newest() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let (key, book_root) = moved_owner("Dune.epub", 4096);
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root: book_root,
        locator: "Dune.epub",
    };

    for step in 0..10u32 {
        let chapter = (step + 1) as u16;
        let page = 100 + step;
        files::write_position_file(&root, &owner, chapter, page).expect("save");
        assert_eq!(
            files::read_position_file(&root, &owner),
            Some((chapter, page)),
            "save {step} must be the one that reads back",
        );
    }
}

/// The A/B pair exists so a write that dies part way leaves the reader's
/// place somewhere. Overwriting in place changes what a dead write leaves
/// behind, from a truncated file to a mix of old and new bytes, so the
/// guarantee has to be re-proved against that shape: every write in the save
/// is failed in turn, and the answer must be a position, the old one or the
/// new one, and not an absence.
#[test]
fn a_save_that_dies_part_way_still_leaves_a_position_to_return_to() {
    let mut faulted = 0usize;
    for probe in 0..24 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);

        let (key, book_root) = moved_owner("Dune.epub", 4096);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: book_root,
            locator: "Dune.epub",
        };
        // Two saves first, so both generations hold a record and the next
        // one takes the in-place path rather than creating a file.
        files::write_position_file(&root, &owner, 12, 340).expect("seed A");
        files::write_position_file(&root, &owner, 13, 341).expect("seed B");

        disk.fault.fail_write_in.set(Some(probe));
        let saved = files::write_position_file(&root, &owner, 99, 900);
        disk.fault.fail_write_in.set(None);
        if saved.is_err() {
            faulted += 1;
        }

        match files::read_position_file(&root, &owner) {
            Some((99, 900)) => {}
            Some((13, 341)) => {}
            other => panic!(
                "probe {probe}: a save that died left {other:?}, \
                 neither the place it was saving nor the one before it",
            ),
        }
    }
    assert!(faulted > 0, "at least one probe has to have failed a write");
}

/// The mixture an interrupted overwrite leaves, which a clean write fault
/// cannot produce.
///
/// Writing a record over the bytes of the one before it means a dead write
/// leaves a sector that is part old and part new, and the reader has to
/// refuse it: the checksum covers the whole body, so a half-covered record
/// fails it, and the other generation is still whole. Every cut point across
/// the record is tried, and the answer is read through a freshly mounted
/// volume so nothing survives in a cache that a power cut would have taken.
#[test]
fn a_half_written_record_is_refused_and_the_other_generation_answers() {
    let record_len = 6 + proto::durable::DURABLE_OVERHEAD;
    let mut torn = 0usize;
    for cut in 1..record_len {
        let disk = new_card();
        let (key, book_root) = moved_owner("Dune.epub", 4096);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: book_root,
            locator: "Dune.epub",
        };
        {
            let mgr = open_mgr(&disk);
            let root = open_root(&mgr);
            // Both generations whole, so the save under test overwrites.
            files::write_position_file(&root, &owner, 12, 340).expect("seed A");
            files::write_position_file(&root, &owner, 13, 341).expect("seed B");

            disk.fault.tear_write_after.set(Some(cut));
            let saved = files::write_position_file(&root, &owner, 99, 900);
            disk.fault.tear_write_after.set(None);
            if saved.is_err() {
                torn += 1;
            }
        }

        // A fresh mount, the way a reboot would see the card.
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        match files::read_position_file(&root, &owner) {
            Some((99, 900)) => {}
            Some((13, 341)) => {}
            other => panic!(
                "cut {cut}: a half-written record left {other:?}, neither the \
                 place being saved nor the one before it",
            ),
        }
    }
    assert!(
        torn > 0,
        "at least one cut has to have interrupted a record write",
    );
}

/// A record whose length changed between firmware versions cannot be written
/// over in place: the shorter record would leave the old tail behind and the
/// reader requires an exact length. The writer truncates in that case, and
/// the proof is that the file reads back as the position just written.
#[test]
fn a_file_left_at_the_wrong_length_is_rewritten_rather_than_overwritten() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let (key, book_root) = moved_owner("Dune.epub", 4096);
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root: book_root,
        locator: "Dune.epub",
    };
    files::write_position_file(&root, &owner, 12, 340).expect("a place to keep");

    // Leave both generations longer than a record, the shape a payload that
    // grew would leave behind.
    {
        let mut book = root.open_dir("READER").expect("reader dir");
        book.change_dir("CACHE2").expect("cache dir");
        book.change_dir(key.as_str()).expect("book dir");
        for name in ["POSA.BIN", "POSB.BIN"] {
            let file = book
                .open_file_in_dir(name, embedded_sdmmc::Mode::ReadWriteCreateOrTruncate)
                .expect("rewrite it");
            file.write(&[0x5A; 96]).expect("a longer file");
        }
    }
    assert_eq!(
        files::read_position_file(&root, &owner),
        None,
        "neither generation is a record the reader accepts",
    );

    files::write_position_file(&root, &owner, 21, 9).expect("save over the wrong length");
    assert_eq!(
        files::read_position_file(&root, &owner),
        Some((21, 9)),
        "the writer truncated rather than leaving a tail behind",
    );
}

/// The answer that matters is the one given about a place that is really
/// there. Reconciliation reads "no position" as permission to write, and
/// writing adopts the directory, which deletes what was in it. So a card
/// that stumbles while being asked has to say so: a position that exists is
/// allowed to read as Present or as Unreadable, and not as Absent.
///
/// Read faults rather than write faults, because the destructive path here
/// opens with a read. Nothing is written in this test at all.
#[test]
fn a_read_fault_cannot_report_a_position_that_exists_as_absent() {
    let mut stumbled = 0;
    for probe in 0..24 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);

        let (key, book_root) = moved_owner("Dune.epub", 4096);
        let owner = proto::cache::CacheOwner {
            key: key.as_str(),
            root: book_root,
            locator: "Dune.epub",
        };
        files::write_position_file(&root, &owner, 12, 340).expect("a place to keep");

        disk.fault.fail_read_in.set(Some(probe));
        let seen = files::book_dir_position_presence(&root, key.as_str());
        disk.fault.fail_read_in.set(None);

        assert_ne!(
            seen,
            files::PositionPresence::Absent,
            "probe {probe}: a place that is on the card read as no place at all",
        );
        if seen == files::PositionPresence::Unreadable {
            stumbled += 1;
        }
    }
    assert!(
        stumbled > 0,
        "no probe made the card stumble, so this proves nothing",
    );
}

/// A carry that does not land has to leave the retry possible, and the
/// destination is where that can quietly stop being true. The claim is
/// written before the position, so an interruption in between leaves a
/// claimed directory holding nothing. Reconciliation used to read any claim
/// as somebody's place and skip the row, which made a torn carry lock out
/// the only path that could finish it, on a card where the reader's place
/// is the one thing that cannot be rebuilt.
///
/// So every landing converges: the destination holds exactly the carried
/// place, or it holds none and is open to being carried to again.
#[test]
fn an_interrupted_carry_leaves_its_destination_open_to_the_retry() {
    let mut trap = 0;
    for probe in 0..40 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);

        let (from_key, book_root) = moved_owner("Dune.epub", 4096);
        let (to_key, _) = moved_owner("Fiction/Dune.epub", 4096);
        let from = proto::cache::CacheOwner {
            key: from_key.as_str(),
            root: book_root,
            locator: "Dune.epub",
        };
        let to = proto::cache::CacheOwner {
            key: to_key.as_str(),
            root: book_root,
            locator: "Fiction/Dune.epub",
        };
        files::write_position_file(&root, &from, 12, 340).expect("seed");

        disk.fault.fail_write_in.set(Some(probe));
        let carried = files::carry_position(&root, &from, &to, hashed(b"the book"), Some(9));
        disk.fault.fail_write_in.set(None);

        let landed = files::read_position_file(&root, &to);
        let occupied = files::book_dir_position_presence(&root, to_key.as_str())
            != files::PositionPresence::Absent;
        assert!(
            landed == Some((12, 340)) || !occupied,
            "probe {probe}: destination neither carried nor open to a retry",
        );

        // The state the skip-any-claim rule used to strand: claimed, and
        // empty of any place to keep.
        if carried != Ok(true)
            && !occupied
            && matches!(
                files::read_book_dir_claimant(&root, to_key.as_str()),
                files::DirClaimant::Claimed { .. }
            )
        {
            trap += 1;
        }
    }
    assert!(
        trap > 0,
        "no probe produced a claimed destination with no position, so this proves nothing",
    );
}

/// Under a fault anywhere in the carry, reporting success has to mean the
/// position really is readable at the new key. Reporting failure is always
/// safe: nothing here deletes the old copy, so the place is still where it
/// was and the next scan can try again.
#[test]
fn a_carry_that_reports_success_really_carried() {
    for probe in 0..40 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);

        let (from_key, book_root) = moved_owner("Dune.epub", 4096);
        let (to_key, _) = moved_owner("Fiction/Dune.epub", 4096);
        let from = proto::cache::CacheOwner {
            key: from_key.as_str(),
            root: book_root,
            locator: "Dune.epub",
        };
        let to = proto::cache::CacheOwner {
            key: to_key.as_str(),
            root: book_root,
            locator: "Fiction/Dune.epub",
        };
        files::write_position_file(&root, &from, 12, 340).expect("seed");

        disk.fault.fail_write_in.set(Some(probe));
        let carried = files::carry_position(&root, &from, &to, hashed(b"the book"), Some(9));
        disk.fault.fail_write_in.set(None);

        if carried == Ok(true) {
            assert_eq!(
                files::read_position_file(&root, &to),
                Some((12, 340)),
                "probe {probe}: reported a carry that did not land",
            );
        }
        assert_eq!(
            files::read_position_file(&root, &from),
            Some((12, 340)),
            "probe {probe}: the carry is not allowed to be destructive",
        );
    }
}

/// Two locators of one size whose cache keys agree, found by searching
/// rather than made up: the key is 28 bits of a hash of the place, so a
/// pair turns up among a few tens of thousands of names.
fn colliding_locators(size: u32) -> (std::string::String, std::string::String) {
    use std::collections::HashMap;
    let mut seen: HashMap<std::string::String, std::string::String> = HashMap::new();
    for n in 0..400_000u32 {
        let locator = std::format!("Book{n:06}.epub");
        let key = moved_owner(&locator, size).0;
        if let Some(first) = seen.insert(key, locator.clone()) {
            return (first, locator);
        }
    }
    panic!("no pair of locators shared a cache key");
}

/// A move whose two places share a cache directory is declined rather than
/// carried.
///
/// Carrying it would mean re-attributing that one directory to the new
/// locator, and the claim on it is where a book nobody uploaded records
/// what its bytes were. This runs before the ledger has written the move
/// down, on purpose, so that a reset retries it. Rewriting the claim first
/// would leave a ledger naming the old place and a claim naming the new
/// one, and the retry would find no evidence and mint the copy afresh. The
/// reading place is lost instead, which the bridge already allows for.
#[test]
fn a_move_that_shares_a_cache_directory_leaves_the_evidence_alone() {
    let size = 3_000u32;
    let (was_locator, now_locator) = colliding_locators(size);
    let (key, root_kind) = moved_owner(&was_locator, size);
    assert_eq!(
        key,
        moved_owner(&now_locator, size).0,
        "the search found a pair that share a directory"
    );

    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let was = proto::cache::CacheOwner {
        key: key.as_str(),
        root: root_kind,
        locator: was_locator.as_str(),
    };
    let now = proto::cache::CacheOwner {
        key: key.as_str(),
        root: root_kind,
        locator: now_locator.as_str(),
    };

    let digest = hashed(b"what this copy is");
    files::record_cache_evidence(&root, &was, None, Some(digest)).expect("record");
    files::write_position_file(&root, &was, 4, 40).expect("position");

    assert_eq!(
        files::carry_for_move(&root, &was, &now, digest, (1, size), (2, size)).place,
        Ok(false),
        "nothing is carried where one directory serves both places"
    );

    match files::read_book_dir_claimant(&root, was.key) {
        files::DirClaimant::Claimed {
            locator, evidence, ..
        } => {
            assert_eq!(
                locator.as_str(),
                was_locator.as_str(),
                "the claim still names the copy the ledger names"
            );
            assert_eq!(
                evidence.digest,
                Some(CachedSourceDigest::new(digest)),
                "and still says what its bytes were, for the scan that retries"
            );
        }
        other => panic!("the claim is where it was: {other:?}"),
    }
}

/// Regression: when Book A is loaded and Book B is staged as active (e.g. while
/// preparing to open B), closing out departing Book A persists A's position under A's
/// key/owner, writes A's anchor under A's copy ID, and does not alter B's position or place.
#[test]
fn departing_book_close_out_when_another_book_is_staged() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id_a = proto::identity::BookId::from_bytes([0x0A; 16]).expect("an id");
    let id_b = proto::identity::BookId::from_bytes([0x0B; 16]).expect("an id");
    let identity_a = (0xAAAA_1111, 4_000);
    let identity_b = (0xBBBB_2222, 5_000);
    let path_a = "Fiction/BookA.epub";
    let path_b = "Fiction/BookB.epub";
    let key_a = proto::cache::cache_key_from(identity_a.0);
    let key_b = proto::cache::cache_key_from(identity_b.0);
    let owner_a = proto::cache::CacheOwner {
        key: key_a.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: path_a,
    };
    let owner_b = proto::cache::CacheOwner {
        key: key_b.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: path_b,
    };

    // Claim directories on the card for both books
    files::record_cache_evidence(&root, &owner_a, None, Some(hashed(b"book A content")))
        .expect("record a");
    files::record_cache_evidence(&root, &owner_b, None, Some(hashed(b"book B content")))
        .expect("record b");

    let mut store = Box::new(ReaderStore::new());

    // 1. Stage and finish loading Book A at row 4
    store.set_active_entry(
        4,
        path_a,
        Some(proto::library_path::BookRoot::Library),
        path_a,
        identity_a.1,
        identity_a.0,
        None,
        Some(id_a),
    );
    store.set_test_page_anchor(0, 1, 128);
    store.current_section_start_page = 0;
    store.finish_book_load(4, 1, BookLoadStatus::Ready);

    // 2. Stage Book B at row 5 (as happens during pre-open render)
    store.set_active_entry(
        5,
        path_b,
        Some(proto::library_path::BookRoot::Library),
        path_b,
        identity_b.1,
        identity_b.0,
        None,
        Some(id_b),
    );

    // 3. Book A is NOT resident in the catalog window
    store.clear_folder_page();

    // 4. Construct departing record for A
    let departing_record = proto::nvm::AppStateRecord {
        book_id: app_core::ReaderSource::sd(4).book_id(),
        chapter: 2,
        screen: 0,
        shell_orientation: 0,
        reading_orientation: 0,
        refresh_policy: 0,
        font_size: 0,
        line_spacing: 0,
        font_weight: 0,
        font_family: 0,
        front_buttons: 0,
        alignment: 0,
        source_hash: identity_a.0,
        source_size: identity_a.1,
        legacy_source_identity: false,
        font_pack: 0,
    };

    // 5. Close out departing Book A
    files::close_out_loaded_book(&root, &store, departing_record, true)
        .expect("close out departing book succeeds");

    // 6. Assertions:
    // A's position is written under owner_a (chapter 2, screen 0)
    assert_eq!(
        files::read_position_file(&root, &owner_a),
        Some((2, 0)),
        "Book A's position file must be stored under Book A's owner"
    );
    // A's place is written under id_a with anchor (1, 128)
    match files::read_place(&root, id_a) {
        files::PlaceRead::Found(place) => {
            assert_eq!(place.anchor, proto::anchor::ContentAnchor::at(1, 128));
        }
        _ => panic!("expected Book A place to be found"),
    }

    // B is completely untouched
    assert_eq!(
        files::read_position_file(&root, &owner_b),
        None,
        "Book B's position file must not be created or touched"
    );
    assert!(
        matches!(files::read_place(&root, id_b), files::PlaceRead::Absent),
        "Book B's place file must not be created or touched"
    );
}

/// A close-out with no anchor for its page removes the older place only once
/// the page-keyed position holds the page. A foreign claim refuses that
/// position, so the place stays: an older page beats the start of the book.
#[test]
fn a_close_out_with_no_anchor_keeps_the_place_when_the_position_is_refused() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id = proto::identity::BookId::from_bytes([0x0A; 16]).expect("an id");
    let identity = (0xAAAA_1111, 4_000);
    let path = "Fiction/BookA.epub";
    let key = proto::cache::cache_key_from(identity.0);
    let stranger = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: "Fiction/Twin.epub",
    };
    files::record_cache_evidence(&root, &stranger, None, None).expect("the twin claims the key");
    let older = proto::anchor::ContentAnchor::at(1, 128);
    files::write_place(&root, id, older, files::place_source_for(identity.1), None)
        .expect("an older place");

    let mut store = Box::new(ReaderStore::new());
    store.set_active_entry(
        4,
        path,
        Some(proto::library_path::BookRoot::Library),
        path,
        identity.1,
        identity.0,
        None,
        Some(id),
    );
    store.finish_book_load(4, 1, BookLoadStatus::Ready);
    assert_eq!(
        store.anchor_for_global_page(5),
        None,
        "no pages are resident"
    );

    let record = proto::nvm::AppStateRecord {
        book_id: app_core::ReaderSource::sd(4).book_id(),
        chapter: 1,
        screen: 5,
        shell_orientation: 0,
        reading_orientation: 0,
        refresh_policy: 0,
        font_size: 0,
        line_spacing: 0,
        font_weight: 0,
        font_family: 0,
        front_buttons: 0,
        alignment: 0,
        source_hash: identity.0,
        source_size: identity.1,
        legacy_source_identity: false,
        font_pack: 0,
    };
    files::close_out_loaded_book(&root, &store, record, true)
        .expect("a foreign claim is not a fault");
    match files::read_place(&root, id) {
        files::PlaceRead::Found(place) => assert_eq!(place.anchor, older),
        _ => panic!("the place stays while no position holds the page"),
    }
}

/// A close-out with no anchor removes the place older side first, so a cut
/// between the removals leaves the newer place. A refused read must not decide
/// which side is older: against every read refused and every power cut, what
/// survives is the newer place or none.
#[test]
fn a_refused_read_cannot_leave_the_older_place_behind_a_removal() {
    let id = proto::identity::BookId::from_bytes([0x0A; 16]).expect("an id");
    let identity = (0xAAAA_1111, 4_000);
    let path = "Fiction/BookA.epub";
    let key = proto::cache::cache_key_from(identity.0);
    let owner = proto::cache::CacheOwner {
        key: key.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: path,
    };
    let older = proto::anchor::ContentAnchor::at(1, 128);
    let newer = proto::anchor::ContentAnchor::at(1, 4_096);
    let disk = new_card();
    {
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        files::record_cache_evidence(&root, &owner, None, None).expect("the book claims its key");
        let source = files::place_source_for(identity.1);
        files::write_place(&root, id, older, source, None).expect("the older place");
        files::write_place(&root, id, newer, source, None).expect("the newer place");
    }
    let image = disk.data.borrow().clone();

    let mut store = Box::new(ReaderStore::new());
    store.set_active_entry(
        4,
        path,
        Some(proto::library_path::BookRoot::Library),
        path,
        identity.1,
        identity.0,
        None,
        Some(id),
    );
    store.finish_book_load(4, 1, BookLoadStatus::Ready);
    assert_eq!(
        store.anchor_for_global_page(5),
        None,
        "no pages are resident"
    );
    let record = proto::nvm::AppStateRecord {
        book_id: app_core::ReaderSource::sd(4).book_id(),
        chapter: 1,
        screen: 5,
        shell_orientation: 0,
        reading_orientation: 0,
        refresh_policy: 0,
        font_size: 0,
        line_spacing: 0,
        font_weight: 0,
        font_family: 0,
        front_buttons: 0,
        alignment: 0,
        source_hash: identity.0,
        source_size: identity.1,
        legacy_source_identity: false,
        font_pack: 0,
    };
    let stored = || {
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        match files::read_place(&root, id) {
            files::PlaceRead::Found(place) => Some(place.anchor),
            files::PlaceRead::Absent => None,
            files::PlaceRead::Fault => panic!("a card with nothing armed refused a read"),
        }
    };

    // A clean close-out, to size the sweep.
    let (reads, writes) = {
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        let (reads, writes) = (disk.reads.get(), disk.writes.get());
        files::close_out_loaded_book(&root, &store, record, true).expect("a clean close-out");
        (disk.reads.get() - reads, disk.writes.get() - writes)
    };
    assert_eq!(stored(), None, "with no anchor the place goes");

    let mut refused = 0usize;
    for probe in (0..reads).map(Some).chain([None]) {
        for cut in 0..=writes {
            disk.data.borrow_mut().copy_from_slice(&image);
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                disk.fault.fail_read_in.set(probe);
                disk.fault
                    .fail_writes_from
                    .set(Some(disk.writes.get() + cut));
                if files::close_out_loaded_book(&root, &store, record, true).is_err() {
                    refused += 1;
                }
                disk.fault.fail_read_in.set(None);
                disk.fault.fail_writes_from.set(None);
            }
            let survivor = stored();
            assert!(
                survivor.is_none() || survivor == Some(newer),
                "read {probe:?}, cut {cut}: the older place outlived the newer one",
            );
        }
    }
    assert!(refused > 0, "no fault reached the close-out");
}

/// Regression: when Book A was loaded, catalog is rebuilt/rescanned, row 4 is now Book B,
/// and Book B is staged as active, closing out departing Book A persists A's position
/// and place under A without being corrupted by the new occupant of row 4.
#[test]
fn departing_book_close_out_after_catalog_rebuild_with_staged_book() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id_a = proto::identity::BookId::from_bytes([0x0A; 16]).expect("an id");
    let id_b = proto::identity::BookId::from_bytes([0x0B; 16]).expect("an id");
    let identity_a = (0xAAAA_1111, 4_000);
    let identity_b = (0xBBBB_2222, 5_000);
    let path_a = "Fiction/BookA.epub";
    let path_b = "Fiction/BookB.epub";
    let key_a = proto::cache::cache_key_from(identity_a.0);
    let key_b = proto::cache::cache_key_from(identity_b.0);
    let owner_a = proto::cache::CacheOwner {
        key: key_a.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: path_a,
    };
    let owner_b = proto::cache::CacheOwner {
        key: key_b.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: path_b,
    };

    // Claim directories on the card for both books
    files::record_cache_evidence(&root, &owner_a, None, Some(hashed(b"book A content")))
        .expect("record a");
    files::record_cache_evidence(&root, &owner_b, None, Some(hashed(b"book B content")))
        .expect("record b");

    let mut store = Box::new(ReaderStore::new());

    // 1. Stage and finish loading Book A at row 4
    store.set_active_entry(
        4,
        path_a,
        Some(proto::library_path::BookRoot::Library),
        path_a,
        identity_a.1,
        identity_a.0,
        None,
        Some(id_a),
    );
    store.set_test_page_anchor(0, 1, 256);
    store.current_section_start_page = 0;
    store.finish_book_load(4, 1, BookLoadStatus::Ready);

    // 2. Catalog rescan/rebuild occurs: active_index is cleared, catalog window is wiped
    store.clear_catalog();

    // 3. In the rebuilt catalog, row 4 now belongs to Book B! Stage Book B at row 4:
    store.set_active_entry(
        4,
        path_b,
        Some(proto::library_path::BookRoot::Library),
        path_b,
        identity_b.1,
        identity_b.0,
        None,
        Some(id_b),
    );

    // 4. Construct departing record for A
    let departing_record = proto::nvm::AppStateRecord {
        book_id: app_core::ReaderSource::sd(4).book_id(),
        chapter: 3,
        screen: 0,
        shell_orientation: 0,
        reading_orientation: 0,
        refresh_policy: 0,
        font_size: 0,
        line_spacing: 0,
        font_weight: 0,
        font_family: 0,
        front_buttons: 0,
        alignment: 0,
        source_hash: identity_a.0,
        source_size: identity_a.1,
        legacy_source_identity: false,
        font_pack: 0,
    };

    // 5. Close out departing Book A
    files::close_out_loaded_book(&root, &store, departing_record, true)
        .expect("close out departing book succeeds");

    // 6. Assertions:
    assert_eq!(
        files::read_position_file(&root, &owner_a),
        Some((3, 0)),
        "Book A's position file must be stored under Book A's owner"
    );
    match files::read_place(&root, id_a) {
        files::PlaceRead::Found(place) => {
            assert_eq!(place.anchor, proto::anchor::ContentAnchor::at(1, 256));
        }
        _ => panic!("expected Book A place to be found"),
    }

    // Book B must not be altered
    assert_eq!(
        files::read_position_file(&root, &owner_b),
        None,
        "Book B's position file must not be created or touched"
    );
    assert!(
        matches!(files::read_place(&root, id_b), files::PlaceRead::Absent),
        "Book B's place file must not be created or touched"
    );
}

/// Regression: after a rebuild the departing record, identified by the store
/// as the firmware does, names the loaded book A whether its old row 4 is
/// unread or now holds C, and the close-out writes only A.
#[test]
fn departing_record_after_rebuild_names_the_loaded_book_not_its_old_row() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id_a = proto::identity::BookId::from_bytes([0x0A; 16]).expect("an id");
    let id_b = proto::identity::BookId::from_bytes([0x0B; 16]).expect("an id");
    let id_c = proto::identity::BookId::from_bytes([0x0C; 16]).expect("an id");
    let identity_a = (0xAAAA_1111, 4_000);
    let identity_b = (0xBBBB_2222, 5_000);
    let identity_c = (0xCCCC_3333, 6_000);
    let path_a = "Fiction/BookA.epub";
    let path_b = "Fiction/BookB.epub";
    let path_c = "Fiction/BookC.epub";
    let key_a = proto::cache::cache_key_from(identity_a.0);
    let key_b = proto::cache::cache_key_from(identity_b.0);
    let key_c = proto::cache::cache_key_from(identity_c.0);
    let owner = |key, locator| proto::cache::CacheOwner {
        key,
        root: proto::library_path::BookRoot::Library,
        locator,
    };
    let owner_a = owner(key_a.as_str(), path_a);
    let owner_b = owner(key_b.as_str(), path_b);
    let owner_c = owner(key_c.as_str(), path_c);
    for (o, content) in [
        (&owner_a, &b"book A content"[..]),
        (&owner_b, &b"book B content"[..]),
        (&owner_c, &b"book C content"[..]),
    ] {
        files::record_cache_evidence(&root, o, None, Some(hashed(content))).expect("claim");
    }

    let mut store = Box::new(ReaderStore::new());
    store.set_active_entry(
        4,
        path_a,
        Some(proto::library_path::BookRoot::Library),
        path_a,
        identity_a.1,
        identity_a.0,
        None,
        Some(id_a),
    );
    store.set_test_page_anchor(0, 1, 512);
    store.current_section_start_page = 0;
    store.finish_book_load(4, 1, BookLoadStatus::Ready);

    store.clear_catalog();
    store.set_active_entry(
        5,
        path_b,
        Some(proto::library_path::BookRoot::Library),
        path_b,
        identity_b.1,
        identity_b.0,
        None,
        Some(id_b),
    );
    let book_id_a = app_core::ReaderSource::sd(4).book_id();
    assert_eq!(
        store.persisted_identity(book_id_a),
        identity_a,
        "old row not resident: the departing record still names A, not (0, 0)"
    );

    store.begin_window(4);
    store.push_window_entry(path_c, identity_c.1, identity_c.0, None);
    assert_eq!(store.current_catalog_identity(book_id_a), identity_c);
    let (source_hash, source_size) = store.persisted_identity(book_id_a);
    assert_eq!(
        (source_hash, source_size),
        identity_a,
        "old row now holds C: the departing record still names A"
    );

    let departing_record = proto::nvm::AppStateRecord {
        book_id: book_id_a,
        chapter: 4,
        screen: 0,
        shell_orientation: 0,
        reading_orientation: 0,
        refresh_policy: 0,
        font_size: 0,
        line_spacing: 0,
        font_weight: 0,
        font_family: 0,
        front_buttons: 0,
        alignment: 0,
        source_hash,
        source_size,
        legacy_source_identity: false,
        font_pack: 0,
    };
    files::close_out_loaded_book(&root, &store, departing_record, true)
        .expect("close out departing book succeeds");

    assert_eq!(files::read_position_file(&root, &owner_a), Some((4, 0)));
    match files::read_place(&root, id_a) {
        files::PlaceRead::Found(place) => {
            assert_eq!(place.anchor, proto::anchor::ContentAnchor::at(1, 512));
        }
        _ => panic!("expected Book A place to be found"),
    }
    for (o, id) in [(&owner_b, id_b), (&owner_c, id_c)] {
        assert_eq!(files::read_position_file(&root, o), None);
        assert!(matches!(
            files::read_place(&root, id),
            files::PlaceRead::Absent
        ));
    }
}

/// A failed open leaves no loaded book, so there is nothing to close out: the
/// close-out refuses rather than writing under the book that failed.
#[test]
fn close_out_refuses_after_a_failed_load() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let identity_b = (0xBBBB_2222, 5_000);
    let path_b = "Fiction/BookB.epub";
    let key_b = proto::cache::cache_key_from(identity_b.0);
    let owner_b = proto::cache::CacheOwner {
        key: key_b.as_str(),
        root: proto::library_path::BookRoot::Library,
        locator: path_b,
    };
    files::record_cache_evidence(&root, &owner_b, None, Some(hashed(b"book B content")))
        .expect("claim");

    let mut store = Box::new(ReaderStore::new());
    store.set_active_entry(
        5,
        path_b,
        Some(proto::library_path::BookRoot::Library),
        path_b,
        identity_b.1,
        identity_b.0,
        None,
        None,
    );
    store.begin_book_load();
    store.finish_book_load(5, 0, BookLoadStatus::Error);

    let record = proto::nvm::AppStateRecord {
        book_id: app_core::ReaderSource::sd(5).book_id(),
        chapter: 2,
        screen: 0,
        shell_orientation: 0,
        reading_orientation: 0,
        refresh_policy: 0,
        font_size: 0,
        line_spacing: 0,
        font_weight: 0,
        font_family: 0,
        front_buttons: 0,
        alignment: 0,
        source_hash: identity_b.0,
        source_size: identity_b.1,
        legacy_source_identity: false,
        font_pack: 0,
    };
    assert!(files::close_out_loaded_book(&root, &store, record, true).is_err());
    assert_eq!(files::read_position_file(&root, &owner_b), None);
}

/// Regression: two copies with identical bytes share a content identity and
/// keep separate places. With copy A loaded and copy B staged for its open,
/// B's place is read under B's copy id, not the loaded A's.
#[test]
fn opening_an_identical_second_copy_reads_its_own_place() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id_a = proto::identity::BookId::from_bytes([0x0A; 16]).expect("an id");
    let id_b = proto::identity::BookId::from_bytes([0x0B; 16]).expect("an id");
    let identity = (0xAAAA_1111, 4_000);
    let source = files::place_source_for(identity.1);
    let anchor_a = proto::anchor::ContentAnchor::at(1, 100);
    let anchor_b = proto::anchor::ContentAnchor::at(7, 900);
    files::write_place(&root, id_a, anchor_a, source, None).expect("place a");
    files::write_place(&root, id_b, anchor_b, source, None).expect("place b");

    let mut store = Box::new(ReaderStore::new());
    store.set_active_entry(
        4,
        "Fiction/Copy.epub",
        Some(proto::library_path::BookRoot::Library),
        "Fiction/Copy.epub",
        identity.1,
        identity.0,
        None,
        Some(id_a),
    );
    store.finish_book_load(4, 0, BookLoadStatus::Ready);
    store.set_active_entry(
        5,
        "Other/Copy.epub",
        Some(proto::library_path::BookRoot::Library),
        "Other/Copy.epub",
        identity.1,
        identity.0,
        None,
        Some(id_b),
    );

    let copy_id = store.staged_copy_id(5, identity);
    assert_eq!(copy_id, Some(id_b), "the target's own copy id");
    assert_eq!(
        store.staged_copy_id(4, identity),
        None,
        "row 4 is not staged"
    );
    match files::read_place(&root, copy_id.expect("an id")) {
        files::PlaceRead::Found(place) => assert_eq!(place.anchor, anchor_b),
        _ => panic!("expected copy B's place"),
    }
}

/// Regression: a rescan puts Book B at the row Book A was loaded under, and
/// picking that row carries A as departing under the same number. The store
/// still holds A there, the departing record names A, the close-out writes
/// only A, and B's open reads B's own copy.
#[test]
fn a_row_reused_by_a_rescan_closes_out_the_loaded_book_under_that_number() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);

    let id_a = proto::identity::BookId::from_bytes([0x0A; 16]).expect("an id");
    let id_b = proto::identity::BookId::from_bytes([0x0B; 16]).expect("an id");
    let identity_a = (0xAAAA_1111, 4_000);
    let identity_b = (0xBBBB_2222, 5_000);
    let path_a = "Fiction/BookA.epub";
    let path_b = "Fiction/BookB.epub";
    let key_a = proto::cache::cache_key_from(identity_a.0);
    let key_b = proto::cache::cache_key_from(identity_b.0);
    let owner = |key, locator| proto::cache::CacheOwner {
        key,
        root: proto::library_path::BookRoot::Library,
        locator,
    };
    let owner_a = owner(key_a.as_str(), path_a);
    let owner_b = owner(key_b.as_str(), path_b);
    files::record_cache_evidence(&root, &owner_a, None, Some(hashed(b"book A content")))
        .expect("claim a");
    files::record_cache_evidence(&root, &owner_b, None, Some(hashed(b"book B content")))
        .expect("claim b");

    let mut store = Box::new(ReaderStore::new());
    store.set_active_entry(
        4,
        path_a,
        Some(proto::library_path::BookRoot::Library),
        path_a,
        identity_a.1,
        identity_a.0,
        None,
        Some(id_a),
    );
    store.set_test_page_anchor(0, 2, 640);
    store.current_section_start_page = 0;
    store.finish_book_load(4, 2, BookLoadStatus::Ready);

    store.clear_catalog();
    // The Library cursor stages the new occupant of row 4.
    store.set_active_entry(
        4,
        path_b,
        Some(proto::library_path::BookRoot::Library),
        path_b,
        identity_b.1,
        identity_b.0,
        None,
        Some(id_b),
    );

    let number = app_core::ReaderSource::sd(4).book_id();
    assert!(store.holds_book(number), "A is still loaded under row 4");
    assert_eq!(store.current_catalog_identity(number), identity_b);
    let (source_hash, source_size) = store.persisted_identity(number);
    assert_eq!((source_hash, source_size), identity_a);

    let departing_record = proto::nvm::AppStateRecord {
        book_id: number,
        chapter: 2,
        screen: 0,
        shell_orientation: 0,
        reading_orientation: 0,
        refresh_policy: 0,
        font_size: 0,
        line_spacing: 0,
        font_weight: 0,
        font_family: 0,
        front_buttons: 0,
        alignment: 0,
        source_hash,
        source_size,
        legacy_source_identity: false,
        font_pack: 0,
    };
    files::close_out_loaded_book(&root, &store, departing_record, true)
        .expect("close out departing book succeeds");

    assert_eq!(files::read_position_file(&root, &owner_a), Some((2, 0)));
    match files::read_place(&root, id_a) {
        files::PlaceRead::Found(place) => {
            assert_eq!(place.anchor, proto::anchor::ContentAnchor::at(2, 640));
        }
        _ => panic!("expected Book A place to be found"),
    }
    assert_eq!(files::read_position_file(&root, &owner_b), None);
    assert!(matches!(
        files::read_place(&root, id_b),
        files::PlaceRead::Absent
    ));
    assert_eq!(store.staged_copy_id(4, identity_b), Some(id_b));
}

// ---------------------------------------------------------------------------
// Pagination follows a proven move
// ---------------------------------------------------------------------------

/// The book's place after a computer moved it: another key and locator, the
/// same bytes. The carry treats the key as opaque, so a fixed one is fine.
const NOW: proto::cache::CacheOwner<'static> = proto::cache::CacheOwner {
    key: "MOVEDTO1",
    root: proto::library_path::BookRoot::Library,
    locator: "Shelf/Test.epub",
};

/// A stranger who holds a key: same directory name, another book.
const STRANGER_AT_NOW: proto::cache::CacheOwner<'static> = proto::cache::CacheOwner {
    key: "MOVEDTO1",
    root: proto::library_path::BookRoot::Library,
    locator: "Other/Stranger.epub",
};

const STRANGER_AT_OLD: proto::cache::CacheOwner<'static> = proto::cache::CacheOwner {
    key: KEY,
    root: proto::library_path::BookRoot::Library,
    locator: "Other/Stranger.epub",
};

/// The identity a book at `owner`'s place loads under, as a scan's catalog row
/// carries it. The fixture writes headers under `IDENTITY`, the old place, and
/// the carry has to re-bind them to this.
fn identity_at(owner: &proto::cache::CacheOwner<'_>) -> (u32, u32) {
    (
        proto::cache::source_hash_at(owner.root, owner.locator, IDENTITY.1),
        IDENTITY.1,
    )
}

/// A published book under `OWNER`: three sections, an index and a picture
/// pack, so the carry moves exactly five entries. Returns the records and the
/// page total.
fn published_book(root: &Dir<'_>, store: &mut ReaderStore) -> (Vec<BookV2SectionRecord>, u32) {
    let records = build_book(root, store, 3);
    write_picture_pack(root);
    let pages = total_pages(&records);
    store.begin_book_load();
    let outcome =
        publish::publish_book_cache(root, &OWNER, IDENTITY, 0, store, &records, pages, false, 0);
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);
    (records, pages)
}

/// `READER/CACHE2/<key>`, claim unchecked: the tests ask about directories
/// whose claims they are in the middle of moving.
fn book_dir_by_key<'a>(root: &Dir<'a>, key: &str) -> Option<Dir<'a>> {
    let mut dir = root.open_dir(proto::cache::CACHE_ROOT_DIR).ok()?;
    dir.change_dir(proto::cache::CACHE_V2_DIR).ok()?;
    dir.change_dir(key).ok()?;
    Some(dir)
}

/// First cluster of a named file, or `None` for a name that is not there.
fn cluster_of(dir: &Dir<'_>, name: &str) -> Option<embedded_sdmmc::ClusterId> {
    dir.find_directory_entry(name)
        .ok()
        .map(|entry| entry.cluster)
}

/// Every data name a carry of a book of `sections` sections moves: the
/// sections, then the book-level files with the index last.
fn carried_names_for(sections: u16) -> Vec<(bool, String)> {
    let mut names: Vec<(bool, String)> = (0..sections).map(|n| (true, section_name(n))).collect();
    for name in [
        proto::cache::CACHE_CONTENT_FILE,
        proto::cache::CACHE_TOC_FILE,
        proto::image::pack::LANDSCAPE_PACK_FILE,
        proto::cache::CACHE_BOOK_FILE,
    ] {
        names.push((false, name.to_string()));
    }
    names
}

/// The first cluster of each carried name under `key`, `None` where the name
/// is absent, for the fixture's three sections.
fn carried_clusters(root: &Dir<'_>, key: &str) -> Vec<Option<embedded_sdmmc::ClusterId>> {
    carried_clusters_for(root, key, 3)
}

/// [`carried_clusters`] for a book of `sections` sections, in the order of
/// [`carried_names_for`]. Reads the directory rather than any header.
fn carried_clusters_for(
    root: &Dir<'_>,
    key: &str,
    sections: u16,
) -> Vec<Option<embedded_sdmmc::ClusterId>> {
    let Some(book) = book_dir_by_key(root, key) else {
        return vec![None; carried_names_for(sections).len()];
    };
    let sections_dir = book.open_dir(proto::cache::CACHE_SECTIONS_DIR).ok();
    carried_names_for(sections)
        .iter()
        .map(|(in_sections, name)| {
            if *in_sections {
                sections_dir.as_ref().and_then(|dir| cluster_of(dir, name))
            } else {
                cluster_of(&book, name)
            }
        })
        .collect()
}

/// Whether a chain's first cluster is still allocated. This catches a double
/// free, which file contents cannot show until something reuses the cluster.
fn chain_is_allocated(root: &Dir<'_>, cluster: embedded_sdmmc::ClusterId) -> bool {
    root.next_cluster_in_chain(cluster).is_ok()
}

/// Count the twins between `KEY` and `NOW.key`: chains with one name under each,
/// as a cut move leaves them.
fn twin_pairs(root: &Dir<'_>) -> usize {
    twin_pairs_between(root, KEY, NOW.key)
}

/// How many chains two keys name in common, whatever the names. After a
/// rebuild the same name may exist under both keys on separate chains, and that
/// is fine.
fn shared_chains(root: &Dir<'_>, a: &str, b: &str) -> usize {
    let left = carried_clusters(root, a);
    let right = carried_clusters(root, b);
    left.iter()
        .flatten()
        .filter(|cluster| right.iter().flatten().any(|other| other == *cluster))
        .count()
}

fn twin_pairs_between(root: &Dir<'_>, a: &str, b: &str) -> usize {
    twin_pairs_for(root, a, b, 3)
}

/// [`twin_pairs_between`] for a book of `sections` sections.
fn twin_pairs_for(root: &Dir<'_>, a: &str, b: &str, sections: u16) -> usize {
    let old = carried_clusters_for(root, a, sections);
    let new = carried_clusters_for(root, b, sections);
    let mut twins = 0;
    for ((in_old, in_new), (_, name)) in old.iter().zip(new.iter()).zip(carried_names_for(sections))
    {
        if let (Some(a), Some(b)) = (in_old, in_new) {
            assert_eq!(a, b, "{name} is in both directories on different chains");
            twins += 1;
        }
    }
    twins
}

/// Every name a directory lists, as a reader sees it, but `.` and `..`.
fn dir_names(dir: &Dir<'_>) -> Vec<String> {
    let mut names = Vec::new();
    dir.iterate_dir(|entry| {
        let name = entry.name.to_string();
        if name != "." && name != ".." {
            names.push(name);
        }
        core::ops::ControlFlow::Continue(())
    })
    .expect("list the directory");
    names
}

/// Every name listed under `key`: the book directory's and its `SECTIONS/`.
fn names_under(root: &Dir<'_>, key: &str) -> Vec<String> {
    let Some(book) = book_dir_by_key(root, key) else {
        return Vec::new();
    };
    let mut names = dir_names(&book);
    if let Ok(sections) = book.open_dir(proto::cache::CACHE_SECTIONS_DIR) {
        names.extend(dir_names(&sections));
    }
    names
}

/// `name` as a directory slot stores it: eight bytes of base, three of
/// extension, space padded.
fn raw_short_name(name: &str) -> [u8; 11] {
    let (base, ext) = name.split_once('.').unwrap_or((name, ""));
    let mut raw = [b' '; 11];
    raw[..base.len()].copy_from_slice(base.as_bytes());
    raw[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    raw
}

/// Every directory slot on the card under one of `names`, live or deleted,
/// as `(block, slot)`: the sectors and slots those entries were ever in.
fn slots_holding(disk: &SharedDisk, names: &[String]) -> Vec<(u32, usize)> {
    let raws: Vec<[u8; 11]> = names.iter().map(|n| raw_short_name(n)).collect();
    let data = disk.data.borrow();
    let (blocks, _) = data.as_chunks::<BLOCK_BYTES>();
    let mut found = Vec::new();
    for (block, bytes) in blocks.iter().enumerate() {
        let (slots, _) = bytes.as_chunks::<DIR_ENTRY_BYTES>();
        for (slot, entry) in slots.iter().enumerate() {
            if raws
                .iter()
                .any(|raw| entry[1..11] == raw[1..11] && (entry[0] == raw[0] || entry[0] == 0xE5))
            {
                found.push((block as u32, slot));
            }
        }
    }
    found
}

/// Whether the directory under `key` holds a marker of this kind: a
/// zero-length `<other key>.<ext>` file, found by listing.
fn marker_present(root: &Dir<'_>, key: &str, ext: &str) -> bool {
    let Some(dir) = book_dir_by_key(root, key) else {
        return false;
    };
    let mut present = false;
    dir.iterate_dir(|entry| {
        let name = entry.name.to_string();
        if !entry.attributes.is_directory() && name.ends_with(&format!(".{ext}")) {
            present = true;
            return core::ops::ControlFlow::Break(());
        }
        core::ops::ControlFlow::Continue(())
    })
    .expect("iterate");
    present
}

const FORWARD_MARKER: &str = "MVD";
const BACK_MARKER: &str = "LNK";

/// Arm the card for probe `probe` of an operation that starts after `base`
/// writes. `cut` is power loss from that write on; otherwise the card refuses
/// that one write and recovers.
fn arm_write_fault(disk: &SharedDisk, base: u32, probe: u32, cut: bool) {
    if cut {
        disk.fault.fail_writes_from.set(Some(base + probe));
    } else {
        disk.fault.fail_write_in.set(Some(probe));
    }
}

/// Whether the armed fault fired, and disarm.
fn write_fault_fired(disk: &SharedDisk, base: u32, probe: u32, cut: bool) -> bool {
    let fired = if cut {
        disk.writes.get() > base + probe
    } else {
        disk.fault.fail_write_in.get().is_none()
    };
    disk.fault.fail_writes_from.set(None);
    disk.fault.fail_write_in.set(None);
    fired
}

/// Assert the book loads under `owner`: the index has the published page total
/// and a page in the last section reads.
fn assert_loads_under(
    root: &Dir<'_>,
    owner: &proto::cache::CacheOwner<'_>,
    identity: (u32, u32),
    pages: u32,
    page: u32,
) {
    let mut store = new_store();
    assert_eq!(
        files::read_v2_book_total_pages(root, owner, identity, store.custom_font_identity()),
        pages,
        "the index under {} reports the published total",
        owner.key
    );
    assert_eq!(
        files::load_v2_book_index(root, owner, identity, &mut store),
        files::BookIndexLoadResult::Hit { unfinished: false },
        "the index under {} loads",
        owner.key
    );
    assert!(
        matches!(
            files::load_v2_section_by_global_page(root, owner, identity, page, &mut store),
            CacheLoadResult::Hit { .. }
        ),
        "page {page} under {} loads from its carried section",
        owner.key
    );
}

/// A clean carry moves every entry by directory entry, keeping its chain. The
/// book loads under the new key only, the departed claim is untouched, the
/// destination records the proving digest, and no marker remains.
#[test]
fn a_proven_move_carries_the_pagination_by_entry() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let (records, pages) = published_book(&root, &mut store);
    let last_page = records[2].start_page;

    let before = carried_clusters(&root, KEY);
    let present_before = before.iter().filter(|c| c.is_some()).count();
    assert_eq!(present_before, 5, "three sections, an index and a pack");
    let writes_before = disk.writes.get();
    let digest = hashed(b"the book");

    let carried = files::carry_pagination(&root, &OWNER, &NOW, digest, IDENTITY, identity_at(&NOW))
        .expect("the carry is not refused")
        .expect("there was something to carry");
    assert_eq!(
        carried,
        files::CarriedPagination {
            moved: 5,
            unlinked: 0,
            restamped: 4,
            reclaimed: 0
        },
        "every entry moved, none needed finishing"
    );

    // By entry: the same first clusters, now under the other key.
    let after = carried_clusters(&root, NOW.key);
    assert_eq!(after, before, "each file keeps the chain it had");
    assert!(
        carried_clusters(&root, KEY).iter().all(Option::is_none),
        "nothing carried is left under the old key"
    );
    // Directory writes only: two per move, the claim, two markers written and
    // removed, and directory growth.
    let writes = disk.writes.get() - writes_before;
    assert!(writes < 64, "a carry by entry took {writes} writes");

    assert_loads_under(&root, &NOW, identity_at(&NOW), pages, last_page);
    assert_ne!(
        identity_at(&NOW),
        IDENTITY,
        "the fixture has to change the identity for this to test anything"
    );
    assert_eq!(
        files::load_v2_book_index(&root, &NOW, IDENTITY, &mut new_store()),
        files::BookIndexLoadResult::Invalid,
        "under the old place's identity the carried index is refused: what a move without re-binding would meet"
    );
    assert_eq!(
        files::read_v2_book_total_pages(&root, &OWNER, IDENTITY, store.custom_font_identity()),
        0,
        "the old key has no index to answer with"
    );
    assert!(!sections_still_on_card(&root, 3));

    match files::read_book_dir_claimant(&root, KEY) {
        files::DirClaimant::Claimed {
            locator, released, ..
        } => {
            assert_eq!(
                locator.as_str(),
                OWNER.locator,
                "the departed claim still names its owner"
            );
            assert!(!released, "and is not released: that is the sweep's to do");
        }
        other => panic!("the departed claim is where it was: {other:?}"),
    }
    match files::read_book_dir_claimant(&root, NOW.key) {
        files::DirClaimant::Claimed {
            locator, evidence, ..
        } => {
            assert_eq!(locator.as_str(), NOW.locator);
            assert_eq!(
                evidence.digest,
                Some(CachedSourceDigest::new(digest)),
                "the destination records the bytes that proved the move"
            );
        }
        other => panic!("the destination is claimed: {other:?}"),
    }
    assert!(
        !marker_present(&root, KEY, FORWARD_MARKER),
        "a settled carry leaves no forward marker"
    );
    assert!(
        !marker_present(&root, NOW.key, BACK_MARKER),
        "nor a back marker"
    );
    assert_eq!(twin_pairs(&root), 0);
}

/// A carry of 147 sections, the count measured on the X3, walks each
/// directory a fixed number of times per batch of names rather than several
/// times per file. Prints the block counts the firmware reports.
#[test]
fn a_carry_of_many_sections_walks_per_batch_not_per_file() {
    const SECTIONS: usize = 147;
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let records = build_book(&root, &mut store, SECTIONS);
    write_picture_pack(&root);
    let pages = total_pages(&records);
    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root, &OWNER, IDENTITY, 0, &mut store, &records, pages, false, 0,
    );
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    let (reads, writes) = (disk.read_blocks.get(), disk.write_blocks.get());
    let carried = files::carry_pagination(
        &root,
        &OWNER,
        &NOW,
        hashed(b"the book"),
        IDENTITY,
        identity_at(&NOW),
    )
    .expect("the carry is not refused")
    .expect("there was something to carry");
    let rd_blocks = disk.read_blocks.get() - reads;
    let wr_blocks = disk.write_blocks.get() - writes;
    println!("carry of {SECTIONS} sections: rd_blocks={rd_blocks} wr_blocks={wr_blocks}");
    // One move at a time took 7,792 and 641; re-binding headers is most of
    // what is left.
    assert!(rd_blocks < 2_500, "the carry read {rd_blocks} blocks");
    assert!(wr_blocks < 450, "the carry wrote {wr_blocks} blocks");
    assert_eq!(
        carried.moved as usize,
        SECTIONS + 2,
        "the sections, index and pack"
    );
    assert_eq!(carried.restamped as usize, SECTIONS + 1);
    assert_loads_under(
        &root,
        &NOW,
        identity_at(&NOW),
        pages,
        records[SECTIONS - 1].start_page,
    );
}

/// Fail each carry write in turn, as a refused write and as power loss, then
/// remount and retry. The retry must finish: everything under the new key, no
/// shared chains, no markers, every chain allocated. No intermediate state may
/// show the index under the new key without all its sections.
#[test]
fn a_carry_cut_at_any_write_is_finished_by_the_retry() {
    for cut in [false, true] {
        let mut refusals = 0usize;
        let mut torn_states = 0usize;
        let mut probe = 0u32;
        loop {
            let disk = new_card();
            let pages;
            let last_page;
            let starts: Vec<u32>;
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                let mut store = new_store();
                let (records, total) = published_book(&root, &mut store);
                pages = total;
                last_page = records[2].start_page;
                starts = records.iter().map(|record| record.start_page).collect();

                let base = disk.writes.get();
                arm_write_fault(&disk, base, probe, cut);
                let first = files::carry_pagination(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                );
                let fired = write_fault_fired(&disk, base, probe, cut);
                if !fired {
                    assert!(
                        matches!(first, Ok(Some(_))),
                        "cut {cut} probe {probe}: fewer writes than the probe, so the carry finished"
                    );
                    break;
                }
                if first.is_err() {
                    refusals += 1;
                }
            }
            // The card as a reset leaves it: caches gone, only what landed.
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                torn_states += twin_pairs(&root);
                let new = carried_clusters(&root, NOW.key);
                if new[6].is_some() {
                    assert!(
                        new[..3].iter().all(Option::is_some),
                        "cut {cut} probe {probe}: the index is under the new key before every section"
                    );
                }
                // An index that reads under the new place requires every section to
                // read under it too.
                let mut probe_store = new_store();
                let index_reads_under_new =
                    files::load_v2_book_index(&root, &NOW, identity_at(&NOW), &mut probe_store)
                        == files::BookIndexLoadResult::Hit { unfinished: false };
                if index_reads_under_new {
                    for start in &starts {
                        assert!(
                            matches!(
                                files::load_v2_section_by_global_page(
                                    &root,
                                    &NOW,
                                    identity_at(&NOW),
                                    *start,
                                    &mut probe_store
                                ),
                                CacheLoadResult::Hit { .. }
                            ),
                            "cut {cut} probe {probe}: the index is bound to the new place before the section at page {start}"
                        );
                    }
                }

                files::carry_pagination(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                )
                .unwrap_or_else(|denied| {
                    panic!("cut {cut} probe {probe}: the retry was refused: {denied:?}")
                });
                let after = carried_clusters(&root, NOW.key);
                assert_eq!(
                    after.iter().filter(|c| c.is_some()).count(),
                    5,
                    "cut {cut} probe {probe}: the retry brought the whole set across"
                );
                assert!(
                    carried_clusters(&root, KEY).iter().all(Option::is_none),
                    "cut {cut} probe {probe}: the retry left nothing behind"
                );
                assert_eq!(twin_pairs(&root), 0, "cut {cut} probe {probe}");
                assert!(
                    !marker_present(&root, KEY, FORWARD_MARKER),
                    "cut {cut} probe {probe}: forward marker left"
                );
                assert!(
                    !marker_present(&root, NOW.key, BACK_MARKER),
                    "cut {cut} probe {probe}: back marker left"
                );
                for cluster in after.into_iter().flatten() {
                    assert!(
                        chain_is_allocated(&root, cluster),
                        "cut {cut} probe {probe}: a carried chain was freed"
                    );
                }
                assert_loads_under(&root, &NOW, identity_at(&NOW), pages, last_page);
            }
            probe += 1;
            assert!(
                probe < 200,
                "the carry made more writes than the sweep covers"
            );
        }
        assert!(
            refusals > 0,
            "cut {cut}: no write in the carry could be failed"
        );
        if cut {
            assert!(
                torn_states > 0,
                "no cut left a chain under two names, so the finishing path went untested"
            );
        }
    }
}

/// The same sweep through `carry_for_move` with a legacy position, so the
/// retry claims the destination for the position before the pagination runs.
/// That claim keeps the markers, or a cut re-binding is left unfinished.
#[test]
fn a_cut_move_with_a_legacy_position_is_finished_by_the_retry() {
    for cut in [false, true] {
        let mut probe = 0u32;
        loop {
            let disk = new_card();
            let pages;
            let last_page;
            let starts: Vec<u32>;
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                let mut store = new_store();
                let (records, total) = published_book(&root, &mut store);
                pages = total;
                last_page = records[2].start_page;
                starts = records.iter().map(|record| record.start_page).collect();
                files::write_position_file(&root, &OWNER, 4, 40).expect("position");

                let base = disk.writes.get();
                arm_write_fault(&disk, base, probe, cut);
                let first = files::carry_for_move(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                );
                if !write_fault_fired(&disk, base, probe, cut) {
                    assert_eq!(first.place, Ok(true), "cut {cut} probe {probe}");
                    assert!(
                        matches!(first.pagination, Ok(Some(_))),
                        "cut {cut} probe {probe}: fewer writes than the probe, so the carry finished"
                    );
                    break;
                }
            }
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                let retry = files::carry_for_move(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                );
                assert_eq!(retry.place, Ok(true), "cut {cut} probe {probe}");
                assert!(
                    retry.pagination.is_ok(),
                    "cut {cut} probe {probe}: the retry was refused: {:?}",
                    retry.pagination
                );
                assert_eq!(
                    files::read_position_file(&root, &NOW),
                    Some((4, 40)),
                    "cut {cut} probe {probe}"
                );
                assert_eq!(twin_pairs(&root), 0, "cut {cut} probe {probe}");
                assert!(
                    !marker_present(&root, NOW.key, BACK_MARKER),
                    "cut {cut} probe {probe}: back marker left"
                );
                assert_loads_under(&root, &NOW, identity_at(&NOW), pages, last_page);
                let mut probe_store = new_store();
                assert_eq!(
                    files::load_v2_book_index(&root, &NOW, identity_at(&NOW), &mut probe_store),
                    files::BookIndexLoadResult::Hit { unfinished: false },
                    "cut {cut} probe {probe}"
                );
                for start in &starts {
                    assert!(
                        matches!(
                            files::load_v2_section_by_global_page(
                                &root,
                                &NOW,
                                identity_at(&NOW),
                                *start,
                                &mut probe_store
                            ),
                            CacheLoadResult::Hit { .. }
                        ),
                        "cut {cut} probe {probe}: the section at page {start} reads under the new place"
                    );
                }
            }
            probe += 1;
            assert!(
                probe < 200,
                "the carry made more writes than the sweep covers"
            );
        }
    }
}

/// [`published_book`] with `sections` sections: a book whose section files
/// fill one listing batch and spill into a second directory block.
fn published_book_of(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    sections: usize,
) -> (Vec<BookV2SectionRecord>, u32) {
    let records = build_book(root, store, sections);
    write_picture_pack(root);
    let pages = total_pages(&records);
    store.begin_book_load();
    let outcome =
        publish::publish_book_cache(root, &OWNER, IDENTITY, 0, store, &records, pages, false, 0);
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);
    (records, pages)
}

/// Tear each write to the section directories inside its entries, then lose
/// every later write, as a card that took the front of a sector before power
/// went. The batched link packs sixteen entries into a sector, so a tear can
/// land whole earlier entries and part of the next. The fork writes each
/// such block twice, the entries first under a free mark and then the mark
/// lifted, so a remount lists a free slot or a whole entry: no name the
/// carry did not write, no name on another file's chain, and the retry
/// finishes. Cuts fall at a slot's first byte, inside the name, at the
/// attributes, the cluster and the size, for every slot a write changes.
///
/// `BOOK.BIN` moves alone through the single move, which writes its entry
/// the same two-pass way, so its slot is swept too: a tear there must not
/// show the index under the new key before every section. The markers and
/// the claim are file creates with one write per entry, as before this PR,
/// and the header tear above skips directory sectors; neither is swept here.
#[test]
fn a_carry_torn_inside_any_directory_entry_is_finished_by_the_retry() {
    // One listing batch, spanning two directory blocks on each side.
    const SECTIONS: usize = 16;
    const CUTS: [usize; 8] = [0, 1, 11, 12, 20, 26, 28, 31];
    let sections = SECTIONS as u16;
    let section_names: Vec<String> = (0..sections).map(section_name).collect();
    let index_name = vec![proto::cache::CACHE_BOOK_FILE.to_string()];

    // A clean carry, every write logged, says which writes fill the sectors
    // the section entries leave or land in, which touch the index's slot,
    // and what a directory may list along the way. A new directory's first
    // block, `.` and `..`, is the make_dir's single write, not the batch's.
    let mut allowed: Vec<String>;
    let targets: Vec<(u32, u16, bool)> = {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        let mut store = new_store();
        let _ = published_book_of(&root, &mut store, SECTIONS);
        allowed = names_under(&root, KEY);
        disk.log_writes.set(true);
        files::carry_pagination(
            &root,
            &OWNER,
            &NOW,
            hashed(b"the book"),
            IDENTITY,
            identity_at(&NOW),
        )
        .expect("the clean carry is not refused")
        .expect("there was something to carry");
        disk.log_writes.set(false);
        allowed.extend(names_under(&root, NOW.key));
        allowed.push(format!("{}.{FORWARD_MARKER}", NOW.key));
        allowed.push(format!("{KEY}.{BACK_MARKER}"));
        let section_blocks: Vec<u32> = slots_holding(&disk, &section_names)
            .into_iter()
            .map(|(block, _)| block)
            .collect();
        let index_slots = slots_holding(&disk, &index_name);
        let log = disk.write_log.borrow();
        log.iter()
            .filter(|(_, _, _, makes_dir)| !*makes_dir)
            .filter_map(|(index, block, mask, _)| {
                // Every changed slot of a section sector; of a book
                // sector, the index's slot alone.
                let index_mask = index_slots
                    .iter()
                    .filter(|(b, _)| b == block)
                    .fold(0u16, |acc, (_, slot)| acc | (1 << slot));
                let mask = if section_blocks.contains(block) {
                    *mask
                } else {
                    *mask & index_mask
                };
                (mask != 0).then_some((*index, mask, mask & index_mask != 0))
            })
            .collect()
    };
    assert!(
        targets.iter().any(|(_, mask, _)| mask.count_ones() >= 14),
        "no write filled a sector with the batch's entries, so the sweep misses the batched link"
    );
    assert!(
        targets.iter().any(|(_, _, index)| *index),
        "no write touched the index's slot, so the sweep misses the single move"
    );

    let mut partial = 0usize;
    let mut twins = 0usize;
    for (index, mask, _) in targets {
        for slot in (0..BLOCK_BYTES / DIR_ENTRY_BYTES).filter(|slot| mask & (1 << slot) != 0) {
            for cut in CUTS {
                let context = format!("write {index} slot {slot} cut {cut}");
                let disk = new_card();
                let pages;
                let last_page;
                let before;
                {
                    let mgr = open_mgr(&disk);
                    let root = open_root(&mgr);
                    let mut store = new_store();
                    let (records, total) = published_book_of(&root, &mut store, SECTIONS);
                    pages = total;
                    last_page = records[SECTIONS - 1].start_page;
                    before = carried_clusters_for(&root, KEY, sections);
                    disk.fault.tear_write_at.set(Some(index));
                    disk.fault
                        .tear_write_after
                        .set(Some(slot * DIR_ENTRY_BYTES + cut));
                    let first = files::carry_pagination(
                        &root,
                        &OWNER,
                        &NOW,
                        hashed(b"the book"),
                        IDENTITY,
                        identity_at(&NOW),
                    );
                    assert!(
                        disk.fault.tear_write_at.get().is_none(),
                        "{context}: the carry made fewer writes than the clean run"
                    );
                    assert!(
                        first.is_err(),
                        "{context}: a carry cut by power loss says so"
                    );
                    disk.fault.fail_writes_from.set(None);
                    if disk.tear_was_partial.get() {
                        partial += 1;
                    }
                }
                // The card as a reset leaves it.
                {
                    let mgr = open_mgr(&disk);
                    let root = open_root(&mgr);
                    for key in [KEY, NOW.key] {
                        for name in names_under(&root, key) {
                            assert!(
                                allowed.contains(&name),
                                "{context}: {key} lists {name:?}, which no carry writes"
                            );
                        }
                    }
                    let old = carried_clusters_for(&root, KEY, sections);
                    let new = carried_clusters_for(&root, NOW.key, sections);
                    for (((was, old), new), (_, name)) in before
                        .iter()
                        .zip(&old)
                        .zip(&new)
                        .zip(carried_names_for(sections))
                    {
                        // The fixture has no content stream or chapter list.
                        let Some(was) = was else {
                            continue;
                        };
                        match (old, new) {
                            (None, None) => panic!("{context}: {name} lost every name"),
                            (Some(old), Some(new)) => {
                                assert_eq!(
                                    old, new,
                                    "{context}: {name} is under both keys on different chains"
                                );
                                assert_eq!(old, was, "{context}: {name} stands on another chain");
                                twins += 1;
                            }
                            (Some(kept), None) | (None, Some(kept)) => {
                                assert_eq!(kept, was, "{context}: {name} stands on another chain");
                            }
                        }
                    }
                    if new[SECTIONS + 3].is_some() {
                        assert!(
                            new[..SECTIONS].iter().all(Option::is_some),
                            "{context}: the index is under the new key before every section"
                        );
                    }

                    files::carry_pagination(
                        &root,
                        &OWNER,
                        &NOW,
                        hashed(b"the book"),
                        IDENTITY,
                        identity_at(&NOW),
                    )
                    .unwrap_or_else(|denied| {
                        panic!("{context}: the retry was refused: {denied:?}")
                    });
                    let after = carried_clusters_for(&root, NOW.key, sections);
                    assert_eq!(
                        after.iter().flatten().count(),
                        SECTIONS + 2,
                        "{context}: the retry brought the sections, the index and the pack across"
                    );
                    assert!(
                        carried_clusters_for(&root, KEY, sections)
                            .iter()
                            .all(Option::is_none),
                        "{context}: the retry left nothing behind"
                    );
                    assert_eq!(
                        twin_pairs_for(&root, KEY, NOW.key, sections),
                        0,
                        "{context}"
                    );
                    assert!(
                        !marker_present(&root, KEY, FORWARD_MARKER),
                        "{context}: forward marker left"
                    );
                    assert!(
                        !marker_present(&root, NOW.key, BACK_MARKER),
                        "{context}: back marker left"
                    );
                    for cluster in after.into_iter().flatten() {
                        assert!(
                            chain_is_allocated(&root, cluster),
                            "{context}: a carried chain was freed"
                        );
                    }
                    assert_loads_under(&root, &NOW, identity_at(&NOW), pages, last_page);
                }
            }
        }
    }
    assert!(
        partial > 0,
        "no tear left a sector part new and part old, so nothing inside an entry was tested"
    );
    assert!(twins > 0, "no tear left a chain under two names");
}

/// Return a remounted disk where a cut left one chain under two names.
fn torn_carry() -> SharedDisk {
    for probe in 0..200u32 {
        let disk = new_card();
        {
            let mgr = open_mgr(&disk);
            let root = open_root(&mgr);
            let mut store = new_store();
            published_book(&root, &mut store);
            let base = disk.writes.get();
            arm_write_fault(&disk, base, probe, true);
            let _ = files::carry_pagination(
                &root,
                &OWNER,
                &NOW,
                hashed(b"the book"),
                IDENTITY,
                identity_at(&NOW),
            );
            if !write_fault_fired(&disk, base, probe, true) {
                break;
            }
        }
        let torn = {
            let mgr = open_mgr(&disk);
            let root = open_root(&mgr);
            twin_pairs(&root) > 0
        };
        if torn {
            return disk;
        }
    }
    panic!("no cut left a chain under two names");
}

/// Reclaiming the departed side of a cut carry follows its forward marker: it
/// unlinks the names shared with the destination and frees only the rest.
#[test]
fn reclaiming_the_departed_side_of_a_torn_carry_spares_the_destinations_chains() {
    let disk = torn_carry();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    assert!(
        marker_present(&root, KEY, FORWARD_MARKER),
        "the cut left the forward marker"
    );
    let survivors: Vec<_> = carried_clusters(&root, NOW.key)
        .into_iter()
        .flatten()
        .collect();
    assert!(!survivors.is_empty());

    // What the sweep does once the locator is proved gone.
    assert!(files::release_book_dir_claim(&root, KEY));
    assert!(
        files::empty_cache_dir(&root, KEY),
        "the departed side clears"
    );

    assert_eq!(twin_pairs(&root), 0, "no name is shared any more");
    assert!(
        carried_clusters(&root, KEY).iter().all(Option::is_none),
        "the departed side holds no data files"
    );
    assert!(
        !marker_present(&root, KEY, FORWARD_MARKER),
        "the marker went with the clear"
    );
    for cluster in survivors {
        assert!(
            chain_is_allocated(&root, cluster),
            "a survivor's chain was freed by the reclaim"
        );
    }
}

/// Reclaiming the destination first, as when the book moves again before the
/// carry settles, follows its back marker and spares the departed side's
/// chains. Either order gives the same result.
#[test]
fn reclaiming_the_destination_of_a_torn_carry_spares_the_departed_sides_chains() {
    let disk = torn_carry();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    assert!(
        marker_present(&root, NOW.key, BACK_MARKER),
        "the cut left the back marker"
    );
    let survivors: Vec<_> = carried_clusters(&root, KEY).into_iter().flatten().collect();
    assert!(!survivors.is_empty());

    assert!(files::release_book_dir_claim(&root, NOW.key));
    assert!(
        files::empty_cache_dir(&root, NOW.key),
        "the destination clears"
    );

    assert_eq!(twin_pairs(&root), 0);
    assert!(carried_clusters(&root, NOW.key).iter().all(Option::is_none));
    assert!(!marker_present(&root, NOW.key, BACK_MARKER));
    for cluster in survivors {
        assert!(
            chain_is_allocated(&root, cluster),
            "a survivor's chain was freed by the reclaim"
        );
    }
}

/// A stranger adopting the departed key empties it with the same twin-aware
/// clear, so it cannot free a chain the destination holds.
#[test]
fn an_adoption_over_a_torn_carry_unlinks_before_it_empties() {
    let disk = torn_carry();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let survivors: Vec<_> = carried_clusters(&root, NOW.key)
        .into_iter()
        .flatten()
        .collect();

    assert!(files::release_book_dir_claim(&root, KEY));
    let adopted = files::claim_v2_book_dir(&root, &STRANGER_AT_OLD).expect("a released key adopts");
    drop(adopted);

    assert_eq!(twin_pairs(&root), 0);
    assert!(
        carried_clusters(&root, KEY).iter().all(Option::is_none),
        "the adoption emptied the key"
    );
    assert!(!marker_present(&root, KEY, FORWARD_MARKER));
    for cluster in survivors {
        assert!(
            chain_is_allocated(&root, cluster),
            "the adoption freed a chain the destination holds"
        );
    }
}

/// First cluster of the `COVER.BIN` under `key`, or `None` when it has none.
fn cover_cluster(root: &Dir<'_>, key: &str) -> Option<embedded_sdmmc::ClusterId> {
    book_dir_by_key(root, key).and_then(|dir| cluster_of(&dir, CACHE_COVER_FILE))
}

/// A carry leaves a cover sidecar where it is, since nothing reads one, and
/// the departed directory's clear frees it with its chain.
#[test]
fn a_carry_leaves_the_cover_for_the_departed_sides_clear() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    published_book(&root, &mut store);
    write_cover(&root);
    let cover = cover_cluster(&root, KEY).expect("the cover is on the card");

    files::carry_pagination(
        &root,
        &OWNER,
        &NOW,
        hashed(b"the book"),
        IDENTITY,
        identity_at(&NOW),
    )
    .expect("the carry is not refused")
    .expect("there was something to carry");

    assert_eq!(cover_cluster(&root, NOW.key), None, "the cover moved");
    assert_eq!(
        cover_cluster(&root, KEY),
        Some(cover),
        "the cover stays under the departed key"
    );

    assert!(files::release_book_dir_claim(&root, KEY));
    assert!(
        files::empty_cache_dir(&root, KEY),
        "the departed side clears"
    );
    assert_eq!(cover_cluster(&root, KEY), None);
    assert!(
        !chain_is_allocated(&root, cover),
        "the clear left the cover's chain allocated"
    );
}

/// A card as firmware that carried the cover left it, cut between linking
/// the cover under the new key and unlinking it from the old: both markers
/// stand and `COVER.BIN` is under both keys on one chain. `moved` chooses how
/// far the rest of the carry got. Returns the card and the shared chain.
fn older_cut_carry_sharing_a_cover(
    moved: &dyn Fn(&Dir<'_>) -> bool,
) -> (SharedDisk, embedded_sdmmc::ClusterId) {
    let disk = torn_carry_where(
        &|root, store| {
            published_book(root, store);
            write_cover(root);
        },
        &|root| {
            marker_present(root, KEY, FORWARD_MARKER)
                && marker_present(root, NOW.key, BACK_MARKER)
                && moved(root)
        },
    );
    // This firmware's carry left the cover behind. Link it the way the older
    // one did: a batched move, cut once the link has landed.
    let before = disk.data.borrow().clone();
    for probe in 0..16u32 {
        disk.data.borrow_mut().clone_from(&before);
        {
            let mgr = open_mgr(&disk);
            let root = open_root(&mgr);
            let old = book_dir_by_key(&root, KEY).expect("the departed directory");
            let new = book_dir_by_key(&root, NOW.key).expect("the destination");
            let base = disk.writes.get();
            arm_write_fault(&disk, base, probe, true);
            let _ = old.move_files_in_dir(&new, &[CACHE_COVER_FILE]);
            if !write_fault_fired(&disk, base, probe, true) {
                break;
            }
        }
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        if let (Some(old), Some(new)) = (cover_cluster(&root, KEY), cover_cluster(&root, NOW.key)) {
            assert_eq!(old, new, "the cover is under both keys on different chains");
            return (disk, old);
        }
    }
    panic!("no cut left the cover under both keys");
}

/// Finishing a carry older firmware left cut unlinks the cover it shared from
/// the departed side before the markers go. Otherwise the departed side's
/// clear would free a chain the destination still names. Checked with the
/// rest of the carry barely begun and with all of it moved.
#[test]
fn finishing_an_older_cut_carry_unlinks_the_cover_it_shared() {
    let barely_begun: &dyn Fn(&Dir<'_>) -> bool = &|_| true;
    let all_moved: &dyn Fn(&Dir<'_>) -> bool =
        &|root| carried_clusters(root, KEY).iter().all(Option::is_none);
    for (context, moved) in [("barely begun", barely_begun), ("all moved", all_moved)] {
        let (disk, cover) = older_cut_carry_sharing_a_cover(moved);
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);

        files::carry_pagination(
            &root,
            &OWNER,
            &NOW,
            hashed(b"the book"),
            IDENTITY,
            identity_at(&NOW),
        )
        .unwrap_or_else(|denied| panic!("{context}: the retry was refused: {denied:?}"));

        assert!(
            !marker_present(&root, KEY, FORWARD_MARKER)
                && !marker_present(&root, NOW.key, BACK_MARKER),
            "{context}: the retry settled the carry"
        );
        assert_eq!(
            cover_cluster(&root, KEY),
            None,
            "{context}: the departed side still names the shared cover"
        );
        assert_eq!(cover_cluster(&root, NOW.key), Some(cover), "{context}");

        assert!(files::release_book_dir_claim(&root, KEY));
        assert!(files::empty_cache_dir(&root, KEY), "{context}");
        assert!(
            chain_is_allocated(&root, cover),
            "{context}: clearing the departed side freed the destination's cover"
        );

        // Clearing the book still deletes the cover.
        assert!(files::release_book_dir_claim(&root, NOW.key));
        assert!(files::empty_cache_dir(&root, NOW.key), "{context}");
        assert!(!chain_is_allocated(&root, cover), "{context}");
    }
}

/// A writer that acts on a miss settles that carry before it gets the
/// directory. The cover is then the writer's alone, so truncating or removing
/// it frees no chain the other side names.
#[test]
fn the_checked_writer_open_settles_an_older_cut_carry() {
    for (context, owner, other) in [("departed", &OWNER, NOW.key), ("destination", &NOW, KEY)] {
        let (disk, cover) = older_cut_carry_sharing_a_cover(&|_| true);
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);

        let dir = files::open_v2_book_dir_for_writer_checked(&root, owner)
            .unwrap_or_else(|()| panic!("{context}: the card would not settle"))
            .unwrap_or_else(|| panic!("{context}: the directory is this book's"));

        assert!(
            !marker_present(&root, KEY, FORWARD_MARKER)
                && !marker_present(&root, NOW.key, BACK_MARKER),
            "{context}: the markers stand"
        );
        assert_eq!(cover_cluster(&root, owner.key), Some(cover), "{context}");
        assert_eq!(
            cover_cluster(&root, other),
            None,
            "{context}: the other side still names the shared cover"
        );

        assert!(chain_is_allocated(&root, cover), "{context}");
        drop(dir);
    }

    // A missing directory returns `Ok(None)`.
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    assert!(matches!(
        files::open_v2_book_dir_for_writer_checked(&root, &OWNER),
        Ok(None)
    ));
}

/// Clearing either side of that carry before anything finishes it follows the
/// marker and unlinks the shared cover, leaving the other side its chain.
#[test]
fn clearing_a_side_of_an_older_cut_carry_spares_the_cover_it_shared() {
    for (first, second) in [(KEY, NOW.key), (NOW.key, KEY)] {
        let (disk, cover) = older_cut_carry_sharing_a_cover(&|_| true);
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);

        assert!(files::release_book_dir_claim(&root, first));
        assert!(files::empty_cache_dir(&root, first), "{first} clears");

        assert_eq!(cover_cluster(&root, first), None);
        assert_eq!(cover_cluster(&root, second), Some(cover));
        assert!(
            chain_is_allocated(&root, cover),
            "clearing {first} freed the cover {second} still names"
        );
    }
}

/// A carry into a key another book holds is refused, leaving the old side
/// untouched and no marker written.
#[test]
fn a_stranger_holding_the_destination_key_refuses_the_carry() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let (_, pages) = published_book(&root, &mut store);
    files::record_cache_evidence(&root, &STRANGER_AT_NOW, None, None).expect("the stranger claims");
    let before = carried_clusters(&root, KEY);

    assert_eq!(
        files::carry_pagination(
            &root,
            &OWNER,
            &NOW,
            hashed(b"the book"),
            IDENTITY,
            identity_at(&NOW),
        ),
        Err(files::ClaimDenied::Foreign)
    );
    assert_eq!(
        carried_clusters(&root, KEY),
        before,
        "nothing left the old key"
    );
    assert!(
        !marker_present(&root, KEY, FORWARD_MARKER),
        "no marker before the destination is ours"
    );
    assert_eq!(
        files::read_v2_book_total_pages(&root, &OWNER, IDENTITY, store.custom_font_identity()),
        pages
    );
}

/// A file at the destination's `SECTIONS`, where the carry needs its
/// directory, is cleared for it: the sections arrive and the book loads
/// under the new key.
#[test]
fn a_file_at_the_destinations_sections_is_cleared_for_the_carry() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let (records, pages) = published_book(&root, &mut store);
    files::ensure_v2_cache_dirs(&root, &NOW).expect("the destination's directory");
    a_file_at_sections(&disk, &root, NOW.key);

    files::carry_pagination(
        &root,
        &OWNER,
        &NOW,
        hashed(b"the book"),
        IDENTITY,
        identity_at(&NOW),
    )
    .expect("the carry is not refused")
    .expect("there was something to carry");
    assert!(!sections_still_on_card(&root, 3));
    assert_loads_under(&root, &NOW, identity_at(&NOW), pages, records[2].start_page);
}

/// With no cache under the old key there is nothing to carry, and the
/// destination gets no directory, claim or marker.
#[test]
fn a_key_with_no_cache_carries_nothing_and_claims_nothing() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    assert_eq!(
        files::carry_pagination(
            &root,
            &OWNER,
            &NOW,
            hashed(b"the book"),
            IDENTITY,
            identity_at(&NOW),
        ),
        Ok(None)
    );
    assert!(
        book_dir_by_key(&root, NOW.key).is_none(),
        "no destination was made"
    );

    // A claimed directory holding only a position gives the same answer:
    // positions are not the carry's to move.
    files::write_position_file(&root, &OWNER, 2, 20).expect("position");
    assert_eq!(
        files::carry_pagination(
            &root,
            &OWNER,
            &NOW,
            hashed(b"the book"),
            IDENTITY,
            identity_at(&NOW),
        ),
        Ok(None)
    );
    assert!(book_dir_by_key(&root, NOW.key).is_none());
}

/// The move as the scan drives it: the file at the new locator is read, its
/// digest becomes the destination's evidence, and the legacy position and the
/// pagination arrive under the new key.
#[test]
fn carry_for_move_reads_the_file_now_there_and_carries_place_and_pagination() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let body = b"the moved book, all of it";
    {
        root.make_dir_in_dir("BOOKS").expect("mkdir");
        let shelf = open_child(&root, "BOOKS");
        shelf.make_dir_in_dir_lfn("Shelf").expect("mkdir");
        let folder = open_child(&shelf, "Shelf");
        let file = folder.create_file_in_dir_lfn("Test.epub").expect("create");
        file.write(body).expect("write");
        file.close().expect("close");
    }
    let (key, root_kind) = moved_owner("Shelf/Test.epub", body.len() as u32);
    let now = proto::cache::CacheOwner {
        key: key.as_str(),
        root: root_kind,
        locator: "Shelf/Test.epub",
    };
    let mut store = new_store();
    let (records, pages) = published_book(&root, &mut store);
    files::write_position_file(&root, &OWNER, 4, 40).expect("position");

    let now_identity = (
        proto::cache::source_hash_at(now.root, now.locator, IDENTITY.1),
        IDENTITY.1,
    );
    let carry = files::carry_for_move(
        &root,
        &OWNER,
        &now,
        proto::source::digest_of(body),
        IDENTITY,
        now_identity,
    );
    assert_eq!(carry.place, Ok(true), "the legacy place came across");
    assert_eq!(
        carry.pagination,
        Ok(Some(files::CarriedPagination {
            moved: 5,
            unlinked: 0,
            restamped: 4,
            reclaimed: 0
        }))
    );
    assert_eq!(files::read_position_file(&root, &now), Some((4, 40)));
    assert_loads_under(&root, &now, now_identity, pages, records[2].start_page);
    match files::read_book_dir_claimant(&root, now.key) {
        files::DirClaimant::Claimed { evidence, .. } => assert_eq!(
            evidence.digest,
            Some(CachedSourceDigest::new(hashed(body))),
            "the evidence is the digest of the file now there"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(twin_pairs(&root), 0);
}

/// A third place for the book, for the move after the move.
const THIRD: proto::cache::CacheOwner<'static> = proto::cache::CacheOwner {
    key: "THIRDKEY",
    root: proto::library_path::BookRoot::Library,
    locator: "Else/Test.epub",
};

/// A cut carry the ledger committed without a retry, then a second move. The
/// second carry settles the earlier twins before forwarding, so the third key
/// shares no chain with the first, and reclaiming either earlier key leaves the
/// third key's chains allocated.
#[test]
fn a_second_move_after_an_unsettled_carry_leaves_the_third_key_whole() {
    let disk = torn_carry();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    assert!(
        marker_present(&root, NOW.key, BACK_MARKER),
        "the cut left the back marker on the source of the next move"
    );

    let carried = files::carry_pagination(
        &root,
        &NOW,
        &THIRD,
        hashed(b"the book"),
        identity_at(&NOW),
        identity_at(&THIRD),
    )
    .expect("the second carry is not refused")
    .expect("the source held something");
    assert!(carried.moved > 0, "files moved on to the third key");

    assert_eq!(
        twin_pairs_between(&root, KEY, NOW.key),
        0,
        "the earlier pair was settled"
    );
    assert_eq!(
        twin_pairs_between(&root, KEY, THIRD.key),
        0,
        "and nothing shared travelled on"
    );
    assert_eq!(twin_pairs_between(&root, NOW.key, THIRD.key), 0);
    assert!(
        !marker_present(&root, KEY, FORWARD_MARKER),
        "the first key's forward marker went with the settle"
    );
    assert!(!marker_present(&root, NOW.key, BACK_MARKER));
    assert!(
        !marker_present(&root, NOW.key, FORWARD_MARKER),
        "the second carry settled too"
    );
    assert!(!marker_present(&root, THIRD.key, BACK_MARKER));

    let survivors: Vec<_> = carried_clusters(&root, THIRD.key)
        .into_iter()
        .flatten()
        .collect();
    assert!(!survivors.is_empty());

    // The sweep reaches the two departed keys, in either order.
    assert!(files::release_book_dir_claim(&root, KEY));
    assert!(files::empty_cache_dir(&root, KEY), "the first key clears");
    for cluster in &survivors {
        assert!(
            chain_is_allocated(&root, *cluster),
            "reclaiming the first key freed a chain under the third"
        );
    }
    assert!(files::release_book_dir_claim(&root, NOW.key));
    assert!(
        files::empty_cache_dir(&root, NOW.key),
        "the second key clears"
    );
    for cluster in &survivors {
        assert!(
            chain_is_allocated(&root, *cluster),
            "reclaiming the second key freed a chain under the third"
        );
    }
}

/// Fail each read the retry makes over a cut carry in turn. A refused read is
/// not proof a name is absent, so the retry must keep the markers while a chain
/// has two names. A retry that reports a carry must have finished it.
#[test]
fn a_read_fault_on_the_retry_cannot_remove_the_markers_while_a_twin_stands() {
    let mut refused = 0usize;
    let mut probe = 0u32;
    loop {
        let disk = torn_carry();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        assert!(twin_pairs(&root) > 0, "the fixture is a cut carry");

        disk.fault.fail_read_in.set(Some(probe));
        let retry = files::carry_pagination(
            &root,
            &OWNER,
            &NOW,
            hashed(b"the book"),
            IDENTITY,
            identity_at(&NOW),
        );
        let fired = disk.fault.fail_read_in.get().is_none();
        disk.fault.fail_read_in.set(None);

        let twins = twin_pairs(&root);
        if twins > 0 {
            assert!(
                marker_present(&root, KEY, FORWARD_MARKER),
                "probe {probe}: the forward marker went while a chain has two names"
            );
            assert!(
                marker_present(&root, NOW.key, BACK_MARKER),
                "probe {probe}: the back marker went while a chain has two names"
            );
        }
        match retry {
            Ok(Some(_)) => {
                assert_eq!(twins, 0, "probe {probe}: a carry that answered left a twin");
            }
            Ok(None) => {
                assert_eq!(
                    twins, 0,
                    "probe {probe}: nothing to carry, yet a chain has two names"
                );
            }
            Err(_) => refused += 1,
        }
        if !fired {
            break;
        }
        probe += 1;
        assert!(
            probe < 400,
            "the retry made more reads than the sweep covers"
        );
    }
    assert!(refused > 0, "no read in the retry could be failed");
}

/// [`published_book`] for any owner, bound to `identity`.
fn published_book_under(
    root: &Dir<'_>,
    store: &mut ReaderStore,
    owner: &proto::cache::CacheOwner<'_>,
    identity: (u32, u32),
) -> (Vec<BookV2SectionRecord>, u32) {
    files::ensure_v2_cache_dirs(root, owner).expect("cache dirs");
    let mut records = Vec::new();
    let mut start_page = 0u32;
    for section in 0..3u16 {
        fill_section_at(store, section, 0, 6);
        store.set_cached_spine(section);
        store.set_section_ends_spine(true);
        let page_count = store.page_count().min(u16::MAX as usize) as u16;
        let logical_offset = store.page_anchor(0).map_or(0, |a| a.offset);
        let wrote = files::with_v2_sections_dir(root, owner, |sections| {
            files::write_v2_section_cache_in(
                sections.expect("sections dir"),
                identity,
                section,
                store,
            )
        });
        assert!(wrote, "section {section} writes under {}", owner.key);
        records.push(BookV2SectionRecord {
            section,
            spine: section,
            start_page,
            page_count,
            partial: false,
            logical_offset,
        });
        start_page += u32::from(page_count);
    }
    let pages = total_pages(&records);
    store.begin_book_load();
    let outcome =
        publish::publish_book_cache(root, owner, identity, 0, store, &records, pages, false, 0);
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);
    (records, pages)
}

/// `(source_hash, source_size)`, as every cache header carries it.
type Identity = (u32, u32);
/// Reads an identity out of header bytes, or `None` for bytes that are not
/// that header.
type HeaderDecoder<'a> = &'a dyn Fn(&[u8]) -> Option<Identity>;

/// The identity a file's header carries, read back off the card, or `None`
/// for a file that is not there or does not decode.
fn header_identity(
    dir: &Dir<'_>,
    name: &str,
    decode: HeaderDecoder<'_>,
    len: usize,
) -> Option<Identity> {
    let file = dir
        .open_file_in_dir(name, embedded_sdmmc::Mode::ReadOnly)
        .ok()?;
    let mut bytes = vec![0u8; len];
    let mut read = 0usize;
    while read < len {
        let n = file.read(&mut bytes[read..]).ok()?;
        if n == 0 {
            return None;
        }
        read += n;
    }
    decode(&bytes)
}

/// The identities the index and each present section under `key` carry.
fn header_identities_under(root: &Dir<'_>, key: &str) -> (Option<Identity>, Vec<Option<Identity>>) {
    let Some(book) = book_dir_by_key(root, key) else {
        return (None, vec![None; 3]);
    };
    let index = header_identity(
        &book,
        proto::cache::CACHE_BOOK_FILE,
        &|b| {
            proto::cache::decode_book_v2_header(b)
                .ok()
                .map(|h| (h.source_hash, h.source_size))
        },
        proto::cache::BOOK_V2_HEADER_BYTES,
    );
    let sections = book.open_dir(proto::cache::CACHE_SECTIONS_DIR).ok();
    let identities = (0..3u16)
        .map(|n| {
            sections.as_ref().and_then(|dir| {
                header_identity(
                    dir,
                    &section_name(n),
                    &|b| {
                        proto::cache::decode_section_v2_header(b)
                            .ok()
                            .map(|h| (h.source_hash, h.source_size))
                    },
                    proto::cache::SECTION_V2_HEADER_BYTES,
                )
            })
        })
        .collect();
    (index, identities)
}

/// Assert what a cut inside the re-binding must leave: an index bound to the new
/// place has every present section bound to it, and the back marker stays until
/// every header is.
fn assert_rebinding_invariants(root: &Dir<'_>, context: &str) {
    let new = identity_at(&NOW);
    let (index, sections) = header_identities_under(root, NOW.key);
    if index == Some(new) {
        for (n, identity) in sections.iter().enumerate() {
            if let Some(identity) = identity {
                assert_eq!(
                    *identity, new,
                    "{context}: the index is bound to the new place while section {n} carries {identity:?}"
                );
            }
        }
    }
    if !marker_present(root, NOW.key, BACK_MARKER) && book_dir_by_key(root, NOW.key).is_some() {
        for identity in core::iter::once(&index).chain(sections.iter()).flatten() {
            assert_eq!(
                *identity, new,
                "{context}: the back marker is gone while a header still carries {identity:?}"
            );
        }
    }
}

/// Tear each header rewrite at every byte of the hash fields. The torn header
/// stays valid but names neither place. After a remount the retry must re-bind
/// every header, binding the index last and keeping the back marker until done.
#[test]
fn a_tear_inside_a_header_rewrite_is_finished_by_the_retry() {
    let mut torn = 0usize;
    for tear in [1usize, 8, 9, 10, 11, 12, 36, 37, 38, 39, 40, 55] {
        let mut probe = 0u32;
        loop {
            let disk = new_card();
            let pages;
            let last_page;
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                let mut store = new_store();
                let (records, total) = published_book(&root, &mut store);
                pages = total;
                last_page = records[2].start_page;
                disk.fault.tear_header_write_in.set(Some(probe));
                disk.fault.tear_write_after.set(Some(tear));
                let _ = files::carry_pagination(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                );
                let fired = disk.fault.tear_header_write_in.get().is_none();
                disk.fault.tear_header_write_in.set(None);
                disk.fault.tear_write_after.set(None);
                disk.fault.fail_writes_from.set(None);
                if !fired {
                    break;
                }
                torn += 1;
            }
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                let context = format!("tear {tear} header write {probe}, before the retry");
                assert_rebinding_invariants(&root, &context);
                let (index, sections) = header_identities_under(&root, NOW.key);
                let mixed = core::iter::once(&index)
                    .chain(sections.iter())
                    .flatten()
                    .any(|identity| *identity != IDENTITY && *identity != identity_at(&NOW));
                if mixed {
                    assert!(
                        marker_present(&root, NOW.key, BACK_MARKER),
                        "{context}: a torn header with the marker gone has nothing to authorize its repair"
                    );
                }

                files::carry_pagination(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                )
                .unwrap_or_else(|denied| panic!("{context}: the retry was refused: {denied:?}"));
                let context = format!("tear {tear} header write {probe}, after the retry");
                let (index, sections) = header_identities_under(&root, NOW.key);
                assert_eq!(index, Some(identity_at(&NOW)), "{context}: the index");
                for (n, identity) in sections.iter().enumerate() {
                    assert_eq!(*identity, Some(identity_at(&NOW)), "{context}: section {n}");
                }
                assert!(!marker_present(&root, NOW.key, BACK_MARKER), "{context}");
                assert!(!marker_present(&root, KEY, FORWARD_MARKER), "{context}");
                assert_loads_under(&root, &NOW, identity_at(&NOW), pages, last_page);
            }
            probe += 1;
            assert!(probe < 16, "more header writes than the carry makes");
        }
    }
    assert!(torn > 0, "no header write was torn, so nothing was tested");
}

/// A build at the new place over an unsettled carry truncates files whose
/// chains the departed key may still name. The writer's claim settles the twins
/// first, so reclaiming the departed key afterwards leaves the rebuilt book whole.
#[test]
fn a_rebuild_over_an_unsettled_carry_settles_the_twins_first() {
    let disk = torn_carry();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    assert!(twin_pairs(&root) > 0);

    // The build, as the reader would run it at the new place.
    let mut store = new_store();
    let (records, pages) = published_book_under(&root, &mut store, &NOW, identity_at(&NOW));

    assert_eq!(
        shared_chains(&root, KEY, NOW.key),
        0,
        "the writer's claim settled the shared names"
    );
    assert!(
        !marker_present(&root, NOW.key, BACK_MARKER),
        "and took the markers with it"
    );
    assert!(!marker_present(&root, KEY, FORWARD_MARKER));
    for cluster in carried_clusters(&root, KEY).into_iter().flatten() {
        assert!(
            chain_is_allocated(&root, cluster),
            "the build freed a chain the departed key still names"
        );
    }
    let rebuilt: Vec<_> = carried_clusters(&root, NOW.key)
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(
        rebuilt.len(),
        4,
        "three sections and an index under the new key"
    );

    // The sweep reaches the departed key.
    assert!(files::release_book_dir_claim(&root, KEY));
    assert!(files::empty_cache_dir(&root, KEY));
    for cluster in &rebuilt {
        assert!(
            chain_is_allocated(&root, *cluster),
            "reclaiming the departed key freed a chain of the rebuilt book"
        );
    }
    assert_loads_under(&root, &NOW, identity_at(&NOW), pages, records[2].start_page);
}

/// Every chain a file under `key` names, including `SECTIONS/`. Zero-length
/// files name no chain.
fn all_clusters_under(root: &Dir<'_>, key: &str) -> Vec<embedded_sdmmc::ClusterId> {
    let Some(book) = book_dir_by_key(root, key) else {
        return Vec::new();
    };
    let mut clusters = Vec::new();
    let mut collect = |dir: &Dir<'_>| {
        dir.iterate_dir(|entry| {
            if !entry.attributes.is_directory() && entry.size > 0 {
                clusters.push(entry.cluster);
            }
            core::ops::ControlFlow::Continue(())
        })
        .expect("iterate");
    };
    collect(&book);
    if let Ok(sections) = book.open_dir(proto::cache::CACHE_SECTIONS_DIR) {
        collect(&sections);
    }
    clusters
}

/// How many chains two keys name in common, over every file they hold.
fn shared_chains_all(root: &Dir<'_>, a: &str, b: &str) -> usize {
    let left = all_clusters_under(root, a);
    let right = all_clusters_under(root, b);
    left.iter()
        .filter(|cluster| right.contains(cluster))
        .count()
}

/// Cut a carry from `OWNER` to `NOW` by power loss over the book `setup` wrote,
/// and return the first remounted state `accept` agrees to.
fn torn_carry_where(
    setup: &dyn Fn(&Dir<'_>, &mut ReaderStore),
    accept: &dyn Fn(&Dir<'_>) -> bool,
) -> SharedDisk {
    for probe in 0..400u32 {
        let disk = new_card();
        {
            let mgr = open_mgr(&disk);
            let root = open_root(&mgr);
            let mut store = new_store();
            setup(&root, &mut store);
            let base = disk.writes.get();
            arm_write_fault(&disk, base, probe, true);
            let _ = files::carry_pagination(
                &root,
                &OWNER,
                &NOW,
                hashed(b"the book"),
                IDENTITY,
                identity_at(&NOW),
            );
            if !write_fault_fired(&disk, base, probe, true) {
                break;
            }
        }
        let accepted = {
            let mgr = open_mgr(&disk);
            let root = open_root(&mgr);
            accept(&root)
        };
        if accepted {
            return disk;
        }
    }
    panic!("no cut left the state the test needs");
}

/// Layout eviction runs before the build claims the directory and reclaims
/// section files. It opens the directory as a writer, which settles the twins
/// first, so no file under either key names a free cluster and reclaiming the
/// departed key leaves the new key's chains allocated.
#[test]
fn a_layout_eviction_over_an_unsettled_carry_settles_the_twins_first() {
    let disk = torn_carry_where(&two_layout_book, &|root| {
        shared_chains_all(root, KEY, NOW.key) > 0
            && files::resident_layouts(root, &NOW).is_some_and(|layouts| layouts.len() == 2)
    });
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let third = set_third_layout(&mut store);

    // Production order: evict for the arriving layout, then claim and build.
    assert!(
        files::evict_layouts_for(&root, &NOW, third),
        "eviction runs, settled"
    );
    for cluster in all_clusters_under(&root, KEY) {
        assert!(
            chain_is_allocated(&root, cluster),
            "eviction freed a chain the departed key still names"
        );
    }
    assert_eq!(
        broken_chains_under(&disk, &root, KEY),
        Vec::<String>::new(),
        "eviction freed clusters the departed key still names"
    );
    for cluster in all_clusters_under(&root, NOW.key) {
        assert!(chain_is_allocated(&root, cluster));
    }
    assert_eq!(
        shared_chains_all(&root, KEY, NOW.key),
        0,
        "the settle left no chain under two keys"
    );
    assert_eq!(
        files::resident_layouts(&root, &NOW)
            .expect("the card answers")
            .len(),
        1,
        "and one layout made room for the third"
    );
    files::ensure_v2_cache_dirs(&root, &NOW).expect("the build claims the directory");
    assert!(!marker_present(&root, NOW.key, BACK_MARKER));
    assert!(!marker_present(&root, KEY, FORWARD_MARKER));

    // The sweep reaches the departed key.
    let survivors = all_clusters_under(&root, NOW.key);
    assert!(files::release_book_dir_claim(&root, KEY));
    assert!(files::empty_cache_dir(&root, KEY));
    for cluster in survivors {
        assert!(
            chain_is_allocated(&root, cluster),
            "reclaiming the departed key freed a chain under the new key"
        );
    }
}

/// The first data block and the blocks per cluster of the FAT16 volume the
/// card was formatted with.
fn fat16_geometry(disk: &SharedDisk) -> (u32, u32) {
    let data = disk.data.borrow();
    let at = PART_START_BLOCK as usize * BLOCK_BYTES;
    let bpb = &data[at..at + BLOCK_BYTES];
    let u16_at = |i: usize| u16::from_le_bytes([bpb[i], bpb[i + 1]]) as u32;
    let reserved = u16_at(0x0E);
    let fats = bpb[0x10] as u32;
    let root_blocks = (u16_at(0x11) * 32).div_ceil(BLOCK_BYTES as u32);
    let fat_blocks = u16_at(0x16);
    (
        PART_START_BLOCK + reserved + fats * fat_blocks + root_blocks,
        bpb[0x0D] as u32,
    )
}

/// Every file under `key` whose chain is shorter than its size, by name. A
/// truncate keeps the first cluster and frees the rest, so this catches a twin
/// truncated from the other side.
fn broken_chains_under(disk: &SharedDisk, root: &Dir<'_>, key: &str) -> Vec<String> {
    let cluster_bytes = fat16_geometry(disk).1 * BLOCK_BYTES as u32;
    let Some(book) = book_dir_by_key(root, key) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut collect = |dir: &Dir<'_>| {
        dir.iterate_dir(|entry| {
            if !entry.attributes.is_directory() && entry.size > 0 {
                files.push((entry.name.to_string(), entry.cluster, entry.size));
            }
            core::ops::ControlFlow::Continue(())
        })
        .expect("iterate");
    };
    collect(&book);
    if let Ok(sections) = book.open_dir(proto::cache::CACHE_SECTIONS_DIR) {
        collect(&sections);
    }
    files
        .into_iter()
        .filter(|(_, first, size)| {
            let mut length = 0u32;
            let mut cluster = Some(*first);
            while let Some(at) = cluster {
                length += 1;
                cluster = match root.next_cluster_in_chain(at) {
                    Ok(next) => next,
                    Err(_) => return true,
                };
            }
            length < size.div_ceil(cluster_bytes)
        })
        .map(|(name, _, _)| name)
        .collect()
}

/// Every block of the book directory and its sections directory under `key`.
fn directory_blocks_under(disk: &SharedDisk, root: &Dir<'_>, key: &str) -> Vec<u32> {
    let (data_start, per_cluster) = fat16_geometry(disk);
    let book = book_dir_by_key(root, key).expect("the directory is there");
    let cache = {
        let mut dir = root
            .open_dir(proto::cache::CACHE_ROOT_DIR)
            .expect("cache root");
        dir.change_dir(proto::cache::CACHE_V2_DIR)
            .expect("cache dir");
        dir
    };
    let mut blocks = Vec::new();
    for first in [
        cluster_of(&cache, key).expect("the book directory"),
        cluster_of(&book, proto::cache::CACHE_SECTIONS_DIR).expect("the sections directory"),
    ] {
        let mut cluster = Some(first);
        while let Some(at) = cluster {
            let base = data_start + (at.value() - 2) * per_cluster;
            blocks.extend(base..base + per_cluster);
            cluster = root.next_cluster_in_chain(at).expect("the chain walks");
        }
    }
    blocks
}

/// A book with two resident layouts and three sections each, long enough to
/// span several clusters, so a truncate of one of them frees something.
fn two_layout_book(root: &Dir<'_>, store: &mut ReaderStore) {
    files::ensure_v2_cache_dirs(root, &OWNER).expect("cache dirs");
    let settings = store.type_settings();
    let was_portrait = store.portrait();
    for section in 0..3u16 {
        for portrait in [false, true] {
            store.set_layout(settings, portrait);
            write_section_of_lines(root, store, section, section, 0, 0, 200);
        }
    }
    store.set_layout(settings, was_portrait);
    assert_eq!(
        files::resident_layouts(root, &OWNER)
            .expect("the card answers")
            .len(),
        2
    );
}

/// A failed publish clears the layout it was building, often because the
/// writer's settle was refused. While the card refuses to update the departed
/// directory, the cleanup must free nothing. Once the card answers, the next
/// writer settles.
#[test]
fn a_failed_publish_cleanup_over_a_refused_settle_frees_nothing() {
    // A section chain longer than one cluster under both keys, since a truncate
    // keeps the first cluster.
    let disk = torn_carry_where(&two_layout_book, &|root| {
        marker_present(root, KEY, FORWARD_MARKER)
            && marker_present(root, NOW.key, BACK_MARKER)
            && book_dir_by_key(root, KEY).is_some_and(|book| {
                let Ok(sections) = book.open_dir(proto::cache::CACHE_SECTIONS_DIR) else {
                    return false;
                };
                let mut clusters = Vec::new();
                sections
                    .iterate_dir(|entry| {
                        if entry.size > 0 {
                            clusters.push(entry.cluster);
                        }
                        core::ops::ControlFlow::Continue(())
                    })
                    .expect("iterate");
                let under_now = all_clusters_under(root, NOW.key);
                clusters.iter().any(|cluster| {
                    under_now.contains(cluster)
                        && root
                            .next_cluster_in_chain(*cluster)
                            .is_ok_and(|next| next.is_some())
                })
            })
    });
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let layouts = files::resident_layouts(&root, &NOW).expect("the card answers");
    assert!(!layouts.is_empty());
    let departed = all_clusters_under(&root, KEY);
    let arrived = all_clusters_under(&root, NOW.key);

    *disk.fault.fail_writes_to.borrow_mut() = directory_blocks_under(&disk, &root, KEY);
    assert!(
        files::open_v2_book_dir_for_writer(&root, &NOW).is_none(),
        "the departed directory will not update, so the writer is refused"
    );
    for &layout in layouts.iter() {
        assert!(
            !files::empty_layout_cache(&root, &NOW, layout),
            "the cleanup reports that it left the layout"
        );
    }
    assert_eq!(
        broken_chains_under(&disk, &root, KEY),
        Vec::<String>::new(),
        "the cleanup freed clusters the departed key still names"
    );
    assert_eq!(all_clusters_under(&root, KEY), departed);
    assert_eq!(
        all_clusters_under(&root, NOW.key),
        arrived,
        "nothing was deleted"
    );
    assert!(marker_present(&root, KEY, FORWARD_MARKER));
    assert!(marker_present(&root, NOW.key, BACK_MARKER));

    disk.fault.fail_writes_to.borrow_mut().clear();
    for &layout in layouts.iter() {
        assert!(
            files::empty_layout_cache(&root, &NOW, layout),
            "with the card answering, the cleanup settles and runs"
        );
    }
    assert!(!marker_present(&root, KEY, FORWARD_MARKER));
    assert!(!marker_present(&root, NOW.key, BACK_MARKER));
    assert_eq!(shared_chains_all(&root, KEY, NOW.key), 0);
    assert_eq!(
        broken_chains_under(&disk, &root, KEY),
        Vec::<String>::new(),
        "the settled cleanup freed clusters the departed key still names"
    );
}

/// A first-time book has no cache directory. Eviction must report it within the
/// bound, or the build skips the index and the book has no fast path.
#[test]
fn eviction_for_a_book_with_no_cache_directory_is_within_the_bound() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let layout = store.layout_key();
    assert!(
        files::evict_layouts_for(&root, &OWNER, layout),
        "no cache root at all"
    );

    // The cache root exists for another book, but not this one's directory.
    files::ensure_v2_cache_dirs(&root, &NOW).expect("another book's cache");
    assert!(
        files::evict_layouts_for(&root, &OWNER, layout),
        "no directory under this key"
    );
    let third = set_third_layout(&mut store);
    assert!(files::evict_layouts_for(&root, &OWNER, third));
}

/// The saved reader state as a reader left it in a book at `identity`.
fn saved_state(identity: (u32, u32)) -> proto::nvm::AppStateRecord {
    proto::nvm::AppStateRecord {
        book_id: 3,
        chapter: 8,
        screen: 14,
        shell_orientation: 0,
        reading_orientation: 1,
        refresh_policy: 2,
        font_size: 3,
        line_spacing: 1,
        font_weight: 1,
        font_family: 2,
        front_buttons: 1,
        alignment: 0,
        source_hash: identity.0,
        source_size: identity.1,
        legacy_source_identity: false,
        font_pack: 0,
    }
}

/// The index was built at one line spacing and section 1's file at another.
/// The file name is the same, since the layout key leaves spacing out, but a
/// section that does not end its spine item ends where a page breaks, and so
/// the two builds cut the text at different points. Under this index, that
/// file is not section 1: its text starts somewhere else. It must not load as
/// a hit, or global pages show shifted text with gaps or repeats at the seams.
#[test]
fn a_section_cut_at_another_spacing_does_not_load_under_this_index() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let normal = TypeSettings::DEFAULT;
    store.set_layout(normal, false);
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");
    let first = write_section_of_lines(&root, &mut store, 0, 0, 0, 0, 12);
    let second = write_section_of_lines(
        &root,
        &mut store,
        1,
        0,
        900,
        u32::from(first.page_count),
        12,
    );
    let records = [first, second];
    let total = total_pages(&records);

    store.set_book_index(total, false, &records);
    assert!(
        matches!(
            files::load_v2_section_by_global_page(
                &root,
                &OWNER,
                IDENTITY,
                second.start_page,
                &mut store
            ),
            CacheLoadResult::Hit { .. }
        ),
        "the section built for this index loads"
    );

    // The other spacing's build cut section 1 elsewhere.
    store.set_layout(
        TypeSettings {
            spacing: LineSpacing::Relaxed,
            ..normal
        },
        false,
    );
    write_section_of_lines(&root, &mut store, 1, 0, 1_300, 0, 12);
    store.set_layout(normal, false);
    store.set_book_index(total, false, &records);

    let loaded = files::load_v2_section_by_global_page(
        &root,
        &OWNER,
        IDENTITY,
        second.start_page,
        &mut store,
    );
    assert!(
        !matches!(loaded, CacheLoadResult::Hit { .. }),
        "a section starting elsewhere is not this index's section 1: {loaded:?}"
    );
}

/// A mid-item section from another spacing can share this index's start and,
/// repaginated, its page count, yet end lines earlier. Only a section that ends
/// its spine item holds the same text under another spacing.
#[test]
fn a_mid_item_section_from_another_spacing_does_not_load_even_when_it_fits() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let normal = TypeSettings::DEFAULT;
    store.set_layout(normal, false);
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    // A cut one line shorter that still fills the same pages at this spacing.
    let pages_of = |store: &mut ReaderStore, lines: usize| {
        fill_section_at(store, 0, 0, lines);
        store.page_count()
    };
    let lines = (8..80)
        .find(|&n| {
            let pages = pages_of(&mut store, n);
            pages > 1 && pages_of(&mut store, n - 1) == pages
        })
        .expect("some cut leaves more than one line on its last page");

    let write_mid_item = |store: &mut ReaderStore, section: u16, offset: u32, lines| {
        fill_section_at(store, 0, offset, lines);
        store.set_cached_spine(0);
        store.set_section_ends_spine(false);
        let wrote = files::with_v2_sections_dir(&root, &OWNER, |sections| {
            let sections = sections.expect("sections dir should exist");
            files::write_v2_section_cache_in(sections, IDENTITY, section, store)
        });
        assert!(wrote, "section {section} should write");
        BookV2SectionRecord {
            section,
            spine: 0,
            start_page: 0,
            page_count: store.page_count().min(u16::MAX as usize) as u16,
            partial: false,
            logical_offset: store.page_anchor(0).map_or(offset, |a| a.offset),
        }
    };
    let first = write_mid_item(&mut store, 0, 0, lines);
    let mut second = write_mid_item(&mut store, 1, 10_000, 12);
    second.start_page = u32::from(first.page_count);
    let records = [first, second];
    store.set_book_index(total_pages(&records), false, &records);

    // The other spacing's build of section 0: the same start, one line short.
    store.set_layout(
        TypeSettings {
            spacing: LineSpacing::Relaxed,
            ..normal
        },
        false,
    );
    write_mid_item(&mut store, 0, 0, lines - 1);
    store.set_layout(normal, false);
    store.set_book_index(total_pages(&records), false, &records);

    let loaded = files::load_v2_section_by_global_page(&root, &OWNER, IDENTITY, 0, &mut store);
    assert!(
        !matches!(loaded, CacheLoadResult::Hit { .. }),
        "a mid-item section cut at another spacing is not this index's section 0: {loaded:?}"
    );
}

/// The saved state names its book by place, so a proven move re-keys it and
/// the next restore finds the book and its settings. The rest of the record is
/// kept.
#[test]
fn a_proven_move_re_keys_the_saved_state_that_names_the_old_place() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let was = identity_at(&OWNER);
    let now = identity_at(&NOW);
    files::write_state_file(&root, saved_state(was)).expect("state");

    assert_eq!(files::carry_app_state_for_move(&root, was, now), Ok(true));
    let carried = files::read_state_file(&root).expect("the state is still there");
    assert_eq!(carried, saved_state(now), "only the identity changed");

    // A retry finds it re-keyed already and leaves it.
    assert_eq!(files::carry_app_state_for_move(&root, was, now), Ok(false));
    assert_eq!(files::read_state_file(&root), Some(saved_state(now)));
}

/// State about another book, or no state, is left alone. A legacy record cannot
/// be built here, since the writer always writes the current version.
#[test]
fn a_proven_move_leaves_saved_state_about_anything_else_alone() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let was = identity_at(&OWNER);
    let now = identity_at(&NOW);
    assert_eq!(files::carry_app_state_for_move(&root, was, now), Ok(false));

    let other = (was.0 ^ 1, was.1);
    files::write_state_file(&root, saved_state(other)).expect("state");
    assert_eq!(files::carry_app_state_for_move(&root, was, now), Ok(false));
    assert_eq!(files::read_state_file(&root), Some(saved_state(other)));
}

/// The state names the moved book in its older generation and another book
/// in its newer one. A refused read of either side leaves the carry unable to
/// tell which it has, and it must not write what it got back as the newest:
/// the state still names the other book after every refusal point.
#[test]
fn a_one_sided_read_does_not_carry_an_older_state_over_a_newer_one() {
    let was = identity_at(&OWNER);
    let now = identity_at(&NOW);
    let other = (was.0 ^ 1, was.1);
    let mut exercised = false;
    for refusal in 0..64 {
        let disk = new_card();
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        files::write_state_file(&root, saved_state(was)).expect("older state");
        files::write_state_file(&root, saved_state(other)).expect("newer state");
        assert_eq!(files::read_state_file(&root), Some(saved_state(other)));

        disk.fault.fail_read_in.set(Some(refusal));
        let carried = files::carry_app_state_for_move(&root, was, now);
        let fired = disk.fault.fail_read_in.get().is_none();
        disk.fault.fail_read_in.set(None);
        assert_eq!(
            files::read_state_file(&root),
            Some(saved_state(other)),
            "refusal {refusal}: the newest state is kept ({carried:?})"
        );
        if !fired {
            break;
        }
        exercised = true;
    }
    assert!(exercised, "some read was refused");
}

// ---------------------------------------------------------------------------
// Old firmware's section files
// ---------------------------------------------------------------------------

/// Write `count` section files the way firmware before layout-named sections
/// named them, `S000.BIN` up, into `key`'s `SECTIONS/`. Each opens with an
/// old-version header and spans three clusters. Returns each file's whole
/// chain, first cluster included: a removal has to free all of it.
fn write_legacy_sections(
    disk: &SharedDisk,
    root: &Dir<'_>,
    key: &str,
    count: u16,
) -> Vec<Vec<embedded_sdmmc::ClusterId>> {
    write_legacy_files(root, key, count, legacy_file_bytes(disk))
        .into_iter()
        .map(|first| {
            let chain = chain_from(root, first);
            assert!(chain.len() > 2, "the file spans more than two clusters");
            chain
        })
        .collect()
}

/// Every cluster of the chain starting at `first`, walked through the driver.
fn chain_from(root: &Dir<'_>, first: embedded_sdmmc::ClusterId) -> Vec<embedded_sdmmc::ClusterId> {
    let mut chain = vec![first];
    let mut at = first;
    while let Some(next) = root.next_cluster_in_chain(at).expect("the chain walks") {
        chain.push(next);
        at = next;
    }
    chain
}

/// Whether any cluster of a recorded chain is still allocated.
fn any_allocated(root: &Dir<'_>, chain: &[embedded_sdmmc::ClusterId]) -> bool {
    chain
        .iter()
        .any(|cluster| chain_is_allocated(root, *cluster))
}

/// Two clusters and a bit, on this card's geometry.
fn legacy_file_bytes(disk: &SharedDisk) -> usize {
    2 * (fat16_geometry(disk).1 as usize) * BLOCK_BYTES + 100
}

/// [`write_legacy_sections`] at `bytes` each, returning first clusters.
fn write_legacy_files(
    root: &Dir<'_>,
    key: &str,
    count: u16,
    bytes: usize,
) -> Vec<embedded_sdmmc::ClusterId> {
    write_section_files(root, key, (0..count).map(|n| format!("S{n:03}.BIN")), bytes)
}

/// Files of `bytes` each under the given names in `key`'s `SECTIONS/`, each
/// opening with an old-version header so a restamp leaves it alone. Returns
/// first clusters.
fn write_section_files(
    root: &Dir<'_>,
    key: &str,
    names: impl Iterator<Item = String>,
    bytes: usize,
) -> Vec<embedded_sdmmc::ClusterId> {
    let book = book_dir_by_key(root, key).expect("the book directory");
    let sections = book
        .open_dir(proto::cache::CACHE_SECTIONS_DIR)
        .expect("the sections directory");
    let mut body = vec![0x5Au8; bytes];
    body[..4].copy_from_slice(&proto::cache::CACHE_MAGIC.to_le_bytes());
    body[4..6].copy_from_slice(&0x1Au16.to_le_bytes());
    names
        .map(|name| {
            let file = sections
                .open_file_in_dir(name.as_str(), Mode::ReadWriteCreateOrTruncate)
                .expect("section file creates");
            file.write(&body).expect("section write");
            file.close().expect("section close");
            cluster_of(&sections, &name).expect("the file is there")
        })
        .collect()
}

/// The names a full book takes under `layout`, ordinals `from` up to the cap.
fn layout_names(layout: u8, from: u16) -> impl Iterator<Item = String> {
    (from..MAX_BOOK_SECTIONS as u16).map(move |ordinal| {
        let mut name = heapless::String::<{ proto::cache::CACHE_SECTION_FILE_BYTES }>::new();
        proto::cache::section_file_name(layout, ordinal, &mut name);
        name.as_str().into()
    })
}

/// How many files `key`'s `SECTIONS/` holds.
fn section_file_count(root: &Dir<'_>, key: &str) -> usize {
    let Some(book) = book_dir_by_key(root, key) else {
        return 0;
    };
    let Ok(sections) = book.open_dir(proto::cache::CACHE_SECTIONS_DIR) else {
        return 0;
    };
    let mut count = 0;
    sections
        .iterate_dir(|entry| {
            if !entry.attributes.is_directory() {
                count += 1;
            }
            core::ops::ControlFlow::Continue(())
        })
        .expect("iterate");
    count
}

/// The legacy-shaped names in `key`'s `SECTIONS/`.
fn legacy_names_under(root: &Dir<'_>, key: &str) -> Vec<String> {
    let Some(book) = book_dir_by_key(root, key) else {
        return Vec::new();
    };
    let Ok(sections) = book.open_dir(proto::cache::CACHE_SECTIONS_DIR) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    sections
        .iterate_dir(|entry| {
            let name = entry.name.to_string();
            if proto::cache::is_legacy_section_file(&name) {
                names.push(name);
            }
            core::ops::ControlFlow::Continue(())
        })
        .expect("iterate");
    names
}

/// A book cached before layout-named sections keeps `S000.BIN`..`S045.BIN`
/// beside the current set. A finished build's prune runs as a writer and frees
/// them with their chains, and leaves the current layout and names that are not
/// section files alone.
#[test]
fn a_finished_build_reclaims_old_firmware_sections() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();

    let records = build_book(&root, &mut store, 4);
    let legacy = write_legacy_sections(&disk, &root, KEY, 46);
    write_stray_file(&root, "NOTES.TXT");
    write_stray_file(&root, "S12.BIN");
    assert_eq!(legacy_names_under(&root, KEY).len(), 46);

    let pages = total_pages(&records);
    store.begin_book_load();
    let outcome = publish::publish_book_cache(
        &root, &OWNER, IDENTITY, 0, &mut store, &records, pages, false, 0,
    );
    assert_eq!(outcome, BookPublishOutcome::Ready);
    store.finish_book_load(0, 0, BookLoadStatus::Ready);

    assert_eq!(
        legacy_names_under(&root, KEY),
        Vec::<String>::new(),
        "the old firmware's sections are gone"
    );
    for chain in &legacy {
        assert!(
            !any_allocated(&root, chain),
            "a legacy chain is still allocated: deleted without reclaiming"
        );
    }
    assert!(sections_still_on_card(&root, 4), "the current layout stays");
    assert!(
        file_in_sections_dir(&root, "NOTES.TXT") && file_in_sections_dir(&root, "S12.BIN"),
        "names that are not old section files stay"
    );
    assert_loads_under(&root, &OWNER, IDENTITY, pages, records[3].start_page);
}

/// A carry frees old firmware's sections rather than moving them: they arrive
/// nowhere, their chains are free, and the current set moves as before.
#[test]
fn a_carry_reclaims_old_firmware_sections_rather_than_moving_them() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let (records, pages) = published_book(&root, &mut store);
    let legacy = write_legacy_sections(&disk, &root, KEY, 46);
    let before = carried_clusters(&root, KEY);

    let carried = files::carry_pagination(
        &root,
        &OWNER,
        &NOW,
        hashed(b"the book"),
        IDENTITY,
        identity_at(&NOW),
    )
    .expect("the carry is not refused")
    .expect("there was something to carry");
    assert_eq!(
        carried,
        files::CarriedPagination {
            moved: 5,
            unlinked: 0,
            restamped: 4,
            reclaimed: 46
        },
        "the current set moved and the old one was freed"
    );
    assert_eq!(legacy_names_under(&root, KEY), Vec::<String>::new());
    assert_eq!(
        legacy_names_under(&root, NOW.key),
        Vec::<String>::new(),
        "nothing old was carried"
    );
    for chain in &legacy {
        assert!(!any_allocated(&root, chain), "a legacy chain leaked");
    }
    assert_eq!(carried_clusters(&root, NOW.key), before);
    assert_loads_under(&root, &NOW, identity_at(&NOW), pages, records[2].start_page);
    assert!(!marker_present(&root, KEY, FORWARD_MARKER));
    assert!(!marker_present(&root, NOW.key, BACK_MARKER));
}

/// Fail each write of a carry that frees old sections, as a refused write and
/// as power loss, then remount and retry. The retry finishes: no old name under
/// either key, every old chain free, no twins or markers, the book loads.
#[test]
fn a_carry_cut_while_reclaiming_old_sections_is_finished_by_the_retry() {
    // More than one listing batch, beside the three current sections.
    const LEGACY: u16 = 20;
    for cut in [false, true] {
        let mut refusals = 0usize;
        let mut probe = 0u32;
        loop {
            let disk = new_card();
            let pages;
            let last_page;
            let legacy;
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                let mut store = new_store();
                let (records, total) = published_book(&root, &mut store);
                pages = total;
                last_page = records[2].start_page;
                legacy = write_legacy_sections(&disk, &root, KEY, LEGACY);

                let base = disk.writes.get();
                arm_write_fault(&disk, base, probe, cut);
                let first = files::carry_pagination(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                );
                if !write_fault_fired(&disk, base, probe, cut) {
                    assert!(
                        matches!(first, Ok(Some(_))),
                        "cut {cut} probe {probe}: fewer writes than the probe, so the carry finished"
                    );
                    break;
                }
                if first.is_err() {
                    refusals += 1;
                }
            }
            {
                let mgr = open_mgr(&disk);
                let root = open_root(&mgr);
                files::carry_pagination(
                    &root,
                    &OWNER,
                    &NOW,
                    hashed(b"the book"),
                    IDENTITY,
                    identity_at(&NOW),
                )
                .unwrap_or_else(|denied| {
                    panic!("cut {cut} probe {probe}: the retry was refused: {denied:?}")
                });
                for key in [KEY, NOW.key] {
                    assert_eq!(
                        legacy_names_under(&root, key),
                        Vec::<String>::new(),
                        "cut {cut} probe {probe}: an old name is left under {key}"
                    );
                    assert_eq!(
                        broken_chains_under(&disk, &root, key),
                        Vec::<String>::new(),
                        "cut {cut} probe {probe}: a chain under {key} was freed"
                    );
                }
                // A removal cut partway can leak part of its own chain (see
                // `remove_file_reclaiming_clusters`), and the carry stops at
                // the first failure, so one file at most.
                let leaked = legacy
                    .iter()
                    .filter(|chain| any_allocated(&root, chain))
                    .count();
                assert!(
                    leaked <= 1,
                    "cut {cut} probe {probe}: {leaked} legacy chains leaked"
                );
                assert_eq!(twin_pairs(&root), 0, "cut {cut} probe {probe}");
                assert!(!marker_present(&root, KEY, FORWARD_MARKER));
                assert!(!marker_present(&root, NOW.key, BACK_MARKER));
                for cluster in carried_clusters(&root, NOW.key).into_iter().flatten() {
                    assert!(
                        chain_is_allocated(&root, cluster),
                        "cut {cut} probe {probe}: a carried chain was freed"
                    );
                }
                assert_loads_under(&root, &NOW, identity_at(&NOW), pages, last_page);
            }
            probe += 1;
            assert!(
                probe < 400,
                "the carry made more writes than the sweep covers"
            );
        }
        assert!(
            refusals > 0,
            "cut {cut}: no write in the carry could be failed"
        );
    }
}

/// A carry cut by older firmware, which moved old sections like any other,
/// can leave one under both keys on one chain. The retry unlinks the departed
/// name rather than freeing the chain, and the destination's prune frees it.
#[test]
fn an_old_section_a_cut_carry_left_under_both_keys_is_unlinked_then_pruned() {
    let bytes = legacy_file_bytes(&new_card());
    let setup = move |root: &Dir<'_>, store: &mut ReaderStore| {
        published_book(root, store);
        write_legacy_files(root, KEY, 3, bytes);
    };
    let disk = torn_carry_where(&setup, &|root| {
        marker_present(root, KEY, FORWARD_MARKER)
            && marker_present(root, NOW.key, BACK_MARKER)
            && legacy_names_under(root, KEY).len() == 3
            && book_dir_by_key(root, NOW.key)
                .is_some_and(|book| book.open_dir(proto::cache::CACHE_SECTIONS_DIR).is_ok())
    });
    let twin;
    {
        let mgr = open_mgr(&disk);
        let root = open_root(&mgr);
        let from = book_dir_by_key(&root, KEY)
            .expect("the departed directory")
            .open_dir(proto::cache::CACHE_SECTIONS_DIR)
            .expect("its sections");
        let to = book_dir_by_key(&root, NOW.key)
            .expect("the destination")
            .open_dir(proto::cache::CACHE_SECTIONS_DIR)
            .expect("its sections");
        from.link_file_in_dir("S001.BIN", &to, "S001.BIN")
            .expect("older firmware's cut move leaves the name under both");
        let first = cluster_of(&from, "S001.BIN").expect("the departed name");
        assert_eq!(cluster_of(&to, "S001.BIN"), Some(first));
        twin = chain_from(&root, first);
        assert!(twin.len() > 1, "the file spans more than one cluster");
    }
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    files::carry_pagination(
        &root,
        &OWNER,
        &NOW,
        hashed(b"the book"),
        IDENTITY,
        identity_at(&NOW),
    )
    .expect("the retry is not refused");
    assert_eq!(legacy_names_under(&root, KEY), Vec::<String>::new());
    assert_eq!(
        legacy_names_under(&root, NOW.key),
        vec!["S001.BIN".to_string()],
        "the departed twin was unlinked, so the destination's name stands"
    );
    assert!(
        twin.iter()
            .all(|cluster| chain_is_allocated(&root, *cluster)),
        "and its chain was not freed"
    );
    for key in [KEY, NOW.key] {
        assert_eq!(broken_chains_under(&disk, &root, key), Vec::<String>::new());
        for cluster in all_clusters_under(&root, key) {
            assert!(
                chain_is_allocated(&root, cluster),
                "a name under {key} points at a freed chain"
            );
        }
    }
    assert_eq!(twin_pairs(&root), 0);

    // The next finished build under the new key frees it.
    let pruned = files::prune_orphan_sections(&root, &NOW, default_layout_key(), 3);
    assert_eq!(pruned, 1);
    assert_eq!(legacy_names_under(&root, NOW.key), Vec::<String>::new());
    assert!(!any_allocated(&root, &twin), "the chain is free now");
    let mut store = new_store();
    assert_eq!(
        files::load_v2_book_index(&root, &NOW, identity_at(&NOW), &mut store),
        files::BookIndexLoadResult::Hit { unfinished: false }
    );
}

/// The carry settles a directory at its full size: a whole book under each
/// resident layout, plus the old firmware's set, which no layout counts. One
/// legacy name past the two layouts' budget used to leave the carry refused.
#[test]
fn a_carry_settles_two_full_layouts_and_the_old_firmware_set() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    let (records, pages) = published_book(&root, &mut store);
    let layout = default_layout_key();
    let other = layout.wrapping_add(1);
    // The fixture's three sections fill ordinals 0..3; the rest of this layout
    // and all of the other one are plain files a restamp leaves alone.
    let filler = write_section_files(
        &root,
        KEY,
        layout_names(layout, 3).chain(layout_names(other, 0)),
        100,
    );
    let legacy = write_legacy_files(&root, KEY, 1, 100);
    let current = MAX_BOOK_SECTIONS * files::MAX_RESIDENT_LAYOUTS;
    assert_eq!(section_file_count(&root, KEY), current + 1);

    let carried = files::carry_pagination(
        &root,
        &OWNER,
        &NOW,
        hashed(b"the book"),
        IDENTITY,
        identity_at(&NOW),
    )
    .expect("the carry is not refused at the directory's full size")
    .expect("there was something to carry");
    assert_eq!(
        carried,
        files::CarriedPagination {
            moved: (5 + filler.len()) as u16,
            unlinked: 0,
            restamped: 4,
            reclaimed: 1
        }
    );
    assert_eq!(
        section_file_count(&root, KEY),
        0,
        "the departed directory emptied"
    );
    assert_eq!(
        section_file_count(&root, NOW.key),
        current,
        "every current name arrived"
    );
    assert_eq!(legacy_names_under(&root, NOW.key), Vec::<String>::new());
    assert!(
        !chain_is_allocated(&root, legacy[0]),
        "the old file's chain is free"
    );
    assert!(!marker_present(&root, KEY, FORWARD_MARKER));
    assert!(!marker_present(&root, NOW.key, BACK_MARKER));
    assert_loads_under(&root, &NOW, identity_at(&NOW), pages, records[2].start_page);
}

/// One finished build's prune clears a layout's whole orphan tail and the old
/// firmware's set together, past what a budget for one population covers.
#[test]
fn a_finished_build_prunes_a_full_orphan_tail_and_the_old_firmware_set() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    build_book(&root, &mut store, 4);
    let layout = default_layout_key();
    let orphans = write_section_files(&root, KEY, layout_names(layout, 4), 100);
    let legacy = write_legacy_files(&root, KEY, 46, 100);
    assert_eq!(
        section_file_count(&root, KEY),
        4 + orphans.len() + legacy.len()
    );

    let pruned = files::prune_orphan_sections(&root, &OWNER, layout, 4);
    assert_eq!(
        pruned,
        orphans.len() + legacy.len(),
        "everything eligible went in one prune"
    );
    assert_eq!(section_file_count(&root, KEY), 4, "the kept sections stand");
    assert!(sections_still_on_card(&root, 4));
    for cluster in orphans.iter().chain(&legacy) {
        assert!(
            !chain_is_allocated(&root, *cluster),
            "a pruned chain leaked"
        );
    }
}

/// Sequential refills of subsequent pages in a large folder reuse the sort cursor
/// preserved across `ensure_page` calls in ReaderStore, so a late page costs approximately
/// one directory walk rather than one walk per preceding 16 rows.
#[test]
fn sequential_page_refills_cost_one_directory_scan_each() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shelf(&root, 80);
    let mut store = in_last_folder(&root);

    // Scroll through selections, observing that inside window reads 0 and boundary refills cost ~1 walk.
    let mut refill_reads = Vec::new();
    for sel in 16..=70 {
        disk.reads.set(0);
        let touched = reader_cache::browse::ensure_page(&mut store, &root, sel, true);
        if touched {
            let r = disk.reads.get();
            refill_reads.push(r);
        } else {
            assert_eq!(
                disk.reads.get(),
                0,
                "inside loaded window touches no blocks"
            );
        }
    }

    // We should have hit multiple window boundary refills while scrolling from 16 to 70.
    assert!(
        refill_reads.len() >= 4,
        "scrolling across 50+ rows triggers multiple refills"
    );
    let first = refill_reads[0];
    assert!(first > 0, "refill touches disk");

    // Every refill must cost approximately one directory walk (~same as first refill),
    // NOT proportional to preceding rows.
    for (i, &r) in refill_reads.iter().enumerate() {
        assert!(
            r <= first + 2,
            "refill #{i} read {r} blocks vs {first} for first refill; \
             late page must cost ~1 directory scan, not rescan preceding rows"
        );
    }
}

#[test]
fn held_button_keeps_the_rendered_library_page_resident_until_release() {
    use app_core::buttons::{HardwareButton, StableButton, StableEvent};
    use app_core::{AppView, Button, DisplayOrientation, InputEvent, ReaderState, ReducerContext};

    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shuffled_books(&root, 40);

    for orientation in [
        DisplayOrientation::PortraitButtonsLeft,
        DisplayOrientation::LandscapeButtonsBottom,
    ] {
        let portrait = app_core::is_portrait(orientation);
        let rows = app_core::library_visible_rows(portrait);
        let mut store = in_last_folder(&root);
        let mut state = ReaderState::boot();
        state.view = AppView::Library;
        state.orientation = orientation;
        state.library_count = store.browse().count();
        let mut button = StableButton::<false>::new();
        let ctx = ReducerContext::new(1, 1);
        let mut refilled = false;

        for tick in 0..140 {
            // The third repeat crosses a resident window. Release before the
            // fourth and leave the polls running past its scheduled tick.
            let reading = (tick < 100).then_some(HardwareButton::Right);
            let event = match button.update(reading) {
                Some(StableEvent::Pressed(_)) => InputEvent::button(Button::Next),
                Some(StableEvent::Repeated(_)) => InputEvent::ButtonRepeat {
                    button: Button::Next,
                    battery_percent: 77,
                },
                None => continue,
            };
            state = state.apply_input(ctx, event);
            refilled |=
                reader_cache::browse::ensure_page(&mut store, &root, state.selection, portrait);
            let start = (usize::from(state.selection) / rows) * rows;
            for row in start..(start + rows).min(40) {
                assert_eq!(
                    store.folder_row(row).unwrap().name.as_str(),
                    std::format!("Book {row:03}.epub")
                );
            }
        }

        assert!(refilled, "hold crossed a resident window");
        assert_eq!(usize::from(state.selection), 1 + 3 * rows);
    }
}

/// A page behind the resident one seeks from the nearest row it knows rather
/// than from the top of a sorted region: one walk to find where it starts,
/// one to fill, however deep it lands. A page that reaches the end of the
/// folder is its last rows, read in one walk, so wrapping from the first row
/// to the last costs one.
#[test]
fn wrapping_costs_one_directory_walk_and_scrolling_back_two() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shuffled_books(&root, 120);
    let mut store = in_last_folder(&root);
    let last = store.browse().count() - 1;
    assert_eq!(last, 119);

    // One walk: the next page, seeking from the row before it.
    disk.reads.set(0);
    assert!(reader_cache::browse::ensure_page(
        &mut store, &root, 16, true
    ));
    let walk = disk.reads.get();

    let shows = |store: &ReaderStore, row: usize| {
        store
            .folder_row(row)
            .map(|resident| resident.name.as_str().to_owned())
    };
    disk.reads.set(0);
    assert!(reader_cache::browse::ensure_page(
        &mut store, &root, last, true
    ));
    let wrapped = disk.reads.get();
    assert!(
        wrapped <= walk + 2,
        "wrapping to the last row read {wrapped} blocks against {walk} for one walk",
    );
    assert_eq!(shows(&store, 119).as_deref(), Some("Book 119.epub"));

    for selection in (80..last).rev() {
        disk.reads.set(0);
        if !reader_cache::browse::ensure_page(&mut store, &root, selection, true) {
            continue;
        }
        let read = disk.reads.get();
        assert!(
            read <= 2 * walk + 2,
            "scrolling back to {selection} read {read} blocks against {walk} for one walk",
        );
        let top = ui::render::library_scroll_start(usize::from(selection), 120, true);
        assert_eq!(
            shows(&store, top),
            Some(std::format!("Book {top:03}.epub")),
            "the page scrolled back to shows the row it is at",
        );
    }
}

/// Going up finds the folder it left in the walk that counts the parent, and
/// reads the page around it from there: a return to the middle of 200
/// folders costs the count and two walks for the page.
#[test]
fn leaving_a_folder_finds_it_in_the_walk_that_counts_the_parent() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shuffled_shelves(&root, 200);
    let mut store = in_last_folder(&root);
    disk.reads.set(0);
    assert!(reader_cache::browse::ensure_page(
        &mut store, &root, 16, true
    ));
    let walk = disk.reads.get();
    assert!(reader_cache::browse::ensure_page(
        &mut store, &root, 100, true
    ));
    let name = |store: &ReaderStore| {
        store
            .folder_row(100)
            .map(|row| row.name.as_str().to_owned())
    };
    assert_eq!(name(&store).as_deref(), Some("Shelf 100"));
    assert!(matches!(
        reader_cache::browse::choose_row(&mut store, &root, 100, true),
        reader_cache::browse::RowChoice::Entered(_)
    ));

    disk.reads.set(0);
    let left = reader_cache::browse::leave_folder(&mut store, &root, true).expect("leaves");
    let read = disk.reads.get();
    assert_eq!(left.selection, 100);
    assert_eq!(name(&store).as_deref(), Some("Shelf 100"));
    assert!(
        read <= 3 * walk + 4,
        "leaving read {read} blocks against {walk} for one walk",
    );
}

/// Going up lands on the folder by name, not on the row it was entered from:
/// a folder added above it while the reader was inside moves it down one.
#[test]
fn leaving_lands_on_the_folder_by_name_after_the_parent_shifted() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let shelves = seed_shuffled_shelves(&root, 40);
    let mut store = in_last_folder(&root);
    assert!(reader_cache::browse::ensure_page(
        &mut store, &root, 30, true
    ));
    assert!(matches!(
        reader_cache::browse::choose_row(&mut store, &root, 30, true),
        reader_cache::browse::RowChoice::Entered(_)
    ));
    shelves.make_dir_in_dir_lfn("Shelf 000a").expect("mkdir");

    let left = reader_cache::browse::leave_folder(&mut store, &root, true).expect("leaves");
    assert_eq!(left.count, 41);
    assert_eq!(left.selection, 31, "one row down, where the name now sorts");
    assert_eq!(
        store.folder_row(31).map(|row| row.name.as_str()),
        Some("Shelf 030")
    );
}

/// A pick moves this side's selection to the row pressed, so a plain relist
/// of the folder afterwards, with nothing ranked, still lands on the book.
#[test]
fn a_pick_puts_the_selection_on_the_row_pressed() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shuffled_books(&root, 40);
    let mut store = in_last_folder(&root);
    assert!(reader_cache::browse::ensure_page(
        &mut store, &root, 30, true
    ));
    assert!(matches!(
        reader_cache::browse::choose_row(&mut store, &root, 30, true),
        reader_cache::browse::RowChoice::Book { .. }
    ));
    assert_eq!(store.browse().selection(), 30);

    store.clear_catalog();
    let listed = reader_cache::browse::list_here(&mut store, &root, true).expect("relists");
    assert_eq!(listed.selection, 30);
    assert_eq!(
        store.folder_row(30).map(|row| row.name.as_str()),
        Some("Book 030.epub")
    );
}

/// A relist that comes back on a book by name ranks it in the walk that
/// counts the folder and reads its page from there. A book in the middle of
/// 200 costs the count and two walks for its page, where seeking to it from
/// an end of its region costs a walk per 16 rows passed.
#[test]
fn relisting_on_a_book_deep_in_a_folder_costs_three_directory_walks() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shuffled_books(&root, 200);
    let mut store = in_last_folder(&root);
    disk.reads.set(0);
    assert!(reader_cache::browse::ensure_page(
        &mut store, &root, 16, true
    ));
    let walk = disk.reads.get();
    // The rescan that replaced the catalog took the page with it.
    store.clear_catalog();
    let fiction_path = proto::library_path::LibraryPath::root()
        .child("Fiction")
        .expect("path");
    let book = fiction_path.child("Book 100.epub").expect("path");

    disk.reads.set(0);
    let listed = reader_cache::browse::relist_on_book(
        &mut store,
        &root,
        true,
        proto::library_path::BookRoot::Library,
        &book,
    )
    .expect("relists");
    let read = disk.reads.get();
    assert_eq!(listed.selection, 100, "the cursor is on the book");
    assert_eq!(store.browse().selection(), 100);
    assert_eq!(
        store.folder_row(100).map(|row| row.name.as_str()),
        Some("Book 100.epub")
    );
    assert!(
        read <= 3 * walk + 4,
        "relisting on the book read {read} blocks against {walk} for one walk",
    );

    // A book this folder does not hold leaves the cursor where it was.
    let elsewhere = proto::library_path::LibraryPath::root()
        .child("Book 007.epub")
        .expect("path");
    let listed = reader_cache::browse::relist_on_book(
        &mut store,
        &root,
        true,
        proto::library_path::BookRoot::Library,
        &elsewhere,
    )
    .expect("relists");
    assert_eq!(listed.selection, 100);
}

/// A section built before the opening style was taken from the line's start
/// stored the style of the line's first emphasis. Loading it draws each line
/// from the style its text opens in, not from that record.
#[test]
fn a_cached_line_draws_from_the_style_its_text_opens_in() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    let mut store = new_store();
    files::ensure_v2_cache_dirs(&root, &OWNER).expect("cache dirs");

    let marker = |style| {
        let mut run = String::new();
        run.push(layout::STYLE_MARKER);
        run.push(layout::style_marker_code(style));
        run
    };
    let plain_opening = format!(
        "Plain words {}stressed {}after.",
        marker(FontStyle::Italic),
        marker(FontStyle::Regular)
    );
    let emphasis_opening = format!("{}Stressed opening.", marker(FontStyle::Bold));
    store.clear_lines();
    // Pushed with the styles an older build recorded: the first marker's.
    for (n, (line, recorded)) in [
        (&plain_opening, FontStyle::Italic),
        (&emphasis_opening, FontStyle::Bold),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(store.push_line_block(
            line,
            recorded,
            TextRole::Body,
            TextAlign::Left,
            true,
            proto::anchor::ContentAnchor::at(0, n as u32 * 40),
        ));
    }
    layout::rebuild_page_index(&mut store);
    store.set_cached_spine(0);
    store.set_section_ends_spine(true);
    let page_count = store.page_count() as u16;
    assert!(files::with_v2_sections_dir(&root, &OWNER, |sections| {
        files::write_v2_section_cache_in(sections.expect("sections dir"), IDENTITY, 0, &store)
    }));
    let records = [BookV2SectionRecord {
        section: 0,
        spine: 0,
        start_page: 0,
        page_count,
        partial: false,
        logical_offset: 0,
    }];
    assert!(files::write_v2_book_index(
        &root,
        &OWNER,
        IDENTITY,
        u32::from(page_count),
        &records,
        &store,
        false,
        0,
    ));

    let mut loaded = new_store();
    loaded.begin_book_load();
    loaded.set_book_index(u32::from(page_count), false, &records);
    loaded.finish_book_load(0, 0, BookLoadStatus::Ready);
    assert!(matches!(
        files::load_v2_section_by_global_page(&root, &OWNER, IDENTITY, 0, &mut loaded),
        CacheLoadResult::Hit { .. }
    ));
    let styles: Vec<FontStyle> = (0..2)
        .map(|i| ui::reading::ReadingBlocks::block_style(&*loaded, i))
        .collect();
    assert_eq!(styles, [FontStyle::Regular, FontStyle::Bold]);
}

#[test]
fn ensure_viewport_page_loads_aligned_non_zero_window_and_skips_hit() {
    let disk = new_card();
    let mgr = open_mgr(&disk);
    let root = open_root(&mgr);
    seed_shuffled_books(&root, 25);
    let mut store = in_last_folder(&root);

    disk.reads.set(0);
    assert!(reader_cache::browse::ensure_viewport_page(
        &mut store, &root, 10, 5, 10
    ));
    assert!(disk.reads.get() > 0, "miss must read page from card");
    assert!(store.folder_covers(10, 5));
    assert!(store.folder_row(10).is_some());
    assert!(store.folder_row(14).is_some());

    // Cache hit on the covered slice avoids card reads completely.
    disk.reads.set(0);
    assert!(!reader_cache::browse::ensure_viewport_page(
        &mut store, &root, 10, 5, 10
    ));
    assert_eq!(disk.reads.get(), 0, "covered viewport must not read card");

    // A misaligned or out-of-window `selection` still loads the requested
    // viewport `start..start + visible_rows` directly rather than recentering.
    disk.reads.set(0);
    assert!(reader_cache::browse::ensure_viewport_page(
        &mut store, &root, 0, 5, 0
    ));
    assert!(store.folder_covers(0, 5));
    assert!(reader_cache::browse::ensure_viewport_page(
        &mut store, &root, 10, 10, 0
    ));
    assert!(store.folder_covers(10, 10));
    assert!(store.folder_row(10).is_some());
    assert!(store.folder_row(19).is_some());

    // Requests exceeding LIBRARY_WINDOW are refused before touching the card
    // and preserve the existing cached window.
    disk.reads.set(0);
    assert!(!reader_cache::browse::ensure_viewport_page(
        &mut store,
        &root,
        0,
        reader_cache::store::LIBRARY_WINDOW + 1,
        0,
    ));
    assert_eq!(disk.reads.get(), 0, "oversized viewport must not read card");
    assert!(store.folder_covers(10, 10));

    // Partial tail page in a 23-row folder: start = 20, visible_rows = 10,
    // selection = 22 must load only the remaining 3 rows (20..23).
    let disk23 = new_card();
    let mgr23 = open_mgr(&disk23);
    let root23 = open_root(&mgr23);
    seed_shuffled_books(&root23, 23);
    let mut store23 = in_last_folder(&root23);
    disk23.reads.set(0);
    assert!(reader_cache::browse::ensure_viewport_page(
        &mut store23,
        &root23,
        20,
        10,
        22
    ));
    assert!(disk23.reads.get() > 0);
    assert!(store23.folder_covers(20, 3));
    assert!(store23.folder_row(20).is_some());
    assert!(store23.folder_row(22).is_some());
}
