use crate::fb::Framebuffer;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontStyle {
    Regular,
    Italic,
    Bold,
    BoldItalic,
}

/// Escape character that introduces an inline style change in cached reader
/// text. The byte after it is a [`style_marker_code`] digit.
pub const STYLE_MARKER: char = '\u{1b}';

/// Encode a style as the single marker digit stored after [`STYLE_MARKER`]
/// in cached text. Firmware rendering and host preview share this format.
pub fn style_marker_code(style: FontStyle) -> char {
    match style {
        FontStyle::Regular => '0',
        FontStyle::Italic => '1',
        FontStyle::Bold => '2',
        FontStyle::BoldItalic => '3',
    }
}

/// Decode a [`style_marker_code`] digit back into a style.
pub fn style_from_marker_code(code: char) -> Option<FontStyle> {
    match code {
        '0' => Some(FontStyle::Regular),
        '1' => Some(FontStyle::Italic),
        '2' => Some(FontStyle::Bold),
        '3' => Some(FontStyle::BoldItalic),
        _ => None,
    }
}

/// Cursor over cached styled text: yields every character paired with the
/// style in effect for it, consuming [`STYLE_MARKER`] escapes on the way.
/// A marker at the very end, with no code digit behind it, is dropped.
#[derive(Clone, Debug)]
pub struct StyledChars<'a> {
    chars: core::str::Chars<'a>,
    style: FontStyle,
    marker: bool,
}

impl<'a> StyledChars<'a> {
    pub fn new(text: &'a str, default_style: FontStyle) -> Self {
        Self {
            chars: text.chars(),
            style: default_style,
            marker: false,
        }
    }

    /// Whether a marker stood before the character last yielded, asked once.
    /// Every marker ends a kerning pair, one that names the running style or
    /// no style at all included, so the style alone cannot tell a measurer
    /// when to forget the glyph before.
    pub fn took_marker(&mut self) -> bool {
        core::mem::take(&mut self.marker)
    }
}

impl Iterator for StyledChars<'_> {
    type Item = (FontStyle, char);

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(ch) = self.chars.next() {
            if ch != STYLE_MARKER {
                return Some((self.style, ch));
            }
            if let Some(code) = self.chars.next() {
                self.style = style_from_marker_code(code).unwrap_or(self.style);
                self.marker = true;
            }
        }
        None
    }
}

/// Per-glyph bitmap location and layout. Field widths match the SD
/// font-pack metric record (`proto::font_pack::FONT_PACK_METRIC_BYTES`):
/// 12 bytes instead of the padded 16 that `usize` offsets cost, which
/// saves ~195 KB of flash across the ~50k built-in glyph entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphMetric {
    pub offset: u32,
    pub len: u16,
    pub width: u8,
    pub height: u8,
    pub x_offset: i8,
    pub y_offset: i8,
    /// Horizontal advance in 12.4 fixed-point pixels.
    pub advance_fp: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KerningEntry {
    pub left: u16,
    pub right: u16,
    /// Kerning adjustment in 12.4 fixed-point pixels.
    pub adjust_fp: i16,
}

pub struct BitmapFont {
    pub codepoints: &'static [u16],
    pub line_height: u8,
    pub baseline: u8,
    pub metrics: &'static [GlyphMetric],
    pub bitmap: &'static [u8],
    pub kerning: &'static [KerningEntry],
}

impl BitmapFont {
    pub(crate) fn index_of(&self, codepoint: u16) -> Option<usize> {
        if (32..=126).contains(&codepoint) {
            let direct = (codepoint - 32) as usize;
            if self.codepoints.get(direct) == Some(&codepoint) {
                return Some(direct);
            }
        }
        let index = self.codepoints.binary_search(&codepoint).ok()?;
        // A custom pack compiled into the firmware can have an empty slot.
        if superscript_digit_value(codepoint).is_some() && self.metrics.get(index)?.len == 0 {
            return None;
        }
        Some(index)
    }

    pub fn metric(&self, codepoint: u16) -> Option<GlyphMetric> {
        match self.index_of(codepoint) {
            Some(index) => self.metrics.get(index).copied(),
            None => self.raised_digit(codepoint).map(|(metric, _)| metric),
        }
    }

