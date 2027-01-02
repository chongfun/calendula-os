//! Browser-to-shelf book upload plumbing.
//!
//! The wifi task receives raw EPUB bytes over HTTP and streams them to
//! the display task (the single SD owner) through a two-buffer
//! ping-pong: chunks carry loaned 4 KB buffers one way, the buffers
//! come back on the return channel once written. The display task holds
//! one SD session for the whole upload phase and writes /BOOKS/<name>,
//! where <name> is the browser's filename as a VFAT long name with a
//! hashed 8.3 alias beside it.
//!
//! The pure pieces — name derivation, label shaping, identity-sidecar
//! parsing — live in `proto::upload` so host `cargo test` covers them.

use crate::DISPLAY_COMMANDS;
use app_core::{AppView, DisplayCommand, RenderRequest};
use core::cell::Cell;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::channel::Channel;
// riscv32imc has no CAS; portable-atomic provides it on single-core.
use portable_atomic::{AtomicBool, AtomicU8, Ordering};

pub use proto::upload::{hash_identity, sanitized_name, UploadName};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SessionState {
    Inactive = 0,
    Active = 1,
    Closing = 2,
}

pub static UPLOAD_SESSION_STATE: AtomicU8 = AtomicU8::new(SessionState::Inactive as u8);

/// Whether the browser's list on the card can be served. Kept here because a
/// card that refuses a change can refuse to give up the old list as well.
static SHELF_LIST_USABLE: AtomicBool = AtomicBool::new(false);

/// A session's list was written, or was not.
pub fn shelf_list_written(written: bool) {
    SHELF_LIST_USABLE.store(written, Ordering::SeqCst);
}

/// The answer from one of the `upload_store::shelf_list` notes. A list that
/// went wrong stays unusable until another session writes a new one.
pub fn shelf_list_noted(usable: bool) {
    if !usable {
        SHELF_LIST_USABLE.store(false, Ordering::SeqCst);
    }
}

pub fn shelf_list_usable() -> bool {
    SHELF_LIST_USABLE.load(Ordering::SeqCst)
}

pub fn session_state() -> SessionState {
    match UPLOAD_SESSION_STATE.load(Ordering::SeqCst) {
        1 => SessionState::Active,
        2 => SessionState::Closing,
        _ => SessionState::Inactive,
    }
}

pub fn set_session_state(state: SessionState) {
    UPLOAD_SESSION_STATE.store(state as u8, Ordering::SeqCst);
    UPLOAD_SESSION_ACTIVE.store(state == SessionState::Active, Ordering::SeqCst);
}

/// A frontlight edit may be pending even if no HTTP request ever opened an
/// SD upload session. An Exit must open and stop a session to flush the light
/// value before reset; this also retries a failed previous teardown.
pub const fn exit_needs_stop(state: SessionState, light_needs_flush: bool) -> bool {
    !matches!(state, SessionState::Inactive) || light_needs_flush
}

/// A reset is safe only if there is no outstanding light change and no SD
/// upload writer. The other states need the storage-owned teardown handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontlightExitAction {
    Done,
    StartSession,
    WaitForClosing,
    StopSession,
}

pub const fn frontlight_exit_action(
    state: SessionState,
    light_needs_flush: bool,
) -> FrontlightExitAction {
    match state {
        SessionState::Inactive if !light_needs_flush => FrontlightExitAction::Done,
        SessionState::Inactive => FrontlightExitAction::StartSession,
        SessionState::Closing => FrontlightExitAction::WaitForClosing,
        SessionState::Active => FrontlightExitAction::StopSession,
    }
}

/// True while an upload or browser request is in flight; the power task
/// checks it before sleep to avoid interrupting active transfers.
pub static UPLOAD_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Backward-compatible flag: true when the upload session is Active.
pub static UPLOAD_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// The Wireless screen a session took off the display queue and could not
/// draw, since the open card holds what drawing needs. The display loop takes
/// it once the session is over.
static OWED_RENDER: Mutex<CriticalSectionRawMutex, Cell<Option<RenderRequest>>> =
    Mutex::new(Cell::new(None));

