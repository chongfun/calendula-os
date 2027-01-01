//! A device on the host: the storage task over a FAT image in RAM, and the
//! app's reducer over the events it sends, wired the way `fw/src/tasks/app.rs`
//! and `fw/src/tasks/display.rs` wire them.
//!
//! Only the card survives a power cycle. [`Device::sleep`] flushes what the
//! firmware flushes before deep sleep, [`Device::wake`] starts everything
//! fresh over the same card, and [`Card::rename`] is a computer moving a book
//! in between.

#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use app_core::storage_loop::{Drained, SleepAction, SleepRefusal, SleepSequence};
use app_core::{
    library_action_command_for_transition, library_browse_command_for_transition,
    storage_command_for_transition, AppView, Button, InputEvent, LibraryEvent, ReaderState,
    ReducerContext, RenderKind, RenderRequest, StorageCommand, SyncSession,
};
use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, Directory, Mode, VolumeIdx, VolumeManager,
};
use reader_cache::store::ReaderStore;
use storage::book_build::ReaderCacheScratch;
use storage::card::{Root, SessionError, StaticTime};
use storage::custom_font::MetricCache;
use storage::progress::{ProgressSink, Silent};
use storage::task::{Host, OwedRescan, StorageTask};

// ---------------------------------------------------------------------------
// The card
// ---------------------------------------------------------------------------

const BLOCK_BYTES: usize = 512;
const DISK_BLOCKS: u32 = 64 * 1024;
const PART_START_BLOCK: u32 = 64;

#[derive(Debug)]
pub struct DiskError;

impl core::fmt::Display for DiskError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "disk error")
    }
}

impl std::error::Error for DiskError {}

type MagicReadArm = Option<([u8; 4], u32)>;

/// Signatures in the content cache and the stored XHTML of test EPUBs.
#[derive(Clone, Copy, Default)]
pub struct BookReads {
    pub content: bool,
    pub section: bool,
    pub epub: bool,
}

/// Reads the card has answered, split by what they were for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadSplit {
    /// Sectors read from either copy of the FAT. Each is a command of its own.
    pub fat: u32,
    /// Read commands for everything else.
    pub other_calls: u32,
    /// Blocks those commands read.
    pub other_blocks: u32,
}

impl ReadSplit {
    /// Every read command.
    pub fn calls(self) -> u32 {
        self.fat + self.other_calls
    }
}

/// An SD card's blocks in RAM, shared between the device and the computer
/// that edits it while the device is off.
#[derive(Clone)]
pub struct Disk {
    bytes: Rc<RefCell<Vec<u8>>>,
    writes: Rc<Cell<u64>>,
    /// The blocks both copies of the FAT occupy, to split `reads` by.
    fat_blocks: (u32, u32),
    reads: Rc<Cell<ReadSplit>>,
    section_header_writes: Rc<Cell<u64>>,
    refuse_writes: Rc<Cell<u32>>,
    refuse_reads: Rc<Cell<u32>>,
    fail_after: Rc<Cell<Option<u32>>>,
    land_failing: Rc<Cell<bool>>,
    fail_once: Rc<Cell<bool>>,
    failed: Rc<Cell<bool>>,
    read_fault: Rc<Cell<Option<u32>>>,
    book_reads: Rc<Cell<Option<BookReads>>>,
    epub_archive_ranges: Rc<RefCell<Vec<(usize, usize)>>>,
    read_failed: Rc<Cell<bool>>,
    refuse_read_in: Rc<Cell<Option<u32>>>,
    last_refused_read: Rc<Cell<Option<(u32, u32)>>>,
    watch_read_range: Rc<Cell<Option<(usize, usize)>>>,
    watched_reads: Rc<Cell<u32>>,
    reads_before_watched: Rc<Cell<u32>>,
    refuse_write_magic: Rc<Cell<Option<[u8; 4]>>>,
    refuse_read_magic: Rc<Cell<Option<[u8; 4]>>>,
    refuse_read_magic_skip: Rc<Cell<u32>>,
    arm_read_magic_after_write: Rc<Cell<MagicReadArm>>,
}

impl Disk {
    /// Blocks written since the card was made, to check that nothing was
    /// rebuilt without relying on log lines.
    pub fn writes(&self) -> u64 {
        self.writes.get()
    }

    /// Count the reads `operation` makes, FAT sectors apart from the rest.
    pub fn count_reads(&self, operation: impl FnOnce()) -> ReadSplit {
        self.reads.set(ReadSplit::default());
        operation();
        self.reads.get()
    }

    /// Writes of a section-cache header, not book-index or progress writes.
    pub fn section_header_writes(&self) -> u64 {
        self.section_header_writes.get()
    }

    /// Refuse the next `count` write commands, landing nothing, as a card
    /// with a passing fault does. Also lifts [`Self::fail_after_writes`].
    pub fn refuse_next_writes(&self, count: u32) {
        self.refuse_writes.set(count);
        self.fail_after.set(None);
    }

    /// Refuse the next `count` read commands, as a card that will not mount does.
    pub fn refuse_next_reads(&self, count: u32) {
        self.refuse_reads.set(count);
    }

    /// Land the next `count` write commands, then refuse every one after,
    /// as a card that fails partway through a scan does.
    pub fn fail_after_writes(&self, count: u32) {
        self.refuse_writes.set(0);
        self.fail_after.set(Some(count));
        self.land_failing.set(false);
        self.fail_once.set(false);
        self.failed.set(false);
    }

    /// Land the next `count` write commands, then refuse one, landing
    /// nothing, as a card with a passing fault does. Writes after that one
    /// land normally.
    pub fn refuse_write_after(&self, count: u32) {
        self.fail_after_writes(count);
        self.fail_once.set(true);
    }

    /// Land the next `count` write commands, then land one more and report it
    /// failed, as a card whose busy wait fails after it took the data does.
    /// Writes after that one land normally.
    pub fn land_then_fail_after(&self, count: u32) {
        self.fail_after_writes(count);
        self.land_failing.set(true);
    }

    /// Whether a write has failed since the last fault was set.
    pub fn failed(&self) -> bool {
        self.failed.get()
    }

    /// Once a write has failed, answer `count` more reads and then refuse
    /// one, as a card still faulting does. Reads after that answer normally.
    pub fn refuse_read_after_the_failed_write(&self, count: u32) {
        self.read_fault.set(Some(count));
        self.read_failed.set(false);
    }

    /// Whether the read fault fired.
    pub fn read_failed(&self) -> bool {
        self.read_failed.get()
    }

    /// Refuse one read command, after letting `reads` more through, as a card
    /// with a passing fault does. `None` disarms it.
    pub fn refuse_read_in(&self, reads: Option<u32>) {
        self.refuse_read_in.set(reads);
        self.last_refused_read.set(None);
    }

    /// Block range `(start_block, block_count)` of the read refused by
    /// [`Self::refuse_read_in`], if one fired since it was armed.
    pub fn last_refused_read_blocks(&self) -> Option<(u32, u32)> {
        self.last_refused_read.get()
    }

    /// Count block reads overlapping `range` (`[start, end)` byte offsets
    /// into the card image). `None` disarms the watch.
    pub fn watch_reads_in(&self, range: Option<(usize, usize)>) {
        self.watch_read_range.set(range);
        self.watched_reads.set(0);
        self.reads_before_watched.set(0);
    }

    /// Reads overlapping the range armed by [`Self::watch_reads_in`].
    pub fn watched_reads(&self) -> u32 {
        self.watched_reads.get()
    }

    /// Reads let through between [`Self::watch_reads_in`] and the first one
    /// in its range. [`Self::refuse_read_in`] takes this count to refuse it.
    pub fn reads_before_watched(&self) -> u32 {
        self.reads_before_watched.get()
    }

    /// Byte offset of the first sector-aligned contiguous occurrence of
    /// `needle` in the card image.
    pub fn find_aligned_bytes(&self, needle: &[u8]) -> Option<usize> {
        if needle.is_empty() {
            return None;
        }
        let bytes = self.bytes.borrow();
        let head = &needle[..needle.len().min(BLOCK_BYTES)];
        for start in (0..bytes.len()).step_by(BLOCK_BYTES) {
            if bytes[start..].starts_with(head) && bytes[start..].starts_with(needle) {
                return Some(start);
            }
        }
        None
    }

    /// Whether the armed read refusal is still waiting for its read.
    pub fn read_refusal_armed(&self) -> bool {
        self.refuse_read_in.get().is_some()
    }

    /// Refuse any write whose block payload begins with `magic`.
    pub fn refuse_writes_with_magic(&self, magic: Option<[u8; 4]>) {
        self.refuse_write_magic.set(magic);
    }

    /// Observe reads overlapping `ranges` (byte offsets into the card image)
    /// without injecting card faults.
    pub fn trace_book_reads_in(
        &self,
        ranges: Vec<(usize, usize)>,
        operation: impl FnOnce(),
    ) -> BookReads {
        struct TraceGuard<'a> {
            disk: &'a Disk,
            prev_ranges: Vec<(usize, usize)>,
            prev_reads: Option<BookReads>,
        }
        impl Drop for TraceGuard<'_> {
            fn drop(&mut self) {
                *self.disk.epub_archive_ranges.borrow_mut() =
                    core::mem::take(&mut self.prev_ranges);
                self.disk.book_reads.set(self.prev_reads);
            }
        }
        let prev_ranges = core::mem::replace(&mut *self.epub_archive_ranges.borrow_mut(), ranges);
        let prev_reads = self.book_reads.replace(Some(BookReads::default()));
        let guard = TraceGuard {
            disk: self,
            prev_ranges,
            prev_reads,
        };
        operation();
        let out = self.book_reads.take().unwrap_or_default();
        drop(guard);
        out
    }

    /// Refuse any read whose block payload begins with `magic`.
    pub fn refuse_reads_with_magic(&self, magic: Option<[u8; 4]>) {
        self.refuse_read_magic.set(magic);
        self.refuse_read_magic_skip.set(0);
        self.arm_read_magic_after_write.set(None);
    }

    /// Arm [`Self::refuse_reads_with_magic`] after the next write matching `magic`,
    /// skipping `skip_reads` matching reads (e.g. a write-verification read) before refusing.
    pub fn refuse_reads_with_magic_after_write(&self, magic: Option<[u8; 4]>, skip_reads: u32) {
        self.refuse_read_magic.set(None);
        self.refuse_read_magic_skip.set(0);
        self.arm_read_magic_after_write
            .set(magic.map(|m| (m, skip_reads)));
    }
}

