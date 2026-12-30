//! The font pack the browser shelf looks after, `/READER/FONTS/CUSTOM.FNT`.
//! Packs under other names in that folder are not touched.
//!
//! A pack arrives in a scratch file and is checked whole. Then:
//!
//! ```text
//! CUSTOM.TMP -> CUSTOM.NEW     the pack is complete, and will be installed
//! CUSTOM.FNT removed
//! CUSTOM.NEW -> CUSTOM.FNT
//! ```
//!
//! `CUSTOM.NEW` is only ever a checked pack, so its presence is the record
//! that a swap was under way and [`settle`] can finish it at the next mount
//! without reading the pack again. Losing power before it exists leaves the
//! installed font alone.
//!
//! A cut inside a move leaves two names on one chain. Whichever name goes is
//! then unlinked, not deleted, so the chain stays with the other.

use core::fmt::Write as _;

use embedded_sdmmc::{ClusterId, Directory, File, Mode, TimeSource};
use heapless::String;
use proto::cache::CACHE_ROOT_DIR;
use proto::font_pack::{
    check_font_pack, FontPackHasher, FontPackHeader, FontPackSource, FONT_PACK_DIR, FONT_PACK_FILE,
    FONT_PACK_HEADER_BYTES, FONT_PACK_MAX_NAME_BYTES,
};

use crate::shelf_list::Piece;
use crate::{open_or_make_dir, remove_file_reclaiming_clusters, RemoveStatus};

const SCRATCH: &str = "CUSTOM.TMP";
const READY: &str = "CUSTOM.NEW";

/// Larger than any pack the builder makes, and small enough that a wrong
/// file is turned away before it fills the card.
pub const MAX_FONT_PACK_BYTES: u32 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontError {
    /// The card would not answer, or has no room.
    Card,
    /// Storage recovery has not finished, so nothing may allocate.
    Busy,
    TooLarge,
    /// Fewer bytes than promised, or a pack that does not check out.
    NotAPack,
}

/// Where a checked font pack landed after [`FontUpload::install`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallStatus {
    /// The pack is now `CUSTOM.FNT`.
    Installed,
    /// The checked pack is saved as `CUSTOM.NEW`; the final rename did not
    /// finish on the card and will complete at the next start.
    Pending,
}

impl InstallStatus {
    /// What the browser shows beside the file when the swap waits for restart.
    pub const PENDING_NOTE: &'static str = "saved, will finish on restart";
}

impl FontError {
    /// What the browser shows beside the file.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Card => "the card could not store it",
            Self::Busy => "the card is still recovering, restart the reader",
            Self::TooLarge => "too large for a font pack",
            Self::NotAPack => "not a complete CalendulaOS font pack",
        }
    }
}

type Dir<'a, D, T, const MD: usize, const MF: usize, const MV: usize> =
    Directory<'a, D, T, MD, MF, MV>;

/// A pack on its way in.
pub struct FontUpload<
    'a,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
    const MD: usize,
    const MF: usize,
    const MV: usize,
> {
    fonts: Dir<'a, D, T, MD, MF, MV>,
    file: File<'a, D, T, MD, MF, MV>,
    hasher: FontPackHasher,
    expected: u32,
    written: u32,
}

