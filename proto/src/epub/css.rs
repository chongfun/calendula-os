//! The rule table a book build fills from the book's stylesheets.
//!
//! A rule is the hash of a selector and a packed [`CssStyle`]. The table and
//! the buffers its parser needs sit in memory the caller lends, so a build
//! holds neither on its stack. Declarations go through the same tokenizer
//! and cascade as an inline `style` attribute.

use super::{
    attr_value, sheet_declarations, tag_local_name, CssMargin, CssWhiteSpace, StyleCascade,
    TextAlign, ZipError,
};

/// Maximum decoded bytes per linked stylesheet on device and in preview.
pub const MAX_STYLESHEET_BYTES: u32 = 256 * 1024;

/// What stylesheets and a `style` attribute say of one element, as far as
/// the reader follows it. Every property is unset until a rule sets it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CssStyle(u32);

const ALIGN: (u32, u32, u32) = (0, 0b111, 22);
const ITALIC: (u32, u32, u32) = (3, 0b11, 23);
const BOLD: (u32, u32, u32) = (5, 0b11, 24);
const DISPLAY: (u32, u32, u32) = (7, 0b11, 25);
const VISIBILITY: (u32, u32, u32) = (9, 0b11, 26);
const UNINDENTED: (u32, u32, u32) = (11, 0b11, 27);
const WHITE_SPACE: (u32, u32, u32) = (13, 0b111, 28);
const MARGIN_BEFORE: (u32, u32, u32) = (16, 0b111, 29);
const MARGIN_AFTER: (u32, u32, u32) = (19, 0b111, 30);
const FIELDS: [(u32, u32, u32); 9] = [
    ALIGN,
    ITALIC,
    BOLD,
    DISPLAY,
    VISIBILITY,
    UNINDENTED,
    WHITE_SPACE,
    MARGIN_BEFORE,
    MARGIN_AFTER,
];

impl CssStyle {
    const fn field(self, (shift, mask, _): (u32, u32, u32)) -> u32 {
        (self.0 >> shift) & mask
    }

    fn is_important(self, (_, _, imp): (u32, u32, u32)) -> bool {
        (self.0 >> imp) & 1 != 0
    }

    fn set_prop(&mut self, (shift, mask, imp): (u32, u32, u32), value: u32, important: bool) {
        self.0 = (self.0 & !(mask << shift) & !(1 << imp))
            | ((value & mask) << shift)
            | (u32::from(value != 0 && important) << imp);
    }

    /// A flag: 0 undeclared, 1 no, 2 yes, 3 reset to the inherited value.
    fn flag(self, field: (u32, u32, u32)) -> Option<bool> {
        match self.field(field) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    fn set_flag(&mut self, field: (u32, u32, u32), value: Option<(Option<bool>, bool)>) {
        if let Some((value, important)) = value {
            self.set_prop(
                field,
                value.map_or(3, |flag| 1 + u32::from(flag)),
                important,
            );
        }
    }

    /// This style with every property `over` sets taken from `over`, keeping
    /// an earlier `!important` declaration over a later normal one.
    #[must_use]
    pub fn overlay(mut self, over: CssStyle) -> CssStyle {
        for field in FIELDS {
            let value = over.field(field);
            if value != 0 {
                let important = over.is_important(field);
                if important || !self.is_important(field) {
                    self.set_prop(field, value, important);
                }
            }
        }
        self
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn align(self) -> Option<TextAlign> {
        match self.field(ALIGN) {
            1 => Some(TextAlign::Left),
            2 => Some(TextAlign::Center),
            3 => Some(TextAlign::Justify),
            4 => Some(TextAlign::Right),
            _ => None,
        }
    }

    pub fn italic(self) -> Option<bool> {
        self.flag(ITALIC)
    }

    pub fn bold(self) -> Option<bool> {
        self.flag(BOLD)
    }

    /// Whether `display` was marked `!important`.
    pub fn display_important(self) -> bool {
        self.is_important(DISPLAY)
    }

    /// Whether `visibility` was marked `!important`.
    pub fn visibility_important(self) -> bool {
        self.is_important(VISIBILITY)
    }

    /// Whether this rule has an `!important` `display` value that does not hide.
    pub fn has_important_display_show(self) -> bool {
        self.is_important(DISPLAY) && self.field(DISPLAY) != 0 && !self.display_none()
    }

    /// Whether this rule has an `!important` `visibility` value that does not hide.
    pub fn has_important_visibility_show(self) -> bool {
        self.is_important(VISIBILITY)
            && self.field(VISIBILITY) != 0
            && self.visibility() != Some(true)
    }

    /// Clears the resolved `display` declaration back to undeclared.
    pub fn clear_display(&mut self) {
        self.set_prop(DISPLAY, 0, false);
    }

    /// Clears the resolved `visibility` declaration back to undeclared.
    pub fn clear_visibility(&mut self) {
        self.set_prop(VISIBILITY, 0, false);
    }

    /// Whether `display` leaves the element out.
    pub fn display_none(self) -> bool {
        self.flag(DISPLAY) == Some(true)
    }

    /// Whether `visibility` leaves the element hidden (`Some(true)`), shown
    /// (`Some(false)`), or inherited (`None`).
    pub fn visibility(self) -> Option<bool> {
        self.flag(VISIBILITY)
    }

    /// Whether `display` or `visibility` leaves the element out.
    pub fn hides(self) -> bool {
        self.display_none() || self.visibility() == Some(true)
    }

    /// Whether `text-indent` leaves the paragraph's first line unindented.
    pub fn unindented(self) -> Option<bool> {
        self.flag(UNINDENTED)
    }

    pub fn white_space(self) -> Option<CssWhiteSpace> {
        match self.field(WHITE_SPACE) {
            1 => Some(CssWhiteSpace::Normal),
            2 => Some(CssWhiteSpace::Pre),
            3 => Some(CssWhiteSpace::PreLine),
            _ => None,
        }
    }

    /// The room the top margin leaves.
    pub fn margin_before(self) -> Option<CssMargin> {
        self.margin(MARGIN_BEFORE)
    }

    /// The room the bottom margin leaves.
    pub fn margin_after(self) -> Option<CssMargin> {
        self.margin(MARGIN_AFTER)
    }

    fn margin(self, field: (u32, u32, u32)) -> Option<CssMargin> {
        match self.field(field) {
            1 => Some(CssMargin::None),
            2 => Some(CssMargin::Paragraph),
            3 => Some(CssMargin::Scene),
            _ => None,
        }
    }

    fn set_margin(&mut self, field: (u32, u32, u32), margin: Option<(Option<CssMargin>, bool)>) {
        if let Some((margin, important)) = margin {
            let value = match margin {
                Some(CssMargin::None) => 1,
                Some(CssMargin::Paragraph) => 2,
                Some(CssMargin::Scene) => 3,
                None => 4,
            };
            self.set_prop(field, value, important);
        }
    }

    fn to_bytes(self) -> [u8; 4] {
        self.0.to_le_bytes()
    }

    fn from_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_le_bytes(bytes))
    }
}

/// The style one settled declaration block gives.
pub(super) fn cascade_style(cascade: &StyleCascade) -> CssStyle {
    let mut style = CssStyle::default();
    if let Some((align, important)) = cascade.align.settled() {
        let value = match align {
            Some(TextAlign::Left) => 1,
            Some(TextAlign::Center) => 2,
            Some(TextAlign::Justify) => 3,
            Some(TextAlign::Right) => 4,
            None => 5,
        };
        style.set_prop(ALIGN, value, important);
    }
    style.set_flag(ITALIC, cascade.italic.settled());
    style.set_flag(BOLD, cascade.bold.settled());
    style.set_flag(
        DISPLAY,
        cascade
            .display
            .settled()
            .map(|(hides, important)| (Some(hides), important)),
    );
    style.set_flag(VISIBILITY, cascade.visibility.settled());
    style.set_flag(UNINDENTED, cascade.unindented.settled());
    if let Some((space, important)) = cascade.white_space.settled() {
        let value = match space {
            Some(CssWhiteSpace::Normal) => 1,
            Some(CssWhiteSpace::Pre) => 2,
            Some(CssWhiteSpace::PreLine) => 3,
            None => 4,
        };
        style.set_prop(WHITE_SPACE, value, important);
    }
    style.set_margin(MARGIN_BEFORE, cascade.margin_before.settled());
    style.set_margin(MARGIN_AFTER, cascade.margin_after.settled());
    style
}

/// One rule: five bytes of selector hash, two bytes of source order, high
/// byte first so that rules sort as bytes, and four of style.
pub const CSS_RULE_BYTES: usize = 11;
const HASH_BYTES: usize = 5;
const ORDER_BYTES: usize = 2;
const STYLE_OFFSET: usize = HASH_BYTES + ORDER_BYTES;
const LINKED_SLOT_START: u16 = 1 << 12;
const MAX_SLOT_SEQ: u16 = 0x0FFF;

/// The longest selector kept. A longer one is not a tag and a class.
const SELECTOR_BYTES: usize = 64;
/// The selectors of one rule, as their hashes.
const PENDING_BYTES: usize = 24 * HASH_BYTES;
/// The longest declaration read. A longer one is dropped whole, and none
/// of the properties read here is that long.
const DECLARATION_BYTES: usize = 160;
/// The staged `href`s of one chapter's stylesheet links.
const LINK_BYTES: usize = 384;
/// The most stylesheets one chapter loads.
pub const MAX_STYLESHEET_LINKS: usize = 6;

/// What the parser's buffers take from the memory lent to [`CssRules`]. The
/// rest holds rules.
pub const CSS_WORK_BYTES: usize = SELECTOR_BYTES + PENDING_BYTES + DECLARATION_BYTES + LINK_BYTES;

const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[derive(Clone, Copy)]
struct Fnv(u64);

impl Fnv {
    const fn new() -> Self {
        Self(FNV_BASIS)
    }

    fn byte(self, byte: u8) -> Self {
        Self((self.0 ^ u64::from(byte)).wrapping_mul(FNV_PRIME))
    }

    fn bytes(self, bytes: &[u8]) -> Self {
        bytes.iter().fold(self, |hash, byte| hash.byte(*byte))
    }

    /// Selectors match without regard to ASCII case, as the reader's other
    /// class and tag tests do.
    fn lower(self, bytes: &[u8]) -> Self {
        bytes
            .iter()
            .fold(self, |hash, byte| hash.byte(byte.to_ascii_lowercase()))
    }

    /// Keep the selector kind in the key. For a qualified class the
    /// high byte also identifies candidate tags when class data is cut.
    fn selector(self, kind: SelectorKind) -> [u8; HASH_BYTES] {
        let folded = (self.0 ^ (self.0 >> 40)) & 0xFF_FFFF_FFFF;
        let bytes = folded.to_be_bytes();
        let scope = match kind {
            SelectorKind::Class => bytes[3] & 0x7f,
            SelectorKind::Tag => 0x80 | (bytes[3] & 0x3f),
            SelectorKind::Qualified(tag) => tag.qualified_scope(),
        };
        [scope, bytes[4], bytes[5], bytes[6], bytes[7]]
    }

    fn qualified_scope(self) -> u8 {
        0xc0 | (self.0 as u8 & 0x3f)
    }
}

enum SelectorKind {
    Class,
    Tag,
    Qualified(Fnv),
}