impl BlockDevice for Disk {
    type Error = DiskError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), DiskError> {
        if self.refuse_reads.get() > 0 {
            self.refuse_reads.set(self.refuse_reads.get() - 1);
            self.read_failed.set(true);
            return Err(DiskError);
        }
        if self.failed.get() {
            if let Some(left) = self.read_fault.get() {
                if left == 0 {
                    self.read_fault.set(None);
                    self.read_failed.set(true);
                    return Err(DiskError);
                }
                self.read_fault.set(Some(left - 1));
            }
        }
        match self.refuse_read_in.get() {
            Some(0) => {
                self.refuse_read_in.set(None);
                self.last_refused_read
                    .set(Some((start.0, blocks.len() as u32)));
                return Err(DiskError);
            }
            Some(n) => self.refuse_read_in.set(Some(n - 1)),
            None => {}
        }
        if let Some((watch_start, watch_end)) = self.watch_read_range.get() {
            let read_start = start.0 as usize * BLOCK_BYTES;
            let read_end = read_start + blocks.len() * BLOCK_BYTES;
            if read_start < watch_end && read_end > watch_start {
                self.watched_reads.set(self.watched_reads.get() + 1);
            } else if self.watched_reads.get() == 0 {
                self.reads_before_watched
                    .set(self.reads_before_watched.get() + 1);
            }
        }
        let mut split = self.reads.get();
        if (self.fat_blocks.0..self.fat_blocks.1).contains(&start.0) {
            split.fat += blocks.len() as u32;
        } else {
            split.other_calls += 1;
            split.other_blocks += blocks.len() as u32;
        }
        self.reads.set(split);
        let bytes = self.bytes.borrow();
        for (i, block) in blocks.iter_mut().enumerate() {
            let at = (start.0 as usize + i) * BLOCK_BYTES;
            block.copy_from_slice(&bytes[at..at + BLOCK_BYTES]);
            if let Some(mut reads) = self.book_reads.get() {
                let magic = proto::cache::CONTENT_MAGIC.to_le_bytes();
                reads.content |= block.contents.starts_with(&magic);
                reads.section |=
                    proto::cache::decode_section_v2_header(&block.contents).is_ok_and(|header| {
                        header.viewport_width == 800
                            && header.viewport_height == 480
                            && header.source_size > 0
                            && header.block_count > 0
                            && header.page_count > 0
                    });
                let block_end = at + BLOCK_BYTES;
                reads.epub |= self
                    .epub_archive_ranges
                    .borrow()
                    .iter()
                    .any(|&(start, end)| at < end && block_end > start);
                self.book_reads.set(Some(reads));
            }
        }
        if self
            .refuse_read_magic
            .get()
            .is_some_and(|magic| blocks.iter().any(|b| b.contents.starts_with(&magic)))
        {
            let skip = self.refuse_read_magic_skip.get();
            if skip > 0 {
                self.refuse_read_magic_skip.set(skip - 1);
            } else {
                return Err(DiskError);
            }
        }
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), DiskError> {
        // Section and book caches share a magic. Only section headers
        // encode the fixed viewport here, alongside live block/page counts.
        let headers = blocks
            .iter()
            .filter(|block| {
                proto::cache::decode_section_v2_header(&block.contents).is_ok_and(|header| {
                    header.viewport_width == 800
                        && header.viewport_height == 480
                        && header.source_size > 0
                        && header.block_count > 0
                        && header.page_count > 0
                })
            })
            .count();
        self.section_header_writes
            .set(self.section_header_writes.get() + headers as u64);
        if self
            .refuse_write_magic
            .get()
            .is_some_and(|magic| blocks.iter().any(|b| b.contents.starts_with(&magic)))
        {
            return Err(DiskError);
        }
        if self.refuse_writes.get() > 0 {
            self.refuse_writes.set(self.refuse_writes.get() - 1);
            return Err(DiskError);
        }
        let mut fail = false;
        if let Some(left) = self.fail_after.get() {
            if left == 0 {
                self.failed.set(true);
                if !self.land_failing.get() {
                    if self.fail_once.get() {
                        self.fail_after.set(None);
                    }
                    return Err(DiskError);
                }
                self.fail_after.set(None);
                fail = true;
            } else {
                self.fail_after.set(Some(left - 1));
            }
        }
        let mut bytes = self.bytes.borrow_mut();
        for (i, block) in blocks.iter().enumerate() {
            let at = (start.0 as usize + i) * BLOCK_BYTES;
            bytes[at..at + BLOCK_BYTES].copy_from_slice(&block[..]);
        }
        if fail {
            return Err(DiskError);
        }
        self.writes.set(self.writes.get() + blocks.len() as u64);
        if let Some((magic, skip)) = self.arm_read_magic_after_write.get() {
            if blocks.iter().any(|b| b.contents.starts_with(&magic)) {
                self.arm_read_magic_after_write.set(None);
                self.refuse_read_magic.set(Some(magic));
                self.refuse_read_magic_skip.set(skip);
            }
        }
        Ok(())
    }

    fn num_blocks(&self) -> Result<BlockCount, DiskError> {
        Ok(BlockCount((self.bytes.borrow().len() / BLOCK_BYTES) as u32))
    }
}

