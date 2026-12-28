//! Chapter breaks along the reading hub's progress rule.
//!
//! A tick sits where the fill ends on a chapter's last page, so the gap from
//! the fill to the next tick is the pages left in the chapter.
//!
//! Chapter start pages are exact only for a fully built book. A caller that
//! cannot show that passes [`ChapterTicks::NONE`].

/// The most breaks the rule marks. A book with more shows none, since a
/// thinned set would mark some chapters and not others.
pub const MAX_CHAPTER_TICKS: usize = 64;

/// Where chapters begin along the progress rule, as sorted distinct
/// fractions of the book in permille. 130 bytes, held in the hub model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChapterTicks {
    permille: [u16; MAX_CHAPTER_TICKS],
    len: u8,
}

impl ChapterTicks {
    /// No ticks: the breaks are unknown, or there are too many to draw.
    pub const NONE: Self = Self {
        permille: [0; MAX_CHAPTER_TICKS],
        len: 0,
    };

    /// The breaks of a book of `page_total` pages. `starts` holds each
    /// chapter's first page, counted from 0, in any order. More than
    /// [`MAX_CHAPTER_TICKS`] distinct page breaks give [`Self::NONE`].
    pub fn from_start_pages(starts: impl IntoIterator<Item = u32>, page_total: u32) -> Self {
        let mut ticks = Self::NONE;
        if page_total == 0 {
            return ticks;
        }
        let mut distinct_starts = [0u32; MAX_CHAPTER_TICKS];
        let mut distinct_len = 0usize;
        for start in starts {
            if start == 0 || start >= page_total {
                continue;
            }
            let at = distinct_starts[..distinct_len].partition_point(|&held| held < start);
            if at < distinct_len && distinct_starts[at] == start {
                continue;
            }
            if distinct_len == MAX_CHAPTER_TICKS {
                return Self::NONE;
            }
            distinct_starts.copy_within(at..distinct_len, at + 1);
            distinct_starts[at] = start;
            distinct_len += 1;
        }
        for &start in &distinct_starts[..distinct_len] {
            // Round as the fill does, so a tick and the fill on the page
            // before the break end on the same pixel.
            let permille = ((u64::from(start) * 1000) / u64::from(page_total)) as u16;
            let len = usize::from(ticks.len);
            if len == 0 || ticks.permille[len - 1] != permille {
                ticks.permille[len] = permille;
                ticks.len += 1;
            }
        }
        ticks
    }

    /// The breaks in permille of the book, ascending and distinct.
    pub fn as_slice(&self) -> &[u16] {
        &self.permille[..usize::from(self.len)]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_built_book_marks_each_chapter_after_the_first() {
        let ticks = ChapterTicks::from_start_pages([0, 30, 60, 90], 120);
        assert_eq!(ticks.as_slice(), &[250, 500, 750]);
    }

    #[test]
    fn a_tick_uses_the_fill_rounding_for_the_page_before_the_break() {
        // On a chapter's last page the hub's `page_current` equals the next
        // chapter's start page counted from 0.
        let (start, total) = (7u32, 13u32);
        let fill_on_the_page_before = (u64::from(start) * 1000 / u64::from(total)) as u16;
        let ticks = ChapterTicks::from_start_pages([start], total);
        assert_eq!(ticks.as_slice(), &[fill_on_the_page_before]);
    }

    #[test]
    fn a_single_chapter_book_has_no_ticks() {
        assert!(ChapterTicks::from_start_pages([0], 200).is_empty());
        assert!(ChapterTicks::from_start_pages([], 200).is_empty());
    }

    #[test]
    fn an_unknown_page_total_has_no_ticks() {
        assert_eq!(
            ChapterTicks::from_start_pages([0, 10, 20], 0),
            ChapterTicks::NONE
        );
    }

    #[test]
    fn a_start_past_the_book_is_left_out() {
        let ticks = ChapterTicks::from_start_pages([0, 50, 100, 400], 100);
        assert_eq!(ticks.as_slice(), &[500]);
    }

    #[test]
    fn starts_out_of_order_come_back_sorted_and_distinct() {
        let ticks = ChapterTicks::from_start_pages([80, 20, 50, 20], 100);
        assert_eq!(ticks.as_slice(), &[200, 500, 800]);
    }

    #[test]
    fn chapters_on_one_permille_share_a_tick() {
        // 3,000 pages: pages 1,500 and 1,501 are both 500 permille.
        let ticks = ChapterTicks::from_start_pages([1_500, 1_501, 2_000], 3_000);
        assert_eq!(ticks.as_slice(), &[500, 666]);
    }

    #[test]
    fn the_cap_holds_exactly_and_one_more_break_shows_none() {
        let total = 10_000u32;
        let starts = |count: u32| (1..=count).map(|n| n * 100);
        let full = ChapterTicks::from_start_pages(starts(MAX_CHAPTER_TICKS as u32), total);
        assert_eq!(full.as_slice().len(), MAX_CHAPTER_TICKS);
        assert_eq!(full.as_slice()[0], 10);
        assert_eq!(full.as_slice()[MAX_CHAPTER_TICKS - 1], 640);

        let over = ChapterTicks::from_start_pages(starts(MAX_CHAPTER_TICKS as u32 + 1), total);
        assert_eq!(over, ChapterTicks::NONE);
    }

    #[test]
    fn a_repeat_does_not_count_against_the_cap() {
        let total = 10_000u32;
        let starts = (1..=MAX_CHAPTER_TICKS as u32)
            .map(|n| n * 100)
            .chain([100, 6_400]);
        let ticks = ChapterTicks::from_start_pages(starts, total);
        assert_eq!(ticks.as_slice().len(), MAX_CHAPTER_TICKS);
    }

    #[test]
    fn breaks_sharing_a_permille_still_count_against_the_cap() {
        let total = 5_000u32;
        // 3,200 and 3,201 both round to 640 permille, making 65 distinct breaks.
        let starts = (1..=MAX_CHAPTER_TICKS as u32)
            .map(|n| n * 50)
            .chain([3_201]);
        assert_eq!(
            ChapterTicks::from_start_pages(starts, total),
            ChapterTicks::NONE
        );
    }
}