/// Keep `request` for after the session, and say whether it was kept. Only
/// the Wireless screen is. Another view means the reader is leaving, which
/// ends in a reset, so nothing is owed any more.
pub fn owe_render(request: &RenderRequest) -> bool {
    let owed = (request.view == AppView::Wireless).then_some(*request);
    OWED_RENDER.lock(|cell| cell.set(owed));
    owed.is_some()
}

/// Whether to end the session so `request` can be drawn now, between two
/// uploads. It goes back on the display queue, so the loop draws it and
/// answers the app. The app takes no taps until it has that answer, and an
/// owed render is drawn without one.
pub fn end_for_render(request: RenderRequest) -> bool {
    requeue_render(&DISPLAY_COMMANDS, request)
}

fn requeue_render<const N: usize>(
    queue: &Channel<CriticalSectionRawMutex, DisplayCommand, N>,
    request: RenderRequest,
) -> bool {
    if !owe_render(&request) {
        return false;
    }
    let requeued = queue.try_send(DisplayCommand::Render(request));
    if requeued.is_ok() {
        take_owed_render();
    }
    requeued.is_ok()
}

pub fn render_is_owed() -> bool {
    OWED_RENDER.lock(|cell| cell.get().is_some())
}

pub fn take_owed_render() -> Option<RenderRequest> {
    OWED_RENDER.lock(Cell::take)
}

