//! Shared reading-surface layout: page bounds, type metrics, styled-text
//! measurement, and line wrapping. This is the "reader page plan" seam:
//! firmware reading views, cache building, and host preview tooling must
//! all agree on these numbers and this wrap behavior, so they live here.
//!
//! Measurement is incremental: width accumulates per character instead of
//! re-measuring a whole candidate line per word, which keeps wrapping O(n)
//! in text length.

use display::fb::{FbFrame, Framebuffer};
use display::font::{
    draw_text, family_weighted, fixed_ceil, fixed_round, measure_text, style_from_marker_code,
    BitmapFont, FontSize, FontStyle, LineSpacing, Margins, TypeSettings, STYLE_MARKER,
};
use display::gray::{gray_weighted, Face, TextPen};
use proto::cache::{BlockRecord, PageRecord};
use proto::image::fit_inside;
use proto::image::token::{decode_image_token, inline_pieces, InlineImageToken, InlinePiece};
use proto::text::{TextAlign, TextRole};

/// The reading page's text box: wrap edges and the vertical page walk
/// bounds. Landscape keeps the historical `READER_*` numbers; portrait
/// stands the panel's long axis upright, so lines wrap at the short axis
/// and pages run the full long axis. Pagination, cache building, and
/// drawing all read the box from the [`ReadingBlocks`] source, so a store
/// can never wrap under one box and paginate under another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageBox {
    pub left: i16,
    pub right: i16,
    pub top: i16,
    pub bottom: i16,
}

impl PageBox {
    pub const LANDSCAPE: Self = Self {
        left: READER_LEFT_X,
        right: READER_RIGHT_X,
        top: READER_PAGE_TOP,
        bottom: READER_PAGE_BOTTOM,
    };

    /// Portrait keeps the same insets as landscape — 8 from the wrap
    /// edges, 6 above, 23 clear of the footer — inside the upright frame,
    /// lifted by [`PORTRAIT_FOOTER_LIFT`] to clear the bottom bezel shadow.
    pub const PORTRAIT: Self = Self {
        left: 8,
        right: FbFrame::Portrait.width() as i16 - 8,
        top: 6,
        bottom: FbFrame::Portrait.height() as i16 - 23 - PORTRAIT_FOOTER_LIFT,
    };

    pub const fn for_portrait(portrait: bool) -> Self {
        if portrait {
            Self::PORTRAIT
        } else {
            Self::LANDSCAPE
        }
    }

    /// The text box for an orientation under the Margins setting. Both sides
    /// move in to [`Self::horizontal_inset`]. The top and bottom stay, so a
    /// page holds the same rows at every setting.
    pub const fn for_layout(portrait: bool, margins: Margins) -> Self {
        let frame = Self::for_portrait(portrait);
        let moved = Self::horizontal_inset(portrait, margins) - READER_LEFT_X;
        Self {
            left: frame.left + moved,
            right: frame.right - moved,
            ..frame
        }
    }

    /// Pixels from each side of the frame to the text, on every board.
    /// Portrait takes less than landscape, as its line is already short.
    pub const fn horizontal_inset(portrait: bool, margins: Margins) -> i16 {
        match (portrait, margins) {
            (_, Margins::Narrow) => READER_LEFT_X,
            (false, Margins::Book) => 40,
            (false, Margins::Wide) => 72,
            (true, Margins::Book) => 24,
            (true, Margins::Wide) => 40,
        }
    }

    /// This box widened back to the `Narrow` inset. Pictures are fitted to
    /// this column and drawn in it, so a decoded picture on the card stays
    /// valid when Margins changes. A wide picture runs into the margins.
    pub const fn frame_box(self) -> Self {
        let moved = self.left - READER_LEFT_X;
        Self {
            left: READER_LEFT_X,
            right: self.right + moved,
            ..self
        }
    }

    /// Left text edge for a role: block quotes indent into the page.
    pub const fn x_for(self, role: TextRole) -> i16 {
        if matches!(role, TextRole::BlockQuote) {
            self.left + 24
        } else {
            self.left
        }
    }
}

/// Narrow read model for the reader page plan: bounded block records,
/// their cached text, and pagination flags. Firmware's ReaderStore and
/// host-side fixtures both implement it, so pagination and page drawing
/// cannot drift between device and tools.
pub trait ReadingBlocks {
    fn block_count(&self) -> usize;
    /// Record at `index` while it is inside the live block range.
    fn block(&self, index: usize) -> Option<BlockRecord>;
    fn block_text(&self, index: usize) -> &str;
    fn block_style(&self, index: usize) -> FontStyle;
    fn page_break_before(&self, index: usize) -> bool;
    fn paragraph_end(&self, index: usize) -> bool;
    /// True when block `index` opens a paragraph: the block right after a
    /// paragraph end, and the very first block. Only the opening line of a
    /// Body paragraph takes the first-line indent. The default derives it
    /// from `paragraph_end`; a store that carries a half-finished paragraph
    /// into the next section overrides this with a persisted flag, so a
    /// carried continuation line is not mistaken for a fresh paragraph.
    fn paragraph_start(&self, index: usize) -> bool {
        index == 0 || self.paragraph_end(index.wrapping_sub(1))
    }
    /// Type settings the blocks were laid out under. Every height,
    /// pagination, and drawing call in this module reads them from the
    /// source, so a store can never paginate with one size and draw with
    /// another.
    fn type_settings(&self) -> TypeSettings {
        TypeSettings::DEFAULT
    }
    /// The page box the blocks were laid out into. Reads like
    /// `type_settings`: heights, pagination, and drawing all follow the
    /// source's box, which changes with the orientation setting.
    fn page_box(&self) -> PageBox {
        PageBox::LANDSCAPE
    }
}

pub struct ReaderDrawableBlock<'a> {
    pub record: BlockRecord,
    pub text: &'a str,
    /// The baseline of the block's first line.
    pub y: i16,
    pub advance: i16,
    pub style: FontStyle,
    pub font: &'static BitmapFont,
    /// First-line indent for the block's opening line; 0 for continuation
    /// lines, headings, and centered text.
    pub indent: i16,
    pub paragraph_end: bool,
    /// Present for an image block, whose text is an image token rather
    /// than a line: draw the image here instead of the text.
    pub image: Option<ReaderImage<'a>>,
}

/// Where an image goes on the page: an image block's, or one inside a line
/// (with no alt, and its bottom row just above the line's baseline).
#[derive(Clone, Copy)]
pub struct ReaderImage<'a> {
    /// Top-left corner, in the drawing frame. A block's image is centred in
    /// the column and starts [`image_top_gap`] rows into its block.
    pub x: i16,
    pub y: i16,
    /// The fitted size layout reserved, which the decoder must emit
    /// exactly: never fit it again.
    pub width: u16,
    pub height: u16,
    /// The image's entry in the book's image index; `None` when the block's
    /// token cannot be read, which only damage to the cache can cause.
    pub slot: Option<u16>,
    /// Alt text, already cleaned; may be empty.
    pub alt: &'a str,
    /// The face the alt text draws in when the image cannot be shown: the
    /// body's italic, as the alt-text placeholder always was.
    pub alt_font: &'static BitmapFont,
}

/// Most rows [`image_top_gap`] keeps, whatever the type settings.
pub const IMAGE_TOP_GAP_MAX: i16 = 10;
/// Most rows [`image_bottom_gap`] keeps, whatever the type settings.
pub const IMAGE_BOTTOM_GAP_MAX: i16 = 5;
/// Rows of a page an image is fitted to leave free: both gaps at their
/// largest. Fitting against these rather than the current settings' gaps
/// makes the fitted size depend only on the page box, so it survives every
/// type change, and an image block always fits a page whatever the type.
pub const IMAGE_GAPS_MAX: i16 = IMAGE_TOP_GAP_MAX + IMAGE_BOTTOM_GAP_MAX;

/// White rows above an image: the body face's descent, plus one clear row,
/// so the line above's descenders never touch it. Text draws its baseline
/// at the bottom of its slot and its descenders spill into the next block,
/// which an image block's gap absorbs.
pub fn image_top_gap(settings: TypeSettings) -> i16 {
    let font = body_font(settings, FontStyle::Regular);
    (i16::from(font.line_height) - i16::from(font.baseline) + 1).clamp(1, IMAGE_TOP_GAP_MAX)
}

/// White rows below an image, so the next line's tallest glyph clears it by
/// a row. A line's ink can stand taller than its advance: capitals with
/// stacked marks (Vietnamese Ẳ, Ṍ) reach above the faces' own ascent, and
/// at the tighter spacings accented capitals (É, Å) reach the slot above.
/// Body lines have the smallest advance of any role, so they set the gap.
pub fn image_bottom_gap(settings: TypeSettings) -> i16 {
    IMAGE_BOTTOM_GAPS[settings.size as usize][settings.spacing as usize]
}

/// [`image_bottom_gap`] for every size (rows) and spacing (columns), worked
/// out at compile time. Worked out per block, the advances it needs became
/// lookup tables, which the ESP32-C3 build keeps in RAM.
const IMAGE_BOTTOM_GAPS: [[i16; 3]; 3] = {
    let sizes = [FontSize::Small, FontSize::Medium, FontSize::Large];
    let spacings = [
        LineSpacing::Compact,
        LineSpacing::Normal,
        LineSpacing::Relaxed,
    ];
    let mut gaps = [[0; 3]; 3];
    let mut size = 0;
    while size < sizes.len() {
        let reach = tallest_ink_above_baseline(sizes[size]) + 1;
        let mut spacing = 0;
        while spacing < spacings.len() {
            let gap = reach - body_line_advance(sizes[size], spacings[spacing]);
            gaps[size][spacing] = if gap < 0 {
                0
            } else if gap > IMAGE_BOTTOM_GAP_MAX {
                IMAGE_BOTTOM_GAP_MAX
            } else {
                gap
            };
            spacing += 1;
        }
        size += 1;
    }
    gaps
};

/// Rows the tallest glyph of any built-in body face reaches above its
/// baseline, at each size, across families, weights and styles. The
/// Vietnamese stacked marks set it. A test checks it against every glyph.
const fn tallest_ink_above_baseline(size: FontSize) -> i16 {
    match size {
        FontSize::Small => 24,
        FontSize::Medium => 28,
        FontSize::Large => 33,
    }
}

/// The size an image of `src_w × src_h` shows at in `page_box`: as large
/// as fits the column and the page less [`IMAGE_GAPS_MAX`], keeping its
/// shape, and never larger than the source. So an image block is never
/// taller than a page, and pagination cannot stall on one.
///
/// The column is the frame's ([`PageBox::frame_box`]), so the size is the
/// same at every Margins setting.
///
/// Layout calls this once per image and orientation, stores the result in
/// the block (height in the record, width in its token), and the decoder
/// emits exactly that size.
pub fn fit_image(page_box: PageBox, src_w: u32, src_h: u32) -> (u16, u16) {
    let page_box = page_box.frame_box();
    let column = (page_box.right - page_box.left).max(1) as u32;
    let rows = (page_box.bottom - page_box.top - IMAGE_GAPS_MAX).max(1) as u32;
    let (width, height) = fit_inside(src_w, src_h, column, rows);
    // Both fit the page box, so both fit u16.
    (width as u16, height as u16)
}

/// Tallest an image inside a line is shown, whatever the type settings, so
/// an image decodes at one size per orientation however the reader sets
/// type. A symbol in a sentence keeps its own size; a drop cap becomes a
/// large initial.
pub const INLINE_IMAGE_MAX_HEIGHT: u16 = 64;

/// Tallest an image may stand alone in a paragraph, in either orientation,
/// and still go inside a line when its paragraph has text: twice the
/// inline cap. Symbols and drop caps are well under it; a taller image is
/// an illustration (a plate with a caption beside it, say), which stays a
/// block and ends the paragraph around it rather than shrink to a line.
pub const INLINE_IMAGE_MAX_BLOCK_HEIGHT: u16 = 2 * INLINE_IMAGE_MAX_HEIGHT;

/// Whether an image of `src_w × src_h` may go inside a line: its block
/// size is no taller than [`INLINE_IMAGE_MAX_BLOCK_HEIGHT`] in either page
/// box, so every orientation decides the same and decodes it at one size.
pub fn fits_inline(src_w: u32, src_h: u32) -> bool {
    [PageBox::LANDSCAPE, PageBox::PORTRAIT]
        .into_iter()
        .all(|page_box| fit_image(page_box, src_w, src_h).1 <= INLINE_IMAGE_MAX_BLOCK_HEIGHT)
}

/// Columns of the page box an inline image may not use: the widest
/// first-line indent (the large size's), which takes more than a block
/// quote's 24, and the wrap margin. So an inline image always fits the
/// line it starts, whichever line that is.
const INLINE_IMAGE_INSET: i16 = 34 + READER_WRAP_SAFETY;
const _: () = assert!(INLINE_IMAGE_INSET - READER_WRAP_SAFETY >= 24);

/// The size an image of `src_w × src_h` shows at inside a line in
/// `page_box`: as large as fits [`INLINE_IMAGE_MAX_HEIGHT`] and the
/// narrowest line, keeping its shape, and never larger than the source.
/// Like [`fit_image`], it depends only on the page box.
pub fn fit_inline_image(page_box: PageBox, src_w: u32, src_h: u32) -> (u16, u16) {
    // Size inline images by the frame column. An image wider than a
    // margined text line stands alone and runs into the right margin.
    let page_box = page_box.frame_box();
    let column = (page_box.right - page_box.left - INLINE_IMAGE_INSET).max(1) as u32;
    let (width, height) = fit_inside(src_w, src_h, column, u32::from(INLINE_IMAGE_MAX_HEIGHT));
    (width as u16, height as u16)
}

/// Rows a line's tallest inline image takes, as its record says, and never
/// more than [`INLINE_IMAGE_MAX_HEIGHT`] even when a damaged record says
/// otherwise.
fn inline_rows(record: BlockRecord) -> i16 {
    record.inline_image_height().min(INLINE_IMAGE_MAX_HEIGHT) as i16
}

/// Rows from the top of a line holding inline images down to its baseline:
/// the line advance, or the tallest image with the block images' top gap
/// above it when that is more, so the line above's descenders clear it by a
/// row. Below the baseline the line keeps [`image_bottom_gap`] for the line
/// below's tallest marks.
pub fn inline_line_ascent(settings: TypeSettings, record: BlockRecord) -> i16 {
    line_advance(settings, record.role).max(image_top_gap(settings) + inline_rows(record))
}

/// Rows an image block's image takes: its recorded height, which layout
/// fitted to the page box, and never more than [`fit_image`] can give even
/// when a damaged record says otherwise. So with its gaps the block fits a
/// page, and its rect never passes the page box.
fn image_rows(page_box: PageBox, record: BlockRecord) -> i16 {
    let most = (page_box.bottom - page_box.top - IMAGE_GAPS_MAX).max(1);
    i16::try_from(record.image_height).map_or(most, |rows| rows.min(most))
}

pub fn block_height(source: &impl ReadingBlocks, index: usize) -> i16 {
    let Some(record) = source.block(index) else {
        return 0;
    };
    let settings = source.type_settings();
    if record.is_image() {
        return image_top_gap(settings)
            + image_rows(source.page_box(), record)
            + image_bottom_gap(settings)
            + paragraph_gap_after(source, index);
    }
    if record.has_inline_images() {
        return inline_line_ascent(settings, record)
            + image_bottom_gap(settings)
            + paragraph_gap_after(source, index);
    }
    let advance = line_advance(settings, record.role);
    let height = if record.line_count == 1 {
        advance
    } else {
        wrapped_block_height(
            body_font(settings, source.block_style(index)),
            source.block_text(index),
            record.role,
            record.align,
            advance,
            block_first_line_indent(source, index),
            source.page_box(),
        )
    };
    height + paragraph_gap_after(source, index)
}

/// The two heights a block contributes, measured once: the gapped height
/// the walk advances by, and the ink height charged against the page edge.
/// Every place that decides whether a block fits its page reads this pair,
/// the incremental cursor, the two full walks, and the renderer's clip, so
/// they cannot disagree about where a page ends.
fn block_heights(source: &impl ReadingBlocks, index: usize) -> (i16, i16) {
    let height = block_height(source, index);
    (height, height - paragraph_gap_after(source, index))
}

/// Block height without the trailing paragraph gap: the rows the block's
/// own ink occupies. Pagination charges this against the page edge, the
/// gap only separates blocks that share a page, while the walk still
/// advances by the gapped height.
pub fn block_ink_height(source: &impl ReadingBlocks, index: usize) -> i16 {
    block_heights(source, index).1
}

pub fn paragraph_gap_after(source: &impl ReadingBlocks, index: usize) -> i16 {
    if source.paragraph_end(index) {
        paragraph_gap(
            source
                .block(index)
                .map(|record| record.role)
                .unwrap_or(TextRole::Body),
        )
    } else {
        0
    }
}

/// Count the pages the loaded blocks paginate into. Driven through the
/// same [`PageIndexCursor`] the cache build advances, so a count taken here
/// and a page index written to the card come from one decision. An empty
/// source still reads as one blank page.
pub fn paginate_block_pages(source: &impl ReadingBlocks) -> usize {
    let mut cursor = PageIndexCursor::start(source.page_box());
    let mut pages = 0usize;
    for index in 0..source.block_count() {
        if cursor.place_next_block(source, index).opens_page() || pages == 0 {
            pages += 1;
        }
    }
    pages.max(1)
}

/// Walk the blocks until `page_index` and return its page record, through
/// the same cursor as [`paginate_block_pages`]. A `page_index` past the end
/// answers with the last page.
pub fn page_record_at(source: &impl ReadingBlocks, page_index: usize) -> PageRecord {
    let mut cursor = PageIndexCursor::start(source.page_box());
    let mut page = 0usize;
    let mut current = PageRecord {
        first_block: 0,
        block_count: 0,
    };
    for index in 0..source.block_count() {
        if let BlockPlacement::NewPage { pulled } = cursor.place_next_block(source, index) {
            // The page that closes gives up the blocks the new one takes.
            current.block_count = current.block_count.saturating_sub(pulled);
            if page == page_index {
                return current;
            }
            page += 1;
            current = PageRecord {
                first_block: (index as u16).saturating_sub(pulled),
                block_count: pulled,
            };
        }
        current.block_count += 1;
    }
    current
}

/// Where an appended block lands in the page index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockPlacement {
    /// The block joins the page in progress (or opens the very first page).
    SamePage,
    /// The block opens a new page. The `pulled` blocks before it leave the
    /// page that closes and open the new one, so a paragraph or a heading
    /// is not stranded at the break ([`PageIndexCursor`]).
    NewPage { pulled: u16 },
}

impl BlockPlacement {
    /// Whether the block opened a new page.
    pub const fn opens_page(self) -> bool {
        matches!(self, Self::NewPage { .. })
    }
}

/// Incremental page-index cursor: the running state of the firmware's
/// `rebuild_page_index` walk, advanced one block at a time as the cache
/// build appends lines. A line costs O(1).
///
/// The page-edge rule is the renderer's: a block opens a new page when its
/// ink would cross the bottom of the box, or it demands a break, and the
/// page already holds something. The trailing paragraph gap is not ink. It
/// separates blocks that share a page and is charged only when the walk
/// advances, so a heading whose rows fit stays on the page even when its
/// gap would not. This is the same test `for_each_drawable_block` applies
/// when it clips a page, which is what makes a page record drawable.
///
/// A block that overflows may take blocks from the end of the page along
/// ([`BlockPlacement::NewPage`]), so the page that closes ends early:
///
/// - Orphan: the block continues a paragraph whose opening line is the
///   last on the page. That line moves too.
/// - Widow: the block is a paragraph's last line. The line before it moves
///   too, unless that would leave the paragraph's opening line alone.
/// - Stranded heading: heading lines at the end of the page, after those
///   moves, go with the text they introduce.
///
/// The moved blocks and the new one must fit a fresh page, and the page
/// that closes must keep a block that is not a heading. A forced break
/// moves nothing. Only single lines count as paragraph lines.
///
/// The decision reads the blocks up to the one placed and not later ones.
/// A page is therefore final once the next page opens, so the build can
/// seal a section at a page boundary.
///
/// Invariant: driving [`Self::place_next_block`] over blocks `0..n` and
/// mirroring each placement with [`apply_block_placement`] yields page
/// records bit-identical to [`paginate_block_pages`] and [`page_record_at`],
/// which run this same cursor, and to the lookahead walk in the tests
/// below, which does not. Page records persist into section files, so any
/// divergence is silent cache corruption. The host tests check every
/// prefix, retroactive paragraph-end marks, and capacity overflow.
#[derive(Clone, Copy, Debug)]
pub struct PageIndexCursor {
    y: i16,
    /// Blocks on the page in progress.
    page_blocks: u16,
    /// `y` and `page_blocks` before the most recent placement, kept with
    /// that placement so a late change to the block can place it again.
    before: (i16, u16),
    last: BlockPlacement,
}

impl PageIndexCursor {
    /// A cursor over an empty block set laid into `page_box`.
    pub const fn start(page_box: PageBox) -> Self {
        Self {
            y: page_box.top,
            page_blocks: 0,
            before: (page_box.top, 0),
            last: BlockPlacement::SamePage,
        }
    }

    /// Place the block just appended at `index` (which must be the last
    /// block, placed exactly once, in order). A block starts a new page
    /// when its ink overflows the page or it demands a break, and the page
    /// already has content; the cursor then advances by the gapped height.
    pub fn place_next_block(
        &mut self,
        source: &impl ReadingBlocks,
        index: usize,
    ) -> BlockPlacement {
        let PageBox { top, bottom, .. } = source.page_box();
        self.before = (self.y, self.page_blocks);
        let (height, ink) = block_heights(source, index);
        let forced = source.page_break_before(index);
        let placement = if (self.y + ink > bottom || forced) && self.y > top {
            let pulled = if forced {
                0
            } else {
                blocks_pulled_along(source, index, usize::from(self.page_blocks))
            };
            self.y = top;
            for moved in index - pulled..index {
                self.y += block_heights(source, moved).0;
            }
            // Bounded by `page_blocks`, a `u16`.
            self.page_blocks = pulled as u16;
            BlockPlacement::NewPage {
                pulled: pulled as u16,
            }
        } else {
            BlockPlacement::SamePage
        };
        self.y += height;
        self.page_blocks = self.page_blocks.saturating_add(1);
        self.last = placement;
        placement
    }

    /// Place the last block again after a late paragraph-end mark, and
    /// answer whether the placement changed. The mark adds a gap, which
    /// moves `y`, and can make the block a widow, which pulls a line along.
    /// On a change the caller must rebuild its page records.
    pub fn replace_last_block(&mut self, source: &impl ReadingBlocks, index: usize) -> bool {
        let was = self.last;
        (self.y, self.page_blocks) = self.before;
        self.place_next_block(source, index) != was
    }
}

/// Whether block `index` is one wrapped line of running text.
fn is_paragraph_line(source: &impl ReadingBlocks, index: usize) -> bool {
    source.block(index).is_some_and(|record| {
        matches!(record.role, TextRole::Body | TextRole::BlockQuote)
            && !record.is_image()
            && record.line_count == 1
    })
}

/// Whether block `index` opens its paragraph. This checks where the last
/// paragraph ended, because [`ReadingBlocks::paragraph_start`] only says
/// whether the line takes an indent.
fn opens_paragraph(source: &impl ReadingBlocks, index: usize) -> bool {
    index == 0 || source.paragraph_end(index - 1)
}

fn is_heading_block(source: &impl ReadingBlocks, index: usize) -> bool {
    source.block(index).is_some_and(|record| {
        matches!(
            record.role,
            TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3
        )
    })
}

/// How many blocks from the end of the page in progress go to the new page
/// that block `index` opens by overflowing, under the rules on
/// [`PageIndexCursor`]. The page holds the `on_page` blocks before `index`.
fn blocks_pulled_along(source: &impl ReadingBlocks, index: usize, on_page: usize) -> usize {
    let first = index.saturating_sub(on_page);
    let mut start = index;
    if index > first
        && is_paragraph_line(source, index)
        && is_paragraph_line(source, index - 1)
        && source.block(index).map(|record| record.role)
            == source.block(index - 1).map(|record| record.role)
        && !source.paragraph_end(index - 1)
    {
        let previous = index - 1;
        let orphan = opens_paragraph(source, previous);
        let widow =
            source.paragraph_end(index) && previous > 0 && !opens_paragraph(source, previous - 1);
        if orphan || widow {
            start = previous;
        }
    }
    while start > first && is_heading_block(source, start - 1) {
        start -= 1;
    }
    if start == first || start == index {
        return 0;
    }
    let PageBox { top, bottom, .. } = source.page_box();
    let mut y = top;
    for moved in start..index {
        y = y.saturating_add(block_heights(source, moved).0);
    }
    if y.saturating_add(block_heights(source, index).1) > bottom {
        return 0;
    }
    index - start
}

/// Mirror one [`PageIndexCursor`] placement into bounded page-record
/// arrays. Records past `pages.len()` are dropped and `overflowed` latches,
/// so later blocks do not grow an unrelated record. `spine_of` returns a
/// block's spine. This function calls it for the block that opens a page.
pub fn apply_block_placement(
    placement: BlockPlacement,
    index: usize,
    spine_of: impl Fn(usize) -> u16,
    pages: &mut [PageRecord],
    page_spine: &mut [u16],
    page_count: &mut usize,
    overflowed: &mut bool,
) {
    let pulled = match placement {
        BlockPlacement::SamePage if *page_count > 0 => {
            if !*overflowed {
                pages[*page_count - 1].block_count += 1;
            }
            return;
        }
        BlockPlacement::SamePage => 0,
        BlockPlacement::NewPage { pulled } => pulled,
    };
    if *overflowed {
        // The page that closes is past the recorded pages too.
        return;
    }
    if let Some(closing) = page_count.checked_sub(1) {
        pages[closing].block_count = pages[closing].block_count.saturating_sub(pulled);
    }
    if *page_count >= pages.len() {
        *overflowed = true;
        return;
    }
    let first = index.saturating_sub(usize::from(pulled));
    pages[*page_count] = PageRecord {
        first_block: first as u16,
        block_count: pulled + 1,
    };
    page_spine[*page_count] = spine_of(first);
    *page_count += 1;
}

