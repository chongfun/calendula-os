//! An SD card in memory: an MBR, one FAT16 partition, and only the blocks
//! something has written.

use std::cell::RefCell;
use std::rc::Rc;

use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, Directory, Mode, VolumeIdx, VolumeManager,
};
use storage::card::{Root, SessionError, StaticTime};

const BLOCK_BYTES: usize = 512;
const PART_START: u32 = 64;
const RESERVED_BLOCKS: u32 = 1;
const FATS: u32 = 2;
const ROOT_ENTRIES: u32 = 512;
/// 16 KB clusters, as the cards the firmware is measured on use.
const CLUSTER_BLOCKS: u32 = 32;
/// Inside FAT16's 4,085 to 65,524. About 1 GB, which costs nothing until it
/// is written.
const CLUSTERS: u32 = 65_000;
const FAT_BLOCKS: u32 = ((CLUSTERS + 2) * 2).div_ceil(BLOCK_BYTES as u32);
const ROOT_BLOCKS: u32 = ROOT_ENTRIES * 32 / BLOCK_BYTES as u32;
const PART_BLOCKS: u32 =
    RESERVED_BLOCKS + FATS * FAT_BLOCKS + ROOT_BLOCKS + CLUSTERS * CLUSTER_BLOCKS;
const DISK_BLOCKS: u32 = PART_START + PART_BLOCKS;

/// Blocks are kept in runs of this many, so a book is not one allocation per
/// block.
const RUN_BLOCKS: usize = 64;
type Run = Box<[u8; RUN_BLOCKS * BLOCK_BYTES]>;

const BOOKS_DIR: &str = "BOOKS";
/// Longer names are cut. The reader shows the book's own title, so the file
/// name only has to be one the card can hold.
const MAX_STEM_BYTES: usize = 100;

/// A block outside the card. The reader treats it as any card failure.
#[derive(Debug)]
pub struct OutOfRange;

impl core::fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("block outside the card")
    }
}

impl core::error::Error for OutOfRange {}

/// The card's blocks. A block nothing has written reads as zeroes.
#[derive(Clone)]
pub struct RamDisk {
    runs: Rc<RefCell<Vec<Option<Run>>>>,
}

impl RamDisk {
    fn place(block: u32) -> Result<(usize, usize), OutOfRange> {
        if block >= DISK_BLOCKS {
            return Err(OutOfRange);
        }
        let block = block as usize;
        Ok((block / RUN_BLOCKS, (block % RUN_BLOCKS) * BLOCK_BYTES))
    }
}

impl BlockDevice for RamDisk {
    type Error = OutOfRange;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), OutOfRange> {
        let runs = self.runs.borrow();
        for (number, block) in (start.0..).zip(blocks.iter_mut()) {
            let (run, at) = Self::place(number)?;
            match &runs[run] {
                Some(run) => block.contents.copy_from_slice(&run[at..at + BLOCK_BYTES]),
                None => block.contents.fill(0),
            }
        }
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), OutOfRange> {
        let mut runs = self.runs.borrow_mut();
        for (number, block) in (start.0..).zip(blocks) {
            let (run, at) = Self::place(number)?;
            let run = runs[run].get_or_insert_with(|| Box::new([0; RUN_BLOCKS * BLOCK_BYTES]));
            run[at..at + BLOCK_BYTES].copy_from_slice(&block.contents);
        }
        Ok(())
    }

    fn num_blocks(&self) -> Result<BlockCount, OutOfRange> {
        Ok(BlockCount(DISK_BLOCKS))
    }
}

/// The card as the storage code opens it: one volume manager per session, as
/// the firmware makes one.
#[derive(Clone)]
pub struct RamCard {
    disk: RamDisk,
}

impl RamCard {
    /// A freshly formatted card with nothing on it.
    pub fn blank() -> Self {
        let runs = (DISK_BLOCKS as usize).div_ceil(RUN_BLOCKS);
        let disk = RamDisk {
            runs: Rc::new(RefCell::new(vec![None; runs])),
        };
        let put = |block: u32, contents: [u8; BLOCK_BYTES]| {
            disk.write(&[Block { contents }], BlockIdx(block))
                .expect("the format writes inside the card");
        };
        put(0, partition_table());
        put(PART_START, boot_sector());
        let mut fat = [0u8; BLOCK_BYTES];
        fat[..4].copy_from_slice(&[0xF8, 0xFF, 0xFF, 0xFF]);
        for copy in 0..FATS {
            put(PART_START + RESERVED_BLOCKS + copy * FAT_BLOCKS, fat);
        }
        Self { disk }
    }

    /// Start a book on the card under a name made from `name`, and return the
    /// short name its bytes are added under.
    pub fn create_book(&mut self, name: &str) -> Option<String> {
        let long = book_file_name(name);
        self.with_books(|books| {
            let file = books.create_file_in_dir_lfn(&long).ok()?;
            file.close().ok()?;
            let mut buffer = [0u8; 512];
            let mut names = embedded_sdmmc::LfnBuffer::new(&mut buffer);
            let mut alias = None;
            books
                .iterate_dir_lfn(&mut names, |entry, found| {
                    if found == Some(long.as_str())
                        || (found.is_none() && entry.name.to_string().eq_ignore_ascii_case(&long))
                    {
                        alias = Some(entry.name.to_string());
                    }
                    core::ops::ControlFlow::Continue(())
                })
                .ok()?;
            alias
        })
    }

    /// Add `bytes` to the end of the book `create_book` started.
    pub fn append_book(&mut self, alias: &str, bytes: &[u8]) -> Option<()> {
        self.with_books(|books| {
            let file = books.open_file_in_dir(alias, Mode::ReadWriteAppend).ok()?;
            file.write(bytes).ok()?;
            file.close().ok()
        })
    }

