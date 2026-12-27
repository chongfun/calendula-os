//! The list the browser shelf shows, kept as one text file on the card.
//!
//! The file is written from the catalog when a Wireless session borrows the
//! reader's memory, and then only appended to: a book that lands adds a line
//! and a book that goes adds a line saying so. Whoever reads it applies the
//! lines in order. That keeps each change one small write, and means a list
//! of any length can be sent in pieces without holding it in memory.
//!
//! ```text
//! B|DUNE~1.EPU|Dune|48213          a book in /BOOKS, by its 8.3 alias
//! R|LOOSE.EPU|Loose|9120           one at the card root
//! F|Series/Part|A Book|7000        one in a folder, which has no alias here
//! -B|DUNE~1.EPU                    that book has gone
//! !TRUNCATED|40|58                 the catalog gave up 40 of its 58 books
//! ```
//!
//! It is a view, not a record. Nothing decides what is on the card from it,
//! and a session that cannot keep it true removes it. A card that refuses
//! the removal too leaves the old list readable, so every change here says
//! whether the list can still be served, and the session remembers.

use core::fmt::Write as _;

use embedded_sdmmc::{Directory, File, Mode, TimeSource};
use heapless::String;
use proto::cache::CACHE_ROOT_DIR;

use crate::install::{InstallError, Landed};
use crate::reclaim::ReclaimError;
use crate::{clear_cache_file, open_or_make_dir};

const SHELF_LIST_FILE: &str = "SHELF.TXT";

/// The longest line: a folder path, a label, a size, and their separators.
const LINE_BYTES: usize = proto::library_path::MAX_PATH_BYTES + 64 + 16;

/// Where a listed book is, and so what the browser may ask to do with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listed<'a> {
    Books {
        alias: &'a str,
    },
    Root {
        alias: &'a str,
    },
    /// Below either, in this folder. Shown, but not offered for removal: a
    /// delete names a book by its alias in one of the two places above.
    Folder {
        path: &'a str,
    },
}

/// Bytes `read_piece` put in the buffer, and the whole list's length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub len: usize,
    pub total: u32,
}

/// Collects lines into the caller's buffer and writes them out a buffer at a
/// time, so the card sees whole blocks.
pub struct ShelfListWriter<
    'f,
    'a,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
    const MD: usize,
    const MF: usize,
    const MV: usize,
> {
    file: &'f File<'a, D, T, MD, MF, MV>,
    buffer: &'f mut [u8],
    filled: usize,
}

impl<D, T, const MD: usize, const MF: usize, const MV: usize>
    ShelfListWriter<'_, '_, D, T, MD, MF, MV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    #[allow(clippy::result_unit_err)] // Nothing to report but failure: callers only branch on write success.
    pub fn book(&mut self, at: Listed<'_>, label: &str, byte_size: u32) -> Result<(), ()> {
        let line = book_line(at, label, byte_size)?;
        self.push(line.as_bytes())
    }

    /// Say that the list stops short of the books it should hold.
    #[allow(clippy::result_unit_err)] // Nothing to report but failure: callers only branch on write success.
    pub fn cut_short(&mut self, listed: u16, books: u16) -> Result<(), ()> {
        let mut line = String::<32>::new();
        writeln!(line, "!TRUNCATED|{listed}|{books}").map_err(|_| ())?;
        self.push(line.as_bytes())
    }

    fn push(&mut self, mut bytes: &[u8]) -> Result<(), ()> {
        while !bytes.is_empty() {
            let take = bytes.len().min(self.buffer.len() - self.filled);
            self.buffer[self.filled..self.filled + take].copy_from_slice(&bytes[..take]);
            self.filled += take;
            bytes = &bytes[take..];
            if self.filled == self.buffer.len() {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), ()> {
        self.file
            .write(&self.buffer[..self.filled])
            .map_err(|_| ())?;
        self.filled = 0;
        Ok(())
    }
}

/// Replace the list with what `fill` writes. On any failure the list is
/// removed, rather than left as a part that reads as the whole, and the
/// answer is false.
pub fn write_list<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    buffer: &mut [u8],
    fill: impl FnOnce(&mut ShelfListWriter<'_, '_, D, T, MD, MF, MV>) -> Result<(), ()>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let written = (|| {
        if buffer.is_empty() {
            return Err(());
        }
        let cache_root = open_or_make_dir(root, CACHE_ROOT_DIR)?;
        let file = cache_root
            .open_file_in_dir(SHELF_LIST_FILE, Mode::ReadWriteCreateOrTruncate)
            .map_err(|_| ())?;
        let mut writer = ShelfListWriter {
            file: &file,
            buffer,
            filled: 0,
        };
        fill(&mut writer)?;
        writer.flush()?;
        file.close().map_err(|_| ())
    })();
    if written.is_err() {
        clear_cache_file(root, SHELF_LIST_FILE);
    }
    written.is_ok()
}

