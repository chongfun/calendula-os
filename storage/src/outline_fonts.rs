//! TTF and OTF files on the card, for boards with PSRAM.
//!
//! Each folder in `/READER/FONTS` is a family. What a file is comes from the
//! file, so its name does not matter. A scan reads only headers, and a file is
//! loaded when a style is measured or a page needs a letter from it.
//!
//! A family sits in the reader's list of font packs, and its widths and kerning
//! are kept in the layout of a pack file. Breaking lines then works as it does
//! for a pack.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::ops::ControlFlow;

use display::font::{
    style_from_marker_code, FontFamily, FontSize, FontStyle, FontWeight, StyledChars, TypeSettings,
    STYLE_MARKER,
};
use display::gray::GrayGlyph;
use embedded_sdmmc::{
    BlockDevice, DirEntry, Directory, LfnBuffer, Mode, ShortFileName, TimeSource,
};
pub use outline_font::Tones;
use outline_font::{closest, Files, Header, Measures, Refused, Shelf, Style, Width};
use proto::font_pack::{
    font_pack_codepoint_index, font_pack_codepoints, FontPackFaceRecord, FONT_PACK_DIR,
    FONT_PACK_KERNING_BYTES, FONT_PACK_MAX_KERNING_PAIRS, FONT_PACK_MAX_NAME_BYTES,
    FONT_PACK_METRIC_BYTES, FONT_PACK_SIZE_LARGE, FONT_PACK_SIZE_MEDIUM, FONT_PACK_SIZE_SMALL,
};
use proto::image::token::{inline_pieces, InlinePiece};
use reader_cache::store::{FontPackEntry, FontPackFile, ReaderStore};
use ui::custom_font::{MetricRecord, PackReader, PackSource};

use crate::card::Card;
use crate::custom_font::{FaceFile, MetricCache};
use crate::saved_fonts::{self, Fields, Kind};

/// The most bytes of font files loaded at once. PSRAM has 7.9 MB for card
/// fonts. Drawn letters take up to 1 MB, and drawing one from a damaged file
/// can take 2 MB for a moment.
pub const LOADED_BYTES: usize = 5 * 1024 * 1024;
const MAX_FAMILIES: usize = 32;
/// The most files looked at in a family's folder.
const MAX_FILES_IN_FAMILY: usize = 32;

/// Part of every family's identity. Raise it when a font is measured
/// differently, so the pages stored for it are counted again.
const MEASURE_REVISION: u64 = 1;
/// The tables kept: four styles in the size in use and in the last one.
const MAX_TABLES: usize = 8;
/// Where a style's tables would be in a pack file. The kerning follows the
/// widths of every character a pack can hold.
const TABLE_BYTES: u32 = 0x1_0000;
const KERNING_AT: u32 = 0x8000;
const _: () = {
    let widths = proto::font_pack::FONT_PACK_CODEPOINT_COUNT as usize * FONT_PACK_METRIC_BYTES;
    assert!(widths <= KERNING_AT as usize);
    let kerning = FONT_PACK_MAX_KERNING_PAIRS * FONT_PACK_KERNING_BYTES;
    assert!(kerning <= (TABLE_BYTES - KERNING_AT) as usize);
};
/// Read from the card at once, on the stack, as PSRAM cannot take it straight.
const PIECE_BYTES: usize = 4096;

const STYLES: [FontStyle; 4] = [
    FontStyle::Regular,
    FontStyle::Italic,
    FontStyle::Bold,
    FontStyle::BoldItalic,
];
/// The characters beyond ASCII that most English pages use: dashes, curly
/// quotes and an ellipsis.
const PUNCTUATION: [char; 7] = [
    '\u{2013}', '\u{2014}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2026}',
];
/// The advance saved for a character with an empty record.
const NO_RECORD: u16 = u16::MAX;

/// How the reader asks for a font.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Want {
    pub size: FontSize,
    pub weight: FontWeight,
    pub style: FontStyle,
}

impl Want {
    /// Samples are in the regular style.
    fn of_sample(settings: TypeSettings) -> Self {
        Self {
            size: settings.size,
            weight: settings.weight,
            style: FontStyle::Regular,
        }
    }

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

    /// The style and weight in a face record of a family. A pack has no face
    /// for regular text set heavy, and uses its bold.
    fn code(self) -> u8 {
        self.style as u8 + 4 * self.weight as u8
    }

    /// What a record from [`Tables::face`] is for.
    fn of_face(face: FontPackFaceRecord) -> Option<Self> {
        Some(Self {
            size: match face.size_px {
                FONT_PACK_SIZE_SMALL => FontSize::Small,
                FONT_PACK_SIZE_MEDIUM => FontSize::Medium,
                FONT_PACK_SIZE_LARGE => FontSize::Large,
                _ => return None,
            },
            weight: FontWeight::from_u8(face.style / 4)?,
            style: match face.style % 4 {
                0 => FontStyle::Regular,
                1 => FontStyle::Italic,
                2 => FontStyle::Bold,
                _ => FontStyle::BoldItalic,
            },
        })
    }

    /// The key of its face record.
    fn face_key(self) -> (u8, u8) {
        (self.px(), self.code())
    }

    /// Where its tables start, as an offset no other has.
    fn table_offset(self) -> u32 {
        // Not zero, which is where a pack has its header.
        TABLE_BYTES * (1 + u32::from(self.code()) + 8 * self.size as u32)
    }
}

