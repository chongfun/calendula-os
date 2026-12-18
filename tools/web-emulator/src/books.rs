//! Fake shelf for the web emulator: a few small public-domain books parsed
//! from a light line markup into the same block records the firmware caches,
//! so `ui::reading` paginates and draws them exactly as it would on the card.
//! The first entry is the default Continue book a fresh visit opens to.
//!
//! Only the shelf metadata is compiled in; the book bodies ship as static
//! assets (`_site/books/`, staged by `tools/build-web.sh`) and arrive at
//! runtime through the `x4_book_alloc`/`x4_book_ready` ABI in `lib.rs`.

use display::font::{FontStyle, TypeSettings};
use proto::cache::{BlockRecord, PageRecord};
use proto::text::{TextAlign, TextRole};
use ui::reading::{
    body_font, next_wrapped_line, paragraph_indent, suppresses_following_indent, BlockPlacement,
    PageBox, PageIndexCursor, ReadingBlocks,
};

pub struct BookSource {
    pub title: &'static str,
    pub author: &'static str,
    /// The folder the book sits in, as a `/`-separated path from the Library
    /// root; empty for a book at the root. See `library.rs`.
    pub folder: &'static str,
}

// Shelf order is the delivery index of the runtime book ABI; index.html's
// BOOK_FILES list names the matching .txt asset for each slot. It is also
// the catalog index a Library row names, and a saved book id encodes it, so
// reordering entries moves visitors' saved progress onto other books. The
// Library's own order comes from `library::listing`, not from here.
pub const SHELF: [BookSource; 8] = [
    BookSource {
        title: "Alice's Adventures in Wonderland",
        author: "Lewis Carroll",
        folder: "",
    },
    BookSource {
        title: "A Christmas Carol",
        author: "Charles Dickens",
        folder: "",
    },
    BookSource {
        title: "Aesop's Fables",
        author: "Townsend translation",
        folder: "",
    },
    BookSource {
        title: "The Gods of Pegana",
        author: "Lord Dunsany",
        folder: "",
    },
    BookSource {
        title: "The Time Machine",
        author: "H. G. Wells",
        folder: "Science Fiction/H. G. Wells",
    },
    BookSource {
        title: "The War of the Worlds",
        author: "H. G. Wells",
        folder: "Science Fiction/H. G. Wells",
    },
    BookSource {
        title: "A Princess of Mars",
        author: "Edgar Rice Burroughs",
        folder: "Science Fiction",
    },
    BookSource {
        title: "Last and First Men",
        author: "Olaf Stapledon",
        folder: "Science Fiction",
    },
];

struct Block {
    record: BlockRecord,
    text: String,
    style: FontStyle,
    source_offset: u32,
    page_break_before: bool,
    paragraph_end: bool,
}

struct SourceBlock {
    record: BlockRecord,
    text: String,
    style: FontStyle,
    page_break_before: bool,
    paragraph_end: bool,
    is_chapter: bool,
}

pub struct Chapter {
    pub title: String,
    /// First page of the chapter under the current pagination.
    pub start_page: u16,
}

/// A whole fake book, resident and paginated under one set of type
/// settings. Rebuilt when the reader's type settings change, mirroring the
/// firmware's cache-invalidate-on-layout-config path.
pub struct BookStore {
    blocks: Vec<Block>,
    /// Source stream offset of each parsed whole block (v1 paragraph index),
    /// allowing one-time migration of legacy `-places-v1` block indices.
    source_block_offsets: Vec<u32>,
    settings: TypeSettings,
    portrait: bool,
    pub pages: Vec<PageRecord>,
    pub chapters: Vec<Chapter>,
}

impl ReadingBlocks for BookStore {
    fn block_count(&self) -> usize {
        self.blocks.len()
    }

    fn block(&self, index: usize) -> Option<BlockRecord> {
        self.blocks.get(index).map(|block| block.record)
    }

    fn block_text(&self, index: usize) -> &str {
        self.blocks
            .get(index)
            .map(|block| block.text.as_str())
            .unwrap_or("")
    }

    fn block_style(&self, index: usize) -> FontStyle {
        self.blocks
            .get(index)
            .map(|block| block.style)
            .unwrap_or(FontStyle::Regular)
    }

    fn page_break_before(&self, index: usize) -> bool {
        self.blocks
            .get(index)
            .map(|block| block.page_break_before)
            .unwrap_or(false)
    }