/// A book reached `/BOOKS`. The one it replaced, if any, goes with it.
///
/// This and the three below answer false when the list is wrong and would
/// not go, after which it must not be served.
#[must_use]
pub fn note_landed<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    landed: &Landed,
    long_name: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let unlisted = match &landed.replaced {
        Some(replaced) => note_removed(root, true, replaced.as_str()),
        None => true,
    };
    let mut label = String::<64>::new();
    proto::upload::derive_catalog_label(long_name, &mut label);
    let size = u32::try_from(landed.source.byte_len()).unwrap_or(u32::MAX);
    let at = Listed::Books {
        alias: landed.alias.as_str(),
    };
    append(root, book_line(at, label.as_str(), size)) && unlisted
}

/// A book left `/BOOKS`, or the card root.
#[must_use]
pub fn note_removed<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    in_books: bool,
    alias: &str,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let mut line = String::new();
    let flag = if in_books { 'B' } else { 'R' };
    let written = writeln!(line, "-{flag}|{alias}").map_err(|_| ());
    append(root, written.map(|()| line))
}

/// An install ended without a landing to list. `None` is one that was rolled
/// back, which can leave the old book under another alias.
///
/// The list goes unless the install was refused before it touched the shelf.
/// A book can be in place by the time a later step fails.
#[must_use]
pub fn note_install_failed<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    error: Option<InstallError>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    use InstallError::{Ambiguous, Busy, Card, Empty, Ledger, Malformed};
    match error {
        Some(Ambiguous | Empty | Malformed) => true,
        Some(Busy | Card | Ledger) | None => clear_cache_file(root, SHELF_LIST_FILE),
    }
}

/// A delete did not finish. The list goes unless the delete was refused
/// before it began. Otherwise the book may be gone already, or go when the
/// journal is next replayed.
#[must_use]
pub fn note_delete_failed<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    error: ReclaimError,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match error {
        ReclaimError::NotAFile | ReclaimError::Unrecognized | ReclaimError::Busy => true,
        ReclaimError::Card | ReclaimError::ShelfMissing => clear_cache_file(root, SHELF_LIST_FILE),
    }
}

/// Read the list from `offset` into `out`. `None` when there is no list, or
/// the card did not answer.
pub fn read_piece<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    offset: u32,
    out: &mut [u8],
) -> Option<Piece>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let cache_root = root.open_dir(CACHE_ROOT_DIR).ok()?;
    let file = cache_root
        .open_file_in_dir(SHELF_LIST_FILE, Mode::ReadOnly)
        .ok()?;
    let total = file.length();
    file.seek_from_start(offset).ok()?;
    let mut len = 0;
    while len < out.len() && !file.is_eof() {
        match file.read(&mut out[len..]).ok()? {
            0 => break,
            read => len += read,
        }
    }
    Some(Piece { len, total })
}

fn book_line(at: Listed<'_>, label: &str, byte_size: u32) -> Result<String<LINE_BYTES>, ()> {
    let (flag, name) = match at {
        Listed::Books { alias } => ('B', alias),
        Listed::Root { alias } => ('R', alias),
        Listed::Folder { path } => ('F', path),
    };
    let mut line = String::new();
    write!(line, "{flag}|{name}|").map_err(|_| ())?;
    // A title comes out of the book, and a line break in one would end the
    // line early and make another out of the rest.
    for ch in label.chars() {
        line.push(if ch.is_control() { ' ' } else { ch })
            .map_err(|_| ())?;
    }
    writeln!(line, "|{byte_size}").map_err(|_| ())?;
    Ok(line)
}

/// Add one line. A list that could not take it no longer matches the card,
/// so it goes. False when it would not go either.
fn append<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Directory<'_, D, T, MD, MF, MV>,
    line: Result<String<LINE_BYTES>, ()>,
) -> bool
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let appended = line.and_then(|line| {
        let cache_root = root.open_dir(CACHE_ROOT_DIR).map_err(|_| ())?;
        // Not created here: a list holding only what changed would pass for
        // the whole shelf.
        let file = cache_root
            .open_file_in_dir(SHELF_LIST_FILE, Mode::ReadWriteAppend)
            .map_err(|_| ())?;
        file.write(line.as_bytes()).map_err(|_| ())?;
        file.close().map_err(|_| ())
    });
    appended.is_ok() || clear_cache_file(root, SHELF_LIST_FILE)
}