struct FontOnCard {
    file: ShortFileName,
    size: u32,
    /// Where it starts on the card and its dates. Another copy with the same
    /// header differs in this, though its contents can be damaged.
    copy: u64,
    header: Header,
}

struct Family {
    /// The folder's own name.
    name: String,
    folder: ShortFileName,
    fonts: Vec<FontOnCard>,
    /// Which fonts are in it, in any order.
    identity: u64,
}

/// The widths and kerning of one style, as records of a pack file.
#[derive(Clone)]
struct Tables {
    family: u64,
    want: Want,
    /// What stands in for the style wanted.
    drawn: Style,
    widths: Vec<MetricRecord>,
    kerning: Vec<u8>,
}

impl Tables {
    fn new(family: u64, want: Want, drawn: Style, measures: &Measures) -> Self {
        // A character the font lacks is drawn as a question mark.
        let missing = font_pack_codepoints()
            .position(|codepoint| codepoint == u16::from(b'?'))
            .and_then(|at| *measures.widths.get(at)?)
            .unwrap_or_default();
        let widths = font_pack_codepoints().zip(&measures.widths);
        let widths = widths.map(|(codepoint, width)| {
            // An empty record here has the reader draw its own raised digit.
            let raised = display::font::superscript_digit_value(codepoint).is_some();
            match width {
                Some(width) => width_record(*width),
                None if raised => [0; FONT_PACK_METRIC_BYTES],
                None => width_record(missing),
            }
        });
        let pairs = measures.kerning.iter().take(FONT_PACK_MAX_KERNING_PAIRS);
        Self {
            family,
            want,
            drawn,
            widths: widths.collect(),
            kerning: pairs
                .flat_map(|pair| {
                    let [a, b] = pair.left.to_le_bytes();
                    let [c, d] = pair.right.to_le_bytes();
                    let [e, f] = pair.adjust.to_le_bytes();
                    [a, b, c, d, e, f]
                })
                .collect(),
        }
    }

    fn save(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.drawn.file.to_le_bytes());
        out.extend_from_slice(&self.drawn.weight.to_le_bytes());
        for count in [self.widths.len(), self.kerning.len()] {
            out.extend_from_slice(&(count as u16).to_le_bytes());
        }
        for record in &self.widths {
            let [.., width, height, x_offset, _, low, high] = *record;
            let empty = height == 0;
            let [low, high] = if empty {
                NO_RECORD.to_le_bytes()
            } else {
                [low, high]
            };
            out.extend_from_slice(&[width, x_offset, low, high]);
        }
        out.extend_from_slice(&self.kerning);
    }

    /// Reads what [`Self::save`] wrote.
    fn restore(family: u64, want: Want, saved: &mut Fields<'_>) -> Option<Self> {
        let drawn = Style {
            file: saved.u64()?,
            weight: saved.u16()?,
        };
        let (widths, kerning) = (usize::from(saved.u16()?), usize::from(saved.u16()?));
        if widths != font_pack_codepoints().count() {
            return None;
        }
        let (records, _) = saved.bytes(widths * 4)?.as_chunks::<4>();
        let widths = records.iter().map(|&[width, x_offset, low, high]| {
            let advance_fp = u16::from_le_bytes([low, high]);
            if advance_fp == NO_RECORD {
                return [0; FONT_PACK_METRIC_BYTES];
            }
            width_record(Width {
                advance_fp,
                x_offset: x_offset as i8,
                width,
            })
        });
        Some(Self {
            family,
            want,
            drawn,
            widths: widths.collect(),
            kerning: saved.bytes(kerning)?.to_vec(),
        })
    }

    fn face(&self) -> FontPackFaceRecord {
        let (px, at) = (self.want.px(), self.want.table_offset());
        FontPackFaceRecord {
            size_px: px,
            style: self.want.code(),
            // Only for placing raised digits. Pages have their own spacing.
            line_height: px + px / 4,
            baseline: px,
            metrics_offset: at,
            metric_count: self.widths.len() as u32,
            kerning_offset: at + KERNING_AT,
            kerning_count: (self.kerning.len() / FONT_PACK_KERNING_BYTES) as u32,
            ..FontPackFaceRecord::EMPTY
        }
    }
}

fn width_record(width: Width) -> MetricRecord {
    // Only a broken font has a letter wide enough to be taken for `NO_RECORD`.
    let [low, high] = width.advance_fp.min(NO_RECORD - 1).to_le_bytes();
    // The length is not zero, which would say the character is missing.
    let x_offset = width.x_offset as u8;
    [0, 0, 0, 0, 1, 0, width.width, 1, x_offset, 0, low, high]
}

impl Family {
    fn identity_of(fonts: &[FontOnCard]) -> u64 {
        let fonts = fonts.iter().map(|font| {
            let Header {
                identity,
                italic,
                weights: (low, high),
            } = font.header;
            let style = u64::from(low) << 32 | u64::from(high) << 16 | u64::from(italic);
            mix(identity ^ mix(style))
        });
        // Zero means no pack.
        mix(fonts.fold(MEASURE_REVISION, u64::wrapping_add)).max(1)
    }

    /// Which copies of its fonts are on the card, in any order.
    fn copies(&self) -> u64 {
        let fonts = self.fonts.iter();
        let copies = fonts.map(|font| mix(font.header.identity ^ mix(font.copy)));
        copies.fold(0, u64::wrapping_add)
    }

    /// The font that stands in for a style, out of those `shelf` can draw.
    fn closest(&self, shelf: &Shelf, want: Want) -> Option<(&FontOnCard, Style)> {
        self.closest_without(shelf, &[], want)
    }

