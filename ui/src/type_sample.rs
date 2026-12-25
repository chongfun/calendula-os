//! The passage above the Type sheet while a choice waits: the look of the
//! new type, before the book is laid out in it.
//!
//! It is drawn by the reading page's own code, so the sample and the page
//! that follows it cannot look different. A face read from the card is drawn
//! over it by the storage crate, inside [`type_sample_bounds`].

use crate::reading::{
    body_font, draw_image_placeholder, draw_reading_page_body, line_advance, next_wrapped_line,
    PageBox, ReadingBlocks,
};
use crate::render::SettingsPreviewBounds;
use app_core::RenderRequest;
use display::fb::Framebuffer;
use display::font::{FontStyle, TypeSettings};
use proto::cache::{BlockRecord, PageRecord};
use proto::text::{TextAlign, TextRole};

pub const TYPE_SAMPLE_TEXT: &str = "The morning light fell across the quiet page as the wind moved through the tall pines, turning each clear line of print into a steady rhythm for the reader. Beyond the window a small boat crossed the bay, and the gulls that had followed it since dawn settled one by one along the harbor wall. She read on, past the hour when the kettle should have been filled, until the village bells began to ring and the afternoon went by unnoticed.";

/// Rows kept clear between the sample and the sheet.
const SHEET_GAP: i16 = 8;

/// Most lines the sample wraps to: the passage at the largest type in the
/// narrowest column, with room to spare. A test checks it.
const MAX_LINES: usize = 20;

/// Where the sample's text goes: the page's own column, from the top of the
/// page to just above the sheet.
pub fn type_sample_bounds(request: RenderRequest) -> SettingsPreviewBounds {
    let page_box = sample_box(request);
    SettingsPreviewBounds {
        rule_y: -1,
        left: page_box.left,
        right: page_box.right,
        top: page_box.top,
        bottom: page_box.bottom,
    }
}

fn sample_box(request: RenderRequest) -> PageBox {
    let card_top = crate::touch_render::reading_type_sheet_card_top(request.orientation);
    PageBox {
        bottom: card_top as i16 - SHEET_GAP,
        ..PageBox::for_layout(app_core::is_portrait(request.orientation), request.margins)
    }
}

/// Draw the sample in the type `request` shows, with the built-in faces.
pub fn draw_type_sample(fb: &mut Framebuffer, request: RenderRequest) {
    let sample = TypeSample::new(request.type_settings(), sample_box(request));
    draw_reading_page_body(fb, &sample, sample.page(), draw_image_placeholder);
}

/// The passage as one paragraph, a line to a block as the book cache stores
/// its text.
struct TypeSample {
    settings: TypeSettings,
    page_box: PageBox,
    lines: [(u16, u16); MAX_LINES],
    count: usize,
}

impl TypeSample {
    fn new(settings: TypeSettings, page_box: PageBox) -> Self {
        let mut sample = Self {
            settings,
            page_box,
            lines: [(0, 0); MAX_LINES],
            count: 0,
        };
        let font = body_font(settings, FontStyle::Regular);
        let mut cursor = 0;
        while sample.count < MAX_LINES {
            let Some((start, end, next)) = next_wrapped_line(
                TYPE_SAMPLE_TEXT,
                cursor,
                font,
                page_box.left,
                page_box.right,
            ) else {
                break;
            };
            sample.lines[sample.count] = (start as u16, end as u16);
            sample.count += 1;
            cursor = next;
        }
        sample
    }

    /// The lines whose descenders also clear the sheet. The page walk alone
    /// lets the last line's hang below the box, as they do over a footer.
    fn page(&self) -> PageRecord {
        let font = body_font(self.settings, FontStyle::Regular);
        let descent = i16::from(font.line_height) - i16::from(font.baseline);
        let advance = line_advance(self.settings, TextRole::Body);
        let rows = self.page_box.bottom - self.page_box.top - descent;
        PageRecord {
            first_block: 0,
            block_count: self.count.min((rows / advance).max(0) as usize) as u16,
        }
    }
}

impl ReadingBlocks for TypeSample {
    fn block_count(&self) -> usize {
        self.count
    }

    fn block(&self, index: usize) -> Option<BlockRecord> {
        let &(start, end) = self.lines[..self.count].get(index)?;
        Some(BlockRecord {
            text_offset: u32::from(start),
            text_len: end - start,
            line_count: 1,
            role: TextRole::Body,
            style: proto::text::FontStyle::Regular,
            align: TextAlign::Justify,
            image_height: 0,
        })
    }

