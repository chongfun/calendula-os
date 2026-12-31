//! A FAT card in memory whose power can go at any write.

#![allow(dead_code)] // Each test binary builds its own copy and uses part of it.

use std::cell::RefCell;
use std::rc::Rc;

use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, Directory, TimeSource, Timestamp, VolumeIdx,
    VolumeManager,
};

const BLOCK_BYTES: usize = 512;
const DISK_BLOCKS: u32 = 32 * 1024;
const PART_START_BLOCK: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CutMode {
    /// Refuse the write without modifying the disk.
    BeforeWrite,
    /// Land the cut write on the disk and then report failure (ambiguous write).
    AfterWrite,
}

struct RamDisk {
    data: RefCell<Vec<u8>>,
    /// Writes from this number onward fail according to `cut_mode`, which
    /// stands in for a power cut.
    fail_writes_from: RefCell<Option<u32>>,
    cut_mode: RefCell<CutMode>,
    writes_seen: RefCell<u32>,
    /// Reads from this number onward report failure.
    fail_reads_from: RefCell<Option<u32>>,
    /// When true, reads fail once `writes_seen` reaches `fail_writes_from`.
    fail_reads_after_write_cut: RefCell<bool>,
    reads_seen: RefCell<u32>,
}

#[derive(Debug)]
pub struct DiskError;

impl core::fmt::Display for DiskError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "injected disk error")
    }
}

impl std::error::Error for DiskError {}

/// Shared so a test can look at the image after handing the card to a volume
/// manager, and put back what a half-finished move took away.
#[derive(Clone)]
pub struct SharedDisk(Rc<RamDisk>);

impl SharedDisk {
    pub fn image(&self) -> Vec<u8> {
        self.0.data.borrow().clone()
    }

    pub fn restore(&self, image: &[u8]) {
        self.0.data.borrow_mut().copy_from_slice(image);
    }

    /// Cut the power before the `n`th write from now on.
    pub fn cut_writes_from(&self, n: Option<u32>) {
        self.cut_writes_from_mode(n, CutMode::BeforeWrite);
    }

    /// Cut the power at the `n`th write from now on using `mode`.
    pub fn cut_writes_from_mode(&self, n: Option<u32>, mode: CutMode) {
        *self.0.writes_seen.borrow_mut() = 0;
        *self.0.fail_writes_from.borrow_mut() = n;
        *self.0.cut_mode.borrow_mut() = mode;
    }

    pub fn writes_seen(&self) -> u32 {
        *self.0.writes_seen.borrow()
    }

    /// Fail reads from the `n`th read onward.
    pub fn cut_reads_from(&self, n: Option<u32>) {
        *self.0.reads_seen.borrow_mut() = 0;
        *self.0.fail_reads_from.borrow_mut() = n;
    }

    pub fn reads_seen(&self) -> u32 {
        *self.0.reads_seen.borrow()
    }

    /// Fail reads once an injected write cut has been hit.
    pub fn fail_reads_after_write_cut(&self, enable: bool) {
        *self.0.fail_reads_after_write_cut.borrow_mut() = enable;
    }
}

impl BlockDevice for SharedDisk {
    type Error = DiskError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), DiskError> {
        self.0.read(blocks, start)
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), DiskError> {
        self.0.write(blocks, start)
    }

    fn num_blocks(&self) -> Result<BlockCount, DiskError> {
        self.0.num_blocks()
    }
}