    fn paragraph_end(&self, index: usize) -> bool {
        self.blocks
            .get(index)
            .map(|block| block.paragraph_end)
            .unwrap_or(true)
    }

    fn type_settings(&self) -> TypeSettings {
        self.settings
    }

    fn page_box(&self) -> PageBox {
        PageBox::for_layout(self.portrait, self.settings.margins)
    }
}

impl BookStore {
    pub fn build(text: &str, settings: TypeSettings, portrait: bool) -> Self {
        let mut store = Self {
            blocks: Vec::new(),
            source_block_offsets: Vec::new(),
            settings,
            portrait,
            pages: Vec::new(),
            chapters: Vec::new(),
        };
        let mut source_blocks: Vec<SourceBlock> = Vec::new();
        parse(text, &mut store.chapters, &mut source_blocks);
        let chapter_blocks = store.wrap_source_blocks(source_blocks);
        store.paginate(&chapter_blocks);
        store
    }

    pub fn portrait(&self) -> bool {
        self.portrait
    }

    pub fn page_count(&self) -> u32 {
        self.pages.len().max(1) as u32
    }

    pub fn page(&self, index: u32) -> PageRecord {
        let clamped = (index as usize).min(self.pages.len().saturating_sub(1));
        self.pages.get(clamped).copied().unwrap_or(PageRecord {
            first_block: 0,
            block_count: 0,
        })
    }

    /// The source stream offset of the first line on `page`: a reading place
    /// that outlives a re-layout, where a page number or wrapped line index
    /// does not.
    pub fn anchor_for_page(&self, page: u32) -> u32 {
        self.blocks
            .get(usize::from(self.page(page).first_block))
            .map_or(0, |block| block.source_offset)
    }

    /// The page that holds source stream offset `anchor` under this layout.
    pub fn page_for_anchor(&self, anchor: u32) -> u32 {
        let begun = self.pages.partition_point(|page| {
            self.blocks
                .get(usize::from(page.first_block))
                .is_some_and(|block| block.source_offset <= anchor)
        });
        begun.saturating_sub(1) as u32
    }

    /// Convert a legacy v1 paragraph block index to its source stream offset.
    /// Returns `None` if `block_index` is out of range for this book.
    pub fn offset_for_legacy_block(&self, block_index: u16) -> Option<u32> {
        self.source_block_offsets
            .get(usize::from(block_index))
            .copied()
    }

    pub fn chapter_for_page(&self, page: u32) -> u16 {
        let mut current = 0u16;
        for (index, chapter) in self.chapters.iter().enumerate() {
            if u32::from(chapter.start_page) <= page {
                current = index as u16;
            } else {
                break;
            }
        }
        current
    }

    /// Page-within-chapter position for the reader footer: (current, total).
    pub fn chapter_page_position(&self, page: u32) -> (u32, u32) {
        let chapter = self.chapter_for_page(page) as usize;
        let start = u32::from(
            self.chapters
                .get(chapter)
                .map(|c| c.start_page)
                .unwrap_or(0),
        );
        let end = self
            .chapters
            .get(chapter + 1)
            .map(|c| u32::from(c.start_page))
            .unwrap_or_else(|| self.page_count());
        let total = end.saturating_sub(start).max(1);
        (page.saturating_sub(start) + 1, total)
    }