    /// As [`Self::closest`], also skipping candidate refusals not yet applied to `shelf`.
    fn closest_without(
        &self,
        shelf: &Shelf,
        refused: &[u64],
        want: Want,
    ) -> Option<(&FontOnCard, Style)> {
        let fonts = self.fonts.iter();
        let mut usable = fonts.filter(|font| {
            let id = font.header.identity;
            !shelf.is_unusable(id) && !refused.contains(&id)
        });
        let headers = usable.clone().map(|font| font.header);
        let (at, weight) = closest(headers, want.weight(), want.italic())?;
        let font = usable.nth(at)?;
        let file = font.header.identity;
        Some((font, Style { file, weight }))
    }
}

/// The last step of SplitMix64.
fn mix(value: u64) -> u64 {
    let value = (value ^ value >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let value = (value ^ value >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ value >> 31
}

/// What text is measured in: a family at one size and weight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    family: u64,
    size: FontSize,
    weight: FontWeight,
}

impl Layout {
    /// Which file has the letters of a size. Each weight has its own, though
    /// both can be drawn from the same letters.
    fn copy(self) -> u8 {
        self.weight as u8
    }

    fn wants(self) -> [Want; 4] {
        STYLES.map(|style| Want {
            size: self.size,
            weight: self.weight,
            style,
        })
    }
}

/// The card's families, and what is loaded of them.
pub struct OutlineFonts {
    families: Vec<Family>,
    /// Whether those are all the families on the card.
    whole: bool,
    shelf: Shelf,
    /// Least recently used first.
    tables: Vec<Tables>,
    /// The last one measured, whose letters are the ones to save.
    layout: Option<Layout>,
    /// How many of [`STYLES`] have had their common letters drawn ahead.
    drawn_ahead: usize,
    /// Told when work on a file from the card starts and ends.
    watch: fn(bool),
}

/// Families read from one scan before committing them alongside the font pack list.
pub(crate) struct ScannedFamilies {
    families: Vec<Family>,
    unread: bool,
    /// Whether these are all the families on the card.
    whole: bool,
}

impl ScannedFamilies {
    pub(crate) fn unread(&self) -> bool {
        self.unread
    }

    /// Puts the families after the first `count` of `packs`, as many as fit, and
    /// returns how many there are then. A second copy of a family is left out.
    pub(crate) fn list_after(&self, count: usize, packs: &mut [FontPackEntry]) -> usize {
        let families = self.families.iter().enumerate();
        let families = families
            .filter(|(at, family)| {
                self.families
                    .iter()
                    .position(|other| other.identity == family.identity)
                    == Some(*at)
            })
            .filter_map(|(_, family)| {
                // Not on the heap, since this is not watched.
                let mut folder = heapless::String::<12>::new();
                write!(folder, "{}", family.folder).ok()?;
                Some(FontPackEntry {
                    identity: family.identity,
                    file: FontPackFile::new(&folder)?,
                })
            });
        let free = packs[count..].iter_mut();
        count
            + free
                .zip(families)
                .map(|(pack, family)| *pack = family)
                .count()
    }
}

/// The card could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardFault;

impl OutlineFonts {
    /// `limit` is the most bytes of font files to hold, as [`LOADED_BYTES`].
    pub fn new(limit: usize, tones: Tones) -> Self {
        Self {
            families: Vec::new(),
            whole: false,
            shelf: Shelf::new(limit, tones),
            tables: Vec::new(),
            layout: None,
            drawn_ahead: 0,
            watch: |_| {},
        }
    }

    /// Calls `watch` with true before work on card fonts and with false after
    /// it, for a board that wants to know what it crashed in.
    pub fn watched_by(mut self, watch: fn(bool)) -> Self {
        self.watch = watch;
        self
    }

    /// Reads the families without replacing the live list.
    pub(crate) fn scan_families<D, T, const ND: usize, const NF: usize, const NV: usize>(
        &self,
        root: &Directory<'_, D, T, ND, NF, NV>,
    ) -> Result<ScannedFamilies, CardFault>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        (self.watch)(true);
        let scanned = self.read_families(root);
        (self.watch)(false);
        scanned
    }

    fn read_families<D, T, const ND: usize, const NF: usize, const NV: usize>(
        &self,
        root: &Directory<'_, D, T, ND, NF, NV>,
    ) -> Result<ScannedFamilies, CardFault>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        let Some(folder) = fonts_folder(root)? else {
            return Ok(ScannedFamilies {
                families: Vec::new(),
                unread: false,
                whole: true,
            });
        };
        let mut families = family_folders(&folder)?;
        let all_listed = families.len() < MAX_FAMILIES;
        let mut unread = false;
        for family in &mut families {
            let fonts = family_fonts(&folder, &family.folder);
            family.fonts = fonts.unwrap_or_else(|_| {
                unread = true;
                Vec::new()
            });
            let limit = self.shelf.limit() as u64;
            family.fonts.retain(|font| u64::from(font.size) <= limit);
            // The folder may list the files in another order after a copy, and
            // which of two alike fonts is used must not change with it.
            family.fonts.sort_by_key(|font| font.header.identity);
            family.identity = Family::identity_of(&family.fonts);
        }
        families.retain(|family| !family.fonts.is_empty());
        families.sort_by_cached_key(|family| family.name.to_lowercase());
        Ok(ScannedFamilies {
            families,
            unread,
            whole: all_listed && !unread,
        })
    }

    /// Publishes families read by [`Self::scan_families`].
    pub(crate) fn commit_scan(&mut self, scanned: ScannedFamilies) {
        self.families = scanned.families;
        self.whole = scanned.whole;
    }

    /// Lists the families again, by name. On a fault the old list stays. If
    /// there is none, the families that could be read are listed.
    pub fn scan<D, T, const ND: usize, const NF: usize, const NV: usize>(
        &mut self,
        root: &Directory<'_, D, T, ND, NF, NV>,
    ) -> Result<(), CardFault>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        let scanned = self.scan_families(root)?;
        let unread = scanned.unread;
        if !unread || self.families.is_empty() {
            self.commit_scan(scanned);
        }
        if unread {
            Err(CardFault)
        } else {
            Ok(())
        }
    }

    /// The names of the families, in order.
    pub fn names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.families.iter().map(|family| family.name.as_str())
    }

    /// The name of the family with this identity, cut to what the store keeps.
    pub(crate) fn name_of(&self, identity: u64) -> Option<&str> {
        let name = &self.families[self.family(identity)?].name;
        Some(&name[..name.floor_char_boundary(FONT_PACK_MAX_NAME_BYTES)])
    }

    fn family(&self, identity: u64) -> Option<usize> {
        let mut families = self.families.iter();
        families.position(|family| family.identity == identity)
    }

    /// Measures the four styles of a family at one size and weight, so
    /// text can be measured in them. Needs as much stack as
    /// [`Self::prepare`], and can take a second or two the first time. After
    /// that the measures and letters saved on the card are used.
    #[inline(never)]
    pub fn measure(
        &mut self,
        card: &mut impl Card,
        family: usize,
        size: FontSize,
        weight: FontWeight,
    ) -> Result<[FontPackFaceRecord; 4], Refused> {
        (self.watch)(true);
        let faces = self.measure_styles(card, family, size, weight);
        (self.watch)(false);
        faces
    }

    fn measure_styles(
        &mut self,
        card: &mut impl Card,
        family: usize,
        size: FontSize,
        weight: FontWeight,
    ) -> Result<[FontPackFaceRecord; 4], Refused> {
        let identity = self.families.get(family).ok_or(Refused::Unusable)?.identity;
        let layout = Layout {
            family: identity,
            size,
            weight,
        };
        let mut unsaved = false;
        if self.layout != Some(layout) {
            // The letters of the last one make room for this one's.
            self.write_letters(card);
            // Another family can use the same font, and has files of its own.
            if self.layout.is_none_or(|last| last.family != identity) {
                self.shelf.forget_saved();
            }
            self.layout = None;
            self.drawn_ahead = 0;
            // Another weight can have the same tables, and a file of its own.
            unsaved = !self.restore(card, family, layout);
        }
        let mut faces = [FontPackFaceRecord::EMPTY; 4];
        for (face, want) in faces.iter_mut().zip(layout.wants()) {
            unsaved |= self.held_tables(family, want).is_none();
            let tables = self.tables_for(card, family, want)?;
            *face = tables.face();
            self.keep(tables);
        }
        self.layout = Some(layout);
        if unsaved {
            self.save_measures(card, family, layout);
        }
        Ok(faces)
    }

    /// Makes a sample of a style ready to draw, before the book is laid out in
    /// it. The widths and letters of the open book stay, and nothing is saved.
    /// Needs as much stack as [`Self::prepare`].
    #[inline(never)]
    fn prepare_sample(
        &mut self,
        card: &mut impl Card,
        family: usize,
        want: Want,
        text: &str,
    ) -> Result<(), Refused> {
        let layout = Layout {
            family: self.families.get(family).ok_or(Refused::Unusable)?.identity,
            size: want.size,
            weight: want.weight,
        };
        (self.watch)(true);
        if self.held_tables(family, want).is_none() {
            self.load_measures(card, family, layout);
        }
        let Some((_, drawn)) = self.stand_in(family, want) else {
            (self.watch)(false);
            return Err(Refused::Unusable);
        };
        self.shelf.begin_sample(drawn, want.px());
        let ready = self.make_sample_letters(card, family, layout, want, drawn, text);
        self.shelf.end_sample();
        (self.watch)(false);
        ready
    }

    fn make_sample_letters(
        &mut self,
        card: &mut impl Card,
        family: usize,
        layout: Layout,
        want: Want,
        drawn: Style,
        text: &str,
    ) -> Result<(), Refused> {
        if !self.shelf.holds(drawn, want.px()) {
            self.load_letters(card, family, layout, Some(drawn));
        }
        let tables = self.tables_for(card, family, want)?;
        self.keep(tables);
        // The question mark stands in for what the font lacks.
        let text = text.chars().map(drawn_character).chain(['?']);
        self.draw_letters(card, family, want, text, &mut || true)
    }

    fn keep(&mut self, tables: Tables) {
        self.tables
            .retain(|held| (held.family, held.want) != (tables.family, tables.want));
        if self.tables.len() == MAX_TABLES {
            // Those of the open book stay while samples come and go.
            let of_the_book = |held: &Tables| {
                let want = held.want;
                self.layout.is_some_and(|book| {
                    (book.family, book.size, book.weight) == (held.family, want.size, want.weight)
                })
            };
            let oldest = self.tables.iter().position(|held| !of_the_book(held));
            self.tables.remove(oldest.unwrap_or(0));
        }
        self.tables.push(tables);
    }

    fn key(&self, layout: Layout) -> saved_fonts::Key {
        let family = self.family(layout.family);
        saved_fonts::Key {
            identity: layout.family,
            copies: family.map_or(0, |family| self.families[family].copies()),
            size: layout.size as u8,
            weight: layout.weight as u8,
            gray: self.shelf.tones() == Tones::WithGray,
        }
    }

    /// Takes what is saved for a layout, as far as it can be used. Returns
    /// whether that includes the measures.
    #[inline(never)]
    fn restore(&mut self, card: &mut impl Card, family: usize, layout: Layout) -> bool {
        let has_measures = self.load_measures(card, family, layout);
        self.load_letters(card, family, layout, None);
        has_measures
    }

    fn load_measures(&mut self, card: &mut impl Card, family: usize, layout: Layout) -> bool {
        let Some(saved) = saved_fonts::load(card, self.key(layout), Kind::Measures) else {
            return false;
        };
        let fit = self.restore_measures(family, layout, &saved).is_some();
        if !fit {
            slog!("font: saved measures do not fit");
        }
        fit
    }

    /// Takes the letters of all four styles, or only those of one.
    fn load_letters(
        &mut self,
        card: &mut impl Card,
        family: usize,
        layout: Layout,
        only: Option<Style>,
    ) {
        let Some(saved) = saved_fonts::load(card, self.key(layout), Kind::Letters) else {
            return;
        };
        let (px, mut styles) = self.drawn_styles(family, layout);
        styles.retain(|style| only.is_none_or(|only| *style == only));
        if self.restore_letters(layout, px, &styles, &saved).is_none() {
            slog!("font: saved letters do not fit");
        }
    }

    /// The files that turned out not to be fonts, then for each style the place
    /// of its tables, then the tables.
    fn save_measures(&mut self, card: &mut impl Card, family: usize, layout: Layout) {
        let mut body = Vec::new();
        let Some(fonts) = self.families.get(family).map(|family| &family.fonts) else {
            return;
        };
        let files = fonts.iter().map(|font| font.header.identity);
        let refused: Vec<u64> = files.filter(|file| self.shelf.is_unusable(*file)).collect();
        body.push(refused.len() as u8);
        for file in refused {
            body.extend_from_slice(&file.to_le_bytes());
        }
        let mut distinct: Vec<&Tables> = Vec::new();
        for want in layout.wants() {
            let Some(held) = self.held_tables(family, want) else {
                return;
            };
            let at = distinct
                .iter()
                .position(|tables| tables.drawn == held.drawn);
            body.push(at.unwrap_or(distinct.len()) as u8);
            if at.is_none() {
                distinct.push(held);
            }
        }
        for tables in distinct {
            tables.save(&mut body);
        }
        let current: Vec<u64> = self.families.iter().map(|family| family.identity).collect();
        let current = self.whole.then_some(&current[..]);
        if !saved_fonts::save(card, self.key(layout), Kind::Measures, &body, current) {
            slog!("font: measures not saved");
        }
    }

    fn restore_measures(&mut self, family: usize, layout: Layout, saved: &[u8]) -> Option<()> {
        let target = self.families.get(family)?;
        let mut saved = Fields(saved);
        let count = usize::from(saved.u8()?);
        let mut refused = Vec::new();
        for _ in 0..count {
            let file = saved.u64()?;
            if !target.fonts.iter().any(|font| font.header.identity == file) {
                return None;
            }
            // Do not refuse a font already proven usable in this session.
            if self.shelf.is_loaded(file)
                || self.tables.iter().any(|tables| tables.drawn.file == file)
            {
                return None;
            }
            refused.push(file);
        }
        let places: [u8; 4] = saved.bytes(4)?.try_into().ok()?;
        let mut distinct = Vec::new();
        while !saved.0.is_empty() {
            let want = *layout.wants().first()?;
            distinct.push(Tables::restore(layout.family, want, &mut saved)?);
        }
        let mut found = Vec::new();
        for (want, at) in layout.wants().into_iter().zip(places) {
            let tables: &Tables = distinct.get(usize::from(at))?;
            let (_, drawn) = target.closest_without(&self.shelf, &refused, want)?;
            if drawn != tables.drawn {
                return None;
            }
            found.push(Tables {
                want,
                ..tables.clone()
            });
        }
        for file in refused {
            self.shelf.refuse(file);
        }
        found.into_iter().for_each(|tables| self.keep(tables));
        Some(())
    }

    /// Saves the letters drawn since the last time, for the next wake. Call it
    /// before memory is lost, outside a wireless session.
    pub fn save_letters(&mut self, card: &mut impl Card) {
        (self.watch)(true);
        self.write_letters(card);
        (self.watch)(false);
    }

    #[inline(never)]
    fn write_letters(&mut self, card: &mut impl Card) {
        let Some(layout) = self.layout else {
            return;
        };
        let Some(family) = self.family(layout.family) else {
            return;
        };
        let (px, styles) = self.drawn_styles(family, layout);
        if !styles
            .iter()
            .any(|style| self.shelf.has_unsaved(*style, px, layout.copy()))
        {
            return;
        }
        let mut body = Vec::new();
        for style in &styles {
            body.extend_from_slice(&style.file.to_le_bytes());
            body.extend_from_slice(&style.weight.to_le_bytes());
            let at = body.len();
            body.extend_from_slice(&[0; 4]);
            self.shelf.save(*style, px, &mut body);
            let length = (body.len() - at - 4) as u32;
            body[at..at + 4].copy_from_slice(&length.to_le_bytes());
        }
        if !saved_fonts::save(card, self.key(layout), Kind::Letters, &body, None) {
            slog!("font: letters not saved");
            return;
        }
        for style in styles {
            self.shelf.mark_saved(style, px, layout.copy());
        }
    }

    fn restore_letters(
        &mut self,
        layout: Layout,
        px: u8,
        styles: &[Style],
        saved: &[u8],
    ) -> Option<()> {
        let mut saved = Fields(saved);
        while !saved.0.is_empty() {
            let style = Style {
                file: saved.u64()?,
                weight: saved.u16()?,
            };
            let length = usize::try_from(saved.u32()?).ok()?;
            let letters = saved.bytes(length)?;
            // A file that turned out not to be a font can have changed this.
            if styles.contains(&style) && !self.shelf.restore(style, px, layout.copy(), letters) {
                return None;
            }
        }
        Some(())
    }

    /// The size and the styles that a layout's four are drawn in, each once.
    fn drawn_styles(&self, family: usize, layout: Layout) -> (u8, Vec<Style>) {
        let mut styles = Vec::new();
        for want in layout.wants() {
            if let Some((_, drawn)) = self.stand_in(family, want) {
                if !styles.contains(&drawn) {
                    styles.push(drawn);
                }
            }
        }
        let px = layout.wants().first().map_or(0, |want| want.px());
        (px, styles)
    }

    /// The tables of a style, or of another style drawn the same.
    fn held_tables(&self, family: usize, want: Want) -> Option<&Tables> {
        let identity = self.families.get(family)?.identity;
        let (_, drawn) = self.stand_in(family, want)?;
        self.tables
            .iter()
            .find(|held| (held.family, held.want.size, held.drawn) == (identity, want.size, drawn))
    }

    fn stand_in(&self, family: usize, want: Want) -> Option<(&FontOnCard, Style)> {
        self.families.get(family)?.closest(&self.shelf, want)
    }

    fn tables_for(
        &mut self,
        card: &mut impl Card,
        family: usize,
        want: Want,
    ) -> Result<Tables, Refused> {
        loop {
            match self.measure_style(card, family, want) {
                // The shelf knows the file now, so another one is next.
                Err(Refused::Unusable) if self.stand_in(family, want).is_some() => {}
                tables => return tables,
            }
        }
    }

    fn measure_style(
        &mut self,
        card: &mut impl Card,
        family: usize,
        want: Want,
    ) -> Result<Tables, Refused> {
        // A style the family lacks is often one that is measured already.
        if let Some(held) = self.held_tables(family, want) {
            return Ok(Tables {
                want,
                ..held.clone()
            });
        }
        let family = self.families.get(family).ok_or(Refused::Unusable)?;
        let (font, drawn) = family.closest(&self.shelf, want).ok_or(Refused::Unusable)?;
        let mut source = OneFile {
            card,
            folder: family.folder,
            font,
            go_on: &mut || true,
        };
        let text = font_pack_codepoints()
            .map(|codepoint| char::from_u32(u32::from(codepoint)).unwrap_or('?'));
        let measures = self.shelf.measure(drawn, want.px(), text, &mut source)?;
        Ok(Tables::new(family.identity, want, drawn, &measures))
    }

    /// Makes the letters of `text` ready to draw. Needs 24 KB of stack, so call
    /// it before a page is drawn and not from within the drawing. The card is
    /// not touched unless a file has to be loaded. `go_on` is asked before each
    /// letter.
    #[inline(never)]
    pub fn prepare(
        &mut self,
        card: &mut impl Card,
        family: usize,
        want: Want,
        text: impl Iterator<Item = char>,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<(), Refused> {
        (self.watch)(true);
        let drawn = self.draw_letters(card, family, want, text, go_on);
        (self.watch)(false);
        drawn
    }

    fn draw_letters(
        &mut self,
        card: &mut impl Card,
        family: usize,
        want: Want,
        text: impl Iterator<Item = char>,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<(), Refused> {
        let family = self.families.get(family).ok_or(Refused::Unusable)?;
        let (font, style) = family.closest(&self.shelf, want).ok_or(Refused::Unusable)?;
        let mut source = OneFile {
            card,
            folder: family.folder,
            font,
            go_on,
        };
        let was_loaded = self.shelf.is_loaded(style.file);
        let drawn = self.shelf.prepare(style, want.px(), text, &mut source);
        if !was_loaded && self.shelf.is_loaded(style.file) {
            // Letters that were passed over for want of the file can be drawn.
            self.drawn_ahead = 0;
        }
        drawn
    }

    /// Whether [`Self::draw_ahead`] has work to do.
    pub fn letters_owed(&self) -> bool {
        self.layout.is_some() && self.drawn_ahead < STYLES.len()
    }

    /// Draws the letters most pages use, before a page needs them, until
    /// `go_on` says no. Styles whose file is not loaded are passed over, since
    /// loading one takes most of a second. Needs as much stack as
    /// [`Self::prepare`].
    #[inline(never)]
    pub fn draw_ahead(&mut self, go_on: &mut dyn FnMut() -> bool) {
        let Some(layout) = self.layout else {
            return;
        };
        let family = self.family(layout.family);
        (self.watch)(true);
        while let Some(want) = layout.wants().get(self.drawn_ahead).copied() {
            let style = family.and_then(|family| self.stand_in(family, want));
            if let Some((_, style)) = style {
                let text = (' '..='~').chain(PUNCTUATION);
                let drawn = self.shelf.prepare_ahead(style, want.px(), text, go_on);
                if drawn == Err(Refused::Stopped) {
                    break;
                }
            }
            self.drawn_ahead += 1;
        }
        (self.watch)(false);
    }

    /// Whether the font is known to lack a letter.
    fn lacks(&self, family: usize, want: Want, ch: char) -> bool {
        self.stand_in(family, want)
            .is_some_and(|(_, style)| self.shelf.lacks(style, want.px(), ch))
    }

    /// A letter that is ready. `None` when the font lacks it, or when it is not
    /// drawn yet.
    pub fn letter(&self, family: usize, want: Want, ch: char) -> Option<GrayGlyph<'_>> {
        let (_, style) = self.stand_in(family, want)?;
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

/// Answers as an open pack file would.
struct TableReader<'a> {
    tables: &'a [Tables],
    identity: u64,
}

impl TableReader<'_> {
    /// The tables `offset` is in, and how far in.
    fn at(&self, offset: u32) -> Option<(&Tables, usize)> {
        let start = offset - offset % TABLE_BYTES;
        let tables = self
            .tables
            .iter()
            .find(|tables| tables.family == self.identity && tables.want.table_offset() == start)?;
        Some((tables, (offset - start) as usize))
    }
}