pub fn for_each_drawable_block(
    source: &impl ReadingBlocks,
    page: PageRecord,
    mut visit: impl FnMut(ReaderDrawableBlock<'_>) -> bool,
) {
    let settings = source.type_settings();
    let page_box = source.page_box();
    let mut y = page_box.top;
    for offset in 0..page.block_count as usize {
        let index = page.first_block as usize + offset;
        let Some(record) = source.block(index) else {
            break;
        };
        let text = source.block_text(index);
        let advance = line_advance(settings, record.role);
        let style = source.block_style(index);
        let (height, ink) = block_heights(source, index);
        if y + ink > page_box.bottom && y > page_box.top {
            break;
        }
        let image = record
            .is_image()
            .then(|| place_image(settings, page_box, y, record, text));
        let baseline = if record.has_inline_images() {
            y + inline_line_ascent(settings, record)
        } else {
            y + advance
        };
        if !visit(ReaderDrawableBlock {
            record,
            text,
            y: baseline,
            advance,
            style,
            font: body_font(settings, style),
            indent: block_first_line_indent(source, index),
            paragraph_end: source.paragraph_end(index),
            image,
        }) {
            break;
        }
        y += height;
    }
}

/// Whether `page` holds an image block or a line with images inside it,
/// the only blocks that need more than RAM to draw: their pixels are on
/// the card.
pub fn page_has_images(source: &impl ReadingBlocks, page: PageRecord) -> bool {
    (0..page.block_count as usize).any(|offset| {
        source
            .block(page.first_block as usize + offset)
            .is_some_and(|record| record.is_image() || record.has_inline_images())
    })
}

/// Whether `page` holds an image block: an illustration on its own, not
/// an image inside a line of text.
pub fn page_has_image_blocks(source: &impl ReadingBlocks, page: PageRecord) -> bool {
    (0..page.block_count as usize).any(|offset| {
        source
            .block(page.first_block as usize + offset)
            .is_some_and(|record| record.is_image())
    })
}

/// Calls `visit` with every image `page` shows, block images and the images
/// inside its lines, in reading order: its slot and the size it draws at.
/// Stops when `visit` returns false. Measures no text.
pub fn for_each_page_image(
    source: &impl ReadingBlocks,
    page: PageRecord,
    mut visit: impl FnMut(u16, u16, u16) -> bool,
) {
    let frame_box = source.page_box().frame_box();
    let column = (frame_box.right - frame_box.left).max(0) as u16;
    for_each_drawable_block(source, page, |block| {
        if let Some(image) = block.image {
            return image
                .slot
                .is_none_or(|slot| visit(slot, image.width, image.height));
        }
        if !block.record.has_inline_images() {
            return true;
        }
        let rows = inline_rows(block.record) as u16;
        inline_pieces(block.text).all(|piece| match piece {
            InlinePiece::Image(token) => {
                let (width, height) = inline_image_size(token, column, rows);
                visit(token.slot, width, height)
            }
            InlinePiece::Text(_) => true,
        })
    });
}

/// The size an inline image draws at: its token's, kept inside the column
/// and the line's recorded height, which only a damaged section can
/// exceed.
fn inline_image_size(token: InlineImageToken, column: u16, rows: u16) -> (u16, u16) {
    (token.width.min(column), token.height.min(rows))
}

/// An image block's image, for a block starting at row `top`: centred in
/// the frame column ([`PageBox::frame_box`]) by the width its token
/// records, below the top gap.
fn place_image<'a>(
    settings: TypeSettings,
    page_box: PageBox,
    top: i16,
    record: BlockRecord,
    text: &'a str,
) -> ReaderImage<'a> {
    let frame_box = page_box.frame_box();
    let column = (frame_box.right - frame_box.left).max(0) as u16;
    let token = decode_image_token(text);
    let width = token.map_or(column, |token| token.width.min(column));
    ReaderImage {
        x: frame_box.left + ((column - width) / 2) as i16,
        y: top + image_top_gap(settings),
        width,
        height: image_rows(frame_box, record) as u16,
        slot: token.map(|token| token.slot),
        alt: token.map_or("", |token| token.alt),
        alt_font: body_font(settings, FontStyle::Italic),
    }
}

/// Draws an image that cannot be shown: its outline, with the alt text on
/// one line inside, cut to fit, when the box is tall enough for a line.
/// The image drawer to pass to [`draw_reading_page_body`] when there are
/// no image pixels to draw.
pub fn draw_image_placeholder(fb: &mut Framebuffer, image: &ReaderImage<'_>) {
    const INSET: i16 = 4;
    let (Ok(x), Ok(y)) = (u16::try_from(image.x), u16::try_from(image.y)) else {
        return;
    };
    display::render::stroke_rect(
        fb,
        display::Rect::new(x, y, image.width, image.height),
        false,
    );
    let font = image.alt_font;
    let room = i32::from(image.width) - 2 * i32::from(INSET);
    if image.alt.is_empty()
        || room <= 0
        || i32::from(image.height) < i32::from(font.line_height) + 2 * i32::from(INSET)
    {
        return;
    }
    let shown = crate::render::fit_text(font, image.alt, room as u16);
    let shown_width = measure_text(font, shown) as i16;
    let x = image.x + (image.width as i16 - shown_width) / 2;
    let baseline = image.y
        + (image.height as i16 - i16::from(font.line_height)) / 2
        + i16::from(font.baseline);
    draw_text(fb, font, shown, x, baseline, false);
}

/// Draw one page of reading-body blocks: the single rendering of cached
/// reader content shared by firmware views and host tooling.
///
/// Image blocks draw nothing themselves: `draw_image` is called with each
/// one's placement and draws whatever it has, the image's rows or
/// [`draw_image_placeholder`]. Images inside lines reach it the same way.
pub fn draw_reading_page_body(
    fb: &mut Framebuffer,
    source: &impl ReadingBlocks,
    page: PageRecord,
    draw_image: impl FnMut(&mut Framebuffer, &ReaderImage<'_>),
) {
    draw_reading_page_body_while(fb, source, page, draw_image, || true);
}

/// [`draw_reading_page_body`], asking `go_on` before each block (one line,
/// in the firmware's section caches) and stopping, the page half drawn, as
/// soon as it says no. False when it stopped. Lets a page drawn ahead of
/// need give way to a button press within a line's draw.
pub fn draw_reading_page_body_while(
    fb: &mut Framebuffer,
    source: &impl ReadingBlocks,
    page: PageRecord,
    mut draw_image: impl FnMut(&mut Framebuffer, &ReaderImage<'_>),
    mut go_on: impl FnMut() -> bool,
) -> bool {
    let settings = source.type_settings();
    let page_box = source.page_box();
    let mut finished = true;
    for_each_drawable_block(source, page, |block| {
        if !go_on() {
            finished = false;
            return false;
        }
        if let Some(image) = block.image {
            draw_image(fb, &image);
            return true;
        }
        if block.record.has_inline_images() {
            draw_inline_line(fb, source, &block, &mut draw_image);
            return true;
        }
        let role = block.record.role;
        match effective_align(block.record.align, settings) {
            TextAlign::Left => {
                let x = page_box.x_for(role);
                if block.record.line_count == 1 {
                    draw_styled_line(
                        fb,
                        settings,
                        block.text,
                        x + block.indent,
                        block.y,
                        block.style,
                    );
                } else {
                    draw_wrapped_literata(
                        fb,
                        block.font,
                        block.text,
                        x,
                        block.y,
                        page_box.right,
                        block.advance,
                        block.indent,
                    );
                }
            }
            TextAlign::Justify => {
                let x = page_box.x_for(role);
                if block.record.line_count == 1 {
                    if block.paragraph_end {
                        draw_styled_line(
                            fb,
                            settings,
                            block.text,
                            x + block.indent,
                            block.y,
                            block.style,
                        );
                    } else {
                        draw_justified_styled_line(
                            fb,
                            settings,
                            block.text,
                            x + block.indent,
                            block.y,
                            page_box.right,
                            block.style,
                        );
                    }
                } else {
                    draw_justified_wrapped_literata(
                        fb,
                        block.font,
                        block.text,
                        x,
                        block.y,
                        page_box.right,
                        block.advance,
                        block.indent,
                    );
                }
            }
            TextAlign::Right => {
                let left = page_box.x_for(role);
                if block.record.line_count == 1 {
                    let width = styled_text_ink_width(block.text, settings, block.style);
                    let x = (page_box.right - width).max(left);
                    draw_styled_line(fb, settings, block.text, x, block.y, block.style);
                } else {
                    // A book build stores one line to a block. A block of
                    // several lines has no right-aligned form and is set
                    // from the left.
                    draw_wrapped_literata(
                        fb,
                        block.font,
                        block.text,
                        left,
                        block.y,
                        page_box.right,
                        block.advance,
                        0,
                    );
                }
            }
            TextAlign::Center => {
                if block.record.line_count == 1 {
                    let width = styled_text_ink_width(block.text, settings, block.style)
                        .min(page_box.right - page_box.left);
                    let x = ((page_box.left + page_box.right - width) / 2).max(page_box.left);
                    draw_styled_line(fb, settings, block.text, x, block.y, block.style);
                } else {
                    draw_centered_wrapped_literata(
                        fb,
                        block.font,
                        block.text,
                        block.y,
                        page_box.right - page_box.left,
                        block.advance,
                    );
                }
            }
        };
        true
    });
    finished
}

/// What placing a line's inline images needs: the column, which no image
/// is drawn wider than, the line's recorded image height, which none is
/// drawn taller than (only a damaged section can say otherwise), and the
/// italic face for an image drawn as a placeholder.
#[derive(Clone, Copy)]
pub struct InlineImages {
    pub column: u16,
    /// The frame column's right edge. No image is drawn past it.
    pub right: i16,
    pub rows: u16,
    pub alt_font: &'static BitmapFont,
}

impl InlineImages {
    /// For a line whose record [`BlockRecord::has_inline_images`].
    pub fn for_line(source: &impl ReadingBlocks, record: BlockRecord) -> Self {
        let frame_box = source.page_box().frame_box();
        Self {
            column: (frame_box.right - frame_box.left).max(0) as u16,
            right: frame_box.right,
            rows: inline_rows(record) as u16,
            alt_font: body_font(source.type_settings(), FontStyle::Italic),
        }
    }

    /// The image `token` names, drawn from column `x` with its bottom row
    /// just above `baseline`, so it stands on the line as its text does.
    /// An image too wide for a line with side margins starts left of `x`,
    /// so it ends at the frame column's right edge.
    pub fn place(&self, token: InlineImageToken, x: i16, baseline: i16) -> ReaderImage<'static> {
        let (width, height) = inline_image_size(token, self.column, self.rows);
        ReaderImage {
            x: x.min(self.right.saturating_sub(width as i16)),
            y: baseline.saturating_sub(height as i16),
            width,
            height,
            slot: Some(token.slot),
            alt: "",
            alt_font: self.alt_font,
        }
    }
}

/// The natural width of a line holding inline images: its text measured as
/// [`styled_text_ink_width`] does, each image by its width. The line
/// builder measures a line the same way as it fills it.
pub fn inline_line_ink_width(text: &str, settings: TypeSettings, default_style: FontStyle) -> i16 {
    let mut cursor = StyledInkCursor::new(settings, default_style);
    for piece in inline_pieces(text) {
        match piece {
            InlinePiece::Text(run) => cursor.push_str(run),
            InlinePiece::Image(token) => cursor.push_object(token.width),
        }
    }
    cursor.width()
}

/// Draws a line that holds inline images at natural spacing from `x`, as
/// [`draw_styled_line`] draws one without: its runs of text on the
/// baseline, the style carrying on past each image, and each image handed
/// to `draw_image` where it stands. Returns the pen's column after it.
#[expect(clippy::too_many_arguments)] // Framebuffer, settings, images, text run, baseline coordinates, style, and image callback.
pub fn draw_inline_styled_line(
    fb: &mut Framebuffer,
    settings: TypeSettings,
    images: &InlineImages,
    text: &str,
    x: i16,
    baseline_y: i16,
    default_style: FontStyle,
    draw_image: &mut dyn FnMut(&mut Framebuffer, &ReaderImage<'_>),
) -> i16 {
    let mut pen = TextPen::new(x);
    let mut style = default_style;
    for piece in inline_pieces(text) {
        let run = match piece {
            InlinePiece::Image(token) => {
                let image = images.place(token, pen.x(), baseline_y);
                draw_image(fb, &image);
                pen.x_fp = pen.x_fp.saturating_add(i32::from(image.width) << 4);
                pen.break_pair();
                continue;
            }
            InlinePiece::Text(run) => run,
        };
        let mut chars = run.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    style = style_from_marker_code(code).unwrap_or(style);
                    pen.break_pair();
                }
                continue;
            }
            let face = body_face(fb, settings, style);
            pen.draw(fb, face, ch, baseline_y);
        }
    }
    pen.x()
}

/// [`draw_justified_styled_line`] for a line holding inline images: the
/// leftover width spreads over its inter-word spaces, an image counting as
/// a word, unless [`justify_inline_extra`] declines.
#[expect(clippy::too_many_arguments)] // Framebuffer, settings, images, text run, justified baseline span, style, and image callback.
pub fn draw_justified_inline_line(
    fb: &mut Framebuffer,
    settings: TypeSettings,
    images: &InlineImages,
    text: &str,
    x: i16,
    baseline_y: i16,
    right: i16,
    default_style: FontStyle,
    draw_image: &mut dyn FnMut(&mut Framebuffer, &ReaderImage<'_>),
) -> i16 {
    let gaps = justify_gap_count(text);
    let natural = inline_line_ink_width(text, settings, default_style);
    let overhang = hanging_overhang(text, settings, default_style);
    let Some(extra) = hung_justify_extra(
        justify_inline_extra(x, natural, right, gaps),
        x + natural,
        right,
        gaps,
        overhang,
    ) else {
        return draw_inline_styled_line(
            fb,
            settings,
            images,
            text,
            x,
            baseline_y,
            default_style,
            draw_image,
        );
    };
    if overhang > 0
        && rounded_styled_ink_right(text, settings, default_style, x, gaps, extra, Some(images))
            > right
    {
        return draw_fractional_justified_line(
            fb,
            text,
            |fb, style| body_face(fb, settings, style),
            default_style,
            x,
            baseline_y,
            gaps,
            extra,
            Some(images),
            draw_image,
        );
    }
    let per_gap = extra / gaps as i16;
    let mut remainder = extra % gaps as i16;
    let mut cursor_x = x;
    walk_styled_words(text, default_style, |step| {
        match step {
            StyledWordStep::Word(word, style) => {
                cursor_x = draw_inline_styled_line(
                    fb, settings, images, word, cursor_x, baseline_y, style, draw_image,
                );
            }
            StyledWordStep::Gap(style) => {
                cursor_x += measure_text(body_font(settings, style), " ") as i16 + per_gap;
                if remainder > 0 {
                    cursor_x += 1;
                    remainder -= 1;
                }
            }
        }
        true
    });
    cursor_x
}

/// Draws a line that holds inline images, aligned as its record says:
/// justified as a text line is, at natural spacing from the margin, or
/// centred. Out of line, so a page without them draws in the frame it
/// always had.
#[inline(never)]
fn draw_inline_line(
    fb: &mut Framebuffer,
    source: &impl ReadingBlocks,
    block: &ReaderDrawableBlock<'_>,
    draw_image: &mut dyn FnMut(&mut Framebuffer, &ReaderImage<'_>),
) {
    let settings = source.type_settings();
    let page_box = source.page_box();
    let images = InlineImages::for_line(source, block.record);
    let x = page_box.x_for(block.record.role) + block.indent;
    match effective_align(block.record.align, settings) {
        TextAlign::Justify if !block.paragraph_end => {
            draw_justified_inline_line(
                fb,
                settings,
                &images,
                block.text,
                x,
                block.y,
                page_box.right,
                block.style,
                draw_image,
            );
        }
        TextAlign::Left | TextAlign::Justify => {
            draw_inline_styled_line(
                fb,
                settings,
                &images,
                block.text,
                x,
                block.y,
                block.style,
                draw_image,
            );
        }
        TextAlign::Right => {
            let width = inline_line_ink_width(block.text, settings, block.style);
            draw_inline_styled_line(
                fb,
                settings,
                &images,
                block.text,
                (page_box.right - width).max(x),
                block.y,
                block.style,
                draw_image,
            );
        }
        TextAlign::Center => {
            let width = inline_line_ink_width(block.text, settings, block.style)
                .min(page_box.right - page_box.left);
            let x = ((page_box.left + page_box.right - width) / 2).max(page_box.left);
            draw_inline_styled_line(
                fb,
                settings,
                &images,
                block.text,
                x,
                block.y,
                block.style,
                draw_image,
            );
        }
    }
}

/// The apparatus progress rule shown beside the page counter while a book's
/// cache is still being built in the background.
const READING_PROGRESS_RULE_WIDTH: i16 = 100;

/// Draw the page-in-chapter counter that completes the reading surface.
/// Callers own the chapter-position calculation and formatting; this shared
/// seam owns the exact font, right inset, and panel-relative baseline.
pub fn draw_reading_page_counter(fb: &mut Framebuffer, label: &str) {
    draw_reading_page_counter_aligned(fb, label, false);
}

pub fn draw_reading_page_counter_aligned(fb: &mut Framebuffer, label: &str, left: bool) {
    draw_reading_page_counter_with_progress(fb, label, left, None);
}

/// The counter, with the background build's rule on its inner side when
/// `percent` says how far the build has got.
pub fn draw_reading_page_counter_with_progress(
    fb: &mut Framebuffer,
    label: &str,
    left: bool,
    percent: Option<u8>,
) {
    // Frame-relative, not panel-relative: the portrait page's footer sits
    // at the bottom of the upright frame, lifted clear of the short-edge
    // bezel shadow. Landscape frames keep the historical panel numbers.
    let font = display::font::literata_small(FontStyle::Regular);
    let frame_right = fb.frame_width() as i16 - 8;
    let portrait = fb.frame() == FbFrame::Portrait;
    let baseline = fb.frame_height() as i16 - 3 - if portrait { PORTRAIT_FOOTER_LIFT } else { 0 };
    let width = || measure_text(font, label) as i16;
    let x = if left {
        READER_LEFT_X + 16
    } else {
        frame_right - width() - 16
    };
    draw_text(fb, font, label, x, baseline, false);

    if let Some(percent) = percent {
        let rule_x = if left {
            x + width() + 16
        } else {
            x - 16 - READING_PROGRESS_RULE_WIDTH
        };
        crate::render::progress_rule(
            fb,
            rule_x,
            baseline - 4,
            READING_PROGRESS_RULE_WIDTH,
            u16::from(percent) * 10,
        );
    }
}

pub const READER_PAGE_TOP: i16 = 6;
/// Page-counter text baseline: as low as it goes without clipping (the
/// slash inks 2 rows below its baseline). Used by `fw::views` so the
/// footer's exact panel-relative position lives in one place instead of
/// being kept in sync by hand across crates.
pub const READER_FOOTER_BASELINE_Y: i16 = display::HEIGHT as i16 - 3;
/// Last permissible baseline row for body ink. Derived, not tuned: the
/// page counter's '/' ink starts 12 rows up from its baseline
/// (`READER_FOOTER_BASELINE_Y`), and the deepest body glyph reaches 7 rows
/// below its baseline (comma-below diacritics), so bottom - 3 - 12 - 7 - 1
/// keeps every possible descender a clear row away from the counter. On the
/// X4 this is the historical 457.
pub const READER_PAGE_BOTTOM: i16 = display::HEIGHT as i16 - 23;
/// Rows the portrait reading sheet covers when summoned. The portrait
/// reader reserves no space for it: the page and its footer use the full
/// frame height, and the sheet draws on top of the footer and bottom text
/// lines while it is up. Shallow because the portrait key strip names keys
/// with single 24px icons centered 24 rows up.
pub const PORTRAIT_READING_SHEET_HEIGHT: i16 = 48;
/// Rows the sheet's status line adds above its keys: the chapter, how far
/// through the book the page is, and the battery.
pub const PORTRAIT_READING_SHEET_STATUS_HEIGHT: i16 = 28;
/// Extra bottom inset in portrait so the page counter and last body line
/// clear the physical bezel shadow at the bottom short edge of the panel.
pub const PORTRAIT_FOOTER_LIFT: i16 = 8;
pub const READER_LEFT_X: i16 = 8;
/// Right text margin: 8 rows in from the panel's right edge (the X4's
/// historical 792). Panel-relative so the X3's narrower panel keeps the
/// same inset rather than letting body ink touch the edge.
pub const READER_RIGHT_X: i16 = display::WIDTH as i16 - 8;
pub const READER_WRAP_SAFETY: i16 = 4;
/// Version of the wrap rules and page constants in this module, and of the
/// cached section content keyed off it. Bump when layout changes for
/// unchanged type settings, or when the cache encoding changes so stale
/// sections rebuild. v8: chapters no longer truncate at the text budget and
/// style markers are stored only on run change. v9: intermediate sections
/// end on a whole page (the half-finished page carries into the next
/// section) so chunk seams no longer leave a short, half-empty page. v10:
/// the full chapter list is written to its own TOC.BIN at build time and
/// read on demand for the overview, so a long book's TOC is no longer capped
/// at 128; existing caches rebuild to produce that file. v11: the TOC.BIN
/// chapter-title budget grew 44->60 bytes (record 48->64), so the colophon
/// shows longer chapter names; existing caches rebuild to widen their records.
/// v12: Body paragraphs take a book-style first-line indent instead of an
/// inter-paragraph gap. The indent narrows each paragraph's opening line, so
/// wrap points and the persisted paragraph-start flag change; existing caches
/// rebuild.
/// v13: the Type Weight setting joins the layout config. Heavier (SemiBold)
/// body glyphs are wider than Regular, so wrap points change with weight;
/// existing caches rebuild on a weight change.
/// v14: the Font setting joins the layout config. The second family's advances
/// differ from Literata's at every size, so wrap points change with family;
/// existing caches rebuild on a family change.
/// v15: the second family changed from Bookerly to Merriweather. Its advances
/// differ, but the family bit (1) does not, so a version bump is what retires
/// any pagination cached under the old face. v16: font advances moved to 12.4
/// fixed point and generated kerning tables now affect line widths. v17:
/// family widened from one bit to two bits so the Custom slot cannot collide
/// with the version field. v18: the page box joins the layout config as a
/// portrait bit — the upright frame wraps at the short axis, so portrait
/// and landscape pagination cache separately. v19: the generated glyph boxes
/// come from the monochrome rasterization mode instead of the antialiased
/// one, so they contain the bitmap that is actually stored rather than
/// clipping it. Advances are unchanged, but `x_offset + width` moves on 737
/// of 49,802 renders, which is a wrap input; existing caches rebuild. v20:
/// the incremental cursor that builds the on-card page index charged a
/// block's gapped height against the page edge, while the full walks and
/// the renderer's clip charged its ink. A heading whose rows fit but whose
/// trailing gap did not was indexed a page late. The cursor now charges
/// ink, and indexes built by the gapped cursor retire.
/// v21: unknown style-marker codes retain the current face during ink
/// measurement; cached lines wrapped under the old Regular fallback retire.
/// v22: portrait footer and page bottom lifted 8px to clear the bottom bezel,
/// non-breaking spaces and HTML 4 entities preserved, and section boundaries
/// no longer flush unfinished lines mid-paragraph.
/// v23: justified prose hyphenates (patterns for English, the book's soft
/// hyphens and compound dashes everywhere), which moves line breaks throughout.
/// v24: a v23 build lost the space at the start of some styled runs and parser chunks;
/// retire those lines. v25: portrait footer lifted. v26: a justified line left ragged,
/// or a third hyphenated line in a row, has the lines around it broken again for the best fit.
/// v26 also builds front matter: the walk starts at the first spine item, not the text start.
/// v27: pattern breaks keep three letters each side and skip words under seven letters.
/// v28: images. A block record's bytes 10-11 carry `image_height`, an image
/// block's text is an image token and a line's text may carry inline image
/// tokens placed as unbreakable units; sections built with images as alt
/// text retire.
/// v29: the paragraph after a heading, a block quote or a scene break opens
/// flush left, so its first line wraps at the full measure and its
/// paragraph-start flag is clear. A page break takes along a paragraph's
/// lone opening or closing line and a heading at the foot of the page, so
/// page records move. Hanging punctuation moves no wrap point.
/// v30: a paragraph may be stored unindented (preformatted lines and
/// `text-indent: 0`), lines may be right aligned, a superscript digit the
/// face lacks measures as the raised digit drawn for it, not as `?`,
/// preformatted text bypasses prose cleanup, and inline images can start a
/// paragraph without an indent.
/// v31: merged v29 and v30, preserving centered scene-break
/// `paragraph_start` under `text-indent: 0` and retiring both branches'
/// earlier caches.
const READER_LAYOUT_VERSION: u16 = 31;

/// Panel-geometry salt folded into the version bits: wrap points and page
/// heights depend on the page box, so pagination cached on one panel must
/// read as stale on the other (an SD card can move between an X4 and an
/// X3). Zero on the X4's 800x480 keeps every existing cache valid; other
/// geometries claim a disjoint version band well clear of routine bumps.
/// (64, not the former 256 or 128: the config field gained the portrait
/// bit and then the alignment bit, so version + salt must stay under 128
/// to fit the u16.)
const PANEL_LAYOUT_SALT: u16 = if display::WIDTH == 800 && display::HEIGHT == 480 {
    0
} else {
    64
};

// Versions stay in bits 8..=12 (below 32), leaving bit 13 free for
// `suppress_images` and bit 14 (`PANEL_LAYOUT_SALT`) free for panel geometry.
const _: () = assert!(
    READER_LAYOUT_VERSION < 32
        && PANEL_LAYOUT_SALT & 32 == 0
        && READER_LAYOUT_VERSION + PANEL_LAYOUT_SALT < 128
);

/// Section cache layout config: the wrap-rule version plus the layout the
/// section was paginated under. Stored in cache headers; a mismatch on
/// load invalidates the cached pagination and rebuilds it. Bit layout:
/// spacing in bits 0-1 (a spacing change only re-walks heights, so the
/// load check masks these off), size in bits 2-3, weight in bit 4, family
/// in bits 5-6, portrait in bit 7, version in bits 8-12, suppress_images
/// in bit 13 (zero when images are laid out), panel salt in bit 14, and
/// left alignment in bit 15 (zero for justified, so caches built before the
/// setting existed stay valid). Size, weight, family, the page box, image
/// suppression, and alignment all change wrap points, so a change in any
/// forces a full rebuild. Side margins extend the config past these 16
/// bits: see [`reader_layout_config`].
// Compile-time check that type setting variants fit within their allotted bit widths.
const _: () = {
    const fn families() -> u16 {
        match display::font::FontFamily::Literata {
            display::font::FontFamily::Literata
            | display::font::FontFamily::Merriweather
            | display::font::FontFamily::Custom => 3,
        }
    }
    const fn weights() -> u16 {
        match display::font::FontWeight::Normal {
            display::font::FontWeight::Normal | display::font::FontWeight::Heavy => 2,
        }
    }
    const fn sizes() -> u16 {
        match FontSize::Small {
            FontSize::Small | FontSize::Medium | FontSize::Large => 3,
        }
    }
    const fn spacings() -> u16 {
        match LineSpacing::Compact {
            LineSpacing::Compact | LineSpacing::Normal | LineSpacing::Relaxed => 3,
        }
    }
    const fn margins() -> u16 {
        match Margins::Narrow {
            Margins::Narrow | Margins::Book | Margins::Wide => 3,
        }
    }
    assert!(spacings() <= 4, "line spacing has bits 0 and 1");
    assert!(
        sizes() <= 3,
        "size code 3 in bits 2 and 3 marks side margins"
    );
    assert!(weights() <= 2, "font weight has bit 4 alone");
    assert!(families() <= 4, "font family has bits 5 and 6");
    assert!(margins() <= 4, "margins have bits 16 and 17");
};

/// The size code a config with side margins carries in bits 2-3, where no
/// font size encodes. Firmware from before the Margins setting reads only
/// the low 16 bits, so it sees a size it does not have and rebuilds.
const MARGINS_SIZE_CODE: u32 = 3;

/// The layout a cache was paginated under, as its headers store it. The low
/// 16 bits are laid out as above. `Narrow` margins leave the high 16 zero,
/// as every header from before the setting has them. `Book` and `Wide` put
/// the margins in bits 16-17 and the size in bits 18-19.
pub fn reader_layout_config(settings: TypeSettings, portrait: bool) -> u32 {
    let (size, high) = match settings.margins {
        Margins::Narrow => (settings.size as u32, 0),
        margins => (
            MARGINS_SIZE_CODE,
            margins as u32 | ((settings.size as u32) << 2),
        ),
    };
    (high << 16)
        | ((settings.alignment as u32) << 15)
        | ((settings.suppress_images as u32) << 13)
        | (((READER_LAYOUT_VERSION + PANEL_LAYOUT_SALT) as u32) << 8)
        | ((portrait as u32) << 7)
        | ((settings.family as u32) << 5)
        | ((settings.weight as u32) << 4)
        | (size << 2)
        | settings.spacing as u32
}

/// Key identifying layout parameters that affect line wrapping: font size,
/// weight, family, screen orientation, paragraph alignment, and image
/// suppression.
///
/// Line spacing and layout version are omitted: spacing does not change line
/// wrapping, and version bumps invalidate cache headers directly.
///
/// Margins are omitted too. The key has no free bit, so every margin of a
/// layout shares its file names, and the header config tells them apart.
pub fn layout_key(settings: TypeSettings, portrait: bool) -> u8 {
    (settings.size as u8)
        | ((settings.weight as u8) << 2)
        | ((settings.family as u8) << 3)
        | ((portrait as u8) << 5)
        | ((settings.alignment as u8) << 6)
        | ((settings.suppress_images as u8) << 7)
}

/// The alignment a block lays out and draws with: text the book sets
/// justified follows the Alignment setting; every other alignment is the
/// book's own.
pub fn effective_align(align: TextAlign, settings: TypeSettings) -> TextAlign {
    match (align, settings.alignment) {
        (TextAlign::Justify, display::font::Alignment::Left) => TextAlign::Left,
        _ => align,
    }
}

/// The reading body face for the given settings and style run.
pub fn body_font(settings: TypeSettings, style: FontStyle) -> &'static BitmapFont {
    family_weighted(settings.family, settings.size, settings.weight, style)
}

/// [`body_font`] to draw with, in gray when `fb` can hold it.
fn body_face(fb: &Framebuffer, settings: TypeSettings, style: FontStyle) -> Face {
    Face {
        font: body_font(settings, style),
        gray: fb
            .can_hold_gray()
            .then(|| gray_weighted(settings.family, settings.size, settings.weight, style))
            .flatten(),
    }
}

/// Baseline-to-baseline advance. Body values per (size, spacing); H1/H2
/// carry extra lead. Medium/Normal runs 26 (130% leading) so the default
/// page grid closes at seventeen lines: 6 + 17*26 = 448 <= 457, where the
/// historical 27 left a dead row above the footer on every full page.
pub fn line_advance(settings: TypeSettings, role: TextRole) -> i16 {
    let body = body_line_advance(settings.size, settings.spacing);
    if matches!(role, TextRole::Heading1 | TextRole::Heading2) {
        body + 5
    } else {
        body
    }
}

/// A body line's advance: [`line_advance`] for `TextRole::Body`.
const fn body_line_advance(size: FontSize, spacing: LineSpacing) -> i16 {
    match (size, spacing) {
        (FontSize::Small, LineSpacing::Compact) => 22,
        (FontSize::Small, LineSpacing::Normal) => 24,
        (FontSize::Small, LineSpacing::Relaxed) => 28,
        (FontSize::Medium, LineSpacing::Compact) => 25,
        (FontSize::Medium, LineSpacing::Normal) => 26,
        (FontSize::Medium, LineSpacing::Relaxed) => 31,
        (FontSize::Large, LineSpacing::Compact) => 29,
        (FontSize::Large, LineSpacing::Normal) => 32,
        (FontSize::Large, LineSpacing::Relaxed) => 36,
    }
}

pub fn paragraph_gap(role: TextRole) -> i16 {
    match role {
        TextRole::Heading1 | TextRole::Heading2 => 10,
        TextRole::Heading3 => 6,
        TextRole::BlockQuote => 6,
        // Body paragraphs separate by their first-line indent, book-style,
        // rather than an inter-paragraph gap: the two together read as
        // redundant. See [`paragraph_indent`].
        TextRole::Body => 0,
    }
}

/// First-line paragraph indent, in pixels, scaled to the body size. This is
/// the book-style paragraph cue that replaces the inter-paragraph gap for
/// Body text (see [`paragraph_gap`]). Roughly 1.3em at each size.
pub fn paragraph_indent(size: FontSize) -> i16 {
    match size {
        FontSize::Small => 24,
        FontSize::Medium => 28,
        FontSize::Large => 34,
    }
}

/// Whether `text` is a scene break: a line of ornament and nothing else,
/// such as `* * *`, `***`, `---`, a lone dash or a fleuron. The rule is
/// general: at least one mark, and no letter or digit. Whitespace and
/// style markers do not count either way, and a line holding an inline
/// image is not a break.
pub fn is_scene_break_text(text: &str) -> bool {
    let mut marks = false;
    for piece in inline_pieces(text) {
        let InlinePiece::Text(run) = piece else {
            return false;
        };
        let mut chars = run.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                // The marker's code is a digit, and not text.
                chars.next();
            } else if ch.is_alphanumeric() {
                return false;
            } else if !ch.is_whitespace() {
                marks = true;
            }
        }
    }
    marks
}