    pub fn glyph(&self, codepoint: u16) -> Option<(GlyphMetric, &'static [u8])> {
        let Some(index) = self.index_of(codepoint) else {
            return self.raised_digit(codepoint);
        };
        let metric = *self.metrics.get(index)?;
        let offset = metric.offset as usize;
        Some((metric, &self.bitmap[offset..offset + metric.len as usize]))
    }

    /// What stands in for a superscript digit this face has no glyph of.
    /// Measuring and drawing both look glyphs up here, so they agree.
    fn raised_digit(&self, codepoint: u16) -> Option<(GlyphMetric, &'static [u8])> {
        raised_digit(codepoint, self.baseline)
    }

    pub fn kerning_adjust_fp(&self, left: u16, right: u16) -> i16 {
        if self.kerning.is_empty() {
            return 0;
        }
        self.kerning
            .binary_search_by(|entry| (entry.left, entry.right).cmp(&(left, right)))
            .map(|index| self.kerning[index].adjust_fp)
            .unwrap_or(0)
    }
}

/// Reader body size behind the Type Size setting. UI furniture keeps the
/// fixed [`literata`] (Medium) set; only reading content scales.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl FontSize {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Small),
            1 => Some(Self::Medium),
            2 => Some(Self::Large),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineSpacing {
    Compact,
    #[default]
    Normal,
    Relaxed,
}

impl LineSpacing {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Compact),
            1 => Some(Self::Normal),
            2 => Some(Self::Relaxed),
            _ => None,
        }
    }
}

/// Reader body weight behind the Type Weight setting. `Heavy` renders regular
/// prose one step up (Literata SemiBold) for easier reading; bold emphasis
/// keeps the heavier Bold face so it stays distinct. UI furniture is
/// unaffected — only reading content changes weight.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontWeight {
    #[default]
    Normal,
    Heavy,
}

impl FontWeight {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Normal),
            1 => Some(Self::Heavy),
            _ => None,
        }
    }
}

/// Reader body typeface behind the Font setting. Literata is the shipped
/// default; Merriweather is the open second face. UI furniture stays
/// Literata — only reading content changes family.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontFamily {
    #[default]
    Literata,
    Merriweather,
    Custom,
}

impl FontFamily {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Literata),
            1 => Some(Self::Merriweather),
            2 => Some(Self::Custom),
            _ => None,
        }
    }
}

/// How body paragraphs set their lines, behind the Alignment setting.
/// Justified fills each line to the measure and hyphenates to keep the
/// gaps even; Left keeps words whole and spacing natural, leaving a ragged
/// right edge. Only text the book sets justified (the body default) follows
/// it; centred and left-set text keep the book's alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Alignment {
    #[default]
    Justified,
    Left,
}

impl Alignment {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Justified),
            1 => Some(Self::Left),
            _ => None,
        }
    }
}

/// The reading page's side margins, behind the Margins setting. `Narrow`
/// is an 8-pixel inset and the default. `Book` and `Wide` move both text
/// edges in for a shorter line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Margins {
    #[default]
    Narrow,
    Book,
    Wide,
}

impl Margins {
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Narrow),
            1 => Some(Self::Book),
            2 => Some(Self::Wide),
            _ => None,
        }
    }
}

/// The reader type settings that change page layout. Carried from the app
/// reducer through storage commands into the cache build, so pagination,
/// cached sections, and drawing always agree on one set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TypeSettings {
    pub size: FontSize,
    pub spacing: LineSpacing,
    pub weight: FontWeight,
    pub family: FontFamily,
    pub alignment: Alignment,
    pub suppress_images: bool,
    pub margins: Margins,
    /// Which SD font pack `FontFamily::Custom` names, as its place in the
    /// card's pack list. Zero under the built-in families.
    pub pack: u8,
}

/// The most SD font packs a card's list holds.
pub const MAX_FONT_PACKS: u8 = 8;

/// A pack place no list has. A layout kept to go back to names it once a
/// rescan gave its place to another pack, so going back finds no pack rather
/// than the wrong one.
pub const LOST_FONT_PACK: u8 = MAX_FONT_PACKS;