impl<'a, D, T, const MD: usize, const MF: usize, const MV: usize> FontUpload<'a, D, T, MD, MF, MV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    /// Make room for a pack of `expected` bytes. The installed font is not
    /// touched before [`Self::install`].
    pub fn begin(root: &Dir<'a, D, T, MD, MF, MV>, expected: u32) -> Result<Self, FontError> {
        if expected > MAX_FONT_PACK_BYTES {
            return Err(FontError::TooLarge);
        }
        if expected < FONT_PACK_HEADER_BYTES as u32 {
            return Err(FontError::NotAPack);
        }
        crate::reclaim::settle(root).map_err(|_| FontError::Busy)?;
        settle(root)?;
        let reader = open_or_make_dir(root, CACHE_ROOT_DIR).map_err(|()| FontError::Card)?;
        let fonts = open_or_make_dir(&reader, FONT_PACK_DIR).map_err(|()| FontError::Card)?;
        // `settle` has taken the scratch name off any chain an installed
        // font shares, so what is left here is only an abandoned upload.
        delete(&fonts, SCRATCH)?;
        let file = fonts
            .open_file_in_dir(SCRATCH, Mode::ReadWriteCreate)
            .map_err(|_| FontError::Card)?;
        Ok(Self {
            fonts,
            file,
            hasher: FontPackHasher::default(),
            expected,
            written: 0,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), FontError> {
        self.file.write(bytes).map_err(|_| FontError::Card)?;
        self.hasher.update(bytes);
        self.written = self.written.saturating_add(bytes.len() as u32);
        Ok(())
    }

    pub fn abandon(self) {
        let _ = self.file.close();
        let _ = delete(&self.fonts, SCRATCH);
    }

    /// Check the pack and make it the reader's custom font from the next
    /// start. On any refusal the scratch file goes and the installed font
    /// stays. Once the checked pack is moved to `CUSTOM.NEW`, a failed final
    /// rename returns [`InstallStatus::Pending`] because recovery will finish
    /// it on the next start.
    pub fn install(self, root: &Dir<'_, D, T, MD, MF, MV>) -> Result<InstallStatus, FontError> {
        let Self {
            fonts,
            file,
            hasher,
            expected,
            written,
        } = self;
        let checked = (|| {
            file.close().map_err(|_| FontError::Card)?;
            if written != expected {
                return Err(FontError::NotAPack);
            }
            let file = fonts
                .open_file_in_dir(SCRATCH, Mode::ReadOnly)
                .map_err(|_| FontError::Card)?;
            let mut pack = OpenPack::new(&file);
            check_font_pack(&mut pack, file.length(), hasher.finish())
                .map(|_| ())
                .map_err(|_| {
                    if pack.io_error {
                        FontError::Card
                    } else {
                        FontError::NotAPack
                    }
                })
        })();
        if let Err(error) = checked {
            let _ = delete(&fonts, SCRATCH);
            return Err(error);
        }
        if fonts.move_file_in_dir(SCRATCH, &fonts, READY).is_err()
            && chain(&fonts, READY)?.is_none()
        {
            return Err(FontError::Card);
        }
        drop(fonts);
        match settle(root) {
            Ok(()) => Ok(InstallStatus::Installed),
            Err(_) => Ok(InstallStatus::Pending),
        }
    }
}

/// Finish a swap that lost power part way. With no swap to finish, this costs
/// one failed lookup.
pub fn settle<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
) -> Result<(), FontError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let Some(fonts) = open_fonts(root)? else {
        return Ok(());
    };
    let Some(ready) = chain(&fonts, READY)? else {
        return Ok(());
    };
    crate::reclaim::settle(root).map_err(|_| FontError::Busy)?;
    if chain(&fonts, SCRATCH)? == Some(ready) {
        unlink(&fonts, SCRATCH)?;
    }
    match chain(&fonts, FONT_PACK_FILE)? {
        Some(installed) if installed == ready => return unlink(&fonts, READY),
        Some(_) => delete(&fonts, FONT_PACK_FILE)?,
        None => {}
    }
    fonts
        .move_file_in_dir(READY, &fonts, FONT_PACK_FILE)
        .map_err(|_| FontError::Card)
}

/// Remove the installed font. The reader falls back to a built-in face at
/// its next start.
pub fn remove<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
) -> Result<(), FontError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    crate::reclaim::settle(root).map_err(|_| FontError::Busy)?;
    settle(root)?;
    match open_fonts(root)? {
        Some(fonts) => match delete(&fonts, FONT_PACK_FILE) {
            Ok(()) => Ok(()),
            Err(error) => {
                // `delete_entry_in_dir` unlinks before freeing clusters; if the
                // entry is already gone, treat removal as done (accepting leaked
                // clusters) so the server records the delete token and does not
                // report a removed font as still present.
                if matches!(chain(&fonts, FONT_PACK_FILE), Ok(None)) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        },
        None => Ok(()),
    }
}

/// One `size|name` line for the installed font, or nothing. A file the
/// reader could not use has no name but is still listed, so it can go.
pub fn read_listing<D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'_, D, T, MD, MF, MV>,
    out: &mut [u8],
) -> Option<Piece>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    settle(root).ok()?;
    let nothing = Piece { len: 0, total: 0 };
    let Some(fonts) = open_fonts(root).ok()? else {
        return Some(nothing);
    };
    let file = match fonts.open_file_in_dir(FONT_PACK_FILE, Mode::ReadOnly) {
        Ok(file) => file,
        Err(embedded_sdmmc::Error::NotFound) => return Some(nothing),
        Err(_) => return None,
    };
    let mut line = String::<{ FONT_PACK_MAX_NAME_BYTES + 12 }>::new();
    write!(line, "{}|", file.length()).ok()?;
    let mut pack = OpenPack::new(&file);
    let mut name = [0; FONT_PACK_MAX_NAME_BYTES];
    let decoded = read_name(&mut pack, &mut name);
    if pack.io_error {
        return None;
    }
    if let Some(name) = decoded {
        // A line break would read as a second font.
        for c in name.chars().filter(|c| !c.is_control()) {
            let _ = line.push(c);
        }
    }
    let len = line.len();
    out.get_mut(..len)?.copy_from_slice(line.as_bytes());
    Some(Piece {
        len,
        total: len as u32,
    })
}

