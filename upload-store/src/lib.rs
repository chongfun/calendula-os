//! Book storage on the SD card, and the leftovers of an older way of doing it.
//!
//! The upload path itself lives in [`install`]: a book streams into scratch
//! space outside `/BOOKS` and is published by moving its directory entry, with
//! one journalled record covering the swap. Nothing here participates in that.
//!
//! What remains is the small shared vocabulary — removing a file without
//! leaking its cluster chain, comparing long names the way FAT does — and the
//! read side of the label sidecars.
//!
//! Those sidecars are history. Before uploads carried a VFAT long name, a book
//! on the card was an 8.3 alias and its real name lived in `READER/LABELS`.
//! Books written that way are still on people's cards, so the catalog scan
//! still falls back to reading their labels, and deleting a book still clears
//! them. Nothing writes new ones.
//!
//! They are filed under the alias alone, which was an identity when every book
//! the scheme wrote sat directly in one of two directories. It is not one now
//! that the shelf nests: FAT hands out 8.3 names per directory, so the reader
//! takes a book's position as well as its alias and answers only where a label
//! could have been written.

#![no_std]
#![forbid(unsafe_code)]

pub mod firmware_slot;
pub mod font_slot;
pub mod install;
pub mod ledger;
pub mod library;
pub mod reclaim;
pub mod replace;
pub mod shelf_list;

use embedded_sdmmc::{Block, ClusterId, Directory, Mode, TimeSource};
use heapless::String;
use proto::cache::CACHE_ROOT_DIR;
use proto::library_path::BookRoot;

/// A file the browser sends that is not a book. The card's owner writes each
/// chunk as it lands, then calls `finish` or `abandon`. A refusal carries what
/// the browser shows beside the file.
pub trait Incoming<D, T, const MD: usize, const MF: usize, const MV: usize>: Sized
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn write(&mut self, bytes: &[u8]) -> Result<(), &'static str>;
    fn abandon(self);
    /// A note means the file is saved and the next start finishes the job.
    fn finish(
        self,
        root: &Directory<'_, D, T, MD, MF, MV>,
    ) -> Result<Option<&'static str>, &'static str>;
}

/// The card would not answer, or has no room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardError;

/// The first cluster of `name`, or `None` when there is no such file.
pub(crate) fn chain<D, T, const MD: usize, const MF: usize, const MV: usize>(
    dir: &Directory<'_, D, T, MD, MF, MV>,
    name: &str,
) -> Result<Option<ClusterId>, CardError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match dir.find_directory_entry(name) {
        Ok(entry) => Ok(Some(entry.cluster)),
        Err(embedded_sdmmc::Error::NotFound) => Ok(None),
        Err(_) => Err(CardError),
    }
}

/// Take `name` away and leave its clusters to the other name on them.
pub(crate) fn unlink<D, T, const MD: usize, const MF: usize, const MV: usize>(
    dir: &Directory<'_, D, T, MD, MF, MV>,
    name: &str,
) -> Result<(), CardError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    dir.unlink_entry_in_dir(name).map_err(|_| CardError)
}

pub(crate) fn delete<D, T, const MD: usize, const MF: usize, const MV: usize>(
    dir: &Directory<'_, D, T, MD, MF, MV>,
    name: &str,
) -> Result<(), CardError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match remove_file_reclaiming_clusters(dir, name) {
        RemoveStatus::Removed | RemoveStatus::Absent => Ok(()),
        RemoveStatus::Failed => Err(CardError),
    }
}

/// Subdir under the cache root holding one `<8.3-stem>.TXT` per book uploaded before
/// uploads carried a long name of their own, each with that book's real
/// filename. Read-only now: the catalog scan falls back to it for those older
/// books, and deleting a book clears whatever it left.
const LABELS_DIR: &str = "LABELS";

fn label_file_name(open_name: &str, out: &mut String<12>) {
    out.clear();
    let stem = open_name.split('.').next().unwrap_or(open_name);
    let _ = out.push_str(stem);
    let _ = out.push_str(".TXT");
}

/// The identity sidecar an older upload path wrote beside the label. Only
/// ever removed now.
fn identity_file_name(open_name: &str, out: &mut String<12>) {
    out.clear();
    let stem = open_name.split('.').next().unwrap_or(open_name);
    let _ = out.push_str(stem);
    let _ = out.push_str(".ID");
}

/// The name of a legacy digest sidecar, beside the label for the same book.
fn source_file_name(open_name: &str, out: &mut String<12>) {
    out.clear();
    let stem = open_name.split('.').next().unwrap_or(open_name);
    let _ = out.push_str(stem);
    let _ = out.push_str(".SRC");
}