impl TypeSettings {
    pub const DEFAULT: Self = Self {
        size: FontSize::Medium,
        spacing: LineSpacing::Normal,
        weight: FontWeight::Normal,
        family: FontFamily::Literata,
        alignment: Alignment::Justified,
        suppress_images: false,
        margins: Margins::Narrow,
        pack: 0,
    };

    /// The typeface as one byte: the family, with the pack's place added
    /// under `Custom`. Read back by [`typeface_from_u8`].
    pub const fn typeface(self) -> u8 {
        typeface_to_u8(self.family, self.pack)
    }
}

/// See [`TypeSettings::typeface`].
pub const fn typeface_to_u8(family: FontFamily, pack: u8) -> u8 {
    match family {
        FontFamily::Custom => (FontFamily::Custom as u8).saturating_add(pack),
        family => family as u8,
    }
}

/// The family and pack a typeface byte names, or `None` past the last pack.
pub fn typeface_from_u8(typeface: u8) -> Option<(FontFamily, u8)> {
    match typeface.checked_sub(FontFamily::Custom as u8) {
        Some(pack) if pack < MAX_FONT_PACKS => Some((FontFamily::Custom, pack)),
        Some(_) => None,
        None => FontFamily::from_u8(typeface).map(|family| (family, 0)),
    }
}

pub fn literata(style: FontStyle) -> &'static BitmapFont {
    match style {
        FontStyle::Regular => &crate::literata_generated::LITERATA_REGULAR,
        FontStyle::Italic => &crate::literata_generated::LITERATA_ITALIC,
        FontStyle::Bold => &crate::literata_generated::LITERATA_BOLD,
        FontStyle::BoldItalic => &crate::literata_generated::LITERATA_BOLD_ITALIC,
    }
}

/// The reading body face at a user-selected size: 19px, 22px, or 26px.
pub fn literata_sized(size: FontSize, style: FontStyle) -> &'static BitmapFont {
    use crate::literata_sizes_generated as sizes;
    match (size, style) {
        (FontSize::Medium, _) => literata(style),
        (FontSize::Small, FontStyle::Regular) => &sizes::LITERATA_19_REGULAR,
        (FontSize::Small, FontStyle::Italic) => &sizes::LITERATA_19_ITALIC,
        (FontSize::Small, FontStyle::Bold) => &sizes::LITERATA_19_BOLD,
        (FontSize::Small, FontStyle::BoldItalic) => &sizes::LITERATA_19_BOLD_ITALIC,
        (FontSize::Large, FontStyle::Regular) => &sizes::LITERATA_26_REGULAR,
        (FontSize::Large, FontStyle::Italic) => &sizes::LITERATA_26_ITALIC,
        (FontSize::Large, FontStyle::Bold) => &sizes::LITERATA_26_BOLD,
        (FontSize::Large, FontStyle::BoldItalic) => &sizes::LITERATA_26_BOLD_ITALIC,
    }
}

/// The reading body face for a size, weight, and style run. `Heavy` renders
/// regular and italic prose in SemiBold; bold emphasis keeps the Bold face so
/// it stays a step heavier than the surrounding heavier body.
pub fn literata_weighted(
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> &'static BitmapFont {
    match weight {
        FontWeight::Normal => literata_sized(size, style),
        FontWeight::Heavy => match style {
            FontStyle::Regular => semibold_sized(size, false),
            FontStyle::Italic => semibold_sized(size, true),
            FontStyle::Bold => literata_sized(size, FontStyle::Bold),
            FontStyle::BoldItalic => literata_sized(size, FontStyle::BoldItalic),
        },
    }
}

