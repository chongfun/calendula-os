//! The bookkeeping of a page drawn ahead of its press: what the app offered,
//! what the framebuffer and the panel hold, and when a page is worth
//! drawing. The firmware's `next_page` draws, and passes in the press
//! count, the page's digest and the build's progress.

use app_core::{ReadingPageKey, RenderRequest};

/// The render the app last offered and the press count it was made at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    pub request: RenderRequest,
    pub presses: u32,
}

/// What the framebuffer and the new-frame plane hold while a page is
/// staged: the page, and the store's digest for it when it was drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Staged {
    pub page: ReadingPageKey,
    pub store: u64,
}

/// How a render used what was staged, for the `bench: render` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageUse {
    /// The frame is already drawn and written, so the render skips both.
    Hit,
    /// Nothing was staged.
    Nothing,
    /// Another page was staged, or this one with another progress rule.
    OtherPage,
    /// The page was staged, but what it reads from the store has changed.
    StoreChanged,
}

impl StageUse {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Nothing => "none",
            Self::OtherPage => "other_page",
            Self::StoreChanged => "store_changed",
        }
    }
}

pub struct StageState {
    offer: Option<Offer>,
    staged: Option<Staged>,
    /// Idle preparation is still working on the offered page itself. It is
    /// drawn once preparation has nothing left to do, not after each step.
    unsettled: bool,
}

impl StageState {
    pub const fn new() -> Self {
        Self {
            offer: None,
            staged: None,
            unsettled: false,
        }
    }

    /// An offer from the app task: stage this render when the display task
    /// is quiet, unless another press moves the reader on first.
    pub fn offer(&mut self, request: RenderRequest, presses: u32) {
        self.offer = Some(Offer { request, presses });
        self.unsettled = false;
    }

    /// Drop anything staged and any pending offer: another writer is about
    /// to touch the framebuffer and the panel's RAM.
    pub fn forget(&mut self) {
        self.offer = None;
        self.staged = None;
        self.unsettled = false;
    }

    /// The page staged, if one is.
    pub fn staged(&self) -> Option<Staged> {
        self.staged
    }

    /// The book of the offered page, or of the staged one.
    pub fn book(&self) -> Option<u32> {
        self.offer
            .map(|offer| offer.request.book_id)
            .or(self.staged.map(|staged| staged.page.book_id))
    }

    /// An idle preparation step ran. `digest` is the store's digest for a
    /// page now, and `percent` the build progress a render of a book would
    /// show now. The staged page is kept when both still match. A press
    /// then finds it, or finds nothing and does not pay for a check.
    pub fn idle_ran(
        &mut self,
        digest: impl FnOnce(u32) -> u64,
        percent: impl FnOnce(u32) -> Option<u8>,
    ) {
        let Some(staged) = self.staged else {
            return;
        };
        if digest(staged.page.page) != staged.store {
            // Preparation reached the page itself, and may again.
            self.staged = None;
            self.unsettled = true;
        } else if percent(staged.page.book_id) != staged.page.footer_percent {
            // Only the progress rule moved. The page is drawn again with it.
            self.staged = None;
        }
    }

    /// Whether the offered page is waiting to be drawn. `idle_pending` says
    /// idle preparation has steps left, which holds back only a page that
    /// preparation is still working on.
    pub fn due(&self, idle_pending: bool) -> bool {
        let Some(offer) = self.offer else {
            return false;
        };
        let staged = self.staged.is_some_and(|staged| {
            // The offer carries no progress rule until it is drawn.
            let offered = offer.request.reading_page_key().map(|key| ReadingPageKey {
                footer_percent: staged.page.footer_percent,
                ..key
            });
            offered == Some(staged.page)
        });
        !staged && !(self.unsettled && idle_pending)
    }

    /// A render arrived: claim what is staged if it matches, and drop
    /// whatever was held either way. `request` carries the build progress
    /// the render will show.
    pub fn take(
        &mut self,
        request: RenderRequest,
        panel_ready: bool,
        digest: impl FnOnce(u32) -> u64,
    ) -> StageUse {
        self.offer = None;
        self.unsettled = false;
        let Some(staged) = self.staged.take().filter(|_| panel_ready) else {
            return StageUse::Nothing;
        };
        if request.reading_page_key() != Some(staged.page) {
            StageUse::OtherPage
        } else if digest(staged.page.page) != staged.store {
            StageUse::StoreChanged
        } else {
            StageUse::Hit
        }
    }