/// The first read in `0..limit` whose refusal leaves `reached` true, for a test
/// that needs a fault past some step. Bisects, since each probe can cost a whole
/// book build, so `reached` must hold from that read to `limit`.
pub fn first_probe(limit: u32, mut reached: impl FnMut(u32) -> bool) -> u32 {
    let (mut low, mut high) = (0, limit);
    while low < high {
        let middle = low + (high - low) / 2;
        if reached(middle) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    low
}

/// The card, as both the storage task and a computer reach it.
pub struct Card {
    pub disk: Disk,
}

impl Card {
    /// A freshly formatted card: MBR, one FAT16 partition, nothing on it.
    pub fn blank() -> Card {
        let mut image = vec![0u8; DISK_BLOCKS as usize * BLOCK_BYTES];
        let part_blocks = DISK_BLOCKS - PART_START_BLOCK;
        let mut partition = vec![0u8; part_blocks as usize * BLOCK_BYTES];
        fatfs::format_volume(
            std::io::Cursor::new(partition.as_mut_slice()),
            fatfs::FormatVolumeOptions::new().fat_type(fatfs::FatType::Fat16),
        )
        .expect("format the partition");
        image[PART_START_BLOCK as usize * BLOCK_BYTES..].copy_from_slice(&partition);
        let entry = 446;
        image[entry + 4] = 0x06;
        image[entry + 8..entry + 12].copy_from_slice(&PART_START_BLOCK.to_le_bytes());
        image[entry + 12..entry + 16].copy_from_slice(&part_blocks.to_le_bytes());
        image[510] = 0x55;
        image[511] = 0xAA;
        Card::from_image(image)
    }

    /// A freshly formatted FAT32 card with 16 KB clusters, as the cards the
    /// device reads have. With `one_free_in` over 1, only every such cluster
    /// is free, so each file is written in pieces that far apart.
    ///
    /// FAT32 needs over 65,525 clusters, so this is a gigabyte. The pages
    /// nothing writes stay untouched zeros.
    pub fn blank_fat32(one_free_in: u32) -> Card {
        const CLUSTER_BLOCKS: u32 = 32;
        const CLUSTERS: u32 = 66_000;
        const RESERVED_BLOCKS: u32 = 1024;
        let part_blocks = CLUSTERS * CLUSTER_BLOCKS + RESERVED_BLOCKS;
        let mut image = vec![0u8; (PART_START_BLOCK + part_blocks) as usize * BLOCK_BYTES];
        let part_at = PART_START_BLOCK as usize * BLOCK_BYTES;
        fatfs::format_volume(
            std::io::Cursor::new(&mut image[part_at..]),
            fatfs::FormatVolumeOptions::new()
                .fat_type(fatfs::FatType::Fat32)
                .bytes_per_cluster(CLUSTER_BLOCKS * BLOCK_BYTES as u32),
        )
        .expect("format the partition");
        let entry = 446;
        image[entry + 4] = 0x0C;
        image[entry + 8..entry + 12].copy_from_slice(&PART_START_BLOCK.to_le_bytes());
        image[entry + 12..entry + 16].copy_from_slice(&part_blocks.to_le_bytes());
        image[510] = 0x55;
        image[511] = 0xAA;
        let (start, end) = fat_blocks(&image);
        for fat in [start, start + (end - start) / 2] {
            // Clusters 2 up to the root directory's stay as formatted.
            for cluster in 8..CLUSTERS {
                if cluster % one_free_in != 0 {
                    let at = fat as usize * BLOCK_BYTES + cluster as usize * 4;
                    image[at..at + 4].copy_from_slice(&0x0FFF_FFF7u32.to_le_bytes());
                }
            }
        }
        Card::from_image(image)
    }

    /// Returns a separate card with the same blocks, its own write counts and
    /// no fault armed, so a scenario can start many times from one prepared
    /// card.
    pub fn duplicate(&self) -> Card {
        Card::from_image(self.disk.bytes.borrow().clone())
    }

    fn from_image(image: Vec<u8>) -> Card {
        Card {
            disk: Disk {
                fat_blocks: fat_blocks(&image),
                reads: Rc::default(),
                bytes: Rc::new(RefCell::new(image)),
                writes: Rc::new(Cell::new(0)),
                section_header_writes: Rc::new(Cell::new(0)),
                refuse_writes: Rc::new(Cell::new(0)),
                refuse_reads: Rc::new(Cell::new(0)),
                fail_after: Rc::new(Cell::new(None)),
                land_failing: Rc::new(Cell::new(false)),
                fail_once: Rc::new(Cell::new(false)),
                failed: Rc::new(Cell::new(false)),
                read_fault: Rc::new(Cell::new(None)),
                book_reads: Rc::default(),
                epub_archive_ranges: Rc::default(),
                read_failed: Rc::new(Cell::new(false)),
                refuse_read_in: Rc::new(Cell::new(None)),
                last_refused_read: Rc::new(Cell::new(None)),
                watch_read_range: Rc::new(Cell::new(None)),
                watched_reads: Rc::new(Cell::new(0)),
                reads_before_watched: Rc::new(Cell::new(0)),
                refuse_write_magic: Rc::new(Cell::new(None)),
                refuse_read_magic: Rc::new(Cell::new(None)),
                refuse_read_magic_skip: Rc::new(Cell::new(0)),
                arm_read_magic_after_write: Rc::new(Cell::new(None)),
            },
        }
    }

    /// Run `f` against the card's root, as one session.
    pub fn session<R>(
        &self,
        f: impl for<'a> FnOnce(&Directory<'a, Disk, StaticTime, 8, 8, 1>) -> R,
    ) -> R {
        let mgr: VolumeManager<Disk, StaticTime, 8, 8, 1> =
            VolumeManager::new_with_limits(self.disk.clone(), StaticTime, 5000);
        let volume = mgr.open_volume(VolumeIdx(0)).expect("open the volume");
        let root = volume.open_root_dir().expect("open the root");
        f(&root)
    }

    /// The card as the storage code takes it, outside of a [`Device`].
    pub fn for_storage(&self) -> SessionCard {
        SessionCard {
            disk: self.disk.clone(),
            sessions: 0,
            progress: ProgressLog::default(),
            refuse_read_after_mount: None,
        }
    }

    /// Byte ranges `(start, end)` occupied by the file at `path` inside the
    /// raw card image, walking its FAT16 cluster chain up to `entry.size`.
    pub fn file_extents(&self, path: &str) -> Vec<(usize, usize)> {
        let Some((first_cluster, file_size)) = self.session(|root| {
            let parts: Vec<&str> = path.split('/').collect();
            let (name, folders) = parts.split_last()?;
            let dir = try_walk(root, folders)?;
            let alias = alias_of(&dir, name);
            let entry = dir.find_directory_entry(alias.as_str()).ok()?;
            Some((entry.cluster.value(), entry.size as usize))
        }) else {
            return Vec::new();
        };
        if file_size == 0 || first_cluster < 2 {
            return Vec::new();
        }
        let bytes = self.disk.bytes.borrow();
        let part_offset = PART_START_BLOCK as usize * BLOCK_BYTES;
        let Some(bpb) = bytes.get(part_offset..part_offset + 32) else {
            return Vec::new();
        };
        let bytes_per_sector = u16::from_le_bytes([bpb[11], bpb[12]]) as usize;
        let sectors_per_cluster = bpb[13] as usize;
        let reserved_sectors = u16::from_le_bytes([bpb[14], bpb[15]]) as usize;
        let num_fats = bpb[16] as usize;
        let root_entry_count = u16::from_le_bytes([bpb[17], bpb[18]]) as usize;
        let fat_size_sectors = u16::from_le_bytes([bpb[22], bpb[23]]) as usize;
        let cluster_bytes = bytes_per_sector * sectors_per_cluster;
        if bytes_per_sector == 0 || cluster_bytes == 0 {
            return Vec::new();
        }
        let fat_start = part_offset + reserved_sectors * bytes_per_sector;
        let root_dir_sectors = (root_entry_count * 32).div_ceil(bytes_per_sector);
        let data_start =
            fat_start + (num_fats * fat_size_sectors + root_dir_sectors) * bytes_per_sector;
        let max_clusters = bytes.len() / cluster_bytes;
        let mut ranges = Vec::new();
        let mut remaining = file_size;
        let mut cluster = first_cluster;
        while remaining > 0 && (2..0xFFF8).contains(&cluster) && ranges.len() < max_clusters {
            let start = data_start + (cluster as usize - 2) * cluster_bytes;
            let len = remaining.min(cluster_bytes);
            if start + len > bytes.len() {
                break;
            }
            ranges.push((start, start + len));
            remaining -= len;
            let next_off = fat_start + (cluster as usize) * 2;
            let Some(pair) = bytes.get(next_off..next_off + 2) else {
                break;
            };
            cluster = u16::from_le_bytes([pair[0], pair[1]]) as u32;
        }
        ranges
    }

    /// Observe whether an operation reads cached artifacts or sectors allocated
    /// to the EPUB at `epub_path`.
    pub fn trace_book_reads(&self, epub_path: &str, operation: impl FnOnce()) -> BookReads {
        self.disk
            .trace_book_reads_in(self.file_extents(epub_path), operation)
    }

    /// Put a file at `path` (components separated by `/`, long names allowed),
    /// making its folders, the way a computer copies a book on.
    pub fn put(&self, path: &str, bytes: &[u8]) {
        self.session(|root| {
            let parts: Vec<&str> = path.split('/').collect();
            let (name, folders) = parts.split_last().expect("a path");
            put_under(root, folders, name, bytes);
        });
    }

    /// Move the file at `from` to `to`, the way a computer moves a book:
    /// one rename on the card, folders made as needed, the bytes untouched.
    pub fn rename(&self, from: &str, to: &str) {
        let body = self.read(from).expect("the book to move is on the card");
        self.session(|root| {
            let parts: Vec<&str> = to.split('/').collect();
            let (name, folders) = parts.split_last().expect("a path");
            let from_parts: Vec<&str> = from.split('/').collect();
            let (from_name, from_folders) = from_parts.split_last().expect("a path");
            let source = walk(root, from_folders);
            let dest = walk_making(root, folders);
            source
                .move_file_in_dir_lfn(*from_name, &dest, name)
                .or_else(|_| {
                    // A name the 8.3 lookup cannot reach: find its alias.
                    let alias = alias_of(&source, from_name);
                    source.move_file_in_dir_lfn(alias.as_str(), &dest, name)
                })
                .expect("the move lands");
        });
        assert_eq!(
            self.read(to).as_deref(),
            Some(&body[..]),
            "the bytes moved intact"
        );
    }

    /// Remove the file at `path`, chain and all.
    pub fn delete(&self, path: &str) {
        self.session(|root| {
            let parts: Vec<&str> = path.split('/').collect();
            let (name, folders) = parts.split_last().expect("a path");
            let dir = walk(root, folders);
            let alias = alias_of(&dir, name);
            assert_eq!(
                upload_store::remove_file_reclaiming_clusters(&dir, alias.as_str()),
                upload_store::RemoveStatus::Removed,
                "{path} is gone"
            );
        });
    }

    /// Make a folder at `path` under exactly that 8.3 name, as the firmware
    /// names its cache, rather than through a long name and its alias.
    pub fn make_short_folder(&self, path: &str) {
        self.session(|root| {
            let parts: Vec<&str> = path.split('/').collect();
            let (name, folders) = parts.split_last().expect("a path");
            walk(root, folders)
                .make_dir_in_dir(*name)
                .unwrap_or_else(|error| panic!("{path} is not made: {error:?}"));
        });
    }

    /// Put a file at `path` under exactly that 8.3 name, as the firmware names
    /// its cache, rather than through a long name and its alias.
    pub fn put_short(&self, path: &str, bytes: &[u8]) {
        self.session(|root| {
            let parts: Vec<&str> = path.split('/').collect();
            let (name, folders) = parts.split_last().expect("a path");
            let file = walk(root, folders)
                .open_file_in_dir(*name, Mode::ReadWriteCreate)
                .unwrap_or_else(|error| panic!("{path} is not made: {error:?}"));
            file.write(bytes).expect("write the file");
            file.close().expect("close the file");
        });
    }

    /// Remove the empty folder at `path`.
    pub fn remove_folder(&self, path: &str) {
        self.session(|root| {
            let parts: Vec<&str> = path.split('/').collect();
            let (name, folders) = parts.split_last().expect("a path");
            let dir = walk(root, folders);
            let alias = alias_of(&dir, name);
            dir.delete_entry_in_dir(alias.as_str())
                .unwrap_or_else(|error| panic!("{path} is not removed: {error:?}"));
        });
    }

    /// The short names in the folder at `path`, without `.` and `..`.
    pub fn list(&self, path: &str) -> Vec<String> {
        self.session(|root| {
            let folders: Vec<&str> = path.split('/').collect();
            let dir = walk(root, &folders);
            let mut names = Vec::new();
            dir.iterate_dir(|entry| {
                let name = entry.name.to_string();
                if name != "." && name != ".." {
                    names.push(name);
                }
                core::ops::ControlFlow::Continue(())
            })
            .expect("list the folder");
            names
        })
    }

    /// The bytes of the file at `path`, if there is one.
    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.session(|root| {
            let parts: Vec<&str> = path.split('/').collect();
            let (name, folders) = parts.split_last()?;
            let dir = try_walk(root, folders)?;
            let alias = alias_of(&dir, name);
            let file = dir
                .open_file_in_dir(alias.as_str(), embedded_sdmmc::Mode::ReadOnly)
                .ok()?;
            let mut body = vec![0u8; file.length() as usize];
            let mut at = 0;
            while at < body.len() {
                let read = file.read(&mut body[at..]).ok()?;
                if read == 0 {
                    break;
                }
                at += read;
            }
            Some(body)
        })
    }
}

/// The blocks both copies of the FAT occupy, from the partition's boot sector.
fn fat_blocks(image: &[u8]) -> (u32, u32) {
    let bpb = &image[PART_START_BLOCK as usize * BLOCK_BYTES..];
    let half = |at: usize| u32::from(u16::from_le_bytes([bpb[at], bpb[at + 1]]));
    let fat_size = match half(22) {
        0 => u32::from_le_bytes([bpb[36], bpb[37], bpb[38], bpb[39]]),
        short => short,
    };
    let start = PART_START_BLOCK + half(14);
    (start, start + u32::from(bpb[16]) * fat_size)
}

type Dir<'a> = Directory<'a, Disk, StaticTime, 8, 8, 1>;

fn alias_of(dir: &Dir<'_>, long: &str) -> String {
    let mut found = None;
    let mut buffer = [0u8; 256];
    let mut lfn = embedded_sdmmc::LfnBuffer::new(&mut buffer);
    dir.iterate_dir_lfn(&mut lfn, |entry, name| {
        if name.is_some_and(|name| name == long) || entry.name.to_string() == long {
            found = Some(entry.name.to_string());
            core::ops::ControlFlow::Break(())
        } else {
            core::ops::ControlFlow::Continue(())
        }
    })
    .expect("list the folder");
    found.unwrap_or_else(|| long.to_owned())
}

fn try_walk<'a>(root: &Dir<'a>, folders: &[&str]) -> Option<Dir<'a>> {
    let mut current: Option<Dir<'a>> = None;
    for folder in folders {
        let parent = current.as_ref().unwrap_or(root);
        let alias = alias_of(parent, folder);
        current = Some(parent.open_dir(alias.as_str()).ok()?);
    }
    match current {
        Some(dir) => Some(dir),
        None => root.open_dir(".").ok(),
    }
}

fn walk<'a>(root: &Dir<'a>, folders: &[&str]) -> Dir<'a> {
    try_walk(root, folders).expect("the folder is on the card")
}

fn walk_making<'a>(root: &Dir<'a>, folders: &[&str]) -> Dir<'a> {
    let mut current: Option<Dir<'a>> = None;
    for folder in folders {
        let parent = current.as_ref().unwrap_or(root);
        let alias = alias_of(parent, folder);
        let next = match parent.open_dir(alias.as_str()) {
            Ok(dir) => dir,
            Err(_) => {
                parent.make_dir_in_dir_lfn(folder).expect("make the folder");
                let alias = alias_of(parent, folder);
                parent
                    .open_dir(alias.as_str())
                    .expect("open the new folder")
            }
        };
        current = Some(next);
    }
    match current {
        Some(dir) => dir,
        None => root.open_dir(".").expect("reopen the root"),
    }
}