/// A directory handle keeps the volume manager's lifetime, not the borrow of
/// the parent it was opened through, so a file opened inside it can outlive
/// the handles walked to reach it.
pub(crate) fn open_or_make_dir<
    'a,
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    parent: &Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> Result<Directory<'a, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>, ()>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match parent.open_dir(name) {
        Ok(dir) => Ok(dir),
        Err(_) => {
            let _ = parent.make_dir_in_dir(name);
            parent.open_dir(name).map_err(|_| ())
        }
    }
}

/// Read the stashed label for the book at `locator` under `at`, whose 8.3
/// alias is `open_name`, into `out`. Returns false (leaving `out` untouched)
/// when the book has no sidecar -- i.e. it wasn't uploaded, so the caller falls
/// back to the file-stem label.
///
/// The position is part of the question, not context the caller is trusted to
/// have checked. A label is filed under the alias alone, and an alias is only
/// unique within one directory, so the file name it names is only an answer
/// where the scheme that wrote these could have put a book: directly under the
/// shelf, or at the card root. A book in a folder a reader made on a computer
/// is outside that reach ([`shelf_placement`]), and a label matching its alias
/// belongs to some other file -- one still sitting in the shelf, or one deleted
/// from a computer, which cannot clear what it left in `LABELS`.
pub fn read_upload_label<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    at: BookRoot,
    locator: &str,
    open_name: &str,
    out: &mut String<64>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    if shelf_placement(at, locator).is_none() {
        return false;
    }
    let Ok(cache_root) = root.open_dir(CACHE_ROOT_DIR) else {
        return false;
    };
    let Ok(labels) = cache_root.open_dir(LABELS_DIR) else {
        return false;
    };
    let mut file_name = String::<12>::new();
    label_file_name(open_name, &mut file_name);
    let Ok(file) = labels.open_file_in_dir(file_name.as_str(), Mode::ReadOnly) else {
        return false;
    };
    let mut buf = [0u8; 64];
    let Ok(read) = file.read(&mut buf) else {
        return false;
    };
    let Ok(text) = core::str::from_utf8(&buf[..read]) else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    out.clear();
    let _ = out.push_str(text);
    true
}

/// The outcome of `remove_file_reclaiming_clusters`.
///
/// `Absent` means the file was already gone — the desired end state for
/// callers that only care that the name is free, but *not* proof that this
/// call deleted anything, which is why sidecar cleanup keys on `Removed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveStatus {
    Removed,
    Absent,
    Failed,
}

/// Delete a scratch or cache file using upstream's standard unlink-and-free
/// semantics. The entry is removed before its clusters are reclaimed, so a
/// cut can leak storage but cannot leave a listed file with freed data.
///
/// This is *not* resumable cluster reclamation. A visible book must still go
/// through [`crate::reclaim`], which journals the chain before unlinking it.
/// An empty directory has its own chain; use [`remove_dir_reclaiming_clusters`].
pub fn remove_file_reclaiming_clusters<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    directory: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> RemoveStatus
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match directory.find_directory_entry(name) {
        Ok(entry) if entry.attributes.is_directory() => return RemoveStatus::Failed,
        Ok(_) => {}
        Err(embedded_sdmmc::Error::NotFound) => return RemoveStatus::Absent,
        Err(_) => return RemoveStatus::Failed,
    }
    match directory.delete_entry_in_dir(name) {
        Ok(()) => RemoveStatus::Removed,
        Err(embedded_sdmmc::Error::NotFound) => RemoveStatus::Absent,
        Err(_) => RemoveStatus::Failed,
    }
}

/// Delete an empty directory and reclaim all of its allocated clusters using
/// the driver's standard deletion path. As for ordinary file deletion, an
/// interrupted cluster walk can leak space; user-visible files use the journal.
pub fn remove_dir_reclaiming_clusters<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    parent: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> RemoveStatus
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match parent.find_directory_entry(name) {
        Ok(entry) if entry.attributes.is_directory() => {}
        Ok(_) => return RemoveStatus::Failed,
        Err(embedded_sdmmc::Error::NotFound) => return RemoveStatus::Absent,
        Err(_) => return RemoveStatus::Failed,
    }
    match parent.delete_entry_in_dir(name) {
        Ok(()) => RemoveStatus::Removed,
        Err(embedded_sdmmc::Error::NotFound) => RemoveStatus::Absent,
        Err(_) => RemoveStatus::Failed,
    }
}