/// One request to the card's owner while a session is open.
pub enum UploadCommand {
    /// Write or delete a book. Answered on `UPLOAD_RESULTS`.
    Change(UploadBegin),
    /// Change something that is not a book, and so leaves the catalog as it
    /// is. Answered on `UPLOAD_RESULTS`.
    File(FileChange),
    /// Read one of the browser's lists from `offset` into `buffer`. Answered
    /// on `SHELF_PIECES`, which hands the buffer back. The catalog stays valid,
    /// so the next boot does not have to rebuild it.
    List {
        what: Listing,
        offset: u32,
        buffer: &'static mut [u8],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChange {
    /// `len` bytes of font pack follow on `UPLOAD_CHUNKS`.
    InstallFont {
        len: u32,
    },
    RemoveFont,
    /// `len` bytes of firmware image follow on `UPLOAD_CHUNKS`. Nothing is
    /// installed before an [`Self::ArmFirmware`].
    StageFirmware {
        len: u32,
    },
    /// Hand the staged image to the boot-time updater.
    ArmFirmware,
    DiscardFirmware,
}

impl FileChange {
    /// Whether a body follows. Code that refuses the change must still take
    /// the body off the channel.
    pub fn has_body(self) -> bool {
        matches!(self, Self::InstallFont { .. } | Self::StageFirmware { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    Books,
    Font,
}

/// How a change ended. `Pending` means the checked pack is saved on the card
/// and the final rename will finish at the next start. `Uncertain` means
/// arming a firmware image failed and rollback could not confirm the trigger
/// is absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Pending(&'static str),
    Failed(&'static str),
    Uncertain,
}

impl Outcome {
    pub const fn is_done(self) -> bool {
        matches!(self, Self::Done)
    }
}

impl From<Result<(), &'static str>> for Outcome {
    fn from(result: Result<(), &'static str>) -> Self {
        match result {
            Ok(()) => Self::Done,
            Err(reason) => Self::Failed(reason),
        }
    }
}

/// The refusal with nothing more useful to say.
pub const FAILED: Outcome = Outcome::Failed("failed");

/// The answer to [`UploadCommand::List`]: `None` when there is no list to
/// read, or the card did not answer.
pub struct ShelfPiece {
    pub buffer: &'static mut [u8],
    pub piece: Option<upload_store::shelf_list::Piece>,
}

pub struct UploadBegin {
    /// The 8.3 name to delete. Empty for uploads: which alias a book lands
    /// under is the installer's to choose, once the file is complete and it
    /// can see which aliases are free.
    pub name: UploadName,
    /// The VFAT long name the book is installed under — the name a computer
    /// shows, and the one an upload of the same book replaces. Empty for
    /// deletions.
    pub long_name: proto::upload::UploadFilename,
    /// True removes the named book instead of writing one.
    pub delete: bool,
    /// Whether the name lives in /BOOKS (uploads always do; deletions
    /// follow the catalog's location flag).
    pub in_books: bool,
    /// How the same book would have been stored before uploads carried a
    /// long name, so re-uploading one of those replaces it instead of
    /// landing beside it. `None` for deletions.
    pub legacy: Option<upload_store::install::LegacyKey>,
}

pub struct UploadChunk {
    /// `None` only on aborts that have no buffer left to hand over.
    pub buffer: Option<&'static mut [u8]>,
    pub len: usize,
    pub last: bool,
    pub abort: bool,
}

#[cfg(test)]
mod tests {
    use super::{
        exit_needs_stop, frontlight_exit_action, owe_render, render_is_owed, requeue_render,
        take_owed_render, FrontlightExitAction, SessionState,
    };
    use app_core::{AppView, DisplayCommand, ReaderState, RenderKind};
    use embassy_sync::channel::Channel;

    /// The question about a new firmware image arrives while a session holds
    /// the card. It has to reach the panel, and the latest one wins.
    #[test]
    fn the_wireless_screen_is_owed_until_it_is_drawn_or_left() {
        let mut state = ReaderState::boot();
        state.view = AppView::Wireless;
        let first = state.render_request(RenderKind::Page);
        let mut second = first;
        second.selection += 1;
        assert!(owe_render(&first));
        assert!(owe_render(&second));
        assert!(render_is_owed());
        assert_eq!(take_owed_render(), Some(second));
        assert_eq!(take_owed_render(), None);

        // Between two uploads the render request goes back on the queue, so
        // the loop draws it and answers the app.
        let queue = Channel::<_, _, 1>::new();
        assert!(owe_render(&first));
        assert!(requeue_render(&queue, second));
        assert!(!render_is_owed(), "drawn once, not twice");
        assert_eq!(
            queue.try_receive().ok(),
            Some(DisplayCommand::Render(second))
        );

        assert!(owe_render(&first));
        state.view = AppView::Home;
        assert!(!requeue_render(
            &queue,
            state.render_request(RenderKind::Page)
        ));
        assert!(!render_is_owed(), "leaving drops what was owed");
        assert!(queue.is_empty());
    }

    #[test]
    fn portal_and_failed_join_must_start_writer_before_reset() {
        assert_eq!(
            frontlight_exit_action(SessionState::Inactive, true),
            FrontlightExitAction::StartSession
        );
        assert_eq!(
            frontlight_exit_action(SessionState::Inactive, false),
            FrontlightExitAction::Done
        );
        assert_eq!(
            frontlight_exit_action(SessionState::Active, true),
            FrontlightExitAction::StopSession
        );
        assert_eq!(
            frontlight_exit_action(SessionState::Active, false),
            FrontlightExitAction::StopSession
        );
        assert_eq!(
            frontlight_exit_action(SessionState::Closing, true),
            FrontlightExitAction::WaitForClosing
        );
    }

    #[test]
    fn any_pending_light_change_requires_a_storage_stop_before_wifi_reset() {
        assert!(!exit_needs_stop(SessionState::Inactive, false));
        // Also covers a fresh Wi-Fi session with no HTTP upload, and a
        // previous teardown whose save failed.
        assert!(exit_needs_stop(SessionState::Inactive, true));
        assert!(exit_needs_stop(SessionState::Active, false));
        assert!(exit_needs_stop(SessionState::Closing, false));
    }
}