fn put_under(root: &Dir<'_>, folders: &[&str], name: &str, bytes: &[u8]) {
    let dir = walk_making(root, folders);
    let file = dir.create_file_in_dir_lfn(name).expect("create the file");
    file.write(bytes).expect("write the file");
    file.close().expect("close the file");
}

/// The storage code's view of the card: one volume manager per session, as
/// the firmware opens one per SPI session.
pub struct SessionCard {
    pub disk: Disk,
    /// Sessions opened since power-on. On the firmware each one takes the
    /// bus from the panel and mounts the volume again.
    pub sessions: usize,
    /// What a watching panel would have been asked to show.
    pub progress: ProgressLog,
    /// One-shot read fault injected only after the volume and root open.
    /// This exercises in-session recovery rather than a failed card mount.
    refuse_read_after_mount: Option<u32>,
}

/// Every progress report a session made, as the firmware's panel would get
/// them, on a clock that moves a fixed step each time it is read.
#[derive(Default)]
pub struct ProgressLog {
    /// Milliseconds the clock moves per read; `None` is nobody watching,
    /// which hands the scan the silent sink the firmware's other cards do.
    pub step_ms: Option<u64>,
    now_ms: u64,
    /// One entry per reporting session: each report's clock and percent.
    pub sessions: Vec<Vec<(u64, u8)>>,
}

impl ProgressLog {
    /// Every report, across sessions.
    pub fn reports(&self) -> Vec<(u64, u8)> {
        self.sessions.iter().flatten().copied().collect()
    }
}

type Manager = VolumeManager<Disk, StaticTime, 8, 8, 1>;

/// The firmware's sink, on the host: it borrows the volume manager's device
/// for each report as the firmware does to reach the bus, so a report made
/// while a card operation holds the manager panics here as it would there.
struct Recording<'m> {
    mgr: &'m Manager,
    log: &'m mut ProgressLog,
    step_ms: u64,
}

impl ProgressSink for Recording<'_> {
    fn now_ms(&mut self) -> u64 {
        self.log.now_ms += self.step_ms;
        self.log.now_ms
    }

    fn report(&mut self, percent: u8) {
        self.mgr.device(|_| ());
        let at = self.log.now_ms;
        self.log
            .sessions
            .last_mut()
            .expect("a reporting session")
            .push((at, percent));
    }
}

impl SessionCard {
    pub fn refuse_one_read_after_mount(&mut self) {
        self.refuse_read_in_after_mount(0);
    }

    /// Refuse a read during the next storage session, after the root has
    /// already opened, to target a specific in-file batch read.
    pub fn refuse_read_in_after_mount(&mut self, reads: u32) {
        self.refuse_read_after_mount = Some(reads);
    }

    fn open<R>(
        &mut self,
        f: impl FnOnce(&Manager, &Root<'_, Disk>, &mut ProgressLog) -> R,
    ) -> Result<R, SessionError> {
        self.sessions += 1;
        let mgr: Manager = VolumeManager::new_with_limits(self.disk.clone(), StaticTime, 5000);
        let volume = mgr
            .open_volume(VolumeIdx(0))
            .map_err(|_| SessionError::Volume)?;
        let root = volume.open_root_dir().map_err(|_| SessionError::Root)?;
        if let Some(reads) = self.refuse_read_after_mount.take() {
            self.disk.refuse_read_in(Some(reads));
        }
        Ok(f(&mgr, &root, &mut self.progress))
    }
}

/// The firmware update check, which only the boards have.
struct StandInCheck<F>(F);

impl<F: FnMut() -> bool> storage::card::BootCheck<SessionCard> for StandInCheck<F> {
    fn run<'a>(&mut self, _root: &Root<'a, Disk>) -> bool
    where
        SessionCard: 'a,
    {
        (self.0)()
    }
}

impl storage::card::Card for SessionCard {
    type Device<'a>
        = Disk
    where
        Self: 'a;

    fn with_root<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, Disk>) -> R,
    ) -> Result<R, SessionError> {
        self.open(|_, root, _| f(root))
    }

    fn with_root_reporting<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, Disk>, &mut dyn ProgressSink) -> R,
    ) -> Result<R, SessionError> {
        self.open(|mgr, root, log| match log.step_ms {
            None => f(root, &mut Silent),
            Some(step_ms) => {
                log.sessions.push(Vec::new());
                f(root, &mut Recording { mgr, log, step_ms })
            }
        })
    }
}