/// The Merriweather reading face at a user-selected size: 19px, 22px, or 26px.
pub fn merriweather_sized(size: FontSize, style: FontStyle) -> &'static BitmapFont {
    use crate::merriweather_generated as mw;
    match (size, style) {
        (FontSize::Small, FontStyle::Regular) => &mw::MERRIWEATHER_19_REGULAR,
        (FontSize::Small, FontStyle::Italic) => &mw::MERRIWEATHER_19_ITALIC,
        (FontSize::Small, FontStyle::Bold) => &mw::MERRIWEATHER_19_BOLD,
        (FontSize::Small, FontStyle::BoldItalic) => &mw::MERRIWEATHER_19_BOLD_ITALIC,
        (FontSize::Medium, FontStyle::Regular) => &mw::MERRIWEATHER_22_REGULAR,
        (FontSize::Medium, FontStyle::Italic) => &mw::MERRIWEATHER_22_ITALIC,
        (FontSize::Medium, FontStyle::Bold) => &mw::MERRIWEATHER_22_BOLD,
        (FontSize::Medium, FontStyle::BoldItalic) => &mw::MERRIWEATHER_22_BOLD_ITALIC,
        (FontSize::Large, FontStyle::Regular) => &mw::MERRIWEATHER_26_REGULAR,
        (FontSize::Large, FontStyle::Italic) => &mw::MERRIWEATHER_26_ITALIC,
        (FontSize::Large, FontStyle::Bold) => &mw::MERRIWEATHER_26_BOLD,
        (FontSize::Large, FontStyle::BoldItalic) => &mw::MERRIWEATHER_26_BOLD_ITALIC,
    }
}

/// The reading body face for the full type settings and a style run. The
/// Merriweather set carries no SemiBold, so its `Heavy` promotes regular and
/// italic prose to the Bold face; bold emphasis then blends into the heavier
/// body, the same tradeoff the Literata path makes only at Bold rather than a
/// dedicated SemiBold.
pub fn family_weighted(
    family: FontFamily,
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> &'static BitmapFont {
    match family {
        FontFamily::Literata => literata_weighted(size, weight, style),
        FontFamily::Merriweather => match weight {
            FontWeight::Normal => merriweather_sized(size, style),
            FontWeight::Heavy => match style {
                FontStyle::Regular => merriweather_sized(size, FontStyle::Bold),
                FontStyle::Italic => merriweather_sized(size, FontStyle::BoldItalic),
                _ => merriweather_sized(size, style),
            },
        },
        FontFamily::Custom => custom_weighted(size, weight, style),
    }
}

pub fn builtin_custom_available() -> bool {
    cfg!(feature = "builtin-custom-font")
}

#[cfg(feature = "builtin-custom-font")]
pub fn builtin_custom_name() -> &'static str {
    crate::custom_generated::CUSTOM_FONT_NAME
}

#[cfg(not(feature = "builtin-custom-font"))]
pub fn builtin_custom_name() -> &'static str {
    ""
}

#[cfg(feature = "builtin-custom-font")]
pub fn builtin_custom_identity() -> u64 {
    crate::custom_generated::CUSTOM_FONT_IDENTITY
}

#[cfg(not(feature = "builtin-custom-font"))]
pub fn builtin_custom_identity() -> u64 {
    0
}

#[cfg(feature = "builtin-custom-font")]
pub fn custom_weighted(
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> &'static BitmapFont {
    use crate::custom_generated as custom;
    let style = match (weight, style) {
        (FontWeight::Normal, style) => style,
        (FontWeight::Heavy, FontStyle::Regular | FontStyle::Bold) => FontStyle::Bold,
        (FontWeight::Heavy, FontStyle::Italic | FontStyle::BoldItalic) => FontStyle::BoldItalic,
    };
    match (size, style) {
        (FontSize::Small, FontStyle::Regular) => &custom::CUSTOM_19_REGULAR,
        (FontSize::Small, FontStyle::Italic) => &custom::CUSTOM_19_ITALIC,
        (FontSize::Small, FontStyle::Bold) => &custom::CUSTOM_19_BOLD,
        (FontSize::Small, FontStyle::BoldItalic) => &custom::CUSTOM_19_BOLD_ITALIC,
        (FontSize::Medium, FontStyle::Regular) => &custom::CUSTOM_22_REGULAR,
        (FontSize::Medium, FontStyle::Italic) => &custom::CUSTOM_22_ITALIC,
        (FontSize::Medium, FontStyle::Bold) => &custom::CUSTOM_22_BOLD,
        (FontSize::Medium, FontStyle::BoldItalic) => &custom::CUSTOM_22_BOLD_ITALIC,
        (FontSize::Large, FontStyle::Regular) => &custom::CUSTOM_26_REGULAR,
        (FontSize::Large, FontStyle::Italic) => &custom::CUSTOM_26_ITALIC,
        (FontSize::Large, FontStyle::Bold) => &custom::CUSTOM_26_BOLD,
        (FontSize::Large, FontStyle::BoldItalic) => &custom::CUSTOM_26_BOLD_ITALIC,
    }
}