/// Whether the body paragraph after block `index` opens flush left: the
/// block is a heading line, a block quote line, or a centered scene break
/// that is a paragraph of its own. The line builder asks this of the block
/// it stored last and clears the opening line's paragraph-start flag, so a
/// section's first block retains its stored indent decision.
pub fn suppresses_following_indent(source: &impl ReadingBlocks, index: usize) -> bool {
    let Some(record) = source.block(index) else {
        return false;
    };
    match record.role {
        TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3 | TextRole::BlockQuote => true,
        TextRole::Body => {
            record.align == TextAlign::Center
                && !record.is_image()
                && source.paragraph_end(index)
                && source.paragraph_start(index)
                && is_scene_break_text(source.block_text(index))
        }
    }
}

/// The first-line indent block `index` draws with, or 0 when it takes none:
/// non-Body roles, centered text, continuation lines of a paragraph that
/// wrapped or carried across a section boundary, and the paragraph after a
/// heading, a block quote or a scene break all stay flush left.
pub fn block_first_line_indent(source: &impl ReadingBlocks, index: usize) -> i16 {
    let Some(record) = source.block(index) else {
        return 0;
    };
    if matches!(record.role, TextRole::Body)
        && matches!(record.align, TextAlign::Left | TextAlign::Justify)
        && source.paragraph_start(index)
        && !(index > 0 && suppresses_following_indent(source, index - 1))
    {
        paragraph_indent(source.type_settings().size)
    } else {
        0
    }
}

pub fn reader_x_for(role: TextRole) -> i16 {
    PageBox::LANDSCAPE.x_for(role)
}

/// Running ink measurement: pen advance plus the rightmost inked edge,
/// which can exceed the advance for glyphs whose bitmap overhangs their
/// advance width (italics, some punctuation).
#[derive(Clone, Copy, Debug, Default)]
pub struct InkCursor {
    advance_fp: i32,
    right: i16,
    previous: Option<u16>,
}

impl InkCursor {
    pub const fn new() -> Self {
        Self {
            advance_fp: 0,
            right: 0,
            previous: None,
        }
    }

    #[inline]
    pub fn push_char(&mut self, font: &BitmapFont, ch: char) {
        let codepoint = if ch as u32 > u16::MAX as u32 {
            b'?' as u16
        } else {
            ch as u16
        };
        let (drawn, metric) = match font.metric(codepoint) {
            Some(metric) => (codepoint, metric),
            None => {
                let Some(metric) = font.metric(b'?' as u16) else {
                    self.advance_fp += 8 << 4;
                    self.right = self.right.max(fixed_ceil(self.advance_fp));
                    self.previous = Some(b'?' as u16);
                    return;
                };
                (b'?' as u16, metric)
            }
        };
        if let Some(left) = self.previous {
            self.advance_fp += font.kerning_adjust_fp(left, drawn) as i32;
        }
        let advance = fixed_round(self.advance_fp);
        let glyph_right = advance + metric.x_offset as i16 + metric.width as i16;
        self.right = self.right.max(glyph_right);
        self.advance_fp += metric.advance_fp as i32;
        self.previous = Some(drawn);
    }

    #[inline]
    pub fn reset_pair(&mut self) {
        self.previous = None;
    }

    /// An inline image `width` columns wide: it takes exactly its width
    /// and kerns with nothing.
    pub fn push_object(&mut self, width: u16) {
        let left = fixed_round(self.advance_fp);
        self.right = self.right.max(left.saturating_add(width as i16));
        self.advance_fp += i32::from(width) << 4;
        self.previous = None;
    }

    /// A word measured on its own, after what joins it to the glyph before
    /// ([`InkPiece::join_fp`]): the same as pushing the join's space and the
    /// word's glyphs one by one.
    pub fn push_piece(&mut self, join_fp: i32, piece: &InkPiece) {
        let end = self.advance_fp + join_fp + piece.advance_fp;
        if piece.inked {
            self.right = self.right.max(piece.right(end));
        }
        self.advance_fp = end;
        if piece.last.is_some() {
            self.previous = piece.last;
        }
    }

    /// The last glyph pushed, which kerns with the next.
    pub fn previous(&self) -> Option<u16> {
        self.previous
    }

    /// [`InkCursor::push_char`], also measuring the glyph onto `piece` (a
    /// word measured on its own) with the same lookups: within the word
    /// the piece kerns against the same glyph the cursor does.
    #[inline]
    fn push_char_measuring(&mut self, font: &BitmapFont, ch: char, piece: &mut InkPiece) {
        let codepoint = if ch as u32 > u16::MAX as u32 {
            b'?' as u16
        } else {
            ch as u16
        };
        let (drawn, metric) = match font.metric(codepoint) {
            Some(metric) => (codepoint, metric),
            None => {
                let Some(metric) = font.metric(b'?' as u16) else {
                    self.advance_fp += 8 << 4;
                    self.right = self.right.max(fixed_ceil(self.advance_fp));
                    self.previous = Some(b'?' as u16);
                    piece.push_fallback();
                    return;
                };
                (b'?' as u16, metric)
            }
        };
        if let Some(left) = self.previous {
            let kerning = font.kerning_adjust_fp(left, drawn) as i32;
            self.advance_fp += kerning;
            if piece.last.is_some() {
                piece.advance_fp += kerning;
            }
        }
        let advance = fixed_round(self.advance_fp);
        let glyph_right = advance + metric.x_offset as i16 + metric.width as i16;
        self.right = self.right.max(glyph_right);
        self.advance_fp += metric.advance_fp as i32;
        self.previous = Some(drawn);
        piece.push_metric(&metric);
        piece.first.get_or_insert(drawn);
        piece.last = Some(drawn);
    }

    pub fn width(&self) -> i16 {
        self.right.max(fixed_ceil(self.advance_fp))
    }
}

pub fn text_ink_width(font: &'static BitmapFont, text: &str) -> i16 {
    let mut ink = InkCursor::new();
    for ch in text.chars() {
        ink.push_char(font, ch);
    }
    ink.width()
}

/// Incremental ink measurement over cached styled text: [`STYLE_MARKER`]
/// followed by a style digit switches the active font mid-stream, staying
/// inside one type size. `Copy`, so callers can checkpoint before a word
/// and roll back on overflow.
#[derive(Clone, Copy)]
pub struct StyledInkCursor {
    ink: InkCursor,
    settings: TypeSettings,
    style: FontStyle,
    font: &'static BitmapFont,
}

impl StyledInkCursor {
    pub fn new(settings: TypeSettings, default_style: FontStyle) -> Self {
        Self {
            ink: InkCursor::new(),
            settings,
            style: default_style,
            font: body_font(settings, default_style),
        }
    }

    /// A [`STYLE_MARKER`] and its code digit must arrive within one
    /// fragment; a marker split across fragments loses its style switch.
    pub fn push_str(&mut self, text: &str) {
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    self.ink.reset_pair();
                    // A code that is not a style keeps the running one, as
                    // every drawer of this text does: measuring the rest of
                    // the line in Regular would wrap it for a different face
                    // than the one it is drawn in, so a bold run would
                    // overrun the margin and an italic one would wrap short.
                    self.style = style_from_marker_code(code).unwrap_or(self.style);
                    self.font = body_font(self.settings, self.style);
                }
                continue;
            }
            self.ink.push_char(self.font, ch);
        }
    }

    /// An inline image `width` columns wide. The style in effect carries
    /// on past it.
    pub fn push_object(&mut self, width: u16) {
        self.ink.push_object(width);
    }

    /// A word in `style` measured on its own, after what joins it to the
    /// glyph before, as [`InkCursor::push_piece`] takes it.
    pub fn push_piece(&mut self, join_fp: i32, piece: &InkPiece, style: FontStyle) {
        self.ink.push_piece(join_fp, piece);
        self.style = style;
        self.font = body_font(self.settings, style);
    }

    pub fn previous(&self) -> Option<u16> {
        self.ink.previous()
    }

    /// Pushes a word as [`StyledInkCursor::push_str`] pushes a space (when
    /// `space`), a style marker to `restyle` (when the word changes style),
    /// and the word's text without its soft hyphens, measuring the same.
    /// Returns the word measured on its own ([`InkPiece`]) and what joined
    /// it to the glyph before.
    pub fn push_word(
        &mut self,
        space: bool,
        restyle: Option<FontStyle>,
        text: &str,
    ) -> (InkPiece, i32) {
        let start = self.ink.advance_fp;
        if space {
            self.ink.push_char(self.font, ' ');
        }
        if let Some(style) = restyle {
            self.ink.reset_pair();
            self.font = body_font(self.settings, style);
        }
        let mut piece = InkPiece::default();
        for ch in text.chars().filter(|ch| *ch != '\u{00AD}') {
            self.ink.push_char_measuring(self.font, ch, &mut piece);
        }
        (piece, self.ink.advance_fp - start - piece.advance_fp)
    }

    pub fn width(&self) -> i16 {
        self.ink.width()
    }
}

/// A word (or inline image) measured on its own, with what it takes to
/// position it on a line and join it to its neighbours.
///
/// Composing lines from pre-measured pieces rather than whole strings lets
/// the line repair search break words again without remeasuring them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InkPiece {
    pub advance_fp: i32,
    /// Where the farthest-reaching glyph starts, and its ink past that.
    ink_at_fp: i32,
    ink: i16,
    inked: bool,
    /// First and last glyphs drawn, which kern across a join.
    pub first: Option<u16>,
    pub last: Option<u16>,
}

impl InkPiece {
    /// One glyph of a built-in face, kerned against the one before, as
    /// [`InkCursor::push_char`] does.
    pub fn push_char(&mut self, font: &BitmapFont, ch: char) {
        let codepoint = if ch as u32 > u16::MAX as u32 {
            b'?' as u16
        } else {
            ch as u16
        };
        let found = font
            .metric(codepoint)
            .map(|metric| (codepoint, metric))
            .or_else(|| font.metric(b'?' as u16).map(|metric| (b'?' as u16, metric)));
        let Some((drawn, metric)) = found else {
            self.push_fallback();
            return;
        };
        if let Some(left) = self.last {
            self.advance_fp += font.kerning_adjust_fp(left, drawn) as i32;
        }
        self.push_metric(&metric);
        self.first.get_or_insert(drawn);
        self.last = Some(drawn);
    }

    /// One glyph that kerns with nothing (an SD font's), at its advance.
    pub fn push_metric(&mut self, metric: &display::font::GlyphMetric) {
        self.ink_from(metric.x_offset as i16 + metric.width as i16);
        self.advance_fp += metric.advance_fp as i32;
    }

    /// A glyph no face has: an 8-pixel gap, inked to its end.
    pub fn push_fallback(&mut self) {
        self.ink_from(8);
        self.advance_fp += 8 << 4;
        self.first.get_or_insert(b'?' as u16);
        self.last = Some(b'?' as u16);
    }

    /// A glyph starting at the current advance whose ink reaches `ink`
    /// past it: the farthest so far, unless an earlier one reaches farther.
    fn ink_from(&mut self, ink: i16) {
        if !self.inked
            || self.advance_fp + (i32::from(ink) << 4)
                >= self.ink_at_fp + (i32::from(self.ink) << 4)
        {
            self.ink_at_fp = self.advance_fp;
            self.ink = ink;
            self.inked = true;
        }
    }

    /// An inline image `width` columns wide, as
    /// [`StyledInkCursor::push_object`] places one.
    pub fn object(width: u16) -> Self {
        Self {
            advance_fp: i32::from(width) << 4,
            ink_at_fp: 0,
            ink: width as i16,
            inked: true,
            first: None,
            last: None,
        }
    }

    /// Its advance, where its farthest glyph starts, and that glyph's ink
    /// past its start: all a line needs of it, for keeping in a record.
    pub fn parts(&self) -> (i32, i32, i16) {
        (self.advance_fp, self.ink_at_fp, self.ink)
    }

    /// A piece from [`InkPiece::parts`] (its glyphs, which only joins
    /// read, are not kept).
    pub fn from_parts(advance_fp: i32, ink_at_fp: i32, ink: i16) -> Self {
        Self {
            advance_fp,
            ink_at_fp,
            ink,
            inked: true,
            first: None,
            last: None,
        }
    }

    /// The piece's right ink edge when its advance ends at `end_fp` on a
    /// line.
    pub fn right(&self, end_fp: i32) -> i16 {
        fixed_round(end_fp - self.advance_fp + self.ink_at_fp) + self.ink
    }

    /// What joins a piece to the one before it on a line, in a built-in
    /// face: a space when the source has one (in the style before it,
    /// kerned against the glyph before), and the kerning into the piece's
    /// first glyph when no style marker resets the pair. `previous` is the
    /// last glyph before (None after an image), in `previous_style`.
    pub fn join_fp(
        settings: TypeSettings,
        previous_style: FontStyle,
        previous: Option<u16>,
        space: bool,
        style: FontStyle,
        first: Option<u16>,
    ) -> i32 {
        let font = body_font(settings, previous_style);
        let mut join = 0;
        let mut left = previous;
        if space {
            let mut gap = InkPiece {
                last: left,
                ..InkPiece::default()
            };
            gap.push_char(font, ' ');
            join += gap.advance_fp;
            left = gap.last;
        }
        if style == previous_style {
            if let (Some(left), Some(right)) = (left, first) {
                join += font.kerning_adjust_fp(left, right) as i32;
            }
        }
        join
    }
}

pub fn styled_text_ink_width(text: &str, settings: TypeSettings, default_style: FontStyle) -> i16 {
    let mut cursor = StyledInkCursor::new(settings, default_style);
    cursor.push_str(text);
    cursor.width()
}

/// The style a line opens in, which is the default its drawing starts from.
///
/// A line carries a marker only where its run changes, so one that opens in
/// Regular has no marker at its start. The first marker further along names
/// a later run, not the opening one.
pub fn opening_line_style(text: &str) -> FontStyle {
    let mut chars = text.chars();
    if chars.next() != Some(STYLE_MARKER) {
        return FontStyle::Regular;
    }
    chars
        .next()
        .and_then(style_from_marker_code)
        .unwrap_or(FontStyle::Regular)
}

/// Greedy word wrap step. Starting at `cursor` (skipping leading ASCII
/// whitespace), returns `(line_start, line_end, next_cursor)` for the
/// longest run of words whose ink width fits `x..max_x`, or a single
/// overlong word when nothing fits.
pub fn next_wrapped_line(
    text: &str,
    cursor: usize,
    font: &'static BitmapFont,
    x: i16,
    max_x: i16,
) -> Option<(usize, usize, usize)> {
    next_wrapped_line_impl::<false>(text, cursor, font, x, max_x)
}

fn next_wrapped_line_impl<const BOUNDED: bool>(
    text: &str,
    mut cursor: usize,
    font: &'static BitmapFont,
    x: i16,
    max_x: i16,
) -> Option<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    if cursor >= bytes.len() {
        return None;
    }

    let mut ink = InkCursor::new();
    let mut measured_to = cursor;
    let mut scan = cursor;
    let mut best_end = cursor;
    let mut best_next = cursor;
    while scan < bytes.len() {
        let word_start = scan;
        while scan < bytes.len() && !bytes[scan].is_ascii_whitespace() {
            scan += 1;
        }
        let word_end = scan;
        for ch in text[measured_to..word_end].chars() {
            ink.push_char(font, ch);
            // Previews cannot draw an overlong word. Stop as soon as it
            // overflows the measure, before a wide custom face could also
            // overflow the reader's narrow ink coordinates.
            if BOUNDED
                && i32::from(x) + i32::from(ink.width()) + i32::from(READER_WRAP_SAFETY)
                    > i32::from(max_x)
            {
                return (best_end != cursor).then_some((cursor, best_end, best_next));
            }
        }
        measured_to = word_end;
        if !BOUNDED && x + ink.width() + READER_WRAP_SAFETY > max_x {
            if best_end == cursor {
                return Some((word_start, word_end, word_end));
            }
            return Some((cursor, best_end, best_next));
        }
        best_end = word_end;
        while scan < bytes.len() && bytes[scan].is_ascii_whitespace() {
            scan += 1;
        }
        best_next = scan;
    }

    Some((cursor, best_end, best_next.max(best_end)))
}

pub fn wrapped_line_count(
    font: &'static BitmapFont,
    text: &str,
    max_width: i16,
    first_indent: i16,
) -> u16 {
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    let mut lines = 0u16;
    // The opening line starts `first_indent` in, so it holds fewer words;
    // every following line runs the full width.
    let mut x = first_indent;
    while let Some((_, _, next_cursor)) = next_wrapped_line(text, cursor, font, x, max_width) {
        lines = lines.saturating_add(1);
        x = 0;
        cursor = next_cursor;
        if cursor >= bytes.len() {
            break;
        }
    }
    lines
}

pub fn wrapped_block_height(
    font: &'static BitmapFont,
    text: &str,
    role: TextRole,
    align: TextAlign,
    line_advance: i16,
    first_indent: i16,
    page_box: PageBox,
) -> i16 {
    let max_width = page_box.right
        - if align == TextAlign::Center {
            page_box.left
        } else {
            page_box.x_for(role)
        };
    wrapped_line_count(font, text, max_width, first_indent).max(1) as i16 * line_advance
}

pub fn draw_styled_line(
    fb: &mut Framebuffer,
    settings: TypeSettings,
    text: &str,
    x: i16,
    baseline_y: i16,
    default_style: FontStyle,
) -> i16 {
    let mut pen = TextPen::new(x);
    let mut style = default_style;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == STYLE_MARKER {
            if let Some(code) = chars.next() {
                style = style_from_marker_code(code).unwrap_or(style);
                pen.break_pair();
            }
            continue;
        }
        let face = body_face(fb, settings, style);
        pen.draw(fb, face, ch, baseline_y);
    }
    pen.x()
}

/// Inter-word gaps in a stored line: ASCII spaces before more text. A
/// no-break space is part of its word and never stretches.
pub fn justify_gap_count(text: &str) -> usize {
    text.as_bytes()
        .windows(2)
        .filter(|pair| pair[0] == b' ' && pair[1] != b' ')
        .count()
}

/// One step of a styled line walked for justified drawing.
pub enum StyledWordStep<'a> {
    /// A run of non-space text (style markers included) and the style in
    /// effect at its start.
    Word(&'a str, FontStyle),
    /// An inter-word space and the style in effect there.
    Gap(FontStyle),
}

/// Walk a styled line word by word for justified drawing. Shared by the
/// built-in and SD custom-font drawers so both justify the same way. Stops
/// early (returning false) when `visit` does.
pub fn walk_styled_words(
    text: &str,
    default_style: FontStyle,
    mut visit: impl FnMut(StyledWordStep<'_>) -> bool,
) -> bool {
    let mut style = default_style;
    for (index, segment) in text.split(' ').enumerate() {
        if segment.is_empty() {
            continue;
        }
        if index > 0 && !visit(StyledWordStep::Gap(style)) {
            return false;
        }
        if !visit(StyledWordStep::Word(segment, style)) {
            return false;
        }
        let mut chars = segment.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    style = style_from_marker_code(code).unwrap_or(style);
                }
            }
        }
    }
    true
}

/// Lines in a row that may end in a hyphen before the line builder holds
/// out for a looser line instead (a "ladder" of hyphens down the margin).
pub const MAX_HYPHEN_RUN: u8 = 2;

/// Whether the word that no longer fits a justified line should be split
/// rather than moved whole to the next line. `slack` is the width the line
/// has left without it, `gaps` its inter-word spaces, `space` a normal word
/// space, and `run` how many lines in a row already end in a hyphen.
///
/// Moving the word is preferred while it costs each gap at most half a
/// space; past that, the line would look loose and a break is worth a
/// hyphen. After `MAX_HYPHEN_RUN` hyphenated lines in a row it takes a
/// gap doubling to justify another. A line holding a single word cannot
/// stretch at all, so it always tries.
pub fn worth_hyphenating(slack: i16, gaps: usize, space: i16, run: u8) -> bool {
    if gaps == 0 {
        return true;
    }
    let slack = i32::from(slack);
    let spaces = gaps as i32 * i32::from(space.max(1));
    if run >= MAX_HYPHEN_RUN {
        slack > spaces
    } else {
        slack * 2 > spaces
    }
}