impl PackReader for TableReader<'_> {
    fn read_records(&mut self, offset: u32, records: &mut [MetricRecord]) -> Option<()> {
        let (tables, at) = self.at(offset)?;
        let held = tables.widths.get(at / FONT_PACK_METRIC_BYTES..)?;
        records.copy_from_slice(held.get(..records.len())?);
        Some(())
    }

    fn read_bytes(&mut self, offset: u32, bytes: &mut [u8]) -> Option<()> {
        let (tables, at) = self.at(offset)?;
        let held = tables.kerning.get(at.checked_sub(KERNING_AT as usize)?..)?;
        bytes.copy_from_slice(held.get(..bytes.len())?);
        Some(())
    }
}

/// The family text is set in, for a page or a sample.
pub(crate) struct LayoutFace<'a> {
    fonts: &'a OutlineFonts,
    family: usize,
}

/// `None` when the layout is set in anything else.
pub(crate) fn layout_face<'a>(
    fonts: Option<&'a OutlineFonts>,
    source: &ReaderStore,
) -> Option<LayoutFace<'a>> {
    face_in(fonts, source, source.type_settings())
}

/// [`layout_face`] for settings the book need not be laid out in.
pub(crate) fn face_in<'a>(
    fonts: Option<&'a OutlineFonts>,
    source: &ReaderStore,
    settings: TypeSettings,
) -> Option<LayoutFace<'a>> {
    if settings.family != FontFamily::Custom {
        return None;
    }
    let fonts = fonts?;
    let family = fonts.family(source.font_pack_identity(settings.pack))?;
    Some(LayoutFace { fonts, family })
}