    /// Wrap each parsed source paragraph into single-line `Block`s matching
    /// firmware's line-block representation, so paragraphs taller than one
    /// page split cleanly across pages with widow/orphan rules applied.
    fn wrap_source_blocks(&mut self, source_blocks: Vec<SourceBlock>) -> Vec<usize> {
        let page_box = self.page_box();
        let mut chapter_blocks = Vec::with_capacity(self.chapters.len());
        let mut stream_offset = 0u32;
        for sb in source_blocks {
            let base_offset = stream_offset;
            stream_offset = stream_offset
                .saturating_add(sb.text.len() as u32)
                .saturating_add(1);
            if self.blocks.len() >= usize::from(u16::MAX) {
                break;
            }
            if sb.is_chapter {
                chapter_blocks.push(self.blocks.len());
            }
            let indent = if matches!(sb.record.role, TextRole::Body)
                && matches!(sb.record.align, TextAlign::Left | TextAlign::Justify)
                && self.blocks.last().is_none_or(|prev| prev.paragraph_end)
                && !self
                    .blocks
                    .len()
                    .checked_sub(1)
                    .is_some_and(|prev| suppresses_following_indent(self, prev))
            {
                paragraph_indent(self.settings.size)
            } else {
                0
            };
            let font = body_font(self.settings, sb.style);
            let max_width = page_box.right
                - if sb.record.align == TextAlign::Center {
                    page_box.left
                } else {
                    page_box.x_for(sb.record.role)
                };
            let mut slices = Vec::new();
            let mut cursor = 0usize;
            let mut x = indent;
            while let Some((start, end, next_cursor)) =
                next_wrapped_line(&sb.text, cursor, font, x, max_width)
            {
                slices.push((start, end));
                x = 0;
                cursor = next_cursor;
                if cursor >= sb.text.len() {
                    break;
                }
            }
            if slices.is_empty() {
                self.source_block_offsets.push(base_offset);
                self.blocks.push(Block {
                    record: sb.record,
                    text: sb.text,
                    style: sb.style,
                    source_offset: base_offset,
                    page_break_before: sb.page_break_before,
                    paragraph_end: sb.paragraph_end,
                });
                continue;
            }
            let block_offset = base_offset.saturating_add(slices[0].0 as u32);
            self.source_block_offsets.push(block_offset);
            let remaining = usize::from(u16::MAX) - self.blocks.len();
            let emit_count = slices.len().min(remaining);
            for (i, (start, end)) in slices.into_iter().take(emit_count).enumerate() {
                let mut record = sb.record;
                record.line_count = 1;
                self.blocks.push(Block {
                    record,
                    text: sb.text[start..end].to_string(),
                    style: sb.style,
                    source_offset: base_offset.saturating_add(start as u32),
                    page_break_before: i == 0 && sb.page_break_before,
                    paragraph_end: i + 1 == emit_count && sb.paragraph_end,
                });
            }
        }
        chapter_blocks
    }

    /// Paginate with the cursor the firmware drives
    /// (`ui::reading::PageIndexCursor`), so the break rules here are the
    /// device's. Resolve each chapter to the page its heading lands on,
    /// which is the next page when its text pulls it along.
    fn paginate(&mut self, chapter_blocks: &[usize]) {
        let mut cursor = PageIndexCursor::start(self.page_box());
        let mut pages: Vec<PageRecord> = Vec::new();
        for index in 0..self.blocks.len() {
            let pulled = match cursor.place_next_block(self, index) {
                BlockPlacement::NewPage { pulled } => Some(pulled),
                BlockPlacement::SamePage if pages.is_empty() => Some(0),
                BlockPlacement::SamePage => None,
            };
            match (pulled, pages.last_mut()) {
                (None, Some(page)) => page.block_count += 1,
                (pulled, closing) => {
                    let pulled = pulled.unwrap_or(0);
                    if let Some(closing) = closing {
                        closing.block_count = closing.block_count.saturating_sub(pulled);
                    }
                    pages.push(PageRecord {
                        first_block: (index as u16).saturating_sub(pulled),
                        block_count: pulled + 1,
                    });
                }
            }
        }
        for (chapter, &block) in self.chapters.iter_mut().zip(chapter_blocks) {
            let page = pages
                .iter()
                .rposition(|page| usize::from(page.first_block) <= block);
            chapter.start_page = page.unwrap_or(0) as u16;
        }
        self.pages = pages;
    }
}

fn record(role: TextRole, align: TextAlign) -> BlockRecord {
    BlockRecord {
        text_offset: 0,
        text_len: 0,
        line_count: 1,
        role,
        style: proto::text::FontStyle::Regular,
        align,
        image_height: 0,
    }
}