/// Remove `name` from the cache root, and report whether it is provably gone.
///
/// True means the card said so: removed, already absent, or no cache root to
/// hold it. False means the card would not answer, and the caller must treat
/// the file as still there.
///
/// The distinction matters for the catalog snapshot. A caller about to change
/// `/BOOKS` invalidates it first, because a transaction that finishes leaves
/// nothing behind saying it happened: an install clears its journal, and a
/// delete — which does write one now — clears its reclaim record the same
/// way. So once the change is made, nothing on the card would tell the next
/// mount that the snapshot describes a shelf that has moved.
pub fn clear_cache_file<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    name: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return true,
        Err(_) => return false,
    };
    remove_file_reclaiming_clusters(&cache_root, name) != RemoveStatus::Failed
}

pub fn delete_upload_sidecars<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    open_name: &str,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(cache_root) = root.open_dir(CACHE_ROOT_DIR) else {
        return;
    };
    let Ok(labels) = cache_root.open_dir(LABELS_DIR) else {
        return;
    };
    let mut file_name = String::<12>::new();
    label_file_name(open_name, &mut file_name);
    let _ = remove_file_reclaiming_clusters(&labels, file_name.as_str());

    file_name.clear();
    identity_file_name(open_name, &mut file_name);
    let _ = remove_file_reclaiming_clusters(&labels, file_name.as_str());

    file_name.clear();
    source_file_name(open_name, &mut file_name);
    let _ = remove_file_reclaiming_clusters(&labels, file_name.as_str());
}

/// Remove a legacy digest sidecar without touching label or identity sidecars.
pub(crate) fn delete_source_sidecar<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    open_name: &str,
) where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Ok(cache_root) = root.open_dir(CACHE_ROOT_DIR) else {
        return;
    };
    let Ok(labels) = cache_root.open_dir(LABELS_DIR) else {
        return;
    };
    let mut file_name = String::<12>::new();
    source_file_name(open_name, &mut file_name);
    let _ = remove_file_reclaiming_clusters(&labels, file_name.as_str());
}

/// The shelf, opened through the caller's own root so it is that card's.
pub const SHELF_DIR: &str = "BOOKS";

/// Where a book sits, as far as the browser shelf can say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShelfPlacement {
    /// At the card root.
    Root,
    /// Directly under the shelf.
    Shelf,
}

/// Which of the two places the shelf can name a book in, or `None` for one it
/// cannot.
///
/// The shelf addresses a book by a placement flag and an 8.3 alias, which
/// between them reach the library root and the card root and nothing below
/// either. A book in a folder a reader made on a computer is outside that
/// reach, and saying `Root` or `Shelf` for it would name a different file or
/// none.
pub fn shelf_placement(at: BookRoot, path: &str) -> Option<ShelfPlacement> {
    // One component: a book sitting directly in the root it is relative to.
    if path.is_empty() || path.contains(proto::library_path::SEPARATOR) {
        return None;
    }
    Some(match at {
        BookRoot::Library => ShelfPlacement::Shelf,
        BookRoot::CardRoot => ShelfPlacement::Root,
    })
}

/// Blocks read per command while hashing a book on the card, 4 KB on the
/// caller's stack. Each command costs about a block's time in overhead, so
/// single-block reads spent most of an X3 hash waiting on the card.
///
/// The deepest caller is the move-proving scan, through `assign_book_ids`
/// (4.8 KB frame) and `with_book` (4.6 KB, with this function inlined). Summed
/// with `tools/stack_frames.py`, that chain is about 24.4 KB on both boards,
/// under the 34.8 KB book open that sizes the stack. Re-measure when this grows.
const DIGEST_READ_BLOCKS: usize = 8;

/// The identity of a book already on the card, read out of it.
///
/// `Ok(None)` is a name that is not there. Anything else is `Err`, including a
/// read that ends short of the length the entry claims: a digest describing a
/// partial read would be a wrong answer shaped like a right one.
pub fn digest_of_file<D, T, const MD: usize, const MF: usize, const MV: usize>(
    dir: &Directory<'_, D, T, MD, MF, MV>,
    name: &str,
    engine: &mut dyn proto::source::Sha256Engine,
) -> Result<Option<proto::source::SourceDigest>, install::InstallError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let file = match dir.open_file_in_dir(name, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(None),
        Err(_) => return Err(install::InstallError::Card),
    };
    let length = file.length();
    let mut hasher = proto::source::EngineHasher::new(engine);
    let mut blocks: [Block; DIGEST_READ_BLOCKS] = core::array::from_fn(|_| Block::new());
    let mut total = 0u32;
    while !file.is_eof() {
        let read = match file.read_blocks(&mut blocks) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => {
                let _ = file.close();
                return Err(install::InstallError::Card);
            }
        };
        // Every block is filled; only `read` bytes of them are the file.
        let mut left = read;
        for block in &blocks {
            let take = left.min(Block::LEN);
            hasher.update(&block.contents[..take]);
            left -= take;
            if left == 0 {
                break;
            }
        }
        total = total.saturating_add(read as u32);
    }
    if file.close().is_err() {
        return Err(install::InstallError::Card);
    }
    // A short read that reported no error still describes a different book,
    // and the entry is the only claim about how long this one is.
    if total != length {
        return Err(install::InstallError::Card);
    }
    Ok(Some(hasher.finish()))
}