impl LayoutFace<'_> {
    /// The record of a style that [`prepare_sample`] has measured.
    pub(crate) fn sample_face(&self, settings: TypeSettings) -> Option<FontPackFaceRecord> {
        let key = (
            self.fonts.families[self.family].identity,
            Want::of_sample(settings),
        );
        let mut tables = self.fonts.tables.iter();
        let tables = tables.find(|tables| (tables.family, tables.want) == key)?;
        Some(tables.face())
    }

    fn tables(&self) -> TableReader<'_> {
        TableReader {
            tables: &self.fonts.tables,
            identity: self.fonts.families[self.family].identity,
        }
    }
}

impl PackSource for LayoutFace<'_> {
    fn with_reader(&self, read: &mut dyn FnMut(&mut dyn PackReader)) -> bool {
        read(&mut self.tables());
        true
    }
}

impl FaceFile for LayoutFace<'_> {
    const LINES_MAY_TOUCH: bool = true;

    fn key(&self, size: FontSize, weight: FontWeight, style: FontStyle) -> (u8, u8) {
        let want = Want {
            size,
            weight,
            style,
        };
        want.face_key()
    }

    fn reader<'a>(
        &'a self,
        _: &'a mut dyn FnMut() -> bool,
        _: &'a mut bool,
    ) -> impl PackReader + 'a {
        self.tables()
    }

    fn letter(&self, face: FontPackFaceRecord, ch: char) -> Option<GrayGlyph<'_>> {
        let want = Want::of_face(face)?;
        let ch = drawn_character(ch);
        let letter = self.fonts.letter(self.family, want, ch);
        // A letter that is not drawn yet fails the page instead.
        let lacks = || self.fonts.lacks(self.family, want, ch);
        letter.or_else(|| {
            let stand_in = lacks().then_some('?')?;
            self.fonts.letter(self.family, want, stand_in)
        })
    }

    fn read_bitmap(
        &self,
        _: u32,
        _: &mut [u8],
        _: &mut dyn FnMut() -> bool,
        _: &mut bool,
    ) -> Option<()> {
        None
    }
}

