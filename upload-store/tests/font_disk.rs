//! The custom font slot against a real FAT filesystem, with the power cut
//! before every write.

use std::cell::RefCell;
use std::rc::Rc;

use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, Directory, Mode, TimeSource, Timestamp, VolumeIdx,
    VolumeManager,
};
use proto::font_pack::{FontPackHasher, FONT_PACK_CODEPOINT_COUNT, FONT_PACK_MAGIC};
use upload_store::font_slot::{self, FontError, FontUpload, InstallStatus, MAX_FONT_PACK_BYTES};

const BLOCK_BYTES: usize = 512;
const DISK_BLOCKS: u32 = 32 * 1024;
const PART_START_BLOCK: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CutMode {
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
}

#[derive(Debug)]
struct DiskError;

impl core::fmt::Display for DiskError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "injected disk error")
    }
}

impl std::error::Error for DiskError {}

/// Shared so a test can look at the image after handing the card to a volume
/// manager, and put back what a half-finished move took away.
#[derive(Clone)]
struct SharedDisk(Rc<RamDisk>);

impl SharedDisk {
    fn image(&self) -> Vec<u8> {
        self.0.data.borrow().clone()
    }

    /// Cut the power before the `n`th write from now on.
    fn cut_writes_from(&self, n: Option<u32>) {
        self.cut_writes_from_mode(n, CutMode::BeforeWrite);
    }

    /// Cut the power at the `n`th write from now on using `mode`.
    fn cut_writes_from_mode(&self, n: Option<u32>, mode: CutMode) {
        *self.0.writes_seen.borrow_mut() = 0;
        *self.0.fail_writes_from.borrow_mut() = n;
        *self.0.cut_mode.borrow_mut() = mode;
    }