fn read_name<'n>(pack: &mut impl FontPackSource, name: &'n mut [u8]) -> Option<&'n str> {
    let mut header = [0; FONT_PACK_HEADER_BYTES];
    pack.read_at(0, &mut header).ok()?;
    let header = FontPackHeader::decode(&header).ok()?;
    let name = name.get_mut(..usize::from(header.name_len))?;
    pack.read_at(header.name_offset, name).ok()?;
    core::str::from_utf8(name).ok()
}

struct OpenPack<
    'f,
    'a,
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
    const MD: usize,
    const MF: usize,
    const MV: usize,
> {
    file: &'f File<'a, D, T, MD, MF, MV>,
    io_error: bool,
}

impl<
        'f,
        'a,
        D: embedded_sdmmc::BlockDevice,
        T: TimeSource,
        const MD: usize,
        const MF: usize,
        const MV: usize,
    > OpenPack<'f, 'a, D, T, MD, MF, MV>
{
    fn new(file: &'f File<'a, D, T, MD, MF, MV>) -> Self {
        Self {
            file,
            io_error: false,
        }
    }
}

impl<D, T, const MD: usize, const MF: usize, const MV: usize> FontPackSource
    for OpenPack<'_, '_, D, T, MD, MF, MV>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fn read_at(&mut self, offset: u32, out: &mut [u8]) -> Result<(), ()> {
        if offset > self.file.length() {
            return Err(());
        }
        if self.file.seek_from_start(offset).is_err() {
            self.io_error = true;
            return Err(());
        }
        let mut done = 0;
        while done < out.len() {
            match self.file.read(&mut out[done..]) {
                Ok(0) => return Err(()),
                Ok(read) => done += read,
                Err(_) => {
                    self.io_error = true;
                    return Err(());
                }
            }
        }
        Ok(())
    }
}

fn open_fonts<'a, D, T, const MD: usize, const MF: usize, const MV: usize>(
    root: &Dir<'a, D, T, MD, MF, MV>,
) -> Result<Option<Dir<'a, D, T, MD, MF, MV>>, FontError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    let opened = root
        .open_dir(CACHE_ROOT_DIR)
        .and_then(|reader| reader.open_dir(FONT_PACK_DIR));
    match opened {
        Ok(fonts) => Ok(Some(fonts)),
        Err(embedded_sdmmc::Error::NotFound) => Ok(None),
        Err(_) => Err(FontError::Card),
    }
}

/// The first cluster of `name`, or `None` when there is no such file.
fn chain<D, T, const MD: usize, const MF: usize, const MV: usize>(
    fonts: &Dir<'_, D, T, MD, MF, MV>,
    name: &str,
) -> Result<Option<ClusterId>, FontError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match fonts.find_directory_entry(name) {
        Ok(entry) => Ok(Some(entry.cluster)),
        Err(embedded_sdmmc::Error::NotFound) => Ok(None),
        Err(_) => Err(FontError::Card),
    }
}

fn unlink<D, T, const MD: usize, const MF: usize, const MV: usize>(
    fonts: &Dir<'_, D, T, MD, MF, MV>,
    name: &str,
) -> Result<(), FontError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    fonts.unlink_entry_in_dir(name).map_err(|_| FontError::Card)
}

fn delete<D, T, const MD: usize, const MF: usize, const MV: usize>(
    fonts: &Dir<'_, D, T, MD, MF, MV>,
    name: &str,
) -> Result<(), FontError>
where
    D: embedded_sdmmc::BlockDevice,
    T: TimeSource,
{
    match remove_file_reclaiming_clusters(fonts, name) {
        RemoveStatus::Removed | RemoveStatus::Absent => Ok(()),
        RemoveStatus::Failed => Err(FontError::Card),
    }
}