/// The character drawn for `ch`. Lines are measured for those a pack can hold,
/// whatever else the font has.
fn drawn_character(ch: char) -> char {
    let codepoint = u16::try_from(u32::from(ch)).ok();
    let held = codepoint.and_then(font_pack_codepoint_index);
    held.map_or('?', |_| ch)
}

/// Measures the family the layout is set in, so its lines can be broken. False
/// when the layout is set in anything else. When a family cannot be measured,
/// the reader falls back to a built-in face as it does for a pack.
pub(crate) fn load_layout_family(
    card: &mut impl Card,
    library: &mut ReaderStore,
    cache: &mut MetricCache,
) -> bool {
    let settings = library.type_settings();
    let identity = library.font_pack_identity(settings.pack);
    let Some(fonts) = cache.outline_fonts() else {
        return false;
    };
    let family = fonts.family(identity);
    let Some(family) = family.filter(|_| settings.family == FontFamily::Custom) else {
        return false;
    };
    match fonts.measure(card, family, settings.size, settings.weight) {
        Ok(faces) => library.set_font_pack_faces(identity, &faces),
        Err(refused) => {
            slog!("font: family {} cannot be measured: {:?}", family, refused);
            // The faces in hand may be this family's at another size.
            library.set_font_pack_faces(0, &[]);
        }
    }
    true
}