/// The hash of a selector this table matches: a tag, `.class` or
/// `tag.class`. `None` for anything else, a combinator or a pseudo-class
/// included, which would match more elements than it should if it were cut
/// down to its last part. Tag names fold ASCII case; class names match
/// case-sensitively.
fn selector_hash(selector: &[u8]) -> Option<[u8; HASH_BYTES]> {
    let selector = selector.trim_ascii();
    let name_byte =
        |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | 0x80..);
    let mut parts = selector.splitn(2, |byte| *byte == b'.');
    let tag = parts.next()?;
    let class = parts.next();
    let named = tag.iter().all(name_byte)
        && class.is_none_or(|class| !class.is_empty() && class.iter().all(name_byte));
    if !named || selector.is_empty() {
        return None;
    }
    let hash = Fnv::new().lower(tag);
    Some(match class {
        None => hash.selector(SelectorKind::Tag),
        Some(class) => {
            let kind = if tag.is_empty() {
                SelectorKind::Class
            } else {
                SelectorKind::Qualified(hash)
            };
            hash.byte(b'.').bytes(class).selector(kind)
        }
    })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SheetMode {
    /// Before a rule's `{`: its selectors, or an at-rule's prelude.
    #[default]
    Prelude,
    /// Inside a style rule's declarations.
    Block,
    /// Inside a block that is not read: an at-rule's.
    Skip,
    /// Nesting depth exceeded the counter; ignore the rest of this sheet.
    Overflow,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Lexical {
    #[default]
    Code,
    Comment,
    /// After url( and any whitespace, until a quote or an unquoted URL.
    UrlStart,
    /// An unquoted URL, including bad-URL remnants, up to unescaped ')'.
    Url,
    /// A string, and the quote that ends it.
    String(u8),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CssEscape {
    #[default]
    None,
    Start,
    Hex {
        digits: u8,
        value: u32,
    },
    /// Optional whitespace terminator after a six-digit hex escape.
    HexSpace,
    /// Trailing `\n` after a `\r` escape terminator (CRLF counts as one break).
    HexCr,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LexicalEscape {
    #[default]
    None,
    Backslash,
    Hex(u8),
    AfterCr,
}

/// Where the stylesheet parser stands between two chunks.
#[derive(Default)]
struct SheetState {
    mode: SheetMode,
    /// UTF-8 BOM prefix state at stylesheet start: 0 start, 1 after 0xEF,
    /// 2 after 0xEF 0xBB, 3 done.
    bom: u8,
    url_prefix: u8,
    lexical: Lexical,
    previous: u8,
    escaped: LexicalEscape,
    escape: CssEscape,
    at_rule: bool,
    /// Open `{` in a skipped block, or nested inside a declaration block.
    depth: u8,
    /// Stacked 2-bit delimiters (`1 = '('`, `2 = '['`, `3 = '{'`) inside
    /// component values such as `fn(...)` or `[...]`.
    val_delims: u32,
    val_delim_len: u8,
    selector_len: u8,
    selector_long: bool,
    pending_len: u8,
    declaration_len: u8,
    declaration_long: bool,
    cascade: StyleCascade,
}

/// What survives of a table between two chapters of one build step: enough
/// to pick it up again over the same memory with [`CssRules::resume`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CssTableState {
    linked: u16,
    linked_order: u16,
    source: u64,
}

/// A bounded table of style rules over lent memory, filled from a
/// chapter's linked stylesheets and its own `<style>` elements.
///
/// The linked rules are kept from chapter to chapter and marked with a hash
/// of the chapter directory and the links they came from. The block parser
/// names a chapter's links through [`CssRules::link`] and asks at `<body>`
/// whether the table is theirs. When it is not, the parse stops before any block, the caller
/// loads the stylesheets and parses the chapter again.
pub struct CssRules<'a> {
    buf: &'a mut [u8],
    /// Rules from linked stylesheets, sorted by (hash, order).
    linked: u16,
    /// Rules from the chapter's own `<style>` elements.
    own: u16,
    linked_order: u16,
    own_seq: u16,
    /// The hash of the directory and links the linked rules came from; 0 for none.
    source: u64,
    link_hash: u64,
    link_count: u8,
    links_len: u16,
    /// The linked rules are this chapter's.
    active: bool,
    wanted: bool,
    reload: bool,
    into_own: bool,
    just_loaded: bool,
    preserve_linked: bool,
    own_overflowed: bool,
    sheet: SheetState,
}

impl<'a> CssRules<'a> {
    /// An empty table over `buf`. With less than [`CSS_WORK_BYTES`] and one
    /// rule's room it holds nothing and matches nothing.
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self::resume(buf, CssTableState::default())
    }

    /// The table [`CssRules::state`] described, over the same memory with
    /// nothing written to it since.
    pub fn resume(buf: &'a mut [u8], state: CssTableState) -> Self {
        let mut rules = Self {
            buf,
            linked: 0,
            own: 0,
            linked_order: LINKED_SLOT_START,
            own_seq: 0,
            source: 0,
            link_hash: FNV_BASIS,
            link_count: 0,
            links_len: 0,
            active: false,
            wanted: false,
            reload: true,
            into_own: true,
            just_loaded: false,
            preserve_linked: false,
            own_overflowed: false,
            sheet: SheetState::default(),
        };
        if usize::from(state.linked) <= rules.capacity() {
            rules.linked = state.linked;
            rules.linked_order = state.linked_order;
            rules.source = state.source;
        }
        rules
    }

    pub fn state(&self) -> CssTableState {
        CssTableState {
            linked: self.linked,
            linked_order: self.linked_order,
            source: self.source,
        }
    }

    fn capacity(&self) -> usize {
        self.buf.len().saturating_sub(CSS_WORK_BYTES) / CSS_RULE_BYTES
    }

    /// Where the parser's buffers start.
    fn work(&self) -> usize {
        self.capacity() * CSS_RULE_BYTES
    }

    pub fn len(&self) -> usize {
        usize::from(self.linked) + usize::from(self.own)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Starts a chapter: its own rules and links are the last one's no
    /// longer. With `reload` off the parse never stops for stylesheets, for
    /// a caller that cannot load them or has just done so.
    pub fn begin_chapter(&mut self, reload: bool) {
        self.begin_chapter_at(reload, "");
    }

    /// Starts a chapter at its ZIP path. Relative links in different
    /// directories may name different stylesheets even with identical hrefs.
    pub fn begin_chapter_at(&mut self, reload: bool, chapter_path: &str) {
        self.reload = reload;
        self.own = 0;
        self.own_seq = 0;
        let directory = chapter_path.rsplit_once('/').map_or("", |(dir, _)| dir);
        self.link_hash = Fnv::new().bytes(directory.as_bytes()).byte(0xFF).0;
        self.link_count = 0;
        self.links_len = 0;
        self.active = false;
        self.wanted = false;
        self.into_own = true;
        self.preserve_linked = core::mem::take(&mut self.just_loaded) || !reload;
        self.own_overflowed = false;
        self.sheet = SheetState::default();
    }

    /// A stylesheet the chapter links, in document order.
    pub fn link(&mut self, href: &str) {
        if href.is_empty() {
            return;
        }
        self.link_hash = Fnv(self.link_hash).bytes(href.as_bytes()).byte(0xFF).0;
        let ordinal = self.link_count;
        self.link_count = self.link_count.saturating_add(1);
        let start = self.work() + SELECTOR_BYTES + PENDING_BYTES + DECLARATION_BYTES;
        let at = start + usize::from(self.links_len);
        let end = at + 2 + href.len();
        let (Ok(len), true) = (
            u8::try_from(href.len()),
            end <= start + LINK_BYTES && usize::from(ordinal) < MAX_STYLESHEET_LINKS,
        ) else {
            return;
        };
        let Some(slot) = self.buf.get_mut(at..end) else {
            return;
        };
        slot[0] = ordinal;
        slot[1] = len;
        slot[2..].copy_from_slice(href.as_bytes());
        self.links_len += 2 + u16::from(len);
    }

    /// The chapter's body starts, so every link has been named. `false`
    /// when the linked rules are another chapter's and the caller should
    /// load this one's and parse again, which it can only do while nothing
    /// has been pushed (`may_restart`). Otherwise the chapter goes on
    /// without linked rules.
    pub fn begin_body(&mut self, may_restart: bool) -> bool {
        if self.link_count == 0 && self.own_overflowed && self.linked > 0 && !self.preserve_linked {
            if may_restart && self.reload {
                // Reclaim inactive linked-rule storage only once `<head>` links
                // are known absent so leading `<style>` blocks do not discard
                // linked sheets shared with the previous chapter.
                self.linked = 0;
                self.linked_order = LINKED_SLOT_START;
                self.source = 0;
                self.own = 0;
                self.own_seq = 0;
                self.own_overflowed = false;
                self.active = false;
                self.wanted = true;
                return false;
            }
            self.active = false;
            self.wanted = false;
            return true;
        }
        self.active = self.link_count > 0 && self.source == self.link_hash;
        self.wanted = self.link_count > 0 && !self.active && may_restart && self.reload;
        !self.wanted
    }

    /// Whether the last parse stopped for this chapter's stylesheets.
    pub fn wants_stylesheets(&self) -> bool {
        self.wanted
    }

    /// The `index`th staged link of the chapter, as its `href` was written.
    pub fn linked_href(&self, index: usize) -> Option<&str> {
        let start = self.work() + SELECTOR_BYTES + PENDING_BYTES + DECLARATION_BYTES;
        let staged = self.buf.get(start..start + usize::from(self.links_len))?;
        let mut rest = staged;
        for _ in 0..index {
            let len = usize::from(*rest.get(1)?);
            rest = rest.get(2 + len..)?;
        }
        let len = usize::from(*rest.get(1)?);
        core::str::from_utf8(rest.get(2..2 + len)?).ok()
    }

    fn linked_slot(&self, index: usize) -> Option<u8> {
        let start = self.work() + SELECTOR_BYTES + PENDING_BYTES + DECLARATION_BYTES;
        let staged = self.buf.get(start..start + usize::from(self.links_len))?;
        let mut rest = staged;
        for _ in 0..index {
            let len = usize::from(*rest.get(1)?);
            rest = rest.get(2 + len..)?;
        }
        rest.first().copied()
    }

    /// Empties the table for the stylesheets the chapter links. Feed each
    /// with [`CssRules::feed`] and end it with [`CssRules::end_sheet`], then
    /// call [`CssRules::finish_load`].
    pub fn begin_load(&mut self) {
        self.linked = 0;
        self.own = 0;
        self.linked_order = LINKED_SLOT_START;
        self.own_seq = 0;
        self.source = 0;
        self.into_own = false;
        self.just_loaded = false;
        self.preserve_linked = false;
        self.own_overflowed = false;
        self.sheet = SheetState::default();
    }

    /// Sets the head-order slot for the `index`th linked stylesheet so missing
    /// earlier links still leave later ones in their head position relative to
    /// inline `<style>` elements.
    pub fn begin_linked_sheet(&mut self, index: usize) {
        let ordinal = self
            .linked_slot(index)
            .map(usize::from)
            .unwrap_or(index)
            .min(MAX_STYLESHEET_LINKS - 1);
        let slot = (ordinal * 2 + 1) as u16;
        self.linked_order = slot << 12;
    }

    /// Marks the linked rules as the ones the chapter's links name. A
    /// stylesheet that was missing or unreadable leaves them short, and
    /// they are still this chapter's: it is not looked for again.
    pub fn finish_load(&mut self) {
        self.source = if self.link_count > 0 {
            self.link_hash
        } else {
            0
        };
        self.into_own = true;
        self.just_loaded = true;
        self.own_overflowed = false;
        self.sheet = SheetState::default();
    }

    /// Load a linked sheet transactionally. A late decode error can follow
    /// complete rules, including replacements for earlier selectors. Save
    /// only the occupied rule bytes in the caller's spare decode window.
    pub fn read_linked_sheet(
        &mut self,
        size: u32,
        backup: &mut [u8],
        read: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<(), ZipError>) -> Result<(), ZipError>,
    ) -> Result<(), ZipError> {
        if size > MAX_STYLESHEET_BYTES {
            return Err(ZipError::OutputTooSmall);
        }
        let linked = self.linked;
        let linked_order = self.linked_order;
        let used = usize::from(linked) * CSS_RULE_BYTES;
        let saved = backup.get_mut(..used).ok_or(ZipError::OutputTooSmall)?;
        saved.copy_from_slice(&self.buf[..used]);
        let mut remaining = size as usize;
        let mut overrun = false;
        let result = read(&mut |chunk| {
            let Some(next) = remaining.checked_sub(chunk.len()) else {
                overrun = true;
                return Err(ZipError::OutputTooSmall);
            };
            remaining = next;
            self.feed(chunk);
            Ok(())
        })
        .and(if overrun {
            Err(ZipError::OutputTooSmall)
        } else if remaining == 0 {
            Ok(())
        } else {
            Err(ZipError::Inflate)
        });
        self.end_sheet();
        if result.is_err() {
            self.buf[..used].copy_from_slice(saved);
            self.linked = linked;
            self.linked_order = linked_order;
        }
        result
    }

    /// Ends a stylesheet. A rule it left open is dropped.
    pub fn end_sheet(&mut self) {
        self.sheet = SheetState::default();
        if !self.into_own {
            let next_slot = (((self.linked_order >> 12) | 1) + 2).min(13);
            self.linked_order = next_slot << 12;
        }
    }

    /// The next bytes of a stylesheet, cut anywhere.
    pub fn feed(&mut self, bytes: &[u8]) {
        if self.capacity() == 0 {
            return;
        }
        for &byte in bytes {
            self.sheet_byte(byte);
        }
    }

    fn overflow_sheet(&mut self) {
        self.sheet.mode = SheetMode::Overflow;
        self.sheet.url_prefix = 0;
        self.sheet.escape = CssEscape::None;
        self.sheet.at_rule = false;
        self.sheet.selector_len = 0;
        self.sheet.selector_long = false;
        self.sheet.pending_len = 0;
        self.sheet.declaration_len = 0;
        self.sheet.declaration_long = false;
    }

    fn advance_url_prefix(&mut self, lower: u8) {
        self.sheet.url_prefix = match (self.sheet.url_prefix, lower) {
            (0, b'u') => 1,
            (1, b'r') => 2,
            (2, b'l') => 3,
            (_, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'#' | b'@' | 0x80..) => 4,
            _ => 0,
        };
    }

    fn finish_hex_escape(&mut self, value: u32) {
        let lower = match char::from_u32(value) {
            Some(ch) if ch.is_ascii_alphabetic() => (value as u8).to_ascii_lowercase(),
            _ => 0x80,
        };
        self.advance_url_prefix(lower);
        self.sheet.escape = CssEscape::None;
    }

    fn sheet_byte(&mut self, byte: u8) {
        if self.sheet.mode == SheetMode::Overflow {
            return;
        }
        match self.sheet.bom {
            0 => {
                if byte == 0xEF {
                    self.sheet.bom = 1;
                    return;
                }
                self.sheet.bom = 3;
            }
            1 => {
                if byte == 0xBB {
                    self.sheet.bom = 2;
                    return;
                }
                self.sheet.bom = 3;
                self.sheet_byte_inner(0xEF);
            }
            2 => {
                self.sheet.bom = 3;
                if byte == 0xBF {
                    return;
                }
                self.sheet_byte_inner(0xEF);
                self.sheet_byte_inner(0xBB);
            }
            _ => {}
        }
        self.sheet_byte_inner(byte);
    }

    fn sheet_byte_inner(&mut self, byte: u8) {
        if self.sheet.mode == SheetMode::Overflow {
            return;
        }
        let previous = core::mem::replace(&mut self.sheet.previous, byte);
        match self.sheet.lexical {
            Lexical::Comment => {
                if previous == b'*' && byte == b'/' {
                    if self.sheet.mode == SheetMode::Block && self.sheet.depth == 0 {
                        // Keep a minimal comment for the declaration tokenizer.
                        self.keep(b'*');
                        self.keep(b'/');
                    }
                    self.sheet.lexical = Lexical::Code;
                    self.sheet.previous = b' ';
                    self.sheet.url_prefix = 0;
                }
                return;
            }
            Lexical::UrlStart if byte.is_ascii_whitespace() => {
                self.keep(byte);
                return;
            }
            Lexical::UrlStart if matches!(byte, b'"' | b'\'') => {
                if self.sheet.mode != SheetMode::Overflow && !self.advance_delim(b'(') {
                    self.overflow_sheet();
                    return;
                }
                self.sheet.lexical = Lexical::String(byte);
                self.keep(byte);
                return;
            }
            Lexical::UrlStart | Lexical::Url => {
                self.sheet.lexical = Lexical::Url;
                self.sheet.previous = 0;
                if self.sheet.escaped != LexicalEscape::None {
                    self.sheet.escaped = LexicalEscape::None;
                } else if byte == b'\\' {
                    self.sheet.escaped = LexicalEscape::Backslash;
                } else if byte == b')' {
                    self.sheet.lexical = Lexical::Code;
                }
                self.keep(byte);
                return;
            }
            Lexical::String(quote) => {
                self.keep(byte);
                // A hex escape takes up to six digits and one optional
                // whitespace separator. CRLF counts as a single separator.
                match core::mem::take(&mut self.sheet.escaped) {
                    LexicalEscape::Backslash => {
                        self.sheet.escaped = match byte {
                            b'\r' => LexicalEscape::AfterCr,
                            b if b.is_ascii_hexdigit() => LexicalEscape::Hex(1),
                            _ => LexicalEscape::None,
                        };
                        return;
                    }
                    LexicalEscape::Hex(n) if n < 6 && byte.is_ascii_hexdigit() => {
                        self.sheet.escaped = LexicalEscape::Hex(n + 1);
                        return;
                    }
                    LexicalEscape::Hex(_) if byte.is_ascii_whitespace() => {
                        if byte == b'\r' {
                            self.sheet.escaped = LexicalEscape::AfterCr;
                        }
                        return;
                    }
                    LexicalEscape::AfterCr if byte == b'\n' => return,
                    _ => {}
                }
                if byte == b'\\' {
                    self.sheet.escaped = LexicalEscape::Backslash;
                } else if byte == quote || matches!(byte, b'\n' | b'\r' | b'\x0c') {
                    self.sheet.lexical = Lexical::Code;
                    self.sheet.url_prefix = 0;
                }
                return;
            }
            Lexical::Code => {}
        }
        match self.sheet.escape {
            CssEscape::Start => {
                self.sheet.escape = CssEscape::None;
                if matches!(byte, b'\n' | b'\r' | b'\x0c') {
                    // A newline ends an invalid escape and acts as whitespace.
                } else if let Some(digit) = (byte as char).to_digit(16) {
                    self.sheet.escape = CssEscape::Hex {
                        digits: 1,
                        value: digit,
                    };
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                } else {
                    let next = if byte.is_ascii_alphabetic() {
                        byte.to_ascii_lowercase()
                    } else {
                        0x80
                    };
                    self.advance_url_prefix(next);
                    // An escaped `/` opens no comment.
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                }
            }
            CssEscape::Hex { digits, value } => {
                if let Some(digit) = (byte as char).to_digit(16) {
                    let next = (value << 4) | digit;
                    if digits + 1 >= 6 {
                        self.finish_hex_escape(next);
                        self.sheet.escape = CssEscape::HexSpace;
                    } else {
                        self.sheet.escape = CssEscape::Hex {
                            digits: digits + 1,
                            value: next,
                        };
                    }
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                }
                self.finish_hex_escape(value);
                if byte == b'\r' {
                    self.sheet.escape = CssEscape::HexCr;
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                }
                if matches!(byte, b' ' | b'\t' | b'\n' | b'\x0c') {
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                }
            }
            CssEscape::HexSpace => {
                if byte == b'\r' {
                    self.sheet.escape = CssEscape::HexCr;
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                }
                self.sheet.escape = CssEscape::None;
                if matches!(byte, b' ' | b'\t' | b'\n' | b'\x0c') {
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                }
            }
            CssEscape::HexCr => {
                self.sheet.escape = CssEscape::None;
                if byte == b'\n' {
                    self.sheet.previous = 0;
                    self.keep(byte);
                    return;
                }
            }
            CssEscape::None => {}
        }
        // The braces, comment delimiters and semicolons inside an unquoted
        // url() are data in every scanner mode, even across input chunks.
        if byte == b'(' && self.sheet.url_prefix == 3 {
            self.sheet.lexical = Lexical::UrlStart;
            self.sheet.url_prefix = 0;
            self.keep(byte);
            return;
        }
        match byte {
            b'*' if previous == b'/' => {
                if self.sheet.mode == SheetMode::Block && self.sheet.depth == 0 {
                    // The slash is already kept. Do not join the tokens on
                    // either side of the comment into a different declaration.
                    self.keep(b'*');
                } else {
                    self.drop_kept_slash();
                    // A selector split inside a name must not match the joined
                    // name. Unsupported selectors are dropped conservatively.
                    self.keep(b' ');
                }
                self.sheet.lexical = Lexical::Comment;
                self.sheet.previous = 0;
                self.sheet.url_prefix = 0;
                return;
            }
            b'\\' => {
                self.sheet.escape = CssEscape::Start;
                self.keep(byte);
                return;
            }
            b'"' | b'\'' => {
                self.sheet.lexical = Lexical::String(byte);
                self.sheet.url_prefix = 0;
                self.keep(byte);
                return;
            }
            _ => {}
        }
        self.advance_url_prefix(byte.to_ascii_lowercase());
        match self.sheet.mode {
            SheetMode::Prelude => self.prelude_byte(byte),
            SheetMode::Block => self.block_byte(byte),
            SheetMode::Skip => {
                if self.skip_block_byte(byte) {
                    self.sheet.mode = SheetMode::Prelude;
                    self.clear_delims();
                }
            }
            SheetMode::Overflow => {}
        }
    }

    fn push_delim(&mut self, kind: u32) -> bool {
        if self.sheet.val_delim_len >= 16 {
            return false;
        }
        let shift = u32::from(self.sheet.val_delim_len) * 2;
        self.sheet.val_delims = (self.sheet.val_delims & !(0b11 << shift)) | (kind << shift);
        self.sheet.val_delim_len += 1;
        true
    }

    fn top_delim(&self) -> u32 {
        self.sheet.val_delim_len.checked_sub(1).map_or(0, |top| {
            (self.sheet.val_delims >> (u32::from(top) * 2)) & 0b11
        })
    }

    fn pop_delim(&mut self) {
        self.sheet.val_delim_len = self.sheet.val_delim_len.saturating_sub(1);
    }

    fn clear_delims(&mut self) {
        self.sheet.val_delims = 0;
        self.sheet.val_delim_len = 0;
    }

    fn advance_delim(&mut self, byte: u8) -> bool {
        match byte {
            b'(' => self.push_delim(1),
            b'[' => self.push_delim(2),
            b'{' => self.push_delim(3),
            b')' if self.top_delim() == 1 => {
                self.pop_delim();
                true
            }
            b']' if self.top_delim() == 2 => {
                self.pop_delim();
                true
            }
            b'}' if self.top_delim() == 3 => {
                self.pop_delim();
                true
            }
            _ => true,
        }
    }

    fn prelude_byte(&mut self, byte: u8) {
        match byte {
            b'{' if self.sheet.val_delim_len == 0 => {
                if self.sheet.at_rule {
                    // `@media`, `@font-face`, `@page` and the rest: which
                    // of their rules apply cannot be told here.
                    self.sheet.mode = SheetMode::Skip;
                    self.sheet.depth = 1;
                    self.sheet.pending_len = 0;
                } else {
                    self.end_selector();
                    self.sheet.mode = SheetMode::Block;
                    self.sheet.depth = 0;
                    self.sheet.cascade = StyleCascade::default();
                    self.sheet.declaration_len = 0;
                    self.sheet.declaration_long = false;
                }
                self.sheet.at_rule = false;
                self.clear_delims();
                self.sheet.selector_len = 0;
                self.sheet.selector_long = false;
            }
            b';' if self.sheet.val_delim_len == 0 => {
                // The end of an at-rule with no block.
                self.sheet.at_rule = false;
                self.clear_delims();
                self.sheet.selector_len = 0;
                self.sheet.selector_long = false;
                self.sheet.pending_len = 0;
            }
            b'}' if self.sheet.val_delim_len == 0 => {
                // A stray close.
                self.sheet.at_rule = false;
                self.clear_delims();
                self.sheet.selector_len = 0;
                self.sheet.selector_long = false;
                self.sheet.pending_len = 0;
            }
            b',' if !self.sheet.at_rule && self.sheet.val_delim_len == 0 => self.end_selector(),
            b'@' if self.sheet.selector_len == 0 && !self.sheet.selector_long => {
                self.sheet.at_rule = true;
            }
            _ => {
                if !self.advance_delim(byte) {
                    self.overflow_sheet();
                    return;
                }
                self.keep(byte);
            }
        }
    }

    fn skip_block_byte(&mut self, byte: u8) -> bool {
        if self.sheet.val_delim_len > 0 {
            if !self.advance_delim(byte) {
                self.overflow_sheet();
            }
            return false;
        }
        match byte {
            b'(' | b'[' => {
                if !self.advance_delim(byte) {
                    self.overflow_sheet();
                }
            }
            b'{' => {
                let Some(next) = self.sheet.depth.checked_add(1) else {
                    self.overflow_sheet();
                    return false;
                };
                self.sheet.depth = next;
            }
            b'}' => {
                self.sheet.depth = self.sheet.depth.saturating_sub(1);
                if self.sheet.depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    fn custom_property_value(&self) -> bool {
        let start = self.work() + SELECTOR_BYTES + PENDING_BYTES;
        let Some(bytes) = self
            .buf
            .get(start..start + usize::from(self.sheet.declaration_len))
        else {
            return false;
        };
        let Ok(rest) = core::str::from_utf8(bytes) else {
            return false;
        };
        let mut tokens = super::CssTokens {
            input: super::CssInput { rest, raw: true },
        };
        let custom = match tokens.next_non_space() {
            Some(super::CssToken::Ident(Some(name))) => name.starts_with("--"),
            // The name may exceed the shared tokenizer's keyword buffer.
            Some(super::CssToken::Ident(None)) => rest.trim_ascii_start().starts_with("--"),
            _ => false,
        };
        custom && matches!(tokens.next_non_space(), Some(super::CssToken::Colon))
    }

    fn block_byte(&mut self, byte: u8) {
        if self.sheet.depth > 0 {
            if self.skip_block_byte(byte) {
                self.sheet.declaration_len = 0;
                self.sheet.declaration_long = false;
                self.clear_delims();
            }
            return;
        }
        if self.sheet.val_delim_len > 0 {
            if !self.advance_delim(byte) {
                self.overflow_sheet();
                return;
            }
            self.keep(byte);
            return;
        }
        match byte {
            b'{' if !self.custom_property_value() => {
                // A nested rule, which is not this element's.
                self.sheet.depth = 1;
            }
            b'}' => {
                self.end_declaration();
                self.end_rule();
                self.sheet.mode = SheetMode::Prelude;
            }
            b';' => self.end_declaration(),
            _ => {
                if !self.advance_delim(byte) {
                    self.overflow_sheet();
                    return;
                }
                self.keep(byte);
            }
        }
    }

    /// Keeps a byte of the selector or the declaration in hand.
    fn keep(&mut self, byte: u8) {
        let work = self.work();
        let (start, room, len, long) = match self.sheet.mode {
            SheetMode::Prelude if !self.sheet.at_rule => (
                work,
                SELECTOR_BYTES,
                &mut self.sheet.selector_len,
                &mut self.sheet.selector_long,
            ),
            SheetMode::Block if self.sheet.depth == 0 => (
                work + SELECTOR_BYTES + PENDING_BYTES,
                DECLARATION_BYTES,
                &mut self.sheet.declaration_len,
                &mut self.sheet.declaration_long,
            ),
            _ => return,
        };
        if *long || (*len == 0 && byte.is_ascii_whitespace()) {
            return;
        }
        match self.buf.get_mut(start + usize::from(*len)) {
            Some(slot) if usize::from(*len) < room => {
                *slot = byte;
                *len += 1;
            }
            _ => *long = true,
        }
    }

    /// Takes back the `/` kept before the `*` that showed it opened a
    /// comment.
    fn drop_kept_slash(&mut self) {
        let (len, long) = match self.sheet.mode {
            SheetMode::Prelude if !self.sheet.at_rule => {
                (&mut self.sheet.selector_len, self.sheet.selector_long)
            }
            SheetMode::Block if self.sheet.depth == 0 => {
                (&mut self.sheet.declaration_len, self.sheet.declaration_long)
            }
            _ => return,
        };
        if !long {
            *len = len.saturating_sub(1);
        }
    }

    fn end_selector(&mut self) {
        let work = self.work();
        let len = usize::from(core::mem::take(&mut self.sheet.selector_len));
        let long = core::mem::take(&mut self.sheet.selector_long);
        self.clear_delims();
        let hash = self
            .buf
            .get(work..work + len)
            .filter(|_| !long)
            .and_then(selector_hash);
        let Some(hash) = hash else {
            return;
        };
        let at = work + SELECTOR_BYTES + usize::from(self.sheet.pending_len);
        if usize::from(self.sheet.pending_len) + HASH_BYTES > PENDING_BYTES {
            return;
        }
        if let Some(slot) = self.buf.get_mut(at..at + HASH_BYTES) {
            slot.copy_from_slice(&hash);
            self.sheet.pending_len += HASH_BYTES as u8;
        }
    }

    fn end_declaration(&mut self) {
        let start = self.work() + SELECTOR_BYTES + PENDING_BYTES;
        let len = usize::from(core::mem::take(&mut self.sheet.declaration_len));
        let long = core::mem::take(&mut self.sheet.declaration_long);
        self.clear_delims();
        if long || self.sheet.pending_len == 0 {
            return;
        }
        let text = self
            .buf
            .get(start..start + len)
            .and_then(|bytes| core::str::from_utf8(bytes).ok());
        if let Some(text) = text {
            let cascade = &mut self.sheet.cascade;
            sheet_declarations(text, |declaration| cascade.apply(&declaration));
        }
    }

    fn end_rule(&mut self) {
        let style = cascade_style(&self.sheet.cascade);
        let pending = usize::from(core::mem::take(&mut self.sheet.pending_len));
        if style.is_empty() {
            return;
        }
        let start = self.work() + SELECTOR_BYTES;
        for at in (start..start + pending).step_by(HASH_BYTES) {
            let mut hash = [0u8; HASH_BYTES];
            match self.buf.get(at..at + HASH_BYTES) {
                Some(bytes) => hash.copy_from_slice(bytes),
                None => return,
            }
            self.insert(hash, style);
        }
    }

    fn rule(&self, index: usize) -> Option<([u8; HASH_BYTES], u16, CssStyle)> {
        let bytes = self
            .buf
            .get(index * CSS_RULE_BYTES..(index + 1) * CSS_RULE_BYTES)?;
        let mut hash = [0u8; HASH_BYTES];
        hash.copy_from_slice(bytes.get(..HASH_BYTES)?);
        let order = u16::from_be_bytes([*bytes.get(HASH_BYTES)?, *bytes.get(HASH_BYTES + 1)?]);
        let style = CssStyle::from_bytes([
            *bytes.get(STYLE_OFFSET)?,
            *bytes.get(STYLE_OFFSET + 1)?,
            *bytes.get(STYLE_OFFSET + 2)?,
            *bytes.get(STYLE_OFFSET + 3)?,
        ]);
        Some((hash, order, style))
    }

    fn write_rule(&mut self, index: usize, hash: [u8; HASH_BYTES], order: u16, style: CssStyle) {
        if let Some(bytes) = self
            .buf
            .get_mut(index * CSS_RULE_BYTES..(index + 1) * CSS_RULE_BYTES)
        {
            bytes[..HASH_BYTES].copy_from_slice(&hash);
            bytes[HASH_BYTES..STYLE_OFFSET].copy_from_slice(&order.to_be_bytes());
            bytes[STYLE_OFFSET..].copy_from_slice(&style.to_bytes());
        }
    }

    /// First index among the linked rules with `(found_hash, found_order) >= (hash, order)`.
    fn lower_bound_linked(&self, hash: [u8; HASH_BYTES], order: u16) -> usize {
        let (mut low, mut high) = (0usize, usize::from(self.linked));
        while low < high {
            let middle = low + (high - low) / 2;
            match self
                .rule(middle)
                .map(|(found_hash, found_order, _)| (found_hash, found_order).cmp(&(hash, order)))
            {
                Some(core::cmp::Ordering::Less) => low = middle + 1,
                _ => high = middle,
            }
        }
        low
    }

    /// Adds a rule, keeping source order across distinct selectors. An
    /// immediately adjacent duplicate for the same selector merges in place
    /// instead of spending another slot. A full table drops the rule.
    fn insert(&mut self, hash: [u8; HASH_BYTES], style: CssStyle) {
        if self.into_own {
            let slot = (usize::from(self.link_count).min(MAX_STYLESHEET_LINKS) * 2) as u16;
            let order = (slot << 12) | self.own_seq;
            let first = usize::from(self.linked);
            let end = first + usize::from(self.own);
            if let Some(last_idx) = end.checked_sub(1).filter(|&i| i >= first) {
                if let Some((last_hash, last_order, under)) = self.rule(last_idx) {
                    if last_hash == hash && last_order.checked_add(1) == Some(order) {
                        self.write_rule(last_idx, hash, last_order, under.overlay(style));
                        return;
                    }
                }
            }
            if self.len() >= self.capacity() {
                if self.linked > 0 && !self.preserve_linked {
                    self.own_overflowed = true;
                }
                return;
            }
            if self.own_seq >= MAX_SLOT_SEQ {
                return;
            }
            let len = self.len();
            self.own_seq += 1;
            self.write_rule(len, hash, order, style);
            self.own += 1;
            return;
        }
        let next_pos = self.lower_bound_linked(hash, self.linked_order);
        if let Some(prev) = next_pos.checked_sub(1) {
            if let Some((prev_hash, prev_order, under)) = self.rule(prev) {
                if prev_hash == hash && prev_order.checked_add(1) == Some(self.linked_order) {
                    self.write_rule(prev, hash, prev_order, under.overlay(style));
                    return;
                }
            }
        }
        let len = self.len();
        if len >= self.capacity() || (self.linked_order & MAX_SLOT_SEQ) >= MAX_SLOT_SEQ {
            return;
        }
        let order = self.linked_order;
        self.linked_order += 1;
        self.buf.copy_within(
            next_pos * CSS_RULE_BYTES..len * CSS_RULE_BYTES,
            (next_pos + 1) * CSS_RULE_BYTES,
        );
        self.write_rule(next_pos, hash, order, style);
        self.linked += 1;
    }

    fn visit_matches(&self, hash: [u8; HASH_BYTES], mut visit: impl FnMut(u16, CssStyle)) {
        if self.active {
            let mut i = self.lower_bound_linked(hash, 0);
            let linked = usize::from(self.linked);
            while i < linked {
                let Some((found_hash, order, style)) = self.rule(i) else {
                    break;
                };
                if found_hash != hash {
                    break;
                }
                visit(order, style);
                i += 1;
            }
        }
        let first = usize::from(self.linked);
        for i in first..first + usize::from(self.own) {
            if let Some((found_hash, order, style)) = self.rule(i) {
                if found_hash == hash {
                    visit(order, style);
                }
            }
        }
    }

    /// What the table says of the element `tag` opens: its tag's rule as
    /// the book's default, then every `.class` rule and finally every
    /// `tag.class` rule, resolved by `!important`, specificity, and head
    /// source order without a bounded match buffer.
    pub fn style_for(&self, tag: &str) -> CssStyle {
        if self.own == 0 && (!self.active || self.linked == 0) {
            return CssStyle::default();
        }
        let Some(name) = tag_local_name(tag) else {
            return CssStyle::default();
        };
        let tag_hash = Fnv::new().lower(name.as_bytes());
        let mut winner = StyleWinner::default();
        self.visit_matches(tag_hash.selector(SelectorKind::Tag), |order, style| {
            winner.apply(0, order, style);
        });

        if let Some(classes) = attr_value(tag, "class") {
            for_each_decoded_class_hash(classes, tag_hash, |any_hash, tagged_hash| {
                self.visit_matches(any_hash, |order, style| winner.apply(1, order, style));
                self.visit_matches(tagged_hash, |order, style| winner.apply(2, order, style));
            });
        }
        // Apply bare-tag defaults only after class matching so `!important`
        // priority and provenance survive into the cascade while bare tags
        // still keep reader indents and paragraph-level spacing.
        if winner.won_from_tag(UNINDENTED) && winner.style.unindented() == Some(true) {
            let imp = winner.style.is_important(UNINDENTED);
            winner
                .style
                .set_prop(UNINDENTED, if imp { 3 } else { 0 }, imp);
        }
        for side in [MARGIN_BEFORE, MARGIN_AFTER] {
            if winner.won_from_tag(side) && winner.style.margin(side) == Some(CssMargin::Scene) {
                let imp = winner.style.is_important(side);
                winner.style.set_prop(side, 2, imp);
            }
        }
        winner.style
    }

    /// Bare rules were already matched by style_for. A missing class
    /// could still select a class-only rule or a rule qualified by this tag.
    /// A scope collision conservatively keeps the text visible.
    pub(super) fn possible_class_override(&self, tag: &str, pred: fn(CssStyle) -> bool) -> bool {
        let name = tag_local_name(tag).unwrap_or_default();
        let scope = Fnv::new().lower(name.as_bytes()).qualified_scope();
        let first = if self.active {
            0
        } else {
            usize::from(self.linked)
        };
        (first..self.len()).any(|index| {
            self.rule(index)
                .is_some_and(|(key, _, style)| (key[0] < 0x80 || key[0] == scope) && pred(style))
        })
    }
}

#[derive(Default)]
struct StyleWinner {
    style: CssStyle,
    rank: [u32; FIELDS.len()],
}

impl StyleWinner {
    fn won_from_tag(&self, field: (u32, u32, u32)) -> bool {
        FIELDS
            .iter()
            .position(|&candidate| candidate == field)
            .is_some_and(|idx| self.style.field(field) != 0 && ((self.rank[idx] >> 16) & 0xFF) == 0)
    }

    fn apply(&mut self, specificity: u8, order: u16, rule_style: CssStyle) {
        for (idx, &field) in FIELDS.iter().enumerate() {
            let value = rule_style.field(field);
            if value == 0 {
                continue;
            }
            let important = rule_style.is_important(field);
            let key =
                (u32::from(important) << 24) | (u32::from(specificity) << 16) | u32::from(order);
            if self.style.field(field) == 0 || key >= self.rank[idx] {
                self.style.set_prop(field, value, important);
                self.rank[idx] = key;
            }
        }
    }
}

fn for_each_decoded_class_hash(
    classes: &str,
    tag_hash: Fnv,
    mut visit: impl FnMut([u8; HASH_BYTES], [u8; HASH_BYTES]),
) {
    let mut cursor = 0usize;
    let mut any = Fnv::new().byte(b'.');
    let mut tagged = tag_hash.byte(b'.');
    let mut in_token = false;
    let mut utf8 = [0u8; 4];
    while cursor < classes.len() {
        let Some((ch, advance)) = super::next_attr_char(&classes[cursor..]) else {
            break;
        };
        cursor += advance;
        if ch.is_ascii_whitespace() {
            if in_token {
                visit(
                    any.selector(SelectorKind::Class),
                    tagged.selector(SelectorKind::Qualified(tag_hash)),
                );
                any = Fnv::new().byte(b'.');
                tagged = tag_hash.byte(b'.');
                in_token = false;
            }
        } else {
            let bytes = ch.encode_utf8(&mut utf8).as_bytes();
            any = any.bytes(bytes);
            tagged = tagged.bytes(bytes);
            in_token = true;
        }
    }
    if in_token {
        visit(
            any.selector(SelectorKind::Class),
            tagged.selector(SelectorKind::Qualified(tag_hash)),
        );
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec;

    /// A table over `buf` that holds `css` as the one stylesheet its
    /// chapter links, fed `step` bytes at a time.
    fn loaded<'a>(buf: &'a mut [u8], css: &str, step: usize) -> CssRules<'a> {
        let mut rules = CssRules::new(buf);
        rules.begin_chapter(true);
        rules.link("book.css");
        assert!(!rules.begin_body(true));
        rules.begin_load();
        for chunk in css.as_bytes().chunks(step) {
            rules.feed(chunk);
        }
        rules.end_sheet();
        rules.finish_load();
        rules.begin_chapter(true);
        rules.link("book.css");
        assert!(rules.begin_body(true));
        rules
    }

    fn sheet_style(css: &str, tag: &str) -> CssStyle {
        let mut buf = vec![0u8; 2048];
        let whole = loaded(&mut buf, css, css.len().max(1)).style_for(tag);
        // Fed a byte at a time, the same rules.
        let mut buf = vec![0u8; 2048];
        let streamed = loaded(&mut buf, css, 1).style_for(tag);
        assert_eq!(streamed, whole, "streamed: {css}");
        whole
    }

    /// The style a declaration block gives, through a stylesheet rule.
    fn declared(block: &str) -> CssStyle {
        sheet_style(&std::format!("p.d {{ {block} }}"), "p class=\"d\"")
    }

    #[test]
    fn quoted_hex_escape_consumes_one_newline_even_across_chunks() {
        for escape in ["\\41", "\\000041"] {
            for newline in ["\r\n", "\n", "\r", "\x0c"] {
                let block =
                    std::format!("background: url(\"a{escape}{newline}b\"); font-style: italic");
                assert_eq!(declared(&block).italic(), Some(true));
            }
        }
        assert_eq!(
            declared("content: \"bad\n; font-style: italic").italic(),
            Some(true)
        );
    }

    #[test]
    fn custom_property_blocks_do_not_leak_declarations() {
        for value in [
            "--x: {} display:none",
            "--x: {x:{y;z}} display:none",
            "/**/--x: {} display:none",
            "--a-longer-custom-property-than-the-keyword-buffer: {} display:none",
        ] {
            let style = declared(&std::format!("{value}; font-style:italic"));
            assert!(!style.display_none());
            assert_eq!(style.italic(), Some(true));
        }
        assert!(declared("span { font-style:italic } display:none").display_none());
    }

    #[test]
    fn dotted_tag_is_not_a_qualified_class() {
        let css = "p.note { display:none }";
        assert!(!sheet_style(css, "p.note").display_none());
        assert!(sheet_style(css, "P class='note'").display_none());
    }

    #[test]
    fn a_rule_matches_its_tag_class_or_both() {
        let css = "p { text-align: left }\n.c, h2.c { text-align: center }\n\
                   p.j { text-align: justify } div.j { font-style: italic }";
        assert_eq!(sheet_style(css, "p").align(), Some(TextAlign::Left));
        assert_eq!(
            sheet_style(css, "p class=\"c\"").align(),
            Some(TextAlign::Center)
        );
        assert_eq!(
            sheet_style(css, "P class=\"x c\"").align(),
            Some(TextAlign::Center)
        );
        assert_eq!(
            sheet_style(css, "p class=\"x C\"").align(),
            Some(TextAlign::Left)
        );
        assert!(!sheet_style(".draft { display: none }", "p class=\"Draft\"").hides());
        assert_eq!(
            sheet_style(css, "p class=\"c j\"").align(),
            Some(TextAlign::Justify)
        );
        assert_eq!(sheet_style(css, "span class=\"j\""), CssStyle::default());
        assert_eq!(sheet_style(css, "div class=\"j\"").italic(), Some(true));
        assert_eq!(sheet_style(css, "html:p").align(), Some(TextAlign::Left));
    }

    #[test]
    fn selectors_the_table_cannot_match_are_left_out() {
        for selector in [
            "div p",
            "div > p",
            "p:first-child",
            "p::first-line",
            "#p",
            "p#id",
            "p[lang]",
            "*",
            "p.a.b",
            "p + p",
            "p ~ p",
            ".",
            "p.",
            "",
        ] {
            let css =
                std::format!("{selector} {{ font-style: italic }} em {{ font-weight: bold }}");
            assert_eq!(
                sheet_style(&css, "p class=\"a b id\" id=\"id\"").italic(),
                None,
                "{selector}"
            );
            // The rule after it still reads.
            assert_eq!(sheet_style(&css, "em").bold(), Some(true), "{selector}");
        }
        // One selector of a list is left out and the others stay.
        let css = "div p, .a, p:hover { font-style: italic }";
        assert_eq!(sheet_style(css, "p").italic(), None);
        assert_eq!(sheet_style(css, "p class=\"a\"").italic(), Some(true));
    }

    #[test]
    fn comments_strings_and_at_rules_hold_no_rules() {
        let css = "\u{feff}@charset \"utf-8\";\n@import url(\"a;b.css\");\n\
                   @namespace epub \"http://www.idpf.org/2007/ops\";\n\
                   \\/* { font-weight: bold } em { font-weight: bold } */\n\
                   /* p { font-style: italic } */\n\
                   @font-face { font-family: \"x}\"; src: url(x.ttf) }\n\
                   @media (max-width: 4em) { p { font-weight: bold } .a { font-weight: bold } }\n\
                   @page { margin: 3em }\n\
                   p { content: \"}; font-style: italic; {\"; text-align: center; }\n\
                   .a { background: url(data:image/png;base64,AAAA) ; font-style : ITALIC }\n\
                   .b { font-style: italic; & span { font-weight: bold } text-align: center }\n\
                   .c { font-style/**/: /* x */ italic }";
        let p = sheet_style(css, "p");
        assert_eq!(
            (p.italic(), p.bold(), p.align(), p.margin_before()),
            (None, None, Some(TextAlign::Center), None)
        );
        let a = sheet_style(css, "p class=\"a\"");
        assert_eq!((a.italic(), a.bold()), (Some(true), None));
        let b = sheet_style(css, "div class=\"b\"");
        assert_eq!((b.italic(), b.bold()), (Some(true), None));
        assert_eq!(sheet_style(css, "div class=\"c\"").italic(), Some(true));
        // An escaped `/` opens no comment, so the rule after it reads.
        assert_eq!(sheet_style(css, "em").bold(), Some(true));
    }

    #[test]
    fn url_contents_cannot_close_a_rule() {
        for url in [
            "url(a}b)",
            "URL( a{b;c)",
            "url(a/*b)",
            r"url(a\)}b)",
            r#"url("a}b")"#,
        ] {
            let style = declared(&std::format!("background: {url}; font-style: italic"));
            assert_eq!(style.italic(), Some(true), "{url}");
        }
    }

    #[test]
    fn resets_survive_rule_storage_and_overlay() {
        for reset in ["font-style: unset", "font-style: inherit", "all: unset"] {
            let css = std::format!(".note {{ font-style: italic }} .note {{ {reset} }}");
            assert_eq!(sheet_style(&css, "p class='note'").italic(), None);
        }
        let css = ".note { font-style: italic } .note { text-align: right }";
        assert_eq!(sheet_style(css, "p class='note'").italic(), Some(true));
    }

    #[test]
    fn comments_do_not_join_css_tokens() {
        for block in [
            "dis/**/play: none",
            "display: n/**/one",
            r"dis\70/**/lay: none",
            "visibility: hid/**/den",
            "font-weight: 7/**/00",
            "margin-top: 2/**/em",
        ] {
            assert!(declared(block).is_empty(), "{block}");
        }
        assert!(declared("display/**/: /* comment */ none").hides());
        assert!(declared("display: none; dis/**/play: block").hides());
        assert!(!sheet_style(".hi/**/de { display: none }", "p class=\"hide\"").hides());
    }

    #[test]
    fn a_later_rule_goes_over_an_earlier_one_by_property() {
        let css = ".a { font-style: italic; text-align: center }\n\
                   .a { text-align: left }\n\
                   p.a { font-style: normal }";
        let span = sheet_style(css, "span class=\"a\"");
        assert_eq!(
            (span.italic(), span.align()),
            (Some(true), Some(TextAlign::Left))
        );
        let p = sheet_style(css, "p class=\"a\"");
        assert_eq!(
            (p.italic(), p.align()),
            (Some(false), Some(TextAlign::Left))
        );
    }

    #[test]
    fn a_block_settles_each_property_as_css_does() {
        assert_eq!(
            declared("font-style: italic; font-style: normal").italic(),
            Some(false)
        );
        assert_eq!(
            declared("font-style: italic !important; font-style: normal").italic(),
            Some(true)
        );
        // A value CSS drops leaves the one before it.
        assert_eq!(
            declared("font-style: italic; font-style: 3").italic(),
            Some(true)
        );
        assert_eq!(
            declared("font-style: italic; font-style: x y").italic(),
            Some(true)
        );
        // A CSS-wide keyword or a substitution is kept and unknown.
        assert_eq!(
            declared("font-style: italic; font-style: inherit").italic(),
            None
        );
        assert_eq!(
            declared("font-style: italic; font-style: var(--x)").italic(),
            None
        );
        assert_eq!(declared("font-style: italic; all: unset").italic(), None);
        assert_eq!(declared("font-style: oblique").italic(), Some(true));
        assert_eq!(declared("font-style: oblique 10deg").italic(), None);
    }

    #[test]
    fn font_weight_reads_keywords_and_numbers() {
        for (value, bold) in [
            ("bold", Some(true)),
            ("bolder", Some(true)),
            ("normal", Some(false)),
            ("lighter", Some(false)),
            ("700", Some(true)),
            ("600", Some(true)),
            ("599.5", Some(false)),
            ("400", Some(false)),
            ("1", Some(false)),
            ("0", None),
            ("1001", None),
            ("700px", None),
            ("-700", None),
            ("heavy", None),
            ("bold bold", None),
        ] {
            assert_eq!(
                declared(&std::format!("font-weight: {value}")).bold(),
                bold,
                "{value}"
            );
        }
    }

    #[test]
    fn text_align_white_space_and_hidden_read_their_keywords() {
        assert_eq!(
            declared("text-align: CENTER").align(),
            Some(TextAlign::Center)
        );
        assert_eq!(declared("text-align: start").align(), Some(TextAlign::Left));
        assert_eq!(
            declared("text-align: justify").align(),
            Some(TextAlign::Justify)
        );
        assert_eq!(declared("text-align: middle").align(), None);
        for (value, space) in [
            ("pre", Some(CssWhiteSpace::Pre)),
            ("pre-wrap", Some(CssWhiteSpace::Pre)),
            ("break-spaces", Some(CssWhiteSpace::Pre)),
            ("pre-line", Some(CssWhiteSpace::PreLine)),
            ("normal", Some(CssWhiteSpace::Normal)),
            ("nowrap", Some(CssWhiteSpace::Normal)),
            ("inherit", None),
            ("keep", None),
        ] {
            assert_eq!(
                declared(&std::format!("white-space: {value}")).white_space(),
                space,
                "{value}"
            );
        }
        assert!(declared("display: none").hides());
        assert!(declared("visibility: hidden").hides());
        assert!(declared("display: none; visibility: visible").hides());
        assert!(!declared("display: none; display: block").hides());
        assert!(!declared("display: block").hides());
    }

    #[test]
    fn text_indent_is_unindented_at_zero_or_less() {
        for (value, unindented) in [
            ("0", Some(true)),
            ("0em", Some(true)),
            ("0.0px", Some(true)),
            ("+0", Some(true)),
            ("-1em", Some(true)),
            ("1.5em", Some(false)),
            ("0.001em", Some(false)),
            (".5em", Some(false)),
            ("5%", Some(false)),
            ("1em hanging", None),
            ("none", None),
            ("inherit", None),
        ] {
            assert_eq!(
                declared(&std::format!("text-indent: {value}")).unindented(),
                unindented,
                "{value}"
            );
        }
    }

    #[test]
    fn a_margin_of_a_line_and_a_half_is_a_scene_gap() {
        use CssMargin::{None as Zero, Paragraph, Scene};
        let gaps = |block: &str| {
            let style = declared(block);
            (style.margin_before(), style.margin_after())
        };
        assert_eq!(gaps("margin-top: 2em"), (Some(Scene), None));
        assert_eq!(gaps("margin-top: 1.5em"), (Some(Scene), None));
        assert_eq!(gaps("margin-top: 1.49em"), (Some(Paragraph), None));
        assert_eq!(gaps("margin-top: 1em"), (Some(Paragraph), None));
        assert_eq!(gaps("margin-bottom: 30px"), (None, Some(Scene)));
        assert_eq!(gaps("margin-bottom: 12pt"), (None, Some(Paragraph)));
        assert_eq!(
            gaps("margin-top: 3ex; margin-bottom: 5%"),
            (Some(Scene), Some(Scene))
        );
        assert_eq!(gaps("margin-top: 2"), (None, None));
        assert_eq!(gaps("margin-top: 2cm"), (Some(Paragraph), None));
        assert_eq!(gaps("margin-top: 0cm"), (Some(Zero), None));
        assert_eq!(gaps("margin-top: 0"), (Some(Zero), None));
        assert_eq!(gaps("margin-top: -2em"), (Some(Zero), None));
        assert_eq!(gaps("margin-top: 2em; margin-top: 0"), (Some(Zero), None));
        assert_eq!(gaps("margin-top: 2em; margin-top: inherit"), (None, None));
        assert_eq!(gaps("margin-top: 2em 1em"), (None, None));
        // The shorthand: one value, two, three and four.
        assert_eq!(gaps("margin: 2em"), (Some(Scene), Some(Scene)));
        assert_eq!(gaps("margin: 2em 0 0"), (Some(Scene), Some(Zero)));
        assert_eq!(gaps("margin: 0 0 2em 0"), (Some(Zero), Some(Scene)));
        assert_eq!(
            gaps("margin: 1em 2em 1em 2em"),
            (Some(Paragraph), Some(Paragraph))
        );
        assert_eq!(gaps("margin: 1em 1em 1em 1em 1em"), (None, None));
        assert_eq!(
            gaps("margin: 2em; margin-bottom: 0"),
            (Some(Scene), Some(Zero))
        );
    }

    #[test]
    fn a_bare_tag_rule_is_the_books_default_and_not_an_exception() {
        use CssMargin::{None as Zero, Paragraph, Scene};
        let css = "p { text-indent: 0; margin: 2em 0 0; font-style: italic }\n\
                   p.open { text-indent: 0; margin-top: 2em } div { text-indent: 1em }\n\
                   .late { margin-bottom: 3em }";
        let p = sheet_style(css, "p");
        assert_eq!(
            (
                p.unindented(),
                p.margin_before(),
                p.margin_after(),
                p.italic()
            ),
            (None, Some(Paragraph), Some(Zero), Some(true))
        );
        let open = sheet_style(css, "p class=\"open\"");
        assert_eq!(
            (open.unindented(), open.margin_before()),
            (Some(true), Some(Scene))
        );
        let late = sheet_style(css, "p class=\"late\"");
        assert_eq!(
            (late.unindented(), late.margin_before(), late.margin_after()),
            (None, Some(Paragraph), Some(Scene))
        );
        assert_eq!(sheet_style(css, "div").unindented(), Some(false));
    }

    #[test]
    fn a_long_declaration_or_selector_is_dropped_whole() {
        let long = "x".repeat(400);
        let css = std::format!(
            "p {{ font-family: {long}; font-style: italic; background: url({long}) }}\n\
             {long} {{ font-weight: bold }}\n\
             {long}, em {{ font-weight: bold }}"
        );
        let p = sheet_style(&css, "p");
        assert_eq!((p.italic(), p.bold()), (Some(true), None));
        assert_eq!(sheet_style(&css, "em").bold(), Some(true));
        // A declaration cut by the buffer does not read as a shorter one.
        let css = std::format!("p {{ font-style: italic {long} }}");
        assert_eq!(sheet_style(&css, "p").italic(), None);
    }

    #[test]
    fn a_full_or_tiny_table_drops_rules_and_keeps_its_bounds() {
        let mut css = std::string::String::new();
        for index in 0..600 {
            css.push_str(&std::format!(".c{index} {{ font-style: italic }}\n"));
        }
        let mut buf = vec![0u8; CSS_WORK_BYTES + 100 * CSS_RULE_BYTES];
        let rules = loaded(&mut buf, &css, 64);
        assert_eq!(rules.len(), 100);
        let found = (0..600)
            .filter(|index| {
                rules
                    .style_for(&std::format!("p class=\"c{index}\""))
                    .italic()
                    == Some(true)
            })
            .count();
        assert_eq!(found, 100);
        for size in [
            0,
            1,
            CSS_RULE_BYTES,
            CSS_WORK_BYTES - 1,
            CSS_WORK_BYTES + CSS_RULE_BYTES - 1,
        ] {
            let mut buf = vec![0u8; size];
            let rules = loaded(&mut buf, &css, 64);
            assert!(rules.is_empty(), "{size}");
            assert_eq!(rules.style_for("p class=\"c1\""), CssStyle::default());
        }
    }

    #[test]
    fn failed_sheets_restore_insertions_and_overwrites() {
        let mut buf = vec![0; 2048];
        let mut backup = vec![0; 2048];
        let mut rules = CssRules::new(&mut buf);
        rules.begin_chapter(true);
        rules.link("book.css");
        rules.begin_load();
        let first = b"p { font-style: italic }";
        rules
            .read_linked_sheet(first.len() as u32, &mut backup, |emit| emit(first))
            .expect("first sheet");
        let bad = b"p { display: none } div { display: none }";
        for error in [ZipError::Inflate, ZipError::Io] {
            let result = rules.read_linked_sheet(bad.len() as u32, &mut backup, |emit| {
                emit(bad)?;
                Err(error)
            });
            assert_eq!(result, Err(error));
        }
        let short = rules.read_linked_sheet(bad.len() as u32 + 1, &mut backup, |emit| emit(bad));
        assert_eq!(short, Err(ZipError::Inflate));
        let limit = MAX_STYLESHEET_BYTES;
        let result = rules.read_linked_sheet(limit, &mut backup, |emit| {
            emit(bad)?;
            emit(&vec![b' '; limit as usize - bad.len()])?;
            emit(b"x")
        });
        assert_eq!(result, Err(ZipError::OutputTooSmall));
        let result = rules.read_linked_sheet(limit + 1, &mut backup, |_| panic!("oversized"));
        assert_eq!(result, Err(ZipError::OutputTooSmall));
        rules.finish_load();
        rules.begin_chapter(false);
        rules.link("book.css");
        assert!(rules.begin_body(true));
        assert_eq!(rules.len(), 1);
        assert_eq!(rules.style_for("p").italic(), Some(true));
        assert!(!rules.style_for("p").hides());
        assert!(!rules.style_for("div").hides());
    }

    #[test]
    fn linked_rules_are_kept_for_chapters_with_the_same_links() {
        let mut buf = vec![0u8; 2048];
        let mut rules = CssRules::new(&mut buf);
        rules.begin_chapter(true);
        rules.link("../css/book.css");
        rules.link("");
        rules.link("extra.css");
        assert!(!rules.begin_body(true), "nothing is loaded yet");
        assert!(rules.wants_stylesheets());
        assert_eq!(rules.linked_href(0), Some("../css/book.css"));
        assert_eq!(rules.linked_href(1), Some("extra.css"));
        assert_eq!(rules.linked_href(2), None);
        rules.begin_load();
        rules.feed(b".i { font-style: italic }");
        rules.end_sheet();
        // The second stylesheet is missing: nothing is fed for it.
        rules.finish_load();
        let state = rules.state();

        // The next chapter, over the same memory.
        let mut rules = CssRules::resume(&mut buf, state);
        rules.begin_chapter(true);
        assert_eq!(rules.style_for("p class=\"i\""), CssStyle::default());
        rules.link("../css/book.css");
        rules.link("extra.css");
        assert!(rules.begin_body(true), "the same links");
        assert_eq!(rules.style_for("p class=\"i\"").italic(), Some(true));

        // A chapter with no links leaves the table alone and unused.
        rules.begin_chapter(true);
        assert!(rules.begin_body(true));
        assert_eq!(rules.style_for("p class=\"i\""), CssStyle::default());

        // Other links want their own, unless blocks are already out.
        rules.begin_chapter(true);
        rules.link("other.css");
        assert!(rules.begin_body(false));
        assert!(!rules.wants_stylesheets());
        assert_eq!(rules.style_for("p class=\"i\""), CssStyle::default());
        rules.begin_chapter(true);
        rules.link("other.css");
        assert!(!rules.begin_body(true));
    }

    #[test]
    fn more_links_than_the_table_stages_are_still_one_set() {
        let mut buf = vec![0u8; 2048];
        let mut rules = CssRules::new(&mut buf);
        rules.begin_chapter(true);
        for index in 0..MAX_STYLESHEET_LINKS + 2 {
            rules.link(&std::format!("s{index}.css"));
        }
        assert!(!rules.begin_body(true));
        assert!(rules.linked_href(MAX_STYLESHEET_LINKS - 1).is_some());
        assert_eq!(rules.linked_href(MAX_STYLESHEET_LINKS), None);
        rules.begin_load();
        rules.finish_load();
        rules.begin_chapter(true);
        for index in 0..MAX_STYLESHEET_LINKS + 2 {
            rules.link(&std::format!("s{index}.css"));
        }
        assert!(rules.begin_body(true));
    }

    #[test]
    fn important_declarations_survive_later_normal_rules() {
        let css = "\
            .note { font-style: italic !important; text-align: right !important; white-space: pre !important; margin-top: 2em !important }\n\
            .note { font-style: normal; text-align: left; white-space: normal; margin-top: 0 }\n\
            .hide { display: block !important; margin-bottom: 2em !important }\n\
            .hide { display: none; margin-bottom: 0 }";
        let note = sheet_style(css, "p class=\"note\"");
        assert_eq!(note.italic(), Some(true));
        assert_eq!(note.align(), Some(TextAlign::Right));
        assert_eq!(note.white_space(), Some(CssWhiteSpace::Pre));
        assert_eq!(note.margin_before(), Some(CssMargin::Scene));

        let hide = sheet_style(css, "p class=\"hide\"");
        assert!(!hide.hides());
        assert_eq!(hide.margin_after(), Some(CssMargin::Scene));

        // A later !important overrides an earlier !important.
        let overridden = sheet_style(
            ".note { font-style: italic !important; display: block !important }\n\
             .note { font-style: normal !important; display: none !important }",
            "p class=\"note\"",
        );
        assert_eq!(overridden.italic(), Some(false));
        assert!(overridden.hides());
    }

    #[test]
    fn resets_clear_non_flag_properties_across_rules() {
        let css = "\
            .note { text-align: right; white-space: pre; margin-top: 2em; margin-bottom: 2em }\n\
            .note { all: unset }";
        let note = sheet_style(css, "p class=\"note\"");
        assert_eq!(note.align(), None);
        assert_eq!(note.white_space(), None);
        assert_eq!(note.margin_before(), None);
        assert_eq!(note.margin_after(), None);

        for (prop, reset) in [
            ("text-align: right", "text-align: unset"),
            ("text-align: right", "text-align: inherit"),
            ("white-space: pre", "white-space: unset"),
            ("margin-top: 2em", "margin-top: unset"),
            ("margin-bottom: 2em", "margin-bottom: inherit"),
        ] {
            let css = std::format!(".x {{ {prop} }} .x {{ {reset} }}");
            let style = sheet_style(&css, "p class=\"x\"");
            assert_eq!(style.align(), None, "{reset}");
            assert_eq!(style.white_space(), None, "{reset}");
            assert_eq!(style.margin_before(), None, "{reset}");
            assert_eq!(style.margin_after(), None, "{reset}");
        }
    }

    #[test]
    fn nesting_overflow_fails_closed_for_the_rest_of_the_sheet() {
        let opens = 256usize;
        let closes = 255usize;

        let mut media = std::string::String::from("em { font-style: italic }\n");
        for _ in 0..opens {
            media.push_str("@media print { ");
        }
        for _ in 0..closes {
            media.push_str("} ");
        }
        media.push_str("p { display: none }");
        let rules_media = {
            let mut buf = vec![0u8; 4096];
            let r = loaded(&mut buf, &media, media.len());
            assert_eq!(r.style_for("em").italic(), Some(true));
            assert!(!r.style_for("p").hides());
            r.len()
        };
        assert_eq!(rules_media, 1);

        let mut block = std::string::String::from("em { font-style: italic }\n.x { ");
        for _ in 0..opens {
            block.push('{');
        }
        for _ in 0..closes {
            block.push('}');
        }
        block.push_str("} p { display: none }");
        let mut buf = vec![0u8; 4096];
        let r = loaded(&mut buf, &block, 17);
        assert_eq!(r.style_for("em").italic(), Some(true));
        assert!(!r.style_for("p").hides());

        let mut parens = std::string::String::from("em { font-style: italic }\n");
        for _ in 0..opens {
            parens.push('(');
        }
        for _ in 0..closes {
            parens.push(')');
        }
        parens.push_str(" {} p { display: none }");
        let mut buf = vec![0u8; 4096];
        let r = loaded(&mut buf, &parens, 17);
        assert_eq!(r.style_for("em").italic(), Some(true));
        assert!(!r.style_for("p").hides());
    }

    #[test]
    fn url_tokens_in_skipped_blocks_and_escaped_url_names_stay_balanced() {
        let mut buf = vec![0u8; 4096];
        for css in [
            "@media print { p { background: url(a}}b); } p { font-style: italic } } p { font-weight: bold }",
            "p { background: u\\72l(a}}b); font-weight: bold }",
            "@media print { p { background: u\\72 l(a}}b); } } p { font-weight: bold }",
        ] {
            let r = loaded(&mut buf, css, 3);
            assert_ne!(
                r.style_for("p").italic(),
                Some(true),
                "inner rule leaked in {css}"
            );
            assert_eq!(
                r.style_for("p").bold(),
                Some(true),
                "following rule missed in {css}"
            );
        }
    }

    #[test]
    fn specificity_and_source_order_beat_html_class_order() {
        let mut buf = vec![0u8; 4096];
        let css = "\
            p.note { display: block } \
            .plain { display: none } \
            .a { font-style: italic; text-align: right } \
            .b { font-style: normal } \
            .a { text-align: left }";
        let r = loaded(&mut buf, css, 11);
        for tag in [r#"p class="note plain""#, r#"p class="plain note""#] {
            assert!(!r.style_for(tag).hides(), "tag={tag}");
        }
        for tag in [r#"p class="a b""#, r#"p class="b a""#] {
            let style = r.style_for(tag);
            assert_eq!(style.italic(), Some(false), "tag={tag}");
            assert_eq!(style.align(), Some(TextAlign::Left), "tag={tag}");
        }
    }

    #[test]
    fn unlinked_chapter_style_reclaims_inactive_linked_rules() {
        let mut sheet = std::string::String::new();
        for i in 0..310 {
            use core::fmt::Write as _;
            let _ = writeln!(sheet, ".u{i} {{ font-style: italic }}");
        }
        let mut buf = vec![0u8; 4096];
        let mut rules = CssRules::new(&mut buf);

        // Chapter 2 links a sheet that completely fills the rule table.
        rules.begin_chapter(true);
        rules.link("big.css");
        assert!(!rules.begin_body(true));
        rules.begin_load();
        rules.feed(sheet.as_bytes());
        rules.end_sheet();
        rules.finish_load();
        rules.begin_chapter(false);
        rules.link("big.css");
        assert!(rules.begin_body(false));
        assert_eq!(rules.style_for("p class=\"u0\"").italic(), Some(true));

        // Consecutive chapter with leading `<style>` before matching `big.css`
        // keeps the loaded linked rules intact instead of evicting prematurely.
        rules.begin_chapter(true);
        rules.feed(b".local { display: none }");
        rules.end_sheet();
        rules.link("big.css");
        assert!(
            rules.begin_body(true),
            "leading <style> must not evict linked rules before matching <link> is seen"
        );
        assert_eq!(rules.style_for("p class=\"u0\"").italic(), Some(true));

        // Chapter 3 has no links and embeds its own `<style>` rule; overflowed
        // local rules request a clean restart at `begin_body` to reclaim the
        // inactive linked table.
        rules.begin_chapter(true);
        rules.feed(b".skip { display: none }");
        rules.end_sheet();
        assert!(!rules.begin_body(true));
        rules.begin_load();
        rules.finish_load();
        rules.begin_chapter(false);
        rules.feed(b".skip { display: none }");
        rules.end_sheet();
        assert!(rules.begin_body(false));
        assert!(
            rules.style_for("p class=\"skip\"").hides(),
            "embedded style must reclaim space occupied by inactive linked rules"
        );
        assert_eq!(rules.style_for("p class=\"u0\""), CssStyle::default());

        // Subsequent unlinked chapter where 200 inactive linked rules share capacity
        // with 100 embedded `<style>` rules keeps all 100 `<style>` rules.
        let mut sheet200 = std::string::String::new();
        for i in 0..200 {
            use core::fmt::Write as _;
            let _ = writeln!(sheet200, ".m{i} {{ font-style: italic }}");
        }
        rules.begin_chapter(true);
        rules.link("mid.css");
        assert!(!rules.begin_body(true));
        rules.begin_load();
        rules.feed(sheet200.as_bytes());
        rules.end_sheet();
        rules.finish_load();
        rules.begin_chapter(false);
        rules.link("mid.css");
        assert!(rules.begin_body(false));

        rules.begin_chapter(true);
        for i in 0..100 {
            let own = std::format!(".k{i} {{ font-weight: bold }}");
            rules.feed(own.as_bytes());
        }
        rules.end_sheet();
        assert!(rules.begin_body(true));
        assert_eq!(rules.style_for("p class=\"k0\"").bold(), Some(true));
        assert_eq!(rules.style_for("p class=\"k99\"").bold(), Some(true));

        // Relinking `mid.css` hits the still-cached table without a reload.
        rules.begin_chapter(true);
        rules.link("mid.css");
        assert!(rules.begin_body(true));
        assert_eq!(rules.style_for("p class=\"m0\"").italic(), Some(true));

        // Next chapter linking `big.css` again reloads it cleanly.
        rules.begin_chapter(true);
        rules.link("big.css");
        assert!(!rules.begin_body(true));
        rules.begin_load();
        rules.feed(sheet.as_bytes());
        rules.end_sheet();
        rules.finish_load();
        rules.begin_chapter(false);
        rules.link("big.css");
        assert!(rules.begin_body(false));
        assert_eq!(rules.style_for("p class=\"u0\"").italic(), Some(true));
    }

    #[test]
    fn entity_decoded_and_many_repeated_classes_resolve_correctly() {
        let mut buf = vec![0u8; 4096];
        let r = loaded(
            &mut buf,
            ".a { font-style: italic } .b { font-style: normal } .note { font-weight: bold }",
            5,
        );
        assert_eq!(
            r.style_for("p class=\"n&#111;te\"").bold(),
            Some(true),
            "HTML character references inside class names must decode before matching"
        );
        let mut classes = std::string::String::from("p class=\"");
        for _ in 0..40 {
            classes.push_str("a ");
        }
        classes.push_str("b\"");
        assert_eq!(
            r.style_for(&classes).italic(),
            Some(false),
            "more than 32 matching class rules must still resolve later winners"
        );
    }

    #[test]
    fn head_order_between_inline_style_and_linked_sheets_is_preserved() {
        let mut buf = vec![0u8; 4096];
        // `<style>` before `<link>`: later linked rule wins.
        let mut rules = CssRules::new(&mut buf);
        rules.begin_chapter(true);
        rules.feed(b".note { display: none }");
        rules.end_sheet();
        rules.link("late.css");
        assert!(!rules.begin_body(true));
        rules.begin_load();
        rules.begin_linked_sheet(0);
        rules.feed(b".note { display: block }");
        rules.end_sheet();
        rules.finish_load();
        rules.begin_chapter(false);
        rules.feed(b".note { display: none }");
        rules.end_sheet();
        rules.link("late.css");
        assert!(rules.begin_body(false));
        assert!(!rules.style_for("p class=\"note\"").hides());

        // `<link>` before `<style>`: later embedded rule wins.
        rules.begin_chapter(true);
        rules.link("early.css");
        assert!(!rules.begin_body(true));
        rules.begin_load();
        rules.begin_linked_sheet(0);
        rules.feed(b".note { display: block }");
        rules.end_sheet();
        rules.finish_load();
        rules.begin_chapter(false);
        rules.link("early.css");
        rules.feed(b".note { display: none }");
        rules.end_sheet();
        assert!(rules.begin_body(false));
        assert!(rules.style_for("p class=\"note\"").hides());
    }

    #[test]
    fn unstageable_oversized_link_does_not_shift_later_linked_sheet_slot() {
        let mut buf = vec![0u8; 4096];
        let mut rules = CssRules::new(&mut buf);
        let long_href = "a".repeat(260);

        rules.begin_chapter(true);
        rules.link(&long_href);
        rules.feed(b".note { display: none }");
        rules.end_sheet();
        rules.link("b.css");
        assert!(!rules.begin_body(true));

        assert_eq!(rules.linked_href(0), Some("b.css"));
        assert_eq!(rules.linked_href(1), None);

        rules.begin_load();
        rules.begin_linked_sheet(0);
        rules.feed(b".note { display: block }");
        rules.end_sheet();
        rules.finish_load();

        rules.begin_chapter(false);
        rules.link(&long_href);
        rules.feed(b".note { display: none }");
        rules.end_sheet();
        rules.link("b.css");
        assert!(rules.begin_body(false));
        assert!(
            !rules.style_for("p class=\"note\"").hides(),
            "later staged b.css must keep its ordinal after `<style>`"
        );
    }

    #[test]
    fn function_braces_inside_custom_property_stay_inside_declaration() {
        let mut buf = vec![0u8; 4096];
        let r = loaded(
            &mut buf,
            "p { --example: fn({} font-style: italic; sample); } \
             .nested { span { font-style: italic } font-weight: bold }",
            5,
        );
        assert_eq!(r.style_for("p").italic(), None);
        assert_eq!(r.style_for("p class=\"nested\"").italic(), None);
        assert_eq!(r.style_for("p class=\"nested\"").bold(), Some(true));
        assert_eq!(r.style_for("span").italic(), None);
    }

    #[test]
    fn important_bare_tag_margins_and_indent_survive_normal_class_overrides() {
        let mut buf = vec![0u8; 4096];
        let r = loaded(
            &mut buf,
            "p { margin-top: 2em !important; text-indent: 0 !important } \
             .note { margin-top: 0; text-indent: 1em }",
            5,
        );
        let style = r.style_for("p class=\"note\"");
        assert_eq!(style.margin_before(), Some(CssMargin::Paragraph));
        assert_eq!(style.unindented(), None);

        let mut inline = StyleCascade::default();
        sheet_declarations("margin-top: 0; text-indent: 1em", |decl| {
            inline.apply(&decl)
        });
        let merged = style.overlay(cascade_style(&inline));
        assert_eq!(merged.margin_before(), Some(CssMargin::Paragraph));
        assert_eq!(merged.unindented(), None);
    }

    #[test]
    fn bom_before_whitespace_or_comment_does_not_drop_first_rule() {
        let mut buf = vec![0u8; 4096];
        for sheet in [
            "\u{feff}\n.x { display: block }",
            "\u{feff}   \t\r\n.x { display: block }",
            "\u{feff}/* copyright */\n.x { display: block }",
            "\u{feff}@media print { .unused { display: none } }\n.x { display: block }",
        ] {
            let mut rules = CssRules::new(&mut buf);
            rules.begin_chapter(true);
            rules.link("a.css");
            rules.link("b.css");
            assert!(!rules.begin_body(true));
            rules.begin_load();
            rules.begin_linked_sheet(0);
            rules.feed(b".x { display: none }");
            rules.end_sheet();
            rules.begin_linked_sheet(1);
            for byte in sheet.as_bytes() {
                rules.feed(core::slice::from_ref(byte));
            }
            rules.end_sheet();
            rules.finish_load();
            rules.begin_chapter(false);
            rules.link("a.css");
            rules.link("b.css");
            assert!(rules.begin_body(false));
            assert!(
                !rules.style_for("p class=\"x\"").display_none(),
                "BOM sheet failed: {sheet:?}"
            );
        }

        // A non-BOM multi-byte sequence opening with 0xEF must preserve all bytes.
        let r = loaded(&mut buf, ".\u{ff01} { font-style: italic }", 1);
        assert_eq!(r.style_for("p class=\"\u{ff01}\"").italic(), Some(true));

        // Only one leading BOM is stripped at stylesheet start; a second stays in the selector.
        let r = loaded(&mut buf, "\u{feff}\u{feff}p { display: none }", 1);
        assert!(!r.style_for("p").display_none());
    }

    #[test]
    fn mismatched_brace_inside_function_does_not_end_rule_early() {
        let mut buf = vec![0u8; 4096];
        let r = loaded(
            &mut buf,
            "p { --x: fn(} .note { display: none }); } .real { font-style: italic }",
            2,
        );
        assert!(!r.style_for("p class=\"note\"").display_none());
        assert_eq!(r.style_for("p class=\"real\"").italic(), Some(true));
    }

    #[test]
    fn url_prefix_escapes_comments_quoted_url_delims_class_spaces_and_overruns_hold() {
        let mut buf = vec![0u8; 4096];
        let r = loaded(
            &mut buf,
            concat!(
                "p { --x: fn(#url(a(b)); display: none; y); } ",
                "p { --x: fn(@url(a(b)); display: none; y); } ",
                "p { --x: \\.url(a(b)); font-weight: bold; } ",
                "p.u6 { background: u\\000072 l(a}b); font-style: italic } ",
                "p.ucr { background: u\\000072\r\nl(a}b); font-weight: bold } ",
                "p.cmt { --x: \\61/* } */; font-style: italic } ",
                "p.esl { --x: \\2f* ; font-style: italic; */ } ",
                "p.qurl { --x: fn(url(\"x\"); display: none; y); } ",
                ".a { display: none } ",
            ),
            1,
        );
        assert!(!r.style_for("p").display_none());
        assert_eq!(r.style_for("p").bold(), Some(true));
        assert_eq!(r.style_for("p class=\"u6\"").italic(), Some(true));
        assert_eq!(r.style_for("p class=\"ucr\"").bold(), Some(true));
        assert_eq!(r.style_for("p class=\"cmt\"").italic(), Some(true));
        assert_eq!(r.style_for("p class=\"esl\"").italic(), Some(true));
        assert!(!r.style_for("p class=\"qurl\"").display_none());
        assert!(!r.style_for("p class=\"a&emsp;b\"").display_none());
        assert!(r.style_for("p class=\"a&#32;b\"").display_none());

        // An ignored emit error after an overrun must still roll back the sheet.
        let mut rules = CssRules::new(&mut buf);
        rules.begin_chapter(true);
        rules.link("a.css");
        assert!(!rules.begin_body(true));
        rules.begin_load();
        rules.begin_linked_sheet(0);
        let mut backup = [0u8; 4096];
        let res = rules.read_linked_sheet(5, &mut backup, |emit| {
            let _ = emit(b"p { display: none }");
            let _ = emit(b"     ");
            Ok(())
        });
        assert!(res.is_err());
        rules.finish_load();
        rules.begin_chapter(false);
        rules.link("a.css");
        assert!(rules.begin_body(false));
        assert!(!rules.style_for("p").display_none());
    }

    #[test]
    fn quoted_url_stays_open_across_escaped_crlf_and_chunk_boundaries() {
        let mut buf = vec![0u8; 4096];
        for css in [
            "p { background: url(\"a\\\r\nb\"); font-style: italic }",
            "p { background: url('a\\\r\nb'); font-style: italic }",
            "p { background: url(\"a\\\r\"); font-style: italic }",
        ] {
            for chunk_len in [css.len(), 1] {
                let mut rules = CssRules::new(&mut buf);
                rules.begin_chapter(true);
                for chunk in css.as_bytes().chunks(chunk_len) {
                    rules.feed(chunk);
                }
                rules.end_sheet();
                assert_eq!(
                    rules.style_for("p").italic(),
                    Some(true),
                    "escaped CRLF failed for {css:?} at chunk_len={chunk_len}"
                );
            }
        }

        for unescaped in [
            "p { background: url(\"a\nb\"); font-style: italic }",
            "p { background: url(\"a\rb\"); font-style: italic }",
        ] {
            let r = loaded(&mut buf, unescaped, 1);
            assert_eq!(
                r.style_for("p").italic(),
                None,
                "unescaped newline must close bad string: {unescaped:?}"
            );
        }
    }

    #[test]
    fn skipped_at_rules_and_nested_blocks_track_component_delimiters() {
        let mut buf = vec![0u8; 4096];
        for css in [
            "@media print { p { --x: fn(}); } .note { display: none } }",
            "@media print { p { --x: fn(url(\"a\")}); } .note { display: none } }",
            "div { p { --x: fn(}); } .note { display: none } }",
            "div { p { --x: [}]; } .note { display: none } }",
        ] {
            let r = loaded(&mut buf, css, 1);
            assert!(
                !r.style_for("p class=\"note\"").display_none(),
                "delimiter inside skipped block leaked out: {css}"
            );
        }

        let trailing = loaded(
            &mut buf,
            "@media print { p { --x: fn(}); } .note { display: none } } .real { font-weight: bold }",
            1,
        );
        assert!(!trailing.style_for("p class=\"note\"").display_none());
        assert_eq!(trailing.style_for("p class=\"real\"").bold(), Some(true));

        let deeply_nested_parens = "(".repeat(20);
        let overflow_skip = std::format!(
            "@media print {{ p {{ --x: {deeply_nested_parens}); }} }} .note {{ display: none }}"
        );
        let r = loaded(&mut buf, &overflow_skip, 1);
        assert!(!r.style_for("p class=\"note\"").display_none());
    }
}