impl BlockDevice for RamDisk {
    type Error = DiskError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), DiskError> {
        {
            let mut seen = self.reads_seen.borrow_mut();
            *seen += 1;
            if let Some(from) = *self.fail_reads_from.borrow() {
                if *seen >= from {
                    return Err(DiskError);
                }
            }
            if *self.fail_reads_after_write_cut.borrow() {
                if let Some(write_from) = *self.fail_writes_from.borrow() {
                    if *self.writes_seen.borrow() >= write_from {
                        return Err(DiskError);
                    }
                }
            }
        }
        let data = self.data.borrow();
        for (i, block) in blocks.iter_mut().enumerate() {
            let at = (start.0 as usize + i) * BLOCK_BYTES;
            block.copy_from_slice(&data[at..at + BLOCK_BYTES]);
        }
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), DiskError> {
        let mut fail = false;
        let mut skip_copy = false;
        {
            let mut seen = self.writes_seen.borrow_mut();
            *seen += 1;
            if let Some(from) = *self.fail_writes_from.borrow() {
                if *seen >= from {
                    fail = true;
                    skip_copy = *self.cut_mode.borrow() == CutMode::BeforeWrite || *seen > from;
                }
            }
        }
        if skip_copy {
            return Err(DiskError);
        }
        let mut data = self.data.borrow_mut();
        for (i, block) in blocks.iter().enumerate() {
            let at = (start.0 as usize + i) * BLOCK_BYTES;
            data[at..at + BLOCK_BYTES].copy_from_slice(&block[..]);
        }
        if fail {
            Err(DiskError)
        } else {
            Ok(())
        }
    }

    fn num_blocks(&self) -> Result<BlockCount, DiskError> {
        Ok(BlockCount(DISK_BLOCKS))
    }
}

pub struct StaticTime;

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

pub type Mgr = VolumeManager<SharedDisk, StaticTime, 8, 8, 1>;
pub type Dir<'a> = Directory<'a, SharedDisk, StaticTime, 8, 8, 1>;

fn format_disk() -> Vec<u8> {
    let mut disk = vec![0u8; DISK_BLOCKS as usize * BLOCK_BYTES];
    let part_blocks = DISK_BLOCKS - PART_START_BLOCK;
    let mut partition = vec![0u8; part_blocks as usize * BLOCK_BYTES];
    fatfs::format_volume(
        std::io::Cursor::new(partition.as_mut_slice()),
        fatfs::FormatVolumeOptions::new().fat_type(fatfs::FatType::Fat16),
    )
    .expect("format");
    disk[PART_START_BLOCK as usize * BLOCK_BYTES..].copy_from_slice(&partition);
    let entry = 446;
    disk[entry + 4] = 0x06;
    disk[entry + 8..entry + 12].copy_from_slice(&PART_START_BLOCK.to_le_bytes());
    disk[entry + 12..entry + 16].copy_from_slice(&part_blocks.to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;
    disk
}

pub fn new_card() -> SharedDisk {
    SharedDisk(Rc::new(RamDisk {
        data: RefCell::new(format_disk()),
        fail_writes_from: RefCell::new(None),
        cut_mode: RefCell::new(CutMode::BeforeWrite),
        writes_seen: RefCell::new(0),
        fail_reads_from: RefCell::new(None),
        fail_reads_after_write_cut: RefCell::new(false),
        reads_seen: RefCell::new(0),
    }))
}

pub fn open_mgr(disk: SharedDisk) -> Mgr {
    VolumeManager::new_with_limits(disk, StaticTime, 5000)
}

pub fn open_dirs(mgr: &Mgr) -> (Dir<'_>, Dir<'_>) {
    let volume = mgr.open_volume(VolumeIdx(0)).expect("volume");
    let raw_volume = volume.to_raw_volume();
    let raw_root = mgr.open_root_dir(raw_volume).expect("root");
    let root = Directory::new(raw_root, mgr);
    if root.open_dir("BOOKS").is_err() {
        root.make_dir_in_dir("BOOKS").expect("make BOOKS");
    }
    let raw_root = mgr.open_root_dir(raw_volume).expect("reopen root");
    let raw_books = mgr.open_dir(raw_root, "BOOKS").expect("open BOOKS");
    mgr.close_dir(raw_root).expect("close spare root");
    (root, Directory::new(raw_books, mgr))
}