pub fn word_space_width(settings: TypeSettings, style: FontStyle) -> i16 {
    measure_text(body_font(settings, style), " ") as i16
}

/// Extra width to spread across a justified line's inter-word gaps, or
/// `None` when it should keep natural spacing: no gaps, nothing to add, a
/// line so short (under two thirds of the measure) that stretching it
/// would open rivers, or one whose gaps would each grow by more than two
/// spaces -- typically a line cut short by a word that could not be
/// broken.
pub fn justify_extra(
    x: i16,
    natural_width: i16,
    right: i16,
    gaps: usize,
    space: i16,
) -> Option<i16> {
    let target = right - READER_WRAP_SAFETY;
    let extra = target - (x + natural_width);
    if gaps == 0
        || extra <= 0
        || extra * 3 > target - x
        || i32::from(extra) > gaps as i32 * i32::from(space) * 2
    {
        return None;
    }
    Some(extra)
}

pub fn justify_inline_extra(x: i16, natural_width: i16, right: i16, gaps: usize) -> Option<i16> {
    let target = right - READER_WRAP_SAFETY;
    let extra = target - (x + natural_width);
    if gaps == 0 || extra <= 0 || extra * 3 > target - x {
        return None;
    }
    Some(extra)
}

/// Most a line's last mark hangs past the wrap limit, in pixels. The limit
/// sits [`READER_WRAP_SAFETY`] inside the page box, so a hung mark stays
/// inside the box on every panel and under any margin.
pub const MAX_HANGING_OVERHANG: i16 = READER_WRAP_SAFETY;
const _: () = assert!(MAX_HANGING_OVERHANG <= READER_WRAP_SAFETY);

/// The share of its advance a mark hangs by at the end of a justified line.
/// Light marks hang, so the right edge reads as straight.
const fn hanging_share(ch: char) -> Option<(i16, i16)> {
    match ch {
        '-' | '\u{2010}' | '.' | ',' => Some((3, 4)),
        '\u{201D}' | '\u{2019}' | '"' | '\'' | '\u{00BB}' | '\u{203A}' => Some((1, 2)),
        _ => None,
    }
}

/// Pixels `ch` hangs past the wrap limit when it ends a justified line and
/// its advance is `advance`: 0 for a mark that does not hang.
pub const fn hanging_overhang_for_advance(ch: char, advance: i16) -> i16 {
    let Some((part, whole)) = hanging_share(ch) else {
        return 0;
    };
    let hang = (advance * part + whole / 2) / whole;
    if hang < 0 {
        0
    } else if hang > MAX_HANGING_OVERHANG {
        MAX_HANGING_OVERHANG
    } else {
        hang
    }
}

/// The mark that ends `text` and hangs, with the style it is set in. `None`
/// when the line ends in a letter, a heavier mark or an inline image.
pub fn hanging_tail(text: &str, default_style: FontStyle) -> Option<(char, FontStyle)> {
    let mut style = default_style;
    let mut last = None;
    for piece in inline_pieces(text) {
        let InlinePiece::Text(run) = piece else {
            last = None;
            continue;
        };
        let mut chars = run.chars();
        while let Some(ch) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some(code) = chars.next() {
                    style = style_from_marker_code(code).unwrap_or(style);
                }
            } else if !ch.is_whitespace() {
                last = Some((ch, style));
            }
        }
    }
    last.filter(|&(ch, _)| hanging_share(ch).is_some())
}

/// Pixels the last mark of `text` hangs past the wrap limit in a built-in
/// face when the line is justified.
pub fn hanging_overhang(text: &str, settings: TypeSettings, default_style: FontStyle) -> i16 {
    let Some((ch, style)) = hanging_tail(text, default_style) else {
        return 0;
    };
    let mut bytes = [0u8; 4];
    let advance = measure_text(body_font(settings, style), ch.encode_utf8(&mut bytes)) as i16;
    hanging_overhang_for_advance(ch, advance)
}

/// The width a justified line spreads over its gaps once its last mark
/// hangs by `overhang`, given the `extra` that [`justify_extra`] or
/// [`justify_inline_extra`] answered and where the ink ends at natural
/// spacing. A line those two declined stays natural unless it is exactly
/// full, so the builder, which judges by them, agrees with the page.
pub fn hung_justify_extra(
    extra: Option<i16>,
    ink_right: i16,
    right: i16,
    gaps: usize,
    overhang: i16,
) -> Option<i16> {
    match extra {
        Some(extra) => Some(extra + overhang),
        None if overhang > 0 && gaps > 0 && ink_right == right - READER_WRAP_SAFETY => {
            Some(overhang)
        }
        None => None,
    }
}

/// Measure the rounded word/run positions used by the existing justified
/// drawers. A glyph's bearing can put ink past the pen, so count both.
struct RoundedLineInk {
    pen: i16,
    right: i16,
}

impl RoundedLineInk {
    fn new(x: i16) -> Self {
        Self { pen: x, right: x }
    }

    fn push_run(&mut self, font: &BitmapFont, text: &str) {
        let mut ink = InkCursor::new();
        for ch in text.chars() {
            ink.push_char(font, ch);
        }
        self.right = self.right.max(self.pen + ink.right);
        self.pen += fixed_round(ink.advance_fp);
    }

    fn push_styled_word(
        &mut self,
        settings: TypeSettings,
        word: &str,
        mut style: FontStyle,
        images: Option<&InlineImages>,
    ) {
        for piece in inline_pieces(word) {
            let run = match piece {
                InlinePiece::Image(token) => {
                    let width =
                        images.map_or(token.width, |images| images.place(token, self.pen, 0).width);
                    self.pen += width as i16;
                    self.right = self.right.max(self.pen);
                    continue;
                }
                InlinePiece::Text(run) => run,
            };
            let mut start = 0;
            let mut chars = run.char_indices();
            while let Some((index, ch)) = chars.next() {
                if ch != STYLE_MARKER {
                    continue;
                }
                self.push_run(body_font(settings, style), &run[start..index]);
                if let Some((code_index, code)) = chars.next() {
                    style = style_from_marker_code(code).unwrap_or(style);
                    start = code_index + code.len_utf8();
                } else {
                    start = index + ch.len_utf8();
                }
            }
            self.push_run(body_font(settings, style), &run[start..]);
        }
    }
}

/// Does the word-by-word drawer, including its separately rounded spaces
/// and the requested slack, fit? Keep its usual spacing where it fits.
fn rounded_styled_ink_right(
    text: &str,
    settings: TypeSettings,
    default_style: FontStyle,
    x: i16,
    gaps: usize,
    extra: i16,
    images: Option<&InlineImages>,
) -> i16 {
    let mut ink = RoundedLineInk::new(x);
    let per_gap = extra / gaps as i16;
    let mut remainder = extra % gaps as i16;
    walk_styled_words(text, default_style, |step| {
        match step {
            StyledWordStep::Word(word, style) => {
                ink.push_styled_word(settings, word, style, images);
            }
            StyledWordStep::Gap(style) => {
                ink.pen += word_space_width(settings, style) + per_gap;
                if remainder > 0 {
                    ink.pen += 1;
                    remainder -= 1;
                }
            }
        }
        true
    });
    ink.right
}