#[cfg(not(feature = "builtin-custom-font"))]
pub fn custom_weighted(
    size: FontSize,
    weight: FontWeight,
    style: FontStyle,
) -> &'static BitmapFont {
    // Runtime SD-backed custom fonts are handled by firmware-specific
    // providers. Host-only and non-reader paths keep a total selector.
    literata_weighted(size, weight, style)
}

/// The SemiBold body face at a reading size, upright or italic.
fn semibold_sized(size: FontSize, italic: bool) -> &'static BitmapFont {
    use crate::literata_semibold_generated as sb;
    match (size, italic) {
        (FontSize::Small, false) => &sb::LITERATA_19_SEMIBOLD,
        (FontSize::Small, true) => &sb::LITERATA_19_SEMIBOLD_ITALIC,
        (FontSize::Medium, false) => &sb::LITERATA_22_SEMIBOLD,
        (FontSize::Medium, true) => &sb::LITERATA_22_SEMIBOLD_ITALIC,
        (FontSize::Large, false) => &sb::LITERATA_26_SEMIBOLD,
        (FontSize::Large, true) => &sb::LITERATA_26_SEMIBOLD_ITALIC,
    }
}

/// The 16px apparatus set: folios, colophons, margin-key small caps.
pub fn literata_small(style: FontStyle) -> &'static BitmapFont {
    match style {
        FontStyle::Regular => &crate::literata_extra_generated::LITERATA_SMALL_REGULAR,
        FontStyle::Italic => &crate::literata_extra_generated::LITERATA_SMALL_ITALIC,
        FontStyle::Bold | FontStyle::BoldItalic => {
            &crate::literata_extra_generated::LITERATA_SMALL_BOLD
        }
    }
}

/// The digit a superscript digit stands for: U+2070, U+00B9, U+00B2, U+00B3
/// and U+2074 to U+2079.
pub fn superscript_digit_value(codepoint: u16) -> Option<u8> {
    match codepoint {
        0x2070 => Some(0),
        0x00B9 => Some(1),
        0x00B2 => Some(2),
        0x00B3 => Some(3),
        0x2074..=0x2079 => Some((codepoint - 0x2070) as u8),
        _ => None,
    }
}

/// Returns the apparatus face's plain digit for a superscript digit, raised
/// by a third of `baseline`, the baseline of the face it is set in. The
/// shipped faces and font packs carry only U+00B9, U+00B2 and U+00B3.
pub fn raised_digit(codepoint: u16, baseline: u8) -> Option<(GlyphMetric, &'static [u8])> {
    let digit = u16::from(b'0' + superscript_digit_value(codepoint)?);
    let small = literata_small(FontStyle::Regular);
    let mut metric = *small.metrics.get(small.index_of(digit)?)?;
    let bitmap = small
        .bitmap
        .get(metric.offset as usize..)?
        .get(..metric.len as usize)?;
    let lift = i8::try_from(baseline / 3).unwrap_or(i8::MAX);
    metric.y_offset = metric.y_offset.saturating_sub(lift);
    Some((metric, bitmap))
}

/// The 46px display set: the book title on home and the sleep plate.
pub fn literata_display() -> &'static BitmapFont {
    &crate::literata_extra_generated::LITERATA_DISPLAY_REGULAR
}

pub fn draw_text(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    text: &str,
    x: i16,
    baseline_y: i16,
    white: bool,
) -> i16 {
    let mut cursor_fp = (x as i32) << 4;
    let mut previous = None;
    for ch in text.chars() {
        draw_char_fp(
            fb,
            font,
            ch,
            &mut cursor_fp,
            &mut previous,
            baseline_y,
            white,
        );
    }
    fixed_round(cursor_fp)
}