/// Makes a sample of `settings` ready, when they are for a family. Call it as
/// [`prepare_page`].
#[inline(never)]
pub(crate) fn prepare_sample(
    card: &mut impl Card,
    source: &ReaderStore,
    cache: &mut MetricCache,
    settings: TypeSettings,
    text: &str,
) {
    let Some(fonts) = cache.outline_fonts() else {
        return;
    };
    let Some(LayoutFace { family, .. }) = face_in(Some(fonts), source, settings) else {
        return;
    };
    let want = Want::of_sample(settings);
    if let Err(refused) = fonts.prepare_sample(card, family, want, text) {
        slog!("font: sample cannot be drawn: {:?}", refused);
    }
}

/// Makes the letters of a reading page ready, when the layout is set in a
/// family. Call it before the page is drawn, from high on the stack.
#[inline(never)]
pub fn prepare_page(
    card: &mut impl Card,
    source: &ReaderStore,
    cache: &mut MetricCache,
    page: proto::cache::PageRecord,
) {
    let Some(fonts) = cache.outline_fonts() else {
        return;
    };
    let Some(LayoutFace { family, .. }) = layout_face(Some(fonts), source) else {
        return;
    };
    let mut letters = [(); 4].map(|()| BTreeSet::new());
    // Running out of memory here is a crash too.
    (fonts.watch)(true);
    ui::reading::for_each_drawable_block(source, page, |block| {
        if block.image.is_some() {
            return true;
        }
        if block.record.has_inline_images() {
            let mut style = block.style;
            for piece in inline_pieces(block.text) {
                let InlinePiece::Text(run) = piece else {
                    continue;
                };
                let mut chars = run.chars();
                while let Some(ch) = chars.next() {
                    if ch == STYLE_MARKER {
                        if let Some(code) = chars.next() {
                            style = style_from_marker_code(code).unwrap_or(style);
                        }
                        continue;
                    }
                    letters[style as usize].insert(drawn_character(ch));
                }
            }
            return true;
        }
        for (style, ch) in StyledChars::new(block.text, block.style) {
            letters[style as usize].insert(drawn_character(ch));
        }
        true
    });
    for text in letters.iter_mut().filter(|text| !text.is_empty()) {
        // It stands in for what the font lacks.
        text.insert('?');
    }
    (fonts.watch)(false);
    let settings = source.type_settings();
    for style in STYLES {
        let text = core::mem::take(&mut letters[style as usize]);
        if text.is_empty() {
            continue;
        }
        let want = Want {
            size: settings.size,
            weight: settings.weight,
            style,
        };
        let drawn = fonts.prepare(card, family, want, text.into_iter(), &mut || true);
        if let Err(refused) = drawn {
            slog!("font: letters cannot be drawn: {:?}", refused);
        }
    }
    // A page in the sample's own style has taken it by now.
    fonts.shelf.drop_sample();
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
                        identity: 0,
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
                files.push((entry.name, entry.size, copy_of(entry)));
            }
            if files.len() == MAX_FILES_IN_FAMILY {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        })
        .map_err(|_| CardFault)?;

    let mut found = Vec::new();
    for (file, size, copy) in files {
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
            found.push(FontOnCard {
                file,
                size,
                copy,
                header,
            });
        }
    }
    Ok(found)
}