    fn writes_seen(&self) -> u32 {
        *self.0.writes_seen.borrow()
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

fn new_card() -> SharedDisk {
    SharedDisk(Rc::new(RamDisk {
        data: RefCell::new(format_disk()),
        fail_writes_from: RefCell::new(None),
        cut_mode: RefCell::new(CutMode::BeforeWrite),
        writes_seen: RefCell::new(0),
    }))
}

fn open_mgr(disk: SharedDisk) -> Mgr {
    VolumeManager::new_with_limits(disk, StaticTime, 5000)
}

fn open_dirs(mgr: &Mgr) -> (Dir<'_>, Dir<'_>) {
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

/// A pack with one empty face, padded to span several clusters.
fn pack(name: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0x33; len];
    out[..64 + 64].fill(0);
    out[..4].copy_from_slice(FONT_PACK_MAGIC);
    let name_at = 128u32;
    let data_at = name_at + name.len() as u32;
    for (at, value) in [
        (4, 1u16),
        (6, 64),
        (20, 1),
        (22, FONT_PACK_CODEPOINT_COUNT),
        (24, name.len() as u16),
    ] {
        out[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    for (at, value) in [
        (8, len as u32),
        (28, 64),
        (32, 128),
        (36, name_at),
        (40, data_at),
    ] {
        out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    out[128..data_at as usize].copy_from_slice(name.as_bytes());
    let mut hasher = FontPackHasher::default();
    hasher.update(&out);
    out[12..20].copy_from_slice(&hasher.finish().to_le_bytes());
    out
}

fn upload(root: &Dir<'_>, bytes: &[u8], promised: u32) -> Result<InstallStatus, FontError> {
    let mut upload = FontUpload::begin(root, promised)?;
    for chunk in bytes.chunks(4096) {
        if let Err(error) = upload.write(chunk) {
            upload.abandon();
            return Err(error);
        }
    }
    upload.install(root)
}

fn install(root: &Dir<'_>, bytes: &[u8]) -> Result<InstallStatus, FontError> {
    upload(root, bytes, bytes.len() as u32)
}

fn listing(root: &Dir<'_>) -> String {
    let mut out = [0; 128];
    let piece = font_slot::read_listing(root, &mut out).expect("listing");
    assert_eq!(piece.len as u32, piece.total);
    String::from_utf8(out[..piece.len].to_vec()).expect("text")
}

fn installed(root: &Dir<'_>) -> Option<Vec<u8>> {
    let fonts = root.open_dir("READER").ok()?.open_dir("FONTS").ok()?;
    let file = fonts.open_file_in_dir("CUSTOM.FNT", Mode::ReadOnly).ok()?;
    let mut out = vec![0; file.length() as usize];
    let mut done = 0;
    while done < out.len() {
        done += file.read(&mut out[done..]).expect("read");
    }
    Some(out)
}

fn names(root: &Dir<'_>) -> Vec<String> {
    let mut names = Vec::new();
    root.open_dir("READER")
        .and_then(|reader| reader.open_dir("FONTS"))
        .expect("fonts")
        .iterate_dir(|entry| {
            if !entry.attributes.is_directory() {
                names.push(entry.name.to_string());
            }
            core::ops::ControlFlow::Continue(())
        })
        .expect("iterate");
    names
}

const LEN: usize = 40 * 1024;

#[test]
fn a_pack_is_installed_listed_replaced_and_removed() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    assert_eq!(listing(&root), "");
    font_slot::remove(&root).expect("nothing to remove");

    let first = pack("Gentium", LEN);
    assert_eq!(install(&root, &first), Ok(InstallStatus::Installed));
    assert_eq!(installed(&root), Some(first));
    assert_eq!(listing(&root), format!("{LEN}|Gentium"));

    let second = pack("Vollkorn", LEN + 700);
    assert_eq!(install(&root, &second), Ok(InstallStatus::Installed));
    assert_eq!(installed(&root), Some(second));
    assert_eq!(names(&root), ["CUSTOM.FNT"]);

    font_slot::remove(&root).expect("remove");
    assert_eq!(installed(&root), None);
    assert_eq!(listing(&root), "");
}

#[test]
fn a_bad_pack_is_refused_and_the_installed_one_stays() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    let good = pack("Gentium", LEN);
    install(&root, &good).expect("install");

    let mut flipped = pack("Vollkorn", LEN);
    flipped[LEN - 1] ^= 1;
    let mut longer = pack("Vollkorn", LEN);
    longer.push(0);
    let whole = pack("Vollkorn", LEN);
    let refused = [
        (
            upload(&root, &whole[..LEN / 2], LEN as u32),
            FontError::NotAPack,
        ),
        (install(&root, &whole[..LEN / 2]), FontError::NotAPack),
        (install(&root, &longer), FontError::NotAPack),
        (install(&root, &flipped), FontError::NotAPack),
        (install(&root, b"PK"), FontError::NotAPack),
        (install(&root, b""), FontError::NotAPack),
        (
            upload(&root, &whole, MAX_FONT_PACK_BYTES + 1),
            FontError::TooLarge,
        ),
    ];
    for (at, (outcome, why)) in refused.into_iter().enumerate() {
        assert_eq!(outcome, Err(why), "case {at}");
    }
    let mut dropped = FontUpload::begin(&root, LEN as u32).expect("begin");
    dropped.write(&whole[..4096]).expect("write");
    dropped.abandon();

    assert_eq!(installed(&root), Some(good));
    assert_eq!(names(&root), ["CUSTOM.FNT"]);
}

/// Whatever write the power goes at (before the write lands, or after it
/// lands while reporting failure), the next start finds one whole font: the
/// old one, or the new one.
#[test]
fn a_replacement_survives_a_cut_at_every_write() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        disk.image()
    };

    for mode in [CutMode::BeforeWrite, CutMode::AfterWrite] {
        let mut olds = 0;
        let mut news = 0;
        let mut pending = 0;
        for cut in 1.. {
            let disk = new_card();
            disk.0.data.borrow_mut().copy_from_slice(&start);
            disk.cut_writes_from_mode(Some(cut), mode);
            let outcome = {
                let mgr = open_mgr(disk.clone());
                let (root, _books) = open_dirs(&mgr);
                install(&root, &new)
            };
            if outcome == Ok(InstallStatus::Pending) {
                pending += 1;
            }
            let finished = disk.writes_seen() < cut;
            disk.cut_writes_from(None);

            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            font_slot::settle(&root).expect("settle");
            let found =
                installed(&root).unwrap_or_else(|| panic!("no font after a {mode:?} cut at {cut}"));
            if found == old {
                olds += 1;
            } else {
                assert!(found == new, "a mixed font after a {mode:?} cut at {cut}");
                news += 1;
            }
            // The slot is still usable, and what was left behind is not in it.
            assert_eq!(
                install(&root, &old),
                Ok(InstallStatus::Installed),
                "after a {mode:?} cut at {cut}"
            );
            assert_eq!(
                installed(&root).as_ref(),
                Some(&old),
                "after a {mode:?} cut at {cut}"
            );
            assert_eq!(
                names(&root),
                ["CUSTOM.FNT"],
                "after a {mode:?} cut at {cut}"
            );
            if finished {
                break;
            }
        }
        assert!(olds > 0 && news > 1, "{mode:?}: {olds} old, {news} new");
        assert!(
            pending > 0,
            "{mode:?}: expected at least one pending install"
        );
    }
}

/// Once `CUSTOM.TMP -> CUSTOM.NEW` has committed, a failure in the final
/// `settle` reports `Pending` rather than `Card` and finishes on next settle.
#[test]
fn install_reports_pending_when_settle_fails_after_ready() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        disk.image()
    };

    let mut saw_pending = false;
    for cut in 1.. {
        let disk = new_card();
        disk.0.data.borrow_mut().copy_from_slice(&start);
        disk.cut_writes_from(Some(cut));
        let outcome = {
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            install(&root, &new)
        };
        let finished = disk.writes_seen() < cut;
        disk.cut_writes_from(None);
        if outcome == Ok(InstallStatus::Pending) {
            saw_pending = true;
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            assert!(
                names(&root).iter().any(|name| name == "CUSTOM.NEW"),
                "pending install must leave CUSTOM.NEW on disk"
            );
            font_slot::settle(&root).expect("settle");
            assert_eq!(installed(&root).as_ref(), Some(&new));
            assert_eq!(names(&root), ["CUSTOM.FNT"]);
            break;
        }
        if finished {
            break;
        }
    }
    assert!(saw_pending, "never observed InstallStatus::Pending");
}

