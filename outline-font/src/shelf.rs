//! Font files held in memory, and the letters drawn from them.
//!
//! Loading a file takes far longer than drawing its letters, so letters stay
//! after their file has made room for another.

use alloc::{collections::BTreeMap, vec::Vec};
use core::mem::size_of;

use crate::{FontFile, Hints, Letter, Workspace};

/// The letters kept for each style and size, in bytes. A page starts with at
/// most half of it, so there is room for the letters it adds.
const CUT_BYTES: usize = 256 * 1024;
/// Regular, italic, bold and bold italic at one size.
const MAX_CUTS: usize = 4;

/// A file, by a number the caller gives it, and the weight to draw it at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub file: u64,
    pub weight: u16,
}

/// Where the files come from.
pub trait Files {
    fn size(&mut self, file: u64) -> Option<usize>;

    /// Hands the whole file to `take`, a piece at a time. False when it could
    /// not be read.
    fn read(&mut self, file: u64, take: &mut dyn FnMut(&[u8])) -> bool;

    /// Asked before each letter. False stops the work, which can be taken up
    /// again later.
    fn go_on(&mut self) -> bool {
        true
    }
}

/// Why a page's letters are not all there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The file could not be read, or there was no memory for it.
    Unread,
    /// The file is over the limit or is not a font. It is not read again.
    Unusable,
    /// [`Files::go_on`] said no.
    Stopped,
}

struct Loaded {
    file: u64,
    data: Vec<u8>,
}

/// One style at one size.
struct Cut {
    style: Style,
    px: u8,
    hints: Option<Hints>,
    /// `None` for a character the font cannot draw.
    letters: BTreeMap<char, Option<Letter>>,
    bytes: usize,
}

impl Cut {
    fn insert(&mut self, ch: char, letter: Option<Letter>) {
        let bits = letter.as_ref().map_or(0, |letter| letter.bits.capacity());
        self.bytes += bits + size_of::<(char, Option<Letter>)>();
        self.letters.insert(ch, letter);
    }
}

pub struct Shelf {
    /// The most bytes of font files to hold at once.
    limit: usize,
    /// Least recently used first, as are `cuts`.
    files: Vec<Loaded>,
    cuts: Vec<Cut>,
    unusable: Vec<u64>,
}

impl Shelf {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            files: Vec::new(),
            cuts: Vec::new(),
            unusable: Vec::new(),
        }
    }

    /// Drops everything. For when the numbers may name other files.
    pub fn clear(&mut self) {
        *self = Self::new(self.limit);
    }

    /// Draws the characters of `text` that are not here yet, loading the file
    /// if there are any.
    pub fn prepare(
        &mut self,
        style: Style,
        px: u8,
        text: impl Iterator<Item = char>,
        files: &mut impl Files,
    ) -> Result<(), Refused> {
        if self.unusable.contains(&style.file) {
            return Err(Refused::Unusable);
        }
        self.use_cut(style, px);
        let Some(cut) = self.cuts.last() else {
            return Ok(());
        };
        let mut text = text.skip_while(|ch| cut.letters.contains_key(ch));
        let Some(first) = text.next() else {
            return Ok(());
        };
        if !files.go_on() {
            return Err(Refused::Stopped);
        }
        let rest = text.collect::<Vec<_>>();
        self.load(style.file, files)?;
        let drawn = self.draw(core::iter::once(first).chain(rest), files);
        if drawn == Err(Refused::Unusable) {
            self.files.retain(|held| held.file != style.file);
            self.unusable.push(style.file);
        }
        drawn
    }

    /// A letter [`Self::prepare`] has drawn. `None` when the font lacks it.
    pub fn letter(&self, style: Style, px: u8, ch: char) -> Option<&Letter> {
        let cut = self
            .cuts
            .iter()
            .find(|cut| cut.style == style && cut.px == px)?;
        cut.letters.get(&ch)?.as_ref()
    }

    /// The bytes of font files held.
    pub fn file_bytes(&self) -> usize {
        self.files.iter().map(|held| held.data.len()).sum()
    }

    /// Moves the cut to the end of `cuts`, as the most recently used, and leaves
    /// room in it for a page of letters.
    fn use_cut(&mut self, style: Style, px: u8) {
        let at = self
            .cuts
            .iter()
            .position(|cut| cut.style == style && cut.px == px);
        let mut cut = match at {
            Some(at) => self.cuts.remove(at),
            None => {
                if self.cuts.len() == MAX_CUTS {
                    self.cuts.remove(0);
                }
                Cut {
                    style,
                    px,
                    hints: None,
                    letters: BTreeMap::new(),
                    bytes: 0,
                }
            }
        };
        if cut.bytes > CUT_BYTES / 2 {
            cut.letters.clear();
            cut.bytes = 0;
        }
        self.cuts.push(cut);
    }

    /// Moves the file to the end of `files`, as the most recently used, reading
    /// it if it is not here.
    fn load(&mut self, file: u64, files: &mut impl Files) -> Result<(), Refused> {
        if let Some(at) = self.files.iter().position(|held| held.file == file) {
            let held = self.files.remove(at);
            self.files.push(held);
            return Ok(());
        }
        let size = files.size(file).ok_or(Refused::Unread)?;
        if size > self.limit {
            self.unusable.push(file);
            return Err(Refused::Unusable);
        }
        while self.file_bytes() + size > self.limit {
            self.files.remove(0);
        }
        let mut data = Vec::new();
        // The files that are left may leave no gap that is long enough.
        while data.try_reserve_exact(size).is_err() {
            if self.files.is_empty() {
                return Err(Refused::Unread);
            }
            self.files.remove(0);
        }
        let mut fits = true;
        let read = files.read(file, &mut |piece| {
            fits &= piece.len() <= size - data.len();
            if fits {
                data.extend_from_slice(piece);
            }
        });
        if !read || !fits || data.len() != size {
            return Err(Refused::Unread);
        }
        self.files.push(Loaded { file, data });
        Ok(())
    }

    /// Draws what the last cut lacks from the last file.
    fn draw(
        &mut self,
        text: impl Iterator<Item = char>,
        files: &mut impl Files,
    ) -> Result<(), Refused> {
        let (Some(held), Some(cut)) = (self.files.last(), self.cuts.last_mut()) else {
            return Err(Refused::Unread);
        };
        let font = FontFile::open(&held.data, cut.style.weight).ok_or(Refused::Unusable)?;
        let face = match cut.hints.take() {
            Some(hints) => font.face_with(cut.px, hints),
            None => font.face(cut.px).ok_or(Refused::Unusable)?,
        };
        let mut work = Workspace::default();
        let mut result = Ok(());
        for ch in text {
            if cut.letters.contains_key(&ch) {
                continue;
            }
            if !files.go_on() {
                result = Err(Refused::Stopped);
                break;
            }
            // Past this only a damaged font has more, and it shows gaps.
            let letter = (cut.bytes < CUT_BYTES)
                .then(|| face.letter(ch, &mut work))
                .flatten();
            cut.insert(ch, letter);
        }
        cut.hints = Some(face.into_hints());
        result
    }
}