// ---------------------------------------------------------------------------
// A book
// ---------------------------------------------------------------------------

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A zip of stored entries, which is all an EPUB needs to be.
pub fn zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, body) in entries {
        let offset = out.len() as u32;
        let crc = crc32(body);
        let size = body.len() as u32;
        let mut local = Vec::new();
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&(name.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&local);
        out.extend_from_slice(body);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// An EPUB of `chapters` chapters, each long enough to fill several pages.
/// `seed` makes two books' bytes differ.
pub fn epub(title: &str, chapters: usize, seed: u32) -> Vec<u8> {
    epub_shaped(title, 0, chapters, false, seed)
}

/// [`epub`] with no navigation document, so the table of contents is built
/// from each chapter's `<h1>` heading as the spine is walked.
pub fn epub_without_nav(title: &str, chapters: usize, seed: u32) -> Vec<u8> {
    epub_shaped_nav(title, 0, chapters, false, false, seed)
}

/// [`epub`] with `front` short items ahead of the chapters, and a guide that
/// says the text starts at the first chapter; `nav_last` also lists the
/// navigation document at the end of the spine. With neither, the same bytes.
pub fn epub_shaped(
    title: &str,
    front: usize,
    chapters: usize,
    nav_last: bool,
    seed: u32,
) -> Vec<u8> {
    epub_shaped_nav(title, front, chapters, nav_last, true, seed)
}

fn epub_shaped_nav(
    title: &str,
    front: usize,
    chapters: usize,
    nav_last: bool,
    with_nav: bool,
    seed: u32,
) -> Vec<u8> {
    let mut entries: Vec<(&str, Vec<u8>)> = Vec::new();
    entries.push(("mimetype", b"application/epub+zip".to_vec()));
    entries.push((
        "META-INF/container.xml",
        br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
            .to_vec(),
    ));
    let names: Vec<String> = (1..=chapters)
        .map(|n| format!("OEBPS/ch{n}.xhtml"))
        .collect();
    let mut manifest = if with_nav {
        String::from(
            r#"<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>"#,
        )
    } else {
        String::new()
    };
    let mut spine = String::new();
    let mut nav = String::new();
    for n in 1..=front {
        manifest.push_str(&format!(
            r#"<item id="front{n}" href="front{n}.xhtml" media-type="application/xhtml+xml"/>"#
        ));
        spine.push_str(&format!(r#"<itemref idref="front{n}"/>"#));
    }
    let guide = if front > 0 {
        r#"<guide><reference type="text" href="ch1.xhtml"/></guide>"#
    } else {
        ""
    };
    for n in 1..=chapters {
        manifest.push_str(&format!(
            r#"<item id="ch{n}" href="ch{n}.xhtml" media-type="application/xhtml+xml"/>"#
        ));
        spine.push_str(&format!(r#"<itemref idref="ch{n}"/>"#));
        nav.push_str(&format!(
            r#"<li><a href="ch{n}.xhtml">Chapter {n}</a></li>"#
        ));
    }
    if nav_last {
        spine.push_str(r#"<itemref idref="nav"/>"#);
    }
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:{seed}</dc:identifier><dc:title>{title}</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest>{manifest}</manifest>
  <spine>{spine}</spine>{guide}
</package>"#
    );
    entries.push(("OEBPS/content.opf", opf.into_bytes()));
    if with_nav {
        let nav_doc = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>{title}</title></head>
<body><nav epub:type="toc"><ol>{nav}</ol></nav></body></html>"#
        );
        entries.push(("OEBPS/nav.xhtml", nav_doc.into_bytes()));
    }
    let mut bodies = Vec::new();
    for n in 1..=chapters {
        let mut body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter {n}</title></head><body><h1>Chapter {n}</h1>"#
        );
        for p in 0..40 {
            body.push_str(&format!(
                "<p>Paragraph {p} of chapter {n} in book {seed}, with enough ordinary words \
                 to wrap across several lines of the page and fill it the way a novel does, \
                 so that each chapter runs to a handful of pages at any reading size.</p>"
            ));
        }
        body.push_str("</body></html>");
        bodies.push(body.into_bytes());
    }
    for (name, body) in names.iter().zip(bodies) {
        entries.push((name.as_str(), body));
    }
    let front_names: Vec<String> = (1..=front)
        .map(|n| format!("OEBPS/front{n}.xhtml"))
        .collect();
    for (n, name) in front_names.iter().enumerate() {
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Front {n}</title></head><body><p>Front matter {n}.</p></body></html>"#
        );
        entries.push((name.as_str(), body.into_bytes()));
    }
    zip(&entries)
}

/// Prose thick with pairs Literata kerns, in every style. Each paragraph
/// orders the words differently so the lines break in many places. The
/// spans split kerned pairs between two pieces of one word, and one word
/// is too long for a line, so it is measured glyph by glyph.
pub fn kerned_prose() -> String {
    const PARAGRAPHS: usize = 90;
    const WORDS: [&str; 24] = [
        "AVATAR",
        "Wave",
        "Tomato,",
        "Type",
        "\u{201C}Yes\u{201D}",
        "To",
        "Yvonne.",
        "Away",
        "<em>Toward Valley Way,</em>",
        "<em>Tokyo.</em>",
        "<em>Wavy Taxes.</em>",
        "Avery",
        "<strong>WAVERLY</strong>",
        "<strong>Typed AWAY.</strong>",
        "Very",
        "<em><strong>Tawny Voyages</strong></em>",
        "Far.",
        "P. T. Yates,",
        "LTd.",
        "\u{2018}Twas Vy\u{2019}s.",
        "A<span>V</span>A<span>T</span>o",
        "W<span>a</span>ve",
        "T<span>y</span>pe",
        "AWAY",
    ];
    const LONG: &str =
        "AVAVAVAVATOTOTOTOWAWAWAWATYTYTYTYAVAVAVAVATOTOTOTOWAWAWAWATYTYTYTYAVAVAVAVATOTO";
    let mut out = String::new();
    for paragraph in 0..PARAGRAPHS {
        out.push_str("<p>");
        // A stride coprime to the word count visits every word once.
        let stride = [5, 7, 11, 13, 17, 19][paragraph % 6];
        for step in 0..WORDS.len() + paragraph % 9 {
            out.push_str(WORDS[(paragraph + step * stride) % WORDS.len()]);
            out.push(' ');
        }
        if paragraph % 8 == 3 {
            out.push_str(LONG);
        }
        out.push_str("</p>");
    }
    out
}

/// The built-in Literata faces as a font pack, with their kerning pairs
/// when `kerned`.
pub fn literata_pack(name: &str, identity: u64, kerned: bool) -> Vec<u8> {
    literata_pack_with_pairs(name, identity, kerned, &[])
}

/// [`literata_pack`], overriding or adding `extra_pairs` `(left, right, adjust_fp)`
/// in each face's kerning table.
pub fn literata_pack_with_pairs(
    name: &str,
    identity: u64,
    kerned: bool,
    extra_pairs: &[(u16, u16, i16)],
) -> Vec<u8> {
    use display::font::{FontFamily, FontSize, FontStyle, FontWeight, TypeSettings};
    use proto::font_pack::{
        font_pack_codepoint_index, FONT_PACK_FACE_RECORD_BYTES, FONT_PACK_HEADER_BYTES,
        FONT_PACK_MAGIC, FONT_PACK_VERSION,
    };
    let codepoints: Vec<u16> = (0..=u16::MAX)
        .filter(|codepoint| font_pack_codepoint_index(*codepoint).is_some())
        .collect();
    let sizes = [
        (FontSize::Small, 19u8),
        (FontSize::Medium, 22),
        (FontSize::Large, 26),
    ];
    let styles = [
        (FontStyle::Regular, 0u8),
        (FontStyle::Italic, 1),
        (FontStyle::Bold, 2),
        (FontStyle::BoldItalic, 3),
    ];
    let face_count = sizes.len() * styles.len();
    let face_table_offset = FONT_PACK_HEADER_BYTES;
    let codepoints_offset = face_table_offset + face_count * FONT_PACK_FACE_RECORD_BYTES;
    let name_offset = codepoints_offset + codepoints.len() * 2;
    let data_offset = name_offset + name.len();

    let mut faces = Vec::new();
    let mut data = Vec::new();
    for (size, size_px) in sizes {
        for (style, style_code) in styles {
            let settings = TypeSettings {
                family: FontFamily::Literata,
                size,
                weight: FontWeight::Normal,
                ..TypeSettings::DEFAULT
            };
            let font = ui::reading::body_font(settings, style);
            let mut metrics = Vec::new();
            let mut bitmap = Vec::new();
            for codepoint in &codepoints {
                let (metric, rows) = font
                    .glyph(*codepoint)
                    .or_else(|| font.glyph(b'?' as u16))
                    .expect("the face draws a question mark");
                metrics.extend_from_slice(&(bitmap.len() as u32).to_le_bytes());
                metrics.extend_from_slice(&metric.len.to_le_bytes());
                metrics.extend_from_slice(&[
                    metric.width,
                    metric.height,
                    metric.x_offset as u8,
                    metric.y_offset as u8,
                ]);
                metrics.extend_from_slice(&metric.advance_fp.to_le_bytes());
                bitmap.extend_from_slice(rows);
            }
            let mut kerning = Vec::new();
            let mut pairs = Vec::new();
            if kerned {
                for pair in font.kerning {
                    pairs.push((pair.left, pair.right, pair.adjust_fp));
                }
            }
            for &(left, right, adjust_fp) in extra_pairs {
                if let Some(existing) = pairs.iter_mut().find(|(l, r, _)| *l == left && *r == right)
                {
                    existing.2 = adjust_fp;
                } else {
                    pairs.push((left, right, adjust_fp));
                }
            }
            pairs.sort_by_key(|&(left, right, _)| {
                (
                    proto::font_pack::font_pack_kerning_index(left).unwrap_or(u8::MAX),
                    proto::font_pack::font_pack_kerning_index(right).unwrap_or(u8::MAX),
                )
            });
            for (left, right, adjust_fp) in pairs {
                kerning.extend_from_slice(&left.to_le_bytes());
                kerning.extend_from_slice(&right.to_le_bytes());
                kerning.extend_from_slice(&adjust_fp.to_le_bytes());
            }
            let metrics_offset = data_offset + data.len();
            data.extend_from_slice(&metrics);
            let bitmap_offset = data_offset + data.len();
            data.extend_from_slice(&bitmap);
            let kerning_offset = data_offset + data.len();
            data.extend_from_slice(&kerning);

            let mut record = [0u8; FONT_PACK_FACE_RECORD_BYTES];
            record[0] = size_px;
            record[1] = style_code;
            record[2] = font.line_height;
            record[3] = font.baseline;
            for (at, value) in [
                (8, metrics_offset),
                (12, codepoints.len()),
                (16, bitmap_offset),
                (20, bitmap.len()),
                (24, kerning_offset),
                (28, kerning.len() / 6),
            ] {
                record[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
            }
            faces.extend_from_slice(&record);
        }
    }

    let total_len = data_offset + data.len();
    let mut out = vec![0u8; FONT_PACK_HEADER_BYTES];
    out[0..4].copy_from_slice(FONT_PACK_MAGIC);
    out[4..6].copy_from_slice(&FONT_PACK_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(FONT_PACK_HEADER_BYTES as u16).to_le_bytes());
    out[8..12].copy_from_slice(&(total_len as u32).to_le_bytes());
    out[12..20].copy_from_slice(&identity.to_le_bytes());
    out[20..22].copy_from_slice(&(face_count as u16).to_le_bytes());
    out[22..24].copy_from_slice(&(codepoints.len() as u16).to_le_bytes());
    out[24..26].copy_from_slice(&(name.len() as u16).to_le_bytes());
    out[26..28].copy_from_slice(&0b1111u16.to_le_bytes());
    out[28..32].copy_from_slice(&(face_table_offset as u32).to_le_bytes());
    out[32..36].copy_from_slice(&(codepoints_offset as u32).to_le_bytes());
    out[36..40].copy_from_slice(&(name_offset as u32).to_le_bytes());
    out[40..44].copy_from_slice(&(data_offset as u32).to_le_bytes());
    out.extend_from_slice(&faces);
    for codepoint in &codepoints {
        out.extend_from_slice(&codepoint.to_le_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&data);
    assert_eq!(out.len(), total_len);
    out
}

/// A one-chapter EPUB whose chapter body is `body`, for scenarios about how
/// particular markup is built.
pub fn epub_with_body(title: &str, body: &str, seed: u32) -> Vec<u8> {
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:{seed}</dc:identifier><dc:title>{title}</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#
    );
    let nav = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>{title}</title></head>
<body><nav epub:type="toc"><ol><li><a href="ch1.xhtml">Chapter 1</a></li></ol></nav></body></html>"#
    );
    let chapter = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter 1</title></head><body>{body}</body></html>"#
    );
    zip(&[
        ("mimetype", b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml",
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf", opf.into_bytes()),
        ("OEBPS/nav.xhtml", nav.into_bytes()),
        ("OEBPS/ch1.xhtml", chapter.into_bytes()),
    ])
}

/// An EPUB whose chapters sit in `OEBPS/text/`, each with its own `<head>`
/// content and body, beside `files` at the paths given under `OEBPS/`: for
/// scenarios about what a chapter links.
pub fn epub_with_files(
    title: &str,
    chapters: &[(&str, &str)],
    files: &[(&str, &str)],
    seed: u32,
) -> Vec<u8> {
    let mut manifest = String::new();
    let mut spine = String::new();
    let mut toc = String::new();
    for n in 1..=chapters.len() {
        manifest.push_str(&format!(
            r#"<item id="ch{n}" href="text/ch{n}.xhtml" media-type="application/xhtml+xml"/>"#
        ));
        spine.push_str(&format!(r#"<itemref idref="ch{n}"/>"#));
        toc.push_str(&format!(
            r#"<li><a href="text/ch{n}.xhtml">Chapter {n}</a></li>"#
        ));
    }
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:test:{seed}</dc:identifier><dc:title>{title}</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest><item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>{manifest}</manifest>
  <spine>{spine}</spine>
</package>"#
    );
    let nav = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>{title}</title></head>
<body><nav epub:type="toc"><ol>{toc}</ol></nav></body></html>"#
    );
    let mut entries: Vec<(String, Vec<u8>)> = vec![
        ("mimetype".into(), b"application/epub+zip".to_vec()),
        (
            "META-INF/container.xml".into(),
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#
                .to_vec(),
        ),
        ("OEBPS/content.opf".into(), opf.into_bytes()),
        ("OEBPS/nav.xhtml".into(), nav.into_bytes()),
    ];
    for (n, (head, body)) in chapters.iter().enumerate() {
        let n = n + 1;
        let chapter = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Chapter {n}</title>{head}</head><body>{body}</body></html>"#
        );
        entries.push((format!("OEBPS/text/ch{n}.xhtml"), chapter.into_bytes()));
    }
    for (path, text) in files {
        entries.push((format!("OEBPS/{path}"), text.as_bytes().to_vec()));
    }
    let entries: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(name, body)| (name.as_str(), body.clone()))
        .collect();
    zip(&entries)
}

// ---------------------------------------------------------------------------
// The firmware's side of the storage task
// ---------------------------------------------------------------------------

/// What the display task's channels would carry, kept for the test to read.
#[derive(Default)]
pub struct TestHost {
    /// Every event the storage task sent, in order, since the last take.
    pub events: Vec<LibraryEvent>,
    pub latest_request: u32,
    pub type_relayout_request_id: Option<u32>,
    /// Button presses so far, as the firmware's input task counts them.
    pub presses: u32,
    pub requeued: VecDeque<StorageCommand>,
    /// The Library move the app waits on, as the app task publishes it
    /// before each yield: `Device` copies it from the reducer before a
    /// rescan, after whatever the reader did while the note painted.
    pub library_browse_request: Option<u32>,
    pub last_background_build_step: Option<storage::book_build::BackgroundStep>,
}

impl Host for TestHost {
    fn send(&mut self, event: &LibraryEvent) {
        self.events.push(*event);
    }

    fn send_required(&mut self, event: &LibraryEvent) {
        self.events.push(*event);
    }

    fn send_loaded(&mut self, event: &LibraryEvent) {
        self.events.push(*event);
    }

    fn latest_reader_request_id(&self) -> u32 {
        self.latest_request
    }

    fn active_type_relayout_request_id(&self) -> Option<u32> {
        self.type_relayout_request_id
    }