    /// Start drawing the offered page: the offer with the build progress
    /// its render would show (`percent`, by book), and its key. `None`, and
    /// the offer is spent, when there is none to draw or a press has been
    /// counted since it was made. Nothing is staged from here on.
    pub fn begin(
        &mut self,
        presses_now: u32,
        percent: impl FnOnce(u32) -> Option<u8>,
    ) -> Option<(Offer, ReadingPageKey)> {
        let offer = self.offer.take()?;
        if offer.presses != presses_now {
            return None;
        }
        let mut drawn = offer;
        drawn.request.footer_percent = percent(offer.request.book_id);
        let key = drawn.request.reading_page_key()?;
        self.offer = Some(offer);
        self.staged = None;
        Some((drawn, key))
    }

    /// The store cannot draw the offered page ahead as it stands. While idle
    /// preparation has steps left the offer waits for them, since they may
    /// bring the page in. Otherwise the offer is spent.
    pub fn not_ready(&mut self, idle_pending: bool) {
        if idle_pending {
            self.unsettled = true;
        } else {
            self.offer = None;
        }
    }

    /// The draw or the plane write was given up for good: the offer is spent.
    pub fn abandon(&mut self) {
        self.offer = None;
    }

    /// The page is drawn and written.
    pub fn finish(&mut self, staged: Staged) {
        self.staged = Some(staged);
    }
}

