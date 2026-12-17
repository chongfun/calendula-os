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
    block_first_line_indent, body_font, wrapped_line_count, BlockPlacement, PageBox,
    PageIndexCursor, ReadingBlocks,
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
    page_break_before: bool,
    paragraph_end: bool,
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
            settings,
            portrait,
            pages: Vec::new(),
            chapters: Vec::new(),
        };
        let mut chapter_blocks: Vec<usize> = Vec::new();
        parse(text, &mut store, &mut chapter_blocks);
        store.finish_line_counts();
        store.paginate(&chapter_blocks);
        store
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

    /// The first block on `page`: a reading place that outlives a
    /// re-layout, where a page number does not. Pages start on block
    /// boundaries, so the block names exactly one page under any layout.
    pub fn anchor_for_page(&self, page: u32) -> u16 {
        self.page(page).first_block
    }

    /// The page that holds block `anchor` under this layout.
    pub fn page_for_anchor(&self, anchor: u16) -> u32 {
        let begun = self
            .pages
            .partition_point(|page| page.first_block <= anchor);
        begun.saturating_sub(1) as u32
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

    /// Compute the wrap-dependent line counts the parser could not know yet.
    fn finish_line_counts(&mut self) {
        for index in 0..self.blocks.len() {
            let record = self.blocks[index].record;
            let indent = block_first_line_indent(self, index);
            let font = body_font(self.settings, self.blocks[index].style);
            let page_box = PageBox::for_layout(self.portrait, self.settings.margins);
            let max_width = page_box.right
                - if record.align == TextAlign::Center {
                    page_box.left
                } else {
                    page_box.x_for(record.role)
                };
            let lines =
                wrapped_line_count(font, &self.blocks[index].text, max_width, indent).max(1);
            self.blocks[index].record.line_count = lines.min(u8::MAX as u16) as u8;
        }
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
fn parse(text: &str, store: &mut BookStore, chapter_blocks: &mut Vec<usize>) {
    let mut paragraph = String::new();
    let mut verse_run: Vec<String> = Vec::new();

    let flush_paragraph = |store: &mut BookStore, paragraph: &mut String| {
        if paragraph.is_empty() {
            return;
        }
        store.blocks.push(Block {
            record: record(TextRole::Body, TextAlign::Justify),
            text: core::mem::take(paragraph),
            style: FontStyle::Regular,
            page_break_before: false,
            paragraph_end: true,
        });
    };
    let flush_verse = |store: &mut BookStore, verse_run: &mut Vec<String>| {
        let count = verse_run.len();
        for (index, line) in verse_run.drain(..).enumerate() {
            store.blocks.push(Block {
                record: record(TextRole::Body, TextAlign::Center),
                text: line,
                style: FontStyle::Regular,
                page_break_before: false,
                paragraph_end: index + 1 == count,
            });
        }
        if count > 0 {
            // Stanza gap: Body carries no paragraph gap, so a blank
            // centered line stands in for the stanza break.
            store.blocks.push(Block {
                record: record(TextRole::Body, TextAlign::Center),
                text: " ".into(),
                style: FontStyle::Regular,
                page_break_before: false,
                paragraph_end: true,
            });
        }
    };

    for line in text.lines() {
        let line = line.trim_end();
        if let Some(title) = line.strip_prefix("# ") {
            flush_paragraph(store, &mut paragraph);
            flush_verse(store, &mut verse_run);
            chapter_blocks.push(store.blocks.len());
            store.chapters.push(Chapter {
                title: title.to_string(),
                start_page: 0,
            });
            store.blocks.push(Block {
                record: record(TextRole::Heading1, TextAlign::Center),
                text: title.to_string(),
                style: FontStyle::Bold,
                page_break_before: !store.blocks.is_empty(),
                paragraph_end: true,
            });
        } else if let Some(quote) = line.strip_prefix("> ") {
            flush_paragraph(store, &mut paragraph);
            flush_verse(store, &mut verse_run);
            store.blocks.push(Block {
                record: record(TextRole::BlockQuote, TextAlign::Left),
                text: quote.to_string(),
                style: FontStyle::Italic,
                page_break_before: false,
                paragraph_end: true,
            });
        } else if let Some(verse) = line.strip_prefix("~ ") {
            flush_paragraph(store, &mut paragraph);
            verse_run.push(verse.to_string());
        } else if line == "***" {
            flush_paragraph(store, &mut paragraph);
            flush_verse(store, &mut verse_run);
            store.blocks.push(Block {
                record: record(TextRole::Body, TextAlign::Center),
                text: "* * *".into(),
                style: FontStyle::Regular,
                page_break_before: false,
                paragraph_end: true,
            });
        } else if line.is_empty() {
            flush_paragraph(store, &mut paragraph);
            flush_verse(store, &mut verse_run);
        } else {
            if !paragraph.is_empty() {
                paragraph.push(' ');
            }
            paragraph.push_str(line);
        }
    }
    flush_paragraph(store, &mut paragraph);
    flush_verse(store, &mut verse_run);
}
