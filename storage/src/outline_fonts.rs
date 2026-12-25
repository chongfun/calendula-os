//! TTF and OTF files on the card, for boards with PSRAM.
//!
//! Each folder in `/READER/FONTS` is a family. What a file is comes from the
//! file, so its name does not matter. A scan reads only headers, and a file is
//! loaded when a page needs a letter from it.

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::ControlFlow;

use display::font::{FontSize, FontStyle, FontWeight};
use display::gray::GrayGlyph;
use embedded_sdmmc::{BlockDevice, Directory, LfnBuffer, Mode, ShortFileName, TimeSource};
use outline_font::{closest, Files, Header, Refused, Shelf, Style};
use proto::font_pack::{
    FONT_PACK_DIR, FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL,
};

use crate::card::Card;

/// The most bytes of font files loaded at once. PSRAM has 7.9 MB for card
/// fonts. Drawn letters take up to 1 MB, and drawing one from a damaged file
/// can take 2 MB for a moment.
pub const LOADED_BYTES: usize = 5 * 1024 * 1024;
const MAX_FAMILIES: usize = 32;
/// The most files looked at in a family's folder.
const MAX_FILES_IN_FAMILY: usize = 32;

/// How the reader asks for a font.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub size: FontSize,
    pub weight: FontWeight,
    pub style: FontStyle,
}

impl Want {
    fn px(self) -> u8 {
        match self.size {
            FontSize::Small => FONT_PACK_SIZE_SMALL,
            FontSize::Medium => FONT_PACK_SIZE_MEDIUM,
            FontSize::Large => FONT_PACK_SIZE_LARGE,
        }
    }

    /// From 100 to 900.
    fn weight(self) -> u16 {
        match (self.style, self.weight) {
            (FontStyle::Bold | FontStyle::BoldItalic, _) => 700,
            (_, FontWeight::Heavy) => 600,
            (_, FontWeight::Normal) => 400,
        }
    }

    fn italic(self) -> bool {
        matches!(self.style, FontStyle::Italic | FontStyle::BoldItalic)
    }
}

struct FontOnCard {
    file: ShortFileName,
    size: u32,
    header: Header,
}

struct Family {
    /// The folder's own name.
    name: String,
    folder: ShortFileName,
    fonts: Vec<FontOnCard>,
}

impl Family {
    fn closest(&self, want: Want) -> Option<(&FontOnCard, Style)> {
        let headers = self.fonts.iter().map(|font| font.header);
        let (at, weight) = closest(headers, want.weight(), want.italic())?;
        let font = self.fonts.get(at)?;
        let file = font.header.identity;
        Some((font, Style { file, weight }))
    }
}

/// The card's families, and what is loaded of them.
pub struct OutlineFonts {
    families: Vec<Family>,
    shelf: Shelf,
}

/// The card could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardFault;

impl OutlineFonts {
    /// `limit` is the most bytes of font files to hold, as [`LOADED_BYTES`].
    pub fn new(limit: usize) -> Self {
        Self {
            families: Vec::new(),
            shelf: Shelf::new(limit),
        }
    }

    /// Lists the families again, by name. On a fault the old list stays.
    pub fn scan<D, T, const ND: usize, const NF: usize, const NV: usize>(
        &mut self,
        root: &Directory<'_, D, T, ND, NF, NV>,
    ) -> Result<(), CardFault>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        let Some(folder) = fonts_folder(root)? else {
            self.families.clear();
            return Ok(());
        };
        let mut families = family_folders(&folder)?;
        for family in &mut families {
            family.fonts = family_fonts(&folder, &family.folder)?;
        }
        families.retain(|family| !family.fonts.is_empty());
        families.sort_by_cached_key(|family| family.name.to_lowercase());
        self.families = families;
        Ok(())
    }

    /// The names of the families, in order.
    pub fn names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.families.iter().map(|family| family.name.as_str())
    }

    /// Makes the letters of `text` ready to draw. Needs 24 KB of stack, so call
    /// it before a page is drawn and not from within the drawing. The card is
    /// not touched unless a file has to be loaded.
    ///
    /// `piece` is a buffer the card can read into. `go_on` is asked before each
    /// letter.
    #[inline(never)]
    pub fn prepare(
        &mut self,
        card: &mut impl Card,
        family: usize,
        want: Want,
        text: impl Iterator<Item = char>,
        piece: &mut [u8],
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<(), Refused> {
        let family = self.families.get(family).ok_or(Refused::Unusable)?;
        let (font, style) = family.closest(want).ok_or(Refused::Unusable)?;
        let mut source = OneFile {
            card,
            folder: family.folder,
            font,
            piece,
            go_on,
        };
        self.shelf.prepare(style, want.px(), text, &mut source)
    }

    /// A letter that is ready. `None` when the font lacks it.
    pub fn letter(&self, family: usize, want: Want, ch: char) -> Option<GrayGlyph<'_>> {
        let (_, style) = self.families.get(family)?.closest(want)?;
        let letter = self.shelf.letter(style, want.px(), ch)?;
        Some(GrayGlyph {
            width: letter.width,
            height: letter.height,
            x_offset: letter.x_offset,
            y_offset: letter.y_offset,
            shift_fp: letter.shift_fp,
            bits: &letter.bits,
        })
    }
}