/// Line markup: `# ` chapter heading, `> ` italic quote, `~ ` centered
/// verse line, `***` separator, blank-line-separated justified paragraphs.
fn parse(text: &str, chapters: &mut Vec<Chapter>, source_blocks: &mut Vec<SourceBlock>) {
    let mut paragraph = String::new();
    let mut verse_run: Vec<String> = Vec::new();

    let flush_paragraph = |source_blocks: &mut Vec<SourceBlock>, paragraph: &mut String| {
        if paragraph.is_empty() {
            return;
        }
        source_blocks.push(SourceBlock {
            record: record(TextRole::Body, TextAlign::Justify),
            text: core::mem::take(paragraph),
            style: FontStyle::Regular,
            page_break_before: false,
            paragraph_end: true,
            is_chapter: false,
        });
    };
    let flush_verse = |source_blocks: &mut Vec<SourceBlock>, verse_run: &mut Vec<String>| {
        let count = verse_run.len();
        for (index, line) in verse_run.drain(..).enumerate() {
            source_blocks.push(SourceBlock {
                record: record(TextRole::Body, TextAlign::Center),
                text: line,
                style: FontStyle::Regular,
                page_break_before: false,
                paragraph_end: index + 1 == count,
                is_chapter: false,
            });
        }
        if count > 0 {
            // Stanza gap: Body carries no paragraph gap, so a blank
            // centered line stands in for the stanza break.
            source_blocks.push(SourceBlock {
                record: record(TextRole::Body, TextAlign::Center),
                text: " ".into(),
                style: FontStyle::Regular,
                page_break_before: false,
                paragraph_end: true,
                is_chapter: false,
            });
        }
    };

    for line in text.lines() {
        let line = line.trim_end();
        if let Some(title) = line.strip_prefix("# ") {
            flush_paragraph(source_blocks, &mut paragraph);
            flush_verse(source_blocks, &mut verse_run);
            chapters.push(Chapter {
                title: title.to_string(),
                start_page: 0,
            });
            source_blocks.push(SourceBlock {
                record: record(TextRole::Heading1, TextAlign::Center),
                text: title.to_string(),
                style: FontStyle::Bold,
                page_break_before: !source_blocks.is_empty(),
                paragraph_end: true,
                is_chapter: true,
            });
        } else if let Some(quote) = line.strip_prefix("> ") {
            flush_paragraph(source_blocks, &mut paragraph);
            flush_verse(source_blocks, &mut verse_run);
            source_blocks.push(SourceBlock {
                record: record(TextRole::BlockQuote, TextAlign::Left),
                text: quote.to_string(),
                style: FontStyle::Italic,
                page_break_before: false,
                paragraph_end: true,
                is_chapter: false,
            });
        } else if let Some(verse) = line.strip_prefix("~ ") {
            flush_paragraph(source_blocks, &mut paragraph);
            verse_run.push(verse.to_string());
        } else if line == "***" {
            flush_paragraph(source_blocks, &mut paragraph);
            flush_verse(source_blocks, &mut verse_run);
            source_blocks.push(SourceBlock {
                record: record(TextRole::Body, TextAlign::Center),
                text: "* * *".into(),
                style: FontStyle::Regular,
                page_break_before: false,
                paragraph_end: true,
                is_chapter: false,
            });
        } else if line.is_empty() {
            flush_paragraph(source_blocks, &mut paragraph);
            flush_verse(source_blocks, &mut verse_run);
        } else {
            if !paragraph.is_empty() {
                paragraph.push(' ');
            }
            paragraph.push_str(line);
        }
    }
    flush_paragraph(source_blocks, &mut paragraph);
    flush_verse(source_blocks, &mut verse_run);
}

#[cfg(test)]
mod tests {
    use super::*;
    use display::font::{FontSize, Margins};
    use ui::reading::{block_height, for_each_drawable_block};

    #[test]
    fn oversized_paragraph_splits_across_pages_without_clipping_lines() {
        let words: Vec<String> = (0..320).map(|i| format!("word{i:03}")).collect();
        let body = format!("# Chapter One\n\n{}\n", words.join(" "));
        let settings = TypeSettings {
            size: FontSize::Large,
            margins: Margins::Wide,
            ..TypeSettings::DEFAULT
        };
        let store = BookStore::build(&body, settings, true);
        let page_box = store.page_box();
        assert!(
            store.page_count() >= 3,
            "oversized paragraph must span multiple pages, got {}",
            store.page_count()
        );

        let mut drawn_words = Vec::new();
        for page_index in 0..store.page_count() {
            let page = store.page(page_index);
            let mut visited = 0usize;
            for_each_drawable_block(&store, page, |block| {
                visited += 1;
                assert!(
                    block.y >= page_box.top && block.y <= page_box.bottom,
                    "line baseline {} outside page_box {:?} on page {page_index}",
                    block.y,
                    page_box
                );
                if block.record.role == TextRole::Body {
                    drawn_words.extend(block.text.split_whitespace().map(str::to_string));
                }
                true
            });
            assert_eq!(
                visited,
                usize::from(page.block_count),
                "page {page_index} clipped a block instead of fitting"
            );
        }
        assert_eq!(drawn_words, words);
    }