    fn button_presses(&self) -> u32 {
        self.presses
    }

    fn waiting_on_pick(&self, request_id: u32) -> bool {
        self.library_browse_request == Some(request_id)
    }

    fn requeue(&mut self, command: StorageCommand) {
        self.requeued.push_back(command);
    }

    fn note_background_build_step(&mut self, step: storage::book_build::BackgroundStep) {
        self.last_background_build_step = Some(step);
    }

    fn ensure_scratch<'s>(
        &mut self,
        slot: &'s mut Option<&'static mut ReaderCacheScratch<'static>>,
    ) -> &'s mut ReaderCacheScratch<'static> {
        if slot.is_none() {
            let zip = Box::leak(Box::new(proto::epub::ZipInflateScratch::new()));
            zip.prepare(Box::leak(Box::new(proto::epub::DecompressorOxide::new())));
            *slot = Some(Box::leak(Box::new(ReaderCacheScratch::new(
                Box::leak(Box::new([0; reader_cache::READER_TAIL_SCRATCH])),
                Box::leak(Box::new([0; reader_cache::READER_HEADER_SCRATCH])),
                Box::leak(Box::new([0; proto::epub::MAX_ENTRY_NAME_BYTES])),
                Box::leak(Box::new([0; reader_cache::READER_COMPRESSED_SCRATCH])),
                Box::leak(Box::new([0; reader_cache::READER_CONTAINER_SCRATCH])),
                Box::leak(Box::new([0; reader_cache::READER_OPF_SCRATCH])),
                Box::leak(Box::new([0; reader_cache::READER_XHTML_SCRATCH])),
                zip,
            ))));
        }
        slot.as_deref_mut().expect("just built")
    }

    fn network_saved(&mut self, _ssid: app_core::WifiSsid) {}

    fn wifi_storage_result(&mut self, _confirmed: bool) {}

    fn grant_sync_loan(
        &mut self,
        _card: &mut impl storage::card::Card,
        _scratch: &'static mut ReaderCacheScratch<'static>,
    ) {
        panic!("no test loans the scratch to a radio");
    }

    fn refuse_sync_loan(&mut self) {}
}

// ---------------------------------------------------------------------------
// The device
// ---------------------------------------------------------------------------

const CTX: ReducerContext = ReducerContext::new(1, 4);

/// The storage channel's depth, `STORAGE_COMMANDS` in `fw/src/main.rs`: the
/// most commands a sleep can find queued, and so the drain's budget.
const STORAGE_QUEUE_DEPTH: usize = 4;

/// The font cache the firmware starts with, which on a touch board can use the
/// card's TTF and OTF fonts.
fn font_cache() -> MetricCache {
    #[cfg_attr(not(feature = "outline-fonts"), allow(unused_mut))]
    let mut cache = MetricCache::new();
    #[cfg(feature = "outline-fonts")]
    {
        use storage::outline_fonts::{OutlineFonts, Tones, LOADED_BYTES};
        cache.use_outline_fonts(Some(OutlineFonts::new(LOADED_BYTES, Tones::WithGray)));
    }
    cache
}

/// One power-on of the device: everything in RAM, over a card that outlives it.
pub struct Device {
    pub card: SessionCard,
    pub store: Box<ReaderStore>,
    pub metrics: Box<MetricCache>,
    pub task: StorageTask,
    pub sync: SyncSession,
    pub app: ReaderState,
    pub host: TestHost,
    /// Every event this power-on, for assertions.
    pub log: Vec<LibraryEvent>,
    queue: VecDeque<StorageCommand>,
    next_request_id: u32,
    opening_book: Option<u32>,
    opening_request_tag: Option<u16>,
    open_hold_kind: Option<app_core::OpenHoldKind>,
    open_rollback: Option<app_core::BookOpenRollback>,
    last_render: Option<RenderRequest>,
    /// A pick's rescan the loop owes, as the firmware keeps it between the
    /// note and the scan.
    owed_rescan: Option<OwedRescan>,
    /// The frame on screen as each rescan began.
    pub before_rescan: Vec<Option<RenderRequest>>,
}

impl Device {
    /// Power on over `card`: the boot the firmware runs, through to the
    /// catalog loaded and the library listed.
    pub fn wake(card: &Card) -> Device {
        let mut device = Device::power_on(card);
        assert!(device.boot(false, || true));
        device.settle();
        device
    }

    /// As [`Self::wake`], on a boot that leaves the card's TTF and OTF fonts
    /// out, as the one after a font crashed the reader does.
    #[cfg(feature = "outline-fonts")]
    pub fn wake_without_outline_fonts(card: &Card) -> Device {
        let mut device = Device::power_on(card);
        device.metrics.use_outline_fonts(None);
        assert!(device.boot(false, || true));
        device.settle();
        device
    }

    /// As [`Self::wake`], but stop once the boot's own commands have run:
    /// whatever they requeued, a catalog refresh included, waits for the
    /// test, as it waits for the firmware's loop.
    pub fn wake_queued_only(card: &Card) -> Device {
        let mut device = Device::power_on(card);
        assert!(device.boot(false, || true));
        device.run_queued();
        device
    }

    /// The wake from a sleep that began on a reading page, through the queued
    /// commands the restore leads to.
    pub fn wake_into_reading(card: &Card) -> Device {
        let mut device = Device::power_on(card);
        device.app = ReaderState::boot_into_reading();
        assert!(device.boot(true, || true));
        device.run_queued();
        device
    }

    /// As [`Self::wake_into_reading`], without loading the page ahead of the
    /// open that asks for it.
    pub fn wake_into_reading_unloaded(card: &Card) -> Device {
        let mut device = Device::power_on(card);
        device.app = ReaderState::boot_into_reading();
        assert!(device.boot(false, || true));
        device.run_queued();
        device
    }

    /// The storage task's boot, before its loop: `check` stands for the
    /// firmware update check. False when that asked for a reset.
    pub fn boot(&mut self, into_reading: bool, check: impl FnMut() -> bool) -> bool {
        let portrait = app_core::is_portrait(self.app.orientation);
        let went_on = self.task.boot(
            &mut self.card,
            &mut self.host,
            &mut self.store,
            &mut self.metrics,
            portrait,
            into_reading,
            &mut StandInCheck(check),
        );
        self.deliver();
        went_on
    }

    /// As [`Self::wake`], with a card that refuses the first mount.
    pub fn wake_refusing_one_mount(card: &Card) -> Device {
        let mut device = Device::power_on(card);
        device.card.disk.refuse_next_reads(1);
        assert!(device.boot(false, || panic!("no card to check")));
        device.run_queued();
        assert!(!device.saw(|event| matches!(event, LibraryEvent::Restored { .. })));
        device.settle();
        device
    }

    /// The first frame, with nothing read from the card yet.
    pub fn power_on(card: &Card) -> Device {
        let mut device = Device {
            card: SessionCard {
                disk: card.disk.clone(),
                sessions: 0,
                progress: ProgressLog::default(),
                refuse_read_after_mount: None,
            },
            store: Box::new(ReaderStore::new()),
            metrics: Box::new(font_cache()),
            task: StorageTask::default(),
            sync: SyncSession::default(),
            app: ReaderState::boot(),
            host: TestHost::default(),
            log: Vec::new(),
            queue: VecDeque::new(),
            next_request_id: 1,
            opening_book: None,
            opening_request_tag: None,
            open_hold_kind: None,
            open_rollback: None,
            last_render: None,
            owed_rescan: None,
            before_rescan: Vec::new(),
        };
        device.render();
        device
    }

    /// Power off, as the firmware does before deep sleep: the Sleep arm, which
    /// must proceed. Everything but the card is lost with RAM.
    pub fn sleep(mut self) {
        assert_eq!(self.power_pressed(), None, "the sleep proceeded");
        #[cfg(feature = "outline-fonts")]
        self.metrics.save_letters(&mut self.card);
    }

    /// The Sleep arm, driven by the same [`SleepSequence`] as the firmware's:
    /// a pick waiting on its rescan is refused, not scanned, before and
    /// during the drain, and background work stays out, since it is not
    /// queued work. `None` when the sleep proceeds, after which only the
    /// card is worth looking at.
    pub fn power_pressed(&mut self) -> Option<SleepRefusal> {
        if let Some(owed) = self.owed_rescan.take() {
            self.task.abandon_rescan(owed, &mut self.host);
            self.deliver();
        }
        let mut sleep = SleepSequence::new(STORAGE_QUEUE_DEPTH);
        loop {
            match sleep.next() {
                SleepAction::TakeQueued => match self.queue.pop_front() {
                    None => sleep.queue_empty(),
                    Some(command) => match sleep.drained(&command) {
                        Drained::Apply => {
                            let portrait = app_core::is_portrait(self.app.orientation);
                            let owed = self.task.handle(
                                command,
                                &mut self.card,
                                &mut self.host,
                                &mut self.store,
                                &mut self.metrics,
                                &mut self.sync,
                                portrait,
                            );
                            if let Some(owed) = owed {
                                self.task.abandon_rescan(owed, &mut self.host);
                            }
                            self.deliver();
                            // A requeue goes back on the channel, where the
                            // drain finds it within its budget.
                            while let Some(command) = self.host.requeued.pop_front() {
                                self.queue.push_back(command);
                            }
                            sleep.applied();
                        }
                        Drained::RequeueAndRefuse => {
                            self.queue.push_front(command);
                            sleep.requeued(true);
                        }
                    },
                },
                SleepAction::FlushProgress => {
                    let stored = self
                        .task
                        .flush_pending_progress(&mut self.card, &mut self.store);
                    sleep.flushed(stored);
                }
                SleepAction::Refuse(refusal) => return Some(refusal),
                SleepAction::Proceed => return None,
            }
        }
    }

    /// Whether a pick's rescan is owed and not yet run.
    pub fn rescan_owed(&self) -> bool {
        self.owed_rescan.is_some()
    }

    /// The frame on screen now.
    pub fn frame(&self) -> Option<RenderRequest> {
        self.last_render
    }

    /// Press a button, and let both tasks run until neither owes anything.
    pub fn press(&mut self, button: Button) {
        self.press_only(button);
        self.settle();
    }

    /// Dispatch a touch UI action and let storage settle.
    #[cfg(feature = "touch-ui")]
    pub fn touch(&mut self, action: app_core::touch::UiAction) {
        self.apply_event_only(InputEvent::Touch {
            action,
            frame_epoch: 0,
        });
        self.settle();
    }