/// Draw a glyph at a subpixel pen, retaining the advance and kerning pair
/// for callers that insert justification slack between glyphs.
#[inline]
pub fn draw_char_fp(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    ch: char,
    cursor_fp: &mut i32,
    previous: &mut Option<u16>,
    baseline_y: i16,
    white: bool,
) {
    let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
    let drawn = if font.glyph(codepoint).is_some() {
        codepoint
    } else {
        b'?' as u16
    };
    if let Some(left) = *previous {
        *cursor_fp += font.kerning_adjust_fp(left, drawn) as i32;
    }
    let x = fixed_round(*cursor_fp);
    let (advance_fp, drawn) = draw_glyph(fb, font, codepoint, x, baseline_y, white);
    *cursor_fp += advance_fp as i32;
    *previous = Some(drawn);
}

pub fn measure_text(font: &BitmapFont, text: &str) -> u16 {
    let fallback = font
        .glyph(b'?' as u16)
        .map(|(m, _)| m.advance_fp)
        .unwrap_or(8 << 4);
    let mut advance_fp = 0i32;
    let mut previous = None;
    for ch in text.chars() {
        let codepoint = if ch as u32 > u16::MAX as u32 {
            b'?' as u16
        } else {
            ch as u16
        };
        let (advance, measured) = if let Some((metric, _)) = font.glyph(codepoint) {
            (metric.advance_fp, codepoint)
        } else if let Some((metric, _)) = font.glyph(b'?' as u16) {
            (metric.advance_fp, b'?' as u16)
        } else {
            (fallback, b'?' as u16)
        };
        if let Some(left) = previous {
            advance_fp += font.kerning_adjust_fp(left, measured) as i32;
        }
        advance_fp += advance as i32;
        previous = Some(measured);
    }
    fixed_ceil(advance_fp).max(0) as u16
}

fn draw_glyph(
    fb: &mut Framebuffer,
    font: &BitmapFont,
    codepoint: u16,
    x: i16,
    baseline_y: i16,
    white: bool,
) -> (u16, u16) {
    let (drawn, metric, bitmap) = if let Some((metric, bitmap)) = font.glyph(codepoint) {
        (codepoint, metric, bitmap)
    } else if let Some((metric, bitmap)) = font.glyph(b'?' as u16) {
        (b'?' as u16, metric, bitmap)
    } else {
        return (8 << 4, b'?' as u16);
    };

    let glyph_x = x + metric.x_offset as i16;
    let glyph_y = baseline_y + metric.y_offset as i16;
    // Whole-glyph blit, not row by row: portrait rasterizes a glyph's
    // rows eight at a time, which it can only do with the block in hand.
    fb.blit_bitmap(
        glyph_x as i32,
        glyph_y as i32,
        bitmap,
        metric.width as usize,
        metric.height as usize,
        white,
    );

    (metric.advance_fp, drawn)
}

#[inline]
pub fn fixed_round(value_fp: i32) -> i16 {
    ((value_fp + 8) >> 4) as i16
}