    #[test]
    fn mid_paragraph_anchor_round_trips_across_margin_repagination() {
        let words: Vec<String> = (0..420).map(|i| format!("term{i:03}")).collect();
        let body = format!("# Opening\n\n{}\n", words.join(" "));
        let mut settings = TypeSettings {
            margins: Margins::Narrow,
            ..TypeSettings::DEFAULT
        };
        let narrow = BookStore::build(&body, settings, true);
        assert!(narrow.page_count() >= 2);
        let mid_page = 1;
        let anchor = narrow.anchor_for_page(mid_page);
        assert!(anchor > 0);
        let narrow_first_text = narrow
            .block_text(usize::from(narrow.page(mid_page).first_block))
            .to_string();

        for margins in [Margins::Book, Margins::Wide] {
            settings.margins = margins;
            let resized = BookStore::build(&body, settings, true);
            let landed = resized.page_for_anchor(anchor);
            let first_offset = resized
                .blocks
                .get(usize::from(resized.page(landed).first_block))
                .expect("landed page has a block")
                .source_offset;
            assert!(first_offset <= anchor);
            if landed + 1 < resized.page_count() {
                let next_offset = resized
                    .blocks
                    .get(usize::from(resized.page(landed + 1).first_block))
                    .expect("next page has a block")
                    .source_offset;
                assert!(next_offset > anchor);
            }
        }

        settings.margins = Margins::Narrow;
        let back = BookStore::build(&body, settings, true);
        let returned_page = back.page_for_anchor(anchor);
        assert_eq!(returned_page, mid_page);
        assert_eq!(
            back.block_text(usize::from(back.page(returned_page).first_block)),
            narrow_first_text
        );
    }

    #[test]
    fn all_shelf_books_wrap_under_worst_case_layout_within_page_and_block_limits() {
        let books = [
            include_str!("../books/aesop.txt"),
            include_str!("../books/alice.txt"),
            include_str!("../books/carol.txt"),
            include_str!("../books/lastmen.txt"),
            include_str!("../books/mars.txt"),
            include_str!("../books/pegana.txt"),
            include_str!("../books/timemachine.txt"),
            include_str!("../books/warworlds.txt"),
        ];
        let settings = TypeSettings {
            size: FontSize::Large,
            margins: Margins::Wide,
            ..TypeSettings::DEFAULT
        };
        for (idx, text) in books.into_iter().enumerate() {
            let store = BookStore::build(text, settings, true);
            let page_box = store.page_box();
            let max_height = page_box.bottom - page_box.top;
            assert!(
                store.block_count() < usize::from(u16::MAX),
                "shelf book {idx} reached u16::MAX block cap: {}",
                store.block_count()
            );
            for block_idx in 0..store.block_count() {
                assert!(
                    block_height(&store, block_idx) <= max_height,
                    "shelf book {idx} block {block_idx} exceeds page height"
                );
            }
        }
    }

    #[test]
    fn legacy_block_indices_map_to_source_offsets() {
        let body = "\
# Chapter One

First paragraph with enough words to wrap across multiple lines on the portrait screen so block indices diverge from line indices.

> A quoted aside that also wraps across more than a single line.

~ Verse line one
~ Verse line two

***

Second paragraph after the scene break.
";
        let store = BookStore::build(body, TypeSettings::DEFAULT, true);
        // Legacy v1 blocks:
        // 0: Heading1 "# Chapter One"
        // 1: Body "First paragraph..."
        // 2: BlockQuote "A quoted aside..."
        // 3: Verse line 1
        // 4: Verse line 2
        // 5: Stanza gap " "
        // 6: Scene break "***"
        // 7: Body "Second paragraph..."
        let expected_starts = [
            "Chapter One",
            "First paragraph",
            "A quoted aside",
            "Verse line one",
            "Verse line two",
            " ",
            "* * *",
            "Second paragraph",
        ];
        assert_eq!(store.source_block_offsets.len(), expected_starts.len());
        for (legacy_idx, prefix) in expected_starts.iter().enumerate() {
            let offset = store
                .offset_for_legacy_block(legacy_idx as u16)
                .expect("legacy block mapped");
            let first_line_idx = store
                .blocks
                .iter()
                .position(|b| b.source_offset == offset)
                .expect("opening line block exists");
            assert!(
                store.block_text(first_line_idx).starts_with(prefix),
                "legacy block {legacy_idx} -> {:?} did not start with {prefix:?}",
                store.block_text(first_line_idx)
            );
        }
        assert_eq!(store.offset_for_legacy_block(8), None);
    }
}