/// A hanging line whose rounded word-by-word draw would overrun the box
/// instead keeps a fixed-point pen across the whole line. This matches
/// InkCursor's glyph positions, including the kerning across spaces and
/// the pair reset at style changes/images. With nonnegative slack, every
/// glyph moves at most the total extra, so the natural ink bound plus
/// that extra bounds the final ink too.
#[expect(clippy::too_many_arguments)] // Framebuffer, text run, face lookup, style, baseline, slack distribution, and optional images.
fn draw_fractional_justified_line(
    fb: &mut Framebuffer,
    text: &str,
    face_for: impl Fn(&Framebuffer, FontStyle) -> Face,
    default_style: FontStyle,
    x: i16,
    baseline_y: i16,
    gaps: usize,
    extra: i16,
    images: Option<&InlineImages>,
    draw_image: &mut dyn FnMut(&mut Framebuffer, &ReaderImage<'_>),
) -> i16 {
    let mut pen = TextPen::new(x);
    let mut style = default_style;
    let mut slack = GapSlack::new(extra, gaps);
    let per_gap = extra / gaps as i16;
    let mut offset = 0;
    for piece in inline_pieces(text) {
        let run = match piece {
            InlinePiece::Image(token) => {
                if let Some(images) = images {
                    let image = images.place(token, pen.x(), baseline_y);
                    draw_image(fb, &image);
                    pen.x_fp += i32::from(image.width) << 4;
                }
                pen.break_pair();
                offset += proto::image::token::INLINE_IMAGE_TOKEN_BYTES;
                continue;
            }
            InlinePiece::Text(run) => run,
        };
        let mut chars = run.char_indices();
        while let Some((index, ch)) = chars.next() {
            if ch == STYLE_MARKER {
                if let Some((_, code)) = chars.next() {
                    style = style_from_marker_code(code).unwrap_or(style);
                    pen.break_pair();
                }
                continue;
            }
            let face = face_for(fb, style);
            pen.draw(fb, face, ch, baseline_y);
            if closes_word_gap(text.as_bytes(), offset + index) {
                pen.x_fp += i32::from(per_gap + slack.step()) << 4;
            }
        }
        offset += run.len();
    }
    pen.x()
}

/// Draw one stored line justified to `right`: the leftover width is spread
/// across its inter-word spaces (earlier gaps take the remainder pixels),
/// and a light last mark hangs past the limit ([`hung_justify_extra`]).
/// Falls back to natural spacing when `justify_extra` declines.
pub fn draw_justified_styled_line(
    fb: &mut Framebuffer,
    settings: TypeSettings,
    text: &str,
    x: i16,
    baseline_y: i16,
    right: i16,
    default_style: FontStyle,
) -> i16 {
    let gaps = justify_gap_count(text);
    let natural = styled_text_ink_width(text, settings, default_style);
    let space = word_space_width(settings, default_style);
    let overhang = hanging_overhang(text, settings, default_style);
    let Some(extra) = hung_justify_extra(
        justify_extra(x, natural, right, gaps, space),
        x + natural,
        right,
        gaps,
        overhang,
    ) else {
        return draw_styled_line(fb, settings, text, x, baseline_y, default_style);
    };
    if overhang > 0
        && rounded_styled_ink_right(text, settings, default_style, x, gaps, extra, None) > right
    {
        return draw_fractional_justified_line(
            fb,
            text,
            |fb, style| body_face(fb, settings, style),
            default_style,
            x,
            baseline_y,
            gaps,
            extra,
            None,
            &mut |_, _| {},
        );
    }
    let per_gap = extra / gaps as i16;
    let mut remainder = extra % gaps as i16;
    let mut cursor_x = x;
    walk_styled_words(text, default_style, |step| {
        match step {
            StyledWordStep::Word(word, style) => {
                cursor_x = draw_styled_line(fb, settings, word, cursor_x, baseline_y, style);
            }
            StyledWordStep::Gap(style) => {
                cursor_x += measure_text(body_font(settings, style), " ") as i16 + per_gap;
                if remainder > 0 {
                    cursor_x += 1;
                    remainder -= 1;
                }
            }
        }
        true
    });
    cursor_x
}

pub fn draw_centered_wrapped_literata(
    fb: &mut Framebuffer,
    font: &'static BitmapFont,
    text: &str,
    mut baseline_y: i16,
    max_width: i16,
    line_advance: i16,
) -> i16 {
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    while let Some((line_start, line_end, next_cursor)) =
        next_wrapped_line(text, cursor, font, 0, max_width)
    {
        let line = &text[line_start..line_end];
        let width = text_ink_width(font, line).min(max_width);
        let x = ((fb.frame_width() as i16 - width) / 2).max(20);
        draw_text(fb, font, line, x, baseline_y, false);
        baseline_y += line_advance;
        cursor = next_cursor;
        if cursor >= bytes.len() {
            break;
        }
    }

    baseline_y
}

#[expect(clippy::too_many_arguments)] // Framebuffer, font, text, wrapping geometry, line advance, and first-line indent.
pub fn draw_wrapped_literata(
    fb: &mut Framebuffer,
    font: &'static BitmapFont,
    text: &str,
    x: i16,
    mut baseline_y: i16,
    max_x: i16,
    line_advance: i16,
    first_indent: i16,
) -> i16 {
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    let mut line_x = x + first_indent;
    while let Some((line_start, line_end, next_cursor)) =
        next_wrapped_line(text, cursor, font, line_x, max_x)
    {
        draw_text(
            fb,
            font,
            &text[line_start..line_end],
            line_x,
            baseline_y,
            false,
        );
        baseline_y += line_advance;
        line_x = x;
        cursor = next_cursor;
        if cursor >= bytes.len() {
            break;
        }
    }

    baseline_y
}

#[expect(clippy::too_many_arguments)] // Framebuffer, font, text, justified wrapping geometry, line advance, and first-line indent.
pub fn draw_justified_wrapped_literata(
    fb: &mut Framebuffer,
    font: &'static BitmapFont,
    text: &str,
    x: i16,
    mut baseline_y: i16,
    max_x: i16,
    line_advance: i16,
    first_indent: i16,
) -> i16 {
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    let mut line_x = x + first_indent;
    while let Some((line_start, line_end, next_cursor)) =
        next_wrapped_line(text, cursor, font, line_x, max_x)
    {
        let is_last_line = next_cursor >= bytes.len();
        draw_justified_line(
            fb,
            font,
            &text[line_start..line_end],
            line_x,
            baseline_y,
            max_x,
            is_last_line,
        );
        baseline_y += line_advance;
        line_x = x;
        cursor = next_cursor;
        if cursor >= bytes.len() {
            break;
        }
    }

    baseline_y
}

/// Hands out the pixels of a justified line's slack that do not divide evenly
/// between its gaps, one gap at a time.
///
/// Spending them on the first gaps -- which is what `remainder > 0 { gap += 1 }`
/// does -- makes every justified line left-heavy: ten gaps with six spare
/// pixels gave the first six gaps an extra pixel and the last four none, on
/// every line of every page. Carrying the shortfall the way a Bresenham line
/// carries its error spreads the wider gaps evenly instead.
///
/// The error starts half a gap in rather than at zero, which is the centred
/// form of the same idea. From zero the accumulator cannot reach `gap_count`
/// before the last call, so the final gap of every line took a pixel whenever
/// there was one to give -- left-heavy traded for right-heavy. Half a gap of
/// head start puts the lone wider gap of a remainder-1 line near the middle.
///
/// The total is unchanged either way: `step` returns 1 exactly `remainder`
/// times across `gap_count` calls, because `carry` gains `remainder` per call,
/// sheds `gap_count` per carry, and starts below `gap_count`, so the line
/// still ends where it did.
pub struct GapSlack {
    remainder: i16,
    gap_count: i16,
    carry: i16,
}

impl GapSlack {
    pub fn new(extra: i16, gap_count: usize) -> Self {
        let gap_count = gap_count.min(i16::MAX as usize) as i16;
        Self {
            remainder: if gap_count > 0 { extra % gap_count } else { 0 },
            gap_count,
            carry: gap_count / 2,
        }
    }

    pub fn step(&mut self) -> i16 {
        if self.gap_count <= 0 {
            return 0;
        }
        self.carry += self.remainder;
        if self.carry >= self.gap_count {
            self.carry -= self.gap_count;
            1
        } else {
            0
        }
    }
}

/// Whether the space at `index` closes an inter-word gap: the last space of
/// its run, with a word after it.
///
/// `next_wrapped_line` hands the line over with its internal whitespace
/// verbatim, so a run of spaces is one gap made of several bytes. Counting
/// the gaps and widening them have to agree on that or the line overruns its
/// measured width, which is why both go through this predicate.
pub fn closes_word_gap(bytes: &[u8], index: usize) -> bool {
    bytes[index] == b' ' && bytes.get(index + 1).is_some_and(|next| *next != b' ')
}

fn line_vertical_extents(font: &BitmapFont, line: &str) -> (i16, i16) {
    let mut max_up = 0i16;
    let mut max_down = 0i16;
    for ch in line.chars() {
        let codepoint = u16::try_from(ch as u32).unwrap_or(b'?' as u16);
        let Some(metric) = font.metric(codepoint).or_else(|| font.metric(b'?' as u16)) else {
            continue;
        };
        if metric.height == 0 {
            continue;
        }
        max_up = max_up.max(-(metric.y_offset as i16));
        max_down = max_down.max(metric.y_offset as i16 + metric.height as i16);
    }
    (max_up, max_down)
}

fn draw_line_with_extra(
    fb: &mut Framebuffer,
    font: &'static BitmapFont,
    line: &str,
    x: i16,
    baseline_y: i16,
    gap_count: usize,
    extra: i16,
) {
    let extra_per_gap = extra / gap_count as i16;
    // The pixels that do not divide evenly, spread across the line instead of
    // spent on the first gaps. Handing the remainder out front-to-back made
    // every justified line left-heavy: with ten gaps and six spare pixels the
    // first six gaps were a pixel wider than the last four, on every line of
    // every page, which reads as a slight leftward crowding. This carries the
    // shortfall the way a Bresenham line carries its error, so the wider gaps
    // land evenly. The total is identical either way -- exactly `remainder`
    // gaps get the extra pixel, so the line still ends where it did.
    let mut slack = GapSlack::new(extra, gap_count);
    let mut cursor_x = x;
    let mut word_start = None;

    for (index, byte) in line.bytes().enumerate() {
        if byte == b' ' {
            if let Some(start) = word_start.take() {
                let word = &line[start..index];
                cursor_x = draw_text(fb, font, word, cursor_x, baseline_y, false);
            }
            cursor_x += measure_text(font, " ") as i16;
            // The slack belongs to the gap, not to each space byte in it.
            // `extra` was measured against a `text_ink_width` that already
            // counts every space's own advance, so spending `extra_per_gap`
            // once per byte would widen a double-space line past `max_x` and
            // pull `slack` past its remainder.
            if closes_word_gap(line.as_bytes(), index) {
                cursor_x += extra_per_gap + slack.step();
            }
        } else if word_start.is_none() {
            word_start = Some(index);
        }
    }
    if let Some(start) = word_start {
        draw_text(fb, font, &line[start..], cursor_x, baseline_y, false);
    }
}

fn draw_justified_preview_line(
    fb: &mut Framebuffer,
    font: &'static BitmapFont,
    line: &str,
    x: i16,
    baseline_y: i16,
    max_x: i16,
) {
    let gap_count = (0..line.len())
        .filter(|index| closes_word_gap(line.as_bytes(), *index))
        .count();
    let natural = text_ink_width(font, line);
    let space = measure_text(font, " ") as i16;
    let Some(extra) = justify_extra(x, natural, max_x, gap_count, space) else {
        draw_text(fb, font, line, x, baseline_y, false);
        return;
    };
    draw_line_with_extra(fb, font, line, x, baseline_y, gap_count, extra);
}

/// Draw a short bounded preview paragraph using `settings` inside
/// `left..right` and `clip_top..=bottom`, returning the number of lines drawn.
#[expect(clippy::too_many_arguments)] // Framebuffer, sample text, settings, and clipped preview box bounds.
pub fn draw_preview_paragraph(
    fb: &mut Framebuffer,
    text: &str,
    settings: TypeSettings,
    left: i16,
    right: i16,
    top: i16,
    bottom: i16,
    clip_top: i16,
) -> usize {
    let font = body_font(settings, FontStyle::Regular);
    let advance = line_advance(settings, TextRole::Body);
    let descent = (i16::from(font.line_height).saturating_sub(i16::from(font.baseline))).max(8);
    let ascent = i16::from(font.baseline);
    let mut baseline = top + advance.max(ascent);
    let mut cursor = 0usize;
    let mut lines_drawn = 0usize;

    while let Some((line_start, line_end, next_cursor)) =
        next_wrapped_line_impl::<true>(text, cursor, font, left, right)
    {
        let line = &text[line_start..line_end];
        let (line_up, line_down) = line_vertical_extents(font, line);
        if lines_drawn == 0 && baseline - line_up < clip_top {
            baseline = clip_top + line_up;
        }
        if baseline - line_up < clip_top || baseline + descent.max(line_down) > bottom {
            break;
        }
        let is_last_line = next_cursor >= text.len();
        if settings.alignment == display::font::Alignment::Justified && !is_last_line {
            draw_justified_preview_line(fb, font, line, left, baseline, right);
        } else {
            draw_text(fb, font, line, left, baseline, false);
        }
        lines_drawn += 1;
        baseline += advance;
        cursor = next_cursor;
        if cursor >= text.len() {
            break;
        }
    }

    lines_drawn
}

fn draw_justified_line(
    fb: &mut Framebuffer,
    font: &'static BitmapFont,
    line: &str,
    x: i16,
    baseline_y: i16,
    max_x: i16,
    is_last_line: bool,
) {
    let gap_count = (0..line.len())
        .filter(|index| closes_word_gap(line.as_bytes(), *index))
        .count();
    if is_last_line || gap_count == 0 {
        draw_text(fb, font, line, x, baseline_y, false);
        return;
    }

    let text_width = text_ink_width(font, line);
    // A line with room to spare also hangs a light last mark.
    let room = max_x - x - READER_WRAP_SAFETY - text_width;
    let overhang = line.trim_end().chars().next_back().map_or(0, |ch| {
        let mut bytes = [0u8; 4];
        let advance = measure_text(font, ch.encode_utf8(&mut bytes)) as i16;
        hanging_overhang_for_advance(ch, advance)
    });
    let extra = if room >= 0 { room + overhang } else { 0 };
    if overhang > 0 && room >= 0 {
        let mut ink = RoundedLineInk::new(x);
        let mut slack = GapSlack::new(extra, gap_count);
        let per_gap = extra / gap_count as i16;
        for (index, word) in line.split(' ').enumerate() {
            if index > 0 {
                ink.pen += measure_text(font, " ") as i16;
                if !word.is_empty() {
                    ink.pen += per_gap + slack.step();
                }
            }
            ink.push_run(font, word);
        }
        if ink.right > max_x {
            draw_fractional_justified_line(
                fb,
                line,
                |_, _| Face { font, gray: None },
                FontStyle::Regular,
                x,
                baseline_y,
                gap_count,
                extra,
                None,
                &mut |_, _| {},
            );
            return;
        }
    }
    draw_line_with_extra(fb, font, line, x, baseline_y, gap_count, extra);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_rejects_overwide_words_in_both_alignments() {
        let mut fb = Framebuffer::new();
        let mut reference = Framebuffer::new();
        for alignment in [
            display::font::Alignment::Left,
            display::font::Alignment::Justified,
        ] {
            let settings = TypeSettings {
                alignment,
                ..TypeSettings::DEFAULT
            };
            fb.clear(true);
            reference.clear(true);
            assert_eq!(
                draw_preview_paragraph(&mut fb, "Extraordinarily", settings, 40, 100, 20, 160, 20),
                0
            );
            assert_eq!(
                fb.bytes(),
                reference.bytes(),
                "{alignment:?}: no overwide ink"
            );

            assert_eq!(
                draw_preview_paragraph(
                    &mut fb,
                    "A Extraordinarily",
                    settings,
                    40,
                    100,
                    20,
                    160,
                    20
                ),
                1
            );
            assert_eq!(
                draw_preview_paragraph(&mut reference, "A", settings, 40, 100, 20, 160, 20),
                1
            );
            assert_eq!(
                fb.bytes(),
                reference.bytes(),
                "{alignment:?}: keep only the fitting line"
            );
        }
    }

    #[test]
    fn preview_wrap_rejects_wide_custom_advances_before_narrowing() {
        static WIDE: BitmapFont = BitmapFont {
            codepoints: &[b'A' as u16],
            line_height: 26,
            baseline: 20,
            metrics: &[display::font::GlyphMetric {
                offset: 0,
                len: 1,
                width: 1,
                height: 1,
                x_offset: 0,
                y_offset: -1,
                advance_fp: u16::MAX,
            }],
            bitmap: &[0x80],
            kerning: &[],
        };
        // The complete word exceeds even i16::MAX pixels of advance.
        assert_eq!(
            next_wrapped_line_impl::<true>("AAAAAAAAAAAAAAAAAAAA", 0, &WIDE, 40, 440),
            None
        );
    }

    /// The slack a justified line cannot divide evenly must be spread across
    /// it, not spent on the first gaps.
    #[test]
    fn justified_slack_is_spread_not_front_loaded() {
        // Ten gaps, six spare pixels. Front-loading gave 1,1,1,1,1,1,0,0,0,0.
        let mut slack = GapSlack::new(26, 10);
        let handed: heapless::Vec<i16, 10> = (0..10).map(|_| slack.step()).collect();
        assert_eq!(
            handed.iter().sum::<i16>(),
            6,
            "total slack must be preserved"
        );
        // No run of extra pixels longer than the ratio demands: with 6 of 10
        // the widest run is two, and the first four gaps are not all wider.
        assert!(
            handed[..4].iter().sum::<i16>() < 4,
            "the leading gaps must not absorb the whole remainder: {handed:?}"
        );
        assert_eq!(handed.iter().filter(|v| **v == 1).count(), 6);
    }

    /// A lone spare pixel belongs near the middle. Zeroing the accumulator
    /// put it on the last gap of every line, which is front-loading pointed
    /// the other way.
    #[test]
    fn justified_slack_centres_a_single_spare_pixel() {
        let mut slack = GapSlack::new(21, 10);
        let handed: heapless::Vec<i16, 10> = (0..10).map(|_| slack.step()).collect();
        assert_eq!(
            handed.as_slice(),
            [0, 0, 0, 0, 1, 0, 0, 0, 0, 0],
            "{handed:?}"
        );
    }

    #[test]
    fn justified_slack_spaces_two_spare_pixels_evenly() {
        let mut slack = GapSlack::new(22, 10);
        let handed: heapless::Vec<i16, 10> = (0..10).map(|_| slack.step()).collect();
        assert_eq!(
            handed.as_slice(),
            [0, 0, 1, 0, 0, 0, 0, 1, 0, 0],
            "{handed:?}"
        );
    }

    /// A run of spaces is one inter-word gap. The count and the draw loop
    /// share `closes_word_gap` so they cannot disagree about how many gaps
    /// the slack is divided between.
    #[test]
    fn justified_gaps_are_counted_once_per_whitespace_run() {
        let line = b"a  b  c";
        let closes: heapless::Vec<usize, 8> = (0..line.len())
            .filter(|index| closes_word_gap(line, *index))
            .collect();
        assert_eq!(closes.as_slice(), [2, 5], "{closes:?}");
    }

    /// Every pixel of the slack is spent, and spent once, however the spaces
    /// are clumped: `extra_per_gap` per gap plus `remainder` single pixels.
    #[test]
    fn justified_slack_totals_the_extra_over_clumped_spaces() {
        for line in [&b"a b c d"[..], b"a  b c  d", b"a   b   c   d"] {
            let gap_count = (0..line.len())
                .filter(|index| closes_word_gap(line, *index))
                .count();
            assert_eq!(gap_count, 3, "line {line:?}");
            let extra = 26i16;
            let mut slack = GapSlack::new(extra, gap_count);
            let spent: i16 = (0..line.len())
                .filter(|index| closes_word_gap(line, *index))
                .map(|_| extra / gap_count as i16 + slack.step())
                .sum();
            assert_eq!(spent, extra, "line {line:?}");
        }
    }

    #[test]
    fn justified_slack_that_divides_evenly_hands_out_nothing() {
        let mut slack = GapSlack::new(20, 10);
        assert_eq!((0..10).map(|_| slack.step()).sum::<i16>(), 0);
    }

    #[test]
    fn justified_slack_survives_a_line_with_no_gaps() {
        // `draw_justified_line` returns early here, but the type must not
        // divide by zero if that guard ever moves.
        let mut slack = GapSlack::new(7, 0);
        assert_eq!(slack.step(), 0);
    }

    use display::font::{style_marker_code, FontFamily, FontWeight};

    /// Minimal blocks for exercising the indent predicate: roles, aligns, and
    /// paragraph-end flags, with the default `paragraph_start` derivation.
    struct IndentBlocks<'a> {
        roles: &'a [TextRole],
        aligns: &'a [TextAlign],
        ends: &'a [bool],
        /// Block texts; a block past the end has none.
        texts: &'a [&'a str],
    }

    impl ReadingBlocks for IndentBlocks<'_> {
        fn block_count(&self) -> usize {
            self.roles.len()
        }
        fn block(&self, index: usize) -> Option<BlockRecord> {
            Some(BlockRecord {
                text_offset: 0,
                text_len: 0,
                line_count: 1,
                role: *self.roles.get(index)?,
                style: proto::text::FontStyle::Regular,
                align: self.aligns[index],
                image_height: 0,
            })
        }
        fn block_text(&self, index: usize) -> &str {
            self.texts.get(index).copied().unwrap_or("")
        }
        fn block_style(&self, _index: usize) -> FontStyle {
            FontStyle::Regular
        }
        fn page_break_before(&self, _index: usize) -> bool {
            false
        }
        fn paragraph_end(&self, index: usize) -> bool {
            self.ends.get(index).copied().unwrap_or(true)
        }
    }

    /// Lines of body text with images among them: `Some((width, height))`
    /// marks an image block, whose text is its token.
    struct ImageBlocks {
        blocks: std::vec::Vec<(BlockRecord, std::string::String)>,
        settings: TypeSettings,
        page_box: PageBox,
        /// Paragraph ends, block by block; every block ends one when empty.
        ends: std::vec::Vec<bool>,
        /// Paragraph starts, when not derived from the ends.
        starts: Option<std::vec::Vec<bool>>,
    }

    impl ImageBlocks {
        fn new(layout: &[Option<(u16, u16)>], settings: TypeSettings, page_box: PageBox) -> Self {
            let blocks = layout
                .iter()
                .enumerate()
                .map(|(index, image)| {
                    let mut record = BlockRecord {
                        text_offset: 0,
                        text_len: 0,
                        line_count: 1,
                        role: TextRole::Body,
                        style: proto::text::FontStyle::Regular,
                        align: TextAlign::Left,
                        image_height: 0,
                    };
                    let text = match image {
                        Some((width, height)) => {
                            record.align = TextAlign::Center;
                            record.image_height = *height;
                            let mut out = [0u8; proto::image::token::IMAGE_TOKEN_MAX_BYTES];
                            proto::image::token::encode_image_token(
                                index as u16,
                                *width,
                                Some("A figure"),
                                &mut out,
                            )
                            .unwrap()
                            .into()
                        }
                        None => "Typography gjpqy".into(),
                    };
                    (record, text)
                })
                .collect();
            Self {
                blocks,
                settings,
                page_box,
                ends: std::vec::Vec::new(),
                starts: None,
            }
        }
    }

    impl ReadingBlocks for ImageBlocks {
        fn block_count(&self) -> usize {
            self.blocks.len()
        }
        fn block(&self, index: usize) -> Option<BlockRecord> {
            self.blocks.get(index).map(|block| block.0)
        }
        fn block_text(&self, index: usize) -> &str {
            self.blocks.get(index).map_or("", |block| block.1.as_str())
        }
        fn block_style(&self, _index: usize) -> FontStyle {
            FontStyle::Regular
        }
        fn page_break_before(&self, _index: usize) -> bool {
            false
        }
        fn paragraph_end(&self, index: usize) -> bool {
            self.ends.get(index).copied().unwrap_or(true)
        }
        fn paragraph_start(&self, index: usize) -> bool {
            match &self.starts {
                Some(starts) => starts.get(index).copied().unwrap_or(false),
                None => index == 0 || self.paragraph_end(index - 1),
            }
        }
        fn type_settings(&self) -> TypeSettings {
            self.settings
        }
        fn page_box(&self) -> PageBox {
            self.page_box
        }
    }

    fn every_body_type() -> impl Iterator<Item = TypeSettings> {
        [FontFamily::Literata, FontFamily::Merriweather]
            .into_iter()
            .flat_map(|family| {
                [FontSize::Small, FontSize::Medium, FontSize::Large]
                    .into_iter()
                    .flat_map(move |size| {
                        [FontWeight::Normal, FontWeight::Heavy]
                            .into_iter()
                            .flat_map(move |weight| {
                                [
                                    LineSpacing::Compact,
                                    LineSpacing::Normal,
                                    LineSpacing::Relaxed,
                                ]
                                .into_iter()
                                .map(move |spacing| TypeSettings {
                                    family,
                                    size,
                                    weight,
                                    spacing,
                                    alignment: display::font::Alignment::Justified,
                                    suppress_images: false,
                                    margins: display::font::Margins::Narrow,
                                    pack: 0,
                                })
                            })
                    })
            })
    }

    /// A text line, an image the full column wide, and another line: the
    /// first line's baseline, the image's rows, the second line's baseline.
    fn line_image_line(settings: TypeSettings, text: &str) -> (i16, (i16, i16), i16, ImageBlocks) {
        let page_box = PageBox::LANDSCAPE;
        let column = (page_box.right - page_box.left) as u16;
        let mut source = ImageBlocks::new(&[None, Some((column, 40)), None], settings, page_box);
        for block in [0, 2] {
            source.blocks[block].1 = text.into();
        }
        let page = page_record_at(&source, 0);
        assert_eq!(page.block_count, 3, "{settings:?}");
        let mut baselines = std::vec::Vec::new();
        let mut rows = None;
        for_each_drawable_block(&source, page, |block| {
            match block.image {
                Some(image) => rows = Some((image.y, image.y + image.height as i16)),
                None => baselines.push(block.y),
            }
            true
        });
        (baselines[0], rows.expect("an image"), baselines[1], source)
    }

    #[test]
    fn every_glyph_clears_an_image_by_a_row_above_and_below() {
        for settings in every_body_type() {
            // The gaps are what the type needs, never cut short by a clamp.
            let font = body_font(settings, FontStyle::Regular);
            let descent = i16::from(font.line_height) - i16::from(font.baseline);
            assert_eq!(image_top_gap(settings), descent + 1, "{settings:?}");
            let reach = tallest_ink_above_baseline(settings.size) + 1;
            let advance = line_advance(settings, TextRole::Body);
            assert_eq!(
                image_bottom_gap(settings),
                (reach - advance).max(0),
                "{settings:?}"
            );

            let (above, (top, end), below, _) = line_image_line(settings, "line");
            let mut tallest = 0;
            for style in STYLES {
                let font = body_font(settings, style);
                for (index, metric) in font.metrics.iter().enumerate() {
                    let codepoint = font.codepoints[index];
                    // A glyph inks rows `baseline + y_offset` through
                    // `baseline + y_offset + height - 1`.
                    let first = i16::from(metric.y_offset);
                    let last = first + i16::from(metric.height) - 1;
                    assert!(
                        above + last < top - 1,
                        "{settings:?} {style:?} U+{codepoint:04X} reaches row {} above an image at {top}",
                        above + last
                    );
                    assert!(
                        below + first > end,
                        "{settings:?} {style:?} U+{codepoint:04X} reaches row {} below an image ending at {end}",
                        below + first
                    );
                    tallest = tallest.max(-first);
                }
            }
            assert_eq!(
                tallest,
                tallest_ink_above_baseline(settings.size),
                "{settings:?}"
            );
        }
    }

    #[test]
    fn stacked_marks_and_descenders_leave_a_clear_row_on_the_page() {
        // The tallest glyphs (stacked marks, accented capitals) and the
        // deepest (marks below, descenders), in every style.
        let mut text = std::string::String::new();
        for style in STYLES {
            text.push(STYLE_MARKER);
            text.push(style_marker_code(style));
            text.push_str("\u{1EB2}\u{1E4C}\u{C9}\u{C5}\u{122}\u{1E00}\u{104}gjpqy ");
        }
        let text = text.trim_end();
        for settings in every_body_type() {
            let (_, (top, end), _, source) = line_image_line(settings, text);
            let mut fb = Framebuffer::new();
            draw_reading_page_body(&mut fb, &source, page_record_at(&source, 0), |_, _| {});
            let inked = |y: i16| (0..fb.frame_width()).any(|x| !fb.pixel(x, y as usize));
            // A clear row above, the image's rows, a clear row below.
            for y in top - 1..=end {
                assert!(
                    !inked(y),
                    "{settings:?}: text ink at row {y}, image {top}..{end}"
                );
            }
            // And the text comes close: these glyphs are what the gaps are
            // for. At Relaxed spacing the line below sits further off.
            assert!(
                (top - 4..top - 1).any(inked),
                "{settings:?}: descenders above"
            );
            if settings.spacing != LineSpacing::Relaxed {
                assert!((end + 1..end + 4).any(inked), "{settings:?}: marks below");
            }
        }
    }

    #[test]
    fn fitted_images_fit_a_page_with_their_gap_and_never_grow() {
        for page_box in [PageBox::LANDSCAPE, PageBox::PORTRAIT] {
            let column = (page_box.right - page_box.left) as u16;
            let rows = (page_box.bottom - page_box.top) as u16;
            // Small images keep their size.
            assert_eq!(fit_image(page_box, 138, 40), (138, 40));
            for (src_w, src_h) in [(640, 900), (1600, 1200), (5000, 10), (10, 5000), (1, 1)] {
                let (width, height) = fit_image(page_box, src_w, src_h);
                assert!(width <= column && u32::from(width) <= src_w);
                assert!(u32::from(height) <= src_h);
                assert!(height as i16 + IMAGE_GAPS_MAX <= rows as i16);
            }
        }
    }

    #[test]
    fn image_blocks_take_their_gap_and_height_and_never_stall_pagination() {
        for settings in every_body_type() {
            for page_box in [PageBox::LANDSCAPE, PageBox::PORTRAIT] {
                let (width, height) = fit_image(page_box, 640, 5000);
                let source = ImageBlocks::new(
                    &[
                        None,
                        Some((width, height)),
                        None,
                        Some((width, height)),
                        None,
                    ],
                    settings,
                    page_box,
                );
                assert_eq!(
                    block_height(&source, 1),
                    image_top_gap(settings) + height as i16 + image_bottom_gap(settings)
                );
                // A page-tall image cannot share a page with a line, and
                // each page still holds at least one block.
                let pages: std::vec::Vec<_> =
                    (0..5).map(|page| page_record_at(&source, page)).collect();
                assert_eq!(paginate_block_pages(&source), 5, "{settings:?}");
                assert!(pages.iter().all(|page| page.block_count == 1));
            }
        }
    }

    #[test]
    fn a_damaged_image_height_stays_within_a_page() {
        let page_box = PageBox::LANDSCAPE;
        // Heights from 0x8000 up mark a line with inline images, whose own
        // damage `damaged_inline_heights_stay_within_the_cap` covers.
        let source = ImageBlocks::new(
            &[Some((100, 0x7FFF)), None, Some((100, 30_000)), None],
            TypeSettings::DEFAULT,
            page_box,
        );
        assert_eq!(paginate_block_pages(&source), 4);
        for page in 0..4 {
            let mut blocks = 0;
            for_each_drawable_block(&source, page_record_at(&source, page), |block| {
                if let Some(image) = block.image {
                    assert!(image.y >= page_box.top);
                    assert!(image.y + image.height as i16 <= page_box.bottom);
                }
                blocks += 1;
                true
            });
            assert_eq!(blocks, 1);
        }
    }

    #[test]
    fn only_pages_holding_an_image_block_have_images() {
        let source = ImageBlocks::new(
            &[None, None, Some((300, 400)), None],
            TypeSettings::DEFAULT,
            PageBox::LANDSCAPE,
        );
        let page = |first_block, block_count| PageRecord {
            first_block,
            block_count,
        };
        assert!(!page_has_images(&source, page(0, 2)));
        assert!(page_has_images(&source, page(0, 3)));
        assert!(page_has_images(&source, page(2, 1)));
        assert!(!page_has_images(&source, page(3, 1)));
        // A record past the blocks there are reads as none.
        assert!(!page_has_images(&source, page(3, 40)));
        assert!(!page_has_images(&source, page(0, 0)));
        // An image block is a picture too.
        assert!(page_has_image_blocks(&source, page(2, 1)));
        assert!(!page_has_image_blocks(&source, page(0, 2)));
    }

    #[test]
    fn image_rects_sit_below_the_gap_centred_by_their_token_width() {
        let settings = TypeSettings::DEFAULT;
        let page_box = PageBox::LANDSCAPE;
        let source = ImageBlocks::new(&[None, Some((300, 120)), None], settings, page_box);
        let page = page_record_at(&source, 0);
        assert_eq!(page.block_count, 3);
        let mut seen = std::vec::Vec::new();
        for_each_drawable_block(&source, page, |block| {
            let image = block.image.map(|image| {
                (
                    image.x,
                    image.y,
                    image.width,
                    image.height,
                    image.slot,
                    std::string::String::from(image.alt),
                )
            });
            seen.push((block.y, image));
            true
        });
        let advance = line_advance(settings, TextRole::Body);
        assert_eq!((&seen[0].1, &seen[2].1), (&None, &None));
        let (x, y, width, height, slot, alt) = seen[1].1.clone().expect("block 1 is an image");
        // The line above has its baseline where the image block begins.
        assert_eq!(seen[0].0, page_box.top + advance);
        assert_eq!(y, seen[0].0 + image_top_gap(settings));
        assert_eq!((width, height), (300, 120));
        assert_eq!(
            x,
            page_box.left + (page_box.right - page_box.left - 300) / 2
        );
        assert_eq!((slot, alt.as_str()), (Some(1), "A figure"));
        // The next line's slot starts below the image and its bottom gap.
        assert_eq!(seen[2].0, y + 120 + image_bottom_gap(settings) + advance);
    }

    #[test]
    fn the_page_body_hands_image_blocks_to_the_drawer_only() {
        let settings = TypeSettings::DEFAULT;
        let page_box = PageBox::LANDSCAPE;
        let source = ImageBlocks::new(&[None, Some((200, 60))], settings, page_box);
        let page = page_record_at(&source, 0);
        let mut drawn = std::vec::Vec::new();
        let mut fb = Framebuffer::new();
        fb.set_frame(display::fb::FbFrame::Landscape);
        draw_reading_page_body(&mut fb, &source, page, |_, image| {
            drawn.push((image.x, image.y, image.slot));
        });
        assert_eq!(drawn.len(), 1);
        let (image_x, image_y) = (drawn[0].0, drawn[0].1);
        assert_eq!(drawn[0].2, Some(1));
        // The token's text was not drawn: the image's rows are blank, and
        // the line above's descenders stop short of them.
        for y in image_y..image_y + 60 {
            for x in page_box.left..page_box.right {
                assert!(fb.pixel(x as usize, y as usize), "ink at {x},{y}");
            }
        }
        draw_image_placeholder(
            &mut fb,
            &ReaderImage {
                x: image_x,
                y: image_y,
                width: 200,
                height: 60,
                slot: Some(1),
                alt: "A figure",
                alt_font: body_font(settings, FontStyle::Italic),
            },
        );
        // The placeholder outlines the rect and writes the alt inside it,
        // and nothing else (the token's text) was drawn.
        let (x0, y0) = (image_x as usize, image_y as usize);
        let (x1, y1) = (x0 + 199, y0 + 59);
        assert!(!fb.pixel(x0, y0) && !fb.pixel(x1, y1) && !fb.pixel(x0, y1));
        let inside_ink = (y0 + 1..y1)
            .flat_map(|y| (x0 + 1..x1).map(move |x| (x, y)))
            .filter(|&(x, y)| !fb.pixel(x, y))
            .count();
        assert!(inside_ink > 50, "alt text drawn inside");
        let outside_ink = (y0 - 2..y1 + 20)
            .flat_map(|y| (0..fb.frame_width()).map(move |x| (x, y)))
            .filter(|&(x, y)| (x < x0 || x > x1 || y < y0 || y > y1) && !fb.pixel(x, y))
            .count();
        assert_eq!(outside_ink, 0, "nothing beside or below the box");
    }

    /// A line's text with `{n}` standing for inline image `n` of `images`.
    fn inline_text(template: &str, images: &[(u16, u16, u16)]) -> std::string::String {
        let mut text = std::string::String::from(template);
        for (index, &(slot, width, height)) in images.iter().enumerate() {
            let mut out = [0u8; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
            let token = proto::image::token::encode_inline_image_token(
                InlineImageToken {
                    slot,
                    width,
                    height,
                },
                &mut out,
            );
            text = text.replace(&std::format!("{{{index}}}"), token);
        }
        text
    }

    /// Body lines, some holding inline images: each line's text, alignment,
    /// whether it ends its paragraph, and its tallest image (0 for none).
    fn inline_blocks(
        lines: &[(std::string::String, TextAlign, bool, u16)],
        settings: TypeSettings,
        page_box: PageBox,
    ) -> ImageBlocks {
        let mut source = ImageBlocks::new(&std::vec![None; lines.len()], settings, page_box);
        for (block, (text, align, _, tallest)) in source.blocks.iter_mut().zip(lines) {
            block.0.align = *align;
            if *tallest > 0 {
                block.0.image_height = BlockRecord::inline_image_field(*tallest);
            }
            block.1 = text.clone();
        }
        source.ends = lines.iter().map(|line| line.2).collect();
        source
    }

    #[test]
    fn inline_images_fit_the_cap_and_the_narrowest_line() {
        for page_box in [PageBox::LANDSCAPE, PageBox::PORTRAIT] {
            let narrowest = (page_box.right - page_box.left - 34 - READER_WRAP_SAFETY) as u16;
            // Euclid's symbol keeps its size; Alice's drop cap is capped.
            assert_eq!(fit_inline_image(page_box, 17, 12), (17, 12));
            assert_eq!(fit_inline_image(page_box, 75, 75), (64, 64));
            assert_eq!(fit_inline_image(page_box, 14, 31), (14, 31));
            // A banner is held to the narrowest line.
            let (width, height) = fit_inline_image(page_box, 4000, 60);
            assert_eq!(width, narrowest);
            assert!((1..60).contains(&height));
            for (src_w, src_h) in [(1, 1), (640, 900), (64, 64), (65, 65), (5000, 3), (3, 5000)] {
                let (width, height) = fit_inline_image(page_box, src_w, src_h);
                assert!(height <= INLINE_IMAGE_MAX_HEIGHT && width <= narrowest);
                assert!(u32::from(width) <= src_w && u32::from(height) <= src_h);
                assert!(width >= 1 && height >= 1);
                // Never larger than the image would be alone in a paragraph.
                let (block_w, block_h) = fit_image(page_box, src_w, src_h);
                assert!(width <= block_w && height <= block_h);
            }
        }
        // What goes inside a line, in every orientation at once.
        assert!(fits_inline(17, 12) && fits_inline(75, 75));
        assert!(!fits_inline(640, 900));
    }

    /// A text line, a line with an image `height` rows tall inside it, and
    /// another text line: their baselines and the image's rows.
    fn text_inline_text(
        settings: TypeSettings,
        text: &str,
        height: u16,
    ) -> ([i16; 3], (i16, i16), ImageBlocks) {
        let line = inline_text(&std::format!("{text} {{0}} {text}"), &[(9, 20, height)]);
        let source = inline_blocks(
            &[
                (text.into(), TextAlign::Left, false, 0),
                (line, TextAlign::Left, false, height),
                (text.into(), TextAlign::Left, true, 0),
            ],
            settings,
            PageBox::LANDSCAPE,
        );
        let page = page_record_at(&source, 0);
        assert_eq!(page.block_count, 3, "{settings:?}");
        let mut baselines = [0; 3];
        let mut index = 0;
        for_each_drawable_block(&source, page, |block| {
            baselines[index] = block.y;
            index += 1;
            true
        });
        let mut rows = None;
        let mut fb = Framebuffer::new();
        draw_reading_page_body(&mut fb, &source, page, |_, image| {
            rows = Some((image.y, image.y + image.height as i16));
        });
        (baselines, rows.expect("an image"), source)
    }

    #[test]
    fn every_glyph_clears_an_inline_image_by_a_row_above_and_below() {
        for settings in every_body_type() {
            let advance = line_advance(settings, TextRole::Body);
            for height in [1, 12, 20, 31, 48, 64] {
                let (baselines, (top, end), _) = text_inline_text(settings, "line", height);
                // The image stands on its line's baseline.
                assert_eq!(end, baselines[1], "{settings:?} {height}");
                assert_eq!(end - top, height as i16);
                // Its line is only as tall as it must be above the baseline,
                // and keeps the bottom gap below.
                assert_eq!(
                    baselines[1] - baselines[0],
                    advance.max(image_top_gap(settings) + height as i16),
                    "{settings:?} {height}"
                );
                assert_eq!(
                    baselines[2] - baselines[1],
                    advance + image_bottom_gap(settings),
                    "{settings:?} {height}"
                );
                for style in STYLES {
                    let font = body_font(settings, style);
                    for (index, metric) in font.metrics.iter().enumerate() {
                        let codepoint = font.codepoints[index];
                        let first = i16::from(metric.y_offset);
                        let last = first + i16::from(metric.height) - 1;
                        assert!(
                            baselines[0] + last < top - 1,
                            "{settings:?} {style:?} U+{codepoint:04X} reaches row {} above an inline image at {top}",
                            baselines[0] + last
                        );
                        assert!(
                            baselines[2] + first > end,
                            "{settings:?} {style:?} U+{codepoint:04X} reaches row {} below an inline image ending at {end}",
                            baselines[2] + first
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn real_ink_clears_inline_images_on_the_page() {
        // The deepest and the tallest glyphs, in every style, on the lines
        // around a line holding an image.
        let mut text = std::string::String::new();
        for style in STYLES {
            text.push(STYLE_MARKER);
            text.push(style_marker_code(style));
            text.push_str("\u{1EB2}\u{1E4C}\u{C9}\u{C5}\u{122}gjpqy ");
        }
        let text = text.trim_end();
        for settings in every_body_type() {
            for height in [12, 40, 64] {
                let (_, (top, end), source) = text_inline_text(settings, text, height);
                let page = page_record_at(&source, 0);
                let mut fb = Framebuffer::new();
                let mut rect = None;
                draw_reading_page_body(&mut fb, &source, page, |_, image| {
                    rect = Some((image.x, image.width));
                });
                let (x, width) = rect.expect("an image");
                let inked = |y: i16| {
                    (x as usize..x as usize + width as usize)
                        .any(|column| !fb.pixel(column, y as usize))
                };
                // Nothing drawn in the image's rect or the rows that keep it
                // clear: the image draws there, and nothing else may.
                for y in top - 1..=end {
                    assert!(
                        !inked(y),
                        "{settings:?} {height}: ink at row {y}, image {top}..{end}"
                    );
                }
            }
        }
    }

    #[test]
    fn inline_images_stand_in_their_line_where_its_text_leaves_room() {
        let settings = TypeSettings::DEFAULT;
        let images = [(4, 17, 12), (5, 64, 64)];
        let line = inline_text("Complete the {0} AEBG and {1}HEY", &images);
        let source = inline_blocks(
            &[(line.clone(), TextAlign::Left, true, 64)],
            settings,
            PageBox::LANDSCAPE,
        );
        let page = page_record_at(&source, 0);
        let mut drawn = std::vec::Vec::new();
        let mut fb = Framebuffer::new();
        draw_reading_page_body(&mut fb, &source, page, |_, image| {
            drawn.push((
                image.x,
                image.y,
                image.width,
                image.height,
                image.slot,
                std::string::String::from(image.alt),
            ));
        });
        let baseline = PageBox::LANDSCAPE.top + inline_line_ascent(settings, source.blocks[0].0);
        let indent = paragraph_indent(settings.size);
        let left = PageBox::LANDSCAPE.left + indent;
        let before =
            |prefix: &str| left + styled_text_ink_width(prefix, settings, FontStyle::Regular);
        assert_eq!(
            drawn,
            [
                (
                    before("Complete the "),
                    baseline - 12,
                    17,
                    12,
                    Some(4),
                    std::string::String::new()
                ),
                (
                    before("Complete the ")
                        + 17
                        + styled_text_ink_width(" AEBG and ", settings, FontStyle::Regular),
                    baseline - 64,
                    64,
                    64,
                    Some(5),
                    std::string::String::new(),
                ),
            ]
        );
        // The line's width counts each image as its width.
        assert_eq!(
            inline_line_ink_width(&line, settings, FontStyle::Regular),
            styled_text_ink_width("Complete the  AEBG and HEY", settings, FontStyle::Regular)
                + 17
                + 64
        );
        // Placeholders outline each image in place and write nothing else.
        let mut fb = Framebuffer::new();
        draw_reading_page_body(&mut fb, &source, page, draw_image_placeholder);
        let (x, y, width, height, _, _) = drawn[0].clone();
        let (x, y) = (x as usize, y as usize);
        assert!(!fb.pixel(x, y) && !fb.pixel(x + width as usize - 1, y + height as usize - 1));
        assert!(fb.pixel(x + 3, y + 3), "an outline, empty inside");
    }

    #[test]
    fn pages_list_the_images_inside_their_lines() {
        let settings = TypeSettings::DEFAULT;
        let page_box = PageBox::LANDSCAPE;
        let mut source = inline_blocks(
            &[
                ("plain".into(), TextAlign::Left, true, 0),
                (
                    inline_text("a {0} b {1}", &[(3, 17, 12), (4, 30, 40)]),
                    TextAlign::Left,
                    true,
                    40,
                ),
                ("plain".into(), TextAlign::Left, true, 0),
            ],
            settings,
            page_box,
        );
        let page = |first_block, block_count| PageRecord {
            first_block,
            block_count,
        };
        assert!(!page_has_images(&source, page(0, 1)));
        assert!(page_has_images(&source, page(1, 1)));
        // Images inside a line are not a picture: no full refresh.
        assert!(!page_has_image_blocks(&source, page(1, 1)));
        let list = |source: &ImageBlocks| {
            let mut seen = std::vec::Vec::new();
            for_each_page_image(source, page(0, source.blocks.len() as u16), |slot, w, h| {
                seen.push((slot, w, h));
                true
            });
            seen
        };
        assert_eq!(list(&source), [(3, 17, 12), (4, 30, 40)]);
        // With an image block among them, in reading order; and a visit
        // that says stop, stops.
        let mut out = [0u8; proto::image::token::IMAGE_TOKEN_MAX_BYTES];
        let token =
            proto::image::token::encode_image_token(7, 300, Some("A plate"), &mut out).unwrap();
        source.blocks[0].0.image_height = 200;
        source.blocks[0].0.align = TextAlign::Center;
        source.blocks[0].1 = token.into();
        assert_eq!(list(&source), [(7, 300, 200), (3, 17, 12), (4, 30, 40)]);
        let mut first = None;
        for_each_page_image(&source, page(0, 3), |slot, _, _| {
            first.get_or_insert(slot);
            false
        });
        assert_eq!(first, Some(7));
    }

    #[test]
    fn damaged_inline_heights_stay_within_the_cap() {
        let settings = TypeSettings::DEFAULT;
        // A record whose height passes the cap, holding a token taller
        // than its record: the line is no taller than the cap allows, and
        // the image no taller than its line.
        let source = inline_blocks(
            &[
                (
                    inline_text("x {0}", &[(1, 900, 900)]),
                    TextAlign::Left,
                    true,
                    0x7FFF,
                ),
                (
                    inline_text("y {0}", &[(1, 20, 60)]),
                    TextAlign::Left,
                    true,
                    10,
                ),
            ],
            settings,
            PageBox::LANDSCAPE,
        );
        let most =
            image_top_gap(settings) + INLINE_IMAGE_MAX_HEIGHT as i16 + image_bottom_gap(settings);
        assert_eq!(block_height(&source, 0), most);
        let mut seen = std::vec::Vec::new();
        for_each_page_image(&source, page_record_at(&source, 0), |_, w, h| {
            seen.push((w, h));
            true
        });
        let column = (PageBox::LANDSCAPE.right - PageBox::LANDSCAPE.left) as u16;
        assert_eq!(seen, [(column, INLINE_IMAGE_MAX_HEIGHT), (20, 10)]);
    }

    #[test]
    fn portrait_sheet_overlays_the_footer_instead_of_reserving_space() {
        let frame_height = FbFrame::Portrait.height() as i16;
        let sheet_top = frame_height - PORTRAIT_READING_SHEET_HEIGHT;
        // The page counter baseline (frame_height - 3 - PORTRAIT_FOOTER_LIFT,
        // drawn by `draw_reading_page_counter_aligned`) falls inside the
        // summoned band: the sheet covers the footer while up rather than the
        // page keeping its furniture above a permanently reserved zone.
        assert!(frame_height - 3 - PORTRAIT_FOOTER_LIFT > sheet_top);
        // The page box runs under the band too — body text keeps the
        // full-height page when the sheet is down.
        assert!(PageBox::PORTRAIT.bottom > sheet_top);
    }

    #[test]
    fn portrait_footer_clears_the_bottom_bezel_shadow() {
        let frame_height = FbFrame::Portrait.height() as i16;
        assert_eq!(
            PageBox::PORTRAIT.bottom,
            frame_height - 23 - PORTRAIT_FOOTER_LIFT
        );
    }

    /// The rule shows only with a percent, beside the counter on either side.
    #[test]
    fn reading_page_counter_with_progress_draws_rule() {
        let footer = |frame: FbFrame, left: bool, percent: Option<u8>| {
            let mut fb = Framebuffer::new();
            fb.set_frame(frame);
            fb.clear(true);
            draw_reading_page_counter_with_progress(&mut fb, "1/2", left, percent);
            fb.bytes().to_vec()
        };
        for (frame, left) in [
            (FbFrame::Landscape, false),
            (FbFrame::LandscapeFlipped, true),
        ] {
            assert_ne!(footer(frame, left, None), footer(frame, left, Some(50)));
        }
    }

    #[test]
    fn only_body_paragraph_openings_take_the_first_line_indent() {
        let blocks = IndentBlocks {
            //                0               1               2
            roles: &[
                TextRole::Body,
                TextRole::Body,
                TextRole::Body,
                TextRole::Heading1,
                TextRole::Body,
                TextRole::BlockQuote,
            ],
            aligns: &[
                TextAlign::Justify,
                TextAlign::Justify,
                TextAlign::Left,
                TextAlign::Center,
                TextAlign::Center,
                TextAlign::Left,
            ],
            // block 0 opens (index 0); block 1 continues it (0 did not end a
            // paragraph); block 2 opens (1 ended one); the rest each open.
            ends: &[false, true, true, true, true, true],
            texts: &[],
        };
        let indent = paragraph_indent(FontSize::Medium);
        assert_eq!(block_first_line_indent(&blocks, 0), indent, "opening line");
        assert_eq!(block_first_line_indent(&blocks, 1), 0, "continuation line");
        assert_eq!(block_first_line_indent(&blocks, 2), indent, "next opening");
        assert_eq!(block_first_line_indent(&blocks, 3), 0, "heading");
        assert_eq!(block_first_line_indent(&blocks, 4), 0, "centered body");
        assert_eq!(block_first_line_indent(&blocks, 5), 0, "blockquote");
    }

    #[test]
    fn flush_left_opening_paragraphs_follow_headings_breaks_and_blockquotes() {
        use TextAlign::{Center, Justify, Left};
        use TextRole::{BlockQuote, Body, Heading2, Heading3};
        let blocks = IndentBlocks {
            roles: &[
                Heading2, Body, Body, Body, Body, Body, BlockQuote, BlockQuote, Body, Heading3,
                Heading3, Body, Body, Body, Body, Body, Body,
            ],
            aligns: &[
                Center, Justify, Justify, Justify, Center, Left, Left, Left, Justify, Center,
                Center, Left, Center, Justify, Center, Center, Justify,
            ],
            ends: &[
                true, false, true, true, true, true, false, true, true, false, true, true, true,
                true, false, true, true,
            ],
            texts: &[
                "Chapter",
                "Opens flush",
                "and goes on.",
                "A second paragraph.",
                "* * *",
                "After the break.",
                "A quoted line",
                "of two.",
                "After the quote.",
                "A heading",
                "of two lines",
                "After the heading.",
                "A centered line of words.",
                "After the words.",
                "Verse that ends",
                "...",
                "After the verse.",
            ],
        };
        let indent = paragraph_indent(FontSize::Medium);
        let expected = [
            (1, 0, "after a heading"),
            (2, 0, "its continuation"),
            (3, indent, "the paragraph after that"),
            (5, 0, "after a scene break"),
            (8, 0, "after a block quote"),
            (11, 0, "after a two-line heading"),
            (13, indent, "after centered words"),
            (16, indent, "after a centered paragraph ending in marks"),
        ];
        for (index, want, what) in expected {
            assert_eq!(block_first_line_indent(&blocks, index), want, "{what}");
        }
    }

    #[test]
    fn a_carried_centered_paragraph_tail_is_not_a_scene_break() {
        let mut source = ImageBlocks::new(&[None, None], TypeSettings::DEFAULT, PageBox::LANDSCAPE);
        source.blocks[0].0.align = TextAlign::Center;
        source.blocks[0].1 = "—".into();
        source.ends = std::vec![true, true];
        source.starts = Some(std::vec![false, true]);
        assert!(!suppresses_following_indent(&source, 0));
        assert_eq!(
            block_first_line_indent(&source, 1),
            paragraph_indent(source.settings.size)
        );
        source.starts = Some(std::vec![true, true]);
        assert!(suppresses_following_indent(&source, 0));
        assert_eq!(block_first_line_indent(&source, 1), 0);
    }

    #[test]
    fn scene_breaks_are_lines_of_marks_alone() {
        let styled = |text: &str| {
            let mut line = std::string::String::new();
            line.push(STYLE_MARKER);
            line.push(style_marker_code(FontStyle::Bold));
            line.push_str(text);
            line
        };
        for text in [
            "* * *",
            "***",
            "---",
            "\u{2014}",
            "\u{2022} \u{2022} \u{2022}",
            "\u{2766}",
            "~",
            "\u{2026}",
            styled("* * *").as_str(),
        ] {
            assert!(is_scene_break_text(text), "{text:?}");
        }
        let mut token = [0u8; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
        let image = proto::image::token::encode_inline_image_token(
            InlineImageToken {
                slot: 1,
                width: 20,
                height: 20,
            },
            &mut token,
        );
        for text in [
            "",
            "   ",
            "Chapter 2",
            "* 1 *",
            "II",
            "- the end -",
            styled("").as_str(),
            image,
        ] {
            assert!(!is_scene_break_text(text), "{text:?}");
        }
    }

    #[test]
    fn first_line_indent_never_reduces_the_wrapped_line_count() {
        let font = body_font(TypeSettings::DEFAULT, FontStyle::Regular);
        let indent = paragraph_indent(FontSize::Medium);
        let max_width = READER_RIGHT_X - READER_LEFT_X;
        for sample in SAMPLES {
            let flush = wrapped_line_count(font, sample, max_width, 0);
            let indented = wrapped_line_count(font, sample, max_width, indent);
            assert!(
                indented >= flush,
                "indent must not drop lines: {sample:?} {flush} -> {indented}"
            );
        }
    }

    /// Reference implementation: measure the whole string from scratch,
    /// exactly as the pre-incremental firmware code did.
    fn naive_text_ink_width(font: &'static BitmapFont, text: &str) -> i16 {
        let mut advance_fp = 0i32;
        let mut right = 0i16;
        let mut previous = None;
        for ch in text.chars() {
            let codepoint = if ch as u32 > u16::MAX as u32 {
                b'?' as u16
            } else {
                ch as u16
            };
            let (drawn, metric) = if let Some((metric, _)) = font.glyph(codepoint) {
                (codepoint, metric)
            } else if let Some((metric, _)) = font.glyph(b'?' as u16) {
                (b'?' as u16, metric)
            } else {
                advance_fp += 8 << 4;
                right = right.max(fixed_ceil(advance_fp));
                continue;
            };
            if let Some(left) = previous {
                advance_fp += font.kerning_adjust_fp(left, drawn) as i32;
            }
            let advance = fixed_round(advance_fp);
            let glyph_right = advance + metric.x_offset as i16 + metric.width as i16;
            right = right.max(glyph_right);
            advance_fp += metric.advance_fp as i32;
            previous = Some(drawn);
        }
        right.max(fixed_ceil(advance_fp))
    }

    /// Reference wrap: re-measures every candidate line per word, exactly
    /// as the pre-incremental firmware code did.
    fn naive_next_wrapped_line(
        text: &str,
        mut cursor: usize,
        font: &'static BitmapFont,
        x: i16,
        max_x: i16,
    ) -> Option<(usize, usize, usize)> {
        let bytes = text.as_bytes();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            return None;
        }

        let mut scan = cursor;
        let mut best_end = cursor;
        let mut best_next = cursor;
        while scan < bytes.len() {
            let word_start = scan;
            while scan < bytes.len() && !bytes[scan].is_ascii_whitespace() {
                scan += 1;
            }
            let word_end = scan;
            let candidate = &text[cursor..word_end];
            if x + naive_text_ink_width(font, candidate) + READER_WRAP_SAFETY > max_x {
                if best_end == cursor {
                    return Some((word_start, word_end, word_end));
                }
                return Some((cursor, best_end, best_next));
            }
            best_end = word_end;
            while scan < bytes.len() && bytes[scan].is_ascii_whitespace() {
                scan += 1;
            }
            best_next = scan;
        }

        Some((cursor, best_end, best_next.max(best_end)))
    }

    const SAMPLES: &[&str] = &[
        "",
        " ",
        "word",
        "two words",
        "It was the best of times, it was the worst of times, it was the age of wisdom.",
        "  leading and   irregular   spacing between words  ",
        "Supercalifragilisticexpialidocious-antidisestablishmentarianism-longword",
        "short a b c d e f g h i j k l m n o p q r s t u v w x y z",
        "punctuation, everywhere! (parentheses) \"quotes\" -- dashes; colons: done.",
        "tabs\tand\nnewlines\ras whitespace",
        "non-latin \u{4e16}\u{754c} mixed with latin text and \u{20ac} symbols",
        "beyond bmp \u{1F600} falls back to question mark",
    ];

    const STYLES: [FontStyle; 4] = [
        FontStyle::Regular,
        FontStyle::Italic,
        FontStyle::Bold,
        FontStyle::BoldItalic,
    ];

    const ALL_SETTINGS: [TypeSettings; 54] = {
        let sizes = [FontSize::Small, FontSize::Medium, FontSize::Large];
        let spacings = [
            LineSpacing::Compact,
            LineSpacing::Normal,
            LineSpacing::Relaxed,
        ];
        let weights = [FontWeight::Normal, FontWeight::Heavy];
        let families = [
            FontFamily::Literata,
            FontFamily::Merriweather,
            FontFamily::Custom,
        ];
        let mut out = [TypeSettings::DEFAULT; 54];
        let mut i = 0;
        while i < 3 {
            let mut j = 0;
            while j < 3 {
                let mut k = 0;
                while k < 2 {
                    let mut l = 0;
                    while l < 3 {
                        out[((i * 3 + j) * 2 + k) * 3 + l] = TypeSettings {
                            size: sizes[i],
                            spacing: spacings[j],
                            weight: weights[k],
                            family: families[l],
                            alignment: display::font::Alignment::Justified,
                            suppress_images: false,
                            margins: display::font::Margins::Narrow,
                            pack: 0,
                        };
                        l += 1;
                    }
                    k += 1;
                }
                j += 1;
            }
            i += 1;
        }
        out
    };

    fn fonts() -> [&'static BitmapFont; 4] {
        STYLES.map(|style| body_font(TypeSettings::DEFAULT, style))
    }

    #[test]
    fn ink_width_matches_naive_reference() {
        for font in fonts() {
            for sample in SAMPLES {
                assert_eq!(
                    text_ink_width(font, sample),
                    naive_text_ink_width(font, sample),
                    "sample {sample:?}"
                );
            }
        }
    }

    #[test]
    fn next_wrapped_line_matches_naive_reference() {
        for font in fonts() {
            for sample in SAMPLES {
                for max_x in [40i16, 120, 300, 784] {
                    for x in [0i16, 8, 32] {
                        let mut cursor = 0usize;
                        loop {
                            let fast = next_wrapped_line(sample, cursor, font, x, max_x);
                            let slow = naive_next_wrapped_line(sample, cursor, font, x, max_x);
                            assert_eq!(fast, slow, "sample {sample:?} x {x} max_x {max_x}");
                            let Some((_, _, next_cursor)) = fast else {
                                break;
                            };
                            assert!(next_cursor > cursor, "wrap must make progress");
                            cursor = next_cursor;
                            if cursor >= sample.len() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn styled_width_matches_unstyled_when_unmarked() {
        for settings in ALL_SETTINGS {
            for style in STYLES {
                for sample in SAMPLES {
                    assert_eq!(
                        styled_text_ink_width(sample, settings, style),
                        naive_text_ink_width(body_font(settings, style), sample),
                        "sample {sample:?} settings {settings:?}"
                    );
                }
            }
        }
    }

    const ALL_MARGINS: [Margins; 3] = [Margins::Narrow, Margins::Book, Margins::Wide];

    /// Every setting the layout config and key carry, with `margins`.
    fn every_layout(margins: Margins) -> impl Iterator<Item = (TypeSettings, bool)> {
        [false, true].into_iter().flat_map(move |portrait| {
            [
                display::font::Alignment::Justified,
                display::font::Alignment::Left,
            ]
            .into_iter()
            .flat_map(move |alignment| {
                [false, true].into_iter().flat_map(move |suppress_images| {
                    ALL_SETTINGS.iter().map(move |settings| {
                        let settings = TypeSettings {
                            alignment,
                            suppress_images,
                            margins,
                            ..*settings
                        };
                        (settings, portrait)
                    })
                })
            })
        })
    }

    /// The config as it was computed before the Margins setting.
    fn config_before_margins(settings: TypeSettings, portrait: bool) -> u16 {
        ((settings.alignment as u16) << 15)
            | ((settings.suppress_images as u16) << 13)
            | ((READER_LAYOUT_VERSION + PANEL_LAYOUT_SALT) << 8)
            | ((portrait as u16) << 7)
            | ((settings.family as u16) << 5)
            | ((settings.weight as u16) << 4)
            | ((settings.size as u16) << 2)
            | settings.spacing as u16
    }

    /// The key as it was computed before the Margins setting.
    fn key_before_margins(settings: TypeSettings, portrait: bool) -> u8 {
        (((config_before_margins(settings, portrait) >> 2) & 0x3F) as u8)
            | ((settings.alignment as u8) << 6)
            | ((settings.suppress_images as u8) << 7)
    }

    #[test]
    fn layout_configs_are_distinct_per_type_settings_and_page_box() {
        let mut seen = std::vec::Vec::new();
        for margins in ALL_MARGINS {
            for (settings, portrait) in every_layout(margins) {
                let config = reader_layout_config(settings, portrait);
                assert!(
                    !seen.contains(&config),
                    "duplicate layout config {config} for {settings:?} portrait={portrait}"
                );
                seen.push(config);
            }
        }
        assert_eq!(seen.len(), 3 * 8 * ALL_SETTINGS.len());
    }

    #[test]
    fn narrow_layout_configs_and_keys_predate_the_margins_setting() {
        // Caches built before the setting carry these configs under these
        // file names. A reader on Narrow keeps reading them.
        for (settings, portrait) in every_layout(Margins::Narrow) {
            assert_eq!(
                reader_layout_config(settings, portrait),
                u32::from(config_before_margins(settings, portrait)),
                "{settings:?} portrait={portrait}"
            );
            assert_eq!(
                layout_key(settings, portrait),
                key_before_margins(settings, portrait)
            );
        }
    }

    #[test]
    fn side_margins_share_the_layout_key_and_mark_the_config() {
        let mut before = std::vec::Vec::new();
        for (settings, portrait) in every_layout(Margins::Narrow) {
            before.push(config_before_margins(settings, portrait));
        }
        for margins in [Margins::Book, Margins::Wide] {
            for (settings, portrait) in every_layout(margins) {
                let narrow = TypeSettings {
                    margins: Margins::Narrow,
                    ..settings
                };
                // The key has no bit for margins, so the file names stay.
                assert_eq!(layout_key(settings, portrait), layout_key(narrow, portrait));

                let config = reader_layout_config(settings, portrait);
                // Firmware from before the setting reads the low half. No
                // config it computes equals one with side margins.
                assert!(!before.contains(&(config as u16)), "{settings:?}");
                assert_eq!((config >> 16) & 3, margins as u32);
                assert_eq!((config >> 18) & 3, settings.size as u32);
                assert_eq!(config >> 20, 0);
                // Spacing alone still sits in bits 0 and 1, which the
                // section loader masks off to reuse wrapped lines.
                let compact = TypeSettings {
                    spacing: LineSpacing::Compact,
                    ..settings
                };
                assert_eq!(
                    config & !0b11,
                    reader_layout_config(compact, portrait) & !0b11
                );
            }
        }
    }

    #[test]
    fn page_box_moves_both_sides_in_for_each_margin() {
        let frame = [PageBox::LANDSCAPE, PageBox::PORTRAIT];
        for (portrait, insets) in [(false, [8, 40, 72]), (true, [8, 24, 40])] {
            let frame = frame[portrait as usize];
            assert_eq!(PageBox::for_portrait(portrait), frame);
            for (margins, inset) in ALL_MARGINS.into_iter().zip(insets) {
                let page_box = PageBox::for_layout(portrait, margins);
                assert_eq!(PageBox::horizontal_inset(portrait, margins), inset);
                assert_eq!(page_box.left, inset);
                assert_eq!(page_box.right, frame.right + READER_LEFT_X - inset);
                assert_eq!((page_box.top, page_box.bottom), (frame.top, frame.bottom));
                assert_eq!(page_box.frame_box(), frame);
            }
            assert_eq!(PageBox::for_layout(portrait, Margins::Narrow), frame);
            assert_eq!(frame.frame_box(), frame);
        }
    }

    #[test]
    fn pictures_fit_the_frame_column_at_every_margin() {
        for portrait in [false, true] {
            let frame = PageBox::for_portrait(portrait);
            for margins in ALL_MARGINS {
                let page_box = PageBox::for_layout(portrait, margins);
                for (src_w, src_h) in [(1, 1), (640, 900), (1600, 900), (5000, 3), (3, 5000)] {
                    assert_eq!(
                        fit_image(page_box, src_w, src_h),
                        fit_image(frame, src_w, src_h)
                    );
                    assert_eq!(
                        fit_inline_image(page_box, src_w, src_h),
                        fit_inline_image(frame, src_w, src_h)
                    );
                }
            }
        }
    }

    #[test]
    fn an_inline_image_wider_than_a_margined_line_stays_on_the_page() {
        let settings = TypeSettings {
            margins: Margins::Wide,
            ..TypeSettings::DEFAULT
        };
        let page_box = PageBox::for_layout(false, Margins::Wide);
        let frame = page_box.frame_box();
        // A banner fitted to the frame's narrowest line is wider than the
        // text line between Wide margins.
        let (width, height) = fit_inline_image(page_box, 4000, 60);
        assert!(i16::try_from(width).unwrap() > page_box.right - page_box.left);
        let line = inline_text("{0}", &[(4, width, height)]);
        let source = inline_blocks(
            &[(line, TextAlign::Left, false, height)],
            settings,
            page_box,
        );
        let page = page_record_at(&source, 0);
        let mut drawn = std::vec::Vec::new();
        let mut fb = Framebuffer::new();
        draw_reading_page_body(&mut fb, &source, page, |_, image| {
            drawn.push((image.x, image.width));
        });
        assert_eq!(drawn, [(frame.right - width as i16, width)]);
        assert!(drawn[0].0 >= frame.left);
    }

    #[test]
    fn suppressed_layout_keys_do_not_collide_with_illustrated_keys() {
        let illustrated = TypeSettings::DEFAULT;
        let suppressed = TypeSettings {
            suppress_images: true,
            ..TypeSettings::DEFAULT
        };
        assert_eq!(reader_layout_config(illustrated, false) & 0x2000, 0);
        assert_eq!(
            reader_layout_config(suppressed, false),
            reader_layout_config(illustrated, false) | 0x2000
        );
        assert_ne!(
            layout_key(illustrated, false),
            layout_key(suppressed, false)
        );
        assert_ne!(layout_key(illustrated, true), layout_key(suppressed, true));
    }

    #[test]
    fn justified_layout_configs_predate_the_alignment_setting() {
        // Caches built before the setting existed carry these configs; a
        // justified reader must keep reading them without a rebuild.
        let config = reader_layout_config(TypeSettings::DEFAULT, false);
        assert_eq!(config & 0x8000, 0);
        let left = TypeSettings {
            alignment: display::font::Alignment::Left,
            ..TypeSettings::DEFAULT
        };
        assert_eq!(reader_layout_config(left, false), config | 0x8000);
    }

    #[test]
    fn left_alignment_only_overrides_justified_text() {
        let left = TypeSettings {
            alignment: display::font::Alignment::Left,
            ..TypeSettings::DEFAULT
        };
        assert_eq!(effective_align(TextAlign::Justify, left), TextAlign::Left);
        assert_eq!(effective_align(TextAlign::Center, left), TextAlign::Center);
        assert_eq!(effective_align(TextAlign::Left, left), TextAlign::Left);
        assert_eq!(
            effective_align(TextAlign::Justify, TypeSettings::DEFAULT),
            TextAlign::Justify
        );
    }

    #[test]
    fn justification_stops_short_of_gaping_word_spaces() {
        let space = 6;
        let right = 400 + READER_WRAP_SAFETY;
        // 30 px over six gaps (5 each, under two spaces) stretches, and so does
        // 36 px over three (12 each, two spaces exactly).
        assert_eq!(justify_extra(0, 370, right, 6, space), Some(30));
        assert_eq!(justify_extra(0, 364, right, 3, space), Some(36));
        // 40 px over three gaps (over 13 each) would gape: natural spacing.
        assert_eq!(justify_extra(0, 360, right, 3, space), None);
        // Lines under two thirds of the measure never stretch.
        assert_eq!(justify_extra(0, 250, right, 40, space), None);
    }

    #[test]
    fn hanging_punctuation_overhang_protrudes_light_marks_only() {
        // Three quarters of a period, comma or hyphen, half a closing quote,
        // rounded, and no more than the cap.
        assert_eq!(hanging_overhang_for_advance('.', 4), 3);
        assert_eq!(hanging_overhang_for_advance(',', 2), 2);
        assert_eq!(hanging_overhang_for_advance('-', 5), MAX_HANGING_OVERHANG);
        assert_eq!(hanging_overhang_for_advance('\u{2010}', 3), 2);
        assert_eq!(hanging_overhang_for_advance('\u{201D}', 6), 3);
        assert_eq!(hanging_overhang_for_advance('\u{2019}', 5), 3);
        assert_eq!(hanging_overhang_for_advance('"', 40), MAX_HANGING_OVERHANG);
        for heavy in [
            'a', '7', '!', '?', ';', ':', ')', '\u{2014}', '\u{201C}', '\u{2026}',
        ] {
            assert_eq!(hanging_overhang_for_advance(heavy, 12), 0, "{heavy:?}");
        }
        assert_eq!(hanging_overhang_for_advance('.', -3), 0);

        // The mark is the last thing drawn, in the style it is drawn in.
        let regular = FontStyle::Regular;
        let italic = |text: &str| {
            let mut line = std::string::String::from("plain ");
            line.push(STYLE_MARKER);
            line.push(style_marker_code(FontStyle::Italic));
            line.push_str(text);
            line
        };
        assert_eq!(hanging_tail("the end.", regular), Some(('.', regular)));
        assert_eq!(hanging_tail("the end. ", regular), Some(('.', regular)));
        assert_eq!(
            hanging_tail(&italic("slanted,"), regular),
            Some((',', FontStyle::Italic))
        );
        assert_eq!(hanging_tail("the end", regular), None);
        assert_eq!(hanging_tail("the end!", regular), None);
        assert_eq!(hanging_tail("", regular), None);
        let mut token = [0u8; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
        let image = proto::image::token::encode_inline_image_token(
            InlineImageToken {
                slot: 1,
                width: 20,
                height: 20,
            },
            &mut token,
        );
        let ends_in_image = std::format!("a mark. {image}");
        assert_eq!(hanging_tail(&ends_in_image, regular), None);
        let image_then_mark = std::format!("{image} and a mark.");
        assert_eq!(
            hanging_tail(&image_then_mark, regular),
            Some(('.', regular))
        );

        // In a real face the hang is some pixels and inside the cap.
        for settings in [
            TypeSettings::DEFAULT,
            TypeSettings {
                size: FontSize::Large,
                ..TypeSettings::DEFAULT
            },
        ] {
            for text in ["the end.", "the end,", "well-", "said.\u{201D}"] {
                let hang = hanging_overhang(text, settings, regular);
                assert!((1..=MAX_HANGING_OVERHANG).contains(&hang), "{text:?}");
            }
            assert_eq!(hanging_overhang("the end", settings, regular), 0);
        }
    }

    /// Where the ink of the one line drawn in `fb` ends: the column after
    /// its last dark pixel.
    fn ink_right_edge(fb: &Framebuffer) -> i16 {
        (0..fb.frame_width())
            .rev()
            .find(|&x| (0..120).any(|y| !fb.pixel(x, y)))
            .map_or(0, |x| x as i16 + 1)
    }

    /// The builder judges a line by `justify_extra` and the page draws it.
    /// A line the judge sets flush right moves its last mark out by the
    /// slack, plus the hang of a light mark. A line it declines draws as
    /// it does at natural spacing. An exactly full line hangs its mark too.
    #[test]
    fn a_justified_line_ends_where_the_judge_and_the_overhang_say() {
        let x = 12;
        let baseline = 60;
        let regular = FontStyle::Regular;
        let mut styled = std::string::String::from("A line of words that ends in a ");
        styled.push(STYLE_MARKER);
        styled.push(style_marker_code(FontStyle::Italic));
        styled.push_str("slanted mark,");
        let lines = [
            "The quick brown fox jumps over the lazy dog.",
            "The quick brown fox jumps over the lazy dog",
            "The quick brown fox jumps over the lazy dog!",
            "A line that stops for breath at a comma,",
            "She said it was the best of all the well-",
            "\u{201C}It was the best of times,\u{201D}",
            styled.as_str(),
        ];
        let (mut hung, mut flush, mut ragged, mut full) = (0, 0, 0, 0);
        for settings in [
            TypeSettings::DEFAULT,
            TypeSettings {
                family: display::font::FontFamily::Merriweather,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Large,
                ..TypeSettings::DEFAULT
            },
        ] {
            for text in lines {
                let gaps = justify_gap_count(text);
                let natural = styled_text_ink_width(text, settings, regular);
                let space = word_space_width(settings, regular);
                let overhang = hanging_overhang(text, settings, regular);
                // The measured width bounds the ink, by the last glyph's
                // bearing, so the drawn edge is compared with the line's
                // own edge at natural spacing.
                let mut fb = Framebuffer::new();
                draw_styled_line(&mut fb, settings, text, x, baseline, regular);
                let natural_edge = ink_right_edge(&fb);
                assert!(natural_edge <= x + natural, "{text:?}");
                // Slack from none to more than the judge will stretch.
                for slack in [0, 1, 3, 7, 12, 25, 60, 200] {
                    let right = x + natural + slack + READER_WRAP_SAFETY;
                    let judged = justify_extra(x, natural, right, gaps, space);
                    let set_flush = judged.is_some() || slack == 0;
                    let mut fb = Framebuffer::new();
                    draw_justified_styled_line(
                        &mut fb, settings, text, x, baseline, right, regular,
                    );
                    let moved = ink_right_edge(&fb) - natural_edge;
                    let context = std::format!("{text:?} with {slack} to spare, {settings:?}");
                    if set_flush {
                        // Words drawn one by one round a pixel apart from
                        // the line drawn whole.
                        assert!(
                            (moved - (slack + overhang)).abs() <= 1,
                            "{context}: {moved}"
                        );
                    } else {
                        assert_eq!(moved, 0, "{context}");
                    }
                    assert!(ink_right_edge(&fb) <= right, "{context}: past the page box");
                    match (set_flush, overhang > 0) {
                        (true, true) => hung += 1,
                        (true, false) => flush += 1,
                        (false, _) => ragged += 1,
                    }
                    full += usize::from(slack == 0 && overhang > 0);
                }
            }
        }
        assert!(
            hung > 20 && flush > 10 && ragged > 20 && full > 5,
            "every kind of line must be drawn: {hung} {flush} {ragged} {full}"
        );
    }

    /// A line holding an inline image hangs a light last mark as a text
    /// line does, and hangs nothing when the image ends it.
    #[test]
    fn a_justified_line_with_an_inline_image_hangs_its_last_mark() {
        let settings = TypeSettings::DEFAULT;
        let regular = FontStyle::Regular;
        let images = InlineImages {
            column: 700,
            right: PageBox::LANDSCAPE.right,
            rows: 20,
            alt_font: body_font(settings, FontStyle::Italic),
        };
        let mut token = [0u8; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
        let image = proto::image::token::encode_inline_image_token(
            InlineImageToken {
                slot: 1,
                width: 20,
                height: 20,
            },
            &mut token,
        );
        let (x, baseline, slack) = (12, 60, 9);
        for (text, hangs) in [
            (
                std::format!("Some words {image} and then some more words."),
                true,
            ),
            (
                std::format!("Some words and then some more words {image}"),
                false,
            ),
        ] {
            let gaps = justify_gap_count(&text);
            let natural = inline_line_ink_width(&text, settings, regular);
            let overhang = hanging_overhang(&text, settings, regular);
            assert_eq!(overhang > 0, hangs, "{text:?}");
            let right = x + natural + slack + READER_WRAP_SAFETY;
            assert!(justify_inline_extra(x, natural, right, gaps).is_some());
            let mut fb = Framebuffer::new();
            let natural_end = draw_inline_styled_line(
                &mut fb,
                settings,
                &images,
                &text,
                x,
                baseline,
                regular,
                &mut |_, _| {},
            );
            let end = draw_justified_inline_line(
                &mut fb,
                settings,
                &images,
                &text,
                x,
                baseline,
                right,
                regular,
                &mut |_, _| {},
            );
            let moved = end - natural_end;
            assert!((moved - (slack + overhang)).abs() <= 1, "{text:?}: {moved}");
        }
    }

    #[test]
    fn hanging_punctuation_stays_inside_the_box_despite_word_rounding() {
        let settings = TypeSettings::DEFAULT;
        let style = FontStyle::Regular;
        let font = body_font(settings, style);
        let (x, baseline) = (8, 60);
        let images = InlineImages {
            column: 700,
            right: PageBox::LANDSCAPE.right,
            rows: 20,
            alt_font: font,
        };
        let mut token = [0; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
        let image = proto::image::token::encode_inline_image_token(
            InlineImageToken {
                slot: 1,
                width: 20,
                height: 20,
            },
            &mut token,
        );
        let mut overflow_cases = [0; 2];
        // Many short words accumulate rounding in the old drawer. Use
        // deliberately near-full lines on both panels without depending
        // on one board's page-box width.
        for count in 12..=24 {
            let words = std::vec!["Vo"; count].join(" ");
            for (text, inline) in [
                (std::format!("{words}."), false),
                (std::format!("{image} {words}."), true),
            ] {
                let natural = inline_line_ink_width(&text, settings, style);
                let right = x + natural + 6 + READER_WRAP_SAFETY;
                let mut fb = Framebuffer::new();
                if right >= fb.frame_width() as i16 - 4 {
                    continue;
                }
                let gaps = justify_gap_count(&text);
                let overhang = hanging_overhang(&text, settings, style);
                assert!(overhang > 0);
                if rounded_styled_ink_right(
                    &text,
                    settings,
                    style,
                    x,
                    gaps,
                    6 + overhang,
                    inline.then_some(&images),
                ) <= right
                {
                    continue;
                }
                overflow_cases[usize::from(inline)] += 1;
                if inline {
                    draw_justified_inline_line(
                        &mut fb,
                        settings,
                        &images,
                        &text,
                        x,
                        baseline,
                        right,
                        style,
                        &mut |_, _| {},
                    );
                } else {
                    draw_justified_styled_line(&mut fb, settings, &text, x, baseline, right, style);
                    assert!(ink_right_edge(&fb) <= right, "stored line: {text}");
                    let mut fb = Framebuffer::new();
                    draw_justified_line(&mut fb, font, &text, x, baseline, right, false);
                    assert!(ink_right_edge(&fb) <= right, "wrapped line: {text}");
                    assert!(ink_right_edge(&fb) > right - READER_WRAP_SAFETY);
                }
                let edge = ink_right_edge(&fb);
                assert!((right - READER_WRAP_SAFETY + 1..=right).contains(&edge));
            }
        }
        assert!(overflow_cases.into_iter().all(|count| count > 0));
    }

    /// A paragraph drawn whole, as the host fixtures hold it, hangs the
    /// light marks that end its justified lines and not its last line.
    #[test]
    fn a_wrapped_paragraph_hangs_the_marks_that_end_its_lines() {
        let font = body_font(TypeSettings::DEFAULT, FontStyle::Regular);
        let advance = line_advance(TypeSettings::DEFAULT, TextRole::Body);
        let (x, room) = (10, 9);
        let row_edge = |fb: &Framebuffer, baseline: i16| {
            (0..fb.frame_width())
                .rev()
                .find(|&column| {
                    (baseline - advance + 4..baseline + 4).any(|y| !fb.pixel(column, y as usize))
                })
                .map_or(0, |column| column as i16 + 1)
        };
        for (line, hangs) in [
            ("one two three four five six,", true),
            ("one two three four five six", false),
        ] {
            let max_x = x + text_ink_width(font, line) + READER_WRAP_SAFETY + room;
            let mut fb = Framebuffer::new();
            draw_text(&mut fb, font, line, x, 40, false);
            let natural_edge = row_edge(&fb, 40);
            let last = line.chars().next_back().unwrap();
            let mut bytes = [0u8; 4];
            let hang = hanging_overhang_for_advance(
                last,
                measure_text(font, last.encode_utf8(&mut bytes)) as i16,
            );
            assert_eq!(hang > 0, hangs, "{line:?}");

            let text = std::format!("{line} {line} seven");
            let mut fb = Framebuffer::new();
            draw_justified_wrapped_literata(&mut fb, font, &text, x, 40, max_x, advance, 0);
            for row in 0..2 {
                let moved = row_edge(&fb, 40 + row * advance) - natural_edge;
                assert!(
                    (moved - (room + hang)).abs() <= 1,
                    "{line:?} row {row}: {moved}"
                );
            }
            assert!(
                row_edge(&fb, 40 + 2 * advance) < natural_edge,
                "the last line is natural"
            );
        }
    }

    #[test]
    fn line_advances_grow_with_size_and_spacing() {
        let settings = [
            TypeSettings {
                size: FontSize::Small,
                spacing: LineSpacing::Compact,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Small,
                spacing: LineSpacing::Normal,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Small,
                spacing: LineSpacing::Relaxed,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Medium,
                spacing: LineSpacing::Compact,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Medium,
                spacing: LineSpacing::Normal,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Medium,
                spacing: LineSpacing::Relaxed,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Large,
                spacing: LineSpacing::Compact,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Large,
                spacing: LineSpacing::Normal,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Large,
                spacing: LineSpacing::Relaxed,
                ..TypeSettings::DEFAULT
            },
        ];
        for role in [TextRole::Body, TextRole::Heading1] {
            for window in settings.windows(2) {
                assert!(
                    line_advance(window[0], role) < line_advance(window[1], role)
                        || window[0].size != window[1].size,
                    "advance must grow with spacing within a size: {window:?}"
                );
            }
        }
        assert_eq!(line_advance(TypeSettings::DEFAULT, TextRole::Body), 26);
        assert_eq!(line_advance(TypeSettings::DEFAULT, TextRole::Heading1), 31);
    }

    /// A marker followed by something that is not a style code: the drawers
    /// (`StyledChars`, `draw_styled_line`) keep the running style, so the
    /// measure has to as well, or the two disagree on where a line wraps.
    #[test]
    fn styled_cursor_keeps_its_style_over_an_unknown_marker_code() {
        let mut kept = heapless::String::<64>::new();
        let _ = kept.push(STYLE_MARKER);
        let _ = kept.push(style_marker_code(FontStyle::Italic));
        let _ = kept.push_str("slanted ");
        let _ = kept.push(STYLE_MARKER);
        let _ = kept.push('X');
        let _ = kept.push_str("still slanted");

        let mut explicit = heapless::String::<64>::new();
        let _ = explicit.push_str(&kept.as_str().replace("\u{1b}X", "\u{1b}1"));
        let mut regular = heapless::String::<64>::new();
        let _ = regular.push_str(&kept.as_str().replace("\u{1b}X", "\u{1b}0"));

        for settings in ALL_SETTINGS {
            let measure = |text: &str| styled_text_ink_width(text, settings, FontStyle::Regular);
            assert_eq!(
                measure(kept.as_str()),
                measure(explicit.as_str()),
                "{settings:?}"
            );
            assert_ne!(
                measure(kept.as_str()),
                measure(regular.as_str()),
                "{settings:?}: the faces differ, so the test can tell"
            );
        }
    }

    #[test]
    fn styled_cursor_checkpoint_equals_full_measure() {
        let mut styled = heapless::String::<256>::new();
        let _ = styled.push_str("plain ");
        let _ = styled.push(STYLE_MARKER);
        let _ = styled.push(style_marker_code(FontStyle::Italic));
        let _ = styled.push_str("slanted words ");
        let _ = styled.push(STYLE_MARKER);
        let _ = styled.push(style_marker_code(FontStyle::Bold));
        let _ = styled.push_str("heavy end");

        // Push in arbitrary fragments; the running width must match a
        // one-shot measure at every fragment boundary, at every size.
        for settings in ALL_SETTINGS {
            let text = styled.as_str();
            let mut cursor = StyledInkCursor::new(settings, FontStyle::Regular);
            let mut consumed = 0usize;
            for chunk in [3usize, 1, 9, 2, 30, 200] {
                let end = (consumed + chunk).min(text.len());
                while !text.is_char_boundary(consumed.min(text.len())) {
                    consumed += 1;
                }
                let mut safe_end = end;
                while safe_end < text.len() && !text.is_char_boundary(safe_end) {
                    safe_end += 1;
                }
                cursor.push_str(&text[consumed..safe_end]);
                consumed = safe_end;
                assert_eq!(
                    cursor.width(),
                    styled_text_ink_width(&text[..consumed], settings, FontStyle::Regular),
                    "prefix {:?} settings {settings:?}",
                    &text[..consumed]
                );
                if consumed >= text.len() {
                    break;
                }
            }
        }
    }

    /// Growable fixture for the incremental page-index cursor: single-line
    /// blocks (the shape the streaming cache build produces) with per-block
    /// role, paragraph-end, and page-break flags, exposing only the first
    /// `len` blocks so one allocation serves an append-one-at-a-time walk.
    struct PageBlocks {
        roles: Vec<TextRole>,
        ends: Vec<bool>,
        breaks: Vec<bool>,
        settings: TypeSettings,
        page_box: PageBox,
        len: usize,
    }

    impl ReadingBlocks for PageBlocks {
        fn block_count(&self) -> usize {
            self.len
        }
        fn block(&self, index: usize) -> Option<BlockRecord> {
            (index < self.len).then(|| BlockRecord {
                text_offset: 0,
                text_len: 0,
                line_count: 1,
                role: self.roles[index],
                style: proto::text::FontStyle::Regular,
                align: TextAlign::Justify,
                image_height: 0,
            })
        }
        fn block_text(&self, _index: usize) -> &str {
            ""
        }
        fn block_style(&self, _index: usize) -> FontStyle {
            FontStyle::Regular
        }
        fn page_break_before(&self, index: usize) -> bool {
            self.breaks[index]
        }
        fn paragraph_end(&self, index: usize) -> bool {
            self.ends[index]
        }
        fn type_settings(&self) -> TypeSettings {
            self.settings
        }
        fn page_box(&self) -> PageBox {
            self.page_box
        }
    }

    /// Reference walk that does not use the cursor. It fills a page, looks
    /// ahead at the block that overflowed, ends the page early, and lays
    /// the moved blocks again. Records past `capacity` are dropped.
    fn naive_page_index(
        source: &impl ReadingBlocks,
        capacity: usize,
    ) -> (Vec<PageRecord>, Vec<u16>, usize) {
        let mut pages = vec![
            PageRecord {
                first_block: 0,
                block_count: 0
            };
            capacity
        ];
        let mut page_spine = vec![0u16; capacity];
        let mut page_count = 0usize;
        let PageBox {
            top: page_top,
            bottom: page_bottom,
            ..
        } = source.page_box();
        let total = source.block_count();
        let ink = |index: usize| block_height(source, index) - paragraph_gap_after(source, index);
        let role = |index: usize| source.block(index).map(|record| record.role);
        let text_line = |index: usize| {
            matches!(role(index), Some(TextRole::Body | TextRole::BlockQuote))
                && source
                    .block(index)
                    .is_some_and(|record| record.line_count == 1)
        };
        let heading = |index: usize| {
            matches!(
                role(index),
                Some(TextRole::Heading1 | TextRole::Heading2 | TextRole::Heading3)
            )
        };
        let opens = |index: usize| index == 0 || source.paragraph_end(index - 1);
        let mut first_block = 0usize;
        while first_block < total {
            // Fill the page: `end` is the first block that does not go on it.
            let mut y = page_top;
            let mut end = first_block;
            while end < total {
                let stops = (y + ink(end) > page_bottom || source.page_break_before(end))
                    && end > first_block;
                if stops {
                    break;
                }
                y += block_height(source, end);
                end += 1;
            }
            // Look ahead at the block that overflowed and end the page early.
            if end < total && !source.page_break_before(end) {
                let mut cut = end;
                let same_paragraph = text_line(end)
                    && text_line(end - 1)
                    && role(end) == role(end - 1)
                    && !source.paragraph_end(end - 1);
                if same_paragraph {
                    let orphan = opens(end - 1);
                    let widow = source.paragraph_end(end) && end >= 2 && !opens(end - 2);
                    if orphan || widow {
                        cut = end - 1;
                    }
                }
                while cut > first_block && heading(cut - 1) {
                    cut -= 1;
                }
                let moved: i16 = (cut..end).map(|index| block_height(source, index)).sum();
                if cut > first_block && page_top + moved + ink(end) <= page_bottom {
                    end = cut;
                }
            }
            if page_count < capacity {
                pages[page_count] = PageRecord {
                    first_block: first_block as u16,
                    block_count: (end - first_block) as u16,
                };
                page_spine[page_count] = spine_for(first_block);
                page_count += 1;
            }
            first_block = end;
        }
        (pages, page_spine, page_count)
    }

    /// Deterministic per-block spine, so spine propagation into the page
    /// records is checked too.
    fn spine_for(index: usize) -> u16 {
        (index / 5) as u16
    }

    /// The incremental side under test: the shared cursor plus the shared
    /// array-application helpers, driven exactly as the firmware's
    /// `LibraryBlockSink` drives them.
    struct IncrementalIndex {
        cursor: PageIndexCursor,
        pages: Vec<PageRecord>,
        page_spine: Vec<u16>,
        page_count: usize,
        overflowed: bool,
        /// Placements that pulled blocks along, and marks that changed a
        /// placement, so a sweep can show it reached the rules.
        pulled: usize,
        remarked: usize,
    }

    impl IncrementalIndex {
        fn new(page_box: PageBox, capacity: usize) -> Self {
            Self {
                cursor: PageIndexCursor::start(page_box),
                pages: vec![
                    PageRecord {
                        first_block: 0,
                        block_count: 0
                    };
                    capacity
                ],
                page_spine: vec![0u16; capacity],
                page_count: 0,
                overflowed: false,
                pulled: 0,
                remarked: 0,
            }
        }

        fn append(&mut self, source: &impl ReadingBlocks, index: usize) {
            let placement = self.cursor.place_next_block(source, index);
            self.pulled += usize::from(matches!(
                placement,
                BlockPlacement::NewPage { pulled } if pulled > 0
            ));
            apply_block_placement(
                placement,
                index,
                spine_for,
                &mut self.pages,
                &mut self.page_spine,
                &mut self.page_count,
                &mut self.overflowed,
            );
        }

        /// Rebuild the records with the full walk when the placement
        /// changes, as `reader_cache::layout::replace_last_block` does.
        fn mark_last_grew(&mut self, source: &impl ReadingBlocks, index: usize) {
            if self.cursor.replace_last_block(source, index) {
                self.remarked += 1;
                self.rebuild(source);
            }
        }

        /// The firmware's carry-path fallback: full rebuild, adopting the
        /// walk's cursor for the appends that follow.
        fn rebuild(&mut self, source: &impl ReadingBlocks) {
            self.cursor = PageIndexCursor::start(source.page_box());
            self.page_count = 0;
            self.overflowed = false;
            for index in 0..source.block_count() {
                self.append(source, index);
            }
        }

        fn assert_matches(&self, source: &impl ReadingBlocks, context: &str) {
            let (pages, page_spine, page_count) = naive_page_index(source, self.pages.len());
            assert_eq!(self.page_count, page_count, "page_count: {context}");
            assert_eq!(
                &self.pages[..page_count],
                &pages[..page_count],
                "page records: {context}"
            );
            assert_eq!(
                &self.page_spine[..page_count],
                &page_spine[..page_count],
                "page spines: {context}"
            );
        }
    }

    /// Deterministic pseudo-random block sequences: varied roles (varied
    /// heights and paragraph gaps), paragraph ends, and page breaks.
    fn synth_blocks(
        seed: u32,
        count: usize,
        settings: TypeSettings,
        page_box: PageBox,
    ) -> PageBlocks {
        let mut state = seed;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 16
        };
        let roles = [
            TextRole::Body,
            TextRole::Body,
            TextRole::Body,
            TextRole::BlockQuote,
            TextRole::Heading3,
            TextRole::Heading2,
            TextRole::Heading1,
        ];
        let mut fixture = PageBlocks {
            roles: Vec::new(),
            ends: Vec::new(),
            breaks: Vec::new(),
            settings,
            page_box,
            len: 0,
        };
        for _ in 0..count {
            fixture.roles.push(roles[next() as usize % roles.len()]);
            fixture.ends.push(next() % 3 != 0);
            fixture.breaks.push(next() % 11 == 0);
            fixture.len += 1;
        }
        fixture
    }

    /// Blocks shaped as a book is: paragraphs of one to six body or quote
    /// lines, with a heading of one or two lines now and then. The page
    /// break rules meet a page edge often here.
    fn synth_paragraphs(
        seed: u32,
        count: usize,
        settings: TypeSettings,
        page_box: PageBox,
    ) -> PageBlocks {
        let mut state = seed;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 16
        };
        let mut fixture = PageBlocks {
            roles: Vec::new(),
            ends: Vec::new(),
            breaks: Vec::new(),
            settings,
            page_box,
            len: 0,
        };
        while fixture.len < count {
            let (role, lines) = match next() % 12 {
                0 => (TextRole::Heading3, 1 + next() as usize % 2),
                1 => (TextRole::Heading2, 1),
                2 | 3 => (TextRole::BlockQuote, 1 + next() as usize % 4),
                _ => (TextRole::Body, 1 + next() as usize % 6),
            };
            let lines = lines.min(count - fixture.len);
            for line in 0..lines {
                fixture.roles.push(role);
                fixture.ends.push(line + 1 == lines);
                // A major heading after text demands a page, as the store
                // marks it.
                fixture.breaks.push(
                    line == 0 && role == TextRole::Heading2 && fixture.len > 0 && next() % 2 == 0,
                );
                fixture.len += 1;
            }
        }
        fixture
    }

    /// Both block shapes, for the sweeps below.
    type Shape = fn(u32, usize, TypeSettings, PageBox) -> PageBlocks;
    const SHAPES: [Shape; 2] = [synth_blocks, synth_paragraphs];

    #[test]
    fn incremental_page_cursor_matches_full_rebuild_at_every_append() {
        let boxes = [
            PageBox::LANDSCAPE,
            PageBox::PORTRAIT,
            // A short page forces frequent page turns and, with the small
            // capacities below, exercises the past-capacity drop path.
            PageBox {
                left: 8,
                right: 200,
                top: 6,
                bottom: 96,
            },
        ];
        let settings = [
            TypeSettings::DEFAULT,
            TypeSettings {
                size: FontSize::Small,
                spacing: LineSpacing::Compact,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                size: FontSize::Large,
                spacing: LineSpacing::Relaxed,
                ..TypeSettings::DEFAULT
            },
        ];
        let mut overflow_hit = false;
        let mut pulled = 0usize;
        let mut pulled_at_capacity = false;
        for shape in SHAPES {
            for page_box in boxes {
                for settings in settings {
                    for (seed, capacity) in [(1u32, 96usize), (2, 96), (3, 4), (4, 2)] {
                        let mut fixture = shape(seed, 80, settings, page_box);
                        let total = fixture.len;
                        fixture.len = 0;
                        let mut incremental = IncrementalIndex::new(page_box, capacity);
                        for index in 0..total {
                            fixture.len = index + 1;
                            let (was_full, pulls) = (
                                incremental.page_count == capacity && !incremental.overflowed,
                                incremental.pulled,
                            );
                            incremental.append(&fixture, index);
                            pulled_at_capacity |= was_full && incremental.pulled > pulls;
                            incremental.assert_matches(
                                &fixture,
                                &format!("seed {seed} capacity {capacity} block {index}"),
                            );
                        }
                        overflow_hit |= incremental.overflowed;
                        pulled += incremental.pulled;
                    }
                }
            }
        }
        assert!(
            overflow_hit,
            "the grid must exercise the capacity-drop path"
        );
        assert!(pulled > 50, "the grid must reach the break rules: {pulled}");
        assert!(
            pulled_at_capacity,
            "a pull must land where the records run out"
        );
    }

    /// The build seals a section at a page boundary and keeps appending, so
    /// a page must not change once the page after it has opened.
    #[test]
    fn a_page_is_final_once_the_next_page_opens() {
        for shape in SHAPES {
            for seed in 30u32..36 {
                let mut fixture = shape(seed, 120, TypeSettings::DEFAULT, PageBox::LANDSCAPE);
                let total = fixture.len;
                fixture.len = 0;
                let mut incremental = IncrementalIndex::new(fixture.page_box, 96);
                let mut settled: Vec<PageRecord> = Vec::new();
                for index in 0..total {
                    fixture.len = index + 1;
                    incremental.append(&fixture, index);
                    let closed = incremental.page_count.saturating_sub(1);
                    assert_eq!(
                        &incremental.pages[..settled.len()],
                        &settled[..],
                        "seed {seed} block {index}"
                    );
                    settled = incremental.pages[..closed].to_vec();
                }
                assert!(settled.len() > 2, "seed {seed} must turn pages");
            }
        }
    }

    /// One page of body lines in the landscape box, and the fixture pieces
    /// the break-rule tests below build from.
    fn body_lines_per_page() -> usize {
        let page_box = PageBox::LANDSCAPE;
        let advance = line_advance(TypeSettings::DEFAULT, TextRole::Body);
        usize::try_from((page_box.bottom - page_box.top) / advance).unwrap()
    }

    fn page_blocks_of(paragraphs: &[(TextRole, usize)]) -> PageBlocks {
        let mut fixture = PageBlocks {
            roles: Vec::new(),
            ends: Vec::new(),
            breaks: Vec::new(),
            settings: TypeSettings::DEFAULT,
            page_box: PageBox::LANDSCAPE,
            len: 0,
        };
        for &(role, lines) in paragraphs {
            for line in 0..lines {
                fixture.roles.push(role);
                fixture.ends.push(line + 1 == lines);
                fixture.breaks.push(false);
                fixture.len += 1;
            }
        }
        fixture
    }

    fn first_two_pages(fixture: &PageBlocks) -> (PageRecord, PageRecord) {
        let (pages, _, page_count) = naive_page_index(fixture, 96);
        assert!(page_count >= 2, "the fixture must turn a page");
        for (page, expected) in pages.iter().take(page_count).enumerate() {
            assert_eq!(page_record_at(fixture, page), *expected, "page {page}");
        }
        (page_record_at(fixture, 0), page_record_at(fixture, 1))
    }

    #[test]
    fn widow_and_orphan_control_avoids_stranded_single_lines() {
        use TextRole::Body;
        let fits = body_lines_per_page();
        assert!(fits >= 6, "the cases need a page of some lines");

        // One slot is left when a three-line paragraph opens. Its first
        // line would sit alone at the foot, so it opens the next page.
        let fixture = page_blocks_of(&[(Body, fits - 1), (Body, 3)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), fits - 1, "orphan");
        assert_eq!(usize::from(second.first_block), fits - 1, "orphan");
        assert_eq!(second.block_count, 3, "orphan");

        // A paragraph one line longer than the page would leave its last
        // line alone at the head of the next. The line before goes along.
        let fixture = page_blocks_of(&[(Body, fits + 1)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), fits - 1, "widow");
        assert_eq!(second.block_count, 2, "widow");

        // A three-line paragraph with two slots left: pulling its second
        // line would leave the first alone, so the last line stays a widow.
        let fixture = page_blocks_of(&[(Body, fits - 2), (Body, 3)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(
            usize::from(first.block_count),
            fits,
            "no orphan for a widow"
        );
        assert_eq!(second.block_count, 1, "no orphan for a widow");

        // A two-line paragraph split across the edge moves whole.
        let fixture = page_blocks_of(&[(Body, fits - 1), (Body, 2)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), fits - 1, "two lines");
        assert_eq!(second.block_count, 2, "two lines");

        // A break between paragraphs, and one in the middle of a long
        // paragraph, stay where they fall.
        let fixture = page_blocks_of(&[(Body, fits), (Body, 3)]);
        let (first, _) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), fits, "between paragraphs");
        let fixture = page_blocks_of(&[(Body, fits + 3)]);
        let (first, _) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), fits, "mid paragraph");

        // A page that holds only a paragraph's opening line keeps it,
        // because moving the line would leave the page empty.
        let mut fixture = page_blocks_of(&[(Body, 3)]);
        fixture.page_box.bottom =
            fixture.page_box.top + line_advance(TypeSettings::DEFAULT, Body) + 2;
        let (first, second) = first_two_pages(&fixture);
        assert_eq!((first.block_count, second.block_count), (1, 1));
    }

    #[test]
    fn keep_with_next_pulls_headings_onto_the_page_of_their_text() {
        use TextRole::{Body, Heading2, Heading3};
        let fits = body_lines_per_page();
        let page_box = PageBox::LANDSCAPE;
        let room = page_box.bottom - page_box.top;
        let body = line_advance(TypeSettings::DEFAULT, Body);
        // Body lines that leave room for `heading` lines of `role` and less
        // than one more body line.
        let filler = |role: TextRole, heading: i16| {
            let heading_rows = heading * line_advance(TypeSettings::DEFAULT, role)
                + paragraph_gap(role)
                + paragraph_gap(Body);
            let lines = usize::try_from((room - heading_rows) / body).unwrap();
            assert!(lines >= 2 && lines < fits);
            lines
        };

        // A heading that fits at the foot with no room for its text.
        let lines = filler(Heading3, 1);
        let fixture = page_blocks_of(&[(Body, lines), (Heading3, 1), (Body, 4)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), lines, "the heading left");
        assert_eq!(usize::from(second.first_block), lines);
        assert!(second.block_count >= 5, "and its paragraph follows it");

        // A heading of two lines moves whole.
        let lines = filler(Heading3, 2);
        let fixture = page_blocks_of(&[(Body, lines), (Heading3, 2), (Body, 4)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), lines, "both heading lines");
        assert_eq!(usize::from(second.first_block), lines);

        // A heading, then one line of its paragraph, then the edge: the
        // orphan moves and takes the heading with it.
        let lines = filler(Heading3, 1) - 1;
        let fixture = page_blocks_of(&[(Body, lines), (Heading3, 1), (Body, 4)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), lines, "heading and orphan");
        assert_eq!(usize::from(second.first_block), lines);

        // A major heading under another opens its page, so it has nothing
        // above it to stay with and the page keeps it.
        let lines = filler(Heading2, 1);
        let mut fixture = page_blocks_of(&[(Heading2, 1), (Body, fits)]);
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(first.first_block, 0, "a heading that opens the page stays");
        assert!(first.block_count > 1);
        assert_eq!(first.block_count + second.block_count, 1 + fits as u16);

        // A forced break moves nothing.
        fixture = page_blocks_of(&[(Body, lines), (Heading3, 1), (Heading2, 1), (Body, 2)]);
        fixture.breaks[lines + 1] = true;
        let (first, second) = first_two_pages(&fixture);
        assert_eq!(usize::from(first.block_count), lines + 1, "forced break");
        assert_eq!(usize::from(second.first_block), lines + 1);
    }

    /// A paragraph-end mark that arrives after its line was placed can make
    /// the line a widow. The cursor places the line again, and the caller
    /// rebuilds the records to match a full walk.
    #[test]
    fn a_late_paragraph_end_mark_pulls_the_line_before_a_widow() {
        let fits = body_lines_per_page();
        let mut fixture = page_blocks_of(&[(TextRole::Body, fits + 1)]);
        fixture.ends[fits] = false;
        fixture.len = 0;
        let mut incremental = IncrementalIndex::new(fixture.page_box, 96);
        for index in 0..=fits {
            fixture.len = index + 1;
            incremental.append(&fixture, index);
        }
        assert_eq!(incremental.pages[1].block_count, 1, "not yet a last line");
        fixture.ends[fits] = true;
        incremental.mark_last_grew(&fixture, fits);
        assert_eq!(incremental.remarked, 1);
        assert_eq!(usize::from(incremental.pages[0].block_count), fits - 1);
        assert_eq!(incremental.pages[1].block_count, 2);
        incremental.assert_matches(&fixture, "late widow");
        // The cursor goes on from where a full walk would be.
        fixture.roles.push(TextRole::Body);
        fixture.ends.push(true);
        fixture.breaks.push(false);
        fixture.len += 1;
        incremental.append(&fixture, fits + 1);
        incremental.assert_matches(&fixture, "after the late widow");
    }

    #[test]
    fn retroactive_paragraph_end_marks_match_full_rebuild() {
        // Mirror the build's mark_last_block_paragraph_end: blocks arrive
        // with paragraph_end=false, then an empty paragraph-end fragment
        // flips the flag on the last block only — a height-only change that
        // the cursor must absorb as a bounded one-block fix-up. The gap is
        // not ink, so the mark can never move the block; what it changes is
        // where the next block is placed, which the oracle check covers.
        let mut gapped_mark_hit = false;
        let mut remarked = 0usize;
        for (shape, page_box) in SHAPES
            .into_iter()
            .enumerate()
            .flat_map(|shape| [PageBox::LANDSCAPE, PageBox::PORTRAIT].map(|page| (shape, page)))
        {
            // The first shape takes its marks at random. The second marks
            // the lines that end its paragraphs, each one late.
            let (random_marks, shape) = (shape.0 == 0, shape.1);
            for seed in 5u32..9 {
                let mut fixture = shape(seed, 60, TypeSettings::DEFAULT, page_box);
                let ends = fixture.ends.clone();
                // Roles with a real trailing gap make the flip change height.
                let total = fixture.len;
                for flag in fixture.ends.iter_mut() {
                    *flag = false;
                }
                fixture.len = 0;
                let mut incremental = IncrementalIndex::new(page_box, 96);
                let mut state = seed;
                for index in 0..total {
                    fixture.len = index + 1;
                    incremental.append(&fixture, index);
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let mark = if random_marks {
                        (state >> 16) % 2 == 0
                    } else {
                        ends[index]
                    };
                    if mark {
                        let before = incremental.page_count;
                        fixture.ends[index] = true;
                        gapped_mark_hit |= paragraph_gap_after(&fixture, index) > 0;
                        incremental.mark_last_grew(&fixture, index);
                        assert_eq!(
                            incremental.page_count, before,
                            "a paragraph-end mark grows the gap, not the ink: seed {seed} block {index}"
                        );
                    }
                    incremental.assert_matches(&fixture, &format!("seed {seed} block {index}"));
                }
                remarked += incremental.remarked;
            }
        }
        assert!(remarked > 0, "a mark must change a placement");
        assert!(
            gapped_mark_hit,
            "the sweep must include a mark on a role with a real trailing gap"
        );
    }

    #[test]
    fn paragraph_end_growth_keeps_an_exactly_full_block_on_its_page() {
        // Constructed edge: Medium/Normal body advance is 26; a page box of
        // 6..58 fits exactly two lines of ink. Marking the second block
        // (BlockQuote, trailing gap 6) paragraph-end grows its gapped height
        // past the edge, but its rows still fit, so it stays where the
        // renderer would draw it. Before v20 the cursor moved it.
        let advance = line_advance(TypeSettings::DEFAULT, TextRole::Body);
        let page_box = PageBox {
            left: 8,
            right: 200,
            top: 6,
            bottom: 6 + 2 * advance,
        };
        let mut fixture = PageBlocks {
            roles: vec![TextRole::Body, TextRole::BlockQuote],
            ends: vec![true, false],
            breaks: vec![false, false],
            settings: TypeSettings::DEFAULT,
            page_box,
            len: 0,
        };
        let mut incremental = IncrementalIndex::new(page_box, 96);
        fixture.len = 1;
        incremental.append(&fixture, 0);
        fixture.len = 2;
        incremental.append(&fixture, 1);
        assert_eq!(incremental.page_count, 1, "both blocks share the page");

        fixture.ends[1] = true;
        incremental.mark_last_grew(&fixture, 1);
        assert_eq!(incremental.page_count, 1, "the grown block stayed");
        assert_eq!(incremental.pages[0].block_count, 2);
        incremental.assert_matches(&fixture, "constructed edge");
        assert_eq!(paginate_block_pages(&fixture), 1);
        assert_eq!(page_record_at(&fixture, 0).block_count, 2);
    }

    /// The finding this rule change fixes: a heading whose ink fits the
    /// page but whose trailing gap does not. Every path has to agree it
    /// stays on the page, because the renderer draws it there.
    #[test]
    fn a_heading_whose_ink_fits_stays_on_the_page_in_every_walk() {
        let body = line_advance(TypeSettings::DEFAULT, TextRole::Body);
        // Measure the heading's ink through the real helpers rather than
        // hard-coding its advance, so a leading change moves the box with it.
        let probe = PageBlocks {
            roles: vec![TextRole::Heading1],
            ends: vec![true],
            breaks: vec![false],
            settings: TypeSettings::DEFAULT,
            page_box: PageBox::LANDSCAPE,
            len: 1,
        };
        let heading_ink = block_ink_height(&probe, 0);
        assert!(
            paragraph_gap_after(&probe, 0) > 0,
            "the case needs a role with a trailing gap"
        );
        let page_box = PageBox {
            left: 8,
            right: 200,
            top: 6,
            bottom: 6 + body + heading_ink,
        };
        let fixture = PageBlocks {
            roles: vec![TextRole::Body, TextRole::Heading1],
            ends: vec![true, true],
            breaks: vec![false, false],
            settings: TypeSettings::DEFAULT,
            page_box,
            len: 2,
        };

        // Cursor, as the cache build and rebuild_page_index drive it.
        let mut incremental = IncrementalIndex::new(page_box, 96);
        incremental.append(&fixture, 0);
        incremental.append(&fixture, 1);
        assert_eq!(incremental.page_count, 1, "the cursor keeps the heading");
        // Full walks, as ReaderPagePlan's fallback and the goldens use them.
        assert_eq!(paginate_block_pages(&fixture), 1);
        assert_eq!(
            page_record_at(&fixture, 0),
            PageRecord {
                first_block: 0,
                block_count: 2
            }
        );
        // The renderer's clip, which is the rule the others follow.
        let mut drawn = 0usize;
        for_each_drawable_block(&fixture, page_record_at(&fixture, 0), |_| {
            drawn += 1;
            true
        });
        assert_eq!(drawn, 2, "the renderer draws both blocks on the page");
        incremental.assert_matches(&fixture, "heading at the page edge");
    }

    /// The equivalence that was missing: the two public walks and the
    /// cursor must answer identically on every prefix of every fixture,
    /// checked against the independent naive walk rather than each other.
    #[test]
    fn full_walks_match_the_cursor_on_every_prefix() {
        let boxes = [
            PageBox::LANDSCAPE,
            PageBox::PORTRAIT,
            PageBox {
                left: 8,
                right: 200,
                top: 6,
                bottom: 96,
            },
        ];
        for (shape, page_box) in SHAPES
            .into_iter()
            .flat_map(|shape| boxes.map(|page| (shape, page)))
        {
            for seed in 20u32..24 {
                let mut fixture = shape(seed, 60, TypeSettings::DEFAULT, page_box);
                let total = fixture.len;
                for len in 0..=total {
                    fixture.len = len;
                    let (pages, _, page_count) = naive_page_index(&fixture, 96);
                    let context = format!("seed {seed} len {len}");
                    assert_eq!(
                        paginate_block_pages(&fixture),
                        page_count.max(1),
                        "page count: {context}"
                    );
                    for (page, expected) in pages.iter().take(page_count).enumerate() {
                        assert_eq!(
                            page_record_at(&fixture, page),
                            *expected,
                            "page {page}: {context}"
                        );
                    }
                    // Past the end clamps to the last page (or the empty
                    // record when there is nothing).
                    let last = if page_count == 0 {
                        PageRecord {
                            first_block: 0,
                            block_count: 0,
                        }
                    } else {
                        pages[page_count - 1]
                    };
                    assert_eq!(
                        page_record_at(&fixture, page_count + 3),
                        last,
                        "past the end: {context}"
                    );
                }
            }
        }
    }

    #[test]
    fn cursor_adopted_from_a_carry_rebuild_stays_in_agreement() {
        // The carry path drops the flushed whole pages, rebases the
        // half-finished page's blocks to the front, and full-rebuilds; the
        // appends that follow continue incrementally from the walk's cursor.
        for (shape, seed) in SHAPES
            .into_iter()
            .flat_map(|shape| (10u32..14).map(move |seed| (shape, seed)))
        {
            let full = shape(seed, 70, TypeSettings::DEFAULT, PageBox::LANDSCAPE);
            let (pages, _, page_count) = naive_page_index(&full, 96);
            if page_count < 2 {
                continue;
            }
            // Simulate carrying the last (half-finished) page: keep only its
            // blocks, as carry_last_page rebases them to index 0.
            let cut = pages[page_count - 1].first_block as usize;
            let mut carried = PageBlocks {
                roles: full.roles[cut..].to_vec(),
                ends: full.ends[cut..].to_vec(),
                breaks: full.breaks[cut..].to_vec(),
                settings: full.settings,
                page_box: full.page_box,
                len: full.len - cut,
            };
            let mut incremental = IncrementalIndex::new(carried.page_box, 96);
            incremental.rebuild(&carried);
            incremental.assert_matches(&carried, &format!("seed {seed} post-carry rebuild"));

            // Keep appending after the rebuild.
            let more = shape(seed ^ 0xa5a5, 30, full.settings, full.page_box);
            for index in 0..more.len {
                carried.roles.push(more.roles[index]);
                carried.ends.push(more.ends[index]);
                carried.breaks.push(more.breaks[index]);
                carried.len += 1;
                incremental.append(&carried, carried.len - 1);
                incremental.assert_matches(
                    &carried,
                    &format!("seed {seed} appended block {index} after carry"),
                );
            }
        }
    }

    /// A line's cursor fed whole measured words keeps the width and the
    /// kerning glyph it keeps when fed their text.
    #[test]
    fn a_cursor_takes_pieces_as_it_takes_text() {
        use display::font::FontFamily;
        let words: &[(&str, FontStyle, bool)] = &[
            ("AVAST,", FontStyle::Regular, false),
            ("\u{201c}Very", FontStyle::Regular, true),
            ("well,\u{201d}", FontStyle::Italic, true),
            ("To", FontStyle::Italic, true),
            ("\u{2019}s", FontStyle::Regular, false),
            ("fly;", FontStyle::BoldItalic, true),
            ("Wolf\u{2014}yes.", FontStyle::Bold, true),
            ("Yet", FontStyle::Bold, true),
        ];
        for settings in [
            TypeSettings {
                family: FontFamily::Literata,
                ..TypeSettings::DEFAULT
            },
            TypeSettings {
                family: FontFamily::Merriweather,
                ..TypeSettings::DEFAULT
            },
        ] {
            let mut text = StyledInkCursor::new(settings, FontStyle::Regular);
            let mut pieces = StyledInkCursor::new(settings, FontStyle::Regular);
            let mut words_cursor = StyledInkCursor::new(settings, FontStyle::Regular);
            let mut style = FontStyle::Regular;
            for (index, &(word, word_style, space)) in words.iter().enumerate() {
                let mut run = heapless::String::<96>::new();
                if space && index > 0 {
                    let _ = run.push(' ');
                }
                if word_style != style {
                    let _ = run.push(STYLE_MARKER);
                    let _ = run.push(style_marker_code(word_style));
                }
                let _ = run.push_str(word);
                text.push_str(&run);
                let mut piece = InkPiece::default();
                for ch in word.chars() {
                    piece.push_char(body_font(settings, word_style), ch);
                }
                let join = if index == 0 {
                    0
                } else {
                    InkPiece::join_fp(
                        settings,
                        style,
                        pieces.previous(),
                        space,
                        word_style,
                        piece.first,
                    )
                };
                pieces.push_piece(join, &piece, word_style);
                let mut both = words_cursor;
                let restyle = (word_style != style).then_some(word_style);
                let (measured, joined) = words_cursor.push_word(space && index > 0, restyle, word);
                assert_eq!(
                    (measured, joined),
                    (piece, join),
                    "{settings:?} at {word:?}"
                );
                both.push_str(&run);
                assert_eq!(
                    words_cursor.width(),
                    both.width(),
                    "{settings:?} at {word:?}"
                );
                style = word_style;
                assert_eq!(pieces.width(), text.width(), "{settings:?} at {word:?}");
                assert_eq!(
                    pieces.previous(),
                    text.previous(),
                    "{settings:?} at {word:?}"
                );
            }
        }
    }

    /// Gray shapes go where the 1-bit ones do, so a line ends at the same pen
    /// and fills the same columns to within hinting's pixel or two.
    #[test]
    fn a_gray_line_ends_where_the_same_line_in_black_does() {
        let mut text = std::string::String::from("Wafting \u{201C}quietly\u{201D} on, ");
        text.push(STYLE_MARKER);
        text.push(style_marker_code(FontStyle::Italic));
        text.push_str("the village lay still.");
        let right = PageBox::for_portrait(true).right;
        for family in [
            display::font::FontFamily::Literata,
            display::font::FontFamily::Merriweather,
        ] {
            let settings = TypeSettings {
                family,
                ..TypeSettings::DEFAULT
            };
            let draw = |gray: bool, justified: bool| {
                let mut fb = Framebuffer::new();
                if gray {
                    fb.attach_gray(std::boxed::Box::leak(std::boxed::Box::new(
                        Framebuffer::new(),
                    )));
                }
                fb.set_frame(FbFrame::Portrait);
                let style = FontStyle::Regular;
                let end = if justified {
                    draw_justified_styled_line(&mut fb, settings, &text, 12, 60, right, style)
                } else {
                    draw_styled_line(&mut fb, settings, &text, 12, 60, style)
                };
                let plane = fb.gray_plane();
                assert_eq!(plane.is_some(), gray);
                let inked = |x: usize| {
                    (0..100).any(|y| {
                        let (nx, ny) = FbFrame::Portrait.map_to_native(x, y).expect("in frame");
                        !fb.native_pixel(nx, ny)
                            || plane.is_some_and(|plane| !plane.native_pixel(nx, ny))
                    })
                };
                let first = (0..480).find(|&x| inked(x)).expect("ink");
                let last = (0..480).rev().find(|&x| inked(x)).expect("ink");
                (end, first, last)
            };
            for justified in [false, true] {
                let (black, gray) = (draw(false, justified), draw(true, justified));
                assert_eq!(gray.0, black.0, "{family:?} justified={justified}");
                assert!(gray.1.abs_diff(black.1) <= 1, "{gray:?} {black:?}");
                assert!(gray.2.abs_diff(black.2) <= 2, "{gray:?} {black:?}");
            }
        }
    }

    #[test]
    fn draw_styled_line_right_aligned_mixed_styles_stay_within_page_right() {
        let mut text = std::string::String::new();
        for i in 0..12 {
            let style = if i % 2 == 0 {
                FontStyle::Regular
            } else {
                FontStyle::Bold
            };
            text.push(STYLE_MARKER);
            text.push(style_marker_code(style));
            text.push_str("AT");
        }
        let page_box = PageBox::for_portrait(true);
        for font_size in [
            display::font::FontSize::Medium,
            display::font::FontSize::Large,
        ] {
            let settings = TypeSettings {
                size: font_size,
                ..TypeSettings::DEFAULT
            };
            let width = styled_text_ink_width(&text, settings, FontStyle::Regular);
            let x = (page_box.right - width).max(page_box.x_for(TextRole::Body));
            let mut fb = Framebuffer::new();
            fb.set_frame(FbFrame::Portrait);
            draw_styled_line(&mut fb, settings, &text, x, 80, FontStyle::Regular);
            let edge = (0..fb.frame_width())
                .rev()
                .find(|&px| (0..120).any(|py| !fb.pixel(px, py)))
                .expect("draws ink") as i16
                + 1;
            assert!(
                edge <= page_box.right,
                "{font_size:?}: rightmost ink {edge} exceeded page_box.right {}",
                page_box.right
            );
        }
    }

    #[test]
    fn draw_inline_styled_line_right_aligned_mixed_styles_stay_within_page_right() {
        let mut token_buf = [0u8; proto::image::token::INLINE_IMAGE_TOKEN_BYTES];
        let image = proto::image::token::encode_inline_image_token(
            InlineImageToken {
                slot: 1,
                width: 12,
                height: 12,
            },
            &mut token_buf,
        );
        for (page_box, run_text) in [
            (PageBox::for_portrait(true), "e"),
            (PageBox::LANDSCAPE, "AT"),
        ] {
            let mut text = std::string::String::from(image);
            for i in 0..24 {
                let style = if i % 2 == 0 {
                    FontStyle::Regular
                } else {
                    FontStyle::Bold
                };
                text.push(STYLE_MARKER);
                text.push(style_marker_code(style));
                text.push_str(run_text);
            }
            let settings = TypeSettings::DEFAULT;
            let images = InlineImages {
                column: (page_box.right - page_box.left) as u16,
                right: page_box.right,
                rows: 12,
                alt_font: body_font(settings, FontStyle::Italic),
            };
            let width = inline_line_ink_width(&text, settings, FontStyle::Regular);
            let x = (page_box.right - width).max(page_box.x_for(TextRole::Body));
            let mut fb = Framebuffer::new();
            fb.set_frame(if page_box.right == PageBox::LANDSCAPE.right {
                FbFrame::Landscape
            } else {
                FbFrame::Portrait
            });
            draw_inline_styled_line(
                &mut fb,
                settings,
                &images,
                &text,
                x,
                80,
                FontStyle::Regular,
                &mut |_, placed| {
                    assert!(
                        placed.x >= page_box.left
                            && placed.x + placed.width as i16 <= page_box.right,
                        "inline image out of bounds: x={} width={}",
                        placed.x,
                        placed.width
                    );
                },
            );
            let edge = (0..fb.frame_width())
                .rev()
                .find(|&px| (0..120).any(|py| !fb.pixel(px, py)))
                .expect("draws ink") as i16
                + 1;
            assert!(
                edge <= page_box.right,
                "right-aligned inline image line ({run_text}): rightmost ink {edge} exceeded page_box.right {}",
                page_box.right
            );
        }

        // Also render a fitting right-aligned line ending with an image
        // through `draw_reading_page_body` so page alignment placement itself
        // is exercised.
        for page_box in [PageBox::for_portrait(true), PageBox::LANDSCAPE] {
            let line = format!("See {image}");
            let settings = TypeSettings::DEFAULT;
            let source = inline_blocks(&[(line, TextAlign::Right, true, 12)], settings, page_box);
            let mut fb = Framebuffer::new();
            fb.set_frame(if page_box.right == PageBox::LANDSCAPE.right {
                FbFrame::Landscape
            } else {
                FbFrame::Portrait
            });
            let mut drawn = std::vec::Vec::new();
            draw_reading_page_body(&mut fb, &source, page_record_at(&source, 0), |_, placed| {
                drawn.push((placed.x, placed.width));
            });
            assert_eq!(drawn.len(), 1);
            assert_eq!(drawn[0].0 + drawn[0].1 as i16, page_box.right);
        }
    }
}