/// A second power cut during recovery (`font_slot::settle`) still converges to
/// the new whole font and a usable slot.
#[test]
fn interrupted_recovery_still_finishes_cleanly() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let pending_image = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        assert_eq!(install(&root, &old), Ok(InstallStatus::Installed));
        let fonts = root
            .open_dir("READER")
            .expect("READER")
            .open_dir("FONTS")
            .expect("FONTS");
        let file = fonts
            .open_file_in_dir("CUSTOM.NEW", Mode::ReadWriteCreate)
            .expect("create CUSTOM.NEW");
        file.write(&new).expect("write CUSTOM.NEW");
        file.close().expect("close CUSTOM.NEW");
        disk.image()
    };

    for mode in [CutMode::BeforeWrite, CutMode::AfterWrite] {
        let mut saw_failure = false;
        for cut in 1.. {
            let disk = new_card();
            disk.0.data.borrow_mut().copy_from_slice(&pending_image);
            disk.cut_writes_from_mode(Some(cut), mode);
            let outcome = {
                let mgr = open_mgr(disk.clone());
                let (root, _books) = open_dirs(&mgr);
                font_slot::settle(&root)
            };
            let finished = disk.writes_seen() < cut;
            disk.cut_writes_from(None);
            if outcome.is_err() {
                saw_failure = true;
            }

            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            font_slot::settle(&root).expect("recovery settle");
            assert_eq!(
                installed(&root).as_ref(),
                Some(&new),
                "{mode:?} recovery cut at {cut}"
            );
            assert_eq!(
                names(&root),
                ["CUSTOM.FNT"],
                "{mode:?} recovery cut at {cut}"
            );
            assert_eq!(
                install(&root, &old),
                Ok(InstallStatus::Installed),
                "{mode:?} recovery cut at {cut}"
            );
            if finished {
                break;
            }
        }
        assert!(saw_failure, "{mode:?}: expected at least one failed settle");
    }
}
