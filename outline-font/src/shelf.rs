//! Font files held in memory, and the letters drawn from them.
//!
//! Loading a file takes far longer than drawing its letters, so letters stay
//! after their file has made room for another.

use alloc::{collections::BTreeMap, vec::Vec};
use core::mem::size_of;

use crate::{Face, FontFile, Hints, Letter, Pair, Tones, Width, Workspace};

/// The letters kept for each style and size, in bytes. A page starts with at
/// most half of it, so there is room for the letters it adds.
const CUT_BYTES: usize = 256 * 1024;
/// The most bytes [`Shelf::save`] writes for a style. English in one style takes
/// about a tenth of it.
const SAVED_BYTES: usize = 64 * 1024;
const _: () = assert!(SAVED_BYTES < CUT_BYTES / 2);
/// The length saved for a character the font lacks.
const LACKED: u16 = u16::MAX;
/// The character, the length of its bits and its shape.
const SAVED_LETTER_BYTES: usize = 4 + 2 + 5;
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

struct LoadedOnly<'a> {
    go_on: &'a mut dyn FnMut() -> bool,
}

impl Files for LoadedOnly<'_> {
    fn size(&mut self, _: u64) -> Option<usize> {
        None
    }

    fn read(&mut self, _: u64, _: &mut dyn FnMut(&[u8])) -> bool {
        false
    }

    fn go_on(&mut self) -> bool {
        (self.go_on)()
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

/// What breaking lines in a style takes.
pub struct Measures {
    /// In the order asked for. `None` for a character the font lacks.
    pub widths: Vec<Option<Width>>,
    /// By left character, then right.
    pub kerning: Vec<Pair>,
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
    /// A bit for each copy that has all the letters here, as told to
    /// [`Shelf::mark_saved`].
    saved: u8,
}

impl Cut {
    fn is(&self, style: Style, px: u8) -> bool {
        self.style == style && self.px == px
    }

    fn insert(&mut self, ch: char, letter: Option<Letter>) {
        self.bytes += Self::bytes_of(&letter);
        self.letters.insert(ch, letter);
    }

    fn bytes_of(letter: &Option<Letter>) -> usize {
        let bits = letter.as_ref().map_or(0, |letter| letter.bits.capacity());
        bits + size_of::<(char, Option<Letter>)>()
    }

    /// Leaves room for a page of letters. Those most pages use stay, so that
    /// they need no drawing again and are there to save.
    fn make_room(&mut self) {
        if self.bytes <= CUT_BYTES / 2 {
            return;
        }
        // A full cut says of letters the font has that it lacks them.
        if self.bytes < CUT_BYTES {
            let common = |ch: char| matches!(ch, ' '..='~' | '\u{2010}'..='\u{2044}');
            self.letters.retain(|ch, _| common(*ch));
            self.bytes = self.letters.values().map(Self::bytes_of).sum();
        }
        if self.bytes > CUT_BYTES / 2 {
            self.letters.clear();
            self.bytes = 0;
        }
    }
}

pub struct Shelf {
    /// The most bytes of font files to hold at once.
    limit: usize,
    tones: Tones,
    /// Least recently used first, as are `cuts`.
    files: Vec<Loaded>,
    cuts: Vec<Cut>,
    /// The letters of a sample.
    sample: Option<Cut>,
    /// What `cuts` had before a sample took its place.
    pages: Option<Vec<Cut>>,
    unusable: Vec<u64>,
}

impl Shelf {
    pub fn new(limit: usize, tones: Tones) -> Self {
        Self {
            limit,
            tones,
            files: Vec::new(),
            cuts: Vec::new(),
            sample: None,
            pages: None,
            unusable: Vec::new(),
        }
    }

    /// Drops everything. For when the numbers may name other files.
    pub fn clear(&mut self) {
        *self = Self::new(self.limit, self.tones);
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
        let (first, rest) = if self.pages.is_some() {
            let page = self.page_cut(style, px);
            let sample = self.cut(style, px);
            let missing = |ch: &char| {
                !sample.is_some_and(|cut| cut.letters.contains_key(ch))
                    && !page.is_some_and(|cut| cut.letters.contains_key(ch))
            };
            let mut text = text.filter(missing);
            let Some(first) = text.next() else {
                return Ok(());
            };
            if !files.go_on() {
                return Err(Refused::Stopped);
            }
            let rest = text.collect::<Vec<_>>();
            self.use_cut(style, px);
            (first, rest)
        } else {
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
            (first, text.collect::<Vec<_>>())
        };
        self.load(style.file, files)?;
        let tones = self.tones;
        self.with_face(|_, face, cut| {
            let mut work = Workspace::default();
            for ch in core::iter::once(first).chain(rest) {
                if cut.letters.contains_key(&ch) {
                    continue;
                }
                if !files.go_on() {
                    return Err(Refused::Stopped);
                }
                // Past this only a damaged font has more, and it shows gaps.
                let letter = (cut.bytes < CUT_BYTES)
                    .then(|| face.letter(ch, tones, &mut work))
                    .flatten();
                cut.insert(ch, letter);
                cut.saved = 0;
            }
            Ok(())
        })?
    }

    /// [`Self::prepare`] for text that no page needs yet. It does not load the
    /// file or drop letters to make room, and is [`Refused::Unread`] instead.
    pub fn prepare_ahead(
        &mut self,
        style: Style,
        px: u8,
        text: impl Iterator<Item = char>,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<(), Refused> {
        let full = self
            .cut(style, px)
            .is_some_and(|cut| cut.bytes > CUT_BYTES / 2);
        if full || !self.is_loaded(style.file) {
            return Err(Refused::Unread);
        }
        self.prepare(style, px, text, &mut LoadedOnly { go_on })
    }

    /// Measures `text` in a style, loading its file.
    pub fn measure(
        &mut self,
        style: Style,
        px: u8,
        text: impl Iterator<Item = char>,
        files: &mut impl Files,
    ) -> Result<Measures, Refused> {
        if self.unusable.contains(&style.file) {
            return Err(Refused::Unusable);
        }
        self.use_cut(style, px);
        self.load(style.file, files)?;
        self.with_face(|font, face, _| {
            let mut work = Workspace::default();
            Measures {
                widths: text.map(|ch| face.width(ch, &mut work)).collect(),
                kerning: font.kerning().pairs(px),
            }
        })
    }

    /// Keeps the letters made until [`Self::end_sample`] apart, so that a sample
    /// takes no room from the pages and leaves their cuts untouched. Only the
    /// last sample style stays; letters already in a page cut are reused in place.
    pub fn begin_sample(&mut self, style: Style, px: u8) {
        if self.pages.is_none() {
            let sample = self
                .sample
                .take()
                .filter(|cut| cut.is(style, px))
                .into_iter()
                .collect();
            self.pages = Some(core::mem::replace(&mut self.cuts, sample));
        }
    }

    pub fn end_sample(&mut self) {
        if let Some(pages) = self.pages.take() {
            self.sample = core::mem::replace(&mut self.cuts, pages).pop();
        }
    }

    /// Drops the letters of the last sample.
    pub fn drop_sample(&mut self) {
        self.sample = None;
    }

    /// Whether it has letters of a style, other than those of a sample.
    pub fn holds(&self, style: Style, px: u8) -> bool {
        self.cut(style, px).is_some() || self.page_cut(style, px).is_some()
    }

    /// A letter [`Self::prepare`] has drawn, for a page or a sample. `None` when
    /// the font lacks it, or when it is not drawn yet.
    pub fn letter(&self, style: Style, px: u8, ch: char) -> Option<&Letter> {
        self.entry(style, px, ch)?.as_ref()
    }

    /// Whether [`Self::prepare`] has found that the font lacks a letter. False
    /// for a letter it has not drawn yet.
    pub fn lacks(&self, style: Style, px: u8, ch: char) -> bool {
        matches!(self.entry(style, px, ch), Some(None))
    }

    fn cut(&self, style: Style, px: u8) -> Option<&Cut> {
        self.cuts.iter().find(|cut| cut.is(style, px))
    }

    fn page_cut(&self, style: Style, px: u8) -> Option<&Cut> {
        self.pages.as_deref()?.iter().find(|cut| cut.is(style, px))
    }

    fn entry(&self, style: Style, px: u8, ch: char) -> Option<&Option<Letter>> {
        self.cut(style, px)
            .and_then(|cut| cut.letters.get(&ch))
            .or_else(|| {
                self.page_cut(style, px)
                    .and_then(|cut| cut.letters.get(&ch))
            })
            .or_else(|| {
                self.sample
                    .as_ref()
                    .filter(|cut| cut.is(style, px))
                    .and_then(|cut| cut.letters.get(&ch))
            })
    }

    /// Whether a style has letters that a copy lacks. `copy` is below 8, for a
    /// caller that saves the same letters in more than one place.
    pub fn has_unsaved(&self, style: Style, px: u8, copy: u8) -> bool {
        self.cut(style, px)
            .is_some_and(|cut| !cut.letters.is_empty() && cut.saved & 1 << copy == 0)
    }

    pub fn mark_saved(&mut self, style: Style, px: u8, copy: u8) {
        let mut cuts = self.cuts.iter_mut();
        if let Some(cut) = cuts.find(|cut| cut.is(style, px)) {
            cut.saved |= 1 << copy;
        }
    }

    /// Has every letter count as unsaved, for when the copies are other ones.
    pub fn forget_saved(&mut self) {
        self.cuts.iter_mut().for_each(|cut| cut.saved = 0);
    }

    /// Writes a style's letters to the end of `out`, for [`Self::restore`].
    pub fn save(&self, style: Style, px: u8, out: &mut Vec<u8>) {
        let Some(cut) = self.cut(style, px) else {
            return;
        };
        let end = out.len() + SAVED_BYTES;
        for (ch, letter) in &cut.letters {
            let bits = letter.as_ref().map_or(&[][..], |letter| &letter.bits);
            let length = u16::try_from(bits.len()).unwrap_or(LACKED);
            if (length == LACKED) || out.len() + SAVED_LETTER_BYTES + bits.len() > end {
                continue;
            }
            // A full cut says that of letters the font has.
            if letter.is_none() && cut.bytes >= CUT_BYTES {
                continue;
            }
            out.extend_from_slice(&u32::from(*ch).to_le_bytes());
            let length = if letter.is_some() { length } else { LACKED };
            out.extend_from_slice(&length.to_le_bytes());
            let blank = Letter::default();
            let shape = letter.as_ref().unwrap_or(&blank);
            let [x_offset, y_offset, shift_fp] =
                [shape.x_offset, shape.y_offset, shape.shift_fp].map(|value| value as u8);
            out.extend_from_slice(&[shape.width, shape.height, x_offset, y_offset, shift_fp]);
            out.extend_from_slice(bits);
        }
    }

    /// Takes back what [`Self::save`] wrote to `copy`, beside the letters
    /// already here, as many as leave room for a page. False when `saved` ends
    /// in the middle of a letter.
    pub fn restore(&mut self, style: Style, px: u8, copy: u8, mut saved: &[u8]) -> bool {
        self.use_cut(style, px);
        let Some(cut) = self.cuts.last_mut() else {
            return false;
        };
        let mut only_here = cut.letters.len();
        while !saved.is_empty() {
            let Some((head, rest)) = saved.split_first_chunk::<SAVED_LETTER_BYTES>() else {
                return false;
            };
            let [c0, c1, c2, c3, l0, l1, width, height, x_offset, y_offset, shift_fp] = *head;
            let length = u16::from_le_bytes([l0, l1]);
            let lacked = length == LACKED;
            let length = if lacked { 0 } else { usize::from(length) };
            let Some((bits, rest)) = rest.split_at_checked(length) else {
                return false;
            };
            let Some(ch) = char::from_u32(u32::from_le_bytes([c0, c1, c2, c3])) else {
                return false;
            };
            saved = rest;
            if cut.letters.contains_key(&ch) {
                only_here = only_here.saturating_sub(1);
                continue;
            }
            let letter = Letter {
                width,
                height,
                x_offset: x_offset as i8,
                y_offset: y_offset as i8,
                shift_fp: shift_fp as i8,
                bits: bits.to_vec(),
            };
            let letter = (!lacked).then_some(letter);
            if cut.bytes + Cut::bytes_of(&letter) > CUT_BYTES / 2 {
                continue;
            }
            cut.insert(ch, letter);
            // The other copies may lack this one.
            cut.saved = 0;
        }
        if only_here == 0 {
            cut.saved |= 1 << copy;
        }
        true
    }

    /// Has a file refused as one that is not a font.
    pub fn refuse(&mut self, file: u64) {
        if !self.unusable.contains(&file) {
            self.unusable.push(file);
        }
    }

    pub fn tones(&self) -> Tones {
        self.tones
    }

    /// The most bytes of font files it holds, and so the largest file.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Whether the file was found not to be a font it can draw.
    pub fn is_unusable(&self, file: u64) -> bool {
        self.unusable.contains(&file)
    }

    pub fn is_loaded(&self, file: u64) -> bool {
        self.files.iter().any(|held| held.file == file)
    }

    /// The bytes of font files held.
    pub fn file_bytes(&self) -> usize {
        self.files.iter().map(|held| held.data.len()).sum()
    }

    /// Moves the cut to the end of `cuts`, as the most recently used, and leaves
    /// room in it for a page of letters.
    fn use_cut(&mut self, style: Style, px: u8) {
        let at = self.cuts.iter().position(|cut| cut.is(style, px));
        let mut cut = match at {
            Some(at) => self.cuts.remove(at),
            None => {
                if self.cuts.len() == MAX_CUTS {
                    self.cuts.remove(0);
                }
                // A sample that is chosen has its first letters.
                let sample = self.sample.take_if(|cut| cut.is(style, px));
                let letters = sample.map(|cut| (cut.hints, cut.letters, cut.bytes));
                let (hints, letters, bytes) = letters.unwrap_or_default();
                Cut {
                    style,
                    px,
                    hints,
                    letters,
                    bytes,
                    saved: 0,
                }
            }
        };
        cut.make_room();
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

    /// Opens the last file at the size and weight of the last cut.
    fn with_face<R>(
        &mut self,
        work: impl FnOnce(&FontFile<'_>, &Face<'_>, &mut Cut) -> R,
    ) -> Result<R, Refused> {
        let (Some(held), Some(cut)) = (self.files.last(), self.cuts.last_mut()) else {
            return Err(Refused::Unread);
        };
        let hints = cut.hints.take();
        let opened = FontFile::open(&held.data, cut.style.weight).and_then(|font| {
            let face = match hints {
                Some(hints) => font.face_with(cut.px, hints),
                None => font.face(cut.px)?,
            };
            let result = work(&font, &face, cut);
            cut.hints = Some(face.into_hints());
            Some(result)
        });
        if opened.is_none() {
            let file = held.file;
            self.files.pop();
            self.unusable.push(file);
        }
        opened.ok_or(Refused::Unusable)
    }
}