/// Stands for one copy of a file.
fn copy_of(entry: &DirEntry) -> u64 {
    let dates = [entry.ctime, entry.mtime].map(|at| {
        let day = [
            at.year_since_1970,
            at.zero_indexed_month,
            at.zero_indexed_day,
        ];
        let time = [at.hours, at.minutes, at.seconds];
        day.into_iter().chain(time)
    });
    let dates = dates.into_iter().flatten();
    dates.fold(mix(entry.cluster.value().into()), |copy, part| {
        mix(copy ^ u64::from(part))
    })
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
    go_on: &'a mut dyn FnMut() -> bool,
}

impl<C: Card> Files for OneFile<'_, C> {
    fn size(&mut self, _: u64) -> Option<usize> {
        usize::try_from(self.font.size).ok()
    }

    #[inline(never)]
    fn read(&mut self, _: u64, take: &mut dyn FnMut(&[u8])) -> bool {
        let Self {
            card, folder, font, ..
        } = self;
        let mut piece = [0; PIECE_BYTES];
        let read = card.with_root(|root| {
            let fonts = fonts_folder(root).ok()??;
            let folder = fonts.open_dir(*folder).ok()?;
            let file = folder.open_file_in_dir(font.file, Mode::ReadOnly).ok()?;
            loop {
                match file.read(&mut piece).ok()? {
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