    fn block_text(&self, index: usize) -> &str {
        let (start, end) = self.lines[index];
        &TYPE_SAMPLE_TEXT[usize::from(start)..usize::from(end)]
    }

    fn block_style(&self, _index: usize) -> FontStyle {
        FontStyle::Regular
    }

    fn page_break_before(&self, _index: usize) -> bool {
        false
    }

    fn paragraph_end(&self, index: usize) -> bool {
        index + 1 == self.count
    }

    /// No line takes the first-line indent, which the card faces' preview
    /// does not draw.
    fn paragraph_start(&self, _index: usize) -> bool {
        false
    }

    fn type_settings(&self) -> TypeSettings {
        self.settings
    }

    fn page_box(&self) -> PageBox {
        self.page_box
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use app_core::{DisplayOrientation, ReaderState, RenderKind};
    use display::font::{Alignment, FontFamily, FontSize, FontWeight, LineSpacing, Margins};

    fn each_request(mut check: impl FnMut(RenderRequest)) {
        for orientation in [
            DisplayOrientation::PortraitButtonsLeft,
            DisplayOrientation::LandscapeButtonsBottom,
        ] {
            for font_family in [FontFamily::Literata, FontFamily::Merriweather] {
                for font_size in [FontSize::Small, FontSize::Medium, FontSize::Large] {
                    for line_spacing in [
                        LineSpacing::Compact,
                        LineSpacing::Normal,
                        LineSpacing::Relaxed,
                    ] {
                        for font_weight in [FontWeight::Normal, FontWeight::Heavy] {
                            for margins in [Margins::Narrow, Margins::Book, Margins::Wide] {
                                check(RenderRequest {
                                    orientation,
                                    font_family,
                                    font_size,
                                    line_spacing,
                                    font_weight,
                                    margins,
                                    ..ReaderState::boot().render_request(RenderKind::Page)
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_sample_fills_the_page_above_the_sheet_and_stays_off_it() {
        each_request(|request| {
            let bounds = type_sample_bounds(request);
            let mut fb = Framebuffer::new();
            fb.set_frame(crate::app_render::fb_frame(request.orientation));
            fb.clear(true);
            draw_type_sample(&mut fb, request);
            let ink_row = |y: usize| (0..fb.frame_width()).any(|x| !fb.pixel(x, y));
            let last = (0..fb.frame_height()).rev().find(|&y| ink_row(y));
            let last = last.expect("the sample draws text") as i16;
            assert!(last <= bounds.bottom, "{last} {bounds:?} {request:?}");
            assert!(last > bounds.bottom / 3, "{last} {bounds:?} {request:?}");
            assert!(!ink_row(0), "{request:?}");
        });
    }

    #[test]
    fn every_setting_wraps_the_whole_passage() {
        each_request(|request| {
            let sample = TypeSample::new(request.type_settings(), sample_box(request));
            let (_, end) = sample.lines[sample.count - 1];
            assert_eq!(usize::from(end), TYPE_SAMPLE_TEXT.len(), "{request:?}");
        });
    }

    #[test]
    fn each_choice_changes_the_sample() {
        let base = ReaderState::boot().render_request(RenderKind::Page);
        let pixels = |request: RenderRequest| {
            let mut fb = Framebuffer::new();
            fb.set_frame(crate::app_render::fb_frame(request.orientation));
            fb.clear(true);
            draw_type_sample(&mut fb, request);
            fb.bytes().to_vec()
        };
        for (name, changed) in [
            (
                "family",
                RenderRequest {
                    font_family: FontFamily::Merriweather,
                    ..base
                },
            ),
            (
                "size",
                RenderRequest {
                    font_size: FontSize::Large,
                    ..base
                },
            ),
            (
                "spacing",
                RenderRequest {
                    line_spacing: LineSpacing::Relaxed,
                    ..base
                },
            ),
            (
                "weight",
                RenderRequest {
                    font_weight: FontWeight::Heavy,
                    ..base
                },
            ),
            (
                "alignment",
                RenderRequest {
                    alignment: Alignment::Left,
                    ..base
                },
            ),
            (
                "margins",
                RenderRequest {
                    margins: Margins::Wide,
                    ..base
                },
            ),
        ] {
            assert_ne!(pixels(base), pixels(changed), "{name}");
        }
    }
}