    /// Pick `choice` on the Type sheet, opening the sheet over the page when
    /// it is closed, and close it, which lays the book out again.
    #[cfg(feature = "touch-ui")]
    pub fn choose_type(&mut self, choice: app_core::touch::UiAction) {
        self.sample_type(choice);
        self.touch(app_core::touch::UiAction::DismissReadingOverlay);
    }

    /// [`Device::choose_type`], leaving the storage task's work queued.
    #[cfg(feature = "touch-ui")]
    pub fn choose_type_only(&mut self, choice: app_core::touch::UiAction) {
        self.sample_type(choice);
        self.touch_only(app_core::touch::UiAction::DismissReadingOverlay);
    }

    /// Pick `choice` on the Type sheet and leave the sheet open.
    #[cfg(feature = "touch-ui")]
    pub fn sample_type(&mut self, choice: app_core::touch::UiAction) {
        use app_core::{touch::UiAction, ReadingOverlay};
        for overlay in [ReadingOverlay::TouchHub, ReadingOverlay::TouchTypeSheet] {
            if self.app.reading_overlay != ReadingOverlay::TouchTypeSheet {
                self.touch(UiAction::OpenReadingOverlay(overlay));
            }
        }
        self.touch(choice);
    }

    /// Dispatch a touch UI action and queue what it owes, running nothing.
    #[cfg(feature = "touch-ui")]
    pub fn touch_only(&mut self, action: app_core::touch::UiAction) {
        self.apply_event_only(InputEvent::Touch {
            action,
            frame_epoch: 0,
        });
    }

    #[cfg(feature = "touch-ui")]
    pub fn home_tap(&mut self) {
        self.apply_event_only(InputEvent::HomeTap {
            battery_percent: self.app.battery_percent,
        });
        self.settle();
    }

    /// Press a button and queue what it owes, running nothing.
    pub fn press_only(&mut self, button: Button) {
        self.apply_event_only(InputEvent::button(button));
    }

    fn apply_event_only(&mut self, event: InputEvent) {
        self.host.presses += 1;
        let previous = self.app;
        self.app = self.app.apply_input(CTX, event);
        self.host.library_browse_request = self.app.library_browse.request_id();
        let request_id = self.next_request_id;
        let command = storage_command_for_transition(&previous, &self.app, request_id);
        self.dispatch_transition(&previous, command, request_id, None);
        if app_core::progress_owed(&previous, &self.app, command.as_ref()) {
            self.queue
                .push_back(app_core::store_progress_command(&self.app));
        }
        if let Some(command) = library_browse_command_for_transition(&previous, &self.app) {
            self.queue.push_back(command);
        }
        if let Some(command) = library_action_command_for_transition(&previous, &self.app) {
            self.queue.push_back(command);
        }
        if self.host.type_relayout_request_id.is_none() {
            self.render();
        }
    }

    /// The fold an open owes, stamped with the catalog a `RowIsBook` was
    /// resolved in, as `dispatch_transition_storage` stamps it.
    fn dispatch_transition(
        &mut self,
        previous_state: &ReaderState,
        command: Option<StorageCommand>,
        request_id: u32,
        catalog_fence: Option<u32>,
    ) {
        let Some(command) = command else {
            return;
        };
        let command = match command {
            StorageCommand::OpenBook {
                request_id,
                book_id,
                index,
                chapter,
                target_pages,
                type_settings,
                font_list,
                portrait,
                previous,
                pointer,
                catalog_epoch,
                resolve_place,
                resume_at_start,
            } => StorageCommand::OpenBook {
                request_id,
                book_id,
                index,
                chapter,
                target_pages,
                type_settings,
                font_list,
                portrait,
                previous,
                pointer,
                catalog_epoch: catalog_fence.or(catalog_epoch),
                resolve_place,
                resume_at_start,
            },
            other => other,
        };
        // The id is committed only when a reader command goes out.
        if command_carries_request(&command) {
            self.host.latest_request = request_id;
            self.next_request_id = request_id + 1;
            let hold = app_core::open_hold(&command, previous_state);
            if let Some(book_id) = hold.opening_book {
                self.opening_book = Some(book_id);
                self.opening_request_tag = hold.opening_request_tag;
                self.open_hold_kind = hold.kind;
                self.open_rollback = hold.rollback;
                #[cfg(feature = "touch-ui")]
                if hold.kind == Some(app_core::OpenHoldKind::TypeRelayout) {
                    self.app.set_touch_relayout_pending(true);
                    self.host.type_relayout_request_id = Some(request_id);
                }
            }
        }
        self.queue.push_back(command);
    }

    fn render(&mut self) {
        self.last_render = Some(self.app.render_request(RenderKind::Page));
    }

    /// Run the storage task until it owes nothing: an owed rescan, the queued
    /// commands, then background slices, each event folded into the app as
    /// it arrives.
    pub fn settle(&mut self) {
        for _ in 0..10_000 {
            if self.rescan_owed() {
                self.rescan();
                continue;
            }
            if self.handle_one() {
                continue;
            }
            if let Some(command) = self.host.requeued.pop_front() {
                self.queue.push_back(command);
                continue;
            }
            if self.task.background_owed(&self.store, self.last_render)
                && !self.store.text_holds_toc()
            {
                self.task.background_step(
                    &mut self.card,
                    &mut self.host,
                    &mut self.store,
                    &mut self.metrics,
                    self.last_render,
                );
                self.deliver();
                continue;
            }
            #[cfg(feature = "outline-fonts")]
            if self.metrics.letters_owed() {
                self.metrics.draw_letters_ahead(|| 0);
                continue;
            }
            return;
        }
        panic!("the storage task never went quiet");
    }

    /// Queue a storage command as if the storage task's channel received it.
    pub fn send(&mut self, command: StorageCommand) {
        self.queue.push_back(command);
    }

    /// Run the queued commands only: no requeued command, no background
    /// slice, and no owed rescan, all of which the firmware reaches only
    /// after a wait. Stops at a pick that leaves a rescan owed, as the
    /// firmware's storage branch stands down there.
    pub fn run_queued(&mut self) {
        while self.handle_one() {}
    }

    /// Run the rescan a pick left owed, as the firmware's loop does after its
    /// wait, with whatever the app asked for meanwhile already on screen.
    pub fn rescan(&mut self) {
        let owed = self.owed_rescan.take().expect("a rescan is owed");
        self.before_rescan.push(self.last_render);
        // What the app task published before it last yielded.
        self.host.library_browse_request = self.app.library_browse.request_id();
        let portrait = app_core::is_portrait(self.app.orientation);
        self.task.rescan(
            owed,
            &mut self.card,
            &mut self.host,
            &mut self.store,
            &mut self.metrics,
            portrait,
        );
        self.deliver();
    }

    /// Run one background slice, as the firmware does after its wait.
    pub fn step_background(&mut self) {
        self.host.last_background_build_step = None;
        self.task.background_step(
            &mut self.card,
            &mut self.host,
            &mut self.store,
            &mut self.metrics,
            self.last_render,
        );
        self.deliver();
        while let Some(command) = self.host.requeued.pop_front() {
            self.queue.push_back(command);
        }
    }

    /// Run one background slice and leave what it sends on the channel, as
    /// when a sleep reaches the storage task before the app task has taken
    /// the slice's events. They stay in `host.events`.
    pub fn step_background_unseen(&mut self) {
        self.host.last_background_build_step = None;
        self.task.background_step(
            &mut self.card,
            &mut self.host,
            &mut self.store,
            &mut self.metrics,
            self.last_render,
        );
        while let Some(command) = self.host.requeued.pop_front() {
            self.queue.push_back(command);
        }
    }

    /// Apply the next queued command. False with nothing queued, or while a
    /// rescan is owed: storage stands down for the pick's second half.
    pub fn handle_one(&mut self) -> bool {
        self.handle_one_with(|_| {})
    }

    /// Run the next queued command, with `during_note` as what the reader
    /// does while the firmware paints the rescan note: after the app has
    /// folded `Rescanning` and before the loop runs the scan it owes. Presses
    /// there reduce at once, as the app task runs during the refresh, and the
    /// commands they queue wait behind the pick's second half, as the
    /// firmware's storage branch stands down for it.
    pub fn handle_one_with(&mut self, during_note: impl FnOnce(&mut Device)) -> bool {
        if self.rescan_owed() {
            return false;
        }
        let Some(command) = self.queue.pop_front() else {
            return false;
        };
        let portrait = app_core::is_portrait(self.app.orientation);
        let owed = self.task.handle(
            command,
            &mut self.card,
            &mut self.host,
            &mut self.store,
            &mut self.metrics,
            &mut self.sync,
            portrait,
        );
        self.deliver();
        // The firmware paints the note here and leaves the scan to its loop,
        // and the app runs while the panel refreshes.
        self.owed_rescan = owed;
        if self.rescan_owed() {
            during_note(self);
        }
        true
    }

    /// Run a catalog refresh while dropping the optional `Scanned` notice (and
    /// delivering `FolderListed`), modelling a full event channel dropping `Scanned`.
    #[cfg(feature = "touch-ui")]
    pub fn run_refresh_dropping_scanned(&mut self) {
        let portrait = app_core::is_portrait(self.app.orientation);
        let owed = self.task.handle(
            StorageCommand::RefreshCatalog,
            &mut self.card,
            &mut self.host,
            &mut self.store,
            &mut self.metrics,
            &mut self.sync,
            portrait,
        );
        if let Some(owed) = owed {
            self.task.abandon_rescan(owed, &mut self.host);
        }
        self.host
            .events
            .retain(|event| !matches!(event, LibraryEvent::Scanned { .. }));
        self.deliver();
        while let Some(command) = self.host.requeued.pop_front() {
            self.queue.push_back(command);
        }
    }