#[inline]
pub fn fixed_ceil(value_fp: i32) -> i16 {
    ((value_fp + 15) >> 4) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The typeface byte is the family byte for the built-in families and
    /// for the first pack, which is what a card saved before packs were
    /// told apart holds.
    #[test]
    fn the_typeface_byte_names_a_family_and_a_pack() {
        assert_eq!(typeface_to_u8(FontFamily::Literata, 5), 0);
        assert_eq!(typeface_to_u8(FontFamily::Merriweather, 5), 1);
        assert_eq!(
            typeface_to_u8(FontFamily::Custom, 0),
            FontFamily::Custom as u8
        );
        for pack in 0..MAX_FONT_PACKS {
            let typeface = typeface_to_u8(FontFamily::Custom, pack);
            assert_eq!(typeface_from_u8(typeface), Some((FontFamily::Custom, pack)));
        }
        assert_eq!(typeface_from_u8(0), Some((FontFamily::Literata, 0)));
        assert_eq!(typeface_from_u8(1), Some((FontFamily::Merriweather, 0)));
        assert_eq!(typeface_from_u8(2 + MAX_FONT_PACKS), None);
        // A place no list has does not wrap round to a built-in family.
        assert_eq!(
            typeface_from_u8(typeface_to_u8(FontFamily::Custom, u8::MAX)),
            None
        );
    }

    /// Build the styled text the reader cache stores: a marker plus its
    /// code digit switches the style for everything that follows.
    fn styled(parts: &[(&str, FontStyle)]) -> String {
        let mut out = String::new();
        for (text, style) in parts {
            out.push(STYLE_MARKER);
            out.push(style_marker_code(*style));
            out.push_str(text);
        }
        out
    }

    #[test]
    fn styled_chars_carries_the_style_in_effect() {
        let text = styled(&[("ab", FontStyle::Regular), ("c", FontStyle::Italic)]);
        let seen: Vec<(FontStyle, char)> = StyledChars::new(&text, FontStyle::Bold).collect();

        assert_eq!(
            seen,
            [
                (FontStyle::Regular, 'a'),
                (FontStyle::Regular, 'b'),
                (FontStyle::Italic, 'c'),
            ]
        );
    }

    #[test]
    fn styled_chars_drops_a_dangling_marker() {
        let mut text = String::from("ab");
        text.push(STYLE_MARKER);
        let seen: Vec<(FontStyle, char)> = StyledChars::new(&text, FontStyle::Regular).collect();

        assert_eq!(seen, [(FontStyle::Regular, 'a'), (FontStyle::Regular, 'b')]);
    }

    static SYNTHETIC_CODEPOINTS: &[u16] = &[32, 33, 65, 8000];
    static SYNTHETIC_METRICS: &[GlyphMetric] = &[
        GlyphMetric {
            offset: 0,
            len: 1,
            width: 8,
            height: 8,
            x_offset: 0,
            y_offset: 0,
            advance_fp: 128,
        },
        GlyphMetric {
            offset: 1,
            len: 1,
            width: 8,
            height: 8,
            x_offset: 0,
            y_offset: 0,
            advance_fp: 128,
        },
        GlyphMetric {
            offset: 2,
            len: 2,
            width: 8,
            height: 8,
            x_offset: 0,
            y_offset: 0,
            advance_fp: 128,
        },
        GlyphMetric {
            offset: 4,
            len: 1,
            width: 8,
            height: 8,
            x_offset: 0,
            y_offset: 0,
            advance_fp: 128,
        },
    ];
    static SYNTHETIC_BITMAP: &[u8] = &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE];
    static SYNTHETIC_KERNING: &[KerningEntry] = &[KerningEntry {
        left: 65,
        right: 66,
        adjust_fp: -16,
    }];

    static SYNTHETIC_FONT: BitmapFont = BitmapFont {
        codepoints: SYNTHETIC_CODEPOINTS,
        line_height: 12,
        baseline: 10,
        metrics: SYNTHETIC_METRICS,
        bitmap: SYNTHETIC_BITMAP,
        kerning: SYNTHETIC_KERNING,
    };

    static DISPLACED_CODEPOINTS: &[u16] = &[33, 65];

    /// The body faces carry three superscript digits. The other seven take
    /// the apparatus face's digit, raised, and measure as they draw.
    #[test]
    fn a_superscript_digit_the_face_lacks_is_a_raised_digit() {
        let body = literata(FontStyle::Regular);
        let small = literata_small(FontStyle::Regular);
        for (codepoint, digit) in [
            (0x2070u16, b'0'),
            (0x2074, b'4'),
            (0x2075, b'5'),
            (0x2076, b'6'),
            (0x2077, b'7'),
            (0x2078, b'8'),
            (0x2079, b'9'),
        ] {
            assert!(
                body.codepoints.binary_search(&codepoint).is_err(),
                "U+{codepoint:04X} has its own glyph now: drop it from this list"
            );
            let (plain, plain_bitmap) = small.glyph(u16::from(digit)).expect("digit");
            let (raised, bitmap) = body.glyph(codepoint).expect("raised digit");
            assert_eq!(bitmap, plain_bitmap);
            assert_eq!(raised.advance_fp, plain.advance_fp);
            assert_eq!(
                i16::from(raised.y_offset),
                i16::from(plain.y_offset) - i16::from(body.baseline / 3)
            );
            assert_eq!(body.metric(codepoint), Some(raised));
        }
        // The three the face has are its own glyphs, not the fallback.
        for codepoint in [0x00B9u16, 0x00B2, 0x00B3] {
            let index = body
                .codepoints
                .binary_search(&codepoint)
                .expect("own glyph");
            assert_eq!(body.metric(codepoint), Some(body.metrics[index]));
        }
        assert!(body.glyph(0x2071).is_none(), "not a digit");

        let text = "x\u{b9}\u{2074}";
        let mut fb = Framebuffer::new();
        let mut cursor_fp = 10 << 4;
        let mut previous = None;
        let mut expected_fp = 10i32 << 4;
        let mut kern_prev = None;
        for ch in text.chars() {
            draw_char_fp(&mut fb, body, ch, &mut cursor_fp, &mut previous, 40, false);
            let cp = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
            if let Some(prev) = kern_prev {
                expected_fp += i32::from(body.kerning_adjust_fp(prev, cp));
            }
            expected_fp += i32::from(body.metric(cp).expect("metric").advance_fp);
            kern_prev = Some(cp);
        }
        assert_eq!(
            cursor_fp, expected_fp,
            "fixed-point drawing cursor matches fixed-point metric sum"
        );
        let missing_raised = body.glyph(0x2074).expect("raised 4");
        assert_ne!(missing_raised.1, body.glyph(u16::from(b'?')).expect("?").1);
    }

    #[test]
    fn bitmap_font_glyph_lookup_and_kerning() {
        let displaced_font = BitmapFont {
            codepoints: DISPLACED_CODEPOINTS,
            line_height: 12,
            baseline: 10,
            metrics: &SYNTHETIC_METRICS[1..3],
            bitmap: SYNTHETIC_BITMAP,
            kerning: &[],
        };

        // Direct ASCII hit (codepoint - 32 == index in codepoints)
        let (metric, slice) = SYNTHETIC_FONT
            .glyph(32)
            .expect("direct ASCII hit for space");
        assert_eq!(metric, SYNTHETIC_METRICS[0]);
        assert_eq!(slice, &[0xAA]);

        let (metric, slice) = SYNTHETIC_FONT
            .glyph(33)
            .expect("direct ASCII hit for exclam");
        assert_eq!(metric, SYNTHETIC_METRICS[1]);
        assert_eq!(slice, &[0xBB]);

        // Gapped ASCII fallback (codepoint 65 'A' where index calculation 65 - 32 = 33 is >= codepoints.len())
        let (metric, slice) = SYNTHETIC_FONT
            .glyph(65)
            .expect("gapped ASCII fallback for 'A'");
        assert_eq!(metric, SYNTHETIC_METRICS[2]);
        assert_eq!(slice, &[0xCC, 0xDD]);

        // Displaced ASCII fallback (codepoint 33 where 33 - 32 = 1, but codepoints[1] == 65 != 33)
        let (metric, slice) = displaced_font
            .glyph(33)
            .expect("displaced ASCII fallback for exclam");
        assert_eq!(metric, SYNTHETIC_METRICS[1]);
        assert_eq!(slice, &[0xBB]);

        // Missing ASCII character lookup returns None
        assert!(SYNTHETIC_FONT.glyph(34).is_none());

        // Non-ASCII lookup (codepoint 8000 outside 32..=126 range)
        let (metric, slice) = SYNTHETIC_FONT
            .glyph(8000)
            .expect("non-ASCII binary search lookup");
        assert_eq!(metric, SYNTHETIC_METRICS[3]);
        assert_eq!(slice, &[0xEE]);

        // Missing non-ASCII character returns None
        assert!(SYNTHETIC_FONT.glyph(9999).is_none());

        // Kerning lookup & empty kerning table
        assert_eq!(SYNTHETIC_FONT.kerning_adjust_fp(65, 66), -16);
        assert_eq!(SYNTHETIC_FONT.kerning_adjust_fp(65, 67), 0);
        assert_eq!(displaced_font.kerning_adjust_fp(65, 66), 0);
    }

    #[test]
    fn drawing_advances_exactly_as_far_as_measuring() {
        let mut fb = Framebuffer::new();
        let font = literata(FontStyle::Regular);
        let text = "A\u{1F600}B";
        let end_x = draw_text(&mut fb, font, text, 10, 30, false);
        assert_eq!(end_x - 10, measure_text(font, text) as i16);
    }
}