/// `None` when the card has no fonts folder.
fn fonts_folder<'a, D, T, const ND: usize, const NF: usize, const NV: usize>(
    root: &Directory<'a, D, T, ND, NF, NV>,
) -> Result<Option<Directory<'a, D, T, ND, NF, NV>>, CardFault>
where
    D: BlockDevice,
    T: TimeSource,
{
    use embedded_sdmmc::Error::{NotFound, OpenedFileAsDir};
    let cache = match root.open_dir(proto::cache::CACHE_ROOT_DIR) {
        Ok(cache) => cache,
        Err(NotFound | OpenedFileAsDir) => return Ok(None),
        Err(_) => return Err(CardFault),
    };
    match cache.open_dir(FONT_PACK_DIR) {
        Ok(fonts) => Ok(Some(fonts)),
        Err(NotFound | OpenedFileAsDir) => Ok(None),
        Err(_) => Err(CardFault),
    }
}

/// The folders in the fonts folder, with no fonts yet.
fn family_folders<D, T, const ND: usize, const NF: usize, const NV: usize>(
    fonts: &Directory<'_, D, T, ND, NF, NV>,
) -> Result<Vec<Family>, CardFault>
where
    D: BlockDevice,
    T: TimeSource,
{
    let mut families = Vec::new();
    let mut long = [0u8; proto::storage::MAX_LFN_UTF8_BYTES];
    let mut long = LfnBuffer::new(&mut long);
    fonts
        .iterate_dir_lfn(&mut long, |entry, long_name| {
            // `.` and `..` are folders too.
            if entry.attributes.is_directory() && !entry.name.base_name().starts_with(b".") {
                let name = match long_name {
                    Some(name) => String::from(name),
                    None => alloc::format!("{}", entry.name),
                };
                if !name.starts_with('.') {
                    families.push(Family {
                        name,
                        folder: entry.name,
                        fonts: Vec::new(),
                    });
                }
            }
            if families.len() == MAX_FAMILIES {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        })
        .map_err(|_| CardFault)?;
    Ok(families)
}

/// The fonts in one family's folder. Anything else there is passed over, such
/// as a license or the sidecars a Mac leaves.
fn family_fonts<D, T, const ND: usize, const NF: usize, const NV: usize>(
    fonts: &Directory<'_, D, T, ND, NF, NV>,
    folder: &ShortFileName,
) -> Result<Vec<FontOnCard>, CardFault>
where
    D: BlockDevice,
    T: TimeSource,
{
    let folder = fonts.open_dir(folder).map_err(|_| CardFault)?;
    let mut files = Vec::new();
    folder
        .iterate_dir(|entry| {
            let font = matches!(entry.name.extension(), b"TTF" | b"OTF");
            if font && !entry.attributes.is_directory() {
                files.push((entry.name, entry.size));
            }
            if files.len() == MAX_FILES_IN_FAMILY {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        })
        .map_err(|_| CardFault)?;

    let mut found = Vec::new();
    for (file, size) in files {
        let open = folder
            .open_file_in_dir(file, Mode::ReadOnly)
            .map_err(|_| CardFault)?;
        let mut fault = false;
        let header = Header::read(size, |at, into| {
            // A seek past the end is the file's fault and not the card's.
            if open.seek_from_start(at).is_err() {
                return false;
            }
            let read = read_full(&open, into);
            fault |= read.is_err();
            read == Ok(true)
        });
        if fault {
            return Err(CardFault);
        }
        if let Some(header) = header {
            found.push(FontOnCard { file, size, header });
        }
    }
    Ok(found)
}

/// False when the file ends first.
fn read_full<D, T, const ND: usize, const NF: usize, const NV: usize>(
    file: &embedded_sdmmc::File<'_, D, T, ND, NF, NV>,
    mut into: &mut [u8],
) -> Result<bool, CardFault>
where
    D: BlockDevice,
    T: TimeSource,
{
    while !into.is_empty() {
        match file.read(into).map_err(|_| CardFault)? {
            0 => return Ok(false),
            count => into = &mut into[count..],
        }
    }
    Ok(true)
}

/// The one file a style is drawn from.
struct OneFile<'a, C> {
    card: &'a mut C,
    folder: ShortFileName,
    font: &'a FontOnCard,
    piece: &'a mut [u8],
    go_on: &'a mut dyn FnMut() -> bool,
}

impl<C: Card> Files for OneFile<'_, C> {
    fn size(&mut self, _: u64) -> Option<usize> {
        usize::try_from(self.font.size).ok()
    }

    #[inline(never)]
    fn read(&mut self, _: u64, take: &mut dyn FnMut(&[u8])) -> bool {
        let Self {
            card,
            folder,
            font,
            piece,
            ..
        } = self;
        let read = card.with_root(|root| {
            let fonts = fonts_folder(root).ok()??;
            let folder = fonts.open_dir(*folder).ok()?;
            let file = folder.open_file_in_dir(font.file, Mode::ReadOnly).ok()?;
            loop {
                match file.read(piece).ok()? {
                    0 => return Some(()),
                    count => take(&piece[..count]),
                }
            }
        });
        read == Ok(Some(()))
    }

    fn go_on(&mut self) -> bool {
        (self.go_on)()
    }
}