    /// Put a book in `path` and run a rescan? Just put + call `refresh`.
    /// Deliver the storage task's events into the app, as the app task does,
    /// dispatching whatever a fold owes.
    fn deliver(&mut self) {
        let events = std::mem::take(&mut self.host.events);
        for event in events {
            self.log.push(event);
            if let (LibraryEvent::CustomFont { kept, .. }, Some(rollback)) =
                (event, self.open_rollback.as_mut())
            {
                rollback.font_packs_rescanned(kept);
            }
            let before = self.app;
            let answered =
                app_core::open_answered_by(&event, self.opening_book, self.opening_request_tag);
            #[cfg(feature = "touch-ui")]
            let matched_jump = self.open_hold_kind == Some(app_core::OpenHoldKind::JumpChapter)
                && app_core::open_answered_by(&event, self.opening_book, self.opening_request_tag);
            #[cfg(not(feature = "touch-ui"))]
            let matched_jump = false;
            #[cfg(feature = "touch-ui")]
            let matched_relayout = self.open_hold_kind
                == Some(app_core::OpenHoldKind::TypeRelayout)
                && app_core::open_answered_by(&event, self.opening_book, self.opening_request_tag);
            #[cfg(not(feature = "touch-ui"))]
            let matched_relayout = false;
            #[cfg(feature = "touch-ui")]
            if matched_relayout
                && matches!(
                    event,
                    LibraryEvent::Loaded {
                        place_pending: true,
                        ..
                    }
                )
            {
                self.app = self.app.apply_library_event(CTX, event);
                continue;
            }
            if matched_relayout {
                self.host.type_relayout_request_id = None;
                #[cfg(feature = "touch-ui")]
                self.app.set_touch_relayout_pending(false);
            }
            #[cfg(feature = "touch-ui")]
            let jump_origin = self
                .open_rollback
                .as_ref()
                .map(|origin| (origin.book_id, origin.chapter, origin.page));
            if let LibraryEvent::BookOpenFailed {
                book_id,
                catalog_mismatch,
                catalog_epoch,
                ..
            } = event
            {
                if self.opening_book.is_some() {
                    if !app_core::open_answered_by(
                        &event,
                        self.opening_book,
                        self.opening_request_tag,
                    ) {
                        continue;
                    }
                    self.opening_book = None;
                    self.opening_request_tag = None;
                    self.open_hold_kind = None;
                    if catalog_mismatch {
                        if let Some(epoch) = catalog_epoch {
                            self.app.catalog_epoch = epoch;
                        }
                    }
                    if let Some(rollback) = self.open_rollback.take() {
                        #[cfg(feature = "touch-ui")]
                        if matched_jump {
                            self.app = self.app.restore_after_failed_jump(rollback);
                        } else {
                            self.app = self.app.restore_after_failed_open(rollback);
                        }
                        #[cfg(not(feature = "touch-ui"))]
                        {
                            self.app = self.app.restore_after_failed_open(rollback);
                        }
                    }
                    #[cfg(feature = "touch-ui")]
                    if catalog_mismatch || self.app.has_stale_touch_sd_book() {
                        self.app.invalidate_stale_reading_session(CTX);
                    }
                } else {
                    if catalog_mismatch {
                        if let Some(epoch) = catalog_epoch {
                            self.app.catalog_epoch = epoch;
                        }
                    }
                    #[cfg(feature = "touch-ui")]
                    let invalidated = if catalog_mismatch
                        && self.app.book_id == book_id
                        && self.app.input_model == app_core::UiInputModel::TouchFirst
                        && (matches!(self.app.view, AppView::Reading | AppView::Chapters)
                            || self.app.active_book_epoch.is_some())
                    {
                        self.app.invalidate_stale_reading_session(CTX);
                        true
                    } else {
                        false
                    };
                    #[cfg(not(feature = "touch-ui"))]
                    let invalidated = false;
                    #[cfg(not(feature = "touch-ui"))]
                    let _ = book_id;
                    if !invalidated {
                        continue;
                    }
                }
            } else if app_core::is_stale_open_reply(
                &event,
                self.opening_book,
                self.opening_request_tag,
            ) {
                continue;
            } else {
                #[cfg(feature = "touch-ui")]
                if self.open_hold_kind == Some(app_core::OpenHoldKind::TypeRelayout)
                    && matches!(event, LibraryEvent::Scanned { .. })
                {
                    let preview = self.app.apply_library_event(CTX, event);
                    if preview.view != AppView::Reading || preview.has_stale_touch_sd_book() {
                        let rollback = self.open_rollback.take();
                        self.opening_book = None;
                        self.opening_request_tag = None;
                        self.open_hold_kind = None;
                        self.host.type_relayout_request_id = None;
                        let mut restored = if let Some(rollback) = rollback {
                            self.app.restore_after_failed_open(rollback)
                        } else {
                            self.app
                        };
                        restored.set_touch_relayout_pending(false);
                        self.app = restored.apply_library_event(CTX, event);
                        self.render();
                        continue;
                    }
                }
                if app_core::open_answered_by(&event, self.opening_book, self.opening_request_tag) {
                    let kind = self.open_hold_kind.take();
                    self.opening_book = None;
                    self.opening_request_tag = None;
                    #[cfg(feature = "touch-ui")]
                    if matches!(event, LibraryEvent::BookOpenUnreadable { .. }) {
                        if let Some(rollback) = self.open_rollback.take() {
                            match kind {
                                Some(
                                    app_core::OpenHoldKind::OpenBook
                                    | app_core::OpenHoldKind::TypeRelayout,
                                ) => {
                                    self.app.recover_unreadable_relayout(CTX, rollback);
                                }
                                Some(app_core::OpenHoldKind::JumpChapter) => {
                                    self.app = self.app.restore_after_failed_jump(rollback);
                                }
                                None => {}
                            }
                        }
                    }
                    #[cfg(feature = "touch-ui")]
                    if kind == Some(app_core::OpenHoldKind::JumpChapter)
                        && matches!(
                            event,
                            LibraryEvent::Loaded {
                                jump_landing: app_core::JumpLanding::OriginRestored,
                                ..
                            }
                        )
                    {
                        if let Some(rollback) = self.open_rollback.take() {
                            self.app = self.app.recover_jump_origin(rollback);
                        }
                    }
                    let _ = kind;
                    self.open_rollback = None;
                }
                self.app = self.app.apply_library_event(CTX, event);
                #[cfg(feature = "touch-ui")]
                if matched_relayout {
                    self.app.set_touch_relayout_pending(false);
                }
                #[cfg(feature = "touch-ui")]
                if matches!(
                    self.open_hold_kind,
                    Some(
                        app_core::OpenHoldKind::JumpChapter | app_core::OpenHoldKind::TypeRelayout
                    )
                ) {
                    continue;
                }
            }
            // The app task owes nothing for a font rescan the screen does not
            // show, not even a save of the typeface it fell back to.
            if matches!(event, LibraryEvent::CustomFont { .. })
                && self.app.view != AppView::Settings
                && !self.app.reading_overlay.is_touch_type_sheet()
                && (self.opening_book.is_some()
                    || !app_core::reading_typeface_lost(&before, &self.app))
            {
                continue;
            }
            // As the app task does: a restore into Reading continues the
            // restored book, rather than switching from the boot placeholder.
            let before = if matches!(event, LibraryEvent::Restored { .. })
                && before.view == AppView::Home
                && self.app.view == AppView::Reading
            {
                ReaderState {
                    view: before.view,
                    selection: before.selection,
                    ..self.app
                }
            } else {
                before
            };
            self.host.library_browse_request = self.app.library_browse.request_id();
            let request_id = self.next_request_id;
            let rolled_back = matches!(
                event,
                LibraryEvent::BookOpenFailed { .. } | LibraryEvent::BookOpenUnreadable { .. }
            ) || app_core::jump_recovery_reply(&event);
            let reopen = (answered && self.opening_book.is_none())
                .then(|| app_core::reopen_after_lost_typeface(&event, &self.app, request_id))
                .flatten();
            let before = if reopen.is_some() { self.app } else { before };
            let command = if reopen.is_some() {
                reopen
            } else if rolled_back || matched_jump || matched_relayout {
                None
            } else {
                storage_command_for_transition(&before, &self.app, request_id)
            };
            let fence = match event {
                LibraryEvent::RowIsBook { catalog_epoch, .. } => Some(catalog_epoch),
                _ => None,
            };
            #[cfg(feature = "touch-ui")]
            let origin = if matches!(event, LibraryEvent::CustomFont { .. }) {
                self.app.font_rescan_origin(&before)
            } else {
                before
            };
            #[cfg(not(feature = "touch-ui"))]
            let origin = before;
            self.dispatch_transition(&origin, command, request_id, fence);
            if let Some(command) = library_browse_command_for_transition(&before, &self.app) {
                self.queue.push_back(command);
            }
            #[cfg(feature = "touch-ui")]
            let save_jump = matched_jump
                && reopen.is_none()
                && app_core::jump_landing_progress_owed(jump_origin, &self.app, &event);
            #[cfg(not(feature = "touch-ui"))]
            let save_jump = false;
            if save_jump
                || (!rolled_back
                    && !matched_jump
                    && !matched_relayout
                    && app_core::progress_owed(&before, &self.app, command.as_ref()))
            {
                self.queue
                    .push_back(app_core::store_progress_command(&self.app));
            }
            self.render();
        }
    }

    // -- Navigation, by what is on the screen ------------------------------

    /// From Home, the library.
    pub fn open_library(&mut self) {
        if self.app.view != AppView::Library {
            self.press(Button::Back);
        }
        assert_eq!(self.app.view, AppView::Library, "the library is open");
    }

    /// Names of the rows the Library shows, folders and books alike.
    pub fn rows(&self) -> Vec<String> {
        self.store
            .folder_rows()
            .iter()
            .map(|row| row.name.as_str().to_owned())
            .collect()
    }

    /// Labels the Library renders: metadata titles for books, physical names
    /// for folders. `rows()` deliberately keeps names for navigation.
    pub fn labels(&self) -> Vec<String> {
        self.store
            .folder_rows()
            .iter()
            .map(|row| {
                if row.is_dir {
                    row.name.as_str().to_owned()
                } else {
                    row.display_label.as_str().to_owned()
                }
            })
            .collect()
    }

    /// Move the cursor to the row named `name` and press Confirm.
    pub fn choose(&mut self, name: &str) {
        self.point_at(name);
        self.press(Button::Confirm);
    }

    /// Move the cursor to the row named `name`.
    pub fn point_at(&mut self, name: &str) {
        let rows = self.rows();
        let index = rows
            .iter()
            .position(|row| row == name)
            .unwrap_or_else(|| panic!("no row {name:?} in {rows:?}"));
        let start = self.store.folder_start();
        while usize::from(self.app.selection) < start + index {
            self.press(Button::Next);
        }
        while usize::from(self.app.selection) > start + index {
            self.press(Button::Previous);
        }
    }

    /// Turn `pages` pages forward.
    pub fn turn(&mut self, pages: u32) {
        for _ in 0..pages {
            self.press(Button::PageNext);
        }
    }

    /// Events of a kind this power-on, for assertions.
    pub fn saw(&self, matches: impl Fn(&LibraryEvent) -> bool) -> bool {
        self.log.iter().any(matches)
    }
}

fn command_carries_request(command: &StorageCommand) -> bool {
    matches!(
        command,
        StorageCommand::OpenBook { .. }
            | StorageCommand::ExtendSection { .. }
            | StorageCommand::LoadChapters { .. }
            | StorageCommand::JumpChapter { .. }
    )
}