pub fn read_upload_identity<
    D,
    T,
    const MAX_DIRS: usize,
    const MAX_FILES: usize,
    const MAX_VOLUMES: usize,
>(
    root: &Directory<'_, D, T, MAX_DIRS, MAX_FILES, MAX_VOLUMES>,
    open_name: &str,
) -> Result<Option<u64>, install::InstallError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = match root.open_dir(CACHE_ROOT_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(None),
        Err(_) => return Err(install::InstallError::Card),
    };
    let labels = match cache_root.open_dir(LABELS_DIR) {
        Ok(dir) => dir,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(None),
        Err(_) => return Err(install::InstallError::Card),
    };
    let mut file_name = String::<12>::new();
    identity_file_name(open_name, &mut file_name);
    let file = match labels.open_file_in_dir(file_name.as_str(), Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return Ok(None),
        Err(_) => return Err(install::InstallError::Card),
    };
    let mut buf = [0u8; 8];
    let parsed = proto::upload::parse_identity_read(file.length(), file.read(&mut buf), &buf);
    if file.close().is_err() {
        return Err(install::InstallError::Card);
    }
    parsed.map_err(|()| install::InstallError::Card)
}

/// Whether two VFAT long names denote the same file.
///
/// FAT ignores case over Unicode, so an ASCII-only comparison would let
/// `Märchen.epub` and `MÄRCHEN.epub` become two entries a computer sees as
/// one name twice. This is `core`'s simple case mapping, which matches how
/// the driver compares names when it refuses a duplicate. Simple mapping,
/// not full folding: the rare pairs that differ (ß/SS and friends) read as
/// distinct names, which is the safe direction — a missed match adds an
/// entry rather than deleting the wrong book.
fn same_long_name(left: &str, right: &str) -> bool {
    let mut left = left.chars().flat_map(char::to_lowercase);
    let mut right = right.chars().flat_map(char::to_lowercase);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (a, b) if a != b => return false,
            _ => {}
        }
    }
}

/// Long-name scan buffer for finding the book that holds a name.
///
/// Sized against the upload name budget, not the FAT maximum: a name this
/// crate can produce is at most [`proto::upload::UPLOAD_FILENAME_BYTES`] (64) of UTF-8, so
/// 256 is generous, where a full 255-character FAT name would need roughly
/// three times it.
///
/// Undersizing is safe here because of how the pinned driver behaves: a long
/// name too large for the buffer comes back empty, so an oversized entry — a
/// hand-copied file with a very long name — is not recognised as the holder.
/// It cannot be a false negative, since a name that could equal ours is at
/// most 64 bytes and always decodes.
///
/// That proof rests on comparing only names this crate wrote. The library
/// resolver's job is different: it matches computer-written components up
/// to `proto::library_path::MAX_COMPONENT_BYTES`, so it sizes its own
/// buffer to that bound rather than borrowing this one. Names longer than
/// that are outside the locator model there, and outside the upload
/// namespace here.
const LFN_SCAN_BYTES: usize = 256;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shelf_names_the_two_places_uploads_land() {
        assert_eq!(
            shelf_placement(BookRoot::CardRoot, "Dune.epub"),
            Some(ShelfPlacement::Root)
        );
        assert_eq!(
            shelf_placement(BookRoot::Library, "Dune.epub"),
            Some(ShelfPlacement::Shelf)
        );
    }

    #[test]
    fn a_book_the_shelf_cannot_address_gets_no_placement() {
        // Deeper than the flag can say, so the shelf leaves it out rather
        // than naming a file it did not mean.
        assert_eq!(
            shelf_placement(BookRoot::Library, "Fiction/Dune.epub"),
            None
        );
        assert_eq!(
            shelf_placement(BookRoot::CardRoot, "Fiction/Dune.epub"),
            None
        );
        // No locator names no book.
        assert_eq!(shelf_placement(BookRoot::Library, ""), None);
    }
}