impl Default for StageState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use app_core::{AppView, ReaderSource, ReaderState, RenderKind};

    const DIGEST: u64 = 0x5EED;
    const PRESSES: u32 = 9;

    /// A render of `page` of a card book, as the app task sends it.
    fn page(page: u32) -> RenderRequest {
        let mut state = ReaderState::boot();
        state.view = AppView::Reading;
        state.book_id = ReaderSource::sd(0).book_id();
        state.page = page;
        let request = state.render_request(RenderKind::Page);
        assert!(request.reading_page_key().is_some());
        request
    }

    /// The same render as the display task sends it on, showing `percent`.
    fn showing(mut request: RenderRequest, percent: Option<u8>) -> RenderRequest {
        request.footer_percent = percent;
        request
    }

    /// Page 5 offered, drawn and written while the build stood at `percent`.
    fn staged_at(percent: Option<u8>) -> StageState {
        let mut state = StageState::new();
        state.offer(page(5), PRESSES);
        assert!(state.due(true), "a fresh offer is drawn while a build runs");
        let (offer, key) = state.begin(PRESSES, |_| percent).expect("the offer stands");
        assert_eq!(offer.request.footer_percent, percent);
        assert_eq!(key.footer_percent, percent);
        state.finish(Staged {
            page: key,
            store: DIGEST,
        });
        assert!(!state.due(false), "a staged page is not drawn again");
        state
    }

    #[test]
    fn a_staged_page_answers_its_press() {
        let mut state = staged_at(None);
        assert_eq!(state.take(page(5), true, |_| DIGEST), StageUse::Hit);
        assert_eq!(state.take(page(5), true, |_| DIGEST), StageUse::Nothing);
    }

    #[test]
    fn another_page_a_moved_store_or_an_unready_panel_is_a_miss() {
        assert_eq!(
            staged_at(None).take(page(4), true, |_| DIGEST),
            StageUse::OtherPage
        );
        assert_eq!(
            staged_at(None).take(page(5), true, |_| DIGEST + 1),
            StageUse::StoreChanged
        );
        assert_eq!(
            staged_at(None).take(page(5), false, |_| DIGEST),
            StageUse::Nothing
        );
    }

    /// The page is drawn with the progress rule its render would show, and
    /// answers only a render that shows the same rule.
    #[test]
    fn a_page_staged_during_a_build_answers_a_render_at_the_same_progress() {
        let during = showing(page(5), Some(40));
        assert_eq!(
            staged_at(Some(40)).take(during, true, |_| DIGEST),
            StageUse::Hit
        );
        assert_eq!(
            staged_at(Some(40)).take(showing(page(5), Some(41)), true, |_| DIGEST),
            StageUse::OtherPage
        );
        assert_eq!(
            staged_at(None).take(during, true, |_| DIGEST),
            StageUse::OtherPage
        );
    }

    /// A build step that leaves the page and the progress alone keeps the
    /// staged page, however many run.
    #[test]
    fn build_steps_elsewhere_keep_the_staged_page() {
        let mut state = staged_at(Some(40));
        for _ in 0..50 {
            state.idle_ran(|_| DIGEST, |_| Some(40));
            assert!(!state.due(true));
        }
        assert_eq!(
            state.take(showing(page(5), Some(40)), true, |_| DIGEST),
            StageUse::Hit
        );
    }

    /// When only the progress rule moves, the page is drawn again at once,
    /// with the build still running.
    #[test]
    fn moved_progress_draws_the_page_again_at_once() {
        let mut state = staged_at(Some(40));
        state.idle_ran(|_| DIGEST, |_| Some(41));
        assert_eq!(state.staged(), None);
        assert!(state.due(true));
        let (offer, key) = state
            .begin(PRESSES, |_| Some(41))
            .expect("the offer stands");
        assert_eq!(offer.request.footer_percent, Some(41));
        state.finish(Staged {
            page: key,
            store: DIGEST,
        });
        assert_eq!(
            state.take(showing(page(5), Some(41)), true, |_| DIGEST),
            StageUse::Hit
        );
    }

    /// The build finishing takes the rule away, which is a move like any
    /// other.
    #[test]
    fn the_build_finishing_draws_the_page_again_without_its_rule() {
        let mut state = staged_at(Some(99));
        state.idle_ran(|_| DIGEST, |_| None);
        assert!(state.due(false));
        let (offer, _) = state.begin(PRESSES, |_| None).expect("the offer stands");
        assert_eq!(offer.request.footer_percent, None);
    }

    /// A step that changes the page itself may do so again on the next
    /// step. The page waits for preparation to finish.
    #[test]
    fn a_page_still_being_prepared_waits_for_preparation_to_finish() {
        let mut state = staged_at(Some(40));
        state.idle_ran(|_| DIGEST + 1, |_| Some(40));
        assert_eq!(state.staged(), None);
        assert!(!state.due(true), "not between steps");
        assert!(state.due(false), "once preparation is done");
        // A new offer starts over.
        state.offer(page(6), PRESSES);
        assert!(state.due(true));
    }

    /// A page the store cannot draw ahead yet waits while preparation may
    /// still bring it in, and is given up once preparation has finished.
    #[test]
    fn a_page_not_ready_waits_for_preparation_then_is_given_up() {
        let mut state = StageState::new();
        state.offer(page(5), PRESSES);
        assert!(state.begin(PRESSES, |_| None).is_some());
        state.not_ready(true);
        assert!(!state.due(true));
        assert!(state.due(false));
        assert!(state.begin(PRESSES, |_| None).is_some());
        state.not_ready(false);
        assert!(!state.due(false));
    }

    #[test]
    fn a_press_since_the_offer_spends_it() {
        let mut state = StageState::new();
        state.offer(page(5), PRESSES);
        assert!(state.begin(PRESSES + 1, |_| None).is_none());
        assert!(!state.due(false));
    }

    #[test]
    fn beginning_a_draw_drops_what_was_staged() {
        let mut state = staged_at(None);
        state.offer(page(6), PRESSES);
        assert!(state.due(false), "another page is offered");
        assert!(state.begin(PRESSES, |_| None).is_some());
        assert_eq!(state.staged(), None);
    }

    #[test]
    fn a_render_or_a_forget_clears_the_offer() {
        let mut state = StageState::new();
        state.offer(page(5), PRESSES);
        assert_eq!(state.take(page(1), true, |_| DIGEST), StageUse::Nothing);
        assert!(!state.due(false));
        let mut state = staged_at(None);
        state.forget();
        assert_eq!(state.staged(), None);
        assert!(!state.due(false));
    }
}