    fn with_books<R>(
        &mut self,
        f: impl FnOnce(&Directory<'_, RamDisk, StaticTime, 8, 8, 1>) -> Option<R>,
    ) -> Option<R> {
        use storage::card::Card;
        self.with_root(|root| {
            if root.find_directory_entry(BOOKS_DIR).is_err() {
                root.make_dir_in_dir(BOOKS_DIR).ok()?;
            }
            f(&root.open_dir(BOOKS_DIR).ok()?)
        })
        .ok()?
    }
}

impl storage::card::Card for RamCard {
    type Device<'a> = RamDisk;

    fn with_root<R>(
        &mut self,
        f: impl for<'a> FnOnce(&Root<'a, RamDisk>) -> R,
    ) -> Result<R, SessionError> {
        let manager: VolumeManager<RamDisk, StaticTime, 8, 8, 1> =
            VolumeManager::new_with_limits(self.disk.clone(), StaticTime, 5000);
        let volume = manager
            .open_volume(VolumeIdx(0))
            .map_err(|_| SessionError::Volume)?;
        let root = volume.open_root_dir().map_err(|_| SessionError::Root)?;
        Ok(f(&root))
    }
}

/// `name` as a file name a FAT card takes, ending in `.epub`.
fn book_file_name(name: &str) -> String {
    let stem = match name.char_indices().rev().nth(4) {
        Some((at, _)) if name[at..].eq_ignore_ascii_case(".epub") => &name[..at],
        _ => name,
    };
    let mut clean = String::new();
    for c in stem.trim().chars() {
        let c = if c.is_control() || c == '\u{FFFF}' || "\"*/:<>?\\|".contains(c) {
            '_'
        } else {
            c
        };
        if clean.len() + c.len_utf8() > MAX_STEM_BYTES {
            break;
        }
        clean.push(c);
    }
    // The scan skips names that start with a dot, as a Mac's sidecars do.
    let clean = clean
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end();
    format!("{}.epub", if clean.is_empty() { "Book" } else { clean })
}

fn partition_table() -> [u8; BLOCK_BYTES] {
    let mut block = [0u8; BLOCK_BYTES];
    let entry = 446;
    block[entry + 4] = 0x06;
    block[entry + 8..entry + 12].copy_from_slice(&PART_START.to_le_bytes());
    block[entry + 12..entry + 16].copy_from_slice(&PART_BLOCKS.to_le_bytes());
    block[510..].copy_from_slice(&[0x55, 0xAA]);
    block
}

fn boot_sector() -> [u8; BLOCK_BYTES] {
    let mut block = [0u8; BLOCK_BYTES];
    block[..11].copy_from_slice(b"\xEB\x3C\x90MSDOS5.0");
    block[11..13].copy_from_slice(&(BLOCK_BYTES as u16).to_le_bytes());
    block[13] = CLUSTER_BLOCKS as u8;
    block[14..16].copy_from_slice(&(RESERVED_BLOCKS as u16).to_le_bytes());
    block[16] = FATS as u8;
    block[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
    block[21] = 0xF8;
    block[22..24].copy_from_slice(&(FAT_BLOCKS as u16).to_le_bytes());
    block[28..32].copy_from_slice(&PART_START.to_le_bytes());
    block[32..36].copy_from_slice(&PART_BLOCKS.to_le_bytes());
    block[36] = 0x80;
    block[38] = 0x29;
    block[43..62].copy_from_slice(b"CALENDULA  FAT16   ");
    block[510..].copy_from_slice(&[0x55, 0xAA]);
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_ones_the_card_takes() {
        assert_eq!(book_file_name("Emma.epub"), "Emma.epub");
        assert_eq!(book_file_name("Emma.EPUB"), "Emma.epub");
        assert_eq!(book_file_name("a/b:c?.epub"), "a_b_c_.epub");
        assert_eq!(book_file_name("a\u{FFFF}b.epub"), "a_b.epub");
        assert_eq!(book_file_name("._Emma.epub"), "_Emma.epub");
        assert_eq!(book_file_name(". .Emma.epub"), "Emma.epub");
        assert_eq!(book_file_name(". . .epub"), "Book.epub");
        assert_eq!(book_file_name(".epub"), "Book.epub");
        assert_eq!(book_file_name(""), "Book.epub");
        assert_eq!(book_file_name("\u{672c}.epub"), "\u{672c}.epub");
        let long = book_file_name(&"\u{e9}".repeat(300));
        assert!(long.len() <= MAX_STEM_BYTES + 5 && long.ends_with(".epub"));
    }

    #[test]
    fn a_short_name_book_is_created_and_found() {
        let mut card = RamCard::blank();
        let alias = card.create_book("Emma.epub").unwrap();
        assert!(!alias.is_empty());
    }

    #[test]
    fn a_book_is_read_back_as_it_was_added() {
        let mut card = RamCard::blank();
        let alias = card.create_book("A Long Name of a Book.epub").unwrap();
        let bytes: Vec<u8> = (0..100_000u32).map(|n| (n % 251) as u8).collect();
        for chunk in bytes.chunks(30_001) {
            card.append_book(&alias, chunk).unwrap();
        }
        let read = card.with_books(|books| {
            let file = books
                .open_file_in_dir(alias.as_str(), Mode::ReadOnly)
                .ok()?;
            let mut out = vec![0u8; file.length() as usize];
            let mut at = 0;
            while at < out.len() {
                at += file.read(&mut out[at..]).ok().filter(|&n| n > 0)?;
            }
            Some(out)
        });
        assert!(read.as_deref() == Some(&bytes[..]));
    }
}
